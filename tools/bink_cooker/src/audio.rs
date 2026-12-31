//! Offline KB2/BIK movie audio extraction into compact native PC audio under
//! `assets/movies_pc/audio/`:
//! - Non-silent 44.1/48 kHz mono/stereo tracks -> Windows Media Foundation AAC-LC `.m4a`
//!   (`<fp16>.a<track_id>.m4a`, 160 kbps stereo / 96 kbps mono, ~10x smaller than raw PCM WAV).
//! - Non-44.1/48 kHz fallback (if ever encountered) -> 16-bit PCM `<fp16>.a<track_id>.wav`.
//! - Fully silent tracks (peak == 0) -> 16-byte `<fp16>.a<track_id>.silent` sentinel
//!   (`G6MA_SILENT_V1\0\0`) so silent tracks take virtually zero space and cannot be confused
//!   with truncated 0-byte `.m4a` files.
//!
//! `Bink2Scarlett.dll` is loaded ONLY inside this offline install-time tool and NEVER at runtime.

use anyhow::{Context, Result, bail};
use rustc_hash::{FxHashMap, FxHashSet};
use std::ffi::c_void;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use windows::Win32::Media::MediaFoundation::*;
use windows::core::HSTRING;

use crate::{
    BINKFROMMEMORY, BINKNOFRAMEBUFFERS, BINKNOSKIP, BINKNOTHREADEDIO, BinkHeaderMem,
    LOAD_WITH_ALTERED_SEARCH_PATH, MovieEntry, mf_startup, write_scan_manifest,
};

const WAV_HEADER: usize = 44;
/// Written after all movie audio tracks are extracted; checked by the launcher.
pub const DONE_FILE: &str = "complete";
const DONE_FILE_CONTENTS: &[u8] = b"G6MA_COMPLETE_V2\n";
const SILENT_MAGIC: &[u8; 16] = b"G6MA_SILENT_V1\0\0";
const MIN_VALID_M4A_BYTES: u64 = 256;

#[repr(C)]
struct BinkTrackMem {
    frequency: u32,
    channels: u32,
    max_size: u32,
}

struct BinkAudioReader {
    _lib: libloading::Library,
    open: unsafe extern "C" fn(*const u8, u32) -> *mut BinkHeaderMem,
    close: unsafe extern "C" fn(*mut BinkHeaderMem),
    next_frame: unsafe extern "C" fn(*mut BinkHeaderMem),
    track_id: unsafe extern "C" fn(*mut BinkHeaderMem, u32) -> u32,
    open_track: unsafe extern "C" fn(*mut BinkHeaderMem, u32) -> *mut BinkTrackMem,
    close_track: unsafe extern "C" fn(*mut BinkTrackMem),
    track_data: unsafe extern "C" fn(*mut BinkTrackMem, *mut c_void, u32) -> u32,
}

#[derive(Debug)]
struct TrackSummary {
    id: u32,
    rate: u32,
    channels: u32,
    seconds: f64,
    peak: u16,
    out_bytes: u64,
    ext: &'static str,
}

/// Removes an unfinished temporary file if dropped before `disarm()`.
struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn wav_header(rate: u32, channels: u32, data_len: u32) -> [u8; WAV_HEADER] {
    let block = channels * 2;
    let mut h = [0u8; WAV_HEADER];
    h[0..4].copy_from_slice(b"RIFF");
    h[4..8].copy_from_slice(&(data_len + 36).to_le_bytes());
    h[8..16].copy_from_slice(b"WAVEfmt ");
    h[16..20].copy_from_slice(&16u32.to_le_bytes());
    h[20..22].copy_from_slice(&1u16.to_le_bytes());
    h[22..24].copy_from_slice(&(channels as u16).to_le_bytes());
    h[24..28].copy_from_slice(&rate.to_le_bytes());
    h[28..32].copy_from_slice(&(rate * block).to_le_bytes());
    h[32..34].copy_from_slice(&(block as u16).to_le_bytes());
    h[34..36].copy_from_slice(&16u16.to_le_bytes());
    h[36..40].copy_from_slice(b"data");
    h[40..44].copy_from_slice(&data_len.to_le_bytes());
    h
}

/// Native Windows Media Foundation AAC-LC `.m4a` encoder (`IMFSinkWriter`, SW MFT).
struct MfAacWriter {
    writer: IMFSinkWriter,
    stream_idx: u32,
    rate: u32,
    block_align: u32,
    samples_written: u64,
    tmp_guard: TempFileGuard,
    final_path: PathBuf,
}

impl MfAacWriter {
    fn supports(rate: u32, channels: u32) -> bool {
        (rate == 44_100 || rate == 48_000) && (channels == 1 || channels == 2)
    }

    fn create(final_path: PathBuf, rate: u32, channels: u32) -> Result<Self> {
        mf_startup()?;
        // Temp name must keep `.m4a` suffix so MFCreateSinkWriterFromURL selects MPEG-4 sink.
        let tmp_path = final_path.with_extension("tmp.m4a");
        let _ = std::fs::remove_file(&tmp_path);
        let tmp_guard = TempFileGuard::new(tmp_path.clone());

        let block_align = channels * 2;
        let pcm_bytes_per_sec = rate * block_align;
        let aac_bytes_per_sec: u32 = if channels == 1 { 12_000 } else { 20_000 }; // 96 / 160 kbps

        unsafe {
            let mut attrs: Option<IMFAttributes> = None;
            MFCreateAttributes(&mut attrs, 4)
                .map_err(|e| anyhow::anyhow!("MFCreateAttributes(aac): {e:?}"))?;
            let attrs = attrs.context("MFCreateAttributes(aac) returned None")?;
            attrs
                .SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)
                .map_err(|e| anyhow::anyhow!("SetGUID(MPEG4): {e:?}"))?;
            // Software AAC MFT is deterministic across all GPU vendors and never touches GPU queues.
            attrs
                .SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 0)
                .map_err(|e| anyhow::anyhow!("SetUINT32(SW_AAC): {e:?}"))?;

