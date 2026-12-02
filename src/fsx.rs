//! File-system model: directory listing, sorting, recursive search, file operations.
//! Everything slow runs on background threads and reports back over a channel.

use crate::text::{fold, natural_cmp};
use std::cmp::Ordering;
use std::ffi::OsString;
use std::fs::{FileType, Metadata};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering as AO};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant, SystemTime};

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
    pub is_link: bool,
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub hidden: bool,
    /// Folded name used for sorting and filtering.
    pub key: String,
    /// Folded extension.
    pub ext: String,
    /// For search results: folder relative to the search root.
    pub rel: Option<String>,
}

impl Entry {
    pub fn new(path: PathBuf, name: OsString, md: Option<Metadata>, ft: Option<FileType>) -> Self {
        let name = crate::text::display_name(&name);
        let is_link = ft.map(|t| t.is_symlink()).unwrap_or(false);
        let mut is_dir = ft.map(|t| t.is_dir()).unwrap_or(false);
        if is_link {
            // Junctions and directory symlinks: follow once to see what they point at.
            is_dir = std::fs::metadata(&path).map(|m| m.is_dir()).unwrap_or(false);
        }
        let (size, modified) = match &md {
            Some(m) => (if is_dir { 0 } else { m.len() }, m.modified().ok()),
            None => (0, None),
        };
        let hidden = is_hidden(&name, md.as_ref());
        let key = fold(&name);
        let ext = if is_dir {
            String::new()
        } else {
            key.rsplit_once('.').map(|(_, e)| e.to_string()).unwrap_or_default()
        };
        Entry { name, path, is_dir, is_link, size, modified, hidden, key, ext, rel: None }
    }
}

#[cfg(windows)]
fn is_hidden(_name: &str, md: Option<&Metadata>) -> bool {
    use std::os::windows::fs::MetadataExt;
    const HIDDEN: u32 = 0x2;
    const SYSTEM: u32 = 0x4;
    md.map(|m| m.file_attributes() & (HIDDEN | SYSTEM) != 0).unwrap_or(false)
}

#[cfg(target_os = "macos")]
fn is_hidden(name: &str, md: Option<&Metadata>) -> bool {
    use std::os::macos::fs::MetadataExt;
    const UF_HIDDEN: u32 = 0x8000; // set by `chflags hidden`, used for ~/Library etc.
    name.starts_with('.') || md.map(|m| m.st_flags() & UF_HIDDEN != 0).unwrap_or(false)
}

#[cfg(not(any(windows, target_os = "macos")))]
fn is_hidden(name: &str, _md: Option<&Metadata>) -> bool {
    name.starts_with('.')
}

pub fn list_dir(path: &Path) -> Result<Vec<Entry>, String> {
    let rd = std::fs::read_dir(path).map_err(|e| e.to_string())?;
    let mut out = Vec::with_capacity(256);
    push_entries(rd, &mut out);
    #[cfg(windows)]
    merge_public_desktop(path, &mut out);
    Ok(out)
}

fn push_entries(rd: std::fs::ReadDir, out: &mut Vec<Entry>) {
    for de in rd.flatten() {
        // On Windows both of these come straight from FindNextFileW: no extra syscalls.
        let md = de.metadata().ok();
        let ft = de.file_type().ok();
        out.push(Entry::new(de.path(), de.file_name(), md, ft));
    }
}

/// Explorer shows the user's Desktop merged with the all-users Public Desktop (where
/// installers put their shortcuts). Do the same, so Desktop looks like the real desktop.
#[cfg(windows)]
fn merge_public_desktop(path: &Path, out: &mut Vec<Entry>) {
    use std::sync::OnceLock;
    static DIRS: OnceLock<Option<(PathBuf, PathBuf)>> = OnceLock::new();
    let dirs = DIRS.get_or_init(|| {
        let user = win::known_folder(&win::FOLDERID_Desktop)?;
        let public = win::known_folder(&win::FOLDERID_PublicDesktop)?;
        (user != public).then_some((user, public))
    });
    let Some((user, public)) = dirs else { return };
    if !same_dir(path, user) {
        return;
    }
    let Ok(rd) = std::fs::read_dir(public) else { return };
    let mut extra = Vec::new();
    push_entries(rd, &mut extra);
    // A name on the user's own Desktop wins, as in Explorer.
    let mine: std::collections::HashSet<String> = out.iter().map(|e| e.key.clone()).collect();
    out.extend(extra.into_iter().filter(|e| !mine.contains(&e.key)));
}

/// Windows paths compare case-insensitively and may differ in a trailing separator.
#[cfg(windows)]
fn same_dir(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| p.to_string_lossy().trim_end_matches(['\\', '/']).to_lowercase();
    norm(a) == norm(b)
}

#[cfg(windows)]
mod win {
    use std::os::windows::ffi::OsStringExt;
    use std::path::PathBuf;
    pub use windows_sys::Win32::UI::Shell::{
        FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_Music, FOLDERID_Pictures,
        FOLDERID_PublicDesktop, FOLDERID_Videos,
    };
    use windows_sys::Win32::UI::Shell::{KF_FLAG_DONT_VERIFY, SHGetKnownFolderPath};
    use windows_sys::core::GUID;

