use std::cell::Cell;
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::Path;

use winreg::RegKey;
use winreg::enums::*;

use super::{backups, fsx, registry::target, sys};

pub(super) mod integrity;

const MAX_VALUE: u64 = backups::MAX_FILE / 6;

#[derive(Clone, Copy, PartialEq, Default)]
pub enum Hive {
    Machine,
    #[default]
    User,
}

impl Hive {
    pub fn long_name(self) -> &'static str {
        match self {
            Hive::Machine => "HKEY_LOCAL_MACHINE",
            Hive::User => "HKEY_CURRENT_USER",
        }
    }

    pub fn short_name(self) -> &'static str {
        match self {
            Hive::Machine => "HKLM",
            Hive::User => "HKCU",
        }
    }

    fn open_flags(self, path: &str, access: u32, create: bool) -> io::Result<RegKey> {
        target::open(self == Hive::Machine, path, access | KEY_WOW64_64KEY, create)
    }

    pub fn open(self, path: &str) -> io::Result<RegKey> {
        self.open_flags(path, KEY_READ, false)
    }

    pub fn open_write(self, path: &str) -> io::Result<RegKey> {
        self.open_flags(path, KEY_READ | KEY_WRITE, false)
    }

    pub fn create(self, path: &str) -> io::Result<RegKey> {
        self.open_flags(path, KEY_READ | KEY_WRITE, true)
    }

    pub(super) fn open_delete(self, path: &str) -> io::Result<RegKey> {
        self.open_flags(path, KEY_READ | KEY_WRITE | target::DELETE, false)
    }

    pub(super) fn tree(self, path: &str) -> io::Result<target::Tree> {
        target::Tree::open(self.open_delete(path)?, KEY_READ | KEY_WRITE | KEY_WOW64_64KEY | target::DELETE)
    }
}

pub fn raw_string(bytes: &[u8]) -> String {
    let units = bytes.as_chunks::<2>().0.iter().copied().map(u16::from_le_bytes).take_while(|&u| u != 0);
    char::decode_utf16(units).map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER)).collect()
}

pub fn read_string(key: &RegKey, name: &str) -> Option<String> {
    let v = key.get_raw_value(name).ok()?;
    match v.vtype {
        REG_SZ | REG_EXPAND_SZ => Some(raw_string(&v.bytes)),
        _ => None,
    }
}

pub(super) fn dword(value: winreg::RegValue) -> io::Result<u32> {
    if value.vtype != REG_DWORD { return Err(io::Error::other("unexpected value type")); }
    let bytes = value.bytes.as_ref().try_into().map_err(|_| io::Error::other("unexpected value size"))?;
    Ok(u32::from_le_bytes(bytes))
}

pub fn read_dword(key: &RegKey, name: &str) -> Option<u32> {
    dword(key.get_raw_value(name).ok()?).ok()
}

#[test]
fn dword_requires_exact_type_width_and_little_endian_order() {
    for len in 0..=16 {
        for kind in [REG_BINARY, REG_SZ, REG_DWORD, REG_QWORD] {
            let value = winreg::RegValue { bytes: (0..len).collect::<Vec<u8>>().into(), vtype: kind };
            let expected = (len == 4 && value.vtype == REG_DWORD).then_some(0x03020100);
            assert_eq!(dword(value).ok(), expected);
        }
    }
}

pub fn has_value(key: &RegKey, name: &str) -> bool {
    key.get_raw_value(name).is_ok()
}

type Change<'a> = &'a dyn Fn() -> Result<(), (io::Error, bool)>;

