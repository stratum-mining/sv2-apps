use integration_tests_sv2::{
    jdc_with_mocks::JdcWithMocks,
    mocks::{ClientSetupConnection, MockClient},
    utils::ABSENCE_WINDOW,
};
use std::time::Duration;
use stratum_apps::{
    stratum_core::{
        bitcoin::Target,
        codec_sv2::{EncodableFrame, SerializedFrame},
        common_messages_sv2::{
            MESSAGE_TYPE_SETUP_CONNECTION, MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS, Protocol,
        },
        framing_sv2::SV2_FRAME_HEADER_SIZE,
        mining_sv2::{
            CloseChannelOwned, ERROR_CODE_OPEN_MINING_CHANNEL_INVALID_NOMINAL_HASHRATE,
            ERROR_CODE_OPEN_MINING_CHANNEL_MAX_TARGET_OUT_OF_RANGE, MESSAGE_TYPE_CLOSE_CHANNEL,
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS,
            MESSAGE_TYPE_OPEN_MINING_CHANNEL_ERROR,
            MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL_SUCCESS, MESSAGE_TYPE_SET_TARGET,
            MESSAGE_TYPE_UPDATE_CHANNEL, MESSAGE_TYPE_UPDATE_CHANNEL_ERROR,
            OpenExtendedMiningChannelOwned, OpenExtendedMiningChannelSuccessOwned,
            OpenMiningChannelErrorOwned, OpenStandardMiningChannelOwned,
            OpenStandardMiningChannelSuccessOwned, UpdateChannelOwned,
        },
        parsers_sv2::{AnyMessageOwned, MiningOwned},
    },
    utils::types::OutboundFrame,
};

// Once the upstream channel is open, a replay of the success that opened it, or an error for the
// same request, answers nothing JDC asked for: JDC neither closes the channel, falls back from the
// Pool, nor opens the channel again.
#[tokio::test]
async fn jdc_ignores_replayed_upstream_channel_open_answers() {
    integration_tests_sv2::start_tracing();
    let jdc = JdcWithMocks::start().await;
    jdc.send_chain_tip().await;
    let first = jdc.connect_downstream().await;
    first
        .send(AnyMessageOwned::Mining(
            MiningOwned::OpenExtendedMiningChannel(OpenExtendedMiningChannelOwned {
                request_id: 1,
                user_identity: "mock-downstream".try_into().unwrap(),
                nominal_hash_rate: 1_000.0,
                max_target: [0xff; 32].into(),
                min_extranonce_size: 0,
            }),
        ))
        .await;
    // JDC asks the Pool for its upstream channel.
    jdc.pool
        .wait_for_message_type(0, MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL)
        .await;
    let request = loop {
        match jdc.pool.next_message(0) {
            Some((_, AnyMessageOwned::Mining(MiningOwned::OpenExtendedMiningChannel(request)))) => {
                break request;
            }
            Some(_) => continue,
            None => panic!("OpenExtendedMiningChannel left the Pool's queue before it was read"),
        }
    };
    jdc.pool
        .send(
            0,
            AnyMessageOwned::Mining(MiningOwned::OpenExtendedMiningChannelSuccess(
                OpenExtendedMiningChannelSuccessOwned {
                    request_id: request.request_id,
                    channel_id: 9,
                    target: request.max_target.clone(),
                    extranonce_size: request.min_extranonce_size,
                    extranonce_prefix: vec![0; 4]
                        .try_into()
                        .expect("extranonce prefix must fit into B032"),
                    group_channel_id: 1,
                },
            )),
        )
        .await;
    first
        .wait_for_message_type(MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS)
        .await;

    jdc.pool
        .send(
            0,
            AnyMessageOwned::Mining(MiningOwned::OpenExtendedMiningChannelSuccess(
                OpenExtendedMiningChannelSuccessOwned {
                    request_id: request.request_id,
                    channel_id: 9,
                    target: request.max_target.clone(),
                    extranonce_size: request.min_extranonce_size,
                    extranonce_prefix: vec![0; 4]
                        .try_into()
                        .expect("extranonce prefix must fit into B032"),
                    group_channel_id: 1,
                },
            )),
        )
        .await;
    jdc.pool
        .send(
            0,
            AnyMessageOwned::Mining(MiningOwned::OpenMiningChannelError(
                OpenMiningChannelErrorOwned {
                    request_id: request.request_id,
                    error_code: "unknown-user".try_into().unwrap(),
                },
            )),
        )
        .await;
    assert!(
        jdc.pool
            .assert_message_not_present(0, MESSAGE_TYPE_CLOSE_CHANNEL, ABSENCE_WINDOW,)
            .await,
        "a replayed success must not close the upstream channel"
    );
    assert!(
        jdc.next_pool
            .assert_message_not_present(0, MESSAGE_TYPE_SETUP_CONNECTION, ABSENCE_WINDOW,)
            .await,
        "a replayed error must not make JDC fall back"
    );

    // The channel is still open: a second downstream's channel opens on it, without JDC asking
    // the Pool for another.
    let second = jdc.connect_downstream().await;
    second
        .send(AnyMessageOwned::Mining(
            MiningOwned::OpenExtendedMiningChannel(OpenExtendedMiningChannelOwned {
                request_id: 1,
                user_identity: "mock-downstream".try_into().unwrap(),
                nominal_hash_rate: 1_000.0,
                max_target: [0xff; 32].into(),
                min_extranonce_size: 0,
            }),
        ))
        .await;
    second
        .wait_for_message_type(MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS)
        .await;
    assert!(
        jdc.pool
            .assert_message_not_present(
                0,
                MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
                ABSENCE_WINDOW,
            )
            .await,
        "a replayed success must not make JDC open the upstream channel again"
    );

    jdc.jdc.shutdown().await;
}