    /// Where Windows really keeps a standard folder. Desktop, Documents and Pictures are
    /// often redirected (OneDrive backup, a moved folder, a company policy), so
    /// %USERPROFILE%\Desktop can be an empty leftover while the real one is elsewhere.
    pub fn known_folder(id: &GUID) -> Option<PathBuf> {
        let mut p: *mut u16 = std::ptr::null_mut();
        // SAFETY: on success `p` is a NUL-terminated wide string we must free with
        // CoTaskMemFree; on failure it is NULL, and CoTaskMemFree(NULL) is a no-op.
        unsafe {
            let hr = SHGetKnownFolderPath(id, KF_FLAG_DONT_VERIFY as u32, std::ptr::null_mut(), &mut p);
            let out = if hr >= 0 && !p.is_null() {
                let len = (0..).take_while(|&i| *p.add(i) != 0).count();
                Some(PathBuf::from(std::ffi::OsString::from_wide(std::slice::from_raw_parts(p, len))))
            } else {
                None
            };
            windows_sys::Win32::System::Com::CoTaskMemFree(p as *const _);
            out.filter(|p| !p.as_os_str().is_empty())
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SortKey {
    Name,
    Size,
    Modified,
    Ext,
}

pub fn compare(a: &Entry, b: &Entry, key: SortKey, asc: bool) -> Ordering {
    // Folders always first, regardless of direction.
    match (a.is_dir, b.is_dir) {
        (true, false) => return Ordering::Less,
        (false, true) => return Ordering::Greater,
        _ => {}
    }
    let by_name = || natural_cmp(&a.key, &b.key);
    let o = match key {
        SortKey::Name => by_name(),
        SortKey::Size => a.size.cmp(&b.size).then_with(by_name),
        SortKey::Modified => a.modified.cmp(&b.modified).then_with(by_name),
        SortKey::Ext => a.ext.cmp(&b.ext).then_with(by_name),
    };
    if asc { o } else { o.reverse() }
}

// ---------------------------------------------------------------------------
// Background messages

pub enum Msg {
    /// `sorted`: the order the entries are already in, so the UI thread need not sort them.
    Listing { pane: usize, req: u64, path: PathBuf, sorted: (SortKey, bool), result: Result<Vec<Entry>, String> },
    SearchBatch { pane: usize, req: u64, items: Vec<Entry>, scanned: usize },
    SearchDone { pane: usize, req: u64, scanned: usize },
    PreviewReady { req: u64, result: crate::preview::LoadResult },
    OpProgress(String),
    /// A file operation ended. `undo`: how to take it back, if it can be.
    OpDone { summary: String, errors: Vec<String>, undo: Option<Undo>, was: Done },
    /// Nothing was done yet: these names are taken in the folder the items should go to.
    OpClash { job: Transfer, names: Vec<String> },
}

pub struct Bg {
    pub tx: Sender<Msg>,
    pub ctx: eframe::egui::Context,
}

impl Bg {
    pub fn send(&self, m: Msg) {
        let _ = self.tx.send(m);
        self.ctx.request_repaint();
    }
}

/// List and sort `path` off the UI thread (sorting 100k names takes ~0.1 s).
pub fn spawn_listing(bg: Bg, pane: usize, req: u64, path: PathBuf, sort: SortKey, asc: bool) {
    std::thread::spawn(move || {
        let result = list_dir(&path).map(|mut v| {
            v.sort_by(|a, b| compare(a, b, sort, asc));
            v
        });
        bg.send(Msg::Listing { pane, req, path, sorted: (sort, asc), result });
    });
}

/// Recursive search below `root` for names containing `query` (Japanese-folded).
/// Streams results in batches so the first hits appear immediately.
pub fn spawn_search(bg: Bg, pane: usize, req: u64, root: PathBuf, query: String, cancel: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        let q = fold(&query);
        let terms: Vec<&str> = q.split_whitespace().collect();
        let mut stack = vec![root.clone()];
        let mut batch = Vec::new();
        let mut scanned = 0usize;
        let mut last = Instant::now();
        while let Some(dir) = stack.pop() {
            if cancel.load(AO::Relaxed) {
                return;
            }
            let Ok(rd) = std::fs::read_dir(&dir) else { continue };
            for de in rd.flatten() {
                scanned += 1;
                let ft = de.file_type().ok();
                let is_real_dir = ft.map(|t| t.is_dir()).unwrap_or(false);
                let name = de.file_name();
                let key = fold(&name.to_string_lossy());
                if is_real_dir {
                    stack.push(de.path());
                }
                if !terms.is_empty() && terms.iter().all(|t| key.contains(t)) {
                    let mut e = Entry::new(de.path(), name, de.metadata().ok(), ft);
                    let rel = dir.strip_prefix(&root).unwrap_or(&dir).to_string_lossy().into_owned();
                    e.rel = Some(if rel.is_empty() { ".".into() } else { rel });
                    batch.push(e);
                }
            }
            if !batch.is_empty() && (batch.len() >= 500 || last.elapsed() > Duration::from_millis(80)) {
                bg.send(Msg::SearchBatch { pane, req, items: std::mem::take(&mut batch), scanned });
                last = Instant::now();
            }
        }
        if !batch.is_empty() {
            bg.send(Msg::SearchBatch { pane, req, items: batch, scanned });
        }
        bg.send(Msg::SearchDone { pane, req, scanned });
    });
}

// ---------------------------------------------------------------------------
// File operations

/// Pick a free name in `dir` like "name (2).ext" when `name` is taken.
pub fn unique_target(dir: &Path, name: &str) -> PathBuf {
    let first = dir.join(name);
    if !is_there(&first) {
        return first;
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s.to_string(), format!(".{e}")),
        _ => (name.to_string(), String::new()),
    };
    for i in 2.. {
        let p = dir.join(format!("{stem} ({i}){ext}"));
        if !is_there(&p) {
            return p;
        }
    }
    unreachable!()
}

/// Something has this name, be it a file, a folder or a link (also one that leads nowhere).
fn is_there(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

fn is_real_dir(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|m| m.is_dir())
}

