//! Offline PC Shader Archive (`shaders.w{64,32}.rpf`), `Sh#1`/`Sh#2` embedded blobs,
//! RectList GS pass baking, and pure PC `G6PR` (`RTS0` + `root_srv_slots[6]`) generator.
//!
//! Original Xbox `shaders.rpf` and `game_scarlett_master.exe.bak` are strictly read-only.
//! Refuses to overwrite any existing destination file (protects NTFS hardlinks).

use crate::cityhash;
use crate::rpf9::{RPF9_MAGIC, TBL_FILES, mark_toc_unencrypted, parse_and_decrypt_toc, parse_unencrypted_toc};
use crate::sha256;
use crate::tfit2::Tfit2Context;
use anyhow::{Context, Result, bail, ensure};
use rustc_hash::{FxHashMap, FxHashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::{
    D3D_ROOT_SIGNATURE_VERSION_1_1, D3D12_COMPARISON_FUNC, D3D12_FILTER,
    D3D12_ROOT_CONSTANTS, D3D12_ROOT_DESCRIPTOR1, D3D12_ROOT_DESCRIPTOR_FLAG_NONE,
    D3D12_ROOT_PARAMETER1, D3D12_ROOT_PARAMETER1_0, D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
    D3D12_ROOT_PARAMETER_TYPE_CBV, D3D12_ROOT_PARAMETER_TYPE_SRV, D3D12_ROOT_PARAMETER_TYPE_UAV,
    D3D12_ROOT_SIGNATURE_DESC1, D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT,
    D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED,
    D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED, D3D12_SHADER_VISIBILITY_ALL,
    D3D12_SHADER_VISIBILITY_AMPLIFICATION, D3D12_SHADER_VISIBILITY_MESH,
    D3D12_SHADER_VISIBILITY_PIXEL, D3D12_SHADER_VISIBILITY_VERTEX, D3D12_STATIC_BORDER_COLOR,
    D3D12_STATIC_SAMPLER_DESC, D3D12_TEXTURE_ADDRESS_MODE, D3D12_VERSIONED_ROOT_SIGNATURE_DESC,
    D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0, D3D12SerializeVersionedRootSignature,
};

#[path = "../../../runtime/native/src/g6pr.rs"]
pub mod g6pr;

fn query_loaded_d3d12_core_path() -> Option<String> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleW(lp_module_name: *const u16) -> *mut std::ffi::c_void;
        fn GetModuleFileNameW(
            h_module: *mut std::ffi::c_void,
            lp_filename: *mut u16,
            n_size: u32,
        ) -> u32;
    }
    let name: Vec<u16> = "D3D12Core.dll\0".encode_utf16().collect();
    unsafe {
        let h = GetModuleHandleW(name.as_ptr());
        if h.is_null() {
            return None;
        }
        let mut buf = [0u16; 1024];
        let n = GetModuleFileNameW(h, buf.as_mut_ptr(), buf.len() as u32) as usize;
        if n == 0 || n >= buf.len() {
            return None;
        }
        Some(String::from_utf16_lossy(&buf[..n]))
    }
}

const G6DX_MAGIC: &[u8; 4] = b"G6DX";
const SGD5_MARKER: u32 = 0x000D_DCE7;
const PC_ROOT_WORDS: u32 = 36;
const USER_DATA_SPACE: u32 = 0;
const SAMPLER_SPACE: u32 = 0;
const ROOT_CBV_SPACE: u32 = 1;

const T1_PS_MATERIAL_DEPTH_KEY: [u8; 16] = [
    0x74, 0x31, 0x70, 0x73, 0x60, 0x86, 0xe1, 0x06, 0x75, 0x97, 0xff, 0x98, 0x67, 0x89, 0xdc, 0xc0,
];

const T2_PS_DEPTH_UPSCALE_KEY: [u8; 16] = [
    0x74, 0x32, 0x70, 0x73, 0x87, 0x85, 0xab, 0x15, 0x37, 0xcc, 0x04, 0xcc, 0x83, 0xb8, 0xa6, 0x6b,
];

const SH1_FILE_OFF: usize = 0x0688_cd10;
const SH1_LEN: usize = 0x38c4;
const SH2_FILE_OFF: usize = 0x0689_0630;
const SH2_LEN: usize = 0x0f7c;

const SGD0_TABLE_START: usize = 0x7e39;
const SGD2_TABLE_START: usize = 0x2c81;

const MAX_ROOT_SRVS: usize = g6pr::G6PR_MAX_ROOT_SRVS;

// =============================================================================
// G6DX v2 reader
// =============================================================================

#[derive(Clone, Copy)]
struct StaticSampler {
    filter: u32,
    address: [u32; 3],
    mip_lod_bias: f32,
    max_anisotropy: u32,
    comparison: u32,
    border: u32,
    min_lod: f32,
    max_lod: f32,
    raw40: [u8; 40],
}

struct G6dxShader<'a> {
    stage: u8,
    user_data_dwords: u16,
    static_samplers: Vec<StaticSampler>,
    root_cbvs: &'a [u8],
    root_srvs: &'a [u8],
    root_uavs: &'a [u8],
    dxil: &'a [u8],
}

#[derive(Clone, Copy)]
struct G6dxIndexEntry {
    key: [u8; 16],
    off: u64,
    len: u32,
    stage: u8,
    user_data_dwords: u16,
}

struct G6dxPack {
    data: Vec<u8>,
    wave: u32,
    index: Vec<G6dxIndexEntry>,
    rect_gs_off: usize,
    rect_gs_len: usize,
}

impl G6dxPack {
    fn load(path: &Path) -> Result<Self> {
        let data = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        ensure!(data.len() >= 32 && &data[0..4] == G6DX_MAGIC, "invalid G6DX magic in {}", path.display());
        let ver = u32::from_le_bytes(data[4..8].try_into()?);
        ensure!(ver == 2, "unsupported G6DX version {ver}");
        let count = u32::from_le_bytes(data[8..12].try_into()?) as usize;
        let flags = u32::from_le_bytes(data[12..16].try_into()?);
        ensure!(flags & 2 != 0, "G6DX pack {} is not dxil.dll validated (flags={flags:#x})", path.display());
        let rect_gs_off = u64::from_le_bytes(data[16..24].try_into()?) as usize;
        let rect_gs_len = u32::from_le_bytes(data[24..28].try_into()?) as usize;
        let target = u32::from_le_bytes(data[28..32].try_into()?);
        let wave = target >> 24;
        ensure!(matches!(wave, 32 | 64), "unexpected G6DX wave={wave}");
        ensure!(32 + count * 32 <= data.len() && rect_gs_off + rect_gs_len <= data.len(), "truncated G6DX");
        let mut index = Vec::with_capacity(count);
        for i in 0..count {
            let o = 32 + i * 32;
            index.push(G6dxIndexEntry {
                key: data[o..o + 16].try_into()?,
                off: u64::from_le_bytes(data[o + 16..o + 24].try_into()?),
                len: u32::from_le_bytes(data[o + 24..o + 28].try_into()?),
                stage: data[o + 28],
                user_data_dwords: u16::from_le_bytes(data[o + 30..o + 32].try_into()?),
            });
        }
        Ok(Self { data, wave, index, rect_gs_off, rect_gs_len })
    }

    fn lookup(&self, key: &[u8; 16]) -> Option<G6dxShader<'_>> {
        let idx = self.index.binary_search_by_key(key, |e| e.key).ok()?;
        let e = self.index[idx];
        let blob = &self.data[e.off as usize..e.off as usize + e.len as usize];
        let n_samp = u16::from_le_bytes(blob[2..4].try_into().ok()?) as usize;
        let n_cbv = blob[4] as usize;
        let n_srv = blob[5] as usize;
        let n_uav = blob[6] as usize;
        let dxil_len = u32::from_le_bytes(blob[8..12].try_into().ok()?) as usize;
        let mut cur = 12usize;
        let mut static_samplers = Vec::with_capacity(n_samp);
        for _ in 0..n_samp {
            let mut raw40 = [0u8; 40];
            raw40.copy_from_slice(&blob[cur..cur + 40]);
            static_samplers.push(StaticSampler {
                filter: u32::from_le_bytes(raw40[0..4].try_into().unwrap()),
                address: [
                    u32::from_le_bytes(raw40[4..8].try_into().unwrap()),
                    u32::from_le_bytes(raw40[8..12].try_into().unwrap()),
                    u32::from_le_bytes(raw40[12..16].try_into().unwrap()),
                ],
                mip_lod_bias: f32::from_le_bytes(raw40[16..20].try_into().unwrap()),
                max_anisotropy: u32::from_le_bytes(raw40[20..24].try_into().unwrap()),
                comparison: u32::from_le_bytes(raw40[24..28].try_into().unwrap()),
                border: u32::from_le_bytes(raw40[28..32].try_into().unwrap()),
                min_lod: f32::from_le_bytes(raw40[32..36].try_into().unwrap()),
                max_lod: f32::from_le_bytes(raw40[36..40].try_into().unwrap()),
                raw40,
            });
            cur += 40;
        }
        let root_cbvs = &blob[cur..cur + n_cbv];
        cur += n_cbv;
        let root_srvs = &blob[cur..cur + n_srv];
        cur += n_srv;
        let root_uavs = &blob[cur..cur + n_uav];
        cur += n_uav;
        cur = (cur + 3) & !3;
        let dxil = &blob[cur..cur + dxil_len];
        Some(G6dxShader {
            stage: e.stage,
            user_data_dwords: e.user_data_dwords,
            static_samplers,
            root_cbvs,
            root_srvs,
            root_uavs,
            dxil,
        })
    }

    fn rect_list_gs_for_vs(&self, vs_dxil: &[u8]) -> Option<([u8; 16], &[u8])> {
        let osg1 = extract_dxbc_part(vs_dxil, b"OSG1")?;
        let key: [u8; 16] = blake3::hash(osg1).as_bytes()[0..16].try_into().ok()?;
        let tbl = &self.data[self.rect_gs_off..self.rect_gs_off + self.rect_gs_len];
        if tbl.len() < 4 {
            return None;
        }
        let count = u32::from_le_bytes(tbl[0..4].try_into().ok()?) as usize;
        if 4 + count * 24 > tbl.len() {
            return None;
        }
        let mut lo = 0usize;
        let mut hi = count;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let eo = 4 + mid * 24;
            match tbl[eo..eo + 16].cmp(&key) {
                std::cmp::Ordering::Equal => {
                    let rel = u32::from_le_bytes(tbl[eo + 16..eo + 20].try_into().ok()?) as usize;
                    let len = u32::from_le_bytes(tbl[eo + 20..eo + 24].try_into().ok()?) as usize;
                    return Some((key, tbl.get(rel..rel + len)?));
                }
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
            }
        }
        None
    }
}

struct G6dxLayeredPack {
    base: G6dxPack,
    over: Option<G6dxPack>,
}

impl G6dxLayeredPack {
    fn load(base_path: &Path, override_path: Option<&Path>) -> Result<Self> {
        let base = G6dxPack::load(base_path)?;
        let over = match override_path {
            Some(p) => {
                let o = G6dxPack::load(p)?;
                ensure!(
                    o.wave == base.wave,
                    "override G6DX pack {} wave={} does not match base pack {} wave={}",
                    p.display(),
                    o.wave,
                    base_path.display(),
                    base.wave
                );
                Some(o)
            }
            None => None,
        };
        Ok(Self { base, over })
    }

    fn wave(&self) -> u32 {
        self.base.wave
    }

    fn base_len(&self) -> usize {
        self.base.index.len()
    }

    fn override_len(&self) -> usize {
        self.over.as_ref().map_or(0, |o| o.index.len())
    }

    fn lookup(&self, key: &[u8; 16]) -> Option<G6dxShader<'_>> {
        if let Some(ref o) = self.over {
            if let Some(sh) = o.lookup(key) {
                return Some(sh);
            }
        }
        self.base.lookup(key)
    }

    fn lookup_with_source(&self, key: &[u8; 16]) -> Option<(G6dxShader<'_>, bool)> {
        if let Some(ref o) = self.over {
            if let Some(sh) = o.lookup(key) {
                return Some((sh, true));
            }
        }
        self.base.lookup(key).map(|sh| (sh, false))
    }

    fn rect_list_gs_for_vs(&self, vs_dxil: &[u8]) -> Option<([u8; 16], &[u8])> {
        if let Some(ref o) = self.over {
            if let Some(rg) = o.rect_list_gs_for_vs(vs_dxil) {
                return Some(rg);
            }
        }
        self.base.rect_list_gs_for_vs(vs_dxil)
    }
}

fn extract_dxbc_part<'a>(dxbc: &'a [u8], want: &[u8; 4]) -> Option<&'a [u8]> {
    if dxbc.len() < 32 || &dxbc[0..4] != b"DXBC" {
        return None;
    }
    let part_count = u32::from_le_bytes(dxbc[28..32].try_into().ok()?) as usize;
    for i in 0..part_count {
        let po = 32 + i * 4;
        if po + 4 > dxbc.len() {
            break;
        }
        let off = u32::from_le_bytes(dxbc[po..po + 4].try_into().ok()?) as usize;
        if off + 8 > dxbc.len() {
            continue;
        }
        if &dxbc[off..off + 4] == want {
            let sz = u32::from_le_bytes(dxbc[off + 4..off + 8].try_into().ok()?) as usize;
            return dxbc.get(off + 8..off + 8 + sz);
        }
    }
    None
}

