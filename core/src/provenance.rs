//! Original-author provenance for text writes (plan-provenance.md, card tk_1050ce7c phase 1).
//!
//! A text op's diamond-types agent name is device-bound — `d<16 hex>.<16 hex>` (the first 8 bytes
//! of the author's device id, then a random per-session u64) — so who wrote an op survives any
//! relay. When an Admin revokes device C it snapshots, per text doc, the seq end of C's ops it
//! holds ([`LateMark`]); C's ops past that snapshot are "late" and the revoker compensates them
//! (`Syncer::receive`). Honest-relay model: agent names aren't signed per op (SECURITY.md).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::identity::DeviceId;

/// Magic prefix of an encoded [`LateMarks`].
pub const LATE_MARKS_MAGIC: &str = "riftpipe-late-v1";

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

/// A compensation made but maybe not yet durable (see `Syncer::settle_late`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct PendingComp {
    pub path: String,
    /// `held[path]` before the compensation.
    pub prev: BTreeMap<String, u64>,
    /// The compensating doc's agent and the seq of its first compensating op.
    pub agent: String,
    pub seq: u64,
    /// [`content_fingerprint`] of the text right after the compensation: a restore that took the
    /// compensated FILE in as a fresh local edit (the record write was lost) still matches it.
    pub content: [u8; 32],
    /// `held[path]` right after the compensation: the device's ops it accounted for.
    pub ends: BTreeMap<String, u64>,
}

impl PendingComp {
    /// Whether `doc` holds this compensation: its first op, or — the file landed but its record
    /// didn't — exactly the compensated text over every op it accounted for. (The text alone
    /// isn't enough: a doc restored from before the late ops arrived reads the same.)
    pub fn landed_in(&self, doc: &crate::text::EgWalkerText) -> bool {
        doc.knows(&self.agent, self.seq as usize)
            || (content_fingerprint(&doc.content()) == self.content
                && self.ends.iter().all(|(agent, end)| *end == 0 || doc.knows(agent, *end as usize - 1)))
    }
}

/// The fingerprint a [`PendingComp`] keeps of a text (blake3 of its UTF-8 bytes).
pub fn content_fingerprint(text: &str) -> [u8; 32] {
    *blake3::hash(text.as_bytes()).as_bytes()
}

/// The revoker's view of one revoked device.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct LateMark {
    pub device: DeviceId,
    /// Per text path: per agent of `device`, the seq END (exclusive) already accounted for.
    /// A missing path/agent means 0 (every op of that agent there is late).
    pub held: BTreeMap<String, BTreeMap<String, u64>>,
    /// Per path in `held`: the origin of the doc its seqs count in. A doc replaced at the path
    /// (deleted then re-created, or an origin conflict adopting the other doc) restarts every
    /// agent's seqs, so `held` for an older origin counts for nothing.
    pub origins: BTreeMap<String, (String, u64)>,
    /// Oldest first.
    pub pending: Vec<PendingComp>,
}

/// Every [`LateMark`] this device holds for a board (persisted by the driver).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct LateMarks {
    pub marks: Vec<LateMark>,
}

impl LateMarks {
    /// `postcard((LATE_MARKS_MAGIC, self))`.
    pub fn encode(&self) -> Vec<u8> {
        postcard::to_allocvec(&(LATE_MARKS_MAGIC, self)).expect("encode")
    }
    /// Inverse of [`encode`](Self::encode); `None` on bad bytes or a different magic.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let (magic, marks): (String, LateMarks) = postcard::from_bytes(bytes).ok()?;
        (magic == LATE_MARKS_MAGIC).then_some(marks)
    }
    /// Drop every mark whose device `authorized` says is authorized again (re-granted).
    /// `true` if any was dropped.
    pub fn retain_revoked(&mut self, authorized: impl Fn(&DeviceId) -> bool) -> bool {
        let before = self.marks.len();
        self.marks.retain(|m| !authorized(&m.device));
        self.marks.len() != before
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::DeviceKey;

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
        assert!(crate::wal::valid_writer(&agent));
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

    #[test]
    fn late_marks_round_trip() {
        let mut held = BTreeMap::new();
        held.insert("card.md".to_string(), BTreeMap::from([(device_agent(&id(3), 1), 4u64)]));
        let m = LateMarks {
            marks: vec![LateMark {
                device: id(3),
                held,
                origins: BTreeMap::from([("card.md".to_string(), ("n1".to_string(), 0u64))]),
                pending: vec![PendingComp {
                    path: "card.md".into(),
                    prev: BTreeMap::from([("x".to_string(), 1u64)]),
                    agent: device_agent(&id(1), 9),
                    seq: 12,
                    content: content_fingerprint("hi"),
                    ends: BTreeMap::from([("y".to_string(), 2u64)]),
                }],
            }],
        };
        assert_eq!(LateMarks::decode(&m.encode()), Some(m.clone()));
        assert_eq!(LateMarks::decode(&postcard::to_allocvec(&("other", &m)).unwrap()), None);
        assert_eq!(LateMarks::decode(b"junk"), None);
    }

    #[test]
    fn retain_revoked_drops_regranted_devices() {
        let (id3, id4) = (id(3), id(4));
        let mark = |device| LateMark { device, held: BTreeMap::new(), origins: BTreeMap::new(), pending: Vec::new() };
        let mut m = LateMarks { marks: vec![mark(id3), mark(id4)] };
        assert!(m.retain_revoked(|d| *d == id3));
        assert_eq!(m.marks.len(), 1);
        assert_eq!(m.marks[0].device, id4);
        assert!(!m.retain_revoked(|d| *d == id3));
    }
}
