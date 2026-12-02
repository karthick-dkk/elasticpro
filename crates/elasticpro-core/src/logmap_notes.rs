//! People's comments on log availability periods: "fw-cluster was down for maintenance",
//! "this gap is the January migration" — written next to a stretch of days on the Log
//! availability map, so the next person who sees the gap knows why it is there.
//!
//! A note is the team's, so it lives on the server like silences do:
//! `<data dir>/logmap-notes.json`, 0600, rewritten atomically, with who wrote it and when.
//! An edit keeps what it replaced (`history`); a cleared note is marked removed — who and
//! when — and left in the file, so an auditor can still read what was said and who took it
//! away. Only live notes are ever listed.

use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const FILE: &str = "logmap-notes.json";
/// Every note in the file, cleared ones included (they are kept for audit). Stops one
/// runaway script filling the disk.
pub const MAX_NOTES: usize = 20_000;
/// Edits kept on one note; past this a new note says it better.
pub const MAX_HISTORY: usize = 200;
pub const MAX_TEXT: usize = 1000;
pub const MAX_FAMILY: usize = 200;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Earlier {
    pub text: String,
    pub by: String,
    pub at: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Removed {
    pub by: String,
    pub at: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Note {
    pub id: String,
    pub cluster: String,
    /// The log family (index family) the period belongs to.
    pub family: String,
    /// Calendar days, `YYYY-MM-DD`, `from <= to`.
    pub from: String,
    pub to: String,
    pub text: String,
    pub by: String,
    /// Unix ms of the current text.
    pub at: u64,
    /// What earlier edits replaced, oldest first.
    #[serde(default)]
    pub history: Vec<Earlier>,
    /// Set when somebody cleared it: kept in the file, never listed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed: Option<Removed>,
}

impl Note {
    pub fn live(&self) -> bool {
        self.removed.is_none()
    }
}

/// Why a change was refused; the bridge turns each into its `kind`.
#[derive(Debug, PartialEq)]
pub enum NoteError {
    BadRequest(String),
    NotFound,
    Full(String),
    Io(String),
}

impl NoteError {
    pub fn kind(&self) -> &'static str {
        match self {
            NoteError::BadRequest(_) => "bad_request",
            NoteError::NotFound => "not_found",
            NoteError::Full(_) => "too_many",
            NoteError::Io(_) => "io",
        }
    }
    pub fn message(&self) -> String {
        match self {
            NoteError::BadRequest(m) | NoteError::Full(m) | NoteError::Io(m) => m.clone(),
            NoteError::NotFound => "no such note (it may have been cleared)".into(),
        }
    }
}

/// A real calendar day written `YYYY-MM-DD`: four-digit year, two-digit month and day, and a
/// date that exists (no 2026-02-30).
pub fn real_day(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 10
        && b.iter().enumerate().all(|(i, c)| if i == 4 || i == 7 { *c == b'-' } else { c.is_ascii_digit() })
        && chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").is_ok()
}

/// The fields of a new note, checked: `(family, from, to, text)` trimmed.
pub fn check(family: &str, from: &str, to: &str, text: &str) -> Result<(String, String, String, String), NoteError> {
    let text = check_text(text)?;
    let family = family.trim();
    let n = family.chars().count();
    if n == 0 || n > MAX_FAMILY {
        return Err(NoteError::BadRequest(format!("family: the log family the note is about, 1 to {MAX_FAMILY} characters")));
    }
    let (from, to) = (from.trim(), to.trim());
    if !real_day(from) || !real_day(to) {
        return Err(NoteError::BadRequest("from and to: calendar days written YYYY-MM-DD".into()));
    }
    // Same width, same format: the strings order as the days do.
    if from > to {
        return Err(NoteError::BadRequest("from must not be after to".into()));
    }
    Ok((family.into(), from.into(), to.into(), text))
}

fn check_text(text: &str) -> Result<String, NoteError> {
    let text = text.trim();
    let n = text.chars().count();
    if n == 0 {
        return Err(NoteError::BadRequest("text: the note cannot be empty".into()));
    }
    if n > MAX_TEXT {
        return Err(NoteError::BadRequest(format!("text: at most {MAX_TEXT} characters ({n} given)")));
    }
    Ok(text.into())
}

/// What a `LOGMAP_NOTE_SET` carries besides the cluster and the id, unchecked.
#[derive(Clone, Copy, Debug, Default)]
pub struct Draft<'a> {
    pub family: &'a str,
    pub from: &'a str,
    pub to: &'a str,
    pub text: &'a str,
}

