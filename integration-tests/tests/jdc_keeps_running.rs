// JDC keeps running, with its monitoring API up, while it is not configured and when mining ends
// on an error, the loss of its Template Provider included.
use integration_tests_sv2::{
    ipc_config,
    mocks::{ClientSetupConnection, MockClient, MockServer, ServerSetupConnection},
    prometheus_metrics_assertions::MonitoringApi,
    start_bitcoin_core_latest, start_jdc, start_jdc_with_user_identities, start_tracing,
    sv2_tp_config,
    template_provider::DifficultyLevel,
    utils::{ABSENCE_WINDOW, get_available_address, wait_for_listener},
};
use jd_client_sv2::config::ConfigJDCMode;
use std::time::{Duration, Instant};
use stratum_apps::{
    monitoring::{
        GlobalInfo, HealthResponse, ReasonCode, ServerChannelsResponse, StateResponse,
        Sv2ClientsResponse, routes,
    },
    stratum_core::{
        common_messages_sv2::{
            MESSAGE_TYPE_SETUP_CONNECTION, MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS, Protocol,
            SetupConnectionSuccessOwned,
        },
        parsers_sv2::{AnyMessageOwned, CommonMessagesOwned, TemplateDistributionOwned},
        template_distribution_sv2::{
            MESSAGE_TYPE_COINBASE_OUTPUT_CONSTRAINTS, NewTemplateOwned, SetNewPrevHashOwned,
        },
    },
};
use tokio::net::{TcpListener, TcpStream};

const INITIAL_UPSTREAM_BACKOFF: Duration = Duration::from_secs(1);

// With no upstream configured outside solo mode JDC keeps running without mining: its monitoring
// API answers and reports no channels and no clients, its downstream port stays closed, it does
// not connect to its Template Provider, and it shuts down when asked.
#[tokio::test]
async fn jdc_runs_without_mining_when_no_upstream_is_configured() {
    start_tracing();

    let tp_addr = get_available_address();
    let tp = MockServer::new(
        tp_addr,
        Some(ServerSetupConnection::new([(
            Protocol::TemplateDistributionProtocol,
            0,
        )])),
    )
    .await;
    let (jdc, jdc_addr, monitoring_addr) = start_jdc(
        &[],
        sv2_tp_config(tp_addr),
        vec![],
        vec![],
        true,
        Some(ConfigJDCMode::FullTemplate),
    );
    let monitoring =
        MonitoringApi::builder(monitoring_addr.expect("monitoring is enabled")).build();

    let health: HealthResponse = monitoring.fetch_typed(routes::HEALTH).await;
    assert_eq!(
        health.status, "ok",
        "the monitoring API answers with no upstream configured"
    );
    monitoring
        .poll_until(
            routes::STATE,
            Duration::from_secs(15),
            |state: &StateResponse| state.reason == Some(ReasonCode::NotConfigured),
        )
        .await;
    let channels: ServerChannelsResponse = monitoring.fetch_typed(routes::SERVER_CHANNELS).await;
    assert_eq!(channels.total_extended + channels.total_standard, 0);
    let clients: Sv2ClientsResponse = monitoring.fetch_typed(routes::CLIENTS).await;
    assert_eq!(clients.total, 0);

    assert!(
        tokio::time::timeout(ABSENCE_WINDOW, tp.wait_for_connection(0))
            .await
            .is_err(),
        "JDC connected to its Template Provider with no upstream configured"
    );
    assert!(
        TcpStream::connect(jdc_addr).await.is_err(),
        "JDC accepts no downstream with no upstream configured"
    );

    jdc.shutdown().await;
}

