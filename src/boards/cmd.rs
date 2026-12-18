//! `riftpipe boards <verb>`: manage this device's local board list (`boards.toml`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::boards::list::{
    boards_root, config_dir, fallback_slug, is_valid_slug, list_path, AddError, BoardEntry,
    BoardList, Role,
};
use crate::boards::meta::{clean_name, read_name, write_board_md_if_absent, write_name_if_absent};
use crate::security::secrets::{read_secret_file, seal, seal_dir, unseal, SEALED_PREFIX};
use crate::sync::mesh::{decode_ticket, found_restricted_host, host_resumes, load_or_create_host, HOST_FILE, HOST_FILE_V2};
use crate::sync::status::{read_sync_status, SyncStatus};
use riftpipe_core::sync::board_meta::{records_topic, topic_fingerprint, topic_hex};
use riftpipe_core::sync::status::{link_summary, sync_health, RunBoard, SyncHealth, SyncHealthInputs};

pub const RUN_STATUS_FILE: &str = "boards-run.json";
/// Locked by `boards run` for its whole life (`control::hold_lock`), next to [`RUN_STATUS_FILE`]:
/// the single-instance guard, and how `boards status` tells a live run from a leftover file.
pub const RUN_LOCK_FILE: &str = "boards-run.lock";

#[derive(Serialize, Deserialize, Clone)]
pub struct BoardRunState {
    pub state: String, // "running" | "retrying"
    pub since: u64,
    pub error: Option<String>,
}

#[derive(Serialize, Deserialize, Default)]
pub struct RunStatus {
    pub pid: u32,
    /// When the status last changed (unix seconds).
    pub ts: u64,
    pub boards: BTreeMap<String, BoardRunState>,
}

/// Write `status` to `path` (`.tmp` + rename), stamped with `pid` and `ts = now_secs`, but only
/// when it differs from `last_written` (the previous write's unstamped bytes): an idle
/// `boards run` writes nothing. Returns whether it wrote.
pub fn write_run_status(
    path: &Path,
    status: &mut RunStatus,
    last_written: &mut Vec<u8>,
    now_secs: u64,
) -> std::io::Result<bool> {
    status.pid = std::process::id();
    status.ts = 0;
    let unstamped = serde_json::to_vec(&*status).map_err(std::io::Error::other)?;
    if unstamped == *last_written {
        return Ok(false);
    }
    status.ts = now_secs;
    let bytes = serde_json::to_vec_pretty(&*status).map_err(std::io::Error::other)?;
    let mut tmp_os = path.as_os_str().to_os_string();
    tmp_os.push(".tmp");
    let tmp = PathBuf::from(tmp_os);
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)?;
    *last_written = unstamped;
    Ok(true)
}

#[derive(Default)]
struct Flags {
    name: Option<String>,
    dir: Option<String>,
    access: Option<String>,
    as_slug: Option<String>,
    request_name: Option<String>,
    web: Option<String>,
    link_file: Option<String>,
    restricted: bool,
    json: bool,
    force: bool,
}

enum ParseResult {
    Ok(Flags, Vec<String>),
    Err(String),
}

fn allowed_flags(verb: &str) -> &'static [&'static str] {
    match verb {
        "list" => &["--json"],
        "host" => &["--name", "--dir", "--access"],
        "join" => &["--as", "--dir", "--restricted", "--request-name", "--link-file"],
        "remove" => &[],
        "link" => &["--web"],
        "status" => &["--json"],
        "alive" => &[],
        "reset-auth-mark" => &[],
        "delegate-claim" => &["--force"],
        "claim" => &["--force"],
        _ => &[],
    }
}

fn parse_flags(args: &[String], verb: &str) -> ParseResult {
    let allowed = allowed_flags(verb);
    let mut flags = Flags::default();
    let mut pos = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--restricted" | "--json" | "--force" | "--name" | "--dir" | "--access" | "--as"
            | "--request-name" | "--web" | "--link-file" => {
                if verb == "host" && a == "--restricted" {
                    return ParseResult::Err("use --access restricted".to_string());
                }
                if !allowed.contains(&a) {
                    return ParseResult::Err(format!("{verb} does not take {a}"));
                }
                if matches!(a, "--restricted" | "--json" | "--force") {
                    match a {
                        "--restricted" => flags.restricted = true,
                        "--json" => flags.json = true,
                        "--force" => flags.force = true,
                        _ => unreachable!(),
                    }
                } else {
                    let Some(val) = args.get(i + 1).cloned() else {
                        return ParseResult::Err(format!("{a} requires a value"));
                    };
                    match a {
                        "--name" => flags.name = Some(val),
                        "--dir" => flags.dir = Some(val),
                        "--access" => flags.access = Some(val),
                        "--as" => flags.as_slug = Some(val),
                        "--request-name" => flags.request_name = Some(val),
                        "--web" => flags.web = Some(val),
                        "--link-file" => flags.link_file = Some(val),
                        _ => unreachable!(),
                    }
                    i += 1;
                }
            }
            // `-` = read the value from stdin (`boards join -`), not a flag.
            "-" => pos.push(args[i].clone()),
            s if s.starts_with('-') => {
                return ParseResult::Err(format!("unknown flag {s}"));
            }
            _ => pos.push(args[i].clone()),
        }
        i += 1;
    }
    ParseResult::Ok(flags, pos)
}

