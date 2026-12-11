use std::cell::Cell;
use std::sync::OnceLock;

use windows::Win32::System::SystemInformation::{GetLogicalProcessorInformationEx, PROCESSOR_RELATIONSHIP, RelationProcessorCore, SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX};
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadInformation, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN, THREAD_POWER_THROTTLING_CURRENT_VERSION, THREAD_POWER_THROTTLING_EXECUTION_SPEED,
    THREAD_MODE_BACKGROUND_END, THREAD_POWER_THROTTLING_STATE, THREAD_PRIORITY_BELOW_NORMAL, THREAD_PRIORITY_NORMAL, ThreadPowerThrottling,
};

pub struct Topology {
    pub logical: usize,
    pub fast_cores: usize,
}

pub fn topology() -> &'static Topology {
    static TOPO: OnceLock<Topology> = OnceLock::new();
    TOPO.get_or_init(|| shape(std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4), &cores()))
}

pub fn shape(allowed: usize, cores: &[(u8, usize)]) -> Topology {
    let logical = allowed.max(1);
    if cores.is_empty() {
        return Topology { logical, fast_cores: logical };
    }
    let total = cores.iter().map(|c| c.1 as u128).sum::<u128>().max(1);
    let top = cores.iter().map(|c| c.0).max().unwrap_or(0);
    let scale = |n: usize| (n as u128 * logical as u128).div_ceil(total).clamp(1, logical as u128) as usize;
    let all = scale(cores.len());
    let fast = scale(cores.iter().filter(|c| c.0 == top).count()).min(all);
    Topology { logical, fast_cores: fast }
}

pub fn io_threads() -> usize {
    topology().logical.clamp(2, 16)
}

pub fn registry_threads() -> usize {
    topology().logical.clamp(2, 8)
}

pub fn compute_threads() -> usize {
    topology().fast_cores.clamp(2, 16)
}

const NORMAL: u8 = 0;
const URGENT: u8 = 1;
const ECO: u8 = 2;

thread_local! {
    static MODE: Cell<u8> = const { Cell::new(NORMAL) };
}

pub fn urgent() {
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
    throttle(Some(false));
    MODE.set(URGENT);
}

pub fn eco() {
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN);
    }
    throttle(Some(true));
    MODE.set(ECO);
}

pub fn normal() {
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_END);
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_NORMAL);
    }
    throttle(None);
    MODE.set(NORMAL);
}

pub fn mode() -> u8 {
    MODE.get()
}

pub fn resume(mode: u8) {
    if MODE.get() == mode {
        return;
    }
    normal();
    match mode {
        URGENT => urgent(),
        ECO => eco(),
        _ => {}
    }
}

fn throttle(on: Option<bool>) {
    let state = THREAD_POWER_THROTTLING_STATE {
        Version: THREAD_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: if on.is_some() { THREAD_POWER_THROTTLING_EXECUTION_SPEED } else { 0 },
        StateMask: if on == Some(true) { THREAD_POWER_THROTTLING_EXECUTION_SPEED } else { 0 },
    };
    unsafe {
        let _ = SetThreadInformation(GetCurrentThread(), ThreadPowerThrottling, &state as *const _ as *const _, std::mem::size_of::<THREAD_POWER_THROTTLING_STATE>() as u32);
    }
}

fn cores() -> Vec<(u8, usize)> {
    let mut len = 0u32;
    unsafe { let _ = GetLogicalProcessorInformationEx(RelationProcessorCore, None, &mut len); }
    if len == 0 {
        return Vec::new();
    }
    let mut buf = vec![0u64; (len as usize).div_ceil(8)];
    if unsafe { GetLogicalProcessorInformationEx(RelationProcessorCore, Some(buf.as_mut_ptr().cast()), &mut len) }.is_err() {
        return Vec::new();
    }
    let bytes = len as usize;
    if bytes > std::mem::size_of_val(buf.as_slice()) { return Vec::new(); }
    let base = buf.as_ptr() as *const u8;
    let head = std::mem::offset_of!(SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX, Anonymous);
    let full = std::mem::size_of::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX>();
    let (mut at, mut out) = (0usize, Vec::new());
    while bytes - at >= head {
        let mut rec = SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX::default();
        let size = unsafe {
            std::ptr::copy_nonoverlapping(base.add(at), (&raw mut rec).cast(), head);
            rec.Size as usize
        };
        if size < head || size > bytes - at { return Vec::new(); }
        unsafe { std::ptr::copy_nonoverlapping(base.add(at), (&raw mut rec).cast(), size.min(full)) };
        if rec.Relationship == RelationProcessorCore {
            let p = unsafe { &rec.Anonymous.Processor };
            if size < head + std::mem::size_of::<PROCESSOR_RELATIONSHIP>() || p.GroupCount != 1 { return Vec::new(); }
            out.push((p.EfficiencyClass, (p.GroupMask[0].Mask.count_ones() as usize).max(1)));
        }
        at += size;
    }
    if at == bytes { out } else { Vec::new() }
}
