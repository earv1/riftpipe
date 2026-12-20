//! `riftpipe boards <verb>`: manage this device's local board list (`boards.toml`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use riftpipe::boards::list::{
    boards_root, config_dir, fallback_slug, is_valid_slug, list_path, AddError, BoardEntry,
    BoardList, BoardListLock, Role,
};
use riftpipe::boards::meta::{clean_name, read_name, write_board_md_if_absent, write_name_if_absent};
use riftpipe::boards::run::{
    board_status_report, read_run_status, RunReport, StatusReport, RUN_LOCK_FILE, RUN_STATUS_FILE,
};
use riftpipe::security::secrets::{read_secret_file, seal, seal_dir, unseal};
use riftpipe::sync::mesh::{
    decode_ticket, found_restricted_host, host_resumes, load_or_create_host, HOST_FILE,
    HOST_FILE_V2,
};
use riftpipe::sync::status::read_sync_status;
use riftpipe_core::sync::status::link_summary;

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
        "resync" => &[],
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
    eprintln!("  resync <slug>                                         queue a manual resync for a running board");
    eprintln!("  telemetry <configure|unconfigure|enable|disable|status> ...");
    eprintln!("                                                        manage opt-in board telemetry");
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
        telemetry: false,
        telemetry_cap_bytes: None,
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
                    let n = stdin
                        .lock()
                        .read_line(&mut line)
                        .map_err(|e| format!("reading the link from stdin: {e}"))?;
                    if n == 0 || !line.trim().is_empty() {
                        break line;
                    }
                }
            }
            LinkSource::File(f) => std::fs::read_to_string(&f)
                .map_err(|e| format!("reading the link from {f}: {e}"))?,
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
        telemetry: false,
        telemetry_cap_bytes: None,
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