            let wide = HSTRING::from(tmp_path.as_os_str());
            let writer = MFCreateSinkWriterFromURL(&wide, None, &attrs)
                .map_err(|e| anyhow::anyhow!("MFCreateSinkWriterFromURL({}): {e:?}", tmp_path.display()))?;

            let out_mt = MFCreateMediaType()
                .map_err(|e| anyhow::anyhow!("MFCreateMediaType(aac out): {e:?}"))?;
            out_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            out_mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
            out_mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            out_mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, rate)?;
            out_mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels)?;
            out_mt.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, aac_bytes_per_sec)?;
            out_mt.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
            out_mt.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29)?;

            let stream_idx = writer
                .AddStream(&out_mt)
                .map_err(|e| anyhow::anyhow!("SinkWriter::AddStream(AAC {rate}Hz {channels}ch): {e:?}"))?;

            let in_mt = MFCreateMediaType()
                .map_err(|e| anyhow::anyhow!("MFCreateMediaType(pcm in): {e:?}"))?;
            in_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            in_mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
            in_mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            in_mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, rate)?;
            in_mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels)?;
            in_mt.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, block_align)?;
            in_mt.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, pcm_bytes_per_sec)?;

            writer
                .SetInputMediaType(stream_idx, &in_mt, None)
                .map_err(|e| anyhow::anyhow!("SinkWriter::SetInputMediaType(PCM {rate}Hz {channels}ch): {e:?}"))?;
            writer
                .BeginWriting()
                .map_err(|e| anyhow::anyhow!("SinkWriter::BeginWriting(AAC): {e:?}"))?;

            Ok(Self {
                writer,
                stream_idx,
                rate,
                block_align,
                samples_written: 0,
                tmp_guard,
                final_path,
            })
        }
    }

    fn write_pcm(&mut self, pcm: &[u8]) -> Result<()> {
        let valid_len = pcm.len() - (pcm.len() % self.block_align as usize);
        if valid_len == 0 {
            return Ok(());
        }
        let samples = (valid_len / self.block_align as usize) as u64;
        unsafe {
            let buf = MFCreateMemoryBuffer(valid_len as u32)
                .map_err(|e| anyhow::anyhow!("MFCreateMemoryBuffer(aac): {e:?}"))?;
            let mut ptr: *mut u8 = std::ptr::null_mut();
            let mut max_len = 0u32;
            buf.Lock(&mut ptr, Some(&mut max_len), None)?;
            std::ptr::copy_nonoverlapping(pcm.as_ptr(), ptr, valid_len);
            buf.Unlock()?;
            buf.SetCurrentLength(valid_len as u32)?;

            let sample = MFCreateSample()
                .map_err(|e| anyhow::anyhow!("MFCreateSample(aac): {e:?}"))?;
            sample.AddBuffer(&buf)?;

            let pts = (self.samples_written * 10_000_000) / u64::from(self.rate);
            let next_pts = ((self.samples_written + samples) * 10_000_000) / u64::from(self.rate);
            let dur = next_pts.saturating_sub(pts).max(1);
            sample.SetSampleTime(pts as i64)?;
            sample.SetSampleDuration(dur as i64)?;

            self.writer
                .WriteSample(self.stream_idx, &sample)
                .map_err(|e| anyhow::anyhow!("SinkWriter::WriteSample(AAC): {e:?}"))?;
        }
        self.samples_written += samples;
        Ok(())
    }

    fn finish(mut self) -> Result<u64> {
        unsafe {
            self.writer
                .Finalize()
                .map_err(|e| anyhow::anyhow!("SinkWriter::Finalize(AAC {}): {e:?}", self.final_path.display()))?;
        }
        drop(self.writer);
        let len = std::fs::metadata(&self.tmp_guard.path)
            .with_context(|| format!("stat {}", self.tmp_guard.path.display()))?
            .len();
        if len < MIN_VALID_M4A_BYTES {
            bail!("encoded AAC {} unexpectedly small ({len} bytes)", self.final_path.display());
        }
        std::fs::rename(&self.tmp_guard.path, &self.final_path)
            .with_context(|| format!("publish {}", self.final_path.display()))?;
        self.tmp_guard.disarm();
        Ok(len)
    }
}

/// Fallback 16-bit PCM WAV writer for any non-44.1/48 kHz track.
struct WavFallbackWriter {
    out: BufWriter<File>,
    tmp_guard: TempFileGuard,
    final_path: PathBuf,
    rate: u32,
    channels: u32,
    bytes: u64,
}

impl WavFallbackWriter {
    fn create(final_path: PathBuf, rate: u32, channels: u32) -> Result<Self> {
        let tmp_path = final_path.with_extension("tmp.wav");
        let _ = std::fs::remove_file(&tmp_path);
        let tmp_guard = TempFileGuard::new(tmp_path.clone());
        let mut out = BufWriter::new(
            File::create(&tmp_path).with_context(|| format!("create {}", tmp_path.display()))?,
        );
        out.write_all(&wav_header(rate, channels, 0))?;
        Ok(Self { out, tmp_guard, final_path, rate, channels, bytes: 0 })
    }

