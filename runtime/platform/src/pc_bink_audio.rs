//! Movie sound: feeds the PCM tracks that `bink_cooker` extracted offline
//! (`assets/movies_pc/audio/<fp16>.a<track>.wav`) to the game's own movie sound input.
//!
//! The game registers one sound object per open movie (`exe+0x1a9b300`) and its audio engine plays
//! the object's ring buffer itself, so volume sliders, position and distance are the game's. The
//! ring holds two segments of 1/16 s; one background thread refills it, as Bink's own thread did.

use std::ffi::c_void;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
};

use crate::pc_log;

/// The game's movie sound open function, and the first bytes that identify it.
const RVA_MOVIE_SOUND_OPEN: usize = 0x01a9_b300;
const MOVIE_SOUND_OPEN_CODE: [u8; 16] = [
    0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xec, 0x28, 0x4c, 0x8b, 0xb4, 0x24,
];
/// The allocate / free functions it calls; the game sets them while it starts.
const RVA_MOVIE_SOUND_ALLOC: usize = 0x09dc_62f0;
const RVA_MOVIE_SOUND_FREE: usize = 0x09dc_6310;

/// Sound object the open function fills in: size and the fields used here.
const SOUND_BYTES: usize = 0x1c0;
const SOUND_SEGMENT_BYTES: usize = 0x98;
const SOUND_READY: usize = 0x170;
const SOUND_LOCK: usize = 0x178;
const SOUND_UNLOCK: usize = 0x180;
const SOUND_PAUSE: usize = 0x198;
const SOUND_CLOSE: usize = 0x1a8;

type OpenFn = unsafe extern "system" fn(*mut u8, u32, u32, u32, *mut c_void) -> i32;
type ReadyFn = unsafe extern "system" fn(*mut u8) -> i32;
type LockFn = unsafe extern "system" fn(*mut u8, *mut *mut u8, *mut u32) -> i32;
type UnlockFn = unsafe extern "system" fn(*mut u8, u32) -> i32;
type PauseFn = unsafe extern "system" fn(*mut u8, i32) -> i32;
type CloseFn = unsafe extern "system" fn(*mut u8);

/// Sound handed over ahead of the shown picture. Covers the ring (1/8 s) and uneven frames.
const LEAD_MS: u64 = 250;
/// Waiting this long for the picture has emptied the ring.
const RING_DRY: Duration = Duration::from_millis(62);
const FEED_INTERVAL: Duration = Duration::from_millis(10);

fn game_sound_open() -> Option<OpenFn> {
    unsafe {
        let base = GetModuleHandleW(std::ptr::null()) as usize;
        if base == 0 {
            return None;
        }
        let nt = base + *((base + 0x3c) as *const u32) as usize;
        let image_bytes = *((nt + 0x50) as *const u32) as usize;
        if image_bytes < RVA_MOVIE_SOUND_FREE + 8
            || *((base + RVA_MOVIE_SOUND_OPEN) as *const [u8; 16]) != MOVIE_SOUND_OPEN_CODE
            || *((base + RVA_MOVIE_SOUND_ALLOC) as *const usize) == 0
            || *((base + RVA_MOVIE_SOUND_FREE) as *const usize) == 0
        {
            return None;
        }
        Some(std::mem::transmute::<usize, OpenFn>(base + RVA_MOVIE_SOUND_OPEN))
    }
}

struct WavFile {
    file: File,
    rate: u32,
    channels: u32,
    /// Bytes of PCM, a whole number of blocks.
    len: u64,
}

const WAV_HEADER: u64 = 44;

impl WavFile {
    /// Opens a file in the exact layout `bink_cooker` writes.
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
            return Err(std::io::Error::other("not a bink_cooker PCM file"));
        }
        Ok(Self { file, rate, channels, len: data - data % u64::from(channels * 2) })
    }

    fn block(&self) -> u64 {
        u64::from(self.channels * 2)
    }

    fn read(&mut self, at: u64, out: &mut [u8]) -> std::io::Result<()> {
        self.file.seek(SeekFrom::Start(WAV_HEADER + at))?;
        self.file.read_exact(out)
    }
}

/// What the movie shows now. Positions are PCM bytes and keep growing over loops.
#[derive(Clone, Copy, Default)]
struct Picture {
    shown: bool,
    paused: bool,
    looping: bool,
    /// Start of the current pass, a multiple of the track length.
    pass: u64,
    at: u64,
}

