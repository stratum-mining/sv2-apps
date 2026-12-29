// This file contains integration tests for the `CpuMinerSv2` module.
//
// `CpuMinerSv2` is a Stratum V2 mining client that hashes on the CPU.
use cpu_miner_sv2::{client::CpuMinerSv2, config::CpuMinerSv2Config};
use integration_tests_sv2::{
    interceptor::MessageDirection,
    mocks::{MockServer, ServerSetupConnection},
    template_provider::DifficultyLevel,
    utils::get_available_address,
    *,
};
use std::{
    collections::BTreeSet,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use stratum_apps::stratum_core::{
    binary_sv2::Sv2OptionOwned,
    common_messages_sv2::{Protocol, *},
    mining_sv2::*,
    parsers_sv2::{AnyMessageOwned, MiningOwned},
};
use tokio::time::Instant;

// This test starts a Template Provider, a Pool and a Sniffer, and checks that a miner with one
// extended channel opens it and submits a share the Pool accepts. The Sniffer is a proxy between
// the Upstream(Pool) and the Downstream(miner). REQUIRES_STANDARD_JOBS is not declared, so the
// Pool serves the channel with NewExtendedMiningJob.
//
// `pool_standard_channel_receives_share` checks the same exchange for one standard channel.
#[tokio::test]
async fn test_mining_client_one_extended_channel() {
    start_tracing();

    let (_tp, tp_addr) = start_template_provider(None, DifficultyLevel::Low);
    let (_pool, pool_addr, _) = start_pool(sv2_tp_config(tp_addr), vec![], vec![], false, 1).await;
    let (sniffer, sniffer_addr) = start_sniffer("", pool_addr, false, vec![], None);

    // Give sniffer time to initialize
    tokio::time::sleep(Duration::from_millis(200)).await;

    let config = CpuMinerSv2Config {
        n_extended_channels: 1,
        n_standard_channels: 0,
        requires_standard_jobs: false,
        single_submit: false,
        ..cpu_miner_sv2_config(sniffer_addr)
    };

    let client = CpuMinerSv2::new(config).await;
    let mut client_clone = client.clone();
    tokio::spawn(async move {
        client_clone.start().await.unwrap();
    });

    // Wait for client to be ready
    tokio::time::sleep(Duration::from_millis(100)).await;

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
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
        )
        .await;
    sniffer
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS,
        )
        .await;
    sniffer
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB,
        )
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
            MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED,
        )
        .await;
    sniffer
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS,
        )
        .await;
}

// One standard + one extended channel on a single connection. Without REQUIRES_STANDARD_JOBS the
// mining server may serve every channel through the group channel: per-channel jobs at
// channel-open time, then group-addressed NewExtendedMiningJob and SetNewPrevHash for all members.
#[tokio::test]
async fn test_mining_client_mixed_channels() {
    start_tracing();

    let (_tp, tp_addr) = start_template_provider(None, DifficultyLevel::Low);
    let (_pool, pool_addr, _) = start_pool(sv2_tp_config(tp_addr), vec![], vec![], false, 1).await;
    let (sniffer, sniffer_addr) = start_sniffer("", pool_addr, false, vec![], None);

    // Give sniffer time to initialize
    tokio::time::sleep(Duration::from_millis(200)).await;

    let config = CpuMinerSv2Config {
        n_extended_channels: 1,
        requires_standard_jobs: false,
        single_submit: false,
        ..cpu_miner_sv2_config(sniffer_addr)
    };

    let client = CpuMinerSv2::new(config).await;
    let mut client_clone = client.clone();
    tokio::spawn(async move {
        client_clone.start().await.unwrap();
    });

    // Wait for client to be ready
    tokio::time::sleep(Duration::from_millis(100)).await;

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
        .wait_for_message_type(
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
    sniffer
        .wait_for_message_type(MessageDirection::ToDownstream, MESSAGE_TYPE_NEW_MINING_JOB)
        .await;
    sniffer
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB,
        )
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
            MessageDirection::ToUpstream,
            MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED,
        )
        .await;
    sniffer
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS,
        )
        .await;
}

