use anyhow::{Context, Result, anyhow, bail, ensure};
use libloading::Library;
use parking_lot::Mutex;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};

const S_OK: i32 = 0;
const E_NOINTERFACE: i32 = 0x8000_4002u32 as i32;
const E_FAIL: i32 = 0x8000_4005u32 as i32;
const DXC_CP_UTF8: u32 = 65001;
const DXC_CP_ACP: u32 = 0;
const DXC_OUT_OBJECT: u32 = 1;
const DXC_OUT_ERRORS: u32 = 2;
const DXC_OUT_DISASSEMBLY: u32 = 5;
const DXC_VALIDATOR_FLAGS_IN_PLACE_EDIT: u32 = 1;

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

const IID_IUNKNOWN: Guid = Guid {
    data1: 0x0000_0000,
    data2: 0x0000,
    data3: 0x0000,
    data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
};

// From Windows SDK 10.0.26100.0 um/dxcapi.h
const CLSID_DXC_COMPILER: Guid = Guid {
    data1: 0x73e2_2d93,
    data2: 0xe6ce,
    data3: 0x47f3,
    data4: [0xb5, 0xbf, 0xf0, 0x66, 0x4f, 0x39, 0xc1, 0xb0],
};
const CLSID_DXC_UTILS: Guid = Guid {
    data1: 0x6245_d6af,
    data2: 0x66e0,
    data3: 0x48fd,
    data4: [0x80, 0xb4, 0x4d, 0x27, 0x17, 0x96, 0x74, 0x8c],
};
const CLSID_DXC_VALIDATOR: Guid = Guid {
    data1: 0x8ca3_e215,
    data2: 0xf728,
    data3: 0x4cf3,
    data4: [0x8c, 0xdd, 0x88, 0xaf, 0x91, 0x75, 0x87, 0xa1],
};
const IID_IDXC_COMPILER3: Guid = Guid {
    data1: 0x228B_4687,
    data2: 0x5A6A,
    data3: 0x4730,
    data4: [0x90, 0x0C, 0x97, 0x02, 0xB2, 0x20, 0x3F, 0x54],
};
const IID_IDXC_UTILS: Guid = Guid {
    data1: 0x4605_C4CB,
    data2: 0x2019,
    data3: 0x492A,
    data4: [0xAD, 0xA4, 0x65, 0xF2, 0x0B, 0xB7, 0xD6, 0x7F],
};
const IID_IDXC_RESULT: Guid = Guid {
    data1: 0x5834_6CDA,
    data2: 0xDDE7,
    data3: 0x4497,
    data4: [0x94, 0x61, 0x6F, 0x87, 0xAF, 0x5E, 0x06, 0x59],
};
const IID_IDXC_INCLUDE_HANDLER: Guid = Guid {
    data1: 0x7f61_fc7d,
    data2: 0x950d,
    data3: 0x467f,
    data4: [0xb3, 0xe3, 0x3c, 0x02, 0xfb, 0x49, 0x18, 0x7c],
};
const IID_IDXC_BLOB: Guid = Guid {
    data1: 0x8BA5_FB08,
    data2: 0x5195,
    data3: 0x40e2,
    data4: [0xAC, 0x58, 0x0D, 0x98, 0x9C, 0x3A, 0x01, 0x02],
};
const IID_IDXC_BLOB_UTF8: Guid = Guid {
    data1: 0x3DA6_36C9,
    data2: 0xBA71,
    data3: 0x4024,
    data4: [0xA3, 0x01, 0x30, 0xCB, 0xF1, 0x25, 0x30, 0x5B],
};
const IID_IDXC_VALIDATOR: Guid = Guid {
    data1: 0xA6E8_2BD2,
    data2: 0x1FD7,
    data3: 0x4826,
    data4: [0x98, 0x11, 0x28, 0x57, 0xE7, 0x97, 0xF4, 0x9A],
};

#[repr(C)]
struct DxcBuffer {
    ptr: *const c_void,
    size: usize,
    encoding: u32,
}

#[repr(C)]
struct IUnknownVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
}

#[repr(C)]
struct IDxcBlobVtbl {
    base: IUnknownVtbl,
    get_buffer_pointer: unsafe extern "system" fn(*mut c_void) -> *const c_void,
    get_buffer_size: unsafe extern "system" fn(*mut c_void) -> usize,
}

#[repr(C)]
struct IDxcBlob {
    vtbl: *const IDxcBlobVtbl,
}

