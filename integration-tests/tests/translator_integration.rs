use stratum_apps::stratum_core::parsers_sv2::{AnyMessageOwned, CommonMessagesOwned};
// This file contains integration tests for the `TranslatorSv2` module.
use integration_tests_sv2::{
    interceptor::{IgnoreMessage, MessageDirection, ReplaceMessage},
    mocks::{MockServer, ServerSetupConnection},
    prometheus_metrics_assertions::MonitoringApi,
    start_sv2_translator_with_user_identities,
    sv1_sniffer::SV1MessageFilter,
    template_provider::DifficultyLevel,
    utils::{ABSENCE_WINDOW, get_available_address},
    *,
};
use stratum_apps::{
    config_helpers::CoinbaseRewardScript,
    monitoring::{
        HealthResponse, ReasonCode, ServerChannelsResponse, StateResponse, Sv1ClientsResponse,
        routes,
    },
    stratum_core::{
        bitcoin::{Amount, TxOut, consensus::serialize},
        mining_sv2::*,
    },
    upstream_selector::ATTEMPTS_PER_UPSTREAM,
};
use tokio::net::{TcpListener, TcpStream};

use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};
use stratum_apps::stratum_core::{
    binary_sv2::{Seq0255Owned, Sv2OptionOwned},
    common_messages_sv2::{
        ChannelEndpointChangedOwned, MESSAGE_TYPE_SETUP_CONNECTION,
        MESSAGE_TYPE_SETUP_CONNECTION_ERROR, MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS, Protocol,
        ReconnectOwned, SetupConnectionErrorOwned, SetupConnectionSuccessOwned,
    },
    mining_sv2::{
        MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
        MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS,
    },
    parsers_sv2::{self},
    sv1_api,
    template_distribution_sv2::MESSAGE_TYPE_SUBMIT_SOLUTION,
};

const PAYOUT_VERIFICATION_MINER_ADDRESS: &str = "tb1qpusf5256yxv50qt0pm0tue8k952fsu5lzsphft";

// This test runs an sv2 translator between an sv1 mining device and a pool. the connection between
// the translator and the pool is intercepted by a sniffer. The test checks if the translator and
// the pool exchange the correct messages upon connection. And that the miner is able to submit
// shares.
#[tokio::test]
async fn translate_sv1_to_sv2_successfully() {
    start_tracing();
    let (_tp, tp_addr) = start_template_provider(None, DifficultyLevel::Low);
    let (pool, pool_addr, _) = start_pool(sv2_tp_config(tp_addr), vec![], vec![], false, 1).await;
    let (pool_translator_sniffer, pool_translator_sniffer_addr) =
        start_sniffer("0", pool_addr, false, vec![], None);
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
    pool_translator_sniffer
        .wait_for_message_type(MessageDirection::ToUpstream, MESSAGE_TYPE_SETUP_CONNECTION)
        .await;
    pool_translator_sniffer
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
        )
        .await;
    pool_translator_sniffer
        .wait_for_message_type(
            MessageDirection::ToUpstream,
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
        )
        .await;
    pool_translator_sniffer
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS,
        )
        .await;
    pool_translator_sniffer
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB,
        )
        .await;
    pool_translator_sniffer
        .wait_for_message_type(
            MessageDirection::ToUpstream,
            MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED,
        )
        .await;
    shutdown_all!(translator, pool);
}

/// Checks that tProxy mines when payout verification passes for legacy address and donation
/// identities.
#[tokio::test]
async fn translator_mines_when_payout_matches_address_or_donation_identity() {
    start_tracing();

    let miner_script_pubkey = CoinbaseRewardScript::from_descriptor(&format!(
        "addr({PAYOUT_VERIFICATION_MINER_ADDRESS})"
    ))
    .unwrap()
    .script_pubkey();
    let pool_script_pubkey =
        CoinbaseRewardScript::from_descriptor(&format!("addr({POOL_COINBASE_REWARD_ADDRESS})"))
            .unwrap()
            .script_pubkey();

    let mut legacy_solo_coinbase_tx_suffix = hex::decode("feffffff").unwrap();
    legacy_solo_coinbase_tx_suffix.extend(serialize(&vec![
        TxOut {
            value: Amount::from_sat(4_955_000_000),
            script_pubkey: miner_script_pubkey.clone(),
        },
        TxOut {
            value: Amount::from_sat(45_000_000),
            script_pubkey: pool_script_pubkey.clone(),
        },
    ]));
    legacy_solo_coinbase_tx_suffix.extend([0, 0, 0, 0]);

    let mut partial_donation_coinbase_tx_suffix = hex::decode("feffffff").unwrap();
    partial_donation_coinbase_tx_suffix.extend(serialize(&vec![
        TxOut {
            value: Amount::from_sat(500_000_000),
            script_pubkey: pool_script_pubkey.clone(),
        },
        TxOut {
            value: Amount::from_sat(4_500_000_000),
            script_pubkey: miner_script_pubkey.clone(),
        },
    ]));
    partial_donation_coinbase_tx_suffix.extend([0, 0, 0, 0]);

    // Simulates pools that leave extra coinbase scriptSig bytes after the extranonce.
    let mut suffix_with_remaining_scriptsig_bytes =
        hex::decode("2f4e65787573506f6f6c2ffeffffff").unwrap();
    suffix_with_remaining_scriptsig_bytes.extend(serialize(&vec![
        TxOut {
            value: Amount::from_sat(4_955_000_000),
            script_pubkey: miner_script_pubkey,
        },
        TxOut {
            value: Amount::from_sat(45_000_000),
            script_pubkey: pool_script_pubkey,
        },
    ]));
    suffix_with_remaining_scriptsig_bytes.extend([0, 0, 0, 0]);

    let default_coinbase_tx_prefix = hex::decode("02000000010000000000000000000000000000000000000000000000000000000000000000ffffffff225200162f5374726174756d2056322053524920506f6f6c2f2f08").unwrap();
    // Extra `/NexusPool/` scriptSig bytes increase the prefix scriptSig length from 0x22 to 0x2d.
    let coinbase_tx_prefix_with_remaining_scriptsig_bytes = hex::decode("02000000010000000000000000000000000000000000000000000000000000000000000000ffffffff2d5200162f5374726174756d2056322053524920506f6f6c2f2f08").unwrap();

    for (user_identity, coinbase_tx_prefix, coinbase_tx_suffix) in [
        (
            PAYOUT_VERIFICATION_MINER_ADDRESS.to_string(),
            default_coinbase_tx_prefix.clone(),
            legacy_solo_coinbase_tx_suffix,
        ),
        (
            format!("sri/donate/10/{PAYOUT_VERIFICATION_MINER_ADDRESS}/worker"),
            default_coinbase_tx_prefix,
            partial_donation_coinbase_tx_suffix,
        ),
        (
            PAYOUT_VERIFICATION_MINER_ADDRESS.to_string(),
            coinbase_tx_prefix_with_remaining_scriptsig_bytes,
            suffix_with_remaining_scriptsig_bytes,
        ),
    ] {
        let mock_upstream_addr = get_available_address();
        let mock_upstream = MockServer::new(
            mock_upstream_addr,
            Some(ServerSetupConnection::new([(Protocol::MiningProtocol, 0)])),
        )
        .await;

        let (translator, tproxy_addr, _) = start_sv2_translator_with_user_identity(
            &[mock_upstream_addr],
            false,
            vec![],
            vec![],
            None,
            user_identity,
            true,
            false,
        )
        .await;
        let (_minerd_process, _minerd_addr) = start_minerd(tproxy_addr, None, None, false).await;
        answer_own_channel_request(&mock_upstream).await;

        mock_upstream
            .wait_for_message_type(0, MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL)
            .await;
        let open_extended_mining_channel: OpenExtendedMiningChannelOwned = loop {
            match mock_upstream.next_message(0) {
                Some((
                    _,
                    AnyMessageOwned::Mining(parsers_sv2::MiningOwned::OpenExtendedMiningChannel(
                        msg,
                    )),
                )) => break msg,
                _ => continue,
            };
        };

        mock_upstream
            .send(
                0,
                AnyMessageOwned::Mining(
                    parsers_sv2::MiningOwned::OpenExtendedMiningChannelSuccess(
                        OpenExtendedMiningChannelSuccessOwned {
                            request_id: open_extended_mining_channel.request_id,
                            channel_id: 0,
                            // A compliant upstream never assigns a target easier than the requested
                            // one.
                            target: open_extended_mining_channel.max_target.clone(),
                            extranonce_size: 4,
                            extranonce_prefix: vec![0x00, 0x01, 0x00, 0x00].try_into().unwrap(),
                            group_channel_id: 100,
                        },
                    ),
                ),
            )
            .await;

        mock_upstream
            .send(
                0,
                AnyMessageOwned::Mining(parsers_sv2::MiningOwned::NewExtendedMiningJob(
                    NewExtendedMiningJobOwned {
                        channel_id: 0,
                        job_id: 1,
                        ntime_start: Sv2OptionOwned::new(None),
                        version: 0x20000000,
                        version_rolling_allowed: true,
                        merkle_path: Seq0255Owned::new(vec![]).unwrap(),
                        coinbase_tx_prefix: coinbase_tx_prefix.try_into().unwrap(),
                        coinbase_tx_suffix: coinbase_tx_suffix.try_into().unwrap(),
                    },
                )),
            )
            .await;
        mock_upstream
            .send(
                0,
                AnyMessageOwned::Mining(parsers_sv2::MiningOwned::SetNewPrevHash(
                    SetNewPrevHashOwned {
                        channel_id: 0,
                        job_id: 1,
                        prev_hash: hex::decode(
                            "3ab7089cd2cd30f133552cfde82c4cb239cd3c2310306f9d825e088a1772cc39",
                        )
                        .unwrap()
                        .try_into()
                        .unwrap(),
                        ntime_start: 1766782170,
                        nbits: 0x207fffff,
                    },
                )),
            )
            .await;
        mock_upstream
            .wait_for_message_type(0, MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED)
            .await;

        translator.shutdown().await;
    }
}

/// Checks that tProxy falls back when the upstream job pays the wrong address.
#[tokio::test]
async fn translator_falls_back_when_payout_does_not_match_user_identity() {
    start_tracing();

    let mut wrong_coinbase_tx_suffix = hex::decode("feffffff").unwrap();
    wrong_coinbase_tx_suffix.extend(serialize(&vec![TxOut {
        value: Amount::from_sat(5_000_000_000),
        script_pubkey: CoinbaseRewardScript::from_descriptor(&format!(
            "addr({POOL_COINBASE_REWARD_ADDRESS})"
        ))
        .unwrap()
        .script_pubkey(),
    }]));
    wrong_coinbase_tx_suffix.extend([0, 0, 0, 0]);

    let primary_upstream_addr = get_available_address();
    let primary_upstream = MockServer::new(
        primary_upstream_addr,
        Some(ServerSetupConnection::new([(Protocol::MiningProtocol, 0)])),
    )
    .await;

    let fallback_upstream_addr = get_available_address();
    let fallback_upstream = MockServer::new(
        fallback_upstream_addr,
        Some(ServerSetupConnection::new([(Protocol::MiningProtocol, 0)])),
    )
    .await;

    let (translator, tproxy_addr, _) = start_sv2_translator_with_user_identity(
        &[primary_upstream_addr, fallback_upstream_addr],
        false,
        vec![],
        vec![],
        None,
        PAYOUT_VERIFICATION_MINER_ADDRESS.to_string(),
        true,
        false,
    )
    .await;
    let (minerd_process, _minerd_addr) = start_minerd(tproxy_addr, None, None, false).await;
    answer_own_channel_request(&primary_upstream).await;

    primary_upstream
        .wait_for_message_type(0, MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL)
        .await;
    let open_extended_mining_channel: OpenExtendedMiningChannelOwned = loop {
        match primary_upstream.next_message(0) {
            Some((
                _,
                AnyMessageOwned::Mining(parsers_sv2::MiningOwned::OpenExtendedMiningChannel(msg)),
            )) => break msg,
            _ => continue,
        };
    };

    primary_upstream
        .send(
            0,
            AnyMessageOwned::Mining(parsers_sv2::MiningOwned::OpenExtendedMiningChannelSuccess(
                OpenExtendedMiningChannelSuccessOwned {
                    request_id: open_extended_mining_channel.request_id,
                    channel_id: 0,
                    // A compliant upstream never assigns a target easier than the requested one.
                    target: open_extended_mining_channel.max_target.clone(),
                    extranonce_size: 4,
                    extranonce_prefix: vec![0x00, 0x01, 0x00, 0x00].try_into().unwrap(),
                    group_channel_id: 100,
                },
            )),
        )
        .await;

    primary_upstream
        .send(0, AnyMessageOwned::Mining(parsers_sv2::MiningOwned::NewExtendedMiningJob(NewExtendedMiningJobOwned {
            channel_id: 0,
            job_id: 1,
            ntime_start: Sv2OptionOwned::new(None),
            version: 0x20000000,
            version_rolling_allowed: true,
            merkle_path: Seq0255Owned::new(vec![]).unwrap(),
            coinbase_tx_prefix: hex::decode("02000000010000000000000000000000000000000000000000000000000000000000000000ffffffff225200162f5374726174756d2056322053524920506f6f6c2f2f08").unwrap().try_into().unwrap(),
            coinbase_tx_suffix: wrong_coinbase_tx_suffix.try_into().unwrap(),
        })))
        .await;
    assert!(
        primary_upstream
            .assert_message_not_present(
                0,
                MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED,
                Duration::from_secs(2),
            )
            .await,
        "tProxy should not submit shares to the upstream that failed payout verification"
    );

    fallback_upstream
        .wait_for_message_type(0, MESSAGE_TYPE_SETUP_CONNECTION)
        .await;

    drop(minerd_process);
    translator.shutdown().await;
}

// Demonstrates the scenario where TProxy falls back to the secondary pool
// after the primary pool returns a `SetupConnection.Error`.
#[tokio::test]
async fn test_translator_fallback_on_setup_connection_error() {
    start_tracing();
    let (_tp, tp_addr) = start_template_provider(None, DifficultyLevel::Low);
    let (pool_1, pool_addr_1, _) =
        start_pool(sv2_tp_config(tp_addr), vec![], vec![], false, 1).await;
    let (pool_2, pool_addr_2, _) =
        start_pool(sv2_tp_config(tp_addr), vec![], vec![], false, 1).await;

    let random_error_code = "Something went wrong".to_string();

    let setup_connection_success_replace = ReplaceMessage::new(
        MessageDirection::ToDownstream,
        MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
        AnyMessageOwned::Common(parsers_sv2::CommonMessagesOwned::SetupConnectionError(
            SetupConnectionErrorOwned {
                flags: 0,
                error_code: random_error_code.try_into().unwrap(),
            },
        )),
    );

    let (pool_translator_sniffer_1, pool_translator_sniffer_addr_1) = start_sniffer(
        "A",
        pool_addr_1,
        false,
        vec![setup_connection_success_replace.into()],
        None,
    );

    let (pool_translator_sniffer_2, pool_translator_sniffer_addr_2) =
        start_sniffer("B", pool_addr_2, false, vec![], None);

    let (translator, tproxy_addr, _) = start_sv2_translator(
        &[
            pool_translator_sniffer_addr_1,
            pool_translator_sniffer_addr_2,
        ],
        false,
        vec![],
        vec![],
        None,
        false,
    )
    .await;

    let (_minerd_process, _minerd_addr) = start_minerd(tproxy_addr, None, None, false).await;

    pool_translator_sniffer_1
        .wait_for_message_type(MessageDirection::ToUpstream, MESSAGE_TYPE_SETUP_CONNECTION)
        .await;
    pool_translator_sniffer_1
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_SETUP_CONNECTION_ERROR,
        )
        .await;

    pool_translator_sniffer_2
        .wait_for_message_type(MessageDirection::ToUpstream, MESSAGE_TYPE_SETUP_CONNECTION)
        .await;

    pool_translator_sniffer_2
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
        )
        .await;

    pool_translator_sniffer_2
        .wait_for_message_type(
            MessageDirection::ToUpstream,
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
        )
        .await;
    pool_translator_sniffer_2
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS,
        )
        .await;
    shutdown_all!(translator, pool_2, pool_1);
}

