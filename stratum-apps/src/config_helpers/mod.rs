//! Configuration management helpers for SV2 applications
//!
//! This module provides utilities for:
//! - Parsing configuration files (TOML, etc.)
//! - Handling coinbase output specifications
//! - Setting up logging and tracing
//!
//! Originally from the `config_helpers_sv2` crate.

mod coinbase_output;
pub use coinbase_output::{CoinbaseRewardScript, Error as CoinbaseOutputError};

mod defaults;
pub use defaults::{DEFAULT_SHARES_PER_MINUTE, default_protocol_version};

pub mod logging;

mod loader;
pub use ext_config::ConfigError;
pub use loader::load_config;

mod toml;
pub use toml::{duration_from_toml, opt_path_from_toml, user_identity_from_toml};
