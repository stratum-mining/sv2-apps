//! A Noise-encrypted wrapper around a `TcpStream`, providing framed read/write I/O using the SV2
//! protocol and a stateful Noise handshake.
//!
//! This module provides `NoiseTcpStream`, which wraps a `TcpStream` and performs a Noise-based
//! authenticated key exchange, as the initiator ([`NoiseTcpStream::connect`]) or as the responder
//! ([`NoiseTcpStream::accept`]).
//!
//! After a successful handshake, the stream can be split into a `NoiseTcpReadHalf` and
//! `NoiseTcpWriteHalf`, which support frame-based encoding/decoding of SV2 messages with optional
//! non-blocking behavior.

use std::time::Duration;

use crate::{key_utils::Secp256k1PublicKey, network_helpers::Error};
use stratum_core::{
    codec_sv2::{
        Decoded, Decrypted, EncodableFrame, Handshake, HandshakeMessage, NoiseDecoder,
        NoiseEncoder, Transport, TransportDecryptState, TransportEncryptState,
        state::{ExpectsHandshakeMessage, InitiatorSent},
    },
    noise_sv2::{AeadError, INITIATOR_EXPECTED_HANDSHAKE_MESSAGE_SIZE, Initiator, Responder},
};
use tokio::net::{
    TcpStream,
    tcp::{OwnedReadHalf, OwnedWriteHalf},
};

use stratum_core::{codec_sv2::SerializedFrame, noise_sv2::ELLSWIFT_ENCODING_SIZE};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tracing::{debug, trace};

/// A Noise-secured duplex stream over TCP that wraps a `TcpStream`
/// and provides secure read/write capabilities using the Noise protocol.
///
/// This stream performs the full Noise handshake during construction
/// and returns a bidirectional encrypted stream split into read and write halves.
///
/// **Note:** This struct is **not cancellation-safe**.
/// If `read_frame()` or `write_frame()` is canceled mid-way,
/// internal state may be left in an inconsistent state, which can lead to
/// protocol errors or dropped frames.
pub struct NoiseTcpStream {
    reader: NoiseTcpReadHalf,
    writer: NoiseTcpWriteHalf,
}

/// The reading half of a `NoiseTcpStream`.
///
/// It buffers incoming encrypted bytes, attempts to decode full Noise frames,
/// and exposes a method to retrieve structured messages of type `Message`.
pub struct NoiseTcpReadHalf {
    reader: OwnedReadHalf,
    decoder: NoiseDecoder,
    state: Option<TransportDecryptState>,
    // Whether bytes of a frame that isn't complete yet have been read.
    mid_frame: bool,
}

/// The writing half of a `NoiseTcpStream`.
///
/// It accepts structured messages, encodes them via the Noise protocol,
/// and writes the result to the socket.
pub struct NoiseTcpWriteHalf {
    writer: OwnedWriteHalf,
    encoder: NoiseEncoder,
    state: TransportEncryptState,
}

impl NoiseTcpStream {
    /// Connects as the Noise initiator over the given TCP stream, performing the handshake.
    ///
    /// On success, returns a stream with encrypted communication channels and logs the certificate
    /// the initiator verified at `debug`.
    ///
    /// `timeout` applies to each individual handshake read. Prefer [`super::connect_with_noise`]
    /// for typical use, which applies a sensible default timeout automatically.
    pub async fn connect(
        stream: TcpStream,
        initiator: Box<Initiator>,
        timeout: Duration,
    ) -> Result<Self, Error> {
        let (mut reader, mut writer) = stream.into_split();
        let mut decoder = NoiseDecoder::new();
        let mut encoder = NoiseEncoder::new();
        let handshake = Handshake::initiator(initiator);

        let (first_msg, handshake) = handshake.step_0()?;
        send_handshake_frame(&mut writer, first_msg, &mut encoder).await?;
        trace!("First handshake message sent");

        let second_msg =
            receive_handshake_frame::<InitiatorSent>(&mut reader, &mut decoder, timeout).await?;
        trace!("Second handshake message received");
        let payload: [u8; INITIATOR_EXPECTED_HANDSHAKE_MESSAGE_SIZE] = second_msg
            .payload()
            .try_into()
            .map_err(|_| Error::HandshakeRemoteInvalidMessage)?;

        let (transport, certificate) = handshake.step_2(payload)?;
        let message = certificate.signature_noise_message;
        let peer = reader
            .peer_addr()
            .map_or_else(|_| "unknown address".to_string(), |addr| addr.to_string());
        debug!(
            %peer,
            version = message.version,
            valid_from = message.valid_from,
            not_valid_after = message.not_valid_after,
            server_static_pubkey = %Secp256k1PublicKey(certificate.server_static_pubkey),
            authority_pubkey = %Secp256k1PublicKey(certificate.authority_pubkey),
            "Noise handshake verified certificate (valid_from/not_valid_after in unix time)"
        );

        Ok(Self::from_transport(
            reader, writer, decoder, encoder, transport,
        ))
    }

