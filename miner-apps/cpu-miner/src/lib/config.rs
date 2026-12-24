//! Runtime configuration. The binary loads it from TOML with `CPU_MINER__*` environment
//! overrides; library users build it directly. The example under `config-examples/` documents each
//! field.

use crate::error::CpuMinerSv2Error;
use serde::Deserialize;
use std::path::PathBuf;
use stratum_apps::{config_helpers::opt_path_from_toml, key_utils::Secp256k1PublicKey};

/// One run's configuration; see the example under `config-examples/` for the meaning of each field.
#[derive(Clone, Deserialize)]
pub struct CpuMinerSv2Config {
    pub server_addr: String,
    pub auth_pk: Secp256k1PublicKey,
    pub n_extended_channels: u8,
    pub n_standard_channels: u8,
    pub user_identity: String,
    pub device_id: String,
    pub single_submit: bool,
    pub cpu_usage_percent: u64,
    pub nominal_hashrate_multiplier: f32,
    #[serde(default)]
    pub requires_standard_jobs: bool,
    #[serde(default, deserialize_with = "opt_path_from_toml")]
    pub log_file: Option<PathBuf>,
}

impl CpuMinerSv2Config {
    /// Splits `server_addr` into its host and port. The host may be a DNS name, an IPv4
    /// address, or a bracketed IPv6 address; the brackets are stripped from the result.
    pub fn server_host_and_port(&self) -> Result<(&str, u16), CpuMinerSv2Error> {
        let (host, port) =
            self.server_addr
                .rsplit_once(':')
                .ok_or(CpuMinerSv2Error::InvalidConfig(
                    "server_addr must be in host:port form",
                ))?;
        let port = port.parse().map_err(|_| {
            CpuMinerSv2Error::InvalidConfig("server_addr port must be a number between 0 and 65535")
        })?;
        Ok((host.trim_start_matches('[').trim_end_matches(']'), port))
    }

    /// Checks the invariants the rest of the miner relies on, such as the Str0255 fields
    /// fitting their SV2 wire type.
    pub fn validate(&self) -> Result<(), CpuMinerSv2Error> {
        let (host, _) = self.server_host_and_port()?;
        if host.is_empty() || !fits_str0255(host) {
            return Err(CpuMinerSv2Error::InvalidConfig(
                "server_addr host must be between 1 and 255 printable ASCII characters",
            ));
        }

        if self.nominal_hashrate_multiplier <= 0.0 {
            return Err(CpuMinerSv2Error::InvalidConfig(
                "nominal_hashrate_multiplier must be greater than 0.0",
            ));
        }

        if self.cpu_usage_percent == 0 || self.cpu_usage_percent > 100 {
            return Err(CpuMinerSv2Error::InvalidConfig(
                "cpu_usage_percent must be between 1 and 100",
            ));
        }

        if self.n_standard_channels == 0 && self.n_extended_channels == 0 {
            return Err(CpuMinerSv2Error::InvalidConfig(
                "n_standard_channels and n_extended_channels cannot both be 0",
            ));
        }

        if self.requires_standard_jobs && self.n_extended_channels > 0 {
            return Err(CpuMinerSv2Error::InvalidConfig(
                "n_extended_channels must be 0 when requires_standard_jobs is true",
            ));
        }

        if !fits_str0255(&self.user_identity) {
            return Err(CpuMinerSv2Error::InvalidConfig(
                "user_identity must be at most 255 printable ASCII characters",
            ));
        }

        if !fits_str0255(&self.device_id) {
            return Err(CpuMinerSv2Error::InvalidConfig(
                "device_id must be at most 255 printable ASCII characters",
            ));
        }

        Ok(())
    }
}

