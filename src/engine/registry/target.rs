use std::io;

use windows::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows::Wdk::System::Registry::{
    KeyNameInformation, KeyValueFullInformation, KeyValuePartialInformation, NtCreateKey, NtDeleteKey, NtEnumerateValueKey,
    NtOpenKey, NtQueryKey, NtQueryValueKey, NtSetValueKey,
};
use windows::Win32::Foundation::{HANDLE, NTSTATUS, OBJ_CASE_INSENSITIVE, OBJ_OPENLINK, RtlNtStatusToDosError, UNICODE_STRING};
use windows::Win32::Globalization::{CSTR_EQUAL, CompareStringOrdinal};
use windows::Win32::System::Registry::{HKEY, REG_CREATED_NEW_KEY, RegOpenCurrentUser};
use windows::core::PWSTR;
use winreg::RegKey;
use winreg::enums::{KEY_CREATE_SUB_KEY, KEY_READ, KEY_WOW64_64KEY, REG_LINK};

pub(in crate::engine) const DELETE: u32 = 0x0001_0000;

const BUFFER_OVERFLOW: i32 = 0x8000_0005_u32 as i32;
const BUFFER_TOO_SMALL: i32 = 0xC000_0023_u32 as i32;
const NAME_NOT_FOUND: i32 = 0xC000_0034_u32 as i32;
const NO_MORE_ENTRIES: i32 = 0x8000_001A_u32 as i32;
const LONGEST_NAME: u64 = 2 * 16384;

pub(in crate::engine) type Value = (u32, Vec<u8>);

fn refused() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, "reglink")
}

fn nt_result(status: NTSTATUS) -> io::Result<()> {
    if status.0 < 0 {
        Err(io::Error::from_raw_os_error(unsafe { RtlNtStatusToDosError(status) } as i32))
    } else {
        Ok(())
    }
}

pub(in crate::engine) fn open_root(machine: bool, flags: u32) -> io::Result<RegKey> {
    if !machine {
        let mut key = HKEY::default();
        let status = unsafe { RegOpenCurrentUser(flags, &mut key) };
        return if status.0 == 0 { Ok(RegKey::predef(key.0)) } else { Err(io::Error::from_raw_os_error(status.0 as i32)) };
    }
    let mut wide: Vec<u16> = "\\Registry\\Machine".encode_utf16().collect();
    let length = (wide.len() * 2) as u16;
    let name = UNICODE_STRING { Length: length, MaximumLength: length, Buffer: PWSTR(wide.as_mut_ptr()) };
    let attributes = OBJECT_ATTRIBUTES {
        Length: std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32,
        ObjectName: &name,
        Attributes: OBJ_CASE_INSENSITIVE,
        ..Default::default()
    };
    let mut key = HANDLE::default();
    let status = unsafe { NtOpenKey(&mut key, flags, &attributes) };
    nt_result(status)?;
    let key = RegKey::predef(key.0);
    if !same(&native_name(&key)?, "\\Registry\\Machine") {
        return Err(refused());
    }
    Ok(key)
}

pub(in crate::engine) fn same(a: &str, b: &str) -> bool {
    let a: Vec<u16> = a.encode_utf16().collect();
    let b: Vec<u16> = b.encode_utf16().collect();
    unsafe { CompareStringOrdinal(&a, &b, true) == CSTR_EQUAL }
}

pub(in crate::engine) fn native_name(key: &RegKey) -> io::Result<String> {
    let mut words = vec![0u32; 128];
    loop {
        let mut needed = 0;
        let status = unsafe { NtQueryKey(HANDLE(key.raw_handle()), KeyNameInformation,
            Some(words.as_mut_ptr().cast()), (words.len() * 4) as u32, &mut needed) };
        if status.0 >= 0 {
            let length = words[0] as usize;
            if !length.is_multiple_of(2) || length > words.len() * 4 - 4 {
                return Err(refused());
            }
            let name = unsafe { std::slice::from_raw_parts(words.as_ptr().add(1).cast::<u16>(), length / 2) };
            return String::from_utf16(name).map_err(io::Error::other);
        }
        if needed as usize <= words.len() * 4 || needed > 65536 {
            return Err(refused());
        }
        words.resize((needed as usize).div_ceil(4), 0);
    }
}

pub(in crate::engine) fn open_child(parent: &RegKey, part: &str, flags: u32) -> io::Result<RegKey> {
    child(parent, part, flags, None)
}

pub(in crate::engine) fn open_read(parent: &RegKey, part: &str) -> io::Result<RegKey> {
    open_child(parent, part, KEY_READ | KEY_WOW64_64KEY)
}

