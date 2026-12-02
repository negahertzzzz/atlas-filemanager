//! Folder organizer: rules for a folder ("files ending in .jpg older than 30
//! days go to Pictures\{year}") turned into a plan the user previews before
//! anything moves. Idea and safety rules from rustyfiles' organizer (MIT):
//!
//! * the first enabled rule that matches a file decides what happens to it;
//! * nothing is overwritten: a taken name (on disk or earlier in the plan)
//!   becomes `name (2).ext`;
//! * hidden and system files and unfinished downloads are left alone;
//! * "delete" means the Recycle Bin, and needs at least one condition.
//!
//! Only the files directly inside the folder are considered. Planning is pure;
//! [`facts`] reads the folder and [`load`] / [`save`] the rules file.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum RuleAction {
    /// Into this folder: absolute, or relative to the organized folder. May
    /// use `{year}` `{month}` `{day}` `{ext}`.
    MoveTo(String),
    /// A new name from a template: `{year}-{month}-{day} {name}.{ext}`.
    Rename(String),
    /// To the Recycle Bin (never a permanent delete).
    Recycle,
}

/// A rule. Every condition that is filled in must hold; empty ones are ignored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Rule {
    pub name: String,
    pub enabled: bool,
    /// "jpg, png; .gif"
    pub extensions: String,
    /// Case-insensitive; `*` and `?` make it a wildcard on the whole name.
    pub name_matches: String,
    pub older_than_days: Option<u32>,
    pub larger_than_mb: Option<u64>,
    pub action: RuleAction,
}

impl Default for Rule {
    fn default() -> Self {
        Self {
            name: String::new(),
            enabled: true,
            extensions: String::new(),
            name_matches: String::new(),
            older_than_days: None,
            larger_than_mb: None,
            action: RuleAction::MoveTo(String::new()),
        }
    }
}

/// What a file looks like to the rules (one `stat` each).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileFact {
    pub path: PathBuf,
    pub name: String,
    pub size: u64,
    pub modified: Option<SystemTime>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepAction {
    Move(PathBuf),
    Recycle,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    pub source: PathBuf,
    pub action: StepAction,
    pub rule: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plan {
    pub steps: Vec<Step>,
    /// (file, why) for matched files that get no step.
    pub skipped: Vec<(PathBuf, String)>,
    /// Matched files that already are where their rule wants them.
    pub in_place: usize,
}

const VARS: [&str; 5] = ["name", "ext", "year", "month", "day"];

fn ext_of(name: &str) -> &str {
    match name.rfind('.') {
        Some(i) if i > 0 && i + 1 < name.len() => &name[i + 1..],
        _ => "",
    }
}

fn stem_of(name: &str) -> &str {
    match name.rfind('.') {
        Some(i) if i > 0 && i + 1 < name.len() => &name[..i],
        _ => name,
    }
}

/// "jpg, .PNG; *.gif" -> ["jpg", "png", "gif"]
pub fn parse_extensions(text: &str) -> Vec<String> {
    text.split(|c: char| c == ',' || c == ';' || c.is_whitespace())
        .map(|e| {
            e.trim()
                .trim_start_matches('*')
                .trim_start_matches('.')
                .to_lowercase()
        })
        .filter(|e| !e.is_empty())
        .collect()
}

/// `*` any run, `?` one character, case-insensitive, on the whole text.
fn wildcard(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_lowercase().chars().collect();
    let t: Vec<char> = text.to_lowercase().chars().collect();
    let (mut pi, mut ti, mut star, mut mark) = (0, 0, None, 0);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&c| c == '*')
}

/// Characters a file name cannot hold become `_` (values put into a template).
fn clean_value(s: &str) -> String {
    s.chars()
        .map(|c| {
            if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || (c as u32) < 32
            {
                '_'
            } else {
                c
            }
        })
        .collect()
}

