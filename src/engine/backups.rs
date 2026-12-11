use std::ffi::OsString;
use std::fs;
use std::io;
use std::io::{Read, Seek, SeekFrom};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};

use windows::Win32::System::Registry::{HKEY, REG_VALUE_TYPE, RegSetValueExW};
use windows::core::PCWSTR;
use winreg::{RegKey, RegValue};
use winreg::enums::{KEY_READ, KEY_WRITE, KEY_WOW64_64KEY};

use super::data;
use super::fsx;
use super::regbackup::Hive;
use super::regbackup::integrity;
use super::registry;
use super::tasks::decode;

const HEADER: &str = "Windows Registry Editor Version 5.00";
pub(super) const MAX_FILE: u64 = 16 * 1024 * 1024;
const CHILD_ONLY: [&str; 3] = [
    "HKEY_CURRENT_USER\\Software\\Classes",
    "HKEY_LOCAL_MACHINE\\SOFTWARE\\Classes",
    "HKEY_LOCAL_MACHINE\\SYSTEM\\CurrentControlSet\\Services",
];

const OWN_KEYS: [&str; 26] = [
    "HKEY_LOCAL_MACHINE\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\SharedDLLs",
    "HKEY_LOCAL_MACHINE\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\App Paths",
    "HKEY_LOCAL_MACHINE\\SOFTWARE\\WOW6432Node\\Microsoft\\Windows\\CurrentVersion\\App Paths",
    "HKEY_CURRENT_USER\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\App Paths",
    "HKEY_LOCAL_MACHINE\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\RunOnce",
    "HKEY_LOCAL_MACHINE\\SOFTWARE\\WOW6432Node\\Microsoft\\Windows\\CurrentVersion\\RunOnce",
    "HKEY_CURRENT_USER\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\RunOnce",
    "HKEY_LOCAL_MACHINE\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Policies\\Explorer\\Run",
    "HKEY_CURRENT_USER\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Policies\\Explorer\\Run",
    "HKEY_LOCAL_MACHINE\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Uninstall",
    "HKEY_LOCAL_MACHINE\\SOFTWARE\\WOW6432Node\\Microsoft\\Windows\\CurrentVersion\\Uninstall",
    "HKEY_CURRENT_USER\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Uninstall",
    "HKEY_LOCAL_MACHINE\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Run",
    "HKEY_LOCAL_MACHINE\\SOFTWARE\\WOW6432Node\\Microsoft\\Windows\\CurrentVersion\\Run",
    "HKEY_CURRENT_USER\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Run",
    "HKEY_LOCAL_MACHINE\\SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\\Windows",
    "HKEY_CURRENT_USER\\SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\\Windows",
    "HKEY_CURRENT_USER\\Software\\Classes",
    "HKEY_LOCAL_MACHINE\\SOFTWARE\\Classes",
    "HKEY_LOCAL_MACHINE\\SYSTEM\\CurrentControlSet\\Services",
    "HKEY_CURRENT_USER\\Software\\Microsoft\\Windows\\CurrentVersion\\Notifications\\Settings",
    "HKEY_CURRENT_USER\\Control Panel\\NotifyIconSettings",
    "HKEY_LOCAL_MACHINE\\SOFTWARE\\Policies\\Microsoft\\Windows\\Device Metadata",
    "HKEY_LOCAL_MACHINE\\SOFTWARE\\Policies\\Microsoft\\Windows\\DataCollection",
    "HKEY_LOCAL_MACHINE\\SOFTWARE\\Policies\\Microsoft\\Windows\\Windows Error Reporting",
    "HKEY_LOCAL_MACHINE\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Device Metadata",
];

fn own_key(key: &str) -> bool {
    let b = key.as_bytes();
    OWN_KEYS.iter().any(|&p| {
        let pb = p.as_bytes();
        let within = b.len() > pb.len() && b[pb.len()] == b'\\' && b[..pb.len()].eq_ignore_ascii_case(pb);
        within || (b.eq_ignore_ascii_case(pb) && !CHILD_ONLY.iter().any(|c| c.eq_ignore_ascii_case(p)))
    })
}

