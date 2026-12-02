//! Commands typed into the location bar, as Explorer's address bar takes them:
//! `cmd`, `wt`, `powershell -NoExit`, `code .`, `"C:\Tools\a b\x.exe" /s`.
//!
//! The text is a place first; only when no place of that name exists is it read
//! as a program, looked for the way the Run box looks (system folders, `PATH`,
//! the app execution aliases, then `App Paths`) and started in the open folder.
//! The open folder itself is never searched for a bare name: a `cmd.exe`
//! planted in a downloaded folder must not run because "cmd" was typed.
//!
//! Ported from rustyfiles (MIT, `rf-core/src/addrcmd.rs`, `rf-win/src/runcmd.rs`).
// reason: RegGetValueW / ShellExecuteExW / CoInitializeEx FFI, each with a SAFETY note.
#![allow(unsafe_code)]

use std::path::{Path, PathBuf};

/// Extensions a typed program name is completed with. Fixed on purpose (not
/// `PATHEXT`): `.vbs` / `.js` are not started from a typo.
const EXEC_EXTS: [&str; 4] = ["com", "exe", "bat", "cmd"];

/// A program and the arguments that follow it, both as typed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandLine {
    pub program: String,
    pub args: String,
}

/// A program that was found, and the arguments to give it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub exe: PathBuf,
    pub args: String,
}

