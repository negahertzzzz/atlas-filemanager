//! Opt-in fast copy engine (Settings → Performance, off by default). Idea
//! from rustyfiles' `fastcopy` (MIT).
//!
//! The regular engine copies one top-level item after another. This one
//! takes every item of the transfer that needs copying, lists all their files
//! once, and copies them with several workers at once:
//!
//! * at most two workers copy big files (more would only make a disk seek);
//!   the rest take the small files, spread over their folders so threads do
//!   not queue on one folder's lock;
//! * every copy is checked: the new file must be as long as its source;
//! * cancelling removes the file being written, never a finished one.
//!
//! The rules stay the regular engine's, because the decisions about each
//! top-level item (skip, rename, overwrite, rename-move) are still made by
//! [`super::execute_with`]: only the copying is batched here. Inside a merge a
//! clashing file is sent to the Recycle Bin before it is replaced; a move
//! deletes its source only after every file of it was copied. Items that
//! contain links or special files are handed to the regular engine.

use super::{
    copy_recursive, ext_path, op_error, paths_equal_ci, remove_path, FileOutcome, TransferCtx,
    NATIVE_SMALL_FILE_MAX,
};
use atlas_model::ops::{OpError, OpErrorKind, TransferReport};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

static ENABLED: AtomicBool = AtomicBool::new(false);

/// Turns the fast engine on or off for transfers started afterwards.
pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
}

pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Workers that may copy big files at the same time.
const BIG_WORKERS: usize = 2;
/// This many failures in a row, with no file copied in between, mean the
/// destination is gone (unplugged, full, network down): stop instead of
/// failing every remaining file.
const MAX_FAILURES_IN_A_ROW: usize = 32;

fn key(path: &Path) -> String {
    path.to_string_lossy().to_lowercase()
}

struct Item {
    src: PathBuf,
    dst: PathBuf,
    remove_source: bool,
}

/// The items of a transfer waiting to be copied together.
#[derive(Default)]
pub(super) struct Batch {
    items: Vec<Item>,
    /// Sources and destinations of `items` (lowercase).
    taken: HashSet<String>,
}

impl Batch {
    /// Does a waiting item read or write `path`? Such a path is flushed
    /// first, so later decisions see the disk as the regular engine would.
    pub(super) fn claims(&self, path: &Path) -> bool {
        self.taken.contains(&key(path))
    }

    pub(super) fn push(&mut self, src: PathBuf, dst: PathBuf, remove_source: bool) {
        self.taken.insert(key(&src));
        self.taken.insert(key(&dst));
        self.items.push(Item {
            src,
            dst,
            remove_source,
        });
    }