/// `{var}` replaced by `value(var)`; `None` for an unknown variable or a stray brace.
fn expand(template: &str, value: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let mut out = String::new();
    let mut rest = template;
    while let Some(open) = rest.find(['{', '}']) {
        if rest[open..].starts_with('}') {
            return None;
        }
        out.push_str(&rest[..open]);
        let close = rest[open..].find('}')? + open;
        out.push_str(&value(&rest[open + 1..close])?);
        rest = &rest[close + 1..];
    }
    out.push_str(rest);
    Some(out)
}

fn valid_component(name: &str) -> bool {
    const RESERVED: [&str; 22] = [
        "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
        "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
    ];
    let trimmed = name.trim_end_matches(['.', ' ']);
    !trimmed.is_empty()
        && trimmed == name
        && !name.chars().any(|c| {
            matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || (c as u32) < 32
        })
        && !RESERVED.contains(&stem_of(name).to_lowercase().as_str())
}

/// Why a rule cannot be used as it is (a message key's suffix, for the UI).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleProblem {
    NoName,
    NoDestination,
    BadTemplate,
    RecycleNeedsCondition,
}

impl Rule {
    fn has_condition(&self) -> bool {
        !parse_extensions(&self.extensions).is_empty()
            || !self.name_matches.trim().is_empty()
            || self.older_than_days.is_some()
            || self.larger_than_mb.is_some()
    }

    pub fn validate(&self) -> Result<(), RuleProblem> {
        if self.name.trim().is_empty() {
            return Err(RuleProblem::NoName);
        }
        let probe = |v: &str| VARS.contains(&v).then(|| "x".to_string());
        match &self.action {
            RuleAction::MoveTo(folder) => {
                if folder.trim().is_empty() {
                    return Err(RuleProblem::NoDestination);
                }
                let out = expand(folder.trim(), &probe).ok_or(RuleProblem::BadTemplate)?;
                for c in Path::new(&out).components() {
                    match c {
                        Component::ParentDir => return Err(RuleProblem::BadTemplate),
                        Component::Normal(n) if !valid_component(&n.to_string_lossy()) => {
                            return Err(RuleProblem::BadTemplate)
                        }
                        _ => {}
                    }
                }
            }
            RuleAction::Rename(template) => {
                if template.trim().is_empty() {
                    return Err(RuleProblem::NoDestination);
                }
                let out = expand(template.trim(), &probe).ok_or(RuleProblem::BadTemplate)?;
                if !valid_component(&out) {
                    return Err(RuleProblem::BadTemplate);
                }
            }
            RuleAction::Recycle if !self.has_condition() => {
                return Err(RuleProblem::RecycleNeedsCondition)
            }
            RuleAction::Recycle => {}
        }
        Ok(())
    }

    /// Every filled-in condition holds. A rule with none matches every file.
    pub fn matches(&self, f: &FileFact, now: SystemTime) -> bool {
        let exts = parse_extensions(&self.extensions);
        if !exts.is_empty() && !exts.contains(&ext_of(&f.name).to_lowercase()) {
            return false;
        }
        let pattern = self.name_matches.trim();
        if !pattern.is_empty() {
            let hit = if pattern.contains(['*', '?']) {
                wildcard(pattern, &f.name)
            } else {
                f.name.to_lowercase().contains(&pattern.to_lowercase())
            };
            if !hit {
                return false;
            }
        }
        if let Some(days) = self.older_than_days {
            let old = f
                .modified
                .and_then(|m| now.duration_since(m).ok())
                .is_some_and(|age| age.as_secs() > u64::from(days) * 86_400);
            if !old {
                return false;
            }
        }
        if let Some(mb) = self.larger_than_mb {
            if f.size <= mb.saturating_mul(1024 * 1024) {
                return false;
            }
        }
        true
    }
}

