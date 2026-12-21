//! Pure, sans-I/O, wasm-safe path ignore and include/exclude filter.
//!
//! Evaluates default exclusions (`.git/`, `target/`, `node_modules/`, etc.),
//! `.riftpipeignore` rules (gitignore-like syntax with `!` negation, trailing `/`
//! directory-only rules, leading `/` anchored rules, and `**` globs), and CLI
//! `--exclude` / `--include` overrides.
//!
//! Internal riftpipe state paths (`.riftpipe-*`, `.riftpipeignore`, and
//! `.*.riftpipe-tmp*`) and path-traversal / absolute paths are unconditionally
//! rejected regardless of configuration.

use serde::{Deserialize, Serialize};

/// Default exclusions applied when [`PathFilterConfig::no_default_ignore`] is `false`.
pub const DEFAULT_IGNORE_PATTERNS: &[&str] = &[
    ".git/",
    "target/",
    "node_modules/",
    ".DS_Store",
    "Thumbs.db",
    "*.swp",
    "*.swo",
    "*~",
    ".venv/",
    "__pycache__/",
    "*.pyc",
];

/// Always-ignored internal riftpipe state prefix (cannot be disabled, even with
/// `--no-default-ignore` or `--include`).
pub const INTERNAL_IGNORE_PREFIX: &str = ".riftpipe-";

/// Name of the per-root ignore file (local configuration; never synced).
pub const IGNORE_FILE_NAME: &str = ".riftpipeignore";

/// A single parsed `.riftpipeignore` / `--exclude` / `--include` rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IgnoreRule {
    pub raw: String,
    pub pattern: String,
    pub negated: bool,
    pub dir_only: bool,
    pub anchored: bool,
    pub has_slash: bool,
}

/// Configuration used to build a [`PathFilter`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathFilterConfig {
    /// Disable [`DEFAULT_IGNORE_PATTERNS`] (CLI: `--no-default-ignore` / `--include-ignored`).
    pub no_default_ignore: bool,
    /// Rules parsed from `<root>/.riftpipeignore` (in file order).
    pub ignore_file_rules: Vec<IgnoreRule>,
    /// CLI `--exclude <glob>` patterns (higher precedence than `.riftpipeignore`).
    pub exclude_patterns: Vec<String>,
    /// CLI `--include <glob>` patterns (when non-empty, only files matching at least one
    /// include pattern are synced; also overrides default/`.riftpipeignore` exclusions for
    /// matching files, while still respecting `--exclude` and internal safety paths).
    pub include_patterns: Vec<String>,
}

/// Compiled path filter evaluated symmetrically on local scan/watch and inbound apply/hello.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathFilter {
    default_rules: Vec<IgnoreRule>,
    ignore_file_rules: Vec<IgnoreRule>,
    exclude_rules: Vec<IgnoreRule>,
    include_rules: Vec<IgnoreRule>,
    /// Whether non-internal dot-prefixed paths are permitted.
    /// Defaults to `false` (preserving existing dotfile-hiding behavior for `allow_all()`
    /// and default configs). Set to `true` when `no_default_ignore` is enabled or when an
    /// explicit `--include` pattern targets a dot-prefixed segment.
    pub allow_dotfiles: bool,
}

impl Default for PathFilter {
    fn default() -> Self {
        Self::allow_all()
    }
}

impl PathFilter {
    /// Permissive filter used as the default for [`crate::sync::Syncer`] and native
    /// `TreePeer::new()` so existing `riftboard`/`core` callers and tests are unaffected.
    /// Still rejects invalid/escaping paths, internal `.riftpipe-*` / temp paths, and
    /// dot-prefixed segments (`allow_dotfiles == false`).
    pub fn allow_all() -> Self {
        Self {
            default_rules: Vec::new(),
            ignore_file_rules: Vec::new(),
            exclude_rules: Vec::new(),
            include_rules: Vec::new(),
            allow_dotfiles: false,
        }
    }

