//! Isolated Multi-Category PC Native v2 `.ttpf` Sample Re-Cooker,
//! Zero-Addrlib PC Native Reader, Real Incremental Disk-Paged Streaming
//! (Promotion / Demotion / Eviction / CPU Release / Disk Re-Read) GPU Verifier,
//! and Explicit Fail-Closed Rejection Test Suite.

use crate::addrlib::{self, Dimension, Texture, TextureDesc};
use crate::bcpack;
use crate::pc_v2_layout::{
    self, ETPF_MAX_OFFSET_4K, LiveVsCanonRelation, PagedDiskStreamTracker, PcLinearFootprints,
    PcSubresourceFootprint, PcV2SparseDiskLayout, V2RejectReason,
};
use crate::{
    EtpfTexture, Rds5Chunk, TTPF_4KB_LEVEL_SIZE_LUT, collect_ttpf_files, compute_4kb_packed_levels,
    compute_64kb_array_level_entries, create_d3d12_device, decompress_rds5_chunk,
    drain_info_queue_errors, make_d3d12_desc, parse_rds5_header_and_etpf, query_d3d12_shape_info,
};
use anyhow::{Context, Result};
use std::ffi::c_void;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::{Path, PathBuf};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_COMMAND_QUEUE_DESC, D3D12_COMMAND_QUEUE_FLAG_NONE,
    D3D12_DEBUG_COMMAND_LIST_GPU_BASED_VALIDATION_SETTINGS,
    D3D12_DEBUG_COMMAND_LIST_PARAMETER_GPU_BASED_VALIDATION_SETTINGS, D3D12_FENCE_FLAG_NONE,
    D3D12_GPU_BASED_VALIDATION_SHADER_PATCH_MODE_NONE, D3D12_HEAP_DESC,
    D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES, D3D12_HEAP_FLAG_NONE, D3D12_HEAP_PROPERTIES,
    D3D12_HEAP_TYPE_DEFAULT, D3D12_HEAP_TYPE_READBACK, D3D12_HEAP_TYPE_UPLOAD,
    D3D12_PLACED_SUBRESOURCE_FOOTPRINT, D3D12_RESOURCE_BARRIER, D3D12_RESOURCE_BARRIER_0,
    D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES, D3D12_RESOURCE_BARRIER_FLAG_NONE,
    D3D12_RESOURCE_BARRIER_TYPE_TRANSITION, D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_BUFFER,
    D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST,
    D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_GENERIC_READ, D3D12_RESOURCE_STATES,
    D3D12_RESOURCE_TRANSITION_BARRIER, D3D12_TEXTURE_COPY_LOCATION, D3D12_TEXTURE_COPY_LOCATION_0,
    D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT, D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
    D3D12_TEXTURE_LAYOUT_ROW_MAJOR, D3D12_TILE_MAPPING_FLAG_NONE, D3D12_TILE_RANGE_FLAG_NONE,
    D3D12_TILE_RANGE_FLAG_NULL, D3D12_TILE_REGION_SIZE, D3D12_TILED_RESOURCE_COORDINATE,
    ID3D12CommandAllocator, ID3D12CommandList, ID3D12CommandQueue, ID3D12DebugCommandList1,
    ID3D12Device, ID3D12Fence, ID3D12GraphicsCommandList, ID3D12Heap, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
use windows_core::Interface;

struct GpuExec {
    device: ID3D12Device,
    queue: ID3D12CommandQueue,
    alloc: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    fence: ID3D12Fence,
    fence_val: u64,
    event: HANDLE,
    cl_gbv_patch_mode: i32,
}

impl GpuExec {
    fn new(device: ID3D12Device, require_cl_gbv: bool) -> Result<Self> {
        unsafe {
            let qdesc = D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                Priority: 0,
                Flags: D3D12_COMMAND_QUEUE_FLAG_NONE,
                NodeMask: 0,
            };
            let queue: ID3D12CommandQueue = device.CreateCommandQueue(&qdesc)?;
            let alloc: ID3D12CommandAllocator =
                device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
            let list: ID3D12GraphicsCommandList =
                device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None)?;
            let mut cl_gbv_patch_mode = 0i32;
            if require_cl_gbv {
                let dbg_cl1: ID3D12DebugCommandList1 = list
                    .cast()
                    .context("ID3D12DebugCommandList1 unavailable despite --gbv")?;
                let mut cl_cfg = D3D12_DEBUG_COMMAND_LIST_GPU_BASED_VALIDATION_SETTINGS::default();
                dbg_cl1
                    .GetDebugParameter(
                        D3D12_DEBUG_COMMAND_LIST_PARAMETER_GPU_BASED_VALIDATION_SETTINGS,
                        (&mut cl_cfg
                            as *mut D3D12_DEBUG_COMMAND_LIST_GPU_BASED_VALIDATION_SETTINGS)
                            .cast(),
                        std::mem::size_of::<D3D12_DEBUG_COMMAND_LIST_GPU_BASED_VALIDATION_SETTINGS>()
                            as u32,
                    )
                    .context(
                        "ID3D12DebugCommandList1::GetDebugParameter(GPU_BASED_VALIDATION_SETTINGS) failed: GBV is NOT active on command list",
                    )?;
                cl_gbv_patch_mode = cl_cfg.ShaderPatchMode.0;
                anyhow::ensure!(
                    cl_cfg.ShaderPatchMode != D3D12_GPU_BASED_VALIDATION_SHADER_PATCH_MODE_NONE,
                    "GBV verification failed on command list: ShaderPatchMode=NONE (0)"
                );
            }
            list.Close()?;
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
            let event = CreateEventW(None, false, false, None)?;
            Ok(Self {
                device,
                queue,
                alloc,
                list,
                fence,
                fence_val: 0,
                event,
                cl_gbv_patch_mode,
            })
        }
    }

    fn wait_idle(&mut self) -> Result<()> {
        unsafe {
            self.fence_val += 1;
            let target = self.fence_val;
            self.queue.Signal(&self.fence, target)?;
            if self.fence.GetCompletedValue() < target {
                self.fence.SetEventOnCompletion(target, self.event)?;
                WaitForSingleObject(self.event, INFINITE);
            }
        }
        Ok(())
    }

    fn reset_list(&mut self) -> Result<()> {
        unsafe {
            self.alloc.Reset()?;
            self.list.Reset(&self.alloc, None)?;
        }
        Ok(())
    }

    fn exec_and_wait(&mut self) -> Result<()> {
        unsafe {
            self.list.Close()?;
            let cl: ID3D12CommandList = self.list.cast()?;
            self.queue.ExecuteCommandLists(&[Some(cl)]);
        }
        self.wait_idle()
    }

    fn create_buffer(
        &self,
        heap_type: windows::Win32::Graphics::Direct3D12::D3D12_HEAP_TYPE,
        state: D3D12_RESOURCE_STATES,
        size: u64,
    ) -> Result<ID3D12Resource> {
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Alignment: 0,
            Width: size.max(256),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_UNKNOWN,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_NONE,
        };
        let hp = D3D12_HEAP_PROPERTIES {
            Type: heap_type,
            ..Default::default()
        };
        let mut out: Option<ID3D12Resource> = None;
        unsafe {
            self.device.CreateCommittedResource(
                &hp,
                D3D12_HEAP_FLAG_NONE,
                &desc,
                state,
                None,
                &mut out,
            )?;
        }
        out.context("CreateCommittedResource buffer returned null")
    }

    fn transition(
        &self,
        res: &ID3D12Resource,
        before: D3D12_RESOURCE_STATES,
        after: D3D12_RESOURCE_STATES,
    ) {
        if before == after {
            return;
        }
        let mut bar = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                    pResource: std::mem::ManuallyDrop::new(Some(res.clone())),
                    Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    StateBefore: before,
                    StateAfter: after,
                }),
            },
        };
        unsafe {
            self.list.ResourceBarrier(std::slice::from_ref(&bar));
            let mut tr = std::mem::ManuallyDrop::take(&mut bar.Anonymous.Transition);
            std::mem::ManuallyDrop::drop(&mut tr.pResource);
        }
    }

    fn copy_buf_to_subres(
        &self,
        dst_tex: &ID3D12Resource,
        sub: u32,
        src_buf: &ID3D12Resource,
        fp: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    ) {
        let mut dst = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::ManuallyDrop::new(Some(dst_tex.clone())),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: sub },
        };
        let mut src = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::ManuallyDrop::new(Some(src_buf.clone())),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: fp },
        };
        unsafe {
            self.list.CopyTextureRegion(&dst, 0, 0, 0, &src, None);
            std::mem::ManuallyDrop::drop(&mut dst.pResource);
            std::mem::ManuallyDrop::drop(&mut src.pResource);
        }
    }

    fn copy_subres_to_buf(
        &self,
        dst_buf: &ID3D12Resource,
        fp: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
        src_tex: &ID3D12Resource,
        sub: u32,
    ) {
        let mut dst = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::ManuallyDrop::new(Some(dst_buf.clone())),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: fp },
        };
        let mut src = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::ManuallyDrop::new(Some(src_tex.clone())),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: sub },
        };
        unsafe {
            self.list.CopyTextureRegion(&dst, 0, 0, 0, &src, None);
            std::mem::ManuallyDrop::drop(&mut dst.pResource);
            std::mem::ManuallyDrop::drop(&mut src.pResource);
        }
    }
}

impl Drop for GpuExec {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.event);
        }
    }
}

/// Converts a pure `pc_v2_layout::PcSubresourceFootprint` to a `D3D12_PLACED_SUBRESOURCE_FOOTPRINT`.
fn sub_to_d3d12_fp(
    sub: &PcSubresourceFootprint,
    format: u32,
    offset: u64,
) -> D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
    let mut fp = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
    fp.Offset = offset;
    fp.Footprint.Format = DXGI_FORMAT(format as i32);
    fp.Footprint.Width = sub.fp_width;
    fp.Footprint.Height = sub.fp_height;
    fp.Footprint.Depth = sub.fp_depth;
    fp.Footprint.RowPitch = sub.row_pitch;
    fp
}

/// Ground-truth detiled subresource bytes (tight packed: `row_bytes * rows * depth`, NO row padding).
/// Used ONLY as offline cook input and post-GPU-readback comparison oracle — NEVER as a runtime upload source!
#[derive(Clone)]
struct GroundTruthSub {
    slice: u32,
    mip: u32,
    row_bytes: usize,
    rows: usize,
    depth: usize,
    tight_bytes: Vec<u8>,
}

struct SelectedSample {
    category: &'static str,
    src_pack_rel: String,
    src_pack_path: PathBuf,
    etex: EtpfTexture,
}

fn read_xbox_tex_disk_bytes(
    path: &Path,
    chunks: &[Rds5Chunk],
    u_start: u64,
    u_len: usize,
    bc_tables: &bcpack::Tables,
) -> Result<Vec<u8>> {
    let mut f = File::open(path)?;
    let u_end = u_start + u_len as u64;
    let start_ci =
        chunks[1..].partition_point(|c| c.uncomp_off + c.uncomp_len as u64 <= u_start) + 1;
    let mut out = vec![0u8; u_len];
    let mut covered = 0usize;
    let mut ci = start_ci;
    while ci < chunks.len() && chunks[ci].uncomp_off < u_end {
        let c = &chunks[ci];
        let mut raw = vec![0u8; c.comp_span];
        f.seek(SeekFrom::Start(c.file_off))?;
        f.read_exact(&mut raw)?;
        let dec = decompress_rds5_chunk(&raw, c, bc_tables)?;
        let seg_s = u_start.max(c.uncomp_off);
        let seg_e = u_end.min(c.uncomp_off + c.uncomp_len as u64);
        if seg_e > seg_s {
            let dst_off = (seg_s - u_start) as usize;
            let src_off = (seg_s - c.uncomp_off) as usize;
            let n = (seg_e - seg_s) as usize;
            out[dst_off..dst_off + n].copy_from_slice(&dec[src_off..src_off + n]);
            covered += n;
        }
        ci += 1;
    }
    anyhow::ensure!(
        covered == u_len,
        "incomplete xbox tex read: covered={covered} != u_len={u_len}"
    );
    Ok(out)
}

