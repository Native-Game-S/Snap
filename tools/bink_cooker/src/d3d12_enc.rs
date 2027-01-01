//! Native Cross-Vendor D3D12 Hardware H.264 Video Encoder (`ID3D12VideoDevice3` + `ID3D12VideoEncoder`)
//! + Direct NV12 Upload + 3-Slot Async Pipeline + Pure-Rust Streaming CFR ISO-BMFF MP4 Muxer.
//!
//! Uses only standard Microsoft DirectX 12 APIs (backported to Windows 10 1909+ via our bundled
//! D3D12 Agility SDK 1.621.0 in `..\d3d12\D3D12Core.dll`): works uniformly across NVIDIA NVENC,
//! AMD VCN, and Intel QSV with zero vendor SDKs, zero Media Foundation MFT registry quirks,
//! and zero GPL dependencies.

use anyhow::{Context, Result, bail};
use std::cell::Cell;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::mem::ManuallyDrop;
use std::path::Path;

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_NV12, DXGI_FORMAT_UNKNOWN, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE,
    IDXGIAdapter1, IDXGIFactory6,
};
use windows::Win32::Media::MediaFoundation::{
    D3D12_FEATURE_DATA_VIDEO_ENCODER_CODEC_CONFIGURATION_SUPPORT,
    D3D12_FEATURE_DATA_VIDEO_ENCODER_RESOLUTION_SUPPORT_LIMITS,
    D3D12_FEATURE_DATA_VIDEO_ENCODER_SUPPORT,
    D3D12_FEATURE_VIDEO_ENCODER_CODEC_CONFIGURATION_SUPPORT,
    D3D12_FEATURE_VIDEO_ENCODER_SUPPORT, D3D12_VIDEO_ENCODE_REFERENCE_FRAMES,
    D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION, D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_0,
    D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_H264,
    D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_H264_DIRECT_MODES_DISABLED,
    D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_H264_FLAG_ENABLE_CABAC_ENCODING,
    D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_H264_FLAG_NONE,
    D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_H264_SLICES_DEBLOCKING_MODE_0_ALL_LUMA_CHROMA_SLICE_BLOCK_EDGES_ALWAYS_FILTERED,
    D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_H264_SLICES_DEBLOCKING_MODE_1_DISABLE_ALL_SLICE_BLOCK_EDGES,
    D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_H264_SLICES_DEBLOCKING_MODE_2_DISABLE_SLICE_BOUNDARIES_BLOCKS,
    D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_H264_SLICES_DEBLOCKING_MODE_FLAG_0_ALL_LUMA_CHROMA_SLICE_BLOCK_EDGES_ALWAYS_FILTERED,
    D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_H264_SLICES_DEBLOCKING_MODE_FLAG_1_DISABLE_ALL_SLICE_BLOCK_EDGES,
    D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_H264_SLICES_DEBLOCKING_MODE_FLAG_2_DISABLE_SLICE_BOUNDARIES_BLOCKS,
    D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_H264_SLICES_DEBLOCKING_MODES,
    D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_SUPPORT,
    D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_SUPPORT_0,
    D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_SUPPORT_H264,
    D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_SUPPORT_H264_FLAG_CABAC_ENCODING_SUPPORT,
    D3D12_VIDEO_ENCODER_CODEC_H264, D3D12_VIDEO_ENCODER_COMPRESSED_BITSTREAM,
    D3D12_VIDEO_ENCODER_DESC, D3D12_VIDEO_ENCODER_ENCODE_OPERATION_METADATA_BUFFER,
    D3D12_VIDEO_ENCODER_ENCODEFRAME_INPUT_ARGUMENTS,
    D3D12_VIDEO_ENCODER_ENCODEFRAME_OUTPUT_ARGUMENTS, D3D12_VIDEO_ENCODER_FLAG_NONE,
    D3D12_VIDEO_ENCODER_FRAME_SUBREGION_LAYOUT_MODE_FULL_FRAME,
    D3D12_VIDEO_ENCODER_FRAME_SUBREGION_METADATA, D3D12_VIDEO_ENCODER_FRAME_TYPE_H264_IDR_FRAME,
    D3D12_VIDEO_ENCODER_FRAME_TYPE_H264_P_FRAME, D3D12_VIDEO_ENCODER_HEAP_DESC,
    D3D12_VIDEO_ENCODER_HEAP_FLAG_NONE, D3D12_VIDEO_ENCODER_INTRA_REFRESH,
    D3D12_VIDEO_ENCODER_INTRA_REFRESH_MODE_NONE, D3D12_VIDEO_ENCODER_LEVEL_SETTING,
    D3D12_VIDEO_ENCODER_LEVEL_SETTING_0, D3D12_VIDEO_ENCODER_LEVELS_H264,
    D3D12_VIDEO_ENCODER_LEVELS_H264_41, D3D12_VIDEO_ENCODER_LEVELS_H264_51,
    D3D12_VIDEO_ENCODER_LEVELS_H264_52,
    D3D12_VIDEO_ENCODER_MOTION_ESTIMATION_PRECISION_MODE_MAXIMUM,
    D3D12_VIDEO_ENCODER_OUTPUT_METADATA, D3D12_VIDEO_ENCODER_PICTURE_CONTROL_CODEC_DATA,
    D3D12_VIDEO_ENCODER_PICTURE_CONTROL_CODEC_DATA_0,
    D3D12_VIDEO_ENCODER_PICTURE_CONTROL_CODEC_DATA_H264,
    D3D12_VIDEO_ENCODER_PICTURE_CONTROL_CODEC_DATA_H264_FLAG_NONE,
    D3D12_VIDEO_ENCODER_PICTURE_CONTROL_DESC,
    D3D12_VIDEO_ENCODER_PICTURE_CONTROL_FLAG_USED_AS_REFERENCE_PICTURE,
    D3D12_VIDEO_ENCODER_PICTURE_CONTROL_SUBREGIONS_LAYOUT_DATA,
    D3D12_VIDEO_ENCODER_PICTURE_RESOLUTION_DESC, D3D12_VIDEO_ENCODER_PROFILE_DESC,
    D3D12_VIDEO_ENCODER_PROFILE_DESC_0, D3D12_VIDEO_ENCODER_PROFILE_H264,
    D3D12_VIDEO_ENCODER_PROFILE_H264_MAIN, D3D12_VIDEO_ENCODER_RATE_CONTROL,
    D3D12_VIDEO_ENCODER_RATE_CONTROL_CONFIGURATION_PARAMS,
    D3D12_VIDEO_ENCODER_RATE_CONTROL_CONFIGURATION_PARAMS_0,
    D3D12_VIDEO_ENCODER_RATE_CONTROL_CQP, D3D12_VIDEO_ENCODER_RATE_CONTROL_FLAG_ENABLE_VBV_SIZES,
    D3D12_VIDEO_ENCODER_RATE_CONTROL_FLAG_NONE, D3D12_VIDEO_ENCODER_RATE_CONTROL_MODE_CQP,
    D3D12_VIDEO_ENCODER_RATE_CONTROL_MODE_VBR, D3D12_VIDEO_ENCODER_RATE_CONTROL_VBR,
    D3D12_VIDEO_ENCODER_RECONSTRUCTED_PICTURE,
    D3D12_VIDEO_ENCODER_REFERENCE_PICTURE_DESCRIPTOR_H264,
    D3D12_VIDEO_ENCODER_RESOLVE_METADATA_INPUT_ARGUMENTS,
    D3D12_VIDEO_ENCODER_RESOLVE_METADATA_OUTPUT_ARGUMENTS,
    D3D12_VIDEO_ENCODER_SEQUENCE_CONTROL_DESC, D3D12_VIDEO_ENCODER_SEQUENCE_CONTROL_FLAG_NONE,
    D3D12_VIDEO_ENCODER_SEQUENCE_GOP_STRUCTURE, D3D12_VIDEO_ENCODER_SEQUENCE_GOP_STRUCTURE_0,
    D3D12_VIDEO_ENCODER_SEQUENCE_GOP_STRUCTURE_H264,
    D3D12_VIDEO_ENCODER_SUPPORT_FLAG_GENERAL_SUPPORT_OK,
    D3D12_VIDEO_ENCODER_SUPPORT_FLAG_RECONSTRUCTED_FRAMES_REQUIRE_TEXTURE_ARRAYS,
    ID3D12VideoDevice3, ID3D12VideoEncodeCommandList2, ID3D12VideoEncoder,
    ID3D12VideoEncoderHeap,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::Interface;

const RING_SLOTS: usize = 3;
const HW_META_BUF_BYTES: u64 = 256 * 1024;
const RESOLVED_META_BUF_BYTES: u64 = 4096;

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

pub fn build_h264_main_sps(
    width: u32,
    height: u32,
    level_idc: u8,
    log2_max_frame_num_minus4: u8,
    pic_order_cnt_type: u8,
    log2_max_pic_order_cnt_lsb_minus4: u8,
    max_num_ref_frames: u32,
    is_alpha: bool,
) -> Vec<u8> {
    let mut bw = H264BitWriter::new();
    bw.write_bits(77, 8); // profile_idc = Main (77)
    bw.write_bits(0x40, 8); // constraint_set1_flag = 1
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

    if !is_alpha {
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
        bw.write_bit(0); // timing_info_present_flag
        bw.write_bit(0); // nal_hrd_parameters_present_flag
        bw.write_bit(0); // vcl_hrd_parameters_present_flag
        bw.write_bit(0); // pic_struct_present_flag
        bw.write_bit(0); // bitstream_restriction_flag
    } else {
        bw.write_bit(0); // vui_parameters_present_flag = 0
    }

    bw.into_nal(0x67)
}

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
    bw.write_se(0); // pic_init_qp_minus26 = 0
    bw.write_se(0); // pic_init_qs_minus26 = 0
    bw.write_se(0); // chroma_qp_index_offset = 0
    bw.write_bit(u32::from(deblocking_control_present));
    bw.write_bit(0); // constrained_intra_pred_flag
    bw.write_bit(0); // redundant_pic_cnt_present_flag
    bw.into_nal(0x68)
}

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

