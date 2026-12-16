use crate::{
    mocks::{ClientSetupConnection, MockClient, MockServer, ServerSetupConnection},
    start_jdc_with_user_identities, sv2_tp_config,
    utils::get_available_address,
};
use jd_client_sv2::JobDeclaratorClient;
use std::net::SocketAddr;
use stratum_apps::stratum_core::{
    common_messages_sv2::{
        MESSAGE_TYPE_SETUP_CONNECTION, MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS, Protocol,
    },
    mining_sv2::{
        ERROR_CODE_UPDATE_CHANNEL_MAX_TARGET_OUT_OF_RANGE,
        MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL, MESSAGE_TYPE_UPDATE_CHANNEL,
        OpenExtendedMiningChannelSuccessOwned, SetTargetOwned, UpdateChannelErrorOwned,
    },
    parsers_sv2::{AnyMessageOwned, MiningOwned, TemplateDistributionOwned},
    template_distribution_sv2::{NewTemplateOwned, SetNewPrevHashOwned},
};

/// A JDC whose Template Provider, Pool and JDS are mocks, so a test decides what every peer sends
/// and observes what JDC sends them: it sends from, and reads, the `tp`, `pool` and `next_pool`
/// mocks. A second Pool/JDS pair is configured after the first, so
/// a fallback from the first shows as JDC setting up the second.
pub struct JdcWithMocks {
    pub jdc: JobDeclaratorClient,
    pub address: SocketAddr,
    /// The Template Provider. JDC's connection to it is connection `0`.
    pub tp: MockServer,
    /// The Pool of the first pair. JDC's connection to it is connection `0`.
    pub pool: MockServer,
    /// The Pool of the second pair, which JDC only connects to when it falls back from the first.
    pub next_pool: MockServer,
    // The JDS of each pair: nothing reads them, they are held so they stay up with the rest.
    _jds: MockServer,
    _next_jds: MockServer,
}

impl JdcWithMocks {
    /// Starts JDC with its mocked peers.
    pub async fn start() -> Self {
        Self::start_with_signature("JDC").await
    }

    /// Starts JDC with its mocked peers and `jdc_signature` as the miner tag of its coinbases.
    pub async fn start_with_signature(jdc_signature: &str) -> Self {
        let server = |protocol| async move {
            let address = get_available_address();
            let server =
                MockServer::new(address, Some(ServerSetupConnection::new([(protocol, 0)]))).await;
            (server, address)
        };
        let (tp, tp_address) = server(Protocol::TemplateDistributionProtocol).await;
        let (pool, pool_address) = server(Protocol::MiningProtocol).await;
        let (jds, jds_address) = server(Protocol::JobDeclarationProtocol).await;
        let (next_pool, next_pool_address) = server(Protocol::MiningProtocol).await;
        let (next_jds, next_jds_address) = server(Protocol::JobDeclarationProtocol).await;

        let (jdc, address, _) = start_jdc_with_user_identities(
            &[
                (pool_address, jds_address, "IT_TEST".to_string()),
                (next_pool_address, next_jds_address, "IT_TEST".to_string()),
            ],
            sv2_tp_config(tp_address),
            vec![],
            vec![],
            vec![],
            vec![],
            false,
            None,
            jdc_signature,
            None,
        );

        Self {
            jdc,
            address,
            tp,
            pool,
            next_pool,
            _jds: jds,
            _next_jds: next_jds,
        }
    }

    /// Has the Template Provider send future template 1 and the prevhash activating it, the chain
    /// tip JDC needs before it accepts downstreams.
    pub async fn send_chain_tip(&self) {
        self.tp
            .send(
                0,
                AnyMessageOwned::TemplateDistribution(TemplateDistributionOwned::NewTemplate(
                    NewTemplateOwned {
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
                            0, 0, 0, 0, 0, 0, 0, 0, 38, 106, 36, 170, 33, 169, 237, 226, 246, 28,
                            63, 113, 209, 222, 253, 63, 169, 153, 223, 163, 105, 83, 117, 92, 105,
                            6, 137, 121, 153, 98, 180, 139, 235, 216, 54, 151, 78, 140, 249,
                        ]
                        .try_into()
                        .expect("coinbase outputs must fit into B064K"),
                        coinbase_tx_locktime: 0,
                        merkle_path: vec![].try_into().expect("empty merkle path must be valid"),
                    },
                )),
            )
            .await;
        self.tp
            .send(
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
    }

