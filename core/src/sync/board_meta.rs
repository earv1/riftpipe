//! A board's pure naming rules, shared by native `riftpipe boards` and any runtime that names
//! boards: the slug rule (the web app's), the fallback slug a link without one gets, a topic's
//! public names (hex, fingerprint, and where a board dir keeps it), and the synced `riftpipe-board.toml` metadata (its file name, name cleaning, and — with the `manifest`
//! feature, which brings the TOML parser — its render/parse). No I/O: callers read and write the
//! file.

/// The synced board metadata file at a board's tree root (LWW like any non-.md file).
pub const BOARD_FILE: &str = "riftpipe-board.toml";
/// The most characters a board name may have.
pub const MAX_NAME: usize = 80;
/// The most bytes (all ASCII) a board slug may have.
pub const MAX_SLUG: usize = 40;

/// ^[a-z0-9](?:[a-z0-9-]*[a-z0-9])?$ and at most MAX_SLUG chars (the web app's rule).
pub fn is_valid_slug(s: &str) -> bool {
    if s.is_empty() || s.len() > MAX_SLUG {
        return false;
    }
    let bytes = s.as_bytes();
    let is_alnum = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    if !is_alnum(bytes[0]) || !is_alnum(bytes[bytes.len() - 1]) {
        return false;
    }
    bytes.iter().all(|&b| is_alnum(b) || b == b'-')
}

