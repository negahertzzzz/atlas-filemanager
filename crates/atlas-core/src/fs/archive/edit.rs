//! Editing archives in place: [`add`] files and folders, [`delete`] and
//! [`rename`] entries. Idea and behaviour from rustyfiles' `rf-archive/edit.rs` (MIT).
//!
//! Every edit writes the new archive to `<archive>.atlas-part` next to it and
//! renames that over the original only when it is complete. An error leaves
//! the original untouched and removes the part file.
//!
//! * zip: untouched entries are copied raw (no recompression; encrypted
//!   entries stay as they are); new entries are deflated.
//! * tar, tar.gz, tar.bz2, tar.xz: streamed through and re-compressed with the
//!   same codec. Long names are kept; PAX extended attributes are not.
//! * 7z: every entry is decoded and re-encoded (LZMA2, not solid). Encrypted
//!   7z archives are refused.

use std::collections::HashSet;
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context as _};

use super::{archive_format, tar_backend::Compression, ArchiveFormat};

/// Whether [`add`] / [`delete`] / [`rename`] can modify this archive.
pub fn is_editable(path: &Path) -> bool {
    match archive_format(path) {
        Some(ArchiveFormat::Zip) => true,
        Some(ArchiveFormat::Tar(c)) => c != Compression::Zst,
        #[cfg(feature = "sevenz")]
        Some(ArchiveFormat::SevenZ) => true,
        _ => false,
    }
}

/// Canonical inner path: `/` separated, no empty or `.` parts, no edge slashes.
fn norm(name: &str) -> String {
    name.replace('\\', "/")
        .split('/')
        .filter(|c| !c.is_empty() && *c != ".")
        .collect::<Vec<_>>()
        .join("/")
}

fn norm_path(p: &Path) -> String {
    norm(&p.to_string_lossy())
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

/// `name (2).ext` for a file, `name (2)` for a folder.
fn numbered(name: &str, is_dir: bool, n: u32) -> String {
    match name.rfind('.').filter(|&i| i > 0 && !is_dir) {
        Some(i) => format!("{} ({n}){}", &name[..i], &name[i..]),
        None => format!("{name} ({n})"),
    }
}

/// A component typed by the user: no separators, no Windows-reserved characters.
fn check_name(name: &str) -> anyhow::Result<()> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.chars().any(|c| {
            matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control()
        })
    {
        bail!("Invalid name: {name:?}");
    }
    Ok(())
}

/// Something to put into the archive: a file from disk, or a folder.
struct NewItem {
    name: String,
    source: PathBuf,
    is_dir: bool,
}

/// What one rewrite does to the entries it copies, and what it appends.
struct Plan<'a> {
    remove: &'a dyn Fn(&str) -> bool,
    rename: &'a dyn Fn(&str) -> Option<String>,
    add: Vec<NewItem>,
}

/// Deletes `inner_paths` (a folder removes everything below it). Returns how
/// many entries were removed; 0 leaves the archive untouched.
pub fn delete(archive: &Path, inner_paths: &[PathBuf]) -> anyhow::Result<usize> {
    let targets: Vec<String> = inner_paths
        .iter()
        .map(|p| norm_path(p))
        .filter(|p| !p.is_empty())
        .collect();
    if targets.is_empty() {
        return Ok(0);
    }
    let removed = std::cell::Cell::new(0usize);
    let remove = |name: &str| {
        let hit = targets.iter().any(|t| {
            name == t
                || name
                    .strip_prefix(t.as_str())
                    .is_some_and(|r| r.starts_with('/'))
        });
        if hit {
            removed.set(removed.get() + 1);
        }
        hit
    };
    if !entry_names(archive)?.iter().any(|n| remove(n)) {
        return Ok(0);
    }
    removed.set(0);
    rewrite(
        archive,
        &Plan {
            remove: &remove,
            rename: &|_| None,
            add: Vec::new(),
        },
    )?;
    Ok(removed.get())
}

