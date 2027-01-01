//! Offline Install-Time Bink Video Cooker (`movies.rpf` KB2 -> Native PC H.264 `.mp4`).
//!
//! Hard Constraint HC-2: ZERO stub skipping — every Bink movie in `movies.rpf` is genuinely
//! decoded offline into standard PC H.264/YUV420p `.mp4` files indexed by the 16-byte BLAKE3
//! fingerprint of the first 4 KiB of the `KB2` stream, using Windows built-in Media Foundation
//! (`IMFSinkWriter` H.264 encoder, zero external `ffmpeg.exe` dependency), then played natively
//! at runtime via Windows Media Foundation (`IMFSourceReader`) in `pc_bink.rs`.

mod audio;
mod d3d12_enc;

/// Microsoft D3D12 Agility SDK 1.621.0 exports (`tools/bink_cooker.exe` -> `..\d3d12\D3D12Core.dll`).
/// Required on Windows 10 so `ID3D12VideoDevice3` + `ID3D12VideoEncoder` hardware H.264 encoding
/// loads the bundled Agility SDK `D3D12Core.dll` instead of the inbox Windows 10 runtime.
#[cfg(not(test))]
mod agility_sdk_exports {
    #[repr(transparent)]
    pub struct AgilitySdkPath(*const u8);
    unsafe impl Sync for AgilitySdkPath {}

    #[unsafe(no_mangle)]
    #[used]
    pub static D3D12SDKVersion: u32 = 621;

    #[unsafe(no_mangle)]
    #[used]
    pub static D3D12SDKPath: AgilitySdkPath = AgilitySdkPath(c"..\\d3d12\\".as_ptr().cast());

    #[unsafe(link_section = ".drectve")]
    #[used]
    static D3D12_AGILITY_EXPORTS: [u8; 56] =
        *b" /EXPORT:D3D12SDKVersion,DATA /EXPORT:D3D12SDKPath,DATA ";
}

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use rpf9_cooker::{rpf9, tfit2};
use rustc_hash::FxHashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::core::{GUID, HSTRING, Interface};

const BINKFROMMEMORY: u32 = 0x0400_0000;
const BINKNOFRAMEBUFFERS: u32 = 0x0000_0400;
const BINKNOSKIP: u32 = 0x0008_0000;
const BINKNOTHREADEDIO: u32 = 0x0800_0000;
const BINKALPHA: u32 = 0x0010_0000;
const BINKHDR: u32 = 0x0000_0004;

const LOAD_WITH_ALTERED_SEARCH_PATH: u32 = 0x0000_0008;

// Standard Windows CodecAPI GUIDs (passed via IMFSinkWriter::SetInputMediaType encoding params)
const CODECAPI_AVENC_COMMON_RATE_CONTROL_MODE: GUID =
    GUID::from_u128(0x1c0608e9_370c_4710_8a58_cb6181c42423);
const CODECAPI_AVENC_COMMON_QUALITY: GUID =
    GUID::from_u128(0xfcbf57a3_7ea5_4b0c_9644_69b40c39c391);
const CODECAPI_AVENC_COMMON_QUALITY_VS_SPEED: GUID =
    GUID::from_u128(0x98332df8_03cd_476b_89fa_3f9e442dec9f);
const CODECAPI_AVENC_COMMON_MEAN_BITRATE: GUID =
    GUID::from_u128(0xf7222374_2144_4815_b550_a37f8e12ee52);
const CODECAPI_AVENC_COMMON_MAX_BITRATE: GUID =
    GUID::from_u128(0x9651eae4_39b9_4ebf_85ef_d7f444ec7465);
const CODECAPI_AVENC_MPV_GOP_SIZE: GUID =
    GUID::from_u128(0x95f31b26_95a4_41aa_9303_246a7fc6eef1);
const CODECAPI_AVENC_NUM_WORKER_THREADS: GUID =
    GUID::from_u128(0xb0c8bf60_16f7_4951_a3b9_a9e00492ef1f);

const EAVENC_RC_CBR: u32 = 0;
const EAVENC_RC_PEAK_CONSTRAINED_VBR: u32 = 1;
const EAVENC_RC_UNCONSTRAINED_VBR: u32 = 2;
const EAVENC_RC_QUALITY: u32 = 3;

const EAVENC_H264_PROFILE_HIGH: u32 = 100;
const EAVENC_H265_PROFILE_MAIN_420_8: u32 = 1;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum VideoCodec {
    H264,
    Hevc,
}

