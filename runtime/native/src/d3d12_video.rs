//! Native Windows D3D12 Hardware Video Processor + H.264 Video Encoder (`ID3D12VideoDevice3`)
//! + H.264 Main Profile Annex-B SPS/PPS Builder + Pure-Rust VFR ISO-BMFF MP4 Muxer.
//!
//! Pure Windows / D3D12 standard APIs only — zero vendor branches, zero D3D11 interop,
//! zero Media Foundation runtime MFTs, zero hooks, zero runtime translation.

use std::ffi::c_void;
use std::io::Write;
use std::mem::ManuallyDrop;
use std::path::Path;
use windows::Win32::Foundation::{HANDLE, RECT};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMMAND_LIST_TYPE_COPY, D3D12_COMMAND_LIST_TYPE_VIDEO_ENCODE,
    D3D12_COMMAND_LIST_TYPE_VIDEO_PROCESS, D3D12_COMMAND_QUEUE_DESC, D3D12_COMMAND_QUEUE_FLAG_NONE,
    D3D12_COMMAND_QUEUE_PRIORITY_NORMAL, D3D12_FENCE_FLAG_NONE, D3D12_HEAP_FLAG_NONE,
    D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE, D3D12_HEAP_TYPE_DEFAULT, D3D12_HEAP_TYPE_READBACK,
    D3D12_RESOURCE_BARRIER, D3D12_RESOURCE_BARRIER_0, D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
    D3D12_RESOURCE_BARRIER_FLAG_NONE, D3D12_RESOURCE_BARRIER_TYPE_TRANSITION, D3D12_RESOURCE_DESC,
    D3D12_RESOURCE_DIMENSION_BUFFER, D3D12_RESOURCE_DIMENSION_TEXTURE2D, D3D12_RESOURCE_FLAGS,
    D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE, D3D12_RESOURCE_FLAG_NONE,
    D3D12_RESOURCE_FLAG_VIDEO_ENCODE_REFERENCE_ONLY, D3D12_RESOURCE_STATES,
    D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST,
    D3D12_RESOURCE_STATE_VIDEO_ENCODE_READ, D3D12_RESOURCE_STATE_VIDEO_ENCODE_WRITE,
    D3D12_RESOURCE_STATE_VIDEO_PROCESS_READ, D3D12_RESOURCE_STATE_VIDEO_PROCESS_WRITE,
    D3D12_RESOURCE_TRANSITION_BARRIER, D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
    D3D12_TEXTURE_LAYOUT_UNKNOWN, ID3D12CommandAllocator, ID3D12CommandList, ID3D12CommandQueue,
    ID3D12Device, ID3D12Fence, ID3D12GraphicsCommandList, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
    DXGI_FORMAT_NV12, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_RATIONAL,
    DXGI_SAMPLE_DESC,
};
use windows::Win32::Media::MediaFoundation::{
    D3D12_FEATURE_DATA_VIDEO_ENCODER_CODEC_CONFIGURATION_SUPPORT,
    D3D12_FEATURE_DATA_VIDEO_ENCODER_RESOLUTION_SUPPORT_LIMITS,
    D3D12_FEATURE_DATA_VIDEO_ENCODER_SUPPORT, D3D12_FEATURE_DATA_VIDEO_PROCESS_SUPPORT,
    D3D12_FEATURE_VIDEO_ENCODER_CODEC_CONFIGURATION_SUPPORT, D3D12_FEATURE_VIDEO_ENCODER_SUPPORT,
    D3D12_FEATURE_VIDEO_PROCESS_SUPPORT, D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION,
    D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_0, D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_H264,
    D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_H264_DIRECT_MODES_DISABLED,
    D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_H264_FLAG_ENABLE_CABAC_ENCODING,
    D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_H264_FLAG_NONE,
    D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_H264_SLICES_DEBLOCKING_MODE_0_ALL_LUMA_CHROMA_SLICE_BLOCK_EDGES_ALWAYS_FILTERED,
    D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_H264_SLICES_DEBLOCKING_MODE_1_DISABLE_ALL_SLICE_BLOCK_EDGES,
    D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_H264_SLICES_DEBLOCKING_MODE_2_DISABLE_SLICE_BOUNDARIES_BLOCKS,
    D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_H264_SLICES_DEBLOCKING_MODE_FLAG_0_ALL_LUMA_CHROMA_SLICE_BLOCK_EDGES_ALWAYS_FILTERED,
    D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_H264_SLICES_DEBLOCKING_MODE_FLAG_1_DISABLE_ALL_SLICE_BLOCK_EDGES,
    D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_H264_SLICES_DEBLOCKING_MODE_FLAG_2_DISABLE_SLICE_BOUNDARIES_BLOCKS,
    D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_SUPPORT,
    D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_SUPPORT_0,
    D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_SUPPORT_H264,
    D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_SUPPORT_H264_FLAG_CABAC_ENCODING_SUPPORT,
    D3D12_VIDEO_ENCODER_CODEC_H264, D3D12_VIDEO_ENCODER_COMPRESSED_BITSTREAM,
    D3D12_VIDEO_ENCODER_DESC, D3D12_VIDEO_ENCODER_ENCODEFRAME_INPUT_ARGUMENTS,
    D3D12_VIDEO_ENCODER_ENCODEFRAME_OUTPUT_ARGUMENTS,
    D3D12_VIDEO_ENCODER_ENCODE_OPERATION_METADATA_BUFFER, D3D12_VIDEO_ENCODER_FLAG_NONE,
    D3D12_VIDEO_ENCODER_FRAME_SUBREGION_LAYOUT_MODE_FULL_FRAME,
    D3D12_VIDEO_ENCODER_FRAME_SUBREGION_METADATA, D3D12_VIDEO_ENCODER_FRAME_TYPE_H264_IDR_FRAME,
    D3D12_VIDEO_ENCODER_FRAME_TYPE_H264_P_FRAME, D3D12_VIDEO_ENCODER_HEAP_DESC,
    D3D12_VIDEO_ENCODER_HEAP_FLAG_NONE, D3D12_VIDEO_ENCODER_INTRA_REFRESH,
    D3D12_VIDEO_ENCODER_INTRA_REFRESH_MODE_NONE, D3D12_VIDEO_ENCODER_LEVELS_H264,
    D3D12_VIDEO_ENCODER_LEVELS_H264_51, D3D12_VIDEO_ENCODER_LEVELS_H264_52,
    D3D12_VIDEO_ENCODER_LEVEL_SETTING, D3D12_VIDEO_ENCODER_LEVEL_SETTING_0,
    D3D12_VIDEO_ENCODER_MOTION_ESTIMATION_PRECISION_MODE_MAXIMUM,
    D3D12_VIDEO_ENCODER_OUTPUT_METADATA, D3D12_VIDEO_ENCODER_PICTURE_CONTROL_CODEC_DATA,
    D3D12_VIDEO_ENCODER_PICTURE_CONTROL_CODEC_DATA_0,
    D3D12_VIDEO_ENCODER_PICTURE_CONTROL_CODEC_DATA_H264,
    D3D12_VIDEO_ENCODER_PICTURE_CONTROL_CODEC_DATA_H264_FLAG_NONE,
    D3D12_VIDEO_ENCODER_PICTURE_CONTROL_DESC,
    D3D12_VIDEO_ENCODER_PICTURE_CONTROL_FLAG_USED_AS_REFERENCE_PICTURE,
    D3D12_VIDEO_ENCODER_PICTURE_CONTROL_SUBREGIONS_LAYOUT_DATA,
    D3D12_VIDEO_ENCODER_PICTURE_RESOLUTION_DESC, D3D12_VIDEO_ENCODER_PROFILE_DESC,
    D3D12_VIDEO_ENCODER_PROFILE_DESC_0, D3D12_VIDEO_ENCODER_PROFILE_H264_MAIN,
    D3D12_VIDEO_ENCODER_RATE_CONTROL, D3D12_VIDEO_ENCODER_RATE_CONTROL_CONFIGURATION_PARAMS,
    D3D12_VIDEO_ENCODER_RATE_CONTROL_CONFIGURATION_PARAMS_0, D3D12_VIDEO_ENCODER_RATE_CONTROL_CQP,
    D3D12_VIDEO_ENCODER_RATE_CONTROL_FLAG_NONE, D3D12_VIDEO_ENCODER_RATE_CONTROL_MODE_CQP,
    D3D12_VIDEO_ENCODER_RECONSTRUCTED_PICTURE,
    D3D12_VIDEO_ENCODER_REFERENCE_PICTURE_DESCRIPTOR_H264,
    D3D12_VIDEO_ENCODER_RESOLVE_METADATA_INPUT_ARGUMENTS,
    D3D12_VIDEO_ENCODER_RESOLVE_METADATA_OUTPUT_ARGUMENTS,
    D3D12_VIDEO_ENCODER_SEQUENCE_CONTROL_DESC, D3D12_VIDEO_ENCODER_SEQUENCE_CONTROL_FLAG_NONE,
    D3D12_VIDEO_ENCODER_SEQUENCE_GOP_STRUCTURE, D3D12_VIDEO_ENCODER_SEQUENCE_GOP_STRUCTURE_0,
    D3D12_VIDEO_ENCODER_SEQUENCE_GOP_STRUCTURE_H264,
    D3D12_VIDEO_ENCODER_SUPPORT_FLAG_GENERAL_SUPPORT_OK,
    D3D12_VIDEO_ENCODER_SUPPORT_FLAG_RECONSTRUCTED_FRAMES_REQUIRE_TEXTURE_ARRAYS,
    D3D12_VIDEO_ENCODE_REFERENCE_FRAMES, D3D12_VIDEO_FIELD_TYPE_NONE, D3D12_VIDEO_FORMAT,
    D3D12_VIDEO_FRAME_STEREO_FORMAT_NONE, D3D12_VIDEO_PROCESS_ALPHA_BLENDING,
    D3D12_VIDEO_PROCESS_ALPHA_FILL_MODE_OPAQUE, D3D12_VIDEO_PROCESS_DEINTERLACE_FLAG_NONE,
    D3D12_VIDEO_PROCESS_FILTER_FLAG_NONE, D3D12_VIDEO_PROCESS_INPUT_STREAM,
    D3D12_VIDEO_PROCESS_INPUT_STREAM_ARGUMENTS, D3D12_VIDEO_PROCESS_INPUT_STREAM_DESC,
    D3D12_VIDEO_PROCESS_INPUT_STREAM_FLAG_NONE, D3D12_VIDEO_PROCESS_INPUT_STREAM_RATE,
    D3D12_VIDEO_PROCESS_LUMA_KEY, D3D12_VIDEO_PROCESS_ORIENTATION_DEFAULT,
    D3D12_VIDEO_PROCESS_OUTPUT_STREAM, D3D12_VIDEO_PROCESS_OUTPUT_STREAM_ARGUMENTS,
    D3D12_VIDEO_PROCESS_OUTPUT_STREAM_DESC, D3D12_VIDEO_PROCESS_REFERENCE_SET,
    D3D12_VIDEO_PROCESS_SUPPORT_FLAG_SUPPORTED, D3D12_VIDEO_PROCESS_TRANSFORM, D3D12_VIDEO_SAMPLE,
    D3D12_VIDEO_SIZE_RANGE, ID3D12VideoDevice3, ID3D12VideoEncodeCommandList2, ID3D12VideoEncoder,
    ID3D12VideoEncoderHeap, ID3D12VideoProcessCommandList, ID3D12VideoProcessor,
};
use windows_core::Interface;
use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::Threading::WaitForSingleObject;

unsafe extern "system" {
    fn CreateEventW(
        lp_event_attributes: *const c_void,
        b_manual_reset: i32,
        b_initial_state: i32,
        lp_name: *const u16,
    ) -> *mut c_void;
}

pub const VIDEO_RING_SLOTS: usize = 2;
pub const BITSTREAM_BUF_BYTES: u64 = 3 * 1024 * 1024; // 3 MiB per slot (headroom for 1440p CQP I-frames)
pub const HW_META_BUF_BYTES: u64 = 256 * 1024;
pub const RESOLVED_META_BUF_BYTES: u64 = 4096;
pub const DEFAULT_GOP_LEN: u32 = 60;
pub const DEFAULT_QP_I: u32 = 18;
pub const DEFAULT_QP_P: u32 = 20;

/// One encoded H.264 access unit stored in the compressed in-RAM replay ring.
#[derive(Clone)]
pub struct EncodedVideoPacket {
    pub frame: u64,
    pub wf_cur: u64,
    pub qpc_raw: u64,
    pub t_sec: f64,
    pub t_anc: f64,
    pub dt_ms: f64,
    pub is_idr: bool,
    /// Raw Annex-B slice NALU(s) produced by D3D12VideoEncoder (starts with `00 00 00 01` or `00 00 01`).
    pub annexb_vcl: Vec<u8>,
}

// =============================================================================
// H.264 Main Profile Annex-B SPS & PPS Builder (zero external dependencies)
// =============================================================================

struct H264BitWriter {
    bytes: Vec<u8>,
    cur: u8,
    bits_in_cur: u8,
}

