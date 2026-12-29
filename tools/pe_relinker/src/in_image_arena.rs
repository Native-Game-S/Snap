//! W^X In-Image PE Cave Allocator & Zero-Dependency LZ77 Codec (`tools/pe_relinker`).
//!
//! Eliminates the appended RWX `.gta6pc` section so the relinked `doomsday.exe` natively
//! preserves the exact original `NumberOfSections == 10` and `SizeOfImage == 0x0b06d000`
//! while enforcing strict W^X separation:
//! - Executable code (`rx_arena`): verified dead whole-replaced `.text` function bodies (`RX`).
//! - Initialized RW tables (`rw_init_arena`): in-place extended `.xbld` #2 (`0x0b06c000`, 4 KiB `RW`).
//! - Zero-initialized RW globals (`rw_bss_arena`): `.xbld` #1 BSS tail (`0x0af40800..0x0af41000`, 2 KiB `RW`).
//! - Read-only static data (`ro_arena`): dead Xbox `Sh#2` (`0x06891a30`), `.voltbl`, `.xbld` #1 raw,
//!   dropped Xbox DLL `.rdata` ILT/HintName strings, unused tails of `.retplne`/`.xbld` #2, and
//!   leftover unused clean `.text` caves (`RX` constant pool).
//! - Contiguous `g_pc_protected_rvas`: dead Xbox `Sh#1` (`0x0688e110`, 14,532 B contiguous).
//! - Contiguous `IMAGE_IMPORT_DESCRIPTOR` array: original `DataDirectory[1]` (`0x06791ab4`, 1,380 B).
//! - Contiguous Agility SDK `IMAGE_EXPORT_DIRECTORY`: `.retplne` (`0x0af3c000`, 512 B `RO`).

use anyhow::{Context, Result, bail};
use std::collections::HashSet;

use crate::{
    FnPatchSpec, PatchAction, Section, XBOX_DLLS_DROPPED, align_up, read_cstr, read_u16, read_u32,
    rva_to_off,
};

pub const EMB_SH_PACK_MAGIC: u32 = 0x3148_5345; // "ESH1"
pub const DEAD_XBOX_SH0_RVA: u32 = 0x0688_e110;
pub const DEAD_XBOX_SH0_LEN: u32 = 0x38c4; // 14,532 B (verified at 0x05904dd1)
pub const DEAD_XBOX_SH1_RVA: u32 = 0x0689_1a30;
pub const DEAD_XBOX_SH1_LEN: u32 = 0x0f7c; // 3,964 B (verified at 0x05804502)

#[derive(Debug, Clone)]
pub struct Cave {
    pub tag: &'static str,
    pub rva: u32,
    pub file_off: Option<usize>,
    pub len: u32,
    pub pos: u32,
    /// Optional `.pdata` `RUNTIME_FUNCTION` `(entry_file_off, fn_begin_rva)` for dead `.text`
    /// caves so used caves can shrink `EndAddress` to `fn_begin + 1` (preventing stale
    /// `__GSHandlerCheck` / `UNWIND_INFO` handlers from covering emitted stubs).
    pub pdata_shrink: Option<(usize, u32)>,
}

impl Cave {
    pub fn disk(tag: &'static str, rva: u32, file_off: usize, len: u32) -> Self {
        Self {
            tag,
            rva,
            file_off: Some(file_off),
            len,
            pos: 0,
            pdata_shrink: None,
        }
    }

    pub fn disk_with_pdata(
        tag: &'static str,
        rva: u32,
        file_off: usize,
        len: u32,
        pdata_entry_off: usize,
        fn_begin: u32,
    ) -> Self {
        Self {
            tag,
            rva,
            file_off: Some(file_off),
            len,
            pos: 0,
            pdata_shrink: Some((pdata_entry_off, fn_begin)),
        }
    }

    pub fn bss(tag: &'static str, rva: u32, len: u32) -> Self {
        Self {
            tag,
            rva,
            file_off: None,
            len,
            pos: 0,
            pdata_shrink: None,
        }
    }

    pub fn remaining(&self) -> u32 {
        self.len.saturating_sub(self.pos)
    }
}

pub struct CavePool {
    pub name: &'static str,
    pub caves: Vec<Cave>,
    pub pad_byte: u8,
}

