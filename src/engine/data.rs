use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, RwLockReadGuard, TryLockError};

use super::fsx;
use super::lock::{LockExt, RwLockExt};
use super::settings;
use super::sys;

const POINTER: &str = "wisping-location.txt";
const POINTER_FALLBACK: &str = "location.txt";
const MAX_POINTER: u64 = 4096;

static ROOT: RwLock<Option<Arc<Path>>> = RwLock::new(None);
static LOCATION_USE: RwLock<()> = RwLock::new(());
static OWN: RwLock<Vec<String>> = RwLock::new(Vec::new());
static CUSTOM: AtomicBool = AtomicBool::new(false);

pub fn exe_dir() -> PathBuf {
    std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_path_buf())).unwrap_or_else(|| PathBuf::from("."))
}

fn writable(dir: &Path) -> bool {
    fsx::PinnedDir::create(dir).is_ok_and(|dir| writable_in(&dir))
}

fn writable_in(dir: &fsx::PinnedDir) -> bool {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let name = format!(".wisping-write-test-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
    match dir.create_file(name.as_ref()) {
        Ok(file) => {
            drop(file);
            dir.remove_file(name.as_ref()).is_ok()
        }
        Err(_) => false,
    }
}

fn fallback_base() -> PathBuf {
    super::winenv::var("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|p| fsx::local_drive_path(&p.to_string_lossy()))
        .or_else(|| super::winenv::profile().map(|p| p.join("AppData\\Local")).filter(|p| fsx::local_drive_path(&p.to_string_lossy())))
        .unwrap_or_else(std::env::temp_dir)
        .join("Wisping")
}

fn pointer_files() -> [PathBuf; 2] {
    [exe_dir().join(POINTER), fallback_base().join(POINTER_FALLBACK)]
}

pub fn read_text(path: &Path, max: u64) -> Option<String> {
    let directory = fsx::PinnedDir::open(path.parent()?).ok()?;
    read_file_text(&directory, path.file_name()?, max).ok()
}

pub(super) fn read_file_text(directory: &fsx::PinnedDir, name: &std::ffi::OsStr, max: u64) -> io::Result<String> {
    let mut text = String::new();
    directory.read_file(name)?.take(max.saturating_add(1)).read_to_string(&mut text)?;
    if text.len() as u64 > max { return Err(io::Error::new(io::ErrorKind::InvalidData, "text file exceeds its size limit")); }
    Ok(text)
}

fn data_dir_allowed(path: &Path) -> bool {
    let (Some(key), text) = (fsx::norm_key(path), path.to_string_lossy()) else { return false };
    let inside = |dir: &Path| super::winenv::inside(path, dir);
    let has_var = |vars: &[&str], get: fn(&str) -> Option<PathBuf>| vars.iter().any(|name| get(name).is_some_and(|dir| inside(&dir)));
    key.len() > 3 && fsx::local_drive_path(&text) && !fsx::is_protected(&text)
        && !inside(super::winenv::windows_dir())
        && !super::winenv::program_dirs().iter().any(|dir| inside(dir))
        && !has_var(&["ProgramData", "Public"], |n| super::winenv::var(n).map(PathBuf::from))
        && !has_var(&["OneDrive", "OneDriveConsumer", "OneDriveCommercial"], |n| std::env::var_os(n).map(PathBuf::from))
        && !super::winenv::profile().is_some_and(|profile| profile.parent().is_some_and(|users| inside(users) && !inside(profile)))
}

pub fn cleaned_root(dir: &Path) -> bool {
    let Some(key) = fsx::norm_key(dir) else { return true };
    let mut roots = vec![std::env::temp_dir()];
    for var in ["TEMP", "TMP"] {
        if let Ok(v) = std::env::var(var) {
            roots.push(PathBuf::from(v));
        }
    }
    if let Some(v) = super::winenv::var("LOCALAPPDATA") {
        roots.push(PathBuf::from(v).join("Temp"));
    }
    if let Some(v) = super::winenv::var("SystemRoot") {
        roots.push(PathBuf::from(v).join("Temp"));
    }
    roots.iter().filter_map(|r| fsx::norm_key(r)).any(|r| key == r || fsx::key_within(&key, &r))
}

pub fn default_root() -> PathBuf {
    static DEFAULT: OnceLock<PathBuf> = OnceLock::new();
    DEFAULT
        .get_or_init(|| {
            let exe = exe_dir();
            let data = exe.join("data");
            let usable = match fsx::plain_exists(&data) {
                Some(true) => writable(&data),
                Some(false) => true,
                None => false,
            };
            if data_dir_allowed(&data) && usable && !cleaned_root(&exe) && writable(&exe) { data } else { fallback_base() }
        })
        .clone()
}

fn read_location(file: &Path) -> io::Result<Option<PathBuf>> {
    if !fsx::local_drive_path(&file.to_string_lossy()) { return Ok(None); }
    let (parent, name) = pointer_parts(file)?;
    let text = match fsx::PinnedDir::open(parent).and_then(|dir| read_file_text(&dir, name, MAX_POINTER)) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let path = PathBuf::from(text.trim());
    if !path.is_absolute() || !data_dir_allowed(&path) { return Err(io::Error::other("badfolder")); }
    if !writable_in(&fsx::PinnedDir::open(&path)?) { return Err(io::Error::other("nowrite")); }
    Ok(Some(path))
}

pub fn prepare_silent_location() -> io::Result<()> {
    let mut custom = None;
    for file in pointer_files() {
        custom = read_location(&file)?;
        if custom.is_some() { break; }
    }
    CUSTOM.store(custom.is_some(), Ordering::SeqCst);
    set_root(custom.unwrap_or_else(default_root));
    Ok(())
}

pub fn is_custom() -> bool {
    root();
    CUSTOM.load(Ordering::SeqCst)
}

fn resolve() -> PathBuf {
    let custom = pointer_files().iter().find_map(|file| read_location(file).ok().flatten());
    CUSTOM.store(custom.is_some(), Ordering::SeqCst);
    custom.unwrap_or_else(default_root)
}

fn set_root(path: PathBuf) {
    let path: Arc<Path> = path.into();
    let mut guard = ROOT.write_locked();
    refresh_own(&path);
    *guard = Some(path);
}

pub fn root() -> Arc<Path> {
    if let Some(path) = ROOT.read_locked().as_ref() {
        return Arc::clone(path);
    }
    let mut guard = ROOT.write_locked();
    if let Some(path) = guard.as_ref() {
        return Arc::clone(path);
    }
    let path: Arc<Path> = resolve().into();
    refresh_own(&path);
    *guard = Some(Arc::clone(&path));
    path
}

pub fn harden_default() {
    if is_custom() {
        return;
    }
    if let Ok(dir) = fsx::PinnedDir::open(&root()) {
        if !dir.is_private() {
            let _ = dir.make_private();
        }
        for name in ["backup", "reports"] {
            if let Ok(sub) = dir.child(name.as_ref(), false)
                && !sub.is_private() {
                    let _ = sub.make_private();
            }
        }
    }
}

pub fn ensure_root() -> Arc<Path> {
    let root = root();
    let _ = fsx::PinnedDir::create_private(&root);
    root
}

pub fn backup_root() -> PathBuf {
    root().join("backup")
}

pub fn own_dirs() -> [PathBuf; 2] {
    [root().to_path_buf(), exe_dir()]
}

fn refresh_own(root: &Path) {
    let keys: Option<Vec<String>> = [root.to_path_buf(), exe_dir()].iter().map(|d| fsx::norm_key(d).map(|k| k + "\\")).collect();
    *OWN.write_locked() = keys.unwrap_or_default();
}

pub fn is_own(path: &Path) -> bool {
    root();
    let own = OWN.read_locked();
    let Some(mut key) = fsx::norm_key(path) else { return true };
    if own.is_empty() {
        return true;
    }
    key.push('\\');
    own.iter().any(|o| key.starts_with(o.as_str()))
}

#[derive(Debug)]
pub struct LocationConflict(pub PathBuf);

impl std::fmt::Display for LocationConflict {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "Conflicting data file {}", self.0.display())
    }
}

