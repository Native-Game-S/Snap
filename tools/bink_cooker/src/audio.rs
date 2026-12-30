//! Offline KB2 audio extraction: every audio track of a movie becomes a plain 16-bit PCM file
//! `assets/movies_pc/audio/<fp16>.a<track id>.wav`. A fully silent track is written with no
//! samples, so it takes no space and is still recognised as done on the next run.

use anyhow::{Context, Result, bail};
use rustc_hash::FxHashSet;
use std::ffi::c_void;
use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::{
    BINKFROMMEMORY, BINKNOFRAMEBUFFERS, BINKNOSKIP, BINKNOTHREADEDIO, BinkHeaderMem,
    LOAD_WITH_ALTERED_SEARCH_PATH, MovieEntry,
};

const WAV_HEADER: usize = 44;
/// Written after the audio of every movie is there; the launcher checks for it.
const DONE_FILE: &str = "complete";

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

struct WavWriter {
    out: BufWriter<File>,
    tmp: PathBuf,
    path: PathBuf,
    rate: u32,
    channels: u32,
    bytes: u64,
    peak: u16,
}

impl WavWriter {
    fn create(path: PathBuf, rate: u32, channels: u32) -> Result<Self> {
        let tmp = path.with_extension("wav.tmp");
        let mut out = BufWriter::new(
            File::create(&tmp).with_context(|| format!("create {}", tmp.display()))?,
        );
        out.write_all(&wav_header(rate, channels, 0))?;
        Ok(Self { out, tmp, path, rate, channels, bytes: 0, peak: 0 })
    }

    fn write(&mut self, pcm: &[u8]) -> Result<()> {
        for s in pcm.chunks_exact(2) {
            self.peak = self.peak.max(i16::from_le_bytes([s[0], s[1]]).unsigned_abs());
        }
        self.bytes += pcm.len() as u64;
        Ok(self.out.write_all(pcm)?)
    }