// While JDC waits for the Pool to open its upstream channel, a success or an error for another
// request answers nothing JDC asked for: JDC keeps waiting, and opens the channel with the Pool's
// answer to its own request.
#[tokio::test]
async fn jdc_ignores_upstream_channel_open_answers_for_another_request() {
    integration_tests_sv2::start_tracing();
    let jdc = JdcWithMocks::start().await;
    jdc.send_chain_tip().await;
    let downstream = jdc.connect_downstream().await;
    downstream
        .send(AnyMessageOwned::Mining(
            MiningOwned::OpenExtendedMiningChannel(OpenExtendedMiningChannelOwned {
                request_id: 1,
                user_identity: "mock-downstream".try_into().unwrap(),
                nominal_hash_rate: 1_000.0,
                max_target: [0xff; 32].into(),
                min_extranonce_size: 0,
            }),
        ))
        .await;
    // JDC asks the Pool for its upstream channel.
    jdc.pool
        .wait_for_message_type(0, MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL)
        .await;
    let request = loop {
        match jdc.pool.next_message(0) {
            Some((_, AnyMessageOwned::Mining(MiningOwned::OpenExtendedMiningChannel(request)))) => {
                break request;
            }
            Some(_) => continue,
            None => panic!("OpenExtendedMiningChannel left the Pool's queue before it was read"),
        }
    };

    let mut other_request = OpenExtendedMiningChannelSuccessOwned {
        request_id: request.request_id,
        channel_id: 9,
        target: request.max_target.clone(),
        extranonce_size: request.min_extranonce_size,
        extranonce_prefix: vec![0; 4]
            .try_into()
            .expect("extranonce prefix must fit into B032"),
        group_channel_id: 1,
    };
    other_request.request_id = request.request_id + 1;
    jdc.pool
        .send(
            0,
            AnyMessageOwned::Mining(MiningOwned::OpenExtendedMiningChannelSuccess(other_request)),
        )
        .await;
    jdc.pool
        .send(
            0,
            AnyMessageOwned::Mining(MiningOwned::OpenMiningChannelError(
                OpenMiningChannelErrorOwned {
                    request_id: request.request_id + 1,
                    error_code: "unknown-user".try_into().unwrap(),
                },
            )),
        )
        .await;
    assert!(
        downstream
            .assert_message_not_present(
                MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS,
                ABSENCE_WINDOW,
            )
            .await,
        "a success for another request must not open the upstream channel"
    );
    assert!(
        jdc.next_pool
            .assert_message_not_present(0, MESSAGE_TYPE_SETUP_CONNECTION, ABSENCE_WINDOW,)
            .await,
        "an error for another request must not make JDC fall back"
    );

    jdc.pool
        .send(
            0,
            AnyMessageOwned::Mining(MiningOwned::OpenExtendedMiningChannelSuccess(
                OpenExtendedMiningChannelSuccessOwned {
                    request_id: request.request_id,
                    channel_id: 9,
                    target: request.max_target.clone(),
                    extranonce_size: request.min_extranonce_size,
                    extranonce_prefix: vec![0; 4]
                        .try_into()
                        .expect("extranonce prefix must fit into B032"),
                    group_channel_id: 1,
                },
            )),
        )
        .await;
    downstream
        .wait_for_message_type(MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS)
        .await;

    jdc.jdc.shutdown().await;
}

// A Pool that opens the upstream channel with a target easier than the `max_target` JDC asked for
// breaks the spec: JDC falls back from it without opening any downstream channel on that channel.
#[tokio::test]
async fn jdc_falls_back_from_a_pool_assigning_a_target_easier_than_requested() {
    integration_tests_sv2::start_tracing();
    let jdc = JdcWithMocks::start().await;
    jdc.send_chain_tip().await;
    let downstream = jdc.connect_downstream().await;
    // 2^248 - 1, in little-endian: the all-ones target the Pool assigns below is easier.
    let mut max_target = [0xff; 32];
    max_target[31] = 0;
    downstream
        .send(AnyMessageOwned::Mining(
            MiningOwned::OpenExtendedMiningChannel(OpenExtendedMiningChannelOwned {
                request_id: 1,
                user_identity: "mock-downstream".try_into().unwrap(),
                nominal_hash_rate: 1_000.0,
                max_target: max_target.into(),
                min_extranonce_size: 0,
            }),
        ))
        .await;
    // JDC asks the Pool for its upstream channel.
    jdc.pool
        .wait_for_message_type(0, MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL)
        .await;
    let request = loop {
        match jdc.pool.next_message(0) {
            Some((_, AnyMessageOwned::Mining(MiningOwned::OpenExtendedMiningChannel(request)))) => {
                break request;
            }
            Some(_) => continue,
            None => panic!("OpenExtendedMiningChannel left the Pool's queue before it was read"),
        }
    };
    assert_eq!(request.max_target.to_array(), max_target);

    let mut success = OpenExtendedMiningChannelSuccessOwned {
        request_id: request.request_id,
        channel_id: 9,
        target: request.max_target.clone(),
        extranonce_size: request.min_extranonce_size,
        extranonce_prefix: vec![0; 4]
            .try_into()
            .expect("extranonce prefix must fit into B032"),
        group_channel_id: 1,
    };
    success.target = [0xff; 32].into();
    jdc.pool
        .send(
            0,
            AnyMessageOwned::Mining(MiningOwned::OpenExtendedMiningChannelSuccess(success)),
        )
        .await;

    jdc.wait_for_fallback().await;
    assert!(
        downstream
            .assert_message_not_present(
                MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS,
                ABSENCE_WINDOW,
            )
            .await,
        "no downstream channel may open on an upstream channel with a target above the requested max"
    );

    jdc.jdc.shutdown().await;
}