#[repr(C)]
struct IDxcBlobEncodingVtbl {
    base: IDxcBlobVtbl,
    get_encoding: unsafe extern "system" fn(*mut c_void, *mut i32, *mut u32) -> i32,
}

#[repr(C)]
struct IDxcBlobEncoding {
    vtbl: *const IDxcBlobEncodingVtbl,
}

#[repr(C)]
struct IDxcBlobUtf8Vtbl {
    base: IDxcBlobEncodingVtbl,
    get_string_pointer: unsafe extern "system" fn(*mut c_void) -> *const i8,
    get_string_length: unsafe extern "system" fn(*mut c_void) -> usize,
}

#[repr(C)]
struct IDxcBlobUtf8 {
    vtbl: *const IDxcBlobUtf8Vtbl,
}

#[repr(C)]
struct IDxcIncludeHandlerVtbl {
    base: IUnknownVtbl,
    load_source: unsafe extern "system" fn(*mut c_void, *const u16, *mut *mut IDxcBlob) -> i32,
}

#[repr(C)]
struct IDxcOperationResultVtbl {
    base: IUnknownVtbl,
    get_status: unsafe extern "system" fn(*mut c_void, *mut i32) -> i32,
    get_result: unsafe extern "system" fn(*mut c_void, *mut *mut IDxcBlob) -> i32,
    get_error_buffer: unsafe extern "system" fn(*mut c_void, *mut *mut IDxcBlobEncoding) -> i32,
}

#[repr(C)]
struct IDxcOperationResult {
    vtbl: *const IDxcOperationResultVtbl,
}

#[repr(C)]
struct IDxcResultVtbl {
    base: IDxcOperationResultVtbl,
    has_output: unsafe extern "system" fn(*mut c_void, u32) -> i32,
    get_output: unsafe extern "system" fn(
        *mut c_void,
        u32,
        *const Guid,
        *mut *mut c_void,
        *mut *mut c_void,
    ) -> i32,
    get_num_outputs: unsafe extern "system" fn(*mut c_void) -> u32,
    get_output_by_index: unsafe extern "system" fn(*mut c_void, u32) -> u32,
    primary_output: unsafe extern "system" fn(*mut c_void) -> u32,
}

#[repr(C)]
struct IDxcResult {
    vtbl: *const IDxcResultVtbl,
}

#[repr(C)]
struct IDxcUtilsVtbl {
    base: IUnknownVtbl,
    create_blob_from_blob: unsafe extern "system" fn(*mut c_void, *mut IDxcBlob, u32, u32, *mut *mut IDxcBlob) -> i32,
    create_blob_from_pinned: unsafe extern "system" fn(*mut c_void, *const c_void, u32, u32, *mut *mut IDxcBlobEncoding) -> i32,
    move_to_blob: unsafe extern "system" fn(*mut c_void, *const c_void, *mut c_void, u32, u32, *mut *mut IDxcBlobEncoding) -> i32,
    create_blob: unsafe extern "system" fn(*mut c_void, *const c_void, u32, u32, *mut *mut IDxcBlobEncoding) -> i32,
    load_file: unsafe extern "system" fn(*mut c_void, *const u16, *const u32, *mut *mut IDxcBlobEncoding) -> i32,
    create_read_only_stream_from_blob: unsafe extern "system" fn(*mut c_void, *mut IDxcBlob, *mut *mut c_void) -> i32,
    create_default_include_handler: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32,
    get_blob_as_utf8: unsafe extern "system" fn(*mut c_void, *mut IDxcBlob, *mut *mut IDxcBlobUtf8) -> i32,
}

#[repr(C)]
struct IDxcUtils {
    vtbl: *const IDxcUtilsVtbl,
}

#[repr(C)]
struct IDxcCompiler3Vtbl {
    base: IUnknownVtbl,
    compile: unsafe extern "system" fn(
        *mut c_void,
        *const DxcBuffer,
        *const *const u16,
        u32,
        *mut c_void,
        *const Guid,
        *mut *mut c_void,
    ) -> i32,
    disassemble: unsafe extern "system" fn(
        *mut c_void,
        *const DxcBuffer,
        *const Guid,
        *mut *mut c_void,
    ) -> i32,
}

#[repr(C)]
struct IDxcCompiler3 {
    vtbl: *const IDxcCompiler3Vtbl,
}