impl CavePool {
    pub fn new(name: &'static str, caves: Vec<Cave>, pad_byte: u8) -> Self {
        Self {
            name,
            caves,
            pad_byte,
        }
    }

    pub fn total_capacity(&self) -> usize {
        self.caves.iter().map(|c| c.len as usize).sum()
    }

    pub fn total_used(&self) -> usize {
        self.caves.iter().map(|c| c.pos as usize).sum()
    }

    /// Allocates `data` in the best-fit (tightest remaining) cave, writing padding + bytes into `pe`.
    pub fn alloc_bytes(&mut self, pe: &mut [u8], data: &[u8], align: u32) -> Result<u32> {
        let align = align.max(1);
        let need = u32::try_from(data.len()).context("allocation too large")?;
        let best_idx = self
            .caves
            .iter()
            .enumerate()
            .filter_map(|(idx, c)| {
                let aligned_rva = align_up(c.rva + c.pos, align);
                let pad = aligned_rva.saturating_sub(c.rva + c.pos);
                let end_pos = c.pos.saturating_add(pad).saturating_add(need);
                if end_pos <= c.len {
                    Some((idx, c.remaining(), c.rva))
                } else {
                    None
                }
            })
            .min_by_key(|&(_, rem, rva)| (rem, rva))
            .map(|(idx, _, _)| idx);

        let Some(idx) = best_idx else {
            bail!(
                "cave pool '{}' exhausted (needed {}B align={align}, used {}/{}B across {} caves)",
                self.name,
                data.len(),
                self.total_used(),
                self.total_capacity(),
                self.caves.len()
            );
        };
        let c = &mut self.caves[idx];
        let aligned_rva = align_up(c.rva + c.pos, align);
        let pad = aligned_rva.saturating_sub(c.rva + c.pos);
        let end_pos = c.pos + pad + need;
        let base_off = c
            .file_off
            .context("alloc_bytes called on BSS-only cave pool")?;
        let pad_start = base_off + c.pos as usize;
        let data_start = base_off + (c.pos + pad) as usize;
        if pad > 0 {
            pe[pad_start..data_start].fill(self.pad_byte);
        }
        pe[data_start..data_start + data.len()].copy_from_slice(data);
        c.pos = end_pos;
        Ok(aligned_rva)
    }

    /// Reserves `size` bytes filled with `pad_byte` in the best-fit disk-backed cave.
    pub fn reserve_bytes(&mut self, pe: &mut [u8], size: u32, align: u32) -> Result<(u32, usize)> {
        let align = align.max(1);
        let best_idx = self
            .caves
            .iter()
            .enumerate()
            .filter_map(|(idx, c)| {
                let aligned_rva = align_up(c.rva + c.pos, align);
                let pad = aligned_rva.saturating_sub(c.rva + c.pos);
                let end_pos = c.pos.saturating_add(pad).saturating_add(size);
                if end_pos <= c.len {
                    Some((idx, c.remaining(), c.rva))
                } else {
                    None
                }
            })
            .min_by_key(|&(_, rem, rva)| (rem, rva))
            .map(|(idx, _, _)| idx);

        let Some(idx) = best_idx else {
            bail!(
                "cave pool '{}' exhausted reserving {}B align={align}",
                self.name,
                size
            );
        };
        let c = &mut self.caves[idx];
        let aligned_rva = align_up(c.rva + c.pos, align);
        let pad = aligned_rva.saturating_sub(c.rva + c.pos);
        let end_pos = c.pos + pad + size;
        let base_off = c
            .file_off
            .context("reserve_bytes called on BSS-only cave pool")?;
        let pad_start = base_off + c.pos as usize;
        let data_start = base_off + (c.pos + pad) as usize;
        pe[pad_start..data_start + size as usize].fill(self.pad_byte);
        c.pos = end_pos;
        Ok((aligned_rva, data_start))
    }