/// The game's sound object. Every call into it is made with the owning lock held.
struct GameSound {
    object: Box<[u64; SOUND_BYTES / 8]>,
    open: bool,
}

impl GameSound {
    unsafe fn create(open: OpenFn, wav: &WavFile, flags: u32, bink: *mut c_void) -> Option<Self> {
        let mut s = Self { object: Box::new([0; SOUND_BYTES / 8]), open: false };
        s.open = unsafe { open(s.ptr(), wav.rate, wav.channels, flags, bink) } != 0;
        s.open.then_some(s)
    }

    fn ptr(&mut self) -> *mut u8 {
        self.object.as_mut_ptr().cast()
    }

    unsafe fn field<T: Copy>(&mut self, offset: usize) -> T {
        unsafe { self.ptr().add(offset).cast::<T>().read_unaligned() }
    }

    fn segment_bytes(&mut self) -> u64 {
        u64::from(unsafe { self.field::<u32>(SOUND_SEGMENT_BYTES) })
    }

    fn ready(&mut self) -> bool {
        unsafe { self.field::<ReadyFn>(SOUND_READY)(self.ptr()) != 0 }
    }

    fn pause(&mut self, on: bool) {
        unsafe { self.field::<PauseFn>(SOUND_PAUSE)(self.ptr(), i32::from(on)) };
    }

    /// Hands one whole segment to the game.
    fn submit(&mut self, fill: impl FnOnce(&mut [u8])) -> bool {
        let (mut data, mut len) = (std::ptr::null_mut(), 0u32);
        unsafe {
            if self.field::<LockFn>(SOUND_LOCK)(self.ptr(), &mut data, &mut len) == 0
                || data.is_null()
            {
                return false;
            }
            fill(std::slice::from_raw_parts_mut(data, len as usize));
            self.field::<UnlockFn>(SOUND_UNLOCK)(self.ptr(), len) != 0
        }
    }

    fn close(&mut self) {
        if std::mem::take(&mut self.open) {
            unsafe { self.field::<CloseFn>(SOUND_CLOSE)(self.ptr()) };
        }
    }
}

struct Feed {
    sound: GameSound,
    wav: WavFile,
    /// Next byte to hand over, on the same scale as `Picture::at`.
    next: u64,
    written: u64,
    realigned: u32,
    paused: bool,
    waiting_since: Option<Instant>,
}

impl Feed {
    fn move_to(&mut self, at: u64) {
        // Segments need not hold whole blocks, so keep the channel order of what is already sent.
        self.next = at + self.written % self.wav.block();
        self.realigned += u32::from(self.written > 0);
        self.waiting_since = None;
    }

    fn service(&mut self, p: Picture) {
        if !self.sound.open {
            return;
        }
        if p.paused != self.paused {
            self.paused = p.paused;
            self.sound.pause(p.paused);
            if !p.paused && self.written > 0 {
                self.move_to(p.at);
            }
        }
        if !p.shown || p.paused {
            return;
        }
        let lead = u64::from(self.wav.rate) * self.wav.block() * LEAD_MS / 1000;
        let segment = self.sound.segment_bytes();
        // Behind: the game did not play it. Ahead: the picture went back.
        if self.next < p.at || self.next > p.at + lead {
            self.move_to(p.at);
        }
        while (p.looping || self.next < p.pass + self.wav.len) && self.sound.ready() {
            if self.next + segment > p.at + lead {
                self.waiting_since.get_or_insert_with(Instant::now);
                return;
            }
            if self.waiting_since.take().is_some_and(|t| t.elapsed() > RING_DRY) {
                self.move_to(p.at);
            }
            let (mut at, mut failed) = (self.next % self.wav.len, false);
            let wav = &mut self.wav;
            let sent = self.sound.submit(|out| {
                let mut done = 0;
                while done < out.len() && !failed {
                    let n = (wav.len - at).min((out.len() - done) as u64) as usize;
                    failed = wav.read(at, &mut out[done..done + n]).is_err();
                    done += if failed { 0 } else { n };
                    at = 0;
                    if !p.looping {
                        break;
                    }
                }
                out[done..].fill(0);
            });
            if failed {
                pc_log!("WARN: movie audio read failed at byte {}, sound stopped", self.next);
                self.sound.close();
                return;
            }
            if !sent {
                return;
            }
            self.next += segment;
            self.written += segment;
        }
    }
}