// A Pool that grants an extranonce prefix and size adding up to more than any extranonce can
// hold leaves JDC no extranonce to allocate downstream channels from: JDC falls back from it
// without opening any downstream channel.
#[tokio::test]
async fn jdc_falls_back_from_a_pool_extranonce_layout_it_cannot_allocate_from() {
    integration_tests_sv2::start_tracing();
    let jdc = JdcWithMocks::start().await;
    jdc.send_chain_tip().await;
    let downstream = jdc.connect_downstream().await;
    downstream
        .send(AnyMessageOwned::Mining(
            MiningOwned::OpenExtendedMiningChannel(OpenExtendedMiningChannelOwned {
                request_id: 1,
                user_identity: "mock-downstream".try_into().unwrap(),
                nominal_hash_rate: 1_000.0,
                max_target: [0xff; 32].into(),
                min_extranonce_size: 0,
            }),
        ))
        .await;
    // JDC asks the Pool for its upstream channel.
    jdc.pool
        .wait_for_message_type(0, MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL)
        .await;
    let request = loop {
        match jdc.pool.next_message(0) {
            Some((_, AnyMessageOwned::Mining(MiningOwned::OpenExtendedMiningChannel(request)))) => {
                break request;
            }
            Some(_) => continue,
            None => panic!("OpenExtendedMiningChannel left the Pool's queue before it was read"),
        }
    };

    // One byte more than the 32 an extranonce can hold.
    let mut success = OpenExtendedMiningChannelSuccessOwned {
        request_id: request.request_id,
        channel_id: 9,
        target: request.max_target.clone(),
        extranonce_size: request.min_extranonce_size,
        extranonce_prefix: vec![0; 4]
            .try_into()
            .expect("extranonce prefix must fit into B032"),
        group_channel_id: 1,
    };
    success.extranonce_prefix = vec![0; 33 - request.min_extranonce_size as usize]
        .try_into()
        .expect("extranonce prefix must fit into B032");
    jdc.pool
        .send(
            0,
            AnyMessageOwned::Mining(MiningOwned::OpenExtendedMiningChannelSuccess(success)),
        )
        .await;

    jdc.wait_for_fallback().await;
    assert!(
        downstream
            .assert_message_not_present(
                MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS,
                ABSENCE_WINDOW,
            )
            .await,
        "no downstream channel may open on an extranonce layout JDC can't allocate from"
    );

    jdc.jdc.shutdown().await;
}

// The coinbase scriptSig holds at most 100 bytes: up to 8 for the template's prefix, 8 for push
// opcodes, "Sv2" and tag delimiters, the miner tag and the full extranonce. With a 60-byte miner
// tag, a downstream's 20-byte solo extranonce fits (96 bytes) but the 32-byte one the Pool grants
// does not (108), so no downstream group could take it: JDC falls back from the Pool instead of
// shutting down.
#[tokio::test]
async fn jdc_falls_back_from_a_pool_extranonce_too_large_for_the_coinbase() {
    integration_tests_sv2::start_tracing();
    let jdc = JdcWithMocks::start_with_signature(&"x".repeat(60)).await;
    jdc.send_chain_tip().await;
    let downstream = jdc.connect_downstream().await;
    downstream
        .send(AnyMessageOwned::Mining(
            MiningOwned::OpenExtendedMiningChannel(OpenExtendedMiningChannelOwned {
                request_id: 1,
                user_identity: "mock-downstream".try_into().unwrap(),
                nominal_hash_rate: 1_000.0,
                max_target: [0xff; 32].into(),
                min_extranonce_size: 0,
            }),
        ))
        .await;
    // JDC asks the Pool for its upstream channel.
    jdc.pool
        .wait_for_message_type(0, MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL)
        .await;
    let request = loop {
        match jdc.pool.next_message(0) {
            Some((_, AnyMessageOwned::Mining(MiningOwned::OpenExtendedMiningChannel(request)))) => {
                break request;
            }
            Some(_) => continue,
            None => panic!("OpenExtendedMiningChannel left the Pool's queue before it was read"),
        }
    };

    let mut success = OpenExtendedMiningChannelSuccessOwned {
        request_id: request.request_id,
        channel_id: 9,
        target: request.max_target.clone(),
        extranonce_size: request.min_extranonce_size,
        extranonce_prefix: vec![0; 4]
            .try_into()
            .expect("extranonce prefix must fit into B032"),
        group_channel_id: 1,
    };
    success.extranonce_prefix = vec![0; 32 - request.min_extranonce_size as usize]
        .try_into()
        .expect("extranonce prefix must fit into B032");
    jdc.pool
        .send(
            0,
            AnyMessageOwned::Mining(MiningOwned::OpenExtendedMiningChannelSuccess(success)),
        )
        .await;

    jdc.wait_for_fallback().await;
    assert!(
        downstream
            .assert_message_not_present(
                MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS,
                ABSENCE_WINDOW,
            )
            .await,
        "no downstream channel may open on an extranonce too large for the coinbase"
    );

    jdc.jdc.shutdown().await;
}

// A downstream that asks for a channel and disconnects before the Pool opens the upstream channel
// leaves a request nobody waits for any more. The downstreams queued behind it still get their
// channels once the upstream channel opens.
#[tokio::test]
async fn jdc_opens_the_channels_queued_behind_a_disconnected_requester() {
    integration_tests_sv2::start_tracing();
    let jdc = JdcWithMocks::start().await;
    jdc.send_chain_tip().await;
    let waiting = jdc.connect_downstream().await;
    let gone = MockClient::new(
        jdc.address,
        Some(ClientSetupConnection::new(Protocol::MiningProtocol)),
    )
    .await;
    gone.wait_for_message_type_and_clean_queue(MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS)
        .await;
    gone.send(AnyMessageOwned::Mining(
        MiningOwned::OpenExtendedMiningChannel(OpenExtendedMiningChannelOwned {
            request_id: 1,
            user_identity: "mock-downstream".try_into().unwrap(),
            nominal_hash_rate: 1_000.0,
            max_target: [0xff; 32].into(),
            min_extranonce_size: 0,
        }),
    ))
    .await;
    // JDC asks the Pool for its upstream channel.
    jdc.pool
        .wait_for_message_type(0, MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL)
        .await;
    let request = loop {
        match jdc.pool.next_message(0) {
            Some((_, AnyMessageOwned::Mining(MiningOwned::OpenExtendedMiningChannel(request)))) => {
                break request;
            }
            Some(_) => continue,
            None => panic!("OpenExtendedMiningChannel left the Pool's queue before it was read"),
        }
    };
    waiting
        .send(AnyMessageOwned::Mining(
            MiningOwned::OpenExtendedMiningChannel(OpenExtendedMiningChannelOwned {
                request_id: 1,
                user_identity: "mock-downstream".try_into().unwrap(),
                nominal_hash_rate: 1_000.0,
                max_target: [0xff; 32].into(),
                min_extranonce_size: 0,
            }),
        ))
        .await;

    // Nothing JDC sends shows when it has queued the second request or noticed the first
    // downstream is gone, so the test gives it a moment before the Pool answers.
    gone.close();
    tokio::time::sleep(Duration::from_secs(1)).await;

    jdc.pool
        .send(
            0,
            AnyMessageOwned::Mining(MiningOwned::OpenExtendedMiningChannelSuccess(
                OpenExtendedMiningChannelSuccessOwned {
                    request_id: request.request_id,
                    channel_id: 9,
                    target: request.max_target.clone(),
                    extranonce_size: request.min_extranonce_size,
                    extranonce_prefix: vec![0; 4]
                        .try_into()
                        .expect("extranonce prefix must fit into B032"),
                    group_channel_id: 1,
                },
            )),
        )
        .await;
    waiting
        .wait_for_message_type(MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS)
        .await;

    jdc.jdc.shutdown().await;
}