// JDC that cannot open its downstream port keeps running and tries again: each attempt connects to
// the Template Provider anew. Once the port is free JDC opens it. JDC opens that port
// only once its Template Provider has answered its `SetupConnection`, so the test takes the
// address before the Template Provider answers.
#[tokio::test]
async fn jdc_serves_downstreams_once_its_listening_address_is_free() {
    start_tracing();

    let tp_addr = get_available_address();
    let tp = MockServer::new(tp_addr, None).await;
    let (jdc, jdc_addr, monitoring_addr) = start_jdc_with_user_identities(
        &[],
        sv2_tp_config(tp_addr),
        vec![],
        vec![],
        vec![],
        vec![],
        true,
        Some(ConfigJDCMode::SoloMining),
        "JDC",
        Some(INITIAL_UPSTREAM_BACKOFF),
    );
    let monitoring =
        MonitoringApi::builder(monitoring_addr.expect("monitoring is enabled")).build();
    // Each attempt connects to the Template Provider again. The first two cannot open the port.
    let mut taken = None;
    for connection in 0..3 {
        tp.wait_for_message_type(connection, MESSAGE_TYPE_SETUP_CONNECTION)
            .await;
        if connection == 0 {
            taken = Some(
                TcpListener::bind(jdc_addr)
                    .await
                    .expect("the downstream address is free"),
            );
        }
        if connection == 2 {
            monitoring
                .poll_until(
                    routes::STATE,
                    Duration::from_secs(15),
                    |state: &StateResponse| state.reason == Some(ReasonCode::ListenerFailed),
                )
                .await;
            drop(taken.take());
        }
        tp.send(
            connection,
            AnyMessageOwned::Common(CommonMessagesOwned::SetupConnectionSuccess(
                SetupConnectionSuccessOwned {
                    used_version: 2,
                    flags: 0,
                },
            )),
        )
        .await;
    }
    tokio::task::spawn_blocking(move || {
        wait_for_listener(jdc_addr, Duration::from_secs(15), "JDC's downstream port")
    })
    .await
    .expect("JDC opens its downstream port once the address is free");
    // The port is no longer what keeps JDC from being ready. This Template Provider sends no
    // template, which is what the application says it waits for.
    monitoring
        .poll_until(
            routes::STATE,
            Duration::from_secs(15),
            |state: &StateResponse| {
                state.reason == Some(ReasonCode::Starting) && state.message.is_some()
            },
        )
        .await;

    jdc.shutdown().await;
}