    /// Allocates `size` bytes from a BSS-only cave pool (no file writes).
    pub fn alloc_bss(&mut self, size: u32, align: u32) -> Result<u32> {
        let align = align.max(1);
        for c in &mut self.caves {
            let aligned_rva = align_up(c.rva + c.pos, align);
            let pad = aligned_rva.saturating_sub(c.rva + c.pos);
            let end_pos = c.pos.saturating_add(pad).saturating_add(size);
            if end_pos <= c.len {
                c.pos = end_pos;
                return Ok(aligned_rva);
            }
        }
        bail!(
            "BSS cave pool '{}' exhausted (needed {}B align={align}, used {}/{}B)",
            self.name,
            size,
            self.total_used(),
            self.total_capacity()
        );
    }

    /// Emits position-dependent x64 code via `build(rva)` into the best-fit executable cave.
    pub fn alloc_code_fn(
        &mut self,
        pe: &mut [u8],
        align: u32,
        build: impl Fn(u32) -> Result<Vec<u8>>,
    ) -> Result<u32> {
        let align = align.max(1);
        // Probe exact code size once at a representative RVA (all rel32/disp32 encodings are fixed-width).
        let probe_rva = self.caves.first().map_or(0x1000, |c| c.rva);
        let probe_len = build(probe_rva)?.len() as u32;

        // Sort candidate fitting caves by smallest remaining space (best-fit), tie-broken by ascending RVA.
        let mut candidates: Vec<(usize, u32, u32)> = self
            .caves
            .iter()
            .enumerate()
            .filter_map(|(idx, c)| {
                let aligned_rva = align_up(c.rva + c.pos, align);
                let pad = aligned_rva.saturating_sub(c.rva + c.pos);
                let avail = c.len.saturating_sub(c.pos + pad);
                if avail >= probe_len {
                    Some((idx, avail, c.rva))
                } else {
                    None
                }
            })
            .collect();
        candidates.sort_by_key(|&(_, avail, rva)| (avail, rva));

        let mut last_size = probe_len as usize;
        for (idx, _, _) in candidates {
            let c = &mut self.caves[idx];
            let aligned_rva = align_up(c.rva + c.pos, align);
            let pad = aligned_rva.saturating_sub(c.rva + c.pos);
            let avail = c.len.saturating_sub(c.pos + pad);
            let code = build(aligned_rva)?;
            last_size = code.len();
            if (code.len() as u32) <= avail {
                let base_off = c
                    .file_off
                    .context("alloc_code_fn called on BSS-only cave pool")?;
                let pad_start = base_off + c.pos as usize;
                let data_start = base_off + (c.pos + pad) as usize;
                if pad > 0 {
                    pe[pad_start..data_start].fill(self.pad_byte);
                }
                pe[data_start..data_start + code.len()].copy_from_slice(&code);
                c.pos = c.pos + pad + code.len() as u32;
                return Ok(aligned_rva);
            }
        }
        bail!(
            "code cave pool '{}' exhausted (last stub {}B, used {}/{}B across {} caves)",
            self.name,
            last_size,
            self.total_used(),
            self.total_capacity(),
            self.caves.len()
        );
    }

    /// Splits a large RO blob across available caves, returning `Vec<(rva, len)>`.
    pub fn alloc_chunked(
        &mut self,
        pe: &mut [u8],
        data: &[u8],
        align: u32,
    ) -> Result<Vec<(u32, u32)>> {
        let align = align.max(1);
        let mut chunks = Vec::new();
        let mut cursor = 0usize;
        for c in &mut self.caves {
            if cursor >= data.len() {
                break;
            }
            let aligned_rva = align_up(c.rva + c.pos, align);
            let pad = aligned_rva.saturating_sub(c.rva + c.pos);
            let avail = c.len.saturating_sub(c.pos + pad) as usize;
            if avail < 16 {
                continue;
            }
            let take = avail.min(data.len() - cursor);
            let base_off = c
                .file_off
                .context("alloc_chunked called on BSS-only cave pool")?;
            let pad_start = base_off + c.pos as usize;
            let data_start = base_off + (c.pos + pad) as usize;
            if pad > 0 {
                pe[pad_start..data_start].fill(self.pad_byte);
            }
            pe[data_start..data_start + take].copy_from_slice(&data[cursor..cursor + take]);
            c.pos = c.pos + pad + take as u32;
            chunks.push((aligned_rva, take as u32));
            cursor += take;
        }
        if cursor < data.len() {
            bail!(
                "cave pool '{}' exhausted during chunked alloc ({}/{}B placed, used {}/{}B)",
                self.name,
                cursor,
                data.len(),
                self.total_used(),
                self.total_capacity()
            );
        }
        Ok(chunks)
    }