    /// Copies every waiting item, then deletes the sources of complete moves
    /// and records what finished in `report`. Returns `true` when the transfer
    /// has to stop (cancelled or aborted).
    pub(super) async fn flush(
        &mut self,
        ctx: &mut TransferCtx,
        report: &mut TransferReport,
    ) -> bool {
        let items = std::mem::take(&mut self.items);
        self.taken.clear();
        if items.is_empty() {
            return false;
        }
        let sources: Vec<(PathBuf, PathBuf)> = items
            .iter()
            .map(|item| (item.src.clone(), item.dst.clone()))
            .collect();
        let cancel = ctx.cancel.clone();
        let shared = Arc::new(Shared::default());
        let worker_shared = shared.clone();
        let (progress_tx, progress_rx) = flume::bounded::<PathBuf>(64);
        let mut worker = tokio::task::spawn_blocking(move || {
            let planned = plan(&sources);
            run(planned, &cancel, &worker_shared, &progress_tx)
        });
        let (base_bytes, base_files) = (ctx.bytes_done, ctx.files_done);
        let update = |ctx: &mut TransferCtx, force: bool| {
            ctx.bytes_done = base_bytes.saturating_add(shared.bytes.load(Ordering::Relaxed));
            ctx.files_done = base_files.saturating_add(shared.files.load(Ordering::Relaxed));
            ctx.files_total = ctx.files_total.max(ctx.files_done);
            // A merge-move on one volume copies bytes the pre-scan did not count.
            ctx.bytes_total = ctx.bytes_total.max(ctx.bytes_done);
            ctx.send_progress(force);
        };
        let outcome = loop {
            tokio::select! {
                result = &mut worker => break result,
                path = progress_rx.recv_async() => {
                    if let Ok(path) = path {
                        ctx.current_file = path;
                        update(ctx, false);
                    }
                }
            }
        };
        update(ctx, true);
        let mut outcome = match outcome {
            Ok(outcome) => outcome,
            Err(error) => {
                // The worker panicked: nothing it did is trusted, no source is removed.
                ctx.errors.push(OpError {
                    path: items[0].src.clone(),
                    kind: OpErrorKind::Msg(error.to_string()),
                });
                return true;
            }
        };
        ctx.errors.append(&mut outcome.errors);

        // Items with links or special files: the regular engine, one by one.
        for &index in &outcome.sequential {
            if outcome.cancelled || outcome.aborted || ctx.cancelled() {
                outcome.cancelled |= ctx.cancelled();
                break;
            }
            let item = &items[index];
            let errors_before = ctx.errors.len();
            match copy_recursive(&item.src, &item.dst, ctx).await {
                FileOutcome::Cancelled => outcome.cancelled = true,
                FileOutcome::Done if ctx.errors.len() == errors_before => {
                    outcome.complete[index] = true;
                }
                FileOutcome::Done => {}
            }
        }

        for (item, complete) in items.iter().zip(outcome.complete) {
            if !complete {
                continue;
            }
            if !item.remove_source {
                report.completed.push((item.src.clone(), item.dst.clone()));
                continue;
            }
            match remove_path(&item.src).await {
                Ok(()) => report.completed.push((item.src.clone(), item.dst.clone())),
                Err(e) => ctx.errors.push(OpError {
                    path: item.src.clone(),
                    kind: OpErrorKind::SourceNotRemoved(e.to_string()),
                }),
            }
        }
        if outcome.cancelled {
            report.cancelled = true;
        }
        outcome.cancelled || outcome.aborted
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Job {
    src: PathBuf,
    dst: PathBuf,
    size: u64,
    item: usize,
}

#[derive(Default)]
struct Planned {
    /// Folders to create, parents first, with their item.
    dirs: Vec<(PathBuf, usize)>,
    jobs: Vec<Job>,
    /// Items left to the regular engine.
    sequential: Vec<usize>,
    /// The destination of the item existed (a merge): files may clash.
    merging: Vec<bool>,
    failed: Vec<bool>,
    errors: Vec<OpError>,
}

/// Lists every folder and file of every item. Blocking.
fn plan(items: &[(PathBuf, PathBuf)]) -> Planned {
    let mut out = Planned {
        merging: vec![false; items.len()],
        failed: vec![false; items.len()],
        ..Planned::default()
    };
    'items: for (index, (src, dst)) in items.iter().enumerate() {
        let meta = match std::fs::symlink_metadata(ext_path(src)) {
            Ok(meta) => meta,
            Err(error) => {
                out.errors.push(op_error(src, &error));
                out.failed[index] = true;
                continue;
            }
        };
        out.merging[index] = std::fs::symlink_metadata(ext_path(dst)).is_ok();
        if meta.file_type().is_file() {
            out.jobs.push(Job {
                src: src.clone(),
                dst: dst.clone(),
                size: meta.len(),
                item: index,
            });
            continue;
        }
        if !meta.file_type().is_dir() {
            out.sequential.push(index);
            continue;
        }
        let mut dirs = vec![(dst.clone(), index)];
        let mut jobs = Vec::new();
        for entry in walkdir::WalkDir::new(src).follow_links(false).min_depth(1) {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    let path = error.path().unwrap_or(src).to_path_buf();
                    let io = error
                        .into_io_error()
                        .unwrap_or_else(|| std::io::Error::other("cannot read the folder"));
                    out.errors.push(op_error(&path, &io));
                    out.failed[index] = true;
                    continue;
                }
            };
            let Ok(relative) = entry.path().strip_prefix(src) else {
                out.failed[index] = true;
                continue;
            };
            let target = dst.join(relative);
            let file_type = entry.file_type();
            if file_type.is_dir() {
                dirs.push((target, index));
            } else if file_type.is_file() {
                match entry.metadata() {
                    Ok(meta) => jobs.push(Job {
                        src: entry.path().to_path_buf(),
                        dst: target,
                        size: meta.len(),
                        item: index,
                    }),
                    Err(error) => {
                        let io = error
                            .into_io_error()
                            .unwrap_or_else(|| std::io::Error::other("cannot read the file"));
                        out.errors.push(op_error(entry.path(), &io));
                        out.failed[index] = true;
                    }
                }
            } else {
                // A link, junction or special file inside: the regular engine
                // copies the item as it always did.
                out.sequential.push(index);
                continue 'items;
            }
        }
        out.dirs.append(&mut dirs);
        out.jobs.append(&mut jobs);
    }
    out
}

/// Big files biggest first; small files taking turns between their folders.
fn order(jobs: Vec<Job>) -> (Vec<Job>, Vec<Job>) {
    let (mut big, small): (Vec<Job>, Vec<Job>) = jobs
        .into_iter()
        .partition(|job| job.size > NATIVE_SMALL_FILE_MAX);
    big.sort_by(|a, b| b.size.cmp(&a.size));
    let mut folders: Vec<VecDeque<Job>> = Vec::new();
    let mut slot: HashMap<PathBuf, usize> = HashMap::new();
    for job in small {
        let parent = job.dst.parent().map(Path::to_path_buf).unwrap_or_default();
        let index = *slot.entry(parent).or_insert_with(|| {
            folders.push(VecDeque::new());
            folders.len() - 1
        });
        folders[index].push_back(job);
    }
    let mut spread = Vec::new();
    while !folders.is_empty() {
        folders.retain_mut(|queue| {
            if let Some(job) = queue.pop_front() {
                spread.push(job);
            }
            !queue.is_empty()
        });
    }
    (big, spread)
}