// An `UpdateChannel` naming a channel its downstream doesn't have, or one the channel refuses,
// changes nothing: the downstream gets its `UpdateChannelError`, and the totals stay the ones the
// Pool has, so it hears nothing of it.
#[tokio::test]
async fn jdc_answers_a_refused_update_channel_only_to_its_downstream() {
    integration_tests_sv2::start_tracing();
    let jdc = JdcWithMocks::start().await;
    jdc.send_chain_tip().await;
    let downstream = jdc.connect_downstream().await;
    downstream.send(extended_open(1_000.0)).await;
    jdc.accept_upstream_open(hard_upstream_target()).await;
    let channel_id = next_open_success(&downstream).await.channel_id;
    // The open itself is reported to the Pool, the refused updates below must add nothing to it.
    jdc.next_update_channel().await;

    downstream
        .send(AnyMessageOwned::Mining(MiningOwned::UpdateChannel(
            UpdateChannelOwned {
                channel_id: channel_id + 1,
                nominal_hash_rate: 1_000.0,
                max_target: [0xff; 32].into(),
            },
        )))
        .await;
    downstream
        .wait_for_message_type_and_clean_queue(MESSAGE_TYPE_UPDATE_CHANNEL_ERROR)
        .await;
    // No channel can take a `max_target` of zero.
    downstream
        .send(AnyMessageOwned::Mining(MiningOwned::UpdateChannel(
            UpdateChannelOwned {
                channel_id,
                nominal_hash_rate: 1_000.0,
                max_target: [0; 32].into(),
            },
        )))
        .await;
    downstream
        .wait_for_message_type(MESSAGE_TYPE_UPDATE_CHANNEL_ERROR)
        .await;

    assert!(
        jdc.pool
            .assert_message_not_present(0, MESSAGE_TYPE_UPDATE_CHANNEL, ABSENCE_WINDOW,)
            .await,
        "a refused update must not reach the Pool"
    );

    jdc.jdc.shutdown().await;
}

// JDC tells the Pool every change of its downstream channels: the first open, a second
// downstream's open, a `CloseChannel` and a downstream disconnecting each send an `UpdateChannel`
// with the total nominal hashrate and the hardest vardiff target of the channels still open, or 0
// and the harder of the upstream channel's target and the `max_target` last sent once none is. At
// `hard_upstream_target` each channel opens at its vardiff target. A `CloseChannel` naming a
// channel its downstream doesn't have closes nothing, and the totals stay the ones the Pool has, so
// it hears nothing of it.
#[tokio::test]
async fn jdc_tells_the_pool_when_its_downstream_channels_change() {
    integration_tests_sv2::start_tracing();
    let jdc = JdcWithMocks::start().await;
    jdc.send_chain_tip().await;

    let first = jdc.connect_downstream().await;
    first.send(extended_open(1_000.0)).await;
    jdc.accept_upstream_open(hard_upstream_target()).await;
    let first_channel = next_open_success(&first).await;
    assert_eq!(
        jdc.next_update_channel().await,
        (1_000.0, first_channel.target.to_array())
    );

    let second = jdc.connect_downstream().await;
    second.send(extended_open(1_000_000.0)).await;
    let second_channel = next_open_success(&second).await;
    assert!(
        Target::from_le_bytes(second_channel.target.to_array())
            < Target::from_le_bytes(first_channel.target.to_array()),
        "the second downstream must get the harder target for this test to show the hardest one"
    );
    assert_eq!(
        jdc.next_update_channel().await,
        (1_001_000.0, second_channel.target.to_array())
    );

    // An update for the first, unknown channel would reach the Pool before the second one's.
    for channel_id in [second_channel.channel_id + 1, second_channel.channel_id] {
        second
            .send(AnyMessageOwned::Mining(MiningOwned::CloseChannel(
                CloseChannelOwned {
                    channel_id,
                    reason_code: "".try_into().unwrap(),
                },
            )))
            .await;
    }
    assert_eq!(
        jdc.next_update_channel().await,
        (1_000.0, first_channel.target.to_array())
    );

    first.close();
    assert_eq!(
        jdc.next_update_channel().await,
        (0.0, hard_upstream_target())
    );

    jdc.jdc.shutdown().await;
}