// =============================================================================
// O(1)-RAM Streaming Constant-Frame-Rate ISO-BMFF MP4 Muxer
// =============================================================================

pub struct StreamingCfrMp4Writer {
    bw: BufWriter<File>,
    width: u32,
    height: u32,
    fps_num: u32,
    fps_den: u32,
    is_alpha: bool,
    sps_nal: Vec<u8>,
    pps_nal: Vec<u8>,
    mdat_size_offset: u64,
    mdat_data_offset: u64,
    mdat_payload_len: u64,
    sample_sizes: Vec<u32>,
    sync_samples: Vec<u32>,
}

impl StreamingCfrMp4Writer {
    pub fn create(
        path: &Path,
        width: u32,
        height: u32,
        fps_num: u32,
        fps_den: u32,
        is_alpha: bool,
        sps_nal: Vec<u8>,
        pps_nal: Vec<u8>,
        expected_frames: usize,
    ) -> Result<Self> {
        let mut ftyp_pay = Vec::with_capacity(24);
        ftyp_pay.extend_from_slice(b"isom");
        ftyp_pay.extend_from_slice(&0x0000_0200u32.to_be_bytes());
        ftyp_pay.extend_from_slice(b"isomiso2avc1mp41");
        let mut ftyp = Vec::with_capacity(32);
        push_box(&mut ftyp, b"ftyp", &ftyp_pay);

        let f = File::create(path)
            .with_context(|| format!("create streaming MP4 {}", path.display()))?;
        let mut bw = BufWriter::with_capacity(512 * 1024, f);
        bw.write_all(&ftyp)?;
        let mdat_size_offset = ftyp.len() as u64 + 8;
        let mdat_data_offset = ftyp.len() as u64 + 16;
        // 64-bit largesize mdat header placeholder (patched on finalize)
        bw.write_all(&1u32.to_be_bytes())?;
        bw.write_all(b"mdat")?;
        bw.write_all(&0u64.to_be_bytes())?;

        Ok(Self {
            bw,
            width,
            height,
            fps_num: if fps_num > 0 && fps_den > 0 { fps_num } else { 30 },
            fps_den: if fps_num > 0 && fps_den > 0 { fps_den } else { 1 },
            is_alpha,
            sps_nal,
            pps_nal,
            mdat_size_offset,
            mdat_data_offset,
            mdat_payload_len: 0,
            sample_sizes: Vec::with_capacity(expected_frames.min(32768)),
            sync_samples: Vec::with_capacity((expected_frames / 30).max(16).min(2048)),
        })
    }

    pub fn write_annexb_frame(&mut self, annexb_vcl: &[u8], is_idr: bool) -> Result<()> {
        let nals = split_annexb_nals(annexb_vcl);
        let mut sz = 0u64;
        if nals.is_empty() {
            self.bw.write_all(&(annexb_vcl.len() as u32).to_be_bytes())?;
            self.bw.write_all(annexb_vcl)?;
            sz += 4 + annexb_vcl.len() as u64;
        } else {
            for nal in nals {
                let ntype = nal[0] & 0x1F;
                if ntype == 7 || ntype == 8 {
                    continue;
                }
                self.bw.write_all(&(nal.len() as u32).to_be_bytes())?;
                self.bw.write_all(nal)?;
                sz += 4 + nal.len() as u64;
            }
        }
        let sample_idx_1based = (self.sample_sizes.len() + 1) as u32;
        if is_idr {
            self.sync_samples.push(sample_idx_1based);
        }
        self.sample_sizes.push(sz as u32);
        self.mdat_payload_len += sz;
        Ok(())
    }

