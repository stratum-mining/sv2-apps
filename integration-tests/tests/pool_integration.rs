use stratum_apps::stratum_core::parsers_sv2::{
    AnyMessageOwned, CommonMessagesOwned, MiningOwned, TemplateDistributionOwned,
};
// This file contains integration tests for the `PoolSv2` module.
//
// `PoolSv2` is a module that implements the Pool role in the Stratum V2 protocol.
use integration_tests_sv2::{
    interceptor::{MessageDirection, ReplaceMessage},
    mocks::{ClientSetupConnection, MockClient, MockServer, ServerSetupConnection},
    prometheus_metrics_assertions::MonitoringApi,
    template_provider::DifficultyLevel,
    utils::{ABSENCE_WINDOW, get_available_address, wait_for_listener},
    *,
};
use std::time::Duration;
use stratum_apps::{
    monitoring::{HealthResponse, ReasonCode, StateResponse, routes},
    stratum_core::{
        binary_sv2::Seq0255Owned,
        common_messages_sv2::{Protocol, has_work_selection, *},
        mining_sv2::*,
        parsers_sv2::{self},
        template_distribution_sv2::*,
    },
};
use tokio::net::{TcpListener, TcpStream};

// This test starts a Template Provider and a Pool, and checks if they exchange the correct
// messages upon connection.
// The Sniffer is used as a proxy between the Upstream(Template Provider) and Downstream(Pool). The
// Pool will connect to the Sniffer, and the Sniffer will connect to the Template Provider.
#[tokio::test]
async fn success_pool_template_provider_connection() {
    start_tracing();
    let (_tp, tp_addr) = start_template_provider(None, DifficultyLevel::Low);
    let (sniffer, sniffer_addr) = start_sniffer("", tp_addr, true, vec![], None);
    let (pool, _, _) = start_pool(sv2_tp_config(sniffer_addr), vec![], vec![], false, 1).await;
    // here we assert that the downstream(pool in this case) have sent `SetupConnection` message
    // with the correct parameters, protocol, flags, min_version and max_version.  Note that the
    // macro can take any number of arguments after the message argument, but the order is
    // important where a property should be followed by its value.
    sniffer
        .wait_for_message_type(MessageDirection::ToUpstream, MESSAGE_TYPE_SETUP_CONNECTION)
        .await;
    assert_common_message!(
        &sniffer.next_message_from_downstream(),
        SetupConnection,
        protocol,
        Protocol::TemplateDistributionProtocol,
        flags,
        0,
        min_version,
        2,
        max_version,
        2
    );
    sniffer
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
        )
        .await;
    assert_common_message!(
        &sniffer.next_message_from_upstream(),
        SetupConnectionSuccess
    );
    sniffer
        .wait_for_message_type(
            MessageDirection::ToUpstream,
            MESSAGE_TYPE_COINBASE_OUTPUT_CONSTRAINTS,
        )
        .await;
    assert_tp_message!(
        &sniffer.next_message_from_downstream(),
        CoinbaseOutputConstraints
    );
    sniffer
        .wait_for_message_type(MessageDirection::ToDownstream, MESSAGE_TYPE_NEW_TEMPLATE)
        .await;
    assert_tp_message!(&sniffer.next_message_from_upstream(), NewTemplate);
    sniffer
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_SET_NEW_PREV_HASH,
        )
        .await;
    assert_tp_message!(sniffer.next_message_from_upstream(), SetNewPrevHash);
    pool.shutdown().await;
}

// This test starts a Template Provider, a Pool, and a Translator Proxy, and verifies the
// correctness of the exchanged messages during connection and operation.
//
// Two Sniffers are used:
// - Between the Template Provider and the Pool.
// - Between the Pool and the Translator Proxy.
//
// The test ensures that:
// - The Template Provider sends valid `SetNewPrevHash` and `NewTemplate` messages.
// - The `ntime_start` field in the second `NewExtendedMiningJob` message sent to the Translator
//   Proxy matches the `ntime_start` from the Template Distribution `SetNewPrevHash` message,
//   addressing a bug that occurred with non-future jobs.
//
// Related issue: https://github.com/stratum-mining/stratum/issues/1324
#[tokio::test]
async fn ntime_start_value_assertion_in_new_extended_mining_job() {
    start_tracing();
    let sv2_interval = Some(5);
    let (tp, tp_addr) = start_template_provider(sv2_interval, DifficultyLevel::Low);
    tp.fund_wallet().unwrap();
    let tp_pool_sniffer_identifier =
        "ntime_start_value_assertion_in_new_extended_mining_job tp_pool sniffer";
    let (tp_pool_sniffer, tp_pool_sniffer_addr) =
        start_sniffer(tp_pool_sniffer_identifier, tp_addr, false, vec![], None);
    let (pool, pool_addr, _) = start_pool(
        sv2_tp_config(tp_pool_sniffer_addr),
        vec![],
        vec![],
        false,
        1,
    )
    .await;
    let pool_translator_sniffer_identifier =
        "ntime_start_value_assertion_in_new_extended_mining_job pool_translator sniffer";
    let (pool_translator_sniffer, pool_translator_sniffer_addr) = start_sniffer(
        pool_translator_sniffer_identifier,
        pool_addr,
        false,
        vec![
            // Block SubmitSharesExtended messages to prevent regtest blocks from being mined
            integration_tests_sv2::interceptor::IgnoreMessage::new(
                integration_tests_sv2::interceptor::MessageDirection::ToUpstream,
                MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED,
            )
            .into(),
        ],
        None,
    );
    let (translator, tproxy_addr, _) = start_sv2_translator(
        &[pool_translator_sniffer_addr],
        false,
        vec![],
        vec![],
        None,
        false,
    )
    .await;
    let (_minerd_process, _minerd_addr) = start_minerd(tproxy_addr, None, None, false).await;

    tp_pool_sniffer
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
        )
        .await;
    assert_common_message!(
        &tp_pool_sniffer.next_message_from_upstream(),
        SetupConnectionSuccess
    );
    // Wait for a NewTemplate message from the Template Provider
    tp_pool_sniffer
        .wait_for_message_type(MessageDirection::ToDownstream, MESSAGE_TYPE_NEW_TEMPLATE)
        .await;
    assert_tp_message!(&tp_pool_sniffer.next_message_from_upstream(), NewTemplate);
    // Extract header timestamp from SetNewPrevHash message
    let ntime_start_to_check = match tp_pool_sniffer.next_message_from_upstream() {
        Some((
            _,
            AnyMessageOwned::TemplateDistribution(TemplateDistributionOwned::SetNewPrevHash(msg)),
        )) => msg.ntime_start,
        _ => panic!("SetNewPrevHash not found!"),
    };
    // A non-aggregated tProxy holds a channel of its own until the miner's opens, and the pool
    // sends a first job and `SetNewPrevHash` to each.
    for _ in 0..2 {
        pool_translator_sniffer
            .wait_for_message_type_and_clean_queue(
                MessageDirection::ToDownstream,
                MESSAGE_TYPE_MINING_SET_NEW_PREV_HASH,
            )
            .await;
    }

    // create a mempool transaction to force TP to send a non-future NewTemplate
    tp.create_mempool_transaction().unwrap();

    // Wait for a second NewExtendedMiningJob message
    pool_translator_sniffer
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB,
        )
        .await;
    // Extract ntime_start from the second NewExtendedMiningJob message
    let second_job_ntime = match pool_translator_sniffer.next_message_from_upstream() {
        Some((_, AnyMessageOwned::Mining(MiningOwned::NewExtendedMiningJob(job)))) => {
            job.ntime_start.into_inner()
        }
        _ => panic!("Second NewExtendedMiningJob not found!"),
    };
    // Assert that the job's ntime_start matches the SetNewPrevHash one
    assert_eq!(
        second_job_ntime,
        Some(ntime_start_to_check),
        "The `ntime_start` field of the second NewExtendedMiningJob does not match the `ntime_start` of SetNewPrevHash!"
    );
    shutdown_all!(translator, pool);
}

