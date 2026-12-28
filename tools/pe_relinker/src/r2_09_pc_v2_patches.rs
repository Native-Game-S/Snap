//! Build-time EXE `.rdata` patch required for R2-09 PC Native v2 `.ttpf` (`ETPF[7]=0x52`).
//!
//! Enabled by default (`--pc-ttpf-v2`, default ON) for PC Native v2 `.ttpf` deployment.
//!
//! Disassembly & 57-pack layout proof (verified against read-only `game_scarlett_master.exe` v1.0.2.1
//! and R45 full 57-pack audit `build/runs/r45_r209/_meta/audit_summary_rx9070.txt:34-37`):
//! - `.rdata` 32-entry `u32` streaming-level byte-size LUT lives at RVA `0x065352f0` (`file_off = 0x65340f0`).
//! - Sole `.text` RIP-relative reference in the entire executable:
//!   `0x051fb9b5: 48 8d 0d 34 99 33 01` (`lea rcx, [rip + 0x1339934]` -> `0x065352f0`),
//!   inside the ETPF 4 KiB LUT page-table builder (`0x051fb993..0x051fba7e`, used by BOTH
//!   `267,300` Cat D `bit59=0 has_lut=1` multi-level 2D streaming textures AND `567` Cat B
//!   `bit59=1` packed multi-LOD cubemaps).
//! - Slots `0..28` hold the 29 original Xbox level sizes; slots `29..31` (`0x06535364..0x0653536f`)
//!   are unused `0x00000000` entries in retail Xbox `.rdata`.
//! - Across all 57 real `.ttpf` packs (`357,115` textures):
//!   - All `567` Cat B (`bit59=1`) cubemap levels map via `pc_v2_bit59_lut_ceil` into existing
//!     slots `1..28` (preserving strict 64 KiB alignment for every level `>= 0x18001`).
//!   - All `267,300` Cat D (`bit59=0 has_lut=1`) coarsest-first 4 KiB streaming levels fit with
//!     EXACT byte equality into `PC_V2_GLOBAL_LUT32` once slots `29..31` are populated with:
//!     - `lut[29] = 36,864`  (`0x0000_9000`, 36 KiB — 9 BC1 `64x512`/`256x512` tail levels),
//!     - `lut[30] = 61,440`  (`0x0000_F000`, 60 KiB — 1 R8 `64x256` tail level),
//!     - `lut[31] = 126,976` (`0x0001_F000`, 124 KiB — 1 R8 `128x512` tail level).
//! - Every `.ttpf` pack writes this identical global `PC_V2_GLOBAL_LUT32` into `G6T2::pc_lut32`,
//!   eliminating per-pack LUT drift completely.

use crate::{FnPatchSpec, PatchAction};

pub(crate) const RVA_TTPF_4KB_LUT_BASE: u32 = 0x0653_52f0;
pub(crate) const LUT_SLOT_29_INDEX: u32 = 29;
pub(crate) const RVA_TTPF_4KB_LUT_SLOT_29: u32 = RVA_TTPF_4KB_LUT_BASE + LUT_SLOT_29_INDEX * 4;
#[cfg(test)]
pub(crate) const PC_V2_LUT_SLOT_29_BYTES: u32 = 36_864; // 0x0000_9000
#[cfg(test)]
pub(crate) const PC_V2_LUT_SLOT_30_BYTES: u32 = 61_440; // 0x0000_F000
#[cfg(test)]
pub(crate) const PC_V2_LUT_SLOT_31_BYTES: u32 = 126_976; // 0x0001_F000