fn publish(dir: &Path, text: &str, check: &dyn Fn() -> io::Result<()>, change: Change) -> io::Result<fsx::PendingCopy> {
    let bytes: Vec<u8> = [0xFF, 0xFE].into_iter().chain(text.encode_utf16().flat_map(u16::to_le_bytes)).collect();
    let elevated = sys::elevation()?;
    let dir = fsx::PinnedDir::open(dir)?;
    let mut start = 1;
    let mut total = backups::registry_total(0, bytes.len() as u64)?;
    for entry in fs::read_dir(dir.path())? {
        let entry = entry?;
        if backups::registry_file(&entry.path()) {
            total = backups::registry_total(total, entry.metadata()?.len())?;
            start += 1;
        }
    }
    for n in start..start + 1000 {
        let name = format!("{n:04}.reg");
        let path = dir.path().join(&name);
        let started = Cell::new(false);
        let mut file = match dir.pending_file(name.as_ref(), |file| {
            started.set(true);
            fsx::PinnedDir::write_verified(file, &bytes)?;
            if elevated { integrity::record(&path, &bytes)?; }
            if let Err(error) = integrity::record_user(&path, &bytes) && !dir.keeps_acls() { return Err(error); }
            Ok(())
        }) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && !started.get() => continue,
            Err(e) => {
                if started.get() { integrity::forget_if_removed(&dir, &path, &bytes, elevated); }
                return Err(e);
            }
        };
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| check().map_err(|error| (error, false)).and_then(|()| change())));
        return match outcome {
            Ok(Ok(())) => { file.commit(); Ok(file) }
            Ok(Err((error, true))) => { file.commit(); Err(error) }
            Ok(Err((error, false))) => {
                let error = fsx::rollback_copies([file], error);
                integrity::forget_if_removed(&dir, &path, &bytes, elevated);
                Err(error)
            }
            Err(cause) => { file.commit(); std::panic::resume_unwind(cause) }
        };
    }
    Err(io::Error::other("could not create a backup file"))
}

pub fn plain_name(text: &str) -> bool {
    !text.chars().any(|c| c.is_control())
}

fn check_key_path(hive: Hive, path: &str) -> io::Result<()> {
    if !backups::own_key(&format!("{}\\{path}", hive.long_name())) {
        return Err(io::Error::other("bad key name"));
    }
    Ok(())
}

pub(super) fn export_history(text: &str, dir: &Path) -> io::Result<fsx::PendingCopy> {
    backups::check_history(text.as_bytes())?;
    publish(dir, text, &|| Ok(()), &|| Ok(()))
}

pub fn export_key(hive: Hive, path: &str, dir: &Path) -> io::Result<()> {
    check_key_path(hive, path)?;
    let tree = target::Tree::open(hive.open(path)?, KEY_READ | KEY_WOW64_64KEY)?;
    save_tree(hive, path, &tree, dir, &|| Ok(()))
}

pub(super) fn remove_tree(hive: Hive, path: &str, tree: &target::Tree, dir: &Path) -> io::Result<()> {
    save_tree(hive, path, tree, dir, &|| {
        for (done, (_, key)) in tree.entries().iter().rev().enumerate() {
            target::delete_key(key).map_err(|error| (error, done > 0))?;
        }
        Ok(())
    })
}

fn save_tree(hive: Hive, path: &str, tree: &target::Tree, dir: &Path, change: Change) -> io::Result<()> {
    let snapshot = tree_snapshot(hive, path, tree)?;
    publish(dir, &snapshot, &|| {
        let current = target::Tree::open(hive.open(path)?, KEY_READ | KEY_WOW64_64KEY)?;
        if tree_snapshot(hive, path, &current)? != snapshot { return Err(io::Error::other("itemchanged")); }
        Ok(())
    }, change).map(drop)
}

fn tree_snapshot(hive: Hive, path: &str, tree: &target::Tree) -> io::Result<String> {
    let mut text = "Windows Registry Editor Version 5.00\r\n".to_string();
    for (relative, key) in tree.entries() {
        let path = if relative.is_empty() { path.to_string() } else { format!("{path}\\{relative}") };
        check_key_path(hive, &path)?;
        let _ = write!(text, "\r\n[{}\\{}]\r\n", hive.long_name(), path);
        if text.len() as u64 > backups::MAX_FILE {
            return Err(io::Error::other("backup is too large"));
        }
        append_values(key, &mut text)?;
    }
    Ok(text)
}

