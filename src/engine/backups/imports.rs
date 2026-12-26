use std::io;

use winreg::RegKey;
use winreg::enums::{KEY_READ, KEY_WRITE, KEY_WOW64_64KEY};

use crate::engine::{cleaner, encoding::decode_checked, optional, regbackup::{self, Hive}, registry, tools};
use super::MAX_FILE;

const HEADER: &str = "Windows Registry Editor Version 5.00";
const CHILD_ONLY: [&str; 3] = [
    "HKEY_CURRENT_USER\\Software\\Classes",
    "HKEY_LOCAL_MACHINE\\SOFTWARE\\Classes",
    "HKEY_LOCAL_MACHINE\\SYSTEM\\CurrentControlSet\\Services",
];

const OWN_KEYS: [&str; 29] = [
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
    "HKEY_LOCAL_MACHINE\\SOFTWARE\\Policies\\Microsoft\\Windows Defender Security Center\\Systray",
    "HKEY_LOCAL_MACHINE\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Device Metadata",
    "HKEY_LOCAL_MACHINE\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Explorer\\StartupApproved",
    "HKEY_CURRENT_USER\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Explorer\\StartupApproved",
];

pub(in crate::engine) fn own_key(key: &str) -> bool {
    if !regbackup::plain_name(key) || key.contains(['[', ']']) || !registry::target::valid_path(key) { return false; }
    if let Some((hive, path)) = key.split_once('\\')
        && hive.eq_ignore_ascii_case(Hive::User.long_name()) && (tools::gamebar_name(path).is_some() || cleaner::history_key(path))
    {
        return true;
    }
    OWN_KEYS.iter().any(|&parent| matches_key(key, parent, !CHILD_ONLY.iter().any(|c| c.eq_ignore_ascii_case(parent))))
}

fn matches_key(path: &str, parent: &str, include_parent: bool) -> bool {
    let Some((prefix, suffix)) = path.as_bytes().split_at_checked(parent.len()) else { return false };
    prefix.eq_ignore_ascii_case(parent.as_bytes()) && ((include_parent && suffix.is_empty()) || suffix.starts_with(b"\\"))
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
    if !regbackup::plain_name(&name) {
        return None;
    }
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
                let digits = tag[4..].strip_suffix(')')?;
                if digits.len() > 8 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) { return None; }
                u32::from_str_radix(digits, 16).ok().filter(|kind| matches!(kind, 0..=5 | 7..=11))?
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

type RawValue = Option<(u32, Vec<u8>)>;

fn raw_value(key: &RegKey, name: &str) -> io::Result<RawValue> {
    registry::target::query_value(key, name, MAX_FILE).map_err(|error| {
        if error.to_string() == "registry value cannot be backed up" { io::Error::other("reglarge") } else { error }
    })
}

fn set_raw(key: &RegKey, name: &str, kind: u32, bytes: &[u8]) -> io::Result<()> {
    registry::target::set_value(key, name, kind, bytes)
}

fn same_data(kind: u32, current: &[u8], saved: &[u8]) -> bool {
    if current == saved {
        return true;
    }
    let Some((last, head)) = saved.split_last() else { return false };
    matches!(kind, 1 | 2 | 7) && saved.len() % 2 == 1 && *last == 0 && current.len() == saved.len() && current[..head.len()] == *head
}

fn differs(current: &RawValue, saved: &SavedValue) -> bool {
    current.as_ref().is_some_and(|(kind, bytes)| *kind != saved.kind || !same_data(*kind, bytes, &saved.bytes))
}

fn rollback_values(opened: &[RegKey], priors: Vec<(usize, String, RawValue)>) -> bool {
    let mut ok = true;
    for (key_idx, name, previous) in priors.into_iter().rev() {
        let key = &opened[key_idx];
        let step = match previous {
            Some((kind, bytes)) => set_raw(key, &name, kind, &bytes),
            None => key.delete_value(&name),
        };
        if step.is_err() {
            ok = false;
        }
    }
    ok
}

