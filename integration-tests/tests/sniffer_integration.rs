// This file contains integration tests for the `Sniffer` module.
use integration_tests_sv2::{
    interceptor::{IgnoreMessage, MessageDirection, ReplaceMessage},
    mocks::{ClientSetupConnection, MockClient, MockServer, ServerSetupConnection},
    template_provider::DifficultyLevel,
    utils::get_available_address,
    *,
};
use std::convert::TryInto;
use stratum_apps::stratum_core::{
    common_messages_sv2::{Protocol, SetupConnectionOwned, *},
    mining_sv2::MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
    parsers_sv2::{AnyMessageOwned, CommonMessagesOwned},
    template_distribution_sv2::*,
};

// This test aims to assert that Sniffer is able to intercept and replace/ignore messages.
// TP -> sniffer_a -> sniffer_b -> Pool
#[tokio::test]
async fn test_sniffer_interception() {
    start_tracing();
    let (_tp, tp_addr) = start_template_provider(None, DifficultyLevel::Low);
    let ignore_message =
        IgnoreMessage::new(MessageDirection::ToDownstream, MESSAGE_TYPE_NEW_TEMPLATE);
    let setup_connection_message =
        AnyMessageOwned::Common(CommonMessagesOwned::SetupConnection(SetupConnectionOwned {
            protocol: Protocol::TemplateDistributionProtocol,
            min_version: 2,
            max_version: 2,
            flags: 0,
            endpoint_host: stratum_apps::stratum_core::binary_sv2::Str0255Owned::try_from(
                "0.0.0.0",
            )
            .unwrap(),
            endpoint_port: 8081,
            vendor: stratum_apps::stratum_core::binary_sv2::Str0255Owned::try_from("Bitmain")
                .unwrap(),
            hardware_version: "901".try_into().unwrap(),
            firmware: "abcX".try_into().unwrap(),
            device_id: "89567".try_into().unwrap(),
        }));
    let setup_connection_replacement = ReplaceMessage::new(
        MessageDirection::ToUpstream,
        MESSAGE_TYPE_SETUP_CONNECTION,
        setup_connection_message,
    );
    let setup_connection_error_message = AnyMessageOwned::Common(
        CommonMessagesOwned::SetupConnectionSuccess(SetupConnectionSuccessOwned {
            flags: 0,
            used_version: 0,
        }),
    );
    let setup_connection_success_replacement = ReplaceMessage::new(
        MessageDirection::ToDownstream,
        MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
        setup_connection_error_message,
    );
    let (sniffer_a, sniffer_a_addr) = start_sniffer(
        "A",
        tp_addr,
        false,
        vec![
            setup_connection_success_replacement.into(),
            ignore_message.into(),
        ],
        None,
    );
    let (sniffer_b, sniffer_b_addr) = start_sniffer(
        "B",
        sniffer_a_addr,
        false,
        vec![setup_connection_replacement.into()],
        None,
    );
    let (pool, _, _) = start_pool(sv2_tp_config(sniffer_b_addr), vec![], vec![], false, 1).await;
    sniffer_a
        .wait_for_message_type(MessageDirection::ToUpstream, MESSAGE_TYPE_SETUP_CONNECTION)
        .await;
    assert_common_message!(
        &sniffer_a.next_message_from_downstream(),
        SetupConnection,
        protocol,
        Protocol::TemplateDistributionProtocol,
        flags,
        0,
        min_version,
        2,
        max_version,
        2,
        endpoint_host,
        stratum_apps::stratum_core::binary_sv2::Str0255Owned::try_from("0.0.0.0").unwrap(),
        endpoint_port,
        8081,
        vendor,
        stratum_apps::stratum_core::binary_sv2::Str0255Owned::try_from("Bitmain").unwrap()
    );
    sniffer_b
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
        )
        .await;
    assert_common_message!(
        &sniffer_b.next_message_from_upstream(),
        SetupConnectionSuccess,
        used_version,
        0,
        flags,
        0
    );
    assert!(
        !(sniffer_b.has_message_type(MessageDirection::ToDownstream, MESSAGE_TYPE_NEW_TEMPLATE))
    );
    pool.shutdown().await;
}

#[tokio::test]
async fn test_sniffer_wait_for_message_type_with_remove() {
    start_tracing();
    let (_tp, tp_addr) = start_template_provider(None, DifficultyLevel::Low);
    let (sniffer, sniffer_addr) = start_sniffer("", tp_addr, false, vec![], None);
    let (pool, _, _) = start_pool(sv2_tp_config(sniffer_addr), vec![], vec![], false, 1).await;
    assert!(
        sniffer
            .wait_for_message_type_and_clean_queue(
                MessageDirection::ToDownstream,
                MESSAGE_TYPE_SET_NEW_PREV_HASH,
            )
            .await
    );
    assert!(
        !(sniffer.has_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS
        ))
    );
    assert!(
        !(sniffer.has_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_SET_NEW_PREV_HASH
        ))
    );
    pool.shutdown().await;
}

// This test aims to assert that Sniffer tells a message it has seen from one it hasn't.
// MockClient -> sniffer -> MockServer
#[tokio::test]
async fn test_sniffer_assert_message_not_present() {
    let server_addr = get_available_address();
    let _server = MockServer::new(
        server_addr,
        Some(ServerSetupConnection::new([(Protocol::MiningProtocol, 0)])),
    )
    .await;
    let (sniffer, sniffer_addr) = start_sniffer("", server_addr, false, vec![], None);
    let _client = MockClient::new(
        sniffer_addr,
        Some(ClientSetupConnection::new(Protocol::MiningProtocol)),
    )
    .await;

    sniffer
        .wait_for_message_type(MessageDirection::ToUpstream, MESSAGE_TYPE_SETUP_CONNECTION)
        .await;

    // SetupConnection was sent, so has_message_type should find it
    assert!(sniffer.has_message_type(MessageDirection::ToUpstream, MESSAGE_TYPE_SETUP_CONNECTION));

    // OpenExtendedMiningChannel was never sent, so assert_message_not_present should return
    // true
    assert!(
        sniffer
            .assert_message_not_present(
                MessageDirection::ToUpstream,
                MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
                std::time::Duration::from_secs(1),
            )
            .await
    );

    // SetupConnection IS present, so assert_message_not_present should return false
    assert!(
        !sniffer
            .assert_message_not_present(
                MessageDirection::ToUpstream,
                MESSAGE_TYPE_SETUP_CONNECTION,
                std::time::Duration::from_millis(200),
            )
            .await
    );
}