fn inflate_raw_deflate(packed: &[u8], unpacked_size: usize) -> Result<Vec<u8>> {
    let mut out = vec![0u8; unpacked_size];
    let config = zlib_rs::InflateConfig { window_bits: -15 };
    let (slice, rc) = zlib_rs::decompress_slice(&mut out, packed, config);
    ensure!(rc == zlib_rs::ReturnCode::Ok && slice.len() == unpacked_size, "raw inflate failed: {rc:?}");
    Ok(out)
}

fn frame_sgd5_deflate(data: &[u8], level: i32) -> Result<Vec<u8>> {
    let bound = zlib_rs::compress_bound(data.len());
    let mut tmp = vec![0u8; bound];
    let config = zlib_rs::DeflateConfig {
        level,
        window_bits: -15,
        ..zlib_rs::DeflateConfig::new(level)
    };
    let (slice, rc) = zlib_rs::compress_slice(&mut tmp, data, config);
    ensure!(rc == zlib_rs::ReturnCode::Ok, "raw deflate failed: {rc:?}");
    let comp_len = slice.len();
    let total = 12 + comp_len;
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&SGD5_MARKER.to_le_bytes());
    out.extend_from_slice(&(total as u32).to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&tmp[..comp_len]);
    Ok(out)
}

fn unpack_shader_payload(payload: &[u8]) -> Result<Vec<u8>> {
    if payload.len() >= 12 && u32::from_le_bytes(payload[0..4].try_into()?) == SGD5_MARKER {
        let n2 = u32::from_le_bytes(payload[4..8].try_into()?) as usize;
        let unp = u32::from_le_bytes(payload[8..12].try_into()?) as usize;
        ensure!(n2 == payload.len(), "SGD5 payload length mismatch {n2} != {}", payload.len());
        inflate_raw_deflate(&payload[12..], unp)
    } else if payload.len() >= 32 && &payload[0..4] == b"DXBC" {
        Ok(payload.to_vec())
    } else {
        bail!("unknown shader payload magic {:?}", &payload[..payload.len().min(4)]);
    }
}

fn parse_dxbc_key(bytes: &[u8]) -> Result<[u8; 16]> {
    ensure!(bytes.len() >= 32 && &bytes[0..4] == b"DXBC", "not a DXBC container");
    Ok(bytes[4..20].try_into()?)
}

fn decode_hex16(s: &str) -> Result<[u8; 16]> {
    ensure!(s.len() == 32, "expected 32 hex chars, got {}", s.len());
    let mut out = [0u8; 16];
    for i in 0..16 {
        out[i] = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16)?;
    }
    Ok(out)
}

// =============================================================================
// SGD5 / Sh\x06\x01 lossless parser + writer
// =============================================================================

#[derive(Clone)]
struct ShaderRecord {
    name_raw: Vec<u8>,
    ver_byte: u8,
    payload: Vec<u8>,
    inline_hash: Option<u64>,
    meta_0x90: [u8; 0x90],
    extra: Vec<u8>,
    /// Populated during cook: original Xbox 16B key (None for synthesized RectList GS).
    orig_key: Option<[u8; 16]>,
    /// Populated during cook: final PC `[shader+0x18]` hash.
    pc_hash: u64,
    /// Populated during cook: stage info for RTS0 baking (for synthesized RectList GS = None).
    pc_stage: Option<u8>,
    /// Whether this record is a baked RectList GS (empty root sig contributions).
    is_rect_gs: bool,
}

struct EffectRecord {
    name_raw: Vec<u8>,
    n_unk: u32,
    etabs: [Vec<u32>; 6],
    mid_pre_tech: Vec<u8>,  // 0x48 + 8 + rast + ds + bl + sp
    techs: Vec<u32>,        // n_tech entries: [0..15]=name_off, [15..24]=pass0, [24..32]=pass_cnt
    passes: Vec<[u8; 0x18]>,
    after_pre_end: Vec<u8>, // pe + s1 + s2 + s3 + pf + params
    end_bytes: Vec<u8>,     // technique/pass name string pool (`[eff + 0xcf0]`)
    /// Exact arena bytes consumed by `pe + s1 + s2 + s3` before optional 8B param alignment.
    arena_pe_s123: usize,
    /// Number of params (`pf & 0x00FF_FFFF`) and inline param payload bytes for `n_unk` verification.
    arena_n_params: usize,
    arena_param_bytes: usize,
}

impl EffectRecord {
    /// Exact byte size checked by RAGE's SGD5 effect loader (`0x0247b6c0..0x0247c30d`).
    fn expected_n_unk(&self) -> usize {
        let mut cur: usize = self.etabs.iter().map(|t| (t.len() + 1) * 8).sum();
        cur += self.techs.len() * 8; // [eff+0xc68] (4B) + [eff+0xc80] (4B)
        cur += self.passes.len() * 0x18; // [eff+0xc70]
        cur += self.passes.len() * 8; // [eff+0xc78] GraphicsProgram* table
        cur += self.arena_pe_s123;
        if self.arena_n_params > 0 {
            cur = (cur + 7) & !7;
            cur += self.arena_n_params * 8 + self.arena_param_bytes;
        }
        cur + self.end_bytes.len()
    }
}

struct Sgd5File {
    header_bytes: Vec<u8>,
    tables: [Vec<ShaderRecord>; 6],
    effects: Vec<EffectRecord>,
    trailer_bytes: Vec<u8>,
    has_inline_hash: bool,
}

fn read_u32(buf: &[u8], pos: &mut usize) -> Result<u32> {
    ensure!(*pos + 4 <= buf.len(), "unexpected EOF reading u32 @ {:#x}", *pos);
    let v = u32::from_le_bytes(buf[*pos..*pos + 4].try_into()?);
    *pos += 4;
    Ok(v)
}

fn read_u64(buf: &[u8], pos: &mut usize) -> Result<u64> {
    ensure!(*pos + 8 <= buf.len(), "unexpected EOF reading u64 @ {:#x}", *pos);
    let v = u64::from_le_bytes(buf[*pos..*pos + 8].try_into()?);
    *pos += 8;
    Ok(v)
}

fn read_bytes<'a>(buf: &'a [u8], pos: &mut usize, n: usize) -> Result<&'a [u8]> {
    let end = pos.checked_add(n).context("offset overflow")?;
    ensure!(end <= buf.len(), "unexpected EOF reading {n}B @ {:#x} (len={:#x})", *pos, buf.len());
    let s = &buf[*pos..end];
    *pos = end;
    Ok(s)
}

fn parse_shader_tables(
    buf: &[u8],
    pos: &mut usize,
    has_inline_hash: bool,
) -> Result<[Vec<ShaderRecord>; 6]> {
    let mut tables: [Vec<ShaderRecord>; 6] = Default::default();
    for ti in 0..6 {
        let cnt = read_u32(buf, pos)? as usize;
        let mut items = Vec::with_capacity(cnt);
        for j in 0..cnt {
            let nl = read_bytes(buf, pos, 1)?[0] as usize;
            let name_raw = read_bytes(buf, pos, nl)?.to_vec();
            let ver_byte = read_bytes(buf, pos, 1)?[0];
            ensure!(ver_byte < 0x43, "unsupported shader ver_byte={ver_byte:#x} at t{ti}[{j}]");
            let sz = read_u32(buf, pos)? as usize;
            let payload = read_bytes(buf, pos, sz)?.to_vec();
            let inline_hash = if has_inline_hash {
                Some(read_u64(buf, pos)?)
            } else {
                None
            };
            let mut meta_0x90 = [0u8; 0x90];
            meta_0x90.copy_from_slice(read_bytes(buf, pos, 0x90)?);
            let xlen = read_u32(buf, pos)? as usize;
            let extra = read_bytes(buf, pos, xlen)?.to_vec();
            items.push(ShaderRecord {
                name_raw,
                ver_byte,
                payload,
                inline_hash,
                meta_0x90,
                extra,
                orig_key: None,
                pc_hash: 0,
                pc_stage: None,
                is_rect_gs: false,
            });
        }
        tables[ti] = items;
    }
    Ok(tables)
}

fn parse_sgd5_file(buf: &[u8], table_start: usize, label: &str) -> Result<Sgd5File> {
    let header_bytes = buf[..table_start].to_vec();
    let mut pos = table_start;
    let tables = parse_shader_tables(buf, &mut pos, true)
        .with_context(|| format!("parsing {label} shader tables"))?;
    let neff = read_u32(buf, &mut pos)? as usize;
    let mut effects = Vec::with_capacity(neff);
    for ei in 0..neff {
        let nl = read_bytes(buf, &mut pos, 1)?[0] as usize;
        let name_raw = read_bytes(buf, &mut pos, nl)?.to_vec();
        let n_unk = read_u32(buf, &mut pos)?;
        let mut etabs: [Vec<u32>; 6] = Default::default();
        for ti in 0..6 {
            let c = read_u32(buf, &mut pos)? as usize;
            let mut arr = Vec::with_capacity(c);
            for _ in 0..c {
                arr.push(read_u32(buf, &mut pos)?);
            }
            etabs[ti] = arr;
        }
        let mid_start = pos;
        read_bytes(buf, &mut pos, 0x48 + 8)?;
        let n_rast = read_u32(buf, &mut pos)? as usize;
        read_bytes(buf, &mut pos, n_rast * 0x10)?;
        let n_ds = read_u32(buf, &mut pos)? as usize;
        read_bytes(buf, &mut pos, n_ds * 0x18)?;
        let n_bl = read_u32(buf, &mut pos)? as usize;
        read_bytes(buf, &mut pos, n_bl * 0x44)?;
        let n_sp = read_u32(buf, &mut pos)? as usize;
        read_bytes(buf, &mut pos, n_sp * 0x24)?;
        let mid_pre_tech = buf[mid_start..pos].to_vec();

        let n_tech = read_u32(buf, &mut pos)? as usize;
        let mut techs = Vec::with_capacity(n_tech);
        for _ in 0..n_tech {
            techs.push(read_u32(buf, &mut pos)?);
        }

        let n_pass = read_u32(buf, &mut pos)? as usize;
        let mut passes = Vec::with_capacity(n_pass);
        for _ in 0..n_pass {
            let mut p = [0u8; 0x18];
            p.copy_from_slice(read_bytes(buf, &mut pos, 0x18)?);
            passes.push(p);
        }

        let after_start = pos;
        let n_pe = read_u32(buf, &mut pos)? as usize;
        read_bytes(buf, &mut pos, n_pe * 4)?;
        let n_s1 = read_u32(buf, &mut pos)?;
        let s1_sz = if n_s1 != 0x8000_0000 {
            read_bytes(buf, &mut pos, n_s1 as usize)?;
            n_s1 as usize
        } else {
            0
        };
        let n_s2 = read_u32(buf, &mut pos)? as usize;
        read_bytes(buf, &mut pos, n_s2)?;
        let n_s3 = read_u32(buf, &mut pos)? as usize;
        read_bytes(buf, &mut pos, n_s3)?;
        let pf = read_u32(buf, &mut pos)?;
        let n_p = (pf & 0x00FF_FFFF) as usize;
        let mut param_bytes = 0usize;
        for _ in 0..n_p {
            let sz_p = read_u32(buf, &mut pos)?;
            if sz_p == 0x8000_0000 {
                read_bytes(buf, &mut pos, 4)?;
            } else {
                read_bytes(buf, &mut pos, sz_p as usize)?;
                param_bytes += sz_p as usize;
            }
        }
        let after_pre_end = buf[after_start..pos].to_vec();
        let n_end = read_u32(buf, &mut pos)? as usize;
        let end_bytes = read_bytes(buf, &mut pos, n_end)?.to_vec();

        let eff = EffectRecord {
            name_raw,
            n_unk,
            etabs,
            mid_pre_tech,
            techs,
            passes,
            after_pre_end,
            end_bytes,
            arena_pe_s123: n_pe * 4 + s1_sz + n_s2 + n_s3,
            arena_n_params: n_p,
            arena_param_bytes: param_bytes,
        };
        ensure!(
            eff.expected_n_unk() == eff.n_unk as usize,
            "{label} effect[{ei}]={} n_unk mismatch: file={} != calc={}",
            String::from_utf8_lossy(&eff.name_raw),
            eff.n_unk,
            eff.expected_n_unk()
        );
        effects.push(eff);
    }
    let trailer_bytes = buf[pos..].to_vec();
    ensure!(
        trailer_bytes == [1, 0, 0, 0, 0],
        "{label}: unexpected trailer len={} bytes={trailer_bytes:02x?}",
        trailer_bytes.len()
    );
    Ok(Sgd5File {
        header_bytes,
        tables,
        effects,
        trailer_bytes,
        has_inline_hash: true,
    })
}

fn serialize_shader_tables(out: &mut Vec<u8>, tables: &[Vec<ShaderRecord>; 6], has_inline_hash: bool) {
    for items in tables {
        out.extend_from_slice(&(items.len() as u32).to_le_bytes());
        for sh in items {
            out.push(sh.name_raw.len() as u8);
            out.extend_from_slice(&sh.name_raw);
            out.push(sh.ver_byte);
            out.extend_from_slice(&(sh.payload.len() as u32).to_le_bytes());
            out.extend_from_slice(&sh.payload);
            if has_inline_hash {
                out.extend_from_slice(&sh.pc_hash.to_le_bytes());
            }
            out.extend_from_slice(&sh.meta_0x90);
            assert!(
                sh.extra.len() >= 9,
                "shader {} has extra.len()={} < 9 (0x0247fc20(0) returns NULL and 0x0247ec49 asserts!)",
                String::from_utf8_lossy(&sh.name_raw),
                sh.extra.len()
            );
            out.extend_from_slice(&(sh.extra.len() as u32).to_le_bytes());
            out.extend_from_slice(&sh.extra);
        }
    }
}