/// Renames the entry `from` to `new_name` (last component only). A folder
/// moves everything below it. Refuses a name another entry already uses
/// (case-insensitive; a case-only change of the same entry is allowed).
pub fn rename(archive: &Path, from: &Path, new_name: &str) -> anyhow::Result<()> {
    check_name(new_name)?;
    let from = norm_path(from);
    if from.is_empty() {
        bail!("Nothing to rename");
    }
    let parent = from.rsplit_once('/').map_or("", |(p, _)| p);
    let to = join(parent, new_name);
    if to == from {
        return Ok(());
    }
    let names = entry_names(archive)?;
    let under = |name: &str, root: &str| {
        name == root || name.strip_prefix(root).is_some_and(|r| r.starts_with('/'))
    };
    if !names.iter().any(|n| under(n, &from)) {
        bail!("Entry not found: {from}");
    }
    let to_lower = to.to_lowercase();
    if !to_lower.eq(&from.to_lowercase())
        && names.iter().any(|n| under(&n.to_lowercase(), &to_lower))
    {
        bail!("An item named {new_name:?} already exists");
    }
    let rename = |name: &str| under(name, &from).then(|| format!("{to}{}", &name[from.len()..]));
    rewrite(
        archive,
        &Plan {
            remove: &|_| false,
            rename: &rename,
            add: Vec::new(),
        },
    )
}

/// Adds files and folders from disk under `inner_dir` (`""` = root). A name
/// already present becomes `name (2).ext`. Links are skipped, and the archive
/// is never added to itself. Returns the number of entries added.
pub fn add(archive: &Path, sources: &[PathBuf], inner_dir: &Path) -> anyhow::Result<usize> {
    let inner = norm_path(inner_dir);
    let mut taken: HashSet<String> = HashSet::new();
    for name in entry_names(archive)? {
        let mut acc = String::new();
        for part in name.split('/') {
            acc = join(&acc, part);
            taken.insert(acc.to_lowercase());
        }
    }
    let part = part_path(archive);
    let mut items = Vec::new();
    for source in sources {
        if same_file(source, archive) || same_file(source, &part) {
            continue;
        }
        let meta = std::fs::symlink_metadata(source)
            .with_context(|| format!("cannot read {}", source.display()))?;
        if meta.file_type().is_symlink() {
            continue;
        }
        let Some(top) = source.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            continue;
        };
        let mut name = top.clone();
        let mut n = 2;
        while taken.contains(&join(&inner, &name).to_lowercase()) {
            name = numbered(&top, meta.is_dir(), n);
            n += 1;
        }
        taken.insert(join(&inner, &name).to_lowercase());
        collect(
            source,
            &join(&inner, &name),
            meta.is_dir(),
            archive,
            &part,
            &mut items,
        )?;
    }
    if items.is_empty() {
        return Ok(0);
    }
    let count = items.len();
    rewrite(
        archive,
        &Plan {
            remove: &|_| false,
            rename: &|_| None,
            add: items,
        },
    )?;
    Ok(count)
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// `source` and, for a folder, everything below it (links skipped).
fn collect(
    source: &Path,
    name: &str,
    is_dir: bool,
    archive: &Path,
    part: &Path,
    out: &mut Vec<NewItem>,
) -> anyhow::Result<()> {
    out.push(NewItem {
        name: name.to_string(),
        source: source.to_path_buf(),
        is_dir,
    });
    if !is_dir {
        return Ok(());
    }
    #[allow(clippy::disallowed_methods)] // reason: edits run on a blocking worker
    let mut children: Vec<_> = std::fs::read_dir(source)?.collect::<Result<_, _>>()?;
    children.sort_by_key(std::fs::DirEntry::file_name);
    for child in children {
        let path = child.path();
        let kind = child.file_type()?;
        if kind.is_symlink() || same_file(&path, archive) || same_file(&path, part) {
            continue;
        }
        let child_name = join(name, &child.file_name().to_string_lossy());
        collect(&path, &child_name, kind.is_dir(), archive, part, out)?;
    }
    Ok(())
}

fn part_path(archive: &Path) -> PathBuf {
    let mut s = archive.as_os_str().to_os_string();
    s.push(".atlas-part");
    PathBuf::from(s)
}

