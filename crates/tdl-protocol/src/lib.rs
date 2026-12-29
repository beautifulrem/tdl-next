//! Clean-room AGPL-3.0 MTProto protocol layer for TDL Next, built on `grammers` 0.12.
//!
//! No `grammers-*` type appears in the public API. Other crates program against
//! [`MtprotoBackend`] and [`MediaPool`] (implemented by [`GrammersBackend`]), [`TdlSession`]
//! and its [`SessionSnapshot`], [`ProxyConfig`], the pure-domain value types, and
//! [`net_status`] for connection progress.

mod auth;
mod cdn;
mod chunk;
mod cooldown;
mod dc_locks;
mod error;
mod fileref;
mod grammers_backend;
mod lanes;
mod links;
pub mod net_status;
mod ntp;
mod proxy;
mod session;
mod takeout;
#[cfg(test)]
mod test_fixtures;
mod timeout;
mod traits;
mod types;

#[doc(hidden)]
pub use async_trait::async_trait;
pub use auth::{AuthOutcome, CodeToken, PasswordChallenge, QrLoginStep};
pub use cdn::compute_rsa_fingerprint;
pub use chunk::{
    BIG_FILE_THRESHOLD, ChunkSpec, MAX_DOWNLOAD_CHUNK_SIZE, MAX_PLANNED_CHUNKS,
    MAX_UPLOAD_PART_SIZE, ONE_MIB, should_use_big_file, validate_download_chunk,
    validate_upload_part, validate_upload_request,
};
pub use cooldown::with_dc_cooldowns;
pub use error::ProtocolError;
pub use grammers_backend::{BackendConfig, GrammersBackend};
pub use links::{LinkTarget, ParsedLink, has_telegram_host_prefix, parse_link, parse_peer_url};
pub use proxy::{ProxyConfig, build_tls_client_config, format_authority};
pub use session::{
    SessionSnapshot, SnapshotChannelState, SnapshotDcOption, SnapshotPeer, SnapshotUpdatesState,
    TdlSession,
};
pub use traits::{
    AuthBackend, ChatBackend, ConnectionBackend, MediaPool, MessageSender, MtprotoBackend,
    TakeoutBackend,
};
pub use types::{
    AppConfigHints, AudioMeta, CdnRedirectInfo, DcEndpointTable, DialogSummary, DownloadChunk,
    ExportedAuth, FileHashEntry, FileLocation, ForumTopicSummary, ForwardRequest, HistoryPage,
    HistoryQuery, LaneLease, MediaPoolMetrics, MediaSummary, MessageEntityData, MessageEntityKind,
    MessageSummary, OriginRef, ParticipantFilter, PayloadId, PeerIdKind, PeerRefData,
    SendExistingMediaItem, SendExistingMediaRequest, SendMediaRequest, SendTextRequest,
    TakeoutConfig, TakeoutSessionId, UploadedFileDescriptor, UserSummary, VideoMeta,
};

/// Encodes `bytes` as lowercase hexadecimal ASCII without separators.
pub fn encode_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Decodes exactly two hexadecimal ASCII digits, accepting either case.
pub fn decode_hex_byte([hi, lo]: [u8; 2]) -> Option<u8> {
    fn nibble(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    }
    Some((nibble(hi)? << 4) | nibble(lo)?)
}

/// Decodes a 512-character ASCII hexadecimal string into a zeroizing 256-byte auth key.
///
/// Safe against arbitrary non-ASCII UTF-8 input (never panics on char boundaries).
pub fn decode_hex_256(hex: &str) -> Option<zeroize::Zeroizing<[u8; 256]>> {
    let bytes = hex.as_bytes();
    if bytes.len() != 512 {
        return None;
    }
    let mut out = zeroize::Zeroizing::new([0u8; 256]);
    for (pair, slot) in bytes.as_chunks::<2>().0.iter().zip(out.iter_mut()) {
        *slot = decode_hex_byte(*pair)?;
    }
    Some(out)
}

/// Decrypts `buf` in place using Telegram's AES-256-IGE mode, rejecting unaligned buffers
/// instead of panicking.
pub fn aes_ige_decrypt(buf: &mut [u8], key: &[u8; 32], iv: &[u8; 32]) -> Result<(), ProtocolError> {
    if !buf.len().is_multiple_of(16) {
        return Err(ProtocolError::ProtocolViolation(format!(
            "AES-256-IGE ciphertext length {} is not 16-byte aligned",
            buf.len()
        )));
    }
    grammers_crypto::aes::ige_decrypt(buf, key, iv);
    Ok(())
}

/// Encrypts `buf` in place using Telegram's AES-256-IGE mode, rejecting unaligned buffers
/// instead of panicking.
pub fn aes_ige_encrypt(buf: &mut [u8], key: &[u8; 32], iv: &[u8; 32]) -> Result<(), ProtocolError> {
    if !buf.len().is_multiple_of(16) {
        return Err(ProtocolError::ProtocolViolation(format!(
            "AES-256-IGE plaintext length {} is not 16-byte aligned",
            buf.len()
        )));
    }
    grammers_crypto::aes::ige_encrypt(buf, key, iv);
    Ok(())
}

/// Constant-time byte-slice equality comparison (returns `false` when lengths differ).
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    use subtle::ConstantTimeEq as _;
    bool::from(a.ct_eq(b))
}

/// Returns `true` when `scheme` matches RFC 3986 `ALPHA *( ALPHA / DIGIT / "+" / "-" / "." )`.
pub(crate) fn is_rfc3986_scheme(scheme: &str) -> bool {
    scheme
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphabetic)
        && scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_hex_256_roundtrips_and_rejects_multibyte_utf8_without_panicking() {
        let mut raw = [0u8; 256];
        for (i, slot) in raw.iter_mut().enumerate() {
            *slot = i as u8;
        }
        let encoded = encode_hex_lower(&raw);
        assert_eq!(&*decode_hex_256(&encoded).expect("valid hex"), &raw);
        assert_eq!(
            &*decode_hex_256(&encoded.to_ascii_uppercase()).expect("upper hex"),
            &raw
        );

        // 256 two-byte UTF-8 characters => 512 bytes total; slicing &str every 2 bytes would
        // pass on byte 0..2 if even, or panic with 1 ASCII + 255 two-byte + 1 ASCII!
        let mut crafted = String::with_capacity(512);
        crafted.push('a');
        for _ in 0..255 {
            crafted.push('é'); // 2 bytes each => odd boundaries!
        }
        crafted.push('b');
        assert_eq!(crafted.len(), 512);
        assert!(decode_hex_256(&crafted).is_none());
        assert!(decode_hex_256("deadbeef").is_none());
    }

    #[test]
    fn aes_ige_roundtrips_and_rejects_unaligned_lengths() {
        let key = [0x11u8; 32];
        let iv = [0x22u8; 32];
        let orig = [0x5au8; 48];
        let mut buf = orig;
        aes_ige_encrypt(&mut buf, &key, &iv).expect("encrypt");
        assert_ne!(buf, orig);
        aes_ige_decrypt(&mut buf, &key, &iv).expect("decrypt");
        assert_eq!(buf, orig);

        let mut bad = [0u8; 15];
        assert!(aes_ige_encrypt(&mut bad, &key, &iv).is_err());
        assert!(aes_ige_decrypt(&mut bad, &key, &iv).is_err());
    }
}