    fn finish(mut self) -> Result<(f64, u16)> {
        self.out.flush()?;
        let mut f = self.out.into_inner().map_err(|e| e.into_error())?;
        let kept = if self.peak == 0 { 0 } else { u32::try_from(self.bytes).context("WAV over 4 GiB")? };
        f.set_len(WAV_HEADER as u64 + u64::from(kept))?;
        f.seek(SeekFrom::Start(0))?;
        f.write_all(&wav_header(self.rate, self.channels, kept))?;
        drop(f);
        std::fs::rename(&self.tmp, &self.path)
            .with_context(|| format!("write {}", self.path.display()))?;
        let seconds = self.bytes as f64 / f64::from(self.rate * self.channels * 2);
        Ok((seconds, self.peak))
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

    /// Decodes all audio tracks in one pass. No video frame is decoded.
    fn extract(&self, kb2: &[u8], tracks: u32, out_dir: &Path, fp: &str) -> Result<Vec<TrackSummary>> {
        let flags = BINKFROMMEMORY | BINKNOFRAMEBUFFERS | BINKNOSKIP | BINKNOTHREADEDIO;
        let bink = unsafe { (self.open)(kb2.as_ptr(), flags) };
        if bink.is_null() {
            bail!("BinkOpen failed for {fp}");
        }
        let mut open: Vec<(*mut BinkTrackMem, u32, WavWriter)> = Vec::new();
        let result = (|| -> Result<Vec<TrackSummary>> {
            for i in 0..tracks {
                let id = unsafe { (self.track_id)(bink, i) };
                let t = unsafe { (self.open_track)(bink, i) };
                if t.is_null() {
                    bail!("BinkOpenTrack({i}) failed for {fp}");
                }
                let (rate, channels) = unsafe { ((*t).frequency, (*t).channels) };
                match WavWriter::create(track_path(out_dir, fp, id), rate, channels) {
                    Ok(w) => open.push((t, id, w)),
                    Err(e) => {
                        unsafe { (self.close_track)(t) };
                        return Err(e);
                    }
                }
            }
            let max = open.iter().map(|(t, ..)| unsafe { (**t).max_size }).max().unwrap_or(0);
            let mut pcm = vec![0u64; max as usize / 8 + 1];
            let frames = unsafe { (*bink).frames };
            for frame in 1..=frames {
                for (t, _, w) in &mut open {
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
            let mut out = Vec::new();
            for (t, id, w) in open.drain(..) {
                unsafe { (self.close_track)(t) };
                let (rate, channels) = (w.rate, w.channels);
                let (seconds, peak) = w.finish()?;
                out.push(TrackSummary { id, rate, channels, seconds, peak });
            }
            Ok(out)
        })();
        for (t, ..) in open.drain(..) {
            unsafe { (self.close_track)(t) };
        }
        unsafe { (self.close)(bink) };
        result
    }
}

fn track_path(out_dir: &Path, fp: &str, id: u32) -> PathBuf {
    out_dir.join(format!("{fp}.a{id}.wav"))
}

/// The number of finished tracks of a movie: the `.wav` names appear only after a full write.
fn cooked_tracks(names: &FxHashSet<String>, fp: &str, tracks: u32) -> bool {
    let prefix = format!("{fp}.a");
    names.iter().filter(|n| n.starts_with(&prefix) && n.ends_with(".wav")).count() >= tracks as usize
}

fn progress(done: usize, total: usize) {
    println!("@@PROGRESS step=movie_audio done={done} total={total}");
    let _ = std::io::stdout().flush();
}

/// Extracts the audio of `selected` movies that have any and are not done yet.
pub fn cook_audio(
    entries: &[MovieEntry],
    selected: &[usize],
    bink_dll: &Path,
    out_dir: &Path,
    force: bool,
) -> Result<()> {
    std::fs::create_dir_all(out_dir)
        .with_context(|| format!("create {}", out_dir.display()))?;
    let names: FxHashSet<String> = std::fs::read_dir(out_dir)?
        .filter_map(|e| Some(e.ok()?.file_name().to_string_lossy().into_owned()))
        .collect();
    let mut seen = FxHashSet::default();
    let with_audio: Vec<&MovieEntry> = selected
        .iter()
        .filter_map(|&i| entries.get(i))
        .filter(|e| e.audio_tracks > 0 && e.magic.starts_with(b"KB2") && seen.insert(e.fp16))
        .collect();
    let todo: Vec<&MovieEntry> = with_audio
        .iter()
        .copied()
        .filter(|e| force || !cooked_tracks(&names, &e.fp_hex(), e.audio_tracks))
        .collect();
    println!(
        "Movie audio: {} movies with sound, {} already extracted, {} to do",
        with_audio.len(),
        with_audio.len() - todo.len(),
        todo.len()
    );
    let done_file = out_dir.join(DONE_FILE);
    if todo.is_empty() {
        if selected.len() == entries.len() {
            std::fs::write(&done_file, [])?;
        }
        return Ok(());
    }
    if done_file.exists() {
        std::fs::remove_file(&done_file)?;
    }
    let skipped = with_audio.len() - todo.len();
    progress(skipped, with_audio.len());
    let reader = BinkAudioReader::load(bink_dll)?;
    let (mut silent, mut failed) = (0usize, 0usize);
    for (n, e) in todo.iter().enumerate() {
        let fp = e.fp_hex();
        let run = || -> Result<Vec<TrackSummary>> {
            let mut f = File::open(&e.rpf_path)?;
            f.seek(SeekFrom::Start(e.off))?;
            let mut kb2 = vec![0u8; e.len as usize];
            f.read_exact(&mut kb2)?;
            reader.extract(&kb2, e.audio_tracks, out_dir, &fp)
        };
        match run() {
            Ok(tracks) => {
                for t in &tracks {
                    silent += usize::from(t.peak == 0);
                    println!(
                        "[audio {}/{}] {} track={} {} Hz {} ch {:.2}s peak={:.1}%",
                        n + 1,
                        todo.len(),
                        &fp[..12],
                        t.id,
                        t.rate,
                        t.channels,
                        t.seconds,
                        f64::from(t.peak) * 100.0 / 32768.0
                    );
                }
            }
            Err(err) => {
                failed += 1;
                eprintln!("ERROR audio {fp}: {err:#}");
            }
        }
        progress(skipped + n + 1, with_audio.len());
    }
    println!(
        "Movie audio finished: {} movies extracted, {silent} silent tracks, {failed} failed",
        todo.len() - failed
    );
    if failed > 0 {
        bail!("audio extraction failed for {failed} movie(s)");
    }
    if selected.len() == entries.len() {
        std::fs::write(&done_file, [])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_is_complete_and_silence_takes_no_space() {
        let dir = std::env::temp_dir().join(format!("bink_audio_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for (fill, kept) in [(7u8, 1920usize), (0, 0)] {
            let path = track_path(&dir, "abc", u32::from(fill));
            let mut w = WavWriter::create(path.clone(), 48_000, 2).unwrap();
            w.write(&[fill; 1920]).unwrap();
            let (seconds, _) = w.finish().unwrap();
            assert!((seconds - 0.01).abs() < 1e-9);
            let b = std::fs::read(&path).unwrap();
            assert_eq!(b.len(), WAV_HEADER + kept);
            assert_eq!(b[..WAV_HEADER], wav_header(48_000, 2, kept as u32));
        }
        let names: FxHashSet<String> = ["abc.a0.wav", "abc.a7.wav.tmp"].map(String::from).into_iter().collect();
        assert!(cooked_tracks(&names, "abc", 1));
        assert!(!cooked_tracks(&names, "abc", 2));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn done_file_only_after_all_movies() {
        let dir = std::env::temp_dir().join(format!("bink_audio_done_{}", std::process::id()));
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
        let run = |selected: &[usize]| cook_audio(&entries, selected, &dir.join("no.dll"), &dir, false);

        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&done, []).unwrap();
        assert!(run(&[0, 1]).is_err(), "nothing extracted, no DLL");
        assert!(!done.exists());
        std::fs::write(track_path(&dir, &entries[0].fp_hex(), 0), []).unwrap();
        run(&[0]).unwrap();
        assert!(!done.exists(), "only a part was asked for");
        run(&[0, 1]).unwrap();
        assert!(done.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
