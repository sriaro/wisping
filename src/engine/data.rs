use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, RwLockReadGuard, TryLockError};

mod group;
use group::BackupGroup;
use super::fsx;
use super::history;
use super::lock::{LockExt, RwLockExt};
use super::settings;
use super::sys;

const POINTER: &str = "wisping-location.txt";
const POINTER_FALLBACK: &str = "location.txt";
const MAX_POINTER: u64 = 4096;

static ROOT: RwLock<Option<DataRoot>> = RwLock::new(None);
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
    dir.probe_write(name.as_ref()).is_ok()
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

fn location_pointer(path: &str, identity: fsx::FileIdentity) -> String {
    format!("Wisping location v2\n{:016x}{:032x}\n{path}", identity.0, u128::from_le_bytes(identity.1))
}

fn read_location(file: &Path) -> io::Result<Option<DataRoot>> {
    if !fsx::local_drive_path(&file.to_string_lossy()) { return Ok(None); }
    let (parent, name) = pointer_parts(file)?;
    let text = match fsx::PinnedDir::open(parent).and_then(|dir| read_file_text(&dir, name, MAX_POINTER + 80)) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let versioned = text.strip_prefix("Wisping location v2\n");
    let raw = match versioned {
        Some(body) => body.split_once('\n').ok_or_else(|| io::Error::other("badfolder"))?.1,
        None => text.trim(),
    };
    let path = PathBuf::from(raw);
    if raw.len() as u64 > MAX_POINTER || !path.is_absolute() || !data_dir_allowed(&path) {
        return Err(io::Error::other("badfolder"));
    }
    let dir = fsx::PinnedDir::open(&path)?;
    let identity = dir.identity()?;
    let expected = location_pointer(raw, identity);
    if versioned.is_some() {
        if text != expected { return Err(io::Error::other("missingdata")); }
    } else if !marked_location(&dir)? && settings::Settings::snapshot(&dir)?.is_none() {
        return Err(io::Error::other("missingdata"));
    }
    if !writable_in(&dir) { return Err(io::Error::other("nowrite")); }
    if versioned.is_none() {
        let _guard = dir.hold_for_publish()?;
        write_pointer_file(file, &expected)?;
    }
    Ok(Some(DataRoot { path: path.into(), identity: Some(identity) }))
}

pub fn prepare_location() -> io::Result<()> {
    let mut custom = None;
    for file in pointer_files() {
        custom = read_location(&file)?;
        if custom.is_some() { break; }
    }
    let is_custom = custom.is_some();
    let location = match custom {
        Some(location) => location,
        None => DataRoot::initial(default_root(), false)?,
    };
    CUSTOM.store(is_custom, Ordering::SeqCst);
    set_root(location);
    Ok(())
}

pub fn is_custom() -> bool {
    CUSTOM.load(Ordering::SeqCst)
}

#[derive(Clone)]
struct DataRoot {
    path: Arc<Path>,
    identity: Option<fsx::FileIdentity>,
}

impl DataRoot {
    fn initial(path: PathBuf, custom: bool) -> io::Result<Self> {
        let identity = match fsx::PinnedDir::open(&path) {
            Ok(dir) => Some(dir.identity()?),
            Err(error) if !custom && error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        Ok(Self { path: path.into(), identity })
    }

    fn original(&self) -> io::Result<Option<fsx::PinnedDir>> {
        let dir = match fsx::PinnedDir::open(&self.path) {
            Ok(dir) => dir,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if self.identity.is_none() { return Ok(None); }
                return Err(io::Error::other("missingdata"));
            }
            Err(error) => return Err(error),
        };
        if let Some(expected) = self.identity && dir.identity()? != expected {
            return Err(io::Error::other("missingdata"));
        }
        Ok(Some(dir))
    }

    fn open(&mut self) -> io::Result<fsx::PinnedDir> {
        let dir = self.original()?.ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        if self.identity.is_none() { self.identity = Some(dir.identity()?); }
        Ok(dir)
    }

    fn ensure(&mut self) -> io::Result<fsx::PinnedDir> {
        let dir = match self.original()? {
            Some(dir) => dir.require_private()?,
            None => fsx::PinnedDir::create_private(&self.path)?,
        };
        self.identity = Some(dir.identity()?);
        Ok(dir)
    }
}

fn set_root(location: DataRoot) {
    let mut guard = ROOT.write_locked();
    refresh_own(&location.path);
    *guard = Some(location);
    drop(guard);
    super::fileinfo::invalidate_cache();
}

pub fn root() -> Arc<Path> {
    ROOT.read_locked().as_ref().expect("data location not initialized").path.clone()
}

pub fn open_root() -> io::Result<fsx::PinnedDir> {
    ROOT.write_locked().as_mut().expect("data location not initialized").open()
}

pub(super) fn open_backups(path: &Path) -> io::Result<fsx::PinnedDir> {
    let dir = open_root()?;
    if dir.path().join("backup") != path { return Err(io::Error::other("changed")); }
    dir.child("backup".as_ref(), false)
}

