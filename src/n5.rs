//! N5 (the owner's project mission control): reads the status file N5 writes,
//! parses "n5 <project> <message>" queries and starts N5. Nothing here runs
//! while the launcher is hidden: the file is looked at when it is shown, then
//! at most once a second, and re-parsed only if its time or size changed.
//!
//! The file is `%APPDATA%\N5\status\status.json` (schema 1). N5 counts as
//! closed when it was written over 3 minutes ago or its pid is not a running
//! `n5.exe`; the last known state is then shown dimmed. Every outside
//! dependency (path, process check, clock, folders) is a parameter so the
//! tests never touch the real N5.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Instant, SystemTime};

use serde_json::Value;

/// Bigger status files are ignored (the last good state stays).
pub const MAX_FILE: u64 = 1 << 20;
/// A status older than this (seconds) means N5 is closed.
pub const STALE_SECS: i64 = 180;
/// Largest draft N5 accepts, in bytes.
pub const MAX_DRAFT: usize = 16 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Call {
    Go,
    Hold,
    NoGo,
}

impl Call {
    pub fn label(self) -> &'static str {
        match self {
            Call::Go => "Go",
            Call::Hold => "Hold",
            Call::NoGo => "No-go",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Project {
    pub id: String,
    pub name: String,
    pub desk: Option<i64>,
    pub call: Option<Call>,
    pub headline: Option<String>,
    pub folder: Option<String>,
    pub site: Option<String>,
    pub github: Option<String>,
    pub waits: u32,
    /// Unix seconds.
    pub silenced_until: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    /// False for any schema number other than 1 (nothing else is read then).
    pub schema_ok: bool,
    pub written_at: Option<i64>,
    pub pid: u32,
    pub exe: Option<String>,
    pub needs_you: u32,
    pub projects: Vec<Project>,
}

/// The last good status plus whether N5 is running.
#[derive(Clone, Debug, PartialEq)]
pub struct View {
    pub status: Arc<Status>,
    pub closed: bool,
}

/// What a result row asks N5 (or the shell) to do.
#[derive(Clone, Debug, PartialEq)]
pub enum Op {
    Project(String),
    /// Project id and the message to leave as a draft.
    Message(String, String),
    Waiting,
    Assistant,
    Folder(String),
    Link(String),
}

impl Op {
    pub fn verb(&self) -> &'static str {
        match self {
            Op::Project(_) => "Open Desk",
            Op::Message(..) => "Draft in N5",
            Op::Waiting => "Open N5",
            Op::Assistant => "Open Assistant",
            Op::Folder(_) => "Open Folder",
            Op::Link(_) => "Open Link",
        }
    }
}

// ---------------------------------------------------------------------------
// Reading the file

/// Project ids are `[a-z0-9-]+`; anything else is never put in a command.
pub fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// `2027-01-02T07:30:00Z` (fractions and ±hh:mm offsets allowed) as Unix seconds.
pub fn parse_time(s: &str) -> Option<i64> {
    let b = s.trim().as_bytes();
    let num = |i: usize, n: usize| -> Option<i64> {
        let d = b.get(i..i + n)?;
        d.iter().all(u8::is_ascii_digit).then(|| d.iter().fold(0, |a, &c| a * 10 + (c - b'0') as i64))
    };
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || !matches!(b[10], b'T' | b't' | b' ') || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let (y, mo, d, h, mi, sec) = (num(0, 4)?, num(5, 2)?, num(8, 2)?, num(11, 2)?, num(14, 2)?, num(17, 2)?);
    let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    let dim = [31, if leap { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    if !(1..=12).contains(&mo) || d < 1 || d > dim[mo as usize - 1] || h > 23 || mi > 59 || sec > 60 {
        return None;
    }
    let mut i = 19;
    if b.get(i) == Some(&b'.') {
        i += 1;
        let start = i;
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        if i == start {
            return None;
        }
    }
    let off = match b.get(i) {
        None => 0,
        Some(b'Z' | b'z') => {
            i += 1;
            0
        }
        Some(&c @ (b'+' | b'-')) => {
            let hh = num(i + 1, 2)?;
            let mut j = i + 3;
            if b.get(j) == Some(&b':') {
                j += 1;
            }
            let mm = num(j, 2)?;
            i = j + 2;
            (hh * 3600 + mm * 60) * if c == b'-' { -1 } else { 1 }
        }
        _ => return None,
    };
    if i != b.len() {
        return None;
    }
    // Days since 1970-01-01 (proleptic Gregorian).
    let y = if mo <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((mo + 9) % 12) + 2) / 5 + d - 1;
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
    Some(days * 86_400 + h * 3600 + mi * 60 + sec - off)
}

fn text(o: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    o.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(String::from)
}

/// Parses the status file. `None` means broken JSON (keep the last good state).
pub fn parse(src: &str) -> Option<Status> {
    let v: Value = serde_json::from_str(src.trim_start_matches('\u{feff}')).ok()?;
    let o = v.as_object()?;
    if o.get("schema").and_then(Value::as_u64) != Some(1) {
        return Some(Status::default());
    }
    let count = |key: &str| o.get(key).and_then(Value::as_u64).map_or(0, |n| n.min(u32::MAX as u64) as u32);
    let projects = o
        .get("projects")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|p| {
                    let p = p.as_object()?;
                    let id = text(p, "id").filter(|id| valid_id(id))?;
                    Some(Project {
                        name: text(p, "name").unwrap_or_else(|| id.clone()),
                        desk: p.get("desk").and_then(Value::as_i64),
                        call: match p.get("call").and_then(Value::as_str) {
                            Some("go") => Some(Call::Go),
                            Some("hold") => Some(Call::Hold),
                            Some("no-go") => Some(Call::NoGo),
                            _ => None,
                        },
                        headline: text(p, "headline"),
                        folder: text(p, "folder"),
                        site: text(p, "site"),
                        github: text(p, "github"),
                        waits: p.get("waits").and_then(Value::as_u64).map_or(0, |n| n.min(u32::MAX as u64) as u32),
                        silenced_until: text(p, "silencedUntil").and_then(|t| parse_time(&t)),
                        id,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Some(Status {
        schema_ok: true,
        written_at: text(o, "writtenAt").and_then(|t| parse_time(&t)),
        pid: count("pid"),
        exe: text(o, "exe"),
        needs_you: count("needsYou"),
        projects,
    })
}

/// N5 is closed when the file is stale (or has no usable time) or its pid is not N5.
pub fn is_closed(s: &Status, now: i64, pid_is_n5: impl Fn(u32) -> bool) -> bool {
    match s.written_at {
        Some(w) if now - w <= STALE_SECS => !pid_is_n5(s.pid),
        _ => true,
    }
}

/// Whether a process image path is `n5.exe`.
pub fn is_n5_image(path: &str) -> bool {
    path.rsplit(['\\', '/']).next().is_some_and(|f| f.eq_ignore_ascii_case("n5.exe"))
}

/// Whether `pid` is a running process whose image is `n5.exe`.
pub fn pid_is_n5(pid: u32) -> bool {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };
    use windows::core::PWSTR;
    if pid == 0 {
        return false;
    }
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return false };
        let mut code = 0u32;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let running = GetExitCodeProcess(h, &mut code).is_ok() && code == 259; // STILL_ACTIVE
        let named = running && QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len).is_ok();
        let _ = CloseHandle(h);
        named && is_n5_image(&String::from_utf16_lossy(&buf[..len as usize]))
    }
}

pub fn status_path() -> PathBuf {
    std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir).join("N5").join("status").join("status.json")
}

