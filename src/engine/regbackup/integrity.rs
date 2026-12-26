use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, HLOCAL};
use windows::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
use windows::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, CreateWellKnownSid, DACL_SECURITY_INFORMATION, EqualSid, GetAce,
    GetSecurityDescriptorControl, GetSecurityDescriptorDacl, GetSecurityDescriptorOwner, OWNER_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, SE_DACL_PROTECTED, WinBuiltinAdministratorsSid, WinLocalSystemSid,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_READ, KEY_SET_VALUE, KEY_WOW64_64KEY, REG_OPTION_NON_VOLATILE,
    RegCreateKeyExW, RegGetKeySecurity,
};
use windows::core::{BOOL, PCWSTR, w};
use winreg::RegKey;
use crate::engine::data::{self, Cleanup};
use crate::engine::fsx::{FileIdentity, PinnedDir};

const STORE: &str = "SOFTWARE\\Wisping\\BackupIntegrity\\v1";
const USER_STORE: &str = "Software\\Wisping\\BackupIntegrity\\v1";
const SECURITY: PCWSTR = w!("O:BAG:BAD:P(A;;KA;;;SY)(A;;KA;;;BA)(A;;KR;;;BU)");

fn refused() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, "unprotected")
}

fn privileged_sid(sid: PSID) -> bool {
    [WinLocalSystemSid, WinBuiltinAdministratorsSid].iter().any(|&kind| {
        let mut bytes = [0u64; 9];
        let mut size = std::mem::size_of_val(&bytes) as u32;
        let known = PSID(bytes.as_mut_ptr().cast());
        unsafe { CreateWellKnownSid(kind, None, Some(known), &mut size).is_ok() && EqualSid(sid, known).is_ok() }
    })
}

fn check_descriptor(descriptor: PSECURITY_DESCRIPTOR) -> io::Result<()> {
    use windows::Win32::Security::{IsValidAcl, IsValidSecurityDescriptor};
    if descriptor.0.is_null() || !unsafe { IsValidSecurityDescriptor(descriptor) }.as_bool() {
        return Err(refused());
    }
    let mut control = 0;
    let mut revision = 0;
    unsafe { GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) }.map_err(io::Error::other)?;
    if control & SE_DACL_PROTECTED.0 == 0 {
        return Err(refused());
    }
    let mut owner = PSID::default();
    let mut defaulted = BOOL(0);
    unsafe { GetSecurityDescriptorOwner(descriptor, &mut owner, &mut defaulted) }.map_err(io::Error::other)?;
    if owner.0.is_null() || !privileged_sid(owner) {
        return Err(refused());
    }
    let mut present = BOOL(0);
    let mut acl: *mut ACL = std::ptr::null_mut();
    unsafe { GetSecurityDescriptorDacl(descriptor, &mut present, &mut acl, &mut defaulted) }.map_err(io::Error::other)?;
    if !present.as_bool() || acl.is_null() || !unsafe { IsValidAcl(acl) }.as_bool() {
        return Err(refused());
    }
    for i in 0..unsafe { (*acl).AceCount } {
        let mut raw = std::ptr::null_mut();
        unsafe { GetAce(acl, i as u32, &mut raw) }.map_err(io::Error::other)?;
        let header = unsafe { &*raw.cast::<ACE_HEADER>() };
        if header.AceType != 0 || (header.AceSize as usize) < std::mem::size_of::<ACCESS_ALLOWED_ACE>() {
            return Err(refused());
        }
        let ace = unsafe { &*raw.cast::<ACCESS_ALLOWED_ACE>() };
        let sid = PSID((&raw const ace.SidStart).cast_mut().cast());
        let read_only = KEY_READ.0 | 0x8000_0000 | 0x2000_0000;
        if !privileged_sid(sid) && ace.Mask & !read_only != 0 {
            return Err(refused());
        }
    }
    Ok(())
}

