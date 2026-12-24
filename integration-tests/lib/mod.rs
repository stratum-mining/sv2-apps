use crate::{sniffer::*, sv1_minerd::MinerdProcess, template_provider::*};
use cpu_miner_sv2::config::CpuMinerSv2Config;
use interceptor::InterceptAction;
use jd_client_sv2::{JobDeclaratorClient, config::ConfigJDCMode};
use once_cell::sync::OnceCell;
use pool_sv2::PoolSv2;
use std::{
    convert::TryFrom,
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};
use stratum_apps::{
    bitcoin_core_sv2::runtime_api::BitcoinCoreVersion, config_helpers::CoinbaseRewardScript,
    key_utils::Secp256k1PublicKey, network_helpers::ResponderCredentials,
    tp_type::TemplateProviderType,
};
use tracing::Level;
use tracing_subscriber::{EnvFilter, fmt, layer::SubscriberExt, util::SubscriberInitExt};
use translator_sv2::TranslatorSv2;
use utils::{ROLE_STARTUP_DELAY, get_available_address};

pub mod interceptor;
pub mod jdc_with_mocks;
pub mod message_aggregator;
pub mod mining_device;
pub mod mocks;
pub mod prometheus_metrics_assertions;
pub mod sniffer;
pub mod sniffer_error;
pub mod sv1_minerd;
pub mod sv1_sniffer;
pub mod template_provider;
pub mod types;
pub mod utils;

/// Concurrently shuts down multiple services.
///
/// Expands to `tokio::join!` over each handle's `.shutdown()` future,
/// so all shutdowns run in parallel rather than sequentially.
#[macro_export]
macro_rules! shutdown_all {
    ($($handle:expr),+ $(,)?) => {
        tokio::join!($($handle.shutdown()),+)
    };
}

const SHARES_PER_MINUTE: f32 = 120.0;
// How long a Pool the harness starts waits before it starts mining again after an attempt that
// ended on an error, instead of the 10 seconds of a deployment.
const POOL_MINING_RESTART_FLOOR: Duration = Duration::from_secs(1);

pub const POOL_COINBASE_REWARD_ADDRESS: &str = "tb1qa0sm0hxzj0x25rh8gw5xlzwlsfvvyz8u96w3p8";
const POOL_COINBASE_REWARD_DESCRIPTOR: &str = "addr(tb1qa0sm0hxzj0x25rh8gw5xlzwlsfvvyz8u96w3p8)";
const JDC_COINBASE_REWARD_DESCRIPTOR: &str = "addr(tb1qpusf5256yxv50qt0pm0tue8k952fsu5lzsphft)";

static LOGGER: OnceCell<()> = OnceCell::new();

/// Helper to create Sv2Tp config for Pool/JDC, pinning the test authority that
/// [`TemplateProvider::start`] installs on sv2-tp.
pub fn sv2_tp_config(address: SocketAddr) -> TemplateProviderType {
    TemplateProviderType::Sv2Tp {
        address: address.to_string(),
        public_key: TEST_AUTHORITY_PUBLIC_KEY.parse().unwrap(),
    }
}

/// Helper to create BitcoinCoreIpc config with default thresholds.
pub fn ipc_config(
    data_dir: std::path::PathBuf,
    is_signet: bool,
    min_interval: Option<u8>,
) -> TemplateProviderType {
    use stratum_apps::tp_type::BitcoinNetwork;

    let network = if is_signet {
        BitcoinNetwork::Signet
    } else {
        BitcoinNetwork::Regtest
    };

    TemplateProviderType::BitcoinCoreIpc {
        network,
        data_dir: Some(data_dir),
        fee_threshold: 0,
        min_interval: min_interval.unwrap_or(5),
    }
}

/// Each test function should call `start_tracing()` to enable logging.
pub fn start_tracing() {
    LOGGER.get_or_init(|| {
        let env_filter = EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| EnvFilter::new(Level::INFO.to_string()));

        tracing_subscriber::registry()
            .with(env_filter)
            .with(fmt::layer())
            .init();
    });
}

