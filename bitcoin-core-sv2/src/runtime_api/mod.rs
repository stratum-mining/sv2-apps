//! Version-agnostic API for Bitcoin Core IPC integrations.

pub mod job_declaration_protocol;
pub mod template_distribution_protocol;

use std::{fmt, path::PathBuf};

pub use crate::unix_capnp::version::detect_version;

/// Supported Bitcoin Core IPC schema families.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BitcoinCoreVersion {
    V30X,
    V31X,
    V32X,
}

impl BitcoinCoreVersion {
    pub const fn as_major(self) -> u8 {
        match self {
            Self::V30X => 30,
            Self::V31X => 31,
            Self::V32X => 32,
        }
    }
}

impl TryFrom<u8> for BitcoinCoreVersion {
    type Error = u8;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            30 => Ok(Self::V30X),
            31 => Ok(Self::V31X),
            32 => Ok(Self::V32X),
            _ => Err(value),
        }
    }
}

/// Protocol family associated with a Bitcoin Core Sv2 runtime initialization error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BitcoinCoreSv2Protocol {
    TDP,
    JDP,
}

impl BitcoinCoreSv2Protocol {
    const fn as_str(self) -> &'static str {
        match self {
            Self::TDP => "TDP",
            Self::JDP => "JDP",
        }
    }
}

/// Why a runtime constructor returned without a runtime.
///
/// This is reported by [`job_declaration_protocol::new`], [`template_distribution_protocol::new`]
/// and [`detect_version`] only. Once a runtime exists there is nothing left to
/// report this way: cancelling it ends `run()`, which returns nothing.
#[derive(Debug)]
pub enum BitcoinCoreSv2Error {
    /// The cancellation token the caller passed in fired during construction, so no runtime was
    /// built. It covers a token already cancelled when the constructor was called as much as one
    /// that fires partway through bootstrap.
    ///
    /// This is the expected outcome of shutting down while starting up, not a failure: the caller
    /// asked for it. Callers tell it apart with [`BitcoinCoreSv2Error::is_cancelled`], so a clean
    /// shutdown is not reported as an unreachable node.
    Cancelled {
        version: BitcoinCoreVersion,
        protocol: BitcoinCoreSv2Protocol,
    },
    /// Initialization failed. `details` describes the version-specific cause, for logging.
    Initialization {
        version: BitcoinCoreVersion,
        protocol: BitcoinCoreSv2Protocol,
        details: String,
    },
    /// The cancellation token the caller passed in fired while the node's version was being
    /// worked out. Like [`BitcoinCoreSv2Error::Cancelled`], it is not a failure.
    VersionDetectionCancelled,
    /// Connecting to the socket path failed, with the cause. A node that is not running, or not
    /// listening for IPC, shows up here.
    ///
    /// `sv2-ui` recognises this failure by the variant's name in the applications' logs.
    CannotConnectToUnixSocket(PathBuf, String),
    /// The node's version could not be worked out. `details` describes the cause, for logging.
    VersionDetection { details: String },
    /// The node runs a Bitcoin Core major version this crate has no backend for.
    UnsupportedVersion { major: u64 },
}

impl BitcoinCoreSv2Error {
    /// Whether construction stopped because the caller's cancellation token fired.
    pub fn is_cancelled(&self) -> bool {
        matches!(
            self,
            Self::Cancelled { .. } | Self::VersionDetectionCancelled
        )
    }

    pub(crate) fn initialization<E>(
        version: BitcoinCoreVersion,
        protocol: BitcoinCoreSv2Protocol,
        error: E,
    ) -> Self
    where
        E: fmt::Debug,
    {
        Self::Initialization {
            version,
            protocol,
            details: format!("{error:?}"),
        }
    }
}

impl fmt::Display for BitcoinCoreSv2Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled { version, protocol } => write!(
                f,
                "bitcoin_core_sv2 {} for v{} bootstrap gave way to cancellation",
                protocol.as_str(),
                version.as_major()
            ),
            Self::Initialization {
                version,
                protocol,
                details,
            } => write!(
                f,
                "failed to initialize bitcoin_core_sv2 {} for v{}: {}",
                protocol.as_str(),
                version.as_major(),
                details
            ),
            Self::VersionDetectionCancelled => {
                write!(f, "Bitcoin Core version detection gave way to cancellation")
            }
            Self::CannotConnectToUnixSocket(path, cause) => write!(
                f,
                "cannot connect to the Bitcoin Core IPC socket at {}: {cause}",
                path.display()
            ),
            Self::VersionDetection { details } => {
                write!(f, "failed to detect the Bitcoin Core version: {details}")
            }
            Self::UnsupportedVersion { major } => {
                write!(f, "Bitcoin Core v{major} is not supported")
            }
        }
    }
}

impl std::error::Error for BitcoinCoreSv2Error {}

#[cfg(test)]
mod tests {
    use super::BitcoinCoreVersion;

    #[test]
    fn only_majors_with_a_backend_are_a_version() {
        assert_eq!(
            BitcoinCoreVersion::try_from(30),
            Ok(BitcoinCoreVersion::V30X)
        );
        assert_eq!(
            BitcoinCoreVersion::try_from(31),
            Ok(BitcoinCoreVersion::V31X)
        );
        assert_eq!(
            BitcoinCoreVersion::try_from(32),
            Ok(BitcoinCoreVersion::V32X)
        );
        assert_eq!(BitcoinCoreVersion::try_from(29), Err(29));
        assert_eq!(BitcoinCoreVersion::try_from(33), Err(33));
    }
}
