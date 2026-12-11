pub mod log_format;
pub mod protocol_message_type;
pub mod shutdown;
pub mod types;
pub mod user_identity;

use stratum_core::{
    bitcoin::Target,
    channels_sv2::target::hash_rate_to_target,
    mining_sv2::{
        ERROR_CODE_OPEN_MINING_CHANNEL_INVALID_NOMINAL_HASHRATE,
        ERROR_CODE_OPEN_MINING_CHANNEL_MAX_TARGET_OUT_OF_RANGE,
    },
};

/// Draws the seed of an `ExtranonceAllocator` from the thread-local CSPRNG, which the operating
/// system seeds.
///
/// The allocator derives the `extranonce_prefix` of each channel from its seed, and no client
/// may be able to predict those, so every allocator gets a seed of its own from here.
#[cfg(feature = "std")]
pub fn extranonce_allocator_seed() -> [u8; 16] {
    rand::random()
}

/// The error code that a server channel refuses an `OpenStandardMiningChannel` or an
/// `OpenExtendedMiningChannel` with because of its `max_target` or its `nominal_hash_rate`, or
/// `None` if it accepts both.
///
/// To be asked before an extranonce prefix is allocated for the request: the allocator keeps
/// the prefix of a refused request reserved like any other one that is dropped.
pub fn open_channel_refusal(
    max_target: &Target,
    nominal_hash_rate: f32,
    shares_per_minute: f32,
) -> Option<&'static str> {
    if *max_target == Target::ZERO {
        Some(ERROR_CODE_OPEN_MINING_CHANNEL_MAX_TARGET_OUT_OF_RANGE)
    } else if hash_rate_to_target(nominal_hash_rate.into(), shares_per_minute.into()).is_err() {
        Some(ERROR_CODE_OPEN_MINING_CHANNEL_INVALID_NOMINAL_HASHRATE)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_channel_refusal_by_max_target_and_nominal_hash_rate() {
        let max_target = Target::MAX;
        for accepted in [1e12, 0.0, f32::MIN_POSITIVE / 2.0, f32::MAX] {
            assert_eq!(
                open_channel_refusal(&max_target, accepted, 6.0),
                None,
                "{accepted}"
            );
        }
        for refused in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -1.0, -0.0] {
            assert_eq!(
                open_channel_refusal(&max_target, refused, 6.0),
                Some(ERROR_CODE_OPEN_MINING_CHANNEL_INVALID_NOMINAL_HASHRATE),
                "{refused}"
            );
        }
        // the max target is looked at first
        assert_eq!(
            open_channel_refusal(&Target::ZERO, f32::NAN, 6.0),
            Some(ERROR_CODE_OPEN_MINING_CHANNEL_MAX_TARGET_OUT_OF_RANGE)
        );
    }
}