impl H264BitWriter {
    fn new() -> Self {
        Self {
            bytes: Vec::with_capacity(64),
            cur: 0,
            bits_in_cur: 0,
        }
    }

    fn write_bit(&mut self, bit: u32) {
        self.cur = (self.cur << 1) | ((bit & 1) as u8);
        self.bits_in_cur += 1;
        if self.bits_in_cur == 8 {
            self.bytes.push(self.cur);
            self.cur = 0;
            self.bits_in_cur = 0;
        }
    }

    fn write_bits(&mut self, val: u32, count: u8) {
        for i in (0..count).rev() {
            self.write_bit((val >> i) & 1);
        }
    }

    fn write_ue(&mut self, val: u32) {
        let code_num = val as u64 + 1;
        let bits = 64 - code_num.leading_zeros() as u8;
        for _ in 0..(bits - 1) {
            self.write_bit(0);
        }
        for i in (0..bits).rev() {
            self.write_bit(((code_num >> i) & 1) as u32);
        }
    }

    fn write_se(&mut self, val: i32) {
        let code_num = if val <= 0 {
            ((-val) as u32) * 2
        } else {
            (val as u32) * 2 - 1
        };
        self.write_ue(code_num);
    }

    fn rbsp_trailing_bits(&mut self) {
        self.write_bit(1);
        while self.bits_in_cur != 0 {
            self.write_bit(0);
        }
    }

    /// Converts raw RBSP payload into an EBSP NALU (with `nal_header` byte + emulation-prevention `00 00 03`).
    fn into_nal(mut self, nal_header: u8) -> Vec<u8> {
        self.rbsp_trailing_bits();
        let mut out = Vec::with_capacity(self.bytes.len() + 8);
        out.push(nal_header);
        let mut zeros = 0u32;
        for b in self.bytes {
            if zeros >= 2 && b <= 3 {
                out.push(0x03);
                zeros = 0;
            }
            out.push(b);
            if b == 0 {
                zeros += 1;
            } else {
                zeros = 0;
            }
        }
        out
    }
}

fn h264_level_idc(level: D3D12_VIDEO_ENCODER_LEVELS_H264) -> u8 {
    match level.0 {
        0 => 10,
        1 => 11,
        2 => 11,
        3 => 12,
        4 => 13,
        5 => 20,
        6 => 21,
        7 => 22,
        8 => 30,
        9 => 31,
        10 => 32,
        11 => 40,
        12 => 41,
        13 => 42,
        14 => 50,
        15 => 51,
        16 => 52,
        17 => 60,
        18 => 61,
        19 => 62,
        _ => 51,
    }
}

/// Builds an H.264 Main Profile SPS NALU (without start code) matching our exact D3D12 encoder setup.
pub fn build_h264_main_sps(
    width: u32,
    height: u32,
    level_idc: u8,
    log2_max_frame_num_minus4: u8,
    pic_order_cnt_type: u8,
    log2_max_pic_order_cnt_lsb_minus4: u8,
    max_num_ref_frames: u32,
) -> Vec<u8> {
    let mut bw = H264BitWriter::new();
    bw.write_bits(77, 8); // profile_idc = Main (77)
    bw.write_bits(0x40, 8); // constraint_set1_flag = 1 (Main compatible)
    bw.write_bits(level_idc as u32, 8);
    bw.write_ue(0); // seq_parameter_set_id = 0
    bw.write_ue(log2_max_frame_num_minus4 as u32);
    bw.write_ue(pic_order_cnt_type as u32);
    if pic_order_cnt_type == 0 {
        bw.write_ue(log2_max_pic_order_cnt_lsb_minus4 as u32);
    }
    bw.write_ue(max_num_ref_frames);
    bw.write_bit(0); // gaps_in_frame_num_value_allowed_flag = 0

    let mb_w = width.div_ceil(16);
    let mb_h = height.div_ceil(16);
    bw.write_ue(mb_w - 1);
    bw.write_ue(mb_h - 1);
    bw.write_bit(1); // frame_mbs_only_flag = 1
    bw.write_bit(1); // direct_8x8_inference_flag = 1

    let crop_r = (mb_w * 16 - width) / 2;
    let crop_b = (mb_h * 16 - height) / 2;
    if crop_r > 0 || crop_b > 0 {
        bw.write_bit(1); // frame_cropping_flag = 1
        bw.write_ue(0); // left
        bw.write_ue(crop_r); // right
        bw.write_ue(0); // top
        bw.write_ue(crop_b); // bottom
    } else {
        bw.write_bit(0);
    }

    // VUI parameters: BT.709 studio range (matches DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709)
    bw.write_bit(1); // vui_parameters_present_flag = 1
    bw.write_bit(0); // aspect_ratio_info_present_flag
    bw.write_bit(0); // overscan_info_present_flag
    bw.write_bit(1); // video_signal_type_present_flag
    bw.write_bits(5, 3); // video_format = Unspecified (5)
    bw.write_bit(0); // video_full_range_flag = 0 (studio/limited 16..235)
    bw.write_bit(1); // colour_description_present_flag = 1
    bw.write_bits(1, 8); // colour_primaries = BT.709 (1)
    bw.write_bits(1, 8); // transfer_characteristics = BT.709 (1)
    bw.write_bits(1, 8); // matrix_coefficients = BT.709 (1)
    bw.write_bit(0); // chroma_loc_info_present_flag
    bw.write_bit(0); // timing_info_present_flag (VFR timing is in MP4 stts)
    bw.write_bit(0); // nal_hrd_parameters_present_flag
    bw.write_bit(0); // vcl_hrd_parameters_present_flag
    bw.write_bit(0); // pic_struct_present_flag
    bw.write_bit(0); // bitstream_restriction_flag

    bw.into_nal(0x67) // nal_ref_idc=3, nal_unit_type=7 (SPS)
}

/// Builds an H.264 Main Profile PPS NALU (without start code) matching our exact D3D12 encoder setup.
pub fn build_h264_main_pps(cabac: bool, deblocking_control_present: bool) -> Vec<u8> {
    let mut bw = H264BitWriter::new();
    bw.write_ue(0); // pic_parameter_set_id = 0
    bw.write_ue(0); // seq_parameter_set_id = 0
    bw.write_bit(u32::from(cabac)); // entropy_coding_mode_flag
    bw.write_bit(0); // bottom_field_pic_order_in_frame_present_flag
    bw.write_ue(0); // num_slice_groups_minus1
    bw.write_ue(0); // num_ref_idx_l0_default_active_minus1 (1 ref)
    bw.write_ue(0); // num_ref_idx_l1_default_active_minus1
    bw.write_bit(0); // weighted_pred_flag
    bw.write_bits(0, 2); // weighted_bipred_idc
    bw.write_se(0); // pic_init_qp_minus26 = 0 (D3D12 H.264 standard)
    bw.write_se(0); // pic_init_qs_minus26 = 0
    bw.write_se(0); // chroma_qp_index_offset = 0
    bw.write_bit(u32::from(deblocking_control_present));
    bw.write_bit(0); // constrained_intra_pred_flag
    bw.write_bit(0); // redundant_pic_cnt_present_flag
    bw.into_nal(0x68) // nal_ref_idc=3, nal_unit_type=8 (PPS)
}

// =============================================================================
// Pure-Rust VFR ISO-BMFF MP4 Muxer (H.264 avc1, exact per-frame QPC durations)
// =============================================================================

/// Splits an Annex-B byte buffer into individual NALUs (excluding start codes).
pub fn split_annexb_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0usize;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                starts.push((i, i + 3));
                i += 3;
                continue;
            } else if i + 4 <= data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                starts.push((i, i + 4));
                i += 4;
                continue;
            }
        }
        i += 1;
    }
    let mut out = Vec::with_capacity(starts.len());
    for idx in 0..starts.len() {
        let s = starts[idx].1;
        let e = if idx + 1 < starts.len() {
            starts[idx + 1].0
        } else {
            data.len()
        };
        if s < e {
            out.push(&data[s..e]);
        }
    }
    out
}

fn push_box(dst: &mut Vec<u8>, tag: &[u8; 4], payload: &[u8]) {
    let len = (8 + payload.len()) as u32;
    dst.extend_from_slice(&len.to_be_bytes());
    dst.extend_from_slice(tag);
    dst.extend_from_slice(payload);
}

fn push_full_box(dst: &mut Vec<u8>, tag: &[u8; 4], version: u8, flags: u32, payload: &[u8]) {
    let len = (12 + payload.len()) as u32;
    dst.extend_from_slice(&len.to_be_bytes());
    dst.extend_from_slice(tag);
    let vf = ((version as u32) << 24) | (flags & 0x00FF_FFFF);
    dst.extend_from_slice(&vf.to_be_bytes());
    dst.extend_from_slice(payload);
}

/// Borrowed packet descriptor for zero-copy streaming MP4 muxing.
pub struct Mp4PacketRef<'a> {
    pub qpc_raw: u64,
    pub is_idr: bool,
    pub annexb_vcl: &'a [u8],
}

/// Writes a standalone, variable-frame-rate H.264 `.mp4` directly from encoded packets.
/// Every frame's exact QPC timestamp delta is preserved in `stts` (timescale = 90,000 Hz).
pub fn write_vfr_h264_mp4(
    path: &Path,
    width: u32,
    height: u32,
    sps_nal: &[u8],
    pps_nal: &[u8],
    packets: &[EncodedVideoPacket],
    qpc_freq_hz: f64,
) -> std::io::Result<u64> {
    let refs: Vec<Mp4PacketRef<'_>> = packets
        .iter()
        .map(|p| Mp4PacketRef {
            qpc_raw: p.qpc_raw,
            is_idr: p.is_idr,
            annexb_vcl: &p.annexb_vcl,
        })
        .collect();
    write_vfr_h264_mp4_refs(path, width, height, sps_nal, pps_nal, &refs, qpc_freq_hz)
}