pub fn now() -> i64 {
    crate::util::now_unix() as i64
}

/// The top bar's reading: (text, whether it should stand out).
pub fn chip(v: &View) -> (String, bool) {
    let n = v.status.needs_you;
    match () {
        _ if !v.status.schema_ok => ("Update SIGMA5".into(), false),
        _ if v.closed => ("N5 closed".into(), false),
        _ if n == 0 => ("N5 quiet".into(), false),
        _ if n == 1 => ("1 needs you".into(), true),
        _ => (format!("{n} need you"), true),
    }
}

/// Watches the status file for the launcher.
pub struct Watcher {
    pub path: PathBuf,
    pub pid_is_n5: fn(u32) -> bool,
    pub clock: fn() -> i64,
    /// Time and size of the file as last read.
    sig: Option<(SystemTime, u64)>,
    checked: Option<Instant>,
    /// None until a good file has been read (and again if the file goes away).
    pub view: Option<View>,
}

impl Watcher {
    pub fn new() -> Self {
        Self::with(status_path(), pid_is_n5, now)
    }

    pub fn with(path: PathBuf, pid_is_n5: fn(u32) -> bool, clock: fn() -> i64) -> Self {
        Self { path, pid_is_n5, clock, sig: None, checked: None, view: None }
    }

    /// Forgets everything (the module was switched off).
    pub fn clear(&mut self) {
        self.sig = None;
        self.checked = None;
        self.view = None;
    }

