//! Pure PC D3D12 Pipeline State Stream / Compute Desc canonical content hash.
//!
//! Shared identically between `runtime/native` and `tools/pso_prewarm` (v6 cache).
//! Excludes runtime COM pointers (`ID3D12RootSignature*`) and hashes the canonical
//! PC subobject contents + shader DXIL bytes + `InputElement` semantic strings,
//! guaranteeing 100% offline/runtime `ID3D12PipelineLibrary1` key parity without
//! reverse-engineering RAGE's internal `sga::VertexDeclaration` 52-slot mask.

#![allow(dead_code)]

use std::ffi::CStr;

#[inline]
fn align_up(v: usize, a: usize) -> usize {
    (v + (a - 1)) & !(a - 1)
}

#[inline]
fn hash_shader_bytecode(hasher: &mut blake3::Hasher, ptr: *const u8, len: usize) {
    hasher.update(&(len as u64).to_le_bytes());
    if !ptr.is_null() && len > 0 {
        let bytes = unsafe { std::slice::from_raw_parts(ptr, len) };
        hasher.update(bytes);
    }
}

/// Canonicalizes a PC `D3D12_BLEND_DESC` (328 B) by zeroing the 3 trailing padding bytes of each
/// 40 B `D3D12_RENDER_TARGET_BLEND_DESC`? No — `0x01819538` already zero-initializes `BlendState`,
/// and we also read only the exact defined fields to guarantee determinism against any stack bytes.
#[inline]
fn hash_blend_desc(hasher: &mut blake3::Hasher, raw_328: &[u8]) {
    hasher.update(&raw_328[0..8]); // AlphaToCoverageEnable, IndependentBlendEnable
    for i in 0..8 {
        let base = 8 + i * 40;
        hasher.update(&raw_328[base..base + 37]);
        hasher.update(&[0u8; 3]);
    }
}

#[inline]
fn hash_depth_stencil1_desc(hasher: &mut blake3::Hasher, raw_56: &[u8]) {
    hasher.update(&raw_56[0..18]);
    hasher.update(&[0u8; 2]); // align padding before FrontFace
    hasher.update(&raw_56[20..56]);
}

/// Computes the canonical 128-bit `blake3` key for a PC `D3D12_PIPELINE_STATE_STREAM_DESC`
/// (`[0..size_bytes]`). Subobjects are hashed in canonical tag order so layout differences
/// (e.g., `0x2b0` full graphics stream vs compact Mesh stream) never alias.
pub fn hash_pc_pso_stream(stream_bytes: &[u8]) -> [u8; 16] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"G6PSOV6G");

    let mut cur = 0usize;
    let mut num_rtvs = 0u32;
    let mut rtv_fmts = [0u32; 8];
    let mut dsv_fmt = 0u32;
    let mut has_mesh = false;
    let mut blend_raw = [0u8; 328];
    let mut has_blend = false;
    let mut ds1_raw = [0u8; 56];
    let mut has_ds1 = false;
    let mut topo_type = 0u32;
    let mut sample_mask = u32::MAX;
    let mut rast_raw = [0u8; 44];
    let mut sample_desc_raw = [0u8; 8];
    let mut sample_desc_raw_set = false;
    let mut input_elems_ptr: usize = 0;
    let mut input_elems_cnt: u32 = 0;
    let mut stages: [(u32, usize, usize); 7] = [(0, 0, 0); 7]; // VS=1, PS=2, DS=3, HS=4, GS=5, AS=24, MS=25
    let mut n_stages = 0usize;

    while cur + 4 <= stream_bytes.len() {
        cur = align_up(cur, 8);
        if cur + 4 > stream_bytes.len() {
            break;
        }
        let tag = u32::from_le_bytes(stream_bytes[cur..cur + 4].try_into().unwrap());
        match tag {
            0 => {
                // ROOT_SIGNATURE: 4B tag + 4B pad + 8B COM ptr (excluded!)
                cur += 16;
            }
            1 | 2 | 3 | 4 | 5 | 24 | 25 => {
                if cur + 24 > stream_bytes.len() {
                    break;
                }
                if tag == 25 {
                    has_mesh = true;
                }
                let ptr = u64::from_le_bytes(stream_bytes[cur + 8..cur + 16].try_into().unwrap()) as usize;
                let len = u64::from_le_bytes(stream_bytes[cur + 16..cur + 24].try_into().unwrap()) as usize;
                if len > 0 && ptr != 0 && n_stages < stages.len() {
                    stages[n_stages] = (tag, ptr, len);
                    n_stages += 1;
                }
                cur += 24;
            }
            8 => {
                // BLEND (4 + 328 = 332, next aligned 8 -> 336)
                if cur + 332 > stream_bytes.len() {
                    break;
                }
                blend_raw.copy_from_slice(&stream_bytes[cur + 4..cur + 332]);
                has_blend = true;
                cur += 336;
            }
            9 => {
                // SAMPLE_MASK (4 + 4 = 8)
                if cur + 8 > stream_bytes.len() {
                    break;
                }
                sample_mask = u32::from_le_bytes(stream_bytes[cur + 4..cur + 8].try_into().unwrap());
                cur += 8;
            }
            10 => {
                // RASTERIZER (4 + 44 = 48)
                if cur + 48 > stream_bytes.len() {
                    break;
                }
                rast_raw.copy_from_slice(&stream_bytes[cur + 4..cur + 48]);
                cur += 48;
            }
            11 => {
                // DEPTH_STENCIL (52B -> zero-extend to 56B DS1)
                if cur + 56 > stream_bytes.len() {
                    break;
                }
                ds1_raw[0..52].copy_from_slice(&stream_bytes[cur + 4..cur + 56]);
                ds1_raw[52..56].fill(0);
                has_ds1 = true;
                cur += 56;
            }
            21 => {
                // DEPTH_STENCIL1 (4 + 56 = 60, next aligned 8 -> 64)
                if cur + 60 > stream_bytes.len() {
                    break;
                }
                ds1_raw.copy_from_slice(&stream_bytes[cur + 4..cur + 60]);
                has_ds1 = true;
                cur += 64;
            }
            12 => {
                // INPUT_LAYOUT (4 + 4 pad + 8 ptr + 4 cnt + 4 pad = 24)
                if cur + 24 > stream_bytes.len() {
                    break;
                }
                input_elems_ptr = u64::from_le_bytes(stream_bytes[cur + 8..cur + 16].try_into().unwrap()) as usize;
                input_elems_cnt = u32::from_le_bytes(stream_bytes[cur + 16..cur + 20].try_into().unwrap());
                cur += 24;
            }
            13 => {
                // IB_STRIP_CUT_VALUE (8)
                cur += 8;
            }
            14 => {
                // PRIMITIVE_TOPOLOGY (4 + 4 = 8)
                if cur + 8 > stream_bytes.len() {
                    break;
                }
                topo_type = u32::from_le_bytes(stream_bytes[cur + 4..cur + 8].try_into().unwrap());
                cur += 8;
            }
            15 => {
                // RENDER_TARGET_FORMATS (4 + 32 + 4 = 40)
                if cur + 40 > stream_bytes.len() {
                    break;
                }
                for i in 0..8 {
                    rtv_fmts[i] = u32::from_le_bytes(stream_bytes[cur + 4 + i * 4..cur + 8 + i * 4].try_into().unwrap());
                }
                num_rtvs = u32::from_le_bytes(stream_bytes[cur + 36..cur + 40].try_into().unwrap());
                cur += 40;
            }
            16 => {
                // DEPTH_STENCIL_FORMAT (4 + 4 = 8)
                if cur + 8 > stream_bytes.len() {
                    break;
                }
                dsv_fmt = u32::from_le_bytes(stream_bytes[cur + 4..cur + 8].try_into().unwrap());
                cur += 8;
            }
            17 => {
                // SAMPLE_DESC (4 + 8 + 4 pad = 16)
                if cur + 12 > stream_bytes.len() {
                    break;
                }
                sample_desc_raw.copy_from_slice(&stream_bytes[cur + 4..cur + 12]);
                sample_desc_raw_set = true;
                cur += 16;
            }
            18 | 20 => {
                cur += 8;
            }
            19 => {
                cur += 24;
            }
            _ => {
                break;
            }
        }
    }

    // Sort active shader stages by tag for canonical order.
    stages[..n_stages].sort_unstable_by_key(|s| s.0);
    hasher.update(&[u8::from(has_mesh), n_stages as u8]);
    for &(tag, ptr, len) in &stages[..n_stages] {
        hasher.update(&tag.to_le_bytes());
        hash_shader_bytecode(&mut hasher, ptr as *const u8, len);
    }

    hasher.update(&sample_mask.to_le_bytes());
    hasher.update(&rast_raw);
    hasher.update(&u32::from(has_blend).to_le_bytes());
    if has_blend {
        hash_blend_desc(&mut hasher, &blend_raw);
    }
    hasher.update(&u32::from(has_ds1).to_le_bytes());
    if has_ds1 {
        hash_depth_stencil1_desc(&mut hasher, &ds1_raw);
    }
    let effective_topo = if has_mesh { 3 } else { topo_type };
    hasher.update(&effective_topo.to_le_bytes());
    hasher.update(&num_rtvs.to_le_bytes());
    for i in 0..8 {
        let f = if i < num_rtvs as usize { rtv_fmts[i] } else { 0 };
        hasher.update(&f.to_le_bytes());
    }
    hasher.update(&dsv_fmt.to_le_bytes());
    if sample_desc_raw_set {
        hasher.update(&sample_desc_raw);
    } else {
        hasher.update(&1u32.to_le_bytes());
        hasher.update(&0u32.to_le_bytes());
    }

    if !has_mesh && input_elems_ptr != 0 && input_elems_cnt > 0 {
        // D3D12_INPUT_ELEMENT_DESC is 32 bytes on x64:
        // +0 SemanticName (ptr), +8 SemanticIndex, +12 Format, +16 InputSlot,
        // +20 AlignedByteOffset, +24 InputSlotClass, +28 InstanceDataStepRate.
        hasher.update(&input_elems_cnt.to_le_bytes());
        let base = input_elems_ptr as *const u8;
        for i in 0..input_elems_cnt as usize {
            let e = unsafe { std::slice::from_raw_parts(base.add(i * 32), 32) };
            let name_ptr = u64::from_le_bytes(e[0..8].try_into().unwrap()) as *const i8;
            if !name_ptr.is_null() {
                let s = unsafe { CStr::from_ptr(name_ptr) }.to_bytes();
                hasher.update(&(s.len() as u32).to_le_bytes());
                hasher.update(s);
            } else {
                hasher.update(&0u32.to_le_bytes());
            }
            hasher.update(&e[8..32]);
        }
    } else {
        hasher.update(&0u32.to_le_bytes());
    }

    hasher.finalize().as_bytes()[0..16].try_into().unwrap()
}