// Two standard channels on one connection: both get opened, and both submit shares.
#[tokio::test]
async fn test_mining_client_two_standard_channels() {
    start_tracing();

    let (_tp, tp_addr) = start_template_provider(None, DifficultyLevel::Low);
    let (_pool, pool_addr, _) = start_pool(sv2_tp_config(tp_addr), vec![], vec![], false, 1).await;
    let (sniffer, sniffer_addr) = start_sniffer("", pool_addr, false, vec![], None);

    // Give sniffer time to initialize
    tokio::time::sleep(Duration::from_millis(200)).await;

    let config = CpuMinerSv2Config {
        n_standard_channels: 2,
        single_submit: false,
        ..cpu_miner_sv2_config(sniffer_addr)
    };

    let client = CpuMinerSv2::new(config).await;
    let mut client_clone = client.clone();
    tokio::spawn(async move {
        client_clone.start().await.unwrap();
    });

    // Wait for client to be ready
    tokio::time::sleep(Duration::from_millis(100)).await;

    sniffer
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL_SUCCESS,
        )
        .await;
    let mut opened_channel_ids = BTreeSet::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while opened_channel_ids.len() < 2 && Instant::now() < deadline {
        match sniffer.next_message_from_upstream() {
            Some((
                _,
                AnyMessageOwned::Mining(MiningOwned::OpenStandardMiningChannelSuccess(success)),
            )) => {
                opened_channel_ids.insert(success.channel_id);
            }
            Some(_) => {}
            None => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
    assert_eq!(
        opened_channel_ids.len(),
        2,
        "both standard channels must be opened"
    );

    sniffer
        .wait_for_message_type(
            MessageDirection::ToUpstream,
            MESSAGE_TYPE_SUBMIT_SHARES_STANDARD,
        )
        .await;
    let mut submitting_channel_ids = BTreeSet::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    while submitting_channel_ids.len() < 2 && Instant::now() < deadline {
        match sniffer.next_message_from_downstream() {
            Some((_, AnyMessageOwned::Mining(MiningOwned::SubmitSharesStandard(share)))) => {
                submitting_channel_ids.insert(share.channel_id);
            }
            Some(_) => {}
            None => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
    assert_eq!(
        submitting_channel_ids, opened_channel_ids,
        "every opened channel must submit shares"
    );

    sniffer
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS,
        )
        .await;
}

// The same for two extended channels.
#[tokio::test]
async fn test_mining_client_two_extended_channels() {
    start_tracing();

    let (_tp, tp_addr) = start_template_provider(None, DifficultyLevel::Low);
    let (_pool, pool_addr, _) = start_pool(sv2_tp_config(tp_addr), vec![], vec![], false, 1).await;
    let (sniffer, sniffer_addr) = start_sniffer("", pool_addr, false, vec![], None);

    // Give sniffer time to initialize
    tokio::time::sleep(Duration::from_millis(200)).await;

    let config = CpuMinerSv2Config {
        n_extended_channels: 2,
        n_standard_channels: 0,
        requires_standard_jobs: false,
        single_submit: false,
        ..cpu_miner_sv2_config(sniffer_addr)
    };

    let client = CpuMinerSv2::new(config).await;
    let mut client_clone = client.clone();
    tokio::spawn(async move {
        client_clone.start().await.unwrap();
    });

    // Wait for client to be ready
    tokio::time::sleep(Duration::from_millis(100)).await;

    sniffer
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS,
        )
        .await;
    let mut opened_channel_ids = BTreeSet::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while opened_channel_ids.len() < 2 && Instant::now() < deadline {
        match sniffer.next_message_from_upstream() {
            Some((
                _,
                AnyMessageOwned::Mining(MiningOwned::OpenExtendedMiningChannelSuccess(success)),
            )) => {
                opened_channel_ids.insert(success.channel_id);
            }
            Some(_) => {}
            None => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
    assert_eq!(
        opened_channel_ids.len(),
        2,
        "both extended channels must be opened"
    );

    sniffer
        .wait_for_message_type(
            MessageDirection::ToUpstream,
            MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED,
        )
        .await;
    let mut submitting_channel_ids = BTreeSet::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    while submitting_channel_ids.len() < 2 && Instant::now() < deadline {
        match sniffer.next_message_from_downstream() {
            Some((_, AnyMessageOwned::Mining(MiningOwned::SubmitSharesExtended(share)))) => {
                submitting_channel_ids.insert(share.channel_id);
            }
            Some(_) => {}
            None => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
    assert_eq!(
        submitting_channel_ids, opened_channel_ids,
        "every opened channel must submit shares"
    );

    sniffer
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS,
        )
        .await;
}

// Standard channels without REQUIRES_STANDARD_JOBS: after the per-channel job sent at open, the
// mining server only announces new work as NewExtendedMiningJob addressed to the group channel, so
// a share referencing such a job proves the miner derives standard jobs from the group broadcast.
#[tokio::test]
async fn test_mining_client_standard_channels_in_group_mode() {
    start_tracing();

    let (_tp, tp_addr) = start_template_provider(None, DifficultyLevel::Low);
    let (_pool, pool_addr, _) = start_pool(sv2_tp_config(tp_addr), vec![], vec![], false, 1).await;
    let (sniffer, sniffer_addr) = start_sniffer("", pool_addr, false, vec![], None);

    // Give sniffer time to initialize
    tokio::time::sleep(Duration::from_millis(200)).await;

    let config = CpuMinerSv2Config {
        n_standard_channels: 2,
        requires_standard_jobs: false,
        single_submit: false,
        ..cpu_miner_sv2_config(sniffer_addr)
    };

    let client = CpuMinerSv2::new(config).await;
    let mut client_clone = client.clone();
    tokio::spawn(async move {
        client_clone.start().await.unwrap();
    });

    // Wait for client to be ready
    tokio::time::sleep(Duration::from_millis(100)).await;

    sniffer
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL_SUCCESS,
        )
        .await;
    let group_channel_id = loop {
        match sniffer.next_message_from_upstream() {
            Some((
                _,
                AnyMessageOwned::Mining(MiningOwned::OpenStandardMiningChannelSuccess(success)),
            )) => break success.group_channel_id,
            Some(_) => {}
            None => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    };

    sniffer
        .wait_for_message_type(
            MessageDirection::ToUpstream,
            MESSAGE_TYPE_SUBMIT_SHARES_STANDARD,
        )
        .await;
    let mut per_channel_job_ids = BTreeSet::new();
    let mut group_job_ids = BTreeSet::new();
    let mut share_from_a_group_job = None;
    let deadline = Instant::now() + Duration::from_secs(15);
    while share_from_a_group_job.is_none() && Instant::now() < deadline {
        // jobs first: a share always follows the announcement of the job it references
        while let Some((_, message)) = sniffer.next_message_from_upstream() {
            match message {
                AnyMessageOwned::Mining(MiningOwned::NewMiningJob(job)) => {
                    per_channel_job_ids.insert(job.job_id);
                }
                AnyMessageOwned::Mining(MiningOwned::NewExtendedMiningJob(job)) => {
                    assert_eq!(
                        job.channel_id, group_channel_id,
                        "extended jobs must be addressed to the group channel"
                    );
                    group_job_ids.insert(job.job_id);
                }
                _ => {}
            }
        }
        match sniffer.next_message_from_downstream() {
            Some((_, AnyMessageOwned::Mining(MiningOwned::SubmitSharesStandard(share)))) => {
                if group_job_ids.contains(&share.job_id)
                    && !per_channel_job_ids.contains(&share.job_id)
                {
                    share_from_a_group_job = Some(share.job_id);
                }
            }
            Some(_) => {}
            None => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
    assert!(
        share_from_a_group_job.is_some(),
        "no share referenced a job announced only through the group channel; \
         group jobs {group_job_ids:?}, per-channel jobs {per_channel_job_ids:?}"
    );

    sniffer
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS,
        )
        .await;
}

// With single_submit the channel submits one share and then stops hashing: after the first
// SubmitSharesStandard nothing else may reach the mining server, even though the server keeps
// sending work.
#[tokio::test]
async fn test_mining_client_single_submit() {
    start_tracing();

    let (_tp, tp_addr) = start_template_provider(None, DifficultyLevel::Low);
    let (_pool, pool_addr, _) = start_pool(sv2_tp_config(tp_addr), vec![], vec![], false, 1).await;
    let (sniffer, sniffer_addr) = start_sniffer("", pool_addr, false, vec![], None);

    // Give sniffer time to initialize
    tokio::time::sleep(Duration::from_millis(200)).await;

    let config = cpu_miner_sv2_config(sniffer_addr);

    let client = CpuMinerSv2::new(config).await;
    let mut client_clone = client.clone();
    tokio::spawn(async move {
        client_clone.start().await.unwrap();
    });

    // Wait for client to be ready
    tokio::time::sleep(Duration::from_millis(100)).await;

    assert!(
        sniffer
            .wait_for_message_type_and_clean_queue(
                MessageDirection::ToUpstream,
                MESSAGE_TYPE_SUBMIT_SHARES_STANDARD,
            )
            .await
    );
    sniffer
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS,
        )
        .await;

    assert!(
        sniffer
            .assert_message_not_present(
                MessageDirection::ToUpstream,
                MESSAGE_TYPE_SUBMIT_SHARES_STANDARD,
                Duration::from_secs(3),
            )
            .await,
        "a second share was submitted although single_submit is set"
    );
}

// The same guarantee against a mining server that never replaces the job: a miner that kept
// hashing after its first share would keep submitting, since the target stays reachable.
#[tokio::test]
async fn test_mining_client_single_submit_with_a_static_job() {
    start_tracing();

    let mock_upstream_addr = get_available_address();
    let mock_upstream = MockServer::new(
        mock_upstream_addr,
        Some(ServerSetupConnection::new([(Protocol::MiningProtocol, 0)])),
    )
    .await;
    let (sniffer, sniffer_addr) = start_sniffer("", mock_upstream_addr, false, vec![], Some(10));

    // Give sniffer time to initialize
    tokio::time::sleep(Duration::from_millis(200)).await;

    let config = cpu_miner_sv2_config(sniffer_addr);

    let client = CpuMinerSv2::new(config).await;
    let mut client_clone = client.clone();
    tokio::spawn(async move {
        client_clone.start().await.unwrap();
    });

    sniffer
        .wait_for_message_type(
            MessageDirection::ToUpstream,
            MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL,
        )
        .await;

    // The channel target is little-endian, so zeroing its top two bytes asks for a hash with 16
    // leading zero bits: about one share per 65536 hashes, a couple per second on a CPU. A
    // [0xff; 32] target would instead make every hash a share and flood the queue this test
    // drains.
    let mut target = [0xff_u8; 32];
    target[30] = 0;
    target[31] = 0;
    mock_upstream
        .send(
            0,
            AnyMessageOwned::Mining(MiningOwned::OpenStandardMiningChannelSuccess(
                OpenStandardMiningChannelSuccessOwned {
                    request_id: 0,
                    channel_id: 2,
                    target: target.into(),
                    extranonce_prefix: vec![0_u8; 8].try_into().unwrap(),
                    group_channel_id: 1,
                },
            )),
        )
        .await;
    mock_upstream
        .send(
            0,
            AnyMessageOwned::Mining(MiningOwned::NewMiningJob(NewMiningJobOwned {
                channel_id: 2,
                job_id: 10,
                ntime_start: Sv2OptionOwned::new(None),
                version: 536870912,
                merkle_root: [0_u8; 32].into(),
            })),
        )
        .await;
    mock_upstream
        .send(
            0,
            AnyMessageOwned::Mining(MiningOwned::SetNewPrevHash(SetNewPrevHashOwned {
                channel_id: 2,
                job_id: 10,
                prev_hash: [0_u8; 32].into(),
                ntime_start: 1745596970,
                nbits: 453040064,
            })),
        )
        .await;

    assert!(
        sniffer
            .wait_for_message_type_and_clean_queue(
                MessageDirection::ToUpstream,
                MESSAGE_TYPE_SUBMIT_SHARES_STANDARD,
            )
            .await
    );
    assert!(
        sniffer
            .assert_message_not_present(
                MessageDirection::ToUpstream,
                MESSAGE_TYPE_SUBMIT_SHARES_STANDARD,
                Duration::from_secs(3),
            )
            .await,
        "a second share was submitted although single_submit is set"
    );
}

// Every channel advertises the measured hashrate times nominal_hashrate_multiplier, split evenly
// across the channels. A mock mining server is enough: only the open requests matter.
#[tokio::test]
async fn test_mining_client_nominal_hashrate_multiplier() {
    start_tracing();

    let mock_upstream_addr = get_available_address();
    let _mock_upstream = MockServer::new(
        mock_upstream_addr,
        Some(ServerSetupConnection::new([(Protocol::MiningProtocol, 0)])),
    )
    .await;
    let (sniffer, sniffer_addr) = start_sniffer("", mock_upstream_addr, false, vec![], Some(10));

    // Give sniffer time to initialize
    tokio::time::sleep(Duration::from_millis(200)).await;

    let config = CpuMinerSv2Config {
        n_standard_channels: 2,
        single_submit: false,
        nominal_hashrate_multiplier: 2.5,
        ..cpu_miner_sv2_config(sniffer_addr)
    };

    let client = CpuMinerSv2::new(config).await;
    let expected_per_channel = client.nominal_hashrate() * 2.5 / 2.0;
    let mut client_clone = client.clone();
    tokio::spawn(async move {
        client_clone.start().await.unwrap();
    });

    sniffer
        .wait_for_message_type(
            MessageDirection::ToUpstream,
            MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL,
        )
        .await;
    let mut advertised = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while advertised.len() < 2 && Instant::now() < deadline {
        match sniffer.next_message_from_downstream() {
            Some((_, AnyMessageOwned::Mining(MiningOwned::OpenStandardMiningChannel(open)))) => {
                advertised.push(open.nominal_hash_rate);
            }
            Some(_) => {}
            None => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }

    assert_eq!(advertised.len(), 2, "both channels must be requested");
    for nominal_hash_rate in advertised {
        let relative_error =
            ((nominal_hash_rate - expected_per_channel) / expected_per_channel).abs();
        assert!(
            relative_error < 1e-4,
            "advertised {nominal_hash_rate} H/s, expected {expected_per_channel} H/s"
        );
    }
}

// shutdown() on any clone stops a running miner, and start() then returns Ok.
#[tokio::test]
async fn test_mining_client_shutdown_returns_ok() {
    start_tracing();

    let (_tp, tp_addr) = start_template_provider(None, DifficultyLevel::Low);
    let (_pool, pool_addr, _) = start_pool(sv2_tp_config(tp_addr), vec![], vec![], false, 1).await;
    let (sniffer, sniffer_addr) = start_sniffer("", pool_addr, false, vec![], None);

    // Give sniffer time to initialize
    tokio::time::sleep(Duration::from_millis(200)).await;

    let config = CpuMinerSv2Config {
        single_submit: false,
        ..cpu_miner_sv2_config(sniffer_addr)
    };

    let mut client = CpuMinerSv2::new(config).await;
    let mut client_clone = client.clone();
    let run = tokio::spawn(async move { client_clone.start().await });

    sniffer
        .wait_for_message_type(
            MessageDirection::ToDownstream,
            MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS,
        )
        .await;

    client.shutdown().await;

    let result = tokio::time::timeout(Duration::from_secs(5), run)
        .await
        .expect("start() must return once shutdown() was called")
        .expect("the miner task must not panic");
    assert!(result.is_ok(), "start() returned {result:?}");
}

// A block header timestamp claims when the header was built. A job's ntime_start is only a lower
// bound on it, and it can be much older than the job: every job on one chain tip may carry the
// ntime_start of the SetNewPrevHash that announced the tip. Mining a job whose ntime_start is an
// hour old must therefore produce timestamps that follow the clock, and keep following it as
// seconds pass.
#[tokio::test]
async fn test_mining_client_ntime_follows_the_wall_clock() {
    start_tracing();

    let mock_upstream_addr = get_available_address();
    let mock_upstream = MockServer::new(
        mock_upstream_addr,
        Some(ServerSetupConnection::new([(Protocol::MiningProtocol, 0)])),
    )
    .await;
    let (sniffer, sniffer_addr) = start_sniffer("", mock_upstream_addr, false, vec![], Some(10));

    // Give sniffer time to initialize
    tokio::time::sleep(Duration::from_millis(200)).await;

    let config = CpuMinerSv2Config {
        single_submit: false,
        ..cpu_miner_sv2_config(sniffer_addr)
    };

    let client = CpuMinerSv2::new(config).await;
    let mut client_clone = client.clone();
    tokio::spawn(async move {
        client_clone.start().await.unwrap();
    });

    sniffer
        .wait_for_message_type(
            MessageDirection::ToUpstream,
            MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL,
        )
        .await;

    // about one share per 4096 hashes, a few dozen per second, so the window below spans
    // several timestamps
    let mut target = [0xff_u8; 32];
    target[30] = 0x0f;
    target[31] = 0;
    mock_upstream
        .send(
            0,
            AnyMessageOwned::Mining(MiningOwned::OpenStandardMiningChannelSuccess(
                OpenStandardMiningChannelSuccessOwned {
                    request_id: 0,
                    channel_id: 2,
                    target: target.into(),
                    extranonce_prefix: vec![0_u8; 8].try_into().unwrap(),
                    group_channel_id: 1,
                },
            )),
        )
        .await;
    mock_upstream
        .send(
            0,
            AnyMessageOwned::Mining(MiningOwned::NewMiningJob(NewMiningJobOwned {
                channel_id: 2,
                job_id: 10,
                ntime_start: Sv2OptionOwned::new(None),
                version: 536870912,
                merkle_root: [0_u8; 32].into(),
            })),
        )
        .await;

    // the miner shares this process's clock, so no share may be timestamped before this
    // instant or after the one taken once the shares are collected
    let unix_time_before_activation = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as u32;
    let job_ntime_start = unix_time_before_activation - 3600;
    mock_upstream
        .send(
            0,
            AnyMessageOwned::Mining(MiningOwned::SetNewPrevHash(SetNewPrevHashOwned {
                channel_id: 2,
                job_id: 10,
                prev_hash: [0_u8; 32].into(),
                ntime_start: job_ntime_start,
                nbits: 453040064,
            })),
        )
        .await;

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut ntimes = Vec::new();
    while Instant::now() < deadline {
        match sniffer.next_message_from_downstream() {
            Some((_, AnyMessageOwned::Mining(MiningOwned::SubmitSharesStandard(share)))) => {
                ntimes.push(share.ntime);
            }
            Some(_) => {}
            None => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
    let unix_time_after_collection = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as u32;

    assert!(!ntimes.is_empty(), "no share was submitted");
    assert!(
        ntimes
            .iter()
            .all(|&ntime| ntime >= unix_time_before_activation),
        "a share is timestamped before {unix_time_before_activation}, when its job was activated: {ntimes:?}"
    );
    assert!(
        ntimes
            .iter()
            .all(|&ntime| ntime <= unix_time_after_collection),
        "ntime ran ahead of the clock, which read {unix_time_after_collection}: {ntimes:?}"
    );
    assert!(
        ntimes
            .iter()
            .any(|&ntime| ntime > unix_time_before_activation),
        "ntime never advanced although seconds passed: {ntimes:?}"
    );
}