fn check_store(key: &RegKey) -> io::Result<()> {
    let flags = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
    let mut size = 0;
    let status = unsafe { RegGetKeySecurity(HKEY(key.raw_handle()), flags, None, &mut size) };
    if status != ERROR_INSUFFICIENT_BUFFER || size == 0 || size > 65536 {
        return Err(refused());
    }
    let mut bytes = vec![0usize; (size as usize).div_ceil(std::mem::size_of::<usize>())];
    let descriptor = PSECURITY_DESCRIPTOR(bytes.as_mut_ptr().cast());
    unsafe { RegGetKeySecurity(HKEY(key.raw_handle()), flags, Some(descriptor), &mut size) }.ok().map_err(io::Error::other)?;
    check_descriptor(descriptor)
}

pub(in crate::engine) fn receipt(file: &Path, bytes: &[u8]) -> io::Result<String> {
    let id = file.parent().and_then(Path::file_name).ok_or_else(refused)?;
    let name = file.file_name().ok_or_else(refused)?;
    let mut digest = blake3::Hasher::new();
    digest.update(b"Wisping privileged registry backup v1\0");
    for part in [id, name] {
        let wide: Vec<u16> = part.encode_wide().collect();
        digest.update(&(wide.len() as u64).to_le_bytes());
        for unit in wide {
            digest.update(&unit.to_le_bytes());
        }
    }
    digest.update(bytes);
    Ok(digest.finalize().to_hex().to_string())
}

pub(in crate::engine) fn protected_store(store: &str) -> io::Result<RegKey> {
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(SECURITY, 1, &mut descriptor, None) }
        .map_err(io::Error::other)?;
    let _guard = crate::engine::fsx::LocalMem(HLOCAL(descriptor.0));
    let attributes = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: BOOL(0),
    };
    let path: Vec<u16> = store.encode_utf16().chain([0]).collect();
    let mut handle = HKEY::default();
    unsafe {
        RegCreateKeyExW(HKEY_LOCAL_MACHINE, PCWSTR(path.as_ptr()), None, PCWSTR::null(), REG_OPTION_NON_VOLATILE,
            KEY_READ | KEY_SET_VALUE | KEY_WOW64_64KEY, Some(&attributes), &mut handle, None)
    }.ok().map_err(io::Error::other)?;
    let key = RegKey::predef(handle.0);
    let expected = format!("\\Registry\\Machine\\{store}");
    if !crate::engine::registry::target::same(&crate::engine::registry::target::native_name(&key)?, &expected)
        || crate::engine::registry::target::is_symlink_key(&key)?
    {
        return Err(refused());
    }
    check_store(&key)?;
    Ok(key)
}