#[derive(Default)]
struct Shared {
    bytes: AtomicU64,
    files: AtomicU64,
    stop: AtomicBool,
    state: Mutex<Failures>,
}

#[derive(Default)]
struct Failures {
    errors: Vec<OpError>,
    failed_items: HashSet<usize>,
    in_a_row: usize,
    aborted: bool,
}

struct Outcome {
    errors: Vec<OpError>,
    /// Per item: every file copied, nothing failed.
    complete: Vec<bool>,
    sequential: Vec<usize>,
    cancelled: bool,
    aborted: bool,
}

fn trash_blocking(path: &Path) -> Result<(), String> {
    trash::delete(path).map_err(|e| e.to_string())
}

/// Creates the folders, clears clashing files, then copies. Blocking.
fn run(
    planned: Planned,
    cancel: &AtomicBool,
    shared: &Shared,
    progress: &flume::Sender<PathBuf>,
) -> Outcome {
    let Planned {
        dirs,
        jobs,
        sequential,
        merging,
        mut failed,
        mut errors,
    } = planned;
    let items = failed.len();

    let mut jobs_per_item = vec![0usize; items];
    for job in &jobs {
        jobs_per_item[job.item] += 1;
    }
    // Cancelled before the copying starts: no item is complete, so no move
    // deletes a source.
    let stopped_early = |failed: &mut Vec<bool>| failed.iter_mut().for_each(|f| *f = true);

    // Folders. A file where a folder goes is recycled, as the regular engine does.
    let mut dead_dirs: Vec<PathBuf> = Vec::new();
    let under_dead = |dead: &[PathBuf], path: &Path| dead.iter().any(|d| path.starts_with(d));
    for (dir, item) in dirs {
        if cancel.load(Ordering::Relaxed) {
            stopped_early(&mut failed);
            break;
        }
        if under_dead(&dead_dirs, &dir) {
            continue;
        }
        if merging[item] {
            if let Ok(meta) = std::fs::symlink_metadata(ext_path(&dir)) {
                if !meta.is_dir() {
                    if let Err(e) = trash_blocking(&dir) {
                        errors.push(OpError {
                            path: dir.clone(),
                            kind: OpErrorKind::ReplaceFailed(e),
                        });
                        failed[item] = true;
                        dead_dirs.push(dir);
                        continue;
                    }
                }
            }
        }
        if let Err(error) = std::fs::create_dir_all(ext_path(&dir)) {
            errors.push(op_error(&dir, &error));
            failed[item] = true;
            dead_dirs.push(dir);
        }
    }

    // Files that clash inside a merge go to the Recycle Bin first.
    let mut ready = Vec::with_capacity(jobs.len());
    for job in jobs {
        if cancel.load(Ordering::Relaxed) {
            stopped_early(&mut failed);
            break;
        }
        if job.dst.parent().is_some_and(|p| under_dead(&dead_dirs, p)) {
            failed[job.item] = true;
            continue;
        }
        if merging[job.item] && std::fs::symlink_metadata(ext_path(&job.dst)).is_ok() {
            if paths_equal_ci(&job.src, &job.dst) {
                errors.push(OpError {
                    path: job.src.clone(),
                    kind: OpErrorKind::SelfOverwrite,
                });
                failed[job.item] = true;
                continue;
            }
            if let Err(e) = trash_blocking(&job.dst) {
                errors.push(OpError {
                    path: job.dst.clone(),
                    kind: OpErrorKind::ReplaceFailed(e),
                });
                failed[job.item] = true;
                continue;
            }
        }
        ready.push(job);
    }

    let unc = ready.iter().any(|job| {
        job.src.to_string_lossy().starts_with(r"\\") || job.dst.to_string_lossy().starts_with(r"\\")
    });
    let workers = if unc { 2 } else { crate::resources::scaled(8) }.max(1);
    let (big, small) = order(ready);
    let done_per_item: Vec<AtomicUsize> = (0..items).map(|_| AtomicUsize::new(0)).collect();
    let next_big = AtomicUsize::new(0);
    let next_small = AtomicUsize::new(0);

    let work = |takes_big: bool| {
        crate::resources::lower_current_thread();
        loop {
            if cancel.load(Ordering::Relaxed) || shared.stop.load(Ordering::Relaxed) {
                return;
            }
            let job = if takes_big {
                big.get(next_big.fetch_add(1, Ordering::Relaxed))
                    .or_else(|| small.get(next_small.fetch_add(1, Ordering::Relaxed)))
            } else {
                small.get(next_small.fetch_add(1, Ordering::Relaxed))
            };
            let Some(job) = job else {
                return;
            };
            let _ = progress.try_send(job.src.clone());
            let mut reported = 0u64;
            let result = copy_one(&job.src, &job.dst, cancel, &mut |done| {
                // `done` is this file's total so far; it may restart at 0 on a fallback.
                if done >= reported {
                    shared.bytes.fetch_add(done - reported, Ordering::Relaxed);
                } else {
                    shared.bytes.fetch_sub(reported - done, Ordering::Relaxed);
                }
                reported = done;
            });
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            match result {
                Ok(()) => {
                    state.in_a_row = 0;
                    drop(state);
                    shared.files.fetch_add(1, Ordering::Relaxed);
                    done_per_item[job.item].fetch_add(1, Ordering::Relaxed);
                }
                Err(_) if cancel.load(Ordering::Relaxed) => {
                    shared.bytes.fetch_sub(reported, Ordering::Relaxed);
                    return;
                }
                Err(error) => {
                    shared.bytes.fetch_sub(reported, Ordering::Relaxed);
                    let error = op_error(&job.src, &error);
                    let same = state
                        .errors
                        .last()
                        .is_some_and(|last| last.kind == error.kind);
                    state.in_a_row = if same { state.in_a_row + 1 } else { 1 };
                    state.errors.push(error);
                    state.failed_items.insert(job.item);
                    if state.in_a_row >= MAX_FAILURES_IN_A_ROW && !state.aborted {
                        state.aborted = true;
                        state.errors.push(OpError {
                            path: job.dst.clone(),
                            kind: OpErrorKind::RepeatedAbort,
                        });
                        shared.stop.store(true, Ordering::Relaxed);
                    }
                }
            }
        }
    };
    std::thread::scope(|scope| {
        for index in 0..workers {
            let work = &work;
            let spawned = std::thread::Builder::new()
                .name(format!("atlas-fastcopy-{index}"))
                .spawn_scoped(scope, move || work(index < BIG_WORKERS));
            if spawned.is_err() && index == 0 {
                // Not even one thread: copy here.
                work(true);
            }
        }
    });

    let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
    errors.append(&mut state.errors);
    for &item in &state.failed_items {
        failed[item] = true;
    }
    let cancelled = cancel.load(Ordering::Relaxed);
    let complete = (0..items)
        .map(|item| {
            !failed[item]
                && !sequential.contains(&item)
                && done_per_item[item].load(Ordering::Relaxed) == jobs_per_item[item]
        })
        .collect();
    Outcome {
        errors,
        complete,
        sequential,
        cancelled,
        aborted: state.aborted,
    }
}