    /// Truncates every cave in this pool at its current `pos` (aligned up to `align`) and returns
    /// the remaining unused tails as new disk-backed caves suitable for another pool (e.g. RX -> RO).
    pub fn drain_remaining_tails(&mut self, pe: &mut [u8], align: u32, min_bytes: u32) -> Vec<Cave> {
        let align = align.max(1);
        let mut out = Vec::new();
        for c in &mut self.caves {
            let Some(base_off) = c.file_off else {
                continue;
            };
            let split_rva = align_up(c.rva + c.pos, align);
            let split_pos = split_rva.saturating_sub(c.rva);
            if split_pos < c.len && c.len - split_pos >= min_bytes {
                // Fill any alignment gap between executable code and drained RO tail with pad_byte.
                if c.pos > 0 && split_pos > c.pos {
                    pe[base_off + c.pos as usize..base_off + split_pos as usize]
                        .fill(self.pad_byte);
                    c.pos = split_pos;
                }
                let tail_len = c.len - split_pos;
                c.len = split_pos;
                let mut tail = Cave::disk(
                    c.tag,
                    split_rva,
                    base_off + split_pos as usize,
                    tail_len,
                );
                tail.pdata_shrink = c.pdata_shrink;
                out.push(tail);
            }
        }
        out
    }

    /// For every used dead-`.text` cave in this pool, shrinks its original `.pdata`
    /// `RUNTIME_FUNCTION::EndAddress` from `fn_end` down to `fn_begin + 1`.
    /// Preserves `.pdata` ascending `BeginAddress` order and `BeginAddress < EndAddress` while
    /// ensuring emitted stubs in `[body_start, fn_end)` unwind as leaf frames (identical to the
    /// legacy `.gta6pc` section) rather than tripping stale `__GSHandlerCheck` handlers.
    pub fn shrink_used_pdata(&self, pe: &mut [u8]) -> usize {
        let mut count = 0usize;
        for c in &self.caves {
            if c.pos > 0
                && let Some((pdata_off, fn_begin)) = c.pdata_shrink
            {
                let new_end = fn_begin.saturating_add(1);
                let cur_end = read_u32(pe, pdata_off + 4);
                if cur_end != new_end {
                    pe[pdata_off + 4..pdata_off + 8].copy_from_slice(&new_end.to_le_bytes());
                    count += 1;
                }
            }
        }
        count
    }

    /// Returns `(rva, used_len)` for every cave that had at least 1 byte allocated.
    pub fn used_ranges(&self) -> Vec<(u32, u32)> {
        self.caves
            .iter()
            .filter(|c| c.pos > 0)
            .map(|c| (c.rva, c.pos))
            .collect()
    }
}

