use std::collections::HashMap;
use std::ffi::c_void;
use std::path::Path;
use std::sync::{Arc, Mutex};

use windows::Win32::Foundation::HWND;
use windows::Win32::Security::Cryptography::{CERT_CONTEXT, CERT_NAME_SIMPLE_DISPLAY_TYPE, CertGetNameStringW};
use windows::Win32::Security::WinTrust::{
    WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_DATA_0, WINTRUST_FILE_INFO, WTD_CACHE_ONLY_URL_RETRIEVAL, WTD_CHOICE_FILE, WTD_REVOCATION_CHECK_NONE, WTD_REVOKE_NONE,
    WTD_STATEACTION_CLOSE, WTD_STATEACTION_VERIFY, WTD_UI_NONE, WTHelperGetProvSignerFromChain, WTHelperProvDataFromStateData, WinVerifyTrust,
};
use windows::Win32::Storage::FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW};
use windows::core::{HSTRING, PCWSTR};

use super::lock::LockExt;
use super::fsx;

fn query<'a>(block: &'a [u8], sub: &str, unit: usize) -> Option<&'a [u8]> {
    let mut ptr: *mut c_void = std::ptr::null_mut();
    let mut len = 0u32;
    let ok = unsafe { VerQueryValueW(block.as_ptr() as *const c_void, &HSTRING::from(sub), &mut ptr, &mut len) };
    if !ok.as_bool() || ptr.is_null() || len == 0 {
        return None;
    }
    let start = (ptr as usize).checked_sub(block.as_ptr() as usize)?;
    block.get(start..start.checked_add((len as usize).checked_mul(unit)?)?)
}

fn read_string(block: &[u8], sub: &str) -> Option<String> {
    let bytes = query(block, sub, 2)?;
    let units: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|b| u16::from_le_bytes(*b)).collect();
    let end = units.iter().position(|&u| u == 0).unwrap_or(units.len());
    let text = String::from_utf16_lossy(&units[..end]).trim().to_string();
    if text.is_empty() { None } else { Some(text) }
}

fn company(path: &Path) -> String {
    let wide = HSTRING::from(path.as_os_str());
    let size = unsafe { GetFileVersionInfoSizeW(&wide, None) };
    if size == 0 || size > 4 * 1024 * 1024 {
        return String::new();
    }
    let mut block = vec![0u8; size as usize];
    if unsafe { GetFileVersionInfoW(&wide, None, size, block.as_mut_ptr() as *mut c_void) }.is_err() {
        return String::new();
    }
    let mut langs: Vec<String> = Vec::new();
    if let Some(raw) = query(&block, "\\VarFileInfo\\Translation", 1) {
        for pair in raw.as_chunks::<4>().0.iter().take(4) {
            let lang = u16::from_le_bytes([pair[0], pair[1]]);
            let page = u16::from_le_bytes([pair[2], pair[3]]);
            langs.push(format!("{:04x}{:04x}", lang, page));
        }
    }
    langs.push("040904b0".to_string());
    langs.push("040904e4".to_string());
    langs.iter().find_map(|l| read_string(&block, &format!("\\StringFileInfo\\{}\\CompanyName", l))).unwrap_or_default()
}

fn cert_name(cert: *const CERT_CONTEXT) -> Option<String> {
    let need = unsafe { CertGetNameStringW(cert, CERT_NAME_SIMPLE_DISPLAY_TYPE, 0, None, None) };
    if need <= 1 || need > 4096 {
        return None;
    }
    let mut buf = vec![0u16; need as usize];
    let got = unsafe { CertGetNameStringW(cert, CERT_NAME_SIMPLE_DISPLAY_TYPE, 0, None, Some(&mut buf)) } as usize;
    let end = buf[..got.min(buf.len())].iter().position(|&u| u == 0).unwrap_or(got.min(buf.len()));
    let text = String::from_utf16_lossy(&buf[..end]).trim().to_string();
    (!text.is_empty()).then_some(text)
}