fn plain_file(meta: &fs::Metadata) -> bool {
    meta.is_file() && !fsx::attrs_reparse(meta.file_attributes())
}

fn quoted(text: &str) -> Option<(&str, &str)> {
    let text = text.strip_prefix('"')?;
    let mut chars = text.char_indices();
    while let Some((i, c)) = chars.next() {
        match c {
            '"' => return Some((&text[..i], chars.as_str())),
            '\\' => { chars.next()?; }
            _ => {}
        }
    }
    None
}

fn clean_chars(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.iter().enumerate().all(|(i, &b)| match b {
        b'\r' => bytes.get(i + 1) == Some(&b'\n'),
        b'\n' | b'\t' => true,
        0..=31 | 127 => false,
        _ => true,
    })
}

fn open_backup(file: &Path) -> Result<fs::File, &'static str> {
    let absolute = fsx::absolute(file).ok_or("could not be read")?;
    let dir = fsx::PinnedDir::open(absolute.parent().ok_or("could not be read")?).map_err(|_| "could not be read safely")?;
    let file = dir.read_file(absolute.file_name().ok_or("could not be read")?).map_err(|_| "could not be read safely")?;
    let meta = file.metadata().map_err(|_| "could not be read")?;
    if !plain_file(&meta) {
        return Err("is a link, not a plain file");
    }
    Ok(file)
}

fn read_backup(file: &Path) -> Result<Vec<u8>, &'static str> {
    read_held(&mut open_backup(file)?)
}

fn read_held(file: &mut fs::File) -> Result<Vec<u8>, &'static str> {
    if file.metadata().map_err(|_| "could not be read")?.len() > MAX_FILE { return Err("is too large"); }
    let mut bytes = Vec::new();
    file.take(MAX_FILE + 1).read_to_end(&mut bytes).map_err(|_| "could not be read")?;
    if bytes.len() as u64 > MAX_FILE {
        return Err("is too large");
    }
    Ok(bytes)
}

struct SavedValue {
    name: String,
    kind: u32,
    bytes: Vec<u8>,
}

struct SavedKey {
    machine: bool,
    path: String,
    values: Vec<SavedValue>,
}

fn unescape(text: &str) -> Option<String> {
    let mut chars = text.chars();
    let mut out = String::with_capacity(text.len());
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next()? {
                c @ ('\\' | '"') => out.push(c),
                _ => return None,
            },
            c => out.push(c),
        }
    }
    Some(out)
}

fn parse_value(name: &str, data: &str) -> Option<SavedValue> {
    let name = unescape(name)?;
    let data = data.trim();
    let (kind, bytes) = if data.starts_with('"') {
        let (value, rest) = quoted(data)?;
        if !rest.trim().is_empty() {
            return None;
        }
        (1, unescape(value)?.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect())
    } else {
        let (tag, body) = data.split_once(':')?;
        if tag.eq_ignore_ascii_case("dword") {
            if body.is_empty() || body.len() > 8 || !body.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            (4, u32::from_str_radix(body, 16).ok()?.to_le_bytes().to_vec())
        } else {
            let kind = if tag.eq_ignore_ascii_case("hex") { 3 } else {
                tag.get(..4).filter(|head| head.eq_ignore_ascii_case("hex("))?;
                u32::from_str_radix(tag[4..].strip_suffix(')')?, 16).ok()?
            };
            let bytes = if body.is_empty() {
                Vec::new()
            } else {
                body.split(',').map(|part| {
                    let [hi, lo] = *part.trim().as_bytes() else { return None };
                    let digit = |byte| char::from(byte).to_digit(16).map(|n| n as u8);
                    Some((digit(hi)? << 4) | digit(lo)?)
                }).collect::<Option<Vec<_>>>()?
            };
            (kind, bytes)
        }
    };
    Some(SavedValue { name, kind, bytes })
}

