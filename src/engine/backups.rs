use std::ffi::OsString;
use std::fs;
use std::io;
use std::io::{Read, Seek};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};

mod imports;

pub(super) use imports::own_key;
use imports::RegistryImport;

use super::data;
use super::encoding::decode_lossy;
use super::fsx;
use super::regbackup::Hive;
use super::regbackup::integrity;

pub(super) const MAX_FILE: u64 = 16 * 1024 * 1024;

pub(super) fn check_history(bytes: &[u8]) -> io::Result<()> {
    RegistryImport::parse(bytes).map(|_| ()).map_err(refusal)
}

fn plain_file(meta: &fs::Metadata) -> bool {
    meta.is_file() && !fsx::attrs_reparse(meta.file_attributes())
}

#[cfg(test)]
std::thread_local! {
    static READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn read_bounded(file: &mut fs::File) -> io::Result<Option<Vec<u8>>> {
    if file.metadata()?.len() > MAX_FILE { return Ok(None); }
    #[cfg(test)]
    READS.set(READS.get() + 1);
    let mut bytes = Vec::new();
    file.take(MAX_FILE + 1).read_to_end(&mut bytes)?;
    file.rewind()?;
    if bytes.len() as u64 > MAX_FILE { return Err(changed()); }
    Ok(Some(bytes))
}

#[derive(Clone, PartialEq, Eq)]
struct BackupRevision {
    revision: (fsx::FileIdentity, fsx::FileRevision),
    digest: blake3::Hash,
}

impl BackupRevision {
    fn inspect(mut file: &fs::File, bytes: Option<&[u8]>) -> io::Result<Self> {
        let revision = fsx::revision(file)?;
        if let Some(bytes) = bytes {
            if bytes.len() as u64 != file.metadata()?.len() { return Err(changed()); }
            return Ok(Self { revision, digest: blake3::hash(bytes) });
        }
        file.rewind()?;
        #[cfg(test)]
        READS.set(READS.get() + 1);
        let digest = blake3::Hasher::new().update_reader(&mut file)?.finalize();
        file.rewind()?;
        Ok(Self { revision, digest })
    }
}

#[derive(Clone, PartialEq, Eq)]
struct GroupSnapshot {
    root: fsx::FileIdentity,
    group: fsx::FileIdentity,
    files: std::collections::BTreeMap<OsString, BackupRevision>,
}

impl GroupSnapshot {
    fn new(root: &fsx::PinnedDir, dir: &fsx::PinnedDir) -> io::Result<Self> {
        Ok(Self { root: root.identity()?, group: dir.identity()?, files: Default::default() })
    }

    fn capture(root: &fsx::PinnedDir, dir: &fsx::PinnedDir) -> io::Result<Self> {
        Self::from_files(root, dir, backup_files(dir, Inventory::List)?)
    }

    fn from_files(root: &fsx::PinnedDir, dir: &fsx::PinnedDir, files: Vec<PathBuf>) -> io::Result<Self> {
        let mut snapshot = Self::new(root, dir)?;
        for path in files {
            let name = path.file_name().ok_or_else(changed)?;
            snapshot.files.insert(name.to_owned(), BackupRevision::inspect(&dir.read_file(name)?, None)?);
        }
        Ok(snapshot)
    }

    fn check_layout(&self, root: &fsx::PinnedDir, dir: &fsx::PinnedDir) -> io::Result<()> {
        if root.identity()? != self.root || dir.identity()? != self.group { return Err(changed()); }
        let files = backup_files(dir, Inventory::List)?;
        if !files.iter().filter_map(|p| p.file_name()).eq(self.files.keys().map(OsString::as_os_str)) {
            return Err(changed());
        }
        Ok(())
    }

    fn check(&self, root: &fsx::PinnedDir, dir: &fsx::PinnedDir) -> io::Result<()> {
        self.check_layout(root, dir)?;
        for name in self.files.keys() { self.check_file(name, &dir.read_file(name)?, None)?; }
        Ok(())
    }

    fn check_file(&self, name: &std::ffi::OsStr, file: &fs::File, bytes: Option<&[u8]>) -> io::Result<()> {
        if self.files.get(name) != Some(&BackupRevision::inspect(file, bytes)?) { return Err(changed()); }
        Ok(())
    }
}

fn changed() -> io::Error { io::Error::other("changed") }

#[derive(Clone, PartialEq, Eq)]
pub struct Backup {
    snapshot: GroupSnapshot,
    pub id: String,
    pub when: String,
    pub files: usize,
    pub keys: Vec<String>,
    pub restorable: bool,
}

#[cfg(test)]
impl Backup {
    pub(super) fn for_test(path: &Path, id: &str) -> io::Result<Self> {
        let root = fsx::PinnedDir::open(path)?;
        let snapshot = GroupSnapshot::capture(&root, &root.child(id.as_ref(), false)?)?;
        Ok(Self { files: snapshot.files.len(), snapshot, id: id.into(), when: pretty_when(id), keys: vec![], restorable: true })
    }
}

pub struct DeleteReport {
    pub removed: usize,
    pub failed: usize,
    pub needs_admin: bool,
}

pub(super) fn backup_order(id: &str) -> Option<(&str, u8)> {
    let (stamp, suffix) = super::sys::split_stamp(id)?;
    if suffix.is_empty() { return Some((stamp, 0)); }
    let digits = suffix.strip_prefix('-')?;
    if digits.len() > 2 || digits.starts_with('0') || !digits.bytes().all(|b| b.is_ascii_digit()) { return None; }
    Some((stamp, digits.parse().ok()?))
}

enum Saved {
    Registry,
    Task,
    Startup(Hive, OsString),
}

fn saved_kind(file: &Path) -> Option<Saved> {
    let name = file.file_name()?;
    for (prefix, hive) in [("startup-user-", Hive::User), ("startup-common-", Hive::Machine)] {
        if name.as_encoded_bytes().get(..prefix.len()).is_some_and(|start| start.eq_ignore_ascii_case(prefix.as_bytes())) {
            let leaf: Vec<_> = name.encode_wide().skip(prefix.len()).collect();
            if leaf.is_empty() { return None; }
            return Some(Saved::Startup(hive, OsString::from_wide(&leaf)));
        }
    }
    let lower = name.to_str()?.to_ascii_lowercase();
    if lower.ends_with(".reg") {
        Some(Saved::Registry)
    } else if lower.starts_with("task-") && lower.ends_with(".xml") && lower.len() > "task-.xml".len() {
        Some(Saved::Task)
    } else {
        None
    }
}

pub(super) fn registry_file(path: &Path) -> bool {
    matches!(saved_kind(path), Some(Saved::Registry))
}

pub(super) fn managed_file(path: &Path) -> bool {
    match saved_kind(path) {
        Some(Saved::Registry) => path.file_stem().and_then(|s| s.to_str()).is_some_and(|s| {
            s.len() >= 4 && (s.len() == 4 || !s.starts_with('0')) && s != "0000" && s.bytes().all(|b| b.is_ascii_digit())
        }),
        Some(_) => true,
        None => false,
    }
}

fn required_receipt(admin_only: bool, private_transfer: bool) -> Option<Hive> {
    if admin_only { Some(Hive::Machine) } else if private_transfer { None } else { Some(Hive::User) }
}

enum Payload {
    Registry(RegistryImport),
    Task(String),
    Startup(Hive, OsString),
}

impl Payload {
    fn admin_only(&self) -> bool {
        match self {
            Self::Registry(keys) => keys.admin_only(),
            Self::Task(_) => true,
            Self::Startup(hive, _) => matches!(hive, Hive::Machine),
        }
    }
}

#[derive(Default)]
pub(super) struct GroupValidator {
    registry_bytes: u64,
}

impl GroupValidator {
    fn inspect(&mut self, kind: Saved, path: &Path, held: &fs::File, bytes: Option<&[u8]>) -> io::Result<Payload> {
        match kind {
            Saved::Registry => {
                let bytes = bytes.ok_or_else(|| refusal("is too large"))?;
                let total = registry_total(self.registry_bytes, bytes.len() as u64)?;
                let keys = RegistryImport::parse(bytes).map_err(refusal)?;
                self.registry_bytes = total;
                Ok(Payload::Registry(keys))
            }
            Saved::Task => {
                let task = bytes.and_then(super::tasks::task_path)
                    .filter(|_| path.to_str().is_some()).ok_or_else(|| refusal(NO_TASK))?;
                Ok(Payload::Task(task))
            }
            Saved::Startup(hive, leaf) => {
                fsx::ensure_default_stream(held)?;
                Ok(Payload::Startup(hive, leaf))
            }
        }
    }

    fn authorize(&mut self, source: BackupSource<'_>, elevated: bool) -> io::Result<Payload> {
        let BackupSource { dir, path, kind, held, bytes } = source;
        if elevated {
            if !bytes.is_some_and(|raw| integrity::verify_in(dir, path, raw).unwrap_or(false)) {
                return Err(refusal(UNSEALED));
            }
        } else {
            let trusted = if dir.keeps_acls() {
                dir.private_to_user(held)
            } else {
                dir.plain_child(held).is_ok() && bytes.is_some_and(|raw| integrity::verify_user(dir, path, raw))
            };
            if !trusted { return Err(io::Error::other("untrusted")); }
        }
        let payload = self.inspect(kind, path, held, bytes)?;
        if !elevated && payload.admin_only() {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "needs administrator rights"));
        }
        Ok(payload)
    }

    pub(super) fn migration_file(&mut self, path: &Path, file: &mut fs::File, from: &fsx::PinnedDir, to: &fsx::PinnedDir) -> io::Result<Option<integrity::ReceiptMove>> {
        if !managed_file(path) { return Ok(None); }
        let kind = saved_kind(path).ok_or_else(changed)?;
        let private = from.private_to_user(file) && to.keeps_acls() && to.is_private();
        let bytes = read_bounded(file)?;
        let Ok(payload) = self.inspect(kind, to.path(), file, bytes.as_deref()) else { return Ok(None) };
        let required = required_receipt(payload.admin_only(), private);
        let Some(bytes) = bytes else {
            return Ok(required.is_none().then(integrity::ReceiptMove::default));
        };
        match integrity::ReceiptMove::prepare(path, &bytes, from, to, required) {
            Ok(transfer) => Ok(Some(transfer)),
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => Ok(None),
            Err(error) => Err(error),
        }
    }
}

