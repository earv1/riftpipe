use std::path::Path;

use riftpipe_core::sync::filter::{
    parse_ignore_file, PathFilter, PathFilterConfig, IGNORE_FILE_NAME,
};

/// Load a [`PathFilter`] for `content_root` by combining `<content_root>/.riftpipeignore`
/// (if present and readable as UTF-8) with `cli_cfg`.
///
/// Rules loaded from `<content_root>/.riftpipeignore` are evaluated before any rules
/// already present in `cli_cfg.ignore_file_rules`, and CLI `--exclude` / `--include`
/// patterns in `cli_cfg` take precedence over `.riftpipeignore` and defaults.
pub fn load_path_filter(content_root: &Path, cli_cfg: &PathFilterConfig) -> PathFilter {
    let mut cfg = cli_cfg.clone();
    let ignore_path = content_root.join(IGNORE_FILE_NAME);
    if let Ok(contents) = std::fs::read_to_string(&ignore_path) {
        let mut rules = parse_ignore_file(&contents);
        rules.extend(cfg.ignore_file_rules);
        cfg.ignore_file_rules = rules;
    }
    PathFilter::from_config(&cfg)
}
