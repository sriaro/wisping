use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{OsStr, OsString, c_void};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Instant, SystemTime};

use windows::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, HANDLE, HLOCAL, LocalFree};
use windows::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CALLBACK_STREAM_SWITCH, COPY_FILE_COPY_SYMLINK, COPYPROGRESSROUTINE_PROGRESS,
    CopyFileExW, FILE_BASIC_INFO, FILE_DISPOSITION_FLAG_DELETE, FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
    FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_DISPOSITION_INFO, FILE_DISPOSITION_INFO_EX,
    FILE_DISPOSITION_INFO_EX_FLAGS, FILE_FLAGS_AND_ATTRIBUTES, FILE_ID_INFO, FILE_NAME_NORMALIZED, FILE_NAME_OPENED,
    FILE_SHARE_MODE, FileBasicInfo, FileDispositionInfo, FileDispositionInfoEx, FileIdInfo,
    GETFINALPATHNAMEBYHANDLE_FLAGS, GetDriveTypeW, GetFileInformationByHandle, GetFileInformationByHandleEx,
    GetFinalPathNameByHandleW, LPPROGRESS_ROUTINE_CALLBACK_REASON, PROGRESS_CANCEL, PROGRESS_CONTINUE, ReOpenFile,
    SetFileInformationByHandle, VOLUME_NAME_NONE,
};
use windows::core::PCWSTR;


const REPARSE_POINT: u32 = 0x400;
const READ_ONLY: u32 = 0x1;
const DELETE: u32 = 0x0001_0000;
const READ_ATTRIBUTES: u32 = 0x80;
const LIST_DIRECTORY: u32 = 1;
const SHARE_READ: u32 = 1;
const SHARE_WRITE: u32 = 2;
const SHARE_DELETE: u32 = 4;
const WRITE_ATTRIBUTES: u32 = 0x100;
const WRITE_DAC: u32 = 0x0004_0000;
const READ_CONTROL: u32 = 0x0002_0000;
const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const BACKUP_SEMANTICS: u32 = 0x0200_0000;
const SHARE_ALL: u32 = 7;
const SEP: u16 = b'\\' as u16;
const PERSISTENT_ACLS: u32 = 8;

pub fn is_reparse(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(m) => attrs_reparse(m.file_attributes()),
        Err(_) => true,
    }
}

pub fn attrs_reparse(attrs: u32) -> bool {
    attrs & REPARSE_POINT != 0
}

pub fn listed_locally(attrs: u32) -> bool {
    const RECALL_ON_OPEN: u32 = 0x0004_0000;
    attrs & RECALL_ON_OPEN == 0
}

pub fn open_unlinked(path: &Path, dir: bool) -> Option<(File, PathBuf)> {
    if !local_drive_path(&path.to_string_lossy()) { return None; }
    let file = open_with(path, READ_ATTRIBUTES, BACKUP_SEMANTICS).ok()?;
    let full = dos_path(&file)?;
    (file.metadata().ok()?.is_dir() == dir && norm_key(&full)? == norm_key(path)?).then_some((file, full))
}

pub fn attrs_cloud(attrs: u32) -> bool {
    attrs & (0x0040_0000 | 0x0004_0000 | 0x1000) != 0
}

pub fn expand_env(text: &str) -> String {
    expand_with(text, super::winenv::var)
}

pub fn expand_with(text: &str, lookup: impl Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let Some(end) = after.find('%') else {
            out.push('%');
            out.push_str(after);
            return out;
        };
        let name = &after[..end];
        match lookup(name) {
            Some(value) if !name.is_empty() => out.push_str(&value),
            _ => {
                out.push('%');
                out.push_str(name);
                out.push('%');
            }
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

fn strip_verbatim(raw: &str) -> Option<String> {
    if raw.starts_with("\\\\.\\") {
        return None;
    }
    if let Some((prefix, rest)) = raw.split_at_checked(8) && prefix.eq_ignore_ascii_case("\\\\?\\UNC\\") {
        return Some(format!("\\\\{rest}"));
    }
    if let Some(rest) = raw.strip_prefix("\\\\?\\") {
        let b = rest.as_bytes();
        if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/') {
            return Some(rest.to_owned());
        }
        return None;
    }
    Some(raw.to_owned())
}

fn normalized_clean(path: &str) -> Option<String> {
    let raw = expand_env(path.trim().trim_matches('"'));
    let raw = raw.strip_prefix("\\??\\").unwrap_or(&raw);
    if raw.is_empty() {
        return None;
    }
    if raw.contains(['\\', '/', ':']) {
        norm_key(Path::new(raw))
    } else {
        Some(raw.to_lowercase())
    }
}

pub fn windir() -> &'static str {
    static WINDIR: OnceLock<String> = OnceLock::new();
    WINDIR.get_or_init(|| super::winenv::windows_dir().to_string_lossy().to_lowercase().trim_end_matches('\\').to_string())
}

fn under_windir_clean(p: &str) -> bool {
    let w = windir();
    p == w || (p.len() > w.len() && p.starts_with(w) && p.as_bytes()[w.len()] == b'\\')
}

pub fn under_windir(path: &str) -> bool {
    normalized_clean(path).is_some_and(|p| p.contains('\\') && under_windir_clean(&p))
}

fn protected_roots() -> &'static [String] {
    static ROOTS: OnceLock<Vec<String>> = OnceLock::new();
    ROOTS.get_or_init(|| {
        let mut out = Vec::new();
        for dir in super::winenv::program_dirs() {
            for sub in ["Windows Defender", "Windows Defender Advanced Threat Protection", "Windows Security", "WindowsApps"] {
                if let Some(key) = norm_key(&dir.join(sub)) {
                    out.push(key);
                }
            }
        }
        if let Some(pd) = super::winenv::var("ProgramData")
            && let Some(key) = norm_key(&Path::new(&pd).join("Microsoft\\Windows Defender"))
        {
            out.push(key);
        }
        out.sort();
        out.dedup();
        out
    })
}

pub fn is_protected(path: &str) -> bool {
    let Some(p) = normalized_clean(path) else { return false };
    if !p.contains('\\') {
        return false;
    }
    under_windir_clean(&p) || protected_roots().iter().any(|root| p == *root || key_within(&p, root))
}

pub fn is_system_binary(path: &str) -> bool {
    let raw = expand_env(path.trim().trim_matches('"'));
    let raw = raw.strip_prefix("\\??\\").unwrap_or(&raw);
    if raw.is_empty() {
        return false;
    }
    let resolved = if !raw.contains(['\\', '/', ':']) {
        super::winenv::system_dir().join(raw)
    } else {
        PathBuf::from(raw)
    };
    let Some(leaf) = resolved.file_name().map(|n| n.to_string_lossy().to_lowercase()) else { return false };
    let with_exe = if Path::new(&leaf).extension().is_none() { Some(format!("{leaf}.exe")) } else { None };
    let blocked = |name: &str| super::programs::SHELLS.contains(&name) || super::tasks::HOSTS.contains(&name);
    if blocked(&leaf) || with_exe.as_deref().is_some_and(blocked) {
        return false;
    }
    let text = resolved.to_string_lossy();
    let writable = super::fileinfo::WRITABLE_UNDER_WINDOWS.iter()
        .any(|sub| super::winenv::inside(&resolved, &super::winenv::windows_dir().join(sub)));
    !writable && is_protected(&text) && is_admin_only_path(&resolved)
}

pub fn direct_child(key: &str, prefix: &str) -> bool {
    key.strip_prefix(prefix).is_some_and(|rest| !rest.is_empty() && !rest.contains('\\'))
}

#[derive(Clone, PartialEq)]
pub enum Mask {
    Any,
    Exact(Box<[u8]>),
    Prefix(Box<[u8]>),
    Suffix(Box<[u8]>),
    Around(Box<[u8]>, Box<[u8]>),
    General(Box<[char]>),
}

impl Mask {
    pub fn new(mask: &str) -> Mask {
        if mask == "*" { return Mask::Any; }
        if mask.is_ascii() && !mask.contains('?') {
            let lower = |s: &str| s.as_bytes().to_ascii_lowercase().into_boxed_slice();
            match mask.split_once('*') {
                None => return Mask::Exact(lower(mask)),
                Some((head, "")) => return Mask::Prefix(lower(head)),
                Some(("", tail)) if !tail.contains('*') => return Mask::Suffix(lower(tail)),
                Some((head, tail)) if !tail.contains('*') => return Mask::Around(lower(head), lower(tail)),
                _ => {}
            }
        }
        Mask::General(mask.to_lowercase().chars().collect())
    }

    pub fn is_any(&self) -> bool {
        matches!(self, Mask::Any)
    }

    pub fn matches(&self, name: &OsStr) -> bool {
        let b = name.as_encoded_bytes();
        let head = |h: &[u8]| b.len() >= h.len() && b[..h.len()].eq_ignore_ascii_case(h);
        let tail = |t: &[u8]| b.len() >= t.len() && b[b.len() - t.len()..].eq_ignore_ascii_case(t);
        match self {
            Mask::Any => true,
            Mask::Exact(m) => b.eq_ignore_ascii_case(m),
            Mask::Prefix(h) => head(h),
            Mask::Suffix(t) => tail(t),
            Mask::Around(h, t) => b.len() >= h.len() + t.len() && head(h) && tail(t),
            Mask::General(m) => {
                let n: Vec<char> = name.to_string_lossy().to_lowercase().chars().collect();
                glob(&n, m)
            }
        }
    }
}

fn glob(n: &[char], m: &[char]) -> bool {
    let (mut i, mut j) = (0usize, 0usize);
    let mut star: Option<usize> = None;
    let mut mark = 0usize;
    while i < n.len() {
        if j < m.len() && (m[j] == '?' || m[j] == n[i]) {
            i += 1;
            j += 1;
        } else if j < m.len() && m[j] == '*' {
            star = Some(j);
            mark = i;
            j += 1;
        } else if let Some(s) = star {
            j = s + 1;
            mark += 1;
            i = mark;
        } else {
            return false;
        }
    }
    while j < m.len() && m[j] == '*' {
        j += 1;
    }
    j == m.len()
}

pub fn has_wildcard(text: &str) -> bool {
    text.contains(['*', '?'])
}

static DRIVE_EPOCH: OnceLock<Instant> = OnceLock::new();
static DRIVE_CACHE: [AtomicU64; 26] = [const { AtomicU64::new(0) }; 26];

#[derive(Clone, Copy, PartialEq, Eq)]
enum PathState {
    Directory,
    File,
    Other,
    Missing,
    Linked,
    Refused,
    Unreadable,
}

#[derive(Default)]
struct PathCache {
    states: HashMap<OsString, PathState>,
    patterns: HashMap<OsString, (Vec<PathBuf>, Vec<PathBuf>)>,
}

thread_local! {
    static PATH_CACHE: RefCell<Option<PathCache>> = const { RefCell::new(None) };
}

pub fn with_path_cache<R>(f: impl FnOnce() -> R) -> R {
    struct Guard(bool);
    impl Drop for Guard {
        fn drop(&mut self) {
            if self.0 {
                PATH_CACHE.with(|c| *c.borrow_mut() = None);
            }
        }
    }
    let install = PATH_CACHE.with(|c| {
        let mut slot = c.borrow_mut();
        if slot.is_none() {
            *slot = Some(PathCache::default());
            true
        } else {
            false
        }
    });
    let _guard = Guard(install);
    f()
}

pub fn local_drive_path(path: &str) -> bool {
    let raw = path.strip_prefix("\\\\?\\").unwrap_or(path);
    let b = raw.as_bytes();
    if !(b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/')) {
        return false;
    }
    let cached = &DRIVE_CACHE[(b[0].to_ascii_uppercase() - b'A') as usize];
    let bucket = DRIVE_EPOCH.get_or_init(Instant::now).elapsed().as_secs() / 3 + 1;
    let state = cached.load(Ordering::Relaxed);
    if state >> 1 == bucket { return state & 1 != 0; }
    let root = [b[0] as u16, b':' as u16, b'\\' as u16, 0];
    let is_local = matches!(unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) }, 2 | 3 | 5 | 6);
    cached.store((bucket << 1) | u64::from(is_local), Ordering::Relaxed);
    is_local
}