#[repr(C)]
struct IDxcValidatorVtbl {
    base: IUnknownVtbl,
    validate: unsafe extern "system" fn(*mut c_void, *mut IDxcBlob, u32, *mut *mut IDxcOperationResult) -> i32,
}

#[repr(C)]
struct IDxcValidator {
    vtbl: *const IDxcValidatorVtbl,
}

type DxcCreateInstanceFn =
    unsafe extern "system" fn(*const Guid, *const Guid, *mut *mut c_void) -> i32;

unsafe fn com_release(ptr: *mut c_void) {
    if !ptr.is_null() {
        unsafe {
            let vtbl = *(ptr as *const *const IUnknownVtbl);
            ((*vtbl).release)(ptr);
        }
    }
}

unsafe fn com_add_ref(ptr: *mut c_void) {
    if !ptr.is_null() {
        unsafe {
            let vtbl = *(ptr as *const *const IUnknownVtbl);
            ((*vtbl).add_ref)(ptr);
        }
    }
}

struct ComPtr(*mut c_void);
impl Drop for ComPtr {
    fn drop(&mut self) {
        unsafe { com_release(self.0) };
    }
}

fn to_wide_nul(s: &str) -> Vec<u16> {
    let mut v: Vec<u16> = s.encode_utf16().collect();
    v.push(0);
    v
}

unsafe fn from_wide_nul(p: *const u16) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    unsafe {
        while *p.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
    }
}

unsafe fn blob_bytes(blob: *mut IDxcBlob) -> Vec<u8> {
    if blob.is_null() {
        return Vec::new();
    }
    unsafe {
        let ptr = ((*(*blob).vtbl).get_buffer_pointer)(blob as *mut c_void) as *const u8;
        let len = ((*(*blob).vtbl).get_buffer_size)(blob as *mut c_void);
        if ptr.is_null() || len == 0 {
            return Vec::new();
        }
        std::slice::from_raw_parts(ptr, len).to_vec()
    }
}

unsafe fn blob_to_utf8_string(utils: *mut IDxcUtils, blob: *mut IDxcBlob) -> String {
    if blob.is_null() {
        return String::new();
    }
    let mut utf8_blob: *mut IDxcBlobUtf8 = ptr::null_mut();
    let hr = unsafe { ((*(*utils).vtbl).get_blob_as_utf8)(utils as *mut c_void, blob, &mut utf8_blob) };
    if hr >= 0 && !utf8_blob.is_null() {
        let _guard = ComPtr(utf8_blob as *mut c_void);
        unsafe {
            let ptr = ((*(*utf8_blob).vtbl).get_string_pointer)(utf8_blob as *mut c_void) as *const u8;
            let len = ((*(*utf8_blob).vtbl).get_string_length)(utf8_blob as *mut c_void);
            if !ptr.is_null() && len > 0 {
                return String::from_utf8_lossy(std::slice::from_raw_parts(ptr, len)).into_owned();
            }
        }
    }
    let raw = unsafe { blob_bytes(blob) };
    String::from_utf8_lossy(&raw).trim_end_matches('\0').to_string()
}

// Custom COM IDxcIncludeHandler that tracks every transitive #include file path and contents
#[repr(C)]
struct TrackingIncludeHandler {
    vtbl: *const IDxcIncludeHandlerVtbl,
    ref_count: AtomicU32,
    utils: *mut IDxcUtils,
    search_dirs: Vec<PathBuf>,
    recorded: Mutex<BTreeMap<String, Vec<u8>>>,
}

static TRACKING_INCLUDE_VTBL: IDxcIncludeHandlerVtbl = IDxcIncludeHandlerVtbl {
    base: IUnknownVtbl {
        query_interface: tih_query_interface,
        add_ref: tih_add_ref,
        release: tih_release,
    },
    load_source: tih_load_source,
};

unsafe extern "system" fn tih_query_interface(
    this: *mut c_void,
    riid: *const Guid,
    ppv: *mut *mut c_void,
) -> i32 {
    if ppv.is_null() || riid.is_null() {
        return E_FAIL;
    }
    let id = unsafe { *riid };
    if id == IID_IUNKNOWN || id == IID_IDXC_INCLUDE_HANDLER {
        unsafe {
            *ppv = this;
            tih_add_ref(this);
        }
        S_OK
    } else {
        unsafe { *ppv = ptr::null_mut() };
        E_NOINTERFACE
    }
}

