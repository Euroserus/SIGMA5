//! Storage: what is using the space on each drive.
//!
//! A drive is scanned by a few worker threads sharing one queue of folders
//! (`std::fs::read_dir` gets sizes and attributes from FindFirstFile with no
//! extra calls). Only folders are kept, in one flat tree with sizes summed
//! up from their files; a folder's files are listed again when it's opened.
//! The largest files are kept separately. About 30 bytes per folder, so a
//! whole 1 TB drive fits in a few MB, and it's all freed with the window.
//!
//! Files that are only in the cloud (OneDrive placeholders) take no space
//! and aren't counted. Links and junctions aren't followed, so nothing is
//! counted twice (except hard links, as in Explorer).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};

use crate::drives::Drive;

/// Files at least this big are candidates for the Large Files list.
const BIG_MIN: u64 = 16 << 20;
/// How many of the largest files are kept.
const BIG_KEEP: usize = 1000;
const NO_PARENT: u32 = u32::MAX;

/// Where the space goes. The order is fixed: it is the chart's colour order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Cat {
    Games,
    Media,
    Pictures,
    Apps,
    AppData,
    Documents,
    System,
    Other,
}

pub const N_CAT: usize = 8;

impl Cat {
    pub const ALL: [Cat; N_CAT] =
        [Cat::Games, Cat::Media, Cat::Pictures, Cat::Apps, Cat::AppData, Cat::Documents, Cat::System, Cat::Other];

    pub fn name(self) -> &'static str {
        match self {
            Cat::Games => "Games",
            Cat::Media => "Videos & Music",
            Cat::Pictures => "Pictures",
            Cat::Apps => "Apps",
            Cat::AppData => "App Data",
            Cat::Documents => "Documents",
            Cat::System => "System",
            Cat::Other => "Other",
        }
    }

    fn from_u8(v: u8) -> Option<Cat> {
        Cat::ALL.get(v as usize).copied()
    }

    /// A file's category from its extension.
    pub fn of_file(name: &str) -> Cat {
        let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
        match ext.as_str() {
            "mp4" | "mkv" | "mov" | "avi" | "wmv" | "webm" | "m4v" | "flv" | "mts" | "m2ts" | "mpg" | "mpeg" | "mp3"
            | "wav" | "flac" | "m4a" | "aac" | "ogg" | "wma" | "opus" | "aiff" | "flp" => Cat::Media,
            "jpg" | "jpeg" | "png" | "gif" | "bmp" | "webp" | "heic" | "heif" | "tif" | "tiff" | "raw" | "cr2" | "cr3"
            | "nef" | "arw" | "dng" | "psd" | "svg" | "ai" | "xcf" | "kra" | "aseprite" | "blend" => Cat::Pictures,
            "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "txt" | "md" | "odt" | "ods" | "csv" | "epub"
            | "one" | "sldprt" | "sldasm" | "slddrw" | "step" | "stp" | "iges" | "igs" | "stl" | "3mf" | "dwg" | "dxf"
            | "f3d" | "ipt" | "iam" | "idw" => Cat::Documents,
            _ => Cat::Other,
        }
    }
}

/// The category a folder gives everything inside it, if any.
pub fn folder_cat(lower: &str, parent: Option<Cat>, at_root: bool) -> Option<Cat> {
    if at_root {
        match lower {
            "windows" | "windows.old" | "recovery" | "system volume information" | "$windows.~bt" | "$windows.~ws"
            | "$winreagent" | "$sysreset" => return Some(Cat::System),
            "program files" | "program files (x86)" | "programdata" => return Some(Cat::Apps),
            "xboxgames" | "steamlibrary" => return Some(Cat::Games),
            _ => {}
        }
    }
    match (lower, parent) {
        (_, Some(Cat::System | Cat::Games | Cat::AppData)) => parent,
        ("steamapps" | "epic games" | "gog games" | "riot games" | "ea games" | "xboxgames" | "ubisoft game launcher", _) => {
            Some(Cat::Games)
        }
        ("appdata", None) => Some(Cat::AppData),
        _ => parent,
    }
}