const SETTING_KEYS: [(bool, &str); 8] = [
    (false, "Software\\Microsoft\\Windows\\CurrentVersion\\Notifications\\Settings"),
    (false, "Control Panel\\NotifyIconSettings"),
    (false, "Software\\Classes\\Local Settings\\Software\\Microsoft\\Windows\\CurrentVersion\\TrayNotify"),
    (true, "SOFTWARE\\Policies\\Microsoft\\Windows\\Device Metadata"),
    (true, "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Device Metadata"),
    (true, "SOFTWARE\\Policies\\Microsoft\\Windows\\DataCollection"),
    (true, "SOFTWARE\\Policies\\Microsoft\\Windows\\Windows Error Reporting"),
    (true, "SOFTWARE\\Policies\\Microsoft\\Windows Defender Security Center\\Systray"),
];

fn setting_key(machine: bool, path: &str) -> bool {
    (!machine && tools::gamebar_name(path).is_some())
        || SETTING_KEYS.iter().any(|&(is_machine, key)| is_machine == machine && matches_key(path, key, true))
}

#[test]
fn every_policy_backup_can_be_restored() {
    for path in tools::policy_keys() {
        assert!(own_key(&format!("{}\\{path}", Hive::Machine.long_name())), "{path}");
        assert!(setting_key(true, path) && !setting_key(false, path), "{path}");
    }
    for path in ["", "\\Notifications", "\\Virus and threat protection", "\\SystrayOther"] {
        let path = format!("SOFTWARE\\Policies\\Microsoft\\Windows Defender Security Center{path}");
        assert!(!own_key(&format!("{}\\{path}", Hive::Machine.long_name())) && !setting_key(true, &path), "{path}");
    }
}

pub(super) struct RegistryImport(Vec<SavedKey>);

impl RegistryImport {
    pub(super) fn parse(bytes: &[u8]) -> Result<Self, &'static str> {
        const BAD_LINE: &str = "contains a line Wisping does not recognise";
        const BAD_DATA: &str = "contains registry data Wisping does not recognise";