// This test starts a Pool, a Sniffer, and a Sv2 Mining Device.  It then checks if the Pool receives
// a share from the Sv2 Mining Device.  While also checking all the messages exchanged between the
// Pool and the Mining Device in between.
#[tokio::test]
async fn pool_standard_channel_receives_share() {
    start_tracing();
    let (_tp, tp_addr) = start_template_provider(None, DifficultyLevel::Low);
    let (pool, pool_addr, _) = start_pool(sv2_tp_config(tp_addr), vec![], vec![], false, 1).await;
    let (sniffer, sniffer_addr) = start_sniffer("A", pool_addr, false, vec![], None);
    start_mining_device_sv2(sniffer_addr, None, None, 1, None, true);
    sniffer
        .wait_for_message_type(MessageDirection::ToUpstream, MESSAGE_TYPE_SETUP_CONNECTION)
        .await;
    sniffer
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
        )
        .await;
    sniffer
        .wait_for_message_type(
            MessageDirection::ToUpstream,
            MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL,
        )
        .await;

    sniffer
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL_SUCCESS,
        )
        .await;
    sniffer
        .wait_for_message_type(MessageDirection::ToDownstream, MESSAGE_TYPE_NEW_MINING_JOB)
        .await;
    sniffer
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_MINING_SET_NEW_PREV_HASH,
        )
        .await;
    sniffer
        .wait_for_message_type(
            MessageDirection::ToUpstream,
            MESSAGE_TYPE_SUBMIT_SHARES_STANDARD,
        )
        .await;
    sniffer
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS,
        )
        .await;
    pool.shutdown().await;
}

// This test verifies that the Pool acknowledges an accepted share that never gets the rest of its
// batch: the Sv2 Mining Device submits a single share, to a Pool that acknowledges in batches of
// 10. The network difficulty is high, so the share is not acknowledged for finding a block.
#[tokio::test]
async fn pool_acknowledges_a_partial_share_batch() {
    start_tracing();
    let (_tp, tp_addr) = start_template_provider(None, DifficultyLevel::High);
    let (pool, pool_addr, _) = start_pool(sv2_tp_config(tp_addr), vec![], vec![], false, 10).await;
    let (sniffer, sniffer_addr) = start_sniffer("A", pool_addr, false, vec![], None);
    start_mining_device_sv2(sniffer_addr, None, None, 1, None, true);

    sniffer
        .wait_for_message_type(
            MessageDirection::ToUpstream,
            MESSAGE_TYPE_SUBMIT_SHARES_STANDARD,
        )
        .await;
    sniffer
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS,
        )
        .await;
    let share = loop {
        match sniffer.next_message_from_downstream() {
            Some((_, AnyMessageOwned::Mining(MiningOwned::SubmitSharesStandard(msg)))) => {
                break msg;
            }
            _ => continue,
        }
    };
    let success = loop {
        match sniffer.next_message_from_upstream() {
            Some((_, AnyMessageOwned::Mining(MiningOwned::SubmitSharesSuccess(msg)))) => break msg,
            _ => continue,
        }
    };
    assert_eq!(success.channel_id, share.channel_id);
    assert_eq!(success.last_sequence_number, share.sequence_number);
    assert_eq!(success.new_submits_accepted_count, 1);
    pool.shutdown().await;
}

