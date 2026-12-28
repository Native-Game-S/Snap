//! Round 52 end-to-end offline CLI integration tests for `rpf9_cooker` PC Native v2 (`ETPF[7]=0x52`).
//!
//! Strictly offline, ZERO GPU/D3D12, ZERO reads from original disc or existing game assets.
//! Synthesizes a 7-texture non-empty raw Xbox `.ttpf` (`0x00`) fixture with per-(tex, level, slice,
//! mip, z, row, col) distinguishable payloads, invokes the REAL compiled `rpf9_cooker.exe` binary,
//! independently reads back & verifies against pre-tiled ground truth, tests deterministic
//! reproducibility, tests 18 fail-closed rejection cases + 3 failure-atomicity cases, and verifies
//! default `0x50` `cook-ttpf` / `cook-all-ttpf` resume & anti-contamination semantics.

use rpf9_cooker::addrlib::{self, Dimension, Swizzle, Texture, TextureDesc};
use rpf9_cooker::cook_ttpf::{
    compute_64kb_array_level_entries, decode_etpf_desc, is_valid_cooked_ttpf_header,
    scatter_64kb_array_slice_major_to_disk,
};
use rpf9_cooker::cook_ttpf_v2::{
    ReferenceSubresource, ReferenceTexture, checkpoint_tmp_path, staging_backup_path,
    staging_tmp_path, verify_ttpf_v2_against_references,
};
use rpf9_cooker::pc_v2_layout::{
    self, ETPF_LEGACY_V1_MARKER, ETPF_MAGIC, ETPF_MAX_OFFSET_4K, RDS5_MAGIC,
    TTPF_4KB_LEVEL_SIZE_LUT, compute_file_sha256_and_len, open_and_validate_pc_v2_ttpf,
};
use rpf9_cooker::rpf9::zlib_compress;
use std::fs::{self, File};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

const MAX_CHUNK_UNCOMP: usize = 256 * 1024;

fn rpf9_cooker_exe() -> PathBuf {
    if let Ok(p) = std::env::var("GTA6_R52_COOKER_EXE") {
        let pb = PathBuf::from(p);
        assert!(pb.is_file(), "GTA6_R52_COOKER_EXE does not exist: {}", pb.display());
        return pb;
    }
    PathBuf::from(env!("CARGO_BIN_EXE_rpf9_cooker"))
}

fn make_etpf_lo(
    dim: Dimension,
    w: u32,
    h: u32,
    d_or_arr: u32,
    m0: u32,
    m1: u32,
    fmt: u32,
    is_64kb: bool,
    bit59: bool,
) -> u64 {
    let dim_bits: u64 = match dim {
        Dimension::Tex1d => 0,
        Dimension::Tex2d => 1,
        Dimension::Tex3d => 3,
    };
    let mut lo = ((w - 1) as u64 & 0x3FFF)
        | ((((h - 1) as u64) & 0x3FFF) << 14)
        | (((m0 as u64) & 0xF) << 28)
        | (((m1 as u64) & 0x7) << 32)
        | (((fmt as u64) & 0x7F) << 35)
        | ((((d_or_arr - 1) as u64) & 0x7FF) << 42)
        | ((dim_bits & 0x3) << 53);
    if !is_64kb {
        lo |= 1u64 << 56;
    }
    if bit59 {
        lo |= 1u64 << 59;
    }
    lo
}

fn synth_tight_sub(
    tex_idx: usize,
    level_idx: usize,
    slice: u32,
    mip: u32,
    row_bytes: usize,
    rows: usize,
    depth: usize,
) -> ReferenceSubresource {
    let mut tight = vec![0u8; row_bytes * rows * depth];
    for z in 0..depth {
        for y in 0..rows {
            let row_off = (z * rows + y) * row_bytes;
            for x in 0..row_bytes {
                let h = (tex_idx as u32)
                    .wrapping_mul(131)
                    ^ (level_idx as u32).wrapping_mul(97)
                    ^ slice.wrapping_mul(73)
                    ^ mip.wrapping_mul(41)
                    ^ (z as u32).wrapping_mul(29)
                    ^ (y as u32).wrapping_mul(19)
                    ^ (x as u32).wrapping_mul(7)
                    ^ 0x5A;
                let b = (h ^ (h >> 8)) as u8;
                tight[row_off + x] = if b == 0 { 0xA5 } else { b };
            }
        }
    }
    ReferenceSubresource {
        slice,
        mip,
        row_bytes,
        rows,
        depth,
        tight_bytes: tight,
    }
}

fn tile_level_to_xbox(
    tex_idx: usize,
    level_idx: usize,
    desc: &TextureDesc,
    xbox_tex: &Texture,
) -> (Vec<u8>, Vec<ReferenceSubresource>) {
    let layout = &xbox_tex.planes[0].layout;
    let fmt = addrlib::format(desc.format).expect("fixture format");
    let bpe = fmt.bytes as usize;
    let slices = if desc.dimension == Dimension::Tex3d {
        1
    } else {
        desc.depth_or_array.max(1)
    };
    let mips = layout.mips.len() as u32;
    let mut tiled = vec![0u8; xbox_tex.size as usize];
    let mut refs = Vec::with_capacity((slices * mips) as usize);
    for s in 0..slices {
        for m in 0..mips {
            let mip = &layout.mips[m as usize];
            let row_bytes = mip.width as usize * bpe;
            let rows = mip.height as usize;
            let depth = mip.depth as usize;
            let sub = synth_tight_sub(tex_idx, level_idx, s, m, row_bytes, rows, depth);
            let slice_pitch = row_bytes * rows;
            layout
                .tile(&mut tiled, m, s, &sub.tight_bytes, row_bytes, slice_pitch)
                .expect("addrlib::tile");
            refs.push(sub);
        }
    }
    (tiled, refs)
}