impl VideoCodec {
    fn parse(s: &str) -> Self {
        if s.eq_ignore_ascii_case("hevc") || s.eq_ignore_ascii_case("h265") {
            Self::Hevc
        } else {
            Self::H264
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::H264 => "h264",
            Self::Hevc => "hevc",
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct BinkHeaderMem {
    width: u32,
    height: u32,
    frames: u32,
    frame_num: u32,
    last_frame_num: u32,
    frame_rate: u32,
    frame_rate_div: u32,
    read_error: u32,
    open_flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct BinkPlane {
    buffer: *mut u8,
    allocate: i32,
    buffer_pitch: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct BinkFramePlaneSet {
    y_plane: BinkPlane,
    cr_plane: BinkPlane,
    cb_plane: BinkPlane,
    a_plane: BinkPlane,
    h_plane: BinkPlane,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct BinkFrameBuffers {
    total_frames: i32,
    ya_width: u32,
    ya_height: u32,
    crcb_width: u32,
    crcb_height: u32,
    frame_num: u32,
    frames: [BinkFramePlaneSet; 3],
}

#[derive(Parser)]
#[command(
    name = "bink_cooker",
    about = "snap Offline Bink2 (KB2) -> Native PC H.264 MP4 Cooker (Windows Media Foundation)"
)]
struct Cli {
    #[arg(long, default_value = r"game_scarlett_master.exe.bak")]
    exe: PathBuf,

    #[arg(long, default_value = r"movies.rpf")]
    movies_rpf: PathBuf,

    /// Optional: recursively scan ALL `.rpf` archives (including nested RPF9s) under this game
    /// directory instead of only `--movies-rpf` (picks up `pack/story000/story000.rpf`, etc.).
    #[arg(long)]
    scan_dir: Option<PathBuf>,

    #[arg(long, default_value = r"Bink2Scarlett.dll")]
    bink_dll: PathBuf,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Audit all entries inside movies.rpf (resolutions, frames, fps, flags, alpha, HDR, audio, BLAKE3 fingerprints)
    Inspect {
        #[arg(long, default_value_t = 30)]
        show: usize,
    },
    /// Offline-transcode KB2 entries in movies.rpf into PC H.264 MP4s under out_dir via Windows Media Foundation
    Cook {
        #[arg(long, default_value = r"assets\movies_pc")]
        out_dir: PathBuf,
        #[arg(long, default_value = r"build\tools_tmp")]
        tmp_dir: PathBuf,
        #[arg(long, default_value_t = 0)]
        start: usize,
        #[arg(long, default_value_t = 0)]
        limit: usize,
        #[arg(long, default_value_t = 4)]
        workers: usize,
        /// Video codec: "h264" (universal Windows 10/11 default) or "hevc" (optional H.265 when WMF HEVC decoder is available)
        #[arg(long, default_value = "h264")]
        codec: String,
        /// Rate control mode: "vbr" (bitrate derived from original KB2), "quality" (WMF quality-based VBR), or "cqp" (D3D12 HW constant QP)
        #[arg(long, default_value = "vbr")]
        rc_mode: String,
        /// Quality level (1..100) used when --rc-mode quality or as MFT quality hint
        #[arg(long, default_value_t = 82)]
        quality: u32,
        /// I-frame QP for D3D12 HW CQP mode (10..42, default 22)
        #[arg(long, default_value_t = 22)]
        cqp_i: u32,
        /// P-frame QP for D3D12 HW CQP mode (10..42, default 24)
        #[arg(long, default_value_t = 24)]
        cqp_p: u32,
        /// Quality-vs-speed trade-off (0..100, default 65)
        #[arg(long, default_value_t = 65)]
        quality_vs_speed: u32,
        /// Bitrate scale factor applied to original KB2 bitrate in VBR mode (default 0.90)
        #[arg(long, default_value_t = 0.90)]
        bitrate_scale: f64,
        /// Optional: force re-encoding even if output MP4 already exists
        #[arg(long, default_value_t = false)]
        force: bool,
        /// Optional: only cook specific 0-based entry indices (comma-separated)
        #[arg(long)]
        indices: Option<String>,
        /// Hardware H.264 encoder mode: "off" (SW MFT), "auto" (D3D12 HW -> MF HW -> SW MFT), "d3d12" (D3D12 HW only), "mf-hw" (MF HW only), or "force" (HW only)
        #[arg(long, default_value = "off")]
        hw_encoder: String,
        /// Hybrid mode: out of `--workers`, run this many workers with HW MFT and the rest with SW MFT
        #[arg(long, default_value_t = 0)]
        hw_workers: usize,
        /// Optional override for HW worker quality-vs-speed (0..100; defaults to --quality-vs-speed)
        #[arg(long)]
        hw_quality_vs_speed: Option<u32>,
        /// Optional override for HW worker bitrate-scale (defaults to --bitrate-scale)
        #[arg(long)]
        hw_bitrate_scale: Option<f64>,
        /// Optional flag file path: in hybrid mode, delay spawning SW workers until this file exists
        #[arg(long)]
        sw_start_flag: Option<PathBuf>,
        /// Per-worker MFT thread count (0 = default: 2 in worker mode, 4 standalone)
        #[arg(long, default_value_t = 0)]
        mft_threads: u32,
        /// Disable IMFSinkWriter input throttling (`true`/`false`; default `false` enables bounded backpressure to prevent unbounded RAM/commit growth in SW H.264 workers)
        #[arg(long, default_value_t = false, action = clap::ArgAction::Set)]
        disable_throttling: bool,
        /// Enable D3D12 Debug Layer on the D3D12 hardware video encoder (for verification/diagnostics)
        #[arg(long, default_value_t = false)]
        d3d12_debug: bool,
        /// Run SW helper workers at BELOW_NORMAL priority so hybrid encoding does not starve disk-bound lanes
        #[arg(long, default_value_t = false)]
        sw_below_normal: bool,
        /// Internal flag: read pre-scanned movie manifest instead of re-scanning all RPF archives
        #[arg(long, hide = true)]
        manifest_file: Option<PathBuf>,
        /// Internal flag used by spawned worker subprocesses
        #[arg(long, hide = true, default_value_t = false)]
        worker_mode: bool,
        /// Internal flag: worker reads movie indices dynamically from stdin (1 per line)
        #[arg(long, hide = true, default_value_t = false)]
        stdin_queue: bool,
        /// Internal worker stride for subprocess sharding
        #[arg(long, hide = true, default_value_t = 1)]
        worker_stride: usize,
    },
    /// Extract audio tracks of KB2/BIK movies as compact MF AAC-LC `.m4a` (plus `.silent` sentinels)
    CookAudio {
        #[arg(long, default_value = r"assets\movies_pc\audio")]
        out_dir: PathBuf,
        #[arg(long, default_value = r"build\tools_tmp")]
        tmp_dir: PathBuf,
        #[arg(long, default_value_t = 4)]
        workers: usize,
        /// Optional: extract again even if valid track outputs already exist
        #[arg(long, default_value_t = false)]
        force: bool,
        /// Optional: only these 0-based entry indices (comma-separated)
        #[arg(long)]
        indices: Option<String>,
        /// Internal flag: read pre-scanned movie manifest instead of re-scanning all RPF archives
        #[arg(long, hide = true)]
        manifest_file: Option<PathBuf>,
        /// Internal flag used by spawned worker subprocesses
        #[arg(long, hide = true, default_value_t = false)]
        worker_mode: bool,
        /// Internal flag: worker reads movie indices dynamically from stdin (1 per line)
        #[arg(long, hide = true, default_value_t = false)]
        stdin_queue: bool,
    },
    /// Probe hardware D3D12 Video Encode (H.264 Main NV12) availability on this GPU
    ProbeHw {
        #[arg(long, default_value_t = false)]
        d3d12_debug: bool,
    },
    /// Extract a single decoded test PNG frame from a cooked MP4 via Media Foundation
    VerifyFrame {
        mp4: PathBuf,
        out_png: PathBuf,
        #[arg(long, default_value_t = 15)]
        frame: u32,
    },
    /// Compare decoded IYUV frames of two MP4s (e.g. baseline vs candidate) against original KB2 ground truth (PSNR + Y-SSIM + decode latency)
    CompareQuality {
        /// 0-based movie indices (comma-separated)
        #[arg(long)]
        indices: String,
        /// Directory with reference MP4s (e.g. existing assets/movies_pc)
        #[arg(long)]
        ref_dir: PathBuf,
        /// Directory with candidate MP4s
        #[arg(long)]
        cand_dir: PathBuf,
        #[arg(long, default_value = r"build\tools_tmp")]
        tmp_dir: PathBuf,
        /// Sample every N frames to keep runtime fast
        #[arg(long, default_value_t = 15)]
        sample_step: u32,
        /// Optional directory to dump middle sampled frame PNGs (orig / ref / cand) for visual inspection
        #[arg(long)]
        dump_png_dir: Option<PathBuf>,
    },
}

#[derive(Clone, Debug)]
struct MovieEntry {
    idx: usize,
    rpf_path: PathBuf,
    source_label: String,
    off: u64,
    len: u64,
    magic: [u8; 4],
    width: u32,
    height: u32,
    frames: u32,
    fps_num: u32,
    fps_den: u32,
    flags: u32,
    audio_tracks: u32,
    fp16: [u8; 16],
}

impl MovieEntry {
    fn fp_hex(&self) -> String {
        let mut s = String::with_capacity(32);
        for b in self.fp16 {
            use std::fmt::Write as _;
            let _ = write!(&mut s, "{b:02x}");
        }
        s
    }

    fn has_alpha(&self) -> bool {
        (self.flags & BINKALPHA) != 0
    }

    fn has_hdr(&self) -> bool {
        (self.flags & BINKHDR) != 0
    }

    /// Weighted work units in Megapixel-frames (>= 1) for honest progress reporting under LPT ordering.
    fn work_units(&self) -> u64 {
        let px = (self.width.max(16) as u64)
            * (self.height.max(16) as u64)
            * (self.frames.max(1) as u64)
            * if self.has_alpha() { 2 } else { 1 };
        (px / 1_000_000).max(1)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum HwEncoderMode {
    Off,
    Auto,
    Force,
    D3d12,
    MfHw,
}

impl HwEncoderMode {
    fn parse(s: &str) -> Self {
        if s.eq_ignore_ascii_case("auto") || s.eq_ignore_ascii_case("on") {
            Self::Auto
        } else if s.eq_ignore_ascii_case("d3d12") {
            Self::D3d12
        } else if s.eq_ignore_ascii_case("mf-hw") || s.eq_ignore_ascii_case("mf_hw") {
            Self::MfHw
        } else if s.eq_ignore_ascii_case("force") || s.eq_ignore_ascii_case("hw") {
            Self::Force
        } else {
            Self::Off
        }
    }
}

#[derive(Clone, Copy)]
struct EncodeOpts {
    codec: VideoCodec,
    use_quality_mode: bool,
    use_cqp_mode: bool,
    quality: u32,
    cqp_i: u32,
    cqp_p: u32,
    quality_vs_speed: u32,
    bitrate_scale: f64,
    mft_threads: u32,
    hw_mode: HwEncoderMode,
    disable_throttling: bool,
}

/// Resolves per-clip HW vs SW encoding policy:
/// - In Auto mode, short clips (<120f) force SW MFT with qvs >= 65 to avoid VBR ramp-up dips;
/// - Any Auto fallback onto SW raises quality_vs_speed to at least 65 to match SW baseline.
fn resolve_clip_encode_opts(opts: EncodeOpts, try_hw: bool, total_frames: u32) -> (bool, EncodeOpts) {
    let use_hw = try_hw
        && opts.hw_mode != HwEncoderMode::Off
        && !(opts.hw_mode == HwEncoderMode::Auto && total_frames < 120);
    let mut eff_opts = opts;
    if !use_hw && opts.hw_mode == HwEncoderMode::Auto {
        eff_opts.quality_vs_speed = eff_opts.quality_vs_speed.max(65);
    }
    (use_hw, eff_opts)
}

/// Resolves worker-level HW encoder mode & worker count; `--hw-encoder off` always clamps HW workers to 0.
fn resolve_worker_hw_budget(hw_encoder: &str, requested_hw_workers: usize) -> (bool, usize) {
    let hw_allowed = !hw_encoder.eq_ignore_ascii_case("off");
    let eff_hw_workers = if hw_allowed { requested_hw_workers } else { 0 };
    (hw_allowed, eff_hw_workers)
}

/// Only hybrid scheduling (`hw_allowed && eff_hw_workers > 0`) uses `--sw-start-flag` to hold SW
/// workers until CPU-heavy lanes finish while HW workers encode concurrently.
/// In pure-SW mode (`!hw_allowed`, 0 HW workers), gating SW workers on a flag would leave 100% of
/// workers idle and risks permanent deadlock if the signal cannot be created; ignore the flag.
fn resolve_effective_sw_start_flag<'a>(
    hw_allowed: bool,
    eff_hw_workers: usize,
    sw_start_flag: &'a Option<PathBuf>,
) -> Option<&'a Path> {
    if hw_allowed && eff_hw_workers > 0 {
        sw_start_flag.as_deref()
    } else {
        None
    }
}

fn pack_u32_pair(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

fn mf_startup() -> Result<()> {
    unsafe {
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        if hr.0 != 0x8001_0106_u32 as i32 && hr.is_err() {
            bail!("CoInitializeEx failed: {hr:?}");
        }
        MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET)
            .map_err(|e| anyhow::anyhow!("MFStartup failed: {e:?}"))?;
    }
    Ok(())
}

/// Derives target average/peak H.264 bitrates from the source KB2 movie's real bitrate and pixel rate.
fn derive_target_bitrate(
    enc_w: u32,
    enc_h: u32,
    frames: u32,
    fps_num: u32,
    fps_den: u32,
    kb2_bytes: usize,
    bitrate_scale: f64,
    is_alpha: bool,
) -> (u32, u32) {
    let fps = if fps_num > 0 && fps_den > 0 {
        (fps_num as f64) / (fps_den as f64)
    } else {
        30.0
    };
    let duration_s = ((frames.max(1) as f64) / fps).max(1.0 / 30.0);
    let src_bps = (kb2_bytes as f64 * 8.0) / duration_s;
    let px_per_sec = (enc_w as f64) * (enc_h as f64) * fps;

    // Sane per-pixel bounds so 1-frame loops / black title cards / 4K streams all stay crisp & bounded.
    let (min_bpp, max_bpp, abs_min, abs_max) = if is_alpha {
        (0.015, 0.08, 200_000.0, 10_000_000.0)
    } else {
        (0.05, 0.25, 400_000.0, 48_000_000.0)
    };
    let min_bps = (px_per_sec * min_bpp).clamp(abs_min, abs_max * 0.5);
    let max_bps = (px_per_sec * max_bpp).clamp(min_bps * 2.0, abs_max);

    let scaled = if is_alpha {
        src_bps * bitrate_scale * 0.35
    } else {
        src_bps * bitrate_scale
    };
    let avg_bps = scaled.clamp(min_bps, max_bps).round() as u32;
    let peak_bps = ((avg_bps as f64) * 1.5).clamp(avg_bps as f64, 60_000_000.0).round() as u32;
    (avg_bps, peak_bps)
}

/// Native Windows Media Foundation H.264 MP4 encoder (`IMFSinkWriter`, SW IYUV or HW NV12 MFT).
struct MfH264Writer {
    writer: IMFSinkWriter,
    stream_idx: u32,
    enc_w: u32,
    enc_h: u32,
    fps_num: u32,
    fps_den: u32,
    frame_bytes: usize,
    frame_idx: u64,
    use_nv12: bool,
    is_hw: bool,
    mft_name: String,
}

fn query_sink_encoder_name(writer: &IMFSinkWriter, stream_idx: u32) -> (String, bool) {
    unsafe {
        let mut raw_mft: *mut core::ffi::c_void = std::ptr::null_mut();
        let zero = GUID::zeroed();
        let hr = writer.GetServiceForStream(
            stream_idx,
            &zero,
            &IMFTransform::IID,
            &mut raw_mft,
        );
        if hr.is_ok() && !raw_mft.is_null() {
            let mft = IMFTransform::from_raw(raw_mft);
            if let Ok(attrs) = mft.GetAttributes() {
                let is_hw = attrs
                    .GetUINT32(&MF_TRANSFORM_ASYNC)
                    .unwrap_or(0)
                    != 0
                    || attrs
                        .GetStringLength(&MFT_ENUM_HARDWARE_URL_Attribute)
                        .is_ok();
                if let Ok(len) = attrs.GetStringLength(&MFT_FRIENDLY_NAME_Attribute) {
                    let mut wbuf = vec![0u16; (len as usize) + 1];
                    let mut got = 0u32;
                    if attrs
                        .GetString(&MFT_FRIENDLY_NAME_Attribute, &mut wbuf, Some(&mut got))
                        .is_ok()
                    {
                        let end = wbuf.iter().position(|&c| c == 0).unwrap_or(wbuf.len());
                        return (String::from_utf16_lossy(&wbuf[..end]), is_hw);
                    }
                }
                return (if is_hw { "HW_MFT".into() } else { "SW_MFT".into() }, is_hw);
            }
        }
        ("unknown".into(), false)
    }
}

impl MfH264Writer {
    fn create(
        path: &Path,
        enc_w: u32,
        enc_h: u32,
        fps_num: u32,
        fps_den: u32,
        avg_bps: u32,
        peak_bps: u32,
        opts: EncodeOpts,
        is_alpha: bool,
        try_hw: bool,
    ) -> Result<Self> {
        let fps_n = if fps_num > 0 && fps_den > 0 { fps_num } else { 30 };
        let fps_d = if fps_num > 0 && fps_den > 0 { fps_den } else { 1 };

        unsafe {
            let mut attrs: Option<IMFAttributes> = None;
            MFCreateAttributes(&mut attrs, 6)
                .map_err(|e| anyhow::anyhow!("MFCreateAttributes(sink): {e:?}"))?;
            let attrs = attrs.context("MFCreateAttributes returned None")?;
            attrs
                .SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)
                .map_err(|e| anyhow::anyhow!("SetGUID(MPEG4): {e:?}"))?;
            attrs
                .SetUINT32(
                    &MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
                    if try_hw { 1 } else { 0 },
                )
                .map_err(|e| anyhow::anyhow!("SetUINT32(HW_TRANSFORMS): {e:?}"))?;
            if opts.disable_throttling {
                let _ = attrs.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1);
            }
            let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 0);

            let wide = HSTRING::from(path.as_os_str());
            let writer = MFCreateSinkWriterFromURL(&wide, None, &attrs)
                .map_err(|e| anyhow::anyhow!("MFCreateSinkWriterFromURL({}): {e:?}", path.display()))?;

            // Output H.264 or HEVC stream type
            let out_mt = MFCreateMediaType()
                .map_err(|e| anyhow::anyhow!("MFCreateMediaType(out): {e:?}"))?;
            out_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            match opts.codec {
                VideoCodec::H264 => {
                    out_mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
                    out_mt.SetUINT32(&MF_MT_MPEG2_PROFILE, EAVENC_H264_PROFILE_HIGH)?;
                }
                VideoCodec::Hevc => {
                    out_mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_HEVC)?;
                    out_mt.SetUINT32(&MF_MT_MPEG2_PROFILE, EAVENC_H265_PROFILE_MAIN_420_8)?;
                }
            }
            out_mt.SetUINT32(&MF_MT_AVG_BITRATE, avg_bps)?;
            out_mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            out_mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(enc_w, enc_h))?;
            out_mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(fps_n, fps_d))?;
            out_mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1))?;
            if !is_alpha {
                out_mt.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
                out_mt.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
                out_mt.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
                out_mt.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
            }

            let stream_idx = writer
                .AddStream(&out_mt)
                .map_err(|e| anyhow::anyhow!("SinkWriter::AddStream({enc_w}x{enc_h}, {avg_bps} bps): {e:?}"))?;

            // HW H.264 MFTs expect NV12; SW H.264 MFT accepts planar IYUV directly
            let use_nv12 = try_hw;
            let in_mt = MFCreateMediaType()
                .map_err(|e| anyhow::anyhow!("MFCreateMediaType(in): {e:?}"))?;
            in_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            in_mt.SetGUID(
                &MF_MT_SUBTYPE,
                if use_nv12 {
                    &MFVideoFormat_NV12
                } else {
                    &MFVideoFormat_IYUV
                },
            )?;
            in_mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            in_mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(enc_w, enc_h))?;
            in_mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(fps_n, fps_d))?;
            in_mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1))?;
            in_mt.SetUINT32(&MF_MT_DEFAULT_STRIDE, enc_w)?;
            if !is_alpha {
                in_mt.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
                in_mt.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
                in_mt.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
                in_mt.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
            }

            // Encoder parameters (forwarded by SinkWriter to H.264 MFT ICodecAPI)
            let mut enc_params: Option<IMFAttributes> = None;
            MFCreateAttributes(&mut enc_params, 8)
                .map_err(|e| anyhow::anyhow!("MFCreateAttributes(enc): {e:?}"))?;
            let enc_params = enc_params.context("MFCreateAttributes(enc) returned None")?;
            let gop = ((fps_n as f64 / fps_d as f64) * 2.0).round().clamp(15.0, 120.0) as u32;
            let eff_qvs = opts.quality_vs_speed.clamp(0, 100);
            enc_params.SetUINT32(&CODECAPI_AVENC_MPV_GOP_SIZE, gop)?;
            enc_params.SetUINT32(&CODECAPI_AVENC_COMMON_QUALITY_VS_SPEED, eff_qvs)?;
            if !try_hw && opts.mft_threads > 0 {
                let _ = enc_params.SetUINT32(&CODECAPI_AVENC_NUM_WORKER_THREADS, opts.mft_threads);
            }
            if opts.use_quality_mode {
                enc_params.SetUINT32(&CODECAPI_AVENC_COMMON_RATE_CONTROL_MODE, EAVENC_RC_QUALITY)?;
                enc_params.SetUINT32(&CODECAPI_AVENC_COMMON_QUALITY, opts.quality.clamp(1, 100))?;
            } else {
                // Peak-constrained VBR tied to original KB2 bitrate keeps quality & file size closely matched
                enc_params.SetUINT32(
                    &CODECAPI_AVENC_COMMON_RATE_CONTROL_MODE,
                    EAVENC_RC_PEAK_CONSTRAINED_VBR,
                )?;
                enc_params.SetUINT32(&CODECAPI_AVENC_COMMON_MEAN_BITRATE, avg_bps)?;
                enc_params.SetUINT32(&CODECAPI_AVENC_COMMON_MAX_BITRATE, peak_bps)?;
            }

            if let Err(e) = writer.SetInputMediaType(stream_idx, &in_mt, Some(&enc_params)) {
                // Fallback L2: unconstrained VBR preserving avg_bps, gop, qvs, and SW mft_threads
                let mut fb_params: Option<IMFAttributes> = None;
                MFCreateAttributes(&mut fb_params, 6)?;
                let fb_params = fb_params.unwrap();
                let _ = fb_params.SetUINT32(
                    &CODECAPI_AVENC_COMMON_RATE_CONTROL_MODE,
                    EAVENC_RC_UNCONSTRAINED_VBR,
                );
                let _ = fb_params.SetUINT32(&CODECAPI_AVENC_COMMON_MEAN_BITRATE, avg_bps);
                let _ = fb_params.SetUINT32(&CODECAPI_AVENC_MPV_GOP_SIZE, gop);
                let _ = fb_params.SetUINT32(&CODECAPI_AVENC_COMMON_QUALITY_VS_SPEED, eff_qvs);
                if !try_hw && opts.mft_threads > 0 {
                    let _ = fb_params.SetUINT32(&CODECAPI_AVENC_NUM_WORKER_THREADS, opts.mft_threads);
                }
                if let Err(e2) = writer.SetInputMediaType(stream_idx, &in_mt, Some(&fb_params)) {
                    // Fallback L3: CBR preserving avg_bps, gop, qvs, and SW mft_threads
                    let mut cbr_params: Option<IMFAttributes> = None;
                    MFCreateAttributes(&mut cbr_params, 6)?;
                    let cbr_params = cbr_params.unwrap();
                    let _ = cbr_params.SetUINT32(&CODECAPI_AVENC_COMMON_RATE_CONTROL_MODE, EAVENC_RC_CBR);
                    let _ = cbr_params.SetUINT32(&CODECAPI_AVENC_COMMON_MEAN_BITRATE, avg_bps);
                    let _ = cbr_params.SetUINT32(&CODECAPI_AVENC_MPV_GOP_SIZE, gop);
                    let _ = cbr_params.SetUINT32(&CODECAPI_AVENC_COMMON_QUALITY_VS_SPEED, eff_qvs);
                    if !try_hw && opts.mft_threads > 0 {
                        let _ = cbr_params.SetUINT32(&CODECAPI_AVENC_NUM_WORKER_THREADS, opts.mft_threads);
                    }
                    writer
                        .SetInputMediaType(stream_idx, &in_mt, Some(&cbr_params))
                        .map_err(|e3| anyhow::anyhow!("SinkWriter::SetInputMediaType({enc_w}x{enc_h}): L1={e:?}, L2={e2:?}, L3={e3:?}"))?;
                    eprintln!(
                        "[bink_cooker] SetInputMediaType fallback L3 (CBR, {}x{}, try_hw={}, avg_bps={}, qvs={}) after L1={e:?}, L2={e2:?}",
                        enc_w, enc_h, try_hw, avg_bps, eff_qvs
                    );
                } else {
                    eprintln!(
                        "[bink_cooker] SetInputMediaType fallback L2 (UNCONSTRAINED_VBR, {}x{}, try_hw={}, avg_bps={}, qvs={}) after L1={e:?}",
                        enc_w, enc_h, try_hw, avg_bps, eff_qvs
                    );
                }
            }

            let (mft_name, is_hw) = query_sink_encoder_name(&writer, stream_idx);

            writer
                .BeginWriting()
                .map_err(|e| anyhow::anyhow!("SinkWriter::BeginWriting({enc_w}x{enc_h}): {e:?}"))?;

            let frame_bytes = (enc_w as usize) * (enc_h as usize) * 3 / 2;
            Ok(Self {
                writer,
                stream_idx,
                enc_w,
                enc_h,
                fps_num: fps_n,
                fps_den: fps_d,
                frame_bytes,
                frame_idx: 0,
                use_nv12,
                is_hw,
                mft_name,
            })
        }
    }

    fn write_frame_with<F: FnOnce(&mut [u8])>(&mut self, fill: F) -> Result<()> {
        unsafe {
            let buf = MFCreateMemoryBuffer(self.frame_bytes as u32)
                .map_err(|e| anyhow::anyhow!("MFCreateMemoryBuffer: {e:?}"))?;
            let mut ptr: *mut u8 = std::ptr::null_mut();
            let mut max_len = 0u32;
            buf.Lock(&mut ptr, Some(&mut max_len), None)?;
            let slice = std::slice::from_raw_parts_mut(ptr, self.frame_bytes);
            fill(slice);
            buf.Unlock()?;
            buf.SetCurrentLength(self.frame_bytes as u32)?;

            let sample = MFCreateSample().map_err(|e| anyhow::anyhow!("MFCreateSample: {e:?}"))?;
            sample.AddBuffer(&buf)?;

            let pts = (self.frame_idx * 10_000_000 * (self.fps_den as u64)) / (self.fps_num as u64);
            let next_pts =
                ((self.frame_idx + 1) * 10_000_000 * (self.fps_den as u64)) / (self.fps_num as u64);
            let dur = next_pts.saturating_sub(pts).max(1);
            sample.SetSampleTime(pts as i64)?;
            sample.SetSampleDuration(dur as i64)?;

            self.writer
                .WriteSample(self.stream_idx, &sample)
                .map_err(|e| {
                    anyhow::anyhow!(
                        "SinkWriter::WriteSample(frame={}, {}x{}): {e:?}",
                        self.frame_idx,
                        self.enc_w,
                        self.enc_h
                    )
                })?;
            self.frame_idx += 1;
        }
        Ok(())
    }

    fn finalize(self) -> Result<()> {
        let MfH264Writer {
            writer,
            enc_w,
            enc_h,
            ..
        } = self;
        unsafe {
            writer
                .Finalize()
                .map_err(|e| anyhow::anyhow!("SinkWriter::Finalize({enc_w}x{enc_h}): {e:?}"))?;
        }
        Ok(())
    }
}

#[derive(Default)]
struct ScanStats {
    top_rpfs: usize,
    nested_rpfs: usize,
    encrypted_skipped: usize,
    compressed_skipped: usize,
    truncated_warn: usize,
    by_source: std::collections::BTreeMap<String, usize>,
}

fn collect_rpf_files_recursive(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for ent in std::fs::read_dir(dir).with_context(|| format!("read_dir {}", dir.display()))? {
        let ent = ent?;
        let p = ent.path();
        let ft = ent.file_type()?;
        if ft.is_dir() {
            collect_rpf_files_recursive(&p, out)?;
        } else if ft.is_file()
            && p.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("rpf"))
        {
            out.push(p);
        }
    }
    Ok(())
}