// Demonstrates the scenario where the primary pool returns an `OpenMiningChannel.Error`,
// causing TProxy to fall back to the secondary pool.
#[tokio::test]
async fn test_translator_fallback_on_open_mining_message_error() {
    assert_fallback_on_open_mining_channel_error(false, true).await;
}

// The same rejection also falls back in aggregated mode, where it rejects the channel all miners
// share.
#[tokio::test]
async fn aggregated_translator_fallback_on_open_mining_message_error() {
    assert_fallback_on_open_mining_channel_error(true, true).await;
}

// In aggregated mode the shared channel is opened before any miner connects, so the rejection
// falls back with no miner connected, and tProxy opens the channel on the next upstream on its own.
#[tokio::test]
async fn aggregated_translator_fallback_on_open_mining_message_error_without_miners() {
    assert_fallback_on_open_mining_channel_error(true, false).await;
}

async fn assert_fallback_on_open_mining_channel_error(
    aggregate_channels: bool,
    connect_miner: bool,
) {
    start_tracing();
    let (_tp, tp_addr) = start_template_provider(None, DifficultyLevel::Low);
    let (pool_1, pool_addr_1, _) =
        start_pool(sv2_tp_config(tp_addr), vec![], vec![], false, 1).await;
    let (pool_2, pool_addr_2, _) =
        start_pool(sv2_tp_config(tp_addr), vec![], vec![], false, 1).await;

    let random_error_code = "Something went wrong".to_string();

    let open_mining_channel_success_replace = ReplaceMessage::new(
        MessageDirection::ToDownstream,
        MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS,
        AnyMessageOwned::Mining(parsers_sv2::MiningOwned::OpenMiningChannelError(
            OpenMiningChannelErrorOwned {
                request_id: 0,
                error_code: random_error_code.try_into().unwrap(),
            },
        )),
    );

    let (pool_translator_sniffer_1, pool_translator_sniffer_addr_1) = start_sniffer(
        "A",
        pool_addr_1,
        false,
        vec![open_mining_channel_success_replace.into()],
        None,
    );

    let (pool_translator_sniffer_2, pool_translator_sniffer_addr_2) =
        start_sniffer("B", pool_addr_2, false, vec![], None);

    let (translator, tproxy_addr, _) = start_sv2_translator(
        &[
            pool_translator_sniffer_addr_1,
            pool_translator_sniffer_addr_2,
        ],
        aggregate_channels,
        vec![],
        vec![],
        None,
        false,
    )
    .await;

    let _minerd = if connect_miner {
        Some(start_minerd(tproxy_addr, None, None, false).await)
    } else {
        None
    };

    pool_translator_sniffer_1
        .wait_for_message_type(MessageDirection::ToUpstream, MESSAGE_TYPE_SETUP_CONNECTION)
        .await;
    pool_translator_sniffer_1
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
        )
        .await;
    pool_translator_sniffer_1
        .wait_for_message_type(
            MessageDirection::ToUpstream,
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
        )
        .await;

    pool_translator_sniffer_2
        .wait_for_message_type(MessageDirection::ToUpstream, MESSAGE_TYPE_SETUP_CONNECTION)
        .await;

    pool_translator_sniffer_2
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
        )
        .await;

    pool_translator_sniffer_2
        .wait_for_message_type(
            MessageDirection::ToUpstream,
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
        )
        .await;

    pool_translator_sniffer_2
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS,
        )
        .await;
    shutdown_all!(translator, pool_2, pool_1);
}

// This test verifies that the translator sends keepalive jobs to downstream miners when no new
// jobs are received from upstream, and that shares submitted for keepalive jobs are properly
// received by the pool. Keepalive job_id(s) use the format `{original_job_id}#{counter}`.
#[tokio::test]
async fn test_translator_keepalive_job_sent_and_share_received_by_pool() {
    start_tracing();
    let (_tp, tp_addr) = start_template_provider(None, DifficultyLevel::High);
    let (pool, pool_addr, _) = start_pool(sv2_tp_config(tp_addr), vec![], vec![], false, 1).await;
    let (pool_translator_sniffer, pool_translator_sniffer_addr) =
        start_sniffer("0", pool_addr, false, vec![], None);

    // Start translator with a short keepalive interval (5 seconds)
    let keepalive_interval_secs = 5_u16;
    let (translator, tproxy_addr, _) = start_sv2_translator(
        &[pool_translator_sniffer_addr],
        false,
        vec![],
        vec![],
        Some(keepalive_interval_secs),
        false,
    )
    .await;
    let (sv1_sniffer, sv1_sniffer_addr) = start_sv1_sniffer(tproxy_addr);
    let (_minerd_process, _minerd_addr) = start_minerd(sv1_sniffer_addr, None, None, false).await;

    sv1_sniffer
        .wait_for_message(&["mining.notify"], MessageDirection::ToDownstream)
        .await;

    pool_translator_sniffer
        .wait_for_message_type(
            MessageDirection::ToUpstream,
            MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED,
        )
        .await;

    // Wait for keepalive interval plus some buffer time
    tokio::time::sleep(std::time::Duration::from_secs(
        keepalive_interval_secs as u64 + 3,
    ))
    .await;

    // Wait for a keepalive mining.notify message (job_id contains '#' delimiter)
    sv1_sniffer
        .wait_for_keepalive_notify(MessageDirection::ToDownstream)
        .await;

    // Wait for the share submission success message
    // This proves the keepalive job was valid and the share was properly mapped
    pool_translator_sniffer
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS,
        )
        .await;
    shutdown_all!(translator, pool);
}

// Verifies that aggregated tProxy does not send UpdateChannel upstream if an SV1
// downstream disconnects before the aggregated upstream channel has opened (see #543).
#[tokio::test]
async fn aggregated_translator_does_not_send_update_channel_before_channel_opens() {
    start_tracing();

    let (_tp, tp_addr) = start_template_provider(None, DifficultyLevel::Low);
    let (pool, pool_addr, _) = start_pool(sv2_tp_config(tp_addr), vec![], vec![], false, 1).await;
    let ignore_open_channel = IgnoreMessage::new(
        MessageDirection::ToUpstream,
        MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
    );
    let (pool_translator_sniffer, pool_translator_sniffer_addr) = start_sniffer(
        "0",
        pool_addr,
        false,
        vec![ignore_open_channel.into()],
        None,
    );
    let (translator, tproxy_addr, _) = start_sv2_translator(
        &[pool_translator_sniffer_addr],
        true,
        vec![],
        vec![],
        None,
        false,
    )
    .await;
    let (sv1_sniffer, sv1_sniffer_addr) = start_sv1_sniffer(tproxy_addr);

    pool_translator_sniffer
        .wait_for_message_type(MessageDirection::ToUpstream, MESSAGE_TYPE_SETUP_CONNECTION)
        .await;
    pool_translator_sniffer
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
        )
        .await;
    pool_translator_sniffer.clean_queue(MessageDirection::ToUpstream);

    let (minerd_process, _) = start_minerd(sv1_sniffer_addr, None, None, false).await;
    sv1_sniffer
        .wait_for_message(&["mining.subscribe"], MessageDirection::ToUpstream)
        .await;
    // Give tProxy time to process the subscribed downstream and hit the ignored OpenExtended path.
    tokio::time::sleep(Duration::from_secs(1)).await;

    drop(minerd_process);

    assert!(
        pool_translator_sniffer
            .assert_message_not_present(
                MessageDirection::ToUpstream,
                MESSAGE_TYPE_UPDATE_CHANNEL,
                Duration::from_secs(2),
            )
            .await
    );

    shutdown_all!(translator, pool);
}

// This test launches a tProxy in aggregated mode and leverages a Sniffer to test the correct
// functionalities of grouping extended channels.
#[tokio::test]
async fn aggregated_translator_correctly_deals_with_group_channels() {
    start_tracing();
    let (tp, tp_addr) = start_template_provider(None, DifficultyLevel::Low);
    tp.fund_wallet().unwrap();

    // block SubmitSolution messages from arriving to TP
    // so we avoid shares triggering chain tip updates
    // which we want to do explicitly via generate_blocks()
    let ignore_submit_solution =
        IgnoreMessage::new(MessageDirection::ToUpstream, MESSAGE_TYPE_SUBMIT_SOLUTION);
    let (_sniffer_pool_tp, sniffer_pool_tp_addr) = start_sniffer(
        "0",
        tp_addr,
        false,
        vec![ignore_submit_solution.into()],
        None,
    );

    let (pool, pool_addr, _) = start_pool(
        sv2_tp_config(sniffer_pool_tp_addr),
        vec![],
        vec![],
        false,
        1,
    )
    .await;

    // ignore SubmitSharesSuccess messages, so we can keep the assertion flow simple
    let ignore_submit_shares_success = IgnoreMessage::new(
        MessageDirection::ToDownstream,
        MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS,
    );
    let (sniffer, sniffer_addr) = start_sniffer(
        "0",
        pool_addr,
        false,
        vec![ignore_submit_shares_success.into()],
        None,
    );

    // aggregated tProxy
    let (translator, tproxy_addr, _) =
        start_sv2_translator(&[sniffer_addr], true, vec![], vec![], None, false).await;

    sniffer
        .wait_for_message_type_and_clean_queue(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
        )
        .await;

    let mut minerd_vec = Vec::new();

    // start the first minerd process, to trigger the first OpenExtendedMiningChannel message
    let (minerd_process, _minerd_addr) = start_minerd(tproxy_addr, None, None, false).await;
    minerd_vec.push(minerd_process);

    sniffer
        .wait_for_message_type_and_clean_queue(
            MessageDirection::ToUpstream,
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
        )
        .await;
    sniffer
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS,
        )
        .await;

    // save the aggregated and group channel IDs
    let (aggregated_channel_id, group_channel_id) = match sniffer.next_message_from_upstream() {
        Some((
            _,
            AnyMessageOwned::Mining(parsers_sv2::MiningOwned::OpenExtendedMiningChannelSuccess(
                msg,
            )),
        )) => (msg.channel_id, msg.group_channel_id),
        msg => panic!(
            "Expected OpenExtendedMiningChannelSuccess message, found: {:?}",
            msg
        ),
    };

    // wait for the expected NewExtendedMiningJob and SetNewPrevHash messages
    // and clean the queue
    sniffer
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB,
        )
        .await;
    sniffer
        .wait_for_message_type_and_clean_queue(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_MINING_SET_NEW_PREV_HASH,
        )
        .await;

    // open a few more extended channels to be aggregated with the first one
    const N_MINERDS: u32 = 5;
    for _i in 0..N_MINERDS {
        let (minerd_process, _minerd_addr) = start_minerd(tproxy_addr, None, None, false).await;
        minerd_vec.push(minerd_process);

        // wait a bit
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;

        // assert no furter OpenExtendedMiningChannel messages are sent
        sniffer
            .assert_message_not_present(
                MessageDirection::ToUpstream,
                MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
                std::time::Duration::from_secs(1),
            )
            .await;
    }

    // wait for a SubmitSharesExtended message
    sniffer
        .wait_for_message_type(
            MessageDirection::ToUpstream,
            MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED,
        )
        .await;

    let share_channel_id = loop {
        match sniffer.next_message_from_downstream() {
            Some((
                _,
                AnyMessageOwned::Mining(parsers_sv2::MiningOwned::SubmitSharesExtended(msg)),
            )) => break msg.channel_id,
            // Opening an aggregated downstream or vardiff may enqueue an UpdateChannel before the
            // share.
            Some((_, AnyMessageOwned::Mining(parsers_sv2::MiningOwned::UpdateChannel(_)))) => {
                continue;
            }
            msg => panic!("Expected SubmitSharesExtended message, found: {:?}", msg),
        }
    };

    assert_eq!(
        aggregated_channel_id, share_channel_id,
        "Share submitted to the correct channel ID"
    );
    assert_ne!(
        share_channel_id, group_channel_id,
        "Share NOT submitted to the group channel ID"
    );

    // wait for another share, so we can clean the queue
    sniffer
        .wait_for_message_type_and_clean_queue(
            MessageDirection::ToUpstream,
            MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED,
        )
        .await;

    // now let's force a mempool update, so we trigger a NewExtendedMiningJob message
    // it's actually directed to the group channel Id, not the aggregated channel Id
    // nevertheless, tProxy should still submit the share to the aggregated channel Id
    tp.create_mempool_transaction().unwrap();

    sniffer
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB,
        )
        .await;
    let new_extended_mining_job = loop {
        match sniffer.next_message_from_upstream() {
            Some((
                _,
                AnyMessageOwned::Mining(parsers_sv2::MiningOwned::NewExtendedMiningJob(msg)),
            )) => break msg,
            // Every aggregate UpdateChannel is answered with SetTarget on this queue.
            Some((_, AnyMessageOwned::Mining(parsers_sv2::MiningOwned::SetTarget(_)))) => continue,
            msg => panic!("Expected NewExtendedMiningJob message, found: {:?}", msg),
        }
    };

    // here we're actually asserting pool behavior, not tProxy
    // but still good to have, to ensure the global sanity of the test
    assert_ne!(new_extended_mining_job.channel_id, aggregated_channel_id);
    assert_eq!(new_extended_mining_job.channel_id, group_channel_id);

    loop {
        sniffer
            .wait_for_message_type(
                MessageDirection::ToUpstream,
                MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED,
            )
            .await;
        let submit_shares_extended = match sniffer.next_message_from_downstream() {
            Some((
                _,
                AnyMessageOwned::Mining(parsers_sv2::MiningOwned::SubmitSharesExtended(msg)),
            )) => msg,
            // Opening an aggregated downstream or vardiff may enqueue an UpdateChannel before the
            // share.
            Some((_, AnyMessageOwned::Mining(parsers_sv2::MiningOwned::UpdateChannel(_)))) => {
                continue;
            }
            msg => panic!("Expected SubmitSharesExtended message, found: {:?}", msg),
        };

        // assert the share is submitted to the aggregated channel Id
        assert_eq!(submit_shares_extended.channel_id, aggregated_channel_id);
        assert_ne!(submit_shares_extended.channel_id, group_channel_id);

        if submit_shares_extended.job_id == 2 {
            break;
        }
    }

    // now let's force a chain tip update, so we trigger a SetNewPrevHash + NewExtendedMiningJob
    // message pair
    tp.generate_blocks(1);

    sniffer
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB,
        )
        .await;
    let new_extended_mining_job = loop {
        match sniffer.next_message_from_upstream() {
            Some((
                _,
                AnyMessageOwned::Mining(parsers_sv2::MiningOwned::NewExtendedMiningJob(msg)),
            )) => break msg,
            // Every aggregate UpdateChannel is answered with SetTarget on this queue.
            Some((_, AnyMessageOwned::Mining(parsers_sv2::MiningOwned::SetTarget(_)))) => continue,
            msg => panic!("Expected NewExtendedMiningJob message, found: {:?}", msg),
        }
    };

    // again, asserting pool behavior, not tProxy
    // just to ensure the global sanity of the test
    assert_ne!(new_extended_mining_job.channel_id, aggregated_channel_id);
    assert_eq!(new_extended_mining_job.channel_id, group_channel_id);

    sniffer
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_MINING_SET_NEW_PREV_HASH,
        )
        .await;
    let set_new_prev_hash = loop {
        match sniffer.next_message_from_upstream() {
            Some((_, AnyMessageOwned::Mining(parsers_sv2::MiningOwned::SetNewPrevHash(msg)))) => {
                break msg;
            }
            // Every aggregate UpdateChannel is answered with SetTarget on this queue.
            Some((_, AnyMessageOwned::Mining(parsers_sv2::MiningOwned::SetTarget(_)))) => continue,
            msg => panic!("Expected SetNewPrevHash message, found: {:?}", msg),
        }
    };

    // again, asserting pool behavior, not tProxy
    // just to ensure the global sanity of the test
    assert_eq!(set_new_prev_hash.channel_id, group_channel_id);
    assert_ne!(set_new_prev_hash.channel_id, aggregated_channel_id);

    loop {
        sniffer
            .wait_for_message_type(
                MessageDirection::ToUpstream,
                MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED,
            )
            .await;
        let submit_shares_extended = match sniffer.next_message_from_downstream() {
            Some((
                _,
                AnyMessageOwned::Mining(parsers_sv2::MiningOwned::SubmitSharesExtended(msg)),
            )) => msg,
            // Opening an aggregated downstream or vardiff may enqueue an UpdateChannel before the
            // share.
            Some((_, AnyMessageOwned::Mining(parsers_sv2::MiningOwned::UpdateChannel(_)))) => {
                continue;
            }
            msg => panic!("Expected SubmitSharesExtended message, found: {:?}", msg),
        };

        // assert the share is submitted to the aggregated channel Id
        assert_eq!(submit_shares_extended.channel_id, aggregated_channel_id);
        assert_ne!(submit_shares_extended.channel_id, group_channel_id);

        if submit_shares_extended.job_id == 3 {
            break;
        }
    }
    shutdown_all!(translator, pool);
}