    fn write_pcm(&mut self, pcm: &[u8]) -> Result<()> {
        self.bytes += pcm.len() as u64;
        Ok(self.out.write_all(pcm)?)
    }

    fn finish(mut self) -> Result<u64> {
        self.out.flush()?;
        let mut f = self.out.into_inner().map_err(|e| e.into_error())?;
        let data_len = u32::try_from(self.bytes).context("WAV over 4 GiB")?;
        f.seek(SeekFrom::Start(0))?;
        f.write_all(&wav_header(self.rate, self.channels, data_len))?;
        drop(f);
        std::fs::rename(&self.tmp_guard.path, &self.final_path)
            .with_context(|| format!("publish {}", self.final_path.display()))?;
        self.tmp_guard.disarm();
        Ok(WAV_HEADER as u64 + u64::from(data_len))
    }
}

enum ActiveSink {
    /// No non-zero samples seen yet; remembers how many leading zero bytes to backfill once audio begins.
    DeferredSilence { zero_bytes: u64 },
    Aac(MfAacWriter),
    Wav(WavFallbackWriter),
}

/// Streams PCM with O(1) memory: silent tracks never invoke `IMFSinkWriter` and emit a 16-byte
/// `.silent` sentinel; non-silent tracks backfill exact leading silence and stream to `.m4a`.
struct TrackAudioWriter {
    out_dir: PathBuf,
    fp: String,
    id: u32,
    rate: u32,
    channels: u32,
    block_align: usize,
    total_pcm_bytes: u64,
    peak: u16,
    sink: ActiveSink,
    pending_tail: Vec<u8>,
}

impl TrackAudioWriter {
    fn new(out_dir: &Path, fp: &str, id: u32, rate: u32, channels: u32) -> Self {
        let ch = channels.max(1);
        Self {
            out_dir: out_dir.to_path_buf(),
            fp: fp.to_string(),
            id,
            rate: rate.max(1),
            channels: ch,
            block_align: (ch * 2) as usize,
            total_pcm_bytes: 0,
            peak: 0,
            sink: ActiveSink::DeferredSilence { zero_bytes: 0 },
            pending_tail: Vec::new(),
        }
    }

    fn write(&mut self, pcm: &[u8]) -> Result<()> {
        if pcm.is_empty() {
            return Ok(());
        }
        // Keep writes aligned to whole sample frames even if a Bink chunk isn't block-aligned.
        let mut combined;
        let data: &[u8] = if self.pending_tail.is_empty() {
            pcm
        } else {
            combined = std::mem::take(&mut self.pending_tail);
            combined.extend_from_slice(pcm);
            &combined
        };
        let aligned_len = data.len() - (data.len() % self.block_align);
        if aligned_len < data.len() {
            self.pending_tail.extend_from_slice(&data[aligned_len..]);
        }
        let chunk = &data[..aligned_len];
        if chunk.is_empty() {
            return Ok(());
        }

        let mut chunk_peak = 0u16;
        for s in chunk.chunks_exact(2) {
            chunk_peak = chunk_peak.max(i16::from_le_bytes([s[0], s[1]]).unsigned_abs());
        }
        self.peak = self.peak.max(chunk_peak);
        self.total_pcm_bytes += chunk.len() as u64;

        match &mut self.sink {
            ActiveSink::DeferredSilence { zero_bytes } => {
                if chunk_peak == 0 {
                    *zero_bytes += chunk.len() as u64;
                    return Ok(());
                }
                let leading = *zero_bytes;
                let mut sink = if MfAacWriter::supports(self.rate, self.channels) {
                    ActiveSink::Aac(MfAacWriter::create(
                        track_m4a_path(&self.out_dir, &self.fp, self.id),
                        self.rate,
                        self.channels,
                    )?)
                } else {
                    ActiveSink::Wav(WavFallbackWriter::create(
                        track_wav_path(&self.out_dir, &self.fp, self.id),
                        self.rate,
                        self.channels,
                    )?)
                };
                if leading > 0 {
                    let buf_len = (32_768 / self.block_align) * self.block_align;
                    let zeros = vec![0u8; buf_len.max(self.block_align)];
                    let mut rem = leading;
                    while rem > 0 {
                        let n = rem.min(zeros.len() as u64) as usize;
                        Self::write_sink(&mut sink, &zeros[..n])?;
                        rem -= n as u64;
                    }
                }
                Self::write_sink(&mut sink, chunk)?;
                self.sink = sink;
                Ok(())
            }
            sink => Self::write_sink(sink, chunk),
        }
    }

    fn write_sink(sink: &mut ActiveSink, pcm: &[u8]) -> Result<()> {
        match sink {
            ActiveSink::Aac(w) => w.write_pcm(pcm),
            ActiveSink::Wav(w) => w.write_pcm(pcm),
            ActiveSink::DeferredSilence { .. } => Ok(()),
        }
    }

