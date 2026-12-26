//! Pure Windows Native XMA2 Audio Decoder (`audDecoderXma2`, format == 5).
//!
//! Replaces RAGE's Xbox-specific `audDecoderXma2` (`vtable 0x065f4fc0`) methods directly at build
//! time via `tools/pe_relinker` (`Init`, `Shutdown`, `SubmitPacket`, `Update`, `Abort`,
//! `ClearBuffer`). Zero Xbox `AcpHal.dll`, zero `ApuMap*`, zero `APU_HEAP`, zero
//! `SubmitCommandList`, zero GPL/LGPL dependencies.
//!
//! Decodes XMA2 frames natively through Microsoft Windows' built-in `WMADMOD.DLL`
//! (`CLSID_CWMADecMediaObject`, `WAVE_FORMAT_WMAUDIO3 = 0x0162`, `wEncodeOptions = 0x00D6`),
//! streaming decoded 16-bit PCM directly into RAGE's embedded `audRingBuffer` (`this + 0x10`)
//! while preserving exact sample offsets (`playBegin`/`playEnd`) and loop points
//! (`loopBegin`/`loopEnd`) required by `audGranularSubmix` vehicle engine synthesis.

use parking_lot::Mutex;
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicI64, AtomicU32, AtomicU64, Ordering};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;

// =============================================================================
// RAGE `audDecoderXma2` (sizeof = 0x2028) & `audPacket` ABI Offsets (v1.0.2.1)
// =============================================================================

const RVA_AUD_RING_WRITE: usize = 0x04e6_4f00;
const RVA_AUD_RING_RESET: usize = 0x04ee_9b80;
const RVA_AUD_XMA2_QUERY_AVAIL: usize = 0x04e6_27c0;

const OFF_FORMAT: usize = 0x08;
const OFF_CLAMPED_SR: usize = 0x0c;
const OFF_RING_BUF: usize = 0x10;
const OFF_RING_CAP_BYTES: usize = 0x1c;
const OFF_SLOT0: usize = 0x1f68;
const SLOT_STRIDE: usize = 0x48;
const SLOT_OFF_HW_CTX: usize = 0x00;
const SLOT_OFF_TOTAL_SAMPLES: usize = 0x18;
const SLOT_OFF_DECODED_SAMPLES: usize = 0x1c;
const SLOT_OFF_IS_LOOPING: usize = 0x28;
const SLOT_OFF_ACTIVE: usize = 0x34;
const SLOT_OFF_FLAG33: usize = 0x44;
const OFF_READ_SLOT: usize = 0x1ff8;
const OFF_WRITE_SLOT: usize = 0x1ffc;
const OFF_STATE: usize = 0x2000;
const OFF_NUM_CHANNELS: usize = 0x2004;
const OFF_RAW_SAMPLE_RATE: usize = 0x2008;
const OFF_SAMPLES_CONSUMED: usize = 0x200c;
const OFF_BYTES_SUBMITTED: usize = 0x2010;
const OFF_NUM_PACKETS_QUEUED: usize = 0x2014;
const OFF_READY_FOR_MORE: usize = 0x2018;
const OFF_ABORT_CURRENT: usize = 0x2019;
const OFF_SEQ_COUNTER: usize = 0x201c;
const OFF_STALL_COUNTER: usize = 0x2024;

const STATE_IDLE: u32 = 0;
const STATE_DECODING: u32 = 1;
const STATE_FINISHED: u32 = 2;
const STATE_ERROR: u32 = 3;

const XMA2_PACKET_BYTES: usize = 2048;
const XMA2_PAYLOAD_BYTES: usize = 2044;
const XMA2_PAYLOAD_BITS: usize = XMA2_PAYLOAD_BYTES * 8;
const XMA2_SAMPLES_PER_FRAME: u32 = 512;
const WMA3_BLOCK_ALIGN: usize = 2048;
const WMA3_ENCODE_OPTIONS_XMA2: u16 = 0x00D6;

// =============================================================================
// Minimal Standard Windows COM / DirectShow DMO Bindings (`WMADMOD.DLL`)
// =============================================================================

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

const CLSID_CWMA_DEC_MEDIA_OBJECT: Guid = Guid {
    data1: 0x2eeb4adf,
    data2: 0x4578,
    data3: 0x4d10,
    data4: [0xbc, 0xa7, 0xbb, 0x95, 0x5f, 0x56, 0x32, 0x0a],
};
const IID_IMEDIA_OBJECT: Guid = Guid {
    data1: 0xd8ad0f58,
    data2: 0x5494,
    data3: 0x4102,
    data4: [0x97, 0xc5, 0xec, 0x79, 0x8e, 0x59, 0xbc, 0xf4],
};
const IID_IMEDIA_BUFFER: Guid = Guid {
    data1: 0x59eff8b9,
    data2: 0x938c,
    data3: 0x4a26,
    data4: [0x82, 0xf2, 0x95, 0xcb, 0x84, 0xcd, 0xc8, 0x37],
};
const IID_IUNKNOWN: Guid = Guid {
    data1: 0x00000000,
    data2: 0x0000,
    data3: 0x0000,
    data4: [0xc0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
};
const MEDIATYPE_AUDIO: Guid = Guid {
    data1: 0x73647561,
    data2: 0x0000,
    data3: 0x0010,
    data4: [0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71],
};
const MEDIASUBTYPE_WMAUDIO3: Guid = Guid {
    data1: 0x00000162,
    data2: 0x0000,
    data3: 0x0010,
    data4: [0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71],
};
const FORMAT_WAVEFORMATEX: Guid = Guid {
    data1: 0x05589f81,
    data2: 0xc356,
    data3: 0x11ce,
    data4: [0xbf, 0x01, 0x00, 0xaa, 0x00, 0x55, 0x59, 0x5a],
};

const CLSCTX_INPROC_SERVER: u32 = 1;
const COINIT_MULTITHREADED: u32 = 0;
const DMO_OUTPUT_DATA_BUFFERF_INCOMPLETE: u32 = 0x0100_0000;
const E_NOINTERFACE: i32 = 0x8000_4002_u32 as i32;
const E_INVALIDARG: i32 = 0x8007_0057_u32 as i32;

#[link(name = "ole32")]
unsafe extern "system" {
    fn CoInitializeEx(pv_reserved: *mut c_void, dw_co_init: u32) -> i32;
    fn CoCreateInstance(
        rclsid: *const Guid,
        p_unk_outer: *mut c_void,
        dw_cls_context: u32,
        riid: *const Guid,
        ppv: *mut *mut c_void,
    ) -> i32;
    fn CoTaskMemFree(pv: *mut c_void);
}

#[repr(C)]
struct DmoMediaType {
    majortype: Guid,
    subtype: Guid,
    b_fixed_size_samples: i32,
    b_temporal_compression: i32,
    l_sample_size: u32,
    formattype: Guid,
    p_unk: *mut c_void,
    cb_format: u32,
    pb_format: *mut u8,
}

impl Default for DmoMediaType {
    fn default() -> Self {
        Self {
            majortype: IID_IUNKNOWN,
            subtype: IID_IUNKNOWN,
            b_fixed_size_samples: 0,
            b_temporal_compression: 0,
            l_sample_size: 0,
            formattype: IID_IUNKNOWN,
            p_unk: std::ptr::null_mut(),
            cb_format: 0,
            pb_format: std::ptr::null_mut(),
        }
    }
}

#[repr(C)]
struct DmoOutputDataBuffer {
    p_buffer: *mut c_void,
    dw_status: u32,
    rt_timestamp: i64,
    rt_timelength: i64,
}

#[repr(C)]
struct IMediaObjectVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    get_stream_count: unsafe extern "system" fn(*mut c_void, *mut u32, *mut u32) -> i32,
    get_input_stream_info: unsafe extern "system" fn(*mut c_void, u32, *mut u32) -> i32,
    get_output_stream_info: unsafe extern "system" fn(*mut c_void, u32, *mut u32) -> i32,
    get_input_type: unsafe extern "system" fn(*mut c_void, u32, u32, *mut DmoMediaType) -> i32,
    get_output_type: unsafe extern "system" fn(*mut c_void, u32, u32, *mut DmoMediaType) -> i32,
    set_input_type: unsafe extern "system" fn(*mut c_void, u32, *const DmoMediaType, u32) -> i32,
    set_output_type: unsafe extern "system" fn(*mut c_void, u32, *const DmoMediaType, u32) -> i32,
    get_input_current_type: unsafe extern "system" fn(*mut c_void, u32, *mut DmoMediaType) -> i32,
    get_output_current_type: unsafe extern "system" fn(*mut c_void, u32, *mut DmoMediaType) -> i32,
    get_input_size_info:
        unsafe extern "system" fn(*mut c_void, u32, *mut u32, *mut u32, *mut u32) -> i32,
    get_output_size_info: unsafe extern "system" fn(*mut c_void, u32, *mut u32, *mut u32) -> i32,
    get_input_max_latency: unsafe extern "system" fn(*mut c_void, u32, *mut i64) -> i32,
    set_input_max_latency: unsafe extern "system" fn(*mut c_void, u32, i64) -> i32,
    flush: unsafe extern "system" fn(*mut c_void) -> i32,
    discontinuity: unsafe extern "system" fn(*mut c_void, u32) -> i32,
    allocate_streaming_resources: unsafe extern "system" fn(*mut c_void) -> i32,
    free_streaming_resources: unsafe extern "system" fn(*mut c_void) -> i32,
    get_input_status: unsafe extern "system" fn(*mut c_void, u32, *mut u32) -> i32,
    process_input: unsafe extern "system" fn(*mut c_void, u32, *mut c_void, u32, i64, i64) -> i32,
    process_output:
        unsafe extern "system" fn(*mut c_void, u32, u32, *mut DmoOutputDataBuffer, *mut u32) -> i32,
    lock: unsafe extern "system" fn(*mut c_void, i32) -> i32,
}