/// Every entry name, normalized (folders included).
fn entry_names(archive: &Path) -> anyhow::Result<Vec<String>> {
    match archive_format(archive) {
        Some(ArchiveFormat::Zip) => {
            let za = zip::ZipArchive::new(BufReader::new(File::open(archive)?))?;
            Ok(za
                .file_names()
                .map(|n| n.map(|n| norm(&n)))
                .collect::<Result<_, _>>()?)
        }
        Some(ArchiveFormat::Tar(c)) if c != Compression::Zst => {
            let mut ar = tar::Archive::new(tar_reader(archive, c)?);
            let mut names = Vec::new();
            for entry in ar.entries()? {
                names.push(norm(&String::from_utf8_lossy(&entry?.path_bytes())));
            }
            Ok(names)
        }
        #[cfg(feature = "sevenz")]
        Some(ArchiveFormat::SevenZ) => {
            let a = sevenz_rust2::Archive::open(archive)
                .map_err(|e| anyhow::anyhow!("cannot read 7z: {e}"))?;
            Ok(a.files
                .iter()
                .filter(|f| !f.is_anti_item)
                .map(|f| norm(f.name()))
                .collect())
        }
        _ => bail!("This archive format cannot be edited"),
    }
}

/// Writes the edited archive next to the original, then swaps it in.
fn rewrite(archive: &Path, plan: &Plan) -> anyhow::Result<()> {
    if !is_editable(archive) {
        bail!("This archive format cannot be edited");
    }
    let part = part_path(archive);
    let result = match archive_format(archive) {
        Some(ArchiveFormat::Zip) => rewrite_zip(archive, &part, plan),
        Some(ArchiveFormat::Tar(c)) => rewrite_tar(archive, &part, c, plan),
        #[cfg(feature = "sevenz")]
        Some(ArchiveFormat::SevenZ) => rewrite_7z(archive, &part, plan),
        _ => unreachable!("checked by is_editable"),
    };
    if let Err(e) = result {
        #[allow(clippy::disallowed_methods)] // reason: edits run on a blocking worker
        let _ = std::fs::remove_file(&part);
        return Err(e);
    }
    super::propagate_mark_of_the_web(archive, &part);
    #[allow(clippy::disallowed_methods)] // reason: edits run on a blocking worker
    std::fs::rename(&part, archive).map_err(|e| {
        let _ = std::fs::remove_file(&part);
        anyhow::Error::from(e).context("cannot replace the archive")
    })?;
    super::cache::invalidate(archive);
    Ok(())
}

fn rewrite_zip(archive: &Path, part: &Path, plan: &Plan) -> anyhow::Result<()> {
    use zip::write::SimpleFileOptions;
    let mut za = zip::ZipArchive::new(BufReader::new(File::open(archive)?))?;
    let mut zw = zip::ZipWriter::new(BufWriter::new(File::create(part)?));
    for i in 0..za.len() {
        let file = za.by_index_raw(i)?;
        let raw = file.name()?.to_string();
        let name = norm(&raw);
        if (plan.remove)(&name) {
            continue;
        }
        match (plan.rename)(&name) {
            Some(new) => {
                let new = if raw.ends_with('/') {
                    format!("{new}/")
                } else {
                    new
                };
                zw.raw_copy_file_rename(file, new)?;
            }
            None => zw.raw_copy_file(file)?,
        }
    }
    for item in &plan.add {
        let options = SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .large_file(!item.is_dir && item.source.metadata()?.len() >= u32::MAX as u64);
        if item.is_dir {
            zw.add_directory(item.name.as_str(), options)?;
        } else {
            zw.start_file(item.name.as_str(), options)?;
            io::copy(&mut File::open(&item.source)?, &mut zw)?;
        }
    }
    let comment = za.comment().to_vec();
    if !comment.is_empty() {
        zw.set_raw_comment(comment.into_boxed_slice())?;
    }
    zw.finish()?.flush()?;
    Ok(())
}

