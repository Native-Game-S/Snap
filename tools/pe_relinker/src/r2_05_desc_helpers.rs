//! Pure x64 build-time descriptor creation helpers emitted into `.gta6pc` (R2-05 demolition).
//!
//! Eliminates runtime CBV->RAW and Structured->RAW translation and DLL forwarding on all
//! transient `BIG0` view creation sites (`cbv_inline1..4`, `big0_lazy_srv_gfx/comp`,
//! `big0_srv_gfx/comp`, `big0_uav_gfx/comp`) plus persistent buffer SRV/UAV creation sites
//! (`0x04ec5bb0`, `0x006eb900`, `0x05c4d730`) and startup NULL CBV (`0x0247924f`).
//!
//! Every emitted helper constructs the final PC `D3D12_SHADER_RESOURCE_VIEW_DESC` /
//! `D3D12_UNORDERED_ACCESS_VIEW_DESC` directly at the creation site and invokes native
//! `ID3D12Device::CreateShaderResourceView` (`[dev + 0x90]`) /
//! `ID3D12Device::CreateUnorderedAccessView` (`[dev + 0x98]`) straight on the real PC device.

use anyhow::{Result, bail};

// Original EXE globals (real PC objects stored at boot by native backend):
pub const RVA_D3D12_DEVICE: u32 = 0x075d_f048; // ID3D12Device*
pub const RVA_BIG0_RES: u32 = 0x075d_f108; // BIG0 primary ID3D12Resource*
pub const RVA_BIG0_VBASE: u32 = 0x075d_f140; // BIG0 CPU mapped base
pub const RVA_P380_REMAP_BASE: u32 = 0x09e1_dac0; // Xbox p380 virtual range start (0 on PC)
pub const RVA_P380_REMAP_SIZE: u32 = 0x09e1_dac8;
pub const RVA_P380_REMAP_PHYS: u32 = 0x09e1_dad0;
pub const RVA_DXGI_FMT_BPP_FN: u32 = 0x04d9_f3c0; // uint bits_per_pixel(u32 dxgi_fmt)
pub const RVA_CREATE_SRV_RAGE: u32 = 0x0016_4ee0; // CreateSRV(res, desc, dest) for POOL0

// Offsets inside the 64-byte RW `.gta6pc` `g_pc_big0_meta` struct (populated once in `big0_init`):
//   +0x00: gpu_res_mod4_raw: u64
//   +0x08: gpu_res_mod8_raw: u64
//   +0x10: gpu_total_sz: u64
//   +0x18: prof_active: u64 (0 when clean, 1 during profile::LITE_WINDOW)
//   +0x20: exe_big0_cbv_cnt: u64
//   +0x28: exe_big0_srv_cnt: u64
//   +0x30: exe_big0_uav_cnt: u64
//   +0x38: audit_cb: u64 (0 when OFF; optional GTA6_DIAG_DESC_AUDIT=1 callback)
pub const BIG0_META_MOD4_OFF: u32 = 0x00;
pub const BIG0_META_MOD8_OFF: u32 = 0x08;
pub const BIG0_META_TOTAL_SZ_OFF: u32 = 0x10;
pub const BIG0_META_PROF_ACTIVE_OFF: u32 = 0x18;
#[allow(dead_code)]
pub const BIG0_META_CBV_CNT_OFF: u32 = 0x20;
pub const BIG0_META_SRV_CNT_OFF: u32 = 0x28;
pub const BIG0_META_UAV_CNT_OFF: u32 = 0x30;
pub const BIG0_META_AUDIT_CB_OFF: u32 = 0x38;

/// Minimal label-aware x64 code emitter anchored at a fixed base RVA inside `.gta6pc`.
struct Asm {
    base_rva: u32,
    buf: Vec<u8>,
    labels: Vec<Option<usize>>,
    rel32_fixups: Vec<(usize, usize)>, // (disp32_off_in_buf, label_id)
}

impl Asm {
    fn new(base_rva: u32) -> Self {
        Self {
            base_rva,
            buf: Vec::with_capacity(512),
            labels: Vec::new(),
            rel32_fixups: Vec::new(),
        }
    }

    fn cur_rva(&self) -> u32 {
        self.base_rva + self.buf.len() as u32
    }

    fn new_label(&mut self) -> usize {
        let id = self.labels.len();
        self.labels.push(None);
        id
    }

    fn bind(&mut self, label: usize) {
        assert!(self.labels[label].is_none(), "label {label} already bound");
        self.labels[label] = Some(self.buf.len());
    }