/// Builds a 7-texture non-empty raw Xbox `.ttpf` (`ETPF[7]=0x00`) fixture and returns
/// the independent pre-tiled reference ground truth (ZERO reads from disc or `assets/`).
fn write_synthetic_raw_xbox_fixture(out_path: &Path) -> Vec<ReferenceTexture> {
    struct Spec {
        dim: Dimension,
        w: u32,
        h: u32,
        d_or_arr: u32,
        m0: u32,
        m1: u32,
        fmt: u32,
        is_64kb: bool,
        bit59: bool,
        cat_d_xbox_luts: &'static [usize],
    }
    let specs = [
        // 0: 4KB Cat C ordinary non-sparse BC1 with narrow mips (<256B/row)
        Spec { dim: Dimension::Tex2d, w: 64, h: 64, d_or_arr: 1, m0: 7, m1: 0, fmt: 71, is_64kb: false, bit59: false, cat_d_xbox_luts: &[] },
        // 1: 4KB Cat C uncompressed RGBA8 spanning >=256B wide rows AND <256B narrow rows
        Spec { dim: Dimension::Tex2d, w: 128, h: 64, d_or_arr: 1, m0: 8, m1: 0, fmt: 28, is_64kb: false, bit59: false, cat_d_xbox_luts: &[] },
        // 2: 64KB single-slice sparse BC7 (standard slots + 8-mip packed tail)
        Spec { dim: Dimension::Tex2d, w: 1024, h: 1024, d_or_arr: 1, m0: 8, m1: 3, fmt: 98, is_64kb: true, bit59: false, cat_d_xbox_luts: &[] },
        // 3: 64KB non-square sparse BC1 (2048x512, standard/tail split & narrow tail)
        Spec { dim: Dimension::Tex2d, w: 2048, h: 512, d_or_arr: 1, m0: 6, m1: 3, fmt: 71, is_64kb: true, bit59: false, cat_d_xbox_luts: &[] },
        // 4: 64KB 3-slice array BC1 (512x512x3 m1=1 < canon_std=2, level-entry-major slice order)
        Spec { dim: Dimension::Tex2d, w: 512, h: 512, d_or_arr: 3, m0: 7, m1: 1, fmt: 71, is_64kb: true, bit59: false, cat_d_xbox_luts: &[] },
        // 5: 4KB Cat B bit59=1 3-level packed cubemap BC7 (128x128x6 m=8 -> global LUT [8,11,14])
        Spec { dim: Dimension::Tex2d, w: 128, h: 128, d_or_arr: 6, m0: 6, m1: 2, fmt: 98, is_64kb: false, bit59: true, cat_d_xbox_luts: &[] },
        // 6: 4KB Cat C 3D volume texture R16F (16x16x8 m=3, depth slices + narrow rows)
        Spec { dim: Dimension::Tex3d, w: 16, h: 16, d_or_arr: 8, m0: 3, m1: 0, fmt: 54, is_64kb: false, bit59: false, cat_d_xbox_luts: &[] },
        // 7: 4KB Cat D bit59=0 has_lut=1 4-level streaming BC7 (512x512 m0=5 m1=3 n4k=2 -> [8K,16K,64K,256K])
        Spec { dim: Dimension::Tex2d, w: 512, h: 512, d_or_arr: 1, m0: 5, m1: 3, fmt: 98, is_64kb: false, bit59: false, cat_d_xbox_luts: &[8192, 16384, 65536, 262144] },
    ];

    let tex_count = specs.len();
    let hdr_uncomp_len = ((16 + tex_count * 16 + 4095) & !4095) as u64;
    let mut cur_u = hdr_uncomp_len;
    let mut descs_out: Vec<(u64, u64)> = Vec::with_capacity(tex_count);
    let mut raw_chunks_in: Vec<(u64, Vec<u8>)> = Vec::new();
    let mut refs_out: Vec<ReferenceTexture> = Vec::with_capacity(tex_count);

    for (ti, sp) in specs.iter().enumerate() {
        let mut lo = make_etpf_lo(
            sp.dim,
            sp.w,
            sp.h,
            sp.d_or_arr,
            sp.m0,
            sp.m1,
            sp.fmt,
            sp.is_64kb,
            sp.bit59,
        );
        if !sp.cat_d_xbox_luts.is_empty() {
            lo = (lo & !(7u64 << 56)) | (2u64 << 56);
        }
        let mut hi = (cur_u / 4096) & ETPF_MAX_OFFSET_4K;
        if !sp.cat_d_xbox_luts.is_empty() {
            for (k, &lv_sz) in sp.cat_d_xbox_luts.iter().enumerate() {
                let lut_idx = TTPF_4KB_LEVEL_SIZE_LUT
                    .iter()
                    .enumerate()
                    .skip(1)
                    .find(|(_, v)| **v == lv_sz)
                    .map(|(i, _)| i)
                    .expect("Cat D Xbox LUT match");
                hi |= ((lut_idx as u64) & 0x1F) << (21 + 5 * k);
            }
        }

        if sp.bit59 {
            let entry_count = (sp.m1 + u32::from(sp.m0 > 0)) as usize;
            let mut xbox_buf = Vec::new();
            let mut level_refs = Vec::with_capacity(entry_count);
            for k in 0..entry_count {
                let mip_shift = (entry_count - 1 - k) as u32;
                let sh_desc = TextureDesc {
                    dimension: sp.dim,
                    width: (sp.w >> mip_shift).max(1),
                    height: (sp.h >> mip_shift).max(1),
                    depth_or_array: sp.d_or_arr,
                    mips: (sp.m0 + sp.m1) - mip_shift,
                    format: sp.fmt,
                    samples: 1,
                    swizzle: Swizzle::SW_4KB_S,
                };
                let sh_tex = Texture::new(&sh_desc).expect("fixture bit59 addrlib");
                let aligned_xbox = pc_v2_layout::align_pc_v2_4kb_span(sh_tex.size);
                let lut_idx = TTPF_4KB_LEVEL_SIZE_LUT
                    .iter()
                    .enumerate()
                    .skip(1)
                    .find(|(_, v)| **v == aligned_xbox)
                    .map(|(i, _)| i)
                    .expect("Xbox LUT match");
                hi |= ((lut_idx as u64) & 0x1F) << (21 + 5 * k);
                let (tiled, sub_refs) = tile_level_to_xbox(ti, k, &sh_desc, &sh_tex);
                let mut padded = vec![0u8; aligned_xbox];
                padded[..tiled.len()].copy_from_slice(&tiled);
                xbox_buf.extend_from_slice(&padded);
                level_refs.push(sub_refs);
            }
            let etex = decode_etpf_desc(ti, lo, hi).expect("decode bit59");
            assert_eq!(etex.disk_span_bytes().unwrap() as usize, xbox_buf.len());
            raw_chunks_in.push((cur_u, xbox_buf));
            cur_u += etex.disk_span_bytes().unwrap();
            descs_out.push((lo, hi));
            refs_out.push(ReferenceTexture {
                desc: etex.desc,
                levels: level_refs,
            });
        } else {
            let etex = decode_etpf_desc(ti, lo, hi).expect("decode tex");
            let (tiled_slice_major, sub_refs) = tile_level_to_xbox(ti, 0, &etex.desc, &etex.xbox_tex);
            let xbox_disk = if let Some(entries) = compute_64kb_array_level_entries(&etex).unwrap() {
                scatter_64kb_array_slice_major_to_disk(&etex, &entries, &tiled_slice_major).unwrap()
            } else {
                tiled_slice_major
            };
            assert_eq!(xbox_disk.len(), etex.xbox_tex.size as usize);
            let mut pos = 0usize;
            while pos < xbox_disk.len() {
                let take = (xbox_disk.len() - pos).min(MAX_CHUNK_UNCOMP);
                raw_chunks_in.push((cur_u + pos as u64, xbox_disk[pos..pos + take].to_vec()));
                pos += take;
            }
            cur_u += xbox_disk.len() as u64;
            descs_out.push((lo, hi));
            refs_out.push(ReferenceTexture {
                desc: etex.desc,
                levels: vec![sub_refs],
            });
        }
    }

    let uncomp_total = cur_u;
    let mut etpf_hdr = vec![0u8; hdr_uncomp_len as usize];
    etpf_hdr[0..4].copy_from_slice(ETPF_MAGIC);
    etpf_hdr[4..8].copy_from_slice(&0x0000_027au32.to_le_bytes()); // raw Xbox marker 0x00
    etpf_hdr[8..12].copy_from_slice(&(tex_count as u32).to_le_bytes());
    for (i, &(lo, hi)) in descs_out.iter().enumerate() {
        let o = 16 + i * 16;
        etpf_hdr[o..o + 8].copy_from_slice(&lo.to_le_bytes());
        etpf_hdr[o + 8..o + 16].copy_from_slice(&hi.to_le_bytes());
    }

    let cnt = 1 + raw_chunks_in.len() + 1;
    let idx_area_end = 16 + cnt * 8 + 16;
    let c0_file_off = ((idx_area_end + 255) & !255) as u64;
    if let Some(parent) = out_path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let mut f = File::create(out_path).unwrap();
    f.write_all(&vec![0u8; c0_file_off as usize]).unwrap();

    let mut idx = vec![0u64; cnt];
    let zeros_256 = [0u8; 256];
    let c0_aligned = (etpf_hdr.len() + 255) & !255;
    let c0_pad = c0_aligned - etpf_hdr.len();
    f.write_all(&etpf_hdr).unwrap();
    if c0_pad > 0 {
        f.write_all(&zeros_256[..c0_pad]).unwrap();
    }
    idx[0] = ((c0_file_off / 256) & 0x03FF_FFFF) | (((c0_pad as u64) & 0xFFF) << 52);
    let mut cursor = c0_file_off + c0_aligned as u64;

    for (ci, (u_off, raw_seg)) in raw_chunks_in.iter().enumerate() {
        let comp = zlib_compress(raw_seg, 1).unwrap();
        let (codec4, bytes): (u8, &[u8]) = if ci == 0 || comp.len() >= raw_seg.len() {
            (0, raw_seg)
        } else {
            (8, &comp)
        };
        let aligned = (bytes.len() + 255) & !255;
        let pad = aligned - bytes.len();
        f.write_all(bytes).unwrap();
        if pad > 0 {
            f.write_all(&zeros_256[..pad]).unwrap();
        }
        idx[1 + ci] = ((cursor / 256) & 0x03FF_FFFF)
            | (((codec4 as u64) & 0xF) << 26)
            | (((*u_off / 4096) & 0x3F_FFFF) << 30)
            | (((pad as u64) & 0xFFF) << 52);
        cursor += aligned as u64;
    }
    idx[cnt - 1] = ((cursor / 256) & 0x03FF_FFFF) | (((uncomp_total / 4096) & 0x3F_FFFF) << 30);

    let mut rds5_hdr = [0u8; 16];
    rds5_hdr[0..4].copy_from_slice(RDS5_MAGIC);
    rds5_hdr[4..8].copy_from_slice(&(cnt as u32).to_le_bytes());
    rds5_hdr[8..16].copy_from_slice(&uncomp_total.to_le_bytes());
    f.seek(SeekFrom::Start(0)).unwrap();
    f.write_all(&rds5_hdr).unwrap();
    for &e in &idx {
        f.write_all(&e.to_le_bytes()).unwrap();
    }
    f.write_all(&etpf_hdr[0..16]).unwrap();
    f.flush().unwrap();
    refs_out
}