// This test verifies that the Pool does not send SetNewPrevHash and NewExtendedMiningJob (future
// and non-future) messages to JDC.
#[tokio::test]
async fn pool_does_not_send_jobs_to_jdc() {
    start_tracing();
    let sv2_interval = Some(5);
    let (tp, tp_addr) = start_template_provider(sv2_interval, DifficultyLevel::Low);
    tp.fund_wallet().unwrap();
    let (pool, pool_addr, jds_addr, _) =
        start_pool_with_jds(tp.bitcoin_core(), vec![], vec![], false).await;
    let (pool_jdc_sniffer, pool_jdc_sniffer_addr) =
        start_sniffer("pool_jdc", pool_addr, false, vec![], None);
    let (jdc, jdc_addr, _) = start_jdc(
        &[(pool_jdc_sniffer_addr, jds_addr)],
        sv2_tp_config(tp_addr),
        vec![],
        vec![],
        false,
        None,
    );
    // Block NewExtendedMiningJob and SetNewPrevHash messages between JDC and translator proxy
    let (_tproxy_jdc_sniffer, tproxy_jdc_sniffer_addr) = start_sniffer(
        "tproxy_jdc",
        jdc_addr,
        false,
        vec![
            integration_tests_sv2::interceptor::IgnoreMessage::new(
                MessageDirection::ToDownstream,
                MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB,
            )
            .into(),
            integration_tests_sv2::interceptor::IgnoreMessage::new(
                MessageDirection::ToDownstream,
                MESSAGE_TYPE_MINING_SET_NEW_PREV_HASH,
            )
            .into(),
        ],
        None,
    );
    let (translator, tproxy_addr, _) = start_sv2_translator(
        &[tproxy_jdc_sniffer_addr],
        false,
        vec![],
        vec![],
        None,
        false,
    )
    .await;

    // Add SV1 sniffer between translator and miner
    let (_sv1_sniffer, sv1_sniffer_addr) = start_sv1_sniffer(tproxy_addr);
    let (_minerd_process, _minerd_addr) = start_minerd(sv1_sniffer_addr, None, None, false).await;

    pool_jdc_sniffer
        .wait_for_message_type(MessageDirection::ToUpstream, MESSAGE_TYPE_SETUP_CONNECTION)
        .await;

    // Verify SetupConnection has work_selection flag set (JDC requires custom work)
    let setup_msg = pool_jdc_sniffer.next_message_from_downstream();
    match setup_msg {
        Some((_, AnyMessageOwned::Common(CommonMessagesOwned::SetupConnection(msg)))) => {
            assert!(
                has_work_selection(msg.flags),
                "JDC should set work_selection flag in SetupConnection"
            );
        }
        _ => panic!("Expected SetupConnection message from JDC"),
    }

    pool_jdc_sniffer
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
        )
        .await;

    pool_jdc_sniffer
        .wait_for_message_type(
            MessageDirection::ToUpstream,
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
        )
        .await;

    pool_jdc_sniffer
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS,
        )
        .await;

    tokio::time::sleep(std::time::Duration::from_secs(1)).await;

    // Verify that future NewExtendedMiningJob messages are NOT sent to JDC
    assert!(
        pool_jdc_sniffer
            .assert_message_not_present(
                MessageDirection::ToDownstream,
                MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB,
                std::time::Duration::from_secs(1),
            )
            .await,
        "Pool should NOT send future NewExtendedMiningJob messages to JDC"
    );

    // Verify that SetNewPrevHash is NOT sent to JDC
    assert!(
        pool_jdc_sniffer
            .assert_message_not_present(
                MessageDirection::ToDownstream,
                MESSAGE_TYPE_MINING_SET_NEW_PREV_HASH,
                std::time::Duration::from_secs(1),
            )
            .await,
        "Pool should NOT send SetNewPrevHash messages to JDC"
    );

    // Trigger a new template by creating a mempool transaction
    tp.create_mempool_transaction().unwrap();

    tokio::time::sleep(std::time::Duration::from_secs(5)).await;

    // Verify that non-future NewExtendedMiningJob messages are NOT sent to JDC
    assert!(
        pool_jdc_sniffer
            .assert_message_not_present(
                MessageDirection::ToDownstream,
                MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB,
                std::time::Duration::from_secs(1),
            )
            .await,
        "Pool should NOT send non-future NewExtendedMiningJob messages to JDC"
    );
    shutdown_all!(translator, jdc, pool);
}

// The test runs pool and translator, with translator sending a SetupConnection message
// with a wrong protocol, this test asserts whether pool sends SetupConnection error or
// not to such downstream.
#[tokio::test]
async fn pool_reject_setup_connection_with_non_mining_protocol() {
    start_tracing();
    let (_tp, tp_addr) = start_template_provider(None, DifficultyLevel::Low);
    let (pool, pool_addr, _) = start_pool(sv2_tp_config(tp_addr), vec![], vec![], false, 1).await;
    let endpoint_host = "127.0.0.1".try_into().unwrap();
    let vendor = "".try_into().unwrap();
    let hardware_version = "".try_into().unwrap();
    let firmware = "".try_into().unwrap();
    let device_id = "".try_into().unwrap();

    let setup_connection_replace = ReplaceMessage::new(
        MessageDirection::ToUpstream,
        MESSAGE_TYPE_SETUP_CONNECTION,
        AnyMessageOwned::Common(parsers_sv2::CommonMessagesOwned::SetupConnection(
            SetupConnectionOwned {
                protocol: Protocol::TemplateDistributionProtocol,
                min_version: 2,
                max_version: 2,
                flags: 0b0000_0000_0000_0000_0000_0000_0000_0000,
                endpoint_host,
                endpoint_port: 1212,
                vendor,
                hardware_version,
                firmware,
                device_id,
            },
        )),
    );
    let (pool_translator_sniffer, pool_translator_sniffer_addr) = start_sniffer(
        "0",
        pool_addr,
        false,
        vec![setup_connection_replace.into()],
        None,
    );
    let (translator, _, _) = start_sv2_translator(
        &[pool_translator_sniffer_addr],
        false,
        vec![],
        vec![],
        None,
        false,
    )
    .await;

    tokio::time::sleep(std::time::Duration::from_secs(1)).await;

    pool_translator_sniffer
        .wait_for_message_type(MessageDirection::ToUpstream, MESSAGE_TYPE_SETUP_CONNECTION)
        .await;
    pool_translator_sniffer
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_SETUP_CONNECTION_ERROR,
        )
        .await;
    let setup_connection_error = pool_translator_sniffer.next_message_from_upstream();
    let setup_connection_error = match setup_connection_error {
        Some((_, AnyMessageOwned::Common(CommonMessagesOwned::SetupConnectionError(msg)))) => msg,
        msg => panic!("Expected SetupConnectionError message, found: {:?}", msg),
    };
    assert_eq!(
        setup_connection_error.error_code.as_str(),
        ERROR_CODE_SETUP_CONNECTION_UNSUPPORTED_PROTOCOL,
        "SetupConnectionError message error code should be unsupported-protocol"
    );
    shutdown_all!(translator, pool);
}

