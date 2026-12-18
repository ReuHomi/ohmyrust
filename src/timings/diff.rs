use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use super::crate_totals;
use crate::cli::{ArgCursor, StrictMode, required_value};
use crate::fs_util::resolve_cwd;
use crate::json::JsonValue;

fn total_secs(html: &str) -> Option<f64> {
    // Cargo rounds the chart's DURATION up to whole seconds. The summary
    // preserves tenths and may append a human-readable minutes breakdown.
    let cell = html
        .split_once("Total time:</td>")?
        .1
        .trim_start()
        .strip_prefix("<td>")?
        .split_once("</td>")?
        .0;
    let seconds = cell.split_once('s')?.0.trim().parse::<f64>().ok()?;
    (seconds.is_finite() && seconds >= 0.0).then_some(seconds)
}

pub(super) fn read_report(path: &Path) -> Result<(f64, BTreeMap<String, f64>), String> {
    let html = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    total_secs(&html)
        .zip(crate_totals(&html, StrictMode::Strict))
        .ok_or_else(|| format!("Invalid Cargo timing report: {}", path.display()))
}

pub(super) fn run(args: &[String]) -> Result<(JsonValue, String, i32), String> {
    let mut cur = ArgCursor::new(args);
    let mut paths = None;
    let mut limit = None;
    let mut cwd = None;
    while let Some(arg) = cur.next_arg() {
        if arg == "--json" {
            continue;
        } else if arg == "--diff" && paths.is_none() {
            paths = Some(
                cur.take_optional_positional()
                    .zip(cur.take_optional_positional())
                    .ok_or("--diff requires <base.html> <head.html>")?,
            );
        } else if let Some(dir) = required_value(&mut cur, arg, "--cwd")? {
            cwd = Some(Path::new(dir));
        } else if let Some(raw) = required_value(&mut cur, arg, "--max-regression-pct")? {
            limit = Some(
                raw.parse::<f64>()
                    .ok()
                    .filter(|n| n.is_finite() && *n >= 0.0)
                    .ok_or("--max-regression-pct requires a non-negative finite number")?,
            );
        } else {
            return Err(format!("Unexpected argument '{arg}' with --diff"));
        }
    }

    let (base, head) = paths.ok_or("--max-regression-pct requires --diff")?;
    let cwd = resolve_cwd(cwd);
    let (before, base_units) = read_report(&cwd.join(base))?;
    let (after, head_units) = read_report(&cwd.join(head))?;
    let mut deltas = head_units;
    for (name, secs) in base_units {
        *deltas.entry(name).or_default() -= secs;
    }
    let mut changes: Vec<_> = deltas
        .into_iter()
        .map(|(name, delta)| (name, (delta * 100.0).round() / 100.0))
        .filter(|(_, delta)| *delta != 0.0)
        .collect();
    changes.sort_by(|a, b| b.1.total_cmp(&a.1));

    // Compare the reported tenths so equality at the threshold passes.
    let base_ticks = (before * 10.0).round();
    let change_ticks = (after * 10.0).round() - base_ticks;
    let delta = change_ticks / 10.0;
    let failed = limit.is_some_and(|pct| {
        change_ticks > 0.0 && (base_ticks == 0.0 || change_ticks * 100.0 / base_ticks > pct)
    });
    let code = if failed { 2 } else { 0 };
    let mut text = format!("Total time: {before:.1}s -> {after:.1}s ({delta:+.1}s)");
    let mut rows = |title: &str, entries: &[(String, f64)]| {
        text.push_str(&format!("\n{title}:"));
        JsonValue::Array(
            entries
                .iter()
                .take(15)
                .map(|(name, secs)| {
                    text.push_str(&format!("\n  {name} {secs:+.2}s"));
                    JsonValue::from_pairs(vec![
                        ("name", JsonValue::String(name.clone())),
                        ("delta_secs", JsonValue::Number(*secs)),
                    ])
                })
                .collect(),
        )
    };
    let split = changes.partition_point(|(_, delta)| *delta > 0.0);
    changes[split..].reverse();
    let json = JsonValue::from_pairs(vec![
        (
            "status",
            JsonValue::String(if failed { "fail" } else { "ok" }.to_owned()),
        ),
        ("exit_code", JsonValue::Integer(i64::from(code))),
        ("base_secs", JsonValue::Number(before)),
        ("head_secs", JsonValue::Number(after)),
        ("delta_secs", JsonValue::Number(delta)),
        ("regressed", rows("Regressed", &changes[..split])),
        ("improved", rows("Improved", &changes[split..])),
    ]);
    if let Some(pct) = limit.filter(|_| failed) {
        text.push_str(&format!("\nBuild time regression exceeds {pct}%"));
    }
    Ok((json, text, code))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguishes_a_cached_build_from_missing_or_incomplete_units() {
        assert_eq!(
            crate_totals("const UNIT_DATA = [];", StrictMode::Strict),
            Some(BTreeMap::new())
        );
        for html in [
            "",
            "const UNIT_DATA = [",
            r#"const UNIT_DATA = [{"name":"a"}];"#,
        ] {
            assert!(crate_totals(html, StrictMode::Strict).is_none());
        }
    }

    #[test]
    fn uses_elapsed_seconds_even_for_long_builds() {
        let html = "<td>Total time:</td><td>75.6s (1m 15.6s)</td><script>DURATION = 76;</script>";
        assert_eq!(total_secs(html), Some(75.6));
        assert_eq!(total_secs("<script>DURATION = 76;</script>"), None);
    }
}
