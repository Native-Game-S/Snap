//! In-process v6 G6PR PSO prewarm executed inside the real `assets/snap.exe --prewarm-pso`.
//!
//! Runs from `gta6_native_early_init` BEFORE `gta6_pc_early_init` and BEFORE RAGE CRT/WinMain so:
//! - Executable path, PE image, Agility SDK `assets/d3d12/D3D12Core.dll`, `device::gpu()` creation,
//!   `AdapterCaps`, `DepthBoundsTestSupported`, wave selection, and diagnostic env are 100% identical
//!   to formal gameplay — zero fake-host impersonation (`pso_prewarm_host`), zero vendor branches.
//! - Never touches saves, user preferences, game window, OSD, F9 user mark, feedback zip, or network.
//! - Uses a dedicated prewarm watchdog (progress heartbeat + stall/wall timeout + DeviceRemoved)
//!   instead of the formal 15 s `no_new_present_loading` or 3 s Present watchdogs.
//! - Writes complete startup identity, `CreatePipelineLibrary` result, progress, failures, and final
//!   summary to BOTH `stdout` (captured into `launcher.log`), `build/pso_prewarm.log`, and
//!   `build/snap_native_prewarm.log`, then exits cleanly via `std::process::exit(code)`.

use parking_lot::{Mutex, RwLock};
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write, stdout};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;
use windows::Win32::Foundation::{FALSE, TRUE};
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct ProcessIoCounters {
    read_operation_count: u64,
    write_operation_count: u64,
    other_operation_count: u64,
    read_transfer_count: u64,
    write_transfer_count: u64,
    other_transfer_count: u64,
}

unsafe extern "system" {
    fn GetProcessIoCounters(h_process: HANDLE, lp_io_counters: *mut ProcessIoCounters) -> i32;
}

fn read_process_io_bytes() -> Option<(u64, u64)> {
    let mut io = ProcessIoCounters::default();
    let ok = unsafe { GetProcessIoCounters(GetCurrentProcess(), &mut io) };
    if ok != 0 {
        Some((io.read_transfer_count, io.write_transfer_count))
    } else {
        None
    }
}
use windows::Win32::Graphics::Direct3D12::{
    D3D12_BLEND_DESC, D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS,
    D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0, D3D12_COMMAND_LIST_TYPE,
    D3D12_COMMAND_LIST_TYPE_COMPUTE, D3D12_COMMAND_LIST_TYPE_COPY,
    D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_COMMAND_QUEUE_DESC, D3D12_COMMAND_QUEUE_FLAG_NONE,
    D3D12_COMMAND_QUEUE_PRIORITY_NORMAL, D3D12_COMPARISON_FUNC_ALWAYS,
    D3D12_COMPUTE_PIPELINE_STATE_DESC, D3D12_DEPTH_STENCIL_DESC1, D3D12_DEPTH_STENCILOP_DESC,
    D3D12_DEPTH_WRITE_MASK_ZERO, D3D12_DESCRIPTOR_HEAP_DESC,
    D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
    D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER, D3D12_ELEMENTS_LAYOUT_ARRAY, D3D12_INPUT_CLASSIFICATION,
    D3D12_INPUT_ELEMENT_DESC, D3D12_INPUT_LAYOUT_DESC, D3D12_PIPELINE_STATE_STREAM_DESC,
    D3D12_RASTERIZER_DESC, D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE,
    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO,
    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL, D3D12_SHADER_BYTECODE,
    D3D12_STENCIL_OP_KEEP, ID3D12CommandQueue, ID3D12DescriptorHeap, ID3D12Device, ID3D12Device1,
    ID3D12Device2, ID3D12Device5, ID3D12Device10, ID3D12PipelineLibrary1, ID3D12PipelineState,
    ID3D12RootSignature,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_FORMAT_UNKNOWN};
use windows::Win32::Graphics::Dxgi::{IDXGIAdapter3, IDXGIFactory4};
use windows_core::{Interface, PCSTR, PCWSTR};

use crate::blackbox::{self, ScopedThreadOp};
use crate::g6pr::G6prView;
use crate::mesh_pso_stream::{GfxPsoBuildArgs, GfxPsoStream, MeshPsoBuildArgs, MeshPsoStream};
use crate::{adapter, pipeline, pso_heavy_keys, pso_stream_key, safety};

#[path = "../../../tools/rpf9_cooker/src/cityhash.rs"]
#[allow(dead_code)]
mod cityhash;

const SGD5_MARKER: u32 = 0x000D_DCE7;
const TBL_FILES: u64 = 0x33f7_0dfa_f2c5_0989;
const ORIG_SGD0_OFF: u64 = 0x9000;
const ORIG_SGD0_LEN: usize = 0x1027_df13;
const ORIG_SGD2_OFF: u64 = 0x1028_7000;
const ORIG_SGD2_LEN: usize = 0x2f_1a2b;
const SGD0_TABLE_START: usize = 0x7e39;
const SGD2_TABLE_START: usize = 0x2c81;
const SH1_FILE_OFF: usize = 0x0688_cd10;
const SH1_LEN: usize = 0x38c4;
const SH2_FILE_OFF: usize = 0x0689_0630;
const SH2_LEN: usize = 0x0f7c;

struct SyncCom<T>(T);
unsafe impl<T> Send for SyncCom<T> {}
unsafe impl<T> Sync for SyncCom<T> {}

#[derive(Debug, Clone)]
pub(crate) struct PrewarmCli {
    pub wave: Option<u32>,
    pub assets_dir: PathBuf,
    pub cooked_shaders_rpf: Option<PathBuf>,
    pub orig_shaders_rpf: PathBuf,
    pub exe: PathBuf,
    pub emb_dir: PathBuf,
    pub cache: Option<PathBuf>,
    pub manifest: PathBuf,
    pub no_manifest: bool,
    pub log: PathBuf,
    pub check: bool,
    pub selfcheck_only: bool,
    pub no_selfcheck: bool,
    pub selfcheck_samples: usize,
    pub hot_only: bool,
    pub append_log: bool,
    pub force_threads: bool,
    pub fresh: bool,
    pub skip_cs: bool,
    pub list_misses: bool,
    pub threads: usize,
    pub max_cs: Option<usize>,
    pub max_gm: Option<usize>,
    pub selfcheck_keys: Option<PathBuf>,
    pub selfcheck_align_game: bool,
}

/// Returns true when the current process was started in real-exe PSO prewarm mode
/// (`--prewarm-pso`, `--prewarm-selfcheck`, or `GTA6_PREWARM_PSO=1`).
pub fn is_requested() -> bool {
    std::env::args().any(|a| {
        a.eq_ignore_ascii_case("--prewarm-pso") || a.eq_ignore_ascii_case("--prewarm-selfcheck")
    }) || std::env::var("GTA6_PREWARM_PSO").is_ok_and(|v| v.trim() == "1")
}

/// Entrypoint called at the very start of `gta6_native_early_init`.
/// When `--prewarm-pso` or `--prewarm-selfcheck` is present, runs prewarm/selfcheck and exits
/// cleanly without ever entering `gta6_pc_early_init`, RAGE CRT, or WinMain.
pub fn maybe_run_and_exit() {
    if !is_requested() {
        return;
    }
    let is_selfcheck = std::env::args().any(|a| a.eq_ignore_ascii_case("--prewarm-selfcheck"));
    blackbox::set_prewarm_mode(true);
    blackbox::set_selfcheck_mode(is_selfcheck);
    safety::early_init_prewarm();
    run_and_exit();
}

pub(crate) fn parse_args_from<I, S>(iter: I, default_assets: PathBuf, default_build: PathBuf) -> Result<PrewarmCli, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let args: Vec<String> = iter.into_iter().map(|s| s.as_ref().to_string()).collect();
    let mut wave: Option<u32> = None;
    let mut assets_dir = default_assets;
    let mut cooked_shaders_rpf: Option<PathBuf> = None;
    let mut orig_shaders_rpf = PathBuf::from("shaders.rpf");
    let mut exe = PathBuf::from("game_scarlett_master.exe.bak");
    let mut emb_dir = default_build.join("emb_shaders");
    let mut cache: Option<PathBuf> = None;
    let pkg_manifest = default_build
        .parent()
        .map(|p| p.join("scripts").join("gfx_pso_manifest.tsv.gz"));
    let mut manifest = match pkg_manifest {
        Some(p) if p.is_file() => p,
        _ => PathBuf::from(r"tools\pso_prewarm\gfx_pso_manifest.tsv.gz"),
    };
    let mut no_manifest = false;
    let mut log = default_build.join("pso_prewarm.log");
    let mut check = false;
    let mut selfcheck_only = false;
    let mut no_selfcheck = false;
    let mut selfcheck_samples_opt: Option<usize> = None;
    let mut hot_only = false;
    let mut append_log = false;
    let mut force_threads = false;
    let mut fresh = false;
    let mut skip_cs = false;
    let mut list_misses = false;
    let mut threads: usize = 6;
    let mut max_cs: Option<usize> = None;
    let mut max_gm: Option<usize> = None;
    let mut selfcheck_keys: Option<PathBuf> = None;
    let mut selfcheck_align_game = false;

    let mut i = 1usize;
    while i < args.len() {
        let a = args[i].as_str();
        let next = |idx: usize, flag: &str| -> Result<String, String> {
            args.get(idx + 1)
                .cloned()
                .ok_or_else(|| format!("missing value for {flag}"))
        };
        match a {
            "--prewarm-pso" => i += 1,
            "--wave" => {
                let v = next(i, a)?;
                let w: u32 = v.parse().map_err(|e| format!("invalid --wave '{v}': {e}"))?;
                if w != 32 && w != 64 {
                    return Err(format!("invalid --wave {w} (expected 32 or 64)"));
                }
                wave = Some(w);
                i += 2;
            }
            "--assets-dir" => {
                assets_dir = PathBuf::from(next(i, a)?);
                i += 2;
            }
            "--cooked-shaders-rpf" => {
                cooked_shaders_rpf = Some(PathBuf::from(next(i, a)?));
                i += 2;
            }
            "--orig-shaders-rpf" => {
                orig_shaders_rpf = PathBuf::from(next(i, a)?);
                i += 2;
            }
            "--exe" => {
                exe = PathBuf::from(next(i, a)?);
                i += 2;
            }
            "--emb-dir" => {
                emb_dir = PathBuf::from(next(i, a)?);
                i += 2;
            }
            "--cache" => {
                cache = Some(PathBuf::from(next(i, a)?));
                i += 2;
            }
            "--manifest" => {
                manifest = PathBuf::from(next(i, a)?);
                i += 2;
            }
            "--no-manifest" => {
                no_manifest = true;
                i += 1;
            }
            "--log" => {
                log = PathBuf::from(next(i, a)?);
                i += 2;
            }
            "--check" => {
                check = true;
                i += 1;
            }
            "--prewarm-selfcheck" => {
                selfcheck_only = true;
                i += 1;
            }
            "--no-selfcheck" => {
                no_selfcheck = true;
                i += 1;
            }
            "--selfcheck-samples" => {
                let v = next(i, a)?;
                let n: usize = v
                    .parse()
                    .map_err(|e| format!("invalid --selfcheck-samples '{v}': {e}"))?;
                selfcheck_samples_opt = Some(n.clamp(1, 200));
                i += 2;
            }
            "--hot-only" => {
                hot_only = true;
                i += 1;
            }
            "--append-log" => {
                append_log = true;
                i += 1;
            }
            "--force-threads" => {
                force_threads = true;
                i += 1;
            }
            "--fresh" => {
                fresh = true;
                i += 1;
            }
            "--skip-cs" => {
                skip_cs = true;
                i += 1;
            }
            "--list-misses" => {
                list_misses = true;
                i += 1;
            }
            "--threads" => {
                let v = next(i, a)?;
                let n: usize = v.parse().map_err(|e| format!("invalid --threads '{v}': {e}"))?;
                threads = n.clamp(1, 16);
                i += 2;
            }
            "--max-cs" => {
                let v = next(i, a)?;
                max_cs = Some(v.parse().map_err(|e| format!("invalid --max-cs '{v}': {e}"))?);
                i += 2;
            }
            "--max-gm" => {
                let v = next(i, a)?;
                max_gm = Some(v.parse().map_err(|e| format!("invalid --max-gm '{v}': {e}"))?);
                i += 2;
            }
            "--selfcheck-keys" => {
                selfcheck_keys = Some(PathBuf::from(next(i, a)?));
                i += 2;
            }
            "--selfcheck-align-game" => {
                selfcheck_align_game = true;
                i += 1;
            }
            other => {
                return Err(format!("unknown --prewarm-pso argument: '{other}'"));
            }
        }
    }

    // Standalone `--prewarm-selfcheck` defaults to 40 samples per kind (20 early + 20 late = 120 total);
    // in-process post-prewarm selfcheck defaults to 20 (10 early + 10 late = 60 total).
    let selfcheck_samples = selfcheck_samples_opt.unwrap_or(if selfcheck_only { 40 } else { 20 });

    Ok(PrewarmCli {
        wave,
        assets_dir,
        cooked_shaders_rpf,
        orig_shaders_rpf,
        exe,
        emb_dir,
        cache,
        manifest,
        no_manifest,
        log,
        check,
        selfcheck_only,
        no_selfcheck,
        selfcheck_samples,
        hot_only,
        append_log,
        force_threads,
        fresh,
        skip_cs,
        list_misses,
        threads,
        max_cs,
        max_gm,
        selfcheck_keys,
        selfcheck_align_game,
    })
}

/// Computes RAM-safe effective prewarm worker threads so 32 GB hosts with tight free physical RAM
/// (e.g. 7.5 GiB free) do not push working set past `prewarm_ram_breaker` under 12-thread `nvgpucomp64`.
pub(crate) fn resolve_effective_prewarm_threads(
    requested: usize,
    avail_phys_bytes: u64,
    force: bool,
) -> (usize, &'static str) {
    let req = requested.clamp(1, 16);
    if force {
        return (req, "forced");
    }
    const GIB: u64 = 1024 * 1024 * 1024;
    if avail_phys_bytes == 0 {
        (req.min(6), "mem_query_unavailable")
    } else if avail_phys_bytes < 6 * GIB {
        (req.min(2), "avail_lt_6GiB")
    } else if avail_phys_bytes < 10 * GIB {
        (req.min(4), "avail_lt_10GiB")
    } else if avail_phys_bytes < 14 * GIB {
        (req.min(6), "avail_lt_14GiB")
    } else {
        (req.min(12), "avail_ge_14GiB")
    }
}

fn query_host_phys_memory() -> (u64, u64) {
    let mut ms: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    ms.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    if unsafe { GlobalMemoryStatusEx(&mut ms) } != 0 {
        (ms.ullAvailPhys, ms.ullTotalPhys)
    } else {
        (0, 0)
    }
}

struct PrewarmLogger {
    file: Mutex<Option<BufWriter<File>>>,
}

impl PrewarmLogger {
    fn open(path: &Path, append: bool) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("creating log dir '{}': {e}", parent.display()))?;
            }
        }
        let mut opts = OpenOptions::new();
        opts.create(true).write(true);
        if append {
            opts.append(true);
        } else {
            opts.truncate(true);
        }
        let f = opts
            .open(path)
            .map_err(|e| format!("opening prewarm log '{}': {e}", path.display()))?;
        Ok(Self {
            file: Mutex::new(Some(BufWriter::new(f))),
        })
    }

    /// Writes a line to stdout (for launcher.log), pso_prewarm.log, and snap_native_prewarm.log.
    fn info(&self, msg: &str) {
        println!("{msg}");
        let _ = stdout().flush();
        safety::log_line(msg);
        if let Some(w) = self.file.lock().as_mut() {
            let _ = writeln!(w, "{msg}");
            let _ = w.flush();
        }
    }

    /// Writes a failure/detail line to pso_prewarm.log and snap_native_prewarm.log without
    /// flooding launcher stdout if thousands fail.
    fn detail(&self, msg: &str, also_stdout: bool) {
        if also_stdout {
            println!("{msg}");
            let _ = stdout().flush();
        }
        safety::log_line(msg);
        if let Some(w) = self.file.lock().as_mut() {
            let _ = writeln!(w, "{msg}");
            let _ = w.flush();
        }
    }

    fn flush(&self) {
        if let Some(w) = self.file.lock().as_mut() {
            let _ = w.flush();
        }
    }
}

fn hex16(k: &[u8; 16]) -> String {
    let mut s = String::with_capacity(32);
    for &b in k {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02x}");
    }
    s
}

fn decode_hex(s: &str) -> Result<Vec<u8>, String> {
    if s.len() % 2 != 0 {
        return Err(format!("odd hex len {}", s.len()));
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    for i in (0..s.len()).step_by(2) {
        let b = u8::from_str_radix(&s[i..i + 2], 16)
            .map_err(|e| format!("invalid hex at offset {i}: {e}"))?;
        out.push(b);
    }
    Ok(out)
}

fn read_u32(buf: &[u8], pos: &mut usize) -> Result<u32, String> {
    if *pos + 4 > buf.len() {
        return Err(format!("EOF reading u32 @ {:#x}", *pos));
    }
    let v = u32::from_le_bytes(buf[*pos..*pos + 4].try_into().unwrap());
    *pos += 4;
    Ok(v)
}

fn read_u64(buf: &[u8], pos: &mut usize) -> Result<u64, String> {
    if *pos + 8 > buf.len() {
        return Err(format!("EOF reading u64 @ {:#x}", *pos));
    }
    let v = u64::from_le_bytes(buf[*pos..*pos + 8].try_into().unwrap());
    *pos += 8;
    Ok(v)
}

fn read_bytes<'a>(buf: &'a [u8], pos: &mut usize, n: usize) -> Result<&'a [u8], String> {
    let end = pos.checked_add(n).ok_or_else(|| "offset overflow".to_string())?;
    if end > buf.len() {
        return Err(format!("EOF reading {n}B @ {:#x}", *pos));
    }
    let s = &buf[*pos..end];
    *pos = end;
    Ok(s)
}

fn inflate_raw_deflate(packed: &[u8], unpacked_size: usize) -> Result<Vec<u8>, String> {
    let mut out = vec![0u8; unpacked_size];
    let cfg = zlib_rs::InflateConfig { window_bits: -15 };
    let (slice, rc) = zlib_rs::decompress_slice(&mut out, packed, cfg);
    if rc != zlib_rs::ReturnCode::Ok || slice.len() != unpacked_size {
        return Err(format!(
            "raw deflate inflate failed: rc={rc:?} got={} expected={unpacked_size}",
            slice.len()
        ));
    }
    Ok(out)
}

fn unpack_payload(payload: &[u8]) -> Result<Vec<u8>, String> {
    if payload.len() >= 12 && u32::from_le_bytes(payload[0..4].try_into().unwrap()) == SGD5_MARKER {
        let n2 = u32::from_le_bytes(payload[4..8].try_into().unwrap()) as usize;
        let unp = u32::from_le_bytes(payload[8..12].try_into().unwrap()) as usize;
        if n2 != payload.len() {
            return Err(format!("SGD5 payload length mismatch ({n2} != {})", payload.len()));
        }
        inflate_raw_deflate(&payload[12..], unp)
    } else if payload.len() >= 32 && &payload[0..4] == b"DXBC" {
        Ok(payload.to_vec())
    } else {
        Err("unknown shader payload magic".to_string())
    }
}