// The test runs a pool and a mock downstream that sends a SetupConnection message requesting
// only protocol version 3. Since the pool only supports version 2, this test asserts that the
// pool responds with a SetupConnectionError carrying the protocol-version-mismatch error code.
#[tokio::test]
async fn pool_reject_setup_connection_with_unsupported_version() {
    start_tracing();
    let (_tp, tp_addr) = start_template_provider(None, DifficultyLevel::Low);
    let (pool, pool_addr, _) = start_pool(sv2_tp_config(tp_addr), vec![], vec![], false, 1).await;
    let mock_downstream = MockClient::new(
        pool_addr,
        Some(ClientSetupConnection {
            min_version: 3,
            max_version: 3,
            ..ClientSetupConnection::new(Protocol::MiningProtocol)
        }),
    )
    .await;

    mock_downstream
        .wait_for_message_type(MESSAGE_TYPE_SETUP_CONNECTION_ERROR)
        .await;

    let setup_connection_error = mock_downstream.next_message();
    let setup_connection_error = match setup_connection_error {
        Some((_, AnyMessageOwned::Common(CommonMessagesOwned::SetupConnectionError(msg)))) => msg,
        msg => panic!("Expected SetupConnectionError message, found: {:?}", msg),
    };
    assert_eq!(
        setup_connection_error.error_code.as_str(),
        ERROR_CODE_SETUP_CONNECTION_PROTOCOL_VERSION_MISMATCH,
        "SetupConnectionError message error code should be protocol-version-mismatch"
    );
    shutdown_all!(pool);
}

// This test verifies that pool rejects SetCustomMiningJob when it is started without embedded JDS
// (`start_pool` with no `[jds]` config).
#[tokio::test]
async fn pool_without_jds_rejects_set_custom_mining_job() {
    start_tracing();
    let (_tp, tp_addr) = start_template_provider(None, DifficultyLevel::Low);

    // no JDS
    let (pool, pool_addr, _) = start_pool(sv2_tp_config(tp_addr), vec![], vec![], false, 1).await;

    let mock_downstream = MockClient::new(
        pool_addr,
        Some(ClientSetupConnection {
            flags: 0b0010,
            ..ClientSetupConnection::new(Protocol::MiningProtocol)
        }),
    )
    .await;

    mock_downstream
        .wait_for_message_type_and_clean_queue(MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS)
        .await;

    let set_custom_mining_job =
        AnyMessageOwned::Mining(MiningOwned::SetCustomMiningJob(SetCustomMiningJobOwned {
            channel_id: 1,
            request_id: 7,
            token: 42_u64.to_le_bytes().try_into().unwrap(),
            version: 0,
            prev_hash: [0_u8; 32].into(),
            ntime_start: 0,
            nbits: 0,
            coinbase_tx_version: 0,
            coinbase_prefix: Vec::<u8>::new().try_into().unwrap(),
            coinbase_tx_input_n_sequence: 0,
            coinbase_tx_outputs: Vec::<u8>::new().try_into().unwrap(),
            coinbase_tx_locktime: 0,
            merkle_path: Seq0255Owned::new(Vec::new()).unwrap(),
        }));
    mock_downstream.send(set_custom_mining_job).await;

    mock_downstream
        .wait_for_message_type(MESSAGE_TYPE_SET_CUSTOM_MINING_JOB_ERROR)
        .await;

    let set_custom_mining_job_error = loop {
        match mock_downstream.next_message() {
            Some((_, AnyMessageOwned::Mining(MiningOwned::SetCustomMiningJobError(msg)))) => {
                break msg;
            }
            _ => continue,
        }
    };
    assert_eq!(set_custom_mining_job_error.request_id, 7);
    assert_eq!(set_custom_mining_job_error.channel_id, 1);
    assert_eq!(
        set_custom_mining_job_error.error_code.as_str(),
        ERROR_CODE_SET_CUSTOM_MINING_JOB_JD_NOT_SUPPORTED,
        "SetCustomMiningJobError should use jd-not-supported when pool has no embedded JDS"
    );

    shutdown_all!(pool);
}

// This test launches a Pool and leverages a MockClient to test the correct functionalities of
// grouping extended channels.
#[tokio::test]
async fn pool_group_extended_channels() {
    start_tracing();
    let sv2_interval = Some(5);
    let (tp, tp_addr) = start_template_provider(sv2_interval, DifficultyLevel::Low);
    tp.fund_wallet().unwrap();
    let (pool, pool_addr, _) = start_pool(sv2_tp_config(tp_addr), vec![], vec![], false, 1).await;

    let mock_downstream = MockClient::new(
        pool_addr,
        Some(ClientSetupConnection::new(Protocol::MiningProtocol)),
    )
    .await;

    mock_downstream
        .wait_for_message_type_and_clean_queue(MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS)
        .await;

    const NUM_EXTENDED_CHANNELS: u32 = 10;
    const EXPECTED_GROUP_CHANNEL_ID: u32 = 1;

    for i in 0..NUM_EXTENDED_CHANNELS {
        // send OpenExtendedMiningChannel message to the pool
        let open_extended_mining_channel = AnyMessageOwned::Mining(
            MiningOwned::OpenExtendedMiningChannel(OpenExtendedMiningChannelOwned {
                request_id: i,
                user_identity: "user_identity".try_into().unwrap(),
                nominal_hash_rate: 1000.0,
                max_target: [0xff; 32].into(),
                min_extranonce_size: 0,
            }),
        );
        mock_downstream.send(open_extended_mining_channel).await;

        mock_downstream
            .wait_for_message_type(MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS)
            .await;

        let group_channel_id = loop {
            match mock_downstream.next_message() {
                Some((
                    _,
                    AnyMessageOwned::Mining(MiningOwned::OpenExtendedMiningChannelSuccess(msg)),
                )) => {
                    break msg.group_channel_id;
                }
                _ => continue,
            };
        };

        assert_eq!(
            group_channel_id, EXPECTED_GROUP_CHANNEL_ID,
            "Group channel ID should be correct"
        );

        // also assert the correct message sequence after OpenExtendedMiningChannelSuccess
        mock_downstream
            .wait_for_message_type(MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB)
            .await;
        mock_downstream
            .wait_for_message_type_and_clean_queue(MESSAGE_TYPE_MINING_SET_NEW_PREV_HASH)
            .await;
    }

    // ok, up until this point, we were just initializing NUM_EXTENDED_CHANNELS extended channels
    // now, let's see if a mempool change will trigger ONE (and not NUM_EXTENDED_CHANNELS)
    // NewExtendedMiningJob message directed to the correct group channel ID

    // create a mempool transaction to trigger a new template
    tp.create_mempool_transaction().unwrap();

    // wait for a NewExtendedMiningJob message
    mock_downstream
        .wait_for_message_type(MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB)
        .await;

    // assert that the NewExtendedMiningJob message is directed to the correct group channel ID
    let new_extended_mining_job_msg = mock_downstream.next_message();
    let new_extended_mining_job_msg = match new_extended_mining_job_msg {
        Some((_, AnyMessageOwned::Mining(MiningOwned::NewExtendedMiningJob(msg)))) => msg,
        msg => panic!("Expected NewExtendedMiningJob message, found: {:?}", msg),
    };

    assert_eq!(
        new_extended_mining_job_msg.channel_id, EXPECTED_GROUP_CHANNEL_ID,
        "NewExtendedMiningJob message should be directed to the correct group channel ID"
    );

    // wait a bit
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;

    // make sure there's no extra NewExtendedMiningJob messages
    assert!(
        mock_downstream
            .assert_message_not_present(
                MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB,
                std::time::Duration::from_secs(1),
            )
            .await,
        "There should be no extra NewExtendedMiningJob messages"
    );

    // now let's see if a chain tip update will trigger ONE (and not many) SetNewPrevHashMp message
    // directed to the correct group channel ID

    tp.generate_blocks(1);

    mock_downstream
        .wait_for_message_type_and_clean_queue(MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB)
        .await;
    mock_downstream
        .wait_for_message_type(MESSAGE_TYPE_MINING_SET_NEW_PREV_HASH)
        .await;

    let set_new_prev_hash_msg = mock_downstream.next_message();
    let set_new_prev_hash_msg = match set_new_prev_hash_msg {
        Some((_, AnyMessageOwned::Mining(MiningOwned::SetNewPrevHash(msg)))) => msg,
        msg => panic!("Expected SetNewPrevHash message, found: {:?}", msg),
    };

    assert_eq!(
        set_new_prev_hash_msg.channel_id, EXPECTED_GROUP_CHANNEL_ID,
        "SetNewPrevHash message should be directed to the correct group channel ID"
    );

    // wait a bit
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;

    // make sure there's no extra SetNewPrevHash messages
    assert!(
        mock_downstream
            .assert_message_not_present(
                MESSAGE_TYPE_SET_NEW_PREV_HASH,
                std::time::Duration::from_secs(1),
            )
            .await,
        "There should be no second SetNewPrevHash message"
    );
    pool.shutdown().await;
}