// A component of JDC that stops on an error ends mining as it stands, not JDC: its downstreams are
// disconnected, and it starts mining again, connecting to the Template Provider anew. Here
// the error is a template whose coinbase prefix leaves no room in the scriptSig, which a
// downstream's jobs cannot be built from.
#[tokio::test]
async fn jdc_starts_mining_again_after_a_component_stopped_on_an_error() {
    start_tracing();

    let tp_addr = get_available_address();
    let tp = MockServer::new(
        tp_addr,
        Some(ServerSetupConnection::new([(
            Protocol::TemplateDistributionProtocol,
            0,
        )])),
    )
    .await;
    let (jdc, jdc_addr, monitoring_addr) = start_jdc_with_user_identities(
        &[],
        sv2_tp_config(tp_addr),
        vec![],
        vec![],
        vec![],
        vec![],
        true,
        Some(ConfigJDCMode::SoloMining),
        "JDC",
        Some(INITIAL_UPSTREAM_BACKOFF),
    );
    let monitoring =
        MonitoringApi::builder(monitoring_addr.expect("monitoring is enabled")).build();
    tp.wait_for_message_type_and_clean_queue(0, MESSAGE_TYPE_COINBASE_OUTPUT_CONSTRAINTS)
        .await;

    // The Template Provider sends future template 1 and the prevhash activating it, which JDC
    // accepts downstreams from.
    let template = NewTemplateOwned {
        template_id: 1,
        future_template: true,
        version: 536_870_912,
        coinbase_tx_version: 2,
        coinbase_prefix: vec![82, 0]
            .try_into()
            .expect("coinbase prefix must fit into B0255"),
        coinbase_tx_input_sequence: u32::MAX,
        coinbase_tx_value_remaining: 5_000_000_000,
        coinbase_tx_outputs_count: 1,
        coinbase_tx_outputs: vec![
            0, 0, 0, 0, 0, 0, 0, 0, 38, 106, 36, 170, 33, 169, 237, 226, 246, 28, 63, 113, 209,
            222, 253, 63, 169, 153, 223, 163, 105, 83, 117, 92, 105, 6, 137, 121, 153, 98, 180,
            139, 235, 216, 54, 151, 78, 140, 249,
        ]
        .try_into()
        .expect("coinbase outputs must fit into B064K"),
        coinbase_tx_locktime: 0,
        merkle_path: vec![].try_into().expect("empty merkle path must be valid"),
    };
    tp.send(
        0,
        AnyMessageOwned::TemplateDistribution(TemplateDistributionOwned::NewTemplate(
            template.clone(),
        )),
    )
    .await;
    tp.send(
        0,
        AnyMessageOwned::TemplateDistribution(TemplateDistributionOwned::SetNewPrevHash(
            SetNewPrevHashOwned {
                template_id: 1,
                prev_hash: [1; 32].into(),
                ntime_start: 1_700_000_000,
                n_bits: 0x1d00ffff,
                target: [0xff; 32].into(),
            },
        )),
    )
    .await;
    let downstream = MockClient::new(
        jdc_addr,
        Some(ClientSetupConnection::new(Protocol::MiningProtocol)),
    )
    .await;
    downstream
        .wait_for_message_type(MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS)
        .await;
    monitoring
        .poll_until(
            routes::STATE,
            Duration::from_secs(15),
            |state: &StateResponse| state.ready,
        )
        .await;

    tp.send(
        0,
        AnyMessageOwned::TemplateDistribution(TemplateDistributionOwned::NewTemplate(
            NewTemplateOwned {
                template_id: 2,
                coinbase_prefix: vec![0; 100]
                    .try_into()
                    .expect("coinbase prefix must fit into B0255"),
                ..template
            },
        )),
    )
    .await;
    downstream.wait_for_close().await;
    tp.wait_for_message_type(1, MESSAGE_TYPE_COINBASE_OUTPUT_CONSTRAINTS)
        .await;
    let health: HealthResponse = monitoring.fetch_typed(routes::HEALTH).await;
    assert_eq!(
        health.status, "ok",
        "the monitoring API answers once a component stopped on an error"
    );
    monitoring
        .poll_until(
            routes::STATE,
            Duration::from_secs(15),
            |state: &StateResponse| state.reason == Some(ReasonCode::InternalError),
        )
        .await;

    jdc.shutdown().await;
}

// JDC keeps its monitoring server while it falls back from an upstream that dropped and connects
// again: the uptime the server reports goes on.
#[tokio::test]
async fn jdc_keeps_its_monitoring_server_while_it_falls_back() {
    start_tracing();

    let tp_addr = get_available_address();
    let _tp = MockServer::new(
        tp_addr,
        Some(ServerSetupConnection::new([(
            Protocol::TemplateDistributionProtocol,
            0,
        )])),
    )
    .await;
    let pool_addr = get_available_address();
    let pool = MockServer::new(
        pool_addr,
        Some(ServerSetupConnection::new([(Protocol::MiningProtocol, 0)])),
    )
    .await;
    let jds_addr = get_available_address();
    let _jds = MockServer::new(
        jds_addr,
        Some(ServerSetupConnection::new([(
            Protocol::JobDeclarationProtocol,
            0,
        )])),
    )
    .await;
    let (jdc, _jdc_addr, monitoring_addr) = start_jdc_with_user_identities(
        &[(pool_addr, jds_addr, "user_identity".to_string())],
        sv2_tp_config(tp_addr),
        vec![],
        vec![],
        vec![],
        vec![],
        true,
        None,
        "JDC",
        Some(INITIAL_UPSTREAM_BACKOFF),
    );
    let monitoring =
        MonitoringApi::builder(monitoring_addr.expect("monitoring is enabled")).build();
    let connection = pool.wait_for_held_connection(0).await;
    let before: GlobalInfo = monitoring
        .poll_until(
            routes::GLOBAL,
            Duration::from_secs(15),
            |global: &GlobalInfo| global.uptime_secs >= 3,
        )
        .await;
    let since = Instant::now();

    pool.close(connection).await;
    pool.wait_for_held_connection(connection + 1).await;
    let after: GlobalInfo = monitoring.fetch_typed(routes::GLOBAL).await;
    // A second less, for the fractions that are left out of each number.
    assert!(
        after.uptime_secs + 1 >= before.uptime_secs + since.elapsed().as_secs(),
        "JDC started its monitoring server again: it was up for {} s {:?} ago, and is for {} s now",
        before.uptime_secs,
        since.elapsed(),
        after.uptime_secs
    );

    jdc.shutdown().await;
}

