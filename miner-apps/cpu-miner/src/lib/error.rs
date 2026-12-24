//! Error type shared by every part of the Sv2 CPU Miner.
//!
//! One flat enum with a variant per failure source, `From` impls so `?` works at every call
//! site, and a `HandlerErrorType` impl so the `handlers_sv2` traits can use it directly. This is
//! the same shape the other miner apps use for their error kinds.

use std::{fmt, sync::PoisonError};
use stratum_apps::{
    config_helpers::ConfigError,
    network_helpers,
    stratum_core::{
        channels_sv2::client::error::{ExtendedChannelError, StandardChannelError},
        handlers_sv2::HandlerErrorType,
        parsers_sv2::ParserError,
    },
    utils::types::{ExtensionType, MessageType},
};

/// Every way a run can fail.
#[derive(Debug)]
pub enum CpuMinerSv2Error {
    /// Errors on bad `TcpStream` connection.
    Io(std::io::Error),
    /// Errors loading the config from file or environment.
    BadConfigDeserialize(ConfigError),
    /// Config values that deserialize but fail validation.
    InvalidConfig(&'static str),
    /// Error from the network helpers library.
    NetworkHelpers(network_helpers::Error),
    /// Channel sender error.
    ChannelErrorSender,
    /// Channel receiver error.
    ChannelErrorReceiver(async_channel::RecvError),
    /// Error from the message parser.
    Parser(ParserError),
    /// Received an unexpected message type.
    UnexpectedMessage(ExtensionType, MessageType),
    /// Server rejected SetupConnection.
    SetupConnectionFailed,
    /// The mining server sent a message that the connection's REQUIRES_STANDARD_JOBS flag
    /// forbids; the payload names the message.
    StandardJobsOnly(&'static str),
    /// The mining server accepted the connection with parameters this miner cannot honour.
    SetupConnectionMismatch(String),
    /// A task panicked while holding a channel lock, leaving that channel's state unusable.
    PoisonLock,
    /// A standard channel refused a message from the mining server.
    StandardChannel(StandardChannelError),
    /// An extended channel refused a message from the mining server.
    ExtendedChannel(ExtendedChannelError),
}

impl std::error::Error for CpuMinerSv2Error {}

impl fmt::Display for CpuMinerSv2Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use CpuMinerSv2Error::*;
        match self {
            Io(e) => write!(f, "I/O error: {e}"),
            BadConfigDeserialize(e) => write!(f, "bad config: {e}"),
            InvalidConfig(msg) => write!(f, "invalid config: {msg}"),
            NetworkHelpers(e) => write!(f, "network error: {e}"),
            ChannelErrorSender => write!(f, "channel send failed: connection closed"),
            ChannelErrorReceiver(e) => write!(f, "channel receive failed: {e}"),
            Parser(e) => write!(f, "parser error: {e}"),
            UnexpectedMessage(extension_type, message_type) => write!(
                f,
                "unexpected message: extension_type {extension_type}, message_type {message_type}"
            ),
            SetupConnectionFailed => write!(f, "SetupConnection rejected by server"),
            StandardJobsOnly(message) => write!(
                f,
                "mining server sent {message} on a connection that declared REQUIRES_STANDARD_JOBS"
            ),
            SetupConnectionMismatch(reason) => {
                write!(f, "SetupConnection.Success cannot be honoured: {reason}")
            }
            PoisonLock => write!(f, "channel lock poisoned by a panicking task"),
            StandardChannel(e) => write!(f, "standard channel error: {e:?}"),
            ExtendedChannel(e) => write!(f, "extended channel error: {e:?}"),
        }
    }
}

impl From<std::io::Error> for CpuMinerSv2Error {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<ConfigError> for CpuMinerSv2Error {
    fn from(e: ConfigError) -> Self {
        Self::BadConfigDeserialize(e)
    }
}

impl From<network_helpers::Error> for CpuMinerSv2Error {
    fn from(e: network_helpers::Error) -> Self {
        Self::NetworkHelpers(e)
    }
}

impl<T> From<async_channel::SendError<T>> for CpuMinerSv2Error {
    fn from(_: async_channel::SendError<T>) -> Self {
        Self::ChannelErrorSender
    }
}

impl From<async_channel::RecvError> for CpuMinerSv2Error {
    fn from(e: async_channel::RecvError) -> Self {
        Self::ChannelErrorReceiver(e)
    }
}

impl From<ParserError> for CpuMinerSv2Error {
    fn from(e: ParserError) -> Self {
        Self::Parser(e)
    }
}

impl<T> From<PoisonError<T>> for CpuMinerSv2Error {
    fn from(_: PoisonError<T>) -> Self {
        Self::PoisonLock
    }
}

impl From<StandardChannelError> for CpuMinerSv2Error {
    fn from(e: StandardChannelError) -> Self {
        Self::StandardChannel(e)
    }
}

impl From<ExtendedChannelError> for CpuMinerSv2Error {
    fn from(e: ExtendedChannelError) -> Self {
        Self::ExtendedChannel(e)
    }
}

impl HandlerErrorType for CpuMinerSv2Error {
    fn unexpected_message(extension_type: ExtensionType, message_type: MessageType) -> Self {
        Self::UnexpectedMessage(extension_type, message_type)
    }

    fn parse_error(error: ParserError) -> Self {
        Self::Parser(error)
    }
}