/// Space a file takes: none for cloud-only placeholders.
fn on_disk(md: &std::fs::Metadata) -> u64 {
    use std::os::windows::fs::MetadataExt;
    const OFFLINE: u32 = 0x1000;
    const RECALL_ON_OPEN: u32 = 0x40000;
    const RECALL_ON_DATA_ACCESS: u32 = 0x40_0000;
    if md.file_attributes() & (OFFLINE | RECALL_ON_OPEN | RECALL_ON_DATA_ACCESS) != 0 { 0 } else { md.len() }
}

fn unix_secs(md: &std::fs::Metadata) -> u64 {
    md.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs())
}

#[derive(Clone, Copy, Debug)]
pub struct Dir {
    pub parent: u32,
    name_off: u32,
    name_len: u16,
    /// `Cat` as u8, or 255 when the folder gives no category.
    cat: u8,
    /// Couldn't be read (access denied).
    pub denied: bool,
    /// Bytes of everything inside.
    pub size: u64,
    /// Files inside, at any depth.
    pub files: u32,
    /// Deleted since the scan.
    gone: bool,
}

#[derive(Clone, Debug)]
pub struct BigFile {
    pub dir: u32,
    pub name: String,
    pub size: u64,
    /// Last modified, Unix seconds.
    pub mtime: u64,
    pub cat: Cat,
}

/// A finished scan of one drive.
pub struct Scan {
    pub drive: Drive,
    dirs: Vec<Dir>,
    names: String,
    /// Children of each folder, biggest first: `kids[kid_at[i]..kid_at[i + 1]]`.
    kids: Vec<u32>,
    kid_at: Vec<u32>,
    /// The largest files, biggest first.
    pub big: Vec<BigFile>,
    pub cats: [u64; N_CAT],
    pub finished: std::time::Instant,
}

/// Live counters while a scan runs.
#[derive(Default)]
pub struct Progress {
    pub files: AtomicU64,
    pub bytes: AtomicU64,
    pub cancel: AtomicBool,
}

struct Task {
    id: u32,
    path: PathBuf,
    cat: Option<Cat>,
}

#[derive(Default)]
struct Queue {
    tasks: Vec<Task>,
    busy: usize,
}

#[derive(Default)]
struct Tree {
    dirs: Vec<Dir>,
    names: String,
    big: Vec<BigFile>,
    cats: [u64; N_CAT],
}

impl Tree {
    fn push(&mut self, parent: u32, name: &str, cat: Option<Cat>) -> u32 {
        let off = self.names.len() as u32;
        let name = &name[..floor_char(name, u16::MAX as usize)];
        self.names.push_str(name);
        self.dirs.push(Dir {
            parent,
            name_off: off,
            name_len: name.len() as u16,
            cat: cat.map_or(255, |c| c as u8),
            denied: false,
            size: 0,
            files: 0,
            gone: false,
        });
        (self.dirs.len() - 1) as u32
    }
}