unsafe extern "system" fn tih_add_ref(this: *mut c_void) -> u32 {
    let h = unsafe { &*(this as *const TrackingIncludeHandler) };
    h.ref_count.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn tih_release(this: *mut c_void) -> u32 {
    let h = unsafe { &*(this as *const TrackingIncludeHandler) };
    let prev = h.ref_count.fetch_sub(1, Ordering::AcqRel);
    if prev == 1 {
        unsafe {
            let boxed = Box::from_raw(this as *mut TrackingIncludeHandler);
            com_release(boxed.utils as *mut c_void);
            drop(boxed);
        }
        0
    } else {
        prev - 1
    }
}

unsafe extern "system" fn tih_load_source(
    this: *mut c_void,
    p_filename: *const u16,
    pp_include_source: *mut *mut IDxcBlob,
) -> i32 {
    if pp_include_source.is_null() {
        return E_FAIL;
    }
    unsafe { *pp_include_source = ptr::null_mut() };
    let h = unsafe { &*(this as *const TrackingIncludeHandler) };
    let req = unsafe { from_wide_nul(p_filename) };
    let cleaned = req.trim_start_matches("./").trim_start_matches(".\\");

    let mut found: Option<PathBuf> = None;
    let direct = PathBuf::from(&req);
    if direct.is_file() {
        found = Some(direct);
    } else {
        for dir in &h.search_dirs {
            let cand = dir.join(cleaned);
            if cand.is_file() {
                found = Some(cand);
                break;
            }
        }
    }

    let Some(path) = found else {
        return E_FAIL;
    };
    let Ok(bytes) = std::fs::read(&path) else {
        return E_FAIL;
    };
    let canon = std::fs::canonicalize(&path).unwrap_or(path);
    let canon_key = canon.to_string_lossy().replace('\\', "/");

    let mut blob_enc: *mut IDxcBlobEncoding = ptr::null_mut();
    let hr = unsafe {
        ((*(*h.utils).vtbl).create_blob)(
            h.utils as *mut c_void,
            bytes.as_ptr() as *const c_void,
            bytes.len() as u32,
            DXC_CP_UTF8,
            &mut blob_enc,
        )
    };
    if hr < 0 || blob_enc.is_null() {
        return hr;
    }
    h.recorded.lock().insert(canon_key, bytes);
    unsafe { *pp_include_source = blob_enc as *mut IDxcBlob };
    S_OK
}

impl TrackingIncludeHandler {
    fn new(utils: *mut IDxcUtils, search_dirs: Vec<PathBuf>) -> *mut Self {
        unsafe { com_add_ref(utils as *mut c_void) };
        Box::into_raw(Box::new(Self {
            vtbl: &TRACKING_INCLUDE_VTBL,
            ref_count: AtomicU32::new(1),
            utils,
            search_dirs,
            recorded: Mutex::new(BTreeMap::new()),
        }))
    }
}

#[allow(dead_code)]
pub struct DxcRuntime {
    _compiler_lib: Library,
    _dxil_lib: Library,
    compiler_create: DxcCreateInstanceFn,
    dxil_create: DxcCreateInstanceFn,
    pub dxc_dir: PathBuf,
    pub dxcompiler_hash: [u8; 32],
    pub dxil_hash: [u8; 32],
}

unsafe impl Send for DxcRuntime {}
unsafe impl Sync for DxcRuntime {}

static DXC_RUNTIME: OnceLock<DxcRuntime> = OnceLock::new();

pub fn discover_dxc_dir(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(p) = explicit {
        ensure!(
            p.join("dxcompiler.dll").is_file() && p.join("dxil.dll").is_file(),
            "--dxc-dir {} must contain both dxcompiler.dll and dxil.dll",
            p.display()
        );
        return Ok(p.to_path_buf());
    }
    if let Ok(env_dir) = std::env::var("DXC_DIR") {
        let p = PathBuf::from(env_dir);
        if p.join("dxcompiler.dll").is_file() && p.join("dxil.dll").is_file() {
            return Ok(p);
        }
    }
    let kits_root = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    if kits_root.is_dir() {
        let mut versions: Vec<PathBuf> = std::fs::read_dir(kits_root)?
            .filter_map(|e| e.ok())
            .map(|e| e.path().join("x64"))
            .filter(|p| p.join("dxcompiler.dll").is_file() && p.join("dxil.dll").is_file())
            .collect();
        versions.sort();
        if let Some(best) = versions.pop() {
            return Ok(best);
        }
    }
    bail!("could not locate dxcompiler.dll + dxil.dll (set --dxc-dir or DXC_DIR)")
}

pub fn init_dxc_runtime(explicit_dir: Option<&Path>) -> Result<&'static DxcRuntime> {
    if let Some(rt) = DXC_RUNTIME.get() {
        return Ok(rt);
    }
    let dir = discover_dxc_dir(explicit_dir)?;
    let compiler_path = dir.join("dxcompiler.dll");
    let dxil_path = dir.join("dxil.dll");
    let dxcompiler_hash = *blake3::hash(&std::fs::read(&compiler_path)?).as_bytes();
    let dxil_hash = *blake3::hash(&std::fs::read(&dxil_path)?).as_bytes();

    // Load dxil.dll BEFORE dxcompiler.dll so dxcompiler can also resolve dxil if needed
    let dxil_lib = unsafe { Library::new(&dxil_path) }
        .with_context(|| format!("loading {}", dxil_path.display()))?;
    let compiler_lib = unsafe { Library::new(&compiler_path) }
        .with_context(|| format!("loading {}", compiler_path.display()))?;

    let dxil_create: DxcCreateInstanceFn =
        unsafe { *dxil_lib.get::<DxcCreateInstanceFn>(b"DxcCreateInstance\0")? };
    let compiler_create: DxcCreateInstanceFn =
        unsafe { *compiler_lib.get::<DxcCreateInstanceFn>(b"DxcCreateInstance\0")? };

    let rt = DxcRuntime {
        _compiler_lib: compiler_lib,
        _dxil_lib: dxil_lib,
        compiler_create,
        dxil_create,
        dxc_dir: dir,
        dxcompiler_hash,
        dxil_hash,
    };
    let _ = DXC_RUNTIME.set(rt);
    Ok(DXC_RUNTIME.get().unwrap())
}

