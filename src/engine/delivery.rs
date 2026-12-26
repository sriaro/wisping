use std::collections::BTreeMap;
use std::ptr::null_mut;

use windows::Win32::Foundation::{E_ACCESSDENIED, E_UNEXPECTED, S_FALSE, S_OK};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CoCreateInstance, CoSetProxyBlanket, EOAC_NONE, RPC_C_AUTHN_LEVEL_CALL, RPC_C_IMP_LEVEL_IMPERSONATE,
};
use windows::Win32::System::Rpc::{RPC_C_AUTHN_WINNT, RPC_C_AUTHZ_NONE};
use windows::Win32::System::Variant::{VARIANT, VT_BSTR, VT_EMPTY, VT_NULL};
use windows::Win32::System::Wmi::{
    IWbemClassObject, IWbemLocator, IWbemServices, WBEM_FLAG_CONNECT_USE_MAX_WAIT, WBEM_FLAG_FORWARD_ONLY,
    WBEM_FLAG_RETURN_IMMEDIATELY, WBEM_FLAG_RETURN_WBEM_COMPLETE, WbemLocator,
};
use windows::core::{BSTR, Error, PCWSTR, Result, w};

const CLASS: &str = "MSFT_DeliveryOptimizationFile";
const WAIT_MS: i32 = 5000;
const COMPLETE: u32 = 1;
const CACHING: u32 = 2;

fn with_service<T: Send>(work: impl FnOnce(&IWbemServices) -> Result<T>) -> Result<T> {
    super::sys::in_apartment(|| {
        let locator: IWbemLocator = unsafe { CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER)? };
        let empty = BSTR::new();
        let namespace = BSTR::from(r"ROOT\Microsoft\Windows\DeliveryOptimization");
        let service = unsafe {
            locator.ConnectServer(&namespace, &empty, &empty, &empty, WBEM_FLAG_CONNECT_USE_MAX_WAIT.0, &empty, None)?
        };
        unsafe {
            CoSetProxyBlanket(&service, RPC_C_AUTHN_WINNT, RPC_C_AUTHZ_NONE, None, RPC_C_AUTHN_LEVEL_CALL,
                RPC_C_IMP_LEVEL_IMPERSONATE, None, EOAC_NONE)?;
        }
        work(&service)
    })
}

fn property(row: &IWbemClassObject, name: PCWSTR) -> Result<VARIANT> {
    let mut value = VARIANT::default();
    unsafe { row.Get(name, 0, &mut value, None, None)? };
    if matches!(value.vt(), VT_EMPTY | VT_NULL) { return Err(E_UNEXPECTED.into()); }
    Ok(value)
}

#[derive(Clone)]
struct File {
    bytes: u64,
    eligible: bool,
}

#[derive(Clone, Default)]
pub(super) struct Cache(BTreeMap<String, File>);

#[derive(Default)]
pub(super) struct Outcome {
    pub freed: u64,
    pub removed: u64,
    pub failed: u64,
}

impl Cache {
    pub fn scan() -> Result<Self> {
        with_service(Self::read)
    }

    fn read(service: &IWbemServices) -> Result<Self> {
        let query = BSTR::from(format!("SELECT FileId, FileSizeInCache, Status, IsPinned FROM {CLASS}").as_str());
        let rows = unsafe {
            service.ExecQuery(&BSTR::from("WQL"), &query, WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY, None)?
        };
        let mut cache = Self::default();
        loop {
            let mut row = [None];
            let mut count = 0;
            let status = unsafe { rows.Next(WAIT_MS, &mut row, &mut count) };
            status.ok()?;
            if status == S_FALSE && count == 0 { break; }
            if status != S_OK || count != 1 { return Err(E_UNEXPECTED.into()); }
            let row = row[0].as_ref().ok_or(E_UNEXPECTED)?;
            let bytes = u64::try_from(&property(row, w!("FileSizeInCache"))?)?;
            if bytes == 0 { continue; }
            let id = property(row, w!("FileId"))?;
            if id.vt() != VT_BSTR { return Err(E_UNEXPECTED.into()); }
            let id = String::try_from(&BSTR::try_from(&id)?).map_err(|_| Error::from(E_UNEXPECTED))?;
            let state = u32::try_from(&property(row, w!("Status"))?)?;
            let pinned = bool::try_from(&property(row, w!("IsPinned"))?)?;
            let eligible = matches!(state, COMPLETE | CACHING) && !pinned;
            if id.trim().is_empty() || id.contains('\0') { return Err(E_UNEXPECTED.into()); }
            if cache.0.insert(id, File { bytes, eligible }).is_some() { return Err(E_UNEXPECTED.into()); }
        }
        Ok(cache)
    }

