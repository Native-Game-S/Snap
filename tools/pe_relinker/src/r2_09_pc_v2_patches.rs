//! Opt-in build-time EXE `.rdata` patch required for R2-09 PC Native v2 `.ttpf` (`ETPF[7]=0x52`).
//!
//! ONLY applied when `pe_relinker --pc-ttpf-v2` is passed (default OFF: active release EXE output
//! stays byte-for-byte identical with zero changes to `assets/gta6pc.exe`).
//!
//! Disassembly & 57-pack layout proof (verified against read-only `game_scarlett_master.exe` v1.0.2.1
//! and R45 full 57-pack audit `build/runs/r45_r209/_meta/audit_summary_rx9070.txt:34-37`):
//! - `.rdata` 32-entry `u32` streaming-level byte-size LUT lives at RVA `0x065352f0` (`file_off = 0x65340f0`).
//! - Sole `.text` RIP-relative reference in the entire executable:
//!   `0x051fb9b5: 48 8d 0d 34 99 33 01` (`lea rcx, [rip + 0x1339934]` -> `0x065352f0`),
//!   inside the ETPF `bit59=1` packed-4 KiB multi-LOD cubemap page-table builder (`0x051fb993..0x051fba7e`).
//! - Slots `0..28` hold the 29 original Xbox level sizes; slots `29..31` (`0x06535364..0x0653536f`)
//!   are unused `0x00000000` entries in retail Xbox `.rdata`.
//! - Across all 57 real `.ttpf` packs (`567` `bit59=1` cubemaps), `448` cubemap levels
//!   (e.g. `64x64x6 m=7 BC7` = `54,800 B` PC linear -> 4 KiB aligned `57,344 B = 0x0000E000`)
//!   require size `57,344 B`, which is absent from `lut[0..28]`.
//! - `cook-ttpf-v2` deterministically allocates `G6T2::pc_lut32[29] = 57344` and encodes index `29`
//!   into `ETPF hi` bits `[21..40]`. Without patching `.rdata 0x06535364 = 57344`, RAGE reads `0`
//!   at `0x051fb9c1`/`0x051fb9d2`/`0x051fb9eb`/`0x051fb9ee` and computes `0` streaming pages!

use crate::{FnPatchSpec, PatchAction};

pub(crate) const RVA_TTPF_4KB_LUT_BASE: u32 = 0x0653_52f0;
pub(crate) const LUT_SLOT_29_INDEX: u32 = 29;
pub(crate) const RVA_TTPF_4KB_LUT_SLOT_29: u32 = RVA_TTPF_4KB_LUT_BASE + LUT_SLOT_29_INDEX * 4;
#[cfg(test)]
pub(crate) const PC_V2_LUT_SLOT_29_BYTES: u32 = 57_344; // 0x0000_E000

pub(crate) const R2_09_PC_V2_PATCHES: &[FnPatchSpec] = &[FnPatchSpec {
    label: "r2_09_ttpf_bit59_lut29_57344",
    phase: "R2-09",
    rva: RVA_TTPF_4KB_LUT_SLOT_29,
    expected: &[0x00, 0x00, 0x00, 0x00],
    action: PatchAction::RawBytes(&[0x00, 0xE0, 0x00, 0x00]),
}];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ResolvedCpuProfile, all_patches, validate_patch_table};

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
        assert_eq!(PC_V2_LUT_SLOT_29_BYTES.to_le_bytes(), [0x00, 0xE0, 0x00, 0x00]);
        assert_eq!(R2_09_PC_V2_PATCHES.len(), 1);

        // Full superset validation (Compat + test_harness + pc_ttpf_v2) passes with zero overlaps / HC-1 violations.
        validate_patch_table().expect("full patch table validation must pass");

        // Default build (pc_ttpf_v2 = false) MUST NOT include the R2-09 PC v2 patch!
        let default_patches = all_patches(ResolvedCpuProfile::NativeZen2, false, false);
        assert!(
            !default_patches
                .iter()
                .any(|p| p.label == "r2_09_ttpf_bit59_lut29_57344"),
            "default pe_relinker patch list must stay untouched"
        );

        // Opt-in build (pc_ttpf_v2 = true) MUST include the exact R2-09 lut[29]=57344 patch!
        let v2_patches = all_patches(ResolvedCpuProfile::NativeZen2, false, true);
        let found = v2_patches
            .iter()
            .find(|p| p.label == "r2_09_ttpf_bit59_lut29_57344")
            .expect("opt-in pc_ttpf_v2 patch list must include lut29 patch");
        assert_eq!(found.rva, 0x0653_5364);
        assert_eq!(found.expected, &[0x00, 0x00, 0x00, 0x00]);

        // Replayable application against exact retail .rdata LUT buffer:
        let mut rdata_lut = [0u8; 128];
        for (i, &v) in RETAIL_XBOX_LUT32.iter().enumerate() {
            rdata_lut[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        apply_raw_patch_in_lut_buf(&mut rdata_lut, found).expect("patch must apply cleanly");

        // Verify ONLY slot 29 changed from 0 -> 57344; slots 0..29 and 30..32 untouched!
        for i in 0..32usize {
            let got = u32::from_le_bytes(rdata_lut[i * 4..i * 4 + 4].try_into().unwrap());
            let exp = if i == 29 {
                PC_V2_LUT_SLOT_29_BYTES
            } else {
                RETAIL_XBOX_LUT32[i]
            };
            assert_eq!(got, exp, "lut[{i}] mismatch");
        }

        // Fail-closed: re-applying on an already-patched / non-zero slot 29 MUST fail!
        assert!(
            apply_raw_patch_in_lut_buf(&mut rdata_lut, found).is_err(),
            "non-zero original bytes at 0x06535364 must be rejected fail-closed"
        );
    }
}