#[repr(C)]
struct IMediaBufferVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    set_length: unsafe extern "system" fn(*mut c_void, u32) -> i32,
    get_max_length: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32,
    get_buffer_and_length: unsafe extern "system" fn(*mut c_void, *mut *mut u8, *mut u32) -> i32,
}

#[repr(C)]
struct StaticMediaBuffer {
    vtbl: *const IMediaBufferVtbl,
    data: *mut u8,
    cap: u32,
    len: u32,
}

unsafe extern "system" fn mb_qi(
    this: *mut c_void,
    riid: *const Guid,
    ppv: *mut *mut c_void,
) -> i32 {
    unsafe {
        if ppv.is_null() {
            return E_INVALIDARG;
        }
        if !riid.is_null() && (*riid == IID_IUNKNOWN || *riid == IID_IMEDIA_BUFFER) {
            *ppv = this;
            return 0;
        }
        *ppv = std::ptr::null_mut();
        E_NOINTERFACE
    }
}

unsafe extern "system" fn mb_add_ref(_this: *mut c_void) -> u32 {
    1
}

unsafe extern "system" fn mb_release(_this: *mut c_void) -> u32 {
    1
}

unsafe extern "system" fn mb_set_length(this: *mut c_void, cb_len: u32) -> i32 {
    unsafe {
        let me = &mut *(this as *mut StaticMediaBuffer);
        if cb_len > me.cap {
            return E_INVALIDARG;
        }
        me.len = cb_len;
        0
    }
}

unsafe extern "system" fn mb_get_max_length(this: *mut c_void, pcb_max: *mut u32) -> i32 {
    unsafe {
        if pcb_max.is_null() {
            return E_INVALIDARG;
        }
        *pcb_max = (*(this as *const StaticMediaBuffer)).cap;
        0
    }
}

unsafe extern "system" fn mb_get_buffer_and_length(
    this: *mut c_void,
    pp_buf: *mut *mut u8,
    pcb_len: *mut u32,
) -> i32 {
    unsafe {
        let me = &*(this as *const StaticMediaBuffer);
        if !pp_buf.is_null() {
            *pp_buf = me.data;
        }
        if !pcb_len.is_null() {
            *pcb_len = me.len;
        }
        0
    }
}

static STATIC_MEDIA_BUFFER_VTBL: IMediaBufferVtbl = IMediaBufferVtbl {
    query_interface: mb_qi,
    add_ref: mb_add_ref,
    release: mb_release,
    set_length: mb_set_length,
    get_max_length: mb_get_max_length,
    get_buffer_and_length: mb_get_buffer_and_length,
};

#[inline]
unsafe fn free_dmo_media_type(mt: &mut DmoMediaType) {
    unsafe {
        if !mt.pb_format.is_null() {
            CoTaskMemFree(mt.pb_format as *mut c_void);
            mt.pb_format = std::ptr::null_mut();
        }
        if !mt.p_unk.is_null() {
            let vtbl = *(mt.p_unk as *const *const IMediaObjectVtbl);
            ((*vtbl).release)(mt.p_unk);
            mt.p_unk = std::ptr::null_mut();
        }
        mt.cb_format = 0;
    }
}

struct WmaDmoDecoder {
    obj: *mut c_void,
    sample_rate: u32,
    channels: u32,
    seq: u8,
    pkt_buf: [u8; WMA3_BLOCK_ALIGN],
    out_buf: Vec<u8>,
}

impl Drop for WmaDmoDecoder {
    fn drop(&mut self) {
        if !self.obj.is_null() {
            unsafe {
                let vtbl = *(self.obj as *const *const IMediaObjectVtbl);
                ((*vtbl).release)(self.obj);
            }
            self.obj = std::ptr::null_mut();
        }
    }
}

impl WmaDmoDecoder {
    fn create(sample_rate: u32, channels: u32) -> Option<Self> {
        let sr = clamp_xma2_sample_rate(sample_rate);
        let ch = channels.clamp(1, 2);
        unsafe {
            let _ = CoInitializeEx(std::ptr::null_mut(), COINIT_MULTITHREADED);
            let mut obj: *mut c_void = std::ptr::null_mut();
            let hr = CoCreateInstance(
                &CLSID_CWMA_DEC_MEDIA_OBJECT,
                std::ptr::null_mut(),
                CLSCTX_INPROC_SERVER,
                &IID_IMEDIA_OBJECT,
                &mut obj,
            );
            if hr < 0 || obj.is_null() {
                return None;
            }
            let vtbl = *(obj as *const *const IMediaObjectVtbl);

            // Build 36-byte WAVEFORMATEX + WMA3 extradata with XMA2 decode flags (0x00D6).
            let mut wfx = [0u8; 36];
            wfx[0..2].copy_from_slice(&0x0162u16.to_le_bytes()); // WAVE_FORMAT_WMAUDIO3
            wfx[2..4].copy_from_slice(&(ch as u16).to_le_bytes());
            wfx[4..8].copy_from_slice(&sr.to_le_bytes());
            wfx[8..12].copy_from_slice(&(8000u32 * ch).to_le_bytes());
            wfx[12..14].copy_from_slice(&(WMA3_BLOCK_ALIGN as u16).to_le_bytes());
            wfx[14..16].copy_from_slice(&16u16.to_le_bytes());
            wfx[16..18].copy_from_slice(&18u16.to_le_bytes()); // cbSize
            wfx[18..20].copy_from_slice(&16u16.to_le_bytes()); // wValidBitsPerSample
            let ch_mask: u32 = if ch == 1 { 4 } else { 3 };
            wfx[20..24].copy_from_slice(&ch_mask.to_le_bytes());
            wfx[32..34].copy_from_slice(&WMA3_ENCODE_OPTIONS_XMA2.to_le_bytes());

            let mt_in = DmoMediaType {
                majortype: MEDIATYPE_AUDIO,
                subtype: MEDIASUBTYPE_WMAUDIO3,
                b_fixed_size_samples: 1,
                b_temporal_compression: 0,
                l_sample_size: WMA3_BLOCK_ALIGN as u32,
                formattype: FORMAT_WAVEFORMATEX,
                p_unk: std::ptr::null_mut(),
                cb_format: wfx.len() as u32,
                pb_format: wfx.as_mut_ptr(),
            };
            let hr_in = ((*vtbl).set_input_type)(obj, 0, &mt_in, 0);
            if hr_in < 0 {
                ((*vtbl).release)(obj);
                return None;
            }

            let mut mt_out = DmoMediaType::default();
            let hr_get = ((*vtbl).get_output_type)(obj, 0, 0, &mut mt_out);
            if hr_get < 0 {
                free_dmo_media_type(&mut mt_out);
                ((*vtbl).release)(obj);
                return None;
            }
            let hr_out = ((*vtbl).set_output_type)(obj, 0, &mt_out, 0);
            free_dmo_media_type(&mut mt_out);
            if hr_out < 0 {
                ((*vtbl).release)(obj);
                return None;
            }
            let _ = ((*vtbl).allocate_streaming_resources)(obj);

            Some(Self {
                obj,
                sample_rate: sr,
                channels: ch,
                seq: 0,
                pkt_buf: [0u8; WMA3_BLOCK_ALIGN],
                out_buf: vec![0u8; 32768],
            })
        }
    }

    fn flush(&mut self) {
        self.seq = 0;
        unsafe {
            let vtbl = *(self.obj as *const *const IMediaObjectVtbl);
            let _ = ((*vtbl).flush)(self.obj);
        }
    }

    /// Feeds one raw XMA2 frame (bit-packed slice `frame_bits[0..bit_len]`, starting at the
    /// 15-bit `frame_len` header and ending with the 1-bit `more_frames` flag) into `WMADMOD.DLL`
    /// and appends any decoded 16-bit PCM samples to `pcm_out`.
    fn decode_xma2_frame(
        &mut self,
        frame_bytes: &[u8],
        bit_len: usize,
        pcm_out: &mut Vec<i16>,
    ) -> bool {
        if bit_len < 16 || bit_len + 21 > WMA3_BLOCK_ALIGN * 8 {
            return false;
        }
        // Copy raw XMA2 frame bits at fixed bit offset 21 (2 bytes + 5 bits), clearing trailing
        // `more_frames` bit (one frame per WMA3 packet) using fast byte-shift instead of bit loop.
        let pkt = &mut self.pkt_buf;
        let seq = self.seq & 0x0F;
        self.seq = self.seq.wrapping_add(1) & 0x0F;
        // WMA Pro packet header: 4-bit seq, 2-bit '10' sync flag, 15-bit prev_frame_bits = 0.
        pkt[0] = (seq << 4) | 0x08;
        pkt[1] = 0;

        let copy_bits = bit_len - 1;
        let src_bytes = copy_bits.div_ceil(8);
        let rem_bits = copy_bits & 7;
        let last_mask: u8 = if rem_bits == 0 {
            0xFF
        } else {
            0xFFu8 << (8 - rem_bits)
        };
        let mut carry = 0u8;
        for i in 0..src_bytes {
            let mut b = frame_bytes[i];
            if i + 1 == src_bytes {
                b &= last_mask;
            }
            pkt[2 + i] = carry | (b >> 5);
            carry = b << 3;
        }
        if 2 + src_bytes < WMA3_BLOCK_ALIGN {
            pkt[2 + src_bytes] = carry;
        }
        let filled = (3 + src_bytes).min(WMA3_BLOCK_ALIGN);
        if filled < WMA3_BLOCK_ALIGN {
            pkt[filled..WMA3_BLOCK_ALIGN].fill(0);
        }

        unsafe {
            let vtbl = *(self.obj as *const *const IMediaObjectVtbl);
            let mut in_mb = StaticMediaBuffer {
                vtbl: &STATIC_MEDIA_BUFFER_VTBL,
                data: self.pkt_buf.as_mut_ptr(),
                cap: WMA3_BLOCK_ALIGN as u32,
                len: WMA3_BLOCK_ALIGN as u32,
            };
            let hr_pi = ((*vtbl).process_input)(
                self.obj,
                0,
                (&mut in_mb as *mut StaticMediaBuffer) as *mut c_void,
                0,
                0,
                0,
            );
            if hr_pi < 0 {
                return false;
            }
            self.drain_output(pcm_out)
        }
    }