// A proxy whose last miner left keeps its channel open at a hashrate of 0 and may accept any
// target. JDC then asks the Pool for no easier target than the last one, also where the upstream
// channel's target is easier. Once that
// channel closes too, the totals are the ones the Pool has, and JDC sends nothing.
#[tokio::test]
async fn jdc_asks_for_no_easier_target_without_hashrate() {
    integration_tests_sv2::start_tracing();
    let jdc = JdcWithMocks::start().await;
    jdc.send_chain_tip().await;

    let proxy = jdc.connect_downstream().await;
    proxy.send(extended_open(1_000_000.0)).await;
    jdc.accept_upstream_open(easy_upstream_target()).await;
    let channel_id = next_open_success(&proxy).await.channel_id;
    let (_, max_target) = jdc.next_update_channel().await;
    assert!(
        Target::from_le_bytes(max_target) < Target::from_le_bytes(easy_upstream_target()),
        "the `max_target` last sent must be the harder one for this test to show it is kept"
    );

    proxy.send(update_channel(channel_id, 0.0)).await;
    assert_eq!(jdc.next_update_channel().await, (0.0, max_target));

    proxy.close();
    assert!(
        jdc.pool
            .assert_message_not_present(0, MESSAGE_TYPE_UPDATE_CHANNEL, ABSENCE_WINDOW)
            .await,
        "the Pool already has these totals"
    );

    jdc.jdc.shutdown().await;
}

// The upstream channel opens with the `max_target` of the downstream that asked first. If that one
// left before the Pool answered, no channel opens, and the Pool is asked for no easier target than
// the one it opened the channel at.
#[tokio::test]
async fn jdc_asks_for_no_easier_target_once_its_only_waiting_downstream_left() {
    integration_tests_sv2::start_tracing();
    let jdc = JdcWithMocks::start().await;
    jdc.send_chain_tip().await;
    let gone = jdc.connect_downstream().await;
    gone.send(extended_open(1_000.0)).await;
    jdc.pool
        .wait_for_message_type(0, MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL)
        .await;

    // Nothing JDC sends shows when it has noticed the downstream is gone, so the test gives it a
    // moment before the Pool answers.
    gone.close();
    tokio::time::sleep(Duration::from_secs(1)).await;
    jdc.accept_upstream_open(hard_upstream_target()).await;

    assert_eq!(
        jdc.next_update_channel().await,
        (0.0, hard_upstream_target())
    );

    jdc.jdc.shutdown().await;
}

// After a rejection the Pool has the previous `max_target`, so JDC asks for the rejected one again
// the next time it looks at its downstream channels, here on a `CloseChannel` that closes nothing.
#[tokio::test]
async fn jdc_asks_again_for_a_max_target_the_pool_rejected() {
    integration_tests_sv2::start_tracing();
    let jdc = JdcWithMocks::start().await;
    jdc.send_chain_tip().await;
    let downstream = jdc.connect_downstream().await;
    downstream.send(extended_open(1_000_000.0)).await;
    jdc.accept_upstream_open(hard_upstream_target()).await;
    let channel_id = next_open_success(&downstream).await.channel_id;
    let update = jdc.next_update_channel().await;

    // The `SetTarget` after the rejection shows JDC has handled it.
    jdc.reject_update_channel().await;
    jdc.set_upstream_target(easy_upstream_target()).await;
    assert_eq!(next_set_target(&downstream).await, easy_upstream_target());
    downstream
        .send(AnyMessageOwned::Mining(MiningOwned::CloseChannel(
            CloseChannelOwned {
                channel_id: channel_id + 1,
                reason_code: "".try_into().unwrap(),
            },
        )))
        .await;

    assert_eq!(jdc.next_update_channel().await, update);

    jdc.jdc.shutdown().await;
}

// An `UpdateChannel` with `nominal_hash_rate`, accepting any target.
fn update_channel(channel_id: u32, nominal_hash_rate: f32) -> AnyMessageOwned {
    AnyMessageOwned::Mining(MiningOwned::UpdateChannel(UpdateChannelOwned {
        channel_id,
        nominal_hash_rate,
        max_target: [0xff; 32].into(),
    }))
}

// An `OpenExtendedMiningChannel` with `nominal_hash_rate`, accepting any target.
fn extended_open(nominal_hash_rate: f32) -> AnyMessageOwned {
    AnyMessageOwned::Mining(MiningOwned::OpenExtendedMiningChannel(
        OpenExtendedMiningChannelOwned {
            request_id: 1,
            user_identity: "mock-downstream".try_into().unwrap(),
            nominal_hash_rate,
            max_target: [0xff; 32].into(),
            min_extranonce_size: 0,
        },
    ))
}

// Within its `max_target`, a miner never works at a target harder than the upstream channel's: a
// Pool that opens the upstream channel, or sets its target, easier than a downstream's vardiff
// target has the downstream work at the Pool's target, and a Pool that sets it harder again
// returns the downstream to its vardiff target. Extended and standard channels alike.
#[tokio::test]
async fn jdc_never_gives_a_downstream_a_target_harder_than_the_upstream_channel() {
    integration_tests_sv2::start_tracing();
    let jdc = JdcWithMocks::start().await;
    jdc.send_chain_tip().await;

    let extended = jdc.connect_downstream().await;
    extended.send(extended_open(1_000_000.0)).await;
    jdc.accept_upstream_open(easy_upstream_target()).await;
    let channel = next_open_success(&extended).await;
    assert_eq!(channel.target.to_array(), easy_upstream_target());
    // The vardiff target, harder than the Pool's, is what JDC asks the Pool for.
    let (_, vardiff_target) = jdc.next_update_channel().await;
    assert!(
        Target::from_le_bytes(vardiff_target) < Target::from_le_bytes(easy_upstream_target()),
        "the downstream's vardiff target must be harder than the Pool's for this test to show the \
         Pool's is used"
    );

    let standard = jdc.connect_downstream().await;
    standard
        .send(AnyMessageOwned::Mining(
            MiningOwned::OpenStandardMiningChannel(OpenStandardMiningChannelOwned {
                request_id: 1,
                user_identity: "mock-downstream".try_into().unwrap(),
                nominal_hash_rate: 1_000_000.0,
                max_target: [0xff; 32].into(),
            }),
        ))
        .await;
    assert_eq!(
        next_standard_open_success(&standard)
            .await
            .target
            .to_array(),
        easy_upstream_target()
    );
    // The same hashrate, so the same vardiff target.
    assert_eq!(
        jdc.next_update_channel().await,
        (2_000_000.0, vardiff_target)
    );

    jdc.set_upstream_target(hard_upstream_target()).await;
    assert_eq!(next_set_target(&extended).await, vardiff_target);
    assert_eq!(next_set_target(&standard).await, vardiff_target);

    jdc.set_upstream_target(easy_upstream_target()).await;
    assert_eq!(next_set_target(&extended).await, easy_upstream_target());
    assert_eq!(next_set_target(&standard).await, easy_upstream_target());

    jdc.jdc.shutdown().await;
}

