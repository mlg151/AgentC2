use std::{
    collections::HashMap,
    fs,
    io::{self, Read},
    path::Path,
};

use axum::body::Bytes;

const PUBLIC_FILES: [&str; 4] = [
    "companion.html",
    "companion-sw.js",
    "manifest.webmanifest",
    "companion-icon.svg",
];
const MAX_BUILD_BYTES: usize = 32 * 1024 * 1024;

/// A snapshot of the trusted **companion-only** Vite build. Request paths
/// never reach the filesystem; do not load a user data directory or the shared
/// Electron build (which also contains desktop chunks).
#[derive(Default)]
pub struct CompanionAssets(HashMap<String, (&'static str, Bytes)>);

impl CompanionAssets {
    pub fn load(root: &Path) -> io::Result<Self> {
        let mut assets = Self::default();
        let mut remaining = MAX_BUILD_BYTES;
        if root.join("index.html").symlink_metadata().is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Expected a companion-only build",
            ));
        }
        for file in PUBLIC_FILES {
            assets.load_file(root, file, &mut remaining)?;
        }
        let chunks = root.join("assets");
        if !chunks.symlink_metadata()?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Expected a real assets directory",
            ));
        }
        for entry in fs::read_dir(chunks)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if name.starts_with('.')
                || !name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
                || content_type(name).is_none()
                || !entry.file_type()?.is_file()
            {
                continue;
            }
            assets.load_file(root, &format!("assets/{name}"), &mut remaining)?;
        }
        assets.require_referenced_chunks()?;
        Ok(assets)
    }

    /// A companion build must ship the chunks its pages load. A stale build
    /// beside a newer one would otherwise serve a phone a page with no script.
    fn require_referenced_chunks(&self) -> io::Result<()> {
        let Some((_, page)) = self.get("/") else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Expected a companion page",
            ));
        };
        let page = String::from_utf8_lossy(&page).into_owned();
        for name in ["assets/", "./assets/"] {
            let mut rest = page.as_str();
            while let Some(start) = rest.find(name) {
                rest = &rest[start + name.len()..];
                let chunk = rest
                    .split(|ch: char| !(ch.is_ascii_alphanumeric() || "._-".contains(ch)))
                    .next()
                    .unwrap_or_default();
                if chunk.is_empty() || !self.0.keys().any(|key| key.ends_with(chunk)) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("Companion page references a chunk that was not built: {chunk}"),
                    ));
                }
            }
        }
        Ok(())
    }

    fn load_file(&mut self, root: &Path, name: &str, remaining: &mut usize) -> io::Result<()> {
        let path = root.join(name);
        if !path.symlink_metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Expected a regular companion asset",
            ));
        }
        let mut bytes = Vec::new();
        fs::File::open(path)?
            .take(*remaining as u64 + 1)
            .read_to_end(&mut bytes)?;
        *remaining = remaining.checked_sub(bytes.len()).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "Companion build is too large")
        })?;
        self.0.insert(
            format!("/{name}"),
            (content_type(name).unwrap(), Bytes::from(bytes)),
        );
        Ok(())
    }

    pub(super) fn get(&self, path: &str) -> Option<(&'static str, Bytes)> {
        self.0
            .get(if path == "/" { "/companion.html" } else { path })
            .cloned()
    }
}

fn content_type(name: &str) -> Option<&'static str> {
    Some(match name.rsplit_once('.')?.1 {
        "html" if name == "companion.html" => "text/html",
        "js" => "text/javascript",
        "css" => "text/css",
        "webmanifest" if name == "manifest.webmanifest" => "application/manifest+json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "ico" => "image/x-icon",
        _ => return None,
    })
}