    fn drain_output(&mut self, pcm_out: &mut Vec<i16>) -> bool {
        unsafe {
            let vtbl = *(self.obj as *const *const IMediaObjectVtbl);
            for _ in 0..16 {
                let mut out_mb = StaticMediaBuffer {
                    vtbl: &STATIC_MEDIA_BUFFER_VTBL,
                    data: self.out_buf.as_mut_ptr(),
                    cap: self.out_buf.len() as u32,
                    len: 0,
                };
                let mut ob = DmoOutputDataBuffer {
                    p_buffer: (&mut out_mb as *mut StaticMediaBuffer) as *mut c_void,
                    dw_status: 0,
                    rt_timestamp: 0,
                    rt_timelength: 0,
                };
                let mut status: u32 = 0;
                let hr_po = ((*vtbl).process_output)(self.obj, 0, 1, &mut ob, &mut status);
                if hr_po < 0 {
                    return false;
                }
                let nbytes = (out_mb.len as usize).min(self.out_buf.len());
                if nbytes >= 2 {
                    let nsmp = nbytes / 2;
                    let old_len = pcm_out.len();
                    pcm_out.reserve(nsmp);
                    std::ptr::copy_nonoverlapping(
                        self.out_buf.as_ptr(),
                        pcm_out.as_mut_ptr().add(old_len) as *mut u8,
                        nsmp * 2,
                    );
                    pcm_out.set_len(old_len + nsmp);
                }
                if (ob.dw_status & DMO_OUTPUT_DATA_BUFFERF_INCOMPLETE) == 0 && nbytes == 0 {
                    break;
                }
            }
            true
        }
    }

    fn discontinuity_and_drain(&mut self, pcm_out: &mut Vec<i16>) {
        unsafe {
            let vtbl = *(self.obj as *const *const IMediaObjectVtbl);
            let _ = ((*vtbl).discontinuity)(self.obj, 0);
        }
        let _ = self.drain_output(pcm_out);
    }
}

// =============================================================================
// Thread-Local `WMADMOD.DLL` Pool (Zero Cross-Thread COM Issues, Fast Reuse)
// =============================================================================

const MAX_POOLED_DMOS: usize = 128;

struct ThreadDmoPool {
    active: HashMap<usize, WmaDmoDecoder>,
    free: Vec<WmaDmoDecoder>,
}

impl ThreadDmoPool {
    fn new() -> Self {
        Self { active: HashMap::new(), free: Vec::new() }
    }

    fn acquire(&mut self, key: usize, sr: u32, ch: u32) -> Option<&mut WmaDmoDecoder> {
        let clamped_sr = clamp_xma2_sample_rate(sr);
        let ch = ch.clamp(1, 2);
        let needs_replace = match self.active.get(&key) {
            Some(d) => d.sample_rate != clamped_sr || d.channels != ch,
            None => true,
        };
        if needs_replace {
            if let Some(old) = self.active.remove(&key) {
                self.recycle(old);
            }
            let dmo = if let Some(idx) = self
                .free
                .iter()
                .position(|d| d.sample_rate == clamped_sr && d.channels == ch)
            {
                let mut d = self.free.swap_remove(idx);
                d.flush();
                d
            } else {
                DIAG_DMO_CREATES.fetch_add(1, Ordering::Relaxed);
                WmaDmoDecoder::create(clamped_sr, ch)?
            };
            self.active.insert(key, dmo);
        }
        self.active.get_mut(&key)
    }

    fn release_key(&mut self, key: usize) {
        if let Some(old) = self.active.remove(&key) {
            self.recycle(old);
        }
    }

    fn recycle(&mut self, mut dmo: WmaDmoDecoder) {
        if self.free.len() < MAX_POOLED_DMOS {
            dmo.flush();
            self.free.push(dmo);
        }
    }
}

thread_local! {
    static TL_DMO_POOL: RefCell<ThreadDmoPool> = RefCell::new(ThreadDmoPool::new());
}

// =============================================================================
// XMA2 2048-Byte Packet Stream Cursor (O(n_packets) Seek, Cross-Packet Framing)
// =============================================================================

#[derive(Clone, Copy)]
struct Xma2PacketMeta {
    byte_off: usize,
    cum_frames: u32,
    frame_count: u8,
    first_frame_bit: u16,
}

#[derive(Clone)]
struct Xma2StreamIndex {
    packets: Vec<Xma2PacketMeta>,
    total_frames: u32,
    total_payload_bits: usize,
}