fn scan_rpf_slice(
    f: &mut File,
    top_rpf: &Path,
    top_label: &str,
    base_off: u64,
    slice_len: u64,
    tfit: &tfit2::Tfit2Context,
    entries: &mut Vec<MovieEntry>,
    stats: &mut ScanStats,
) -> Result<()> {
    if slice_len < 0x40 {
        return Ok(());
    }
    let mut hdr = [0u8; 0x40];
    f.seek(SeekFrom::Start(base_off))?;
    f.read_exact(&mut hdr)?;
    if &hdr[0..4] != rpf9::RPF9_MAGIC {
        return Ok(());
    }
    let sz1 = u32::from_le_bytes(hdr[4..8].try_into()?) as usize;
    if sz1 < 0x40 || (sz1 as u64) > slice_len {
        return Ok(());
    }
    f.seek(SeekFrom::Start(base_off))?;
    let mut toc_raw = vec![0u8; sz1];
    f.read_exact(&mut toc_raw)?;

    let Ok(toc) = rpf9::parse_and_decrypt_toc(&toc_raw, tfit) else {
        return Ok(());
    };
    let Some(ftbl) = toc.tables.get(&rpf9::TBL_FILES).copied() else {
        return Ok(());
    };

    let mut file_is_enc = vec![false; ftbl.count as usize];
    if let Some(et) = toc.tables.get(&rpf9::TBL_ENC).copied() {
        for e in 0..toc.num_entries {
            if toc.cell(e, et.col_idx).is_some() {
                if let Some(fi) = toc.cell(e, ftbl.col_idx) {
                    if fi < file_is_enc.len() {
                        file_is_enc[fi] = true;
                    }
                }
            }
        }
    }
    let mut file_is_rsc = vec![false; ftbl.count as usize];
    if let Some(rt) = toc.tables.get(&rpf9::TBL_RSC).copied() {
        for e in 0..toc.num_entries {
            if toc.cell(e, rt.col_idx).is_some() {
                if let Some(fi) = toc.cell(e, ftbl.col_idx) {
                    if fi < file_is_rsc.len() {
                        file_is_rsc[fi] = true;
                    }
                }
            }
        }
    }
    let mut file_is_chunked = vec![false; ftbl.count as usize];
    if let Some(ct) = toc.tables.get(&rpf9::TBL_CHUNKS).copied() {
        for e in 0..toc.num_entries {
            if toc.cell(e, ct.col_idx).is_some() {
                if let Some(fi) = toc.cell(e, ftbl.col_idx) {
                    if fi < file_is_chunked.len() {
                        file_is_chunked[fi] = true;
                    }
                }
            }
        }
    }

    let mut hdr4k = vec![0u8; 4096];
    for i in 0..ftbl.count as usize {
        let eo = toc.sec5 + ftbl.offset as usize + i * ftbl.stride as usize;
        if eo + 24 > toc.bytes.len() {
            break;
        }
        let q0 = u64::from_le_bytes(toc.bytes[eo..eo + 8].try_into()?);
        let q1 = u64::from_le_bytes(toc.bytes[eo + 8..eo + 16].try_into()?);
        let q2 = u64::from_le_bytes(toc.bytes[eo + 16..eo + 24].try_into()?);
        let entry_flags = q0 >> 40;
        let rel_off = (q0 & 0x00FF_FFFF_FFFF) * 16;
        let disk_len = q1 * 16;
        let real_len = if q2 > 0 && q2 <= disk_len { q2 } else { disk_len };
        let avail = slice_len.saturating_sub(rel_off);
        let len = real_len.min(avail);
        if file_is_enc[i] {
            stats.encrypted_skipped += 1;
            continue;
        }
        // Resource files (RSC7 textures/models/collisions) and chunked/zlib-compressed blobs
        // are never raw uncompressed KB2/BIK movies or nested 9FPR archives — skip before seeking
        // to eliminate >98% of random disk I/O across 208 GB of RPFs!
        if file_is_rsc[i] {
            continue;
        }
        if file_is_chunked[i] {
            stats.compressed_skipped += 1;
            continue;
        }
        if len < 0x2c {
            continue;
        }

        let abs_off = base_off + rel_off;
        let read_n = (len as usize).min(4096);
        f.seek(SeekFrom::Start(abs_off))?;
        f.read_exact(&mut hdr4k[..read_n])?;

        let mut magic = [0u8; 4];
        magic.copy_from_slice(&hdr4k[0..4]);

        if &magic[0..3] == b"KB2" || &magic[0..3] == b"BIK" {
            let kb2_declared = u32::from_le_bytes(hdr4k[0x04..0x08].try_into()?) as u64 + 8;
            if kb2_declared > len {
                stats.truncated_warn += 1;
            }
            let hash = blake3::hash(&hdr4k[..read_n]);
            let mut fp16 = [0u8; 16];
            fp16.copy_from_slice(&hash.as_bytes()[..16]);
            let frames = u32::from_le_bytes(hdr4k[0x08..0x0c].try_into()?);
            let width = u32::from_le_bytes(hdr4k[0x14..0x18].try_into()?);
            let height = u32::from_le_bytes(hdr4k[0x18..0x1c].try_into()?);
            let fps_num = u32::from_le_bytes(hdr4k[0x1c..0x20].try_into()?);
            let fps_den = u32::from_le_bytes(hdr4k[0x20..0x24].try_into()?);
            let flags = u32::from_le_bytes(hdr4k[0x24..0x28].try_into()?);
            let audio_tracks = u32::from_le_bytes(hdr4k[0x28..0x2c].try_into()?);

            let idx = entries.len();
            entries.push(MovieEntry {
                idx,
                rpf_path: top_rpf.to_path_buf(),
                source_label: top_label.to_string(),
                off: abs_off,
                len,
                magic,
                width,
                height,
                frames,
                fps_num,
                fps_den,
                flags,
                audio_tracks,
                fp16,
            });
            *stats.by_source.entry(top_label.to_string()).or_default() += 1;
        } else if entry_flags == 0 && len >= 0x40 && &magic == rpf9::RPF9_MAGIC {
            stats.nested_rpfs += 1;
            scan_rpf_slice(f, top_rpf, top_label, abs_off, len, tfit, entries, stats)?;
        } else if entry_flags != 0 {
            stats.compressed_skipped += 1;
        }
    }
    Ok(())
}

fn scan_movie_sources(
    exe: &Path,
    movies_rpf: &Path,
    scan_dir: Option<&Path>,
) -> Result<(Vec<MovieEntry>, ScanStats, String)> {
    let tfit = tfit2::Tfit2Context::load_from_exe(exe)?;
    let mut entries = Vec::new();
    let mut stats = ScanStats::default();

    let scan_root_opt = scan_dir.or_else(|| movies_rpf.is_dir().then_some(movies_rpf));

    if let Some(root) = scan_root_opt {
        let mut rpfs = Vec::new();
        collect_rpf_files_recursive(root, &mut rpfs)?;
        rpfs.sort_by(|a, b| {
            let ra = a.strip_prefix(root).unwrap_or(a).to_string_lossy().to_ascii_lowercase();
            let rb = b.strip_prefix(root).unwrap_or(b).to_string_lossy().to_ascii_lowercase();
            let a_mov = ra == "movies.rpf";
            let b_mov = rb == "movies.rpf";
            b_mov.cmp(&a_mov).then_with(|| ra.cmp(&rb))
        });
        for rpf in &rpfs {
            let rel = rpf
                .strip_prefix(root)
                .unwrap_or(rpf)
                .to_string_lossy()
                .replace('\\', "/");
            let mut f = File::open(rpf).with_context(|| format!("open {}", rpf.display()))?;
            let flen = f.metadata()?.len();
            stats.top_rpfs += 1;
            scan_rpf_slice(&mut f, rpf, &rel, 0, flen, &tfit, &mut entries, &mut stats)?;
        }
        Ok((entries, stats, root.display().to_string()))
    } else {
        let rpf = movies_rpf;
        let label = rpf
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| rpf.display().to_string());
        let mut f = File::open(rpf).with_context(|| format!("open {}", rpf.display()))?;
        let flen = f.metadata()?.len();
        stats.top_rpfs = 1;
        scan_rpf_slice(&mut f, rpf, &label, 0, flen, &tfit, &mut entries, &mut stats)?;
        Ok((entries, stats, rpf.display().to_string()))
    }
}

fn write_scan_manifest(path: &Path, entries: &[MovieEntry]) -> Result<()> {
    let mut bw = BufWriter::new(File::create(path)?);
    for e in entries {
        writeln!(
            bw,
            "{}\t{}\t{}\t{:02x}{:02x}{:02x}{:02x}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            e.idx,
            e.off,
            e.len,
            e.magic[0],
            e.magic[1],
            e.magic[2],
            e.magic[3],
            e.width,
            e.height,
            e.frames,
            e.fps_num,
            e.fps_den,
            e.flags,
            e.audio_tracks,
            e.fp_hex(),
            e.source_label,
            e.rpf_path.display(),
        )?;
    }
    bw.flush()?;
    Ok(())
}

fn parse_hex_bytes<const N: usize>(s: &str) -> Result<[u8; N]> {
    if s.len() != N * 2 {
        bail!("hex len {} != {}", s.len(), N * 2);
    }
    let mut out = [0u8; N];
    for i in 0..N {
        out[i] = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16)?;
    }
    Ok(out)
}

fn read_scan_manifest(path: &Path) -> Result<Vec<MovieEntry>> {
    let f = File::open(path).with_context(|| format!("open manifest {}", path.display()))?;
    let mut out = Vec::new();
    for line in BufReader::new(f).lines() {
        let line = line?;
        if line.is_empty() {
            continue;
        }
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() != 14 {
            bail!("bad manifest line column count {}", parts.len());
        }
        out.push(MovieEntry {
            idx: parts[0].parse()?,
            off: parts[1].parse()?,
            len: parts[2].parse()?,
            magic: parse_hex_bytes::<4>(parts[3])?,
            width: parts[4].parse()?,
            height: parts[5].parse()?,
            frames: parts[6].parse()?,
            fps_num: parts[7].parse()?,
            fps_den: parts[8].parse()?,
            flags: parts[9].parse()?,
            audio_tracks: parts[10].parse()?,
            fp16: parse_hex_bytes::<16>(parts[11])?,
            source_label: parts[12].to_string(),
            rpf_path: PathBuf::from(parts[13]),
        });
    }
    Ok(out)
}

/// Prepare only the local decoder copy, using the prebuilt offline allocator.
fn prepare_offline_bink_dll(orig_bink_dll: &Path, tmp_dir: &Path) -> Result<PathBuf> {
    std::fs::create_dir_all(tmp_dir)?;
    let cooker_dll = tmp_dir.join("Bink2Cooker.dll");
    let allocator = std::env::current_exe()?.with_file_name("xm_c.dll");
    std::fs::copy(&allocator, tmp_dir.join("xm_c.dll"))
        .with_context(|| format!("copying offline allocator {}", allocator.display()))?;

    if !cooker_dll.exists() {
        let mut bytes = std::fs::read(orig_bink_dll)
            .with_context(|| format!("reading {}", orig_bink_dll.display()))?;
        let needle = b"xmem.dll\0";
        let repl = b"xm_c.dll\0";
        let mut patched = 0usize;
        for i in 0..bytes.len().saturating_sub(needle.len()) {
            if &bytes[i..i + needle.len()] == needle {
                bytes[i..i + repl.len()].copy_from_slice(repl);
                patched += 1;
            }
        }
        if patched == 0 {
            bail!("could not locate 'xmem.dll' import string in Bink2Scarlett.dll");
        }
        std::fs::write(&cooker_dll, &bytes)?;
    }

    Ok(cooker_dll)
}

struct OfflineBinkDecoder {
    _lib: libloading::Library,
    open: unsafe extern "C" fn(*const u8, u32) -> *mut BinkHeaderMem,
    close: unsafe extern "C" fn(*mut BinkHeaderMem),
    get_fb_info: unsafe extern "C" fn(*mut BinkHeaderMem, *mut BinkFrameBuffers),
    reg_fb: unsafe extern "C" fn(*mut BinkHeaderMem, *const BinkFrameBuffers),
    do_frame: unsafe extern "C" fn(*mut BinkHeaderMem) -> i32,
    next_frame: unsafe extern "C" fn(*mut BinkHeaderMem),
}

impl OfflineBinkDecoder {
    fn load(dll_path: &Path) -> Result<Self> {
        let lib: libloading::Library = unsafe {
            libloading::os::windows::Library::load_with_flags(
                dll_path,
                LOAD_WITH_ALTERED_SEARCH_PATH,
            )
            .with_context(|| format!("LoadLibraryExW({})", dll_path.display()))?
            .into()
        };
        unsafe {
            let open = *lib
                .get::<unsafe extern "C" fn(*const u8, u32) -> *mut BinkHeaderMem>(b"BinkOpen\0")?;
            let close = *lib.get::<unsafe extern "C" fn(*mut BinkHeaderMem)>(b"BinkClose\0")?;
            let get_fb_info = *lib.get::<unsafe extern "C" fn(
                *mut BinkHeaderMem,
                *mut BinkFrameBuffers,
            )>(b"BinkGetFrameBuffersInfo\0")?;
            let reg_fb = *lib.get::<unsafe extern "C" fn(
                *mut BinkHeaderMem,
                *const BinkFrameBuffers,
            )>(b"BinkRegisterFrameBuffers\0")?;
            let do_frame =
                *lib.get::<unsafe extern "C" fn(*mut BinkHeaderMem) -> i32>(b"BinkDoFrame\0")?;
            let next_frame =
                *lib.get::<unsafe extern "C" fn(*mut BinkHeaderMem)>(b"BinkNextFrame\0")?;
            Ok(Self {
                _lib: lib,
                open,
                close,
                get_fb_info,
                reg_fb,
                do_frame,
                next_frame,
            })
        }
    }

    /// Decodes a `KB2` memory buffer into a native PC H.264 `.mp4` file (and optional `.alpha.mp4`)
    /// using native D3D12 Hardware Video Encode (`ID3D12VideoEncoder`, NVENC/VCN/QSV) with automatic
    /// fallback to Windows Media Foundation HW MFT -> SW MFT (`IMFSinkWriter`).
    fn transcode_movie(
        &self,
        kb2_bytes: &[u8],
        out_mp4: &Path,
        opts: EncodeOpts,
        d3d12_dev: Option<&d3d12_enc::D3d12EncodeDevice>,
        mut on_frame_tick: impl FnMut(u64),
    ) -> Result<(u32, u32, u32, bool, bool, u32, bool, String)> {
        match opts.hw_mode {
            HwEncoderMode::Off => {
                self.transcode_movie_mf(kb2_bytes, out_mp4, opts, false, &mut on_frame_tick)
            }
            HwEncoderMode::D3d12 => {
                if opts.codec == VideoCodec::Hevc {
                    bail!("D3D12 hardware encoder currently supports H.264 only; use --hw-encoder mf-hw or auto for HEVC");
                }
                let dev = d3d12_dev
                    .context("--hw-encoder d3d12 requested, but D3D12VideoEncoder device is unavailable")?;
                self.transcode_movie_d3d12(kb2_bytes, out_mp4, opts, dev, &mut on_frame_tick)
            }
            HwEncoderMode::MfHw => {
                self.transcode_movie_mf(kb2_bytes, out_mp4, opts, true, &mut on_frame_tick)
            }
            HwEncoderMode::Force => {
                if opts.codec == VideoCodec::H264
                    && let Some(dev) = d3d12_dev
                {
                    match self.transcode_movie_d3d12(kb2_bytes, out_mp4, opts, dev, &mut on_frame_tick) {
                        Ok(v) => return Ok(v),
                        Err(e) => {
                            eprintln!("[bink_cooker] D3D12 HW fallback -> MF HW: {e}");
                        }
                    }
                }
                self.transcode_movie_mf(kb2_bytes, out_mp4, opts, true, &mut on_frame_tick)
            }
            HwEncoderMode::Auto => {
                if opts.codec == VideoCodec::H264
                    && let Some(dev) = d3d12_dev
                {
                    match self.transcode_movie_d3d12(kb2_bytes, out_mp4, opts, dev, &mut on_frame_tick) {
                        Ok(v) => return Ok(v),
                        Err(e) => {
                            // Short clips (<120f) or below-min-resolution icons intentionally use SW MFT.
                            if !e.to_string().contains("short clip") {
                                eprintln!("[bink_cooker] D3D12 HW fallback -> MF HW/SW: {e}");
                            }
                        }
                    }
                }
                match self.transcode_movie_mf(kb2_bytes, out_mp4, opts, true, &mut on_frame_tick) {
                    Ok(v) => Ok(v),
                    Err(hw_err) => {
                        eprintln!("[bink_cooker] HW Auto fallback -> SW (qvs>=65): {hw_err}");
                        self.transcode_movie_mf(kb2_bytes, out_mp4, opts, false, &mut on_frame_tick)
                    }
                }
            }
        }
    }