pub fn start_sniffer(
    identifier: &str,
    upstream: SocketAddr,
    check_on_drop: bool,
    action: Vec<InterceptAction>,
    timeout: Option<u64>,
) -> (Sniffer<'_>, SocketAddr) {
    let listening_address = get_available_address();
    let sniffer = Sniffer::new(
        identifier,
        listening_address,
        upstream,
        check_on_drop,
        action,
        timeout,
    );
    sniffer.start();
    (sniffer, listening_address)
}

/// The development authority every server in the harness presents a certificate from: the roles
/// under test through [`test_responder_credentials`], sv2-tp through the key file
/// [`TemplateProvider::start`] installs. Every client pins this key.
pub const TEST_AUTHORITY_PUBLIC_KEY: &str = "9auqWEzQDVyd2oe1JVGFLMLHZtCo2FFqZwtKA5gd9xbuEu7PH72";
/// Its secret key, which is public: it issues throwaway certificates only.
pub const TEST_AUTHORITY_SECRET_KEY: &str = "mkDLTBBRxdBv998612qipDYoTK3YUrqLe8uWw7gu3iXbSrn2n";

/// What servers under test present in the Noise handshake: a throwaway static key and the
/// certificate the shared test authority issued for it, valid until the year 2106. The clients
/// under test pin that authority's public key.
pub fn test_responder_credentials() -> ResponderCredentials {
    ResponderCredentials::PreIssued {
        static_private_key: "2Zdzjqd9c7EB4C9FBuqyDNzErruL4DNrJHoL5jhdE6QVArUTR8".parse().unwrap(),
        certificate: "11HpWbvGUzBwSTTVZMX6Dc1bVAupxFfvzkFqWfcQzXwVWWeCFQ6rQTDtrNbv4ncSx11gBb1trRbuhuCuXNptqbQBHnyx4VJKULV9e4AWew".parse().unwrap(),
        authority_public_key: Some(TEST_AUTHORITY_PUBLIC_KEY.parse().unwrap()),
    }
}

pub async fn start_pool(
    template_provider_config: TemplateProviderType,
    supported_extensions: Vec<u16>,
    required_extensions: Vec<u16>,
    enable_monitoring: bool,
    share_batch_size: usize,
) -> (PoolSv2, SocketAddr, Option<SocketAddr>) {
    use pool_sv2::config::PoolConfig;
    let listening_address = get_available_address();
    let coinbase_reward_script =
        CoinbaseRewardScript::from_descriptor(POOL_COINBASE_REWARD_DESCRIPTOR).unwrap();
    let pool_signature = "Stratum V2 SRI Pool".to_string();
    let connection_config =
        pool_sv2::config::ConnectionConfig::new(listening_address, pool_signature);
    let monitoring_address = if enable_monitoring {
        Some(get_available_address())
    } else {
        None
    };
    let monitoring_cache_refresh_secs = if enable_monitoring { Some(1) } else { None };
    let config = PoolConfig::new(
        connection_config,
        template_provider_config,
        test_responder_credentials(),
        coinbase_reward_script,
        SHARES_PER_MINUTE,
        share_batch_size,
        1,
        supported_extensions,
        required_extensions,
        monitoring_address,
        monitoring_cache_refresh_secs,
        None, // no JDS
    );
    let pool = PoolSv2::new(config).with_mining_restart_floor(POOL_MINING_RESTART_FLOOR);
    let pool_clone = pool.clone();
    tokio::spawn(async move {
        _ = pool_clone.start().await;
    });
    tokio::time::sleep(ROLE_STARTUP_DELAY).await;
    (pool, listening_address, monitoring_address)
}

pub fn start_template_provider(
    sv2_interval: Option<u32>,
    difficulty_level: DifficultyLevel,
) -> (TemplateProvider, SocketAddr) {
    let address = get_available_address();
    let sv2_interval = sv2_interval.unwrap_or(20);
    let template_provider =
        TemplateProvider::start(address.port(), sv2_interval, difficulty_level.clone());
    if difficulty_level == DifficultyLevel::Low {
        // template_provider.generate_blocks(1);
        // generate 16 blocks as a workaround for https://github.com/bitcoin/bitcoin/issues/35126
        template_provider.generate_blocks(16);
    }
    (template_provider, address)
}

