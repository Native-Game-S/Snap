//! OI-017 build-time `.gta6pc` helpers for zero-VA-lookup DXR `compact_geom[1..4]` tagging.
//!
//! Replaces the 9 raw `sga::Buffer` VB GPU-VA read sites (`0x03269914`, `0x0326b7f8`,
//! `0x0326b8e0`, `0x0552deb3`, `0x0552df8a`, `0x0326ce0b`, `0x04ee0319`, `0x0503be20`,
//! `0x05c0c3dc`) with register-, flag-, and YMM0..5-preserving stubs that tag
//! `compact_geom[1..4]` with each buffer's pre-assigned 12-bit system raw SRV slot index
//! directly from its `sga::Buffer*` pointer before reading `[buf + 0x38]`.

use anyhow::{Result, bail};

fn disp32(from_next_rva: u32, target_rva: u32) -> Result<[u8; 4]> {
    let d = i64::from(target_rva) - i64::from(from_next_rva);
    if d < i64::from(i32::MIN) || d > i64::from(i32::MAX) {
        bail!("OI-017 disp32 out of range: {from_next_rva:#x} -> {target_rva:#x}");
    }
    Ok((d as i32).to_le_bytes())
}

/// Shared trampoline in `.gta6pc`: saves `ymm0..ymm5`, aligns `rsp` to 16B with 32B shadow space,
/// invokes `gta6_native_compact_geom_tag_bufs(rcx, rdx, r8, r9)` via IAT, restores `ymm0..ymm5`
/// and `rsp`, and returns. Caller stub saves/restores GPRs and `eflags`.
pub fn emit_pc_call_tag_compact_geom(helper_rva: u32, iat_slot_rva: u32) -> Result<Vec<u8>> {
    let mut b = Vec::with_capacity(140);
    // push rbp; mov rbp, rsp; and rsp, -16; sub rsp, 0xe0
    b.extend_from_slice(&[0x55, 0x48, 0x89, 0xE5, 0x48, 0x83, 0xE4, 0xF0]);
    b.extend_from_slice(&[0x48, 0x81, 0xEC, 0xE0, 0x00, 0x00, 0x00]);
    // Save ymm0..ymm5 at [rsp + 0x20 .. 0xe0]
    b.extend_from_slice(&[0xC5, 0xFC, 0x11, 0x44, 0x24, 0x20]); // vmovups [rsp+0x20], ymm0
    b.extend_from_slice(&[0xC5, 0xFC, 0x11, 0x4C, 0x24, 0x40]); // vmovups [rsp+0x40], ymm1
    b.extend_from_slice(&[0xC5, 0xFC, 0x11, 0x54, 0x24, 0x60]); // vmovups [rsp+0x60], ymm2
    b.extend_from_slice(&[0xC5, 0xFC, 0x11, 0x9C, 0x24, 0x80, 0x00, 0x00, 0x00]); // ymm3
    b.extend_from_slice(&[0xC5, 0xFC, 0x11, 0xA4, 0x24, 0xA0, 0x00, 0x00, 0x00]); // ymm4
    b.extend_from_slice(&[0xC5, 0xFC, 0x11, 0xAC, 0x24, 0xC0, 0x00, 0x00, 0x00]); // ymm5
    b.extend_from_slice(&[0xC5, 0xF8, 0x77]); // vzeroupper
    // call qword ptr [rip + disp32(iat_slot_rva)]
    let next_call = helper_rva + b.len() as u32 + 6;
    b.extend_from_slice(&[0xFF, 0x15]);
    b.extend_from_slice(&disp32(next_call, iat_slot_rva)?);
    // Restore ymm0..ymm5
    b.extend_from_slice(&[0xC5, 0xFC, 0x10, 0x44, 0x24, 0x20]); // vmovups ymm0, [rsp+0x20]
    b.extend_from_slice(&[0xC5, 0xFC, 0x10, 0x4C, 0x24, 0x40]); // vmovups ymm1, [rsp+0x40]
    b.extend_from_slice(&[0xC5, 0xFC, 0x10, 0x54, 0x24, 0x60]); // vmovups ymm2, [rsp+0x60]
    b.extend_from_slice(&[0xC5, 0xFC, 0x10, 0x9C, 0x24, 0x80, 0x00, 0x00, 0x00]); // ymm3
    b.extend_from_slice(&[0xC5, 0xFC, 0x10, 0xA4, 0x24, 0xA0, 0x00, 0x00, 0x00]); // ymm4
    b.extend_from_slice(&[0xC5, 0xFC, 0x10, 0xAC, 0x24, 0xC0, 0x00, 0x00, 0x00]); // ymm5
    // mov rsp, rbp; pop rbp; ret
    b.extend_from_slice(&[0x48, 0x89, 0xEC, 0x5D, 0xC3]);
    Ok(b)
}

