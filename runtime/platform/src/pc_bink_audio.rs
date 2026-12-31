//! Native PC Movie Audio Engine: streams offline-extracted movie audio
//! (`assets/movies_pc/audio/<fp16>.a<track_id>.m4a` via Windows Media Foundation AAC-LC, with
//! `.wav` fallback) directly into RAGE's native `audRingBuffer` (`0x04ee9870`/`0x04ee9ae0`/
//! `0x04e64f00`/`0x04ee9b80`) and exposes slots to RAGE's audio mixer via build-time replaced
//! `gta6_pc_movie_audio_lookup` (`exe+0x00a104b0`).
//!
//! Pure native design invariants:
//! - ZERO `Bink2Scarlett.dll` runtime dependency.
//! - ZERO `BINKSND` (`0x1c0`) callback emulation, ZERO `exe+0x01a9b300`, ZERO `BinkAlloc`/`BinkFree`
//!   192 KiB double-copy staging buffers, ZERO `BinkHandle` (`0x800`) struct bloat.
//! - Permanent 64-slot static pool (`SlotPool`) so RAGE's audio thread (`0x009efd90`/`0x009f00c0`)
//!   can NEVER observe use-after-free even on concurrent close.
//! - Background MTA thread (`pc-movie-audio`) performs all file I/O and AAC decoding with ZERO
//!   locks held; `audRingBuffer::Write` / `Reset` hold only a microsecond per-slot generation lock.

use std::cell::UnsafeCell;
use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::core::{GUID, HSTRING};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
};

use crate::pc_log;

// =============================================================================
// RAGE Native `audRingBuffer` & Movie Audio Slot ABI (game_scarlett_master.exe v1.0.2.1)
// =============================================================================

const RVA_AUD_RING_CTOR: usize = 0x04ee_9870;
const RVA_AUD_RING_INIT: usize = 0x04ee_9ae0;
const RVA_AUD_RING_RESET: usize = 0x04ee_9b80;
const RVA_AUD_RING_WRITE: usize = 0x04e6_4f00;

/// Exact 0x60-byte `rage::audRingBuffer` layout (verified against `0x04ee9870`, `0x04ee9ae0`,
/// `0x04ee9b80`, `0x04e64f00`, `0x05267620`, `0x009efd90`).
#[repr(C, align(16))]
pub struct RageAudRingBuffer {
    pub raw: [u8; 0x60],
}
const _: () = assert!(std::mem::size_of::<RageAudRingBuffer>() == 0x60);

/// Exact 0x18-byte movie audio slot layout read by `0x009f00f3` (`CVideoPlayerAudio::Start`) and
/// `0x009efdb0` (`CVideoPlayerAudio::Update`).
#[repr(C)]
pub struct RageMovieAudioSlot {
    pub ring: *mut RageAudRingBuffer, // +0x00
    pub key: *mut c_void,             // +0x08 (`bink` handle key)
    pub channels: u32,                // +0x10
    pub sample_rate: u32,             // +0x14
}
const _: () = assert!(std::mem::size_of::<RageMovieAudioSlot>() == 0x18);
const _: () = assert!(std::mem::offset_of!(RageMovieAudioSlot, channels) == 0x10);
const _: () = assert!(std::mem::offset_of!(RageMovieAudioSlot, sample_rate) == 0x14);

type AudRingCtorFn = unsafe extern "system" fn(*mut RageAudRingBuffer) -> *mut RageAudRingBuffer;
type AudRingInitFn = unsafe extern "system" fn(*mut RageAudRingBuffer, *mut u8, u64, u8, u32);
type AudRingResetFn = unsafe extern "system" fn(*mut RageAudRingBuffer);
type AudRingWriteFn =
    unsafe extern "system" fn(*mut RageAudRingBuffer, *const u8, u32, u32, u8) -> u32;

/// Permanent pool size (8x Xbox's 8-slot global table at `0x09dc6320`).
const POOL_CAP: usize = 64;
/// Fixed backing PCM capacity per lazily-allocated slot (supports up to 192 kHz stereo 1/8 s).
const MAX_RING_BYTES: usize = 65_536;
/// Audio write-ahead target relative to currently displayed video frame.
const LEAD_MS: u64 = 220;
/// If video stalls this long while ring is full, realign on resume.
const RING_DRY: Duration = Duration::from_millis(75);
/// Background feeder poll cadence while at least one movie has active sound.
const FEED_INTERVAL: Duration = Duration::from_millis(8);
/// Release idle MF decoder handles after being paused this long.
const PAUSED_REAP_AFTER: Duration = Duration::from_secs(2);

const MIN_VALID_M4A_BYTES: u64 = 256;
const WAV_HEADER: u64 = 44;

/// Abstract ring operations so unit tests exercise the exact production `Feeder` & `SlotPool`
/// without requiring `game_scarlett_master.exe` to be mapped in the test process.
#[derive(Clone, Copy)]
struct RingOps {
    init: unsafe fn(*mut RageAudRingBuffer, *mut u8, usize),
    reset: unsafe fn(*mut RageAudRingBuffer),
    bytes_avail: unsafe fn(*const RageAudRingBuffer) -> usize,
    write: unsafe fn(*mut RageAudRingBuffer, &[u8]) -> usize,
}

#[inline]
fn exe_base() -> usize {
    unsafe { GetModuleHandleW(std::ptr::null()) as usize }
}

unsafe fn rage_ring_init(ring: *mut RageAudRingBuffer, buf: *mut u8, cap: usize) {
    let base = exe_base();
    if base == 0 {
        return;
    }
    unsafe {
        let ctor: AudRingCtorFn = std::mem::transmute(base + RVA_AUD_RING_CTOR);
        let init: AudRingInitFn = std::mem::transmute(base + RVA_AUD_RING_INIT);
        ctor(ring);
        init(ring, buf, cap as u64, 1, 1);
        // Set refcount (`+0x58`) = 1 to match RAGE invariant.
        ring.cast::<u8>().add(0x58).cast::<i32>().write_unaligned(1);
    }
}

unsafe fn rage_ring_reset(ring: *mut RageAudRingBuffer) {
    let base = exe_base();
    if base == 0 {
        return;
    }
    unsafe {
        let reset: AudRingResetFn = std::mem::transmute(base + RVA_AUD_RING_RESET);
        reset(ring);
    }
}

unsafe fn rage_ring_bytes_avail(ring: *const RageAudRingBuffer) -> usize {
    // Inline stream[0].bytes_avail sits at `ring + 0x48` (read lock-free by `0x009efde5`).
    unsafe {
        let p = ring.cast::<u8>().add(0x48).cast::<AtomicU32>();
        (*p).load(Ordering::Acquire) as usize
    }
}

unsafe fn rage_ring_write(ring: *mut RageAudRingBuffer, data: &[u8]) -> usize {
    let base = exe_base();
    if base == 0 || data.is_empty() {
        return 0;
    }
    unsafe {
        let write: AudRingWriteFn = std::mem::transmute(base + RVA_AUD_RING_WRITE);
        write(ring, data.as_ptr(), data.len() as u32, 0, 1) as usize
    }
}

const RAGE_RING_OPS: RingOps = RingOps {
    init: rage_ring_init,
    reset: rage_ring_reset,
    bytes_avail: rage_ring_bytes_avail,
    write: rage_ring_write,
};

// =============================================================================
// Permanent UAF-Free 64-Slot Registry (`gta6_pc_movie_audio_lookup`)
// =============================================================================

struct SlotEntry {
    abi: UnsafeCell<RageMovieAudioSlot>,
    ring: UnsafeCell<RageAudRingBuffer>,
    /// Lazily allocated once on first use of this slot and never freed (guarantees zero UAF).
    storage: UnsafeCell<Option<Box<[u8; MAX_RING_BYTES]>>>,
    /// `0` when inactive; `bink as usize` when registered.
    key: AtomicUsize,
    /// Serializes microsecond ring writes & close/reset; NEVER held across file I/O or decoding.
    writer_lock: Mutex<SlotWriteState>,
}
unsafe impl Send for SlotEntry {}
unsafe impl Sync for SlotEntry {}

