//! Static PE Export Directory + ASLR `DIR64` Base Relocation emission for the
//! bundled Microsoft Direct3D 12 Agility SDK (`D3D12SDKVersion` & `D3D12SDKPath`).
//!
//! Per Microsoft Agility SDK ABI:
//! - `D3D12SDKVersion` is an exported `DWORD` (`u32`) encoding the SDK version (`621` for 1.621.0).
//! - `D3D12SDKPath` is an exported `const char*` (8-byte VA on PE32+, relocated via
//!   `IMAGE_REL_BASED_DIR64` when `DYNAMIC_BASE` / `.reloc` is present) pointing to a
//!   NUL-terminated UTF-8 path relative to the EXE directory with trailing backslash (`.\d3d12\`).
//! - Existing exports (such as `__XMemAllocationHooks__` at ordinal 1) are preserved verbatim,
//!   `AddressOfNames` is sorted in strict ASCII lexicographical order for `GetProcAddress`,
//!   and exported data RVAs are placed strictly outside `[ExportDirRVA, ExportDirRVA + ExportDirSize)`
//!   so the PE loader never misinterprets them as forwarder strings.

use anyhow::{Context, Result, bail};

use crate::{Section, read_cstr, read_u16, read_u32, rva_to_off, write_u16, write_u32};

/// Microsoft.Direct3D.D3D12 1.621.0 (`D3D12Core.dll` exported `D3D12SDKVersion = 621`).
pub const D3D12_AGILITY_SDK_VERSION: u32 = 621;
/// Relative UTF-8 path from `assets\doomsday.exe` to `assets\d3d12\D3D12Core.dll` (trailing `\`).
pub const D3D12_AGILITY_SDK_PATH: &[u8] = b".\\d3d12\\\0";
const EXPORT_MODULE_NAME: &[u8] = b"doomsday.exe\0";

const IMAGE_DLLCHARACTERISTICS_DYNAMIC_BASE: u16 = 0x0040;
const IMAGE_REL_BASED_DIR64: u16 = 10;

#[derive(Debug, Clone, Copy)]
pub struct AgilityExportSummary {
    pub export_dir_rva: u32,
    pub export_dir_size: u32,
    pub num_functions: u32,
    pub num_names: u32,
    pub sdk_ver_rva: u32,
    pub sdk_path_ptr_rva: u32,
    pub sdk_path_str_rva: u32,
    pub reloc_in_place: bool,
    pub reloc_dir_rva: u32,
    pub reloc_dir_size: u32,
}

fn read_u64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

fn push_bytes(sec_buf: &mut Vec<u8>, new_sec_rva: u32, data: &[u8], align: usize) -> u32 {
    while sec_buf.len() % align != 0 {
        sec_buf.push(0);
    }
    let rva = new_sec_rva + sec_buf.len() as u32;
    sec_buf.extend_from_slice(data);
    rva
}

