//! URI <-> path conversion — the single entry point for the whole app
//! (ADR-0032 R1 §3.7).
//!
//! Covers percent decoding/encoding, Windows drive-letter normalization and
//! non-`file:` virtual schemes (`untitled:`, `jdt://`, ... pass through
//! untouched). All LSP code converts through these functions instead of
//! string-manipulating URIs ad hoc.

use std::path::PathBuf;

use super::LspError;

/// Convert a `file:` URI to an absolute path.
/// Non-`file` schemes are rejected.
pub fn uri_to_path(uri: &str) -> Result<PathBuf, LspError> {
    let parsed = url::Url::parse(uri)
        .map_err(|e| LspError::Protocol(format!("invalid URI `{uri}`: {e}")))?;
    if parsed.scheme() != "file" {
        return Err(LspError::Protocol(format!(
            "not a file URI: {uri} (virtual schemes are opened read-only by the caller)"
        )));
    }
    parsed
        .to_file_path()
        .map_err(|_| LspError::Protocol(format!("cannot convert URI to path: {uri}")))
}

/// Convert an absolute path to a canonical `file:` URI string.
pub fn path_to_uri(path: &std::path::Path) -> Result<String, LspError> {
    url::Url::from_file_path(path)
        .map(|u| u.to_string())
        .map_err(|_| LspError::Protocol(format!("not an absolute path: {}", path.display())))
}

/// Normalize a URI so that syntactically different spellings of the same file
/// map to one DocStore key: `file:///c%3A/Users/x` (vscode-uri style) and
/// `file:///C:/Users/x` (url crate style) both normalize to the latter.
/// Non-`file` schemes pass through unchanged.
pub fn normalize_uri(uri: &str) -> Result<String, LspError> {
    let parsed = url::Url::parse(uri)
        .map_err(|e| LspError::Protocol(format!("invalid URI `{uri}`: {e}")))?;
    if parsed.scheme() != "file" {
        return Ok(uri.to_string());
    }
    let path = parsed
        .to_file_path()
        .map_err(|_| LspError::Protocol(format!("cannot convert URI to path: {uri}")))?;
    url::Url::from_file_path(&path)
        .map(|u| u.to_string())
        .map_err(|_| LspError::Protocol(format!("cannot rebuild URI from path: {uri}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vscode_style_percent_encoded_drive_normalizes() {
        // Monaco `model.uri.toString()` on Windows emits `file:///c%3A/...`.
        let n = normalize_uri("file:///c%3A/Users/james/proj/a.py").unwrap();
        assert_eq!(n, "file:///C:/Users/james/proj/a.py");
    }

    #[test]
    fn normalize_is_idempotent() {
        let once = normalize_uri("file:///C:/Users/james/proj/a.py").unwrap();
        let twice = normalize_uri(&once).unwrap();
        assert_eq!(once, twice);
    }

    #[test]
    fn percent_encoded_spaces_survive() {
        let n = normalize_uri("file:///C:/my%20docs/file%20name.rs").unwrap();
        assert_eq!(n, "file:///C:/my%20docs/file%20name.rs");
        let p = uri_to_path(&n).unwrap();
        assert!(p.to_string_lossy().contains("my docs"));
    }

    #[test]
    fn uri_roundtrip_through_path() {
        let p = uri_to_path("file:///C:/Users/james/x.rs").unwrap();
        assert_eq!(
            p.to_string_lossy().replace('/', "\\"),
            "C:\\Users\\james\\x.rs"
        );
        let back = path_to_uri(&p).unwrap();
        assert_eq!(back, "file:///C:/Users/james/x.rs");
    }

    #[test]
    fn non_file_schemes_pass_through() {
        assert_eq!(
            normalize_uri("untitled:Untitled-1").unwrap(),
            "untitled:Untitled-1"
        );
        assert_eq!(
            normalize_uri("jdt://contents/foo.bar/Foo.class").unwrap(),
            "jdt://contents/foo.bar/Foo.class"
        );
        assert!(uri_to_path("jdt://contents/Foo.class").is_err());
    }

    #[test]
    fn invalid_uri_rejected() {
        assert!(normalize_uri("not a uri at all").is_err());
    }
}
