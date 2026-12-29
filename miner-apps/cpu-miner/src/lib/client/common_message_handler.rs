//! Common-protocol messages from the mining server. Only the `SetupConnection` reply is
//! expected; it is validated here, and anything else is a protocol violation.

use super::CpuMinerSv2;
use crate::error::CpuMinerSv2Error;
use stratum_apps::{
    stratum_core::{
        common_messages_sv2::{
            ChannelEndpointChangedOwned, MESSAGE_TYPE_CHANNEL_ENDPOINT_CHANGED,
            MESSAGE_TYPE_RECONNECT, ReconnectOwned, SetupConnectionErrorOwned,
            SetupConnectionSuccessOwned,
        },
        handlers_sv2::{HandleCommonMessagesFromServerOwnedAsync, HandlerErrorType},
        parsers_sv2::Tlv,
    },
    utils::types::SUPPORTED_PROTOCOL_VERSION,
};
use tracing::{error, info};

// The `SetupConnection.Success` flag bits a mining server may set (server flags table of the
// Mining Protocol spec) are the two constants below. Stratum defines no names for them yet.

// The mining server accepts no change to the version field.
const REQUIRES_FIXED_VERSION: u32 = 0b01;
// The mining server does not accept the opening of standard channels.
const REQUIRES_EXTENDED_CHANNELS: u32 = 0b10;

impl HandleCommonMessagesFromServerOwnedAsync for CpuMinerSv2 {
    type Error = CpuMinerSv2Error;

    fn get_negotiated_extensions_with_server(
        &self,
        _server_id: Option<usize>,
    ) -> Result<Vec<u16>, Self::Error> {
        Ok(vec![])
    }

    async fn handle_setup_connection_success(
        &mut self,
        _server_id: Option<usize>,
        msg: SetupConnectionSuccessOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        info!("Received SetupConnection.Success: {}", msg);

        if msg.used_version != SUPPORTED_PROTOCOL_VERSION {
            return Err(CpuMinerSv2Error::SetupConnectionMismatch(format!(
                "used_version {} is not the offered version {}",
                msg.used_version, SUPPORTED_PROTOCOL_VERSION
            )));
        }

        let unknown_flags = msg.flags & !(REQUIRES_FIXED_VERSION | REQUIRES_EXTENDED_CHANNELS);
        if unknown_flags != 0 {
            return Err(CpuMinerSv2Error::SetupConnectionMismatch(format!(
                "flags 0x{unknown_flags:08x} are not defined for the Mining Protocol"
            )));
        }

        if msg.flags & REQUIRES_EXTENDED_CHANNELS != 0 && self.config.n_standard_channels > 0 {
            return Err(CpuMinerSv2Error::SetupConnectionMismatch(format!(
                "the mining server requires extended channels, but n_standard_channels is {}",
                self.config.n_standard_channels
            )));
        }

        // REQUIRES_FIXED_VERSION needs no action: this miner never rolls version bits.
        Ok(())
    }

    async fn handle_setup_connection_error(
        &mut self,
        _server_id: Option<usize>,
        msg: SetupConnectionErrorOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        error!("Received SetupConnection.Error: {}", msg);
        Err(CpuMinerSv2Error::SetupConnectionFailed)
    }

    async fn handle_channel_endpoint_changed(
        &mut self,
        _server_id: Option<usize>,
        _msg: ChannelEndpointChangedOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        error!("Received unexpected ChannelEndpointChanged");
        Err(CpuMinerSv2Error::unexpected_message(
            0,
            MESSAGE_TYPE_CHANNEL_ENDPOINT_CHANGED,
        ))
    }