// This test launches a tProxy in non-aggregated mode and leverages a Sniffer to test the
// correct functionalities of grouping extended channels.
#[tokio::test]
async fn non_aggregated_translator_correctly_deals_with_group_channels() {
    start_tracing();

    let (tp, tp_addr) = start_template_provider(None, DifficultyLevel::Low);
    tp.fund_wallet().unwrap();

    // block SubmitSolution messages from arriving to TP
    // so we avoid shares triggering chain tip updates
    // which we want to do explicitly via generate_blocks()
    let ignore_submit_solution =
        IgnoreMessage::new(MessageDirection::ToUpstream, MESSAGE_TYPE_SUBMIT_SOLUTION);
    let (_sniffer_pool_tp, sniffer_pool_tp_addr) = start_sniffer(
        "0",
        tp_addr,
        false,
        vec![ignore_submit_solution.into()],
        None,
    );

    let (pool, pool_addr, _) = start_pool(
        sv2_tp_config(sniffer_pool_tp_addr),
        vec![],
        vec![],
        false,
        1,
    )
    .await;

    // ignore SubmitSharesSuccess messages, so we can keep the assertion flow simple
    let ignore_submit_shares_success = IgnoreMessage::new(
        MessageDirection::ToDownstream,
        MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS,
    );
    let (sniffer, sniffer_addr) = start_sniffer(
        "0",
        pool_addr,
        false,
        vec![ignore_submit_shares_success.into()],
        None,
    );
    let (translator, tproxy_addr, _) =
        start_sv2_translator(&[sniffer_addr], false, vec![], vec![], None, false).await;

    sniffer
        .wait_for_message_type_and_clean_queue(
            MessageDirection::ToUpstream,
            MESSAGE_TYPE_SETUP_CONNECTION,
        )
        .await;
    sniffer
        .wait_for_message_type_and_clean_queue(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
        )
        .await;

    wait_for_own_channel_to_open(&sniffer).await;

    const N_EXTENDED_CHANNELS: u32 = 5;
    const EXPECTED_GROUP_CHANNEL_ID: u32 = 1;
    let mut minerd_vec = Vec::new();
    let mut sv1_sniffers = Vec::new();
    let mut channel_ids = Vec::new();

    for _i in 0..N_EXTENDED_CHANNELS {
        let (sv1_sniffer, sv1_sniffer_addr) = start_sv1_sniffer(tproxy_addr);
        sv1_sniffers.push(sv1_sniffer);
        let (minerd, _minerd_addr) = start_minerd(sv1_sniffer_addr, None, None, false).await;
        minerd_vec.push(minerd);
        sniffer
            .wait_for_message_type_and_clean_queue(
                MessageDirection::ToUpstream,
                MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            )
            .await;
        sniffer
            .wait_for_message_type(
                MessageDirection::ToDownstream,
                MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS,
            )
            .await;
        let open_extended_mining_channel_success = match sniffer.next_message_from_upstream() {
            Some((
                _,
                AnyMessageOwned::Mining(
                    parsers_sv2::MiningOwned::OpenExtendedMiningChannelSuccess(msg),
                ),
            )) => msg,
            msg => panic!(
                "Expected OpenExtendedMiningChannelSuccess message, found: {:?}",
                msg
            ),
        };
        let channel_id = open_extended_mining_channel_success.channel_id;
        channel_ids.push(channel_id);

        // we expect this initial NewExtendedMiningJob message to be directed to the newly created
        // channel ID, not the group channel ID this is actually asserting pool behavior,
        // not tProxy but still good to have, to ensure the global sanity of the test
        sniffer
            .wait_for_message_type(
                MessageDirection::ToDownstream,
                MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB,
            )
            .await;
        let new_extended_mining_job = match sniffer.next_message_from_upstream() {
            Some((
                _,
                AnyMessageOwned::Mining(parsers_sv2::MiningOwned::NewExtendedMiningJob(msg)),
            )) => msg,
            msg => panic!("Expected NewExtendedMiningJob message, found: {:?}", msg),
        };
        assert_eq!(new_extended_mining_job.channel_id, channel_id);
        assert_ne!(
            new_extended_mining_job.channel_id,
            EXPECTED_GROUP_CHANNEL_ID
        );

        // we expect this initial SetNewPrevHash message to be directed to the newly created channel
        // ID, not the group channel ID this is actually asserting pool behavior, not tProxy
        // but still good to have, to ensure the global sanity of the test
        sniffer
            .wait_for_message_type(
                MessageDirection::ToDownstream,
                MESSAGE_TYPE_MINING_SET_NEW_PREV_HASH,
            )
            .await;
        let set_new_prev_hash = match sniffer.next_message_from_upstream() {
            Some((_, AnyMessageOwned::Mining(parsers_sv2::MiningOwned::SetNewPrevHash(msg)))) => {
                msg
            }
            msg => panic!("Expected SetNewPrevHash message, found: {:?}", msg),
        };
        assert_eq!(set_new_prev_hash.channel_id, channel_id);
        assert_ne!(set_new_prev_hash.channel_id, EXPECTED_GROUP_CHANNEL_ID);
    }

    // all channels must submit at least one share with job_id = 1
    let mut channel_submitted_to: HashSet<u32> = channel_ids.clone().into_iter().collect();
    loop {
        sniffer
            .wait_for_message_type(
                MessageDirection::ToUpstream,
                MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED,
            )
            .await;
        let submit_shares_extended = match sniffer.next_message_from_downstream() {
            Some((
                _,
                AnyMessageOwned::Mining(parsers_sv2::MiningOwned::SubmitSharesExtended(msg)),
            )) => msg,
            // Vardiff may enqueue an UpdateChannel before the share on loaded CI runners.
            Some((_, AnyMessageOwned::Mining(parsers_sv2::MiningOwned::UpdateChannel(_)))) => {
                continue;
            }
            msg => panic!("Expected SubmitSharesExtended message, found: {:?}", msg),
        };

        if submit_shares_extended.job_id != 1 {
            continue;
        }

        assert_ne!(submit_shares_extended.channel_id, EXPECTED_GROUP_CHANNEL_ID);

        channel_submitted_to.remove(&submit_shares_extended.channel_id);
        if channel_submitted_to.is_empty() {
            break;
        }
    }

    // now let's force a mempool update, so we trigger a NewExtendedMiningJob message
    // that's actually directed to the group channel ID, and not each individual channel
    tp.create_mempool_transaction().unwrap();

    let new_extended_mining_job = loop {
        sniffer
            .wait_for_message_type(
                MessageDirection::ToDownstream,
                MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB,
            )
            .await;
        match sniffer.next_message_from_upstream() {
            Some((
                _,
                AnyMessageOwned::Mining(parsers_sv2::MiningOwned::NewExtendedMiningJob(msg)),
            )) => {
                break msg;
            }
            // Every vardiff UpdateChannel is answered with SetTarget on this queue.
            Some((_, AnyMessageOwned::Mining(parsers_sv2::MiningOwned::SetTarget(_)))) => continue,
            msg => panic!("Expected NewExtendedMiningJob message, found: {:?}", msg),
        }
    };
    assert_eq!(
        new_extended_mining_job.channel_id,
        EXPECTED_GROUP_CHANNEL_ID
    );

    // all channels must submit at least one share with job_id = 2
    let mut channel_submitted_to: HashSet<u32> = channel_ids.clone().into_iter().collect();
    loop {
        sniffer
            .wait_for_message_type(
                MessageDirection::ToUpstream,
                MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED,
            )
            .await;
        let submit_shares_extended = match sniffer.next_message_from_downstream() {
            Some((
                _,
                AnyMessageOwned::Mining(parsers_sv2::MiningOwned::SubmitSharesExtended(msg)),
            )) => msg,
            // Vardiff may enqueue an UpdateChannel before the share on loaded CI runners.
            Some((_, AnyMessageOwned::Mining(parsers_sv2::MiningOwned::UpdateChannel(_)))) => {
                continue;
            }
            msg => panic!("Expected SubmitSharesExtended message, found: {:?}", msg),
        };

        if submit_shares_extended.job_id != 2 {
            continue;
        }

        assert_ne!(submit_shares_extended.channel_id, EXPECTED_GROUP_CHANNEL_ID);

        channel_submitted_to.remove(&submit_shares_extended.channel_id);
        if channel_submitted_to.is_empty() {
            break;
        }
    }

    // take the mining.notify prevhash from the first miner
    let prevhash_before_chain_tip_update = {
        let mut prevhash_before_chain_tip_update = None;
        sv1_sniffers[0]
            .wait_and_assert(
                SV1MessageFilter::WithMessageName("mining.notify"),
                MessageDirection::ToDownstream,
                |msg| match msg {
                    sv1_api::Message::Request(notif) => {
                        let Ok(sv1_api::ServerToClient::Notify(notify)) =
                            sv1_api::ServerToClient::try_from(notif)
                        else {
                            panic!("Failed to parse mining.notify");
                        };
                        prevhash_before_chain_tip_update = Some(notify.prev_hash);
                    }
                    _ => panic!("Expected Notification for mining.notify"),
                },
            )
            .await;
        prevhash_before_chain_tip_update
            .expect("Failed to capture prevhash before chain tip update")
    };

    // Drop the mining.notify messages captured above. The assertion below matches the most recent
    // mining.notify, and the SV1 translation of the new prevhash reaches each miner asynchronously
    // after the SV2 SetNewPrevHash — so without clearing, the stale pre-update notify is what gets
    // matched and the prevhash appears unchanged.
    for sv1_sniffer in sv1_sniffers.iter() {
        sv1_sniffer
            .clean_queue(MessageDirection::ToDownstream)
            .await;
    }

    // now let's force a chain tip update, so we trigger a NewExtendedMiningJob + SetNewPrevHash
    // message pair
    tp.generate_blocks(1);

    let new_extended_mining_job = loop {
        sniffer
            .wait_for_message_type(
                MessageDirection::ToDownstream,
                MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB,
            )
            .await;
        match sniffer.next_message_from_upstream() {
            Some((
                _,
                AnyMessageOwned::Mining(parsers_sv2::MiningOwned::NewExtendedMiningJob(msg)),
            )) => {
                break msg;
            }
            // Every vardiff UpdateChannel is answered with SetTarget on this queue.
            Some((_, AnyMessageOwned::Mining(parsers_sv2::MiningOwned::SetTarget(_)))) => continue,
            msg => panic!("Expected NewExtendedMiningJob message, found: {:?}", msg),
        }
    };
    assert_eq!(
        new_extended_mining_job.channel_id,
        EXPECTED_GROUP_CHANNEL_ID
    );

    let set_new_prev_hash = loop {
        sniffer
            .wait_for_message_type(
                MessageDirection::ToDownstream,
                MESSAGE_TYPE_MINING_SET_NEW_PREV_HASH,
            )
            .await;
        match sniffer.next_message_from_upstream() {
            Some((_, AnyMessageOwned::Mining(parsers_sv2::MiningOwned::SetNewPrevHash(msg)))) => {
                break msg;
            }
            // A chain-tip update may enqueue multiple group-channel jobs before SetNewPrevHash.
            Some((
                _,
                AnyMessageOwned::Mining(parsers_sv2::MiningOwned::NewExtendedMiningJob(msg)),
            )) => {
                assert_eq!(msg.channel_id, EXPECTED_GROUP_CHANNEL_ID);
            }
            // Every vardiff UpdateChannel is answered with SetTarget on this queue.
            Some((_, AnyMessageOwned::Mining(parsers_sv2::MiningOwned::SetTarget(_)))) => continue,
            msg => panic!("Expected SetNewPrevHash message, found: {:?}", msg),
        }
    };
    assert_eq!(set_new_prev_hash.channel_id, EXPECTED_GROUP_CHANNEL_ID);

    // capture prevhash from SV1 mining.notify after chain tip update and assert it changed
    // check ALL miners to ensure they all received the updated prevhash
    for (i, sv1_sniffer) in sv1_sniffers.iter().enumerate() {
        sv1_sniffer
            .wait_and_assert(
                SV1MessageFilter::WithMessageName("mining.notify"),
                MessageDirection::ToDownstream,
                |msg| match msg {
                    sv1_api::Message::Request(notif) => {
                        let Ok(sv1_api::ServerToClient::Notify(notify)) =
                            sv1_api::ServerToClient::try_from(notif)
                        else {
                            panic!("Failed to parse mining.notify");
                        };
                        let prevhash_after_chain_tip_update = notify.prev_hash;

                        // assert that the prevhash changed after the chain tip update
                        assert_ne!(
                            prevhash_before_chain_tip_update, prevhash_after_chain_tip_update,
                            "Miner {} mining.notify prevhash should change after chain tip update. Before: {}, After: {}",
                            i, prevhash_before_chain_tip_update, prevhash_after_chain_tip_update
                        );

                        println!("Miner {} mining.notify prevhash changed after chain tip update. Before: {}, After: {}", i, prevhash_before_chain_tip_update, prevhash_after_chain_tip_update);
                    }
                    _ => panic!("Expected Notification for mining.notify"),
                },
            )
            .await;
    }

    // all channels must submit at least one share with job_id = 3
    let mut channel_submitted_to: HashSet<u32> = channel_ids.clone().into_iter().collect();
    loop {
        sniffer
            .wait_for_message_type(
                MessageDirection::ToUpstream,
                MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED,
            )
            .await;
        let submit_shares_extended = match sniffer.next_message_from_downstream() {
            Some((
                _,
                AnyMessageOwned::Mining(parsers_sv2::MiningOwned::SubmitSharesExtended(msg)),
            )) => msg,
            // Vardiff may enqueue an UpdateChannel before the share on loaded CI runners.
            Some((_, AnyMessageOwned::Mining(parsers_sv2::MiningOwned::UpdateChannel(_)))) => {
                continue;
            }
            msg => panic!("Expected SubmitSharesExtended message, found: {:?}", msg),
        };

        if submit_shares_extended.job_id != 3 {
            continue;
        }

        assert_ne!(submit_shares_extended.channel_id, EXPECTED_GROUP_CHANNEL_ID);

        channel_submitted_to.remove(&submit_shares_extended.channel_id);
        if channel_submitted_to.is_empty() {
            break;
        }
    }
    shutdown_all!(translator, pool);
}

