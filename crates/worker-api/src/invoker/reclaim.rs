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
use std::sync::atomic::{AtomicU64, Ordering};

use tokio::sync::Notify;

/// Matches queues that wait for a slot of a capacity pool with slot holders that can give
/// theirs up.
///
/// The pool keeps two counters:
/// * `waiting`: queues that wait for a slot.
/// * `pending`: slots that are on their way to a waiter because their holder was claimed.
///
/// A holder is claimed only while `waiting > pending`. `pending` is decremented when a slot is
/// handed out again, not when the claimed holder releases it. A released slot that has not
/// reached its waiter yet therefore still counts, and no second holder is claimed for it.
///
/// `pending` never exceeds the number of slots that are really on their way, so a waiter without
/// a slot on its way can always claim a holder. The pool can claim one holder too many for every
/// slot that reaches a waiter from somewhere else while a claim is in flight.
///
/// Whoever hands out slots reports to the pool, see the `waiter_*` and `slot_*` methods. Slot
/// holders use [`ReclaimPool::claim`].
#[derive(Default)]
pub struct ReclaimPool {
    /// `waiting` in the upper and `pending` in the lower 32 bits.
    counters: AtomicU64,
    /// Holders that wait to be claimed, oldest first.
    wake: Notify,
}

fn split(counters: u64) -> (u32, u32) {
    ((counters >> 32) as u32, counters as u32)
}

fn join(waiting: u32, pending: u32) -> u64 {
    (u64::from(waiting) << 32) | u64::from(pending)
}

impl ReclaimPool {
    /// A queue started to wait for a slot.
    pub fn waiter_added(&self) {
        self.update(|waiting, pending| (waiting + 1, pending));
        self.wake.notify_one();
    }

    /// A waiting queue got a slot.
    pub fn waiter_served(&self) {
        self.update(|waiting, pending| {
            debug_assert!(waiting > 0, "served a waiter that was never added");
            (waiting.saturating_sub(1), pending.saturating_sub(1))
        });
    }

    /// `count` waiting queues stopped waiting without getting a slot.
    pub fn waiters_removed(&self, count: usize) {
        self.update(|waiting, pending| {
            debug_assert!(waiting as usize >= count, "removed more waiters than added");
            let waiting = waiting.saturating_sub(u32::try_from(count).unwrap_or(u32::MAX));
            (waiting, pending.min(waiting))
        });
    }

    /// A slot went to a queue that did not wait for it.
    pub fn slot_taken(&self) {
        // Without waiters there is nothing to account for. Checking first keeps the pool
        // read-only for everybody as long as nobody waits.
        if self.counters.load(Ordering::SeqCst) == 0 {
            return;
        }
        let (_, pending) = self.update(|waiting, pending| (waiting, pending.saturating_sub(1)));
        if pending > 0 {
            // The slot was on its way to a waiter, which now needs another one.
            self.wake.notify_one();
        }
    }

    /// Waits until a queue needs a slot and claims the caller's slot for it.
    ///
    /// The caller must hold a slot of this pool and must be able to release it right away. It
    /// has to drop this future as soon as that no longer holds. Callers are claimed in the order
    /// in which they started to wait.
    pub async fn claim(self: &Arc<Self>) -> Claim {
        loop {
            // A wake-up that arrives while nobody waits is stored by `Notify`, and one that we
            // do not consume is passed on to the next holder when this future is dropped.
            self.wake.notified().await;
            if self.try_claim() {
                return Claim {
                    pool: Some(Arc::clone(self)),
                };
            }
        }
    }

    fn try_claim(&self) -> bool {
        let (waiting, pending) =
            self.update(|waiting, pending| (waiting, pending + u32::from(waiting > pending)));
        let claimed = waiting > pending;
        if claimed && waiting > pending + 1 {
            // `Notify` stores at most one wake-up while nobody waits, so the wake-ups for the
            // remaining waiters may have been lost.
            self.wake.notify_one();
        }
        claimed
    }

    fn claim_withdrawn(&self) {
        let (_, pending) = self.update(|waiting, pending| (waiting, pending.saturating_sub(1)));
        if pending > 0 {
            // `pending <= waiting` always holds, so a waiter is left without a slot on its way.
            self.wake.notify_one();
        }
    }

    /// Applies `f` to `(waiting, pending)` and returns the previous values.
    fn update(&self, mut f: impl FnMut(u32, u32) -> (u32, u32)) -> (u32, u32) {
        let previous = self
            .counters
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |counters| {
                let (waiting, pending) = split(counters);
                let (waiting, pending) = f(waiting, pending);
                // skip the write, and with it the cache line invalidation, if nothing changes
                Some(join(waiting, pending)).filter(|updated| *updated != counters)
            })
            .unwrap_or_else(|unchanged| unchanged);
        split(previous)
    }

    /// The number of waiting queues and of slots that are on their way to them.
    pub fn waiting_and_pending(&self) -> (u32, u32) {
        split(self.counters.load(Ordering::SeqCst))
    }
}