fn floor_char(s: &str, max: usize) -> usize {
    let mut i = max.min(s.len());
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Scans a whole drive with `threads` workers. Returns None if cancelled.
pub fn scan(drive: Drive, threads: usize, progress: &Progress) -> Option<Scan> {
    let root = drive.root();
    let mut tree = Tree::default();
    tree.push(NO_PARENT, &root.to_string_lossy(), None);
    let tree = Mutex::new(tree);
    let queue = (Mutex::new(Queue { tasks: vec![Task { id: 0, path: root, cat: None }], busy: 0 }), Condvar::new());
    std::thread::scope(|s| {
        for _ in 0..threads.max(1) {
            s.spawn(|| worker(&tree, &queue, progress));
        }
    });
    if progress.cancel.load(Ordering::Relaxed) {
        return None;
    }
    let mut tree = tree.into_inner().unwrap();
    // Children were always added after their parent, so one backwards pass sums everything up.
    for i in (1..tree.dirs.len()).rev() {
        let (size, files, p) = (tree.dirs[i].size, tree.dirs[i].files, tree.dirs[i].parent as usize);
        tree.dirs[p].size += size;
        tree.dirs[p].files += files;
    }
    tree.big.sort_by(|a, b| b.size.cmp(&a.size));
    tree.big.truncate(BIG_KEEP);
    tree.big.shrink_to_fit();
    let mut scan = Scan {
        drive,
        dirs: tree.dirs,
        names: tree.names,
        kids: Vec::new(),
        kid_at: Vec::new(),
        big: tree.big,
        cats: tree.cats,
        finished: std::time::Instant::now(),
    };
    scan.index_children();
    Some(scan)
}

fn worker(tree: &Mutex<Tree>, (queue, cv): &(Mutex<Queue>, Condvar), progress: &Progress) {
    loop {
        let task = {
            let mut q = queue.lock().unwrap();
            loop {
                if progress.cancel.load(Ordering::Relaxed) {
                    q.tasks.clear();
                }
                if let Some(t) = q.tasks.pop() {
                    q.busy += 1;
                    break t;
                }
                if q.busy == 0 {
                    cv.notify_all();
                    return;
                }
                q = cv.wait(q).unwrap();
            }
        };
        let new = scan_dir(tree, &task, progress);
        let mut q = queue.lock().unwrap();
        q.busy -= 1;
        let n = new.len();
        q.tasks.extend(new);
        if n > 1 {
            cv.notify_all();
        } else {
            cv.notify_one();
        }
        if q.busy == 0 && q.tasks.is_empty() {
            cv.notify_all();
        }
    }
}

/// Reads one folder: adds its subfolders to the tree (returning them as new
/// tasks) and its files' sizes to its own.
fn scan_dir(tree: &Mutex<Tree>, task: &Task, progress: &Progress) -> Vec<Task> {
    let Ok(rd) = std::fs::read_dir(&task.path) else {
        let mut t = tree.lock().unwrap();
        t.dirs[task.id as usize].denied = true;
        return Vec::new();
    };
    let at_root = task.path.parent().is_none();
    let mut subdirs: Vec<(String, Option<Cat>)> = Vec::new();
    let mut own = 0u64;
    let mut files = 0u32;
    let mut cats = [0u64; N_CAT];
    let mut big = Vec::new();
    for de in rd.flatten() {
        let Ok(md) = de.metadata() else { continue };
        let name = de.file_name().to_string_lossy().into_owned();
        if md.file_type().is_symlink() {
            continue; // links and junctions point at space counted elsewhere
        }
        if md.is_dir() {
            if at_root && name.eq_ignore_ascii_case("$Recycle.Bin") {
                continue; // measured live (see `recycle_bin`): it changes with every deletion
            }
            let cat = folder_cat(&name.to_ascii_lowercase(), task.cat, at_root);
            subdirs.push((name, cat));
            continue;
        }
        let size = on_disk(&md);
        own += size;
        files += 1;
        // The page, swap and hibernation files at the top of the drive are Windows'.
        let cat = if at_root && name.ends_with(".sys") { Cat::System } else { task.cat.unwrap_or_else(|| Cat::of_file(&name)) };
        cats[cat as usize] += size;
        if size >= BIG_MIN {
            big.push(BigFile { dir: task.id, mtime: unix_secs(&md), name, size, cat });
        }
    }
    progress.files.fetch_add(files as u64, Ordering::Relaxed);
    progress.bytes.fetch_add(own, Ordering::Relaxed);
    let mut t = tree.lock().unwrap();
    let d = &mut t.dirs[task.id as usize];
    d.size += own;
    d.files += files;
    for (i, c) in cats.iter().enumerate() {
        t.cats[i] += c;
    }
    t.big.extend(big);
    if t.big.len() > BIG_KEEP * 4 {
        t.big.sort_by(|a, b| b.size.cmp(&a.size));
        t.big.truncate(BIG_KEEP);
    }
    subdirs
        .into_iter()
        .map(|(name, cat)| {
            let id = t.push(task.id, &name, cat);
            Task { id, path: task.path.join(&name), cat }
        })
        .collect()
}

/// One row of a folder listing: a subfolder from the tree, or a file.
#[derive(Clone, Debug)]
pub struct Child {
    pub name: String,
    pub path: PathBuf,
    pub size: u64,
    pub is_dir: bool,
    /// The folder's tree id (folders only).
    pub dir: Option<u32>,
    /// Files inside (folders), or last modified in Unix seconds (files).
    pub files: u32,
    pub mtime: u64,
}

impl Scan {
    fn index_children(&mut self) {
        let n = self.dirs.len();
        let mut count = vec![0u32; n + 1];
        for d in self.dirs.iter().skip(1) {
            count[d.parent as usize + 1] += 1;
        }
        for i in 0..n {
            count[i + 1] += count[i];
        }
        let mut fill = count.clone();
        let mut kids = vec![0u32; n.saturating_sub(1)];
        for (i, d) in self.dirs.iter().enumerate().skip(1) {
            let p = d.parent as usize;
            kids[fill[p] as usize] = i as u32;
            fill[p] += 1;
        }
        for i in 0..n {
            let (a, b) = (count[i] as usize, count[i + 1] as usize);
            let dirs = &self.dirs;
            kids[a..b].sort_by(|x, y| dirs[*y as usize].size.cmp(&dirs[*x as usize].size));
        }
        self.kids = kids;
        self.kid_at = count;
    }

    pub fn dir(&self, id: u32) -> &Dir {
        &self.dirs[id as usize]
    }

    pub fn name(&self, id: u32) -> &str {
        let d = &self.dirs[id as usize];
        &self.names[d.name_off as usize..d.name_off as usize + d.name_len as usize]
    }

    pub fn cat(&self, id: u32) -> Option<Cat> {
        Cat::from_u8(self.dirs[id as usize].cat)
    }

    /// Subfolders, biggest first.
    pub fn children(&self, id: u32) -> impl Iterator<Item = u32> + '_ {
        let i = id as usize;
        self.kids[self.kid_at[i] as usize..self.kid_at[i + 1] as usize].iter().copied().filter(|&k| !self.dirs[k as usize].gone)
    }

    pub fn path(&self, id: u32) -> PathBuf {
        let mut parts = Vec::new();
        let mut cur = id;
        while cur != NO_PARENT {
            parts.push(self.name(cur));
            cur = self.dirs[cur as usize].parent;
        }
        parts.iter().rev().collect()
    }

    #[cfg(test)]
    pub fn total(&self) -> u64 {
        self.dirs[0].size
    }

    /// The folder at `path`, if it's on this drive and was scanned.
    pub fn find(&self, path: &Path) -> Option<u32> {
        let rest = path.strip_prefix(self.drive.root()).ok()?;
        let mut cur = 0u32;
        for part in rest.components() {
            let part = part.as_os_str().to_string_lossy();
            cur = self.children(cur).find(|&k| self.name(k).eq_ignore_ascii_case(&part))?;
        }
        Some(cur)
    }

    /// A folder's contents, biggest first: subfolders from the scan, files
    /// read now. Past `max_files`, the smallest files are left out.
    pub fn list(&self, id: u32, max_files: usize) -> Vec<Child> {
        let path = self.path(id);
        let mut out: Vec<Child> = self
            .children(id)
            .map(|k| Child {
                name: self.name(k).to_string(),
                path: path.join(self.name(k)),
                size: self.dirs[k as usize].size,
                is_dir: true,
                dir: Some(k),
                files: self.dirs[k as usize].files,
                mtime: 0,
            })
            .collect();
        if let Ok(rd) = std::fs::read_dir(&path) {
            let mut files: Vec<Child> = rd
                .flatten()
                .filter_map(|de| {
                    let md = de.metadata().ok()?;
                    (!md.is_dir() && !md.file_type().is_symlink()).then(|| Child {
                        name: de.file_name().to_string_lossy().into_owned(),
                        path: de.path(),
                        size: on_disk(&md),
                        is_dir: false,
                        dir: None,
                        files: 0,
                        mtime: unix_secs(&md),
                    })
                })
                .collect();
            files.sort_by(|a, b| b.size.cmp(&a.size));
            files.truncate(max_files);
            out.extend(files);
        }
        out.sort_by(|a, b| b.size.cmp(&a.size).then_with(|| a.name.cmp(&b.name)));
        out
    }


    /// Takes something deleted (or recycled) out of the totals: the `bytes`
    /// and `files` it held, and its bytes by category.
    pub fn forget(&mut self, path: &Path, bytes: u64, files: u32, cats: &[u64; N_CAT]) {
        let mut at = match self.find(path) {
            Some(id) => {
                self.dirs[id as usize].gone = true;
                Some(self.dirs[id as usize].parent)
            }
            None => path.parent().and_then(|p| self.find(p)),
        };
        while let Some(id) = at.filter(|&i| i != NO_PARENT) {
            let d = &mut self.dirs[id as usize];
            d.size = d.size.saturating_sub(bytes);
            d.files = d.files.saturating_sub(files);
            at = Some(d.parent);
        }
        for (t, c) in self.cats.iter_mut().zip(cats) {
            *t = t.saturating_sub(*c);
        }
        let keep: Vec<bool> = self.big.iter().map(|b| !self.big_path(b).starts_with(path)).collect();
        let mut i = 0;
        self.big.retain(|_| {
            i += 1;
            keep[i - 1]
        });
    }

    /// Full path of a big file.
    pub fn big_path(&self, b: &BigFile) -> PathBuf {
        self.path(b.dir).join(&b.name)
    }
}