/// This test launches a tProxy in non-aggregated mode and leverages a MockServer to test the
/// correct behavior of handling SetGroupChannel messages.
///
/// We first send a SetGroupChannel message to set a group channel ID A and B, and then we send a
/// NewExtendedMiningJob + SetNewPrevHash message pair to group channel ID A.
///
/// We then assert that all channels in group channel ID A must submit at least one share with
/// job_id = 2, and channels in group channel ID B must NOT submit any shares with job_id = 2.
#[tokio::test]
async fn non_aggregated_translator_handles_set_group_channel_message() {
    start_tracing();

    let mock_upstream_addr = get_available_address();
    let mock_upstream = MockServer::new(mock_upstream_addr, None).await;

    let (translator, tproxy_addr, _) =
        start_sv2_translator(&[mock_upstream_addr], false, vec![], vec![], None, false).await;

    mock_upstream
        .wait_for_message_type_and_clean_queue(0, MESSAGE_TYPE_SETUP_CONNECTION)
        .await;

    let setup_connection_success = AnyMessageOwned::Common(
        CommonMessagesOwned::SetupConnectionSuccess(SetupConnectionSuccessOwned {
            used_version: 2,
            flags: 0,
        }),
    );
    mock_upstream.send(0, setup_connection_success).await;
    answer_own_channel_request(&mock_upstream).await;

    const N_EXTENDED_CHANNELS: u32 = 6;
    const GROUP_CHANNEL_ID_A: u32 = 100;
    const GROUP_CHANNEL_ID_B: u32 = 200;

    // we need to keep references to each minerd
    // otherwise they would be dropped
    let mut minerd_vec = Vec::new();

    // spawn minerd processes to force opening N_EXTENDED_CHANNELS extended channels
    for i in 0..N_EXTENDED_CHANNELS {
        let (minerd_process, _minerd_addr) = start_minerd(tproxy_addr, None, None, false).await;
        minerd_vec.push(minerd_process);

        mock_upstream
            .wait_for_message_type(0, MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL)
            .await;
        let open_extended_mining_channel: OpenExtendedMiningChannelOwned = loop {
            match mock_upstream.next_message(0) {
                Some((
                    _,
                    AnyMessageOwned::Mining(parsers_sv2::MiningOwned::OpenExtendedMiningChannel(
                        msg,
                    )),
                )) => {
                    break msg;
                }
                _ => continue,
            };
        };

        let open_extended_mining_channel_success =
            AnyMessageOwned::Mining(parsers_sv2::MiningOwned::OpenExtendedMiningChannelSuccess(
                OpenExtendedMiningChannelSuccessOwned {
                    request_id: open_extended_mining_channel.request_id,
                    channel_id: i,
                    // A compliant upstream never assigns a target easier than the requested one.
                    target: open_extended_mining_channel.max_target.clone(),
                    // full extranonce has a total of 8 bytes
                    extranonce_size: 4,
                    extranonce_prefix: vec![0x00, 0x01, 0x00, i as u8].try_into().unwrap(),
                    group_channel_id: GROUP_CHANNEL_ID_A,
                },
            ));
        mock_upstream
            .send(0, open_extended_mining_channel_success)
            .await;

        let new_extended_mining_job = AnyMessageOwned::Mining(parsers_sv2::MiningOwned::NewExtendedMiningJob(NewExtendedMiningJobOwned {
            channel_id: i,
            job_id: 1,
            ntime_start: Sv2OptionOwned::new(None),
            version: 0x20000000,
            version_rolling_allowed: true,
            merkle_path: Seq0255Owned::new(vec![]).unwrap(),
            // scriptSig for a total of 8 bytes of extranonce
            coinbase_tx_prefix: hex::decode("02000000010000000000000000000000000000000000000000000000000000000000000000ffffffff225200162f5374726174756d2056322053524920506f6f6c2f2f08").unwrap().try_into().unwrap(),
            coinbase_tx_suffix: hex::decode("feffffff0200f2052a01000000160014ebe1b7dcc293ccaa0ee743a86f89df8258c208fc0000000000000000266a24aa21a9ede2f61c3f71d1defd3fa999dfa36953755c690689799962b48bebd836974e8cf901000000").unwrap().try_into().unwrap(),
        }));

        mock_upstream.send(0, new_extended_mining_job).await;
        let set_new_prev_hash = AnyMessageOwned::Mining(parsers_sv2::MiningOwned::SetNewPrevHash(
            SetNewPrevHashOwned {
                channel_id: i,
                job_id: 1,
                prev_hash: hex::decode(
                    "3ab7089cd2cd30f133552cfde82c4cb239cd3c2310306f9d825e088a1772cc39",
                )
                .unwrap()
                .try_into()
                .unwrap(),
                ntime_start: 1766782170,
                nbits: 0x207fffff,
            },
        ));

        mock_upstream.send(0, set_new_prev_hash).await;
    }

    // half of the channels belong to GROUP_CHANNEL_ID_A
    let group_channel_a_ids = (0..N_EXTENDED_CHANNELS)
        .filter(|i| i % 2 != 0)
        .collect::<Vec<_>>();

    // half of the channels belong to GROUP_CHANNEL_ID_B
    let group_channel_b_ids = (0..N_EXTENDED_CHANNELS)
        .filter(|i| i % 2 == 0)
        .collect::<Vec<_>>();

    // send a SetGroupChannel message to set GROUP_CHANNEL_ID_B
    let set_group_channel = AnyMessageOwned::Mining(parsers_sv2::MiningOwned::SetGroupChannel(
        SetGroupChannelOwned {
            channel_ids: group_channel_b_ids.clone().try_into().unwrap(),
            group_channel_id: GROUP_CHANNEL_ID_B,
        },
    ));
    mock_upstream.send(0, set_group_channel).await;

    // send a NewExtendedMiningJob + SetNewPrevHash message pair ONLY to GROUP_CHANNEL_ID_B
    let new_extended_mining_job = AnyMessageOwned::Mining(parsers_sv2::MiningOwned::NewExtendedMiningJob(NewExtendedMiningJobOwned {
        channel_id: GROUP_CHANNEL_ID_B,
        job_id: 2,
        ntime_start: Sv2OptionOwned::new(None),
        version: 0x20000000,
        version_rolling_allowed: true,
        merkle_path: Seq0255Owned::new(vec![]).unwrap(),
        // scriptSig for a total of 8 bytes of extranonce
        coinbase_tx_prefix: hex::decode("02000000010000000000000000000000000000000000000000000000000000000000000000ffffffff225300162f5374726174756d2056322053524920506f6f6c2f2f08").unwrap().try_into().unwrap(),
        coinbase_tx_suffix: hex::decode("feffffff0200f2052a01000000160014ebe1b7dcc293ccaa0ee743a86f89df8258c208fc0000000000000000266a24aa21a9ede2f61c3f71d1defd3fa999dfa36953755c690689799962b48bebd836974e8cf901000000").unwrap().try_into().unwrap(),
    }));

    mock_upstream.send(0, new_extended_mining_job).await;
    let set_new_prev_hash = AnyMessageOwned::Mining(parsers_sv2::MiningOwned::SetNewPrevHash(
        SetNewPrevHashOwned {
            channel_id: GROUP_CHANNEL_ID_B,
            job_id: 2,
            prev_hash: hex::decode(
                "2089973501ad229333ae0e9c52fa160f95616890db364a71ccfb77773a8b54cb",
            )
            .unwrap()
            .try_into()
            .unwrap(),
            ntime_start: 1766782171,
            nbits: 0x207fffff,
        },
    ));
    mock_upstream.send(0, set_new_prev_hash).await;
    // all channels in GROUP_CHANNEL_ID_B must submit at least one share with job_id = 2
    // channels in GROUP_CHANNEL_ID_A must NOT submit any shares with job_id = 2
    let mut channels_submitted_to: HashSet<u32> = group_channel_b_ids.clone().into_iter().collect();
    loop {
        mock_upstream
            .wait_for_message_type(0, MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED)
            .await;
        let submit_shares_extended = match mock_upstream.next_message(0) {
            Some((
                _,
                AnyMessageOwned::Mining(parsers_sv2::MiningOwned::SubmitSharesExtended(msg)),
            )) => msg,
            msg => panic!("Expected SubmitSharesExtended message, found: {:?}", msg),
        };

        if submit_shares_extended.job_id != 2 {
            continue;
        }

        if group_channel_a_ids.contains(&submit_shares_extended.channel_id) {
            panic!(
                "Channel {} should not have submitted a share with job_id = 2",
                submit_shares_extended.channel_id
            );
        }

        channels_submitted_to.remove(&submit_shares_extended.channel_id);
        if channels_submitted_to.is_empty() {
            break;
        }
    }
    translator.shutdown().await;
}

/// This test launches a tProxy in non-aggregated mode and leverages a MockServer to test the
/// correct behavior of handling CloseChannel messages.
///
/// First we close a single channel, and assert that no shares are submitted from it.
/// Then we close the group channel, and assert that no shares are submitted from any channel.
#[tokio::test]
async fn non_aggregated_translator_correctly_deals_with_close_channel_message() {
    start_tracing();

    let mock_upstream_addr = get_available_address();
    let mock_upstream = MockServer::new(mock_upstream_addr, None).await;

    let (translator, tproxy_addr, _) =
        start_sv2_translator(&[mock_upstream_addr], false, vec![], vec![], None, false).await;

    mock_upstream
        .wait_for_message_type_and_clean_queue(0, MESSAGE_TYPE_SETUP_CONNECTION)
        .await;

    let setup_connection_success = AnyMessageOwned::Common(
        CommonMessagesOwned::SetupConnectionSuccess(SetupConnectionSuccessOwned {
            used_version: 2,
            flags: 0,
        }),
    );
    mock_upstream.send(0, setup_connection_success).await;
    answer_own_channel_request(&mock_upstream).await;

    const N_EXTENDED_CHANNELS: u32 = 3;
    const GROUP_CHANNEL_ID: u32 = 100;

    // we need to keep references to each minerd
    // otherwise they would be dropped
    let mut minerd_vec = Vec::new();

    // spawn minerd processes to force opening N_EXTENDED_CHANNELS extended channels
    for i in 0..N_EXTENDED_CHANNELS {
        let (minerd_process, _minerd_addr) = start_minerd(tproxy_addr, None, None, false).await;
        minerd_vec.push(minerd_process);

        mock_upstream
            .wait_for_message_type(0, MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL)
            .await;
        let open_extended_mining_channel: OpenExtendedMiningChannelOwned = loop {
            match mock_upstream.next_message(0) {
                Some((
                    _,
                    AnyMessageOwned::Mining(parsers_sv2::MiningOwned::OpenExtendedMiningChannel(
                        msg,
                    )),
                )) => {
                    break msg;
                }
                _ => continue,
            };
        };

        let open_extended_mining_channel_success =
            AnyMessageOwned::Mining(parsers_sv2::MiningOwned::OpenExtendedMiningChannelSuccess(
                OpenExtendedMiningChannelSuccessOwned {
                    request_id: open_extended_mining_channel.request_id,
                    channel_id: i,
                    // A compliant upstream never assigns a target easier than the requested one.
                    target: open_extended_mining_channel.max_target.clone(),
                    // full extranonce has a total of 8 bytes
                    extranonce_size: open_extended_mining_channel.min_extranonce_size,
                    extranonce_prefix: vec![0x00, 0x01, 0x00, i as u8].try_into().unwrap(),
                    group_channel_id: GROUP_CHANNEL_ID,
                },
            ));
        mock_upstream
            .send(0, open_extended_mining_channel_success)
            .await;

        let new_extended_mining_job = AnyMessageOwned::Mining(parsers_sv2::MiningOwned::NewExtendedMiningJob(NewExtendedMiningJobOwned {
            channel_id: i,
            job_id: 1,
            ntime_start: Sv2OptionOwned::new(None),
            version: 0x20000000,
            version_rolling_allowed: true,
            merkle_path: Seq0255Owned::new(vec![]).unwrap(),
            // scriptSig for a total of 8 bytes of extranonce
            coinbase_tx_prefix: hex::decode("02000000010000000000000000000000000000000000000000000000000000000000000000ffffffff225200162f5374726174756d2056322053524920506f6f6c2f2f08").unwrap().try_into().unwrap(),
            coinbase_tx_suffix: hex::decode("feffffff0200f2052a01000000160014ebe1b7dcc293ccaa0ee743a86f89df8258c208fc0000000000000000266a24aa21a9ede2f61c3f71d1defd3fa999dfa36953755c690689799962b48bebd836974e8cf901000000").unwrap().try_into().unwrap(),
        }));

        mock_upstream.send(0, new_extended_mining_job).await;
        let set_new_prev_hash = AnyMessageOwned::Mining(parsers_sv2::MiningOwned::SetNewPrevHash(
            SetNewPrevHashOwned {
                channel_id: i,
                job_id: 1,
                prev_hash: hex::decode(
                    "3ab7089cd2cd30f133552cfde82c4cb239cd3c2310306f9d825e088a1772cc39",
                )
                .unwrap()
                .try_into()
                .unwrap(),
                ntime_start: 1766782170,
                nbits: 0x207fffff,
            },
        ));

        mock_upstream.send(0, set_new_prev_hash).await;
    }

    // let's wait until all channels send at least one share
    let mut channels_submitted_to: HashSet<u32> = (0..N_EXTENDED_CHANNELS).collect();
    loop {
        mock_upstream
            .wait_for_message_type(0, MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED)
            .await;
        let submit_shares_extended = match mock_upstream.next_message(0) {
            Some((
                _,
                AnyMessageOwned::Mining(parsers_sv2::MiningOwned::SubmitSharesExtended(msg)),
            )) => msg,
            msg => panic!("Expected SubmitSharesExtended message, found: {:?}", msg),
        };

        channels_submitted_to.remove(&submit_shares_extended.channel_id);
        if channels_submitted_to.is_empty() {
            break;
        }
    }

    // let's close one of the channels
    const CLOSED_CHANNEL_ID: u32 = 0;
    let close_channel =
        AnyMessageOwned::Mining(parsers_sv2::MiningOwned::CloseChannel(CloseChannelOwned {
            channel_id: CLOSED_CHANNEL_ID,
            reason_code: "".try_into().unwrap(),
        }));
    mock_upstream.send(0, close_channel).await;

    // Small delay to let the translator close the channel and any in-flight messages arrive
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    // Drain all pending messages from the mock's queue
    while mock_upstream.next_message(0).is_some() {
        // Keep draining until queue is empty
    }

    // let's wait until all open channels send at least 5 shares
    // if the closed channel sends a share, the test fails
    let mut share_submission_count = HashMap::new();
    loop {
        mock_upstream
            .wait_for_message_type(0, MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED)
            .await;
        let submit_shares_extended = match mock_upstream.next_message(0) {
            Some((
                _,
                AnyMessageOwned::Mining(parsers_sv2::MiningOwned::SubmitSharesExtended(msg)),
            )) => msg,
            msg => panic!("Expected SubmitSharesExtended message, found: {:?}", msg),
        };

        if submit_shares_extended.channel_id == CLOSED_CHANNEL_ID {
            panic!("Closed channel should not have submitted a share");
        }

        // update the share submission count for the channel
        if let Some(count) = share_submission_count.get_mut(&submit_shares_extended.channel_id) {
            *count += 1;
        } else {
            share_submission_count.insert(submit_shares_extended.channel_id, 1);
        }

        // have all open channels submitted shares?
        if share_submission_count.len() == (N_EXTENDED_CHANNELS - 1) as usize {
            // check if all open channels submitted at least 5 shares
            let all_open_channels_have_enough_shares =
                share_submission_count.values().all(|count| *count >= 5);

            if all_open_channels_have_enough_shares {
                // all open channels submitted at least 5 shares
                break;
            }
        }
    }

    // now let's send a CloseChannel for the group channel
    let close_channel =
        AnyMessageOwned::Mining(parsers_sv2::MiningOwned::CloseChannel(CloseChannelOwned {
            channel_id: GROUP_CHANNEL_ID,
            reason_code: "".try_into().unwrap(),
        }));
    mock_upstream.send(0, close_channel).await;
    // wait enough time for any channels to submit some share (which they shouldn't)
    tokio::time::sleep(std::time::Duration::from_secs(5)).await;

    // no shares should arrive after the group channel is closed
    mock_upstream
        .assert_message_not_present(
            0,
            MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED,
            std::time::Duration::from_secs(1),
        )
        .await;
    translator.shutdown().await;
}