/// Zero-copy streaming VFR H.264 `.mp4` muxer from borrowed Annex-B slices (O(1) RAM overhead).
pub fn write_vfr_h264_mp4_refs(
    path: &Path,
    width: u32,
    height: u32,
    sps_nal: &[u8],
    pps_nal: &[u8],
    packets: &[Mp4PacketRef<'_>],
    qpc_freq_hz: f64,
) -> std::io::Result<u64> {
    if packets.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "no video packets to mux",
        ));
    }
    const TIMESCALE: u32 = 90_000;

    // 1. Build ftyp box
    let mut ftyp_pay = Vec::with_capacity(24);
    ftyp_pay.extend_from_slice(b"isom");
    ftyp_pay.extend_from_slice(&0x0000_0200u32.to_be_bytes());
    ftyp_pay.extend_from_slice(b"isomiso2avc1mp41");
    let mut ftyp = Vec::with_capacity(32);
    push_box(&mut ftyp, b"ftyp", &ftyp_pay);

    // 2. Pass 1: measure AVCC sample sizes with zero payload allocation
    let mut sample_sizes: Vec<u32> = Vec::with_capacity(packets.len());
    let mut sync_samples: Vec<u32> = Vec::new();
    let mut mdat_payload_len: u64 = 0;

    for (i, pkt) in packets.iter().enumerate() {
        let nals = split_annexb_nals(pkt.annexb_vcl);
        let mut sz = 0u64;
        if nals.is_empty() {
            sz += 4 + pkt.annexb_vcl.len() as u64;
        } else {
            for nal in nals {
                let ntype = nal[0] & 0x1F;
                if ntype == 7 || ntype == 8 {
                    continue;
                }
                sz += 4 + nal.len() as u64;
            }
        }
        if pkt.is_idr {
            sync_samples.push((i + 1) as u32);
        }
        sample_sizes.push(sz as u32);
        mdat_payload_len += sz;
    }

    // 3. Exact per-frame VFR durations in 90 kHz ticks from QPC
    let freq = qpc_freq_hz.max(1.0);
    let mut sample_durs: Vec<u32> = Vec::with_capacity(packets.len());
    let mut total_dur: u64 = 0;
    for i in 0..packets.len() {
        let dur_ticks = if i + 1 < packets.len() {
            let dq = packets[i + 1].qpc_raw.saturating_sub(packets[i].qpc_raw);
            let ticks = ((dq as f64) * (TIMESCALE as f64) / freq).round() as u64;
            ticks.clamp(90, TIMESCALE as u64 * 2) as u32 // 1 ms .. 2 s safety clamp
        } else if let Some(&prev) = sample_durs.last() {
            prev
        } else {
            1500 // 16.67 ms fallback for 1-frame clip
        };
        sample_durs.push(dur_ticks);
        total_dur += dur_ticks as u64;
    }

    // Run-length compress stts
    let mut stts_runs: Vec<(u32, u32)> = Vec::new();
    for d in sample_durs {
        if let Some(last) = stts_runs.last_mut() {
            if last.1 == d {
                last.0 += 1;
                continue;
            }
        }
        stts_runs.push((1, d));
    }

    // mdat uses 64-bit largesize header (16 bytes) so offsets never overflow
    let mdat_data_offset: u64 = ftyp.len() as u64 + 16;

    // 4. Build moov box
    // mvhd (v1 for 64-bit duration)
    let mut mvhd_pay = Vec::with_capacity(108);
    mvhd_pay.extend_from_slice(&0u64.to_be_bytes()); // creation_time
    mvhd_pay.extend_from_slice(&0u64.to_be_bytes()); // modification_time
    mvhd_pay.extend_from_slice(&TIMESCALE.to_be_bytes());
    mvhd_pay.extend_from_slice(&total_dur.to_be_bytes());
    mvhd_pay.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate 1.0
    mvhd_pay.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
    mvhd_pay.extend_from_slice(&[0u8; 10]); // reserved
    for &m in &[0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
        mvhd_pay.extend_from_slice(&m.to_be_bytes());
    }
    mvhd_pay.extend_from_slice(&[0u8; 24]); // pre_defined
    mvhd_pay.extend_from_slice(&2u32.to_be_bytes()); // next_track_ID

    // tkhd (v1, flags=3 enabled+in_movie)
    let mut tkhd_pay = Vec::with_capacity(92);
    tkhd_pay.extend_from_slice(&0u64.to_be_bytes()); // creation
    tkhd_pay.extend_from_slice(&0u64.to_be_bytes()); // mod
    tkhd_pay.extend_from_slice(&1u32.to_be_bytes()); // track_ID
    tkhd_pay.extend_from_slice(&0u32.to_be_bytes()); // reserved
    tkhd_pay.extend_from_slice(&total_dur.to_be_bytes());
    tkhd_pay.extend_from_slice(&[0u8; 8]); // reserved
    tkhd_pay.extend_from_slice(&0u16.to_be_bytes()); // layer
    tkhd_pay.extend_from_slice(&0u16.to_be_bytes()); // alternate_group
    tkhd_pay.extend_from_slice(&0u16.to_be_bytes()); // volume
    tkhd_pay.extend_from_slice(&0u16.to_be_bytes()); // reserved
    for &m in &[0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
        tkhd_pay.extend_from_slice(&m.to_be_bytes());
    }
    tkhd_pay.extend_from_slice(&(width << 16).to_be_bytes());
    tkhd_pay.extend_from_slice(&(height << 16).to_be_bytes());

    // mdhd (v1)
    let mut mdhd_pay = Vec::with_capacity(32);
    mdhd_pay.extend_from_slice(&0u64.to_be_bytes());
    mdhd_pay.extend_from_slice(&0u64.to_be_bytes());
    mdhd_pay.extend_from_slice(&TIMESCALE.to_be_bytes());
    mdhd_pay.extend_from_slice(&total_dur.to_be_bytes());
    mdhd_pay.extend_from_slice(&0x55C4u16.to_be_bytes()); // 'und'
    mdhd_pay.extend_from_slice(&0u16.to_be_bytes());

    // hdlr
    let mut hdlr_pay = Vec::with_capacity(40);
    hdlr_pay.extend_from_slice(&0u32.to_be_bytes());
    hdlr_pay.extend_from_slice(b"vide");
    hdlr_pay.extend_from_slice(&[0u8; 12]);
    hdlr_pay.extend_from_slice(b"doomsday Replay\0");

    // vmhd
    let vmhd_pay = [0u8; 8];

    // dinf -> dref -> url
    let mut url_box = Vec::new();
    push_full_box(&mut url_box, b"url ", 0, 1, &[]);
    let mut dref_pay = Vec::new();
    dref_pay.extend_from_slice(&1u32.to_be_bytes());
    dref_pay.extend_from_slice(&url_box);
    let mut dref_box = Vec::new();
    push_full_box(&mut dref_box, b"dref", 0, 0, &dref_pay);
    let mut dinf_box = Vec::new();
    push_box(&mut dinf_box, b"dinf", &dref_box);

    // avcC
    let mut avcc_pay = Vec::with_capacity(16 + sps_nal.len() + pps_nal.len());
    avcc_pay.push(1); // configurationVersion
    avcc_pay.push(*sps_nal.get(1).unwrap_or(&77)); // AVCProfileIndication
    avcc_pay.push(*sps_nal.get(2).unwrap_or(&0x40)); // profile_compatibility
    avcc_pay.push(*sps_nal.get(3).unwrap_or(&51)); // AVCLevelIndication
    avcc_pay.push(0xFF); // lengthSizeMinusOne = 3 (4-byte NAL length)
    avcc_pay.push(0xE1); // numOfSequenceParameterSets = 1
    avcc_pay.extend_from_slice(&(sps_nal.len() as u16).to_be_bytes());
    avcc_pay.extend_from_slice(sps_nal);
    avcc_pay.push(1); // numOfPictureParameterSets = 1
    avcc_pay.extend_from_slice(&(pps_nal.len() as u16).to_be_bytes());
    avcc_pay.extend_from_slice(pps_nal);
    let mut avcc_box = Vec::new();
    push_box(&mut avcc_box, b"avcC", &avcc_pay);

    // colr (BT.709 nclx)
    let mut colr_pay = Vec::with_capacity(12);
    colr_pay.extend_from_slice(b"nclx");
    colr_pay.extend_from_slice(&1u16.to_be_bytes()); // BT.709 primaries
    colr_pay.extend_from_slice(&1u16.to_be_bytes()); // BT.709 transfer
    colr_pay.extend_from_slice(&1u16.to_be_bytes()); // BT.709 matrix
    colr_pay.push(0x00); // studio range
    let mut colr_box = Vec::new();
    push_box(&mut colr_box, b"colr", &colr_pay);

    // avc1 visual sample entry
    let mut avc1_pay = Vec::with_capacity(96 + avcc_box.len() + colr_box.len());
    avc1_pay.extend_from_slice(&[0u8; 6]); // reserved
    avc1_pay.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
    avc1_pay.extend_from_slice(&[0u8; 16]); // pre_defined + reserved
    avc1_pay.extend_from_slice(&(width as u16).to_be_bytes());
    avc1_pay.extend_from_slice(&(height as u16).to_be_bytes());
    avc1_pay.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // horiz 72 dpi
    avc1_pay.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // vert 72 dpi
    avc1_pay.extend_from_slice(&0u32.to_be_bytes()); // reserved
    avc1_pay.extend_from_slice(&1u16.to_be_bytes()); // frame_count
    avc1_pay.extend_from_slice(&[0u8; 32]); // compressorname
    avc1_pay.extend_from_slice(&0x0018u16.to_be_bytes()); // depth = 24
    avc1_pay.extend_from_slice(&0xFFFFu16.to_be_bytes()); // pre_defined = -1
    avc1_pay.extend_from_slice(&avcc_box);
    avc1_pay.extend_from_slice(&colr_box);
    let mut avc1_box = Vec::new();
    push_box(&mut avc1_box, b"avc1", &avc1_pay);

    // stsd
    let mut stsd_pay = Vec::new();
    stsd_pay.extend_from_slice(&1u32.to_be_bytes());
    stsd_pay.extend_from_slice(&avc1_box);
    let mut stsd_box = Vec::new();
    push_full_box(&mut stsd_box, b"stsd", 0, 0, &stsd_pay);

    // stts
    let mut stts_pay = Vec::with_capacity(4 + stts_runs.len() * 8);
    stts_pay.extend_from_slice(&(stts_runs.len() as u32).to_be_bytes());
    for (cnt, dur) in stts_runs {
        stts_pay.extend_from_slice(&cnt.to_be_bytes());
        stts_pay.extend_from_slice(&dur.to_be_bytes());
    }
    let mut stts_box = Vec::new();
    push_full_box(&mut stts_box, b"stts", 0, 0, &stts_pay);

    // stss (sync samples = IDR frames)
    let mut stss_box = Vec::new();
    if !sync_samples.is_empty() {
        let mut stss_pay = Vec::with_capacity(4 + sync_samples.len() * 4);
        stss_pay.extend_from_slice(&(sync_samples.len() as u32).to_be_bytes());
        for s in sync_samples {
            stss_pay.extend_from_slice(&s.to_be_bytes());
        }
        push_full_box(&mut stss_box, b"stss", 0, 0, &stss_pay);
    }

    // stsc (single chunk containing all samples)
    let mut stsc_pay = Vec::with_capacity(16);
    stsc_pay.extend_from_slice(&1u32.to_be_bytes());
    stsc_pay.extend_from_slice(&1u32.to_be_bytes()); // first_chunk
    stsc_pay.extend_from_slice(&(sample_sizes.len() as u32).to_be_bytes()); // samples_per_chunk
    stsc_pay.extend_from_slice(&1u32.to_be_bytes()); // sample_description_index
    let mut stsc_box = Vec::new();
    push_full_box(&mut stsc_box, b"stsc", 0, 0, &stsc_pay);

    // stsz
    let mut stsz_pay = Vec::with_capacity(8 + sample_sizes.len() * 4);
    stsz_pay.extend_from_slice(&0u32.to_be_bytes()); // variable sizes
    stsz_pay.extend_from_slice(&(sample_sizes.len() as u32).to_be_bytes());
    for sz in sample_sizes {
        stsz_pay.extend_from_slice(&sz.to_be_bytes());
    }
    let mut stsz_box = Vec::new();
    push_full_box(&mut stsz_box, b"stsz", 0, 0, &stsz_pay);

    // co64 (64-bit offset to single mdat chunk)
    let mut co64_pay = Vec::with_capacity(12);
    co64_pay.extend_from_slice(&1u32.to_be_bytes());
    co64_pay.extend_from_slice(&mdat_data_offset.to_be_bytes());
    let mut co64_box = Vec::new();
    push_full_box(&mut co64_box, b"co64", 0, 0, &co64_pay);

    // Assemble stbl -> minf -> mdia -> trak -> moov
    let mut stbl_pay = Vec::new();
    stbl_pay.extend_from_slice(&stsd_box);
    stbl_pay.extend_from_slice(&stts_box);
    stbl_pay.extend_from_slice(&stss_box);
    stbl_pay.extend_from_slice(&stsc_box);
    stbl_pay.extend_from_slice(&stsz_box);
    stbl_pay.extend_from_slice(&co64_box);
    let mut stbl_box = Vec::new();
    push_box(&mut stbl_box, b"stbl", &stbl_pay);

    let mut minf_pay = Vec::new();
    push_full_box(&mut minf_pay, b"vmhd", 0, 1, &vmhd_pay);
    minf_pay.extend_from_slice(&dinf_box);
    minf_pay.extend_from_slice(&stbl_box);
    let mut minf_box = Vec::new();
    push_box(&mut minf_box, b"minf", &minf_pay);

    let mut mdia_pay = Vec::new();
    push_full_box(&mut mdia_pay, b"mdhd", 1, 0, &mdhd_pay);
    push_full_box(&mut mdia_pay, b"hdlr", 0, 0, &hdlr_pay);
    mdia_pay.extend_from_slice(&minf_box);
    let mut mdia_box = Vec::new();
    push_box(&mut mdia_box, b"mdia", &mdia_pay);

    let mut trak_pay = Vec::new();
    push_full_box(&mut trak_pay, b"tkhd", 1, 3, &tkhd_pay);
    trak_pay.extend_from_slice(&mdia_box);
    let mut trak_box = Vec::new();
    push_box(&mut trak_box, b"trak", &trak_pay);

    let mut moov_pay = Vec::new();
    push_full_box(&mut moov_pay, b"mvhd", 1, 0, &mvhd_pay);
    moov_pay.extend_from_slice(&trak_box);
    let mut moov_box = Vec::new();
    push_box(&mut moov_box, b"moov", &moov_pay);

    // 5. Stream ftyp + mdat(largesize) + moov directly to disk (zero extra RAM copy!)
    let f = std::fs::File::create(path)?;
    let mut bw = std::io::BufWriter::with_capacity(512 * 1024, f);
    bw.write_all(&ftyp)?;
    let mdat_total_len: u64 = 16 + mdat_payload_len;
    bw.write_all(&1u32.to_be_bytes())?; // largesize marker
    bw.write_all(b"mdat")?;
    bw.write_all(&mdat_total_len.to_be_bytes())?;
    for pkt in packets {
        let nals = split_annexb_nals(pkt.annexb_vcl);
        if nals.is_empty() {
            bw.write_all(&(pkt.annexb_vcl.len() as u32).to_be_bytes())?;
            bw.write_all(pkt.annexb_vcl)?;
        } else {
            for nal in nals {
                let ntype = nal[0] & 0x1F;
                if ntype == 7 || ntype == 8 {
                    continue;
                }
                bw.write_all(&(nal.len() as u32).to_be_bytes())?;
                bw.write_all(nal)?;
            }
        }
    }
    bw.write_all(&moov_box)?;
    bw.flush()?;
    Ok(ftyp.len() as u64 + mdat_total_len + moov_box.len() as u64)
}

// =============================================================================
// Native D3D12 Hardware Video Processor + H.264 Encoder
// =============================================================================

fn make_transition_barrier(
    res: &ID3D12Resource,
    subres: u32,
    before: D3D12_RESOURCE_STATES,
    after: D3D12_RESOURCE_STATES,
) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                pResource: ManuallyDrop::new(Some(res.clone())),
                Subresource: subres,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    }
}