struct RawTableRec {
    name: String,
    payload_rel_off: usize,
    payload: Vec<u8>,
    hash: u64,
    meta_0x90: [u8; 0x90],
    extra: Vec<u8>,
}

fn parse_tables(buf: &[u8], pos: &mut usize, has_inline_hash: bool) -> Result<[Vec<RawTableRec>; 6], String> {
    let mut tables: [Vec<RawTableRec>; 6] = Default::default();
    for table in &mut tables {
        let cnt = read_u32(buf, pos)? as usize;
        let mut items = Vec::with_capacity(cnt);
        for _ in 0..cnt {
            let nl = read_bytes(buf, pos, 1)?[0] as usize;
            let name_raw = read_bytes(buf, pos, nl)?;
            let name = String::from_utf8_lossy(name_raw.strip_suffix(b"\0").unwrap_or(name_raw))
                .into_owned();
            let ver = read_bytes(buf, pos, 1)?[0];
            if ver >= 0x43 {
                return Err(format!("unsupported shader ver={ver:#x}"));
            }
            let sz = read_u32(buf, pos)? as usize;
            let payload_rel_off = *pos;
            let payload = read_bytes(buf, pos, sz)?.to_vec();
            let hash = if has_inline_hash { read_u64(buf, pos)? } else { 0 };
            let mut meta_0x90 = [0u8; 0x90];
            meta_0x90.copy_from_slice(read_bytes(buf, pos, 0x90)?);
            let xlen = read_u32(buf, pos)? as usize;
            let extra = read_bytes(buf, pos, xlen)?.to_vec();
            items.push(RawTableRec {
                name,
                payload_rel_off,
                payload,
                hash,
                meta_0x90,
                extra,
            });
        }
        *table = items;
    }
    Ok(tables)
}

fn parse_rect_gs_links(
    buf: &[u8],
    pos: &mut usize,
    cooked_t2: &[RawTableRec],
) -> Result<FxHashMap<u32, u32>, String> {
    let mut vs_to_gs: FxHashMap<u32, u32> = FxHashMap::default();
    let neff = read_u32(buf, pos)? as usize;
    for _ in 0..neff {
        let nl = read_bytes(buf, pos, 1)?[0] as usize;
        let _ = read_bytes(buf, pos, nl)?;
        let _ = read_u32(buf, pos)?;
        let mut etabs: [Vec<u32>; 6] = Default::default();
        for etab in &mut etabs {
            let c = read_u32(buf, pos)? as usize;
            let mut arr = Vec::with_capacity(c);
            for _ in 0..c {
                arr.push(read_u32(buf, pos)?);
            }
            *etab = arr;
        }
        read_bytes(buf, pos, 0x48 + 8)?;
        for stride in [0x10usize, 0x18, 0x44, 0x24, 4] {
            let n = read_u32(buf, pos)? as usize;
            read_bytes(buf, pos, n * stride)?;
        }
        let n_pass = read_u32(buf, pos)? as usize;
        for _ in 0..n_pass {
            let p = read_bytes(buf, pos, 0x18)?;
            if p[5] == 0 && p[0] != 0 && p[2] != 0 {
                let vs_g = etabs[0][(p[0] - 1) as usize];
                let gs_g = etabs[2][(p[2] - 1) as usize];
                if cooked_t2
                    .get(gs_g as usize)
                    .is_some_and(|r| r.name.starts_with("GS_RectList_"))
                {
                    vs_to_gs.insert(vs_g, gs_g);
                }
            }
        }
        let n_pe = read_u32(buf, pos)? as usize;
        read_bytes(buf, pos, n_pe * 4)?;
        let n_s1 = read_u32(buf, pos)?;
        if n_s1 != 0x8000_0000 {
            read_bytes(buf, pos, n_s1 as usize)?;
        }
        let n_s2 = read_u32(buf, pos)? as usize;
        read_bytes(buf, pos, n_s2)?;
        let n_s3 = read_u32(buf, pos)? as usize;
        read_bytes(buf, pos, n_s3)?;
        let pf = read_u32(buf, pos)?;
        for _ in 0..(pf & 0x00FF_FFFF) {
            let sp = read_u32(buf, pos)?;
            read_bytes(buf, pos, if sp == 0x8000_0000 { 4 } else { sp as usize })?;
        }
        let n_end = read_u32(buf, pos)? as usize;
        read_bytes(buf, pos, n_end)?;
    }
    Ok(vs_to_gs)
}

fn find_unencrypted_sgd5_entries(rpf: &[u8]) -> Result<[(usize, usize); 2], String> {
    if rpf.len() < 0x40 || &rpf[0..4] != b"9FPR" {
        return Err("not an RPF9 file".to_string());
    }
    let sz1 = u32::from_le_bytes(rpf[4..8].try_into().unwrap()) as usize;
    if sz1 > rpf.len() || sz1 < 0x40 {
        return Err(format!("invalid RPF9 TOC size {sz1}"));
    }
    let toc = &rpf[..sz1];
    if toc[0x2e] == 0x09 {
        return Err("cooked shaders.rpf TOC must be unencrypted".to_string());
    }
    let r11b = (toc[0x2d] & 1) as usize;
    let r8d = u16::from_le_bytes(toc[0x1a..0x1c].try_into().unwrap()) as usize;
    let r9d = u32::from_le_bytes(toc[0x1c..0x20].try_into().unwrap()) as usize;
    let r10d = u16::from_le_bytes(toc[0x20..0x22].try_into().unwrap()) as usize;
    let cnt_b = u16::from_le_bytes(toc[0x22..0x24].try_into().unwrap()) as usize;
    let f24 = u32::from_le_bytes(toc[0x24..0x28].try_into().unwrap()) as usize;
    let f2c = toc[0x2c] as usize;
    let sec1 = if r11b != 0 { (0x40 + 0xf) & !0xf } else { (0x40 + 3) & !3 };
    let align_mask = if r11b != 0 { !0xfusize } else { !7usize };
    let pad = r11b * 8 + 7;
    let sec2 = (sec1 + r8d * 8 + pad) & align_mask;
    let sec3 = (sec2 + r9d + pad) & align_mask;
    let sec4 = (sec3 + r10d * 24 + f2c - 1) & !(f2c - 1);
    let num_cols = r10d.saturating_sub(cnt_b);
    let sec5 = (sec4 + num_cols * f24 * f2c + 7) & !7;
    let mut ft: Option<(u32, u32, u32)> = None;
    for i in 0..r10d {
        let to = sec3 + i * 24;
        let tid = u64::from_le_bytes(toc[to..to + 8].try_into().unwrap());
        if tid == TBL_FILES {
            ft = Some((
                u32::from_le_bytes(toc[to + 8..to + 12].try_into().unwrap()),
                u32::from_le_bytes(toc[to + 12..to + 16].try_into().unwrap()),
                u32::from_le_bytes(toc[to + 16..to + 20].try_into().unwrap()),
            ));
            break;
        }
    }
    let (cnt, off_rel, stride) = ft.ok_or_else(|| "cooked shaders.rpf missing TBL_FILES".to_string())?;
    let mut found = Vec::new();
    for i in 0..cnt as usize {
        let eo = sec5 + off_rel as usize + i * stride as usize;
        let q0 = u64::from_le_bytes(toc[eo..eo + 8].try_into().unwrap());
        let q1 = u64::from_le_bytes(toc[eo + 8..eo + 16].try_into().unwrap());
        let q2 = u64::from_le_bytes(toc[eo + 16..eo + 24].try_into().unwrap());
        let off = ((q0 & 0x00FF_FFFF_FFFF) * 16) as usize;
        let disk_len = ((q1 * 16) as usize).min(rpf.len().saturating_sub(off));
        let len = if q2 > 0 && (q2 as usize) <= disk_len {
            q2 as usize
        } else {
            disk_len
        };
        if len >= 4 && &rpf[off..off + 4] == b"SGD5" {
            found.push((off, len));
        }
    }
    if found.len() != 2 {
        return Err(format!(
            "expected 2 SGD5 blobs in cooked shaders.rpf, got {}",
            found.len()
        ));
    }
    found.sort_by_key(|x| std::cmp::Reverse(x.1));
    Ok([found[0], found[1]])
}

struct CookedEntry {
    orig_key: [u8; 16],
    pc_hash: u64,
    dxil: Vec<u8>,
    rpf_payload_loc: Option<(u64, u32)>,
    name: String,
    rect_gs: Option<(u64, Vec<u8>, Option<(u64, u32)>)>,
}

struct CookedShaderStore {
    wave: u32,
    g6pr_hash: u64,
    num_rts0: u32,
    num_gfx_progs: u32,
    num_comp_progs: u32,
    by_orig_key: FxHashMap<[u8; 16], Vec<usize>>,
    entries: Vec<CookedEntry>,
    comp_indices: Vec<usize>,
    /// Disk keys of all compute shaders where ANY contributing `orig_key` is in the wave-agnostic
    /// `HOT_PREWARM_CS_ORIG_KEYS_HI64` seed (prevents dedup masking when multiple `orig_key`s
    /// compile to the same cooked PC DXIL).
    comp_hot_dks: FxHashSet<[u8; 16]>,
    cooked_rpf_bytes: Vec<u8>,
    rts0_cache: Vec<Mutex<Option<ID3D12RootSignature>>>,
}

unsafe impl Send for CookedShaderStore {}
unsafe impl Sync for CookedShaderStore {}