    pub fn finalize(mut self) -> Result<u64> {
        if self.sample_sizes.is_empty() {
            bail!("StreamingCfrMp4Writer::finalize called with 0 video frames");
        }
        let n_frames = self.sample_sizes.len() as u64;
        let timescale = self.fps_num;
        let sample_delta = self.fps_den;
        let total_dur = n_frames * (sample_delta as u64);

        // mvhd (v1)
        let mut mvhd_pay = Vec::with_capacity(108);
        mvhd_pay.extend_from_slice(&0u64.to_be_bytes());
        mvhd_pay.extend_from_slice(&0u64.to_be_bytes());
        mvhd_pay.extend_from_slice(&timescale.to_be_bytes());
        mvhd_pay.extend_from_slice(&total_dur.to_be_bytes());
        mvhd_pay.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        mvhd_pay.extend_from_slice(&0x0100u16.to_be_bytes());
        mvhd_pay.extend_from_slice(&[0u8; 10]);
        for &m in &[0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
            mvhd_pay.extend_from_slice(&m.to_be_bytes());
        }
        mvhd_pay.extend_from_slice(&[0u8; 24]);
        mvhd_pay.extend_from_slice(&2u32.to_be_bytes());

        // tkhd (v1, flags=3)
        let mut tkhd_pay = Vec::with_capacity(92);
        tkhd_pay.extend_from_slice(&0u64.to_be_bytes());
        tkhd_pay.extend_from_slice(&0u64.to_be_bytes());
        tkhd_pay.extend_from_slice(&1u32.to_be_bytes());
        tkhd_pay.extend_from_slice(&0u32.to_be_bytes());
        tkhd_pay.extend_from_slice(&total_dur.to_be_bytes());
        tkhd_pay.extend_from_slice(&[0u8; 8]);
        tkhd_pay.extend_from_slice(&0u16.to_be_bytes());
        tkhd_pay.extend_from_slice(&0u16.to_be_bytes());
        tkhd_pay.extend_from_slice(&0u16.to_be_bytes());
        tkhd_pay.extend_from_slice(&0u16.to_be_bytes());
        for &m in &[0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
            tkhd_pay.extend_from_slice(&m.to_be_bytes());
        }
        tkhd_pay.extend_from_slice(&(self.width << 16).to_be_bytes());
        tkhd_pay.extend_from_slice(&(self.height << 16).to_be_bytes());

        // mdhd (v1)
        let mut mdhd_pay = Vec::with_capacity(32);
        mdhd_pay.extend_from_slice(&0u64.to_be_bytes());
        mdhd_pay.extend_from_slice(&0u64.to_be_bytes());
        mdhd_pay.extend_from_slice(&timescale.to_be_bytes());
        mdhd_pay.extend_from_slice(&total_dur.to_be_bytes());
        mdhd_pay.extend_from_slice(&0x55C4u16.to_be_bytes());
        mdhd_pay.extend_from_slice(&0u16.to_be_bytes());

        // hdlr
        let mut hdlr_pay = Vec::with_capacity(40);
        hdlr_pay.extend_from_slice(&0u32.to_be_bytes());
        hdlr_pay.extend_from_slice(b"vide");
        hdlr_pay.extend_from_slice(&[0u8; 12]);
        hdlr_pay.extend_from_slice(b"snap Video\0");

        let vmhd_pay = [0u8; 8];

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
        let mut avcc_pay = Vec::with_capacity(16 + self.sps_nal.len() + self.pps_nal.len());
        avcc_pay.push(1);
        avcc_pay.push(*self.sps_nal.get(1).unwrap_or(&77));
        avcc_pay.push(*self.sps_nal.get(2).unwrap_or(&0x40));
        avcc_pay.push(*self.sps_nal.get(3).unwrap_or(&51));
        avcc_pay.push(0xFF); // 4-byte NAL lengths
        avcc_pay.push(0xE1); // 1 SPS
        avcc_pay.extend_from_slice(&(self.sps_nal.len() as u16).to_be_bytes());
        avcc_pay.extend_from_slice(&self.sps_nal);
        avcc_pay.push(1); // 1 PPS
        avcc_pay.extend_from_slice(&(self.pps_nal.len() as u16).to_be_bytes());
        avcc_pay.extend_from_slice(&self.pps_nal);
        let mut avcc_box = Vec::new();
        push_box(&mut avcc_box, b"avcC", &avcc_pay);

        let mut colr_box = Vec::new();
        if !self.is_alpha {
            let mut colr_pay = Vec::with_capacity(12);
            colr_pay.extend_from_slice(b"nclx");
            colr_pay.extend_from_slice(&1u16.to_be_bytes()); // BT.709 primaries
            colr_pay.extend_from_slice(&1u16.to_be_bytes()); // BT.709 transfer
            colr_pay.extend_from_slice(&1u16.to_be_bytes()); // BT.709 matrix
            colr_pay.push(0x00); // studio range
            push_box(&mut colr_box, b"colr", &colr_pay);
        }

        let mut avc1_pay = Vec::with_capacity(96 + avcc_box.len() + colr_box.len());
        avc1_pay.extend_from_slice(&[0u8; 6]);
        avc1_pay.extend_from_slice(&1u16.to_be_bytes());
        avc1_pay.extend_from_slice(&[0u8; 16]);
        avc1_pay.extend_from_slice(&(self.width as u16).to_be_bytes());
        avc1_pay.extend_from_slice(&(self.height as u16).to_be_bytes());
        avc1_pay.extend_from_slice(&0x0048_0000u32.to_be_bytes());
        avc1_pay.extend_from_slice(&0x0048_0000u32.to_be_bytes());
        avc1_pay.extend_from_slice(&0u32.to_be_bytes());
        avc1_pay.extend_from_slice(&1u16.to_be_bytes());
        avc1_pay.extend_from_slice(&[0u8; 32]);
        avc1_pay.extend_from_slice(&0x0018u16.to_be_bytes());
        avc1_pay.extend_from_slice(&0xFFFFu16.to_be_bytes());
        avc1_pay.extend_from_slice(&avcc_box);
        if !colr_box.is_empty() {
            avc1_pay.extend_from_slice(&colr_box);
        }
        let mut avc1_box = Vec::new();
        push_box(&mut avc1_box, b"avc1", &avc1_pay);

        let mut stsd_pay = Vec::new();
        stsd_pay.extend_from_slice(&1u32.to_be_bytes());
        stsd_pay.extend_from_slice(&avc1_box);
        let mut stsd_box = Vec::new();
        push_full_box(&mut stsd_box, b"stsd", 0, 0, &stsd_pay);

        // Single-run CFR stts
        let mut stts_pay = Vec::with_capacity(12);
        stts_pay.extend_from_slice(&1u32.to_be_bytes());
        stts_pay.extend_from_slice(&(self.sample_sizes.len() as u32).to_be_bytes());
        stts_pay.extend_from_slice(&sample_delta.to_be_bytes());
        let mut stts_box = Vec::new();
        push_full_box(&mut stts_box, b"stts", 0, 0, &stts_pay);

        let mut stss_box = Vec::new();
        if !self.sync_samples.is_empty() {
            let mut stss_pay = Vec::with_capacity(4 + self.sync_samples.len() * 4);
            stss_pay.extend_from_slice(&(self.sync_samples.len() as u32).to_be_bytes());
            for s in &self.sync_samples {
                stss_pay.extend_from_slice(&s.to_be_bytes());
            }
            push_full_box(&mut stss_box, b"stss", 0, 0, &stss_pay);
        }

        let mut stsc_pay = Vec::with_capacity(16);
        stsc_pay.extend_from_slice(&1u32.to_be_bytes());
        stsc_pay.extend_from_slice(&1u32.to_be_bytes());
        stsc_pay.extend_from_slice(&(self.sample_sizes.len() as u32).to_be_bytes());
        stsc_pay.extend_from_slice(&1u32.to_be_bytes());
        let mut stsc_box = Vec::new();
        push_full_box(&mut stsc_box, b"stsc", 0, 0, &stsc_pay);

        let mut stsz_pay = Vec::with_capacity(8 + self.sample_sizes.len() * 4);
        stsz_pay.extend_from_slice(&0u32.to_be_bytes());
        stsz_pay.extend_from_slice(&(self.sample_sizes.len() as u32).to_be_bytes());
        for sz in &self.sample_sizes {
            stsz_pay.extend_from_slice(&sz.to_be_bytes());
        }
        let mut stsz_box = Vec::new();
        push_full_box(&mut stsz_box, b"stsz", 0, 0, &stsz_pay);

        let mut co64_pay = Vec::with_capacity(12);
        co64_pay.extend_from_slice(&1u32.to_be_bytes());
        co64_pay.extend_from_slice(&self.mdat_data_offset.to_be_bytes());
        let mut co64_box = Vec::new();
        push_full_box(&mut co64_box, b"co64", 0, 0, &co64_pay);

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

        self.bw.write_all(&moov_box)?;
        self.bw.flush()?;
        let mut file = self
            .bw
            .into_inner()
            .map_err(|e| anyhow::anyhow!("BufWriter::into_inner: {}", e.error()))?;
        let mdat_total_len: u64 = 16 + self.mdat_payload_len;
        file.seek(SeekFrom::Start(self.mdat_size_offset))?;
        file.write_all(&mdat_total_len.to_be_bytes())?;
        file.flush()?;
        Ok(self.mdat_data_offset + self.mdat_payload_len + moov_box.len() as u64)
    }
}

// =============================================================================
// Reusable D3D12 Hardware Video Encode Device & Queues (1 per worker process)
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
) -> Result<ID3D12Resource> {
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
            .map_err(|e| anyhow::anyhow!("CreateCommittedResource(buf {bytes}B): {e:?}"))?;
    }
    out.context("CreateCommittedResource(buf) returned null")
}

fn create_committed_tex2d(
    dev: &ID3D12Device,
    w: u32,
    h: u32,
    array_size: u16,
    fmt: DXGI_FORMAT,
    flags: D3D12_RESOURCE_FLAGS,
    init_state: D3D12_RESOURCE_STATES,
) -> Result<ID3D12Resource> {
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
            .map_err(|e| {
                anyhow::anyhow!(
                    "CreateCommittedResource(tex {w}x{h}x{array_size} fmt={}): {e:?}",
                    fmt.0
                )
            })?;
    }
    out.context("CreateCommittedResource(tex) returned null")
}

fn query_loaded_d3d12_core_path() -> String {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleW(lp_module_name: *const u16) -> *mut c_void;
        fn GetModuleFileNameW(h_module: *mut c_void, lp_filename: *mut u16, n_size: u32) -> u32;
    }
    unsafe {
        let name: Vec<u16> = "D3D12Core.dll\0".encode_utf16().collect();
        let hmod = GetModuleHandleW(name.as_ptr());
        if hmod.is_null() {
            return "<not loaded>".into();
        }
        let mut buf = [0u16; 1024];
        let n = GetModuleFileNameW(hmod, buf.as_mut_ptr(), buf.len() as u32) as usize;
        if n == 0 {
            "<unknown>".into()
        } else {
            String::from_utf16_lossy(&buf[..n.min(buf.len())])
        }
    }
}

pub struct D3d12EncodeDevice {
    pub adapter_name: String,
    pub vendor_id: u32,
    pub d3d12_core_path: String,
    pub device: ID3D12Device,
    pub vdev: ID3D12VideoDevice3,
    pub info_queue: Option<ID3D12InfoQueue>,
    pub up_queue: ID3D12CommandQueue,
    pub ve_queue: ID3D12CommandQueue,
    pub rb_queue: ID3D12CommandQueue,
    pub up_fence: ID3D12Fence,
    pub ve_fence: ID3D12Fence,
    pub rb_fence: ID3D12Fence,
    pub up_fv: Cell<u64>,
    pub ve_fv: Cell<u64>,
    pub rb_fv: Cell<u64>,
    pub wait_event: HANDLE,
    pub cabac: bool,
    pub deblock_mode: D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_H264_SLICES_DEBLOCKING_MODES,
}

impl Drop for D3d12EncodeDevice {
    fn drop(&mut self) {
        self.wait_all_idle();
        if !self.wait_event.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.wait_event);
            }
            self.wait_event = HANDLE(std::ptr::null_mut());
        }
    }
}