struct ThreadLocalDxc {
    utils: *mut IDxcUtils,
    compiler: *mut IDxcCompiler3,
    validator: *mut IDxcValidator,
}

impl Drop for ThreadLocalDxc {
    fn drop(&mut self) {
        unsafe {
            com_release(self.validator as *mut c_void);
            com_release(self.compiler as *mut c_void);
            com_release(self.utils as *mut c_void);
        }
    }
}

thread_local! {
    static TL_DXC: RefCell<Option<ThreadLocalDxc>> = const { RefCell::new(None) };
}

fn with_tl_dxc<F, R>(rt: &DxcRuntime, f: F) -> Result<R>
where
    F: FnOnce(&ThreadLocalDxc) -> Result<R>,
{
    TL_DXC.with(|cell| {
        let mut opt = cell.borrow_mut();
        if opt.is_none() {
            let mut utils: *mut c_void = ptr::null_mut();
            let mut compiler: *mut c_void = ptr::null_mut();
            let mut validator: *mut c_void = ptr::null_mut();
            unsafe {
                let hr1 = (rt.compiler_create)(&CLSID_DXC_UTILS, &IID_IDXC_UTILS, &mut utils);
                ensure!(hr1 >= 0 && !utils.is_null(), "DxcCreateInstance(IDxcUtils) failed: {:#x}", hr1);
                let hr2 = (rt.compiler_create)(&CLSID_DXC_COMPILER, &IID_IDXC_COMPILER3, &mut compiler);
                ensure!(hr2 >= 0 && !compiler.is_null(), "DxcCreateInstance(IDxcCompiler3) failed: {:#x}", hr2);
                let hr3 = (rt.dxil_create)(&CLSID_DXC_VALIDATOR, &IID_IDXC_VALIDATOR, &mut validator);
                ensure!(hr3 >= 0 && !validator.is_null(), "DxcCreateInstance(IDxcValidator) failed: {:#x}", hr3);
            }
            *opt = Some(ThreadLocalDxc {
                utils: utils as *mut IDxcUtils,
                compiler: compiler as *mut IDxcCompiler3,
                validator: validator as *mut IDxcValidator,
            });
        }
        f(opt.as_ref().unwrap())
    })
}

pub struct CompiledDxil {
    pub dxil: Vec<u8>,
    pub disassembly: String,
    pub includes: Vec<(String, Vec<u8>)>,
}

