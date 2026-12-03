//! The Git panel's GitKraken-style extras: staging single hunks or lines,
//! blame, comparing two refs, and undoing the last action.

use super::{parse, read, GitError, Result};
use atlas_model::git::{BlameLine, CommitFile, GitAction, RepoOperation, ResetMode};
use std::path::Path;

// ---------------------------------------------------------------------------
// Hunks and lines
// ---------------------------------------------------------------------------

/// Can single hunks or lines of `diff` (`git diff` of one file) be applied on
/// their own? Not for new, deleted, renamed, binary or cut-off diffs.
pub fn can_split(diff: &str) -> bool {
    if diff.ends_with("\n…\n") {
        return false;
    }
    const WHOLE_FILE: [&str; 8] = [
        "new file",
        "deleted file",
        "rename ",
        "copy ",
        "similarity",
        "dissimilarity",
        "Binary files",
        "GIT binary patch",
    ];
    let mut files = 0;
    let mut hunks = 0;
    for line in diff.split('\n') {
        if line.starts_with("diff --git") || line.starts_with("diff --cc") {
            files += 1;
            if line.starts_with("diff --cc") {
                return false;
            }
        } else if line.starts_with("@@") {
            hunks += 1;
        } else if hunks == 0 && WHOLE_FILE.iter().any(|w| line.starts_with(w)) {
            return false;
        }
    }
    files == 1 && hunks > 0
}

/// `-a,b +c,d` of a hunk header: the two start lines.
fn hunk_starts(header: &str) -> Option<(u32, u32)> {
    let body = header.strip_prefix("@@ -")?;
    let (old, rest) = body.split_once(" +")?;
    let new = rest.split(' ').next()?;
    let start = |range: &str| range.split(',').next()?.parse().ok();
    Some((start(old)?, start(new)?))
}

/// A patch holding only the selected `+` / `-` lines of `diff` (`selected`
/// gets indexes into `diff.split('\n')`). `reverse`: the patch is applied
/// with `--reverse` (unstaging, discarding), so the lines left out keep the
/// new side as it is; otherwise they keep the old side. Lines stay byte for
/// byte, carriage returns included. `None` when nothing is selected.
pub fn partial_patch(
    diff: &str,
    selected: &dyn Fn(usize) -> bool,
    reverse: bool,
) -> Option<String> {
    let lines: Vec<&str> = diff.split('\n').collect();
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    // File header, without mode changes: only the content is applied.
    while i < lines.len() && !lines[i].starts_with("@@") {
        let line = lines[i];
        if !line.is_empty() && !line.starts_with("old mode") && !line.starts_with("new mode") {
            out.push(line.to_owned());
        }
        i += 1;
    }
    let mut changed = false;
    while i < lines.len() {
        let header = lines[i];
        let (old_start, new_start) = hunk_starts(header)?;
        let section = header
            .splitn(2, " @@")
            .nth(1)
            .map(|rest| rest.trim_start_matches('@'))
            .unwrap_or("");
        i += 1;
        let mut body: Vec<String> = Vec::new();
        let (mut old_count, mut new_count) = (0u32, 0u32);
        let mut hunk_changed = false;
        // Whether the source line before a "\ No newline" marker was kept.
        let mut last_kept = false;
        while i < lines.len() && !lines[i].starts_with("@@") && !lines[i].starts_with("diff --") {
            let line = lines[i];
            let picked = selected(i);
            i += 1;
            let (kept, as_context) = match line.as_bytes().first() {
                Some(b' ') => (true, false),
                Some(b'+') if picked => (true, false),
                Some(b'-') if picked => (true, false),
                Some(b'+') => (reverse, true),
                Some(b'-') => (!reverse, true),
                Some(b'\\') => {
                    if last_kept {
                        body.push(line.to_owned());
                    }
                    continue;
                }
                _ => continue, // the empty piece after the final newline
            };
            last_kept = kept;
            if !kept {
                continue;
            }
            let text = if as_context {
                format!(" {}", &line[1..])
            } else {
                line.to_owned()
            };
            match text.as_bytes()[0] {
                b'+' => {
                    new_count += 1;
                    hunk_changed = true;
                }
                b'-' => {
                    old_count += 1;
                    hunk_changed = true;
                }
                _ => {
                    old_count += 1;
                    new_count += 1;
                }
            }
            body.push(text);
        }
        if hunk_changed {
            changed = true;
            out.push(format!(
                "@@ -{old_start},{old_count} +{new_start},{new_count} @@{section}"
            ));
            out.extend(body);
        }
    }
    changed.then(|| {
        let mut patch = out.join("\n");
        patch.push('\n');
        patch
    })
}

