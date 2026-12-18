use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::cli::{ApplyMode, ArgCursor, OutputMode, cli_error, required_value};
use crate::fs_util::{
    dir_size_bytes, head_chars, probe_command, resolve_cwd, run_command_with_timeout,
};
use crate::json::JsonValue;

#[derive(Debug, Clone)]
pub struct CleanOptions {
    pub cwd: Option<PathBuf>,
    pub apply: ApplyMode,
    pub min_mb: f64,
    pub older_than_days: Option<u64>,
    pub doc: bool,
    pub release: bool,
    pub all_targets: bool,
}

impl Default for CleanOptions {
    fn default() -> Self {
        Self {
            cwd: None,
            apply: ApplyMode::DryRun,
            min_mb: 0.0,
            older_than_days: None,
            doc: false,
            release: false,
            all_targets: false,
        }
    }
}

impl CleanOptions {
    fn has_targeted_flags(&self) -> bool {
        self.older_than_days.is_some() || self.doc || self.release || self.all_targets
    }
}

#[derive(Debug, Clone)]
pub struct CleanActionResult {
    pub exit_code: i32,
    pub output: String,
}

#[derive(Debug, Clone)]
pub struct CleanReport {
    pub status: String,
    pub exit_code: i32,
    pub cwd: PathBuf,
    pub target_exists: bool,
    pub target_mb_before: f64,
    pub target_mb_after: f64,
    pub threshold_mb: f64,
    pub strategy: String,
    pub applied: bool,
    pub older_than_days: Option<u64>,
    pub pruned_paths: Vec<String>,
    pub recommendation: Option<String>,
    pub action_result: Option<CleanActionResult>,
}

fn bytes_to_mb(bytes: u64) -> f64 {
    #[expect(
        clippy::cast_precision_loss,
        reason = "display-only MB conversion from byte count"
    )]
    let raw = (bytes as f64) / (1024.0 * 1024.0);
    (raw * 100.0).round() / 100.0
}

fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
}

fn collect_incremental_dirs(target_dir: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if !is_real_dir(target_dir) {
        return dirs;
    }
    let tmp_dir = target_dir.join("tmp");
    if is_real_dir(&tmp_dir) {
        dirs.push(tmp_dir);
    }
    if let Ok(entries) = std::fs::read_dir(target_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if is_real_dir(&path) {
                let inc = path.join("incremental");
                if is_real_dir(&inc) {
                    dirs.push(inc);
                }
            }
        }
    }
    dirs
}

fn is_older_than(path: &Path, cutoff: SystemTime) -> bool {
    std::fs::symlink_metadata(path)
        .and_then(|m| m.modified())
        .is_ok_and(|mtime| mtime <= cutoff)
}

fn collect_targeted_dirs(target_dir: &Path, opts: &CleanOptions) -> Vec<PathBuf> {
    let mut dirs = collect_incremental_dirs(target_dir);
    if !is_real_dir(target_dir) {
        return dirs;
    }
    if opts.doc || opts.all_targets {
        let doc_dir = target_dir.join("doc");
        if is_real_dir(&doc_dir) {
            dirs.push(doc_dir);
        }
    }
    if opts.release || opts.all_targets {
        let release_dir = target_dir.join("release");
        if is_real_dir(&release_dir) {
            dirs.push(release_dir);
        }
    }
    if opts.all_targets
        && let Ok(entries) = std::fs::read_dir(target_dir)
    {
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if is_real_dir(&path)
                && !matches!(name_str.as_ref(), "debug" | "release" | "doc" | "tmp")
            {
                for sub in ["debug", "release"] {
                    let sub_dir = path.join(sub);
                    if is_real_dir(&sub_dir) {
                        dirs.push(sub_dir);
                    }
                }
            }
        }
    }
    dirs.sort();
    dirs.dedup();
    if let Some(days) = opts.older_than_days {
        let age = Duration::from_secs(days.saturating_mul(86_400));
        if let Some(cutoff) = SystemTime::now().checked_sub(age) {
            dirs.retain(|d| is_older_than(d, cutoff));
        }
    }
    let mut collapsed: Vec<PathBuf> = Vec::with_capacity(dirs.len());
    for dir in dirs {
        if collapsed
            .last()
            .is_some_and(|parent| dir.starts_with(parent))
        {
            continue;
        }
        collapsed.push(dir);
    }
    collapsed
}

