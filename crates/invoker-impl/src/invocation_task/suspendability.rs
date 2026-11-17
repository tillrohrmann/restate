// Copyright (c) 2023 - 2026 Restate Software, Inc., Restate GmbH.
// All rights reserved.
//
// Use of this software is governed by the Business Source License
// included in the LICENSE file.
//
// As of the Change Date specified in that file, in accordance with
// the Business Source License, use of this software will be governed
// by the Apache License, Version 2.0.

use std::collections::HashSet;

use restate_types::journal_v2::{NotificationId, UnresolvedFuture};

/// Tracks whether the SDK is parked at an await point that only a notification from the
/// runtime can resolve. Such an invocation can be suspended without losing work.
///
/// The invocation task is the only place that sees the messages of both directions in wire
/// order, which is what it takes to tell whether an `AwaitingOnMessage` is still current.
#[derive(Default)]
pub(super) struct Suspendability {
    /// Notifications written to the SDK after the replay phase of this attempt.
    sent: HashSet<NotificationId>,
    /// The notifications the SDK is blocked on. Empty if the invocation is not suspendable.
    awaiting_on: HashSet<NotificationId>,
}

impl Suspendability {
    pub(super) fn is_suspendable(&self) -> bool {
        !self.awaiting_on.is_empty()
    }

    /// The SDK reported the await point it is blocked on.
    pub(super) fn on_awaiting_on(
        &mut self,
        future: &UnresolvedFuture,
        executing_side_effects: bool,
    ) {
        self.awaiting_on.clear();
        if executing_side_effects {
            return;
        }
        let awaiting_on = future.flatten();
        // The SDK does not await notifications it has already received. If the future names a
        // notification that we wrote, the two messages crossed on the wire and the SDK is about
        // to make progress.
        if awaiting_on.is_disjoint(&self.sent) {
            self.awaiting_on = awaiting_on;
        }
    }

    /// A notification was written to the SDK.
    pub(super) fn on_notification_sent(&mut self, id: NotificationId) {
        // The await point is outdated as soon as one of its notifications is sent. The SDK
        // reports a new one if it is still blocked.
        if self.awaiting_on.contains(&id) {
            self.awaiting_on.clear();
        }
        self.sent.insert(id);
    }

    /// The SDK sent anything but an await point, so it is running user code.
    pub(super) fn on_sdk_progress(&mut self) {
        self.awaiting_on.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn completion(id: u32) -> NotificationId {
        NotificationId::for_completion(id)
    }

    fn all_of(ids: impl IntoIterator<Item = u32>) -> UnresolvedFuture {
        UnresolvedFuture::AllCompleted(
            ids.into_iter()
                .map(|id| UnresolvedFuture::Single(completion(id)))
                .collect(),
        )
    }

    #[test]
    fn suspendable_only_while_blocked_on_notifications_that_were_not_sent() {
        let mut suspendability = Suspendability::default();
        assert!(!suspendability.is_suspendable());

        suspendability.on_awaiting_on(&all_of([1, 2]), false);
        assert!(suspendability.is_suspendable());

        // an unrelated notification does not change what the SDK is blocked on
        suspendability.on_notification_sent(completion(7));
        assert!(suspendability.is_suspendable());

        // a notification of the await point lets the SDK re-evaluate it
        suspendability.on_notification_sent(completion(1));
        assert!(!suspendability.is_suspendable());

        // an await point that crossed a notification on the wire is stale on arrival
        suspendability.on_awaiting_on(&all_of([1, 2]), false);
        assert!(!suspendability.is_suspendable());
        suspendability.on_awaiting_on(&all_of([2]), false);
        assert!(suspendability.is_suspendable());

        // a new command or a run proposal means that user code is running again
        suspendability.on_sdk_progress();
        assert!(!suspendability.is_suspendable());

        // the SDK must not be interrupted while it executes side effects
        suspendability.on_awaiting_on(&all_of([3]), true);
        assert!(!suspendability.is_suspendable());
        suspendability.on_awaiting_on(&all_of([3]), false);
        assert!(suspendability.is_suspendable());

        // an empty await point cannot be turned into a suspension
        suspendability.on_awaiting_on(&all_of([]), false);
        assert!(!suspendability.is_suspendable());
    }
}