// JDC follows a `SetTarget` up to the `max_target` the Pool may still be bound by, and falls back
// above it. Here that is the open's `max_target`: the harder one in the `UpdateChannel` after the
// open is still within its grace period.
#[tokio::test]
async fn jdc_falls_back_from_a_pool_setting_a_target_above_the_max_target() {
    integration_tests_sv2::start_tracing();
    let jdc = JdcWithMocks::start().await;
    let (downstream, _) = open_with_max_target(&jdc, bounding_max_target()).await;

    jdc.set_upstream_target(bounding_max_target()).await;
    assert_eq!(next_set_target(&downstream).await, bounding_max_target());
    assert!(
        jdc.next_pool
            .assert_message_not_present(0, MESSAGE_TYPE_SETUP_CONNECTION, ABSENCE_WINDOW)
            .await,
        "a SetTarget at the max_target must not make JDC fall back"
    );

    jdc.set_upstream_target([0xff; 32]).await;
    jdc.wait_for_fallback().await;

    jdc.jdc.shutdown().await;
}

// An `UpdateChannel` with an easier `max_target` lets the Pool set an easier target, until the Pool
// rejects it: then the same `SetTarget` makes JDC fall back.
#[tokio::test]
async fn jdc_takes_back_the_max_target_of_an_update_the_pool_rejects() {
    integration_tests_sv2::start_tracing();
    let jdc = JdcWithMocks::start().await;
    let (downstream, channel_id) = open_with_max_target(&jdc, bounding_max_target()).await;
    // The Pool rejects the open's update too, so the next one is the only one it can reject. The
    // `SetTarget` after it shows JDC has handled the rejection.
    jdc.reject_update_channel().await;
    jdc.set_upstream_target(easy_upstream_target()).await;
    assert_eq!(next_set_target(&downstream).await, easy_upstream_target());

    // The vardiff target of 1 H/s is easier than the open's `max_target`.
    downstream.send(update_channel(channel_id, 1.0)).await;
    let (_, easier_max_target) = jdc.next_update_channel().await;
    assert!(
        Target::from_le_bytes(easier_max_target) > Target::from_le_bytes(bounding_max_target()),
        "JDC must ask for an easier max_target for the Pool to reject one"
    );
    jdc.set_upstream_target(easier_max_target).await;
    assert!(
        jdc.next_pool
            .assert_message_not_present(0, MESSAGE_TYPE_SETUP_CONNECTION, ABSENCE_WINDOW)
            .await,
        "a SetTarget within the max_target JDC last sent must not make it fall back"
    );

    jdc.reject_update_channel().await;
    jdc.set_upstream_target(easier_max_target).await;
    jdc.wait_for_fallback().await;

    jdc.jdc.shutdown().await;
}

// 2^248 - 1, a `max_target` harder than the easiest target.
fn bounding_max_target() -> [u8; 32] {
    let mut max_target = [0xff; 32];
    max_target[31] = 0;
    max_target
}

// Connects a downstream hashing 1 MH/s that opens the first channel with `max_target`, which is
// then also the upstream channel's, and reads the `UpdateChannel` JDC sends for it. Returns the
// downstream and its channel.
async fn open_with_max_target(jdc: &JdcWithMocks, max_target: [u8; 32]) -> (MockClient, u32) {
    jdc.send_chain_tip().await;
    let downstream = jdc.connect_downstream().await;
    downstream
        .send(AnyMessageOwned::Mining(
            MiningOwned::OpenExtendedMiningChannel(OpenExtendedMiningChannelOwned {
                request_id: 1,
                user_identity: "mock-downstream".try_into().unwrap(),
                nominal_hash_rate: 1_000_000.0,
                max_target: max_target.into(),
                min_extranonce_size: 0,
            }),
        ))
        .await;
    jdc.accept_upstream_open(hard_upstream_target()).await;
    let channel_id = next_open_success(&downstream).await.channel_id;
    jdc.next_update_channel().await;
    (downstream, channel_id)
}

// 2^200, a target harder than the vardiff target of any downstream in these tests, so a
// downstream works at its vardiff target.
fn hard_upstream_target() -> [u8; 32] {
    let mut target = [0; 32];
    target[25] = 1;
    target
}

// 2^240, a target easier than the vardiff target of a downstream hashing 1 MH/s.
fn easy_upstream_target() -> [u8; 32] {
    let mut target = [0; 32];
    target[30] = 1;
    target
}

// The target of the next `SetTarget` JDC sends `downstream`.
async fn next_set_target(downstream: &MockClient) -> [u8; 32] {
    downstream
        .wait_for_message_type(MESSAGE_TYPE_SET_TARGET)
        .await;
    loop {
        match downstream.next_message() {
            Some((_, AnyMessageOwned::Mining(MiningOwned::SetTarget(set_target)))) => {
                break set_target.target.to_array();
            }
            Some(_) => continue,
            None => panic!("SetTarget left the queue before it was read"),
        }
    }
}

// The `OpenExtendedMiningChannel.Success` JDC answers `downstream` with.
async fn next_open_success(downstream: &MockClient) -> OpenExtendedMiningChannelSuccessOwned {
    downstream
        .wait_for_message_type(MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS)
        .await;
    loop {
        match downstream.next_message() {
            Some((
                _,
                AnyMessageOwned::Mining(MiningOwned::OpenExtendedMiningChannelSuccess(success)),
            )) => break success,
            Some(_) => continue,
            None => panic!("OpenExtendedMiningChannel.Success left the queue before it was read"),
        }
    }
}

