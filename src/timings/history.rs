use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::{cargo_timing_dir, diff, find_latest_timing_html};
use crate::cli::{ArgCursor, required_value};
use crate::fs_util::{resolve_cwd, run_command_with_timeout};
use crate::json::{JsonValue, parse_json};

const HISTORY_FILE: &str = "timings-history.jsonl";
const MAX_TOP_CRATES: usize = 15;

#[derive(Clone)]
struct Record {
    timestamp: i64,
    commit: String,
    total_secs: f64,
    top_crates: BTreeMap<String, f64>,
}

impl Record {
    fn to_json(&self) -> JsonValue {
        JsonValue::from_pairs(vec![
            ("timestamp", JsonValue::Integer(self.timestamp)),
            ("commit", JsonValue::String(self.commit.clone())),
            ("total_secs", JsonValue::Number(self.total_secs)),
            ("top_crates", crates_json(&self.top_crates)),
        ])
    }
}

fn crates_json(crates: &BTreeMap<String, f64>) -> JsonValue {
    JsonValue::Array(
        sorted_crates(crates)
            .into_iter()
            .take(MAX_TOP_CRATES)
            .map(|(name, seconds)| {
                JsonValue::from_pairs(vec![
                    ("name", JsonValue::String(name)),
                    ("duration_secs", JsonValue::Number(seconds)),
                ])
            })
            .collect(),
    )
}

fn sorted_crates(crates: &BTreeMap<String, f64>) -> Vec<(String, f64)> {
    let mut entries: Vec<_> = crates
        .iter()
        .map(|(name, secs)| (name.clone(), *secs))
        .collect();
    entries.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    entries
}

fn history_path(cwd: &Path) -> Result<PathBuf, String> {
    let directory = cwd.join(".ohmyrust");
    match fs::symlink_metadata(&directory) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Err(format!("{} must be a real directory", directory.display()));
        }
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir(&directory)
                .map_err(|create_err| format!("{}: {create_err}", directory.display()))?;
        }
        Err(err) => return Err(format!("{}: {err}", directory.display())),
    }
    let file = directory.join(HISTORY_FILE);
    if let Ok(metadata) = fs::symlink_metadata(&file)
        && (metadata.file_type().is_symlink() || !metadata.is_file())
    {
        return Err(format!("{} must be a regular file", file.display()));
    }
    Ok(file)
}

fn record(cwd: &Path) -> Result<(Record, String), String> {
    let timing_dir = cargo_timing_dir(cwd);
    let report_path = find_latest_timing_html(&timing_dir)
        .ok_or("No Cargo timing report found. Run `ohmyrust timings --run` first.")?;
    let (total_secs, top_crates) = diff::read_report(&report_path)?;
    let commit = run_command_with_timeout(
        "git",
        &["rev-parse", "--short", "HEAD"],
        Some(cwd),
        Duration::from_secs(5),
    )
    .ok()
    .filter(|result| result.exit_code == 0)
    .map(|result| result.stdout.trim().to_owned())
    .filter(|value| !value.is_empty())
    .unwrap_or_else(|| "unknown".to_owned());
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| i64::try_from(duration.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0);
    let entry = Record {
        timestamp,
        commit,
        total_secs,
        top_crates,
    };
    let file = history_path(cwd)?;
    let mut output = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&file)
        .map_err(|err| format!("{}: {err}", file.display()))?;
    writeln!(output, "{}", entry.to_json().to_compact_string())
        .map_err(|err| format!("{}: {err}", file.display()))?;
    Ok((entry, report_path.display().to_string()))
}

fn number(value: &JsonValue) -> Option<f64> {
    let result = match value {
        JsonValue::Number(number) => *number,
        #[expect(
            clippy::cast_precision_loss,
            reason = "history durations are display-only floating-point seconds"
        )]
        JsonValue::Integer(number) => *number as f64,
        _ => return None,
    };
    result.is_finite().then_some(result)
}

fn read_record(line: &str) -> Option<Record> {
    let value = parse_json(line).ok()?;
    let object = value.as_object()?;
    let timestamp = object.get("timestamp")?;
    let timestamp = match timestamp {
        JsonValue::Integer(value) => *value,
        _ => return None,
    };
    let commit = object.get("commit")?.as_str()?.to_owned();
    let total_secs = number(object.get("total_secs")?)?;
    if total_secs < 0.0 || commit.is_empty() {
        return None;
    }
    let mut top_crates = BTreeMap::new();
    for item in object.get("top_crates")?.as_array()? {
        let crate_object = item.as_object()?;
        let name = crate_object.get("name")?.as_str()?.to_owned();
        let seconds = number(crate_object.get("duration_secs")?)?;
        if name.is_empty() || seconds < 0.0 {
            return None;
        }
        top_crates.insert(name, seconds);
    }
    Some(Record {
        timestamp,
        commit,
        total_secs,
        top_crates,
    })
}