pub fn start_bitcoin_core_latest(difficulty_level: DifficultyLevel) -> BitcoinCore {
    start_bitcoin_core(difficulty_level, BITCOIN_CORE_LATEST)
}

pub fn start_bitcoin_core(
    difficulty_level: DifficultyLevel,
    node_version: BitcoinCoreVersion,
) -> BitcoinCore {
    let address = get_available_address();
    let bitcoin_core = BitcoinCore::start(address.port(), difficulty_level.clone(), node_version);
    if difficulty_level == DifficultyLevel::Low {
        // template_provider.generate_blocks(1);
        // generate 16 blocks as a workaround for https://github.com/bitcoin/bitcoin/issues/35126
        bitcoin_core.generate_blocks(16);
    }
    bitcoin_core
}

pub fn start_jdc(
    pool: &[(SocketAddr, SocketAddr)], // (pool_address, jds_address)
    template_provider_config: TemplateProviderType,
    supported_extensions: Vec<u16>,
    required_extensions: Vec<u16>,
    enable_monitoring: bool,
    jdc_mode: Option<ConfigJDCMode>,
) -> (JobDeclaratorClient, SocketAddr, Option<SocketAddr>) {
    let pool_with_ids: Vec<_> = pool
        .iter()
        .map(|&(p, j)| (p, j, "IT_TEST".to_string()))
        .collect();
    start_jdc_with_user_identities(
        &pool_with_ids,
        template_provider_config,
        supported_extensions,
        required_extensions,
        vec![],
        vec![],
        enable_monitoring,
        jdc_mode,
        "JDC",
        None,
    )
}

/// Like [`start_jdc`], with a user identity per upstream, the extensions JDC negotiates with its
/// downstreams, and `jdc_signature` as the miner tag JDC writes in the coinbase scriptSig of its
/// jobs. `supported_extensions` and `required_extensions` are the ones JDC negotiates with its
/// Pool. With an `initial_upstream_backoff`, JDC backs off for that long after an upstream's first
/// failure instead of the 10 seconds of a deployment.
#[allow(clippy::too_many_arguments)]
pub fn start_jdc_with_user_identities(
    pool: &[(SocketAddr, SocketAddr, String)], /* (pool_address, jds_address,
                                                * per_upstream_user_identity) */
    template_provider_config: TemplateProviderType,
    supported_extensions: Vec<u16>,
    required_extensions: Vec<u16>,
    supported_downstream_extensions: Vec<u16>,
    required_downstream_extensions: Vec<u16>,
    enable_monitoring: bool,
    jdc_mode: Option<ConfigJDCMode>,
    jdc_signature: &str,
    initial_upstream_backoff: Option<Duration>,
) -> (JobDeclaratorClient, SocketAddr, Option<SocketAddr>) {
    start_jdc_inner(
        pool,
        template_provider_config,
        supported_extensions,
        required_extensions,
        supported_downstream_extensions,
        required_downstream_extensions,
        enable_monitoring,
        jdc_mode,
        jdc_signature,
        initial_upstream_backoff,
        1,
    )
}

/// Like [`start_jdc`], with a JDC that acknowledges accepted shares in batches of
/// `share_batch_size` instead of one by one.
pub fn start_jdc_with_share_batch_size(
    pool: &[(SocketAddr, SocketAddr)], // (pool_address, jds_address)
    template_provider_config: TemplateProviderType,
    share_batch_size: usize,
) -> (JobDeclaratorClient, SocketAddr, Option<SocketAddr>) {
    let pool_with_ids: Vec<_> = pool
        .iter()
        .map(|&(p, j)| (p, j, "IT_TEST".to_string()))
        .collect();
    start_jdc_inner(
        &pool_with_ids,
        template_provider_config,
        vec![],
        vec![],
        vec![],
        vec![],
        false,
        None,
        "JDC",
        None,
        share_batch_size,
    )
}

