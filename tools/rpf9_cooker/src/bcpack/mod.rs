// Adapted from bcpack-rs by Ahmet Dedeler (https://github.com/Ahmet-Dedeler/bcpack-rs)
// SPDX-License-Identifier: MIT OR Apache-2.0
// Incorporates MIT-licensed rANS tables/decoder logic from Microsoft silicon-rans
// (https://github.com/microsoft/silicon-rans), BC6H reconstruction from gta6x
// (https://github.com/HolyRoses/gta6-explorer, MIT), and public BC6H layouts from
// bcdec (https://github.com/iOrange/bcdec, MIT/Unlicense).
// See tools/rpf9_cooker/THIRD_PARTY_NOTICES.txt for full license texts.

//! Clean-room Xbox Series BCPack (BC1, BC3, BC4, BC5, BC6H, BC7) decoder.

mod bc1;
mod bc6h;
mod bc6h_layout;
mod bc7;
mod bcn;
mod format;
mod presets;
mod rans;
mod rans_tables;

pub use rans::DecodeError as Error;

/// Pre-built read-only BCPack preset histories and rank tables for all six codecs.
pub struct Tables {
    bc1: bc1::Bc1Tables,
    bc3: bcn::BcnTables,
    bc4: bcn::BcnTables,
    bc5: bcn::BcnTables,
    bc6h: bc6h::Bc6hTables,
    bc7: bc7::Bc7Tables,
}

impl Tables {
    /// Builds the bundled BCPack reconstruction tables from embedded MIT/Apache-2.0 constants.
    pub fn builtin() -> Result<Self, Error> {
        Ok(Self {
            bc1: bc1::Bc1Tables::builtin(),
            bc3: bcn::BcnTables::builtin_bc3(),
            bc4: bcn::BcnTables::builtin_bc4(),
            bc5: bcn::BcnTables::builtin_bc5(),
            bc6h: bc6h::Bc6hTables::builtin(),
            bc7: bc7::Bc7Tables::builtin(),
        })
    }
}

/// Decodes a BCPack compressed chunk (`bc` in `{1, 3, 4, 5, 6, 7}`) from `src` into `dst`.
pub fn decode(bc: u8, src: &[u8], dst: &mut [u8], tables: &Tables) -> Result<(), Error> {
    match bc {
        1 => bc1::decode_into(src, dst, &tables.bc1),
        3 => bcn::decode_into(src, dst, &tables.bc3),
        4 => bcn::decode_into(src, dst, &tables.bc4),
        5 => bcn::decode_into(src, dst, &tables.bc5),
        6 => bc6h::decode_into(src, dst, &tables.bc6h),
        7 => bc7::decode_into(src, dst, &tables.bc7),
        _ => Err(Error::Invalid(format!("unsupported BCPack codec BC{bc}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_tables_build_and_validate() {
        let tables = Tables::builtin().expect("builtin tables");
        let valid_controls = tables.bc7.control.iter().filter(|c| c.is_some()).count();
        assert_eq!(valid_controls, 285);
    }

    #[test]
    fn rans_reciprocal_inverse_matches_forward_for_all_models() {
        for eab in 0..9u8 {
            for q in 0..16u8 {
                let m = rans::model(eab, q);
                for cf in 0..=0xFFFFu32 {
                    let s = m.inverse_exact(cf as u16);
                    let (f, c) = m.forward(s);
                    assert!(
                        cf == 0 || (c <= cf && cf < c + f),
                        "eab={eab} q={q} cf={cf} sym={s} f={f} c={c}"
                    );
                }
            }
        }
    }

    #[test]
    fn format_bit_helpers_roundtrip() {
        for b in 0..=255u8 {
            let (e, o) = format::deinterleave(b);
            assert_eq!(format::interleave(e, o), b);
        }
        assert_eq!(format::unzigzag(0), 0);
        assert_eq!(format::unzigzag(1), -1);
        assert_eq!(format::unzigzag(2), 1);
        assert_eq!(format::unzigzag(3), -2);
        assert_eq!(format::source(5, 0), format::Source::Zero);
        assert_eq!(format::source(5, 5), format::Source::Block(0));
        assert_eq!(format::source(5, 6), format::Source::Dictionary(0));
    }

    #[test]
    fn malformed_and_noise_inputs_fail_without_panicking() {
        let tables = Tables::builtin().unwrap();
        let mut dst = [0u8; 64];
        assert!(decode(2, &[0u8; 16], &mut dst, &tables).is_err());
        for bc in [1u8, 3, 4, 5, 6, 7] {
            assert!(decode(bc, &[], &mut dst, &tables).is_err());
            assert!(decode(bc, &[0xFF; 32], &mut dst, &tables).is_err());
            assert!(decode(bc, &[0x00; 17], &mut dst[..7], &tables).is_err());
            let noise: Vec<u8> = (0..128).map(|i| ((i * 73 + 19) & 0xFF) as u8).collect();
            let _ = decode(bc, &noise, &mut dst, &tables);
        }
    }
}
