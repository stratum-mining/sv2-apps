//! ## Configuration Module
//!
//! Defines [`PoolConfig`], the configuration structure for the Pool, along with its supporting
//! types.
//!
//! This module handles:
//! - Initializing [`PoolConfig`]
//! - Managing [`TemplateProviderType`], [`ResponderCredentials`], [`CoinbaseRewardScript`], and
//!   [`ConnectionConfig`]
//! - Validating and converting coinbase outputs
use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
};

pub use jd_server_sv2::config::{JDSConfig, JDSPartialConfig};
use stratum_apps::{
    config_helpers::{CoinbaseRewardScript, opt_path_from_toml, opt_reward_script_from_toml},
    network_helpers::ResponderCredentials,
    stratum_core::bitcoin::{Amount, TxOut},
    tp_type::TemplateProviderType,
    utils::types::{SharesBatchSize, SharesPerMinute},
};

use crate::error::PoolErrorKind;

/// Configuration for the Pool, including connection, Noise credentials, and coinbase settings.
#[derive(Clone, Debug, serde::Deserialize)]
pub struct PoolConfig {
    listen_address: SocketAddr,
    template_provider_type: TemplateProviderType,
    /// Static key and certificate presented to downstreams in the Noise handshake; see
    /// [`ResponderCredentials`] for the fields that select it.
    #[serde(flatten)]
    credentials: ResponderCredentials,
    /// The script the block reward is paid to, unless a miner's `user_identity` says otherwise.
    /// Without one the Pool is not configured, and runs without mining.
    #[serde(default, deserialize_with = "opt_reward_script_from_toml")]
    coinbase_reward_script: Option<CoinbaseRewardScript>,
    /// A string identifying this Pool, which goes in the coinbase of its jobs. Defaults to none.
    #[serde(default)]
    pool_signature: String,
    /// Defaults to 6.
    #[serde(default = "default_shares_per_minute")]
    shares_per_minute: SharesPerMinute,
    /// Defaults to 10.
    #[serde(default = "default_share_batch_size")]
    share_batch_size: SharesBatchSize,
    #[serde(default, deserialize_with = "opt_path_from_toml")]
    log_file: Option<PathBuf>,
    #[serde(default)]
    server_id: u8,
    #[serde(default)]
    supported_extensions: Vec<u16>,
    #[serde(default)]
    required_extensions: Vec<u16>,
    #[serde(default)]
    monitoring_address: Option<SocketAddr>,
    #[serde(default)]
    jds: Option<JDSPartialConfig>,
    #[serde(default)]
    monitoring_cache_refresh_secs: Option<u64>,
    /// Past jobs retained per channel for late-share validation.
    ///
    /// `None` (the default) and `Some(0)` both select the `channels_sv2` default. It is a
    /// retention window — `cap / job rate` — and the rate is this deployment's, which is why it
    /// is settable here; see `channels_sv2` for sizing.
    ///
    /// Do not lower it on a pool serving job-declaration clients: each accepted
    /// `SetCustomMiningJob` retires the active job, so the rate is the client's, not this pool's.
    #[serde(default)]
    max_past_jobs: Option<usize>,
}

/// Default value used by [`PoolConfig::shares_per_minute`] when the config file does not specify
/// one.
pub const DEFAULT_SHARES_PER_MINUTE: SharesPerMinute = 6.0;

fn default_shares_per_minute() -> SharesPerMinute {
    DEFAULT_SHARES_PER_MINUTE
}

/// Default value used by [`PoolConfig::share_batch_size`] when the config file does not specify
/// one.
pub const DEFAULT_SHARE_BATCH_SIZE: SharesBatchSize = 10;

fn default_share_batch_size() -> SharesBatchSize {
    DEFAULT_SHARE_BATCH_SIZE
}