struct SlotWriteState {
    generation: u64,
    cap_bytes: usize,
    ops: RingOps,
    initialized: bool,
}

impl SlotEntry {
    fn new() -> Self {
        Self {
            abi: UnsafeCell::new(RageMovieAudioSlot {
                ring: std::ptr::null_mut(),
                key: std::ptr::null_mut(),
                channels: 0,
                sample_rate: 0,
            }),
            ring: UnsafeCell::new(RageAudRingBuffer { raw: [0u8; 0x60] }),
            storage: UnsafeCell::new(None),
            key: AtomicUsize::new(0),
            writer_lock: Mutex::new(SlotWriteState {
                generation: 0,
                cap_bytes: 0,
                ops: RAGE_RING_OPS,
                initialized: false,
            }),
        }
    }
}

struct SlotPool {
    slots: Box<[SlotEntry; POOL_CAP]>,
    free_fifo: Mutex<VecDeque<usize>>,
    active_count: AtomicUsize,
}

impl SlotPool {
    fn new() -> Self {
        let slots: Box<[SlotEntry; POOL_CAP]> = (0..POOL_CAP)
            .map(|_| SlotEntry::new())
            .collect::<Vec<_>>()
            .into_boxed_slice()
            .try_into()
            .ok()
            .unwrap();
        let free_fifo = Mutex::new((0..POOL_CAP).collect());
        Self {
            slots,
            free_fifo,
            active_count: AtomicUsize::new(0),
        }
    }

    fn allocate(
        &self,
        key: usize,
        channels: u32,
        sample_rate: u32,
        cap_bytes: usize,
        ops: RingOps,
    ) -> Option<(usize, u64)> {
        let idx = self.free_fifo.lock().pop_front()?;
        let slot = &self.slots[idx];
        let cap = cap_bytes.clamp(64, MAX_RING_BYTES);
        let generation = {
            let mut ws = slot.writer_lock.lock();
            ws.generation = ws.generation.wrapping_add(1).max(1);
            ws.cap_bytes = cap;
            ws.ops = ops;
            unsafe {
                let stor = &mut *slot.storage.get();
                let buf = stor.get_or_insert_with(|| Box::new([0u8; MAX_RING_BYTES]));
                (ops.init)(slot.ring.get(), buf.as_mut_ptr(), cap);
                *slot.abi.get() = RageMovieAudioSlot {
                    ring: slot.ring.get(),
                    key: key as *mut c_void,
                    channels,
                    sample_rate,
                };
            }
            ws.initialized = true;
            ws.generation
        };
        // Publish slot to lock-free `gta6_pc_movie_audio_lookup` readers.
        self.active_count.fetch_add(1, Ordering::AcqRel);
        slot.key.store(key, Ordering::Release);
        Some((idx, generation))
    }

    fn lookup(&self, key: usize) -> *mut RageMovieAudioSlot {
        if key == 0 || self.active_count.load(Ordering::Acquire) == 0 {
            return std::ptr::null_mut();
        }
        for slot in self.slots.iter() {
            if slot.key.load(Ordering::Acquire) == key {
                return slot.abi.get();
            }
        }
        std::ptr::null_mut()
    }

    fn reset_if_gen(&self, idx: usize, expected_gen: u64) {
        let slot = &self.slots[idx];
        let ws = slot.writer_lock.lock();
        if ws.generation == expected_gen && ws.initialized {
            unsafe { (ws.ops.reset)(slot.ring.get()) };
        }
    }

    fn free_bytes_if_gen(&self, idx: usize, expected_gen: u64) -> Option<usize> {
        let slot = &self.slots[idx];
        let ws = slot.writer_lock.lock();
        if ws.generation != expected_gen || !ws.initialized {
            return None;
        }
        let avail = unsafe { (ws.ops.bytes_avail)(slot.ring.get()) };
        Some(ws.cap_bytes.saturating_sub(avail))
    }

    fn write_if_gen(&self, idx: usize, expected_gen: u64, pcm: &[u8]) -> usize {
        if pcm.is_empty() {
            return 0;
        }
        let slot = &self.slots[idx];
        let ws = slot.writer_lock.lock();
        if ws.generation != expected_gen || !ws.initialized {
            return 0;
        }
        let avail = unsafe { (ws.ops.bytes_avail)(slot.ring.get()) };
        let free = ws.cap_bytes.saturating_sub(avail);
        if free < pcm.len() {
            return 0;
        }
        unsafe { (ws.ops.write)(slot.ring.get(), pcm) }
    }

    fn release(&self, idx: usize, expected_gen: u64) {
        let slot = &self.slots[idx];
        // Unpublish first so no new audio tick picks up this slot.
        let prev = slot.key.swap(0, Ordering::AcqRel);
        if prev != 0 {
            self.active_count.fetch_sub(1, Ordering::AcqRel);
        }
        {
            let mut ws = slot.writer_lock.lock();
            if ws.generation == expected_gen {
                ws.generation = ws.generation.wrapping_add(1);
                if ws.initialized {
                    unsafe { (ws.ops.reset)(slot.ring.get()) };
                }
            }
        }
        // Push to tail of FIFO queue so the slot cools down across dozens of opens before reuse.
        self.free_fifo.lock().push_back(idx);
    }
}

fn slot_pool() -> &'static SlotPool {
    static POOL: OnceLock<SlotPool> = OnceLock::new();
    POOL.get_or_init(SlotPool::new)
}

/// Replaces RAGE `0x00a104b0` (and its thunk `0x00a104a0`) at build time via `pe_relinker`.
/// Lock-free, wait-free lookup of the native PC `audRingBuffer` slot for a movie handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_pc_movie_audio_lookup(bink: *mut c_void) -> *mut RageMovieAudioSlot {
    if bink.is_null() {
        return std::ptr::null_mut();
    }
    slot_pool().lookup(bink as usize)
}

// =============================================================================
// KB2/BIK Header Track Metadata & Cached Audio Catalog (Zero Syscalls on Open)
// =============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Kb2TrackMeta {
    pub id: u32,
    pub rate: u32,
    pub channels: u32,
}