/// This test launches a tProxy in aggregated mode and leverages two MockServers to test the
/// correct behavior of handling CloseChannel messages.
///
/// We first send a CloseChannel message to a single channel, and assert that no shares are
/// submitted from it. Then we send a CloseChannel message to the group channel, and assert that no
/// shares are submitted from any channel.
#[tokio::test]
async fn aggregated_translator_triggers_fallback_on_close_channel_message() {
    start_tracing();

    // first upstream server mock
    let mock_upstream_addr_a = get_available_address();
    let mock_upstream_a = MockServer::new(mock_upstream_addr_a, None).await;

    // fallback upstream server mock
    let mock_upstream_addr_b = get_available_address();
    let mock_upstream_b = MockServer::new(
        mock_upstream_addr_b,
        Some(ServerSetupConnection::new([(Protocol::MiningProtocol, 0)])),
    )
    .await;

    let (translator, tproxy_addr, _) = start_sv2_translator(
        &[mock_upstream_addr_a, mock_upstream_addr_b],
        true,
        vec![],
        vec![],
        None,
        false,
    )
    .await;

    mock_upstream_a
        .wait_for_message_type_and_clean_queue(0, MESSAGE_TYPE_SETUP_CONNECTION)
        .await;

    let setup_connection_success = AnyMessageOwned::Common(
        CommonMessagesOwned::SetupConnectionSuccess(SetupConnectionSuccessOwned {
            used_version: 2,
            flags: 0,
        }),
    );
    mock_upstream_a.send(0, setup_connection_success).await;

    // we need to keep references to each minerd
    // otherwise they would be dropped
    let mut minerd_vec = Vec::new();

    let (minerd_process, _minerd_addr) = start_minerd(tproxy_addr, None, None, false).await;
    minerd_vec.push(minerd_process);

    mock_upstream_a
        .wait_for_message_type(0, MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL)
        .await;
    let open_extended_mining_channel: OpenExtendedMiningChannelOwned = loop {
        match mock_upstream_a.next_message(0) {
            Some((
                _,
                AnyMessageOwned::Mining(parsers_sv2::MiningOwned::OpenExtendedMiningChannel(msg)),
            )) => {
                break msg;
            }
            _ => continue,
        };
    };

    let open_extended_mining_channel_success =
        AnyMessageOwned::Mining(parsers_sv2::MiningOwned::OpenExtendedMiningChannelSuccess(
            OpenExtendedMiningChannelSuccessOwned {
                request_id: open_extended_mining_channel.request_id,
                channel_id: 0,
                // A compliant upstream never assigns a target easier than the requested one.
                target: open_extended_mining_channel.max_target.clone(),
                // full extranonce has a total of 12 bytes
                extranonce_size: 8,
                extranonce_prefix: vec![0x00, 0x01, 0x00, 0x00].try_into().unwrap(),
                group_channel_id: 100,
            },
        ));
    mock_upstream_a
        .send(0, open_extended_mining_channel_success)
        .await;

    let new_extended_mining_job = AnyMessageOwned::Mining(parsers_sv2::MiningOwned::NewExtendedMiningJob(NewExtendedMiningJobOwned {
            channel_id: 0,
            job_id: 1,
            ntime_start: Sv2OptionOwned::new(None),
            version: 0x20000000,
            version_rolling_allowed: true,
            merkle_path: Seq0255Owned::new(vec![]).unwrap(),
            // scriptSig for a total of 8 bytes of extranonce
            coinbase_tx_prefix: hex::decode("02000000010000000000000000000000000000000000000000000000000000000000000000ffffffff265200162f5374726174756d2056322053524920506f6f6c2f2f08").unwrap().try_into().unwrap(),
            coinbase_tx_suffix: hex::decode("feffffff0200f2052a01000000160014ebe1b7dcc293ccaa0ee743a86f89df8258c208fc0000000000000000266a24aa21a9ede2f61c3f71d1defd3fa999dfa36953755c690689799962b48bebd836974e8cf901000000").unwrap().try_into().unwrap(),
        }));

    mock_upstream_a.send(0, new_extended_mining_job).await;
    let set_new_prev_hash = AnyMessageOwned::Mining(parsers_sv2::MiningOwned::SetNewPrevHash(
        SetNewPrevHashOwned {
            channel_id: 0,
            job_id: 1,
            prev_hash: hex::decode(
                "3ab7089cd2cd30f133552cfde82c4cb239cd3c2310306f9d825e088a1772cc39",
            )
            .unwrap()
            .try_into()
            .unwrap(),
            ntime_start: 1766782170,
            nbits: 0x207fffff,
        },
    ));

    mock_upstream_a.send(0, set_new_prev_hash).await;
    // up until now, we have done the usual channel initialization process
    // now, lets send a CloseChannel message for the channel
    let close_channel =
        AnyMessageOwned::Mining(parsers_sv2::MiningOwned::CloseChannel(CloseChannelOwned {
            channel_id: 0,
            reason_code: "".try_into().unwrap(),
        }));
    mock_upstream_a.send(0, close_channel).await;

    // this should trigger fallback
    mock_upstream_b
        .wait_for_message_type(0, MESSAGE_TYPE_SETUP_CONNECTION)
        .await;
    translator.shutdown().await;
}

// Verify's that the non-aggregated mode translator does not shut down if an
// upstream message references a channel ID that is not associated with any
// downstream in the tproxy.
// See: https://github.com/stratum-mining/sv2-apps/issues/216
#[tokio::test]
async fn translator_does_not_shutdown_on_missing_downstream_channel() {
    start_tracing();

    // upstream server mock
    let mock_upstream_addr_a = get_available_address();
    let mock_upstream_a = MockServer::new(mock_upstream_addr_a, None).await;

    let (translator, tproxy_addr, _) =
        start_sv2_translator(&[mock_upstream_addr_a], false, vec![], vec![], None, false).await;

    mock_upstream_a
        .wait_for_message_type_and_clean_queue(0, MESSAGE_TYPE_SETUP_CONNECTION)
        .await;

    let setup_connection_success = AnyMessageOwned::Common(
        CommonMessagesOwned::SetupConnectionSuccess(SetupConnectionSuccessOwned {
            used_version: 2,
            flags: 0,
        }),
    );
    mock_upstream_a.send(0, setup_connection_success).await;

    let (_minerd_process, _minerd_addr) = start_minerd(tproxy_addr, None, None, false).await;

    mock_upstream_a
        .wait_for_message_type(0, MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL)
        .await;
    let open_extended_mining_channel: OpenExtendedMiningChannelOwned = loop {
        match mock_upstream_a.next_message(0) {
            Some((
                _,
                AnyMessageOwned::Mining(parsers_sv2::MiningOwned::OpenExtendedMiningChannel(msg)),
            )) => {
                break msg;
            }
            _ => continue,
        };
    };

    let open_extended_mining_channel_success =
        AnyMessageOwned::Mining(parsers_sv2::MiningOwned::OpenExtendedMiningChannelSuccess(
            OpenExtendedMiningChannelSuccessOwned {
                request_id: open_extended_mining_channel.request_id,
                channel_id: 0,
                // A compliant upstream never assigns a target easier than the requested one.
                target: open_extended_mining_channel.max_target.clone(),
                // full extranonce has a total of 12 bytes
                extranonce_size: 8,
                extranonce_prefix: vec![0x00, 0x01, 0x00, 0x00].try_into().unwrap(),
                group_channel_id: 100,
            },
        ));
    mock_upstream_a
        .send(0, open_extended_mining_channel_success)
        .await;

    let new_extended_mining_job = AnyMessageOwned::Mining(parsers_sv2::MiningOwned::NewExtendedMiningJob(NewExtendedMiningJobOwned {
            channel_id: 0,
            job_id: 1,
            ntime_start: Sv2OptionOwned::new(None),
            version: 0x20000000,
            version_rolling_allowed: true,
            merkle_path: Seq0255Owned::new(vec![]).unwrap(),
            // scriptSig for a total of 8 bytes of extranonce
            coinbase_tx_prefix: hex::decode("02000000010000000000000000000000000000000000000000000000000000000000000000ffffffff265200162f5374726174756d2056322053524920506f6f6c2f2f08").unwrap().try_into().unwrap(),
            coinbase_tx_suffix: hex::decode("feffffff0200f2052a01000000160014ebe1b7dcc293ccaa0ee743a86f89df8258c208fc0000000000000000266a24aa21a9ede2f61c3f71d1defd3fa999dfa36953755c690689799962b48bebd836974e8cf901000000").unwrap().try_into().unwrap(),
        }));

    mock_upstream_a.send(0, new_extended_mining_job).await;
    let set_new_prev_hash = AnyMessageOwned::Mining(parsers_sv2::MiningOwned::SetNewPrevHash(
        SetNewPrevHashOwned {
            channel_id: 0,
            job_id: 1,
            prev_hash: hex::decode(
                "3ab7089cd2cd30f133552cfde82c4cb239cd3c2310306f9d825e088a1772cc39",
            )
            .unwrap()
            .try_into()
            .unwrap(),
            ntime_start: 1766782170,
            nbits: 0x207fffff,
        },
    ));

    mock_upstream_a.send(0, set_new_prev_hash).await;
    // SetTarget message with channel id not present in downstream
    let set_target = AnyMessageOwned::Mining(parsers_sv2::MiningOwned::SetTarget(SetTargetOwned {
        channel_id: 5,
        target: [0; 32].into(),
    }));
    mock_upstream_a.send(0, set_target).await;

    tokio::time::sleep(Duration::from_secs(1)).await;

    assert!(TcpListener::bind(tproxy_addr).await.is_err());
    translator.shutdown().await;
}

/// This test verifies that in aggregated mode, a new downstream connection that arrives
/// between a future NewExtendedMiningJob and its corresponding SetNewPrevHash will correctly
/// receive the future job and be able to submit shares after SetNewPrevHash activates the job.
///
/// This is a regression test for the "Failed to set new prev hash: JobIdNotFound" error
/// that occurred when new downstream channels were created while a future job was pending.
///
/// See: https://github.com/stratum-mining/sv2-apps/issues/223
#[tokio::test]
async fn aggregated_translator_handles_downstream_connecting_during_future_job() {
    start_tracing();

    let mock_upstream_addr = get_available_address();
    let mock_upstream = MockServer::new(mock_upstream_addr, None).await;

    // Start translator in aggregated mode
    let (translator, tproxy_addr, _) =
        start_sv2_translator(&[mock_upstream_addr], true, vec![], vec![], None, false).await;

    mock_upstream
        .wait_for_message_type_and_clean_queue(0, MESSAGE_TYPE_SETUP_CONNECTION)
        .await;

    let setup_connection_success = AnyMessageOwned::Common(
        CommonMessagesOwned::SetupConnectionSuccess(SetupConnectionSuccessOwned {
            used_version: 2,
            flags: 0,
        }),
    );
    mock_upstream.send(0, setup_connection_success).await;

    // Keep references to minerd processes and SV1 sniffers so they don't get dropped
    let mut minerd_vec = Vec::new();

    // Start SV1 sniffer for the first miner
    let (sv1_sniffer_1, sv1_sniffer_addr_1) = start_sv1_sniffer(tproxy_addr);

    // Start the first minerd (through SV1 sniffer) to trigger OpenExtendedMiningChannel
    let (minerd_process_1, _minerd_addr_1) =
        start_minerd(sv1_sniffer_addr_1, None, None, false).await;
    minerd_vec.push(minerd_process_1);

    mock_upstream
        .wait_for_message_type(0, MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL)
        .await;

    let open_extended_mining_channel: OpenExtendedMiningChannelOwned = loop {
        match mock_upstream.next_message(0) {
            Some((
                _,
                AnyMessageOwned::Mining(parsers_sv2::MiningOwned::OpenExtendedMiningChannel(msg)),
            )) => {
                break msg;
            }
            _ => continue,
        };
    };

    // Send OpenExtendedMiningChannelSuccess for the aggregated channel
    let open_extended_mining_channel_success =
        AnyMessageOwned::Mining(parsers_sv2::MiningOwned::OpenExtendedMiningChannelSuccess(
            OpenExtendedMiningChannelSuccessOwned {
                request_id: open_extended_mining_channel.request_id,
                channel_id: 2, // aggregated channel ID
                // A compliant upstream never assigns a target easier than the requested one.
                target: open_extended_mining_channel.max_target.clone(),
                // full extranonce has a total of 12 bytes
                extranonce_size: 8,
                extranonce_prefix: vec![0x00, 0x01, 0x00, 0x00].try_into().unwrap(),
                group_channel_id: 1,
            },
        ));
    mock_upstream
        .send(0, open_extended_mining_channel_success)
        .await;

    // Send a FUTURE job (ntime_start: None) - this job is not active yet!
    let future_job = AnyMessageOwned::Mining(parsers_sv2::MiningOwned::NewExtendedMiningJob(
        NewExtendedMiningJobOwned {
            channel_id: 2,
            job_id: 1,
            ntime_start: Sv2OptionOwned::new(None), // This makes it a future job!
            version: 0x20000000,
            version_rolling_allowed: true,
            merkle_path: Seq0255Owned::new(vec![]).unwrap(),
            coinbase_tx_prefix: hex::decode("02000000010000000000000000000000000000000000000000000000000000000000000000ffffffff265200162f5374726174756d2056322053524920506f6f6c2f2f0c").unwrap().try_into().unwrap(),
            coinbase_tx_suffix: hex::decode("feffffff0200f2052a01000000160014ebe1b7dcc293ccaa0ee743a86f89df8258c208fc0000000000000000266a24aa21a9ede2f61c3f71d1defd3fa999dfa36953755c690689799962b48bebd836974e8cf901000000").unwrap().try_into().unwrap(),
        },
    ));

    mock_upstream.send(0, future_job).await;

    // CRITICAL: Start a SECOND minerd BEFORE sending SetNewPrevHash
    // This is the race condition we're testing - the new downstream connects
    // while a future job is pending but not yet activated

    // Start SV1 sniffer for the second miner
    let (sv1_sniffer_2, sv1_sniffer_addr_2) = start_sv1_sniffer(tproxy_addr);

    let (minerd_process_2, _minerd_addr_2) =
        start_minerd(sv1_sniffer_addr_2, None, None, false).await;
    minerd_vec.push(minerd_process_2);

    // Give time for the second minerd to connect and the channel to be created
    tokio::time::sleep(Duration::from_millis(1000)).await;

    // Now send SetNewPrevHash to activate the future job
    // Without the fix, this would cause "Failed to set new prev hash: JobIdNotFound"
    // because the second downstream's channel wouldn't have the future job
    let set_new_prev_hash = AnyMessageOwned::Mining(parsers_sv2::MiningOwned::SetNewPrevHash(
        SetNewPrevHashOwned {
            channel_id: 2,
            job_id: 1,
            prev_hash: hex::decode(
                "3ab7089cd2cd30f133552cfde82c4cb239cd3c2310306f9d825e088a1772cc39",
            )
            .unwrap()
            .try_into()
            .unwrap(),
            ntime_start: 1766782170,
            nbits: 0x207fffff,
        },
    ));

    mock_upstream.send(0, set_new_prev_hash).await;

    // Verify BOTH miners receive the mining.notify message
    sv1_sniffer_1
        .wait_for_message(&["mining.notify"], MessageDirection::ToDownstream)
        .await;
    sv1_sniffer_2
        .wait_for_message(&["mining.notify"], MessageDirection::ToDownstream)
        .await;

    // Verify BOTH miners submit shares (mining.submit)
    // This proves both miners are working correctly after the future job was activated
    sv1_sniffer_1
        .wait_for_message(&["mining.submit"], MessageDirection::ToUpstream)
        .await;
    sv1_sniffer_2
        .wait_for_message(&["mining.submit"], MessageDirection::ToUpstream)
        .await;
    translator.shutdown().await;
}