/// Per-site `.gta6pc` stub (`site` 1..=9) that tags `compact_geom[1..4]`, executes the
/// original `[buf + 0x38]` VB GPU-VA load + displaced instructions, and jumps to `resume_rva`.
pub fn emit_tag_compact_geom_stub(
    stub_rva: u32,
    helper_rva: u32,
    resume_rva: u32,
    site: u8,
) -> Result<Vec<u8>> {
    const RVA_CG_STATIC_0: u32 = 0x0840_dcd8;
    const RVA_CG_STATIC_0_VB: u32 = 0x0840_dce0;
    const RVA_CG_STATIC_1: u32 = 0x0840_dd08;
    const RVA_CG_STATIC_1_VB: u32 = 0x0840_dd10;

    let mut b = Vec::with_capacity(96);
    // Save volatile GPRs + eflags (8 pushes = 0x40 bytes; preserves rsp % 16)
    b.extend_from_slice(&[
        0x50, 0x51, 0x52, 0x41, 0x50, 0x41, 0x51, 0x41, 0x52, 0x41, 0x53, 0x9C,
    ]);
    match site {
        1 => {
            // 0x03269914: cg = [rsp_orig + 0x98] = [rsp + 0xd8], vb = r9, ib = r10, mask = 3
            b.extend_from_slice(&[0x48, 0x8D, 0x8C, 0x24, 0xD8, 0x00, 0x00, 0x00]); // lea rcx, [rsp+0xd8]
            b.extend_from_slice(&[0x4C, 0x89, 0xCA]); // mov rdx, r9
            b.extend_from_slice(&[0x4D, 0x89, 0xD0]); // mov r8, r10
            b.extend_from_slice(&[0x41, 0xB9, 0x03, 0x00, 0x00, 0x00]); // mov r9d, 3
        }
        2 => {
            // 0x0326b7f8: cg = 0x0840dcd8, vb = rax, ib = r8, mask = 3
            let next_lea = stub_rva + b.len() as u32 + 7;
            b.extend_from_slice(&[0x48, 0x8D, 0x0D]);
            b.extend_from_slice(&disp32(next_lea, RVA_CG_STATIC_0)?);
            b.extend_from_slice(&[0x48, 0x89, 0xC2]); // mov rdx, rax
            b.extend_from_slice(&[0x41, 0xB9, 0x03, 0x00, 0x00, 0x00]); // mov r9d, 3
        }
        3 => {
            // 0x0326b8e0: cg = 0x0840dd08, vb = rax, ib = r8, mask = 3
            let next_lea = stub_rva + b.len() as u32 + 7;
            b.extend_from_slice(&[0x48, 0x8D, 0x0D]);
            b.extend_from_slice(&disp32(next_lea, RVA_CG_STATIC_1)?);
            b.extend_from_slice(&[0x48, 0x89, 0xC2]); // mov rdx, rax
            b.extend_from_slice(&[0x41, 0xB9, 0x03, 0x00, 0x00, 0x00]); // mov r9d, 3
        }
        4 => {
            // 0x0552deb3: cg = 0x0840dcd8, vb = rcx, ib = rdx, mask = 3
            b.extend_from_slice(&[0x49, 0x89, 0xD0]); // mov r8, rdx
            b.extend_from_slice(&[0x48, 0x89, 0xCA]); // mov rdx, rcx
            let next_lea = stub_rva + b.len() as u32 + 7;
            b.extend_from_slice(&[0x48, 0x8D, 0x0D]);
            b.extend_from_slice(&disp32(next_lea, RVA_CG_STATIC_0)?);
            b.extend_from_slice(&[0x41, 0xB9, 0x03, 0x00, 0x00, 0x00]); // mov r9d, 3
        }
        5 => {
            // 0x0552df8a: cg = 0x0840dd08, vb = rcx, ib = rdx, mask = 3
            b.extend_from_slice(&[0x49, 0x89, 0xD0]); // mov r8, rdx
            b.extend_from_slice(&[0x48, 0x89, 0xCA]); // mov rdx, rcx
            let next_lea = stub_rva + b.len() as u32 + 7;
            b.extend_from_slice(&[0x48, 0x8D, 0x0D]);
            b.extend_from_slice(&disp32(next_lea, RVA_CG_STATIC_1)?);
            b.extend_from_slice(&[0x41, 0xB9, 0x03, 0x00, 0x00, 0x00]); // mov r9d, 3
        }
        6 => {
            // 0x0326ce0b: cg = rcx, vb = r8, ib = [rdx], mask = 3
            b.extend_from_slice(&[0x48, 0x8B, 0x02]); // mov rax, [rdx]
            b.extend_from_slice(&[0x4C, 0x89, 0xC2]); // mov rdx, r8
            b.extend_from_slice(&[0x49, 0x89, 0xC0]); // mov r8, rax
            b.extend_from_slice(&[0x41, 0xB9, 0x03, 0x00, 0x00, 0x00]); // mov r9d, 3
        }
        7 => {
            // 0x04ee0319: cg = r8 + rdx + 8, vb = r11, ib = none (preserve existing ib_rel), mask = 1
            b.extend_from_slice(&[0x49, 0x8D, 0x4C, 0x10, 0x08]); // lea rcx, [r8 + rdx + 8]
            b.extend_from_slice(&[0x4C, 0x89, 0xDA]); // mov rdx, r11
            b.extend_from_slice(&[0x45, 0x31, 0xC0]); // xor r8d, r8d
            b.extend_from_slice(&[0x41, 0xB9, 0x01, 0x00, 0x00, 0x00]); // mov r9d, 1
        }
        8 => {
            // 0x0503be20: cg = rcx + r15 + 8, vb = r10, ib = rdx, mask = 3
            b.extend_from_slice(&[0x4A, 0x8D, 0x4C, 0x39, 0x08]); // lea rcx, [rcx + r15 + 8]
            b.extend_from_slice(&[0x49, 0x89, 0xD0]); // mov r8, rdx
            b.extend_from_slice(&[0x4C, 0x89, 0xD2]); // mov rdx, r10
            b.extend_from_slice(&[0x41, 0xB9, 0x03, 0x00, 0x00, 0x00]); // mov r9d, 3
        }
        9 => {
            // 0x05c0c3dc: cg = rax, vb = rcx, ib = rdx, mask = 3
            b.extend_from_slice(&[0x49, 0x89, 0xD0]); // mov r8, rdx
            b.extend_from_slice(&[0x48, 0x89, 0xCA]); // mov rdx, rcx
            b.extend_from_slice(&[0x48, 0x89, 0xC1]); // mov rcx, rax
            b.extend_from_slice(&[0x41, 0xB9, 0x03, 0x00, 0x00, 0x00]); // mov r9d, 3
        }
        10 => {
            // 0x0536eca8: mirrored cg copy dst = rax + r8 + 8, src = rdi, mask = 4
            b.extend_from_slice(&[0x4A, 0x8D, 0x4C, 0x00, 0x08]); // lea rcx, [rax + r8 + 8]
            b.extend_from_slice(&[0x48, 0x89, 0xFA]); // mov rdx, rdi
            b.extend_from_slice(&[0x45, 0x31, 0xC0]); // xor r8d, r8d
            b.extend_from_slice(&[0x41, 0xB9, 0x04, 0x00, 0x00, 0x00]); // mov r9d, 4
        }
        11 => {
            // 0x03269bc8: stack cg copy dst = [rsp_orig+0x1c8] = [rsp+0x208], src = [rsp_orig+0x98] = [rsp+0xd8], mask = 4
            b.extend_from_slice(&[0x48, 0x8D, 0x8C, 0x24, 0x08, 0x02, 0x00, 0x00]); // lea rcx, [rsp+0x208]
            b.extend_from_slice(&[0x48, 0x8D, 0x94, 0x24, 0xD8, 0x00, 0x00, 0x00]); // lea rdx, [rsp+0xd8]
            b.extend_from_slice(&[0x45, 0x31, 0xC0]); // xor r8d, r8d
            b.extend_from_slice(&[0x41, 0xB9, 0x04, 0x00, 0x00, 0x00]); // mov r9d, 4
        }
        _ => bail!("unknown OI-017 PcTagCompactGeom site {site}"),
    }
    // call helper_rva
    let next_call = stub_rva + b.len() as u32 + 5;
    b.push(0xE8);
    b.extend_from_slice(&disp32(next_call, helper_rva)?);
    // Restore eflags + volatile GPRs
    b.extend_from_slice(&[
        0x9D, 0x41, 0x5B, 0x41, 0x5A, 0x41, 0x59, 0x41, 0x58, 0x5A, 0x59, 0x58,
    ]);
    // Execute displaced original instructions with `[buf + 0x38]` PC GPU VA offset
    match site {
        1 => {
            b.extend_from_slice(&[0x4D, 0x8B, 0x49, 0x38]); // mov r9, [r9+0x38]
            b.extend_from_slice(&[0x4C, 0x89, 0x8C, 0x24, 0xA0, 0x00, 0x00, 0x00]); // mov [rsp+0xa0], r9
        }
        2 => {
            b.extend_from_slice(&[0x4C, 0x8B, 0x70, 0x38]); // mov r14, [rax+0x38]
            let next_st = stub_rva + b.len() as u32 + 7;
            b.extend_from_slice(&[0x4C, 0x89, 0x35]);
            b.extend_from_slice(&disp32(next_st, RVA_CG_STATIC_0_VB)?);
        }
        3 => {
            b.extend_from_slice(&[0x4C, 0x8B, 0x48, 0x38]); // mov r9, [rax+0x38]
            let next_st = stub_rva + b.len() as u32 + 7;
            b.extend_from_slice(&[0x4C, 0x89, 0x0D]);
            b.extend_from_slice(&disp32(next_st, RVA_CG_STATIC_1_VB)?);
        }
        4 => {
            b.extend_from_slice(&[0x4C, 0x8B, 0x59, 0x38]); // mov r11, [rcx+0x38]
            let next_st = stub_rva + b.len() as u32 + 7;
            b.extend_from_slice(&[0x4C, 0x89, 0x1D]);
            b.extend_from_slice(&disp32(next_st, RVA_CG_STATIC_0_VB)?);
        }
        5 => {
            b.extend_from_slice(&[0x4C, 0x8B, 0x59, 0x38]); // mov r11, [rcx+0x38]
            let next_st = stub_rva + b.len() as u32 + 7;
            b.extend_from_slice(&[0x4C, 0x89, 0x1D]);
            b.extend_from_slice(&disp32(next_st, RVA_CG_STATIC_1_VB)?);
        }
        6 => {
            b.extend_from_slice(&[0x4D, 0x8B, 0x40, 0x38]); // mov r8, [r8+0x38]
            b.extend_from_slice(&[0x41, 0xC1, 0xEA, 0x0A]); // shr r10d, 0xa
            b.extend_from_slice(&[0x4C, 0x89, 0x41, 0x08]); // mov [rcx+8], r8
        }
        7 => {
            b.extend_from_slice(&[0x49, 0x8D, 0x74, 0x10, 0x08]); // lea rsi, [r8+rdx+8]
            b.extend_from_slice(&[0x4D, 0x8B, 0x5B, 0x38]); // mov r11, [r11+0x38]
            b.extend_from_slice(&[0x4D, 0x89, 0x5C, 0x10, 0x10]); // mov [r8+rdx+0x10], r11
        }
        8 => {
            b.extend_from_slice(&[0x4D, 0x8B, 0x52, 0x38]); // mov r10, [r10+0x38]
            b.extend_from_slice(&[0x4E, 0x89, 0x54, 0x39, 0x10]); // mov [rcx+r15+0x10], r10
        }
        9 => {
            b.extend_from_slice(&[0x48, 0x8B, 0x49, 0x38]); // mov rcx, [rcx+0x38]
            b.extend_from_slice(&[0x44, 0x8B, 0x42, 0x08]); // mov r8d, [rdx+8]
        }
        10 => {
            b.extend_from_slice(&[0xC5, 0xFC, 0x10, 0x07]); // vmovups ymm0, [rdi]
            b.extend_from_slice(&[0xC5, 0xFC, 0x10, 0x4F, 0x10]); // vmovups ymm1, [rdi+0x10]
        }
        11 => {
            b.extend_from_slice(&[0xC5, 0xFE, 0x7F, 0x84, 0x24, 0xC8, 0x01, 0x00, 0x00]); // vmovdqu [rsp+0x1c8], ymm0
        }
        _ => unreachable!(),
    }
    // jmp resume_rva
    let next_jmp = stub_rva + b.len() as u32 + 5;
    b.push(0xE9);
    b.extend_from_slice(&disp32(next_jmp, resume_rva)?);
    Ok(b)
}