impl PoolConfig {
    /// Creates a new instance of the [`PoolConfig`].
    ///
    /// # Panics
    ///
    /// Panics if `coinbase_reward_script` is empty.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        pool_connection: ConnectionConfig,
        template_provider_type: TemplateProviderType,
        credentials: ResponderCredentials,
        coinbase_reward_script: CoinbaseRewardScript,
        shares_per_minute: SharesPerMinute,
        share_batch_size: SharesBatchSize,
        server_id: u8,
        supported_extensions: Vec<u16>,
        required_extensions: Vec<u16>,
        monitoring_address: Option<SocketAddr>,
        monitoring_cache_refresh_secs: Option<u64>,
        jds: Option<JDSPartialConfig>,
    ) -> Self {
        Self {
            listen_address: pool_connection.listen_address,
            template_provider_type,
            credentials,
            coinbase_reward_script: Some(coinbase_reward_script),
            pool_signature: pool_connection.signature,
            shares_per_minute,
            share_batch_size,
            max_past_jobs: None,
            log_file: None,
            server_id,
            supported_extensions,
            required_extensions,
            monitoring_address,
            monitoring_cache_refresh_secs,
            jds,
        }
    }

    /// Returns the payout script, if one is configured.
    pub fn coinbase_reward_script(&self) -> Option<&CoinbaseRewardScript> {
        self.coinbase_reward_script.as_ref()
    }

    /// Returns Pool listenining address.
    pub fn listen_address(&self) -> &SocketAddr {
        &self.listen_address
    }

    /// Static key and certificate presented to downstreams in the Noise handshake.
    pub fn responder_credentials(&self) -> &ResponderCredentials {
        &self.credentials
    }

    /// Returns the Pool signature.
    pub fn pool_signature(&self) -> &String {
        &self.pool_signature
    }

    /// Returns the Template Provider type.
    pub fn template_provider_type(&self) -> &TemplateProviderType {
        &self.template_provider_type
    }

    /// Returns the share batch size.
    pub fn share_batch_size(&self) -> usize {
        self.share_batch_size
    }

    /// Past jobs retained per channel, or `None` to use the `channels_sv2` default.
    pub fn max_past_jobs(&self) -> Option<usize> {
        self.max_past_jobs
    }

    /// Overrides the retained past-jobs cap. Mainly for tests and A/B deployments that vary
    /// it between otherwise-identical instances.
    pub fn set_max_past_jobs(&mut self, max_past_jobs: Option<usize>) {
        self.max_past_jobs = max_past_jobs;
    }

    /// Returns the shares per minute.
    pub fn shares_per_minute(&self) -> f32 {
        self.shares_per_minute
    }

    /// Returns the supported extensions.
    pub fn supported_extensions(&self) -> &[u16] {
        &self.supported_extensions
    }

    /// Returns the required extensions.
    pub fn required_extensions(&self) -> &[u16] {
        &self.required_extensions
    }

    /// Sets the log directory.
    pub fn set_log_dir(&mut self, log_dir: Option<PathBuf>) {
        if let Some(dir) = log_dir {
            self.log_file = Some(dir);
        }
    }
    /// Returns the log directory.
    pub fn log_dir(&self) -> Option<&Path> {
        self.log_file.as_deref()
    }

    /// Returns the server id.
    pub fn server_id(&self) -> u8 {
        self.server_id
    }

    /// The coinbase output that pays the configured payout script, if one is configured.
    pub fn get_txout(&self) -> Option<TxOut> {
        self.coinbase_reward_script.as_ref().map(|script| TxOut {
            value: Amount::from_sat(0),
            script_pubkey: script.script_pubkey(),
        })
    }

    /// Returns the monitoring address (optional).
    pub fn monitoring_address(&self) -> Option<SocketAddr> {
        self.monitoring_address
    }

    /// Returns the monitoring cache refresh interval in seconds.
    pub fn monitoring_cache_refresh_secs(&self) -> Option<u64> {
        self.monitoring_cache_refresh_secs
    }

    /// Builds a complete [`JDSConfig`] from the partial `[jds]` TOML section
    /// plus shared fields inherited from Pool config.
    ///
    /// Returns `Ok(None)` when the `[jds]` TOML section is absent, or when there is no payout
    /// script, without which the Pool does not mine.
    #[allow(clippy::result_large_err)]
    pub fn build_jds_config(&self) -> Result<Option<JDSConfig>, PoolErrorKind> {
        let (Some(jds_partial), Some(coinbase_reward_script)) =
            (self.jds.clone(), self.coinbase_reward_script.clone())
        else {
            return Ok(None);
        };

        let jds_config = JDSConfig::from_partial(
            jds_partial,
            self.credentials.clone(),
            coinbase_reward_script,
        );

        Ok(Some(jds_config))
    }
}

/// Connection settings for the Pool listener.
pub struct ConnectionConfig {
    listen_address: SocketAddr,
    signature: String,
}