/// The promise of a slot holder to release its slot for a waiting queue.
///
/// Dropping the claim withdraws the promise, which lets the pool claim another holder.
#[must_use]
pub struct Claim {
    pool: Option<Arc<ReclaimPool>>,
}

impl Claim {
    /// The holder is releasing its slot. The claim stays counted until the slot is handed out
    /// again.
    pub fn fulfilled(mut self) {
        self.pool = None;
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.take() {
            pool.claim_withdrawn();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    use super::*;

    fn poll<F: Future>(future: std::pin::Pin<&mut F>) -> Poll<F::Output> {
        future.poll(&mut Context::from_waker(Waker::noop()))
    }

    #[test]
    fn claims_follow_the_demand_oldest_holder_first() {
        let pool = Arc::new(ReclaimPool::default());
        let mut first = pin!(pool.claim());
        let mut second = pin!(pool.claim());
        let mut third = pin!(pool.claim());
        // no demand, no claim
        assert!(poll(first.as_mut()).is_pending());
        assert!(poll(second.as_mut()).is_pending());

        // one waiter claims exactly one holder, and a new holder does not overtake older ones
        pool.waiter_added();
        assert!(poll(third.as_mut()).is_pending());
        assert!(poll(second.as_mut()).is_pending());
        let Poll::Ready(claim) = poll(first.as_mut()) else {
            panic!("the oldest holder must be claimed");
        };
        assert_eq!(pool.waiting_and_pending(), (1, 1));

        // The holder released its slot, but the waiter has not picked it up yet. Nobody else
        // must be claimed in between.
        claim.fulfilled();
        assert!(poll(second.as_mut()).is_pending());
        pool.waiter_served();
        assert_eq!(pool.waiting_and_pending(), (0, 0));

        // a withdrawn claim is passed on to the next holder
        pool.waiter_added();
        let Poll::Ready(claim) = poll(second.as_mut()) else {
            panic!("the oldest remaining holder must be claimed");
        };
        assert!(poll(third.as_mut()).is_pending());
        drop(claim);
        assert!(poll(third.as_mut()).is_ready());
    }

    #[test]
    fn demand_without_holders_is_claimed_by_later_holders() {
        let pool = Arc::new(ReclaimPool::default());
        pool.waiter_added();
        pool.waiter_added();

        let Poll::Ready(first) = poll(pin!(pool.claim())) else {
            panic!("there is demand");
        };
        let Poll::Ready(second) = poll(pin!(pool.claim())) else {
            panic!("there is demand for a second slot");
        };
        assert_eq!(pool.waiting_and_pending(), (2, 2));
        let mut third = pin!(pool.claim());
        assert!(poll(third.as_mut()).is_pending());

        // a holder that stops waiting passes its wake-up on
        let mut fourth = pin!(pool.claim());
        assert!(poll(fourth.as_mut()).is_pending());
        drop(first);
        third.set(pool.claim());
        assert!(poll(fourth.as_mut()).is_ready());
        second.fulfilled();
    }

    #[test]
    fn slots_that_bypass_waiters_and_cancelled_waiters_keep_the_counters_exact() {
        let pool = Arc::new(ReclaimPool::default());
        // nothing to account for without waiters
        pool.slot_taken();
        assert_eq!(pool.waiting_and_pending(), (0, 0));

        pool.waiter_added();
        pool.waiter_added();
        let Poll::Ready(first) = poll(pin!(pool.claim())) else {
            panic!("there is demand");
        };
        let Poll::Ready(second) = poll(pin!(pool.claim())) else {
            panic!("there is demand");
        };
        assert!(poll(pin!(pool.claim())).is_pending());
        first.fulfilled();
        second.fulfilled();

        // A slot that was on its way to a waiter went to somebody else: claim a replacement.
        let mut replacement = pin!(pool.claim());
        assert!(poll(replacement.as_mut()).is_pending());
        pool.slot_taken();
        assert_eq!(pool.waiting_and_pending(), (2, 1));
        let Poll::Ready(replacement) = poll(replacement.as_mut()) else {
            panic!("a waiter lost its slot");
        };
        replacement.fulfilled();

        // A waiter that leaves takes its claim with it, and a slot served without a claim
        // does not underflow.
        pool.waiters_removed(1);
        assert_eq!(pool.waiting_and_pending(), (1, 1));
        pool.waiter_served();
        pool.slot_taken();
        assert_eq!(pool.waiting_and_pending(), (0, 0));
        assert!(poll(pin!(pool.claim())).is_pending());
    }
}