/// Discovers verified dead `.text` function bodies belonging to whole-replaced functions
/// (`JumpToExport`, `InlineRet`, `ReturnConstU32`), excluding any cave that contains:
/// - sub-`.pdata` `RUNTIME_FUNCTION` entries,
/// - base relocations (`.reloc`),
/// - 64-bit VAs referenced anywhere inside `.rdata` or `.data`,
/// - any other declarative patch, or `orig_entry_rva`.
///
/// Returned caves are sorted by descending length (tie-broken by ascending RVA) for deterministic
/// high-density packing.
pub fn discover_dead_text_caves(
    pe: &[u8],
    opt_off: usize,
    sections: &[Section],
    patches: &[&FnPatchSpec],
    orig_entry_rva: u32,
) -> Result<Vec<Cave>> {
    let image_base = u64::from_le_bytes(pe[opt_off + 24..opt_off + 32].try_into()?);
    let text = sections[0];
    let text_start = text.vaddr;
    let text_end = text.vaddr.saturating_add(text.raw_size);

    // 1. Parse `.pdata` (DataDirectory[3]) into sorted `(begin_rva, end_rva, entry_file_off)` entries.
    let dd_exc_off = opt_off + 112 + 3 * 8;
    let pdata_rva = read_u32(pe, dd_exc_off);
    let pdata_size = read_u32(pe, dd_exc_off + 4) as usize;
    let pdata_off = rva_to_off(sections, pdata_rva).context(".pdata RVA unmapped")?;
    let mut pdata: Vec<(u32, u32, usize)> = Vec::with_capacity(pdata_size / 12);
    let mut off = pdata_off;
    while off + 12 <= pdata_off + pdata_size {
        let begin = read_u32(pe, off);
        let end = read_u32(pe, off + 4);
        if begin != 0 && end > begin {
            pdata.push((begin, end, off));
        }
        off += 12;
    }
    pdata.sort_unstable_by_key(|&(b, _, _)| b);

    // 2. Parse `.reloc` (DataDirectory[5]) RVAs falling in `.text`.
    let dd_reloc_off = opt_off + 112 + 5 * 8;
    let reloc_rva = read_u32(pe, dd_reloc_off);
    let reloc_size = read_u32(pe, dd_reloc_off + 4) as usize;
    let mut reloc_rvas: Vec<u32> = Vec::new();
    if reloc_rva != 0 && reloc_size > 0 {
        let reloc_off = rva_to_off(sections, reloc_rva).context(".reloc RVA unmapped")?;
        let mut cur = reloc_off;
        let end = reloc_off + reloc_size;
        while cur + 8 <= end {
            let page_rva = read_u32(pe, cur);
            let blk_size = read_u32(pe, cur + 4) as usize;
            if blk_size < 8 || cur + blk_size > end {
                break;
            }
            let mut e = cur + 8;
            while e + 2 <= cur + blk_size {
                let entry = read_u16(pe, e);
                let ty = entry >> 12;
                if ty != 0 {
                    let r = page_rva.saturating_add(u32::from(entry & 0x0FFF));
                    if r >= text_start && r < text_end {
                        reloc_rvas.push(r);
                    }
                }
                e += 2;
            }
            cur += blk_size;
        }
    }
    reloc_rvas.sort_unstable();
    reloc_rvas.dedup();

    // 3. Scan 8-byte aligned 64-bit VAs inside `.rdata` (sec 1) and `.data` (sec 2) pointing into `.text`.
    let va_lo = image_base.saturating_add(u64::from(text_start));
    let va_hi = image_base.saturating_add(u64::from(text_end));
    let mut data_text_ptrs: Vec<u32> = Vec::new();
    for &sec_idx in &[1usize, 2usize] {
        if let Some(sec) = sections.get(sec_idx) {
            let start = sec.raw_ptr as usize;
            let end = (start + sec.raw_size as usize).min(pe.len());
            let mut pos = start;
            while pos + 8 <= end {
                let v = u64::from_le_bytes(pe[pos..pos + 8].try_into().unwrap());
                if v >= va_lo && v < va_hi {
                    data_text_ptrs.push((v - image_base) as u32);
                }
                pos += 8;
            }
        }
    }
    data_text_ptrs.sort_unstable();
    data_text_ptrs.dedup();

    // 4. Sorted list of all patch spans for fast overlap check.
    let mut patch_spans: Vec<(u32, u32)> = patches
        .iter()
        .map(|p| (p.rva, p.rva.saturating_add(p.expected.len() as u32)))
        .collect();
    patch_spans.sort_unstable();

    let has_in_range = |sorted: &[u32], lo: u32, hi: u32| -> bool {
        let idx = sorted.partition_point(|&v| v < lo);
        idx < sorted.len() && sorted[idx] < hi
    };

    let mut caves = Vec::new();
    let mut seen_entries = HashSet::new();
    for p in patches {
        if !matches!(
            p.action,
            PatchAction::JumpToExport { .. }
                | PatchAction::InlineRet
                | PatchAction::ReturnConstU32(_)
        ) {
            continue;
        }
        if !seen_entries.insert(p.rva) {
            continue;
        }
        let Ok(pd_idx) = pdata.binary_search_by_key(&p.rva, |&(b, _, _)| b) else {
            continue;
        };
        let (fn_begin, fn_end, pd_file_off) = pdata[pd_idx];
        if fn_begin < text_start || fn_end > text_end {
            continue;
        }
        // Reject if any other .pdata entry begins strictly inside (fn_begin, fn_end).
        if pd_idx + 1 < pdata.len() && pdata[pd_idx + 1].0 < fn_end {
            continue;
        }
        // Leave entry patch + at least 16B aligned guard header untouched.
        let keep_head = (p.expected.len() as u32).max(16);
        let body_start = align_up(fn_begin.saturating_add(keep_head), 16);
        if body_start.saturating_add(32) > fn_end {
            continue;
        }
        if orig_entry_rva >= body_start && orig_entry_rva < fn_end {
            continue;
        }
        if has_in_range(&reloc_rvas, body_start, fn_end) {
            continue;
        }
        if has_in_range(&data_text_ptrs, body_start, fn_end) {
            continue;
        }
        // Reject if any patch overlaps [body_start, fn_end).
        let overlap = patch_spans
            .iter()
            .any(|&(s, e)| s < fn_end && e > body_start);
        if overlap {
            continue;
        }
        let Some(body_off) = rva_to_off(sections, body_start) else {
            continue;
        };
        let len = fn_end - body_start;
        caves.push(Cave::disk_with_pdata(
            "text_dead",
            body_start,
            body_off,
            len,
            pd_file_off,
            fn_begin,
        ));
    }

    // Largest first, tie-break by ascending RVA -> deterministic & minimal cave fragmentation.
    caves.sort_by(|a, b| b.len.cmp(&a.len).then_with(|| a.rva.cmp(&b.rva)));
    Ok(caves)
}