    /// Build a [`PathFilter`] from a [`PathFilterConfig`].
    pub fn from_config(cfg: &PathFilterConfig) -> Self {
        let default_rules = if cfg.no_default_ignore {
            Vec::new()
        } else {
            DEFAULT_IGNORE_PATTERNS
                .iter()
                .filter_map(|p| parse_ignore_rule(p))
                .collect()
        };
        let exclude_rules: Vec<IgnoreRule> = cfg
            .exclude_patterns
            .iter()
            .filter_map(|p| parse_ignore_rule(p))
            .collect();
        let include_rules: Vec<IgnoreRule> = cfg
            .include_patterns
            .iter()
            .filter_map(|p| parse_ignore_rule(p))
            .collect();
        let allow_dotfiles = cfg.no_default_ignore
            || include_rules
                .iter()
                .any(|r| pattern_targets_dotfile(&r.pattern));
        Self {
            default_rules,
            ignore_file_rules: cfg.ignore_file_rules.clone(),
            exclude_rules,
            include_rules,
            allow_dotfiles,
        }
    }

    /// Fast-path check: true when no user/default ignore, exclude, or include rules are active.
    pub fn is_allow_all(&self) -> bool {
        self.default_rules.is_empty()
            && self.ignore_file_rules.is_empty()
            && self.exclude_rules.is_empty()
            && self.include_rules.is_empty()
    }

    /// Whether relative file path `rel` is allowed to sync.
    pub fn allows_file(&self, rel: &str) -> bool {
        let Some(norm) = normalize_rel_path(rel) else {
            return false;
        };
        if is_internal_path(&norm) {
            return false;
        }
        if !self.allow_dotfiles && has_dot_segment(&norm) {
            return false;
        }
        if self.is_excluded(&norm, false) {
            return false;
        }
        if !self.include_rules.is_empty() {
            return self
                .include_rules
                .iter()
                .any(|r| !r.negated && rule_matches_file(r, &norm));
        }
        !self.is_default_or_file_ignored(&norm, false)
    }

    /// Whether directory traversal / watching should enter relative directory `rel`.
    pub fn allows_dir(&self, rel: &str) -> bool {
        let Some(norm) = normalize_rel_path(rel) else {
            return false;
        };
        if is_internal_path(&norm) {
            return false;
        }
        if !self.allow_dotfiles && has_dot_segment(&norm) {
            return false;
        }
        if self.is_excluded(&norm, true) {
            return false;
        }
        if self.include_rules.is_empty() {
            return !self.is_default_or_file_ignored(&norm, true);
        }
        // When `--include` is active, still prune default/ignore-file excluded directories
        // UNLESS an `--include` rule explicitly references that directory prefix or starts with `**`.
        if self.is_default_or_file_ignored(&norm, true) {
            return self
                .include_rules
                .iter()
                .any(|r| !r.negated && include_explicitly_targets_dir(r, &norm));
        }
        true
    }

    fn is_excluded(&self, norm: &str, is_dir: bool) -> bool {
        if self.exclude_rules.is_empty() {
            return false;
        }
        let mut excluded = false;
        for rule in &self.exclude_rules {
            let matched = if is_dir {
                rule_matches_dir(rule, norm)
            } else {
                rule_matches_file(rule, norm)
            };
            if matched {
                excluded = !rule.negated;
            }
        }
        excluded
    }

    fn is_default_or_file_ignored(&self, norm: &str, is_dir: bool) -> bool {
        let mut ignored = false;
        for rule in self.default_rules.iter().chain(&self.ignore_file_rules) {
            let matched = if is_dir {
                rule_matches_dir(rule, norm)
            } else {
                rule_matches_file(rule, norm)
            };
            if matched {
                ignored = !rule.negated;
            }
        }
        ignored
    }
}

/// Normalize a relative wire/filesystem path:
/// - Converts `\` to `/`
/// - Strips leading `./` and trailing `/`
/// - Rejects empty paths, leading `/`, and any `.`, `..`, or empty segment.
pub fn normalize_rel_path(rel: &str) -> Option<String> {
    let replaced = rel.replace('\\', "/");
    let mut s = replaced.as_str();
    if s.starts_with('/') {
        return None;
    }
    while let Some(rest) = s.strip_prefix("./") {
        s = rest;
    }
    s = s.trim_end_matches('/');
    if s.is_empty() {
        return None;
    }
    for seg in s.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return None;
        }
    }
    Some(s.to_string())
}