/// Computes the canonical 128-bit `blake3` key for a PC Compute Shader DXIL bytecode slice.
#[inline]
pub fn hash_pc_comp_pso(cs_dxil: &[u8]) -> [u8; 16] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"G6PSOV6C");
    hasher.update(&(cs_dxil.len() as u64).to_le_bytes());
    hasher.update(cs_dxil);
    hasher.finalize().as_bytes()[0..16].try_into().unwrap()
}

/// Formats a 16-byte PSO key as `"G<32hex>"` or `"C<32hex>"` UTF-16LE NUL-terminated name
/// for `ID3D12PipelineLibrary1::LoadPipeline` / `StorePipeline`.
#[inline]
pub fn format_pso_wname(is_compute: bool, key: &[u8; 16]) -> [u16; 34] {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = [0u16; 34];
    out[0] = if is_compute { b'C' } else { b'G' } as u16;
    for (i, &b) in key.iter().enumerate() {
        out[1 + i * 2] = HEX[(b >> 4) as usize] as u16;
        out[2 + i * 2] = HEX[(b & 0xF) as usize] as u16;
    }
    out[33] = 0;
    out
}

/// Inspects a PC `D3D12_PIPELINE_STATE_STREAM_DESC` buffer for `DEPTH_STENCIL1` (tag 21)
/// `DepthBoundsTestEnable`, `DSV_FORMAT` (tag 16), and `NumRenderTargets` (tag 15).
pub fn stream_depth_bounds_info(stream_bytes: &[u8]) -> (bool, u32, u32) {
    let mut cur = 0usize;
    let mut db_en = false;
    let mut dsv_fmt = 0u32;
    let mut num_rtvs = 0u32;
    while cur + 4 <= stream_bytes.len() {
        cur = align_up(cur, 8);
        if cur + 4 > stream_bytes.len() {
            break;
        }
        let tag = u32::from_le_bytes(stream_bytes[cur..cur + 4].try_into().unwrap());
        match tag {
            0 => cur += 16,
            1 | 2 | 3 | 4 | 5 | 12 | 19 | 24 | 25 => cur += 24,
            8 => cur += 336,
            10 => cur += 48,
            11 => cur += 56,
            21 => {
                if cur + 60 <= stream_bytes.len() {
                    let v = u32::from_le_bytes(stream_bytes[cur + 56..cur + 60].try_into().unwrap());
                    db_en = v != 0;
                }
                cur += 64;
            }
            15 => {
                if cur + 40 <= stream_bytes.len() {
                    num_rtvs = u32::from_le_bytes(stream_bytes[cur + 36..cur + 40].try_into().unwrap());
                }
                cur += 40;
            }
            16 => {
                if cur + 8 <= stream_bytes.len() {
                    dsv_fmt = u32::from_le_bytes(stream_bytes[cur + 4..cur + 8].try_into().unwrap());
                }
                cur += 8;
            }
            17 => cur += 16,
            9 | 13 | 14 | 18 | 20 => cur += 8,
            _ => break,
        }
    }
    (db_en, dsv_fmt, num_rtvs)
}

