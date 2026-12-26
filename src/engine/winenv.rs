use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use windows::Win32::System::SystemInformation::{GetSystemDirectoryW, GetSystemWindowsDirectoryW};
use windows::Win32::UI::Shell::GetUserProfileDirectoryW;
use windows::core::PWSTR;

use super::lock::LockExt;
use super::{fsx, sys};

const MAX_UNITS: usize = 32768;
const MAX_DEPTH: u8 = 4;
const CURRENT_VERSION: &str = "SOFTWARE\\Microsoft\\Windows\\CurrentVersion";
const PROFILE_LIST: &str = "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\\ProfileList";
const SESSION_ENV: &str = "SYSTEM\\CurrentControlSet\\Control\\Session Manager\\Environment";

fn from_api(f: impl Fn(Option<&mut [u16]>) -> u32) -> Option<String> {
    let mut buf = vec![0u16; 260];
    loop {
        let n = f(Some(&mut buf)) as usize;
        if n == 0 || n > MAX_UNITS {
            return None;
        }
        if n < buf.len() {
            return Some(String::from_utf16_lossy(&buf[..n]));
        }
        buf.resize(n + 1, 0);
    }
}

pub fn windows_dir() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| PathBuf::from(from_api(|b| unsafe { GetSystemWindowsDirectoryW(b) }).unwrap_or_else(|| "C:\\Windows".to_string())))
}

pub fn system_dir() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| from_api(|b| unsafe { GetSystemDirectoryW(b) }).map(PathBuf::from).unwrap_or_else(|| windows_dir().join("System32")))
}

fn query_profile() -> Option<PathBuf> {
    super::sys::with_current_token(|token| unsafe {
        let mut len = 0u32;
        let _ = GetUserProfileDirectoryW(token, None, &mut len);
        let mut buf = vec![0u16; (len as usize).clamp(1, MAX_UNITS)];
        len = buf.len() as u32;
        GetUserProfileDirectoryW(token, Some(PWSTR(buf.as_mut_ptr())), &mut len).map_err(std::io::Error::other)?;
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Ok(PathBuf::from(String::from_utf16_lossy(&buf[..end])))
    }).ok().filter(|path| path.is_absolute() && !path.to_string_lossy().starts_with("\\\\"))
}

pub fn profile() -> Option<&'static Path> {
    static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIR.get_or_init(query_profile).as_deref()
}

fn hklm(key: &str, value: &str) -> Option<String> {
    super::regbackup::Hive::Machine.open(key).ok()?.get_value::<String, _>(value).ok().filter(|v| !v.trim().is_empty())
}

fn machine(name: &str, depth: u8) -> Option<String> {
    if depth > MAX_DEPTH {
        return None;
    }
    let raw = match name {
        "windir" | "systemroot" => return Some(windows_dir().to_string_lossy().into_owned()),
        "systemdrive" => return windows_dir().to_string_lossy().get(..2).map(str::to_string),
        "programfiles" => hklm(CURRENT_VERSION, "ProgramFilesDir"),
        "programfiles(x86)" => hklm(CURRENT_VERSION, "ProgramFilesDir (x86)"),
        "programw6432" => hklm(CURRENT_VERSION, "ProgramW6432Dir"),
        "commonprogramfiles" => hklm(CURRENT_VERSION, "CommonFilesDir"),
        "commonprogramfiles(x86)" => hklm(CURRENT_VERSION, "CommonFilesDir (x86)"),
        "commonprogramw6432" => hklm(CURRENT_VERSION, "CommonW6432Dir"),
        "programdata" | "allusersprofile" => hklm(PROFILE_LIST, "ProgramData"),
        "public" => hklm(PROFILE_LIST, "Public"),
        _ => None,
    }?;
    Some(fsx::expand_with(&raw, |n| machine(&n.to_ascii_lowercase(), depth + 1)))
}

pub fn varies_by_user(text: &str) -> bool {
    text.split('%').skip(1).step_by(2).any(|name| !name.is_empty() && machine(&name.to_ascii_lowercase(), 0).is_none())
}

pub fn program_dirs() -> &'static [PathBuf] {
    static DIRS: OnceLock<Vec<PathBuf>> = OnceLock::new();
    DIRS.get_or_init(|| {
        let mut dirs: Vec<PathBuf> = ["programfiles", "programfiles(x86)", "programw6432"].iter().filter_map(|n| machine(n, 0)).map(PathBuf::from).filter(|p| p.is_absolute()).collect();
        dirs.sort();
        dirs.dedup();
        dirs
    })
}

pub fn inside(path: &Path, base: &Path) -> bool {
    let text = path.to_string_lossy();
    if !path.is_absolute() || text.contains('%') {
        return false;
    }
    match (fsx::norm_key(path), fsx::norm_key(base)) {
        (Some(k), Some(b)) => k == b || fsx::key_within(&k, &b),
        _ => false,
    }
}