/// Parses audio track `(id, rate, channels)` directly from the already-loaded 4 KiB KB2/BIK header.
pub fn parse_kb2_track_metas(hdr: &[u8]) -> Vec<Kb2TrackMeta> {
    if hdr.len() < 0x30 {
        return Vec::new();
    }
    let table_off = if &hdr[0..3] == b"KB2" {
        0x30usize
    } else if &hdr[0..3] == b"BIK" {
        0x2cusize
    } else {
        return Vec::new();
    };
    let nt = u32::from_le_bytes(hdr[0x28..0x2c].try_into().unwrap()) as usize;
    if nt == 0 || nt > 32 {
        return Vec::new();
    }
    let need = table_off + nt * 12;
    if hdr.len() < need {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(nt);
    let flags_off = table_off + nt * 4;
    let ids_off = table_off + nt * 8;
    for i in 0..nt {
        let fl = u32::from_le_bytes(hdr[flags_off + i * 4..flags_off + (i + 1) * 4].try_into().unwrap());
        let id = u32::from_le_bytes(hdr[ids_off + i * 4..ids_off + (i + 1) * 4].try_into().unwrap());
        let rate = fl & 0xffff;
        let channels = ((fl >> 29) & 1) + 1;
        if (8_000..=192_000).contains(&rate) && (1..=2).contains(&channels) {
            out.push(Kb2TrackMeta { id, rate, channels });
        }
    }
    out
}

#[derive(Clone, Debug)]
enum AudioFile {
    M4a(PathBuf),
    Wav(PathBuf),
}

impl AudioFile {
    fn path(&self) -> &Path {
        match self {
            Self::M4a(p) | Self::Wav(p) => p,
        }
    }
}

/// Process-wide cache of `assets/movies_pc/audio/` so probe opens & silent movies do zero syscalls.
struct AudioCatalog {
    dir: PathBuf,
    entries: HashMap<(String, u32), AudioFile>,
}

impl AudioCatalog {
    fn scan(dir: &Path) -> Self {
        let mut entries = HashMap::new();
        if let Ok(rd) = std::fs::read_dir(dir) {
            for ent in rd.flatten() {
                let fname = ent.file_name();
                let Some(name) = fname.to_str() else { continue };
                let Ok(meta) = ent.metadata() else { continue };
                if !meta.is_file() {
                    continue;
                }
                let (stem, is_m4a) = if let Some(s) = name.strip_suffix(".m4a") {
                    if s.ends_with(".tmp") || meta.len() < MIN_VALID_M4A_BYTES {
                        continue;
                    }
                    (s, true)
                } else if let Some(s) = name.strip_suffix(".wav") {
                    if s.ends_with(".tmp") || meta.len() <= WAV_HEADER {
                        continue;
                    }
                    (s, false)
                } else {
                    continue;
                };
                let Some((fp, id_str)) = stem.rsplit_once(".a") else { continue };
                let Ok(tid) = id_str.parse::<u32>() else { continue };
                let key = (fp.to_ascii_lowercase(), tid);
                // Prefer compact `.m4a` over legacy `.wav` if both happen to exist.
                if is_m4a || !entries.contains_key(&key) {
                    let path = ent.path();
                    entries.insert(key, if is_m4a { AudioFile::M4a(path) } else { AudioFile::Wav(path) });
                }
            }
        }
        Self { dir: dir.to_path_buf(), entries }
    }

    fn lookup(&self, fp: &str, id: u32) -> Option<AudioFile> {
        self.entries.get(&(fp.to_ascii_lowercase(), id)).cloned()
    }
}

fn lookup_audio_file(dir: &Path, fp: &str, id: u32) -> Option<AudioFile> {
    static CATALOG: OnceLock<Mutex<Option<AudioCatalog>>> = OnceLock::new();
    let mut guard = CATALOG.get_or_init(|| Mutex::new(None)).lock();
    let needs_scan = match guard.as_ref() {
        Some(c) => c.dir != dir,
        None => true,
    };
    if needs_scan {
        *guard = Some(AudioCatalog::scan(dir));
    }
    guard.as_ref().and_then(|c| c.lookup(fp, id))
}

/// Direct path lookup helper used by tests (bypasses static catalog cache).
fn resolve_direct_audio_file(dir: &Path, fp: &str, id: u32) -> Option<AudioFile> {
    let m4a = dir.join(format!("{fp}.a{id}.m4a"));
    if std::fs::metadata(&m4a).is_ok_and(|m| m.is_file() && m.len() >= MIN_VALID_M4A_BYTES) {
        return Some(AudioFile::M4a(m4a));
    }
    let wav = dir.join(format!("{fp}.a{id}.wav"));
    if std::fs::metadata(&wav).is_ok_and(|m| m.is_file() && m.len() > WAV_HEADER) {
        return Some(AudioFile::Wav(wav));
    }
    None
}

// =============================================================================
// Background-Thread Audio Decoders (Windows MF AAC-LC `.m4a` + `.wav` Fallback)
// =============================================================================

struct WavDecoder {
    file: File,
    rate: u32,
    channels: u32,
    len_bytes: u64,
    pos_bytes: u64,
}

impl WavDecoder {
    fn open(path: &Path) -> std::io::Result<Self> {
        let mut file = File::open(path)?;
        let mut h = [0u8; WAV_HEADER as usize];
        file.read_exact(&mut h)?;
        let u32_at = |o: usize| u32::from_le_bytes(h[o..o + 4].try_into().unwrap());
        let u16_at = |o: usize| u16::from_le_bytes(h[o..o + 2].try_into().unwrap());
        let (channels, rate, data) = (u32::from(u16_at(22)), u32_at(24), u64::from(u32_at(40)));
        let valid = &h[..4] == b"RIFF"
            && &h[8..16] == b"WAVEfmt "
            && u16_at(20) == 1
            && u16_at(34) == 16
            && &h[36..40] == b"data"
            && (1..=8).contains(&channels)
            && (8_000..=192_000).contains(&rate)
            && file.metadata()?.len() >= WAV_HEADER + data;
        if !valid {
            return Err(std::io::Error::other("invalid PCM WAV movie audio"));
        }
        let block = u64::from(channels * 2);
        let len_bytes = data - data % block;
        Ok(Self { file, rate, channels, len_bytes, pos_bytes: 0 })
    }

    fn seek_bytes(&mut self, byte_pos: u64) -> std::io::Result<()> {
        let block = u64::from(self.channels * 2);
        let aligned = (byte_pos - byte_pos % block).min(self.len_bytes);
        self.pos_bytes = aligned;
        Ok(())
    }

    fn read_pcm(&mut self, out: &mut [u8], looping: bool) -> std::io::Result<(usize, bool)> {
        if self.len_bytes == 0 {
            out.fill(0);
            return Ok((0, true));
        }
        let mut done = 0usize;
        let mut hit_eof = false;
        while done < out.len() {
            if self.pos_bytes >= self.len_bytes {
                if looping {
                    self.pos_bytes = 0;
                } else {
                    hit_eof = true;
                    break;
                }
            }
            let n = (self.len_bytes - self.pos_bytes).min((out.len() - done) as u64) as usize;
            self.file.seek(SeekFrom::Start(WAV_HEADER + self.pos_bytes))?;
            self.file.read_exact(&mut out[done..done + n])?;
            self.pos_bytes += n as u64;
            done += n;
        }
        if done < out.len() {
            out[done..].fill(0);
        }
        Ok((done, hit_eof))
    }
}

/// Native Windows Media Foundation AAC-LC `.m4a` -> 16-bit PCM streaming decoder.
/// Lives exclusively on the `pc-movie-audio` MTA thread and is lazily dropped while paused.
struct MfAacDecoder {
    reader: IMFSourceReader,
    rate: u32,
    block: u64,
    len_bytes: u64,
    exact_len: bool,
    pos_bytes: u64,
    stash: Vec<u8>,
    stash_pos: usize,
    skip_until_byte: Option<u64>,
    eof: bool,
}

impl MfAacDecoder {
    fn open(path: &Path, expected_rate: u32, expected_channels: u32) -> std::io::Result<Self> {
        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            if hr.0 != 0x8001_0106_u32 as i32 && hr.is_err() {
                return Err(std::io::Error::other(format!("CoInitializeEx: {hr:?}")));
            }
            let _ = MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET);

            let wide = HSTRING::from(path.as_os_str());
            let reader = MFCreateSourceReaderFromURL(&wide, None)
                .map_err(|e| std::io::Error::other(format!("MFCreateSourceReaderFromURL: {e:?}")))?;
            let _ = reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false);
            reader
                .SetStreamSelection(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32, true)
                .map_err(|e| std::io::Error::other(format!("SetStreamSelection(audio): {e:?}")))?;

            let mt = MFCreateMediaType()
                .map_err(|e| std::io::Error::other(format!("MFCreateMediaType: {e:?}")))?;
            mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                .map_err(|e| std::io::Error::other(format!("SetGUID(Audio): {e:?}")))?;
            mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)
                .map_err(|e| std::io::Error::other(format!("SetGUID(PCM): {e:?}")))?;
            mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
                .map_err(|e| std::io::Error::other(format!("SetUINT32(16bit): {e:?}")))?;
            if (8_000..=192_000).contains(&expected_rate) {
                let _ = mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, expected_rate);
            }
            if (1..=2).contains(&expected_channels) {
                let _ = mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, expected_channels);
            }
            reader
                .SetCurrentMediaType(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32, None, &mt)
                .map_err(|e| std::io::Error::other(format!("SetCurrentMediaType(PCM): {e:?}")))?;

            let cur = reader
                .GetCurrentMediaType(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32)
                .map_err(|e| std::io::Error::other(format!("GetCurrentMediaType: {e:?}")))?;
            let rate = cur.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND).unwrap_or(expected_rate.max(48_000));
            let channels = cur.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS).unwrap_or(expected_channels.max(2));
            let block = u64::from(channels * 2);

            let dur_100ns = reader
                .GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION)
                .ok()
                .and_then(|pv| {
                    u64::try_from(&pv)
                        .ok()
                        .or_else(|| i64::try_from(&pv).ok().map(|v| v.max(0) as u64))
                })
                .unwrap_or(0);
            let len_bytes = ((u128::from(dur_100ns) * u128::from(rate)) / 10_000_000) as u64 * block;

            Ok(Self {
                reader,
                rate,
                block,
                len_bytes: len_bytes.max(block),
                exact_len: false,
                pos_bytes: 0,
                stash: Vec::with_capacity(32_768),
                stash_pos: 0,
                skip_until_byte: None,
                eof: false,
            })
        }
    }

    fn seek_bytes(&mut self, byte_pos: u64) -> std::io::Result<()> {
        let aligned = byte_pos - byte_pos % self.block;
        let clamped = if self.exact_len { aligned.min(self.len_bytes) } else { aligned };
        let avail = self.stash.len().saturating_sub(self.stash_pos) as u64;
        if clamped >= self.pos_bytes && clamped <= self.pos_bytes + avail {
            let delta = (clamped - self.pos_bytes) as usize;
            self.stash_pos += delta;
            self.pos_bytes = clamped;
            self.eof = false;
            return Ok(());
        }
        let samples = clamped / self.block;
        let pos_100ns = ((u128::from(samples) * 10_000_000) / u128::from(self.rate)) as i64;
        unsafe {
            let pv = PROPVARIANT::from(pos_100ns.max(0));
            self.reader
                .SetCurrentPosition(&GUID::zeroed(), &pv)
                .map_err(|e| std::io::Error::other(format!("SetCurrentPosition({pos_100ns}): {e:?}")))?;
        }
        self.stash.clear();
        self.stash_pos = 0;
        self.pos_bytes = clamped;
        self.skip_until_byte = (clamped > 0).then_some(clamped);
        self.eof = false;
        Ok(())
    }

    fn refill_stash(&mut self) -> std::io::Result<bool> {
        self.stash.clear();
        self.stash_pos = 0;
        loop {
            let mut flags = 0u32;
            let mut timestamp = 0i64;
            let mut sample_opt: Option<IMFSample> = None;
            unsafe {
                self.reader
                    .ReadSample(
                        MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32,
                        0,
                        None,
                        Some(&mut flags),
                        Some(&mut timestamp),
                        Some(&mut sample_opt),
                    )
                    .map_err(|e| std::io::Error::other(format!("ReadSample(audio): {e:?}")))?;
            }
            if (flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
                self.eof = true;
                if self.pos_bytes > 0 {
                    self.len_bytes = self.pos_bytes;
                    self.exact_len = true;
                }
                return Ok(false);
            }
            let Some(sample) = sample_opt else { continue };
            let buf = unsafe { sample.ConvertToContiguousBuffer() }
                .map_err(|e| std::io::Error::other(format!("ConvertToContiguousBuffer: {e:?}")))?;
            let mut ptr = std::ptr::null_mut();
            let mut cur_len = 0u32;
            unsafe { buf.Lock(&mut ptr, None, Some(&mut cur_len)) }
                .map_err(|e| std::io::Error::other(format!("IMFMediaBuffer::Lock: {e:?}")))?;
            let valid = (cur_len as usize) - (cur_len as usize % self.block as usize);
            if valid > 0 && !ptr.is_null() {
                let bytes = unsafe { std::slice::from_raw_parts(ptr, valid) };
                let mut start = 0usize;
                if let Some(target) = self.skip_until_byte.take() {
                    let ts_pos = if timestamp > 0 {
                        ((u128::from(timestamp as u64) * u128::from(self.rate)) / 10_000_000) as u64
                            * self.block
                    } else {
                        0
                    };
                    if ts_pos < target {
                        let skip = (target - ts_pos) as usize;
                        if skip >= valid {
                            unsafe { let _ = buf.Unlock(); }
                            self.skip_until_byte = Some(target);
                            continue;
                        }
                        start = skip - (skip % self.block as usize);
                    }
                }
                self.stash.extend_from_slice(&bytes[start..]);
            }
            unsafe { let _ = buf.Unlock(); }
            if !self.stash.is_empty() {
                return Ok(true);
            }
        }
    }

    fn read_pcm(&mut self, out: &mut [u8], looping: bool) -> std::io::Result<(usize, bool)> {
        let mut done = 0usize;
        let mut hit_eof = false;
        while done < out.len() {
            if self.stash_pos < self.stash.len() {
                let take = (self.stash.len() - self.stash_pos).min(out.len() - done);
                out[done..done + take].copy_from_slice(&self.stash[self.stash_pos..self.stash_pos + take]);
                self.stash_pos += take;
                self.pos_bytes += take as u64;
                done += take;
                continue;
            }
            if !self.refill_stash()? {
                if looping && self.len_bytes > 0 {
                    self.seek_bytes(0)?;
                    // Guard against empty/corrupt file spinning infinitely on loop.
                    if !self.refill_stash()? {
                        hit_eof = true;
                        break;
                    }
                } else {
                    hit_eof = true;
                    break;
                }
            }
        }
        if done < out.len() {
            out[done..].fill(0);
        }
        Ok((done, hit_eof))
    }
}