impl CookedShaderStore {
    fn load(
        cooked_rpf_path: &Path,
        orig_rpf_path: &Path,
        orig_exe_path: &Path,
        emb_dir: &Path,
        want_wave: u32,
    ) -> Result<Self, String> {
        let cooked_rpf_bytes = std::fs::read(cooked_rpf_path)
            .map_err(|e| format!("reading cooked '{}': {e}", cooked_rpf_path.display()))?;
        let g6pr = G6prView::parse_from_rpf(&cooked_rpf_bytes)
            .map_err(|e| format!("invalid G6PR in '{}': {e}", cooked_rpf_path.display()))?;
        if g6pr.wave != want_wave {
            return Err(format!(
                "cooked '{}' has G6PR wave={}, adapter requires wave={want_wave}",
                cooked_rpf_path.display(),
                g6pr.wave
            ));
        }
        let [(c_sgd0_off, c_sgd0_len), (c_sgd2_off, c_sgd2_len)] =
            find_unencrypted_sgd5_entries(&cooked_rpf_bytes)?;

        let mut orig_f = File::open(orig_rpf_path)
            .map_err(|e| format!("opening orig '{}': {e}", orig_rpf_path.display()))?;
        let mut orig_sgd0 = vec![0u8; ORIG_SGD0_LEN];
        orig_f
            .seek(SeekFrom::Start(ORIG_SGD0_OFF))
            .and_then(|_| orig_f.read_exact(&mut orig_sgd0))
            .map_err(|e| format!("reading orig SGD0 from '{}': {e}", orig_rpf_path.display()))?;
        let mut orig_sgd2 = vec![0u8; ORIG_SGD2_LEN];
        orig_f
            .seek(SeekFrom::Start(ORIG_SGD2_OFF))
            .and_then(|_| orig_f.read_exact(&mut orig_sgd2))
            .map_err(|e| format!("reading orig SGD2 from '{}': {e}", orig_rpf_path.display()))?;

        let mut by_orig_key: FxHashMap<[u8; 16], Vec<usize>> = FxHashMap::default();
        let mut entries: Vec<CookedEntry> = Vec::new();
        let mut comp_indices: Vec<usize> = Vec::new();
        let mut comp_hot_dks: FxHashSet<[u8; 16]> = FxHashSet::default();
        let mut seen_comp_hash: FxHashSet<u64> = FxHashSet::default();

        for (label, orig_buf, c_sgd_off, cooked_buf, tbl_start) in [
            (
                "SGD0",
                &orig_sgd0[..],
                c_sgd0_off,
                &cooked_rpf_bytes[c_sgd0_off..c_sgd0_off + c_sgd0_len],
                SGD0_TABLE_START,
            ),
            (
                "SGD2",
                &orig_sgd2[..],
                c_sgd2_off,
                &cooked_rpf_bytes[c_sgd2_off..c_sgd2_off + c_sgd2_len],
                SGD2_TABLE_START,
            ),
        ] {
            safety::touch_prewarm_heartbeat();
            let mut op = tbl_start;
            let orig_tabs = parse_tables(orig_buf, &mut op, true)
                .map_err(|e| format!("orig {label}: {e}"))?;
            let mut cp = tbl_start;
            let cooked_tabs = parse_tables(cooked_buf, &mut cp, true)
                .map_err(|e| format!("cooked {label}: {e}"))?;
            let vs_to_gs = parse_rect_gs_links(cooked_buf, &mut cp, &cooked_tabs[2])
                .map_err(|e| format!("cooked {label} effects: {e}"))?;

            for ti in 0..6 {
                if cooked_tabs[ti].len() < orig_tabs[ti].len() {
                    return Err(format!("{label} t{ti} shrunk"));
                }
                for j in 0..orig_tabs[ti].len() {
                    let ob = unpack_payload(&orig_tabs[ti][j].payload)?;
                    if ob.len() < 20 || &ob[0..4] != b"DXBC" {
                        return Err(format!("orig {label} t{ti}[{j}] bad DXBC"));
                    }
                    let ok: [u8; 16] = ob[4..20].try_into().unwrap();
                    let cr = &cooked_tabs[ti][j];
                    let dxil = unpack_payload(&cr.payload)?;
                    let rpf_payload_loc = u32::try_from(cr.payload.len())
                        .ok()
                        .filter(|&l| l > 0)
                        .map(|l| ((c_sgd_off + cr.payload_rel_off) as u64, l));
                    let rect_gs = if ti == 0 {
                        if let Some(&gs_g) = vs_to_gs.get(&(j as u32)) {
                            let gr = &cooked_tabs[2][gs_g as usize];
                            let gs_loc = u32::try_from(gr.payload.len())
                                .ok()
                                .filter(|&l| l > 0)
                                .map(|l| ((c_sgd_off + gr.payload_rel_off) as u64, l));
                            Some((gr.hash, unpack_payload(&gr.payload)?, gs_loc))
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    let idx = entries.len();
                    let rect_gs_hash = rect_gs.as_ref().map(|x| x.0);
                    entries.push(CookedEntry {
                        orig_key: ok,
                        pc_hash: cr.hash,
                        dxil,
                        rpf_payload_loc,
                        name: cr.name.clone(),
                        rect_gs,
                    });
                    let bucket = by_orig_key.entry(ok).or_default();
                    if !bucket.iter().any(|&ei| {
                        entries[ei].pc_hash == cr.hash
                            && entries[ei].rect_gs.as_ref().map(|x| x.0) == rect_gs_hash
                    }) {
                        bucket.push(idx);
                    }
                    if ti == 5 {
                        if pso_heavy_keys::is_hot_cs_orig_key(&ok) {
                            let dk = pso_stream_key::hash_pc_comp_pso(&entries[idx].dxil);
                            comp_hot_dks.insert(dk);
                        }
                        if seen_comp_hash.insert(cr.hash) {
                            comp_indices.push(idx);
                        }
                    }
                }
            }
        }

        // Load EXE-embedded Sh#1 & Sh#2 (orig vs cooked).
        let orig_exe = std::fs::read(orig_exe_path)
            .map_err(|e| format!("reading orig exe '{}': {e}", orig_exe_path.display()))?;
        for (label, off, len, cooked_name) in [
            ("Sh#1", SH1_FILE_OFF, SH1_LEN, "embedded_sh0_w64.bin"),
            ("Sh#2", SH2_FILE_OFF, SH2_LEN, "embedded_sh1_w64.bin"),
        ] {
            if off + len > orig_exe.len() {
                return Err(format!("{label} range out of bounds in '{}'", orig_exe_path.display()));
            }
            let ob = &orig_exe[off..off + len];
            let emb_path = emb_dir.join(cooked_name);
            let cb = std::fs::read(&emb_path)
                .map_err(|e| format!("reading '{}': {e}", emb_path.display()))?;
            let mut op = 8usize;
            let orig_tabs = parse_tables(ob, &mut op, false)?;
            let mut cp = 8usize;
            let cooked_tabs = parse_tables(&cb, &mut cp, false)?;
            for ti in 0..6 {
                if orig_tabs[ti].len() != cooked_tabs[ti].len() {
                    return Err(format!("{label} t{ti} mismatch"));
                }
                for j in 0..orig_tabs[ti].len() {
                    let od = unpack_payload(&orig_tabs[ti][j].payload)?;
                    if od.len() < 20 {
                        return Err(format!("{label} t{ti}[{j}] truncated orig DXBC"));
                    }
                    let ok: [u8; 16] = od[4..20].try_into().unwrap();
                    let cr = &cooked_tabs[ti][j];
                    let pc_hash =
                        cityhash::rage_embedded_shader_hash(&cr.payload, &cr.meta_0x90, &cr.extra);
                    let dxil = unpack_payload(&cr.payload)?;
                    let idx = entries.len();
                    entries.push(CookedEntry {
                        orig_key: ok,
                        pc_hash,
                        dxil,
                        rpf_payload_loc: None,
                        name: cr.name.clone(),
                        rect_gs: None,
                    });
                    let bucket = by_orig_key.entry(ok).or_default();
                    if !bucket.iter().any(|&ei| entries[ei].pc_hash == pc_hash) {
                        bucket.push(idx);
                    }
                }
            }
        }

        let rts0_cache = (0..g6pr.num_rts0).map(|_| Mutex::new(None)).collect();
        Ok(Self {
            wave: g6pr.wave,
            g6pr_hash: g6pr.section_hash_lo,
            num_rts0: g6pr.num_rts0,
            num_gfx_progs: g6pr.num_gfx,
            num_comp_progs: g6pr.num_comp,
            by_orig_key,
            entries,
            comp_indices,
            comp_hot_dks,
            cooked_rpf_bytes,
            rts0_cache,
        })
    }

    fn lookup_orig_all(&self, key: &[u8; 16]) -> Option<&[usize]> {
        self.by_orig_key.get(key).map(|v| v.as_slice())
    }

    fn precreate_all_rts0_deterministic(
        &self,
        device: &ID3D12Device,
        logger: &PrewarmLogger,
    ) -> Result<(), String> {
        let t0 = Instant::now();
        for rts0_idx in 0..self.num_rts0 {
            let _ = self.get_or_create_rts0(device, rts0_idx)?;
        }
        logger.info(&format!(
            "RTS0_PRECREATE_DETERMINISTIC: created={}/{} elapsed_ms={:.1}",
            self.num_rts0,
            self.num_rts0,
            t0.elapsed().as_secs_f64() * 1000.0
        ));
        Ok(())
    }

    fn get_or_create_rts0(
        &self,
        device: &ID3D12Device,
        rts0_idx: u32,
    ) -> Result<ID3D12RootSignature, String> {
        let slot = self
            .rts0_cache
            .get(rts0_idx as usize)
            .ok_or_else(|| format!("rts0_idx {rts0_idx} OOB"))?;
        let mut guard = slot.lock();
        if let Some(ref rs) = *guard {
            return Ok(rs.clone());
        }
        let g6pr = G6prView::parse_from_rpf(&self.cooked_rpf_bytes)?;
        let bytes = g6pr
            .rts0_bytes(rts0_idx)
            .ok_or_else(|| format!("missing RTS0 bytes for idx={rts0_idx}"))?;
        let rs: ID3D12RootSignature = unsafe { device.CreateRootSignature(0, bytes) }
            .map_err(|e| format!("CreateRootSignature(rts0_idx={rts0_idx}): {e:?}"))?;
        *guard = Some(rs.clone());
        Ok(rs)
    }

    fn resolve_gfx_rts0_idx(&self, stage_cands: &[Vec<u64>; 5]) -> Result<u32, String> {
        let g6pr = G6prView::parse_from_rpf(&self.cooked_rpf_bytes)?;
        let opts = |i: usize| -> Vec<Option<u64>> {
            if stage_cands[i].is_empty() {
                vec![None]
            } else {
                stage_cands[i].iter().copied().map(Some).collect()
            }
        };
        let o0 = opts(0);
        let o1 = opts(1);
        let o2 = opts(2);
        let o3 = opts(3);
        let o4 = opts(4);
        let mut first_hash = 0u64;
        for &h0 in &o0 {
            for &h1 in &o1 {
                for &h2 in &o2 {
                    for &h3 in &o3 {
                        for &h4 in &o4 {
                            let prog_hash = cityhash::rage_gfx_program_hash([h0, h1, h2, h3, h4]);
                            if first_hash == 0 {
                                first_hash = prog_hash;
                            }
                            if let Some(entry) = g6pr.lookup_gfx(prog_hash) {
                                return Ok(entry.rts0_idx);
                            }
                        }
                    }
                }
            }
        }
        Err(format!(
            "G6PR missing gfx prog_hash={first_hash:#018x} (tried {}x{}x{}x{}x{} variants)",
            o0.len(),
            o1.len(),
            o2.len(),
            o3.len(),
            o4.len()
        ))
    }

    fn comp_root_sig(&self, device: &ID3D12Device, cs_hash: u64) -> Result<ID3D12RootSignature, String> {
        let g6pr = G6prView::parse_from_rpf(&self.cooked_rpf_bytes)?;
        let entry = g6pr
            .lookup_comp(cs_hash)
            .ok_or_else(|| format!("G6PR missing comp cs_hash={cs_hash:#018x}"))?;
        self.get_or_create_rts0(device, entry.rts0_idx)
    }
}

#[derive(Clone)]
struct OwnedInputElement {
    semantic_name: CString,
    semantic_index: u32,
    format: u32,
    input_slot: u32,
    aligned_byte_offset: u32,
    input_slot_class: i32,
    instance_data_step_rate: u32,
}

struct ManifestRow {
    col0_key: [u8; 16],
    stage_keys: Vec<(u8, [u8; 16])>,
    num_rtvs: u32,
    rtv_formats: [u32; 8],
    dsv_format: u32,
    sample_count: u32,
    sample_quality: u32,
    sample_mask: u32,
    topology_type: u32,
    blend: D3D12_BLEND_DESC,
    rasterizer: D3D12_RASTERIZER_DESC,
    depth_stencil1: D3D12_DEPTH_STENCIL_DESC1,
    input_elements: Vec<OwnedInputElement>,
}

fn default_ds1_no_dsv() -> D3D12_DEPTH_STENCIL_DESC1 {
    D3D12_DEPTH_STENCIL_DESC1 {
        DepthEnable: FALSE,
        DepthWriteMask: D3D12_DEPTH_WRITE_MASK_ZERO,
        DepthFunc: D3D12_COMPARISON_FUNC_ALWAYS,
        StencilEnable: FALSE,
        StencilReadMask: 0xFF,
        StencilWriteMask: 0x00,
        FrontFace: D3D12_DEPTH_STENCILOP_DESC {
            StencilFailOp: D3D12_STENCIL_OP_KEEP,
            StencilDepthFailOp: D3D12_STENCIL_OP_KEEP,
            StencilPassOp: D3D12_STENCIL_OP_KEEP,
            StencilFunc: D3D12_COMPARISON_FUNC_ALWAYS,
        },
        BackFace: D3D12_DEPTH_STENCILOP_DESC {
            StencilFailOp: D3D12_STENCIL_OP_KEEP,
            StencilDepthFailOp: D3D12_STENCIL_OP_KEEP,
            StencilPassOp: D3D12_STENCIL_OP_KEEP,
            StencilFunc: D3D12_COMPARISON_FUNC_ALWAYS,
        },
        DepthBoundsTestEnable: FALSE,
    }
}

fn is_int_fmt(f: i32) -> bool {
    matches!(
        f,
        3 | 4 | 7 | 8 | 12 | 14 | 17 | 18 | 25 | 30 | 32 | 36 | 38 | 42 | 43 | 50 | 52 | 57 | 59
            | 62 | 64
    )
}

fn fix_blend_for_int_rtvs(
    blend: &mut D3D12_BLEND_DESC,
    rtv_formats: &[DXGI_FORMAT; 8],
    num_rtvs: u32,
) {
    unsafe {
        let p = (blend as *mut D3D12_BLEND_DESC).cast::<u8>();
        for i in 0..8 {
            let off = 8 + i * 40;
            std::slice::from_raw_parts_mut(p.add(off + 37), 3).fill(0);
        }
    }
    let nrt = (num_rtvs as usize).min(8);
    let indep = blend.IndependentBlendEnable.as_bool();
    let needs = (0..nrt).any(|i| {
        let rt = if indep {
            &blend.RenderTarget[i]
        } else {
            &blend.RenderTarget[0]
        };
        is_int_fmt(rtv_formats[i].0) && rt.BlendEnable.as_bool()
    });
    if needs {
        if !indep {
            let rt0 = blend.RenderTarget[0];
            for i in 1..8 {
                blend.RenderTarget[i] = rt0;
            }
            blend.IndependentBlendEnable = TRUE;
        }
        for i in 0..nrt {
            if is_int_fmt(rtv_formats[i].0) {
                blend.RenderTarget[i].BlendEnable = FALSE;
                blend.RenderTarget[i].LogicOpEnable = FALSE;
            }
        }
    }
}

fn sanitize_ds1(ds: &mut D3D12_DEPTH_STENCIL_DESC1, db_supported: bool) {
    unsafe {
        let p = (ds as *mut D3D12_DEPTH_STENCIL_DESC1).cast::<u8>();
        std::slice::from_raw_parts_mut(p.add(18), 2).fill(0);
    }
    if !db_supported {
        ds.DepthBoundsTestEnable = FALSE;
    }
}

fn parse_manifest_text(text: &str) -> Result<Vec<ManifestRow>, String> {
    let mut rows = Vec::new();
    for (line_no, line) in text.lines().enumerate() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 13 {
            continue;
        }
        let col0_hex = cols[0]
            .trim()
            .strip_prefix('P')
            .or_else(|| cols[0].trim().strip_prefix('G'))
            .unwrap_or(cols[0].trim());
        let mut col0_key = [0u8; 16];
        if col0_hex.len() == 32 {
            if let Ok(b) = decode_hex(col0_hex) {
                if b.len() == 16 {
                    col0_key.copy_from_slice(&b);
                }
            }
        }
        let mut stage_keys = Vec::new();
        for tok in cols[1].split(',') {
            if let Some((st_s, kh)) = tok.split_once(':') {
                if kh.len() != 32 {
                    continue;
                }
                let kb = decode_hex(kh)?;
                let mut k = [0u8; 16];
                k.copy_from_slice(&kb);
                let st: u8 = st_s
                    .parse()
                    .map_err(|e| format!("line {}: bad stage '{st_s}': {e}", line_no + 1))?;
                stage_keys.push((st, k));
            }
        }
        if stage_keys.is_empty() {
            continue;
        }
        let num_rtvs: u32 = cols[2]
            .parse()
            .map_err(|e| format!("line {}: num_rtvs: {e}", line_no + 1))?;
        let mut rtv_formats = [0u32; 8];
        for (i, fs) in cols[3].split(',').take(8).enumerate() {
            rtv_formats[i] = fs
                .parse()
                .map_err(|e| format!("line {}: rtv[{i}]: {e}", line_no + 1))?;
        }
        let dsv_format: u32 = cols[4]
            .parse()
            .map_err(|e| format!("line {}: dsv: {e}", line_no + 1))?;
        let sample_count: u32 = cols[5]
            .parse()
            .map_err(|e| format!("line {}: sc: {e}", line_no + 1))?;
        let sample_quality: u32 = cols[6]
            .parse()
            .map_err(|e| format!("line {}: sq: {e}", line_no + 1))?;
        let sample_mask: u32 = cols[7]
            .parse()
            .map_err(|e| format!("line {}: sm: {e}", line_no + 1))?;
        let topology_type: u32 = cols[8]
            .parse()
            .map_err(|e| format!("line {}: topo: {e}", line_no + 1))?;
        let b_bytes = decode_hex(cols[9])?;
        let r_bytes = decode_hex(cols[10])?;
        let d_bytes = decode_hex(cols[11])?;
        if b_bytes.len() != 328 || r_bytes.len() != 44 {
            return Err(format!(
                "line {}: bad blend/rast size ({}/{})",
                line_no + 1,
                b_bytes.len(),
                r_bytes.len()
            ));
        }
        let blend: D3D12_BLEND_DESC =
            unsafe { b_bytes.as_ptr().cast::<D3D12_BLEND_DESC>().read_unaligned() };
        let rasterizer: D3D12_RASTERIZER_DESC =
            unsafe { r_bytes.as_ptr().cast::<D3D12_RASTERIZER_DESC>().read_unaligned() };
        let depth_stencil1: D3D12_DEPTH_STENCIL_DESC1 = match d_bytes.len() {
            56 => unsafe {
                d_bytes
                    .as_ptr()
                    .cast::<D3D12_DEPTH_STENCIL_DESC1>()
                    .read_unaligned()
            },
            52 => {
                let mut tmp = [0u8; 56];
                tmp[0..52].copy_from_slice(&d_bytes);
                unsafe {
                    tmp.as_ptr()
                        .cast::<D3D12_DEPTH_STENCIL_DESC1>()
                        .read_unaligned()
                }
            }
            n => {
                return Err(format!(
                    "line {}: unexpected DS size {n} (expected 52 or 56)",
                    line_no + 1
                ));
            }
        };
        let mut input_elements = Vec::new();
        if cols[12] != "-" && !cols[12].is_empty() {
            for item in cols[12].split(';') {
                let ep: Vec<&str> = item.split(':').collect();
                if ep.len() != 7 {
                    return Err(format!(
                        "line {}: bad input element '{item}'",
                        line_no + 1
                    ));
                }
                let semantic_name = CString::new(decode_hex(ep[0])?)
                    .map_err(|e| format!("line {}: bad semantic CString: {e}", line_no + 1))?;
                input_elements.push(OwnedInputElement {
                    semantic_name,
                    semantic_index: ep[1].parse().map_err(|e| format!("sem_idx: {e}"))?,
                    format: ep[2].parse().map_err(|e| format!("fmt: {e}"))?,
                    input_slot: ep[3].parse().map_err(|e| format!("slot: {e}"))?,
                    aligned_byte_offset: ep[4].parse().map_err(|e| format!("off: {e}"))?,
                    input_slot_class: ep[5].parse().map_err(|e| format!("cls: {e}"))?,
                    instance_data_step_rate: ep[6].parse().map_err(|e| format!("rate: {e}"))?,
                });
            }
        }
        rows.push(ManifestRow {
            col0_key,
            stage_keys,
            num_rtvs,
            rtv_formats,
            dsv_format,
            sample_count,
            sample_quality,
            sample_mask,
            topology_type,
            blend,
            rasterizer,
            depth_stencil1,
            input_elements,
        });
    }
    Ok(rows)
}

fn load_manifest_rows(path: &Path) -> Result<Vec<ManifestRow>, String> {
    let raw = std::fs::read(path)
        .map_err(|e| format!("reading manifest '{}': {e}", path.display()))?;
    let text = if path.extension().and_then(|s| s.to_str()) == Some("gz") {
        let mut cap = (raw.len() * 8).max(16 * 1024 * 1024);
        loop {
            let mut out = vec![0u8; cap];
            let (slice, rc) = zlib_rs::decompress_slice(
                &mut out,
                &raw,
                zlib_rs::InflateConfig { window_bits: 15 + 16 },
            );
            if rc == zlib_rs::ReturnCode::Ok {
                let n = slice.len();
                out.truncate(n);
                break String::from_utf8(out).map_err(|e| format!("manifest utf8: {e}"))?;
            } else if rc == zlib_rs::ReturnCode::BufError && cap < 256 * 1024 * 1024 {
                cap *= 2;
            } else {
                return Err(format!("gzip inflate failed for '{}': {rc:?}", path.display()));
            }
        }
    } else {
        String::from_utf8(raw).map_err(|e| format!("manifest utf8: {e}"))?
    };
    parse_manifest_text(&text)
}

struct PreparedGfx {
    is_mesh: bool,
    is_builtin_hot: bool,
    is_premat_dynamic: bool,
    col0_key: [u8; 16],
    rts0_idx: u32,
    disk_key: [u8; 16],
    wname: [u16; 34],
    label: String,
    stream_buf: Vec<u8>,
    #[allow(dead_code)]
    input_descs: Vec<D3D12_INPUT_ELEMENT_DESC>,
}
unsafe impl Send for PreparedGfx {}
unsafe impl Sync for PreparedGfx {}

fn prepare_gfx_stream(
    store: &CookedShaderStore,
    device: &ID3D12Device,
    row: &ManifestRow,
    db_supported: bool,
) -> Result<PreparedGfx, String> {
    let mut stage_cands: [Vec<u64>; 5] = Default::default();
    let mut vs_bc = D3D12_SHADER_BYTECODE::default();
    let mut ps_bc = D3D12_SHADER_BYTECODE::default();
    let mut ds_bc = D3D12_SHADER_BYTECODE::default();
    let mut hs_bc = D3D12_SHADER_BYTECODE::default();
    let mut gs_bc = D3D12_SHADER_BYTECODE::default();
    let mut as_bc = D3D12_SHADER_BYTECODE::default();
    let mut ms_bc = D3D12_SHADER_BYTECODE::default();
    let mut is_mesh = false;
    let mut label = String::new();

    for &(st, ref ok) in &row.stage_keys {
        let idxs = store
            .lookup_orig_all(ok)
            .ok_or_else(|| format!("missing shader orig_key={}", hex16(ok)))?;
        let ent = &store.entries[idxs[0]];
        if label.is_empty() {
            label = ent.name.clone();
        }
        let bc = D3D12_SHADER_BYTECODE {
            pShaderBytecode: ent.dxil.as_ptr().cast(),
            BytecodeLength: ent.dxil.len(),
        };
        let mut push_unique = |slot: usize, h: u64| {
            if !stage_cands[slot].contains(&h) {
                stage_cands[slot].push(h);
            }
        };
        match st {
            0 => {
                vs_bc = bc;
                for &ei in idxs {
                    let e = &store.entries[ei];
                    push_unique(0, e.pc_hash);
                    if row.topology_type == 19 {
                        if let Some((gs_h, ref gs_dxil, _)) = e.rect_gs {
                            push_unique(2, gs_h);
                            if gs_bc.BytecodeLength == 0 {
                                gs_bc = D3D12_SHADER_BYTECODE {
                                    pShaderBytecode: gs_dxil.as_ptr().cast(),
                                    BytecodeLength: gs_dxil.len(),
                                };
                            }
                        }
                    }
                }
            }
            3 => {
                is_mesh = true;
                ms_bc = bc;
                for &ei in idxs {
                    push_unique(0, store.entries[ei].pc_hash);
                }
            }
            1 => {
                ps_bc = bc;
                for &ei in idxs {
                    push_unique(1, store.entries[ei].pc_hash);
                }
            }
            4 => {
                gs_bc = bc;
                for &ei in idxs {
                    push_unique(2, store.entries[ei].pc_hash);
                }
            }
            6 => {
                hs_bc = bc;
                for &ei in idxs {
                    push_unique(3, store.entries[ei].pc_hash);
                }
            }
            5 => {
                ds_bc = bc;
                for &ei in idxs {
                    push_unique(4, store.entries[ei].pc_hash);
                }
            }
            7 => {
                as_bc = bc;
            }
            _ => {}
        }
    }

    let rts0_idx = store.resolve_gfx_rts0_idx(&stage_cands)?;
    let root_sig_raw = store.get_or_create_rts0(device, rts0_idx)?.as_raw();
    let mut rtv_formats = [DXGI_FORMAT_UNKNOWN; 8];
    for i in 0..(row.num_rtvs as usize).min(8) {
        rtv_formats[i] = DXGI_FORMAT(row.rtv_formats[i] as i32);
    }
    let mut blend = row.blend;
    fix_blend_for_int_rtvs(&mut blend, &rtv_formats, row.num_rtvs);
    let mut ds1 = if row.dsv_format == 0 {
        default_ds1_no_dsv()
    } else {
        row.depth_stencil1
    };
    sanitize_ds1(&mut ds1, db_supported);
    let is_premat_dynamic = pso_heavy_keys::is_premat_dynamic_manifest_col0(&row.col0_key);
    let is_builtin_hot =
        pso_heavy_keys::is_hot_manifest_col0(&row.col0_key) || is_premat_dynamic;

    if is_mesh {
        let mstream = MeshPsoStream::new(MeshPsoBuildArgs {
            root_sig_raw,
            as_bc,
            ms_bc,
            ps_bc,
            blend,
            sample_mask: row.sample_mask,
            rasterizer: row.rasterizer,
            depth_stencil: ds1,
            topology_type: row.topology_type,
            rtv_formats,
            num_rtvs: row.num_rtvs,
            dsv_format: DXGI_FORMAT(row.dsv_format as i32),
            sample_count: row.sample_count,
            sample_quality: row.sample_quality,
        });
        let mut buf = [0u8; 616];
        let sz = mstream.write_compact(&mut buf);
        let stream_buf = buf[..sz].to_vec();
        let disk_key = pso_stream_key::hash_pc_pso_stream(&stream_buf);
        let wname = pso_stream_key::format_pso_wname(false, &disk_key);
        return Ok(PreparedGfx {
            is_mesh: true,
            is_builtin_hot,
            is_premat_dynamic,
            col0_key: row.col0_key,
            rts0_idx,
            disk_key,
            wname,
            label,
            stream_buf,
            input_descs: Vec::new(),
        });
    }

    let input_descs: Vec<D3D12_INPUT_ELEMENT_DESC> = row
        .input_elements
        .iter()
        .map(|e| D3D12_INPUT_ELEMENT_DESC {
            SemanticName: PCSTR(e.semantic_name.as_ptr().cast()),
            SemanticIndex: e.semantic_index,
            Format: DXGI_FORMAT(e.format as i32),
            InputSlot: e.input_slot,
            AlignedByteOffset: e.aligned_byte_offset,
            InputSlotClass: D3D12_INPUT_CLASSIFICATION(e.input_slot_class),
            InstanceDataStepRate: e.instance_data_step_rate,
        })
        .collect();
    let gstream = GfxPsoStream::new(GfxPsoBuildArgs {
        root_sig_raw,
        vs_bc,
        ps_bc,
        ds_bc,
        hs_bc,
        gs_bc,
        blend,
        sample_mask: row.sample_mask,
        rasterizer: row.rasterizer,
        depth_stencil: ds1,
        input_layout: D3D12_INPUT_LAYOUT_DESC {
            pInputElementDescs: if input_descs.is_empty() {
                std::ptr::null()
            } else {
                input_descs.as_ptr()
            },
            NumElements: input_descs.len() as u32,
        },
        topology_type: row.topology_type,
        rtv_formats,
        num_rtvs: row.num_rtvs,
        dsv_format: DXGI_FORMAT(row.dsv_format as i32),
        sample_count: row.sample_count,
        sample_quality: row.sample_quality,
    });
    let stream_buf = gstream.as_bytes().to_vec();
    let disk_key = pso_stream_key::hash_pc_pso_stream(&stream_buf);
    let wname = pso_stream_key::format_pso_wname(false, &disk_key);
    Ok(PreparedGfx {
        is_mesh: false,
        is_builtin_hot,
        is_premat_dynamic,
        col0_key: row.col0_key,
        rts0_idx,
        disk_key,
        wname,
        label,
        stream_buf,
        input_descs,
    })
}

fn verify_stream_key_consistency(stream_buf: &[u8], expected: [u8; 16]) -> Result<(), String> {
    let mut mutated = stream_buf.to_vec();
    if mutated.len() >= 16 && u32::from_le_bytes(mutated[0..4].try_into().unwrap()) == 0 {
        mutated[8..16].copy_from_slice(&0xDEAD_BEEF_CAFE_BABEu64.to_le_bytes());
    }
    let mutated_key = pso_stream_key::hash_pc_pso_stream(&mutated);
    if mutated_key != expected {
        return Err(format!(
            "stream disk_key depends on RootSig pointer! orig={} mutated={}",
            hex16(&expected),
            hex16(&mutated_key)
        ));
    }
    Ok(())
}

fn resolve_cooked_shaders_rpf(cli: &PrewarmCli, wave: u32) -> PathBuf {
    if let Some(ref explicit) = cli.cooked_shaders_rpf {
        return explicit.clone();
    }
    let primary = cli.assets_dir.join("shaders.rpf");
    if wave == 32 {
        let w32 = cli.assets_dir.join("shaders.w32.rpf");
        // In installed packages Step 6 writes active wave directly to assets\shaders.rpf;
        // in a multi-wave repo checkout, fall back to shaders.w32.rpf if shaders.rpf is w64.
        if primary.is_file() {
            if let Ok(bytes) = std::fs::read(&primary) {
                if G6prView::parse_from_rpf(&bytes).is_ok_and(|g| g.wave == 32) {
                    return primary;
                }
            }
        }
        if w32.is_file() {
            return w32;
        }
    }
    primary
}

fn format_hr_map(map: &Mutex<BTreeMap<u32, u64>>) -> String {
    let g = map.lock();
    if g.is_empty() {
        return "[]".to_string();
    }
    let parts: Vec<String> = g.iter().map(|(hr, c)| format!("{hr:#010x}:{c}")).collect();
    format!("[{}]", parts.join(", "))
}

/// Selects up to `target_n` indices from `eligible`, stratified evenly into early (`head`) and
/// late (`tail`) halves so self-check directly distinguishes intra-Step-8 LRU eviction (early
/// slow, late fast) from same-process key/binary non-reuse (both early and late slow).
/// Returns `(index_in_source, is_late)` pairs without duplicates.
fn select_stratified_indices(eligible: &[usize], target_n: usize) -> Vec<(usize, bool)> {
    if eligible.is_empty() || target_n == 0 {
        return Vec::new();
    }
    if eligible.len() <= target_n {
        let split = eligible.len() / 2;
        return eligible
            .iter()
            .enumerate()
            .map(|(i, &idx)| (idx, i >= split))
            .collect();
    }
    let head_n = target_n / 2;
    let tail_n = target_n - head_n;
    let mut out = Vec::with_capacity(target_n);
    for &idx in &eligible[..head_n] {
        out.push((idx, false));
    }
    for &idx in &eligible[eligible.len() - tail_n..] {
        out.push((idx, true));
    }
    out
}

#[derive(Default)]
struct SelfcheckKindAgg {
    hits: usize,
    misses: usize,
    sum_us: u64,
    ge20ms: usize,
    hit_us: Vec<u64>,
    early_us: Vec<u64>,
    late_us: Vec<u64>,
}

impl SelfcheckKindAgg {
    fn record_hit(&mut self, us: u64, is_late: bool) {
        self.hits += 1;
        self.sum_us = self.sum_us.saturating_add(us);
        if us >= 20_000 {
            self.ge20ms += 1;
        }
        self.hit_us.push(us);
        if is_late {
            self.late_us.push(us);
        } else {
            self.early_us.push(us);
        }
    }