struct BackupSource<'a> {
    dir: &'a fsx::PinnedDir,
    path: &'a Path,
    kind: Saved,
    held: &'a fs::File,
    bytes: Option<&'a [u8]>,
}

#[derive(Clone, Copy, PartialEq)]
enum Inventory {
    List,
    Checked,
    Retain,
}

fn backup_files(dir: &fsx::PinnedDir, mode: Inventory) -> io::Result<Vec<PathBuf>> {
    if mode != Inventory::List { dir.check_streams()?; }
    let mut files = Vec::new();
    for entry in fs::read_dir(dir.path())? {
        let entry = entry?;
        let path = entry.path();
        if saved_kind(&path).is_some() {
            if mode == Inventory::Retain && (!managed_file(&path) || !plain_file(&entry.metadata()?)) {
                return Ok(Vec::new());
            }
            files.push(path);
        } else if mode != Inventory::List {
            fsx::ensure_default_stream(&dir.read_file(&entry.file_name())?)?;
        }
    }
    files.sort();
    Ok(files)
}

pub(super) fn backup_names(dir: &fsx::PinnedDir) -> io::Result<Vec<OsString>> {
    backup_files(dir, Inventory::Checked)?.into_iter()
        .map(|path| path.file_name().map(OsString::from).ok_or_else(changed)).collect()
}

fn key_of(bytes: &[u8]) -> Option<String> {
    let text = decode_lossy(&bytes[..bytes.len().min(4096)]);
    let line = text.lines().map(str::trim).find(|l| l.starts_with('[') && l.ends_with(']'))?;
    Some(line[1..line.len() - 1].replace("HKEY_CURRENT_USER", "HKCU").replace("HKEY_LOCAL_MACHINE", "HKLM"))
}

fn pretty_when(id: &str) -> String {
    let Some((stamp, _)) = backup_order(id) else { return id.to_owned() };
    format!("{}-{}-{} {}:{}", &stamp[..4], &stamp[4..6], &stamp[6..8], &stamp[9..11], &stamp[11..13])
}