enum AudioDecoder {
    M4a(MfAacDecoder),
    Wav(WavDecoder),
}

impl AudioDecoder {
    fn open(file: &AudioFile, rate: u32, channels: u32) -> std::io::Result<Self> {
        match file {
            AudioFile::M4a(p) => Ok(Self::M4a(MfAacDecoder::open(p, rate, channels)?)),
            AudioFile::Wav(p) => Ok(Self::Wav(WavDecoder::open(p)?)),
        }
    }

    fn len_bytes(&self) -> u64 {
        match self {
            Self::M4a(d) => d.len_bytes,
            Self::Wav(d) => d.len_bytes,
        }
    }

    fn pos_bytes(&self) -> u64 {
        match self {
            Self::M4a(d) => d.pos_bytes,
            Self::Wav(d) => d.pos_bytes,
        }
    }

    fn seek_bytes(&mut self, byte_pos: u64) -> std::io::Result<()> {
        match self {
            Self::M4a(d) => d.seek_bytes(byte_pos),
            Self::Wav(d) => d.seek_bytes(byte_pos),
        }
    }

    fn read_pcm(&mut self, out: &mut [u8], looping: bool) -> std::io::Result<(usize, bool)> {
        match self {
            Self::M4a(d) => d.read_pcm(out, looping),
            Self::Wav(d) => d.read_pcm(out, looping),
        }
    }
}

// =============================================================================
// Lock-Free Game-Thread -> Background Feeder Control Plane
// =============================================================================

#[derive(Clone, Copy, Default)]
struct Picture {
    shown: bool,
    paused: bool,
    looping: bool,
    /// Video loop/seek epoch (incremented on `looped()`).
    epoch: u64,
    /// Displayed video frame time in seconds within the current pass.
    video_secs: f64,
    /// Incremented on explicit seek (`goto`) or pause so feeder flushes stale ring audio.
    flush_seq: u64,
}

struct TrackControl {
    id: u64,
    file: AudioFile,
    slot_idx: usize,
    slot_gen: u64,
    rate: u32,
    channels: u32,
    block: u64,
    segment_bytes: usize,
    picture: Mutex<Picture>,
    closed: AtomicBool,
    written_bytes: AtomicU64,
    realigned_count: AtomicU32,
}