pub fn compile_and_validate(
    rt: &DxcRuntime,
    source_name: &str,
    source_bytes: &[u8],
    include_dirs: &[PathBuf],
    entry: &str,
    profile: &str,
    flags: &[String],
    defines: &[String],
) -> Result<CompiledDxil> {
    with_tl_dxc(rt, |tl| {
        let mut wide_args: Vec<Vec<u16>> = Vec::new();
        wide_args.push(to_wide_nul(source_name));
        wide_args.push(to_wide_nul("-E"));
        wide_args.push(to_wide_nul(entry));
        wide_args.push(to_wide_nul("-T"));
        wide_args.push(to_wide_nul(profile));
        for dir in include_dirs {
            wide_args.push(to_wide_nul("-I"));
            wide_args.push(to_wide_nul(&dir.to_string_lossy()));
        }
        for fl in flags {
            wide_args.push(to_wide_nul(fl));
        }
        for def in defines {
            wide_args.push(to_wide_nul("-D"));
            wide_args.push(to_wide_nul(def));
        }
        let arg_ptrs: Vec<*const u16> = wide_args.iter().map(|w| w.as_ptr()).collect();

        let src_buf = DxcBuffer {
            ptr: source_bytes.as_ptr() as *const c_void,
            size: source_bytes.len(),
            encoding: DXC_CP_UTF8,
        };

        let inc_raw = TrackingIncludeHandler::new(tl.utils, include_dirs.to_vec());
        let _inc_guard = ComPtr(inc_raw as *mut c_void);

        let mut res_ptr: *mut c_void = ptr::null_mut();
        let hr = unsafe {
            ((*(*tl.compiler).vtbl).compile)(
                tl.compiler as *mut c_void,
                &src_buf,
                arg_ptrs.as_ptr(),
                arg_ptrs.len() as u32,
                inc_raw as *mut c_void,
                &IID_IDXC_RESULT,
                &mut res_ptr,
            )
        };
        ensure!(hr >= 0 && !res_ptr.is_null(), "IDxcCompiler3::Compile failed: {:#x}", hr);
        let _res_guard = ComPtr(res_ptr);
        let res = res_ptr as *mut IDxcResult;

        let mut status: i32 = 0;
        unsafe { ((*(*res).vtbl).base.get_status)(res as *mut c_void, &mut status) };

        let mut err_text = String::new();
        if unsafe { ((*(*res).vtbl).has_output)(res as *mut c_void, DXC_OUT_ERRORS) } != 0 {
            let mut err_ptr: *mut c_void = ptr::null_mut();
            let hr_e = unsafe {
                ((*(*res).vtbl).get_output)(
                    res as *mut c_void,
                    DXC_OUT_ERRORS,
                    &IID_IDXC_BLOB_UTF8,
                    &mut err_ptr,
                    ptr::null_mut(),
                )
            };
            if hr_e >= 0 && !err_ptr.is_null() {
                let _eg = ComPtr(err_ptr);
                let utf8 = err_ptr as *mut IDxcBlobUtf8;
                unsafe {
                    let p = ((*(*utf8).vtbl).get_string_pointer)(utf8 as *mut c_void) as *const u8;
                    let n = ((*(*utf8).vtbl).get_string_length)(utf8 as *mut c_void);
                    if !p.is_null() && n > 0 {
                        err_text = String::from_utf8_lossy(std::slice::from_raw_parts(p, n)).into_owned();
                    }
                }
            }
        }
        if status < 0 {
            bail!(
                "DXC compile failed for {} (entry={}, profile={}, hr={:#x}):\n{}",
                source_name,
                entry,
                profile,
                status,
                err_text.trim()
            );
        }

        let mut obj_ptr: *mut c_void = ptr::null_mut();
        let hr_obj = unsafe {
            ((*(*res).vtbl).get_output)(
                res as *mut c_void,
                DXC_OUT_OBJECT,
                &IID_IDXC_BLOB,
                &mut obj_ptr,
                ptr::null_mut(),
            )
        };
        ensure!(hr_obj >= 0 && !obj_ptr.is_null(), "DXC missing DXC_OUT_OBJECT");
        let _obj_guard = ComPtr(obj_ptr);
        let raw_dxil = unsafe { blob_bytes(obj_ptr as *mut IDxcBlob) };
        ensure!(raw_dxil.len() >= 32, "DXC emitted empty/truncated DXIL");

        // Explicit dxil.dll validation & in-place signing
        let signed_dxil = validate_and_sign_tl(tl, &raw_dxil)
            .with_context(|| format!("dxil.dll validation failed for {} ({})", source_name, entry))?;

        // Disassemble in-process for compile-time ABI & 121-rule PC contract guard
        let disassembly = disassemble_tl(tl, &signed_dxil)
            .with_context(|| format!("DXC disassemble failed for {} ({})", source_name, entry))?;

        let includes: Vec<(String, Vec<u8>)> = unsafe { &*inc_raw }
            .recorded
            .lock()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();

        Ok(CompiledDxil {
            dxil: signed_dxil,
            disassembly,
            includes,
        })
    })
}