fn load_history(cwd: &Path) -> Result<Vec<Record>, String> {
    let directory = cwd.join(".ohmyrust");
    match fs::symlink_metadata(&directory) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Err(format!("{} must be a real directory", directory.display()));
        }
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(format!("{}: {err}", directory.display())),
    }
    let path = directory.join(HISTORY_FILE);
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            return Err(format!("{} must be a regular file", path.display()));
        }
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(format!("{}: {err}", path.display())),
    }
    let content = fs::read_to_string(&path).map_err(|err| format!("{}: {err}", path.display()))?;
    let mut records: Vec<_> = content.lines().filter_map(read_record).collect();
    records.sort_by_key(|entry| entry.timestamp);
    Ok(records)
}

fn movers(previous: &Record, current: &Record) -> Vec<(String, f64)> {
    let names: BTreeSet<_> = previous
        .top_crates
        .keys()
        .chain(current.top_crates.keys())
        .collect();
    let mut changes: Vec<_> = names
        .into_iter()
        .filter_map(|name| {
            let before = previous.top_crates.get(name).copied().unwrap_or(0.0);
            let after = current.top_crates.get(name).copied().unwrap_or(0.0);
            let delta = after - before;
            (delta != 0.0).then(|| (name.clone(), delta))
        })
        .collect();
    changes.sort_by(|a, b| b.1.abs().total_cmp(&a.1.abs()).then_with(|| a.0.cmp(&b.0)));
    changes
}

fn trend(cwd: &Path, limit: usize) -> Result<(JsonValue, String), String> {
    let records = load_history(cwd)?;
    let start = records.len().saturating_sub(limit);
    let mut rows = Vec::new();
    let mut text = String::from("Commit       Total     Delta     Slowest crate changes\n");
    for index in start..records.len() {
        let current = &records[index];
        let previous = index.checked_sub(1).and_then(|prev| records.get(prev));
        let delta = previous.map(|prev| current.total_secs - prev.total_secs);
        let changes = previous
            .map(|prev| movers(prev, current))
            .unwrap_or_default();
        let change_labels: Vec<_> = changes
            .iter()
            .take(3)
            .map(|(name, seconds)| format!("{name} {seconds:+.2}s"))
            .collect();
        text.push_str(&format!(
            "{:<12} {:>7.2}s {:>8}   {}\n",
            current.commit,
            current.total_secs,
            delta.map_or_else(|| "—".to_owned(), |value| format!("{value:+.2}s")),
            if change_labels.is_empty() {
                "—".to_owned()
            } else {
                change_labels.join(", ")
            }
        ));
        let mover_json = JsonValue::Array(
            changes
                .iter()
                .take(5)
                .map(|(name, seconds)| {
                    JsonValue::from_pairs(vec![
                        ("crate", JsonValue::String(name.clone())),
                        ("delta_secs", JsonValue::Number(*seconds)),
                    ])
                })
                .collect(),
        );
        rows.push(JsonValue::from_pairs(vec![
            ("timestamp", JsonValue::Integer(current.timestamp)),
            ("commit", JsonValue::String(current.commit.clone())),
            ("total_secs", JsonValue::Number(current.total_secs)),
            (
                "delta_secs",
                delta.map_or(JsonValue::Null, JsonValue::Number),
            ),
            ("top_crates", crates_json(&current.top_crates)),
            ("crate_movers", mover_json),
        ]));
    }
    if records.is_empty() {
        text.push_str("No timing history recorded.\n");
    }
    Ok((JsonValue::Array(rows), text))
}

pub(super) fn run(args: &[String]) -> Result<(JsonValue, String, i32), String> {
    let mut cur = ArgCursor::new(args);
    let mut record_mode = false;
    let mut trend_mode = false;
    let mut cwd = None;
    let mut limit = 20_usize;
    let mut limit_set = false;
    while let Some(arg) = cur.next_arg() {
        if arg == "--json" || arg == "-h" || arg == "--help" {
            continue;
        } else if arg == "--record" {
            record_mode = true;
        } else if arg == "--trend" {
            trend_mode = true;
        } else if let Some(value) = required_value(&mut cur, arg, "--cwd")? {
            cwd = Some(PathBuf::from(value));
        } else if let Some(value) = required_value(&mut cur, arg, "--limit")? {
            limit = value
                .parse::<usize>()
                .ok()
                .filter(|value| *value > 0)
                .ok_or("--limit must be a positive integer")?;
            limit_set = true;
        } else {
            return Err(format!("Unexpected argument '{arg}'"));
        }
    }
    if record_mode == trend_mode {
        return Err("Choose exactly one of --record or --trend".to_owned());
    }
    let cwd = resolve_cwd(cwd.as_deref());
    if record_mode {
        if limit_set {
            return Err("--limit can only be used with --trend".to_owned());
        }
        let (entry, report) = record(&cwd)?;
        let text = format!(
            "Recorded {} seconds for commit {} from {}",
            entry.total_secs, entry.commit, report
        );
        return Ok((entry.to_json(), text, 0));
    }
    let (value, text) = trend(&cwd, limit)?;
    Ok((value, text, 0))
}