impl ConnectionConfig {
    pub fn new(listen_address: SocketAddr, signature: String) -> Self {
        Self {
            listen_address,
            signature,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stratum_apps::config_helpers::{ConfigError, load_config};

    /// Loads `toml` through the SAME loader the binary uses — not a bare `toml::from_str`. That
    /// way the tests cover serde attributes, the env-override layer and the enum handling, rather
    /// than just the struct definition.
    fn load(toml: &str, name: &str) -> Result<PoolConfig, ConfigError> {
        let path = std::env::temp_dir().join(format!("pool-config-{name}.toml"));
        std::fs::write(&path, toml).expect("write temp config");
        let config = load_config(&path, "POOL_TEST_UNUSED", &[], &["template_provider_type"]);
        let _ = std::fs::remove_file(&path);
        config
    }

    /// Loads a minimal pool config with `extra` spliced in, so each test varies exactly one
    /// thing.
    fn load_with(extra: &str, name: &str) -> PoolConfig {
        let toml = format!(
            r#"
listen_address = "0.0.0.0:34254"
static_private_key = "2Zdzjqd9c7EB4C9FBuqyDNzErruL4DNrJHoL5jhdE6QVArUTR8"
certificate = "11HpWbvGUzBwSTTVZMX6Dc1bVAupxFfvzkFqWfcQzXwVWWeCFQ6rQTDtrNbv4ncSx11gBb1trRbuhuCuXNptqbQBHnyx4VJKULV9e4AWew"
authority_public_key = "9auqWEzQDVyd2oe1JVGFLMLHZtCo2FFqZwtKA5gd9xbuEu7PH72"
coinbase_reward_script = "addr(tb1qa0sm0hxzj0x25rh8gw5xlzwlsfvvyz8u96w3p8)"
pool_signature = "test"
shares_per_minute = 6.0
share_batch_size = 10
{extra}

[template_provider_type.Sv2Tp]
address = "127.0.0.1:8442"
public_key = "9auqWEzQDVyd2oe1JVGFLMLHZtCo2FFqZwtKA5gd9xbuEu7PH72"
"#
        );
        load(&toml, name).expect("config loads")
    }

    // What only the host knows: where the Pool listens, its keys, and where its templates come
    // from.
    const HOST_SETTINGS: &str = r#"
        listen_address = "127.0.0.1:34254"
        static_private_key = "2Zdzjqd9c7EB4C9FBuqyDNzErruL4DNrJHoL5jhdE6QVArUTR8"
        certificate = "11HpWbvGUzBwSTTVZMX6Dc1bVAupxFfvzkFqWfcQzXwVWWeCFQ6rQTDtrNbv4ncSx11gBb1trRbuhuCuXNptqbQBHnyx4VJKULV9e4AWew"

        [template_provider_type.BitcoinCoreIpc]
        network = "regtest"
        "#;

    #[test]
    fn only_the_host_settings_are_required() {
        let config = load(HOST_SETTINGS, "host-settings").unwrap();

        assert!(config.get_txout().is_none());
        assert_eq!(config.pool_signature(), "");
        assert_eq!(config.shares_per_minute(), 6.0);
        assert_eq!(config.share_batch_size(), 10);
    }

    #[test]
    fn only_an_empty_payout_script_counts_as_left_out() {
        let with_script = |script: &str| {
            load(
                &format!("coinbase_reward_script = \"{script}\"\n{HOST_SETTINGS}"),
                "payout-script",
            )
        };
        assert!(with_script("").unwrap().get_txout().is_none());
        let script = "addr(tb1qa0sm0hxzj0x25rh8gw5xlzwlsfvvyz8u96w3p8)";
        assert!(with_script(script).unwrap().get_txout().is_some());
        assert!(with_script("addr(nonsense)").is_err());
    }

    #[test]
    fn max_past_jobs_defaults_to_none_when_absent() {
        // Absent must mean "use the library default", not 0: a zero cap would evict the job
        // that just retired and reject the most common late share as invalid-job-id.
        assert_eq!(load_with("", "absent").max_past_jobs(), None);
    }

    #[test]
    fn max_past_jobs_is_read_from_config() {
        // The A/B deployment varies this single value between otherwise-identical pools, so
        // it has to survive loading verbatim.
        assert_eq!(
            load_with("max_past_jobs = 2", "set").max_past_jobs(),
            Some(2)
        );
    }

    #[test]
    fn max_past_jobs_setter_overrides() {
        let mut cfg = load_with("", "setter");
        cfg.set_max_past_jobs(Some(50));
        assert_eq!(cfg.max_past_jobs(), Some(50));
    }
}
