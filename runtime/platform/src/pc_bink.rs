//! Native Windows Media Foundation (`IMFSourceReader`) Bink Video Player (`Bink2Scarlett.dll`, 23 exports).
//!
//! Hard Constraint HC-2: ZERO fake stub skipping!
//! - All `movies.rpf` (`KB2n`/`KB2j`) movies are pre-transcoded offline by `tools/bink_cooker`
//!   into standard PC H.264 `.mp4` files under `assets/movies_pc/<blake3_16_hex>.mp4` (plus
//!   `<fp>.alpha.mp4` for the 40 alpha-channel movies).
//! - At runtime, `BinkOpenWithOptions` reads the first 4 KiB of the `KB2` stream (directly from
//!   RAM when `BINKFROMMEMORY` is set, or via GTA VI's registered `BinkSetOSFileCallbacks`),
//!   hashes it with BLAKE3, opens the matching PC `.mp4` with native Windows Media Foundation
//!   (`MFVideoFormat_IYUV`), decodes real Y / cB (U) / cR (V) / A planes into GTA VI's
//!   `BINKFRAMEBUFFERS`, and flushes CPU-staged `DEFAULT` planes directly into PC GPU VRAM.

#![allow(non_snake_case)]

use parking_lot::Mutex;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::core::{GUID, HSTRING};
use windows_sys::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
};

use crate::pc_bink_audio::{MovieAudio, parse_kb2_track_metas};
use crate::{pc_log, pc_platform};

const BINKFROMMEMORY: u32 = 0x0400_0000;
const BINKSNDTRACK: u32 = 0x0000_4000;
const BINKALPHA: u32 = 0x0010_0000;
const BINKHDR: u32 = 0x0000_0004;
const BINKTRIPLEBUFFER: u32 = 0x0000_0008;

pub static BINK_OPEN_COUNT: AtomicU64 = AtomicU64::new(0);
pub static BINK_CLOSE_COUNT: AtomicU64 = AtomicU64::new(0);
pub static BINK_LIVE_HANDLES: AtomicU64 = AtomicU64::new(0);
pub static BINK_LIVE_MF_TRACKS: AtomicU64 = AtomicU64::new(0);
pub static BINK_LIVE_IYUV_FRAME_BYTES: AtomicU64 = AtomicU64::new(0);
pub static BINK_FRAMES_DECODED: AtomicU64 = AtomicU64::new(0);