/// Returns `true` if `norm_rel` contains any internal riftpipe state or temp segment:
/// - `.riftpipe-*` (state/lock/status/control/sync dirs & files)
/// - `.riftpipeignore` (local ignore config)
/// - `.*.riftpipe-tmp` / `.*.riftpipe-tmp.*` (atomic write temp files)
pub fn is_internal_path(norm_rel: &str) -> bool {
    norm_rel.split('/').any(|seg| {
        seg.starts_with(INTERNAL_IGNORE_PREFIX)
            || seg == IGNORE_FILE_NAME
            || (seg.starts_with('.')
                && (seg.contains(".riftpipe-tmp.") || seg.ends_with(".riftpipe-tmp")))
    })
}

fn has_dot_segment(norm_rel: &str) -> bool {
    norm_rel.split('/').any(|seg| seg.starts_with('.'))
}

fn pattern_targets_dotfile(pattern: &str) -> bool {
    pattern.split('/').any(|seg| seg.starts_with('.'))
}

/// Parse a single `.riftpipeignore` line into an [`IgnoreRule`].
pub fn parse_ignore_rule(line: &str) -> Option<IgnoreRule> {
    let raw = line.trim_end_matches(['\r', '\n']);
    let trimmed = trim_unescaped_trailing_spaces(raw);
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('#') {
        return None;
    }

    let mut rest = trimmed;
    let mut negated = false;
    if let Some(after) = rest.strip_prefix('!') {
        negated = true;
        rest = after;
    } else if let Some(after) = rest.strip_prefix("\\#") {
        // Keep literal leading `#` (unescape leading `\#`).
        return build_rule(raw, &format!("#{after}"), false);
    } else if let Some(after) = rest.strip_prefix("\\!") {
        return build_rule(raw, &format!("!{after}"), false);
    }

    if rest.is_empty() {
        return None;
    }
    build_rule(raw, rest, negated)
}

fn build_rule(raw: &str, body: &str, negated: bool) -> Option<IgnoreRule> {
    let mut s = body;
    let dir_only = s.ends_with('/');
    if dir_only {
        s = s.trim_end_matches('/');
    }
    let anchored = s.starts_with('/');
    if anchored {
        s = s.trim_start_matches('/');
    }
    if s.is_empty() {
        return None;
    }
    let has_slash = s.contains('/');
    Some(IgnoreRule {
        raw: raw.to_string(),
        pattern: s.to_string(),
        negated,
        dir_only,
        anchored,
        has_slash,
    })
}

fn trim_unescaped_trailing_spaces(s: &str) -> &str {
    let bytes = s.as_bytes();
    let mut end = bytes.len();
    while end > 0 && (bytes[end - 1] == b' ' || bytes[end - 1] == b'\t') {
        // Count preceding backslashes; odd means the space is escaped.
        let mut bs = 0usize;
        let mut i = end - 1;
        while i > 0 && bytes[i - 1] == b'\\' {
            bs += 1;
            i -= 1;
        }
        if bs % 2 == 1 {
            break;
        }
        end -= 1;
    }
    &s[..end]
}

/// Parse an entire `.riftpipeignore` file into an ordered list of [`IgnoreRule`]s.
pub fn parse_ignore_file(contents: &str) -> Vec<IgnoreRule> {
    contents.lines().filter_map(parse_ignore_rule).collect()
}

fn rule_matches_exact(rule: &IgnoreRule, candidate: &str) -> bool {
    if rule.anchored || rule.has_slash {
        glob_match(&rule.pattern, candidate)
    } else {
        let basename = candidate.rsplit('/').next().unwrap_or(candidate);
        glob_match(&rule.pattern, basename)
    }
}

fn rule_matches_file(rule: &IgnoreRule, norm: &str) -> bool {
    if rule.dir_only {
        // A dir-only rule matches a file iff it matches any proper ancestor directory.
        return ancestors(norm).any(|anc| rule_matches_exact(rule, anc));
    }
    if rule_matches_exact(rule, norm) {
        return true;
    }
    if !rule.negated {
        return ancestors(norm).any(|anc| rule_matches_exact(rule, anc));
    }
    false
}

fn rule_matches_dir(rule: &IgnoreRule, norm: &str) -> bool {
    if rule_matches_exact(rule, norm) {
        return true;
    }
    ancestors(norm).any(|anc| rule_matches_exact(rule, anc))
}