pub fn absolute(path: &Path) -> Option<PathBuf> {
    std::path::absolute(path).ok()
}

pub fn norm_key(path: &Path) -> Option<String> {
    let raw = path.to_str();
    let stripped = match raw {
        Some(text) => PathBuf::from(strip_verbatim(text)?),
        None => path.to_path_buf(),
    };
    let full = absolute(&stripped)?;
    let mut text = full.to_string_lossy().to_lowercase();
    if text.contains('/') { text = text.replace('/', "\\"); }
    text = strip_verbatim(&text)?;
    while text.len() > 3 && text.ends_with('\\') {
        text.pop();
    }
    Some(text)
}

fn observe(path: &Path, entry: Option<&fs::DirEntry>, reuse: bool) -> PathState {
    PATH_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        if reuse && let Some(state) = cache.as_ref().and_then(|c| c.states.get(path.as_os_str())) { return *state; }
        let state = match entry.map_or_else(|| fs::symlink_metadata(path), fs::DirEntry::metadata) {
            Ok(meta) if meta.is_symlink() => PathState::Linked,
            Ok(meta) if attrs_reparse(meta.file_attributes()) => PathState::Refused,
            Ok(meta) if meta.is_dir() => PathState::Directory,
            Ok(meta) if meta.is_file() => PathState::File,
            Ok(_) => PathState::Other,
            Err(e) if e.kind() == io::ErrorKind::NotFound => PathState::Missing,
            Err(_) => PathState::Unreadable,
        };
        if let Some(cache) = cache.as_mut() { cache.states.insert(path.as_os_str().to_owned(), state); }
        state
    })
}

fn plain_state(path: &Path) -> PathState {
    if !path.is_absolute() || !local_drive_path(&path.to_string_lossy()) { return PathState::Refused; }
    let parents: Vec<_> = path.ancestors().skip(1).collect();
    for part in parents.into_iter().rev() {
        match observe(part, None, true) {
            PathState::Directory | PathState::File | PathState::Other => {}
            state => return state,
        }
    }
    observe(path, None, false)
}

fn plain_matches(path: &Path, kind: Option<PathState>) -> Option<bool> {
    match plain_state(path) {
        PathState::Linked | PathState::Refused | PathState::Unreadable => None,
        PathState::Missing => Some(false),
        state => Some(kind.is_none_or(|wanted| state == wanted)),
    }
}

pub fn plain_exists(path: &Path) -> Option<bool> { plain_matches(path, None) }

pub fn plain_file(path: &Path) -> Option<bool> { plain_matches(path, Some(PathState::File)) }

pub fn plain_dir(path: &Path) -> Option<bool> { plain_matches(path, Some(PathState::Directory)) }

pub fn real_dir(dir: PathBuf) -> PathBuf {
    if !local_drive_path(&dir.to_string_lossy()) || plain_dir(&dir).is_some() { return dir; }
    let real = fs::canonicalize(&dir).ok().and_then(|real| strip_verbatim(real.to_str()?)).map(PathBuf::from);
    real.filter(|real| plain_dir(real) == Some(true)).unwrap_or(dir)
}

#[cfg(test)]
pub fn mark_as_cloud_folder(dir: &Path) -> io::Result<()> {
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtFsControlFile(file: HANDLE, event: isize, routine: usize, context: usize, status: *mut [usize; 2], code: u32, input: *const u32, input_len: u32, output: usize, output_len: u32) -> i32;
    }
    const FSCTL_SET_REPARSE_POINT: u32 = 0x0009_00A4;
    const IO_REPARSE_TAG_CLOUD_6: u32 = 0x9000_601A;
    let folder = open_nofollow(dir, WRITE_ATTRIBUTES)?;
    let tag = [IO_REPARSE_TAG_CLOUD_6, 16, 0, 0, 0, 0];
    let status = unsafe { NtFsControlFile(HANDLE(folder.as_raw_handle()), 0, 0, 0, &mut [0; 2], FSCTL_SET_REPARSE_POINT, tag.as_ptr(), size_of_val(&tag) as u32, 0, 0) };
    if status < 0 { return Err(io::Error::other(format!("{status:x}"))); }
    Ok(())
}

fn split_parent(path: &Path) -> io::Result<(&Path, &OsStr)> {
    Ok((path.parent().ok_or_else(refused_path)?, path.file_name().ok_or_else(refused_path)?))
}

pub fn open_plain(path: &Path) -> io::Result<File> {
    if !local_drive_path(&path.to_string_lossy()) {
        return Err(refused_path());
    }
    let (parent, name) = split_parent(path)?;
    PinnedDir::open(parent)?.read_file(name)
}

fn directory_state(path: &Path, entry: Option<&fs::DirEntry>) -> PathState {
    if !path.is_absolute() || !local_drive_path(&path.to_string_lossy()) { return PathState::Refused; }
    if PATH_CACHE.with(|c| c.borrow().is_some()) { observe(path, entry, true) } else { plain_state(path) }
}

pub fn expand_dirs(pattern: &str) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let path = PathBuf::from(expand_env(pattern));
    let mut base = PathBuf::new();
    let mut segments = Vec::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => base.push(prefix.as_os_str()),
            Component::RootDir => base.push("\\"),
            Component::Normal(segment) if !segment.as_encoded_bytes().contains(&b':') => segments.push(segment),
            _ => return Default::default(),
        }
    }
    if !base.has_root() || !local_drive_path(&base.to_string_lossy()) {
        return Default::default();
    }
    let mut prefix = base.clone();
    let mut current = vec![base];
    let mut skipped = Vec::new();
    let mut named = true;
    for segment in segments {
        if current.is_empty() { break; }
        prefix.push(segment);
        let text = segment.to_string_lossy();
        named &= !has_wildcard(&text);
        let mut next = Vec::new();
        let mut include = |path: PathBuf, entry: Option<&fs::DirEntry>, skipped: &mut Vec<PathBuf>| {
            match directory_state(&path, entry) {
                PathState::Directory => next.push(path),
                PathState::Unreadable => skipped.push(path),
                PathState::Linked if named => skipped.push(path),
                _ => {}
            }
        };
        if has_wildcard(&text) {
            if let Some(cached) = PATH_CACHE.with(|c| c.borrow().as_ref().and_then(|cache| cache.patterns.get(prefix.as_os_str()).cloned())) {
                (current, skipped) = cached;
                continue;
            }
            let mask = Mask::new(&text);
            for path in &current {
                let entries = match fs::read_dir(path) {
                    Ok(entries) => entries,
                    Err(error) => {
                        if error.kind() != io::ErrorKind::NotFound {
                            skipped.push(path.clone());
                        }
                        continue;
                    }
                };
                for entry in entries {
                    match entry {
                        Ok(entry) if mask.matches(&entry.file_name()) => include(entry.path(), Some(&entry), &mut skipped),
                        Err(_) => skipped.push(path.clone()),
                        _ => {}
                    }
                }
            }
            PATH_CACHE.with(|c| {
                if let Some(cache) = c.borrow_mut().as_mut() {
                    cache.patterns.insert(prefix.as_os_str().to_owned(), (next.clone(), skipped.clone()));
                }
            });
        } else {
            for path in &current {
                include(path.join(segment), None, &mut skipped);
            }
        }
        current = next;
    }
    (current, skipped)
}

pub fn fixed_prefix(pattern: &str) -> Option<PathBuf> {
    let path = PathBuf::from(expand_env(pattern));
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push("\\"),
            Component::Normal(s) if !has_wildcard(&s.to_string_lossy()) => out.push(s),
            Component::Normal(_) => break,
            _ => return None,
        }
    }
    (!out.as_os_str().is_empty() && out.has_root()).then_some(out)
}

pub fn newest(meta: &fs::Metadata) -> Option<SystemTime> {
    match (meta.modified(), meta.created()) {
        (Ok(a), Ok(b)) => Some(a.max(b)),
        (Ok(a), Err(_)) => Some(a),
        (Err(_), Ok(b)) => Some(b),
        _ => None,
    }
}

pub fn too_new(stamp: Option<SystemTime>, min_age_hours: u64) -> bool {
    let Some(stamp) = stamp else { return true };
    SystemTime::now().duration_since(stamp).map(|age| age.as_secs() / 3600 < min_age_hours).unwrap_or(true)
}

fn open_opts(access: u32, share: u32, dir: bool) -> OpenOptions {
    let mut o = OpenOptions::new();
    o.access_mode(access).share_mode(share).custom_flags(OPEN_REPARSE_POINT | if dir { BACKUP_SEMANTICS } else { 0 });
    o
}

pub(super) struct LocalMem(pub(super) HLOCAL);
impl Drop for LocalMem {
    fn drop(&mut self) {
        if !self.0.0.is_null() { unsafe { let _ = LocalFree(Some(self.0)); } }
    }
}

fn open_with(path: &Path, access: u32, flags: u32) -> io::Result<File> {
    OpenOptions::new().access_mode(access).share_mode(SHARE_ALL).custom_flags(flags).open(path)
}

pub fn open_nofollow(path: &Path, access: u32) -> io::Result<File> {
    open_with(path, access, OPEN_REPARSE_POINT | BACKUP_SEMANTICS)
}

pub fn final_path(file: &File) -> Option<Vec<u16>> {
    final_path_as(file, FILE_NAME_NORMALIZED).or_else(|| final_path_as(file, FILE_NAME_OPENED))
}

pub(super) fn path_on_volume(file: &File) -> Option<Vec<u16>> { final_path_as(file, VOLUME_NAME_NONE) }

fn final_path_as(file: &File, flags: GETFINALPATHNAMEBYHANDLE_FLAGS) -> Option<Vec<u16>> {
    let handle = HANDLE(file.as_raw_handle());
    let mut buf = vec![0u16; 300];
    loop {
        let n = unsafe { GetFinalPathNameByHandleW(handle, &mut buf, flags) } as usize;
        if n == 0 {
            return None;
        }
        if n < buf.len() {
            buf.truncate(n);
            while buf.len() > 1 && buf.last() == Some(&SEP) {
                buf.pop();
            }
            return Some(buf);
        }
        buf.resize(n + 1, 0);
    }
}

fn dos_key(units: &[u16]) -> String {
    let text = String::from_utf16_lossy(units);
    let text = match text.strip_prefix("\\\\?\\UNC\\") {
        Some(rest) => format!("\\\\{}", rest),
        None => text.strip_prefix("\\\\?\\").map(str::to_string).unwrap_or(text),
    };
    let mut lower = text.to_lowercase();
    while lower.len() > 3 && lower.ends_with('\\') {
        lower.pop();
    }
    lower
}

pub fn canonical_key(path: &Path) -> Option<String> {
    let file = open_nofollow(path, READ_ATTRIBUTES).ok()?;
    Some(dos_key(&final_path(&file)?))
}

pub fn key_within(key: &str, base: &str) -> bool {
    key.len() > base.len() && key.starts_with(base) && key.as_bytes()[base.len()] == b'\\'
}

fn same_unit(a: u16, b: u16) -> bool {
    a == b || (a < 128 && b < 128 && (a as u8).eq_ignore_ascii_case(&(b as u8)))
}

fn same_prefix(path: &[u16], base: &[u16]) -> bool {
    path.len() >= base.len() && path.iter().zip(base).all(|(a, b)| same_unit(*a, *b))
}

fn within(path: &[u16], base: &[u16]) -> bool {
    path.len() > base.len() && path[base.len()] == SEP && same_prefix(path, base)
}

fn same_or_within(path: &[u16], base: &[u16]) -> bool {
    (path.len() == base.len() && same_prefix(path, base)) || within(path, base)
}

#[derive(Clone)]
pub struct PinnedDir {
    path: PathBuf,
    pins: Vec<Arc<File>>,
}

