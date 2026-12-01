//! Deterministic hover token detector for terminal grid lines.
//! Extracts file paths, URLs, and OSC 8 hyperlinks under the hovered column
//! while filtering out noisy system pseudo-paths (`/dev/*`, `/proc/*`, `/sys/*`).

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HoverKind {
    Url,
    Path,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HoverCandidate {
    pub kind: HoverKind,
    pub target: String,
    pub line: Option<usize>,
    pub start_col: usize,
    pub end_col: usize,
}

/// Inspects `osc8_url` (highest priority) or the token surrounding `col` in `line_text`.
pub fn detect_hover_candidate(
    line_text: &str,
    col: usize,
    osc8_url: Option<&str>,
) -> Option<HoverCandidate> {
    if let Some(uri) = osc8_url.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(clean_path) = uri
            .strip_prefix("file://localhost")
            .or_else(|| uri.strip_prefix("file://"))
        {
            let (path, line) = split_path_and_line(clean_path);
            if is_valid_path_candidate(path) {
                return Some(HoverCandidate {
                    kind: HoverKind::Path,
                    target: path.to_owned(),
                    line,
                    start_col: col,
                    end_col: col.saturating_add(1),
                });
            }
        } else if uri.starts_with("http://") || uri.starts_with("https://") {
            return Some(HoverCandidate {
                kind: HoverKind::Url,
                target: uri.to_owned(),
                line: None,
                start_col: col,
                end_col: col.saturating_add(1),
            });
        }
    }

    let chars: Vec<char> = line_text.chars().collect();
    if col >= chars.len() || is_boundary(chars[col]) {
        return None;
    }

    let mut start = col;
    while start > 0 && !is_boundary(chars[start - 1]) {
        start -= 1;
    }
    let mut end = col + 1;
    while end < chars.len() && !is_boundary(chars[end]) {
        end += 1;
    }

    let raw: String = chars[start..end].iter().collect();
    let trimmed = trim_wrappers(&raw);
    if trimmed.len() < 3 {
        return None;
    }

    if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        return Some(HoverCandidate {
            kind: HoverKind::Url,
            target: trimmed.to_owned(),
            line: None,
            start_col: start,
            end_col: end,
        });
    }

    let (path_part, line_no) = split_path_and_line(trimmed);
    if is_valid_path_candidate(path_part) {
        return Some(HoverCandidate {
            kind: HoverKind::Path,
            target: path_part.to_owned(),
            line: line_no,
            start_col: start,
            end_col: end,
        });
    }

    None
}

fn is_boundary(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '"' | '\'' | '`' | '<' | '>' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | ';'
        )
}

fn trim_wrappers(s: &str) -> &str {
    s.trim_matches(|c: char| matches!(c, ',' | '.' | ':' | '!' | '?' | '*' | '`' | '"' | '\''))
}

pub fn split_path_and_line(raw: &str) -> (&str, Option<usize>) {
    if let Some((left, right)) = raw.rsplit_once('#')
        && let Some(rest) = right.strip_prefix('L')
        && let Ok(line) = rest.split('-').next().unwrap_or("").parse::<usize>()
    {
        return (left, Some(line));
    }
    if let Some((left, right)) = raw.rsplit_once(':')
        && let Ok(line) = right.parse::<usize>()
        && (left.contains('/') || left.contains('.'))
    {
        return (left, Some(line));
    }
    (raw, None)
}

fn is_valid_path_candidate(path: &str) -> bool {
    if path.len() < 3 || path.contains("://") {
        return false;
    }
    for noisy in ["/dev/", "/proc/", "/sys/", "/run/lock"] {
        if path.starts_with(noisy) || path == noisy.trim_end_matches('/') {
            return false;
        }
    }
    if path.starts_with("~/") || path.starts_with("./") || path.starts_with("../") {
        return true;
    }
    if path.starts_with('/') {
        let segments = path.split('/').filter(|s| !s.is_empty()).count();
        return segments >= 2;
    }
    if let Some((_dir, file)) = path.rsplit_once('/') {
        return !file.is_empty() && file.contains('.');
    }
    // Single filename with well-known inspectable extension.
    if let Some((_, ext)) = path.rsplit_once('.') {
        return matches!(
            ext.to_ascii_lowercase().as_str(),
            "rs" | "ts"
                | "tsx"
                | "js"
                | "jsx"
                | "py"
                | "md"
                | "toml"
                | "json"
                | "yaml"
                | "yml"
                | "sql"
                | "tla"
                | "png"
                | "jpg"
                | "jpeg"
                | "webp"
                | "svg"
                | "pdf"
                | "mp4"
                | "webm"
                | "html"
                | "csv"
                | "diff"
                | "patch"
        );
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_paths_urls_and_ignores_dev_null() {
        let line =
            "ver /home/user/captures/demo.png y src/main.rs:42 en https://example.com >/dev/null";
        let p1 = detect_hover_candidate(line, 10, None).unwrap();
        assert_eq!(p1.kind, HoverKind::Path);
        assert_eq!(p1.target, "/home/user/captures/demo.png");

        let p2 = detect_hover_candidate(line, 42, None).unwrap();
        assert_eq!(p2.target, "src/main.rs");
        assert_eq!(p2.line, Some(42));

        let u = detect_hover_candidate(line, 60, None).unwrap();
        assert_eq!(u.kind, HoverKind::Url);
        assert_eq!(u.target, "https://example.com");

        assert!(detect_hover_candidate(line, line.len() - 3, None).is_none());
    }
}