    fn eligible(&self) -> impl Iterator<Item = (&String, &File)> {
        self.0.iter().filter(|(_, file)| file.eligible)
    }

    pub fn totals(&self) -> (u64, u64) {
        self.eligible().fold((0u64, 0), |(sum, count), (_, file)| (sum.saturating_add(file.bytes), count + 1))
    }

    pub fn clean(&self) -> Result<Outcome> {
        if !super::sys::is_admin() { return Err(E_ACCESSDENIED.into()); }
        if self.eligible().next().is_none() { return Ok(Outcome::default()); }
        with_service(|service| {
            let current = Self::read(service)?;
            let params = delete_signature(service)?;
            self.clear(&current, |id| delete_file(service, &params, id), || Self::read(service))
        })
    }

    fn clear(
        &self, current: &Self, mut remove: impl FnMut(&str) -> Result<()>, rescan: impl FnOnce() -> Result<Self>,
    ) -> Result<Outcome> {
        let mut result = Outcome::default();
        let mut accepted = Vec::new();
        for (id, file) in current.eligible() {
            let Some(old) = self.0.get(id).filter(|old| old.eligible) else { continue; };
            if file.bytes > old.bytes {
                result.failed += 1;
                continue;
            }
            if remove(id).is_ok() { accepted.push((id, file.bytes)); } else { result.failed += 1; }
        }
        if !accepted.is_empty() {
            let after = rescan()?;
            for (id, bytes) in accepted {
                if after.0.contains_key(id) {
                    result.failed += 1;
                } else {
                    result.freed = result.freed.saturating_add(bytes);
                    result.removed += 1;
                }
            }
        }
        Ok(result)
    }
}

fn delete_signature(service: &IWbemServices) -> Result<IWbemClassObject> {
    let mut class = None;
    let mut input = None;
    unsafe {
        service.GetObject(&BSTR::from(CLASS), WBEM_FLAG_RETURN_WBEM_COMPLETE, None, Some(&mut class), None)?;
        class.ok_or(E_UNEXPECTED)?.GetMethod(w!("Delete"), 0, &mut input, null_mut())?;
    }
    input.ok_or_else(|| E_UNEXPECTED.into())
}

fn delete_input(params: &IWbemClassObject, id: &str) -> Result<IWbemClassObject> {
    if id.trim().is_empty() || id.contains('\0') { return Err(E_UNEXPECTED.into()); }
    let input = unsafe { params.SpawnInstance(0)? };
    unsafe {
        input.Put(w!("fileId"), 0, &VARIANT::from(id), 0)?;
        input.Put(w!("deletePinned"), 0, &VARIANT::from(false), 0)?;
    }
    Ok(input)
}

fn delete_file(service: &IWbemServices, params: &IWbemClassObject, id: &str) -> Result<()> {
    let input = delete_input(params, id)?;
    let mut pending = None;
    unsafe {
        service.ExecMethod(&BSTR::from(CLASS), &BSTR::from("Delete"), WBEM_FLAG_RETURN_IMMEDIATELY, None,
            &input, None, Some(&mut pending))?;
    }
    let response = unsafe { pending.ok_or(E_UNEXPECTED)?.GetResultObject(WAIT_MS)? };
    if u32::try_from(&property(&response, w!("ReturnValue"))?)? != 0 { return Err(E_UNEXPECTED.into()); }
    Ok(())
}

#[cfg(test)]
#[test]
fn a_failed_query_leaves_no_object_behind() {
    let query = |service: &IWbemServices| unsafe {
        service.ExecQuery(&BSTR::from("WQL"), &BSTR::from("SELECT * FROM Missing"), WBEM_FLAG_FORWARD_ONLY, None).map(drop)
    };
    let error = std::mem::ManuallyDrop::new(with_service(query).unwrap_err());
    assert!(error.as_ptr().is_null() && error.code() != windows::Win32::Foundation::CO_E_NOTINITIALIZED);
}