fn child(parent: &RegKey, part: &str, flags: u32, created: Option<&mut bool>) -> io::Result<RegKey> {
    if !valid_component(part) {
        return Err(refused());
    }
    let expected = format!("{}\\{part}", native_name(parent)?);
    let mut wide: Vec<u16> = part.encode_utf16().collect();
    let length = u16::try_from(wide.len() * 2).map_err(|_| refused())?;
    let name = UNICODE_STRING { Length: length, MaximumLength: length, Buffer: PWSTR(wide.as_mut_ptr()) };
    let attributes = OBJECT_ATTRIBUTES {
        Length: std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: HANDLE(parent.raw_handle()),
        ObjectName: &name,
        Attributes: OBJ_CASE_INSENSITIVE | OBJ_OPENLINK,
        ..Default::default()
    };
    let mut handle = HANDLE::default();
    let mut disposition = 0;
    let status = unsafe {
        if created.is_some() { NtCreateKey(&mut handle, flags, &attributes, None, None, 0, Some(&mut disposition)) }
        else { NtOpenKey(&mut handle, flags, &attributes) }
    };
    nt_result(status)?;
    if let Some(created) = created { *created |= disposition == REG_CREATED_NEW_KEY.0; }
    let child = RegKey::predef(handle.0);
    if !same(&native_name(&child)?, &expected) {
        return Err(refused());
    }
    match child.get_raw_value("SymbolicLinkValue") {
        Ok(value) if value.vtype == REG_LINK => return Err(refused()),
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    Ok(child)
}

pub(in crate::engine) fn open(machine: bool, path: &str, flags: u32, create: bool) -> io::Result<RegKey> {
    let mut created = false;
    open_path(machine, path, flags, create.then_some(&mut created))
}

fn valid_component(part: &str) -> bool {
    !matches!(part, "" | "." | "..") && !part.bytes().any(|byte| matches!(byte, 0 | b'\\'))
}

pub(in crate::engine) fn valid_path(path: &str) -> bool {
    path.split('\\').all(valid_component)
}

pub(in crate::engine) fn open_path(machine: bool, path: &str, flags: u32, mut created: Option<&mut bool>) -> io::Result<RegKey> {
    let create = created.is_some();
    if !valid_path(path) { return Err(refused()); }
    let parts: Vec<&str> = path.split('\\').collect();
    let traversal = KEY_READ | KEY_WOW64_64KEY | if create { KEY_CREATE_SUB_KEY } else { 0 };
    let mut key = open_root(machine, traversal)?;
    let root_name = native_name(&key)?;
    let mut logical = String::new();
    for (index, part) in parts.iter().copied().enumerate() {
        let access = if index + 1 == parts.len() { flags } else { traversal };
        if !logical.is_empty() { logical.push('\\'); }
        logical.push_str(part);
        let alias = if machine && logical.eq_ignore_ascii_case("SYSTEM\\CurrentControlSet") {
            let system = open_read(&open_root(true, KEY_READ | KEY_WOW64_64KEY)?, "SYSTEM")?;
            let select = open_read(&system, "Select")?;
            let current: u32 = select.get_value("Current")?;
            Some(format!("{root_name}\\SYSTEM\\ControlSet{current:03}"))
        } else if machine && ["AppID", "PROTOCOLS", "TypeLib"].iter().any(|alias|
            logical.eq_ignore_ascii_case(&format!("SOFTWARE\\Classes\\Wow6432Node\\{alias}"))) {
            Some(format!("{root_name}\\SOFTWARE\\Classes\\{part}"))
        } else if !machine && logical.eq_ignore_ascii_case("Software\\Classes") {
            Some(format!("{root_name}_Classes"))
        } else {
            None
        };
        key = if let Some(alias) = alias {
            match key.open_subkey_with_flags(part, access) {
                Ok(next) => {
                    let actual = native_name(&next)?;
                    let direct = format!("{}\\{part}", native_name(&key)?);
                    if !same(&actual, &alias) && (machine || !same(&actual, &direct)) { return Err(refused()); }
                    next
                }
                Err(error) if create && error.kind() == io::ErrorKind::NotFound => child(&key, part, access, created.as_deref_mut())?,
                Err(error) => return Err(error),
            }
        } else {
            child(&key, part, access, created.as_deref_mut())?
        };
    }
    Ok(key)
}

pub(in crate::engine) struct Tree {
    entries: Vec<(String, RegKey)>,
}

impl Tree {
    pub(in crate::engine) fn open(key: RegKey, flags: u32) -> io::Result<Self> {
        let mut entries = vec![(String::new(), key)];
        let mut index = 0;
        while index < entries.len() {
            let (path, key) = &entries[index];
            let mut children = Vec::new();
            for name in key.enum_keys() {
                let name = name?;
                let child = open_child(key, &name, flags)?;
                let path = if path.is_empty() { name } else { format!("{path}\\{name}") };
                children.push((path, child));
                if entries.len() + children.len() > 65536 { return Err(refused()); }
            }
            entries.extend(children);
            index += 1;
        }
        Ok(Self { entries })
    }

    pub(in crate::engine) fn entries(&self) -> &[(String, RegKey)] { &self.entries }

}

pub(in crate::engine) fn delete_key(key: &RegKey) -> io::Result<()> {
    nt_result(unsafe { NtDeleteKey(HANDLE(key.raw_handle())) })
}

fn unsaved() -> io::Error {
    io::Error::other("registry value cannot be backed up")
}

fn counted(name: &[u16]) -> io::Result<UNICODE_STRING> {
    let length = u16::try_from(name.len() * 2).map_err(|_| io::Error::other("registry value name is too long"))?;
    Ok(UNICODE_STRING { Length: length, MaximumLength: length, Buffer: PWSTR(name.as_ptr().cast_mut()) })
}

fn field(bytes: &[u8], offset: usize) -> usize {
    u32::from_le_bytes([bytes[offset], bytes[offset + 1], bytes[offset + 2], bytes[offset + 3]]) as usize
}

fn value_info(limit: u64, mut call: impl FnMut(&mut [u32], &mut u32) -> NTSTATUS) -> io::Result<Option<Vec<u32>>> {
    let mut words = vec![0u32; 128];
    for _ in 0..16 {
        let mut needed = 0;
        let status = call(&mut words, &mut needed);
        match status.0 {
            NAME_NOT_FOUND | NO_MORE_ENTRIES => return Ok(None),
            BUFFER_OVERFLOW | BUFFER_TOO_SMALL if needed as usize > words.len() * 4 => {
                if u64::from(needed) > limit { return Err(unsaved()); }
                words.resize((needed as usize).div_ceil(4), 0);
            }
            _ => {
                nt_result(status)?;
                return Ok(Some(words));
            }
        }
    }
    Err(io::Error::other("itemchanged"))
}

fn as_bytes(words: &[u32]) -> &[u8] {
    unsafe { std::slice::from_raw_parts(words.as_ptr().cast::<u8>(), words.len() * 4) }
}

fn data_at(bytes: &[u8], offset: usize, length: usize, limit: u64) -> io::Result<Vec<u8>> {
    if length as u64 > limit {
        return Err(unsaved());
    }
    if length == 0 {
        return Ok(Vec::new());
    }
    bytes.get(offset..offset.checked_add(length).ok_or_else(unsaved)?).map(<[u8]>::to_vec).ok_or_else(unsaved)
}

pub(in crate::engine) fn query_value(key: &RegKey, name: &str, limit: u64) -> io::Result<Option<Value>> {
    let wide: Vec<u16> = name.encode_utf16().collect();
    let name = counted(&wide)?;
    let Some(words) = value_info(limit.saturating_add(12), |words, needed| unsafe {
        NtQueryValueKey(HANDLE(key.raw_handle()), &name, KeyValuePartialInformation, Some(words.as_mut_ptr().cast()), (words.len() * 4) as u32, needed)
    })? else { return Ok(None) };
    let bytes = as_bytes(&words);
    Ok(Some((field(bytes, 4) as u32, data_at(bytes, 12, field(bytes, 8), limit)?)))
}

pub(in crate::engine) fn enum_value(key: &RegKey, index: u32, limit: u64) -> io::Result<Option<(Vec<u16>, Value)>> {
    let Some(words) = value_info(limit.saturating_add(LONGEST_NAME + 24), |words, needed| unsafe {
        NtEnumerateValueKey(HANDLE(key.raw_handle()), index, KeyValueFullInformation, Some(words.as_mut_ptr().cast()), (words.len() * 4) as u32, needed)
    })? else { return Ok(None) };
    let bytes = as_bytes(&words);
    let name_length = field(bytes, 16);
    let name = bytes.get(20..20 + name_length).filter(|name| name.len().is_multiple_of(2)).ok_or_else(unsaved)?;
    let name = name.as_chunks::<2>().0.iter().copied().map(u16::from_le_bytes).collect();
    Ok(Some((name, (field(bytes, 4) as u32, data_at(bytes, field(bytes, 8), field(bytes, 12), limit)?))))
}

pub(in crate::engine) fn set_value(key: &RegKey, name: &str, kind: u32, bytes: &[u8]) -> io::Result<()> {
    let wide: Vec<u16> = name.encode_utf16().collect();
    let name = counted(&wide)?;
    let size = u32::try_from(bytes.len()).map_err(|_| unsaved())?;
    nt_result(unsafe { NtSetValueKey(HANDLE(key.raw_handle()), &name, None, kind, Some(bytes.as_ptr().cast()), size) })
}