impl Xma2StreamIndex {
    fn build(data: &[u8]) -> Self {
        let n_pkts = data.len() / XMA2_PACKET_BYTES;
        let mut packets = Vec::with_capacity(n_pkts.min(256));
        let mut pkt_idx = 0usize;
        let mut cum_frames = 0u32;
        while pkt_idx < n_pkts {
            let off = pkt_idx * XMA2_PACKET_BYTES;
            let hdr = u32::from_be_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]]);
            let frame_count = ((hdr >> 26) & 0x3F) as u8;
            let first_frame_bit = ((hdr >> 11) & 0x7FFF) as u16;
            let skip_pkts = (hdr & 0xFF) as usize;
            packets.push(Xma2PacketMeta {
                byte_off: off,
                cum_frames,
                frame_count,
                first_frame_bit,
            });
            cum_frames = cum_frames.saturating_add(frame_count as u32);
            pkt_idx = pkt_idx.saturating_add(1).saturating_add(skip_pkts);
        }
        let total_payload_bits = packets.len() * XMA2_PAYLOAD_BITS;
        Self { packets, total_frames: cum_frames, total_payload_bits }
    }

    #[inline]
    fn read_bit(&self, data: &[u8], logical_bit: usize) -> u8 {
        let pkt_i = logical_bit / XMA2_PAYLOAD_BITS;
        let rem = logical_bit - pkt_i * XMA2_PAYLOAD_BITS;
        let byte_off = self.packets[pkt_i].byte_off + 4 + (rem >> 3);
        (data[byte_off] >> (7 - (rem & 7))) & 1
    }

    #[inline]
    fn read_bits(&self, data: &[u8], logical_bit: usize, n: usize) -> u32 {
        let pkt_i = logical_bit / XMA2_PAYLOAD_BITS;
        let rem = logical_bit - pkt_i * XMA2_PAYLOAD_BITS;
        if rem + n <= XMA2_PAYLOAD_BITS && n > 0 && n <= 24 {
            let b_off = self.packets[pkt_i].byte_off + 4 + (rem >> 3);
            let bit_in_b = rem & 7;
            let bytes_needed = (bit_in_b + n).div_ceil(8);
            let mut acc = 0u32;
            for k in 0..bytes_needed {
                acc = (acc << 8) | (data[b_off + k] as u32);
            }
            let shift = bytes_needed * 8 - bit_in_b - n;
            return (acc >> shift) & ((1u32 << n) - 1);
        }
        let mut v = 0u32;
        for i in 0..n {
            v = (v << 1) | (self.read_bit(data, logical_bit + i) as u32);
        }
        v
    }

    fn next_packet_frame_bit(&self, after_pkt: usize) -> Option<usize> {
        for p in (after_pkt + 1)..self.packets.len() {
            if self.packets[p].frame_count > 0 {
                return Some(p * XMA2_PAYLOAD_BITS + self.packets[p].first_frame_bit as usize);
            }
        }
        None
    }

    /// Locates the exact logical bit offset of `target_frame` in `O(log n_packets + frames_in_pkt)`.
    fn seek_frame_bit(&self, data: &[u8], target_frame: u32) -> Option<usize> {
        if self.packets.is_empty() || target_frame >= self.total_frames {
            return None;
        }
        // Binary search for packet where cum_frames <= target_frame < cum_frames + frame_count.
        let mut lo = 0usize;
        let mut hi = self.packets.len();
        while lo + 1 < hi {
            let mid = (lo + hi) / 2;
            if self.packets[mid].cum_frames <= target_frame {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        let mut p = lo;
        while p < self.packets.len() && self.packets[p].frame_count == 0 {
            p += 1;
        }
        if p >= self.packets.len() {
            return None;
        }
        let mut cur_bit = p * XMA2_PAYLOAD_BITS + self.packets[p].first_frame_bit as usize;
        let mut cur_frame = self.packets[p].cum_frames;
        while cur_frame < target_frame {
            if cur_bit + 15 > self.total_payload_bits {
                return None;
            }
            let flen = self.read_bits(data, cur_bit, 15) as usize;
            if flen == 0x7FFF || flen < 16 || cur_bit + flen > self.total_payload_bits {
                cur_bit = self.next_packet_frame_bit(cur_bit / XMA2_PAYLOAD_BITS)?;
                continue;
            }
            let end_bit = cur_bit + flen;
            let more = self.read_bit(data, end_bit - 1);
            cur_frame += 1;
            if more == 1 {
                cur_bit = end_bit;
            } else {
                cur_bit = self.next_packet_frame_bit((end_bit - 1) / XMA2_PAYLOAD_BITS)?;
            }
        }
        Some(cur_bit)
    }

    /// Reads the frame at `cur_bit` into `out_buf` and returns `(bit_len, next_bit_opt)`.
    fn read_frame(
        &self,
        data: &[u8],
        mut cur_bit: usize,
        out_buf: &mut Vec<u8>,
    ) -> Option<(usize, Option<usize>)> {
        loop {
            if cur_bit + 15 > self.total_payload_bits {
                return None;
            }
            let flen = self.read_bits(data, cur_bit, 15) as usize;
            if flen == 0x7FFF || flen < 16 || cur_bit + flen > self.total_payload_bits {
                cur_bit = self.next_packet_frame_bit(cur_bit / XMA2_PAYLOAD_BITS)?;
                continue;
            }
            let nbytes = flen.div_ceil(8);
            out_buf.clear();
            out_buf.resize(nbytes, 0);
            // Copy contiguous packet-payload spans via byte-shift instead of per-bit division.
            let mut rem_bits = flen;
            let mut src_lbit = cur_bit;
            let mut dst_bit = 0usize;
            let mut pkt_i = src_lbit / XMA2_PAYLOAD_BITS;
            let mut pkt_bit = src_lbit - pkt_i * XMA2_PAYLOAD_BITS;
            while rem_bits > 0 {
                let avail_in_pkt = XMA2_PAYLOAD_BITS - pkt_bit;
                let take = rem_bits.min(avail_in_pkt);
                let payload = &data[self.packets[pkt_i].byte_off + 4..self.packets[pkt_i].byte_off + XMA2_PACKET_BYTES];
                copy_bits_msb(payload, pkt_bit, out_buf, dst_bit, take);
                src_lbit += take;
                dst_bit += take;
                rem_bits -= take;
                pkt_i += 1;
                pkt_bit = 0;
            }
            let end_bit = src_lbit;
            let more = self.read_bit(data, end_bit - 1);
            let next_bit = if more == 1 {
                Some(end_bit)
            } else {
                self.next_packet_frame_bit((end_bit - 1) / XMA2_PAYLOAD_BITS)
            };
            return Some((flen, next_bit));
        }
    }
}

// =============================================================================
// Per-Decoder Queued Packet & Streaming State
// =============================================================================

#[derive(Clone)]
struct QueuedPacket {
    input_ptr: usize,
    input_bytes: usize,
    play_begin: u32,
    play_end: u32,
    loop_begin: u32,
    loop_end: u32,
    is_looping: bool,
    flag33: u8,
    index: Xma2StreamIndex,
    // Streaming decode cursor state:
    started: bool,
    cur_bit: Option<usize>,
    cur_frame: u32,
    skip_samples: u32,
    samples_emitted: u32,
    total_to_emit: u32,
    flush_frames_sent: u8,
    finished: bool,
    last_frame_bytes: Vec<u8>,
    last_frame_bits: usize,
    frame_scratch: Vec<u8>,
}

impl QueuedPacket {
    fn from_raw(
        input_ptr: usize,
        input_bytes: usize,
        play_begin: u32,
        play_end: u32,
        loop_begin: u32,
        loop_end: u32,
        flag33: u8,
    ) -> Option<Self> {
        if input_ptr < 0x10000 || input_bytes < XMA2_PACKET_BYTES || input_bytes > (64 << 20) {
            return None;
        }
        let data = unsafe { std::slice::from_raw_parts(input_ptr as *const u8, input_bytes) };
        let index = Xma2StreamIndex::build(data);
        if index.total_frames == 0 {
            return None;
        }
        let stream_samples = index.total_frames.saturating_mul(XMA2_SAMPLES_PER_FRAME);
        let pb = play_begin.min(stream_samples.saturating_sub(1));
        let is_looping = loop_end > loop_begin && loop_end <= stream_samples;
        let pe = if is_looping {
            u32::MAX
        } else if play_end > pb && play_end <= stream_samples {
            play_end
        } else {
            stream_samples
        };
        let total_to_emit = if is_looping { 0 } else { pe.saturating_sub(pb) };
        Some(Self {
            input_ptr,
            input_bytes,
            play_begin: pb,
            play_end: pe,
            loop_begin,
            loop_end,
            is_looping,
            flag33,
            index,
            started: false,
            cur_bit: None,
            cur_frame: 0,
            skip_samples: 0,
            samples_emitted: 0,
            total_to_emit,
            flush_frames_sent: 0,
            finished: false,
            last_frame_bytes: Vec::new(),
            last_frame_bits: 0,
            frame_scratch: Vec::with_capacity(512),
        })
    }

    fn seek_to_sample(&mut self, data: &[u8], sample_pos: u32, dmo: &mut WmaDmoDecoder) {
        dmo.flush();
        let target_frame = sample_pos / XMA2_SAMPLES_PER_FRAME;
        let sub_off = sample_pos % XMA2_SAMPLES_PER_FRAME;
        // Start 1 frame early for MDCT overlap warm-up whenever target_frame >= 2;
        // for target_frame == 0 or 1, WMADMOD's Frame-0 skip_begin makes starting directly
        // at target_frame cleaner and exact.
        let (seek_f, skip) = if target_frame >= 2 {
            (target_frame - 1, XMA2_SAMPLES_PER_FRAME + sub_off)
        } else {
            (target_frame, sub_off)
        };
        self.cur_frame = seek_f;
        self.cur_bit = self.index.seek_frame_bit(data, seek_f);
        self.skip_samples = skip;
        self.flush_frames_sent = 0;
        self.started = true;
    }
}

struct PcXma2State {
    channels: u32,
    clamped_sr: u32,
    slots: [Option<QueuedPacket>; 2],
    read_slot: usize,
    write_slot: usize,
    pending_pcm: Vec<i16>,
    pending_read: usize,
    dmo_needs_reset: bool,
}

impl PcXma2State {
    fn new(channels: u32, sample_rate: u32) -> Self {
        let clamped_sr = clamp_xma2_sample_rate(sample_rate);
        Self {
            channels: channels.clamp(1, 2),
            clamped_sr,
            slots: [None, None],
            read_slot: 0,
            write_slot: 0,
            pending_pcm: Vec::with_capacity(2048),
            pending_read: 0,
            dmo_needs_reset: true,
        }
    }

    fn queued_count(&self) -> u32 {
        (self.slots[0].is_some() as u32) + (self.slots[1].is_some() as u32)
    }

    fn clear_pending_pcm(&mut self) {
        self.pending_pcm.clear();
        self.pending_read = 0;
    }
}

static XMA2_DECODERS: OnceLock<Mutex<HashMap<usize, PcXma2State>>> = OnceLock::new();

fn decoders() -> &'static Mutex<HashMap<usize, PcXma2State>> {
    XMA2_DECODERS.get_or_init(|| Mutex::new(HashMap::new()))
}

// =============================================================================
// Default-OFF Diagnostics (`GTA6_DIAG_AUDIO=1`)
// =============================================================================

static DIAG_INIT: AtomicU64 = AtomicU64::new(0);
static DIAG_SHUTDOWN: AtomicU64 = AtomicU64::new(0);
static DIAG_ACTIVE: AtomicI64 = AtomicI64::new(0);
static DIAG_SUBMIT: AtomicU64 = AtomicU64::new(0);
static DIAG_UPDATE: AtomicU64 = AtomicU64::new(0);
static DIAG_FRAMES_DEC: AtomicU64 = AtomicU64::new(0);
static DIAG_SAMPLES_WRITTEN: AtomicU64 = AtomicU64::new(0);
static DIAG_LOOP_WRAPS: AtomicU64 = AtomicU64::new(0);
static DIAG_ERRORS: AtomicU64 = AtomicU64::new(0);
static DIAG_PEAK_ABS: AtomicU32 = AtomicU32::new(0);
static DIAG_DMO_CREATES: AtomicU64 = AtomicU64::new(0);
static DIAG_UPD_US_SUM: AtomicU64 = AtomicU64::new(0);
static DIAG_UPD_US_MAX: AtomicU64 = AtomicU64::new(0);
static DIAG_UPD_TIMED: AtomicU64 = AtomicU64::new(0);

/// Copies `count` MSB-first bits from `src[src_bit..]` into zero-initialized `dst[dst_bit..]`,
/// using byte-aligned slice copy or single-pass byte-shift for the bulk of the span.
#[inline]
fn copy_bits_msb(src: &[u8], mut src_bit: usize, dst: &mut [u8], mut dst_bit: usize, mut count: usize) {
    // Align `dst_bit` to an 8-bit boundary (at most 7 bits).
    while count > 0 && (dst_bit & 7) != 0 {
        let bit = (src[src_bit >> 3] >> (7 - (src_bit & 7))) & 1;
        if bit != 0 {
            dst[dst_bit >> 3] |= 1u8 << (7 - (dst_bit & 7));
        }
        src_bit += 1;
        dst_bit += 1;
        count -= 1;
    }
    // Bulk byte copy / byte shift (zero divisions).
    let n_full = count >> 3;
    if n_full > 0 {
        let s_byte = src_bit >> 3;
        let d_byte = dst_bit >> 3;
        let s_shift = src_bit & 7;
        if s_shift == 0 {
            dst[d_byte..d_byte + n_full].copy_from_slice(&src[s_byte..s_byte + n_full]);
        } else {
            let r_shift = 8 - s_shift;
            for k in 0..n_full {
                dst[d_byte + k] = (src[s_byte + k] << s_shift) | (src[s_byte + k + 1] >> r_shift);
            }
        }
        src_bit += n_full * 8;
        dst_bit += n_full * 8;
        count -= n_full * 8;
    }
    // Remaining trailing bits (at most 7 bits).
    while count > 0 {
        let bit = (src[src_bit >> 3] >> (7 - (src_bit & 7))) & 1;
        if bit != 0 {
            dst[dst_bit >> 3] |= 1u8 << (7 - (dst_bit & 7));
        }
        src_bit += 1;
        dst_bit += 1;
        count -= 1;
    }
}