fn ancestors(norm: &str) -> impl Iterator<Item = &str> {
    norm.match_indices('/').map(|(idx, _)| &norm[..idx])
}

fn include_explicitly_targets_dir(rule: &IgnoreRule, dir_norm: &str) -> bool {
    let pat = rule.pattern.as_str();
    if pat.starts_with("**") {
        return true;
    }
    if pat == dir_norm || pat.starts_with(&format!("{dir_norm}/")) {
        return true;
    }
    if (rule.anchored || rule.has_slash) && glob_match(pat, dir_norm) {
        return true;
    }
    // Also handle wildcard directory prefixes like `target/*/special.txt` when visiting `target/debug`.
    if rule.has_slash {
        let dir_segs: Vec<&str> = dir_norm.split('/').collect();
        let pat_segs: Vec<&str> = pat.split('/').collect();
        if pat_segs.len() > dir_segs.len() {
            let prefix_pat = pat_segs[..dir_segs.len()].join("/");
            if glob_match(&prefix_pat, dir_norm) {
                return true;
            }
        }
    }
    false
}

#[derive(Debug, Clone)]
enum GlobToken {
    /// `**/` — matches zero or more complete path segments (empty or ending with `/`).
    DoubleStarSlash,
    /// `**` — matches any sequence of characters, including `/`.
    DoubleStar,
    /// `*` — matches any sequence of characters except `/`.
    Star,
    /// `?` — matches any single character except `/`.
    Question,
    /// `[...]` — character class matching a single character except `/`.
    Class {
        negated: bool,
        ranges: Vec<(char, char)>,
        chars: Vec<char>,
    },
    /// Literal single character.
    Literal(char),
}

fn tokenize_glob(pattern: &str) -> Vec<GlobToken> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut tokens = Vec::with_capacity(chars.len());
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '\\' if i + 1 < chars.len() => {
                tokens.push(GlobToken::Literal(chars[i + 1]));
                i += 2;
            }
            '*' => {
                if i + 1 < chars.len() && chars[i + 1] == '*' {
                    // Collapse consecutive `*` into a single `**`.
                    while i < chars.len() && chars[i] == '*' {
                        i += 1;
                    }
                    if i < chars.len() && chars[i] == '/' {
                        tokens.push(GlobToken::DoubleStarSlash);
                        i += 1;
                    } else {
                        tokens.push(GlobToken::DoubleStar);
                    }
                } else {
                    tokens.push(GlobToken::Star);
                    i += 1;
                }
            }
            '?' => {
                tokens.push(GlobToken::Question);
                i += 1;
            }
            '[' => {
                if let Some((tok, next_i)) = parse_char_class(&chars, i) {
                    tokens.push(tok);
                    i = next_i;
                } else {
                    tokens.push(GlobToken::Literal('['));
                    i += 1;
                }
            }
            c => {
                tokens.push(GlobToken::Literal(c));
                i += 1;
            }
        }
    }
    tokens
}

fn parse_char_class(chars: &[char], start: usize) -> Option<(GlobToken, usize)> {
    let mut i = start + 1;
    if i >= chars.len() {
        return None;
    }
    let negated = matches!(chars[i], '!' | '^');
    if negated {
        i += 1;
    }
    let mut ranges = Vec::new();
    let mut singles = Vec::new();
    let content_start = i;
    while i < chars.len() {
        if chars[i] == ']' && i > content_start {
            return Some((
                GlobToken::Class {
                    negated,
                    ranges,
                    chars: singles,
                },
                i + 1,
            ));
        }
        let c = if chars[i] == '\\' && i + 1 < chars.len() {
            i += 1;
            chars[i]
        } else {
            chars[i]
        };
        if i + 2 < chars.len() && chars[i + 1] == '-' && chars[i + 2] != ']' {
            let end_c = chars[i + 2];
            ranges.push((c, end_c));
            i += 3;
        } else {
            singles.push(c);
            i += 1;
        }
    }
    None
}

fn class_matches(negated: bool, ranges: &[(char, char)], chars: &[char], c: char) -> bool {
    if c == '/' {
        return false;
    }
    let hit = chars.contains(&c) || ranges.iter().any(|&(lo, hi)| lo <= c && c <= hi);
    if negated {
        !hit
    } else {
        hit
    }
}

