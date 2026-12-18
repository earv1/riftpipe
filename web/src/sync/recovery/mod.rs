//! Checked IndexedDB state, serialized with the OPFS recovery operations for one board.

mod fenced_read;
mod idb;
mod locks;
mod text;

#[cfg(test)]
mod tests;

pub(crate) use fenced_read::{app_read_waiting, read_fenced_text};
#[allow(unused_imports)]
pub(crate) use fenced_read::read_fenced_text_with_hooks;
#[cfg(test)]
pub(crate) use fenced_read::{in_flight_empty, unlocked_read_fallbacks, unlocked_read_hits};

pub(crate) use idb::{bump_record_token, RecordTokenChange};
#[cfg(test)]
pub(crate) use idb::{
    abort_next_write, put_ledger_as_sibling, put_unreadable_ledger_as_sibling, record_token_reads,
};

pub(crate) use locks::{
    describe_error, late_lock_name, older_build_present, v2_lock_name, wake_siblings,
    with_recovery_lock, RecoveryLock, WakeListener,
};
#[allow(unused_imports)]
pub(crate) use locks::older_build_present_in;

pub(crate) use text::{SessionRebirths, TextInput, TextOutcome, AWAITING_COMPENSATOR};
#[allow(unused_imports)]
pub(crate) use text::TextBarrier;
#[cfg(test)]
pub(crate) use text::stop_after;
