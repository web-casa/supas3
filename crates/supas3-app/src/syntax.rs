// SPDX-License-Identifier: AGPL-3.0-or-later
//! Syntax language inference and dual-dimension performance guardrails for
//! `gpui-kit`'s `syntect` (`fancy-regex`) highlighter.
//!
//! Because `syntect` parses line-by-line with backtracking regexes and has no
//! internal per-line length ceiling, minified single-line JSON/JS/CSS payloads
//! can stall the UI thread even well below 512 KiB. [`effective_highlight_language`]
//! enforces both a total byte cap (`512 KiB`) and a per-line byte cap (`4 KiB`)
//! in a single O(N) newline scan before handing any language token to `EditorState`
//! or `DiffState`.

/// Maximum total UTF-8 byte length eligible for syntax highlighting (512 KiB).
pub const HIGHLIGHT_MAX_BYTES: usize = 512 * 1024;

/// Maximum single-line byte length eligible for syntax highlighting (4 KiB).
pub const HIGHLIGHT_MAX_LINE_BYTES: usize = 4 * 1024;

/// Maximum line length for inline word/character diffing inside `DiffState`.
pub const DIFF_INLINE_MAX_LINE_LEN: usize = 2 * 1024;

/// Infers a `gpui-kit` / `syntect` language identifier from a file name or key.
/// Falls back to `"text"` (plain unhighlighted text) when unknown.
pub fn infer_language(name_or_key: &str) -> &'static str {
    let base = name_or_key
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(name_or_key)
        .trim();
    if base.is_empty() {
        return "text";
    }
    let lower = base.to_ascii_lowercase();
    match lower.as_str() {
        "dockerfile" | "containerfile" => return "dockerfile",
        "makefile" | "gnumakefile" => return "make",
        ".gitignore" | ".dockerignore" | ".ignore" => return "gitignore",
        ".env" | ".env.local" | ".env.example" | ".env.production" => return "bash",
        _ => {}
    }
    if lower.starts_with("dockerfile.") {
        return "dockerfile";
    }

    let Some((_, ext)) = lower.rsplit_once('.') else {
        return "text";
    };
    match ext {
        "json" | "jsonl" | "geojson" | "webmanifest" => "json",
        "yaml" | "yml" => "yaml",
        "toml" => "toml",
        "xml" | "svg" | "plist" | "xhtml" | "csproj" | "props" => "xml",
        "html" | "htm" => "html",
        "css" => "css",
        "scss" | "sass" => "scss",
        "js" | "mjs" | "cjs" => "javascript",
        // `two-face`'s `fancy-regex` bundle excludes Babel JSX (`"jsx"`) and PowerShell,
        // while `TypescriptReact` (`"tsx"`) highlights JSX syntax cleanly.
        "jsx" => "tsx",
        "ts" | "mts" | "cts" => "typescript",
        "tsx" => "tsx",
        "rs" => "rust",
        "py" | "pyi" => "python",
        "go" => "go",
        "java" => "java",
        "kt" | "kts" => "kotlin",
        "c" | "h" => "c",
        "cc" | "cpp" | "cxx" | "hpp" | "hxx" => "cpp",
        "cs" => "csharp",
        "rb" => "ruby",
        "php" => "php",
        "lua" => "lua",
        "sql" => "sql",
        "sh" | "bash" | "zsh" | "env" => "bash",
        "ps1" => "text",
        "bat" | "cmd" => "bat",
        "md" | "markdown" | "mdx" => "markdown",
        "ini" | "cfg" | "conf" | "properties" => "ini",
        "tf" | "hcl" => "terraform",
        "dockerfile" => "dockerfile",
        "makefile" | "mk" => "make",
        "diff" | "patch" => "diff",
        _ => "text",
    }
}

/// Returns `true` if `text` exceeds [`HIGHLIGHT_MAX_BYTES`] or contains any
/// single line longer than [`HIGHLIGHT_MAX_LINE_BYTES`].
pub fn exceeds_highlight_limits(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.len() > HIGHLIGHT_MAX_BYTES {
        return true;
    }
    let mut line_start = 0usize;
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'\n' {
            if idx - line_start > HIGHLIGHT_MAX_LINE_BYTES {
                return true;
            }
            line_start = idx + 1;
        }
    }
    bytes.len() - line_start > HIGHLIGHT_MAX_LINE_BYTES
}

/// Resolves `(effective_language, was_degraded_for_perf)`.
///
/// When `desired != "text"` and `text` exceeds either total-bytes or max-line
/// guardrails, returns `("text", true)` so callers disable syntax highlighting
/// and code folding cleanly.
pub fn effective_highlight_language(desired: &'static str, text: &str) -> (&'static str, bool) {
    if desired == "text" {
        return ("text", false);
    }
    if exceeds_highlight_limits(text) {
        ("text", true)
    } else {
        (desired, false)
    }
}

