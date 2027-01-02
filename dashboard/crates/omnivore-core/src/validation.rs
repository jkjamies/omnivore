//! Input validation for values that get interpolated into outbound URLs.
//!
//! Several code paths build GitHub API / raw.githubusercontent.com URLs by
//! formatting caller-supplied strings straight into a path
//! (`{api_base}/repos/{repo}/issues/{n}/comments`). Without validation a value
//! like `owner/repo/../../user` lets a caller pivot the request to a different
//! API endpoint once the HTTP client normalises the path. These helpers are the
//! single gate every such value goes through.

/// Validate a GitHub repository slug (`owner/name`).
///
/// Accepts exactly two non-empty segments made of characters GitHub actually
/// allows in owner and repository names. Notably rejects `.`/`..` segments,
/// extra slashes, whitespace, and anything that could alter the shape of a URL
/// path it is interpolated into.
pub fn is_valid_repo_slug(repo: &str) -> bool {
    let mut parts = repo.split('/');
    let (Some(owner), Some(name), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    is_valid_owner(owner) && is_valid_repo_name(name)
}

fn is_valid_owner(owner: &str) -> bool {
    !owner.is_empty()
        && owner.len() <= 39
        && owner != "."
        && owner != ".."
        && owner
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn is_valid_repo_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 100
        && name != "."
        && name != ".."
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// Validate a repository-relative file path before it is appended to a URL.
///
/// Rejects absolute paths, `..` traversal, empty segments, control
/// characters, and `?`/`#`/`%`, which would end or re-encode the URL path and
/// fetch a different file. Coverage reports supply these paths, so they are
/// attacker controlled on an open dashboard.
pub fn is_safe_repo_path(path: &str) -> bool {
    if path.is_empty() || path.len() > 1024 || path.starts_with('/') || path != path.trim() {
        return false;
    }
    if path
        .chars()
        .any(|c| c.is_control() || matches!(c, '\\' | '?' | '#' | '%'))
    {
        return false;
    }
    path.split('/').all(|seg| {
        let trimmed = seg.trim();
        !trimmed.is_empty() && trimmed != "." && trimmed != ".."
    })
}

/// Validate a coverage target/flag name (e.g., `JVM_UNIT`, `unit`, `integration`,
/// `android-instrumented`). Accepts non-empty ASCII alphanumeric strings with
/// `-` or `_`, up to 64 characters.
pub fn is_valid_target(target: &str) -> bool {
    !target.is_empty()
        && target.len() <= 64
        && target
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
}

/// Validate a project identifier (used in URLs, DB primary keys, and API keys).
///
/// Rejects empty/blank IDs, leading/trailing whitespace, IDs longer than 128 bytes,
/// control characters, path separators (`/` and `\`), and dot-segments (`.` and `..`)
/// which would break single-segment routing or cause URL path traversal.
pub fn validate_project_id(id: &str) -> Result<(), String> {
    if id.is_empty() || id.trim().is_empty() || id != id.trim() || id.len() > 128 {
        return Err(
            "Project id must be 1 to 128 characters without leading or trailing whitespace"
                .to_string(),
        );
    }
    if id.chars().any(char::is_control)
        || id.contains('/')
        || id.contains('\\')
        || id == "."
        || id == ".."
    {
        return Err("Project id contains invalid path or control characters".to_string());
    }
    Ok(())
}

/// Validate a human-readable project display name.
pub fn validate_project_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty() || name.len() > 256 {
        return Err("Project name must be between 1 and 256 characters".to_string());
    }
    if name.chars().any(char::is_control) {
        return Err("Project name must not contain control characters".to_string());
    }
    Ok(())
}

/// Returns `true` if `path` starts with a path separator or contains any segment
/// that browsers / WHATWG URL parsers normalize as a dot-segment (`.`, `..`,
/// `%2e`, `%2e%2e`, `.%2e`, `%2e.` case-insensitively, ignoring whitespace).
///
/// Use this before emitting untrusted coverage paths into browser `href` or
/// `hx-get` URLs so a crafted report path cannot pivot a relative URL to
/// another same-origin route.
pub fn has_url_dot_segments(path: &str) -> bool {
    if path.starts_with('/') || path.starts_with('\\') {
        return true;
    }
    path.split(['/', '\\']).any(|seg| {
        let lower = seg.trim().to_ascii_lowercase();
        matches!(
            lower.as_str(),
            "." | ".." | "%2e" | "%2e%2e" | ".%2e" | "%2e."
        )
    })
}

/// Percent-encode a single URL path segment (RFC 3986 unreserved characters pass through).
///
/// Exact `.` and `..` are encoded as `%2E` / `%2E%2E` for RFC 3986 callers,
/// **however** WHATWG URL parsers (modern browsers, `url`, `reqwest`) still
/// normalize `%2e`/`%2e%2e` as dot-segments — untrusted paths must also be
/// validated with [`is_safe_repo_path`], [`validate_project_id`], or
/// [`has_url_dot_segments`].
pub fn percent_encode_path_segment(s: &str) -> String {
    if s == "." {
        return "%2E".to_string();
    }
    if s == ".." {
        return "%2E%2E".to_string();
    }
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

/// Percent-encode a `/`-separated URL path segment-by-segment, preserving `/`
/// separators so nested file paths work in URLs even when segments contain `#`,
/// `?`, `%`, or spaces.
pub fn percent_encode_path(path: &str) -> String {
    path.split('/')
        .map(percent_encode_path_segment)
        .collect::<Vec<_>>()
        .join("/")
}

/// Sanitize arbitrary text for safe interpolation into a Markdown table cell or
/// inline code span (prevents table column breakout even when input contains
/// `\|`, backtick breakout, and control-character/newline injection).
pub fn sanitize_markdown_cell(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            // Replace pipe with broken bar (¦) rather than `\|` so a preceding
            // backslash (`\|` -> `\\|`) cannot unescape the delimiter in GFM.
            '|' => out.push('¦'),
            '`' => out.push('\''),
            '\r' | '\n' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Sanitize untrusted text rendered *outside* backticks in Markdown documents
/// (headings, bullet labels, unquoted table cells) to prevent HTML/link/image
/// injection as well as table column breakout.
pub fn sanitize_markdown_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '|' => out.push('¦'),
            '`' => out.push('\''),
            '\\' | '[' | ']' | '<' | '>' => {
                out.push('\\');
                out.push(c);
            }
            '\r' | '\n' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_ordinary_slugs() {
        assert!(is_valid_repo_slug("jkjamies/omnivore"));
        assert!(is_valid_repo_slug("some-org/my_repo.js"));
    }

    #[test]
    fn rejects_path_pivots_and_junk() {
        // The traversal cases are the reason this function exists: a client
        // controlled slug must not be able to retarget the API path.
        assert!(!is_valid_repo_slug("owner/repo/../../user"));
        assert!(!is_valid_repo_slug("../../user"));
        assert!(!is_valid_repo_slug("owner"));
        assert!(!is_valid_repo_slug("owner/repo/extra"));
        assert!(!is_valid_repo_slug("owner/"));
        assert!(!is_valid_repo_slug("/repo"));
        assert!(!is_valid_repo_slug(""));
        assert!(!is_valid_repo_slug("own er/repo"));
        assert!(!is_valid_repo_slug("owner/re po"));
        assert!(!is_valid_repo_slug("owner/repo?x=1"));
        assert!(!is_valid_repo_slug("owner/repo#frag"));
        assert!(!is_valid_repo_slug("owner:pass@host/repo"));
    }

    #[test]
    fn accepts_ordinary_paths() {
        assert!(is_safe_repo_path("app/src/main/kotlin/Foo.kt"));
        assert!(is_safe_repo_path("main.go"));
    }

    #[test]
    fn rejects_traversal_paths() {
        assert!(!is_safe_repo_path("../secrets"));
        assert!(!is_safe_repo_path("app/../../etc/passwd"));
        assert!(!is_safe_repo_path("/etc/passwd"));
        assert!(!is_safe_repo_path("app//foo"));
        assert!(!is_safe_repo_path(""));
        assert!(!is_safe_repo_path("README.md?ref=attacker-branch"));
        assert!(!is_safe_repo_path("src/a.kt#frag"));
        assert!(!is_safe_repo_path("src/%2e%2e/secret"));
        assert!(!is_safe_repo_path("a\nb"));
    }
}