pub(super) struct DirectoryCleanup {
    path: PathBuf,
    original: File,
}

impl DirectoryCleanup {
    pub(super) fn path(&self) -> &Path { &self.path }

    pub(super) fn pin(&self) -> io::Result<PinnedDir> {
        let dir = PinnedDir::open(&self.path)?;
        if file_identity(dir.handle())? != file_identity(&self.original)? { return Err(refused_path()); }
        Ok(dir)
    }

    pub(super) fn reopen(&self) -> io::Result<(PinnedDir, PinnedDir)> {
        let parent = PinnedDir::open(self.path.parent().ok_or_else(refused_path)?)?;
        let dir = parent.deletable_child(self.path.file_name().ok_or_else(refused_path)?)?;
        if file_identity(dir.handle())? != file_identity(&self.original)? { return Err(refused_path()); }
        ensure_default_stream(dir.handle())?;
        Ok((parent, dir))
    }

    pub(super) fn remove(self) -> io::Result<()> {
        self.reopen()?.1.remove()
    }
}

fn refused_path() -> io::Error {
    io::Error::other("changed")
}

fn child_name(name: &OsStr) -> io::Result<()> {
    let mut parts = Path::new(name).components();
    if !matches!(parts.next(), Some(Component::Normal(_))) || parts.next().is_some() || name.as_encoded_bytes().contains(&b':') {
        return Err(refused_path());
    }
    Ok(())
}

fn copy_basic_info(from: &File, to: &File) -> io::Result<()> {
    const PLAIN_ATTRIBUTES: u32 = 0x1 | 0x2 | 0x4 | 0x20 | 0x100 | 0x2000;
    let mut info = FILE_BASIC_INFO::default();
    let size = std::mem::size_of::<FILE_BASIC_INFO>() as u32;
    unsafe { GetFileInformationByHandleEx(HANDLE(from.as_raw_handle()), FileBasicInfo, (&mut info as *mut FILE_BASIC_INFO).cast(), size) }
        .map_err(windows_error)?;
    info.FileAttributes &= PLAIN_ATTRIBUTES;
    if info.FileAttributes == 0 {
        info.FileAttributes = 0x80;
    }
    info.ChangeTime = 0;
    unsafe { SetFileInformationByHandle(HANDLE(to.as_raw_handle()), FileBasicInfo, (&info as *const FILE_BASIC_INFO).cast(), size) }
        .map_err(windows_error)
}

pub(super) fn has_header(file: &mut File, header: &[u8]) -> io::Result<bool> {
    if linked_file_identity(file)?.is_some() { return Ok(false); }
    ensure_default_stream(file)?;
    starts_with(file, header)
}

pub(super) fn starts_with(file: &mut File, header: &[u8]) -> io::Result<bool> {
    let mut bytes = Vec::with_capacity(header.len());
    file.take(header.len() as u64).read_to_end(&mut bytes)?;
    file.rewind()?;
    Ok(bytes == header)
}

pub(super) fn ensure_default_stream(file: &File) -> io::Result<()> {
    use windows::Win32::Foundation::{ERROR_HANDLE_EOF, ERROR_INSUFFICIENT_BUFFER, ERROR_MORE_DATA};
    use windows::Win32::Storage::FileSystem::{FILE_STREAM_INFO, FileStreamInfo, GetVolumeInformationByHandleW};

    #[repr(C)]
    #[derive(Default)]
    struct StreamRecord {
        next: u32,
        name_bytes: u32,
        sizes: [i64; 2],
        name: [u16; 8],
    }
    const { assert!(std::mem::offset_of!(StreamRecord, name) == std::mem::offset_of!(FILE_STREAM_INFO, StreamName)); }
    const NAMED_STREAMS: u32 = 0x0004_0000;
    let handle = HANDLE(file.as_raw_handle());
    let mut record = StreamRecord::default();
    let extra = || io::Error::new(io::ErrorKind::Unsupported, "This item contains additional file streams.");
    match unsafe { GetFileInformationByHandleEx(handle, FileStreamInfo, (&raw mut record).cast(), std::mem::size_of_val(&record) as u32) } {
        Ok(()) => {
            let primary = record.name_bytes == 14 && record.name[..7].iter().copied().eq("::$DATA".encode_utf16());
            if record.next == 0 && (primary || record.name_bytes == 0) { Ok(()) } else { Err(extra()) }
        }
        Err(error) if error.code() == ERROR_HANDLE_EOF.to_hresult() => Ok(()),
        Err(error) if error.code() == ERROR_MORE_DATA.to_hresult() || error.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult() => Err(extra()),
        Err(error) => {
            let mut flags = 0;
            unsafe { GetVolumeInformationByHandleW(handle, None, None, None, Some(&mut flags), None) }.map_err(windows_error)?;
            if flags & NAMED_STREAMS == 0 { Ok(()) } else { Err(windows_error(error)) }
        }
    }
}

fn windows_error(error: windows::core::Error) -> io::Error {
    io::Error::from_raw_os_error(error.code().0 & 0xffff)
}

pub(super) type FileIdentity = (u64, [u8; 16]);

pub(super) fn revision(file: &File) -> io::Result<(FileIdentity, FileRevision)> {
    Ok((file_identity(file)?, FileRevision::of(&file.metadata()?)))
}

pub(super) fn file_identity(file: &File) -> io::Result<FileIdentity> {
    identity(HANDLE(file.as_raw_handle()))
}

fn identity(handle: HANDLE) -> io::Result<FileIdentity> {
    let mut info = FILE_ID_INFO::default();
    unsafe { GetFileInformationByHandleEx(handle, FileIdInfo, (&mut info as *mut FILE_ID_INFO).cast(),
        std::mem::size_of::<FILE_ID_INFO>() as u32) }.map_err(windows_error)?;
    Ok((info.VolumeSerialNumber, info.FileId.Identifier))
}

fn link_count(file: &File) -> io::Result<u32> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }.map_err(windows_error)?;
    Ok(info.nNumberOfLinks)
}

pub(super) fn linked_file_identity(file: &File) -> io::Result<Option<FileIdentity>> {
    if link_count(file)? > 1 { file_identity(file).map(Some) } else { Ok(None) }
}

pub(super) fn remove_open_file(file: File) -> io::Result<()> {
    dispose(&file, false)
}

fn handle_is_child(file: &File, parent: &File) -> bool {
    let (Some(path), Some(base)) = (final_path(file), final_path(parent)) else { return false };
    path.iter().rposition(|&c| c == SEP).is_some_and(|end| path[..end].len() == base.len() && same_prefix(&path[..end], &base))
}

fn validate_plain(file: &File, parent: Option<&File>, accepts: impl FnOnce(&fs::Metadata) -> bool) -> io::Result<()> {
    let meta = file.metadata()?;
    if !accepts(&meta) || attrs_reparse(meta.file_attributes()) || parent.is_some_and(|p| !handle_is_child(file, p)) {
        return Err(refused_path());
    }
    Ok(())
}

pub(super) fn dos_path(file: &File) -> Option<PathBuf> {
    let text = String::from_utf16_lossy(&final_path(file)?);
    if text.starts_with("\\\\?\\UNC\\") {
        return None;
    }
    let clean = text.strip_prefix("\\\\?\\").unwrap_or(&text);
    if clean.starts_with("\\\\") || clean.contains(['"', '\r', '\n', '\0']) {
        return None;
    }
    local_drive_path(clean).then(|| PathBuf::from(clean))
}

fn private_users() -> io::Result<Vec<String>> {
    Ok(vec![super::sys::user_sid()?])
}

pub(super) fn sid_string(sid: windows::Win32::Security::PSID) -> Option<String> {
    use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows::core::PWSTR;
    if sid.0.is_null() { return None; }
    let mut text = PWSTR::null();
    if unsafe { ConvertSidToStringSidW(sid, &mut text) }.is_err() { return None; }
    let _guard = LocalMem(HLOCAL(text.0.cast()));
    unsafe { text.to_string() }.ok()
}

pub(super) const TRUSTED_INSTALLER_SID: &str = "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464";

pub(super) fn is_privileged_sid(name: &str) -> bool {
    matches!(name, "S-1-5-18" | "S-1-5-32-544" | TRUSTED_INSTALLER_SID)
}

const WRITE_MASK: u32 = 0x0000_0002 | 0x0000_0004 | 0x0000_0010 | 0x0000_0040 | 0x0000_0100
    | 0x0001_0000 | 0x0004_0000 | 0x0008_0000 | 0x1000_0000 | 0x4000_0000;
const SHARED_DIR_WRITE_MASK: u32 = 0x0000_0040 | 0x0001_0000 | 0x0004_0000 | 0x0008_0000 | 0x1000_0000 | 0x4000_0000;

fn admin_only_descriptor(descriptor: windows::Win32::Security::PSECURITY_DESCRIPTOR, write_mask: u32) -> bool {
    use windows::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER, GetAce, GetSecurityDescriptorDacl, GetSecurityDescriptorOwner,
        IsValidAcl, IsValidSecurityDescriptor, PSID,
    };
    use windows::core::BOOL;
    const INHERIT_ONLY_ACE: u8 = 0x08;
    if descriptor.0.is_null() || !unsafe { IsValidSecurityDescriptor(descriptor) }.as_bool() {
        return false;
    }
    let mut owner = PSID::default();
    let mut defaulted = BOOL(0);
    if unsafe { GetSecurityDescriptorOwner(descriptor, &mut owner, &mut defaulted) }.is_err()
        || !sid_string(owner).is_some_and(|name| is_privileged_sid(&name))
    {
        return false;
    }
    let mut present = BOOL(0);
    let mut acl = std::ptr::null_mut();
    if unsafe { GetSecurityDescriptorDacl(descriptor, &mut present, &mut acl, &mut defaulted) }.is_err()
        || !present.as_bool() || acl.is_null() || !unsafe { IsValidAcl(acl) }.as_bool()
    {
        return false;
    }
    for index in 0..unsafe { (*acl).AceCount } {
        let mut raw = std::ptr::null_mut();
        if unsafe { GetAce(acl, index as u32, &mut raw) }.is_err() || raw.is_null() {
            return false;
        }
        let header = unsafe { &*raw.cast::<ACE_HEADER>() };
        if header.AceType == 1 {
            continue;
        }
        if header.AceType != 0 || (header.AceSize as usize) < std::mem::size_of::<ACCESS_ALLOWED_ACE>() {
            return false;
        }
        let ace = unsafe { &*raw.cast::<ACCESS_ALLOWED_ACE>() };
        let Some(name) = sid_string(PSID((&raw const ace.SidStart).cast_mut().cast())) else { return false };
        if is_privileged_sid(&name) {
            continue;
        }
        if name == "S-1-3-0" && header.AceFlags & INHERIT_ONLY_ACE != 0 {
            continue;
        }
        if ace.Mask & write_mask != 0 {
            return false;
        }
    }
    true
}

fn reopen_for_security(file: &File, access: u32) -> io::Result<File> {
    let dir = file.metadata()?.is_dir();
    if let Ok(reopened) = reopen_flags(file, access | READ_ATTRIBUTES, SHARE_ALL, dir) {
        return Ok(reopened);
    }
    let path = PathBuf::from(OsString::from_wide(&final_path(file).ok_or_else(refused_path)?));
    let opened = open_opts(access | READ_ATTRIBUTES, SHARE_ALL, dir).open(path)?;
    if file_identity(&opened)? != file_identity(file)? {
        return Err(refused_path());
    }
    Ok(opened)
}