    fn finish(self) -> Result<TrackSummary> {
        let m4a = track_m4a_path(&self.out_dir, &self.fp, self.id);
        let wav = track_wav_path(&self.out_dir, &self.fp, self.id);
        let silent = track_silent_path(&self.out_dir, &self.fp, self.id);
        let seconds = self.total_pcm_bytes as f64 / f64::from(self.rate * self.channels * 2);

        let (out_bytes, ext) = match self.sink {
            ActiveSink::DeferredSilence { .. } => {
                let tmp = silent.with_extension("silent.tmp");
                let mut guard = TempFileGuard::new(tmp.clone());
                std::fs::write(&tmp, SILENT_MAGIC)
                    .with_context(|| format!("write {}", tmp.display()))?;
                std::fs::rename(&tmp, &silent)
                    .with_context(|| format!("publish {}", silent.display()))?;
                guard.disarm();
                let _ = std::fs::remove_file(&m4a);
                let _ = std::fs::remove_file(&wav);
                (SILENT_MAGIC.len() as u64, "silent")
            }
            ActiveSink::Aac(w) => {
                let bytes = w.finish()?;
                let _ = std::fs::remove_file(&silent);
                let _ = std::fs::remove_file(&wav);
                (bytes, "m4a")
            }
            ActiveSink::Wav(w) => {
                let bytes = w.finish()?;
                let _ = std::fs::remove_file(&silent);
                let _ = std::fs::remove_file(&m4a);
                (bytes, "wav")
            }
        };

        Ok(TrackSummary {
            id: self.id,
            rate: self.rate,
            channels: self.channels,
            seconds,
            peak: self.peak,
            out_bytes,
            ext,
        })
    }
}

impl BinkAudioReader {
    fn load(dll: &Path) -> Result<Self> {
        unsafe {
            let lib: libloading::Library =
                libloading::os::windows::Library::load_with_flags(dll, LOAD_WITH_ALTERED_SEARCH_PATH)
                    .with_context(|| format!("LoadLibraryExW({})", dll.display()))?
                    .into();
            Ok(Self {
                open: *lib.get(b"BinkOpen\0")?,
                close: *lib.get(b"BinkClose\0")?,
                next_frame: *lib.get(b"BinkNextFrame\0")?,
                track_id: *lib.get(b"BinkGetTrackID\0")?,
                open_track: *lib.get(b"BinkOpenTrack\0")?,
                close_track: *lib.get(b"BinkCloseTrack\0")?,
                track_data: *lib.get(b"BinkGetTrackData\0")?,
                _lib: lib,
            })
        }
    }

    /// Decodes all audio tracks in one pass without decoding video frames.
    fn extract(&self, kb2: &[u8], tracks: u32, out_dir: &Path, fp: &str) -> Result<Vec<TrackSummary>> {
        let flags = BINKFROMMEMORY | BINKNOFRAMEBUFFERS | BINKNOSKIP | BINKNOTHREADEDIO;
        let bink = unsafe { (self.open)(kb2.as_ptr(), flags) };
        if bink.is_null() {
            bail!("BinkOpen failed for {fp}");
        }
        let mut open: Vec<(*mut BinkTrackMem, TrackAudioWriter)> = Vec::new();
        let result = (|| -> Result<Vec<TrackSummary>> {
            for i in 0..tracks {
                let id = unsafe { (self.track_id)(bink, i) };
                let t = unsafe { (self.open_track)(bink, i) };
                if t.is_null() {
                    bail!("BinkOpenTrack({i}) failed for {fp}");
                }
                let (rate, channels) = unsafe { ((*t).frequency, (*t).channels) };
                open.push((t, TrackAudioWriter::new(out_dir, fp, id, rate, channels)));
            }
            let max = open.iter().map(|(t, _)| unsafe { (**t).max_size }).max().unwrap_or(0);
            let mut pcm = vec![0u64; max as usize / 8 + 1];
            let frames = unsafe { (*bink).frames };
            for frame in 1..=frames {
                for (t, w) in &mut open {
                    let size = unsafe { (**t).max_size };
                    let got = unsafe { (self.track_data)(*t, pcm.as_mut_ptr().cast(), size) }.min(size);
                    let bytes =
                        unsafe { std::slice::from_raw_parts(pcm.as_ptr().cast::<u8>(), got as usize) };
                    w.write(bytes)?;
                }
                if unsafe { (*bink).read_error } != 0 {
                    bail!("read error in {fp} at frame {frame}/{frames}");
                }
                if frame < frames {
                    unsafe { (self.next_frame)(bink) };
                }
            }
            let mut out = Vec::with_capacity(open.len());
            for (t, w) in open.drain(..) {
                unsafe { (self.close_track)(t) };
                out.push(w.finish()?);
            }
            Ok(out)
        })();
        for (t, _) in open.drain(..) {
            unsafe { (self.close_track)(t) };
        }
        unsafe { (self.close)(bink) };
        result
    }
}

pub fn track_m4a_path(out_dir: &Path, fp: &str, id: u32) -> PathBuf {
    out_dir.join(format!("{fp}.a{id}.m4a"))
}

pub fn track_wav_path(out_dir: &Path, fp: &str, id: u32) -> PathBuf {
    out_dir.join(format!("{fp}.a{id}.wav"))
}

pub fn track_silent_path(out_dir: &Path, fp: &str, id: u32) -> PathBuf {
    out_dir.join(format!("{fp}.a{id}.silent"))
}

