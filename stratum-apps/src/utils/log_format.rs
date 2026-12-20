use stratum_core::{
    bitcoin::{BlockHash, hashes::Hash},
    extensions_sv2::EXTENSION_TYPE_WORKER_HASHRATE_TRACKING,
    framing_sv2::header::Header,
};

/// Formats an SV2 frame header as a single-line summary for `TRACE` logs.
///
/// The channel-message bit travels in the extension type field but is not part of the extension,
/// so it is named separately.
pub fn frame_summary(header: Header) -> String {
    format!(
        "extension 0x{:04x}, message type 0x{:02x}{}, payload {} bytes",
        header.ext_type_without_channel_msg(),
        header.msg_type(),
        if header.channel_msg() {
            ", channel message"
        } else {
            ""
        },
        header.payload_length()
    )
}

/// Formats SV2 extension IDs as human-readable names for operator-facing logs.
pub fn describe_extensions(extensions: &[u16]) -> String {
    extensions
        .iter()
        .map(|&extension| match extension {
            EXTENSION_TYPE_WORKER_HASHRATE_TRACKING => {
                format!("worker-name tracking (0x{extension:04x})")
            }
            _ => format!("0x{extension:04x}"),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Formats a hashrate in H/s with an SI prefix for operator-facing logs.
pub fn format_hashrate(hashrate: f32) -> String {
    const UNITS: [&str; 7] = ["H/s", "kH/s", "MH/s", "GH/s", "TH/s", "PH/s", "EH/s"];
    let mut value = f64::from(hashrate);
    let mut unit = 0;
    while value >= 1000.0 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    if value >= 100.0 || value.fract() == 0.0 {
        format!("{value:.0} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// Formats a previous block hash from SV2 wire byte order into standard display hex.
pub fn format_prev_hash(prev_hash: &[u8; 32]) -> String {
    BlockHash::from_byte_array(*prev_hash).to_string()
}
