//! `text/uri-list` as file managers write it. Everything comes from another
//! program, so anything doubtful rejects the whole list.

use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use crate::ClipboardError;

/// More paths than this are not a list anyone copied by hand.
pub(crate) const MAX_FILES: usize = 10_000;

/// Local files only; `None` unless every line is a clean local file URL.
pub(crate) fn parse(data: &[u8]) -> Option<Vec<PathBuf>> {
    let mut files = Vec::new();
    for line in data.split(|&byte| byte == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() || line.starts_with(b"#") {
            continue;
        }
        if files.len() == MAX_FILES {
            return None;
        }
        files.push(file_url(line)?);
    }
    (!files.is_empty()).then_some(files)
}

fn file_url(url: &[u8]) -> Option<PathBuf> {
    let rest = url
        .get(..7)?
        .eq_ignore_ascii_case(b"file://")
        .then(|| &url[7..])?;
    let slash = rest.iter().position(|&byte| byte == b'/')?;
    let (host, path) = rest.split_at(slash);
    if !host.is_empty() && !host.eq_ignore_ascii_case(b"localhost") {
        return None;
    }
    // Spaces, controls, and the query and fragment markers must arrive encoded.
    if path
        .iter()
        .any(|&byte| byte <= b' ' || byte == 0x7f || byte == b'?' || byte == b'#')
    {
        return None;
    }
    let mut out = Vec::new();
    // Split before decoding, so an encoded slash cannot add or hide a directory.
    for segment in path[1..].split(|&byte| byte == b'/') {
        let segment = decode(segment)?;
        if segment == b".." || segment.contains(&b'/') || segment.contains(&0) {
            return None;
        }
        out.push(b'/');
        out.extend(segment);
    }
    Some(PathBuf::from(OsString::from_vec(out)))
}

fn decode(segment: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(segment.len());
    let mut bytes = segment.iter();
    while let Some(&byte) = bytes.next() {
        if byte != b'%' {
            out.push(byte);
            continue;
        }
        let high = hex(*bytes.next()?)?;
        let low = hex(*bytes.next()?)?;
        out.push(high << 4 | low);
    }
    Some(out)
}

fn hex(digit: u8) -> Option<u8> {
    char::from(digit)
        .to_digit(16)
        .and_then(|value| u8::try_from(value).ok())
}

/// One `file://` URL per line, CRLF separated as the specification asks.
pub(crate) fn uri_list(paths: &[PathBuf]) -> Result<Vec<String>, ClipboardError> {
    if paths.is_empty() || paths.len() > MAX_FILES {
        return Err(ClipboardError::Unsupported(format!(
            "a list of files needs between 1 and {MAX_FILES} paths"
        )));
    }
    paths.iter().map(|path| url(path)).collect()
}

fn url(path: &Path) -> Result<String, ClipboardError> {
    if !path.is_absolute() {
        return Err(ClipboardError::Unsupported(
            "only absolute file paths can be copied".into(),
        ));
    }
    let mut url = String::from("file://");
    for &byte in path.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'.' | b'_' | b'~') {
            url.push(char::from(byte));
        } else {
            url.push_str(&format!("%{byte:02X}"));
        }
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(url: &str) -> Option<PathBuf> {
        parse(url.as_bytes()).map(|mut files| files.remove(0))
    }

    #[test]
    fn decodes_plain_and_encoded_local_files() {
        assert_eq!(one("file:///tmp/a%20b.txt"), Some("/tmp/a b.txt".into()));
        assert_eq!(one("file://localhost/tmp/x"), Some("/tmp/x".into()));
        assert_eq!(one("FILE://LOCALHOST/tmp/x"), Some("/tmp/x".into()));
        assert_eq!(
            one("file:///tmp/%C3%A9%F0%9F%98%80"),
            Some("/tmp/é😀".into())
        );
        assert_eq!(one("file:///"), Some("/".into()));
    }

    #[test]
    fn reads_lists_with_comments_and_both_line_endings() {
        let list = b"# copied\r\nfile:///a\r\n\r\nfile:///b\nfile:///c%0Ad\n";
        let files = parse(list).unwrap();
        assert_eq!(files, ["/a", "/b", "/c\nd"].map(PathBuf::from));
        assert_eq!(parse(b"# only a comment\r\n"), None);
        assert_eq!(parse(b""), None);
    }

    #[test]
    fn keeps_names_that_are_not_utf8() {
        let files = parse(b"file:///tmp/%FF%FE").unwrap();
        assert_eq!(files[0].as_os_str().as_bytes(), b"/tmp/\xff\xfe");
    }

    #[test]
    fn rejects_hostile_urls() {
        for hostile in [
            "file://evil.example/etc/passwd",
            "file://127.0.0.1/etc/passwd",
            "file://C:/Windows",
            "file:/etc/passwd",
            "file://",
            "file:///a/../../etc/passwd",
            "file:///a/%2e%2e/b",
            "file:///a/%2E%2E%2Fb",
            "file:///a%2Fb",
            "file:///a%00b",
            "file:///a%0",
            "file:///a%",
            "file:///a%zz",
            "file:///a?query",
            "file:///a#fragment",
            "file:///a b",
            "file:///a\tb",
            "http://example.com/a",
            "https://example.com/a",
            "javascript:alert(1)",
            "/tmp/plain/path",
            "ftp://example.com/a",
        ] {
            assert_eq!(one(hostile), None, "{hostile}");
        }
    }

    #[test]
    fn one_bad_line_rejects_the_whole_list() {
        assert_eq!(parse(b"file:///fine\nfile://evil/x\n"), None);
    }

    #[test]
    fn writing_encodes_and_round_trips() {
        let paths = vec![
            PathBuf::from("/tmp/a b/é😀?#%.txt"),
            PathBuf::from(OsString::from_vec(b"/tmp/\xff".to_vec())),
        ];
        let urls = uri_list(&paths).unwrap();
        assert_eq!(urls[0], "file:///tmp/a%20b/%C3%A9%F0%9F%98%80%3F%23%25.txt");
        assert_eq!(parse(urls.join("\r\n").as_bytes()).unwrap(), paths);
    }

    #[test]
    fn the_number_of_files_is_limited_both_ways() {
        let list = |n: usize| "file:///a\n".repeat(n);
        assert_eq!(parse(list(MAX_FILES).as_bytes()).unwrap().len(), MAX_FILES);
        assert_eq!(parse(list(MAX_FILES + 1).as_bytes()), None);
        assert!(uri_list(&vec!["/a".into(); MAX_FILES]).is_ok());
        assert!(uri_list(&vec!["/a".into(); MAX_FILES + 1]).is_err());
        assert!(matches!(uri_list(&[]), Err(ClipboardError::Unsupported(_))));
    }

    #[test]
    fn writing_refuses_relative_paths() {
        assert!(uri_list(&["relative/x".into()]).is_err());
    }
}