fn admin_only_handle_with_mask(file: &File, write_mask: u32) -> bool {
    use windows::Win32::Security::Authorization::{GetSecurityInfo, SE_FILE_OBJECT};
    use windows::Win32::Security::{DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR};
    if !volume_keeps_acls(file) { return false; }
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    let direct = unsafe {
        GetSecurityInfo(HANDLE(file.as_raw_handle()), SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | OWNER_SECURITY_INFORMATION, None, None, None, None, Some(&mut descriptor))
    };
    let status = if direct.is_ok() {
        direct
    } else {
        let _guard = LocalMem(HLOCAL(descriptor.0));
        descriptor = PSECURITY_DESCRIPTOR::default();
        let Ok(handle) = reopen_for_security(file, READ_CONTROL) else { return false };
        let res = unsafe {
            GetSecurityInfo(HANDLE(handle.as_raw_handle()), SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | OWNER_SECURITY_INFORMATION, None, None, None, None, Some(&mut descriptor))
        };
        drop(handle);
        res
    };
    let _guard = LocalMem(HLOCAL(descriptor.0));
    status.is_ok() && !descriptor.0.is_null() && admin_only_descriptor(descriptor, write_mask)
}

fn dacl_grants_admin_delete(descriptor: windows::Win32::Security::PSECURITY_DESCRIPTOR) -> bool {
    use windows::Win32::Security::{ACCESS_ALLOWED_ACE, ACCESS_DENIED_ACE, ACE_HEADER, ACL, GetAce, GetSecurityDescriptorDacl, IsValidAcl, IsValidSecurityDescriptor, PSID};
    use windows::core::BOOL;
    const INHERIT_ONLY_ACE: u8 = 0x08;
    if descriptor.0.is_null() || !unsafe { IsValidSecurityDescriptor(descriptor) }.as_bool() {
        return false;
    }
    let mut present = BOOL(0);
    let mut defaulted = BOOL(0);
    let mut acl: *mut ACL = std::ptr::null_mut();
    if unsafe { GetSecurityDescriptorDacl(descriptor, &mut present, &mut acl, &mut defaulted) }.is_err() {
        return false;
    }
    if !present.as_bool() || acl.is_null() {
        return true;
    }
    if !unsafe { IsValidAcl(acl) }.as_bool() {
        return false;
    }
    let expand = |mask: u32| if mask & 0x1000_0000 != 0 { mask | DELETE } else { mask };
    let is_member = |sid: &str| matches!(sid, "S-1-5-32-544" | "S-1-1-0" | "S-1-5-11" | "S-1-5-32-545");
    let mut allowed = 0u32;
    let mut denied = 0u32;
    for index in 0..unsafe { (*acl).AceCount } {
        let mut raw = std::ptr::null_mut();
        if unsafe { GetAce(acl, index as u32, &mut raw) }.is_err() || raw.is_null() {
            return false;
        }
        let header = unsafe { &*raw.cast::<ACE_HEADER>() };
        if header.AceFlags & INHERIT_ONLY_ACE != 0 {
            continue;
        }
        match header.AceType {
            1 => {
                if (header.AceSize as usize) < std::mem::size_of::<ACCESS_DENIED_ACE>() {
                    return false;
                }
                let ace = unsafe { &*raw.cast::<ACCESS_DENIED_ACE>() };
                let Some(name) = sid_string(PSID((&raw const ace.SidStart).cast_mut().cast())) else { return false };
                if is_member(&name) {
                    denied |= expand(ace.Mask);
                }
            }
            0 => {
                if (header.AceSize as usize) < std::mem::size_of::<ACCESS_ALLOWED_ACE>() {
                    return false;
                }
                let ace = unsafe { &*raw.cast::<ACCESS_ALLOWED_ACE>() };
                if let Some(name) = sid_string(PSID((&raw const ace.SidStart).cast_mut().cast())) && is_member(&name) {
                    allowed |= expand(ace.Mask) & !denied;
                }
            }
            6 | 10 | 12 => return false,
            _ => {}
        }
    }
    allowed & DELETE != 0
}

pub(super) fn admin_can_delete_handle(file: &File) -> bool {
    use windows::Win32::Security::Authorization::{GetSecurityInfo, SE_FILE_OBJECT};
    use windows::Win32::Security::{DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR};
    if !volume_keeps_acls(file) { return true; }
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    let direct = unsafe {
        GetSecurityInfo(HANDLE(file.as_raw_handle()), SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION, None, None, None, None, Some(&mut descriptor))
    };
    let status = if direct.is_ok() {
        direct
    } else {
        let _guard = LocalMem(HLOCAL(descriptor.0));
        descriptor = PSECURITY_DESCRIPTOR::default();
        let Ok(handle) = reopen_for_security(file, READ_CONTROL) else { return false };
        let res = unsafe {
            GetSecurityInfo(HANDLE(handle.as_raw_handle()), SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION, None, None, None, None, Some(&mut descriptor))
        };
        drop(handle);
        res
    };
    let _guard = LocalMem(HLOCAL(descriptor.0));
    status.is_ok() && !descriptor.0.is_null() && dacl_grants_admin_delete(descriptor)
}

pub(super) fn is_admin_only_handle(file: &File) -> bool {
    admin_only_handle_with_mask(file, WRITE_MASK)
}

pub(super) fn handle_owner_sid(file: &File) -> Option<String> {
    use windows::Win32::Security::Authorization::{GetSecurityInfo, SE_FILE_OBJECT};
    use windows::Win32::Security::{OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID};
    let mut owner = PSID::default();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    let direct = unsafe {
        GetSecurityInfo(HANDLE(file.as_raw_handle()), SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION, Some(&mut owner), None, None, None, Some(&mut descriptor))
    };
    let status = if direct.is_ok() {
        direct
    } else {
        let _guard = LocalMem(HLOCAL(descriptor.0));
        owner = PSID::default();
        descriptor = PSECURITY_DESCRIPTOR::default();
        let handle = reopen_for_security(file, READ_CONTROL).ok()?;
        let res = unsafe {
            GetSecurityInfo(HANDLE(handle.as_raw_handle()), SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION, Some(&mut owner), None, None, None, Some(&mut descriptor))
        };
        drop(handle);
        res
    };
    let _guard = LocalMem(HLOCAL(descriptor.0));
    if status.is_err() || descriptor.0.is_null() { return None; }
    sid_string(owner)
}

pub(super) fn is_admin_only_file(dir: &PinnedDir, file: &File) -> bool {
    dir.is_admin_only() && is_admin_only_handle(file)
}

pub(super) fn is_admin_only_task(dir: &PinnedDir, root: &Path, file: &File) -> bool {
    norm_key(root).is_some_and(|root| admin_only_pins(dir, file, |key| key == root || key_within(key, &root)))
}

pub(super) fn is_admin_only_below(dir: &PinnedDir, root: &Path, file: &File) -> bool {
    let (Some(root), Some(own)) = (norm_key(root), final_path(dir.handle()).map(|p| dos_key(&p))) else { return false };
    key_within(&own, &root) && admin_only_pins(dir, file, |key| key == root)
}

fn admin_only_pins(dir: &PinnedDir, file: &File, shared: impl Fn(&str) -> bool) -> bool {
    dir.keeps_acls() && dir.pins.len() >= 2 && is_admin_only_handle(file) && dir.pins.iter().skip(1).all(|pin| {
        final_path(pin).map(|p| dos_key(&p))
            .is_some_and(|key| admin_only_handle_with_mask(pin, if shared(&key) { SHARED_DIR_WRITE_MASK } else { WRITE_MASK }))
    })
}

pub(super) fn path_owner_sid(path: &Path) -> Option<String> {
    let (parent, name) = split_parent(path).ok()?;
    handle_owner_sid(&PinnedDir::open(parent).ok()?.read_file(name).ok()?)
}

pub(super) fn is_admin_only_path(path: &Path) -> bool {
    let Ok((parent, name)) = split_parent(path) else { return false };
    let Ok(dir) = PinnedDir::open(parent) else { return false };
    let Ok(file) = dir.read_file(name) else { return false };
    is_admin_only_file(&dir, &file)
}

fn private_sd() -> io::Result<(LocalMem, windows::Win32::Security::PSECURITY_DESCRIPTOR)> {
    use windows::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
    use windows::Win32::Security::PSECURITY_DESCRIPTOR;
    let users: String = private_users()?.iter().map(|sid| format!("(A;OICI;FA;;;{})", sid)).collect();
    let text: Vec<u16> = format!("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA){}", users).encode_utf16().chain([0]).collect();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(PCWSTR(text.as_ptr()), 1, &mut descriptor, None) }.map_err(io::Error::other)?;
    Ok((LocalMem(HLOCAL(descriptor.0)), descriptor))
}

pub(super) fn create_dir_private(path: &Path) -> io::Result<bool> {
    use windows::Win32::Foundation::ERROR_ALREADY_EXISTS;
    use windows::Win32::Security::SECURITY_ATTRIBUTES;
    use windows::Win32::Storage::FileSystem::CreateDirectoryW;
    use windows::core::BOOL;
    let (_guard, descriptor) = private_sd()?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: BOOL(0),
    };
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    match unsafe { CreateDirectoryW(PCWSTR(wide.as_ptr()), Some(&attributes)) } {
        Ok(()) => Ok(true),
        Err(error) if error.code() == ERROR_ALREADY_EXISTS.to_hresult() => Ok(false),
        Err(error) => Err(windows_error(error)),
    }
}

fn private_descriptor(descriptor: windows::Win32::Security::PSECURITY_DESCRIPTOR, users: &[String], protected: bool) -> bool {
    use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER, GetAce, GetSecurityDescriptorControl, GetSecurityDescriptorDacl,
        GetSecurityDescriptorOwner, IsValidAcl, IsValidSecurityDescriptor, PSID, SE_DACL_PROTECTED,
    };
    use windows::core::{BOOL, PWSTR};
    if descriptor.0.is_null() || !unsafe { IsValidSecurityDescriptor(descriptor) }.as_bool() {
        return false;
    }
    let allowed = |sid: PSID| {
        if sid.0.is_null() { return false; }
        let mut text = PWSTR::null();
        if unsafe { ConvertSidToStringSidW(sid, &mut text) }.is_err() { return false; }
        let _guard = LocalMem(HLOCAL(text.0.cast()));
        unsafe { text.to_string() }.is_ok_and(|name| name == "S-1-5-18" || name == "S-1-5-32-544" || users.contains(&name))
    };
    let mut control = 0;
    let mut revision = 0;
    if unsafe { GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) }.is_err()
        || (protected && control & SE_DACL_PROTECTED.0 == 0) {
        return false;
    }
    let mut owner = PSID::default();
    let mut defaulted = BOOL(0);
    if unsafe { GetSecurityDescriptorOwner(descriptor, &mut owner, &mut defaulted) }.is_err() || !allowed(owner) {
        return false;
    }
    let mut present = BOOL(0);
    let mut acl = std::ptr::null_mut();
    if unsafe { GetSecurityDescriptorDacl(descriptor, &mut present, &mut acl, &mut defaulted) }.is_err()
        || !present.as_bool() || acl.is_null() || !unsafe { IsValidAcl(acl) }.as_bool() {
        return false;
    }
    for index in 0..unsafe { (*acl).AceCount } {
        let mut raw = std::ptr::null_mut();
        if unsafe { GetAce(acl, index as u32, &mut raw) }.is_err() || raw.is_null() {
            return false;
        }
        let header = unsafe { &*raw.cast::<ACE_HEADER>() };
        if header.AceType == 1 {
            continue;
        }
        if header.AceType != 0 || (header.AceSize as usize) < std::mem::size_of::<ACCESS_ALLOWED_ACE>() {
            return false;
        }
        let ace = unsafe { &*raw.cast::<ACCESS_ALLOWED_ACE>() };
        if !allowed(PSID((&raw const ace.SidStart).cast_mut().cast())) {
            return false;
        }
    }
    true
}

fn check_security(file: &File, check: impl FnOnce(windows::Win32::Security::PSECURITY_DESCRIPTOR) -> bool) -> bool {
    use windows::Win32::Security::Authorization::{GetSecurityInfo, SE_FILE_OBJECT};
    use windows::Win32::Security::{DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR};
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    let status = unsafe { GetSecurityInfo(HANDLE(file.as_raw_handle()), SE_FILE_OBJECT, DACL_SECURITY_INFORMATION | OWNER_SECURITY_INFORMATION, None, None, None, None, Some(&mut descriptor)) };
    let _guard = LocalMem(HLOCAL(descriptor.0));
    status.is_ok() && !descriptor.0.is_null() && check(descriptor)
}