fn parse_backup(bytes: &[u8]) -> Result<Vec<SavedKey>, &'static str> {
    const BAD_LINE: &str = "contains a line Wisping does not recognise";
    const BAD_DATA: &str = "contains registry data Wisping does not recognise";

    let decoded = decode(bytes);
    let text = decoded.trim_start_matches('\u{feff}');
    if !clean_chars(text) {
        return Err("contains control characters");
    }
    let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    if lines.next() != Some(HEADER) {
        return Err("does not start with the registry file header");
    }
    let mut keys = Vec::<SavedKey>::new();
    let mut invalid_data = false;
    while let Some(line) = lines.next() {
        if let Some(key) = line.strip_prefix('[') {
            let key = key.strip_suffix(']').ok_or(BAD_LINE)?;
            if key.starts_with('-') || key.contains(['[', ']']) {
                return Err("contains delete lines");
            }
            if !own_key(key) {
                return Err("names a key that Wisping does not back up");
            }
            let (hive, path) = key.split_once('\\').ok_or(BAD_DATA)?;
            let machine = hive.eq_ignore_ascii_case(Hive::Machine.long_name());
            keys.push(SavedKey { machine, path: path.to_owned(), values: Vec::new() });
        } else if line.starts_with('"') || line.starts_with('@') {
            let current = keys.last_mut().ok_or("contains a value outside any key")?;
            let (name, rest) = line.strip_prefix('@').map(|rest| ("", rest)).or_else(|| quoted(line)).ok_or(BAD_LINE)?;
            let data = rest.trim_start().strip_prefix('=').ok_or(BAD_LINE)?.trim_start();
            if data.starts_with('-') {
                return Err("contains delete lines");
            }
            let mut continued = data.ends_with('\\') && data.get(..3).is_some_and(|tag| tag.eq_ignore_ascii_case("hex"));
            let mut joined = (continued && !invalid_data).then(|| data.to_owned());
            while continued {
                let next = lines.next().ok_or(BAD_DATA)?;
                if !next.bytes().all(|byte| byte.is_ascii_hexdigit() || matches!(byte, b',' | b'\\')) {
                    return Err(BAD_LINE);
                }
                continued = next.ends_with('\\');
                if let Some(value) = &mut joined {
                    value.pop();
                    value.push_str(next);
                }
            }
            if !invalid_data {
                if let Some(value) = parse_value(name, joined.as_deref().unwrap_or(data)) {
                    current.values.push(value);
                } else {
                    invalid_data = true;
                }
            }
        } else {
            return Err(BAD_LINE);
        }
    }
    if keys.is_empty() {
        return Err("has no registry keys");
    }
    if invalid_data { Err(BAD_DATA) } else { Ok(keys) }
}

fn rollback_values(opened: &[RegKey], priors: Vec<(usize, String, Option<RegValue>)>) -> bool {
    let mut ok = true;
    for (key_idx, name, previous) in priors.into_iter().rev() {
        let key = &opened[key_idx];
        let step = match previous {
            Some(value) => key.set_raw_value(&name, &value),
            None => key.delete_value(&name),
        };
        if step.is_err() {
            ok = false;
        }
    }
    ok
}

fn import_keys(keys: &[SavedKey]) -> (io::Result<()>, bool) {
    let mut opened = Vec::with_capacity(keys.len());
    let mut created = false;
    for saved in keys {
        match registry::target::open_path(saved.machine, &saved.path, KEY_READ | KEY_WOW64_64KEY | KEY_WRITE, Some(&mut created)) {
            Ok(key) => opened.push(key),
            Err(error) => return (Err(error), created),
        }
    }
    let mut priors = Vec::new();
    for (key_idx, (saved, key)) in keys.iter().zip(opened.iter()).enumerate() {
        for value in &saved.values {
            let prev = match key.get_raw_value(&value.name) {
                Ok(existing) => Some(existing),
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => {
                    let partial = !rollback_values(&opened, priors) || created;
                    return (Err(error), partial);
                }
            };
            let name: Vec<u16> = value.name.encode_utf16().chain([0]).collect();
            let status = unsafe { RegSetValueExW(HKEY(key.raw_handle()), PCWSTR(name.as_ptr()), None, REG_VALUE_TYPE(value.kind), Some(&value.bytes)) };
            if status.0 != 0 {
                let partial = !rollback_values(&opened, priors) || created;
                return (Err(io::Error::from_raw_os_error(status.0 as i32)), partial);
            }
            priors.push((key_idx, value.name.clone(), prev));
        }
    }
    (Ok(()), false)
}