struct Xma2SignalDiag {
    sum_sq: f64,
    sum_diff_sq: f64,
    low_e: f64,
    mid_e: f64,
    high_e: f64,
    lp1: f64,
    lp2: f64,
    n: u64,
    nz: u64,
}

static DIAG_SIG: OnceLock<Mutex<Xma2SignalDiag>> = OnceLock::new();

fn diag_sig() -> &'static Mutex<Xma2SignalDiag> {
    DIAG_SIG.get_or_init(|| {
        Mutex::new(Xma2SignalDiag {
            sum_sq: 0.0,
            sum_diff_sq: 0.0,
            low_e: 0.0,
            mid_e: 0.0,
            high_e: 0.0,
            lp1: 0.0,
            lp2: 0.0,
            n: 0,
            nz: 0,
        })
    })
}

#[inline]
fn diag_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("GTA6_DIAG_AUDIO").is_ok_and(|v| v.trim() == "1"))
}

fn diag_record_pcm(samples: &[i16]) {
    if samples.is_empty() {
        return;
    }
    let mut peak = 0u32;
    let mut sum_sq = 0.0f64;
    let mut sum_diff_sq = 0.0f64;
    let mut nz = 0u64;
    let mut prev = 0.0f64;
    // Simple 1-pole crossover at ~400 Hz (a1=0.075) and ~2000 Hz (a2=0.33) @ 32 kHz
    // to separate low engine rumble / mid harmonics / high intake-exhaust band energy.
    let mut st = diag_sig().lock();
    let mut lp1 = st.lp1;
    let mut lp2 = st.lp2;
    let mut low_e = 0.0f64;
    let mut mid_e = 0.0f64;
    let mut high_e = 0.0f64;
    for (i, &s) in samples.iter().enumerate() {
        let a = (s as i32).unsigned_abs();
        if a > peak {
            peak = a;
        }
        if a > 0 {
            nz += 1;
        }
        let v = (s as f64) / 32768.0;
        sum_sq += v * v;
        if i > 0 {
            let d = v - prev;
            sum_diff_sq += d * d;
        }
        prev = v;
        lp1 += 0.075 * (v - lp1);
        lp2 += 0.33 * (v - lp2);
        let mid = lp2 - lp1;
        let high = v - lp2;
        low_e += lp1 * lp1;
        mid_e += mid * mid;
        high_e += high * high;
    }
    st.sum_sq += sum_sq;
    st.sum_diff_sq += sum_diff_sq;
    st.low_e += low_e;
    st.mid_e += mid_e;
    st.high_e += high_e;
    st.lp1 = lp1;
    st.lp2 = lp2;
    st.n += samples.len() as u64;
    st.nz += nz;
    drop(st);
    DIAG_PEAK_ABS.fetch_max(peak, Ordering::Relaxed);
}

/// Formats XMA2 diagnostic summary for `[DIAG_AUDIO]` heartbeat (called ONLY when `GTA6_DIAG_AUDIO=1`).
pub(crate) fn diag_xma2_summary() -> String {
    let mut st = diag_sig().lock();
    let rms = if st.n > 0 { (st.sum_sq / st.n as f64).sqrt() } else { 0.0 };
    let hf = if st.sum_sq > 1e-12 { st.sum_diff_sq / (2.0 * st.sum_sq) } else { 0.0 };
    let e_tot = st.low_e + st.mid_e + st.high_e + 1e-12;
    let lp = 100.0 * st.low_e / e_tot;
    let mp = 100.0 * st.mid_e / e_tot;
    let hp = 100.0 * st.high_e / e_tot;
    let win_n = st.n;
    let win_nz = st.nz;
    st.sum_sq = 0.0;
    st.sum_diff_sq = 0.0;
    st.low_e = 0.0;
    st.mid_e = 0.0;
    st.high_e = 0.0;
    st.n = 0;
    st.nz = 0;
    drop(st);
    let peak = DIAG_PEAK_ABS.swap(0, Ordering::Relaxed);
    let upd_n = DIAG_UPD_TIMED.swap(0, Ordering::Relaxed);
    let upd_us_sum = DIAG_UPD_US_SUM.swap(0, Ordering::Relaxed);
    let upd_us_max = DIAG_UPD_US_MAX.swap(0, Ordering::Relaxed);
    let upd_us_avg = if upd_n > 0 { upd_us_sum / upd_n } else { 0 };
    format!(
        "pc_xma2=(act={} init={} shut={} sub={} upd={} frames={} smp={} loops={} err={} dmo_new={} upd_us={}/{} win_n={} win_nz={} rms={:.4} peak={} hf={:.3} band_lmh={:.1}%/{:.1}%/{:.1}%)",
        DIAG_ACTIVE.load(Ordering::Relaxed),
        DIAG_INIT.load(Ordering::Relaxed),
        DIAG_SHUTDOWN.load(Ordering::Relaxed),
        DIAG_SUBMIT.load(Ordering::Relaxed),
        DIAG_UPDATE.load(Ordering::Relaxed),
        DIAG_FRAMES_DEC.load(Ordering::Relaxed),
        DIAG_SAMPLES_WRITTEN.load(Ordering::Relaxed),
        DIAG_LOOP_WRAPS.load(Ordering::Relaxed),
        DIAG_ERRORS.load(Ordering::Relaxed),
        DIAG_DMO_CREATES.load(Ordering::Relaxed),
        upd_us_avg,
        upd_us_max,
        win_n,
        win_nz,
        rms,
        peak,
        hf,
        lp,
        mp,
        hp,
    )
}

// =============================================================================
// Helpers for RAGE `audDecoderXma2` Struct & Ring Buffer Interop
// =============================================================================

#[inline]
fn clamp_xma2_sample_rate(sr: u32) -> u32 {
    if sr <= 24000 {
        24000
    } else if sr <= 32000 {
        32000
    } else if sr <= 44100 {
        44100
    } else {
        48000
    }
}

#[inline]
fn exe_base() -> usize {
    unsafe { GetModuleHandleW(std::ptr::null()) as usize }
}

#[inline]
unsafe fn write_u32(base: *mut u8, off: usize, v: u32) {
    unsafe { *(base.add(off) as *mut u32) = v };
}

#[inline]
unsafe fn write_i32(base: *mut u8, off: usize, v: i32) {
    unsafe { *(base.add(off) as *mut i32) = v };
}

#[inline]
unsafe fn write_u8(base: *mut u8, off: usize, v: u8) {
    unsafe { *base.add(off) = v };
}

#[inline]
unsafe fn read_u32(base: *const u8, off: usize) -> u32 {
    unsafe { *(base.add(off) as *const u32) }
}

#[inline]
unsafe fn read_u8(base: *const u8, off: usize) -> u8 {
    unsafe { *base.add(off) }
}

#[inline]
unsafe fn sync_rage_fields(this: *mut u8, st: &PcXma2State) {
    unsafe {
        let q = st.queued_count();
        write_i32(this, OFF_READ_SLOT, st.read_slot as i32);
        write_i32(this, OFF_WRITE_SLOT, st.write_slot as i32);
        write_u32(this, OFF_NUM_PACKETS_QUEUED, q);
        write_u8(this, OFF_READY_FOR_MORE, u8::from(q < 2));
        for s in 0..2 {
            let sbase = OFF_SLOT0 + s * SLOT_STRIDE;
            write_i32(this, sbase + SLOT_OFF_HW_CTX, -1);
            if let Some(ref pkt) = st.slots[s] {
                let (slot_total, slot_decoded) = if pkt.is_looping {
                    let stream_total = pkt.index.total_frames.saturating_mul(XMA2_SAMPLES_PER_FRAME);
                    let cur_pos = pkt.play_begin.saturating_add(pkt.samples_emitted);
                    let loop_len = pkt.loop_end.saturating_sub(pkt.loop_begin).max(1);
                    let stream_pos = if cur_pos < pkt.loop_end {
                        cur_pos
                    } else {
                        pkt.loop_begin + ((cur_pos - pkt.loop_begin) % loop_len)
                    };
                    (stream_total, stream_pos.min(stream_total))
                } else {
                    (
                        pkt.play_end,
                        pkt.play_begin.saturating_add(pkt.samples_emitted).min(pkt.play_end),
                    )
                };
                write_u32(this, sbase + SLOT_OFF_TOTAL_SAMPLES, slot_total);
                write_u32(this, sbase + SLOT_OFF_DECODED_SAMPLES, slot_decoded);
                write_u32(this, sbase + SLOT_OFF_IS_LOOPING, u32::from(pkt.is_looping));
                write_u32(this, sbase + SLOT_OFF_ACTIVE, 1);
                write_u8(this, sbase + SLOT_OFF_FLAG33, pkt.flag33);
            } else {
                write_u32(this, sbase + SLOT_OFF_TOTAL_SAMPLES, 0);
                write_u32(this, sbase + SLOT_OFF_DECODED_SAMPLES, 0);
                write_u32(this, sbase + SLOT_OFF_IS_LOOPING, 0);
                write_u32(this, sbase + SLOT_OFF_ACTIVE, 0);
            }
        }
    }
}

