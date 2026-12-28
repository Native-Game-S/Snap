//! Build-time EXE patches for BUG #32② (`TAA2` at `< 100%` render scale Focus Mode EntityMask).
//!
//! Root cause (assembly + DXIL + RG barrier trace proven):
//! - `0x0575a620` (`is_render_ne_display`) returns `1` whenever render resolution (`[0x099fecf8/fc]`)
//!   differs from display resolution (`[0x08fdc558/5c]`, e.g. `TAA2 75%`: `1920x1080` -> `2560x1440`).
//! - `TAA2::Dispatch` (`0x028f1ea0`) shares `0x01275c30 -> 0x01275e50` and `0x028f1360` with
//!   `FSR::Dispatch` (`0x028ef700`). When `is_render_ne_display() != 0`, `0x01275e50` binds the
//!   render-res scratch UAVs `[0x07b99418]` (`#567`) / `[0x07b99428]` (`#568`) instead of the
//!   display-res output targets `[params+0x78]` (`#202`) / `[params+0x90]` (`#203`).
//! - `FSR::Dispatch` follows with `0x028f0d50` (`CS_TAA2_EntityMask` at render res ->
//!   `PS_TAA2_UpscaleEntityMask` into display-res `#202`/`#203` -> `CS_TAA2_CopyEntityMask` into
//!   render-res history `[0x07b993f0]`/`[0x07b99400]`).
//! - `TAA2::Dispatch` instead dispatches `TAA2U:CS_TAA2_Resolve` at display res (`2560x1440`),
//!   clipping 44% of its UAV stores against `1920x1080` `#567`/`#568`, NEVER writing display-res
//!   `#202`/`#203`, and then calling `0x028f1360` (`CopyEntityMask`) alone. PostFX Pass 172 then
//!   composites unwritten, RG-aliased VRAM from `#202`/`#203` onto the display RT -> full-screen
//!   fluorescent green with 128-row horizontal seams and `x = 1280` vertical seam.
//!
//! Pure native fix (zero runtime hooks/bridges; 100% stock path preserved when `render == display`):
//! When `is_render_ne_display() != 0`:
//! 1. `0x028f1ff4`: set `cb0.has_entity_mask` (`[rdi+0x100]`) to `0` so `TAA2U:CS_TAA2_Resolve`
//!    skips inline EntityMask work.
//! 2. `0x028f356b`: temporarily mask `[params+0x60]` around `call 0x01275c30` (preserving depth &
//!    motion SRVs while skipping `#567`/`#568` UAV binding) and clear EntityMask UAV slots
//!    `[0x07b993d6]` & `[0x07b993e0]` to NULL (avoiding WAW UAV hazards on `#567`/`#568`).
//! 3. `0x028f3b30`: when `[params+0x60] == 1`, restore `[rdi+0x100] = 1`, re-bind the `0xd0`-byte
//!    `0xe4ebdc92` CB (`[rdi+0xb8]`) via RAGE's native `0x04e3d460 + 0x04da8e20`, and invoke RAGE's
//!    native resolution-aware `0x028f0d50` (`CS_TAA2_EntityMask` + `PS_TAA2_UpscaleEntityMask` +
//!    `CS_TAA2_CopyEntityMask`), matching `FSR::Dispatch` (`0x028f051e..0x028f0562`).

use crate::{FnPatchSpec, PatchAction};
use anyhow::{Result, bail};

const RVA_IS_RENDER_NE_DISPLAY: u32 = 0x0575_a620;
const RVA_BIND_TAA_COMMON_AND_EM: u32 = 0x0127_5c30;
const RVA_COPY_ENTITY_MASK: u32 = 0x028f_1360;
const RVA_RUN_FULL_ENTITY_MASK: u32 = 0x028f_0d50;
const RVA_ALLOC_INLINE_CB: u32 = 0x04e3_d460;
const RVA_BIND_INLINE_CB: u32 = 0x04da_8e20;
const RVA_EM_UAV_SLOT0: u32 = 0x07b9_93d6;
const RVA_EM_UAV_SLOT1: u32 = 0x07b9_93e0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Taa2EntityMaskStub {
    /// `0x028f1ff4`: zero `[rdi+0x100]` (`cb0.has_entity_mask`) when `is_render_ne_display() != 0`.
    DisableInlineEntityMaskWhenScaled,
    /// `0x028f356b`: skip EntityMask UAV bind in `0x01275c30` & NULL out UAV slots when scaled.
    SkipEntityMaskBindWhenScaled,
    /// `0x028f3b30`: re-bind `0xe4ebdc92` CB with `has_entity_mask=1` and call `0x028f0d50` when scaled.
    RunFullEntityMaskWhenScaled,
}