fn print_usage() {
    eprintln!("usage: riftpipe boards <verb> [options]");
    eprintln!("  list [--json]                                         list boards on this device");
    eprintln!("  host <slug> [--name N] [--dir D] [--access M]         create/register a hosted board");
    eprintln!("  join (- | --link-file F | <link>) [--as S] [--dir D] [--restricted] [--request-name N]");
    eprintln!("                                                        join a board from a link or ticket: `-` reads it from");
    eprintln!("                                                        stdin, --link-file from a file; a <link> argument shows");
    eprintln!("                                                        in ps and shell history (it holds the board secret)");
    eprintln!("  remove <slug>                                         remove a board from this device's list");
    eprintln!("  link <slug> [--web <origin>]                          print a board's ticket or web link");
    eprintln!("  run                                                   keep every board on the list in sync");
    eprintln!("  status [--json] [<slug>]                              show running board sync status; --json: each listed");
    eprintln!("                                                        board's topic, link and sync health");
    eprintln!("  alive [<dir|slug>]                                    exit 0 iff `boards run` (or the peer on <dir>) is");
    eprintln!("                                                        running; silent, for liveness probes");
    eprintln!("  reset-auth-mark <slug>                                drop a stopped host's auth mark, to resume a restored");
    eprintln!("                                                        older trust log");
    eprintln!("  delegate-claim <slug> <device-id> [--force]         issue a claim delegation token (d1.…) for a peer");
    eprintln!("  claim <slug> [--force]                                claim a creator-bound board as its creator");
}

fn strip_trailing_slashes(p: PathBuf) -> PathBuf {
    p.components().collect()
}

fn resolve_target_dir(dir_flag: Option<String>, slug: &str) -> Result<PathBuf, String> {
    let raw = match dir_flag {
        Some(d) => PathBuf::from(d),
        None => boards_root().join(slug),
    };
    let abs = if raw.is_absolute() {
        raw
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(raw))
            .map_err(|e| format!("cannot resolve current directory: {e}"))?
    };
    Ok(strip_trailing_slashes(abs))
}

/// An OS advisory lock (`flock`) on `boards.toml.lock`. The kernel drops it when the holder
/// dies, so a lock file left behind by a crashed process never blocks anyone. The file itself
/// is never deleted (deleting it would let two holders lock different inodes).
struct BoardListLock {
    _file: std::fs::File,
}

impl BoardListLock {
    fn acquire(list_path: &Path) -> std::io::Result<Self> {
        Self::acquire_with_timeout(list_path, std::time::Duration::from_secs(5))
    }

    fn acquire_with_timeout(
        list_path: &Path,
        timeout: std::time::Duration,
    ) -> std::io::Result<Self> {
        if let Some(parent) = list_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
            }
        }
        let mut os = list_path.as_os_str().to_os_string();
        os.push(".lock");
        let lock_path = PathBuf::from(os);
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = opts.open(&lock_path)?;
        let deadline = std::time::Instant::now() + timeout;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Self { _file: file }),
                Err(std::fs::TryLockError::WouldBlock) => {
                    if std::time::Instant::now() >= deadline {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            format!("timed out waiting for lock {}", lock_path.display()),
                        ));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(std::fs::TryLockError::Error(e)) => return Err(e),
            }
        }
    }
}

/// `boards run`: seal every plaintext `link` (a join from before sealing) in the list at
/// `path`, under the list lock. The sealed list goes to `<path>.sealed-tmp` first; it is
/// reloaded, each link unsealed and compared, and only then renamed over the plaintext.
/// Returns the list as it now is on disk.
pub fn seal_list_links(path: &Path) -> std::io::Result<BoardList> {
    let _lock = BoardListLock::acquire(path)?;
    let list = BoardList::load(path)?;
    let is_plain = |link: &Option<String>| link.as_deref().is_some_and(|l| !l.starts_with(SEALED_PREFIX));
    if !list.boards.iter().any(|b| is_plain(&b.link)) {
        return Ok(list);
    }
    let mut sealed = list.clone();
    for entry in &mut sealed.boards {
        if let Some(link) = entry.link.as_mut().filter(|l| !l.starts_with(SEALED_PREFIX)) {
            *link = seal(link.as_bytes())?;
        }
    }
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(".sealed-tmp");
    let tmp = PathBuf::from(tmp);
    let _ = std::fs::remove_file(&tmp);
    let verified = sealed.save(&tmp).and_then(|()| {
        let back = BoardList::load(&tmp)?;
        let same = back == sealed
            && back.boards.len() == list.boards.len()
            && back.boards.iter().zip(&list.boards).all(|(b, orig)| match (&b.link, &orig.link) {
                (Some(s), Some(o)) if is_plain(&orig.link) => {
                    s.starts_with(SEALED_PREFIX) && unseal(s).is_ok_and(|plain| plain == o.as_bytes())
                }
                (s, o) => s == o,
            });
        if same {
            Ok(())
        } else {
            Err(std::io::Error::other(format!(
                "{}: the sealed copy didn't read back to the original — left the links in plaintext",
                path.display()
            )))
        }
    });
    if let Err(e) = verified.and_then(|()| std::fs::rename(&tmp, path)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(sealed)
}

fn role_str(role: Role) -> &'static str {
    match role {
        Role::Host => "host",
        Role::Join => "join",
    }
}

