#![allow(non_snake_case)]
use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::ffi::c_void;

const HEADER: usize = 64;
const ALIGN: usize = 64;

#[unsafe(no_mangle)]
pub unsafe extern "system" fn XMemAlloc(size: usize, _attrs: u64) -> *mut c_void {
    let total = size.saturating_add(HEADER);
    let Ok(layout) = Layout::from_size_align(total, ALIGN) else {
        return std::ptr::null_mut();
    };
    let base = unsafe { alloc_zeroed(layout) };
    if base.is_null() {
        return std::ptr::null_mut();
    }
    unsafe {
        base.cast::<usize>().write(total);
        base.add(HEADER).cast::<c_void>()
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn XMemFree(ptr: *mut c_void, _attrs: u64) {
    if ptr.is_null() {
        return;
    }
    unsafe {
        let base = ptr.cast::<u8>().sub(HEADER);
        let total = base.cast::<usize>().read();
        if let Ok(layout) = Layout::from_size_align(total, ALIGN) {
            dealloc(base, layout);
        }
    }
}
