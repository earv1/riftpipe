//! Local, serverless persistence: OPFS, the file API and the event log.

/// Generic auto-capture shell hooking local OPFS mutations into the event log.
pub mod capture;
/// The generic append-only event log exposed to JS (logEvent/readEvents).
pub mod events;
/// The generic file API exposed to JS (readFile/writeFile/listDir).
pub mod file;
/// OPFS file-tree helpers — local, serverless persistence.
pub mod opfs;
