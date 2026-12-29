//! Build-time EXE patches for `tree_quality = 2/3` (`g_tree_eff = [0x07676738] = 1.5 / 2.0`)
//! distant Imposter <-> 3D tree handoff consistency.
//!
//! ## Root Cause
//! When `tree_quality >= 2`, `ApplyTreeQuality` (`0x05eb7870`) raises `g_tree_eff` (`0x07676738`)
//! from `1.0` to `1.5` (`tree=2`) or `2.0` (`tree=3`), which scales:
//!   - `0x04e67210`: imposter switch distance `sw_eff = sw * g_tree_eff * max(1, s328)` used by
//!     both `CS_Tree_BatchCull_ImposterOnly` and `CS_Tree_BatchCull`;
//!   - `0x05070530`: drawable LOD max distance;
//!   - `0x05564290`: imposter atlas mip streamer.
//!
//! However, the 3D `CEntityBatch` (`et == 0xc`, `[ent + 0x97] & 0x08 != 0`) outer-cutoff paths
//! remained unscaled at baked `1.0x`:
//!   1. GPU batch `m_lodDist` (`[r15 + 0x2b4]` written by `0x04f14961` and `0x04f141c0`, consumed
//!      by `0x04e65350` as `g98 = m_lodDist * lod_scale`, `g99 = g98 + 20.0`), causing
//!      `CS_Tree_BatchCull` to discard instances for `d >= g99` (`1.0x + 20m`) while parent
//!      `CS_Tree_BatchCull_ImposterOnly` already faded out at `d = sw_eff` (`1.5x / 2.0x`).
//!   2. CPU visibility / alpha / LOD culling (`0x04f2ea90` coarse SIMD Loop 1/Loop 2/AOS,
//!      `0x04f2da60`/`0x04f2e420` fine visibility+alpha -> `0x04f2e350`, and `0x051f90d0`
//!      `CEntity::GetScaledLodDist` -> `0x04f2e350`), all reading baked `1.0x` `lod88`
//!      (`mlod + bounding_radius`), keeping 3D batches culled until `1.0x + 20m`.
//!
//! ## Native Fix (Build-Time EXE Patch, Zero Bridge / Zero Hook / Exact Identity at `tree=0/1`)
//! For 3D tree batches with imposters (`et == 0xc && ([ent + 0x97] & 0x08) != 0`), whenever
//! `g_tree_eff = [0x07676738] > 1.0f`, add `extra = max(0, min((mlod + 1) * g_tree_eff, far) - mlod)`
//! to both GPU `[r15 + 0x2b4]` (`mlod`) and CPU `lod88` (preserving baked bounding-sphere radius
//! without doubling it, capping at `imposter_info->far_dist`, and tracking live `tree_quality`
//! changes every frame). When `g_tree_eff <= 1.0f` (`tree=0/1`, Series X default), all 9 sites take
//! an immediate fast path with exact original behavior.

use crate::{FnPatchSpec, PatchAction};
use anyhow::{Result, bail};

const RVA_G_TREE_EFF: u32 = 0x0767_6738; // f32: 1.0 (tree=0/1), 1.5 (tree=2), 2.0 (tree=3)
const RVA_IMPOSTER_INFO_ARR: u32 = 0x0767_65a8; // *const ImposterInfo (stride 0xe0, 0x04ef3620)
const RVA_CONST_ONE_F32: u32 = 0x05fc_6ed8; // f32(1.0f) = 0x3f800000
const RVA_CONST_AOS_VPOR: u32 = 0x0615_b3e0; // [0x03020100; 4] displaced at 0x04f30ebc
const RVA_CALC_SCALED_LOD: u32 = 0x04f2_e350; // scalar scaled lod helper
const F32_ONE_BITS: u32 = 0x3f80_0000;
const F32_INF_BITS: u32 = 0x7f80_0000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TreeHandoffStub {
    /// `0x04f14961` (`fn_04f14950`): scale `[rdx+0xe8]` -> `[rcx+0x2b4]` for 3D imposter trees.
    GpuBatchMlodPrimary,
    /// `0x04f141c0`: scale `[rdi+0xe8]` before max-merge into `[rsi+0x2b4]`.
    GpuBatchMlodMerge,
    /// `0x04f2f320`: coarse SIMD culler Loop 1 (`CEntityBatch` SOA) add `extra[0..3]` to `xmm4`.
    SimdCullLoop1,
    /// `0x04f2fa73`: coarse SIMD culler Loop 2 (regular SOA) add `extra[0..3]` to `xmm4`.
    SimdCullLoop2,
    /// `0x04f30eb8`: coarse SIMD culler AOS branch add `extra[0..3]` to `xmm0`.
    SimdCullAos,
    /// `0x04f2de0c` & `0x04f2e0eb`: fine SOA visibility/alpha call wrapper (`CEntity*` at `[rsp+0xc8]`).
    FineCullSoa,
    /// `0x04f2e7ce`: fine AOS visibility/alpha call wrapper (`CEntity*` at `[rsp+0xd0]`).
    FineCullAos,
    /// `0x051f93ff`: `CEntity::GetScaledLodDist` call wrapper (`CEntity*` in `rsi`).
    GetScaledLodDist,
}

