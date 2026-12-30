//! Clean-room snapshot (`G6CAP1`) + G6DX v2 pack loader for `tools/shader_verify`.

use anyhow::{Context, Result, anyhow, ensure};
use std::path::{Path, PathBuf};

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct CapturedRootSrv {
    pub slot: u8,
    pub byte_bias: u32,
    pub data_file: PathBuf,
}

#[derive(Debug, Clone)]
pub struct CapturedSampler {
    pub slot: u32,
    pub filter: u32,
    pub addr_u: u32,
    pub addr_v: u32,
    pub addr_w: u32,
    pub mip_lod_bias: f32,
    pub max_anisotropy: u32,
    pub comparison: u32,
    pub border_color: [f32; 4],
    pub min_lod: f32,
    pub max_lod: f32,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct CapturedSlot {
    pub heap_slot: u32,
    pub is_uav: bool,
    pub res_dim: u32,       // 1=BUFFER, 2=TEX1D, 3=TEX2D, 4=TEX3D
    pub res_fmt: u32,       // DXGI_FORMAT of underlying resource
    pub view_dim: u32,      // D3D12_SRV_DIMENSION or D3D12_UAV_DIMENSION
    pub view_fmt: u32,      // DXGI_FORMAT of SRV/UAV view
    pub width: u64,
    pub height: u32,
    pub depth_or_array: u16,
    pub mip_levels: u16,
    pub first_elem: u64,
    pub num_elems: u32,
    pub stride: u32,
    pub raw_flags: u32,
    pub mip_slice: u32,
    pub first_slice: u32,
    pub plane_slice: u32,
    pub srv_swizzle: u32,
    pub res_id: u32,
    pub row_pitch: u32,
    pub slice_pitch: u32,
    pub pre_file: PathBuf,
    pub post_file: Option<PathBuf>,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct CapturedRtv {
    pub rtv_idx: u32,
    pub res_fmt: u32,
    pub view_fmt: u32,
    pub width: u32,
    pub height: u32,
    pub mip_slice: u32,
    pub row_pitch: u32,
    pub pre_file: PathBuf,
    pub post_file: PathBuf,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct CapturedDsv {
    pub res_fmt: u32,
    pub view_fmt: u32,
    pub width: u32,
    pub height: u32,
    pub mip_slice: u32,
    pub row_pitch: u32,
    pub n_planes: u32,
    pub pre_file: PathBuf,
    /// Optional post-draw DSV capture for `--oracle-live-post` on 0-RTV depth-writing PS.
    pub post_file: Option<PathBuf>,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct CaptureSnapshot {
    pub dir: PathBuf,
    pub key_hex: String,
    pub name: String,
    pub wave: u32,
    pub is_gfx: bool,
    pub vs_key_hex: String,
    pub has_rect_gs: bool,
    pub viewport: [f32; 6],
    pub rtvs: Vec<CapturedRtv>,
    pub dsv: Option<CapturedDsv>,
    /// Optional explicit override for whether the bound DSV is writable (`Some(true)` = DEPTH_WRITE + readback,
    /// `Some(false)` = read-only depth test even in 0-RTV UAV-only passes, `None` = auto from PS/snapshot outputs).
    pub dsv_write_override: Option<bool>,
    /// Shared VS/GS Stream-Out (`dispatch_kind=vs_so|gs_so`) snapshot fields.
    pub is_stream_out: bool,
    pub so_stage_kind: String,
    pub so_vertex_count: u32,
    pub so_topology: String,
    pub so_input_vb_file: Option<PathBuf>,
    pub so_input_stride: u32,
    pub so_max_output_bytes: u64,
    pub so_stream: u32,
    pub so_post_file: Option<PathBuf>,
    pub is_indirect: bool,
    pub dispatch_xyz: [u32; 3],
    pub ei_arg_off: u64,
    pub ei_max_cnt: u32,
    pub ei_stride: u32,
    pub ei_arg_file: Option<PathBuf>,
    pub ei_has_cnt: bool,
    pub ei_cnt_u32: u32,
    pub root_words: [u32; 36],
    pub root_srv_slots: [u8; 7],
    pub root_srvs: Vec<CapturedRootSrv>,
    pub samplers: Vec<CapturedSampler>,
    pub slots: Vec<CapturedSlot>,
}

impl CaptureSnapshot {
    pub fn load(dir: &Path) -> Result<Self> {
        let mpath = dir.join("manifest.txt");
        let text = std::fs::read_to_string(&mpath)
            .with_context(|| format!("reading snapshot manifest {}", mpath.display()))?;
        let mut key_hex = String::new();
        let mut name = String::new();
        let mut wave = 64u32;
        let mut is_gfx = false;
        let mut vs_key_hex = String::new();
        let mut has_rect_gs = false;
        let mut viewport = [0.0f32, 0.0, 0.0, 0.0, 0.0, 1.0];
        let mut rtvs = Vec::new();
        let mut dsv = None;
        let mut dsv_write_override: Option<bool> = None;
        let mut is_stream_out = false;
        let mut so_stage_kind = String::new();
        let mut so_vertex_count = 0u32;
        let mut so_topology = "triangle".to_string();
        let mut so_input_vb_file: Option<PathBuf> = None;
        let mut so_input_stride = 0u32;
        let mut so_max_output_bytes = 65536u64;
        let mut so_stream = 0u32;
        let mut so_post_file: Option<PathBuf> = None;
        let mut is_indirect = false;
        let mut dispatch_xyz = [1u32; 3];
        let mut ei_arg_off = 0u64;
        let mut ei_max_cnt = 1u32;
        let mut ei_stride = 12u32;
        let mut ei_arg_file = None;
        let mut ei_has_cnt = false;
        let mut ei_cnt_u32 = 0u32;
        let mut root_words = [0u32; 36];
        let mut root_srv_slots = [0xFFu8; 7];
        let mut root_srvs = Vec::new();
        let mut samplers = Vec::new();
        let mut slots = Vec::new();

        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            match k.trim() {
                "key" => key_hex = v.trim().to_ascii_lowercase(),
                "name" => name = v.trim().to_string(),
                "wave" => wave = v.trim().parse()?,
                "dispatch_kind" => {
                    let dk = v.trim();
                    is_gfx = dk.eq_ignore_ascii_case("gfx");
                    is_indirect = dk.eq_ignore_ascii_case("indirect");
                    if dk.eq_ignore_ascii_case("vs_so") || dk.eq_ignore_ascii_case("gs_so") {
                        is_stream_out = true;
                        so_stage_kind = dk.to_ascii_lowercase();
                    }
                }
                "so_vertex_count" => so_vertex_count = v.trim().parse()?,
                "so_topology" => so_topology = v.trim().to_ascii_lowercase(),
                "so_input_vb" => {
                    let s = v.trim();
                    if !s.is_empty() && s != "-" {
                        so_input_vb_file = Some(dir.join(s));
                    }
                }
                "so_input_stride" => so_input_stride = v.trim().parse()?,
                "so_max_output_bytes" => so_max_output_bytes = v.trim().parse()?,
                "so_stream" => so_stream = v.trim().parse()?,
                "so_post_file" => {
                    let s = v.trim();
                    if !s.is_empty() && s != "-" {
                        so_post_file = Some(dir.join(s));
                    }
                }
                "vs_key" => vs_key_hex = v.trim().to_ascii_lowercase(),
                "has_rect_gs" => has_rect_gs = v.trim() == "1",
                "viewport" => {
                    let p: Vec<f32> = v.split(',').map(|x| x.trim().parse()).collect::<std::result::Result<_, _>>()?;
                    ensure!(p.len() == 6, "viewport must have 6 floats");
                    viewport.copy_from_slice(&p);
                }
                "rtv" => {
                    let p: Vec<&str> = v.split(',').map(|s| s.trim()).collect();
                    ensure!(p.len() == 9, "rtv requires 9 fields, got {}", p.len());
                    rtvs.push(CapturedRtv {
                        rtv_idx: p[0].parse()?,
                        res_fmt: p[1].parse()?,
                        view_fmt: p[2].parse()?,
                        width: p[3].parse()?,
                        height: p[4].parse()?,
                        mip_slice: p[5].parse()?,
                        row_pitch: p[6].parse()?,
                        pre_file: dir.join(p[7]),
                        post_file: dir.join(p[8]),
                    });
                }
                "dsv" => {
                    let p: Vec<&str> = v.split(',').map(|s| s.trim()).collect();
                    ensure!(
                        p.len() == 8 || p.len() == 9 || p.len() == 10,
                        "dsv requires 8..=10 fields, got {}",
                        p.len()
                    );
                    let post_file = if p.len() >= 9 && !p[8].is_empty() && p[8] != "-" {
                        Some(dir.join(p[8]))
                    } else {
                        None
                    };
                    if p.len() >= 10 && !p[9].is_empty() && p[9] != "-" {
                        dsv_write_override = Some(matches!(
                            p[9].to_ascii_lowercase().as_str(),
                            "1" | "true" | "yes"
                        ));
                    }
                    dsv = Some(CapturedDsv {
                        res_fmt: p[0].parse()?,
                        view_fmt: p[1].parse()?,
                        width: p[2].parse()?,
                        height: p[3].parse()?,
                        mip_slice: p[4].parse()?,
                        row_pitch: p[5].parse()?,
                        n_planes: p[6].parse()?,
                        pre_file: dir.join(p[7]),
                        post_file,
                    });
                }
                "dsv_write" => {
                    let t = v.trim().to_ascii_lowercase();
                    if !t.is_empty() && t != "-" {
                        dsv_write_override = Some(matches!(t.as_str(), "1" | "true" | "yes"));
                    }
                }
                "dispatch_xyz" => {
                    let p: Vec<u32> = v.split(',').map(|x| x.trim().parse()).collect::<std::result::Result<_, _>>()?;
                    ensure!(p.len() == 3, "dispatch_xyz must have 3 values");
                    dispatch_xyz = [p[0], p[1], p[2]];
                }
                "ei_arg_off" => ei_arg_off = v.trim().parse()?,
                "ei_max_cnt" => ei_max_cnt = v.trim().parse()?,
                "ei_stride" => ei_stride = v.trim().parse()?,
                "ei_arg_file" => {
                    let s = v.trim();
                    if !s.is_empty() && s != "-" {
                        ei_arg_file = Some(dir.join(s));
                    }
                }
                "ei_has_cnt" => ei_has_cnt = v.trim() == "1",
                "ei_cnt_u32" => ei_cnt_u32 = v.trim().parse()?,
                "root_words" => {
                    let p: Vec<u32> = v.split(',').map(|x| x.trim().parse()).collect::<std::result::Result<_, _>>()?;
                    ensure!(p.len() == 36, "root_words must have 36 u32s");
                    root_words.copy_from_slice(&p);
                }
                "root_srv_slots" => {
                    let p: Vec<u8> = v.split(',').map(|x| x.trim().parse()).collect::<std::result::Result<_, _>>()?;
                    ensure!(p.len() == 6 || p.len() == 7, "root_srv_slots must have 6 or 7 u8s");
                    root_srv_slots[..p.len()].copy_from_slice(&p);
                }
                "root_srv_bin" => {
                    let p: Vec<&str> = v.split(',').map(|s| s.trim()).collect();
                    ensure!(p.len() == 3, "root_srv_bin requires 3 fields");
                    root_srvs.push(CapturedRootSrv {
                        slot: p[0].parse()?,
                        data_file: dir.join(p[1]),
                        byte_bias: p[2].parse()?,
                    });
                }
                "sampler" => {
                    let p: Vec<&str> = v.split(',').map(|s| s.trim()).collect();
                    ensure!(p.len() == 14, "sampler requires 14 fields");
                    samplers.push(CapturedSampler {
                        slot: p[0].parse()?,
                        filter: p[1].parse()?,
                        addr_u: p[2].parse()?,
                        addr_v: p[3].parse()?,
                        addr_w: p[4].parse()?,
                        mip_lod_bias: f32::from_bits(p[5].parse()?),
                        max_anisotropy: p[6].parse()?,
                        comparison: p[7].parse()?,
                        border_color: [
                            f32::from_bits(p[8].parse()?),
                            f32::from_bits(p[9].parse()?),
                            f32::from_bits(p[10].parse()?),
                            f32::from_bits(p[11].parse()?),
                        ],
                        min_lod: f32::from_bits(p[12].parse()?),
                        max_lod: f32::from_bits(p[13].parse()?),
                    });
                }
                "slot" => {
                    let p: Vec<&str> = v.split(',').map(|s| s.trim()).collect();
                    ensure!(
                        p.len() == 21 || p.len() == 22 || p.len() == 23,
                        "slot requires 21..=23 fields, got {}",
                        p.len()
                    );
                    let post_file = if p[20].is_empty() || p[20] == "-" {
                        None
                    } else {
                        Some(dir.join(p[20]))
                    };
                    let srv_swizzle = if p.len() >= 22 && !p[21].is_empty() {
                        p[21].parse()?
                    } else {
                        0x1688u32
                    };
                    let res_id = if p.len() >= 23 && !p[22].is_empty() {
                        p[22].parse()?
                    } else {
                        0u32
                    };
                    slots.push(CapturedSlot {
                        heap_slot: p[0].parse()?,
                        is_uav: p[1] == "1",
                        res_dim: p[2].parse()?,
                        res_fmt: p[3].parse()?,
                        view_dim: p[4].parse()?,
                        view_fmt: p[5].parse()?,
                        width: p[6].parse()?,
                        height: p[7].parse()?,
                        depth_or_array: p[8].parse()?,
                        mip_levels: p[9].parse()?,
                        first_elem: p[10].parse()?,
                        num_elems: p[11].parse()?,
                        stride: p[12].parse()?,
                        raw_flags: p[13].parse()?,
                        mip_slice: p[14].parse()?,
                        first_slice: p[15].parse()?,
                        plane_slice: p[16].parse()?,
                        srv_swizzle,
                        res_id,
                        row_pitch: p[17].parse()?,
                        slice_pitch: p[18].parse()?,
                        pre_file: dir.join(p[19]),
                        post_file,
                    });
                }
                _ => {}
            }
        }

        Ok(Self {
            dir: dir.to_path_buf(),
            key_hex,
            name,
            wave,
            is_gfx,
            vs_key_hex,
            has_rect_gs,
            viewport,
            rtvs,
            dsv,
            dsv_write_override,
            is_stream_out,
            so_stage_kind,
            so_vertex_count,
            so_topology,
            so_input_vb_file,
            so_input_stride,
            so_max_output_bytes,
            so_stream,
            so_post_file,
            is_indirect,
            dispatch_xyz,
            ei_arg_off,
            ei_max_cnt,
            ei_stride,
            ei_arg_file,
            ei_has_cnt,
            ei_cnt_u32,
            root_words,
            root_srv_slots,
            root_srvs,
            samplers,
            slots,
        })
    }

    /// Returns whether the bound DSV should be transitioned to `DEPTH_WRITE` and read back as an
    /// active verification target (0-RTV DSV-only / explicit `SV_Depth*` / `dsv_write=1`).
    pub fn dsv_is_write_target(&self, ps_has_depth_output: bool) -> bool {
        if self.dsv.is_none() {
            return false;
        }
        if let Some(explicit) = self.dsv_write_override {
            return explicit;
        }
        if !self.rtvs.is_empty() {
            return ps_has_depth_output;
        }
        let has_uavs = self.slots.iter().any(|s| s.is_uav);
        ps_has_depth_output || !has_uavs
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct LoadedG6dxShader {
    pub wave: u32,
    pub stage: u8,
    pub flags: u8,
    pub user_data_dwords: u16,
    pub static_samplers: Vec<[u8; 40]>,
    pub root_srvs: Vec<u8>,
    pub dxil: Vec<u8>,
}

pub fn parse_hex16(s: &str) -> Result<[u8; 16]> {
    let clean = s.trim();
    ensure!(clean.len() == 32, "expected 32-hex key, got {:?}", clean);
    let mut out = [0u8; 16];
    for i in 0..16 {
        out[i] = u8::from_str_radix(&clean[i * 2..i * 2 + 2], 16)?;
    }
    Ok(out)
}

pub fn load_shader_from_g6dx(pak_path: &Path, key_hex: &str) -> Result<LoadedG6dxShader> {
    let key = parse_hex16(key_hex)?;
    let data = std::fs::read(pak_path)
        .with_context(|| format!("reading G6DX pack {}", pak_path.display()))?;
    ensure!(data.len() >= 32 && &data[0..4] == b"G6DX", "invalid G6DX magic");
    let count = u32::from_le_bytes(data[8..12].try_into()?) as usize;
    let target = u32::from_le_bytes(data[28..32].try_into()?);
    let wave = target >> 24;

    let mut lo = 0usize;
    let mut hi = count;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let o = 32 + mid * 32;
        match data[o..o + 16].cmp(&key) {
            std::cmp::Ordering::Equal => {
                let off = u64::from_le_bytes(data[o + 16..o + 24].try_into()?) as usize;
                let len = u32::from_le_bytes(data[o + 24..o + 28].try_into()?) as usize;
                let stage = data[o + 28];
                let flags = data[o + 29];
                let user_data_dwords = u16::from_le_bytes(data[o + 30..o + 32].try_into()?);
                let blob = &data[off..off + len];
                let n_samp = u16::from_le_bytes(blob[2..4].try_into()?) as usize;
                let n_cbv = blob[4] as usize;
                let n_srv = blob[5] as usize;
                let n_uav = blob[6] as usize;
                let dxil_len = u32::from_le_bytes(blob[8..12].try_into()?) as usize;
                let mut cur = 12usize;
                let mut static_samplers = Vec::with_capacity(n_samp);
                for _ in 0..n_samp {
                    let mut raw40 = [0u8; 40];
                    raw40.copy_from_slice(&blob[cur..cur + 40]);
                    static_samplers.push(raw40);
                    cur += 40;
                }
                cur += n_cbv;
                let root_srvs = blob[cur..cur + n_srv].to_vec();
                cur += n_srv + n_uav;
                cur = (cur + 3) & !3;
                let dxil = blob[cur..cur + dxil_len].to_vec();
                return Ok(LoadedG6dxShader {
                    wave,
                    stage,
                    flags,
                    user_data_dwords,
                    static_samplers,
                    root_srvs,
                    dxil,
                });
            }
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
        }
    }
    Err(anyhow!("shader key {} not found in {}", key_hex, pak_path.display()))
}

pub fn extract_dxbc_part<'a>(dxbc: &'a [u8], want: &[u8; 4]) -> Option<&'a [u8]> {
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

/// Looks up the pre-generated `GS_RectList` DXIL blob matching `vs_dxil`'s `OSG1` signature
/// from a G6DX v2 pack's rect-GS table (exact match to `rpf9_cooker::G6dxPack::rect_list_gs_for_vs`).
pub fn load_rect_gs_from_g6dx(pak_path: &Path, vs_dxil: &[u8]) -> Result<Vec<u8>> {
    let osg1 = extract_dxbc_part(vs_dxil, b"OSG1")
        .ok_or_else(|| anyhow!("VS DXIL missing OSG1 part for GS_RectList lookup"))?;
    let key: [u8; 16] = blake3::hash(osg1).as_bytes()[0..16].try_into()?;
    let data = std::fs::read(pak_path)
        .with_context(|| format!("reading G6DX pack {}", pak_path.display()))?;
    ensure!(data.len() >= 32 && &data[0..4] == b"G6DX", "invalid G6DX magic");
    let rect_gs_off = u64::from_le_bytes(data[16..24].try_into()?) as usize;
    let rect_gs_len = u32::from_le_bytes(data[24..28].try_into()?) as usize;
    ensure!(rect_gs_off + rect_gs_len <= data.len(), "truncated G6DX rect_gs table");
    let tbl = &data[rect_gs_off..rect_gs_off + rect_gs_len];
    ensure!(tbl.len() >= 4, "empty G6DX rect_gs table");
    let count = u32::from_le_bytes(tbl[0..4].try_into()?) as usize;
    ensure!(4 + count * 24 <= tbl.len(), "truncated G6DX rect_gs index");
    let mut lo = 0usize;
    let mut hi = count;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let eo = 4 + mid * 24;
        match tbl[eo..eo + 16].cmp(&key) {
            std::cmp::Ordering::Equal => {
                let rel = u32::from_le_bytes(tbl[eo + 16..eo + 20].try_into()?) as usize;
                let len = u32::from_le_bytes(tbl[eo + 20..eo + 24].try_into()?) as usize;
                return Ok(tbl
                    .get(rel..rel + len)
                    .ok_or_else(|| anyhow!("rect_gs slice OOB"))?
                    .to_vec());
            }
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
        }
    }
    Err(anyhow!("rect_list_gs for VS OSG1 not found in {}", pak_path.display()))
}