fn ids_in(root: &Path) -> io::Result<Vec<String>> {
    let mut ids = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let Ok(id) = entry.file_name().into_string() else { continue };
        if backup_order(&id).is_none() { continue; }
        let meta = entry.metadata()?;
        if !meta.is_dir() || fsx::attrs_reparse(meta.file_attributes()) { continue; }
        ids.push(id);
    }
    ids.sort_unstable_by(|a, b| backup_order(b).cmp(&backup_order(a)));
    Ok(ids)
}

fn preview(root: &fsx::PinnedDir, id: String, elevated: Option<bool>, receipts: bool) -> io::Result<Option<Backup>> {
    let dir = root.child(id.as_ref(), false)?;
    let files = backup_files(&dir, Inventory::List)?;
    if files.is_empty() { return Ok(None); }
    let mut snapshot = GroupSnapshot::new(root, &dir)?;
    let mut keys = Vec::new();
    let mut validator = GroupValidator::default();
    let mut restorable = elevated.is_some() && (elevated != Some(true) || receipts);
    let admin = elevated == Some(true);
    let needs_receipt = admin || !dir.keeps_acls();
    for (index, path) in files.iter().enumerate() {
        let name = path.file_name().ok_or_else(changed)?;
        let kind = saved_kind(path).ok_or_else(changed)?;
        let mut held = dir.read_file(name)?;
        let registry = matches!(kind, Saved::Registry);
        let bytes = if registry || (restorable && needs_receipt) { read_bounded(&mut held)? } else { None };
        let contents = bytes.as_deref();
        snapshot.files.insert(name.to_owned(), BackupRevision::inspect(&held, contents)?);
        if index < 3 {
            if registry {
                if let Some(key) = contents.and_then(key_of) { keys.push(key); }
            } else {
                keys.push(name.to_string_lossy().into_owned());
            }
        }
        if !restorable { continue; }
        let source = BackupSource { dir: &dir, path, kind, held: &held, bytes: contents };
        restorable = validator.authorize(source, admin).is_ok();
    }
    snapshot.check_layout(root, &dir)?;
    Ok(Some(Backup { snapshot, when: pretty_when(&id), restorable, id, files: files.len(), keys }))
}

fn inventory(root: &fsx::PinnedDir, partial: &mut bool) -> io::Result<Vec<Backup>> {
    let elevated = super::sys::elevation().ok();
    let receipts = elevated == Some(true) && integrity::has_records().unwrap_or(false);
    let mut backups = Vec::new();
    for id in ids_in(root.path())? {
        match preview(root, id, elevated, receipts) {
            Ok(Some(backup)) => backups.push(backup),
            Ok(None) => {}
            Err(_) => *partial = true,
        }
    }
    Ok(backups)
}

pub fn list() -> (Vec<Backup>, bool) {
    let root = match data::open_backups(&data::backup_root()) {
        Ok(root) => root,
        Err(error) => return (Vec::new(), error.kind() != io::ErrorKind::NotFound),
    };
    let mut partial = false;
    match inventory(&root, &mut partial) {
        Ok(backups) => (backups, partial),
        Err(_) => (Vec::new(), true),
    }
}

#[derive(Default)]
pub struct RestoreReport {
    pub restored: usize,
    pub failures: Vec<(String, io::Error)>,
    pub possibly_partial: bool,
    pub needs_restart: bool,
}

impl RestoreReport {
    fn record(&mut self, name: String, result: io::Result<()>, possibly_partial: bool) {
        match result {
            Ok(()) => self.restored += 1,
            Err(error) => {
                self.failures.push((name, error));
                self.possibly_partial |= possibly_partial;
            }
        }
    }
}

struct RestoreFile {
    name: OsString,
    kind: Saved,
    handle: fs::File,
}

pub struct BackupTarget {
    snapshot: GroupSnapshot,
    id: String,
    dir: fsx::PinnedDir,
    files: Option<Vec<RestoreFile>>,
}

impl BackupTarget {
    pub fn prepare(root: &Path, saved: Backup, for_delete: bool) -> io::Result<Self> {
        let Backup { snapshot, id, .. } = saved;
        if backup_order(&id).is_none() {
            return Err(io::Error::other("refused"));
        }
        let root = data::open_backups(root)?;
        let dir = if for_delete { root.deletable_child(id.as_ref()) } else { root.child(id.as_ref(), false) };
        let dir = dir.map_err(|error| if error.kind() == io::ErrorKind::NotFound { io::Error::other("gone") } else { error })?;
        let files = if for_delete {
            snapshot.check(&root, &dir)?;
            None
        } else {
            snapshot.check_layout(&root, &dir)?;
            let mut pinned = Vec::with_capacity(snapshot.files.len());
            for name in snapshot.files.keys() {
                let kind = saved_kind(Path::new(name)).ok_or_else(changed)?;
                let file = dir.read_file(name)?;
                snapshot.check_file(name, &file, None)?;
                pinned.push(RestoreFile { name: name.clone(), kind, handle: file });
            }
            Some(pinned)
        };
        Ok(Self { snapshot, id, dir, files })
    }

    pub fn when(&self) -> String {
        pretty_when(&self.id)
    }

    fn check(&self, current_root: &Path, for_delete: bool) -> io::Result<()> {
        if self.files.is_none() != for_delete {
            return Err(io::Error::other("refused"));
        }
        if self.dir.path().parent() != Some(current_root) { return Err(changed()); }
        self.snapshot.check(&data::open_backups(current_root)?, &self.dir)
    }

    pub fn restore(self, current_root: &Path) -> io::Result<RestoreReport> {
        self.check(current_root, false)?;
        restore_pinned(&self.dir, &self.id, self.files.ok_or_else(|| io::Error::other("refused"))?)
    }

    pub fn delete(self, current_root: &Path) -> io::Result<()> {
        if self.files.is_some() || self.dir.path().parent() != Some(current_root) { return Err(changed()); }
        delete_pinned(&data::open_backups(current_root)?, self.dir, &self.id, &self.snapshot)
    }
}

enum PreparedAction {
    Task { file: PathBuf, task: String, held: fs::File },
    Startup { destination: fsx::PinnedDir, leaf: OsString, held: fs::File },
}

struct PreparedCopy {
    label: String,
    action: PreparedAction,
}

#[derive(Default)]
struct RestorePlan {
    imports: Vec<(String, RegistryImport)>,
    copies: Vec<PreparedCopy>,
}