fn cmd_list(flags: Flags, pos: Vec<String>) -> i32 {
    if !pos.is_empty() {
        print_usage();
        return 2;
    }
    let list = match BoardList::load(&list_path()) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[riftpipe] boards: {e}");
            return 1;
        }
    };
    if list.boards.is_empty() {
        eprintln!("no boards on this device yet — riftpipe boards host <slug> | join <link>");
        return 0;
    }
    let mut entries: Vec<&BoardEntry> = list.boards.iter().collect();
    entries.sort_by(|a, b| a.slug.cmp(&b.slug));
    for entry in entries {
        let name = read_name(&entry.dir).or_else(|| entry.name.clone());
        let role = role_str(entry.role);
        if flags.json {
            let obj = serde_json::json!({
                "slug": entry.slug,
                "name": name,
                "role": role,
                "dir": entry.dir,
            });
            println!("{obj}");
        } else {
            let display_name = name.as_deref().unwrap_or("(no name yet)");
            println!(
                "{:<20} {}  {}  {}",
                entry.slug,
                display_name,
                role,
                entry.dir.display()
            );
        }
    }
    0
}

fn cmd_host(flags: Flags, pos: Vec<String>) -> i32 {
    let [slug] = pos.as_slice() else {
        print_usage();
        return 2;
    };
    if !is_valid_slug(slug) {
        eprintln!("{}", AddError::InvalidSlug(slug.clone()));
        return 2;
    }
    let access = match flags.access.as_deref().map(|a| (a, riftpipe_core::security::epoch::AccessMode::parse(a))) {
        None => None,
        Some((_, Some(mode))) => Some(mode),
        Some((a, None)) => {
            eprintln!("[riftpipe] --access must be restricted, viewer or editor (got {a:?})");
            return 2;
        }
    };
    let name_raw = flags.name.as_deref().unwrap_or(slug);
    let name = match clean_name(name_raw) {
        Ok(n) => n,
        Err(e) => {
            eprintln!("[riftpipe] {e}");
            return 2;
        }
    };
    let dir = match resolve_target_dir(flags.dir, slug) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("[riftpipe] boards: {e}");
            return 1;
        }
    };

    let lp = list_path();
    let _lock = match BoardListLock::acquire(&lp) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[riftpipe] boards: {e}");
            return 1;
        }
    };
    let mut list = match BoardList::load(&lp) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[riftpipe] boards: {e}");
            return 1;
        }
    };
    let entry = BoardEntry {
        slug: slug.clone(),
        dir: dir.clone(),
        role: Role::Host,
        access: flags.access,
        restricted: false,
        request_name: None,
        link: None,
        name: Some(name.clone()),
    };
    if let Err(e) = list.add(entry) {
        eprintln!("{e}");
        return 1;
    }

    if let Err(e) = std::fs::create_dir_all(&dir) {
        eprintln!("[riftpipe] boards: {e}");
        return 1;
    }
    // Sealed before anything else writes a secret into the dir.
    if let Err(e) = seal_dir(&dir) {
        eprintln!("[riftpipe] boards: {e}");
        return 1;
    }
    if let Err(e) = write_name_if_absent(&dir, &name).and_then(|_| {
        write_board_md_if_absent(&dir, &read_name(&dir).unwrap_or(name))
    }) {
        eprintln!("[riftpipe] boards: {e}");
        return 1;
    }
    let minted = !host_resumes(&dir, false);
    if let Err(e) = load_or_create_host(&dir, false) {
        eprintln!("[riftpipe] boards: {e}");
        return 1;
    }
    // A new board with access control gets its founder's trust state now, so `boards run`
    // resumes it; an existing board keeps whatever trust log it has (or lacks).
    if let (Some(mode), true) = (access, minted) {
        if let Err(e) = found_restricted_host(&dir, mode) {
            // Unfounded: drop the minted board, so a rerun mints and founds a new one.
            let _ = std::fs::remove_file(dir.join(HOST_FILE));
            let _ = std::fs::remove_file(dir.join(HOST_FILE_V2));
            eprintln!("[riftpipe] boards: {e}");
            return 1;
        }
    }
    if let Err(e) = list.save(&lp) {
        eprintln!("[riftpipe] boards: {e}");
        return 1;
    }

    println!(
        "hosting board “{slug}” in {} — riftpipe boards run keeps it in sync",
        dir.display()
    );
    0
}

fn slug_from_link(link: &str, topic: &[u8; 32], as_slug: Option<String>) -> String {
    if let Some(s) = as_slug {
        return s;
    }
    if let Ok(parsed) = url::Url::parse(link) {
        if let Some((_, b)) = parsed.query_pairs().find(|(k, _)| k == "b") {
            if is_valid_slug(&b) {
                return b.into_owned();
            }
        }
    }
    fallback_slug(topic)
}

/// Where `boards join` takes its link from. The argument form leaks: any user on the machine
/// sees argv in `ps`, and the shell keeps it in its history. Stdin and a file don't.
enum LinkSource {
    Stdin,
    File(String),
    Arg(String),
}

