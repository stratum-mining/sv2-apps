use serde::Deserialize;
use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    str::FromStr,
};
use stratum_apps::{
    config_helpers::{CoinbaseRewardScript, opt_path_from_toml, user_identity_from_toml},
    key_utils::Secp256k1PublicKey,
    network_helpers::ResponderCredentials,
    stratum_core::{
        bitcoin::{Amount, TxOut},
        channels_sv2::{
            MAX_SCRIPT_SIG_SIZE, extranonce_manager::MAX_EXTRANONCE_LEN,
            server::jobs::factory::JobFactory,
        },
    },
    tp_type::TemplateProviderType,
    utils::types::{SharesBatchSize, SharesPerMinute},
};

use crate::error::JDCErrorKind;

#[derive(Debug, Deserialize, Clone)]
pub struct JobDeclaratorClientConfig {
    // The address on which the JDC will listen for incoming connections when acting as an
    // upstream.
    listening_address: SocketAddr,
    // The maximum supported SV2 protocol version.
    max_supported_version: u16,
    // The minimum supported SV2 protocol version.
    min_supported_version: u16,
    /// Static key and certificate presented to downstreams in the Noise handshake; see
    /// [`ResponderCredentials`] for the fields that select it.
    #[serde(flatten)]
    credentials: ResponderCredentials,
    /// The template provider type that this JDC will use.
    template_provider_type: TemplateProviderType,
    /// A list of upstream Job Declarator Servers (JDS) that this JDC can connect to.
    /// JDC can fallover between these upstreams.
    upstreams: Vec<Upstream>,
    /// This is only used during solo-mining.
    pub coinbase_reward_script: CoinbaseRewardScript,
    /// Miner tag written into every coinbase scriptSig (`Sv2//<jdc_signature>/`).
    ///
    /// [`Self::validate_jdc_signature`] refuses a value that leaves no room for one.
    jdc_signature: String,
    /// The path to the log file where JDC will write logs.
    #[serde(default, deserialize_with = "opt_path_from_toml")]
    log_file: Option<PathBuf>,
    /// Shares per minute
    shares_per_minute: SharesPerMinute,
    /// share batch size
    share_batch_size: SharesBatchSize,
    /// Past jobs retained per channel for late-share validation.
    ///
    /// `None` and `Some(0)` both select the `channels_sv2` default. It is a retention window —
    /// `cap / job rate` — and here the rate is this JDC's own, both toward upstream and toward
    /// its downstreams; see `channels_sv2` for sizing.
    #[serde(default)]
    max_past_jobs: Option<usize>,
    /// JDC mode: FullTemplate, CoinbaseOnly, or SoloMining
    #[serde(deserialize_with = "deserialize_jdc_mode", default)]
    pub mode: ConfigJDCMode,
    /// Protocol extensions JDC agrees to use with its Pool when the Pool requires them. JDC moves
    /// to the next upstream when the Pool requires one that isn't here.
    #[serde(default)]
    supported_extensions: Vec<u16>,
    /// Protocol extensions JDC requires its Pool to support. JDC asks the Pool for them, and moves
    /// to the next upstream when the Pool doesn't support them all.
    #[serde(default)]
    required_extensions: Vec<u16>,
    /// Protocol extensions JDC grants a downstream that asks for them.
    #[serde(default)]
    supported_downstream_extensions: Vec<u16>,
    /// Protocol extensions every downstream must ask for. JDC refuses a downstream that leaves one
    /// out, and disconnects it.
    #[serde(default)]
    required_downstream_extensions: Vec<u16>,
    /// Optional monitoring server bind address
    #[serde(default)]
    monitoring_address: Option<SocketAddr>,
    #[serde(default)]
    monitoring_cache_refresh_secs: Option<u64>,
    #[serde(default)]
    miner_telemetry: MinerTelemetryConfig,
    /// Minimum rollable extranonce bytes JDC reserves for future extended downstreams on its
    /// single upstream channel (fixed at first open). Defaults to
    /// [`DEFAULT_RESERVED_DOWNSTREAM_ROLLABLE_EXTRANONCE_SIZE`] (8) when omitted; set higher if
    /// downstreams may request more.
    #[serde(default = "default_reserved_downstream_rollable_extranonce_size")]
    reserved_downstream_rollable_extranonce_size: u8,
}

#[derive(Debug, Deserialize, Clone, Default)]
pub struct MinerTelemetryConfig {
    /// Private IPv4 CIDRs to scan for miner management interfaces.
    #[serde(default)]
    pub cidrs: Vec<String>,
}