fn user(name: &str, value: Option<String>) -> Option<String> {
    let sub = match name {
        "userprofile" => "",
        "localappdata" => "AppData\\Local",
        "appdata" => "AppData\\Roaming",
        "temp" | "tmp" => "AppData\\Local\\Temp",
        _ => return None,
    };
    let home = profile()?;
    if sub.is_empty() {
        return Some(home.to_string_lossy().into_owned());
    }
    let chosen = value.map(PathBuf::from).filter(|p| !p.to_string_lossy().starts_with("\\\\") && inside(p, home)).unwrap_or_else(|| home.join(sub));
    Some(chosen.to_string_lossy().into_owned())
}

fn outside_profile(value: Option<String>, home: &Path, resolve: impl Fn(&Path) -> Option<PathBuf>) -> Option<PathBuf> {
    let path = value.map(PathBuf::from).filter(|path| path.is_absolute() && !inside(path, home))?;
    let within = resolve(&path).is_some_and(|full| inside(&full, home) || resolve(home).is_some_and(|home| inside(&full, &home)));
    (!within).then_some(path)
}

pub fn skipped_temp() -> Option<PathBuf> {
    if !sys::is_admin() { return None; }
    outside_profile(std::env::var("TEMP").ok(), profile()?, |path| {
        if fsx::local_drive_path(&path.to_string_lossy()) { std::fs::canonicalize(path).ok() } else { None }
    }).filter(|path| cleaned_as_user(path, windows_dir(), |path| fsx::local_drive_path(&path.to_string_lossy()) && fsx::plain_dir(path) == Some(true)))
}

fn cleaned_as_user(path: &Path, windows: &Path, usable: impl Fn(&Path) -> bool) -> bool {
    !inside(path, &windows.join("Temp")) && usable(path)
}

#[cfg(test)]
#[test]
fn a_temp_folder_outside_the_profile_is_named() {
    let home = Path::new("C:\\Users\\Me");
    let resolve = |path: &Path| Some(PathBuf::from(format!("\\\\?\\{}", path.to_str()?.replace("ME~1", "Me"))));
    for (value, expected) in [("D:\\Temp", Some("D:\\Temp")), ("C:\\Users\\Me\\AppData\\Local\\Temp", None), ("C:\\Users\\Me\\AppData\\Local\\Temp\\2", None), ("Temp", None),
        ("C:\\Users\\ME~1\\AppData\\Local\\Temp", None), ("C:\\Users\\Other\\Temp", Some("C:\\Users\\Other\\Temp"))] {
        assert_eq!(outside_profile(Some(value.into()), home, resolve), expected.map(PathBuf::from), "{value}");
    }
    assert_eq!(outside_profile(None, home, resolve), None);
    assert_eq!(outside_profile(Some("E:\\Gone".into()), home, |_| None), Some("E:\\Gone".into()));
    for (value, expected) in [("D:\\Temp", true), ("C:\\Windows\\Temp", false), ("c:\\windows\\temp\\2", false), ("C:\\Windows\\Temporary", true), ("\\\\server\\home\\Temp", false), ("Z:\\Temp", false)] {
        assert_eq!(cleaned_as_user(Path::new(value), Path::new("C:\\Windows"), |path| path.starts_with("C:\\") || path.starts_with("D:\\")), expected, "{value}");
    }
}

fn session(name: &str, depth: u8) -> Option<String> {
    if name.eq_ignore_ascii_case("username") { return None; }
    let raw = hklm(SESSION_ENV, name)?;
    Some(fsx::expand_with(&raw, |n| trusted(n, depth + 1)))
}

fn trusted(name: &str, depth: u8) -> Option<String> {
    if depth > MAX_DEPTH {
        return None;
    }
    let lower = name.to_ascii_lowercase();
    machine(&lower, depth).or_else(|| user(&lower, std::env::var(name).ok())).or_else(|| session(name, depth))
}

pub fn var(name: &str) -> Option<String> {
    if name.is_empty() {
        return None;
    }
    let lower = name.to_ascii_lowercase();
    if matches!(lower.as_str(), "windir" | "systemroot") {
        return Some(windows_dir().to_string_lossy().into_owned());
    }
    if !sys::is_admin() {
        return std::env::var(name).ok().filter(|v| !v.is_empty());
    }
    static CACHE: OnceLock<Mutex<HashMap<String, Option<String>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if let Some(hit) = cache.locked().get(&lower) {
        return hit.clone();
    }
    let value = trusted(name, 0);
    if value.is_some() || lower.len() <= 64 {
        let mut guard = cache.locked();
        if guard.len() >= 256 {
            guard.clear();
        }
        guard.insert(lower, value.clone());
    }
    value
}