fn signer(path: &Path) -> Option<String> {
    let wide = HSTRING::from(path.as_os_str());
    let mut file = WINTRUST_FILE_INFO { cbStruct: std::mem::size_of::<WINTRUST_FILE_INFO>() as u32, pcwszFilePath: PCWSTR(wide.as_ptr()), ..Default::default() };
    let mut data = WINTRUST_DATA {
        cbStruct: std::mem::size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwUnionChoice: WTD_CHOICE_FILE,
        Anonymous: WINTRUST_DATA_0 { pFile: &mut file },
        dwStateAction: WTD_STATEACTION_VERIFY,
        dwProvFlags: WTD_CACHE_ONLY_URL_RETRIEVAL | WTD_REVOCATION_CHECK_NONE,
        ..Default::default()
    };
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    let status = unsafe { WinVerifyTrust(HWND::default(), &mut action, &mut data as *mut _ as *mut c_void) };
    let name = if status == 0 {
        unsafe {
            let provider = WTHelperProvDataFromStateData(data.hWVTStateData);
            let sgnr = if provider.is_null() { std::ptr::null_mut() } else { WTHelperGetProvSignerFromChain(provider, 0, false, 0) };
            if sgnr.is_null() || (*sgnr).csCertChain == 0 || (*sgnr).pasCertChain.is_null() { None } else { cert_name((*(*sgnr).pasCertChain).pCert) }
        }
    } else {
        None
    };
    data.dwStateAction = WTD_STATEACTION_CLOSE;
    unsafe { WinVerifyTrust(HWND::default(), &mut action, &mut data as *mut _ as *mut c_void) };
    name
}

const WRITABLE_UNDER_WINDOWS: [&str; 6] = ["Temp", "Tasks", "tracing", "System32\\Tasks", "System32\\spool", "SysWOW64\\Tasks"];

pub(super) fn admin_only(path: &Path) -> bool {
    use super::winenv::{inside, program_dirs, windows_dir};
    let win = windows_dir();
    if inside(path, win) {
        return !WRITABLE_UNDER_WINDOWS.iter().any(|d| inside(path, &win.join(d)));
    }
    program_dirs().iter().any(|d| inside(path, d))
}

const CACHE_DIR: &str = "cache";
const CACHE_FILE: &str = "publishers.txt";
const CACHE_LIMIT: usize = 4096;
const CACHE_BYTES: u64 = 2 * 1024 * 1024;
const NAME_MAX: usize = 512;
const PATH_MAX: usize = 4096;
const LEGACY_CACHE_BYTES: u64 = (CACHE_LIMIT * (PATH_MAX + NAME_MAX + 44)) as u64;

type Stamp = (u64, u64, String);

struct Cache {
    map: HashMap<String, Stamp>,
    dirty: bool,
}

#[derive(Default)]
struct CacheSlot(Option<Arc<Mutex<Cache>>>);

impl CacheSlot {
    fn current(&mut self, load: impl FnOnce() -> Cache) -> Arc<Mutex<Cache>> {
        Arc::clone(self.0.get_or_insert_with(|| Arc::new(Mutex::new(load()))))
    }

    fn invalidate(&mut self) {
        self.0 = None;
    }
}

static CACHE: Mutex<CacheSlot> = Mutex::new(CacheSlot(None));

pub(super) fn invalidate_cache() {
    CACHE.locked().invalidate();
}

fn cache() -> Arc<Mutex<Cache>> {
    CACHE.locked().current(|| {
        if store_trusted() && let Ok(root) = super::data::open_root() { return load_cache(&root); }
        Cache { map: HashMap::new(), dirty: false }
    })
}