/// Default value used by
/// [`JobDeclaratorClientConfig::reserved_downstream_rollable_extranonce_size`]
/// when the config file does not specify one.
pub const DEFAULT_RESERVED_DOWNSTREAM_ROLLABLE_EXTRANONCE_SIZE: u8 = 8;

fn default_reserved_downstream_rollable_extranonce_size() -> u8 {
    DEFAULT_RESERVED_DOWNSTREAM_ROLLABLE_EXTRANONCE_SIZE
}

impl JobDeclaratorClientConfig {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        listening_address: SocketAddr,
        protocol_config: ProtocolConfig,
        shares_per_minute: SharesPerMinute,
        shares_batch_size: SharesBatchSize,
        credentials: ResponderCredentials,
        template_provider_type: TemplateProviderType,
        upstreams: Vec<Upstream>,
        jdc_signature: String,
        jdc_mode: Option<ConfigJDCMode>,
        supported_extensions: Vec<u16>,
        required_extensions: Vec<u16>,
        monitoring_address: Option<SocketAddr>,
        monitoring_cache_refresh_secs: Option<u64>,
        reserved_downstream_rollable_extranonce_size: Option<u8>,
    ) -> Self {
        Self {
            listening_address,
            // Programmatic construction takes the library default; use
            // `set_max_past_jobs` to override, as the file-based path does via serde.
            max_past_jobs: None,
            max_supported_version: protocol_config.max_supported_version,
            min_supported_version: protocol_config.min_supported_version,
            credentials,
            template_provider_type,
            upstreams,
            coinbase_reward_script: protocol_config.coinbase_reward_script,
            jdc_signature,
            log_file: None,
            shares_per_minute,
            share_batch_size: shares_batch_size,
            mode: jdc_mode.unwrap_or_default(),
            supported_extensions,
            required_extensions,
            // Programmatic construction negotiates no extensions with downstreams; use
            // `set_downstream_extensions` to set them, as the file-based path does via serde.
            supported_downstream_extensions: Vec::new(),
            required_downstream_extensions: Vec::new(),
            monitoring_address,
            monitoring_cache_refresh_secs,
            miner_telemetry: MinerTelemetryConfig::default(),
            reserved_downstream_rollable_extranonce_size:
                reserved_downstream_rollable_extranonce_size
                    .unwrap_or(DEFAULT_RESERVED_DOWNSTREAM_ROLLABLE_EXTRANONCE_SIZE),
        }
    }

    /// Returns the monitoring server bind address (if enabled)
    pub fn monitoring_address(&self) -> Option<SocketAddr> {
        self.monitoring_address
    }

    /// Returns the monitoring cache refresh interval in seconds.
    pub fn monitoring_cache_refresh_secs(&self) -> Option<u64> {
        self.monitoring_cache_refresh_secs
    }

    /// Returns the miner management CIDRs used for telemetry discovery.
    pub fn miner_telemetry_cidrs(&self) -> &[String] {
        &self.miner_telemetry.cidrs
    }

    /// Returns the listening address of the Job Declarator Client.
    pub fn listening_address(&self) -> &SocketAddr {
        &self.listening_address
    }

    /// Returns the list of upstreams.
    ///
    /// JDC will try to fallback to the next upstream in case of failure of the current one.
    pub fn upstreams(&self) -> &Vec<Upstream> {
        &self.upstreams
    }

    /// Static key and certificate presented to downstreams in the Noise handshake.
    pub fn responder_credentials(&self) -> &ResponderCredentials {
        &self.credentials
    }

    /// Returns the template provider type.
    pub fn template_provider_type(&self) -> &TemplateProviderType {
        &self.template_provider_type
    }

    /// Returns the minimum supported version.
    pub fn min_supported_version(&self) -> u16 {
        self.min_supported_version
    }

    /// Returns the maximum supported version.
    pub fn max_supported_version(&self) -> u16 {
        self.max_supported_version
    }

    /// Returns the JDC signature.
    pub fn jdc_signature(&self) -> &str {
        &self.jdc_signature
    }

    /// Refuses a `jdc_signature` that leaves no room for a coinbase scriptSig.
    ///
    /// The scriptSig holds the template's coinbase prefix (at most 8 bytes), the
    /// `Sv2//<jdc_signature>/` push, and the full extranonce, within the 100-byte consensus
    /// limit. The extranonce is taken at its protocol maximum, [`MAX_EXTRANONCE_LEN`]: a Pool
    /// may grant that, and a signature that passes here still fits it. Solo mining uses a
    /// shorter extranonce, which fits whenever this does. The pool tag is not set from this
    /// config, so only this signature is counted.
    #[allow(clippy::result_large_err)]
    pub fn validate_jdc_signature(&self) -> Result<(), JDCErrorKind> {
        if jdc_signature_fits(&self.jdc_signature) {
            return Ok(());
        }
        let limit = max_jdc_signature_len();
        Err(JDCErrorKind::Configuration(format!(
            "jdc_signature is {} bytes, over the {limit}-byte limit: a longer tag leaves no room for a coinbase scriptSig",
            self.jdc_signature.len()
        )))
    }

    pub fn get_txout(&self) -> TxOut {
        TxOut {
            value: Amount::from_sat(0),
            script_pubkey: self.coinbase_reward_script.script_pubkey(),
        }
    }

    pub fn log_file(&self) -> Option<&Path> {
        self.log_file.as_deref()
    }
    pub fn set_log_file(&mut self, log_file: Option<PathBuf>) {
        if let Some(log_file) = log_file {
            self.log_file = Some(log_file);
        }
    }

    pub fn shares_per_minute(&self) -> SharesPerMinute {
        self.shares_per_minute
    }

    pub fn share_batch_size(&self) -> SharesBatchSize {
        self.share_batch_size
    }

    /// Past jobs retained per channel, or `None` to use the `channels_sv2` default.
    pub fn max_past_jobs(&self) -> Option<usize> {
        self.max_past_jobs
    }

    /// Overrides the retained past-jobs cap. For tests and for deployments that vary it
    /// between otherwise-identical instances.
    pub fn set_max_past_jobs(&mut self, max_past_jobs: Option<usize>) {
        self.max_past_jobs = max_past_jobs;
    }

    /// Returns the extensions JDC agrees to use with its Pool when the Pool requires them.
    pub fn supported_extensions(&self) -> &[u16] {
        &self.supported_extensions
    }

    /// Returns the extensions JDC requires its Pool to support.
    pub fn required_extensions(&self) -> &[u16] {
        &self.required_extensions
    }

    /// Returns the extensions JDC grants a downstream that asks for them.
    pub fn supported_downstream_extensions(&self) -> &[u16] {
        &self.supported_downstream_extensions
    }

    /// Returns the extensions every downstream must ask for.
    pub fn required_downstream_extensions(&self) -> &[u16] {
        &self.required_downstream_extensions
    }

    /// Sets the extensions JDC grants downstreams, and those every downstream must ask for.
    pub fn set_downstream_extensions(&mut self, supported: Vec<u16>, required: Vec<u16>) {
        self.supported_downstream_extensions = supported;
        self.required_downstream_extensions = required;
    }

    /// Rollable extranonce bytes reserved for future extended downstreams (same as the config
    /// field).
    pub fn reserved_downstream_rollable_extranonce_size(&self) -> u8 {
        self.reserved_downstream_rollable_extranonce_size
    }
}