impl RestorePlan {
    fn stage(&mut self, label: String, payload: Payload, file: PathBuf, held: fs::File) -> io::Result<()> {
        let action = match payload {
            Payload::Registry(keys) => {
                if keys.replaces_current()? { return Err(io::Error::other("regexists")); }
                self.imports.push((label, keys));
                return Ok(());
            }
            Payload::Task(task) => {
                super::tasks::check_restore(&file, &task)?;
                PreparedAction::Task { file, task, held }
            }
            Payload::Startup(hive, leaf) => {
                let folder = super::startup::folder_of(hive)
                    .filter(|folder| fsx::local_drive_path(&folder.to_string_lossy()))
                    .ok_or_else(|| io::Error::other("nofolder"))?;
                let destination = fsx::PinnedDir::open(&folder)?;
                if destination.has_plain_entry(&leaf)? {
                    return Err(io::Error::new(io::ErrorKind::AlreadyExists, "exists"));
                }
                PreparedAction::Startup { destination, leaf, held }
            }
        };
        self.copies.push(PreparedCopy { label, action });
        Ok(())
    }

    fn prepare(dir: &fsx::PinnedDir, id: &str, files: Vec<RestoreFile>, elevated: bool) -> io::Result<Self> {
        if files.is_empty() { return Err(io::Error::other("norestore")); }
        let mut plan = Self::default();
        let mut validator = GroupValidator::default();
        for RestoreFile { name, kind, mut handle } in files {
            let path = dir.path().join(&name);
            let bytes = if elevated || !dir.keeps_acls() || matches!(kind, Saved::Registry) {
                read_bounded(&mut handle)?
            } else { None };
            let source = BackupSource { dir, path: &path, kind, held: &handle, bytes: bytes.as_deref() };
            validator.authorize(source, elevated)
                .and_then(|payload| plan.stage(name.to_string_lossy().into_owned(), payload, path, handle))
                .inspect_err(|error| data::log(&format!("restore {} refused: {} {}", id, name.to_string_lossy(), error)))?;
        }
        Ok(plan)
    }
}

fn restore_pinned(pinned: &fsx::PinnedDir, id: &str, files: Vec<RestoreFile>) -> io::Result<RestoreReport> {
    let RestorePlan { imports, copies } = RestorePlan::prepare(pinned, id, files, super::sys::elevation()?)?;
    let total = imports.len() + copies.len();
    let mut report = RestoreReport::default();
    for (name, keys) in imports {
        let service = keys.restores_service();
        let (result, partial) = keys.apply();
        report.needs_restart |= service && result.is_ok();
        if let Err(error) = &result {
            data::log(&format!("restore {} failed: {} {}", id, name, error));
        }
        report.record(name, result, partial);
    }
    restore_copies(id, copies, &mut report);
    data::log(&format!("restore {} {} of {}", id, report.restored, total));
    Ok(report)
}

const UNSEALED: &str = "has changed or has no trusted integrity record; privileged restore requires a backup created by Wisping as administrator";
const NO_TASK: &str = "does not name a scheduled task Wisping can restore";
const MAX_RESTORE: u64 = 128 * 1024 * 1024;

pub(super) fn registry_total(used: u64, next: u64) -> io::Result<u64> {
    if next > MAX_FILE { return Err(io::Error::other("backup is too large")); }
    let total = used.saturating_add(next);
    if total > MAX_RESTORE { return Err(io::Error::other("toobig")); }
    Ok(total)
}

fn refusal(why: &str) -> io::Error {
    io::Error::other(match why {
        UNSEALED => "unsealed",
        NO_TASK => "notask",
        "could not be read" | "could not be read safely" => "unreadable",
        _ => "damaged",
    })
}

fn restore_copies(id: &str, copies: Vec<PreparedCopy>, report: &mut RestoreReport) {
    for PreparedCopy { label, action } in copies {
        let result = match action {
            PreparedAction::Task { file, task, held: _held } => super::tasks::restore(&file, &task),
            PreparedAction::Startup { destination, leaf, mut held } => {
                destination.restore_file(&leaf, &mut held).map_err(|error| {
                    if error.kind() == io::ErrorKind::AlreadyExists { io::Error::new(io::ErrorKind::AlreadyExists, "exists") } else { error }
                }).map(|()| {
                    super::startup::invalidate_cache();
                })
            }
        };
        if let Err(error) = &result {
            data::log(&format!("restore {} failed: {} {}", id, label, error));
        }
        let possibly_partial = result.as_ref().is_err_and(|error| error.kind() != io::ErrorKind::AlreadyExists);
        report.record(label, result, possibly_partial);
    }
}

enum RemovalFile {
    Held(fs::File),
    Linked(OsString, fsx::FileIdentity),
}

fn open_for_removal(
    dir: &fsx::PinnedDir, name: &std::ffi::OsStr, check_receipts: bool, collect_receipts: bool, expected: &GroupSnapshot,
) -> io::Result<(fs::File, Option<String>)> {
    let path = dir.path().join(name);
    if !managed_file(&path) { return Err(io::Error::other("undeletable")); }
    let mut file = dir.open_removable_file(name, true)?;
    fsx::ensure_default_stream(&file)?;
    let needs_admin = || io::Error::new(io::ErrorKind::PermissionDenied, "needs administrator rights");
    let bytes = if check_receipts || collect_receipts {
        read_bounded(&mut file).map_err(|error| if check_receipts { needs_admin() } else { error })?
    } else { None };
    expected.check_file(name, &file, bytes.as_deref())?;
    if check_receipts && match &bytes {
        Some(bytes) => integrity::verify_in(dir, &path, bytes)?,
        None => matches!(saved_kind(&path), Some(Saved::Registry)),
    } {
        return Err(needs_admin());
    }
    let receipt = bytes.filter(|_| collect_receipts).map(|bytes| integrity::copy_receipt(dir, &path, &bytes)).transpose()?;
    Ok((file, receipt))
}