/// `.gta6pc` `call`-target stub replacing `call 0x0503ca90` at:
/// - `site == 1` (`0x016f16a3`): forwards `(rcx, edx, r8, r9d, [caller_rsp+0x20], rax=vb_buf)` to
///   `gta6_native_bvh_record_set_vb_buf`.
/// - `site == 2` (`0x0503c4f3`): forwards `(rcx, edx, r8, r9d, [caller_rsp+0x20], rdi-0x24=cg)` to
///   `gta6_native_bvh_record_set_vb_from_cg`.
pub fn emit_set_bvh_record_vb_stub(
    stub_rva: u32,
    iat_slot_rva: u32,
    site: u8,
) -> Result<Vec<u8>> {
    let mut b = Vec::with_capacity(48);
    // Entry: rsp % 16 == 8 (return addr pushed by `call stub`); caller's `[rsp+0x20]` is at `[rsp+0x28]`.
    // sub rsp, 0x38  (rsp % 16 == 0; caller's vtx_cnt now at `[rsp+0x60]`)
    b.extend_from_slice(&[0x48, 0x83, 0xEC, 0x38]);
    // mov r10d, dword ptr [rsp + 0x60]; mov dword ptr [rsp + 0x20], r10d
    b.extend_from_slice(&[0x44, 0x8B, 0x54, 0x24, 0x60]);
    b.extend_from_slice(&[0x44, 0x89, 0x54, 0x24, 0x20]);
    match site {
        1 => {
            // mov qword ptr [rsp + 0x28], rax  (vb_buf = g_SkinningVB)
            b.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x28]);
        }
        2 => {
            // lea rax, [rdi - 0x24]; mov qword ptr [rsp + 0x28], rax  (cg = &0x0840dcd8[esi])
            b.extend_from_slice(&[0x48, 0x8D, 0x47, 0xDC]);
            b.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x28]);
        }
        _ => bail!("unknown OI-017 PcSetBvhRecordVb site {site}"),
    }
    b.extend_from_slice(&[0xC5, 0xF8, 0x77]); // vzeroupper
    let next_call = stub_rva + b.len() as u32 + 6;
    b.extend_from_slice(&[0xFF, 0x15]);
    b.extend_from_slice(&disp32(next_call, iat_slot_rva)?);
    // add rsp, 0x38; ret
    b.extend_from_slice(&[0x48, 0x83, 0xC4, 0x38, 0xC3]);
    Ok(b)
}