// =============================================================================
// Exact Bink2 ABI Structs (verified from `gta6pc.exe` & `Bink2Scarlett.dll`)
// =============================================================================

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct BinkPlane {
    pub buffer: *mut u8,    // +0x00
    pub allocate: i32,      // +0x08
    pub buffer_pitch: u32,  // +0x0c
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct BinkFramePlaneSet {
    pub y_plane: BinkPlane,  // +0x00
    pub cr_plane: BinkPlane, // +0x10 (V)
    pub cb_plane: BinkPlane, // +0x20 (U)
    pub a_plane: BinkPlane,  // +0x30 (Alpha)
    pub h_plane: BinkPlane,  // +0x40 (HDR)
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct BinkFrameBuffers {
    pub total_frames: i32,              // +0x00 (1, 2, or 3)
    pub ya_width: u32,                  // +0x04
    pub ya_height: u32,                 // +0x08
    pub crcb_width: u32,                // +0x0c
    pub crcb_height: u32,               // +0x10
    pub frame_num: u32,                 // +0x14 (0..total_frames-1)
    pub frames: [BinkFramePlaneSet; 3], // +0x18..+0x108
}
const _: () = assert!(std::mem::size_of::<BinkFrameBuffers>() == 0x108);

/// Exact BT.601 studio-range YUV->RGB 4x4 matrix written by `Bink2Scarlett.dll` (RVA `0x2c300`)
/// into `BinkHandle + 0x60..+0xa0`: `[cR, cB, bias, Y_scale]`.
const BINK_COLORSPACE_BT601_TV: [f32; 16] = [
    1.59579, -0.81348, 0.0, 0.0,
    0.0, -0.39145, 2.01782, 0.0,
    -0.87407, 0.53178, -1.08591, 1.0,
    1.16412, 1.16412, 1.16412, 0.0,
];

#[repr(C)]
pub struct BinkHandle {
    pub width: u32,                           // +0x00
    pub height: u32,                          // +0x04
    pub frames: u32,                          // +0x08 (read at exe+0x442ec49, +0x442fa71)
    pub frame_num: u32,                       // +0x0c (1-based next frame to decode)
    pub last_frame_num: u32,                  // +0x10 (read at exe+0x2ef1e9, +0x2ef232, +0x2ef32a, +0x442fa0e)
    pub frame_rate: u32,                      // +0x14 (read at exe+0x442ec2d)
    pub frame_rate_div: u32,                  // +0x18 (read at exe+0x442ec30)
    pub read_error: u32,                      // +0x1c
    pub open_flags: u32,                      // +0x20
    pub _pad0a: [u8; 0x14],                   // +0x24..+0x38
    pub num_tracks: u32,                      // +0x38 (sound tracks in file, read at exe+0x18beaec)
    pub _pad0a2: [u8; 0x24],                  // +0x3c..+0x60
    pub color_space: [f32; 16],               // +0x60..+0xa0 (YUV->RGB matrix read by GTA VI Bink shader!)
    pub _pad0b: [u8; 0x10],                   // +0xa0..+0xb0
    pub frame_buffers: *mut BinkFrameBuffers, // +0xb0 (matches Bink2Scarlett.dll)
    pub _pad1: [u8; 0x64],                    // +0xb8..+0x11c
    pub paused: u32,                          // +0x11c (BINK.Paused, read at exe+0x0442f41f)
    pub _pad2: [u8; 0x100],                   // +0x120..+0x220 (safety tail past Bink2 header fields)
    pub state: *mut BinkPlayerState,          // +0x220 internal native MF decoder state
}
const _: () = assert!(std::mem::offset_of!(BinkHandle, num_tracks) == 0x38);
const _: () = assert!(std::mem::offset_of!(BinkHandle, color_space) == 0x60);
const _: () = assert!(std::mem::offset_of!(BinkHandle, frame_buffers) == 0xb0);
const _: () = assert!(std::mem::offset_of!(BinkHandle, paused) == 0x11c);
const _: () = assert!(std::mem::offset_of!(BinkHandle, state) == 0x220);
const _: () = assert!(std::mem::size_of::<BinkHandle>() == 0x228);

// =============================================================================
// GTA VI Registered OS File Callbacks (`BinkSetOSFileCallbacks`)
// =============================================================================

type OsOpenFn = unsafe extern "C" fn(*mut usize, *const c_void, u32) -> i32;
type OsReadFn = unsafe extern "C" fn(*mut usize, *mut u8, usize) -> usize;
type OsSeekFn = unsafe extern "C" fn(*mut usize, u64);
type OsCloseFn = unsafe extern "C" fn(*mut usize);

#[derive(Clone, Copy, Default)]
struct OsFileCallbacks {
    open: Option<OsOpenFn>,
    read: Option<OsReadFn>,
    seek: Option<OsSeekFn>,
    close: Option<OsCloseFn>,
}

static OS_CALLBACKS: Mutex<OsFileCallbacks> = Mutex::new(OsFileCallbacks {
    open: None,
    read: None,
    seek: None,
    close: None,
});

// =============================================================================
// Native Windows Media Foundation IYUV Video Track Decoder
// =============================================================================

static MF_INIT: OnceLock<()> = OnceLock::new();

#[unsafe(no_mangle)]
pub extern "C" fn gta6_pc_movie_init() {
    MF_INIT.get_or_init(|| unsafe {
        MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).expect("RAGE movie initialization: MFStartup");
        pc_log!("Initialized Windows Media Foundation for RAGE movie jobs");
    });
}

struct MfTrack {
    reader: IMFSourceReader,
    width: u32,
    height: u32,
    default_stride: u32,
    coded_height: u32,
}
unsafe impl Send for MfTrack {}
unsafe impl Sync for MfTrack {}

impl MfTrack {
    fn open(path: &Path) -> Option<Self> {
        MF_INIT.get().expect("movie opened before RAGE movie initialization");
        if !path.exists() {
            return None;
        }
        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            // RPC_E_CHANGED_MODE: COM is already running in another apartment.
            if hr.0 != 0x80010106u32 as i32 {
                hr.ok().expect("movie reader COM initialization");
            }
            let wide = HSTRING::from(path.as_os_str());
            let reader = MFCreateSourceReaderFromURL(&wide, None).ok()?;
            let mt = MFCreateMediaType().ok()?;
            mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).ok()?;
            mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_IYUV).ok()?;
            reader
                .SetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, None, &mt)
                .ok()?;

            let cur = reader
                .GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32)
                .ok()?;
            let packed_size = cur.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
            let width = (packed_size >> 32) as u32;
            let height = (packed_size & 0xFFFF_FFFF) as u32;
            let default_stride = cur
                .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                .map(|v| (v as i32).unsigned_abs())
                .unwrap_or(width)
                .max(width);

            Some(Self {
                reader,
                width,
                height,
                default_stride,
                coded_height: height,
            })
        }
    }

    fn seek_100ns(&self, pos_100ns: i64) {
        unsafe {
            let pv = PROPVARIANT::from(pos_100ns.max(0));
            self.reader.SetCurrentPosition(&GUID::zeroed(), &pv).expect("seek movie reader");
        }
    }

    /// Reads the next decoded IYUV frame and uploads Y, U (cB), V (cR) directly into the target
    /// native PC `ID3D12Resource*` textures (zero CPU-pointer reverse lookup table).
    fn decode_and_upload(
        &mut self,
        y_res: usize,
        cb_res: usize,
        cr_res: usize,
        allow_loop: bool,
    ) -> Option<i64> {
        let mut looped = false;
        loop {
            let mut actual_stream = 0u32;
            let mut stream_flags = 0u32;
            let mut timestamp = 0i64;
            let mut sample_opt: Option<IMFSample> = None;

            let hr = unsafe {
                self.reader.ReadSample(
                    MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                    0,
                    Some(&mut actual_stream),
                    Some(&mut stream_flags),
                    Some(&mut timestamp),
                    Some(&mut sample_opt),
                )
            };
            hr.expect("movie ReadSample");
            if (stream_flags & (MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32)) != 0 {
                if let Ok(cur) = unsafe {
                    self.reader
                        .GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32)
                } {
                    let packed_size = unsafe { cur.GetUINT64(&MF_MT_FRAME_SIZE) }.unwrap_or(0);
                    let cw = (packed_size >> 32) as u32;
                    let ch = (packed_size & 0xFFFF_FFFF) as u32;
                    let ds = unsafe { cur.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
                        .map(|v| (v as i32).unsigned_abs())
                        .unwrap_or(cw)
                        .max(cw);
                    self.default_stride = ds.max(self.width);
                    self.coded_height = ch.max(self.height);
                }
            }
            if (stream_flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)) != 0 {
                if allow_loop && !looped {
                    looped = true;
                    self.seek_100ns(0);
                    continue;
                }
                return None;
            }
            let Some(sample) = sample_opt else {
                continue;
            };

            let buf = unsafe { sample.ConvertToContiguousBuffer() }.expect("contiguous IYUV frame");

            let mut src_ptr: *mut u8 = std::ptr::null_mut();
            let mut max_len = 0u32;
            let mut cur_len = 0u32;
            unsafe { buf.Lock(&mut src_ptr, Some(&mut max_len), Some(&mut cur_len)) }.expect("lock movie frame");
            assert!(!src_ptr.is_null() && cur_len > 0, "empty IYUV sample at {timestamp}");

            let w = self.width as usize;
            let h = self.height as usize;
            let stride = self.default_stride as usize;
            let inferred_h = if stride > 0 {
                let h_calc = (cur_len as usize * 2) / (stride * 3);
                if h_calc >= h && h_calc <= h + 32 {
                    h_calc
                } else {
                    self.coded_height as usize
                }
            } else {
                self.coded_height as usize
            };

            let y_bytes = stride * inferred_h;
            let uv_stride = stride / 2;
            let uv_h = inferred_h / 2;
            let uv_bytes = uv_stride * uv_h;

            assert!(stride >= w && cur_len as usize >= y_bytes + 2 * uv_bytes,
                "short IYUV frame at {timestamp}: {w}x{h} pitch={stride} bytes={cur_len}");
            let plane = |res: usize, offset: usize, pitch: usize, width: usize, height: usize| -> bool {
                let status = crate::pc_platform::native_upload_tex2d_plane(
                    res as *mut c_void,
                    unsafe { src_ptr.add(offset) },
                    pitch as u32,
                    width as u32,
                    height as u32,
                );
                if status == 2 {
                    return false;
                }
                assert_eq!(
                    status, 1,
                    "movie upload at {timestamp}: res={res:#x} offset={offset} pitch={pitch}"
                );
                true
            };
            let mut uploaded = plane(y_res, 0, stride, w, h);
            // The separate alpha track requests only the luminance plane.
            if uploaded && (cb_res != 0 || cr_res != 0) {
                uploaded = plane(cb_res, y_bytes, uv_stride, w / 2, h / 2)
                    && plane(cr_res, y_bytes + uv_bytes, uv_stride, w / 2, h / 2);
            }
            unsafe { buf.Unlock() }.expect("unlock movie frame");
            if !uploaded {
                return None;
            }
            return Some(timestamp);
        }
    }
}

