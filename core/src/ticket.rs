//! Hardened v1 (bare hex) and v2 (`t2.<base64url>`) board ticket codec.
//!
//! `v1` tickets remain raw lowercase hex of `secret(32) || postcard(EndpointAddr)`
//! so legacy peers (`<= v0.1.16`) still decode them. Creator-bound boards and any
//! ticket carrying TLV extensions encode as `t2.` + unpadded base64url of
//! postcard-encoded [`TicketV2`].

use std::collections::HashSet;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::crypto::{BoardSecret, SECRET_LEN};

pub const TICKET_V2_PREFIX: &str = "t2.";
pub const MAX_TICKET_LEN: usize = 8 * 1024;
pub const MAX_TICKET_EXTS: usize = 16;
/// Reserved TLV extension tag for board-server `ServerHint { wake_url: String, endpoint_id: [u8; 32] }`.
pub const EXT_SERVER_HINT: u8 = 1;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct TicketV2 {
    pub board: BoardSecret,
    pub host: Vec<u8>,
    pub exts: Vec<(u8, Vec<u8>)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TicketError {
    Empty,
    TooLong,
    InvalidPrefix,
    InvalidEncoding,
    TrailingBytes,
    TooManyExts,
    DuplicateExtTag(u8),
}

impl fmt::Display for TicketError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("empty ticket"),
            Self::TooLong => f.write_str("ticket exceeds maximum length"),
            Self::InvalidPrefix => f.write_str("unsupported ticket prefix"),
            Self::InvalidEncoding => f.write_str("invalid ticket encoding"),
            Self::TrailingBytes => f.write_str("trailing bytes in ticket payload"),
            Self::TooManyExts => f.write_str("too many ticket extensions"),
            Self::DuplicateExtTag(tag) => write!(f, "duplicate ticket extension tag {tag}"),
        }
    }
}

impl std::error::Error for TicketError {}

fn validate_exts(exts: &[(u8, Vec<u8>)]) -> Result<(), TicketError> {
    if exts.len() > MAX_TICKET_EXTS {
        return Err(TicketError::TooManyExts);
    }
    let mut seen = HashSet::with_capacity(exts.len());
    for (tag, _) in exts {
        if !seen.insert(*tag) {
            return Err(TicketError::DuplicateExtTag(*tag));
        }
    }
    Ok(())
}

