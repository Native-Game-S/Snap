//! Pure x86-64 `.gta6pc` build-time helper for `StrandMeshHair` Path B (`0x02bd_3b5b`)
//! raw render-bone `M_frame` fallback (`r12b & 0x80 == 0` in `smh_build_inst` `0x02bd_3820`).
//!
//! On Path A (`r12b & 0x80 != 0`), `CPedHair::Update` (`0x0429_d220 -> 0x053d_94f0 -> 0x051e_e350`)
//! writes both `M_frame` (`+0x50..+0x7f`) and `f16(dt)` (`+0x8c`) to `parent_158`, which
//! `0x02bd_3998` copies into `smh_inst[+0x00..+0x2f]` and `smh_inst[+0x3c]`.
//!
//! On Path B (`r12b & 0x80 == 0`), `parent_158` was not updated before this render frame, so
//! `0x02bd_39a9..0x02bd_3b5b` recomputes `M_frame` directly from raw render-bone matrices
//! `[rdi + 0x70..0xe0]` (whose delta spans `fwTimer::sm_fTimeStep` at `[0x0abb_ef4c]`),
//! overwriting `smh_inst[+0x00..+0x2f]` via `call 0x0509_ead0` while previously leaving
//! `smh_inst[+0x3c]` with the stale `parent_158[+0x8c]` `f16(dt)`.
//!
//! This 31-byte leaf stub calls `0x0509_ead0`, converts `[0x0abb_ef4c]` (`dt_game`) to IEEE-754
//! binary16 (round-to-nearest-even), stores it in `word ptr [rsi + 0x3c]`, and jumps to
//! `0x02bd_3bae` — guaranteeing `(M_frame, smh_inst[+0x3c])` Galilean consistency across both
//! Path A and Path B with zero runtime DLL calls or hooks.

use anyhow::{Result, bail};

const RVA_FN_COPY_MFRAME_48B: u32 = 0x0509_ead0;
const RVA_FWTIMER_DT_GAME: u32 = 0x0abb_ef4c;
const RVA_SMH_PATH_B_RESUME: u32 = 0x02bd_3bae;

fn disp32(from_next: u32, target: u32) -> Result<[u8; 4]> {
    let d = i64::from(target) - i64::from(from_next);
    if d < i64::from(i32::MIN) || d > i64::from(i32::MAX) {
        bail!("smh_path_b_dt_sync disp32 out of range: {from_next:#x} -> {target:#x}");
    }
    Ok((d as i32).to_le_bytes())
}

pub(crate) fn emit_smh_path_b_dt_sync_stub(base_rva: u32) -> Result<Vec<u8>> {
    let mut code = Vec::with_capacity(32);

    // 1. `call 0x0509_ead0` (5B): copies 48B Path B `M_frame` from `[rdx]` into `[rcx]` (`[rsi]`)
    //    and runs `vzeroupper`, leaving `rsi = smh_inst` intact and `xmm0` scratch.
    code.push(0xE8);
    let next_after_call = base_rva + (code.len() as u32) + 4;
    code.extend_from_slice(&disp32(next_after_call, RVA_FN_COPY_MFRAME_48B)?);

    // 2. `vmovss xmm0, dword ptr [rip + disp32(0x0abb_ef4c)]` (8B): load `dt_game`.
    code.extend_from_slice(&[0xC5, 0xFA, 0x10, 0x05]);
    let next_after_load = base_rva + (code.len() as u32) + 4;
    code.extend_from_slice(&disp32(next_after_load, RVA_FWTIMER_DT_GAME)?);

    // 3. `vcvtps2ph xmm0, xmm0, 0` (6B): convert `f32 -> f16` (round-to-nearest-even).
    code.extend_from_slice(&[0xC4, 0xE3, 0x79, 0x1D, 0xC0, 0x00]);

    // 4. `vpextrw word ptr [rsi + 0x3c], xmm0, 0` (7B): synchronize `smh_inst[+0x3c]`.
    code.extend_from_slice(&[0xC4, 0xE3, 0x79, 0x15, 0x46, 0x3C, 0x00]);

    // 5. `jmp 0x02bd_3bae` (5B): resume after Path B (`0x02bd_3b60: jmp 0x02bd_3bae`).
    code.push(0xE9);
    let next_after_jmp = base_rva + (code.len() as u32) + 4;
    code.extend_from_slice(&disp32(next_after_jmp, RVA_SMH_PATH_B_RESUME)?);

    debug_assert_eq!(code.len(), 31);
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stub_encoding_and_rip_targets_are_exact() {
        let base = 0x0010_0000u32;
        let stub = emit_smh_path_b_dt_sync_stub(base).unwrap();
        assert_eq!(stub.len(), 31);

        assert_eq!(stub[0], 0xE8);
        let call_rel = i32::from_le_bytes(stub[1..5].try_into().unwrap());
        assert_eq!(((base + 5) as i64 + call_rel as i64) as u32, RVA_FN_COPY_MFRAME_48B);

        assert_eq!(&stub[5..9], &[0xC5, 0xFA, 0x10, 0x05]);
        let load_rel = i32::from_le_bytes(stub[9..13].try_into().unwrap());
        assert_eq!(((base + 13) as i64 + load_rel as i64) as u32, RVA_FWTIMER_DT_GAME);

        assert_eq!(&stub[13..19], &[0xC4, 0xE3, 0x79, 0x1D, 0xC0, 0x00]);
        assert_eq!(&stub[19..26], &[0xC4, 0xE3, 0x79, 0x15, 0x46, 0x3C, 0x00]);

        assert_eq!(stub[26], 0xE9);
        let jmp_rel = i32::from_le_bytes(stub[27..31].try_into().unwrap());
        assert_eq!(((base + 31) as i64 + jmp_rel as i64) as u32, RVA_SMH_PATH_B_RESUME);
    }
}