fn tar_reader(archive: &Path, c: Compression) -> anyhow::Result<Box<dyn Read>> {
    let file = BufReader::new(File::open(archive)?);
    Ok(match c {
        Compression::None => Box::new(file),
        Compression::Gzip => Box::new(flate2::read::GzDecoder::new(file)),
        Compression::Bzip2 => Box::new(bzip2::read::BzDecoder::new(file)),
        Compression::Xz => Box::new(xz2::read::XzDecoder::new(file)),
        Compression::Zst => bail!("zstd tar archives are not supported"),
    })
}

enum TarOut {
    Plain(BufWriter<File>),
    Gzip(flate2::write::GzEncoder<BufWriter<File>>),
    Bzip2(bzip2::write::BzEncoder<BufWriter<File>>),
    Xz(xz2::write::XzEncoder<BufWriter<File>>),
}

impl Write for TarOut {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(w) => w.write(buf),
            Self::Gzip(w) => w.write(buf),
            Self::Bzip2(w) => w.write(buf),
            Self::Xz(w) => w.write(buf),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(w) => w.flush(),
            Self::Gzip(w) => w.flush(),
            Self::Bzip2(w) => w.flush(),
            Self::Xz(w) => w.flush(),
        }
    }
}

impl TarOut {
    /// Ends the compressed stream; dropping an encoder would hide its errors.
    fn finish(self) -> io::Result<()> {
        let mut file = match self {
            Self::Plain(w) => w,
            Self::Gzip(w) => w.finish()?,
            Self::Bzip2(w) => w.finish()?,
            Self::Xz(w) => w.finish()?,
        };
        file.flush()
    }
}

fn rewrite_tar(archive: &Path, part: &Path, c: Compression, plan: &Plan) -> anyhow::Result<()> {
    let mut ar = tar::Archive::new(tar_reader(archive, c)?);
    let file = BufWriter::new(File::create(part)?);
    let out = match c {
        Compression::None => TarOut::Plain(file),
        Compression::Gzip => TarOut::Gzip(flate2::write::GzEncoder::new(
            file,
            flate2::Compression::default(),
        )),
        Compression::Bzip2 => TarOut::Bzip2(bzip2::write::BzEncoder::new(
            file,
            bzip2::Compression::default(),
        )),
        Compression::Xz => TarOut::Xz(xz2::write::XzEncoder::new(file, 6)),
        Compression::Zst => bail!("zstd tar archives are not supported"),
    };
    let mut b = tar::Builder::new(out);
    b.follow_symlinks(false);
    for entry in ar.entries()? {
        let mut entry = entry?;
        let raw = String::from_utf8_lossy(&entry.path_bytes()).into_owned();
        let name = norm(&raw);
        if name.is_empty() {
            continue;
        }
        if (plan.remove)(&name) {
            continue;
        }
        let new = (plan.rename)(&name).unwrap_or_else(|| name.clone());
        let mut header = entry.header().clone();
        let kind = header.entry_type();
        if kind.is_symlink() || kind.is_hard_link() {
            let target = entry
                .link_name()?
                .map(|t| t.into_owned())
                .unwrap_or_default();
            b.append_link(&mut header, &new, target)?;
        } else if kind.is_dir() {
            b.append_data(&mut header, format!("{new}/"), io::empty())?;
        } else {
            // append_data writes a GNU long-name entry when the name needs one.
            b.append_data(&mut header, &new, &mut entry)?;
        }
    }
    for item in &plan.add {
        if item.is_dir {
            b.append_dir(&item.name, &item.source)?;
        } else {
            b.append_path_with_name(&item.source, &item.name)?;
        }
    }
    b.into_inner()?.finish()?;
    Ok(())
}

