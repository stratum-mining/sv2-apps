//! Tracks the `max_target` an upstream channel must respect when it sends `SetTarget`.

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};
use stratum_core::bitcoin::Target;

/// Time the upstream is given to process an `UpdateChannel`.
///
/// It covers the delivery and processing of the `UpdateChannel` itself: a `SetTarget` the
/// upstream sends after accepting it must already respect the new value.
pub const MAX_TARGET_GRACE_PERIOD: Duration = Duration::from_secs(30);

/// The `max_target` bound of one upstream channel.
///
/// `SetTarget.target` must not exceed the `max_target` of the most recent `UpdateChannel` the
/// upstream accepted for the channel, or of the request that opened it if there has been none.
/// An accepted `UpdateChannel` has no response, so the client cannot tell when a new `max_target`
/// starts to apply. The tracker gives the upstream a grace period to process each
/// `UpdateChannel`: a value sent longer ago than that is in force, unless the upstream rejected it
/// with `UpdateChannel.Error`. A `SetTarget` is checked against the easiest of the value in force
/// and every value sent within the grace period, since the upstream may not have processed those
/// yet. A `SetTarget` within a newer value does not change that, since it may also have been sent
/// before the upstream processed the change. A target above all of them is a violation.
///
/// The spec says a client SHOULD NOT change `max_target` again before the grace period has
/// passed, otherwise it cannot tell which value a `SetTarget` is bound by. A client using this
/// tracker may send every change right away instead, since a `SetTarget` is checked against the
/// easiest value it may be bound by.
///
/// `UpdateChannel.Error` does not say which `UpdateChannel` it rejects, so it is attributed
/// according to the values sent within the grace period:
/// - a single one: the error rejects it, and the value in force stays;
/// - several: any of them may have been rejected, so the easiest of them and of the value in force
///   stays in force until the next change;
/// - none: the upstream answered late, and rejects a value the tracker already put in force. That
///   is the value in force or an earlier one, so the easier of the value in force and the one it
///   replaced stays in force.
///
/// An upstream that takes longer than the grace period to answer an `UpdateChannel` can still be
/// misjudged, in three ways:
/// - A `SetTarget` above a lower value is reported as a violation when it arrives after the grace
///   period and before the late rejection of that value. Nothing tells the client that a rejection
///   is coming, and only a longer grace period would tolerate it.
/// - A late rejection that arrives while a newer value is within its grace period is attributed to
///   the newer value, so the rejected one stays in force and a `SetTarget` above it is reported as
///   a violation. Attributing every rejection to the easiest candidate instead would leave a value
///   rejected in time unenforced whenever an easier one preceded it.
/// - After the late rejection of a higher value, that value stays in force, so a `SetTarget`
///   between it and the one it replaced is not detected as a violation.
///
/// So can one that answers in time but rejects several changes: a rejection that arrives after an
/// earlier one and after a newer value was sent is attributed to that newer value, and a
/// `SetTarget` within it is reported as a violation if it is above the value in force.
#[derive(Clone, Debug)]
pub struct UpstreamMaxTarget {
    /// The `max_target` known to be in force.
    in_force: Target,
    /// The value `in_force` replaced when its grace period ran out, kept in case the upstream
    /// rejects `in_force` late.
    replaced: Option<Target>,
    /// `max_target` values sent within the grace period, oldest first, with when they were sent.
    recent: VecDeque<(Target, Instant)>,
}

/// A `SetTarget` easier than every `max_target` the upstream can be bound by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MaxTargetViolation {
    /// The target of the `SetTarget`.
    pub target: Target,
    /// The easiest `max_target` the upstream could be bound by when the `SetTarget` arrived.
    pub bound: Target,
}

impl UpstreamMaxTarget {
    /// Starts tracking a channel opened with `max_target`.
    pub fn new(max_target: Target) -> Self {
        Self {
            in_force: max_target,
            replaced: None,
            recent: VecDeque::new(),
        }
    }

    /// Records the `max_target` of an `UpdateChannel` sent to the upstream.
    pub fn on_update_channel(&mut self, max_target: Target, now: Instant, grace: Duration) {
        self.expire(now, grace);
        self.recent.push_back((max_target, now));
    }

    /// The `max_target` the upstream was last asked for, in an `UpdateChannel` or in the open, or
    /// the value in force after a rejection.
    pub fn latest(&self) -> Target {
        self.recent
            .back()
            .map_or(self.in_force, |(max_target, _)| *max_target)
    }

    /// Checks a `SetTarget` against the bound.
    pub fn on_set_target(
        &mut self,
        target: Target,
        now: Instant,
        grace: Duration,
    ) -> Result<(), MaxTargetViolation> {
        self.expire(now, grace);
        let bound = self.bound();
        if target > bound {
            return Err(MaxTargetViolation { target, bound });
        }
        Ok(())
    }

