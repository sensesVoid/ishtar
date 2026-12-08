//! Format-specific artifact previews (AUT-04).
//!
//! [`build_preview`] turns stored bytes into a structured, capped
//! payload the web UI renders natively: Markdown (source text plus a
//! safe escaped HTML rendering), code (read-only text with a language
//! hint), CSV/TSV (first 100 data rows, 20 columns), JSON (parsed tree,
//! 1 MB input cap), images/PDF (native, bytes stay behind the blob
//! endpoint), and everything else as metadata + download.

use serde::Serialize;
use serde_json::Value;

use crate::service::normalize_mime;

/// Hard caps applied to every text-shaped preview.
pub const TEXT_CAP_BYTES: usize = 1024 * 1024;
/// CSV/TSV data rows returned.
pub const MAX_TABLE_ROWS: usize = 100;
/// CSV/TSV columns returned per row.
pub const MAX_TABLE_COLS: usize = 20;

/// How the UI should render a preview.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PreviewKind {
    Markdown,
    Code,
    Csv,
    Tsv,
    Json,
    Text,
    Image,
    Pdf,
    Metadata,
}

/// A capped, render-ready preview of one artifact version.
#[derive(Clone, Debug, Serialize)]
pub struct PreviewData {
    pub name: String,
    pub mime: String,
    pub size: i64,
    pub sha256: String,
    pub version: i32,
    pub kind: PreviewKind,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub html: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub headers: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub rows: Vec<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_rows: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
}

fn base(
    name: &str,
    mime: &str,
    size: i64,
    sha256: &str,
    version: i32,
    kind: PreviewKind,
) -> PreviewData {
    PreviewData {
        name: name.to_owned(),
        mime: normalize_mime(mime),
        size,
        sha256: sha256.to_owned(),
        version,
        kind,
        truncated: false,
        text: None,
        html: None,
        language: None,
        headers: Vec::new(),
        rows: Vec::new(),
        total_rows: None,
        value: None,
    }
}

/// Build the capped preview payload for `bytes`.
pub fn build_preview(
    name: &str,
    mime: &str,
    size: i64,
    sha256: &str,
    version: i32,
    bytes: &[u8],
) -> PreviewData {
    let mime = normalize_mime(mime);
    let ext = extension(name);
    let truncated_input = bytes.len() > TEXT_CAP_BYTES;
    let text_of = |limit: usize| -> (String, bool) {
        let slice = &bytes[..bytes.len().min(limit)];
        let text = String::from_utf8_lossy(slice).into_owned();
        (text, bytes.len() > limit)
    };

    if mime == "text/csv" || ext == "csv" {
        let mut preview = base(name, &mime, size, sha256, version, PreviewKind::Csv);
        fill_table(&mut preview, bytes, b',');
        return preview;
    }
    if mime == "text/tab-separated-values" || ext == "tsv" {
        let mut preview = base(name, &mime, size, sha256, version, PreviewKind::Tsv);
        fill_table(&mut preview, bytes, b'\t');
        return preview;
    }
    if mime == "application/json" || mime.ends_with("+json") || ext == "json" {
        let mut preview = base(name, &mime, size, sha256, version, PreviewKind::Json);
        if truncated_input {
            preview.truncated = true;
            return preview;
        }
        match serde_json::from_slice::<Value>(bytes) {
            Ok(value) => {
                preview.value = Some(value);
            }
            Err(_) => {
                // Not actually JSON: show the (capped) source as text.
                preview.kind = PreviewKind::Text;
                let (text, truncated) = text_of(TEXT_CAP_BYTES);
                preview.text = Some(text);
                preview.truncated = truncated;
            }
        }
        return preview;
    }
    if mime == "text/markdown" || matches!(ext.as_str(), "md" | "markdown") {
        let mut preview = base(name, &mime, size, sha256, version, PreviewKind::Markdown);
        let (text, truncated) = text_of(TEXT_CAP_BYTES);
        preview.html = Some(render_markdown_html(&text));
        preview.text = Some(text);
        preview.truncated = truncated;
        return preview;
    }
    if mime == "application/pdf" || ext == "pdf" {
        return base(name, &mime, size, sha256, version, PreviewKind::Pdf);
    }
    if matches!(
        mime.as_str(),
        "image/png" | "image/jpeg" | "image/webp" | "image/gif"
    ) {
        return base(name, &mime, size, sha256, version, PreviewKind::Image);
    }
    if let Some(language) = code_language(&ext) {
        let mut preview = base(name, &mime, size, sha256, version, PreviewKind::Code);
        let (text, truncated) = text_of(TEXT_CAP_BYTES);
        preview.text = Some(text);
        preview.language = Some(language.to_owned());
        preview.truncated = truncated;
        return preview;
    }
    if mime.starts_with("text/") && crate::service::is_preview_allowed(&mime) {
        let mut preview = base(name, &mime, size, sha256, version, PreviewKind::Text);
        let (text, truncated) = text_of(TEXT_CAP_BYTES);
        preview.text = Some(text);
        preview.truncated = truncated;
        return preview;
    }
    base(name, &mime, size, sha256, version, PreviewKind::Metadata)
}

