//! RAR archive provider (RAR 1.5 to 7, volume sets: any part opens the set).
//!
//! Reads in process through `rarchive`, a pure-Rust decoder (MIT,
//! github.com/gelenmedya/rarchive). It replaces the bundled UnRAR.exe, which
//! was written into the data folder and run as a child process for every
//! listing and every opened file.

use std::collections::HashMap;
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};

use super::common::{build_synthetic_ancestors, ensure_parent_dir, path_to_dir_key};
use super::{make_entry, ArchiveCaps, ArchiveProvider};
use atlas_model::file_entry::FileEntry;

/// Pre-indexed, read-only view of a `.rar` / `.cbr` file. Reads re-open the
/// archive (header parsing only), so the provider is `Send + Sync`.
pub struct RarProvider {
    path: PathBuf,
    /// `inner_dir` (with trailing '/') -> direct children entries
    index: HashMap<String, Vec<FileEntry>>,
    password: Option<String>,
    encrypted: bool,
}

impl RarProvider {
    pub fn new(path: &Path, password: Option<&str>) -> anyhow::Result<Self> {
        let locked = |path: &Path| Self {
            path: path.to_path_buf(),
            index: HashMap::new(),
            password: password.map(String::from),
            encrypted: true,
        };
        let archive = match rarchive::Archive::open_with_password(path, password) {
            Ok(a) => a,
            Err(rarchive::Error::NeedPassword | rarchive::Error::BadPassword) => {
                return Ok(locked(path))
            }
            Err(e) => anyhow::bail!("Invalid or unreadable RAR archive: {e}"),
        };
        if archive.needs_password() && password.is_none() {
            return Ok(locked(path));
        }

        let mut index: HashMap<String, Vec<FileEntry>> = HashMap::new();
        index.entry(String::new()).or_default();
        for entry in archive.entries() {
            if entry.is_link {
                continue;
            }
            let inner = PathBuf::from(entry.name.trim_end_matches('/'));
            let name = inner
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if name.is_empty() || super::sanitize::sanitize_inner_path(&inner).is_none() {
                continue;
            }
            let parent_key = inner.parent().map(path_to_dir_key).unwrap_or_default();
            build_synthetic_ancestors(path, &inner, &mut index);
            if entry.is_dir {
                index.entry(path_to_dir_key(&inner)).or_default();
            }
            let size = (!entry.is_dir).then_some(entry.size);
            let siblings = index.entry(parent_key).or_default();
            if !siblings.iter().any(|e| e.path() == inner) {
                siblings.push(make_entry(path, inner, name, entry.is_dir, size));
            }
        }
        Ok(Self {
            path: path.to_path_buf(),
            index,
            password: password.map(String::from),
            encrypted: false,
        })
    }

    fn ensure_unlocked(&self) -> anyhow::Result<()> {
        if self.encrypted {
            anyhow::bail!("PasswordRequired");
        }
        Ok(())
    }

    /// Decodes the member `inner_path` into `out`. Solid archives still decode
    /// the members before it; their data is discarded.
    fn decode(&self, inner_path: &Path, out: &mut dyn Write) -> anyhow::Result<()> {
        self.ensure_unlocked()?;
        let want = inner_path.to_string_lossy().replace('\\', "/");
        let archive = rarchive::Archive::open_with_password(&self.path, self.password.as_deref())
            .map_err(|e| anyhow::anyhow!("failed to open RAR: {e}"))?;
        let mut sink = OneMember {
            want: &want,
            out,
            active: false,
            found: false,
        };
        match archive.extract(&mut sink) {
            // The sink stops the decode once the member is complete.
            Ok(()) | Err(rarchive::Error::Io(_)) if sink.found => Ok(()),
            Ok(()) => anyhow::bail!("entry not found: {want}"),
            Err(rarchive::Error::NeedPassword | rarchive::Error::BadPassword) => {
                anyhow::bail!("PasswordRequired")
            }
            Err(e) => anyhow::bail!("failed to read entry '{want}': {e}"),
        }
    }
}

/// Keeps one member's data; ends the decode with an I/O "error" once it is in.
struct OneMember<'a> {
    want: &'a str,
    out: &'a mut dyn Write,
    active: bool,
    found: bool,
}

impl rarchive::Sink for OneMember<'_> {
    fn begin(&mut self, entry: &rarchive::Entry) -> std::io::Result<bool> {
        self.active = !entry.is_dir && !entry.is_link && entry.name == self.want;
        Ok(self.active)
    }
    fn data(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.out.write_all(bytes)
    }
    fn end(&mut self, _entry: &rarchive::Entry) -> std::io::Result<()> {
        if self.active {
            // Checksum verified by now: stop instead of decoding the rest.
            self.found = true;
            return Err(std::io::Error::other("member complete"));
        }
        Ok(())
    }
}