/// Whether `item` is on the same volume as `folder`, where moving it there is a quick rename.
/// Explorer and Finder move a dragged file within a volume and copy it to another one; so do we.
#[cfg(unix)]
pub fn same_volume(item: &Path, folder: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    // A link is moved itself, not what it points at.
    let item = std::fs::symlink_metadata(item).ok().map(|m| m.dev());
    let folder = std::fs::metadata(folder).ok().map(|m| m.dev());
    matches!((item, folder), (Some(a), Some(b)) if a == b)
}

/// On Windows the drive letter or `\\server\share` tells. A volume mounted into a folder of
/// another one counts as that one; moving there still works, by copying.
#[cfg(not(unix))]
pub fn same_volume(item: &Path, folder: &Path) -> bool {
    let root = |p: &Path| match p.components().next() {
        Some(std::path::Component::Prefix(prefix)) => Some(prefix.as_os_str().to_ascii_lowercase()),
        _ => None,
    };
    root(item).is_some() && root(item) == root(folder)
}

/// Copy or move `sources` into the folder `dest`.
pub struct Transfer {
    pub sources: Vec<PathBuf>,
    pub dest: PathBuf,
    /// Move the items instead of copying them.
    pub mv: bool,
}

/// What to do with an item whose name is taken in the folder it goes to.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum OnClash {
    /// Give the new item a free name, like "name (2).ext".
    KeepBoth,
    /// Put the new item in the old one's place. The old one goes to the trash.
    Replace,
    /// Leave both where they are.
    Skip,
}

impl Transfer {
    /// Names of the items that would land on an existing one. An item copied into the folder
    /// it is already in does not count: that makes a duplicate under a new name.
    fn clashes(&self) -> Vec<String> {
        self.sources
            .iter()
            .filter_map(|src| Some((src, src.file_name()?)))
            .filter(|(src, name)| is_there(&self.dest.join(name)) && !self.holds(src))
            .map(|(_, name)| name.to_string_lossy().into_owned())
            .collect()
    }

    /// `src` is already in the folder the items go to. Asked of the file system where a path
    /// alone cannot tell: one folder can be reached by several (links, letter case, kana
    /// composed or decomposed).
    fn holds(&self, src: &Path) -> bool {
        src.parent() == Some(self.dest.as_path()) || src.file_name().is_some_and(|name| same_file(src, &self.dest.join(name)))
    }

    /// The folder the items go to is `src` itself or lies inside it.
    fn is_inside(&self, src: &Path) -> bool {
        self.dest.starts_with(src)
            || (is_real_dir(src) && matches!((self.dest.canonicalize(), src.canonicalize()), (Ok(dest), Ok(src)) if dest.starts_with(&src)))
    }
}

/// How to take a finished file operation back (`spawn_undo`). Taking it back yields the
/// same kind of record for the way forward again, which is all that redo needs.
#[derive(Default)]
pub struct Undo {
    /// What was done, as the status bar said it: "Moved 3 item(s)".
    pub what: String,
    /// Copies and folders that were made. Taking the operation back sends them to the trash
    /// (a folder that is still empty is just removed).
    made: Vec<PathBuf>,
    /// Empty folders that were removed: they are made again.
    removed: Vec<PathBuf>,
    /// Items that were moved or renamed, as (where it is now, where it was).
    moved: Vec<(PathBuf, PathBuf)>,
    /// Items that went to the trash.
    trashed: Vec<Trashed>,
}

/// What a finished file operation was, which decides where its `Undo` is kept.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Done {
    /// Something new: it can be undone, and what was undone before can no longer be redone.
    New,
    /// An operation taken back: it can be redone.
    Undone,
    /// One done again: it can be undone again.
    Redone,
}

impl Undo {
    pub fn made(what: String, path: PathBuf) -> Self {
        Undo { what, made: vec![path], ..Default::default() }
    }

    pub fn moved(what: String, now: PathBuf, was: PathBuf) -> Self {
        Undo { what, moved: vec![(now, was)], ..Default::default() }
    }

    fn is_empty(&self) -> bool {
        self.made.is_empty() && self.removed.is_empty() && self.moved.is_empty() && self.trashed.is_empty()
    }

    fn named(mut self, what: &str) -> Option<Self> {
        self.what = what.to_string();
        (!self.is_empty()).then_some(self)
    }
}

/// The error a copy ends with when the user stopped it.
fn stopped() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::Interrupted, "stopped")
}

fn copy_recursive(src: &Path, dst: &Path, bg: &Bg, count: &mut usize, stop: &AtomicBool) -> std::io::Result<()> {
    if stop.load(AO::Relaxed) {
        return Err(stopped());
    }
    let md = std::fs::symlink_metadata(src)?;
    if md.is_dir() {
        std::fs::create_dir(dst)?;
        for de in std::fs::read_dir(src)? {
            let de = de?;
            copy_recursive(&de.path(), &dst.join(de.file_name()), bg, count, stop)?;
        }
    } else {
        std::fs::copy(src, dst)?;
        *count += 1;
        if *count % 25 == 0 {
            bg.send(Msg::OpProgress(format!("Copied {count} files…")));
        }
    }
    Ok(())
}

fn remove_item(path: &Path) -> std::io::Result<()> {
    if is_real_dir(path) { std::fs::remove_dir_all(path) } else { std::fs::remove_file(path) }
}

/// Move `src` to the free name `dst`: a rename, or a copy and a delete when that cannot be
/// done (another volume).
fn move_item(src: &Path, dst: &Path, bg: &Bg, count: &mut usize, stop: &AtomicBool) -> std::io::Result<()> {
    std::fs::rename(src, dst).or_else(|_| {
        copy_recursive(src, dst, bg, count, stop)?;
        remove_item(src)
    })
}