impl LinkSource {
    fn of(flags: &Flags, pos: &[String]) -> Option<LinkSource> {
        match (pos, &flags.link_file) {
            ([dash], None) if dash == "-" => Some(LinkSource::Stdin),
            ([], Some(f)) => Some(LinkSource::File(f.clone())),
            ([link], None) => Some(LinkSource::Arg(link.clone())),
            _ => None,
        }
    }

    /// The link (stdin: its first non-blank line), whitespace trimmed; Err = why it couldn't be
    /// read (never the link).
    fn read(self) -> Result<String, String> {
        let text = match self {
            // The first non-blank line, so a pasted link needs only Enter (no ^D).
            LinkSource::Stdin => {
                use std::io::{BufRead, IsTerminal};
                let stdin = std::io::stdin();
                if stdin.is_terminal() {
                    eprintln!("paste the board link, then Enter:");
                }
                let mut line = String::new();
                loop {
                    line.clear();
                    let n = stdin.lock().read_line(&mut line).map_err(|e| format!("reading the link from stdin: {e}"))?;
                    if n == 0 || !line.trim().is_empty() {
                        break line;
                    }
                }
            }
            LinkSource::File(f) => std::fs::read_to_string(&f).map_err(|e| format!("reading the link from {f}: {e}"))?,
            LinkSource::Arg(link) => {
                eprintln!(
                    "[riftpipe] boards: note — a link given as an argument shows in ps and shell history; \
                     `riftpipe boards join - …` reads it from stdin, `--link-file F` from a file"
                );
                link
            }
        };
        Ok(text.trim().to_string())
    }
}

fn cmd_join(flags: Flags, pos: Vec<String>) -> i32 {
    let Some(source) = LinkSource::of(&flags, &pos) else {
        print_usage();
        return 2;
    };
    let link = match source.read() {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[riftpipe] boards: {e}");
            return 1;
        }
    };
    let link = link.as_str();
    let ticket = link.rsplit('#').next().unwrap_or(link);
    let Some(decoded) = decode_ticket(ticket) else {
        eprintln!("not a board link");
        return 2;
    };
    let slug = slug_from_link(link, &decoded.board.topic(), flags.as_slug);
    let dir = match resolve_target_dir(flags.dir, &slug) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("[riftpipe] boards: {e}");
            return 1;
        }
    };

    let lp = list_path();
    let _lock = match BoardListLock::acquire(&lp) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[riftpipe] boards: {e}");
            return 1;
        }
    };
    let mut list = match BoardList::load(&lp) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[riftpipe] boards: {e}");
            return 1;
        }
    };
    // `add` checks slug, folder and link in that order. Stored links are sealed (a fresh
    // nonce each time), so its link check can't compare them: the entry goes in without
    // one, the plaintext links are compared here, then the sealed link is set.
    let entry = BoardEntry {
        slug: slug.clone(),
        dir: dir.clone(),
        role: Role::Join,
        access: None,
        restricted: flags.restricted,
        request_name: flags.request_name,
        link: None,
        name: None,
    };
    if let Err(e) = list.add(entry) {
        eprintln!("{e}");
        return 1;
    }
    // A link that won't open can't match.
    if let Some(existing) = list.boards.iter().find(|b| {
        b.link.as_deref().and_then(|l| unseal(l).ok()).as_deref() == Some(ticket.as_bytes())
    }) {
        eprintln!("{}", AddError::SameLink { slug: existing.slug.clone() });
        return 1;
    }
    let sealed_link = match seal(ticket.as_bytes()) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[riftpipe] boards: sealing the link: {e}");
            return 1;
        }
    };
    if let Some(added) = list.boards.iter_mut().find(|b| b.slug == slug) {
        added.link = Some(sealed_link);
    }

    if let Err(e) = std::fs::create_dir_all(&dir) {
        eprintln!("[riftpipe] boards: {e}");
        return 1;
    }
    // Sealed before anything else writes a secret into the dir.
    if let Err(e) = seal_dir(&dir) {
        eprintln!("[riftpipe] boards: {e}");
        return 1;
    }
    if let Err(e) = list.save(&lp) {
        eprintln!("[riftpipe] boards: {e}");
        return 1;
    }

    println!(
        "joined board “{slug}” in {} — riftpipe boards run keeps it in sync",
        dir.display()
    );
    0
}

fn cmd_remove(flags: Flags, pos: Vec<String>) -> i32 {
    let _ = flags;
    let [slug] = pos.as_slice() else {
        print_usage();
        return 2;
    };
    let lp = list_path();
    let _lock = match BoardListLock::acquire(&lp) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[riftpipe] boards: {e}");
            return 1;
        }
    };
    let mut list = match BoardList::load(&lp) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[riftpipe] boards: {e}");
            return 1;
        }
    };
    let Some(removed) = list.remove(slug) else {
        eprintln!("no board “{slug}” on this device");
        return 1;
    };
    if let Err(e) = list.save(&lp) {
        eprintln!("[riftpipe] boards: {e}");
        return 1;
    }
    println!(
        "removed “{slug}” from this device's list; its files stay in {}",
        removed.dir.display()
    );
    0
}

