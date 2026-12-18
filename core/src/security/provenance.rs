//! Original-author provenance for text writes (maintainer/plans/plan-provenance.md, card tk_1050ce7c phase 1).
//!
//! A text op's diamond-types agent name is device-bound — `d<16 hex>.<16 hex>` (the first 8 bytes
//! of the author's device id, then a random per-session u64) — so who wrote an op survives any
//! relay. When an Admin revokes device C it snapshots, per text doc, the seq end of C's ops it
//! holds ([`crate::sync::recovery::LateCut`]); C's ops past that snapshot are "late" and the revoker
//! plans their compensation in a recoverable text intent. Honest-relay model: agent names aren't signed per op (SECURITY.md).

use crate::security::identity::DeviceId;

/// `d` + 16 lowercase hex digits of `device[..8]` (17 chars): the agent-name prefix naming `device`.
pub fn device_tag(device: &DeviceId) -> String {
    let hex: String = device[..8].iter().map(|b| format!("{b:02x}")).collect();
    format!("d{hex}")
}

/// A device-bound agent name: `<device_tag>.<session as 16 lowercase hex>` (34 chars, a valid
/// `.wal` writer id). `session` must be random per Syncer (two sessions of one device must never
/// share an agent).
pub fn device_agent(device: &DeviceId, session: u64) -> String {
    format!("{}.{session:016x}", device_tag(device))
}

/// The device tag an agent name carries: `Some(&agent[..17])` iff `agent` is at least 18 bytes,
/// starts with `d`, bytes 1..17 are lowercase hex (`0-9a-f`), and byte 17 is `.`. Anything else
/// (legacy `n…`/`g…`/`p…` agents, test names) is `None`: never attributed, never compensated.
pub fn agent_tag(agent: &str) -> Option<&str> {
    let b = agent.as_bytes();
    if b.len() < 18 || b[0] != b'd' || b[17] != b'.' {
        return None;
    }
    if !b[1..17].iter().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    Some(&agent[..17])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::identity::DeviceKey;

    fn id(n: u8) -> DeviceId {
        DeviceKey::from_seed(&[n; 32]).id()
    }

    #[test]
    fn device_agent_shape() {
        let id = id(3);
        let agent = device_agent(&id, 0xdead_beef);
        assert_eq!(agent.len(), 34);
        assert!(agent.starts_with(&device_tag(&id)));
        assert!(agent.ends_with(".00000000deadbeef"));
        assert!(crate::file_types::wal::valid_writer(&agent));
    }

    #[test]
    fn agent_tag_parses_device_agents_only() {
        let id = id(3);
        assert_eq!(agent_tag(&device_agent(&id, 7)), Some(device_tag(&id).as_str()));
        let reborn = format!("{}~3", device_agent(&id, 7));
        assert_eq!(agent_tag(&reborn), Some(device_tag(&id).as_str()));
        for a in [
            "n0123456789abcdef",
            "g0123456789abcdef",
            "p0123456789abcdef",
            "t1",
            "dXYZ",
            "d0123456789ABCDEF.0",
            "d0123456789abcdef",
        ] {
            assert_eq!(agent_tag(a), None, "{a}");
        }
    }
}