/// Inspects a PC `D3D12_PIPELINE_STATE_STREAM_DESC` buffer for mesh stage (tag 25),
/// `PRIMITIVE_TOPOLOGY` (tag 14), geometry shader presence (tag 5, non-empty bytecode),
/// and VS/GS bytecode lengths (read-only helper for default-OFF `GTA6_DIAG_TOPO_AUDIT=1`).
pub fn stream_topo_and_gs_info(stream_bytes: &[u8]) -> (bool, u32, bool, u32, u32) {
    let mut cur = 0usize;
    let mut is_mesh = false;
    let mut topo_type = 0u32;
    let mut has_gs = false;
    let mut vs_len = 0u32;
    let mut gs_len = 0u32;
    while cur + 4 <= stream_bytes.len() {
        cur = align_up(cur, 8);
        if cur + 4 > stream_bytes.len() {
            break;
        }
        let tag = u32::from_le_bytes(stream_bytes[cur..cur + 4].try_into().unwrap());
        match tag {
            0 => cur += 16,
            1 => {
                if cur + 24 <= stream_bytes.len() {
                    let ptr = u64::from_le_bytes(stream_bytes[cur + 8..cur + 16].try_into().unwrap());
                    let len = u64::from_le_bytes(stream_bytes[cur + 16..cur + 24].try_into().unwrap());
                    if ptr != 0 && len > 0 {
                        vs_len = len.min(u32::MAX as u64) as u32;
                    }
                }
                cur += 24;
            }
            5 => {
                if cur + 24 <= stream_bytes.len() {
                    let ptr = u64::from_le_bytes(stream_bytes[cur + 8..cur + 16].try_into().unwrap());
                    let len = u64::from_le_bytes(stream_bytes[cur + 16..cur + 24].try_into().unwrap());
                    if ptr != 0 && len > 0 {
                        has_gs = true;
                        gs_len = len.min(u32::MAX as u64) as u32;
                    }
                }
                cur += 24;
            }
            25 => {
                is_mesh = true;
                cur += 24;
            }
            2 | 3 | 4 | 12 | 19 | 24 => cur += 24,
            8 => cur += 336,
            10 => cur += 48,
            11 => cur += 56,
            21 => cur += 64,
            14 => {
                if cur + 8 <= stream_bytes.len() {
                    topo_type = u32::from_le_bytes(stream_bytes[cur + 4..cur + 8].try_into().unwrap());
                }
                cur += 8;
            }
            15 => cur += 40,
            17 => cur += 16,
            9 | 13 | 16 | 18 | 20 => cur += 8,
            _ => break,
        }
    }
    (is_mesh, topo_type, has_gs, vs_len, gs_len)
}

/// Extracted relocatable PC graphics/mesh PSO stream blueprint (exact subobject bytes from
/// `0x0086f090`, with runtime pointer fields zeroed and their byte offsets recorded).
pub struct ExtractedStreamBlueprint {
    pub root_sig_ptr_off: u16,
    pub zeroed_stream: Vec<u8>,
    /// `(ptr_field_byte_off, live_dxil_ptr, dxil_len)`
    pub stage_ptrs: Vec<(u16, *const u8, usize)>,
    pub input_layout_ptr_off: Option<u16>,
    pub input_elems_ptr: *const u8,
    pub input_elems_cnt: u32,
}

/// Parses a live PC `D3D12_PIPELINE_STATE_STREAM_DESC` buffer produced by `0x0086f090` into a
/// relocatable blueprint for Tier-3 active-set background `LoadPipeline` prewarming.
pub fn extract_stream_blueprint(stream_bytes: &[u8]) -> Option<ExtractedStreamBlueprint> {
    if stream_bytes.is_empty() || stream_bytes.len() > u16::MAX as usize {
        return None;
    }
    let mut zeroed = stream_bytes.to_vec();
    let mut cur = 0usize;
    let mut has_root_sig = false;
    let mut root_sig_ptr_off: Option<u16> = None;
    let mut stage_ptrs: Vec<(u16, *const u8, usize)> = Vec::with_capacity(4);
    let mut input_layout_ptr_off: Option<u16> = None;
    let mut input_elems_ptr: *const u8 = std::ptr::null();
    let mut input_elems_cnt: u32 = 0;

    while cur + 4 <= stream_bytes.len() {
        cur = align_up(cur, 8);
        if cur + 4 > stream_bytes.len() {
            break;
        }
        let tag = u32::from_le_bytes(stream_bytes[cur..cur + 4].try_into().unwrap());
        match tag {
            0 => {
                if cur + 16 > stream_bytes.len() {
                    return None;
                }
                has_root_sig =
                    u64::from_le_bytes(stream_bytes[cur + 8..cur + 16].try_into().unwrap()) != 0;
                root_sig_ptr_off = Some((cur + 8) as u16);
                zeroed[cur + 8..cur + 16].fill(0);
                cur += 16;
            }
            1 | 2 | 3 | 4 | 5 | 24 | 25 => {
                if cur + 24 > stream_bytes.len() {
                    return None;
                }
                let ptr = u64::from_le_bytes(stream_bytes[cur + 8..cur + 16].try_into().unwrap()) as *const u8;
                let len = u64::from_le_bytes(stream_bytes[cur + 16..cur + 24].try_into().unwrap()) as usize;
                zeroed[cur + 8..cur + 16].fill(0);
                if !ptr.is_null() && len > 0 {
                    stage_ptrs.push(((cur + 8) as u16, ptr, len));
                }
                cur += 24;
            }
            8 => cur += 336,
            10 => cur += 48,
            11 => cur += 56,
            21 => cur += 64,
            12 => {
                if cur + 24 > stream_bytes.len() {
                    return None;
                }
                let ptr = u64::from_le_bytes(stream_bytes[cur + 8..cur + 16].try_into().unwrap()) as *const u8;
                let cnt = u32::from_le_bytes(stream_bytes[cur + 16..cur + 20].try_into().unwrap());
                zeroed[cur + 8..cur + 16].fill(0);
                if !ptr.is_null() && cnt > 0 {
                    input_layout_ptr_off = Some((cur + 8) as u16);
                    input_elems_ptr = ptr;
                    input_elems_cnt = cnt;
                }
                cur += 24;
            }
            15 => cur += 40,
            17 => cur += 16,
            19 => cur += 24,
            9 | 13 | 14 | 16 | 18 | 20 => cur += 8,
            _ => return None,
        }
    }
    let root_sig_ptr_off = root_sig_ptr_off?;
    if !has_root_sig || stage_ptrs.is_empty() {
        return None;
    }
    Some(ExtractedStreamBlueprint {
        root_sig_ptr_off,
        zeroed_stream: zeroed,
        stage_ptrs,
        input_layout_ptr_off,
        input_elems_ptr,
        input_elems_cnt,
    })
}

// =============================================================================
// Shared Target-Key Full PC PSO State Capture Codec (`G6TC` v1)
// =============================================================================
// Shared between `runtime/native` (default-OFF bounded capture on RAM hit / disk hit / cold miss)
// and `tools/pso_prewarm` (`--replay-capture` verification & manifest row reconstruction).

pub const G6TC_MAGIC: &[u8; 4] = b"G6TC";
pub const G6TC_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum CaptureHitSource {
    RamHit = 0,
    DiskHit = 1,
    ColdMiss = 2,
}