/// Scans `out_dir` once and counts valid finished track files per movie fingerprint (O(1) lookup).
/// Rejects `.tmp.*`, 0-byte, and truncated files so interrupted/corrupted tracks are re-extracted.
fn build_valid_track_counts(out_dir: &Path) -> Result<FxHashMap<String, FxHashSet<u32>>> {
    let mut map: FxHashMap<String, FxHashSet<u32>> = FxHashMap::default();
    for ent in std::fs::read_dir(out_dir)? {
        let Ok(ent) = ent else { continue };
        let fname = ent.file_name();
        let Some(name) = fname.to_str() else { continue };
        let Some((stem, min_bytes, exact)) = (if let Some(s) = name.strip_suffix(".m4a") {
            if s.ends_with(".tmp") {
                None
            } else {
                Some((s, MIN_VALID_M4A_BYTES, false))
            }
        } else if let Some(s) = name.strip_suffix(".wav") {
            if s.ends_with(".tmp") {
                None
            } else {
                Some((s, WAV_HEADER as u64, false))
            }
        } else if let Some(s) = name.strip_suffix(".silent") {
            Some((s, SILENT_MAGIC.len() as u64, true))
        } else {
            None
        }) else {
            continue;
        };
        let Some((fp, id_str)) = stem.rsplit_once(".a") else { continue };
        let Ok(tid) = id_str.parse::<u32>() else { continue };
        let Ok(meta) = ent.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let ok = if exact {
            meta.len() == min_bytes
        } else {
            meta.len() >= min_bytes
        };
        if ok {
            map.entry(fp.to_string()).or_default().insert(tid);
        }
    }
    Ok(map)
}

fn is_movie_audio_cooked(counts: &FxHashMap<String, FxHashSet<u32>>, fp: &str, tracks: u32) -> bool {
    counts.get(fp).is_some_and(|ids| ids.len() >= tracks as usize)
}

fn progress(done: usize, total: usize) {
    println!("@@PROGRESS step=movie_audio done={done} total={total}");
    let _ = std::io::stdout().flush();
}

fn extract_one_entry(reader: &BinkAudioReader, e: &MovieEntry, out_dir: &Path) -> Result<Vec<TrackSummary>> {
    let mut f = File::open(&e.rpf_path)
        .with_context(|| format!("open {}", e.rpf_path.display()))?;
    f.seek(SeekFrom::Start(e.off))?;
    let mut kb2 = vec![0u8; e.len as usize];
    f.read_exact(&mut kb2)?;
    reader.extract(&kb2, e.audio_tracks, out_dir, &e.fp_hex())
}

/// Worker subprocess entry point: reads 0-based movie indices from stdin, extracts all audio
/// tracks for each movie, and prints `@@AUDIO_ITEM_DONE` per movie.
pub fn run_audio_worker_stdin(
    entries: &[MovieEntry],
    bink_dll: &Path,
    out_dir: &Path,
) -> Result<()> {
    std::fs::create_dir_all(out_dir)?;
    let reader = BinkAudioReader::load(bink_dll)?;
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    let mut failed = 0usize;
    for line in BufReader::new(stdin.lock()).lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let idx: usize = trimmed.parse().with_context(|| format!("audio worker index {trimmed:?}"))?;
        let Some(e) = entries.get(idx) else {
            eprintln!("ERROR audio worker invalid index {idx}");
            failed += 1;
            println!("@@AUDIO_ITEM_ERR idx={idx}");
            let _ = stdout.flush();
            continue;
        };
        let fp = e.fp_hex();
        match extract_one_entry(&reader, e, out_dir) {
            Ok(tracks) => {
                let mut silent = 0usize;
                let mut bytes = 0u64;
                for t in &tracks {
                    silent += usize::from(t.peak == 0);
                    bytes += t.out_bytes;
                    println!(
                        "[audio] {} track={} {} Hz {} ch {:.2}s peak={:.1}% {} ({:.1} KiB)",
                        &fp[..12],
                        t.id,
                        t.rate,
                        t.channels,
                        t.seconds,
                        f64::from(t.peak) * 100.0 / 32768.0,
                        t.ext,
                        t.out_bytes as f64 / 1024.0
                    );
                }
                println!("@@AUDIO_ITEM_DONE idx={idx} silent={silent} bytes={bytes}");
                let _ = stdout.flush();
            }
            Err(err) => {
                failed += 1;
                eprintln!("ERROR audio {fp}: {err:#}");
                println!("@@AUDIO_ITEM_ERR idx={idx}");
                let _ = stdout.flush();
            }
        }
    }
    if failed > 0 {
        bail!("audio worker failed for {failed} movie(s)");
    }
    Ok(())
}