/// Folders worth pointing out on a drive, found once per scan.
#[derive(Clone, Debug, Default)]
pub struct Insights {
    pub downloads: Option<u32>,
    pub temp: Option<u32>,
    /// Cache folders apps keep in AppData (outermost only), biggest first.
    pub caches: Vec<u32>,
    /// Each app's folder in AppData (Local, Roaming, LocalLow), biggest first.
    pub apps: Vec<u32>,
    /// Installed games in game libraries, biggest first.
    pub games: Vec<u32>,
    /// The drive's top folders and the user's main folders, biggest first.
    pub folders: Vec<u32>,
}

/// Game library folders: each subfolder is a game.
const GAME_LIBRARIES: &[&str] = &["epic games", "xboxgames", "gog games", "riot games", "ea games"];
/// Caches smaller than this aren't worth listing.
const CACHE_MIN: u64 = 20 << 20;
/// Launchers' own small folders in game libraries aren't games.
const GAME_MIN: u64 = 300 << 20;

/// AppData folders that hold many apps rather than being one.
pub fn is_group(name: &str) -> bool {
    ["packages", "programs", "microsoft"].iter().any(|g| g.eq_ignore_ascii_case(name))
}

/// A readable name for an app's folder: Store packages
/// ("SpotifyAB.SpotifyMusic_zpdnekdrzrea0") become "SpotifyMusic".
pub fn app_name(folder: &str) -> String {
    match folder.split_once('_') {
        Some((id, hash)) if hash.len() == 13 && hash.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()) => {
            id.rsplit('.').next().unwrap_or(id).to_string()
        }
        _ => folder.to_string(),
    }
}