fn serialize_sgd5_file(f: &Sgd5File) -> Vec<u8> {
    let mut out = Vec::with_capacity(f.header_bytes.len() + 1024 * 1024);
    out.extend_from_slice(&f.header_bytes);
    serialize_shader_tables(&mut out, &f.tables, f.has_inline_hash);
    out.extend_from_slice(&(f.effects.len() as u32).to_le_bytes());
    for eff in &f.effects {
        out.push(eff.name_raw.len() as u8);
        out.extend_from_slice(&eff.name_raw);
        out.extend_from_slice(&eff.n_unk.to_le_bytes());
        for t in &eff.etabs {
            out.extend_from_slice(&(t.len() as u32).to_le_bytes());
            for &gidx in t {
                out.extend_from_slice(&gidx.to_le_bytes());
            }
        }
        out.extend_from_slice(&eff.mid_pre_tech);
        out.extend_from_slice(&(eff.techs.len() as u32).to_le_bytes());
        for &tv in &eff.techs {
            out.extend_from_slice(&tv.to_le_bytes());
        }
        out.extend_from_slice(&(eff.passes.len() as u32).to_le_bytes());
        for p in &eff.passes {
            out.extend_from_slice(p);
        }
        out.extend_from_slice(&eff.after_pre_end);
        out.extend_from_slice(&(eff.end_bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(&eff.end_bytes);
    }
    out.extend_from_slice(&f.trailer_bytes);
    out
}

// =============================================================================
// Manifest reader (gzipped 14-column TSV)
// =============================================================================

struct ManifestInfo {
    rect_vs: FxHashSet<[u8; 16]>,
    nonrect_vs: FxHashSet<[u8; 16]>,
    gfx_combos: FxHashSet<[Option<[u8; 16]>; 5]>,
    total_rows: usize,
}

fn read_manifest_gz(path: &Path) -> Result<ManifestInfo> {
    let gz = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let text = if path.extension().and_then(|s| s.to_str()) == Some("gz") {
        // Determine uncompressed size from gzip trailer? Trailer is mod 2^32, so grow dynamically.
        let mut cap = (gz.len() * 8).max(16 * 1024 * 1024);
        loop {
            let mut out = vec![0u8; cap];
            let cfg = zlib_rs::InflateConfig { window_bits: 15 + 16 };
            let (slice, rc) = zlib_rs::decompress_slice(&mut out, &gz, cfg);
            if rc == zlib_rs::ReturnCode::Ok {
                let n = slice.len();
                out.truncate(n);
                break String::from_utf8(out).context("manifest UTF-8")?;
            } else if rc == zlib_rs::ReturnCode::BufError && cap < 256 * 1024 * 1024 {
                cap *= 2;
            } else {
                bail!("gzip inflate failed for {}: {rc:?}", path.display());
            }
        }
    } else {
        String::from_utf8(gz).context("manifest UTF-8")?
    };

    let mut rect_vs = FxHashSet::default();
    let mut nonrect_vs = FxHashSet::default();
    let mut gfx_combos = FxHashSet::default();
    let mut total_rows = 0usize;

    for line in text.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 9 {
            continue;
        }
        total_rows += 1;
        let topo: u32 = cols[8].parse().unwrap_or(0);
        let mut stages: [Option<[u8; 16]>; 5] = [None; 5]; // [VS/MS, PS, GS, HS, DS]
        for tok in cols[1].split(',') {
            if let Some((st_s, kh)) = tok.split_once(':') {
                let st: u8 = st_s.parse().unwrap_or(255);
                if kh.len() != 32 {
                    continue;
                }
                let k = decode_hex16(kh)?;
                match st {
                    0 => {
                        stages[0] = Some(k);
                        if topo == 19 {
                            rect_vs.insert(k);
                        } else {
                            nonrect_vs.insert(k);
                        }
                    }
                    3 => stages[0] = Some(k),
                    1 => stages[1] = Some(k),
                    4 => stages[2] = Some(k),
                    6 => stages[3] = Some(k),
                    5 | 7 => stages[4] = Some(k),
                    _ => {}
                }
            }
        }
        gfx_combos.insert(stages);
    }

    Ok(ManifestInfo {
        rect_vs,
        nonrect_vs,
        gfx_combos,
        total_rows,
    })
}

// =============================================================================
// Offline PC RTS0 serialization + G6PR builder
// =============================================================================

struct Rts0Pool {
    by_key: FxHashMap<[u8; 32], u32>,
    blobs: Vec<Vec<u8>>,
}

impl Rts0Pool {
    fn new() -> Self {
        Self { by_key: FxHashMap::default(), blobs: Vec::new() }
    }

    fn get_or_build(
        &mut self,
        stages: &[G6dxShader<'_>],
        allow_ia: bool,
    ) -> Result<(u32, [u8; MAX_ROOT_SRVS])> {
        let mut views: Vec<(u8, u8)> = Vec::new();
        for sh in stages {
            for &r in sh.root_cbvs {
                views.push((r, 0));
            }
            for &r in sh.root_srvs {
                views.push((r, 1));
            }
            for &r in sh.root_uavs {
                views.push((r, 2));
            }
        }
        views.sort_unstable();
        views.dedup();
        ensure!(
            views.len() <= MAX_ROOT_SRVS,
            "merged root views {} exceeds inline PcProgram capacity {}",
            views.len(),
            MAX_ROOT_SRVS
        );
        let mut root_srv_slots = [0xFFu8; MAX_ROOT_SRVS];
        for (i, &(slot, kind)) in views.iter().enumerate() {
            ensure!(
                kind == 1,
                "unexpected non-SRV root descriptor kind={kind} slot={slot} (PcProgram 6B inline assumes SRV only)"
            );
            root_srv_slots[i] = slot;
        }

        let mut hasher = blake3::Hasher::new();
        hasher.update(&[u8::from(allow_ia), stages.len() as u8]);
        for sh in stages {
            hasher.update(&[sh.stage]);
            ensure!(
                u32::from(sh.user_data_dwords) <= PC_ROOT_WORDS,
                "PC b0 overflow stage={} words={}",
                sh.stage,
                sh.user_data_dwords
            );
        }
        hasher.update(&(views.len() as u32).to_le_bytes());
        for &(slot, kind) in &views {
            hasher.update(&[slot, kind]);
        }
        for sh in stages {
            hasher.update(&[sh.stage]);
            hasher.update(&(sh.static_samplers.len() as u32).to_le_bytes());
            for s in &sh.static_samplers {
                hasher.update(&s.raw40);
            }
        }
        let rs_key = *hasher.finalize().as_bytes();
        if let Some(&idx) = self.by_key.get(&rs_key) {
            return Ok((idx, root_srv_slots));
        }

        let mut params: Vec<D3D12_ROOT_PARAMETER1> = Vec::with_capacity(1 + views.len());
        params.push(D3D12_ROOT_PARAMETER1 {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                Constants: D3D12_ROOT_CONSTANTS {
                    ShaderRegister: 0,
                    RegisterSpace: USER_DATA_SPACE,
                    Num32BitValues: PC_ROOT_WORDS,
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        });
        for &(slot, kind) in &views {
            params.push(D3D12_ROOT_PARAMETER1 {
                ParameterType: match kind {
                    1 => D3D12_ROOT_PARAMETER_TYPE_SRV,
                    2 => D3D12_ROOT_PARAMETER_TYPE_UAV,
                    _ => D3D12_ROOT_PARAMETER_TYPE_CBV,
                },
                Anonymous: D3D12_ROOT_PARAMETER1_0 {
                    Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                        ShaderRegister: slot as u32,
                        RegisterSpace: ROOT_CBV_SPACE,
                        Flags: D3D12_ROOT_DESCRIPTOR_FLAG_NONE,
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            });
        }

        let mut samplers = Vec::new();
        for sh in stages {
            let vis = match sh.stage {
                0 => D3D12_SHADER_VISIBILITY_VERTEX,
                1 => D3D12_SHADER_VISIBILITY_PIXEL,
                3 => D3D12_SHADER_VISIBILITY_MESH,
                7 => D3D12_SHADER_VISIBILITY_AMPLIFICATION,
                _ => D3D12_SHADER_VISIBILITY_ALL,
            };
            for (n, s) in sh.static_samplers.iter().enumerate() {
                samplers.push(D3D12_STATIC_SAMPLER_DESC {
                    Filter: D3D12_FILTER(s.filter as i32),
                    AddressU: D3D12_TEXTURE_ADDRESS_MODE(s.address[0] as i32),
                    AddressV: D3D12_TEXTURE_ADDRESS_MODE(s.address[1] as i32),
                    AddressW: D3D12_TEXTURE_ADDRESS_MODE(s.address[2] as i32),
                    MipLODBias: s.mip_lod_bias,
                    MaxAnisotropy: s.max_anisotropy,
                    ComparisonFunc: D3D12_COMPARISON_FUNC(s.comparison as i32),
                    BorderColor: D3D12_STATIC_BORDER_COLOR(s.border as i32),
                    MinLOD: s.min_lod,
                    MaxLOD: s.max_lod,
                    ShaderRegister: n as u32,
                    RegisterSpace: SAMPLER_SPACE,
                    ShaderVisibility: vis,
                });
            }
        }

        let mut rs_flags = D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED
            | D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED;
        if allow_ia {
            rs_flags |= D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT;
        }
        let desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
            Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
            Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
                Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                    NumParameters: params.len() as u32,
                    pParameters: params.as_ptr(),
                    NumStaticSamplers: samplers.len() as u32,
                    pStaticSamplers: samplers.as_ptr(),
                    Flags: rs_flags,
                },
            },
        };
        let bytes = unsafe {
            let mut blob: Option<ID3DBlob> = None;
            let mut err: Option<ID3DBlob> = None;
            let res = D3D12SerializeVersionedRootSignature(&desc, &mut blob, Some(&mut err));
            if self.blobs.is_empty() || res.is_err() {
                if let Some(core_path) = query_loaded_d3d12_core_path() {
                    println!("  D3D12Core: {core_path}");
                }
            }
            if let Err(e) = res {
                let msg = err.as_ref().map(|b| {
                    let s = std::slice::from_raw_parts(b.GetBufferPointer().cast::<u8>(), b.GetBufferSize());
                    String::from_utf8_lossy(s).into_owned()
                });
                let core_path = query_loaded_d3d12_core_path().unwrap_or_else(|| "<not loaded>".to_string());
                bail!("D3D12SerializeVersionedRootSignature failed: {e:?} msg={msg:?} d3d12_core={core_path}");
            }
            let blob = blob.context("null serialized root signature blob")?;
            std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize()).to_vec()
        };
        ensure!(extract_dxbc_part(&bytes, b"RTS0").is_some(), "serialized RS missing RTS0 part");

        let idx = self.blobs.len() as u32;
        self.blobs.push(bytes);
        self.by_key.insert(rs_key, idx);
        Ok((idx, root_srv_slots))
    }
}

fn build_g6pr_section(
    wave: u32,
    rts0_blobs: &[Vec<u8>],
    gfx_entries: &mut [g6pr::G6prProgEntry],
    comp_entries: &mut [g6pr::G6prProgEntry],
    t2_ps_dxil: &[u8],
    t2_samp0: &[u8; 40],
    t1_ps_dxil: &[u8],
) -> Vec<u8> {
    gfx_entries.sort_unstable_by_key(|e| e.hash);
    comp_entries.sort_unstable_by_key(|e| e.hash);

    let rts0_tbl_off = g6pr::G6PR_HEADER_LEN;
    let gfx_tbl_off = rts0_tbl_off + rts0_blobs.len() * g6pr::G6PR_RTS0_ENTRY_LEN;
    let comp_tbl_off = gfx_tbl_off + gfx_entries.len() * g6pr::G6PR_PROG_ENTRY_LEN;
    let mut data_off = (comp_tbl_off + comp_entries.len() * g6pr::G6PR_PROG_ENTRY_LEN + 15) & !15;

    let mut rts0_offs = Vec::with_capacity(rts0_blobs.len());
    for b in rts0_blobs {
        rts0_offs.push(data_off);
        data_off = (data_off + b.len() + 15) & !15;
    }
    let t2_ps_off = data_off;
    let t2_ps_len = t2_ps_dxil.len();
    let t1_ps_off = (t2_ps_off + t2_ps_len + 15) & !15;
    let t1_ps_len = t1_ps_dxil.len();
    let total_len = (t1_ps_off + t1_ps_len + 15) & !15;

    let mut out = vec![0u8; total_len];
    // Header (112 B)
    out[0..4].copy_from_slice(g6pr::G6PR_MAGIC);
    out[4..8].copy_from_slice(&g6pr::G6PR_VERSION.to_le_bytes());
    out[8..12].copy_from_slice(&wave.to_le_bytes());
    out[12..16].copy_from_slice(&(rts0_blobs.len() as u32).to_le_bytes());
    out[16..20].copy_from_slice(&(gfx_entries.len() as u32).to_le_bytes());
    out[20..24].copy_from_slice(&(comp_entries.len() as u32).to_le_bytes());
    out[24..32].copy_from_slice(&(rts0_tbl_off as u64).to_le_bytes());
    out[32..40].copy_from_slice(&(gfx_tbl_off as u64).to_le_bytes());
    out[40..48].copy_from_slice(&(comp_tbl_off as u64).to_le_bytes());
    out[48..56].copy_from_slice(&(t2_ps_off as u64).to_le_bytes());
    out[56..60].copy_from_slice(&(t2_ps_len as u32).to_le_bytes());
    out[60..64].copy_from_slice(&(t1_ps_len as u32).to_le_bytes());
    out[64..104].copy_from_slice(t2_samp0);
    out[104..112].copy_from_slice(&(t1_ps_off as u64).to_le_bytes());

    for (i, (&off, b)) in rts0_offs.iter().zip(rts0_blobs).enumerate() {
        let eo = rts0_tbl_off + i * g6pr::G6PR_RTS0_ENTRY_LEN;
        out[eo..eo + 8].copy_from_slice(&(off as u64).to_le_bytes());
        out[eo + 8..eo + 12].copy_from_slice(&(b.len() as u32).to_le_bytes());
        out[off..off + b.len()].copy_from_slice(b);
    }
    let write_progs = |out: &mut [u8], base: usize, entries: &[g6pr::G6prProgEntry]| {
        for (i, e) in entries.iter().enumerate() {
            let eo = base + i * g6pr::G6PR_PROG_ENTRY_LEN;
            out[eo..eo + 8].copy_from_slice(&e.hash.to_le_bytes());
            out[eo + 8..eo + 12].copy_from_slice(&e.rts0_idx.to_le_bytes());
            out[eo + 12..eo + 18].copy_from_slice(&e.root_srv_slots[..6]);
            let has_7th = e.root_srv_slots[6] != 0xFF;
            out[eo + 18] = e.flags | (u8::from(has_7th) * g6pr::G6PR_FLAG_HAS_7TH_SRV);
            out[eo + 19] = if has_7th { e.root_srv_slots[6] } else { 0 };
        }
    };
    write_progs(&mut out, gfx_tbl_off, gfx_entries);
    write_progs(&mut out, comp_tbl_off, comp_entries);
    out[t2_ps_off..t2_ps_off + t2_ps_len].copy_from_slice(t2_ps_dxil);
    out[t1_ps_off..t1_ps_off + t1_ps_len].copy_from_slice(t1_ps_dxil);
    out
}