pub struct Backup {
    pub id: String,
    pub when: String,
    pub files: usize,
    pub keys: Vec<String>,
    pub restorable: bool,
}

pub struct DeleteReport {
    pub removed: usize,
    pub failed: usize,
    pub needs_admin: bool,
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 32 && id.bytes().all(|b| b.is_ascii_digit() || b == b'-')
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
            return Some(Saved::Startup(hive, OsString::from_wide(&leaf)));
        }
    }
    let lower = name.to_str()?.to_ascii_lowercase();
    if lower.ends_with(".reg") {
        Some(Saved::Registry)
    } else if lower.starts_with("task-") && lower.ends_with(".xml") {
        Some(Saved::Task)
    } else {
        None
    }
}

fn is_sealed(file: &Path) -> bool {
    read_backup(file).is_ok_and(|bytes| integrity::verify(file, &bytes).unwrap_or(false))
}

fn can_restore(file: &Path, elevated: bool, receipts: bool) -> bool {
    match saved_kind(file) {
        Some(Saved::Registry) => {
            let Ok(bytes) = read_backup(file) else { return false };
            let Ok(keys) = parse_backup(&bytes) else { return false };
            let needs_seal = elevated || keys.iter().any(|key| key.machine);
            !needs_seal || (receipts && integrity::verify(file, &bytes).unwrap_or(false))
        }
        Some(Saved::Startup(hive, _)) => {
            if matches!(hive, Hive::Machine) && !elevated { return false; }
            let Ok(mut held) = open_backup(file) else { return false };
            fsx::ensure_default_stream(&held).is_ok()
                && (!elevated || (receipts && read_held(&mut held).is_ok_and(|bytes| integrity::verify(file, &bytes).unwrap_or(false))))
        }
        Some(Saved::Task) => elevated && receipts && is_sealed(file),
        None => false,
    }
}

fn backup_files(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if saved_kind(&path).is_some() || plain_file(&entry.metadata()?) { files.push(path); }
    }
    files.sort();
    Ok(files)
}

fn label_of(file: &Path) -> Option<String> {
    if matches!(saved_kind(file), Some(Saved::Registry)) {
        key_of(file)
    } else {
        file.file_name().map(|n| n.to_string_lossy().into_owned())
    }
}

fn key_of(file: &Path) -> Option<String> {
    let mut head = Vec::new();
    open_backup(file).ok()?.take(4096).read_to_end(&mut head).ok()?;
    let text = decode(&head);
    let line = text.lines().map(str::trim).find(|l| l.starts_with('[') && l.ends_with(']'))?;
    Some(line[1..line.len() - 1].replace("HKEY_CURRENT_USER", "HKCU").replace("HKEY_LOCAL_MACHINE", "HKLM"))
}

fn pretty_when(id: &str) -> String {
    let digits: String = id.chars().take_while(|c| c.is_ascii_digit()).collect();
    let rest = id.get(digits.len()..).unwrap_or("");
    let time: String = rest.trim_start_matches('-').chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.len() == 8 && time.len() == 6 {
        format!("{}-{}-{} {}:{}", &digits[0..4], &digits[4..6], &digits[6..8], &time[0..2], &time[2..4])
    } else {
        id.to_string()
    }
}