impl std::error::Error for LocationConflict {}

fn matching_file(source: &mut fs::File, to: &fsx::PinnedDir, name: &std::ffi::OsStr) -> io::Result<fs::File> {
    let mut destination = to.read_file(name)?;
    if fsx::same_contents(source, &mut destination)? {
        Ok(destination)
    } else {
        Err(io::Error::new(io::ErrorKind::AlreadyExists, LocationConflict(to.path().join(name))))
    }
}

struct MigratedFile {
    original: fs::File,
    directory: PathBuf,
    name: std::ffi::OsString,
    _matching_destination: Option<fs::File>,
}

impl MigratedFile {
    fn remove_original(self) -> io::Result<()> {
        let dir = fsx::PinnedDir::open(&self.directory)?;
        let file = dir.open_removable_file(&self.name, false)?;
        if fsx::file_identity(&file)? != fsx::file_identity(&self.original)? {
            return Err(io::Error::other("changed"));
        }
        fsx::ensure_default_stream(&file)?;
        fsx::remove_open_file(file)
    }
}

fn copy_data(
    from: &fsx::PinnedDir,
    to: &fsx::PinnedDir,
    controls: &[(PathBuf, &std::ffi::OsStr)],
    copies: &mut Vec<fsx::PendingCopy>,
    moved_files: &mut Vec<MigratedFile>,
    moved_dirs: &mut Vec<fsx::DirectoryCleanup>,
    created_dirs: &mut Vec<fsx::DirectoryCleanup>,
) -> io::Result<()> {
    let source = fs::canonicalize(from.path())?;
    let target = fs::canonicalize(to.path())?;
    if source.starts_with(&target) || target.starts_with(&source) {
        return Err(io::Error::other("nested"));
    }
    moved_dirs.push(from.migration_directory()?);
    for entry in fs::read_dir(from.path())? {
        let entry = entry?;
        let name = entry.file_name();
        let meta = fs::symlink_metadata(entry.path())?;
        use std::os::windows::fs::MetadataExt;
        if fsx::attrs_reparse(meta.file_attributes()) {
            continue;
        }
        let reserved = |dir: &Path| controls.iter().any(|(parent, control)| parent == dir && name.eq_ignore_ascii_case(control));
        if meta.is_file() && reserved(&source) {
            continue;
        }
        if reserved(&target) {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, LocationConflict(to.path().join(&name))));
        }
        if meta.is_dir() {
            let child_src = from.child(&name, false)?;
            let child_dst = to.migration_child(&name, created_dirs)?;
            copy_data(&child_src, &child_dst, controls, copies, moved_files, moved_dirs, created_dirs)?;
        } else if meta.is_file() {
            let mut original = from.migration_source(&name)?;
            let copy = if to.has_plain_entry(&name)? { None } else {
                match to.copy_from(&name, &mut original) {
                    Ok(copy) => Some(copy),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => None,
                    Err(error) => return Err(error),
                }
            };
            let matching = if let Some(copy) = copy {
                copies.push(copy);
                None
            } else {
                Some(matching_file(&mut original, to, &name)?)
            };
            moved_files.push(MigratedFile {
                original, directory: from.path().to_path_buf(), name, _matching_destination: matching,
            });
        }
    }
    Ok(())
}