#[derive(Debug, Deserialize, Clone, Copy, Default, PartialEq)]
#[serde(rename_all = "UPPERCASE")]
pub enum ConfigJDCMode {
    #[default]
    FullTemplate,
    CoinbaseOnly,
    SoloMining,
}

impl std::str::FromStr for ConfigJDCMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_uppercase().as_str() {
            "FULLTEMPLATE" => Ok(ConfigJDCMode::FullTemplate),
            "COINBASEONLY" => Ok(ConfigJDCMode::CoinbaseOnly),
            "SOLOMINING" => Ok(ConfigJDCMode::SoloMining),
            _ => Err(format!(
                "unknown JDC mode `{s}`, expected FullTemplate, CoinbaseOnly, SoloMining"
            )),
        }
    }
}

// True when `signature` fits in a coinbase scriptSig as the miner tag, beside a
// protocol-maximum extranonce and the largest coinbase prefix the template spec allows.
fn jdc_signature_fits(signature: &str) -> bool {
    JobFactory::new(true, None, Some(signature.to_string()))
        .fits_script_sig_budget(MAX_EXTRANONCE_LEN as usize)
}

// Longest `jdc_signature`, in bytes, for which [`jdc_signature_fits`] is true.
fn max_jdc_signature_len() -> usize {
    (0..=MAX_SCRIPT_SIG_SIZE)
        .rev()
        .find(|len| jdc_signature_fits(&"x".repeat(*len)))
        .expect("an empty jdc_signature fits the coinbase scriptSig")
}