        let decoded = decode_checked(bytes).ok_or(BAD_DATA)?;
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
        if invalid_data { return Err(BAD_DATA); }
        for key in &keys {
            if !key.machine && cleaner::history_key(&key.path)
                && (key.values.is_empty() || key.values.iter().any(|v| !cleaner::history_value(&key.path, &v.name)))
            {
                return Err(BAD_DATA);
            }
            if !key.machine && let Some(name) = tools::gamebar_name(&key.path) {
                let [value] = key.values.as_slice() else { return Err(BAD_DATA) };
                if !value.name.eq_ignore_ascii_case(name) || value.kind != 4 || value.bytes.len() != 4 { return Err(BAD_DATA); }
            }
        }
        Ok(Self(keys))
    }

    pub(super) fn admin_only(&self) -> bool {
        self.0.iter().any(|key| key.machine)
    }

    pub(super) fn restores_service(&self) -> bool {
        self.0.iter().any(|key| key.machine && super::super::services::is_service_key(&key.path))
    }

    pub(super) fn replaces_current(&self) -> io::Result<bool> {
        for saved in self.0.iter().filter(|saved| !setting_key(saved.machine, &saved.path)) {
            let Some(key) = optional(registry::target::open_path(saved.machine, &saved.path, KEY_READ | KEY_WOW64_64KEY, None))? else { continue };
            for value in &saved.values {
                if differs(&raw_value(&key, &value.name)?, value) { return Ok(true); }
            }
        }
        Ok(false)
    }

    pub(super) fn apply(self) -> (io::Result<()>, bool) {
        let keys = &self.0;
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
            let guarded = !setting_key(saved.machine, &saved.path);
            for value in &saved.values {
                let prev = match raw_value(key, &value.name) {
                    Ok(prev) if guarded && differs(&prev, value) => {
                        let partial = !rollback_values(&opened, priors) || created;
                        return (Err(io::Error::other("regexists")), partial);
                    }
                    Ok(prev) => prev,
                    Err(error) => {
                        let partial = !rollback_values(&opened, priors) || created;
                        return (Err(error), partial);
                    }
                };
                if let Err(error) = set_raw(key, &value.name, value.kind, &value.bytes) {
                    let partial = !rollback_values(&opened, priors) || created;
                    return (Err(error), partial);
                }
                priors.push((key_idx, value.name.clone(), prev));
            }
        }
        (Ok(()), false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_scope_respects_exact_segments_and_child_only_rules() {
        for key in OWN_KEYS {
            let lower = key.to_ascii_lowercase();
            assert_eq!(own_key(&lower), !CHILD_ONLY.iter().any(|prefix| prefix.eq_ignore_ascii_case(key)));
            assert!(own_key(&format!("{lower}\\Entry")));
            assert!(!matches_key(&format!("{lower}Extra"), key, true));
            assert!(!matches_key(&format!("{lower}/Entry"), key, true));
        }
        for (machine, key) in SETTING_KEYS {
            assert!(setting_key(machine, key));
            assert!(setting_key(machine, &format!("{key}\\Entry")));
            assert!(!setting_key(!machine, key));
            assert!(!setting_key(machine, &format!("{key}Extra")));
        }
    }

    #[test]
    fn history_backups_are_limited_to_the_cleaner_scope() {
        let path = r"Software\Microsoft\Windows\CurrentVersion\Applets\Regedit";
        let check = |root: &str, key: &str, name: &str| {
            let text = format!("{HEADER}\r\n[{root}\\{key}]\r\n\"{name}\"=hex:01,7f\r\n");
            let bytes: Vec<_> = [0xff, 0xfe].into_iter().chain(text.encode_utf16().flat_map(u16::to_le_bytes)).collect();
            RegistryImport::parse(&bytes).is_ok()
        };
        assert!(check("HKEY_CURRENT_USER", path, "LastKey"));
        assert!(!check("HKEY_CURRENT_USER", path, "other"));
        assert!(!check("HKEY_LOCAL_MACHINE", path, "LastKey"));
        assert!(!check("HKEY_CURRENT_USER", &format!("{path}Extra"), "LastKey"));
        for target in cleaner::targets() {
            for spec in target.reg {
                let (key, name) = spec.split_once('|').unwrap_or((&spec, "History"));
                assert!(check("HKEY_CURRENT_USER", key, name));
            }
        }
    }

    #[test]
    fn exported_values_roundtrip_exactly_through_the_import_parser() {
        for kind in 1..=4 {
            for len in 0..=64 {
                let data: Vec<u8> = (0..len).map(|i| (i * 73 + len) as u8).collect();
                let line = regbackup::value_line("A\\\"B", kind, &data);
                if kind == 4 && len < 4 {
                    assert!(line.is_err());
                    continue;
                }
                let text = format!("{HEADER}\r\n[HKEY_CURRENT_USER\\Software\\Classes\\WispingTest]\r\n{}\r\n", line.unwrap());
                let bytes: Vec<_> = [0xff, 0xfe].into_iter().chain(text.encode_utf16().flat_map(u16::to_le_bytes)).collect();
                let parsed = RegistryImport::parse(&bytes).unwrap();
                let value = &parsed.0[0].values[0];
                assert_eq!(value.name, "A\\\"B");
                assert_eq!(value.kind, kind);
                assert_eq!(value.bytes, data);
            }
        }
    }

    #[test]
    fn parsing_a_whole_import_determines_permissions_without_writing() {
        let user = "[HKEY_CURRENT_USER\\Software\\Classes\\WispingTest]";
        let machine = "[HKEY_LOCAL_MACHINE\\SOFTWARE\\Classes\\WispingTest]";
        let bytes = format!("{HEADER}\r\n{user}\r\n\"A\"=dword:00000001\r\n");
        assert!(!RegistryImport::parse(bytes.as_bytes()).unwrap().admin_only());
        let both = format!("{bytes}{machine}\r\n\"B\"=\"value\"\r\n");
        assert!(RegistryImport::parse(both.as_bytes()).unwrap().admin_only());
        for bad in ["\"A\"=-", "[-HKEY_CURRENT_USER\\Software\\Classes\\WispingTest]",
            "[HKEY_CURRENT_USER\\Software\\Classes]", "[HKEY_CURRENT_USER\\Other]", "\"A\"=hex:gg"] {
            assert!(RegistryImport::parse(format!("{bytes}{bad}\r\n").as_bytes()).is_err());
        }
        assert!(RegistryImport::parse(format!("{bytes}\"SymbolicLinkValue\"=hex(6):61,00\r\n").as_bytes()).is_err());
        assert!(RegistryImport::parse(format!("{bytes}\"Bad\"=hex(ff):01\r\n").as_bytes()).is_err());
    }
}
