// Copyright (c) 2023 - 2026 Restate Software, Inc., Restate GmbH.
// All rights reserved.
//
// Use of this software is governed by the Business Source License
// included in the LICENSE file.
//
// As of the Change Date specified in that file, in accordance with
// the Business Source License, use of this software will be governed
// by the Apache License, Version 2.0.

use std::sync::Arc;
use std::task::{Poll, Waker, ready};

use restate_futures_util::concurrency::{Concurrency, Permit};
use restate_worker_api::invoker::reclaim::ReclaimPool;

use super::Waiters;
use crate::scheduler::VQueueHandle;

pub struct InvokerConcurrencyLimiter {
    limiter: Concurrency,
    /// Told about every change of `waiters` and every acquired permit, so that idle invocations
    /// can give up their permit for the queues waiting here.
    reclaim_pool: Option<Arc<ReclaimPool>>,
    waiters: Waiters,
    /// At most one queue has been notified, and its permit cannot be taken by another queue.
    notified: Option<(VQueueHandle, Permit)>,
    waker: Waker,
}

impl InvokerConcurrencyLimiter {
    pub fn new(limiter: Concurrency, reclaim_pool: Option<Arc<ReclaimPool>>) -> Self {
        Self {
            limiter,
            reclaim_pool,
            waiters: Default::default(),
            notified: None,
            waker: Waker::noop().clone(),
        }
    }

    pub fn remove_from_waiters(&mut self, vqueue: VQueueHandle) {
        if self.cancel_notification(vqueue) {
            return;
        }

        let waiting = self.waiters.len();
        if self.waiters.front() == Some(&vqueue) {
            self.waiters.pop_front();
            self.wake_next();
        } else {
            self.waiters.retain(|h| *h != vqueue);
        }
        if let Some(reclaim_pool) = &self.reclaim_pool {
            reclaim_pool.waiters_removed(waiting - self.waiters.len());
        }

        if self.waiters.is_empty() {
            // Otherwise the pending acquisition could reserve capacity after the last waiter
            // disappeared, keeping it from other partitions.
            self.limiter.cancel_pending_acquire();
        }
    }

    /// A notified queue is already on the ready ring, so it is no longer marked blocked.
    /// Cancel its reservation when its head changes or the queue becomes dormant.
    pub(super) fn cancel_notification(&mut self, vqueue: VQueueHandle) -> bool {
        if self
            .notified
            .as_ref()
            .is_some_and(|(head, _)| *head == vqueue)
        {
            drop(self.notified.take());
            self.wake_next();
            true
        } else {
            false
        }
    }

    fn wake_next(&self) {
        if !self.waiters.is_empty() {
            self.waker.wake_by_ref();
        }
    }

    pub(super) fn poll_acquire(
        &mut self,
        cx: &mut std::task::Context<'_>,
        vqueue: VQueueHandle,
    ) -> Option<Permit> {
        self.waker.clone_from(cx.waker());

        if self
            .notified
            .as_ref()
            .is_some_and(|(head, _)| *head == vqueue)
        {
            let (_, permit) = self.notified.take().unwrap();
            self.wake_next();
            return Some(permit);
        }

        // New arrivals must not bypass queues already waiting for capacity.
        if self.notified.is_none()
            && self.waiters.front().is_none_or(|head| *head == vqueue)
            && let Poll::Ready(permit) = self.limiter.poll_acquire(cx)
        {
            let was_waiting = self.waiters.pop_front().is_some();
            if let Some(reclaim_pool) = &self.reclaim_pool {
                if was_waiting {
                    reclaim_pool.waiter_served();
                } else {
                    reclaim_pool.slot_taken();
                }
            }
            self.wake_next();
            return Some(permit);
        }

        // Blocked queues are only retried after notification or removal from this wait-list.
        if self.waiters.front() != Some(&vqueue) {
            self.waiters.push_back(vqueue);
            if let Some(reclaim_pool) = &self.reclaim_pool {
                reclaim_pool.waiter_added();
            }
        }
        None
    }