fn read_run_status_msg(path: &Path) -> Result<riftpipe::boards::run::RunStatus, String> {
    read_run_status(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            "riftpipe boards run isn't running here".to_string()
        } else {
            format!("[riftpipe] boards: {e}")
        }
    })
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
    let run_alive = riftpipe::sync::control::lock_held(&config_dir().join(RUN_LOCK_FILE));
    let now = riftpipe::sync::control::unix_now_secs();
    if flags.json {
        let run = read_run_status(&path).ok();
        let report = StatusReport {
            version: 1,
            now,
            run: RunReport {
                alive: run_alive,
                pid: run.as_ref().map(|r| r.pid),
                ts: run.as_ref().map(|r| r.ts),
            },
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
    let status = match read_run_status_msg(&path) {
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
            .and_then(|d| Some((read_sync_status(d)?, riftpipe::sync::control::peer_running(d))))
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
        [] => riftpipe::sync::control::lock_held(&config_dir().join(RUN_LOCK_FILE)),
        [dir] => riftpipe::sync::control::peer_running(&riftpipe::boards::list::resolve_dir(dir)),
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
    use riftpipe::sync::control::{peer_running, read_state, PEER_LOCK_FILE};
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
    match riftpipe::sync::mesh::drop_auth_mark(&entry.dir) {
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
    match riftpipe::sync::mesh::delegate_claim_dir(&entry.dir, target, flags.force) {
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
    match riftpipe::sync::mesh::claim_dir(&entry.dir, flags.force) {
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

fn cmd_resync(pos: Vec<String>) -> i32 {
    let [slug] = pos.as_slice() else {
        eprintln!("usage: riftpipe boards resync <slug>");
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
        eprintln!("[riftpipe] boards: unknown board “{slug}”");
        return 1;
    };
    match riftpipe::sync::control::request_resync(&entry.dir) {
        Ok(()) => {
            println!("queued `resync` for “{slug}”");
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
    if !matches!(
        verb,
        "list"
            | "host"
            | "join"
            | "remove"
            | "link"
            | "status"
            | "alive"
            | "reset-auth-mark"
            | "delegate-claim"
            | "claim"
            | "resync"
    ) {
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
        "resync" => cmd_resync(pos),
        _ => unreachable!(),
    }
}

fn print_telemetry_usage() {
    eprintln!("usage: riftpipe boards telemetry <subcommand> [options]");
    eprintln!("  configure <board> --invite <inv1-or-t2> [--label <label>] [--interval-ms <ms>]");
    eprintln!("                                                        sign & write riftpipe-telemetry.json (Admin only)");
    eprintln!("  unconfigure <board>                                   clear collector_invite (null) in riftpipe-telemetry.json (Admin only)");
    eprintln!("  enable <board> [--cap-bytes <n>] [--name <device-name>] [--relay <url>] [--pkarr-relay <url>]...");
    eprintln!("                                                        opt in this device, approve/store sealed telemetry ticket");
    eprintln!("  disable <board>                                       opt out this device in boards.toml");
    eprintln!("  status [<board>] [--json]                             show telemetry manifest, opt-in, ticket, and local WAL stats");
}

fn telemetry_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn hex_encode_bytes(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

pub(crate) fn resolve_board_binding(
    entry: &BoardEntry,
) -> Result<riftpipe_core::security::identity::BoardBinding, String> {
    use riftpipe_core::security::identity::BoardBinding;
    match entry.role {
        Role::Host => {
            let host = load_or_create_host(&entry.dir, false)
                .map_err(|e| format!("could not load host board key in {}: {e}", entry.dir.display()))?;
            Ok(BoardBinding::from_secret(&host.board))
        }
        Role::Join => {
            let stored = entry
                .link
                .as_deref()
                .ok_or_else(|| format!("board “{}” has no stored link", entry.slug))?;
            let plain = if stored.starts_with(riftpipe::security::secrets::SEALED_PREFIX) {
                let bytes = unseal(stored)
                    .map_err(|e| format!("could not unseal link for “{}”: {e}", entry.slug))?;
                String::from_utf8(bytes)
                    .map_err(|_| format!("unsealed link for “{}” is not UTF-8", entry.slug))?
            } else {
                stored.to_string()
            };
            let raw = plain.rsplit('#').next().unwrap_or(&plain);
            let decoded = decode_ticket(raw)
                .ok_or_else(|| format!("could not decode board ticket for “{}”", entry.slug))?;
            Ok(BoardBinding::from_secret(&decoded.board))
        }
    }
}

fn telemetry_parse_http_url(flag: &str, raw: &str) -> Result<url::Url, String> {
    let u = url::Url::parse(raw).map_err(|e| format!("invalid {flag} URL {raw:?}: {e}"))?;
    if !matches!(u.scheme(), "http" | "https") {
        return Err(format!("{flag} URL must be http:// or https://, got {raw:?}"));
    }
    Ok(u)
}

fn telemetry_build_net_config(
    relay: Option<&str>,
    pkarr_relays: &[String],
) -> Result<
    (
        riftpipe::net::rendezvous::DiscoveryConfig,
        Option<riftpipe::net::transport::IrohNet>,
    ),
    String,
> {
    use riftpipe::net::rendezvous::DiscoveryConfig;
    use riftpipe::net::transport::IrohNet;

    let mut discovery = DiscoveryConfig::default();
    if !pkarr_relays.is_empty() {
        if pkarr_relays.iter().any(|r| r == "none") {
            discovery.pkarr_relays = Some(Vec::new());
        } else {
            let mut parsed = Vec::with_capacity(pkarr_relays.len());
            for raw in pkarr_relays {
                let u = telemetry_parse_http_url("--pkarr-relay", raw)?;
                parsed.push(u.to_string());
            }
            discovery.pkarr_relays = Some(parsed);
        }
    }

    let mut iroh_net = IrohNet::from_env();
    let mut customized = false;
    if let Some(raw) = relay {
        iroh_net = iroh_net.with_relay(telemetry_parse_http_url("--relay", raw)?);
        customized = true;
    }
    if iroh_net.pkarr.is_none() {
        if let Some(first) = pkarr_relays.iter().find(|r| r.as_str() != "none") {
            iroh_net = iroh_net.with_pkarr(telemetry_parse_http_url("--pkarr-relay", first)?);
            customized = true;
        }
    }
    let has_env = iroh_net.relay.is_some() || iroh_net.pkarr.is_some();
    Ok((
        discovery,
        if customized || has_env {
            Some(iroh_net)
        } else {
            None
        },
    ))
}

fn cmd_telemetry_configure(args: &[String]) -> i32 {
    let mut board: Option<String> = None;
    let mut invite: Option<String> = None;
    let mut label: Option<String> = None;
    let mut interval_ms: Option<u64> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--invite" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("[riftpipe] boards telemetry configure: --invite requires a value");
                    return 2;
                };
                invite = Some(v.clone());
                i += 2;
            }
            "--label" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("[riftpipe] boards telemetry configure: --label requires a value");
                    return 2;
                };
                label = Some(v.clone());
                i += 2;
            }
            "--interval-ms" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("[riftpipe] boards telemetry configure: --interval-ms requires a value");
                    return 2;
                };
                match v.parse::<u64>() {
                    Ok(ms) => interval_ms = Some(ms),
                    Err(_) => {
                        eprintln!("[riftpipe] boards telemetry configure: invalid --interval-ms {v:?}");
                        return 2;
                    }
                }
                i += 2;
            }
            "-h" | "--help" => {
                print_telemetry_usage();
                return 0;
            }
            s if s.starts_with('-') => {
                eprintln!("[riftpipe] boards telemetry configure: unknown flag {s:?}");
                return 2;
            }
            s if board.is_none() => {
                board = Some(s.to_string());
                i += 1;
            }
            s => {
                eprintln!("[riftpipe] boards telemetry configure: unexpected argument {s:?}");
                return 2;
            }
        }
    }

    let (Some(slug), Some(invite)) = (board, invite) else {
        eprintln!("[riftpipe] boards telemetry configure: <board> and --invite <inv1-or-t2> are required");
        print_telemetry_usage();
        return 2;
    };

    let Ok(entry) = lookup_board_entry(&slug) else {
        return 1;
    };
    let binding = match resolve_board_binding(&entry) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("[riftpipe] boards telemetry configure: {e}");
            return 1;
        }
    };
    let device_key = match riftpipe::sync::mesh::load_or_create_device(&entry.dir) {
        Ok(k) => k,
        Err(e) => {
            eprintln!("[riftpipe] boards telemetry configure: could not load device key: {e}");
            return 1;
        }
    };

    match riftpipe::sync::telemetry_producer::configure_board_manifest(
        &entry.dir,
        binding,
        &device_key,
        Some(invite),
        label,
        interval_ms,
        telemetry_now_ms(),
    ) {
        Ok(manifest) => {
            println!(
                "configured telemetry manifest for “{slug}” (board {}, interval {} ms) in {}",
                manifest.board_fp,
                manifest.clamped_interval_ms(),
                riftpipe::sync::telemetry_producer::manifest_path(&entry.dir).display()
            );
            0
        }
        Err(e) => {
            eprintln!("[riftpipe] boards telemetry configure: {e}");
            1
        }
    }
}

