use std::collections::HashMap;
use std::ffi::c_void;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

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

type Stamp = (u64, u64, String);

struct Cache {
    map: HashMap<String, Stamp>,
    dirty: bool,
}

fn cache() -> &'static Mutex<Cache> {
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let (map, legacy) = if store_trusted() { load_cache() } else { (HashMap::new(), false) };
        Mutex::new(Cache { map, dirty: legacy })
    })
}

fn load_cache() -> (HashMap<String, Stamp>, bool) {
    let Ok(root) = fsx::PinnedDir::open(&super::data::root()) else { return (HashMap::new(), false) };
    let read = |dir: &fsx::PinnedDir| super::data::read_file_text(dir, CACHE_FILE.as_ref(), CACHE_BYTES).ok().map(|text| parse_cache(&text));
    if let Some(map) = root.child(CACHE_DIR.as_ref(), false).ok().filter(fsx::PinnedDir::is_private).and_then(|dir| read(&dir)) {
        return (map, false);
    }
    read(&root).map_or((HashMap::new(), false), |map| (map, true))
}

fn store_trusted() -> bool {
    (!super::sys::is_admin() || super::sys::shell_user_is_self())
        && super::fsx::PinnedDir::open(&super::data::root()).is_ok_and(|dir| dir.is_private())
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
    let mut guard = cache().locked();
    if !guard.dirty {
        return;
    }
    guard.dirty = false;
    if !store_trusted() {
        return;
    }
    let mut lines: Vec<String> = guard.map
        .iter()
        .filter(|(path, (_, _, name))| plain(path, PATH_MAX) && plain(name, NAME_MAX))
        .map(|(path, (time, size, name))| format!("{time}\t{size}\t{name}\t{path}\n"))
        .collect();
    drop(guard);
    lines.sort();
    let Ok(root) = fsx::PinnedDir::create(&super::data::ensure_root()) else { return };
    let written = root.private_child(CACHE_DIR.as_ref()).and_then(|dir| dir.write_file(CACHE_FILE.as_ref(), lines.concat().as_bytes()));
    if written.is_ok() && root.has_plain_entry(CACHE_FILE.as_ref()).unwrap_or(false) {
        let _ = root.remove_file(CACHE_FILE.as_ref());
    }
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
    let cache = cache();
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