impl TreeHandoffStub {
    /// True when the original 5-byte `call 0x04f2e350` is replaced with `E8 rel32(stub)`.
    pub(crate) const fn is_call(self) -> bool {
        matches!(
            self,
            Self::FineCullSoa | Self::FineCullAos | Self::GetScaledLodDist
        )
    }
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
            buf: Vec::with_capacity(160),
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
    /// Emit RIP-relative instruction with trailing 32-bit immediate (e.g. `cmp dword [rip+disp32], imm32`).
    fn emit_rip_rva_imm32(&mut self, prefix: &[u8], target_rva: u32, imm32: u32) -> Result<()> {
        self.buf.extend_from_slice(prefix);
        let next_rva = self.cur_rva() + 8; // 4B disp32 + 4B imm32
        let disp = i32::try_from(i64::from(target_rva) - i64::from(next_rva))?;
        self.buf.extend_from_slice(&disp.to_le_bytes());
        self.buf.extend_from_slice(&imm32.to_le_bytes());
        Ok(())
    }
    fn emit_jcc(&mut self, op2: u8, label: usize) {
        self.buf.extend_from_slice(&[0x0F, op2]);
        let off = self.buf.len();
        self.buf.extend_from_slice(&0i32.to_le_bytes());
        self.rel32_fixups.push((off, label));
    }
    fn jz(&mut self, label: usize) {
        self.emit_jcc(0x84, label);
    }
    fn jnz(&mut self, label: usize) {
        self.emit_jcc(0x85, label);
    }
    fn jle(&mut self, label: usize) {
        self.emit_jcc(0x8E, label);
    }
    fn jae(&mut self, label: usize) {
        self.emit_jcc(0x83, label);
    }
    fn js(&mut self, label: usize) {
        self.emit_jcc(0x88, label);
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
                bail!("tree_handoff asm unbound label {lbl}");
            };
            let rel = i32::try_from(target as i64 - (off as i64 + 4))?;
            self.buf[off..off + 4].copy_from_slice(&rel.to_le_bytes());
        }
        Ok(self.buf)
    }
}