pub fn run_clean(cwd_opt: Option<&Path>, apply: ApplyMode, min_mb: f64) -> CleanReport {
    run_clean_with_options(&CleanOptions {
        cwd: cwd_opt.map(Path::to_path_buf),
        apply,
        min_mb,
        ..CleanOptions::default()
    })
}

pub fn run_clean_with_options(opts: &CleanOptions) -> CleanReport {
    let cwd = resolve_cwd(opts.cwd.as_deref());
    let threshold_mb = if opts.min_mb.is_finite() && opts.min_mb >= 0.0 {
        opts.min_mb
    } else {
        0.0
    };
    let target_dir = cwd.join("target");
    let exists = is_real_dir(&target_dir);
    let size_before = if exists {
        dir_size_bytes(&target_dir)
    } else {
        0
    };
    let mb_before = bytes_to_mb(size_before);

    let use_targeted = opts.has_targeted_flags();
    let has_cargo_gc = !use_targeted && probe_command("cargo", &["gc", "--version"]).is_some();
    let has_cargo_steward =
        !use_targeted && probe_command("cargo", &["steward", "--version"]).is_some();
    let is_apply = opts.apply == ApplyMode::Apply;

    let mut strategy = "none".to_owned();
    let mut action_result = None;
    let mut pruned_paths = Vec::new();

    let run_external_gc = |args: &[&str]| -> CleanActionResult {
        match run_command_with_timeout("cargo", args, Some(&cwd), Duration::from_secs(60)) {
            Ok(res) if res.timed_out => CleanActionResult {
                exit_code: 2,
                output: "Command timed out after 60s".to_owned(),
            },
            Ok(res) => {
                let text = if res.stdout.trim().is_empty() {
                    res.stderr
                } else {
                    res.stdout
                };
                CleanActionResult {
                    exit_code: res.exit_code,
                    output: head_chars(&text, 1500),
                }
            }
            Err(err) => CleanActionResult {
                exit_code: 2,
                output: err.to_string(),
            },
        }
    };

    if !exists {
        strategy = "skipped".to_owned();
    } else if is_apply && mb_before < threshold_mb {
        strategy = "skipped".to_owned();
        action_result = Some(CleanActionResult {
            exit_code: 0,
            output: format!(
                "skipped: target ({mb_before} MB) is below --min-mb ({threshold_mb} MB)"
            ),
        });
    } else if has_cargo_steward {
        strategy = "cargo-steward".to_owned();
        let args: &[&str] = if is_apply {
            &["steward", "gc", "--apply"]
        } else {
            &["steward", "gc"]
        };
        action_result = Some(run_external_gc(args));
    } else if has_cargo_gc {
        strategy = "cargo-gc".to_owned();
        let args: &[&str] = if is_apply {
            &["gc", "--unused"]
        } else {
            &["gc", "--unused", "--dry-run"]
        };
        action_result = Some(run_external_gc(args));
    } else if exists {
        let candidate_dirs = if use_targeted {
            collect_targeted_dirs(&target_dir, opts)
        } else {
            collect_incremental_dirs(&target_dir)
        };
        if !candidate_dirs.is_empty() {
            strategy = if use_targeted {
                "builtin-targeted".to_owned()
            } else {
                "builtin-incremental".to_owned()
            };
            pruned_paths = candidate_dirs
                .iter()
                .map(|d| {
                    d.strip_prefix(&cwd)
                        .unwrap_or(d)
                        .to_string_lossy()
                        .replace('\\', "/")
                })
                .collect();
            let reclaim_bytes: u64 = candidate_dirs.iter().map(|d| dir_size_bytes(d)).sum();
            let reclaim_mb = bytes_to_mb(reclaim_bytes);
            if is_apply {
                let mut removed = 0_usize;
                let mut failed = 0_usize;
                for d in &candidate_dirs {
                    if is_real_dir(d) && std::fs::remove_dir_all(d).is_ok() {
                        removed += 1;
                    } else {
                        failed += 1;
                    }
                }
                action_result = Some(CleanActionResult {
                    exit_code: if failed > 0 { 2 } else { 0 },
                    output: format!(
                        "Removed {removed} cache/artifact dir(s) (~{reclaim_mb} MB), {failed} failed."
                    ),
                });
            } else {
                action_result = Some(CleanActionResult {
                    exit_code: 0,
                    output: format!(
                        "Dry-run: would remove {} cache/artifact dir(s) (~{reclaim_mb} MB). Pass --apply to clean.",
                        candidate_dirs.len()
                    ),
                });
            }
        } else if use_targeted {
            strategy = "builtin-targeted".to_owned();
            action_result = Some(CleanActionResult {
                exit_code: 0,
                output: "No matching target directories found for the selected filters.".to_owned(),
            });
        }
    }

    let size_after = if is_apply && exists {
        dir_size_bytes(&target_dir)
    } else {
        size_before
    };
    let mb_after = bytes_to_mb(size_after);
    let warn_threshold_mb = if threshold_mb > 0.0 {
        threshold_mb
    } else {
        2048.0
    };
    let action_failed = action_result.as_ref().is_some_and(|r| r.exit_code != 0);
    let status = if action_failed {
        "fail"
    } else if strategy == "none" && exists && mb_before > warn_threshold_mb {
        "degraded"
    } else {
        "ok"
    };
    let exit_code = if action_failed { 2 } else { 0 };
    let recommendation = if strategy == "none" && exists {
        Some(
            "Install cargo-gc (single repo) or cargo-steward (multi-worktree) to keep ./target bounded."
                .to_owned(),
        )
    } else {
        None
    };

    CleanReport {
        status: status.to_owned(),
        exit_code,
        cwd,
        target_exists: exists,
        target_mb_before: mb_before,
        target_mb_after: mb_after,
        threshold_mb,
        strategy,
        applied: is_apply,
        older_than_days: opts.older_than_days,
        pruned_paths,
        recommendation,
        action_result,
    }
}