/// Discovers dead `.rdata` spans belonging exclusively to the 14 dropped Xbox DLLs
/// (their `ILT` tables, `Hint/Name` entries, and DLL name strings), excluding all PE
/// data directories (`EXPORT`, `IMPORT`, `DEBUG`, `TLS`, `LOAD_CONFIG`, `IAT`) and
/// any RVAs referenced by kept descriptors.
pub fn discover_dropped_import_rdata_caves(
    pe: &[u8],
    opt_off: usize,
    sections: &[Section],
    orig_descs: &[[u8; 20]],
) -> Result<Vec<Cave>> {
    // Protected data-directory ranges we must never touch.
    let mut forbidden: Vec<(u32, u32)> = Vec::new();
    for &dd_idx in &[0usize, 1, 6, 9, 10, 12] {
        let off = opt_off + 112 + dd_idx * 8;
        let rva = read_u32(pe, off);
        let sz = read_u32(pe, off + 4);
        if rva != 0 && sz != 0 {
            forbidden.push((rva, rva.saturating_add(sz)));
        }
    }

    let rdata = sections[1];
    let rdata_lo = rdata.vaddr;
    let rdata_hi = rdata.vaddr.saturating_add(rdata.raw_size);

    let mut kept_rvas: HashSet<u32> = HashSet::new();
    let mut dropped_raw_spans: Vec<(u32, u32)> = Vec::new();

    for d in orig_descs {
        let ilt_rva = u32::from_le_bytes(d[0..4].try_into()?);
        let name_rva = u32::from_le_bytes(d[12..16].try_into()?);
        let name_off = rva_to_off(sections, name_rva).context("import name unmapped")?;
        let dll_name = read_cstr(pe, name_off);
        let is_dropped = XBOX_DLLS_DROPPED
            .iter()
            .any(|&x| x == dll_name.to_ascii_lowercase());

        if !is_dropped {
            kept_rvas.insert(name_rva);
            if ilt_rva != 0 {
                kept_rvas.insert(ilt_rva);
                if let Some(mut cur_off) = rva_to_off(sections, ilt_rva) {
                    loop {
                        let entry = u64::from_le_bytes(pe[cur_off..cur_off + 8].try_into()?);
                        if entry == 0 {
                            break;
                        }
                        if (entry & (1u64 << 63)) == 0 {
                            kept_rvas.insert(entry as u32);
                        }
                        cur_off += 8;
                    }
                }
            }
            continue;
        }

        // Collect DLL name span
        let name_len = (dll_name.len() + 1) as u32;
        if name_rva >= rdata_lo && name_rva.saturating_add(name_len) <= rdata_hi {
            dropped_raw_spans.push((name_rva, name_rva + name_len));
        }
        // Collect ILT + Hint/Name spans
        if ilt_rva != 0
            && let Some(ilt_off) = rva_to_off(sections, ilt_rva)
        {
            let mut idx = 0u32;
            loop {
                let off = ilt_off + (idx as usize) * 8;
                let entry = u64::from_le_bytes(pe[off..off + 8].try_into()?);
                idx += 1;
                if entry == 0 {
                    break;
                }
                if (entry & (1u64 << 63)) == 0 {
                    let hn_rva = entry as u32;
                    if let Some(hn_off) = rva_to_off(sections, hn_rva) {
                        let sym = read_cstr(pe, hn_off + 2);
                        let hn_len = (2 + sym.len() + 1) as u32;
                        if hn_rva >= rdata_lo && hn_rva.saturating_add(hn_len) <= rdata_hi {
                            dropped_raw_spans.push((hn_rva, hn_rva + hn_len));
                        }
                    }
                }
            }
            let ilt_bytes = idx * 8;
            if ilt_rva >= rdata_lo && ilt_rva.saturating_add(ilt_bytes) <= rdata_hi {
                dropped_raw_spans.push((ilt_rva, ilt_rva + ilt_bytes));
            }
        }
    }

    // Filter out any span overlapping forbidden directories or kept RVAs, then merge adjacent spans.
    let mut safe_spans: Vec<(u32, u32)> = dropped_raw_spans
        .into_iter()
        .filter(|&(s, e)| {
            !forbidden.iter().any(|&(fs, fe)| s < fe && e > fs)
                && !kept_rvas.iter().any(|&kr| kr >= s && kr < e)
        })
        .collect();
    safe_spans.sort_unstable();

    let mut merged: Vec<(u32, u32)> = Vec::new();
    for (s, e) in safe_spans {
        if let Some(last) = merged.last_mut()
            && s <= last.1.saturating_add(2)
        {
            // Only merge across <=2B zero alignment padding inside `.rdata`.
            let gap_ok = if s > last.1 {
                rva_to_off(sections, last.1).is_some_and(|go| {
                    pe[go..go + (s - last.1) as usize].iter().all(|&b| b == 0)
                })
            } else {
                true
            };
            if gap_ok {
                last.1 = last.1.max(e);
                continue;
            }
        }
        merged.push((s, e));
    }

    let mut caves = Vec::new();
    for (s, e) in merged {
        let aligned_s = align_up(s, 2);
        if e.saturating_sub(aligned_s) < 16 {
            continue;
        }
        if let Some(off) = rva_to_off(sections, aligned_s) {
            caves.push(Cave::disk("rdata_drop", aligned_s, off, e - aligned_s));
        }
    }
    caves.sort_by(|a, b| b.len.cmp(&a.len).then_with(|| a.rva.cmp(&b.rva)));
    Ok(caves)
}

