//! File checksums (MD5, SHA-1, SHA-256, SHA-512, CRC32) in one read of the
//! file, with progress and cancel. Idea from rustyfiles' hashes panel (MIT).

use md5::Digest as _;
use std::io::Read as _;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// The algorithms, in display order; [`FileHashes::get`] takes the same index.
pub const ALGORITHMS: [&str; 5] = ["MD5", "SHA-1", "SHA-256", "SHA-512", "CRC32"];

/// Lowercase hex digests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileHashes {
    pub md5: String,
    pub sha1: String,
    pub sha256: String,
    pub sha512: String,
    pub crc32: String,
}

impl FileHashes {
    /// The digest of `ALGORITHMS[index]`.
    pub fn get(&self, index: usize) -> &str {
        match index {
            0 => &self.md5,
            1 => &self.sha1,
            2 => &self.sha256,
            3 => &self.sha512,
            _ => &self.crc32,
        }
    }

    /// The index of the algorithm whose digest equals `text` (pasted from a
    /// web page: case, spaces and a `sha256:`-style prefix are ignored).
    pub fn find_match(&self, text: &str) -> Option<usize> {
        let text = text.trim();
        let text = text.rsplit(':').next().unwrap_or(text);
        let wanted: String = text
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect::<String>()
            .to_ascii_lowercase();
        if wanted.is_empty() {
            return None;
        }
        (0..ALGORITHMS.len()).find(|&i| self.get(i) == wanted)
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

/// Hashes `path`, adding each chunk's length to `done`. Returns
/// `ErrorKind::Interrupted` once `cancel` is set. Blocking: run it on a worker.
pub fn hash_file(
    path: &Path,
    done: &AtomicU64,
    cancel: &AtomicBool,
) -> std::io::Result<FileHashes> {
    let mut file = std::fs::File::open(path)?;
    let mut md5 = md5::Md5::new();
    let mut sha1 = sha1::Sha1::new();
    let mut sha256 = sha2::Sha256::new();
    let mut sha512 = sha2::Sha512::new();
    let mut crc = crc32fast::Hasher::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(std::io::ErrorKind::Interrupted.into());
        }
        let n = match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        let chunk = &buf[..n];
        md5.update(chunk);
        sha1.update(chunk);
        sha256.update(chunk);
        sha512.update(chunk);
        crc.update(chunk);
        done.fetch_add(n as u64, Ordering::Relaxed);
    }
    Ok(FileHashes {
        md5: hex(&md5.finalize()),
        sha1: hex(&sha1.finalize()),
        sha256: hex(&sha256.finalize()),
        sha512: hex(&sha512.finalize()),
        crc32: format!("{:08x}", crc.finalize()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_digests_of_abc_and_matching() {
        let path = std::env::temp_dir().join(format!("atlas-hash-{}.txt", std::process::id()));
        std::fs::write(&path, b"abc").unwrap();
        let done = AtomicU64::new(0);
        let h = hash_file(&path, &done, &AtomicBool::new(false)).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(done.load(Ordering::Relaxed), 3);
        assert_eq!(h.md5, "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(h.sha1, "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(
            h.sha256,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(h.sha512.starts_with("ddaf35a193617aba"));
        assert_eq!(h.crc32, "352441c2");
        assert_eq!(
            h.find_match(
                " SHA256: BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD\n"
            ),
            Some(2)
        );
        assert_eq!(h.find_match("352441C2"), Some(4));
        assert_eq!(h.find_match("deadbeef"), None);
        assert_eq!(h.find_match("   "), None);
    }

    #[test]
    fn cancel_stops_the_read() {
        let path = std::env::temp_dir().join(format!("atlas-hash-c-{}.txt", std::process::id()));
        std::fs::write(&path, b"abc").unwrap();
        let r = hash_file(&path, &AtomicU64::new(0), &AtomicBool::new(true));
        let _ = std::fs::remove_file(&path);
        assert_eq!(r.unwrap_err().kind(), std::io::ErrorKind::Interrupted);
    }
}