// ---------------------------------------------------------------------------
// Blame
// ---------------------------------------------------------------------------

/// Who last changed each line of `path`, in the working tree or at `rev`.
pub fn blame(root: &Path, path: &str, rev: Option<&str>) -> Result<Vec<BlameLine>> {
    let mut args = vec!["blame", "--line-porcelain"];
    args.extend(rev);
    args.extend(["--", path]);
    Ok(parse_blame(&read(root, &args)?))
}

fn is_commit_line(line: &str) -> bool {
    line.len() > 41
        && line.as_bytes()[40] == b' '
        && line[..40].bytes().all(|b| b.is_ascii_hexdigit())
}

pub(crate) fn parse_blame(output: &str) -> Vec<BlameLine> {
    let mut out = Vec::new();
    let mut current: Option<BlameLine> = None;
    for line in output.split('\n') {
        if let Some(text) = line.strip_prefix('\t') {
            if let Some(mut entry) = current.take() {
                entry.text = text.trim_end_matches('\r').replace('\t', "    ");
                out.push(entry);
            }
        } else if is_commit_line(line) {
            let mut fields = line.split(' ');
            let id = fields.next().unwrap_or_default().to_owned();
            let number = fields.nth(1).and_then(|n| n.parse().ok()).unwrap_or(0);
            current = Some(BlameLine {
                id,
                author: String::new(),
                time: 0,
                summary: String::new(),
                file: String::new(),
                line: number,
                text: String::new(),
            });
        } else if let Some(entry) = current.as_mut() {
            if let Some(author) = line.strip_prefix("author ") {
                entry.author = author.to_owned();
            } else if let Some(time) = line.strip_prefix("author-time ") {
                entry.time = time.trim().parse().unwrap_or(0);
            } else if let Some(summary) = line.strip_prefix("summary ") {
                entry.summary = summary.to_owned();
            } else if let Some(file) = line.strip_prefix("filename ") {
                entry.file = file.to_owned();
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Compare
// ---------------------------------------------------------------------------

/// `base..target`, or `base...target` (since they diverged) with `merge_base`.
pub fn range(base: &str, target: &str, merge_base: bool) -> String {
    format!("{base}{}{target}", if merge_base { "..." } else { ".." })
}

/// Files that differ between two refs.
pub fn compare_files(
    root: &Path,
    base: &str,
    target: &str,
    merge_base: bool,
) -> Result<Vec<CommitFile>> {
    let range = range(base, target, merge_base);
    let output = read(
        root,
        &[
            "diff",
            "--no-ext-diff",
            "--name-status",
            "-z",
            "-M",
            &range,
            "--",
        ],
    )?;
    Ok(parse::commit_files(&output))
}

/// Commits only in `base`, and only in `target`.
pub fn ahead_behind(root: &Path, base: &str, target: &str) -> Result<(u32, u32)> {
    let range = format!("{base}...{target}");
    let output = read(root, &["rev-list", "--left-right", "--count", &range, "--"])?;
    let mut counts = output.split_whitespace().map(|n| n.parse().unwrap_or(0));
    Ok((counts.next().unwrap_or(0), counts.next().unwrap_or(0)))
}

// ---------------------------------------------------------------------------
// Undo
// ---------------------------------------------------------------------------

/// Where HEAD is: the commit, and the branch unless detached.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HeadState {
    pub id: Option<String>,
    pub branch: Option<String>,
}

pub fn head_state(root: &Path) -> HeadState {
    let id = read(root, &["rev-parse", "-q", "--verify", "HEAD"])
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let branch = read(root, &["symbolic-ref", "-q", "--short", "HEAD"])
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    HeadState { id, branch }
}

/// How to take an action back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Undo {
    pub action: GitAction,
    /// HEAD must still be here, or the repository moved on and nothing is undone.
    pub expect_head: Option<String>,
}

/// The undo of `action`, which just succeeded and moved HEAD from `before` to
/// `after`. `deleted` is what a deleted branch or tag pointed at, and a tag's
/// message. Network actions, discards and hard resets have none.
pub fn undo_for(
    action: &GitAction,
    before: &HeadState,
    after: &HeadState,
    deleted: Option<(&str, &str)>,
) -> Option<Undo> {
    let moved = before.id != after.id;
    let at_after = |action: GitAction| Undo {
        action,
        expect_head: after.id.clone(),
    };
    let anywhere = |action: GitAction| Undo {
        action,
        expect_head: None,
    };
    let back = || match (&before.branch, &before.id) {
        (Some(branch), _) => Some(GitAction::Switch(branch.clone())),
        (None, Some(id)) => Some(GitAction::Detach(id.clone())),
        _ => None,
    };
    match action {
        GitAction::Commit { .. } if moved => before.id.clone().map(|id| {
            at_after(GitAction::Reset {
                target: id,
                mode: ResetMode::Soft,
            })
        }),
        GitAction::Switch(_)
        | GitAction::Detach(_)
        | GitAction::Track(_)
        | GitAction::CreateBranch { switch: true, .. }
            if before != after =>
        {
            back().map(at_after)
        }
        GitAction::Merge { .. }
        | GitAction::Rebase(_)
        | GitAction::CherryPick(_)
        | GitAction::Revert(_)
        | GitAction::Pull(_)
        // Before a continued rebase or sequence HEAD sat halfway: only a
        // concluded merge goes back to a sensible place.
        | GitAction::Continue(RepoOperation::Merge) if moved => before.id.clone().map(|id| {
            at_after(GitAction::Reset {
                target: id,
                mode: ResetMode::Keep,
            })
        }),
        GitAction::Reset {
            mode: mode @ (ResetMode::Soft | ResetMode::Mixed),
            ..
        } if moved => before.id.clone().map(|id| {
            at_after(GitAction::Reset {
                target: id,
                mode: *mode,
            })
        }),
        GitAction::CreateBranch {
            name,
            switch: false,
            ..
        } => Some(anywhere(GitAction::DeleteBranch {
            name: name.clone(),
            force: false,
        })),
        GitAction::DeleteBranch { name, .. } => deleted.map(|(target, _)| {
            anywhere(GitAction::CreateBranch {
                name: name.clone(),
                start: Some(target.to_owned()),
                switch: false,
            })
        }),
        GitAction::RenameBranch { from, to } => Some(anywhere(GitAction::RenameBranch {
            from: to.clone(),
            to: from.clone(),
        })),
        GitAction::CreateTag { name, .. } => Some(anywhere(GitAction::DeleteTag(name.clone()))),
        GitAction::DeleteTag(name) => deleted.map(|(target, message)| {
            anywhere(GitAction::CreateTag {
                name: name.clone(),
                target: Some(target.to_owned()),
                message: message.to_owned(),
            })
        }),
        GitAction::StashSave { .. } => Some(anywhere(GitAction::StashPop(0))),
        _ => None,
    }
}

/// Run `undo`, unless HEAD moved since the action it takes back.
pub fn run_undo(
    root: &Path,
    undo: &Undo,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<String> {
    if let Some(expect) = &undo.expect_head {
        if head_state(root).id.as_deref() != Some(expect.as_str()) {
            return Err(GitError::Moved);
        }
    }
    super::run(root, &undo.action, cancel)
}

#[cfg(test)]
mod tests {
    use super::super::{diff, git_binary, run, run_with, DiffTarget};
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicBool;

    static NEVER: AtomicBool = AtomicBool::new(false);

    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A fresh repository with one commit of `files`, or `None` without git.
    fn scratch(name: &str, files: &[(&str, &str)]) -> Option<Scratch> {
        git_binary()?;
        let root = std::env::temp_dir().join(format!("atlas-git-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let never = AtomicBool::new(false);
        run(&root, &GitAction::Init, &never).unwrap();
        for (key, value) in [
            ("user.name", "Atlas Test"),
            ("user.email", "atlas@example.com"),
            ("commit.gpgsign", "false"),
            ("core.autocrlf", "false"),
        ] {
            git(&root, &["config", key, value]);
        }
        git(&root, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        for (path, text) in files {
            std::fs::write(root.join(path), text).unwrap();
        }
        commit_all(&root, "first");
        Some(Scratch(root))
    }

    fn git(root: &Path, args: &[&str]) -> String {
        run_with(root, args, false, None, &[], None).unwrap()
    }

    fn commit_all(root: &Path, message: &str) {
        let never = AtomicBool::new(false);
        run(root, &GitAction::StageAll, &never).unwrap();
        run(
            root,
            &GitAction::Commit {
                message: message.into(),
                amend: false,
            },
            &never,
        )
        .unwrap();
    }

    fn numbered(count: usize) -> String {
        (1..=count).map(|n| format!("line {n}\n")).collect()
    }

    /// Indexes of the diff lines that start with `prefix` and contain `text`.
    fn find(diff: &str, prefix: char, text: &str) -> Vec<usize> {
        diff.split('\n')
            .enumerate()
            .filter(|(_, l)| {
                l.starts_with(prefix)
                    && !l.starts_with("+++")
                    && !l.starts_with("---")
                    && l.contains(text)
            })
            .map(|(i, _)| i)
            .collect()
    }

    fn apply(root: &Path, patch: String, cached: bool, reverse: bool) {
        run(
            root,
            &GitAction::ApplyPatch {
                patch,
                cached,
                reverse,
            },
            &NEVER,
        )
        .unwrap();
    }

    #[test]
    fn whole_file_diffs_cannot_be_split() {
        let one = "diff --git a/a b/a\nindex 1..2 100644\n--- a/a\n+++ b/a\n@@ -1 +1 @@\n-x\n+y\n";
        assert!(can_split(one));
        assert!(!can_split(&one.replace(
            "index 1..2 100644",
            "new file mode 100644\nindex 0..2"
        )));
        assert!(!can_split(
            "diff --git a/a b/a\nBinary files a/a and b/a differ\n"
        ));
        assert!(!can_split(&format!("{one}{one}")), "two files");
        assert!(!can_split(&format!("{one}\n…\n")), "cut off");
        assert!(!can_split(""));
        assert!(can_split(&one.replace(
            "index 1..2 100644",
            "old mode 100644\nnew mode 100755\nindex 1..2"
        )));
    }

    #[test]
    fn partial_patches_keep_the_right_side_of_what_is_left_out() {
        let diff = "diff --git a/f b/f\nold mode 100644\nnew mode 100755\n--- a/f\n+++ b/f\n@@ -1,3 +1,3 @@ fn x\n a\n-b\n-c\n+B\n+C\n d\n";
        let lines: Vec<&str> = diff.split('\n').collect();
        let at = |s: &str| lines.iter().position(|l| *l == s).unwrap();
        let (b, cc, big_b) = (at("-b"), at("-c"), at("+B"));
        // Stage "-b" and "+B" only: "-c" stays (as context), "+C" goes.
        let patch = partial_patch(diff, &|i| i == b || i == big_b, false).unwrap();
        assert_eq!(
            patch,
            "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1,4 +1,4 @@ fn x\n a\n-b\n c\n+B\n d\n"
        );
        // Reverse (unstage / discard): "+C" stays as context, "-c" goes.
        let patch = partial_patch(diff, &|i| i == cc, true).unwrap();
        assert_eq!(
            patch,
            "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1,5 +1,4 @@ fn x\n a\n-c\n B\n C\n d\n"
        );
        assert_eq!(partial_patch(diff, &|_| false, false), None);
    }

    #[test]
    fn no_newline_markers_follow_their_line() {
        let diff = "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1,2 +1,2 @@\n a\n-b\n\\ No newline at end of file\n+c\n\\ No newline at end of file\n";
        let lines: Vec<&str> = diff.split('\n').collect();
        let plus = lines.iter().position(|l| *l == "+c").unwrap();
        let patch = partial_patch(diff, &|i| i == plus, false).unwrap();
        // "-b" turned into context keeps its marker; "+c" keeps its own.
        assert!(
            patch.ends_with(
                " a\n b\n\\ No newline at end of file\n+c\n\\ No newline at end of file\n"
            ),
            "{patch}"
        );
        let minus = lines.iter().position(|l| *l == "-b").unwrap();
        let patch = partial_patch(diff, &|i| i == minus, false).unwrap();
        assert!(
            patch.ends_with(" a\n-b\n\\ No newline at end of file\n"),
            "{patch}"
        );
    }

    #[test]
    fn stage_one_hunk_then_one_line_then_unstage_and_discard() {
        let Some(repo) = scratch("hunks", &[("f.txt", &numbered(40))]) else {
            return;
        };
        let root = &repo.0;
        let edited = numbered(40)
            .replace("line 2\n", "line two\n")
            .replace("line 30\n", "line thirty\nextra\n");
        std::fs::write(root.join("f.txt"), &edited).unwrap();
        let unstaged = diff(root, &DiffTarget::Unstaged("f.txt".into())).unwrap();
        assert!(can_split(&unstaged));
        assert_eq!(unstaged.matches("\n@@").count(), 2, "{unstaged}");

        // The second hunk only.
        let second = unstaged
            .split('\n')
            .position(|l| l.starts_with("@@ -27"))
            .unwrap();
        let patch = partial_patch(&unstaged, &|i| i > second, false).unwrap();
        apply(root, patch, true, false);
        let staged = diff(root, &DiffTarget::Staged("f.txt".into())).unwrap();
        assert!(staged.contains("+line thirty") && staged.contains("+extra"));
        assert!(!staged.contains("line two"));

        // Then the single "+line two" line of what is left (its "-line 2" stays).
        let unstaged = diff(root, &DiffTarget::Unstaged("f.txt".into())).unwrap();
        let plus = find(&unstaged, '+', "line two");
        let patch = partial_patch(&unstaged, &|i| plus.contains(&i), false).unwrap();
        apply(root, patch, true, false);
        let index = git(root, &["show", ":f.txt"]);
        assert!(index.contains("line 2\nline two\nline 3\n"), "{index}");

        // Unstage "+extra" only.
        let staged = diff(root, &DiffTarget::Staged("f.txt".into())).unwrap();
        let extra = find(&staged, '+', "extra");
        apply(
            root,
            partial_patch(&staged, &|i| extra.contains(&i), true).unwrap(),
            true,
            true,
        );
        let index = git(root, &["show", ":f.txt"]);
        assert!(index.contains("line thirty\nline 31\n"), "{index}");
        assert!(!index.contains("extra"));

        // Discard "+extra" from the working tree: the rest of the edits stay.
        let unstaged = diff(root, &DiffTarget::Unstaged("f.txt".into())).unwrap();
        let extra = find(&unstaged, '+', "extra");
        apply(
            root,
            partial_patch(&unstaged, &|i| extra.contains(&i), true).unwrap(),
            false,
            true,
        );
        let file = std::fs::read_to_string(root.join("f.txt")).unwrap();
        assert_eq!(file, edited.replace("extra\n", ""));
    }

    #[test]
    fn lines_with_crlf_and_no_final_newline_apply_cleanly() {
        let Some(repo) = scratch("crlf", &[("w.txt", "a\r\nb\r\nc\r\nd")]) else {
            return;
        };
        let root = &repo.0;
        std::fs::write(root.join("w.txt"), "a\r\nB\r\nc\r\nD").unwrap();
        let unstaged = diff(root, &DiffTarget::Unstaged("w.txt".into())).unwrap();
        let last = find(&unstaged, '+', "D");
        let gone = find(&unstaged, '-', "d");
        let patch = partial_patch(
            &unstaged,
            &|i| last.contains(&i) || gone.contains(&i),
            false,
        )
        .unwrap();
        apply(root, patch, true, false);
        let index = git(root, &["show", ":w.txt"]);
        assert_eq!(index, "a\r\nb\r\nc\r\nD");
    }

    #[test]
    fn blame_names_every_line() {
        let Some(repo) = scratch("blame", &[("b.txt", "one\ntwo\n")]) else {
            return;
        };
        let root = &repo.0;
        std::fs::write(root.join("b.txt"), "one\nTWO\tTAB\nthree\n").unwrap();
        commit_all(root, "second");
        std::fs::write(root.join("b.txt"), "one\nTWO\tTAB\nthree\nfour\n").unwrap();
        let lines = blame(root, "b.txt", None).unwrap();
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0].summary, "first");
        assert_eq!(lines[1].summary, "second");
        assert_eq!(lines[1].text, "TWO    TAB");
        assert_eq!(lines[1].author, "Atlas Test");
        assert!(lines[1].time > 0);
        assert_eq!(
            lines.iter().map(|l| l.line).collect::<Vec<_>>(),
            [1, 2, 3, 4]
        );
        assert!(lines[3].uncommitted() && !lines[0].uncommitted());
        let old = blame(root, "b.txt", Some("HEAD~1")).unwrap();
        assert_eq!(
            old.iter().map(|l| l.text.as_str()).collect::<Vec<_>>(),
            ["one", "two"]
        );
        assert!(blame(root, "missing.txt", None).is_err());
    }

    #[test]
    fn compare_two_branches() {
        let Some(repo) = scratch("compare", &[("a.txt", "a\n"), ("keep.txt", "k\n")]) else {
            return;
        };
        let root = &repo.0;
        git(root, &["switch", "-q", "-c", "topic"]);
        std::fs::write(root.join("a.txt"), "a2\n").unwrap();
        std::fs::write(root.join("new.txt"), "n\n").unwrap();
        commit_all(root, "topic work");
        git(root, &["switch", "-q", "main"]);
        std::fs::write(root.join("main.txt"), "m\n").unwrap();
        commit_all(root, "main work");

        assert_eq!(ahead_behind(root, "main", "topic").unwrap(), (1, 1));
        // Since they diverged: only topic's files.
        let files = compare_files(root, "main", "topic", true).unwrap();
        let mut names: Vec<_> = files.iter().map(|f| f.path.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, ["a.txt", "new.txt"]);
        // Tree against tree: main's file shows as deleted too.
        let files = compare_files(root, "main", "topic", false).unwrap();
        assert_eq!(files.len(), 3);
        let text = diff(
            root,
            &DiffTarget::Compare {
                base: "main".into(),
                target: "topic".into(),
                path: Some("a.txt".into()),
                merge_base: true,
            },
        )
        .unwrap();
        assert!(text.contains("-a\n+a2"), "{text}");
        assert!(!text.contains("new.txt"));
    }

    /// Runs `action` as the panel does and returns its undo.
    fn act(root: &Path, action: GitAction, deleted: Option<(&str, &str)>) -> Option<Undo> {
        let before = head_state(root);
        run(root, &action, &NEVER).unwrap();
        undo_for(&action, &before, &head_state(root), deleted)
    }

    #[test]
    fn undo_commit_amend_switch_merge_and_refs() {
        let Some(repo) = scratch("undo", &[("a.txt", "a\n")]) else {
            return;
        };
        let root = &repo.0;
        let first = head_state(root).id.unwrap();

        // Commit: back to the parent, the change staged again.
        std::fs::write(root.join("a.txt"), "a2\n").unwrap();
        run(root, &GitAction::StageAll, &NEVER).unwrap();
        let undo = act(
            root,
            GitAction::Commit {
                message: "two".into(),
                amend: false,
            },
            None,
        )
        .unwrap();
        run_undo(root, &undo, &NEVER).unwrap();
        assert_eq!(head_state(root).id.as_deref(), Some(first.as_str()));
        assert!(git(root, &["diff", "--cached", "--name-only"]).contains("a.txt"));

        // Amend: the commit before the amend comes back.
        run(
            root,
            &GitAction::Commit {
                message: "two".into(),
                amend: false,
            },
            &NEVER,
        )
        .unwrap();
        let two = head_state(root).id.unwrap();
        let undo = act(
            root,
            GitAction::Commit {
                message: "two, better".into(),
                amend: true,
            },
            None,
        )
        .unwrap();
        run_undo(root, &undo, &NEVER).unwrap();
        assert_eq!(head_state(root).id.as_deref(), Some(two.as_str()));

        // Switching branches.
        let undo = act(
            root,
            GitAction::CreateBranch {
                name: "side".into(),
                start: None,
                switch: true,
            },
            None,
        )
        .unwrap();
        assert_eq!(head_state(root).branch.as_deref(), Some("side"));
        run_undo(root, &undo, &NEVER).unwrap();
        assert_eq!(head_state(root).branch.as_deref(), Some("main"));

        // A merge, with a local edit that must survive the undo.
        git(root, &["switch", "-q", "side"]);
        std::fs::write(root.join("side.txt"), "s\n").unwrap();
        commit_all(root, "side work");
        git(root, &["switch", "-q", "main"]);
        std::fs::write(root.join("a.txt"), "local edit\n").unwrap();
        let undo = act(
            root,
            GitAction::Merge {
                name: "side".into(),
                no_ff: true,
            },
            None,
        )
        .unwrap();
        assert!(root.join("side.txt").exists());
        run_undo(root, &undo, &NEVER).unwrap();
        assert_eq!(head_state(root).id.as_deref(), Some(two.as_str()));
        assert!(!root.join("side.txt").exists());
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "local edit\n"
        );

        // A branch deleted and brought back where it was.
        let side = git(root, &["rev-parse", "side"]).trim().to_owned();
        let undo = act(
            root,
            GitAction::DeleteBranch {
                name: "side".into(),
                force: true,
            },
            Some((&side, "")),
        )
        .unwrap();
        run_undo(root, &undo, &NEVER).unwrap();
        assert_eq!(git(root, &["rev-parse", "side"]).trim(), side);

        // A tag with its message.
        run(
            root,
            &GitAction::CreateTag {
                name: "v1".into(),
                target: None,
                message: "first release".into(),
            },
            &NEVER,
        )
        .unwrap();
        let undo = act(
            root,
            GitAction::DeleteTag("v1".into()),
            Some((&two, "first release")),
        )
        .unwrap();
        run_undo(root, &undo, &NEVER).unwrap();
        assert!(git(root, &["tag", "-n1"]).contains("first release"));

        // The repository moved on: nothing is undone.
        std::fs::write(root.join("b.txt"), "b\n").unwrap();
        run(root, &GitAction::StageAll, &NEVER).unwrap();
        let undo = act(
            root,
            GitAction::Commit {
                message: "b".into(),
                amend: false,
            },
            None,
        )
        .unwrap();
        commit_all_extra(root);
        let moved = head_state(root).id;
        assert!(matches!(
            run_undo(root, &undo, &NEVER),
            Err(GitError::Moved)
        ));
        assert_eq!(head_state(root).id, moved);
    }

    fn commit_all_extra(root: &Path) {
        std::fs::write(root.join("c.txt"), "c\n").unwrap();
        commit_all(root, "outside the panel");
    }

    #[test]
    fn actions_without_an_undo() {
        let before = HeadState {
            id: Some("a".into()),
            branch: Some("main".into()),
        };
        let same = before.clone();
        let none = |action: GitAction| undo_for(&action, &before, &same, None);
        assert_eq!(
            none(GitAction::Push {
                remote: None,
                branch: None,
                set_upstream: false,
                force_with_lease: false
            }),
            None
        );
        assert_eq!(
            none(GitAction::Reset {
                target: "x".into(),
                mode: ResetMode::Hard
            }),
            None
        );
        assert_eq!(
            none(GitAction::Discard {
                tracked: vec!["x".into()],
                untracked: Vec::new()
            }),
            None
        );
        assert_eq!(none(GitAction::StageAll), None);
        // Nothing moved: a commit that changed nothing has nothing to undo.
        assert_eq!(
            none(GitAction::Commit {
                message: "x".into(),
                amend: false
            }),
            None
        );
        assert_eq!(
            none(GitAction::DeleteBranch {
                name: "x".into(),
                force: false
            }),
            None,
            "needs where it pointed"
        );
        let first_commit = undo_for(
            &GitAction::Commit {
                message: "x".into(),
                amend: false,
            },
            &HeadState::default(),
            &before,
            None,
        );
        assert_eq!(
            first_commit, None,
            "a first commit has no parent to go back to"
        );
    }

    #[test]
    fn blame_parser_handles_porcelain() {
        let id = "a".repeat(40);
        let zero = "0".repeat(40);
        let text = format!(
            "{id} 1 1 2\nauthor Ann\nauthor-time 100\nsummary Start\nfilename f\n\tfirst\r\n{id} 2 2\nauthor Ann\nauthor-time 100\nsummary Start\nfilename f\n\tsecond\n{zero} 3 3 1\nauthor Not Committed Yet\nauthor-time 200\nsummary Version of f from f\nfilename f\n\t\n"
        );
        let lines = parse_blame(&text);
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0].text, "first");
        assert_eq!(lines[1].line, 2);
        assert_eq!(lines[1].file, "f");
        assert!(lines[2].uncommitted());
        assert_eq!(lines[2].text, "");
    }
}