    /// Answers the `OpenExtendedMiningChannel` JDC sends the Pool by opening channel 9 at `target`.
    pub async fn accept_upstream_open(&self, target: [u8; 32]) {
        self.pool
            .wait_for_message_type(0, MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL)
            .await;
        let request = loop {
            match self.pool.next_message(0) {
                Some((
                    _,
                    AnyMessageOwned::Mining(MiningOwned::OpenExtendedMiningChannel(request)),
                )) => {
                    break request;
                }
                Some(_) => continue,
                None => {
                    panic!("OpenExtendedMiningChannel left the Pool's queue before it was read")
                }
            }
        };
        self.pool
            .send(
                0,
                AnyMessageOwned::Mining(MiningOwned::OpenExtendedMiningChannelSuccess(
                    OpenExtendedMiningChannelSuccessOwned {
                        request_id: request.request_id,
                        channel_id: 9,
                        target: target.into(),
                        extranonce_size: request.min_extranonce_size,
                        extranonce_prefix: vec![0; 4]
                            .try_into()
                            .expect("extranonce prefix must fit into B032"),
                        group_channel_id: 1,
                    },
                )),
            )
            .await;
    }

    /// The next `UpdateChannel` JDC sends the Pool for channel 9, as its nominal hashrate and
    /// `max_target`.
    pub async fn next_update_channel(&self) -> (f32, [u8; 32]) {
        self.pool
            .wait_for_message_type(0, MESSAGE_TYPE_UPDATE_CHANNEL)
            .await;
        loop {
            match self.pool.next_message(0) {
                Some((_, AnyMessageOwned::Mining(MiningOwned::UpdateChannel(update)))) => {
                    assert_eq!(update.channel_id, 9);
                    break (update.nominal_hash_rate, update.max_target.to_array());
                }
                Some(_) => continue,
                None => panic!("UpdateChannel left the Pool's queue before it was read"),
            }
        }
    }

    /// Has the Pool set the target of channel 9 to `target`.
    pub async fn set_upstream_target(&self, target: [u8; 32]) {
        self.pool
            .send(
                0,
                AnyMessageOwned::Mining(MiningOwned::SetTarget(SetTargetOwned {
                    channel_id: 9,
                    target: target.into(),
                })),
            )
            .await;
    }

    /// Has the Pool reject an `UpdateChannel` for channel 9.
    pub async fn reject_update_channel(&self) {
        self.pool
            .send(
                0,
                AnyMessageOwned::Mining(MiningOwned::UpdateChannelError(UpdateChannelErrorOwned {
                    channel_id: 9,
                    error_code: ERROR_CODE_UPDATE_CHANNEL_MAX_TARGET_OUT_OF_RANGE
                        .try_into()
                        .unwrap(),
                })),
            )
            .await;
    }

    /// Waits for JDC to fall back from the first Pool/JDS pair and set up the next Pool.
    pub async fn wait_for_fallback(&self) {
        self.next_pool
            .wait_for_message_type(0, MESSAGE_TYPE_SETUP_CONNECTION)
            .await;
    }

    /// Connects a mock downstream to JDC, and returns it once JDC has accepted it. JDC accepts
    /// downstreams only once it holds a future template and a prevhash, so this also shows the
    /// chain tip has been handled.
    pub async fn connect_downstream(&self) -> MockClient {
        let downstream = MockClient::new(
            self.address,
            Some(ClientSetupConnection::new(Protocol::MiningProtocol)),
        )
        .await;
        downstream
            .wait_for_message_type(MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS)
            .await;
        downstream
    }
}