pub(crate) const TREE_HANDOFF_PATCHES: &[FnPatchSpec] = &[
    // Site 1 (GPU primary): `0x04f14961` in `0x04f14950` (`[rdx+0xe8]` -> `[rcx+0x2b4]`).
    FnPatchSpec {
        label: "tree_gpu_mlod_primary_0x4f14961",
        phase: "TreeLOD",
        rva: 0x04f1_4961,
        // mov eax, [rdx+0xe8]; mov [rcx+0x2b4], eax (12B -> resume 0x04f1496d)
        expected: &[
            0x8b, 0x82, 0xe8, 0x00, 0x00, 0x00, 0x89, 0x81, 0xb4, 0x02, 0x00, 0x00,
        ],
        action: PatchAction::PcTreeHandoff(TreeHandoffStub::GpuBatchMlodPrimary),
    },
    // Site 2 (GPU merge): `0x04f141c0` (`[rdi+0xe8]` max-merged into `[rsi+0x2b4]`).
    FnPatchSpec {
        label: "tree_gpu_mlod_merge_0x4f141c0",
        phase: "TreeLOD",
        rva: 0x04f1_41c0,
        // mov eax, [rdi+0xe8]; mov ecx, [rsi+0x2b4] (12B -> resume 0x04f141cc)
        expected: &[
            0x8b, 0x87, 0xe8, 0x00, 0x00, 0x00, 0x8b, 0x8e, 0xb4, 0x02, 0x00, 0x00,
        ],
        action: PatchAction::PcTreeHandoff(TreeHandoffStub::GpuBatchMlodMerge),
    },
    // Site 3 (CPU coarse SIMD Loop 1 - CEntityBatch SOA): `0x04f2f320` in `0x04f2ea90`.
    FnPatchSpec {
        label: "tree_simd_cull_l1_0x4f2f320",
        phase: "TreeLOD",
        rva: 0x04f2_f320,
        // vcvtdq2ps xmm4, xmm4; vfmadd213ps xmm10, xmm10, xmm5 (9B -> resume 0x04f2f329)
        expected: &[0xc5, 0xf8, 0x5b, 0xe4, 0xc4, 0x62, 0x29, 0xa8, 0xd5],
        action: PatchAction::PcTreeHandoff(TreeHandoffStub::SimdCullLoop1),
    },
    // Site 4 (CPU coarse SIMD Loop 2 - regular SOA): `0x04f2fa73` in `0x04f2ea90`.
    FnPatchSpec {
        label: "tree_simd_cull_l2_0x4f2fa73",
        phase: "TreeLOD",
        rva: 0x04f2_fa73,
        // vcvtdq2ps xmm4, xmm4; vfmadd213ps xmm11, xmm11, xmm5 (9B -> resume 0x04f2fa7c)
        expected: &[0xc5, 0xf8, 0x5b, 0xe4, 0xc4, 0x62, 0x21, 0xa8, 0xdd],
        action: PatchAction::PcTreeHandoff(TreeHandoffStub::SimdCullLoop2),
    },
    // Site 5 (CPU coarse SIMD AOS branch): `0x04f30eb8` in `0x04f2ea90`.
    FnPatchSpec {
        label: "tree_simd_cull_aos_0x4f30eb8",
        phase: "TreeLOD",
        rva: 0x04f3_0eb8,
        // vcvtdq2ps xmm0, xmm0; vpor xmm2, xmm2, [rip+0x122a51c] (12B -> resume 0x04f30ec4)
        expected: &[
            0xc5, 0xf8, 0x5b, 0xc0, 0xc5, 0xe9, 0xeb, 0x15, 0x1c, 0xa5, 0x22, 0x01,
        ],
        action: PatchAction::PcTreeHandoff(TreeHandoffStub::SimdCullAos),
    },
    // Site 6 (CPU fine SOA branch 1): `0x04f2de0c` (`call 0x04f2e350` in `0x04f2da60`).
    FnPatchSpec {
        label: "tree_fine_soa1_0x4f2de0c",
        phase: "TreeLOD",
        rva: 0x04f2_de0c,
        expected: &[0xe8, 0x3f, 0x05, 0x00, 0x00],
        action: PatchAction::PcTreeHandoff(TreeHandoffStub::FineCullSoa),
    },
    // Site 7 (CPU fine SOA branch 2): `0x04f2e0eb` (`call 0x04f2e350` in `0x04f2da60`).
    FnPatchSpec {
        label: "tree_fine_soa2_0x4f2e0eb",
        phase: "TreeLOD",
        rva: 0x04f2_e0eb,
        expected: &[0xe8, 0x60, 0x02, 0x00, 0x00],
        action: PatchAction::PcTreeHandoff(TreeHandoffStub::FineCullSoa),
    },
    // Site 8 (CPU fine AOS): `0x04f2e7ce` (`call 0x04f2e350` in `0x04f2e420`).
    FnPatchSpec {
        label: "tree_fine_aos_0x4f2e7ce",
        phase: "TreeLOD",
        rva: 0x04f2_e7ce,
        expected: &[0xe8, 0x7d, 0xfb, 0xff, 0xff],
        action: PatchAction::PcTreeHandoff(TreeHandoffStub::FineCullAos),
    },
    // Site 9 (CPU `CEntity::GetScaledLodDist`): `0x051f93ff` (`call 0x04f2e350` in `0x051f90d0`).
    FnPatchSpec {
        label: "tree_get_scaled_lod_0x51f93ff",
        phase: "TreeLOD",
        rva: 0x051f_93ff,
        expected: &[0xe8, 0x4c, 0x4f, 0xd3, 0xff],
        action: PatchAction::PcTreeHandoff(TreeHandoffStub::GetScaledLodDist),
    },
];