fn extension(name: &str) -> String {
    match name.rsplit_once('.') {
        Some((_, ext)) if !ext.is_empty() && ext.len() <= 16 && !ext.contains('/') => {
            ext.to_ascii_lowercase()
        }
        _ => String::new(),
    }
}

fn code_language(ext: &str) -> Option<&'static str> {
    Some(match ext {
        "rs" => "rust",
        "py" => "python",
        "js" | "mjs" | "cjs" => "javascript",
        "ts" => "typescript",
        "java" => "java",
        "c" | "h" => "c",
        "cpp" | "cc" | "cxx" | "hpp" => "cpp",
        "cs" => "csharp",
        "go" => "go",
        "rb" => "ruby",
        "php" => "php",
        "sh" | "bash" | "zsh" => "bash",
        "sql" => "sql",
        "toml" => "toml",
        "yaml" | "yml" => "yaml",
        "css" => "css",
        "xml" => "xml",
        "swift" => "swift",
        "kt" => "kotlin",
        "scala" => "scala",
        "lua" => "lua",
        "pl" => "perl",
        "r" => "r",
        "dart" => "dart",
        _ => return None,
    })
}

fn fill_table(preview: &mut PreviewData, bytes: &[u8], delimiter: u8) {
    let text = String::from_utf8_lossy(bytes).into_owned();
    let parsed = parse_delimited(&text, delimiter);
    let Some((headers, data_rows)) = parsed.split_first() else {
        preview.total_rows = Some(0);
        return;
    };
    let total_rows = data_rows.len();
    let mut truncated = total_rows > MAX_TABLE_ROWS || headers.len() > MAX_TABLE_COLS;
    preview.headers = headers.iter().take(MAX_TABLE_COLS).cloned().collect();
    preview.rows = data_rows
        .iter()
        .take(MAX_TABLE_ROWS)
        .map(|row| {
            if row.len() > MAX_TABLE_COLS {
                truncated = true;
            }
            row.iter().take(MAX_TABLE_COLS).cloned().collect()
        })
        .collect();
    preview.total_rows = Some(total_rows);
    preview.truncated = truncated;
}