#[inline]
unsafe fn rage_ring_free_bytes(this: *mut u8) -> usize {
    let base = exe_base();
    if base == 0 {
        return 0;
    }
    unsafe {
        let cap = read_u32(this, OFF_RING_CAP_BYTES) as usize;
        if cap == 0 {
            return 0;
        }
        let query_avail: unsafe extern "C" fn(*mut c_void) -> u32 =
            std::mem::transmute(base + RVA_AUD_XMA2_QUERY_AVAIL);
        let avail_bytes = (query_avail(this as *mut c_void) as usize).saturating_mul(2);
        // Leave 4 bytes of ring margin so write pointer never aliases read pointer.
        cap.saturating_sub(avail_bytes).saturating_sub(4)
    }
}

#[inline]
unsafe fn rage_ring_write(this: *mut u8, pcm: &[i16]) {
    if pcm.is_empty() {
        return;
    }
    let base = exe_base();
    if base == 0 {
        return;
    }
    unsafe {
        let ring_write: unsafe extern "C" fn(*mut c_void, *const u8, u32, u32, u8) =
            std::mem::transmute(base + RVA_AUD_RING_WRITE);
        ring_write(
            this.add(OFF_RING_BUF) as *mut c_void,
            pcm.as_ptr() as *const u8,
            (pcm.len() * 2) as u32,
            0,
            1,
        );
    }
}

/// Decodes up to `max_frames` XMA2 frames from `pkt` into `pending_pcm` (enforcing `playBegin`,
/// `playEnd`, `loopBegin`, `loopEnd`, and trailing overlap flush at non-looping EOF).
fn decode_packet_chunk(
    pkt: &mut QueuedPacket,
    channels: usize,
    dmo: &mut WmaDmoDecoder,
    pending_pcm: &mut Vec<i16>,
    max_frames: usize,
) -> bool {
    let data = unsafe { std::slice::from_raw_parts(pkt.input_ptr as *const u8, pkt.input_bytes) };
    if !pkt.started {
        pkt.seek_to_sample(data, pkt.play_begin, dmo);
    }

    let start_len = pending_pcm.len();
    let want_i16 = max_frames.saturating_mul(XMA2_SAMPLES_PER_FRAME as usize).saturating_mul(channels);
    let max_iters = max_frames.saturating_mul(2).saturating_add(4);
    thread_local! {
        static TL_RAW_OUT: RefCell<Vec<i16>> = RefCell::new(Vec::with_capacity(2048));
    }
    TL_RAW_OUT.with(|cell| {
        let mut raw_out = cell.borrow_mut();
        for _ in 0..max_iters {
            if pkt.finished || pending_pcm.len().saturating_sub(start_len) >= want_i16 {
                break;
            }
            raw_out.clear();

            if let Some(cur_bit) = pkt.cur_bit {
                if let Some((flen, next_bit)) =
                    pkt.index.read_frame(data, cur_bit, &mut pkt.frame_scratch)
                {
                    pkt.last_frame_bytes.clear();
                    pkt.last_frame_bytes.extend_from_slice(&pkt.frame_scratch);
                    pkt.last_frame_bits = flen;
                    pkt.cur_bit = next_bit;
                    pkt.cur_frame = pkt.cur_frame.saturating_add(1);
                    if !dmo.decode_xma2_frame(&pkt.frame_scratch, flen, &mut raw_out) {
                        DIAG_ERRORS.fetch_add(1, Ordering::Relaxed);
                        pkt.finished = true;
                        return false;
                    }
                    DIAG_FRAMES_DEC.fetch_add(1, Ordering::Relaxed);
                } else {
                    pkt.cur_bit = None;
                }
            }

            // Handle EOF / trailing IMDCT overlap flush (or loop wrap).
            if pkt.cur_bit.is_none() && raw_out.is_empty() {
                if pkt.is_looping {
                    DIAG_LOOP_WRAPS.fetch_add(1, Ordering::Relaxed);
                    pkt.seek_to_sample(data, pkt.loop_begin, dmo);
                    continue;
                } else if pkt.flush_frames_sent < 2 && pkt.last_frame_bits >= 16 {
                    pkt.flush_frames_sent += 1;
                    let _ = dmo.decode_xma2_frame(
                        &pkt.last_frame_bytes,
                        pkt.last_frame_bits,
                        &mut raw_out,
                    );
                } else {
                    dmo.discontinuity_and_drain(&mut raw_out);
                    pkt.finished = true;
                }
            }

            if raw_out.is_empty() {
                continue;
            }

            let mut frame_smp = raw_out.len() / channels;
            let mut src_off = 0usize;

            // Discard pre-roll / sub-frame seek offset samples.
            if pkt.skip_samples > 0 {
                let skip = (pkt.skip_samples as usize).min(frame_smp);
                src_off += skip;
                frame_smp -= skip;
                pkt.skip_samples -= skip as u32;
            }
            if frame_smp == 0 {
                continue;
            }

            // Enforce loopEnd or playEnd sample boundary cleanly.
            if pkt.is_looping {
                let cur_pos = pkt.play_begin.saturating_add(pkt.samples_emitted);
                let loop_len = pkt.loop_end.saturating_sub(pkt.loop_begin).max(1);
                let stream_pos = if cur_pos < pkt.loop_end {
                    cur_pos
                } else {
                    pkt.loop_begin + ((cur_pos - pkt.loop_begin) % loop_len)
                };
                let rem_in_loop = pkt.loop_end.saturating_sub(stream_pos) as usize;
                if frame_smp >= rem_in_loop {
                    if rem_in_loop > 0 {
                        let s0 = src_off * channels;
                        let s1 = (src_off + rem_in_loop) * channels;
                        pending_pcm.extend_from_slice(&raw_out[s0..s1]);
                        pkt.samples_emitted = pkt.samples_emitted.saturating_add(rem_in_loop as u32);
                    }
                    DIAG_LOOP_WRAPS.fetch_add(1, Ordering::Relaxed);
                    pkt.seek_to_sample(data, pkt.loop_begin, dmo);
                    continue;
                }
            } else {
                let rem = pkt.total_to_emit.saturating_sub(pkt.samples_emitted) as usize;
                if rem == 0 {
                    pkt.finished = true;
                    break;
                }
                if frame_smp >= rem {
                    frame_smp = rem;
                    pkt.finished = true;
                }
            }

            let s0 = src_off * channels;
            let s1 = (src_off + frame_smp) * channels;
            pending_pcm.extend_from_slice(&raw_out[s0..s1]);
            pkt.samples_emitted = pkt.samples_emitted.saturating_add(frame_smp as u32);
        }
        true
    })
}

// =============================================================================
// Build-Time Replaced `audDecoderXma2` Native PC Entrypoints
// =============================================================================

/// Replaces `audDecoderXma2::Init` (`0x00078f00`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_pc_xma2_init(
    this: *mut c_void,
    format: u32,
    num_channels: u32,
    sample_rate: u32,
) -> u8 {
    if this.is_null() {
        return 0;
    }
    let ptr = this as *mut u8;
    let clamped = clamp_xma2_sample_rate(sample_rate);
    let ch = num_channels.clamp(1, 2);
    unsafe {
        write_u32(ptr, OFF_FORMAT, format);
        write_u32(ptr, OFF_CLAMPED_SR, clamped);
        write_u32(ptr, OFF_NUM_CHANNELS, ch);
        write_u32(ptr, OFF_RAW_SAMPLE_RATE, sample_rate);
        write_u32(ptr, OFF_SAMPLES_CONSUMED, 0);
        write_u32(ptr, OFF_BYTES_SUBMITTED, 0);
        write_u32(ptr, OFF_NUM_PACKETS_QUEUED, 0);
        write_i32(ptr, OFF_READ_SLOT, 0);
        write_i32(ptr, OFF_WRITE_SLOT, 0);
        write_u32(ptr, OFF_STATE, STATE_IDLE);
        write_u8(ptr, OFF_READY_FOR_MORE, 1);
        write_u8(ptr, OFF_ABORT_CURRENT, 0);
        write_u32(ptr, OFF_SEQ_COUNTER, 0);
        write_u32(ptr, OFF_STALL_COUNTER, 0);
        for s in 0..2 {
            let sbase = OFF_SLOT0 + s * SLOT_STRIDE;
            std::ptr::write_bytes(ptr.add(sbase), 0, SLOT_STRIDE);
            write_i32(ptr, sbase + SLOT_OFF_HW_CTX, -1);
        }
    }
    let key = this as usize;
    let mut map = decoders().lock();
    let existed = map.insert(key, PcXma2State::new(ch, sample_rate)).is_some();
    drop(map);
    DIAG_INIT.fetch_add(1, Ordering::Relaxed);
    if !existed {
        DIAG_ACTIVE.fetch_add(1, Ordering::Relaxed);
    }
    TL_DMO_POOL.with(|pool| pool.borrow_mut().release_key(key));
    1
}

/// Replaces `audDecoderXma2::Shutdown` (`0x00092580`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_pc_xma2_shutdown(this: *mut c_void) {
    if this.is_null() {
        return;
    }
    let ptr = this as *mut u8;
    unsafe {
        for s in 0..2 {
            let sbase = OFF_SLOT0 + s * SLOT_STRIDE;
            write_i32(ptr, sbase + SLOT_OFF_HW_CTX, -1);
            write_u32(ptr, sbase + SLOT_OFF_ACTIVE, 0);
        }
        write_u32(ptr, OFF_NUM_PACKETS_QUEUED, 0);
        write_u32(ptr, OFF_STATE, STATE_IDLE);
        write_u8(ptr, OFF_READY_FOR_MORE, 1);
    }
    let key = this as usize;
    let removed = decoders().lock().remove(&key).is_some();
    DIAG_SHUTDOWN.fetch_add(1, Ordering::Relaxed);
    if removed {
        DIAG_ACTIVE.fetch_sub(1, Ordering::Relaxed);
    }
    TL_DMO_POOL.with(|pool| pool.borrow_mut().release_key(key));
}