fn ticket_sidecar_path(dir: &Path) -> PathBuf {
    let clean = strip_trailing_slashes(dir.to_path_buf());
    let mut os = clean.into_os_string();
    os.push(".ticket");
    PathBuf::from(os)
}

fn cmd_link(flags: Flags, pos: Vec<String>) -> i32 {
    let [slug] = pos.as_slice() else {
        print_usage();
        return 2;
    };
    let list = match BoardList::load(&list_path()) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[riftpipe] boards: {e}");
            return 1;
        }
    };
    let Some(entry) = list.get(slug) else {
        eprintln!("no board “{slug}” on this device");
        return 1;
    };
    let ticket = match entry.role {
        Role::Host => {
            let sidecar = ticket_sidecar_path(&entry.dir);
            match read_secret_file(&sidecar) {
                Ok(Some(t)) => {
                    let trimmed = String::from_utf8_lossy(&t).trim().to_string();
                    if trimmed.is_empty() {
                        eprintln!("no ticket yet — run riftpipe boards run first");
                        return 1;
                    }
                    trimmed
                }
                Ok(None) => {
                    eprintln!("no ticket yet — run riftpipe boards run first");
                    return 1;
                }
                Err(e) => {
                    eprintln!("[riftpipe] boards: {e}");
                    return 1;
                }
            }
        }
        Role::Join => match entry.link.as_deref() {
            Some(l) => match unseal(l) {
                Ok(plain) => String::from_utf8_lossy(&plain).into_owned(),
                Err(e) => {
                    eprintln!("[riftpipe] boards: {slug}'s link: {e}");
                    return 1;
                }
            },
            None => {
                eprintln!("no ticket yet — run riftpipe boards run first");
                return 1;
            }
        },
    };

    if let Some(origin) = flags.web {
        let origin = origin.trim_end_matches('/');
        println!("{origin}/?b={slug}#{ticket}");
    } else {
        println!("{ticket}");
    }
    0
}

/// `boards status --json`'s answer: `boards run`'s liveness and every listed board's report.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StatusReport {
    /// This report's format; 1.
    pub version: u32,
    /// Unix seconds when it was made.
    pub now: u64,
    pub run: RunReport,
    pub boards: Vec<BoardStatusReport>,
}

/// `boards run` as `boards status --json` sees it.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunReport {
    /// A process holds [`RUN_LOCK_FILE`].
    pub alive: bool,
    /// From [`RUN_STATUS_FILE`]; `None` without one (a stale file keeps its dead pid).
    pub pid: Option<u32>,
    /// When [`RUN_STATUS_FILE`] last changed (unix seconds).
    pub ts: Option<u64>,
}

/// One listed board in `boards status --json`. Reads files and locks only: no network, no secret.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BoardStatusReport {
    pub slug: String,
    /// Its synced `riftpipe-board.toml` name, else the list's cached one.
    pub name: Option<String>,
    pub dir: PathBuf,
    pub role: Role,
    /// 64 lowercase hex, from the dir's records (`board_meta::records_topic`); `None` before its
    /// first sync here.
    pub topic: Option<String>,
    /// The topic's first 8 hex chars (`board_meta::topic_fingerprint`).
    pub fingerprint: Option<String>,
    /// A process holds the dir's peer lock.
    pub peer_running: bool,
    pub health: SyncHealth,
    /// The dir's `.riftpipe-sync.json`, as written.
    pub sync: Option<SyncStatus>,
    /// Its entry in [`RUN_STATUS_FILE`].
    pub run: Option<BoardRunState>,
}

/// The topic of the board synced at `dir`, from its records dir's entry names.
fn dir_topic(dir: &Path) -> Option<[u8; 32]> {
    let names: Vec<String> = std::fs::read_dir(dir.join(crate::sync::tree::SYNC_DIR))
        .ok()?
        .filter_map(|e| {
            let e = e.ok()?;
            e.file_type().ok()?.is_dir().then(|| e.file_name().into_string().ok())?
        })
        .collect();
    records_topic(names.iter().map(String::as_str))
}

fn board_status_report(entry: &BoardEntry, run_alive: bool, run: Option<&RunStatus>, now: u64) -> BoardStatusReport {
    let dir = &entry.dir;
    let sync = read_sync_status(dir);
    let peer_running = crate::sync::control::peer_running(dir);
    let run_board = run.and_then(|r| r.boards.get(&entry.slug)).cloned();
    let health = sync_health(&SyncHealthInputs {
        board: &entry.slug,
        listed: true,
        peer_running,
        file: sync.as_ref(),
        run_alive,
        run_board: run_board.as_ref().map(|b| RunBoard { state: &b.state, error: b.error.as_deref() }),
        now,
    });
    let topic = dir_topic(dir);
    BoardStatusReport {
        slug: entry.slug.clone(),
        name: read_name(dir).or_else(|| entry.name.clone()),
        dir: dir.clone(),
        role: entry.role,
        topic: topic.as_ref().map(topic_hex),
        fingerprint: topic.as_ref().map(topic_fingerprint),
        peer_running,
        health,
        sync,
        run: run_board,
    }
}