fn detile_ground_truth(
    desc: &TextureDesc,
    xbox_tex: &Texture,
    xbox_slice_major: &[u8],
) -> Result<Vec<GroundTruthSub>> {
    let layout = &xbox_tex.planes[0].layout;
    let fmt = addrlib::format(desc.format).context("unknown format")?;
    let bpe = fmt.bytes as usize;
    let slices = if desc.dimension == Dimension::Tex3d {
        1
    } else {
        desc.depth_or_array.max(1)
    };
    let mips = layout.mips.len() as u32;
    let mut out = Vec::with_capacity((slices * mips) as usize);
    for s in 0..slices {
        for m in 0..mips {
            let mip = &layout.mips[m as usize];
            let row_bytes = mip.width as usize * bpe;
            let rows = mip.height as usize;
            let depth = mip.depth as usize;
            let slice_pitch = row_bytes * rows;
            let mut tight = vec![0u8; slice_pitch * depth];
            layout
                .detile(xbox_slice_major, m, s, &mut tight, row_bytes, slice_pitch)
                .map_err(|e| anyhow::anyhow!("detile s={s} m={m} failed: {e:?}"))?;
            out.push(GroundTruthSub {
                slice: s,
                mip: m,
                row_bytes,
                rows,
                depth,
                tight_bytes: tight,
            });
        }
    }
    Ok(out)
}

/// Packs tight linear subresources into exact pure PC D3D12 linear buffer (256B row pitch, 512B align).
/// Takes ZERO `ID3D12Device` parameters!
fn pack_subresources_pc_d3d12_linear_pure(
    desc: &TextureDesc,
    gt: &[GroundTruthSub],
) -> Result<(Vec<u8>, PcLinearFootprints)> {
    let linear = pc_v2_layout::compute_pc_copyable_footprints(
        crate::to_pc_dim(desc.dimension),
        desc.width,
        desc.height,
        desc.depth_or_array,
        desc.mips,
        desc.format,
    )
    .map_err(|e| anyhow::anyhow!("pure PC linear footprint failed: {e}"))?;
    anyhow::ensure!(
        gt.len() == linear.subs.len(),
        "gt sub count {} != linear sub count {}",
        gt.len(),
        linear.subs.len()
    );
    let mut buf = vec![0u8; linear.total_bytes as usize];
    for (si, (sub, fp)) in gt.iter().zip(linear.subs.iter()).enumerate() {
        let pitch = fp.row_pitch as usize;
        let d_rows = fp.num_rows as usize;
        let d_row_bytes = fp.row_size_bytes as usize;
        anyhow::ensure!(
            sub.row_bytes == d_row_bytes
                && sub.rows == d_rows
                && sub.depth == fp.fp_depth as usize,
            "footprint mismatch sub[{si}]: gt=({}x{}x{}) vs pure_d3d=({}x{}x{})",
            sub.row_bytes,
            sub.rows,
            sub.depth,
            d_row_bytes,
            d_rows,
            fp.fp_depth
        );
        let slice_pitch = pitch * d_rows;
        for z in 0..sub.depth {
            for y in 0..sub.rows {
                let s_off = (z * sub.rows + y) * sub.row_bytes;
                let d_off = fp.offset as usize + z * slice_pitch + y * pitch;
                buf[d_off..d_off + sub.row_bytes]
                    .copy_from_slice(&sub.tight_bytes[s_off..s_off + sub.row_bytes]);
            }
        }
    }
    Ok((buf, linear))
}

/// Compile-time isolation boundary for post-GPU-readback reference ground truth.
///
/// The private `tight_bytes` inside `LevelOracle` CANNOT be read by any upload path outside this module;
/// the ONLY exposed operation on reference pixel/BC-block data is `verify_sub(...)` against a GPU READBACK buffer.
mod oracle_isolation {
    use super::GroundTruthSub;
    use crate::addrlib::TextureDesc;
    use anyhow::{Result, bail};
    use windows::Win32::Graphics::Direct3D12::D3D12_PLACED_SUBRESOURCE_FOOTPRINT;

    pub struct LevelOracle {
        desc: TextureDesc,
        subs: Vec<GroundTruthSub>,
    }

    impl LevelOracle {
        pub fn new(desc: TextureDesc, subs: Vec<GroundTruthSub>) -> Self {
            Self { desc, subs }
        }

        pub fn desc(&self) -> &TextureDesc {
            &self.desc
        }

        /// Compare valid texels/BC-blocks in a GPU READBACK buffer against private ground-truth tight bytes,
        /// explicitly EXCLUDING row padding `[row_bytes .. row_pitch]`.
        pub fn verify_sub(
            &self,
            rb_slice: &[u8],
            fp: &D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
            sub_idx: usize,
        ) -> Result<usize> {
            let gt = &self.subs[sub_idx];
            let pitch = fp.Footprint.RowPitch as usize;
            let slice_pitch = pitch * gt.rows;
            let mut checked = 0usize;
            for z in 0..gt.depth {
                for y in 0..gt.rows {
                    let rb_off = fp.Offset as usize + z * slice_pitch + y * pitch;
                    let gt_off = (z * gt.rows + y) * gt.row_bytes;
                    let got = &rb_slice[rb_off..rb_off + gt.row_bytes];
                    let exp = &gt.tight_bytes[gt_off..gt_off + gt.row_bytes];
                    if got != exp {
                        let first_diff = got
                            .iter()
                            .zip(exp.iter())
                            .position(|(a, b)| a != b)
                            .unwrap_or(0);
                        bail!(
                            "PIXEL/BLOCK MISMATCH s={} m={} z={z} y={y} x_byte={first_diff}: got={:#04x} exp={:#04x}",
                            gt.slice,
                            gt.mip,
                            got[first_diff],
                            exp[first_diff]
                        );
                    }
                    checked += gt.row_bytes;
                }
            }
            Ok(checked)
        }
    }

    pub struct SampleOracle {
        pub category: &'static str,
        pub src_pack_rel: String,
        pub src_tex_idx: usize,
        pub desc: TextureDesc,
        pub xbox_disk_bytes: usize,
        levels: Vec<LevelOracle>,
    }

    impl SampleOracle {
        pub fn new(
            category: &'static str,
            src_pack_rel: String,
            src_tex_idx: usize,
            desc: TextureDesc,
            xbox_disk_bytes: usize,
            levels: Vec<LevelOracle>,
        ) -> Self {
            Self {
                category,
                src_pack_rel,
                src_tex_idx,
                desc,
                xbox_disk_bytes,
                levels,
            }
        }

        pub fn level(&self, idx: usize) -> &LevelOracle {
            &self.levels[idx]
        }
    }
}

use oracle_isolation::{LevelOracle, SampleOracle};

