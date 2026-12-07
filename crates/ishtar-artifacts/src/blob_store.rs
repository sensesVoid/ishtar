//! Filename slugification for generated storage paths (COR-06).
//!
//! The slug is the only part of a user-supplied filename that reaches the
//! filesystem, and it is deliberately boring: a single path segment of
//! `[A-Za-z0-9._-]`, at most 80 characters, never `..`, never hidden.

/// Maximum slug length in characters.
pub const MAX_SLUG_CHARS: usize = 80;

/// Reduce an untrusted filename to one safe path segment.
///
/// Directory components are stripped first (`../../etc/passwd` becomes
/// `passwd`), characters outside `[A-Za-z0-9._-]` become `-`, leading dots
/// and dashes are removed, and the result is capped at
/// [`MAX_SLUG_CHARS`] characters while preserving a short extension.
pub fn slugify_filename(filename: &str) -> String {
    let base = basename(filename);
    let mut slug: String = base
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
                ch
            } else {
                '-'
            }
        })
        .collect();

    // Collapse runs of '-' produced by replaced characters or by the name.
    while slug.contains("--") {
        slug = slug.replace("--", "-");
    }
    let slug = slug.trim_matches(|ch| ch == '.' || ch == '-');
    let slug = slug.trim_end_matches('.');
    if slug.is_empty() {
        return "file".to_owned();
    }
    cap_slug(slug)
}

/// The final path segment of `filename`, treating both `/` and `\` as
/// separators so Windows-style traversal is neutralized on every platform.
pub fn basename(filename: &str) -> &str {
    let trimmed = filename.trim();
    let last = trimmed
        .rsplit(['/', '\\'])
        .find(|segment| !segment.is_empty())
        .unwrap_or("");
    last.trim()
}

/// Cap `slug` at [`MAX_SLUG_CHARS`], keeping a short trailing extension
/// (`name.ext`) intact when trimming the stem.
fn cap_slug(slug: &str) -> String {
    if slug.chars().count() <= MAX_SLUG_CHARS {
        return slug.to_owned();
    }
    let (stem, extension) = match slug.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && ext.chars().count() <= 10 => {
            (stem.to_owned(), format!(".{ext}"))
        }
        _ => (slug.to_owned(), String::new()),
    };
    let stem_budget = MAX_SLUG_CHARS - extension.chars().count();
    let stem: String = stem.chars().take(stem_budget).collect();
    let stem = stem.trim_end_matches(['.', '-']);
    format!("{stem}{extension}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caps_long_stems_without_extensions() {
        let slug = slugify_filename(&"b".repeat(200));
        assert_eq!(slug.chars().count(), MAX_SLUG_CHARS);
        assert!(!slug.contains('.'));
    }
}