/// Pure O(P * T) dynamic-programming glob matcher (zero catastrophic backtracking / ReDoS).
///
/// Supports `**/` (zero or more directory segments), `**` (any chars including `/`),
/// `*` (any chars except `/`), `?` (single char except `/`), `[abc]`/`[a-z]`/`[!abc]`
/// character classes, and `\` escapes.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let tokens = tokenize_glob(pattern);
    let text_chars: Vec<char> = text.chars().collect();
    let n = text_chars.len();

    let mut prev = vec![false; n + 1];
    let mut next = vec![false; n + 1];
    prev[0] = true;

    for tok in &tokens {
        next.fill(false);
        match tok {
            GlobToken::DoubleStarSlash => {
                // Matches zero characters (prev[j]) OR any non-empty prefix ending at '/' (text[j-1] == '/').
                let mut seen_prev = false;
                for j in 0..=n {
                    if prev[j] {
                        next[j] = true;
                        seen_prev = true;
                    } else if j > 0 && text_chars[j - 1] == '/' && seen_prev {
                        next[j] = true;
                    }
                }
            }
            GlobToken::DoubleStar => {
                // Matches zero or more of ANY character (including '/').
                let mut seen_prev = false;
                for j in 0..=n {
                    if prev[j] {
                        seen_prev = true;
                    }
                    next[j] = seen_prev;
                }
            }
            GlobToken::Star => {
                // Matches zero or more non-'/' characters.
                let mut seen_in_seg = false;
                for j in 0..=n {
                    if j > 0 && text_chars[j - 1] == '/' {
                        seen_in_seg = false;
                    }
                    if prev[j] {
                        seen_in_seg = true;
                    }
                    next[j] = seen_in_seg;
                }
            }
            GlobToken::Question => {
                for j in 1..=n {
                    if text_chars[j - 1] != '/' && prev[j - 1] {
                        next[j] = true;
                    }
                }
            }
            GlobToken::Class {
                negated,
                ranges,
                chars,
            } => {
                for j in 1..=n {
                    if prev[j - 1] && class_matches(*negated, ranges, chars, text_chars[j - 1]) {
                        next[j] = true;
                    }
                }
            }
            GlobToken::Literal(c) => {
                for j in 1..=n {
                    if prev[j - 1] && text_chars[j - 1] == *c {
                        next[j] = true;
                    }
                }
            }
        }
        std::mem::swap(&mut prev, &mut next);
    }

    prev[n]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_ignores_block_common_build_and_editor_artifacts() {
        let filter = PathFilter::from_config(&PathFilterConfig::default());
        assert!(!filter.allows_file(".git/config"));
        assert!(!filter.allows_dir(".git"));
        assert!(!filter.allows_file("target/debug/bin"));
        assert!(!filter.allows_dir("target"));
        assert!(!filter.allows_file("node_modules/a/b.js"));
        assert!(!filter.allows_dir("node_modules"));
        assert!(!filter.allows_file(".DS_Store"));
        assert!(!filter.allows_file("sub/.DS_Store"));
        assert!(!filter.allows_file("Thumbs.db"));
        assert!(!filter.allows_file("foo.swp"));
        assert!(!filter.allows_file("foo.swo"));
        assert!(!filter.allows_file("notes.md~"));
        assert!(!filter.allows_file(".venv/bin/python"));
        assert!(!filter.allows_file("__pycache__/mod.pyc"));
        assert!(!filter.allows_file("app.pyc"));

        assert!(filter.allows_file("src/lib.rs"));
        assert!(filter.allows_dir("src"));
        assert!(filter.allows_file("README.md"));
    }

    #[test]
    fn no_default_ignore_allows_target_and_node_modules_but_blocks_internal_and_escapes() {
        let cfg = PathFilterConfig {
            no_default_ignore: true,
            ..Default::default()
        };
        let filter = PathFilter::from_config(&cfg);
        assert!(filter.allows_file("target/debug/bin"));
        assert!(filter.allows_dir("target"));
        assert!(filter.allows_file("node_modules/pkg/index.js"));
        assert!(filter.allows_file(".env"));

        // Internal state, temp files, ignore file, and traversal are ALWAYS blocked.
        assert!(!filter.allows_file(".riftpipe-host"));
        assert!(!filter.allows_dir(".riftpipe-state"));
        assert!(!filter.allows_file(".riftpipe-state/db"));
        assert!(!filter.allows_file(".riftpipe-sync/abc.rec"));
        assert!(!filter.allows_file(".riftpipeignore"));
        assert!(!filter.allows_file(".foo.riftpipe-tmp.1.0"));
        assert!(!filter.allows_file("sub/.bar.riftpipe-tmp"));
        assert!(!filter.allows_file("../escape"));
        assert!(!filter.allows_file("/absolute/path"));
        assert!(!filter.allows_file(""));
    }

    #[test]
    fn riftpipeignore_comments_negation_anchored_dir_only_and_double_star() {
        let rules = parse_ignore_file(
            "\
# comment line
   
*.log
!important.log
/build
dist/
**/generated/**
\\#literal.txt
",
        );
        let cfg = PathFilterConfig {
            ignore_file_rules: rules,
            ..Default::default()
        };
        let filter = PathFilter::from_config(&cfg);

        // Negation
        assert!(!filter.allows_file("debug.log"));
        assert!(!filter.allows_file("sub/error.log"));
        assert!(filter.allows_file("important.log"));
        assert!(filter.allows_file("sub/important.log"));

        // Anchored /build only matches root build, not nested src/build
        assert!(!filter.allows_file("build"));
        assert!(!filter.allows_file("build/out.o"));
        assert!(filter.allows_file("src/build"));
        assert!(filter.allows_file("src/build/out.o"));

        // Dir-only dist/ ignores files inside dist/, but not a regular file named dist
        assert!(!filter.allows_dir("dist"));
        assert!(!filter.allows_file("dist/bundle.js"));
        assert!(filter.allows_file("dist"));

        // ** globbing
        assert!(!filter.allows_file("generated/foo.rs"));
        assert!(!filter.allows_file("src/generated/nested/bar.rs"));
        assert!(filter.allows_file("src/notgenerated/bar.rs"));

        // Escaped #
        assert!(!filter.allows_file("#literal.txt"));
    }

    #[test]
    fn exclude_overrides_riftpipeignore_negation() {
        let cfg = PathFilterConfig {
            ignore_file_rules: parse_ignore_file("*.log\n!important.log\n"),
            exclude_patterns: vec!["important.log".into()],
            ..Default::default()
        };
        let filter = PathFilter::from_config(&cfg);
        assert!(!filter.allows_file("debug.log"));
        assert!(!filter.allows_file("important.log"));
        assert!(filter.allows_file("notes.md"));
    }

    #[test]
    fn include_allow_list_overrides_defaults_while_respecting_exclude_and_internal() {
        let cfg = PathFilterConfig {
            include_patterns: vec!["*.rs".into(), "target/special.txt".into()],
            exclude_patterns: vec!["secret.rs".into()],
            ..Default::default()
        };
        let filter = PathFilter::from_config(&cfg);

        assert!(filter.allows_file("src/lib.rs"));
        assert!(filter.allows_dir("src"));
        assert!(!filter.allows_file("README.md"));
        assert!(!filter.allows_file("secret.rs"));
        assert!(filter.allows_dir("target"));
        assert!(filter.allows_file("target/special.txt"));
        assert!(!filter.allows_file("target/other.bin"));
        assert!(!filter.allows_dir("node_modules"));
        assert!(!filter.allows_file(".riftpipe-host"));
    }

    #[test]
    fn adversarial_glob_runs_in_polynomial_time() {
        let pattern = "a*a*a*a*a*a*a*a*a*a*b";
        let text = "a".repeat(200);
        let start = std::time::Instant::now();
        assert!(!glob_match(pattern, &text));
        let elapsed = start.elapsed();
        assert!(
            elapsed.as_millis() < 50,
            "adversarial glob took {elapsed:?}; expected polynomial O(P*T) time"
        );
    }

    #[test]
    fn allow_all_fast_path_and_dotfile_defaults() {
        let filter = PathFilter::allow_all();
        assert!(filter.is_allow_all());
        assert!(filter.allows_file("target/debug/bin"));
        assert!(filter.allows_file("notes.md"));
        assert!(!filter.allows_file(".site"));
        assert!(!filter.allows_file(".riftpipe-sync/x.rec"));
        assert!(!filter.allows_file(".a.riftpipe-tmp.1.0"));
    }
}