    /// Accepts a connection as the Noise responder over the given TCP stream, performing the
    /// handshake.
    ///
    /// On success, returns a stream with encrypted communication channels.
    ///
    /// `timeout` applies to each individual handshake read. Prefer
    /// [`super::accept_noise_connection`] for typical use, which applies a sensible default
    /// timeout automatically.
    pub async fn accept(
        stream: TcpStream,
        responder: Box<Responder>,
        timeout: Duration,
    ) -> Result<Self, Error> {
        let (mut reader, mut writer) = stream.into_split();
        let mut decoder = NoiseDecoder::new();
        let mut encoder = NoiseEncoder::new();
        let handshake = Handshake::responder(responder);

        let first_msg =
            receive_handshake_frame::<Responder>(&mut reader, &mut decoder, timeout).await?;
        trace!("First handshake message received");
        let payload: [u8; ELLSWIFT_ENCODING_SIZE] = first_msg
            .payload()
            .try_into()
            .map_err(|_| Error::HandshakeRemoteInvalidMessage)?;

        let (second_msg, transport) = handshake.step_1(payload)?;
        send_handshake_frame(&mut writer, second_msg, &mut encoder).await?;
        trace!("Second handshake message sent");

        Ok(Self::from_transport(
            reader, writer, decoder, encoder, transport,
        ))
    }

    // Give each half only the direction it uses: the writer encrypts, the reader decrypts.
    fn from_transport(
        reader: OwnedReadHalf,
        writer: OwnedWriteHalf,
        decoder: NoiseDecoder,
        encoder: NoiseEncoder,
        transport: Transport,
    ) -> Self {
        let (encrypt_state, decrypt_state) = transport.split();

        Self {
            reader: NoiseTcpReadHalf {
                reader,
                decoder,
                state: Some(decrypt_state),
                mid_frame: false,
            },
            writer: NoiseTcpWriteHalf {
                writer,
                encoder,
                state: encrypt_state,
            },
        }
    }

    /// Consumes the stream and returns its reader and writer halves.
    pub fn into_split(self) -> (NoiseTcpReadHalf, NoiseTcpWriteHalf) {
        (self.reader, self.writer)
    }
}

impl NoiseTcpWriteHalf {
    /// Encrypts and writes a full message frame to the socket.
    ///
    /// Returns an error if the socket is closed or the message cannot be encoded.
    ///
    /// Not cancellation-safe: A canceled write may cause partial writes or state corruption.
    pub async fn write_frame<F: EncodableFrame>(&mut self, frame: F) -> Result<(), Error> {
        let buf = self.encoder.encode_transport(frame, &mut self.state)?;
        self.writer
            .write_all(buf.as_ref())
            .await
            .map_err(Error::Io)?;
        Ok(())
    }

    /// Attempts to write a message without blocking.
    ///
    /// Returns:
    /// - `Ok(true)` if the entire frame was written successfully.
    /// - `Ok(false)` if the socket is not ready (would block).
    /// - `Err(_)` on socket or encoding errors.
    pub fn try_write_frame<F: EncodableFrame>(&mut self, frame: F) -> Result<bool, Error> {
        let buf = self.encoder.encode_transport(frame, &mut self.state)?;

        match self.writer.try_write(buf.as_ref()) {
            Ok(n) if n == buf.len() => Ok(true),
            Ok(_) => Err(Error::Io(std::io::Error::other(
                "the socket took only part of the frame",
            ))),
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(false),
            Err(e) => Err(Error::Io(e)),
        }
    }