/// Copies one file and checks the copy's length. `progress` gets this file's
/// bytes so far. A failed or cancelled copy leaves no file behind.
fn copy_one(
    src: &Path,
    dst: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(u64),
) -> std::io::Result<()> {
    let (source, target) = (ext_path(src), ext_path(dst));
    let result = copy_bytes(&source, &target, cancel, progress).and_then(|()| {
        let want = std::fs::metadata(&source)?.len();
        let got = std::fs::metadata(&target)?.len();
        if want == got {
            Ok(())
        } else {
            Err(std::io::Error::other(format!(
                "the copy has {got} bytes, the source {want}"
            )))
        }
    });
    if result.is_err() {
        let _ = std::fs::remove_file(&target);
    }
    result
}

fn copy_bytes(
    source: &Path,
    target: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(u64),
) -> std::io::Result<()> {
    let size = std::fs::metadata(source)?.len();
    if size <= NATIVE_SMALL_FILE_MAX {
        let copied = std::fs::copy(source, target)?;
        progress(copied);
        return Ok(());
    }
    #[cfg(windows)]
    {
        if !cancel.load(Ordering::Relaxed)
            && atlas_win_space::try_block_clone(source, target).unwrap_or(false)
        {
            progress(size);
            return Ok(());
        }
        match atlas_win_space::copy_file2(source, target, cancel, |done, _| progress(done)) {
            Ok(_) => return Ok(()),
            Err(error)
                if error.kind() == std::io::ErrorKind::Interrupted
                    || cancel.load(Ordering::Relaxed) =>
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "cancelled",
                ));
            }
            Err(error) => {
                tracing::debug!(?error, "CopyFile2 failed; copying in chunks");
                let _ = std::fs::remove_file(target);
                progress(0);
            }
        }
    }
    copy_chunked(source, target, cancel, progress)
}

fn copy_chunked(
    source: &Path,
    target: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(u64),
) -> std::io::Result<()> {
    use std::io::{Read, Write};
    let mut reader = std::fs::File::open(source)?;
    let mut writer = std::fs::File::create(target)?;
    let mut buf = vec![0u8; super::CHUNK_SIZE];
    let mut done = 0u64;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "cancelled",
            ));
        }
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        writer.write_all(&buf[..n])?;
        done += n as u64;
        progress(done);
    }
    writer.flush()?;
    drop(writer);
    std::fs::set_permissions(target, std::fs::metadata(source)?.permissions())
}

#[cfg(test)]
mod tests {
    use super::super::{execute_with, TransferPair};
    use super::*;
    use atlas_model::app_state::BgResult;
    use atlas_model::ops::{Resolution, TransferKind, TransferOrigin};
    use std::fs;

    fn job(dst: &str, size: u64) -> Job {
        Job {
            src: PathBuf::from(dst),
            dst: PathBuf::from(dst),
            size,
            item: 0,
        }
    }

    /// Deterministic bytes that differ per seed.
    fn content(seed: u64, len: usize) -> Vec<u8> {
        let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect()
    }