// Whether `value` can be sent as a STR0_255: at most 255 printable ASCII characters (`0x20` to
// `0x7E`).
fn fits_str0255(value: &str) -> bool {
    value.len() <= 255 && value.bytes().all(|byte| matches!(byte, 0x20..=0x7E))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_config() -> CpuMinerSv2Config {
        CpuMinerSv2Config {
            server_addr: "127.0.0.1:3333".to_string(),
            auth_pk: "9auqWEzQDVyd2oe1JVGFLMLHZtCo2FFqZwtKA5gd9xbuEu7PH72"
                .parse()
                .unwrap(),
            n_extended_channels: 1,
            n_standard_channels: 1,
            user_identity: "user".to_string(),
            device_id: "cpu_miner_sv2".to_string(),
            single_submit: false,
            cpu_usage_percent: 100,
            nominal_hashrate_multiplier: 1.0,
            requires_standard_jobs: false,
            log_file: None,
        }
    }

    #[test]
    fn accepts_valid_config() {
        assert!(valid_config().validate().is_ok());
    }

    #[test]
    fn splits_server_addr_into_host_and_port() {
        for (server_addr, host, port) in [
            ("127.0.0.1:3333", "127.0.0.1", 3333),
            ("mining-server.example:3333", "mining-server.example", 3333),
            ("[::1]:3333", "::1", 3333),
        ] {
            let config = CpuMinerSv2Config {
                server_addr: server_addr.to_string(),
                ..valid_config()
            };
            assert_eq!(config.server_host_and_port().unwrap(), (host, port));
        }
    }

    #[test]
    fn rejects_a_server_addr_without_a_usable_port() {
        for server_addr in [
            "mining-server.example",
            "mining-server.example:",
            "mining-server.example:pool",
            "mining-server.example:70000",
        ] {
            let config = CpuMinerSv2Config {
                server_addr: server_addr.to_string(),
                ..valid_config()
            };
            assert!(
                matches!(
                    config.validate(),
                    Err(CpuMinerSv2Error::InvalidConfig(msg)) if msg.contains("server_addr")
                ),
                "{server_addr} was accepted"
            );
        }
    }

    #[test]
    fn rejects_a_host_that_cannot_fit_a_str0255() {
        for server_addr in [":3333".to_string(), format!("{}:3333", "x".repeat(256))] {
            let config = CpuMinerSv2Config {
                server_addr: server_addr.clone(),
                ..valid_config()
            };
            assert!(
                matches!(
                    config.validate(),
                    Err(CpuMinerSv2Error::InvalidConfig(msg)) if msg.contains("server_addr host")
                ),
                "{server_addr} was accepted"
            );
        }
    }

    #[test]
    fn rejects_user_identity_over_255_bytes() {
        let config = CpuMinerSv2Config {
            user_identity: "x".repeat(256),
            ..valid_config()
        };
        assert!(matches!(
            config.validate(),
            Err(CpuMinerSv2Error::InvalidConfig(msg)) if msg.contains("user_identity")
        ));
    }

    #[test]
    fn rejects_str0255_fields_with_characters_other_than_printable_ascii() {
        for not_printable in ["w\u{f6}rker", "w\trker", "w\u{7f}rker"] {
            for (config, field) in [
                (
                    CpuMinerSv2Config {
                        server_addr: format!("{not_printable}:3333"),
                        ..valid_config()
                    },
                    "server_addr host",
                ),
                (
                    CpuMinerSv2Config {
                        user_identity: not_printable.to_string(),
                        ..valid_config()
                    },
                    "user_identity",
                ),
                (
                    CpuMinerSv2Config {
                        device_id: not_printable.to_string(),
                        ..valid_config()
                    },
                    "device_id",
                ),
            ] {
                assert!(
                    matches!(
                        config.validate(),
                        Err(CpuMinerSv2Error::InvalidConfig(msg)) if msg.contains(field)
                    ),
                    "{field} accepted {not_printable:?}"
                );
            }
        }
    }

    #[test]
    fn rejects_a_config_that_opens_no_channels() {
        let config = CpuMinerSv2Config {
            n_standard_channels: 0,
            n_extended_channels: 0,
            ..valid_config()
        };
        assert!(matches!(
            config.validate(),
            Err(CpuMinerSv2Error::InvalidConfig(msg)) if msg.contains("cannot both be 0")
        ));
    }

    #[test]
    fn rejects_extended_channels_when_standard_jobs_are_required() {
        let config = CpuMinerSv2Config {
            requires_standard_jobs: true,
            n_extended_channels: 1,
            ..valid_config()
        };
        assert!(matches!(
            config.validate(),
            Err(CpuMinerSv2Error::InvalidConfig(msg)) if msg.contains("requires_standard_jobs")
        ));
    }
}