pub struct LogmapNotes {
    path: Option<PathBuf>,
    list: RwLock<Vec<Note>>,
    /// Set when the file exists but could not be read (permissions, I/O): writes are refused,
    /// so a save never replaces notes that are there but unread.
    unreadable: Option<String>,
}

fn now_ms() -> u64 {
    crate::fleet::now_ms()
}

fn save_to(p: &Path, list: &[Note]) -> Result<(), String> {
    let body = serde_json::to_vec_pretty(list).map_err(|e| e.to_string())?;
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
    }
    let tmp = p.with_extension("json.tmp");
    let _ = std::fs::remove_file(&tmp);
    {
        use std::io::Write as _;
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            o.mode(0o600);
        }
        let mut f = o.open(&tmp).map_err(|e| format!("{FILE}.tmp: {e}"))?;
        f.write_all(&body).map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;
    }
    std::fs::rename(&tmp, p).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("{FILE}: {e}")
    })
}

impl LogmapNotes {
    /// Opens the file. One that cannot be read as notes is moved aside (`.bad-<ms>`), never
    /// overwritten: what people wrote is evidence.
    pub fn open(path: Option<PathBuf>) -> LogmapNotes {
        let mut unreadable = None;
        let list = match path.as_ref().map(|p| (p, std::fs::read_to_string(p))) {
            Some((p, Ok(s))) => match serde_json::from_str::<Vec<Note>>(&s) {
                Ok(l) => l,
                Err(e) => {
                    let aside = p.with_extension(format!("json.bad-{}", now_ms()));
                    tracing::warn!(file = %p.display(), aside = %aside.display(), error = %e, "log availability notes unreadable; moved aside");
                    let _ = std::fs::rename(p, &aside);
                    vec![]
                }
            },
            Some((_, Err(e))) if e.kind() == std::io::ErrorKind::NotFound => vec![],
            Some((p, Err(e))) => {
                tracing::error!(file = %p.display(), error = %e, "log availability notes could not be read; comments are read-only until it can");
                unreadable = Some(format!("{FILE} could not be read ({e}); comments cannot be changed until it can"));
                vec![]
            }
            None => vec![],
        };
        LogmapNotes { path, list: RwLock::new(list), unreadable }
    }

    /// The live notes of one cluster, oldest period first.
    pub fn list(&self, cluster: &str) -> Vec<Note> {
        let mut out: Vec<Note> = self.list.read().iter().filter(|n| n.live() && n.cluster == cluster).cloned().collect();
        out.sort_by(|a, b| (&a.from, &a.family, a.at).cmp(&(&b.from, &b.family, b.at)));
        out
    }

    /// One live note by id.
    pub fn get(&self, id: &str) -> Option<Note> {
        self.list.read().iter().find(|n| n.live() && n.id == id).cloned()
    }

    /// A new note (`id` None) or an edit of a live note of `cluster` (`id` Some): an edit
    /// keeps the period and family, pushes the previous text onto `history` and replaces
    /// text, by and at. The caller has already checked the cluster is one the person sees.
    pub fn set(&self, cluster: &str, id: Option<&str>, d: Draft, by: &str) -> Result<Note, NoteError> {
        let Draft { family, from, to, text } = d;
        let cluster = cluster.trim();
        if cluster.is_empty() {
            return Err(NoteError::BadRequest("cluster: the cluster the note is about".into()));
        }
        let now = now_ms();
        let mut l = self.list.write();
        match id.map(str::trim).filter(|i| !i.is_empty()) {
            None => {
                let (family, from, to, text) = check(family, from, to, text)?;
                if l.len() >= MAX_NOTES {
                    return Err(NoteError::Full(format!(
                        "{MAX_NOTES} notes are kept already (cleared ones stay for audit) — an administrator must archive {FILE} before more can be written")));
                }
                let mut nid = crate::auth::random_hex(6);
                while l.iter().any(|n| n.id == nid) {
                    nid = crate::auth::random_hex(6);
                }
                let n = Note { id: nid, cluster: cluster.into(), family, from, to, text, by: by.into(), at: now, history: vec![], removed: None };
                l.push(n.clone());
                if let Err(e) = self.save(&l) {
                    l.pop();
                    return Err(NoteError::Io(e));
                }
                Ok(n)
            }
            Some(id) => {
                let text = check_text(text)?;
                let Some(i) = l.iter().position(|n| n.live() && n.id == id && n.cluster == cluster) else {
                    return Err(NoteError::NotFound);
                };
                if l[i].history.len() >= MAX_HISTORY {
                    return Err(NoteError::Full(format!("this note was edited {MAX_HISTORY} times — add a new note instead")));
                }
                let before = l[i].clone();
                let n = &mut l[i];
                n.history.push(Earlier { text: std::mem::take(&mut n.text), by: std::mem::take(&mut n.by), at: n.at });
                n.text = text;
                n.by = by.into();
                n.at = now.max(before.at);
                let n = n.clone();
                if let Err(e) = self.save(&l) {
                    l[i] = before;
                    return Err(NoteError::Io(e));
                }
                Ok(n)
            }
        }
    }