fn deserialize_jdc_mode<'de, D>(deserializer: D) -> Result<ConfigJDCMode, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let s: String = String::deserialize(deserializer)?;
    ConfigJDCMode::from_str(&s).map_err(serde::de::Error::custom)
}

/// Represent protocol versioning the JDC supports.
pub struct ProtocolConfig {
    // The maximum supported SV2 protocol version.
    max_supported_version: u16,
    // The minimum supported SV2 protocol version.
    min_supported_version: u16,
    // A coinbase output to be included in block templates.
    coinbase_reward_script: CoinbaseRewardScript,
}

impl ProtocolConfig {
    // Creates a new instance of [`ProtocolConfig`].
    pub fn new(
        max_supported_version: u16,
        min_supported_version: u16,
        coinbase_reward_script: CoinbaseRewardScript,
    ) -> Self {
        Self {
            max_supported_version,
            min_supported_version,
            coinbase_reward_script,
        }
    }
}

/// Represents necessary fields required to connect to JDS
#[derive(Debug, Deserialize, Clone)]
pub struct Upstream {
    // The public key of the upstream pool's authority for authentication.
    pub authority_pubkey: Secp256k1PublicKey,
    // The address of the upstream pool's main server.
    pub pool_address: String,
    pub pool_port: u16,
    // The network address of the JDS.
    pub jds_address: String,
    pub jds_port: u16,
    /// The account name JDC presents to this upstream.
    ///
    /// Only printable ASCII characters (`0x20` to `0x7E`) can be sent upstream. A config file
    /// that holds any other character fails to load; [`Upstream::new`] does not check.
    #[serde(deserialize_with = "user_identity_from_toml")]
    pub user_identity: String,
}