fn cmd_telemetry_unconfigure(args: &[String]) -> i32 {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print_telemetry_usage();
        return 0;
    }
    let [slug] = args else {
        eprintln!("[riftpipe] boards telemetry unconfigure: <board> is required");
        print_telemetry_usage();
        return 2;
    };

    let Ok(entry) = lookup_board_entry(slug) else {
        return 1;
    };
    let binding = match resolve_board_binding(&entry) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("[riftpipe] boards telemetry unconfigure: {e}");
            return 1;
        }
    };
    let device_key = match riftpipe::sync::mesh::load_or_create_device(&entry.dir) {
        Ok(k) => k,
        Err(e) => {
            eprintln!("[riftpipe] boards telemetry unconfigure: could not load device key: {e}");
            return 1;
        }
    };

    match riftpipe::sync::telemetry_producer::configure_board_manifest(
        &entry.dir,
        binding,
        &device_key,
        None,
        None,
        None,
        telemetry_now_ms(),
    ) {
        Ok(manifest) => {
            println!(
                "unconfigured telemetry manifest for “{slug}” (board {}, collector_invite = null) in {}",
                manifest.board_fp,
                riftpipe::sync::telemetry_producer::manifest_path(&entry.dir).display()
            );
            0
        }
        Err(e) => {
            eprintln!("[riftpipe] boards telemetry unconfigure: {e}");
            1
        }
    }
}

