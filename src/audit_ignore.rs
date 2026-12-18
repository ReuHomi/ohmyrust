//! Workspace `.ohmyrustignore` parsing, normalization, and prefix exclusion matching.

use std::fs;
use std::path::Path;

pub(crate) const IGNORE_FILE: &str = ".ohmyrustignore";

/// Check whether a `/`-separated workspace-relative path matches any exclude prefix.
pub(crate) fn is_excluded(rel_path: &str, prefixes: &[String]) -> bool {
    if prefixes.is_empty() {
        return false;
    }
    prefixes.iter().any(|raw| {
        let p = raw.replace('\\', "/");
        let mut p = p.trim_matches('/');
        while let Some(rest) = p.strip_prefix("./") {
            p = rest.trim_start_matches('/');
        }
        !p.is_empty() && (rel_path == p || rel_path.starts_with(&format!("{p}/")))
    })
}

/// Parse a single `.ohmyrustignore` line into a safe, `/`-separated relative prefix.
///
/// Returns `None` for blank lines, `#` comments, absolute paths (Unix `/`, Windows
/// `\`, UNC `\\`, or drive prefixes like `C:\` / `C:/`), and any entry containing a
/// `..` path component. In short: absolute entries (including a leading `/`), drive
/// paths, and entries with `..` are skipped.
fn parse_ignore_line(raw: &str) -> Option<String> {
    let line = raw.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }

    if line.starts_with('/') || line.starts_with('\\') {
        return None;
    }
    let bytes = line.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return None;
    }

    let normalized = line.replace('\\', "/");
    let mut parts = Vec::new();
    for segment in normalized.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            return None;
        }
        parts.push(segment);
    }

    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

/// Parse all safe relative path prefixes from `.ohmyrustignore` file content.
pub(crate) fn parse_ignore_content(content: &str) -> Vec<String> {
    let stripped = content.strip_prefix('\u{feff}').unwrap_or(content);
    stripped.lines().filter_map(parse_ignore_line).collect()
}

/// Load optional `.ohmyrustignore` entries from `cwd` without following symlinks.
///
/// Missing, symlinked, non-regular, outside-root, or unreadable files are ignored.
pub(crate) fn load_ignore_file(cwd: &Path) -> Vec<String> {
    let path = cwd.join(IGNORE_FILE);
    let Ok(meta) = fs::symlink_metadata(&path) else {
        return Vec::new();
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Vec::new();
    }
    // Fail closed: if either path cannot be canonicalized, ignore the file.
    let (Ok(canon_root), Ok(canon_file)) = (fs::canonicalize(cwd), fs::canonicalize(&path)) else {
        return Vec::new();
    };
    if !canon_file.starts_with(&canon_root) {
        return Vec::new();
    }
    let Ok(bytes) = fs::read(&path) else {
        return Vec::new();
    };
    let content = String::from_utf8_lossy(&bytes);
    parse_ignore_content(&content)
}

/// Merge CLI `--exclude` prefixes with entries from `<cwd>/.ohmyrustignore`.
pub(crate) fn merge_excludes(cli_exclude: &[String], cwd: &Path) -> Vec<String> {
    let mut merged = cli_exclude.to_vec();
    merged.extend(load_ignore_file(cwd));
    merged
}

#[cfg(test)]
mod tests {
    use super::{is_excluded, parse_ignore_content};

    #[test]
    fn parses_comments_blank_lines_and_whitespace() {
        let input = "\
\u{feff}
# Top-level comment
   # Indented comment

   generated   
\t vendor/third_party \t
   
";
        assert_eq!(
            parse_ignore_content(input),
            vec!["generated", "vendor/third_party"]
        );
    }

    #[test]
    fn normalizes_separators_dot_prefix_and_trailing_slashes() {
        let input = "\
./generated
././nested/dir/
generated/
vendor\\third_party\\
.\\win\\sub\\dir\\
crates//foo/./bar/
foo..bar
";
        assert_eq!(
            parse_ignore_content(input),
            vec![
                "generated",
                "nested/dir",
                "generated",
                "vendor/third_party",
                "win/sub/dir",
                "crates/foo/bar",
                "foo..bar",
            ]
        );
    }

    #[test]
    fn skips_dot_dot_and_absolute_entries() {
        let input = "\
.
./
..
../outside
a/../b
a/..
/etc/passwd
/generated
\\windows\\system32
\\\\server\\share
C:\\Windows
C:/Users/me
d:relative
valid/path
";
        assert_eq!(parse_ignore_content(input), vec!["valid/path"]);
    }

    #[test]
    fn handles_crlf_line_endings() {
        let input = "# comment\r\ngenerated\r\n\r\nvendor/third_party/\r\n../bad\r\n";
        assert_eq!(
            parse_ignore_content(input),
            vec!["generated", "vendor/third_party"]
        );
    }

    #[test]
    fn prefix_matching_respects_path_boundaries() {
        let prefixes = vec!["generated".to_owned(), "./vendor/foo".to_owned()];
        assert!(is_excluded("generated", &prefixes));
        assert!(is_excluded("generated/lib.rs", &prefixes));
        assert!(is_excluded("vendor/foo/bar.rs", &prefixes));
        assert!(!is_excluded("generated_extra/lib.rs", &prefixes));
        assert!(!is_excluded("src/generated/lib.rs", &prefixes));
    }
}