fn read_run_status(path: &Path) -> Result<RunStatus, String> {
    let text = std::fs::read_to_string(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            "riftpipe boards run isn't running here".to_string()
        } else {
            format!("[riftpipe] boards: {e}")
        }
    })?;
    serde_json::from_str(&text).map_err(|e| format!("[riftpipe] boards: {e}"))
}

/// `status [--json] [<slug>]`. Plain: `boards run`'s boards from [`RUN_STATUS_FILE`], each with
/// its link; `--json`: a [`StatusReport`] of every listed board, whether or not `boards run` runs.
/// A `<slug>` keeps that board only.
fn cmd_status(flags: Flags, pos: Vec<String>) -> i32 {
    let only = match pos.as_slice() {
        [] => None,
        [slug] => Some(slug.as_str()),
        _ => {
            print_usage();
            return 2;
        }
    };
    let list = match BoardList::load(&list_path()) {
        Ok(l) => l,
        Err(e) if only.is_some() || flags.json => {
            eprintln!("[riftpipe] boards: {e}");
            return 1;
        }
        Err(_) => BoardList::new(),
    };
    if let Some(slug) = only {
        if list.get(slug).is_none() {
            eprintln!("no board “{slug}” on this device");
            return 1;
        }
    }
    let path = config_dir().join(RUN_STATUS_FILE);
    let run_alive = crate::sync::control::lock_held(&config_dir().join(RUN_LOCK_FILE));
    let now = crate::sync::control::unix_now_secs();
    if flags.json {
        let run = read_run_status(&path).ok();
        let report = StatusReport {
            version: 1,
            now,
            run: RunReport { alive: run_alive, pid: run.as_ref().map(|r| r.pid), ts: run.as_ref().map(|r| r.ts) },
            boards: list
                .boards
                .iter()
                .filter(|e| only.is_none_or(|s| e.slug == s))
                .map(|e| board_status_report(e, run_alive, run.as_ref(), now))
                .collect(),
        };
        return match serde_json::to_string_pretty(&report) {
            Ok(text) => {
                println!("{text}");
                0
            }
            Err(e) => {
                eprintln!("[riftpipe] boards: {e}");
                1
            }
        };
    }
    let status = match read_run_status(&path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    println!("boards run pid {}, last change {}s ago", status.pid, now.saturating_sub(status.ts));
    if !run_alive {
        eprintln!("stale — boards run isn't running (pid {} exited)", status.pid);
    }
    // Each listed board's link, from its dir's `.riftpipe-sync.json` (none when it has no file) and
    // whether a peer still holds the dir's lock.
    let dirs: BTreeMap<&str, &Path> = list.boards.iter().map(|e| (e.slug.as_str(), e.dir.as_path())).collect();
    for (slug, b) in status.boards.iter().filter(|(s, _)| only.is_none_or(|o| s.as_str() == o)) {
        let since_ago = now.saturating_sub(b.since);
        let link = dirs
            .get(slug.as_str())
            .and_then(|d| Some((read_sync_status(d)?, crate::sync::control::peer_running(d))))
            .map(|(s, running)| format!(" — {}", link_summary(&s, running, now)))
            .unwrap_or_default();
        match &b.error {
            Some(err) => println!("{:<20} {} since {}s, error: {err}{link}", slug, b.state, since_ago),
            None => println!("{:<20} {} since {}s{link}", slug, b.state, since_ago),
        }
    }
    0
}

/// `alive [<dir|slug>]`: exit 0 iff a live process holds the lock — `boards run`'s
/// [`RUN_LOCK_FILE`], or with an argument the peer lock of that board dir
/// (`control::PEER_LOCK_FILE`). Silent, no network, and only touches the lock file (a slug also
/// reads the board list): cheap enough for a k8s exec probe every few seconds, and it works from
/// any process sharing the filesystem, e.g. a sidecar container on the same volume.
fn cmd_alive(pos: Vec<String>) -> i32 {
    let alive = match pos.as_slice() {
        [] => crate::sync::control::lock_held(&config_dir().join(RUN_LOCK_FILE)),
        [dir] => crate::sync::control::peer_running(&crate::boards::list::resolve_dir(dir)),
        _ => {
            print_usage();
            return 2;
        }
    };
    if alive { 0 } else { 1 }
}

/// Why `dir`'s peer counts as running: it holds `dir`'s `control::PEER_LOCK_FILE` for its whole
/// session. A state file with no holder is a dead peer's leftover (a crash, or a restored backup).
fn running_peer(dir: &Path) -> Option<String> {
    use crate::sync::control::{peer_running, read_state, PEER_LOCK_FILE};
    if !peer_running(dir) {
        return None;
    }
    let pid = read_state(dir)
        .and_then(|s| s.get("pid").and_then(|v| v.as_u64()))
        .map(|p| format!("pid {p}, "))
        .unwrap_or_default();
    Some(format!("{pid}holding {PEER_LOCK_FILE}"))
}

/// `reset-auth-mark <slug>`: drop the auth.state high-water mark from a hosted board's
/// `.riftpipe-host` (`mesh::drop_auth_mark`), so a restricted host resumes a trust log restored
/// from an older backup. Refused while the board's peer is running.
fn cmd_reset_auth_mark(flags: Flags, pos: Vec<String>) -> i32 {
    let _ = flags;
    let [slug] = pos.as_slice() else {
        print_usage();
        return 2;
    };
    let list = match BoardList::load(&list_path()) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[riftpipe] boards: {e}");
            return 1;
        }
    };
    let Some(entry) = list.get(slug) else {
        eprintln!("no board “{slug}” on this device");
        return 1;
    };
    let host_file = if entry.dir.join(HOST_FILE_V2).exists() {
        entry.dir.join(HOST_FILE_V2)
    } else {
        entry.dir.join(HOST_FILE)
    };
    if let Some(why) = running_peer(&entry.dir) {
        eprintln!(
            "“{slug}”'s peer is running ({why}) — stop it first: a running host records the mark again on its next save"
        );
        return 1;
    }
    match crate::sync::mesh::drop_auth_mark(&entry.dir) {
        Ok(0) => {
            println!("no auth mark in {} — nothing to remove", host_file.display());
            0
        }
        Ok(mark) => {
            println!(
                "removed the auth mark ({mark} items) from {} — the next start accepts the trust log on disk; \
                 redo any revoke made after that copy was saved",
                host_file.display()
            );
            0
        }
        Err(e) => {
            eprintln!("[riftpipe] boards: {e}");
            1
        }
    }
}
fn parse_device_id(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 || !s.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

fn lookup_board_entry(slug: &str) -> Result<BoardEntry, i32> {
    let list = match BoardList::load(&list_path()) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[riftpipe] boards: {e}");
            return Err(1);
        }
    };
    let Some(entry) = list.get(slug).cloned() else {
        eprintln!("no board “{slug}” on this device");
        return Err(1);
    };
    Ok(entry)
}

