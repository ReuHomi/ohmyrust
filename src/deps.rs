use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::cli::{ArgCursor, OutputMode, cli_error, required_value};
use crate::fs_util::{probe_command, resolve_cwd, run_command_with_timeout};
use crate::json::{JsonValue, parse_json};

#[derive(Debug, Clone)]
pub struct DuplicateCrate {
    pub name: String,
    pub versions: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct DepsOptions {
    pub cwd: Option<PathBuf>,
    pub fail_on_duplicates: bool,
    pub fail_on_openssl: bool,
}

#[derive(Debug, Clone)]
pub struct DepsReport {
    pub status: String,
    pub exit_code: i32,
    pub cwd: PathBuf,
    pub has_cargo_lock: bool,
    pub has_openssl_sys: bool,
    pub total_packages: usize,
    pub duplicates: Vec<DuplicateCrate>,
    pub recommendations: Vec<String>,
}

fn strip_toml_quotes(val: &str) -> Option<&str> {
    let trimmed = val.trim();
    if let Some(rest) = trimmed.strip_prefix('"') {
        rest.split('"').next()
    } else if let Some(rest) = trimmed.strip_prefix('\'') {
        rest.split('\'').next()
    } else {
        None
    }
}

/// Parses `Cargo.lock` into the active versions for each crate, without spawning subprocesses.
pub(crate) fn locked_versions(cwd: &Path) -> BTreeMap<String, Vec<String>> {
    let Ok(content) = fs::read_to_string(cwd.join("Cargo.lock")) else {
        return BTreeMap::new();
    };
    let mut pkg_versions: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut in_package = false;
    let mut current_name: Option<String> = None;
    let mut current_version: Option<String> = None;

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed == "[[package]]" {
            if let (Some(n), Some(v)) = (current_name.take(), current_version.take()) {
                pkg_versions.entry(n).or_default().push(v);
            }
            in_package = true;
            continue;
        }
        if trimmed.starts_with('[') {
            if let (Some(n), Some(v)) = (current_name.take(), current_version.take()) {
                pkg_versions.entry(n).or_default().push(v);
            }
            in_package = false;
            continue;
        }
        if !in_package {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("name")
            && let Some(after_eq) = rest.trim_start().strip_prefix('=')
            && let Some(val) = strip_toml_quotes(after_eq)
        {
            current_name = Some(val.to_owned());
        } else if let Some(rest) = trimmed.strip_prefix("version")
            && let Some(after_eq) = rest.trim_start().strip_prefix('=')
            && let Some(val) = strip_toml_quotes(after_eq)
        {
            current_version = Some(val.to_owned());
        }
    }
    if let (Some(n), Some(v)) = (current_name.take(), current_version.take()) {
        pkg_versions.entry(n).or_default().push(v);
    }

    for versions in pkg_versions.values_mut() {
        versions.sort();
        versions.dedup();
    }
    pkg_versions
}

/// Parses `Cargo.lock` and returns crates with multiple distinct versions (without spawning subprocesses).
pub(crate) fn find_duplicate_crates(cwd: &Path) -> Vec<DuplicateCrate> {
    locked_versions(cwd)
        .into_iter()
        .filter_map(|(name, versions)| {
            (versions.len() > 1).then_some(DuplicateCrate { name, versions })
        })
        .collect()
}

pub fn analyze_deps(cwd_opt: Option<&Path>) -> DepsReport {
    analyze_deps_with_options(&DepsOptions {
        cwd: cwd_opt.map(Path::to_path_buf),
        ..DepsOptions::default()
    })
}

pub fn analyze_deps_with_options(opts: &DepsOptions) -> DepsReport {
    let cwd = resolve_cwd(opts.cwd.as_deref());
    let lock_path = cwd.join("Cargo.lock");
    if !lock_path.exists() {
        return DepsReport {
            status: "ok".to_owned(),
            exit_code: 0,
            cwd,
            has_cargo_lock: false,
            has_openssl_sys: false,
            total_packages: 0,
            duplicates: Vec::new(),
            recommendations: vec![
                "No Cargo.lock found; run `cargo generate-lockfile` or `cargo check` first."
                    .to_owned(),
            ],
        };
    }

    let content = fs::read_to_string(&lock_path).unwrap_or_default();
    let mut pkg_versions: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut total_packages = 0_usize;
    let mut in_package = false;
    let mut current_name: Option<String> = None;
    let mut current_version: Option<String> = None;

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed == "[[package]]" {
            if let (Some(n), Some(v)) = (current_name.take(), current_version.take()) {
                pkg_versions.entry(n).or_default().push(v);
            }
            in_package = true;
            total_packages += 1;
            continue;
        }
        if trimmed.starts_with('[') {
            if let (Some(n), Some(v)) = (current_name.take(), current_version.take()) {
                pkg_versions.entry(n).or_default().push(v);
            }
            in_package = false;
            continue;
        }
        if !in_package {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("name")
            && let Some(after_eq) = rest.trim_start().strip_prefix('=')
            && let Some(val) = strip_toml_quotes(after_eq)
        {
            current_name = Some(val.to_owned());
        } else if let Some(rest) = trimmed.strip_prefix("version")
            && let Some(after_eq) = rest.trim_start().strip_prefix('=')
            && let Some(val) = strip_toml_quotes(after_eq)
        {
            current_version = Some(val.to_owned());
        }
    }
    if let (Some(n), Some(v)) = (current_name.take(), current_version.take()) {
        pkg_versions.entry(n).or_default().push(v);
    }

    let has_openssl_sys = pkg_versions.contains_key("openssl-sys");
    let has_native_tls = pkg_versions.contains_key("native-tls");

    let mut duplicates = Vec::new();
    for (name, mut versions) in pkg_versions {
        versions.sort();
        versions.dedup();
        if versions.len() > 1 {
            duplicates.push(DuplicateCrate { name, versions });
        }
    }

    let mut recommendations = Vec::new();
    if !duplicates.is_empty() {
        recommendations.push(format!(
            "Found {} duplicate crate(s) in Cargo.lock; run `cargo tree -d` or `cargo deny check bans` to inspect.",
            duplicates.len()
        ));
    }
    if has_openssl_sys || has_native_tls {
        recommendations.push(
            "Detected openssl-sys/native-tls in Cargo.lock; prefer pure-Rust `rustls` to simplify cross-compilation."
                .to_owned(),
        );
    }
    if probe_command("cargo", &["audit", "--version"]).is_some()
        && let Ok(res) = run_command_with_timeout(
            "cargo",
            &["audit", "--json", "--no-fetch"],
            Some(&cwd),
            Duration::from_secs(15),
        )
        && let Ok(val) = parse_json(&res.stdout)
        && let Some(vulns) = val
            .as_object()
            .and_then(|o| o.get("vulnerabilities"))
            .and_then(JsonValue::as_object)
            .and_then(|v| v.get("count"))
        && let Some(count_str) = match vulns {
            JsonValue::Integer(i) if *i > 0 => Some(i.to_string()),
            JsonValue::Number(n) if *n > 0.0 => Some(format!("{n:.0}")),
            _ => None,
        }
    {
        recommendations.push(format!(
            "cargo-audit (offline DB) reported {count_str} vulnerability/advisory hit(s); run `cargo audit`."
        ));
    }

    let fail_dups = opts.fail_on_duplicates && !duplicates.is_empty();
    let fail_openssl = opts.fail_on_openssl && (has_openssl_sys || has_native_tls);
    let failed = fail_dups || fail_openssl;

    DepsReport {
        status: if failed { "fail" } else { "ok" }.to_owned(),
        exit_code: if failed { 2 } else { 0 },
        cwd,
        has_cargo_lock: true,
        has_openssl_sys,
        total_packages,
        duplicates,
        recommendations,
    }
}

impl DepsReport {
    pub fn to_json(&self) -> JsonValue {
        let dups_json: Vec<JsonValue> = self
            .duplicates
            .iter()
            .map(|d| {
                JsonValue::from_pairs(vec![
                    ("name", JsonValue::String(d.name.clone())),
                    (
                        "versions",
                        JsonValue::Array(
                            d.versions.iter().cloned().map(JsonValue::String).collect(),
                        ),
                    ),
                ])
            })
            .collect();

        JsonValue::from_pairs(vec![
            ("status", JsonValue::String(self.status.clone())),
            ("exit_code", JsonValue::Integer(i64::from(self.exit_code))),
            (
                "cwd",
                JsonValue::String(self.cwd.to_string_lossy().into_owned()),
            ),
            ("has_cargo_lock", JsonValue::Bool(self.has_cargo_lock)),
            ("has_openssl_sys", JsonValue::Bool(self.has_openssl_sys)),
            (
                "total_packages",
                JsonValue::Integer(i64::try_from(self.total_packages).unwrap_or(0)),
            ),
            (
                "duplicate_count",
                JsonValue::Integer(i64::try_from(self.duplicates.len()).unwrap_or(0)),
            ),
            ("duplicates", JsonValue::Array(dups_json)),
            (
                "recommendations",
                JsonValue::Array(
                    self.recommendations
                        .iter()
                        .cloned()
                        .map(JsonValue::String)
                        .collect(),
                ),
            ),
        ])
    }
}

const USAGE: &str =
    "Usage: ohmyrust deps [--cwd <dir>] [--fail-on-duplicates] [--fail-on-openssl] [--json]";

pub fn run_cli(args: &[String]) -> i32 {
    let mut opts = DepsOptions::default();
    let mut mode = OutputMode::Human;
    let mut cur = ArgCursor::new(args);
    while let Some(arg) = cur.next_arg() {
        if arg == "-h" || arg == "--help" {
            println!("{USAGE}");
            return 0;
        } else if arg == "--json" {
            mode = OutputMode::Json;
        } else if arg == "--fail-on-duplicates" {
            opts.fail_on_duplicates = true;
        } else if arg == "--fail-on-openssl" {
            opts.fail_on_openssl = true;
        } else {
            match required_value(&mut cur, arg, "--cwd") {
                Ok(Some(val)) => {
                    opts.cwd = Some(PathBuf::from(val));
                    continue;
                }
                Ok(None) => {}
                Err(err) => return cli_error(mode, &err),
            }
            return cli_error(mode, &format!("Unexpected argument '{arg}'"));
        }
    }

    let report = analyze_deps_with_options(&opts);
    match mode {
        OutputMode::Json => println!("{}", report.to_json().to_pretty_string()),
        OutputMode::Human => {
            println!(
                "ohmyrust deps — {} packages, {} duplicate crate(s) ({})",
                report.total_packages,
                report.duplicates.len(),
                report.cwd.display()
            );
            for d in &report.duplicates {
                println!("  - {}: {}", d.name, d.versions.join(", "));
            }
            for r in &report.recommendations {
                println!("  * {r}");
            }
        }
    }

    report.exit_code
}