fn ids_in(root: &Path) -> Vec<(String, Vec<PathBuf>)> {
    if fsx::plain_dir(root) != Some(true) { return Vec::new(); }
    let Ok(rd) = fs::read_dir(root) else { return Vec::new() };
    let mut ids: Vec<String> = rd.flatten()
        .filter(|e| e.metadata().is_ok_and(|m| m.is_dir() && !fsx::attrs_reparse(m.file_attributes())))
        .filter_map(|e| { let id = e.file_name().to_string_lossy().to_string(); valid_id(&id).then_some(id) })
        .collect();
    ids.sort_by(|a, b| b.cmp(a));
    ids.into_iter().filter_map(|id| {
        let files = backup_files(&root.join(&id)).ok()?;
        (!files.is_empty()).then_some((id, files))
    }).collect()
}

pub fn list() -> Vec<Backup> {
    let elevated = super::sys::elevation().unwrap_or(true);
    let receipts = integrity::has_records().unwrap_or(false);
    ids_in(&data::backup_root()).into_iter().map(|(id, files)| {
        let keys = files.iter().take(3).filter_map(|f| label_of(f)).collect();
        let mut recognized = files.iter().filter(|file| saved_kind(file).is_some()).peekable();
        let restorable = recognized.peek().is_some() && recognized.all(|file| can_restore(file, elevated, receipts));
        Backup { when: pretty_when(&id), restorable, id, files: files.len(), keys }
    }).collect()
}

#[derive(Default)]
pub struct RestoreReport {
    pub restored: usize,
    pub failures: Vec<(String, io::Error)>,
    pub possibly_partial: bool,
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
    handle: io::Result<fs::File>,
}

pub struct BackupTarget {
    id: String,
    dir: fsx::PinnedDir,
    files: Option<Vec<RestoreFile>>,
}

impl BackupTarget {
    pub fn prepare(root: &Path, id: String, for_delete: bool) -> io::Result<Self> {
        if !valid_id(&id) {
            return Err(io::Error::other("refused"));
        }
        let root = fsx::PinnedDir::open(root)?;
        let dir = if for_delete { root.deletable_child(id.as_ref()) } else { root.child(id.as_ref(), false) };
        let dir = dir.map_err(|error| if error.kind() == io::ErrorKind::NotFound { io::Error::other("gone") } else { error })?;
        let files = if for_delete { None } else {
            Some(backup_files(dir.path())?.into_iter().filter_map(|path| {
                let name = path.file_name()?.to_os_string();
                let kind = saved_kind(&path)?;
                let handle = dir.read_file(&name);
                Some(RestoreFile { name, kind, handle })
            }).collect())
        };
        Ok(Self { id, dir, files })
    }

    pub fn when(&self) -> String {
        pretty_when(&self.id)
    }

    fn check(&self, current_root: &Path, for_delete: bool) -> io::Result<()> {
        if self.files.is_none() != for_delete {
            return Err(io::Error::other("refused"));
        }
        if self.dir.path().parent() == Some(current_root) { Ok(()) } else { Err(io::Error::other("changed")) }
    }

    pub fn restore(self, current_root: &Path) -> io::Result<RestoreReport> {
        self.check(current_root, false)?;
        restore_pinned(&self.dir, &self.id, self.files.ok_or_else(|| io::Error::other("refused"))?)
    }