/// Exclusive feeder-thread state for one track (ZERO locks needed during decode/I/O).
struct TrackWorker {
    ctrl: Arc<TrackControl>,
    decoder: Option<AudioDecoder>,
    stopped: bool,
    paused: bool,
    paused_since: Option<Instant>,
    last_epoch: u64,
    last_flush_seq: u64,
    waiting_since: Option<Instant>,
    /// Current stream byte position within the current pass (mirrors decoder.pos_bytes).
    cur_byte: u64,
    /// True once non-looping track reached EOF in the current epoch.
    eof_in_epoch: bool,
    scratch: Vec<u8>,
}

impl TrackWorker {
    fn new(ctrl: Arc<TrackControl>) -> Self {
        let seg = ctrl.segment_bytes;
        Self {
            ctrl,
            decoder: None,
            stopped: false,
            paused: false,
            paused_since: None,
            last_epoch: 0,
            last_flush_seq: 0,
            waiting_since: None,
            cur_byte: 0,
            eof_in_epoch: false,
            scratch: vec![0u8; seg],
        }
    }

    fn ensure_decoder(&mut self) -> Option<&mut AudioDecoder> {
        if self.stopped {
            return None;
        }
        if self.decoder.is_none() {
            match AudioDecoder::open(&self.ctrl.file, self.ctrl.rate, self.ctrl.channels) {
                Ok(mut dec) => {
                    if self.cur_byte > 0 {
                        let _ = dec.seek_bytes(self.cur_byte);
                        self.cur_byte = dec.pos_bytes();
                    }
                    self.decoder = Some(dec);
                }
                Err(e) => {
                    pc_log!(
                        "WARN: native movie audio open failed ({}): {e}; track muted cleanly",
                        self.ctrl.file.path().display()
                    );
                    self.stopped = true;
                    return None;
                }
            }
        }
        self.decoder.as_mut()
    }

    fn seek_to(&mut self, target_byte: u64, count_realign: bool) {
        let aligned = target_byte - (target_byte % self.ctrl.block);
        self.cur_byte = aligned;
        self.eof_in_epoch = false;
        self.waiting_since = None;
        if let Some(dec) = self.decoder.as_mut() {
            let clamped = aligned.min(dec.len_bytes());
            if let Err(e) = dec.seek_bytes(clamped) {
                pc_log!("WARN: native movie audio seek failed: {e}; track muted cleanly");
                self.decoder = None;
                self.stopped = true;
                return;
            }
            self.cur_byte = dec.pos_bytes();
        }
        if count_realign && self.ctrl.written_bytes.load(Ordering::Relaxed) > 0 {
            self.ctrl.realigned_count.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn service(&mut self) {
        if self.stopped || self.ctrl.closed.load(Ordering::Acquire) {
            self.decoder = None;
            return;
        }
        let p = *self.ctrl.picture.lock();

        if p.paused != self.paused {
            self.paused = p.paused;
            if p.paused {
                self.paused_since = Some(Instant::now());
                slot_pool().reset_if_gen(self.ctrl.slot_idx, self.ctrl.slot_gen);
            } else {
                self.paused_since = None;
                let target = secs_to_bytes(p.video_secs, self.ctrl.rate, self.ctrl.block);
                self.seek_to(target, true);
            }
        }
        if p.paused {
            if self.paused_since.is_some_and(|t| t.elapsed() >= PAUSED_REAP_AFTER) {
                // Reclaim idle MF decoder RAM while paused; reopens seamlessly on resume.
                self.decoder = None;
            }
            return;
        }
        if !p.shown {
            return;
        }

        // Handle explicit seek (`BinkGoto`) by flushing stale ring audio immediately.
        if p.flush_seq != self.last_flush_seq {
            self.last_flush_seq = p.flush_seq;
            self.last_epoch = p.epoch;
            slot_pool().reset_if_gen(self.ctrl.slot_idx, self.ctrl.slot_gen);
            let target = secs_to_bytes(p.video_secs, self.ctrl.rate, self.ctrl.block);
            self.seek_to(target, true);
        }

        let Some(dec) = self.ensure_decoder() else { return };
        let track_len = dec.len_bytes().max(self.ctrl.block);
        let lead = u64::from(self.ctrl.rate) * self.ctrl.block * LEAD_MS / 1000;
        let seg = self.ctrl.segment_bytes as u64;

        // Clamp video target to `[0, track_len]` so a track slightly shorter than video never
        // wraps early before `looped()` increments `p.epoch`.
        let raw_target = secs_to_bytes(p.video_secs, self.ctrl.rate, self.ctrl.block);
        let target = raw_target.min(track_len);

        // Handle video loop boundary (`epoch` incremented).
        if p.epoch != self.last_epoch {
            let prev_epoch = self.last_epoch;
            self.last_epoch = p.epoch;
            self.eof_in_epoch = false;
            if p.epoch == prev_epoch + 1 && p.looping {
                // Seamless loop: if decoder already wrapped into the start of the new pass
                // (cur_byte <= lead) or is right at the tail of the previous pass, keep flowing
                // with zero gap/click! Otherwise realign to `target`.
                let near_tail = track_len.saturating_sub(self.cur_byte) <= lead + seg;
                let already_wrapped = self.cur_byte <= target + lead;
                if !near_tail && !already_wrapped {
                    self.seek_to(target, true);
                }
            } else {
                self.seek_to(target, true);
            }
        }

        if self.eof_in_epoch && !p.looping {
            return;
        }

        // Realign if audio fell behind picture (e.g. player walked back into TV range) or
        // picture jumped backward / ahead past the lead window.
        let wrapped_ahead_across_loop = p.looping && self.cur_byte < lead && target + lead >= track_len;
        if !wrapped_ahead_across_loop {
            if self.cur_byte < target || self.cur_byte > target + lead {
                self.seek_to(target, true);
            }
        }

        // Feed up to 2 segments per tick while RAGE's ring has room and we stay within lead window.
        for _ in 0..4 {
            if self.ctrl.closed.load(Ordering::Acquire) || self.stopped {
                return;
            }
            if !p.looping && self.eof_in_epoch {
                return;
            }
            let Some(free) = slot_pool().free_bytes_if_gen(self.ctrl.slot_idx, self.ctrl.slot_gen) else {
                return;
            };
            if free < self.ctrl.segment_bytes {
                return;
            }

            // Compute distance ahead of `target` (accounting for smooth loop wrap at track end).
            let ahead = if self.cur_byte >= target {
                self.cur_byte - target
            } else if p.looping && target + lead >= track_len {
                (track_len - target) + self.cur_byte
            } else {
                0
            };
            if ahead + seg > lead {
                self.waiting_since.get_or_insert_with(Instant::now);
                return;
            }
            if self.waiting_since.take().is_some_and(|t| t.elapsed() > RING_DRY) {
                self.seek_to(target, true);
            }

            // Decode PCM into local scratch buffer OUTSIDE all locks!
            let Some(dec) = self.decoder.as_mut() else { return };
            let (got, hit_eof) = match dec.read_pcm(&mut self.scratch, p.looping) {
                Ok(v) => v,
                Err(e) => {
                    pc_log!(
                        "WARN: native movie audio read failed ({}): {e}; track muted cleanly",
                        self.ctrl.file.path().display()
                    );
                    // NEVER call any RAGE free/close function from the background thread.
                    self.decoder = None;
                    self.stopped = true;
                    return;
                }
            };
            self.cur_byte = dec.pos_bytes();
            if hit_eof && !p.looping {
                self.eof_in_epoch = true;
            }
            if got == 0 {
                return;
            }
            // Write full segment (trailing zeros already filled on non-looping EOF tail) under
            // the microsecond per-slot generation lock.
            let write_len = if hit_eof && !p.looping {
                got
            } else {
                self.scratch.len()
            };
            let wrote = slot_pool().write_if_gen(
                self.ctrl.slot_idx,
                self.ctrl.slot_gen,
                &self.scratch[..write_len],
            );
            if wrote == 0 {
                return;
            }
            self.ctrl.written_bytes.fetch_add(wrote as u64, Ordering::Relaxed);
            if hit_eof && !p.looping {
                return;
            }
        }
    }
}

#[inline]
fn secs_to_bytes(secs: f64, rate: u32, block: u64) -> u64 {
    if !secs.is_finite() || secs <= 0.0 {
        return 0;
    }
    ((secs * f64::from(rate)).round() as u64).saturating_mul(block)
}

#[derive(Default)]
struct Feeder {
    active: Mutex<Vec<Arc<TrackControl>>>,
    wake: Condvar,
    shutdown: AtomicBool,
}

fn feeder() -> &'static Feeder {
    static FEEDER: OnceLock<Feeder> = OnceLock::new();
    static THREAD: OnceLock<()> = OnceLock::new();
    let f = FEEDER.get_or_init(Feeder::default);
    THREAD.get_or_init(|| {
        let spawned = std::thread::Builder::new()
            .name("pc-movie-audio".into())
            .spawn(move || {
                unsafe {
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
                    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                }
                let mut workers: HashMap<u64, TrackWorker> = HashMap::new();
                loop {
                    if f.shutdown.load(Ordering::Acquire) {
                        workers.clear();
                        return;
                    }
                    let snapshot = {
                        let mut list = f.active.lock();
                        while list.is_empty() && !f.shutdown.load(Ordering::Acquire) {
                            workers.clear();
                            f.wake.wait(&mut list);
                        }
                        if f.shutdown.load(Ordering::Acquire) {
                            workers.clear();
                            return;
                        }
                        list.retain(|t| !t.closed.load(Ordering::Acquire));
                        list.clone()
                    };
                    // Drop decoders of any closed tracks immediately on the background thread.
                    workers.retain(|_, w| !w.ctrl.closed.load(Ordering::Acquire));
                    for ctrl in snapshot {
                        if ctrl.closed.load(Ordering::Acquire) {
                            workers.remove(&ctrl.id);
                            continue;
                        }
                        let w = workers
                            .entry(ctrl.id)
                            .or_insert_with(|| TrackWorker::new(Arc::clone(&ctrl)));
                        w.service();
                    }
                    // Wait with timeout so new tracks or close signals wake immediately.
                    let mut list = f.active.lock();
                    if !list.is_empty() && !f.shutdown.load(Ordering::Acquire) {
                        let _ = f.wake.wait_for(&mut list, FEED_INTERVAL);
                    }
                }
            });
        if let Err(e) = spawned {
            pc_log!("WARN: native movie audio thread spawn failed: {e}");
        }
    });
    f
}

/// Optional clean-exit notification: stops feeding cleanly without blocking.
#[allow(dead_code)]
pub(crate) fn shutdown_movie_audio() {
    let f = feeder();
    f.shutdown.store(true, Ordering::Release);
    f.wake.notify_all();
}

// =============================================================================
// Public MovieAudio Handle (Owned by `BinkPlayerState`)
// =============================================================================

static NEXT_TRACK_UID: AtomicU64 = AtomicU64::new(1);

#[derive(Default)]
pub struct MovieAudio {
    track: Option<Arc<TrackControl>>,
    registered_in_feeder: AtomicBool,
}

impl MovieAudio {
    /// Registers a native RAGE `audRingBuffer` slot for one open movie without touching disk or
    /// Media Foundation on the calling thread (`BinkOpen1` dry-run probes incur ~40 ns, 0 I/O).
    pub fn open(
        dir: &Path,
        fp: &str,
        hdr4k: &[u8],
        requested_ids: &[u32],
        bink: *mut c_void,
    ) -> Self {
        Self::open_impl(dir, fp, hdr4k, requested_ids, bink, RAGE_RING_OPS, true)
    }