fn resolved_location(path: &Path) -> io::Result<PathBuf> {
    for ancestor in path.ancestors() {
        match fsx::PinnedDir::open(ancestor) {
            Ok(dir) => {
                let base = fs::canonicalize(dir.path())?;
                let relative = path.strip_prefix(ancestor).map_err(io::Error::other)?;
                return Ok(base.join(relative));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::other("badfolder"))
}

fn pointer_parts(path: &Path) -> io::Result<(&Path, &std::ffi::OsStr)> {
    Ok((path.parent().ok_or_else(|| io::Error::other("badfolder"))?, path.file_name().ok_or_else(|| io::Error::other("badfolder"))?))
}

fn write_pointer_file(path: &Path, text: &str) -> io::Result<()> {
    let (parent, name) = pointer_parts(path)?;
    fsx::PinnedDir::create(parent)?.replace_file(name, text.as_bytes())
}

fn write_pointer(text: &str) -> io::Result<()> {
    let [primary, fallback] = pointer_files();
    if fsx::local_drive_path(&primary.to_string_lossy()) {
        match write_pointer_file(&primary, text) {
            Ok(()) => {
                let _ = remove_pointer(&fallback);
                return Ok(());
            }
            Err(error) if fsx::plain_exists(&primary) != Some(false) => return Err(error),
            Err(_) => {}
        }
    }
    if !fsx::local_drive_path(&fallback.to_string_lossy()) {
        return Err(io::Error::other("nolocal"));
    }
    write_pointer_file(&fallback, text)
}

fn remove_pointer(path: &Path) -> io::Result<()> {
    if !fsx::local_drive_path(&path.to_string_lossy()) {
        return Ok(());
    }
    let (parent, name) = pointer_parts(path)?;
    ignore_missing(fsx::PinnedDir::open(parent).and_then(|directory| directory.remove_file(name)))
}

pub(super) fn ignore_missing(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn clear_pointer() -> io::Result<()> {
    let [primary, fallback] = pointer_files();
    if read_location(&primary).ok().flatten().is_some() {
        remove_pointer(&fallback)?;
        remove_pointer(&primary)
    } else {
        remove_pointer(&primary)?;
        remove_pointer(&fallback)
    }
}

pub(super) fn use_location() -> RwLockReadGuard<'static, ()> {
    LOCATION_USE.read_locked()
}

pub fn set_location(new: &Path) -> std::io::Result<()> {
    if !new.is_absolute() {
        return Err(std::io::Error::other("notfull"));
    }
    if !data_dir_allowed(new) {
        return Err(std::io::Error::other("badfolder"));
    }
    let _turn = WRITING.locked();
    let current = root().to_path_buf();
    let target = resolved_location(new)?;
    if let Ok(source) = resolved_location(&current) {
        if source == target {
            return Ok(());
        }
        if target.starts_with(&source) || source.starts_with(&target) {
            return Err(io::Error::other("nested"));
        }
    }
    let pointer = if resolved_location(&default_root()).is_ok_and(|path| path == target) {
        None
    } else {
        Some(new.to_str().filter(|text| text.len() as u64 <= MAX_POINTER && text.trim() == *text)
            .ok_or_else(|| io::Error::other("badfolder"))?)
    };
    let _location = match LOCATION_USE.try_write() {
        Ok(guard) => guard,
        Err(TryLockError::Poisoned(error)) => error.into_inner(),
        Err(TryLockError::WouldBlock) => return Err(io::Error::other("locationbusy")),
    };
    flush_pending()?;
    let source = match fsx::PinnedDir::open(&current) {
        Ok(dir) => Some(dir),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    let mut created_dirs = Vec::new();
    let mut copies = Vec::new();
    let mut moved_files = Vec::new();
    let mut moved_dirs = Vec::new();
    let changed = (|| {
        let destination = fsx::PinnedDir::migration_destination(new, &mut created_dirs)?;
        if !writable_in(&destination) {
            return Err(std::io::Error::other("nowrite"));
        }
        let configuration = settings::FILE.as_ref();
        let source_has_settings = source.as_ref().map(|dir| dir.has_plain_entry(configuration)).transpose()?.unwrap_or(false);
        if let Some(source) = &source {
            if source_has_settings && destination.has_plain_entry(configuration)? {
                matching_file(&mut source.read_file(configuration)?, &destination, configuration)?;
            }
            let pointers = pointer_files();
            let controls: Vec<_> = pointers.iter().filter_map(|path| {
                Some((resolved_location(path.parent()?).ok()?, path.file_name()?))
            }).collect();
            copy_data(source, &destination, &controls, &mut copies, &mut moved_files, &mut moved_dirs, &mut created_dirs)?;
        }
        let destination_settings = if source_has_settings { None } else { settings::Settings::for_location(&destination)? };
        drop(source);
        drop(destination);
        let adopting = destination_settings.is_some();
        let mut commit = || -> io::Result<()> {
            if adopting && LATER.locked().is_some() {
                return Err(io::Error::new(io::ErrorKind::WouldBlock, "locationbusy"));
            }
            match pointer {
                Some(path) => write_pointer(path)?,
                None => clear_pointer()?,
            }
            for copy in &mut copies { copy.commit(); }
            CUSTOM.store(pointer.is_some(), Ordering::SeqCst);
            set_root(new.to_path_buf());
            Ok(())
        };
        match destination_settings {
            Some(settings) => settings.activate(commit),
            None => commit(),
        }
    })();
    if let Err(error) = changed {
        let err = fsx::rollback_copies(copies.into_iter().rev(), error);
        for dir in created_dirs.into_iter().rev() { let _ = dir.remove(); }
        return Err(err);
    }
    for file in moved_files { let _ = file.remove_original(); }
    drop(copies);
    for dir in moved_dirs.into_iter().rev() { let _ = dir.remove(); }
    harden_default();
    Ok(())
}

pub fn reset_location() -> std::io::Result<()> {
    set_location(&default_root())
}

pub struct BackupDir {
    path: PathBuf,
    discard: bool,
    _location: RwLockReadGuard<'static, ()>,
}

impl Drop for BackupDir {
    fn drop(&mut self) {
        if !self.discard { return; }
        if let (Some(parent), Some(id)) = (self.path.parent(), self.path.file_name().and_then(|name| name.to_str())) {
            let _ = super::backups::discard(parent, id);
        }
    }
}

impl std::ops::Deref for BackupDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.path
    }
}

pub fn new_backup_dir() -> std::io::Result<BackupDir> {
    let location = use_location();
    let stem = sys::stamp_name();
    let parent = fsx::PinnedDir::create_private(&root())?.private_child("backup".as_ref())?;
    for n in 0..100 {
        let name = if n == 0 { stem.clone() } else { format!("{}-{}", stem, n) };
        let dir = parent.path().join(&name);
        match fs::create_dir(&dir) {
            Ok(()) => {
                let target = parent.deletable_child(name.as_ref())?;
                if let Err(e) = target.make_private() {
                    let _ = target.remove();
                    return Err(e);
                }
                let _ = super::backups::prune(&parent, 100);
                return Ok(BackupDir { path: target.path().to_path_buf(), discard: !settings::backups_on(), _location: location });
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::other("could not create a backup folder"))
}

pub fn log_path() -> PathBuf {
    root().join("cleaner.log")
}

pub fn log(line: &str) {
    if !settings::log_on() {
        return;
    }
    let _location = use_location();
    let root = ensure_root();
    log_in(&root, line);
}

pub fn log_panic(line: &str) {
    if !settings::try_log_on() {
        return;
    }
    let Ok(_location) = LOCATION_USE.try_read() else { return };
    if let Some(root) = ROOT.try_read().ok().and_then(|root| root.as_ref().cloned()) {
        log_in(&root, line);
    }
}

fn log_in(root: &Path, line: &str) {
    const MAX_LOG: u64 = 1024 * 1024;
    let path = root.join("cleaner.log");
    if fs::symlink_metadata(&path).is_ok_and(|meta| meta.len() > MAX_LOG) {
        let _ = fsx::write_file(&path, b"");
    }
    let s = sys::now_local();
    let stamp = format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", s.year, s.month, s.day, s.hour, s.minute, s.second);
    let clean = line.replace(['\r', '\n'], " ");
    let _ = fsx::append_file(&path, format!("{} {}\n", stamp, clean).as_bytes());
}

pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 { format!("{} B", bytes) } else { format!("{:.1} {}", v, UNITS[u]) }
}

static LATER: Mutex<Option<Vec<u8>>> = Mutex::new(None);
static WRITING: Mutex<()> = Mutex::new(());

pub(super) fn save_settings_later(contents: Vec<u8>) {
    *LATER.locked() = Some(contents);
    super::pool::spawn(flush);
}

pub fn flush() {
    let _turn = WRITING.locked();
    let _ = flush_pending();
}

fn write_settings(contents: &[u8]) -> io::Result<()> {
    if contents.len() as u64 > settings::MAX_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "settings exceed their size limit"));
    }
    let directory = fsx::PinnedDir::open(&ensure_root())?;
    let name = settings::FILE.as_ref();
    match read_file_text(&directory, name, settings::MAX_BYTES) {
        Ok(text) if settings::recognized(&text) => {}
        Ok(_) => return Err(io::Error::new(io::ErrorKind::InvalidData, "unrecognized settings format")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    directory.replace_file(name, contents)
}

fn flush_pending() -> io::Result<()> {
    let Some(contents) = LATER.locked().take() else { return Ok(()); };
    let result = write_settings(&contents);
    if result.is_err() { LATER.locked().get_or_insert(contents); }
    result
}