/// Run `job` on a background thread. With no answer yet for names that are taken
/// (`on_clash`), it first looks for them, and if there are any it only reports them
/// (`Msg::OpClash`) so the user can be asked.
pub fn spawn_transfer(bg: Bg, job: Transfer, on_clash: Option<OnClash>, stop: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        let on_clash = match on_clash {
            Some(answer) => answer,
            None => {
                let names = job.clashes();
                if !names.is_empty() {
                    bg.send(Msg::OpClash { job, names });
                    return;
                }
                OnClash::KeepBoth
            }
        };
        let (summary, errors, undo) = transfer(&bg, &job, on_clash, &stop);
        bg.send(Msg::OpDone { summary, errors, undo, was: Done::New });
    });
}

fn transfer(bg: &Bg, job: &Transfer, on_clash: OnClash, stop: &AtomicBool) -> (String, Vec<String>, Option<Undo>) {
    let mut errors = Vec::new();
    let mut undo = Undo::default();
    let (mut count, mut done, mut skipped, mut was_stopped) = (0usize, 0usize, 0usize, false);
    for src in &job.sources {
        if stop.load(AO::Relaxed) {
            was_stopped = true;
            break;
        }
        let Some(name) = src.file_name() else { continue };
        let name = name.to_string_lossy().into_owned();
        if job.is_inside(src) {
            errors.push(format!("{name}: cannot put a folder into itself"));
            continue;
        }
        let here = job.holds(src);
        // Moving within the same folder is a no-op.
        if job.mv && here {
            continue;
        }
        let plain = job.dest.join(&name);
        let target = match on_clash {
            _ if here || !is_there(&plain) => unique_target(&job.dest, &name),
            OnClash::KeepBoth => unique_target(&job.dest, &name),
            OnClash::Skip => {
                skipped += 1;
                continue;
            }
            OnClash::Replace => {
                let (gone, failed) = trash_all(std::slice::from_ref(&plain));
                undo.trashed.extend(gone);
                if !failed.is_empty() {
                    errors.push(format!("{name}: could not be replaced: {}", failed.join(", ")));
                    continue;
                }
                plain
            }
        };
        let result = if job.mv {
            move_item(src, &target, bg, &mut count, stop)
        } else {
            copy_recursive(src, &target, bg, &mut count, stop)
        };
        match result {
            Ok(()) if job.mv => undo.moved.push((target, src.clone())),
            Ok(()) => undo.made.push(target),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted && stop.load(AO::Relaxed) => {
                // Stopped half-way through this item: leave nothing of it behind. Its
                // original is untouched, also in a move (it is only removed after the copy).
                let _ = remove_item(&target);
                was_stopped = true;
                break;
            }
            Err(e) => {
                errors.push(format!("{name}: {e}"));
                // What did arrive stays, as before; taking the operation back removes it.
                if is_there(&target) {
                    undo.made.push(target);
                }
                continue;
            }
        }
        done += 1;
    }
    let verb = if job.mv { "Moved" } else { "Copied" };
    let mut summary = format!("{verb} {done} item(s)");
    if skipped > 0 {
        summary.push_str(&format!(", skipped {skipped}"));
    }
    if was_stopped {
        summary = format!("Stopped: {} of {}", summary.to_lowercase(), job.sources.len());
    }
    let undo = undo.named(&format!("{verb} {done} item(s)"));
    (summary, errors, undo)
}

pub fn spawn_delete(bg: Bg, paths: Vec<PathBuf>, permanent: bool, stop: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        let mut errors = Vec::new();
        let mut undo = Undo::default();
        let mut n = 0;
        if permanent {
            for p in &paths {
                if stop.load(AO::Relaxed) {
                    break;
                }
                match remove_item(p) {
                    Ok(()) => n += 1,
                    Err(e) => errors.push(format!("{}: {e}", p.display())),
                }
            }
        } else {
            let (gone, failed) = trash_all(&paths);
            n = gone.len();
            undo.trashed = gone;
            errors.extend(failed);
        }
        let summary = if permanent {
            format!("Deleted {n} item(s) permanently")
        } else {
            format!("Moved {n} item(s) to the {}", crate::plat::TRASH)
        };
        let undo = undo.named(&summary);
        bg.send(Msg::OpDone { summary, errors, undo, was: Done::New });
    });
}

/// Take an operation back (or, with `redo`, do one again that was taken back): remove what
/// it made, put back what it moved, and take what it trashed out of the trash again. Nothing
/// is overwritten on the way; an item whose old place is taken, or that is gone, is reported
/// and left alone.
pub fn spawn_undo(bg: Bg, undo: Undo, redo: bool) {
    std::thread::spawn(move || {
        let (errors, back) = revert(&bg, undo);
        let (word, was) = if redo { ("Redone", Done::Redone) } else { ("Undone", Done::Undone) };
        let summary = format!("{word}: {}", back.what);
        let what = back.what.clone();
        bg.send(Msg::OpDone { summary, errors, undo: back.named(&what), was });
    });
}

/// Carry out `steps`. Returns what failed, and the steps that take this back in turn.
fn revert(bg: &Bg, steps: Undo) -> (Vec<String>, Undo) {
    let mut errors = Vec::new();
    let mut back = Undo { what: steps.what, ..Default::default() };
    let name = |p: &Path| p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.display().to_string());
    // What was made goes first: it may lie where something else comes back to. A folder
    // that is still empty just goes; anything else goes to the trash, in case it was
    // changed since.
    let mut to_trash = Vec::new();
    for path in steps.made {
        if std::fs::remove_dir(&path).is_ok() {
            back.removed.push(path);
        } else if is_there(&path) {
            to_trash.push(path);
        }
    }
    let (gone, failed) = trash_all(&to_trash);
    back.trashed.extend(gone);
    errors.extend(failed);
    for path in steps.removed {
        match std::fs::create_dir(&path) {
            Ok(()) => back.made.push(path),
            Err(e) => errors.push(format!("{}: {e}", name(&path))),
        }
    }
    let never = AtomicBool::new(false);
    for (now, was) in steps.moved.into_iter().rev() {
        let result = if !is_there(&now) {
            Err("is no longer where it was moved to".to_string())
        } else if is_there(&was) && !same_file(&now, &was) {
            Err("its old place is taken".to_string())
        } else {
            move_item(&now, &was, bg, &mut 0, &never).map_err(|e| e.to_string())
        };
        match result {
            Ok(()) => back.moved.push((was, now)),
            Err(e) => errors.push(format!("{}: {e}", name(&now))),
        }
    }
    // In the order they were moved, so that taking this back walks them in reverse again.
    back.moved.reverse();
    let (restored, failed) = restore_all(steps.trashed);
    back.made.extend(restored);
    errors.extend(failed.into_iter().map(|(item, e)| format!("{}: {e}", name(&item))));
    (errors, back)
}