// JDC whose Template Provider cannot be used keeps running and tries again, with its monitoring
// API up and its downstream port closed, and connects to no upstream in the meantime. Once a
// Template Provider answers on that address JDC connects to its upstream, without a restart. Here
// the first server does not speak the Template Distribution Protocol, so it refuses each
// `SetupConnection`.
#[tokio::test]
async fn jdc_starts_mining_once_its_template_provider_answers() {
    start_tracing();

    let tp_addr = get_available_address();
    let refusing = MockServer::new(
        tp_addr,
        Some(ServerSetupConnection::new([(Protocol::MiningProtocol, 0)])),
    )
    .await;
    let pool_addr = get_available_address();
    let pool = MockServer::new(
        pool_addr,
        Some(ServerSetupConnection::new([(Protocol::MiningProtocol, 0)])),
    )
    .await;
    let jds_addr = get_available_address();
    let _jds = MockServer::new(
        jds_addr,
        Some(ServerSetupConnection::new([(
            Protocol::JobDeclarationProtocol,
            0,
        )])),
    )
    .await;
    let (jdc, jdc_addr, monitoring_addr) = start_jdc_with_user_identities(
        &[(pool_addr, jds_addr, "user_identity".to_string())],
        sv2_tp_config(tp_addr),
        vec![],
        vec![],
        vec![],
        vec![],
        true,
        None,
        "JDC",
        Some(INITIAL_UPSTREAM_BACKOFF),
    );
    let monitoring =
        MonitoringApi::builder(monitoring_addr.expect("monitoring is enabled")).build();

    // Two attempts, each of which is refused.
    tokio::select! {
        _ = pool.wait_for_connection(0) => panic!("JDC connected to an upstream with no Template Provider"),
        _ = async {
            refusing.wait_for_close(0).await;
            refusing.wait_for_close(1).await;
        } => {}
    }
    drop(refusing);
    let health: HealthResponse = monitoring.fetch_typed(routes::HEALTH).await;
    assert_eq!(
        health.status, "ok",
        "the monitoring API answers while JDC has no Template Provider"
    );
    monitoring
        .poll_until(
            routes::STATE,
            Duration::from_secs(15),
            |state: &StateResponse| state.reason == Some(ReasonCode::TemplateProviderUnreachable),
        )
        .await;
    assert!(
        TcpStream::connect(jdc_addr).await.is_err(),
        "JDC accepts no downstream while it has no Template Provider"
    );

    let tp = MockServer::new(
        tp_addr,
        Some(ServerSetupConnection::new([(
            Protocol::TemplateDistributionProtocol,
            0,
        )])),
    )
    .await;
    tp.wait_for_message_type_and_clean_queue(0, MESSAGE_TYPE_COINBASE_OUTPUT_CONSTRAINTS)
        .await;
    pool.wait_for_held_connection(0).await;

    jdc.shutdown().await;
}