#[cfg(feature = "sevenz")]
fn rewrite_7z(archive: &Path, part: &Path, plan: &Plan) -> anyhow::Result<()> {
    use sevenz_rust2::{ArchiveEntry, ArchiveReader, ArchiveWriter, Password};
    let listed = sevenz_rust2::Archive::open(archive).map_err(|e| match e {
        sevenz_rust2::Error::PasswordRequired => {
            anyhow::anyhow!("Encrypted 7z archives cannot be edited")
        }
        e => anyhow::anyhow!("cannot read 7z: {e}"),
    })?;
    let mut writer =
        ArchiveWriter::create(part).map_err(|e| anyhow::anyhow!("cannot write 7z: {e}"))?;
    let mut reader = ArchiveReader::open(archive, Password::empty())
        .map_err(|e| anyhow::anyhow!("cannot read 7z: {e}"))?;
    let mut written: HashSet<String> = HashSet::new();
    let mut failure: Option<anyhow::Error> = None;
    let target = |entry: &ArchiveEntry| -> Option<ArchiveEntry> {
        if entry.is_anti_item {
            return None;
        }
        let name = norm(entry.name());
        if name.is_empty() || (plan.remove)(&name) {
            return None;
        }
        let mut copy = entry.clone();
        copy.name = (plan.rename)(&name).unwrap_or(name);
        Some(copy)
    };
    // Folders first, so readers that index in order meet a folder before its files.
    for entry in listed.files.iter().filter(|e| e.is_directory) {
        written.insert(norm(entry.name()));
        if let Some(copy) = target(entry) {
            writer
                .push_archive_entry::<&[u8]>(copy, None)
                .map_err(|e| anyhow::anyhow!("cannot write 7z: {e}"))?;
        }
    }
    reader
        .for_each_entries(|entry, data| {
            if entry.is_directory {
                return Ok(true);
            }
            let Some(copy) = target(entry) else {
                io::copy(data, &mut io::sink())?;
                return Ok(true);
            };
            written.insert(norm(entry.name()));
            let stream = (!copy.is_directory).then_some(data);
            if let Err(e) = writer.push_archive_entry(copy, stream) {
                failure = Some(anyhow::anyhow!("cannot write 7z: {e}"));
                return Ok(false);
            }
            Ok(true)
        })
        .map_err(|e| anyhow::anyhow!("cannot read 7z: {e}"))?;
    if let Some(e) = failure {
        return Err(e);
    }
    // Empty files have no stream and may not have been visited.
    for entry in &listed.files {
        if written.contains(&norm(entry.name())) {
            continue;
        }
        if let Some(copy) = target(entry) {
            let empty = (!copy.is_directory).then_some(io::empty());
            writer
                .push_archive_entry(copy, empty)
                .map_err(|e| anyhow::anyhow!("cannot write 7z: {e}"))?;
        }
    }
    for item in &plan.add {
        let entry = ArchiveEntry::from_path(&item.source, item.name.clone());
        let source = if item.is_dir {
            None
        } else {
            Some(File::open(&item.source)?)
        };
        writer
            .push_archive_entry(entry, source)
            .map_err(|e| anyhow::anyhow!("cannot write 7z: {e}"))?;
    }
    writer
        .finish()
        .map_err(|e| anyhow::anyhow!("cannot write 7z: {e}"))?
        .sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::archive::open;

    fn listing(archive: &Path, dir: &str) -> Vec<String> {
        let provider = open(archive).expect("opens");
        let mut names: Vec<String> = provider
            .list(Path::new(dir))
            .unwrap()
            .iter()
            .map(|e| e.name.to_string())
            .collect();
        names.sort();
        names
    }

    fn read(archive: &Path, inner: &str) -> String {
        let mut s = String::new();
        open(archive)
            .unwrap()
            .read_bytes(Path::new(inner))
            .unwrap()
            .read_to_string(&mut s)
            .unwrap();
        s
    }

    fn make_zip(path: &Path) {
        let mut zw = zip::ZipWriter::new(File::create(path).unwrap());
        let o = zip::write::SimpleFileOptions::default();
        zw.add_directory("docs/", o).unwrap();
        zw.start_file("docs/a.txt", o).unwrap();
        zw.write_all(b"alpha").unwrap();
        zw.start_file("keep.txt", o).unwrap();
        zw.write_all(b"keep").unwrap();
        zw.finish().unwrap();
    }

    fn make_tar_gz(path: &Path) {
        let gz =
            flate2::write::GzEncoder::new(File::create(path).unwrap(), flate2::Compression::fast());
        let mut b = tar::Builder::new(gz);
        let long = format!("docs/{}.txt", "x".repeat(120));
        for (name, data) in [
            ("docs/a.txt", &b"alpha"[..]),
            ("keep.txt", b"keep"),
            (long.as_str(), b"long"),
        ] {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            b.append_data(&mut h, name, data).unwrap();
        }
        b.into_inner().unwrap().finish().unwrap();
    }

    fn disk_sources(dir: &Path) -> Vec<PathBuf> {
        let file = dir.join("new.txt");
        std::fs::write(&file, b"fresh").unwrap();
        let folder = dir.join("pack");
        std::fs::create_dir_all(folder.join("inner")).unwrap();
        std::fs::write(folder.join("inner/deep.txt"), b"deep").unwrap();
        vec![file, folder]
    }

    fn exercise(archive: &Path, work: &Path) {
        // add, with a name that collides
        let sources = disk_sources(work);
        assert_eq!(add(archive, &sources, Path::new("docs")).unwrap(), 4);
        assert_eq!(add(archive, &sources[..1], Path::new("docs")).unwrap(), 1);
        assert!(listing(archive, "docs").contains(&"new (2).txt".to_string()));
        assert_eq!(read(archive, "docs/pack/inner/deep.txt"), "deep");
        assert_eq!(read(archive, "docs/new.txt"), "fresh");

        // rename a folder moves what is below it; a taken name is refused
        rename(archive, Path::new("docs"), "papers").unwrap();
        assert_eq!(read(archive, "papers/a.txt"), "alpha");
        assert!(rename(archive, Path::new("papers"), "KEEP.TXT").is_err());
        assert!(rename(archive, Path::new("papers"), "a/b").is_err());

        // delete a folder and a file
        assert!(
            delete(
                archive,
                &[PathBuf::from("papers/pack"), PathBuf::from("keep.txt")]
            )
            .unwrap()
                >= 2
        );
        assert_eq!(listing(archive, ""), ["papers"]);
        assert!(!listing(archive, "papers").contains(&"pack".to_string()));
        assert_eq!(delete(archive, &[PathBuf::from("nothing")]).unwrap(), 0);
        assert!(!part_path(archive).exists());
    }

    #[test]
    fn zip_add_rename_delete() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("a.zip");
        make_zip(&archive);
        exercise(&archive, dir.path());
    }

    #[test]
    fn tar_gz_add_rename_delete_keeps_long_names() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("a.tar.gz");
        make_tar_gz(&archive);
        let long = format!("{}.txt", "x".repeat(120));
        exercise(&archive, dir.path());
        assert_eq!(read(&archive, &format!("papers/{long}")), "long");
    }

    #[cfg(feature = "sevenz")]
    #[test]
    fn sevenz_add_rename_delete() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("a.7z");
        let mut w = sevenz_rust2::ArchiveWriter::create(&archive).unwrap();
        w.push_archive_entry::<&[u8]>(sevenz_rust2::ArchiveEntry::new_directory("docs"), None)
            .unwrap();
        w.push_archive_entry(
            sevenz_rust2::ArchiveEntry::new_file("docs/a.txt"),
            Some(&b"alpha"[..]),
        )
        .unwrap();
        w.push_archive_entry(
            sevenz_rust2::ArchiveEntry::new_file("keep.txt"),
            Some(&b"keep"[..]),
        )
        .unwrap();
        w.finish().unwrap();
        exercise(&archive, dir.path());
    }

    #[test]
    fn a_failed_edit_leaves_the_original() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("a.zip");
        make_zip(&archive);
        let before = std::fs::read(&archive).unwrap();
        let missing = dir.path().join("does-not-exist.txt");
        assert!(add(&archive, &[missing], Path::new("")).is_err());
        assert_eq!(std::fs::read(&archive).unwrap(), before);
        assert!(!part_path(&archive).exists());
        assert!(!is_editable(Path::new("x.rar")));
        assert!(!is_editable(Path::new("x.tar.zst")));
        assert!(is_editable(Path::new("x.TGZ")));
    }
}