fn cmd_delegate_claim(flags: Flags, pos: Vec<String>) -> i32 {
    let [slug, id] = pos.as_slice() else {
        print_usage();
        return 2;
    };
    let Some(target) = parse_device_id(id) else {
        eprintln!("[riftpipe] boards: invalid device-id (expected 64 hex chars)");
        return 2;
    };
    let Ok(entry) = lookup_board_entry(slug) else { return 1 };
    if entry.role != Role::Host {
        eprintln!("“{slug}” is a joined board — only the host creator can delegate claims");
        return 1;
    }
    match crate::sync::mesh::delegate_claim_dir(&entry.dir, target, flags.force) {
        Ok(token) => {
            println!("{token}");
            0
        }
        Err(e) => {
            eprintln!("[riftpipe] boards: {e}");
            1
        }
    }
}

fn cmd_claim(flags: Flags, pos: Vec<String>) -> i32 {
    let [slug] = pos.as_slice() else {
        print_usage();
        return 2;
    };
    let Ok(entry) = lookup_board_entry(slug) else { return 1 };
    if entry.role != Role::Host {
        eprintln!("“{slug}” is a joined board — only the host creator can claim");
        return 1;
    }
    match crate::sync::mesh::claim_dir(&entry.dir, flags.force) {
        Ok(true) => {
            println!("queued claim for “{slug}”");
            0
        }
        Ok(false) => {
            println!("claimed board “{slug}”");
            0
        }
        Err(e) => {
            eprintln!("[riftpipe] boards: {e}");
            1
        }
    }
}