/// Emit shared pure-x64 leaf helper `tree_extra_lod_helper(rcx = CEntity*) -> xmm0 (f32 extra >= 0)`.
///
/// Clobbers ONLY `rax`, `rdx`, `xmm0`, `xmm1`, `eflags`. Preserves all other GPRs (including
/// `rcx`, `r8..r15`) and all other XMM/YMM registers (`xmm2..xmm15`, full 256-bit `ymm6` untouched).
pub(crate) fn emit_tree_extra_lod_helper(helper_rva: u32) -> Result<Vec<u8>> {
    let mut a = Asm::new(helper_rva);
    let lbl_zero = a.new_label();
    let lbl_no_far = a.new_label();

    // xmm0 = 0.0f (default return value)
    a.emit(&[0xc5, 0xf8, 0x57, 0xc0]); // vxorps xmm0, xmm0, xmm0

    // Fast path: g_tree_eff <= 1.0f or NaN/Inf -> return 0.0f immediately.
    a.emit_rip_rva(&[0x8b, 0x05], RVA_G_TREE_EFF)?; // mov eax, [0x07676738]
    a.emit(&[0x3d]);
    a.emit(&F32_ONE_BITS.to_le_bytes()); // cmp eax, 0x3f800000
    a.jle(lbl_zero);
    a.emit(&[0x3d]);
    a.emit(&F32_INF_BITS.to_le_bytes()); // cmp eax, 0x7f800000
    a.jae(lbl_zero);

    // Validate CEntity* rcx: non-null, et == 0x0c, ([rcx+0x97] & 0x08) != 0, mlod != 0.
    a.emit(&[0x48, 0x85, 0xc9]); // test rcx, rcx
    a.jz(lbl_zero);
    a.emit(&[0x80, 0x79, 0x30, 0x0c]); // cmp byte ptr [rcx + 0x30], 0x0c
    a.jnz(lbl_zero);
    a.emit(&[0xf6, 0x81, 0x97, 0x00, 0x00, 0x00, 0x08]); // test byte ptr [rcx + 0x97], 0x08
    a.jz(lbl_zero);
    a.emit(&[0x8b, 0x81, 0xe8, 0x00, 0x00, 0x00]); // mov eax, dword ptr [rcx + 0xe8] (mlod)
    a.emit(&[0x85, 0xc0]); // test eax, eax
    a.jz(lbl_zero);

    // mlod_f = (f32)mlod; scaled = (mlod_f + 1.0f) * g_tree_eff
    // Adding +1.0f before scaling compensates for baked floor(sw * max(1, s328)) truncation so
    // g98 >= sw_eff across the entire 5m imposter<->3D crossfade band.
    a.emit(&[0xc5, 0xfa, 0x2a, 0xc8]); // vcvtsi2ss xmm1, xmm0, eax
    a.emit_rip_rva(&[0xc5, 0xf2, 0x58, 0x05], RVA_CONST_ONE_F32)?; // vaddss xmm0, xmm1, [1.0f]
    a.emit_rip_rva(&[0xc5, 0xfa, 0x59, 0x05], RVA_G_TREE_EFF)?; // vmulss xmm0, xmm0, [g_tree_eff]

    // Optional cap at imposter_info->far_dist (+0x30) when imp_id >= 0 and f24 != 0.
    a.emit(&[0x8b, 0x81, 0xec, 0x00, 0x00, 0x00]); // mov eax, dword ptr [rcx + 0xec] (imp_id)
    a.emit(&[0x85, 0xc0]); // test eax, eax
    a.js(lbl_no_far);
    a.emit_rip_rva(&[0x48, 0x8b, 0x15], RVA_IMPOSTER_INFO_ARR)?; // mov rdx, [0x076765a8]
    a.emit(&[0x48, 0x85, 0xd2]); // test rdx, rdx
    a.jz(lbl_no_far);
    a.emit(&[0x48, 0x69, 0xc0, 0xe0, 0x00, 0x00, 0x00]); // imul rax, rax, 0xe0
    a.emit(&[0x48, 0x01, 0xc2]); // add rdx, rax
    a.emit(&[0x66, 0x83, 0x7a, 0x2e, 0xff]); // cmp word ptr [rdx + 0x2e], -1
    a.jz(lbl_no_far);
    a.emit(&[0x80, 0x7a, 0x24, 0x00]); // cmp byte ptr [rdx + 0x24], 0
    a.jz(lbl_no_far);
    a.emit(&[0x8b, 0x42, 0x30]); // mov eax, dword ptr [rdx + 0x30] (far_dist bits)
    a.emit(&[0x85, 0xc0]); // test eax, eax
    a.jle(lbl_no_far);
    a.emit(&[0x3d]);
    a.emit(&F32_INF_BITS.to_le_bytes()); // cmp eax, 0x7f800000
    a.jae(lbl_no_far);
    a.emit(&[0xc5, 0xfa, 0x5d, 0x42, 0x30]); // vminss xmm0, xmm0, dword ptr [rdx + 0x30]

    a.bind(lbl_no_far);
    // extra = max(0.0f, scaled - mlod_f)
    a.emit(&[0xc5, 0xfa, 0x5c, 0xc1]); // vsubss xmm0, xmm0, xmm1
    a.emit(&[0xc5, 0xf0, 0x57, 0xc9]); // vxorps xmm1, xmm1, xmm1
    a.emit(&[0xc5, 0xfa, 0x5f, 0xc1]); // vmaxss xmm0, xmm0, xmm1
    a.emit(&[0xc3]); // ret

    a.bind(lbl_zero);
    a.emit(&[0xc3]); // ret (xmm0 is already 0.0f)

    a.finish()
}