#[allow(clippy::too_many_arguments)]
fn start_jdc_inner(
    pool: &[(SocketAddr, SocketAddr, String)], /* (pool_address, jds_address,
                                                * per_upstream_user_identity) */
    template_provider_config: TemplateProviderType,
    supported_extensions: Vec<u16>,
    required_extensions: Vec<u16>,
    supported_downstream_extensions: Vec<u16>,
    required_downstream_extensions: Vec<u16>,
    enable_monitoring: bool,
    jdc_mode: Option<ConfigJDCMode>,
    jdc_signature: &str,
    initial_upstream_backoff: Option<Duration>,
    share_batch_size: usize,
) -> (JobDeclaratorClient, SocketAddr, Option<SocketAddr>) {
    use jd_client_sv2::config::{JobDeclaratorClientConfig, ProtocolConfig, Upstream};
    let jdc_address = get_available_address();
    let coinbase_reward_script =
        CoinbaseRewardScript::from_descriptor(JDC_COINBASE_REWARD_DESCRIPTOR).unwrap();
    let authority_pubkey =
        Secp256k1PublicKey::try_from(TEST_AUTHORITY_PUBLIC_KEY.to_string()).unwrap();
    let upstreams = pool
        .iter()
        .map(|(pool_addr, jds_addr, per_upstream_id)| {
            Upstream::new(
                authority_pubkey,
                pool_addr.ip().to_string(),
                pool_addr.port(),
                jds_addr.ip().to_string(),
                jds_addr.port(),
                per_upstream_id.clone(),
            )
        })
        .collect();
    let protocol_config = ProtocolConfig::new(2, 2, coinbase_reward_script);
    let monitoring_address = if enable_monitoring {
        Some(get_available_address())
    } else {
        None
    };
    let monitoring_cache_refresh_secs = if enable_monitoring { Some(1) } else { None };
    let mut jd_client_proxy = JobDeclaratorClientConfig::new(
        jdc_address,
        protocol_config,
        10.0,
        share_batch_size,
        test_responder_credentials(),
        template_provider_config,
        upstreams,
        jdc_signature.to_string(),
        jdc_mode,
        supported_extensions,
        required_extensions,
        monitoring_address,
        monitoring_cache_refresh_secs,
        None,
    );
    jd_client_proxy.set_downstream_extensions(
        supported_downstream_extensions,
        required_downstream_extensions,
    );
    let ret = jd_client_sv2::JobDeclaratorClient::new(jd_client_proxy);
    let ret = match initial_upstream_backoff {
        Some(backoff) => ret.with_initial_upstream_backoff(backoff),
        None => ret,
    };
    let ret_clone = ret.clone();
    tokio::spawn(async move { ret_clone.start().await });
    (ret, jdc_address, monitoring_address)
}

pub async fn start_pool_with_jds(
    bitcoin_core: &BitcoinCore,
    supported_extensions: Vec<u16>,
    required_extensions: Vec<u16>,
    enable_monitoring: bool,
) -> (PoolSv2, SocketAddr, SocketAddr, Option<SocketAddr>) {
    use pool_sv2::config::{ConnectionConfig, JDSPartialConfig, PoolConfig};

    let pool_address = get_available_address();
    let jds_address = get_available_address();

    let coinbase_reward_script =
        CoinbaseRewardScript::from_descriptor(POOL_COINBASE_REWARD_DESCRIPTOR).unwrap();

    let template_provider_config = ipc_config(
        bitcoin_core.data_dir().clone(),
        bitcoin_core.is_signet(),
        None,
    );

    let pool_signature = "Stratum V2 SRI Pool".to_string();
    let connection_config = ConnectionConfig::new(pool_address, pool_signature);
    let share_batch_size = 1;
    let monitoring_address = if enable_monitoring {
        Some(get_available_address())
    } else {
        None
    };
    let monitoring_cache_refresh_secs = if enable_monitoring { Some(1) } else { None };
    let config = PoolConfig::new(
        connection_config,
        template_provider_config,
        test_responder_credentials(),
        coinbase_reward_script.clone(),
        SHARES_PER_MINUTE,
        share_batch_size,
        1,
        supported_extensions.clone(),
        required_extensions.clone(),
        monitoring_address,
        monitoring_cache_refresh_secs,
        Some(JDSPartialConfig::new(jds_address)),
    );

    let pool = PoolSv2::new(config).with_mining_restart_floor(POOL_MINING_RESTART_FLOOR);
    let pool_clone = pool.clone();
    tokio::spawn(async move {
        _ = pool_clone.start().await;
    });
    tokio::time::sleep(ROLE_STARTUP_DELAY).await;
    (pool, pool_address, jds_address, monitoring_address)
}

