use std::{
    ffi::c_void,
    fs::File,
    os::windows::io::AsRawHandle,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetCurrentThreadId};

#[repr(C)]
struct SystemTimeWin {
    year: u16,
    month: u16,
    day_of_week: u16,
    day: u16,
    hour: u16,
    minute: u16,
    second: u16,
    milliseconds: u16,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetLocalTime(lp_system_time: *mut SystemTimeWin);
}

#[link(name = "dbghelp")]
unsafe extern "system" {
    fn MiniDumpWriteDump(
        process: *mut c_void,
        pid: u32,
        file: *mut c_void,
        flags: u32,
        exception: *const c_void,
        streams: *const c_void,
        callback: *const c_void,
    ) -> i32;
}

/// Default ON unless `GTA6_MINIDUMP=0`.
#[inline]
pub fn enabled() -> bool {
    !std::env::var_os("GTA6_MINIDUMP").is_some_and(|v| v == "0")
}

/// Local wall-clock timestamp `YYYYMMDD-HHMMSS` matching RAGE `*.crash.log` and playtest sessions.
pub fn local_timestamp_tag() -> String {
    let mut st = SystemTimeWin {
        year: 0,
        month: 0,
        day_of_week: 0,
        day: 0,
        hour: 0,
        minute: 0,
        second: 0,
        milliseconds: 0,
    };
    unsafe { GetLocalTime(&mut st) };
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        st.year, st.month, st.day, st.hour, st.minute, st.second
    )
}

/// Writes a lightweight minidump (`MiniDumpWithThreadInfo | MiniDumpWithUnloadedModules`, `0x1020`)
/// to an explicit `path`, attributing `info` to `target_tid` (essential when invoked from a
/// pre-created dumper thread on behalf of a faulting or stack-overflowed thread).
#[allow(dead_code)]
pub unsafe fn capture_to_path(
    path: &Path,
    target_tid: u32,
    info: *mut c_void,
    log: fn(&str),
) -> Option<(PathBuf, u64)> {
    if !enabled() {
        return None;
    }
    #[repr(C, packed(4))]
    struct Exception {
        tid: u32,
        info: *mut c_void,
        remote: i32,
    }
    // MiniDumpNormal (0) | MiniDumpWithUnloadedModules (0x0020) | MiniDumpWithThreadInfo (0x1000)
    const DUMP_FLAGS: u32 = 0x0000_1020;
    let pid = std::process::id();
    let tid = if target_tid != 0 {
        target_tid
    } else {
        unsafe { GetCurrentThreadId() }
    };
    let exc = Exception {
        tid,
        info,
        remote: 0,
    };
    let param = if info.is_null() {
        std::ptr::null()
    } else {
        (&raw const exc).cast()
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let result = File::create(path).and_then(|file| {
        if unsafe {
            MiniDumpWriteDump(
                GetCurrentProcess(),
                pid,
                file.as_raw_handle(),
                DUMP_FLAGS,
                param,
                std::ptr::null(),
                std::ptr::null(),
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error());
        }
        let sz = file.metadata().map(|m| m.len()).unwrap_or(0);
        Ok(sz)
    });
    match result {
        Ok(sz) => {
            log(&format!(
                "MiniDumpWriteDump pid={pid} tid={tid} flags={DUMP_FLAGS:#x} file='{}' bytes={sz}: Ok",
                path.display()
            ));
            Some((path.to_path_buf(), sz))
        }
        Err(e) => {
            log(&format!(
                "MiniDumpWriteDump pid={pid} tid={tid} flags={DUMP_FLAGS:#x} file='{}': Err({e})",
                path.display()
            ));
            None
        }
    }
}

static FATAL_DUMP_STARTED: AtomicBool = AtomicBool::new(false);
static PANIC_DUMP_COUNT: AtomicU32 = AtomicU32::new(0);

/// Captures a one-shot fatal minidump `build/crash-YYYYMMDD-HHMMSS-{pid}.dmp` (used by fatal SEH /
/// breaker fallback when `GTA6_BLACKBOX=0`). Never consumed by non-fatal caught panics.
#[allow(dead_code)]
pub unsafe fn capture_with_info(info: *mut c_void, log: fn(&str)) -> Option<(PathBuf, u64)> {
    if !enabled() {
        return None;
    }
    if FATAL_DUMP_STARTED.swap(true, Ordering::SeqCst) {
        return None;
    }
    let pid = std::process::id();
    let ts = local_timestamp_tag();
    let tid = unsafe { GetCurrentThreadId() };
    let path = super::build_dir().join(format!("crash-{ts}-{pid}.dmp"));
    unsafe { capture_to_path(&path, tid, info, log) }
}

/// Captures a bounded (max 2) non-fatal panic minidump `build/crash-panic-YYYYMMDD-HHMMSS-{pid}.dmp`
/// without consuming `FATAL_DUMP_STARTED`, so a `catch_unwind` panic never blocks a later fatal SEH dump.
#[allow(dead_code)]
pub unsafe fn capture_panic_fallback(log: fn(&str)) {
    if !enabled() {
        return;
    }
    let n = PANIC_DUMP_COUNT.fetch_add(1, Ordering::AcqRel);
    if n >= 2 {
        return;
    }
    let pid = std::process::id();
    let ts = local_timestamp_tag();
    let tid = unsafe { GetCurrentThreadId() };
    let path = super::build_dir().join(format!("crash-panic-{ts}-{pid}.dmp"));
    let _ = unsafe { capture_to_path(&path, tid, std::ptr::null_mut(), log) };
}

// Fatal SEH / breaker fallback minidump entry (does not touch non-fatal panic counter).
#[allow(dead_code)]
pub unsafe fn capture(info: *mut c_void, log: fn(&str)) {
    let _ = unsafe { capture_with_info(info, log) };
}