pub fn ensure_root() -> io::Result<fsx::PinnedDir> {
    ROOT.write_locked().as_mut().expect("data location not initialized").ensure()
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

struct ReturningHistory {
    dir: fsx::PinnedDir,
    damaged: fs::File,
    contents: Vec<u8>,
}

impl ReturningHistory {
    fn prepare(dir: &fsx::PinnedDir, original: &mut fs::File, conflict: io::Error) -> io::Result<Self> {
        use std::io::Seek;
        let damaged = dir.open_removable_file(history::FILE.as_ref(), true)?;
        let mut recovered = Vec::new();
        let old = history::scan(&damaged, |raw, _| recovered.extend_from_slice(raw))?;
        if !old.partial || recovered.is_empty() { return Err(conflict); }
        original.rewind()?;
        let mut contents = Vec::new();
        let incoming = history::scan(original, |raw, _| contents.extend_from_slice(raw))?;
        let Some(tail) = contents.strip_prefix(recovered.as_slice()) else { return Err(conflict) };
        if incoming.partial || !(tail.is_empty() || recovered.ends_with(b"\n") || tail.starts_with(b"\n")) {
            return Err(conflict);
        }
        Ok(Self { dir: dir.clone(), damaged, contents })
    }

    fn publish(self, publish: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        let dir = self.dir.for_rename()?;
        let archive = format!("history-damaged-{}-{}.txt", std::process::id(), sys::filetime_now());
        let name = history::FILE.as_ref();
        dir.rename_new(&self.damaged, archive.as_ref())?;
        let result = (|| {
            let mut copy = dir.pending_file(name, |file| fsx::PinnedDir::write_verified(file, &self.contents))?;
            if let Err(error) = publish() { return Err(fsx::rollback_copies([copy], error)); }
            copy.commit();
            Ok(())
        })();
        if result.is_err() && let Err(error) = dir.rename_new(&self.damaged, name) {
            return Err(io::Error::other(format!("Original history kept in {archive}. {error}")));
        }
        result
    }
}

struct MigratedFile {
    original: fs::File,
    directory: PathBuf,
    name: std::ffi::OsString,
    _matching_destination: Option<fs::File>,
}

fn removal_handle(dir: &fsx::PinnedDir, name: &std::ffi::OsStr, original: &fs::File) -> io::Result<fs::File> {
    let file = dir.open_removable_file(name, false)?;
    if fsx::file_identity(&file)? != fsx::file_identity(original)? {
        return Err(io::Error::other("changed"));
    }
    fsx::ensure_default_stream(&file)?;
    Ok(file)
}

impl MigratedFile {
    fn remove_original(self) -> io::Result<()> {
        let file = removal_handle(&fsx::PinnedDir::open(&self.directory)?, &self.name, &self.original)?;
        fsx::remove_open_file(file)
    }
}

#[derive(Clone, Copy)]
enum DataArea { Root, Reports, Backups, Backup }

impl DataArea {
    fn child(self, name: &str) -> Option<Self> {
        match (self, name) {
            (Self::Root, "backup") => Some(Self::Backups),
            (Self::Root, "reports") => Some(Self::Reports),
            (Self::Backups, id) if super::backups::backup_order(id).is_some() => Some(Self::Backup),
            _ => None,
        }
    }

    fn accepts(self, name: &str) -> bool {
        match self {
            Self::Root => matches!(name, settings::FILE | LOG_FILE | history::FILE),
            Self::Reports => super::report::report_id(name).is_some(),
            Self::Backups => false,
            Self::Backup => super::backups::managed_file(Path::new(name)),
        }
    }

    fn recognized(self, name: &str, file: &mut fs::File) -> io::Result<bool> {
        use std::io::Seek;
        if matches!(self, Self::Reports) { return super::report::recognized(file); }
        if name == LOG_FILE { return owned_log(file); }
        if name != settings::FILE { return Ok(false); }
        let mut bytes = Vec::new();
        file.take(settings::MAX_BYTES + 1).read_to_end(&mut bytes)?;
        file.rewind()?;
        Ok(settings::Settings::parse(&bytes).is_ok())
    }
}

#[derive(Default)]
struct Migration {
    copies: Vec<fsx::PendingCopy>,
    moved_files: Vec<MigratedFile>,
    moved_dirs: Vec<fsx::DirectoryCleanup>,
    created_dirs: Vec<fsx::DirectoryCleanup>,
    pending: Option<Vec<u8>>,
    retained_groups: usize,
    retained_history: bool,
    returning_history: Option<ReturningHistory>,
    archived_history: bool,
    groups: Vec<BackupGroup>,
    found_settings: bool,
    matched_settings: Option<fs::File>,
}

impl Migration {
    fn stage_group(&mut self, from: &fsx::PinnedDir, to: &fsx::PinnedDir) -> io::Result<()> {
        let Some(mut group) = BackupGroup::prepare(from, to)? else {
            self.retained_groups += 1;
            return Ok(());
        };
        if group.len() != 0 {
            group.stage(&mut self.copies)?;
            self.groups.push(group);
            self.moved_dirs.push(from.migration_directory()?);
        }
        Ok(())
    }

    fn staged(&self) -> usize { self.moved_files.len() + self.groups.len() }

    fn stage_history(&mut self, original: &mut fs::File, to: &fsx::PinnedDir) -> io::Result<bool> {
        use std::io::Seek;
        let mut valid = Vec::new();
        let scan = history::scan(original, |raw, _| valid.extend_from_slice(raw))?;
        if !scan.recognized { return Ok(false); }
        if scan.partial {
            self.retained_history = true;
            if !valid.is_empty() && !to.has_plain_entry(history::FILE.as_ref())? {
                self.copies.push(to.pending_file(history::FILE.as_ref(), |file| fsx::PinnedDir::write_verified(file, &valid))?);
            }
            return Ok(false);
        }
        original.rewind()?;
        Ok(true)
    }

    fn stage_source(&mut self, source: &fsx::PinnedDir, destination: &fsx::PinnedDir, custom: bool) -> io::Result<()> {
        copy_data(source, destination, DataArea::Root, self)?;
        if custom { mark_location(source, self, false)?; }
        Ok(())
    }

    fn stage_settings(&mut self, destination: &fsx::PinnedDir) -> io::Result<()> {
        let Some(contents) = self.pending.as_deref() else { return Ok(()) };
        settings::Settings::parse(contents)?;
        if destination.has_plain_entry(settings::FILE.as_ref())? {
            let mut file = destination.read_file(settings::FILE.as_ref())?;
            fsx::ensure_default_stream(&file)?;
            let mut existing = Vec::new();
            file.by_ref().take(settings::MAX_BYTES + 1).read_to_end(&mut existing)?;
            if existing != contents {
                return Err(io::Error::new(io::ErrorKind::AlreadyExists, LocationConflict(destination.path().join(settings::FILE))));
            }
            self.matched_settings = Some(file);
            return Ok(());
        }
        self.copies.push(destination.pending_file(settings::FILE.as_ref(), |file| fsx::PinnedDir::write_verified(file, contents))?);
        Ok(())
    }

    fn commit(&mut self, pending: &mut PendingSettings, publish: impl FnOnce() -> io::Result<()>) -> io::Result<Published> {
        if pending.contents != self.pending { return Err(io::Error::other("locationbusy")); }
        for group in &self.groups { group.validate()?; }
        if let Some(history) = self.returning_history.take() {
            for group in &mut self.groups { group.hold_for_publish()?; }
            history.publish(publish)?;
            self.archived_history = true;
        } else {
            publish()?;
        }
        for copy in &mut self.copies { copy.commit(); }
        for group in &mut self.groups { group.commit(); }
        *pending = PendingSettings::default();
        Ok(Published(std::mem::take(self)))
    }

    fn rollback(self, error: io::Error) -> io::Error {
        drop(self.groups);
        drop(self.returning_history);
        let error = fsx::rollback_copies(self.copies.into_iter().rev(), error);
        for dir in self.created_dirs.into_iter().rev() { let _ = dir.remove(); }
        error
    }
}

#[must_use]
struct Published(Migration);

impl Published {
    fn finish(self) -> LocationOutcome {
        let migration = self.0;
        let mut remaining = migration.retained_groups;
        for group in migration.groups {
            if group.remove_originals().is_err() { remaining += 1; }
        }
        for file in migration.moved_files {
            if file.remove_original().is_err() { remaining += 1; }
        }
        drop(migration.copies);
        for dir in migration.moved_dirs {
            if let Err(error) = dir.remove() && error.kind() != io::ErrorKind::DirectoryNotEmpty { remaining += 1; }
        }
        if migration.retained_history { LocationOutcome::HistoryRetained }
        else if remaining > 0 { LocationOutcome::OriginalsRemain }
        else if migration.archived_history { LocationOutcome::HistoryArchived }
        else { LocationOutcome::Complete }
    }
}

#[derive(PartialEq, Eq)]
pub enum LocationOutcome { Complete, OriginalsRemain, HistoryRetained, HistoryArchived }

fn copy_data(
    from: &fsx::PinnedDir,
    to: &fsx::PinnedDir,
    area: DataArea,
    migration: &mut Migration,
) -> io::Result<()> {
    let source = fs::canonicalize(from.path())?;
    let target = fs::canonicalize(to.path())?;
    if source.starts_with(&target) || target.starts_with(&source) {
        return Err(io::Error::other("nested"));
    }
    if matches!(area, DataArea::Backup) { return migration.stage_group(from, to); }
    if matches!(area, DataArea::Root) { from.check_streams()?; }
    let before = migration.staged();
    let mut files = Vec::new();
    for entry in fs::read_dir(from.path())? {
        let entry = entry?;
        let name = entry.file_name();
        let meta = fs::symlink_metadata(entry.path())?;
        use std::os::windows::fs::MetadataExt;
        if fsx::attrs_reparse(meta.file_attributes()) { continue; }
        let Some(leaf) = name.to_str() else { continue };
        let normalized = leaf.to_ascii_lowercase();
        if meta.is_dir() {
            let Some(child) = area.child(&normalized) else { continue };
            let child_src = from.child(&name, false)?;
            let created = migration.created_dirs.len();
            let copied = migration.staged();
            let child_dst = to.migration_child(normalized.as_ref(), &mut migration.created_dirs)?;
            copy_data(&child_src, &child_dst, child, migration)?;
            drop(child_dst);
            if migration.staged() == copied {
                for dir in migration.created_dirs.drain(created..).rev() { dir.remove()?; }
            }
        } else if meta.is_file() && area.accepts(&normalized) {
            let mut original = from.migration_source(&name)?;
            let recognized = if matches!(area, DataArea::Root) && normalized == history::FILE {
                migration.stage_history(&mut original, to)?
            } else {
                area.recognized(&normalized, &mut original)?
            };
            if !recognized {
                if normalized == settings::FILE { return Err(io::Error::other("changed")); }
                continue;
            }
            files.push((name, std::ffi::OsString::from(normalized), original));
        }
    }
    for (name, destination, mut original) in files {
        let settings = matches!(area, DataArea::Root) && destination == settings::FILE;
        if settings && std::mem::replace(&mut migration.found_settings, true) { return Err(io::Error::other("changed")); }
        let replacing = settings && migration.pending.is_some();
        let matching = if replacing {
            None
        } else if to.has_plain_entry(&destination)? {
            match matching_file(&mut original, to, &destination) {
                Err(error) if destination == history::FILE && error.kind() == io::ErrorKind::AlreadyExists => {
                    if migration.returning_history.is_some() { return Err(error); }
                    migration.returning_history = Some(ReturningHistory::prepare(to, &mut original, error)?);
                    None
                }
                result => Some(result?),
            }
        } else {
            migration.copies.push(to.copy_from(&destination, &mut original)?);
            None
        };
        migration.moved_files.push(MigratedFile {
            original, directory: from.path().to_path_buf(), name, _matching_destination: matching,
        });
    }
    if !matches!(area, DataArea::Root) && migration.staged() > before {
        migration.moved_dirs.push(from.migration_directory()?);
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
    super::ignore_missing(fsx::PinnedDir::open(parent).and_then(|directory| directory.remove_file(name)))
}

fn clear_pointer() -> io::Result<()> {
    let [primary, fallback] = pointer_files();
    if fsx::plain_exists(&primary) == Some(true) {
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

const LOCATION_MARK: &str = "wisping-folder.txt";
const LOCATION_SIGNATURE: &[u8] = b"Wisping data folder v1\r\n";

fn marked_location(dir: &fsx::PinnedDir) -> io::Result<bool> {
    let mut file = match dir.read_file(LOCATION_MARK.as_ref()) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    fsx::ensure_default_stream(&file)?;
    let mut bytes = [0; LOCATION_SIGNATURE.len()];
    if fsx::linked_file_identity(&file)?.is_some() || file.metadata()?.len() != bytes.len() as u64 {
        return Err(io::Error::other("occupiedfolder"));
    }
    file.read_exact(&mut bytes)?;
    if bytes != LOCATION_SIGNATURE { return Err(io::Error::other("occupiedfolder")); }
    Ok(true)
}

fn mark_location(dir: &fsx::PinnedDir, migration: &mut Migration, entering: bool) -> io::Result<()> {
    if marked_location(dir)? { return Ok(()); }
    if entering && fs::read_dir(dir.path())?.next().transpose()?.is_some()
        && settings::Settings::snapshot(dir)?.is_none() {
        return Err(io::Error::other("occupiedfolder"));
    }
    migration.copies.push(dir.pending_file(LOCATION_MARK.as_ref(), |file| {
        fsx::PinnedDir::write_verified(file, LOCATION_SIGNATURE)
    })?);
    Ok(())
}

pub fn select_location(parent: &Path) -> io::Result<LocationOutcome> {
    set_location(&parent.join("Wisping"), true)
}

fn set_location(new: &Path, custom: bool) -> std::io::Result<LocationOutcome> {
    if !new.is_absolute() {
        return Err(std::io::Error::other("notfull"));
    }
    if !data_dir_allowed(new) {
        return Err(std::io::Error::other("badfolder"));
    }
    let _turn = WRITING.locked();
    let _location = match LOCATION_USE.try_write() {
        Ok(guard) => guard,
        Err(TryLockError::Poisoned(error)) => error.into_inner(),
        Err(TryLockError::WouldBlock) => return Err(io::Error::other("locationbusy")),
    };
    let active = ROOT.read_locked().as_ref().expect("data location not initialized").clone();
    let source = active.original()?;
    let current = active.path.to_path_buf();
    let target = resolved_location(new)?;
    if let Ok(original) = resolved_location(&current) {
        if original == target {
            let _guard = source.map(fsx::PinnedDir::hold_for_publish).transpose()?;
            flush_pending()?;
            return Ok(LocationOutcome::Complete);
        }
        if target.starts_with(&original) || original.starts_with(&target) {
            return Err(io::Error::other("nested"));
        }
    }
    let pointer = if resolved_location(&default_root()).is_ok_and(|path| path == target) {
        None
    } else {
        Some(new.to_str().filter(|text| text.len() as u64 <= MAX_POINTER && text.trim() == *text)
            .ok_or_else(|| io::Error::other("badfolder"))?)
    };

    let mut migration = Migration { pending: LATER.locked().contents.clone(), ..Migration::default() };
    let changed = (|| {
        let destination = fsx::PinnedDir::migration_destination(new, &mut migration.created_dirs)?;
        if custom { mark_location(&destination, &mut migration, true)?; }
        if !writable_in(&destination) {
            return Err(std::io::Error::other("nowrite"));
        }
        let source_has_settings = source.as_ref().map(settings::Settings::snapshot).transpose()?.flatten().is_some();
        if let Some(source) = &source {
            migration.stage_source(source, &destination, is_custom())?;
        }
        if source_has_settings && !migration.found_settings { return Err(io::Error::other("changed")); }
        migration.stage_settings(&destination)?;
        let destination_settings = if migration.found_settings || migration.pending.is_some() {
            None
        } else {
            settings::Settings::for_location(&destination, source.as_ref())?
        };
        let destination_id = destination.identity()?;
        let _source_guard = source.map(fsx::PinnedDir::hold_for_publish).transpose()?;
        let _destination_guard = destination.hold_for_publish()?;
        let mut commit = || migration.commit(&mut LATER.locked(), || {
            match pointer {
                Some(path) => write_pointer(&location_pointer(path, destination_id))?,
                None => clear_pointer()?,
            }
            CUSTOM.store(pointer.is_some(), Ordering::SeqCst);
            set_root(DataRoot { path: new.into(), identity: Some(destination_id) });
            Ok(())
        });
        match destination_settings {
            Some(settings) => settings.activate(commit),
            None => commit(),
        }
    })();
    match changed {
        Ok(published) => Ok(published.finish()),
        Err(error) => Err(migration.rollback(error)),
    }
}

pub fn reset_location() -> std::io::Result<LocationOutcome> {
    set_location(&default_root(), false)
}

pub struct BackupDir {
    pin: Option<fsx::PinnedDir>,
    guard: fsx::DirectoryCleanup,
    discard: bool,
    _location: RwLockReadGuard<'static, ()>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum BackupStatus { Saved, NotKept, Unconfirmed }

impl BackupDir {
    pub(super) fn retained(&self) -> bool { !self.discard }

    fn finalize(&mut self) -> io::Result<bool> {
        drop(self.pin.take());
        super::backups::finish(&self.guard, self.discard)
    }

    fn finish(mut self) -> BackupStatus {
        match self.finalize() {
            Ok(true) => BackupStatus::Saved,
            Ok(false) => BackupStatus::NotKept,
            Err(_) => BackupStatus::Unconfirmed,
        }
    }
}

impl Drop for BackupDir {
    fn drop(&mut self) {
        if self.pin.is_some() { let _ = self.finalize(); }
    }
}

impl std::ops::Deref for BackupDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        self.guard.path()
    }
}

pub fn with_backup<T>(operation: impl FnOnce(&BackupDir) -> io::Result<T>) -> io::Result<(T, BackupStatus)> {
    let dir = new_backup_dir()?;
    let result = operation(&dir);
    let status = dir.finish();
    result.map(|value| (value, status))
}

fn new_backup_dir() -> std::io::Result<BackupDir> {
    let location = use_location();
    let stem = sys::stamp_name();
    let parent = ensure_root()?.private_child("backup".as_ref())?;
    for n in 0..100 {
        let name = if n == 0 { stem.clone() } else { format!("{}-{}", stem, n) };
        if super::regbackup::integrity::user_id_in_use(&name) { continue; }
        let dir = parent.path().join(&name);
        match fs::create_dir(&dir) {
            Ok(()) => {
                let target = parent.deletable_child(name.as_ref())?;
                if let Err(e) = target.make_private() {
                    let _ = target.remove();
                    return Err(e);
                }
                let guard = target.migration_directory()?;
                drop(target);
                let pin = guard.pin()?;
                return Ok(BackupDir { pin: Some(pin), guard, discard: !settings::backups_on(), _location: location });
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::other("could not create a backup folder"))
}

const LOG_FILE: &str = "wisping.log";
const LOG_HEADER: &[u8] = b"Wisping activity log v1\r\n";
const MAX_LOG: u64 = 1024 * 1024;
#[derive(Default)]
struct LogStatus {
    warning: Option<io::Error>,
    failed: bool,
}

impl LogStatus {
    fn record(&mut self, result: io::Result<()>) -> bool {
        let notify = result.is_err() && !self.failed && self.warning.is_none();
        self.failed = result.is_err();
        if notify { self.warning = result.err(); }
        notify
    }
}

#[derive(Clone, Copy)]
pub enum Cleanup { Retention, Receipts }

static CLEANUP_ERRORS: Mutex<[Option<io::Error>; 2]> = Mutex::new([None, None]);

pub(super) fn report_cleanup(kind: Cleanup, result: io::Result<()>) {
    if let Err(error) = result {
        CLEANUP_ERRORS.locked()[kind as usize].get_or_insert(error);
        if let Some(wake) = WAKE.get() { wake(); }
    }
}

pub fn take_cleanup_error() -> Option<(Cleanup, io::Error)> {
    let mut errors = CLEANUP_ERRORS.locked();
    [Cleanup::Retention, Cleanup::Receipts].into_iter()
        .find_map(|kind| errors[kind as usize].take().map(|error| (kind, error)))
}

static LOG_WRITER: Mutex<()> = Mutex::new(());
static LOG_STATUS: Mutex<LogStatus> = Mutex::new(LogStatus { warning: None, failed: false });

pub fn take_log_error() -> Option<io::Error> {
    LOG_STATUS.locked().warning.take()
}

fn owned_log(file: &mut fs::File) -> io::Result<bool> {
    fsx::has_header(file, LOG_HEADER)
}

pub fn log_path() -> Option<PathBuf> {
    let dir = ROOT.read_locked().as_ref()?.original().ok()??;
    let mut file = dir.read_file(LOG_FILE.as_ref()).ok()?;
    owned_log(&mut file).ok()?.then(|| dir.path().join(LOG_FILE))
}

fn write_log(line: &str) -> io::Result<()> {
    ensure_root().and_then(|dir| log_in(&dir, line))
}

pub fn start_log() -> io::Result<()> {
    let _location = use_location();
    let _writer = LOG_WRITER.locked();
    let result = write_log("activity log enabled");
    LOG_STATUS.locked().failed = result.is_err();
    result
}

pub fn log(line: &str) {
    if !settings::log_on() { return; }
    let _location = use_location();
    let _writer = LOG_WRITER.locked();
    let result = write_log(line);
    let notify = LOG_STATUS.locked().record(result);
    if notify && let Some(wake) = WAKE.get() { wake(); }
}

pub fn log_panic(line: &str) {
    if !settings::try_log_on() { return; }
    let Ok(_location) = LOCATION_USE.try_read() else { return };
    let Ok(_writer) = LOG_WRITER.try_lock() else { return };
    if let Some(root) = ROOT.try_read().ok().and_then(|root| root.as_ref().cloned())
        && let Ok(Some(dir)) = root.original()
        && let Ok(dir) = dir.require_private() {
        let _ = log_in(&dir, line);
    }
}

fn log_in(dir: &fsx::PinnedDir, line: &str) -> io::Result<()> {
    use std::io::{Seek, SeekFrom, Write};
    let s = sys::now_local();
    let stamp = format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", s.year, s.month, s.day, s.hour, s.minute, s.second);
    let clean = line.replace(['\r', '\n'], " ");
    let entry = format!("{} {}\n", stamp, clean);
    if !dir.has_plain_entry(LOG_FILE.as_ref())? {
        return dir.write_new_file(LOG_FILE.as_ref(), &[LOG_HEADER, entry.as_bytes()].concat());
    }
    let mut file = dir.open_for_update(LOG_FILE.as_ref())?;
    if !owned_log(&mut file)? { return Err(io::Error::other("unrecognized log")); }
    if file.metadata()?.len().saturating_add(entry.len() as u64) > MAX_LOG {
        file.set_len(LOG_HEADER.len() as u64)?;
    }
    file.seek(SeekFrom::End(0))?;
    file.write_all(entry.as_bytes())?;
    file.sync_data()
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

#[derive(Default)]
struct PendingSettings {
    contents: Option<Vec<u8>>,
    warning: Option<io::Error>,
    warned: bool,
}

impl PendingSettings {
    fn complete(&mut self, contents: Vec<u8>, result: io::Result<()>) -> io::Result<()> {
        if result.is_err() {
            self.contents.get_or_insert(contents);
        } else {
            self.warning = None;
            self.warned = false;
        }
        result
    }

    fn warn(&mut self, error: io::Error) -> bool {
        if self.warned { return false; }
        self.warning = Some(error);
        self.warned = true;
        true
    }
}

static LATER: Mutex<PendingSettings> = Mutex::new(PendingSettings { contents: None, warning: None, warned: false });
static WRITING: Mutex<()> = Mutex::new(());
static WAKE: OnceLock<Box<dyn Fn() + Send + Sync>> = OnceLock::new();

pub fn on_save_error(wake: impl Fn() + Send + Sync + 'static) {
    let _ = WAKE.set(Box::new(wake));
}

pub fn take_save_error() -> Option<io::Error> {
    LATER.locked().warning.take()
}

pub(super) fn save_settings_later(contents: Vec<u8>) {
    LATER.locked().contents = Some(contents);
    super::pool::spawn(flush);
}

pub fn flush() {
    let _turn = WRITING.locked();
    if let Err(error) = flush_pending() && LATER.locked().warn(error) && let Some(wake) = WAKE.get() {
        wake();
    }
}

pub fn flush_checked() -> io::Result<()> {
    let _turn = WRITING.locked();
    let result = flush_pending();
    if result.is_err() {
        let mut pending = LATER.locked();
        pending.warning = None;
        pending.warned = true;
    }
    result
}

pub fn discard_unsaved_settings() {
    let _turn = WRITING.locked();
    *LATER.locked() = PendingSettings::default();
}

fn write_settings(directory: fsx::PinnedDir, contents: &[u8]) -> io::Result<()> {
    settings::Settings::parse(contents)?;
    let name = settings::FILE.as_ref();
    settings::Settings::snapshot(&directory)?;
    directory.replace_file(name, contents)
}

fn flush_pending() -> io::Result<()> {
    let Some(contents) = LATER.locked().contents.take() else { return Ok(()); };
    let result = ensure_root().and_then(|directory| write_settings(directory, &contents));
    LATER.locked().complete(contents, result)
}

#[cfg(test)]
pub(super) static TEST_CLEANUP: Mutex<()> = Mutex::new(());

#[cfg(test)]
static TEST_LOCATION: Mutex<()> = Mutex::new(());

#[cfg(test)]
pub(crate) fn with_test_root(path: &Path, work: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    let _test = TEST_LOCATION.locked();
    struct Reset(Option<DataRoot>);
    impl Drop for Reset {
        fn drop(&mut self) { *ROOT.write_locked() = self.0.take(); }
    }
    let _reset = Reset(ROOT.write_locked().replace(DataRoot::initial(path.into(), true)?));
    work()
}

#[cfg(test)]
mod tests {
    use super::{DataArea, LocationOutcome, Migration, PendingSettings, copy_data, fs, fsx, io, mark_location, settings, write_settings};

    #[test]
    fn saved_location_rejects_replacement_across_restarts() -> io::Result<()> {
        let (folder, from, to) = migration_folders("restarted")?;
        let pointer = folder.join(super::POINTER);
        fs::write(from.join(super::LOCATION_MARK), super::LOCATION_SIGNATURE)?;
        fs::write(&pointer, from.to_str().unwrap())?;
        let initial = super::read_location(&pointer)?.unwrap();
        assert_eq!(fs::read_to_string(&pointer)?, super::location_pointer(from.to_str().unwrap(), initial.identity.unwrap()));
        fs::rename(&from, folder.join("old"))?;
        fs::rename(&to, &from)?;
        fs::write(from.join(super::LOCATION_MARK), super::LOCATION_SIGNATURE)?;
        assert!(matches!(super::read_location(&pointer), Err(error) if error.to_string() == "missingdata"));
        fs::remove_file(&pointer)?;
        for dir in [from, folder.join("old")] {
            fs::remove_file(dir.join(super::LOCATION_MARK))?;
            fs::remove_dir(dir)?;
        }
        fs::remove_dir(folder)
    }

    #[test]
    fn invalid_primary_location_is_not_treated_as_absent() -> io::Result<()> {
        let folder = std::env::current_exe()?.with_file_name(format!("pointer-test-{}", std::process::id()));
        fs::create_dir(&folder)?;
        let pointer = folder.join(super::POINTER);
        assert!(super::read_location(&pointer)?.is_none());
        fs::write(&pointer, b"invalid")?;
        assert!(super::read_location(&pointer).is_err());
        fs::remove_file(pointer)?;
        fs::remove_dir(folder)
    }

    #[test]
    fn migration_preserves_unrelated_files_and_directories() -> io::Result<()> {
        let folder = std::env::current_exe()?.with_file_name(format!("migration-test-{}", std::process::id()));
        fs::create_dir(&folder)?;
        let from = folder.join("from");
        let to = folder.join("to");
        fs::create_dir(&from)?;
        fs::create_dir(&to)?;
        fs::create_dir(from.join("personal"))?;
        fs::create_dir(from.join("reports"))?;
        let unrelated = ["notes.txt", "history.txt", "cleaner.log", "settings.txt", "personal/photo.png", "reports/clean-20261218-120000.txt"];
        for name in unrelated { fs::write(from.join(name), b"personal")?; }
        let ini = b"format=wisping-settings-1\ncomplete=1\n";
        fs::write(from.join(settings::FILE), ini)?;
        let report = "reports/clean-20261218-130000.txt";
        fs::write(from.join(report), b"Wisping - clean report 2026-12-18")?;
        let mut migration = Migration::default();
        copy_data(&fsx::PinnedDir::open(&from)?, &fsx::PinnedDir::open(&to)?, DataArea::Root, &mut migration)?;
        assert_eq!(migration.moved_files.len(), 2);
        let migration = migration.commit(&mut PendingSettings::default(), || Ok(()))?;
        assert!(migration.finish() == LocationOutcome::Complete);
        for name in unrelated {
            assert_eq!(fs::read(from.join(name))?, b"personal");
            assert!(!to.join(name).exists());
            fs::remove_file(from.join(name))?;
        }
        assert_eq!(fs::read(to.join(settings::FILE))?, ini);
        assert_eq!(fs::read(to.join(report))?, b"Wisping - clean report 2026-12-18");
        fs::remove_file(to.join(settings::FILE))?;
        fs::remove_file(to.join(report))?;
        for path in [to.join("reports"), from.join("reports"), from.join("personal"), from, to, folder] {
            fs::remove_dir(path)?;
        }
        Ok(())
    }

    fn migration_folders(label: &str) -> io::Result<(std::path::PathBuf, std::path::PathBuf, std::path::PathBuf)> {
        let folder = std::env::current_exe()?.with_file_name(format!("{label}-test-{}", std::process::id()));
        fs::create_dir(&folder)?;
        let from = folder.join("from");
        let to = folder.join("to");
        fs::create_dir(&from)?;
        fsx::PinnedDir::create_private(&to)?;
        Ok((folder, from, to))
    }

    #[test]
    fn mixed_case_settings_and_reports_move_to_canonical_names() -> io::Result<()> {
        let (folder, from, to) = migration_folders("case")?;
        let ini = b"format=wisping-settings-1\nremember=1\ncomplete=1\n";
        fs::write(from.join("Settings.INI"), ini)?;
        fs::create_dir(from.join("Reports"))?;
        fs::write(from.join("Reports/CLEAN-20261218-130000.TXT"), b"Wisping - clean report 2026-12-18")?;
        let mut migration = Migration::default();
        copy_data(&fsx::PinnedDir::open(&from)?, &fsx::PinnedDir::open(&to)?, DataArea::Root, &mut migration)?;
        assert!(migration.found_settings);
        let migration = migration.commit(&mut PendingSettings::default(), || Ok(()))?;
        assert!(migration.finish() == LocationOutcome::Complete);
        assert_eq!(fs::read(to.join(settings::FILE))?, ini);
        fs::remove_file(to.join(settings::FILE))?;
        fs::remove_file(to.join("reports/clean-20261218-130000.txt"))?;
        for path in [to.join("reports"), from, to, folder] { fs::remove_dir(path)?; }
        Ok(())
    }

    #[test]
    fn pending_settings_survive_failed_publish_and_move_without_source_write() -> io::Result<()> {
        let (folder, from, to) = migration_folders("pending")?;
        let old = b"format=wisping-settings-1\nremember=0\ncomplete=1\n";
        let next = b"format=wisping-settings-1\nremember=1\ncomplete=1\n";
        fs::write(from.join(settings::FILE), old)?;
        let mut pending = PendingSettings { contents: Some(next.to_vec()), ..PendingSettings::default() };
        let stage = |pending: &PendingSettings| -> io::Result<Migration> {
            let mut migration = Migration { pending: pending.contents.clone(), ..Migration::default() };
            let destination = fsx::PinnedDir::open(&to)?;
            copy_data(&fsx::PinnedDir::open(&from)?, &destination, DataArea::Root, &mut migration)?;
            migration.stage_settings(&destination)?;
            Ok(migration)
        };
        let mut migration = stage(&pending)?;
        let error = migration.commit(&mut pending, || Err(io::Error::other("not writable"))).err().unwrap();
        drop(migration.rollback(error));
        assert_eq!(pending.contents.as_deref(), Some(next.as_slice()));
        assert!(!to.join(settings::FILE).exists());
        assert_eq!(fs::read(from.join(settings::FILE))?, old);
        fs::write(to.join(settings::FILE), old)?;
        assert!(stage(&pending).is_err());
        assert_eq!(fs::read(to.join(settings::FILE))?, old);
        fs::write(to.join(settings::FILE), next)?;
        let mut migration = stage(&pending)?;
        pending.contents = Some(old.to_vec());
        assert!(migration.commit(&mut pending, || panic!("stale settings published")).is_err());
        pending.contents = Some(next.to_vec());
        let migration = migration.commit(&mut pending, || Ok(()))?;
        assert!(pending.contents.is_none());
        assert!(migration.finish() == LocationOutcome::Complete);
        assert_eq!(fs::read(to.join(settings::FILE))?, next);
        fs::remove_file(to.join(settings::FILE))?;
        for path in [from, to, folder] { fs::remove_dir(path)?; }
        Ok(())
    }

    #[test]
    fn locked_original_reports_partial_move_and_preserves_both_copies() -> io::Result<()> {
        let (folder, from, to) = migration_folders("locked")?;
        let ini = b"format=wisping-settings-1\ncomplete=1\n";
        fs::write(from.join(settings::FILE), ini)?;
        let held = fsx::PinnedDir::open(&from)?.read_file(settings::FILE.as_ref())?;
        let mut migration = Migration::default();
        copy_data(&fsx::PinnedDir::open(&from)?, &fsx::PinnedDir::open(&to)?, DataArea::Root, &mut migration)?;
        let migration = migration.commit(&mut PendingSettings::default(), || Ok(()))?;
        let outcome = migration.finish();
        assert!(outcome == LocationOutcome::OriginalsRemain);
        assert!(crate::backup_actions::location_message(Ok(outcome), "backups.folder.moved").is_err());
        drop(held);
        for path in [from, to] {
            assert_eq!(fs::read(path.join(settings::FILE))?, ini);
            fs::remove_file(path.join(settings::FILE))?;
            fs::remove_dir(path)?;
        }
        fs::remove_dir(folder)
    }

    #[test]
    fn private_startup_backups_can_move_without_receipts_or_size_cap() -> io::Result<()> {
        let (folder, from, to) = migration_folders("legacy")?;
        let group = from.join("backup/20261218-120000");
        let destination = to.join("backup/20261218-120000");
        let source = fsx::PinnedDir::create_private(&group)?;
        let names = [("startup-user-small.lnk", 4), ("startup-user-large.exe", 16 * 1024 * 1024 + 1)];
        for (name, size) in names { fs::File::create_new(group.join(name))?.set_len(size)?; }
        drop(source);
        let mut migration = Migration::default();
        copy_data(&fsx::PinnedDir::open(&from)?, &fsx::PinnedDir::open(&to)?, DataArea::Root, &mut migration)?;
        assert_eq!(migration.groups.iter().map(|group| group.len()).sum::<usize>(), 2);
        let migration = migration.commit(&mut PendingSettings::default(), || Ok(()))?;
        assert!(migration.finish() == LocationOutcome::Complete);
        for (name, size) in names {
            let path = destination.join(name);
            assert_eq!(fs::metadata(&path)?.len(), size);
            fs::remove_file(path)?;
        }
        for path in [destination, to.join("backup"), from, to, folder] { fs::remove_dir(path)?; }
        Ok(())
    }

    #[test]
    fn logging_failures_are_reported_once_until_recovery() {
        let mut status = super::LogStatus::default();
        let failure = || Err(io::Error::other("disk full"));
        assert!(status.record(failure()));
        assert!(!status.record(failure()));
        assert_eq!(status.warning.take().unwrap().to_string(), "disk full");
        assert!(!status.record(failure()));
        assert!(!status.record(Ok(())));
        assert!(status.record(failure()));
        assert!(!status.record(Ok(())));
        assert!(status.warning.is_some());
    }

    #[test]
    fn log_rotation_and_migration_require_the_wisping_header() -> io::Result<()> {
        let (folder, from, to) = migration_folders("log")?;
        let source = fsx::PinnedDir::open(&from)?;
        let target = fsx::PinnedDir::open(&to)?;
        let old = from.join("cleaner.log");
        let log = from.join(super::LOG_FILE);
        let external = "2026-12-19 12:34:56 Other application\n".repeat(30000);
        assert!(external.len() as u64 > super::MAX_LOG);
        fs::write(&old, &external)?;
        fs::write(&log, &external)?;
        assert!(super::log_in(&source, "first").is_err());
        let mut skipped = Migration::default();
        copy_data(&source, &target, DataArea::Root, &mut skipped)?;
        assert!(skipped.copies.is_empty());
        assert_eq!(fs::read_to_string(&log)?, external);
        fs::remove_file(&log)?;
        super::log_in(&source, "first")?;
        super::log_in(&source, "second")?;
        assert!(fs::read_to_string(&log)?.contains("first\n"));
        fs::OpenOptions::new().write(true).open(&log)?.set_len(super::MAX_LOG)?;
        super::log_in(&source, "third")?;
        let rotated = fs::read(&log)?;
        assert!(rotated.starts_with(super::LOG_HEADER) && rotated.ends_with(b"third\n") && rotated.len() < 100);
        let mut migration = Migration::default();
        copy_data(&source, &target, DataArea::Root, &mut migration)?;
        let migration = migration.commit(&mut PendingSettings::default(), || Ok(()))?;
        assert!(migration.finish() == LocationOutcome::Complete);
        assert_eq!(fs::read(to.join(super::LOG_FILE))?, rotated);
        assert!(!log.exists());
        assert_eq!(fs::read_to_string(&old)?, external);
        drop((source, target));
        fs::remove_file(old)?;
        fs::remove_file(to.join(super::LOG_FILE))?;
        for path in [from, to, folder] { fs::remove_dir(path)?; }
        Ok(())
    }

    #[test]
    fn pinned_migration_allows_location_pointer_replacement() -> io::Result<()> {
        let (folder, from, to) = migration_folders("publish")?;
        let pointer = folder.join(super::POINTER);
        super::write_pointer_file(&pointer, from.to_str().unwrap())?;
        let source = fsx::PinnedDir::open(&from)?.hold_for_publish()?;
        let destination = fsx::PinnedDir::open(&to)?.hold_for_publish()?;
        assert!(fs::rename(&from, folder.join("moved")).is_err());
        assert!(fs::rename(&to, folder.join("replaced")).is_err());
        write_settings(fsx::PinnedDir::open(&from)?, b"format=wisping-settings-1\ncomplete=1\n")?;
        fs::remove_file(from.join(settings::FILE))?;
        super::write_pointer_file(&pointer, to.to_str().unwrap())?;
        assert_eq!(fs::read_to_string(&pointer)?, to.to_str().unwrap());
        drop((source, destination));
        fs::remove_file(pointer)?;
        for path in [from, to, folder] { fs::remove_dir(path)?; }
        Ok(())
    }

    #[test]
    fn missing_or_replaced_source_is_not_an_empty_first_run() -> io::Result<()> {
        let folder = std::env::current_exe()?.with_file_name(format!("source-test-{}", std::process::id()));
        fs::create_dir(&folder)?;
        let path = folder.join("data");
        let old = folder.join("original");
        assert!(super::DataRoot::initial(path.clone(), true).is_err());
        let mut first = super::DataRoot::initial(path.clone(), false)?;
        assert!(first.original()?.is_none());
        drop(first.ensure()?);
        let existing = super::DataRoot::initial(path.clone(), true)?;
        fs::rename(&path, &old)?;
        assert!(first.original().is_err());
        assert!(first.ensure().is_err());
        assert!(!path.exists());
        fs::create_dir(&path)?;
        assert!(existing.original().is_err());
        assert!(first.open().is_err());
        assert!(first.ensure().is_err());
        fs::remove_dir(&path)?;
        fs::rename(&old, &path)?;
        assert!(existing.original()?.is_some());
        fs::remove_dir(path)?;
        fs::remove_dir(folder)
    }

    #[test]
    fn replaced_data_folder_blocks_history_and_backup_actions() -> io::Result<()> {
        use crate::engine::{backups, history, lock::RwLockExt};
        let (folder, from, to) = migration_folders("swapped")?;
        let active = super::DataRoot::initial(from.clone(), true)?;
        fs::remove_dir(&to)?;
        fs::rename(&from, &to)?;
        let root = from.join("backup");
        let id = "20261218-120000";
        let group = root.join(id);
        fs::create_dir_all(&group)?;
        let file = group.join("startup-user-item.lnk");
        fs::write(&file, b"replacement")?;
        let history = from.join("history.txt");
        fs::write(&history, b"2026-12-19 00:00\tclean\t1\t0\t1\n")?;
        let _test = super::TEST_LOCATION.lock().unwrap_or_else(|e| e.into_inner());
        let saved = super::ROOT.write_locked().replace(active);
        let cleared = history::clear();
        let item = backups::Backup::for_test(&root, id)?;
        let delete = backups::BackupTarget::prepare(&root, item.clone(), true);
        let restore = backups::BackupTarget::prepare(&root, item.clone(), false);
        let batch = backups::DeleteBatch::prepare(root.clone(), vec![item]);
        *super::ROOT.write_locked() = saved;
        assert!(cleared.is_err() && delete.is_err() && restore.is_err() && batch.is_err());
        assert_eq!(fs::read(&file)?, b"replacement");
        assert!(history.exists());
        fs::remove_file(history)?;
        fs::remove_file(file)?;
        fs::remove_dir(group)?;
        fs::remove_dir(root)?;
        fs::remove_dir(from)?;
        fs::remove_dir(to)?;
        fs::remove_dir(folder)
    }

    #[test]
    fn source_marker_conflict_rolls_back_destination_and_keeps_original_settings() -> io::Result<()> {
        let (folder, from, to) = migration_folders("marker-conflict")?;
        let ini = b"format=wisping-settings-1\ncomplete=1\n";
        fs::write(from.join(settings::FILE), ini)?;
        fs::write(from.join(super::LOCATION_MARK), b"other")?;
        let mut migration = Migration::default();
        let destination = fsx::PinnedDir::open(&to)?;
        mark_location(&destination, &mut migration, true)?;
        let result = migration.stage_source(&fsx::PinnedDir::open(&from)?, &destination, true);
        assert_eq!(migration.rollback(result.unwrap_err()).to_string(), "occupiedfolder");
        assert_eq!(fs::read(from.join(settings::FILE))?, ini);
        assert_eq!(fs::read(from.join(super::LOCATION_MARK))?, b"other");
        assert!(fs::read_dir(&to)?.next().is_none());
        drop(destination);
        fs::remove_file(from.join(settings::FILE))?;
        fs::remove_file(from.join(super::LOCATION_MARK))?;
        for path in [from, to, folder] { fs::remove_dir(path)?; }
        Ok(())
    }

    #[test]
    fn failed_location_publish_removes_uncommitted_folder_marker() -> io::Result<()> {
        let (folder, from, to) = migration_folders("marker-rollback")?;
        let destination = fsx::PinnedDir::open(&to)?;
        let mut migration = Migration::default();
        mark_location(&destination, &mut migration, true)?;
        let error = migration.commit(&mut PendingSettings::default(), || Err(io::Error::other("pointer locked"))).err().unwrap();
        assert_eq!(migration.rollback(error).to_string(), "pointer locked");
        assert!(!to.join(super::LOCATION_MARK).exists());
        drop(destination);
        fs::remove_dir(from)?;
        fs::remove_dir(to)?;
        fs::remove_dir(folder)
    }

    #[test]
    fn returning_to_a_marked_location_preserves_leftovers() -> io::Result<()> {
        let (folder, from, to) = migration_folders("roundtrip")?;
        let a = fsx::PinnedDir::open(&from)?;
        let b = fsx::PinnedDir::open(&to)?;
        let mut outbound = Migration::default();
        fs::write(from.join(settings::FILE), b"format=wisping-settings-1\ncomplete=1\n")?;
        fs::write(from.join("cleaner.log"), b"old")?;
        outbound.stage_source(&a, &b, true)?;
        let outbound = outbound.commit(&mut PendingSettings::default(), || Ok(()))?;
        assert!(outbound.finish() == LocationOutcome::Complete);
        assert!(!from.join(settings::FILE).exists());
        let mut inbound = Migration::default();
        mark_location(&a, &mut inbound, true)?;
        copy_data(&b, &a, DataArea::Root, &mut inbound)?;
        let inbound = inbound.commit(&mut PendingSettings::default(), || Ok(()))?;
        assert!(inbound.finish() == LocationOutcome::Complete);
        assert!(from.join(settings::FILE).exists());
        assert_eq!(fs::read(from.join("cleaner.log"))?, b"old");
        fs::remove_file(from.join(settings::FILE))?;
        fs::remove_file(from.join(super::LOCATION_MARK))?;
        assert!(mark_location(&a, &mut Migration::default(), true).is_err());
        fs::write(from.join(super::LOCATION_MARK), b"personal")?;
        assert!(mark_location(&a, &mut Migration::default(), true).is_err());
        drop((a, b));
        fs::remove_file(from.join(super::LOCATION_MARK))?;
        fs::remove_file(from.join("cleaner.log"))?;
        fs::remove_dir(from)?;
        fs::remove_dir(to)?;
        fs::remove_dir(folder)
    }

    #[test]
    fn listed_nonstandard_registry_file_keeps_the_group_together() -> io::Result<()> {
        let (folder, from, to) = migration_folders("listed-group")?;
        let group = "backup/20261218-120000";
        let dir = fsx::PinnedDir::create_private(&from.join(group))?;
        fs::write(dir.path().join("startup-user-app.lnk"), b"example")?;
        fs::write(dir.path().join("old.reg"), b"legacy")?;
        drop(dir);
        let mut migration = Migration::default();
        copy_data(&fsx::PinnedDir::open(&from)?, &fsx::PinnedDir::open(&to)?, DataArea::Root, &mut migration)?;
        assert!(migration.copies.is_empty());
        let migration = migration.commit(&mut PendingSettings::default(), || Ok(()))?;
        assert!(migration.finish() == LocationOutcome::OriginalsRemain);
        assert!(!to.join(group).exists());
        for name in ["startup-user-app.lnk", "old.reg"] { fs::remove_file(from.join(group).join(name))?; }
        fs::remove_dir(from.join(group))?;
        fs::remove_dir(from.join("backup"))?;
        fs::remove_dir(from)?;
        fs::remove_dir(to)?;
        fs::remove_dir(folder)
    }

    #[test]
    fn registry_backup_moves_as_a_complete_group_or_stays_at_source() -> io::Result<()> {
        let (folder, from, to) = migration_folders("reg-group")?;
        let good = "backup/20261218-120000";
        let bad = "backup/20261218-120001";
        let reg = b"Windows Registry Editor Version 5.00\r\n\r\n[HKEY_CURRENT_USER\\Software\\Classes\\WispingTest]\r\n\"Example\"=\"value\"\r\n";
        for group in [good, bad] {
            let dir = fsx::PinnedDir::create_private(&from.join(group))?;
            fs::write(dir.path().join("0001.reg"), reg)?;
            fs::write(dir.path().join("startup-user-old.lnk"), b"old")?;
        }
        fs::write(from.join(bad).join("0002.reg"), b"unrecognized")?;
        let mut migration = Migration::default();
        copy_data(&fsx::PinnedDir::open(&from)?, &fsx::PinnedDir::open(&to)?, DataArea::Root, &mut migration)?;
        assert_eq!(migration.retained_groups, 1);
        assert_eq!(migration.groups.iter().map(|group| group.len()).sum::<usize>(), 2);
        let migration = migration.commit(&mut PendingSettings::default(), || Ok(()))?;
        assert!(migration.finish() == LocationOutcome::OriginalsRemain);
        assert!(!from.join(good).exists() && !to.join(bad).exists());
        fs::remove_file(from.join(bad).join("0002.reg"))?;
        for (base, group) in [(&from, bad), (&to, good)] {
            let dir = base.join(group);
            assert_eq!(fs::read(dir.join("0001.reg"))?, reg);
            assert_eq!(fs::read(dir.join("startup-user-old.lnk"))?, b"old");
            fs::remove_file(dir.join("0001.reg"))?;
            fs::remove_file(dir.join("startup-user-old.lnk"))?;
            fs::remove_dir(dir)?;
            fs::remove_dir(base.join("backup"))?;
            fs::remove_dir(base)?;
        }
        fs::remove_dir(folder)
    }

    #[test]
    fn damaged_history_recovers_only_complete_rows_and_keeps_original() -> io::Result<()> {
        let (folder, from, to) = migration_folders("damaged-history")?;
        let original = from.join("History.TXT");
        let destination = to.join("history.txt");
        let good = b"2026-12-19 00:00\tclean\t5\t0\t1\r\n2026-12-19 00:01\tfix\t1\t1\t0";
        let bytes = b"2026-12-19 00:00\tclean\t5\t0\t1\r\ninvalid\n\xff\n2026-12-19 00:01\tfix\t1\t1\t0";
        fs::write(&original, bytes)?;
        for rollback in [true, false, false] {
            let mut migration = Migration::default();
            copy_data(&fsx::PinnedDir::open(&from)?, &fsx::PinnedDir::open(&to)?, DataArea::Root, &mut migration)?;
            if rollback {
                let _ = migration.rollback(io::Error::other("cancelled"));
                assert!(!destination.exists());
            } else {
                let migration = migration.commit(&mut PendingSettings::default(), || Ok(()))?;
                let outcome = migration.finish();
                assert!(outcome == LocationOutcome::HistoryRetained);
                assert!(crate::backup_actions::location_message(Ok(outcome), "backups.folder.moved").is_err());
                assert_eq!(fs::read(&destination)?, good);
            }
            assert_eq!(fs::read(&original)?, bytes);
        }
        fs::remove_file(original)?;
        fs::remove_file(destination)?;
        for dir in [from, to, folder] { fs::remove_dir(dir)?; }
        Ok(())
    }

    #[test]
    fn recovered_history_returns_with_new_rows_and_rolls_back_on_publish_failure() -> io::Result<()> {
        let (folder, from, to) = migration_folders("history-return")?;
        let name = super::history::FILE;
        let original = b"broken\n2026-12-19 00:00\tclean\t5\t0\t1";
        let good = b"2026-12-19 00:00\tclean\t5\t0\t1";
        let updated = b"2026-12-19 00:00\tclean\t5\t0\t1\n2026-12-19 00:05\tfix\t1\t0\t0\n";
        fs::write(from.join(name), original)?;
        let stage = |src: &std::path::Path, dst: &std::path::Path| -> io::Result<Migration> {
            let mut migration = Migration::default();
            copy_data(&fsx::PinnedDir::open(src)?, &fsx::PinnedDir::open(dst)?, DataArea::Root, &mut migration)?;
            Ok(migration)
        };
        let mut outbound = stage(&from, &to)?;
        let outbound = outbound.commit(&mut PendingSettings::default(), || Ok(()))?;
        assert!(outbound.finish() == LocationOutcome::HistoryRetained);
        assert_eq!(fs::read(to.join(name))?, good);
        fs::write(to.join(name), [good.as_slice(), b"0\n"].concat())?;
        assert!(matches!(stage(&to, &from), Err(error) if error.kind() == io::ErrorKind::AlreadyExists));
        fs::write(to.join(name), updated)?;
        let mut failed = stage(&to, &from)?;
        let error = failed.commit(&mut PendingSettings::default(), || Err(io::Error::other("pointer"))).err().unwrap();
        assert_eq!(failed.rollback(error).to_string(), "pointer");
        assert_eq!(fs::read_dir(&from)?.count(), 1);
        assert_eq!(fs::read(from.join(name))?, original);
        assert_eq!(fs::read(to.join(name))?, updated);
        let mut inbound = stage(&to, &from)?;
        let inbound = inbound.commit(&mut PendingSettings::default(), || Ok(()))?;
        assert!(inbound.finish() == LocationOutcome::HistoryArchived);
        assert!(!to.join(name).exists());
        assert_eq!(fs::read(from.join(name))?, updated);
        fs::remove_file(from.join(name))?;
        let archive = fs::read_dir(&from)?.next().unwrap()?;
        assert!(archive.file_name().to_string_lossy().starts_with("history-damaged-"));
        assert_eq!(fs::read(archive.path())?, original);
        fs::remove_file(archive.path())?;
        for dir in [from, to, folder] { fs::remove_dir(dir)?; }
        Ok(())
    }

    #[test]
    fn roundtrip_reuses_private_residue_without_merging_backup_groups() -> io::Result<()> {
        let (folder, from, to) = migration_folders("backup-residue")?;
        let group = "backup/20261218-120000";
        let file = "startup-user-example.lnk";
        let parent = fsx::PinnedDir::create_private(&from.join("backup"))?;
        let dir = parent.private_child("20261218-120000".as_ref())?;
        fs::write(dir.path().join(file), b"original")?;
        let residue = dir.path().join("desktop.ini");
        fs::write(&residue, b"personal")?;
        drop((dir, parent));
        for (src, dst, conflict) in [(&from, &to, false), (&to, &from, true), (&to, &from, false)] {
            let mut migration = Migration::default();
            copy_data(&fsx::PinnedDir::open(src)?, &fsx::PinnedDir::open(dst)?, DataArea::Root, &mut migration)?;
            if conflict {
                let extra = dst.join(group).join("0002.reg");
                fs::write(&extra, b"other")?;
                let error = migration.commit(&mut PendingSettings::default(), || panic!()).err().unwrap();
                assert_eq!(migration.rollback(error).to_string(), "backupcollision");
                assert!(!dst.join(group).join(file).exists());
                assert_eq!(fs::read(src.join(group).join(file))?, b"original");
                assert_eq!(fs::read(&extra)?, b"other");
                fs::remove_file(extra)?;
            } else {
                let migration = migration.commit(&mut PendingSettings::default(), || Ok(()))?;
                assert!(migration.finish() == LocationOutcome::Complete);
                assert!(!src.join(group).join(file).exists());
                assert_eq!(fs::read(dst.join(group).join(file))?, b"original");
            }
            assert_eq!(fs::read(&residue)?, b"personal");
        }
        fs::remove_file(residue)?;
        fs::remove_file(from.join(group).join(file))?;
        for dir in [from.join(group), from.join("backup"), from, to, folder] { fs::remove_dir(dir)?; }
        Ok(())
    }

    #[test]
    fn locked_backup_member_preserves_the_whole_group_for_a_later_roundtrip() -> io::Result<()> {
        let (folder, from, to) = migration_folders("group-lock")?;
        let parent = fsx::PinnedDir::create_private(&from.join("backup"))?;
        let dir = parent.private_child("20261218-120000".as_ref())?;
        let group = "backup/20261218-120000";
        let files = ["startup-user-a.lnk", "startup-user-b.lnk", "startup-user-c.lnk"];
        for name in files { fs::write(dir.path().join(name), name)?; }
        let held = dir.read_file(files[1].as_ref())?;
        drop((dir, parent));
        let relocate = |src: &std::path::Path, dst: &std::path::Path| -> io::Result<LocationOutcome> {
            let mut migration = Migration::default();
            copy_data(&fsx::PinnedDir::open(src)?, &fsx::PinnedDir::open(dst)?, DataArea::Root, &mut migration)?;
            let migration = migration.commit(&mut PendingSettings::default(), || Ok(()))?;
            Ok(migration.finish())
        };
        assert!(relocate(&from, &to)? == LocationOutcome::OriginalsRemain);
        assert!(!to.join("backup").exists());
        for name in files { assert_eq!(fs::read_to_string(from.join(group).join(name))?, name); }
        drop(held);
        for (src, dst) in [(&from, &to), (&to, &from)] {
            assert!(relocate(src, dst)? == LocationOutcome::Complete);
            assert!(!src.join(group).exists());
            for name in files { assert_eq!(fs::read_to_string(dst.join(group).join(name))?, name); }
        }
        for name in files { fs::remove_file(from.join(group).join(name))?; }
        for dir in [from.join(group), from.join("backup"), from, to, folder] { fs::remove_dir(dir)?; }
        Ok(())
    }

    #[test]
    fn source_group_changes_before_and_after_publication_keep_every_original() -> io::Result<()> {
        let (folder, from, to) = migration_folders("group-change")?;
        let group = "backup/20261218-120000";
        let names = ["startup-user-a.lnk", "startup-user-b.lnk"];
        let source = from.join(group);
        fsx::PinnedDir::create_private(&source)?;
        for name in names { fs::write(source.join(name), name)?; }
        let added = source.join("0003.reg");
        for before_commit in [true, false] {
            let mut migration = Migration::default();
            copy_data(&fsx::PinnedDir::open(&from)?, &fsx::PinnedDir::open(&to)?, DataArea::Root, &mut migration)?;
            if before_commit {
                fs::write(&added, b"late")?;
                let error = migration.commit(&mut PendingSettings::default(), || panic!()).err().unwrap();
                assert_eq!(migration.rollback(error).to_string(), "backupcollision");
                assert!(!to.join(group).exists());
            } else {
                let published = migration.commit(&mut PendingSettings::default(), || Ok(()))?;
                fs::write(&added, b"late")?;
                assert!(published.finish() == LocationOutcome::OriginalsRemain);
                for name in names { assert_eq!(fs::read_to_string(to.join(group).join(name))?, name); }
            }
            for name in names { assert_eq!(fs::read_to_string(source.join(name))?, name); }
            assert_eq!(fs::read(&added)?, b"late");
            fs::remove_file(&added)?;
        }
        for root in [from, to] {
            for name in names { fs::remove_file(root.join(group).join(name))?; }
            for path in [root.join(group), root.join("backup"), root] { fs::remove_dir(path)?; }
        }
        fs::remove_dir(folder)
    }

    #[test]
    fn history_and_backup_group_publish_or_roll_back_together() -> io::Result<()> {
        let (folder, from, to) = migration_folders("combined-return")?;
        let good = b"2026-12-19 00:00\tclean\t5\t0\t1\n";
        let damaged = [good.as_slice(), b"broken\n"].concat();
        let history = super::history::FILE;
        let group = "backup/20261218-120000";
        let member = "startup-user-original.lnk";
        fsx::PinnedDir::create_private(&from.join(group))?;
        fs::write(from.join(group).join(member), b"entry")?;
        fs::write(from.join(history), good)?;
        fs::write(to.join(history), &damaged)?;
        for rollback in [true, false] {
            let mut migration = Migration::default();
            copy_data(&fsx::PinnedDir::open(&from)?, &fsx::PinnedDir::open(&to)?, DataArea::Root, &mut migration)?;
            if rollback {
                let error = migration.commit(&mut PendingSettings::default(), || Err(io::Error::other("pointer"))).err().unwrap();
                assert_eq!(migration.rollback(error).to_string(), "pointer");
                assert_eq!(fs::read(to.join(history))?, damaged);
                assert_eq!(fs::read(from.join(history))?, good);
                assert_eq!(fs::read(from.join(group).join(member))?, b"entry");
                assert!(!to.join(group).exists());
            } else {
                let published = migration.commit(&mut PendingSettings::default(), || Ok(()))?;
                assert!(published.finish() == LocationOutcome::HistoryArchived);
            }
        }
        assert_eq!(fs::read_dir(&from)?.count(), 0);
        assert_eq!(fs::read(to.join(history))?, good);
        assert_eq!(fs::read(to.join(group).join(member))?, b"entry");
        fs::remove_file(to.join(group).join(member))?;
        fs::remove_file(to.join(history))?;
        fs::remove_dir(to.join(group))?;
        fs::remove_dir(to.join("backup"))?;
        let archive = fs::read_dir(&to)?.next().unwrap()?;
        assert!(archive.file_name().to_string_lossy().starts_with("history-damaged-"));
        assert_eq!(fs::read(archive.path())?, damaged);
        fs::remove_file(archive.path())?;
        for dir in [from, to, folder] { fs::remove_dir(dir)?; }
        Ok(())
    }

    #[test]
    fn same_timestamp_backup_groups_never_merge() -> io::Result<()> {
        let (folder, from, to) = migration_folders("collision")?;
        let group = "backup/20261218-120000";
        for (base, name) in [(&from, "startup-user-a.lnk"), (&to, "startup-user-b.lnk")] {
            let parent = fsx::PinnedDir::create_private(&base.join("backup"))?;
            let dir = parent.private_child("20261218-120000".as_ref())?;
            fs::write(dir.path().join(name), name)?;
        }
        let mut migration = Migration::default();
        let error = copy_data(&fsx::PinnedDir::open(&from)?, &fsx::PinnedDir::open(&to)?, DataArea::Root, &mut migration).unwrap_err();
        assert_eq!(migration.rollback(error).to_string(), "backupcollision");
        for (base, name) in [(&from, "startup-user-a.lnk"), (&to, "startup-user-b.lnk")] {
            let dir = base.join(group);
            assert_eq!(fs::read_dir(&dir)?.count(), 1);
            assert_eq!(fs::read_to_string(dir.join(name))?, name);
            fs::remove_file(dir.join(name))?;
            fs::remove_dir(dir)?;
            fs::remove_dir(base.join("backup"))?;
            fs::remove_dir(base)?;
        }
        fs::remove_dir(folder)
    }

    #[test]
    fn unsupported_startup_backup_stays_with_its_group() -> io::Result<()> {
        let (folder, from, to) = migration_folders("unsupported")?;
        let group = from.join("backup/20261218-120000");
        fs::create_dir(from.join("backup"))?;
        fs::create_dir(&group)?;
        let large = group.join("startup-user-large.exe");
        fs::File::create_new(&large)?.set_len(16 * 1024 * 1024 + 1)?;
        let ini = b"format=wisping-settings-1\ncomplete=1\n";
        fs::write(from.join(settings::FILE), ini)?;
        let mut migration = Migration::default();
        copy_data(&fsx::PinnedDir::open(&from)?, &fsx::PinnedDir::open(&to)?, DataArea::Root, &mut migration)?;
        assert_eq!(migration.retained_groups, 1);
        let migration = migration.commit(&mut PendingSettings::default(), || Ok(()))?;
        assert!(migration.finish() == LocationOutcome::OriginalsRemain);
        assert_eq!(fs::read(to.join(settings::FILE))?, ini);
        assert!(!to.join("backup").exists());
        fs::remove_file(large)?;
        fs::remove_file(to.join(settings::FILE))?;
        for path in [group, from.join("backup"), from, to, folder] {
            fs::remove_dir(path)?;
        }
        Ok(())
    }

    #[test]
    fn migration_recognizes_only_backup_structure() {
        assert!(DataArea::Root.child("documents").is_none());
        assert!(DataArea::Backups.child("notes").is_none());
        let group = DataArea::Backups.child("20261218-120000").unwrap();
        assert!(group.accepts("0001.reg"));
        assert!(!group.accepts("unrelated.reg"));
        assert!(!group.accepts("notes.txt"));
        assert!(group.child("other").is_none());
    }

    #[test]
    fn failed_write_retains_the_newest_settings() {
        let mut pending = PendingSettings::default();
        let failed = || Err(io::Error::other("disk full"));
        assert!(pending.complete(vec![1], failed()).is_err());
        assert_eq!(pending.contents.take(), Some(vec![1]));
        pending.contents = Some(vec![2]);
        assert!(pending.complete(vec![1], failed()).is_err());
        assert_eq!(pending.contents.take(), Some(vec![2]));
    }

    #[test]
    fn repeated_errors_are_suppressed_until_recovery() {
        let mut pending = PendingSettings::default();
        assert!(pending.warn(io::Error::other("disk full")));
        assert!(pending.warning.take().is_some());
        assert!(!pending.warn(io::Error::other("disk full")));
        assert!(pending.warning.is_none());
        pending.complete(vec![1], Ok(())).unwrap();
        assert!(pending.warn(io::Error::other("permission denied")));
        pending.complete(vec![2], Ok(())).unwrap();
        assert!(pending.warning.is_none());
    }

    #[test]
    fn invalid_file_survives_and_a_repaired_file_can_be_updated() -> io::Result<()> {
        let folder = std::env::current_exe()?.with_file_name(format!("settings-test-{}", std::process::id()));
        fs::create_dir(&folder)?;
        let file = folder.join(settings::FILE);
        let open = || fsx::PinnedDir::open(&folder);
        let invalid = b"format=wisping-settings-1\n";
        let first = b"format=wisping-settings-1\nbackups=0\ncomplete=1\n";
        let next = b"format=wisping-settings-1\nbackups=1\ncomplete=1\n";
        open()?.write_new_file(settings::FILE.as_ref(), invalid)?;
        assert_eq!(write_settings(open()?, next).unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read(&file)?, invalid);
        fs::remove_file(&file)?;
        write_settings(open()?, first)?;
        assert_eq!(fs::read(&file)?, first);
        let mut oversized = first.to_vec();
        oversized.resize(settings::MAX_BYTES as usize, b' ');
        assert!(settings::Settings::parse(&oversized).is_ok());
        oversized.push(b' ');
        for bytes in [invalid.as_slice(), b"\xff", &oversized] {
            assert_eq!(write_settings(open()?, bytes).unwrap_err().kind(), io::ErrorKind::InvalidData);
            assert_eq!(fs::read(&file)?, first);
            let mut migration = Migration { pending: Some(bytes.to_vec()), ..Migration::default() };
            assert_eq!(migration.stage_settings(&open()?).unwrap_err().kind(), io::ErrorKind::InvalidData);
        }
        write_settings(open()?, next)?;
        assert_eq!(fs::read(&file)?, next);
        fs::remove_file(file)?;
        fs::remove_dir(folder)
    }
}