/// ASCII-lowercase; every run of non-[a-z0-9] chars → one '-'; trim '-'; cut to MAX_SLUG; trim '-'.
pub fn slugify(name: &str) -> String {
    let mut out = String::with_capacity(name.len().min(MAX_SLUG));
    let mut prev_dash = true; // suppresses leading dashes
    for b in name.to_ascii_lowercase().bytes() {
        if b.is_ascii_lowercase() || b.is_ascii_digit() {
            out.push(b as char);
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    let cut = &trimmed[..trimmed.len().min(MAX_SLUG)];
    cut.trim_matches('-').to_string()
}

/// The default slug for a link that carries none: `board-<first 8 hex chars of topic>`.
pub fn fallback_slug(topic: &[u8; 32]) -> String {
    format!("board-{}", topic_fingerprint(topic))
}

/// A board's short public fingerprint: the first 4 bytes of its topic as 8 lowercase hex chars
/// (riftboard's `boardFingerprint`). Holds no secret.
pub fn topic_fingerprint(topic: &[u8; 32]) -> String {
    topic[..4].iter().map(|b| format!("{b:02x}")).collect()
}

/// A board's topic as 64 lowercase hex chars.
pub fn topic_hex(topic: &[u8; 32]) -> String {
    topic.iter().map(|b| format!("{b:02x}")).collect()
}

/// The topic of the board a mesh session keeps records for in a board dir, from the entry names
/// of its never-synced records dir (`<dir>/.riftpipe-sync/<64 lowercase hex topic>/`): the one
/// such name. `None` when there is none (not synced there yet, or synced as part of a parent
/// tree) or more than one (the dir held another board once: which is current is unknown).
/// riftboard's `boardTopic` reads it the same way.
pub fn records_topic<'a>(names: impl IntoIterator<Item = &'a str>) -> Option<[u8; 32]> {
    let mut found = names.into_iter().filter(|n| is_topic_hex(n));
    let one = found.next()?;
    if found.next().is_some() {
        return None;
    }
    let mut topic = [0u8; 32];
    for (i, b) in topic.iter_mut().enumerate() {
        *b = u8::from_str_radix(&one[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(topic)
}

fn is_topic_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Trim, collapse whitespace runs to one space; Err on empty or > MAX_NAME chars.
pub fn clean_name(raw: &str) -> Result<String, String> {
    let cleaned = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.is_empty() {
        return Err("a board needs a name".to_string());
    }
    if cleaned.chars().count() > MAX_NAME {
        return Err(format!("a board name has at most {MAX_NAME} characters"));
    }
    Ok(cleaned)
}

/// `name = "<toml basic string>"\n` (`toml::Value::String(name).to_string()` does the quoting).
#[cfg(feature = "manifest")]
pub fn render(name: &str) -> String {
    format!("name = {}\n", toml::Value::String(name.to_string()))
}

/// The `name` string of a TOML text; None when unparseable, missing, not a string, or blank.
#[cfg(feature = "manifest")]
pub fn parse(text: &str) -> Option<String> {
    let table = text.parse::<toml::Table>().ok()?;
    let name = table.get("name")?.as_str()?;
    if name.trim().is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slug_helpers() {
        assert_eq!(slugify("Client X!"), "client-x");
        assert_eq!(slugify("---"), "");
        assert_eq!(slugify(&format!("{}--b", "a".repeat(39))), "a".repeat(39));
        assert_eq!(slugify("Zoë's  Board"), "zo-s-board");

        assert!(is_valid_slug("a"));
        assert!(is_valid_slug("client-x"));
        assert!(is_valid_slug(&"a".repeat(MAX_SLUG)));
        assert!(!is_valid_slug(""));
        assert!(!is_valid_slug("-a"));
        assert!(!is_valid_slug("a-"));
        assert!(!is_valid_slug("A"));
        assert!(!is_valid_slug("a_b"));
        assert!(!is_valid_slug(&"a".repeat(MAX_SLUG + 1)));
    }

    #[test]
    fn slugify_output_is_a_valid_slug_or_empty() {
        for name in ["Client X!", "  ", "a--b", &"x-".repeat(30), "Ünïcode only", "9 lives"] {
            let s = slugify(name);
            assert!(s.is_empty() || is_valid_slug(&s), "{name:?} -> {s:?}");
        }
    }

    #[test]
    fn fallback_slug_and_fingerprint_name_the_topic_prefix() {
        assert_eq!(fallback_slug(&[0xab; 32]), "board-abababab");
        let mut topic = [0u8; 32];
        topic[..4].copy_from_slice(&[0x01, 0x23, 0x45, 0x67]);
        assert_eq!(topic_fingerprint(&topic), "01234567");
        assert!(is_valid_slug(&fallback_slug(&topic)));
        let hex = topic_hex(&topic);
        assert_eq!(hex.len(), 64);
        assert!(hex.starts_with(&topic_fingerprint(&topic)));
        assert!(hex.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
    }

    #[test]
    fn records_topic_is_the_one_topic_named_dir() {
        let mut topic = [0u8; 32];
        topic[..4].copy_from_slice(&[0x01, 0x23, 0x45, 0x67]);
        topic[31] = 0xff;
        let hex = topic_hex(&topic);
        assert_eq!(records_topic([hex.as_str(), "auth.state", "tmp"]), Some(topic));
        assert_eq!(records_topic(["auth.state"]), None, "none");
        let other = topic_hex(&[0xab; 32]);
        assert_eq!(records_topic([hex.as_str(), other.as_str()]), None, "two boards: unknown");
        assert_eq!(records_topic([hex.to_uppercase().as_str()]), None, "lowercase only");
        assert_eq!(records_topic([&hex[..63]]), None, "64 chars");
    }

    #[test]
    fn clean_name_trims_and_validates() {
        assert_eq!(clean_name("  My   Board\n").unwrap(), "My Board");
        assert!(clean_name("   \n\t ").is_err());
        assert!(clean_name(&"a".repeat(MAX_NAME)).is_ok());
        assert!(clean_name(&"é".repeat(MAX_NAME)).is_ok(), "counts chars, not bytes");
        assert!(clean_name(&"a".repeat(MAX_NAME + 1)).is_err());
    }

    #[cfg(feature = "manifest")]
    #[test]
    fn render_parse_round_trip() {
        for name in ["riftpipe", r#"Client "X""#, r"a\b", "it's", "Zoë 🚀"] {
            let rendered = render(name);
            assert!(rendered.starts_with("name = ") && rendered.ends_with('\n'), "{rendered}");
            assert_eq!(parse(&rendered).as_deref(), Some(name), "rendered: {rendered}");
        }
    }

    #[cfg(feature = "manifest")]
    #[test]
    fn parse_ts_format_with_comment() {
        assert_eq!(parse(r#"name = "B" # c"#).as_deref(), Some("B"));
    }

    #[cfg(feature = "manifest")]
    #[test]
    fn parse_invalid_or_blank_returns_none() {
        assert_eq!(parse(""), None);
        assert_eq!(parse("name = 3"), None);
        assert_eq!(parse(r#"name = "   ""#), None);
        assert_eq!(parse("other = \"x\""), None);
        assert_eq!(parse("not valid toml = ["), None);
    }
}