/// Extracts audio for all `selected` movies that have sound tracks and are not yet cooked.
/// Uses multiprocess isolation (`workers` capped at 4) for fast parallel KB2 decode + MF AAC encode.
#[allow(clippy::too_many_arguments)]
pub fn cook_audio(
    entries: &[MovieEntry],
    selected: &[usize],
    cli_exe: &Path,
    cli_movies_rpf: &Path,
    cli_bink_dll: &Path,
    cooker_dll: &Path,
    out_dir: &Path,
    tmp_dir: &Path,
    workers: usize,
    force: bool,
) -> Result<()> {
    std::fs::create_dir_all(out_dir)
        .with_context(|| format!("create {}", out_dir.display()))?;
    let valid_counts = build_valid_track_counts(out_dir)?;
    let mut seen = FxHashSet::default();
    let with_audio: Vec<(usize, &MovieEntry)> = selected
        .iter()
        .filter_map(|&i| entries.get(i).map(|e| (i, e)))
        .filter(|(_, e)| {
            e.audio_tracks > 0
                && (&e.magic[0..3] == b"KB2" || &e.magic[0..3] == b"BIK")
                && seen.insert(e.fp16)
        })
        .collect();
    let mut todo: Vec<(usize, &MovieEntry)> = with_audio
        .iter()
        .copied()
        .filter(|(_, e)| force || !is_movie_audio_cooked(&valid_counts, &e.fp_hex(), e.audio_tracks))
        .collect();

    println!(
        "Movie audio (MF AAC-LC .m4a): {} movies with sound, {} already extracted, {} to do",
        with_audio.len(),
        with_audio.len() - todo.len(),
        todo.len()
    );
    let done_file = out_dir.join(DONE_FILE);
    if todo.is_empty() {
        if selected.len() == entries.len() {
            std::fs::write(&done_file, DONE_FILE_CONTENTS)?;
        }
        if !with_audio.is_empty() {
            progress(with_audio.len(), with_audio.len());
        }
        return Ok(());
    }
    if done_file.exists() {
        std::fs::remove_file(&done_file)?;
    }

    // LPT ordering (longest movies first) eliminates tail stragglers in parallel extraction.
    todo.sort_by(|a, b| {
        let wa = u64::from(a.1.frames.max(1)) * u64::from(a.1.audio_tracks);
        let wb = u64::from(b.1.frames.max(1)) * u64::from(b.1.audio_tracks);
        wb.cmp(&wa).then_with(|| a.0.cmp(&b.0))
    });

    let skipped = with_audio.len() - todo.len();
    let total = with_audio.len();
    progress(skipped, total);

    let n_workers = workers.clamp(1, 4).min(todo.len());
    let mut silent_total = 0usize;
    let mut failed_total = 0usize;
    let mut out_bytes_total = 0u64;

    if n_workers > 1 {
        std::fs::create_dir_all(tmp_dir)?;
        let manifest_path = tmp_dir.join(format!("bink_audio_manifest_{}.tsv", std::process::id()));
        write_scan_manifest(&manifest_path, entries)?;
        let mut manifest_guard = TempFileGuard::new(manifest_path.clone());

        let self_exe = std::env::current_exe()?;
        let jobs: Vec<usize> = todo.iter().map(|(idx, _)| *idx).collect();
        let next_job = AtomicUsize::new(0);
        let global_done = AtomicUsize::new(0);
        let failed = AtomicUsize::new(0);
        let silent_acc = AtomicUsize::new(0);
        let bytes_acc = std::sync::atomic::AtomicU64::new(0);
        let out_lock = parking_lot::Mutex::new(());

        std::thread::scope(|s| {
            for w_id in 0..n_workers {
                let self_exe_ref = &self_exe;
                let manifest_ref = &manifest_path;
                let jobs_ref = &jobs;
                let next_ref = &next_job;
                let done_ref = &global_done;
                let fail_ref = &failed;
                let silent_ref = &silent_acc;
                let bytes_ref = &bytes_acc;
                let lock_ref = &out_lock;
                s.spawn(move || {
                    let mut cmd = Command::new(self_exe_ref);
                    cmd.args([
                        "--exe",
                        cli_exe.to_str().unwrap_or_default(),
                        "--movies-rpf",
                        cli_movies_rpf.to_str().unwrap_or_default(),
                        "--bink-dll",
                        cli_bink_dll.to_str().unwrap_or_default(),
                        "cook-audio",
                        "--out-dir",
                        out_dir.to_str().unwrap_or_default(),
                        "--tmp-dir",
                        tmp_dir.to_str().unwrap_or_default(),
                        "--manifest-file",
                        manifest_ref.to_str().unwrap_or_default(),
                        "--worker-mode",
                        "--stdin-queue",
                    ]);
                    // CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS
                    cmd.creation_flags(0x0800_0000 | 0x0000_4000);
                    let mut ch = match cmd
                        .stdin(Stdio::piped())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::inherit())
                        .spawn()
                    {
                        Ok(c) => c,
                        Err(e) => {
                            let _g = lock_ref.lock();
                            eprintln!("ERROR spawning audio worker {w_id}: {e}");
                            fail_ref.fetch_add(1, Ordering::Relaxed);
                            return;
                        }
                    };
                    let mut sin = ch.stdin.take();
                    let sout = ch.stdout.take();
                    if let (Some(mut sin_w), Some(sout_r)) = (sin.take(), sout) {
                        let mut reader = BufReader::new(sout_r);
                        let mut line = String::new();
                        loop {
                            let pos = next_ref.fetch_add(1, Ordering::Relaxed);
                            if pos >= jobs_ref.len() {
                                break;
                            }
                            let idx = jobs_ref[pos];
                            if writeln!(sin_w, "{idx}").is_err() || sin_w.flush().is_err() {
                                fail_ref.fetch_add(1, Ordering::Relaxed);
                                break;
                            }
                            let mut got_reply = false;
                            loop {
                                line.clear();
                                match reader.read_line(&mut line) {
                                    Ok(0) => break,
                                    Ok(_) => {
                                        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
                                        if let Some(rest) = trimmed.strip_prefix("@@AUDIO_ITEM_DONE ") {
                                            for kv in rest.split_whitespace() {
                                                if let Some(v) = kv.strip_prefix("silent=") {
                                                    if let Ok(n) = v.parse::<usize>() {
                                                        silent_ref.fetch_add(n, Ordering::Relaxed);
                                                    }
                                                } else if let Some(v) = kv.strip_prefix("bytes=") {
                                                    if let Ok(n) = v.parse::<u64>() {
                                                        bytes_ref.fetch_add(n, Ordering::Relaxed);
                                                    }
                                                }
                                            }
                                            let d = skipped + done_ref.fetch_add(1, Ordering::Relaxed) + 1;
                                            let _g = lock_ref.lock();
                                            progress(d, total);
                                            got_reply = true;
                                            break;
                                        } else if trimmed.starts_with("@@AUDIO_ITEM_ERR") {
                                            fail_ref.fetch_add(1, Ordering::Relaxed);
                                            let d = skipped + done_ref.fetch_add(1, Ordering::Relaxed) + 1;
                                            let _g = lock_ref.lock();
                                            progress(d, total);
                                            got_reply = true;
                                            break;
                                        } else if !trimmed.is_empty() {
                                            let _g = lock_ref.lock();
                                            println!("{trimmed}");
                                        }
                                    }
                                    Err(_) => break,
                                }
                            }
                            if !got_reply {
                                fail_ref.fetch_add(1, Ordering::Relaxed);
                                break;
                            }
                        }
                        drop(sin_w);
                    }
                    let _ = ch.wait();
                });
            }
        });
        manifest_guard.disarm();
        let _ = std::fs::remove_file(&manifest_path);
        silent_total = silent_acc.load(Ordering::Relaxed);
        failed_total = failed.load(Ordering::Relaxed);
        out_bytes_total = bytes_acc.load(Ordering::Relaxed);
    } else {
        let reader = BinkAudioReader::load(cooker_dll)?;
        for (n, (_, e)) in todo.iter().enumerate() {
            let fp = e.fp_hex();
            match extract_one_entry(&reader, e, out_dir) {
                Ok(tracks) => {
                    for t in &tracks {
                        silent_total += usize::from(t.peak == 0);
                        out_bytes_total += t.out_bytes;
                        println!(
                            "[audio {}/{}] {} track={} {} Hz {} ch {:.2}s peak={:.1}% {} ({:.1} KiB)",
                            n + 1,
                            todo.len(),
                            &fp[..12],
                            t.id,
                            t.rate,
                            t.channels,
                            t.seconds,
                            f64::from(t.peak) * 100.0 / 32768.0,
                            t.ext,
                            t.out_bytes as f64 / 1024.0
                        );
                    }
                }
                Err(err) => {
                    failed_total += 1;
                    eprintln!("ERROR audio {fp}: {err:#}");
                }
            }
            progress(skipped + n + 1, total);
        }
    }

    println!(
        "Movie audio finished: {} movies extracted ({:.2} MiB), {silent_total} silent tracks, {failed_total} failed",
        todo.len().saturating_sub(failed_total),
        out_bytes_total as f64 / (1024.0 * 1024.0)
    );
    if failed_total > 0 {
        bail!("audio extraction failed for {failed_total} movie(s)");
    }
    if selected.len() == entries.len() {
        std::fs::write(&done_file, DONE_FILE_CONTENTS)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_m4a_to_pcm(path: &Path) -> (u32, u32, Vec<i16>) {
        mf_startup().unwrap();
        unsafe {
            let wide = HSTRING::from(path.as_os_str());
            let reader = MFCreateSourceReaderFromURL(&wide, None).unwrap();
            let mt = MFCreateMediaType().unwrap();
            mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio).unwrap();
            mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM).unwrap();
            mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16).unwrap();
            reader
                .SetCurrentMediaType(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32, None, &mt)
                .unwrap();
            let cur = reader
                .GetCurrentMediaType(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32)
                .unwrap();
            let rate = cur.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND).unwrap();
            let ch = cur.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS).unwrap();
            let mut out = Vec::<i16>::new();
            loop {
                let mut flags = 0u32;
                let mut sample_opt: Option<IMFSample> = None;
                reader
                    .ReadSample(
                        MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32,
                        0,
                        None,
                        Some(&mut flags),
                        None,
                        Some(&mut sample_opt),
                    )
                    .unwrap();
                if (flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
                    break;
                }
                let Some(sample) = sample_opt else { continue };
                let buf = sample.ConvertToContiguousBuffer().unwrap();
                let mut ptr = std::ptr::null_mut();
                let mut cur_len = 0u32;
                buf.Lock(&mut ptr, None, Some(&mut cur_len)).unwrap();
                let bytes = std::slice::from_raw_parts(ptr, cur_len as usize);
                for s in bytes.chunks_exact(2) {
                    out.push(i16::from_le_bytes([s[0], s[1]]));
                }
                buf.Unlock().unwrap();
            }
            (rate, ch, out)
        }
    }

    #[test]
    fn mf_aac_roundtrip_and_silence_sentinel() {
        let dir = std::env::temp_dir().join(format!("bink_audio_aac_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 1.5s 48 kHz stereo 440 Hz sine wave -> .m4a
        let rate = 48_000u32;
        let frames = (rate as usize) * 3 / 2;
        let mut pcm = Vec::with_capacity(frames * 4);
        for i in 0..frames {
            let v = ((i as f64 * 440.0 * std::f64::consts::TAU / f64::from(rate)).sin() * 18_000.0) as i16;
            pcm.extend_from_slice(&v.to_le_bytes());
            pcm.extend_from_slice(&v.to_le_bytes());
        }
        let mut w = TrackAudioWriter::new(&dir, "abc123", 0, rate, 2);
        for chunk in pcm.chunks(4_096) {
            w.write(chunk).unwrap();
        }
        let sum = w.finish().unwrap();
        assert_eq!(sum.ext, "m4a");
        assert!(sum.out_bytes < (pcm.len() as u64) / 6, "AAC should compress >6x, got {}", sum.out_bytes);
        let m4a = track_m4a_path(&dir, "abc123", 0);
        let (dec_rate, dec_ch, dec_pcm) = decode_m4a_to_pcm(&m4a);
        assert_eq!((dec_rate, dec_ch), (48_000, 2));
        let dec_frames = dec_pcm.len() / 2;
        assert!(
            (dec_frames as i64 - frames as i64).abs() < 4_800,
            "decoded frames {dec_frames} vs expected {frames}"
        );
        let peak = dec_pcm.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
        assert!(peak > 12_000, "decoded sine peak too low: {peak}");

        // Pure silence -> 16-byte .silent sentinel, no .m4a created
        let mut sw = TrackAudioWriter::new(&dir, "abc123", 1, rate, 2);
        sw.write(&vec![0u8; 48_000 * 4]).unwrap();
        let ssum = sw.finish().unwrap();
        assert_eq!(ssum.ext, "silent");
        assert_eq!(ssum.out_bytes, 16);
        assert!(!track_m4a_path(&dir, "abc123", 1).exists());
        assert_eq!(std::fs::read(track_silent_path(&dir, "abc123", 1)).unwrap(), SILENT_MAGIC);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn leading_silence_preserves_exact_timing() {
        let dir = std::env::temp_dir().join(format!("bink_audio_lead_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let rate = 48_000u32;
        let half = (rate as usize) / 2;
        let mut w = TrackAudioWriter::new(&dir, "lead00", 0, rate, 2);
        // 0.5s silence followed by 0.5s 440 Hz tone
        w.write(&vec![0u8; half * 4]).unwrap();
        let mut tone = Vec::with_capacity(half * 4);
        for i in 0..half {
            let v = ((i as f64 * 440.0 * std::f64::consts::TAU / f64::from(rate)).sin() * 20_000.0) as i16;
            tone.extend_from_slice(&v.to_le_bytes());
            tone.extend_from_slice(&v.to_le_bytes());
        }
        w.write(&tone).unwrap();
        let sum = w.finish().unwrap();
        assert_eq!(sum.ext, "m4a");

        let (_, _, dec) = decode_m4a_to_pcm(&track_m4a_path(&dir, "lead00", 0));
        let early_peak = dec[..(rate as usize * 4 / 10) * 2]
            .iter()
            .map(|s| s.unsigned_abs())
            .max()
            .unwrap_or(0);
        let late_peak = dec[(rate as usize * 6 / 10) * 2..(rate as usize * 9 / 10) * 2]
            .iter()
            .map(|s| s.unsigned_abs())
            .max()
            .unwrap_or(0);
        assert!(early_peak < 500, "leading silence leaked: {early_peak}");
        assert!(late_peak > 12_000, "delayed tone missing: {late_peak}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn valid_track_counts_rejects_corrupt_and_temp_files() {
        let dir = std::env::temp_dir().join(format!("bink_audio_valid_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        std::fs::write(track_m4a_path(&dir, "abc", 0), vec![0xAA; 512]).unwrap();
        std::fs::write(track_m4a_path(&dir, "abc", 1), []).unwrap(); // corrupt 0-byte .m4a
        std::fs::write(dir.join("abc.a2.tmp.m4a"), vec![0xAA; 512]).unwrap(); // temp file
        std::fs::write(track_silent_path(&dir, "abc", 3), SILENT_MAGIC).unwrap();

        let counts = build_valid_track_counts(&dir).unwrap();
        assert!(is_movie_audio_cooked(&counts, "abc", 2), "track 0 (.m4a) + track 3 (.silent) = 2 valid");
        assert!(!is_movie_audio_cooked(&counts, "abc", 3), "corrupt 0-byte and .tmp.m4a must not count");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn done_file_only_after_all_movies() {
        let dir = std::env::temp_dir().join(format!("bink_audio_done_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let movie = |idx: usize, audio_tracks: u32| MovieEntry {
            idx,
            rpf_path: dir.join("missing.rpf"),
            source_label: String::new(),
            off: 0,
            len: 0,
            magic: *b"KB2n",
            width: 16,
            height: 16,
            frames: 1,
            fps_num: 30,
            fps_den: 1,
            flags: 0,
            audio_tracks,
            fp16: [idx as u8; 16],
        };
        let entries = [movie(0, 1), movie(1, 0)];
        let done = dir.join(DONE_FILE);
        let no_dll = dir.join("no.dll");
        let run = |selected: &[usize]| {
            cook_audio(&entries, selected, &no_dll, &no_dll, &no_dll, &no_dll, &dir, &dir, 1, false)
        };

        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&done, DONE_FILE_CONTENTS).unwrap();
        assert!(run(&[0, 1]).is_err(), "missing valid track + missing DLL must fail");
        assert!(!done.exists(), "stale done marker must be cleared on pending work");

        std::fs::write(track_silent_path(&dir, &entries[0].fp_hex(), 0), SILENT_MAGIC).unwrap();
        run(&[0]).unwrap();
        assert!(!done.exists(), "partial selection must not write done marker");
        run(&[0, 1]).unwrap();
        assert!(done.exists(), "full selection with all valid tracks writes done marker");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