    pub fn delete(self, current_root: &Path) -> io::Result<()> {
        self.check(current_root, true)?;
        delete_pinned(self.dir, &self.id)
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

fn prepare_copies(pinned: &fsx::PinnedDir, id: &str, elevated: bool, copies: Vec<RestoreFile>) -> io::Result<Vec<PreparedCopy>> {
    let mut prepared = Vec::with_capacity(copies.len());
    for RestoreFile { name, kind, handle } in copies {
        let label = name.to_string_lossy().into_owned();
        let built = (|| -> io::Result<PreparedCopy> {
            if !elevated && !matches!(kind, Saved::Startup(Hive::User, _)) {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, "needs administrator rights"));
            }
            let file = pinned.path().join(&name);
            let mut held = handle.map_err(|_| refusal("could not be read safely"))?;
            let bytes = if elevated {
                let bytes = read_held(&mut held).map_err(refusal)?;
                if !integrity::verify(&file, &bytes).unwrap_or(false) {
                    return Err(refusal(UNSEALED));
                }
                held.seek(SeekFrom::Start(0))?;
                Some(bytes)
            } else {
                None
            };
            let action = match kind {
                Saved::Task => {
                    let task = bytes.as_deref().and_then(|bytes| super::tasks::task_path(&decode(bytes)))
                        .ok_or_else(|| refusal(NO_TASK))?;
                    super::tasks::check_restore(&file, &task)?;
                    PreparedAction::Task { file, task, held }
                }
                Saved::Startup(hive, leaf) => {
                    fsx::ensure_default_stream(&held)?;
                    let folder = super::startup::folder_of(hive)
                        .filter(|folder| fsx::local_drive_path(&folder.to_string_lossy()))
                        .ok_or_else(|| io::Error::other("nofolder"))?;
                    let destination = fsx::PinnedDir::open(&folder)?;
                    if destination.has_plain_entry(&leaf)? {
                        return Err(io::Error::new(io::ErrorKind::AlreadyExists, "exists"));
                    }
                    PreparedAction::Startup { destination, leaf, held }
                }
                Saved::Registry => return Err(io::Error::other("refused")),
            };
            Ok(PreparedCopy { label: label.clone(), action })
        })();
        if let Err(error) = built {
            data::log(&format!("restore {} refused: {} {}", id, label, error));
            return Err(error);
        }
        prepared.push(built.unwrap());
    }
    Ok(prepared)
}

fn restore_pinned(pinned: &fsx::PinnedDir, id: &str, files: Vec<RestoreFile>) -> io::Result<RestoreReport> {
    let elevated = super::sys::elevation()?;
    let mut imports = Vec::new();
    let mut raw_copies = Vec::new();
    let mut registry_bytes = 0u64;
    for source in files {
        if !matches!(source.kind, Saved::Registry) {
            raw_copies.push(source);
            continue;
        }
        let file = pinned.path().join(&source.name);
        let mut held = source.handle.map_err(|_| refusal("could not be read safely"))?;
        if held.metadata().map_err(|_| refusal("could not be read"))?.len() > MAX_FILE {
            return Err(refusal("is too large"));
        }
        let bytes = read_held(&mut held).map_err(refusal)?;
        registry_bytes = registry_bytes.saturating_add(bytes.len() as u64);
        if registry_bytes > MAX_RESTORE {
            return Err(io::Error::other("toobig"));
        }
        let checked = parse_backup(&bytes).and_then(|keys| {
            if (elevated || keys.iter().any(|key| key.machine)) && !integrity::verify(&file, &bytes).unwrap_or(false) {
                return Err(UNSEALED);
            }
            Ok(keys)
        });
        let label = source.name.to_string_lossy().into_owned();
        match checked {
            Ok(keys) => imports.push((label, keys)),
            Err(why) => {
                data::log(&format!("restore {} refused: {} {}", id, label, why));
                return Err(refusal(why));
            }
        }
    }
    let copies = prepare_copies(pinned, id, elevated, raw_copies)?;
    let total = imports.len() + copies.len();
    if total == 0 {
        return Err(io::Error::other("norestore"));
    }
    let mut report = RestoreReport::default();
    for (name, keys) in imports {
        let (result, partial) = import_keys(&keys);
        report.record(name, result, partial);
    }
    restore_copies(id, copies, &mut report);
    data::log(&format!("restore {} {} of {}", id, report.restored, total));
    Ok(report)
}