fn remove_one(dir: fsx::PinnedDir, check_receipts: bool, expected: &GroupSnapshot, removed: &mut Vec<String>) -> io::Result<()> {
    if dir.identity()? != expected.group { return Err(changed()); }
    let targets = backup_names(&dir)?.into_iter().map(|name| {
        let (file, receipt) = open_for_removal(&dir, &name, check_receipts, true, expected)?;
        let target = match fsx::linked_file_identity(&file)? {
            Some(identity) => RemovalFile::Linked(name, identity),
            None => RemovalFile::Held(file),
        };
        Ok((target, receipt))
    }).collect::<io::Result<Vec<_>>>()?;
    if targets.len() != expected.files.len() { return Err(changed()); }
    for (target, receipt) in targets {
        let file = match target {
            RemovalFile::Held(file) => file,
            RemovalFile::Linked(name, identity) => {
                let (file, _) = open_for_removal(&dir, &name, check_receipts, false, expected)?;
                if fsx::file_identity(&file)? != identity {
                    return Err(io::Error::other("changed"));
                }
                file
            }
        };
        fsx::remove_open_file(file)?;
        if let Some(receipt) = receipt { removed.push(receipt); }
    }
    if fs::read_dir(dir.path())?.next().transpose()?.is_none() {
        dir.remove()?;
    } else if !backup_names(&dir)?.is_empty() {
        return Err(changed());
    }
    Ok(())
}

fn delete_pinned(root: &fsx::PinnedDir, dir: fsx::PinnedDir, id: &str, expected: &GroupSnapshot) -> io::Result<()> {
    expected.check_layout(root, &dir)?;
    let admin = super::sys::is_admin();
    let check_receipts = !admin && integrity::has_records()?;
    let mut receipts = Vec::new();
    let result = remove_one(dir, check_receipts, expected, &mut receipts);
    integrity::forget_copies(id, &receipts, admin);
    result.map_err(|error| {
        if error.kind() == io::ErrorKind::PermissionDenied || error.to_string() == "changed" {
            error
        } else {
            io::Error::other("undeletable")
        }
    })?;
    data::log(&format!("backup deleted {}", id));
    Ok(())
}

pub struct DeleteBatch {
    path: PathBuf,
    targets: Vec<BackupTarget>,
}

impl DeleteBatch {
    pub fn prepare(path: PathBuf, saved: Vec<Backup>) -> io::Result<Self> {
        let targets = saved.into_iter().map(|backup| BackupTarget::prepare(&path, backup, true)).collect::<io::Result<_>>()?;
        Ok(Self { path, targets })
    }

    pub fn count(&self) -> usize {
        self.targets.len()
    }

    pub fn remove(self, current_root: &Path) -> io::Result<DeleteReport> {
        if self.path != current_root {
            return Err(io::Error::other("changed"));
        }
        for target in &self.targets { target.check(current_root, true)?; }
        let mut report = DeleteReport { removed: 0, failed: 0, needs_admin: false };
        for target in self.targets {
            match target.delete(current_root) {
                Ok(()) => report.removed += 1,
                Err(error) => {
                    report.failed += 1;
                    report.needs_admin |= error.kind() == io::ErrorKind::PermissionDenied;
                }
            }
        }
        Ok(report)
    }
}

const KEEP: usize = 100;

fn validate_current(dir: &fsx::PinnedDir) -> io::Result<()> {
    if backup_files(dir, Inventory::Retain)?.is_empty() {
        return Err(io::Error::other("backup missing from inventory"));
    }
    Ok(())
}

fn history_only(root: &fsx::PinnedDir, id: &str) -> bool {
    let read = || -> io::Result<bool> {
        let dir = root.child(id.as_ref(), false)?;
        let files = backup_files(&dir, Inventory::Retain)?;
        for path in &files {
            if !registry_file(path) { return Ok(false); }
            let mut head = Vec::new();
            dir.read_file(path.file_name().ok_or_else(changed)?)?.take(4096).read_to_end(&mut head)?;
            let history = key_of(&head).is_some_and(|key| key.strip_prefix("HKCU\\").is_some_and(super::cleaner::history_key));
            if !history { return Ok(false); }
        }
        Ok(!files.is_empty())
    };
    read().unwrap_or(false)
}

fn expendable(root: &fsx::PinnedDir, groups: Vec<String>, excess: usize) -> Vec<String> {
    if excess == 0 { return Vec::new(); }
    let created = data::created_groups();
    let ranks: Vec<u8> = groups.iter().map(|id| if created.contains(id) { 2 } else { u8::from(!history_only(root, id)) }).collect();
    let mut chosen: Vec<usize> = (0..groups.len()).rev().collect();
    chosen.sort_by_key(|&i| ranks[i]);
    chosen.truncate(excess);
    chosen.sort_unstable();
    chosen.into_iter().map(|i| groups[i].clone()).collect()
}

fn prune_old(root: &fsx::PinnedDir, current: &str, mut delete: impl FnMut(String, GroupSnapshot) -> io::Result<()>) -> io::Result<()> {
    let ids = ids_in(root.path())?;
    if !ids.iter().any(|id| id == current) { return Err(changed()); }
    let mut failure = None;
    let mut groups = Vec::new();
    for id in ids.into_iter().filter(|id| id != current) {
        match root.child(id.as_ref(), false).and_then(|dir| backup_files(&dir, Inventory::Retain)) {
            Ok(files) if files.is_empty() => {}
            Ok(_) => groups.push(id),
            Err(error) => { failure.get_or_insert(error); }
        }
    }
    let excess = groups.len().saturating_sub(KEEP - 1);
    for id in expendable(root, groups, excess) {
        let result = (|| {
            let dir = root.child(id.as_ref(), false)?;
            let files = backup_files(&dir, Inventory::Retain)?;
            if files.is_empty() { return Err(changed()); }
            let snapshot = GroupSnapshot::from_files(root, &dir, files)?;
            snapshot.check_layout(root, &dir)?;
            drop(dir);
            delete(id, snapshot)
        })();
        if let Err(error) = result { failure.get_or_insert(error); }
    }
    failure.map_or(Ok(()), Err)
}