pub(crate) const R2_09_PC_V2_PATCHES: &[FnPatchSpec] = &[FnPatchSpec {
    label: "r2_09_ttpf_4kb_lut29_31_global",
    phase: "R2-09",
    rva: RVA_TTPF_4KB_LUT_SLOT_29,
    expected: &[
        0x00, 0x00, 0x00, 0x00, // slot 29
        0x00, 0x00, 0x00, 0x00, // slot 30
        0x00, 0x00, 0x00, 0x00, // slot 31
    ],
    action: PatchAction::RawBytes(&[
        0x00, 0x90, 0x00, 0x00, // slot 29 = 36,864  (0x00009000)
        0x00, 0xF0, 0x00, 0x00, // slot 30 = 61,440  (0x0000F000)
        0x00, 0xF0, 0x01, 0x00, // slot 31 = 126,976 (0x0001F000)
    ]),
}];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cli, ResolvedCpuProfile, all_patches, validate_patch_table};
    use clap::Parser;

    /// Exact 32-entry retail Xbox `.rdata 0x065352f0` LUT values (verified against original EXE).
    const RETAIL_XBOX_LUT32: [u32; 32] = [
        0, 4096, 8192, 12288, 16384, 20480, 24576, 28672, 32768, 45056, 49152, 65536, 98304,
        131072, 196608, 262144, 524288, 1048576, 2097152, 4194304, 90112, 73728, 327680, 393216,
        589824, 786432, 1114112, 1572864, 2162688, 0, 0, 0,
    ];

    fn apply_raw_patch_in_lut_buf(buf: &mut [u8; 128], p: &FnPatchSpec) -> Result<(), String> {
        let rel = p
            .rva
            .checked_sub(RVA_TTPF_4KB_LUT_BASE)
            .ok_or_else(|| format!("patch RVA {:#x} below LUT base", p.rva))? as usize;
        let end = rel + p.expected.len();
        if end > buf.len() {
            return Err(format!("patch end {end} > LUT len {}", buf.len()));
        }
        if &buf[rel..end] != p.expected {
            return Err(format!(
                "expected bytes mismatch at {:#x}: got {:02x?}, expected {:02x?}",
                p.rva,
                &buf[rel..end],
                p.expected
            ));
        }
        let PatchAction::RawBytes(rep) = p.action else {
            return Err("expected RawBytes action".to_string());
        };
        buf[rel..end].copy_from_slice(rep);
        Ok(())
    }

    #[test]
    fn r53_pe_relinker_lut29_patch_spec_and_opt_in_gating() {
        assert_eq!(RVA_TTPF_4KB_LUT_SLOT_29, 0x0653_5364);
        assert_eq!(PC_V2_LUT_SLOT_29_BYTES.to_le_bytes(), [0x00, 0x90, 0x00, 0x00]);
        assert_eq!(PC_V2_LUT_SLOT_30_BYTES.to_le_bytes(), [0x00, 0xF0, 0x00, 0x00]);
        assert_eq!(PC_V2_LUT_SLOT_31_BYTES.to_le_bytes(), [0x00, 0xF0, 0x01, 0x00]);
        assert_eq!(R2_09_PC_V2_PATCHES.len(), 1);

        // Full superset validation (Compat + test_harness + pc_ttpf_v2) passes with zero overlaps / HC-1 violations.
        validate_patch_table().expect("full patch table validation must pass");

        // CLI default MUST enable pc_ttpf_v2 = true!
        let default_cli = Cli::try_parse_from(["pe_relinker"]).expect("default CLI parse");
        assert!(default_cli.pc_ttpf_v2, "pe_relinker must enable pc_ttpf_v2 by default");

        // Explicit opt-out (pc_ttpf_v2 = false) omits the R2-09 PC v2 patch.
        let opt_out_patches = all_patches(ResolvedCpuProfile::NativeZen2, false, false);
        assert!(
            !opt_out_patches
                .iter()
                .any(|p| p.label == "r2_09_ttpf_4kb_lut29_31_global"),
            "opt-out pc_ttpf_v2=false patch list must omit lut29..31 patch"
        );

        // Default build (pc_ttpf_v2 = true) MUST include the exact R2-09 lut[29..31] patch!
        let v2_patches = all_patches(ResolvedCpuProfile::NativeZen2, false, true);
        let found = v2_patches
            .iter()
            .find(|p| p.label == "r2_09_ttpf_4kb_lut29_31_global")
            .expect("default pc_ttpf_v2 patch list must include lut29..31 patch");
        assert_eq!(found.rva, 0x0653_5364);
        assert_eq!(found.expected, &[0u8; 12]);

        // Replayable application against exact retail .rdata LUT buffer:
        let mut rdata_lut = [0u8; 128];
        for (i, &v) in RETAIL_XBOX_LUT32.iter().enumerate() {
            rdata_lut[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        apply_raw_patch_in_lut_buf(&mut rdata_lut, found).expect("patch must apply cleanly");

        // Verify slots 0..29 untouched and slots 29..32 patched to [36864, 61440, 126976]!
        for i in 0..32usize {
            let got = u32::from_le_bytes(rdata_lut[i * 4..i * 4 + 4].try_into().unwrap());
            let exp = match i {
                29 => PC_V2_LUT_SLOT_29_BYTES,
                30 => PC_V2_LUT_SLOT_30_BYTES,
                31 => PC_V2_LUT_SLOT_31_BYTES,
                _ => RETAIL_XBOX_LUT32[i],
            };
            assert_eq!(got, exp, "lut[{i}] mismatch");
        }

        // Fail-closed: re-applying on an already-patched / non-zero slot 29..31 MUST fail!
        assert!(
            apply_raw_patch_in_lut_buf(&mut rdata_lut, found).is_err(),
            "non-zero original bytes at 0x06535364..0x06535370 must be rejected fail-closed"
        );
    }
}