impl PinnedDir {
    pub fn open(path: &Path) -> io::Result<Self> {
        Self::walk(path, false, false, SHARE_READ, None)
    }

    pub fn open_shared(path: &Path) -> io::Result<Self> {
        Self::walk(path, false, false, SHARE_READ | SHARE_WRITE, None)
    }

    pub fn create(path: &Path) -> io::Result<Self> {
        Self::walk(path, true, false, SHARE_READ, None)
    }

    pub fn create_private(path: &Path) -> io::Result<Self> {
        Self::migration_destination(path, &mut Vec::new())
    }

    pub(super) fn migration_destination(path: &Path, created: &mut Vec<DirectoryCleanup>) -> io::Result<Self> {
        let start = created.len();
        let dir = Self::walk(path, true, true, SHARE_READ, Some(created))?;
        dir.into_private(&created[start..])
    }

    pub(super) fn migration_child(&self, name: &OsStr, created: &mut Vec<DirectoryCleanup>) -> io::Result<Self> {
        let start = created.len();
        let dir = self.clone().for_rename()?.descend(name, true, true, READ_ATTRIBUTES, SHARE_READ, Some(created))?;
        dir.into_private(&created[start..])
    }

    pub(super) fn is_admin_only(&self) -> bool {
        self.keeps_acls() && self.pins.len() >= 2 && self.pins.iter().skip(1).all(|pin| is_admin_only_handle(pin))
    }

    pub(super) fn check_streams(&self) -> io::Result<()> {
        ensure_default_stream(self.handle())
    }

    pub(super) fn migration_directory(&self) -> io::Result<DirectoryCleanup> {
        self.check_streams()?;
        self.cleanup_guard()
    }

    fn cleanup_guard(&self) -> io::Result<DirectoryCleanup> {
        Ok(DirectoryCleanup { path: self.path.clone(), original: open_opts(0, SHARE_ALL, true).open(&self.path)? })
    }

    fn walk(path: &Path, create: bool, private_leaf: bool, leaf: u32, mut created: Option<&mut Vec<DirectoryCleanup>>) -> io::Result<Self> {
        let parts = path.components();
        if !path.is_absolute() || (create && parts.clone().any(|part| matches!(part, Component::ParentDir | Component::CurDir))) {
            return Err(refused_path());
        }
        let normal_count = parts.clone().filter(|part| matches!(part, Component::Normal(_))).count();
        let mut seen = 0;
        let mut current = PathBuf::new();
        let mut dir = None;
        for part in parts {
            match part {
                Component::Prefix(p) => {
                    use std::path::Prefix;
                    if !matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_) | Prefix::UNC(..) | Prefix::VerbatimUNC(..)) {
                        return Err(refused_path());
                    }
                    current.push(p.as_os_str());
                }
                Component::RootDir => {
                    current.push("\\");
                    let file = Self::pin(&current, None, READ_ATTRIBUTES, if normal_count == 0 { leaf } else { SHARE_READ | SHARE_WRITE })?;
                    dir = Some(Self { path: std::mem::take(&mut current), pins: vec![Arc::new(file)] });
                }
                Component::Normal(name) => {
                    seen += 1;
                    let private = private_leaf && seen == normal_count;
                    let share = if seen == normal_count { leaf } else { SHARE_READ | SHARE_WRITE };
                    dir = Some(dir.ok_or_else(refused_path)?.descend(name, create, private, READ_ATTRIBUTES, share, created.as_deref_mut())?);
                }
                _ => return Err(refused_path()),
            }
        }
        dir.ok_or_else(refused_path)
    }

    fn pin(path: &Path, parent: Option<&File>, access: u32, share: u32) -> io::Result<File> {
        let file = open_opts(access | LIST_DIRECTORY, share, true).open(path)
            .map_err(|e| io::Error::new(e.kind(), format!("{}: {}", path.display(), e)))?;
        validate_plain(&file, parent, fs::Metadata::is_dir)?;
        Ok(file)
    }

    pub fn path(&self) -> &Path { &self.path }

    pub(super) fn keeps_acls(&self) -> bool {
        volume_keeps_acls(self.handle())
    }

    fn security_handle(&self, access: u32) -> io::Result<File> {
        let file = open_opts(access | READ_CONTROL | READ_ATTRIBUTES, SHARE_ALL, true).open(&self.path)?;
        if file_identity(&file)? != file_identity(self.handle())? { return Err(refused_path()); }
        Ok(file)
    }

    pub fn make_private(&self) -> io::Result<()> {
        use windows::Win32::Security::{DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, SetKernelObjectSecurity};
        if !self.keeps_acls() { return Ok(()); }
        let (_guard, descriptor) = private_sd()?;
        let handle = self.security_handle(WRITE_DAC)?;
        unsafe { SetKernelObjectSecurity(HANDLE(handle.as_raw_handle()), DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION, descriptor) }.map_err(windows_error)
    }

    fn grants_only_user(&self, protected: bool) -> bool {
        let (Ok(users), Ok(handle)) = (private_users(), self.security_handle(0)) else { return false };
        check_security(&handle, |descriptor| private_descriptor(descriptor, &users, protected))
    }

    pub fn is_private(&self) -> bool { self.grants_only_user(true) }

    pub(super) fn inherits_access(&self) -> bool {
        use windows::Win32::Security::{GetSecurityDescriptorControl, SE_DACL_PROTECTED};
        self.security_handle(0).is_ok_and(|handle| check_security(&handle, |descriptor| {
            let (mut control, mut revision) = (0, 0);
            unsafe { GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) }.is_ok() && control & SE_DACL_PROTECTED.0 == 0
        }))
    }

    fn file_for_user(&self, file: &File, protected: bool) -> bool {
        if !self.keeps_acls() || !self.grants_only_user(protected) || self.plain_child(file).is_err() { return false; }
        private_users().is_ok_and(|users| check_security(file, |descriptor| private_descriptor(descriptor, &users, false)))
    }

    pub fn private_to_user(&self, file: &File) -> bool { self.file_for_user(file, true) }

    pub(super) fn closed_to_others(&self, file: &File) -> bool { self.file_for_user(file, false) }

    pub(super) fn identity(&self) -> io::Result<FileIdentity> {
        file_identity(self.handle())
    }

    pub(super) fn hold_for_publish(self) -> io::Result<Self> {
        let mut held = Vec::with_capacity(self.pins.len());
        for (path, pin) in self.path.ancestors().zip(self.pins.iter().rev()) {
            let file = open_opts(READ_ATTRIBUTES | LIST_DIRECTORY, SHARE_READ | SHARE_WRITE, true).open(path)?;
            if file_identity(&file)? != file_identity(pin)? { return Err(refused_path()); }
            held.push(Arc::new(file));
        }
        if held.len() != self.pins.len() { return Err(refused_path()); }
        held.reverse();
        Ok(Self { path: self.path, pins: held })
    }

    pub(super) fn handle(&self) -> &File {
        self.pins.last().unwrap()
    }

    pub fn child(&self, name: &OsStr, create: bool) -> io::Result<Self> {
        self.clone().for_rename()?.descend(name, create, false, READ_ATTRIBUTES, SHARE_READ, None)
    }

    pub fn private_child(&self, name: &OsStr) -> io::Result<Self> {
        if self.is_private() && self.has_plain_entry(name)? {
            let dir = self.child(name, false)?;
            if !dir.is_private() && dir.grants_only_user(false) { dir.make_private()?; }
        }
        self.migration_child(name, &mut Vec::new())
    }

    pub(super) fn require_private(self) -> io::Result<Self> {
        self.into_private(&[])
    }

    fn into_private(self, created: &[DirectoryCleanup]) -> io::Result<Self> {
        if self.keeps_acls() && !self.is_private() {
            if !created.last().is_some_and(|dir| dir.path() == self.path()) {
                return Err(io::Error::other("sharedfolder"));
            }
            self.make_private()?;
        }
        Ok(self)
    }

    pub fn deletable_child(&self, name: &OsStr) -> io::Result<Self> {
        self.clone().for_rename()?.descend(name, false, false, READ_ATTRIBUTES | DELETE, SHARE_READ, None)
    }

    pub fn under(&self, path: &Path) -> io::Result<Self> {
        let rest = path.strip_prefix(&self.path).map_err(|_| refused_path())?;
        let mut dir = self.clone().for_rename()?;
        for part in rest.components() {
            match part {
                Component::Normal(name) => dir = dir.descend(name, false, false, READ_ATTRIBUTES, SHARE_READ | SHARE_WRITE, None)?,
                _ => return Err(refused_path()),
            }
        }
        Ok(dir)
    }

    pub fn hold_child_dir(&self, name: &OsStr) -> io::Result<File> {
        child_name(name)?;
        let file = open_opts(READ_ATTRIBUTES, SHARE_ALL, true).open(self.path.join(name))?;
        validate_plain(&file, Some(self.handle()), fs::Metadata::is_dir)?;
        Ok(file)
    }

    fn descend(mut self, name: &OsStr, create: bool, private: bool, access: u32, share: u32, created: Option<&mut Vec<DirectoryCleanup>>) -> io::Result<Self> {
        child_name(name)?;
        self.path.push(name);
        let made = if create && private {
            create_dir_private(&self.path)?
        } else if create {
            match fs::create_dir(&self.path) {
                Ok(()) => true,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => false,
                Err(error) => return Err(error),
            }
        } else { false };
        let file = Self::pin(&self.path, Some(self.handle()), access, share)?;
        self.pins.push(Arc::new(file));
        if made && let Some(created) = created { created.push(self.cleanup_guard()?); }
        Ok(self)
    }

    pub fn read_file(&self, name: &OsStr) -> io::Result<File> {
        child_name(name)?;
        let file = open_opts(GENERIC_READ.0, SHARE_READ, false).open(self.path.join(name))?;
        self.plain_child(&file)?;
        Ok(file)
    }

    pub fn has_plain_entry(&self, name: &OsStr) -> io::Result<bool> {
        child_name(name)?;
        let file = match open_opts(READ_ATTRIBUTES, SHARE_READ, true).open(self.path.join(name)) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
        };
        validate_plain(&file, Some(self.handle()), |meta| meta.is_file() || meta.is_dir())?;
        Ok(true)
    }

    pub(super) fn open_for_update(&self, name: &OsStr) -> io::Result<File> {
        child_name(name)?;
        let file = open_opts(GENERIC_READ.0 | GENERIC_WRITE.0, SHARE_READ, false).open(self.path.join(name))?;
        self.plain_child(&file)?;
        if link_count(&file)? != 1 { return Err(refused_path()); }
        Ok(file)
    }

    pub(super) fn for_rename(mut self) -> io::Result<Self> {
        let directory = open_opts(READ_ATTRIBUTES | LIST_DIRECTORY, SHARE_READ | SHARE_WRITE, true).open(&self.path)?;
        if file_identity(&directory)? != file_identity(self.handle())? {
            return Err(refused_path());
        }
        *self.pins.last_mut().unwrap() = Arc::new(directory);
        Ok(self)
    }

    pub(super) fn rename_new(&self, file: &File, name: &OsStr) -> io::Result<()> {
        child_name(name)?;
        self.plain_child(file)?;
        rename_open(file, &copy_path(self, name)?, false)
    }

    pub(super) fn rename_child(&self, dir: &Self, name: &OsStr) -> io::Result<()> {
        child_name(name)?;
        validate_plain(dir.handle(), Some(self.handle()), fs::Metadata::is_dir)?;
        rename_open(dir.handle(), &copy_path(self, name)?, false)
    }

    pub(super) fn replace_file(mut self, name: &OsStr, contents: &[u8]) -> io::Result<()> {
        if self.has_plain_entry(name)? {
            ensure_default_stream(&self.read_file(name)?)?;
        }
        self = self.for_rename()?;
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let staging = format!(".wisping-replace-{}-{}.tmp", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        let destination = copy_path(&self, name)?;
        let mut copy = self.pending_file(staging.as_ref(), |file| {
            Self::write_verified(file, contents)?;
            rename_open(file, &destination, true)
        })?;
        copy.commit();
        Ok(())
    }

    pub(super) fn write_verified(file: &mut File, contents: &[u8]) -> io::Result<()> {
        file.write_all(contents)?;
        file.sync_all()?;
        file.seek(SeekFrom::Start(0))?;
        let mut confirmed = Vec::new();
        file.take((contents.len() as u64).saturating_add(1)).read_to_end(&mut confirmed)?;
        if confirmed != contents { return Err(io::Error::other("replacement file failed verification")); }
        Ok(())
    }

    pub(super) fn migration_source(&self, name: &OsStr) -> io::Result<File> {
        child_name(name)?;
        let file = open_opts(GENERIC_READ.0, SHARE_READ | SHARE_DELETE, false).open(self.path.join(name))?;
        self.plain_child(&file)?;
        ensure_default_stream(&file)?;
        Ok(file)
    }

    pub(super) fn copy_from(&self, name: &OsStr, source: &mut File) -> io::Result<PendingCopy> {
        self.pending_file(name, |file| restore_contents(source, file))
    }

    pub(super) fn write_new_file(&self, name: &OsStr, contents: &[u8]) -> io::Result<()> {
        self.pending_file(name, |file| { file.write_all(contents)?; file.sync_all() })?.commit();
        Ok(())
    }

    pub(super) fn probe_write(&self, name: &OsStr) -> io::Result<()> {
        let mut probe = self.pending_file(name, |_| Ok(()))?;
        probe.discard()?;
        probe.commit();
        Ok(())
    }

    pub(super) fn pending_file(&self, name: &OsStr, write: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<PendingCopy> {
        child_name(name)?;
        let file = open_opts(GENERIC_READ.0 | GENERIC_WRITE.0 | DELETE, 0, false).create_new(true).open(self.path.join(name))?;
        let mut copy = PendingCopy { file, remove_on_drop: true };
        if let Err(error) = self.plain_child(&copy.file).and_then(|()| write(&mut copy.file)) {
            return Err(rollback_copies([copy], error));
        }
        Ok(copy)
    }

    pub(super) fn plain_child(&self, file: &File) -> io::Result<()> {
        validate_plain(file, Some(self.handle()), fs::Metadata::is_file)
    }

    pub(super) fn open_removable_file(&self, name: &OsStr, read: bool) -> io::Result<File> {
        child_name(name)?;
        let file = open_opts(DELETE | READ_ATTRIBUTES | if read { GENERIC_READ.0 } else { 0 }, SHARE_READ, false).open(self.path.join(name))?;
        self.plain_child(&file)?;
        Ok(file)
    }

    pub fn remove_file(&self, name: &OsStr) -> io::Result<()> {
        remove_open_file(self.open_removable_file(name, false)?)
    }

    pub fn backup_and_remove_file(&self, name: &OsStr, target: &Self, kept: &OsStr, seal: impl FnOnce(&Path, &mut File, &File) -> io::Result<()>) -> io::Result<()> {
        child_name(name)?;
        child_name(kept)?;
        let mut original = open_opts(GENERIC_READ.0, SHARE_READ | SHARE_DELETE, false).open(self.path.join(name))?;
        self.plain_child(&original)?;
        ensure_default_stream(&original)?;
        if original.metadata()?.permissions().readonly() {
            return Err(io::Error::other("readonly"));
        }
        let retained = open_opts(GENERIC_READ.0 | GENERIC_WRITE.0, SHARE_READ | 2, false).create_new(true).open(target.path.join(kept))?;
        let identity_pin = reopen(&retained, 0, SHARE_ALL)?;
        let outcome = (|| -> io::Result<File> {
            target.plain_child(&retained)?;
            let mut state = CopyState {
                source: file_identity(&original)?,
                destination: file_identity(&retained)?,
                verified: false,
                error: None,
            };
            let from = copy_path(self, name)?;
            let to = copy_path(target, kept)?;
            let copied = unsafe {
                CopyFileExW(PCWSTR(from.as_ptr()), PCWSTR(to.as_ptr()), Some(copied_stream),
                    Some((&raw mut state).cast()), None, COPY_FILE_COPY_SYMLINK)
            }.map_err(windows_error);
            if let Some(error) = state.error { return Err(error); }
            copied?;
            if !state.verified { return Err(refused_path()); }
            retained.sync_all()?;
            drop(retained);
            let mut backup = reopen(&identity_pin, GENERIC_READ.0, SHARE_READ)?;
            target.plain_child(&backup)?;
            let path = PathBuf::from(OsString::from_wide(&final_path(&backup).ok_or_else(refused_path)?));
            if path.file_name() != Some(kept) { return Err(refused_path()); }
            let deletion = reopen(&original, DELETE | READ_ATTRIBUTES, SHARE_READ)?;
            self.plain_child(&deletion)?;
            ensure_default_stream(&deletion)?;
            ensure_default_stream(&backup)?;
            if !same_contents(&mut original, &mut backup)? {
                return Err(refused_path());
            }
            backup.seek(SeekFrom::Start(0))?;
            seal(&path, &mut backup, &original)?;
            Ok(deletion)
        })();
        match outcome {
            Ok(deletion) => remove_open_file(deletion),
            Err(error) => {
                if let Ok(file) = target.open_removable_file(kept, false)
                    && file_identity(&file).is_ok_and(|id| file_identity(&identity_pin).is_ok_and(|original| id == original))
                    && ensure_default_stream(&file).is_ok()
                {
                    let _ = remove_open_file(file);
                }
                Err(error)
            }
        }
    }

    pub fn restore_file(&self, name: &OsStr, from: &mut File) -> io::Result<()> {
        ensure_default_stream(from)?;
        self.copy_from(name, from)?.commit();
        Ok(())
    }

    pub fn remove(self) -> io::Result<()> {
        dispose(self.handle(), false)
    }
}

pub(super) struct PendingCopy {
    file: File,
    remove_on_drop: bool,
}

impl PendingCopy {
    pub(super) fn commit(&mut self) {
        self.remove_on_drop = false;
    }

    fn discard(&self) -> io::Result<()> {
        let read_only = self.file.metadata().is_ok_and(|meta| meta.permissions().readonly());
        dispose(&self.file, read_only)
    }
}

impl Drop for PendingCopy {
    fn drop(&mut self) {
        if self.remove_on_drop {
            let _ = self.discard();
        }
    }
}

pub(super) fn rollback_copies(copies: impl IntoIterator<Item = PendingCopy>, error: io::Error) -> io::Error {
    let mut failure = None;
    for mut copy in copies {
        copy.remove_on_drop = false;
        if let Err(cleanup) = copy.discard() {
            failure.get_or_insert(cleanup);
        }
    }
    if let Some(cleanup) = failure {
        io::Error::new(error.kind(), format!("{}\nCould not remove a new copy: {}", error, cleanup))
    } else {
        error
    }
}

fn restore_contents(from: &mut File, to: &mut File) -> io::Result<()> {
    io::copy(from, to)?;
    copy_basic_info(from, to)?;
    to.sync_all()
}

fn reopen(file: &File, access: u32, share: u32) -> io::Result<File> {
    reopen_flags(file, access, share, false)
}

fn reopen_flags(file: &File, access: u32, share: u32, dir: bool) -> io::Result<File> {
    let flags = OPEN_REPARSE_POINT | if dir { BACKUP_SEMANTICS } else { 0 };
    let handle = unsafe { ReOpenFile(HANDLE(file.as_raw_handle()), access, FILE_SHARE_MODE(share),
        FILE_FLAGS_AND_ATTRIBUTES(flags)) }.map_err(windows_error)?;
    Ok(unsafe { File::from_raw_handle(handle.0) })
}

struct CopyState {
    source: FileIdentity,
    destination: FileIdentity,
    verified: bool,
    error: Option<io::Error>,
}

unsafe extern "system" fn copied_stream(
    _: i64, _: i64, _: i64, _: i64, _: u32, reason: LPPROGRESS_ROUTINE_CALLBACK_REASON,
    source: HANDLE, destination: HANDLE, context: *const c_void,
) -> COPYPROGRESSROUTINE_PROGRESS {
    let state = unsafe { &mut *context.cast_mut().cast::<CopyState>() };
    if reason != CALLBACK_STREAM_SWITCH { return PROGRESS_CONTINUE; }
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if identity(source)? != state.source || identity(destination)? != state.destination {
            return Err(refused_path());
        }
        state.verified = true;
        Ok(())
    })).unwrap_or_else(|_| Err(refused_path()));
    match result {
        Ok(()) => PROGRESS_CONTINUE,
        Err(error) => { state.error = Some(error); PROGRESS_CANCEL }
    }
}