impl CleanReport {
    pub fn to_json(&self) -> JsonValue {
        JsonValue::from_pairs(vec![
            ("status", JsonValue::String(self.status.clone())),
            ("exit_code", JsonValue::Integer(i64::from(self.exit_code))),
            (
                "cwd",
                JsonValue::String(self.cwd.to_string_lossy().into_owned()),
            ),
            ("target_exists", JsonValue::Bool(self.target_exists)),
            ("target_mb_before", JsonValue::Number(self.target_mb_before)),
            ("target_mb_after", JsonValue::Number(self.target_mb_after)),
            ("threshold_mb", JsonValue::Number(self.threshold_mb)),
            ("strategy", JsonValue::String(self.strategy.clone())),
            ("applied", JsonValue::Bool(self.applied)),
            (
                "older_than_days",
                match self.older_than_days {
                    Some(d) => JsonValue::Integer(i64::try_from(d).unwrap_or(i64::MAX)),
                    None => JsonValue::Null,
                },
            ),
            (
                "pruned_paths",
                JsonValue::Array(
                    self.pruned_paths
                        .iter()
                        .cloned()
                        .map(JsonValue::String)
                        .collect(),
                ),
            ),
            (
                "recommendation",
                match &self.recommendation {
                    Some(r) => JsonValue::String(r.clone()),
                    None => JsonValue::Null,
                },
            ),
            (
                "action_result",
                match &self.action_result {
                    Some(ar) => JsonValue::from_pairs(vec![
                        ("exit_code", JsonValue::Integer(i64::from(ar.exit_code))),
                        ("output", JsonValue::String(ar.output.clone())),
                    ]),
                    None => JsonValue::Null,
                },
            ),
        ])
    }
}

mod analyze;

const USAGE: &str = "Usage: ohmyrust clean [--cwd <dir>] [--min-mb <n>] [--older-than <days>] [--doc] [--release] [--all-targets] [--dry-run|--apply] [--json]
       ohmyrust clean --analyze [--cwd <dir>] [--top <N>] [--json]";

