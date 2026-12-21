//! Share replication mode (`rw` | `ro` | `drop`), failing closed on unimplemented modes.
//!
//! Pure Rust, sans-I/O, zero-async, `wasm32`-safe.

use core::fmt;
use core::str::FromStr;

use serde::{Deserialize, Serialize};

/// High-level share mode accepted by `riftpipe share --mode <rw|ro|drop>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShareMode {
    /// Bidirectional read-write sync (default).
    #[default]
    Rw,
    /// Read-only broadcast from host to joiners (awaiting Share 3/7 enforcement).
    Ro,
    /// Write-only dropbox from joiners to host (awaiting Share 3/7 enforcement).
    Drop,
}

/// Errors produced when parsing or validating a [`ShareMode`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShareModeError {
    Unknown(String),
    Unsupported(ShareMode),
}

impl ShareMode {
    /// Parse `"rw"`, `"ro"`, or `"drop"` (case-insensitive, surrounding whitespace trimmed).
    pub fn parse(s: &str) -> Result<Self, ShareModeError> {
        match s.trim().to_ascii_lowercase().as_str() {
            "rw" => Ok(Self::Rw),
            "ro" => Ok(Self::Ro),
            "drop" => Ok(Self::Drop),
            _ => Err(ShareModeError::Unknown(s.to_string())),
        }
    }

    /// Canonical lowercase CLI/config representation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Rw => "rw",
            Self::Ro => "ro",
            Self::Drop => "drop",
        }
    }

    /// Whether this share mode is currently enforced and safe to run.
    pub const fn is_implemented(self) -> bool {
        matches!(self, Self::Rw)
    }

    /// Fail closed unless this share mode is implemented and enforced.
    pub fn ensure_supported(self) -> Result<(), ShareModeError> {
        if self.is_implemented() {
            Ok(())
        } else {
            Err(ShareModeError::Unsupported(self))
        }
    }
}

impl fmt::Display for ShareMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ShareMode {
    type Err = ShareModeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for ShareModeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unknown(s) => write!(f, "unknown share mode '{s}' (expected: rw, ro, drop)"),
            Self::Unsupported(ShareMode::Ro) => write!(
                f,
                "share mode 'ro' is not yet supported (requires Share 3/7 read-only enforcement); use '--mode rw'"
            ),
            Self::Unsupported(ShareMode::Drop) => write!(
                f,
                "share mode 'drop' is not yet supported (requires Share 3/7 dropbox enforcement); use '--mode rw'"
            ),
            Self::Unsupported(ShareMode::Rw) => {
                write!(f, "share mode 'rw' is supported")
            }
        }
    }
}

impl std::error::Error for ShareModeError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_display_roundtrip() {
        for (input, expected, canonical) in [
            ("rw", ShareMode::Rw, "rw"),
            ("RW", ShareMode::Rw, "rw"),
            ("  rW \n", ShareMode::Rw, "rw"),
            ("ro", ShareMode::Ro, "ro"),
            ("Ro", ShareMode::Ro, "ro"),
            ("drop", ShareMode::Drop, "drop"),
            ("DROP", ShareMode::Drop, "drop"),
        ] {
            let parsed = ShareMode::parse(input).expect("valid share mode");
            assert_eq!(parsed, expected);
            assert_eq!(parsed.as_str(), canonical);
            assert_eq!(parsed.to_string(), canonical);
            assert_eq!(canonical.parse::<ShareMode>().unwrap(), expected);
        }
        assert_eq!(ShareMode::default(), ShareMode::Rw);
    }

    #[test]
    fn parse_rejects_unknown_modes() {
        for bad in ["", "read-only", "write", "mirror", "r"] {
            let err = ShareMode::parse(bad).unwrap_err();
            assert_eq!(err, ShareModeError::Unknown(bad.to_string()));
            let msg = err.to_string();
            assert!(msg.contains("unknown share mode"), "{msg}");
            assert!(msg.contains("rw, ro, drop"), "{msg}");
        }
    }

    #[test]
    fn ensure_supported_fails_closed_on_ro_and_drop() {
        assert!(ShareMode::Rw.is_implemented());
        assert_eq!(ShareMode::Rw.ensure_supported(), Ok(()));

        assert!(!ShareMode::Ro.is_implemented());
        let ro_err = ShareMode::Ro.ensure_supported().unwrap_err();
        assert_eq!(ro_err, ShareModeError::Unsupported(ShareMode::Ro));
        assert!(ro_err.to_string().contains("Share 3/7"), "{ro_err}");
        assert!(ro_err.to_string().contains("--mode rw"), "{ro_err}");

        assert!(!ShareMode::Drop.is_implemented());
        let drop_err = ShareMode::Drop.ensure_supported().unwrap_err();
        assert_eq!(drop_err, ShareModeError::Unsupported(ShareMode::Drop));
        assert!(drop_err.to_string().contains("Share 3/7"), "{drop_err}");
        assert!(drop_err.to_string().contains("--mode rw"), "{drop_err}");
    }
}