fn load_cache(root: &fsx::PinnedDir) -> Cache {
    let read = |dir: &fsx::PinnedDir| super::data::read_file_text(dir, CACHE_FILE.as_ref(), LEGACY_CACHE_BYTES).ok();
    if let Some(text) = root.child(CACHE_DIR.as_ref(), false).ok().filter(fsx::PinnedDir::is_private).and_then(|dir| read(&dir)) {
        return Cache { map: parse_cache(&text), dirty: text.len() as u64 > CACHE_BYTES };
    }
    let legacy = read(root);
    Cache { map: parse_cache(legacy.as_deref().unwrap_or_default()), dirty: legacy.is_some() }
}

fn store_trusted() -> bool {
    (!super::sys::is_admin() || super::sys::shell_user_is_self())
        && super::data::open_root().is_ok_and(|dir| dir.is_private())
}

fn plain(text: &str, max: usize) -> bool {
    text.len() <= max && !text.chars().any(char::is_control)
}

fn parse_cache(text: &str) -> HashMap<String, Stamp> {
    let mut map = HashMap::new();
    for line in text.lines() {
        let mut parts = line.splitn(4, '\t');
        let (Some(time), Some(size), Some(name), Some(path)) = (parts.next(), parts.next(), parts.next(), parts.next()) else { continue };
        let (Ok(time), Ok(size)) = (time.parse::<u64>(), size.parse::<u64>()) else { continue };
        if path.is_empty() || !plain(path, PATH_MAX) || !plain(name, NAME_MAX) || !Path::new(path).is_absolute() || !super::fsx::local_drive_path(path) {
            continue;
        }
        if map.len() >= CACHE_LIMIT {
            break;
        }
        map.insert(path.to_lowercase(), (time, size, name.to_string()));
    }
    map
}

pub fn persist() {
    let _location = super::data::use_location();
    let cache = cache();
    let mut guard = cache.locked();
    if !guard.dirty {
        return;
    }
    if !store_trusted() {
        return;
    }
    guard.dirty = false;
    let lines: Vec<String> = guard.map
        .iter()
        .filter(|(path, (_, _, name))| plain(path, PATH_MAX) && plain(name, NAME_MAX))
        .map(|(path, (time, size, name))| format!("{time}\t{size}\t{name}\t{path}\n"))
        .collect();
    drop(guard);
    let bytes = encode_cache(lines);
    if super::data::ensure_root().and_then(|root| save_cache(&root, &bytes)).is_err() {
        cache.locked().dirty = true;
    }
}

fn encode_cache(mut lines: Vec<String>) -> Vec<u8> {
    lines.sort_unstable();
    let mut bytes = Vec::new();
    for line in lines {
        if bytes.len() + line.len() <= CACHE_BYTES as usize {
            bytes.extend_from_slice(line.as_bytes());
        }
    }
    bytes
}

fn save_cache(root: &fsx::PinnedDir, bytes: &[u8]) -> std::io::Result<()> {
    if bytes.len() as u64 > CACHE_BYTES { return Err(std::io::Error::other("publisher cache too large")); }
    let dir = root.private_child(CACHE_DIR.as_ref())?;
    if dir.has_plain_entry(CACHE_FILE.as_ref())? {
        let text = super::data::read_file_text(&dir, CACHE_FILE.as_ref(), LEGACY_CACHE_BYTES)?;
        if parse_cache(&text).len() != text.lines().count() {
            return Err(std::io::Error::other("unrecognized publisher cache"));
        }
    }
    dir.replace_file(CACHE_FILE.as_ref(), bytes)
}