// JDC that loses its Template Provider leaves its upstream and closes its downstream port, so that
// its downstreams can go elsewhere, and keeps running with its monitoring API up. It connects to
// no upstream while it has no Template Provider. Once the Template Provider is back JDC mines
// again, on the upstream it had and on the same downstream address.
#[tokio::test]
async fn jdc_starts_mining_again_once_its_template_provider_is_back() {
    start_tracing();

    let tp_addr = get_available_address();
    let tp = MockServer::new(
        tp_addr,
        Some(ServerSetupConnection::new([(
            Protocol::TemplateDistributionProtocol,
            0,
        )])),
    )
    .await;
    let pool_addr = get_available_address();
    let pool = MockServer::new(
        pool_addr,
        Some(ServerSetupConnection::new([(Protocol::MiningProtocol, 0)])),
    )
    .await;
    let jds_addr = get_available_address();
    let _jds = MockServer::new(
        jds_addr,
        Some(ServerSetupConnection::new([(
            Protocol::JobDeclarationProtocol,
            0,
        )])),
    )
    .await;
    let (jdc, jdc_addr, monitoring_addr) = start_jdc_with_user_identities(
        &[(pool_addr, jds_addr, "user_identity".to_string())],
        sv2_tp_config(tp_addr),
        vec![],
        vec![],
        vec![],
        vec![],
        true,
        None,
        "JDC",
        Some(INITIAL_UPSTREAM_BACKOFF),
    );
    let monitoring =
        MonitoringApi::builder(monitoring_addr.expect("monitoring is enabled")).build();
    let connection = pool.wait_for_held_connection(0).await;
    assert!(
        TcpStream::connect(jdc_addr).await.is_ok(),
        "JDC accepts downstreams while it mines"
    );

    drop(tp);
    pool.wait_for_close(connection).await;
    assert!(
        tokio::time::timeout(ABSENCE_WINDOW, pool.wait_for_connection(connection + 1))
            .await
            .is_err(),
        "JDC connected to an upstream with no Template Provider"
    );
    assert!(
        TcpStream::connect(jdc_addr).await.is_err(),
        "JDC accepts no downstream once it lost its Template Provider"
    );
    let health: HealthResponse = monitoring.fetch_typed(routes::HEALTH).await;
    assert_eq!(
        health.status, "ok",
        "the monitoring API answers once JDC lost its Template Provider"
    );
    monitoring
        .poll_until(
            routes::STATE,
            Duration::from_secs(15),
            |state: &StateResponse| state.reason == Some(ReasonCode::TemplateProviderUnreachable),
        )
        .await;

    let _tp = MockServer::new(
        tp_addr,
        Some(ServerSetupConnection::new([(
            Protocol::TemplateDistributionProtocol,
            0,
        )])),
    )
    .await;
    pool.wait_for_held_connection(connection + 1).await;
    assert!(
        TcpStream::connect(jdc_addr).await.is_ok(),
        "JDC accepts downstreams again once its Template Provider is back"
    );
    // This Template Provider sends no template, which is what the application says it waits for.
    monitoring
        .poll_until(
            routes::STATE,
            Duration::from_secs(15),
            |state: &StateResponse| {
                state.reason == Some(ReasonCode::Starting) && state.message.is_some()
            },
        )
        .await;

    jdc.shutdown().await;
}

// The Template Provider is watched while JDC connects to an upstream too: losing it ends the
// attempt, here at a Pool that does not answer `SetupConnection`. Once the Template Provider is
// back JDC connects to both again.
#[tokio::test]
async fn jdc_stops_connecting_to_an_upstream_when_its_template_provider_goes_away() {
    start_tracing();

    let tp_addr = get_available_address();
    let tp = MockServer::new(
        tp_addr,
        Some(ServerSetupConnection::new([(
            Protocol::TemplateDistributionProtocol,
            0,
        )])),
    )
    .await;
    let pool_addr = get_available_address();
    let pool = MockServer::new(pool_addr, None).await;
    let (jdc, _, _) = start_jdc_with_user_identities(
        &[(
            pool_addr,
            get_available_address(),
            "user_identity".to_string(),
        )],
        sv2_tp_config(tp_addr),
        vec![],
        vec![],
        vec![],
        vec![],
        false,
        None,
        "JDC",
        Some(INITIAL_UPSTREAM_BACKOFF),
    );
    pool.wait_for_message_type(0, MESSAGE_TYPE_SETUP_CONNECTION)
        .await;

    drop(tp);
    pool.wait_for_close(0).await;

    let _tp = MockServer::new(
        tp_addr,
        Some(ServerSetupConnection::new([(
            Protocol::TemplateDistributionProtocol,
            0,
        )])),
    )
    .await;
    pool.wait_for_message_type(1, MESSAGE_TYPE_SETUP_CONNECTION)
        .await;

    jdc.shutdown().await;
}