    /// Takes back the change the upstream rejected.
    pub fn on_update_channel_error(&mut self, now: Instant, grace: Duration) {
        self.expire(now, grace);
        match self.recent.len() {
            // A late rejection, of the value in force or of an earlier one.
            0 => {
                if let Some(replaced) = self.replaced.take() {
                    self.in_force = self.in_force.max(replaced);
                }
            }
            1 => {}
            // Any of them may have been rejected.
            _ => self.in_force = self.bound(),
        }
        self.recent.clear();
    }

    /// The easiest `max_target` a `SetTarget` may be bound by.
    fn bound(&self) -> Target {
        self.recent
            .iter()
            .map(|(max_target, _)| *max_target)
            .fold(self.in_force, Target::max)
    }

    /// Puts the values the upstream had the grace period to process in force.
    fn expire(&mut self, now: Instant, grace: Duration) {
        while let Some(&(max_target, sent_at)) = self.recent.front() {
            if now.duration_since(sent_at) < grace {
                break;
            }
            self.replaced = Some(self.in_force);
            self.in_force = max_target;
            self.recent.pop_front();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GRACE: Duration = Duration::from_secs(30);

    /// A larger value is an easier target.
    fn target(value: u8) -> Target {
        let mut bytes = [0; 32];
        bytes[31] = value;
        Target::from_le_bytes(bytes)
    }

    fn violation(target_value: u8, bound_value: u8) -> MaxTargetViolation {
        MaxTargetViolation {
            target: target(target_value),
            bound: target(bound_value),
        }
    }

    fn secs(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    #[test]
    fn targets_above_the_open_max_target_violate_the_bound() {
        let now = Instant::now();
        let mut bound = UpstreamMaxTarget::new(target(100));

        assert_eq!(bound.on_set_target(target(100), now, GRACE), Ok(()));
        assert_eq!(bound.on_set_target(target(10), now, GRACE), Ok(()));
        assert_eq!(
            bound.on_set_target(target(101), now, GRACE),
            Err(violation(101, 100))
        );
    }

    #[test]
    fn the_latest_value_is_the_last_one_sent_until_it_is_rejected() {
        let now = Instant::now();
        let mut bound = UpstreamMaxTarget::new(target(100));
        assert_eq!(bound.latest(), target(100));

        bound.on_update_channel(target(50), now, GRACE);
        assert_eq!(bound.latest(), target(50));
        bound.on_update_channel(target(80), now + GRACE, GRACE);
        assert_eq!(bound.latest(), target(80));

        // 50 is in force by now, so the rejection leaves it there.
        bound.on_update_channel_error(now + GRACE, GRACE);
        assert_eq!(bound.latest(), target(50));
    }

    #[test]
    fn a_crossing_set_target_is_tolerated_during_the_grace_period() {
        let now = Instant::now();
        let mut bound = UpstreamMaxTarget::new(target(100));
        bound.on_update_channel(target(50), now, GRACE);

        // Possibly sent before the upstream accepted 50.
        assert_eq!(bound.on_set_target(target(80), now, GRACE), Ok(()));
        // Above the previous value, so a violation even during the grace period.
        assert_eq!(
            bound.on_set_target(target(150), now, GRACE),
            Err(violation(150, 100))
        );
    }

    #[test]
    fn a_set_target_within_the_lower_value_does_not_end_the_grace_period() {
        let now = Instant::now();
        let mut bound = UpstreamMaxTarget::new(target(100));
        bound.on_update_channel(target(50), now, GRACE);

        // Both may have been sent before the upstream accepted 50, while its bound was 100.
        assert_eq!(bound.on_set_target(target(40), now, GRACE), Ok(()));
        assert_eq!(bound.on_set_target(target(80), now, GRACE), Ok(()));
        // Once the grace period runs out, 50 is in force.
        assert_eq!(
            bound.on_set_target(target(80), now + GRACE, GRACE),
            Err(violation(80, 50))
        );
    }

    #[test]
    fn a_rejected_change_keeps_the_previous_value() {
        let now = Instant::now();
        let mut bound = UpstreamMaxTarget::new(target(100));
        bound.on_update_channel(target(50), now, GRACE);

        bound.on_update_channel_error(now, GRACE);
        assert_eq!(bound.on_set_target(target(80), now + GRACE, GRACE), Ok(()));
        assert_eq!(
            bound.on_set_target(target(101), now + GRACE, GRACE),
            Err(violation(101, 100))
        );
    }

    #[test]
    fn a_higher_value_is_in_force_once_the_grace_period_runs_out() {
        let now = Instant::now();
        let mut bound = UpstreamMaxTarget::new(target(50));
        bound.on_update_channel(target(80), now, GRACE);

        // The upstream may already have accepted 80.
        assert_eq!(bound.on_set_target(target(70), now, GRACE), Ok(()));
        assert_eq!(bound.on_set_target(target(80), now + GRACE, GRACE), Ok(()));
        assert_eq!(
            bound.on_set_target(target(81), now + GRACE, GRACE),
            Err(violation(81, 80))
        );
    }

    #[test]
    fn a_rejected_higher_value_keeps_the_previous_one() {
        let now = Instant::now();
        let mut bound = UpstreamMaxTarget::new(target(50));
        bound.on_update_channel(target(80), now, GRACE);

        bound.on_update_channel_error(now, GRACE);
        assert_eq!(
            bound.on_set_target(target(70), now, GRACE),
            Err(violation(70, 50))
        );
    }

    #[test]
    fn changes_within_the_grace_period_are_bound_by_the_easiest() {
        let now = Instant::now();
        let mut bound = UpstreamMaxTarget::new(target(100));
        bound.on_update_channel(target(80), now, GRACE);
        bound.on_update_channel(target(50), now + secs(10), GRACE);

        // The upstream may not have processed either change yet.
        assert_eq!(
            bound.on_set_target(target(100), now + secs(20), GRACE),
            Ok(())
        );
        // It had the grace period to process 80, but maybe not 50.
        assert_eq!(
            bound.on_set_target(target(81), now + secs(30), GRACE),
            Err(violation(81, 80))
        );
        // It had the grace period to process both.
        assert_eq!(
            bound.on_set_target(target(51), now + secs(40), GRACE),
            Err(violation(51, 50))
        );
    }

    #[test]
    fn frequent_changes_do_not_keep_values_older_than_the_grace_period() {
        let now = Instant::now();
        let mut bound = UpstreamMaxTarget::new(target(100));
        for (sent_after, value) in [(0, 80), (10, 60), (20, 70), (30, 50), (40, 65)] {
            bound.on_update_channel(target(value), now + secs(sent_after), GRACE);
        }

        // 80 and 60 were sent a grace period ago, so 60 is in force; 70, 50 and 65 may not be
        // processed yet. The 100 the channel started from no longer applies.
        assert_eq!(
            bound.on_set_target(target(95), now + secs(40), GRACE),
            Err(violation(95, 70))
        );
    }

    #[test]
    fn a_rejection_among_several_changes_keeps_the_easiest_until_the_next_change() {
        let now = Instant::now();
        let mut bound = UpstreamMaxTarget::new(target(100));
        bound.on_update_channel(target(80), now, GRACE);
        bound.on_update_channel(target(50), now + secs(10), GRACE);

        // Either change may have been rejected.
        bound.on_update_channel_error(now + secs(15), GRACE);
        assert_eq!(
            bound.on_set_target(target(100), now + secs(60), GRACE),
            Ok(())
        );

        bound.on_update_channel(target(40), now + secs(60), GRACE);
        assert_eq!(
            bound.on_set_target(target(41), now + secs(90), GRACE),
            Err(violation(41, 40))
        );
    }

    #[test]
    fn a_rejection_after_the_grace_period_restores_the_replaced_value() {
        let now = Instant::now();
        let mut bound = UpstreamMaxTarget::new(target(100));
        bound.on_update_channel(target(50), now, GRACE);

        // 50 was put in force when its grace period ran out, and is rejected a second later.
        bound.on_update_channel_error(now + secs(31), GRACE);
        assert_eq!(
            bound.on_set_target(target(80), now + secs(40), GRACE),
            Ok(())
        );
        assert_eq!(
            bound.on_set_target(target(101), now + secs(40), GRACE),
            Err(violation(101, 100))
        );
    }

    #[test]
    fn a_higher_value_rejected_after_the_grace_period_stays_in_force() {
        let now = Instant::now();
        let mut bound = UpstreamMaxTarget::new(target(50));
        bound.on_update_channel(target(80), now, GRACE);

        // The rejection may be of 80 or of an earlier value, so the easier of 80 and 50 stays.
        bound.on_update_channel_error(now + secs(31), GRACE);
        assert_eq!(
            bound.on_set_target(target(70), now + secs(40), GRACE),
            Ok(())
        );
        assert_eq!(
            bound.on_set_target(target(81), now + secs(40), GRACE),
            Err(violation(81, 80))
        );
    }

    #[test]
    fn a_target_above_a_lower_value_is_a_violation_until_its_late_rejection_arrives() {
        let now = Instant::now();
        let mut bound = UpstreamMaxTarget::new(target(100));
        bound.on_update_channel(target(50), now, GRACE);

        // Nothing tells that the upstream is about to reject 50.
        assert_eq!(
            bound.on_set_target(target(80), now + GRACE, GRACE),
            Err(violation(80, 50))
        );
    }

    #[test]
    fn a_rejection_is_attributed_to_the_value_within_its_grace_period() {
        let now = Instant::now();
        let mut bound = UpstreamMaxTarget::new(target(100));
        bound.on_update_channel(target(50), now, GRACE);
        bound.on_update_channel(target(40), now + secs(35), GRACE);

        // Taken as the rejection of 40, although it may be the late rejection of 50.
        bound.on_update_channel_error(now + secs(36), GRACE);
        assert_eq!(
            bound.on_set_target(target(50), now + secs(36), GRACE),
            Ok(())
        );
        assert_eq!(
            bound.on_set_target(target(80), now + secs(36), GRACE),
            Err(violation(80, 50))
        );
    }
}