async fn cmd_telemetry_enable(args: &[String]) -> i32 {
    use riftpipe::security::invite::{InviteJoinConfig, InviteJoiner};
    use riftpipe_core::security::invite::InviteOutcome;
    use riftpipe::sync::telemetry_producer::{
        save_telemetry_ticket, verify_board_manifest, VerifiedManifest,
    };
    use riftpipe_core::sync::telemetry_manifest::{parse_collector_invite, CollectorInvite};

    let mut board: Option<String> = None;
    let mut cap_bytes: Option<u64> = None;
    let mut name = String::new();
    let mut relay: Option<String> = None;
    let mut pkarr_relays: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--cap-bytes" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("[riftpipe] boards telemetry enable: --cap-bytes requires a value");
                    return 2;
                };
                match v.parse::<u64>() {
                    Ok(n) if n > 0 => cap_bytes = Some(n),
                    _ => {
                        eprintln!("[riftpipe] boards telemetry enable: invalid --cap-bytes {v:?} (must be > 0)");
                        return 2;
                    }
                }
                i += 2;
            }
            "--name" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("[riftpipe] boards telemetry enable: --name requires a value");
                    return 2;
                };
                name = v.clone();
                i += 2;
            }
            "--relay" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("[riftpipe] boards telemetry enable: --relay requires a value");
                    return 2;
                };
                relay = Some(v.clone());
                i += 2;
            }
            "--pkarr-relay" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("[riftpipe] boards telemetry enable: --pkarr-relay requires a value");
                    return 2;
                };
                pkarr_relays.push(v.clone());
                i += 2;
            }
            "-h" | "--help" => {
                print_telemetry_usage();
                return 0;
            }
            s if s.starts_with('-') => {
                eprintln!("[riftpipe] boards telemetry enable: unknown flag {s:?}");
                return 2;
            }
            s if board.is_none() => {
                board = Some(s.to_string());
                i += 1;
            }
            s => {
                eprintln!("[riftpipe] boards telemetry enable: unexpected argument {s:?}");
                return 2;
            }
        }
    }

    let Some(slug) = board else {
        eprintln!("[riftpipe] boards telemetry enable: <board> is required");
        print_telemetry_usage();
        return 2;
    };

    let Ok(entry) = lookup_board_entry(&slug) else {
        return 1;
    };
    let binding = match resolve_board_binding(&entry) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("[riftpipe] boards telemetry enable: {e}");
            return 1;
        }
    };
    let device_key = match riftpipe::sync::mesh::load_or_create_device(&entry.dir) {
        Ok(k) => k,
        Err(e) => {
            eprintln!("[riftpipe] boards telemetry enable: could not load device key: {e}");
            return 1;
        }
    };

    let manifest = match verify_board_manifest(&entry.dir, binding, &device_key) {
        Ok(VerifiedManifest::Active(m)) => m,
        Ok(VerifiedManifest::Absent) => {
            eprintln!(
                "[riftpipe] boards telemetry enable: no riftpipe-telemetry.json in {} (an Admin must run `riftpipe boards telemetry configure` first)",
                entry.dir.display()
            );
            return 1;
        }
        Ok(VerifiedManifest::Unconfigured(_)) => {
            eprintln!(
                "[riftpipe] boards telemetry enable: riftpipe-telemetry.json has collector_invite = null"
            );
            return 1;
        }
        Err(e) => {
            eprintln!("[riftpipe] boards telemetry enable: manifest verification failed: {e}");
            return 1;
        }
    };

    let invite_raw = manifest
        .collector_invite
        .as_deref()
        .expect("Active manifest always carries collector_invite");

    let ticket = match parse_collector_invite(invite_raw) {
        Ok(CollectorInvite::Ticket(_)) => invite_raw.trim().to_string(),
        Ok(CollectorInvite::Invite(_)) => {
            let (discovery, iroh_net) = match telemetry_build_net_config(relay.as_deref(), &pkarr_relays) {
                Ok(cfg) => cfg,
                Err(e) => {
                    eprintln!("[riftpipe] boards telemetry enable: {e}");
                    return 2;
                }
            };
            let device_hex = hex_encode_bytes(&device_key.id());
            let joiner = match InviteJoiner::start(InviteJoinConfig {
                link: invite_raw.trim().to_string(),
                name,
                device_key,
                discovery,
                iroh_net,
            })
            .await
            {
                Ok(j) => j,
                Err(e) => {
                    eprintln!("[riftpipe] boards telemetry enable: invite join failed: {e}");
                    return 1;
                }
            };

            eprintln!("device_id:   {device_hex}");
            eprintln!("safety_code: {}", joiner.safety_code());

            let outcome = tokio::select! {
                out = joiner.wait() => Some(out),
                _ = tokio::signal::ctrl_c() => None,
            };

            match outcome {
                Some(InviteOutcome::Approved { link, by_name }) => {
                    if !by_name.is_empty() {
                        eprintln!("[telemetry] approved by {by_name}");
                    }
                    let raw = link.rsplit('#').next().unwrap_or(&link).trim();
                    if decode_ticket(raw).is_none() {
                        eprintln!("[riftpipe] boards telemetry enable: approved link does not contain a valid ticket");
                        return 1;
                    }
                    raw.to_string()
                }
                Some(InviteOutcome::Denied { by_name }) => {
                    if by_name.is_empty() {
                        eprintln!("[riftpipe] boards telemetry enable: collector denied request");
                    } else {
                        eprintln!("[riftpipe] boards telemetry enable: collector denied request (by {by_name})");
                    }
                    return 1;
                }
                Some(InviteOutcome::Revoked) => {
                    eprintln!("[riftpipe] boards telemetry enable: collector invite revoked");
                    return 1;
                }
                Some(InviteOutcome::Expired) => {
                    eprintln!("[riftpipe] boards telemetry enable: collector invite expired");
                    return 1;
                }
                None => {
                    eprintln!("[riftpipe] boards telemetry enable: cancelled");
                    return 130;
                }
            }
        }
        Err(e) => {
            eprintln!("[riftpipe] boards telemetry enable: invalid collector_invite: {e}");
            return 1;
        }
    };

    if let Err(e) = save_telemetry_ticket(&entry.dir, &ticket) {
        eprintln!("[riftpipe] boards telemetry enable: could not seal telemetry ticket: {e}");
        return 1;
    }

    let _lock = match BoardListLock::acquire(&config_dir()) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[riftpipe] boards telemetry enable: {e}");
            return 1;
        }
    };
    let lp = list_path();
    let mut list = match BoardList::load(&lp) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[riftpipe] boards telemetry enable: {e}");
            return 1;
        }
    };
    let Some(item) = list.get_mut(&slug) else {
        eprintln!("no board “{slug}” on this device");
        return 1;
    };
    item.telemetry = true;
    if let Some(cap) = cap_bytes {
        item.telemetry_cap_bytes = Some(cap);
    }
    let effective_cap = item.effective_telemetry_cap_bytes();
    if let Err(e) = list.save(&lp) {
        eprintln!("[riftpipe] boards telemetry enable: {e}");
        return 1;
    }

    println!(
        "enabled telemetry for “{slug}” (cap {effective_cap} bytes; sealed ticket stored in {})",
        riftpipe::sync::telemetry_producer::telemetry_ticket_path(&entry.dir).display()
    );
    0
}