pub fn run_cli(args: &[String]) -> i32 {
    if args.iter().any(|arg| arg == "--analyze") {
        return crate::cli::case_command_output(args, USAGE, analyze::run);
    }
    let mut opts = CleanOptions::default();
    let mut mode = OutputMode::Human;
    let mut cur = ArgCursor::new(args);
    while let Some(arg) = cur.next_arg() {
        if arg == "-h" || arg == "--help" {
            println!("{USAGE}");
            return 0;
        } else if arg == "--apply" {
            opts.apply = ApplyMode::Apply;
        } else if arg == "--dry-run" {
            opts.apply = ApplyMode::DryRun;
        } else if arg == "--doc" {
            opts.doc = true;
        } else if arg == "--release" {
            opts.release = true;
        } else if arg == "--all-targets" {
            opts.all_targets = true;
        } else if arg == "--json" {
            mode = OutputMode::Json;
        } else {
            match required_value(&mut cur, arg, "--cwd") {
                Ok(Some(val)) => {
                    opts.cwd = Some(PathBuf::from(val));
                    continue;
                }
                Ok(None) => {}
                Err(err) => return cli_error(mode, &err),
            }
            match required_value(&mut cur, arg, "--min-mb") {
                Ok(Some(val)) => match val.parse::<f64>() {
                    Ok(v) if v.is_finite() && v >= 0.0 => {
                        opts.min_mb = v;
                        continue;
                    }
                    _ => {
                        return cli_error(
                            mode,
                            &format!("--min-mb requires a non-negative number, got '{val}'"),
                        );
                    }
                },
                Ok(None) => {}
                Err(err) => return cli_error(mode, &err),
            }
            match required_value(&mut cur, arg, "--older-than") {
                Ok(Some(val)) => match val.parse::<u64>() {
                    Ok(days) => {
                        opts.older_than_days = Some(days);
                        continue;
                    }
                    Err(_) => {
                        return cli_error(
                            mode,
                            &format!(
                                "--older-than requires a non-negative integer days, got '{val}'"
                            ),
                        );
                    }
                },
                Ok(None) => {}
                Err(err) => return cli_error(mode, &err),
            }
            return cli_error(mode, &format!("Unexpected argument '{arg}'"));
        }
    }

    let report = run_clean_with_options(&opts);
    match mode {
        OutputMode::Json => println!("{}", report.to_json().to_pretty_string()),
        OutputMode::Human => {
            println!(
                "ohmyrust clean — target: {} MB -> {} MB (strategy: {}, applied: {})",
                report.target_mb_before, report.target_mb_after, report.strategy, report.applied
            );
            if let Some(rec) = &report.recommendation {
                println!("  * {rec}");
            }
            if let Some(ar) = &report.action_result
                && !ar.output.is_empty()
            {
                println!("{}", ar.output);
            }
        }
    }
    report.exit_code
}

#[cfg(test)]
mod tests {
    use super::{ApplyMode, CleanOptions, bytes_to_mb, run_clean_with_options};

    #[test]
    fn bytes_to_mb_rounds_to_two_decimals() {
        assert_eq!(bytes_to_mb(1_048_576), 1.0);
        assert_eq!(bytes_to_mb(524_288), 0.5);
    }

    #[test]
    fn clean_release_collapses_nested_incremental_dir() {
        let unique = format!(
            "ohmyrust-clean-nested-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        );
        let root = std::env::temp_dir().join(unique);
        let inc_dir = root.join("target/release/incremental/session");
        assert!(std::fs::create_dir_all(&inc_dir).is_ok());
        assert!(std::fs::write(inc_dir.join("dummy.bin"), vec![0u8; 262_144]).is_ok());

        let dry = run_clean_with_options(&CleanOptions {
            cwd: Some(root.clone()),
            apply: ApplyMode::DryRun,
            release: true,
            ..CleanOptions::default()
        });
        assert_eq!(dry.status, "ok");
        assert_eq!(dry.exit_code, 0);
        assert_eq!(dry.pruned_paths.len(), 1);
        assert!(
            dry.action_result
                .as_ref()
                .is_some_and(|r| r.output.contains("~0.25 MB"))
        );

        let applied = run_clean_with_options(&CleanOptions {
            cwd: Some(root.clone()),
            apply: ApplyMode::Apply,
            release: true,
            ..CleanOptions::default()
        });
        assert_eq!(applied.status, "ok");
        assert_eq!(applied.exit_code, 0);
        assert!(applied.applied);
        assert!(!root.join("target/release").exists());

        let _ = std::fs::remove_dir_all(&root);
    }
}