    fn record_miss(&mut self) {
        self.misses += 1;
    }

    fn total(&self) -> usize {
        self.hits + self.misses
    }

    fn percentiles(vals: &[u64]) -> (u64, u64, u64, u64) {
        if vals.is_empty() {
            return (0, 0, 0, 0);
        }
        let mut s = vals.to_vec();
        s.sort_unstable();
        let n = s.len();
        (
            s[(n - 1) * 50 / 100],
            s[(n - 1) * 95 / 100],
            s[(n - 1) * 99 / 100],
            s[n - 1],
        )
    }

    fn format_summary(&self, name: &str) -> String {
        let tot = self.total();
        if tot == 0 {
            return format!("{name}=(n=0)");
        }
        let (p50, p95, p99, max) = Self::percentiles(&self.hit_us);
        let sum_ms = self.sum_us as f64 / 1000.0;
        let ge_pct = if self.hits > 0 {
            (self.ge20ms as f64) * 100.0 / (self.hits as f64)
        } else {
            0.0
        };
        format!(
            "{name}=(hit={}/{tot} miss={} sum={sum_ms:.1}ms p50={p50}us p95={p95}us p99={p99}us max={max}us ge20ms={}[{ge_pct:.1}%])",
            self.hits, self.misses, self.ge20ms
        )
    }

    fn format_split(&self, name: &str) -> String {
        let fmt_half = |vals: &[u64]| -> String {
            if vals.is_empty() {
                return "n=0".to_string();
            }
            let (p50, _p95, _p99, max) = Self::percentiles(vals);
            let ge20 = vals.iter().filter(|&&u| u >= 20_000).count();
            format!("n={} p50={p50}us max={max}us ge20={ge20}", vals.len())
        };
        format!(
            "{name}=(early=[{}] late=[{}])",
            fmt_half(&self.early_us),
            fmt_half(&self.late_us),
        )
    }
}

/// Automatically classifies standalone/in-process selfcheck results against Candidate B sub-hypotheses.
pub(crate) fn classify_selfcheck_verdict(
    early_ge20: usize,
    early_hits: usize,
    late_ge20: usize,
    late_hits: usize,
    total_hits: usize,
    total_misses: usize,
) -> &'static str {
    if total_misses > 0 {
        return "MISS_DETECTED";
    }
    if total_hits == 0 {
        return "NO_SAMPLES";
    }
    let early_rate = if early_hits > 0 {
        early_ge20 as f64 / early_hits as f64
    } else {
        0.0
    };
    let late_rate = if late_hits > 0 {
        late_ge20 as f64 / late_hits as f64
    } else {
        0.0
    };
    let overall_rate = (early_ge20 + late_ge20) as f64 / total_hits as f64;
    if early_rate >= 0.15 && late_rate <= 0.05 && early_rate >= late_rate * 3.0 {
        "B3_EARLY_EVICTED"
    } else if overall_rate >= 0.10 {
        "B1_CROSS_PROCESS_SLOW"
    } else {
        "PASS_FAST"
    }
}

/// Re-opens a serialized pipeline library via `CreatePipelineLibrary` and runs timed
/// `LoadComputePipeline`/`LoadPipeline` on stratified (`early` + `late`) samples of CS, Mesh,
/// and Gfx PSOs. Returns `(total_hits, total_misses)`.
#[allow(clippy::too_many_arguments)]
fn run_plib_selfcheck(
    mode: &str,
    dev1: &ID3D12Device1,
    device: &ID3D12Device,
    store: &CookedShaderStore,
    cs_compile_indices: &[usize],
    gfx_items: &[PreparedGfx],
    cs_eligible: &[usize],
    mesh_eligible: &[usize],
    gfx_eligible: &[usize],
    samples_per_kind: usize,
    backing_bytes: &[u8],
    cache_path: &Path,
    cache_dirs: &[PathBuf],
    logger: &PrewarmLogger,
) -> Result<(usize, usize), String> {
    let sc_dirs_before: Vec<blackbox::CacheDirStats> = cache_dirs
        .iter()
        .map(|d| blackbox::scan_cache_dir_stats(d))
        .collect();
    let t_open = Instant::now();
    let lib: ID3D12PipelineLibrary1 = {
        let _op = ScopedThreadOp::enter(
            blackbox::OP_CREATE_PLIB,
            "SelfcheckCreatePipelineLibrary",
            1,
        );
        unsafe { dev1.CreatePipelineLibrary(backing_bytes) }.map_err(|e| {
            format!(
                "PREWARM_SELFCHECK CreatePipelineLibrary FAILED hr={:#010x} path='{}' bytes={}: {e:?}",
                e.code().0 as u32,
                cache_path.display(),
                backing_bytes.len()
            )
        })?
    };
    let reopen_ms = t_open.elapsed().as_secs_f64() * 1000.0;

    let cs_picks = select_stratified_indices(cs_eligible, samples_per_kind);
    let mesh_picks = select_stratified_indices(mesh_eligible, samples_per_kind);
    let gfx_picks = select_stratified_indices(gfx_eligible, samples_per_kind);

    let mut cs_agg = SelfcheckKindAgg::default();
    let mut mesh_agg = SelfcheckKindAgg::default();
    let mut gfx_agg = SelfcheckKindAgg::default();
    let miss_hrs: Mutex<BTreeMap<u32, u64>> = Mutex::new(BTreeMap::new());
    let mut slow_logged = 0usize;
    let mut miss_logged = 0usize;

    for (pos, is_late) in cs_picks {
        safety::touch_prewarm_heartbeat();
        let ent = &store.entries[cs_compile_indices[pos]];
        let rs = store.comp_root_sig(device, ent.pc_hash)?;
        let dk = pso_stream_key::hash_pc_comp_pso(&ent.dxil);
        let wname = pso_stream_key::format_pso_wname(true, &dk);
        let mut desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::ManuallyDrop::new(Some(rs)),
            CS: D3D12_SHADER_BYTECODE {
                pShaderBytecode: ent.dxil.as_ptr().cast(),
                BytecodeLength: ent.dxil.len(),
            },
            ..Default::default()
        };
        let t0 = Instant::now();
        let res = {
            let _op = ScopedThreadOp::enter(blackbox::OP_LOAD_CS, "SelfcheckLoadCS", 1);
            unsafe {
                lib.LoadComputePipeline::<_, ID3D12PipelineState>(PCWSTR(wname.as_ptr()), &desc)
            }
        };
        let us = t0.elapsed().as_micros() as u64;
        unsafe { std::mem::ManuallyDrop::drop(&mut desc.pRootSignature) };
        let bucket = if is_late { "late" } else { "early" };
        match res {
            Ok(_pso) => {
                cs_agg.record_hit(us, is_late);
                if us >= 20_000 && slow_logged < 15 {
                    slow_logged += 1;
                    logger.detail(
                        &format!(
                            "PREWARM_SELFCHECK_SLOW kind=comp bucket={bucket} pos={pos} key={} us={us} label={}",
                            hex16(&dk),
                            ent.name
                        ),
                        true,
                    );
                }
            }
            Err(e) => {
                cs_agg.record_miss();
                let hr = e.code().0 as u32;
                *miss_hrs.lock().entry(hr).or_insert(0) += 1;
                if miss_logged < 15 {
                    miss_logged += 1;
                    logger.detail(
                        &format!(
                            "PREWARM_SELFCHECK_MISS kind=comp bucket={bucket} pos={pos} key={} hr={hr:#010x} us={us} label={}",
                            hex16(&dk),
                            ent.name
                        ),
                        true,
                    );
                }
            }
        }
    }

    for (kind_name, picks, agg) in [
        ("mesh", mesh_picks, &mut mesh_agg),
        ("gfx", gfx_picks, &mut gfx_agg),
    ] {
        for (pos, is_late) in picks {
            safety::touch_prewarm_heartbeat();
            let item = &gfx_items[pos];
            let sdesc = D3D12_PIPELINE_STATE_STREAM_DESC {
                SizeInBytes: item.stream_buf.len(),
                pPipelineStateSubobjectStream: item.stream_buf.as_ptr().cast_mut().cast(),
            };
            let t0 = Instant::now();
            let res = {
                let _op = ScopedThreadOp::enter(
                    if item.is_mesh {
                        blackbox::OP_LOAD_MESH
                    } else {
                        blackbox::OP_LOAD_GFX
                    },
                    "SelfcheckLoadGM",
                    1,
                );
                unsafe {
                    lib.LoadPipeline::<_, ID3D12PipelineState>(PCWSTR(item.wname.as_ptr()), &sdesc)
                }
            };
            let us = t0.elapsed().as_micros() as u64;
            let bucket = if is_late { "late" } else { "early" };
            match res {
                Ok(_pso) => {
                    agg.record_hit(us, is_late);
                    if us >= 20_000 && slow_logged < 15 {
                        slow_logged += 1;
                        logger.detail(
                            &format!(
                                "PREWARM_SELFCHECK_SLOW kind={kind_name} bucket={bucket} pos={pos} key={} us={us} label={}",
                                hex16(&item.disk_key),
                                item.label
                            ),
                            true,
                        );
                    }
                }
                Err(e) => {
                    agg.record_miss();
                    let hr = e.code().0 as u32;
                    *miss_hrs.lock().entry(hr).or_insert(0) += 1;
                    if miss_logged < 15 {
                        miss_logged += 1;
                        logger.detail(
                            &format!(
                                "PREWARM_SELFCHECK_MISS kind={kind_name} bucket={bucket} pos={pos} key={} hr={hr:#010x} us={us} label={}",
                                hex16(&item.disk_key),
                                item.label
                            ),
                            true,
                        );
                    }
                }
            }
        }
    }

    drop(lib);

    let sc_dirs_after: Vec<blackbox::CacheDirStats> = cache_dirs
        .iter()
        .map(|d| blackbox::scan_cache_dir_stats(d))
        .collect();

    let tot_hits = cs_agg.hits + mesh_agg.hits + gfx_agg.hits;
    let tot_miss = cs_agg.misses + mesh_agg.misses + gfx_agg.misses;
    let tot_n = tot_hits + tot_miss;
    let tot_sum_ms = (cs_agg.sum_us + mesh_agg.sum_us + gfx_agg.sum_us) as f64 / 1000.0;
    let tot_ge20 = cs_agg.ge20ms + mesh_agg.ge20ms + gfx_agg.ge20ms;
    let tot_ge20_pct = if tot_hits > 0 {
        (tot_ge20 as f64) * 100.0 / (tot_hits as f64)
    } else {
        0.0
    };
    let early_hits = cs_agg.early_us.len() + mesh_agg.early_us.len() + gfx_agg.early_us.len();
    let late_hits = cs_agg.late_us.len() + mesh_agg.late_us.len() + gfx_agg.late_us.len();
    let early_ge20 = cs_agg.early_us.iter().filter(|&&u| u >= 20_000).count()
        + mesh_agg.early_us.iter().filter(|&&u| u >= 20_000).count()
        + gfx_agg.early_us.iter().filter(|&&u| u >= 20_000).count();
    let late_ge20 = cs_agg.late_us.iter().filter(|&&u| u >= 20_000).count()
        + mesh_agg.late_us.iter().filter(|&&u| u >= 20_000).count()
        + gfx_agg.late_us.iter().filter(|&&u| u >= 20_000).count();
    let verdict = classify_selfcheck_verdict(
        early_ge20,
        early_hits,
        late_ge20,
        late_hits,
        tot_hits,
        tot_miss,
    );

    logger.info(&format!(
        "PREWARM_SELFCHECK mode={mode} cache='{}' bytes={} plib_reopen_ms={reopen_ms:.1} | {} | {} | {} | total=(hit={tot_hits}/{tot_n} miss={tot_miss} sum={tot_sum_ms:.1}ms ge20ms={tot_ge20}[{tot_ge20_pct:.1}%] miss_hr={})",
        cache_path.display(),
        backing_bytes.len(),
        cs_agg.format_summary("cs"),
        mesh_agg.format_summary("mesh"),
        gfx_agg.format_summary("gfx"),
        format_hr_map(&miss_hrs),
    ));
    logger.info(&format!(
        "PREWARM_SELFCHECK_SPLIT mode={mode}: {} | {} | {}",
        cs_agg.format_split("cs"),
        mesh_agg.format_split("mesh"),
        gfx_agg.format_split("gfx"),
    ));
    logger.info(&format!(
        "PREWARM_SELFCHECK_CACHE_DELTA mode={mode}: driver_cache=[{}]",
        blackbox::format_cache_dir_deltas(cache_dirs, &sc_dirs_before, &sc_dirs_after),
    ));
    logger.info(&format!(
        "PREWARM_SELFCHECK_VERDICT mode={mode} verdict={verdict} early_ge20={early_ge20}/{early_hits} late_ge20={late_ge20}/{late_hits} total_hits={tot_hits} total_miss={tot_miss}"
    ));

    Ok((tot_hits, tot_miss))
}

fn parse_hex16_key(s: &str) -> Option<[u8; 16]> {
    let b = s.trim().as_bytes();
    if b.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    for i in 0..16 {
        let hi = (b[i * 2] as char).to_digit(16)? as u8;
        let lo = (b[i * 2 + 1] as char).to_digit(16)? as u8;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

fn load_selfcheck_filter_keys(path: &Path) -> Result<FxHashSet<[u8; 16]>, String> {
    let bytes = std::fs::read(path)
        .map_err(|e| format!("failed to read --selfcheck-keys '{}': {e}", path.display()))?;
    let mut out = FxHashSet::default();
    let is_tsv = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("tsv") || e.eq_ignore_ascii_case("txt"));
    if is_tsv {
        let text = String::from_utf8_lossy(&bytes);
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with("kind\t") {
                continue;
            }
            for col in trimmed.split('\t') {
                if let Some(k) = parse_hex16_key(col) {
                    out.insert(k);
                    break;
                }
            }
        }
    } else if bytes.len() >= 16 && (bytes.len() % 16) == 0 {
        for chunk in bytes.chunks_exact(16) {
            let mut k = [0u8; 16];
            k.copy_from_slice(chunk);
            out.insert(k);
        }
    } else {
        return Err(format!(
            "unsupported --selfcheck-keys format '{}' ({} bytes)",
            path.display(),
            bytes.len()
        ));
    }
    Ok(out)
}

struct LocalHotDiskKeys {
    ordered: Vec<[u8; 16]>,
    set: FxHashSet<[u8; 16]>,
    existed_on_disk: bool,
    status: String,
}