// The `OpenStandardMiningChannel.Success` JDC answers `downstream` with.
async fn next_standard_open_success(
    downstream: &MockClient,
) -> OpenStandardMiningChannelSuccessOwned {
    downstream
        .wait_for_message_type(MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL_SUCCESS)
        .await;
    loop {
        match downstream.next_message() {
            Some((
                _,
                AnyMessageOwned::Mining(MiningOwned::OpenStandardMiningChannelSuccess(success)),
            )) => break success,
            Some(_) => continue,
            None => panic!("OpenStandardMiningChannel.Success left the queue before it was read"),
        }
    }
}

// A channel-open frame whose `nominal_hash_rate` is `nominal_hash_rate`. The request is framed
// with a valid hashrate and then its four hashrate bytes are overwritten: a frame built by hand
// is written out as it is.
fn open_with_hash_rate(request: AnyMessageOwned, nominal_hash_rate: f32) -> SerializedFrame {
    let user_identity_len = match &request {
        AnyMessageOwned::Mining(MiningOwned::OpenExtendedMiningChannel(request)) => {
            request.user_identity.as_bytes().len()
        }
        AnyMessageOwned::Mining(MiningOwned::OpenStandardMiningChannel(request)) => {
            request.user_identity.as_bytes().len()
        }
        _ => panic!("expected a channel open"),
    };

    let frame = OutboundFrame::from_message(request).expect("a valid channel open frames");
    let mut bytes = vec![0; frame.encoded_length()];
    frame
        .encode_into(&mut bytes)
        .expect("a valid channel open encodes");

    // `request_id` and `user_identity` (a length byte plus its bytes) precede
    // `nominal_hash_rate` on the wire.
    let at = SV2_FRAME_HEADER_SIZE + 4 + 1 + user_identity_len;
    bytes[at..at + 4].copy_from_slice(&nominal_hash_rate.to_le_bytes());

    SerializedFrame::from_bytes(bytes.into()).expect("a whole frame")
}

// The `OpenMiningChannel.Error` JDC answers the downstream with. Answering with anything else, or
// not answering at all, fails the test.
async fn next_open_mining_channel_error(downstream: &MockClient) -> OpenMiningChannelErrorOwned {
    downstream
        .wait_for_message_type(MESSAGE_TYPE_OPEN_MINING_CHANNEL_ERROR)
        .await;
    match downstream.next_message() {
        Some((_, AnyMessageOwned::Mining(MiningOwned::OpenMiningChannelError(error)))) => error,
        other => panic!("expected OpenMiningChannel.Error, got {other:?}"),
    }
}

// A first open the channel constructor refuses is answered by JDC itself: the downstream gets its
// `OpenMiningChannel.Error`, the Pool hears nothing, JDC does not fall back, and the next valid
// open still opens the upstream channel.
async fn assert_refused_open_stays_local(jdc: &JdcWithMocks) {
    assert!(
        jdc.pool
            .assert_message_not_present(
                0,
                MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
                ABSENCE_WINDOW,
            )
            .await,
        "an open the channel constructor refuses must not reach the Pool"
    );
    assert!(
        jdc.next_pool
            .assert_message_not_present(0, MESSAGE_TYPE_SETUP_CONNECTION, ABSENCE_WINDOW,)
            .await,
        "an open the channel constructor refuses must not make JDC fall back"
    );
}

// A first open that `binary_sv2` refuses to serialize must not cost JDC the upstream connection.
#[tokio::test]
async fn jdc_refuses_a_first_open_with_an_invalid_hash_rate_without_touching_the_pool() {
    integration_tests_sv2::start_tracing();
    let jdc = JdcWithMocks::start().await;
    jdc.send_chain_tip().await;
    let downstream = MockClient::new(
        jdc.address,
        Some(ClientSetupConnection::new(Protocol::MiningProtocol)),
    )
    .await;
    downstream
        .wait_for_message_type_and_clean_queue(MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS)
        .await;

    downstream
        .send_frame(open_with_hash_rate(
            AnyMessageOwned::Mining(MiningOwned::OpenExtendedMiningChannel(
                OpenExtendedMiningChannelOwned {
                    request_id: 1,
                    user_identity: "mock-downstream".try_into().unwrap(),
                    nominal_hash_rate: 1_000.0,
                    max_target: [0xff; 32].into(),
                    min_extranonce_size: 0,
                },
            )),
            f32::NAN,
        ))
        .await;
    assert_eq!(
        next_open_mining_channel_error(&downstream)
            .await
            .error_code
            .as_str(),
        ERROR_CODE_OPEN_MINING_CHANNEL_INVALID_NOMINAL_HASHRATE
    );
    assert_refused_open_stays_local(&jdc).await;

    // The upstream channel is still JDC's to open: the next valid request opens it.
    downstream
        .send(AnyMessageOwned::Mining(
            MiningOwned::OpenExtendedMiningChannel(OpenExtendedMiningChannelOwned {
                request_id: 1,
                user_identity: "mock-downstream".try_into().unwrap(),
                nominal_hash_rate: 1_000.0,
                max_target: [0xff; 32].into(),
                min_extranonce_size: 0,
            }),
        ))
        .await;
    // JDC asks the Pool for its upstream channel.
    jdc.pool
        .wait_for_message_type(0, MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL)
        .await;
    let request = loop {
        match jdc.pool.next_message(0) {
            Some((_, AnyMessageOwned::Mining(MiningOwned::OpenExtendedMiningChannel(request)))) => {
                break request;
            }
            Some(_) => continue,
            None => panic!("OpenExtendedMiningChannel left the Pool's queue before it was read"),
        }
    };
    jdc.pool
        .send(
            0,
            AnyMessageOwned::Mining(MiningOwned::OpenExtendedMiningChannelSuccess(
                OpenExtendedMiningChannelSuccessOwned {
                    request_id: request.request_id,
                    channel_id: 9,
                    target: request.max_target.clone(),
                    extranonce_size: request.min_extranonce_size,
                    extranonce_prefix: vec![0; 4]
                        .try_into()
                        .expect("extranonce prefix must fit into B032"),
                    group_channel_id: 1,
                },
            )),
        )
        .await;
    downstream
        .wait_for_message_type(MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS)
        .await;
    assert_eq!(
        downstream
            .next_message()
            .map(|(message_type, _)| message_type),
        Some(MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS)
    );

    jdc.jdc.shutdown().await;
}