pub(in crate::engine) fn same_contents(source: &mut File, backup: &mut File) -> io::Result<bool> {
    source.seek(SeekFrom::Start(0))?;
    backup.seek(SeekFrom::Start(0))?;
    if source.metadata()?.len() != backup.metadata()?.len() { return Ok(false); }
    let mut buffer = vec![0u8; 1 << 17];
    let (left, right) = buffer.split_at_mut(1 << 16);
    loop {
        let count = source.read(left)?;
        if count == 0 { return Ok(true); }
        backup.read_exact(&mut right[..count])?;
        if left[..count] != right[..count] { return Ok(false); }
    }
}

fn rename_open(file: &File, destination: &[u16], replace: bool) -> io::Result<()> {
    use windows::Win32::Storage::FileSystem::{FILE_RENAME_INFO, FileRenameInfo};
    const OFFSET: usize = std::mem::offset_of!(FILE_RENAME_INFO, FileName);
    const {
        assert!(align_of::<usize>() >= align_of::<FILE_RENAME_INFO>());
        assert!(size_of::<FILE_RENAME_INFO>() >= OFFSET + size_of::<u16>());
    }
    let name = destination.strip_suffix(&[0]).ok_or_else(refused_path)?;
    let name_bytes = u32::try_from(std::mem::size_of_val(name)).map_err(|_| refused_path())?;
    let size = name_bytes.checked_add(size_of::<FILE_RENAME_INFO>() as u32).ok_or_else(refused_path)?;
    let mut buffer = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
    let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFO>();
    unsafe {
        (*info).Anonymous.ReplaceIfExists = replace;
        (*info).FileNameLength = name_bytes;
        let target = info.cast::<u8>().add(OFFSET).cast::<u16>();
        std::ptr::copy_nonoverlapping(destination.as_ptr(), target, destination.len());
        SetFileInformationByHandle(HANDLE(file.as_raw_handle()), FileRenameInfo, info.cast(), size)
    }.map_err(windows_error)
}

fn copy_path(directory: &PinnedDir, name: &OsStr) -> io::Result<Vec<u16>> {
    let mut path = final_path(directory.handle()).ok_or_else(refused_path)?;
    path.push(SEP);
    path.extend(name.encode_wide());
    path.push(0);
    Ok(path)
}


pub struct Fence {
    root: Vec<u16>,
    own: Vec<Vec<u16>>,
}

impl Fence {
    pub fn guard_paths(own: &[PathBuf]) -> Vec<Vec<u16>> {
        let mut guarded = Vec::new();
        for p in own {
            for flags in [OPEN_REPARSE_POINT | BACKUP_SEMANTICS, BACKUP_SEMANTICS] {
                if let Some(f) = open_with(p, READ_ATTRIBUTES, flags).ok().and_then(|f| final_path(&f)) {
                    guarded.push(f);
                }
            }
        }
        guarded
    }

    pub fn guarded(dir: &PinnedDir, guarded: &[Vec<u16>]) -> Option<Fence> {
        let root = final_path(dir.handle())?;
        if guarded.iter().any(|o| same_or_within(&root, o)) {
            return None;
        }
        Some(Fence { root, own: guarded.to_vec() })
    }

    pub fn admits(&self, path: &[u16]) -> bool {
        within(path, &self.root) && !self.own.iter().any(|o| same_or_within(path, o))
    }
}