#[allow(dead_code)]
enum ReaperDrop {
    State(Box<BinkPlayerState>),
    Track(MfTrack),
}

fn reaper_tx() -> &'static Sender<ReaperDrop> {
    static REAPER_TX: OnceLock<Sender<ReaperDrop>> = OnceLock::new();
    REAPER_TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<ReaperDrop>();
        let _ = std::thread::Builder::new()
            .name("pc-video-reaper".into())
            .spawn(move || {
                unsafe {
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
                    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                }
                while let Ok(item) = rx.recv() {
                    drop(item);
                }
            });
        tx
    })
}

fn drop_mf_track_async(t: MfTrack) {
    if let Err(mpsc::SendError(item)) = reaper_tx().send(ReaperDrop::Track(t)) {
        drop(item);
    }
}

struct LazyMfTrack {
    path: PathBuf,
    track: Option<MfTrack>,
    pending_seek: Option<i64>,
    last_pts_100ns: i64,
}

impl LazyMfTrack {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            track: None,
            pending_seek: None,
            last_pts_100ns: 0,
        }
    }

    fn is_open(&self) -> bool {
        self.track.is_some()
    }

    /// Reclaims the live `IMFSourceReader` / H.264 decoder (~200-355 MiB) asynchronously onto the
    /// MTA reaper thread while preserving playback timestamp for seamless lazy reopen (R5).
    fn release_idle_async(&mut self) -> bool {
        if let Some(t) = self.track.take() {
            if self.pending_seek.is_none() && self.last_pts_100ns > 0 {
                self.pending_seek = Some(self.last_pts_100ns);
            }
            drop_mf_track_async(t);
            true
        } else {
            false
        }
    }

    fn ensure_open(&mut self) -> Option<&mut MfTrack> {
        if self.track.is_none() {
            let t = MfTrack::open(&self.path)?;
            if let Some(pos) = self.pending_seek.take() {
                t.seek_100ns(pos);
            }
            self.track = Some(t);
        }
        self.track.as_mut()
    }

    fn seek_100ns(&mut self, pos_100ns: i64) {
        self.last_pts_100ns = pos_100ns.max(0);
        if let Some(ref mut t) = self.track {
            t.seek_100ns(pos_100ns);
        } else {
            self.pending_seek = Some(pos_100ns);
        }
    }

    fn decode_and_upload(
        &mut self,
        y_res: usize,
        cb_res: usize,
        cr_res: usize,
        allow_loop: bool,
    ) -> bool {
        let Some(t) = self.ensure_open() else {
            return false;
        };
        if let Some(pts) = t.decode_and_upload(y_res, cb_res, cr_res, allow_loop) {
            self.last_pts_100ns = pts.max(0);
            true
        } else {
            false
        }
    }
}

/// Drift-free monotonic deadline pacer for native movie playback (e.g., 30.00 fps = 33.333 ms).
/// Advances by exact `frame_period` instead of `Instant::now() + frame_period` so high-FPS render
/// loops do not accumulate overshoot, while clamping lag > 1 period so stalls never fast-forward.
#[derive(Default)]
struct BinkPacing {
    next_frame_due: Option<Instant>,
    last_activity: Option<Instant>,
}

impl BinkPacing {
    #[inline]
    fn should_wait(&self, now: Instant) -> bool {
        self.next_frame_due.is_some_and(|due| now < due)
    }

    #[inline]
    fn on_frame_decoded(&mut self, now: Instant, period: Duration) {
        let next = match self.next_frame_due {
            None => now + period,
            Some(prev_due) => {
                let cand = prev_due + period;
                if cand + period < now {
                    now + period
                } else {
                    cand
                }
            }
        };
        self.next_frame_due = Some(next);
        self.last_activity = Some(now);
    }

    #[inline]
    fn reset_deadline(&mut self) {
        self.next_frame_due = None;
    }

    #[inline]
    fn idle_elapsed(&self, now: Instant) -> Option<Duration> {
        self.last_activity.map(|t| now.saturating_duration_since(t))
    }
}

pub struct BinkPlayerState {
    video: Mutex<LazyMfTrack>,
    alpha: Option<Mutex<LazyMfTrack>>,
    audio: MovieAudio,
    d3d_planes: Mutex<[[usize; 5]; 3]>,
    fp_short: String,
    paused: AtomicBool,
    will_loop: AtomicBool,
    pacing: Mutex<BinkPacing>,
    frame_period: Duration,
    has_alpha: bool,
    has_hdr: bool,
    mf_tracks: u64,
    iyuv_1f_bytes: u64,
    decoded_count: AtomicU64,
    first_decode_time: Mutex<Option<Instant>>,
}

/// Dedicated low-priority MTA reaper thread for `IMFSourceReader` / `msmpeg2vdec.dll` teardown.
/// Dropping a live 1080p H.264 Media Foundation decoder releases ~200-355 MiB via
/// `NtFreeVirtualMemory` (~45-69 ms); doing this asynchronously prevents suburb/billboard spikes.
fn drop_bink_state_async(st: Box<BinkPlayerState>) {
    let needs_bg = st.video.lock().is_open()
        || st.alpha.as_ref().is_some_and(|a| a.lock().is_open());
    if !needs_bg {
        drop(st);
        return;
    }
    if let Err(mpsc::SendError(item)) = reaper_tx().send(ReaperDrop::State(st)) {
        drop(item);
    }
}