fn is_cache_name(lower: &str) -> bool {
    lower.contains("cache") || lower == "crashdumps"
}

impl Scan {
    pub fn insights(&self) -> Insights {
        let mut ins = Insights::default();
        let home = std::env::var_os("USERPROFILE").map(PathBuf::from);
        let home_id = home.as_deref().and_then(|h| self.find(h));
        ins.downloads = home.as_ref().and_then(|h| self.find(&h.join("Downloads")));
        ins.temp = std::env::var_os("TEMP").and_then(|t| self.find(Path::new(&t)));

        // Each app's AppData folder, and the caches inside.
        if let Some(appdata) = home.as_ref().and_then(|h| self.find(&h.join("AppData"))) {
            for area in self.children(appdata) {
                for app in self.children(area) {
                    // Folders that group many apps are listed by what's inside.
                    if Some(app) == ins.temp {
                        continue; // shown on its own
                    }
                    let lower = self.name(app).to_ascii_lowercase();
                    if is_group(&lower) {
                        ins.apps.extend(self.children(app));
                    } else {
                        ins.apps.push(app);
                    }
                }
            }
            let mut stack: Vec<u32> = vec![appdata];
            while let Some(id) = stack.pop() {
                for k in self.children(id) {
                    if self.dir(k).size < CACHE_MIN {
                        continue; // sizes only shrink further down
                    }
                    if is_cache_name(&self.name(k).to_ascii_lowercase()) {
                        ins.caches.push(k);
                    } else if Some(k) != ins.temp {
                        stack.push(k);
                    }
                }
            }
        }

        // Games: subfolders of Steam's steamapps\common and other launchers' libraries.
        for (i, d) in self.dirs.iter().enumerate().skip(1) {
            if d.gone {
                continue;
            }
            let lower = self.name(i as u32).to_ascii_lowercase();
            let library = GAME_LIBRARIES.contains(&lower.as_str())
                || (lower == "common" && self.name(d.parent).eq_ignore_ascii_case("steamapps"));
            if library && !self.path(i as u32).components().any(|c| c.as_os_str().eq_ignore_ascii_case("ProgramData")) {
                ins.games.extend(self.children(i as u32).filter(|&k| self.dir(k).size >= GAME_MIN));
            }
        }

        // The drive's own top folders (but Users is too broad) and the user's main folders.
        ins.folders = self
            .children(0)
            .filter(|&k| !self.name(k).eq_ignore_ascii_case("Users") && !self.name(k).starts_with('$'))
            .chain(home_id.into_iter().flat_map(|h| self.children(h)))
            .collect();

        for list in [&mut ins.caches, &mut ins.apps, &mut ins.games, &mut ins.folders] {
            list.sort_by(|a, b| self.dir(*b).size.cmp(&self.dir(*a).size));
            list.retain(|&k| self.dir(k).size > 0);
        }
        ins.apps.truncate(60);
        ins.caches.truncate(60);
        ins
    }
}