/// Zero-allocation O(N) check whether a GPUI [`gpui_kit::base::input::Rope`]
/// exceeds [`HIGHLIGHT_MAX_BYTES`] or contains any single line longer than
/// [`HIGHLIGHT_MAX_LINE_BYTES`].
pub fn rope_exceeds_highlight_limits(rope: &gpui_kit::base::input::Rope) -> bool {
    if rope.len() > HIGHLIGHT_MAX_BYTES {
        return true;
    }
    let mut cur_line_len = 0usize;
    for chunk in rope.chunks() {
        for &b in chunk.as_bytes() {
            if b == b'\n' {
                if cur_line_len > HIGHLIGHT_MAX_LINE_BYTES {
                    return true;
                }
                cur_line_len = 0;
            } else {
                cur_line_len += 1;
                if cur_line_len > HIGHLIGHT_MAX_LINE_BYTES {
                    return true;
                }
            }
        }
    }
    cur_line_len > HIGHLIGHT_MAX_LINE_BYTES
}

/// Resolves `(effective_language, was_degraded_for_perf)` on a live `Rope`
/// without allocating a contiguous String copy.
pub fn effective_highlight_language_for_rope(
    desired: &'static str,
    rope: &gpui_kit::base::input::Rope,
) -> (&'static str, bool) {
    if desired == "text" {
        return ("text", false);
    }
    if rope_exceeds_highlight_limits(rope) {
        ("text", true)
    } else {
        (desired, false)
    }
}

/// Zero-allocation comparison between an editor `Rope` and a reference `&str`.
pub fn rope_equals(rope: &gpui_kit::base::input::Rope, expected: &str) -> bool {
    if rope.len() != expected.len() {
        return false;
    }
    let mut rest = expected.as_bytes();
    for chunk in rope.chunks() {
        let bytes = chunk.as_bytes();
        if !rest.starts_with(bytes) {
            return false;
        }
        rest = &rest[bytes.len()..];
    }
    rest.is_empty()
}

/// Sanitizes an arbitrary S3 object key, version ID, or label for single-line UI
/// display by replacing ASCII/Unicode control characters, Unicode line/paragraph
/// separators, and Trojan-Source bidirectional overrides with visible markers or `?`.
pub fn sanitize_display_label(raw: &str) -> String {
    raw.chars()
        .map(|ch| match ch {
            '\n' | '\u{2028}' | '\u{2029}' => '↵',
            '\r' => '␍',
            '\t' => '⇥',
            '\0' => '␀',
            '\u{200E}'
            | '\u{200F}'
            | '\u{061C}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}' => '?',
            c if c.is_control() => '?',
            c => c,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn language_inference_handles_case_extensionless_and_unknown_files() {
        assert_eq!(infer_language("dir/CONFIG.JSON"), "json");
        assert_eq!(infer_language("assets/icon.SVG"), "xml");
        assert_eq!(infer_language("build/Dockerfile"), "dockerfile");
        assert_eq!(infer_language("build/Dockerfile.prod"), "dockerfile");
        assert_eq!(infer_language("Makefile"), "make");
        assert_eq!(infer_language(".env.production"), "bash");
        assert_eq!(infer_language("src/main.rs"), "rust");
        assert_eq!(infer_language("notes.txt"), "text");
        assert_eq!(infer_language("README"), "text");
    }

    #[test]
    fn dual_dimension_guard_catches_512kib_minified_single_line_fast() {
        // Normal formatted JSON -> highlighted as "json", not degraded.
        let pretty = "{\n  \"hello\": \"world\"\n}\n";
        assert_eq!(
            effective_highlight_language("json", pretty),
            ("json", false)
        );

        // 8 KiB single-line minified JSON (well under 512 KiB total, > 4 KiB line) -> degraded!
        let minified_8k = format!("{{\"data\":\"{}\"}}", "a".repeat(8 * 1024));
        assert!(minified_8k.len() < HIGHLIGHT_MAX_BYTES);
        assert_eq!(
            effective_highlight_language("json", &minified_8k),
            ("text", true)
        );

        // 512 KiB single-line minified JS stress test: O(N) guard must complete in < 25ms.
        let minified_512k = format!("const x=\"{}\";", "x".repeat(512 * 1024 - 16));
        let start = Instant::now();
        let (lang, degraded) = effective_highlight_language("javascript", &minified_512k);
        let elapsed = start.elapsed();
        assert_eq!((lang, degraded), ("text", true));
        assert!(
            elapsed.as_millis() < 50,
            "dual-dimension guard took too long: {elapsed:?}"
        );

        // Multi-line file > 512 KiB with short lines -> also degraded!
        let many_short_lines = "let a = 1;\n".repeat(60_000);
        assert!(many_short_lines.len() > HIGHLIGHT_MAX_BYTES);
        assert_eq!(
            effective_highlight_language("rust", &many_short_lines),
            ("text", true)
        );
    }

    #[test]
    fn sanitize_display_label_neutralizes_newlines_and_controls() {
        assert_eq!(
            sanitize_display_label("a/b\n--- a/evil\r\0.txt"),
            "a/b↵--- a/evil␍␀.txt"
        );
    }
}