    /// Gracefully shuts down the writing half of the stream.
    ///
    /// Returns an error if the shutdown fails.
    pub async fn shutdown(&mut self) -> Result<(), Error> {
        self.writer.shutdown().await.map_err(Error::Io)
    }
}

impl NoiseTcpReadHalf {
    /// Reads and decodes a complete frame from the socket.
    ///
    /// This method blocks until a full frame is read and decoded,
    /// handling `Incomplete` rounds from the codec automatically.
    ///
    /// Fails with [`Error::SocketClosed`] once the peer has closed the socket after a whole
    /// frame, and with [`Error::Io`] if the socket fails or is closed in the middle of a frame.
    /// A socket reports a failure only once, to the half that meets it first: after a write that
    /// failed with [`Error::Io`], a read may see nothing but [`Error::SocketClosed`].
    ///
    /// Cancellation-safe: the decoder counts bytes only once a read has returned them, so a
    /// cancelled read leaves nothing behind.
    pub async fn read_frame(&mut self) -> Result<SerializedFrame, Error> {
        loop {
            match self.next_frame()? {
                Some(frame) => return Ok(frame),
                None => tokio::task::yield_now().await,
            }

            // An incomplete frame always leaves the decoder's read window non-empty, so a read of
            // 0 bytes means the peer closed the socket.
            let n = self
                .reader
                .read(self.decoder.read_buf())
                .await
                .map_err(Error::Io)?;

            if n == 0 {
                return Err(self.closed());
            }

            self.decoder.advance(n)?;
            self.mid_frame = true;
        }
    }