    fn transcode_movie_d3d12(
        &self,
        kb2_bytes: &[u8],
        out_mp4: &Path,
        opts: EncodeOpts,
        d3d12_dev: &d3d12_enc::D3d12EncodeDevice,
        on_frame_tick: &mut dyn FnMut(u64),
    ) -> Result<(u32, u32, u32, bool, bool, u32, bool, String)> {
        let kb2_hdr_flags = if kb2_bytes.len() >= 0x28 {
            u32::from_le_bytes(kb2_bytes[0x24..0x28].try_into().unwrap())
        } else {
            0
        };
        let mut flags = BINKFROMMEMORY | BINKNOFRAMEBUFFERS | BINKNOSKIP | BINKNOTHREADEDIO;
        if (kb2_hdr_flags & BINKALPHA) != 0 {
            flags |= BINKALPHA;
        }
        let bink = unsafe { (self.open)(kb2_bytes.as_ptr(), flags) };
        if bink.is_null() {
            bail!("BinkOpen(BINKFROMMEMORY) returned NULL");
        }
        let hdr = unsafe { *bink };
        let total_frames = hdr.frames.max(1);
        if opts.hw_mode == HwEncoderMode::Auto && total_frames < 120 {
            unsafe { (self.close)(bink) };
            bail!("short clip ({total_frames}f < 120f) prefers SW MFT");
        }

        let mut fb = BinkFrameBuffers::default();
        unsafe { (self.get_fb_info)(bink, &mut fb) };

        let n_slots = (fb.total_frames as usize).clamp(1, 3);
        let ya_pitch = (fb.ya_width as usize + 63) & !63;
        let ya_size = ya_pitch * fb.ya_height as usize;
        let uv_pitch = (fb.crcb_width as usize + 63) & !63;
        let uv_size = uv_pitch * fb.crcb_height as usize;

        let has_alpha = fb.frames[0].a_plane.allocate != 0;
        let has_hdr = fb.frames[0].h_plane.allocate != 0;

        let mut owned_bufs: Vec<Vec<u8>> = Vec::with_capacity(n_slots * 5);
        for slot in 0..n_slots {
            let pset = &mut fb.frames[slot];
            let mut alloc_plane = |plane: &mut BinkPlane, pitch: usize, size: usize| {
                if plane.allocate != 0 {
                    let mut v = vec![0u8; size + 64];
                    let ptr = v.as_mut_ptr();
                    let align_off = ptr.align_offset(64);
                    plane.buffer = unsafe { ptr.add(align_off) };
                    plane.buffer_pitch = pitch as u32;
                    owned_bufs.push(v);
                }
            };
            alloc_plane(&mut pset.y_plane, ya_pitch, ya_size);
            alloc_plane(&mut pset.cr_plane, uv_pitch, uv_size);
            alloc_plane(&mut pset.cb_plane, uv_pitch, uv_size);
            alloc_plane(&mut pset.a_plane, ya_pitch, ya_size);
            alloc_plane(&mut pset.h_plane, ya_pitch, ya_size);
        }
        unsafe { (self.reg_fb)(bink, &fb) };

        let enc_w = (hdr.width + 1) & !1;
        let enc_h = (hdr.height + 1) & !1;
        let cw = (enc_w / 2) as usize;
        let ch = (enc_h / 2) as usize;

        let (avg_bps, peak_bps) = derive_target_bitrate(
            enc_w,
            enc_h,
            total_frames,
            hdr.frame_rate,
            hdr.frame_rate_div,
            kb2_bytes.len(),
            opts.bitrate_scale,
            false,
        );

        let tmp_mp4 = out_mp4.with_extension("tmp.mp4");
        let tmp_alpha = out_mp4.with_extension("alpha.tmp.mp4");
        let _ = std::fs::remove_file(&tmp_mp4);
        if has_alpha {
            let _ = std::fs::remove_file(&tmp_alpha);
        }

        let total_work = ((hdr.width.max(16) as u64)
            * (hdr.height.max(16) as u64)
            * (total_frames as u64)
            * if has_alpha { 2 } else { 1 }
            / 1_000_000)
            .max(1);
        let mut emitted_work = 0u64;

        let cqp_override = if opts.use_cqp_mode {
            Some((opts.cqp_i.clamp(10, 42), opts.cqp_p.clamp(10, 42)))
        } else {
            None
        };
        let encode_res: Result<()> = (|| {
            let mut main_enc = d3d12_enc::D3d12Nv12ClipEncoder::create(
                d3d12_dev,
                &tmp_mp4,
                enc_w,
                enc_h,
                hdr.frame_rate,
                hdr.frame_rate_div,
                avg_bps,
                peak_bps,
                false,
                total_frames as usize,
                cqp_override,
            )?;
            let mut alpha_enc = if has_alpha {
                let (a_avg, a_peak) = derive_target_bitrate(
                    enc_w,
                    enc_h,
                    total_frames,
                    hdr.frame_rate,
                    hdr.frame_rate_div,
                    kb2_bytes.len(),
                    opts.bitrate_scale,
                    true,
                );
                let alpha_cqp = cqp_override.map(|(qi, qp)| ((qi + 4).min(42), (qp + 4).min(42)));
                Some(d3d12_enc::D3d12Nv12ClipEncoder::create(
                    d3d12_dev,
                    &tmp_alpha,
                    enc_w,
                    enc_h,
                    hdr.frame_rate,
                    hdr.frame_rate_div,
                    a_avg,
                    a_peak,
                    true,
                    total_frames as usize,
                    alpha_cqp,
                )?)
            } else {
                None
            };

            let enc_wu = enc_w as usize;
            let enc_hu = enc_h as usize;
            let max_y_row = (fb.ya_height as usize).saturating_sub(1);
            let copy_y_w = enc_wu.min(fb.ya_width as usize);
            let max_uv_row = (fb.crcb_height as usize).saturating_sub(1);
            let copy_uv_w = cw.min(fb.crcb_width as usize);

            for fidx in 0..total_frames {
                unsafe { (self.do_frame)(bink) };
                let slot = (fb.frame_num as usize).min(n_slots - 1);
                let pset = &fb.frames[slot];

                let y_pitch = pset.y_plane.buffer_pitch as usize;
                let y_base = pset.y_plane.buffer;
                let cb_pitch = pset.cb_plane.buffer_pitch as usize;
                let cb_base = pset.cb_plane.buffer;
                let cr_pitch = pset.cr_plane.buffer_pitch as usize;
                let cr_base = pset.cr_plane.buffer;

                main_enc.encode_frame_with(|y_dst, y_stride, uv_dst, uv_stride| {
                    for row in 0..enc_hu {
                        let src_row = row.min(max_y_row);
                        let src = unsafe {
                            std::slice::from_raw_parts(y_base.add(src_row * y_pitch), copy_y_w)
                        };
                        let dst = &mut y_dst[row * y_stride..row * y_stride + enc_wu];
                        dst[..copy_y_w].copy_from_slice(src);
                        if copy_y_w < enc_wu && copy_y_w > 0 {
                            dst[copy_y_w..].fill(src[copy_y_w - 1]);
                        }
                    }
                    for row in 0..ch {
                        let src_row = row.min(max_uv_row);
                        let u_src = unsafe {
                            std::slice::from_raw_parts(cb_base.add(src_row * cb_pitch), copy_uv_w)
                        };
                        let v_src = unsafe {
                            std::slice::from_raw_parts(cr_base.add(src_row * cr_pitch), copy_uv_w)
                        };
                        let dst = &mut uv_dst[row * uv_stride..row * uv_stride + enc_wu];
                        for (pair, (&u, &v)) in
                            dst[..copy_uv_w * 2].chunks_exact_mut(2).zip(u_src.iter().zip(v_src.iter()))
                        {
                            pair[0] = u;
                            pair[1] = v;
                        }
                        if copy_uv_w < cw && copy_uv_w > 0 {
                            let lu = u_src[copy_uv_w - 1];
                            let lv = v_src[copy_uv_w - 1];
                            for pair in dst[copy_uv_w * 2..].chunks_exact_mut(2) {
                                pair[0] = lu;
                                pair[1] = lv;
                            }
                        }
                    }
                })?;

                if let Some(ae) = alpha_enc.as_mut() {
                    let a_pitch = pset.a_plane.buffer_pitch as usize;
                    let a_base = pset.a_plane.buffer;
                    ae.encode_frame_with(|y_dst, y_stride, uv_dst, uv_stride| {
                        for row in 0..enc_hu {
                            let src_row = row.min(max_y_row);
                            let src = unsafe {
                                std::slice::from_raw_parts(a_base.add(src_row * a_pitch), copy_y_w)
                            };
                            let dst = &mut y_dst[row * y_stride..row * y_stride + enc_wu];
                            dst[..copy_y_w].copy_from_slice(src);
                            if copy_y_w < enc_wu && copy_y_w > 0 {
                                dst[copy_y_w..].fill(src[copy_y_w - 1]);
                            }
                        }
                        for row in 0..ch {
                            uv_dst[row * uv_stride..row * uv_stride + enc_wu].fill(0x80);
                        }
                    })?;
                }

                if fidx + 1 < total_frames {
                    unsafe { (self.next_frame)(bink) };
                }
                if (fidx + 1) % 512 == 0 {
                    let target_w = total_work * (fidx as u64 + 1) / (total_frames as u64);
                    if target_w > emitted_work {
                        on_frame_tick(target_w - emitted_work);
                        emitted_work = target_w;
                    }
                }
            }

            main_enc.finalize()?;
            if let Some(ae) = alpha_enc {
                ae.finalize()?;
            }
            Ok(())
        })();

        unsafe { (self.close)(bink) };
        drop(owned_bufs);

        if let Err(e) = encode_res {
            let _ = std::fs::remove_file(&tmp_mp4);
            let _ = std::fs::remove_file(&tmp_alpha);
            return Err(e);
        }

        if out_mp4.exists() {
            let _ = std::fs::remove_file(out_mp4);
        }
        std::fs::rename(&tmp_mp4, out_mp4)?;

        if has_alpha {
            let out_a = out_mp4.with_extension("alpha.mp4");
            if out_a.exists() {
                let _ = std::fs::remove_file(&out_a);
            }
            std::fs::rename(&tmp_alpha, &out_a)?;
        }

        Ok((
            hdr.width,
            hdr.height,
            total_frames,
            has_alpha,
            has_hdr,
            avg_bps,
            true,
            d3d12_dev.short_label(),
        ))
    }

    fn transcode_movie_mf(
        &self,
        kb2_bytes: &[u8],
        out_mp4: &Path,
        opts: EncodeOpts,
        try_hw: bool,
        on_frame_tick: &mut dyn FnMut(u64),
    ) -> Result<(u32, u32, u32, bool, bool, u32, bool, String)> {
        let kb2_hdr_flags = if kb2_bytes.len() >= 0x28 {
            u32::from_le_bytes(kb2_bytes[0x24..0x28].try_into().unwrap())
        } else {
            0
        };
        let mut flags = BINKFROMMEMORY | BINKNOFRAMEBUFFERS | BINKNOSKIP | BINKNOTHREADEDIO;
        if (kb2_hdr_flags & BINKALPHA) != 0 {
            flags |= BINKALPHA;
        }
        let bink = unsafe { (self.open)(kb2_bytes.as_ptr(), flags) };
        if bink.is_null() {
            bail!("BinkOpen(BINKFROMMEMORY) returned NULL");
        }
        let hdr = unsafe { *bink };
        let mut fb = BinkFrameBuffers::default();
        unsafe { (self.get_fb_info)(bink, &mut fb) };

        let n_slots = (fb.total_frames as usize).clamp(1, 3);
        let ya_pitch = (fb.ya_width as usize + 63) & !63;
        let ya_size = ya_pitch * fb.ya_height as usize;
        let uv_pitch = (fb.crcb_width as usize + 63) & !63;
        let uv_size = uv_pitch * fb.crcb_height as usize;

        let has_alpha = fb.frames[0].a_plane.allocate != 0;
        let has_hdr = fb.frames[0].h_plane.allocate != 0;

        let mut owned_bufs: Vec<Vec<u8>> = Vec::with_capacity(n_slots * 5);
        for slot in 0..n_slots {
            let pset = &mut fb.frames[slot];
            let mut alloc_plane = |plane: &mut BinkPlane, pitch: usize, size: usize| {
                if plane.allocate != 0 {
                    let mut v = vec![0u8; size + 64];
                    let ptr = v.as_mut_ptr();
                    let align_off = ptr.align_offset(64);
                    plane.buffer = unsafe { ptr.add(align_off) };
                    plane.buffer_pitch = pitch as u32;
                    owned_bufs.push(v);
                }
            };
            alloc_plane(&mut pset.y_plane, ya_pitch, ya_size);
            alloc_plane(&mut pset.cr_plane, uv_pitch, uv_size);
            alloc_plane(&mut pset.cb_plane, uv_pitch, uv_size);
            alloc_plane(&mut pset.a_plane, ya_pitch, ya_size);
            alloc_plane(&mut pset.h_plane, ya_pitch, ya_size);
        }
        unsafe { (self.reg_fb)(bink, &fb) };

        // Ensure even dimensions for yuv420p H.264
        let enc_w = (hdr.width + 1) & !1;
        let enc_h = (hdr.height + 1) & !1;
        let total_frames = hdr.frames.max(1);
        let cw = (enc_w / 2) as usize;
        let ch = (enc_h / 2) as usize;
        let y_bytes = (enc_w as usize) * (enc_h as usize);
        let uv_bytes = cw * ch;

        let (avg_bps, peak_bps) = derive_target_bitrate(
            enc_w,
            enc_h,
            total_frames,
            hdr.frame_rate,
            hdr.frame_rate_div,
            kb2_bytes.len(),
            opts.bitrate_scale,
            false,
        );

        let tmp_mp4 = out_mp4.with_extension("tmp.mp4");
        let tmp_alpha = out_mp4.with_extension("alpha.tmp.mp4");
        let _ = std::fs::remove_file(&tmp_mp4);
        if has_alpha {
            let _ = std::fs::remove_file(&tmp_alpha);
        }

        // For very short (<120f) clips in Auto mode, SW MFT avoids VBR ramp-up dip while taking <0.3s
        let (use_hw, eff_opts) = resolve_clip_encode_opts(opts, try_hw, total_frames);

        let encode_res: Result<(bool, String)> = (|| {
            let mut main_writer = MfH264Writer::create(
                &tmp_mp4,
                enc_w,
                enc_h,
                hdr.frame_rate,
                hdr.frame_rate_div,
                avg_bps,
                peak_bps,
                eff_opts,
                false,
                use_hw,
            )?;
            let main_used_hw = main_writer.is_hw;
            let main_mft_name = main_writer.mft_name.clone();
            if use_hw && !main_used_hw {
                drop(main_writer);
                let _ = std::fs::remove_file(&tmp_mp4);
                if eff_opts.hw_mode == HwEncoderMode::Force {
                    bail!("--hw-encoder force requested, but MF selected SW MFT '{}'", main_mft_name);
                }
                // Auto mode silently instantiated a SW MFT with HW qvs (e.g. 50):
                // abort before writing frames so Auto retries on pure SW IYUV path with qvs >= 65.
                bail!(
                    "MF silently selected SW MFT '{}' during HW attempt (qvs={}); retrying on SW path with qvs>=65",
                    main_mft_name,
                    eff_opts.quality_vs_speed
                );
            }

            let mut alpha_writer = if has_alpha {
                let (a_avg, a_peak) = derive_target_bitrate(
                    enc_w,
                    enc_h,
                    total_frames,
                    hdr.frame_rate,
                    hdr.frame_rate_div,
                    kb2_bytes.len(),
                    eff_opts.bitrate_scale,
                    true,
                );
                let aw = MfH264Writer::create(
                    &tmp_alpha,
                    enc_w,
                    enc_h,
                    hdr.frame_rate,
                    hdr.frame_rate_div,
                    a_avg,
                    a_peak,
                    eff_opts,
                    true,
                    use_hw,
                )?;
                if use_hw && !aw.is_hw {
                    let am = aw.mft_name.clone();
                    drop(aw);
                    drop(main_writer);
                    let _ = std::fs::remove_file(&tmp_alpha);
                    let _ = std::fs::remove_file(&tmp_mp4);
                    if eff_opts.hw_mode == HwEncoderMode::Force {
                        bail!("--hw-encoder force requested, but alpha stream selected SW MFT '{}'", am);
                    }
                    bail!(
                        "MF silently selected SW MFT '{}' for alpha stream during HW attempt (qvs={}); retrying on SW path with qvs>=65",
                        am,
                        eff_opts.quality_vs_speed
                    );
                }
                Some(aw)
            } else {
                None
            };

            let enc_wu = enc_w as usize;
            let enc_hu = enc_h as usize;
            let max_y_row = (fb.ya_height as usize).saturating_sub(1);
            let copy_y_w = enc_wu.min(fb.ya_width as usize);
            let max_uv_row = (fb.crcb_height as usize).saturating_sub(1);
            let copy_uv_w = cw.min(fb.crcb_width as usize);
            let main_nv12 = main_writer.use_nv12;

            for fidx in 0..total_frames {
                unsafe { (self.do_frame)(bink) };
                let slot = (fb.frame_num as usize).min(n_slots - 1);
                let pset = &fb.frames[slot];

                let y_pitch = pset.y_plane.buffer_pitch as usize;
                let y_base = pset.y_plane.buffer;
                let cb_pitch = pset.cb_plane.buffer_pitch as usize;
                let cb_base = pset.cb_plane.buffer;
                let cr_pitch = pset.cr_plane.buffer_pitch as usize;
                let cr_base = pset.cr_plane.buffer;

                main_writer.write_frame_with(|dst_frame| {
                    // Pack Y plane (enc_w x enc_h)
                    for row in 0..enc_hu {
                        let src_row = row.min(max_y_row);
                        let src = unsafe {
                            std::slice::from_raw_parts(y_base.add(src_row * y_pitch), copy_y_w)
                        };
                        let dst = &mut dst_frame[row * enc_wu..(row + 1) * enc_wu];
                        dst[..copy_y_w].copy_from_slice(src);
                        if copy_y_w < enc_wu && copy_y_w > 0 {
                            let last = dst[copy_y_w - 1];
                            dst[copy_y_w..].fill(last);
                        }
                    }

                    if main_nv12 {
                        // Interleaved NV12 UV plane: [U0, V0, U1, V1, ...] (enc_w bytes/row, ch rows)
                        let uv_off = y_bytes;
                        for row in 0..ch {
                            let src_row = row.min(max_uv_row);
                            let u_src = unsafe {
                                std::slice::from_raw_parts(cb_base.add(src_row * cb_pitch), copy_uv_w)
                            };
                            let v_src = unsafe {
                                std::slice::from_raw_parts(cr_base.add(src_row * cr_pitch), copy_uv_w)
                            };
                            let dst = &mut dst_frame[uv_off + row * enc_wu..uv_off + (row + 1) * enc_wu];
                            for x in 0..copy_uv_w {
                                dst[x * 2] = u_src[x];
                                dst[x * 2 + 1] = v_src[x];
                            }
                            if copy_uv_w < cw && copy_uv_w > 0 {
                                let lu = u_src[copy_uv_w - 1];
                                let lv = v_src[copy_uv_w - 1];
                                for x in copy_uv_w..cw {
                                    dst[x * 2] = lu;
                                    dst[x * 2 + 1] = lv;
                                }
                            }
                        }
                    } else {
                        // Planar IYUV: U plane then V plane
                        let u_off = y_bytes;
                        for row in 0..ch {
                            let src_row = row.min(max_uv_row);
                            let src = unsafe {
                                std::slice::from_raw_parts(cb_base.add(src_row * cb_pitch), copy_uv_w)
                            };
                            let dst = &mut dst_frame[u_off + row * cw..u_off + (row + 1) * cw];
                            dst[..copy_uv_w].copy_from_slice(src);
                            if copy_uv_w < cw && copy_uv_w > 0 {
                                let last = dst[copy_uv_w - 1];
                                dst[copy_uv_w..].fill(last);
                            }
                        }
                        let v_off = y_bytes + uv_bytes;
                        for row in 0..ch {
                            let src_row = row.min(max_uv_row);
                            let src = unsafe {
                                std::slice::from_raw_parts(cr_base.add(src_row * cr_pitch), copy_uv_w)
                            };
                            let dst = &mut dst_frame[v_off + row * cw..v_off + (row + 1) * cw];
                            dst[..copy_uv_w].copy_from_slice(src);
                            if copy_uv_w < cw && copy_uv_w > 0 {
                                let last = dst[copy_uv_w - 1];
                                dst[copy_uv_w..].fill(last);
                            }
                        }
                    }
                })?;

                if let Some(aw) = alpha_writer.as_mut() {
                    let a_pitch = pset.a_plane.buffer_pitch as usize;
                    let a_base = pset.a_plane.buffer;
                    aw.write_frame_with(|dst_frame| {
                        for row in 0..enc_hu {
                            let src_row = row.min(max_y_row);
                            let src = unsafe {
                                std::slice::from_raw_parts(a_base.add(src_row * a_pitch), copy_y_w)
                            };
                            let dst = &mut dst_frame[row * enc_wu..(row + 1) * enc_wu];
                            dst[..copy_y_w].copy_from_slice(src);
                            if copy_y_w < enc_wu && copy_y_w > 0 {
                                let last = dst[copy_y_w - 1];
                                dst[copy_y_w..].fill(last);
                            }
                        }
                        // Both IYUV and NV12 neutral chroma is 0x80 across the remaining y_bytes/2 bytes
                        dst_frame[y_bytes..].fill(0x80);
                    })?;
                }

                if fidx + 1 < total_frames {
                    unsafe { (self.next_frame)(bink) };
                }
                if (fidx + 1) % 512 == 0 {
                    let total_work = ((hdr.width.max(16) as u64)
                        * (hdr.height.max(16) as u64)
                        * (total_frames as u64)
                        * if has_alpha { 2 } else { 1 }
                        / 1_000_000)
                        .max(1);
                    let prev_w = total_work * ((fidx + 1).saturating_sub(512) as u64) / (total_frames as u64);
                    let cur_w = total_work * (fidx as u64 + 1) / (total_frames as u64);
                    if cur_w > prev_w {
                        on_frame_tick(cur_w - prev_w);
                    }
                }
            }

            main_writer.finalize()?;
            if let Some(aw) = alpha_writer {
                aw.finalize()?;
            }
            Ok((main_used_hw, main_mft_name))
        })();

        unsafe { (self.close)(bink) };
        drop(owned_bufs);

        let (used_hw, mft_name) = match encode_res {
            Ok(v) => v,
            Err(e) => {
                let _ = std::fs::remove_file(&tmp_mp4);
                let _ = std::fs::remove_file(&tmp_alpha);
                return Err(e);
            }
        };

        if out_mp4.exists() {
            let _ = std::fs::remove_file(out_mp4);
        }
        std::fs::rename(&tmp_mp4, out_mp4)?;

        if has_alpha {
            let out_a = out_mp4.with_extension("alpha.mp4");
            if out_a.exists() {
                let _ = std::fs::remove_file(&out_a);
            }
            std::fs::rename(&tmp_alpha, &out_a)?;
        }

        Ok((hdr.width, hdr.height, total_frames, has_alpha, has_hdr, avg_bps, used_hw, mft_name))
    }