    fn put(path: &Path, bytes: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    /// Every file and folder under `root`, relative, with the file bytes.
    fn tree(root: &Path) -> Vec<(PathBuf, Option<Vec<u8>>)> {
        let mut out: Vec<_> = walkdir::WalkDir::new(root)
            .min_depth(1)
            .into_iter()
            .map(|e| {
                let e = e.unwrap();
                let rel = e.path().strip_prefix(root).unwrap().to_path_buf();
                let bytes = e.file_type().is_file().then(|| fs::read(e.path()).unwrap());
                (rel, bytes)
            })
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// A tree with the sizes that matter: empty, tiny, around the 4 KiB page,
    /// around the small/big boundary, several folders, an empty folder.
    fn sample(root: &Path) {
        let sizes = [0usize, 1, 4095, 4096, 4097, 65_536, 1 << 20];
        for folder in 0..6u64 {
            for (i, &len) in sizes.iter().enumerate() {
                put(
                    &root.join(format!("f{folder}")).join(format!("n{i}.bin")),
                    &content(folder * 100 + i as u64, len),
                );
            }
        }
        put(&root.join("deep/a/b/c/d/leaf.txt"), b"leaf");
        put(
            &root.join("big1.bin"),
            &content(7, NATIVE_SMALL_FILE_MAX as usize + 1),
        );
        put(&root.join("f1/big2.bin"), &content(8, 9 << 20));
        fs::create_dir_all(root.join("empty/inner")).unwrap();
    }

    async fn run(
        pairs: Vec<TransferPair>,
        kind: TransferKind,
        cancel: Arc<AtomicBool>,
        fast: bool,
    ) -> (TransferReport, Vec<BgResult>) {
        let (tx, rx) = flume::unbounded();
        execute_with(
            pairs,
            kind,
            TransferOrigin::Menu,
            1,
            tx,
            cancel,
            Vec::new(),
            fast,
        )
        .await;
        let mut events = Vec::new();
        loop {
            match rx.recv().expect("no TransferComplete") {
                BgResult::TransferComplete { report, .. } => return (report, events),
                other => events.push(other),
            }
        }
    }

    fn pair(src: &Path, dst: &Path, on_conflict: Resolution) -> TransferPair {
        TransferPair {
            src: src.to_path_buf(),
            dst: dst.to_path_buf(),
            on_conflict,
        }
    }

    fn go() -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(false))
    }

    #[test]
    fn off_by_default() {
        assert!(!enabled());
    }

    #[test]
    fn big_files_first_and_small_ones_take_turns_between_folders() {
        let big = NATIVE_SMALL_FILE_MAX + 1;
        let (bigs, smalls) = order(vec![
            job(r"a\1", 1),
            job(r"a\2", 1),
            job(r"a\3", 1),
            job(r"b\1", 1),
            job(r"x\big", big),
            job(r"c\1", 1),
            job(r"b\2", 1),
            job(r"y\bigger", big * 2),
            job(r"z\boundary", NATIVE_SMALL_FILE_MAX),
        ]);
        let names = |jobs: &[Job]| -> Vec<String> {
            jobs.iter().map(|j| j.dst.display().to_string()).collect()
        };
        assert_eq!(names(&bigs), [r"y\bigger", r"x\big"]);
        assert_eq!(
            names(&smalls),
            [
                r"a\1",
                r"b\1",
                r"c\1",
                r"z\boundary",
                r"a\2",
                r"b\2",
                r"a\3"
            ]
        );
        assert_eq!(order(Vec::new()), (Vec::new(), Vec::new()));
    }