/// Replaces `audDecoderXma2::Abort` / vtable `[7]` (`0x050f2ae0`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_pc_xma2_abort(this: *mut c_void) -> u8 {
    if this.is_null() {
        return 0;
    }
    let ptr = this as *mut u8;
    let key = this as usize;
    {
        let mut map = decoders().lock();
        if let Some(st) = map.get_mut(&key) {
            st.slots = [None, None];
            st.read_slot = 0;
            st.write_slot = 0;
            st.clear_pending_pcm();
            st.dmo_needs_reset = true;
            unsafe {
                sync_rage_fields(ptr, st);
                write_u32(ptr, OFF_STATE, STATE_FINISHED);
                write_u8(ptr, OFF_ABORT_CURRENT, 0);
            }
        } else {
            unsafe {
                write_u32(ptr, OFF_NUM_PACKETS_QUEUED, 0);
                write_u32(ptr, OFF_STATE, STATE_FINISHED);
                write_i32(ptr, OFF_READ_SLOT, 0);
                write_i32(ptr, OFF_WRITE_SLOT, 0);
                write_u8(ptr, OFF_READY_FOR_MORE, 1);
                write_u8(ptr, OFF_ABORT_CURRENT, 0);
            }
        }
    }
    TL_DMO_POOL.with(|pool| pool.borrow_mut().release_key(key));
    1
}

/// Replaces `audDecoderXma2::ClearBuffer` / vtable `[8]` (`0x04ee89e0`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_pc_xma2_clear_buffer(this: *mut c_void) {
    if this.is_null() {
        return;
    }
    let ptr = this as *mut u8;
    let base = exe_base();
    if base != 0 {
        unsafe {
            let ring_reset: unsafe extern "C" fn(*mut c_void) =
                std::mem::transmute(base + RVA_AUD_RING_RESET);
            ring_reset(ptr.add(OFF_RING_BUF) as *mut c_void);
        }
    }
    unsafe {
        write_u32(ptr, OFF_BYTES_SUBMITTED, 0);
    }
    let key = this as usize;
    if let Some(st) = decoders().lock().get_mut(&key) {
        st.clear_pending_pcm();
    }
}

/// Replaces `audDecoderXma2::SubmitPacket` / vtable `[4]` (`0x000785d0`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_pc_xma2_submit_packet(this: *mut c_void, packet: *const c_void) {
    if this.is_null() || packet.is_null() {
        return;
    }
    DIAG_SUBMIT.fetch_add(1, Ordering::Relaxed);
    let ptr = this as *mut u8;
    let pkt_ptr = packet as *const u8;
    let (in_buf, in_bytes, play_begin, play_end, loop_begin, loop_end, flag33) = unsafe {
        (
            *(pkt_ptr as *const usize),
            read_u32(pkt_ptr, 0x10) as usize,
            read_u32(pkt_ptr, 0x14),
            read_u32(pkt_ptr, 0x18),
            read_u32(pkt_ptr, 0x1c),
            read_u32(pkt_ptr, 0x20),
            read_u8(pkt_ptr, 0x33),
        )
    };

    let Some(qp) =
        QueuedPacket::from_raw(in_buf, in_bytes, play_begin, play_end, loop_begin, loop_end, flag33)
    else {
        DIAG_ERRORS.fetch_add(1, Ordering::Relaxed);
        unsafe { write_u32(ptr, OFF_STATE, STATE_ERROR) };
        return;
    };

    let key = this as usize;
    let mut map = decoders().lock();
    let st = map.entry(key).or_insert_with(|| unsafe {
        let ch = read_u32(ptr, OFF_NUM_CHANNELS).clamp(1, 2);
        let sr = read_u32(ptr, OFF_RAW_SAMPLE_RATE).max(24000);
        PcXma2State::new(ch, sr)
    });

    let ws = st.write_slot & 1;
    let was_empty = st.slots[st.read_slot & 1].is_none();
    st.slots[ws] = Some(qp);
    if was_empty {
        st.read_slot = ws;
        st.dmo_needs_reset = true;
    }
    st.write_slot = ws ^ 1;

    unsafe {
        let prev_bytes = read_u32(ptr, OFF_BYTES_SUBMITTED);
        write_u32(ptr, OFF_BYTES_SUBMITTED, prev_bytes.wrapping_add(in_bytes as u32));
        let seq = read_u32(ptr, OFF_SEQ_COUNTER);
        write_u32(ptr, OFF_SEQ_COUNTER, seq.wrapping_add(1));
        write_u32(ptr, OFF_STATE, STATE_DECODING);
        sync_rage_fields(ptr, st);
    }
}

/// Replaces `audDecoderXma2::Update` / vtable `[5]` (`0x00078120`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gta6_pc_xma2_update(this: *mut c_void) {
    if this.is_null() {
        return;
    }
    DIAG_UPDATE.fetch_add(1, Ordering::Relaxed);
    let t_upd = if diag_enabled() {
        Some(std::time::Instant::now())
    } else {
        None
    };
    let ptr = this as *mut u8;
    let cur_state = unsafe { read_u32(ptr, OFF_STATE) };
    if cur_state == STATE_FINISHED {
        return;
    }
    let abort_req = unsafe { read_u8(ptr, OFF_ABORT_CURRENT) } != 0;

    let key = this as usize;
    // Extract active state briefly so we never hold the global map lock while running COM decode
    // or calling back into RAGE's `audRingBuffer::Write`.
    let mut st = {
        let mut map = decoders().lock();
        match map.remove(&key) {
            Some(s) => s,
            None => return,
        }
    };

    if abort_req {
        unsafe { write_u8(ptr, OFF_ABORT_CURRENT, 0) };
        let rs = st.read_slot & 1;
        st.slots[rs] = None;
        st.clear_pending_pcm();
        st.dmo_needs_reset = true;
        let next = rs ^ 1;
        if st.slots[next].is_some() {
            st.read_slot = next;
        } else {
            st.read_slot = 0;
            st.write_slot = 0;
            unsafe {
                write_u32(ptr, OFF_STATE, STATE_FINISHED);
                sync_rage_fields(ptr, &st);
            }
            TL_DMO_POOL.with(|pool| pool.borrow_mut().release_key(key));
            decoders().lock().insert(key, st);
            return;
        }
    }

    let ch = st.channels as usize;
    let frame_align_bytes = 2 * ch;
    let mut free_bytes = unsafe { rage_ring_free_bytes(ptr) } & !(frame_align_bytes - 1);

    // 1. Flush any residual decoded PCM into RAGE's ring buffer first.
    if st.pending_read < st.pending_pcm.len() && free_bytes >= frame_align_bytes {
        let avail_i16 = st.pending_pcm.len() - st.pending_read;
        let max_i16 = (free_bytes / 2) & !(ch - 1);
        let take = avail_i16.min(max_i16);
        if take > 0 {
            let slice = &st.pending_pcm[st.pending_read..st.pending_read + take];
            unsafe { rage_ring_write(ptr, slice) };
            if diag_enabled() {
                diag_record_pcm(slice);
            }
            DIAG_SAMPLES_WRITTEN.fetch_add((take / ch) as u64, Ordering::Relaxed);
            st.pending_read += take;
            free_bytes = free_bytes.saturating_sub(take * 2);
            if st.pending_read >= st.pending_pcm.len() {
                st.clear_pending_pcm();
            }
        }
    }

    // 2. If ring buffer still has room for >= 256 samples, decode 1..=3 XMA2 frames on demand.
    if st.pending_read >= st.pending_pcm.len() && free_bytes >= 512 * ch {
        let rs = st.read_slot & 1;
        let sr = st.clamped_sr;
        let channels = st.channels;
        if let Some(ref mut pkt) = st.slots[rs] {
            let need_reset = st.dmo_needs_reset;
            st.dmo_needs_reset = false;
            let want_frames = (free_bytes / (XMA2_SAMPLES_PER_FRAME as usize * 2 * ch)).clamp(1, 4);
            let mut decoded_ok = false;
            TL_DMO_POOL.with(|pool_cell| {
                let mut pool = pool_cell.borrow_mut();
                if let Some(dmo) = pool.acquire(key, sr, channels) {
                    if need_reset {
                        dmo.flush();
                    }
                    decoded_ok = decode_packet_chunk(
                        pkt,
                        ch,
                        dmo,
                        &mut st.pending_pcm,
                        want_frames,
                    );
                } else {
                    DIAG_ERRORS.fetch_add(1, Ordering::Relaxed);
                }
            });

            if !decoded_ok {
                pkt.finished = true;
            }
        }

        // Push newly decoded PCM into ring buffer.
        if st.pending_read < st.pending_pcm.len() && free_bytes >= frame_align_bytes {
            let avail_i16 = st.pending_pcm.len() - st.pending_read;
            let max_i16 = (free_bytes / 2) & !(ch - 1);
            let take = avail_i16.min(max_i16);
            if take > 0 {
                let slice = &st.pending_pcm[st.pending_read..st.pending_read + take];
                unsafe { rage_ring_write(ptr, slice) };
                if diag_enabled() {
                    diag_record_pcm(slice);
                }
                DIAG_SAMPLES_WRITTEN.fetch_add((take / ch) as u64, Ordering::Relaxed);
                st.pending_read += take;
                if st.pending_read >= st.pending_pcm.len() {
                    st.clear_pending_pcm();
                }
            }
        }
    }

    // 3. Advance read slot if active packet finished and all its decoded PCM has been pushed.
    let rs = st.read_slot & 1;
    let active_done = st.slots[rs].as_ref().is_some_and(|p| p.finished)
        && st.pending_read >= st.pending_pcm.len();
    if active_done {
        st.slots[rs] = None;
        st.dmo_needs_reset = true;
        let next = rs ^ 1;
        if st.slots[next].is_some() {
            st.read_slot = next;
            unsafe { write_u32(ptr, OFF_STATE, STATE_DECODING) };
        } else {
            st.read_slot = 0;
            st.write_slot = 0;
            unsafe { write_u32(ptr, OFF_STATE, STATE_FINISHED) };
            TL_DMO_POOL.with(|pool| pool.borrow_mut().release_key(key));
        }
    } else if st.slots[rs].is_none() {
        unsafe { write_u32(ptr, OFF_STATE, STATE_FINISHED) };
    } else {
        unsafe { write_u32(ptr, OFF_STATE, STATE_DECODING) };
    }

    unsafe {
        write_u32(ptr, OFF_STALL_COUNTER, 0);
        sync_rage_fields(ptr, &st);
    }

    // Re-insert unless Shutdown/Init raced on the same key while we were decoding.
    let mut map = decoders().lock();
    map.entry(key).or_insert(st);
    drop(map);
    if let Some(t0) = t_upd {
        let us = t0.elapsed().as_micros() as u64;
        DIAG_UPD_TIMED.fetch_add(1, Ordering::Relaxed);
        DIAG_UPD_US_SUM.fetch_add(us, Ordering::Relaxed);
        DIAG_UPD_US_MAX.fetch_max(us, Ordering::Relaxed);
    }
}

