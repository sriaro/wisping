use windows::Win32::System::Memory::{HEAP_INFORMATION_CLASS, HeapSetInformation};

#[repr(C)]
struct OptimizeResources {
    version: u32,
    flags: u32,
}

const OPTIMIZE_RESOURCES: HEAP_INFORMATION_CLASS = HEAP_INFORMATION_CLASS(3);

pub fn return_unused() -> bool {
    let request = OptimizeResources { version: 1, flags: 0 };
    unsafe { HeapSetInformation(None, OPTIMIZE_RESOURCES, Some((&raw const request).cast()), std::mem::size_of_val(&request)) }.is_ok()
}

#[cfg(test)]
#[test]
fn unused_heap_pages_can_be_returned() { assert!(return_unused()); }