/// Emit per-site `.gta6pc` stub for `TreeHandoffStub`.
pub(crate) fn emit_tree_handoff_stub(
    stub_rva: u32,
    kind: TreeHandoffStub,
    helper_rva: u32,
) -> Result<Vec<u8>> {
    let mut a = Asm::new(stub_rva);
    match kind {
        TreeHandoffStub::GpuBatchMlodPrimary => {
            let lbl_store = a.new_label();
            // mov eax, dword ptr [rdx + 0xe8]
            a.emit(&[0x8b, 0x82, 0xe8, 0x00, 0x00, 0x00]);
            // Fast path: if g_tree_eff <= 1.0f, skip helper completely.
            a.emit_rip_rva_imm32(&[0x81, 0x3d], RVA_G_TREE_EFF, F32_ONE_BITS)?;
            a.jle(lbl_store);
            // Fast entity filter: only CEntityBatch (et==0xc) with imposter bit ([+0x97]&8).
            a.emit(&[0x80, 0x7a, 0x30, 0x0c]); // cmp byte ptr [rdx + 0x30], 0x0c
            a.jnz(lbl_store);
            a.emit(&[0xf6, 0x82, 0x97, 0x00, 0x00, 0x00, 0x08]); // test byte ptr [rdx + 0x97], 8
            a.jz(lbl_store);

            // Preserve rcx, rdx, rax, xmm0, xmm1.
            a.emit(&[0x51, 0x52, 0x50]); // push rcx; push rdx; push rax
            a.emit(&[0x48, 0x83, 0xec, 0x20]); // sub rsp, 0x20
            a.emit(&[0xc5, 0xf8, 0x11, 0x04, 0x24]); // vmovups [rsp], xmm0
            a.emit(&[0xc5, 0xf8, 0x11, 0x4c, 0x24, 0x10]); // vmovups [rsp+0x10], xmm1
            a.emit(&[0x48, 0x89, 0xd1]); // mov rcx, rdx
            a.call_rva(helper_rva)?;
            a.emit(&[0xc5, 0xfa, 0x2d, 0xc0]); // vcvtss2si eax, xmm0
            a.emit(&[0xc5, 0xf8, 0x10, 0x4c, 0x24, 0x10]); // vmovups xmm1, [rsp+0x10]
            a.emit(&[0xc5, 0xf8, 0x10, 0x04, 0x24]); // vmovups xmm0, [rsp]
            a.emit(&[0x48, 0x83, 0xc4, 0x20]); // add rsp, 0x20
            a.emit(&[0x5a]); // pop rdx (orig mlod)
            a.emit(&[0x01, 0xd0]); // add eax, edx
            a.emit(&[0x5a, 0x59]); // pop rdx; pop rcx

            a.bind(lbl_store);
            a.emit(&[0x89, 0x81, 0xb4, 0x02, 0x00, 0x00]); // mov [rcx + 0x2b4], eax
            a.jmp_rva(0x04f1_496d)?;
        }
        TreeHandoffStub::GpuBatchMlodMerge => {
            let lbl_store = a.new_label();
            // mov eax, dword ptr [rdi + 0xe8]
            a.emit(&[0x8b, 0x87, 0xe8, 0x00, 0x00, 0x00]);
            a.emit_rip_rva_imm32(&[0x81, 0x3d], RVA_G_TREE_EFF, F32_ONE_BITS)?;
            a.jle(lbl_store);
            a.emit(&[0x80, 0x7f, 0x30, 0x0c]); // cmp byte ptr [rdi + 0x30], 0x0c
            a.jnz(lbl_store);
            a.emit(&[0xf6, 0x87, 0x97, 0x00, 0x00, 0x00, 0x08]); // test byte ptr [rdi + 0x97], 8
            a.jz(lbl_store);

            a.emit(&[0x52, 0x50]); // push rdx; push rax
            a.emit(&[0x48, 0x83, 0xec, 0x20]); // sub rsp, 0x20
            a.emit(&[0xc5, 0xf8, 0x11, 0x04, 0x24]); // vmovups [rsp], xmm0
            a.emit(&[0xc5, 0xf8, 0x11, 0x4c, 0x24, 0x10]); // vmovups [rsp+0x10], xmm1
            a.emit(&[0x48, 0x89, 0xf9]); // mov rcx, rdi
            a.call_rva(helper_rva)?;
            a.emit(&[0xc5, 0xfa, 0x2d, 0xc0]); // vcvtss2si eax, xmm0
            a.emit(&[0xc5, 0xf8, 0x10, 0x4c, 0x24, 0x10]); // vmovups xmm1, [rsp+0x10]
            a.emit(&[0xc5, 0xf8, 0x10, 0x04, 0x24]); // vmovups xmm0, [rsp]
            a.emit(&[0x48, 0x83, 0xc4, 0x20]); // add rsp, 0x20
            a.emit(&[0x5a]); // pop rdx (orig mlod)
            a.emit(&[0x01, 0xd0]); // add eax, edx
            a.emit(&[0x5a]); // pop rdx

            a.bind(lbl_store);
            a.emit(&[0x8b, 0x8e, 0xb4, 0x02, 0x00, 0x00]); // mov ecx, [rsi + 0x2b4]
            a.jmp_rva(0x04f1_41cc)?;
        }
        TreeHandoffStub::SimdCullLoop1 | TreeHandoffStub::SimdCullLoop2 => {
            let is_l1 = kind == TreeHandoffStub::SimdCullLoop1;
            let lbl_done = a.new_label();
            let lbl_restore = a.new_label();
            // Displaced instructions:
            a.emit(&[0xc5, 0xf8, 0x5b, 0xe4]); // vcvtdq2ps xmm4, xmm4
            if is_l1 {
                a.emit(&[0xc4, 0x62, 0x29, 0xa8, 0xd5]); // vfmadd213ps xmm10, xmm10, xmm5
            } else {
                a.emit(&[0xc4, 0x62, 0x21, 0xa8, 0xdd]); // vfmadd213ps xmm11, xmm11, xmm5
            }
            // Fast path: g_tree_eff <= 1.0f -> zero overhead, return immediately.
            a.emit_rip_rva_imm32(&[0x81, 0x3d], RVA_G_TREE_EFF, F32_ONE_BITS)?;
            a.jle(lbl_done);

            // Save 6 GPRs (0x30B) + 0x30B stack locals (xmm0, xmm1, extra[4]) = 0x60B total shift.
            a.emit(&[0x50, 0x51, 0x52, 0x41, 0x50, 0x41, 0x51, 0x41, 0x52]); // push rax,rcx,rdx,r8,r9,r10
            a.emit(&[0x48, 0x83, 0xec, 0x30]); // sub rsp, 0x30
            a.emit(&[0xc5, 0xf8, 0x11, 0x04, 0x24]); // vmovups [rsp+0x00], xmm0
            a.emit(&[0xc5, 0xf8, 0x11, 0x4c, 0x24, 0x10]); // vmovups [rsp+0x10], xmm1
            a.emit(&[0xc5, 0xf8, 0x57, 0xc0]); // vxorps xmm0, xmm0, xmm0
            a.emit(&[0xc5, 0xf8, 0x11, 0x44, 0x24, 0x20]); // vmovups [rsp+0x20], xmm0 (extra[4]=0)

            // Load r10 = element index (r13 for L1, rdx for L2 — both still unmodified!).
            if is_l1 {
                a.emit(&[0x4d, 0x89, 0xea]); // mov r10, r13
            } else {
                a.emit(&[0x49, 0x89, 0xd2]); // mov r10, rdx
            }
            // r8 = CEntity*[] base = [orig_rsp + 0xc0] = [rsp + 0x120]
            a.emit(&[0x4c, 0x8b, 0x84, 0x24, 0x20, 0x01, 0x00, 0x00]); // mov r8, [rsp+0x120]
            a.emit(&[0x4d, 0x85, 0xc0]); // test r8, r8
            a.jz(lbl_restore);
            // r9 = *count ptr = [orig_rsp + 0x88] = [rsp + 0xe8]; r9d = [r9]
            a.emit(&[0x4c, 0x8b, 0x8c, 0x24, 0xe8, 0x00, 0x00, 0x00]); // mov r9, [rsp+0xe8]
            a.emit(&[0x4d, 0x85, 0xc9]); // test r9, r9
            a.jz(lbl_restore);
            a.emit(&[0x45, 0x8b, 0x09]); // mov r9d, dword ptr [r9]

            for lane in 0u8..4 {
                let lbl_skip = a.new_label();
                a.emit(&[0x45, 0x39, 0xca]); // cmp r10d, r9d
                a.jae(lbl_skip);
                a.emit(&[0x4b, 0x8b, 0x0c, 0xd0]); // mov rcx, qword ptr [r8 + r10*8]
                a.emit(&[0x48, 0x85, 0xc9]); // test rcx, rcx
                a.jz(lbl_skip);
                a.emit(&[0x80, 0x79, 0x30, 0x0c]); // cmp byte ptr [rcx + 0x30], 0x0c
                a.jnz(lbl_skip);
                a.emit(&[0xf6, 0x81, 0x97, 0x00, 0x00, 0x00, 0x08]); // test byte ptr [rcx + 0x97], 8
                a.jz(lbl_skip);
                a.call_rva(helper_rva)?;
                a.emit(&[0xc5, 0xfa, 0x11, 0x44, 0x24, 0x20 + lane * 4]); // vmovss [rsp+0x20+lane*4], xmm0
                a.bind(lbl_skip);
                if lane < 3 {
                    a.emit(&[0x49, 0xff, 0xc2]); // inc r10
                }
            }

            // xmm4 += extra[0..3]
            a.emit(&[0xc5, 0xd8, 0x58, 0x64, 0x24, 0x20]); // vaddps xmm4, xmm4, [rsp+0x20]

            a.bind(lbl_restore);
            a.emit(&[0xc5, 0xf8, 0x10, 0x4c, 0x24, 0x10]); // vmovups xmm1, [rsp+0x10]
            a.emit(&[0xc5, 0xf8, 0x10, 0x04, 0x24]); // vmovups xmm0, [rsp+0x00]
            a.emit(&[0x48, 0x83, 0xc4, 0x30]); // add rsp, 0x30
            a.emit(&[0x41, 0x5a, 0x41, 0x59, 0x41, 0x58, 0x5a, 0x59, 0x58]); // pop r10,r9,r8,rdx,rcx,rax

            a.bind(lbl_done);
            a.jmp_rva(if is_l1 { 0x04f2_f329 } else { 0x04f2_fa7c })?;
        }
        TreeHandoffStub::SimdCullAos => {
            let lbl_done = a.new_label();
            let lbl_restore = a.new_label();
            // Displaced instructions:
            a.emit(&[0xc5, 0xf8, 0x5b, 0xc0]); // vcvtdq2ps xmm0, xmm0
            a.emit_rip_rva(&[0xc5, 0xe9, 0xeb, 0x15], RVA_CONST_AOS_VPOR)?; // vpor xmm2, xmm2, [0x0615b3e0]

            a.emit_rip_rva_imm32(&[0x81, 0x3d], RVA_G_TREE_EFF, F32_ONE_BITS)?;
            a.jle(lbl_done);

            // Save 4 GPRs (0x20B) + 0x30B stack locals = 0x50B total shift.
            a.emit(&[0x50, 0x51, 0x52, 0x41, 0x50]); // push rax,rcx,rdx,r8
            a.emit(&[0x48, 0x83, 0xec, 0x30]); // sub rsp, 0x30
            a.emit(&[0xc5, 0xf8, 0x11, 0x04, 0x24]); // vmovups [rsp+0x00], xmm0
            a.emit(&[0xc5, 0xf8, 0x11, 0x4c, 0x24, 0x10]); // vmovups [rsp+0x10], xmm1
            a.emit(&[0xc5, 0xf8, 0x57, 0xc0]); // vxorps xmm0, xmm0, xmm0
            a.emit(&[0xc5, 0xf8, 0x11, 0x44, 0x24, 0x20]); // vmovups [rsp+0x20], xmm0 (extra[4]=0)

            // r8 = gathered CEntity*[4] ptr = [orig_rsp + 0xc0] = [rsp + 0x110]
            a.emit(&[0x4c, 0x8b, 0x84, 0x24, 0x10, 0x01, 0x00, 0x00]); // mov r8, [rsp+0x110]
            a.emit(&[0x4d, 0x85, 0xc0]); // test r8, r8
            a.jz(lbl_restore);

            for lane in 0u8..4 {
                let lbl_skip = a.new_label();
                if lane == 0 {
                    a.emit(&[0x49, 0x8b, 0x08]); // mov rcx, qword ptr [r8]
                } else {
                    a.emit(&[0x49, 0x8b, 0x48, lane * 8]); // mov rcx, qword ptr [r8 + lane*8]
                }
                a.emit(&[0x48, 0x85, 0xc9]); // test rcx, rcx
                a.jz(lbl_skip);
                a.emit(&[0x80, 0x79, 0x30, 0x0c]); // cmp byte ptr [rcx + 0x30], 0x0c
                a.jnz(lbl_skip);
                a.emit(&[0xf6, 0x81, 0x97, 0x00, 0x00, 0x00, 0x08]); // test byte ptr [rcx + 0x97], 8
                a.jz(lbl_skip);
                a.call_rva(helper_rva)?;
                a.emit(&[0xc5, 0xfa, 0x11, 0x44, 0x24, 0x20 + lane * 4]); // vmovss [rsp+0x20+lane*4], xmm0
                a.bind(lbl_skip);
            }

            a.bind(lbl_restore);
            a.emit(&[0xc5, 0xf8, 0x10, 0x4c, 0x24, 0x10]); // vmovups xmm1, [rsp+0x10]
            a.emit(&[0xc5, 0xf8, 0x10, 0x04, 0x24]); // vmovups xmm0, [rsp+0x00]
            a.emit(&[0xc5, 0xf8, 0x58, 0x44, 0x24, 0x20]); // vaddps xmm0, xmm0, [rsp+0x20]
            a.emit(&[0x48, 0x83, 0xc4, 0x30]); // add rsp, 0x30
            a.emit(&[0x41, 0x58, 0x5a, 0x59, 0x58]); // pop r8,rdx,rcx,rax

            a.bind(lbl_done);
            a.jmp_rva(0x04f3_0ec4)?;
        }
        TreeHandoffStub::FineCullSoa
        | TreeHandoffStub::FineCullAos
        | TreeHandoffStub::GetScaledLodDist => {
            let lbl_tail = a.new_label();
            // Fast path: g_tree_eff <= 1.0f -> direct tail-jump to 0x04f2e350.
            a.emit_rip_rva_imm32(&[0x81, 0x3d], RVA_G_TREE_EFF, F32_ONE_BITS)?;
            a.jle(lbl_tail);
            // Load CEntity* into rax.
            match kind {
                TreeHandoffStub::FineCullSoa => {
                    // Caller had CEntity* at [rsp+0xc0]; after `call`, it is at [rsp+0xc8].
                    a.emit(&[0x48, 0x8b, 0x84, 0x24, 0xc8, 0x00, 0x00, 0x00]);
                }
                TreeHandoffStub::FineCullAos => {
                    // Caller had CEntity* at [rsp+0xc8]; after `call`, it is at [rsp+0xd0].
                    a.emit(&[0x48, 0x8b, 0x84, 0x24, 0xd0, 0x00, 0x00, 0x00]);
                }
                TreeHandoffStub::GetScaledLodDist => {
                    // `0x051f90d0` holds CEntity* in `rsi`.
                    a.emit(&[0x48, 0x89, 0xf0]); // mov rax, rsi
                }
                _ => unreachable!(),
            }
            a.emit(&[0x48, 0x85, 0xc0]); // test rax, rax
            a.jz(lbl_tail);
            a.emit(&[0x80, 0x78, 0x30, 0x0c]); // cmp byte ptr [rax + 0x30], 0x0c
            a.jnz(lbl_tail);
            a.emit(&[0xf6, 0x80, 0x97, 0x00, 0x00, 0x00, 0x08]); // test byte ptr [rax + 0x97], 8
            a.jz(lbl_tail);

            // Preserve rcx, rdx (0x04f2e350 reads ecx, dl, r8b, r9b and stack [rsp+0x28..0xa0];
            // no incoming XMM regs). Two pushes shift stack arg [rsp+0x50] -> [rsp+0x60].
            a.emit(&[0x51, 0x52]); // push rcx; push rdx
            a.emit(&[0x48, 0x89, 0xc1]); // mov rcx, rax
            a.call_rva(helper_rva)?;
            a.emit(&[0xc5, 0xfa, 0x58, 0x44, 0x24, 0x60]); // vaddss xmm0, xmm0, [rsp+0x60]
            a.emit(&[0xc5, 0xfa, 0x11, 0x44, 0x24, 0x60]); // vmovss [rsp+0x60], xmm0
            a.emit(&[0x5a, 0x59]); // pop rdx; pop rcx

            a.bind(lbl_tail);
            a.jmp_rva(RVA_CALC_SCALED_LOD)?;
        }
    }
    a.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emits_valid_tree_handoff_helper_and_stubs() {
        let base = 0x0a00_0000_u32;
        let helper = emit_tree_extra_lod_helper(base).expect("tree_extra_lod_helper");
        assert!(helper.len() >= 100 && helper.starts_with(&[0xc5, 0xf8, 0x57, 0xc0]));
        assert_eq!(*helper.last().unwrap(), 0xc3);

        let all_kinds = [
            TreeHandoffStub::GpuBatchMlodPrimary,
            TreeHandoffStub::GpuBatchMlodMerge,
            TreeHandoffStub::SimdCullLoop1,
            TreeHandoffStub::SimdCullLoop2,
            TreeHandoffStub::SimdCullAos,
            TreeHandoffStub::FineCullSoa,
            TreeHandoffStub::FineCullAos,
            TreeHandoffStub::GetScaledLodDist,
        ];
        for (i, kind) in all_kinds.iter().enumerate() {
            let stub = emit_tree_handoff_stub(base + 0x200 + (i as u32) * 0x200, *kind, base)
                .expect("stub");
            assert!(stub.len() >= 30, "stub {kind:?} unexpectedly short");
            assert_eq!(stub[stub.len() - 5], 0xE9, "stub {kind:?} must end with jmp rel32");
        }
        assert_eq!(TREE_HANDOFF_PATCHES.len(), 9);
        assert!(TreeHandoffStub::FineCullSoa.is_call());
        assert!(TreeHandoffStub::FineCullAos.is_call());
        assert!(TreeHandoffStub::GetScaledLodDist.is_call());
        assert!(!TreeHandoffStub::GpuBatchMlodPrimary.is_call());
        assert!(!TreeHandoffStub::SimdCullLoop1.is_call());
    }
}