pub async fn start_sv2_translator(
    upstreams: &[SocketAddr],
    aggregate_channels: bool,
    supported_extensions: Vec<u16>,
    required_extensions: Vec<u16>,
    job_keepalive_interval_secs: Option<u16>,
    enable_monitoring: bool,
) -> (TranslatorSv2, SocketAddr, Option<SocketAddr>) {
    let upstreams: Vec<(SocketAddr, String)> = upstreams
        .iter()
        .map(|&addr| (addr, "user_identity".to_string()))
        .collect();
    start_sv2_translator_with_user_identities(
        &upstreams,
        aggregate_channels,
        supported_extensions,
        required_extensions,
        job_keepalive_interval_secs,
        enable_monitoring,
        None,
    )
    .await
}

/// Like [`start_sv2_translator`], with a user identity per upstream. With an
/// `initial_upstream_backoff`, tProxy backs off for that long after an upstream's first failure
/// instead of the 10 seconds of a deployment.
pub async fn start_sv2_translator_with_user_identities(
    upstreams: &[(SocketAddr, String)],
    aggregate_channels: bool,
    supported_extensions: Vec<u16>,
    required_extensions: Vec<u16>,
    job_keepalive_interval_secs: Option<u16>,
    enable_monitoring: bool,
    initial_upstream_backoff: Option<Duration>,
) -> (TranslatorSv2, SocketAddr, Option<SocketAddr>) {
    let job_keepalive_interval_secs = job_keepalive_interval_secs.unwrap_or(60);
    let upstream_authority_pubkey =
        Secp256k1PublicKey::try_from(TEST_AUTHORITY_PUBLIC_KEY.to_string())
            .expect("failed to parse test authority pubkey");

    let upstreams = upstreams
        .iter()
        .map(|(addr, per_upstream_id)| {
            translator_sv2::config::Upstream::new(
                addr.ip().to_string(),
                addr.port(),
                upstream_authority_pubkey,
                per_upstream_id.clone(),
            )
        })
        .collect();

    let listening_address = get_available_address();
    let listening_port = listening_address.port();

    let minerd_process = MinerdProcess::new(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)), false)
        .await
        .unwrap();
    let min_individual_miner_hashrate = minerd_process.measure_hashrate().await.unwrap() as f32;

    let downstream_difficulty_config = translator_sv2::config::DownstreamDifficultyConfig::new(
        min_individual_miner_hashrate,
        SHARES_PER_MINUTE,
        true,
        job_keepalive_interval_secs,
    );

    let monitoring_address = if enable_monitoring {
        Some(get_available_address())
    } else {
        None
    };
    let monitoring_cache_refresh_secs = if enable_monitoring { Some(1) } else { None };
    let config = translator_sv2::config::TranslatorConfig::new(
        upstreams,
        listening_address.ip().to_string(),
        listening_port,
        downstream_difficulty_config,
        2,
        2,
        4,
        false,
        aggregate_channels,
        supported_extensions,
        required_extensions,
        monitoring_address,
        monitoring_cache_refresh_secs,
    );
    let translator_v2 = translator_sv2::TranslatorSv2::new(config);
    let translator_v2 = match initial_upstream_backoff {
        Some(backoff) => translator_v2.with_initial_upstream_backoff(backoff),
        None => translator_v2,
    };
    let clone_translator_v2 = translator_v2.clone();
    tokio::spawn(async move {
        let _ = clone_translator_v2.start().await;
    });
    (translator_v2, listening_address, monitoring_address)
}