fn template_value(f: &FileFact, var: &str) -> Option<String> {
    use chrono::Datelike as _;
    let date = || f.modified.map(chrono::DateTime::<chrono::Local>::from);
    Some(match var {
        "name" => clean_value(stem_of(&f.name)),
        "ext" => clean_value(ext_of(&f.name)),
        "year" => date()?.year().to_string(),
        "month" => format!("{:02}", date()?.month()),
        "day" => format!("{:02}", date()?.day()),
        _ => return None,
    })
}

/// `name (2).ext`, `name (3).ext`, ...
fn numbered(name: &str, n: u32) -> String {
    let (stem, ext) = (stem_of(name), ext_of(name));
    if ext.is_empty() {
        format!("{stem} ({n})")
    } else {
        format!("{stem} ({n}).{ext}")
    }
}

/// The plan for `facts` (files directly inside `folder`). `exists` answers
/// whether a path is taken on disk.
pub fn plan(
    folder: &Path,
    rules: &[Rule],
    facts: &[FileFact],
    exists: &dyn Fn(&Path) -> bool,
    now: SystemTime,
) -> Plan {
    let mut out = Plan::default();
    let mut taken: HashSet<String> = HashSet::new();
    let key = |p: &Path| p.to_string_lossy().to_lowercase();
    let usable: Vec<&Rule> = rules
        .iter()
        .filter(|r| r.enabled && r.validate().is_ok())
        .collect();
    for f in facts {
        let Some(rule) = usable.iter().find(|r| r.matches(f, now)) else {
            continue;
        };
        let value = |v: &str| template_value(f, v);
        let dest = match &rule.action {
            RuleAction::Recycle => {
                out.steps.push(Step {
                    source: f.path.clone(),
                    action: StepAction::Recycle,
                    rule: rule.name.clone(),
                });
                continue;
            }
            RuleAction::MoveTo(template) => expand(template.trim(), &value).map(|dir| {
                let dir = PathBuf::from(dir);
                let dir = if dir.is_absolute() {
                    dir
                } else {
                    folder.join(dir)
                };
                dir.join(&f.name)
            }),
            RuleAction::Rename(template) => expand(template.trim(), &value)
                .filter(|n| valid_component(n))
                .map(|n| folder.join(n)),
        };
        let Some(mut dest) = dest else {
            out.skipped.push((f.path.clone(), "no_date".into()));
            continue;
        };
        if key(&dest) == key(&f.path) {
            out.in_place += 1;
            continue;
        }
        let name = dest
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut n = 2;
        while (exists(&dest) || taken.contains(&key(&dest))) && key(&dest) != key(&f.path) {
            if n > 9999 {
                break;
            }
            dest.set_file_name(numbered(&name, n));
            n += 1;
        }
        if n > 9999 {
            out.skipped
                .push((f.path.clone(), "too_many_clashes".into()));
            continue;
        }
        taken.insert(key(&dest));
        out.steps.push(Step {
            source: f.path.clone(),
            action: StepAction::Move(dest),
            rule: rule.name.clone(),
        });
    }
    out
}