pub(in crate::engine) fn open_protected(store: &str, write: bool) -> io::Result<Option<RegKey>> {
    let access = winreg::enums::KEY_READ | winreg::enums::KEY_WOW64_64KEY | if write { winreg::enums::KEY_SET_VALUE } else { 0 };
    let key = match crate::engine::registry::target::open(true, store, access, false) {
        Ok(key) => key,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    check_store(&key)?;
    Ok(Some(key))
}

fn scoped(name: &str, identity: FileIdentity) -> String {
    let mut hash = blake3::Hasher::new();
    hash.update(b"Wisping backup copy v2\0");
    hash.update(name.as_bytes());
    hash.update(&identity.0.to_le_bytes());
    hash.update(&identity.1);
    format!("v2-{}", hash.finalize().to_hex())
}

fn parent(file: &Path) -> io::Result<PinnedDir> {
    PinnedDir::open(file.parent().ok_or_else(refused)?)
}

pub(in crate::engine) fn copy_receipt(dir: &PinnedDir, file: &Path, bytes: &[u8]) -> io::Result<String> {
    Ok(scoped(&receipt(file, bytes)?, dir.identity()?))
}

fn present(key: &RegKey, name: &str) -> io::Result<bool> {
    match key.get_value::<u32, _>(name) {
        Ok(value) => Ok(value == 1),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

enum Proof { Scoped, Shared }

fn proof(key: &impl ReceiptStore, copy: &str, shared: Option<&str>) -> io::Result<Option<Proof>> {
    if key.contains(copy)? { return Ok(Some(Proof::Scoped)); }
    if let Some(name) = shared && key.contains(name)? { return Ok(Some(Proof::Shared)); }
    Ok(None)
}

fn matches_copy(key: &RegKey, dir: &PinnedDir, file: &Path, bytes: &[u8]) -> io::Result<bool> {
    let name = receipt(file, bytes)?;
    Ok(proof(key, &scoped(&name, dir.identity()?), Some(&name))?.is_some())
}

pub(in crate::engine) fn record(file: &Path, bytes: &[u8]) -> io::Result<()> {
    let key = protected_store(STORE)?;
    key.set_value(copy_receipt(&parent(file)?, file, bytes)?, &1u32)
}

pub(in crate::engine) fn verify_in(dir: &PinnedDir, file: &Path, bytes: &[u8]) -> io::Result<bool> {
    let Some(key) = open_protected(STORE, false)? else { return Ok(false) };
    matches_copy(&key, dir, file, bytes)
}

pub(in crate::engine) fn has_records() -> io::Result<bool> {
    let Some(key) = open_protected(STORE, false)? else { return Ok(false) };
    Ok(key.enum_values().next().is_some())
}

fn user_record(id: &str, access: u32, create: bool) -> io::Result<RegKey> {
    if id.is_empty() || id.contains('\\') || !crate::engine::registry::target::valid_path(id) {
        return Err(refused());
    }
    let access = winreg::enums::KEY_READ | winreg::enums::KEY_WOW64_64KEY | access;
    crate::engine::registry::target::open(false, &format!("{USER_STORE}\\{id}"), access, create)
}

fn backup_id(file: &Path) -> io::Result<&str> {
    file.parent().and_then(Path::file_name).and_then(|id| id.to_str()).ok_or_else(refused)
}

pub(in crate::engine) fn record_user(file: &Path, bytes: &[u8]) -> io::Result<()> {
    user_record(backup_id(file)?, winreg::enums::KEY_SET_VALUE, true)?.set_value(copy_receipt(&parent(file)?, file, bytes)?, &1u32)
}

pub(in crate::engine) fn verify_user(dir: &PinnedDir, file: &Path, bytes: &[u8]) -> bool {
    let Ok(id) = backup_id(file) else { return false };
    user_record(id, 0, false).and_then(|key| matches_copy(&key, dir, file, bytes)).unwrap_or(false)
}

pub(in crate::engine) fn forget_if_removed(dir: &PinnedDir, file: &Path, bytes: &[u8], elevated: bool) {
    match crate::engine::optional(std::fs::symlink_metadata(file)) {
        Ok(None) => {}
        Ok(Some(_)) => return,
        Err(error) => return data::report_cleanup(Cleanup::Receipts, Err(error)),
    }
    match backup_id(file).and_then(|id| Ok((id, copy_receipt(dir, file, bytes)?))) {
        Ok((id, name)) => forget_copies(id, &[name], elevated),
        Err(error) => data::report_cleanup(Cleanup::Receipts, Err(error)),
    }
}

pub(in crate::engine) trait ReceiptStore {
    fn contains(&self, name: &str) -> io::Result<bool>;
    fn insert(&self, name: &str) -> io::Result<()>;
    fn remove(&self, name: &str) -> io::Result<()>;
}

impl ReceiptStore for RegKey {
    fn contains(&self, name: &str) -> io::Result<bool> { present(self, name) }
    fn insert(&self, name: &str) -> io::Result<()> { self.set_value(name, &1u32) }
    fn remove(&self, name: &str) -> io::Result<()> { self.delete_value(name) }
}

pub(in crate::engine) struct ReceiptMove<K: ReceiptStore = RegKey> {
    source: String,
    destination: String,
    stores: Vec<(K, bool)>,
    shared: Option<(K, String)>,
    committed: bool,
}

impl<K: ReceiptStore> Default for ReceiptMove<K> {
    fn default() -> Self {
        Self::new(String::new(), String::new())
    }
}

impl ReceiptMove {
    pub(in crate::engine) fn prepare(
        path: &Path, bytes: &[u8], from: &PinnedDir, to: &PinnedDir, required: Option<super::Hive>,
    ) -> io::Result<Self> {
        let name = receipt(path, bytes)?;
        let source = scoped(&name, from.identity()?);
        let destination = scoped(&name, to.identity()?);
        if source == destination { return Err(refused()); }
        let mut transfer = Self::new(source, destination);
        let id = backup_id(path)?;
        let user = match user_record(id, 0, false) {
            Ok(key) => Some(key),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        transfer.stage_store(user, &name, required == Some(super::Hive::User), || {
            user_record(id, winreg::enums::KEY_SET_VALUE, false)
        })?;
        transfer.stage_store(open_protected(STORE, false)?, &name, required == Some(super::Hive::Machine), || {
            open_protected(STORE, true)?.ok_or_else(refused)
        })?;
        transfer.validate()?;
        Ok(transfer)
    }
}

impl<K: ReceiptStore> ReceiptMove<K> {
    fn new(source: String, destination: String) -> Self {
        Self { source, destination, committed: false, stores: Vec::new(), shared: None }
    }

    fn stage_store(&mut self, key: Option<K>, name: &str, required: bool, write: impl FnOnce() -> io::Result<K>) -> io::Result<()> {
        if let Some(key) = key {
            match proof(&key, &self.source, required.then_some(name))? {
                Some(Proof::Scoped) => return self.stage(write()?),
                Some(Proof::Shared) => {
                    self.shared = Some((key, name.to_owned()));
                    return Ok(());
                }
                None => {}
            }
        }
        if required { return Err(refused()); }
        Ok(())
    }

    fn stage(&mut self, key: K) -> io::Result<()> {
        if !key.contains(&self.source)? { return Err(refused()); }
        let created = !key.contains(&self.destination)?;
        if created { key.insert(&self.destination)?; }
        self.stores.push((key, created));
        Ok(())
    }

    pub(in crate::engine) fn validate(&self) -> io::Result<()> {
        for (key, _) in &self.stores {
            if !key.contains(&self.source)? || !key.contains(&self.destination)? { return Err(refused()); }
        }
        if let Some((key, name)) = &self.shared && !key.contains(name)? { return Err(refused()); }
        Ok(())
    }

    pub(in crate::engine) fn commit(&mut self) { self.committed = true; }

    pub(in crate::engine) fn removed_source(&self) {
        for (key, _) in &self.stores {
            data::report_cleanup(Cleanup::Receipts, retry_cleanup(|| key.remove(&self.source)));
        }
    }
}

impl<K: ReceiptStore> Drop for ReceiptMove<K> {
    fn drop(&mut self) {
        if !self.committed {
            for (key, created) in &self.stores {
                if *created { data::report_cleanup(Cleanup::Receipts, retry_cleanup(|| key.remove(&self.destination))); }
            }
        }
    }
}

pub(in crate::engine) fn user_id_in_use(id: &str) -> bool {
    user_record(id, 0, false).is_ok_and(|key| key.enum_values().next().is_some())
}

fn retry_cleanup(mut remove: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    match crate::engine::ignore_missing(remove()) {
        Err(error) if !matches!(error.kind(), io::ErrorKind::PermissionDenied | io::ErrorKind::InvalidData) => {
            crate::engine::ignore_missing(remove())
        }
        result => result,
    }
}

fn remove_matching(receipts: &[String], mut remove: impl FnMut(&str) -> io::Result<()>) -> io::Result<()> {
    let mut result = Ok(());
    for receipt in receipts {
        result = result.and(retry_cleanup(|| remove(receipt)));
    }
    result
}

pub(in crate::engine) fn forget_copies(id: &str, receipts: &[String], elevated: bool) {
    if receipts.is_empty() { return; }
    let user = crate::engine::ignore_missing(user_record(id, winreg::enums::KEY_SET_VALUE, false)
        .and_then(|key| remove_matching(receipts, |name| key.remove(name))));
    data::report_cleanup(Cleanup::Receipts, user);
    if elevated {
        let admin = open_protected(STORE, true).and_then(|store| match store {
            Some(key) => remove_matching(receipts, |name| key.remove(name)),
            None => Ok(()),
        });
        data::report_cleanup(Cleanup::Receipts, admin);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, collections::HashSet, rc::Rc};
    #[derive(Clone, Default)]
    struct Records(Rc<RefCell<HashSet<String>>>);
    impl ReceiptStore for Records {
        fn contains(&self, name: &str) -> io::Result<bool> { Ok(self.0.borrow().contains(name)) }
        fn insert(&self, name: &str) -> io::Result<()> { self.0.borrow_mut().insert(name.into()); Ok(()) }
        fn remove(&self, name: &str) -> io::Result<()> { self.0.borrow_mut().remove(name); Ok(()) }
    }

    #[test]
    fn missing_or_lost_proof_prevents_publication_and_original_removal() -> io::Result<()> {
        let transfer = || ReceiptMove::<Records>::new("source".into(), "destination".into());
        let records = Records::default();
        assert!(transfer().stage_store(None, "legacy", true, || panic!()).is_err());
        assert!(transfer().stage_store(Some(records.clone()), "legacy", true, || panic!()).is_err());
        transfer().stage_store(None, "legacy", false, || panic!())?;
        records.insert("source")?;
        assert!(transfer().stage_store(Some(records.clone()), "legacy", true, || {
            records.remove("source")?;
            Ok(records.clone())
        }).is_err());
        for missing in ["destination", "source"] {
            records.insert("source")?;
            let mut staged = transfer();
            staged.stage_store(Some(records.clone()), "legacy", true, || Ok(records.clone()))?;
            staged.validate()?;
            records.remove(missing)?;
            assert!(staged.validate().is_err());
            drop(staged);
            assert!(!records.contains("destination")?);
        }
        records.insert("legacy")?;
        let mut legacy = transfer();
        legacy.stage_store(Some(records.clone()), "legacy", true, || panic!())?;
        legacy.validate()?;
        legacy.removed_source();
        assert!(records.contains("legacy")?);
        records.remove("legacy")?;
        assert!(legacy.validate().is_err());
        Ok(())
    }

    #[test]
    fn migration_retires_only_the_removed_copy_and_rolls_back_new_receipts() -> io::Result<()> {
        for (commit, removed, existing) in [(false, false, false), (false, false, true), (true, false, false), (true, true, false)] {
            let records = Records::default();
            records.insert("source")?;
            if existing { records.insert("destination")?; }
            let mut transfer = ReceiptMove::new("source".into(), "destination".into());
            transfer.stage(records.clone())?;
            assert!(records.contains("source")? && records.contains("destination")?);
            if commit { transfer.commit(); }
            if removed { transfer.removed_source(); }
            drop(transfer);
            assert_eq!(records.contains("source")?, !removed);
            assert_eq!(records.contains("destination")?, existing || commit);
        }
        Ok(())
    }

    #[test]
    fn identical_backups_on_separate_volumes_or_in_separate_folders_are_independent() -> io::Result<()> {
        let name = receipt(Path::new("20261218-120000/0001.reg"), b"same")?;
        let a = scoped(&name, (1, [1; 16]));
        let b = scoped(&name, (2, [1; 16]));
        let c = scoped(&name, (1, [2; 16]));
        let mut records = vec![a.clone(), b.clone(), c.clone(), name.clone()];
        remove_matching(&[a], |key| { records.retain(|record| record != key); Ok(()) })?;
        assert_eq!(records, [b, c, name]);
        Ok(())
    }

    #[test]
    fn cleanup_retries_transient_errors_and_reports_denied_records_without_stopping() {
        let mut calls = Vec::new();
        let names = ["absent", "busy", "denied", "next"].map(String::from);
        let error = remove_matching(&names, |name| {
            calls.push(name.to_owned());
            match name {
                "absent" => Err(io::ErrorKind::NotFound.into()),
                "busy" if calls.len() == 2 => Err(io::ErrorKind::WouldBlock.into()),
                "denied" => Err(io::ErrorKind::PermissionDenied.into()),
                _ => Ok(()),
            }
        }).unwrap_err();
        assert_eq!(calls, ["absent", "busy", "busy", "denied", "next"]);
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        let _serial = data::TEST_CLEANUP.lock().unwrap();
        data::report_cleanup(Cleanup::Receipts, Err(error));
        let (kind, warning) = data::take_cleanup_error().unwrap();
        assert!(matches!(kind, Cleanup::Receipts));
        assert_eq!(warning.kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn same_timestamp_different_contents_keep_independent_receipts() -> io::Result<()> {
        let path = Path::new("20261218-120000/0001.reg");
        let first = receipt(path, b"first")?;
        let second = receipt(path, b"second")?;
        let mut records = vec![first.clone(), second.clone()];
        remove_matching(&[], |_| panic!())?;
        remove_matching(&[first], |name| { records.retain(|record| record != name); Ok(()) })?;
        assert_eq!(records, [second]);
        Ok(())
    }
}