fn validate_and_sign_tl(tl: &ThreadLocalDxc, dxil_bytes: &[u8]) -> Result<Vec<u8>> {
    let mut blob_enc: *mut IDxcBlobEncoding = ptr::null_mut();
    let hr_b = unsafe {
        ((*(*tl.utils).vtbl).create_blob)(
            tl.utils as *mut c_void,
            dxil_bytes.as_ptr() as *const c_void,
            dxil_bytes.len() as u32,
            DXC_CP_ACP,
            &mut blob_enc,
        )
    };
    ensure!(hr_b >= 0 && !blob_enc.is_null(), "IDxcUtils::CreateBlob failed: {:#x}", hr_b);
    let _bg = ComPtr(blob_enc as *mut c_void);

    let mut val_res: *mut IDxcOperationResult = ptr::null_mut();
    let hr_v = unsafe {
        ((*(*tl.validator).vtbl).validate)(
            tl.validator as *mut c_void,
            blob_enc as *mut IDxcBlob,
            DXC_VALIDATOR_FLAGS_IN_PLACE_EDIT,
            &mut val_res,
        )
    };
    ensure!(hr_v >= 0 && !val_res.is_null(), "IDxcValidator::Validate call failed: {:#x}", hr_v);
    let _vg = ComPtr(val_res as *mut c_void);

    let mut status: i32 = 0;
    unsafe { ((*(*val_res).vtbl).get_status)(val_res as *mut c_void, &mut status) };
    if status < 0 {
        let mut err_blob: *mut IDxcBlobEncoding = ptr::null_mut();
        unsafe { ((*(*val_res).vtbl).get_error_buffer)(val_res as *mut c_void, &mut err_blob) };
        let msg = if !err_blob.is_null() {
            let _eg = ComPtr(err_blob as *mut c_void);
            unsafe { blob_to_utf8_string(tl.utils, err_blob as *mut IDxcBlob) }
        } else {
            String::new()
        };
        bail!("IDxcValidator status={:#x}: {}", status, msg.trim());
    }

    let signed = unsafe { blob_bytes(blob_enc as *mut IDxcBlob) };
    ensure!(
        crate::g6dx::is_dxbc_signed(&signed),
        "dxil.dll validation succeeded but DXBC signature hash is zero"
    );
    Ok(signed)
}

fn disassemble_tl(tl: &ThreadLocalDxc, dxil_bytes: &[u8]) -> Result<String> {
    let buf = DxcBuffer {
        ptr: dxil_bytes.as_ptr() as *const c_void,
        size: dxil_bytes.len(),
        encoding: DXC_CP_ACP,
    };
    let mut res_ptr: *mut c_void = ptr::null_mut();
    let hr = unsafe {
        ((*(*tl.compiler).vtbl).disassemble)(
            tl.compiler as *mut c_void,
            &buf,
            &IID_IDXC_RESULT,
            &mut res_ptr,
        )
    };
    ensure!(hr >= 0 && !res_ptr.is_null(), "IDxcCompiler3::Disassemble failed: {:#x}", hr);
    let _rg = ComPtr(res_ptr);
    let res = res_ptr as *mut IDxcResult;

    let mut out_ptr: *mut c_void = ptr::null_mut();
    let hr_o = unsafe {
        ((*(*res).vtbl).get_output)(
            res as *mut c_void,
            DXC_OUT_DISASSEMBLY,
            &IID_IDXC_BLOB,
            &mut out_ptr,
            ptr::null_mut(),
        )
    };
    if hr_o < 0 || out_ptr.is_null() {
        return Err(anyhow!("DXC Disassemble missing DXC_OUT_DISASSEMBLY ({:#x})", hr_o));
    }
    let _og = ComPtr(out_ptr);
    Ok(unsafe { blob_to_utf8_string(tl.utils, out_ptr as *mut IDxcBlob) })
}