    async fn handle_reconnect(
        &mut self,
        _server_id: Option<usize>,
        _msg: ReconnectOwned,
        _tlv_fields: Option<&[Tlv]>,
    ) -> Result<(), Self::Error> {
        error!("Received unexpected Reconnect");
        Err(CpuMinerSv2Error::unexpected_message(
            0,
            MESSAGE_TYPE_RECONNECT,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CpuMinerSv2Config;
    use tokio_util::sync::CancellationToken;

    fn miner(n_standard_channels: u8) -> CpuMinerSv2 {
        CpuMinerSv2 {
            config: CpuMinerSv2Config {
                server_addr: "127.0.0.1:3333".to_string(),
                auth_pk: "9auqWEzQDVyd2oe1JVGFLMLHZtCo2FFqZwtKA5gd9xbuEu7PH72"
                    .parse()
                    .unwrap(),
                n_extended_channels: 0,
                n_standard_channels,
                user_identity: "user".to_string(),
                device_id: "cpu_miner_sv2".to_string(),
                single_submit: false,
                cpu_usage_percent: 100,
                nominal_hashrate_multiplier: 1.0,
                requires_standard_jobs: false,
                log_file: None,
            },
            nominal_hashrate: 1000.0,
            cancellation_token: CancellationToken::new(),
        }
    }

    async fn setup_success(
        miner: &mut CpuMinerSv2,
        used_version: u16,
        flags: u32,
    ) -> Result<(), CpuMinerSv2Error> {
        miner
            .handle_setup_connection_success(
                None,
                SetupConnectionSuccessOwned {
                    used_version,
                    flags,
                },
                None,
            )
            .await
    }

    #[tokio::test]
    async fn accepts_the_offered_version_without_flags() {
        assert!(
            setup_success(&mut miner(1), SUPPORTED_PROTOCOL_VERSION, 0)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn rejects_a_version_that_was_not_offered() {
        assert!(matches!(
            setup_success(&mut miner(1), SUPPORTED_PROTOCOL_VERSION + 1, 0).await,
            Err(CpuMinerSv2Error::SetupConnectionMismatch(_))
        ));
    }

    #[tokio::test]
    async fn rejects_required_extended_channels_only_when_standard_channels_are_configured() {
        assert!(matches!(
            setup_success(
                &mut miner(1),
                SUPPORTED_PROTOCOL_VERSION,
                REQUIRES_EXTENDED_CHANNELS
            )
            .await,
            Err(CpuMinerSv2Error::SetupConnectionMismatch(_))
        ));
        assert!(
            setup_success(
                &mut miner(0),
                SUPPORTED_PROTOCOL_VERSION,
                REQUIRES_EXTENDED_CHANNELS
            )
            .await
            .is_ok()
        );
    }

    // this client opens one connection straight to the mining server and never negotiates
    // endpoint changes or reconnection, so these server messages end the run
    #[tokio::test]
    async fn channel_endpoint_changed_is_an_unexpected_message() {
        assert!(matches!(
            miner(1)
                .handle_channel_endpoint_changed(
                    None,
                    ChannelEndpointChangedOwned { channel_id: 1 },
                    None
                )
                .await,
            Err(CpuMinerSv2Error::UnexpectedMessage(
                _,
                MESSAGE_TYPE_CHANNEL_ENDPOINT_CHANGED
            ))
        ));
    }

    #[tokio::test]
    async fn reconnect_is_an_unexpected_message() {
        assert!(matches!(
            miner(1)
                .handle_reconnect(
                    None,
                    ReconnectOwned {
                        new_host: "127.0.0.1".to_string().try_into().unwrap(),
                        new_port: 3333,
                    },
                    None,
                )
                .await,
            Err(CpuMinerSv2Error::UnexpectedMessage(
                _,
                MESSAGE_TYPE_RECONNECT
            ))
        ));
    }

    #[tokio::test]
    async fn rejects_flags_the_spec_does_not_define() {
        assert!(matches!(
            setup_success(&mut miner(1), SUPPORTED_PROTOCOL_VERSION, 0b100).await,
            Err(CpuMinerSv2Error::SetupConnectionMismatch(_))
        ));
    }
}