    /// Looks at the file, at most once a second unless `force`. True if what
    /// the launcher shows (the state, or whether N5 is closed) changed.
    pub fn poll(&mut self, force: bool) -> bool {
        if !force && self.checked.is_some_and(|t| t.elapsed().as_millis() < 1000) {
            return false;
        }
        self.checked = Some(Instant::now());
        let before = self.view.clone();
        match std::fs::metadata(&self.path) {
            Err(_) => {
                self.sig = None;
                self.view = None;
            }
            Ok(m) => {
                let sig = (m.modified().unwrap_or(SystemTime::UNIX_EPOCH), m.len());
                if self.sig != Some(sig) {
                    if sig.1 > MAX_FILE {
                        self.sig = Some(sig); // too big: keep the last good state
                    } else if let Ok(src) = std::fs::read_to_string(&self.path) {
                        self.sig = Some(sig);
                        if let Some(s) = parse(&src) {
                            self.view = Some(View { status: Arc::new(s), closed: true });
                        }
                    } // unreadable right now: try again next time
                }
            }
        }
        if let Some(v) = &mut self.view {
            v.closed = v.status.schema_ok && is_closed(&v.status, (self.clock)(), self.pid_is_n5);
        }
        // N5 rewrites the file every minute; a new time alone changes nothing on screen.
        let shown = |v: &Option<View>| v.as_ref().map(|v| (v.closed, v.status.schema_ok, v.status.needs_you, v.status.projects.clone()));
        shown(&self.view) != shown(&before)
    }
}

// ---------------------------------------------------------------------------
// Projects and the "n5 ..." query

/// Lowercase, without spaces, hyphens or underscores: "Lab-Notes" = "lab notes".
fn norm(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace() && !matches!(c, '-' | '_')).flat_map(char::to_lowercase).collect()
}

#[derive(Debug, PartialEq, Eq)]
pub enum Parsed {
    /// "n5" (optionally with text to filter project names by).
    Glance(String),
    /// "n5 <project>" exactly: candidate project indexes.
    Desk(Vec<usize>),
    /// "n5 <project> <message>": candidates (several when ambiguous) and the message as typed.
    Message(Vec<usize>, String),
}

/// Reads a raw query that starts with the word "n5" (any case); `None` otherwise.
pub fn parse_query(raw: &str, projects: &[Project]) -> Option<Parsed> {
    let t = raw.trim_start();
    let mut it = t.chars();
    let (a, b) = (it.next()?, it.next()?);
    if !(matches!(a, 'n' | 'N') && b == '5') || it.next().is_some_and(|c| !c.is_whitespace()) {
        return None;
    }
    let rest = t[2..].trim();
    if rest.is_empty() {
        return Some(Parsed::Glance(String::new()));
    }
    // Words with the byte offset where each one ends.
    let words: Vec<(&str, usize)> = rest
        .split_whitespace()
        .map(|w| (w, w.as_ptr() as usize - rest.as_ptr() as usize + w.len()))
        .collect();
    let names: Vec<(String, String)> = projects.iter().map(|p| (norm(&p.name), norm(&p.id))).collect();
    // The longest leading run of words that equals a project's name or id.
    for k in (1..=words.len()).rev() {
        let joined: String = words[..k].iter().map(|(w, _)| norm(w)).collect();
        if joined.is_empty() {
            continue;
        }
        let hit: Vec<usize> = (0..projects.len()).filter(|&i| names[i].0 == joined || names[i].1 == joined).collect();
        if !hit.is_empty() {
            return Some(if k == words.len() { Parsed::Desk(hit) } else { Parsed::Message(hit, rest[words[k - 1].1..].trim().to_string()) });
        }
    }
    // Otherwise a unique prefix (3+ characters) of the first word, with a message after it.
    let first = norm(words[0].0);
    if words.len() > 1 && first.chars().count() >= 3 {
        let hit: Vec<usize> = (0..projects.len()).filter(|&i| names[i].0.starts_with(&first) || names[i].1.starts_with(&first)).collect();
        if !hit.is_empty() {
            return Some(Parsed::Message(hit, rest[words[0].1..].trim().to_string()));
        }
    }
    Some(Parsed::Glance(rest.to_string()))
}

/// Glance order: projects with something waiting first, then desk order (no desk last).
pub fn glance_order(projects: &[Project]) -> Vec<usize> {
    let mut v: Vec<usize> = (0..projects.len()).collect();
    v.sort_by_key(|&i| (projects[i].waits == 0, projects[i].desk.unwrap_or(i64::MAX)));
    v
}

// ---------------------------------------------------------------------------
// Starting N5