/// What deleting `path` frees, counted the way a scan counts it: (bytes,
/// files, bytes by category). `cat` is the category its folder gives it.
pub fn measure(path: &Path, cat: Option<Cat>) -> (u64, u32, [u64; N_CAT]) {
    let mut cats = [0u64; N_CAT];
    let (mut bytes, mut files) = (0u64, 0u32);
    let Ok(md) = std::fs::symlink_metadata(path) else { return (0, 0, cats) };
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if !md.is_dir() {
        let size = on_disk(&md);
        cats[cat.unwrap_or_else(|| Cat::of_file(&name)) as usize] = size;
        return (size, 1, cats);
    }
    let at_root = path.parent().is_some_and(|p| p.parent().is_none());
    let mut stack = vec![(path.to_path_buf(), folder_cat(&name.to_ascii_lowercase(), cat, at_root))];
    while let Some((dir, cat)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for de in rd.flatten() {
            let Ok(md) = de.metadata() else { continue };
            if md.file_type().is_symlink() {
                continue;
            }
            let name = de.file_name().to_string_lossy().into_owned();
            if md.is_dir() {
                stack.push((de.path(), folder_cat(&name.to_ascii_lowercase(), cat, false)));
            } else {
                let size = on_disk(&md);
                bytes += size;
                files += 1;
                cats[cat.unwrap_or_else(|| Cat::of_file(&name)) as usize] += size;
            }
        }
    }
    (bytes, files, cats)
}

/// The Recycle Bin on a drive: (bytes, items).
pub fn recycle_bin(root: &Path) -> (u64, u64) {
    use windows::Win32::UI::Shell::{SHQUERYRBINFO, SHQueryRecycleBinW};
    let w = crate::util::wide(&root.to_string_lossy());
    let mut info = SHQUERYRBINFO { cbSize: std::mem::size_of::<SHQUERYRBINFO>() as u32, ..Default::default() };
    match unsafe { SHQueryRecycleBinW(windows::core::PCWSTR(w.as_ptr()), &mut info) } {
        Ok(()) => (info.i64Size.max(0) as u64, info.i64NumItems.max(0) as u64),
        Err(_) => (0, 0),
    }
}