    fn open_impl(
        dir: &Path,
        fp: &str,
        hdr4k: &[u8],
        requested_ids: &[u32],
        bink: *mut c_void,
        ops: RingOps,
        use_catalog: bool,
    ) -> Self {
        if requested_ids.is_empty() || bink.is_null() {
            return Self::default();
        }
        let metas = parse_kb2_track_metas(hdr4k);
        // RAGE's `0x009f00c0`/`0x009efd90` has one `audRingBuffer` per movie handle; pick the
        // first requested track ID that has a valid cooked non-silent audio file.
        let mut chosen: Option<(u32, AudioFile, u32, u32)> = None;
        for &id in requested_ids {
            let file = if use_catalog {
                lookup_audio_file(dir, fp, id)
            } else {
                resolve_direct_audio_file(dir, fp, id)
            };
            let Some(file) = file else { continue };
            let (rate, ch) = metas
                .iter()
                .find(|m| m.id == id)
                .map(|m| (m.rate, m.channels))
                .or_else(|| {
                    if let AudioFile::Wav(p) = &file {
                        WavDecoder::open(p).ok().map(|w| (w.rate, w.channels))
                    } else {
                        None
                    }
                })
                .unwrap_or((48_000, 2));
            chosen = Some((id, file, rate, ch));
            break;
        }
        let Some((_tid, file, rate, channels)) = chosen else {
            return Self::default();
        };

        let block = u64::from(channels * 2);
        // Match RAGE's exact 1/16 s segment (12,000 B at 48 kHz stereo) and 2-segment ring (24,000 B).
        let raw_seg = ((u64::from(rate) * block) / 16).max(block * 64);
        let seg = ((raw_seg / block) * block).min((MAX_RING_BYTES / 2) as u64) as usize;
        let ring_cap = seg * 2;

        let Some((slot_idx, slot_gen)) =
            slot_pool().allocate(bink as usize, channels, rate, ring_cap, ops)
        else {
            pc_log!("WARN: native movie audio slot pool exhausted ({POOL_CAP} active)");
            return Self::default();
        };

        let ctrl = Arc::new(TrackControl {
            id: NEXT_TRACK_UID.fetch_add(1, Ordering::Relaxed),
            file,
            slot_idx,
            slot_gen,
            rate,
            channels,
            block,
            segment_bytes: seg,
            picture: Mutex::new(Picture::default()),
            closed: AtomicBool::new(false),
            written_bytes: AtomicU64::new(0),
            realigned_count: AtomicU32::new(0),
        });
        Self {
            track: Some(ctrl),
            registered_in_feeder: AtomicBool::new(false),
        }
    }

    pub fn track_count(&self) -> u32 {
        u32::from(self.track.is_some())
    }

    fn ensure_in_feeder(&self) {
        let Some(ref t) = self.track else { return };
        if !self.registered_in_feeder.swap(true, Ordering::AcqRel) {
            let f = feeder();
            f.active.lock().push(Arc::clone(t));
            f.wake.notify_one();
        }
    }

    /// Called when the video frame at `seconds` is decoded/displayed.
    pub fn shown(&self, seconds: f64, looping: bool) {
        let Some(ref t) = self.track else { return };
        {
            let mut p = t.picture.lock();
            p.shown = true;
            p.looping = looping;
            p.video_secs = seconds.max(0.0);
        }
        self.ensure_in_feeder();
    }

    /// Called when video wraps from its last frame back to frame 1.
    pub fn looped(&self) {
        let Some(ref t) = self.track else { return };
        let mut p = t.picture.lock();
        p.epoch = p.epoch.wrapping_add(1);
        p.video_secs = 0.0;
    }

    /// Called on `BinkGoto`: flushes buffered ring audio and snaps audio to the seek target.
    pub fn seek(&self, seconds: f64) {
        let Some(ref t) = self.track else { return };
        {
            let mut p = t.picture.lock();
            p.video_secs = seconds.max(0.0);
            p.flush_seq = p.flush_seq.wrapping_add(1);
        }
        slot_pool().reset_if_gen(t.slot_idx, t.slot_gen);
        if self.registered_in_feeder.load(Ordering::Acquire) {
            feeder().wake.notify_one();
        }
    }