unsafe fn drop_barrier(mut b: D3D12_RESOURCE_BARRIER) {
    unsafe {
        let tr = ManuallyDrop::take(&mut b.Anonymous.Transition);
        let mut p = tr.pResource;
        ManuallyDrop::drop(&mut p);
    }
}

fn create_committed_buf(
    dev: &ID3D12Device,
    bytes: u64,
    heap: D3D12_HEAP_TYPE,
    init_state: D3D12_RESOURCE_STATES,
) -> Result<ID3D12Resource, String> {
    let hp = D3D12_HEAP_PROPERTIES {
        Type: heap,
        ..Default::default()
    };
    let rd = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Alignment: 0,
        Width: bytes,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_UNKNOWN,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_NONE,
    };
    let mut out: Option<ID3D12Resource> = None;
    unsafe {
        dev.CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &rd, init_state, None, &mut out)
            .map_err(|e| format!("CreateCommittedResource(buf {bytes}B): {e}"))?;
    }
    let res = out.ok_or_else(|| "CreateCommittedResource(buf) returned null".to_string())?;
    if crate::vram_ledger::enabled() {
        crate::vram_ledger::track_resource(dev, &res, crate::vram_ledger::Cat::Diag);
    }
    Ok(res)
}

fn create_committed_tex2d(
    dev: &ID3D12Device,
    w: u32,
    h: u32,
    array_size: u16,
    fmt: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT,
    flags: D3D12_RESOURCE_FLAGS,
    init_state: D3D12_RESOURCE_STATES,
) -> Result<ID3D12Resource, String> {
    let hp = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let rd = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Alignment: 0,
        Width: w as u64,
        Height: h,
        DepthOrArraySize: array_size,
        MipLevels: 1,
        Format: fmt,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
        Flags: flags,
    };
    let mut out: Option<ID3D12Resource> = None;
    unsafe {
        dev.CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &rd, init_state, None, &mut out)
            .map_err(|e| format!("CreateCommittedResource(tex {w}x{h}x{array_size} fmt={}): {e}", fmt.0))?;
    }
    let res = out.ok_or_else(|| "CreateCommittedResource(tex) returned null".to_string())?;
    if crate::vram_ledger::enabled() {
        crate::vram_ledger::track_resource(dev, &res, crate::vram_ledger::Cat::Diag);
    }
    Ok(res)
}

pub struct EncodedSlotPending {
    pub slot: usize,
    pub rb_fv: u64,
    pub frame: u64,
    pub wf_cur: u64,
    pub qpc_raw: u64,
    pub t_sec: f64,
    pub t_anc: f64,
    pub dt_ms: f64,
    pub is_idr: bool,
}

enum DpbStorage {
    ArrayTex(ID3D12Resource),
    SeparateTex([ID3D12Resource; 2]),
}

/// Complete native D3D12 hardware RGBA -> NV12 -> H.264 video encoder pipeline.
/// All commands run asynchronously on dedicated `VIDEO_PROCESS`, `VIDEO_ENCODE`, and `COPY`
/// queues — completely off the 3D/Compute rendering queues.
pub struct D3d12H264Encoder {
    pub src_width: u32,
    pub src_height: u32,
    pub width: u32,
    pub height: u32,
    pub gop_len: u32,
    pub qp_i: u32,
    pub qp_p: u32,
    pub cabac: bool,
    pub level: D3D12_VIDEO_ENCODER_LEVELS_H264,
    pub sps_nal: Vec<u8>,
    pub pps_nal: Vec<u8>,
    pub dpb_is_array: bool,
    pub vram_bytes: u64,
    pub readback_ram_bytes: u64,

    // Hardware queues + fences
    vp_queue: ID3D12CommandQueue,
    ve_queue: ID3D12CommandQueue,
    rb_queue: ID3D12CommandQueue,
    vp_fence: ID3D12Fence,
    ve_fence: ID3D12Fence,
    rb_fence: ID3D12Fence,
    vp_fv: u64,
    ve_fv: u64,
    rb_fv: u64,
    rb_event: HANDLE,

    // Video Processor & Encoder objects
    vp: ID3D12VideoProcessor,
    encoder: ID3D12VideoEncoder,
    enc_heap: ID3D12VideoEncoderHeap,
    deblock_mode: windows::Win32::Media::MediaFoundation::D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_H264_SLICES_DEBLOCKING_MODES,

    // Per-slot command allocators/lists + buffers
    vp_allocs: [ID3D12CommandAllocator; VIDEO_RING_SLOTS],
    vp_list: ID3D12VideoProcessCommandList,
    ve_allocs: [ID3D12CommandAllocator; VIDEO_RING_SLOTS],
    ve_list: ID3D12VideoEncodeCommandList2,
    rb_allocs: [ID3D12CommandAllocator; VIDEO_RING_SLOTS],
    rb_list: ID3D12GraphicsCommandList,

    pub rgba_inputs: [ID3D12Resource; VIDEO_RING_SLOTS],
    nv12_inputs: [ID3D12Resource; VIDEO_RING_SLOTS],
    bitstream_gpu: [ID3D12Resource; VIDEO_RING_SLOTS],
    bitstream_rb: [ID3D12Resource; VIDEO_RING_SLOTS],
    hw_meta_gpu: [ID3D12Resource; VIDEO_RING_SLOTS],
    resolved_meta_gpu: [ID3D12Resource; VIDEO_RING_SLOTS],
    resolved_meta_rb: [ID3D12Resource; VIDEO_RING_SLOTS],
    dpb: DpbStorage,

    // GOP / DPB progression state
    gop_pos: u32,
    idr_counter: u32,
    cur_dpb_idx: usize,
    prev_dpb_idx: usize,
    first_frame: bool,
}

unsafe impl Send for D3d12H264Encoder {}

impl Drop for D3d12H264Encoder {
    fn drop(&mut self) {
        if !self.rb_event.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.rb_event.0);
            }
            self.rb_event = HANDLE(std::ptr::null_mut());
        }
    }
}

/// Computes aspect-preserving 16-pixel-aligned H.264 encode dimensions capped at `max_height`
/// (e.g., `2560x1440` or `3840x2160` with `max_height = 720` -> `1280x720`).
/// Pass `max_height = 0` to keep native dimensions (rounded down to even).
pub fn compute_scaled_encode_dims(src_w: u32, src_h: u32, max_height: u32) -> (u32, u32) {
    let sw = src_w.max(64);
    let sh = src_h.max(64);
    if max_height == 0 || sh <= max_height {
        return ((sw & !1).max(64), (sh & !1).max(64));
    }
    let eh = (max_height & !15).max(64);
    let raw_w = ((sw as u64) * (eh as u64) + (sh as u64) / 2) / (sh as u64);
    let ew = ((((raw_w as u32) + 8) / 16) * 16).max(64);
    (ew, eh)
}

impl D3d12H264Encoder {
    /// Initializes native D3D12 Video Processor (RGBA8 -> NV12) + H.264 Main CQP Video Encoder
    /// at native source resolution (`src == enc`).
    pub fn new(
        device: &ID3D12Device,
        width: u32,
        height: u32,
        qp_i: u32,
        qp_p: u32,
        gop_len: u32,
    ) -> Result<Self, String> {
        Self::new_scaled(device, width, height, width, height, qp_i, qp_p, gop_len)
    }