pub enum Removal {
    Removed(u64),
    Kept,
    Gone,
    Protected,
    Failed(io::Error),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct FileRevision {
    created: u64,
    written: u64,
    bytes: u64,
}

impl FileRevision {
    pub fn of(meta: &fs::Metadata) -> Self {
        Self { created: meta.creation_time(), written: meta.last_write_time(), bytes: meta.file_size() }
    }

    fn removable(self, observed: Self, links: u32, attrs: u32) -> bool {
        links == 1 && self == observed && !attrs_reparse(attrs) && !attrs_cloud(attrs)
    }
}

#[derive(Clone, Copy)]
pub enum RemovalTarget { File { observed: FileRevision, shortcut: bool }, Directory { created: u64 } }

pub(super) type ScanSet = std::collections::HashSet<blake3::Hash>;

fn scan_key(path: &Path, file: &File, meta: &fs::Metadata) -> io::Result<blake3::Hash> {
    let (volume, id) = file_identity(file)?;
    let mut hash = blake3::Hasher::new();
    hash.update(&[u8::from(meta.is_dir())]);
    hash.update(&volume.to_le_bytes());
    hash.update(&id);
    hash.update(&meta.creation_time().to_le_bytes());
    if !meta.is_dir() {
        hash.update(&meta.last_write_time().to_le_bytes());
        hash.update(&meta.len().to_le_bytes());
    }
    hash.update(path.as_os_str().as_encoded_bytes());
    Ok(hash.finalize())
}

fn open_observed(path: &Path, dir: bool) -> io::Result<(File, fs::Metadata)> {
    let file = open_opts(READ_ATTRIBUTES, SHARE_ALL, dir).open(path)?;
    let meta = file.metadata()?;
    if meta.is_dir() != dir || attrs_reparse(meta.file_attributes()) || attrs_cloud(meta.file_attributes()) {
        return Err(refused_path());
    }
    Ok((file, meta))
}

pub(super) fn observe_dir(path: &Path, created: u64) -> io::Result<blake3::Hash> {
    let (file, meta) = open_observed(path, true)?;
    if meta.creation_time() != created { return Err(refused_path()); }
    scan_key(path, &file, &meta)
}

pub(super) fn observe_file(path: &Path, min_age_hours: u64) -> io::Result<Option<(blake3::Hash, u64)>> {
    let (file, meta) = open_observed(path, false)?;
    if link_count(&file)? > 1 || (min_age_hours > 0 && too_new(newest(&meta), min_age_hours)) { return Ok(None); }
    Ok(Some((scan_key(path, &file, &meta)?, meta.len())))
}

pub(super) fn remove_inside(path: &Path, fence: &Fence, min_age_hours: u64, target: RemovalTarget, scanned: &ScanSet) -> Removal {
    let dir = matches!(target, RemovalTarget::Directory { .. });
    let shortcut = matches!(target, RemovalTarget::File { shortcut: true, .. });
    let access = DELETE | READ_ATTRIBUTES | if shortcut { GENERIC_READ.0 } else if dir { READ_CONTROL } else { 0 };
    let open = |extra| open_opts(access | extra, SHARE_READ, dir).open(path);
    let opened = open(WRITE_ATTRIBUTES)
        .or_else(|e| if e.kind() == io::ErrorKind::PermissionDenied { open(0) } else { Err(e) });
    let file = match opened {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Removal::Gone,
        Err(e) => return Removal::Failed(e),
    };
    let meta = match file.metadata() {
        Ok(meta) => meta,
        Err(e) => return Removal::Failed(e),
    };
    let attrs = meta.file_attributes();
    if attrs_reparse(attrs) || attrs_cloud(attrs) || meta.is_dir() != dir {
        return Removal::Protected;
    }
    let unchanged = match target {
        RemovalTarget::Directory { created } => meta.creation_time() == created,
        RemovalTarget::File { observed, .. } => match link_count(&file) {
            Ok(links) if links > 1 => return Removal::Kept,
            Ok(links) => FileRevision::of(&meta).removable(observed, links, attrs),
            Err(e) => return Removal::Failed(e),
        },
    };
    if !unchanged { return Removal::Protected; }
    match scan_key(path, &file, &meta) {
        Ok(key) if scanned.contains(&key) => {}
        Ok(_) => return Removal::Protected,
        Err(error) => return Removal::Failed(error),
    }
    if min_age_hours > 0 {
        let stamp = if dir { meta.created().ok() } else { newest(&meta) };
        if too_new(stamp, min_age_hours) {
            return Removal::Kept;
        }
    }
    if !final_path(&file).is_some_and(|p| fence.admits(&p)) {
        return Removal::Protected;
    }
    if shortcut && !super::shortcuts::broken_open(path, &file) { return Removal::Kept; }
    if dir && special_security(&file) { return Removal::Kept; }
    match dispose(&file, attrs & READ_ONLY != 0) {
        Ok(()) => Removal::Removed(if dir { 0 } else { meta.len() }),
        Err(e) => Removal::Failed(e),
    }
}

fn volume_keeps_acls(file: &File) -> bool {
    use windows::Win32::Storage::FileSystem::GetVolumeInformationByHandleW;
    let mut flags = 0u32;
    unsafe { GetVolumeInformationByHandleW(HANDLE(file.as_raw_handle()), None, None, None, Some(&mut flags), None) }.is_err() || flags & PERSISTENT_ACLS != 0
}

fn special_security(file: &File) -> bool {
    use windows::Win32::Security::Authorization::{GetSecurityInfo, SE_FILE_OBJECT};
    use windows::Win32::Security::{
        ACE_HEADER, ACL, DACL_SECURITY_INFORMATION, GetAce, GetSecurityDescriptorControl, GetSecurityDescriptorDacl,
        GetSecurityDescriptorSacl, IsValidAcl, LABEL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, SE_DACL_PROTECTED,
    };
    use windows::core::BOOL;
    const INHERITED: u8 = 0x10;
    const LABEL: u8 = 0x11;
    if !volume_keeps_acls(file) { return false; }
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    let status = unsafe { GetSecurityInfo(HANDLE(file.as_raw_handle()), SE_FILE_OBJECT, DACL_SECURITY_INFORMATION | LABEL_SECURITY_INFORMATION, None, None, None, None, Some(&mut descriptor)) };
    let _guard = LocalMem(HLOCAL(descriptor.0));
    if status.is_err() || descriptor.0.is_null() { return true; }
    let mut control = 0;
    let mut revision = 0;
    if unsafe { GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) }.is_err() || control & SE_DACL_PROTECTED.0 != 0 {
        return true;
    }
    let explicit = |acl: *mut ACL, only: Option<u8>| -> Option<bool> {
        if acl.is_null() { return Some(false); }
        if !unsafe { IsValidAcl(acl) }.as_bool() { return None; }
        for index in 0..unsafe { (*acl).AceCount } {
            let mut raw = std::ptr::null_mut();
            if unsafe { GetAce(acl, index as u32, &mut raw) }.is_err() || raw.is_null() { return None; }
            let header = unsafe { &*raw.cast::<ACE_HEADER>() };
            if header.AceFlags & INHERITED == 0 && only.is_none_or(|kind| header.AceType == kind) { return Some(true); }
        }
        Some(false)
    };
    let (mut present, mut defaulted, mut acl) = (BOOL(0), BOOL(0), std::ptr::null_mut::<ACL>());
    if unsafe { GetSecurityDescriptorDacl(descriptor, &mut present, &mut acl, &mut defaulted) }.is_err()
        || !present.as_bool() || acl.is_null() || explicit(acl, None) != Some(false) {
        return true;
    }
    let (mut present, mut defaulted, mut acl) = (BOOL(0), BOOL(0), std::ptr::null_mut::<ACL>());
    if unsafe { GetSecurityDescriptorSacl(descriptor, &mut present, &mut acl, &mut defaulted) }.is_err() {
        return true;
    }
    present.as_bool() && explicit(acl, Some(LABEL)) != Some(false)
}