// ============================================================================
// Zero-Dependency Deterministic Byte-Oriented LZ77 Codec
// ============================================================================
// Token format (must stay byte-exact with `runtime/platform/src/pc_platform.rs`):
// - tag < 128 : literal run of (tag + 1) raw bytes (1..=128)
// - tag >= 128: back-reference match of len = (tag & 0x7F) + 3 (3..=130)
//               followed by u16 LE distance (1..=65535)

pub fn lz77_compress(src: &[u8]) -> Vec<u8> {
    const MAX_DIST: usize = 32768;
    const MIN_MATCH: usize = 4; // match token is 3B, so >=4B strictly saves bytes
    const MAX_MATCH: usize = 130;
    const HASH_BITS: usize = 14;
    const HASH_SIZE: usize = 1 << HASH_BITS;
    const MAX_CHAIN: usize = 256;

    let mut out = Vec::with_capacity(src.len());
    let mut head = vec![u32::MAX; HASH_SIZE];
    let mut prev = vec![u32::MAX; src.len()];
    let hash4 = |p: usize| -> usize {
        let v = u32::from_le_bytes([src[p], src[p + 1], src[p + 2], src[p + 3]]);
        ((v.wrapping_mul(0x9E37_79B1)) >> (32 - HASH_BITS)) as usize
    };

    let mut lits: Vec<u8> = Vec::with_capacity(128);
    let flush_lits = |out: &mut Vec<u8>, lits: &mut Vec<u8>| {
        let mut s = 0usize;
        while s < lits.len() {
            let chunk = (lits.len() - s).min(128);
            out.push((chunk - 1) as u8);
            out.extend_from_slice(&lits[s..s + chunk]);
            s += chunk;
        }
        lits.clear();
    };

    let mut i = 0usize;
    while i < src.len() {
        let mut best_len = 0usize;
        let mut best_dist = 0usize;
        if i + MIN_MATCH <= src.len() {
            let h = hash4(i);
            let mut cand = head[h];
            let mut steps = 0usize;
            while cand != u32::MAX && steps < MAX_CHAIN {
                let c = cand as usize;
                let dist = i - c;
                if dist == 0 || dist > MAX_DIST {
                    break;
                }
                let max_l = (src.len() - i).min(MAX_MATCH);
                if max_l > best_len && src[c + best_len] == src[i + best_len] {
                    let mut l = 0usize;
                    while l < max_l && src[c + l] == src[i + l] {
                        l += 1;
                    }
                    if l >= MIN_MATCH && l > best_len {
                        best_len = l;
                        best_dist = dist;
                        if best_len == MAX_MATCH {
                            break;
                        }
                    }
                }
                cand = prev[c];
                steps += 1;
            }
        }

        if best_len >= MIN_MATCH {
            flush_lits(&mut out, &mut lits);
            out.push(0x80 | ((best_len - 3) as u8));
            out.extend_from_slice(&(best_dist as u16).to_le_bytes());
            for k in 0..best_len {
                let pos = i + k;
                if pos + MIN_MATCH <= src.len() {
                    let h = hash4(pos);
                    prev[pos] = head[h];
                    head[h] = pos as u32;
                }
            }
            i += best_len;
        } else {
            if i + MIN_MATCH <= src.len() {
                let h = hash4(i);
                prev[i] = head[h];
                head[h] = i as u32;
            }
            lits.push(src[i]);
            if lits.len() == 128 {
                flush_lits(&mut out, &mut lits);
            }
            i += 1;
        }
    }
    flush_lits(&mut out, &mut lits);
    out
}