impl D3d12EncodeDevice {
    pub fn create(d3d12_debug: bool) -> Result<Self> {
        unsafe {
            if d3d12_debug {
                let mut dbg: Option<ID3D12Debug> = None;
                if D3D12GetDebugInterface(&mut dbg).is_ok() {
                    if let Some(d) = dbg {
                        d.EnableDebugLayer();
                    }
                }
            }

            let factory: IDXGIFactory6 = CreateDXGIFactory1()
                .map_err(|e| anyhow::anyhow!("CreateDXGIFactory1: {e:?}"))?;

            let mut chosen: Option<(IDXGIAdapter1, String, u32)> = None;
            for idx in 0..16u32 {
                let Ok(ad): Result<IDXGIAdapter1, _> = factory
                    .EnumAdapterByGpuPreference(idx, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE)
                else {
                    break;
                };
                let Ok(desc) = ad.GetDesc1() else {
                    continue;
                };
                if (desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) != 0 {
                    continue;
                }
                let end = desc
                    .Description
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(desc.Description.len());
                let name = String::from_utf16_lossy(&desc.Description[..end]);
                chosen = Some((ad, name, desc.VendorId));
                break;
            }
            let (adapter, adapter_name, vendor_id) =
                chosen.context("no hardware DXGI adapter found for D3D12 Video Encode")?;

            let mut dev_opt: Option<ID3D12Device> = None;
            D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut dev_opt)
                .map_err(|e| anyhow::anyhow!("D3D12CreateDevice({adapter_name}): {e:?}"))?;
            let device = dev_opt.context("D3D12CreateDevice returned null")?;
            let d3d12_core_path = query_loaded_d3d12_core_path();

            let info_queue = if d3d12_debug {
                let iq = device.cast::<ID3D12InfoQueue>().ok();
                if let Some(ref q) = iq {
                    q.ClearStoredMessages();
                }
                iq
            } else {
                None
            };

            let vdev: ID3D12VideoDevice3 = device
                .cast()
                .map_err(|e| anyhow::anyhow!("ID3D12VideoDevice3 unavailable on {adapter_name}: {e:?}"))?;

            // Probe H.264 Main codec configuration support once
            let mut h264_profile = D3D12_VIDEO_ENCODER_PROFILE_H264_MAIN;
            let mut h264_cfg_sup = D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_SUPPORT_H264::default();
            let mut cfg_feat = D3D12_FEATURE_DATA_VIDEO_ENCODER_CODEC_CONFIGURATION_SUPPORT {
                NodeIndex: 0,
                Codec: D3D12_VIDEO_ENCODER_CODEC_H264,
                Profile: D3D12_VIDEO_ENCODER_PROFILE_DESC {
                    DataSize: std::mem::size_of::<D3D12_VIDEO_ENCODER_PROFILE_H264>() as u32,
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
            vdev.CheckFeatureSupport(
                D3D12_FEATURE_VIDEO_ENCODER_CODEC_CONFIGURATION_SUPPORT,
                (&mut cfg_feat
                    as *mut D3D12_FEATURE_DATA_VIDEO_ENCODER_CODEC_CONFIGURATION_SUPPORT)
                    .cast(),
                std::mem::size_of::<D3D12_FEATURE_DATA_VIDEO_ENCODER_CODEC_CONFIGURATION_SUPPORT>()
                    as u32,
            )
            .map_err(|e| anyhow::anyhow!("CheckFeatureSupport(H264_CODEC_CONFIG): {e:?}"))?;
            if !cfg_feat.IsSupported.as_bool() {
                bail!("D3D12 H.264 Main profile not supported on {adapter_name}");
            }

            let cabac = (h264_cfg_sup.SupportFlags.0
                & D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_SUPPORT_H264_FLAG_CABAC_ENCODING_SUPPORT
                    .0)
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

            let mk_q = |ty: D3D12_COMMAND_LIST_TYPE| -> Result<ID3D12CommandQueue> {
                let qd = D3D12_COMMAND_QUEUE_DESC {
                    Type: ty,
                    Priority: D3D12_COMMAND_QUEUE_PRIORITY_NORMAL.0,
                    Flags: D3D12_COMMAND_QUEUE_FLAG_NONE,
                    NodeMask: 0,
                };
                device
                    .CreateCommandQueue(&qd)
                    .map_err(|e| anyhow::anyhow!("CreateCommandQueue(ty={}): {e:?}", ty.0))
            };
            let up_queue = mk_q(D3D12_COMMAND_LIST_TYPE_COPY)?;
            let ve_queue = mk_q(D3D12_COMMAND_LIST_TYPE_VIDEO_ENCODE)?;
            let rb_queue = mk_q(D3D12_COMMAND_LIST_TYPE_COPY)?;

            let mk_f = || -> Result<ID3D12Fence> {
                device
                    .CreateFence(0, D3D12_FENCE_FLAG_NONE)
                    .map_err(|e| anyhow::anyhow!("CreateFence: {e:?}"))
            };
            let up_fence = mk_f()?;
            let ve_fence = mk_f()?;
            let rb_fence = mk_f()?;
            let wait_event = CreateEventW(None, false, false, None)
                .map_err(|e| anyhow::anyhow!("CreateEventW: {e:?}"))?;

            Ok(Self {
                adapter_name,
                vendor_id,
                d3d12_core_path,
                device,
                vdev,
                info_queue,
                up_queue,
                ve_queue,
                rb_queue,
                up_fence,
                ve_fence,
                rb_fence,
                up_fv: Cell::new(0),
                ve_fv: Cell::new(0),
                rb_fv: Cell::new(0),
                wait_event,
                cabac,
                deblock_mode,
            })
        }
    }

    pub fn short_label(&self) -> String {
        let tag = match self.vendor_id {
            0x10de => "D3D12_NVENC",
            0x1002 => "D3D12_VCN",
            0x8086 => "D3D12_QSV",
            _ => "D3D12_HW",
        };
        tag.to_string()
    }

    fn wait_fence(&self, fence: &ID3D12Fence, value: u64) -> Result<()> {
        if value == 0 {
            return Ok(());
        }
        unsafe {
            if fence.GetCompletedValue() < value {
                fence
                    .SetEventOnCompletion(value, self.wait_event)
                    .map_err(|e| anyhow::anyhow!("SetEventOnCompletion({value}): {e:?}"))?;
                WaitForSingleObject(self.wait_event, 15_000);
                if fence.GetCompletedValue() < value {
                    bail!("D3D12 video encode fence timeout waiting for {value}");
                }
            }
        }
        Ok(())
    }

    pub fn wait_all_idle(&self) {
        let _ = self.wait_fence(&self.up_fence, self.up_fv.get());
        let _ = self.wait_fence(&self.ve_fence, self.ve_fv.get());
        let _ = self.wait_fence(&self.rb_fence, self.rb_fv.get());
    }

    pub fn drain_debug_messages(&self) -> (u64, u64) {
        let Some(ref iq) = self.info_queue else {
            return (0, 0);
        };
        unsafe {
            let n = iq.GetNumStoredMessages();
            let mut errs = 0u64;
            for i in 0..n {
                let mut sz = 0usize;
                if iq.GetMessage(i, None, &mut sz).is_ok() && sz > 0 {
                    let mut buf = vec![0u8; sz];
                    let msg_ptr = buf.as_mut_ptr() as *mut D3D12_MESSAGE;
                    if iq.GetMessage(i, Some(msg_ptr), &mut sz).is_ok() {
                        let msg = &*msg_ptr;
                        if msg.Severity == D3D12_MESSAGE_SEVERITY_CORRUPTION
                            || msg.Severity == D3D12_MESSAGE_SEVERITY_ERROR
                        {
                            errs += 1;
                            let desc = if !msg.pDescription.is_null() && msg.DescriptionByteLength > 0 {
                                std::slice::from_raw_parts(
                                    msg.pDescription as *const u8,
                                    msg.DescriptionByteLength.saturating_sub(1),
                                )
                            } else {
                                &[]
                            };
                            eprintln!(
                                "[D3D12_VIDEO_DEBUG] sev={} id={} {}",
                                msg.Severity.0,
                                msg.ID.0,
                                String::from_utf8_lossy(desc)
                            );
                        }
                    }
                }
            }
            iq.ClearStoredMessages();
            (n, errs)
        }
    }
}

#[derive(Clone, Copy)]
enum RateControlChoice {
    Vbr {
        avg_bps: u64,
        peak_bps: u64,
        use_vbv: bool,
    },
    Cqp {
        qp_i: u32,
        qp_p: u32,
    },
}

enum DpbStorage {
    ArrayTex(ID3D12Resource),
    SeparateTex([ID3D12Resource; 2]),
}

struct PendingSlot {
    slot: usize,
    rb_fv: u64,
    is_idr: bool,
}

/// Per-clip D3D12 NV12 -> H.264 Main hardware encoder streaming directly to an MP4 file.
pub struct D3d12Nv12ClipEncoder<'a> {
    dev: &'a D3d12EncodeDevice,
    enc_w: u32,
    enc_h: u32,
    fps_num: u32,
    fps_den: u32,
    gop_len: u32,
    rc: RateControlChoice,
    dpb_is_array: bool,
    bitstream_buf_bytes: u64,