fn release_state_idle_tracks(st: &BinkPlayerState) {
    let mut freed = 0u64;
    if st.video.lock().release_idle_async() {
        freed += 1;
    }
    if let Some(ref at) = st.alpha {
        if at.lock().release_idle_async() {
            freed += 1;
        }
    }
    if freed > 0 {
        static IDLE_REAP_LOG: AtomicU64 = AtomicU64::new(0);
        let n = IDLE_REAP_LOG.fetch_add(freed, Ordering::Relaxed) + freed;
        if n <= 8 || n % 16 == 0 {
            pc_log!(
                "BinkIdleReap: asynchronously dropped {freed} idle MF track(s) for {} (total_reaped={n})",
                st.fp_short
            );
        }
    }
}

fn read_kb2_header_4k(name: *const u8, flags: u32) -> Option<Vec<u8>> {
    if name.is_null() {
        return None;
    }
    if (flags & BINKFROMMEMORY) != 0 {
        let head8 = unsafe { std::slice::from_raw_parts(name, 8) };
        if &head8[0..3] != b"KB2" && &head8[0..3] != b"BIK" {
            return None;
        }
        let file_len = u32::from_le_bytes(head8[4..8].try_into().ok()?) as usize + 8;
        let n = file_len.clamp(0x2c, 4096);
        return Some(unsafe { std::slice::from_raw_parts(name, n) }.to_vec());
    }

    let cbs = *OS_CALLBACKS.lock();
    let (Some(os_open), Some(os_read), Some(os_close)) = (cbs.open, cbs.read, cbs.close) else {
        pc_log!("WARN: BinkOpenWithOptions called before BinkSetOSFileCallbacks");
        return None;
    };
    let mut handle = [0usize; 16];
    let ok = unsafe { os_open(handle.as_mut_ptr(), name.cast::<c_void>(), flags) };
    if ok == 0 {
        return None;
    }
    let mut buf = vec![0u8; 4096];
    let got = unsafe { os_read(handle.as_mut_ptr(), buf.as_mut_ptr(), 4096) };
    unsafe { os_close(handle.as_mut_ptr()) };
    if got < 0x2c {
        return None;
    }
    buf.truncate(got);
    Some(buf)
}

fn decode_current_frame(bink: &mut BinkHandle) {
    assert!(!bink.state.is_null(), "missing decoder at frame {}", bink.frame_num);
    let st = unsafe { &*bink.state };
    let fb_ptr = bink.frame_buffers;
    if !fb_ptr.is_null() {
        let fb = unsafe { &*fb_ptr };
        let slot = fb.frame_num as usize;
        assert!(slot < fb.total_frames as usize && slot < 3, "movie slot={slot} count={}", fb.total_frames);
        let pset = &fb.frames[slot];
        let [y_res, cr_res, cb_res, a_res, _] = st.d3d_planes.lock()[slot];

        let allow_loop = st.will_loop.load(Ordering::Relaxed);
        let ok = st
            .video
            .lock()
            .decode_and_upload(y_res, cb_res, cr_res, allow_loop);
        if ok {
            if let Some(ref atrack) = st.alpha {
                if pset.a_plane.allocate != 0 && a_res != 0 {
                    assert!(atrack.lock().decode_and_upload(a_res, 0, 0, allow_loop),
                        "alpha track unavailable at frame {}", bink.frame_num);
                }
            }
            let cnt = st.decoded_count.fetch_add(1, Ordering::Relaxed) + 1;
            BINK_FRAMES_DECODED.fetch_add(1, Ordering::Relaxed);
            if cnt == 1 {
                *st.first_decode_time.lock() = Some(Instant::now());
                pc_log!(
                    "BinkDoFrame: decoded & uploaded 1st REAL frame of {} ({}x{}, slot={}, y_res={:#x})",
                    st.fp_short,
                    bink.width,
                    bink.height,
                    slot,
                    y_res
                );
            }
        }
    }
    bink.last_frame_num = bink.frame_num;
    let shown = f64::from(bink.frame_num.saturating_sub(1)) * st.frame_period.as_secs_f64();
    st.audio.shown(shown, st.will_loop.load(Ordering::Relaxed));
    st.pacing
        .lock()
        .on_frame_decoded(Instant::now(), st.frame_period);
}

/// Audio track IDs requested by RAGE (`exe+0x0442ed75`: `opts+0x1c` count, `opts+0x20` IDs;
/// empty when RAGE explicitly requests a muted movie).
unsafe fn requested_audio_tracks(opts: *const c_void, flags: u32, hdr4k: &[u8]) -> Vec<u32> {
    if (flags & BINKSNDTRACK) == 0 || opts.is_null() {
        return parse_kb2_track_metas(hdr4k)
            .first()
            .map(|m| vec![m.id])
            .unwrap_or_else(|| vec![0]);
    }
    let p = opts.cast::<u8>();
    let (count, ids) = unsafe {
        (
            p.add(0x1c).cast::<u32>().read_unaligned(),
            p.add(0x20).cast::<*const u32>().read_unaligned(),
        )
    };
    if count == 0 || ids.is_null() {
        return Vec::new();
    }
    (0..count.min(32) as usize)
        .map(|i| unsafe { ids.add(i).read_unaligned() })
        .collect()
}

// =============================================================================
// Native Windows Media Foundation Video Player Entry Points (build-time linked)
// =============================================================================