// JDC that cannot reach Bitcoin Core keeps running, with its monitoring API up and its downstream
// port closed, connects to no upstream, and shuts down when asked.
#[tokio::test]
async fn jdc_runs_without_mining_while_bitcoin_core_cannot_be_reached() {
    start_tracing();

    // No node runs on this data directory, which does not exist.
    let data_dir = std::env::temp_dir().join(format!("no-bitcoin-core-{}", std::process::id()));
    let pool_addr = get_available_address();
    let pool = MockServer::new(
        pool_addr,
        Some(ServerSetupConnection::new([(Protocol::MiningProtocol, 0)])),
    )
    .await;
    let (jdc, jdc_addr, monitoring_addr) = start_jdc_with_user_identities(
        &[(
            pool_addr,
            get_available_address(),
            "user_identity".to_string(),
        )],
        ipc_config(data_dir, false, None),
        vec![],
        vec![],
        vec![],
        vec![],
        true,
        None,
        "JDC",
        Some(INITIAL_UPSTREAM_BACKOFF),
    );
    let monitoring =
        MonitoringApi::builder(monitoring_addr.expect("monitoring is enabled")).build();

    assert!(
        tokio::time::timeout(ABSENCE_WINDOW, pool.wait_for_connection(0))
            .await
            .is_err(),
        "JDC connected to an upstream without Bitcoin Core"
    );
    let health: HealthResponse = monitoring.fetch_typed(routes::HEALTH).await;
    assert_eq!(
        health.status, "ok",
        "the monitoring API answers while Bitcoin Core cannot be reached"
    );
    monitoring
        .poll_until(
            routes::STATE,
            Duration::from_secs(15),
            |state: &StateResponse| state.reason == Some(ReasonCode::TemplateProviderUnreachable),
        )
        .await;
    assert!(
        TcpStream::connect(jdc_addr).await.is_err(),
        "JDC accepts no downstream while Bitcoin Core cannot be reached"
    );

    tokio::time::timeout(Duration::from_secs(15), jdc.shutdown())
        .await
        .expect("JDC shuts down while Bitcoin Core cannot be reached");
}

// JDC whose Bitcoin Core node goes away disconnects its downstreams and closes its downstream
// port, and keeps running with its monitoring API up.
#[tokio::test]
async fn jdc_stops_mining_when_bitcoin_core_goes_away() {
    start_tracing();

    let bitcoin_core = start_bitcoin_core_latest(DifficultyLevel::Low);
    let (jdc, jdc_addr, monitoring_addr) = start_jdc_with_user_identities(
        &[],
        ipc_config(
            bitcoin_core.data_dir().clone(),
            bitcoin_core.is_signet(),
            None,
        ),
        vec![],
        vec![],
        vec![],
        vec![],
        true,
        Some(ConfigJDCMode::SoloMining),
        "JDC",
        Some(INITIAL_UPSTREAM_BACKOFF),
    );
    let monitoring =
        MonitoringApi::builder(monitoring_addr.expect("monitoring is enabled")).build();
    let downstream = MockClient::new(
        jdc_addr,
        Some(ClientSetupConnection::new(Protocol::MiningProtocol)),
    )
    .await;
    downstream
        .wait_for_message_type(MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS)
        .await;
    monitoring
        .poll_until(
            routes::STATE,
            Duration::from_secs(15),
            |state: &StateResponse| state.ready,
        )
        .await;

    drop(bitcoin_core);
    downstream.wait_for_close().await;
    // Bitcoin Core is not coming back, so neither is the port once it is closed.
    tokio::time::sleep(ABSENCE_WINDOW).await;
    assert!(
        TcpStream::connect(jdc_addr).await.is_err(),
        "JDC accepts no downstream once Bitcoin Core is gone"
    );
    let health: HealthResponse = monitoring.fetch_typed(routes::HEALTH).await;
    assert_eq!(
        health.status, "ok",
        "the monitoring API answers once Bitcoin Core is gone"
    );
    monitoring
        .poll_until(
            routes::STATE,
            Duration::from_secs(15),
            |state: &StateResponse| state.reason == Some(ReasonCode::TemplateProviderUnreachable),
        )
        .await;

    jdc.shutdown().await;
}