    #[test]
    fn plan_lists_folders_before_their_files_and_flags_merges() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        sample(&src);
        let existing = tmp.path().join("existing");
        fs::create_dir(&existing).unwrap();
        let planned = plan(&[
            (src.clone(), tmp.path().join("new")),
            (src.join("big1.bin"), existing.join("big1.bin")),
            (tmp.path().join("missing"), tmp.path().join("m")),
            (src.clone(), existing.clone()),
        ]);
        assert_eq!(planned.merging, [false, false, false, true]);
        assert_eq!(planned.failed, [false, false, true, false]);
        assert_eq!(planned.errors.len(), 1);
        assert_eq!(planned.errors[0].kind, OpErrorKind::Gone);
        let files = 6 * 7 + 3;
        assert_eq!(planned.jobs.iter().filter(|j| j.item == 0).count(), files);
        assert_eq!(planned.jobs.iter().filter(|j| j.item == 1).count(), 1);
        for job in &planned.jobs {
            let parent = job.dst.parent().unwrap();
            if job.item != 1 {
                assert!(
                    planned
                        .dirs
                        .iter()
                        .any(|(d, i)| d == parent && *i == job.item),
                    "no folder planned for {}",
                    job.dst.display()
                );
            }
        }
        // Parents come before children.
        for (i, (dir, _)) in planned.dirs.iter().enumerate() {
            assert!(!planned.dirs[..i]
                .iter()
                .any(|(d, _)| d.starts_with(dir) && d != dir));
        }
    }

    #[tokio::test]
    async fn copies_a_tree_exactly_like_the_regular_engine() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        sample(&src);
        let fast_dst = tmp.path().join("fast");
        let slow_dst = tmp.path().join("slow");
        let (fast, _) = run(
            vec![pair(&src, &fast_dst, Resolution::Rename)],
            TransferKind::Copy,
            go(),
            true,
        )
        .await;
        let (slow, _) = run(
            vec![pair(&src, &slow_dst, Resolution::Rename)],
            TransferKind::Copy,
            go(),
            false,
        )
        .await;
        assert!(fast.errors.is_empty(), "{:?}", fast.errors);
        assert!(slow.errors.is_empty(), "{:?}", slow.errors);
        assert_eq!(tree(&fast_dst), tree(&src));
        assert_eq!(tree(&fast_dst), tree(&slow_dst));
        assert_eq!(fast.completed, vec![(src.clone(), fast_dst.clone())]);
        assert!(!fast.cancelled);
    }

    #[tokio::test]
    async fn many_items_at_once() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("dest");
        fs::create_dir(&dest).unwrap();
        let mut pairs = Vec::new();
        for i in 0..150u64 {
            let src = tmp.path().join(format!("item{i}.dat"));
            put(&src, &content(i, (i as usize * 997) % 70_000));
            pairs.push(pair(
                &src,
                &dest.join(format!("item{i}.dat")),
                Resolution::Rename,
            ));
        }
        let (report, events) = run(pairs.clone(), TransferKind::Copy, go(), true).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.completed.len(), 150);
        for p in &pairs {
            assert_eq!(fs::read(&p.dst).unwrap(), fs::read(&p.src).unwrap());
        }
        // Progress never claims more files than there are, and ends at the total.
        let mut last = None;
        for event in events {
            if let BgResult::OpProgress {
                done,
                total,
                bytes_done,
                bytes_total,
                ..
            } = event
            {
                assert!(done <= total, "{done} > {total}");
                assert!(bytes_done <= bytes_total, "{bytes_done} > {bytes_total}");
                last = Some((done, total, bytes_done, bytes_total));
            }
        }
        let (done, total, bytes_done, bytes_total) = last.unwrap();
        assert_eq!(done, total);
        assert_eq!(bytes_done, bytes_total);
    }

    #[tokio::test]
    async fn two_items_with_one_name_do_not_overwrite_each_other() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("dest");
        fs::create_dir(&dest).unwrap();
        let a = tmp.path().join("a/same.txt");
        let b = tmp.path().join("b/same.txt");
        put(&a, b"from a");
        put(&b, b"from b");
        let pairs = vec![
            pair(&a, &dest.join("same.txt"), Resolution::Rename),
            pair(&b, &dest.join("same.txt"), Resolution::Rename),
        ];
        let (report, _) = run(pairs, TransferKind::Copy, go(), true).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(fs::read(dest.join("same.txt")).unwrap(), b"from a");
        assert_eq!(fs::read(dest.join("same (1).txt")).unwrap(), b"from b");
        assert_eq!(report.completed.len(), 2);

        let skip = vec![pair(&a, &dest.join("same.txt"), Resolution::Skip)];
        let (report, _) = run(skip, TransferKind::Copy, go(), true).await;
        assert_eq!(report.skipped, vec![a.clone()]);
        assert_eq!(fs::read(dest.join("same.txt")).unwrap(), b"from a");
    }

    #[tokio::test]
    async fn copy_into_its_own_folder_makes_a_numbered_copy() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("doc.txt");
        put(&file, b"x");
        let (report, _) = run(
            vec![pair(&file, &file, Resolution::Rename)],
            TransferKind::Copy,
            go(),
            true,
        )
        .await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(fs::read(tmp.path().join("doc (1).txt")).unwrap(), b"x");
        assert_eq!(fs::read(&file).unwrap(), b"x");
    }

    #[tokio::test]
    async fn merge_move_recycles_clashes_and_removes_the_source_only_when_complete() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src/dir");
        put(&src.join("same.txt"), b"new");
        put(&src.join("sub/only-new.txt"), b"only new");
        for i in 0..40 {
            put(&src.join(format!("many/{i}.txt")), &content(i, 300));
        }
        let dst = tmp.path().join("dest/dir");
        put(&dst.join("same.txt"), b"old");
        put(&dst.join("only-old.txt"), b"keep me");
        // A file where the source has a folder.
        put(&dst.join("sub"), b"a file in the way");
        let (report, _) = run(
            vec![pair(&src, &dst, Resolution::Overwrite)],
            TransferKind::Move,
            go(),
            true,
        )
        .await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(fs::read(dst.join("same.txt")).unwrap(), b"new");
        assert_eq!(fs::read(dst.join("only-old.txt")).unwrap(), b"keep me");
        assert_eq!(fs::read(dst.join("sub/only-new.txt")).unwrap(), b"only new");
        assert_eq!(fs::read(dst.join("many/39.txt")).unwrap(), content(39, 300));
        assert!(!src.exists(), "a complete move removes its source");
        assert_eq!(report.completed, vec![(src, dst)]);
    }

    #[tokio::test]
    async fn folder_that_cannot_be_created_fails_its_item_only() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("a");
        put(&a.join("x.txt"), b"x");
        let b = tmp.path().join("b.txt");
        put(&b, b"b");
        let blocker = tmp.path().join("blocker");
        put(&blocker, b"a file, not a folder");
        let dest = tmp.path().join("dest");
        fs::create_dir(&dest).unwrap();
        let pairs = vec![
            // Inside a file: the folder can never be made.
            pair(&a, &blocker.join("a"), Resolution::Rename),
            pair(&b, &dest.join("b.txt"), Resolution::Rename),
        ];
        let (report, _) = run(pairs, TransferKind::Move, go(), true).await;
        assert!(!report.errors.is_empty());
        assert!(a.join("x.txt").exists(), "a failed move keeps its source");
        assert_eq!(fs::read(dest.join("b.txt")).unwrap(), b"b");
        assert_eq!(report.completed, vec![(b, dest.join("b.txt"))]);
    }

    #[tokio::test]
    async fn cancel_before_start_copies_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        sample(&src);
        let cancel = Arc::new(AtomicBool::new(true));
        let dst = tmp.path().join("dst");
        let (report, _) = run(
            vec![pair(&src, &dst, Resolution::Rename)],
            TransferKind::Copy,
            cancel,
            true,
        )
        .await;
        assert!(report.cancelled);
        assert!(report.completed.is_empty());
        assert!(!dst.exists());
    }

    #[tokio::test]
    async fn cancel_midway_leaves_no_partial_file_and_keeps_the_source() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src/dir");
        for i in 0..400u64 {
            put(
                &src.join(format!("d{}/f{i}.bin", i % 9)),
                &content(i, 32 * 1024),
            );
        }
        put(&src.join("huge.bin"), &content(1, 48 << 20));
        let dst = tmp.path().join("dest/dir");
        fs::create_dir_all(&dst).unwrap(); // a merge: moved by copying
        let cancel = go();
        let (tx, rx) = flume::unbounded();
        let task = tokio::spawn(execute_with(
            vec![pair(&src, &dst, Resolution::Overwrite)],
            TransferKind::Move,
            TransferOrigin::Menu,
            1,
            tx,
            cancel.clone(),
            Vec::new(),
            true,
        ));
        let report = loop {
            match rx.recv_async().await.unwrap() {
                BgResult::OpProgress { bytes_done, .. } if bytes_done > 0 => {
                    cancel.store(true, Ordering::Relaxed);
                }
                BgResult::TransferComplete { report, .. } => break report,
                _ => {}
            }
        };
        task.await.unwrap();
        // Whatever made it across is whole.
        for (rel, bytes) in tree(&dst) {
            if let Some(bytes) = bytes {
                assert_eq!(
                    Some(bytes),
                    fs::read(src.join(&rel)).ok(),
                    "{} is partial",
                    rel.display()
                );
            }
        }
        if report.completed.is_empty() {
            assert!(
                src.join("huge.bin").exists(),
                "an unfinished move keeps its source"
            );
            assert_eq!(tree(&src).iter().filter(|(_, b)| b.is_some()).count(), 401);
        } else {
            // The cancel came after the last file: a finished move.
            assert!(!src.exists());
            assert_eq!(tree(&dst).iter().filter(|(_, b)| b.is_some()).count(), 401);
        }
    }

    #[cfg(windows)]
    fn lock(path: &Path) -> fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(path)
            .unwrap()
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_few_locked_files_fail_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        sample(&src);
        let locked: Vec<_> = (0..5)
            .map(|i| {
                let p = src.join(format!("locked{i}.txt"));
                put(&p, b"x");
                lock(&p)
            })
            .collect();
        let dst = tmp.path().join("dst");
        let (report, _) = run(
            vec![pair(&src, &dst, Resolution::Rename)],
            TransferKind::Move,
            go(),
            true,
        )
        .await;
        drop(locked);
        assert_eq!(report.errors.len(), 5, "{:?}", report.errors);
        assert!(report.errors.iter().all(|e| e.kind == OpErrorKind::InUse));
        assert!(report.completed.is_empty());
        assert!(
            src.join("big1.bin").exists(),
            "a partial move keeps its source"
        );
        assert_eq!(
            fs::read(dst.join("f1/big2.bin")).unwrap(),
            content(8, 9 << 20)
        );
        assert!(!dst.join("locked0.txt").exists());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_wall_of_failures_stops_the_transfer() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let total = MAX_FAILURES_IN_A_ROW * 3;
        let locks: Vec<_> = (0..total)
            .map(|i| {
                let p = src.join(format!("l{i:03}.txt"));
                put(&p, b"x");
                lock(&p)
            })
            .collect();
        let dest = tmp.path().join("dest");
        let (report, _) = run(
            vec![pair(&src, &dest, Resolution::Rename)],
            TransferKind::Move,
            go(),
            true,
        )
        .await;
        drop(locks);
        assert!(report
            .errors
            .iter()
            .any(|e| e.kind == OpErrorKind::RepeatedAbort));
        let failures = report
            .errors
            .iter()
            .filter(|e| e.kind == OpErrorKind::InUse)
            .count();
        assert!(failures < total, "did not stop early: {failures}");
        assert!(report.completed.is_empty());
        assert_eq!(
            fs::read_dir(&src).unwrap().count(),
            total,
            "the source is kept"
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn read_only_and_hidden_attributes_come_along() {
        use std::os::windows::fs::MetadataExt;
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let file = src.join("ro.txt");
        put(&file, b"ro");
        let mut perms = fs::metadata(&file).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&file, perms.clone()).unwrap();
        let dst = tmp.path().join("dst");
        let (report, _) = run(
            vec![pair(&src, &dst, Resolution::Rename)],
            TransferKind::Copy,
            go(),
            true,
        )
        .await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        let copied = dst.join("ro.txt");
        assert!(fs::metadata(&copied).unwrap().permissions().readonly());
        assert_eq!(fs::metadata(&copied).unwrap().file_attributes() & 1, 1);
        for p in [&file, &copied] {
            let mut perms = fs::metadata(p).unwrap().permissions();
            #[allow(clippy::permissions_set_readonly_false)] // reason: test cleanup
            perms.set_readonly(false);
            fs::set_permissions(p, perms).unwrap();
        }
    }

    #[tokio::test]
    async fn paths_longer_than_max_path() {
        let tmp = tempfile::tempdir().unwrap();
        let mut deep = tmp.path().join("src");
        while deep.as_os_str().len() < 300 {
            deep = deep.join("a-rather-long-folder-name-0123456789");
        }
        let file = deep.join("leaf.bin");
        put(&file, &content(3, 5000));
        put(
            &deep.join("big.bin"),
            &content(4, NATIVE_SMALL_FILE_MAX as usize + 10),
        );
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        let (report, _) = run(
            vec![pair(&src, &dst, Resolution::Rename)],
            TransferKind::Copy,
            go(),
            true,
        )
        .await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(tree(&dst), tree(&src));
    }

    #[tokio::test]
    async fn items_with_links_go_through_the_regular_engine() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target.txt");
        put(&target, b"through the link");
        let src = tmp.path().join("src");
        put(&src.join("plain.txt"), b"plain");
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&target, src.join("link.txt"));
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&target, src.join("link.txt"));
        if linked.is_err() {
            return; // no symlink privilege on this machine
        }
        let planned = plan(&[(src.clone(), tmp.path().join("x"))]);
        assert_eq!(planned.sequential, [0]);
        assert!(planned.jobs.is_empty() && planned.dirs.is_empty());

        let fast_dst = tmp.path().join("fast");
        let slow_dst = tmp.path().join("slow");
        let (fast, _) = run(
            vec![pair(&src, &fast_dst, Resolution::Rename)],
            TransferKind::Copy,
            go(),
            true,
        )
        .await;
        let (slow, _) = run(
            vec![pair(&src, &slow_dst, Resolution::Rename)],
            TransferKind::Copy,
            go(),
            false,
        )
        .await;
        assert_eq!(fast.errors.len(), slow.errors.len(), "{:?}", fast.errors);
        assert_eq!(tree(&fast_dst), tree(&slow_dst));
        assert_eq!(fast.completed.len(), slow.completed.len());
    }

    #[test]
    fn copy_one_checks_and_cleans_up() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("s.bin");
        put(&src, &content(9, 12 << 20));
        let dst = tmp.path().join("d.bin");
        let mut seen = Vec::new();
        copy_one(&src, &dst, &AtomicBool::new(false), &mut |n| seen.push(n)).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), fs::read(&src).unwrap());
        assert_eq!(seen.last(), Some(&(12 << 20)));
        assert!(seen.windows(2).all(|w| w[0] <= w[1] || w[1] == 0));

        // Cancelled: nothing left behind.
        let cancelled = tmp.path().join("c.bin");
        let err = copy_one(&src, &cancelled, &AtomicBool::new(true), &mut |_| {}).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::Interrupted);
        assert!(!cancelled.exists());

        // A missing source: an error, no empty file.
        let none = tmp.path().join("none.bin");
        assert!(copy_one(
            &tmp.path().join("missing"),
            &none,
            &AtomicBool::new(false),
            &mut |_| {}
        )
        .is_err());
        assert!(!none.exists());

        // Into a folder that does not exist.
        assert!(copy_one(
            &src,
            &tmp.path().join("no/such/dir/x"),
            &AtomicBool::new(false),
            &mut |_| {}
        )
        .is_err());
    }

    #[test]
    fn chunked_copy_matches_and_stops_on_cancel() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("s.bin");
        put(&src, &content(5, 3 * super::super::CHUNK_SIZE + 17));
        let dst = tmp.path().join("d.bin");
        copy_chunked(&src, &dst, &AtomicBool::new(false), &mut |_| {}).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), fs::read(&src).unwrap());
        let stop = AtomicBool::new(false);
        let mut calls = 0;
        let err = copy_chunked(&src, &tmp.path().join("e.bin"), &stop, &mut |_| {
            calls += 1;
            stop.store(true, Ordering::Relaxed);
        })
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::Interrupted);
        assert_eq!(calls, 1);
    }
}
