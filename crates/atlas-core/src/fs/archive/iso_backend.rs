//! Disc images (`.iso`), read-only, through `hadris` (MIT). UDF is tried first,
//! so Windows installers and DVDs show their real content; images without UDF
//! fall back to ISO 9660 (Rock Ridge > Joliet > primary tree). Ported from
//! rustyfiles' `rf-archive/src/iso.rs` (MIT).

use std::collections::HashMap;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail};
use hadris_fs::sync::FileSystem;
use hadris_fs::{DirCursor, FileType, MountOptions, NodeId, OpenMode};
use hadris_io::StdIo;
use hadris_iso::sync::IsoFs;
use hadris_storage::sync::StreamDevice;
use hadris_storage::{BlockSize, ReadOnly};
use hadris_udf::sync::UdfFs;

use super::common::{build_synthetic_ancestors, ensure_parent_dir, path_to_dir_key};
use super::sanitize::sanitize_inner_path;
use super::{make_entry, ArchiveProvider};
use atlas_model::file_entry::FileEntry;

const MAX_DEPTH: usize = 64;
const MAX_ENTRIES: usize = 2_000_000;

type Device = StreamDevice<ReadOnly<StdIo<std::io::BufReader<std::fs::File>>>>;

fn device(path: &Path) -> anyhow::Result<Device> {
    let file = std::io::BufReader::new(std::fs::File::open(path)?);
    StreamDevice::new(
        ReadOnly::new(StdIo::new(file)),
        BlockSize::new(2048).expect("2048 is a block size"),
    )
    .map_err(|e| anyhow!("cannot read the image: {e:?}"))
}

fn open_udf(path: &Path) -> anyhow::Result<UdfFs<Device>> {
    UdfFs::mount(device(path)?, MountOptions::new()).map_err(|e| anyhow!("not UDF: {e}"))
}

fn open_iso(path: &Path) -> anyhow::Result<IsoFs<Device>> {
    IsoFs::mount(device(path)?, MountOptions::new())
        .map_err(|e| anyhow!("cannot read the ISO image (it may be damaged): {e}"))
}

struct Node {
    path: String,
    id: NodeId,
    is_dir: bool,
    size: u64,
}

/// The whole tree, depth first; links and special files are left out.
fn walk<F: FileSystem>(fs: &mut F) -> anyhow::Result<Vec<Node>> {
    let mut out = Vec::new();
    let mut stack: Vec<(NodeId, String, usize)> = vec![(fs.root(), String::new(), 0)];
    while let Some((dir, prefix, depth)) = stack.pop() {
        if depth >= MAX_DEPTH {
            bail!("the image's folder tree is too deep");
        }
        let mut cursor = DirCursor::START;
        while let Some(e) = fs
            .readdir(dir, cursor)
            .map_err(|e| anyhow!("cannot read a folder of the image: {e}"))?
        {
            cursor = e.next_cursor();
            let name = String::from_utf8_lossy(e.name().as_bytes()).into_owned();
            if name.is_empty() || name == "." || name == ".." {
                continue;
            }
            let meta = e.metadata();
            let path = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            match meta.file_type() {
                FileType::Dir => {
                    stack.push((e.node(), path.clone(), depth + 1));
                    out.push(Node {
                        path,
                        id: e.node(),
                        is_dir: true,
                        size: 0,
                    });
                }
                FileType::File => out.push(Node {
                    path,
                    id: e.node(),
                    is_dir: false,
                    size: meta.len(),
                }),
                _ => {}
            }
            if out.len() > MAX_ENTRIES {
                bail!("the image holds too many entries");
            }
        }
    }
    Ok(out)
}

/// Pre-indexed, read-only view of an `.iso`. Reads re-mount the image, so the
/// provider holds no open file and is `Send + Sync`.
pub struct IsoProvider {
    path: PathBuf,
    udf: bool,
    index: HashMap<String, Vec<FileEntry>>,
    files: HashMap<String, (NodeId, u64)>,
}

impl IsoProvider {
    pub fn new(path: &Path) -> anyhow::Result<Self> {
        let (udf, nodes) = match open_udf(path) {
            Ok(mut fs) => (true, walk(&mut fs)?),
            Err(_) => (false, walk(&mut open_iso(path)?)?),
        };
        let mut index: HashMap<String, Vec<FileEntry>> = HashMap::new();
        let mut files = HashMap::new();
        index.entry(String::new()).or_default();
        for node in nodes {
            let inner = PathBuf::from(&node.path);
            if sanitize_inner_path(&inner).is_none() {
                continue;
            }
            let Some(name) = inner.file_name().map(|n| n.to_string_lossy().into_owned()) else {
                continue;
            };
            let parent_key = inner.parent().map(path_to_dir_key).unwrap_or_default();
            build_synthetic_ancestors(path, &inner, &mut index);
            if node.is_dir {
                index.entry(path_to_dir_key(&inner)).or_default();
            } else {
                files.insert(node.path.clone(), (node.id, node.size));
            }
            let size = (!node.is_dir).then_some(node.size);
            let siblings = index.entry(parent_key).or_default();
            if !siblings.iter().any(|e| e.path() == inner) {
                siblings.push(make_entry(path, inner, name, node.is_dir, size));
            }
        }
        Ok(Self {
            path: path.to_path_buf(),
            udf,
            index,
            files,
        })
    }