pub fn publisher(path: &str) -> String {
    use std::os::windows::fs::MetadataExt;
    if !fsx::local_drive_path(path) {
        return String::new();
    }
    let p = Path::new(path);
    let Some(parent) = p.parent() else { return String::new() };
    let Some(name) = p.file_name() else { return String::new() };
    let Ok(dir) = fsx::PinnedDir::open(parent) else { return String::new() };
    let Ok(file) = dir.read_file(name) else { return String::new() };
    let Ok(meta) = file.metadata() else { return String::new() };
    if !meta.is_file() {
        return String::new();
    }
    let stamp = (meta.last_write_time(), meta.len());
    let cache = {
        let _location = super::data::use_location();
        cache()
    };
    let key = path.to_lowercase();
    if let Some((time, size, v)) = cache.locked().map.get(&key)
        && (*time, *size) == stamp {
            return v.clone();
    }
    let value = if admin_only(p) { company(p) } else { signer(p).unwrap_or_default() };
    drop(file);
    drop(dir);
    let mut cached = cache.locked();
    if cached.map.len() >= CACHE_LIMIT {
        cached.map.clear();
    }
    cached.map.insert(key, (stamp.0, stamp.1, value.clone()));
    cached.dirty = true;
    drop(cached);
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn switching_locations_detaches_in_flight_publisher_lookups() {
        let mut slot = CacheSlot::default();
        let empty = || Cache { map: HashMap::new(), dirty: false };
        let old = slot.current(empty);
        assert!(Arc::ptr_eq(&old, &slot.current(|| panic!())));
        slot.invalidate();
        let next = slot.current(empty);
        old.locked().map.insert("old".into(), (1, 1, String::new()));
        old.locked().dirty = true;
        assert!(next.locked().map.is_empty());
        assert!(!next.locked().dirty);
    }

    #[test]
    fn multibyte_cache_is_bounded_and_an_oversized_legacy_cache_can_be_replaced() -> std::io::Result<()> {
        let folder = std::env::current_exe()?.with_file_name(format!("large-cache-test-{}", std::process::id()));
        fs::create_dir(&folder)?;
        let dir = fsx::PinnedDir::open(&folder)?;
        let cache = dir.private_child(CACHE_DIR.as_ref())?;
        let path = cache.path().join(CACHE_FILE);
        let lines: Vec<_> = (0..CACHE_LIMIT).map(|i| format!("1\t1\tPublisher\tC:\\{}\\{i:04}.exe\n", "文".repeat(170))).collect();
        let old = lines.concat();
        assert!(old.len() as u64 > CACHE_BYTES);
        fs::write(&path, &old)?;
        drop(cache);
        let loaded = load_cache(&dir);
        assert!(loaded.dirty);
        assert_eq!(loaded.map.len(), CACHE_LIMIT);
        let bytes = encode_cache(lines);
        assert!(bytes.len() as u64 <= CACHE_BYTES && bytes.ends_with(b"\n"));
        let text = std::str::from_utf8(&bytes).unwrap();
        assert_eq!(parse_cache(text).len(), text.lines().count());
        save_cache(&dir, &bytes)?;
        assert_eq!(fs::read(&path)?, bytes);
        assert!(!load_cache(&dir).dirty);
        assert!(save_cache(&dir, old.as_bytes()).is_err());
        assert_eq!(fs::read(&path)?, bytes);
        drop(dir);
        fs::remove_file(path)?;
        fs::remove_dir(folder.join(CACHE_DIR))?;
        fs::remove_dir(folder)
    }

    #[test]
    fn saving_cache_leaves_same_named_root_file_alone() -> std::io::Result<()> {
        let folder = std::env::current_exe()?.with_file_name(format!("cache-test-{}", std::process::id()));
        fs::create_dir(&folder)?;
        let dir = fsx::PinnedDir::open(&folder)?;
        let original = folder.join(CACHE_FILE);
        let cache = folder.join(CACHE_DIR);
        fs::write(&original, b"personal")?;
        save_cache(&dir, b"cached")?;
        assert_eq!(fs::read(&original)?, b"personal");
        assert_eq!(fs::read(cache.join(CACHE_FILE))?, b"cached");
        assert!(save_cache(&dir, b"new").is_err());
        assert_eq!(fs::read(cache.join(CACHE_FILE))?, b"cached");
        drop(dir);
        fs::remove_file(original)?;
        fs::remove_file(cache.join(CACHE_FILE))?;
        fs::remove_dir(cache)?;
        fs::remove_dir(folder)
    }
}
