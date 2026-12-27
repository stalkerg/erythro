//! Local POSIX file URIs. Encode the underlying bytes rather than a lossy UTF-8 path.

use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

pub fn file_uri(path: &Path) -> io::Result<String> {
    const HEX: &[u8] = b"0123456789ABCDEF";
    if !path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected an absolute path",
        ));
    }
    let mut uri = String::from("file://");
    for &byte in path.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            uri.push(byte as char);
        } else {
            uri.push('%');
            uri.push(HEX[(byte >> 4) as usize] as char);
            uri.push(HEX[(byte & 15) as usize] as char);
        }
    }
    Ok(uri)
}

pub fn file_path(uri: &str) -> Option<PathBuf> {
    let (scheme, rest) = uri.split_once("://")?;
    let (host, path) = rest.split_once('/')?;
    if !scheme.eq_ignore_ascii_case("file")
        || !(host.is_empty() || host.eq_ignore_ascii_case("localhost"))
    {
        return None;
    }
    let path = path.split(['?', '#']).next()?;
    let mut decoded = vec![b'/'];
    let mut bytes = path.bytes();
    while let Some(byte) = bytes.next() {
        let byte = if byte == b'%' {
            let hi = (bytes.next()? as char).to_digit(16)?;
            let lo = (bytes.next()? as char).to_digit(16)?;
            (hi * 16 + lo) as u8
        } else {
            byte
        };
        if byte == 0 {
            return None;
        }
        decoded.push(byte);
    }
    Some(OsString::from_vec(decoded).into())
}

pub fn display_path(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_uri_round_trip() {
        let path = Path::new("/workspace #1/🦀+?%/lib.rs");
        let uri = file_uri(path).unwrap();
        assert_eq!(uri, "file:///workspace%20%231/%F0%9F%A6%80%2B%3F%25/lib.rs");
        assert_eq!(file_path(&uri).unwrap(), path);
        assert_eq!(
            file_path("file://localhost/a%2b+b").unwrap(),
            Path::new("/a++b")
        );
        let raw = PathBuf::from(OsString::from_vec(b"/nonutf8/\xff".to_vec()));
        assert_eq!(file_path(&file_uri(&raw).unwrap()).unwrap(), raw);
        assert!(file_uri(Path::new("relative")).is_err());
    }

    #[test]
    fn malformed_and_remote_uris_are_not_local_files() {
        for uri in [
            "https://host/file",
            "file://other/remote",
            "file:///a%",
            "file:///a%2",
            "file:///%00",
            "file:///%zz",
        ] {
            assert!(file_path(uri).is_none(), "{uri}");
        }
    }

    #[test]
    fn only_workspace_members_get_relative_paths() {
        let root = Path::new("/ws");
        assert_eq!(
            display_path(root, Path::new("/ws/src/lib.rs")),
            "src/lib.rs"
        );
        assert_eq!(display_path(root, Path::new("/ws2/lib.rs")), "/ws2/lib.rs");
    }
}