    /// Decodes sampled raw IYUV frames from a KB2 stream for objective PSNR verification.
    fn decode_sampled_iyuv(
        &self,
        kb2_bytes: &[u8],
        sample_step: u32,
    ) -> Result<(u32, u32, Vec<(u32, Vec<u8>)>)> {
        let kb2_hdr_flags = if kb2_bytes.len() >= 0x28 {
            u32::from_le_bytes(kb2_bytes[0x24..0x28].try_into().unwrap())
        } else {
            0
        };
        let mut flags = BINKFROMMEMORY | BINKNOFRAMEBUFFERS | BINKNOSKIP | BINKNOTHREADEDIO;
        if (kb2_hdr_flags & BINKALPHA) != 0 {
            flags |= BINKALPHA;
        }
        let bink = unsafe { (self.open)(kb2_bytes.as_ptr(), flags) };
        if bink.is_null() {
            bail!("BinkOpen(BINKFROMMEMORY) returned NULL");
        }
        let hdr = unsafe { *bink };
        let mut fb = BinkFrameBuffers::default();
        unsafe { (self.get_fb_info)(bink, &mut fb) };

        let n_slots = (fb.total_frames as usize).clamp(1, 3);
        let ya_pitch = (fb.ya_width as usize + 63) & !63;
        let ya_size = ya_pitch * fb.ya_height as usize;
        let uv_pitch = (fb.crcb_width as usize + 63) & !63;
        let uv_size = uv_pitch * fb.crcb_height as usize;

        let mut owned_bufs: Vec<Vec<u8>> = Vec::with_capacity(n_slots * 5);
        for slot in 0..n_slots {
            let pset = &mut fb.frames[slot];
            let mut alloc_plane = |plane: &mut BinkPlane, pitch: usize, size: usize| {
                if plane.allocate != 0 {
                    let mut v = vec![0u8; size + 64];
                    let ptr = v.as_mut_ptr();
                    let align_off = ptr.align_offset(64);
                    plane.buffer = unsafe { ptr.add(align_off) };
                    plane.buffer_pitch = pitch as u32;
                    owned_bufs.push(v);
                }
            };
            alloc_plane(&mut pset.y_plane, ya_pitch, ya_size);
            alloc_plane(&mut pset.cr_plane, uv_pitch, uv_size);
            alloc_plane(&mut pset.cb_plane, uv_pitch, uv_size);
            alloc_plane(&mut pset.a_plane, ya_pitch, ya_size);
            alloc_plane(&mut pset.h_plane, ya_pitch, ya_size);
        }
        unsafe { (self.reg_fb)(bink, &fb) };

        let enc_w = (hdr.width + 1) & !1;
        let enc_h = (hdr.height + 1) & !1;
        let total_frames = hdr.frames.max(1);
        let cw = (enc_w / 2) as usize;
        let ch = (enc_h / 2) as usize;
        let y_bytes = (enc_w as usize) * (enc_h as usize);
        let uv_bytes = cw * ch;
        let step = sample_step.max(1);
        let mut out = Vec::new();

        for fidx in 0..total_frames {
            unsafe { (self.do_frame)(bink) };
            if fidx % step == 0 {
                let slot = (fb.frame_num as usize).min(n_slots - 1);
                let pset = &fb.frames[slot];
                let mut buf = vec![0u8; y_bytes + 2 * uv_bytes];
                let max_y_row = (fb.ya_height as usize).saturating_sub(1);
                let copy_y_w = (enc_w as usize).min(fb.ya_width as usize);
                for row in 0..enc_h as usize {
                    let src_row = row.min(max_y_row);
                    let src = unsafe {
                        std::slice::from_raw_parts(
                            pset.y_plane.buffer.add(src_row * pset.y_plane.buffer_pitch as usize),
                            copy_y_w,
                        )
                    };
                    let dst = &mut buf[row * enc_w as usize..(row + 1) * enc_w as usize];
                    dst[..copy_y_w].copy_from_slice(src);
                    if copy_y_w < dst.len() && copy_y_w > 0 {
                        let last = dst[copy_y_w - 1];
                        dst[copy_y_w..].fill(last);
                    }
                }
                let max_uv_row = (fb.crcb_height as usize).saturating_sub(1);
                let copy_uv_w = cw.min(fb.crcb_width as usize);
                for row in 0..ch {
                    let src_row = row.min(max_uv_row);
                    let u_src = unsafe {
                        std::slice::from_raw_parts(
                            pset.cb_plane.buffer.add(src_row * pset.cb_plane.buffer_pitch as usize),
                            copy_uv_w,
                        )
                    };
                    let v_src = unsafe {
                        std::slice::from_raw_parts(
                            pset.cr_plane.buffer.add(src_row * pset.cr_plane.buffer_pitch as usize),
                            copy_uv_w,
                        )
                    };
                    let u_dst = &mut buf[y_bytes + row * cw..y_bytes + (row + 1) * cw];
                    u_dst[..copy_uv_w].copy_from_slice(u_src);
                    if copy_uv_w < cw && copy_uv_w > 0 {
                        let last = u_dst[copy_uv_w - 1];
                        u_dst[copy_uv_w..].fill(last);
                    }
                    let v_dst =
                        &mut buf[y_bytes + uv_bytes + row * cw..y_bytes + uv_bytes + (row + 1) * cw];
                    v_dst[..copy_uv_w].copy_from_slice(v_src);
                    if copy_uv_w < cw && copy_uv_w > 0 {
                        let last = v_dst[copy_uv_w - 1];
                        v_dst[copy_uv_w..].fill(last);
                    }
                }
                out.push((fidx, buf));
            }
            if fidx + 1 < total_frames {
                unsafe { (self.next_frame)(bink) };
            }
        }
        unsafe { (self.close)(bink) };
        drop(owned_bufs);
        Ok((enc_w, enc_h, out))
    }
}

/// Decodes frames from an MP4 via Windows Media Foundation (`IMFSourceReader`, `MFVideoFormat_IYUV`),
/// matching `pc_bink.rs` runtime playback identically.
fn decode_mp4_iyuv_frames(
    mp4: &Path,
    wanted_indices: &[u32],
    fps_num: u32,
    fps_den: u32,
) -> Result<(u32, u32, Vec<(u32, Vec<u8>)>)> {
    unsafe {
        let wide = HSTRING::from(mp4.as_os_str());
        let reader = MFCreateSourceReaderFromURL(&wide, None)
            .map_err(|e| anyhow::anyhow!("MFCreateSourceReaderFromURL({}): {e:?}", mp4.display()))?;
        let mt = MFCreateMediaType()?;
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_IYUV)?;
        reader.SetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, None, &mt)?;

        let read_dims = |r: &IMFSourceReader| -> Result<(u32, u32, usize)> {
            let cur = r.GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32)?;
            let packed = cur.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
            let coded_w = (packed >> 32) as u32;
            let coded_h = (packed & 0xFFFF_FFFF) as u32;
            let stride = cur
                .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                .map(|v| (v as i32).unsigned_abs())
                .unwrap_or(coded_w)
                .max(coded_w) as usize;
            Ok((coded_w, coded_h, stride))
        };

        let (vis_w, vis_h, mut stride) = read_dims(&reader)?;
        let mut coded_h = vis_h as usize;
        let fps = if fps_num > 0 && fps_den > 0 {
            (fps_num as f64) / (fps_den as f64)
        } else {
            30.0
        };
        let want_set: rustc_hash::FxHashSet<u32> = wanted_indices.iter().copied().collect();
        let max_want = wanted_indices.iter().copied().max().unwrap_or(0);
        let mut out: FxHashMap<u32, Vec<u8>> = FxHashMap::default();
        let mut first_ts: Option<i64> = None;

        loop {
            let mut actual_stream = 0u32;
            let mut flags = 0u32;
            let mut ts = 0i64;
            let mut sample_opt: Option<IMFSample> = None;
            reader.ReadSample(
                MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                0,
                Some(&mut actual_stream),
                Some(&mut flags),
                Some(&mut ts),
                Some(&mut sample_opt),
            )?;
            if (flags & (MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32)) != 0 {
                let (_cw, ch_new, s_new) = read_dims(&reader)?;
                coded_h = (ch_new as usize).max(vis_h as usize);
                stride = s_new.max(vis_w as usize);
            }
            if (flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)) != 0 {
                break;
            }
            let Some(sample) = sample_opt else {
                continue;
            };
            // Skip pre-roll frames before PTS 0 (from MP4 elst edit lists)
            if ts < 0 {
                continue;
            }
            let base = *first_ts.get_or_insert(ts);
            let fidx = (((ts - base).max(0) as f64) * fps / 10_000_000.0).round() as u32;
            if fidx > max_want + 2 {
                break;
            }
            if want_set.contains(&fidx) && !out.contains_key(&fidx) {
                let buf = sample.ConvertToContiguousBuffer()?;
                let mut ptr: *mut u8 = std::ptr::null_mut();
                let mut cur_len = 0u32;
                buf.Lock(&mut ptr, None, Some(&mut cur_len))?;

                let cw = (vis_w / 2) as usize;
                let ch = (vis_h / 2) as usize;
                let inferred_h = if stride > 0 {
                    let hc = (cur_len as usize * 2) / (stride * 3);
                    if hc >= vis_h as usize && hc <= vis_h as usize + 32 {
                        hc
                    } else {
                        coded_h
                    }
                } else {
                    coded_h
                };
                let y_plane_bytes = stride * inferred_h;
                let uv_stride = stride / 2;
                let uv_plane_bytes = uv_stride * (inferred_h / 2);

                let mut tight = vec![0u8; (vis_w as usize) * (vis_h as usize) * 3 / 2];
                for row in 0..vis_h as usize {
                    let s = std::slice::from_raw_parts(ptr.add(row * stride), vis_w as usize);
                    tight[row * vis_w as usize..(row + 1) * vis_w as usize].copy_from_slice(s);
                }
                let y_tight = (vis_w as usize) * (vis_h as usize);
                for row in 0..ch {
                    let u_s = std::slice::from_raw_parts(
                        ptr.add(y_plane_bytes + row * uv_stride),
                        cw,
                    );
                    let v_s = std::slice::from_raw_parts(
                        ptr.add(y_plane_bytes + uv_plane_bytes + row * uv_stride),
                        cw,
                    );
                    tight[y_tight + row * cw..y_tight + (row + 1) * cw].copy_from_slice(u_s);
                    tight[y_tight + cw * ch + row * cw..y_tight + cw * ch + (row + 1) * cw]
                        .copy_from_slice(v_s);
                }
                buf.Unlock()?;
                out.insert(fidx, tight);
                if out.len() == want_set.len() {
                    break;
                }
            }
        }
        let mut ordered = Vec::with_capacity(wanted_indices.len());
        for &idx in wanted_indices {
            if let Some(buf) = out.remove(&idx) {
                ordered.push((idx, buf));
            }
        }
        Ok((vis_w, vis_h, ordered))
    }
}

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if (crc & 1) != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn write_png_chunk(w: &mut impl Write, tag: &[u8; 4], payload: &[u8]) -> Result<()> {
    w.write_all(&(payload.len() as u32).to_be_bytes())?;
    w.write_all(tag)?;
    w.write_all(payload)?;
    let mut crc_buf = Vec::with_capacity(4 + payload.len());
    crc_buf.extend_from_slice(tag);
    crc_buf.extend_from_slice(payload);
    w.write_all(&crc32_ieee(&crc_buf).to_be_bytes())?;
    Ok(())
}