// This test verifies that the pool server continues accepting new connection
// requests while performing handshakes with other clients. It also checks the
// scenario where a downstream client connects but never completes the handshake.
//
// The goal is to ensure such incomplete handshakes do not block the server or
// render it unresponsive.
//
// For more context see:
// https://github.com/stratum-mining/sv2-apps/issues/241
#[tokio::test]
async fn pool_does_not_hang_on_no_handshake() {
    start_tracing();
    let (_tp, tp_addr) = start_template_provider(None, DifficultyLevel::Low);
    let (pool, pool_addr, _) = start_pool(sv2_tp_config(tp_addr), vec![], vec![], false, 1).await;
    let ephemeral_stream = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match TcpStream::connect(pool_addr).await {
                Ok(stream) => break stream,
                Err(e) => {
                    if e.kind() != std::io::ErrorKind::ConnectionRefused {
                        panic!("failed to connect to {pool_addr}: {e}");
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        }
    })
    .await
    .expect("pool downstream listener did not start");
    tokio::time::sleep(Duration::from_secs(1)).await;

    let (pool_translator_sniffer, pool_translator_sniffer_addr) =
        start_sniffer("0", pool_addr, false, vec![], None);
    let (translator, _, _) = start_sv2_translator(
        &[pool_translator_sniffer_addr],
        false,
        vec![],
        vec![],
        None,
        false,
    )
    .await;

    pool_translator_sniffer
        .wait_for_message_type(MessageDirection::ToUpstream, MESSAGE_TYPE_SETUP_CONNECTION)
        .await;
    pool_translator_sniffer
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
        )
        .await;
    // Sleep for time just more than `NOISE_HANDSHAKE_TIMEOUT`
    tokio::time::sleep(Duration::from_secs(10)).await;
    let buf = vec![1];

    // the OS may not immediately detect that the connection was closed after the handshake
    // timeout. On some systems (macOS triggered this), try_write can still succeed for a short time
    // after the remote end has closed the socket. We retry until the write fails or we hit
    // the max retries to avoid flaky test failures.
    let mut retries = 0;
    let mut value;
    loop {
        value = ephemeral_stream.try_write(&buf);
        if value.is_err() || retries >= 100 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        retries += 1;
    }
    assert!(value.is_err());
    shutdown_all!(translator, pool);
}

// This test verifies that when multiple downstream miners connect very quickly
// to the tproxy (in aggregated mode), it does NOT forward multiple
// `OpenExtendedMiningChannel` messages upstream.
//
// In aggregated mode, all downstream miners should share a single upstream
// extended channel. Therefore, even under rapid concurrent connections,
// only one `OpenExtendedMiningChannel` must be sent upstream.
//
// More info can be found here: https://github.com/stratum-mining/sv2-apps/issues/157
#[tokio::test]
async fn tproxy_sends_single_open_extended_mining_channel_in_aggregated_mode() {
    start_tracing();
    let (_tp, tp_addr) = start_template_provider(None, DifficultyLevel::High);
    let (pool, pool_addr, _) = start_pool(sv2_tp_config(tp_addr), vec![], vec![], false, 1).await;

    let (pool_translator_sniffer, pool_translator_sniffer_addr) =
        start_sniffer("0", pool_addr, false, vec![], None);
    let (tproxy, tproxy_addr, _) = start_sv2_translator(
        &[pool_translator_sniffer_addr],
        true,
        vec![],
        vec![],
        None,
        false,
    )
    .await;

    pool_translator_sniffer
        .wait_for_message_type(MessageDirection::ToUpstream, MESSAGE_TYPE_SETUP_CONNECTION)
        .await;
    pool_translator_sniffer
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
        )
        .await;

    let mut minerd_vec = Vec::new();
    // connect several Sv1 miners to tProxy
    const N_MINERDS: u32 = 10;
    for _i in 0..N_MINERDS {
        let (minerd_process, _minerd_addr) = start_minerd(tproxy_addr, None, None, false).await;
        minerd_vec.push(minerd_process);
    }

    pool_translator_sniffer
        .wait_for_message_type_and_clean_queue(
            MessageDirection::ToUpstream,
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
        )
        .await;

    assert!(
        pool_translator_sniffer
            .assert_message_not_present(
                MessageDirection::ToUpstream,
                MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
                Duration::from_secs(10)
            )
            .await
    );

    shutdown_all!(pool, tproxy);
}

// In aggregated mode tProxy opens the shared upstream channel right after `SetupConnection`, as
// the Mining Protocol expects of a client, before any SV1 miner connects. A miner that connects
// later mines on that channel without another one being opened.
#[tokio::test]
async fn aggregated_translator_opens_channel_before_any_miner_connects() {
    start_tracing();
    let (_tp, tp_addr) = start_template_provider(None, DifficultyLevel::Low);
    let (pool, pool_addr, _) = start_pool(sv2_tp_config(tp_addr), vec![], vec![], false, 1).await;
    let (pool_translator_sniffer, pool_translator_sniffer_addr) =
        start_sniffer("0", pool_addr, false, vec![], None);
    let (tproxy, tproxy_addr, _) = start_sv2_translator(
        &[pool_translator_sniffer_addr],
        true,
        vec![],
        vec![],
        None,
        false,
    )
    .await;

    pool_translator_sniffer
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
        )
        .await;
    pool_translator_sniffer
        .wait_for_message_type(
            MessageDirection::ToUpstream,
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
        )
        .await;
    let open = loop {
        match pool_translator_sniffer.next_message_from_downstream() {
            Some((
                _,
                AnyMessageOwned::Mining(parsers_sv2::MiningOwned::OpenExtendedMiningChannel(msg)),
            )) => break msg,
            Some(_) => continue,
            None => panic!("Expected OpenExtendedMiningChannel message"),
        }
    };
    // No miner is connected yet, so the shared channel declares no hashrate.
    assert_eq!(open.nominal_hash_rate, 0.0);

    pool_translator_sniffer
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS,
        )
        .await;
    let success = loop {
        match pool_translator_sniffer.next_message_from_upstream() {
            Some((
                _,
                AnyMessageOwned::Mining(
                    parsers_sv2::MiningOwned::OpenExtendedMiningChannelSuccess(msg),
                ),
            )) => break msg,
            Some(_) => continue,
            None => panic!("Expected OpenExtendedMiningChannelSuccess message"),
        }
    };
    // here we're actually asserting pool behavior, not tProxy: with no hashrate declared, the
    // channel starts at the `max_target` tProxy asked for
    assert_eq!(success.target, open.max_target);

    let (_minerd_process, _minerd_addr) = start_minerd(tproxy_addr, None, None, false).await;
    pool_translator_sniffer
        .wait_for_message_type(
            MessageDirection::ToUpstream,
            MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED,
        )
        .await;
    assert!(
        pool_translator_sniffer
            .assert_message_not_present(
                MessageDirection::ToUpstream,
                MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
                Duration::from_secs(1)
            )
            .await
    );

    shutdown_all!(pool, tproxy);
}

// This test verifies whether we can spawn multiple tproxy in the
// same process.
//
// More info here: https://github.com/stratum-mining/sv2-apps/issues/430
#[tokio::test]
async fn multiple_tproxy_sessions() {
    start_tracing();
    let (_tp, tp_addr) = start_template_provider(None, DifficultyLevel::High);
    let (pool, pool_addr, _) = start_pool(sv2_tp_config(tp_addr), vec![], vec![], false, 1).await;

    let (pool_translator_sniffer_1, pool_translator_sniffer_addr_1) =
        start_sniffer("0", pool_addr, false, vec![], None);
    let (tproxy_1, _, _) = start_sv2_translator(
        &[pool_translator_sniffer_addr_1],
        true,
        vec![],
        vec![],
        None,
        false,
    )
    .await;

    let (pool_translator_sniffer_2, pool_translator_sniffer_addr_2) =
        start_sniffer("0", pool_addr, false, vec![], None);
    let (tproxy_2, _, _) = start_sv2_translator(
        &[pool_translator_sniffer_addr_2],
        true,
        vec![],
        vec![],
        None,
        false,
    )
    .await;

    pool_translator_sniffer_1
        .wait_for_message_type(MessageDirection::ToUpstream, MESSAGE_TYPE_SETUP_CONNECTION)
        .await;
    pool_translator_sniffer_1
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
        )
        .await;

    pool_translator_sniffer_2
        .wait_for_message_type(MessageDirection::ToUpstream, MESSAGE_TYPE_SETUP_CONNECTION)
        .await;
    pool_translator_sniffer_2
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
        )
        .await;

    shutdown_all!(pool, tproxy_1, tproxy_2);
}

// Demonstrates the scenario where the primary upstream abruptly disconnects.
#[tokio::test]
async fn test_translator_fallback_during_abrupt_disconnection() {
    start_tracing();
    let primary_addr = get_available_address();
    let primary_upstream = MockServer::new(
        primary_addr,
        Some(ServerSetupConnection::new([(Protocol::MiningProtocol, 0)])),
    )
    .await;

    let (_tp, tp_addr) = start_template_provider(None, DifficultyLevel::Low);
    let (pool_2, pool_addr_2, _) =
        start_pool(sv2_tp_config(tp_addr), vec![], vec![], false, 1).await;

    let (pool_translator_sniffer_2, pool_translator_sniffer_addr_2) =
        start_sniffer("B", pool_addr_2, false, vec![], None);

    let (translator, tproxy_addr, _) = start_sv2_translator(
        &[primary_addr, pool_translator_sniffer_addr_2],
        false,
        vec![],
        vec![],
        None,
        false,
    )
    .await;

    // The primary upstream disconnects abruptly, a second after it set the connection up.
    primary_upstream
        .wait_for_message_type(0, MESSAGE_TYPE_SETUP_CONNECTION)
        .await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    primary_upstream.close(0).await;

    pool_translator_sniffer_2
        .wait_for_message_type(MessageDirection::ToUpstream, MESSAGE_TYPE_SETUP_CONNECTION)
        .await;

    pool_translator_sniffer_2
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS,
        )
        .await;

    let (_minerd_process, _minerd_addr) = start_minerd(tproxy_addr, None, None, false).await;

    pool_translator_sniffer_2
        .wait_for_message_type(
            MessageDirection::ToUpstream,
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
        )
        .await;

    pool_translator_sniffer_2
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS,
        )
        .await;
    shutdown_all!(translator, pool_2);
}

// A Reconnect from the upstream shuts the translator's components down like a fallback, then
// connects to the endpoint the upstream asked for instead of the next configured upstream.
#[tokio::test]
async fn translator_reconnects_to_the_endpoint_requested_by_the_upstream() {
    start_tracing();

    let current_upstream_addr = get_available_address();
    let current_upstream = MockServer::new(
        current_upstream_addr,
        Some(ServerSetupConnection::new([(Protocol::MiningProtocol, 0)])),
    )
    .await;
    let requested_upstream_addr = get_available_address();
    let requested_upstream = MockServer::new(
        requested_upstream_addr,
        Some(ServerSetupConnection::new([(Protocol::MiningProtocol, 0)])),
    )
    .await;

    let (translator, _, _) =
        start_sv2_translator(&[current_upstream_addr], false, vec![], vec![], None, false).await;

    current_upstream
        .send(
            0,
            AnyMessageOwned::Common(CommonMessagesOwned::Reconnect(ReconnectOwned {
                new_host: requested_upstream_addr.ip().to_string().try_into().unwrap(),
                new_port: requested_upstream_addr.port(),
            })),
        )
        .await;

    requested_upstream
        .wait_for_message_type(0, MESSAGE_TYPE_SETUP_CONNECTION)
        .await;
    shutdown_all!(translator);
}

// A ChannelEndpointChanged makes the translator reconnect to the endpoint it is connected to, so
// that SetupConnection and extension negotiation run again.
#[tokio::test]
async fn translator_reconnects_to_the_same_endpoint_on_channel_endpoint_changed() {
    start_tracing();

    let first_upstream_addr = get_available_address();
    let first_upstream = MockServer::new(
        first_upstream_addr,
        Some(ServerSetupConnection::new([(Protocol::MiningProtocol, 0)])),
    )
    .await;

    let (translator, _, _) =
        start_sv2_translator(&[first_upstream_addr], false, vec![], vec![], None, false).await;

    first_upstream
        .send(
            0,
            AnyMessageOwned::Common(CommonMessagesOwned::ChannelEndpointChanged(
                ChannelEndpointChangedOwned { channel_id: 0 },
            )),
        )
        .await;

    // The translator opens a second connection to the same endpoint and sets it up.
    first_upstream
        .wait_for_message_type(1, MESSAGE_TYPE_SETUP_CONNECTION)
        .await;

    shutdown_all!(translator);
}

// A Reconnect arriving less than five minutes after the last one the translator followed is
// ignored: the translator stays on the upstream that is serving it, instead of tearing down and
// moving to the requested endpoint or to the next configured upstream.
#[tokio::test]
async fn translator_ignores_a_reconnect_requested_too_soon_after_the_last_one() {
    start_tracing();

    let current_upstream_addr = get_available_address();
    let current_upstream = MockServer::new(
        current_upstream_addr,
        Some(ServerSetupConnection::new([(Protocol::MiningProtocol, 0)])),
    )
    .await;
    let requested_upstream_addr = get_available_address();
    let requested_upstream = MockServer::new(
        requested_upstream_addr,
        Some(ServerSetupConnection::new([(Protocol::MiningProtocol, 0)])),
    )
    .await;
    let second_requested_upstream_addr = get_available_address();
    let second_requested_upstream = MockServer::new(
        second_requested_upstream_addr,
        Some(ServerSetupConnection::new([(Protocol::MiningProtocol, 0)])),
    )
    .await;
    let fallback_upstream_addr = get_available_address();
    let fallback_upstream = MockServer::new(
        fallback_upstream_addr,
        Some(ServerSetupConnection::new([(Protocol::MiningProtocol, 0)])),
    )
    .await;

    let (translator, _, _) = start_sv2_translator(
        &[current_upstream_addr, fallback_upstream_addr],
        false,
        vec![],
        vec![],
        None,
        false,
    )
    .await;

    current_upstream
        .send(
            0,
            AnyMessageOwned::Common(CommonMessagesOwned::Reconnect(ReconnectOwned {
                new_host: requested_upstream_addr.ip().to_string().try_into().unwrap(),
                new_port: requested_upstream_addr.port(),
            })),
        )
        .await;
    // The translator sets the requested endpoint up, which is the last time it may do so.
    requested_upstream
        .wait_for_message_type_and_clean_queue(0, MESSAGE_TYPE_SETUP_CONNECTION)
        .await;

    requested_upstream
        .send(
            0,
            AnyMessageOwned::Common(CommonMessagesOwned::Reconnect(ReconnectOwned {
                new_host: second_requested_upstream_addr
                    .ip()
                    .to_string()
                    .try_into()
                    .unwrap(),
                new_port: second_requested_upstream_addr.port(),
            })),
        )
        .await;
    // Neither the requested endpoint nor the next configured upstream is contacted, and the
    // current upstream is not set up again, on its connection or on a new one.
    for (upstream, connection) in [
        (&second_requested_upstream, 0),
        (&fallback_upstream, 0),
        (&requested_upstream, 0),
        (&requested_upstream, 1),
    ] {
        assert!(
            upstream
                .assert_message_not_present(
                    connection,
                    MESSAGE_TYPE_SETUP_CONNECTION,
                    Duration::from_secs(3),
                )
                .await
        );
    }

    shutdown_all!(translator);
}