fn load_local_hot_disk_keys(is_warp: bool, wave: u32) -> LocalHotDiskKeys {
    let mut set = FxHashSet::default();
    if is_warp {
        return LocalHotDiskKeys {
            ordered: Vec::new(),
            set,
            existed_on_disk: false,
            status: "warp_skipped".to_string(),
        };
    }
    let path = safety::build_dir().join(format!("pso_hot_keys_w{wave}_v6.bin"));
    let existed_on_disk = path.exists();
    if let Ok(bytes) = std::fs::read(&path) {
        // Pass expected_g6pr_hash=0 during Step 8 so keys from a previous shader release can still
        // be intersected against the new cooked shader set; surviving keys are rewritten cleanly
        // in `G6HK0002(g6pr_hash)` format below.
        let (ordered, status) = crate::pipeline::parse_hot_pso_keys_bytes(&bytes, 0, 8192);
        for &k in &ordered {
            set.insert(k);
        }
        return LocalHotDiskKeys {
            ordered,
            set,
            existed_on_disk,
            status: format!("{status:?}"),
        };
    }
    LocalHotDiskKeys {
        ordered: Vec::new(),
        set,
        existed_on_disk,
        status: "missing".to_string(),
    }
}

/// Loads optional standalone `G6HK0002` sidecar `pso_premat_dyn_keys_w{wave}_v6.bin`
/// (`C2` Option A: strictly separate from `pso_hot_keys`, capped at 64 keys).
fn load_local_premat_dyn_keys(is_warp: bool, wave: u32, g6pr_hash: u64) -> FxHashSet<[u8; 16]> {
    let mut set = FxHashSet::default();
    if is_warp {
        return set;
    }
    let path = crate::pipeline::pso_premat_dyn_keys_path_for(false, wave);
    if let Ok(bytes) = std::fs::read(&path) {
        let (keys, _status) = crate::pipeline::parse_premat_dyn_keys_bytes(&bytes, g6pr_hash);
        for k in keys {
            set.insert(k);
        }
    }
    set
}

/// Builds the bounded wave-matched hot seed list (`<= max_keys`) in strict priority order:
/// surviving local MRU keys (newest first), then built-in hot CS keys, then built-in hot GM keys.
fn build_prioritized_hot_seed_keys(
    valid_local_mru: &[[u8; 16]],
    cs_hot_dks: &[[u8; 16]],
    gm_hot_dks: &[[u8; 16]],
    max_keys: usize,
) -> Vec<[u8; 16]> {
    let mut seen: FxHashSet<[u8; 16]> = FxHashSet::default();
    let mut out: Vec<[u8; 16]> = Vec::with_capacity(max_keys.min(valid_local_mru.len() + cs_hot_dks.len() + gm_hot_dks.len()));
    for &k in valid_local_mru.iter().rev() {
        if out.len() >= max_keys {
            return out;
        }
        if seen.insert(k) {
            out.push(k);
        }
    }
    for &k in cs_hot_dks {
        if out.len() >= max_keys {
            return out;
        }
        if seen.insert(k) {
            out.push(k);
        }
    }
    for &k in gm_hot_dks {
        if out.len() >= max_keys {
            return out;
        }
        if seen.insert(k) {
            out.push(k);
        }
    }
    out
}

fn is_module_loaded(name_w: &str) -> bool {
    let w: Vec<u16> = name_w.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe { !GetModuleHandleW(w.as_ptr()).is_null() }
}

/// Scoped, locally owned D3D12 device context exclusively for `--prewarm-pso` / `--prewarm-selfcheck`.
/// Unlike gameplay `device::NATIVE_GPU` (an immortal `OnceLock`), every COM handle lives inside
/// this struct so `teardown_cleanly()` drives `ID3D12Device::Release()` to `0`, triggering
/// `CDevice::~CDevice()` to synchronously join `D3D Background Thread`s and flush `D3DSCache`/`DXCache`.
struct PrewarmGpuContext {
    factory: IDXGIFactory4,
    adapter: IDXGIAdapter3,
    device: ID3D12Device,
    device5: ID3D12Device5,
    device10: Option<ID3D12Device10>,
    caps: adapter::AdapterCaps,
    debug_enabled: bool,
    align_queues: Vec<ID3D12CommandQueue>,
    align_heaps: Vec<ID3D12DescriptorHeap>,
}

impl PrewarmGpuContext {
    fn create(align_gameplay: bool, logger: &PrewarmLogger) -> Result<Self, String> {
        let is_warp = safety::adapter_is_warp();
        let dbg = safety::debug_layer_enabled();
        let gbv = safety::gbv_enabled();
        let debug_enabled = dbg || gbv;
        let created = adapter::create_adapter_and_device(is_warp, dbg, gbv)?;
        for line in adapter::format_caps_report(&created.caps).lines() {
            safety::log_line(line);
        }
        blackbox::write_env_snapshot(&created.caps);
        safety::register_prewarm_device(created.device.clone());

        let mut align_queues: Vec<ID3D12CommandQueue> = Vec::new();
        let mut align_heaps: Vec<ID3D12DescriptorHeap> = Vec::new();

        if align_gameplay {
            // B2 alignment: create the same 8 command queues as formal gameplay (2 Direct + 4 Compute + 2 Copy),
            // keep live the 1,000,000 shader-visible CBV_SRV_UAV heap + 2,048 SAMPLER heap, and invoke
            // read-only DXR prebuild query so drivers (e.g. NVIDIA `nvrtum64.dll`) initialize DXR state.
            let queue_specs: &[(D3D12_COMMAND_LIST_TYPE, usize)] = &[
                (D3D12_COMMAND_LIST_TYPE_DIRECT, 2),
                (D3D12_COMMAND_LIST_TYPE_COMPUTE, 4),
                (D3D12_COMMAND_LIST_TYPE_COPY, 2),
            ];
            let (mut q_dir, mut q_comp, mut q_copy) = (0usize, 0usize, 0usize);
            for &(qtype, cnt) in queue_specs {
                let desc = D3D12_COMMAND_QUEUE_DESC {
                    Type: qtype,
                    Priority: D3D12_COMMAND_QUEUE_PRIORITY_NORMAL.0,
                    Flags: D3D12_COMMAND_QUEUE_FLAG_NONE,
                    NodeMask: 0,
                };
                for _ in 0..cnt {
                    if let Ok(q) = unsafe { created.device.CreateCommandQueue::<ID3D12CommandQueue>(&desc) } {
                        align_queues.push(q);
                        if qtype == D3D12_COMMAND_LIST_TYPE_DIRECT {
                            q_dir += 1;
                        } else if qtype == D3D12_COMMAND_LIST_TYPE_COMPUTE {
                            q_comp += 1;
                        } else {
                            q_copy += 1;
                        }
                    }
                }
            }
            let view_desc = D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: 1_000_000,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            };
            let view_ok = match unsafe { created.device.CreateDescriptorHeap::<ID3D12DescriptorHeap>(&view_desc) } {
                Ok(h) => {
                    align_heaps.push(h);
                    true
                }
                Err(_) => false,
            };
            let samp_desc = D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER,
                NumDescriptors: 2048,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            };
            let samp_ok = match unsafe { created.device.CreateDescriptorHeap::<ID3D12DescriptorHeap>(&samp_desc) } {
                Ok(h) => {
                    align_heaps.push(h);
                    true
                }
                Err(_) => false,
            };
            let dxr_status = if !created.caps.is_warp && created.caps.raytracing_tier >= 11 {
                let inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
                    Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL,
                    Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE,
                    NumDescs: 1,
                    DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
                    Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
                        InstanceDescs: 0,
                    },
                };
                let mut pre = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
                unsafe {
                    created
                        .device5
                        .GetRaytracingAccelerationStructurePrebuildInfo(&inputs, &mut pre);
                }
                if pre.ResultDataMaxSizeInBytes > 0 {
                    "ok"
                } else {
                    "zero_size"
                }
            } else {
                "skipped_warp_or_unsupported"
            };
            let nvrtum_loaded = is_module_loaded("nvrtum64.dll");
            let n_q = align_queues.len();
            logger.info(&format!(
                "PREWARM_ENV_ALIGNMENT mode=prewarm queues={n_q}(direct={q_dir},compute={q_comp},copy={q_copy}) desc_heaps=(view_1m={view_ok},sampler_2048={samp_ok}) dxr_probe={dxr_status}(nvrtum64={nvrtum_loaded}) swapchain=no(headless_step8) video_enc=no(f9_only)"
            ));
        } else {
            let nvrtum_loaded = is_module_loaded("nvrtum64.dll");
            logger.info(&format!(
                "PREWARM_ENV_ALIGNMENT mode=standalone minimal_device=1 queues=0 desc_heaps=none dxr_probe=no(nvrtum64={nvrtum_loaded}) swapchain=no video_enc=no"
            ));
        }

        Ok(Self {
            factory: created.factory,
            adapter: created.adapter,
            device: created.device,
            device5: created.device5,
            device10: created.device10,
            caps: created.caps,
            debug_enabled,
            align_queues,
            align_heaps,
        })
    }

    /// Drops every child D3D12 COM handle and releases the final `ID3D12Device` reference so
    /// `CDevice::~CDevice()` synchronously joins all `D3D Background Thread`s and flushes
    /// `D3DSCache` / vendor shader caches before process exit.
    fn teardown_cleanly(self, cache_dirs: &[PathBuf], logger: &PrewarmLogger) {
        let dirs_before: Vec<blackbox::CacheDirStats> = cache_dirs
            .iter()
            .map(|d| blackbox::scan_cache_dir_stats(d))
            .collect();
        safety::stop_prewarm_watchdog();
        let t_drop = Instant::now();
        let PrewarmGpuContext {
            factory,
            adapter,
            device,
            device5,
            device10,
            align_queues,
            align_heaps,
            ..
        } = self;
        drop(align_heaps);
        drop(align_queues);
        drop(device10);
        drop(device5);
        // Transfer ownership of the final `ID3D12Device` ref and capture the exact post-Release count.
        let raw_dev = device.into_raw();
        let remaining_refs = unsafe {
            let vtbl = *(raw_dev as *const *const windows_core::IUnknown_Vtbl);
            ((*vtbl).Release)(raw_dev)
        };
        let dev_drop_ms = t_drop.elapsed().as_secs_f64() * 1000.0;
        drop(adapter);
        drop(factory);
        let dirs_after: Vec<blackbox::CacheDirStats> = cache_dirs
            .iter()
            .map(|d| blackbox::scan_cache_dir_stats(d))
            .collect();
        logger.info(&format!(
            "PREWARM_CLEAN_TEARDOWN remaining_device_refs={remaining_refs} dev_drop_ms={dev_drop_ms:.1} post_teardown_cache=[{}]",
            blackbox::format_cache_dir_deltas(cache_dirs, &dirs_before, &dirs_after),
        ));
    }
}