    /// Initializes native D3D12 Video Processor (`src_width x src_height` RGBA8 -> `width x height`
    /// NV12 hardware downscale) + H.264 Main CQP Video Encoder (`width x height`).
    /// Returns `Err` cleanly on adapters without hardware D3D12 Video Encoding (e.g. WARP).
    pub fn new_scaled(
        device: &ID3D12Device,
        src_width: u32,
        src_height: u32,
        width: u32,
        height: u32,
        qp_i: u32,
        qp_p: u32,
        gop_len: u32,
    ) -> Result<Self, String> {
        let vdev: ID3D12VideoDevice3 = device
            .cast()
            .map_err(|e| format!("ID3D12VideoDevice3 unavailable: {e}"))?;

        // 1. Probe Video Processor RGBA8 (src) -> NV12 (enc) support
        let mut vp_sup = D3D12_FEATURE_DATA_VIDEO_PROCESS_SUPPORT {
            NodeIndex: 0,
            InputSample: D3D12_VIDEO_SAMPLE {
                Width: src_width,
                Height: src_height,
                Format: D3D12_VIDEO_FORMAT {
                    Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                    ColorSpace: DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                },
            },
            InputFieldType: D3D12_VIDEO_FIELD_TYPE_NONE,
            InputStereoFormat: D3D12_VIDEO_FRAME_STEREO_FORMAT_NONE,
            InputFrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            OutputFormat: D3D12_VIDEO_FORMAT {
                Format: DXGI_FORMAT_NV12,
                ColorSpace: DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
            },
            OutputStereoFormat: D3D12_VIDEO_FRAME_STEREO_FORMAT_NONE,
            OutputFrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            ..Default::default()
        };
        unsafe {
            vdev.CheckFeatureSupport(
                D3D12_FEATURE_VIDEO_PROCESS_SUPPORT,
                (&mut vp_sup as *mut D3D12_FEATURE_DATA_VIDEO_PROCESS_SUPPORT).cast(),
                std::mem::size_of::<D3D12_FEATURE_DATA_VIDEO_PROCESS_SUPPORT>() as u32,
            )
            .map_err(|e| format!("CheckFeatureSupport(VIDEO_PROCESS_SUPPORT): {e}"))?;
        }
        if (vp_sup.SupportFlags.0 & D3D12_VIDEO_PROCESS_SUPPORT_FLAG_SUPPORTED.0) == 0 {
            return Err(format!(
                "D3D12 VideoProcessor RGBA8->NV12 not supported (flags={:#x})",
                vp_sup.SupportFlags.0
            ));
        }

        // 2. Probe H.264 Main codec configuration support (CABAC & deblocking)
        let mut h264_profile = D3D12_VIDEO_ENCODER_PROFILE_H264_MAIN;
        let mut h264_cfg_sup = D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_SUPPORT_H264::default();
        let mut cfg_feat = D3D12_FEATURE_DATA_VIDEO_ENCODER_CODEC_CONFIGURATION_SUPPORT {
            NodeIndex: 0,
            Codec: D3D12_VIDEO_ENCODER_CODEC_H264,
            Profile: D3D12_VIDEO_ENCODER_PROFILE_DESC {
                DataSize: std::mem::size_of::<
                    windows::Win32::Media::MediaFoundation::D3D12_VIDEO_ENCODER_PROFILE_H264,
                >() as u32,
                Anonymous: D3D12_VIDEO_ENCODER_PROFILE_DESC_0 {
                    pH264Profile: &mut h264_profile,
                },
            },
            IsSupported: false.into(),
            CodecSupportLimits: D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_SUPPORT {
                DataSize: std::mem::size_of::<
                    D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_SUPPORT_H264,
                >() as u32,
                Anonymous: D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_SUPPORT_0 {
                    pH264Support: &mut h264_cfg_sup,
                },
            },
        };
        unsafe {
            vdev.CheckFeatureSupport(
                D3D12_FEATURE_VIDEO_ENCODER_CODEC_CONFIGURATION_SUPPORT,
                (&mut cfg_feat
                    as *mut D3D12_FEATURE_DATA_VIDEO_ENCODER_CODEC_CONFIGURATION_SUPPORT)
                    .cast(),
                std::mem::size_of::<D3D12_FEATURE_DATA_VIDEO_ENCODER_CODEC_CONFIGURATION_SUPPORT>()
                    as u32,
            )
            .map_err(|e| format!("CheckFeatureSupport(H264_CODEC_CONFIG): {e}"))?;
        }
        if !cfg_feat.IsSupported.as_bool() {
            return Err("D3D12 H.264 Main profile not supported".into());
        }

        let cabac = (h264_cfg_sup.SupportFlags.0
            & D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_SUPPORT_H264_FLAG_CABAC_ENCODING_SUPPORT.0)
            != 0;
        let deb_flags = h264_cfg_sup.DisableDeblockingFilterSupportedModes.0;
        let deblock_mode = if (deb_flags
            & D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_H264_SLICES_DEBLOCKING_MODE_FLAG_0_ALL_LUMA_CHROMA_SLICE_BLOCK_EDGES_ALWAYS_FILTERED.0)
            != 0
        {
            D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_H264_SLICES_DEBLOCKING_MODE_0_ALL_LUMA_CHROMA_SLICE_BLOCK_EDGES_ALWAYS_FILTERED
        } else if (deb_flags
            & D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_H264_SLICES_DEBLOCKING_MODE_FLAG_2_DISABLE_SLICE_BOUNDARIES_BLOCKS.0)
            != 0
        {
            D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_H264_SLICES_DEBLOCKING_MODE_2_DISABLE_SLICE_BOUNDARIES_BLOCKS
        } else if (deb_flags
            & D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_H264_SLICES_DEBLOCKING_MODE_FLAG_1_DISABLE_ALL_SLICE_BLOCK_EDGES.0)
            != 0
        {
            D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_H264_SLICES_DEBLOCKING_MODE_1_DISABLE_ALL_SLICE_BLOCK_EDGES
        } else {
            D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_H264_SLICES_DEBLOCKING_MODE_0_ALL_LUMA_CHROMA_SLICE_BLOCK_EDGES_ALWAYS_FILTERED
        };

        // 3. Probe full H.264 Encoder Support (CQP, IPPPP GOP, Full-Frame subregion, 1 DPB ref)
        let mut h264_cfg = D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_H264 {
            ConfigurationFlags: if cabac {
                D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_H264_FLAG_ENABLE_CABAC_ENCODING
            } else {
                D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_H264_FLAG_NONE
            },
            DirectModeConfig: D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_H264_DIRECT_MODES_DISABLED,
            DisableDeblockingFilterConfig: deblock_mode,
        };
        let mut h264_gop = D3D12_VIDEO_ENCODER_SEQUENCE_GOP_STRUCTURE_H264 {
            GOPLength: gop_len,
            PPicturePeriod: 1,
            pic_order_cnt_type: 0,
            log2_max_frame_num_minus4: 4,
            log2_max_pic_order_cnt_lsb_minus4: 4,
        };
        let rc_cqp = D3D12_VIDEO_ENCODER_RATE_CONTROL_CQP {
            ConstantQP_FullIntracodedFrame: qp_i,
            ConstantQP_InterPredictedFrame_PrevRefOnly: qp_p,
            ConstantQP_InterPredictedFrame_BiDirectionalRef: qp_p,
        };
        let res_desc = D3D12_VIDEO_ENCODER_PICTURE_RESOLUTION_DESC {
            Width: width,
            Height: height,
        };
        let mut res_limits = D3D12_FEATURE_DATA_VIDEO_ENCODER_RESOLUTION_SUPPORT_LIMITS::default();
        let mut suggested_profile = D3D12_VIDEO_ENCODER_PROFILE_H264_MAIN;
        let mut suggested_level = if width > 1920 {
            D3D12_VIDEO_ENCODER_LEVELS_H264_52
        } else {
            D3D12_VIDEO_ENCODER_LEVELS_H264_51
        };
        let mut enc_sup = D3D12_FEATURE_DATA_VIDEO_ENCODER_SUPPORT {
            NodeIndex: 0,
            Codec: D3D12_VIDEO_ENCODER_CODEC_H264,
            InputFormat: DXGI_FORMAT_NV12,
            CodecConfiguration: D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION {
                DataSize: std::mem::size_of::<D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_H264>()
                    as u32,
                Anonymous: D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_0 {
                    pH264Config: &mut h264_cfg,
                },
            },
            CodecGopSequence: D3D12_VIDEO_ENCODER_SEQUENCE_GOP_STRUCTURE {
                DataSize: std::mem::size_of::<D3D12_VIDEO_ENCODER_SEQUENCE_GOP_STRUCTURE_H264>()
                    as u32,
                Anonymous: D3D12_VIDEO_ENCODER_SEQUENCE_GOP_STRUCTURE_0 {
                    pH264GroupOfPictures: &mut h264_gop,
                },
            },
            RateControl: D3D12_VIDEO_ENCODER_RATE_CONTROL {
                Mode: D3D12_VIDEO_ENCODER_RATE_CONTROL_MODE_CQP,
                Flags: D3D12_VIDEO_ENCODER_RATE_CONTROL_FLAG_NONE,
                ConfigParams: D3D12_VIDEO_ENCODER_RATE_CONTROL_CONFIGURATION_PARAMS {
                    DataSize: std::mem::size_of::<D3D12_VIDEO_ENCODER_RATE_CONTROL_CQP>() as u32,
                    Anonymous: D3D12_VIDEO_ENCODER_RATE_CONTROL_CONFIGURATION_PARAMS_0 {
                        pConfiguration_CQP: &rc_cqp,
                    },
                },
                TargetFrameRate: DXGI_RATIONAL {
                    Numerator: 60,
                    Denominator: 1,
                },
            },
            IntraRefresh: D3D12_VIDEO_ENCODER_INTRA_REFRESH_MODE_NONE,
            SubregionFrameEncoding: D3D12_VIDEO_ENCODER_FRAME_SUBREGION_LAYOUT_MODE_FULL_FRAME,
            ResolutionsListCount: 1,
            pResolutionList: &res_desc,
            MaxReferenceFramesInDPB: 1,
            ValidationFlags: Default::default(),
            SupportFlags: Default::default(),
            SuggestedProfile: D3D12_VIDEO_ENCODER_PROFILE_DESC {
                DataSize: std::mem::size_of::<
                    windows::Win32::Media::MediaFoundation::D3D12_VIDEO_ENCODER_PROFILE_H264,
                >() as u32,
                Anonymous: D3D12_VIDEO_ENCODER_PROFILE_DESC_0 {
                    pH264Profile: &mut suggested_profile,
                },
            },
            SuggestedLevel: D3D12_VIDEO_ENCODER_LEVEL_SETTING {
                DataSize: std::mem::size_of::<D3D12_VIDEO_ENCODER_LEVELS_H264>() as u32,
                Anonymous: D3D12_VIDEO_ENCODER_LEVEL_SETTING_0 {
                    pH264LevelSetting: &mut suggested_level,
                },
            },
            pResolutionDependentSupport: &mut res_limits,
        };
        unsafe {
            vdev.CheckFeatureSupport(
                D3D12_FEATURE_VIDEO_ENCODER_SUPPORT,
                (&mut enc_sup as *mut D3D12_FEATURE_DATA_VIDEO_ENCODER_SUPPORT).cast(),
                std::mem::size_of::<D3D12_FEATURE_DATA_VIDEO_ENCODER_SUPPORT>() as u32,
            )
            .map_err(|e| format!("CheckFeatureSupport(VIDEO_ENCODER_SUPPORT): {e}"))?;
        }
        if (enc_sup.SupportFlags.0 & D3D12_VIDEO_ENCODER_SUPPORT_FLAG_GENERAL_SUPPORT_OK.0) == 0 {
            return Err(format!(
                "D3D12 H.264 encoder config rejected: support={:#x} validation={:#x}",
                enc_sup.SupportFlags.0, enc_sup.ValidationFlags.0
            ));
        }

        let dpb_is_array = (enc_sup.SupportFlags.0
            & D3D12_VIDEO_ENCODER_SUPPORT_FLAG_RECONSTRUCTED_FRAMES_REQUIRE_TEXTURE_ARRAYS.0)
            != 0;
        let chosen_level = if suggested_level.0 >= D3D12_VIDEO_ENCODER_LEVELS_H264_51.0 {
            suggested_level
        } else {
            D3D12_VIDEO_ENCODER_LEVELS_H264_51
        };

        // 4. Create dedicated queues (VIDEO_PROCESS, VIDEO_ENCODE, COPY) & fences
        let mk_q = |ty| -> Result<ID3D12CommandQueue, String> {
            let qd = D3D12_COMMAND_QUEUE_DESC {
                Type: ty,
                Priority: D3D12_COMMAND_QUEUE_PRIORITY_NORMAL.0,
                Flags: D3D12_COMMAND_QUEUE_FLAG_NONE,
                NodeMask: 0,
            };
            unsafe { device.CreateCommandQueue(&qd) }
                .map_err(|e| format!("CreateCommandQueue(ty={}): {e}", ty.0))
        };
        let vp_queue = mk_q(D3D12_COMMAND_LIST_TYPE_VIDEO_PROCESS)?;
        let ve_queue = mk_q(D3D12_COMMAND_LIST_TYPE_VIDEO_ENCODE)?;
        let rb_queue = mk_q(D3D12_COMMAND_LIST_TYPE_COPY)?;

        let mk_f = || -> Result<ID3D12Fence, String> {
            unsafe { device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }
                .map_err(|e| format!("CreateFence: {e}"))
        };
        let vp_fence = mk_f()?;
        let ve_fence = mk_f()?;
        let rb_fence = mk_f()?;
        let rb_ev_raw = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
        if rb_ev_raw.is_null() {
            return Err("CreateEventW failed".into());
        }
        let rb_event = HANDLE(rb_ev_raw);

        // 5. Create ID3D12VideoProcessor (RGBA8 -> NV12 BT.709)
        let vp_out_desc = D3D12_VIDEO_PROCESS_OUTPUT_STREAM_DESC {
            Format: DXGI_FORMAT_NV12,
            ColorSpace: DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
            AlphaFillMode: D3D12_VIDEO_PROCESS_ALPHA_FILL_MODE_OPAQUE,
            AlphaFillModeSourceStreamIndex: 0,
            BackgroundColor: [0.0, 0.0, 0.0, 1.0],
            FrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            EnableStereo: false.into(),
        };
        let vp_in_desc = D3D12_VIDEO_PROCESS_INPUT_STREAM_DESC {
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            ColorSpace: DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
            SourceAspectRatio: DXGI_RATIONAL {
                Numerator: 1,
                Denominator: 1,
            },
            DestinationAspectRatio: DXGI_RATIONAL {
                Numerator: 1,
                Denominator: 1,
            },
            FrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            SourceSizeRange: D3D12_VIDEO_SIZE_RANGE {
                MaxWidth: src_width,
                MaxHeight: src_height,
                MinWidth: src_width,
                MinHeight: src_height,
            },
            DestinationSizeRange: D3D12_VIDEO_SIZE_RANGE {
                MaxWidth: width,
                MaxHeight: height,
                MinWidth: width,
                MinHeight: height,
            },
            EnableOrientation: false.into(),
            FilterFlags: D3D12_VIDEO_PROCESS_FILTER_FLAG_NONE,
            StereoFormat: D3D12_VIDEO_FRAME_STEREO_FORMAT_NONE,
            FieldType: D3D12_VIDEO_FIELD_TYPE_NONE,
            DeinterlaceMode: D3D12_VIDEO_PROCESS_DEINTERLACE_FLAG_NONE,
            EnableAlphaBlending: false.into(),
            LumaKey: D3D12_VIDEO_PROCESS_LUMA_KEY::default(),
            NumPastFrames: 0,
            NumFutureFrames: 0,
            EnableAutoProcessing: false.into(),
        };
        let vp: ID3D12VideoProcessor = unsafe {
            vdev.CreateVideoProcessor(0, &vp_out_desc, std::slice::from_ref(&vp_in_desc))
                .map_err(|e| format!("CreateVideoProcessor: {e}"))?
        };

        // 6. Create ID3D12VideoEncoder + ID3D12VideoEncoderHeap
        let mut enc_profile = D3D12_VIDEO_ENCODER_PROFILE_H264_MAIN;
        let enc_desc = D3D12_VIDEO_ENCODER_DESC {
            NodeMask: 0,
            Flags: D3D12_VIDEO_ENCODER_FLAG_NONE,
            EncodeCodec: D3D12_VIDEO_ENCODER_CODEC_H264,
            EncodeProfile: D3D12_VIDEO_ENCODER_PROFILE_DESC {
                DataSize: std::mem::size_of::<
                    windows::Win32::Media::MediaFoundation::D3D12_VIDEO_ENCODER_PROFILE_H264,
                >() as u32,
                Anonymous: D3D12_VIDEO_ENCODER_PROFILE_DESC_0 {
                    pH264Profile: &mut enc_profile,
                },
            },
            InputFormat: DXGI_FORMAT_NV12,
            CodecConfiguration: D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION {
                DataSize: std::mem::size_of::<D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_H264>()
                    as u32,
                Anonymous: D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_0 {
                    pH264Config: &mut h264_cfg,
                },
            },
            MaxMotionEstimationPrecision:
                D3D12_VIDEO_ENCODER_MOTION_ESTIMATION_PRECISION_MODE_MAXIMUM,
        };
        let encoder: ID3D12VideoEncoder = unsafe {
            vdev.CreateVideoEncoder(&enc_desc)
                .map_err(|e| format!("CreateVideoEncoder: {e}"))?
        };

        let mut heap_profile = D3D12_VIDEO_ENCODER_PROFILE_H264_MAIN;
        let mut heap_level = chosen_level;
        let heap_desc = D3D12_VIDEO_ENCODER_HEAP_DESC {
            NodeMask: 0,
            Flags: D3D12_VIDEO_ENCODER_HEAP_FLAG_NONE,
            EncodeCodec: D3D12_VIDEO_ENCODER_CODEC_H264,
            EncodeProfile: D3D12_VIDEO_ENCODER_PROFILE_DESC {
                DataSize: std::mem::size_of::<
                    windows::Win32::Media::MediaFoundation::D3D12_VIDEO_ENCODER_PROFILE_H264,
                >() as u32,
                Anonymous: D3D12_VIDEO_ENCODER_PROFILE_DESC_0 {
                    pH264Profile: &mut heap_profile,
                },
            },
            EncodeLevel: D3D12_VIDEO_ENCODER_LEVEL_SETTING {
                DataSize: std::mem::size_of::<D3D12_VIDEO_ENCODER_LEVELS_H264>() as u32,
                Anonymous: D3D12_VIDEO_ENCODER_LEVEL_SETTING_0 {
                    pH264LevelSetting: &mut heap_level,
                },
            },
            ResolutionsListCount: 1,
            pResolutionList: &res_desc,
        };
        let enc_heap: ID3D12VideoEncoderHeap = unsafe {
            vdev.CreateVideoEncoderHeap(&heap_desc)
                .map_err(|e| format!("CreateVideoEncoderHeap: {e}"))?
        };

        // 7. Per-slot command allocators & lists
        let mk_alloc_arr = |ty| -> Result<[ID3D12CommandAllocator; VIDEO_RING_SLOTS], String> {
            let mut v = Vec::with_capacity(VIDEO_RING_SLOTS);
            for _ in 0..VIDEO_RING_SLOTS {
                let a: ID3D12CommandAllocator = unsafe { device.CreateCommandAllocator(ty) }
                    .map_err(|e| format!("CreateCommandAllocator(ty={}): {e}", ty.0))?;
                if crate::vram_ledger::enabled() {
                    crate::vram_ledger::track_cmd_alloc(&a);
                }
                v.push(a);
            }
            v.try_into().map_err(|_| "alloc array len".to_string())
        };
        let vp_allocs = mk_alloc_arr(D3D12_COMMAND_LIST_TYPE_VIDEO_PROCESS)?;
        let ve_allocs = mk_alloc_arr(D3D12_COMMAND_LIST_TYPE_VIDEO_ENCODE)?;
        let rb_allocs = mk_alloc_arr(D3D12_COMMAND_LIST_TYPE_COPY)?;

        let vp_list: ID3D12VideoProcessCommandList = unsafe {
            let cl: ID3D12VideoProcessCommandList = device
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_VIDEO_PROCESS, &vp_allocs[0], None)
                .map_err(|e| format!("CreateCommandList(VIDEO_PROCESS): {e}"))?;
            let _ = cl.Close();
            cl
        };
        let ve_list: ID3D12VideoEncodeCommandList2 = unsafe {
            let cl: ID3D12VideoEncodeCommandList2 = device
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_VIDEO_ENCODE, &ve_allocs[0], None)
                .map_err(|e| format!("CreateCommandList(VIDEO_ENCODE): {e}"))?;
            let _ = cl.Close();
            cl
        };
        let rb_list: ID3D12GraphicsCommandList = unsafe {
            let cl: ID3D12GraphicsCommandList = device
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &rb_allocs[0], None)
                .map_err(|e| format!("CreateCommandList(COPY): {e}"))?;
            let _ = cl.Close();
            cl
        };

        // 8. Allocate per-slot GPU textures & buffers + DPB
        let mk_arr = |mut f: Box<dyn FnMut() -> Result<ID3D12Resource, String>>| -> Result<[ID3D12Resource; VIDEO_RING_SLOTS], String> {
            let mut v = Vec::with_capacity(VIDEO_RING_SLOTS);
            for _ in 0..VIDEO_RING_SLOTS {
                v.push(f()?);
            }
            v.try_into().map_err(|_| "resource array len".to_string())
        };
        let rgba_inputs = mk_arr(Box::new(|| {
            create_committed_tex2d(
                device,
                src_width,
                src_height,
                1,
                DXGI_FORMAT_R8G8B8A8_UNORM,
                D3D12_RESOURCE_FLAG_NONE,
                D3D12_RESOURCE_STATE_COMMON,
            )
        }))?;
        let nv12_inputs = mk_arr(Box::new(|| {
            create_committed_tex2d(
                device,
                width,
                height,
                1,
                DXGI_FORMAT_NV12,
                D3D12_RESOURCE_FLAG_NONE,
                D3D12_RESOURCE_STATE_COMMON,
            )
        }))?;
        let bitstream_gpu = mk_arr(Box::new(|| {
            create_committed_buf(
                device,
                BITSTREAM_BUF_BYTES,
                D3D12_HEAP_TYPE_DEFAULT,
                D3D12_RESOURCE_STATE_COMMON,
            )
        }))?;
        let bitstream_rb = mk_arr(Box::new(|| {
            create_committed_buf(
                device,
                BITSTREAM_BUF_BYTES,
                D3D12_HEAP_TYPE_READBACK,
                D3D12_RESOURCE_STATE_COPY_DEST,
            )
        }))?;
        let hw_meta_gpu = mk_arr(Box::new(|| {
            create_committed_buf(
                device,
                HW_META_BUF_BYTES,
                D3D12_HEAP_TYPE_DEFAULT,
                D3D12_RESOURCE_STATE_COMMON,
            )
        }))?;
        let resolved_meta_gpu = mk_arr(Box::new(|| {
            create_committed_buf(
                device,
                RESOLVED_META_BUF_BYTES,
                D3D12_HEAP_TYPE_DEFAULT,
                D3D12_RESOURCE_STATE_COMMON,
            )
        }))?;
        let resolved_meta_rb = mk_arr(Box::new(|| {
            create_committed_buf(
                device,
                RESOLVED_META_BUF_BYTES,
                D3D12_HEAP_TYPE_READBACK,
                D3D12_RESOURCE_STATE_COPY_DEST,
            )
        }))?;

        let dpb_flags =
            D3D12_RESOURCE_FLAG_VIDEO_ENCODE_REFERENCE_ONLY | D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE;
        let dpb = if dpb_is_array {
            DpbStorage::ArrayTex(create_committed_tex2d(
                device,
                width,
                height,
                2,
                DXGI_FORMAT_NV12,
                dpb_flags,
                D3D12_RESOURCE_STATE_COMMON,
            )?)
        } else {
            let t0 = create_committed_tex2d(
                device,
                width,
                height,
                1,
                DXGI_FORMAT_NV12,
                dpb_flags,
                D3D12_RESOURCE_STATE_COMMON,
            )?;
            let t1 = create_committed_tex2d(
                device,
                width,
                height,
                1,
                DXGI_FORMAT_NV12,
                dpb_flags,
                D3D12_RESOURCE_STATE_COMMON,
            )?;
            DpbStorage::SeparateTex([t0, t1])
        };

        let src_px = (src_width as u64) * (src_height as u64);
        let enc_px = (width as u64) * (height as u64);
        let rgba_sz = src_px * 4;
        let nv12_sz = enc_px * 3 / 2;
        let vram_bytes = (VIDEO_RING_SLOTS as u64)
            * (rgba_sz + nv12_sz + BITSTREAM_BUF_BYTES + HW_META_BUF_BYTES + RESOLVED_META_BUF_BYTES)
            + 2 * nv12_sz;
        let readback_ram_bytes =
            (VIDEO_RING_SLOTS as u64) * (BITSTREAM_BUF_BYTES + RESOLVED_META_BUF_BYTES);

        let sps_nal = build_h264_main_sps(width, height, h264_level_idc(chosen_level), 4, 0, 4, 1);
        let pps_nal = build_h264_main_pps(cabac, true);

        Ok(Self {
            src_width,
            src_height,
            width,
            height,
            gop_len,
            qp_i,
            qp_p,
            cabac,
            level: chosen_level,
            sps_nal,
            pps_nal,
            dpb_is_array,
            vram_bytes,
            readback_ram_bytes,
            vp_queue,
            ve_queue,
            rb_queue,
            vp_fence,
            ve_fence,
            rb_fence,
            vp_fv: 0,
            ve_fv: 0,
            rb_fv: 0,
            rb_event,
            vp,
            encoder,
            enc_heap,
            deblock_mode,
            vp_allocs,
            vp_list,
            ve_allocs,
            ve_list,
            rb_allocs,
            rb_list,
            rgba_inputs,
            nv12_inputs,
            bitstream_gpu,
            bitstream_rb,
            hw_meta_gpu,
            resolved_meta_gpu,
            resolved_meta_rb,
            dpb,
            gop_pos: 0,
            idr_counter: 0,
            cur_dpb_idx: 0,
            prev_dpb_idx: 1,
            first_frame: true,
        })
    }

    /// Submits async GPU pipeline: `wait_src_fence` -> VideoProcess (RGBA->NV12) -> VideoEncode (H.264) -> Copy (Readback).
    /// Non-blocking on CPU! Returns a handle that can be finalized with `collect_encoded`.
    pub fn submit_slot(
        &mut self,
        slot: usize,
        wait_src_fence: Option<(&ID3D12Fence, u64)>,
        frame: u64,
        wf_cur: u64,
        qpc_raw: u64,
        t_sec: f64,
        t_anc: f64,
        dt_ms: f64,
    ) -> Result<EncodedSlotPending, String> {
        let is_idr = self.first_frame || self.gop_pos >= self.gop_len;
        if is_idr {
            self.gop_pos = 0;
            if !self.first_frame {
                self.idr_counter = self.idr_counter.wrapping_add(1);
            }
            self.first_frame = false;
        }
        let gop_pos = self.gop_pos;
        let cur_dpb = self.cur_dpb_idx;
        let prev_dpb = self.prev_dpb_idx;

        unsafe {
            // --- Stage 1: VIDEO_PROCESS (RGBA8 -> NV12) ---
            if let Some((f, fv)) = wait_src_fence {
                if fv > 0 {
                    self.vp_queue
                        .Wait(f, fv)
                        .map_err(|e| format!("vp_queue.Wait: {e}"))?;
                }
            }
            self.vp_allocs[slot]
                .Reset()
                .map_err(|e| format!("vp_alloc.Reset: {e}"))?;
            self.vp_list
                .Reset(&self.vp_allocs[slot])
                .map_err(|e| format!("vp_list.Reset: {e}"))?;

            let b_in = [
                make_transition_barrier(
                    &self.rgba_inputs[slot],
                    D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    D3D12_RESOURCE_STATE_COMMON,
                    D3D12_RESOURCE_STATE_VIDEO_PROCESS_READ,
                ),
                make_transition_barrier(
                    &self.nv12_inputs[slot],
                    D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    D3D12_RESOURCE_STATE_COMMON,
                    D3D12_RESOURCE_STATE_VIDEO_PROCESS_WRITE,
                ),
            ];
            self.vp_list.ResourceBarrier(&b_in);
            for b in b_in {
                drop_barrier(b);
            }

            let src_rect = RECT {
                left: 0,
                top: 0,
                right: self.src_width as i32,
                bottom: self.src_height as i32,
            };
            let dst_rect = RECT {
                left: 0,
                top: 0,
                right: self.width as i32,
                bottom: self.height as i32,
            };
            let mut vp_in_arg = D3D12_VIDEO_PROCESS_INPUT_STREAM_ARGUMENTS {
                InputStream: [
                    D3D12_VIDEO_PROCESS_INPUT_STREAM {
                        pTexture2D: ManuallyDrop::new(Some(self.rgba_inputs[slot].clone())),
                        Subresource: 0,
                        ReferenceSet: D3D12_VIDEO_PROCESS_REFERENCE_SET::default(),
                    },
                    D3D12_VIDEO_PROCESS_INPUT_STREAM {
                        pTexture2D: ManuallyDrop::new(None),
                        Subresource: 0,
                        ReferenceSet: D3D12_VIDEO_PROCESS_REFERENCE_SET::default(),
                    },
                ],
                Transform: D3D12_VIDEO_PROCESS_TRANSFORM {
                    SourceRectangle: src_rect,
                    DestinationRectangle: dst_rect,
                    Orientation: D3D12_VIDEO_PROCESS_ORIENTATION_DEFAULT,
                },
                Flags: D3D12_VIDEO_PROCESS_INPUT_STREAM_FLAG_NONE,
                RateInfo: D3D12_VIDEO_PROCESS_INPUT_STREAM_RATE::default(),
                FilterLevels: [0i32; 32],
                AlphaBlending: D3D12_VIDEO_PROCESS_ALPHA_BLENDING::default(),
            };
            let mut vp_out_arg = D3D12_VIDEO_PROCESS_OUTPUT_STREAM_ARGUMENTS {
                OutputStream: [
                    D3D12_VIDEO_PROCESS_OUTPUT_STREAM {
                        pTexture2D: ManuallyDrop::new(Some(self.nv12_inputs[slot].clone())),
                        Subresource: 0,
                    },
                    D3D12_VIDEO_PROCESS_OUTPUT_STREAM {
                        pTexture2D: ManuallyDrop::new(None),
                        Subresource: 0,
                    },
                ],
                TargetRectangle: dst_rect,
            };
            self.vp_list
                .ProcessFrames(&self.vp, &vp_out_arg, std::slice::from_ref(&vp_in_arg));
            ManuallyDrop::drop(&mut vp_in_arg.InputStream[0].pTexture2D);
            ManuallyDrop::drop(&mut vp_in_arg.InputStream[1].pTexture2D);
            ManuallyDrop::drop(&mut vp_out_arg.OutputStream[0].pTexture2D);
            ManuallyDrop::drop(&mut vp_out_arg.OutputStream[1].pTexture2D);

            let b_out = [
                make_transition_barrier(
                    &self.rgba_inputs[slot],
                    D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    D3D12_RESOURCE_STATE_VIDEO_PROCESS_READ,
                    D3D12_RESOURCE_STATE_COMMON,
                ),
                make_transition_barrier(
                    &self.nv12_inputs[slot],
                    D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    D3D12_RESOURCE_STATE_VIDEO_PROCESS_WRITE,
                    D3D12_RESOURCE_STATE_COMMON,
                ),
            ];
            self.vp_list.ResourceBarrier(&b_out);
            for b in b_out {
                drop_barrier(b);
            }
            self.vp_list.Close().map_err(|e| format!("vp_list.Close: {e}"))?;
            let vp_cl: ID3D12CommandList = self.vp_list.cast().map_err(|e| format!("vp cast: {e}"))?;
            self.vp_queue.ExecuteCommandLists(&[Some(vp_cl)]);
            self.vp_fv += 1;
            self.vp_queue
                .Signal(&self.vp_fence, self.vp_fv)
                .map_err(|e| format!("vp_queue.Signal: {e}"))?;

            // --- Stage 2: VIDEO_ENCODE (NV12 -> H.264 Main CQP) ---
            self.ve_queue
                .Wait(&self.vp_fence, self.vp_fv)
                .map_err(|e| format!("ve_queue.Wait: {e}"))?;
            self.ve_allocs[slot]
                .Reset()
                .map_err(|e| format!("ve_alloc.Reset: {e}"))?;
            self.ve_list
                .Reset(&self.ve_allocs[slot])
                .map_err(|e| format!("ve_list.Reset: {e}"))?;

            let (cur_dpb_tex, cur_dpb_subres, prev_dpb_tex, prev_dpb_subres) = match &self.dpb {
                DpbStorage::ArrayTex(t) => (t.clone(), cur_dpb as u32, t.clone(), prev_dpb as u32),
                DpbStorage::SeparateTex(arr) => (arr[cur_dpb].clone(), 0u32, arr[prev_dpb].clone(), 0u32),
            };

            let mut pre_ve = Vec::with_capacity(8);
            pre_ve.push(make_transition_barrier(
                &self.nv12_inputs[slot],
                D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                D3D12_RESOURCE_STATE_COMMON,
                D3D12_RESOURCE_STATE_VIDEO_ENCODE_READ,
            ));
            pre_ve.push(make_transition_barrier(
                &self.bitstream_gpu[slot],
                D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                D3D12_RESOURCE_STATE_COMMON,
                D3D12_RESOURCE_STATE_VIDEO_ENCODE_WRITE,
            ));
            pre_ve.push(make_transition_barrier(
                &self.hw_meta_gpu[slot],
                D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                D3D12_RESOURCE_STATE_COMMON,
                D3D12_RESOURCE_STATE_VIDEO_ENCODE_WRITE,
            ));
            // Transition DPB slices/textures from COMMON -> VIDEO_ENCODE_WRITE / READ
            if self.dpb_is_array {
                pre_ve.push(make_transition_barrier(
                    &cur_dpb_tex,
                    cur_dpb as u32,
                    D3D12_RESOURCE_STATE_COMMON,
                    D3D12_RESOURCE_STATE_VIDEO_ENCODE_WRITE,
                ));
                pre_ve.push(make_transition_barrier(
                    &cur_dpb_tex,
                    (cur_dpb + 2) as u32,
                    D3D12_RESOURCE_STATE_COMMON,
                    D3D12_RESOURCE_STATE_VIDEO_ENCODE_WRITE,
                ));
                if !is_idr {
                    pre_ve.push(make_transition_barrier(
                        &prev_dpb_tex,
                        prev_dpb as u32,
                        D3D12_RESOURCE_STATE_COMMON,
                        D3D12_RESOURCE_STATE_VIDEO_ENCODE_READ,
                    ));
                    pre_ve.push(make_transition_barrier(
                        &prev_dpb_tex,
                        (prev_dpb + 2) as u32,
                        D3D12_RESOURCE_STATE_COMMON,
                        D3D12_RESOURCE_STATE_VIDEO_ENCODE_READ,
                    ));
                }
            } else {
                pre_ve.push(make_transition_barrier(
                    &cur_dpb_tex,
                    D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    D3D12_RESOURCE_STATE_COMMON,
                    D3D12_RESOURCE_STATE_VIDEO_ENCODE_WRITE,
                ));
                if !is_idr {
                    pre_ve.push(make_transition_barrier(
                        &prev_dpb_tex,
                        D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                        D3D12_RESOURCE_STATE_COMMON,
                        D3D12_RESOURCE_STATE_VIDEO_ENCODE_READ,
                    ));
                }
            }
            self.ve_list.ResourceBarrier(&pre_ve);
            for b in pre_ve {
                drop_barrier(b);
            }

            let mut h264_gop = D3D12_VIDEO_ENCODER_SEQUENCE_GOP_STRUCTURE_H264 {
                GOPLength: self.gop_len,
                PPicturePeriod: 1,
                pic_order_cnt_type: 0,
                log2_max_frame_num_minus4: 4,
                log2_max_pic_order_cnt_lsb_minus4: 4,
            };
            let rc_cqp = D3D12_VIDEO_ENCODER_RATE_CONTROL_CQP {
                ConstantQP_FullIntracodedFrame: self.qp_i,
                ConstantQP_InterPredictedFrame_PrevRefOnly: self.qp_p,
                ConstantQP_InterPredictedFrame_BiDirectionalRef: self.qp_p,
            };

            let mut list0_idx = [0u32; 1];
            let mut ref_desc = [D3D12_VIDEO_ENCODER_REFERENCE_PICTURE_DESCRIPTOR_H264 {
                ReconstructedPictureResourceIndex: 0,
                IsLongTermReference: false.into(),
                LongTermPictureIdx: 0,
                PictureOrderCountNumber: gop_pos.saturating_sub(1) * 2,
                FrameDecodingOrderNumber: gop_pos.saturating_sub(1),
                TemporalLayerIndex: 0,
            }];
            let mut ref_texs = [Some(prev_dpb_tex.clone())];
            let mut ref_subres = [prev_dpb_subres];

            let mut pic_h264 = D3D12_VIDEO_ENCODER_PICTURE_CONTROL_CODEC_DATA_H264 {
                Flags: D3D12_VIDEO_ENCODER_PICTURE_CONTROL_CODEC_DATA_H264_FLAG_NONE,
                FrameType: if is_idr {
                    D3D12_VIDEO_ENCODER_FRAME_TYPE_H264_IDR_FRAME
                } else {
                    D3D12_VIDEO_ENCODER_FRAME_TYPE_H264_P_FRAME
                },
                pic_parameter_set_id: 0,
                idr_pic_id: self.idr_counter & 0xFFFF,
                PictureOrderCountNumber: gop_pos * 2,
                FrameDecodingOrderNumber: gop_pos,
                TemporalLayerIndex: 0,
                List0ReferenceFramesCount: if is_idr { 0 } else { 1 },
                pList0ReferenceFrames: if is_idr {
                    std::ptr::null_mut()
                } else {
                    list0_idx.as_mut_ptr()
                },
                List1ReferenceFramesCount: 0,
                pList1ReferenceFrames: std::ptr::null_mut(),
                ReferenceFramesReconPictureDescriptorsCount: if is_idr { 0 } else { 1 },
                pReferenceFramesReconPictureDescriptors: if is_idr {
                    std::ptr::null_mut()
                } else {
                    ref_desc.as_mut_ptr()
                },
                adaptive_ref_pic_marking_mode_flag: 0,
                RefPicMarkingOperationsCommandsCount: 0,
                pRefPicMarkingOperationsCommands: std::ptr::null_mut(),
                List0RefPicModificationsCount: 0,
                pList0RefPicModifications: std::ptr::null_mut(),
                List1RefPicModificationsCount: 0,
                pList1RefPicModifications: std::ptr::null_mut(),
                QPMapValuesCount: 0,
                pRateControlQPMap: std::ptr::null_mut(),
            };

            let mut enc_in = D3D12_VIDEO_ENCODER_ENCODEFRAME_INPUT_ARGUMENTS {
                SequenceControlDesc: D3D12_VIDEO_ENCODER_SEQUENCE_CONTROL_DESC {
                    Flags: D3D12_VIDEO_ENCODER_SEQUENCE_CONTROL_FLAG_NONE,
                    IntraRefreshConfig: D3D12_VIDEO_ENCODER_INTRA_REFRESH {
                        Mode: D3D12_VIDEO_ENCODER_INTRA_REFRESH_MODE_NONE,
                        IntraRefreshDuration: 0,
                    },
                    RateControl: D3D12_VIDEO_ENCODER_RATE_CONTROL {
                        Mode: D3D12_VIDEO_ENCODER_RATE_CONTROL_MODE_CQP,
                        Flags: D3D12_VIDEO_ENCODER_RATE_CONTROL_FLAG_NONE,
                        ConfigParams: D3D12_VIDEO_ENCODER_RATE_CONTROL_CONFIGURATION_PARAMS {
                            DataSize: std::mem::size_of::<D3D12_VIDEO_ENCODER_RATE_CONTROL_CQP>()
                                as u32,
                            Anonymous: D3D12_VIDEO_ENCODER_RATE_CONTROL_CONFIGURATION_PARAMS_0 {
                                pConfiguration_CQP: &rc_cqp,
                            },
                        },
                        TargetFrameRate: DXGI_RATIONAL {
                            Numerator: 60,
                            Denominator: 1,
                        },
                    },
                    PictureTargetResolution: D3D12_VIDEO_ENCODER_PICTURE_RESOLUTION_DESC {
                        Width: self.width,
                        Height: self.height,
                    },
                    SelectedLayoutMode:
                        D3D12_VIDEO_ENCODER_FRAME_SUBREGION_LAYOUT_MODE_FULL_FRAME,
                    FrameSubregionsLayoutData:
                        D3D12_VIDEO_ENCODER_PICTURE_CONTROL_SUBREGIONS_LAYOUT_DATA::default(),
                    CodecGopSequence: D3D12_VIDEO_ENCODER_SEQUENCE_GOP_STRUCTURE {
                        DataSize: std::mem::size_of::<
                            D3D12_VIDEO_ENCODER_SEQUENCE_GOP_STRUCTURE_H264,
                        >() as u32,
                        Anonymous: D3D12_VIDEO_ENCODER_SEQUENCE_GOP_STRUCTURE_0 {
                            pH264GroupOfPictures: &mut h264_gop,
                        },
                    },
                },
                PictureControlDesc: D3D12_VIDEO_ENCODER_PICTURE_CONTROL_DESC {
                    IntraRefreshFrameIndex: 0,
                    Flags: D3D12_VIDEO_ENCODER_PICTURE_CONTROL_FLAG_USED_AS_REFERENCE_PICTURE,
                    PictureControlCodecData: D3D12_VIDEO_ENCODER_PICTURE_CONTROL_CODEC_DATA {
                        DataSize: std::mem::size_of::<
                            D3D12_VIDEO_ENCODER_PICTURE_CONTROL_CODEC_DATA_H264,
                        >() as u32,
                        Anonymous: D3D12_VIDEO_ENCODER_PICTURE_CONTROL_CODEC_DATA_0 {
                            pH264PicData: &mut pic_h264,
                        },
                    },
                    ReferenceFrames: D3D12_VIDEO_ENCODE_REFERENCE_FRAMES {
                        NumTexture2Ds: if is_idr { 0 } else { 1 },
                        ppTexture2Ds: if is_idr {
                            std::ptr::null_mut()
                        } else {
                            ref_texs.as_mut_ptr()
                        },
                        pSubresources: if is_idr || !self.dpb_is_array {
                            std::ptr::null_mut()
                        } else {
                            ref_subres.as_mut_ptr()
                        },
                    },
                },
                pInputFrame: ManuallyDrop::new(Some(self.nv12_inputs[slot].clone())),
                InputFrameSubresource: 0,
                CurrentFrameBitstreamMetadataSize: 0,
            };

            let mut enc_out = D3D12_VIDEO_ENCODER_ENCODEFRAME_OUTPUT_ARGUMENTS {
                Bitstream: D3D12_VIDEO_ENCODER_COMPRESSED_BITSTREAM {
                    pBuffer: ManuallyDrop::new(Some(self.bitstream_gpu[slot].clone())),
                    FrameStartOffset: 0,
                },
                ReconstructedPicture: D3D12_VIDEO_ENCODER_RECONSTRUCTED_PICTURE {
                    pReconstructedPicture: ManuallyDrop::new(Some(cur_dpb_tex.clone())),
                    ReconstructedPictureSubresource: cur_dpb_subres,
                },
                EncoderOutputMetadata: D3D12_VIDEO_ENCODER_ENCODE_OPERATION_METADATA_BUFFER {
                    pBuffer: ManuallyDrop::new(Some(self.hw_meta_gpu[slot].clone())),
                    Offset: 0,
                },
            };

            self.ve_list
                .EncodeFrame(&self.encoder, &self.enc_heap, &enc_in, &enc_out);
            ManuallyDrop::drop(&mut enc_in.pInputFrame);
            ManuallyDrop::drop(&mut enc_out.Bitstream.pBuffer);
            ManuallyDrop::drop(&mut enc_out.ReconstructedPicture.pReconstructedPicture);
            ManuallyDrop::drop(&mut enc_out.EncoderOutputMetadata.pBuffer);

            // Resolve HW metadata -> resolved_meta_gpu
            let mid_ve = [
                make_transition_barrier(
                    &self.hw_meta_gpu[slot],
                    D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    D3D12_RESOURCE_STATE_VIDEO_ENCODE_WRITE,
                    D3D12_RESOURCE_STATE_VIDEO_ENCODE_READ,
                ),
                make_transition_barrier(
                    &self.resolved_meta_gpu[slot],
                    D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    D3D12_RESOURCE_STATE_COMMON,
                    D3D12_RESOURCE_STATE_VIDEO_ENCODE_WRITE,
                ),
            ];
            self.ve_list.ResourceBarrier(&mid_ve);
            for b in mid_ve {
                drop_barrier(b);
            }

            let mut res_profile = D3D12_VIDEO_ENCODER_PROFILE_H264_MAIN;
            let mut r_in = D3D12_VIDEO_ENCODER_RESOLVE_METADATA_INPUT_ARGUMENTS {
                EncoderCodec: D3D12_VIDEO_ENCODER_CODEC_H264,
                EncoderProfile: D3D12_VIDEO_ENCODER_PROFILE_DESC {
                    DataSize: std::mem::size_of::<
                        windows::Win32::Media::MediaFoundation::D3D12_VIDEO_ENCODER_PROFILE_H264,
                    >() as u32,
                    Anonymous: D3D12_VIDEO_ENCODER_PROFILE_DESC_0 {
                        pH264Profile: &mut res_profile,
                    },
                },
                EncoderInputFormat: DXGI_FORMAT_NV12,
                EncodedPictureEffectiveResolution: D3D12_VIDEO_ENCODER_PICTURE_RESOLUTION_DESC {
                    Width: self.width,
                    Height: self.height,
                },
                HWLayoutMetadata: D3D12_VIDEO_ENCODER_ENCODE_OPERATION_METADATA_BUFFER {
                    pBuffer: ManuallyDrop::new(Some(self.hw_meta_gpu[slot].clone())),
                    Offset: 0,
                },
            };
            let mut r_out = D3D12_VIDEO_ENCODER_RESOLVE_METADATA_OUTPUT_ARGUMENTS {
                ResolvedLayoutMetadata: D3D12_VIDEO_ENCODER_ENCODE_OPERATION_METADATA_BUFFER {
                    pBuffer: ManuallyDrop::new(Some(self.resolved_meta_gpu[slot].clone())),
                    Offset: 0,
                },
            };
            self.ve_list.ResolveEncoderOutputMetadata(&r_in, &r_out);
            ManuallyDrop::drop(&mut r_in.HWLayoutMetadata.pBuffer);
            ManuallyDrop::drop(&mut r_out.ResolvedLayoutMetadata.pBuffer);

            let mut post_ve = Vec::with_capacity(8);
            post_ve.push(make_transition_barrier(
                &self.nv12_inputs[slot],
                D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                D3D12_RESOURCE_STATE_VIDEO_ENCODE_READ,
                D3D12_RESOURCE_STATE_COMMON,
            ));
            post_ve.push(make_transition_barrier(
                &self.bitstream_gpu[slot],
                D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                D3D12_RESOURCE_STATE_VIDEO_ENCODE_WRITE,
                D3D12_RESOURCE_STATE_COMMON,
            ));
            post_ve.push(make_transition_barrier(
                &self.hw_meta_gpu[slot],
                D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                D3D12_RESOURCE_STATE_VIDEO_ENCODE_READ,
                D3D12_RESOURCE_STATE_COMMON,
            ));
            post_ve.push(make_transition_barrier(
                &self.resolved_meta_gpu[slot],
                D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                D3D12_RESOURCE_STATE_VIDEO_ENCODE_WRITE,
                D3D12_RESOURCE_STATE_COMMON,
            ));
            if self.dpb_is_array {
                post_ve.push(make_transition_barrier(
                    &cur_dpb_tex,
                    cur_dpb as u32,
                    D3D12_RESOURCE_STATE_VIDEO_ENCODE_WRITE,
                    D3D12_RESOURCE_STATE_COMMON,
                ));
                post_ve.push(make_transition_barrier(
                    &cur_dpb_tex,
                    (cur_dpb + 2) as u32,
                    D3D12_RESOURCE_STATE_VIDEO_ENCODE_WRITE,
                    D3D12_RESOURCE_STATE_COMMON,
                ));
                if !is_idr {
                    post_ve.push(make_transition_barrier(
                        &prev_dpb_tex,
                        prev_dpb as u32,
                        D3D12_RESOURCE_STATE_VIDEO_ENCODE_READ,
                        D3D12_RESOURCE_STATE_COMMON,
                    ));
                    post_ve.push(make_transition_barrier(
                        &prev_dpb_tex,
                        (prev_dpb + 2) as u32,
                        D3D12_RESOURCE_STATE_VIDEO_ENCODE_READ,
                        D3D12_RESOURCE_STATE_COMMON,
                    ));
                }
            } else {
                post_ve.push(make_transition_barrier(
                    &cur_dpb_tex,
                    D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    D3D12_RESOURCE_STATE_VIDEO_ENCODE_WRITE,
                    D3D12_RESOURCE_STATE_COMMON,
                ));
                if !is_idr {
                    post_ve.push(make_transition_barrier(
                        &prev_dpb_tex,
                        D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                        D3D12_RESOURCE_STATE_VIDEO_ENCODE_READ,
                        D3D12_RESOURCE_STATE_COMMON,
                    ));
                }
            }
            self.ve_list.ResourceBarrier(&post_ve);
            for b in post_ve {
                drop_barrier(b);
            }
            self.ve_list.Close().map_err(|e| format!("ve_list.Close: {e}"))?;
            let ve_cl: ID3D12CommandList = self.ve_list.cast().map_err(|e| format!("ve cast: {e}"))?;
            self.ve_queue.ExecuteCommandLists(&[Some(ve_cl)]);
            self.ve_fv += 1;
            self.ve_queue
                .Signal(&self.ve_fence, self.ve_fv)
                .map_err(|e| format!("ve_queue.Signal: {e}"))?;

            // --- Stage 3: Async COPY queue (resolved_meta + compressed bitstream -> READBACK) ---
            self.rb_queue
                .Wait(&self.ve_fence, self.ve_fv)
                .map_err(|e| format!("rb_queue.Wait: {e}"))?;
            self.rb_allocs[slot]
                .Reset()
                .map_err(|e| format!("rb_alloc.Reset: {e}"))?;
            self.rb_list
                .Reset(&self.rb_allocs[slot], None)
                .map_err(|e| format!("rb_list.Reset: {e}"))?;
            self.rb_list.CopyBufferRegion(
                &self.resolved_meta_rb[slot],
                0,
                &self.resolved_meta_gpu[slot],
                0,
                RESOLVED_META_BUF_BYTES,
            );
            self.rb_list.CopyBufferRegion(
                &self.bitstream_rb[slot],
                0,
                &self.bitstream_gpu[slot],
                0,
                BITSTREAM_BUF_BYTES,
            );
            self.rb_list.Close().map_err(|e| format!("rb_list.Close: {e}"))?;
            let rb_cl: ID3D12CommandList = self.rb_list.cast().map_err(|e| format!("rb cast: {e}"))?;
            self.rb_queue.ExecuteCommandLists(&[Some(rb_cl)]);
            self.rb_fv += 1;
            self.rb_queue
                .Signal(&self.rb_fence, self.rb_fv)
                .map_err(|e| format!("rb_queue.Signal: {e}"))?;
        }

        // Advance GOP / ping-pong DPB
        self.gop_pos += 1;
        std::mem::swap(&mut self.cur_dpb_idx, &mut self.prev_dpb_idx);

        Ok(EncodedSlotPending {
            slot,
            rb_fv: self.rb_fv,
            frame,
            wf_cur,
            qpc_raw,
            t_sec,
            t_anc,
            dt_ms,
            is_idr,
        })
    }

    /// Waits for `pending.rb_fv` on `rb_fence` and extracts the compressed H.264 Annex-B slice bytes.
    pub fn collect_encoded(&self, pending: &EncodedSlotPending) -> Result<EncodedVideoPacket, String> {
        unsafe {
            if self.rb_fence.GetCompletedValue() < pending.rb_fv {
                self.rb_fence
                    .SetEventOnCompletion(pending.rb_fv, self.rb_event)
                    .map_err(|e| format!("SetEventOnCompletion: {e}"))?;
                WaitForSingleObject(self.rb_event.0, 5000);
            }
            if self.rb_fence.GetCompletedValue() < pending.rb_fv {
                return Err(format!("rb_fence timeout waiting for {}", pending.rb_fv));
            }

            let mut mptr: *mut c_void = std::ptr::null_mut();
            self.resolved_meta_rb[pending.slot]
                .Map(0, None, Some(&mut mptr))
                .map_err(|e| format!("resolved_meta_rb.Map: {e}"))?;
            let meta = *(mptr as *const D3D12_VIDEO_ENCODER_OUTPUT_METADATA);
            let sub_count = (meta.WrittenSubregionsCount as usize).min(64);
            let sub_ptr = (mptr as *const u8)
                .add(std::mem::size_of::<D3D12_VIDEO_ENCODER_OUTPUT_METADATA>())
                as *const D3D12_VIDEO_ENCODER_FRAME_SUBREGION_METADATA;
            let mut subs = Vec::with_capacity(sub_count);
            for i in 0..sub_count {
                subs.push(*sub_ptr.add(i));
            }
            self.resolved_meta_rb[pending.slot].Unmap(0, None);

            if meta.EncodeErrorFlags != 0 {
                return Err(format!(
                    "D3D12VideoEncoder EncodeErrorFlags={:#x}",
                    meta.EncodeErrorFlags
                ));
            }
            let written = meta.EncodedBitstreamWrittenBytesCount as usize;
            if written == 0 || written as u64 > BITSTREAM_BUF_BYTES {
                return Err(format!("invalid encoded bitstream size: {written}"));
            }

            let mut bptr: *mut c_void = std::ptr::null_mut();
            self.bitstream_rb[pending.slot]
                .Map(0, None, Some(&mut bptr))
                .map_err(|e| format!("bitstream_rb.Map: {e}"))?;
            let mut annexb = Vec::with_capacity(written);
            if subs.is_empty() {
                annexb.extend_from_slice(std::slice::from_raw_parts(bptr as *const u8, written));
            } else {
                let mut cursor = 0usize;
                for s in &subs {
                    let off = cursor + (s.bStartOffset as usize);
                    let sz = s.bSize as usize;
                    if off + sz <= BITSTREAM_BUF_BYTES as usize {
                        annexb.extend_from_slice(std::slice::from_raw_parts(
                            (bptr as *const u8).add(off),
                            sz,
                        ));
                    }
                    cursor = off + sz;
                }
            }
            self.bitstream_rb[pending.slot].Unmap(0, None);

            Ok(EncodedVideoPacket {
                frame: pending.frame,
                wf_cur: pending.wf_cur,
                qpc_raw: pending.qpc_raw,
                t_sec: pending.t_sec,
                t_anc: pending.t_anc,
                dt_ms: pending.dt_ms,
                is_idr: pending.is_idr,
                annexb_vcl: annexb,
            })
        }
    }

    pub fn deblocking_mode_id(&self) -> i32 {
        self.deblock_mode.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn h264_sps_pps_and_split_nals_valid() {
        let sps = build_h264_main_sps(2560, 1440, 52, 4, 0, 4, 1);
        let pps = build_h264_main_pps(true, true);
        assert_eq!(sps[0], 0x67);
        assert_eq!(sps[1], 77); // Main
        assert_eq!(sps[3], 52); // Level 5.2
        assert_eq!(pps[0], 0x68);

        let annexb = [0, 0, 0, 1, 0x65, 0x88, 0x84, 0, 0, 1, 0x41, 0x9A];
        let nals = split_annexb_nals(&annexb);
        assert_eq!(nals.len(), 2);
        assert_eq!(nals[0], &[0x65, 0x88, 0x84]);
        assert_eq!(nals[1], &[0x41, 0x9A]);
    }

    #[test]
    fn compute_scaled_encode_dims_clamps_and_aligns() {
        assert_eq!(compute_scaled_encode_dims(2560, 1440, 720), (1280, 720));
        assert_eq!(compute_scaled_encode_dims(3840, 2160, 720), (1280, 720));
        assert_eq!(compute_scaled_encode_dims(1920, 1080, 720), (1280, 720));
        assert_eq!(compute_scaled_encode_dims(1280, 720, 720), (1280, 720));
        assert_eq!(compute_scaled_encode_dims(2560, 1440, 0), (2560, 1440));
        let (w, h) = compute_scaled_encode_dims(3440, 1440, 720);
        assert_eq!(h, 720);
        assert_eq!(w % 16, 0);
        assert_eq!(w, 1728);
    }
}