// If the endpoint requested by Reconnect cannot be reached, the translator goes through the
// configured upstreams from the top again. Leaving an upstream to follow its request is not a
// failure of it, so the translator connects to the one that sent the request again, not to the
// one ranked below it.
#[tokio::test]
async fn translator_uses_the_configured_upstreams_when_the_requested_one_fails() {
    start_tracing();

    let current_upstream_addr = get_available_address();
    let current_upstream = MockServer::new(
        current_upstream_addr,
        Some(ServerSetupConnection::new([(Protocol::MiningProtocol, 0)])),
    )
    .await;
    let fallback_upstream_addr = get_available_address();
    let fallback_upstream = MockServer::new(
        fallback_upstream_addr,
        Some(ServerSetupConnection::new([(Protocol::MiningProtocol, 0)])),
    )
    .await;

    let unavailable_upstream_addr = get_available_address();

    let (translator, _, _) = start_sv2_translator(
        &[current_upstream_addr, fallback_upstream_addr],
        false,
        vec![],
        vec![],
        None,
        false,
    )
    .await;

    current_upstream
        .send(
            0,
            AnyMessageOwned::Common(CommonMessagesOwned::Reconnect(ReconnectOwned {
                new_host: unavailable_upstream_addr
                    .ip()
                    .to_string()
                    .try_into()
                    .unwrap(),
                new_port: unavailable_upstream_addr.port(),
            })),
        )
        .await;

    current_upstream
        .wait_for_message_type(1, MESSAGE_TYPE_SETUP_CONNECTION)
        .await;
    assert!(
        fallback_upstream
            .assert_message_not_present(0, MESSAGE_TYPE_SETUP_CONNECTION, Duration::from_secs(3))
            .await,
        "the translator does not connect to the lower-ranked upstream"
    );
    shutdown_all!(translator);
}

#[tokio::test]
async fn tproxy_sends_per_upstream_user_identity() {
    start_tracing();

    let mock_upstream_addr = get_available_address();
    let mock_upstream = MockServer::new(mock_upstream_addr, None).await;

    const PER_UPSTREAM_IDENTITY: &str = "bc1qtest.worker";

    let (translator, tproxy_addr, _) = start_sv2_translator_with_user_identities(
        &[(mock_upstream_addr, PER_UPSTREAM_IDENTITY.to_string())],
        false,
        vec![],
        vec![],
        None,
        false,
        None,
    )
    .await;

    mock_upstream
        .wait_for_message_type_and_clean_queue(0, MESSAGE_TYPE_SETUP_CONNECTION)
        .await;

    mock_upstream
        .send(
            0,
            AnyMessageOwned::Common(CommonMessagesOwned::SetupConnectionSuccess(
                SetupConnectionSuccessOwned {
                    used_version: 2,
                    flags: 0,
                },
            )),
        )
        .await;

    let (_minerd, _) = start_minerd(tproxy_addr, None, None, false).await;

    // tProxy's own channel is named like the shared channel of aggregated mode, after the same
    // per-upstream identity.
    let own_channel_request = answer_own_channel_request(&mock_upstream).await;
    assert_eq!(
        own_channel_request.user_identity.as_str(),
        "bc1qtest.translator-proxy"
    );

    mock_upstream
        .wait_for_message_type(0, MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL)
        .await;

    let oemc = loop {
        match mock_upstream.next_message(0) {
            Some((
                _,
                AnyMessageOwned::Mining(parsers_sv2::MiningOwned::OpenExtendedMiningChannel(msg)),
            )) => break msg,
            _ => continue,
        }
    };

    let identity_str = oemc.user_identity.as_str();
    let expected = format!("{}.miner1", PER_UPSTREAM_IDENTITY);
    assert_eq!(
        identity_str, expected,
        "expected per-upstream identity '{expected}', got '{identity_str}'"
    );

    shutdown_all!(translator);
}

#[tokio::test]
async fn tproxy_per_upstream_user_identity_switches_on_fallback() {
    start_tracing();

    // Both upstreams are mocks: assertions happen on them, no real pool needed.
    let mock_primary_addr = get_available_address();
    let mock_primary = MockServer::new(mock_primary_addr, None).await;
    let mock_fallback_addr = get_available_address();
    let mock_fallback = MockServer::new(
        mock_fallback_addr,
        Some(ServerSetupConnection::new([(Protocol::MiningProtocol, 0)])),
    )
    .await;

    const PRIMARY_IDENTITY: &str = "bc1qprimary.worker";
    const FALLBACK_IDENTITY: &str = "bc1qfallback.worker";

    let (translator, tproxy_addr, _) = start_sv2_translator_with_user_identities(
        &[
            (mock_primary_addr, PRIMARY_IDENTITY.to_string()),
            (mock_fallback_addr, FALLBACK_IDENTITY.to_string()),
        ],
        false,
        vec![],
        vec![],
        None,
        false,
        None,
    )
    .await;

    let (_minerd, _) = start_minerd(tproxy_addr, None, None, false).await;

    // The primary mock answers nothing by itself: the test sends back SetupConnectionError by hand
    // each time tproxy's SetupConnection arrives. tproxy tries an upstream
    // `ATTEMPTS_PER_UPSTREAM` times before it falls over to mock_fallback.
    for attempt in 0..ATTEMPTS_PER_UPSTREAM {
        mock_primary
            .wait_for_message_type(attempt, MESSAGE_TYPE_SETUP_CONNECTION)
            .await;
        mock_primary
            .send(
                attempt,
                AnyMessageOwned::Common(parsers_sv2::CommonMessagesOwned::SetupConnectionError(
                    SetupConnectionErrorOwned {
                        flags: 0,
                        error_code: "test-identity-fallback".try_into().unwrap(),
                    },
                )),
            )
            .await;
    }
    // Fallback connects and opens a channel.
    mock_fallback
        .wait_for_message_type(0, MESSAGE_TYPE_SETUP_CONNECTION)
        .await;
    let own_channel_request = answer_own_channel_request(&mock_fallback).await;
    assert_eq!(
        own_channel_request.user_identity.as_str(),
        "bc1qfallback.translator-proxy"
    );
    mock_fallback
        .wait_for_message_type(0, MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL)
        .await;

    let oemc = loop {
        match mock_fallback.next_message(0) {
            Some((
                _,
                AnyMessageOwned::Mining(parsers_sv2::MiningOwned::OpenExtendedMiningChannel(msg)),
            )) => break msg,
            _ => continue,
        }
    };

    let identity_str = oemc.user_identity.as_str();
    let expected = format!("{}.miner1", FALLBACK_IDENTITY);
    assert_eq!(
        identity_str, expected,
        "expected fallback pool identity '{expected}', got '{identity_str}'"
    );

    shutdown_all!(translator);
}

// Long enough for tProxy to spend its attempts on an upstream that is down.
const ATTEMPTS_ON_A_DOWN_UPSTREAM: Duration = Duration::from_secs(5);

// How long tProxy backs off after an upstream's first failure in the tests that have it come back
// to an upstream, in place of the 10 seconds of a deployment.
const INITIAL_UPSTREAM_BACKOFF: Duration = Duration::from_secs(1);

// An upstream that answers `SetupConnection` and nothing after it.
async fn upstream_answering_setup(address: std::net::SocketAddr) -> MockServer {
    MockServer::new(
        address,
        Some(ServerSetupConnection::new([(Protocol::MiningProtocol, 0)])),
    )
    .await
}

// The channel ID the tests' mock upstreams give tProxy's own channel, apart from the IDs they give
// miners' channels.
const OWN_CHANNEL_ID: u32 = 1_000;

// A non-aggregated tProxy requests a channel of its own right after `SetupConnection.Success`, and
// holds its miners' requests until the upstream answers it. Answers it on `mock_upstream`'s first
// connection and returns the request.
async fn answer_own_channel_request(mock_upstream: &MockServer) -> OpenExtendedMiningChannelOwned {
    mock_upstream
        .wait_for_message_type(0, MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL)
        .await;
    let request = loop {
        match mock_upstream.next_message(0) {
            Some((
                _,
                AnyMessageOwned::Mining(parsers_sv2::MiningOwned::OpenExtendedMiningChannel(msg)),
            )) => break msg,
            _ => continue,
        }
    };
    assert_eq!(
        request.request_id, 0,
        "expected tProxy's own channel request"
    );
    mock_upstream
        .send(
            0,
            AnyMessageOwned::Mining(parsers_sv2::MiningOwned::OpenExtendedMiningChannelSuccess(
                OpenExtendedMiningChannelSuccessOwned {
                    request_id: request.request_id,
                    channel_id: OWN_CHANNEL_ID,
                    target: request.max_target.clone(),
                    extranonce_size: request.min_extranonce_size,
                    extranonce_prefix: vec![0xff; 4].try_into().unwrap(),
                    group_channel_id: OWN_CHANNEL_ID + 1,
                },
            )),
        )
        .await;
    request
}

// Like `answer_own_channel_request`, with the pool behind `pool_sniffer` answering: waits until
// the pool opened tProxy's own channel and sent it its first job, and removes all of it from the
// sniffer's queues.
async fn wait_for_own_channel_to_open(pool_sniffer: &sniffer::Sniffer<'_>) {
    pool_sniffer
        .wait_for_message_type_and_clean_queue(
            MessageDirection::ToUpstream,
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
        )
        .await;
    pool_sniffer
        .wait_for_message_type_and_clean_queue(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_MINING_SET_NEW_PREV_HASH,
        )
        .await;
}

// Returns the next channel request or channel close tProxy sent on `mock_upstream`'s first
// connection, skipping its other messages.
async fn next_channel_request_or_close(mock_upstream: &MockServer) -> parsers_sv2::MiningOwned {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            match mock_upstream.next_message(0) {
                Some((
                    _,
                    AnyMessageOwned::Mining(
                        message @ (parsers_sv2::MiningOwned::OpenExtendedMiningChannel(_)
                        | parsers_sv2::MiningOwned::CloseChannel(_)),
                    ),
                )) => return message,
                Some(_) => continue,
                None => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    })
    .await
    .expect("tProxy sent no channel request or close")
}

// Answers `message` like an upstream that allows a single channel per connection: a request gets a
// success on `channel_id` while no channel is open and `too-many-channels` otherwise, and a close
// frees the channel. Returns the request it accepted, if any.
async fn answer_as_single_channel_upstream(
    mock_upstream: &MockServer,
    open_channel: &mut Option<u32>,
    message: parsers_sv2::MiningOwned,
    channel_id: u32,
) -> Option<OpenExtendedMiningChannelOwned> {
    match message {
        parsers_sv2::MiningOwned::CloseChannel(close) => {
            assert_eq!(Some(close.channel_id), *open_channel);
            *open_channel = None;
            None
        }
        parsers_sv2::MiningOwned::OpenExtendedMiningChannel(request) => {
            let answer = if open_channel.is_some() {
                parsers_sv2::MiningOwned::OpenMiningChannelError(OpenMiningChannelErrorOwned {
                    request_id: request.request_id,
                    error_code: "too-many-channels".to_string().try_into().unwrap(),
                })
            } else {
                *open_channel = Some(channel_id);
                parsers_sv2::MiningOwned::OpenExtendedMiningChannelSuccess(
                    OpenExtendedMiningChannelSuccessOwned {
                        request_id: request.request_id,
                        channel_id,
                        target: request.max_target.clone(),
                        // full extranonce has a total of 8 bytes
                        extranonce_size: request.min_extranonce_size,
                        extranonce_prefix: vec![0x00, 0x01, 0x00, channel_id as u8]
                            .try_into()
                            .unwrap(),
                        group_channel_id: 100,
                    },
                )
            };
            let accepted = matches!(
                answer,
                parsers_sv2::MiningOwned::OpenExtendedMiningChannelSuccess(_)
            );
            mock_upstream.send(0, AnyMessageOwned::Mining(answer)).await;
            accepted.then_some(request)
        }
        _ => unreachable!("only channel requests and closes are answered"),
    }
}

// Against an upstream that allows a single channel per connection, a non-aggregated tProxy holds a
// channel of its own while no miner has one: it requests it right after setup, closes it before a
// miner's request goes upstream, and requests it again, under a fresh request ID, once the last
// miner leaves.
#[tokio::test]
async fn non_aggregated_translator_holds_its_own_channel_while_no_miner_has_one() {
    start_tracing();
    let mock_upstream_addr = get_available_address();
    let mock_upstream = MockServer::new(
        mock_upstream_addr,
        Some(ServerSetupConnection::new([(Protocol::MiningProtocol, 0)])),
    )
    .await;
    let (translator, tproxy_addr, _) =
        start_sv2_translator(&[mock_upstream_addr], false, vec![], vec![], None, false).await;
    let mut open_channel = None;

    let message = next_channel_request_or_close(&mock_upstream).await;
    let own_channel_request =
        answer_as_single_channel_upstream(&mock_upstream, &mut open_channel, message, 1)
            .await
            .expect("tProxy's own channel request was refused");
    assert_eq!(own_channel_request.request_id, 0);
    // No miner is connected, so it declares no hashrate.
    assert_eq!(own_channel_request.nominal_hash_rate, 0.0);

    let (minerd_process, _minerd_addr) = start_minerd(tproxy_addr, None, None, false).await;
    let message = next_channel_request_or_close(&mock_upstream).await;
    assert!(
        matches!(&message, parsers_sv2::MiningOwned::CloseChannel(close) if close.channel_id == 1),
        "expected tProxy to close its own channel first, got {message:?}"
    );
    answer_as_single_channel_upstream(&mock_upstream, &mut open_channel, message, 0).await;
    let message = next_channel_request_or_close(&mock_upstream).await;
    let miner_request =
        answer_as_single_channel_upstream(&mock_upstream, &mut open_channel, message, 2)
            .await
            .expect("the miner's channel request was refused");
    assert_ne!(miner_request.request_id, own_channel_request.request_id);

    mock_upstream.send(0, AnyMessageOwned::Mining(parsers_sv2::MiningOwned::NewExtendedMiningJob(NewExtendedMiningJobOwned {
        channel_id: 2,
        job_id: 1,
        ntime_start: Sv2OptionOwned::new(None),
        version: 0x20000000,
        version_rolling_allowed: true,
        merkle_path: Seq0255Owned::new(vec![]).unwrap(),
        // scriptSig for a total of 8 bytes of extranonce
        coinbase_tx_prefix: hex::decode("02000000010000000000000000000000000000000000000000000000000000000000000000ffffffff225200162f5374726174756d2056322053524920506f6f6c2f2f08").unwrap().try_into().unwrap(),
        coinbase_tx_suffix: hex::decode("feffffff0200f2052a01000000160014ebe1b7dcc293ccaa0ee743a86f89df8258c208fc0000000000000000266a24aa21a9ede2f61c3f71d1defd3fa999dfa36953755c690689799962b48bebd836974e8cf901000000").unwrap().try_into().unwrap(),
    }))).await;
    mock_upstream
        .send(
            0,
            AnyMessageOwned::Mining(parsers_sv2::MiningOwned::SetNewPrevHash(
                SetNewPrevHashOwned {
                    channel_id: 2,
                    job_id: 1,
                    prev_hash: hex::decode(
                        "3ab7089cd2cd30f133552cfde82c4cb239cd3c2310306f9d825e088a1772cc39",
                    )
                    .unwrap()
                    .try_into()
                    .unwrap(),
                    ntime_start: 1766782170,
                    nbits: 0x207fffff,
                },
            )),
        )
        .await;
    mock_upstream
        .wait_for_message_type(0, MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED)
        .await;

    drop(minerd_process);
    let message = next_channel_request_or_close(&mock_upstream).await;
    assert!(
        matches!(&message, parsers_sv2::MiningOwned::CloseChannel(close) if close.channel_id == 2),
        "expected the miner's channel to close, got {message:?}"
    );
    answer_as_single_channel_upstream(&mock_upstream, &mut open_channel, message, 0).await;
    let message = next_channel_request_or_close(&mock_upstream).await;
    let reopen_request =
        answer_as_single_channel_upstream(&mock_upstream, &mut open_channel, message, 3)
            .await
            .expect("tProxy's own channel request was refused");
    assert!(
        ![own_channel_request.request_id, miner_request.request_id]
            .contains(&reopen_request.request_id)
    );
    assert_eq!(
        reopen_request.user_identity,
        own_channel_request.user_identity
    );
    assert_eq!(reopen_request.nominal_hash_rate, 0.0);

    shutdown_all!(translator);
}