struct Track {
    picture: Mutex<Picture>,
    feed: Mutex<Feed>,
    rate: u32,
    block: u64,
    len: u64,
}
// The game's own movie sound code is called from Bink's thread and from the closing thread.
unsafe impl Send for Track {}
unsafe impl Sync for Track {}

#[derive(Default)]
struct Feeder {
    tracks: Mutex<Vec<Arc<Track>>>,
    added: Condvar,
}

fn feeder() -> &'static Feeder {
    static FEEDER: OnceLock<Feeder> = OnceLock::new();
    static THREAD: OnceLock<()> = OnceLock::new();
    let f = FEEDER.get_or_init(Feeder::default);
    THREAD.get_or_init(|| {
        let spawned = std::thread::Builder::new().name("pc-movie-sound".into()).spawn(move || {
            unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) };
            loop {
                let tracks = {
                    let mut list = f.tracks.lock();
                    while list.is_empty() {
                        f.added.wait(&mut list);
                    }
                    list.clone()
                };
                for t in tracks {
                    let mut feed = t.feed.lock();
                    let picture = *t.picture.lock();
                    feed.service(picture);
                }
                std::thread::sleep(FEED_INTERVAL);
            }
        });
        if let Err(e) = spawned {
            pc_log!("WARN: movie audio thread: {e}");
        }
    });
    f
}

/// The sound of one open movie.
#[derive(Default)]
pub struct MovieAudio {
    tracks: Vec<Arc<Track>>,
}

impl MovieAudio {
    /// `ids` are the Bink track ids the game asked for, none for a movie it wants silent. `bink`
    /// is the movie handle, already filled in: the game reads its length and finds the sound by it.
    pub unsafe fn open(dir: &Path, fp: &str, ids: &[u32], flags: u32, bink: *mut c_void) -> Self {
        if ids.is_empty() {
            return Self::default();
        }
        let Some(open) = game_sound_open() else {
            static ONCE: OnceLock<()> = OnceLock::new();
            ONCE.get_or_init(|| pc_log!("WARN: the game's movie sound input is unavailable, movies are silent"));
            return Self::default();
        };
        unsafe { Self::open_with(open, dir, fp, ids, flags, bink) }
    }

    unsafe fn open_with(
        open: OpenFn,
        dir: &Path,
        fp: &str,
        ids: &[u32],
        flags: u32,
        bink: *mut c_void,
    ) -> Self {
        let mut tracks = Vec::new();
        for id in ids {
            let path = dir.join(format!("{fp}.a{id}.wav"));
            let wav = match WavFile::open(&path) {
                Ok(w) if w.len == 0 => continue, // the original track is silent
                Ok(w) => w,
                Err(e) => {
                    pc_log!("WARN: movie audio {}: {e}", path.display());
                    continue;
                }
            };
            let Some(sound) = (unsafe { GameSound::create(open, &wav, flags, bink) }) else {
                // Expected on the first open of every movie, which the game closes again at once and
                // gives no sound memory. The open log line shows it as `playing=0`.
                continue;
            };
            tracks.push(Arc::new(Track {
                picture: Mutex::new(Picture::default()),
                rate: wav.rate,
                block: wav.block(),
                len: wav.len,
                feed: Mutex::new(Feed {
                    sound,
                    wav,
                    next: 0,
                    written: 0,
                    realigned: 0,
                    paused: false,
                    waiting_since: None,
                }),
            }));
        }
        if !tracks.is_empty() {
            let f = feeder();
            f.tracks.lock().extend(tracks.iter().cloned());
            f.added.notify_one();
        }
        Self { tracks }
    }

    pub fn track_count(&self) -> u32 {
        self.tracks.len() as u32
    }

    /// Call when the frame at `seconds` is shown.
    pub fn shown(&self, seconds: f64, looping: bool) {
        for t in &self.tracks {
            let mut p = t.picture.lock();
            p.shown = true;
            p.looping = looping;
            p.at = p.pass + (seconds * f64::from(t.rate)) as u64 * t.block;
        }
    }

    /// The movie starts again after its last frame.
    pub fn looped(&self) {
        for t in &self.tracks {
            let mut p = t.picture.lock();
            p.pass += t.len;
            p.at = p.pass;
        }
    }

    pub fn set_paused(&self, paused: bool) {
        for t in &self.tracks {
            t.picture.lock().paused = paused;
        }
    }

