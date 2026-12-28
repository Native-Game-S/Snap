//! BUG #30: Native PC EXE fix for `rt_local_shadows >= 1` (`8x8` tile shadow blocks).
//!
//! Root cause (proven by live RX 9070 readback + DXIL + `doomsday.exe` disassembly):
//! - At `0x05b28127`, when `CSettings.rt_local_shadows != 0`, the original Xbox binary sets
//!   both `g_bRTLocalShadows` (`0x08d59c28 = 1`) and `g_bRTConstantCostShadows` (`0x08d59c29 = 1`)
//!   plus `g_bRTHairShadowMask` (`0x08d7aae0 = 1`).
//! - When `g_bRTConstantCostShadows == 1`, `CS_TraceShadowRays_{Eighth,Quarter,Half,FullAdaptive}`
//!   and `CS_DenoiseShadowMaskPoissonDisc` pack each `8x8` packed-tile pixel in `out_atlas`
//!   (`0x08d42090[frame_idx]`, `4096x4608 R8_UINT`) as `(penumbra_2bit << 6) | floor(sqrt(s) * 63 + 0.5)`.
//! - `0x050d0960` binds that `out_atlas` directly to `TL_PS` global slot `+4640`, and `0x035d8d97`
//!   sets bit 2 (`0x04`) of `ShadowMaskCB[136]`. However, none of the 240 `TL_PS_*` shaders in
//!   `shaders.rpf` (e.g. `4cdfe4d8` `TL_PS_PBR_MATERIAL_STANDARD` L3218-3239, `46545633`
//!   `TL_PS_PBR_MATERIAL_EYE` L5026-5045) test bit 2 or decode `((b & 63) / 63.0)^2`; they decode
//!   `t+4640` exclusively as linear `float(b) / 255.0` (or 4-bit `nibble / 15.0`).
//! - Consequently, packed `8x8` tiles with `penumbra in 0..2` darken lit pixels to `0.25..0.75`
//!   and `penumbra == 3` brightens shadowed pixels to `>= 0.753`, creating glaring `8x8` blocks
//!   adjacent to uniform `tile_hdr == 0 / 255` tiles.
//!
//! Pure native fix:
//! - Keep `g_bRTLocalShadows (0x08d59c28) = 1` so the engine executes its complete, format-consistent
//!   RT local shadows pipeline (`CS_GenerateShadowMasks_Raytraced*` -> `CS_TraceShadowRays_Fullres` /
//!   `CS_TraceShadowRays_Checkerboard` -> `CS_DenoiseShadowMask`), which outputs `0..255` linear
//!   (or 4-bit packed `0..15`) matching every material/lighting shader in `shaders.rpf`.
//! - Skip setting `g_bRTConstantCostShadows (0x08d59c29)` (already cleared to `0` at `0x05b28134`)
//!   and explicitly clear `g_bRTHairShadowMask (0x08d7aae0 = cl == 0)` since the separate hair
//!   shadowmask pass (`0x014280d9`) is only dispatched when `g_bRTConstantCostShadows == 1`.
//! - When `rt_local_shadows == 0` (Xbox Series X default), `0x05b2813a` does not branch here:
//!   zero behavior change on default settings.

use crate::{FnPatchSpec, PatchAction};

/// `0x05b2814d..0x05b28159`:
/// ```asm
/// 05b2814d: 88 05 d6 1a 23 03   mov byte ptr [rip + 0x03231ad6], al ; [0x08d59c29] = 1
/// 05b28153: 88 05 87 29 25 03   mov byte ptr [rip + 0x03252987], al ; [0x08d7aae0] = 1
/// ```
const ORIG_SET_CONST_COST_AND_HAIR: &[u8; 12] = &[
    0x88, 0x05, 0xd6, 0x1a, 0x23, 0x03, // mov [0x08d59c29], al
    0x88, 0x05, 0x87, 0x29, 0x25, 0x03, // mov [0x08d7aae0], al
];

/// Replacement (`cl == 0` from `0x05b28125: xor ecx, ecx`):
/// ```asm
/// 05b2814d: 90 90 90 90 90 90   nop x6                              ; keep [0x08d59c29] == 0
/// 05b28153: 88 0d 87 29 25 03   mov byte ptr [rip + 0x03252987], cl ; [0x08d7aae0] = 0
/// ```
const PATCH_CLEAR_CONST_COST_AND_HAIR: &[u8; 12] = &[
    0x90, 0x90, 0x90, 0x90, 0x90, 0x90, // 6x nop
    0x88, 0x0d, 0x87, 0x29, 0x25, 0x03, // mov [0x08d7aae0], cl (cl == 0)
];

pub(crate) const RT_LOCAL_SHADOWS_PATCHES: &[FnPatchSpec] = &[FnPatchSpec {
    label: "rt_local_shadows_disable_constcost_05b2814d",
    phase: "RTLocalShadows",
    rva: 0x05b2_814d,
    expected: ORIG_SET_CONST_COST_AND_HAIR,
    action: PatchAction::RawBytes(PATCH_CLEAR_CONST_COST_AND_HAIR),
}];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rt_local_shadows_patch_preserves_length_and_rip_target() {
        assert_eq!(ORIG_SET_CONST_COST_AND_HAIR.len(), 12);
        assert_eq!(PATCH_CLEAR_CONST_COST_AND_HAIR.len(), 12);
        // Verify first 6 bytes are NOPs
        assert_eq!(&PATCH_CLEAR_CONST_COST_AND_HAIR[0..6], &[0x90; 6]);
        // Verify second 6 bytes preserve `mov [rip+disp32], cl` targeting 0x08d7aae0
        assert_eq!(PATCH_CLEAR_CONST_COST_AND_HAIR[6], 0x88);
        assert_eq!(PATCH_CLEAR_CONST_COST_AND_HAIR[7], 0x0d); // ModRM: reg=CL(1), [rip+disp32]
        let disp = i32::from_le_bytes(
            PATCH_CLEAR_CONST_COST_AND_HAIR[8..12].try_into().unwrap(),
        );
        let next_rip = 0x05b2_8153i64 + 6;
        assert_eq!(next_rip + i64::from(disp), 0x08d7_aae0);
        // Verify original first instruction targeted 0x08d59c29
        let orig_disp0 = i32::from_le_bytes(
            ORIG_SET_CONST_COST_AND_HAIR[2..6].try_into().unwrap(),
        );
        assert_eq!(0x05b2_814di64 + 6 + i64::from(orig_disp0), 0x08d5_9c29);
    }
}