/// Minimal dependency-free RGB PNG writer using `rpf9::zlib_compress`.
fn write_rgb_png(path: &Path, w: u32, h: u32, rgb: &[u8]) -> Result<()> {
    let mut raw = Vec::with_capacity((w as usize * 3 + 1) * h as usize);
    for row in 0..h as usize {
        raw.push(0); // filter type None
        let off = row * (w as usize) * 3;
        raw.extend_from_slice(&rgb[off..off + (w as usize) * 3]);
    }
    let idat = rpf9::zlib_compress(&raw, 6)?;
    let mut f = BufWriter::new(File::create(path)?);
    f.write_all(b"\x89PNG\r\n\x1a\n")?;
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]); // 8-bit RGB
    write_png_chunk(&mut f, b"IHDR", &ihdr)?;
    write_png_chunk(&mut f, b"IDAT", &idat)?;
    write_png_chunk(&mut f, b"IEND", &[])?;
    f.flush()?;
    Ok(())
}

fn iyuv_to_rgb_bt709(w: u32, h: u32, iyuv: &[u8]) -> Vec<u8> {
    let wu = w as usize;
    let hu = h as usize;
    let cw = wu / 2;
    let ch = hu / 2;
    let u_off = wu * hu;
    let v_off = u_off + cw * ch;
    let mut rgb = vec![0u8; wu * hu * 3];
    for y in 0..hu {
        for x in 0..wu {
            let yv = (iyuv[y * wu + x] as f32 - 16.0) * 1.164383;
            let uv = iyuv[u_off + (y / 2) * cw + (x / 2)] as f32 - 128.0;
            let vv = iyuv[v_off + (y / 2) * cw + (x / 2)] as f32 - 128.0;
            let r = (yv + 1.792741 * vv).clamp(0.0, 255.0) as u8;
            let g = (yv - 0.213249 * uv - 0.532909 * vv).clamp(0.0, 255.0) as u8;
            let b = (yv + 2.112402 * uv).clamp(0.0, 255.0) as u8;
            let o = (y * wu + x) * 3;
            rgb[o] = r;
            rgb[o + 1] = g;
            rgb[o + 2] = b;
        }
    }
    rgb
}

fn compute_psnr_y_uv(w: u32, h: u32, orig: &[u8], test: &[u8]) -> (f64, f64) {
    let y_len = (w as usize) * (h as usize);
    let mut y_sse = 0.0f64;
    for i in 0..y_len {
        let d = (orig[i] as f64) - (test[i] as f64);
        y_sse += d * d;
    }
    let uv_len = orig.len().saturating_sub(y_len);
    let mut uv_sse = 0.0f64;
    for i in y_len..y_len + uv_len {
        let d = (orig[i] as f64) - (test[i] as f64);
        uv_sse += d * d;
    }
    let psnr = |sse: f64, n: usize| -> f64 {
        let mse = sse / (n.max(1) as f64);
        if mse <= 1e-12 {
            99.0
        } else {
            10.0 * ((255.0 * 255.0) / mse).log10()
        }
    };
    (psnr(y_sse, y_len), psnr(uv_sse, uv_len))
}

/// Standard 8x8 block luminance SSIM (Wang et al. 2004, C1=(0.01*255)^2, C2=(0.03*255)^2).
fn compute_ssim_y(w: u32, h: u32, orig: &[u8], test: &[u8]) -> f64 {
    let wu = w as usize;
    let hu = h as usize;
    let bx = wu / 8;
    let by = hu / 8;
    if bx == 0 || by == 0 {
        return 1.0;
    }
    const C1: f64 = 6.5025;
    const C2: f64 = 58.5225;
    let mut ssim_sum = 0.0f64;
    let mut blocks = 0usize;
    for gy in 0..by {
        let y0 = gy * 8;
        for gx in 0..bx {
            let x0 = gx * 8;
            let mut sx = 0.0f64;
            let mut sy = 0.0f64;
            let mut sx2 = 0.0f64;
            let mut sy2 = 0.0f64;
            let mut sxy = 0.0f64;
            for dy in 0..8 {
                let row = (y0 + dy) * wu + x0;
                for dx in 0..8 {
                    let a = orig[row + dx] as f64;
                    let b = test[row + dx] as f64;
                    sx += a;
                    sy += b;
                    sx2 += a * a;
                    sy2 += b * b;
                    sxy += a * b;
                }
            }
            let mu_x = sx / 64.0;
            let mu_y = sy / 64.0;
            let var_x = (sx2 / 64.0 - mu_x * mu_x).max(0.0);
            let var_y = (sy2 / 64.0 - mu_y * mu_y).max(0.0);
            let cov_xy = sxy / 64.0 - mu_x * mu_y;
            let num = (2.0 * mu_x * mu_y + C1) * (2.0 * cov_xy + C2);
            let den = (mu_x * mu_x + mu_y * mu_y + C1) * (var_x + var_y + C2);
            ssim_sum += num / den;
            blocks += 1;
        }
    }
    ssim_sum / (blocks.max(1) as f64)
}

/// Writes binary `index.bin` (`G6MV` magic) mapping sorted 16-byte BLAKE3 fingerprints -> metadata.
fn write_index(out_dir: &Path, entries: &[MovieEntry]) -> Result<()> {
    // Magic "G6MV", version=1u32, count=u32, reserved=u32
    // Each record (40 bytes): fp16[16], width(u32), height(u32), frames(u32), fps_num(u32), fps_den(u32), flags(u32)
    let mut unique: FxHashMap<[u8; 16], &MovieEntry> = FxHashMap::default();
    for e in entries {
        if out_dir.join(format!("{}.mp4", e.fp_hex())).exists() {
            unique.entry(e.fp16).or_insert(e);
        }
    }
    let mut rows: Vec<&MovieEntry> = unique.into_values().collect();
    rows.sort_by_key(|e| e.fp16);

    let idx_path = out_dir.join("index.bin");
    let tmp_idx = out_dir.join("index.bin.tmp");
    let mut w = BufWriter::new(File::create(&tmp_idx)?);
    w.write_all(b"G6MV")?;
    w.write_all(&1u32.to_le_bytes())?;
    w.write_all(&(rows.len() as u32).to_le_bytes())?;
    w.write_all(&0u32.to_le_bytes())?;
    for e in &rows {
        w.write_all(&e.fp16)?;
        w.write_all(&e.width.to_le_bytes())?;
        w.write_all(&e.height.to_le_bytes())?;
        w.write_all(&e.frames.to_le_bytes())?;
        w.write_all(&e.fps_num.to_le_bytes())?;
        w.write_all(&e.fps_den.to_le_bytes())?;
        w.write_all(&e.flags.to_le_bytes())?;
    }
    w.flush()?;
    drop(w);
    if idx_path.exists() {
        let _ = std::fs::remove_file(&idx_path);
    }
    std::fs::rename(&tmp_idx, &idx_path)?;
    println!(
        "Wrote {} ({} cooked PC MP4 movies indexed)",
        idx_path.display(),
        rows.len()
    );
    Ok(())
}

fn is_movie_already_cooked(out_dir: &Path, e: &MovieEntry) -> bool {
    let out_mp4 = out_dir.join(format!("{}.mp4", e.fp_hex()));
    let main_ok = out_mp4.exists() && std::fs::metadata(&out_mp4).map_or(false, |m| m.len() > 256);
    if !main_ok {
        return false;
    }
    if e.has_alpha() {
        let out_a = out_mp4.with_extension("alpha.mp4");
        return out_a.exists() && std::fs::metadata(&out_a).map_or(false, |m| m.len() > 256);
    }
    true
}