// This test launches a Pool and leverages a MockClient to test the correct functionalities of
// grouping standard channels.
#[tokio::test]
async fn pool_group_standard_channels() {
    start_tracing();
    let sv2_interval = Some(5);
    let (tp, tp_addr) = start_template_provider(sv2_interval, DifficultyLevel::Low);
    tp.fund_wallet().unwrap();
    let (pool, pool_addr, _) = start_pool(sv2_tp_config(tp_addr), vec![], vec![], false, 1).await;

    let mock_downstream = MockClient::new(
        pool_addr,
        Some(ClientSetupConnection::new(Protocol::MiningProtocol)),
    )
    .await;

    mock_downstream
        .wait_for_message_type_and_clean_queue(MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS)
        .await;

    const NUM_STANDARD_CHANNELS: u32 = 10;
    const EXPECTED_GROUP_CHANNEL_ID: u32 = 1;

    for i in 0..NUM_STANDARD_CHANNELS {
        let open_standard_mining_channel = AnyMessageOwned::Mining(
            MiningOwned::OpenStandardMiningChannel(OpenStandardMiningChannelOwned {
                request_id: i,
                user_identity: "user_identity".try_into().unwrap(),
                nominal_hash_rate: 1000.0,
                max_target: vec![0xff; 32].try_into().unwrap(),
            }),
        );

        mock_downstream.send(open_standard_mining_channel).await;

        mock_downstream
            .wait_for_message_type(MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL_SUCCESS)
            .await;

        let (channel_id, group_channel_id) = loop {
            match mock_downstream.next_message() {
                Some((
                    _,
                    AnyMessageOwned::Mining(MiningOwned::OpenStandardMiningChannelSuccess(msg)),
                )) => {
                    break (msg.channel_id, msg.group_channel_id);
                }
                _ => continue,
            };
        };

        assert_ne!(
            channel_id, group_channel_id,
            "Channel ID must be different from the group channel ID"
        );

        assert_eq!(
            group_channel_id, EXPECTED_GROUP_CHANNEL_ID,
            "Group channel ID should be correct"
        );

        // also assert the correct message sequence after OpenStandardMiningChannelSuccess
        mock_downstream
            .wait_for_message_type(MESSAGE_TYPE_NEW_MINING_JOB)
            .await;
        mock_downstream
            .wait_for_message_type_and_clean_queue(MESSAGE_TYPE_MINING_SET_NEW_PREV_HASH)
            .await;
    }

    // ok, up until this point, we were just initializing NUM_STANDARD_CHANNELS standard channels
    // now, let's see if a mempool change will trigger ONE (and not many) NewExtendedMiningJob
    // message directed to the correct group channel ID

    // send a mempool transaction to trigger a new template
    tp.create_mempool_transaction().unwrap();

    // wait for a NewExtendedMiningJob message targeted to the correct group channel ID
    mock_downstream
        .wait_for_message_type(MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB)
        .await;

    // assert that the NewExtendedMiningJob message is directed to the correct group channel ID
    let new_extended_mining_job_msg = mock_downstream.next_message();
    let new_extended_mining_job_msg = match new_extended_mining_job_msg {
        Some((_, AnyMessageOwned::Mining(MiningOwned::NewExtendedMiningJob(msg)))) => msg,
        msg => panic!("Expected NewMiningJob message, found: {:?}", msg),
    };

    assert_eq!(
        new_extended_mining_job_msg.channel_id, EXPECTED_GROUP_CHANNEL_ID,
        "NewMiningJob message should be directed to the correct group channel ID"
    );

    // wait a bit
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;

    // make sure there's no extra NewExtendedMiningJob messages
    assert!(
        mock_downstream
            .assert_message_not_present(
                MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB,
                std::time::Duration::from_secs(1),
            )
            .await,
        "There should be no second NewMiningJob message"
    );

    // make sure there's no NewMiningJob message
    assert!(
        mock_downstream
            .assert_message_not_present(
                MESSAGE_TYPE_NEW_MINING_JOB,
                std::time::Duration::from_secs(1),
            )
            .await,
        "There should be no NewMiningJob message"
    );

    // now let's see if a chain tip update will trigger ONE (and not many) SetNewPrevHashMp message
    // directed to the correct group channel ID

    tp.generate_blocks(1);

    mock_downstream
        .wait_for_message_type_and_clean_queue(MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB)
        .await;
    mock_downstream
        .wait_for_message_type(MESSAGE_TYPE_MINING_SET_NEW_PREV_HASH)
        .await;

    let set_new_prev_hash_msg = mock_downstream.next_message();
    let set_new_prev_hash_msg = match set_new_prev_hash_msg {
        Some((_, AnyMessageOwned::Mining(MiningOwned::SetNewPrevHash(msg)))) => msg,
        msg => panic!("Expected SetNewPrevHash message, found: {:?}", msg),
    };

    assert_eq!(
        set_new_prev_hash_msg.channel_id, EXPECTED_GROUP_CHANNEL_ID,
        "SetNewPrevHash message should be directed to the correct group channel ID"
    );

    // wait a bit
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;

    // make sure there's no extra SetNewPrevHash messages
    assert!(
        mock_downstream
            .assert_message_not_present(
                MESSAGE_TYPE_MINING_SET_NEW_PREV_HASH,
                std::time::Duration::from_secs(1),
            )
            .await,
        "There should be no extra SetNewPrevHash messages"
    );
    pool.shutdown().await;
}