impl ArchiveProvider for RarProvider {
    fn caps(&self) -> ArchiveCaps {
        ArchiveCaps {
            write: false,
            passwords: true,
            preserves_compression_on_rewrite: false,
        }
    }

    fn list(&self, inner_dir: &Path) -> anyhow::Result<Vec<FileEntry>> {
        self.ensure_unlocked()?;
        let key = path_to_dir_key(inner_dir);
        Ok(self.index.get(&key).cloned().unwrap_or_default())
    }

    fn read_bytes(&self, inner_path: &Path) -> anyhow::Result<Box<dyn Read + Send>> {
        let mut data = Vec::new();
        self.decode(inner_path, &mut data)?;
        Ok(Box::new(Cursor::new(data)))
    }

    fn extract_to(&self, inner_path: &Path, dest: &Path) -> anyhow::Result<()> {
        ensure_parent_dir(dest)?;
        let file = std::fs::File::create(dest)?;
        let mut writer = std::io::BufWriter::new(file);
        let result = self
            .decode(inner_path, &mut writer)
            .and_then(|()| writer.flush().map_err(Into::into));
        if result.is_err() {
            drop(writer);
            #[allow(clippy::disallowed_methods)] // reason: trait is sync; runs under spawn_blocking
            let _ = std::fs::remove_file(dest);
        }
        result
    }

    fn archive_path(&self) -> &Path {
        &self.path
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Minimal RAR 5 writer (store method), from rustyfiles' rar.rs test fixture (MIT).
    fn vint(mut n: u64) -> Vec<u8> {
        let mut o = Vec::new();
        loop {
            let b = (n & 0x7f) as u8;
            n >>= 7;
            if n == 0 {
                o.push(b);
                return o;
            }
            o.push(b | 0x80);
        }
    }

    fn block(body: Vec<u8>, data: &[u8]) -> Vec<u8> {
        let mut sized = vint(body.len() as u64);
        sized.extend_from_slice(&body);
        let mut out = crc32fast::hash(&sized).to_le_bytes().to_vec();
        out.extend_from_slice(&sized);
        out.extend_from_slice(data);
        out
    }

    fn rar5(items: &[(&str, Option<&[u8]>)]) -> Vec<u8> {
        let mut out = vec![0x52, 0x61, 0x72, 0x21, 0x1A, 0x07, 0x01, 0x00];
        let mut body = vint(1);
        body.extend(vint(0));
        body.extend(vint(0));
        out.extend(block(body, &[]));
        for (name, data) in items {
            let dir = data.is_none();
            let data = data.unwrap_or(&[]);
            let mut body = vint(2);
            body.extend(vint(if dir { 0 } else { 2 }));
            if !dir {
                body.extend(vint(data.len() as u64));
            }
            body.extend(vint(if dir { 1 } else { 4 }));
            body.extend(vint(data.len() as u64));
            body.extend(vint(0));
            if !dir {
                body.extend_from_slice(&crc32fast::hash(data).to_le_bytes());
            }
            body.extend(vint(0));
            body.extend(vint(0));
            body.extend(vint(name.len() as u64));
            body.extend_from_slice(name.as_bytes());
            out.extend(block(body, data));
        }
        let mut body = vint(5);
        body.extend(vint(0));
        body.extend(vint(0));
        out.extend(block(body, &[]));
        out
    }

    #[test]
    fn lists_reads_and_extracts_members() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.rar");
        std::fs::write(
            &path,
            rar5(&[
                ("docs", None),
                ("docs/niño.txt", Some(b"hola")),
                ("top.bin", Some(b"\x00\x01\x02")),
                ("deep/er/x.txt", Some(b"x")),
            ]),
        )
        .unwrap();
        let p = RarProvider::new(&path, None).unwrap();
        let mut root: Vec<_> = p
            .list(Path::new(""))
            .unwrap()
            .iter()
            .map(|e| e.name.to_string())
            .collect();
        root.sort();
        assert_eq!(root, ["deep", "docs", "top.bin"]);
        let docs = p.list(Path::new("docs")).unwrap();
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].size(), Some(4));

        let mut text = String::new();
        p.read_bytes(Path::new("docs/niño.txt"))
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, "hola");

        let dest = dir.path().join("out/top.bin");
        p.extract_to(Path::new("top.bin"), &dest).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"\x00\x01\x02");

        assert!(p.read_bytes(Path::new("missing.txt")).is_err());
        assert!(!dir.path().join("out/missing.txt").exists());
    }

    #[test]
    fn a_non_rar_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fake.rar");
        std::fs::write(&path, b"not a rar archive at all").unwrap();
        assert!(RarProvider::new(&path, None).is_err());
    }
}