#[unsafe(no_mangle)]
pub extern "C" fn gta6_pc_video_open(
    name: *const u8,
    opts: *const c_void,
    flags: u32,
) -> *mut BinkHandle {
    let Some(hdr4k) = read_kb2_header_4k(name, flags) else {
        pc_log!("WARN: BinkOpenWithOptions could not read KB2 header (flags={flags:#x})");
        return std::ptr::null_mut();
    };
    if hdr4k.len() < 0x2c || (&hdr4k[0..3] != b"KB2" && &hdr4k[0..3] != b"BIK") {
        pc_log!("WARN: BinkOpenWithOptions non-Bink magic {:02x?}", &hdr4k[..4.min(hdr4k.len())]);
        return std::ptr::null_mut();
    }

    let frames = u32::from_le_bytes(hdr4k[0x08..0x0c].try_into().unwrap()).max(1);
    let width = u32::from_le_bytes(hdr4k[0x14..0x18].try_into().unwrap());
    let height = u32::from_le_bytes(hdr4k[0x18..0x1c].try_into().unwrap());
    let fps_num = u32::from_le_bytes(hdr4k[0x1c..0x20].try_into().unwrap()).max(1);
    let fps_den = u32::from_le_bytes(hdr4k[0x20..0x24].try_into().unwrap()).max(1);
    let kb2_flags = u32::from_le_bytes(hdr4k[0x24..0x28].try_into().unwrap());
    let audio_tracks = u32::from_le_bytes(hdr4k[0x28..0x2c].try_into().unwrap());

    let hash = blake3::hash(&hdr4k);
    let mut fp_hex = String::with_capacity(32);
    for &b in &hash.as_bytes()[..16] {
        use std::fmt::Write as _;
        let _ = write!(&mut fp_hex, "{b:02x}");
    }

    let movies_dir = pc_platform::assets_dir().join("movies_pc");
    let mp4_path = movies_dir.join(format!("{fp_hex}.mp4"));
    if !mp4_path.exists() {
        pc_log!(
            "WARN: BinkOpenWithOptions missing cooked PC MP4 {} ({width}x{height} {frames}f)",
            mp4_path.display()
        );
        return std::ptr::null_mut();
    }

    let has_alpha = (kb2_flags & BINKALPHA) != 0;
    let has_hdr = (kb2_flags & BINKHDR) != 0;
    let alpha = if has_alpha {
        let a_path = movies_dir.join(format!("{fp_hex}.alpha.mp4"));
        a_path.exists().then(|| Mutex::new(LazyMfTrack::new(a_path)))
    } else {
        None
    };

    let mf_tracks = 1u64 + u64::from(alpha.is_some());
    let iyuv_1f_bytes = ((width as u64).saturating_mul(height as u64).saturating_mul(3) / 2)
        .saturating_add(if alpha.is_some() {
            (width as u64).saturating_mul(height as u64).saturating_mul(3) / 2
        } else {
            0
        });
    let period_secs = (fps_den as f64 / fps_num as f64).clamp(1.0 / 240.0, 1.0);
    let audio_ids = if audio_tracks > 0 {
        unsafe { requested_audio_tracks(opts, flags, &hdr4k) }
    } else {
        Vec::new()
    };
    let mut state = Box::new(BinkPlayerState {
        video: Mutex::new(LazyMfTrack::new(mp4_path)),
        alpha,
        audio: MovieAudio::default(),
        d3d_planes: Mutex::new([[0; 5]; 3]),
        fp_short: fp_hex[..12].to_string(),
        paused: AtomicBool::new(false),
        will_loop: AtomicBool::new(false),
        pacing: Mutex::new(BinkPacing::default()),
        frame_period: Duration::from_secs_f64(period_secs),
        has_alpha,
        has_hdr,
        mf_tracks,
        iyuv_1f_bytes,
        decoded_count: AtomicU64::new(0),
        first_decode_time: Mutex::new(None),
    });

    let open_flags = flags | (kb2_flags & (BINKALPHA | BINKHDR));
    let mut handle = Box::new(BinkHandle {
        width,
        height,
        frames,
        frame_num: 1,
        last_frame_num: u32::MAX, // matches GTA VI check at exe+0x2ef33c (`cmp eax, -1`)
        frame_rate: fps_num,
        frame_rate_div: fps_den,
        read_error: 0,
        open_flags,
        _pad0a: [0; 0x14],
        num_tracks: audio_tracks,
        _pad0a2: [0; 0x24],
        color_space: BINK_COLORSPACE_BT601_TV,
        _pad0b: [0; 0x10],
        frame_buffers: std::ptr::null_mut(),
        _pad1: [0; 0x64],
        paused: 0,
        _pad2: [0; 0x100],
        state: std::ptr::null_mut(),
    });
    let bink_ptr: *mut BinkHandle = &mut *handle;
    state.audio = MovieAudio::open(
        &movies_dir.join("audio"),
        &fp_hex,
        &hdr4k,
        &audio_ids,
        bink_ptr.cast(),
    );
    let sounding = state.audio.track_count();
    handle.state = Box::into_raw(state);

    let n = BINK_OPEN_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
    let live = BINK_LIVE_HANDLES.fetch_add(1, Ordering::Relaxed) + 1;
    BINK_LIVE_MF_TRACKS.fetch_add(mf_tracks, Ordering::Relaxed);
    BINK_LIVE_IYUV_FRAME_BYTES.fetch_add(iyuv_1f_bytes, Ordering::Relaxed);
    pc_log!(
        "BinkOpenWithOptions #{n} (live={live}): REAL MF decoder opened {}.mp4 ({width}x{height}, {frames}f @ {:.2}fps, alpha={has_alpha}, audio_tracks={audio_tracks} wanted={audio_ids:?} sounding={sounding})",
        &fp_hex[..12],
        fps_num as f64 / fps_den as f64
    );
    Box::into_raw(handle)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_pc_video_close(bink: *mut BinkHandle) {
    if bink.is_null() {
        return;
    }
    BINK_CLOSE_COUNT.fetch_add(1, Ordering::Relaxed);
    let _ = BINK_LIVE_HANDLES.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |c| {
        Some(c.saturating_sub(1))
    });
    static CLOSE_LOG: AtomicU64 = AtomicU64::new(0);
    let h = unsafe { Box::from_raw(bink) };
    if !h.state.is_null() {
        let mut st = unsafe { Box::from_raw(h.state) };
        let sound = st.audio.close();
        let dec_cnt = st.decoded_count.load(Ordering::Relaxed);
        if dec_cnt > 0 {
            let dur_s = st
                .first_decode_time
                .lock()
                .map(|t| t.elapsed().as_secs_f64())
                .unwrap_or(0.0);
            pc_log!(
                "BinkClose({} {}x{}, last_frame={}/{}, decoded={}, dur={:.3}s, audio_s/realign={:.2?})",
                st.fp_short,
                h.width,
                h.height,
                h.last_frame_num,
                h.frames,
                dec_cnt,
                dur_s,
                sound
            );
        } else if CLOSE_LOG.fetch_add(1, Ordering::Relaxed) < 6 {
            pc_log!("BinkClose({}x{}, last_frame={})", h.width, h.height, h.last_frame_num);
        }
        let _ = BINK_LIVE_MF_TRACKS.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |c| {
            Some(c.saturating_sub(st.mf_tracks))
        });
        let _ = BINK_LIVE_IYUV_FRAME_BYTES.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |c| {
            Some(c.saturating_sub(st.iyuv_1f_bytes))
        });
        drop_bink_state_async(st);
    } else if CLOSE_LOG.fetch_add(1, Ordering::Relaxed) < 6 {
        pc_log!("BinkClose({}x{}, last_frame={})", h.width, h.height, h.last_frame_num);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_pc_video_get_buffers_info(
    bink: *mut BinkHandle,
    info: *mut BinkFrameBuffers,
) {
    if bink.is_null() || info.is_null() {
        return;
    }
    static INFO_LOG: AtomicU64 = AtomicU64::new(0);
    let h = unsafe { &*bink };
    let out = unsafe { &mut *info };

    // Exact match of Bink2Scarlett.dll!BinkGetFrameBuffersInfo (RVA 0x3140..0x3345)
    let ya_w = (h.width + 31) & !31;
    let ya_h = (h.height + 15) & !15;
    out.ya_width = ya_w;
    out.ya_height = ya_h;
    out.crcb_width = ya_w >> 1;
    out.crcb_height = ya_h >> 1;
    out.frame_num = 0;
    out.total_frames = if h.frames <= 1 {
        1
    } else if (h.open_flags & BINKTRIPLEBUFFER) != 0 {
        3
    } else {
        2
    };
    if INFO_LOG.fetch_add(1, Ordering::Relaxed) < 6 {
        pc_log!(
            "BinkGetFrameBuffersInfo({}x{} -> total={}, YA={}x{}, UV={}x{}, reg={})",
            h.width,
            h.height,
            out.total_frames,
            ya_w,
            ya_h,
            out.crcb_width,
            out.crcb_height,
            !h.frame_buffers.is_null()
        );
    }

    if !h.frame_buffers.is_null() {
        let reg = unsafe { &*h.frame_buffers };
        out.frames = reg.frames;
        return;
    }

    out.frames = [BinkFramePlaneSet::default(); 3];
    let has_alpha = if !h.state.is_null() {
        unsafe { (*h.state).has_alpha }
    } else {
        (h.open_flags & BINKALPHA) != 0
    };
    let has_hdr = if !h.state.is_null() {
        unsafe { (*h.state).has_hdr }
    } else {
        (h.open_flags & BINKHDR) != 0
    };

    for i in 0..(out.total_frames as usize).min(3) {
        out.frames[i].y_plane.allocate = 1;
        out.frames[i].cr_plane.allocate = 1;
        out.frames[i].cb_plane.allocate = 1;
        out.frames[i].a_plane.allocate = i32::from(has_alpha);
        out.frames[i].h_plane.allocate = i32::from(has_hdr);
    }
}

/// Replaces `0x0442f760` (`rage::BinkMovie::RegisterPlaneImages`): extracts the real PC
/// `ID3D12Resource*` (`[sga::Image + 0x20]`) of each Y/cR/cB/A/H plane directly without
/// fake UMA `Map`+`Unmap` or CPU-address staging reverse-lookup tables.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_pc_video_register_movie_planes(movie: *mut u8) {
    if movie.is_null() || unsafe { *movie.add(0x198) } != 0 {
        return;
    }
    let bink = unsafe { *(movie.add(0x50) as *const *mut BinkHandle) };
    let fb = unsafe { movie.add(0x58) as *mut BinkFrameBuffers };
    let imgs_base = unsafe { *(movie.add(0x160) as *const *const [*mut u8; 5]) };
    if bink.is_null() || fb.is_null() {
        return;
    }
    let mut d3d_planes = [[0usize; 5]; 3];
    let f = unsafe { &mut *fb };
    let n_slots = (f.total_frames.max(0) as usize).min(3);
    if !imgs_base.is_null() {
        for slot in 0..n_slots {
            let imgs = unsafe { *imgs_base.add(slot) };
            let pset = &mut f.frames[slot];
            let planes = [
                (&mut pset.y_plane, imgs[0], f.ya_width),
                (&mut pset.cr_plane, imgs[1], f.crcb_width),
                (&mut pset.cb_plane, imgs[2], f.crcb_width),
                (&mut pset.a_plane, imgs[3], f.ya_width),
                (&mut pset.h_plane, imgs[4], f.ya_width),
            ];
            for (pi, (bp, img, pitch)) in planes.into_iter().enumerate() {
                if bp.allocate != 0 && !img.is_null() {
                    let res = unsafe { *(img.add(0x20) as *const usize) };
                    d3d_planes[slot][pi] = res;
                    bp.buffer = res as *mut u8;
                    bp.buffer_pitch = pitch;
                }
            }
        }
    }
    static REG_LOG: AtomicU64 = AtomicU64::new(0);
    if REG_LOG.fetch_add(1, Ordering::Relaxed) < 6 {
        pc_log!(
            "BinkRegisterMoviePlanes(total={}, f0.y_res={:#x}, f0.cr_res={:#x}, f0.cb_res={:#x})",
            f.total_frames,
            d3d_planes[0][0],
            d3d_planes[0][1],
            d3d_planes[0][2]
        );
    }
    unsafe {
        if !(*bink).state.is_null() {
            *(*(*bink).state).d3d_planes.lock() = d3d_planes;
        }
        (*bink).open_flags &= !0x100;
        (*bink).frame_buffers = fb;
        *movie.add(0x1b8) = 0;
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_pc_video_do_frame(bink: *mut BinkHandle) {
    decode_current_frame(unsafe { bink.as_mut() }.expect("null RAGE movie handle"));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_pc_video_next_frame(bink: *mut BinkHandle) {
    if bink.is_null() {
        return;
    }
    let h = unsafe { &mut *bink };
    let will_loop = !h.state.is_null() && unsafe { (*h.state).will_loop.load(Ordering::Relaxed) };
    if h.frame_num < h.frames {
        h.frame_num += 1;
    } else if will_loop {
        h.frame_num = 1;
        if !h.state.is_null() {
            let st = unsafe { &*h.state };
            st.video.lock().seek_100ns(0);
            if let Some(ref at) = st.alpha {
                at.lock().seek_100ns(0);
            }
            st.audio.looped();
            st.pacing.lock().reset_deadline();
        }
    }
    if !h.frame_buffers.is_null() {
        let fb = unsafe { &mut *h.frame_buffers };
        let total = (fb.total_frames as u32).max(1);
        fb.frame_num = (fb.frame_num + 1) % total;
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_pc_video_wait(bink: *mut BinkHandle) -> i32 {
    if bink.is_null() {
        return 0;
    }
    let h = unsafe { &*bink };
    if h.state.is_null() {
        return 0;
    }
    let st = unsafe { &*h.state };
    let now = Instant::now();
    if st.paused.load(Ordering::Acquire) {
        let idle_long = st
            .pacing
            .lock()
            .idle_elapsed(now)
            .is_some_and(|d| d >= Duration::from_secs(5));
        if idle_long {
            release_state_idle_tracks(st);
        }
        return 1;
    }
    i32::from(st.pacing.lock().should_wait(now))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_pc_video_goto(bink: *mut BinkHandle, frame: u32, _flags: i32) {
    if bink.is_null() {
        return;
    }
    let h = unsafe { &mut *bink };
    let target = frame.clamp(1, h.frames.max(1));
    h.frame_num = target;
    if !h.state.is_null() {
        let st = unsafe { &*h.state };
        let pos_100ns = ((target.saturating_sub(1) as i64)
            .saturating_mul(10_000_000)
            .saturating_mul(h.frame_rate_div.max(1) as i64))
            / (h.frame_rate.max(1) as i64);
        st.video.lock().seek_100ns(pos_100ns);
        if let Some(ref at) = st.alpha {
            at.lock().seek_100ns(pos_100ns);
        }
        st.audio.seek(f64::from(target.saturating_sub(1)) * st.frame_period.as_secs_f64());
        st.pacing.lock().reset_deadline();
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_pc_video_pause(bink: *mut BinkHandle, pause: i32) -> i32 {
    if bink.is_null() {
        return 0;
    }
    let h = unsafe { &mut *bink };
    let is_paused = pause != 0;
    h.paused = u32::from(is_paused);
    if !h.state.is_null() {
        let st = unsafe { &*h.state };
        let was_paused = st.paused.swap(is_paused, Ordering::AcqRel);
        st.audio.set_paused(is_paused);
        if is_paused {
            release_state_idle_tracks(st);
        } else if was_paused {
            // Only reset the monotonic pacing deadline on a real paused -> resumed transition;
            // redundant unpause calls (pause == 0 while already playing) must NOT clear pacing.
            st.pacing.lock().reset_deadline();
        }
        return i32::from(is_paused);
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_pc_video_set_will_loop(bink: *mut BinkHandle, onoff: i32) {
    if bink.is_null() {
        return;
    }
    let h = unsafe { &*bink };
    if !h.state.is_null() {
        unsafe { (*h.state).will_loop.store(onoff != 0, Ordering::Relaxed) };
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn gta6_pc_video_get_key_frame(_bink: *mut BinkHandle, frame: u32, _flags: i32) -> u32 {
    frame.max(1)
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentProcess() -> *mut c_void;
    fn GetProcessAffinityMask(
        h_process: *mut c_void,
        lp_process_affinity_mask: *mut usize,
        lp_system_affinity_mask: *mut usize,
    ) -> i32;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_pc_video_get_platform_info(_index: i32, out: *mut u8) -> i32 {
    if out.is_null() {
        return 0;
    }
    let (mut proc_mask, mut sys_mask) = (0usize, 0usize);
    let ok = unsafe { GetProcessAffinityMask(GetCurrentProcess(), &mut proc_mask, &mut sys_mask) };
    if ok != 0 {
        unsafe { std::ptr::write_unaligned(out.cast::<u64>(), proc_mask as u64) };
        1
    } else {
        0
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_pc_video_set_file_callbacks(
    open: *const c_void,
    read: *const c_void,
    seek: *const c_void,
    close: *const c_void,
) {
    let mut cbs = OS_CALLBACKS.lock();
    cbs.open = if open.is_null() {
        None
    } else {
        Some(unsafe { std::mem::transmute::<*const c_void, OsOpenFn>(open) })
    };
    cbs.read = if read.is_null() {
        None
    } else {
        Some(unsafe { std::mem::transmute::<*const c_void, OsReadFn>(read) })
    };
    cbs.seek = if seek.is_null() {
        None
    } else {
        Some(unsafe { std::mem::transmute::<*const c_void, OsSeekFn>(seek) })
    };
    cbs.close = if close.is_null() {
        None
    } else {
        Some(unsafe { std::mem::transmute::<*const c_void, OsCloseFn>(close) })
    };
    pc_log!(
        "gta6_pc_video_set_file_callbacks registered (open={open:?}, read={read:?}, seek={seek:?}, close={close:?})"
    );
}

/// In the original Xbox binary, RAGE's movie sound volume callback (`exe+0x00004380`) is a bare
/// `ret`: RAGE's native `audExternalStream` handles distance attenuation, spatialization and TV
/// remote volume directly when consuming the `audRingBuffer`.
#[unsafe(no_mangle)]
pub extern "C" fn gta6_pc_video_set_volume(_bink: *mut BinkHandle, _track: u32, _vol: i32) {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn make_dummy_handle(fps_num: u32, fps_den: u32) -> Box<BinkHandle> {
        let period_secs = (fps_den as f64 / fps_num as f64).clamp(1.0 / 240.0, 1.0);
        let state = Box::new(BinkPlayerState {
            video: Mutex::new(LazyMfTrack::new(PathBuf::new())),
            alpha: None,
            audio: MovieAudio::default(),
            d3d_planes: Mutex::new([[0; 5]; 3]),
            fp_short: "test12345678".to_string(),
            paused: AtomicBool::new(false),
            will_loop: AtomicBool::new(false),
            pacing: Mutex::new(BinkPacing::default()),
            frame_period: Duration::from_secs_f64(period_secs),
            has_alpha: false,
            has_hdr: false,
            mf_tracks: 1,
            iyuv_1f_bytes: 0,
            decoded_count: AtomicU64::new(0),
            first_decode_time: Mutex::new(None),
        });
        Box::new(BinkHandle {
            width: 3840,
            height: 2160,
            frames: 450,
            frame_num: 1,
            last_frame_num: u32::MAX,
            frame_rate: fps_num,
            frame_rate_div: fps_den,
            read_error: 0,
            open_flags: 0,
            _pad0a: [0; 0x14],
            num_tracks: 0,
            _pad0a2: [0; 0x24],
            color_space: BINK_COLORSPACE_BT601_TV,
            _pad0b: [0; 0x10],
            frame_buffers: std::ptr::null_mut(),
            _pad1: [0; 0x64],
            paused: 0,
            _pad2: [0; 0x100],
            state: Box::into_raw(state),
        })
    }

    #[test]
    fn bink_handle_paused_offset_and_redundant_unpause_preserves_pacing() {
        assert_eq!(std::mem::offset_of!(BinkHandle, color_space), 0x60);
        assert_eq!(std::mem::offset_of!(BinkHandle, frame_buffers), 0xb0);
        assert_eq!(std::mem::offset_of!(BinkHandle, paused), 0x11c);
        assert_eq!(std::mem::offset_of!(BinkHandle, state), 0x220);

        let mut h = make_dummy_handle(30, 1);
        let ptr: *mut BinkHandle = &mut *h;
        assert_eq!(h.paused, 0);
        // Verify raw byte offset +0x11c reads as 0 before pause and 1 after pause.
        unsafe {
            let paused_field = (ptr as *const u8).add(0x11c).cast::<u32>();
            assert_eq!(*paused_field, 0);

            // Simulate frame 1 just decoded -> BinkWait must return 1 (wait ~33.3 ms).
            let st = &*h.state;
            st.pacing
                .lock()
                .on_frame_decoded(Instant::now(), st.frame_period);
            assert_eq!(gta6_pc_video_wait(ptr), 1);

            // Redundant unpause (pause == 0 while already playing) must NOT clear pacing!
            assert_eq!(gta6_pc_video_pause(ptr, 0), 0);
            assert_eq!(*paused_field, 0);
            assert_eq!(
                gta6_pc_video_wait(ptr),
                1,
                "redundant pause(0) must not clear frame pacing deadline"
            );

            // Real pause -> BINK.Paused (+0x11c) == 1, BinkWait returns 1.
            assert_eq!(gta6_pc_video_pause(ptr, 1), 1);
            assert_eq!(*paused_field, 1);
            assert_eq!(gta6_pc_video_wait(ptr), 1);

            // Real resume (paused -> unpaused) resets deadline so next frame renders immediately.
            assert_eq!(gta6_pc_video_pause(ptr, 0), 0);
            assert_eq!(*paused_field, 0);
            assert_eq!(gta6_pc_video_wait(ptr), 0);

            drop(Box::from_raw(h.state));
            h.state = std::ptr::null_mut();
        }
    }

    #[test]
    fn bink_monotonic_pacing_450f_at_30fps_takes_15s_without_drift() {
        let period = Duration::from_secs_f64(1.0 / 30.0);
        let render_step = Duration::from_micros(6_060); // ~165 fps game loop
        let t0 = Instant::now();
        let mut now = t0;
        let mut p = BinkPacing::default();
        let mut decoded = 0u32;
        while decoded < 450 {
            if !p.should_wait(now) {
                p.on_frame_decoded(now, period);
                decoded += 1;
                if decoded == 450 {
                    break;
                }
            }
            now += render_step;
        }
        let elapsed_s = now.duration_since(t0).as_secs_f64();
        // Frame 1 at t=0, frame 450 at 449/30 = 14.9667s (within 1 render frame).
        assert!(
            (14.95..=15.05).contains(&elapsed_s),
            "expected ~14.97s for 450 frames @ 30fps, got {elapsed_s:.4}s"
        );

        // Stall > 1 period (e.g. 500 ms hitch) must clamp deadline so playback does not fast-forward.
        let after_stall = now + Duration::from_millis(500);
        p.on_frame_decoded(after_stall, period);
        assert!(
            p.should_wait(after_stall + Duration::from_millis(20)),
            "after stall clamp, next frame must still wait ~33.3ms instead of bursting"
        );
        assert!(!p.should_wait(after_stall + Duration::from_millis(34)));
    }

    #[test]
    fn audio_tracks_follow_rage_open_options() {
        let ids = [3u32, 1];
        let mut opts = [0u8; 0x30];
        opts[0x1c..0x20].copy_from_slice(&2u32.to_le_bytes());
        opts[0x20..0x28].copy_from_slice(&(ids.as_ptr() as u64).to_le_bytes());
        let p = opts.as_ptr().cast::<c_void>();
        let mut hdr = vec![0u8; 0x3c];
        hdr[0..4].copy_from_slice(b"KB2n");
        hdr[0x28..0x2c].copy_from_slice(&1u32.to_le_bytes());
        hdr[0x34..0x38].copy_from_slice(&(48_000u32 | (1 << 29)).to_le_bytes());
        hdr[0x38..0x3c].copy_from_slice(&5u32.to_le_bytes());
        unsafe {
            assert_eq!(requested_audio_tracks(p, BINKSNDTRACK, &hdr), [3, 1]);
            assert_eq!(requested_audio_tracks(p, 0, &hdr), [5]);
            assert_eq!(requested_audio_tracks(std::ptr::null(), BINKSNDTRACK, &hdr), [5]);
            opts[0x1c..0x20].copy_from_slice(&0u32.to_le_bytes());
            opts[0x20..0x28].copy_from_slice(&0u64.to_le_bytes());
            assert!(requested_audio_tracks(p, BINKSNDTRACK, &hdr).is_empty());
        }
    }
}