/// Minimal RFC-4180-style delimited parser: quoted fields, `""` escapes,
/// embedded newlines, CRLF terminators.
fn parse_delimited(text: &str, delimiter: u8) -> Vec<Vec<String>> {
    let bytes = text.as_bytes();
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut field_started = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_quotes {
            if b == b'"' {
                if bytes.get(i + 1) == Some(&b'"') {
                    field.push('"');
                    i += 2;
                    continue;
                }
                in_quotes = false;
                i += 1;
                continue;
            }
            // Reassemble UTF-8 losslessly by pushing the raw char.
            let ch_len = utf8_len(b);
            let end = (i + ch_len).min(bytes.len());
            field.push_str(&String::from_utf8_lossy(&bytes[i..end]));
            i = end;
            continue;
        }
        match b {
            b'"' if !field_started && field.is_empty() => {
                in_quotes = true;
                field_started = true;
                i += 1;
            }
            c if c == delimiter => {
                row.push(std::mem::take(&mut field));
                field_started = false;
                i += 1;
            }
            b'\r' => i += 1,
            b'\n' => {
                row.push(std::mem::take(&mut field));
                field_started = false;
                rows.push(std::mem::take(&mut row));
                i += 1;
            }
            _ => {
                let ch_len = utf8_len(b);
                let end = (i + ch_len).min(bytes.len());
                field.push_str(&String::from_utf8_lossy(&bytes[i..end]));
                field_started = true;
                i = end;
            }
        }
    }
    if field_started || !field.is_empty() || !row.is_empty() {
        row.push(field);
        rows.push(row);
    }
    // A trailing newline produces no phantom empty row above; drop any
    // fully-empty trailing row defensively.
    while rows.last().is_some_and(Vec::is_empty) {
        rows.pop();
    }
    rows
}

fn utf8_len(first: u8) -> usize {
    if first < 0x80 {
        1
    } else if first >= 0xF0 {
        4
    } else if first >= 0xE0 {
        3
    } else if first >= 0xC0 {
        2
    } else {
        1
    }
}