pub(super) fn finish(guard: &fsx::DirectoryCleanup, discard: bool) -> io::Result<bool> {
    let (root, dir) = guard.reopen()?;
    let id = dir.path().file_name().and_then(|s| s.to_str()).ok_or_else(|| io::Error::other("refused"))?.to_owned();
    if backup_order(&id).is_none() { return Err(io::Error::other("refused")); }
    if fs::read_dir(dir.path())?.next().transpose()?.is_none() {
        dir.remove()?;
        return Ok(false);
    }
    if discard {
        let snapshot = GroupSnapshot::capture(&root, &dir)?;
        return delete_pinned(&root, dir, &id, &snapshot).map(|()| false);
    }
    validate_current(&dir)?;
    data::report_cleanup(data::Cleanup::Retention, prune_old(&root, &id, |old, snapshot| {
        delete_pinned(&root, root.deletable_child(old.as_ref())?, &old, &snapshot)
    }));
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::{Backup, BackupTarget, DeleteBatch, KEEP, data, fs, io};

    fn expired(root: &super::fsx::PinnedDir, current: &str) -> io::Result<Vec<(String, super::GroupSnapshot)>> {
        super::validate_current(&root.child(current.as_ref(), false)?)?;
        let mut excess = Vec::new();
        super::prune_old(root, current, |id, snapshot| {
            excess.push((id, snapshot));
            Ok(())
        })?;
        Ok(excess)
    }

    #[test]
    fn preview_and_confirmation_reject_replaced_groups_and_changed_files() -> io::Result<()> {
        let folder = std::env::current_exe()?.with_file_name(format!("preview-test-{}", std::process::id()));
        let root = folder.join("backup");
        let id = "20261218-120000";
        let group = root.join(id);
        fs::create_dir(&folder)?;
        fs::create_dir(&root)?;
        fs::create_dir(&group)?;
        let first = group.join("startup-user-one.lnk");
        let extra = group.join("startup-user-two.lnk");
        fs::write(&first, b"before")?;
        data::with_test_root(&folder, || {
            let old = Backup::for_test(&root, id)?;
            fs::rename(&group, folder.join("old"))?;
            fs::create_dir(&group)?;
            fs::write(&first, b"before")?;
            assert!(BackupTarget::prepare(&root, old.clone(), false).is_err());
            assert!(BackupTarget::prepare(&root, old, true).is_err());
            let saved = Backup::for_test(&root, id)?;
            let target = BackupTarget::prepare(&root, saved.clone(), false)?;
            target.check(&root, false)?;
            fs::write(&extra, b"extra")?;
            assert!(target.check(&root, false).is_err());
            drop(target);
            fs::remove_file(&extra)?;
            let batch = DeleteBatch::prepare(root.clone(), vec![saved.clone()])?;
            fs::write(&extra, b"extra")?;
            assert!(batch.remove(&root).is_err());
            assert_eq!(fs::read(&extra)?, b"extra");
            fs::remove_file(&extra)?;
            let target = BackupTarget::prepare(&root, saved, true)?;
            target.check(&root, true)?;
            fs::write(&first, b"changed")?;
            assert!(target.delete(&root).is_err());
            assert_eq!(fs::read(&first)?, b"changed");
            let saved = Backup::for_test(&root, id)?;
            fs::rename(&root, folder.join("old-root"))?;
            fs::create_dir(&root)?;
            fs::rename(folder.join("old-root").join(id), &group)?;
            assert!(BackupTarget::prepare(&root, saved, true).is_err());
            Ok(())
        })?;
        fs::remove_file(first)?;
        fs::remove_file(folder.join("old/startup-user-one.lnk"))?;
        for path in [group, root, folder.join("old-root"), folder.join("old"), folder] { fs::remove_dir(path)?; }
        Ok(())
    }

    #[test]
    fn same_size_same_time_edit_is_detected_before_removal() -> io::Result<()> {
        let root = std::env::current_exe()?.with_file_name(format!("revision-test-{}", std::process::id()));
        let id = "20261218-120001";
        let path = root.join(id).join("startup-user-item.lnk");
        fs::create_dir(&root)?;
        fs::create_dir(root.join(id))?;
        fs::write(&path, b"first")?;
        let timestamp = fs::metadata(&path)?.modified()?;
        let saved = Backup::for_test(&root, id)?;
        fs::write(&path, b"other")?;
        fs::OpenOptions::new().write(true).open(&path)?.set_modified(timestamp)?;
        let changed = Backup::for_test(&root, id)?;
        let file = std::ffi::OsStr::new("startup-user-item.lnk");
        assert!(saved.snapshot.files.get(file).unwrap().revision == changed.snapshot.files.get(file).unwrap().revision);
        let pinned = super::fsx::PinnedDir::open(&root)?;
        let group = || pinned.deletable_child(id.as_ref());
        let mut removed = Vec::new();
        assert!(super::remove_one(group()?, false, &saved.snapshot, &mut removed).is_err());
        assert!(removed.is_empty());
        assert_eq!(fs::read(&path)?, b"other");
        super::READS.set(0);
        super::remove_one(group()?, false, &changed.snapshot, &mut removed)?;
        assert_eq!(removed.len(), 1);
        assert_eq!(super::READS.get(), 1);
        drop(pinned);
        fs::remove_dir(root)
    }

    #[test]
    fn group_validation_enforces_the_registry_budget_and_ignores_startup_extensions() -> io::Result<()> {
        let (limit, mut validator) = (super::MAX_RESTORE, super::GroupValidator::default());
        let dir = std::env::current_exe()?.with_file_name(format!("budget-{}", std::process::id()));
        let root = super::fsx::PinnedDir::create_private(&dir)?;
        let source = root.private_child("source".as_ref())?;
        let destination = root.private_child("destination".as_ref())?;
        let bytes = b"Windows Registry Editor Version 5.00\r\n[HKEY_CURRENT_USER\\Software\\Classes\\WispingTest]\r\n";
        let path = source.path().join("0001.reg");
        fs::write(&path, bytes)?;
        let mut file = source.migration_source("0001.reg".as_ref())?;
        validator.registry_bytes = limit - bytes.len() as u64;
        let kind = super::saved_kind(&path).unwrap();
        assert!(validator.inspect(kind, &path, &file, Some(bytes)).is_ok());
        assert_eq!(validator.registry_bytes, limit);
        assert!(validator.migration_file(&path, &mut file, &source, &destination)?.is_none());
        assert_eq!(validator.registry_bytes, limit);
        let startup = source.path().join("startup-user-example.reg");
        assert!(!super::registry_file(&startup));
        assert!(super::registry_file(&path));
        let kind = super::saved_kind(&startup).unwrap();
        assert!(matches!(validator.inspect(kind, &startup, &file, None)?, super::Payload::Startup(_, _)));
        assert_eq!(validator.registry_bytes, limit);
        drop((file, source, destination, root));
        fs::remove_file(path)?;
        fs::remove_dir(dir.join("source"))?;
        fs::remove_dir(dir.join("destination"))?;
        fs::remove_dir(dir)
    }

    #[test]
    fn moving_backups_requires_the_destination_restore_proof() {
        let transferable = |admin, private, user: bool, machine: bool| match super::required_receipt(admin, private) {
            Some(super::Hive::Machine) => machine,
            Some(super::Hive::User) => user,
            None => true,
        };
        assert!(transferable(false, true, false, false));
        assert!(!transferable(false, false, false, false));
        assert!(!transferable(false, false, false, true));
        assert!(transferable(false, false, true, false));
        assert!(!transferable(true, true, true, false));
        assert!(transferable(true, false, false, true));
    }

    #[test]
    fn preview_and_restore_preparation_read_each_file_once() -> io::Result<()> {
        let folder = std::env::current_exe()?.with_file_name(format!("preview-reads-{}", std::process::id()));
        let root = folder.join("backup");
        let group = root.join("20261218-120000");
        let file = group.join("0001.reg");
        super::fsx::PinnedDir::create_private(&group)?;
        fs::write(&file, b"Windows Registry Editor Version 5.00\r\n\r\n[HKEY_CURRENT_USER\\Software\\Classes\\WispingTest]\r\n\"Example\"=\"value\"\r\n")?;
        data::with_test_root(&folder, || {
            super::READS.set(0);
            let (mut saved, partial) = super::list();
            assert!(!partial);
            let backup = saved.pop().unwrap();
            assert_eq!(backup.keys, ["HKCU\\Software\\Classes\\WispingTest"]);
            let preview = super::READS.replace(0);
            let target = BackupTarget::prepare(&root, backup, false)?;
            let prepare = super::READS.replace(0);
            target.check(&root, false)?;
            let confirm = super::READS.replace(0);
            assert_eq!((preview, prepare, confirm), (1, 1, 1));
            Ok(())
        })?;
        fs::remove_file(file)?;
        for dir in [group, root, folder] { fs::remove_dir(dir)?; }
        Ok(())
    }

    #[test]
    fn verified_registry_backup_stays_locked_through_finalization() -> io::Result<()> {
        use super::fsx::PinnedDir;
        let folder = std::env::temp_dir().join(format!("registry-backup-test-{}", std::process::id()));
        fs::create_dir(&folder)?;
        let root = PinnedDir::open(&folder)?;
        let id = "20261221-120000";
        let path = folder.join(id).join("0001.reg");
        fs::create_dir(folder.join(id))?;
        let dir = root.child(id.as_ref(), false)?;
        let bytes = b"registry backup";
        let damaged = dir.pending_file("0001.reg".as_ref(), |file| {
            file.set_len(bytes.len() as u64 + 1)?;
            PinnedDir::write_verified(file, bytes)
        });
        assert!(damaged.is_err() && !path.exists());
        let mut held = dir.pending_file("0001.reg".as_ref(), |file| PinnedDir::write_verified(file, bytes))?;
        held.commit();
        let guard = dir.migration_directory()?;
        drop(dir);
        assert!(super::finish(&guard, false)?);
        assert!(fs::OpenOptions::new().write(true).open(&path).is_err());
        assert!(fs::remove_file(&path).is_err());
        drop(held);
        assert_eq!(fs::read(&path)?, bytes);
        drop(guard);
        drop(root);
        fs::remove_file(path)?;
        fs::remove_dir(folder.join(id))?;
        fs::remove_dir(folder)
    }

    #[test]
    fn retention_drops_history_copies_before_other_backups() -> io::Result<()> {
        let folder = std::env::current_exe()?.with_file_name(format!("history-retention-{}", std::process::id()));
        fs::create_dir(&folder)?;
        let root = super::fsx::PinnedDir::open(&folder)?;
        let history = "Windows Registry Editor Version 5.00\r\n\r\n[HKEY_CURRENT_USER\\software\\microsoft\\windows\\currentversion\\explorer\\runmru]\r\n\"a\"=\"b\"\r\n";
        let fix = "Windows Registry Editor Version 5.00\r\n\r\n[HKEY_CURRENT_USER\\Software\\Classes\\WispingTest]\r\n\"a\"=\"b\"\r\n";
        let ids: Vec<_> = (0..KEEP + 2).map(|i| format!("20261218-12{:02}{:02}", i / 60, i % 60)).collect();
        for (index, id) in ids.iter().enumerate() {
            fs::create_dir(folder.join(id))?;
            fs::write(folder.join(id).join("0001.reg"), if [5, 50, 90].contains(&index) { history } else { fix })?;
        }
        fs::write(folder.join(&ids[5]).join("0002.reg"), fix)?;
        let current = ids.last().unwrap();
        let removed: Vec<_> = expired(&root, current)?.into_iter().map(|(id, _)| id).collect();
        assert_eq!(removed, [ids[90].clone(), ids[50].clone()]);
        for index in [50, 90] { fs::write(folder.join(&ids[index]).join("0001.reg"), fix)?; }
        let removed: Vec<_> = expired(&root, current)?.into_iter().map(|(id, _)| id).collect();
        assert_eq!(removed, [ids[1].clone(), ids[0].clone()]);
        drop(root);
        fs::remove_dir_all(folder)
    }

    #[test]
    fn a_full_store_keeps_every_backup_of_the_current_run() -> io::Result<()> {
        let folder = std::env::current_exe()?.with_file_name(format!("full-store-{}", std::process::id()));
        super::fsx::PinnedDir::create_private(&folder)?;
        let text = |key: &str| format!("Windows Registry Editor Version 5.00\r\n\r\n[HKEY_CURRENT_USER\\{key}]\r\n\"a\"=\"b\"\r\n");
        let history = text("software\\microsoft\\windows\\currentversion\\explorer\\runmru");
        let _serial = data::TEST_CLEANUP.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        data::with_test_root(&folder, || {
            data::take_cleanup_error();
            let store = folder.join("backup");
            super::fsx::PinnedDir::create_private(&store)?;
            for i in 0..KEEP {
                let group = store.join(format!("20251218-12{:02}{:02}", i / 60, i % 60));
                super::fsx::PinnedDir::create_private(&group)?;
                fs::write(group.join("0001.reg"), if i == KEEP - 1 { history.clone() } else { text("Software\\Classes\\WispingTest") })?;
            }
            let mut saved = Vec::new();
            for _ in 0..4 {
                let (path, status) = data::with_backup(|dir| {
                    fs::write(dir.join("0001.reg"), &history)?;
                    Ok(dir.to_path_buf())
                })?;
                assert!(status == data::BackupStatus::Saved);
                saved.push(path);
            }
            assert!(data::take_cleanup_error().is_none());
            assert!(saved.iter().all(|path| path.join("0001.reg").is_file()));
            saved.sort();
            saved.dedup();
            assert_eq!((saved.len(), fs::read_dir(&store)?.count()), (4, KEEP));
            assert!(!store.join(format!("20251218-12{:02}{:02}", (KEEP - 1) / 60, (KEEP - 1) % 60)).exists());
            assert!(!store.join("20251218-120002").exists() && store.join("20251218-120003").exists());
            Ok(())
        })?;
        fs::remove_dir_all(folder)
    }

    #[test]
    fn parallel_backups_are_all_saved_without_false_warnings() -> io::Result<()> {
        let folder = std::env::current_exe()?.with_file_name(format!("parallel-backups-{}", std::process::id()));
        super::fsx::PinnedDir::create_private(&folder)?;
        let _serial = data::TEST_CLEANUP.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        data::with_test_root(&folder, || {
            data::take_cleanup_error();
            let saved: usize = std::thread::scope(|scope| {
                let workers: Vec<_> = (0..4).map(|_| scope.spawn(|| (0..8).filter(|_| {
                    data::with_backup(|dir| fs::write(dir.join("startup-user-test.lnk"), b"entry"))
                        .is_ok_and(|(_, status)| status == data::BackupStatus::Saved)
                }).count())).collect();
                workers.into_iter().map(|worker| worker.join().unwrap()).sum()
            });
            assert_eq!(saved, 32);
            assert!(data::take_cleanup_error().is_none());
            assert_eq!(fs::read_dir(folder.join("backup"))?.count(), 32);
            Ok(())
        })?;
        fs::remove_dir_all(folder)
    }

    #[test]
    fn retention_requires_a_recognized_current_backup() -> io::Result<()> {
        let folder = std::env::current_exe()?.with_file_name(format!("retention-{}", std::process::id()));
        fs::create_dir(&folder)?;
        let root = super::fsx::PinnedDir::open(&folder)?;
        let current = "20261218-110000";
        let name = "startup-user-test.lnk";
        let ids: Vec<_> = (0..=KEEP).map(|i| format!("20261218-12{:02}{:02}", i / 60, i % 60)).collect();
        for id in &ids {
            fs::create_dir(folder.join(id))?;
            fs::write(folder.join(id).join(name), b"entry")?;
        }
        assert!(expired(&root, current).is_err());
        fs::create_dir(folder.join(current))?;
        assert!(expired(&root, current).is_err());
        fs::write(folder.join(current).join(name), b"current")?;
        super::READS.set(0);
        let excess = expired(&root, current)?;
        assert_eq!(super::READS.get(), 2);
        assert_eq!(excess.iter().map(|(id, _)| id).collect::<Vec<_>>(), [&ids[1], &ids[0]]);
        drop(root);
        let replaced = folder.join(&ids[0]);
        fs::rename(&replaced, folder.join("old"))?;
        fs::create_dir(&replaced)?;
        fs::write(replaced.join(name), b"entry")?;
        fs::write(folder.join(&ids[1]).join(name), b"other")?;
        let root = super::fsx::PinnedDir::open(&folder)?;
        for (id, expected) in excess {
            assert!(super::remove_one(root.deletable_child(id.as_ref())?, false, &expected, &mut Vec::new()).is_err());
        }
        assert_eq!(fs::read(replaced.join(name))?, b"entry");
        assert_eq!(fs::read(folder.join(&ids[1]).join(name))?, b"other");
        fs::write(replaced.join("desktop.ini"), b"personal")?;
        let mut mixed = expired(&root, current)?;
        assert_eq!(mixed.len(), 2);
        let (id, snapshot) = mixed.pop().unwrap();
        fs::write(replaced.join("other.reg"), b"private")?;
        assert_eq!(expired(&root, current)?.len(), 1);
        assert!(super::remove_one(root.deletable_child(id.as_ref())?, false, &snapshot, &mut Vec::new()).is_err());
        fs::remove_file(replaced.join("other.reg"))?;
        use std::os::windows::fs::OpenOptionsExt;
        let held = fs::OpenOptions::new().read(true).share_mode(0).open(folder.join(&ids[1]).join(name))?;
        let mut candidates = Vec::new();
        assert!(super::prune_old(&root, current, |id, _| { candidates.push(id); Ok(()) }).is_err());
        assert_eq!(candidates, std::slice::from_ref(&id));
        let other = fs::OpenOptions::new().read(true).share_mode(0).open(replaced.join(name))?;
        {
            let _serial = data::TEST_CLEANUP.lock().unwrap();
            let guard = root.child(current.as_ref(), false)?.migration_directory()?;
            assert!(super::finish(&guard, false)?);
            assert!(matches!(data::take_cleanup_error(), Some((data::Cleanup::Retention, _))));
            assert_eq!(fs::read(folder.join(current).join(name))?, b"current");
        }
        drop(other);
        drop(held);
        let mut attempts = 0;
        assert!(super::prune_old(&root, current, |_, _| {
            attempts += 1;
            Err(io::Error::other("delete failed"))
        }).is_err());
        assert_eq!(attempts, 2);
        super::remove_one(root.deletable_child(id.as_ref())?, false, &snapshot, &mut Vec::new())?;
        assert!(!replaced.join(name).exists());
        assert_eq!(fs::read(replaced.join("desktop.ini"))?, b"personal");
        fs::remove_file(replaced.join("desktop.ini"))?;
        fs::write(replaced.join(name), b"entry")?;
        drop(root);
        for id in ids.iter().map(String::as_str).chain([current, "old"]) {
            fs::remove_file(folder.join(id).join(name))?;
            fs::remove_dir(folder.join(id))?;
        }
        fs::remove_dir(folder)
    }
}