#[allow(clippy::too_many_arguments)]
pub async fn start_sv2_translator_with_user_identity(
    upstreams: &[SocketAddr],
    aggregate_channels: bool,
    supported_extensions: Vec<u16>,
    required_extensions: Vec<u16>,
    job_keepalive_interval_secs: Option<u16>,
    user_identity: String,
    verify_payout: bool,
    enable_monitoring: bool,
) -> (TranslatorSv2, SocketAddr, Option<SocketAddr>) {
    let job_keepalive_interval_secs = job_keepalive_interval_secs.unwrap_or(60);
    let upstreams = upstreams
        .iter()
        .map(|upstream| {
            let upstream_address = upstream.ip().to_string();
            let upstream_port = upstream.port();
            let upstream_authority_pubkey =
                Secp256k1PublicKey::try_from(TEST_AUTHORITY_PUBLIC_KEY.to_string())
                    .expect("failed");

            translator_sv2::config::Upstream::new(
                upstream_address,
                upstream_port,
                upstream_authority_pubkey,
                user_identity.clone(),
            )
        })
        .collect();

    let listening_address = get_available_address();
    let listening_port = listening_address.port();

    let minerd_process = MinerdProcess::new(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)), false)
        .await
        .unwrap();
    let min_individual_miner_hashrate = minerd_process.measure_hashrate().await.unwrap() as f32;

    let downstream_difficulty_config = translator_sv2::config::DownstreamDifficultyConfig::new(
        min_individual_miner_hashrate,
        SHARES_PER_MINUTE,
        true,
        job_keepalive_interval_secs,
    );

    let downstream_extranonce2_size = 4;

    let monitoring_address = if enable_monitoring {
        Some(get_available_address())
    } else {
        None
    };
    let monitoring_cache_refresh_secs = if enable_monitoring { Some(1) } else { None };
    let config = translator_sv2::config::TranslatorConfig::new(
        upstreams,
        listening_address.ip().to_string(),
        listening_port,
        downstream_difficulty_config,
        2,
        2,
        downstream_extranonce2_size,
        verify_payout,
        aggregate_channels,
        supported_extensions,
        required_extensions,
        monitoring_address,
        monitoring_cache_refresh_secs,
    );
    let translator_v2 = translator_sv2::TranslatorSv2::new(config);
    let clone_translator_v2 = translator_v2.clone();
    tokio::spawn(async move {
        let _ = clone_translator_v2.start().await;
    });
    (translator_v2, listening_address, monitoring_address)
}

pub async fn start_minerd(
    upstream_addr: SocketAddr,
    username: Option<String>,
    password: Option<String>,
    single_submit: bool,
) -> (sv1_minerd::MinerdProcess, SocketAddr) {
    let (process, local_addr) =
        sv1_minerd::start_minerd(upstream_addr, username, password, single_submit)
            .await
            .expect("Failed to start minerd process");
    (process, local_addr)
}

/// The configuration of an Sv2 CPU miner that connects to `upstream`, opens one standard channel on
/// a `REQUIRES_STANDARD_JOBS` connection and stops hashing after its first share.
pub fn cpu_miner_sv2_config(upstream: SocketAddr) -> CpuMinerSv2Config {
    CpuMinerSv2Config {
        server_addr: upstream.to_string(),
        auth_pk: TEST_AUTHORITY_PUBLIC_KEY.parse().unwrap(),
        n_extended_channels: 0,
        n_standard_channels: 1,
        requires_standard_jobs: true,
        user_identity: "test".to_string(),
        device_id: "test".to_string(),
        single_submit: true,
        cpu_usage_percent: 100,
        nominal_hashrate_multiplier: 1.0,
        log_file: None,
    }
}

pub fn start_mining_device_sv2(
    upstream: SocketAddr,
    device_id: Option<String>,
    user_id: Option<String>,
    handicap: u32,
    nominal_hashrate_multiplier: Option<f32>,
    single_submit: bool,
) {
    // Pin to one thread so concurrent test processes do not oversubscribe the CI runner's CPUs
    // and make share-rate assertions flaky.
    crate::mining_device::set_cores(1);
    tokio::spawn(async move {
        crate::mining_device::connect(
            upstream.to_string(),
            TEST_AUTHORITY_PUBLIC_KEY.parse().unwrap(),
            device_id,
            user_id,
            handicap,
            nominal_hashrate_multiplier,
            single_submit,
        )
        .await;
    });
}

pub fn start_sv1_sniffer(upstream_address: SocketAddr) -> (sv1_sniffer::SnifferSV1, SocketAddr) {
    let listening_address = get_available_address();
    let sniffer_sv1 = sv1_sniffer::SnifferSV1::new(listening_address, upstream_address);
    sniffer_sv1.start();
    (sniffer_sv1, listening_address)
}