fn run_cli(exe: &Path, args: &[&str]) -> (i32, String, String) {
    let out = Command::new(exe)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("spawning {} failed: {e}", exe.display()));
    let code = out.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    (code, stdout, stderr)
}

#[test]
fn r52_cli_e2e_cook_v2_readback_repro_rejections_and_default_0x50_regression() {
    let exe = rpf9_cooker_exe();
    let (exe_len, exe_sha) = compute_file_sha256_and_len(&exe).unwrap();

    let (work_dir, keep_evidence) = match std::env::var("GTA6_R52_EVIDENCE_DIR") {
        Ok(dir) if !dir.trim().is_empty() => {
            let p = PathBuf::from(dir);
            fs::create_dir_all(&p).unwrap();
            (p, true)
        }
        _ => {
            let p = std::env::temp_dir().join(format!("r52_pc_v2_cli_e2e_{}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            (p, false)
        }
    };

    println!("=== [R52 E2E] rpf9_cooker CLI PC Native v2 Offline Verification ===");
    println!("COOKER_EXE={} bytes={} sha256={}", exe.display(), exe_len, exe_sha);

    // 1. Synthesize non-empty 7-texture raw Xbox (.ttpf 0x00) fixture with independent pre-tiled oracle
    let raw_fixture = work_dir.join("fixture_raw_xbox_0x00.ttpf");
    let pre_tiled_refs = write_synthetic_raw_xbox_fixture(&raw_fixture);
    let (raw_len, raw_sha) = compute_file_sha256_and_len(&raw_fixture).unwrap();
    println!(
        "[FIXTURE] path={} textures={} bytes={} sha256={}",
        raw_fixture.display(),
        pre_tiled_refs.len(),
        raw_len,
        raw_sha
    );
    assert_eq!(pre_tiled_refs.len(), 8);

    // 2. Explicit non-default CLI entry `cook-ttpf-v2` (Run 1: threads=1, Run 2: threads=4) -> reproducibility check
    let v2_run1 = work_dir.join("out_v2_run1").join("sample_pc_v2.ttpf");
    let v2_cp = work_dir.join("out_v2_run1").join("sample_pc_v2.v2_done");
    let v2_run2 = work_dir.join("out_v2_run2").join("sample_pc_v2.ttpf");

    let (rc1, out1, err1) = run_cli(
        &exe,
        &[
            "cook-ttpf-v2",
            raw_fixture.to_str().unwrap(),
            v2_run1.to_str().unwrap(),
            "--level",
            "1",
            "--threads",
            "1",
            "--checkpoint-file",
            v2_cp.to_str().unwrap(),
            "--checkpoint-token",
            "r52_v2_tok",
        ],
    );
    println!("[COOK_V2_RUN1] rc={rc1} stdout={} stderr={}", out1.trim(), err1.trim());
    assert_eq!(rc1, 0, "cook-ttpf-v2 run1 failed: {err1}");
    assert!(v2_run1.is_file());
    assert!(!staging_tmp_path(&v2_run1).exists());
    assert_eq!(fs::read_to_string(&v2_cp).unwrap().trim(), "r52_v2_tok");

    let (rc2, out2, err2) = run_cli(
        &exe,
        &[
            "cook-ttpf-v2",
            raw_fixture.to_str().unwrap(),
            v2_run2.to_str().unwrap(),
            "--level",
            "1",
            "--threads",
            "4",
        ],
    );
    println!("[COOK_V2_RUN2] rc={rc2} stdout={} stderr={}", out2.trim(), err2.trim());
    assert_eq!(rc2, 0, "cook-ttpf-v2 run2 failed: {err2}");

    let (v2_len1, v2_sha1) = compute_file_sha256_and_len(&v2_run1).unwrap();
    let (v2_len2, v2_sha2) = compute_file_sha256_and_len(&v2_run2).unwrap();
    println!(
        "[REPRODUCIBILITY] run1=({v2_len1} B, {v2_sha1}) run2=({v2_len2} B, {v2_sha2}) byte_identical={}",
        v2_sha1 == v2_sha2 && v2_len1 == v2_len2
    );
    assert_eq!(v2_len1, v2_len2);
    assert_eq!(v2_sha1, v2_sha2);

    // 3A. Independent read-back directly against ORIGINAL pre-tiled synthetic fixture ground truth
    let ref_ver = verify_ttpf_v2_against_references(&v2_run1, Some(&pre_tiled_refs))
        .expect("independent read-back against pre-tiled fixture ground truth failed");
    println!(
        "[INDEPENDENT_PRETILED_READBACK] PASS textures={} levels={} subs={} valid_bytes={} pad_zero_bytes={} lut29={}",
        ref_ver.textures_checked,
        ref_ver.levels_checked,
        ref_ver.subs_checked,
        ref_ver.valid_bytes_checked,
        ref_ver.padding_bytes_checked,
        ref_ver.pc_lut32[29]
    );
    assert_eq!(ref_ver.textures_checked, 8);
    assert_eq!(ref_ver.pc_lut32[29], 36864);
    assert_eq!(ref_ver.pc_lut32[30], 61440);
    assert_eq!(ref_ver.pc_lut32[31], 126976);
    assert_eq!(ref_ver.sha256, v2_sha1);

    // 3B. Real CLI `verify-ttpf-v2 <v2> --orig <raw>` independent read-back & detailed report
    let report_path = work_dir.join("verify_ttpf_v2_report.txt");
    let (rc_ver, out_ver, err_ver) = run_cli(
        &exe,
        &[
            "verify-ttpf-v2",
            v2_run1.to_str().unwrap(),
            "--orig",
            raw_fixture.to_str().unwrap(),
            "--report-out",
            report_path.to_str().unwrap(),
        ],
    );
    println!("[CLI_VERIFY_V2] rc={rc_ver}\n{}", out_ver.trim());
    assert_eq!(rc_ver, 0, "verify-ttpf-v2 failed: {err_ver}");
    assert!(out_ver.contains("PC_V2_VERIFY_PASS textures=8"));
    assert!(out_ver.contains("slot29=36864 slot30=61440 slot31=126976"));
    // Verify file unchanged after verify-ttpf-v2
    let (post_len, post_sha) = compute_file_sha256_and_len(&v2_run1).unwrap();
    assert_eq!((v2_len1, v2_sha1.as_str()), (post_len, post_sha.as_str()));

    // 4. Default 0x50 CLI path regression (`cook-ttpf` + `cook-all-ttpf` resume + anti-contamination)
    let default_0x50 = work_dir.join("default_0x50_single").join("fixture_0x50.ttpf");
    let (rc_v1, out_v1, err_v1) = run_cli(
        &exe,
        &[
            "cook-ttpf",
            raw_fixture.to_str().unwrap(),
            default_0x50.to_str().unwrap(),
            "--level",
            "1",
            "--threads",
            "2",
        ],
    );
    let (v1_len, v1_sha) = compute_file_sha256_and_len(&default_0x50).unwrap();
    println!(
        "[DEFAULT_0x50_SINGLE] rc={rc_v1} bytes={v1_len} sha256={v1_sha} valid_0x50={} stdout={}",
        is_valid_cooked_ttpf_header(&default_0x50),
        out_v1.trim()
    );
    assert_eq!(rc_v1, 0, "default cook-ttpf failed: {err_v1}");
    assert!(is_valid_cooked_ttpf_header(&default_0x50));
    // Verify default 0x50 path did NOT accept v2 archive as completed 0x50!
    assert!(!is_valid_cooked_ttpf_header(&v2_run1));

    let all_src = work_dir.join("default_all_src");
    let all_dst = work_dir.join("default_all_dst");
    let all_cp = work_dir.join("default_all_cp");
    fs::create_dir_all(&all_src).unwrap();
    fs::copy(&raw_fixture, all_src.join("sample.ttpf")).unwrap();

    // Pass 1: cooks 0x50 and writes checkpoint
    let (rc_a1, out_a1, err_a1) = run_cli(
        &exe,
        &[
            "cook-all-ttpf",
            all_src.to_str().unwrap(),
            all_dst.to_str().unwrap(),
            "--level",
            "1",
            "--threads",
            "2",
            "--checkpoint-dir",
            all_cp.to_str().unwrap(),
            "--checkpoint-token",
            "tok_0x50_r52",
        ],
    );
    assert_eq!(rc_a1, 0, "cook-all-ttpf pass1 failed: {err_a1}");
    let cooked_all_pack = all_dst.join("sample.ttpf");
    let cp_all_file = all_cp.join("ttpf_sample.ttpf.done");
    assert!(is_valid_cooked_ttpf_header(&cooked_all_pack));
    assert_eq!(fs::read_to_string(&cp_all_file).unwrap().trim(), "tok_0x50_r52");
    let (all_v1_len, all_v1_sha) = compute_file_sha256_and_len(&cooked_all_pack).unwrap();
    let mtime_before = fs::metadata(&cooked_all_pack).unwrap().modified().unwrap();

    // Pass 2: resume skips already-cooked 0x50 pack without rewriting
    let (rc_a2, out_a2, err_a2) = run_cli(
        &exe,
        &[
            "cook-all-ttpf",
            all_src.to_str().unwrap(),
            all_dst.to_str().unwrap(),
            "--level",
            "1",
            "--threads",
            "2",
            "--checkpoint-dir",
            all_cp.to_str().unwrap(),
            "--checkpoint-token",
            "tok_0x50_r52",
        ],
    );
    assert_eq!(rc_a2, 0, "cook-all-ttpf pass2 resume failed: {err_a2}");
    let mtime_after = fs::metadata(&cooked_all_pack).unwrap().modified().unwrap();
    assert_eq!(mtime_before, mtime_after, "resume unexpectedly rewrote valid 0x50 pack");
    assert!(out_a2.contains("0 textures cooked"), "expected skip on resume, got: {out_a2}");
    println!(
        "[DEFAULT_0x50_RESUME] pass1_rc={rc_a1} pass2_rc={rc_a2} skipped_mtime_unchanged=true pass1_summary='{}' pass2_summary='{}'",
        out_a1.lines().last().unwrap_or(""),
        out_a2.lines().last().unwrap_or("")
    );

    // Anti-contamination: overwrite destination with valid 0x52 v2 archive while keeping matching checkpoint token!
    fs::copy(&v2_run1, &cooked_all_pack).unwrap();
    let recognized_v2_as_0x50 = is_valid_cooked_ttpf_header(&cooked_all_pack);
    assert!(
        !recognized_v2_as_0x50,
        "legacy 0x50 header check MUST NOT accept 0x52 PC v2 pack!"
    );
    let (rc_a3, out_a3, err_a3) = run_cli(
        &exe,
        &[
            "cook-all-ttpf",
            all_src.to_str().unwrap(),
            all_dst.to_str().unwrap(),
            "--level",
            "1",
            "--threads",
            "2",
            "--checkpoint-dir",
            all_cp.to_str().unwrap(),
            "--checkpoint-token",
            "tok_0x50_r52",
        ],
    );
    assert_eq!(rc_a3, 0, "cook-all-ttpf recook after v2 contamination failed: {err_a3}");
    assert!(is_valid_cooked_ttpf_header(&cooked_all_pack));
    let (recook_len, recook_sha) = compute_file_sha256_and_len(&cooked_all_pack).unwrap();
    assert_ne!(recook_sha, v2_sha1, "cook-all-ttpf MUST have replaced 0x52 v2 with 0x50");
    assert_eq!((recook_len, recook_sha), (all_v1_len, all_v1_sha));
    assert!(out_a3.contains("8 textures cooked"), "expected recook of 8 textures, got: {out_a3}");
    println!(
        "[ANTI_CONTAMINATION] v2_recognized_by_0x50={recognized_v2_as_0x50} cook_all_recooked_to_0x50=true rc={rc_a3}"
    );

    // 5. Real CLI Rejection Matrix (18 cases)
    let bad_dir = work_dir.join("reject_cases");
    fs::create_dir_all(&bad_dir).unwrap();
    let parsed = open_and_validate_pc_v2_ttpf(&v2_run1).unwrap();
    let valid_bytes = fs::read(&v2_run1).unwrap();
    let cnt = parsed.chunks.len() + 1;
    let c0_off = parsed.chunks[0].file_off as usize;
    let tr_off = 16 + cnt * 8;
    let g6_off =
        pc_v2_layout::g6t2_block_offset(parsed.chunks[0].uncomp_len, parsed.etpf_descs.len())
            .unwrap();

    let mut reject_pass = 0usize;
    let mut check_cli_reject =
        |id: &str, path: &Path, orig: Option<&Path>, expected_substr: &str| {
            let mut args: Vec<&str> = vec!["verify-ttpf-v2", path.to_str().unwrap()];
            if let Some(o) = orig {
                args.push("--orig");
                args.push(o.to_str().unwrap());
            }
            let (rc, _out, err) = run_cli(&exe, &args);
            let err_one_line = err.replace('\r', " ").replace('\n', " | ");
            assert_ne!(rc, 0, "reject case {id} unexpectedly exited 0!");
            assert!(
                err_one_line.contains(expected_substr),
                "reject case {id}: expected stderr containing '{expected_substr}', got: {err_one_line}"
            );
            reject_pass += 1;
            println!("  [REJECT {id}] rc={rc} expected='{expected_substr}' stderr='{}'", err_one_line.trim());
        };

    check_cli_reject("R01_legacy_0x50", &default_0x50, None, "LegacyV1Marker0x50");
    check_cli_reject("R02_raw_xbox_0x00", &raw_fixture, None, "RawXboxMarker0x00");

    let mut run_mut_reject =
        |id: &str, mutate: &dyn Fn(&mut Vec<u8>), orig: Option<&Path>, expected_substr: &str| {
            let mut b = valid_bytes.clone();
            mutate(&mut b);
            let p = bad_dir.join(format!("{id}.ttpf"));
            fs::write(&p, &b).unwrap();
            check_cli_reject(id, &p, orig, expected_substr);
        };

    run_mut_reject(
        "R03_unknown_marker_0x51",
        &|b| {
            b[tr_off + 7] = 0x51;
            b[c0_off + 7] = 0x51;
        },
        None,
        "UnknownMarker(81)",
    );
    run_mut_reject("R04_bad_rds5_magic", &|b| b[0] = b'X', None, "BadRds5Magic");
    run_mut_reject(
        "R05_bad_etpf_magic",
        &|b| {
            b[tr_off] = b'X';
            b[c0_off] = b'X';
        },
        None,
        "BadEtpfMagic",
    );
    run_mut_reject(
        "R06_trailer_mismatch",
        &|b| b[tr_off + 15] ^= 0xFF,
        None,
        "BadEtpfMagic",
    );
    run_mut_reject(
        "R07_bad_g6t2_magic",
        &|b| b[c0_off + g6_off] = b'X',
        None,
        "MissingOrBadG6T2",
    );
    run_mut_reject(
        "R08_g6t2_ver_99",
        &|b| b[c0_off + g6_off + 4..c0_off + g6_off + 8].copy_from_slice(&99u32.to_le_bytes()),
        None,
        "UnsupportedG6T2Version(99)",
    );
    run_mut_reject(
        "R09_g6t2_bad_flags",
        &|b| b[c0_off + g6_off + 12..c0_off + g6_off + 16].copy_from_slice(&0u32.to_le_bytes()),
        None,
        "MissingOrBadG6T2",
    );
    run_mut_reject(
        "R10_lut29_zeroed",
        &|b| {
            let o = c0_off + g6_off + 16 + 29 * 4;
            b[o..o + 4].copy_from_slice(&0u32.to_le_bytes());
        },
        None,
        "Bit59LutMismatch",
    );
    run_mut_reject(
        "R11_lut29_undersized",
        &|b| {
            let o = c0_off + g6_off + 16 + 29 * 4;
            b[o..o + 4].copy_from_slice(&49152u32.to_le_bytes());
        },
        None,
        "Bit59LutMismatch",
    );
    run_mut_reject(
        "R12_truncated_32b",
        &|b| b.truncate(b.len() - 32),
        None,
        "BadChunkBounds",
    );
    run_mut_reject(
        "R13_trailing_garbage",
        &|b| b.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]),
        None,
        "BadChunkBounds",
    );
    run_mut_reject(
        "R14_oob_descriptor",
        &|b| {
            let o = c0_off + 16 + 8;
            let mut h = u64::from_le_bytes(b[o..o + 8].try_into().unwrap());
            h = (h & !ETPF_MAX_OFFSET_4K) | ETPF_MAX_OFFSET_4K;
            b[o..o + 8].copy_from_slice(&h.to_le_bytes());
        },
        None,
        "DescriptorOutOfBounds",
    );
    let tex0_off_4k = parsed.etpf_descs[0].1 & ETPF_MAX_OFFSET_4K;
    run_mut_reject(
        "R15_overlap_tex1_into_tex0",
        &|b| {
            let o = c0_off + 16 + 16 + 8;
            let mut h = u64::from_le_bytes(b[o..o + 8].try_into().unwrap());
            h = (h & !ETPF_MAX_OFFSET_4K) | tex0_off_4k;
            b[o..o + 8].copy_from_slice(&h.to_le_bytes());
        },
        None,
        "OverlappingTextureRanges",
    );
    run_mut_reject(
        "R16_illegal_bcpack_codec",
        &|b| {
            let q1_off = 16 + 8;
            let mut q1 = u64::from_le_bytes(b[q1_off..q1_off + 8].try_into().unwrap());
            q1 = (q1 & !(0xFu64 << 26)) | (1u64 << 26);
            b[q1_off..q1_off + 8].copy_from_slice(&q1.to_le_bytes());
        },
        None,
        "BadChunkBounds",
    );
    // Find a zlib-compressed chunk to corrupt its deflate stream
    let zch = parsed
        .chunks
        .iter()
        .skip(1)
        .find(|c| c.codec4 == 8)
        .expect("expected at least one zlib chunk in v2 sample");
    let zpos = zch.file_off as usize;
    run_mut_reject(
        "R17_corrupt_zlib_stream",
        &|b| {
            b[zpos] ^= 0xFF;
            b[zpos + 1] ^= 0xFF;
        },
        None,
        "ShortRead",
    );
    // Flip 1 valid payload byte inside a raw chunk (or re-compress zlib chunk with 1 flipped byte)
    // and prove CLI `verify-ttpf-v2 --orig` catches PAYLOAD MISMATCH!
    {
        let ch1 = parsed.chunks[1];
        let mut raw_dec = if ch1.codec4 == 0 {
            valid_bytes[ch1.file_off as usize..ch1.file_off as usize + ch1.uncomp_len].to_vec()
        } else {
            let tr = pc_v2_layout::read_v2_range_traced(
                &v2_run1,
                &parsed.chunks,
                ch1.uncomp_off,
                ch1.uncomp_len,
            )
            .unwrap();
            tr.data
        };
        raw_dec[0] ^= 0x01; // flip 1 valid pixel/block bit at tex[0] mip0 row0 byte0
        let mut alt_chunks: Vec<(u64, Vec<u8>)> = Vec::new();
        for (idx_c, ch) in parsed.chunks.iter().skip(1).enumerate() {
            if idx_c == 0 {
                alt_chunks.push((ch.uncomp_off, raw_dec.clone()));
            } else {
                let tr = pc_v2_layout::read_v2_range_traced(
                    &v2_run1,
                    &parsed.chunks,
                    ch.uncomp_off,
                    ch.uncomp_len,
                )
                .unwrap();
                alt_chunks.push((ch.uncomp_off, tr.data));
            }
        }
        let tampered_payload_path = bad_dir.join("R18_flipped_payload_1bit.ttpf");
        pc_v2_layout::write_pc_v2_ttpf_archive_with_level(
            &tampered_payload_path,
            &parsed.etpf_descs,
            &parsed.pc_lut32,
            &alt_chunks,
            parsed.chunks[0].uncomp_len as u64,
            parsed.uncomp_total,
            1,
        )
        .unwrap();
        check_cli_reject(
            "R18_flipped_payload_1bit",
            &tampered_payload_path,
            Some(&raw_fixture),
            "PAYLOAD MISMATCH tex[0]",
        );
    }
    assert_eq!(reject_pass, 18);

    // 6. Real CLI `cook-ttpf-v2` failure-path atomicity (before/after file & checkpoint state)
    let fail_dir = work_dir.join("cook_v2_fail_atomicity");
    fs::create_dir_all(&fail_dir).unwrap();

    // F01: Legacy 0x50 fed as source to cook-ttpf-v2 -> non-zero, no dst, no cp, no .v2_tmp
    let f01_dst = fail_dir.join("f01_must_not_exist.ttpf");
    let f01_cp = fail_dir.join("f01_must_not_exist.done");
    let (rc_f01, _, err_f01) = run_cli(
        &exe,
        &[
            "cook-ttpf-v2",
            default_0x50.to_str().unwrap(),
            f01_dst.to_str().unwrap(),
            "--checkpoint-file",
            f01_cp.to_str().unwrap(),
            "--checkpoint-token",
            "tok_f01",
        ],
    );
    assert_ne!(rc_f01, 0);
    assert!(!f01_dst.exists());
    assert!(!f01_cp.exists());
    assert!(!staging_tmp_path(&f01_dst).exists());
    println!(
        "  [FAIL_ATOMIC F01] rc={rc_f01} dst_exists=false cp_exists=false tmp_exists=false err='{}'",
        err_f01.replace('\r', " ").replace('\n', " | ").trim()
    );

    // F02: Truncated raw source into pre-existing sentinel dst -> non-zero, sentinel untouched, no cp, no .v2_tmp
    let trunc_raw = fail_dir.join("truncated_raw.ttpf");
    let raw_bytes = fs::read(&raw_fixture).unwrap();
    fs::write(&trunc_raw, &raw_bytes[..raw_bytes.len() - 64]).unwrap();
    let f02_dst = fail_dir.join("f02_existing_sentinel.ttpf");
    let f02_cp = fail_dir.join("f02_must_not_exist.done");
    fs::write(&f02_dst, b"PRE_EXISTING_SENTINEL_UNTOUCHED").unwrap();
    let (pre_f02_len, pre_f02_sha) = compute_file_sha256_and_len(&f02_dst).unwrap();
    let (rc_f02, _, err_f02) = run_cli(
        &exe,
        &[
            "cook-ttpf-v2",
            trunc_raw.to_str().unwrap(),
            f02_dst.to_str().unwrap(),
            "--checkpoint-file",
            f02_cp.to_str().unwrap(),
            "--checkpoint-token",
            "tok_f02",
        ],
    );
    let (post_f02_len, post_f02_sha) = compute_file_sha256_and_len(&f02_dst).unwrap();
    assert_ne!(rc_f02, 0);
    assert_eq!((pre_f02_len, pre_f02_sha), (post_f02_len, post_f02_sha));
    assert!(!f02_cp.exists());
    assert!(!staging_tmp_path(&f02_dst).exists());
    println!(
        "  [FAIL_ATOMIC F02] rc={rc_f02} sentinel_unchanged=true cp_exists=false tmp_exists=false err='{}'",
        err_f02.replace('\r', " ").replace('\n', " | ").trim()
    );

    // F03: Empty checkpoint token rejected BEFORE cooking -> no dst, no cp
    let f03_dst = fail_dir.join("f03_must_not_exist.ttpf");
    let f03_cp = fail_dir.join("f03_must_not_exist.done");
    let (rc_f03, _, err_f03) = run_cli(
        &exe,
        &[
            "cook-ttpf-v2",
            raw_fixture.to_str().unwrap(),
            f03_dst.to_str().unwrap(),
            "--checkpoint-file",
            f03_cp.to_str().unwrap(),
            "--checkpoint-token",
            "",
        ],
    );
    assert_ne!(rc_f03, 0);
    assert!(!f03_dst.exists());
    assert!(!f03_cp.exists());
    assert!(!staging_tmp_path(&f03_dst).exists());
    println!(
        "  [FAIL_ATOMIC F03] rc={rc_f03} dst_exists=false cp_exists=false err='{}'",
        err_f03.replace('\r', " ").replace('\n', " | ").trim()
    );

    // F04 (R53 checkpoint boundary): checkpoint path is an existing directory ->
    // real CLI must fail non-zero AND must NOT publish new dst OR overwrite pre-existing dst sentinel!
    let f04_cp_dir = fail_dir.join("f04_cp_is_dir.done");
    fs::create_dir_all(&f04_cp_dir).unwrap();
    let f04_dst_new = fail_dir.join("f04_new_must_not_exist.ttpf");
    let (rc_f04a, _, err_f04a) = run_cli(
        &exe,
        &[
            "cook-ttpf-v2",
            raw_fixture.to_str().unwrap(),
            f04_dst_new.to_str().unwrap(),
            "--checkpoint-file",
            f04_cp_dir.to_str().unwrap(),
            "--checkpoint-token",
            "tok_f04a",
        ],
    );
    assert_ne!(rc_f04a, 0);
    assert!(!f04_dst_new.exists());
    assert!(!staging_tmp_path(&f04_dst_new).exists());
    assert!(!staging_backup_path(&f04_dst_new).exists());
    assert!(!checkpoint_tmp_path(&f04_cp_dir).exists());

    let f04_dst_exist = fail_dir.join("f04_existing_sentinel.ttpf");
    fs::write(&f04_dst_exist, b"F04_PRE_EXISTING_SENTINEL").unwrap();
    let (pre_f04_len, pre_f04_sha) = compute_file_sha256_and_len(&f04_dst_exist).unwrap();
    let (rc_f04b, _, err_f04b) = run_cli(
        &exe,
        &[
            "cook-ttpf-v2",
            raw_fixture.to_str().unwrap(),
            f04_dst_exist.to_str().unwrap(),
            "--checkpoint-file",
            f04_cp_dir.to_str().unwrap(),
            "--checkpoint-token",
            "tok_f04b",
        ],
    );
    assert_ne!(rc_f04b, 0);
    assert_eq!(
        compute_file_sha256_and_len(&f04_dst_exist).unwrap(),
        (pre_f04_len, pre_f04_sha)
    );
    assert!(!staging_tmp_path(&f04_dst_exist).exists());
    assert!(!staging_backup_path(&f04_dst_exist).exists());
    assert!(!checkpoint_tmp_path(&f04_cp_dir).exists());
    println!(
        "  [FAIL_ATOMIC F04] rc_new={rc_f04a} rc_exist={rc_f04b} new_absent=true sentinel_unchanged=true err_new='{}' err_exist='{}'",
        err_f04a.replace('\r', " ").replace('\n', " | ").trim(),
        err_f04b.replace('\r', " ").replace('\n', " | ").trim()
    );

    // F05 (R53 checkpoint boundary): checkpoint parent path blocked by a regular file ->
    // real CLI must fail non-zero, leave pre-existing sentinel untouched, and leave zero temps!
    let f05_blocker = fail_dir.join("f05_parent_blocker_file");
    fs::write(&f05_blocker, b"BLOCKER_FILE").unwrap();
    let f05_cp = f05_blocker.join("blocked.done");
    let f05_dst = fail_dir.join("f05_existing_sentinel.ttpf");
    fs::write(&f05_dst, b"F05_PRE_EXISTING_SENTINEL").unwrap();
    let (pre_f05_len, pre_f05_sha) = compute_file_sha256_and_len(&f05_dst).unwrap();
    let (rc_f05, _, err_f05) = run_cli(
        &exe,
        &[
            "cook-ttpf-v2",
            raw_fixture.to_str().unwrap(),
            f05_dst.to_str().unwrap(),
            "--checkpoint-file",
            f05_cp.to_str().unwrap(),
            "--checkpoint-token",
            "tok_f05",
        ],
    );
    assert_ne!(rc_f05, 0);
    assert_eq!(
        compute_file_sha256_and_len(&f05_dst).unwrap(),
        (pre_f05_len, pre_f05_sha)
    );
    assert!(!staging_tmp_path(&f05_dst).exists());
    assert!(!staging_backup_path(&f05_dst).exists());
    println!(
        "  [FAIL_ATOMIC F05] rc={rc_f05} sentinel_unchanged=true tmp_exists=false err='{}'",
        err_f05.replace('\r', " ").replace('\n', " | ").trim()
    );

    // Keep unused marker reference clean if clippy/compiler inspects
    let _ = ETPF_LEGACY_V1_MARKER;

    println!(
        "R52_CLI_E2E_SUMMARY textures=8 repro=PASS pre_tiled_readback=PASS cli_verify=PASS rejects={reject_pass}/18 fail_atomicity=5/5 default_0x50_regression=PASS"
    );

    if !keep_evidence {
        let _ = fs::remove_dir_all(&work_dir);
    }
}