    encoder: ID3D12VideoEncoder,
    enc_heap: ID3D12VideoEncoderHeap,
    up_allocs: [ID3D12CommandAllocator; RING_SLOTS],
    up_list: ID3D12GraphicsCommandList,
    ve_allocs: [ID3D12CommandAllocator; RING_SLOTS],
    ve_list: ID3D12VideoEncodeCommandList2,
    rb_allocs: [ID3D12CommandAllocator; RING_SLOTS],
    rb_list: ID3D12GraphicsCommandList,

    fp_y: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    fp_uv: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    upload_bufs: [ID3D12Resource; RING_SLOTS],
    upload_ptrs: [*mut u8; RING_SLOTS],
    nv12_inputs: [ID3D12Resource; RING_SLOTS],
    bitstream_gpu: [ID3D12Resource; RING_SLOTS],
    bitstream_rb: [ID3D12Resource; RING_SLOTS],
    hw_meta_gpu: [ID3D12Resource; RING_SLOTS],
    resolved_meta_gpu: [ID3D12Resource; RING_SLOTS],
    resolved_meta_rb: [ID3D12Resource; RING_SLOTS],
    dpb: DpbStorage,

    mp4: Option<StreamingCfrMp4Writer>,
    in_flight: VecDeque<PendingSlot>,
    next_slot: usize,
    gop_pos: u32,
    idr_counter: u32,
    cur_dpb_idx: usize,
    prev_dpb_idx: usize,
    first_frame: bool,
    scratch_annexb: Vec<u8>,
}

impl Drop for D3d12Nv12ClipEncoder<'_> {
    fn drop(&mut self) {
        self.dev.wait_all_idle();
        for i in 0..RING_SLOTS {
            if !self.upload_ptrs[i].is_null() {
                unsafe {
                    self.upload_bufs[i].Unmap(0, None);
                }
                self.upload_ptrs[i] = std::ptr::null_mut();
            }
        }
    }
}

impl<'a> D3d12Nv12ClipEncoder<'a> {
    #[allow(clippy::too_many_arguments)]
    pub fn create(
        dev: &'a D3d12EncodeDevice,
        out_mp4: &Path,
        enc_w: u32,
        enc_h: u32,
        fps_num: u32,
        fps_den: u32,
        avg_bps: u32,
        peak_bps: u32,
        is_alpha: bool,
        expected_frames: usize,
        cqp_override: Option<(u32, u32)>,
    ) -> Result<Self> {
        let fps_n = if fps_num > 0 && fps_den > 0 { fps_num } else { 30 };
        let fps_d = if fps_num > 0 && fps_den > 0 { fps_den } else { 1 };
        let gop_len = ((fps_n as f64 / fps_d as f64) * 2.0)
            .round()
            .clamp(15.0, 120.0) as u32;

        let mut h264_cfg = D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_H264 {
            ConfigurationFlags: if dev.cabac {
                D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_H264_FLAG_ENABLE_CABAC_ENCODING
            } else {
                D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_H264_FLAG_NONE
            },
            DirectModeConfig: D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_H264_DIRECT_MODES_DISABLED,
            DisableDeblockingFilterConfig: dev.deblock_mode,
        };
        let mut h264_gop = D3D12_VIDEO_ENCODER_SEQUENCE_GOP_STRUCTURE_H264 {
            GOPLength: gop_len,
            PPicturePeriod: 1,
            pic_order_cnt_type: 0,
            log2_max_frame_num_minus4: 4,
            log2_max_pic_order_cnt_lsb_minus4: 4,
        };
        let res_desc = D3D12_VIDEO_ENCODER_PICTURE_RESOLUTION_DESC {
            Width: enc_w,
            Height: enc_h,
        };

        // Negotiate rate control: when explicit CQP is requested, prefer CQP first then VBR fallback;
        // otherwise VBR (driver VBV) -> VBR (explicit VBV) -> CQP (20/22).
        let rc_candidates: [RateControlChoice; 3] = if let Some((qp_i, qp_p)) = cqp_override {
            [
                RateControlChoice::Cqp { qp_i, qp_p },
                RateControlChoice::Vbr {
                    avg_bps: avg_bps as u64,
                    peak_bps: (peak_bps as u64).max(avg_bps as u64),
                    use_vbv: false,
                },
                RateControlChoice::Vbr {
                    avg_bps: avg_bps as u64,
                    peak_bps: (peak_bps as u64).max(avg_bps as u64),
                    use_vbv: true,
                },
            ]
        } else {
            [
                RateControlChoice::Vbr {
                    avg_bps: avg_bps as u64,
                    peak_bps: (peak_bps as u64).max(avg_bps as u64),
                    use_vbv: false,
                },
                RateControlChoice::Vbr {
                    avg_bps: avg_bps as u64,
                    peak_bps: (peak_bps as u64).max(avg_bps as u64),
                    use_vbv: true,
                },
                RateControlChoice::Cqp { qp_i: 20, qp_p: 22 },
            ]
        };

        let mut chosen_rc = None;
        let mut chosen_level = if enc_w > 1920 || enc_h > 1088 {
            D3D12_VIDEO_ENCODER_LEVELS_H264_52
        } else {
            D3D12_VIDEO_ENCODER_LEVELS_H264_51
        };
        let mut dpb_is_array = false;
        let mut last_reject = String::new();

        for cand in rc_candidates {
            let rc_vbr;
            let rc_cqp;
            let rate_control = match cand {
                RateControlChoice::Vbr {
                    avg_bps,
                    peak_bps,
                    use_vbv,
                } => {
                    rc_vbr = D3D12_VIDEO_ENCODER_RATE_CONTROL_VBR {
                        InitialQP: 0,
                        MinQP: 0,
                        MaxQP: 0,
                        MaxFrameBitSize: 0,
                        TargetAvgBitRate: avg_bps,
                        PeakBitRate: peak_bps,
                        VBVCapacity: if use_vbv { peak_bps * 2 } else { 0 },
                        InitialVBVFullness: if use_vbv { peak_bps } else { 0 },
                    };
                    D3D12_VIDEO_ENCODER_RATE_CONTROL {
                        Mode: D3D12_VIDEO_ENCODER_RATE_CONTROL_MODE_VBR,
                        Flags: if use_vbv {
                            D3D12_VIDEO_ENCODER_RATE_CONTROL_FLAG_ENABLE_VBV_SIZES
                        } else {
                            D3D12_VIDEO_ENCODER_RATE_CONTROL_FLAG_NONE
                        },
                        ConfigParams: D3D12_VIDEO_ENCODER_RATE_CONTROL_CONFIGURATION_PARAMS {
                            DataSize: std::mem::size_of::<D3D12_VIDEO_ENCODER_RATE_CONTROL_VBR>()
                                as u32,
                            Anonymous: D3D12_VIDEO_ENCODER_RATE_CONTROL_CONFIGURATION_PARAMS_0 {
                                pConfiguration_VBR: &rc_vbr,
                            },
                        },
                        TargetFrameRate: DXGI_RATIONAL {
                            Numerator: fps_n,
                            Denominator: fps_d,
                        },
                    }
                }
                RateControlChoice::Cqp { qp_i, qp_p } => {
                    rc_cqp = D3D12_VIDEO_ENCODER_RATE_CONTROL_CQP {
                        ConstantQP_FullIntracodedFrame: qp_i,
                        ConstantQP_InterPredictedFrame_PrevRefOnly: qp_p,
                        ConstantQP_InterPredictedFrame_BiDirectionalRef: qp_p,
                    };
                    D3D12_VIDEO_ENCODER_RATE_CONTROL {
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
                            Numerator: fps_n,
                            Denominator: fps_d,
                        },
                    }
                }
            };

            let mut res_limits = D3D12_FEATURE_DATA_VIDEO_ENCODER_RESOLUTION_SUPPORT_LIMITS::default();
            let mut suggested_profile = D3D12_VIDEO_ENCODER_PROFILE_H264_MAIN;
            let mut suggested_level = D3D12_VIDEO_ENCODER_LEVELS_H264_41;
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
                    DataSize: std::mem::size_of::<
                        D3D12_VIDEO_ENCODER_SEQUENCE_GOP_STRUCTURE_H264,
                    >() as u32,
                    Anonymous: D3D12_VIDEO_ENCODER_SEQUENCE_GOP_STRUCTURE_0 {
                        pH264GroupOfPictures: &mut h264_gop,
                    },
                },
                RateControl: rate_control,
                IntraRefresh: D3D12_VIDEO_ENCODER_INTRA_REFRESH_MODE_NONE,
                SubregionFrameEncoding: D3D12_VIDEO_ENCODER_FRAME_SUBREGION_LAYOUT_MODE_FULL_FRAME,
                ResolutionsListCount: 1,
                pResolutionList: &res_desc,
                MaxReferenceFramesInDPB: 1,
                ValidationFlags: Default::default(),
                SupportFlags: Default::default(),
                SuggestedProfile: D3D12_VIDEO_ENCODER_PROFILE_DESC {
                    DataSize: std::mem::size_of::<D3D12_VIDEO_ENCODER_PROFILE_H264>() as u32,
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

            let hr = unsafe {
                dev.vdev.CheckFeatureSupport(
                    D3D12_FEATURE_VIDEO_ENCODER_SUPPORT,
                    (&mut enc_sup as *mut D3D12_FEATURE_DATA_VIDEO_ENCODER_SUPPORT).cast(),
                    std::mem::size_of::<D3D12_FEATURE_DATA_VIDEO_ENCODER_SUPPORT>() as u32,
                )
            };
            if hr.is_ok()
                && (enc_sup.SupportFlags.0 & D3D12_VIDEO_ENCODER_SUPPORT_FLAG_GENERAL_SUPPORT_OK.0)
                    != 0
            {
                dpb_is_array = (enc_sup.SupportFlags.0
                    & D3D12_VIDEO_ENCODER_SUPPORT_FLAG_RECONSTRUCTED_FRAMES_REQUIRE_TEXTURE_ARRAYS
                        .0)
                    != 0;
                chosen_level = if suggested_level.0 >= D3D12_VIDEO_ENCODER_LEVELS_H264_41.0 {
                    suggested_level
                } else {
                    D3D12_VIDEO_ENCODER_LEVELS_H264_41
                };
                chosen_rc = Some(cand);
                break;
            }
            last_reject = format!(
                "hr={hr:?} sup={:#x} val={:#x}",
                enc_sup.SupportFlags.0, enc_sup.ValidationFlags.0
            );
        }