    /// Marks a live note removed by `by`, now. It stays in the file; it is no longer listed.
    pub fn clear(&self, id: &str, by: &str) -> Result<Note, NoteError> {
        let mut l = self.list.write();
        let Some(i) = l.iter().position(|n| n.live() && n.id == id) else { return Err(NoteError::NotFound) };
        l[i].removed = Some(Removed { by: by.into(), at: now_ms() });
        let n = l[i].clone();
        if let Err(e) = self.save(&l) {
            l[i].removed = None;
            return Err(NoteError::Io(e));
        }
        Ok(n)
    }

    fn save(&self, list: &[Note]) -> Result<(), String> {
        if let Some(why) = &self.unreadable {
            return Err(why.clone());
        }
        match &self.path {
            Some(p) => save_to(p, list),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d<'a>(family: &'a str, from: &'a str, to: &'a str, text: &'a str) -> Draft<'a> {
        Draft { family, from, to, text }
    }

    fn tmp(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("ep-logmap-{tag}-{}-{}", std::process::id(), crate::auth::random_hex(3)))
    }

    #[test]
    fn a_file_that_exists_but_cannot_be_read_is_never_written_over() {
        // A directory where the file should be: reading it fails with something other than
        // "not found", as a permission or I/O error would. The store opens empty and refuses
        // every write, so nothing is saved over notes that are there but unread.
        let p = tmp("unreadable");
        std::fs::create_dir_all(&p).unwrap();
        let s = LogmapNotes::open(Some(p.clone()));
        assert!(s.list("c").is_empty());
        assert!(matches!(s.set("c", None, d("fw", "2026-01-01", "2026-01-02", "t"), "a"), Err(NoteError::Io(_))));
        assert!(s.list("c").is_empty(), "the refused note is not kept in memory either");
        assert!(p.is_dir(), "what is there is left alone");
        let _ = std::fs::remove_dir_all(&p);
    }

    #[test]
    fn days_must_be_real_and_written_in_full() {
        for ok in ["2026-11-29", "2024-02-29", "1999-12-31"] {
            assert!(real_day(ok), "{ok}");
        }
        for bad in ["2026-02-30", "2025-02-29", "2026-13-01", "2026-1-05", "2026-01-5", "26-01-05", "2026/01/05",
                    "2026-01-05T00:00", " 2026-01-05", "+026-01-05", "", "yesterday", "2026-00-10", "2026-01-00"] {
            assert!(!real_day(bad), "{bad:?}");
        }
    }

    #[test]
    fn validation() {
        let s = LogmapNotes::open(None);
        let bad = |r: Result<Note, NoteError>| matches!(r, Err(NoteError::BadRequest(_)));
        assert!(bad(s.set("c", None, d("fw", "2026-01-01", "2026-01-02", "   "), "a")), "empty text");
        assert!(bad(s.set("c", None, d("fw", "2026-01-01", "2026-01-02", &"x".repeat(MAX_TEXT + 1)), "a")), "too long");
        assert!(s.set("c", None, d("fw", "2026-01-01", "2026-01-02", &"é".repeat(MAX_TEXT)), "a").is_ok(), "1000 characters, not bytes");
        assert!(bad(s.set("c", None, d(" ", "2026-01-01", "2026-01-02", "t"), "a")), "no family");
        assert!(bad(s.set("c", None, d(&"f".repeat(MAX_FAMILY + 1), "2026-01-01", "2026-01-02", "t"), "a")));
        assert!(s.set("c", None, d(&"f".repeat(MAX_FAMILY), "2026-01-01", "2026-01-02", "t"), "a").is_ok());
        assert!(bad(s.set("c", None, d("fw", "2026-02-30", "2026-03-01", "t"), "a")), "not a day");
        assert!(bad(s.set("c", None, d("fw", "2026-01-03", "2026-01-02", "t"), "a")), "from after to");
        assert!(bad(s.set(" ", None, d("fw", "2026-01-01", "2026-01-01", "t"), "a")), "no cluster");
        let n = s.set("c", None, d("  fw  ", "2026-01-01", "2026-01-01", "  one day  "), "a").unwrap();
        assert_eq!((n.family.as_str(), n.text.as_str(), n.from.as_str(), n.to.as_str()), ("fw", "one day", "2026-01-01", "2026-01-01"));
    }

    #[test]
    fn an_edit_keeps_what_it_replaced_and_a_cleared_note_stays_in_the_file() {
        let dir = tmp("edit");
        let p = dir.join(FILE);
        let s = LogmapNotes::open(Some(p.clone()));
        let a = s.set("prod", None, d("fw", "2026-01-01", "2026-01-05", "maintenance"), "sara").unwrap();
        let other = s.set("test", None, d("fw", "2026-01-01", "2026-01-05", "elsewhere"), "sara").unwrap();
        assert!(a.history.is_empty() && a.removed.is_none());
        let e = s.set("prod", Some(&a.id), d("ignored", "2026-02-01", "2026-02-02", "maintenance, planned"), "omar").unwrap();
        assert_eq!((e.id.as_str(), e.text.as_str(), e.by.as_str()), (a.id.as_str(), "maintenance, planned", "omar"));
        assert_eq!((e.family.as_str(), e.from.as_str(), e.to.as_str()), ("fw", "2026-01-01", "2026-01-05"), "the period is the note's");
        assert_eq!(e.history, vec![Earlier { text: "maintenance".into(), by: "sara".into(), at: a.at }]);
        assert!(matches!(s.set("prod", Some("nope"), d("fw", "2026-01-01", "2026-01-01", "x"), "o"), Err(NoteError::NotFound)));
        assert!(matches!(s.set("prod", Some(&other.id), d("fw", "2026-01-01", "2026-01-01", "x"), "o"), Err(NoteError::NotFound)), "another cluster's id");
        assert!(matches!(s.set("prod", Some(&a.id), d("fw", "2026-01-01", "2026-01-01", " "), "o"), Err(NoteError::BadRequest(_))), "an edit is checked too");

        let again = LogmapNotes::open(Some(p.clone()));
        assert_eq!(again.list("prod"), vec![e.clone()], "kept across a restart");
        assert_eq!(again.list("test").len(), 1, "each cluster its own");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let gone = again.clear(&a.id, "lead").unwrap();
        assert_eq!(gone.removed.as_ref().map(|r| r.by.as_str()), Some("lead"));
        assert!(again.list("prod").is_empty(), "no longer listed");
        assert!(again.get(&a.id).is_none());
        assert_eq!(again.clear(&a.id, "lead"), Err(NoteError::NotFound), "cleared once");
        assert!(matches!(again.set("prod", Some(&a.id), d("fw", "2026-01-01", "2026-01-01", "x"), "o"), Err(NoteError::NotFound)), "a cleared note is not edited");
        let on_disk: Vec<Note> = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        let kept = on_disk.iter().find(|n| n.id == a.id).expect("the cleared note is still in the file");
        assert_eq!((kept.text.as_str(), kept.history.len(), kept.removed.as_ref().unwrap().by.as_str()), ("maintenance, planned", 1, "lead"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_file_is_capped_and_an_unreadable_one_is_moved_aside() {
        let s = LogmapNotes::open(None);
        let n = s.set("c", None, d("fw", "2026-01-01", "2026-01-01", "t"), "a").unwrap();
        {
            let mut l = s.list.write();
            let mut gone = n.clone();
            gone.removed = Some(Removed { by: "a".into(), at: 1 });
            l.resize(MAX_NOTES, gone);
        }
        assert!(matches!(s.set("c", None, d("fw", "2026-01-01", "2026-01-01", "t"), "a"), Err(NoteError::Full(_))), "cleared notes count");
        s.list.write()[0].history = vec![Earlier { text: "t".into(), by: "a".into(), at: 1 }; MAX_HISTORY];
        s.list.write()[0].removed = None;
        assert!(matches!(s.set("c", Some(&n.id), d("", "", "", "again"), "a"), Err(NoteError::Full(_))));

        let dir = tmp("bad");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(FILE);
        std::fs::write(&p, "{not notes").unwrap();
        let s = LogmapNotes::open(Some(p.clone()));
        assert!(s.list("c").is_empty());
        let aside = std::fs::read_dir(&dir).unwrap().filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".bad-")).count();
        assert_eq!(aside, 1, "the unreadable file was kept, not overwritten");
        s.set("c", None, d("fw", "2026-01-01", "2026-01-01", "t"), "a").unwrap();
        assert_eq!(LogmapNotes::open(Some(p)).list("c").len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