    /// Must run before the movie handle is freed. Returns the seconds of sound the game took and
    /// how often it was realigned with the picture, per track.
    pub fn close(&mut self) -> Vec<(f64, u32)> {
        let closing = std::mem::take(&mut self.tracks);
        if !closing.is_empty() {
            feeder().tracks.lock().retain(|t| !closing.iter().any(|c| Arc::ptr_eq(c, t)));
        }
        let closed = |t: Arc<Track>| {
            let mut feed = t.feed.lock();
            feed.sound.close();
            (feed.written as f64 / (f64::from(t.rate) * t.block as f64), feed.realigned)
        };
        closing.into_iter().map(closed).collect()
    }
}

impl Drop for MovieAudio {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    const RATE: u32 = 48_000;
    const SEGMENT: usize = RATE as usize * 2 / 8;

    /// Stands in for the game: the same layout and rules, with a two-segment ring that a clock empties.
    struct FakeGame {
        play: AtomicBool,
        closed: AtomicU32,
        ring: Mutex<Vec<(Instant, Vec<u8>)>>,
        /// Every segment with the moment its first sample was heard.
        heard: Mutex<Vec<(Instant, u32)>>,
        buffer: Mutex<Vec<u8>>,
    }

    impl FakeGame {
        fn new() -> Box<Self> {
            Box::new(Self {
                play: AtomicBool::new(true),
                closed: AtomicU32::new(0),
                ring: Mutex::default(),
                heard: Mutex::default(),
                buffer: Mutex::new(vec![0; SEGMENT]),
            })
        }
    }

    const SEGMENT_TIME: Duration = Duration::from_micros(62_500);

    unsafe fn game<'a>(s: *mut u8) -> &'a FakeGame {
        unsafe { &*s.add(0x74).cast::<*const FakeGame>().read_unaligned() }
    }

    unsafe extern "system" fn open(s: *mut u8, rate: u32, ch: u32, _: u32, bink: *mut c_void) -> i32 {
        assert_eq!((rate, ch), (RATE, 2));
        unsafe {
            s.add(0x74).cast::<*mut c_void>().write_unaligned(bink);
            s.add(SOUND_SEGMENT_BYTES).cast::<u32>().write_unaligned(SEGMENT as u32);
            for (at, f) in [
                (SOUND_READY, ready as *const () as usize),
                (SOUND_LOCK, lock as *const () as usize),
                (SOUND_UNLOCK, unlock as *const () as usize),
                (SOUND_PAUSE, pause as *const () as usize),
                (SOUND_CLOSE, close as *const () as usize),
            ] {
                s.add(at).cast::<usize>().write_unaligned(f);
            }
        }
        1
    }
    unsafe extern "system" fn ready(s: *mut u8) -> i32 {
        let g = unsafe { game(s) };
        let mut ring = g.ring.lock();
        if g.play.load(Ordering::Relaxed) {
            ring.retain(|(start, _)| start.elapsed() < SEGMENT_TIME);
        }
        let paused = unsafe { s.add(0x80).cast::<i32>().read_unaligned() } != 0;
        i32::from(!paused && ring.len() < 2)
    }
    unsafe extern "system" fn lock(s: *mut u8, data: *mut *mut u8, len: *mut u32) -> i32 {
        unsafe {
            *data = game(s).buffer.lock().as_mut_ptr();
            *len = SEGMENT as u32;
        }
        1
    }
    unsafe extern "system" fn unlock(s: *mut u8, len: u32) -> i32 {
        assert_eq!(len as usize, SEGMENT);
        let g = unsafe { game(s) };
        let data = g.buffer.lock().clone();
        let mut ring = g.ring.lock();
        let start = ring.last().map_or(Instant::now(), |(t, _)| *t + SEGMENT_TIME);
        g.heard.lock().push((start, u32::from_le_bytes(data[..4].try_into().unwrap())));
        ring.push((start, data));
        1
    }
    unsafe extern "system" fn pause(s: *mut u8, on: i32) -> i32 {
        unsafe { s.add(0x80).cast::<i32>().write_unaligned(on) };
        on
    }
    unsafe extern "system" fn close(s: *mut u8) {
        unsafe { game(s) }.closed.fetch_add(1, Ordering::Relaxed);
    }