// =============================================================================
// Unit Tests (Real GTA VI XMA2 Vehicle Engine Vectors + Seek + Loop Fidelity)
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn load_sample_if_present(name: &str) -> Option<Vec<u8>> {
        let dir = std::env::var_os("GTA6_XMA2_TEST_SAMPLE_DIR")?;
        let scratch = std::path::Path::new(&dir)
            .join(name);
        // Optional local XMA2 test vectors (skipped cleanly when env var is unset)
        std::fs::read(scratch).ok()
    }

    #[test]
    fn wmadmod_creates_and_flushes_cleanly_for_mono_and_stereo() {
        for &(sr, ch) in &[(24000, 1), (32000, 1), (44100, 1), (48000, 1), (32000, 2)] {
            let mut dmo = WmaDmoDecoder::create(sr, ch)
                .unwrap_or_else(|| panic!("WMADMOD failed for sr={sr} ch={ch}"));
            dmo.flush();
        }
    }

    #[test]
    fn xma2_stream_index_rejects_empty_and_short_buffers() {
        assert_eq!(Xma2StreamIndex::build(&[]).total_frames, 0);
        assert_eq!(Xma2StreamIndex::build(&[0u8; 1024]).total_frames, 0);
    }

    #[test]
    fn copy_bits_msb_and_wma3_pack_bit_exact() {
        let mut src = [0u8; 128];
        for (i, b) in src.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(73).wrapping_add(19);
        }
        for sbit in [0usize, 1, 3, 5, 7, 13, 21] {
            for dbit in [0usize, 1, 4, 5, 7] {
                for count in [1usize, 7, 8, 15, 16, 21, 63, 64, 137, 511] {
                    let mut fast = vec![0u8; 96];
                    let mut slow = vec![0u8; 96];
                    copy_bits_msb(&src, sbit, &mut fast, dbit, count);
                    for i in 0..count {
                        let bit = (src[(sbit + i) >> 3] >> (7 - ((sbit + i) & 7))) & 1;
                        if bit != 0 {
                            slow[(dbit + i) >> 3] |= 1u8 << (7 - ((dbit + i) & 7));
                        }
                    }
                    assert_eq!(fast, slow, "mismatch sbit={sbit} dbit={dbit} count={count}");
                }
            }
        }
    }

    #[test]
    fn decode_real_xma2_engine_samples_full_seek_and_loop() {
        let Some(raw) = load_sample_if_present("xma2_sample_0_rpf3_fi0_sr32000_n58880.bin") else {
            // Skip gracefully on machines without local scratch sample.
            return;
        };
        let idx = Xma2StreamIndex::build(&raw);
        assert_eq!(idx.total_frames, 115, "58880 / 512 = 115 frames");

        let mut dmo = WmaDmoDecoder::create(32000, 1).expect("WMADMOD 32k mono");
        // 1. Full non-looping decode via QueuedPacket state machine
        let mut qp = QueuedPacket::from_raw(raw.as_ptr() as usize, raw.len(), 0, 58880, 0, 0, 0)
            .expect("valid packet");
        let mut full_pcm = Vec::new();
        while !qp.finished {
            assert!(decode_packet_chunk(&mut qp, 1, &mut dmo, &mut full_pcm, 8));
        }
        assert!(full_pcm.len() >= 58000 && full_pcm.len() <= 58880, "len={}", full_pcm.len());
        let sum_sq: f64 = full_pcm.iter().map(|&s| ((s as f64) / 32768.0).powi(2)).sum();
        let rms = (sum_sq / full_pcm.len() as f64).sqrt();
        let peak = full_pcm.iter().map(|&s| (s as i32).abs()).max().unwrap_or(0);
        assert!(rms > 0.08 && rms < 0.30, "unexpected engine RMS={rms}");
        assert!(peak > 10000 && peak < 32760, "unexpected peak={peak} (clipping?)");

        // 2. Seek to sample 5120 (frame 10) and verify bit-exact match with continuous decode!
        let mut qp_seek =
            QueuedPacket::from_raw(raw.as_ptr() as usize, raw.len(), 5120, 10240, 0, 0, 0)
                .expect("valid seek packet");
        let mut seek_pcm = Vec::new();
        while !qp_seek.finished {
            assert!(decode_packet_chunk(&mut qp_seek, 1, &mut dmo, &mut seek_pcm, 4));
        }
        assert_eq!(seek_pcm.len(), 5120, "exact playEnd - playBegin sample count");
        // Continuous decode from F0 had 192-sample F0 skip_begin, so frame 10 aligns at 4928.
        let max_diff = seek_pcm
            .iter()
            .enumerate()
            .map(|(i, &s)| (s as i32 - full_pcm[4928 + i] as i32).abs())
            .max()
            .unwrap_or(99999);
        assert_eq!(max_diff, 0, "seek must match continuous decode bit-for-bit (0 LSB)");

        // 3. Looping packet [4096, 8192): decode 12,000 samples (nearly 3 full loops) cleanly!
        let mut qp_loop =
            QueuedPacket::from_raw(raw.as_ptr() as usize, raw.len(), 4096, 0, 4096, 8192, 0)
                .expect("valid loop packet");
        let mut loop_pcm = Vec::new();
        for _ in 0..40 {
            assert!(decode_packet_chunk(&mut qp_loop, 1, &mut dmo, &mut loop_pcm, 2));
            if loop_pcm.len() >= 12000 {
                break;
            }
        }
        assert!(!qp_loop.finished, "infinite loop packet must never finish on its own");
        assert!(loop_pcm.len() >= 12000, "loop produced {} samples", loop_pcm.len());
        // 4. Verify all 5 extracted real GTA VI vehicle engine XMA2 samples decode cleanly with 0 clipping.
        for &(fname, expected_frames) in &[
            ("xma2_sample_0_rpf3_fi0_sr32000_n58880.bin", 115u32),
            ("xma2_sample_1_rpf3_fi0_sr32000_n114176.bin", 223u32),
            ("xma2_sample_2_rpf3_fi0_sr32000_n35840.bin", 70u32),
            ("xma2_sample_3_rpf3_fi0_sr32000_n73216.bin", 143u32),
            ("xma2_sample_4_rpf3_fi0_sr32000_n267264.bin", 522u32),
        ] {
            let Some(buf) = load_sample_if_present(fname) else {
                continue;
            };
            let s_idx = Xma2StreamIndex::build(&buf);
            assert_eq!(s_idx.total_frames, expected_frames, "{fname}");
            let expected_n = expected_frames * XMA2_SAMPLES_PER_FRAME;
            let mut s_qp =
                QueuedPacket::from_raw(buf.as_ptr() as usize, buf.len(), 0, expected_n, 0, 0, 0)
                    .expect("valid sample packet");
            let mut s_pcm = Vec::with_capacity(expected_n as usize);
            while !s_qp.finished {
                assert!(decode_packet_chunk(&mut s_qp, 1, &mut dmo, &mut s_pcm, 8));
            }
            assert!(
                s_pcm.len() >= (expected_n as usize).saturating_sub(1024)
                    && s_pcm.len() <= expected_n as usize,
                "{fname}: len={} expected~={expected_n}",
                s_pcm.len()
            );
            let s_rms = (s_pcm.iter().map(|&s| ((s as f64) / 32768.0).powi(2)).sum::<f64>()
                / s_pcm.len() as f64)
                .sqrt();
            let s_clip = s_pcm.iter().filter(|&&s| (s as i32).abs() >= 32760).count();
            assert!(s_rms > 0.05 && s_rms < 0.50, "{fname}: rms={s_rms}");
            assert_eq!(s_clip, 0, "{fname}: clipping samples={s_clip}");
        }
    }
}