fn replace_sgd5_shaders(
    sgd: &mut Sgd5File,
    label: &str,
    pak: &G6dxLayeredPack,
    rect_vs: &FxHashSet<[u8; 16]>,
    shared_rect_vs: &FxHashSet<[u8; 16]>,
    level: i32,
) -> Result<(usize, usize)> {
    let mut replaced = 0usize;
    let mut override_hits = 0usize;
    let mut rect_gs_added = 0usize;
    let mut rect_passes_patched = 0usize;
    let mut shared_passes_split = 0usize;
    // Map unique OSG1 hash -> global t2 index in this SGD5 file
    let mut osg1_to_t2: FxHashMap<[u8; 16], u32> = FxHashMap::default();
    // Map global t0 index -> global t2 RectList GS index
    let mut t0_to_rect_t2: FxHashMap<u32, u32> = FxHashMap::default();
    // Global t0 indices whose VS appears in BOTH RectList (19) and non-RectList (3) manifest rows.
    let mut t0_shared_rect: FxHashSet<u32> = FxHashSet::default();

    let orig_lens: [usize; 6] = std::array::from_fn(|ti| sgd.tables[ti].len());
    for ti in 0..6 {
        let len = orig_lens[ti];
        for j in 0..len {
            let sh = &mut sgd.tables[ti][j];
            if sh.is_rect_gs {
                continue;
            }
            let xbox_dxbc = unpack_shader_payload(&sh.payload)
                .with_context(|| format!("{label} t{ti}[{j}]"))?;
            let key = parse_dxbc_key(&xbox_dxbc)?;
            let (pc, from_override) = pak.lookup_with_source(&key).with_context(|| {
                format!(
                    "missing PC DXIL in G6DX pack for {label} t{ti}[{j}] key={} name={}",
                    key.iter().map(|b| format!("{b:02x}")).collect::<String>(),
                    String::from_utf8_lossy(&sh.name_raw)
                )
            })?;
            if from_override {
                override_hits += 1;
            }
            ensure!(extract_dxbc_part(pc.dxil, b"PRIV").is_none(), "PC DXIL still contains PRIV!");
            let new_payload = frame_sgd5_deflate(pc.dxil, level)?;
            // Use RAGE's exact `0x0247f78b..0x0247f7d5` hash (`payload + meta_0x90 + extra`) for
            // SGD0/SGD2 too! Hashing only `pc.dxil` causes 2,593+ cross-binding collisions in
            // RAGE's global shader dedup table (`0x0247f7da` / `[rip+0x51560c3]`), e.g.
            // `CS_InitBatchCullDispatchArgs` colliding with `CS_ClearComputeListCount`.
            sh.pc_hash = cityhash::rage_embedded_shader_hash(&new_payload, &sh.meta_0x90, &sh.extra);
            sh.payload = new_payload;
            sh.orig_key = Some(key);
            sh.pc_stage = Some(pc.stage);
            replaced += 1;

            if ti == 0 && pc.stage == 0 && rect_vs.contains(&key) {
                let (osg1_h, gs_dxil) = pak.rect_list_gs_for_vs(pc.dxil).with_context(|| {
                    format!(
                        "missing precompiled rect_list_gs for {label} t0[{j}] name={}",
                        String::from_utf8_lossy(&sh.name_raw)
                    )
                })?;
                let gidx = if let Some(&g) = osg1_to_t2.get(&osg1_h) {
                    g
                } else {
                    let g = sgd.tables[2].len() as u32;
                    let gs_payload = frame_sgd5_deflate(gs_dxil, level)?;
                    let gs_meta = [0u8; 0x90];
                    // Empty 9-byte reflection header matching real zero-binding SGD0 shaders
                    // (`[u16 count=0, u16=0, u16=0, u16 size=9, u8=0]`); `xlen=0` causes
                    // RAGE `0x0247fc20(0)` to return NULL and assert at `0x0247ec49`.
                    let gs_extra = vec![0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x09, 0x00, 0x00];
                    let gs_hash = cityhash::rage_embedded_shader_hash(&gs_payload, &gs_meta, &gs_extra);
                    let mut gs_name = format!(
                        "GS_RectList_{:02x}{:02x}{:02x}{:02x}\0",
                        osg1_h[0], osg1_h[1], osg1_h[2], osg1_h[3]
                    )
                    .into_bytes();
                    gs_name.shrink_to_fit();
                    sgd.tables[2].push(ShaderRecord {
                        name_raw: gs_name,
                        ver_byte: 50,
                        payload: gs_payload,
                        inline_hash: sgd.has_inline_hash.then_some(gs_hash),
                        meta_0x90: gs_meta,
                        extra: gs_extra,
                        orig_key: None,
                        pc_hash: gs_hash,
                        pc_stage: Some(4),
                        is_rect_gs: true,
                    });
                    osg1_to_t2.insert(osg1_h, g);
                    rect_gs_added += 1;
                    g
                };
                t0_to_rect_t2.insert(j as u32, gidx);
                if shared_rect_vs.contains(&key) {
                    t0_shared_rect.insert(j as u32);
                }
            }
        }
    }

    // Helper closure: ensure `gs_gidx` is present in `eff.etabs[2]` and return its 1-based local index.
    let ensure_local_gs = |eff: &mut EffectRecord,
                           local_gs_map: &mut FxHashMap<u32, u8>,
                           gs_gidx: u32|
     -> Result<u8> {
        if let Some(&li) = local_gs_map.get(&gs_gidx) {
            return Ok(li);
        }
        if let Some(pos) = eff.etabs[2].iter().position(|&x| x == gs_gidx) {
            let li = (pos + 1) as u8;
            local_gs_map.insert(gs_gidx, li);
            return Ok(li);
        }
        eff.etabs[2].push(gs_gidx);
        eff.n_unk = eff.n_unk.checked_add(8).with_context(|| {
            format!(
                "{label} effect={} n_unk overflow",
                String::from_utf8_lossy(&eff.name_raw)
            )
        })?;
        ensure!(
            eff.etabs[2].len() <= 254,
            "{label} effect={} t2 exceeds u8 limit 254",
            String::from_utf8_lossy(&eff.name_raw)
        );
        let li = eff.etabs[2].len() as u8;
        local_gs_map.insert(gs_gidx, li);
        Ok(li)
    };

    // Patch Effects & Passes for RectList VS:
    // - Exclusive RectList VS (94 VS / 402 passes): bake `GS_RectList_*` in place.
    // - Shared RectList+non-RectList VS (`SGD2 im` pass 97 / tech 96 `default_pos_cpv_tex`):
    //   leave original `pass[97]` WITHOUT GS (pure ordinary triangles for `0x029e3220`) and
    //   append a dedicated RectList `pass[154]` + `tech[117]` (`default_pos_cpv_tex_rect`)
    //   with `GS_RectList_9228a971` for the sole RectList caller `0x00125ba0` (`0x00126238`).
    for eff in &mut sgd.effects {
        let mut local_gs_map: FxHashMap<u32, u8> = FxHashMap::default();
        let orig_pass_count = eff.passes.len();
        let eff_name = String::from_utf8_lossy(
            eff.name_raw.strip_suffix(b"\0").unwrap_or(&eff.name_raw),
        )
        .into_owned();
        let mut shared_splits: Vec<(usize, u8)> = Vec::new();
        for pass_idx in 0..orig_pass_count {
            let pass = eff.passes[pass_idx];
            if pass[5] != 0 || pass[0] == 0 {
                continue;
            }
            let vs_li = (pass[0] - 1) as usize;
            let Some(&vs_gidx) = eff.etabs[0].get(vs_li) else {
                continue;
            };
            let Some(&gs_gidx) = t0_to_rect_t2.get(&vs_gidx) else {
                continue;
            };
            ensure!(
                pass[2] == 0,
                "{label} effect={eff_name} pass[{pass_idx}] already has GS on RectList VS gidx={vs_gidx}"
            );
            let gs_local = ensure_local_gs(eff, &mut local_gs_map, gs_gidx)?;
            if t0_shared_rect.contains(&vs_gidx) {
                ensure!(
                    label == "SGD2" && eff_name == "im" && pass_idx == 97,
                    "unexpected shared RectList+non-RectList VS in {label} effect={eff_name} pass[{pass_idx}]"
                );
                shared_splits.push((pass_idx, gs_local));
            } else {
                eff.passes[pass_idx][2] = gs_local;
                rect_passes_patched += 1;
            }
        }
        for (src_pass_idx, gs_local) in shared_splits {
            // Confirm `pass[97]` stays GS-free and append dedicated `pass[154]` + `tech[117]`.
            ensure!(eff.passes[src_pass_idx][2] == 0, "shared pass must remain GS-free");
            let new_pass_idx = eff.passes.len();
            ensure!(
                new_pass_idx == 154 && new_pass_idx <= 0x1ff,
                "expected SGD2 im new pass index 154, got {new_pass_idx}"
            );
            let mut rect_pass = eff.passes[src_pass_idx];
            rect_pass[2] = gs_local;
            // `pass[0x10..0x12]` stores a u16 byte offset from `&pass[i]` to its `pe_vals` record
            // (`0x0247ca5a`: `r10 = &pass[i] + u16(pass[i][0x10..0x12]) + 4`, where `pe_vals`
            // immediately follows `passes[n_pass]` in the arena). Appending 1 pass shifts
            // `&pe_vals[0]` forward by `+0x18` bytes: bump every existing pass's offset by `+0x18`
            // and rebase `pass[new_pass_idx]` to point at `pass[src_pass_idx]`'s exact `pe_vals` record.
            for p in &mut eff.passes {
                let old_off = u16::from_le_bytes([p[0x10], p[0x11]]);
                let new_off = old_off
                    .checked_add(0x18)
                    .context("pass pe_vals u16 offset overflow on shared pass split")?;
                p[0x10..0x12].copy_from_slice(&new_off.to_le_bytes());
            }
            let src_new_off = u16::from_le_bytes([eff.passes[src_pass_idx][0x10], eff.passes[src_pass_idx][0x11]]);
            let delta_bytes = u16::try_from((new_pass_idx - src_pass_idx) * 0x18)
                .context("pass delta overflow")?;
            let rect_off = src_new_off
                .checked_sub(delta_bytes)
                .context("new pass pe_vals u16 offset underflow")?;
            rect_pass[0x10..0x12].copy_from_slice(&rect_off.to_le_bytes());
            eff.passes.push(rect_pass);

            let new_tech_idx = eff.techs.len();
            ensure!(
                new_tech_idx == 117 && new_tech_idx <= 254,
                "expected SGD2 im new tech index 117, got {new_tech_idx}"
            );
            let name_off = eff.end_bytes.len();
            let rect_tech_name = b"default_pos_cpv_tex_rect\0";
            ensure!(
                name_off <= 0x7fff,
                "SGD2 im end_bytes offset {name_off:#x} exceeds 15-bit tech name_off field"
            );
            eff.end_bytes.extend_from_slice(rect_tech_name);
            let tech_u32 = (1u32 << 24)
                | (((new_pass_idx as u32) & 0x1ff) << 15)
                | ((name_off as u32) & 0x7fff);
            eff.techs.push(tech_u32);
            // Arena delta: +8 (techs + joaat_hashes), +32 (pass 24B + GraphicsProgram* 8B), +25 (end_bytes).
            // All pre-params additions (+8, +32) are multiples of 8, preserving param alignment.
            let delta = 8u32 + 32u32 + rect_tech_name.len() as u32;
            eff.n_unk = eff.n_unk.checked_add(delta).context("n_unk overflow on shared pass split")?;
            shared_passes_split += 1;
            println!(
                "  {label} effect={eff_name}: split shared pass[{src_pass_idx}] (tech[96]='default_pos_cpv_tex', GS=none) -> pass[{new_pass_idx}] (tech[{new_tech_idx}]='default_pos_cpv_tex_rect', GS=local#{gs_local})"
            );
        }
        ensure!(
            eff.expected_n_unk() == eff.n_unk as usize,
            "{label} effect={eff_name} post-patch n_unk mismatch: {} != {}",
            eff.n_unk,
            eff.expected_n_unk()
        );
    }
    println!(
        "  {label}: replaced {replaced} shaders with PC DXIL (override_hits={override_hits}), added {rect_gs_added} RectList GS (t2={}), patched {rect_passes_patched} exclusive passes, split {shared_passes_split} shared passes",
        sgd.tables[2].len()
    );
    Ok((replaced, rect_passes_patched + shared_passes_split))
}