/// The N5 program: the installed copy, else the path N5 reported (only an
/// absolute, local path to an existing file called n5.exe).
pub fn find_exe(local_appdata: Option<&Path>, reported: Option<&str>, is_file: &dyn Fn(&Path) -> bool) -> Option<PathBuf> {
    if let Some(p) = local_appdata.map(|d| d.join("N5").join("n5.exe")).filter(|p| is_file(p)) {
        return Some(p);
    }
    let reported = reported?;
    let p = PathBuf::from(reported);
    let named = p.file_name().is_some_and(|f| f.eq_ignore_ascii_case("n5.exe"));
    // No network (\\server\...) or device (\\?\...) paths.
    let unc = matches!(reported.as_bytes(), [b'\\' | b'/', b'\\' | b'/', ..]);
    (p.is_absolute() && !unc && named && is_file(&p)).then_some(p)
}

/// The arguments for N5, each one separate. `draft` is needed for messages.
pub fn args(op: &Op, draft: Option<&Path>) -> Option<Vec<String>> {
    let open = |s: String| vec!["open".to_string(), s];
    Some(match op {
        Op::Project(id) if valid_id(id) => open(format!("project:{id}")),
        Op::Message(id, _) if valid_id(id) => {
            let mut a = open(format!("project:{id}"));
            a.extend(["--draft-file".to_string(), draft?.to_string_lossy().into_owned()]);
            a
        }
        Op::Waiting => open("waiting".into()),
        Op::Assistant => open("assistant".into()),
        _ => return None,
    })
}

pub fn draft_name(rand: u128) -> String {
    format!("n5-draft-{rand:032x}.txt")
}

/// Writes the message for N5 to pick up (N5 deletes it). Never truncates.
pub fn write_draft(dir: &Path, message: &str) -> Result<PathBuf, String> {
    use std::hash::{BuildHasher, RandomState};
    use std::io::Write;
    if message.len() > MAX_DRAFT {
        return Err("That message is too long to send (16 KB at most)".into());
    }
    for _ in 0..4 {
        let rand = (RandomState::new().hash_one(0u8) as u128) << 64 | RandomState::new().hash_one(1u8) as u128;
        let path = dir.join(draft_name(rand));
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut f) => {
                return match f.write_all(message.as_bytes()) {
                    Ok(()) => Ok(path),
                    Err(e) => {
                        drop(f);
                        let _ = std::fs::remove_file(&path);
                        Err(format!("Couldn't save the draft: {e}"))
                    }
                };
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("Couldn't save the draft: {e}")),
        }
    }
    Err("Couldn't save the draft".into())
}

/// Starts N5 for `op` (blocking; the launcher runs it on a worker thread).
/// A draft is removed again if N5 couldn't be started.
pub fn launch(op: &Op, reported_exe: Option<&str>) -> Result<(), String> {
    let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    let exe = find_exe(local.as_deref(), reported_exe, &|p| p.is_file()).ok_or("Couldn't find N5: is it installed?")?;
    start(&exe, op)
}