fn append_values(key: &RegKey, text: &mut String) -> io::Result<()> {
    let mut index = 0;
    while let Some((name, (kind, bytes))) = target::enum_value(key, index, MAX_VALUE)? {
        let name = String::from_utf16(&name).map_err(io::Error::other)?;
        if !plain_name(&name) {
            return Err(io::Error::other("bad value name"));
        }
        let _ = writeln!(text, "{}={}\r", value_key(&name), hex(kind, &bytes));
        if text.len() as u64 > backups::MAX_FILE {
            return Err(io::Error::other("backup is too large"));
        }
        index += 1;
    }
    Ok(())
}

fn value_key(name: &str) -> String {
    if name.is_empty() { "@".to_string() } else { quote(name) }
}

fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

fn hex(kind: u32, bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut text = format!("hex({kind:x}):");
    text.reserve(bytes.len().saturating_mul(3));
    for (index, byte) in bytes.iter().enumerate() {
        if index != 0 {
            text.push(',');
        }
        text.push(DIGITS[(byte >> 4) as usize] as char);
        text.push(DIGITS[(byte & 15) as usize] as char);
    }
    text
}

fn sz_data(bytes: &[u8]) -> String {
    let text = raw_string(bytes);
    let exact = text.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).eq(bytes.iter().copied());
    if exact && !text.chars().any(|c| c.is_ascii_control()) { quote(&text) } else { hex(1, bytes) }
}

pub fn value_line(name: &str, kind: u32, bytes: &[u8]) -> io::Result<String> {
    if !plain_name(name) {
        return Err(io::Error::other("bad value name"));
    }
    let data = match kind {
        1 => sz_data(bytes),
        2 => hex(2, bytes),
        3 => hex(3, bytes),
        4 => match bytes.try_into() {
            Ok(raw) => format!("dword:{:08x}", u32::from_le_bytes(raw)),
            Err(_) if bytes.len() > 4 => hex(4, bytes),
            Err(_) => return Err(io::Error::other("bad dword")),
        },
        _ => return Err(io::Error::other("unsupported value type")),
    };
    Ok(format!("{}={}", value_key(name), data))
}

fn current_value(key: &RegKey, value_name: &str) -> io::Result<target::Value> {
    target::query_value(key, value_name, MAX_VALUE)?.ok_or_else(|| io::Error::from_raw_os_error(2))
}

pub(super) fn export_open_value(hive: Hive, key_path: &str, key: &RegKey, value_name: &str, dir: &Path) -> io::Result<()> {
    save_value(hive, key_path, key, value_name, dir, &|| Ok(()), &|| Ok(()))
}

pub(super) fn remove_value(hive: Hive, key_path: &str, key: &RegKey, value_name: &str, dir: &Path, check: &dyn Fn() -> io::Result<()>) -> io::Result<()> {
    save_value(hive, key_path, key, value_name, dir, check, &|| key.delete_value(value_name).map_err(|error| (error, false)))
}

fn save_value(hive: Hive, key_path: &str, key: &RegKey, value_name: &str, dir: &Path, check: &dyn Fn() -> io::Result<()>, change: Change) -> io::Result<()> {
    check_key_path(hive, key_path)?;
    let (kind, bytes) = current_value(key, value_name)?;
    if hive == Hive::User && let Some(name) = super::tools::gamebar_name(key_path)
        && (!name.eq_ignore_ascii_case(value_name) || kind != 4 || bytes.len() != 4)
    {
        return Err(io::Error::other("unexpected Game Bar setting"));
    }
    let line = value_line(value_name, kind, &bytes)?;
    let text = format!("Windows Registry Editor Version 5.00\r\n\r\n[{}\\{}]\r\n{}\r\n", hive.long_name(), key_path, line);
    publish(dir, &text, &|| {
        let (current_kind, current) = current_value(key, value_name)?;
        if current_kind != kind || current != bytes { return Err(io::Error::other("itemchanged")); }
        check()
    }, change).map(drop)
}