fn fmt_usize_list(v: &[usize]) -> String {
    v.iter()
        .map(|x| x.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

fn fmt_u32_list(v: &[u32]) -> String {
    v.iter()
        .map(|x| x.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

fn fmt_range_list(v: &[(u64, u64)]) -> String {
    v.iter()
        .map(|(s, e)| format!("{s}..{e}"))
        .collect::<Vec<_>>()
        .join(";")
}

fn append_tracker_trace(
    trace_tsv: &mut String,
    sample_idx: usize,
    category: &str,
    mode: &str,
    tracker: &PagedDiskStreamTracker,
) -> Result<()> {
    use std::fmt::Write as _;
    for rec in tracker.history() {
        writeln!(
            trace_tsv,
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            sample_idx,
            category,
            mode,
            rec.step_idx,
            rec.action,
            rec.level_idx,
            rec.req_start,
            rec.req_end,
            fmt_usize_list(&rec.rds5_chunk_indices),
            fmt_range_list(&rec.file_read_ranges),
            rec.file_bytes_read,
            rec.decompressed_chunk_bytes,
            rec.cpu_resident_bytes,
            fmt_usize_list(&rec.resident_levels),
            fmt_u32_list(&rec.resident_mips),
            rec.readback_subs,
            rec.readback_valid_bytes,
        )?;
    }
    Ok(())
}

/// Uploads ONLY `mips_to_upload` from resident slots of `tracker` (ZERO pre-read buffer, ZERO ground-truth backfill!)
/// into `sp_res`, then reads back ONLY `mips_to_readback` from `sp_res` and checks valid bytes against `oracle`.
fn upload_from_tracker_and_verify_sparse_single(
    gpu: &mut GpuExec,
    sp_res: &ID3D12Resource,
    disk: &PcV2SparseDiskLayout,
    tracker: &PagedDiskStreamTracker,
    mips_to_upload: &[u32],
    mips_to_readback: &[u32],
    oracle: &LevelOracle,
) -> Result<(usize, usize)> {
    if !mips_to_upload.is_empty() {
        let mut up_ops: Vec<(u32, D3D12_PLACED_SUBRESOURCE_FOOTPRINT, usize, usize, usize)> =
            Vec::with_capacity(mips_to_upload.len());
        let mut cur_up = 0u64;
        for &m in mips_to_upload {
            let slot_idx = if m < disk.canon_num_std {
                m as usize
            } else {
                disk.canon_num_std as usize
            };
            anyhow::ensure!(
                tracker.is_resident(slot_idx),
                "refusing upload of mip {m}: disk slot[{slot_idx}] is not resident in CPU tracker"
            );
            let slot_off = disk.canon_slots[slot_idx].off_in_slice;
            let rel_off = disk.mip_off_in_slice[m as usize]
                .checked_sub(slot_off)
                .context("mip offset precedes owning disk slot")?;
            let sub = disk.linear.slice0_sub(m);
            let sz = sub.sub_exact_bytes as usize;
            cur_up = (cur_up + 511) & !511;
            let fp = sub_to_d3d12_fp(sub, disk.format, cur_up);
            up_ops.push((m, fp, slot_idx, rel_off, sz));
            cur_up += sz as u64;
        }
        let up_buf = gpu.create_buffer(
            D3D12_HEAP_TYPE_UPLOAD,
            D3D12_RESOURCE_STATE_GENERIC_READ,
            cur_up,
        )?;
        unsafe {
            let mut ptr: *mut c_void = std::ptr::null_mut();
            up_buf.Map(0, None, Some(&mut ptr))?;
            let dst_slice = std::slice::from_raw_parts_mut(ptr.cast::<u8>(), cur_up as usize);
            for &(_, fp, slot_idx, rel_off, sz) in &up_ops {
                let slot_buf = tracker
                    .level_bytes(slot_idx)
                    .context("missing resident slot buffer during upload")?;
                // SINGLE CONTIGUOUS MEMCPY from on-demand disk-paged slot buffer (ZERO row-by-row repacking!)
                dst_slice[fp.Offset as usize..fp.Offset as usize + sz]
                    .copy_from_slice(&slot_buf[rel_off..rel_off + sz]);
            }
            up_buf.Unmap(0, None);
        }
        gpu.reset_list()?;
        gpu.transition(
            sp_res,
            D3D12_RESOURCE_STATE_COMMON,
            D3D12_RESOURCE_STATE_COPY_DEST,
        );
        for &(sub, fp, _, _, _) in &up_ops {
            gpu.copy_buf_to_subres(sp_res, sub, &up_buf, fp);
        }
        gpu.transition(
            sp_res,
            D3D12_RESOURCE_STATE_COPY_DEST,
            D3D12_RESOURCE_STATE_COMMON,
        );
        gpu.exec_and_wait()?;
    }

    let mut rb_ops = Vec::with_capacity(mips_to_readback.len());
    let mut cur_rb = 0u64;
    for &m in mips_to_readback {
        cur_rb = (cur_rb + 511) & !511;
        let sub = disk.linear.slice0_sub(m);
        let fp = sub_to_d3d12_fp(sub, disk.format, cur_rb);
        rb_ops.push((m, fp));
        cur_rb += sub.sub_exact_bytes;
    }
    let rb_buf = gpu.create_buffer(
        D3D12_HEAP_TYPE_READBACK,
        D3D12_RESOURCE_STATE_COPY_DEST,
        cur_rb,
    )?;
    gpu.reset_list()?;
    gpu.transition(
        sp_res,
        D3D12_RESOURCE_STATE_COMMON,
        D3D12_RESOURCE_STATE_COPY_SOURCE,
    );
    for &(sub, fp) in &rb_ops {
        gpu.copy_subres_to_buf(&rb_buf, fp, sp_res, sub);
    }
    gpu.transition(
        sp_res,
        D3D12_RESOURCE_STATE_COPY_SOURCE,
        D3D12_RESOURCE_STATE_COMMON,
    );
    gpu.exec_and_wait()?;

    let mut checked_bytes = 0usize;
    unsafe {
        let mut ptr: *mut c_void = std::ptr::null_mut();
        rb_buf.Map(0, None, Some(&mut ptr))?;
        let rb_slice = std::slice::from_raw_parts(ptr.cast::<u8>(), cur_rb as usize);
        for &(sub, fp) in &rb_ops {
            checked_bytes += oracle.verify_sub(rb_slice, &fp, sub as usize)?;
        }
        rb_buf.Unmap(0, None);
    }
    Ok((checked_bytes, rb_ops.len()))
}

/// Uploads ONLY `entries_to_upload` (from resident slots of `tracker`, in `level-entry-major` slice order)
/// into `arr_res`, then reads back ALL `(slice, mip)` for `mips_to_readback` across all slices.
fn upload_from_tracker_and_verify_array(
    gpu: &mut GpuExec,
    arr_res: &ID3D12Resource,
    disk: &PcV2SparseDiskLayout,
    tracker: &PagedDiskStreamTracker,
    entries_to_upload: &[usize],
    mips_to_readback: &[u32],
    oracle: &LevelOracle,
) -> Result<(usize, usize)> {
    if !entries_to_upload.is_empty() {
        let mut up_ops: Vec<(u32, D3D12_PLACED_SUBRESOURCE_FOOTPRINT, usize, usize, usize)> =
            Vec::new();
        let mut cur_up = 0u64;
        for &eidx in entries_to_upload {
            let ent = disk.disk_entries[eidx];
            anyhow::ensure!(
                tracker.is_resident(eidx),
                "refusing array upload of entry[{eidx}]: not resident in CPU tracker"
            );
            for s in 0..disk.slices {
                let slice_base_in_entry = (s as usize) * ent.part_bytes_per_slice;
                for m in ent.mip_start..ent.mip_end {
                    let rel_m = disk.mip_off_in_slice[m as usize]
                        .checked_sub(ent.off_in_slice)
                        .context("array mip offset precedes entry off_in_slice")?;
                    let sub = disk.linear.slice0_sub(m);
                    let sz = sub.sub_exact_bytes as usize;
                    cur_up = (cur_up + 511) & !511;
                    let fp = sub_to_d3d12_fp(sub, disk.format, cur_up);
                    up_ops.push((s * disk.mips + m, fp, eidx, slice_base_in_entry + rel_m, sz));
                    cur_up += sz as u64;
                }
            }
        }
        let up_buf = gpu.create_buffer(
            D3D12_HEAP_TYPE_UPLOAD,
            D3D12_RESOURCE_STATE_GENERIC_READ,
            cur_up,
        )?;
        unsafe {
            let mut ptr: *mut c_void = std::ptr::null_mut();
            up_buf.Map(0, None, Some(&mut ptr))?;
            let dst_slice = std::slice::from_raw_parts_mut(ptr.cast::<u8>(), cur_up as usize);
            for &(_, fp, eidx, src_off, sz) in &up_ops {
                let ent_buf = tracker
                    .level_bytes(eidx)
                    .context("missing resident array entry buffer")?;
                dst_slice[fp.Offset as usize..fp.Offset as usize + sz]
                    .copy_from_slice(&ent_buf[src_off..src_off + sz]);
            }
            up_buf.Unmap(0, None);
        }
        gpu.reset_list()?;
        gpu.transition(
            arr_res,
            D3D12_RESOURCE_STATE_COMMON,
            D3D12_RESOURCE_STATE_COPY_DEST,
        );
        for &(sub, fp, _, _, _) in &up_ops {
            gpu.copy_buf_to_subres(arr_res, sub, &up_buf, fp);
        }
        gpu.transition(
            arr_res,
            D3D12_RESOURCE_STATE_COPY_DEST,
            D3D12_RESOURCE_STATE_COMMON,
        );
        gpu.exec_and_wait()?;
    }

    let mut rb_ops = Vec::with_capacity((disk.slices as usize) * mips_to_readback.len());
    let mut cur_rb = 0u64;
    for s in 0..disk.slices {
        for &m in mips_to_readback {
            cur_rb = (cur_rb + 511) & !511;
            let sub = disk.linear.slice0_sub(m);
            let fp = sub_to_d3d12_fp(sub, disk.format, cur_rb);
            rb_ops.push((s * disk.mips + m, fp));
            cur_rb += sub.sub_exact_bytes;
        }
    }
    let rb_buf = gpu.create_buffer(
        D3D12_HEAP_TYPE_READBACK,
        D3D12_RESOURCE_STATE_COPY_DEST,
        cur_rb,
    )?;
    gpu.reset_list()?;
    gpu.transition(
        arr_res,
        D3D12_RESOURCE_STATE_COMMON,
        D3D12_RESOURCE_STATE_COPY_SOURCE,
    );
    for &(sub, fp) in &rb_ops {
        gpu.copy_subres_to_buf(&rb_buf, fp, arr_res, sub);
    }
    gpu.transition(
        arr_res,
        D3D12_RESOURCE_STATE_COPY_SOURCE,
        D3D12_RESOURCE_STATE_COMMON,
    );
    gpu.exec_and_wait()?;

    let mut checked_bytes = 0usize;
    unsafe {
        let mut ptr: *mut c_void = std::ptr::null_mut();
        rb_buf.Map(0, None, Some(&mut ptr))?;
        let rb_slice = std::slice::from_raw_parts(ptr.cast::<u8>(), cur_rb as usize);
        for &(sub, fp) in &rb_ops {
            checked_bytes += oracle.verify_sub(rb_slice, &fp, sub as usize)?;
        }
        rb_buf.Unmap(0, None);
    }
    Ok((checked_bytes, rb_ops.len()))
}

pub fn run_sample_v2(
    src_root: &Path,
    legacy_assets_root: &Path,
    out_dir: &Path,
    tag: &str,
    warp: bool,
    d3d12_debug: bool,
    gbv: bool,
    reuse_cooked: bool,
) -> Result<()> {
    let sample_v2_path = out_dir.join("sample_pc_v2.ttpf");
    // Fail-closed FIRST when --reuse-cooked is requested: missing archive MUST exit non-zero without creating any file!
    let reuse_pre_meta = if reuse_cooked {
        Some(
            pc_v2_layout::ensure_reuse_cooked_present(&sample_v2_path)
                .map_err(|e| anyhow::anyhow!(e))?,
        )
    } else {
        None
    };

    std::fs::create_dir_all(out_dir)?;
    let dev_info = create_d3d12_device(warp, d3d12_debug, gbv)?;
    let adapter_name = dev_info.adapter_name.clone();
    let mut gpu = GpuExec::new(dev_info.device, dev_info.gbv_active)?;
    let bc_tables = bcpack::Tables::builtin()?;
    let files = collect_ttpf_files(src_root)?;
    anyhow::ensure!(files.len() == 57, "expected 57 source .ttpf files");

    println!(
        "=== R2-09 SAMPLE-V2 ({tag}) adapter='{}' (ven={:#06x} dev={:#06x} software={}) warp={warp} reuse_cooked={reuse_cooked} debug_req={} debug_active={} gbv_req={} gbv_active={} gbv_dev_mode={} gbv_cl_mode={} iq_verified={} ===",
        adapter_name,
        dev_info.vendor_id,
        dev_info.device_id,
        dev_info.is_software,
        dev_info.debug_requested,
        dev_info.debug_active,
        dev_info.gbv_requested,
        dev_info.gbv_active,
        dev_info.gbv_patch_mode,
        gpu.cl_gbv_patch_mode,
        dev_info.info_queue_verified
    );

    // 1. Scan all 57 packs' chunk 0 to select 11 DISTINCT real representative samples:
    //    - Original 9 R45 categories preserved intact,
    //    - Plus 2 real divergent shapes (2048x2048 m=10 BC1 single-slice + 512x512x2/3 m=8 BC1 array).
    //    Never hardcode adapter tiling outcomes; actual live vs canonical diffs are queried at runtime.
    let mut cand_small_4kb: Option<SelectedSample> = None;
    let mut cand_bit59_cube: Option<SelectedSample> = None;
    let mut cand_sparse_single: Option<SelectedSample> = None;
    let mut cand_sparse_array: Option<SelectedSample> = None;
    let mut cand_narrow_nonsq_sparse: Option<SelectedSample> = None;
    let mut cand_packed_heavy: Option<(u32, SelectedSample)> = None;
    let mut cand_max_boundary: Option<(u64, SelectedSample)> = None;
    let mut cand_uncomp_2d: Option<SelectedSample> = None;
    let mut cand_3d_tex: Option<SelectedSample> = None;
    let mut cand_divergent_2k_bc1: Option<(u8, SelectedSample)> = None; // prio 2: fmt 71, prio 1: fmt 72
    let mut cand_divergent_array_bc1: Option<(u8, SelectedSample)> = None; // prio 3: 512x512x2/3 m=8 f71 m1>=1

    for (rel, path) in &files {
        let (_, _, _, _, textures) = parse_rds5_header_and_etpf(path, &bc_tables)?;
        for etex in textures {
            let d = etex.desc;
            let slices = if d.dimension == Dimension::Tex3d {
                1
            } else {
                d.depth_or_array
            };

            if cand_small_4kb.is_none()
                && !etex.is_64kb_d
                && !etex.bit59
                && d.dimension == Dimension::Tex2d
                && slices == 1
                && d.mips >= 5
                && d.width <= 128
                && d.height <= 128
                && d.width == d.height
            {
                cand_small_4kb = Some(SelectedSample {
                    category: "small_4kb_b0_narrow_mips",
                    src_pack_rel: rel.clone(),
                    src_pack_path: path.clone(),
                    etex: etex.clone(),
                });
            }
            if cand_bit59_cube.is_none()
                && !etex.is_64kb_d
                && etex.bit59
                && etex.has_lut
                && slices == 6
            {
                let entry_count = etex.m1 + u32::from(etex.m0 > 0);
                if entry_count >= 2 && d.mips >= 5 {
                    cand_bit59_cube = Some(SelectedSample {
                        category: "bit59_4kb_packed_cubemap_arr6",
                        src_pack_rel: rel.clone(),
                        src_pack_path: path.clone(),
                        etex: etex.clone(),
                    });
                }
            }
            if cand_sparse_single.is_none()
                && etex.is_64kb_d
                && d.dimension == Dimension::Tex2d
                && slices == 1
                && d.width == 2048
                && d.height == 2048
                && d.mips >= 10
                && d.format == 99
            {
                cand_sparse_single = Some(SelectedSample {
                    category: "sparse_64kb_single_2k_bc7_progressive",
                    src_pack_rel: rel.clone(),
                    src_pack_path: path.clone(),
                    etex: etex.clone(),
                });
            }
            if cand_sparse_array.is_none()
                && etex.is_64kb_d
                && d.dimension == Dimension::Tex2d
                && slices >= 3
                && slices <= 32
                && d.width >= 256
                && d.mips >= 7
                && etex.m1 >= 1
            {
                cand_sparse_array = Some(SelectedSample {
                    category: "sparse_64kb_multislice_array",
                    src_pack_rel: rel.clone(),
                    src_pack_path: path.clone(),
                    etex: etex.clone(),
                });
            }
            if cand_narrow_nonsq_sparse.is_none()
                && etex.is_64kb_d
                && d.dimension == Dimension::Tex2d
                && slices == 1
                && ((d.width == 2048 && d.height == 512) || (d.width == 1024 && d.height == 2048))
                && d.mips >= 8
            {
                cand_narrow_nonsq_sparse = Some(SelectedSample {
                    category: "sparse_64kb_nonsquare_narrow_mips",
                    src_pack_rel: rel.clone(),
                    src_pack_path: path.clone(),
                    etex: etex.clone(),
                });
            }
            if etex.is_64kb_d && d.dimension == Dimension::Tex2d && slices == 1 {
                let tail_mips = d
                    .mips
                    .saturating_sub(etex.xbox_tex.planes[0].layout.first_tail_mip);
                if cand_packed_heavy
                    .as_ref()
                    .is_none_or(|(best, _)| tail_mips > *best)
                {
                    cand_packed_heavy = Some((
                        tail_mips,
                        SelectedSample {
                            category: "sparse_64kb_packed_tail_heavy",
                            src_pack_rel: rel.clone(),
                            src_pack_path: path.clone(),
                            etex: etex.clone(),
                        },
                    ));
                }
            }
            if etex.is_64kb_d && d.dimension == Dimension::Tex2d {
                let metric = etex.xbox_tex.size;
                if cand_max_boundary
                    .as_ref()
                    .is_none_or(|(best, _)| metric > *best)
                {
                    cand_max_boundary = Some((
                        metric,
                        SelectedSample {
                            category: "max_boundary_largest_sparse",
                            src_pack_rel: rel.clone(),
                            src_pack_path: path.clone(),
                            etex: etex.clone(),
                        },
                    ));
                }
            }
            if cand_uncomp_2d.is_none()
                && !etex.is_64kb_d
                && d.dimension == Dimension::Tex2d
                && slices == 1
                && addrlib::format(d.format).is_some_and(|f| f.block == 1)
                && d.mips >= 3
            {
                cand_uncomp_2d = Some(SelectedSample {
                    category: "uncompressed_4kb_2d_narrow",
                    src_pack_rel: rel.clone(),
                    src_pack_path: path.clone(),
                    etex: etex.clone(),
                });
            }
            if cand_3d_tex.is_none() && d.dimension == Dimension::Tex3d {
                cand_3d_tex = Some(SelectedSample {
                    category: "tex3d_4kb_volume",
                    src_pack_rel: rel.clone(),
                    src_pack_path: path.clone(),
                    etex: etex.clone(),
                });
            }
            // [10] Real divergent single-slice candidate: 2048x2048 m=10 BC1 (format 71 preferred, else 72)
            if etex.is_64kb_d
                && d.dimension == Dimension::Tex2d
                && slices == 1
                && d.width == 2048
                && d.height == 2048
                && d.mips == 10
                && (d.format == 71 || d.format == 72)
            {
                let prio = if d.format == 71 { 2u8 } else { 1u8 };
                if cand_divergent_2k_bc1
                    .as_ref()
                    .is_none_or(|(best, _)| prio > *best)
                {
                    cand_divergent_2k_bc1 = Some((
                        prio,
                        SelectedSample {
                            category: "sparse_64kb_divergent_2k_bc1",
                            src_pack_rel: rel.clone(),
                            src_pack_path: path.clone(),
                            etex: etex.clone(),
                        },
                    ));
                }
            }
            // [11] Real divergent multi-slice array candidate: 512x512x(2..=3) m=8 BC1 (prefer m1>=1), else 256x256x64 m=9 BC1
            if etex.is_64kb_d && d.dimension == Dimension::Tex2d && slices > 1 && d.format == 71 {
                let prio = if d.width == 512 && d.height == 512 && (2..=3).contains(&slices) && d.mips == 8 {
                    if etex.m1 >= 1 { 3u8 } else { 2u8 }
                } else if d.width == 256 && d.height == 256 && slices == 64 && d.mips == 9 {
                    1u8
                } else {
                    0u8
                };
                if prio > 0
                    && cand_divergent_array_bc1
                        .as_ref()
                        .is_none_or(|(best, _)| prio > *best)
                {
                    cand_divergent_array_bc1 = Some((
                        prio,
                        SelectedSample {
                            category: "sparse_64kb_divergent_array_bc1",
                            src_pack_rel: rel.clone(),
                            src_pack_path: path.clone(),
                            etex: etex.clone(),
                        },
                    ));
                }
            }
        }
    }

    let mut samples: Vec<SelectedSample> = Vec::new();
    for opt in [
        cand_small_4kb,
        cand_bit59_cube,
        cand_sparse_single,
        cand_sparse_array,
        cand_narrow_nonsq_sparse,
        cand_packed_heavy.map(|(_, s)| s),
        cand_max_boundary.map(|(_, s)| s),
        cand_uncomp_2d,
        cand_3d_tex,
        cand_divergent_2k_bc1.map(|(_, s)| s),
        cand_divergent_array_bc1.map(|(_, s)| s),
    ] {
        if let Some(s) = opt {
            samples.push(s);
        }
    }
    anyhow::ensure!(
        samples.len() == 11,
        "expected all 11 sample categories, found {}",
        samples.len()
    );

    // 2. Phase 1 (Cook / Reuse-Prepare + Oracle Isolation):
    //    - When `reuse_cooked == false`: cook `sample_pc_v2.ttpf` from source packs using PURE `pc_v2_layout`,
    //      then explicitly DROP every cook-time payload & chunk slice BEFORE entering the tested read phase!
    //    - When `reuse_cooked == true`: NEVER build `v2_payload`/`chunk_slices` and NEVER write `sample_pc_v2.ttpf`;
    //      validate the existing file strictly against expected PC v2 descriptors/LUT/uncomp_total (fail-closed, untouched).
    //    - Wrap reference ground truth inside `SampleOracle` (private `tight_bytes`), making it compile-time impossible
    //      for the tested streaming upload path to read or backfill from ground truth!
    let (oracles, parsed, expected_descs, expected_lut32, expected_uncomp_total, pre_len, pre_sha256, canonical_v2_path) = {
        struct PreparedMeta {
            oracle: SampleOracle,
            v2_lo: u64,
            v2_hi: u64,
            v2_len: usize,
            level_chunk_spans: Vec<(usize, usize)>,
            v2_payload: Option<Vec<u8>>, // Always `None` in `--reuse-cooked` mode; dropped at end of Phase 1!
        }

        let mut pc_lut32 = TTPF_4KB_LEVEL_SIZE_LUT;
        let mut lut_alloc = |sz: usize| -> Result<usize> {
            pc_v2_layout::alloc_pc_v2_lut_slot(&mut pc_lut32, sz)
                .map_err(|e| anyhow::anyhow!("PC LUT32 allocation failed for {sz}: {e}"))
        };

        let mut prepared: Vec<PreparedMeta> = Vec::with_capacity(samples.len());
        for samp in &samples {
            let (_, _, chunks, _, _) = parse_rds5_header_and_etpf(&samp.src_pack_path, &bc_tables)?;
            let etex = &samp.etex;

            if etex.is_64kb_d {
                let xbox_span = etex.xbox_tex.size as usize;
                let xbox_disk = read_xbox_tex_disk_bytes(
                    &samp.src_pack_path,
                    &chunks,
                    etex.uncomp_off,
                    xbox_span,
                    &bc_tables,
                )?;
                let xbox_mem = if let Some(arr_entries) = compute_64kb_array_level_entries(etex)? {
                    let slices = etex.desc.depth_or_array.max(1) as usize;
                    let slice_sz = etex.xbox_tex.planes[0].layout.slice_size as usize;
                    let mut mem = vec![0u8; xbox_span];
                    for &(off_s, part) in &arr_entries {
                        let base = off_s * slices;
                        for s in 0..slices {
                            let doff = base + s * part;
                            let moff = s * slice_sz + off_s;
                            mem[moff..moff + part].copy_from_slice(&xbox_disk[doff..doff + part]);
                        }
                    }
                    mem
                } else {
                    xbox_disk
                };
                let gt = detile_ground_truth(&etex.desc, &etex.xbox_tex, &xbox_mem)?;
                // Pure adapter-independent PC v2 sparse disk layout (ZERO GPU input!)
                let disk_layout = pc_v2_layout::compute_pc_v2_sparse_disk_layout(
                    &crate::to_pc_desc(&etex.desc),
                    etex.lo,
                )
                    .map_err(|e| anyhow::anyhow!("pure sparse layout failed for {}: {e}", samp.category))?;
                let v2_payload = if !reuse_cooked {
                    let mut pc_mem = vec![0u8; disk_layout.total_bytes];
                    for sub in &gt {
                        let m = sub.mip as usize;
                        let sub_fp = disk_layout.linear.slice0_sub(sub.mip);
                        let pitch = sub_fp.row_pitch as usize;
                        let slice_pitch = pitch * sub.rows;
                        let base_off = (sub.slice as usize) * disk_layout.slice_bytes
                            + disk_layout.mip_off_in_slice[m];
                        for z in 0..sub.depth {
                            for y in 0..sub.rows {
                                let s_off = (z * sub.rows + y) * sub.row_bytes;
                                let d_off = base_off + z * slice_pitch + y * pitch;
                                pc_mem[d_off..d_off + sub.row_bytes]
                                    .copy_from_slice(&sub.tight_bytes[s_off..s_off + sub.row_bytes]);
                            }
                        }
                    }
                    Some(
                        pc_v2_layout::scatter_sparse_slice_major_to_disk(&disk_layout, &pc_mem)
                            .map_err(|e| anyhow::anyhow!("scatter failed: {e}"))?,
                    )
                } else {
                    None
                };
                // Align RDS5 chunk boundaries strictly to disk streaming levels so incremental reads never straddle levels!
                let level_chunk_spans = pc_v2_layout::sparse_level_chunk_spans(&disk_layout)
                    .map_err(|e| anyhow::anyhow!("sparse level spans failed for {}: {e}", samp.category))?;
                prepared.push(PreparedMeta {
                    oracle: SampleOracle::new(
                        samp.category,
                        samp.src_pack_rel.clone(),
                        etex.index,
                        etex.desc,
                        xbox_span,
                        vec![LevelOracle::new(etex.desc, gt)],
                    ),
                    v2_lo: etex.lo,
                    v2_hi: etex.hi,
                    v2_len: disk_layout.total_bytes,
                    level_chunk_spans,
                    v2_payload,
                });
            } else if let Some(levels) = compute_4kb_packed_levels(etex)? {
                let xbox_span: usize = levels.iter().map(|l| l.disk_len).sum();
                let xbox_disk = read_xbox_tex_disk_bytes(
                    &samp.src_pack_path,
                    &chunks,
                    etex.uncomp_off,
                    xbox_span,
                    &bc_tables,
                )?;
                let mut level_oracles = Vec::new();
                let mut v2_payload_buf = if !reuse_cooked { Some(Vec::new()) } else { None };
                let mut v2_total_len = 0usize;
                let mut level_chunk_spans = Vec::new();
                let mut new_hi = etex.hi & !0x0007_FFFF_FFE0_0000u64;
                for lv in &levels {
                    let src_slice = &xbox_disk[lv.rel_off..lv.rel_off + lv.xbox_tex.size as usize];
                    let gt = detile_ground_truth(&lv.desc, &lv.xbox_tex, src_slice)?;
                    let sh_fp = pc_v2_layout::compute_pc_copyable_footprints(
                        crate::to_pc_dim(lv.desc.dimension),
                        lv.desc.width,
                        lv.desc.height,
                        lv.desc.depth_or_array,
                        lv.desc.mips,
                        lv.desc.format,
                    )
                    .map_err(|e| anyhow::anyhow!("pure bit59 footprint failed: {e}"))?;
                    let lv_disk_len = pc_v2_layout::align_pc_v2_4kb_span(sh_fp.total_bytes);
                    let lut_idx = lut_alloc(lv_disk_len)?;
                    new_hi |= ((lut_idx as u64) & 0x1F) << (21 + 5 * lv.level_idx);
                    if let Some(ref mut pay) = v2_payload_buf {
                        let (pc_lv_raw, _) = pack_subresources_pc_d3d12_linear_pure(&lv.desc, &gt)?;
                        let mut padded = vec![0u8; lv_disk_len];
                        padded[..pc_lv_raw.len()].copy_from_slice(&pc_lv_raw);
                        pay.extend_from_slice(&padded);
                    }
                    level_chunk_spans.push((v2_total_len, lv_disk_len));
                    v2_total_len += lv_disk_len;
                    level_oracles.push(LevelOracle::new(lv.desc, gt));
                }
                prepared.push(PreparedMeta {
                    oracle: SampleOracle::new(
                        samp.category,
                        samp.src_pack_rel.clone(),
                        etex.index,
                        etex.desc,
                        xbox_span,
                        level_oracles,
                    ),
                    v2_lo: etex.lo,
                    v2_hi: new_hi,
                    v2_len: v2_total_len,
                    level_chunk_spans,
                    v2_payload: v2_payload_buf,
                });
            } else {
                let xbox_span = etex.xbox_tex.size as usize;
                let xbox_disk = read_xbox_tex_disk_bytes(
                    &samp.src_pack_path,
                    &chunks,
                    etex.uncomp_off,
                    xbox_span,
                    &bc_tables,
                )?;
                let gt = detile_ground_truth(&etex.desc, &etex.xbox_tex, &xbox_disk)?;
                let linear_fp = pc_v2_layout::compute_pc_copyable_footprints(
                    crate::to_pc_dim(etex.desc.dimension),
                    etex.desc.width,
                    etex.desc.height,
                    etex.desc.depth_or_array,
                    etex.desc.mips,
                    etex.desc.format,
                )
                .map_err(|e| anyhow::anyhow!("pure 4KB footprint failed: {e}"))?;
                let v2_len = pc_v2_layout::align_pc_v2_4kb_span(linear_fp.total_bytes);
                let v2_payload = if !reuse_cooked {
                    let (pc_raw, _) = pack_subresources_pc_d3d12_linear_pure(&etex.desc, &gt)?;
                    let mut padded = vec![0u8; v2_len];
                    padded[..pc_raw.len()].copy_from_slice(&pc_raw);
                    Some(padded)
                } else {
                    None
                };
                prepared.push(PreparedMeta {
                    oracle: SampleOracle::new(
                        samp.category,
                        samp.src_pack_rel.clone(),
                        etex.index,
                        etex.desc,
                        xbox_span,
                        vec![LevelOracle::new(etex.desc, gt)],
                    ),
                    v2_lo: etex.lo,
                    v2_hi: etex.hi,
                    v2_len,
                    level_chunk_spans: vec![(0, v2_len)],
                    v2_payload,
                });
            }
        }

        // Compute deterministic expected ETPF descriptors & uncomp_total (independent of GPU & cook/reuse mode)
        let tex_count = prepared.len();
        let hdr_uncomp_len = ((16 + tex_count * 16 + 16 + 32 * 4 + 4095) & !4095) as u64;
        let mut cur_uncomp = hdr_uncomp_len;
        let mut chunk_slices: Vec<(u64, Vec<u8>)> = Vec::new();
        const MAX_CHUNK_UNCOMP: usize = 256 * 1024;

        for ent in &mut prepared {
            let u_off_4k = cur_uncomp / 4096;
            anyhow::ensure!(
                u_off_4k <= ETPF_MAX_OFFSET_4K,
                "sample ETPF 21-bit offset overflow"
            );
            ent.v2_hi = (ent.v2_hi & !ETPF_MAX_OFFSET_4K) | u_off_4k;
            let mut spans = ent.level_chunk_spans.clone();
            spans.sort_by_key(|&(off, _)| off);
            pc_v2_layout::validate_disjoint_full_coverage(&spans, ent.v2_len)
                .map_err(|e| anyhow::anyhow!("level chunk span check failed for {}: {e}", ent.oracle.category))?;
            if let Some(ref payload) = ent.v2_payload {
                anyhow::ensure!(payload.len() == ent.v2_len);
                for (rel_off, len) in spans {
                    let mut pos = 0usize;
                    while pos < len {
                        let take = (len - pos).min(MAX_CHUNK_UNCOMP);
                        chunk_slices.push((
                            cur_uncomp + (rel_off + pos) as u64,
                            payload[rel_off + pos..rel_off + pos + take].to_vec(),
                        ));
                        pos += take;
                    }
                }
            }
            cur_uncomp += ent.v2_len as u64;
        }
        let uncomp_total = cur_uncomp;
        let tex_descs: Vec<(u64, u64)> = prepared.iter().map(|e| (e.v2_lo, e.v2_hi)).collect();

        if !reuse_cooked {
            pc_v2_layout::write_pc_v2_ttpf_archive(
                &sample_v2_path,
                &tex_descs,
                &pc_lut32,
                &chunk_slices,
                hdr_uncomp_len,
                uncomp_total,
            )
            .map_err(|e| anyhow::anyhow!("write_pc_v2_ttpf_archive failed: {e}"))?;
        }
        // Explicitly DROP all cook-time buffers before integrity hash & isolated tested read phase!
        drop(chunk_slices);
        let oracles: Vec<SampleOracle> = prepared.into_iter().map(|e| e.oracle).collect();

        // Standalone streaming SHA-256 integrity pass (reads in 64 KiB chunks, retains 0 payload bytes)
        let (pre_len, pre_sha256) = if let Some(pre) = reuse_pre_meta {
            pre
        } else {
            pc_v2_layout::compute_file_sha256_and_len(&sample_v2_path)
                .map_err(|e| anyhow::anyhow!(e))?
        };
        let canonical_v2_path = std::fs::canonicalize(&sample_v2_path)
            .unwrap_or_else(|_| sample_v2_path.clone());

        // Validate archive header/descriptors/LUT (strict fail-closed; reads ONLY header + chunk 0!)
        let parsed = if reuse_cooked {
            pc_v2_layout::validate_reuse_cooked_matches(
                &sample_v2_path,
                &tex_descs,
                &pc_lut32,
                uncomp_total,
            )
            .map_err(|e| anyhow::anyhow!(e))?
        } else {
            pc_v2_layout::validate_reuse_cooked_matches(
                &sample_v2_path,
                &tex_descs,
                &pc_lut32,
                uncomp_total,
            )
            .map_err(|e| anyhow::anyhow!("freshly cooked archive failed strict validation: {e}"))?
        };

        (
            oracles,
            parsed,
            tex_descs,
            pc_lut32,
            uncomp_total,
            pre_len,
            pre_sha256,
            canonical_v2_path,
        )
    };

    // 4. Phase 2 — STRICTLY ISOLATED Tested Read & GPU Paged Streaming Verification:
    //    ZERO cook RAM in scope, ZERO whole-file `valid_bytes` in scope, ZERO access to ground-truth `tight_bytes`.
    //    Every byte uploaded to GPU comes strictly from `read_v2_range_traced` reading `sample_pc_v2.ttpf`.
    let mut report = String::new();
    let mut stream_trace_tsv = String::from(
        "sample_idx\tcategory\tmode\tstep\taction\tlevel\treq_start\treq_end\trds5_chunks\tfile_read_ranges\tfile_bytes_read\tdecomp_bytes\tcpu_res_bytes\tresident_levels\tresident_mips\treadback_subs\treadback_valid_bytes\n",
    );
    use std::fmt::Write as _;
    writeln!(report, "=== R2-09 ISOLATED SAMPLE-V2 INCREMENTAL DISK-PAGED GPU VERIFICATION ({tag}) ===")?;
    writeln!(
        report,
        "Adapter: '{}' (ven={:#06x}, dev={:#06x}, software={}, warp={warp}, reuse_cooked={reuse_cooked})",
        adapter_name, dev_info.vendor_id, dev_info.device_id, dev_info.is_software
    )?;
    writeln!(
        report,
        "Diagnostics verified: debug_req={} debug_active={} gbv_req={} gbv_active={} gbv_dev_patch_mode={} gbv_dev_max_msgs_per_cl={} gbv_cl_patch_mode={} info_queue_verified={}",
        dev_info.debug_requested,
        dev_info.debug_active,
        dev_info.gbv_requested,
        dev_info.gbv_active,
        dev_info.gbv_patch_mode,
        dev_info.gbv_max_msgs_per_cl,
        gpu.cl_gbv_patch_mode,
        dev_info.info_queue_verified
    )?;
    let pre_tag = if reuse_cooked { "REUSE_PRE" } else { "COOKED_PRE" };
    writeln!(
        report,
        "[SAMPLE_ARCHIVE_{pre_tag}] path={} len={} sha256={} uncomp_total={} rds5_chunks={}",
        canonical_v2_path.display(),
        pre_len,
        pre_sha256,
        parsed.uncomp_total,
        parsed.chunks.len()
    )?;
    writeln!(
        report,
        "Read-path isolation note: cook RAM dropped before Phase 2; reference ground truth sealed in SampleOracle (verify-only); trace records application-initiated File::open+seek+read_exact I/O (does not claim OS page-cache bypass)."
    )?;
    writeln!(
        report,
        "Zero-addrlib PC Native v2 Disk-Paged GPU Upload + Readback Results ({} textures):",
        oracles.len()
    )?;

    let mut total_valid_bytes_verified = 0usize;
    let mut total_subs_verified = 0usize;
    let mut total_progressive_stages_verified = 0usize;
    let mut divergent_single_verified = 0usize;
    let mut divergent_array_verified = 0usize;

    for (ti, ent) in oracles.iter().enumerate() {
        let (lo, hi) = parsed.etpf_descs[ti];
        let (desc, is_64kb_d, bit59, u_off) = pc_v2_layout::decode_etpf_desc_pure(lo, hi)
            .map_err(|e| anyhow::anyhow!("decode_etpf_desc_pure failed: {e}"))?;
        anyhow::ensure!(
            desc.width == ent.desc.width
                && desc.height == ent.desc.height
                && desc.mips == ent.desc.mips
                && desc.format == ent.desc.format
        );

        if is_64kb_d {
            // Query live adapter tiling ONLY for VRAM residency & fail-closed spec cross-check;
            // disk layout comes 100% from pure `pc_v2_layout::compute_pc_v2_sparse_disk_layout`.
            let sinfo = query_d3d12_shape_info(
                &gpu.device,
                crate::from_pc_dim(desc.dimension),
                desc.width,
                desc.height,
                desc.depth_or_array,
                desc.mips,
                desc.format,
                true,
            )?;
            let disk = pc_v2_layout::compute_pc_v2_sparse_disk_layout(&desc, lo)
                .map_err(|e| anyhow::anyhow!("pure disk layout failed: {e}"))?;
            let live = sinfo.live_tiling.as_ref().context("missing live tiling")?;
            let compat = sinfo.live_compat.as_ref().context("missing live compat")?;
            let gt_subs = ent.level(0);

            if disk.slices > 1 {
                // Multi-slice 64 KiB array: per-entry incremental disk-paged reading + slice-order check
                // + eviction (CPU buffer drop) + fresh disk re-read onto brand-new Committed GPU resource!
                let ranges: Vec<(u64, u64)> = disk
                    .disk_entries
                    .iter()
                    .map(|e| {
                        (
                            u_off + e.disk_rel_off as u64,
                            u_off + (e.disk_rel_off + e.disk_total_bytes) as u64,
                        )
                    })
                    .collect();
                let mip_ranges: Vec<Range<u32>> = disk
                    .disk_entries
                    .iter()
                    .map(|e| e.mip_start..e.mip_end)
                    .collect();
                let mut tracker = PagedDiskStreamTracker::new(ranges, mip_ranges);

                let res_desc = make_d3d12_desc(
                    crate::from_pc_dim(desc.dimension),
                    desc.width,
                    desc.height,
                    desc.depth_or_array,
                    desc.mips,
                    desc.format,
                    false,
                );
                let hp = D3D12_HEAP_PROPERTIES {
                    Type: D3D12_HEAP_TYPE_DEFAULT,
                    ..Default::default()
                };
                let mut arr_res_opt: Option<ID3D12Resource> = None;
                unsafe {
                    gpu.device.CreateCommittedResource(
                        &hp,
                        D3D12_HEAP_FLAG_NONE,
                        &res_desc,
                        D3D12_RESOURCE_STATE_COMMON,
                        None,
                        &mut arr_res_opt,
                    )?;
                }
                let arr_res = arr_res_opt.context("CreateCommittedResource array null")?;

                // Promote from coarsest entry (last, off_in_slice=0) to finest entry (0)
                let n_ent = disk.disk_entries.len();
                for eidx in (0..n_ent).rev() {
                    let act = if eidx == n_ent - 1 {
                        "ARRAY_LOAD_COARSE"
                    } else {
                        "ARRAY_PROMOTE_ENTRY"
                    };
                    let step = tracker
                        .load_level_from_disk(act, eidx, &sample_v2_path, &parsed.chunks)
                        .map_err(|e| anyhow::anyhow!(e))?;
                    for finer in 0..eidx {
                        tracker
                            .assert_level_not_accessed_in_epoch(finer, true)
                            .map_err(|e| anyhow::anyhow!(e))?;
                    }
                    let res_mips = tracker.resident_mips();
                    let (b, n) = upload_from_tracker_and_verify_array(
                        &mut gpu,
                        &arr_res,
                        &disk,
                        &tracker,
                        &[eidx],
                        &res_mips,
                        gt_subs,
                    )?;
                    tracker.record_readback(step, n, b);
                    total_valid_bytes_verified += b;
                    total_subs_verified += n;
                    total_progressive_stages_verified += 1;
                }

                // Evict finest entry 0 (drop CPU buffer), then re-read fresh from disk onto a brand-new GPU resource!
                let ev_step = tracker
                    .evict_level("ARRAY_EVICT_FINE", 0)
                    .map_err(|e| anyhow::anyhow!(e))?;
                anyhow::ensure!(!tracker.is_resident(0));
                if n_ent >= 2 {
                    let rem_mips = tracker.resident_mips();
                    let (b_rem, n_rem) = upload_from_tracker_and_verify_array(
                        &mut gpu,
                        &arr_res,
                        &disk,
                        &tracker,
                        &[],
                        &rem_mips,
                        gt_subs,
                    )?;
                    tracker.record_readback(ev_step, n_rem, b_rem);
                    total_valid_bytes_verified += b_rem;
                    total_subs_verified += n_rem;
                    total_progressive_stages_verified += 1;
                }
                let reload_step = tracker
                    .load_level_from_disk("ARRAY_RELOAD_FINE_FROM_DISK", 0, &sample_v2_path, &parsed.chunks)
                    .map_err(|e| anyhow::anyhow!(e))?;
                let mut arr_res2_opt: Option<ID3D12Resource> = None;
                unsafe {
                    gpu.device.CreateCommittedResource(
                        &hp,
                        D3D12_HEAP_FLAG_NONE,
                        &res_desc,
                        D3D12_RESOURCE_STATE_COMMON,
                        None,
                        &mut arr_res2_opt,
                    )?;
                }
                let arr_res2 = arr_res2_opt.context("CreateCommittedResource array2 null")?;
                let all_entries: Vec<usize> = (0..n_ent).collect();
                let all_mips: Vec<u32> = (0..disk.mips).collect();
                let (b_all, n_all) = upload_from_tracker_and_verify_array(
                    &mut gpu,
                    &arr_res2,
                    &disk,
                    &tracker,
                    &all_entries,
                    &all_mips,
                    gt_subs,
                )?;
                tracker.record_readback(reload_step, n_all, b_all);
                total_valid_bytes_verified += b_all;
                total_subs_verified += n_all;
                total_progressive_stages_verified += 1;
                if compat.relation == LiveVsCanonRelation::LiveLtCanon {
                    divergent_array_verified += 1;
                }

                append_tracker_trace(
                    &mut stream_trace_tsv,
                    ti + 1,
                    ent.category,
                    "64KB_array_disk_paged",
                    &tracker,
                )?;
                writeln!(
                    report,
                    "  [{:02}] {:<38} src={}#{} {}x{}x{} m={} fmt={} 64KB_array(committed_per_id597) canon_std={} live_std={} rel={} entries={} steps={} subs={} v2={}B (xb={}B) paged_slice_order+evict_reload=PASS",
                    ti + 1,
                    ent.category,
                    ent.src_pack_rel,
                    ent.src_tex_idx,
                    desc.width,
                    desc.height,
                    desc.depth_or_array,
                    desc.mips,
                    desc.format,
                    disk.canon_num_std,
                    live.num_std_mips,
                    compat.relation.as_str(),
                    n_ent,
                    tracker.history().len(),
                    n_all,
                    disk.total_bytes,
                    ent.xbox_disk_bytes
                )?;
                continue;
            }

            // Single-slice 64 KiB sparse texture: REAL incremental disk-paged streaming over canonical disk slots!
            let res_desc = make_d3d12_desc(
                crate::from_pc_dim(desc.dimension),
                desc.width,
                desc.height,
                desc.depth_or_array,
                desc.mips,
                desc.format,
                true,
            );
            let mut sp_res_opt: Option<ID3D12Resource> = None;
            unsafe {
                gpu.device.CreateReservedResource(
                    &res_desc,
                    D3D12_RESOURCE_STATE_COMMON,
                    None,
                    &mut sp_res_opt,
                )?;
            }
            let sp_res = sp_res_opt.context("CreateReservedResource null")?;

            // Create native 64 KiB VRAM tile heap sized strictly from LIVE adapter GetResourceTiling
            let heap_tiles = live.num_tiles_total.max(1);
            let hdesc = D3D12_HEAP_DESC {
                SizeInBytes: (heap_tiles as u64) * 65536,
                Properties: D3D12_HEAP_PROPERTIES {
                    Type: D3D12_HEAP_TYPE_DEFAULT,
                    ..Default::default()
                },
                Alignment: 65536,
                Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES,
            };
            let mut tile_heap_opt: Option<ID3D12Heap> = None;
            unsafe {
                gpu.device.CreateHeap(&hdesc, &mut tile_heap_opt)?;
            }
            let tile_heap = tile_heap_opt.context("CreateHeap null")?;

            let live_std = live.num_std_mips.min(disk.mips);
            let mut tile_cursor = 0u32;
            let tail_heap_start = tile_cursor;
            if live.num_packed_mips > 0 && live.packed_tiles > 0 {
                tile_cursor += live.packed_tiles;
            }
            let mut std_heap_starts = vec![0u32; live_std as usize];
            let mut std_tile_counts = vec![0u32; live_std as usize];
            for m in (0..live_std).rev() {
                let mt = live.std_w_tiles[m as usize]
                    * live.std_h_tiles[m as usize]
                    * live.std_d_tiles[m as usize];
                std_tile_counts[m as usize] = mt;
                std_heap_starts[m as usize] = tile_cursor;
                tile_cursor += mt;
            }
            anyhow::ensure!(
                tile_cursor <= heap_tiles,
                "live tile heap sum {tile_cursor} > num_tiles_total {heap_tiles}"
            );

            let mut std_vram_mapped = vec![false; live_std as usize];
            let mut tail_vram_mapped = false;

            let map_range = |queue: &ID3D12CommandQueue,
                             sub_coord: u32,
                             num_tiles: u32,
                             heap_start: Option<u32>| {
                let coord = D3D12_TILED_RESOURCE_COORDINATE {
                    X: 0,
                    Y: 0,
                    Z: 0,
                    Subresource: sub_coord,
                };
                let reg = D3D12_TILE_REGION_SIZE {
                    NumTiles: num_tiles,
                    UseBox: false.into(),
                    Width: 0,
                    Height: 0,
                    Depth: 0,
                };
                unsafe {
                    if let Some(hs) = heap_start {
                        let flag = D3D12_TILE_RANGE_FLAG_NONE;
                        queue.UpdateTileMappings(
                            &sp_res,
                            1,
                            Some(&coord),
                            Some(&reg),
                            &tile_heap,
                            1,
                            Some(&flag),
                            Some(&hs),
                            Some(&num_tiles),
                            D3D12_TILE_MAPPING_FLAG_NONE,
                        );
                    } else {
                        let flag = D3D12_TILE_RANGE_FLAG_NULL;
                        queue.UpdateTileMappings(
                            &sp_res,
                            1,
                            Some(&coord),
                            Some(&reg),
                            None,
                            1,
                            Some(&flag),
                            None,
                            Some(&num_tiles),
                            D3D12_TILE_MAPPING_FLAG_NONE,
                        );
                    }
                }
            };

            let ranges: Vec<(u64, u64)> = disk
                .canon_slots
                .iter()
                .map(|s| {
                    (
                        u_off + s.off_in_slice as u64,
                        u_off + (s.off_in_slice + s.bytes_per_slice) as u64,
                    )
                })
                .collect();
            let mip_ranges: Vec<Range<u32>> = disk
                .canon_slots
                .iter()
                .map(|s| s.mip_start..s.mip_end)
                .collect();
            let mut tracker = PagedDiskStreamTracker::new(ranges, mip_ranges);

            // Stage 1: Start from coarsest disk level (Disk Tail: mips `canon_num_std..mips`)
            if disk.canon_num_packed > 0 {
                let tail_slot = disk.canon_num_std as usize;
                let mut did_map = false;
                for m in disk.canon_num_std..disk.mips {
                    if m < live_std {
                        if !std_vram_mapped[m as usize] {
                            map_range(
                                &gpu.queue,
                                m,
                                std_tile_counts[m as usize],
                                Some(std_heap_starts[m as usize]),
                            );
                            std_vram_mapped[m as usize] = true;
                            did_map = true;
                        }
                    } else if !tail_vram_mapped {
                        map_range(
                            &gpu.queue,
                            live_std,
                            live.packed_tiles,
                            Some(tail_heap_start),
                        );
                        tail_vram_mapped = true;
                        did_map = true;
                    }
                }
                if did_map {
                    gpu.wait_idle()?;
                }
                let step = tracker
                    .load_level_from_disk("LOAD_DISK_TAIL", tail_slot, &sample_v2_path, &parsed.chunks)
                    .map_err(|e| anyhow::anyhow!(e))?;
                // CRITICAL ANTI-PREMATURE-READ CHECK:
                // When live_std < canon_std, hardware packed tail contains extra mip(s) `live_std..canon_std`,
                // yet loading ONLY disk tail MUST NOT read or decompress ANY byte of `0..canon_std`!
                for unread_std in 0..disk.canon_num_std {
                    tracker
                        .assert_level_not_accessed_in_epoch(unread_std as usize, true)
                        .map_err(|e| anyhow::anyhow!(e))?;
                }
                let tail_mips: Vec<u32> = (disk.canon_num_std..disk.mips).collect();
                anyhow::ensure!(tracker.resident_mips() == tail_mips);
                let (b, n) = upload_from_tracker_and_verify_sparse_single(
                    &mut gpu,
                    &sp_res,
                    &disk,
                    &tracker,
                    &tail_mips,
                    &tail_mips,
                    gt_subs,
                )?;
                tracker.record_readback(step, n, b);
                total_valid_bytes_verified += b;
                total_subs_verified += n;
                total_progressive_stages_verified += 1;
            }

            // Stage 2: Promote canonical disk std slots one-by-one (`canon_num_std - 1` down to `0`)
            for m in (0..disk.canon_num_std).rev() {
                let mut did_map = false;
                if m < live_std {
                    if !std_vram_mapped[m as usize] {
                        map_range(
                            &gpu.queue,
                            m,
                            std_tile_counts[m as usize],
                            Some(std_heap_starts[m as usize]),
                        );
                        std_vram_mapped[m as usize] = true;
                        did_map = true;
                    }
                } else if !tail_vram_mapped {
                    map_range(
                        &gpu.queue,
                        live_std,
                        live.packed_tiles,
                        Some(tail_heap_start),
                    );
                    tail_vram_mapped = true;
                    did_map = true;
                }
                if did_map {
                    gpu.wait_idle()?;
                }
                let act = if m >= live_std {
                    "PROMOTE_EXTRA_HW_TAIL_MIP"
                } else {
                    "PROMOTE_STD"
                };
                let step = tracker
                    .load_level_from_disk(act, m as usize, &sample_v2_path, &parsed.chunks)
                    .map_err(|e| anyhow::anyhow!(e))?;
                for finer in 0..m {
                    tracker
                        .assert_level_not_accessed_in_epoch(finer as usize, true)
                        .map_err(|e| anyhow::anyhow!(e))?;
                }
                let res_mips = tracker.resident_mips();
                let (b, n) = upload_from_tracker_and_verify_sparse_single(
                    &mut gpu,
                    &sp_res,
                    &disk,
                    &tracker,
                    &[m],
                    &res_mips,
                    gt_subs,
                )?;
                tracker.record_readback(step, n, b);
                total_valid_bytes_verified += b;
                total_subs_verified += n;
                total_progressive_stages_verified += 1;
            }

            // Stage 3 (Incremental Demotion/Eviction + CPU release) & Stage 4 (Fresh Disk Reload)
            let mut evict_reload_note = "n/a".to_string();
            let evict_cnt = 2u32.min(live_std).min(disk.canon_num_std);
            if evict_cnt >= 1 {
                for m in 0..evict_cnt {
                    map_range(&gpu.queue, m, std_tile_counts[m as usize], None);
                    std_vram_mapped[m as usize] = false;
                    gpu.wait_idle()?;
                    let step = tracker
                        .evict_level("DEMOTE_EVICT", m as usize)
                        .map_err(|e| anyhow::anyhow!(e))?;
                    anyhow::ensure!(!tracker.is_resident(m as usize));
                    let rem = tracker.resident_mips();
                    if !rem.is_empty() {
                        let (b_rem, n_rem) = upload_from_tracker_and_verify_sparse_single(
                            &mut gpu,
                            &sp_res,
                            &disk,
                            &tracker,
                            &[],
                            &rem,
                            gt_subs,
                        )?;
                        tracker.record_readback(step, n_rem, b_rem);
                        total_valid_bytes_verified += b_rem;
                        total_subs_verified += n_rem;
                        total_progressive_stages_verified += 1;
                    }
                }

                // Stage 4: Re-map evicted mips, RE-READ fresh from `.ttpf` on disk, re-upload & verify!
                for m in (0..evict_cnt).rev() {
                    anyhow::ensure!(!tracker.is_resident(m as usize));
                    map_range(
                        &gpu.queue,
                        m,
                        std_tile_counts[m as usize],
                        Some(std_heap_starts[m as usize]),
                    );
                    std_vram_mapped[m as usize] = true;
                    gpu.wait_idle()?;
                    let step = tracker
                        .load_level_from_disk(
                            "RELOAD_FROM_DISK",
                            m as usize,
                            &sample_v2_path,
                            &parsed.chunks,
                        )
                        .map_err(|e| anyhow::anyhow!(e))?;
                    let res_mips = tracker.resident_mips();
                    let (b_all, n_all) = upload_from_tracker_and_verify_sparse_single(
                        &mut gpu,
                        &sp_res,
                        &disk,
                        &tracker,
                        &[m],
                        &res_mips,
                        gt_subs,
                    )?;
                    tracker.record_readback(step, n_all, b_all);
                    total_valid_bytes_verified += b_all;
                    total_subs_verified += n_all;
                    total_progressive_stages_verified += 1;
                }
                evict_reload_note = format!("demote_evict_0..{evict_cnt}+disk_reload_ok");
            }

            // Stage 5: Divergent hardware-tail full eviction & clean tail-first disk reload check
            // (verifies live_std < canon_std extra tail mip is NEVER read when reloading disk tail!)
            if compat.relation == LiveVsCanonRelation::LiveLtCanon
                && live.num_packed_mips > 0
                && disk.canon_num_packed > 0
            {
                divergent_single_verified += 1;
                for m in 0..live_std {
                    if std_vram_mapped[m as usize] {
                        map_range(&gpu.queue, m, std_tile_counts[m as usize], None);
                        std_vram_mapped[m as usize] = false;
                    }
                }
                if tail_vram_mapped {
                    map_range(&gpu.queue, live_std, live.packed_tiles, None);
                }
                gpu.wait_idle()?;
                for slot in 0..tracker.num_levels() {
                    if tracker.is_resident(slot) {
                        tracker
                            .evict_level("FULL_EVICT_ALL", slot)
                            .map_err(|e| anyhow::anyhow!(e))?;
                    }
                }
                anyhow::ensure!(tracker.cpu_resident_bytes() == 0);
                tracker.mark_new_epoch();

                // Re-map ONLY VRAM packed tail tile and re-read ONLY Disk Tail (`canon_num_std..mips`)
                map_range(
                    &gpu.queue,
                    live_std,
                    live.packed_tiles,
                    Some(tail_heap_start),
                );
                gpu.wait_idle()?;
                let tail_slot = disk.canon_num_std as usize;
                let s_tail = tracker
                    .load_level_from_disk(
                        "RELOAD_TAIL_ONLY_AFTER_FULL_EVICT",
                        tail_slot,
                        &sample_v2_path,
                        &parsed.chunks,
                    )
                    .map_err(|e| anyhow::anyhow!(e))?;
                for extra_m in compat.extra_hw_tail_mips.clone() {
                    tracker
                        .assert_level_not_accessed_in_epoch(extra_m as usize, true)
                        .map_err(|e| anyhow::anyhow!(e))?;
                }
                let tail_mips: Vec<u32> = (disk.canon_num_std..disk.mips).collect();
                let (b_t, n_t) = upload_from_tracker_and_verify_sparse_single(
                    &mut gpu,
                    &sp_res,
                    &disk,
                    &tracker,
                    &tail_mips,
                    &tail_mips,
                    gt_subs,
                )?;
                tracker.record_readback(s_tail, n_t, b_t);
                total_valid_bytes_verified += b_t;
                total_subs_verified += n_t;
                total_progressive_stages_verified += 1;

                // Now promote ONLY the extra hardware-tail mip(s) fresh from disk
                for extra_m in compat.extra_hw_tail_mips.clone().rev() {
                    let s_ex = tracker
                        .load_level_from_disk(
                            "RELOAD_EXTRA_HW_TAIL_MIP",
                            extra_m as usize,
                            &sample_v2_path,
                            &parsed.chunks,
                        )
                        .map_err(|e| anyhow::anyhow!(e))?;
                    let res_mips = tracker.resident_mips();
                    let (b_ex, n_ex) = upload_from_tracker_and_verify_sparse_single(
                        &mut gpu,
                        &sp_res,
                        &disk,
                        &tracker,
                        &[extra_m],
                        &res_mips,
                        gt_subs,
                    )?;
                    tracker.record_readback(s_ex, n_ex, b_ex);
                    total_valid_bytes_verified += b_ex;
                    total_subs_verified += n_ex;
                    total_progressive_stages_verified += 1;
                }
                evict_reload_note.push_str("+divergent_full_evict_tail_no_premature_read_ok");
            }

            append_tracker_trace(
                &mut stream_trace_tsv,
                ti + 1,
                ent.category,
                "64KB_sparse_disk_paged",
                &tracker,
            )?;
            writeln!(
                report,
                "  [{:02}] {:<38} src={}#{} {}x{}x{} m={} fmt={} 64KB_sparse canon_std={} live_std={} rel={} extra_hw_tail={:?} live_tiles={} steps={} v2={}B (xb={}B) paged={evict_reload_note} PASS",
                ti + 1,
                ent.category,
                ent.src_pack_rel,
                ent.src_tex_idx,
                desc.width,
                desc.height,
                desc.depth_or_array,
                desc.mips,
                desc.format,
                disk.canon_num_std,
                live_std,
                compat.relation.as_str(),
                compat.extra_hw_tail_mips,
                live.num_tiles_total,
                tracker.history().len(),
                disk.total_bytes,
                ent.xbox_disk_bytes
            )?;
        } else if bit59 {
            let (b59_levels, tot_span) =
                pc_v2_layout::compute_pc_v2_bit59_levels(&desc, lo, hi, &parsed.pc_lut32)
                    .map_err(|e| anyhow::anyhow!("bit59 level validation failed: {e}"))?;
            let ranges: Vec<(u64, u64)> = b59_levels
                .iter()
                .map(|lv| {
                    (
                        u_off + lv.rel_off as u64,
                        u_off + (lv.rel_off + lv.disk_len) as u64,
                    )
                })
                .collect();
            let mip_ranges: Vec<Range<u32>> = b59_levels
                .iter()
                .map(|lv| lv.mip_shift..desc.mips)
                .collect();
            let mut tracker = PagedDiskStreamTracker::new(ranges, mip_ranges);

            for (k, _lv) in b59_levels.iter().enumerate() {
                let step = tracker
                    .load_level_from_disk("BIT59_LOAD_LEVEL", k, &sample_v2_path, &parsed.chunks)
                    .map_err(|e| anyhow::anyhow!(e))?;
                for future_k in (k + 1)..b59_levels.len() {
                    tracker
                        .assert_level_not_accessed_in_epoch(future_k, true)
                        .map_err(|e| anyhow::anyhow!(e))?;
                }
                let lv_oracle = ent.level(k);
                let lv_bytes = tracker.level_bytes(k).context("missing bit59 level buf")?;
                let (b, n) = verify_committed_linear_on_gpu(&mut gpu, lv_oracle.desc(), lv_bytes, lv_oracle)?;
                tracker.record_readback(step, n, b);
                total_valid_bytes_verified += b;
                total_subs_verified += n;
                total_progressive_stages_verified += 1;
            }
            // Evict finest bit59 level, release CPU buffer, re-read fresh from disk & verify on GPU!
            let last_k = b59_levels.len() - 1;
            tracker
                .evict_level("BIT59_EVICT_FINEST", last_k)
                .map_err(|e| anyhow::anyhow!(e))?;
            let s_rel = tracker
                .load_level_from_disk(
                    "BIT59_RELOAD_FINEST_FROM_DISK",
                    last_k,
                    &sample_v2_path,
                    &parsed.chunks,
                )
                .map_err(|e| anyhow::anyhow!(e))?;
            let lv_oracle = ent.level(last_k);
            let lv_bytes = tracker
                .level_bytes(last_k)
                .context("missing reloaded bit59 buf")?;
            let (b, n) = verify_committed_linear_on_gpu(&mut gpu, lv_oracle.desc(), lv_bytes, lv_oracle)?;
            tracker.record_readback(s_rel, n, b);
            total_valid_bytes_verified += b;
            total_subs_verified += n;
            total_progressive_stages_verified += 1;

            append_tracker_trace(
                &mut stream_trace_tsv,
                ti + 1,
                ent.category,
                "4KB_bit59_disk_paged",
                &tracker,
            )?;
            writeln!(
                report,
                "  [{:02}] {:<38} src={}#{} {}x{}x{} m={} fmt={} 4KB_bit59 levels={} steps={} v2={}B (xb={}B) per_level_paged+reload=PASS",
                ti + 1,
                ent.category,
                ent.src_pack_rel,
                ent.src_tex_idx,
                desc.width,
                desc.height,
                desc.depth_or_array,
                desc.mips,
                desc.format,
                b59_levels.len(),
                tracker.history().len(),
                tot_span,
                ent.xbox_disk_bytes
            )?;
        } else {
            let sinfo = query_d3d12_shape_info(
                &gpu.device,
                crate::from_pc_dim(desc.dimension),
                desc.width,
                desc.height,
                desc.depth_or_array,
                desc.mips,
                desc.format,
                false,
            )?;
            let v2_len = pc_v2_layout::align_pc_v2_4kb_span(sinfo.linear.total_bytes);
            let trace =
                pc_v2_layout::read_v2_range_traced(&sample_v2_path, &parsed.chunks, u_off, v2_len)
                    .map_err(|e| anyhow::anyhow!("4KB v2 read failed: {e}"))?;
            let desc_addr = crate::from_pc_desc(&desc);
            let (b, n) = verify_committed_linear_on_gpu(
                &mut gpu,
                &desc_addr,
                &trace.data,
                ent.level(0),
            )?;
            total_valid_bytes_verified += b;
            total_subs_verified += n;
            writeln!(
                report,
                "  [{:02}] {:<38} src={}#{} {}x{}x{} m={} fmt={} 4KB_b0 chunks=[{}] v2={}B (xb={}B) subs={} single_memcpy_gpu_readback=PASS",
                ti + 1,
                ent.category,
                ent.src_pack_rel,
                ent.src_tex_idx,
                desc.width,
                desc.height,
                desc.depth_or_array,
                desc.mips,
                desc.format,
                fmt_usize_list(&trace.rds5_chunk_indices),
                v2_len,
                ent.xbox_disk_bytes,
                n
            )?;
        }
    }

    // 5. Explicit Fail-Closed Rejection Suite (ZERO Fallback!)
    writeln!(report, "\nFail-Closed Rejection Suite (ZERO Fallback):")?;
    let mut reject_pass = 0usize;
    let mut reject_total = 0usize;

    // 5.1 Real legacy 0x50 .ttpf pack from assets/
    let legacy_sample = collect_ttpf_files(legacy_assets_root)?
        .into_iter()
        .next()
        .context("no legacy ttpf")?;
    reject_total += 1;
    let r_leg = pc_v2_layout::open_and_validate_pc_v2_ttpf(&legacy_sample.1);
    anyhow::ensure!(
        matches!(r_leg, Err(V2RejectReason::LegacyV1Marker0x50)),
        "expected LegacyV1Marker0x50 on {}, got {:?}",
        legacy_sample.0,
        r_leg.err()
    );
    reject_pass += 1;
    writeln!(
        report,
        "  [R1] Legacy 0x50 pack ({}) -> REJECTED ({}) PASS",
        legacy_sample.0,
        r_leg.err().unwrap()
    )?;

    // 5.2 Real raw Xbox 0x00 .ttpf pack from xbox_clean_1021_view/
    let xbox_sample = &files[0];
    reject_total += 1;
    let r_xb = pc_v2_layout::open_and_validate_pc_v2_ttpf(&xbox_sample.1);
    anyhow::ensure!(
        matches!(
            r_xb,
            Err(V2RejectReason::RawXboxMarker0x00 | V2RejectReason::BadChunkBounds)
        ),
        "expected RawXbox rejection on {}, got {:?}",
        xbox_sample.0,
        r_xb.err()
    );
    reject_pass += 1;
    writeln!(
        report,
        "  [R2] Raw Xbox pack ({}) -> REJECTED ({}) PASS",
        xbox_sample.0,
        r_xb.err().unwrap()
    )?;

    // 5.3-5.10 Corrupted derivatives of sample_pc_v2.ttpf (offsets derived from parsed archive!)
    let valid_bytes = std::fs::read(&sample_v2_path)?;
    let bad_dir = out_dir.join("reject_cases");
    std::fs::create_dir_all(&bad_dir)?;
    let cnt = parsed.chunks.len() + 1;
    let c0_off = parsed.chunks[0].file_off as usize;
    let g6_off = pc_v2_layout::g6t2_block_offset(
        parsed.chunks[0].uncomp_len,
        parsed.etpf_descs.len(),
    )
    .unwrap();

    let mut run_corrupt = |name: &str,
                           mut bytes: Vec<u8>,
                           mutate: &dyn Fn(&mut Vec<u8>),
                           expected: V2RejectReason|
     -> Result<()> {
        mutate(&mut bytes);
        let p = bad_dir.join(format!("{name}.ttpf"));
        std::fs::write(&p, &bytes)?;
        reject_total += 1;
        let res = pc_v2_layout::open_and_validate_pc_v2_ttpf(&p);
        anyhow::ensure!(
            res.as_ref().err() == Some(&expected),
            "corrupt case {name}: expected {expected:?}, got {:?}",
            res.err()
        );
        reject_pass += 1;
        writeln!(
            report,
            "  [R{reject_total}] Corrupt {name} -> REJECTED ({expected}) PASS"
        )?;
        Ok(())
    };

    run_corrupt(
        "bad_rds5_magic",
        valid_bytes.clone(),
        &|b| {
            b[0] = b'X';
        },
        V2RejectReason::BadRds5Magic,
    )?;
    run_corrupt(
        "truncated_file",
        valid_bytes.clone(),
        &|b| {
            b.truncate(b.len() / 2);
        },
        V2RejectReason::BadChunkBounds,
    )?;
    run_corrupt(
        "bad_etpf_magic",
        valid_bytes.clone(),
        &|b| {
            let tr_off = 16 + cnt * 8;
            b[tr_off] = b'X';
            b[c0_off] = b'X';
        },
        V2RejectReason::BadEtpfMagic,
    )?;
    run_corrupt(
        "bad_g6t2_magic",
        valid_bytes.clone(),
        &|b| {
            b[c0_off + g6_off] = b'X';
        },
        V2RejectReason::MissingOrBadG6T2,
    )?;
    run_corrupt(
        "bad_g6t2_version",
        valid_bytes.clone(),
        &|b| {
            b[c0_off + g6_off + 4..c0_off + g6_off + 8].copy_from_slice(&99u32.to_le_bytes());
        },
        V2RejectReason::UnsupportedG6T2Version(99),
    )?;
    run_corrupt(
        "oob_etpf_desc_offset",
        valid_bytes.clone(),
        &|b| {
            let o = c0_off + 16 + 8;
            let mut hi = u64::from_le_bytes(b[o..o + 8].try_into().unwrap());
            hi = (hi & !ETPF_MAX_OFFSET_4K) | ETPF_MAX_OFFSET_4K;
            b[o..o + 8].copy_from_slice(&hi.to_le_bytes());
        },
        V2RejectReason::DescriptorOutOfBounds,
    )?;
    let tex0_off_4k = parsed.etpf_descs[0].1 & ETPF_MAX_OFFSET_4K;
    run_corrupt(
        "overlapping_etpf_ranges",
        valid_bytes.clone(),
        &|b| {
            let o = c0_off + 16 + 16 + 8; // tex[1].hi -> point at tex[0]
            let mut hi = u64::from_le_bytes(b[o..o + 8].try_into().unwrap());
            hi = (hi & !ETPF_MAX_OFFSET_4K) | tex0_off_4k;
            b[o..o + 8].copy_from_slice(&hi.to_le_bytes());
        },
        V2RejectReason::OverlappingTextureRanges,
    )?;
    // Find which LUT slot the bit59 sample uses and zero it out
    let bit59_lut_idx = ((parsed.etpf_descs[1].1 >> 21) & 0x1F) as usize;
    run_corrupt(
        "bit59_lut_mismatch",
        valid_bytes.clone(),
        &|b| {
            let o = c0_off + g6_off + 16 + bit59_lut_idx * 4;
            b[o..o + 4].copy_from_slice(&0u32.to_le_bytes());
        },
        V2RejectReason::Bit59LutMismatch,
    )?;

    // 5.11 Short-read past archive uncompressed end explicitly rejected
    reject_total += 1;
    let r_short = pc_v2_layout::read_v2_range_traced(
        &sample_v2_path,
        &parsed.chunks,
        parsed.uncomp_total.saturating_sub(4096),
        8192,
    );
    anyhow::ensure!(
        matches!(r_short, Err(V2RejectReason::ShortRead)),
        "expected ShortRead past EOF, got {:?}",
        r_short.err()
    );
    reject_pass += 1;
    writeln!(
        report,
        "  [R{reject_total}] Short-read past uncomp_total -> REJECTED ({}) PASS",
        r_short.err().unwrap()
    )?;

    // 5.12 Extra `--reuse-cooked` regression checks (strictly separated from [R1..R11])
    writeln!(report, "\nExtra --reuse-cooked Regression Checks:")?;
    let mut extra_reuse_pass = 0usize;
    let mut extra_reuse_total = 0usize;

    // [E1] Missing file under --reuse-cooked MUST fail and MUST NOT create the file
    extra_reuse_total += 1;
    let missing_reuse = bad_dir.join("missing_reuse_must_not_exist.ttpf");
    let _ = std::fs::remove_file(&missing_reuse);
    let r_miss = pc_v2_layout::validate_reuse_cooked_matches(
        &missing_reuse,
        &expected_descs,
        &expected_lut32,
        expected_uncomp_total,
    );
    anyhow::ensure!(
        r_miss.is_err() && !missing_reuse.exists(),
        "expected missing reuse-cooked rejection without file creation"
    );
    extra_reuse_pass += 1;
    writeln!(
        report,
        "  [E1] --reuse-cooked missing file -> REJECTED & file_created=false PASS"
    )?;

    // [E2] Corrupt AND descriptor-mismatched reuse-cooked archives MUST be rejected without modifying the file
    extra_reuse_total += 1;
    let cor_reuse = bad_dir.join("bad_rds5_magic.ttpf");
    let (cor_pre_len, cor_pre_sha) =
        pc_v2_layout::compute_file_sha256_and_len(&cor_reuse).map_err(|e| anyhow::anyhow!(e))?;
    let r_cor_reuse = pc_v2_layout::validate_reuse_cooked_matches(
        &cor_reuse,
        &expected_descs,
        &expected_lut32,
        expected_uncomp_total,
    );
    let (cor_post_len, cor_post_sha) =
        pc_v2_layout::compute_file_sha256_and_len(&cor_reuse).map_err(|e| anyhow::anyhow!(e))?;
    anyhow::ensure!(
        r_cor_reuse.is_err() && cor_pre_len == cor_post_len && cor_pre_sha == cor_post_sha,
        "expected corrupt reuse-cooked rejection without modifying file"
    );
    let r_mis_reuse = pc_v2_layout::validate_reuse_cooked_matches(
        &sample_v2_path,
        &expected_descs[..expected_descs.len() - 1],
        &expected_lut32,
        expected_uncomp_total,
    );
    anyhow::ensure!(
        r_mis_reuse.is_err(),
        "expected descriptor-mismatched reuse-cooked rejection"
    );
    extra_reuse_pass += 1;
    writeln!(
        report,
        "  [E2] --reuse-cooked corrupt & mismatched archives -> REJECTED & untouched PASS"
    )?;

    // Post-verification integrity check on original `sample_pc_v2.ttpf` (proves ZERO in-place modification!)
    let (post_len, post_sha256) = pc_v2_layout::compute_file_sha256_and_len(&sample_v2_path)
        .map_err(|e| anyhow::anyhow!(e))?;
    anyhow::ensure!(
        post_len == pre_len && post_sha256 == pre_sha256,
        "sample_pc_v2.ttpf mutated during verification! pre=({pre_len},{pre_sha256}) post=({post_len},{post_sha256})"
    );
    writeln!(
        report,
        "\n[SAMPLE_ARCHIVE_POST] path={} len={} sha256={} unchanged=true",
        canonical_v2_path.display(),
        post_len,
        post_sha256
    )?;

    let iq_drain = drain_info_queue_errors(&gpu.device, d3d12_debug)?;
    let dbg_errs = iq_drain.errors;
    let divergent_total = divergent_single_verified + divergent_array_verified;
    writeln!(
        report,
        "\nSUMMARY ({tag}): samples={}/{} PASS | divergent_live_lt_canon_verified={} (single={}, array={}) | subresources_verified={} | valid_bytes_verified={} | paged_stages_verified={} | reject_cases={}/{} PASS | extra_reuse_checks={}/{} PASS | debug_active={} gbv_active={} iq_verified={} iq_stored={} iq_discarded={} d3d12_debug_errors={}",
        oracles.len(),
        oracles.len(),
        divergent_total,
        divergent_single_verified,
        divergent_array_verified,
        total_subs_verified,
        total_valid_bytes_verified,
        total_progressive_stages_verified,
        reject_pass,
        reject_total,
        extra_reuse_pass,
        extra_reuse_total,
        dev_info.debug_active,
        dev_info.gbv_active,
        dev_info.info_queue_verified,
        iq_drain.total_stored,
        iq_drain.discarded,
        dbg_errs.len()
    )?;
    if !dbg_errs.is_empty() {
        for e in &dbg_errs {
            writeln!(report, "  D3D12_ERR: {e}")?;
        }
    }

    let trace_path = out_dir.join(format!("sample_v2_stream_trace_{tag}.tsv"));
    std::fs::write(&trace_path, &stream_trace_tsv)?;
    let rep_path = out_dir.join(format!("sample_v2_verify_{tag}.txt"));
    std::fs::write(&rep_path, &report)?;
    print!("{report}");
    anyhow::ensure!(
        dbg_errs.is_empty(),
        "D3D12 Debug/GBV errors: {}",
        dbg_errs.len()
    );
    Ok(())
}

fn verify_committed_linear_on_gpu(
    gpu: &mut GpuExec,
    desc: &TextureDesc,
    v2_bytes: &[u8],
    oracle: &LevelOracle,
) -> Result<(usize, usize)> {
    let pure_fp = pc_v2_layout::compute_pc_copyable_footprints(
        crate::to_pc_dim(desc.dimension),
        desc.width,
        desc.height,
        desc.depth_or_array,
        desc.mips,
        desc.format,
    )
    .map_err(|e| anyhow::anyhow!("pure linear footprint rejected: {e}"))?;
    let total_subs = pure_fp.subs.len();
    let res_desc = make_d3d12_desc(
        desc.dimension,
        desc.width,
        desc.height,
        desc.depth_or_array,
        desc.mips,
        desc.format,
        false,
    );
    let mut fps = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); total_subs];
    let mut nrows = vec![0u32; total_subs];
    let mut rsz = vec![0u64; total_subs];
    let mut tot = 0u64;
    unsafe {
        gpu.device.GetCopyableFootprints(
            &res_desc,
            0,
            total_subs as u32,
            0,
            Some(fps.as_mut_ptr()),
            Some(nrows.as_mut_ptr()),
            Some(rsz.as_mut_ptr()),
            Some(&mut tot),
        );
    }
    let live_offsets: Vec<u64> = fps.iter().map(|f| f.Offset).collect();
    let live_row_pitches: Vec<u32> = fps.iter().map(|f| f.Footprint.RowPitch).collect();
    pc_v2_layout::validate_live_copyable_footprints(
        &pure_fp,
        &live_offsets,
        &live_row_pitches,
        &nrows,
        &rsz,
        tot,
    )
    .map_err(|e| anyhow::anyhow!("live GetCopyableFootprints mismatch: {e}"))?;
    anyhow::ensure!(
        v2_bytes.len() >= tot as usize,
        "v2_bytes {} < copyable tot {tot}",
        v2_bytes.len()
    );

    let hp = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        ..Default::default()
    };
    let mut tex_opt: Option<ID3D12Resource> = None;
    unsafe {
        gpu.device.CreateCommittedResource(
            &hp,
            D3D12_HEAP_FLAG_NONE,
            &res_desc,
            D3D12_RESOURCE_STATE_COMMON,
            None,
            &mut tex_opt,
        )?;
    }
    let tex = tex_opt.context("CreateCommittedResource tex null")?;
    let up_buf = gpu.create_buffer(
        D3D12_HEAP_TYPE_UPLOAD,
        D3D12_RESOURCE_STATE_GENERIC_READ,
        tot,
    )?;
    let rb_buf = gpu.create_buffer(
        D3D12_HEAP_TYPE_READBACK,
        D3D12_RESOURCE_STATE_COPY_DEST,
        tot,
    )?;

    // SINGLE CONTIGUOUS MEMCPY for the ENTIRE mip chain + slices (ZERO narrow-mip row-by-row repacking!)
    unsafe {
        let mut ptr: *mut c_void = std::ptr::null_mut();
        up_buf.Map(0, None, Some(&mut ptr))?;
        std::ptr::copy_nonoverlapping(v2_bytes.as_ptr(), ptr.cast::<u8>(), tot as usize);
        up_buf.Unmap(0, None);
    }

    gpu.reset_list()?;
    gpu.transition(
        &tex,
        D3D12_RESOURCE_STATE_COMMON,
        D3D12_RESOURCE_STATE_COPY_DEST,
    );
    for sub in 0..total_subs {
        gpu.copy_buf_to_subres(&tex, sub as u32, &up_buf, fps[sub]);
    }
    gpu.transition(
        &tex,
        D3D12_RESOURCE_STATE_COPY_DEST,
        D3D12_RESOURCE_STATE_COPY_SOURCE,
    );
    for sub in 0..total_subs {
        gpu.copy_subres_to_buf(&rb_buf, fps[sub], &tex, sub as u32);
    }
    gpu.transition(
        &tex,
        D3D12_RESOURCE_STATE_COPY_SOURCE,
        D3D12_RESOURCE_STATE_COMMON,
    );
    gpu.exec_and_wait()?;

    let mut checked = 0usize;
    unsafe {
        let mut ptr: *mut c_void = std::ptr::null_mut();
        rb_buf.Map(0, None, Some(&mut ptr))?;
        let rb_slice = std::slice::from_raw_parts(ptr.cast::<u8>(), tot as usize);
        for sub in 0..total_subs {
            checked += oracle.verify_sub(rb_slice, &fps[sub], sub)?;
        }
        rb_buf.Unmap(0, None);
    }
    Ok((checked, total_subs))
}