// This test launches a Pool and leverages a MockClient to test the correct functionalities of
// NOT grouping standard channels when REQUIRES_STANDARD_JOBS is set.
#[tokio::test]
async fn pool_require_standard_jobs_set_does_not_group_standard_channels() {
    start_tracing();
    let sv2_interval = Some(5);
    let (tp, tp_addr) = start_template_provider(sv2_interval, DifficultyLevel::Low);
    tp.fund_wallet().unwrap();
    let (pool, pool_addr, _) = start_pool(sv2_tp_config(tp_addr), vec![], vec![], false, 1).await;

    // Use REQUIRES_STANDARD_JOBS flag (0b0001) to prevent channel grouping
    let mock_downstream = MockClient::new(
        pool_addr,
        Some(ClientSetupConnection {
            flags: 0b0001,
            ..ClientSetupConnection::new(Protocol::MiningProtocol)
        }),
    )
    .await;

    mock_downstream
        .wait_for_message_type_and_clean_queue(MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS)
        .await;

    const NUM_STANDARD_CHANNELS: u32 = 10;
    const EXPECTED_GROUP_CHANNEL_ID: u32 = 1;
    let mut channel_ids = Vec::new();

    for i in 0..NUM_STANDARD_CHANNELS {
        let open_standard_mining_channel = AnyMessageOwned::Mining(
            MiningOwned::OpenStandardMiningChannel(OpenStandardMiningChannelOwned {
                request_id: i,
                user_identity: "user_identity".try_into().unwrap(),
                nominal_hash_rate: 1000.0,
                max_target: vec![0xff; 32].try_into().unwrap(),
            }),
        );

        mock_downstream.send(open_standard_mining_channel).await;

        mock_downstream
            .wait_for_message_type(MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL_SUCCESS)
            .await;

        let (channel_id, group_channel_id) = loop {
            match mock_downstream.next_message() {
                Some((
                    _,
                    AnyMessageOwned::Mining(MiningOwned::OpenStandardMiningChannelSuccess(msg)),
                )) => {
                    break (msg.channel_id, msg.group_channel_id);
                }
                _ => continue,
            };
        };

        channel_ids.push(channel_id);

        assert_eq!(
            group_channel_id, EXPECTED_GROUP_CHANNEL_ID,
            "Group channel ID should be correct" /* even though we are not going to use it */
        );

        assert_ne!(
            channel_id, group_channel_id,
            "Channel ID must be different from the group channel ID"
        );

        // also assert the correct message sequence after OpenStandardMiningChannelSuccess
        mock_downstream
            .wait_for_message_type(MESSAGE_TYPE_NEW_MINING_JOB)
            .await;
        mock_downstream
            .wait_for_message_type_and_clean_queue(MESSAGE_TYPE_MINING_SET_NEW_PREV_HASH)
            .await;
    }

    // ok, up until this point, we were just initializing NUM_STANDARD_CHANNELS standard channels
    // now, let's see if a mempool change will trigger NUM_STANDARD_CHANNELS NewMiningJob messages
    // and not ONE NewExtendedMiningJob message

    // send a mempool transaction to trigger a new template
    tp.create_mempool_transaction().unwrap();

    for _i in 0..NUM_STANDARD_CHANNELS {
        mock_downstream
            .wait_for_message_type(MESSAGE_TYPE_NEW_MINING_JOB)
            .await;

        let new_mining_job_msg = mock_downstream.next_message();
        let channel_id = match new_mining_job_msg {
            Some((_, AnyMessageOwned::Mining(MiningOwned::NewMiningJob(msg)))) => msg.channel_id,
            msg => panic!("Expected NewMiningJob message, found: {:?}", msg),
        };

        assert!(
            channel_ids.contains(&channel_id),
            "Channel ID should be present in the list of channel IDs"
        );

        assert_ne!(
            channel_id, EXPECTED_GROUP_CHANNEL_ID,
            "Channel ID must be different from the group channel ID"
        );
    }

    // now let's see if a chain tip update will trigger NUM_STANDARD_CHANNELS pairs of NewMiningJob
    // message and SetNewPrevHash message

    tp.generate_blocks(1);

    for _i in 0..NUM_STANDARD_CHANNELS {
        mock_downstream
            .wait_for_message_type(MESSAGE_TYPE_NEW_MINING_JOB)
            .await;

        let new_mining_job_msg = mock_downstream.next_message();
        let channel_id = match new_mining_job_msg {
            Some((_, AnyMessageOwned::Mining(MiningOwned::NewMiningJob(msg)))) => msg.channel_id,
            msg => panic!("Expected NewMiningJob message, found: {:?}", msg),
        };

        assert_ne!(
            channel_id, EXPECTED_GROUP_CHANNEL_ID,
            "Channel ID must be different from the group channel ID"
        );
    }

    for _i in 0..NUM_STANDARD_CHANNELS {
        mock_downstream
            .wait_for_message_type(MESSAGE_TYPE_MINING_SET_NEW_PREV_HASH)
            .await;

        let set_new_prev_hash_msg = mock_downstream.next_message();
        let channel_id = match set_new_prev_hash_msg {
            Some((_, AnyMessageOwned::Mining(MiningOwned::SetNewPrevHash(msg)))) => msg.channel_id,
            msg => panic!("Expected SetNewPrevHash message, found: {:?}", msg),
        };

        assert_ne!(
            channel_id, EXPECTED_GROUP_CHANNEL_ID,
            "Channel ID must be different from the group channel ID"
        );
    }
    pool.shutdown().await;
}