fn run_inner() -> Result<i32, String> {
    let cli = parse_args_from(std::env::args(), crate::shaders::assets_dir(), safety::build_dir())?;
    let logger = PrewarmLogger::open(&cli.log, cli.append_log)?;
    safety::touch_prewarm_heartbeat();

    let (avail_phys, total_phys) = query_host_phys_memory();
    let force_env = std::env::var("GTA6_PREWARM_FORCE_THREADS").is_ok_and(|v| v.trim() == "1");
    let (eff_threads, ram_cap_reason) =
        resolve_effective_prewarm_threads(cli.threads, avail_phys, cli.force_threads || force_env);

    // Align device environment with gameplay during `--prewarm-pso` (B2 protection), while keeping
    // standalone `--prewarm-selfcheck` minimal by default (or aligned via `--selfcheck-align-game`).
    let align_game = (!cli.selfcheck_only && !cli.check) || cli.selfcheck_align_game;
    let g = PrewarmGpuContext::create(align_game, &logger)?;
    let dev1: ID3D12Device1 = g
        .device
        .cast()
        .map_err(|e| format!("cast ID3D12Device1 failed: {e:?}"))?;
    let dev2: ID3D12Device2 = g
        .device
        .cast()
        .map_err(|e| format!("cast ID3D12Device2 failed: {e:?}"))?;

    let adapter_wave = g.caps.wave();
    if let Some(req_wave) = cli.wave {
        if req_wave != adapter_wave {
            let msg = format!(
                "ERROR: requested --wave {req_wave} mismatches active adapter wave={adapter_wave} ('{}')",
                g.caps.name
            );
            logger.info(&msg);
            drop(dev2);
            drop(dev1);
            g.teardown_cleanly(&[], &logger);
            return Err(msg);
        }
    }
    let wave = adapter_wave;
    let db_supported = g.caps.depth_bounds_test_supported;
    let is_warp = g.caps.is_warp;
    let debug_enabled = g.debug_enabled;

    let cooked_rpf = resolve_cooked_shaders_rpf(&cli, wave);
    let cache_path = cli
        .cache
        .clone()
        .unwrap_or_else(|| pipeline::pso_cache_path_for(is_warp, wave));

    let cur_exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "<unknown>".to_string());
    let cwd = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "<unknown>".to_string());
    let d = g.caps.driver;
    let drv_ver = format!(
        "{}.{}.{}.{}",
        d >> 48,
        (d >> 32) & 0xffff,
        (d >> 16) & 0xffff,
        d & 0xffff
    );
    let d3d12_core = adapter::format_d3d12_core_summary();

    let eff_vendor = g.caps.effective_vendor_id();
    let io_start = read_process_io_bytes();
    let cache_dirs = blackbox::vendor_shader_cache_dirs(eff_vendor, is_warp);
    let cache_dirs_before: Vec<blackbox::CacheDirStats> = cache_dirs
        .iter()
        .map(|d| blackbox::scan_cache_dir_stats(d))
        .collect();

    logger.info(&format!(
        "PREWARM_INIT mode=real_exe exe='{}' cwd='{}' adapter='{}' vendor={:#06x} eff_vendor={:#06x} device={:#06x} driver={} wave={} warp={} db={} debug={} threads_req={} threads_eff={} ram_cap={} avail_phys={:.2}GiB total_phys={:.2}GiB hot_only={} fresh={} check={} selfcheck_only={} selfcheck_samples={} cache='{}' {}",
        cur_exe,
        cwd,
        g.caps.name,
        g.caps.vendor_id,
        eff_vendor,
        g.caps.device_id,
        drv_ver,
        wave,
        is_warp,
        db_supported,
        debug_enabled,
        cli.threads,
        eff_threads,
        ram_cap_reason,
        avail_phys as f64 / (1024.0 * 1024.0 * 1024.0),
        total_phys as f64 / (1024.0 * 1024.0 * 1024.0),
        cli.hot_only,
        cli.fresh,
        cli.check,
        cli.selfcheck_only,
        cli.selfcheck_samples,
        cache_path.display(),
        d3d12_core,
    ));

    let t_load = Instant::now();
    let store = CookedShaderStore::load(
        &cooked_rpf,
        &cli.orig_shaders_rpf,
        &cli.exe,
        &cli.emb_dir,
        wave,
    )?;
    safety::touch_prewarm_heartbeat();
    logger.info(&format!(
        "Loaded cooked {} (wave={}, g6pr_hash={:#018x}, rts0={}, gfx_progs={}, comp_progs={}, unique_cs={}, hot_cs_dks={}) in {:.2}s",
        cooked_rpf.display(),
        store.wave,
        store.g6pr_hash,
        store.num_rts0,
        store.num_gfx_progs,
        store.num_comp_progs,
        store.comp_indices.len(),
        store.comp_hot_dks.len(),
        t_load.elapsed().as_secs_f64()
    ));
    store.precreate_all_rts0_deterministic(&g.device, &logger)?;
    safety::touch_prewarm_heartbeat();

    let rows = if cli.no_manifest {
        Vec::new()
    } else {
        load_manifest_rows(&cli.manifest)?
    };
    safety::touch_prewarm_heartbeat();

    let t_prep = Instant::now();
    let mut seen_gfx: FxHashMap<[u8; 16], usize> = FxHashMap::default();
    let mut gfx_items: Vec<PreparedGfx> = Vec::with_capacity(rows.len());
    for (i, row) in rows.iter().enumerate() {
        if let Some(lim) = cli.max_gm {
            if gfx_items.len() >= lim {
                break;
            }
        }
        let prep = prepare_gfx_stream(&store, &g.device, row, db_supported)
            .map_err(|e| format!("preparing manifest row {}: {e}", i + 1))?;
        if i < 64 {
            verify_stream_key_consistency(&prep.stream_buf, prep.disk_key)?;
        }
        if let Some(&existing_idx) = seen_gfx.get(&prep.disk_key) {
            // Preserve hot & premat flags across all duplicate manifest rows mapping to the same PC disk_key.
            gfx_items[existing_idx].is_builtin_hot |= prep.is_builtin_hot;
            gfx_items[existing_idx].is_premat_dynamic |= prep.is_premat_dynamic;
        } else {
            let new_idx = gfx_items.len();
            seen_gfx.insert(prep.disk_key, new_idx);
            gfx_items.push(prep);
        }
        if (i & 0xFFF) == 0 {
            safety::touch_prewarm_heartbeat();
        }
    }
    logger.info(&format!(
        "Prepared {} unique PC Gfx/Mesh PSOs (from {} manifest rows, content-parity self-check OK) in {:.2}s",
        gfx_items.len(),
        rows.len(),
        t_prep.elapsed().as_secs_f64()
    ));

    let cs_all: Vec<usize> = if cli.skip_cs {
        Vec::new()
    } else {
        store.comp_indices.clone()
    };
    let mut seen_cs_dk: FxHashSet<[u8; 16]> = FxHashSet::default();
    let mut cs_compile_indices: Vec<usize> = Vec::with_capacity(cs_all.len());
    for &ei in &cs_all {
        if let Some(lim) = cli.max_cs {
            if cs_compile_indices.len() >= lim {
                break;
            }
        }
        let dk = pso_stream_key::hash_pc_comp_pso(&store.entries[ei].dxil);
        if seen_cs_dk.insert(dk) {
            cs_compile_indices.push(ei);
        }
    }
    logger.info(&format!(
        "Prepared {} unique PC CS disk keys (from {} G6PR comp_progs)",
        cs_compile_indices.len(),
        cs_all.len()
    ));

    if cli.selfcheck_only {
        let backing = std::fs::read(&cache_path).map_err(|e| {
            format!(
                "ERROR: --prewarm-selfcheck failed to read cache '{}': {e}",
                cache_path.display()
            )
        })?;
        if backing.is_empty() {
            return Err(format!(
                "ERROR: --prewarm-selfcheck cache '{}' is empty",
                cache_path.display()
            ));
        }
        let (cs_eligible, mesh_eligible, gfx_eligible, effective_samples, mode_label) =
            if let Some(ref kpath) = cli.selfcheck_keys {
                let filter = load_selfcheck_filter_keys(kpath)?;
                let cs_e: Vec<usize> = (0..cs_compile_indices.len())
                    .filter(|&pos| {
                        let dk = pso_stream_key::hash_pc_comp_pso(&store.entries[cs_compile_indices[pos]].dxil);
                        filter.contains(&dk)
                    })
                    .collect();
                let mesh_e: Vec<usize> = gfx_items
                    .iter()
                    .enumerate()
                    .filter_map(|(i, it)| (it.is_mesh && filter.contains(&it.disk_key)).then_some(i))
                    .collect();
                let gfx_e: Vec<usize> = gfx_items
                    .iter()
                    .enumerate()
                    .filter_map(|(i, it)| (!it.is_mesh && filter.contains(&it.disk_key)).then_some(i))
                    .collect();
                let nmax = cs_e.len().max(mesh_e.len()).max(gfx_e.len()).max(1);
                logger.info(&format!(
                    "PREWARM_SELFCHECK_KEYS path='{}' filter_keys={} matched=(cs={},mesh={},gfx={}) align_game={}",
                    kpath.display(),
                    filter.len(),
                    cs_e.len(),
                    mesh_e.len(),
                    gfx_e.len(),
                    cli.selfcheck_align_game,
                ));
                if std::env::var("GTA6_PREWARM_DUMP_MATCHES").as_deref() == Ok("1") {
                    for &pos in &cs_e {
                        let ent = &store.entries[cs_compile_indices[pos]];
                        let hi64 = pso_heavy_keys::key16_hi64(&ent.orig_key);
                        logger.info(&format!(
                            "SEED_MATCH_CS orig_hi64={hi64:#018x} pc_hash={:#018x} name={}",
                            ent.pc_hash, ent.name
                        ));
                    }
                    for &idx in mesh_e.iter().chain(gfx_e.iter()) {
                        let it = &gfx_items[idx];
                        let hi64 = pso_heavy_keys::key16_hi64(&it.col0_key);
                        logger.info(&format!(
                            "SEED_MATCH_GM col0_hi64={hi64:#018x} is_mesh={} label={}",
                            it.is_mesh, it.label
                        ));
                    }
                }
                let lbl = if cli.selfcheck_align_game {
                    "standalone_keys_aligned"
                } else {
                    "standalone_keys"
                };
                (cs_e, mesh_e, gfx_e, nmax, lbl)
            } else {
                // Partition cold-first, hot-last (matching Step 8 compile order) so standalone
                // `late` bucket validates the genuine hot 3D working set instead of cold manifest tail.
                let local_hot = load_local_hot_disk_keys(is_warp, wave);
                let mut cs_cold = Vec::new();
                let mut cs_hot = Vec::new();
                for (pos, &ei) in cs_compile_indices.iter().enumerate() {
                    let ent = &store.entries[ei];
                    let dk = pso_stream_key::hash_pc_comp_pso(&ent.dxil);
                    if store.comp_hot_dks.contains(&dk)
                        || pso_heavy_keys::is_hot_cs_orig_key(&ent.orig_key)
                        || local_hot.set.contains(&dk)
                    {
                        cs_hot.push(pos);
                    } else {
                        cs_cold.push(pos);
                    }
                }
                cs_cold.extend_from_slice(&cs_hot);
                let mut mesh_cold = Vec::new();
                let mut mesh_hot = Vec::new();
                let mut gfx_cold = Vec::new();
                let mut gfx_hot = Vec::new();
                for (pos, it) in gfx_items.iter().enumerate() {
                    let is_hot = it.is_builtin_hot || local_hot.set.contains(&it.disk_key);
                    match (it.is_mesh, is_hot) {
                        (true, true) => mesh_hot.push(pos),
                        (true, false) => mesh_cold.push(pos),
                        (false, true) => gfx_hot.push(pos),
                        (false, false) => gfx_cold.push(pos),
                    }
                }
                mesh_cold.extend_from_slice(&mesh_hot);
                gfx_cold.extend_from_slice(&gfx_hot);
                let lbl = if cli.selfcheck_align_game {
                    "standalone_aligned"
                } else {
                    "standalone"
                };
                (cs_cold, mesh_cold, gfx_cold, cli.selfcheck_samples, lbl)
            };
        let (_hits, misses) = run_plib_selfcheck(
            mode_label,
            &dev1,
            &g.device,
            &store,
            &cs_compile_indices,
            &gfx_items,
            &cs_eligible,
            &mesh_eligible,
            &gfx_eligible,
            effective_samples,
            &backing,
            &cache_path,
            &cache_dirs,
            &logger,
        )?;
        drop(gfx_items);
        drop(store);
        drop(dev2);
        drop(dev1);
        g.teardown_cleanly(&cache_dirs, &logger);
        logger.flush();
        return Ok(if misses == 0 { 0 } else { 1 });
    }

    // Open or create ID3D12PipelineLibrary1 (never silently swallow invalidation!).
    let t_open = Instant::now();
    let mut backing = if cli.fresh && !cli.check {
        Vec::new()
    } else {
        std::fs::read(&cache_path).unwrap_or_default()
    };
    let input_bytes = backing.len();
    let (lib, open_mode, open_hr): (ID3D12PipelineLibrary1, &'static str, u32) = {
        let _op = ScopedThreadOp::enter(blackbox::OP_CREATE_PLIB, "PrewarmCreatePipelineLibrary", 1);
        if !backing.is_empty() {
            match unsafe { dev1.CreatePipelineLibrary(&backing) } {
                Ok(l) => (l, "loaded", 0),
                Err(e) => {
                    let hr = e.code().0 as u32;
                    if cli.check {
                        let msg = format!(
                            "ERROR: --check CreatePipelineLibrary FAILED hr={hr:#010x} path='{}' bytes={input_bytes}: {e:?}",
                            cache_path.display()
                        );
                        logger.info(&msg);
                        return Err(msg);
                    }
                    logger.info(&format!(
                        "WARN: PREWARM_PLIB_OPEN existing cache invalidated hr={hr:#010x} path='{}' bytes={input_bytes} ({e:?}) -> rebuilding fresh",
                        cache_path.display()
                    ));
                    backing.clear();
                    let fresh_lib = unsafe { dev1.CreatePipelineLibrary(&[]) }
                        .map_err(|e2| format!("CreatePipelineLibrary(empty) failed: {e2:?}"))?;
                    (fresh_lib, "invalidated_rebuilt", hr)
                }
            }
        } else if cli.check {
            let msg = format!(
                "ERROR: --check cache '{}' missing or empty",
                cache_path.display()
            );
            logger.info(&msg);
            return Err(msg);
        } else {
            let fresh_lib = unsafe { dev1.CreatePipelineLibrary(&[]) }
                .map_err(|e| format!("CreatePipelineLibrary(empty) failed: {e:?}"))?;
            (fresh_lib, if cli.fresh { "fresh" } else { "empty" }, 0)
        }
    };
    let open_ms = t_open.elapsed().as_secs_f64() * 1000.0;
    logger.info(&format!(
        "PREWARM_PLIB_OPEN path='{}' input_bytes={input_bytes} mode={open_mode} hr={open_hr:#010x} elapsed_ms={open_ms:.1}",
        cache_path.display()
    ));
    let has_loaded_cache = open_mode == "loaded";

    if cli.check {
        let t_chk = Instant::now();
        let mut cs_hits = 0usize;
        let mut cs_miss = 0usize;
        let mut gm_hits = 0usize;
        let mut gm_miss = 0usize;
        let miss_hrs: Mutex<BTreeMap<u32, u64>> = Mutex::new(BTreeMap::new());

        for &ei in &cs_compile_indices {
            safety::touch_prewarm_heartbeat();
            let ent = &store.entries[ei];
            let rs = store.comp_root_sig(&g.device, ent.pc_hash)?;
            let dk = pso_stream_key::hash_pc_comp_pso(&ent.dxil);
            let wname = pso_stream_key::format_pso_wname(true, &dk);
            let mut desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::ManuallyDrop::new(Some(rs)),
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: ent.dxil.as_ptr().cast(),
                    BytecodeLength: ent.dxil.len(),
                },
                ..Default::default()
            };
            let res = unsafe {
                lib.LoadComputePipeline::<_, ID3D12PipelineState>(PCWSTR(wname.as_ptr()), &desc)
            };
            unsafe { std::mem::ManuallyDrop::drop(&mut desc.pRootSignature) };
            match res {
                Ok(_pso) => cs_hits += 1,
                Err(e) => {
                    cs_miss += 1;
                    let hr = e.code().0 as u32;
                    *miss_hrs.lock().entry(hr).or_insert(0) += 1;
                    if cli.list_misses && cs_miss <= 25 {
                        logger.detail(
                            &format!("  CS_MISS C{} hr={hr:#010x} {}", hex16(&dk), ent.name),
                            true,
                        );
                    }
                }
            }
        }
        for item in &gfx_items {
            safety::touch_prewarm_heartbeat();
            let sdesc = D3D12_PIPELINE_STATE_STREAM_DESC {
                SizeInBytes: item.stream_buf.len(),
                pPipelineStateSubobjectStream: item.stream_buf.as_ptr().cast_mut().cast(),
            };
            match unsafe {
                lib.LoadPipeline::<_, ID3D12PipelineState>(PCWSTR(item.wname.as_ptr()), &sdesc)
            } {
                Ok(_pso) => gm_hits += 1,
                Err(e) => {
                    gm_miss += 1;
                    let hr = e.code().0 as u32;
                    *miss_hrs.lock().entry(hr).or_insert(0) += 1;
                    if cli.list_misses && gm_miss <= 25 {
                        logger.detail(
                            &format!(
                                "  GM_MISS G{} mesh={} hr={hr:#010x} {}",
                                hex16(&item.disk_key),
                                item.is_mesh,
                                item.label
                            ),
                            true,
                        );
                    }
                }
            }
        }
        logger.info(&format!(
            "CHECK v6 {}: CS={cs_hits}/{} (miss={cs_miss}) GM={gm_hits}/{} (miss={gm_miss}) miss_hr={} elapsed={:.2}s",
            cache_path.display(),
            cs_compile_indices.len(),
            gfx_items.len(),
            format_hr_map(&miss_hrs),
            t_chk.elapsed().as_secs_f64()
        ));
        drop(lib);
        drop(gfx_items);
        drop(store);
        drop(dev2);
        drop(dev1);
        g.teardown_cleanly(&cache_dirs, &logger);
        logger.flush();
        return Ok(if cs_miss == 0 && gm_miss == 0 { 0 } else { 1 });
    }

    // B3 hot-set partitioning: identify boot + 3D hot PSOs (wave-agnostic seed union local bounded
    // `pso_hot_keys`), compile cold items FIRST and hot items LAST so hot PSOs stay at the newest
    // tail of vendor shader caches, and support `--hot-only` for exact hot-set vs full benchmarking.
    let local_hot = load_local_hot_disk_keys(is_warp, wave);
    let mut cs_cold_order: Vec<usize> = Vec::with_capacity(cs_compile_indices.len());
    let mut cs_hot_order: Vec<usize> = Vec::new();
    for (pos, &ei) in cs_compile_indices.iter().enumerate() {
        let ent = &store.entries[ei];
        let dk = pso_stream_key::hash_pc_comp_pso(&ent.dxil);
        if store.comp_hot_dks.contains(&dk)
            || pso_heavy_keys::is_hot_cs_orig_key(&ent.orig_key)
            || local_hot.set.contains(&dk)
        {
            cs_hot_order.push(pos);
        } else {
            cs_cold_order.push(pos);
        }
    }
    let local_premat_dyn = load_local_premat_dyn_keys(is_warp, wave, store.g6pr_hash);
    let mut gm_cold_order: Vec<usize> = Vec::with_capacity(gfx_items.len());
    let mut gm_hot_order: Vec<usize> = Vec::new();
    for (pos, item) in gfx_items.iter().enumerate() {
        if item.is_builtin_hot
            || item.is_premat_dynamic
            || local_hot.set.contains(&item.disk_key)
            || local_premat_dyn.contains(&item.disk_key)
        {
            gm_hot_order.push(pos);
        } else {
            gm_cold_order.push(pos);
        }
    }
    let cs_exec_order: Vec<usize> = if cli.hot_only {
        cs_hot_order.clone()
    } else {
        let mut v = Vec::with_capacity(cs_cold_order.len() + cs_hot_order.len());
        v.extend_from_slice(&cs_cold_order);
        v.extend_from_slice(&cs_hot_order);
        v
    };
    let gm_exec_order: Vec<usize> = if cli.hot_only {
        gm_hot_order.clone()
    } else {
        let mut v = Vec::with_capacity(gm_cold_order.len() + gm_hot_order.len());
        v.extend_from_slice(&gm_cold_order);
        v.extend_from_slice(&gm_hot_order);
        v
    };
    logger.info(&format!(
        "PREWARM_HOT_PARTITION hot_only={} local_hot_keys={}({}) cs=(cold={},hot={}) gm=(cold={},hot={}) exec_total={}",
        cli.hot_only,
        local_hot.set.len(),
        local_hot.status,
        cs_cold_order.len(),
        cs_hot_order.len(),
        gm_cold_order.len(),
        gm_hot_order.len(),
        cs_exec_order.len() + gm_exec_order.len(),
    ));

    // Prune surviving local hot keys against the current cooked shader set (`seen_cs_dk` ∪ `seen_gfx`)
    // and upgrade/rewrite `pso_hot_keys_w{wave}_v6.bin` to bounded versioned `G6HK0002(g6pr_hash)`
    // on full Step 8 runs (immediately curing legacy >4096-key upgrade files before Session 1).
    let valid_local_mru: Vec<[u8; 16]> = local_hot
        .ordered
        .iter()
        .copied()
        .filter(|k| seen_cs_dk.contains(k) || seen_gfx.contains_key(k))
        .collect();
    let is_full_shader_universe = !is_warp
        && cli.max_cs.is_none()
        && cli.max_gm.is_none()
        && !cli.no_manifest
        && !cli.skip_cs;
    if is_full_shader_universe && local_hot.existed_on_disk {
        let mut pruned = valid_local_mru.clone();
        if pruned.len() > crate::pipeline::MAX_PERSISTED_HOT_KEYS {
            let drop_n = pruned.len() - crate::pipeline::MAX_PERSISTED_HOT_KEYS;
            pruned.drain(0..drop_n);
        }
        let encoded = crate::pipeline::encode_hot_pso_keys_bytes(store.g6pr_hash, &pruned);
        let keys_path = safety::build_dir().join(format!("pso_hot_keys_w{wave}_v6.bin"));
        let tmp_keys = keys_path.with_extension("bin.tmp");
        if std::fs::write(&tmp_keys, &encoded).is_ok()
            && std::fs::rename(&tmp_keys, &keys_path).is_ok()
        {
            logger.info(&format!(
                "PREWARM_HOT_KEYS_PRUNED path='{}' before={}({}) surviving={} g6pr_hash={:#018x} bytes={}",
                keys_path.display(),
                local_hot.ordered.len(),
                local_hot.status,
                pruned.len(),
                store.g6pr_hash,
                encoded.len(),
            ));
        }
    }

    // Emit wave-specific hot disk_key seed file (`pso_hot_seed_w{wave}_v6.bin`) in versioned
    // `G6HK0002(g6pr_hash)` format so Session 1 immediately prewarms the full wave-matched hot
    // working set (including all 1,000 `CS_RaytracingResolve` variants) in parallel.
    if !is_warp && (!cs_hot_order.is_empty() || !gm_hot_order.is_empty()) {
        let cs_hot_dks: Vec<[u8; 16]> = cs_hot_order
            .iter()
            .map(|&pos| pso_stream_key::hash_pc_comp_pso(&store.entries[cs_compile_indices[pos]].dxil))
            .collect();
        let gm_hot_dks: Vec<[u8; 16]> = gm_hot_order
            .iter()
            .map(|&pos| gfx_items[pos].disk_key)
            .collect();
        let ordered = build_prioritized_hot_seed_keys(
            &valid_local_mru,
            &cs_hot_dks,
            &gm_hot_dks,
            crate::pipeline::MAX_PERSISTED_HOT_KEYS,
        );
        let raw = crate::pipeline::encode_hot_pso_keys_bytes(store.g6pr_hash, &ordered);
        let seed_path = safety::build_dir().join(format!("pso_hot_seed_w{wave}_v6.bin"));
        let tmp_seed = seed_path.with_extension("bin.tmp");
        if std::fs::write(&tmp_seed, &raw).is_ok() {
            let _ = std::fs::rename(&tmp_seed, &seed_path);
            logger.info(&format!(
                "PREWARM_HOT_SEED_WRITTEN path='{}' keys={} g6pr_hash={:#018x} bytes={}",
                seed_path.display(),
                ordered.len(),
                store.g6pr_hash,
                raw.len(),
            ));
        }

        // Remove legacy duplicate `G6PM` v1 file (`pso_premat_w{wave}_v6.bin`) on `--fresh` so
        // Step 8 emits strictly ONE unified pre-registration dynamic bundle (`G6SD0002`).
        if cli.fresh {
            let legacy_premat = safety::build_dir().join(format!("pso_premat_w{wave}_v6.bin"));
            if legacy_premat.exists() {
                let _ = std::fs::remove_file(&legacy_premat);
            }
        }

        // Emit the SINGLE unified compact zero-DXIL GM hot-seed descriptor bundle
        // (`pso_hot_seed_descs_w{wave}_v6.bin`, `G6SD0002`) consumed by `CreateBgScheduler`
        // `PreMatCache`: prioritizes `PREMAT_DYNAMIC_KEYS_HI64` + local `pso_premat_dyn_keys`
        // sidecar entries FIRST, followed by all remaining `gm_hot_order` entries, and embeds
        // verified `(rpf_payload_off, rpf_payload_len)` pointers into read-only `assets/shaders.rpf`
        // so Category B late-DXIL dynamic Gfx stages borrow & verify DXIL with zero disk duplication.
        if !gm_hot_order.is_empty() || !local_premat_dyn.is_empty() {
            let ordered_set: FxHashSet<[u8; 16]> = ordered.iter().copied().collect();
            let mut rpf_loc_by_ptr: FxHashMap<(usize, usize), (u64, u32)> =
                FxHashMap::with_capacity_and_hasher(store.entries.len(), Default::default());
            for ent in &store.entries {
                if let Some(loc) = ent.rpf_payload_loc {
                    rpf_loc_by_ptr.insert((ent.dxil.as_ptr() as usize, ent.dxil.len()), loc);
                }
                if let Some((_, ref gs_dxil, Some(gs_loc))) = ent.rect_gs {
                    rpf_loc_by_ptr.insert((gs_dxil.as_ptr() as usize, gs_dxil.len()), gs_loc);
                }
            }
            let mut desc_bundle = pso_stream_key::HotSeedDescBundle::new(store.g6pr_hash);
            let mut layout_map: FxHashMap<Vec<pso_stream_key::CapturedInputElem>, u32> =
                FxHashMap::default();
            let mut seen_descs: FxHashSet<[u8; 16]> = FxHashSet::default();
            let mut priority_dyn = 0usize;

            // Priority 1: built-in `PREMAT_DYNAMIC_KEYS_HI64` (`bp_id >= 74,195`).
            for item in &gfx_items {
                if !item.is_premat_dynamic || !seen_descs.insert(item.disk_key) {
                    continue;
                }
                if desc_bundle.push_from_stream_with_rpf(
                    &mut layout_map,
                    item.disk_key,
                    item.is_mesh,
                    item.rts0_idx,
                    &item.stream_buf,
                    |ptr, len, _| rpf_loc_by_ptr.get(&(ptr as usize, len)).copied(),
                ) {
                    priority_dyn += 1;
                }
            }
            // Priority 2: local `pso_premat_dyn_keys_w{wave}_v6.bin` sidecar (`C2` Option A).
            if !local_premat_dyn.is_empty() {
                for item in &gfx_items {
                    if !local_premat_dyn.contains(&item.disk_key)
                        || !seen_descs.insert(item.disk_key)
                    {
                        continue;
                    }
                    if desc_bundle.push_from_stream_with_rpf(
                        &mut layout_map,
                        item.disk_key,
                        item.is_mesh,
                        item.rts0_idx,
                        &item.stream_buf,
                        |ptr, len, _| rpf_loc_by_ptr.get(&(ptr as usize, len)).copied(),
                    ) {
                        priority_dyn += 1;
                    }
                }
            }
            // Priority 3: all remaining GM hot-seed entries (including 0.0.18 Ultra* & Category B).
            for &pos in &gm_hot_order {
                let item = &gfx_items[pos];
                if !ordered_set.contains(&item.disk_key) || !seen_descs.insert(item.disk_key) {
                    continue;
                }
                let _ = desc_bundle.push_from_stream_with_rpf(
                    &mut layout_map,
                    item.disk_key,
                    item.is_mesh,
                    item.rts0_idx,
                    &item.stream_buf,
                    |ptr, len, _| rpf_loc_by_ptr.get(&(ptr as usize, len)).copied(),
                );
            }
            // Self-check sample RPF payload locations (including SGD2 high offsets) before writing.
            let mut checked_rpf = 0usize;
            for ent in &desc_bundle.entries {
                for st in &ent.stages {
                    if st.rpf_payload_len > 0 && (checked_rpf < 8 || st.rpf_payload_off >= 0x2000_0000) {
                        if let Err(reason) = pso_stream_key::borrow_dxil_from_rpf(
                            &store.cooked_rpf_bytes,
                            st.rpf_payload_off,
                            st.rpf_payload_len,
                            st.dxil_len,
                            &st.dxil_blake3,
                        ) {
                            return Err(format!(
                                "G6SD0002 RPF offset self-check failed for dk={} off={:#x} len={} reason={reason}",
                                hex16(&ent.disk_key),
                                st.rpf_payload_off,
                                st.rpf_payload_len,
                            ));
                        }
                        checked_rpf += 1;
                        if checked_rpf >= 32 {
                            break;
                        }
                    }
                }
                if checked_rpf >= 32 {
                    break;
                }
            }
            let (rpf_stages, total_stages) = desc_bundle.rpf_stage_coverage();
            if !desc_bundle.entries.is_empty() {
                if let Some(comp) = desc_bundle.encode_compressed() {
                    let descs_path =
                        safety::build_dir().join(format!("pso_hot_seed_descs_w{wave}_v6.bin"));
                    let tmp_descs = descs_path.with_extension("bin.tmp");
                    if std::fs::write(&tmp_descs, &comp).is_ok() {
                        let _ = std::fs::rename(&tmp_descs, &descs_path);
                        logger.info(&format!(
                            "PREWARM_HOT_SEED_DESCS_WRITTEN fmt=G6SD0002 path='{}' entries={} priority_dyn={} local_dyn={} layouts={} rpf_stages={rpf_stages}/{total_stages} selfcheck={checked_rpf} g6pr_hash={:#018x} bytes={}",
                            descs_path.display(),
                            desc_bundle.entries.len(),
                            priority_dyn,
                            local_premat_dyn.len(),
                            desc_bundle.layouts.len(),
                            store.g6pr_hash,
                            comp.len(),
                        ));
                    }
                }
            }
        }
    }

    let lib_lock = RwLock::new(SyncCom(lib));
    let dev_sync = SyncCom(g.device.clone());
    let dev2_sync = SyncCom(dev2);
    let threads = eff_threads.max(1);
    let t_start = Instant::now();
    let cs_hits = AtomicUsize::new(0);
    let cs_new = AtomicUsize::new(0);
    let gm_hits = AtomicUsize::new(0);
    let gm_new = AtomicUsize::new(0);
    let store_ok = AtomicUsize::new(0);
    let store_dup = AtomicUsize::new(0);
    let store_err = AtomicUsize::new(0);
    let load_unexpected_err = AtomicUsize::new(0);
    let warp_wave_skip = AtomicUsize::new(0);
    let failed = AtomicUsize::new(0);
    let load_us_total = AtomicU64::new(0);
    let compile_us_total = AtomicU64::new(0);
    let cs_compile_us = AtomicU64::new(0);
    let mesh_compile_us = AtomicU64::new(0);
    let gfx_compile_us = AtomicU64::new(0);
    let mesh_new = AtomicUsize::new(0);
    let gfx_new = AtomicUsize::new(0);
    let cs_ok_flags: Vec<AtomicU8> = (0..cs_compile_indices.len())
        .map(|_| AtomicU8::new(0))
        .collect();
    let gm_ok_flags: Vec<AtomicU8> = (0..gfx_items.len()).map(|_| AtomicU8::new(0)).collect();
    let cs_cursor = AtomicUsize::new(0);
    let gm_cursor = AtomicUsize::new(0);
    let progress_done = AtomicUsize::new(0);
    let total_pso_work = (cs_exec_order.len() + gm_exec_order.len()).max(1);

    println!("@@PROGRESS step=pso done=0 total={total_pso_work}");
    let _ = stdout().flush();

    // Phase 1: Compute shaders (cold first, hot last)
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| loop {
                let ord_idx = cs_cursor.fetch_add(1, Ordering::Relaxed);
                if ord_idx >= cs_exec_order.len() {
                    break;
                }
                let pos = cs_exec_order[ord_idx];
                safety::touch_prewarm_heartbeat();
                let ent = &store.entries[cs_compile_indices[pos]];
                let rs = match store.comp_root_sig(&dev_sync.0, ent.pc_hash) {
                    Ok(r) => r,
                    Err(e) => {
                        failed.fetch_add(1, Ordering::Relaxed);
                        logger.detail(&format!("CS_RS_FAIL {}: {e}", ent.name), false);
                        let pd = progress_done.fetch_add(1, Ordering::Relaxed) + 1;
                        if pd % 250 == 0 {
                            println!("@@PROGRESS step=pso done={pd} total={total_pso_work}");
                            let _ = stdout().flush();
                        }
                        continue;
                    }
                };
                let dk = pso_stream_key::hash_pc_comp_pso(&ent.dxil);
                let wname = pso_stream_key::format_pso_wname(true, &dk);
                let mut desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::ManuallyDrop::new(Some(rs)),
                    CS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: ent.dxil.as_ptr().cast(),
                        BytecodeLength: ent.dxil.len(),
                    },
                    ..Default::default()
                };

                let mut hit = false;
                if has_loaded_cache {
                    let t_l = Instant::now();
                    let _op = ScopedThreadOp::enter(blackbox::OP_LOAD_CS, &ent.name, threads as u32);
                    let res = {
                        let lg = lock_plib(&lib_lock, debug_enabled);
                        unsafe {
                            lg.lib().LoadComputePipeline::<_, ID3D12PipelineState>(
                                PCWSTR(wname.as_ptr()),
                                &desc,
                            )
                        }
                    };
                    load_us_total.fetch_add(t_l.elapsed().as_micros() as u64, Ordering::Relaxed);
                    match res {
                        Ok(_pso) => {
                            hit = true;
                            cs_hits.fetch_add(1, Ordering::Relaxed);
                            cs_ok_flags[pos].store(1, Ordering::Relaxed);
                        }
                        Err(e) => {
                            let hr = e.code().0 as u32;
                            if hr != 0x8007_0057 {
                                let n = load_unexpected_err.fetch_add(1, Ordering::Relaxed) + 1;
                                if n <= 16 {
                                    logger.detail(
                                        &format!(
                                            "WARN: CS LoadComputePipeline unexpected err (#{n}) C{} hr={hr:#010x} {}: {e:?}",
                                            hex16(&dk),
                                            ent.name
                                        ),
                                        true,
                                    );
                                }
                            }
                        }
                    }
                }

                if !hit {
                    let t_c = Instant::now();
                    let _op = ScopedThreadOp::enter(blackbox::OP_CREATE_CS, &ent.name, threads as u32);
                    let cres = unsafe {
                        dev_sync
                            .0
                            .CreateComputePipelineState::<ID3D12PipelineState>(&desc)
                    };
                    let cus = t_c.elapsed().as_micros() as u64;
                    compile_us_total.fetch_add(cus, Ordering::Relaxed);
                    cs_compile_us.fetch_add(cus, Ordering::Relaxed);
                    match cres {
                        Ok(pso) => {
                            let sres = {
                                let _sop = ScopedThreadOp::enter(blackbox::OP_STORE_PSO, &ent.name, 1);
                                let lg = lib_lock.write();
                                unsafe { lg.0.StorePipeline(PCWSTR(wname.as_ptr()), &pso) }
                            };
                            match sres {
                                Ok(()) => {
                                    store_ok.fetch_add(1, Ordering::Relaxed);
                                    cs_ok_flags[pos].store(1, Ordering::Relaxed);
                                }
                                Err(e) if (e.code().0 as u32) == 0x8007_0057 => {
                                    store_dup.fetch_add(1, Ordering::Relaxed);
                                    cs_ok_flags[pos].store(1, Ordering::Relaxed);
                                }
                                Err(e) => {
                                    let n = store_err.fetch_add(1, Ordering::Relaxed) + 1;
                                    if n <= 16 {
                                        logger.detail(
                                            &format!(
                                                "STORE_FAIL CS (#{n}) C{} hr={:#010x} {}: {e:?}",
                                                hex16(&dk),
                                                e.code().0 as u32,
                                                ent.name
                                            ),
                                            true,
                                        );
                                    }
                                }
                            }
                            let done = cs_new.fetch_add(1, Ordering::Relaxed) + 1;
                            if done % 250 == 0 {
                                logger.info(&format!("  [CS] compiled {done}/{}...", cs_compile_indices.len()));
                            }
                        }
                        Err(e) => {
                            let hr = e.code().0 as u32;
                            if is_warp && hr == 0x8007_0057 {
                                let ws = warp_wave_skip.fetch_add(1, Ordering::Relaxed) + 1;
                                if ws <= 8 {
                                    logger.detail(
                                        &format!("WARP_WAVE_SKIP CS (#{ws}) C{} {}", hex16(&dk), ent.name),
                                        false,
                                    );
                                }
                            } else {
                                let fc = failed.fetch_add(1, Ordering::Relaxed) + 1;
                                logger.detail(
                                    &format!(
                                        "CS_FAIL C{} hr={hr:#010x} {}: {e:?}",
                                        hex16(&dk),
                                        ent.name
                                    ),
                                    fc <= 8,
                                );
                            }
                        }
                    }
                }

                unsafe { std::mem::ManuallyDrop::drop(&mut desc.pRootSignature) };
                let pd = progress_done.fetch_add(1, Ordering::Relaxed) + 1;
                if pd % 250 == 0 {
                    println!("@@PROGRESS step=pso done={pd} total={total_pso_work}");
                    let _ = stdout().flush();
                }
            });
        }
    });

    // Phase 2: Graphics & Mesh PSOs (cold first, hot last)
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| loop {
                let ord_idx = gm_cursor.fetch_add(1, Ordering::Relaxed);
                if ord_idx >= gm_exec_order.len() {
                    break;
                }
                let pos = gm_exec_order[ord_idx];
                safety::touch_prewarm_heartbeat();
                let item = &gfx_items[pos];
                let sdesc = D3D12_PIPELINE_STATE_STREAM_DESC {
                    SizeInBytes: item.stream_buf.len(),
                    pPipelineStateSubobjectStream: item.stream_buf.as_ptr().cast_mut().cast(),
                };

                let mut hit = false;
                if has_loaded_cache {
                    let t_l = Instant::now();
                    let _op = ScopedThreadOp::enter(
                        if item.is_mesh {
                            blackbox::OP_LOAD_MESH
                        } else {
                            blackbox::OP_LOAD_GFX
                        },
                        &item.label,
                        threads as u32,
                    );
                    let res = {
                        let lg = lock_plib(&lib_lock, debug_enabled);
                        unsafe {
                            lg.lib().LoadPipeline::<_, ID3D12PipelineState>(
                                PCWSTR(item.wname.as_ptr()),
                                &sdesc,
                            )
                        }
                    };
                    load_us_total.fetch_add(t_l.elapsed().as_micros() as u64, Ordering::Relaxed);
                    match res {
                        Ok(_pso) => {
                            hit = true;
                            gm_hits.fetch_add(1, Ordering::Relaxed);
                            gm_ok_flags[pos].store(1, Ordering::Relaxed);
                        }
                        Err(e) => {
                            let hr = e.code().0 as u32;
                            if hr != 0x8007_0057 {
                                let n = load_unexpected_err.fetch_add(1, Ordering::Relaxed) + 1;
                                if n <= 16 {
                                    logger.detail(
                                        &format!(
                                            "WARN: GM LoadPipeline unexpected err (#{n}) G{} mesh={} hr={hr:#010x} {}: {e:?}",
                                            hex16(&item.disk_key),
                                            item.is_mesh,
                                            item.label
                                        ),
                                        true,
                                    );
                                }
                            }
                        }
                    }
                }

                if !hit {
                    let t_c = Instant::now();
                    let _op = ScopedThreadOp::enter(
                        if item.is_mesh {
                            blackbox::OP_CREATE_MESH
                        } else {
                            blackbox::OP_CREATE_GFX
                        },
                        &item.label,
                        threads as u32,
                    );
                    let cres = unsafe {
                        dev2_sync
                            .0
                            .CreatePipelineState::<ID3D12PipelineState>(&sdesc)
                    };
                    let cus = t_c.elapsed().as_micros() as u64;
                    compile_us_total.fetch_add(cus, Ordering::Relaxed);
                    if item.is_mesh {
                        mesh_compile_us.fetch_add(cus, Ordering::Relaxed);
                    } else {
                        gfx_compile_us.fetch_add(cus, Ordering::Relaxed);
                    }
                    match cres {
                        Ok(pso) => {
                            let sres = {
                                let _sop = ScopedThreadOp::enter(blackbox::OP_STORE_PSO, &item.label, 1);
                                let lg = lib_lock.write();
                                unsafe { lg.0.StorePipeline(PCWSTR(item.wname.as_ptr()), &pso) }
                            };
                            match sres {
                                Ok(()) => {
                                    store_ok.fetch_add(1, Ordering::Relaxed);
                                    gm_ok_flags[pos].store(1, Ordering::Relaxed);
                                }
                                Err(e) if (e.code().0 as u32) == 0x8007_0057 => {
                                    store_dup.fetch_add(1, Ordering::Relaxed);
                                    gm_ok_flags[pos].store(1, Ordering::Relaxed);
                                }
                                Err(e) => {
                                    let n = store_err.fetch_add(1, Ordering::Relaxed) + 1;
                                    if n <= 16 {
                                        logger.detail(
                                            &format!(
                                                "STORE_FAIL GM (#{n}) G{} hr={:#010x} {}: {e:?}",
                                                hex16(&item.disk_key),
                                                e.code().0 as u32,
                                                item.label
                                            ),
                                            true,
                                        );
                                    }
                                }
                            }
                            if item.is_mesh {
                                mesh_new.fetch_add(1, Ordering::Relaxed);
                            } else {
                                gfx_new.fetch_add(1, Ordering::Relaxed);
                            }
                            let done = gm_new.fetch_add(1, Ordering::Relaxed) + 1;
                            if done % 2000 == 0 {
                                logger.info(&format!("  [GM] compiled {done}/{}...", gfx_items.len()));
                            }
                        }
                        Err(e) => {
                            let hr = e.code().0 as u32;
                            let fc = failed.fetch_add(1, Ordering::Relaxed) + 1;
                            logger.detail(
                                &format!(
                                    "GM_FAIL G{} mesh={} size={} hr={hr:#010x} {}: {e:?}",
                                    hex16(&item.disk_key),
                                    item.is_mesh,
                                    item.stream_buf.len(),
                                    item.label
                                ),
                                fc <= 8,
                            );
                        }
                    }
                }

                let pd = progress_done.fetch_add(1, Ordering::Relaxed) + 1;
                if pd % 500 == 0 {
                    println!("@@PROGRESS step=pso done={pd} total={total_pso_work}");
                    let _ = stdout().flush();
                }
            });
        }
    });

    println!("@@PROGRESS step=pso done={total_pso_work} total={total_pso_work}");
    let _ = stdout().flush();
    safety::touch_prewarm_heartbeat();

    // Serialize pipeline library atomically to disk.
    let t_ser = Instant::now();
    let ser_bytes = {
        let _op = ScopedThreadOp::enter(blackbox::OP_SERIALIZE_PLIB, "PrewarmSerialize", 1);
        let lg = lib_lock.write();
        let sz = unsafe { lg.0.GetSerializedSize() };
        if sz == 0 {
            return Err("ID3D12PipelineLibrary1::GetSerializedSize returned 0".to_string());
        }
        let mut buf = vec![0u8; sz];
        unsafe { lg.0.Serialize(&mut buf) }
            .map_err(|e| format!("ID3D12PipelineLibrary1::Serialize failed: {e:?}"))?;
        buf
    };
    let ser_ms = t_ser.elapsed().as_secs_f64() * 1000.0;

    let t_write = Instant::now();
    if let Some(p) = cache_path.parent() {
        if !p.as_os_str().is_empty() {
            std::fs::create_dir_all(p)
                .map_err(|e| format!("creating cache dir '{}': {e}", p.display()))?;
        }
    }
    let tmp = cache_path.with_extension("bin.tmp");
    std::fs::write(&tmp, &ser_bytes)
        .map_err(|e| format!("writing '{}': {e}", tmp.display()))?;
    std::fs::rename(&tmp, &cache_path).map_err(|e| {
        format!(
            "renaming '{}' -> '{}': {e}",
            tmp.display(),
            cache_path.display()
        )
    })?;
    let write_ms = t_write.elapsed().as_secs_f64() * 1000.0;

    let f_cnt = failed.load(Ordering::Relaxed);
    let s_ok = store_ok.load(Ordering::Relaxed);
    let s_dup = store_dup.load(Ordering::Relaxed);
    let s_err = store_err.load(Ordering::Relaxed);
    let l_err = load_unexpected_err.load(Ordering::Relaxed);
    let ww_skip = warp_wave_skip.load(Ordering::Relaxed);
    let load_ms = load_us_total.load(Ordering::Relaxed) as f64 / 1000.0;
    let compile_ms = compile_us_total.load(Ordering::Relaxed) as f64 / 1000.0;

    logger.info(&format!(
        "PREWARM_PLIB_SAVE path='{}' bytes={} ({:.2} MiB) serialize_ms={ser_ms:.1} write_ms={write_ms:.1}",
        cache_path.display(),
        ser_bytes.len(),
        ser_bytes.len() as f64 / (1024.0 * 1024.0),
    ));
    let warp_tail = if is_warp {
        format!(" warp_wave_skip={ww_skip}")
    } else {
        String::new()
    };
    logger.info(&format!(
        "PREWARM v6 DONE in {:.1}s -> {} ({:.2} MiB): CS hit={}/new={} GM hit={}/new={}(mesh={},gfx={}) store=(ok={s_ok},dup={s_dup},err={s_err}) load_err={l_err} failed={f_cnt}{warp_tail} (load_ms={load_ms:.1} compile_ms={compile_ms:.1}[cs={:.1},mesh={:.1},gfx={:.1}] ser_ms={ser_ms:.1})",
        t_start.elapsed().as_secs_f64(),
        cache_path.display(),
        ser_bytes.len() as f64 / (1024.0 * 1024.0),
        cs_hits.load(Ordering::Relaxed),
        cs_new.load(Ordering::Relaxed),
        gm_hits.load(Ordering::Relaxed),
        gm_new.load(Ordering::Relaxed),
        mesh_new.load(Ordering::Relaxed),
        gfx_new.load(Ordering::Relaxed),
        cs_compile_us.load(Ordering::Relaxed) as f64 / 1000.0,
        mesh_compile_us.load(Ordering::Relaxed) as f64 / 1000.0,
        gfx_compile_us.load(Ordering::Relaxed) as f64 / 1000.0,
    ));

    // Measure Step 8 process I/O write volume and driver shader cache directory size delta.
    let io_after_save = read_process_io_bytes();
    let cache_dirs_after: Vec<blackbox::CacheDirStats> = cache_dirs
        .iter()
        .map(|d| blackbox::scan_cache_dir_stats(d))
        .collect();
    let (proc_rd_mb, proc_wr_mb, non_plib_wr_mb) = match (io_start, io_after_save) {
        (Some((r0, w0)), Some((r1, w1))) => {
            let rd = r1.saturating_sub(r0) as f64 / (1024.0 * 1024.0);
            let wr = w1.saturating_sub(w0) as f64 / (1024.0 * 1024.0);
            let non_plib = w1.saturating_sub(w0).saturating_sub(ser_bytes.len() as u64) as f64
                / (1024.0 * 1024.0);
            (rd, wr, non_plib)
        }
        _ => (0.0, 0.0, 0.0),
    };
    let plib_wr_mb = ser_bytes.len() as f64 / (1024.0 * 1024.0);
    logger.info(&format!(
        "PREWARM_IO_AND_CACHE_DELTA: proc_read_mib={proc_rd_mb:.2} proc_write_mib={proc_wr_mb:.2} plib_write_mib={plib_wr_mb:.2} non_plib_write_mib={non_plib_wr_mb:.2} | driver_cache=[{}]",
        blackbox::format_cache_dir_deltas(&cache_dirs, &cache_dirs_before, &cache_dirs_after),
    ));

    // Drop the original pipeline library before running the post-serialize Load*Pipeline hot-set
    // pass (B1/B3 coverage: exercises the exact `CreatePipelineLibrary(&ser_bytes)` + `Load*Pipeline`
    // path across the ~2,500 hot PSOs right before clean device teardown).
    drop(lib_lock);

    if !is_warp && (!cs_hot_order.is_empty() || !gm_hot_order.is_empty()) {
        let t_hot = Instant::now();
        match unsafe { dev1.CreatePipelineLibrary::<ID3D12PipelineLibrary1>(&ser_bytes) } {
            Ok(hot_lib) => {
                let hot_lib_lock = RwLock::new(SyncCom(hot_lib));
                let hot_cs_ok = AtomicUsize::new(0);
                let hot_gm_ok = AtomicUsize::new(0);
                let hot_miss = AtomicUsize::new(0);
                let hot_ge20 = AtomicUsize::new(0);
                let hcs_cur = AtomicUsize::new(0);
                let hgm_cur = AtomicUsize::new(0);
                let hot_threads = threads.min(4).max(1);
                std::thread::scope(|s| {
                    for _ in 0..hot_threads {
                        s.spawn(|| loop {
                            let i = hcs_cur.fetch_add(1, Ordering::Relaxed);
                            if i >= cs_hot_order.len() {
                                break;
                            }
                            let pos = cs_hot_order[i];
                            if cs_ok_flags[pos].load(Ordering::Relaxed) == 0 {
                                continue;
                            }
                            safety::touch_prewarm_heartbeat();
                            let ent = &store.entries[cs_compile_indices[pos]];
                            let Ok(rs) = store.comp_root_sig(&dev_sync.0, ent.pc_hash) else {
                                continue;
                            };
                            let dk = pso_stream_key::hash_pc_comp_pso(&ent.dxil);
                            let wname = pso_stream_key::format_pso_wname(true, &dk);
                            let mut desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                                pRootSignature: std::mem::ManuallyDrop::new(Some(rs)),
                                CS: D3D12_SHADER_BYTECODE {
                                    pShaderBytecode: ent.dxil.as_ptr().cast(),
                                    BytecodeLength: ent.dxil.len(),
                                },
                                ..Default::default()
                            };
                            let t0 = Instant::now();
                            let res = {
                                let lg = lock_plib(&hot_lib_lock, debug_enabled);
                                unsafe {
                                    lg.lib().LoadComputePipeline::<_, ID3D12PipelineState>(
                                        PCWSTR(wname.as_ptr()),
                                        &desc,
                                    )
                                }
                            };
                            let us = t0.elapsed().as_micros() as u64;
                            unsafe { std::mem::ManuallyDrop::drop(&mut desc.pRootSignature) };
                            match res {
                                Ok(_) => {
                                    hot_cs_ok.fetch_add(1, Ordering::Relaxed);
                                    if us >= 20_000 {
                                        hot_ge20.fetch_add(1, Ordering::Relaxed);
                                    }
                                }
                                Err(_) => {
                                    hot_miss.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                        });
                    }
                });
                std::thread::scope(|s| {
                    for _ in 0..hot_threads {
                        s.spawn(|| loop {
                            let i = hgm_cur.fetch_add(1, Ordering::Relaxed);
                            if i >= gm_hot_order.len() {
                                break;
                            }
                            let pos = gm_hot_order[i];
                            if gm_ok_flags[pos].load(Ordering::Relaxed) == 0 {
                                continue;
                            }
                            safety::touch_prewarm_heartbeat();
                            let item = &gfx_items[pos];
                            let sdesc = D3D12_PIPELINE_STATE_STREAM_DESC {
                                SizeInBytes: item.stream_buf.len(),
                                pPipelineStateSubobjectStream: item.stream_buf.as_ptr().cast_mut().cast(),
                            };
                            let t0 = Instant::now();
                            let res = {
                                let lg = lock_plib(&hot_lib_lock, debug_enabled);
                                unsafe {
                                    lg.lib().LoadPipeline::<_, ID3D12PipelineState>(
                                        PCWSTR(item.wname.as_ptr()),
                                        &sdesc,
                                    )
                                }
                            };
                            let us = t0.elapsed().as_micros() as u64;
                            match res {
                                Ok(_) => {
                                    hot_gm_ok.fetch_add(1, Ordering::Relaxed);
                                    if us >= 20_000 {
                                        hot_ge20.fetch_add(1, Ordering::Relaxed);
                                    }
                                }
                                Err(_) => {
                                    hot_miss.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                        });
                    }
                });
                drop(hot_lib_lock);
                logger.info(&format!(
                    "PREWARM_HOT_RELOAD_PASS threads={hot_threads} cs={}/{} gm={}/{} miss={} ge20ms={} elapsed_ms={:.1}",
                    hot_cs_ok.load(Ordering::Relaxed),
                    cs_hot_order.len(),
                    hot_gm_ok.load(Ordering::Relaxed),
                    gm_hot_order.len(),
                    hot_miss.load(Ordering::Relaxed),
                    hot_ge20.load(Ordering::Relaxed),
                    t_hot.elapsed().as_secs_f64() * 1000.0,
                ));
            }
            Err(e) => {
                logger.info(&format!("WARN: PREWARM_HOT_RELOAD_PASS CreatePipelineLibrary failed: {e:?}"));
            }
        }
    }

    if !cli.no_selfcheck {
        let cs_eligible: Vec<usize> = cs_exec_order
            .iter()
            .copied()
            .filter(|&i| cs_ok_flags[i].load(Ordering::Relaxed) != 0)
            .collect();
        let mesh_eligible: Vec<usize> = gm_exec_order
            .iter()
            .copied()
            .filter(|&i| gm_ok_flags[i].load(Ordering::Relaxed) != 0 && gfx_items[i].is_mesh)
            .collect();
        let gfx_eligible: Vec<usize> = gm_exec_order
            .iter()
            .copied()
            .filter(|&i| gm_ok_flags[i].load(Ordering::Relaxed) != 0 && !gfx_items[i].is_mesh)
            .collect();
        match run_plib_selfcheck(
            "in_process",
            &dev1,
            &g.device,
            &store,
            &cs_compile_indices,
            &gfx_items,
            &cs_eligible,
            &mesh_eligible,
            &gfx_eligible,
            cli.selfcheck_samples,
            &ser_bytes,
            &cache_path,
            &cache_dirs,
            &logger,
        ) {
            Ok((_hits, misses)) if misses > 0 => {
                logger.info(&format!(
                    "WARN: PREWARM_SELFCHECK reported {misses} miss(es) right after Serialize!"
                ));
            }
            Ok(_) => {}
            Err(e) => {
                logger.info(&format!("WARN: {e}"));
            }
        }
    }

    // B1 clean device teardown: drop every child COM object and release the final ID3D12Device
    // reference to 0 so `CDevice::~CDevice()` synchronously joins `D3D Background Thread`s and
    // flushes `D3DSCache` / vendor driver caches before process exit.
    drop(dev2_sync);
    drop(dev_sync);
    drop(gfx_items);
    drop(store);
    drop(dev1);
    g.teardown_cleanly(&cache_dirs, &logger);
    logger.flush();

    Ok(if f_cnt == 0 && s_err == 0 { 0 } else { 1 })
}

enum EitherGuard<'a> {
    Read(parking_lot::RwLockReadGuard<'a, SyncCom<ID3D12PipelineLibrary1>>),
    Write(parking_lot::RwLockWriteGuard<'a, SyncCom<ID3D12PipelineLibrary1>>),
}

fn lock_plib<'a>(
    rw: &'a RwLock<SyncCom<ID3D12PipelineLibrary1>>,
    debug_enabled: bool,
) -> EitherGuard<'a> {
    if debug_enabled {
        EitherGuard::Write(rw.write())
    } else {
        EitherGuard::Read(rw.read())
    }
}

impl<'a> EitherGuard<'a> {
    #[inline]
    fn lib(&self) -> &ID3D12PipelineLibrary1 {
        match self {
            EitherGuard::Read(g) => &g.0,
            EitherGuard::Write(g) => &g.0,
        }
    }
}

pub fn run_and_exit() -> ! {
    let code = match run_inner() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("ERROR: {e}");
            safety::log_line(&format!("FATAL [PREWARM]: {e}"));
            1
        }
    };
    crate::timer_res::shutdown("prewarm_exit", true);
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_args_supports_prewarm_flags_and_bounds() {
        let cli = parse_args_from(
            [
                "snap.exe",
                "--prewarm-pso",
                "--assets-dir",
                r"E:\game\assets",
                "--cooked-shaders-rpf",
                r"E:\game\assets\shaders.rpf",
                "--orig-shaders-rpf",
                r"X:\orig\shaders.rpf",
                "--exe",
                r"X:\orig\game_scarlett_master.exe",
                "--emb-dir",
                r"E:\game\build\emb_shaders",
                "--wave",
                "32",
                "--manifest",
                r"E:\game\scripts\gfx_pso_manifest.tsv.gz",
                "--cache",
                r"E:\game\build\pso_cache_w32_v6.bin",
                "--log",
                r"E:\game\build\pso_prewarm.log",
                "--threads",
                "99",
                "--fresh",
                "--max-cs",
                "16",
                "--max-gm",
                "32",
            ],
            PathBuf::from("assets"),
            PathBuf::from("build"),
        )
        .expect("parse valid args");
        assert_eq!(cli.wave, Some(32));
        assert_eq!(cli.threads, 16);
        assert!(cli.fresh);
        assert!(!cli.check);
        assert_eq!(cli.max_cs, Some(16));
        assert_eq!(cli.max_gm, Some(32));
        assert_eq!(
            cli.cache.as_deref(),
            Some(Path::new(r"E:\game\build\pso_cache_w32_v6.bin"))
        );

        let err = parse_args_from(
            ["snap.exe", "--prewarm-pso", "--wave", "16"],
            PathBuf::from("assets"),
            PathBuf::from("build"),
        )
        .unwrap_err();
        assert!(err.contains("invalid --wave"));

        let err2 = parse_args_from(
            ["snap.exe", "--prewarm-pso", "--no-reexec"],
            PathBuf::from("assets"),
            PathBuf::from("build"),
        )
        .unwrap_err();
        assert!(err2.contains("unknown"));
    }

    #[test]
    fn parse_manifest_row_handles_52b_and_56b_depth_stencil() {
        let blend_hex = "00".repeat(328);
        let rast_hex = "00".repeat(44);
        let ds52_hex = "00".repeat(52);
        let ds56_hex = "00".repeat(56);
        let k0 = "01".repeat(16);
        let k1 = "02".repeat(16);
        let line52 = format!(
            "P{k0}\t0:{k0},1:{k1}\t1\t28,0,0,0,0,0,0,0\t45\t1\t0\t4294967295\t3\t{blend_hex}\t{rast_hex}\t{ds52_hex}\t-\t0"
        );
        let line56 = format!(
            "P{k1}\t3:{k0},1:{k1}\t1\t28,0,0,0,0,0,0,0\t45\t1\t0\t4294967295\t3\t{blend_hex}\t{rast_hex}\t{ds56_hex}\t-\t0"
        );
        let text = format!("# header\n{line52}\n{line56}\n");
        let rows = parse_manifest_text(&text).expect("parse 2 rows");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].stage_keys.len(), 2);
        assert_eq!(rows[1].stage_keys[0].0, 3);
        assert_eq!(rows[0].dsv_format, 45);
    }

    #[test]
    fn blend_fix_and_ds1_sanitization_are_deterministic() {
        let mut blend = D3D12_BLEND_DESC::default();
        blend.RenderTarget[0].BlendEnable = TRUE;
        let mut rtvs = [DXGI_FORMAT_UNKNOWN; 8];
        rtvs[0] = DXGI_FORMAT(42); // R32_UINT (integer format)
        fix_blend_for_int_rtvs(&mut blend, &rtvs, 1);
        assert!(blend.IndependentBlendEnable.as_bool());
        assert!(!blend.RenderTarget[0].BlendEnable.as_bool());

        let mut ds = default_ds1_no_dsv();
        ds.DepthBoundsTestEnable = TRUE;
        sanitize_ds1(&mut ds, false);
        assert!(!ds.DepthBoundsTestEnable.as_bool());
    }

    #[test]
    fn parse_args_supports_selfcheck_flags() {
        let cli = parse_args_from(
            [
                "snap.exe",
                "--prewarm-selfcheck",
                "--selfcheck-samples",
                "30",
                "--no-selfcheck",
            ],
            PathBuf::from("assets"),
            PathBuf::from("build"),
        )
        .expect("parse selfcheck flags");
        assert!(cli.selfcheck_only);
        assert!(cli.no_selfcheck);
        assert_eq!(cli.selfcheck_samples, 30);

        let cli_clamp = parse_args_from(
            ["snap.exe", "--prewarm-pso", "--selfcheck-samples", "9999"],
            PathBuf::from("assets"),
            PathBuf::from("build"),
        )
        .expect("clamp samples");
        assert_eq!(cli_clamp.selfcheck_samples, 200);
        assert!(!cli_clamp.selfcheck_only);
        assert!(!cli_clamp.no_selfcheck);
    }

    #[test]
    fn select_stratified_indices_splits_early_and_late_without_duplicates() {
        assert!(select_stratified_indices(&[], 20).is_empty());

        let small: Vec<usize> = vec![10, 20, 30, 40, 50];
        let picked_small = select_stratified_indices(&small, 20);
        assert_eq!(picked_small.len(), 5);
        assert_eq!(picked_small[0], (10, false));
        assert_eq!(picked_small[1], (20, false));
        assert_eq!(picked_small[2], (30, true));
        assert_eq!(picked_small[4], (50, true));

        let large: Vec<usize> = (100..200).collect();
        let picked = select_stratified_indices(&large, 20);
        assert_eq!(picked.len(), 20);
        let early: Vec<usize> = picked.iter().filter(|x| !x.1).map(|x| x.0).collect();
        let late: Vec<usize> = picked.iter().filter(|x| x.1).map(|x| x.0).collect();
        assert_eq!(early, (100..110).collect::<Vec<_>>());
        assert_eq!(late, (190..200).collect::<Vec<_>>());
    }

    #[test]
    fn selfcheck_agg_reports_percentiles_ge20ms_and_split() {
        let mut agg = SelfcheckKindAgg::default();
        agg.record_hit(200, false);
        agg.record_hit(45_000, false);
        agg.record_hit(300, true);
        agg.record_hit(600, true);
        agg.record_miss();
        let sum = agg.format_summary("cs");
        assert!(sum.contains("hit=4/5 miss=1"), "got: {sum}");
        assert!(sum.contains("ge20ms=1[25.0%]"), "got: {sum}");
        assert!(sum.contains("max=45000us"), "got: {sum}");
        let split = agg.format_split("cs");
        assert!(split.contains("early=[n=2"), "got: {split}");
        assert!(split.contains("ge20=1"), "got: {split}");
        assert!(split.contains("late=[n=2"), "got: {split}");
        assert!(split.contains("ge20=0"), "got: {split}");
    }

    #[test]
    fn standalone_selfcheck_defaults_to_40_samples_and_verdict_classifies_candidate_b() {
        let cli = parse_args_from(
            ["snap.exe", "--prewarm-selfcheck", "--hot-only", "--append-log", "--force-threads"],
            PathBuf::from("assets"),
            PathBuf::from("build"),
        )
        .expect("parse extended flags");
        assert!(cli.selfcheck_only);
        assert_eq!(cli.selfcheck_samples, 40);
        assert!(cli.hot_only);
        assert!(cli.append_log);
        assert!(cli.force_threads);

        assert_eq!(classify_selfcheck_verdict(0, 60, 0, 60, 120, 0), "PASS_FAST");
        assert_eq!(classify_selfcheck_verdict(20, 60, 18, 60, 120, 0), "B1_CROSS_PROCESS_SLOW");
        assert_eq!(classify_selfcheck_verdict(20, 60, 1, 60, 120, 0), "B3_EARLY_EVICTED");
        assert_eq!(classify_selfcheck_verdict(0, 60, 0, 59, 119, 1), "MISS_DETECTED");
    }

    #[test]
    fn resolve_effective_prewarm_threads_tightens_under_low_avail_ram() {
        let gib = 1024u64 * 1024 * 1024;
        assert_eq!(resolve_effective_prewarm_threads(12, 5 * gib, false), (2, "avail_lt_6GiB"));
        assert_eq!(resolve_effective_prewarm_threads(12, 8 * gib, false), (4, "avail_lt_10GiB"));
        assert_eq!(resolve_effective_prewarm_threads(12, 12 * gib, false), (6, "avail_lt_14GiB"));
        assert_eq!(resolve_effective_prewarm_threads(12, 20 * gib, false), (12, "avail_ge_14GiB"));
        assert_eq!(resolve_effective_prewarm_threads(12, 5 * gib, true), (12, "forced"));
    }

    #[test]
    fn prioritized_hot_seed_keeps_newest_local_first_dedups_and_caps() {
        let k1 = [1u8; 16];
        let k2 = [2u8; 16];
        let k3 = [3u8; 16];
        let k4 = [4u8; 16];
        let k5 = [5u8; 16];
        let out = build_prioritized_hot_seed_keys(&[k1, k2], &[k2, k3], &[k3, k4, k5], 4);
        assert_eq!(out, vec![k2, k1, k3, k4]);
        let enc = crate::pipeline::encode_hot_pso_keys_bytes(0x1234_5678, &out);
        let (dec, st) = crate::pipeline::parse_hot_pso_keys_bytes(&enc, 0x1234_5678, 8192);
        assert_eq!(st, crate::pipeline::HotKeysLoadStatus::LoadedV2);
        assert_eq!(dec, out);
    }

}