    pub fn set_paused(&self, paused: bool) {
        let Some(ref t) = self.track else { return };
        {
            let mut p = t.picture.lock();
            p.paused = paused;
        }
        if paused {
            slot_pool().reset_if_gen(t.slot_idx, t.slot_gen);
        }
        if self.registered_in_feeder.load(Ordering::Acquire) {
            feeder().wake.notify_one();
        }
    }

    /// Non-blocking close: unpublishes slot immediately, resets `audRingBuffer` under the
    /// microsecond slot lock (NEVER waits on disk I/O or MF decode), and schedules async cleanup.
    pub fn close(&mut self) -> Vec<(f64, u32)> {
        let Some(t) = self.track.take() else {
            return Vec::new();
        };
        t.closed.store(true, Ordering::Release);
        slot_pool().release(t.slot_idx, t.slot_gen);
        if self.registered_in_feeder.swap(false, Ordering::AcqRel) {
            let f = feeder();
            f.active.lock().retain(|x| !Arc::ptr_eq(x, &t));
            f.wake.notify_one();
        }
        let secs = t.written_bytes.load(Ordering::Relaxed) as f64
            / (f64::from(t.rate) * t.block as f64);
        let realigned = t.realigned_count.load(Ordering::Relaxed);
        vec![(secs, realigned)]
    }
}

impl Drop for MovieAudio {
    fn drop(&mut self) {
        self.close();
    }
}

// =============================================================================
// Unit Tests (Simulated RAGE Consumer + Real Windows MF AAC `.m4a` Playback)
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    const RATE: u32 = 48_000;
    const SEGMENT: usize = RATE as usize * 4 / 16; // 12,000 B (62.5 ms @ 48 kHz stereo)
    const SEGMENT_TIME: Duration = Duration::from_micros(62_500);

    /// Simulates RAGE's `audRingBuffer` + `0x009efd90` consumer draining at real-time audio clock.
    struct FakeRing {
        play: AtomicBool,
        resets: AtomicU32,
        cap: usize,
        queue: Mutex<VecDeque<(Instant, Vec<u8>)>>,
        heard: Mutex<Vec<(Instant, Vec<u8>)>>,
    }

    impl FakeRing {
        fn new(cap: usize) -> Box<Self> {
            Box::new(Self {
                play: AtomicBool::new(true),
                resets: AtomicU32::new(0),
                cap,
                queue: Mutex::new(VecDeque::new()),
                heard: Mutex::new(Vec::new()),
            })
        }

        fn drain_elapsed(&self) -> usize {
            let mut q = self.queue.lock();
            if self.play.load(Ordering::Relaxed) {
                while q.front().is_some_and(|(start, _)| start.elapsed() >= SEGMENT_TIME) {
                    q.pop_front();
                }
            }
            q.iter().map(|(_, b)| b.len()).sum()
        }
    }