/// Emits `D3D12SDKVersion` & `D3D12SDKPath` data exports, rebuilds `IMAGE_EXPORT_DIRECTORY`
/// inside `sec_buf` (preserving all existing exports), and appends a `DIR64` base relocation
/// entry for `D3D12SDKPath`'s 64-bit string pointer so ASLR relocates it cleanly.
pub fn emit_agility_sdk_exports(
    pe: &mut [u8],
    opt_off: usize,
    sec_tbl_off: usize,
    sections: &[Section],
    new_sec_rva: u32,
    sec_buf: &mut Vec<u8>,
) -> Result<AgilityExportSummary> {
    let image_base = read_u64(pe, opt_off + 24);
    let dll_chars = read_u16(pe, opt_off + 70);

    // 1. Parse existing IMAGE_EXPORT_DIRECTORY (DataDirectory[0]) if present.
    let dd_export_off = opt_off + 112;
    let orig_exp_rva = read_u32(pe, dd_export_off);
    let orig_exp_size = read_u32(pe, dd_export_off + 4);

    let mut orig_base = 1u32;
    let mut funcs: Vec<u32> = Vec::new();
    let mut named: Vec<(String, u16)> = Vec::new();

    if orig_exp_rva != 0 && orig_exp_size >= 40 {
        let exp_off = rva_to_off(sections, orig_exp_rva)
            .context("existing export directory RVA unmapped")?;
        orig_base = read_u32(pe, exp_off + 16);
        let orig_num_funcs = read_u32(pe, exp_off + 20) as usize;
        let orig_num_names = read_u32(pe, exp_off + 24) as usize;
        let orig_aof_rva = read_u32(pe, exp_off + 28);
        let orig_aon_rva = read_u32(pe, exp_off + 32);
        let orig_aono_rva = read_u32(pe, exp_off + 36);

        if orig_num_funcs > 0 {
            let aof_off = rva_to_off(sections, orig_aof_rva)
                .context("existing AddressOfFunctions RVA unmapped")?;
            for i in 0..orig_num_funcs {
                let fn_rva = read_u32(pe, aof_off + i * 4);
                if fn_rva >= orig_exp_rva && fn_rva < orig_exp_rva.saturating_add(orig_exp_size) {
                    bail!(
                        "existing export ordinal {} is a forwarder RVA ({fn_rva:#x}); unsupported",
                        orig_base + i as u32
                    );
                }
                funcs.push(fn_rva);
            }
        }
        if orig_num_names > 0 {
            let aon_off = rva_to_off(sections, orig_aon_rva)
                .context("existing AddressOfNames RVA unmapped")?;
            let aono_off = rva_to_off(sections, orig_aono_rva)
                .context("existing AddressOfNameOrdinals RVA unmapped")?;
            for i in 0..orig_num_names {
                let name_rva = read_u32(pe, aon_off + i * 4);
                let name_off = rva_to_off(sections, name_rva)
                    .with_context(|| format!("existing export name[{i}] RVA {name_rva:#x} unmapped"))?;
                let sym_name = read_cstr(pe, name_off);
                let ord_idx = read_u16(pe, aono_off + i * 2);
                if sym_name == "D3D12SDKVersion" || sym_name == "D3D12SDKPath" {
                    bail!("input PE already exports '{sym_name}'");
                }
                named.push((sym_name, ord_idx));
            }
        }
    }

    // 2. Emit Agility SDK data items BEFORE IMAGE_EXPORT_DIRECTORY so their RVAs are
    //    strictly outside [export_dir_rva, export_dir_rva + export_dir_size) (never forwarders).
    let sdk_ver_rva = push_bytes(
        sec_buf,
        new_sec_rva,
        &D3D12_AGILITY_SDK_VERSION.to_le_bytes(),
        4,
    );
    let sdk_path_str_rva = push_bytes(sec_buf, new_sec_rva, D3D12_AGILITY_SDK_PATH, 4);
    let sdk_path_va = image_base
        .checked_add(u64::from(sdk_path_str_rva))
        .context("D3D12SDKPath VA overflow")?;
    let sdk_path_ptr_rva = push_bytes(sec_buf, new_sec_rva, &sdk_path_va.to_le_bytes(), 8);
    anyhow::ensure!(
        (sdk_path_ptr_rva & 0xFFF) <= 0xFF8,
        "D3D12SDKPath pointer RVA {sdk_path_ptr_rva:#x} crosses 4KB page boundary"
    );

    // 3. Append new export entries and sort name table by ASCII byte order (PE spec requirement).
    let path_ord_idx = u16::try_from(funcs.len()).context("export function count overflow")?;
    funcs.push(sdk_path_ptr_rva);
    let ver_ord_idx = u16::try_from(funcs.len()).context("export function count overflow")?;
    funcs.push(sdk_ver_rva);

    named.push(("D3D12SDKPath".to_string(), path_ord_idx));
    named.push(("D3D12SDKVersion".to_string(), ver_ord_idx));
    named.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));

    // 4. Emit IMAGE_EXPORT_DIRECTORY + AddressOfFunctions + AddressOfNames + AddressOfNameOrdinals + strings.
    let export_dir_rva = push_bytes(sec_buf, new_sec_rva, &[0u8; 40], 4);
    let export_dir_off = (export_dir_rva - new_sec_rva) as usize;

    let mut aof_bytes = Vec::with_capacity(funcs.len() * 4);
    for &fn_rva in &funcs {
        aof_bytes.extend_from_slice(&fn_rva.to_le_bytes());
    }
    let aof_rva = push_bytes(sec_buf, new_sec_rva, &aof_bytes, 4);

    let aon_rva = push_bytes(sec_buf, new_sec_rva, &vec![0u8; named.len() * 4], 4);
    let aon_off = (aon_rva - new_sec_rva) as usize;

    let mut aono_bytes = Vec::with_capacity(named.len() * 2);
    for &(_, ord_idx) in &named {
        aono_bytes.extend_from_slice(&ord_idx.to_le_bytes());
    }
    let aono_rva = push_bytes(sec_buf, new_sec_rva, &aono_bytes, 2);

    let exp_name_rva = push_bytes(sec_buf, new_sec_rva, EXPORT_MODULE_NAME, 1);
    for (idx, (sym_name, _)) in named.iter().enumerate() {
        let mut sbytes = Vec::with_capacity(sym_name.len() + 1);
        sbytes.extend_from_slice(sym_name.as_bytes());
        sbytes.push(0);
        let sym_rva = push_bytes(sec_buf, new_sec_rva, &sbytes, 1);
        write_u32(sec_buf, aon_off + idx * 4, sym_rva);
    }

    let export_dir_size = (new_sec_rva + sec_buf.len() as u32) - export_dir_rva;
    anyhow::ensure!(
        sdk_ver_rva < export_dir_rva && sdk_path_ptr_rva < export_dir_rva,
        "exported Agility SDK data RVA overlapped export directory range"
    );

    write_u32(sec_buf, export_dir_off, 0); // Characteristics
    write_u32(sec_buf, export_dir_off + 4, 0); // TimeDateStamp (0 for deterministic 2-pass)
    write_u16(sec_buf, export_dir_off + 8, 0); // MajorVersion
    write_u16(sec_buf, export_dir_off + 10, 0); // MinorVersion
    write_u32(sec_buf, export_dir_off + 12, exp_name_rva); // Name
    write_u32(sec_buf, export_dir_off + 16, orig_base); // Base
    write_u32(sec_buf, export_dir_off + 20, funcs.len() as u32); // NumberOfFunctions
    write_u32(sec_buf, export_dir_off + 24, named.len() as u32); // NumberOfNames
    write_u32(sec_buf, export_dir_off + 28, aof_rva); // AddressOfFunctions
    write_u32(sec_buf, export_dir_off + 32, aon_rva); // AddressOfNames
    write_u32(sec_buf, export_dir_off + 36, aono_rva); // AddressOfNameOrdinals

    write_u32(pe, dd_export_off, export_dir_rva);
    write_u32(pe, dd_export_off + 4, export_dir_size);

    // 5. Emit IMAGE_REL_BASED_DIR64 base relocation for `D3D12SDKPath` (8-byte VA pointer).
    let dd_reloc_off = opt_off + 112 + 5 * 8;
    let orig_reloc_rva = read_u32(pe, dd_reloc_off);
    let orig_reloc_size = read_u32(pe, dd_reloc_off + 4);

    let reloc_page_rva = sdk_path_ptr_rva & !0xFFF;
    let reloc_entry = (IMAGE_REL_BASED_DIR64 << 12) | ((sdk_path_ptr_rva & 0xFFF) as u16);
    let mut reloc_block = [0u8; 12];
    reloc_block[0..4].copy_from_slice(&reloc_page_rva.to_le_bytes());
    reloc_block[4..8].copy_from_slice(&12u32.to_le_bytes());
    reloc_block[8..10].copy_from_slice(&reloc_entry.to_le_bytes());
    reloc_block[10..12].copy_from_slice(&0u16.to_le_bytes()); // IMAGE_REL_BASED_ABSOLUTE padding

    let (reloc_in_place, reloc_dir_rva, reloc_dir_size) =
        if orig_reloc_rva != 0 && orig_reloc_size > 0 {
            let orig_reloc_off = rva_to_off(sections, orig_reloc_rva)
                .context("existing base relocation directory RVA unmapped")?;
            let orig_end = orig_reloc_off + orig_reloc_size as usize;
            anyhow::ensure!(
                orig_end <= pe.len(),
                "existing base relocation directory exceeds PE file size"
            );
            // Validate existing reloc block chain terminates cleanly on `orig_end`.
            let mut cursor = orig_reloc_off;
            while cursor < orig_end {
                anyhow::ensure!(
                    cursor + 8 <= orig_end,
                    "truncated base relocation block header at file offset {cursor:#x}"
                );
                let blk_size = read_u32(pe, cursor + 4) as usize;
                anyhow::ensure!(
                    blk_size >= 8 && blk_size % 4 == 0 && cursor + blk_size <= orig_end,
                    "invalid base relocation block size {blk_size} at file offset {cursor:#x}"
                );
                cursor += blk_size;
            }

            let reloc_sec_idx = sections
                .iter()
                .position(|s| {
                    let span = s.vsize.max(s.raw_size);
                    orig_reloc_rva >= s.vaddr && orig_reloc_rva < s.vaddr + span
                })
                .context("existing base relocation section not found")?;
            let reloc_sec = sections[reloc_sec_idx];
            let end_in_sec = (orig_reloc_rva - reloc_sec.vaddr) + orig_reloc_size;
            let new_reloc_size = orig_reloc_size + 12;

            let can_append_in_place = end_in_sec + 12 <= reloc_sec.raw_size
                && orig_end + 12 <= pe.len()
                && pe[orig_end..orig_end + 12].iter().all(|&b| b == 0);

            if can_append_in_place {
                pe[orig_end..orig_end + 12].copy_from_slice(&reloc_block);
                write_u32(pe, dd_reloc_off + 4, new_reloc_size);
                let new_vsize = reloc_sec.vsize.max(end_in_sec + 12);
                write_u32(pe, sec_tbl_off + reloc_sec_idx * 40 + 8, new_vsize);
                (true, orig_reloc_rva, new_reloc_size)
            } else {
                let mut combined = Vec::with_capacity(new_reloc_size as usize);
                combined.extend_from_slice(&pe[orig_reloc_off..orig_end]);
                combined.extend_from_slice(&reloc_block);
                let new_rva = push_bytes(sec_buf, new_sec_rva, &combined, 4);
                write_u32(pe, dd_reloc_off, new_rva);
                write_u32(pe, dd_reloc_off + 4, new_reloc_size);
                (false, new_rva, new_reloc_size)
            }
        } else if (dll_chars & IMAGE_DLLCHARACTERISTICS_DYNAMIC_BASE) != 0 {
            let new_rva = push_bytes(sec_buf, new_sec_rva, &reloc_block, 4);
            write_u32(pe, dd_reloc_off, new_rva);
            write_u32(pe, dd_reloc_off + 4, 12);
            (false, new_rva, 12)
        } else {
            (false, 0, 0)
        };

    Ok(AgilityExportSummary {
        export_dir_rva,
        export_dir_size,
        num_functions: funcs.len() as u32,
        num_names: named.len() as u32,
        sdk_ver_rva,
        sdk_path_ptr_rva,
        sdk_path_str_rva,
        reloc_in_place,
        reloc_dir_rva,
        reloc_dir_size,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_synthetic_pe(with_existing_export: bool, reloc_slack_bytes: usize) -> (Vec<u8>, usize, usize, Vec<Section>, u32) {
        let mut pe = vec![0u8; 0x3000];
        pe[0..2].copy_from_slice(b"MZ");
        write_u32(&mut pe, 0x3c, 0x80);
        let pe_off = 0x80usize;
        pe[pe_off..pe_off + 4].copy_from_slice(b"PE\0\0");
        let coff_off = pe_off + 4;
        write_u16(&mut pe, coff_off + 2, 2); // 2 sections: .rdata + .reloc
        write_u16(&mut pe, coff_off + 16, 0xF0); // SizeOfOptionalHeader
        let opt_off = coff_off + 20;
        write_u16(&mut pe, opt_off, 0x20b); // PE32+
        pe[opt_off + 24..opt_off + 32].copy_from_slice(&0x14000_0000u64.to_le_bytes()); // ImageBase
        write_u16(&mut pe, opt_off + 70, IMAGE_DLLCHARACTERISTICS_DYNAMIC_BASE);

        let sec_tbl_off = opt_off + 0xF0;
        // Section 0: .rdata (va=0x1000, raw=0x400, size=0x400)
        let s0 = Section { vsize: 0x200, vaddr: 0x1000, raw_size: 0x400, raw_ptr: 0x400 };
        write_u32(&mut pe, sec_tbl_off + 8, s0.vsize);
        write_u32(&mut pe, sec_tbl_off + 12, s0.vaddr);
        write_u32(&mut pe, sec_tbl_off + 16, s0.raw_size);
        write_u32(&mut pe, sec_tbl_off + 20, s0.raw_ptr);

        if with_existing_export {
            // Existing export: ord=1, name="__XMemAllocationHooks__", rva=0x1100
            let exp_raw = 0x400usize;
            let exp_rva = 0x1000u32;
            write_u32(&mut pe, exp_raw + 12, exp_rva + 0x40); // Name
            write_u32(&mut pe, exp_raw + 16, 1); // Base
            write_u32(&mut pe, exp_raw + 20, 1); // NumFuncs
            write_u32(&mut pe, exp_raw + 24, 1); // NumNames
            write_u32(&mut pe, exp_raw + 28, exp_rva + 0x28); // AOF
            write_u32(&mut pe, exp_raw + 32, exp_rva + 0x2C); // AON
            write_u32(&mut pe, exp_raw + 36, exp_rva + 0x30); // AONO
            write_u32(&mut pe, exp_raw + 0x28, 0x1100); // func[0]
            write_u32(&mut pe, exp_raw + 0x2C, exp_rva + 0x58); // name[0]
            write_u16(&mut pe, exp_raw + 0x30, 0); // ord_idx[0]
            pe[exp_raw + 0x40..exp_raw + 0x57].copy_from_slice(b"game_scarlett_master.e\0");
            pe[exp_raw + 0x58..exp_raw + 0x70].copy_from_slice(b"__XMemAllocationHooks__\0");
            write_u32(&mut pe, opt_off + 112, exp_rva);
            write_u32(&mut pe, opt_off + 116, 0x70);
        }

        // Section 1: .reloc (va=0x2000, raw=0x800)
        let reloc_orig_size = 12u32;
        let reloc_raw_size = reloc_orig_size + reloc_slack_bytes as u32;
        let s1 = Section { vsize: reloc_orig_size, vaddr: 0x2000, raw_size: reloc_raw_size, raw_ptr: 0x800 };
        write_u32(&mut pe, sec_tbl_off + 40 + 8, s1.vsize);
        write_u32(&mut pe, sec_tbl_off + 40 + 12, s1.vaddr);
        write_u32(&mut pe, sec_tbl_off + 40 + 16, s1.raw_size);
        write_u32(&mut pe, sec_tbl_off + 40 + 20, s1.raw_ptr);
        // Existing 12-byte reloc block for page 0x1000
        write_u32(&mut pe, 0x800, 0x1000);
        write_u32(&mut pe, 0x804, 12);
        write_u16(&mut pe, 0x808, (IMAGE_REL_BASED_DIR64 << 12) | 0x10);
        write_u16(&mut pe, 0x80A, 0);
        write_u32(&mut pe, opt_off + 112 + 5 * 8, 0x2000);
        write_u32(&mut pe, opt_off + 112 + 5 * 8 + 4, reloc_orig_size);

        (pe, opt_off, sec_tbl_off, vec![s0, s1], 0x3000)
    }

    #[test]
    fn preserves_existing_export_sorts_names_and_appends_reloc_in_place() {
        let (mut pe, opt_off, sec_tbl_off, sections, new_sec_rva) = build_synthetic_pe(true, 64);
        let mut sec_buf = vec![0u8; 32];
        let summary = emit_agility_sdk_exports(
            &mut pe,
            opt_off,
            sec_tbl_off,
            &sections,
            new_sec_rva,
            &mut sec_buf,
        )
        .expect("emit_agility_sdk_exports");

        assert!(summary.reloc_in_place);
        assert_eq!(summary.num_functions, 3);
        assert_eq!(summary.num_names, 3);
        assert_eq!(summary.reloc_dir_rva, 0x2000);
        assert_eq!(summary.reloc_dir_size, 24);
        assert!(summary.sdk_ver_rva < summary.export_dir_rva);
        assert!(summary.sdk_path_ptr_rva < summary.export_dir_rva);

        // Verify exported values in sec_buf
        let ver_off = (summary.sdk_ver_rva - new_sec_rva) as usize;
        assert_eq!(read_u32(&sec_buf, ver_off), D3D12_AGILITY_SDK_VERSION);
        let ptr_off = (summary.sdk_path_ptr_rva - new_sec_rva) as usize;
        let ptr_va = read_u64(&sec_buf, ptr_off);
        assert_eq!(ptr_va, 0x14000_0000u64 + u64::from(summary.sdk_path_str_rva));
        let str_off = (summary.sdk_path_str_rva - new_sec_rva) as usize;
        assert_eq!(read_cstr(&sec_buf, str_off), ".\\d3d12\\");

        // Verify sorted export names & resolved RVAs
        let exp_off = (summary.export_dir_rva - new_sec_rva) as usize;
        let aof_off = (read_u32(&sec_buf, exp_off + 28) - new_sec_rva) as usize;
        let aon_off = (read_u32(&sec_buf, exp_off + 32) - new_sec_rva) as usize;
        let aono_off = (read_u32(&sec_buf, exp_off + 36) - new_sec_rva) as usize;

        let mut names = Vec::new();
        for i in 0..3 {
            let name_rva = read_u32(&sec_buf, aon_off + i * 4);
            let name = read_cstr(&sec_buf, (name_rva - new_sec_rva) as usize);
            let ord_idx = read_u16(&sec_buf, aono_off + i * 2) as usize;
            let sym_rva = read_u32(&sec_buf, aof_off + ord_idx * 4);
            names.push((name, ord_idx, sym_rva));
        }
        assert_eq!(
            names,
            vec![
                ("D3D12SDKPath".to_string(), 1, summary.sdk_path_ptr_rva),
                ("D3D12SDKVersion".to_string(), 2, summary.sdk_ver_rva),
                ("__XMemAllocationHooks__".to_string(), 0, 0x1100),
            ]
        );

        // Verify appended DIR64 reloc block in .reloc slack
        assert_eq!(read_u32(&pe, 0x800 + 12), summary.sdk_path_ptr_rva & !0xFFF);
        assert_eq!(read_u32(&pe, 0x800 + 16), 12);
        let entry = read_u16(&pe, 0x800 + 20);
        assert_eq!(entry >> 12, IMAGE_REL_BASED_DIR64);
        assert_eq!(u32::from(entry & 0xFFF), summary.sdk_path_ptr_rva & 0xFFF);
        // .reloc section VirtualSize updated to 24
        assert_eq!(read_u32(&pe, sec_tbl_off + 40 + 8), 24);
    }

    #[test]
    fn falls_back_to_reloc_copy_in_new_section_when_no_slack() {
        let (mut pe, opt_off, sec_tbl_off, sections, new_sec_rva) = build_synthetic_pe(false, 0);
        let mut sec_buf = Vec::new();
        let summary = emit_agility_sdk_exports(
            &mut pe,
            opt_off,
            sec_tbl_off,
            &sections,
            new_sec_rva,
            &mut sec_buf,
        )
        .expect("emit_agility_sdk_exports fallback");

        assert!(!summary.reloc_in_place);
        assert_eq!(summary.num_functions, 2);
        assert_eq!(summary.num_names, 2);
        assert!(summary.reloc_dir_rva >= new_sec_rva);
        assert_eq!(summary.reloc_dir_size, 24);
        let rel_off = (summary.reloc_dir_rva - new_sec_rva) as usize;
        // Block 0 preserved from original .reloc
        assert_eq!(read_u32(&sec_buf, rel_off), 0x1000);
        assert_eq!(read_u32(&sec_buf, rel_off + 4), 12);
        // Block 1 is our DIR64 relocation for D3D12SDKPath
        assert_eq!(read_u32(&sec_buf, rel_off + 12), summary.sdk_path_ptr_rva & !0xFFF);
        assert_eq!(read_u32(&sec_buf, rel_off + 16), 12);
        assert_eq!(read_u16(&sec_buf, rel_off + 20) >> 12, IMAGE_REL_BASED_DIR64);
    }
}
