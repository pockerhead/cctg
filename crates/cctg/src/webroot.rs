//! The hub's own static web bundle (TASK-103), loaded once at startup.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::Path;
use std::sync::Arc;

use aws_lc_rs::digest::{SHA256, digest};
use bytes::Bytes;

pub const MAX_WEB_BYTES: u64 = 64 << 20;
pub const MAX_WEB_FILES: usize = 512;
const MAX_DEPTH: usize = 8;

#[derive(Clone)]
pub struct WebRoot(Arc<HashMap<String, Page>>);

pub struct Page {
    pub kind: &'static str,
    pub body: Bytes,
    pub gzip: Option<Bytes>,
    pub etag: String,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum WebRootError {
    #[error("cannot read the web bundle")]
    Io,
    #[error("web bundle exceeds 64 MiB")]
    TooBig,
    #[error("web bundle has more than 512 pages")]
    TooMany,
    #[error("web bundle has no index.html")]
    NoIndex,
}

impl WebRoot {
    pub fn get(&self, path: &str) -> Option<&Page> {
        self.0.get(path)
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn bytes(&self) -> u64 {
        self.0.values().map(Page::bytes).sum()
    }
}

impl Page {
    fn bytes(&self) -> u64 {
        (self.body.len() + self.gzip.as_ref().map_or(0, Bytes::len)) as u64
    }
}

/// Also used for the raw HTTP path. No path segments are decoded or normalized.
pub(crate) fn segment(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn content_type(name: &str) -> Option<&'static str> {
    Some(match name.rsplit_once('.')?.1 {
        "html" => "text/html; charset=utf-8",
        "js" => "text/javascript; charset=utf-8",
        "wasm" => "application/wasm",
        "json" => "application/json",
        "webmanifest" => "application/manifest+json",
        "ttf" => "font/ttf",
        "woff2" => "font/woff2",
        "png" => "image/png",
        "svg" => "image/svg+xml",
        "ico" => "image/x-icon",
        _ => return None,
    })
}

fn read_file(path: &Path, size: u64, budget: &mut u64) -> Result<Bytes, WebRootError> {
    if size > *budget {
        return Err(WebRootError::TooBig);
    }
    let mut body = Vec::with_capacity(size as usize);
    File::open(path)
        .map_err(|_| WebRootError::Io)?
        .take(*budget + 1)
        .read_to_end(&mut body)
        .map_err(|_| WebRootError::Io)?;
    let size = body.len() as u64;
    *budget = budget.checked_sub(size).ok_or(WebRootError::TooBig)?;
    Ok(body.into())
}

fn visit(
    dir: &Path,
    prefix: &str,
    depth: usize,
    pages: &mut HashMap<String, Page>,
    budget: &mut u64,
) -> Result<(), WebRootError> {
    for entry in fs::read_dir(dir).map_err(|_| WebRootError::Io)? {
        let entry = entry.map_err(|_| WebRootError::Io)?;
        let name = entry.file_name();
        let Some(name) = name.to_str().filter(|name| segment(name)) else {
            continue;
        };
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).map_err(|_| WebRootError::Io)?;
        let key = format!("{prefix}{name}");
        if meta.is_dir() && depth < MAX_DEPTH {
            visit(&path, &format!("{key}/"), depth + 1, pages, budget)?;
        } else if meta.is_file()
            && let Some(kind) = content_type(name)
        {
            if pages.len() == MAX_WEB_FILES {
                return Err(WebRootError::TooMany);
            }
            let body = read_file(&path, meta.len(), budget)?;
            let sibling = dir.join(format!("{name}.gz"));
            let gzip = match fs::symlink_metadata(&sibling) {
                Ok(meta) if meta.is_file() => Some(read_file(&sibling, meta.len(), budget)?),
                Ok(_) => None,
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(_) => return Err(WebRootError::Io),
            };
            let hash: String = digest(&SHA256, &body).as_ref()[..8]
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            let etag = format!("\"{hash}\"");
            pages.insert(
                key,
                Page {
                    kind,
                    body,
                    gzip,
                    etag,
                },
            );
        }
    }
    Ok(())
}

pub fn load(dir: &Path) -> Result<WebRoot, WebRootError> {
    if !fs::symlink_metadata(dir).is_ok_and(|meta| meta.is_dir()) {
        return Err(WebRootError::Io);
    }
    let mut pages = HashMap::new();
    let mut budget = MAX_WEB_BYTES;
    visit(dir, "", 0, &mut pages, &mut budget)?;
    if !pages.contains_key("index.html") {
        return Err(WebRootError::NoIndex);
    }
    Ok(WebRoot(Arc::new(pages)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::testdir::TempDir;

    #[test]
    fn reads_snippets_and_attaches_compressed_siblings() {
        let dir = TempDir::new("web-root");
        let dir = dir.path();
        fs::create_dir_all(dir.join("snippets/a-1/src")).unwrap();
        for (path, body) in [
            ("index.html", "abc"),
            ("snippets/a-1/src/x.js", "module"),
            ("app_bg.wasm", "plain"),
            ("app_bg.wasm.gz", "compressed"),
            (".hidden.js", "hidden"),
            ("a b.js", "ignored"),
            ("settings.env", "ignored"),
        ] {
            fs::write(dir.join(path), body).unwrap();
        }
        let web = load(dir).unwrap();
        assert_eq!(web.len(), 3);
        assert_eq!(web.bytes(), 24);
        assert_eq!(web.get("index.html").unwrap().etag, "\"ba7816bf8f01cfea\"");
        assert_eq!(
            web.get("snippets/a-1/src/x.js").unwrap().kind,
            "text/javascript; charset=utf-8"
        );
        assert_eq!(
            web.get("app_bg.wasm").unwrap().gzip.as_deref(),
            Some(b"compressed".as_slice())
        );
        for missing in [
            "../x",
            ".hidden.js",
            "a b.js",
            "app_bg.wasm.gz",
            "settings.env",
        ] {
            assert!(web.get(missing).is_none());
        }
    }

    #[test]
    fn needs_an_index_and_bounds_the_bundle() {
        let dir = TempDir::new("web-bounds");
        let dir = dir.path();
        assert_eq!(load(dir).err(), Some(WebRootError::NoIndex));
        let index = dir.join("index.html");
        fs::write(&index, "abc").unwrap();
        assert_eq!(read_file(&index, 3, &mut 2), Err(WebRootError::TooBig));
        for i in 0..MAX_WEB_FILES {
            fs::write(dir.join(format!("{i}.js")), "").unwrap();
        }
        assert_eq!(load(dir).err(), Some(WebRootError::TooMany));
    }
}