/// Encode a legacy v1 bare-hex ticket (`secret || host_postcard`).
pub fn encode_v1(secret: &[u8; 32], host_postcard: &[u8]) -> String {
    let mut out = String::with_capacity((SECRET_LEN + host_postcard.len()) * 2);
    for b in secret.iter().chain(host_postcard.iter()) {
        use fmt::Write;
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Encode a `t2.` ticket with length and extension-tag validation.
pub fn encode_v2(ticket: &TicketV2) -> Result<String, TicketError> {
    validate_exts(&ticket.exts)?;
    let bytes = postcard::to_allocvec(ticket).expect("encode");
    let encoded = format!("{TICKET_V2_PREFIX}{}", data_encoding::BASE64URL_NOPAD.encode(&bytes));
    if encoded.len() > MAX_TICKET_LEN {
        return Err(TicketError::TooLong);
    }
    Ok(encoded)
}

/// Encode `board` + `host_postcard` + `exts`, keeping v1 bare hex when legacy and extension-free.
pub fn encode(
    board: &BoardSecret,
    host_postcard: &[u8],
    exts: &[(u8, Vec<u8>)],
) -> Result<String, TicketError> {
    if let BoardSecret::Legacy(s) = board {
        if exts.is_empty() {
            let s = encode_v1(s, host_postcard);
            if s.len() > MAX_TICKET_LEN {
                return Err(TicketError::TooLong);
            }
            return Ok(s);
        }
    }
    encode_v2(&TicketV2 { board: *board, host: host_postcard.to_vec(), exts: exts.to_vec() })
}

/// Decode either a `t2.` ticket or a legacy v1 bare-hex ticket.
pub fn decode(ticket: &str) -> Result<TicketV2, TicketError> {
    if ticket.is_empty() {
        return Err(TicketError::Empty);
    }
    if ticket.len() > MAX_TICKET_LEN {
        return Err(TicketError::TooLong);
    }
    if let Some(body) = ticket.strip_prefix(TICKET_V2_PREFIX) {
        let bytes = data_encoding::BASE64URL_NOPAD
            .decode(body.as_bytes())
            .map_err(|_| TicketError::InvalidEncoding)?;
        let (t, rem): (TicketV2, &[u8]) =
            postcard::take_from_bytes(&bytes).map_err(|_| TicketError::InvalidEncoding)?;
        if !rem.is_empty() {
            return Err(TicketError::TrailingBytes);
        }
        validate_exts(&t.exts)?;
        if t.host.is_empty() {
            return Err(TicketError::InvalidEncoding);
        }
        return Ok(t);
    }
    if ticket.contains('.') {
        return Err(TicketError::InvalidPrefix);
    }
    if !ticket.is_ascii() || !ticket.len().is_multiple_of(2) || ticket.len() <= SECRET_LEN * 2 {
        return Err(TicketError::InvalidEncoding);
    }
    let mut bytes = Vec::with_capacity(ticket.len() / 2);
    for i in (0..ticket.len()).step_by(2) {
        let b = u8::from_str_radix(&ticket[i..i + 2], 16)
            .map_err(|_| TicketError::InvalidEncoding)?;
        bytes.push(b);
    }
    let (secret_bytes, host) = bytes.split_at(SECRET_LEN);
    let secret: [u8; SECRET_LEN] = secret_bytes
        .try_into()
        .map_err(|_| TicketError::InvalidEncoding)?;
    Ok(TicketV2 { board: BoardSecret::Legacy(secret), host: host.to_vec(), exts: Vec::new() })
}

/// True for versioned/prefixed links (`t2.` / `inv1.`) so callers never treat a malformed
/// prefixed link as a WebRTC signaling code.
pub fn is_prefixed_link(s: &str) -> bool {
    s.starts_with(TICKET_V2_PREFIX) || s.starts_with("inv1.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v2_roundtrip_creator_bound_and_legacy_with_exts() {
        let bound = BoardSecret::CreatorBound { nonce: [0x11; 32], creator: [0x22; 32] };
        let host = vec![10, 20, 30, 40];
        let exts = vec![(EXT_SERVER_HINT, vec![1, 2, 3]), (99, vec![4, 5])];
        let encoded = encode(&bound, &host, &exts).expect("encode creator-bound");
        assert!(encoded.starts_with(TICKET_V2_PREFIX));
        let decoded = decode(&encoded).expect("decode creator-bound");
        assert_eq!(decoded, TicketV2 { board: bound, host: host.clone(), exts: exts.clone() });

        let legacy = BoardSecret::Legacy([0x33; 32]);
        let encoded_legacy_ext = encode(&legacy, &host, &exts).expect("encode legacy with exts");
        assert!(encoded_legacy_ext.starts_with(TICKET_V2_PREFIX));
        let decoded_legacy_ext = decode(&encoded_legacy_ext).expect("decode legacy with exts");
        assert_eq!(decoded_legacy_ext, TicketV2 { board: legacy, host, exts });
    }

    #[test]
    fn v1_hex_roundtrip_and_encoding_matches_raw_concat() {
        let secret = [0xab; 32];
        let host = vec![0x01, 0x02, 0x03];
        let encoded = encode(&BoardSecret::Legacy(secret), &host, &[]).expect("encode v1");
        assert!(!encoded.starts_with(TICKET_V2_PREFIX));
        let raw_tuple = postcard::to_allocvec(&(secret, &host)).unwrap();
        // raw_tuple has length prefix before host slice; raw secret || host matches encode_v1:
        assert_eq!(raw_tuple[..32], secret);
        assert_eq!(encoded, encode_v1(&secret, &host));
        assert_eq!(encoded.len(), (32 + host.len()) * 2);
        let decoded = decode(&encoded).expect("decode v1");
        assert_eq!(
            decoded,
            TicketV2 { board: BoardSecret::Legacy(secret), host, exts: Vec::new() }
        );
    }

    #[test]
    fn decode_rejects_trailing_bytes_duplicate_tags_oversize_and_malformed_v1() {
        assert_eq!(decode(""), Err(TicketError::Empty));
        assert_eq!(decode(&"a".repeat(MAX_TICKET_LEN + 2)), Err(TicketError::TooLong));
        assert_eq!(decode("inv1.something"), Err(TicketError::InvalidPrefix));

        let bound = BoardSecret::CreatorBound { nonce: [1; 32], creator: [2; 32] };
        let valid = TicketV2 { board: bound, host: vec![1, 2], exts: vec![] };
        let mut raw = postcard::to_allocvec(&valid).unwrap();
        raw.push(0x99);
        let trailing = format!("{TICKET_V2_PREFIX}{}", data_encoding::BASE64URL_NOPAD.encode(&raw));
        assert_eq!(decode(&trailing), Err(TicketError::TrailingBytes));

        // Padded base64url must be rejected by BASE64URL_NOPAD.
        let raw_valid = postcard::to_allocvec(&valid).unwrap();
        let padded = format!("{TICKET_V2_PREFIX}{}=", data_encoding::BASE64URL_NOPAD.encode(&raw_valid));
        assert_eq!(decode(&padded), Err(TicketError::InvalidEncoding));

        // Empty host rejected on decode.
        let empty_host = TicketV2 { board: bound, host: vec![], exts: vec![] };
        let empty_host_enc = encode_v2(&empty_host).unwrap();
        assert_eq!(decode(&empty_host_enc), Err(TicketError::InvalidEncoding));

        // Duplicate tag rejected on encode and decode.
        let dup = TicketV2 {
            board: bound,
            host: vec![1],
            exts: vec![(EXT_SERVER_HINT, vec![1]), (EXT_SERVER_HINT, vec![2])],
        };
        assert_eq!(encode_v2(&dup), Err(TicketError::DuplicateExtTag(EXT_SERVER_HINT)));
        let dup_raw = postcard::to_allocvec(&dup).unwrap();
        let dup_str = format!("{TICKET_V2_PREFIX}{}", data_encoding::BASE64URL_NOPAD.encode(&dup_raw));
        assert_eq!(decode(&dup_str), Err(TicketError::DuplicateExtTag(EXT_SERVER_HINT)));

        // Too many exts (>16) rejected on encode and decode.
        let too_many_exts: Vec<(u8, Vec<u8>)> = (0..=MAX_TICKET_EXTS as u8).map(|i| (i, vec![i])).collect();
        let too_many = TicketV2 { board: bound, host: vec![1], exts: too_many_exts };
        assert_eq!(encode_v2(&too_many), Err(TicketError::TooManyExts));
        let too_many_raw = postcard::to_allocvec(&too_many).unwrap();
        let too_many_str =
            format!("{TICKET_V2_PREFIX}{}", data_encoding::BASE64URL_NOPAD.encode(&too_many_raw));
        assert_eq!(decode(&too_many_str), Err(TicketError::TooManyExts));

        // Oversize encode_v2 rejected.
        let big = TicketV2 { board: bound, host: vec![7; MAX_TICKET_LEN], exts: vec![] };
        assert_eq!(encode_v2(&big), Err(TicketError::TooLong));

        // Malformed v1: non-ASCII, odd-length, 64-hex-only (no host bytes), bad hex.
        assert_eq!(decode(&format!("{}é", "ab".repeat(33))), Err(TicketError::InvalidEncoding));
        assert_eq!(decode(&"a".repeat(65)), Err(TicketError::InvalidEncoding));
        assert_eq!(decode(&"a".repeat(64)), Err(TicketError::InvalidEncoding));
        assert_eq!(decode(&"zz".repeat(34)), Err(TicketError::InvalidEncoding));

        assert!(is_prefixed_link("t2.abc"));
        assert!(is_prefixed_link("inv1.abc"));
        assert!(!is_prefixed_link("abcdef"));
    }

    #[test]
    fn board_secret_and_ticket_v2_wire_layout_pinned() {
        let legacy = BoardSecret::Legacy([0x41; 32]);
        let legacy_bytes = postcard::to_allocvec(&legacy).unwrap();
        assert_eq!(legacy_bytes[0], 0);
        assert_eq!(&legacy_bytes[1..], &[0x41; 32]);

        let bound = BoardSecret::CreatorBound { nonce: [0x42; 32], creator: [0x43; 32] };
        let bound_bytes = postcard::to_allocvec(&bound).unwrap();
        assert_eq!(bound_bytes[0], 1);
        assert_eq!(&bound_bytes[1..33], &[0x42; 32]);
        assert_eq!(&bound_bytes[33..65], &[0x43; 32]);
    }
}