/// Two names of one file, as after a rename that only changed the case of letters on a
/// file system that ignores it.
fn same_file(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        file_id(a).is_some() && file_id(a) == file_id(b)
    }
    #[cfg(not(unix))]
    {
        is_there(a) && a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
    }
}

/// The file itself, whatever it is called: its volume and its number there.
#[cfg(unix)]
fn file_id(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    path.symlink_metadata().ok().map(|m| (m.dev(), m.ino()))
}

/// An item that went to the trash.
pub struct Trashed {
    original: PathBuf,
    /// Where it lies in the trash, when the trash said so (the Mac's does). The Recycle Bin
    /// is asked by the original place instead.
    at: Option<PathBuf>,
}

/// Move `paths` to the trash. Returns the ones that went, and what failed for the others.
fn trash_all(paths: &[PathBuf]) -> (Vec<Trashed>, Vec<String>) {
    let mut gone = Vec::new();
    let mut errors = Vec::new();
    #[cfg(any(test, target_os = "macos"))]
    for path in paths {
        #[cfg(test)]
        let landed = test_trash::put(path).map(Some);
        #[cfg(not(test))]
        let landed = mac_trash(path);
        match landed {
            Ok(at) => gone.push(Trashed { original: path.clone(), at }),
            Err(e) => errors.push(format!("{}: {e}", path.display())),
        }
    }
    // Elsewhere the items go as one operation: all of them, or none.
    #[cfg(not(any(test, target_os = "macos")))]
    match trash::delete_all(paths) {
        Ok(()) => gone.extend(paths.iter().map(|path| Trashed { original: path.clone(), at: None })),
        Err(e) => errors.push(e.to_string()),
    }
    (gone, errors)
}

/// Move one item to the Mac's Trash; returns where it lies there. The system does it itself.
/// Asking Finder instead (as the `trash` crate does by default) starts a helper process for
/// every delete, waits for the user's permission to control Finder, and does not tell where
/// the item went, which is what bringing it back needs.
#[cfg(target_os = "macos")]
fn mac_trash(path: &Path) -> Result<Option<PathBuf>, String> {
    use objc2_foundation::{NSFileManager, NSString, NSURL};
    objc2::rc::autoreleasepool(|_| {
        let url = NSURL::fileURLWithPath_isDirectory(&NSString::from_str(&path.to_string_lossy()), is_real_dir(path));
        let mut landed = None;
        NSFileManager::defaultManager()
            .trashItemAtURL_resultingItemURL_error(&url, Some(&mut landed))
            .map_err(|e| e.localizedDescription().to_string())?;
        Ok(landed.and_then(|url| url.path()).map(|path| PathBuf::from(path.to_string())))
    })
}

/// Take `items` out of the trash again. Returns the ones that are back, and the ones that
/// could not be, with the reason.
fn restore_all(items: Vec<Trashed>) -> (Vec<PathBuf>, Vec<(PathBuf, String)>) {
    let mut restored = Vec::new();
    let mut failed = Vec::new();
    // The Recycle Bin knows where each item came from; it is listed once for all of them.
    #[cfg(all(windows, not(test)))]
    let mut bin = None;
    for item in items {
        let result = match &item.at {
            _ if is_there(&item.original) => Err("its old place is taken".to_string()),
            Some(at) if is_there(at) => std::fs::rename(at, &item.original).map_err(|e| e.to_string()),
            Some(_) => Err(format!("is not in the {} any more", crate::plat::TRASH)),
            #[cfg(all(windows, not(test)))]
            None => {
                let bin = bin.get_or_insert_with(|| trash::os_limited::list().unwrap_or_default());
                // Of several with that name and place, the one deleted last.
                let found = bin
                    .iter()
                    .enumerate()
                    .filter(|(_, t)| item.original.parent() == Some(t.original_parent.as_path()) && item.original.file_name() == Some(t.name.as_os_str()))
                    .max_by_key(|(_, t)| t.time_deleted)
                    .map(|(i, _)| i);
                match found {
                    Some(i) => trash::os_limited::restore_all([bin.swap_remove(i)]).map_err(|e| e.to_string()),
                    None => Err(format!("is not in the {} any more", crate::plat::TRASH)),
                }
            }
            #[cfg(not(all(windows, not(test))))]
            None => Err(format!("take it out of the {} yourself", crate::plat::TRASH)),
        };
        match result {
            Ok(()) => restored.push(item.original),
            Err(e) => failed.push((item.original, e)),
        }
    }
    (restored, failed)
}

/// A folder that stands in for the trash in tests: nothing they throw away reaches the real
/// one, and Finder is not asked to do anything.
#[cfg(test)]
pub mod test_trash {
    use std::path::PathBuf;

    pub fn dir() -> PathBuf {
        std::env::temp_dir().join(format!("app8823-trash-{}", std::process::id()))
    }