    /// Two seconds of stereo where every block holds its own number.
    fn numbered_wav(tag: &str) -> (std::path::PathBuf, String) {
        let name = format!("movie_audio_{tag}_{}", std::process::id());
        let path = std::env::temp_dir().join(format!("{name}.a0.wav"));
        let data = RATE * 2 * 4;
        let mut b = Vec::new();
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
        (0..RATE * 2).for_each(|i| b.extend_from_slice(&i.to_le_bytes()));
        std::fs::write(&path, &b).unwrap();
        (path, name)
    }

    fn start(g: &FakeGame, path: &Path, name: &str) -> MovieAudio {
        let bink = std::ptr::from_ref(g).cast_mut().cast();
        let a = unsafe { MovieAudio::open_with(open, path.parent().unwrap(), name, &[0], 0, bink) };
        assert_eq!(a.track_count(), 1);
        a
    }

    fn play(a: &MovieAudio, frames: std::ops::Range<u32>, looping: bool) -> Instant {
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
    fn stays_with_the_picture_over_loops_and_pauses() {
        let (path, name) = numbered_wav("loop");
        let g = FakeGame::new();
        let mut a = start(&g, &path, &name);
        std::thread::sleep(Duration::from_millis(80));
        assert!(g.heard.lock().is_empty(), "nothing before the first picture");

        let t0 = play(&a, 0..60, true);
        a.looped();
        play(&a, 0..30, true);
        let heard = std::mem::take(&mut *g.heard.lock());
        for w in heard.windows(2) {
            assert_eq!((w[0].1 + SEGMENT as u32 / 4) % (RATE * 2), w[1].1, "no gap, also over the loop");
        }
        assert_eq!(heard[0].1, 0);
        for (at, block) in &heard {
            let picture = at.duration_since(t0).as_secs_f64() % 2.0;
            let off = (f64::from(*block) / f64::from(RATE) - picture).abs();
            assert!(off.min(2.0 - off) < 0.15, "sound {off:.3} s off at {picture:.3}");
        }

        a.set_paused(true);
        std::thread::sleep(Duration::from_millis(60));
        g.heard.lock().clear();
        std::thread::sleep(Duration::from_millis(150));
        assert!(g.heard.lock().is_empty(), "a paused movie is silent");
        a.set_paused(false);
        play(&a, 30..36, true);
        let resumed = g.heard.lock()[0].1;
        assert!((RATE * 28 / 30..RATE * 34 / 30).contains(&resumed), "resumed at {resumed}");

        let (seconds, realigned) = a.close()[0];
        assert!(seconds > 3.0 && realigned == 1, "{seconds} {realigned}");
        drop(a);
        assert_eq!(g.closed.load(Ordering::Relaxed), 1);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn follows_jumps_stalls_and_sounds_the_game_does_not_play() {
        let (path, name) = numbered_wav("jump");
        let g = FakeGame::new();
        let a = start(&g, &path, &name);
        play(&a, 0..10, false);
        a.shown(1.5, false);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(g.heard.lock().last().unwrap().1 / RATE, 1, "jump forward");
        a.shown(0.2, false);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(g.heard.lock().last().unwrap().1 / RATE, 0, "jump back");

        std::thread::sleep(Duration::from_millis(500));
        let stalled = g.heard.lock().last().unwrap().1;
        assert!(stalled < RATE * 45 / 100, "sound waits for a stalled picture, sent {stalled}");
        g.heard.lock().clear();
        play(&a, 8..14, false);
        let first = g.heard.lock()[0].1;
        assert!(first < RATE * 9 / 30 + RATE / 100, "back in step after the stall, at {first}");

        // The end: only the rest of the track, then nothing.
        play(&a, 50..60, false);
        std::thread::sleep(Duration::from_millis(400));
        let last = g.heard.lock().last().unwrap().1;
        assert!(last < RATE * 2 && last > RATE * 18 / 10, "{last}");

        // Out of range: the game leaves the ring full, then takes sound again.
        let quiet = FakeGame::new();
        quiet.play.store(false, Ordering::Relaxed);
        let b = start(&quiet, &path, &name);
        play(&b, 0..20, false);
        assert_eq!(quiet.heard.lock().len(), 2);
        quiet.play.store(true, Ordering::Relaxed);
        play(&b, 20..26, false);
        let back = quiet.heard.lock()[2].1;
        assert!((RATE * 18 / 30..RATE * 24 / 30).contains(&back), "rejoined at {back}");
        drop((a, b));
        assert_eq!(quiet.closed.load(Ordering::Relaxed), 1);
        std::fs::remove_file(&path).unwrap();
    }
}