const UNSEALED: &str = "has changed or has no trusted integrity record; privileged restore requires a backup created by Wisping as administrator";
const NO_TASK: &str = "does not name a scheduled task Wisping can restore";
const MAX_RESTORE: u64 = 128 * 1024 * 1024;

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
    dir: &fsx::PinnedDir, name: &std::ffi::OsStr, check_receipts: bool, collect_receipts: bool,
) -> io::Result<(fs::File, Option<String>)> {
    let path = dir.path().join(name);
    let kind = (check_receipts || collect_receipts).then(|| saved_kind(&path)).flatten();
    let verify = match &kind {
        Some(Saved::Registry) => true,
        Some(_) => fs::symlink_metadata(&path)?.len() <= MAX_FILE,
        None => false,
    };
    let mut file = dir.open_removable_file(name, verify)?;
    let mut receipt = None;
    if let Some(kind) = kind && (matches!(kind, Saved::Registry) || file.metadata()?.len() <= MAX_FILE) {
        if !verify {
            return Err(io::Error::other("changed"));
        }
        let needs_admin = || io::Error::new(io::ErrorKind::PermissionDenied, "needs administrator rights");
        let bytes = if check_receipts {
            read_held(&mut file).map_err(|_| needs_admin())?
        } else {
            match read_held(&mut file) {
                Ok(bytes) => bytes,
                Err(_) => return Ok((file, None)),
            }
        };
        if check_receipts && integrity::verify(&path, &bytes)? {
            return Err(needs_admin());
        }
        if collect_receipts && let Ok(id) = integrity::receipt(&path, &bytes) {
            receipt = Some(id);
        }
    }
    Ok((file, receipt))
}

fn remove_one(dir: fsx::PinnedDir, check_receipts: bool, collect_receipts: bool) -> io::Result<()> {
    let mut receipts = Vec::new();
    let targets = fs::read_dir(dir.path())?.map(|entry| {
        let name = entry?.file_name();
        let (file, receipt) = open_for_removal(&dir, &name, check_receipts, collect_receipts)?;
        if let Some(receipt) = receipt {
            receipts.push(receipt);
        }
        Ok(match fsx::linked_file_identity(&file)? {
            Some(identity) => RemovalFile::Linked(name, identity),
            None => RemovalFile::Held(file),
        })
    }).collect::<io::Result<Vec<_>>>()?;
    for target in targets {
        let file = match target {
            RemovalFile::Held(file) => file,
            RemovalFile::Linked(name, identity) => {
                let (file, _) = open_for_removal(&dir, &name, check_receipts, false)?;
                if fsx::file_identity(&file)? != identity {
                    return Err(io::Error::other("changed"));
                }
                file
            }
        };
        fsx::remove_open_file(file)?;
    }
    dir.remove()?;
    if collect_receipts {
        integrity::forget_receipts(&receipts);
    }
    Ok(())
}

fn delete_pinned(dir: fsx::PinnedDir, id: &str) -> io::Result<()> {
    let admin = super::sys::is_admin();
    let check_receipts = !admin && integrity::has_records()?;
    remove_one(dir, check_receipts, admin).map_err(|error| {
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
    targets: Vec<(String, io::Result<fsx::PinnedDir>)>,
}

impl DeleteBatch {
    pub fn prepare(path: PathBuf) -> io::Result<Self> {
        let targets = match fsx::PinnedDir::open(&path) {
            Ok(root) => ids_in(root.path()).into_iter().map(|(id, _)| {
                let dir = root.deletable_child(id.as_ref());
                (id, dir)
            }).collect(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error),
        };
        Ok(Self { path, targets })
    }

    pub fn count(&self) -> usize {
        self.targets.len()
    }

    pub fn remove(self, current_root: &Path) -> io::Result<DeleteReport> {
        if self.path != current_root {
            return Err(io::Error::other("changed"));
        }
        let mut report = DeleteReport { removed: 0, failed: 0, needs_admin: false };
        for (id, dir) in self.targets {
            match dir.and_then(|dir| delete_pinned(dir, &id)) {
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

pub(super) fn discard(root: &Path, id: &str) -> io::Result<()> {
    let dir = fsx::PinnedDir::open(root)?.deletable_child(id.as_ref())?;
    delete_pinned(dir, id)
}

pub(super) fn prune(root: &fsx::PinnedDir, keep: usize) -> usize {
    ids_in(root.path()).into_iter().skip(keep)
        .filter(|(id, _)| root.deletable_child(id.as_ref()).and_then(|dir| delete_pinned(dir, id)).is_ok())
        .count()
}