fn parse_indices(list: &str) -> Result<Vec<usize>> {
    list.split(',')
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.trim().parse::<usize>().context("parsing --indices"))
        .collect()
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.cmd {
        Cmd::Inspect { show } => {
            let t0 = Instant::now();
            let (entries, stats, src_desc) =
                scan_movie_sources(&cli.exe, &cli.movies_rpf, cli.scan_dir.as_deref())?;
            let mut magic_counts: FxHashMap<[u8; 4], usize> = FxHashMap::default();
            let mut total_bytes = 0u64;
            let mut total_frames = 0u64;
            let mut alpha_cnt = 0usize;
            let mut hdr_cnt = 0usize;
            let mut audio_cnt = 0usize;
            let mut unique_fps: FxHashMap<[u8; 16], usize> = FxHashMap::default();

            for e in &entries {
                *magic_counts.entry(e.magic).or_default() += 1;
                *unique_fps.entry(e.fp16).or_default() += 1;
                total_bytes += e.len;
                total_frames += e.frames as u64;
                if e.has_alpha() {
                    alpha_cnt += 1;
                }
                if e.has_hdr() {
                    hdr_cnt += 1;
                }
                if e.audio_tracks > 0 {
                    audio_cnt += 1;
                }
            }

            println!(
                "Scanned {} in {:.2}s (top_rpfs={}, nested_rpfs={}, enc_skip={}, comp_skip={}, trunc_warn={}): {} KB2/BIK entries ({} unique fp16), {:.2} GB, {} total frames | alpha={}, hdr={}, with_audio={}",
                src_desc,
                t0.elapsed().as_secs_f64(),
                stats.top_rpfs,
                stats.nested_rpfs,
                stats.encrypted_skipped,
                stats.compressed_skipped,
                stats.truncated_warn,
                entries.len(),
                unique_fps.len(),
                total_bytes as f64 / 1e9,
                total_frames,
                alpha_cnt,
                hdr_cnt,
                audio_cnt,
            );
            for (src, cnt) in &stats.by_source {
                println!("  source {:52}: {} entries", src, cnt);
            }
            for (m, c) in &magic_counts {
                println!(
                    "  magic {:?} ({:02x?}): {} entries",
                    String::from_utf8_lossy(m),
                    m,
                    c
                );
            }
            if show > 0 {
                println!("\nFirst {} entries:", show.min(entries.len()));
                println!("  Idx | Magic |      Size |    Res    | Frames |   FPS   | Audio | Flags      | FP16                             | Source");
                for e in entries.iter().take(show) {
                    let fps = if e.fps_den > 0 {
                        e.fps_num as f64 / e.fps_den as f64
                    } else {
                        0.0
                    };
                    println!(
                        "  {:3} | {:5} | {:7.2}MB | {:4}x{:<4} | {:6} | {:7.2} | {:5} | {:#010x} | {} | {}",
                        e.idx,
                        String::from_utf8_lossy(&e.magic),
                        e.len as f64 / (1024.0 * 1024.0),
                        e.width,
                        e.height,
                        e.frames,
                        fps,
                        e.audio_tracks,
                        e.flags,
                        e.fp_hex(),
                        e.source_label,
                    );
                }
            }
        }
        Cmd::ProbeHw { d3d12_debug } => {
            match d3d12_enc::D3d12EncodeDevice::create(d3d12_debug) {
                Ok(dev) => {
                    let probe_path = std::env::temp_dir().join("bink_probe_hw_test.mp4");
                    let enc_res = d3d12_enc::D3d12Nv12ClipEncoder::create(
                        &dev, &probe_path, 1920, 1080, 30, 1, 5_000_000, 7_500_000, false, 1, None,
                    );
                    let _ = std::fs::remove_file(&probe_path);
                    let (n_msgs, n_errs) = dev.drain_debug_messages();
                    match enc_res {
                        Ok(enc) => {
                            drop(enc);
                            println!(
                                "D3D12Core: {}\n@@BINK_HW ok=1|backend={}|adapter={}|vendor=0x{:04x}|cabac={}|dbg_msgs={}|dbg_errs={}",
                                dev.d3d12_core_path,
                                dev.short_label(),
                                dev.adapter_name,
                                dev.vendor_id,
                                dev.cabac as u8,
                                n_msgs,
                                n_errs
                            );
                        }
                        Err(e) => {
                            println!(
                                "D3D12Core: {}\n@@BINK_HW ok=0|backend=none|adapter={}|vendor=0x{:04x}|err={}",
                                dev.d3d12_core_path, dev.adapter_name, dev.vendor_id, e
                            );
                        }
                    }
                }
                Err(e) => {
                    println!("@@BINK_HW ok=0|backend=none|err={e}");
                }
            }
        }
        Cmd::CookAudio {
            out_dir,
            tmp_dir,
            workers,
            force,
            indices,
            manifest_file,
            worker_mode,
            stdin_queue,
        } => {
            let cooker_dll = if worker_mode {
                tmp_dir.join("Bink2Cooker.dll")
            } else {
                prepare_offline_bink_dll(&cli.bink_dll, &tmp_dir)?
            };
            let entries = if let Some(ref mf) = manifest_file {
                read_scan_manifest(mf)?
            } else {
                let (e, _stats, _src_desc) =
                    scan_movie_sources(&cli.exe, &cli.movies_rpf, cli.scan_dir.as_deref())?;
                e
            };
            if worker_mode && stdin_queue {
                audio::run_audio_worker_stdin(&entries, &cooker_dll, &out_dir)?;
            } else {
                let selected = match indices {
                    Some(ref list) => parse_indices(list)?,
                    None => (0..entries.len()).collect(),
                };
                audio::cook_audio(
                    &entries,
                    &selected,
                    &cli.exe,
                    &cli.movies_rpf,
                    &cli.bink_dll,
                    &cooker_dll,
                    &out_dir,
                    &tmp_dir,
                    workers,
                    force,
                )?;
            }
        }
        Cmd::Cook {
            out_dir,
            tmp_dir,
            start,
            limit,
            workers,
            codec,
            rc_mode,
            quality,
            cqp_i,
            cqp_p,
            quality_vs_speed,
            bitrate_scale,
            force,
            indices,
            hw_encoder,
            hw_workers,
            hw_quality_vs_speed,
            hw_bitrate_scale,
            sw_start_flag,
            mft_threads,
            disable_throttling,
            d3d12_debug,
            sw_below_normal,
            manifest_file,
            worker_mode,
            stdin_queue,
            worker_stride,
        } => {
            std::fs::create_dir_all(&out_dir)?;
            let cooker_dll = if worker_mode {
                tmp_dir.join("Bink2Cooker.dll")
            } else {
                prepare_offline_bink_dll(&cli.bink_dll, &tmp_dir)?
            };
            let entries = if let Some(ref mf) = manifest_file {
                read_scan_manifest(mf)?
            } else {
                let (e, _stats, _src_desc) =
                    scan_movie_sources(&cli.exe, &cli.movies_rpf, cli.scan_dir.as_deref())?;
                e
            };

            let selected: Vec<usize> = if stdin_queue {
                Vec::new()
            } else if let Some(ref list) = indices {
                parse_indices(list)?
            } else {
                let end = if limit > 0 {
                    (start + limit).min(entries.len())
                } else {
                    entries.len()
                };
                (start..end).collect()
            };

            if !worker_mode {
                audio::cook_audio(
                    &entries,
                    &selected,
                    &cli.exe,
                    &cli.movies_rpf,
                    &cli.bink_dll,
                    &cooker_dll,
                    &out_dir.join("audio"),
                    &tmp_dir,
                    workers,
                    force,
                )?;
            }

            // Deduplicate by fp16 in parent so two workers never race on the same output MP4!
            let (mut dedup_selected, skipped_cooked, skipped_work, pending_work) = if worker_mode {
                (selected, 0usize, 0u64, 0u64)
            } else {
                let mut seen = rustc_hash::FxHashSet::default();
                let mut uniq = Vec::with_capacity(selected.len());
                let mut already = 0usize;
                let mut already_w = 0u64;
                let mut rem_w = 0u64;
                for idx in selected {
                    if let Some(e) = entries.get(idx) {
                        if (&e.magic[0..3] == b"KB2" || &e.magic[0..3] == b"BIK")
                            && seen.insert(e.fp16)
                        {
                            let wu = e.work_units();
                            if !force && is_movie_already_cooked(&out_dir, e) {
                                already += 1;
                                already_w += wu;
                            } else {
                                uniq.push(idx);
                                rem_w += wu;
                            }
                        }
                    }
                }
                (uniq, already, already_w, rem_w)
            };
            let total_work_all = (skipped_work + pending_work).max(1);

            if !worker_mode && dedup_selected.is_empty() {
                let total_all = skipped_cooked.max(1);
                println!(
                    "All {} unique KB2 movies are already cooked in {} (0 remaining).",
                    skipped_cooked,
                    out_dir.display()
                );
                write_index(&out_dir, &entries)?;
                println!(
                    "@@PROGRESS step=movies done={skipped_cooked} total={total_all} work_done={total_work_all} work_total={total_work_all}"
                );
                let _ = std::io::stdout().flush();
                return Ok(());
            }

            if !worker_mode && workers > 1 && dedup_selected.len() > 1 {
                // LPT (Longest Processing Time first) ordering by pixel-frames prevents tail stragglers
                dedup_selected.sort_by(|&a, &b| {
                    let wa = entries.get(a).map_or(0u64, |e| {
                        (e.width as u64)
                            * (e.height as u64)
                            * (e.frames.max(1) as u64)
                            * if e.has_alpha() { 2 } else { 1 }
                    });
                    let wb = entries.get(b).map_or(0u64, |e| {
                        (e.width as u64)
                            * (e.height as u64)
                            * (e.frames.max(1) as u64)
                            * if e.has_alpha() { 2 } else { 1 }
                    });
                    wb.cmp(&wa).then_with(|| a.cmp(&b))
                });

                let t0 = Instant::now();
                let total_movies = dedup_selected.len();
                let total_with_skipped = skipped_cooked + total_movies;
                let n_workers = workers.min(total_movies);
                let (hw_allowed, eff_hw_workers) = resolve_worker_hw_budget(&hw_encoder, hw_workers);
                let eff_sw_flag =
                    resolve_effective_sw_start_flag(hw_allowed, eff_hw_workers, &sw_start_flag);
                if sw_start_flag.is_some() && eff_sw_flag.is_none() {
                    println!(
                        "Note: pure-SW or all-HW mode (hw_allowed={}, hw_workers={}) ignores --sw-start-flag to prevent all-worker wait deadlock.",
                        hw_allowed, eff_hw_workers
                    );
                }
                let eff_hw_qvs = hw_quality_vs_speed.unwrap_or(quality_vs_speed);
                let eff_hw_scale = hw_bitrate_scale.unwrap_or(bitrate_scale);

                // Write pre-scanned manifest once so child workers skip all RPF scanning (0 disk seeks!)
                std::fs::create_dir_all(&tmp_dir)?;
                let scan_manifest_path = tmp_dir.join(format!(
                    "bink_manifest_{}.tsv",
                    std::process::id()
                ));
                write_scan_manifest(&scan_manifest_path, &entries)?;

                println!(
                    "Transcoding {} unique KB2 movies (skipping {} already cooked, total_work={} Mpx-f) into {} with {} dynamic LPT workers (D3D12 HW -> MF HW/SW H.264, rc={}, scale={:.2}/{:.2}, q={}, qvs={}/{}, hw={}, hw_workers={}, mft_threads={}, sw_gate={})...",
                    total_movies,
                    skipped_cooked,
                    total_work_all,
                    out_dir.display(),
                    n_workers,
                    rc_mode,
                    bitrate_scale,
                    eff_hw_scale,
                    quality,
                    quality_vs_speed,
                    eff_hw_qvs,
                    hw_encoder,
                    eff_hw_workers,
                    mft_threads,
                    eff_sw_flag.is_some(),
                );
                println!(
                    "@@PROGRESS step=movies done={skipped_cooked} total={total_with_skipped} work_done={skipped_work} work_total={total_work_all}"
                );
                let _ = std::io::stdout().flush();

                let self_exe = std::env::current_exe()?;
                let next_job = AtomicUsize::new(0);
                let global_done = AtomicUsize::new(0);
                let global_work_done = AtomicU64::new(skipped_work);
                let out_lock = parking_lot::Mutex::new(());
                let failed = AtomicUsize::new(0);
                let jobs_ref = &dedup_selected;
                let entries_ref = &entries;
                let self_exe_ref = &self_exe;
                let cli_exe_ref = &cli.exe;
                let cli_movies_ref = &cli.movies_rpf;
                let cli_dll_ref = &cli.bink_dll;
                let manifest_ref = &scan_manifest_path;
                let out_dir_ref = &out_dir;
                let tmp_dir_ref = &tmp_dir;
                let rc_mode_ref = &rc_mode;
                let codec_ref = &codec;
                let hw_enc_ref = &hw_encoder;
                let sw_flag_ref = eff_sw_flag;

                std::thread::scope(|s| {
                    for w_id in 0..n_workers {
                        let is_hw_worker = if !hw_allowed {
                            false
                        } else if eff_hw_workers > 0 {
                            w_id < eff_hw_workers
                        } else {
                            true
                        };
                        let worker_hw = if !hw_allowed {
                            "off"
                        } else if eff_hw_workers > 0 {
                            if w_id < eff_hw_workers {
                                if hw_enc_ref.eq_ignore_ascii_case("d3d12")
                                    || hw_enc_ref.eq_ignore_ascii_case("mf-hw")
                                    || hw_enc_ref.eq_ignore_ascii_case("force")
                                {
                                    hw_enc_ref.as_str()
                                } else {
                                    "auto"
                                }
                            } else {
                                "off"
                            }
                        } else {
                            hw_enc_ref.as_str()
                        };
                        let worker_qvs = if is_hw_worker { eff_hw_qvs } else { quality_vs_speed };
                        let worker_scale = if is_hw_worker { eff_hw_scale } else { bitrate_scale };
                        let next_ref = &next_job;
                        let done_ref = &global_done;
                        let work_ref = &global_work_done;
                        let lock_ref = &out_lock;
                        let fail_ref = &failed;
                        s.spawn(move || {
                            if !is_hw_worker {
                                if let Some(flag_path) = sw_flag_ref {
                                    while !flag_path.is_file() {
                                        if fail_ref.load(Ordering::Relaxed) > 0
                                            || next_ref.load(Ordering::Relaxed) >= jobs_ref.len()
                                        {
                                            return;
                                        }
                                        std::thread::sleep(std::time::Duration::from_millis(150));
                                    }
                                }
                            }
                            if fail_ref.load(Ordering::Relaxed) > 0
                                || next_ref.load(Ordering::Relaxed) >= jobs_ref.len()
                            {
                                return;
                            }

                            let mut cmd = Command::new(self_exe_ref);
                            cmd.args([
                                "--exe",
                                cli_exe_ref.to_str().unwrap(),
                                "--movies-rpf",
                                cli_movies_ref.to_str().unwrap(),
                                "--bink-dll",
                                cli_dll_ref.to_str().unwrap(),
                                "cook",
                                "--out-dir",
                                out_dir_ref.to_str().unwrap(),
                                "--tmp-dir",
                                tmp_dir_ref.to_str().unwrap(),
                                "--manifest-file",
                                manifest_ref.to_str().unwrap(),
                                "--codec",
                                codec_ref.as_str(),
                                "--rc-mode",
                                rc_mode_ref.as_str(),
                                "--quality",
                                &quality.to_string(),
                                "--cqp-i",
                                &cqp_i.to_string(),
                                "--cqp-p",
                                &cqp_p.to_string(),
                                "--quality-vs-speed",
                                &worker_qvs.to_string(),
                                "--bitrate-scale",
                                &worker_scale.to_string(),
                                "--hw-encoder",
                                worker_hw,
                                "--mft-threads",
                                &mft_threads.to_string(),
                                "--worker-mode",
                                "--stdin-queue",
                                "--worker-stride",
                                &n_workers.to_string(),
                            ]);
                            if force {
                                cmd.arg("--force");
                            }
                            if d3d12_debug {
                                cmd.arg("--d3d12-debug");
                            }
                            cmd.arg(format!("--disable-throttling={disable_throttling}"));
                            let mut cflags = 0x0800_0000u32; // CREATE_NO_WINDOW
                            if sw_below_normal && !is_hw_worker {
                                // BELOW_NORMAL_PRIORITY_CLASS (0x4000) so SW helpers never starve disk-bound lanes
                                cflags |= 0x0000_4000;
                            }
                            cmd.creation_flags(cflags);
                            let mut counted_fail = false;
                            let mut mark_worker_failed = || {
                                if !counted_fail {
                                    counted_fail = true;
                                    fail_ref.fetch_add(1, Ordering::Relaxed);
                                }
                            };
                            let mut ch = match cmd
                                .stdin(Stdio::piped())
                                .stdout(Stdio::piped())
                                .stderr(Stdio::inherit())
                                .spawn()
                            {
                                Ok(c) => c,
                                Err(e) => {
                                    let _g = lock_ref.lock();
                                    eprintln!("ERROR spawning bink_cooker worker {w_id}: {e}");
                                    mark_worker_failed();
                                    return;
                                }
                            };

                            let mut stdin_pipe = ch.stdin.take();
                            let stdout_pipe = ch.stdout.take();
                            if let (Some(mut sin), Some(sout)) = (stdin_pipe.take(), stdout_pipe) {
                                let mut reader = BufReader::new(sout);
                                let mut line = String::new();
                                loop {
                                    if fail_ref.load(Ordering::Relaxed) > 0 {
                                        break;
                                    }
                                    let pos = next_ref.fetch_add(1, Ordering::Relaxed);
                                    if pos >= jobs_ref.len() {
                                        break;
                                    }
                                    let movie_idx = jobs_ref[pos];
                                    let item_work = entries_ref
                                        .get(movie_idx)
                                        .map_or(1u64, |e| e.work_units());
                                    let mut item_ticked = 0u64;
                                    if writeln!(sin, "{movie_idx}").is_err() || sin.flush().is_err() {
                                        mark_worker_failed();
                                        break;
                                    }
                                    let mut got_done = false;
                                    loop {
                                        line.clear();
                                        match reader.read_line(&mut line) {
                                            Ok(0) => break,
                                            Ok(_) => {
                                                let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
                                                if let Some(rest) = trimmed.strip_prefix("@@MOVIE_TICK ") {
                                                    if let Ok(delta) = rest.trim().parse::<u64>() {
                                                        let add = delta.min(item_work.saturating_sub(item_ticked));
                                                        if add > 0 {
                                                            item_ticked += add;
                                                            let wd = (work_ref.fetch_add(add, Ordering::Relaxed) + add)
                                                                .min(total_work_all);
                                                            let d = skipped_cooked + done_ref.load(Ordering::Relaxed);
                                                            let _g = lock_ref.lock();
                                                            println!(
                                                                "@@PROGRESS step=movies done={d} total={total_with_skipped} work_done={wd} work_total={total_work_all}"
                                                            );
                                                            let _ = std::io::stdout().flush();
                                                        }
                                                    }
                                                } else if trimmed.starts_with("@@MOVIE_ITEM_DONE") {
                                                    let rem = item_work.saturating_sub(item_ticked);
                                                    let wd = (work_ref.fetch_add(rem, Ordering::Relaxed) + rem)
                                                        .min(total_work_all);
                                                    let d = skipped_cooked + done_ref.fetch_add(1, Ordering::Relaxed) + 1;
                                                    let _g = lock_ref.lock();
                                                    println!(
                                                        "@@PROGRESS step=movies done={d} total={total_with_skipped} work_done={wd} work_total={total_work_all}"
                                                    );
                                                    let _ = std::io::stdout().flush();
                                                    got_done = true;
                                                    break;
                                                } else if !trimmed.is_empty() {
                                                    let _g = lock_ref.lock();
                                                    println!("{trimmed}");
                                                    let _ = std::io::stdout().flush();
                                                }
                                            }
                                            Err(_) => break,
                                        }
                                    }
                                    if !got_done {
                                        mark_worker_failed();
                                        break;
                                    }
                                }
                                drop(sin);
                            }
                            match ch.wait() {
                                Ok(st) if st.success() => {}
                                _ => {
                                    mark_worker_failed();
                                }
                            }
                        });
                    }
                });
                let _ = std::fs::remove_file(&scan_manifest_path);

                let fail_n = failed.load(Ordering::Relaxed);
                if fail_n > 0 {
                    bail!("{fail_n} worker(s) failed");
                }
                write_index(&out_dir, &entries)?;
                println!(
                    "@@PROGRESS step=movies done={total_with_skipped} total={total_with_skipped} work_done={total_work_all} work_total={total_work_all}"
                );
                let _ = std::io::stdout().flush();
                println!(
                    "ALL WORKERS FINISHED in {:.1}s (failed_workers=0)",
                    t0.elapsed().as_secs_f64()
                );
                return Ok(());
            }

            mf_startup()?;
            let _ = worker_stride;
            let eff_mft_threads = if mft_threads > 0 {
                mft_threads
            } else if worker_mode {
                2
            } else {
                4
            };
            let parsed_codec = VideoCodec::parse(&codec);
            let hw_mode = HwEncoderMode::parse(&hw_encoder);
            let opts = EncodeOpts {
                codec: parsed_codec,
                use_quality_mode: rc_mode.eq_ignore_ascii_case("quality"),
                use_cqp_mode: rc_mode.eq_ignore_ascii_case("cqp"),
                quality,
                cqp_i,
                cqp_p,
                quality_vs_speed,
                bitrate_scale,
                mft_threads: eff_mft_threads,
                hw_mode,
                disable_throttling,
            };

            // Initialize reusable D3D12 hardware H.264 encode device once per worker when HW is enabled
            let d3d12_dev: Option<d3d12_enc::D3d12EncodeDevice> = match hw_mode {
                HwEncoderMode::Off | HwEncoderMode::MfHw => None,
                HwEncoderMode::D3d12 => Some(d3d12_enc::D3d12EncodeDevice::create(d3d12_debug)?),
                HwEncoderMode::Auto | HwEncoderMode::Force => {
                    match d3d12_enc::D3d12EncodeDevice::create(d3d12_debug) {
                        Ok(dev) => Some(dev),
                        Err(e) => {
                            eprintln!("[bink_cooker] D3D12 Video Encode unavailable, will try MF HW/SW: {e}");
                            None
                        }
                    }
                }
            };
            if let Some(ref dev) = d3d12_dev {
                if !worker_mode {
                    println!(
                        "D3D12Core: {} | HW Video Encode: {} ({}, cabac={})",
                        dev.d3d12_core_path,
                        dev.short_label(),
                        dev.adapter_name,
                        dev.cabac
                    );
                }
            }

            let decoder = OfflineBinkDecoder::load(&cooker_dll)?;
            let mut rpf_cache: FxHashMap<PathBuf, File> = FxHashMap::default();
            let done_cnt = AtomicUsize::new(0);
            let local_work_done = AtomicU64::new(skipped_work);
            let t0 = Instant::now();
            let total_local = dedup_selected.len();
            let total_with_skipped = skipped_cooked + total_local;
            if !worker_mode {
                println!(
                    "@@PROGRESS step=movies done={skipped_cooked} total={total_with_skipped} work_done={skipped_work} work_total={total_work_all}"
                );
                let _ = std::io::stdout().flush();
            }

            let mut process_one = |idx: usize| -> Result<()> {
                let Some(e) = entries.get(idx) else {
                    if worker_mode {
                        println!("@@MOVIE_ITEM_DONE");
                        let _ = std::io::stdout().flush();
                    }
                    return Ok(());
                };
                if &e.magic[0..3] != b"KB2" && &e.magic[0..3] != b"BIK" {
                    if worker_mode {
                        println!("@@MOVIE_ITEM_DONE");
                        let _ = std::io::stdout().flush();
                    }
                    return Ok(());
                }
                let item_work = e.work_units();
                let out_mp4 = out_dir.join(format!("{}.mp4", e.fp_hex()));
                if !force && is_movie_already_cooked(&out_dir, e) {
                    let cur = done_cnt.fetch_add(1, Ordering::Relaxed) + 1;
                    let wd = (local_work_done.fetch_add(item_work, Ordering::Relaxed) + item_work)
                        .min(total_work_all);
                    if worker_mode {
                        println!("@@MOVIE_ITEM_DONE");
                    } else {
                        println!(
                            "@@PROGRESS step=movies done={} total={total_with_skipped} work_done={wd} work_total={total_work_all}",
                            skipped_cooked + cur
                        );
                    }
                    let _ = std::io::stdout().flush();
                    return Ok(());
                }

                let rpf_file = match rpf_cache.entry(e.rpf_path.clone()) {
                    std::collections::hash_map::Entry::Occupied(o) => o.into_mut(),
                    std::collections::hash_map::Entry::Vacant(v) => v.insert(
                        File::open(&e.rpf_path)
                            .with_context(|| format!("open {}", e.rpf_path.display()))?,
                    ),
                };
                let mut kb2_buf = vec![0u8; e.len as usize];
                rpf_file.seek(SeekFrom::Start(e.off))?;
                rpf_file.read_exact(&mut kb2_buf)?;

                let mt0 = Instant::now();
                let mut ticked_work = 0u64;
                let (w, h, frames, has_a, has_h, avg_bps, used_hw, mft_name) =
                    decoder.transcode_movie(&kb2_buf, &out_mp4, opts, d3d12_dev.as_ref(), |delta| {
                        let add = delta.min(item_work.saturating_sub(ticked_work));
                        if add > 0 {
                            ticked_work += add;
                            if worker_mode {
                                println!("@@MOVIE_TICK {add}");
                            } else {
                                let wd = (local_work_done.fetch_add(add, Ordering::Relaxed) + add)
                                    .min(total_work_all);
                                let d = skipped_cooked + done_cnt.load(Ordering::Relaxed);
                                println!(
                                    "@@PROGRESS step=movies done={d} total={total_with_skipped} work_done={wd} work_total={total_work_all}"
                                );
                            }
                            let _ = std::io::stdout().flush();
                        }
                    })?;
                let out_sz = std::fs::metadata(&out_mp4)?.len();
                let cur = done_cnt.fetch_add(1, Ordering::Relaxed) + 1;
                let rem = item_work.saturating_sub(ticked_work);
                let wd = (local_work_done.fetch_add(rem, Ordering::Relaxed) + rem)
                    .min(total_work_all);
                let enc_tag = if used_hw { "HW" } else { "SW" };
                println!(
                    "  [{:3}/{}] idx={:3} {}x{} {:4}f alpha={} hdr={} enc={}({}) target={:.1}Mbps | {:.2}MB -> {:.2}MB ({:.2}s) -> {}.mp4 [{}]",
                    cur,
                    if stdin_queue { 0 } else { total_local },
                    e.idx,
                    w,
                    h,
                    frames,
                    has_a as u8,
                    has_h as u8,
                    enc_tag,
                    mft_name,
                    avg_bps as f64 / 1e6,
                    e.len as f64 / (1024.0 * 1024.0),
                    out_sz as f64 / (1024.0 * 1024.0),
                    mt0.elapsed().as_secs_f64(),
                    &e.fp_hex()[..12],
                    e.source_label,
                );
                if worker_mode {
                    println!("@@MOVIE_ITEM_DONE");
                } else {
                    println!(
                        "@@PROGRESS step=movies done={} total={total_with_skipped} work_done={wd} work_total={total_work_all}",
                        skipped_cooked + cur
                    );
                }
                let _ = std::io::stdout().flush();
                Ok(())
            };

            if stdin_queue {
                let stdin = std::io::stdin();
                for line in stdin.lock().lines() {
                    let line = line?;
                    let t = line.trim();
                    if t.is_empty() {
                        continue;
                    }
                    let idx: usize = t.parse().context("parsing stdin movie idx")?;
                    process_one(idx)?;
                }
            } else {
                for &idx in &dedup_selected {
                    process_one(idx)?;
                }
            }
            if let Some(ref dev) = d3d12_dev {
                dev.wait_all_idle();
                if d3d12_debug {
                    let (n_msgs, n_errs) = dev.drain_debug_messages();
                    println!("D3D12_VIDEO_DEBUG_SUMMARY msgs={n_msgs} errs={n_errs}");
                    if n_errs > 0 {
                        bail!("D3D12 Debug Layer reported {n_errs} video encode error(s)");
                    }
                }
            }
            if !worker_mode {
                write_index(&out_dir, &entries)?;
                println!(
                    "DONE {} movies in {:.1}s",
                    done_cnt.load(Ordering::Relaxed),
                    t0.elapsed().as_secs_f64()
                );
            }
        }
        Cmd::VerifyFrame { mp4, out_png, frame } => {
            mf_startup()?;
            let (w, h, frames) = decode_mp4_iyuv_frames(&mp4, &[frame], 30, 1)?;
            let (_, iyuv) = frames
                .into_iter()
                .next()
                .with_context(|| format!("MP4 {} has fewer than {} frames", mp4.display(), frame + 1))?;
            let rgb = iyuv_to_rgb_bt709(w, h, &iyuv);
            write_rgb_png(&out_png, w, h, &rgb)?;
            println!("Extracted frame #{frame} ({w}x{h}) via Media Foundation -> {}", out_png.display());
        }
        Cmd::CompareQuality {
            indices,
            ref_dir,
            cand_dir,
            tmp_dir,
            sample_step,
            dump_png_dir,
        } => {
            mf_startup()?;
            let cooker_dll = prepare_offline_bink_dll(&cli.bink_dll, &tmp_dir)?;
            let decoder = OfflineBinkDecoder::load(&cooker_dll)?;
            let (entries, _stats, _src_desc) =
                scan_movie_sources(&cli.exe, &cli.movies_rpf, cli.scan_dir.as_deref())?;
            let mut rpf_cache: FxHashMap<PathBuf, File> = FxHashMap::default();
            if let Some(ref d) = dump_png_dir {
                std::fs::create_dir_all(d)?;
            }

            let selected: Vec<usize> = indices
                .split(',')
                .filter(|s| !s.trim().is_empty())
                .map(|s| s.trim().parse::<usize>().context("parsing --indices"))
                .collect::<Result<Vec<_>>>()?;

            println!(
                "Idx | Res        | Frames | KB2(MB) | Ref(MB)  | Cand(MB) | Ref Y/UV PSNR (SSIM)     | Cand Y/UV PSNR (SSIM)    | DecMs(R/C)  | FP16"
            );
            let mut tot_kb2 = 0u64;
            let mut tot_ref = 0u64;
            let mut tot_cand = 0u64;
            let mut sum_ry = 0.0;
            let mut sum_rs = 0.0;
            let mut sum_cy = 0.0;
            let mut sum_cs = 0.0;
            let mut n_cmp = 0usize;
            for idx in selected {
                let e = entries.get(idx).with_context(|| format!("bad idx {idx}"))?;
                let rpf_file = match rpf_cache.entry(e.rpf_path.clone()) {
                    std::collections::hash_map::Entry::Occupied(o) => o.into_mut(),
                    std::collections::hash_map::Entry::Vacant(v) => v.insert(
                        File::open(&e.rpf_path)
                            .with_context(|| format!("open {}", e.rpf_path.display()))?,
                    ),
                };
                let mut kb2_buf = vec![0u8; e.len as usize];
                rpf_file.seek(SeekFrom::Start(e.off))?;
                rpf_file.read_exact(&mut kb2_buf)?;
                let (w, h, orig_frames) = decoder.decode_sampled_iyuv(&kb2_buf, sample_step)?;
                let wanted: Vec<u32> = orig_frames.iter().map(|(f, _)| *f).collect();

                let ref_mp4 = ref_dir.join(format!("{}.mp4", e.fp_hex()));
                let cand_mp4 = cand_dir.join(format!("{}.mp4", e.fp_hex()));
                let ref_sz = std::fs::metadata(&ref_mp4).map(|m| m.len()).unwrap_or(0);
                let cand_sz = std::fs::metadata(&cand_mp4)?.len();

                let tc0 = Instant::now();
                let (_, _, cand_dec) =
                    decode_mp4_iyuv_frames(&cand_mp4, &wanted, e.fps_num, e.fps_den)?;
                let cand_dec_ms = tc0.elapsed().as_secs_f64() * 1000.0 / (e.frames.max(1) as f64);
                anyhow::ensure!(
                    cand_dec.len() == orig_frames.len(),
                    "cand MP4 decoded {} frames != expected {}",
                    cand_dec.len(),
                    orig_frames.len()
                );
                let mut mf_y = 0.0;
                let mut mf_uv = 0.0;
                let mut mf_ssim = 0.0;
                for ((_, o), (_, c)) in orig_frames.iter().zip(cand_dec.iter()) {
                    let (py, puv) = compute_psnr_y_uv(w, h, o, c);
                    mf_y += py;
                    mf_uv += puv;
                    mf_ssim += compute_ssim_y(w, h, o, c);
                }
                let nf = orig_frames.len().max(1) as f64;
                mf_y /= nf;
                mf_uv /= nf;
                mf_ssim /= nf;

                let mut ref_mid_frame: Option<&[u8]> = None;
                let mut ref_dec_holder = Vec::new();
                let (ref_y, ref_uv, ref_ssim, ref_dec_ms) = if ref_sz > 0 {
                    let tr0 = Instant::now();
                    let (_, _, ref_dec) =
                        decode_mp4_iyuv_frames(&ref_mp4, &wanted, e.fps_num, e.fps_den)?;
                    let r_ms = tr0.elapsed().as_secs_f64() * 1000.0 / (e.frames.max(1) as f64);
                    ref_dec_holder = ref_dec;
                    let mut ry = 0.0;
                    let mut ruv = 0.0;
                    let mut rssim = 0.0;
                    let n = orig_frames.len().min(ref_dec_holder.len()).max(1);
                    for ((_, o), (_, r)) in orig_frames.iter().zip(ref_dec_holder.iter()) {
                        let (py, puv) = compute_psnr_y_uv(w, h, o, r);
                        ry += py;
                        ruv += puv;
                        rssim += compute_ssim_y(w, h, o, r);
                    }
                    if !ref_dec_holder.is_empty() {
                        ref_mid_frame = Some(ref_dec_holder[ref_dec_holder.len() / 2].1.as_slice());
                    }
                    (ry / n as f64, ruv / n as f64, rssim / n as f64, r_ms)
                } else {
                    (0.0, 0.0, 0.0, 0.0)
                };

                if let Some(ref d) = dump_png_dir
                    && !orig_frames.is_empty()
                {
                    let mid = orig_frames.len() / 2;
                    let rgb_o = iyuv_to_rgb_bt709(w, h, &orig_frames[mid].1);
                    write_rgb_png(&d.join(format!("idx{idx:03}_orig.png")), w, h, &rgb_o)?;
                    let rgb_c = iyuv_to_rgb_bt709(w, h, &cand_dec[mid].1);
                    write_rgb_png(&d.join(format!("idx{idx:03}_cand.png")), w, h, &rgb_c)?;
                    if let Some(rf) = ref_mid_frame {
                        let rgb_r = iyuv_to_rgb_bt709(w, h, rf);
                        write_rgb_png(&d.join(format!("idx{idx:03}_ref.png")), w, h, &rgb_r)?;
                    }
                }

                tot_kb2 += e.len;
                tot_ref += ref_sz;
                tot_cand += cand_sz;
                sum_ry += ref_y;
                sum_rs += ref_ssim;
                sum_cy += mf_y;
                sum_cs += mf_ssim;
                n_cmp += 1;

                println!(
                    "{:3} | {:4}x{:<5} | {:6} | {:7.2} | {:8.2} | {:8.2} | {:5.2}/{:5.2} dB ({:.4}) | {:5.2}/{:5.2} dB ({:.4}) | {:4.2}/{:4.2}ms | {}",
                    idx,
                    e.width,
                    e.height,
                    e.frames,
                    e.len as f64 / (1024.0 * 1024.0),
                    ref_sz as f64 / (1024.0 * 1024.0),
                    cand_sz as f64 / (1024.0 * 1024.0),
                    ref_y,
                    ref_uv,
                    ref_ssim,
                    mf_y,
                    mf_uv,
                    mf_ssim,
                    ref_dec_ms,
                    cand_dec_ms,
                    &e.fp_hex()[..12]
                );
            }
            if n_cmp > 0 {
                let ratio_vs_ref = if tot_ref > 0 {
                    (tot_cand as f64 / tot_ref as f64) * 100.0
                } else {
                    0.0
                };
                println!(
                    "SUMMARY ({n_cmp} clips): KB2={:.2}MB Ref={:.2}MB Cand={:.2}MB ({:.1}% of Ref) | avg Y-PSNR Ref={:.2}dB Cand={:.2}dB | avg Y-SSIM Ref={:.4} Cand={:.4}",
                    tot_kb2 as f64 / 1048576.0,
                    tot_ref as f64 / 1048576.0,
                    tot_cand as f64 / 1048576.0,
                    ratio_vs_ref,
                    sum_ry / n_cmp as f64,
                    sum_cy / n_cmp as f64,
                    sum_rs / n_cmp as f64,
                    sum_cs / n_cmp as f64,
                );
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod r48_bink_tests {
    use super::*;

    #[test]
    fn test_hw_encoder_mode_parsing_and_worker_budget() {
        assert_eq!(HwEncoderMode::parse("off"), HwEncoderMode::Off);
        assert_eq!(HwEncoderMode::parse("auto"), HwEncoderMode::Auto);
        assert_eq!(HwEncoderMode::parse("on"), HwEncoderMode::Auto);
        assert_eq!(HwEncoderMode::parse("d3d12"), HwEncoderMode::D3d12);
        assert_eq!(HwEncoderMode::parse("mf-hw"), HwEncoderMode::MfHw);
        assert_eq!(HwEncoderMode::parse("force"), HwEncoderMode::Force);
        assert_eq!(HwEncoderMode::parse("hw"), HwEncoderMode::Force);
        assert_eq!(HwEncoderMode::parse("invalid"), HwEncoderMode::Off);

        // Strict fail-closed: --hw-encoder off clamps requested hw_workers to 0
        assert_eq!(resolve_worker_hw_budget("off", 2), (false, 0));
        assert_eq!(resolve_worker_hw_budget("OFF", 4), (false, 0));
        assert_eq!(resolve_worker_hw_budget("auto", 2), (true, 2));
        assert_eq!(resolve_worker_hw_budget("auto", 0), (true, 0));
        assert_eq!(resolve_worker_hw_budget("d3d12", 3), (true, 3));

        let flag = Some(PathBuf::from("bink_sw_go.flag"));
        assert_eq!(
            resolve_effective_sw_start_flag(true, 2, &flag),
            Some(Path::new("bink_sw_go.flag"))
        );
        assert_eq!(resolve_effective_sw_start_flag(false, 0, &flag), None);
        assert_eq!(resolve_effective_sw_start_flag(true, 0, &flag), None);
        assert_eq!(resolve_effective_sw_start_flag(true, 2, &None), None);
    }

    #[test]
    fn test_scan_manifest_roundtrip_and_work_units() {
        let e = MovieEntry {
            idx: 42,
            rpf_path: PathBuf::from(r"D:\test\movies.rpf"),
            source_label: "movies.rpf".into(),
            off: 0x123456,
            len: 9_876_543,
            magic: *b"KB2n",
            width: 1920,
            height: 1080,
            frames: 1000,
            fps_num: 30,
            fps_den: 1,
            flags: BINKALPHA,
            audio_tracks: 2,
            fp16: [0x11; 16],
        };
        assert_eq!(e.work_units(), (1920u64 * 1080 * 1000 * 2) / 1_000_000);
        let p = std::env::temp_dir().join("bink_manifest_unit_test.tsv");
        write_scan_manifest(&p, &[e.clone()]).unwrap();
        let back = read_scan_manifest(&p).unwrap();
        let _ = std::fs::remove_file(&p);
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].idx, e.idx);
        assert_eq!(back[0].off, e.off);
        assert_eq!(back[0].len, e.len);
        assert_eq!(back[0].magic, e.magic);
        assert_eq!(back[0].fp16, e.fp16);
        assert_eq!(back[0].rpf_path, e.rpf_path);
    }

    #[test]
    fn test_short_clip_and_auto_sw_fallback_raise_qvs_to_65() {
        let base = EncodeOpts {
            codec: VideoCodec::H264,
            use_quality_mode: false,
            use_cqp_mode: false,
            quality: 82,
            cqp_i: 22,
            cqp_p: 24,
            quality_vs_speed: 50,
            bitrate_scale: 0.90,
            mft_threads: 2,
            hw_mode: HwEncoderMode::Auto,
            disable_throttling: false,
        };
        // Short clip (<120f) in Auto forces SW and lifts qvs to >=65
        let (use_hw_short, eff_short) = resolve_clip_encode_opts(base, true, 60);
        assert!(!use_hw_short);
        assert_eq!(eff_short.quality_vs_speed, 65);

        // Long clip (>=120f) in Auto keeps HW with qvs=50
        let (use_hw_long, eff_long) = resolve_clip_encode_opts(base, true, 240);
        assert!(use_hw_long);
        assert_eq!(eff_long.quality_vs_speed, 50);

        // Auto fallback retry (try_hw=false) lifts qvs from 50 to 65
        let (use_hw_fb, eff_fb) = resolve_clip_encode_opts(base, false, 240);
        assert!(!use_hw_fb);
        assert_eq!(eff_fb.quality_vs_speed, 65);

        // Explicit Off keeps caller qvs (e.g. 65) and never enables HW
        let off = EncodeOpts {
            hw_mode: HwEncoderMode::Off,
            quality_vs_speed: 65,
            ..base
        };
        let (use_hw_off, eff_off) = resolve_clip_encode_opts(off, true, 240);
        assert!(!use_hw_off);
        assert_eq!(eff_off.quality_vs_speed, 65);
    }

    #[test]
    fn test_derive_target_bitrate_bounds() {
        let (avg, peak) = derive_target_bitrate(1920, 1080, 300, 30, 1, 10_000_000, 0.90, false);
        assert!(avg >= 400_000 && avg <= 48_000_000);
        assert!(peak >= avg && peak <= 60_000_000);

        let (a_avg, a_peak) = derive_target_bitrate(1920, 1080, 300, 30, 1, 10_000_000, 0.90, true);
        assert!(a_avg < avg);
        assert!(a_peak >= a_avg);
    }

    #[test]
    fn test_disable_throttling_cli_default_and_explicit_set() {
        let parse_dt = |extra: &[&str]| -> bool {
            let mut argv = vec!["bink_cooker", "cook"];
            argv.extend_from_slice(extra);
            let cli = Cli::try_parse_from(argv).expect("cli parse");
            match cli.cmd {
                Cmd::Cook { disable_throttling, .. } => disable_throttling,
                _ => unreachable!(),
            }
        };
        assert!(!parse_dt(&[]), "default must enable SinkWriter throttling");
        assert!(!parse_dt(&["--disable-throttling=false"]));
        assert!(parse_dt(&["--disable-throttling=true"]));
        assert!(!parse_dt(&["--disable-throttling", "false"]));
        assert!(parse_dt(&["--disable-throttling", "true"]));
    }

    #[test]
    fn test_worker_failure_dedup_counts_once_per_worker() {
        let total_failed = AtomicUsize::new(0);
        for _w in 0..6 {
            let mut counted = false;
            let mut mark = || {
                if !counted {
                    counted = true;
                    total_failed.fetch_add(1, Ordering::Relaxed);
                }
            };
            // Simulate both `!got_done` and non-zero wait status for the same failed worker
            mark();
            mark();
        }
        assert_eq!(total_failed.load(Ordering::Relaxed), 6);
    }
}