/// The files directly inside `folder`, without hidden or system files and
/// unfinished downloads. Blocking: call it on a worker.
pub fn facts(folder: &Path) -> std::io::Result<Vec<FileFact>> {
    const PARTIAL: [&str; 6] = [
        "crdownload",
        "part",
        "partial",
        "download",
        "opdownload",
        "tmp",
    ];
    let mut out = Vec::new();
    #[allow(clippy::disallowed_methods)] // reason: runs on a blocking worker
    for entry in std::fs::read_dir(folder)? {
        let entry = entry?;
        let meta = entry.metadata()?;
        if !meta.is_file() {
            continue;
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt as _;
            const HIDDEN_OR_SYSTEM: u32 = 0x2 | 0x4;
            if meta.file_attributes() & HIDDEN_OR_SYSTEM != 0 {
                continue;
            }
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || PARTIAL.contains(&ext_of(&name).to_lowercase().as_str()) {
            continue;
        }
        out.push(FileFact {
            path: entry.path(),
            name,
            size: meta.len(),
            modified: meta.modified().ok(),
        });
    }
    out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    Ok(out)
}

fn rules_file() -> PathBuf {
    crate::util::config::config_dir().join("organize_rules.json")
}

fn folder_key(folder: &Path) -> String {
    folder
        .to_string_lossy()
        .trim_end_matches(['\\', '/'])
        .to_lowercase()
}

fn load_all() -> HashMap<String, Vec<Rule>> {
    #[allow(clippy::disallowed_methods)] // reason: a small file, read when the panel opens
    std::fs::read(rules_file())
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// The rules saved for `folder`.
pub fn load(folder: &Path) -> Vec<Rule> {
    load_all().remove(&folder_key(folder)).unwrap_or_default()
}

/// Saves the rules of `folder` (an empty list removes the folder).
pub fn save(folder: &Path, rules: &[Rule]) -> std::io::Result<()> {
    let mut all = load_all();
    if rules.is_empty() {
        all.remove(&folder_key(folder));
    } else {
        all.insert(folder_key(folder), rules.to_vec());
    }
    let bytes = serde_json::to_vec_pretty(&all).map_err(std::io::Error::other)?;
    crate::util::config::write_atomic(&rules_file(), &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const DAY: Duration = Duration::from_secs(86_400);

    fn fact(name: &str, size: u64, age_days: u64, now: SystemTime) -> FileFact {
        FileFact {
            path: PathBuf::from(r"C:\Down").join(name),
            name: name.into(),
            size,
            modified: Some(now - DAY * age_days as u32),
        }
    }

    fn rule(action: RuleAction) -> Rule {
        Rule {
            name: "r".into(),
            action,
            ..Rule::default()
        }
    }

    #[test]
    fn conditions_all_have_to_hold() {
        let now = SystemTime::now();
        let mut r = rule(RuleAction::Recycle);
        r.extensions = "JPG; .png".into();
        r.older_than_days = Some(30);
        assert!(r.matches(&fact("a.jpg", 1, 40, now), now));
        assert!(!r.matches(&fact("a.jpg", 1, 10, now), now));
        assert!(!r.matches(&fact("a.gif", 1, 40, now), now));
        r.name_matches = "IMG_*".into();
        assert!(r.matches(&fact("img_001.png", 1, 40, now), now));
        assert!(!r.matches(&fact("photo.png", 1, 40, now), now));
        r.name_matches = "invoice".into();
        assert!(r.matches(&fact("My Invoice 3.png", 1, 40, now), now));
        r.larger_than_mb = Some(1);
        assert!(!r.matches(&fact("invoice.png", 1024 * 1024, 40, now), now));
        assert!(r.matches(&fact("invoice.png", 1024 * 1024 + 1, 40, now), now));
    }

    #[test]
    fn validation() {
        assert_eq!(
            rule(RuleAction::Recycle).validate(),
            Err(RuleProblem::RecycleNeedsCondition)
        );
        assert_eq!(Rule::default().validate(), Err(RuleProblem::NoName));
        assert_eq!(
            rule(RuleAction::MoveTo(" ".into())).validate(),
            Err(RuleProblem::NoDestination)
        );
        assert_eq!(
            rule(RuleAction::MoveTo(r"..\out".into())).validate(),
            Err(RuleProblem::BadTemplate)
        );
        assert_eq!(
            rule(RuleAction::MoveTo("{nope}".into())).validate(),
            Err(RuleProblem::BadTemplate)
        );
        assert_eq!(
            rule(RuleAction::MoveTo("a}b".into())).validate(),
            Err(RuleProblem::BadTemplate)
        );
        assert_eq!(
            rule(RuleAction::Rename(r"x\{name}".into())).validate(),
            Err(RuleProblem::BadTemplate)
        );
        assert_eq!(
            rule(RuleAction::Rename("CON.{ext}".into())).validate(),
            Err(RuleProblem::BadTemplate)
        );
        assert!(rule(RuleAction::MoveTo(r"Pictures\{year}\{month}".into()))
            .validate()
            .is_ok());
        assert!(rule(RuleAction::MoveTo(r"D:\Archive\{ext}".into()))
            .validate()
            .is_ok());
        assert!(rule(RuleAction::Rename(
            "{year}-{month}-{day} {name}.{ext}".into()
        ))
        .validate()
        .is_ok());
    }

    #[test]
    fn plans_never_overwrite_and_the_first_rule_wins() {
        let now = SystemTime::now();
        let folder = Path::new(r"C:\Down");
        let mut pics = rule(RuleAction::MoveTo("Pictures".into()));
        pics.extensions = "jpg".into();
        let mut old = rule(RuleAction::Recycle);
        old.older_than_days = Some(100);
        old.name = "old".into();
        let mut disabled = rule(RuleAction::Recycle);
        disabled.enabled = false;
        disabled.extensions = "txt".into();
        let facts = [
            fact("a.jpg", 1, 200, now),
            fact("A (copy).jpg", 1, 1, now),
            fact("notes.txt", 1, 1, now),
            fact("old.txt", 1, 300, now),
        ];
        // Pictures\a.jpg is taken on disk.
        let taken = PathBuf::from(r"C:\Down\Pictures\a.jpg");
        let p = plan(folder, &[pics, old, disabled], &facts, &|p| p == taken, now);
        assert_eq!(
            p.steps,
            vec![
                Step {
                    source: facts[0].path.clone(),
                    action: StepAction::Move(PathBuf::from(r"C:\Down\Pictures\a (2).jpg")),
                    rule: "r".into()
                },
                Step {
                    source: facts[1].path.clone(),
                    action: StepAction::Move(PathBuf::from(r"C:\Down\Pictures\A (copy).jpg")),
                    rule: "r".into()
                },
                Step {
                    source: facts[3].path.clone(),
                    action: StepAction::Recycle,
                    rule: "old".into()
                },
            ]
        );
    }

    #[test]
    fn rename_templates_and_names_taken_within_the_plan() {
        let now = SystemTime::now();
        let folder = Path::new(r"C:\Down");
        let mut r = rule(RuleAction::Rename("scan.{ext}".into()));
        r.extensions = "pdf".into();
        let facts = [
            fact("b.pdf", 1, 1, now),
            fact("c.pdf", 1, 1, now),
            fact("scan.pdf", 1, 1, now),
        ];
        let on_disk: Vec<PathBuf> = facts.iter().map(|f| f.path.clone()).collect();
        let p = plan(
            folder,
            &[r],
            &facts,
            &|p| on_disk.contains(&p.to_path_buf()),
            now,
        );
        let dests: Vec<_> = p
            .steps
            .iter()
            .map(|s| match &s.action {
                StepAction::Move(d) => d.file_name().unwrap().to_string_lossy().into_owned(),
                StepAction::Recycle => String::new(),
            })
            .collect();
        assert_eq!(dests, ["scan (2).pdf", "scan (3).pdf"]);
        assert_eq!(p.in_place, 1);

        let mut dated = rule(RuleAction::MoveTo(r"{year}\{month}".into()));
        dated.extensions = "pdf".into();
        let undated = FileFact {
            modified: None,
            ..fact("x.pdf", 1, 1, now)
        };
        let p = plan(folder, &[dated], &[undated], &|_| false, now);
        assert!(p.steps.is_empty());
        assert_eq!(p.skipped.len(), 1);
    }

    #[test]
    fn wildcards() {
        assert!(wildcard("*.tar.gz", "x.TAR.GZ"));
        assert!(wildcard("img_??.jpg", "IMG_01.jpg"));
        assert!(!wildcard("img_??.jpg", "IMG_001.jpg"));
        assert!(wildcard("*", ""));
    }
}