/// `https://x`, `ftp://x`: never a program.
pub fn looks_like_url(t: &str) -> bool {
    let first = t.split_whitespace().next().unwrap_or("");
    let Some(i) = first.find("://") else {
        return false;
    };
    let scheme = &first[..i];
    scheme.len() >= 2
        && scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// Splits typed text into the program and its arguments. A quoted first part is
/// the program; otherwise the first word is. An unquoted full path (`C:\...`)
/// may contain spaces, as CreateProcess allows: the readings that stop at each
/// later space follow. Arguments are kept exactly as typed.
pub fn split_command(text: &str) -> Vec<CommandLine> {
    let t = text.trim();
    if t.is_empty() {
        return Vec::new();
    }
    if let Some(rest) = t.strip_prefix('"') {
        let (program, args) = match rest.find('"') {
            Some(i) => (&rest[..i], rest[i + 1..].trim_start()),
            None => (rest, ""),
        };
        let program = program.trim();
        return if program.is_empty() {
            Vec::new()
        } else {
            vec![CommandLine {
                program: program.to_string(),
                args: args.to_string(),
            }]
        };
    }
    let mut out = Vec::new();
    let mut push = |end: usize| {
        out.push(CommandLine {
            program: t[..end].to_string(),
            args: t[end..].trim_start().to_string(),
        });
    };
    let first_end = t.find(char::is_whitespace).unwrap_or(t.len());
    push(first_end);
    if is_drive_path(&t[..first_end]) {
        let mut at = first_end;
        while let Some(off) = t[at..].find(char::is_whitespace) {
            let sp = at + off;
            let next = t[sp..]
                .find(|c: char| !c.is_whitespace())
                .map_or(t.len(), |n| sp + n);
            if next >= t.len() {
                break;
            }
            let end = t[next..]
                .find(char::is_whitespace)
                .map_or(t.len(), |n| next + n);
            if end > first_end {
                push(end);
            }
            at = next;
        }
    }
    out.dedup();
    out
}

fn is_drive_path(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
}

fn has_dir_part(program: &str) -> bool {
    program.contains(['\\', '/', ':'])
}

fn is_absolute(program: &str) -> bool {
    is_drive_path(program) || program.starts_with("\\\\")
}

/// `git` -> `git.com`, `git.exe`, ...; a name that already ends in an
/// executable extension is tried as typed.
fn candidate_names(program: &str) -> Vec<String> {
    let name = program.rsplit(['\\', '/']).next().unwrap_or(program);
    let ext = name.rfind('.').map(|i| name[i + 1..].to_ascii_lowercase());
    if ext.as_deref().is_some_and(|e| EXEC_EXTS.contains(&e)) {
        return vec![program.to_string()];
    }
    EXEC_EXTS.iter().map(|e| format!("{program}.{e}")).collect()
}

/// The `App Paths` key name: `wt` -> `wt.exe`.
fn app_paths_name(program: &str) -> String {
    if program.to_ascii_lowercase().ends_with(".exe") {
        program.to_string()
    } else {
        format!("{program}.exe")
    }
}

/// `%NAME%` replaced by `lookup(NAME)`; an unknown name stays as typed.
pub fn expand_vars(s: &str, lookup: &dyn Fn(&str) -> Option<String>) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        match after.find('%') {
            Some(end) => {
                let name = &after[..end];
                match lookup(name).filter(|_| !name.is_empty()) {
                    Some(v) => out.push_str(&v),
                    None => {
                        out.push('%');
                        out.push_str(name);
                        out.push('%');
                    }
                }
                rest = &after[end + 1..];
            }
            None => {
                out.push_str(&rest[start..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

fn env_lookup(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// App execution aliases (`wt.exe` in `WindowsApps`) are reparse points that
/// `metadata` refuses to follow, so the link itself is looked at.
fn is_program_file(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| !m.is_dir())
}

/// System32, the Windows folder, `PATH`, the app execution aliases. Network
/// `PATH` entries are skipped: probing them from a keystroke would log on to
/// the server.
fn search_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut add = |d: PathBuf| {
        let s = d.to_string_lossy();
        let key = s.trim_end_matches(['\\', '/']).to_ascii_lowercase();
        if !s.is_empty()
            && !s.starts_with("\\\\")
            && !s.starts_with("//")
            && !dirs.iter().any(|x| {
                x.to_string_lossy()
                    .trim_end_matches(['\\', '/'])
                    .to_ascii_lowercase()
                    == key
            })
        {
            dirs.push(d);
        }
    };
    if let Some(root) = std::env::var_os("SystemRoot").map(PathBuf::from) {
        add(root.join("System32"));
        add(root);
    }
    if let Some(path) = std::env::var_os("PATH") {
        for d in std::env::split_paths(&path) {
            let s = d.to_string_lossy().trim_matches('"').to_string();
            add(PathBuf::from(expand_vars(&s, &env_lookup)));
        }
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
        add(local.join(r"Microsoft\WindowsApps"));
    }
    dirs
}

/// The program of the first reading of `text` that names one, or `None` when
/// the text is a URL or no reading names a program. `work_dir` is where a
/// relative program with a folder part (`tools\x.exe`) is taken from. Reads
/// the disk and the registry: call it off the UI thread or cache the answer.
pub fn find(text: &str, work_dir: &Path) -> Option<Found> {
    if looks_like_url(text.trim()) {
        return None;
    }
    find_with(
        &split_command(text),
        work_dir,
        &search_dirs(),
        &app_paths_lookup,
        &is_program_file,
    )
}

/// [`find`] with the world passed in.
pub fn find_with(
    readings: &[CommandLine],
    work_dir: &Path,
    dirs: &[PathBuf],
    app_paths: &dyn Fn(&str) -> Option<PathBuf>,
    is_file: &dyn Fn(&Path) -> bool,
) -> Option<Found> {
    for r in readings {
        let program = expand_vars(r.program.trim(), &env_lookup);
        if program.is_empty() || program.starts_with("\\\\") {
            continue;
        }
        let hit = if has_dir_part(&program) {
            let base = if is_absolute(&program) {
                PathBuf::from(&program)
            } else {
                work_dir.join(&program)
            };
            candidate_names(&base.to_string_lossy())
                .into_iter()
                .map(PathBuf::from)
                .find(|p| is_file(p))
        } else {
            let names = candidate_names(&program);
            dirs.iter()
                .flat_map(|d| names.iter().map(move |n| d.join(n)))
                .find(|p| is_file(p))
                .or_else(|| app_paths(&app_paths_name(&program)).filter(|p| is_file(p)))
        };
        if let Some(exe) = hit {
            return Some(Found {
                exe,
                args: r.args.clone(),
            });
        }
    }
    None
}

/// The `App Paths` entry of `exe_name`, current user first. Read-only.
#[cfg(windows)]
fn app_paths_lookup(exe_name: &str) -> Option<PathBuf> {
    use windows::core::PCWSTR;
    use windows::Win32::System::Registry::{
        RegGetValueW, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ,
    };
    let key: Vec<u16> = format!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\{exe_name}")
        .encode_utf16()
        .chain(Some(0))
        .collect();
    for root in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
        let mut buf = vec![0u16; 1024];
        let mut len = (buf.len() * 2) as u32;
        // SAFETY: `key` is NUL-terminated; `buf`/`len` describe a writable buffer.
        let status = unsafe {
            RegGetValueW(
                root,
                PCWSTR(key.as_ptr()),
                PCWSTR::null(),
                RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ,
                None,
                Some(buf.as_mut_ptr().cast()),
                Some(&mut len),
            )
        };
        if status.is_err() {
            continue;
        }
        let chars = (len as usize / 2).min(buf.len());
        let value = String::from_utf16_lossy(&buf[..chars]);
        let value = value.trim_end_matches('\0').trim().trim_matches('"');
        let value = expand_vars(value, &env_lookup);
        if !value.is_empty() {
            return Some(PathBuf::from(value));
        }
    }
    None
}

#[cfg(not(windows))]
fn app_paths_lookup(_exe_name: &str) -> Option<PathBuf> {
    None
}

/// Starts `found` through the shell (default verb, as a double click) with
/// the arguments as typed and `work_dir` as the working directory. No
/// elevation is asked for: a program that wants it asks by its own prompt.
/// Blocks until the process exists (or the user answered a UAC prompt), so
/// call it on a worker thread. A declined UAC prompt is `Ok`.
#[cfg(windows)]
pub fn start(found: &Found, work_dir: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt as _;
    use windows::core::PCWSTR;
    use windows::Win32::System::Com::{
        CoInitializeEx, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
    };
    use windows::Win32::UI::Shell::{
        ShellExecuteExW, SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW,
    };
    fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
        s.encode_wide().chain(Some(0)).collect()
    }
    const SW_SHOWNORMAL: i32 = 1;
    const ERROR_CANCELLED: i32 = 0x8007_04C7_u32 as i32;
    // SAFETY: COM on this worker thread; a repeated init returns S_FALSE.
    let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
    let file = wide(found.exe.as_os_str());
    let params = wide(std::ffi::OsStr::new(&found.args));
    let dir = wide(work_dir.as_os_str());
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: if found.args.is_empty() {
            PCWSTR::null()
        } else {
            PCWSTR(params.as_ptr())
        },
        lpDirectory: PCWSTR(dir.as_ptr()),
        nShow: SW_SHOWNORMAL,
        ..Default::default()
    };
    // SAFETY: the buffers outlive the call; NOASYNC returns after the process was created.
    match unsafe { ShellExecuteExW(&mut info) } {
        Ok(()) => Ok(()),
        Err(e) if e.code().0 == ERROR_CANCELLED => Ok(()),
        Err(e) => Err(e.message()),
    }
}

#[cfg(not(windows))]
pub fn start(found: &Found, work_dir: &Path) -> Result<(), String> {
    std::process::Command::new(&found.exe)
        .args(found.args.split_whitespace())
        .current_dir(work_dir)
        .spawn()
        .map(drop)
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cl(p: &str, a: &str) -> CommandLine {
        CommandLine {
            program: p.into(),
            args: a.into(),
        }
    }

    #[test]
    fn splits_the_first_word_from_the_arguments() {
        assert_eq!(split_command("cmd"), vec![cl("cmd", "")]);
        assert_eq!(split_command("  cmd /k dir  "), vec![cl("cmd", "/k dir")]);
        assert_eq!(split_command(""), vec![]);
        assert_eq!(
            split_command(r#""C:\Program Files\Git\git.exe" status -s"#),
            vec![cl(r"C:\Program Files\Git\git.exe", "status -s")]
        );
        assert_eq!(split_command(r#""" arg"#), vec![]);
        assert_eq!(
            split_command(r#"cmd /c "echo hi""#),
            vec![cl("cmd", r#"/c "echo hi""#)]
        );
    }

    #[test]
    fn an_unquoted_full_path_with_spaces_gives_longer_readings() {
        assert_eq!(
            split_command(r"C:\Program Files\Git\git.exe status -s"),
            vec![
                cl(r"C:\Program", r"Files\Git\git.exe status -s"),
                cl(r"C:\Program Files\Git\git.exe", "status -s"),
                cl(r"C:\Program Files\Git\git.exe status", "-s"),
                cl(r"C:\Program Files\Git\git.exe status -s", ""),
            ]
        );
        assert_eq!(
            split_command("my program here"),
            vec![cl("my", "program here")]
        );
    }

    #[test]
    fn candidate_file_names() {
        assert_eq!(
            candidate_names("cmd"),
            ["cmd.com", "cmd.exe", "cmd.bat", "cmd.cmd"]
        );
        assert_eq!(candidate_names("CMD.EXE"), ["CMD.EXE"]);
        assert_eq!(candidate_names("python3.11")[1], "python3.11.exe");
        assert_eq!(candidate_names("notes.txt")[1], "notes.txt.exe");
        assert_eq!(app_paths_name("wt"), "wt.exe");
    }

    #[test]
    fn urls_and_variables() {
        assert!(looks_like_url("https://x.y"));
        assert!(!looks_like_url(r"C:\a\b"));
        assert!(!looks_like_url("cmd /c echo ://"));
        let lookup = |n: &str| (n == "WINDIR").then(|| r"C:\Windows".to_string());
        assert_eq!(
            expand_vars(r"%WINDIR%\system32", &lookup),
            r"C:\Windows\system32"
        );
        assert_eq!(expand_vars(r"%NOPE%\x", &lookup), r"%NOPE%\x");
        assert_eq!(expand_vars("100% sure", &lookup), "100% sure");
    }

    struct Temp(PathBuf);
    impl Temp {
        fn new(tag: &str) -> Self {
            let p =
                std::env::temp_dir().join(format!("atlas-addrcmd-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn file(&self, rel: &str) -> PathBuf {
            let p = self.0.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, b"not a program").unwrap();
            p
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_bare_name_is_searched_in_order_and_never_in_the_open_folder() {
        let t = Temp::new("bare");
        let (a, b) = (t.0.join("a"), t.0.join("b"));
        let in_b = t.file("b/tool.exe");
        let found = find_with(
            &[cl("tool", "/x")],
            &t.0,
            &[a.clone(), b.clone()],
            &|_| None,
            &is_program_file,
        );
        assert_eq!(
            found,
            Some(Found {
                exe: in_b,
                args: "/x".into()
            })
        );
        let in_a = t.file("a/tool.cmd");
        let found = find_with(
            &[cl("tool", "")],
            &t.0,
            &[a, b],
            &|_| None,
            &is_program_file,
        );
        assert_eq!(found.map(|f| f.exe), Some(in_a));
        // planted in the open folder: not found
        t.file("cmd.exe");
        assert_eq!(
            find_with(&[cl("cmd", "")], &t.0, &[], &|_| None, &is_program_file),
            None
        );
        // a folder named like a program is not one
        std::fs::create_dir_all(t.0.join("c/dir.exe")).unwrap();
        assert_eq!(
            find_with(
                &[cl("dir", "")],
                &t.0,
                &[t.0.join("c")],
                &|_| None,
                &is_program_file
            ),
            None
        );
    }

    #[test]
    fn a_relative_program_with_a_folder_part_comes_from_the_open_folder() {
        let t = Temp::new("rel");
        let exe = t.file("tools/x.exe");
        let found = find_with(
            &[cl(r"tools\x", "a")],
            &t.0,
            &[],
            &|_| None,
            &is_program_file,
        );
        assert_eq!(
            found,
            Some(Found {
                exe,
                args: "a".into()
            })
        );
    }

    #[cfg(windows)]
    #[test]
    fn the_real_cmd_is_found_and_urls_are_not_programs() {
        let found = find("cmd /k dir", &std::env::temp_dir()).expect("cmd.exe");
        assert!(found.exe.ends_with(r"System32\cmd.exe"), "{found:?}");
        assert_eq!(found.args, "/k dir");
        assert_eq!(find("https://example.com", &std::env::temp_dir()), None);
        assert_eq!(find("no-such-program-atlas", &std::env::temp_dir()), None);
    }

    #[test]
    fn app_paths_are_the_last_resort() {
        let t = Temp::new("apppaths");
        let exe = t.file("elsewhere/chrome.exe");
        let lookup = |n: &str| (n == "chrome.exe").then(|| exe.clone());
        let found = find_with(&[cl("chrome", "")], &t.0, &[], &lookup, &is_program_file);
        assert_eq!(found.map(|f| f.exe), Some(exe.clone()));
    }
}