        let rc = chosen_rc.ok_or_else(|| {
            anyhow::anyhow!(
                "D3D12VideoEncoder rejected {enc_w}x{enc_h} ({last_reject})"
            )
        })?;

        let mut enc_profile = D3D12_VIDEO_ENCODER_PROFILE_H264_MAIN;
        let enc_desc = D3D12_VIDEO_ENCODER_DESC {
            NodeMask: 0,
            Flags: D3D12_VIDEO_ENCODER_FLAG_NONE,
            EncodeCodec: D3D12_VIDEO_ENCODER_CODEC_H264,
            EncodeProfile: D3D12_VIDEO_ENCODER_PROFILE_DESC {
                DataSize: std::mem::size_of::<D3D12_VIDEO_ENCODER_PROFILE_H264>() as u32,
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
            dev.vdev
                .CreateVideoEncoder(&enc_desc)
                .map_err(|e| anyhow::anyhow!("CreateVideoEncoder({enc_w}x{enc_h}): {e:?}"))?
        };

        let mut heap_profile = D3D12_VIDEO_ENCODER_PROFILE_H264_MAIN;
        let mut heap_level = chosen_level;
        let heap_desc = D3D12_VIDEO_ENCODER_HEAP_DESC {
            NodeMask: 0,
            Flags: D3D12_VIDEO_ENCODER_HEAP_FLAG_NONE,
            EncodeCodec: D3D12_VIDEO_ENCODER_CODEC_H264,
            EncodeProfile: D3D12_VIDEO_ENCODER_PROFILE_DESC {
                DataSize: std::mem::size_of::<D3D12_VIDEO_ENCODER_PROFILE_H264>() as u32,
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
            dev.vdev
                .CreateVideoEncoderHeap(&heap_desc)
                .map_err(|e| anyhow::anyhow!("CreateVideoEncoderHeap({enc_w}x{enc_h}): {e:?}"))?
        };

        let mk_alloc_arr = |ty: D3D12_COMMAND_LIST_TYPE| -> Result<[ID3D12CommandAllocator; RING_SLOTS]> {
            let mut v = Vec::with_capacity(RING_SLOTS);
            for _ in 0..RING_SLOTS {
                let a: ID3D12CommandAllocator = unsafe { dev.device.CreateCommandAllocator(ty) }
                    .map_err(|e| anyhow::anyhow!("CreateCommandAllocator(ty={}): {e:?}", ty.0))?;
                v.push(a);
            }
            v.try_into().map_err(|_| anyhow::anyhow!("alloc array len"))
        };
        let up_allocs = mk_alloc_arr(D3D12_COMMAND_LIST_TYPE_COPY)?;
        let ve_allocs = mk_alloc_arr(D3D12_COMMAND_LIST_TYPE_VIDEO_ENCODE)?;
        let rb_allocs = mk_alloc_arr(D3D12_COMMAND_LIST_TYPE_COPY)?;

        let up_list: ID3D12GraphicsCommandList = unsafe {
            let cl: ID3D12GraphicsCommandList = dev
                .device
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &up_allocs[0], None)
                .map_err(|e| anyhow::anyhow!("CreateCommandList(UP_COPY): {e:?}"))?;
            let _ = cl.Close();
            cl
        };
        let ve_list: ID3D12VideoEncodeCommandList2 = unsafe {
            let cl: ID3D12VideoEncodeCommandList2 = dev
                .device
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_VIDEO_ENCODE, &ve_allocs[0], None)
                .map_err(|e| anyhow::anyhow!("CreateCommandList(VIDEO_ENCODE): {e:?}"))?;
            let _ = cl.Close();
            cl
        };
        let rb_list: ID3D12GraphicsCommandList = unsafe {
            let cl: ID3D12GraphicsCommandList = dev
                .device
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &rb_allocs[0], None)
                .map_err(|e| anyhow::anyhow!("CreateCommandList(RB_COPY): {e:?}"))?;
            let _ = cl.Close();
            cl
        };

        let mk_res_arr =
            |mut f: Box<dyn FnMut() -> Result<ID3D12Resource>>| -> Result<[ID3D12Resource; RING_SLOTS]> {
                let mut v = Vec::with_capacity(RING_SLOTS);
                for _ in 0..RING_SLOTS {
                    v.push(f()?);
                }
                v.try_into().map_err(|_| anyhow::anyhow!("res array len"))
            };

        let nv12_inputs = mk_res_arr(Box::new(|| {
            create_committed_tex2d(
                &dev.device,
                enc_w,
                enc_h,
                1,
                DXGI_FORMAT_NV12,
                D3D12_RESOURCE_FLAG_NONE,
                D3D12_RESOURCE_STATE_COMMON,
            )
        }))?;

        let nv12_desc = unsafe { nv12_inputs[0].GetDesc() };
        let mut footprints = [D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); 2];
        let mut num_rows = [0u32; 2];
        let mut row_sizes = [0u64; 2];
        let mut upload_bytes = 0u64;
        unsafe {
            dev.device.GetCopyableFootprints(
                &nv12_desc,
                0,
                2,
                0,
                Some(footprints.as_mut_ptr()),
                Some(num_rows.as_mut_ptr()),
                Some(row_sizes.as_mut_ptr()),
                Some(&mut upload_bytes),
            );
        }
        let upload_bufs = mk_res_arr(Box::new(|| {
            create_committed_buf(
                &dev.device,
                upload_bytes,
                D3D12_HEAP_TYPE_UPLOAD,
                D3D12_RESOURCE_STATE_GENERIC_READ,
            )
        }))?;
        let mut upload_ptrs = [std::ptr::null_mut::<u8>(); RING_SLOTS];
        for i in 0..RING_SLOTS {
            let mut p: *mut c_void = std::ptr::null_mut();
            unsafe {
                upload_bufs[i]
                    .Map(0, None, Some(&mut p))
                    .map_err(|e| anyhow::anyhow!("upload_buf[{i}].Map: {e:?}"))?;
            }
            upload_ptrs[i] = p as *mut u8;
        }

        let bitstream_buf_bytes: u64 = if (enc_w as u64) * (enc_h as u64) > 1920 * 1088 {
            6 * 1024 * 1024
        } else {
            2 * 1024 * 1024
        };
        let bitstream_gpu = mk_res_arr(Box::new(|| {
            create_committed_buf(
                &dev.device,
                bitstream_buf_bytes,
                D3D12_HEAP_TYPE_DEFAULT,
                D3D12_RESOURCE_STATE_COMMON,
            )
        }))?;
        let bitstream_rb = mk_res_arr(Box::new(|| {
            create_committed_buf(
                &dev.device,
                bitstream_buf_bytes,
                D3D12_HEAP_TYPE_READBACK,
                D3D12_RESOURCE_STATE_COPY_DEST,
            )
        }))?;
        let hw_meta_gpu = mk_res_arr(Box::new(|| {
            create_committed_buf(
                &dev.device,
                HW_META_BUF_BYTES,
                D3D12_HEAP_TYPE_DEFAULT,
                D3D12_RESOURCE_STATE_COMMON,
            )
        }))?;
        let resolved_meta_gpu = mk_res_arr(Box::new(|| {
            create_committed_buf(
                &dev.device,
                RESOLVED_META_BUF_BYTES,
                D3D12_HEAP_TYPE_DEFAULT,
                D3D12_RESOURCE_STATE_COMMON,
            )
        }))?;
        let resolved_meta_rb = mk_res_arr(Box::new(|| {
            create_committed_buf(
                &dev.device,
                RESOLVED_META_BUF_BYTES,
                D3D12_HEAP_TYPE_READBACK,
                D3D12_RESOURCE_STATE_COPY_DEST,
            )
        }))?;

        let dpb_flags = D3D12_RESOURCE_FLAG_VIDEO_ENCODE_REFERENCE_ONLY
            | D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE;
        let dpb = if dpb_is_array {
            DpbStorage::ArrayTex(create_committed_tex2d(
                &dev.device,
                enc_w,
                enc_h,
                2,
                DXGI_FORMAT_NV12,
                dpb_flags,
                D3D12_RESOURCE_STATE_COMMON,
            )?)
        } else {
            let t0 = create_committed_tex2d(
                &dev.device,
                enc_w,
                enc_h,
                1,
                DXGI_FORMAT_NV12,
                dpb_flags,
                D3D12_RESOURCE_STATE_COMMON,
            )?;
            let t1 = create_committed_tex2d(
                &dev.device,
                enc_w,
                enc_h,
                1,
                DXGI_FORMAT_NV12,
                dpb_flags,
                D3D12_RESOURCE_STATE_COMMON,
            )?;
            DpbStorage::SeparateTex([t0, t1])
        };

        let sps_nal = build_h264_main_sps(
            enc_w,
            enc_h,
            h264_level_idc(chosen_level),
            4,
            0,
            4,
            1,
            is_alpha,
        );
        let pps_nal = build_h264_main_pps(dev.cabac, true);
        let mp4 = StreamingCfrMp4Writer::create(
            out_mp4,
            enc_w,
            enc_h,
            fps_n,
            fps_d,
            is_alpha,
            sps_nal,
            pps_nal,
            expected_frames,
        )?;

        Ok(Self {
            dev,
            enc_w,
            enc_h,
            fps_num: fps_n,
            fps_den: fps_d,
            gop_len,
            rc,
            dpb_is_array,
            bitstream_buf_bytes,
            encoder,
            enc_heap,
            up_allocs,
            up_list,
            ve_allocs,
            ve_list,
            rb_allocs,
            rb_list,
            fp_y: footprints[0],
            fp_uv: footprints[1],
            upload_bufs,
            upload_ptrs,
            nv12_inputs,
            bitstream_gpu,
            bitstream_rb,
            hw_meta_gpu,
            resolved_meta_gpu,
            resolved_meta_rb,
            dpb,
            mp4: Some(mp4),
            in_flight: VecDeque::with_capacity(RING_SLOTS),
            next_slot: 0,
            gop_pos: 0,
            idr_counter: 0,
            cur_dpb_idx: 0,
            prev_dpb_idx: 1,
            first_frame: true,
            scratch_annexb: Vec::with_capacity(256 * 1024),
        })
    }

    fn drain_one(&mut self) -> Result<()> {
        let Some(p) = self.in_flight.pop_front() else {
            return Ok(());
        };
        self.dev.wait_fence(&self.dev.rb_fence, p.rb_fv)?;

        unsafe {
            let mut mptr: *mut c_void = std::ptr::null_mut();
            self.resolved_meta_rb[p.slot]
                .Map(0, None, Some(&mut mptr))
                .map_err(|e| anyhow::anyhow!("resolved_meta_rb.Map: {e:?}"))?;
            let meta = *(mptr as *const D3D12_VIDEO_ENCODER_OUTPUT_METADATA);
            let sub_count = (meta.WrittenSubregionsCount as usize).min(64);
            let sub_ptr = (mptr as *const u8)
                .add(std::mem::size_of::<D3D12_VIDEO_ENCODER_OUTPUT_METADATA>())
                as *const D3D12_VIDEO_ENCODER_FRAME_SUBREGION_METADATA;
            let mut subs = [D3D12_VIDEO_ENCODER_FRAME_SUBREGION_METADATA::default(); 64];
            for i in 0..sub_count {
                subs[i] = *sub_ptr.add(i);
            }
            self.resolved_meta_rb[p.slot].Unmap(0, None);

            if meta.EncodeErrorFlags != 0 {
                bail!(
                    "D3D12VideoEncoder EncodeErrorFlags={:#x}",
                    meta.EncodeErrorFlags
                );
            }
            let written = meta.EncodedBitstreamWrittenBytesCount as usize;
            if written == 0 || written as u64 > self.bitstream_buf_bytes {
                bail!("invalid encoded bitstream size: {written}");
            }

            let mut bptr: *mut c_void = std::ptr::null_mut();
            self.bitstream_rb[p.slot]
                .Map(0, None, Some(&mut bptr))
                .map_err(|e| anyhow::anyhow!("bitstream_rb.Map: {e:?}"))?;

            self.scratch_annexb.clear();
            if sub_count == 0 {
                self.scratch_annexb
                    .extend_from_slice(std::slice::from_raw_parts(bptr as *const u8, written));
            } else {
                let mut cursor = 0usize;
                for s in &subs[..sub_count] {
                    let off = cursor + (s.bStartOffset as usize);
                    let sz = s.bSize as usize;
                    if off + sz <= self.bitstream_buf_bytes as usize {
                        self.scratch_annexb.extend_from_slice(std::slice::from_raw_parts(
                            (bptr as *const u8).add(off),
                            sz,
                        ));
                    }
                    cursor = off + sz;
                }
            }
            self.bitstream_rb[p.slot].Unmap(0, None);
        }

        if let Some(ref mut mp4) = self.mp4 {
            mp4.write_annexb_frame(&self.scratch_annexb, p.is_idr)?;
        }
        Ok(())
    }

    /// Writes one NV12 frame into the next free upload ring slot via `fill(y_slice, y_stride, uv_slice, uv_stride)`
    /// and asynchronously submits Upload -> VideoEncode -> Readback on dedicated D3D12 hardware queues.
    pub fn encode_frame_with<F>(&mut self, fill: F) -> Result<()>
    where
        F: FnOnce(&mut [u8], usize, &mut [u8], usize),
    {
        if self.in_flight.len() >= RING_SLOTS {
            self.drain_one()?;
        }
        let slot = self.next_slot;
        self.next_slot = (self.next_slot + 1) % RING_SLOTS;

        let y_stride = self.fp_y.Footprint.RowPitch as usize;
        let uv_stride = self.fp_uv.Footprint.RowPitch as usize;
        let y_len = y_stride * (self.enc_h as usize);
        let uv_len = uv_stride * ((self.enc_h / 2) as usize);
        unsafe {
            let base = self.upload_ptrs[slot];
            let y_slice = std::slice::from_raw_parts_mut(base.add(self.fp_y.Offset as usize), y_len);
            let uv_slice =
                std::slice::from_raw_parts_mut(base.add(self.fp_uv.Offset as usize), uv_len);
            fill(y_slice, y_stride, uv_slice, uv_stride);
        }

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
            // --- Stage 1: COPY queue (UPLOAD buffer -> NV12 DEFAULT texture, implicit COMMON promote/decay) ---
            self.up_allocs[slot]
                .Reset()
                .map_err(|e| anyhow::anyhow!("up_alloc.Reset: {e:?}"))?;
            self.up_list
                .Reset(&self.up_allocs[slot], None)
                .map_err(|e| anyhow::anyhow!("up_list.Reset: {e:?}"))?;

            let dst_y = D3D12_TEXTURE_COPY_LOCATION {
                pResource: ManuallyDrop::new(Some(self.nv12_inputs[slot].clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            let src_y = D3D12_TEXTURE_COPY_LOCATION {
                pResource: ManuallyDrop::new(Some(self.upload_bufs[slot].clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: self.fp_y,
                },
            };
            self.up_list.CopyTextureRegion(&dst_y, 0, 0, 0, &src_y, None);
            let mut dst_y = dst_y;
            let mut src_y = src_y;
            ManuallyDrop::drop(&mut dst_y.pResource);
            ManuallyDrop::drop(&mut src_y.pResource);

            let dst_uv = D3D12_TEXTURE_COPY_LOCATION {
                pResource: ManuallyDrop::new(Some(self.nv12_inputs[slot].clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 1 },
            };
            let src_uv = D3D12_TEXTURE_COPY_LOCATION {
                pResource: ManuallyDrop::new(Some(self.upload_bufs[slot].clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: self.fp_uv,
                },
            };
            self.up_list
                .CopyTextureRegion(&dst_uv, 0, 0, 0, &src_uv, None);
            let mut dst_uv = dst_uv;
            let mut src_uv = src_uv;
            ManuallyDrop::drop(&mut dst_uv.pResource);
            ManuallyDrop::drop(&mut src_uv.pResource);

            self.up_list
                .Close()
                .map_err(|e| anyhow::anyhow!("up_list.Close: {e:?}"))?;
            let up_cl: ID3D12CommandList = self.up_list.cast()?;
            self.dev.up_queue.ExecuteCommandLists(&[Some(up_cl)]);
            let up_fv = self.dev.up_fv.get() + 1;
            self.dev.up_fv.set(up_fv);
            self.dev
                .up_queue
                .Signal(&self.dev.up_fence, up_fv)?;

            // --- Stage 2: VIDEO_ENCODE queue (NV12 -> H.264 Main) ---
            self.dev
                .ve_queue
                .Wait(&self.dev.up_fence, up_fv)?;
            self.ve_allocs[slot]
                .Reset()
                .map_err(|e| anyhow::anyhow!("ve_alloc.Reset: {e:?}"))?;
            self.ve_list
                .Reset(&self.ve_allocs[slot])
                .map_err(|e| anyhow::anyhow!("ve_list.Reset: {e:?}"))?;

            let (cur_dpb_tex, cur_dpb_subres, prev_dpb_tex, prev_dpb_subres) = match &self.dpb {
                DpbStorage::ArrayTex(t) => (t.clone(), cur_dpb as u32, t.clone(), prev_dpb as u32),
                DpbStorage::SeparateTex(arr) => {
                    (arr[cur_dpb].clone(), 0u32, arr[prev_dpb].clone(), 0u32)
                }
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
            let rc_vbr;
            let rc_cqp;
            let rate_control = match self.rc {
                RateControlChoice::Vbr {
                    avg_bps,
                    peak_bps,
                    use_vbv,
                } => {
                    rc_vbr = D3D12_VIDEO_ENCODER_RATE_CONTROL_VBR {
                        InitialQP: 0,
                        MinQP: 0,
                        MaxQP: 0,
                        MaxFrameBitSize: 0,
                        TargetAvgBitRate: avg_bps,
                        PeakBitRate: peak_bps,
                        VBVCapacity: if use_vbv { peak_bps * 2 } else { 0 },
                        InitialVBVFullness: if use_vbv { peak_bps } else { 0 },
                    };
                    D3D12_VIDEO_ENCODER_RATE_CONTROL {
                        Mode: D3D12_VIDEO_ENCODER_RATE_CONTROL_MODE_VBR,
                        Flags: if use_vbv {
                            D3D12_VIDEO_ENCODER_RATE_CONTROL_FLAG_ENABLE_VBV_SIZES
                        } else {
                            D3D12_VIDEO_ENCODER_RATE_CONTROL_FLAG_NONE
                        },
                        ConfigParams: D3D12_VIDEO_ENCODER_RATE_CONTROL_CONFIGURATION_PARAMS {
                            DataSize: std::mem::size_of::<D3D12_VIDEO_ENCODER_RATE_CONTROL_VBR>()
                                as u32,
                            Anonymous: D3D12_VIDEO_ENCODER_RATE_CONTROL_CONFIGURATION_PARAMS_0 {
                                pConfiguration_VBR: &rc_vbr,
                            },
                        },
                        TargetFrameRate: DXGI_RATIONAL {
                            Numerator: self.fps_num,
                            Denominator: self.fps_den,
                        },
                    }
                }
                RateControlChoice::Cqp { qp_i, qp_p } => {
                    rc_cqp = D3D12_VIDEO_ENCODER_RATE_CONTROL_CQP {
                        ConstantQP_FullIntracodedFrame: qp_i,
                        ConstantQP_InterPredictedFrame_PrevRefOnly: qp_p,
                        ConstantQP_InterPredictedFrame_BiDirectionalRef: qp_p,
                    };
                    D3D12_VIDEO_ENCODER_RATE_CONTROL {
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
                            Numerator: self.fps_num,
                            Denominator: self.fps_den,
                        },
                    }
                }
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
                    RateControl: rate_control,
                    PictureTargetResolution: D3D12_VIDEO_ENCODER_PICTURE_RESOLUTION_DESC {
                        Width: self.enc_w,
                        Height: self.enc_h,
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
                    DataSize: std::mem::size_of::<D3D12_VIDEO_ENCODER_PROFILE_H264>() as u32,
                    Anonymous: D3D12_VIDEO_ENCODER_PROFILE_DESC_0 {
                        pH264Profile: &mut res_profile,
                    },
                },
                EncoderInputFormat: DXGI_FORMAT_NV12,
                EncodedPictureEffectiveResolution: D3D12_VIDEO_ENCODER_PICTURE_RESOLUTION_DESC {
                    Width: self.enc_w,
                    Height: self.enc_h,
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
            self.ve_list
                .Close()
                .map_err(|e| anyhow::anyhow!("ve_list.Close: {e:?}"))?;
            let ve_cl: ID3D12CommandList = self.ve_list.cast()?;
            self.dev.ve_queue.ExecuteCommandLists(&[Some(ve_cl)]);
            let ve_fv = self.dev.ve_fv.get() + 1;
            self.dev.ve_fv.set(ve_fv);
            self.dev
                .ve_queue
                .Signal(&self.dev.ve_fence, ve_fv)?;

            // --- Stage 3: COPY queue (resolved_meta + bitstream -> READBACK) ---
            self.dev
                .rb_queue
                .Wait(&self.dev.ve_fence, ve_fv)?;
            self.rb_allocs[slot]
                .Reset()
                .map_err(|e| anyhow::anyhow!("rb_alloc.Reset: {e:?}"))?;
            self.rb_list
                .Reset(&self.rb_allocs[slot], None)
                .map_err(|e| anyhow::anyhow!("rb_list.Reset: {e:?}"))?;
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
                self.bitstream_buf_bytes,
            );
            self.rb_list
                .Close()
                .map_err(|e| anyhow::anyhow!("rb_list.Close: {e:?}"))?;
            let rb_cl: ID3D12CommandList = self.rb_list.cast()?;
            self.dev.rb_queue.ExecuteCommandLists(&[Some(rb_cl)]);
            let rb_fv = self.dev.rb_fv.get() + 1;
            self.dev.rb_fv.set(rb_fv);
            self.dev
                .rb_queue
                .Signal(&self.dev.rb_fence, rb_fv)?;
        }

        self.gop_pos += 1;
        std::mem::swap(&mut self.cur_dpb_idx, &mut self.prev_dpb_idx);
        self.in_flight.push_back(PendingSlot {
            slot,
            rb_fv: self.dev.rb_fv.get(),
            is_idr,
        });
        Ok(())
    }

    pub fn finalize(mut self) -> Result<u64> {
        while !self.in_flight.is_empty() {
            self.drain_one()?;
        }
        let mp4 = self.mp4.take().context("MP4 writer missing")?;
        mp4.finalize()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn h264_sps_pps_1080p_and_odd_crop_valid() {
        let sps = build_h264_main_sps(1920, 1080, 51, 4, 0, 4, 1, false);
        let pps = build_h264_main_pps(true, true);
        assert_eq!(sps[0], 0x67);
        assert_eq!(sps[1], 77);
        assert_eq!(sps[3], 51);
        assert_eq!(pps[0], 0x68);
        let sps_odd = build_h264_main_sps(1636, 720, 41, 4, 0, 4, 1, false);
        assert_eq!(sps_odd[0], 0x67);
        let sps_alpha = build_h264_main_sps(512, 512, 41, 4, 0, 4, 1, true);
        assert_eq!(sps_alpha[0], 0x67);
    }

    #[test]
    fn streaming_cfr_mp4_writes_valid_boxes() {
        let tmp = std::env::temp_dir().join("bink_d3d12_mp4_unit_test.mp4");
        let sps = build_h264_main_sps(1920, 1080, 51, 4, 0, 4, 1, false);
        let pps = build_h264_main_pps(true, true);
        let mut w =
            StreamingCfrMp4Writer::create(&tmp, 1920, 1080, 30, 1, false, sps, pps, 2).unwrap();
        w.write_annexb_frame(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21], true)
            .unwrap();
        w.write_annexb_frame(&[0, 0, 1, 0x41, 0x9A, 0x01], false)
            .unwrap();
        let total = w.finalize().unwrap();
        let data = std::fs::read(&tmp).unwrap();
        let _ = std::fs::remove_file(&tmp);
        assert_eq!(data.len() as u64, total);
        assert_eq!(&data[4..8], b"ftyp");
        let ftyp_len = u32::from_be_bytes(data[0..4].try_into().unwrap()) as usize;
        assert_eq!(&data[ftyp_len + 4..ftyp_len + 8], b"mdat");
        let mdat_sz = u64::from_be_bytes(data[ftyp_len + 8..ftyp_len + 16].try_into().unwrap());
        // 16B header + (4+4) + (4+3) = 31B
        assert_eq!(mdat_sz, 31);
        assert_eq!(&data[ftyp_len + 31 + 4..ftyp_len + 31 + 8], b"moov");
    }
}