    fn copy_to(&self, inner_path: &Path, out: &mut dyn std::io::Write) -> anyhow::Result<()> {
        let key = inner_path.to_string_lossy().replace('\\', "/");
        let &(node, size) = self
            .files
            .get(&key)
            .ok_or_else(|| anyhow!("entry not found: {key}"))?;
        if self.udf {
            copy_node(&mut open_udf(&self.path)?, node, size, out)
        } else {
            copy_node(&mut open_iso(&self.path)?, node, size, out)
        }
    }
}

fn copy_node<F: FileSystem>(
    fs: &mut F,
    node: NodeId,
    size: u64,
    out: &mut dyn std::io::Write,
) -> anyhow::Result<()> {
    fs.open(node, OpenMode::Read)
        .map_err(|e| anyhow!("cannot open the file in the image: {e}"))?;
    let mut buf = vec![0u8; 1 << 20];
    let mut off = 0u64;
    let result = (|| {
        while off < size {
            let n = fs
                .read(node, off, &mut buf)
                .map_err(|e| anyhow!("cannot read the image: {e}"))?;
            if n == 0 {
                bail!("the image ended early");
            }
            let n = n.min((size - off) as usize);
            out.write_all(&buf[..n])?;
            off += n as u64;
        }
        Ok(())
    })();
    let _ = fs.close(node);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_iso(path: &Path, joliet: bool) -> Vec<u8> {
        use hadris_fs::{Content, Node, Tree};
        use hadris_iso::{IsoId, IsoOptions};
        let big: Vec<u8> = (0..100_000u32).map(|i| (i % 253) as u8).collect();
        let mut tree = Tree::new();
        tree.insert("readme.txt", Node::file(Content::bytes("hello iso")))
            .unwrap();
        tree.insert("docs/big.bin", Node::file(Content::bytes(big.clone())))
            .unwrap();
        tree.insert("empty", Node::dir()).unwrap();
        tree.insert("a/b/c/deep.txt", Node::file(Content::bytes("deep")))
            .unwrap();
        let mut options = IsoOptions::default().with_id(IsoId::Volume, "TEST");
        if joliet {
            options = options.with_joliet();
        }
        let file = std::fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .unwrap();
        hadris_iso::sync::write(
            hadris_storage::host::FileDevice::new(file).unwrap(),
            &tree,
            &options,
        )
        .unwrap();
        big
    }

    #[test]
    fn lists_and_reads_joliet_and_primary_images() {
        for joliet in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let iso = dir.path().join("disk.iso");
            let big = make_iso(&iso, joliet);
            let p = IsoProvider::new(&iso).unwrap();
            let mut root: Vec<String> = p
                .list(Path::new(""))
                .unwrap()
                .iter()
                .map(|e| e.name.to_lowercase().to_string())
                .collect();
            root.sort();
            assert_eq!(
                root,
                ["a", "docs", "empty", "readme.txt"],
                "joliet={joliet}"
            );
            let docs = p
                .list(Path::new(if joliet { "docs" } else { "DOCS" }))
                .unwrap();
            assert_eq!(docs.len(), 1);
            let big_name = docs[0].path();
            let mut data = Vec::new();
            p.read_bytes(&big_name)
                .unwrap()
                .read_to_end(&mut data)
                .unwrap();
            assert_eq!(data, big);
            let dest = dir.path().join("out/big.bin");
            p.extract_to(&big_name, &dest).unwrap();
            assert_eq!(std::fs::read(&dest).unwrap(), big);
            assert!(p.read_bytes(Path::new("nope.txt")).is_err());
        }
    }
}

impl ArchiveProvider for IsoProvider {
    fn list(&self, inner_dir: &Path) -> anyhow::Result<Vec<FileEntry>> {
        Ok(self
            .index
            .get(&path_to_dir_key(inner_dir))
            .cloned()
            .unwrap_or_default())
    }

    // shortcut: buffers the whole file, like the 7z/RAR providers; stream it if
    // previews of multi-GB image members turn out to matter.
    fn read_bytes(&self, inner_path: &Path) -> anyhow::Result<Box<dyn Read + Send>> {
        let mut data = Vec::new();
        self.copy_to(inner_path, &mut data)?;
        Ok(Box::new(Cursor::new(data)))
    }

    fn extract_to(&self, inner_path: &Path, dest: &Path) -> anyhow::Result<()> {
        ensure_parent_dir(dest)?;
        let mut file = std::io::BufWriter::new(std::fs::File::create(dest)?);
        let result = self
            .copy_to(inner_path, &mut file)
            .and_then(|()| std::io::Write::flush(&mut file).map_err(Into::into));
        if result.is_err() {
            drop(file);
            #[allow(clippy::disallowed_methods)] // reason: trait is sync; runs under spawn_blocking
            let _ = std::fs::remove_file(dest);
        }
        result
    }

    fn archive_path(&self) -> &Path {
        &self.path
    }
}