// Without vardiff a miner's channel requests the maximum target, but tProxy's own channel in
// non-aggregated mode is still bounded by the target of the configured minimum, as a JDC copies it
// into its own upstream channel.
#[tokio::test]
async fn non_aggregated_translator_bounds_its_own_channel_without_vardiff() {
    start_tracing();
    let mock_upstream_addr = get_available_address();
    let mock_upstream = MockServer::new(
        mock_upstream_addr,
        Some(ServerSetupConnection::new([(Protocol::MiningProtocol, 0)])),
    )
    .await;
    let listening_addr = get_available_address();
    let config = translator_sv2::config::TranslatorConfig::new(
        vec![translator_sv2::config::Upstream::new(
            mock_upstream_addr.ip().to_string(),
            mock_upstream_addr.port(),
            TEST_AUTHORITY_PUBLIC_KEY
                .parse()
                .expect("the test authority key is valid"),
            "user_identity".to_string(),
        )],
        listening_addr.ip().to_string(),
        listening_addr.port(),
        translator_sv2::config::DownstreamDifficultyConfig::new(1_000.0, 120.0, false, 60),
        2,
        2,
        4,
        false,
        false,
        vec![],
        vec![],
        None,
        None,
    );
    let translator = translator_sv2::TranslatorSv2::new(config);
    tokio::spawn({
        let translator = translator.clone();
        async move { translator.start().await }
    });

    let own_channel_request = answer_own_channel_request(&mock_upstream).await;
    assert_eq!(own_channel_request.nominal_hash_rate, 0.0);
    let minimum_target =
        stratum_apps::stratum_core::channels_sv2::target::hash_rate_to_target(1_000.0, 120.0)
            .expect("the configured minimum has a target");
    assert_eq!(
        own_channel_request.max_target.to_array(),
        minimum_target.to_le_bytes()
    );

    translator.shutdown().await;
}

// Waits until tProxy's SV1 port accepts connections when `open` holds, or refuses them when not.
async fn wait_for_sv1_port(tproxy_addr: std::net::SocketAddr, open: bool, what: &str) {
    tokio::time::timeout(Duration::from_secs(30), async {
        while TcpStream::connect(tproxy_addr).await.is_ok() != open {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{what}"));
}

// An upstream stays eligible whatever happened with it before. With it as the only configured
// upstream, tProxy keeps running with its SV1 port closed while the upstream is down, serves
// miners once it answers, closes the port again when it drops and serves miners again when it is
// back.
#[tokio::test]
async fn translator_reconnects_to_an_upstream_it_was_connected_to_before() {
    start_tracing();

    let upstream_addr = get_available_address();
    let (translator, tproxy_addr, _) = start_sv2_translator_with_user_identities(
        &[(upstream_addr, "user_identity".to_string())],
        false,
        vec![],
        vec![],
        None,
        false,
        Some(INITIAL_UPSTREAM_BACKOFF),
    )
    .await;
    tokio::time::sleep(ATTEMPTS_ON_A_DOWN_UPSTREAM).await;
    wait_for_sv1_port(
        tproxy_addr,
        false,
        "tProxy keeps its SV1 port closed while the upstream is down",
    )
    .await;

    // tProxy connects to the upstream once it is up.
    let upstream = upstream_answering_setup(upstream_addr).await;
    upstream.wait_for_held_connection(0).await;
    wait_for_sv1_port(tproxy_addr, true, "tProxy opens its SV1 port").await;

    drop(upstream);
    wait_for_sv1_port(
        tproxy_addr,
        false,
        "tProxy closes its SV1 port once the upstream drops",
    )
    .await;

    // tProxy connects to the upstream again once it is back.
    let upstream = upstream_answering_setup(upstream_addr).await;
    upstream.wait_for_held_connection(0).await;
    wait_for_sv1_port(tproxy_addr, true, "tProxy opens its SV1 port again").await;

    translator.shutdown().await;
}

// While on a lower-ranked upstream, tProxy probes the upstreams ranked above it and switches back
// to the first one that answers, closing its connection to the lower-ranked one.
#[tokio::test]
async fn translator_switches_back_to_the_primary_upstream_once_it_answers() {
    start_tracing();

    let primary_addr = get_available_address();
    let backup_addr = get_available_address();
    let backup = upstream_answering_setup(backup_addr).await;
    let (translator, _tproxy_addr, _) = start_sv2_translator_with_user_identities(
        &[
            (primary_addr, "user_identity".to_string()),
            (backup_addr, "user_identity".to_string()),
        ],
        false,
        vec![],
        vec![],
        None,
        false,
        Some(INITIAL_UPSTREAM_BACKOFF),
    )
    .await;
    // tProxy connects to the backup upstream while the primary is down.
    let backup_connection = backup.wait_for_held_connection(0).await;

    // tProxy switches to the primary upstream once it answers.
    let primary = upstream_answering_setup(primary_addr).await;
    primary.wait_for_held_connection(0).await;
    backup.wait_for_close(backup_connection).await;

    translator.shutdown().await;
}

// tProxy waiting for an upstream that is down still shuts down when asked, and its run ends
// without an error.
#[tokio::test]
async fn translator_shuts_down_while_no_upstream_is_reachable() {
    start_tracing();

    // Started here rather than through the harness, which drops what the run returns.
    let upstream_addr = get_available_address();
    let listening_addr = get_available_address();
    let config = translator_sv2::config::TranslatorConfig::new(
        vec![translator_sv2::config::Upstream::new(
            upstream_addr.ip().to_string(),
            upstream_addr.port(),
            TEST_AUTHORITY_PUBLIC_KEY
                .parse()
                .expect("the test authority key is valid"),
            "user_identity".to_string(),
        )],
        listening_addr.ip().to_string(),
        listening_addr.port(),
        translator_sv2::config::DownstreamDifficultyConfig::new(1_000.0, 120.0, true, 60),
        2,
        2,
        4,
        false,
        false,
        vec![],
        vec![],
        None,
        None,
    );
    let translator = translator_sv2::TranslatorSv2::new(config);
    let run = tokio::spawn({
        let translator = translator.clone();
        async move { translator.start().await }
    });
    tokio::time::sleep(ATTEMPTS_ON_A_DOWN_UPSTREAM).await;

    tokio::time::timeout(Duration::from_secs(15), translator.shutdown())
        .await
        .expect("tProxy shuts down while no upstream is reachable");
    run.await
        .expect("the run does not panic")
        .expect("a shutdown while waiting for an upstream is not an error");
}

// tProxy's monitoring API answers for as long as tProxy runs, whatever happens to mining: while
// its only upstream is down, while it is connected to it, and once the upstream dropped.
#[tokio::test]
async fn translator_monitoring_api_answers_while_the_upstream_comes_and_goes() {
    start_tracing();

    let upstream_addr = get_available_address();
    let (translator, tproxy_addr, monitoring_addr) = start_sv2_translator_with_user_identities(
        &[(upstream_addr, "user_identity".to_string())],
        false,
        vec![],
        vec![],
        None,
        true,
        Some(INITIAL_UPSTREAM_BACKOFF),
    )
    .await;
    let monitoring =
        MonitoringApi::builder(monitoring_addr.expect("monitoring is enabled")).build();

    let health: HealthResponse = monitoring.fetch_typed(routes::HEALTH).await;
    assert_eq!(
        health.status, "ok",
        "the monitoring API answers while the upstream is down"
    );
    monitoring
        .poll_until(
            routes::STATE,
            Duration::from_secs(15),
            |state: &StateResponse| state.reason == Some(ReasonCode::NoServerAvailable),
        )
        .await;
    wait_for_sv1_port(
        tproxy_addr,
        false,
        "tProxy keeps its SV1 port closed while the upstream is down",
    )
    .await;

    let upstream = upstream_answering_setup(upstream_addr).await;
    upstream.wait_for_held_connection(0).await;
    wait_for_sv1_port(tproxy_addr, true, "tProxy opens its SV1 port").await;
    let health: HealthResponse = monitoring.fetch_typed(routes::HEALTH).await;
    assert_eq!(
        health.status, "ok",
        "the monitoring API answers while the upstream is connected"
    );
    monitoring
        .poll_until(
            routes::STATE,
            Duration::from_secs(15),
            |state: &StateResponse| state.ready,
        )
        .await;

    drop(upstream);
    wait_for_sv1_port(
        tproxy_addr,
        false,
        "tProxy closes its SV1 port once the upstream drops",
    )
    .await;
    let health: HealthResponse = monitoring.fetch_typed(routes::HEALTH).await;
    assert_eq!(
        health.status, "ok",
        "the monitoring API answers once the upstream dropped"
    );
    monitoring
        .poll_until(
            routes::STATE,
            Duration::from_secs(15),
            |state: &StateResponse| state.reason == Some(ReasonCode::NoServerAvailable),
        )
        .await;

    translator.shutdown().await;
}

// With no upstream configured tProxy keeps running without mining: its monitoring API answers and
// reports no channels and no miners, its SV1 port stays closed, and it shuts down when asked.
#[tokio::test]
async fn translator_runs_without_mining_when_no_upstream_is_configured() {
    start_tracing();

    let (translator, tproxy_addr, monitoring_addr) =
        start_sv2_translator(&[], false, vec![], vec![], None, true).await;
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
    let miners: Sv1ClientsResponse = monitoring.fetch_typed(routes::SV1_CLIENTS).await;
    assert_eq!(miners.total, 0);
    assert!(
        TcpStream::connect(tproxy_addr).await.is_err(),
        "tProxy accepts no miner with no upstream configured"
    );

    translator.shutdown().await;
}

// With `verify_payout` on, an upstream whose username holds no payout is not one tProxy can mine
// on. With no other upstream tProxy is not configured: it keeps running, says why through its
// monitoring API, and does not connect to that upstream.
#[tokio::test]
async fn translator_runs_without_mining_when_it_cannot_verify_any_payout() {
    start_tracing();

    let upstream_addr = get_available_address();
    let upstream = upstream_answering_setup(upstream_addr).await;
    let (translator, tproxy_addr, monitoring_addr) = start_sv2_translator_with_user_identity(
        &[upstream_addr],
        false,
        vec![],
        vec![],
        None,
        "no_payout".to_string(),
        true,
        true,
    )
    .await;
    let monitoring =
        MonitoringApi::builder(monitoring_addr.expect("monitoring is enabled")).build();

    monitoring
        .poll_until(
            routes::STATE,
            Duration::from_secs(15),
            |state: &StateResponse| state.reason == Some(ReasonCode::NotConfigured),
        )
        .await;
    assert!(
        tokio::time::timeout(ABSENCE_WINDOW, upstream.wait_for_connection(0))
            .await
            .is_err(),
        "tProxy connected to an upstream it cannot verify the payout of"
    );
    assert!(
        TcpStream::connect(tproxy_addr).await.is_err(),
        "tProxy accepts no miner with no upstream it can mine on"
    );

    translator.shutdown().await;
}

// tProxy that cannot open its SV1 port leaves the upstream it had just connected to and keeps
// running. Once the port is free it connects again and serves miners. tProxy opens that port only
// once it is connected to an upstream, so the test takes the address while the upstream is down.
#[tokio::test]
async fn translator_serves_miners_once_its_sv1_address_is_free() {
    start_tracing();

    let upstream_addr = get_available_address();
    let (translator, tproxy_addr, monitoring_addr) = start_sv2_translator_with_user_identities(
        &[(upstream_addr, "user_identity".to_string())],
        false,
        vec![],
        vec![],
        None,
        true,
        Some(INITIAL_UPSTREAM_BACKOFF),
    )
    .await;
    let monitoring =
        MonitoringApi::builder(monitoring_addr.expect("monitoring is enabled")).build();
    let taken = TcpListener::bind(tproxy_addr)
        .await
        .expect("the SV1 address is free");
    let upstream = upstream_answering_setup(upstream_addr).await;

    // tProxy connects, cannot open its SV1 port, and leaves the upstream.
    upstream.wait_for_close(0).await;
    monitoring
        .poll_until(
            routes::STATE,
            Duration::from_secs(15),
            |state: &StateResponse| state.reason == Some(ReasonCode::ListenerFailed),
        )
        .await;

    drop(taken);
    upstream.wait_for_held_connection(1).await;
    wait_for_sv1_port(tproxy_addr, true, "tProxy opens its SV1 port").await;

    translator.shutdown().await;
}

// A component of tProxy that stops on an error ends mining on that upstream connection, not
// tProxy: it connects again and opens its SV1 port again. Here the error is a
// `SetExtranoncePrefix` for the aggregated channel, which tProxy has not opened yet.
#[tokio::test]
async fn translator_starts_mining_again_after_a_component_stopped_on_an_error() {
    start_tracing();

    let upstream_addr = get_available_address();
    let upstream = upstream_answering_setup(upstream_addr).await;
    let (translator, tproxy_addr, _) = start_sv2_translator_with_user_identities(
        &[(upstream_addr, "user_identity".to_string())],
        true,
        vec![],
        vec![],
        None,
        false,
        Some(INITIAL_UPSTREAM_BACKOFF),
    )
    .await;
    let connection = upstream.wait_for_held_connection(0).await;
    wait_for_sv1_port(tproxy_addr, true, "tProxy opens its SV1 port").await;

    upstream
        .send(
            connection,
            AnyMessageOwned::Mining(parsers_sv2::MiningOwned::SetExtranoncePrefix(
                SetExtranoncePrefixOwned {
                    channel_id: 1,
                    extranonce_prefix: vec![0; 4].try_into().unwrap(),
                },
            )),
        )
        .await;
    upstream.wait_for_close(connection).await;

    upstream.wait_for_held_connection(connection + 1).await;
    wait_for_sv1_port(tproxy_addr, true, "tProxy opens its SV1 port again").await;

    translator.shutdown().await;
}