struct Asm {
    base_rva: u32,
    buf: Vec<u8>,
    labels: Vec<Option<usize>>,
    rel32_fixups: Vec<(usize, usize)>,
}

impl Asm {
    fn new(base_rva: u32) -> Self {
        Self {
            base_rva,
            buf: Vec::with_capacity(192),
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
        assert!(self.labels[label].is_none());
        self.labels[label] = Some(self.buf.len());
    }
    fn emit(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }
    fn emit_rip_rva(&mut self, prefix: &[u8], target_rva: u32) -> Result<()> {
        self.buf.extend_from_slice(prefix);
        let next_rva = self.cur_rva() + 4;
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
    fn jz(&mut self, label: usize) {
        self.buf.extend_from_slice(&[0x0F, 0x84]);
        let off = self.buf.len();
        self.buf.extend_from_slice(&0i32.to_le_bytes());
        self.rel32_fixups.push((off, label));
    }
    fn jnz(&mut self, label: usize) {
        self.buf.extend_from_slice(&[0x0F, 0x85]);
        let off = self.buf.len();
        self.buf.extend_from_slice(&0i32.to_le_bytes());
        self.rel32_fixups.push((off, label));
    }
    fn call_rva(&mut self, target_rva: u32) -> Result<()> {
        self.emit_rip_rva(&[0xE8], target_rva)
    }
    fn jmp_rva(&mut self, target_rva: u32) -> Result<()> {
        self.emit_rip_rva(&[0xE9], target_rva)
    }
    fn finish(mut self) -> Result<Vec<u8>> {
        for (off, lbl) in self.rel32_fixups {
            let Some(target) = self.labels[lbl] else {
                bail!("taa2_entitymask asm unbound label {lbl}");
            };
            let rel = i32::try_from(target as i64 - (off as i64 + 4))?;
            self.buf[off..off + 4].copy_from_slice(&rel.to_le_bytes());
        }
        Ok(self.buf)
    }
}

pub(crate) const TAA2_ENTITYMASK_PATCHES: &[FnPatchSpec] = &[
    // Site 1 (`0x028f1ff4`, 14B -> resume `0x028f2002`):
    // `movzx eax, byte ptr [rsp + 0x180]; mov dword ptr [rdi + 0x100], eax`
    FnPatchSpec {
        label: "taa2_em_disable_inline_0x28f1ff4",
        phase: "BUG32-TAA2",
        rva: 0x028f_1ff4,
        expected: &[
            0x0f, 0xb6, 0x84, 0x24, 0x80, 0x01, 0x00, 0x00, 0x89, 0x87, 0x00, 0x01, 0x00, 0x00,
        ],
        action: PatchAction::PcTaa2EntityMask(
            Taa2EntityMaskStub::DisableInlineEntityMaskWhenScaled,
        ),
    },
    // Site 2 (`0x028f356b`, 5B -> resume `0x028f3570`): `call 0x01275c30`
    FnPatchSpec {
        label: "taa2_em_skip_bind_0x28f356b",
        phase: "BUG32-TAA2",
        rva: 0x028f_356b,
        expected: &[0xe8, 0xc0, 0x26, 0x98, 0xfe],
        action: PatchAction::PcTaa2EntityMask(Taa2EntityMaskStub::SkipEntityMaskBindWhenScaled),
    },
    // Site 3 (`0x028f3b30`, 5B -> resume `0x028f3b35`): `call 0x028f1360`
    FnPatchSpec {
        label: "taa2_em_run_upscale_0x28f3b30",
        phase: "BUG32-TAA2",
        rva: 0x028f_3b30,
        expected: &[0xe8, 0x2b, 0xd8, 0xff, 0xff],
        action: PatchAction::PcTaa2EntityMask(Taa2EntityMaskStub::RunFullEntityMaskWhenScaled),
    },
];

/// Emits RAGE's native NULL-UAV slot unbind on `r14` (`ctx`) using baseline x86-64 shifts (no BMI2).
fn emit_unbind_uav_slot_r14(a: &mut Asm, slot_rva: u32) -> Result<()> {
    let lbl_skip = a.new_label();
    // movzx eax, word ptr [rip + slot_rva]
    a.emit_rip_rva(&[0x0f, 0xb7, 0x05], slot_rva)?;
    a.emit(&[0x85, 0xc0]); // test eax, eax
    a.jz(lbl_skip);
    a.emit(&[0x89, 0xc2]); // mov edx, eax
    a.emit(&[0xc1, 0xea, 0x02]); // shr edx, 2
    // cmp qword ptr [r14 + rdx*8 + 0x39c0], 0
    a.emit(&[0x49, 0x83, 0xbc, 0xd6, 0xc0, 0x39, 0x00, 0x00, 0x00]);
    a.jz(lbl_skip);
    // mov qword ptr [r14 + rdx*8 + 0x39c0], 0
    a.emit(&[0x49, 0xc7, 0x84, 0xd6, 0xc0, 0x39, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
    // mov cl, al; and cl, 3; mov eax, 0x10; shl rax, cl; or qword ptr [r14 + 0x20], rax
    a.emit(&[0x88, 0xc1]); // mov cl, al
    a.emit(&[0x80, 0xe1, 0x03]); // and cl, 3
    a.emit(&[0xb8, 0x10, 0x00, 0x00, 0x00]); // mov eax, 0x10
    a.emit(&[0x48, 0xd3, 0xe0]); // shl rax, cl
    a.emit(&[0x49, 0x09, 0x46, 0x20]); // or qword ptr [r14 + 0x20], rax
    a.bind(lbl_skip);
    Ok(())
}

pub(crate) fn emit_taa2_entitymask_stub(stub_rva: u32, kind: Taa2EntityMaskStub) -> Result<Vec<u8>> {
    let mut a = Asm::new(stub_rva);
    match kind {
        Taa2EntityMaskStub::DisableInlineEntityMaskWhenScaled => {
            let lbl_scaled = a.new_label();
            let lbl_store = a.new_label();
            // Inside `TAA2::Dispatch`, `rsp % 16 == 0`. Reserve 0x20 shadow space for `0x0575a620`.
            a.emit(&[0x48, 0x83, 0xec, 0x20]); // sub rsp, 0x20
            a.call_rva(RVA_IS_RENDER_NE_DISPLAY)?;
            a.emit(&[0x48, 0x83, 0xc4, 0x20]); // add rsp, 0x20
            a.emit(&[0x84, 0xc0]); // test al, al
            a.jnz(lbl_scaled);
            // 1:1 scale: stock `movzx eax, byte ptr [rsp + 0x180]`
            a.emit(&[0x0f, 0xb6, 0x84, 0x24, 0x80, 0x01, 0x00, 0x00]);
            a.jmp(lbl_store);
            // Scaled: disable inline EntityMask inside `TAA2U:CS_TAA2_Resolve`
            a.bind(lbl_scaled);
            a.emit(&[0x31, 0xc0]); // xor eax, eax
            a.bind(lbl_store);
            a.emit(&[0x89, 0x87, 0x00, 0x01, 0x00, 0x00]); // mov dword ptr [rdi + 0x100], eax
            a.jmp_rva(0x028f_2002)?;
        }
        Taa2EntityMaskStub::SkipEntityMaskBindWhenScaled => {
            let lbl_scaled = a.new_label();
            let lbl_done = a.new_label();
            // `rsp % 16 == 0`, `rcx = &params`, `r14 = ctx`.
            // Stack frame: `sub rsp, 0x30` -> keeps `rsp % 16 == 0`.
            //   [rsp + 0x20] = saved `&params` (qword)
            //   [rsp + 0x28] = saved `params.has_entity_mask` (byte)
            a.emit(&[0x48, 0x83, 0xec, 0x30]); // sub rsp, 0x30
            a.emit(&[0x48, 0x89, 0x4c, 0x24, 0x20]); // mov [rsp + 0x20], rcx
            a.call_rva(RVA_IS_RENDER_NE_DISPLAY)?;
            a.emit(&[0x84, 0xc0]); // test al, al
            a.jnz(lbl_scaled);
            // 1:1 scale: stock `call 0x01275c30`
            a.emit(&[0x48, 0x8b, 0x4c, 0x24, 0x20]); // mov rcx, [rsp + 0x20]
            a.call_rva(RVA_BIND_TAA_COMMON_AND_EM)?;
            a.jmp(lbl_done);
            // Scaled: clear `[params+0x60]` around `0x01275c30`, restore it, and NULL EntityMask UAVs
            a.bind(lbl_scaled);
            a.emit(&[0x48, 0x8b, 0x4c, 0x24, 0x20]); // mov rcx, [rsp + 0x20]
            a.emit(&[0x0f, 0xb6, 0x41, 0x60]); // movzx eax, byte ptr [rcx + 0x60]
            a.emit(&[0x88, 0x44, 0x24, 0x28]); // mov [rsp + 0x28], al
            a.emit(&[0xc6, 0x41, 0x60, 0x00]); // mov byte ptr [rcx + 0x60], 0
            a.call_rva(RVA_BIND_TAA_COMMON_AND_EM)?;
            a.emit(&[0x48, 0x8b, 0x4c, 0x24, 0x20]); // mov rcx, [rsp + 0x20]
            a.emit(&[0x0f, 0xb6, 0x44, 0x24, 0x28]); // movzx eax, byte ptr [rsp + 0x28]
            a.emit(&[0x88, 0x41, 0x60]); // mov byte ptr [rcx + 0x60], al
            emit_unbind_uav_slot_r14(&mut a, RVA_EM_UAV_SLOT0)?;
            emit_unbind_uav_slot_r14(&mut a, RVA_EM_UAV_SLOT1)?;
            a.bind(lbl_done);
            a.emit(&[0x48, 0x83, 0xc4, 0x30]); // add rsp, 0x30
            a.jmp_rva(0x028f_3570)?;
        }
        Taa2EntityMaskStub::RunFullEntityMaskWhenScaled => {
            let lbl_scaled = a.new_label();
            let lbl_call_em = a.new_label();
            let lbl_done = a.new_label();
            // `rsp % 16 == 0`, `rcx = &params`, `rdi = TAA2 this`.
            // Preserve `rbx` and `rsi` (2 pushes = 16B) + `sub rsp, 0x30` -> `rsp % 16 == 0`.
            //   [rsp + 0x20] = saved `&params` (qword)
            a.emit(&[0x53, 0x56]); // push rbx; push rsi
            a.emit(&[0x48, 0x83, 0xec, 0x30]); // sub rsp, 0x30
            a.emit(&[0x48, 0x89, 0x4c, 0x24, 0x20]); // mov [rsp + 0x20], rcx
            a.call_rva(RVA_IS_RENDER_NE_DISPLAY)?;
            a.emit(&[0x84, 0xc0]); // test al, al
            a.jnz(lbl_scaled);
            // 1:1 scale: stock `call 0x028f1360`
            a.emit(&[0x48, 0x8b, 0x4c, 0x24, 0x20]); // mov rcx, [rsp + 0x20]
            a.call_rva(RVA_COPY_ENTITY_MASK)?;
            a.jmp(lbl_done);
            // Scaled: if `[params+0x60] == 1`, restore `[rdi+0x100]=1`, re-bind `0xe4ebdc92` CB,
            // and invoke `0x028f0d50` (render-res CS_TAA2_EntityMask + display-res PS_TAA2_UpscaleEntityMask
            // + render-res CS_TAA2_CopyEntityMask).
            a.bind(lbl_scaled);
            a.emit(&[0x48, 0x8b, 0x4c, 0x24, 0x20]); // mov rcx, [rsp + 0x20]
            a.emit(&[0x80, 0x79, 0x60, 0x01]); // cmp byte ptr [rcx + 0x60], 1
            a.jnz(lbl_done);
            // mov dword ptr [rdi + 0x100], 1
            a.emit(&[0xc7, 0x87, 0x00, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00]);
            // movzx esi, word ptr [rdi + 0x36a]  (CB slot 0xe4ebdc92)
            a.emit(&[0x0f, 0xb7, 0xb7, 0x6a, 0x03, 0x00, 0x00]);
            a.emit(&[0x85, 0xf6]); // test esi, esi
            a.jz(lbl_call_em);
            // Load TLS graphics context `rbx = [[gs:0x58]] -> [+0x12a8]`
            a.emit(&[0x65, 0x48, 0x8b, 0x04, 0x25, 0x58, 0x00, 0x00, 0x00]); // mov rax, gs:[0x58]
            a.emit(&[0x48, 0x8b, 0x00]); // mov rax, [rax]
            a.emit(&[0x48, 0x8b, 0x98, 0xa8, 0x12, 0x00, 0x00]); // mov rbx, [rax + 0x12a8]
            // call 0x04e3d460(ctx=rbx, slot=esi, src=&[rdi+0xb8], size=0xd0) -> rax = big0_ptr
            a.emit(&[0x48, 0x89, 0xd9]); // mov rcx, rbx
            a.emit(&[0x89, 0xf2]); // mov edx, esi
            a.emit(&[0x4c, 0x8d, 0x87, 0xb8, 0x00, 0x00, 0x00]); // lea r8, [rdi + 0xb8]
            a.emit(&[0x41, 0xb9, 0xd0, 0x00, 0x00, 0x00]); // mov r9d, 0xd0
            a.call_rva(RVA_ALLOC_INLINE_CB)?;
            // call 0x04da8e20(ctx=rbx, slot=esi, big0_ptr=rax)
            a.emit(&[0x48, 0x89, 0xd9]); // mov rcx, rbx
            a.emit(&[0x89, 0xf2]); // mov edx, esi
            a.emit(&[0x49, 0x89, 0xc0]); // mov r8, rax
            a.call_rva(RVA_BIND_INLINE_CB)?;
            // shr esi, 2; mov word ptr [rbx + rsi*2 + 0x70c0], 0
            a.emit(&[0xc1, 0xee, 0x02]); // shr esi, 2
            a.emit(&[0x66, 0xc7, 0x84, 0x73, 0xc0, 0x70, 0x00, 0x00, 0x00, 0x00]);
            a.bind(lbl_call_em);
            a.emit(&[0x48, 0x8b, 0x4c, 0x24, 0x20]); // mov rcx, [rsp + 0x20]
            a.call_rva(RVA_RUN_FULL_ENTITY_MASK)?;
            a.bind(lbl_done);
            a.emit(&[0x48, 0x83, 0xc4, 0x30]); // add rsp, 0x30
            a.emit(&[0x5e, 0x5b]); // pop rsi; pop rbx
            a.jmp_rva(0x028f_3b35)?;
        }
    }
    a.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn taa2_entitymask_stubs_assemble_cleanly_and_jump_back() {
        let base = 0x0b00_0000u32;
        for (kind, resume) in [
            (Taa2EntityMaskStub::DisableInlineEntityMaskWhenScaled, 0x028f_2002u32),
            (Taa2EntityMaskStub::SkipEntityMaskBindWhenScaled, 0x028f_3570u32),
            (Taa2EntityMaskStub::RunFullEntityMaskWhenScaled, 0x028f_3b35u32),
        ] {
            let code = emit_taa2_entitymask_stub(base, kind).expect("stub must assemble");
            assert!(code.len() >= 16, "stub {kind:?} unexpectedly short: {}", code.len());
            // Last 5 bytes must be `E9 rel32` targeting `resume`.
            let n = code.len();
            assert_eq!(code[n - 5], 0xE9, "stub {kind:?} must end with jmp rel32");
            let rel = i32::from_le_bytes(code[n - 4..n].try_into().unwrap());
            let target = (i64::from(base) + n as i64 + i64::from(rel)) as u32;
            assert_eq!(target, resume, "stub {kind:?} jump-back mismatch");
        }
    }

    #[test]
    fn taa2_entitymask_patch_table_has_valid_non_overlapping_specs() {
        assert_eq!(TAA2_ENTITYMASK_PATCHES.len(), 3);
        for p in TAA2_ENTITYMASK_PATCHES {
            assert!(p.expected.len() >= 5, "{} needs >=5B for E9 rel32", p.label);
        }
        // Check strictly ordered & non-overlapping RVAs.
        for w in TAA2_ENTITYMASK_PATCHES.windows(2) {
            assert!(w[0].rva + w[0].expected.len() as u32 <= w[1].rva);
        }
    }
}
