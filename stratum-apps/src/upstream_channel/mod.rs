//! Keeps a proxy's downstream channels in line with the upstream channel they run on.
//!
//! Covers the hashrate and `max_target` of the `UpdateChannel` the proxy sends for its downstream
//! channels, the bound the upstream's `SetTarget` has to respect, and the target each downstream
//! works at.

mod max_target;

pub use max_target::{MAX_TARGET_GRACE_PERIOD, MaxTargetViolation, UpstreamMaxTarget};

use crate::utils::types::Hashrate;
use stratum_core::bitcoin::Target;

/// The nominal hashrate and `max_target` to ask an upstream channel for, given the nominal
/// hashrate of every downstream channel working on it and the target vardiff wants for it: their
/// total hashrate, saturated at `Hashrate::MAX`, and the hardest of those targets. The targets are
/// compared as numbers, not as their serialized bytes.
///
/// The target a downstream works at follows the upstream channel's (see [`downstream_target`]),
/// so passing it instead of the vardiff target would ask the upstream for its own target.
///
/// With no downstream channel, the result is a hashrate of 0 and the easiest `max_target`.
pub fn upstream_channel_update(
    channels: impl IntoIterator<Item = (Hashrate, Target)>,
) -> (Hashrate, Target) {
    let (hashrate, max_target) = channels.into_iter().fold(
        (0.0, Target::from_le_bytes([0xff; 32])),
        |(hashrate, max_target), (channel_hashrate, channel_target)| {
            (hashrate + channel_hashrate, max_target.min(channel_target))
        },
    );
    // Each channel hashrate is finite, but the sum can leave the f32 range, and a non-finite
    // hashrate cannot go out in the upstream `UpdateChannel`.
    (hashrate.min(Hashrate::MAX), max_target)
}

/// The target a downstream works at: the easier of `vardiff_target`, the target vardiff wants for
/// it, and `upstream_target`, the target of the upstream channel its shares go to. A larger target
/// is easier.
///
/// A downstream working at this target never works at a difficulty harder than the upstream
/// channel's, so it never discards a share the upstream would credit, even while the upstream
/// ignores or has not yet processed the `max_target` it was sent.
pub fn downstream_target(vardiff_target: Target, upstream_target: Target) -> Target {
    vardiff_target.max(upstream_target)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Two targets whose little-endian bytes order the other way round: the first byte of `hard`
    // is larger, but `easy` is the larger number.
    fn easy_and_hard() -> (Target, Target) {
        let mut easy = [0u8; 32];
        easy[31] = 1;
        let mut hard = [0u8; 32];
        hard[0] = 0xff;
        assert!(easy < hard);
        let (easy, hard) = (Target::from_le_bytes(easy), Target::from_le_bytes(hard));
        assert!(hard < easy);
        (easy, hard)
    }

    #[test]
    fn upstream_channel_update_asks_for_the_numerically_hardest_target() {
        let (easy, hard) = easy_and_hard();

        let (hashrate, max_target) = upstream_channel_update([(10.0, easy), (5.0, hard)]);
        assert_eq!(hashrate, 15.0);
        assert_eq!(max_target, hard);
    }

    // Two hashrates near the top of the f32 range sum past it. The update sent upstream must stay
    // representable.
    #[test]
    fn upstream_channel_update_saturates_a_total_past_the_f32_range() {
        let target = Target::from_le_bytes([0xff; 32]);
        let (hashrate, _) =
            upstream_channel_update([(Hashrate::MAX, target), (Hashrate::MAX, target)]);

        assert_eq!(hashrate, Hashrate::MAX);
    }

    #[test]
    fn upstream_channel_update_without_channels_asks_for_nothing() {
        assert_eq!(
            upstream_channel_update([]),
            (0.0, Target::from_le_bytes([0xff; 32]))
        );
    }

    #[test]
    fn downstream_target_is_the_numerically_easier_one() {
        let (easy, hard) = easy_and_hard();

        assert_eq!(downstream_target(hard, easy), easy);
        assert_eq!(downstream_target(easy, hard), easy);
    }
}