/// Dispatch `riftpipe boards <verb> …` (`args[0]` = binary, `args[1]` = "boards").
pub fn run(args: &[String]) -> i32 {
    let Some(verb) = args.get(2).map(String::as_str) else {
        print_usage();
        return 2;
    };
    if !matches!(verb, "list" | "host" | "join" | "remove" | "link" | "status" | "alive" | "reset-auth-mark" | "delegate-claim" | "claim") {
        print_usage();
        return 2;
    }
    let (flags, pos) = match parse_flags(&args[3..], verb) {
        ParseResult::Ok(f, p) => (f, p),
        ParseResult::Err(msg) => {
            eprintln!("[riftpipe] boards: {msg}");
            print_usage();
            return 2;
        }
    };
    match verb {
        "list" => cmd_list(flags, pos),
        "host" => cmd_host(flags, pos),
        "join" => cmd_join(flags, pos),
        "remove" => cmd_remove(flags, pos),
        "link" => cmd_link(flags, pos),
        "status" => cmd_status(flags, pos),
        "alive" => cmd_alive(pos),
        "reset-auth-mark" => cmd_reset_auth_mark(flags, pos),
        "delegate-claim" => cmd_delegate_claim(flags, pos),
        "claim" => cmd_claim(flags, pos),
        _ => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn resolve_target_dir_absolutizes_and_strips_trailing_slashes() {
        let _g = ENV_LOCK.lock().unwrap();
        let cwd = std::env::current_dir().unwrap();

        // Relative --dir with trailing slashes -> absolute, no trailing slash
        let d = resolve_target_dir(Some("rel/board///".into()), "alpha").unwrap();
        assert!(d.is_absolute(), "expected absolute: {d:?}");
        assert_eq!(d, cwd.join("rel/board"));
        assert_eq!(
            ticket_sidecar_path(&d),
            cwd.join("rel/board.ticket")
        );

        // Absolute --dir with trailing slash -> no trailing slash, sidecar outside dir
        let abs = resolve_target_dir(Some("/tmp/myboard/".into()), "alpha").unwrap();
        assert_eq!(abs, PathBuf::from("/tmp/myboard"));
        assert_eq!(
            ticket_sidecar_path(&abs),
            PathBuf::from("/tmp/myboard.ticket")
        );

        // Relative RIFTPIPE_BOARDS_DIR -> absolutized
        let prev = std::env::var_os("RIFTPIPE_BOARDS_DIR");
        std::env::set_var("RIFTPIPE_BOARDS_DIR", "rel-boards/");
        let from_env = resolve_target_dir(None, "beta").unwrap();
        match prev {
            Some(v) => std::env::set_var("RIFTPIPE_BOARDS_DIR", v),
            None => std::env::remove_var("RIFTPIPE_BOARDS_DIR"),
        }
        assert!(from_env.is_absolute(), "expected absolute: {from_env:?}");
        assert_eq!(from_env, cwd.join("rel-boards/beta"));
    }

    #[test]
    fn parse_flags_rejects_unsupported_flags_per_verb() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();

        match parse_flags(&s(&["alpha", "--restricted"]), "host") {
            ParseResult::Err(msg) => assert_eq!(msg, "use --access restricted"),
            _ => panic!("expected error"),
        }
        for (verb, flag) in [
            ("host", "--json"),
            ("host", "--as"),
            ("join", "--access"),
            ("join", "--web"),
            ("list", "--dir"),
            ("remove", "--dir"),
            ("link", "--name"),
            ("status", "--dir"),
            ("reset-auth-mark", "--dir"),
        ] {
            match parse_flags(&s(&[flag, "val"]), verb) {
                ParseResult::Err(msg) => {
                    assert!(msg.contains(verb), "msg={msg}");
                    assert!(msg.contains(flag), "msg={msg}");
                }
                _ => panic!("expected {verb} {flag} to fail"),
            }
        }
    }

    /// `boards-run.json` is rewritten only when a board's state changes, not on every tick.
    #[test]
    fn write_run_status_writes_only_on_change() {
        let dir = std::env::temp_dir().join(format!("riftpipe-run-status-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(RUN_STATUS_FILE);
        let mut status = RunStatus::default();
        let mut last = Vec::new();
        assert!(write_run_status(&path, &mut status, &mut last, 100).unwrap(), "first write");
        assert!(!write_run_status(&path, &mut status, &mut last, 105).unwrap(), "same state, later tick");
        let read = |p: &Path| serde_json::from_str::<RunStatus>(&std::fs::read_to_string(p).unwrap()).unwrap();
        assert_eq!(read(&path).ts, 100);

        let running = BoardRunState { state: "running".into(), since: 103, error: None };
        status.boards.insert("a".into(), running);
        assert!(write_run_status(&path, &mut status, &mut last, 110).unwrap(), "a board started");
        assert!(!write_run_status(&path, &mut status, &mut last, 115).unwrap());
        let on_disk = read(&path);
        assert_eq!((on_disk.ts, on_disk.pid, on_disk.boards["a"].since), (110, std::process::id(), 103));
        assert!(!dir.join(format!("{RUN_STATUS_FILE}.tmp")).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A peer holding the dir's lock is running, with or without a state file; a state file
    /// with no holder isn't.
    #[test]
    fn running_peer_follows_the_peer_lock() {
        use crate::sync::control::{lock_peer, STATE_FILE};
        let dir = std::env::temp_dir().join(format!("riftpipe-running-peer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(running_peer(&dir), None, "nothing there");
        std::fs::write(dir.join(STATE_FILE), r#"{"pid":42,"updatedAt":1}"#).unwrap();
        assert_eq!(running_peer(&dir), None, "a dead peer's leftover");
        let held = lock_peer(&dir).unwrap();
        let why = running_peer(&dir).expect("lock held");
        assert!(why.contains("pid 42"), "{why}");
        std::fs::remove_file(dir.join(STATE_FILE)).unwrap();
        assert!(running_peer(&dir).is_some(), "an open board's peer writes no state file");
        drop(held);
        assert_eq!(running_peer(&dir), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn board_list_lock_blocks_and_releases() {
        let dir = std::env::temp_dir().join(format!("riftpipe-lock-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let lp = dir.join("boards.toml");

        let guard = BoardListLock::acquire(&lp).unwrap();
        assert!(dir.join("boards.toml.lock").exists());

        // Second acquire times out while held
        let err = BoardListLock::acquire_with_timeout(
            &lp,
            std::time::Duration::from_millis(60),
        )
        .err()
        .expect("should time out while lock held");
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);

        drop(guard);
        assert!(dir.join("boards.toml.lock").exists(), "the lock file is never deleted");

        // Re-acquire succeeds after drop
        let _guard2 = BoardListLock::acquire(&lp).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_stale_lock_file_from_a_crashed_holder_does_not_block() {
        let dir = std::env::temp_dir().join(format!("riftpipe-lock-stale-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let lp = dir.join("boards.toml");
        // What a SIGKILLed holder leaves: the file exists, nobody holds the lock.
        std::fs::write(dir.join("boards.toml.lock"), "12345\n").unwrap();
        let _guard =
            BoardListLock::acquire_with_timeout(&lp, std::time::Duration::from_millis(200))
                .expect("a leftover lock file must not block");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