/// Moves `paths` to the Recycle Bin (or deletes them for good when
/// `permanent`), with Windows' progress window owned by `owner`. Windows
/// still asks before deleting anything too big for the Recycle Bin.
/// Returns false if it was cancelled or something failed.
pub fn delete(owner: windows::Win32::Foundation::HWND, paths: &[PathBuf], permanent: bool) -> bool {
    use windows::Win32::UI::Shell::{FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_WANTNUKEWARNING, SHFILEOPSTRUCTW, SHFileOperationW};
    if paths.is_empty() {
        return true;
    }
    // Paths, each null-terminated, then one more null.
    let mut from: Vec<u16> = Vec::new();
    for p in paths {
        from.extend(p.as_os_str().to_string_lossy().encode_utf16());
        from.push(0);
    }
    from.push(0);
    let flags = if permanent { FOF_NOCONFIRMATION.0 } else { FOF_ALLOWUNDO.0 | FOF_NOCONFIRMATION.0 | FOF_WANTNUKEWARNING.0 };
    let mut op = SHFILEOPSTRUCTW {
        hwnd: owner,
        wFunc: FO_DELETE,
        pFrom: windows::core::PCWSTR(from.as_ptr()),
        fFlags: flags as u16,
        ..Default::default()
    };
    unsafe { SHFileOperationW(&mut op) == 0 && !op.fAnyOperationsAborted.as_bool() }
}

/// Empties the Recycle Bin on one drive (Windows shows the progress).
pub fn empty_recycle_bin(owner: windows::Win32::Foundation::HWND, root: &Path) {
    use windows::Win32::UI::Shell::{SHERB_NOCONFIRMATION, SHERB_NOSOUND, SHEmptyRecycleBinW};
    let w = crate::util::wide(&root.to_string_lossy());
    unsafe {
        let _ = SHEmptyRecycleBinW(Some(owner), windows::core::PCWSTR(w.as_ptr()), SHERB_NOCONFIRMATION | SHERB_NOSOUND);
    }
}