    fn emit(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// Emits `prefix` followed by a 32-bit RIP-relative displacement targeting `target_rva`.
    /// `extra_imm` is the number of immediate bytes that follow the disp32 (e.g. 1 for `cmp [rip+d], imm8`).
    fn emit_rip_rva(&mut self, prefix: &[u8], target_rva: u32, extra_imm: u32) -> Result<()> {
        self.buf.extend_from_slice(prefix);
        let next_rva = self.cur_rva() + 4 + extra_imm;
        let disp = i32::try_from(i64::from(target_rva) - i64::from(next_rva))?;
        self.buf.extend_from_slice(&disp.to_le_bytes());
        Ok(())
    }

    fn jmp(&mut self, label: usize) {
        self.buf.push(0xE9);
        let off = self.buf.len();
        self.buf.extend_from_slice(&0i32.to_le_bytes());
        self.rel32_fixups.push((off, label));
    }

    fn jcc(&mut self, cc2: u8, label: usize) {
        self.buf.extend_from_slice(&[0x0F, cc2]);
        let off = self.buf.len();
        self.buf.extend_from_slice(&0i32.to_le_bytes());
        self.rel32_fixups.push((off, label));
    }

    fn call_rva(&mut self, target_rva: u32) -> Result<()> {
        self.emit_rip_rva(&[0xE8], target_rva, 0)
    }

    fn finish(mut self) -> Result<Vec<u8>> {
        for (off, lbl) in self.rel32_fixups {
            let Some(target) = self.labels[lbl] else {
                bail!("unbound asm label {lbl}");
            };
            let rel = i32::try_from(target as i64 - (off as i64 + 4))?;
            self.buf[off..off + 4].copy_from_slice(&rel.to_le_bytes());
        }
        Ok(self.buf)
    }
}

/// Emits `pc_create_big0_raw_srv(rcx=byte_off, edx=size_bytes, r8=dest_cpu_handle, r9d=site_id)`
/// directly into `.gta6pc` starting at `base_rva`.
/// (`site_id`: 0..=3 = `cbv_inline1..4`, 4..=5 = `big0_lazy_srv_gfx/comp`).
///
/// Normalizes `(aligned_off, num_dw)` against `BIG0` bounds and tail-dispatches to
/// `gta6_native_big0_raw_srv` (lazy `CTX_SLOTS` registration + lock-free `Big0RawPool`).
/// Preserves all callee-saved registers (`rbx, rbp, rdi, rsi, r12..r15`).
pub fn emit_pc_create_big0_raw_srv(
    base_rva: u32,
    big0_meta_rva: u32,
    big0_raw_srv_iat_rva: u32,
) -> Result<Vec<u8>> {
    let mut a = Asm::new(base_rva);
    let l_no_audit = a.new_label();
    let l_off_ok = a.new_label();
    let l_nz = a.new_label();
    let l_len_ok = a.new_label();

    // sub rsp, 0x48  (rsp aligned 0 mod 16; [rsp+0x00..0x20] shadow; [rsp+0x20..0x40] audit spill)
    a.emit(&[0x48, 0x83, 0xEC, 0x48]);

    // Optional default-OFF descriptor audit callback (`[g_pc_big0_meta + 0x38]`)
    a.emit_rip_rva(&[0x48, 0x8B, 0x05], big0_meta_rva + BIG0_META_AUDIT_CB_OFF, 0)?; // mov rax, [rip + audit_cb]
    a.emit(&[0x48, 0x85, 0xC0]); // test rax, rax
    a.jcc(0x84, l_no_audit); // je l_no_audit
    a.emit(&[0x48, 0x89, 0x4C, 0x24, 0x20]); // mov [rsp+0x20], rcx
    a.emit(&[0x48, 0x89, 0x54, 0x24, 0x28]); // mov [rsp+0x28], rdx
    a.emit(&[0x4C, 0x89, 0x44, 0x24, 0x30]); // mov [rsp+0x30], r8
    a.emit(&[0x4C, 0x89, 0x4C, 0x24, 0x38]); // mov [rsp+0x38], r9
    a.emit(&[0x48, 0x89, 0xCA]); // mov rdx, rcx (byte_off)
    a.emit(&[0x4C, 0x89, 0xC1]); // mov rcx, r8 (dest)
    a.emit(&[0x44, 0x8B, 0x44, 0x24, 0x28]); // mov r8d, [rsp+0x28] (size_bytes)
    a.emit(&[0x41, 0x81, 0xC9, 0x00, 0x27, 0x00, 0x00]); // or r9d, 0x2700 (site_id | (0x27 << 8))
    a.emit(&[0xFF, 0xD0]); // call rax
    a.emit(&[0x48, 0x8B, 0x4C, 0x24, 0x20]); // mov rcx, [rsp+0x20]
    a.emit(&[0x48, 0x8B, 0x54, 0x24, 0x28]); // mov rdx, [rsp+0x28]
    a.emit(&[0x4C, 0x8B, 0x44, 0x24, 0x30]); // mov r8, [rsp+0x30]
    a.emit(&[0x4C, 0x8B, 0x4C, 0x24, 0x38]); // mov r9, [rsp+0x38]
    a.bind(l_no_audit);

    // Keep r8 = dest_cpu_handle, r9d = site_id intact; rax = zero-extended size_bytes
    a.emit(&[0x89, 0xD0]); // mov eax, edx
    // r10 = total_sz
    a.emit_rip_rva(
        &[0x4C, 0x8B, 0x15],
        big0_meta_rva + BIG0_META_TOTAL_SZ_OFF,
        0,
    )?;
    // byte_off &= !15; clamp < total_sz
    a.emit(&[0x48, 0x83, 0xE1, 0xF0]); // and rcx, -16
    a.emit(&[0x4C, 0x39, 0xD1]); // cmp rcx, r10
    a.jcc(0x82, l_off_ok); // jb l_off_ok
    a.emit(&[0x4C, 0x89, 0xD1, 0x48, 0x83, 0xE9, 0x10, 0x48, 0x83, 0xE1, 0xF0]); // mov rcx, r10; sub rcx, 16; and rcx, -16
    a.bind(l_off_ok);

    // r10 = (total_sz - aligned_off) >> 2 (max_dwords)
    a.emit(&[0x49, 0x29, 0xCA, 0x49, 0xC1, 0xEA, 0x02]); // sub r10, rcx; shr r10, 2
    // rax = ((size_bytes + 3) >> 2).clamp(1, max_dwords)
    a.emit(&[0x48, 0x83, 0xC0, 0x03, 0x48, 0xC1, 0xE8, 0x02]); // add rax, 3; shr rax, 2
    a.emit(&[0x48, 0x85, 0xC0]); // test rax, rax
    a.jcc(0x85, l_nz); // jnz l_nz
    a.emit(&[0xB8, 0x01, 0x00, 0x00, 0x00]); // mov eax, 1
    a.bind(l_nz);
    a.emit(&[0x4C, 0x39, 0xD0]); // cmp rax, r10
    a.jcc(0x86, l_len_ok); // jbe l_len_ok
    a.emit(&[0x4C, 0x89, 0xD0]); // mov rax, r10
    a.bind(l_len_ok);
    a.emit(&[0x89, 0xC2]); // mov edx, eax (num_dw)

    // Call gta6_native_big0_raw_srv(rcx=aligned_off, edx=num_dw, r8=dest, r9d=site_id)
    a.emit_rip_rva(&[0xFF, 0x15], big0_raw_srv_iat_rva, 0)?;

    a.emit(&[0x48, 0x83, 0xC4, 0x48, 0xC3]); // add rsp, 0x48; ret
    a.finish()
}

/// Emits `pc_create_big0_srv(rcx=big0_cpu_ptr, rdx=byte_size, r8=stride, r9d=fmt_u8, r10=dest_cpu_handle)`
/// directly into `.gta6pc` starting at `base_rva`.
///
/// Dispatches 16B-aligned structured (`stride > 0`) and raw (`fmt == 0x27`) views directly into
/// `gta6_native_big0_raw_srv` (lazy `CTX_SLOTS` + `Big0RawPool`), while typed / unaligned views
/// invoke `ID3D12Device::CreateShaderResourceView` and clear `CTX_SLOTS[dest]`.
pub fn emit_pc_create_big0_srv(
    base_rva: u32,
    big0_meta_rva: u32,
    big0_raw_srv_iat_rva: u32,
    clear_ctx_slot_iat_rva: u32,
) -> Result<Vec<u8>> {
    let mut a = Asm::new(base_rva);
    let l_no_prof = a.new_label();
    let l_no_remap = a.new_label();
    let l_not_struct = a.new_label();
    let l_unaligned_struct = a.new_label();
    let l_raw_nz = a.new_label();
    let l_raw_ok = a.new_label();
    let l_typed = a.new_label();
    let l_bpp_ok = a.new_label();
    let l_elem_div = a.new_label();
    let l_not_12 = a.new_label();
    let l_rem4 = a.new_label();
    let l_rem8 = a.new_label();
    let l_mod_done = a.new_label();
    let l_en_nz = a.new_label();
    let l_en_ok = a.new_label();
    let l_do_create = a.new_label();

    // Save rbx, rsi, rdi; sub rsp, 0x60 -> 3*8 + 8 + 0x60 = 0x80 (16B aligned!)
    a.emit(&[0x53, 0x56, 0x57, 0x48, 0x83, 0xEC, 0x60]);

    a.emit(&[0x4C, 0x89, 0xD3]); // mov rbx, r10 (dest)
    a.emit(&[0x48, 0x89, 0xD6]); // mov rsi, rdx (byte_size)
    a.emit(&[0x41, 0x0F, 0xB6, 0xF9]); // movzx edi, r9b (fmt)

    // Remap Xbox p380 range if active (matches 0x04d9ddb9..0x04d9de9d)
    a.emit_rip_rva(&[0x48, 0x8B, 0x05], RVA_P380_REMAP_BASE, 0)?; // mov rax, [p380_base]
    a.emit(&[0x48, 0x39, 0xC8]); // cmp rax, rcx
    a.jcc(0x87, l_no_remap); // ja l_no_remap
    a.emit_rip_rva(&[0x4C, 0x8B, 0x1D], RVA_P380_REMAP_SIZE, 0)?; // mov r11, [p380_size]
    a.emit(&[0x49, 0x01, 0xC3, 0x49, 0x39, 0xCB]); // add r11, rax; cmp r11, rcx
    a.jcc(0x86, l_no_remap); // jbe l_no_remap
    a.emit(&[0x48, 0x29, 0xC1]); // sub rcx, rax
    a.emit_rip_rva(&[0x48, 0x03, 0x0D], RVA_P380_REMAP_PHYS, 0)?; // add rcx, [p380_phys]
    a.bind(l_no_remap);

    // rcx = byte_off = big0_cpu_ptr - [0x075df140]
    a.emit_rip_rva(&[0x48, 0x2B, 0x0D], RVA_BIG0_VBASE, 0)?;

    // Optional default-OFF descriptor audit callback (`[g_pc_big0_meta + 0x38]`)
    let l_srv_no_audit = a.new_label();
    a.emit_rip_rva(&[0x48, 0x8B, 0x05], big0_meta_rva + BIG0_META_AUDIT_CB_OFF, 0)?;
    a.emit(&[0x48, 0x85, 0xC0]);
    a.jcc(0x84, l_srv_no_audit);
    a.emit(&[0x48, 0x89, 0x4C, 0x24, 0x48]); // mov [rsp+0x48], rcx (byte_off)
    a.emit(&[0x4C, 0x89, 0x44, 0x24, 0x50]); // mov [rsp+0x50], r8 (stride)
    a.emit(&[0x44, 0x89, 0xCA]); // mov edx, r9d
    a.emit(&[0xC1, 0xEA, 0x08]); // shr edx, 8 (site_id = 6 or 7)
    a.emit(&[0x41, 0x89, 0xFA]); // mov r10d, edi (fmt)
    a.emit(&[0x41, 0xC1, 0xE2, 0x08]); // shl r10d, 8
    a.emit(&[0x44, 0x09, 0xD2]); // or edx, r10d
    a.emit(&[0x4D, 0x89, 0xC1]); // mov r9, r8 (stride)
    a.emit(&[0x49, 0xC1, 0xE1, 0x10]); // shl r9, 16
    a.emit(&[0x49, 0x09, 0xD1]); // or r9, rdx
    a.emit(&[0x48, 0x89, 0xCA]); // mov rdx, rcx (byte_off)
    a.emit(&[0x48, 0x89, 0xD9]); // mov rcx, rbx (dest)
    a.emit(&[0x49, 0x89, 0xF0]); // mov r8, rsi (byte_size)
    a.emit(&[0xFF, 0xD0]); // call rax
    a.emit(&[0x48, 0x8B, 0x4C, 0x24, 0x48]); // mov rcx, [rsp+0x48]
    a.emit(&[0x4C, 0x8B, 0x44, 0x24, 0x50]); // mov r8, [rsp+0x50]
    a.bind(l_srv_no_audit);

    // r10 = total_sz, r11 = primary BIG0 ID3D12Resource*
    a.emit_rip_rva(
        &[0x4C, 0x8B, 0x15],
        big0_meta_rva + BIG0_META_TOTAL_SZ_OFF,
        0,
    )?;
    a.emit_rip_rva(&[0x4C, 0x8B, 0x1D], RVA_BIG0_RES, 0)?;
    let l_srv_off_ok = a.new_label();
    a.emit(&[0x4C, 0x39, 0xD1]); // cmp rcx, r10
    a.jcc(0x82, l_srv_off_ok); // jb l_srv_off_ok
    a.emit(&[0x4C, 0x89, 0xD1, 0x48, 0x83, 0xE9, 0x10, 0x48, 0x83, 0xE1, 0xF0]); // mov rcx, r10; sub rcx, 16; and rcx, -16
    a.bind(l_srv_off_ok);

    // Check stride != 0 (StructuredBuffer)
    a.emit(&[0x4D, 0x85, 0xC0]); // test r8, r8
    a.jcc(0x84, l_not_struct); // jz l_not_struct
    a.emit(&[0xF6, 0xC1, 0x0F]); // test cl, 0x0f
    a.jcc(0x85, l_unaligned_struct); // jnz l_unaligned_struct

    // Fast path: 16B-aligned Structured OR RAW (fmt == 0x27) -> lazy Big0RawPool!
    let l_raw_path = a.new_label();
    a.bind(l_raw_path);
    a.emit(&[0x48, 0x83, 0xE1, 0xF0]); // and rcx, -16 (aligned_off)
    a.emit(&[0x4C, 0x89, 0xD0, 0x48, 0x29, 0xC8, 0x48, 0xC1, 0xE8, 0x02]); // mov rax, r10; sub rax, rcx; shr rax, 2 (max_dw)
    a.emit(&[0x48, 0x8D, 0x56, 0x03, 0x48, 0xC1, 0xEA, 0x02]); // lea rdx, [rsi+3]; shr rdx, 2 (req_dw)
    a.emit(&[0x48, 0x85, 0xD2]); // test rdx, rdx
    a.jcc(0x85, l_raw_nz);
    a.emit(&[0xBA, 0x01, 0x00, 0x00, 0x00]); // mov edx, 1
    a.bind(l_raw_nz);
    a.emit(&[0x48, 0x39, 0xC2]); // cmp rdx, rax
    a.jcc(0x86, l_raw_ok); // jbe l_raw_ok
    a.emit(&[0x48, 0x89, 0xC2]); // mov rdx, rax
    a.bind(l_raw_ok);
    // Call gta6_native_big0_raw_srv(rcx=aligned_off, edx=num_dw, r8=rbx(dest), r9d=6)
    a.emit(&[0x49, 0x89, 0xD8]); // mov r8, rbx
    a.emit(&[0x41, 0xB9, 0x06, 0x00, 0x00, 0x00]); // mov r9d, 6
    a.emit_rip_rva(&[0xFF, 0x15], big0_raw_srv_iat_rva, 0)?;
    a.emit(&[0x48, 0x83, 0xC4, 0x60, 0x5F, 0x5E, 0x5B, 0xC3]); // add rsp, 0x60; pop rdi; pop rsi; pop rbx; ret

    // stride == 0 -> RAW if fmt == 0x27, else typed buffer
    a.bind(l_not_struct);
    a.emit(&[0x83, 0xFF, 0x27]); // cmp edi, 0x27
    a.jcc(0x84, l_raw_path); // je l_raw_path

    // Typed buffer: query bits_per_pixel via 0x04d9f3c0(fmt)
    a.bind(l_typed);
    a.emit(&[0x48, 0x89, 0x4C, 0x24, 0x48]); // mov [rsp+0x48], rcx
    a.emit(&[0x4C, 0x89, 0x54, 0x24, 0x50]); // mov [rsp+0x50], r10
    a.emit(&[0x4C, 0x89, 0x5C, 0x24, 0x58]); // mov [rsp+0x58], r11
    a.emit(&[0x89, 0xF9]); // mov ecx, edi
    a.call_rva(RVA_DXGI_FMT_BPP_FN)?;
    a.emit(&[0xC1, 0xE8, 0x03, 0x85, 0xC0]); // shr eax, 3; test eax, eax
    a.jcc(0x85, l_bpp_ok);
    a.emit(&[0xB8, 0x01, 0x00, 0x00, 0x00]); // mov eax, 1
    a.bind(l_bpp_ok);
    a.emit(&[0x41, 0x89, 0xC0]); // mov r8d, eax (r8 = elem_bytes)
    a.emit(&[0x48, 0x8B, 0x4C, 0x24, 0x48]); // mov rcx, [rsp+0x48]
    a.emit(&[0x4C, 0x8B, 0x54, 0x24, 0x50]); // mov r10, [rsp+0x50]
    a.emit(&[0x4C, 0x8B, 0x5C, 0x24, 0x58]); // mov r11, [rsp+0x58]
    a.emit(&[0x89, 0x7C, 0x24, 0x20]); // Format = edi
    a.emit(&[0xC7, 0x44, 0x24, 0x3C, 0x00, 0x00, 0x00, 0x00]); // Stride = 0
    a.emit(&[0xC7, 0x44, 0x24, 0x40, 0x00, 0x00, 0x00, 0x00]); // Flags = 0
    a.jmp(l_elem_div);

    // Unaligned structured fallback (stride > 0 && byte_off % 16 != 0)
    a.bind(l_unaligned_struct);
    a.emit(&[0xC7, 0x44, 0x24, 0x20, 0x00, 0x00, 0x00, 0x00]); // Format = 0
    a.emit(&[0x44, 0x89, 0x44, 0x24, 0x3C]); // Stride = r8d
    a.emit(&[0xC7, 0x44, 0x24, 0x40, 0x00, 0x00, 0x00, 0x00]); // Flags = 0

    // Common element-stride path (r8 = elem_bytes/stride, rcx = byte_off, r10 = total_sz, r11 = res)
    a.bind(l_elem_div);
    // Common SRV header for typed / unaligned-structured path
    a.emit(&[0xC7, 0x44, 0x24, 0x24, 0x01, 0x00, 0x00, 0x00]); // ViewDimension = 1
    a.emit(&[0xC7, 0x44, 0x24, 0x28, 0x88, 0x16, 0x00, 0x00]); // Mapping = 0x1688
    a.emit(&[0xC7, 0x44, 0x24, 0x2C, 0x00, 0x00, 0x00, 0x00]); // pad = 0
    a.emit(&[0xC7, 0x44, 0x24, 0x44, 0x00, 0x00, 0x00, 0x00]); // pad = 0
    a.emit(&[0x49, 0x83, 0xF8, 0x0C]); // cmp r8, 12
    a.jcc(0x85, l_not_12);
    // byte_off % 12 -> check 4 (mod4 +131072) or 8 (mod8 +65536)
    a.emit(&[0x48, 0x89, 0xC8, 0x31, 0xD2, 0x49, 0xF7, 0xF0]); // mov rax, rcx; xor edx, edx; div r8
    a.emit(&[0x83, 0xFA, 0x04]); // cmp edx, 4
    a.jcc(0x84, l_rem4);
    a.emit(&[0x83, 0xFA, 0x08]); // cmp edx, 8
    a.jcc(0x84, l_rem8);
    a.jmp(l_mod_done);

    a.bind(l_rem4);
    a.emit_rip_rva(&[0x48, 0x8B, 0x05], big0_meta_rva + BIG0_META_MOD4_OFF, 0)?; // mov rax, [mod4]
    a.emit(&[0x48, 0x85, 0xC0]);
    a.jcc(0x84, l_mod_done);
    a.emit(&[0x49, 0x89, 0xC3]); // mov r11, rax
    a.emit(&[0x48, 0x81, 0xC1, 0x00, 0x00, 0x02, 0x00]); // add rcx, 0x20000
    a.emit(&[0x49, 0x81, 0xC2, 0x00, 0x00, 0x02, 0x00]); // add r10, 0x20000
    a.jmp(l_mod_done);

    a.bind(l_rem8);
    a.emit_rip_rva(&[0x48, 0x8B, 0x05], big0_meta_rva + BIG0_META_MOD8_OFF, 0)?; // mov rax, [mod8]
    a.emit(&[0x48, 0x85, 0xC0]);
    a.jcc(0x84, l_mod_done);
    a.emit(&[0x49, 0x89, 0xC3]); // mov r11, rax
    a.emit(&[0x48, 0x81, 0xC1, 0x00, 0x00, 0x01, 0x00]); // add rcx, 0x10000
    a.emit(&[0x49, 0x81, 0xC2, 0x00, 0x00, 0x01, 0x00]); // add r10, 0x10000

    a.bind(l_mod_done);
    a.bind(l_not_12);
    // FirstElement = byte_off / elem_bytes
    a.emit(&[0x48, 0x89, 0xC8, 0x31, 0xD2, 0x49, 0xF7, 0xF0]); // mov rax, rcx; xor edx, edx; div r8
    a.emit(&[0x48, 0x89, 0x44, 0x24, 0x30]); // mov [rsp+0x30], rax
    // max_elems = (total_sz - byte_off) / elem_bytes (in r9)
    a.emit(&[0x4C, 0x89, 0xD0, 0x48, 0x29, 0xC8, 0x31, 0xD2, 0x49, 0xF7, 0xF0, 0x49, 0x89, 0xC1]); // mov rax, r10; sub rax, rcx; xor edx,edx; div r8; mov r9, rax
    // req_elems = (byte_size / elem_bytes).clamp(1, max_elems)
    a.emit(&[0x48, 0x89, 0xF0, 0x31, 0xD2, 0x49, 0xF7, 0xF0]); // mov rax, rsi; xor edx, edx; div r8
    a.emit(&[0x48, 0x85, 0xC0]);
    a.jcc(0x85, l_en_nz);
    a.emit(&[0xB8, 0x01, 0x00, 0x00, 0x00]);
    a.bind(l_en_nz);
    a.emit(&[0x4C, 0x39, 0xC8]); // cmp rax, r9
    a.jcc(0x86, l_en_ok);
    a.emit(&[0x4C, 0x89, 0xC8]); // mov rax, r9
    a.bind(l_en_ok);
    a.emit(&[0x89, 0x44, 0x24, 0x38]); // mov [rsp+0x38], eax

    // Call ID3D12Device::CreateShaderResourceView([0x075df048], r11, &[rsp+0x20], rbx)
    // and clear CTX_SLOTS[rbx] so snapshot reads this non-RAW descriptor directly.
    a.bind(l_do_create);
    a.emit_rip_rva(
        &[0x48, 0x83, 0x3D],
        big0_meta_rva + BIG0_META_PROF_ACTIVE_OFF,
        1,
    )?;
    a.emit(&[0x00]);
    a.jcc(0x84, l_no_prof);
    a.emit_rip_rva(
        &[0xF0, 0x48, 0xFF, 0x05],
        big0_meta_rva + BIG0_META_SRV_CNT_OFF,
        0,
    )?;
    a.bind(l_no_prof);
    a.emit_rip_rva(&[0x48, 0x8B, 0x0D], RVA_D3D12_DEVICE, 0)?; // mov rcx, [dev]
    a.emit(&[0x4C, 0x89, 0xDA]); // mov rdx, r11
    a.emit(&[0x4C, 0x8D, 0x44, 0x24, 0x20]); // lea r8, [rsp+0x20]
    a.emit(&[0x49, 0x89, 0xD9]); // mov r9, rbx
    a.emit(&[0x48, 0x8B, 0x01, 0xFF, 0x90, 0x90, 0x00, 0x00, 0x00]); // mov rax, [rcx]; call [rax+0x90]
    a.emit(&[0x48, 0x89, 0xD9]); // mov rcx, rbx (dest)
    a.emit_rip_rva(&[0xFF, 0x15], clear_ctx_slot_iat_rva, 0)?;

    a.emit(&[0x48, 0x83, 0xC4, 0x60, 0x5F, 0x5E, 0x5B, 0xC3]); // add rsp, 0x60; pop rdi; pop rsi; pop rbx; ret
    a.finish()
}

/// Emits `pc_create_big0_uav(rcx=byte_off, rdx=byte_size, r8=&uav_desc, r9=dest_cpu_handle)`
/// directly into `.gta6pc` starting at `base_rva`.
///
/// Rewrites 16B-aligned structured UAVs directly to `RAW` (`R32_TYPELESS`, `UAV_FLAG_RAW`),
/// adjusts `FirstElement`/`NumElements` for BIG0 offset (including 12B `mod4`/`mod8` aliases),
/// invokes `ID3D12Device::CreateUnorderedAccessView` (`[dev + 0x98]`), and clears `CTX_SLOTS[dest]`.
pub fn emit_pc_create_big0_uav(
    base_rva: u32,
    big0_meta_rva: u32,
    clear_ctx_slot_iat_rva: u32,
) -> Result<Vec<u8>> {
    let mut a = Asm::new(base_rva);
    let l_no_prof = a.new_label();
    let l_not_struct = a.new_label();
    let l_unaligned_struct = a.new_label();
    let l_raw_path = a.new_label();
    let l_raw_nz = a.new_label();
    let l_raw_ok = a.new_label();
    let l_typed = a.new_label();
    let l_bpp_ok = a.new_label();
    let l_elem_div = a.new_label();
    let l_not_12 = a.new_label();
    let l_rem4 = a.new_label();
    let l_rem8 = a.new_label();
    let l_mod_done = a.new_label();
    let l_en_nz = a.new_label();
    let l_en_ok = a.new_label();
    let l_do_create = a.new_label();

    // Save rbx, rsi, rdi, r12 (4 pushes = 32B + 8B ret = 40B; sub rsp, 0x48 -> 16B aligned!)
    // [rsp+0x00..0x20]: shadow space
    // [rsp+0x20]: 5th arg for CreateUnorderedAccessView (DestDescriptor)
    // [rsp+0x28]: saved byte_off
    // [rsp+0x30]: saved total_sz
    // [rsp+0x38]: saved res_ptr
    a.emit(&[0x53, 0x56, 0x57, 0x41, 0x54, 0x48, 0x83, 0xEC, 0x48]);

    a.emit(&[0x4C, 0x89, 0xC3]); // mov rbx, r8 (&uav_desc)
    a.emit(&[0x48, 0x89, 0xD6]); // mov rsi, rdx (byte_size)
    a.emit(&[0x4D, 0x89, 0xCC]); // mov r12, r9 (dest_cpu_handle)

    // Optional lite-profile counter
    a.emit_rip_rva(
        &[0x48, 0x83, 0x3D],
        big0_meta_rva + BIG0_META_PROF_ACTIVE_OFF,
        1,
    )?;
    a.emit(&[0x00]);
    a.jcc(0x84, l_no_prof);
    a.emit_rip_rva(
        &[0xF0, 0x48, 0xFF, 0x05],
        big0_meta_rva + BIG0_META_UAV_CNT_OFF,
        0,
    )?;
    a.bind(l_no_prof);

    // Optional default-OFF descriptor audit callback (`[g_pc_big0_meta + 0x38]`)
    let l_uav_no_audit = a.new_label();
    a.emit_rip_rva(&[0x48, 0x8B, 0x05], big0_meta_rva + BIG0_META_AUDIT_CB_OFF, 0)?;
    a.emit(&[0x48, 0x85, 0xC0]);
    a.jcc(0x84, l_uav_no_audit);
    a.emit(&[0x48, 0x89, 0x4C, 0x24, 0x28]); // mov [rsp+0x28], rcx (byte_off)
    a.emit(&[0x44, 0x8B, 0x4B, 0x14]); // mov r9d, [rbx+0x14] (stride)
    a.emit(&[0x49, 0xC1, 0xE1, 0x10]); // shl r9, 16
    a.emit(&[0x0F, 0xB6, 0x13]); // movzx edx, byte ptr [rbx+0x00] (fmt)
    a.emit(&[0xC1, 0xE2, 0x08]); // shl edx, 8
    a.emit(&[0x49, 0x09, 0xD1]); // or r9, rdx
    a.emit(&[0x4D, 0x09, 0xD1]); // or r9, r10 (site_id = 8 or 9)
    a.emit(&[0x48, 0x89, 0xCA]); // mov rdx, rcx (byte_off)
    a.emit(&[0x4C, 0x89, 0xE1]); // mov rcx, r12 (dest)
    a.emit(&[0x49, 0x89, 0xF0]); // mov r8, rsi (byte_size)
    a.emit(&[0xFF, 0xD0]); // call rax
    a.emit(&[0x48, 0x8B, 0x4C, 0x24, 0x28]); // mov rcx, [rsp+0x28]
    a.bind(l_uav_no_audit);

    // Ensure CounterOffsetInBytes = 0
    a.emit(&[0x48, 0xC7, 0x43, 0x18, 0x00, 0x00, 0x00, 0x00]); // mov qword ptr [rbx+0x18], 0
    a.emit_rip_rva(
        &[0x4C, 0x8B, 0x15],
        big0_meta_rva + BIG0_META_TOTAL_SZ_OFF,
        0,
    )?; // r10 = total_sz
    a.emit_rip_rva(&[0x4C, 0x8B, 0x1D], RVA_BIG0_RES, 0)?; // r11 = primary BIG0 res
    let l_uav_off_ok = a.new_label();
    a.emit(&[0x4C, 0x39, 0xD1]); // cmp rcx, r10
    a.jcc(0x82, l_uav_off_ok);
    a.emit(&[0x4C, 0x89, 0xD1, 0x48, 0x83, 0xE9, 0x10, 0x48, 0x83, 0xE1, 0xF0]);
    a.bind(l_uav_off_ok);

    // r8d = StructureByteStride ([rbx + 0x14])
    a.emit(&[0x44, 0x8B, 0x43, 0x14]); // mov r8d, [rbx+0x14]
    a.emit(&[0x4D, 0x85, 0xC0]); // test r8, r8
    a.jcc(0x84, l_not_struct);
    a.emit(&[0xF6, 0xC1, 0x0F]); // test cl, 0x0f
    a.jcc(0x85, l_unaligned_struct);

    // 16B-aligned Structured OR RAW UAV -> direct PC RAW UAV!
    a.bind(l_raw_path);
    a.emit(&[0x48, 0x83, 0xE1, 0xF0]); // and rcx, -16
    a.emit(&[0xC7, 0x03, 0x27, 0x00, 0x00, 0x00]); // mov dword ptr [rbx+0x00], 0x27
    a.emit(&[0xC7, 0x43, 0x14, 0x00, 0x00, 0x00, 0x00]); // mov dword ptr [rbx+0x14], 0 (Stride)
    a.emit(&[0xC7, 0x43, 0x20, 0x01, 0x00, 0x00, 0x00]); // mov dword ptr [rbx+0x20], 1 (RAW)
    a.emit(&[0x4C, 0x89, 0xD0, 0x48, 0x29, 0xC8, 0x48, 0xC1, 0xE8, 0x02]); // max_dw = (total_sz - byte_off) >> 2
    a.emit(&[0x48, 0xC1, 0xE9, 0x02, 0x48, 0x89, 0x4B, 0x08]); // FirstElement = byte_off >> 2
    a.emit(&[0x48, 0x8D, 0x56, 0x03, 0x48, 0xC1, 0xEA, 0x02]); // req_dw = (byte_size + 3) >> 2
    a.emit(&[0x48, 0x85, 0xD2]);
    a.jcc(0x85, l_raw_nz);
    a.emit(&[0xBA, 0x01, 0x00, 0x00, 0x00]);
    a.bind(l_raw_nz);
    a.emit(&[0x48, 0x39, 0xC2]);
    a.jcc(0x86, l_raw_ok);
    a.emit(&[0x48, 0x89, 0xC2]);
    a.bind(l_raw_ok);
    a.emit(&[0x89, 0x53, 0x10]); // mov [rbx+0x10], edx (NumElements)
    a.jmp(l_do_create);

    a.bind(l_not_struct);
    // Check Flags & 1 (RAW)
    a.emit(&[0xF6, 0x43, 0x20, 0x01]); // test byte ptr [rbx+0x20], 1
    a.jcc(0x85, l_raw_path);

    // Typed UAV: query bits_per_pixel([rbx+0x00])
    a.bind(l_typed);
    a.emit(&[0x48, 0x89, 0x4C, 0x24, 0x28]);
    a.emit(&[0x4C, 0x89, 0x54, 0x24, 0x30]);
    a.emit(&[0x4C, 0x89, 0x5C, 0x24, 0x38]);
    a.emit(&[0x8B, 0x0B]); // mov ecx, [rbx+0x00] (Format)
    a.call_rva(RVA_DXGI_FMT_BPP_FN)?;
    a.emit(&[0xC1, 0xE8, 0x03, 0x85, 0xC0]);
    a.jcc(0x85, l_bpp_ok);
    a.emit(&[0xB8, 0x01, 0x00, 0x00, 0x00]);
    a.bind(l_bpp_ok);
    a.emit(&[0x41, 0x89, 0xC0]); // mov r8d, eax (elem_bytes)
    a.emit(&[0x48, 0x8B, 0x4C, 0x24, 0x28]);
    a.emit(&[0x4C, 0x8B, 0x54, 0x24, 0x30]);
    a.emit(&[0x4C, 0x8B, 0x5C, 0x24, 0x38]);
    a.jmp(l_elem_div);

    a.bind(l_unaligned_struct);
    a.bind(l_elem_div);
    a.emit(&[0x49, 0x83, 0xF8, 0x0C]); // cmp r8, 12
    a.jcc(0x85, l_not_12);
    a.emit(&[0x48, 0x89, 0xC8, 0x31, 0xD2, 0x49, 0xF7, 0xF0]);
    a.emit(&[0x83, 0xFA, 0x04]);
    a.jcc(0x84, l_rem4);
    a.emit(&[0x83, 0xFA, 0x08]);
    a.jcc(0x84, l_rem8);
    a.jmp(l_mod_done);

    a.bind(l_rem4);
    a.emit_rip_rva(&[0x48, 0x8B, 0x05], big0_meta_rva + BIG0_META_MOD4_OFF, 0)?;
    a.emit(&[0x48, 0x85, 0xC0]);
    a.jcc(0x84, l_mod_done);
    a.emit(&[0x49, 0x89, 0xC3]);
    a.emit(&[0x48, 0x81, 0xC1, 0x00, 0x00, 0x02, 0x00]);
    a.emit(&[0x49, 0x81, 0xC2, 0x00, 0x00, 0x02, 0x00]);
    a.jmp(l_mod_done);

    a.bind(l_rem8);
    a.emit_rip_rva(&[0x48, 0x8B, 0x05], big0_meta_rva + BIG0_META_MOD8_OFF, 0)?;
    a.emit(&[0x48, 0x85, 0xC0]);
    a.jcc(0x84, l_mod_done);
    a.emit(&[0x49, 0x89, 0xC3]);
    a.emit(&[0x48, 0x81, 0xC1, 0x00, 0x00, 0x01, 0x00]);
    a.emit(&[0x49, 0x81, 0xC2, 0x00, 0x00, 0x01, 0x00]);

    a.bind(l_mod_done);
    a.bind(l_not_12);
    // FirstElement = (byte_off / elem_bytes) + base_first
    a.emit(&[0x48, 0x89, 0xC8, 0x31, 0xD2, 0x49, 0xF7, 0xF0]);
    a.emit(&[0x48, 0x01, 0x43, 0x08]); // add [rbx+0x08], rax
    // max_elems = (total_sz - byte_off) / elem_bytes (in r9)
    a.emit(&[0x4C, 0x89, 0xD0, 0x48, 0x29, 0xC8, 0x31, 0xD2, 0x49, 0xF7, 0xF0, 0x49, 0x89, 0xC1]);
    a.emit(&[0x48, 0x89, 0xF0, 0x31, 0xD2, 0x49, 0xF7, 0xF0]);
    a.emit(&[0x48, 0x85, 0xC0]);
    a.jcc(0x85, l_en_nz);
    a.emit(&[0xB8, 0x01, 0x00, 0x00, 0x00]);
    a.bind(l_en_nz);
    a.emit(&[0x4C, 0x39, 0xC8]);
    a.jcc(0x86, l_en_ok);
    a.emit(&[0x4C, 0x89, 0xC8]);
    a.bind(l_en_ok);
    a.emit(&[0x89, 0x43, 0x10]); // mov [rbx+0x10], eax

    // Call ID3D12Device::CreateUnorderedAccessView([0x075df048], r11, NULL, rbx, r12)
    a.bind(l_do_create);
    a.emit(&[0x4C, 0x89, 0x64, 0x24, 0x20]); // mov [rsp+0x20], r12 (5th arg: DestDescriptor)
    a.emit_rip_rva(&[0x48, 0x8B, 0x0D], RVA_D3D12_DEVICE, 0)?; // mov rcx, [dev]
    a.emit(&[0x4C, 0x89, 0xDA]); // mov rdx, r11 (pResource)
    a.emit(&[0x45, 0x31, 0xC0]); // xor r8d, r8d (pCounterResource = NULL)
    a.emit(&[0x49, 0x89, 0xD9]); // mov r9, rbx (&uav_desc)
    a.emit(&[0x48, 0x8B, 0x01, 0xFF, 0x90, 0x98, 0x00, 0x00, 0x00]); // mov rax, [rcx]; call [rax+0x98]
    a.emit(&[0x4C, 0x89, 0xE1]); // mov rcx, r12 (dest)
    a.emit_rip_rva(&[0xFF, 0x15], clear_ctx_slot_iat_rva, 0)?;

    a.emit(&[0x48, 0x83, 0xC4, 0x48, 0x41, 0x5C, 0x5F, 0x5E, 0x5B, 0xC3]); // add rsp, 0x48; pop r12; pop rdi; pop rsi; pop rbx; ret
    a.finish()
}

/// Emits the startup NULL CBV replacement stub (`0x0247924f` -> resumes `0x02479280`):
/// builds a 1-dword NULL `RAW` SRV on stack and calls `0x00164ee0` (`create_srv_rage(NULL, &desc, r8)`).
pub fn emit_startup_null_cbv_stub(base_rva: u32, resume_rva: u32) -> Result<Vec<u8>> {
    let mut a = Asm::new(base_rva);
    // rsp at 0x0247924f is 16B aligned (just before call [rax+0x88]).
    // sub rsp, 0x50 keeps 16B alignment! ([rsp+0x20..0x48] = 40B SRV desc)
    a.emit(&[0x48, 0x83, 0xEC, 0x50]);
    a.emit(&[0xC7, 0x44, 0x24, 0x20, 0x27, 0x00, 0x00, 0x00]); // Format = 0x27
    a.emit(&[0xC7, 0x44, 0x24, 0x24, 0x01, 0x00, 0x00, 0x00]); // Dim = 1
    a.emit(&[0xC7, 0x44, 0x24, 0x28, 0x88, 0x16, 0x00, 0x00]); // Mapping = 0x1688
    a.emit(&[0xC7, 0x44, 0x24, 0x2C, 0x00, 0x00, 0x00, 0x00]);
    a.emit(&[0x48, 0xC7, 0x44, 0x24, 0x30, 0x00, 0x00, 0x00, 0x00]); // FirstElement = 0
    a.emit(&[0xC7, 0x44, 0x24, 0x38, 0x01, 0x00, 0x00, 0x00]); // NumElements = 1
    a.emit(&[0xC7, 0x44, 0x24, 0x3C, 0x00, 0x00, 0x00, 0x00]); // Stride = 0
    a.emit(&[0xC7, 0x44, 0x24, 0x40, 0x01, 0x00, 0x00, 0x00]); // Flags = 1 (RAW)
    a.emit(&[0xC7, 0x44, 0x24, 0x44, 0x00, 0x00, 0x00, 0x00]);
    a.emit(&[0x31, 0xC9]); // xor ecx, ecx (res = NULL)
    a.emit(&[0x48, 0x8D, 0x54, 0x24, 0x20]); // lea rdx, [rsp+0x20]
    // r8 already holds [0x075e7598] (dest handle)!
    a.call_rva(RVA_CREATE_SRV_RAGE)?;
    a.emit(&[0x48, 0x83, 0xC4, 0x50]);
    a.emit_rip_rva(&[0xE9], resume_rva, 0)?;
    a.finish()
}

/// Emits the call-site stub for `big0_srv_gfx` (`0x04d9dd6b` -> `0x04d9de06`, `size=rax`) or
/// `big0_srv_comp` (`0x04e32586` -> `0x04e32624`, `size=r9`) calling `pc_create_big0_srv`.
pub fn emit_big0_srv_call_stub(
    base_rva: u32,
    helper_rva: u32,
    resume_rva: u32,
    size_in_rax: bool,
) -> Result<Vec<u8>> {
    let mut a = Asm::new(base_rva);
    // Input at site: r8=big0_cpu_ptr, rax|r9=byte_size, r15=stride, cl=fmt, [r14+0x18]=dest
    // Target ABI:    rcx=big0_cpu_ptr, rdx=byte_size, r8=stride, r9d=fmt, r10=dest
    if size_in_rax {
        a.emit(&[0x48, 0x89, 0xC2]); // mov rdx, rax
    } else {
        a.emit(&[0x4C, 0x89, 0xCA]); // mov rdx, r9
    }
    a.emit(&[0x44, 0x0F, 0xB6, 0xC9]); // movzx r9d, cl
    if size_in_rax {
        a.emit(&[0x41, 0x81, 0xC9, 0x00, 0x06, 0x00, 0x00]); // or r9d, 0x600 (site 6: big0_srv_gfx)
    } else {
        a.emit(&[0x41, 0x81, 0xC9, 0x00, 0x07, 0x00, 0x00]); // or r9d, 0x700 (site 7: big0_srv_comp)
    }
    a.emit(&[0x4C, 0x89, 0xC1]); // mov rcx, r8
    a.emit(&[0x4D, 0x89, 0xF8]); // mov r8, r15
    a.emit(&[0x4D, 0x8B, 0x56, 0x18]); // mov r10, [r14+0x18]
    a.call_rva(helper_rva)?;
    a.emit_rip_rva(&[0xE9], resume_rva, 0)?;
    a.finish()
}

/// Emits the call-site stub for `big0_lazy_srv_gfx` (`0x04d9f34e` -> `0x04d9f369`, `site_id=4`) or
/// `big0_lazy_srv_comp` (`0x04eecc5e` -> `0x04eecc79`, `site_id=5`) calling `pc_create_big0_raw_srv`.
pub fn emit_big0_lazy_srv_call_stub(
    base_rva: u32,
    helper_rva: u32,
    resume_rva: u32,
    is_gfx: bool,
) -> Result<Vec<u8>> {
    let mut a = Asm::new(base_rva);
    // Input at site: rbx=big0_cpu_ptr, [rsp+0x38]=NumElements (in dwords), [r14+0x18]=dest
    // Target ABI:    rcx=byte_off, edx=size_bytes, r8=dest, r9d=site_id (4=gfx, 5=comp)
    a.emit(&[0x48, 0x89, 0xD9]); // mov rcx, rbx
    a.emit_rip_rva(&[0x48, 0x2B, 0x0D], RVA_BIG0_VBASE, 0)?; // sub rcx, [0x075df140]
    a.emit(&[0x8B, 0x54, 0x24, 0x38]); // mov edx, [rsp+0x38]
    a.emit(&[0xC1, 0xE2, 0x02]); // shl edx, 2
    a.emit(&[0x4D, 0x8B, 0x46, 0x18]); // mov r8, [r14+0x18]
    let sid = if is_gfx { 4u8 } else { 5u8 };
    a.emit(&[0x41, 0xB9, sid, 0x00, 0x00, 0x00]); // mov r9d, site_id
    a.call_rva(helper_rva)?;
    a.emit_rip_rva(&[0xE9], resume_rva, 0)?;
    a.finish()
}

/// Emits the call-site stub for `cbv_inline1..4` calling `pc_create_big0_raw_srv` (`site_id=0..=3`).
pub fn emit_cbv_inline_call_stub(
    base_rva: u32,
    helper_rva: u32,
    resume_rva: u32,
    kind: u8,
) -> Result<Vec<u8>> {
    let mut a = Asm::new(base_rva);
    match kind {
        1 | 2 => {
            // 0x04da8efd / 0x04e6d12d: preserve rcx in r14; byte_off = [rbx+0x14] (u32), size = [rsp+0x30], dest = r8
            a.emit(&[0x49, 0x89, 0xCE]); // mov r14, rcx
            a.emit(&[0x8B, 0x4B, 0x14]); // mov ecx, [rbx+0x14]
            a.emit(&[0x8B, 0x54, 0x24, 0x30]); // mov edx, [rsp+0x30]
            let sid = kind - 1;
            a.emit(&[0x41, 0xB9, sid, 0x00, 0x00, 0x00]); // mov r9d, site_id (0 or 1)
            a.call_rva(helper_rva)?;
            a.emit(&[0x4C, 0x89, 0xF1]); // mov rcx, r14
        }
        3 => {
            // 0x04d9f5dc: preserve rax in rsi; byte_off = r14, size = [rsp+0x30], dest = r8
            a.emit(&[0x48, 0x89, 0xC6]); // mov rsi, rax
            a.emit(&[0x4C, 0x89, 0xF1]); // mov rcx, r14
            a.emit(&[0x8B, 0x54, 0x24, 0x30]); // mov edx, [rsp+0x30]
            a.emit(&[0x41, 0xB9, 0x02, 0x00, 0x00, 0x00]); // mov r9d, 2
            a.call_rva(helper_rva)?;
            a.emit(&[0x48, 0x89, 0xF0]); // mov rax, rsi
        }
        4 => {
            // 0x04eecd63: preserve rax in rsi; byte_off = rdi, size = [rsp+0x30], dest = r8
            a.emit(&[0x48, 0x89, 0xC6]); // mov rsi, rax
            a.emit(&[0x48, 0x89, 0xF9]); // mov rcx, rdi
            a.emit(&[0x8B, 0x54, 0x24, 0x30]); // mov edx, [rsp+0x30]
            a.emit(&[0x41, 0xB9, 0x03, 0x00, 0x00, 0x00]); // mov r9d, 3
            a.call_rva(helper_rva)?;
            a.emit(&[0x48, 0x89, 0xF0]); // mov rax, rsi
        }
        _ => bail!("invalid cbv_inline kind {kind}"),
    }
    a.emit_rip_rva(&[0xE9], resume_rva, 0)?;
    a.finish()
}

/// Emits the call-site stub for `big0_uav_gfx` (`0x00a71eb3` -> `0x00a71edb`) or
/// `big0_uav_comp` (`0x0511f241` -> `0x0511f267`) calling `pc_create_big0_uav`.
pub fn emit_big0_uav_call_stub(
    base_rva: u32,
    helper_rva: u32,
    resume_rva: u32,
    is_gfx: bool,
) -> Result<Vec<u8>> {
    let mut a = Asm::new(base_rva);
    if is_gfx {
        // 0x00a71eb3: [r10+0x28]=big0_cpu_ptr, rdi=byte_size, r10=&uav_desc, [r15+0x18]=dest
        a.emit(&[0x49, 0x8B, 0x4A, 0x28]); // mov rcx, [r10+0x28]
        a.emit_rip_rva(&[0x48, 0x2B, 0x0D], RVA_BIG0_VBASE, 0)?; // sub rcx, [0x075df140]
        a.emit(&[0x48, 0x89, 0xFA]); // mov rdx, rdi
        a.emit(&[0x4D, 0x89, 0xD0]); // mov r8, r10
        a.emit(&[0x4D, 0x8B, 0x4F, 0x18]); // mov r9, [r15+0x18]
        a.emit(&[0x41, 0xBA, 0x08, 0x00, 0x00, 0x00]); // mov r10d, 8
    } else {
        // 0x0511f241: rdi=big0_cpu_ptr, rbx=byte_size, r8=&uav_desc, [r12+0x18]=dest
        a.emit(&[0x48, 0x89, 0xF9]); // mov rcx, rdi
        a.emit_rip_rva(&[0x48, 0x2B, 0x0D], RVA_BIG0_VBASE, 0)?; // sub rcx, [0x075df140]
        a.emit(&[0x48, 0x89, 0xDA]); // mov rdx, rbx
        // r8 already holds &uav_desc
        a.emit(&[0x4D, 0x8B, 0x4C, 0x24, 0x18]); // mov r9, [r12+0x18]
        a.emit(&[0x41, 0xBA, 0x09, 0x00, 0x00, 0x00]); // mov r10d, 9
    }
    a.call_rva(helper_rva)?;
    a.emit_rip_rva(&[0xE9], resume_rva, 0)?;
    a.finish()
}

/// Emits persistent Structured->RAW conversion right inside `0x04ec5bb0` (`buf_srv3`, at `0x04ec5c49` -> `0x04ec5c55`),
/// `0x006eb900` (`uav_buf1`, at `0x006eb9dc` -> `0x006eb9ed`), or
/// `0x05c4d730` (`uav_buf3`, at `0x05c4d7a9` -> `0x05c4d7bb`).
pub fn emit_persistent_struct_to_raw_stub(
    base_rva: u32,
    resume_rva: u32,
    site: u8,
) -> Result<Vec<u8>> {
    let mut a = Asm::new(base_rva);
    let l_done = a.new_label();
    let l_nz = a.new_label();

    match site {
        1 => {
            // 0x04ec5c49 (buf_srv3):
            //   orig: mov [rsp+0x3c], r10d; sete al; mov [rsp+0x40], eax
            //   desc at [rsp+0x20]: +0x00=Format, +0x10=FirstElement(u64), +0x18=NumElements(u32), +0x1c=Stride(u32), +0x20=Flags(u32)
            //   preserve: rcx (= lea [rsp+0x80]), rsi, rdi, rbx, rbp
            a.emit(&[0x44, 0x89, 0x54, 0x24, 0x3C]); // mov [rsp+0x3c], r10d
            a.emit(&[0x0F, 0x94, 0xC0]); // sete al
            a.emit(&[0x89, 0x44, 0x24, 0x40]); // mov [rsp+0x40], eax
            a.emit(&[0x45, 0x85, 0xD2]); // test r10d, r10d
            a.jcc(0x84, l_done);
            a.emit(&[0x44, 0x89, 0xD2]); // mov edx, r10d (zero-extended rdx = stride)
            a.emit(&[0x48, 0x8B, 0x44, 0x24, 0x30]); // mov rax, [rsp+0x30] (FirstElement)
            a.emit(&[0x48, 0x0F, 0xAF, 0xC2]); // imul rax, rdx (byte_off)
            a.emit(&[0xA8, 0x0F]); // test al, 0x0f
            a.jcc(0x85, l_done);
            a.emit(&[0xC7, 0x44, 0x24, 0x20, 0x27, 0x00, 0x00, 0x00]); // Format = 0x27
            a.emit(&[0x48, 0xC1, 0xE8, 0x02, 0x48, 0x89, 0x44, 0x24, 0x30]); // FirstElement = byte_off >> 2
            a.emit(&[0x8B, 0x44, 0x24, 0x38]); // mov eax, [rsp+0x38] (NumElements)
            a.emit(&[0x48, 0x0F, 0xAF, 0xC2]); // imul rax, rdx (byte_len)
            a.emit(&[0x48, 0x83, 0xC0, 0x03, 0x48, 0xC1, 0xE8, 0x02]); // (byte_len + 3) >> 2
            a.emit(&[0x48, 0x85, 0xC0]);
            a.jcc(0x85, l_nz);
            a.emit(&[0xB8, 0x01, 0x00, 0x00, 0x00]);
            a.bind(l_nz);
            a.emit(&[0x89, 0x44, 0x24, 0x38]); // NumElements = eax
            a.emit(&[0xC7, 0x44, 0x24, 0x3C, 0x00, 0x00, 0x00, 0x00]); // Stride = 0
            a.emit(&[0xC7, 0x44, 0x24, 0x40, 0x01, 0x00, 0x00, 0x00]); // Flags = 1 (RAW)
            a.bind(l_done);
        }
        2 => {
            // 0x006eb9dc (uav_buf1): rbx = &uav_desc, eax = Stride, ecx = Flags, r14 = out_handle
            //   desc at [rbx]: +0x00=Format, +0x08=FirstElement(u64), +0x10=NumElements(u32), +0x14=Stride(u32), +0x18=Counter(u64), +0x20=Flags(u32)
            a.emit(&[0x89, 0x43, 0x14]); // mov [rbx+0x14], eax
            a.emit(&[0x89, 0x4B, 0x20]); // mov [rbx+0x20], ecx
            a.emit(&[0x48, 0xC7, 0x43, 0x18, 0x00, 0x00, 0x00, 0x00]); // mov qword ptr [rbx+0x18], 0
            a.emit(&[0x85, 0xC0]); // test eax, eax
            a.jcc(0x84, l_done);
            a.emit(&[0x89, 0xC2]); // mov edx, eax (zero-extended rdx = stride)
            a.emit(&[0x48, 0x8B, 0x43, 0x08]); // mov rax, [rbx+0x08] (FirstElement)
            a.emit(&[0x48, 0x0F, 0xAF, 0xC2]); // imul rax, rdx (byte_off)
            a.emit(&[0xA8, 0x0F]); // test al, 0x0f
            a.jcc(0x85, l_done);
            a.emit(&[0xC7, 0x03, 0x27, 0x00, 0x00, 0x00]); // Format = 0x27
            a.emit(&[0x48, 0xC1, 0xE8, 0x02, 0x48, 0x89, 0x43, 0x08]); // FirstElement = byte_off >> 2
            a.emit(&[0x8B, 0x43, 0x10]); // mov eax, [rbx+0x10] (NumElements)
            a.emit(&[0x48, 0x0F, 0xAF, 0xC2]); // imul rax, rdx
            a.emit(&[0x48, 0x83, 0xC0, 0x03, 0x48, 0xC1, 0xE8, 0x02]);
            a.emit(&[0x48, 0x85, 0xC0]);
            a.jcc(0x85, l_nz);
            a.emit(&[0xB8, 0x01, 0x00, 0x00, 0x00]);
            a.bind(l_nz);
            a.emit(&[0x89, 0x43, 0x10]); // NumElements = eax
            a.emit(&[0xC7, 0x43, 0x14, 0x00, 0x00, 0x00, 0x00]); // Stride = 0
            a.emit(&[0xC7, 0x43, 0x20, 0x01, 0x00, 0x00, 0x00]); // Flags = 1 (RAW)
            a.bind(l_done);
            a.emit(&[0x4C, 0x89, 0xF1]); // mov rcx, r14
        }
        3 => {
            // 0x05c4d7a9 (uav_buf3): rbx = &uav_desc, ecx = Stride, r8d = Flags, r14 = out_handle
            a.emit(&[0x89, 0x4B, 0x14]); // mov [rbx+0x14], ecx
            a.emit(&[0x44, 0x89, 0x43, 0x20]); // mov [rbx+0x20], r8d
            a.emit(&[0x48, 0xC7, 0x43, 0x18, 0x00, 0x00, 0x00, 0x00]); // mov qword ptr [rbx+0x18], 0
            a.emit(&[0x85, 0xC9]); // test ecx, ecx
            a.jcc(0x84, l_done);
            a.emit(&[0x89, 0xCA]); // mov edx, ecx (zero-extended rdx = stride)
            a.emit(&[0x48, 0x8B, 0x43, 0x08]); // mov rax, [rbx+0x08]
            a.emit(&[0x48, 0x0F, 0xAF, 0xC2]); // imul rax, rdx
            a.emit(&[0xA8, 0x0F]); // test al, 0x0f
            a.jcc(0x85, l_done);
            a.emit(&[0xC7, 0x03, 0x27, 0x00, 0x00, 0x00]);
            a.emit(&[0x48, 0xC1, 0xE8, 0x02, 0x48, 0x89, 0x43, 0x08]);
            a.emit(&[0x8B, 0x43, 0x10]);
            a.emit(&[0x48, 0x0F, 0xAF, 0xC2]);
            a.emit(&[0x48, 0x83, 0xC0, 0x03, 0x48, 0xC1, 0xE8, 0x02]);
            a.emit(&[0x48, 0x85, 0xC0]);
            a.jcc(0x85, l_nz);
            a.emit(&[0xB8, 0x01, 0x00, 0x00, 0x00]);
            a.bind(l_nz);
            a.emit(&[0x89, 0x43, 0x10]);
            a.emit(&[0xC7, 0x43, 0x14, 0x00, 0x00, 0x00, 0x00]);
            a.emit(&[0xC7, 0x43, 0x20, 0x01, 0x00, 0x00, 0x00]);
            a.bind(l_done);
            a.emit(&[0x4C, 0x89, 0xF1]); // mov rcx, r14
        }
        _ => bail!("invalid persistent struct_to_raw site {site}"),
    }
    a.emit_rip_rva(&[0xE9], resume_rva, 0)?;
    a.finish()
}

/// Emits pure `.gta6pc` `pc_bind_inline(rcx=ctx, edx=index, r8d=size, r9d=writer)` directly in
/// the EXE, replacing the deleted cross-DLL forwarder `gta6_native_bind_inline` (22 sites).
/// Calls RAGE's own inline factories (`0x04d9f1f0`, `0x04d9f500`, `0x04eecb20`, `0x04eecb30`)
/// directly without any DLL roundtrip.
pub fn emit_pc_bind_inline(base_rva: u32) -> Result<Vec<u8>> {
    let mut a = Asm::new(base_rva);
    let l_cbv = a.new_label();
    let l_arr_ok = a.new_label();
    let l_w0 = a.new_label();
    let l_w1 = a.new_label();
    let l_w2 = a.new_label();
    let l_done = a.new_label();

    // Entry rsp = 8 mod 16 -> push rbx (0 mod 16) -> sub rsp, 0x20 (32B shadow, 0 mod 16)
    a.emit(&[0x53, 0x48, 0x83, 0xEC, 0x20]); // push rbx; sub rsp, 0x20
    a.emit(&[0x44, 0x89, 0xC8]); // mov eax, r9d (writer)
    a.emit(&[0x89, 0xD2]); // mov edx, edx (zero-extend index)
    a.emit(&[0x45, 0x89, 0xC1]); // mov r9d, r8d (zero-extend size -> 4th arg)
    a.emit(&[0xA8, 0x01]); // test al, 1 (odd => CBV 0x5540, even => SRV 0x40)
    a.jcc(0x85, l_cbv); // jnz l_cbv
    a.emit(&[0x48, 0x8D, 0x5C, 0xD1, 0x40]); // lea rbx, [rcx + rdx*8 + 0x40]
    a.jmp(l_arr_ok);
    a.bind(l_cbv);
    a.emit(&[0x48, 0x8D, 0x9C, 0xD1, 0x40, 0x55, 0x00, 0x00]); // lea rbx, [rcx + rdx*8 + 0x5540]
    a.bind(l_arr_ok);
    a.emit(&[0x4C, 0x8B, 0x03]); // mov r8, [rbx] (src -> 3rd arg)

    a.emit(&[0x83, 0xF8, 0x01]); // cmp eax, 1
    a.jcc(0x82, l_w0); // jb l_w0 (writer == 0)
    a.jcc(0x84, l_w1); // je l_w1 (writer == 1)
    a.emit(&[0x83, 0xF8, 0x02]); // cmp eax, 2
    a.jcc(0x84, l_w2); // je l_w2 (writer == 2)
    a.call_rva(0x04ee_cb30)?; // writer == 3: Comp inline CBV
    a.jmp(l_done);
    a.bind(l_w0);
    a.call_rva(0x04d9_f1f0)?; // writer == 0: Gfx inline SRV
    a.jmp(l_done);
    a.bind(l_w1);
    a.call_rva(0x04d9_f500)?; // writer == 1: Gfx inline CBV
    a.jmp(l_done);
    a.bind(l_w2);
    a.call_rva(0x04ee_cb20)?; // writer == 2: Comp inline SRV
    a.bind(l_done);

    a.emit(&[0x48, 0x89, 0x03]); // mov [rbx], rax
    a.emit(&[0x48, 0x83, 0xC4, 0x20, 0x5B, 0xC3]); // add rsp, 0x20; pop rbx; ret
    a.finish()
}

/// Emits a call-site stub for one of the 22 `pc_inline_*` sites calling `.gta6pc` `pc_bind_inline`.
pub fn emit_pc_bind_inline_stub(
    base_rva: u32,
    helper_rva: u32,
    prefix: &[u8],
    suffix: &[u8],
    resume_rva: u32,
) -> Result<Vec<u8>> {
    let mut a = Asm::new(base_rva);
    a.emit(prefix);
    a.call_rva(helper_rva)?;
    a.emit(suffix);
    a.emit_rip_rva(&[0xE9], resume_rva, 0)?;
    a.finish()
}