fn cook_embedded_sh_blob(
    exe_bytes: &[u8],
    file_off: usize,
    len: usize,
    label: &str,
    pak: &G6dxLayeredPack,
    level: i32,
) -> Result<(Vec<u8>, [Vec<ShaderRecord>; 6])> {
    let buf = &exe_bytes[file_off..file_off + len];
    ensure!(&buf[0..4] == b"Sh\x06\x01", "{label}: invalid Sh\\x06\\x01 magic");
    let header = buf[0..8].to_vec();
    let mut pos = 8usize;
    let mut tables = parse_shader_tables(buf, &mut pos, false)
        .with_context(|| format!("parsing {label}"))?;
    let tail = buf[pos..].to_vec();

    let mut replaced = 0usize;
    for ti in 0..6 {
        for sh in &mut tables[ti] {
            let xbox_dxbc = unpack_shader_payload(&sh.payload)?;
            let key = parse_dxbc_key(&xbox_dxbc)?;
            let pc = pak.lookup(&key).with_context(|| {
                format!(
                    "missing PC DXIL for embedded {label} name={} key={}",
                    String::from_utf8_lossy(&sh.name_raw),
                    key.iter().map(|b| format!("{b:02x}")).collect::<String>()
                )
            })?;
            ensure!(extract_dxbc_part(pc.dxil, b"PRIV").is_none(), "embedded PC DXIL has PRIV!");
            let new_payload = frame_sgd5_deflate(pc.dxil, level)?;
            sh.pc_hash = cityhash::rage_embedded_shader_hash(&new_payload, &sh.meta_0x90, &sh.extra);
            sh.payload = new_payload;
            sh.orig_key = Some(key);
            sh.pc_stage = Some(pc.stage);
            replaced += 1;
        }
    }
    let mut out = Vec::with_capacity(len * 2);
    out.extend_from_slice(&header);
    serialize_shader_tables(&mut out, &tables, false);
    out.extend_from_slice(&tail);
    println!("  {label}: replaced {replaced} embedded shaders ({len} B -> {} B)", out.len());
    Ok((out, tables))
}