// A first open the Pool would refuse must not cost JDC the upstream channel either, even though
// the request itself serializes.
#[tokio::test]
async fn jdc_refuses_a_first_open_with_a_zero_max_target_without_touching_the_pool() {
    integration_tests_sv2::start_tracing();
    let jdc = JdcWithMocks::start().await;
    jdc.send_chain_tip().await;
    let downstream = MockClient::new(
        jdc.address,
        Some(ClientSetupConnection::new(Protocol::MiningProtocol)),
    )
    .await;
    downstream
        .wait_for_message_type_and_clean_queue(MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS)
        .await;

    downstream
        .send(AnyMessageOwned::Mining(
            MiningOwned::OpenExtendedMiningChannel(OpenExtendedMiningChannelOwned {
                request_id: 1,
                user_identity: "mock-downstream".try_into().unwrap(),
                nominal_hash_rate: 1_000.0,
                max_target: [0; 32].into(),
                min_extranonce_size: 0,
            }),
        ))
        .await;
    assert_eq!(
        next_open_mining_channel_error(&downstream)
            .await
            .error_code
            .as_str(),
        ERROR_CODE_OPEN_MINING_CHANNEL_MAX_TARGET_OUT_OF_RANGE
    );
    assert_refused_open_stays_local(&jdc).await;

    downstream
        .send(AnyMessageOwned::Mining(
            MiningOwned::OpenExtendedMiningChannel(OpenExtendedMiningChannelOwned {
                request_id: 1,
                user_identity: "mock-downstream".try_into().unwrap(),
                nominal_hash_rate: 1_000.0,
                max_target: [0xff; 32].into(),
                min_extranonce_size: 0,
            }),
        ))
        .await;
    // JDC asks the Pool for its upstream channel.
    jdc.pool
        .wait_for_message_type(0, MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL)
        .await;
    let request = loop {
        match jdc.pool.next_message(0) {
            Some((_, AnyMessageOwned::Mining(MiningOwned::OpenExtendedMiningChannel(request)))) => {
                break request;
            }
            Some(_) => continue,
            None => panic!("OpenExtendedMiningChannel left the Pool's queue before it was read"),
        }
    };
    jdc.pool
        .send(
            0,
            AnyMessageOwned::Mining(MiningOwned::OpenExtendedMiningChannelSuccess(
                OpenExtendedMiningChannelSuccessOwned {
                    request_id: request.request_id,
                    channel_id: 9,
                    target: request.max_target.clone(),
                    extranonce_size: request.min_extranonce_size,
                    extranonce_prefix: vec![0; 4]
                        .try_into()
                        .expect("extranonce prefix must fit into B032"),
                    group_channel_id: 1,
                },
            )),
        )
        .await;
    downstream
        .wait_for_message_type(MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS)
        .await;
    assert_eq!(
        downstream
            .next_message()
            .map(|(message_type, _)| message_type),
        Some(MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS)
    );

    jdc.jdc.shutdown().await;
}

// JDC opens an extended channel upstream for a standard first open, carrying the same
// `nominal_hash_rate`, so an invalid value is refused here too.
#[tokio::test]
async fn jdc_refuses_a_standard_first_open_with_an_invalid_hash_rate_without_touching_the_pool() {
    integration_tests_sv2::start_tracing();
    let jdc = JdcWithMocks::start().await;
    jdc.send_chain_tip().await;
    let downstream = MockClient::new(
        jdc.address,
        Some(ClientSetupConnection::new(Protocol::MiningProtocol)),
    )
    .await;
    downstream
        .wait_for_message_type_and_clean_queue(MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS)
        .await;

    downstream
        .send_frame(open_with_hash_rate(
            AnyMessageOwned::Mining(MiningOwned::OpenStandardMiningChannel(
                OpenStandardMiningChannelOwned {
                    request_id: 1,
                    user_identity: "mock-downstream".try_into().unwrap(),
                    nominal_hash_rate: 1_000.0,
                    max_target: [0xff; 32].into(),
                },
            )),
            -1.0,
        ))
        .await;
    assert_eq!(
        next_open_mining_channel_error(&downstream)
            .await
            .error_code
            .as_str(),
        ERROR_CODE_OPEN_MINING_CHANNEL_INVALID_NOMINAL_HASHRATE
    );
    assert_refused_open_stays_local(&jdc).await;

    downstream
        .send(AnyMessageOwned::Mining(
            MiningOwned::OpenExtendedMiningChannel(OpenExtendedMiningChannelOwned {
                request_id: 1,
                user_identity: "mock-downstream".try_into().unwrap(),
                nominal_hash_rate: 1_000.0,
                max_target: [0xff; 32].into(),
                min_extranonce_size: 0,
            }),
        ))
        .await;
    // JDC asks the Pool for its upstream channel.
    jdc.pool
        .wait_for_message_type(0, MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL)
        .await;
    let request = loop {
        match jdc.pool.next_message(0) {
            Some((_, AnyMessageOwned::Mining(MiningOwned::OpenExtendedMiningChannel(request)))) => {
                break request;
            }
            Some(_) => continue,
            None => panic!("OpenExtendedMiningChannel left the Pool's queue before it was read"),
        }
    };
    jdc.pool
        .send(
            0,
            AnyMessageOwned::Mining(MiningOwned::OpenExtendedMiningChannelSuccess(
                OpenExtendedMiningChannelSuccessOwned {
                    request_id: request.request_id,
                    channel_id: 9,
                    target: request.max_target.clone(),
                    extranonce_size: request.min_extranonce_size,
                    extranonce_prefix: vec![0; 4]
                        .try_into()
                        .expect("extranonce prefix must fit into B032"),
                    group_channel_id: 1,
                },
            )),
        )
        .await;
    downstream
        .wait_for_message_type(MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS)
        .await;
    assert_eq!(
        downstream
            .next_message()
            .map(|(message_type, _)| message_type),
        Some(MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS)
    );

    jdc.jdc.shutdown().await;
}