    pub fn poll_head(&mut self, cx: &mut std::task::Context<'_>) -> Poll<Option<VQueueHandle>> {
        self.waker.clone_from(cx.waker());
        if self.notified.is_some() {
            // Do not wake more queues or prefetch capacity until this permit is consumed.
            return Poll::Pending;
        }

        let Some(&vqueue) = self.waiters.front() else {
            return Poll::Ready(None);
        };

        let permit = ready!(self.limiter.poll_acquire(cx));
        self.waiters.pop_front();
        if let Some(reclaim_pool) = &self.reclaim_pool {
            reclaim_pool.waiter_served();
        }
        self.notified = Some((vqueue, permit));
        Poll::Ready(Some(vqueue))
    }
}

impl Drop for InvokerConcurrencyLimiter {
    fn drop(&mut self) {
        // The pool outlives this partition's scheduler. Its remaining waiters must not keep
        // claiming invocations of other partitions.
        if let Some(reclaim_pool) = &self.reclaim_pool {
            reclaim_pool.waiters_removed(self.waiters.len());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::future::{Future, pending, poll_fn};
    use std::num::NonZeroUsize;
    use std::pin::pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::task::{Context, Wake};
    use std::time::Duration;

    use slotmap::SlotMap;
    use tokio::task::JoinSet;

    use restate_worker_api::invoker::reclaim::Claim;

    use super::*;

    struct TestWaker(AtomicBool);

    impl Wake for TestWaker {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    #[test]
    fn released_capacity_notifies_one_waiter_without_prefetching_or_bypassing() {
        let mut handles = SlotMap::<VQueueHandle, ()>::with_key();
        let waiters: Vec<_> = (0..100_000).map(|_| handles.insert(())).collect();
        let newcomer = handles.insert(());
        let mut cx = Context::from_waker(Waker::noop());
        let mut capacity = Concurrency::new(NonZeroUsize::new(2));
        let Poll::Ready(first) = capacity.poll_acquire(&mut cx) else {
            panic!("initial capacity is available");
        };
        let Poll::Ready(second) = capacity.poll_acquire(&mut cx) else {
            panic!("initial capacity is available");
        };
        let mut limiter = InvokerConcurrencyLimiter::new(capacity.clone(), None);
        for &waiter in &waiters {
            assert!(limiter.poll_acquire(&mut cx, waiter).is_none());
        }

        drop(first);
        assert!(matches!(limiter.poll_head(&mut cx), Poll::Ready(Some(h)) if h == waiters[0]));
        assert!(limiter.poll_head(&mut cx).is_pending());
        assert_eq!(limiter.waiters.len(), waiters.len() - 1);
        assert!(limiter.poll_acquire(&mut cx, newcomer).is_none());

        // An outstanding notification must not reserve more of the node-wide capacity.
        drop(second);
        assert!(limiter.poll_head(&mut cx).is_pending());
        let Poll::Ready(other_partition) = capacity.poll_acquire(&mut cx) else {
            panic!("the other partition must be able to acquire the second permit");
        };
        let permit = limiter.poll_acquire(&mut cx, waiters[0]).unwrap();
        assert!(limiter.poll_head(&mut cx).is_pending());
        drop(permit);

        // Draining a large backlog is linear in the number of waiters, in FIFO order.
        for &waiter in waiters.iter().skip(1).chain(std::iter::once(&newcomer)) {
            assert!(matches!(limiter.poll_head(&mut cx), Poll::Ready(Some(h)) if h == waiter));
            assert!(limiter.poll_head(&mut cx).is_pending());
            drop(limiter.poll_acquire(&mut cx, waiter).unwrap());
        }
        assert!(matches!(limiter.poll_head(&mut cx), Poll::Ready(None)));
        drop(other_partition);
        assert_eq!(capacity.available_permits(), 2);
    }

    #[test]
    fn cancelled_waiters_release_capacity_and_wake_the_next_queue() {
        let mut handles = SlotMap::<VQueueHandle, ()>::with_key();
        let [first, second, third, fourth] = std::array::from_fn(|_| handles.insert(()));
        let wake = Arc::new(TestWaker(AtomicBool::new(false)));
        let waker = Waker::from(Arc::clone(&wake));
        let mut cx = Context::from_waker(&waker);
        let mut capacity = Concurrency::new(Some(NonZeroUsize::MIN));
        let Poll::Ready(held) = capacity.poll_acquire(&mut cx) else {
            panic!("initial capacity is available");
        };
        let mut limiter = InvokerConcurrencyLimiter::new(capacity.clone(), None);
        for waiter in [first, second, third, fourth] {
            assert!(limiter.poll_acquire(&mut cx, waiter).is_none());
        }

        limiter.remove_from_waiters(fourth);
        limiter.remove_from_waiters(first);
        assert!(wake.0.swap(false, Ordering::Relaxed));
        drop(held);
        assert!(matches!(limiter.poll_head(&mut cx), Poll::Ready(Some(h)) if h == second));
        wake.0.store(false, Ordering::Relaxed);

        // The notified queue is no longer in the wait-list or marked blocked by eligibility.
        assert!(limiter.cancel_notification(second));
        assert!(wake.0.swap(false, Ordering::Relaxed));
        let Poll::Ready(other_partition) = capacity.poll_acquire(&mut cx) else {
            panic!("cancelling a notification must release its reserved permit");
        };
        assert!(limiter.poll_head(&mut cx).is_pending());

        // Cancelling the last pending acquisition must not leave a hidden semaphore waiter.
        limiter.remove_from_waiters(third);
        drop(other_partition);
        assert_eq!(capacity.available_permits(), 1);
        assert!(matches!(limiter.poll_head(&mut cx), Poll::Ready(None)));

        // A fresh load after idle can acquire immediately.
        drop(limiter.poll_acquire(&mut cx, fourth).unwrap());
        assert_eq!(capacity.available_permits(), 1);
    }

    /// Polls `ReclaimPool::claim` once, the way an idle invocation would.
    fn try_claim(pool: &Arc<ReclaimPool>) -> Option<Claim> {
        match pin!(pool.claim()).poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(claim) => Some(claim),
            Poll::Pending => None,
        }
    }

    #[test]
    fn reclaim_pool_counts_waiters_until_they_hold_a_permit() {
        let mut handles = SlotMap::<VQueueHandle, ()>::with_key();
        let [a1, a2, a3, b1, b2] = std::array::from_fn(|_| handles.insert(()));
        let mut cx = Context::from_waker(Waker::noop());
        let capacity = Concurrency::new(NonZeroUsize::new(2));
        let pool = Arc::new(ReclaimPool::default());
        let mut partition_a =
            InvokerConcurrencyLimiter::new(capacity.clone(), Some(Arc::clone(&pool)));
        let mut partition_b =
            InvokerConcurrencyLimiter::new(capacity.clone(), Some(Arc::clone(&pool)));

        // As long as capacity is available, nobody waits and no invocation is claimed.
        let first = partition_a.poll_acquire(&mut cx, a1).unwrap();
        let second = partition_b.poll_acquire(&mut cx, b1).unwrap();
        assert_eq!(pool.waiting_and_pending(), (0, 0));
        assert!(try_claim(&pool).is_none());

        // One waiter claims exactly one invocation.
        assert!(partition_a.poll_acquire(&mut cx, a2).is_none());
        let claim = try_claim(&pool).expect("a queue waits for a permit");
        assert!(try_claim(&pool).is_none());

        // The claimed invocation released its permit and the semaphore assigned it to partition
        // A, which has not picked it up yet. No second invocation must be claimed meanwhile.
        claim.fulfilled();
        drop(first);
        assert_eq!(pool.waiting_and_pending(), (1, 1));
        assert!(try_claim(&pool).is_none());
        assert!(matches!(partition_a.poll_head(&mut cx), Poll::Ready(Some(h)) if h == a2));
        assert_eq!(pool.waiting_and_pending(), (0, 0));

        // While partition A holds an unconsumed notification, it does not wait at the semaphore.
        // A permit that was reclaimed for its next waiter can therefore go to partition B, and
        // another invocation has to be claimed.
        assert!(partition_a.poll_acquire(&mut cx, a3).is_none());
        try_claim(&pool)
            .expect("a queue waits for a permit")
            .fulfilled();
        drop(second);
        let second = partition_b.poll_acquire(&mut cx, b2).unwrap();
        assert_eq!(pool.waiting_and_pending(), (1, 0));
        let claim = try_claim(&pool).expect("the waiter lost its permit to partition B");

        // A waiter that leaves, or whose partition goes away, takes its claim along.
        partition_a.remove_from_waiters(a3);
        assert_eq!(pool.waiting_and_pending(), (0, 0));
        drop(claim);
        assert!(partition_b.poll_acquire(&mut cx, b1).is_none());
        assert_eq!(pool.waiting_and_pending(), (1, 0));
        drop(partition_b);
        assert_eq!(pool.waiting_and_pending(), (0, 0));
        assert!(try_claim(&pool).is_none());
        drop((partition_a, second));
        assert_eq!(capacity.available_permits(), 2);
    }

    /// Simulates the schedulers of several partitions that share one capacity, and invocations
    /// that hold a permit until they are claimed or, optionally, complete on their own.
    ///
    /// Returns how many invocations were claimed.
    async fn run_partitions(
        capacity: &Concurrency,
        pool: &Arc<ReclaimPool>,
        partitions: usize,
        invocations_per_partition: usize,
        complete_every_nth: Option<usize>,
    ) -> usize {
        let claimed = Arc::new(AtomicUsize::new(0));
        let mut schedulers = JoinSet::new();
        for partition in 0..partitions {
            let mut limiter =
                InvokerConcurrencyLimiter::new(capacity.clone(), Some(Arc::clone(pool)));
            let (pool, claimed) = (Arc::clone(pool), Arc::clone(&claimed));
            schedulers.spawn(async move {
                let mut handles = SlotMap::<VQueueHandle, ()>::with_key();
                let mut arrivals: Vec<_> = (0..invocations_per_partition)
                    .map(|_| handles.insert(()))
                    .collect();
                let mut started = 0;
                let start = |started: usize, permit: Permit| {
                    let completes = complete_every_nth
                        .is_some_and(|nth| (started + partition).is_multiple_of(nth));
                    let (pool, claimed) = (Arc::clone(&pool), Arc::clone(&claimed));
                    tokio::spawn(async move {
                        let run_to_completion = async {
                            if !completes {
                                pending::<()>().await;
                            }
                            for _ in 0..started % 7 {
                                tokio::task::yield_now().await;
                            }
                        };
                        tokio::select! {
                            claim = pool.claim() => {
                                claimed.fetch_add(1, Ordering::Relaxed);
                                // the attempt ends, and a little later the invoker drops the permit
                                claim.fulfilled();
                                tokio::task::yield_now().await;
                            }
                            () = run_to_completion => {}
                        }
                        drop(permit);
                    });
                };
                poll_fn(|cx| {
                    while let Poll::Ready(Some(notified)) = limiter.poll_head(cx) {
                        started += 1;
                        start(started, limiter.poll_acquire(cx, notified).unwrap());
                    }
                    // one arrival per poll, to interleave with the other partitions
                    if let Some(arrival) = arrivals.pop() {
                        if let Some(permit) = limiter.poll_acquire(cx, arrival) {
                            started += 1;
                            start(started, permit);
                        }
                        cx.waker().wake_by_ref();
                    }
                    if started == invocations_per_partition {
                        Poll::Ready(())
                    } else {
                        Poll::Pending
                    }
                })
                .await;
            });
        }
        // No invocation gives up its permit on a timer here, so this only finishes if every
        // waiter gets an invocation claimed for it.
        tokio::time::timeout(Duration::from_secs(60), schedulers.join_all())
            .await
            .expect("a waiting queue was left without a permit");
        claimed.load(Ordering::Relaxed)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn waiters_on_all_partitions_are_served_by_claiming_idle_invocations() {
        const CAPACITY: usize = 8;
        const PARTITIONS: usize = 4;
        const INVOCATIONS: usize = 500;

        // Invocations never complete on their own: every start beyond the capacity needs exactly
        // one claimed invocation, and nobody must be claimed without need.
        let capacity = Concurrency::new(NonZeroUsize::new(CAPACITY));
        let pool = Arc::new(ReclaimPool::default());
        let claimed = run_partitions(&capacity, &pool, PARTITIONS, INVOCATIONS, None).await;
        assert_eq!(claimed, PARTITIONS * INVOCATIONS - CAPACITY);
        assert_eq!(pool.waiting_and_pending(), (0, 0));
        assert_eq!(capacity.available_permits(), 0);

        // With invocations that also complete on their own, claims can be wasted, but never
        // more than one per completed invocation.
        let capacity = Concurrency::new(NonZeroUsize::new(CAPACITY));
        let pool = Arc::new(ReclaimPool::default());
        let claimed = run_partitions(&capacity, &pool, PARTITIONS, INVOCATIONS, Some(3)).await;
        assert!(claimed <= PARTITIONS * INVOCATIONS - CAPACITY + PARTITIONS * INVOCATIONS / 3 + 1);
        assert_eq!(pool.waiting_and_pending(), (0, 0));
    }
}