/// Escape text for safe interpolation into HTML.
pub fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Render a deliberately small, safe Markdown subset to HTML. Every byte
/// of user text is escaped first; only the constructs generated here
/// become tags, and link targets are restricted to http/https/mailto or
/// fragment URLs. The web UI renders the full Markdown source with
/// react-markdown; this rendering backs previews and consumers that
/// want ready HTML.
pub fn render_markdown_html(source: &str) -> String {
    let mut out = String::new();
    let mut in_code = false;
    let mut list_open = false;
    for line in source.lines() {
        if line.trim_start().starts_with("```") {
            if in_code {
                out.push_str("</code></pre>");
                in_code = false;
            } else {
                if list_open {
                    out.push_str("</ul>");
                    list_open = false;
                }
                out.push_str("<pre><code>");
                in_code = true;
            }
            continue;
        }
        if in_code {
            out.push_str(&escape_html(line));
            out.push('\n');
            continue;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if list_open {
                out.push_str("</ul>");
                list_open = false;
            }
            continue;
        }
        if let Some(item) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
        {
            if !list_open {
                out.push_str("<ul>");
                list_open = true;
            }
            out.push_str(&format!("<li>{}</li>", render_inline(item)));
            continue;
        }
        if list_open {
            out.push_str("</ul>");
            list_open = false;
        }
        let heading = trimmed.chars().take_while(|c| *c == '#').count();
        if (1..=6).contains(&heading) && trimmed[heading..].starts_with(' ') {
            out.push_str(&format!(
                "<h{heading}>{}</h{heading}>",
                render_inline(trimmed[heading..].trim_start())
            ));
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("> ") {
            out.push_str(&format!("<blockquote>{}</blockquote>", render_inline(rest)));
            continue;
        }
        out.push_str(&format!("<p>{}</p>", render_inline(trimmed)));
    }
    if in_code {
        out.push_str("</code></pre>");
    }
    if list_open {
        out.push_str("</ul>");
    }
    out
}

fn render_inline(text: &str) -> String {
    // Escape first: the markers we then rewrite (`*`, backtick, `[`)
    // are unaffected by HTML escaping, and every href we emit has its
    // attribute value quote-escaped.
    let escaped = escape_html(text);
    let mut out = String::new();
    let mut rest = escaped.as_str();
    while !rest.is_empty() {
        if let Some(stripped) = rest.strip_prefix('`')
            && let Some(end) = stripped.find('`')
        {
            out.push_str(&format!("<code>{}</code>", &stripped[..end]));
            rest = &stripped[end + 1..];
            continue;
        }
        if let Some(stripped) = rest.strip_prefix("**")
            && let Some(end) = stripped.find("**")
        {
            out.push_str(&format!("<strong>{}</strong>", &stripped[..end]));
            rest = &stripped[end + 2..];
            continue;
        }
        if rest.starts_with('[')
            && let Some(close) = rest.find("](")
        {
            let label = &rest[1..close];
            let after = &rest[close + 2..];
            if let Some(paren) = after.find(')') {
                let url = &after[..paren];
                if is_safe_link_url(url) {
                    out.push_str(&format!("<a href=\"{url}\">{label}</a>"));
                } else {
                    out.push_str(label);
                }
                rest = &after[paren + 1..];
                continue;
            }
        }
        let mut chars = rest.chars();
        let ch = chars.next().unwrap_or_default();
        out.push(ch);
        rest = &rest[ch.len_utf8()..];
    }
    out
}

fn is_safe_link_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.starts_with("https://")
        || lower.starts_with("http://")
        || lower.starts_with("mailto:")
        || lower.starts_with('#')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(kind: PreviewKind) -> PreviewData {
        PreviewData {
            name: "x".to_owned(),
            mime: "text/plain".to_owned(),
            size: 0,
            sha256: String::new(),
            version: 1,
            kind,
            truncated: false,
            text: None,
            html: None,
            language: None,
            headers: Vec::new(),
            rows: Vec::new(),
            total_rows: None,
            value: None,
        }
    }

    #[test]
    fn csv_caps_rows_and_columns() {
        let mut csv = (0..25)
            .map(|i| format!("c{i}"))
            .collect::<Vec<_>>()
            .join(",");
        for row in 0..150 {
            csv.push_str(&format!(
                "\nr{}",
                (0..25)
                    .map(|c| format!("v{row}-{c}"))
                    .collect::<Vec<_>>()
                    .join(",")
            ));
        }
        let mut preview = data(PreviewKind::Csv);
        fill_table(&mut preview, csv.as_bytes(), b',');
        assert_eq!(preview.headers.len(), 20);
        assert_eq!(preview.rows.len(), 100);
        assert_eq!(preview.total_rows, Some(150));
        assert!(preview.truncated);
    }

    #[test]
    fn delimited_parser_handles_quotes_and_crlf() {
        let rows = parse_delimited("a,b\r\n\"x,\"\"y\",z\r\n1,2", b',');
        assert_eq!(
            rows,
            vec![
                vec!["a".to_owned(), "b".to_owned()],
                vec!["x,\"y".to_owned(), "z".to_owned()],
                vec!["1".to_owned(), "2".to_owned()],
            ]
        );
    }

    #[test]
    fn markdown_html_escapes_script_and_renders_headings() {
        let html = render_markdown_html("# Title\n\n<script>alert(1)</script>");
        assert!(html.contains("<h1>Title</h1>"), "{html}");
        assert!(html.contains("&lt;script&gt;"), "{html}");
        assert!(!html.contains("<script>"), "{html}");
    }

    #[test]
    fn json_over_cap_is_not_parsed() {
        let big = format!(r#"{{"d":"{}"}}"#, "x".repeat(TEXT_CAP_BYTES + 1));
        let preview = build_preview(
            "big.json",
            "application/json",
            big.len() as i64,
            "sha",
            1,
            big.as_bytes(),
        );
        assert_eq!(preview.kind, PreviewKind::Json);
        assert!(preview.truncated);
        assert!(preview.value.is_none());
    }

    #[test]
    fn unknown_types_are_metadata_only() {
        let preview = build_preview("a.zip", "application/zip", 4, "sha", 1, b"PK12");
        assert_eq!(preview.kind, PreviewKind::Metadata);
        assert!(preview.text.is_none());
    }
}