// This test verifies that Pool rejects OpenExtendedMiningChannel when
// REQUIRES_STANDARD_JOBS is set during SetupConnection.
#[tokio::test]
async fn pool_require_standard_jobs_set_rejects_open_extended_mining_channel() {
    start_tracing();
    let bitcoin_core = start_bitcoin_core_latest(DifficultyLevel::Low);
    let (pool, pool_addr, _) = start_pool(
        ipc_config(
            bitcoin_core.data_dir().clone(),
            bitcoin_core.is_signet(),
            None,
        ),
        vec![],
        vec![],
        false,
        1,
    )
    .await;

    // SetupConnection flags: 0b0001 == REQUIRES_STANDARD_JOBS.
    let mock_downstream = MockClient::new(
        pool_addr,
        Some(ClientSetupConnection {
            flags: 0b0001,
            ..ClientSetupConnection::new(Protocol::MiningProtocol)
        }),
    )
    .await;

    mock_downstream
        .wait_for_message_type_and_clean_queue(MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS)
        .await;

    let open_extended_mining_channel = AnyMessageOwned::Mining(
        MiningOwned::OpenExtendedMiningChannel(OpenExtendedMiningChannelOwned {
            request_id: 100u32,
            user_identity: "user_identity".try_into().unwrap(),
            nominal_hash_rate: 1000.0,
            max_target: vec![0xff; 32].try_into().unwrap(),
            min_extranonce_size: 8,
        }),
    );
    mock_downstream.send(open_extended_mining_channel).await;

    mock_downstream
        .wait_for_message_type(MESSAGE_TYPE_OPEN_MINING_CHANNEL_ERROR)
        .await;

    let error = loop {
        match mock_downstream.next_message() {
            Some((_, AnyMessageOwned::Mining(MiningOwned::OpenMiningChannelError(msg)))) => {
                break msg;
            }
            _ => continue,
        }
    };

    assert_eq!(
        error.error_code.as_str(),
        ERROR_CODE_OPEN_MINING_CHANNEL_EXTENDED_CHANNELS_NOT_SUPPORTED_FOR_STANDARD_JOBS
    );

    pool.shutdown().await;
}

