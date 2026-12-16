use crate::key_utils::Secp256k1PublicKey;
use std::path::PathBuf;

#[cfg(feature = "bitcoin-core-sv2")]
use crate::config_helpers::opt_path_from_toml;

/// Bitcoin network for determining node.sock location
#[derive(Clone, Debug, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BitcoinNetwork {
    Mainnet,
    Testnet4,
    Signet,
    Regtest,
}

impl BitcoinNetwork {
    /// Returns the subdirectory name for this network.
    /// Mainnet uses the root data directory.
    fn subdir(&self) -> Option<&'static str> {
        match self {
            BitcoinNetwork::Mainnet => None,
            BitcoinNetwork::Testnet4 => Some("testnet4"),
            BitcoinNetwork::Signet => Some("signet"),
            BitcoinNetwork::Regtest => Some("regtest"),
        }
    }
}

/// Returns the default Bitcoin Core data directory for the current OS.
fn default_bitcoin_data_dir() -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        dirs::home_dir().map(|h| h.join(".bitcoin"))
    }
    #[cfg(target_os = "macos")]
    {
        dirs::home_dir().map(|h| h.join("Library/Application Support/Bitcoin"))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

/// Resolves the IPC socket path from network and optional data_dir.
/// Constructs path from network + optional data_dir (or OS default).
///
/// Returns `None` if data_dir cannot be determined (neither provided nor OS default available).
pub fn resolve_ipc_socket_path(
    network: &BitcoinNetwork,
    data_dir: Option<PathBuf>,
) -> Option<PathBuf> {
    let base_dir = data_dir.or_else(default_bitcoin_data_dir)?;

    Some(match network.subdir() {
        Some(subdir) => base_dir.join(subdir).join("node.sock"),
        None => base_dir.join("node.sock"),
    })
}

/// Which type of Template Provider will be used,
/// along with the relevant config parameters for each.
#[derive(Clone, Debug, serde::Deserialize)]
pub enum TemplateProviderType {
    Sv2Tp {
        address: String,
        /// The TP's authority public key, which its certificate must verify against.
        public_key: Secp256k1PublicKey,
    },
    /// Connects directly to Bitcoin Core over IPC.
    ///
    /// The node's version is worked out at every connection, so there is no key for it. A `version`
    /// key in a configuration is ignored, like any key no field takes.
    #[cfg(feature = "bitcoin-core-sv2")]
    BitcoinCoreIpc {
        /// Network for determining socket path subdirectory.
        network: BitcoinNetwork,
        /// Custom Bitcoin data directory. Uses OS default if not set.
        #[serde(default, deserialize_with = "opt_path_from_toml")]
        data_dir: Option<PathBuf>,
        /// How much the fees of a new template must exceed those of the last one sent, in
        /// satoshis, for it to be sent while the chain tip stays the same. Defaults to 100.
        #[serde(default = "default_fee_threshold")]
        fee_threshold: u64,
        /// The least time between two templates sent on the same chain tip, in seconds. Defaults
        /// to 5.
        #[serde(default = "default_min_interval")]
        min_interval: u8,
    },
}

/// Default value used by `fee_threshold` of [`TemplateProviderType::BitcoinCoreIpc`] when the
/// config file does not specify one.
#[cfg(feature = "bitcoin-core-sv2")]
pub const DEFAULT_FEE_THRESHOLD: u64 = 100;

#[cfg(feature = "bitcoin-core-sv2")]
fn default_fee_threshold() -> u64 {
    DEFAULT_FEE_THRESHOLD
}

/// Default value used by `min_interval` of [`TemplateProviderType::BitcoinCoreIpc`] when the
/// config file does not specify one.
#[cfg(feature = "bitcoin-core-sv2")]
pub const DEFAULT_MIN_INTERVAL: u8 = 5;

#[cfg(feature = "bitcoin-core-sv2")]
fn default_min_interval() -> u8 {
    DEFAULT_MIN_INTERVAL
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_with_data_dir_mainnet() {
        let result =
            resolve_ipc_socket_path(&BitcoinNetwork::Mainnet, Some(PathBuf::from("/data")));
        assert_eq!(result, Some(PathBuf::from("/data/node.sock")));
    }

    #[test]
    fn network_with_data_dir_regtest() {
        let result =
            resolve_ipc_socket_path(&BitcoinNetwork::Regtest, Some(PathBuf::from("/data")));
        assert_eq!(result, Some(PathBuf::from("/data/regtest/node.sock")));
    }

    #[test]
    fn network_with_data_dir_signet() {
        let result = resolve_ipc_socket_path(&BitcoinNetwork::Signet, Some(PathBuf::from("/data")));
        assert_eq!(result, Some(PathBuf::from("/data/signet/node.sock")));
    }

    #[test]
    fn network_with_data_dir_testnet4() {
        let result =
            resolve_ipc_socket_path(&BitcoinNetwork::Testnet4, Some(PathBuf::from("/data")));
        assert_eq!(result, Some(PathBuf::from("/data/testnet4/node.sock")));
    }

    #[cfg(feature = "bitcoin-core-sv2")]
    #[test]
    fn bitcoin_core_ipc_template_settings_left_out_take_their_defaults() {
        let tp: TemplateProviderType =
            toml::from_str("[BitcoinCoreIpc]\nnetwork = \"regtest\"").unwrap();
        let TemplateProviderType::BitcoinCoreIpc {
            fee_threshold,
            min_interval,
            ..
        } = tp
        else {
            panic!("expected BitcoinCoreIpc, got {tp:?}");
        };
        assert_eq!((fee_threshold, min_interval), (100, 5));
    }

    #[test]
    fn missing_data_dir_uses_os_default() {
        // This test verifies behavior when data_dir is None
        // Result depends on OS - will be Some on Linux/macOS, None on unsupported OS
        let result = resolve_ipc_socket_path(&BitcoinNetwork::Regtest, None);
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        assert!(result.is_some());
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        assert!(result.is_none());
    }
}