fn cmd_telemetry_disable(args: &[String]) -> i32 {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print_telemetry_usage();
        return 0;
    }
    let [slug] = args else {
        eprintln!("[riftpipe] boards telemetry disable: <board> is required");
        print_telemetry_usage();
        return 2;
    };

    let _lock = match BoardListLock::acquire(&config_dir()) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[riftpipe] boards telemetry disable: {e}");
            return 1;
        }
    };
    let lp = list_path();
    let mut list = match BoardList::load(&lp) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[riftpipe] boards telemetry disable: {e}");
            return 1;
        }
    };
    let Some(item) = list.get_mut(slug) else {
        eprintln!("no board “{slug}” on this device");
        return 1;
    };
    item.telemetry = false;
    if let Err(e) = list.save(&lp) {
        eprintln!("[riftpipe] boards telemetry disable: {e}");
        return 1;
    }
    println!("disabled telemetry for “{slug}” in boards.toml");
    0
}

fn cmd_telemetry_status(args: &[String]) -> i32 {
    use riftpipe::sync::telemetry_producer::{
        inspect_local_telemetry_wal, telemetry_ticket_path, verify_board_manifest, VerifiedManifest,
    };

    let mut json = false;
    let mut board: Option<String> = None;
    for a in args {
        match a.as_str() {
            "--json" => json = true,
            "-h" | "--help" => {
                print_telemetry_usage();
                return 0;
            }
            s if s.starts_with('-') => {
                eprintln!("[riftpipe] boards telemetry status: unknown flag {s:?}");
                return 2;
            }
            s if board.is_none() => board = Some(s.to_string()),
            s => {
                eprintln!("[riftpipe] boards telemetry status: unexpected argument {s:?}");
                return 2;
            }
        }
    }

    let list = match BoardList::load(&list_path()) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[riftpipe] boards telemetry status: {e}");
            return 1;
        }
    };

    let mut entries: Vec<&BoardEntry> = match board.as_deref() {
        Some(slug) => match list.get(slug) {
            Some(e) => vec![e],
            None => {
                eprintln!("no board “{slug}” on this device");
                return 1;
            }
        },
        None => list.boards.iter().collect(),
    };
    entries.sort_by(|a, b| a.slug.cmp(&b.slug));

    let mut reports = Vec::with_capacity(entries.len());
    for entry in entries {
        let ticket_present = telemetry_ticket_path(&entry.dir).exists();
        let wal = inspect_local_telemetry_wal(&entry.dir).unwrap_or_default();

        let (manifest_state, manifest_error, collector_label, interval_ms) =
            match resolve_board_binding(entry)
                .and_then(|binding| {
                    riftpipe::sync::mesh::load_or_create_device(&entry.dir)
                        .map_err(|e| e.to_string())
                        .map(|key| (binding, key))
                })
                .and_then(|(binding, key)| verify_board_manifest(&entry.dir, binding, &key))
            {
                Ok(VerifiedManifest::Absent) => ("absent", None, None, None),
                Ok(VerifiedManifest::Unconfigured(m)) => {
                    let interval = m.clamped_interval_ms();
                    ("unconfigured", None, m.collector_label, Some(interval))
                }
                Ok(VerifiedManifest::Active(m)) => {
                    let interval = m.clamped_interval_ms();
                    ("active", None, m.collector_label, Some(interval))
                }
                Err(why) => ("invalid", Some(why), None, None),
            };

        let report = serde_json::json!({
            "slug": entry.slug,
            "telemetry": entry.telemetry,
            "capBytes": entry.effective_telemetry_cap_bytes(),
            "ticketPresent": ticket_present,
            "manifest": manifest_state,
            "manifestError": manifest_error,
            "collectorLabel": collector_label,
            "intervalMs": interval_ms,
            "wal": wal,
        });
        reports.push(report);
    }

    if json {
        if board.is_some() {
            println!("{}", reports[0]);
        } else {
            println!("{}", serde_json::Value::Array(reports));
        }
    } else if reports.is_empty() {
        eprintln!("no boards on this device yet");
    } else {
        for r in &reports {
            let slug = r["slug"].as_str().unwrap_or("");
            let enabled = r["telemetry"].as_bool().unwrap_or(false);
            let manifest = r["manifest"].as_str().unwrap_or("unknown");
            let ticket = r["ticketPresent"].as_bool().unwrap_or(false);
            let segs = r["wal"]["segments"].as_u64().unwrap_or(0);
            let bytes = r["wal"]["bytes"].as_u64().unwrap_or(0);
            let cap = r["capBytes"].as_u64().unwrap_or(0);
            println!(
                "{:<20} enabled={:<5} manifest={:<12} ticket={:<5} wal={} segs ({} / {} B)",
                slug, enabled, manifest, ticket, segs, bytes, cap
            );
            if let Some(err) = r["manifestError"].as_str() {
                println!("  manifest error: {err}");
            }
        }
    }
    0
}

/// Async dispatch for `riftpipe boards telemetry <configure|unconfigure|enable|disable|status>`.
pub async fn run_telemetry(args: &[String]) -> i32 {
    let Some(sub) = args.get(3).map(String::as_str) else {
        print_telemetry_usage();
        return 2;
    };
    let rest = &args[4..];
    match sub {
        "configure" => cmd_telemetry_configure(rest),
        "unconfigure" => cmd_telemetry_unconfigure(rest),
        "enable" => cmd_telemetry_enable(rest).await,
        "disable" => cmd_telemetry_disable(rest),
        "status" => cmd_telemetry_status(rest),
        "-h" | "--help" => {
            print_telemetry_usage();
            0
        }
        other => {
            eprintln!("[riftpipe] boards telemetry: unknown subcommand {other:?}");
            print_telemetry_usage();
            2
        }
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

    /// A peer holding the dir's lock is running, with or without a state file; a state file
    /// with no holder isn't.
    #[test]
    fn running_peer_follows_the_peer_lock() {
        use riftpipe::sync::control::{lock_peer, STATE_FILE};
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
}