/// Why something can't be selected for deletion here, if so: Windows,
/// installed programs, drive roots and the user's own main folders.
pub fn protected(path: &Path) -> Option<&'static str> {
    // Folder and file names below the drive.
    let comps: Vec<String> = path
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => Some(s.to_string_lossy().to_ascii_lowercase()),
            _ => None,
        })
        .collect();
    let n = comps.len();
    if n == 0 {
        return Some("A whole drive");
    }
    let top = comps[0].as_str();
    if matches!(
        top,
        "windows" | "program files" | "program files (x86)" | "programdata" | "recovery" | "system volume information" | "$recycle.bin" | "boot"
    ) {
        return Some("Part of Windows or an installed program");
    }
    if n == 1 && top.ends_with(".sys") {
        return Some("In use by Windows");
    }
    if let Some(home) = std::env::var_os("USERPROFILE").map(PathBuf::from) {
        if home.starts_with(path) {
            return Some("Holds your user folder");
        }
        if path.strip_prefix(&home).is_ok_and(|rest| rest.components().count() == 1) {
            return Some("One of your main folders: open it to clear what's inside");
        }
    }
    if top == "users" && n <= 2 {
        return Some("A user's folder");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn categories() {
        assert_eq!(Cat::of_file("Holiday.MP4"), Cat::Media);
        assert_eq!(Cat::of_file("bracket.SLDPRT"), Cat::Documents);
        assert_eq!(Cat::of_file("setup.exe"), Cat::Other);
        assert_eq!(folder_cat("windows", None, true), Some(Cat::System));
        assert_eq!(folder_cat("windows", None, false), None);
        assert_eq!(folder_cat("steamapps", Some(Cat::Apps), false), Some(Cat::Games));
        assert_eq!(folder_cat("appdata", None, false), Some(Cat::AppData));
        assert_eq!(folder_cat("music", Some(Cat::AppData), false), Some(Cat::AppData));
        assert_eq!(app_name("SpotifyAB.SpotifyMusic_zpdnekdrzrea0"), "SpotifyMusic");
        assert_eq!(app_name("Claude_pzs8sxrjxfjjc"), "Claude");
        assert_eq!(app_name("discord"), "discord");
        assert_eq!(app_name("my_folder"), "my_folder");
    }

    #[test]
    fn protects_system_and_main_folders() {
        assert!(protected(Path::new("C:\\")).is_some());
        assert!(protected(Path::new("C:\\Windows\\Temp\\x.tmp")).is_some());
        assert!(protected(Path::new("C:\\pagefile.sys")).is_some());
        assert!(protected(Path::new("C:\\Users")).is_some());
        assert!(protected(Path::new("S:\\SteamLibrary")).is_none());
        if let Some(home) = std::env::var_os("USERPROFILE").map(PathBuf::from) {
            assert!(protected(&home).is_some());
            assert!(protected(&home.join("Downloads")).is_some());
            assert!(protected(&home.join("Downloads").join("big.iso")).is_none());
        }
    }

    #[test]
    fn measures_a_tree() {
        let root = std::env::temp_dir().join(format!("sigma5-storage-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::write(root.join("a/clip.mp4"), vec![0u8; 3000]).unwrap();
        std::fs::write(root.join("a/b/notes.pdf"), vec![0u8; 1000]).unwrap();
        let (bytes, files, cats) = measure(&root, None);
        assert_eq!((bytes, files), (4000, 2));
        assert_eq!(cats[Cat::Media as usize], 3000);
        assert_eq!(cats[Cat::Documents as usize], 1000);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn deletes_for_good() {
        let root = std::env::temp_dir().join(format!("sigma5-delete-test-{}", std::process::id()));
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/a.txt"), b"x").unwrap();
        std::fs::write(root.join("b.txt"), b"x").unwrap();
        let ok = delete(windows::Win32::Foundation::HWND::default(), &[root.join("sub"), root.join("b.txt")], true);
        assert!(ok && !root.join("sub").exists() && !root.join("b.txt").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    /// Scans the real drives (read-only) and times it:
    /// `cargo test --release storage_real -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn storage_real() {
        use crate::drives::size_label;
        for d in crate::drives::list().into_iter().filter(|d| d.kind == crate::drives::Kind::Fixed) {
            let p = Progress::default();
            let (title, used) = (d.title(), d.used());
            let t0 = std::time::Instant::now();
            let s = scan(d, 6, &p).unwrap();
            println!(
                "{title}: {} folders, {} files, {} of {} used in {:.1} s, ~{} KB",
                s.dirs.len(), s.dirs[0].files, size_label(s.total()), size_label(used), t0.elapsed().as_secs_f64(),
                (s.dirs.len() * std::mem::size_of::<Dir>() + s.names.len() + s.kids.len() * 8) / 1024
            );
            for c in Cat::ALL {
                println!("  {:<16} {}", c.name(), size_label(s.cats[c as usize]));
            }
            for k in s.children(0).take(8) {
                println!("  {:>10}  {}", size_label(s.dir(k).size), s.path(k).display());
            }
            let ins = s.insights();
            let show = |label: &str, ids: &[u32]| {
                for &k in ids.iter().take(6) {
                    println!("  {label:<8} {:>10}  {}", size_label(s.dir(k).size), s.path(k).display());
                }
            };
            show("folder", &ins.folders);
            show("cache", &ins.caches);
            show("app", &ins.apps);
            show("game", &ins.games);
            show("downlds", &ins.downloads.into_iter().collect::<Vec<_>>());
            show("temp", &ins.temp.into_iter().collect::<Vec<_>>());
            for b in s.big.iter().take(5) {
                println!("  {:>10}  {}", size_label(b.size), s.big_path(b).display());
            }
        }
    }
}