pub fn lz77_decompress(src: &[u8], expected_len: usize) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(expected_len);
    let mut i = 0usize;
    while i < src.len() {
        let tag = src[i];
        i += 1;
        if tag < 128 {
            let lit_len = (tag as usize) + 1;
            if i.saturating_add(lit_len) > src.len() {
                return None;
            }
            out.extend_from_slice(&src[i..i + lit_len]);
            i += lit_len;
        } else {
            let match_len = ((tag & 0x7F) as usize) + 3;
            if i.saturating_add(2) > src.len() {
                return None;
            }
            let dist = u16::from_le_bytes([src[i], src[i + 1]]) as usize;
            i += 2;
            if dist == 0 || dist > out.len() {
                return None;
            }
            for _ in 0..match_len {
                let b = out[out.len() - dist];
                out.push(b);
            }
        }
    }
    if out.len() == expected_len {
        Some(out)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lz77_roundtrip_mixed_and_rle() {
        let mut sample = Vec::new();
        sample.extend_from_slice(b"DXBC\x00\x01\x02\x03");
        sample.extend(std::iter::repeat_n(0x41u8, 300)); // overlapping RLE match
        for i in 0..1024u32 {
            sample.extend_from_slice(&i.to_le_bytes());
        }
        sample.extend_from_slice(b"DXBC\x00\x01\x02\x03");
        let chunk_copy = sample[..512].to_vec();
        sample.extend_from_slice(&chunk_copy);
        let packed = lz77_compress(&sample);
        assert!(packed.len() < sample.len(), "expected compression gain");
        let unpacked = lz77_decompress(&packed, sample.len()).expect("roundtrip");
        assert_eq!(unpacked, sample);
    }

    #[test]
    fn lz77_roundtrip_empty_and_incompressible() {
        assert_eq!(lz77_decompress(&lz77_compress(&[]), 0), Some(vec![]));
        let mut prng = 0x1234_5678u32;
        let mut noise = Vec::with_capacity(500);
        for _ in 0..500 {
            prng = prng.wrapping_mul(1664525).wrapping_add(1013904223);
            noise.push((prng >> 24) as u8);
        }
        let packed = lz77_compress(&noise);
        assert_eq!(lz77_decompress(&packed, noise.len()), Some(noise));
    }
}
