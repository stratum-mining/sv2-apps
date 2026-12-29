// This file contains integration tests for how `CpuMinerSv2` validates the mining server's reply
// to its `SetupConnection`. The spec requires the client to verify the version and feature flags
// the server chose and act accordingly, so a reply it cannot honour must end the run.
use cpu_miner_sv2::{client::CpuMinerSv2, config::CpuMinerSv2Config, error::CpuMinerSv2Error};
use integration_tests_sv2::{
    interceptor::{MessageDirection, ReplaceMessage},
    mocks::{MockServer, ServerSetupConnection},
    utils::get_available_address,
    *,
};
use std::time::Duration;
use stratum_apps::stratum_core::{
    common_messages_sv2::{Protocol, *},
    mining_sv2::*,
    parsers_sv2::{AnyMessageOwned, CommonMessagesOwned, MiningOwned},
};

// A mining server that answers SetupConnection with SetupConnection.Error ends the run with
// SetupConnectionFailed. The mock answers with an error whenever the protocol it expects differs
// from the one offered.
#[tokio::test]
async fn test_mining_client_setup_connection_error() {
    start_tracing();

    let mock_upstream_addr = get_available_address();
    let _mock_upstream = MockServer::new(
        mock_upstream_addr,
        Some(ServerSetupConnection::new([(
            Protocol::TemplateDistributionProtocol,
            0,
        )])),
    )
    .await;

    let config = CpuMinerSv2Config {
        single_submit: false,
        ..cpu_miner_sv2_config(mock_upstream_addr)
    };

    let mut client = CpuMinerSv2::new(config).await;
    let result = tokio::time::timeout(Duration::from_secs(10), client.start())
        .await
        .expect("start() must return once the handshake is refused");
    assert!(
        matches!(result, Err(CpuMinerSv2Error::SetupConnectionFailed)),
        "start() returned {result:?}"
    );
}

// Bit 2 is not a Mining Protocol server flag, so a Success carrying it cannot be honoured.
#[tokio::test]
async fn test_mining_client_rejects_undefined_flags() {
    start_tracing();

    let mock_upstream_addr = get_available_address();
    let _mock_upstream = MockServer::new(
        mock_upstream_addr,
        Some(ServerSetupConnection::new([(
            Protocol::MiningProtocol,
            0b100,
        )])),
    )
    .await;

    let config = CpuMinerSv2Config {
        single_submit: false,
        ..cpu_miner_sv2_config(mock_upstream_addr)
    };

    let mut client = CpuMinerSv2::new(config).await;
    let result = tokio::time::timeout(Duration::from_secs(10), client.start())
        .await
        .expect("start() must return once the handshake is refused");
    assert!(
        matches!(result, Err(CpuMinerSv2Error::SetupConnectionMismatch(_))),
        "start() returned {result:?}"
    );
}

// REQUIRES_EXTENDED_CHANNELS means the mining server refuses standard channels, so a config that
// asks for one cannot be served on this connection.
#[tokio::test]
async fn test_mining_client_rejects_required_extended_channels_with_standard_channels_configured() {
    start_tracing();

    let mock_upstream_addr = get_available_address();
    let _mock_upstream = MockServer::new(
        mock_upstream_addr,
        Some(ServerSetupConnection::new([(
            Protocol::MiningProtocol,
            0b10,
        )])),
    )
    .await;

    let config = CpuMinerSv2Config {
        single_submit: false,
        ..cpu_miner_sv2_config(mock_upstream_addr)
    };

    let mut client = CpuMinerSv2::new(config).await;
    let result = tokio::time::timeout(Duration::from_secs(10), client.start())
        .await
        .expect("start() must return once the handshake is refused");
    assert!(
        matches!(result, Err(CpuMinerSv2Error::SetupConnectionMismatch(_))),
        "start() returned {result:?}"
    );
}

// The first message on the connection must be a SetupConnection reply. Here the mock never answers
// the handshake, so the OpenStandardMiningChannel.Success it sends once the miner connects arrives
// in its place.
#[tokio::test]
async fn test_mining_client_rejects_a_first_reply_that_is_not_a_setup_connection_reply() {
    start_tracing();

    let mock_upstream_addr = get_available_address();
    let mock_upstream = MockServer::new(mock_upstream_addr, None).await;

    let config = CpuMinerSv2Config {
        single_submit: false,
        ..cpu_miner_sv2_config(mock_upstream_addr)
    };

    let mut client = CpuMinerSv2::new(config).await;
    let push = mock_upstream.send(
        0,
        AnyMessageOwned::Mining(MiningOwned::OpenStandardMiningChannelSuccess(
            OpenStandardMiningChannelSuccessOwned {
                request_id: 0,
                channel_id: 2,
                target: [0xff_u8; 32].into(),
                extranonce_prefix: vec![0_u8; 8].try_into().unwrap(),
                group_channel_id: 1,
            },
        )),
    );
    let (result, _) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(10), client.start()),
        push
    );
    let result = result.expect("start() must return once the handshake is refused");
    assert!(
        matches!(
            result,
            Err(CpuMinerSv2Error::UnexpectedMessage(
                0,
                MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL_SUCCESS
            ))
        ),
        "start() returned {result:?}"
    );
}

// The used_version must be the one the miner offered. The mock always answers with version 2, so a
// Sniffer rewrites its reply on the way down.
#[tokio::test]
async fn test_mining_client_rejects_a_version_that_was_not_offered() {
    start_tracing();

    let mock_upstream_addr = get_available_address();
    let _mock_upstream = MockServer::new(
        mock_upstream_addr,
        Some(ServerSetupConnection::new([(Protocol::MiningProtocol, 0)])),
    )
    .await;
    let wrong_version = ReplaceMessage::new(
        MessageDirection::ToDownstream,
        MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
        AnyMessageOwned::Common(CommonMessagesOwned::SetupConnectionSuccess(
            SetupConnectionSuccessOwned {
                used_version: 3,
                flags: 0,
            },
        )),
    );
    let (_sniffer, sniffer_addr) = start_sniffer(
        "",
        mock_upstream_addr,
        false,
        vec![wrong_version.into()],
        Some(10),
    );

    // Give sniffer time to initialize
    tokio::time::sleep(Duration::from_millis(200)).await;

    let config = CpuMinerSv2Config {
        single_submit: false,
        ..cpu_miner_sv2_config(sniffer_addr)
    };

    let mut client = CpuMinerSv2::new(config).await;
    let result = tokio::time::timeout(Duration::from_secs(10), client.start())
        .await
        .expect("start() must return once the handshake is refused");
    assert!(
        matches!(result, Err(CpuMinerSv2Error::SetupConnectionMismatch(_))),
        "start() returned {result:?}"
    );
}
