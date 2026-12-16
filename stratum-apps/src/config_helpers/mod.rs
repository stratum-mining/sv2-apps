//! Configuration management helpers for SV2 applications
//!
//! This module provides utilities for:
//! - Parsing configuration files (TOML, etc.)
//! - Handling coinbase output specifications
//! - Setting up logging and tracing
//!
//! Originally from the `config_helpers_sv2` crate.

mod coinbase_output;
pub use coinbase_output::{
    CoinbaseRewardScript, Error as CoinbaseOutputError, opt_reward_script_from_toml,
};

mod defaults;
pub use defaults::{
    DEFAULT_SHARE_BATCH_SIZE, DEFAULT_SHARES_PER_MINUTE, default_protocol_version,
    default_share_batch_size, default_shares_per_minute,
};

pub mod logging;

mod loader;
pub use ext_config::ConfigError;
pub use loader::load_config;

mod toml;
pub use toml::{duration_from_toml, opt_path_from_toml, user_identity_from_toml};