    /// As in the real ones, an item keeps its name here unless that name is taken. Returns
    /// where it was put.
    pub fn put(path: &std::path::Path) -> Result<PathBuf, String> {
        std::fs::create_dir_all(dir()).map_err(|e| e.to_string())?;
        let name = path.file_name().ok_or("no name")?.to_string_lossy();
        let landed = super::unique_target(&dir(), &name);
        std::fs::rename(path, &landed).map_err(|e| e.to_string())?;
        Ok(landed)
    }

    pub fn holds(name: &str) -> bool {
        super::is_there(&dir().join(name))
    }
}

// ---------------------------------------------------------------------------
// Places

pub fn drives() -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        let mask = unsafe { windows_sys::Win32::Storage::FileSystem::GetLogicalDrives() };
        (0..26u8)
            .filter(|i| mask & (1 << i) != 0)
            .map(|i| PathBuf::from(format!("{}:\\", (b'A' + i) as char)))
            .collect()
    }
    #[cfg(target_os = "macos")]
    {
        // "/" plus every mounted volume (external disks, USB sticks, DMGs, network shares).
        let mut v = vec![PathBuf::from("/")];
        if let Ok(rd) = std::fs::read_dir("/Volumes") {
            let mut vols: Vec<PathBuf> = rd
                .flatten()
                .map(|d| d.path())
                // The boot volume shows up as a symlink to "/"; skip it.
                .filter(|p| !p.is_symlink())
                .collect();
            vols.sort();
            v.extend(vols);
        }
        v
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        vec![PathBuf::from("/")]
    }
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// The standard folders under the home folder, as (label, where it really is, the
/// plain `home/<label>` path that older versions used). The two paths differ when
/// Windows has redirected the folder, e.g. Desktop moved into OneDrive.
pub fn standard_folders() -> Vec<(&'static str, PathBuf, PathBuf)> {
    let home = home_dir();
    [
        "Desktop",
        "Documents",
        "Downloads",
        "Pictures",
        "Music",
        "Videos",
        "Movies",
        "Applications",
    ]
    .into_iter()
    .map(|label| {
        let legacy = home.join(label);
        (label, standard_folder(label).unwrap_or_else(|| legacy.clone()), legacy)
    })
    .collect()
}

#[cfg(windows)]
fn standard_folder(label: &str) -> Option<PathBuf> {
    let id = match label {
        "Desktop" => &win::FOLDERID_Desktop,
        "Documents" => &win::FOLDERID_Documents,
        "Downloads" => &win::FOLDERID_Downloads,
        "Pictures" => &win::FOLDERID_Pictures,
        "Music" => &win::FOLDERID_Music,
        "Videos" => &win::FOLDERID_Videos,
        _ => return None,
    };
    win::known_folder(id)
}

#[cfg(not(windows))]
fn standard_folder(_label: &str) -> Option<PathBuf> {
    None
}

pub fn quick_access(folders: &[(&str, PathBuf, PathBuf)]) -> Vec<(String, PathBuf)> {
    let home = home_dir();
    let mut v = vec![("Home".to_string(), home.clone())];
    for (label, p, _) in folders {
        if p.is_dir() {
            v.push((label.to_string(), p.clone()));
        }
    }
    #[cfg(target_os = "macos")]
    {
        let icloud = home.join("Library/Mobile Documents/com~apple~CloudDocs");
        if icloud.is_dir() {
            v.push(("iCloud Drive".to_string(), icloud));
        }
        if PathBuf::from("/Applications").is_dir() {
            v.push(("Applications".to_string(), PathBuf::from("/Applications")));
        }
        // Dropbox, OneDrive, Google Drive, Box… all live here on current macOS.
        if let Ok(rd) = std::fs::read_dir(home.join("Library/CloudStorage")) {
            for d in rd.flatten() {
                let name = crate::text::display_name(&d.file_name());
                v.push((name, d.path()));
            }
        }
    }
    // OneDrive often redirects Desktop/Documents on Japanese Windows installs.
    if let Some(od) = std::env::var_os("OneDrive") {
        let od = PathBuf::from(od);
        if od.is_dir() {
            v.push(("OneDrive".to_string(), od));
        }
    }
    v
}