fn start(exe: &Path, op: &Op) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    let draft = match op {
        Op::Message(_, text) => Some(write_draft(&std::env::temp_dir(), text)?),
        _ => None,
    };
    let Some(argv) = args(op, draft.as_deref()) else {
        draft.iter().for_each(|d| drop(std::fs::remove_file(d)));
        return Err("That project can't be opened from here".into());
    };
    // CREATE_NO_WINDOW: no console flash if N5 is a console program.
    match std::process::Command::new(exe).args(&argv).creation_flags(0x0800_0000).spawn() {
        Ok(_) => Ok(()),
        Err(e) => {
            draft.iter().for_each(|d| drop(std::fs::remove_file(d)));
            Err(format!("Couldn't start N5: {e}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: &str = r#"{"schema":1,"n5Version":"0.7.0","writtenAt":"2027-01-02T07:30:00Z","pid":1234,
    "exe":"C:\\Users\\x\\AppData\\Local\\N5\\n5.exe","needsYou":2,
    "projects":[
      {"id":"rocket-engine","name":"Rocket Engine","desk":2,"stage":"building","call":"go","headline":"Nozzle test passed",
       "next":"Order parts","folder":"C:\\Work\\Rocket","site":"https://rocket.example","github":"https://github.com/x/rocket","waits":1,
       "silencedUntil":"2027-01-03T00:00:00.5Z","extra":{"a":1}},
      {"id":"lab-notes","name":"Lab Notes","desk":null,"call":null,"headline":null}],
    "waiting":[{"key":"k","projectId":"rocket-engine","title":"Approve","kind":"ask","since":"2027-01-02T07:00:00Z"}],"future":true}"#;

    fn p(id: &str, name: &str) -> Project {
        Project { id: id.into(), name: name.into(), ..Default::default() }
    }

    fn sample() -> Vec<Project> {
        vec![p("rocket-engine", "Rocket Engine"), p("lab-notes", "Lab Notes"), p("lab-rig", "Lab Rig"), p("sigma5", "SIGMA5"), p("uber", "Über Brücke")]
    }

    fn q(s: &str) -> Option<Parsed> {
        parse_query(s, &sample())
    }

    #[test]
    fn full_file() {
        let s = parse(FULL).unwrap();
        assert!(s.schema_ok);
        assert_eq!((s.pid, s.needs_you), (1234, 2));
        assert_eq!(s.written_at, parse_time("2027-01-02T07:30:00Z"));
        assert!(s.exe.as_deref().unwrap().ends_with("n5.exe"));
        assert_eq!(s.projects.len(), 2);
        let r = &s.projects[0];
        assert_eq!((r.id.as_str(), r.name.as_str(), r.desk, r.call, r.waits), ("rocket-engine", "Rocket Engine", Some(2), Some(Call::Go), 1));
        assert_eq!(r.headline.as_deref(), Some("Nozzle test passed"));
        assert_eq!(r.github.as_deref(), Some("https://github.com/x/rocket"));
        assert_eq!(r.silenced_until, Some(parse_time("2027-01-03T00:00:00Z").unwrap()));
        let l = &s.projects[1];
        assert_eq!((l.desk, l.call, l.headline.clone(), l.folder.clone(), l.waits), (None, None, None, None, 0));
    }

    #[test]
    fn minimal_and_unknown_fields() {
        let s = parse(r#"{"schema":1}"#).unwrap();
        assert!(s.schema_ok && s.projects.is_empty() && s.written_at.is_none() && s.needs_you == 0);
        let s = parse(r#"{"schema":1,"projects":[{"id":"a"},{"id":"b","name":"B","call":"maybe","desk":"x","waits":-3,"silencedUntil":"soon"}]}"#).unwrap();
        assert_eq!(s.projects.len(), 2);
        assert_eq!(s.projects[0].name, "a");
        assert_eq!((s.projects[1].call, s.projects[1].desk, s.projects[1].waits, s.projects[1].silenced_until), (None, None, 0, None));
        assert!(parse("\u{feff}{\"schema\":1}").is_some(), "BOM tolerated");
    }

    #[test]
    fn bad_schema_and_broken() {
        for src in [r#"{"schema":2,"projects":[{"id":"a"}]}"#, r#"{"schema":"1"}"#, "{}"] {
            let s = parse(src).unwrap();
            assert!(!s.schema_ok && s.projects.is_empty(), "{src}");
        }
        for src in ["", "{", "not json", "[1]", r#"{"schema":1,"#] {
            assert!(parse(src).is_none(), "{src}");
        }
    }

    #[test]
    fn bad_ids_skipped() {
        let s = parse(r#"{"schema":1,"projects":[{"id":"Good"},{"id":"a b"},{"id":"../x"},{"id":""},{"id":"ok-1"},{"name":"none"},{"id":"--draft-file"}]}"#).unwrap();
        let ids: Vec<_> = s.projects.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["ok-1", "--draft-file"]);
        assert!(valid_id("a-1") && !valid_id("") && !valid_id("A") && !valid_id("a_b") && !valid_id("é"));
        // An id that looks like a flag still stays inside one "project:<id>" argument.
        assert_eq!(args(&Op::Project("--draft-file".into()), None).unwrap(), ["open", "project:--draft-file"]);
        assert_eq!(args(&Op::Project("a b".into()), None), None);
        assert_eq!(args(&Op::Folder("x".into()), None), None);
    }

    #[test]
    fn time_parsing() {
        assert_eq!(parse_time("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_time("2027-01-02T07:30:00Z"), Some(1_798_875_000));
        assert_eq!(parse_time("2027-01-02T07:30:00.123456Z"), Some(1_798_875_000));
        assert_eq!(parse_time("2027-01-02T07:30:00"), Some(1_798_875_000));
        assert_eq!(parse_time("2027-01-02T08:30:00+01:00"), Some(1_798_875_000));
        assert_eq!(parse_time("2027-01-02T02:00:00-05:30"), Some(1_798_875_000));
        assert_eq!(parse_time("2024-02-29T00:00:00Z"), Some(1_709_164_800));
        assert_eq!(parse_time("1969-12-31T23:59:59Z"), Some(-1));
        for bad in ["", "2027-01-02", "2027-13-02T00:00:00Z", "2025-02-29T00:00:00Z", "2027-01-02T24:00:00Z", "2027-01-02T07:30:00.Z", "2027-01-02T07:30:00Zx", "2027-01-02T07:30:00+1", "２０２７-01-02T07:30:00Z"] {
            assert_eq!(parse_time(bad), None, "{bad}");
        }
    }

    #[test]
    fn top_bar_reading() {
        let v = |schema_ok, closed, needs_you| View { status: Arc::new(Status { schema_ok, needs_you, ..Default::default() }), closed };
        assert_eq!(chip(&v(true, false, 2)), ("2 need you".to_string(), true));
        assert_eq!(chip(&v(true, false, 1)), ("1 needs you".to_string(), true));
        assert_eq!(chip(&v(true, false, 0)), ("N5 quiet".to_string(), false));
        assert_eq!(chip(&v(true, true, 5)), ("N5 closed".to_string(), false), "never a live count while closed");
        assert!(!chip(&v(false, false, 5)).1);
    }

    #[test]
    fn staleness() {
        let mut s = Status { schema_ok: true, written_at: Some(1000), pid: 7, ..Default::default() };
        let yes = |_| true;
        assert!(!is_closed(&s, 1000, yes));
        assert!(!is_closed(&s, 1180, yes), "exactly 3 minutes is still fresh");
        assert!(is_closed(&s, 1181, yes));
        assert!(!is_closed(&s, 900, yes), "a clock a little behind is fine");
        assert!(is_closed(&s, 1000, |_| false), "pid not n5");
        assert!(is_closed(&s, 1000, |p| p == 8));
        assert!(!is_closed(&s, 1000, |p| p == 7));
        s.written_at = None;
        assert!(is_closed(&s, 1000, yes), "no time = closed");
        assert!(is_n5_image(r"C:\Users\x\AppData\Local\N5\N5.EXE") && is_n5_image("n5.exe"));
        assert!(!is_n5_image(r"C:\x\n5.exe.bak") && !is_n5_image(r"C:\x\not5.exe") && !is_n5_image(""));
        assert!(!pid_is_n5(0));
        assert!(!pid_is_n5(std::process::id()), "the test program is not n5.exe");
    }

    #[test]
    fn watcher_reads_only_on_change() {
        let dir = std::env::temp_dir().join(format!("sigma5-n5-watch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("status.json");
        let mut w = Watcher::with(path.clone(), |_| true, || 1_798_875_060);
        assert!(!w.poll(true) && w.view.is_none(), "missing file: nothing, no error");
        std::fs::write(&path, FULL).unwrap();
        assert!(w.poll(true));
        let v = w.view.clone().unwrap();
        assert!(!v.closed && v.status.projects.len() == 2);
        assert!(!w.poll(true), "unchanged");
        assert!(!w.poll(false), "throttled");
        // Broken JSON: the last good state stays.
        std::fs::write(&path, "{ broken").unwrap();
        assert!(!w.poll(true));
        assert_eq!(w.view, Some(v.clone()));
        // Too big: ignored too.
        std::fs::write(&path, " ".repeat(MAX_FILE as usize + 1)).unwrap();
        assert!(!w.poll(true));
        assert_eq!(w.view, Some(v));
        // Other schema: one state with nothing in it.
        std::fs::write(&path, r#"{"schema":9}"#).unwrap();
        assert!(w.poll(true));
        assert!(!w.view.as_ref().unwrap().status.schema_ok);
        // Closed once the clock passes 3 minutes.
        std::fs::write(&path, FULL).unwrap();
        assert!(w.poll(true) && !w.view.as_ref().unwrap().closed);
        w.clock = || 1_798_875_000 + 181;
        assert!(w.poll(true) && w.view.as_ref().unwrap().closed);
        std::fs::remove_file(&path).unwrap();
        assert!(w.poll(true) && w.view.is_none(), "file gone: invisible again");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn query_prefix() {
        assert_eq!(q("n5"), Some(Parsed::Glance(String::new())));
        assert_eq!(q("  N5  "), Some(Parsed::Glance(String::new())));
        assert_eq!(q("N5 sigma"), Some(Parsed::Glance("sigma".into())));
        for s in ["", "n", "n55", "n5x lab", "5 lab", "an5", "g n5", "ñ5"] {
            assert_eq!(q(s), None, "{s:?}");
        }
        assert_eq!(q("n5\tsigma5"), Some(Parsed::Desk(vec![3])));
    }

    #[test]
    fn query_exact_names() {
        assert_eq!(q("n5 lab notes"), Some(Parsed::Desk(vec![1])));
        assert_eq!(q("n5 LAB-NOTES"), Some(Parsed::Desk(vec![1])));
        assert_eq!(q("n5 labnotes"), Some(Parsed::Desk(vec![1])));
        assert_eq!(q("n5 rocket-engine"), Some(Parsed::Desk(vec![0])));
        assert_eq!(q("n5 lab notes fix the icon"), Some(Parsed::Message(vec![1], "fix the icon".into())));
        assert_eq!(q("n5 labnotes fix x"), Some(Parsed::Message(vec![1], "fix x".into())));
        assert_eq!(q("n5 lab-notes   Fix  X  "), Some(Parsed::Message(vec![1], "Fix  X".into())));
        assert_eq!(q("n5 sigma5 ship it"), Some(Parsed::Message(vec![3], "ship it".into())));
    }

    #[test]
    fn query_prefix_and_ambiguity() {
        // Unique prefix of 3+ characters of the first word.
        assert_eq!(q("n5 roc check nozzle"), Some(Parsed::Message(vec![0], "check nozzle".into())));
        assert_eq!(q("n5 sig hello"), Some(Parsed::Message(vec![3], "hello".into())));
        // Ambiguous: every candidate.
        assert_eq!(q("n5 lab fix x"), Some(Parsed::Message(vec![1, 2], "fix x".into())));
        // Too short, unknown, or no message: a filter.
        assert_eq!(q("n5 ro fix"), Some(Parsed::Glance("ro fix".into())));
        assert_eq!(q("n5 zzz fix"), Some(Parsed::Glance("zzz fix".into())));
        assert_eq!(q("n5 lab"), Some(Parsed::Glance("lab".into())));
        // An exact name wins over a prefix of another, and the longest run wins.
        let mut ps = sample();
        ps.push(p("lab", "Lab"));
        assert_eq!(parse_query("n5 lab fix x", &ps), Some(Parsed::Message(vec![5], "fix x".into())));
        assert_eq!(parse_query("n5 lab notes fix x", &ps), Some(Parsed::Message(vec![1], "fix x".into())));
        // Two projects with the same name.
        ps.push(p("lab-2", "Lab Notes"));
        assert_eq!(parse_query("n5 lab notes", &ps), Some(Parsed::Desk(vec![1, 6])));
        // Name of one is the id of another.
        assert_eq!(parse_query("n5 lab-2 hi", &ps), Some(Parsed::Message(vec![6], "hi".into())));
    }

    #[test]
    fn query_unicode() {
        assert_eq!(q("n5 über brücke Ünïcode ✓ text"), Some(Parsed::Message(vec![4], "Ünïcode ✓ text".into())));
        assert_eq!(q("n5 ÜBER-BRÜCKE"), Some(Parsed::Desk(vec![4])));
        assert_eq!(q("n5 übe hi 😀"), Some(Parsed::Message(vec![4], "hi 😀".into())));
        assert_eq!(q("n5 😀 hi"), Some(Parsed::Glance("😀 hi".into())));
        assert_eq!(q("n5 lab notes\u{a0}fix"), Some(Parsed::Message(vec![1], "fix".into())));
    }

    #[test]
    fn glance_order_puts_waiting_first() {
        let mut ps = vec![p("a", "A"), p("b", "B"), p("c", "C"), p("d", "D")];
        ps[0].desk = Some(3);
        ps[1].desk = Some(1);
        ps[2].desk = None;
        ps[3].desk = Some(2);
        ps[3].waits = 2;
        ps[2].waits = 1;
        assert_eq!(glance_order(&ps), [3, 2, 1, 0]);
        ps[2].waits = 0;
        ps[3].waits = 0;
        assert_eq!(glance_order(&ps), [1, 3, 0, 2]);
    }

    #[test]
    fn exe_lookup() {
        let local = Path::new(r"C:\L");
        let all = |_: &Path| true;
        let none = |_: &Path| false;
        assert_eq!(find_exe(Some(local), Some(r"C:\x\n5.exe"), &all), Some(PathBuf::from(r"C:\L\N5\n5.exe")));
        let only = |p: &Path| p == Path::new(r"C:\x\n5.exe");
        assert_eq!(find_exe(Some(local), Some(r"C:\x\n5.exe"), &only), Some(PathBuf::from(r"C:\x\n5.exe")));
        assert_eq!(find_exe(None, Some(r"C:\x\N5.EXE"), &all), Some(PathBuf::from(r"C:\x\N5.EXE")));
        for bad in [r"n5.exe", r"C:\x\evil.exe", r"C:\x\n5.exe\..\a.exe.txt", r"\\server\share\n5.exe", r"\\?\C:\x\n5.exe", r"x\n5.exe", ""] {
            assert_eq!(find_exe(Some(local), Some(bad), &all), Some(PathBuf::from(r"C:\L\N5\n5.exe")), "{bad}: installed copy wins");
            assert_eq!(find_exe(None, Some(bad), &all), None, "{bad}");
        }
        assert_eq!(find_exe(Some(local), Some(r"C:\x\n5.exe"), &none), None, "must exist");
        assert_eq!(find_exe(None, None, &all), None);
    }

    #[test]
    fn command_arguments() {
        assert_eq!(args(&Op::Project("rocket-engine".into()), None).unwrap(), ["open", "project:rocket-engine"]);
        assert_eq!(args(&Op::Waiting, None).unwrap(), ["open", "waiting"]);
        assert_eq!(args(&Op::Assistant, None).unwrap(), ["open", "assistant"]);
        let d = Path::new(r"C:\Users\A B\AppData\Local\Temp\n5-draft-00.txt");
        let m = Op::Message("lab-notes".into(), "say \"hi\" & more".into());
        assert_eq!(args(&m, Some(d)).unwrap(), ["open", "project:lab-notes", "--draft-file", r"C:\Users\A B\AppData\Local\Temp\n5-draft-00.txt"]);
        assert_eq!(args(&m, None), None, "a message needs its draft file");
    }

    #[test]
    fn drafts() {
        assert_eq!(draft_name(0xAB), "n5-draft-000000000000000000000000000000ab.txt");
        assert_eq!(draft_name(u128::MAX).len(), "n5-draft-".len() + 32 + ".txt".len());
        let dir = std::env::temp_dir().join(format!("sigma5-n5-draft-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let msg = "Fix the icon ✓ 😀\nsecond line";
        let a = write_draft(&dir, msg).unwrap();
        let b = write_draft(&dir, msg).unwrap();
        assert_ne!(a, b);
        assert_eq!(std::fs::read(&a).unwrap(), msg.as_bytes(), "UTF-8, no BOM");
        let name = a.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with("n5-draft-") && name.ends_with(".txt") && name[9..name.len() - 4].bytes().all(|c| c.is_ascii_hexdigit()));
        assert!(write_draft(&dir, &"a".repeat(MAX_DRAFT)).is_ok());
        assert!(write_draft(&dir, &"a".repeat(MAX_DRAFT + 1)).is_err());
        assert!(write_draft(&dir, &"é".repeat(MAX_DRAFT / 2 + 1)).is_err(), "limit is in bytes");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 3, "a refused draft leaves no file");
        assert!(write_draft(&dir.join("missing"), "x").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Live: both halves together, with a test copy of N5 (never the installed one).
    /// `N5_TRIAL_EXE=<n5.exe> N5_DATA_DIR=<its records> cargo test --release n5_joint -- --ignored --nocapture`
    /// Opens N5's window on the desktop the test runs on.
    #[test]
    #[ignore]
    fn n5_joint() {
        let exe = PathBuf::from(std::env::var("N5_TRIAL_EXE").unwrap());
        let data = PathBuf::from(std::env::var("N5_DATA_DIR").unwrap());
        let drafts = || std::fs::read_to_string(data.join("drafts.json")).unwrap_or_default();
        let wait = |what: &str, ok: &mut dyn FnMut() -> bool| {
            let t = Instant::now();
            while !ok() {
                assert!(t.elapsed().as_secs() < 40, "timed out: {what}");
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
            println!("{what}: ok after {:.1} s", t.elapsed().as_secs_f32());
        };
        let mut w = Watcher::with(data.join("status").join("status.json"), pid_is_n5, now);
        w.poll(true);
        assert!(w.view.as_ref().is_none_or(|v| v.closed), "N5 (test) must be closed at the start");
        let stamp = now();
        for (n, what) in [(1, "message while N5 is closed"), (2, "message while N5 is open")] {
            let typed = format!("n5 Sample Rover joint {stamp} no {n}: \"quotes\" & Ω – done");
            let Some(Parsed::Message(hit, text)) = parse_query(&typed, &w.view.as_ref().unwrap().status.projects) else { panic!("{typed}") };
            let id = w.view.as_ref().unwrap().status.projects[hit[0]].id.clone();
            start(&exe, &Op::Message(id, text)).unwrap();
            wait(what, &mut || drafts().contains(&format!("joint {stamp} no {n}: \\\"quotes\\\" & Ω – done")));
            wait("N5 seen as open", &mut || {
                w.poll(true);
                !w.view.as_ref().unwrap().closed
            });
        }
        assert!(drafts().contains(&format!("joint {stamp} no 1")), "the first message is still there");
        let v = w.view.clone().unwrap();
        println!("{:?}: {:?}", chip(&v), v.status.projects.iter().map(|p| (&p.name, p.call, p.waits, p.silenced_until)).collect::<Vec<_>>());
        assert!(v.status.schema_ok && v.status.needs_you == 1 && v.status.projects.len() == 3);
        for op in [Op::Project("sample-notes".into()), Op::Waiting, Op::Assistant] {
            start(&exe, &op).unwrap();
        }
        let left = std::fs::read_dir(std::env::temp_dir()).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with("n5-draft-")).count();
        assert_eq!(left, 0, "N5 deleted the draft files");
    }
}