/// `.gta6pc` stub replacing `0x04ee14ab` (`mov [r8], rax; mov [r9], rax; call 0x75220`, 11B):
/// for static BLASes (`r13b == 0`), queries `gta6_native_rtas_static_lru_lookup(rsi, r14, [rsp+0x24], &[rsp+0xd0])`.
/// On HIT (`al != 0`), jumps straight to epilogue `0x04ee1482`; on MISS (or dynamic `r13b != 0`),
/// restores registers, executes the original `mov [r8], 0; mov [r9], 0; call 0x75220`, and resumes `0x04ee14b6`.
pub fn emit_static_blas_lru_lookup_stub(stub_rva: u32, iat_slot_rva: u32) -> Result<Vec<u8>> {
    let mut b = Vec::with_capacity(96);
    // test r13b, r13b; jne .miss (patched below)
    b.extend_from_slice(&[0x45, 0x84, 0xED, 0x75, 0x00]);
    let jne_disp_idx = b.len() - 1;

    // Preserve volatile registers live across `0x04ee14ab`: rdx (flags_cnt), r8 (&out_res), r9 (&out_scr).
    // Entry `rsp % 16 == 0`; 3 pushes (24B) + `sub rsp, 0x28` (40B) = 0x40 -> `rsp % 16 == 0`.
    b.extend_from_slice(&[0x52, 0x41, 0x50, 0x41, 0x51, 0x48, 0x83, 0xEC, 0x28]);
    // mov rcx, rsi
    b.extend_from_slice(&[0x48, 0x89, 0xF1]);
    // mov rdx, r14
    b.extend_from_slice(&[0x4C, 0x89, 0xF2]);
    // mov r8d, dword ptr [rsp + 0x64]  ([orig_rsp + 0x24] = num_geoms)
    b.extend_from_slice(&[0x44, 0x8B, 0x44, 0x24, 0x64]);
    // lea r9, [rsp + 0x110]            (&[orig_rsp + 0xd0] = arg5/arg6)
    b.extend_from_slice(&[0x4C, 0x8D, 0x8C, 0x24, 0x10, 0x01, 0x00, 0x00]);
    // vzeroupper
    b.extend_from_slice(&[0xC5, 0xF8, 0x77]);
    // call qword ptr [rip + iat_slot_rva]
    let next_call_lru = stub_rva + b.len() as u32 + 6;
    b.extend_from_slice(&[0xFF, 0x15]);
    b.extend_from_slice(&disp32(next_call_lru, iat_slot_rva)?);
    // add rsp, 0x28; pop r9; pop r8; pop rdx
    b.extend_from_slice(&[0x48, 0x83, 0xC4, 0x28, 0x41, 0x59, 0x41, 0x58, 0x5A]);
    // test al, al; jne 0x04ee1482 (epilogue)
    b.extend_from_slice(&[0x84, 0xC0, 0x0F, 0x85]);
    let next_jne_hit = stub_rva + b.len() as u32 + 4;
    b.extend_from_slice(&disp32(next_jne_hit, 0x04ee_1482)?);

    // .miss:
    let miss_off = b.len();
    let rel8 = miss_off - (jne_disp_idx + 1);
    anyhow::ensure!(rel8 <= 127, "static_blas_lru_lookup jne rel8 overflow: {rel8}");
    b[jne_disp_idx] = rel8 as u8;

    // xor eax, eax; mov rcx, r14; mov [r8], rax; mov [r9], rax
    b.extend_from_slice(&[0x31, 0xC0, 0x4C, 0x89, 0xF1, 0x49, 0x89, 0x00, 0x49, 0x89, 0x01]);
    // call 0x00075220 (GetPrebuildInfo)
    let next_call_pre = stub_rva + b.len() as u32 + 5;
    b.push(0xE8);
    b.extend_from_slice(&disp32(next_call_pre, 0x0007_5220)?);
    // jmp 0x04ee14b6
    let next_jmp_res = stub_rva + b.len() as u32 + 5;
    b.push(0xE9);
    b.extend_from_slice(&disp32(next_jmp_res, 0x04ee_14b6)?);
    Ok(b)
}