    /// Attempts to read and decode a frame without blocking.
    ///
    /// Returns:
    /// - `Ok(Some(frame))` if a full frame is successfully decoded.
    /// - `Ok(None)` if not enough data is available yet.
    /// - `Err(_)` on socket or decoding errors.
    pub fn try_read_frame(&mut self) -> Result<Option<SerializedFrame>, Error> {
        if let Some(frame) = self.next_frame()? {
            return Ok(Some(frame));
        }

        // An incomplete frame always leaves the decoder's read window non-empty, so `Ok(0)`
        // means the peer closed the socket.
        match self.reader.try_read(self.decoder.read_buf()) {
            Ok(0) => return Err(self.closed()),
            Ok(n) => {
                self.decoder.advance(n)?;
                self.mid_frame = true;
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(None),
            Err(e) => return Err(Error::Io(e)),
        }

        self.next_frame()
    }

    // The error for a read of 0 bytes: the peer closed the socket, either after a whole frame or
    // in the middle of one. The decoder only ever reads the bytes its current frame is missing,
    // so nothing of a later frame is buffered once a frame is complete.
    fn closed(&self) -> Error {
        if self.mid_frame {
            Error::Io(std::io::ErrorKind::UnexpectedEof.into())
        } else {
            Error::SocketClosed
        }
    }

    fn next_frame(&mut self) -> Result<Option<SerializedFrame>, Error> {
        let state = self
            .state
            .take()
            .ok_or(stratum_core::codec_sv2::Error::AeadError(AeadError))?;
        match self.decoder.next_transport_frame(state)? {
            Decrypted::Frame(frame, state) => {
                self.state = Some(state);
                self.mid_frame = false;
                Ok(Some(frame))
            }
            Decrypted::Incomplete(state) => {
                self.state = Some(state);
                Ok(None)
            }
        }
    }
}

async fn send_handshake_frame(
    writer: &mut OwnedWriteHalf,
    frame: HandshakeMessage,
    encoder: &mut NoiseEncoder,
) -> Result<(), Error> {
    let buffer = encoder.encode_handshake(frame);
    writer.write_all(buffer.as_ref()).await.map_err(Error::Io)?;
    Ok(())
}

async fn receive_handshake_frame<R: ExpectsHandshakeMessage>(
    reader: &mut OwnedReadHalf,
    decoder: &mut NoiseDecoder,
    timeout: Duration,
) -> Result<HandshakeMessage, Error> {
    // The whole message shares one timeout, so a peer cannot stretch the handshake by sending
    // it a few bytes at a time.
    let receive = async {
        loop {
            match decoder.next_handshake_frame::<R>() {
                Ok(Decoded::Frame(frame)) => return Ok(frame),
                Ok(Decoded::Incomplete) => {
                    trace!("Waiting for more bytes during handshake");
                }
                Err(e) => return Err(Error::CodecError(e)),
            }

            let n = reader.read(decoder.read_buf()).await.map_err(Error::Io)?;
            if n == 0 {
                return Err(Error::SocketClosed);
            }
            decoder.advance(n).map_err(Error::CodecError)?;
        }
    };
    tokio::time::timeout(timeout, receive)
        .await
        .map_err(|_| Error::HandshakeTimeout)?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network_helpers::ResponderCredentials;
    use tokio::net::TcpListener;

    // A throwaway static key and a certificate over it from the development authority, valid
    // until the year 2106. The initiator below pins that authority.
    const AUTHORITY_PUBLIC: &str = "9auqWEzQDVyd2oe1JVGFLMLHZtCo2FFqZwtKA5gd9xbuEu7PH72";
    const STATIC_KEY: &str = "2Zdzjqd9c7EB4C9FBuqyDNzErruL4DNrJHoL5jhdE6QVArUTR8";
    const CERTIFICATE: &str = "11HpWbvGUzBwSTTVZMX6Dc1bVAupxFfvzkFqWfcQzXwVWWeCFQ6rQTDtrNbv4ncSx11gBb1trRbuhuCuXNptqbQBHnyx4VJKULV9e4AWew";

    // Two ends of one connection, past the Noise handshake: the initiator and the responder.
    async fn connected() -> (NoiseTcpStream, NoiseTcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let accept = async {
            let (stream, _) = listener.accept().await.unwrap();
            let responder = ResponderCredentials::PreIssued {
                static_private_key: STATIC_KEY.parse().unwrap(),
                certificate: CERTIFICATE.parse().unwrap(),
                authority_public_key: None,
            }
            .responder()
            .await
            .unwrap();
            NoiseTcpStream::accept(stream, responder, Duration::from_secs(10))
                .await
                .unwrap()
        };
        let connect = async {
            let stream = TcpStream::connect(address).await.unwrap();
            let authority: Secp256k1PublicKey = AUTHORITY_PUBLIC.parse().unwrap();
            NoiseTcpStream::connect(stream, Initiator::new(authority.0), Duration::from_secs(10))
                .await
                .unwrap()
        };
        tokio::join!(connect, accept)
    }

    // A frame with an empty payload.
    fn frame() -> SerializedFrame {
        SerializedFrame::from_bytes(vec![0; 6].into()).unwrap()
    }

    #[tokio::test]
    async fn a_peer_closing_after_a_whole_frame_closed_the_socket() {
        let (mut peer, mut stream) = connected().await;
        peer.writer.write_frame(frame()).await.unwrap();
        drop(peer);

        stream.reader.read_frame().await.unwrap();
        assert!(matches!(
            stream.reader.read_frame().await,
            Err(Error::SocketClosed)
        ));
    }

    #[tokio::test]
    async fn a_peer_closing_in_the_middle_of_a_frame_is_a_failed_read() {
        let (mut peer, mut stream) = connected().await;
        peer.writer.writer.write_all(&[0; 5]).await.unwrap();
        drop(peer);

        let error = stream.reader.read_frame().await.unwrap_err();
        assert!(
            matches!(&error, Error::Io(e) if e.kind() == std::io::ErrorKind::UnexpectedEof),
            "{error:?}"
        );
    }

    // Only on Linux: whether closing a socket with unread data resets the connection differs
    // from one system to another.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_reset_connection_is_a_failed_read() {
        let (mut peer, mut stream) = connected().await;
        // A socket closed with data it never read, and without shutting down its writing side
        // first, resets the connection.
        stream.writer.write_frame(frame()).await.unwrap();
        peer.reader.reader.peek(&mut [0]).await.unwrap();
        peer.writer.writer.forget();
        drop(peer.reader);

        let error = stream.reader.read_frame().await.unwrap_err();
        assert!(matches!(error, Error::Io(_)), "{error:?}");
    }
}