    // Store pointer to FakeRing inside `RageAudRingBuffer::raw[0..8]` for test RingOps.
    unsafe fn fake_of(ring: *const RageAudRingBuffer) -> &'static FakeRing {
        let p = unsafe { ring.cast::<*const FakeRing>().read_unaligned() };
        unsafe { &*p }
    }

    #[derive(Clone, Copy)]
    struct SendPtr(*mut FakeRing);
    unsafe impl Send for SendPtr {}

    static FAKE_REGISTRY: OnceLock<Mutex<HashMap<usize, SendPtr>>> = OnceLock::new();
    static FAKE_NEXT_INIT: Mutex<Option<SendPtr>> = Mutex::new(None);

    unsafe fn fake_init(ring: *mut RageAudRingBuffer, _buf: *mut u8, cap: usize) {
        let ptr = FAKE_NEXT_INIT
            .lock()
            .take()
            .map(|p| p.0)
            .unwrap_or_else(|| Box::into_raw(FakeRing::new(cap)));
        unsafe {
            (*ptr).cap = cap;
            ring.cast::<*mut FakeRing>().write_unaligned(ptr);
        }
        FAKE_REGISTRY
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .insert(ring as usize, SendPtr(ptr));
    }

    unsafe fn fake_reset(ring: *mut RageAudRingBuffer) {
        let f = unsafe { fake_of(ring) };
        f.queue.lock().clear();
        f.resets.fetch_add(1, Ordering::Relaxed);
    }

    unsafe fn fake_avail(ring: *const RageAudRingBuffer) -> usize {
        unsafe { fake_of(ring) }.drain_elapsed()
    }

    unsafe fn fake_write(ring: *mut RageAudRingBuffer, data: &[u8]) -> usize {
        let f = unsafe { fake_of(ring) };
        let mut q = f.queue.lock();
        let start = q.back().map_or(Instant::now(), |(t, _)| *t + SEGMENT_TIME);
        f.heard.lock().push((start, data.to_vec()));
        q.push_back((start, data.to_vec()));
        data.len()
    }

    const FAKE_RING_OPS: RingOps = RingOps {
        init: fake_init,
        reset: fake_reset,
        bytes_avail: fake_avail,
        write: fake_write,
    };

    fn make_kb2_hdr(tracks: &[(u32, u32, u32)]) -> Vec<u8> {
        let mut h = vec![0u8; 0x30 + tracks.len() * 12];
        h[0..4].copy_from_slice(b"KB2n");
        h[0x28..0x2c].copy_from_slice(&(tracks.len() as u32).to_le_bytes());
        let fl_off = 0x30 + tracks.len() * 4;
        let id_off = 0x30 + tracks.len() * 8;
        for (i, &(id, rate, ch)) in tracks.iter().enumerate() {
            let fl = (rate & 0xffff) | if ch >= 2 { 1 << 29 } else { 0 };
            h[fl_off + i * 4..fl_off + (i + 1) * 4].copy_from_slice(&fl.to_le_bytes());
            h[id_off + i * 4..id_off + (i + 1) * 4].copy_from_slice(&id.to_le_bytes());
        }
        h
    }

    fn numbered_wav(tag: &str) -> (PathBuf, String) {
        let name = format!("native_movie_audio_{tag}_{}", std::process::id());
        let path = std::env::temp_dir().join(format!("{name}.a0.wav"));
        let data = RATE * 2 * 4;
        let mut b = Vec::with_capacity(44 + data as usize);
        b.extend_from_slice(b"RIFF");
        b.extend_from_slice(&(data + 36).to_le_bytes());
        b.extend_from_slice(b"WAVEfmt ");
        b.extend_from_slice(&16u32.to_le_bytes());
        b.extend_from_slice(&[1, 0, 2, 0]);
        b.extend_from_slice(&RATE.to_le_bytes());
        b.extend_from_slice(&(RATE * 4).to_le_bytes());
        b.extend_from_slice(&[4, 0, 16, 0]);
        b.extend_from_slice(b"data");
        b.extend_from_slice(&data.to_le_bytes());
        for i in 0..RATE * 2 {
            b.extend_from_slice(&i.to_le_bytes());
        }
        std::fs::write(&path, &b).unwrap();
        (path, name)
    }

    static FAKE_KEY_GEN: AtomicUsize = AtomicUsize::new(0x1000_0000);

    fn open_test_audio(dir: &Path, name: &str) -> (MovieAudio, &'static FakeRing, *mut c_void) {
        let fake = Box::into_raw(FakeRing::new(SEGMENT * 2));
        *FAKE_NEXT_INIT.lock() = Some(SendPtr(fake));
        let key = FAKE_KEY_GEN.fetch_add(0x100, Ordering::Relaxed) as *mut c_void;
        let hdr = make_kb2_hdr(&[(0, RATE, 2)]);
        let a = MovieAudio::open_impl(dir, name, &hdr, &[0], key, FAKE_RING_OPS, false);
        assert_eq!(a.track_count(), 1);
        let slot = unsafe { gta6_pc_movie_audio_lookup(key) };
        assert!(!slot.is_null(), "gta6_pc_movie_audio_lookup must find registered movie");
        unsafe {
            assert_eq!((*slot).channels, 2);
            assert_eq!((*slot).sample_rate, RATE);
            assert!(!(*slot).ring.is_null());
        }
        (a, unsafe { &*fake }, key)
    }

    fn play_frames(a: &MovieAudio, frames: std::ops::Range<u32>, looping: bool) -> Instant {
        let t0 = Instant::now();
        for f in frames.clone() {
            let due = Duration::from_secs_f64(f64::from(f - frames.start) / 30.0);
            std::thread::sleep(due.saturating_sub(t0.elapsed()));
            a.shown(f64::from(f) / 30.0, looping);
        }
        std::thread::sleep(Duration::from_millis(33));
        t0
    }

    #[test]
    fn parse_kb2_track_metas_reads_rate_channels_and_ids() {
        let hdr = make_kb2_hdr(&[(0, 48_000, 2), (3, 44_100, 1)]);
        let metas = parse_kb2_track_metas(&hdr);
        assert_eq!(
            metas,
            vec![
                Kb2TrackMeta { id: 0, rate: 48_000, channels: 2 },
                Kb2TrackMeta { id: 3, rate: 44_100, channels: 1 },
            ]
        );
    }

    #[test]
    fn stays_synced_over_loops_pauses_seeks_and_unpublishes_on_close() {
        let (path, name) = numbered_wav("loop");
        let (mut a, g, key) = open_test_audio(path.parent().unwrap(), &name);

        // Probe / pre-shown state: nothing fed before first video frame.
        std::thread::sleep(Duration::from_millis(60));
        assert!(g.heard.lock().is_empty(), "nothing before first shown frame");

        // Play 2.0s + loop + 1.0s seamlessly.
        let t0 = play_frames(&a, 0..60, true);
        a.looped();
        play_frames(&a, 0..30, true);
        let heard: Vec<(Instant, u32)> = std::mem::take(&mut *g.heard.lock())
            .into_iter()
            .map(|(t, b)| (t, u32::from_le_bytes(b[..4].try_into().unwrap())))
            .collect();
        assert!(!heard.is_empty());
        assert_eq!(heard[0].1, 0);
        for w in heard.windows(2) {
            assert_eq!(
                (w[0].1 + SEGMENT as u32 / 4) % (RATE * 2),
                w[1].1,
                "seamless playback across loop without gap"
            );
        }
        for (at, block) in &heard {
            let pic = at.duration_since(t0).as_secs_f64() % 2.0;
            let off = (f64::from(*block) / f64::from(RATE) - pic).abs();
            assert!(off.min(2.0 - off) < 0.20, "A/V drift {off:.3}s at {pic:.3}s");
        }

        // Pause flushes ring and halts audio immediately.
        let resets_before = g.resets.load(Ordering::Relaxed);
        a.set_paused(true);
        assert!(g.resets.load(Ordering::Relaxed) > resets_before, "pause must flush stale ring");
        std::thread::sleep(Duration::from_millis(50));
        g.heard.lock().clear();
        std::thread::sleep(Duration::from_millis(120));
        assert!(g.heard.lock().is_empty(), "paused movie must be silent");

        // Resume & explicit seek (`BinkGoto`) flushes ring and snaps cleanly.
        a.set_paused(false);
        a.seek(1.5);
        a.shown(1.5, false);
        std::thread::sleep(Duration::from_millis(80));
        let jumped = u32::from_le_bytes(g.heard.lock().last().unwrap().1[..4].try_into().unwrap());
        assert_eq!(jumped / RATE, 1, "seek to 1.5s jumped to sample {jumped}");

        // Out-of-range: RAGE stops draining ring, then resumes draining and rejoins in sync.
        g.play.store(false, Ordering::Relaxed);
        g.heard.lock().clear();
        play_frames(&a, 0..18, false);
        assert!(g.heard.lock().len() <= 2, "must not overflow ring while RAGE stops draining");
        g.play.store(true, Ordering::Relaxed);
        play_frames(&a, 18..24, false);
        let rejoined = u32::from_le_bytes(g.heard.lock().last().unwrap().1[..4].try_into().unwrap());
        assert!(
            (RATE * 16 / 30..=RATE * 32 / 30).contains(&rejoined),
            "rejoined in sync at sample {rejoined}"
        );

        // Close immediately unpublishes slot so `gta6_pc_movie_audio_lookup` returns NULL.
        let stats = a.close();
        assert_eq!(stats.len(), 1);
        assert!(stats[0].0 > 2.5);
        assert!(unsafe { gta6_pc_movie_audio_lookup(key) }.is_null());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn real_mf_aac_m4a_streams_into_native_ring() {
        // Encode a genuine 1.0s 48 kHz stereo 440 Hz AAC `.m4a` via MF SinkWriter and verify
        // `MovieAudio` decodes and delivers non-zero PCM through the native ring path.
        let dir = std::env::temp_dir().join(format!("native_movie_aac_rt_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let name = "aacrt01";
        let m4a_path = dir.join(format!("{name}.a0.m4a"));

        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).unwrap();
            let mut attrs: Option<IMFAttributes> = None;
            MFCreateAttributes(&mut attrs, 2).unwrap();
            let attrs = attrs.unwrap();
            attrs.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4).unwrap();
            attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 0).unwrap();
            let wide = HSTRING::from(m4a_path.as_os_str());
            let writer = MFCreateSinkWriterFromURL(&wide, None, &attrs).unwrap();

            let out_mt = MFCreateMediaType().unwrap();
            out_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio).unwrap();
            out_mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC).unwrap();
            out_mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16).unwrap();
            out_mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE).unwrap();
            out_mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2).unwrap();
            out_mt.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 20_000).unwrap();
            out_mt.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0).unwrap();
            out_mt.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29).unwrap();
            let idx = writer.AddStream(&out_mt).unwrap();

            let in_mt = MFCreateMediaType().unwrap();
            in_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio).unwrap();
            in_mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM).unwrap();
            in_mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16).unwrap();
            in_mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE).unwrap();
            in_mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2).unwrap();
            in_mt.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4).unwrap();
            in_mt.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, RATE * 4).unwrap();
            writer.SetInputMediaType(idx, &in_mt, None).unwrap();
            writer.BeginWriting().unwrap();

            let mut pcm = Vec::with_capacity(RATE as usize * 4);
            for i in 0..RATE as usize {
                let v = ((i as f64 * 440.0 * std::f64::consts::TAU / f64::from(RATE)).sin() * 20_000.0) as i16;
                pcm.extend_from_slice(&v.to_le_bytes());
                pcm.extend_from_slice(&v.to_le_bytes());
            }
            let buf = MFCreateMemoryBuffer(pcm.len() as u32).unwrap();
            let mut ptr = std::ptr::null_mut();
            buf.Lock(&mut ptr, None, None).unwrap();
            std::ptr::copy_nonoverlapping(pcm.as_ptr(), ptr, pcm.len());
            buf.Unlock().unwrap();
            buf.SetCurrentLength(pcm.len() as u32).unwrap();
            let sample = MFCreateSample().unwrap();
            sample.AddBuffer(&buf).unwrap();
            sample.SetSampleTime(0).unwrap();
            sample.SetSampleDuration(10_000_000).unwrap();
            writer.WriteSample(idx, &sample).unwrap();
            writer.Finalize().unwrap();
        }

        let (mut a, g, key) = open_test_audio(&dir, name);
        play_frames(&a, 0..15, false);
        let heard = std::mem::take(&mut *g.heard.lock());
        assert!(!heard.is_empty(), "MF AAC .m4a must feed PCM chunks into ring");
        let peak = heard
            .iter()
            .flat_map(|(_, b)| b.chunks_exact(2))
            .map(|s| i16::from_le_bytes([s[0], s[1]]).unsigned_abs())
            .max()
            .unwrap_or(0);
        assert!(peak > 10_000, "decoded AAC PCM peak too low: {peak}");

        a.close();
        assert!(unsafe { gta6_pc_movie_audio_lookup(key) }.is_null());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
