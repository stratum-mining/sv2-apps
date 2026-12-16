//! Defaults for the settings that more than one application lets a configuration file leave out.
//!
//! Each function is for a field's `#[serde(default = "...")]`.

use crate::utils::types::{SUPPORTED_PROTOCOL_VERSION, SharesPerMinute};

/// The shares per minute an application aims for on a channel when its configuration file does
/// not say.
pub const DEFAULT_SHARES_PER_MINUTE: SharesPerMinute = 6.0;

/// The lowest and the highest protocol version an application supports when its configuration
/// file does not say: [`SUPPORTED_PROTOCOL_VERSION`], the only one there is.
pub fn default_protocol_version() -> u16 {
    SUPPORTED_PROTOCOL_VERSION
}