impl CaptureHitSource {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::RamHit),
            1 => Some(Self::DiskHit),
            2 => Some(Self::ColdMiss),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::RamHit => "ram_hit",
            Self::DiskHit => "disk_hit",
            Self::ColdMiss => "cold_miss",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CapturedInputElem {
    pub semantic_name: Vec<u8>,
    pub semantic_index: u32,
    pub format: u32,
    pub input_slot: u32,
    pub aligned_byte_offset: u32,
    pub input_slot_class: i32,
    pub instance_data_step_rate: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapturedStageBlob {
    /// D3D12 subobject tag: `1=VS, 2=PS, 3=DS, 4=HS, 5=GS, 24=AS, 25=MS`.
    pub tag: u32,
    /// Byte offset of `pShaderBytecode` pointer field inside `zeroed_stream`.
    pub ptr_off: u16,
    /// 16-byte truncated `blake3(dxil)`.
    pub dxil_blake3: [u8; 16],
    pub dxil: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TargetCaptureRecord {
    pub disk_key: [u8; 16],
    pub rage_hash: u64,
    pub rts0_idx: u32,
    pub hit_source: CaptureHitSource,
    pub is_mesh: bool,
    pub rs_ptr_off: u16,
    pub zeroed_stream: Vec<u8>,
    pub stages: Vec<CapturedStageBlob>,
    pub layout_ptr_off: u16,
    pub input_elems: Vec<CapturedInputElem>,
}

impl TargetCaptureRecord {
    pub fn approx_payload_bytes(&self) -> usize {
        let mut n = 64 + self.zeroed_stream.len();
        for s in &self.stages {
            n += 32 + s.dxil.len();
        }
        for e in &self.input_elems {
            n += 32 + e.semantic_name.len();
        }
        n
    }

    /// Reconstructs a live PC `D3D12_PIPELINE_STATE_STREAM_DESC` buffer pointing at this record's
    /// owned stage DXIL slices and an owned `D3D12_INPUT_ELEMENT_DESC` array, verifies
    /// `hash_pc_pso_stream` matches `self.disk_key`, and invokes `f(stream_bytes)` while all
    /// pointers remain valid.
    pub fn with_reconstructed_stream<R>(
        &self,
        root_sig_raw: usize,
        f: impl FnOnce(&[u8], [u8; 16]) -> R,
    ) -> Option<R> {
        let mut stream = self.zeroed_stream.clone();
        let rs_off = self.rs_ptr_off as usize;
        if rs_off + 8 > stream.len() {
            return None;
        }
        stream[rs_off..rs_off + 8].copy_from_slice(&(root_sig_raw as u64).to_le_bytes());

        for st in &self.stages {
            let po = st.ptr_off as usize;
            if po + 16 > stream.len() || st.dxil.is_empty() {
                return None;
            }
            let len_in_stream = u64::from_le_bytes(stream[po + 8..po + 16].try_into().ok()?) as usize;
            if len_in_stream != st.dxil.len() {
                return None;
            }
            stream[po..po + 8].copy_from_slice(&(st.dxil.as_ptr() as u64).to_le_bytes());
        }

        // Owned C strings + 32B D3D12_INPUT_ELEMENT_DESC array kept alive for the callback.
        let mut c_names: Vec<Vec<u8>> = Vec::with_capacity(self.input_elems.len());
        let mut raw_elems: Vec<[u8; 32]> = Vec::with_capacity(self.input_elems.len());
        if self.layout_ptr_off != u16::MAX && !self.input_elems.is_empty() {
            let lo = self.layout_ptr_off as usize;
            if lo + 12 > stream.len() {
                return None;
            }
            for e in &self.input_elems {
                let mut z = e.semantic_name.clone();
                if z.last() != Some(&0) {
                    z.push(0);
                }
                c_names.push(z);
            }
            for (e, nm) in self.input_elems.iter().zip(c_names.iter()) {
                let mut raw = [0u8; 32];
                raw[0..8].copy_from_slice(&(nm.as_ptr() as u64).to_le_bytes());
                raw[8..12].copy_from_slice(&e.semantic_index.to_le_bytes());
                raw[12..16].copy_from_slice(&e.format.to_le_bytes());
                raw[16..20].copy_from_slice(&e.input_slot.to_le_bytes());
                raw[20..24].copy_from_slice(&e.aligned_byte_offset.to_le_bytes());
                raw[24..28].copy_from_slice(&e.input_slot_class.to_le_bytes());
                raw[28..32].copy_from_slice(&e.instance_data_step_rate.to_le_bytes());
                raw_elems.push(raw);
            }
            stream[lo..lo + 8].copy_from_slice(&(raw_elems.as_ptr() as u64).to_le_bytes());
            stream[lo + 8..lo + 12].copy_from_slice(&(raw_elems.len() as u32).to_le_bytes());
        }

        let recomputed = hash_pc_pso_stream(&stream);
        let res = f(&stream, recomputed);
        drop(raw_elems);
        drop(c_names);
        Some(res)
    }
}

/// Extracts a self-contained [`TargetCaptureRecord`] directly from a live PC
/// `D3D12_PIPELINE_STATE_STREAM_DESC` buffer (`stream_bytes`), copying all active stage DXIL
/// bytecodes and input-element strings so the record can be persisted and replayed offline.
pub fn extract_target_capture_record(
    disk_key: [u8; 16],
    rage_hash: u64,
    rts0_idx: u32,
    hit_source: CaptureHitSource,
    stream_bytes: &[u8],
) -> Option<TargetCaptureRecord> {
    if stream_bytes.is_empty() || stream_bytes.len() > u16::MAX as usize {
        return None;
    }
    let mut zeroed = stream_bytes.to_vec();
    let mut cur = 0usize;
    let mut has_root_sig = false;
    let mut root_sig_ptr_off: Option<u16> = None;
    let mut is_mesh = false;
    let mut stages: Vec<CapturedStageBlob> = Vec::with_capacity(4);
    let mut layout_ptr_off: u16 = u16::MAX;
    let mut input_elems: Vec<CapturedInputElem> = Vec::new();

    while cur + 4 <= stream_bytes.len() {
        cur = align_up(cur, 8);
        if cur + 4 > stream_bytes.len() {
            break;
        }
        let tag = u32::from_le_bytes(stream_bytes[cur..cur + 4].try_into().unwrap());
        match tag {
            0 => {
                if cur + 16 > stream_bytes.len() {
                    return None;
                }
                has_root_sig =
                    u64::from_le_bytes(stream_bytes[cur + 8..cur + 16].try_into().unwrap()) != 0;
                root_sig_ptr_off = Some((cur + 8) as u16);
                zeroed[cur + 8..cur + 16].fill(0);
                cur += 16;
            }
            1 | 2 | 3 | 4 | 5 | 24 | 25 => {
                if cur + 24 > stream_bytes.len() {
                    return None;
                }
                if tag == 25 {
                    is_mesh = true;
                }
                let ptr = u64::from_le_bytes(stream_bytes[cur + 8..cur + 16].try_into().unwrap())
                    as *const u8;
                let len = u64::from_le_bytes(stream_bytes[cur + 16..cur + 24].try_into().unwrap())
                    as usize;
                zeroed[cur + 8..cur + 16].fill(0);
                if !ptr.is_null() && len > 0 {
                    let dxil = unsafe { std::slice::from_raw_parts(ptr, len) }.to_vec();
                    let dxil_blake3: [u8; 16] =
                        blake3::hash(&dxil).as_bytes()[0..16].try_into().unwrap();
                    stages.push(CapturedStageBlob {
                        tag,
                        ptr_off: (cur + 8) as u16,
                        dxil_blake3,
                        dxil,
                    });
                }
                cur += 24;
            }
            8 => cur += 336,
            10 => cur += 48,
            11 => cur += 56,
            21 => cur += 64,
            12 => {
                if cur + 24 > stream_bytes.len() {
                    return None;
                }
                let ptr = u64::from_le_bytes(stream_bytes[cur + 8..cur + 16].try_into().unwrap())
                    as *const u8;
                let cnt = u32::from_le_bytes(stream_bytes[cur + 16..cur + 20].try_into().unwrap());
                zeroed[cur + 8..cur + 16].fill(0);
                if !ptr.is_null() && cnt > 0 && cnt <= 64 {
                    layout_ptr_off = (cur + 8) as u16;
                    input_elems.reserve(cnt as usize);
                    for i in 0..cnt as usize {
                        let e = unsafe { std::slice::from_raw_parts(ptr.add(i * 32), 32) };
                        let name_ptr =
                            u64::from_le_bytes(e[0..8].try_into().unwrap()) as *const i8;
                        let semantic_name = if !name_ptr.is_null() {
                            unsafe { CStr::from_ptr(name_ptr) }.to_bytes().to_vec()
                        } else {
                            Vec::new()
                        };
                        input_elems.push(CapturedInputElem {
                            semantic_name,
                            semantic_index: u32::from_le_bytes(e[8..12].try_into().unwrap()),
                            format: u32::from_le_bytes(e[12..16].try_into().unwrap()),
                            input_slot: u32::from_le_bytes(e[16..20].try_into().unwrap()),
                            aligned_byte_offset: u32::from_le_bytes(e[20..24].try_into().unwrap()),
                            input_slot_class: i32::from_le_bytes(e[24..28].try_into().unwrap()),
                            instance_data_step_rate: u32::from_le_bytes(
                                e[28..32].try_into().unwrap(),
                            ),
                        });
                    }
                }
                cur += 24;
            }
            15 => cur += 40,
            17 => cur += 16,
            19 => cur += 24,
            9 | 13 | 14 | 16 | 18 | 20 => cur += 8,
            _ => return None,
        }
    }
    let rs_ptr_off = root_sig_ptr_off?;
    if !has_root_sig || stages.is_empty() {
        return None;
    }
    Some(TargetCaptureRecord {
        disk_key,
        rage_hash,
        rts0_idx,
        hit_source,
        is_mesh,
        rs_ptr_off,
        zeroed_stream: zeroed,
        stages,
        layout_ptr_off,
        input_elems,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TargetCaptureBundle {
    pub wave: u32,
    pub records: Vec<TargetCaptureRecord>,
}

impl TargetCaptureBundle {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(64 + self.records.len() * 4096);
        out.extend_from_slice(G6TC_MAGIC);
        out.extend_from_slice(&G6TC_VERSION.to_le_bytes());
        out.extend_from_slice(&self.wave.to_le_bytes());
        out.extend_from_slice(&(self.records.len() as u32).to_le_bytes());
        for r in &self.records {
            out.extend_from_slice(&r.disk_key);
            out.extend_from_slice(&r.rage_hash.to_le_bytes());
            out.extend_from_slice(&r.rts0_idx.to_le_bytes());
            out.push(r.hit_source as u8);
            out.push(u8::from(r.is_mesh));
            out.extend_from_slice(&r.rs_ptr_off.to_le_bytes());
            out.extend_from_slice(&(r.zeroed_stream.len() as u16).to_le_bytes());
            out.extend_from_slice(&r.zeroed_stream);
            out.push(r.stages.len() as u8);
            for s in &r.stages {
                out.extend_from_slice(&s.tag.to_le_bytes());
                out.extend_from_slice(&s.ptr_off.to_le_bytes());
                out.extend_from_slice(&s.dxil_blake3);
                out.extend_from_slice(&(s.dxil.len() as u32).to_le_bytes());
                out.extend_from_slice(&s.dxil);
            }
            out.extend_from_slice(&r.layout_ptr_off.to_le_bytes());
            out.extend_from_slice(&(r.input_elems.len() as u32).to_le_bytes());
            for e in &r.input_elems {
                out.extend_from_slice(&(e.semantic_name.len() as u16).to_le_bytes());
                out.extend_from_slice(&e.semantic_name);
                out.extend_from_slice(&e.semantic_index.to_le_bytes());
                out.extend_from_slice(&e.format.to_le_bytes());
                out.extend_from_slice(&e.input_slot.to_le_bytes());
                out.extend_from_slice(&e.aligned_byte_offset.to_le_bytes());
                out.extend_from_slice(&e.input_slot_class.to_le_bytes());
                out.extend_from_slice(&e.instance_data_step_rate.to_le_bytes());
            }
        }
        out
    }

    pub fn decode(raw: &[u8]) -> Option<Self> {
        if raw.len() < 16 || &raw[0..4] != G6TC_MAGIC {
            return None;
        }
        let mut p = 4usize;
        let read_u8 = |p: &mut usize| -> Option<u8> {
            let v = *raw.get(*p)?;
            *p += 1;
            Some(v)
        };
        let read_u16 = |p: &mut usize| -> Option<u16> {
            let s = raw.get(*p..*p + 2)?;
            *p += 2;
            Some(u16::from_le_bytes(s.try_into().ok()?))
        };
        let read_u32 = |p: &mut usize| -> Option<u32> {
            let s = raw.get(*p..*p + 4)?;
            *p += 4;
            Some(u32::from_le_bytes(s.try_into().ok()?))
        };
        let read_i32 = |p: &mut usize| -> Option<i32> {
            let s = raw.get(*p..*p + 4)?;
            *p += 4;
            Some(i32::from_le_bytes(s.try_into().ok()?))
        };
        let read_u64 = |p: &mut usize| -> Option<u64> {
            let s = raw.get(*p..*p + 8)?;
            *p += 8;
            Some(u64::from_le_bytes(s.try_into().ok()?))
        };
        if read_u32(&mut p)? != G6TC_VERSION {
            return None;
        }
        let wave = read_u32(&mut p)?;
        let n_rec = read_u32(&mut p)? as usize;
        if n_rec > 65_536 {
            return None;
        }
        let mut records = Vec::with_capacity(n_rec);
        for _ in 0..n_rec {
            let disk_key: [u8; 16] = raw.get(p..p + 16)?.try_into().ok()?;
            p += 16;
            let rage_hash = read_u64(&mut p)?;
            let rts0_idx = read_u32(&mut p)?;
            let hit_source = CaptureHitSource::from_u8(read_u8(&mut p)?)?;
            let is_mesh = read_u8(&mut p)? != 0;
            let rs_ptr_off = read_u16(&mut p)?;
            let slen = read_u16(&mut p)? as usize;
            let zeroed_stream = raw.get(p..p + slen)?.to_vec();
            p += slen;
            let n_st = read_u8(&mut p)? as usize;
            let mut stages = Vec::with_capacity(n_st);
            for _ in 0..n_st {
                let tag = read_u32(&mut p)?;
                let ptr_off = read_u16(&mut p)?;
                let dxil_blake3: [u8; 16] = raw.get(p..p + 16)?.try_into().ok()?;
                p += 16;
                let dlen = read_u32(&mut p)? as usize;
                let dxil = raw.get(p..p + dlen)?.to_vec();
                p += dlen;
                stages.push(CapturedStageBlob {
                    tag,
                    ptr_off,
                    dxil_blake3,
                    dxil,
                });
            }
            let layout_ptr_off = read_u16(&mut p)?;
            let n_el = read_u32(&mut p)? as usize;
            if n_el > 256 {
                return None;
            }
            let mut input_elems = Vec::with_capacity(n_el);
            for _ in 0..n_el {
                let nlen = read_u16(&mut p)? as usize;
                let semantic_name = raw.get(p..p + nlen)?.to_vec();
                p += nlen;
                input_elems.push(CapturedInputElem {
                    semantic_name,
                    semantic_index: read_u32(&mut p)?,
                    format: read_u32(&mut p)?,
                    input_slot: read_u32(&mut p)?,
                    aligned_byte_offset: read_u32(&mut p)?,
                    input_slot_class: read_i32(&mut p)?,
                    instance_data_step_rate: read_u32(&mut p)?,
                });
            }
            records.push(TargetCaptureRecord {
                disk_key,
                rage_hash,
                rts0_idx,
                hit_source,
                is_mesh,
                rs_ptr_off,
                zeroed_stream,
                stages,
                layout_ptr_off,
                input_elems,
            });
        }
        Some(Self { wave, records })
    }
}

// =============================================================================
// Compact Zero-DXIL Pre-Registration Hot-Seed Blueprints (`G6SD0001` / `G6SD0002`)
// =============================================================================
// Emitted by Step 8 (`--prewarm-pso`) alongside `pso_hot_seed_w{wave}_v6.bin` and read by
// `CreateBgScheduler` (`PreMatDynRunner`) during startup loading to preload hot Graphics/Mesh PSOs whose RAGE
// `CreatePipelineState` registration is deferred until 3D (`bp_id >= 74,198`).
// Stores ZERO DXIL bytes on disk: stage bytecodes are referenced by their 16B `blake3(dxil)`
// fingerprint (resolved from `OD_STORE.shader_pool` in RAM) plus, in `G6SD0002`, the exact
// `(rpf_payload_off, rpf_payload_len)` byte slice inside read-only mmapped `assets/shaders.rpf`
// so dynamic Gfx PSOs whose stage DXIL is not registered until 3D can borrow & verify DXIL
// on-demand without copying the RPF or storing DXIL on disk.

pub const G6SD_OUTER_MAGIC: &[u8; 4] = b"G6SZ";
pub const G6SD_INNER_MAGIC_V1: &[u8; 8] = b"G6SD0001";
pub const G6SD_INNER_MAGIC_V2: &[u8; 8] = b"G6SD0002";
pub const G6SD_INNER_MAGIC: &[u8; 8] = G6SD_INNER_MAGIC_V2;
pub const SGD5_PAYLOAD_MARKER: u32 = 0x000D_DCE7;
const MAX_BORROWED_DXIL_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HotSeedStageRef {
    pub ptr_off: u16,
    pub dxil_blake3: [u8; 16],
    pub dxil_len: u32,
    /// Absolute byte offset of the cooked payload (`SGD5`-deflated or raw `DXBC`) inside
    /// `assets/shaders.rpf`. Zero when unavailable (e.g. `G6SD0001` or EXE-embedded shader).
    pub rpf_payload_off: u64,
    /// Byte length of the cooked payload inside `assets/shaders.rpf` (`0` = unavailable).
    pub rpf_payload_len: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HotSeedDescEntry {
    pub disk_key: [u8; 16],
    pub is_mesh: bool,
    pub rts0_idx: u32,
    pub rs_ptr_off: u16,
    pub zeroed_stream: Vec<u8>,
    pub stages: Vec<HotSeedStageRef>,
    pub layout_ptr_off: u16,
    pub layout_idx: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HotSeedDescBundle {
    pub format_version: u32,
    pub g6pr_hash: u64,
    pub layouts: Vec<Vec<CapturedInputElem>>,
    pub entries: Vec<HotSeedDescEntry>,
}

/// Borrows and cryptographically verifies a single shader stage's PC DXIL bytes directly from a
/// read-only memory-mapped cooked `assets/shaders.rpf` slice using the `(rpf_payload_off,
/// rpf_payload_len)` recorded in `G6SD0002`.
///
/// Strictly fail-closed: validates range bounds, `SGD5` length/unpacked size, raw-deflate inflate,
/// `DXBC` header magic, and 128-bit `blake3(dxil)` equality before returning.
pub fn borrow_dxil_from_rpf(
    rpf_bytes: &[u8],
    rpf_payload_off: u64,
    rpf_payload_len: u32,
    want_dxil_len: u32,
    want_blake3: &[u8; 16],
) -> Result<Vec<u8>, &'static str> {
    if rpf_payload_len == 0 {
        return Err("no_rpf_loc");
    }
    let want_len = want_dxil_len as usize;
    if want_len < 32 || want_len > MAX_BORROWED_DXIL_BYTES {
        return Err("bad_want_len");
    }
    let off = usize::try_from(rpf_payload_off).map_err(|_| "off_overflow")?;
    let len = rpf_payload_len as usize;
    let end = off.checked_add(len).ok_or("range_overflow")?;
    let payload = rpf_bytes.get(off..end).ok_or("rpf_oob")?;

    let dxil = if payload.len() >= 12
        && u32::from_le_bytes(payload[0..4].try_into().unwrap()) == SGD5_PAYLOAD_MARKER
    {
        let n2 = u32::from_le_bytes(payload[4..8].try_into().unwrap()) as usize;
        let unp = u32::from_le_bytes(payload[8..12].try_into().unwrap()) as usize;
        if n2 != payload.len() {
            return Err("sgd5_len_mismatch");
        }
        if unp != want_len {
            return Err("sgd5_unp_mismatch");
        }
        let mut out = vec![0u8; unp];
        let cfg = zlib_rs::InflateConfig { window_bits: -15 };
        let (slice, rc) = zlib_rs::decompress_slice(&mut out, &payload[12..], cfg);
        if rc != zlib_rs::ReturnCode::Ok || slice.len() != unp {
            return Err("inflate_failed");
        }
        out
    } else if payload.len() >= 32 && &payload[0..4] == b"DXBC" {
        if payload.len() != want_len {
            return Err("raw_len_mismatch");
        }
        payload.to_vec()
    } else {
        return Err("bad_payload_magic");
    };

    if dxil.len() < 32 || &dxil[0..4] != b"DXBC" {
        return Err("bad_dxbc_magic");
    }
    let got_hash = blake3::hash(&dxil);
    if &got_hash.as_bytes()[0..16] != want_blake3 {
        return Err("blake3_mismatch");
    }
    Ok(dxil)
}

impl HotSeedDescBundle {
    pub fn new(g6pr_hash: u64) -> Self {
        Self {
            format_version: 2,
            g6pr_hash,
            layouts: Vec::new(),
            entries: Vec::new(),
        }
    }

    /// Counts `(stages_with_rpf_loc, total_stages)` across all entries in the bundle.
    pub fn rpf_stage_coverage(&self) -> (usize, usize) {
        let mut with_rpf = 0usize;
        let mut total = 0usize;
        for e in &self.entries {
            for s in &e.stages {
                total += 1;
                if s.rpf_payload_len > 0 {
                    with_rpf += 1;
                }
            }
        }
        (with_rpf, total)
    }

    /// Extracts a zero-DXIL [`HotSeedDescEntry`] from a live PC `D3D12_PIPELINE_STATE_STREAM_DESC`
    /// buffer without `shaders.rpf` payload locations (sets `rpf_payload_off = 0, len = 0`).
    pub fn push_from_stream(
        &mut self,
        layout_map: &mut rustc_hash::FxHashMap<Vec<CapturedInputElem>, u32>,
        disk_key: [u8; 16],
        is_mesh: bool,
        rts0_idx: u32,
        stream_bytes: &[u8],
    ) -> bool {
        self.push_from_stream_with_rpf(
            layout_map,
            disk_key,
            is_mesh,
            rts0_idx,
            stream_bytes,
            |_, _, _| None,
        )
    }

    /// Extracts a zero-DXIL [`HotSeedDescEntry`] from a live PC `D3D12_PIPELINE_STATE_STREAM_DESC`
    /// buffer, interning any input-layout into `self.layouts` via `layout_map` and attaching
    /// optional `(rpf_payload_off, rpf_payload_len)` stage pointers inside `assets/shaders.rpf`.
    pub fn push_from_stream_with_rpf<F>(
        &mut self,
        layout_map: &mut rustc_hash::FxHashMap<Vec<CapturedInputElem>, u32>,
        disk_key: [u8; 16],
        is_mesh: bool,
        rts0_idx: u32,
        stream_bytes: &[u8],
        mut lookup_rpf_loc: F,
    ) -> bool
    where
        F: FnMut(*const u8, usize, &[u8; 16]) -> Option<(u64, u32)>,
    {
        let Some(ext) = extract_stream_blueprint(stream_bytes) else {
            return false;
        };
        if ext.stage_ptrs.is_empty() || ext.stage_ptrs.len() > 8 {
            return false;
        }
        let mut stages = Vec::with_capacity(ext.stage_ptrs.len());
        for (ptr_off, ptr, len) in ext.stage_ptrs {
            if ptr.is_null() || len == 0 || len > u32::MAX as usize {
                return false;
            }
            let dxil = unsafe { std::slice::from_raw_parts(ptr, len) };
            let dxil_blake3: [u8; 16] = blake3::hash(dxil).as_bytes()[0..16].try_into().unwrap();
            let (rpf_payload_off, rpf_payload_len) =
                lookup_rpf_loc(ptr, len, &dxil_blake3).unwrap_or((0, 0));
            stages.push(HotSeedStageRef {
                ptr_off,
                dxil_blake3,
                dxil_len: len as u32,
                rpf_payload_off,
                rpf_payload_len,
            });
        }
        let (layout_ptr_off, layout_idx) = match (ext.input_layout_ptr_off, ext.input_elems_cnt) {
            (Some(off), cnt) if !ext.input_elems_ptr.is_null() && cnt > 0 && cnt <= 64 => {
                let mut elems = Vec::with_capacity(cnt as usize);
                for i in 0..cnt as usize {
                    let e = unsafe { std::slice::from_raw_parts(ext.input_elems_ptr.add(i * 32), 32) };
                    let name_ptr = u64::from_le_bytes(e[0..8].try_into().unwrap()) as *const i8;
                    let semantic_name = if !name_ptr.is_null() {
                        unsafe { CStr::from_ptr(name_ptr) }.to_bytes().to_vec()
                    } else {
                        Vec::new()
                    };
                    elems.push(CapturedInputElem {
                        semantic_name,
                        semantic_index: u32::from_le_bytes(e[8..12].try_into().unwrap()),
                        format: u32::from_le_bytes(e[12..16].try_into().unwrap()),
                        input_slot: u32::from_le_bytes(e[16..20].try_into().unwrap()),
                        aligned_byte_offset: u32::from_le_bytes(e[20..24].try_into().unwrap()),
                        input_slot_class: i32::from_le_bytes(e[24..28].try_into().unwrap()),
                        instance_data_step_rate: u32::from_le_bytes(e[28..32].try_into().unwrap()),
                    });
                }
                let id = *layout_map.entry(elems.clone()).or_insert_with(|| {
                    let nid = self.layouts.len() as u32;
                    self.layouts.push(elems);
                    nid
                });
                (off, id)
            }
            _ => (u16::MAX, u32::MAX),
        };
        self.entries.push(HotSeedDescEntry {
            disk_key,
            is_mesh,
            rts0_idx,
            rs_ptr_off: ext.root_sig_ptr_off,
            zeroed_stream: ext.zeroed_stream,
            stages,
            layout_ptr_off,
            layout_idx,
        });
        true
    }

    fn encode_compressed_with_ver(&self, include_rpf_loc: bool) -> Option<Vec<u8>> {
        let mut raw = Vec::with_capacity(64 + self.entries.len() * 684);
        raw.extend_from_slice(if include_rpf_loc {
            G6SD_INNER_MAGIC_V2
        } else {
            G6SD_INNER_MAGIC_V1
        });
        raw.extend_from_slice(&self.g6pr_hash.to_le_bytes());
        raw.extend_from_slice(&(self.layouts.len() as u32).to_le_bytes());
        for lay in &self.layouts {
            raw.extend_from_slice(&(lay.len() as u32).to_le_bytes());
            for e in lay {
                raw.extend_from_slice(&(e.semantic_name.len() as u16).to_le_bytes());
                raw.extend_from_slice(&e.semantic_name);
                raw.extend_from_slice(&e.semantic_index.to_le_bytes());
                raw.extend_from_slice(&e.format.to_le_bytes());
                raw.extend_from_slice(&e.input_slot.to_le_bytes());
                raw.extend_from_slice(&e.aligned_byte_offset.to_le_bytes());
                raw.extend_from_slice(&e.input_slot_class.to_le_bytes());
                raw.extend_from_slice(&e.instance_data_step_rate.to_le_bytes());
            }
        }
        raw.extend_from_slice(&(self.entries.len() as u32).to_le_bytes());
        for e in &self.entries {
            if e.zeroed_stream.len() > u16::MAX as usize || e.stages.len() > 8 {
                return None;
            }
            raw.extend_from_slice(&e.disk_key);
            raw.push(u8::from(e.is_mesh));
            raw.extend_from_slice(&e.rts0_idx.to_le_bytes());
            raw.extend_from_slice(&e.rs_ptr_off.to_le_bytes());
            raw.extend_from_slice(&(e.zeroed_stream.len() as u16).to_le_bytes());
            raw.extend_from_slice(&e.zeroed_stream);
            raw.push(e.stages.len() as u8);
            for s in &e.stages {
                raw.extend_from_slice(&s.ptr_off.to_le_bytes());
                raw.extend_from_slice(&s.dxil_blake3);
                raw.extend_from_slice(&s.dxil_len.to_le_bytes());
                if include_rpf_loc {
                    raw.extend_from_slice(&s.rpf_payload_off.to_le_bytes());
                    raw.extend_from_slice(&s.rpf_payload_len.to_le_bytes());
                }
            }
            raw.extend_from_slice(&e.layout_ptr_off.to_le_bytes());
            raw.extend_from_slice(&e.layout_idx.to_le_bytes());
        }

        let bound = zlib_rs::compress_bound(raw.len());
        let mut out = vec![0u8; 8 + bound];
        out[0..4].copy_from_slice(G6SD_OUTER_MAGIC);
        out[4..8].copy_from_slice(&(raw.len() as u32).to_le_bytes());
        let cfg = zlib_rs::DeflateConfig {
            window_bits: 15,
            ..zlib_rs::DeflateConfig::new(6)
        };
        let (comp, rc) = zlib_rs::compress_slice(&mut out[8..], &raw, cfg);
        if rc != zlib_rs::ReturnCode::Ok {
            return None;
        }
        let total = 8 + comp.len();
        out.truncate(total);
        Some(out)
    }

    pub fn encode_compressed(&self) -> Option<Vec<u8>> {
        self.encode_compressed_with_ver(true)
    }

    #[cfg(test)]
    pub fn encode_v1_compressed(&self) -> Option<Vec<u8>> {
        self.encode_compressed_with_ver(false)
    }

    pub fn decode_compressed(
        file_bytes: &[u8],
        expected_g6pr_hash: u64,
    ) -> Result<Self, &'static str> {
        if file_bytes.len() < 12 || &file_bytes[0..4] != G6SD_OUTER_MAGIC {
            return Err("bad_outer_magic");
        }
        let unp_len = u32::from_le_bytes(file_bytes[4..8].try_into().unwrap()) as usize;
        if unp_len < 24 || unp_len > 64 * 1024 * 1024 {
            return Err("bad_unp_len");
        }
        let mut raw = vec![0u8; unp_len];
        let cfg = zlib_rs::InflateConfig { window_bits: 15 };
        let (slice, rc) = zlib_rs::decompress_slice(&mut raw, &file_bytes[8..], cfg);
        if rc != zlib_rs::ReturnCode::Ok || slice.len() != unp_len {
            return Err("inflate_failed");
        }
        let format_version = match raw.get(0..8) {
            Some(m) if m == G6SD_INNER_MAGIC_V1.as_slice() => 1u32,
            Some(m) if m == G6SD_INNER_MAGIC_V2.as_slice() => 2u32,
            _ => return Err("bad_inner_magic"),
        };
        let mut p = 8usize;
        let read_u8 = |p: &mut usize| -> Option<u8> {
            let v = *raw.get(*p)?;
            *p += 1;
            Some(v)
        };
        let read_u16 = |p: &mut usize| -> Option<u16> {
            let s = raw.get(*p..*p + 2)?;
            *p += 2;
            Some(u16::from_le_bytes(s.try_into().ok()?))
        };
        let read_u32 = |p: &mut usize| -> Option<u32> {
            let s = raw.get(*p..*p + 4)?;
            *p += 4;
            Some(u32::from_le_bytes(s.try_into().ok()?))
        };
        let read_i32 = |p: &mut usize| -> Option<i32> {
            let s = raw.get(*p..*p + 4)?;
            *p += 4;
            Some(i32::from_le_bytes(s.try_into().ok()?))
        };
        let read_u64 = |p: &mut usize| -> Option<u64> {
            let s = raw.get(*p..*p + 8)?;
            *p += 8;
            Some(u64::from_le_bytes(s.try_into().ok()?))
        };

        let g6pr_hash = read_u64(&mut p).ok_or("eof")?;
        if expected_g6pr_hash != 0 && g6pr_hash != expected_g6pr_hash {
            return Err("g6pr_hash_mismatch");
        }
        let n_layouts = read_u32(&mut p).ok_or("eof")? as usize;
        if n_layouts > 4096 {
            return Err("too_many_layouts");
        }
        let mut layouts = Vec::with_capacity(n_layouts);
        for _ in 0..n_layouts {
            let ne = read_u32(&mut p).ok_or("eof")? as usize;
            if ne > 64 {
                return Err("too_many_elems");
            }
            let mut elems = Vec::with_capacity(ne);
            for _ in 0..ne {
                let sl = read_u16(&mut p).ok_or("eof")? as usize;
                let sem = raw.get(p..p + sl).ok_or("eof")?.to_vec();
                p += sl;
                elems.push(CapturedInputElem {
                    semantic_name: sem,
                    semantic_index: read_u32(&mut p).ok_or("eof")?,
                    format: read_u32(&mut p).ok_or("eof")?,
                    input_slot: read_u32(&mut p).ok_or("eof")?,
                    aligned_byte_offset: read_u32(&mut p).ok_or("eof")?,
                    input_slot_class: read_i32(&mut p).ok_or("eof")?,
                    instance_data_step_rate: read_u32(&mut p).ok_or("eof")?,
                });
            }
            layouts.push(elems);
        }
        let n_entries = read_u32(&mut p).ok_or("eof")? as usize;
        if n_entries > 16_384 {
            return Err("too_many_entries");
        }
        let mut entries = Vec::with_capacity(n_entries);
        for _ in 0..n_entries {
            let disk_key: [u8; 16] = raw.get(p..p + 16).ok_or("eof")?.try_into().unwrap();
            p += 16;
            let is_mesh = read_u8(&mut p).ok_or("eof")? != 0;
            let rts0_idx = read_u32(&mut p).ok_or("eof")?;
            let rs_ptr_off = read_u16(&mut p).ok_or("eof")?;
            let slen = read_u16(&mut p).ok_or("eof")? as usize;
            let zeroed_stream = raw.get(p..p + slen).ok_or("eof")?.to_vec();
            p += slen;
            let n_st = read_u8(&mut p).ok_or("eof")? as usize;
            if n_st == 0 || n_st > 8 {
                return Err("bad_stage_count");
            }
            let mut stages = Vec::with_capacity(n_st);
            for _ in 0..n_st {
                let ptr_off = read_u16(&mut p).ok_or("eof")?;
                let dxil_blake3: [u8; 16] = raw.get(p..p + 16).ok_or("eof")?.try_into().unwrap();
                p += 16;
                let dxil_len = read_u32(&mut p).ok_or("eof")?;
                let (rpf_payload_off, rpf_payload_len) = if format_version >= 2 {
                    (read_u64(&mut p).ok_or("eof")?, read_u32(&mut p).ok_or("eof")?)
                } else {
                    (0, 0)
                };
                stages.push(HotSeedStageRef {
                    ptr_off,
                    dxil_blake3,
                    dxil_len,
                    rpf_payload_off,
                    rpf_payload_len,
                });
            }
            let layout_ptr_off = read_u16(&mut p).ok_or("eof")?;
            let layout_idx = read_u32(&mut p).ok_or("eof")?;
            if layout_idx != u32::MAX && (layout_idx as usize) >= layouts.len() {
                return Err("layout_idx_oob");
            }
            entries.push(HotSeedDescEntry {
                disk_key,
                is_mesh,
                rts0_idx,
                rs_ptr_off,
                zeroed_stream,
                stages,
                layout_ptr_off,
                layout_idx,
            });
        }
        if p != raw.len() {
            return Err("trailing_bytes");
        }
        Ok(Self {
            format_version,
            g6pr_hash,
            layouts,
            entries,
        })
    }
}