fn dispose(file: &File, read_only: bool) -> io::Result<()> {
    let handle = HANDLE(file.as_raw_handle());
    let flags = FILE_DISPOSITION_FLAG_DELETE.0 | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS.0 | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE.0;
    let ex = FILE_DISPOSITION_INFO_EX { Flags: FILE_DISPOSITION_INFO_EX_FLAGS(flags) };
    let size = std::mem::size_of::<FILE_DISPOSITION_INFO_EX>() as u32;
    if unsafe { SetFileInformationByHandle(handle, FileDispositionInfoEx, &ex as *const _ as *const c_void, size) }.is_ok() {
        return Ok(());
    }
    let mut restore = None;
    if read_only {
        let meta = file.metadata()?;
        let mut perm = meta.permissions();
        restore = Some(perm.clone());
        #[allow(clippy::permissions_set_readonly_false)]
        perm.set_readonly(false);
        file.set_permissions(perm)?;
    }
    let info = FILE_DISPOSITION_INFO { DeleteFile: true };
    let size = std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32;
    let deleted = unsafe { SetFileInformationByHandle(handle, FileDispositionInfo, &info as *const _ as *const c_void, size) }.map_err(windows_error);
    if deleted.is_err() && let Some(perm) = restore {
        let _ = file.set_permissions(perm);
    }
    deleted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn held_folders_let_other_programs_save_but_not_move_them() -> io::Result<()> {
        let folder = std::env::current_exe()?.with_file_name(format!("hold-test-{}", std::process::id()));
        let (profile, cache) = (folder.join("profile"), folder.join("profile\\cache"));
        fs::create_dir_all(&cache)?;
        let save = |dir: &Path| {
            fs::write(dir.join("settings"), b"old").and_then(|()| fs::write(dir.join("settings.tmp"), b"new"))
                .and_then(|()| fs::rename(dir.join("settings.tmp"), dir.join("settings"))).is_ok()
        };
        let moved = |dir: &Path| fs::rename(dir, dir.with_extension("moved")).is_ok();
        let strict = PinnedDir::open(&cache)?;
        assert!(save(&folder) && save(&profile) && !save(&cache) && !moved(&profile) && !moved(&cache));
        drop(strict);
        let busy = open_opts(READ_ATTRIBUTES | LIST_DIRECTORY | GENERIC_WRITE.0, SHARE_READ | SHARE_WRITE, true).open(&cache)?;
        assert!(PinnedDir::open(&cache).is_err() && PinnedDir::open_shared(&cache).is_ok());
        drop(busy);
        let base = PinnedDir::open_shared(&profile)?;
        let plan = base.under(&cache)?;
        drop(base);
        assert!(save(&profile) && save(&cache) && !moved(&profile) && !moved(&cache));
        drop(plan);
        let child = PinnedDir::open(&profile)?.child("cache".as_ref(), false)?;
        assert!(save(&profile) && !save(&cache) && !moved(&profile));
        drop(child);
        assert!(moved(&cache));
        fs::remove_dir_all(folder)
    }

    #[test]
    fn cloud_folders_are_listed_unless_that_needs_a_download() {
        for (attrs, listed) in [(0x10, true), (0x410, true), (0x8_0410, true), (0x10_0410, true), (0x4_0410, false), (0x4_0010, false)] {
            assert_eq!(listed_locally(attrs), listed, "{attrs:x}");
        }
    }

    fn linked_folders(label: &str) -> io::Result<[PathBuf; 3]> {
        let folder = std::env::current_exe()?.with_file_name(format!("{label}-test-{}", std::process::id()));
        fs::create_dir(&folder)?;
        let folder = PathBuf::from(strip_verbatim(fs::canonicalize(folder)?.to_str().unwrap()).unwrap());
        let (real, link) = (folder.join("real"), folder.join("link"));
        fs::create_dir_all(real.join("sub"))?;
        let made = crate::engine::sys::hidden("cmd.exe").args(["/d", "/c", "mklink", "/J"]).args([&link, &real]).output()?;
        assert!(made.status.success());
        Ok([folder, real, link])
    }

    #[test]
    fn a_folder_behind_a_link_is_found_at_its_real_place() -> io::Result<()> {
        let [folder, real, link] = linked_folders("real")?;
        for sub in ["", "sub"] {
            for dir in [&link, &real] { assert_eq!(real_dir(dir.join(sub)), real.join(sub)); }
        }
        fs::write(real.join("file"), "")?;
        for kept in [link.join("file"), link.join("missing"), folder.join("missing"), PathBuf::from(r"\\server\share"), PathBuf::from("sub")] {
            assert_eq!(real_dir(kept.clone()), kept);
        }
        fs::remove_dir_all(&real)?;
        assert_eq!(real_dir(link.clone()), link);
        fs::remove_dir(link)?;
        fs::remove_dir_all(folder)
    }

    #[test]
    fn a_linked_folder_is_reported_only_where_a_pattern_names_it() -> io::Result<()> {
        let [folder, real, link] = linked_folders("pattern")?;
        let (cloud, inner) = (folder.join("cloud"), real.join("inner"));
        fs::create_dir_all(cloud.join("sub"))?;
        mark_as_cloud_folder(&cloud)?;
        assert!(crate::engine::sys::hidden("cmd.exe").args(["/d", "/c", "mklink", "/J"]).args([&inner, &real.join("sub")]).output()?.status.success());
        assert_eq!([&cloud, &cloud.join("sub")].map(|dir| plain_dir(dir)), [None; 2]);
        let expanded = |pattern: &str| expand_dirs(&format!("{}\\{pattern}", folder.display()));
        for cached in [false, true] {
            let check = || {
                assert_eq!(expanded("real\\sub"), (vec![real.join("sub")], vec![]));
                for pattern in ["link", "link\\sub", "link\\*", "link\\*\\sub"] { assert_eq!(expanded(pattern), (vec![], vec![link.clone()]), "{pattern}"); }
                assert_eq!(expanded("real\\inner\\*"), (vec![], vec![inner.clone()]));
                for pattern in ["*\\sub", "*\\s*"] { assert_eq!(expanded(pattern), (vec![real.join("sub")], vec![]), "{pattern}"); }
                for pattern in ["missing\\sub", "cloud", "cloud\\sub", "cloud\\*", "*\\inner", "r*l\\inner\\*"] { assert_eq!(expanded(pattern), (vec![], vec![]), "{pattern}"); }
            };
            if cached { with_path_cache(|| { check(); check(); }); } else { check(); }
        }
        for link in [inner, link] { fs::remove_dir(link)?; }
        fs::remove_dir_all(folder)
    }

    #[test]
    fn only_paths_without_links_can_be_shown() -> io::Result<()> {
        let [folder, real, link] = linked_folders("reveal")?;
        fs::write(real.join("a.txt"), b"a")?;
        assert!(open_unlinked(&real, true).is_some() && open_unlinked(&real.join("a.txt"), false).is_some());
        assert!(open_unlinked(&real, false).is_none() && open_unlinked(&real.join("a.txt"), true).is_none());
        assert!(open_unlinked(&link, true).is_none() && open_unlinked(&link.join("a.txt"), false).is_none());
        fs::remove_dir(link)?;
        fs::remove_dir_all(folder)
    }

    #[test]
    fn cleanup_is_limited_to_the_analyzed_files() -> io::Result<()> {
        let folder = std::env::current_exe()?.with_file_name(format!("cleanup-test-{}", std::process::id()));
        fs::create_dir(&folder)?;
        let original = folder.join("original.tmp");
        let added = folder.join("added.tmp");
        let changed = folder.join("changed.tmp");
        let replaced = folder.join("replaced.tmp");
        let renamed = folder.join("renamed.tmp");
        let target = |path: &Path| -> io::Result<RemovalTarget> {
            Ok(RemovalTarget::File { observed: FileRevision::of(&fs::metadata(path)?), shortcut: false })
        };
        let mut scanned = ScanSet::new();
        for path in [&original, &changed, &replaced] {
            fs::write(path, b"old")?;
            scanned.insert(observe_file(path, 0)?.unwrap().0);
        }
        fs::rename(&replaced, &renamed)?;
        fs::write(&replaced, b"old")?;
        fs::write(&changed, b"new revision")?;
        fs::write(&added, b"old")?;
        let new_dir = folder.join("extra");
        fs::create_dir(&new_dir)?;
        let directory = RemovalTarget::Directory { created: fs::metadata(&new_dir)?.creation_time() };
        let dir = PinnedDir::open(&folder)?;
        let fence = Fence::guarded(&dir, &[]).unwrap();
        for path in [&added, &changed, &replaced, &renamed] {
            assert!(matches!(remove_inside(path, &fence, 0, target(path)?, &scanned), Removal::Protected));
            assert!(path.is_file());
            fs::remove_file(path)?;
        }
        assert!(matches!(remove_inside(&original, &fence, 0, target(&original)?, &scanned), Removal::Removed(3)));
        assert!(!original.exists());
        assert!(matches!(remove_inside(&new_dir, &fence, 0, directory, &scanned), Removal::Protected));
        drop(dir);
        fs::remove_dir(new_dir)?;
        fs::remove_dir(folder)
    }

    #[test]
    fn preexisting_directory_permissions_are_not_changed() -> io::Result<()> {
        let path = std::env::current_exe()?.with_file_name(format!("existing-test-{}", std::process::id()));
        fs::create_dir(&path)?;
        let dir = PinnedDir::open(&path)?;
        let before = dir.is_private();
        assert_eq!(PinnedDir::create_private(&path).is_ok(), !dir.keeps_acls() || before);
        assert_eq!(dir.is_private(), before);
        drop(dir);
        fs::remove_dir(path)
    }

    #[test]
    fn path_normalization_and_protection_block_verbatim_and_spoofed_paths() {
        let win = super::super::winenv::windows_dir();
        let verbatim_sys = format!("\\\\?\\{}\\System32", win.display());
        assert!(under_windir(&verbatim_sys));
        assert!(is_protected(&verbatim_sys));
        assert!(under_windir(&format!("{}\\System32\\..\\Temp", win.display())));
        assert!(!under_windir(&format!("{}\\..\\Users\\attacker\\evil.dll", win.display())));
        assert!(!is_protected(&format!("{}\\..\\Users\\attacker\\evil.dll", win.display())));
        assert!(!is_protected("C:\\Users\\attacker\\WindowsApps\\evil.dll"));
        assert!(!is_protected("C:\\Users\\attacker\\Windows Defender\\evil.exe"));
        assert!(!is_protected("cmd.exe"));
        assert!(!is_protected("powershell.exe"));
        assert!(!is_system_binary("cmd.exe"));
        assert!(!is_system_binary(&format!("{}\\Temp\\evil.exe", win.display())));
        assert!(!is_system_binary(&format!("{}\\System32\\com\\dmp\\evil.exe", win.display())));
        assert!(is_system_binary(&format!("{}\\System32\\notepad.exe", win.display())));
        assert!(norm_key(Path::new("\\\\.\\C:\\Windows")).is_none());
        assert_eq!(norm_key(Path::new("\\\\?\\C:\\Windows\\System32\\..\\Temp")), Some("c:\\windows\\temp".to_owned()));
        assert_eq!(norm_key(Path::new("\\\\?\\unc\\Server\\Share\\a")), Some("\\\\server\\share\\a".to_owned()));
        for pad in 0..8 {
            for name in ["\u{4E0B}\u{8F7D}", "\u{30B2}\u{30FC}\u{30E0}", "\u{E9}t\u{E9}", "\u{1F600}\u{1F600}"] {
                let tail = format!("{}{name}\\a.exe", "x".repeat(pad));
                let path = format!("D:\\{tail}");
                let key = format!("d:\\{tail}");
                assert_eq!(norm_key(Path::new(&path)).as_deref(), Some(key.as_str()));
                assert_eq!(norm_key(Path::new(&format!("\\\\?\\{path}"))).as_deref(), Some(key.as_str()));
                assert_eq!(norm_key(Path::new(&format!("\\\\{tail}"))), Some(format!("\\\\{tail}")));
                assert!(!is_protected(&path) && !under_windir(&path) && !is_system_binary(&path));
            }
        }
    }

    #[test]
    fn atomic_private_directory_creation_is_private_and_non_clobbering() -> io::Result<()> {
        let path = std::env::current_exe()?.with_file_name(format!("atomic-priv-{}", std::process::id()));
        assert!(create_dir_private(&path)?);
        let dir = PinnedDir::open(&path)?;
        assert!(!dir.keeps_acls() || dir.is_private());
        assert!(!create_dir_private(&path)?);
        drop(dir);
        fs::remove_dir(path)
    }

    #[test]
    fn task_dir_inbox_mask_rejects_user_dirs_and_accepts_system_tasks_dir() -> io::Result<()> {
        let root = std::env::current_exe()?.with_file_name(format!("task-acl-test-{}", std::process::id()));
        let sub = root.join("Vendor");
        fs::create_dir_all(&sub)?;
        let file_path = sub.join("task.xml");
        fs::write(&file_path, b"<Task/>")?;
        let dir = PinnedDir::open(&sub)?;
        let file = dir.read_file("task.xml".as_ref())?;
        assert!(!is_admin_only_task(&dir, &root, &file));
        drop(file);
        drop(dir);
        fs::remove_file(file_path)?;
        fs::remove_dir(sub)?;
        fs::remove_dir(root)?;
        let tasks = super::super::tasks::tasks_root();
        if let Ok(dir) = PinnedDir::open(&tasks) {
            assert!(admin_only_handle_with_mask(dir.handle(), SHARED_DIR_WRITE_MASK));
            assert!(!is_admin_only_handle(dir.handle()));
        }
        Ok(())
    }

    #[test]
    fn files_below_a_shared_root_need_admin_only_folders() -> io::Result<()> {
        let windows = super::super::winenv::windows_dir();
        let system = super::super::winenv::system_dir();
        let dir = PinnedDir::open(system)?;
        let file = dir.read_file("kernel32.dll".as_ref())?;
        assert!(is_admin_only_below(&dir, windows, &file));
        assert!(!is_admin_only_below(&dir, system, &file));
        assert!(!is_admin_only_below(&dir, &windows.join("Temp"), &file));
        let root = std::env::current_exe()?.with_file_name(format!("shared-root-{}", std::process::id()));
        let sub = root.join("Vendor");
        fs::create_dir_all(&sub)?;
        fs::write(sub.join("setup.exe"), b"x")?;
        let dir = PinnedDir::open(&sub)?;
        let file = dir.read_file("setup.exe".as_ref())?;
        assert!(!is_admin_only_below(&dir, &root, &file));
        drop((file, dir));
        fs::remove_dir_all(root)?;
        if let Some(shared) = super::super::winenv::var("ProgramData") {
            let shared = PinnedDir::open(Path::new(&shared))?;
            assert!(admin_only_handle_with_mask(shared.handle(), SHARED_DIR_WRITE_MASK));
            assert!(!is_admin_only_handle(shared.handle()));
        }
        Ok(())
    }

    #[test]
    fn admin_delete_dacl_checks_respect_deny_and_inheritance() {
        use windows::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
        use windows::Win32::Security::PSECURITY_DESCRIPTOR;
        let check = |sddl: &str| {
            let wide: Vec<u16> = sddl.encode_utf16().chain([0]).collect();
            let mut descriptor = PSECURITY_DESCRIPTOR::default();
            unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(PCWSTR(wide.as_ptr()), 1, &mut descriptor, None) }.unwrap();
            let _guard = LocalMem(HLOCAL(descriptor.0));
            dacl_grants_admin_delete(descriptor)
        };
        assert!(!check("D:P(A;;FA;;;SY)(A;;FR;;;BA)"));
        assert!(check("D:P(A;;FA;;;SY)(A;;FA;;;BA)"));
        assert!(!check("D:P(D;;SD;;;BA)(A;;FA;;;BA)"));
        assert!(!check("D:P(A;IO;FA;;;BA)(A;;FR;;;BA)"));
    }
}