impl Upstream {
    /// Creates a new instance of [`Upstream`].
    pub fn new(
        authority_pubkey: Secp256k1PublicKey,
        pool_address: String,
        pool_port: u16,
        jds_address: String,
        jds_port: u16,
        user_identity: String,
    ) -> Self {
        Self {
            authority_pubkey,
            pool_address,
            pool_port,
            jds_address,
            jds_port,
            user_identity,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_PUBKEY: &str = "9bDuixKmZqAJnrmP746n8zU1wyAQRrus7th9dxnkPg6RzQvCnan";

    #[test]
    fn config_jdc_mode_from_str_rejects_unknown_strings() {
        let r = ConfigJDCMode::from_str("InvalidMode");
        assert!(
            r.is_err(),
            "expected Err for unknown ConfigJDCMode string, got Ok({r:?})"
        );
    }

    #[test]
    fn test_upstream_user_identity_toml_present() {
        let toml = format!(
            r#"
            authority_pubkey = "{TEST_PUBKEY}"
            pool_address = "127.0.0.1"
            pool_port = 3333
            jds_address = "127.0.0.1"
            jds_port = 3334
            user_identity = "bc1qfallback.worker"
            "#
        );
        let upstream: Upstream = toml::from_str(&toml).unwrap();
        assert_eq!(upstream.user_identity, "bc1qfallback.worker");
    }

    #[test]
    fn test_upstream_user_identity_toml_absent_is_rejected() {
        let toml = format!(
            r#"
            authority_pubkey = "{TEST_PUBKEY}"
            pool_address = "127.0.0.1"
            pool_port = 3333
            jds_address = "127.0.0.1"
            jds_port = 3334
            "#
        );
        assert!(toml::from_str::<Upstream>(&toml).is_err());
    }

    #[test]
    fn test_upstream_user_identity_toml_empty_string() {
        let toml = format!(
            r#"
            authority_pubkey = "{TEST_PUBKEY}"
            pool_address = "127.0.0.1"
            pool_port = 3333
            jds_address = "127.0.0.1"
            jds_port = 3334
            user_identity = ""
            "#
        );
        let upstream: Upstream = toml::from_str(&toml).unwrap();
        assert_eq!(upstream.user_identity, "");
    }

    #[test]
    fn test_upstream_user_identity_toml_not_printable_ascii_is_rejected() {
        let toml = format!(
            r#"
            authority_pubkey = "{TEST_PUBKEY}"
            pool_address = "127.0.0.1"
            pool_port = 3333
            jds_address = "127.0.0.1"
            jds_port = 3334
            user_identity = "josé.worker"
            "#
        );
        let error = toml::from_str::<Upstream>(&toml).unwrap_err();
        assert!(error.to_string().contains("printable ASCII"));
    }

    /// Loads a JDC config through the same loader the binary uses, with `jdc_signature` set to
    /// `signature`.
    fn load_signature(signature: &str, name: &str) -> JobDeclaratorClientConfig {
        let path = std::env::temp_dir().join(format!("jdc-config-sig-{name}.toml"));
        std::fs::write(
            &path,
            format!(
                r#"
listening_address = "0.0.0.0:34265"
max_supported_version = 2
min_supported_version = 2
static_private_key = "2Zdzjqd9c7EB4C9FBuqyDNzErruL4DNrJHoL5jhdE6QVArUTR8"
certificate = "11HpWbvGUzBwSTTVZMX6Dc1bVAupxFfvzkFqWfcQzXwVWWeCFQ6rQTDtrNbv4ncSx11gBb1trRbuhuCuXNptqbQBHnyx4VJKULV9e4AWew"
authority_public_key = "9auqWEzQDVyd2oe1JVGFLMLHZtCo2FFqZwtKA5gd9xbuEu7PH72"
coinbase_reward_script = "addr(tb1qa0sm0hxzj0x25rh8gw5xlzwlsfvvyz8u96w3p8)"
jdc_signature = "{signature}"
shares_per_minute = 6.0
share_batch_size = 10
upstreams = []

[template_provider_type.Sv2Tp]
address = "127.0.0.1:8442"
public_key = "9auqWEzQDVyd2oe1JVGFLMLHZtCo2FFqZwtKA5gd9xbuEu7PH72"
"#
            ),
        )
        .expect("write temp config");
        let cfg = stratum_apps::config_helpers::load_config(
            &path,
            "JDC_SIG_TEST_UNUSED",
            &[],
            &["template_provider_type"],
        )
        .expect("config loads");
        let _ = std::fs::remove_file(&path);
        cfg
    }

    // 100-byte scriptSig, 8-byte prefix, 8 bytes of push and `Sv2///` delimiters, 32-byte
    // protocol-maximum extranonce: 52 bytes left for `jdc_signature`. A signature of 53 to 64
    // bytes still fits JDC's 20-byte solo extranonce, and is refused here so it also fits an
    // extranonce a Pool may grant.
    const JDC_SIGNATURE_LIMIT: usize = 52;

    #[test]
    fn jdc_signature_at_the_script_sig_limit_is_accepted() {
        load_signature(&"x".repeat(JDC_SIGNATURE_LIMIT), "at-limit")
            .validate_jdc_signature()
            .expect("a jdc_signature at the limit fits");
    }

    #[test]
    fn jdc_signature_over_the_script_sig_limit_is_refused() {
        let err = load_signature(&"x".repeat(JDC_SIGNATURE_LIMIT + 1), "over-limit")
            .validate_jdc_signature()
            .expect_err("a jdc_signature over the limit is refused");
        let msg = err.to_string();
        assert!(
            msg.contains("jdc_signature"),
            "the error names the setting, got: {msg}"
        );
        assert!(
            msg.contains(&JDC_SIGNATURE_LIMIT.to_string()),
            "the error names the limit, got: {msg}"
        );
    }
}

#[cfg(test)]
mod max_past_jobs_tests {
    /// Every shipped example must document the setting, commented out.
    ///
    /// Commented out matters: it keeps the library default in force for existing
    /// deployments. Absent-means-default is also why `Some(0)` is treated as "no
    /// opinion" rather than a literal zero — a zero cap would evict the job that just
    /// retired and reject the most common late share as `invalid-job-id`.
    ///
    /// The test walks the directory rather than naming files, and asserts it found
    /// some: an earlier version named one file, guessed the name wrong, and passed by
    /// silently doing nothing.
    #[test]
    fn every_example_documents_the_cap_commented_out() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("config-examples");
        let mut checked = 0;
        let mut stack = vec![dir];
        while let Some(d) = stack.pop() {
            for entry in std::fs::read_dir(&d).expect("read config-examples") {
                let path = entry.expect("dir entry").path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().is_some_and(|e| e == "toml") {
                    let text = std::fs::read_to_string(&path).expect("read example");
                    assert!(
                        text.contains("# max_past_jobs"),
                        "{} does not document max_past_jobs (commented out)",
                        path.display()
                    );
                    checked += 1;
                }
            }
        }
        assert!(checked > 0, "no examples found — the test would be vacuous");
    }
}