fn register_gfx_prog(
    prog_hash: u64,
    stages: &[G6dxShader<'_>],
    rts0_pool: &mut Rts0Pool,
    gfx_map: &mut FxHashMap<u64, g6pr::G6prProgEntry>,
) -> Result<()> {
    let has_mesh = stages.iter().any(|sh| sh.stage == 3);
    let allow_ia = !has_mesh;
    let (rts0_idx, root_srv_slots) = rts0_pool.get_or_build(stages, allow_ia)?;
    let flags = (u8::from(has_mesh) * g6pr::G6PR_FLAG_HAS_MESH)
        | (u8::from(allow_ia) * g6pr::G6PR_FLAG_ALLOW_IA)
        | (u8::from(root_srv_slots[6] != 0xFF) * g6pr::G6PR_FLAG_HAS_7TH_SRV);
    let entry = g6pr::G6prProgEntry {
        hash: prog_hash,
        rts0_idx,
        root_srv_slots,
        flags,
    };
    if let Some(prev) = gfx_map.get(&prog_hash) {
        ensure!(
            prev.rts0_idx == entry.rts0_idx
                && prev.root_srv_slots == entry.root_srv_slots
                && prev.flags == entry.flags,
            "G6PR gfx prog_hash collision {prog_hash:#018x}: prev=({},{:?},{}) new=({},{:?},{})",
            prev.rts0_idx, prev.root_srv_slots, prev.flags, entry.rts0_idx, entry.root_srv_slots, entry.flags
        );
    } else {
        gfx_map.insert(prog_hash, entry);
    }
    Ok(())
}

/// Canonical 16-byte DXBC key of `deferred_to_gbuffer_fill:CS_2GBufFixupAndClearTemp`.
const KEY_CS_2GBUF_FIXUP: [u8; 16] = [
    0x85, 0xbc, 0xfd, 0x27, 0x11, 0x91, 0x9d, 0x28,
    0x31, 0xbd, 0x35, 0x4e, 0x7b, 0x15, 0x96, 0x31,
];

fn register_comp_prog(
    cs_hash: u64,
    orig_key: [u8; 16],
    sh: G6dxShader<'_>,
    rts0_pool: &mut Rts0Pool,
    comp_map: &mut FxHashMap<u64, g6pr::G6prProgEntry>,
) -> Result<()> {
    let (rts0_idx, root_srv_slots) = rts0_pool.get_or_build(&[sh], false)?;
    let mut flags = u8::from(root_srv_slots[6] != 0xFF) * g6pr::G6PR_FLAG_HAS_7TH_SRV;
    if orig_key == KEY_CS_2GBUF_FIXUP {
        flags |= g6pr::G6PR_FLAG_GBUF_FIXUP;
    }
    let entry = g6pr::G6prProgEntry {
        hash: cs_hash,
        rts0_idx,
        root_srv_slots,
        flags,
    };
    if let Some(prev) = comp_map.get_mut(&cs_hash) {
        ensure!(
            prev.rts0_idx == entry.rts0_idx && prev.root_srv_slots == entry.root_srv_slots,
            "G6PR comp cs_hash collision {cs_hash:#018x}"
        );
        prev.flags |= entry.flags;
    } else {
        comp_map.insert(cs_hash, entry);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn cook_shaders_rpf(
    orig_shaders_rpf: &Path,
    exe_path: &Path,
    dxil_pak_path: &Path,
    override_pak_path: Option<&Path>,
    emb_dxil_pak: Option<&Path>,
    manifest_gz: &Path,
    dst_rpf: &Path,
    out_sh0: Option<&Path>,
    out_sh1: Option<&Path>,
    zlib_level: i32,
) -> Result<()> {
    ensure!(
        orig_shaders_rpf != dst_rpf && !dst_rpf.exists(),
        "refusing to overwrite existing destination {} (protects NTFS hardlinks!)",
        dst_rpf.display()
    );
    let tfit = Tfit2Context::load_from_exe(exe_path)?;
    let pak = G6dxLayeredPack::load(dxil_pak_path, override_pak_path)?;
    let emb_pak_owned = match emb_dxil_pak {
        Some(p) if p != dxil_pak_path => Some(G6dxLayeredPack::load(p, None)?),
        _ => None,
    };
    let emb_pak = emb_pak_owned.as_ref().unwrap_or(&pak);
    let man = read_manifest_gz(manifest_gz)?;
    let exe_bytes = std::fs::read(exe_path).with_context(|| format!("reading {}", exe_path.display()))?;

    let shared_rect_vs: FxHashSet<[u8; 16]> = man.rect_vs.intersection(&man.nonrect_vs).copied().collect();
    println!(
        "Loaded G6DX wave={} ({} base shaders, {} override shaders), manifest={} rows (rect_vs={}, exclusive_rect_vs={}, shared_rect_vs={})",
        pak.wave(),
        pak.base_len(),
        pak.override_len(),
        man.total_rows,
        man.rect_vs.len(),
        man.rect_vs.len() - shared_rect_vs.len(),
        shared_rect_vs.len()
    );
    for k in &shared_rect_vs {
        let kh: String = k.iter().map(|b| format!("{b:02x}")).collect();
        println!("  R2-03 shared RectList+non-RectList VS key={kh}: splitting into GS-free triangle pass + dedicated RectList GS pass");
    }

    // Read original shaders.rpf TOC + 3 file entries
    let mut src_file = File::open(orig_shaders_rpf)
        .with_context(|| format!("opening {}", orig_shaders_rpf.display()))?;
    let mut hdr = [0u8; 0x40];
    src_file.read_exact(&mut hdr)?;
    ensure!(&hdr[0..4] == RPF9_MAGIC, "not an RPF9 archive");
    let sz1 = u32::from_le_bytes(hdr[4..8].try_into()?) as usize;
    src_file.seek(SeekFrom::Start(0))?;
    let mut toc_raw = vec![0u8; sz1];
    src_file.read_exact(&mut toc_raw)?;
    let mut toc = parse_and_decrypt_toc(&toc_raw, &tfit)?;
    mark_toc_unencrypted(&mut toc);
    let ft = toc.tables.get(&TBL_FILES).copied().context("shaders.rpf missing TBL_FILES")?;
    ensure!(ft.count == 3, "expected 3 entries in shaders.rpf, got {}", ft.count);

    let src_len = src_file.metadata()?.len();
    let mut orig_entries: Vec<(u64, u64, u64, Vec<u8>)> = Vec::with_capacity(3);
    for i in 0..3 {
        let eo = toc.sec5 + ft.offset as usize + i * ft.stride as usize;
        let q0 = u64::from_le_bytes(toc.bytes[eo..eo + 8].try_into()?);
        let q1 = u64::from_le_bytes(toc.bytes[eo + 8..eo + 16].try_into()?);
        let q2 = u64::from_le_bytes(toc.bytes[eo + 16..eo + 24].try_into()?);
        let off = (q0 & 0x00FF_FFFF_FFFF) * 16;
        let flags = q0 >> 40;
        let disk_len = (q1 * 16).min(src_len.saturating_sub(off)) as usize;
        let exact_len = if q2 > 0 && q2 <= disk_len as u64 { q2 as usize } else { disk_len };
        let mut buf = vec![0u8; exact_len];
        src_file.seek(SeekFrom::Start(off))?;
        src_file.read_exact(&mut buf)?;
        println!("  orig entry[{i}]: off={off:#x} flags={flags:#x} q1={q1:#x} q2={q2:#x} -> read={exact_len:#x} head={:?}", &buf[..4]);
        orig_entries.push((flags, q1, q2, buf));
    }

    let sgd_indices: Vec<usize> = orig_entries.iter().enumerate()
        .filter(|(_, e)| e.3.len() > 4 && &e.3[0..4] == b"SGD5")
        .map(|(i, _)| i)
        .collect();
    ensure!(sgd_indices.len() == 2, "expected 2 SGD5 entries in shaders.rpf, got {:?}", sgd_indices);
    let (sgd0_idx, sgd2_idx) = if orig_entries[sgd_indices[0]].3.len() >= orig_entries[sgd_indices[1]].3.len() {
        (sgd_indices[0], sgd_indices[1])
    } else {
        (sgd_indices[1], sgd_indices[0])
    };
    let mut sgd0 = parse_sgd5_file(&orig_entries[sgd0_idx].3, SGD0_TABLE_START, "SGD0")?;
    let mut sgd2 = parse_sgd5_file(&orig_entries[sgd2_idx].3, SGD2_TABLE_START, "SGD2")?;

    replace_sgd5_shaders(&mut sgd0, "SGD0", &pak, &man.rect_vs, &shared_rect_vs, zlib_level)?;
    replace_sgd5_shaders(&mut sgd2, "SGD2", &pak, &man.rect_vs, &shared_rect_vs, zlib_level)?;

    // Also replace EXE-embedded Sh#1 & Sh#2 (always using emb_pak so w64/w32 G6PR both match `.gta6pc`)
    let (sh1_out, sh1_tabs) = cook_embedded_sh_blob(&exe_bytes, SH1_FILE_OFF, SH1_LEN, "Sh#1", emb_pak, zlib_level)?;
    let (sh2_out, sh2_tabs) = cook_embedded_sh_blob(&exe_bytes, SH2_FILE_OFF, SH2_LEN, "Sh#2", emb_pak, zlib_level)?;
    if let Some(p) = out_sh0 {
        if let Some(parent) = p.parent() { std::fs::create_dir_all(parent)?; }
        std::fs::write(p, &sh1_out)?;
    }
    if let Some(p) = out_sh1 {
        if let Some(parent) = p.parent() { std::fs::create_dir_all(parent)?; }
        std::fs::write(p, &sh2_out)?;
    }

    // Build G6PR (all unique PC RTS0 + root_srv_slots[6])
    let mut rts0_pool = Rts0Pool::new();
    let mut gfx_map: FxHashMap<u64, g6pr::G6prProgEntry> = FxHashMap::default();
    let mut comp_map: FxHashMap<u64, g6pr::G6prProgEntry> = FxHashMap::default();
    let mut orig_key_to_pc_hash: FxHashMap<[u8; 16], u64> = FxHashMap::default();

    // Helper: register all passes in one SGD5 file
    for (label, sgd) in [("SGD0", &sgd0), ("SGD2", &sgd2)] {
        for ti in 0..6 {
            for sh in &sgd.tables[ti] {
                if let Some(k) = sh.orig_key {
                    orig_key_to_pc_hash.insert(k, sh.pc_hash);
                }
            }
        }
        for eff in &sgd.effects {
            for pass in &eff.passes {
                if pass[21] != 0xFF {
                    // Check if any pass uses the extra [rdi+0xc88] slot
                    bail!("{label} effect={} has non-FF pass[21]: {:#04x}", String::from_utf8_lossy(&eff.name_raw), pass[21]);
                }
                if pass[5] != 0 {
                    let cs_gidx = eff.etabs[5][(pass[5] - 1) as usize] as usize;
                    let cs = &sgd.tables[5][cs_gidx];
                    let k = cs.orig_key.context("CS missing orig_key")?;
                    let sh = pak.lookup(&k).context("CS missing in pak")?;
                    register_comp_prog(cs.pc_hash, k, sh, &mut rts0_pool, &mut comp_map)?;
                    continue;
                }
                let mut hashes = [None; 5];
                let mut stages: Vec<G6dxShader<'_>> = Vec::with_capacity(5);
                let mut push_stage = |slot_i: usize, ti: usize, li_byte: u8| -> Result<()> {
                    if li_byte == 0 { return Ok(()); }
                    let gidx = eff.etabs[ti][(li_byte - 1) as usize] as usize;
                    let rec = &sgd.tables[ti][gidx];
                    hashes[slot_i] = Some(rec.pc_hash);
                    if !rec.is_rect_gs {
                        let k = rec.orig_key.context("gfx shader missing orig_key")?;
                        let sh = pak.lookup(&k).context("gfx shader missing in pak")?;
                        stages.push(sh);
                    }
                    Ok(())
                };
                push_stage(0, 0, pass[0])?;
                push_stage(1, 1, pass[1])?;
                push_stage(2, 2, pass[2])?;
                push_stage(3, 3, pass[3])?;
                push_stage(4, 4, pass[4])?;
                if stages.is_empty() { continue; }
                let prog_hash = cityhash::rage_gfx_program_hash(hashes);
                register_gfx_prog(prog_hash, &stages, &mut rts0_pool, &mut gfx_map)?;
            }
        }
        // Also ensure every standalone CS in t5 is registered (even if unreferenced by a Pass)
        for cs in &sgd.tables[5] {
            if let Some(k) = cs.orig_key {
                let sh = pak.lookup(&k).context("t5 CS missing in pak")?;
                register_comp_prog(cs.pc_hash, k, sh, &mut rts0_pool, &mut comp_map)?;
            }
        }
    }

    // Register Sh#1 (1 VS x 11 PS + VS alone) & Sh#2 (1 VS x 2 PS + VS alone) using emb_pak
    for tabs in [&sh1_tabs, &sh2_tabs] {
        for vs in &tabs[0] {
            let vk = vs.orig_key.context("emb VS orig_key")?;
            let vsh = emb_pak.lookup(&vk).context("emb VS pak")?;
            orig_key_to_pc_hash.insert(vk, vs.pc_hash);
            let h_only = cityhash::rage_gfx_program_hash([Some(vs.pc_hash), None, None, None, None]);
            register_gfx_prog(h_only, std::slice::from_ref(&vsh), &mut rts0_pool, &mut gfx_map)?;
            for ps in &tabs[1] {
                let pk = ps.orig_key.context("emb PS orig_key")?;
                let psh = emb_pak.lookup(&pk).context("emb PS pak")?;
                orig_key_to_pc_hash.insert(pk, ps.pc_hash);
                let h_pair = cityhash::rage_gfx_program_hash([Some(vs.pc_hash), Some(ps.pc_hash), None, None, None]);
                let pair_vec = vec![
                    G6dxShader {
                        stage: vsh.stage,
                        user_data_dwords: vsh.user_data_dwords,
                        static_samplers: vsh.static_samplers.clone(),
                        root_cbvs: vsh.root_cbvs,
                        root_srvs: vsh.root_srvs,
                        root_uavs: vsh.root_uavs,
                        dxil: vsh.dxil,
                    },
                    psh,
                ];
                register_gfx_prog(h_pair, &pair_vec, &mut rts0_pool, &mut gfx_map)?;
            }
        }
    }

    // Verify all manifest combos exist in G6PR (adding any RectList-baked/unbaked combo not already covered)
    let mut man_added = 0usize;
    for combo in &man.gfx_combos {
        let mut stages: Vec<G6dxShader<'_>> = Vec::with_capacity(5);
        let mut hashes = [None; 5];
        let mut ok = true;
        for (i, kopt) in combo.iter().enumerate() {
            if let Some(k) = kopt {
                if let (Some(&ph), Some(sh)) = (orig_key_to_pc_hash.get(k), pak.lookup(k)) {
                    hashes[i] = Some(ph);
                    stages.push(sh);
                } else {
                    ok = false;
                    break;
                }
            }
        }
        if !ok || stages.is_empty() { continue; }
        let prog_hash = cityhash::rage_gfx_program_hash(hashes);
        if !gfx_map.contains_key(&prog_hash) {
            register_gfx_prog(prog_hash, &stages, &mut rts0_pool, &mut gfx_map)?;
            man_added += 1;
        }
    }

    // Extract T2_PS_DEPTH_UPSCALE_KEY & T1_PS_MATERIAL_DEPTH_KEY DXIL
    let t2_sh = pak.lookup(&T2_PS_DEPTH_UPSCALE_KEY).context("missing T2_PS_DEPTH_UPSCALE_KEY in G6DX pak")?;
    let t2_samp0 = t2_sh.static_samplers.first().map(|s| s.raw40).unwrap_or([0u8; 40]);
    let t1_sh = pak.lookup(&T1_PS_MATERIAL_DEPTH_KEY).context("missing T1_PS_MATERIAL_DEPTH_KEY in G6DX pak")?;

    let mut gfx_entries: Vec<g6pr::G6prProgEntry> = gfx_map.into_values().collect();
    let mut comp_entries: Vec<g6pr::G6prProgEntry> = comp_map.into_values().collect();
    let g6pr_section = build_g6pr_section(
        pak.wave(),
        &rts0_pool.blobs,
        &mut gfx_entries,
        &mut comp_entries,
        t2_sh.dxil,
        &t2_samp0,
        t1_sh.dxil,
    );
    let g6pr_hash_lo = u64::from_le_bytes(blake3::hash(&g6pr_section).as_bytes()[0..8].try_into()?);

    println!(
        "  G6PR built: wave={} rts0={} gfx_progs={} (manifest_extra={}) comp_progs={} t2_ps={}B t1_ps={}B section={}B",
        pak.wave(), rts0_pool.blobs.len(), gfx_entries.len(), man_added, comp_entries.len(), t2_sh.dxil.len(), t1_sh.dxil.len(), g6pr_section.len()
    );

    // Serialize new SGD0/SGD2 + pack unencrypted RPF9 + append 4 KiB-aligned G6PR + 48B footer
    let new_sgd0 = serialize_sgd5_file(&sgd0);
    let new_sgd2 = serialize_sgd5_file(&sgd2);
    let mut new_blobs: Vec<(u64, u64, u64, Vec<u8>)> = Vec::with_capacity(3);
    for (i, (flags, orig_q1, orig_q2, buf)) in orig_entries.into_iter().enumerate() {
        if i == sgd0_idx {
            let l = new_sgd0.len() as u64;
            new_blobs.push((flags, (l + 15) / 16, l, new_sgd0.clone()));
        } else if i == sgd2_idx {
            let l = new_sgd2.len() as u64;
            new_blobs.push((flags, (l + 15) / 16, l, new_sgd2.clone()));
        } else {
            new_blobs.push((flags, orig_q1, orig_q2, buf));
        }
    }

    if let Some(parent) = dst_rpf.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut dst_file = File::create(dst_rpf)
        .with_context(|| format!("creating {}", dst_rpf.display()))?;
    dst_file.write_all(&toc.bytes)?;
    let mut cursor = toc.bytes.len() as u64;
    let zeros_4k = [0u8; 4096];

    for (i, (flags, q1, q2, blob)) in new_blobs.iter().enumerate() {
        let aligned = (cursor + 0xFFF) & !0xFFF;
        if aligned > cursor {
            dst_file.write_all(&zeros_4k[..(aligned - cursor) as usize])?;
            cursor = aligned;
        }
        let off16 = cursor / 16;
        dst_file.write_all(blob)?;
        cursor += blob.len() as u64;

        let q0 = (*flags << 40) | (off16 & 0x00FF_FFFF_FFFF);
        let eo = toc.sec5 + ft.offset as usize + i * ft.stride as usize;
        toc.bytes[eo..eo + 8].copy_from_slice(&q0.to_le_bytes());
        toc.bytes[eo + 8..eo + 16].copy_from_slice(&q1.to_le_bytes());
        toc.bytes[eo + 16..eo + 24].copy_from_slice(&q2.to_le_bytes());
    }

    // Align and append G6PR section + 48-byte footer
    let g6pr_off = (cursor + 0xFFF) & !0xFFF;
    if g6pr_off > cursor {
        dst_file.write_all(&zeros_4k[..(g6pr_off - cursor) as usize])?;
        cursor = g6pr_off;
    }
    dst_file.write_all(&g6pr_section)?;
    cursor += g6pr_section.len() as u64;

    let mut footer = [0u8; g6pr::G6PR_FOOTER_LEN];
    footer[0..8].copy_from_slice(&g6pr_off.to_le_bytes());
    footer[8..16].copy_from_slice(&(g6pr_section.len() as u64).to_le_bytes());
    footer[16..20].copy_from_slice(&pak.wave().to_le_bytes());
    footer[20..24].copy_from_slice(&g6pr::G6PR_VERSION.to_le_bytes());
    footer[32..40].copy_from_slice(&g6pr_hash_lo.to_le_bytes());
    footer[40..48].copy_from_slice(g6pr::G6PR_FOOTER_MAGIC);
    dst_file.write_all(&footer)?;
    cursor += footer.len() as u64;

    // Rewrite updated TOC header
    dst_file.seek(SeekFrom::Start(0))?;
    dst_file.write_all(&toc.bytes)?;
    dst_file.flush()?;

    println!("COOKED {} ({:.2} MiB) DONE", dst_rpf.display(), cursor as f64 / (1024.0 * 1024.0));
    Ok(())
}

pub fn verify_cooked_shaders_rpf(rpf_path: &Path, exe_path: &Path) -> Result<()> {
    let tfit = Tfit2Context::load_from_exe(exe_path)?;
    let bytes = std::fs::read(rpf_path).with_context(|| format!("reading {}", rpf_path.display()))?;
    let toc = parse_and_decrypt_toc(&bytes, &tfit)?;
    let ft = toc.tables.get(&TBL_FILES).copied().context("missing TBL_FILES")?;
    ensure!(ft.count == 3, "expected 3 entries, got {}", ft.count);

    let mut checked_sgd = 0usize;
    for idx in 0..3 {
        let eo = toc.sec5 + ft.offset as usize + idx * ft.stride as usize;
        let q0 = u64::from_le_bytes(toc.bytes[eo..eo + 8].try_into()?);
        let q1 = u64::from_le_bytes(toc.bytes[eo + 8..eo + 16].try_into()?);
        let q2 = u64::from_le_bytes(toc.bytes[eo + 16..eo + 24].try_into()?);
        let off = ((q0 & 0x00FF_FFFF_FFFF) * 16) as usize;
        let disk_len = ((q1 * 16) as usize).min(bytes.len().saturating_sub(off));
        let len = if q2 > 0 && (q2 as usize) <= disk_len { q2 as usize } else { disk_len };
        if len < 4 || &bytes[off..off + 4] != b"SGD5" {
            continue;
        }
        let (start, label) = if len > 0x100_0000 { (SGD0_TABLE_START, "SGD0") } else { (SGD2_TABLE_START, "SGD2") };
        let sgd = parse_sgd5_file(&bytes[off..off + len], start, label)?;
        let mut checked = 0usize;
        let mut seen_hashes: FxHashMap<u64, (&[u8; 0x90], &[u8], &[u8])> = FxHashMap::default();
        let mut exact_dups = 0usize;
        for ti in 0..6 {
            for sh in &sgd.tables[ti] {
                let dxil = unpack_shader_payload(&sh.payload)?;
                ensure!(dxil.len() >= 32 && &dxil[0..4] == b"DXBC", "{label} t{ti} invalid DXBC");
                ensure!(extract_dxbc_part(&dxil, b"PRIV").is_none(), "{label} t{ti} contains Xbox PRIV!");
                ensure!(extract_dxbc_part(&dxil, b"DXIL").is_some(), "{label} t{ti} missing DXIL part!");
                if let Some(h) = sh.inline_hash {
                    if let Some(&(pm, pe, pn)) = seen_hashes.get(&h) {
                        ensure!(
                            pm == &sh.meta_0x90 && pe == sh.extra.as_slice(),
                            "{label} t{ti} inline_hash collision {h:#018x}: {} vs {} (meta/extra differ!)",
                            String::from_utf8_lossy(pn),
                            String::from_utf8_lossy(&sh.name_raw),
                        );
                        exact_dups += 1;
                    } else {
                        seen_hashes.insert(h, (&sh.meta_0x90, sh.extra.as_slice(), sh.name_raw.as_slice()));
                    }
                }
                checked += 1;
            }
        }
        if label == "SGD2" {
            let im = sgd
                .effects
                .iter()
                .find(|e| e.name_raw.strip_suffix(b"\0").unwrap_or(&e.name_raw) == b"im")
                .context("SGD2 missing effect 'im'")?;
            ensure!(
                im.passes.len() == 155 && im.techs.len() == 118,
                "SGD2 im unexpected counts: passes={} techs={}",
                im.passes.len(),
                im.techs.len()
            );
            ensure!(
                im.passes[97][2] == 0,
                "SGD2 im pass[97] (default_pos_cpv_tex) MUST NOT have GS (got {})",
                im.passes[97][2]
            );
            ensure!(
                im.passes[154][0] == im.passes[97][0]
                    && im.passes[154][1] == im.passes[97][1]
                    && im.passes[154][2] != 0,
                "SGD2 im pass[154] (default_pos_cpv_tex_rect) must mirror pass[97] VS/PS with RectList GS"
            );
            let gs_gidx = im.etabs[2][(im.passes[154][2] - 1) as usize] as usize;
            let gs_name = String::from_utf8_lossy(&sgd.tables[2][gs_gidx].name_raw);
            ensure!(
                gs_name.starts_with("GS_RectList_"),
                "SGD2 im pass[154] GS is not GS_RectList_*: {gs_name}"
            );
            let tv = im.techs[117];
            let noff = (tv & 0x7fff) as usize;
            let p0 = ((tv >> 15) & 0x1ff) as usize;
            let pc = (tv >> 24) as usize;
            let tname = im.end_bytes[noff..]
                .split(|&b| b == 0)
                .next()
                .unwrap_or_default();
            ensure!(
                p0 == 154 && pc == 1 && tname == b"default_pos_cpv_tex_rect",
                "SGD2 im tech[117] mismatch: p0={p0} pc={pc} name={:?}",
                String::from_utf8_lossy(tname)
            );
            // Verify every pass[0..155] has valid `pass[0x10..0x12]` pe_vals offset and pass[154] matches pass[97].
            let pe_base = im.passes.len() * 0x18;
            let n_pe = u32::from_le_bytes(im.after_pre_end[0..4].try_into()?) as usize;
            let pe_slice = &im.after_pre_end[4..4 + n_pe * 4];
            let mut pe_idx_for_pass = Vec::with_capacity(im.passes.len());
            for (pi, p) in im.passes.iter().enumerate() {
                let u10 = u16::from_le_bytes([p[0x10], p[0x11]]) as usize;
                let abs_off = pi * 0x18 + u10;
                ensure!(
                    abs_off >= pe_base && (abs_off - pe_base) % 4 == 0,
                    "SGD2 im pass[{pi}] invalid pe_vals rel offset {u10:#x}"
                );
                let mut k = (abs_off - pe_base) / 4;
                pe_idx_for_pass.push(k);
                for arr_i in 0..4 {
                    ensure!(k < n_pe, "SGD2 im pass[{pi}] arr[{arr_i}] OOB at k={k}/{n_pe}");
                    let cnt = u32::from_le_bytes(pe_slice[k * 4..k * 4 + 4].try_into()?) as usize;
                    k += 1;
                    ensure!(
                        cnt < 100 && k + cnt <= n_pe,
                        "SGD2 im pass[{pi}] arr[{arr_i}] bad cnt={cnt} at k={k}/{n_pe}"
                    );
                    k += cnt;
                }
            }
            ensure!(
                pe_idx_for_pass[154] == pe_idx_for_pass[97],
                "SGD2 im pass[154] pe_idx={} != pass[97] pe_idx={}",
                pe_idx_for_pass[154],
                pe_idx_for_pass[97]
            );
            println!(
                "  VERIFY SGD2 im split OK: pass[97](GS=none, pe_idx={}) + pass[154](tech[117]='default_pos_cpv_tex_rect', GS={}, pe_idx={}) n_unk={}==calc",
                pe_idx_for_pass[97],
                gs_name.trim_end_matches('\0'),
                pe_idx_for_pass[154],
                im.n_unk
            );
        }
        println!("  VERIFY {label}: {checked} shaders valid PC DXIL (0 PRIV, 0 cross-binding hash collisions, exact_dups={exact_dups}, t2={})", sgd.tables[2].len());
        checked_sgd += 1;
    }
    ensure!(checked_sgd == 2, "expected 2 verified SGD5 entries, got {checked_sgd}");

    let g6pr = g6pr::G6prView::parse_from_rpf(&bytes).map_err(|e| anyhow::anyhow!(e))?;
    for i in 0..g6pr.num_rts0 {
        let b = g6pr.rts0_bytes(i).context("missing RTS0 blob")?;
        ensure!(extract_dxbc_part(b, b"RTS0").is_some(), "RTS0[{i}] invalid");
    }
    ensure!(g6pr.t2_ps().is_some(), "G6PR missing T2_PS_DEPTH_UPSCALE DXIL");
    ensure!(g6pr.t1_ps().is_some(), "G6PR missing T1_PS_MATERIAL_DEPTH DXIL");
    println!(
        "  VERIFY G6PR OK: wave={} rts0={} gfx_progs={} comp_progs={} t2_ps={}B t1_ps={}B",
        g6pr.wave, g6pr.num_rts0, g6pr.num_gfx, g6pr.num_comp, g6pr.t2_ps().unwrap().0.len(), g6pr.t1_ps().unwrap().len()
    );
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompNameExportSummary {
    pub wave: u32,
    pub g6pr_comp: usize,
    pub unique_cnt: usize,
    pub conflict_cnt: usize,
}

/// Pure deterministic builder for `G6CN1` (`comp_prog_hash: u64 -> status + shader_name`) TSV.
/// Verifies 100% coverage of `g6pr_comp_hashes`; records multi-name exact-bytecode hashes as
/// explicit `conflict` rows (sorted names joined by `|`), never silently dropping aliases.
pub fn build_comp_name_tsv_from_records(
    wave: u32,
    rpf_sha256_hex: &str,
    g6pr_comp_hashes: &[u64],
    records: &[(u64, String)],
) -> Result<(String, CompNameExportSummary)> {
    use std::collections::{BTreeMap, BTreeSet};
    use std::fmt::Write as _;

    ensure!(wave == 32 || wave == 64, "invalid wave={wave} (expected 32 or 64)");
    let mut by_hash: BTreeMap<u64, BTreeSet<String>> = BTreeMap::new();
    for (h, name) in records {
        ensure!(*h != 0, "zero comp_prog_hash encountered for shader '{name}'");
        let clean = name.trim_end_matches('\0').trim();
        ensure!(!clean.is_empty(), "empty shader name for comp_prog_hash={h:#018x}");
        ensure!(
            !clean.contains('\t') && !clean.contains('\n') && !clean.contains('\r') && !clean.contains('|'),
            "illegal delimiter in shader name '{clean}' for comp_prog_hash={h:#018x}"
        );
        by_hash.entry(*h).or_default().insert(clean.to_string());
    }

    let mut missing = Vec::new();
    for &h in g6pr_comp_hashes {
        if !by_hash.contains_key(&h) {
            missing.push(h);
        }
    }
    ensure!(
        missing.is_empty(),
        "G6PR coverage incomplete: {} compute hashes missing from SGD0/SGD2 (first={:#018x})",
        missing.len(),
        missing[0]
    );

    let g6pr_set: BTreeSet<u64> = g6pr_comp_hashes.iter().copied().collect();
    let mut unique_cnt = 0usize;
    let mut conflict_cnt = 0usize;
    let mut rows = String::with_capacity(by_hash.len() * 80);

    for (h, names) in &by_hash {
        if !g6pr_set.contains(h) {
            continue;
        }
        if names.len() == 1 {
            unique_cnt += 1;
            let n = names.iter().next().unwrap();
            let _ = writeln!(rows, "{h:016x}\tunique\t{n}");
        } else {
            conflict_cnt += 1;
            let joined: String = names.iter().cloned().collect::<Vec<_>>().join("|");
            let _ = writeln!(rows, "{h:016x}\tconflict\t{joined}");
        }
    }

    let mut out = String::with_capacity(rows.len() + 256);
    let _ = writeln!(
        out,
        "# format=G6CN1\twave={wave}\trpf_sha256={rpf_sha256_hex}\tg6pr_comp={}\tunique={unique_cnt}\tconflict={conflict_cnt}",
        g6pr_set.len()
    );
    out.push_str("comp_prog_hash_hex\tstatus\tshader_name\n");
    out.push_str(&rows);

    Ok((
        out,
        CompNameExportSummary {
            wave,
            g6pr_comp: g6pr_set.len(),
            unique_cnt,
            conflict_cnt,
        },
    ))
}

/// Offline build-time generator: reads a cooked PC `shaders.rpf` / `shaders.w32.rpf` (strictly
/// read-only), extracts every compute shader's `(inline_hash: u64, name_raw)` from `SGD0`/`SGD2`
/// `tables[5]`, verifies 100% coverage against the embedded `G6PR` compute table, and writes a
/// deterministic `G6CN1` TSV mapping (`comp_prog_hash_hex\tstatus\tshader_name`).
pub fn export_comp_names_from_rpf(rpf_path: &Path, out_tsv: &Path) -> Result<CompNameExportSummary> {
    let bytes = std::fs::read(rpf_path)
        .with_context(|| format!("reading cooked shaders archive {}", rpf_path.display()))?;
    let rpf_sha = sha256::Sha256::digest(&bytes);
    let rpf_sha_hex: String = rpf_sha.iter().map(|b| format!("{b:02x}")).collect();

    let g6pr = g6pr::G6prView::parse_from_rpf(&bytes).map_err(|e| anyhow::anyhow!(e))?;
    let mut g6pr_comp_hashes = Vec::with_capacity(g6pr.num_comp as usize);
    for i in 0..g6pr.num_comp {
        let e = g6pr
            .comp_entry(i)
            .with_context(|| format!("reading G6PR comp_entry[{i}]"))?;
        g6pr_comp_hashes.push(e.hash);
    }

    let toc = parse_unencrypted_toc(&bytes)
        .with_context(|| format!("parsing unencrypted PC RPF9 TOC in {}", rpf_path.display()))?;
    let ft = toc.tables.get(&TBL_FILES).copied().context("missing TBL_FILES")?;
    ensure!(ft.count == 3, "expected 3 entries in shaders.rpf, got {}", ft.count);

    let mut records: Vec<(u64, String)> = Vec::new();
    let mut parsed_sgd = 0usize;
    for idx in 0..3 {
        let eo = toc.sec5 + ft.offset as usize + idx * ft.stride as usize;
        let q0 = u64::from_le_bytes(toc.bytes[eo..eo + 8].try_into()?);
        let q1 = u64::from_le_bytes(toc.bytes[eo + 8..eo + 16].try_into()?);
        let q2 = u64::from_le_bytes(toc.bytes[eo + 16..eo + 24].try_into()?);
        let off = ((q0 & 0x00FF_FFFF_FFFF) * 16) as usize;
        let disk_len = ((q1 * 16) as usize).min(bytes.len().saturating_sub(off));
        let len = if q2 > 0 && (q2 as usize) <= disk_len {
            q2 as usize
        } else {
            disk_len
        };
        if len < 4 || &bytes[off..off + 4] != b"SGD5" {
            continue;
        }
        let (start, label) = if len > 0x100_0000 {
            (SGD0_TABLE_START, "SGD0")
        } else {
            (SGD2_TABLE_START, "SGD2")
        };
        let sgd = parse_sgd5_file(&bytes[off..off + len], start, label)?;
        for sh in &sgd.tables[5] {
            let h = sh.inline_hash.with_context(|| {
                format!(
                    "{label} CS '{}' missing inline_hash",
                    String::from_utf8_lossy(&sh.name_raw)
                )
            })?;
            let name = String::from_utf8_lossy(&sh.name_raw)
                .trim_end_matches('\0')
                .to_string();
            records.push((h, name));
        }
        parsed_sgd += 1;
    }
    ensure!(parsed_sgd == 2, "expected 2 SGD5 files in {}, found {parsed_sgd}", rpf_path.display());

    let (tsv, summary) =
        build_comp_name_tsv_from_records(g6pr.wave, &rpf_sha_hex, &g6pr_comp_hashes, &records)?;
    if let Some(parent) = out_tsv.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(out_tsv, tsv.as_bytes())
        .with_context(|| format!("writing {}", out_tsv.display()))?;
    println!(
        "EXPORT_COMP_NAMES OK: rpf={} wave={} sha256={} g6pr_comp={} unique={} conflict={} -> {}",
        rpf_path.display(),
        summary.wave,
        rpf_sha_hex,
        summary.g6pr_comp,
        summary.unique_cnt,
        summary.conflict_cnt,
        out_tsv.display()
    );
    Ok(summary)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GfxNameExportSummary {
    pub wave: u32,
    pub g6pr_gfx: usize,
    pub mapped_cnt: usize,
    pub unique_cnt: usize,
    pub conflict_cnt: usize,
}

/// Offline build-time generator: reads a cooked PC `shaders.rpf` / `shaders.w32.rpf` (read-only),
/// extracts every graphics pass's `(gfx_prog_hash: u64, "VS=..|PS=..|GS=..")` from `SGD0`/`SGD2`
/// `effects`/`passes`, and writes a deterministic `G6GN1` TSV for `GTA6_PROF_PER_PSO=1`.
pub fn export_gfx_names_from_rpf(rpf_path: &Path, out_tsv: &Path) -> Result<GfxNameExportSummary> {
    use std::collections::{BTreeMap, BTreeSet};
    use std::fmt::Write as _;

    let bytes = std::fs::read(rpf_path)
        .with_context(|| format!("reading cooked shaders archive {}", rpf_path.display()))?;
    let rpf_sha = sha256::Sha256::digest(&bytes);
    let rpf_sha_hex: String = rpf_sha.iter().map(|b| format!("{b:02x}")).collect();

    let g6pr = g6pr::G6prView::parse_from_rpf(&bytes).map_err(|e| anyhow::anyhow!(e))?;
    let mut g6pr_gfx_set: BTreeSet<u64> = BTreeSet::new();
    for i in 0..g6pr.num_gfx {
        let e = g6pr
            .gfx_entry(i)
            .with_context(|| format!("reading G6PR gfx_entry[{i}]"))?;
        g6pr_gfx_set.insert(e.hash);
    }

    let toc = parse_unencrypted_toc(&bytes)
        .with_context(|| format!("parsing unencrypted PC RPF9 TOC in {}", rpf_path.display()))?;
    let ft = toc.tables.get(&TBL_FILES).copied().context("missing TBL_FILES")?;
    ensure!(ft.count == 3, "expected 3 entries in shaders.rpf, got {}", ft.count);

    let mut by_hash: BTreeMap<u64, BTreeSet<String>> = BTreeMap::new();
    let stage_tags = ["VS", "PS", "GS", "HS", "DS"];
    let mut parsed_sgd = 0usize;
    for idx in 0..3 {
        let eo = toc.sec5 + ft.offset as usize + idx * ft.stride as usize;
        let q0 = u64::from_le_bytes(toc.bytes[eo..eo + 8].try_into()?);
        let q1 = u64::from_le_bytes(toc.bytes[eo + 8..eo + 16].try_into()?);
        let q2 = u64::from_le_bytes(toc.bytes[eo + 16..eo + 24].try_into()?);
        let off = ((q0 & 0x00FF_FFFF_FFFF) * 16) as usize;
        let disk_len = ((q1 * 16) as usize).min(bytes.len().saturating_sub(off));
        let len = if q2 > 0 && (q2 as usize) <= disk_len {
            q2 as usize
        } else {
            disk_len
        };
        if len < 4 || &bytes[off..off + 4] != b"SGD5" {
            continue;
        }
        let (start, label) = if len > 0x100_0000 {
            (SGD0_TABLE_START, "SGD0")
        } else {
            (SGD2_TABLE_START, "SGD2")
        };
        let sgd = parse_sgd5_file(&bytes[off..off + len], start, label)?;
        for eff in &sgd.effects {
            let eff_name = String::from_utf8_lossy(&eff.name_raw)
                .trim_end_matches('\0')
                .to_string();
            for pass in &eff.passes {
                if pass[5] != 0 {
                    continue;
                }
                let mut hashes = [None; 5];
                let mut parts: Vec<String> = Vec::with_capacity(5);
                for slot_i in 0..5 {
                    let li = pass[slot_i];
                    if li == 0 {
                        continue;
                    }
                    let Some(&gidx) = eff.etabs[slot_i].get((li - 1) as usize) else {
                        continue;
                    };
                    let rec = &sgd.tables[slot_i][gidx as usize];
                    let Some(h) = rec.inline_hash else { continue };
                    hashes[slot_i] = Some(h);
                    let sname = String::from_utf8_lossy(&rec.name_raw)
                        .trim_end_matches('\0')
                        .to_string();
                    let clean = sname
                        .rsplit_once('_')
                        .filter(|(_, suf)| *suf == "Wrapped")
                        .map_or(sname.as_str(), |(a, _)| a);
                    parts.push(format!("{}={}", stage_tags[slot_i], clean));
                }
                if parts.is_empty() {
                    continue;
                }
                let prog_hash = cityhash::rage_gfx_program_hash(hashes);
                let desc = format!("{}:{}", eff_name, parts.join("+"));
                by_hash.entry(prog_hash).or_default().insert(desc);
            }
        }
        parsed_sgd += 1;
    }
    ensure!(parsed_sgd == 2, "expected 2 SGD5 files in {}, found {parsed_sgd}", rpf_path.display());

    let mut unique_cnt = 0usize;
    let mut conflict_cnt = 0usize;
    let mut rows = String::with_capacity(by_hash.len() * 120);
    for (h, names) in &by_hash {
        if !g6pr_gfx_set.contains(h) {
            continue;
        }
        if names.len() == 1 {
            unique_cnt += 1;
            let n = names.iter().next().unwrap();
            let _ = writeln!(rows, "{h:016x}\tunique\t{n}");
        } else {
            conflict_cnt += 1;
            let joined = names.iter().take(4).cloned().collect::<Vec<_>>().join("|");
            let _ = writeln!(rows, "{h:016x}\tmulti\t{joined}");
        }
    }
    let mapped_cnt = unique_cnt + conflict_cnt;
    let mut out = String::with_capacity(rows.len() + 256);
    let _ = writeln!(
        out,
        "# format=G6GN1\twave={}\trpf_sha256={rpf_sha_hex}\tg6pr_gfx={}\tmapped={mapped_cnt}\tunique={unique_cnt}\tmulti={conflict_cnt}",
        g6pr.wave,
        g6pr_gfx_set.len()
    );
    out.push_str("gfx_prog_hash_hex\tstatus\tshader_names\n");
    out.push_str(&rows);

    if let Some(parent) = out_tsv.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(out_tsv, out.as_bytes())
        .with_context(|| format!("writing {}", out_tsv.display()))?;
    println!(
        "EXPORT_GFX_NAMES OK: rpf={} wave={} g6pr_gfx={} mapped={} (unique={} multi={}) -> {}",
        rpf_path.display(),
        g6pr.wave,
        g6pr_gfx_set.len(),
        mapped_cnt,
        unique_cnt,
        conflict_cnt,
        out_tsv.display()
    );
    Ok(GfxNameExportSummary {
        wave: g6pr.wave,
        g6pr_gfx: g6pr_gfx_set.len(),
        mapped_cnt,
        unique_cnt,
        conflict_cnt,
    })
}

#[cfg(test)]
mod comp_name_export_tests {
    use super::*;

    fn make_test_g6dx(
        wave: u32,
        entries: &[([u8; 16], u8, u16, &[u8])],
        rect_gs: &[([u8; 16], &[u8])],
    ) -> Vec<u8> {
        let mut rgs_buf = Vec::new();
        rgs_buf.extend_from_slice(&(rect_gs.len() as u32).to_le_bytes());
        let mut rel = (4 + rect_gs.len() * 24 + 15) & !15;
        let mut rgs_offs = Vec::new();
        for &(k, b) in rect_gs {
            rgs_buf.extend_from_slice(&k);
            rgs_buf.extend_from_slice(&(rel as u32).to_le_bytes());
            rgs_buf.extend_from_slice(&(b.len() as u32).to_le_bytes());
            rgs_offs.push((rel, b));
            rel = (rel + b.len() + 15) & !15;
        }
        for (o, b) in rgs_offs {
            while rgs_buf.len() < o { rgs_buf.push(0); }
            rgs_buf.extend_from_slice(b);
        }

        let mut payloads = Vec::new();
        for &(_, _, _, dxil) in entries {
            let mut p = Vec::new();
            p.extend_from_slice(&0u16.to_le_bytes());
            p.extend_from_slice(&0u16.to_le_bytes());
            p.extend_from_slice(&[0u8; 4]);
            p.extend_from_slice(&(dxil.len() as u32).to_le_bytes());
            p.extend_from_slice(dxil);
            payloads.push(p);
        }

        let rgs_off = (32 + entries.len() * 32 + 15) & !15;
        let mut cur = (rgs_off + rgs_buf.len() + 15) & !15;
        let mut offs = Vec::new();
        for p in &payloads {
            offs.push((cur as u64, p.len() as u32));
            cur = (cur + p.len() + 15) & !15;
        }

        let mut out = Vec::new();
        out.extend_from_slice(G6DX_MAGIC);
        out.extend_from_slice(&2u32.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
        out.extend_from_slice(&3u32.to_le_bytes()); // validated
        out.extend_from_slice(&(rgs_off as u64).to_le_bytes());
        out.extend_from_slice(&(rgs_buf.len() as u32).to_le_bytes());
        out.extend_from_slice(&(997920u32 | (wave << 24)).to_le_bytes());
        for (&(k, stage, ud, _), &(off, len)) in entries.iter().zip(offs.iter()) {
            out.extend_from_slice(&k);
            out.extend_from_slice(&off.to_le_bytes());
            out.extend_from_slice(&len.to_le_bytes());
            out.push(stage);
            out.push(0x04);
            out.extend_from_slice(&ud.to_le_bytes());
        }
        while out.len() < rgs_off { out.push(0); }
        out.extend_from_slice(&rgs_buf);
        for (p, &(off, _)) in payloads.iter().zip(offs.iter()) {
            while out.len() < off as usize { out.push(0); }
            out.extend_from_slice(p);
        }
        out
    }

    fn make_fake_dxbc_with_osg1(osg1: &[u8]) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(b"DXBC");
        b.extend_from_slice(&[1u8; 16]);
        b.extend_from_slice(&1u32.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes()); // total len placeholder
        b.extend_from_slice(&1u32.to_le_bytes()); // part_count = 1
        b.extend_from_slice(&36u32.to_le_bytes()); // part[0] offset = 36
        b.extend_from_slice(b"OSG1");
        b.extend_from_slice(&(osg1.len() as u32).to_le_bytes());
        b.extend_from_slice(osg1);
        b
    }

    #[test]
    fn layered_pack_empty_override_falls_back_and_key_override_wins() {
        let dir = std::env::temp_dir().join("g6_rpf9_layered_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let k1 = [0x11u8; 16];
        let k2 = [0x22u8; 16];
        let osg1_bytes = b"OSG1_TEST_PAYLOAD";
        let osg1_hash: [u8; 16] = blake3::hash(osg1_bytes).as_bytes()[0..16].try_into().unwrap();
        let fake_vs = make_fake_dxbc_with_osg1(osg1_bytes);

        let base_p = dir.join("base.pak");
        let empty_p = dir.join("empty.pak");
        let over_p = dir.join("over.pak");
        let w32_p = dir.join("w32.pak");

        std::fs::write(&base_p, make_test_g6dx(64, &[(k1, 2, 4, b"BASE_K1"), (k2, 2, 4, b"BASE_K2")], &[(osg1_hash, b"BASE_GS")])).unwrap();
        std::fs::write(&empty_p, make_test_g6dx(64, &[], &[])).unwrap();
        std::fs::write(&over_p, make_test_g6dx(64, &[(k1, 2, 4, b"OVER_K1")], &[(osg1_hash, b"OVER_GS")])).unwrap();
        std::fs::write(&w32_p, make_test_g6dx(32, &[], &[])).unwrap();

        // 1. Empty override falls back identically to base
        let lp_empty = G6dxLayeredPack::load(&base_p, Some(&empty_p)).unwrap();
        assert_eq!(lp_empty.lookup(&k1).unwrap().dxil, b"BASE_K1");
        assert_eq!(lp_empty.lookup(&k2).unwrap().dxil, b"BASE_K2");
        assert_eq!(lp_empty.rect_list_gs_for_vs(&fake_vs).unwrap().1, b"BASE_GS");

        // 2. Populated override wins for k1 and rect_gs while k2 falls back to base
        let lp_over = G6dxLayeredPack::load(&base_p, Some(&over_p)).unwrap();
        let (sh1, is_over1) = lp_over.lookup_with_source(&k1).unwrap();
        assert!(is_over1 && sh1.dxil == b"OVER_K1");
        let (sh2, is_over2) = lp_over.lookup_with_source(&k2).unwrap();
        assert!(!is_over2 && sh2.dxil == b"BASE_K2");
        assert_eq!(lp_over.rect_list_gs_for_vs(&fake_vs).unwrap().1, b"OVER_GS");

        // 3. Wave mismatch rejected
        assert!(G6dxLayeredPack::load(&base_p, Some(&w32_p)).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_tsv_marks_unique_and_conflict_and_rejects_missing() {
        let g6pr = vec![0x4f0b_8e22_8866_050du64, 0x3e0e_361c_05c5_b907u64];
        let recs = vec![
            (0x4f0b_8e22_8866_050d, "smh_sim_3:CS_SolvePerVertConstraint_de9d2ad2_Wrapped".to_string()),
            (0x3e0e_361c_05c5_b907, "smh_pose_1:CS_PreSkinSimGuides_99f493c4_Wrapped".to_string()),
            (0x3e0e_361c_05c5_b907, "smh_pose_0:CS_PreSkinSimGuides_99f493c4_Wrapped".to_string()),
        ];
        let (tsv, sum) = build_comp_name_tsv_from_records(64, "deadbeef", &g6pr, &recs).unwrap();
        assert_eq!(sum.wave, 64);
        assert_eq!(sum.g6pr_comp, 2);
        assert_eq!(sum.unique_cnt, 1);
        assert_eq!(sum.conflict_cnt, 1);
        assert!(tsv.contains("# format=G6CN1\twave=64\trpf_sha256=deadbeef\tg6pr_comp=2\tunique=1\tconflict=1\n"));
        assert!(tsv.contains("4f0b8e228866050d\tunique\tsmh_sim_3:CS_SolvePerVertConstraint_de9d2ad2_Wrapped\n"));
        assert!(tsv.contains("3e0e361c05c5b907\tconflict\tsmh_pose_0:CS_PreSkinSimGuides_99f493c4_Wrapped|smh_pose_1:CS_PreSkinSimGuides_99f493c4_Wrapped\n"));

        // Missing G6PR hash must fail explicitly.
        let err = build_comp_name_tsv_from_records(64, "deadbeef", &[0x1111_2222_3333_4444], &recs)
            .unwrap_err();
        assert!(err.to_string().contains("G6PR coverage incomplete"));
    }
}