pub fn human_size(n: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut f = n as f64;
    let mut i = 0;
    while f >= 1024.0 && i < U.len() - 1 {
        f /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{n} B") } else { format!("{f:.1} {}", U[i]) }
}

pub fn format_time(t: Option<SystemTime>) -> String {
    match t {
        Some(t) => {
            let dt: chrono::DateTime<chrono::Local> = t.into();
            dt.format("%Y/%m/%d %H:%M").to_string()
        }
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn japanese_names_roundtrip_through_fs() {
        let dir = std::env::temp_dir().join(format!("app8823-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("サブフォルダ")).unwrap();
        std::fs::write(dir.join("日本語ファイル.txt"), "こんにちは").unwrap();
        std::fs::write(dir.join("ﾊﾝｶｸ.txt"), "").unwrap();
        let mut v = list_dir(&dir).unwrap();
        v.sort_by(|a, b| compare(a, b, SortKey::Name, true));
        let names: Vec<_> = v.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names[0], "サブフォルダ");
        assert!(names.contains(&"日本語ファイル.txt"));
        assert!(names.contains(&"ﾊﾝｶｸ.txt"));
        assert_eq!(unique_target(&dir, "日本語ファイル.txt").file_name().unwrap(), "日本語ファイル (2).txt");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A new folder for one test.
    fn fresh(test: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("app8823-fsx-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn bg() -> (Bg, std::sync::mpsc::Receiver<Msg>) {
        let (tx, rx) = std::sync::mpsc::channel();
        (Bg { tx, ctx: Default::default() }, rx)
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names
    }

    fn read(path: PathBuf) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    /// Take `undo` back; returns what failed.
    fn undone(undo: Undo) -> Vec<String> {
        let (bg, _rx) = bg();
        revert(&bg, undo).0
    }

    #[test]
    fn a_taken_name_is_kept_beside_replaced_or_skipped() {
        let dir = fresh("clash");
        let (src, dest) = (dir.join("src"), dir.join("dest"));
        for d in [&src, &dest] {
            std::fs::create_dir(d).unwrap();
        }
        let reset = || {
            std::fs::write(src.join("衝突テスト.txt"), "new").unwrap();
            std::fs::write(src.join("other.txt"), "other").unwrap();
            std::fs::write(dest.join("衝突テスト.txt"), "old").unwrap();
            for extra in ["other.txt", "衝突テスト (2).txt"] {
                let _ = std::fs::remove_file(dest.join(extra));
            }
        };
        let (bg, _rx) = bg();
        let stop = AtomicBool::new(false);
        let job = |mv| Transfer { sources: vec![src.join("衝突テスト.txt"), src.join("other.txt")], dest: dest.clone(), mv };

        reset();
        assert_eq!(job(false).clashes(), ["衝突テスト.txt"]);
        let (summary, errors, _) = transfer(&bg, &job(false), OnClash::Skip, &stop);
        assert_eq!((summary.as_str(), errors.len()), ("Copied 1 item(s), skipped 1", 0));
        assert_eq!(names(&dest), ["other.txt", "衝突テスト.txt"]);
        assert_eq!(read(dest.join("衝突テスト.txt")), "old");

        reset();
        let (summary, _, undo) = transfer(&bg, &job(false), OnClash::KeepBoth, &stop);
        assert_eq!(summary, "Copied 2 item(s)");
        assert_eq!(names(&dest), ["other.txt", "衝突テスト (2).txt", "衝突テスト.txt"]);
        assert_eq!(read(dest.join("衝突テスト (2).txt")), "new");
        // Taking a copy back removes the copies and nothing else.
        assert!(undone(undo.unwrap()).is_empty());
        assert_eq!(names(&dest), ["衝突テスト.txt"]);
        assert_eq!(names(&src), ["other.txt", "衝突テスト.txt"]);

        // Replacing sends the old item to the trash; taking that back brings it home again.
        reset();
        let (summary, errors, undo) = transfer(&bg, &job(true), OnClash::Replace, &stop);
        assert_eq!((summary.as_str(), errors.len()), ("Moved 2 item(s)", 0));
        assert_eq!(read(dest.join("衝突テスト.txt")), "new");
        assert!(names(&src).is_empty() && test_trash::holds("衝突テスト.txt"));
        let (errors, redo) = revert(&bg, undo.unwrap());
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(read(dest.join("衝突テスト.txt")), "old");
        assert_eq!(read(src.join("衝突テスト.txt")), "new");
        assert_eq!(names(&src), ["other.txt", "衝突テスト.txt"]);
        assert!(!test_trash::holds("衝突テスト.txt"));
        // Done again, the old item is in the trash once more and the new one in its place.
        let (errors, undo) = revert(&bg, redo);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(read(dest.join("衝突テスト.txt")), "new");
        assert!(names(&src).is_empty() && test_trash::holds("衝突テスト.txt"));
        assert!(revert(&bg, undo).0.is_empty());
        assert_eq!(read(dest.join("衝突テスト.txt")), "old");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_item_already_in_the_folder_is_duplicated_or_left_alone() {
        let dir = fresh("same-folder");
        std::fs::write(dir.join("メモ.txt"), "x").unwrap();
        let (bg, _rx) = bg();
        let stop = AtomicBool::new(false);
        let job = |mv| Transfer { sources: vec![dir.join("メモ.txt")], dest: dir.clone(), mv };
        // Not a clash, whatever the answer to clashes would be: copying makes a duplicate.
        assert!(job(false).clashes().is_empty());
        let (summary, errors, _) = transfer(&bg, &job(false), OnClash::Replace, &stop);
        assert_eq!((summary.as_str(), errors.len()), ("Copied 1 item(s)", 0));
        assert_eq!(names(&dir), ["メモ (2).txt", "メモ.txt"]);
        // Moving it to where it is does nothing.
        let (summary, _, undo) = transfer(&bg, &job(true), OnClash::Replace, &stop);
        assert_eq!(summary, "Moved 0 item(s)");
        assert!(undo.is_none());
        assert_eq!(names(&dir), ["メモ (2).txt", "メモ.txt"]);

        // The same folder under another path (here through a link) is still the same folder.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&dir, dir.with_extension("link")).unwrap();
            let via_link = Transfer { sources: vec![dir.join("メモ.txt")], dest: dir.with_extension("link"), mv: false };
            assert!(via_link.clashes().is_empty());
            // And a folder does not go into itself that way either.
            std::fs::create_dir(dir.join("sub")).unwrap();
            let into_itself = Transfer { sources: vec![dir.join("sub")], dest: dir.with_extension("link").join("sub"), mv: false };
            let (_, errors, _) = transfer(&bg, &into_itself, OnClash::KeepBoth, &stop);
            assert!(errors.len() == 1 && names(&dir.join("sub")).is_empty(), "{errors:?}");
            std::fs::remove_file(dir.with_extension("link")).unwrap();
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_stopped_copy_leaves_nothing_half_done() {
        let dir = fresh("stop");
        let (src, dest) = (dir.join("src"), dir.join("dest"));
        std::fs::create_dir_all(src.join("big")).unwrap();
        std::fs::create_dir(&dest).unwrap();
        std::fs::write(src.join("first.txt"), "1").unwrap();
        std::fs::write(src.join("last.txt"), "3").unwrap();
        for i in 0..60 {
            std::fs::write(src.join("big").join(format!("{i:02}.txt")), "2").unwrap();
        }
        // The copy reports its progress every 25 files; stop it at the first report, which
        // is inside the folder.
        let (bg, _rx) = bg();
        let stop = Arc::new(AtomicBool::new(false));
        let at_report = stop.clone();
        bg.ctx.set_request_repaint_callback(move |_| at_report.store(true, AO::Relaxed));
        let job = Transfer { sources: vec![src.join("first.txt"), src.join("big"), src.join("last.txt")], dest: dest.clone(), mv: false };
        let (summary, errors, undo) = transfer(&bg, &job, OnClash::KeepBoth, &stop);
        assert_eq!((summary.as_str(), errors.len()), ("Stopped: copied 1 item(s) of 3", 0));
        // The folder it was in the middle of is gone again; what was finished stays.
        assert_eq!(names(&dest), ["first.txt"]);
        assert_eq!(names(&src.join("big")).len(), 60);
        // And what was finished can be taken back.
        assert!(undone(undo.unwrap()).is_empty());
        assert!(names(&dest).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn undo_does_not_overwrite_and_reports_what_it_left() {
        let dir = fresh("undo-safe");
        let (src, dest) = (dir.join("src"), dir.join("dest"));
        for d in [&src, &dest] {
            std::fs::create_dir(d).unwrap();
        }
        std::fs::write(src.join("a.txt"), "moved").unwrap();
        std::fs::write(src.join("b.txt"), "moved too").unwrap();
        let (bg, _rx) = bg();
        let job = Transfer { sources: vec![src.join("a.txt"), src.join("b.txt")], dest: dest.clone(), mv: true };
        let (_, _, undo) = transfer(&bg, &job, OnClash::KeepBoth, &AtomicBool::new(false));
        // Taken back and done again, any number of times.
        let (errors, redo) = revert(&bg, undo.unwrap());
        assert!(errors.is_empty() && names(&src) == ["a.txt", "b.txt"] && names(&dest).is_empty());
        let (errors, undo) = revert(&bg, redo);
        assert!(errors.is_empty() && names(&dest) == ["a.txt", "b.txt"] && names(&src).is_empty());
        let undo = Some(undo);
        // Meanwhile something else took a.txt's old place, and b.txt was removed.
        std::fs::write(src.join("a.txt"), "newer").unwrap();
        std::fs::remove_file(dest.join("b.txt")).unwrap();
        let errors = undone(undo.unwrap());
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert_eq!(read(src.join("a.txt")), "newer");
        assert_eq!(read(dest.join("a.txt")), "moved");

        // A rename that only changes the case of letters goes back too.
        std::fs::write(dir.join("Readme.txt"), "x").unwrap();
        std::fs::rename(dir.join("Readme.txt"), dir.join("README.txt")).unwrap();
        assert!(undone(Undo::moved("Renamed".into(), dir.join("README.txt"), dir.join("Readme.txt"))).is_empty());
        assert!(names(&dir).contains(&"Readme.txt".to_string()));

        // A new folder that is still empty just goes; one that was filled goes to the trash.
        // Either comes back when that is done again, the filled one with what is in it.
        for (name, fill) in [("空のまま", false), ("undo-filled-folder", true)] {
            std::fs::create_dir(dir.join(name)).unwrap();
            if fill {
                std::fs::write(dir.join(name).join("inside.txt"), "x").unwrap();
            }
            let (errors, redo) = revert(&bg, Undo::made("Created folder".into(), dir.join(name)));
            assert!(errors.is_empty() && !dir.join(name).exists());
            assert_eq!(test_trash::holds(name), fill);
            let (errors, undo) = revert(&bg, redo);
            assert!(errors.is_empty() && dir.join(name).is_dir());
            assert_eq!(dir.join(name).join("inside.txt").exists(), fill);
            assert!(revert(&bg, undo).0.is_empty() && !dir.join(name).exists());
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The real Trash on the Mac. Two files of one name go there and both come back, each
    /// to its own folder; a file that has taken an item's old place is not overwritten.
    #[cfg(target_os = "macos")]
    #[test]
    fn items_come_back_out_of_the_mac_trash() {
        let dir = fresh("mac-trash");
        let name = format!("8823 ごみ箱テスト {}.txt", std::process::id());
        let mut items = Vec::new();
        for folder in ["a", "b"] {
            std::fs::create_dir(dir.join(folder)).unwrap();
            let file = dir.join(folder).join(&name);
            std::fs::write(&file, folder).unwrap();
            let landed = mac_trash(&file).unwrap().expect("the place in the Trash");
            assert!(!file.exists() && landed.exists());
            items.push(Trashed { original: file, at: Some(landed) });
        }
        assert_ne!(items[0].at, items[1].at, "the second one got a name of its own there");

        std::fs::write(dir.join("a").join(&name), "in the way").unwrap();
        let (restored, failed) = restore_all(items);
        assert_eq!((restored.len(), failed.len()), (1, 1), "{failed:?}");
        assert_eq!(read(dir.join("a").join(&name)), "in the way");
        assert_eq!(read(dir.join("b").join(&name)), "b");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn standard_folders_resolve_through_windows() {
        let desktop = win::known_folder(&win::FOLDERID_Desktop).expect("Desktop known folder");
        assert!(desktop.is_absolute(), "{desktop:?}");
        let (_, real, _) = standard_folders().into_iter().find(|(l, _, _)| *l == "Desktop").unwrap();
        assert_eq!(real, desktop);
        assert!(same_dir(Path::new(r"C:\Users\A\Desktop\"), Path::new(r"c:\users\a\desktop")));
        // Listing the Desktop must not fail even with the Public Desktop merged in.
        if desktop.is_dir() {
            list_dir(&desktop).unwrap();
        }
    }
}