// A Pool whose Template Provider cannot be used keeps running and tries again, with its
// monitoring API up and its downstream port closed. Once a Template Provider answers on that
// address the Pool asks it for templates and opens its downstream port, without a restart. Here
// the first server does not speak the Template Distribution Protocol, so it refuses each
// `SetupConnection`.
#[tokio::test]
async fn pool_starts_mining_once_its_template_provider_answers() {
    start_tracing();

    let tp_addr = get_available_address();
    let refusing = MockServer::new(
        tp_addr,
        Some(ServerSetupConnection::new([(Protocol::MiningProtocol, 0)])),
    )
    .await;
    let (pool, pool_addr, monitoring_addr) =
        start_pool(sv2_tp_config(tp_addr), vec![], vec![], true, 1).await;
    let monitoring =
        MonitoringApi::builder(monitoring_addr.expect("monitoring is enabled")).build();

    // Two attempts, each of which is refused.
    refusing.wait_for_close(0).await;
    refusing.wait_for_close(1).await;
    drop(refusing);
    let health: HealthResponse = monitoring.fetch_typed(routes::HEALTH).await;
    assert_eq!(
        health.status, "ok",
        "the monitoring API answers while the Pool has no Template Provider"
    );
    monitoring
        .poll_until(
            routes::STATE,
            Duration::from_secs(15),
            |state: &StateResponse| state.reason == Some(ReasonCode::TemplateProviderUnreachable),
        )
        .await;
    assert!(
        TcpStream::connect(pool_addr).await.is_err(),
        "the Pool accepts no downstream while it has no Template Provider"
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
    tokio::task::spawn_blocking(move || {
        wait_for_listener(
            pool_addr,
            Duration::from_secs(15),
            "the Pool's downstream port",
        )
    })
    .await
    .expect("the Pool opens its downstream port once it has a Template Provider");

    pool.shutdown().await;
}

// A Pool that loses its Template Provider disconnects its downstreams and closes its downstream
// port, so that they can go elsewhere, and keeps running. Once a Template Provider answers on
// that address again the Pool asks it for templates and opens its downstream port again. Its
// monitoring API answers in the meantime.
#[tokio::test]
async fn pool_starts_mining_again_once_its_template_provider_is_back() {
    start_tracing();

    let (tp, tp_addr) = start_template_provider(None, DifficultyLevel::Low);
    let (pool, pool_addr, monitoring_addr) =
        start_pool(sv2_tp_config(tp_addr), vec![], vec![], true, 1).await;
    let monitoring =
        MonitoringApi::builder(monitoring_addr.expect("monitoring is enabled")).build();
    let downstream = MockClient::new(
        pool_addr,
        Some(ClientSetupConnection::new(Protocol::MiningProtocol)),
    )
    .await;
    downstream
        .wait_for_message_type(MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS)
        .await;
    let health: HealthResponse = monitoring.fetch_typed(routes::HEALTH).await;
    assert_eq!(
        health.status, "ok",
        "the monitoring API answers while the Pool mines"
    );
    monitoring
        .poll_until(
            routes::STATE,
            Duration::from_secs(15),
            |state: &StateResponse| state.ready,
        )
        .await;

    drop(tp);
    downstream.wait_for_close().await;
    // No Template Provider answers on that address, so the port stays closed once it is.
    tokio::time::sleep(ABSENCE_WINDOW).await;
    assert!(
        TcpStream::connect(pool_addr).await.is_err(),
        "the Pool accepts no downstream once it lost its Template Provider"
    );
    let health: HealthResponse = monitoring.fetch_typed(routes::HEALTH).await;
    assert_eq!(
        health.status, "ok",
        "the monitoring API answers once the Pool lost its Template Provider"
    );
    monitoring
        .poll_until(
            routes::STATE,
            Duration::from_secs(15),
            |state: &StateResponse| state.reason == Some(ReasonCode::TemplateProviderUnreachable),
        )
        .await;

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
    tokio::task::spawn_blocking(move || {
        wait_for_listener(
            pool_addr,
            Duration::from_secs(15),
            "the Pool's downstream port",
        )
    })
    .await
    .expect("the Pool opens its downstream port once its Template Provider is back");

    let health: HealthResponse = monitoring.fetch_typed(routes::HEALTH).await;
    assert_eq!(
        health.status, "ok",
        "the monitoring API answers once the Pool has a Template Provider again"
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

    pool.shutdown().await;
}

// A Pool that cannot reach Bitcoin Core keeps running, with its monitoring API up and its
// downstream port closed, and shuts down when asked.
#[tokio::test]
async fn pool_runs_without_serving_while_bitcoin_core_cannot_be_reached() {
    start_tracing();

    // No node runs on this data directory, which does not exist.
    let data_dir = std::env::temp_dir().join(format!("no-bitcoin-core-{}", std::process::id()));
    let (pool, pool_addr, monitoring_addr) =
        start_pool(ipc_config(data_dir, false, None), vec![], vec![], true, 1).await;
    let monitoring =
        MonitoringApi::builder(monitoring_addr.expect("monitoring is enabled")).build();

    // Long enough for the Pool to try again.
    tokio::time::sleep(ABSENCE_WINDOW).await;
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
        TcpStream::connect(pool_addr).await.is_err(),
        "the Pool accepts no downstream while Bitcoin Core cannot be reached"
    );

    tokio::time::timeout(Duration::from_secs(15), pool.shutdown())
        .await
        .expect("the Pool shuts down while Bitcoin Core cannot be reached");
}

// A Pool whose Bitcoin Core node goes away disconnects its downstreams and closes its downstream
// port, and keeps running with its monitoring API up. So does a Pool with a Job Declaration
// Server, which has a connection to Bitcoin Core of its own and closes its port too.
#[tokio::test]
async fn pool_stops_serving_when_bitcoin_core_goes_away() {
    start_tracing();

    for with_jds in [false, true] {
        let what = if with_jds {
            "with a Job Declaration Server"
        } else {
            "without a Job Declaration Server"
        };
        let bitcoin_core = start_bitcoin_core_latest(DifficultyLevel::Low);
        let (pool, pool_addr, jds_addr, monitoring_addr) = if with_jds {
            let (pool, pool_addr, jds_addr, monitoring_addr) =
                start_pool_with_jds(&bitcoin_core, vec![], vec![], true).await;
            (pool, pool_addr, Some(jds_addr), monitoring_addr)
        } else {
            let (pool, pool_addr, monitoring_addr) = start_pool(
                ipc_config(
                    bitcoin_core.data_dir().clone(),
                    bitcoin_core.is_signet(),
                    None,
                ),
                vec![],
                vec![],
                true,
                1,
            )
            .await;
            (pool, pool_addr, None, monitoring_addr)
        };
        let monitoring =
            MonitoringApi::builder(monitoring_addr.expect("monitoring is enabled")).build();
        let downstream = MockClient::new(
            pool_addr,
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
        // Bitcoin Core is not coming back, so neither are the ports once they are closed.
        tokio::time::sleep(ABSENCE_WINDOW).await;
        for addr in [Some(pool_addr), jds_addr].into_iter().flatten() {
            assert!(
                TcpStream::connect(addr).await.is_err(),
                "the Pool accepts no connection on {addr} once Bitcoin Core is gone, {what}"
            );
        }
        let health: HealthResponse = monitoring.fetch_typed(routes::HEALTH).await;
        assert_eq!(
            health.status, "ok",
            "the monitoring API answers once Bitcoin Core is gone, {what}"
        );
        monitoring
            .poll_until(
                routes::STATE,
                Duration::from_secs(15),
                |state: &StateResponse| {
                    state.reason == Some(ReasonCode::TemplateProviderUnreachable)
                },
            )
            .await;

        pool.shutdown().await;
    }
}

// A Pool that cannot open its downstream port keeps running and tries again: each attempt connects
// to the Template Provider anew. Once the port is free the Pool opens it. The Pool opens that port
// only once its Template Provider has answered its `SetupConnection`, so the test takes the
// address before the Template Provider answers.
#[tokio::test]
async fn pool_serves_downstreams_once_its_listening_address_is_free() {
    start_tracing();

    let tp_addr = get_available_address();
    let tp = MockServer::new(tp_addr, None).await;
    let (pool, pool_addr, monitoring_addr) =
        start_pool(sv2_tp_config(tp_addr), vec![], vec![], true, 1).await;
    let monitoring =
        MonitoringApi::builder(monitoring_addr.expect("monitoring is enabled")).build();
    // Each attempt connects to the Template Provider again. The first two cannot open the port.
    let mut taken = None;
    for connection in 0..3 {
        tp.wait_for_message_type(connection, MESSAGE_TYPE_SETUP_CONNECTION)
            .await;
        if connection == 0 {
            taken = Some(
                TcpListener::bind(pool_addr)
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
        wait_for_listener(
            pool_addr,
            Duration::from_secs(15),
            "the Pool's downstream port",
        )
    })
    .await
    .expect("the Pool opens its downstream port once the address is free");
    // The port is no longer what keeps the Pool from being ready. This Template Provider sends no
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

    pool.shutdown().await;
}

// A component of the Pool that stops on an error ends mining as it stands, not the Pool: its
// downstreams are disconnected, and it starts mining again, connecting to the Template Provider
// anew. Here the error is a template whose coinbase prefix leaves no room in the scriptSig, which
// a downstream's jobs cannot be built from.
#[tokio::test]
async fn pool_starts_mining_again_after_a_component_stopped_on_an_error() {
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
    let (pool, pool_addr, monitoring_addr) =
        start_pool(sv2_tp_config(tp_addr), vec![], vec![], true, 1).await;
    let monitoring =
        MonitoringApi::builder(monitoring_addr.expect("monitoring is enabled")).build();
    tp.wait_for_message_type_and_clean_queue(0, MESSAGE_TYPE_COINBASE_OUTPUT_CONSTRAINTS)
        .await;

    // The Template Provider sends future template 1 and the prevhash activating it, which the
    // Pool accepts downstreams from.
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
            stratum_apps::stratum_core::template_distribution_sv2::SetNewPrevHashOwned {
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
        pool_addr,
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

    pool.shutdown().await;
}
