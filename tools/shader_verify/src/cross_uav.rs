//! Clean-room cross-UAV indirect-index permutation equivalence verifier.
//!
//! Designed for shaders like `CS_GenerateShadowMasks_Checkerboard_{NoHair,HairOnly}`
//! (`b690dcdb564a` / `ee48bcb1aac8`) where:
//!   - A counter UAV (e.g. `uav0+0`) atomically allocates a non-deterministic physical tile ID
//!     via `InterlockedAdd(uav0[0], 1)`.
//!   - An index-table UAV (e.g. `uav5`, `Texture2D<uint>` `15360x180`) stores either an inline
//!     constant `< id_base` (e.g. `< 256` for uniform lit/shadowed tiles) or an indirect physical
//!     ID `id_base + tile_id` (`>= 256`).
//!   - Multiple linked payload UAVs (e.g. `uav3` and `uav4`, `Texture2D<uint>` `4096x3640 R8_UINT`,
//!     `4x8` or `8x8` tiles per `tile_id`) store per-tile payloads indexed by that same `tile_id`.
//!
//! Rather than sorting individual UAVs independently (which would miss cross-UAV misbinding),
//! this module verifies the *joint* bijection from logical tiles `(x, y)` through each side's
//! `index_uav` to ALL linked payload UAVs simultaneously, enforcing:
//!   1. Required capture input completeness (e.g., `pool0` bindless atlas presence -> `MISSING_INPUT`, NEVER `PASS`).
//!   2. Exact valid allocated count match (`oracle_count == cand_count == allocated_tile_count`).
//!   3. Exact inline/sentinel classification and value match for every unallocated logical tile.
//!   4. Strict index range check (`0 <= pid < valid_count` and within every payload UAV's capacity; catches OOB).
//!   5. Strict uniqueness & bijection (`0..valid_count` referenced once each; catches duplicate & dangling IDs).
//!   6. Strict linked payload comparison across ALL payload UAVs using the SAME logical tile's `(ora_pid, cand_pid)`
//!      (catches cross-swapped/misbound payloads and single-element payload errors; passes on legal ID permutations).
//!   7. Optional strict untouched-tail verification for unallocated payload slots `[valid_count..capacity)`.

use anyhow::{Context, Result, anyhow, bail, ensure};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use crate::batch::{UavTargetRef, json_escape, parse_uav_target_ref};
use crate::metrics::{DiffSample, EvalReport, MetricDomain, classify_dxgi_format, dxgi_format_bpp, evaluate_uav_slice_with_mode, UnorderedMode};
use crate::pool0_input::{
    ExpectedPool0Slot, POOL0_SLOT_LIMIT, VIEW_DIM_BUFFER, VIEW_DIM_TEX2D, VIEW_DIM_TEX2D_ARRAY,
    VIEW_DIM_TEX3D, VIEW_DIM_TEXCUBE, resolve_shadowmask_b690_pool0_requirements,
    validate_selective_pool0_bindings,
};
use crate::snapshot::CaptureSnapshot;

/// Payload layout describing how a 0-based `physical_id` addresses bytes inside a linked payload UAV.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PayloadLayoutSpec {
    /// 2D tiled atlas texture (e.g. `b690`/`ee48` `4096x3640 R8_UINT`, `tile_w=4` or `8`, `tile_h=8`).
    /// `tiles_per_row == 0` means auto-derive `width / tile_w` from the target UAV's dimensions.
    Atlas2D {
        tile_w: u32,
        tile_h: u32,
        tiles_per_row: u32,
    },
    /// 1D linear strided buffer (`base_byte_offset + physical_id * stride_bytes`).
    LinearStride {
        stride_bytes: usize,
        base_byte_offset: usize,
    },
}

/// One linked payload UAV bound to an indirect-index permutation group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrossUavPayloadSpec {
    pub target: UavTargetRef,
    pub layout: PayloadLayoutSpec,
    /// Optional DXGI_FORMAT override for tile payload evaluation (`None` = exact bit-for-bit bytes).
    pub eval_fmt: Option<u32>,
}

/// Parsed specification for `--uav-cross-perm` / TSV `uav_cross_perm`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrossUavPermSpec {
    pub group_name: String,
    pub index_target: UavTargetRef,
    /// Values `< id_base` are inline constants compared strictly equal at each logical tile.
    /// Values `>= id_base` (and `!= sentinel`) map to `physical_id = raw - id_base`.
    pub id_base: u32,
    /// Optional sentinel raw value denoting an empty/unallocated logical tile (e.g. `0xFFFFFFFF`).
    pub sentinel: Option<u32>,
    /// Optional atomic allocation counter `(uav_ref, byte_offset)` (e.g. `uav0+0`).
    pub counter: Option<(UavTargetRef, usize)>,
    /// Linked payload UAVs indexed by the physical IDs in `index_target` (must be `>= 1`).
    pub payloads: Vec<CrossUavPayloadSpec>,
    /// If true, require at least one captured `pool0` (`heap_slot < 327_680`) bindless SRV slot
    /// in the snapshot; missing `pool0` atlas produces `MISSING_INPUT` (NEVER `PASS`).
    pub require_pool0: bool,
    /// Optional selective `pool0` capture profile (e.g. `shadowmask_b690` to resolve exact
    /// caster + contact-shadow `pool0` slots and expected view dimensions from `table0` buffers).
    pub pool0_profile: Option<String>,
    /// Optional explicit heap slots (with optional expected `view_dim`) that MUST exist in snapshot.
    pub required_slots: Vec<(u32, Option<u32>)>,
    /// If true alongside `pool0_profile` or explicit `pool0` slots, reject unexpected extra `pool0` slots.
    pub strict_pool0: bool,
    /// Whether to require exact bijection over `0..valid_count` (catches dangling unreferenced IDs).
    pub require_dense_bijection: bool,
    /// Whether to verify unallocated payload tiles `[valid_count..capacity)` match bit-for-bit.
    pub check_untouched_tail: bool,
}

impl CrossUavPermSpec {
    /// Parses a comma-separated cross-UAV indirect-index spec string.
    ///
    /// Example (`b690`/`ee48`):
    /// `idx=uav5,id_base=256,cnt=uav0+0,payload=uav3:atlas2d:4x8,payload=uav4:atlas2d:4x8,require_pool0=1`
    ///
    /// Example (1D linear buffer):
    /// `name=tiles,idx=uav5,id_base=0,sentinel=4294967295,cnt=uav0+0,payload=uav3:stride:16,payload=uav4:stride:8`
    pub fn parse(raw: &str) -> Result<Self> {
        let mut group_name = String::new();
        let mut index_target: Option<UavTargetRef> = None;
        let mut id_base = 0u32;
        let mut sentinel: Option<u32> = None;
        let mut counter: Option<(UavTargetRef, usize)> = None;
        let mut payloads: Vec<CrossUavPayloadSpec> = Vec::new();
        let mut require_pool0 = false;
        let mut pool0_profile: Option<String> = None;
        let mut required_slots: Vec<(u32, Option<u32>)> = Vec::new();
        let mut strict_pool0 = false;
        let mut require_dense_bijection = true;
        let mut check_untouched_tail = true;

        for tok in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let Some((k, v)) = tok.split_once('=') else {
                bail!("invalid --uav-cross-perm token {:?} (expected key=value)", tok);
            };
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            match key.as_str() {
                "name" | "group" => group_name = val.to_string(),
                "idx" | "index" | "index_uav" => {
                    index_target = Some(parse_uav_target_ref(val)?);
                }
                "id_base" | "base_id" => {
                    id_base = parse_u32_auto(val)
                        .with_context(|| format!("invalid id_base {:?}", val))?;
                }
                "sentinel" | "empty" => {
                    if !val.eq_ignore_ascii_case("none") && val != "-" {
                        sentinel = Some(
                            parse_u32_auto(val)
                                .with_context(|| format!("invalid sentinel {:?}", val))?,
                        );
                    }
                }
                "cnt" | "counter" => {
                    let Some((cref_s, off_s)) = val.split_once('+') else {
                        bail!("invalid cnt={:?} (expected uavM+BYTE_OFF or SLOT+BYTE_OFF)", val);
                    };
                    let cref = parse_uav_target_ref(cref_s)?;
                    let off: usize = off_s
                        .trim()
                        .parse()
                        .with_context(|| format!("invalid counter byte offset {:?}", off_s))?;
                    counter = Some((cref, off));
                }
                "payload" => {
                    payloads.push(parse_payload_token(val)?);
                }
                "require_pool0" => {
                    require_pool0 = matches!(val.to_ascii_lowercase().as_str(), "1" | "true" | "yes");
                }
                "pool0_profile" => {
                    let p = val.to_ascii_lowercase();
                    ensure!(
                        p == "shadowmask_b690",
                        "unsupported pool0_profile {:?} (supported: shadowmask_b690)",
                        val
                    );
                    pool0_profile = Some(p);
                }
                "strict_pool0" => {
                    strict_pool0 = matches!(val.to_ascii_lowercase().as_str(), "1" | "true" | "yes");
                }
                "require_slot" => {
                    required_slots.push(parse_required_slot_token(val)?);
                }
                "require_pool0_slots" => {
                    for part in val.split('+').map(str::trim).filter(|s| !s.is_empty()) {
                        let (slot, vd) = parse_required_slot_token(part)?;
                        ensure!(
                            slot < POOL0_SLOT_LIMIT,
                            "require_pool0_slots entry {} >= POOL0_SLOT_LIMIT ({})",
                            slot,
                            POOL0_SLOT_LIMIT
                        );
                        required_slots.push((slot, vd));
                    }
                }
                "dense" | "require_dense_bijection" => {
                    require_dense_bijection =
                        matches!(val.to_ascii_lowercase().as_str(), "1" | "true" | "yes");
                }
                "check_tail" | "check_untouched_tail" => {
                    check_untouched_tail =
                        matches!(val.to_ascii_lowercase().as_str(), "1" | "true" | "yes");
                }
                other => bail!("unknown --uav-cross-perm key {:?} in {:?}", other, raw),
            }
        }

        let index_target =
            index_target.ok_or_else(|| anyhow!("--uav-cross-perm missing required idx=<uavN|SLOT>"))?;
        ensure!(
            !payloads.is_empty(),
            "--uav-cross-perm requires at least one payload=<uavN|SLOT>:<layout>"
        );
        if group_name.is_empty() {
            group_name = match index_target {
                UavTargetRef::Idx(i) => format!("cross_uav_idx_uav{i}"),
                UavTargetRef::Slot(s) => format!("cross_uav_idx_slot{s}"),
            };
        }
        Ok(Self {
            group_name,
            index_target,
            id_base,
            sentinel,
            counter,
            payloads,
            require_pool0,
            pool0_profile,
            required_slots,
            strict_pool0,
            require_dense_bijection,
            check_untouched_tail,
        })
    }

    /// Checks whether the snapshot satisfies all declared required capture inputs (such as `pool0`).
    /// Returns `Err((reason_code, detail))` when a required real capture input is missing.
    pub fn check_snapshot_capture_completeness(
        &self,
        snap: &CaptureSnapshot,
    ) -> std::result::Result<(), (&'static str, String)> {
        if let Some(ref prof) = self.pool0_profile {
            if prof == "shadowmask_b690" {
                let req = resolve_shadowmask_b690_pool0_requirements(snap)?;
                let mut all_req = req.all_required;
                for &(rs, rvd) in &self.required_slots {
                    if rs < POOL0_SLOT_LIMIT && !all_req.iter().any(|e| e.heap_slot == rs) {
                        all_req.push(ExpectedPool0Slot {
                            heap_slot: rs,
                            expected_view_dim: rvd,
                            source_tag: "explicit_require_slot".to_string(),
                        });
                    }
                }
                validate_selective_pool0_bindings(snap, &all_req, self.strict_pool0)?;
            }
        } else if self.require_pool0 {
            let pool0_count = snap
                .slots
                .iter()
                .filter(|s| !s.is_uav && s.heap_slot < POOL0_SLOT_LIMIT)
                .count();
            if pool0_count == 0 {
                return Err((
                    "missing_pool0_bindless_atlas",
                    format!(
                        "cross-UAV group '{}' requires captured pool0 bindless atlas SRVs (heap_slot < {}), but snapshot has 0 pool0 slots (cannot mark PASS on incomplete capture)",
                        self.group_name, POOL0_SLOT_LIMIT
                    ),
                ));
            }
        }

        let explicit_pool0: Vec<ExpectedPool0Slot> = self
            .required_slots
            .iter()
            .filter(|&&(s, _)| s < POOL0_SLOT_LIMIT)
            .map(|&(heap_slot, expected_view_dim)| ExpectedPool0Slot {
                heap_slot,
                expected_view_dim,
                source_tag: "explicit_pool0".to_string(),
            })
            .collect();
        if !explicit_pool0.is_empty() && self.pool0_profile.is_none() {
            validate_selective_pool0_bindings(snap, &explicit_pool0, self.strict_pool0)?;
        }

        for &(req_slot, req_vd) in &self.required_slots {
            if req_slot < POOL0_SLOT_LIMIT {
                continue;
            }
            let Some(found) = snap.slots.iter().find(|s| s.heap_slot == req_slot) else {
                return Err((
                    "missing_required_capture_input",
                    format!(
                        "cross-UAV group '{}' requires captured heap_slot {} which is absent from snapshot",
                        self.group_name, req_slot
                    ),
                ));
            };
            if let Some(evd) = req_vd {
                if found.view_dim != evd {
                    return Err((
                        "invalid_slot_resource_kind",
                        format!(
                            "cross-UAV group '{}' required heap_slot {} expected view_dim={}, got {}",
                            self.group_name, req_slot, evd, found.view_dim
                        ),
                    ));
                }
            }
        }
        Ok(())
    }
}

fn parse_required_slot_token(val: &str) -> Result<(u32, Option<u32>)> {
    if let Some((slot_s, dim_s)) = val.split_once(':') {
        let slot: u32 = slot_s
            .trim()
            .parse()
            .with_context(|| format!("invalid slot id in {:?}", val))?;
        let vd = match dim_s.trim().to_ascii_lowercase().as_str() {
            "buf" | "buffer" | "1" => VIEW_DIM_BUFFER,
            "tex2d" | "2d" | "4" => VIEW_DIM_TEX2D,
            "tex2darray" | "2darray" | "5" => VIEW_DIM_TEX2D_ARRAY,
            "tex3d" | "3d" | "8" => VIEW_DIM_TEX3D,
            "texcube" | "cube" | "9" => VIEW_DIM_TEXCUBE,
            other => bail!("unsupported view_dim tag {:?} in {:?}", other, val),
        };
        Ok((slot, Some(vd)))
    } else {
        let slot: u32 = val
            .trim()
            .parse()
            .with_context(|| format!("invalid require_slot {:?}", val))?;
        Ok((slot, None))
    }
}

fn parse_u32_auto(s: &str) -> Result<u32> {
    let t = s.trim();
    if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        Ok(u32::from_str_radix(hex, 16)?)
    } else {
        Ok(t.parse()?)
    }
}

fn parse_payload_token(val: &str) -> Result<CrossUavPayloadSpec> {
    // Forms:
    //   uav3:atlas2d:4x8[:tpr=1024][:fmt=62]
    //   uav3:stride:16[:base=4][:fmt=41]
    let parts: Vec<&str> = val.split(':').map(str::trim).collect();
    ensure!(
        parts.len() >= 3,
        "invalid payload spec {:?} (expected <uavN|SLOT>:atlas2d:<WxH> or <uavN|SLOT>:stride:<B>)",
        val
    );
    let target = parse_uav_target_ref(parts[0])?;
    let kind = parts[1].to_ascii_lowercase();
    let mut eval_fmt: Option<u32> = None;

    let layout = match kind.as_str() {
        "atlas2d" | "tile2d" => {
            let Some((w_s, h_s)) = parts[2].split_once('x').or_else(|| parts[2].split_once('X'))
            else {
                bail!("invalid atlas2d tile dimensions {:?} (expected WxH, e.g. 4x8)", parts[2]);
            };
            let tile_w: u32 = w_s.trim().parse()?;
            let tile_h: u32 = h_s.trim().parse()?;
            ensure!(tile_w >= 1 && tile_h >= 1, "atlas2d tile dimensions must be >= 1x1");
            let mut tiles_per_row = 0u32;
            for extra in &parts[3..] {
                if let Some(tpr_s) = extra.strip_prefix("tpr=") {
                    tiles_per_row = tpr_s.trim().parse()?;
                } else if let Some(fmt_s) = extra.strip_prefix("fmt=") {
                    eval_fmt = Some(fmt_s.trim().parse()?);
                } else {
                    bail!("unexpected extra clause {:?} in payload spec {:?}", extra, val);
                }
            }
            PayloadLayoutSpec::Atlas2D {
                tile_w,
                tile_h,
                tiles_per_row,
            }
        }
        "stride" | "linear" => {
            let stride_bytes: usize = parts[2].parse()?;
            ensure!(stride_bytes >= 1, "linear payload stride must be >= 1");
            let mut base_byte_offset = 0usize;
            for extra in &parts[3..] {
                if let Some(b_s) = extra.strip_prefix("base=") {
                    base_byte_offset = b_s.trim().parse()?;
                } else if let Some(fmt_s) = extra.strip_prefix("fmt=") {
                    eval_fmt = Some(fmt_s.trim().parse()?);
                } else {
                    bail!("unexpected extra clause {:?} in payload spec {:?}", extra, val);
                }
            }
            PayloadLayoutSpec::LinearStride {
                stride_bytes,
                base_byte_offset,
            }
        }
        other => bail!("unsupported payload layout kind {:?} in {:?}", other, val),
    };

    Ok(CrossUavPayloadSpec {
        target,
        layout,
        eval_fmt,
    })
}

/// Runtime buffer view for the index table (`uav5`) during evaluation.
#[derive(Debug, Clone)]
pub struct IndexTableView<'a> {
    pub label: String,
    pub oracle: &'a [u8],
    pub cand: &'a [u8],
    pub width: u32,
    pub height: u32,
    pub row_pitch: u32,
    pub elem_bytes: usize, // 2 or 4
}

/// Runtime buffer view for one linked payload UAV (`uav3`, `uav4`, ...) during evaluation.
#[derive(Debug, Clone)]
pub struct LinkedPayloadView<'a> {
    pub label: String,
    pub oracle: &'a [u8],
    pub cand: &'a [u8],
    pub width: u32,
    pub height: u32,
    pub row_pitch: u32,
    pub bpp: usize,
    pub layout: PayloadLayoutSpec,
    pub eval_fmt: Option<u32>,
}

/// Structured result of evaluating a cross-UAV indirect-index permutation group.
#[derive(Debug, Clone)]
pub struct CrossUavEvalResult {
    pub group_name: String,
    pub passed: bool,
    pub missing_input: bool,
    pub reason_code: String,
    pub fail_reasons: Vec<String>,
    pub logical_tiles_total: usize,
    pub inline_tiles: usize,
    pub allocated_tiles_oracle: usize,
    pub allocated_tiles_cand: usize,
    pub counter_oracle: Option<u32>,
    pub counter_cand: Option<u32>,
    pub permuted_tiles: usize,
    pub oob_indices: usize,
    pub duplicate_ids: usize,
    pub dangling_ids: usize,
    pub missing_tile_allocations: usize,
    pub inline_mismatches: usize,
    pub payload_tile_mismatches: usize,
    pub payload_byte_mismatches: usize,
    pub untouched_tail_mismatches: usize,
    pub top_diffs: Vec<DiffSample>,
}

impl CrossUavEvalResult {
    /// Converts this group evaluation into an [`EvalReport`] compatible with existing report rows.
    pub fn to_eval_report(&self, member_label: &str) -> EvalReport {
        let total_mismatches = self.oob_indices
            + self.duplicate_ids
            + self.dangling_ids
            + self.missing_tile_allocations
            + self.inline_mismatches
            + self.payload_byte_mismatches
            + self.untouched_tail_mismatches
            + usize::from(!self.passed && self.payload_tile_mismatches > 0 && self.payload_byte_mismatches == 0);
        EvalReport {
            domain: format!(
                "CrossUavIndirectPerm(group={},member={},tiles={},alloc={}/{},permuted={})",
                self.group_name,
                member_label,
                self.logical_tiles_total,
                self.allocated_tiles_oracle,
                self.allocated_tiles_cand,
                self.permuted_tiles
            ),
            passed: self.passed,
            fail_reasons: self.fail_reasons.clone(),
            total_elements: self.logical_tiles_total,
            total_channels: self.logical_tiles_total,
            nan_inf_count: 0,
            preexisting_nan_inf_count: 0,
            dark_black_dots: 0,
            mae: if self.passed { 0.0 } else { 1.0 },
            signed_me: 0.0,
            max_abs_err: total_mismatches as f64,
            max_rel_err_gt1: 0.0,
            dark_smape_p999: 0.0,
            dark_smape_max: 0.0,
            ulp_p999: 0,
            ulp_max: if self.passed { 0 } else { 1 },
            ulp_zero_pct: if self.passed { 100.0 } else { 0.0 },
            ulp_gt1_pct: 0.0,
            mean_ulp_signed: 0.0,
            psnr_db: if self.passed { 999.0 } else { 0.0 },
            ev4_psnr_db: if self.passed { 999.0 } else { 0.0 },
            ev6_psnr_db: if self.passed { 999.0 } else { 0.0 },
            ev4_max_de: 0.0,
            ev6_max_de: 0.0,
            bit_mismatches: total_mismatches,
            top_diffs: self.top_diffs.clone(),
        }
    }

    pub fn to_json(&self) -> String {
        let mut js = String::new();
        let _ = writeln!(&mut js, "{{");
        let _ = writeln!(&mut js, "  \"group_name\": \"{}\",", json_escape(&self.group_name));
        let _ = writeln!(
            &mut js,
            "  \"status\": \"{}\",",
            if self.missing_input {
                "MISSING_INPUT"
            } else if self.passed {
                "PASS"
            } else {
                "FAIL"
            }
        );
        let _ = writeln!(&mut js, "  \"overall_pass\": {},", self.passed);
        let _ = writeln!(&mut js, "  \"reason_code\": \"{}\",", json_escape(&self.reason_code));
        let _ = writeln!(&mut js, "  \"logical_tiles_total\": {},", self.logical_tiles_total);
        let _ = writeln!(&mut js, "  \"inline_tiles\": {},", self.inline_tiles);
        let _ = writeln!(&mut js, "  \"allocated_tiles_oracle\": {},", self.allocated_tiles_oracle);
        let _ = writeln!(&mut js, "  \"allocated_tiles_cand\": {},", self.allocated_tiles_cand);
        let _ = writeln!(
            &mut js,
            "  \"counter_oracle\": {},",
            self.counter_oracle.map_or_else(|| "null".to_string(), |v| v.to_string())
        );
        let _ = writeln!(
            &mut js,
            "  \"counter_cand\": {},",
            self.counter_cand.map_or_else(|| "null".to_string(), |v| v.to_string())
        );
        let _ = writeln!(&mut js, "  \"permuted_tiles\": {},", self.permuted_tiles);
        let _ = writeln!(&mut js, "  \"oob_indices\": {},", self.oob_indices);
        let _ = writeln!(&mut js, "  \"duplicate_ids\": {},", self.duplicate_ids);
        let _ = writeln!(&mut js, "  \"dangling_ids\": {},", self.dangling_ids);
        let _ = writeln!(&mut js, "  \"missing_tile_allocations\": {},", self.missing_tile_allocations);
        let _ = writeln!(&mut js, "  \"inline_mismatches\": {},", self.inline_mismatches);
        let _ = writeln!(&mut js, "  \"payload_tile_mismatches\": {},", self.payload_tile_mismatches);
        let _ = writeln!(&mut js, "  \"payload_byte_mismatches\": {},", self.payload_byte_mismatches);
        let _ = writeln!(&mut js, "  \"untouched_tail_mismatches\": {},", self.untouched_tail_mismatches);
        let reasons: Vec<String> = self
            .fail_reasons
            .iter()
            .map(|r| format!("\"{}\"", json_escape(r)))
            .collect();
        let _ = writeln!(&mut js, "  \"fail_reasons\": [{}]", reasons.join(", "));
        let _ = writeln!(&mut js, "}}");
        js
    }
}

fn read_index_elem(buf: &[u8], off: usize, elem_bytes: usize) -> Option<u32> {
    match elem_bytes {
        2 => buf.get(off..off + 2).map(|b| u32::from(u16::from_le_bytes(b.try_into().unwrap()))),
        4 => buf.get(off..off + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap())),
        _ => None,
    }
}

fn payload_capacity(p: &LinkedPayloadView<'_>) -> Result<usize> {
    match p.layout {
        PayloadLayoutSpec::Atlas2D {
            tile_w,
            tile_h,
            tiles_per_row,
        } => {
            ensure!(tile_w >= 1 && tile_h >= 1, "payload {} tile dims must be >= 1", p.label);
            ensure!(p.bpp >= 1, "payload {} bpp must be >= 1", p.label);
            let tpr = if tiles_per_row > 0 {
                tiles_per_row
            } else {
                p.width / tile_w
            };
            let trows = p.height / tile_h;
            ensure!(
                tpr >= 1 && trows >= 1,
                "payload {} atlas {}x{} too small for tile {}x{}",
                p.label,
                p.width,
                p.height,
                tile_w,
                tile_h
            );
            Ok((tpr as usize).saturating_mul(trows as usize))
        }
        PayloadLayoutSpec::LinearStride {
            stride_bytes,
            base_byte_offset,
        } => {
            ensure!(stride_bytes >= 1, "payload {} stride must be >= 1", p.label);
            let min_len = p.oracle.len().min(p.cand.len());
            if base_byte_offset > min_len {
                return Ok(0);
            }
            Ok((min_len - base_byte_offset) / stride_bytes)
        }
    }
}

fn extract_tile_bytes(p: &LinkedPayloadView<'_>, buf: &[u8], pid: usize) -> Option<Vec<u8>> {
    match p.layout {
        PayloadLayoutSpec::Atlas2D {
            tile_w,
            tile_h,
            tiles_per_row,
        } => {
            let tpr = if tiles_per_row > 0 {
                tiles_per_row as usize
            } else {
                (p.width / tile_w) as usize
            };
            if tpr == 0 {
                return None;
            }
            let trow = pid / tpr;
            let tcol = pid % tpr;
            let x0 = tcol.checked_mul(tile_w as usize)?;
            let y0 = trow.checked_mul(tile_h as usize)?;
            if x0 + (tile_w as usize) > p.width as usize || y0 + (tile_h as usize) > p.height as usize {
                return None;
            }
            let pitch = (p.row_pitch as usize).max((p.width as usize) * p.bpp);
            let row_bytes = (tile_w as usize) * p.bpp;
            let mut out = Vec::with_capacity(row_bytes * (tile_h as usize));
            for dy in 0..(tile_h as usize) {
                let off = (y0 + dy).checked_mul(pitch)?.checked_add(x0.checked_mul(p.bpp)?)?;
                let slice = buf.get(off..off + row_bytes)?;
                out.extend_from_slice(slice);
            }
            Some(out)
        }
        PayloadLayoutSpec::LinearStride {
            stride_bytes,
            base_byte_offset,
        } => {
            let off = base_byte_offset.checked_add(pid.checked_mul(stride_bytes)?)?;
            buf.get(off..off + stride_bytes).map(|s| s.to_vec())
        }
    }
}

fn compare_tile_payload(
    p: &LinkedPayloadView<'_>,
    ora_tile: &[u8],
    cand_tile: &[u8],
) -> Result<(bool, usize, String)> {
    if ora_tile.len() != cand_tile.len() {
        return Ok((
            false,
            ora_tile.len().max(cand_tile.len()),
            format!("tile byte len mismatch ora={} cand={}", ora_tile.len(), cand_tile.len()),
        ));
    }
    if let Some(fmt) = p.eval_fmt {
        if !matches!(classify_dxgi_format(fmt), MetricDomain::IntegerBits) {
            let bpp = dxgi_format_bpp(fmt).max(1);
            let elems = (ora_tile.len() / bpp).max(1) as u32;
            let (rep, _) = evaluate_uav_slice_with_mode(
                ora_tile,
                cand_tile,
                fmt,
                elems,
                1,
                ora_tile.len() as u32,
                1,
                &UnorderedMode::Ordered,
            )?;
            let mm = if rep.passed { 0 } else { 1 };
            return Ok((rep.passed, mm, rep.fail_reasons.join("; ")));
        }
    }
    let mut byte_mm = 0usize;
    let mut first_diff = String::new();
    for (i, (&a, &b)) in ora_tile.iter().zip(cand_tile.iter()).enumerate() {
        if a != b {
            if byte_mm == 0 {
                first_diff = format!("byte_off={i} ora=0x{a:02X} cand=0x{b:02X}");
            }
            byte_mm += 1;
        }
    }
    Ok((byte_mm == 0, byte_mm, first_diff))
}

/// Evaluates cross-UAV indirect-index permutation equivalence jointly across `index_view` and
/// every linked payload UAV in `payloads`.
#[allow(clippy::too_many_arguments)]
pub fn evaluate_cross_uav_permutation(
    spec: &CrossUavPermSpec,
    index_view: &IndexTableView<'_>,
    counter_vals: Option<(u32, u32)>,
    payloads: &[LinkedPayloadView<'_>],
) -> Result<CrossUavEvalResult> {
    let mut res = CrossUavEvalResult {
        group_name: spec.group_name.clone(),
        passed: false,
        missing_input: false,
        reason_code: "ok".to_string(),
        fail_reasons: Vec::new(),
        logical_tiles_total: 0,
        inline_tiles: 0,
        allocated_tiles_oracle: 0,
        allocated_tiles_cand: 0,
        counter_oracle: counter_vals.map(|v| v.0),
        counter_cand: counter_vals.map(|v| v.1),
        permuted_tiles: 0,
        oob_indices: 0,
        duplicate_ids: 0,
        dangling_ids: 0,
        missing_tile_allocations: 0,
        inline_mismatches: 0,
        payload_tile_mismatches: 0,
        payload_byte_mismatches: 0,
        untouched_tail_mismatches: 0,
        top_diffs: Vec::new(),
    };

    ensure!(
        !payloads.is_empty(),
        "evaluate_cross_uav_permutation requires >= 1 linked payload UAV"
    );
    ensure!(
        index_view.elem_bytes == 2 || index_view.elem_bytes == 4,
        "index UAV {} elem_bytes must be 2 or 4, got {}",
        index_view.label,
        index_view.elem_bytes
    );

    if index_view.oracle.is_empty() || index_view.cand.is_empty() {
        res.missing_input = true;
        res.reason_code = "missing_index_uav_data".to_string();
        res.fail_reasons
            .push(format!("index UAV {} buffer is empty", index_view.label));
        return Ok(res);
    }
    if index_view.oracle.len() != index_view.cand.len() {
        res.reason_code = "index_uav_size_mismatch".to_string();
        res.fail_reasons.push(format!(
            "index UAV {} byte length mismatch: oracle={} cand={}",
            index_view.label,
            index_view.oracle.len(),
            index_view.cand.len()
        ));
        return Ok(res);
    }

    let mut payload_caps = Vec::with_capacity(payloads.len());
    for p in payloads {
        if p.oracle.is_empty() || p.cand.is_empty() {
            res.missing_input = true;
            res.reason_code = "missing_payload_uav_data".to_string();
            res.fail_reasons
                .push(format!("linked payload UAV {} buffer is empty", p.label));
            return Ok(res);
        }
        if p.oracle.len() != p.cand.len() {
            res.reason_code = "payload_uav_size_mismatch".to_string();
            res.fail_reasons.push(format!(
                "linked payload UAV {} byte length mismatch: oracle={} cand={}",
                p.label,
                p.oracle.len(),
                p.cand.len()
            ));
            return Ok(res);
        }
        payload_caps.push(payload_capacity(p)?);
    }
    let min_payload_cap = payload_caps.iter().copied().min().unwrap_or(0);

    // 1. Validate counter match if counter UAV is configured
    if let Some((co, cc)) = counter_vals {
        if co != cc {
            res.fail_reasons.push(format!(
                "counter mismatch: oracle_valid_count={} != cand_valid_count={}",
                co, cc
            ));
        }
        if (co as usize) > min_payload_cap || (cc as usize) > min_payload_cap {
            res.oob_indices += 1;
            res.fail_reasons.push(format!(
                "counter exceeds linked payload capacity: oracle={} cand={} capacity={}",
                co, cc, min_payload_cap
            ));
        }
    }

    // 2. Scan every logical tile (x, y) in index_view
    let eff_w = index_view.width.max(1) as usize;
    let eff_h = index_view.height.max(1) as usize;
    let pitch = (index_view.row_pitch as usize).max(eff_w * index_view.elem_bytes);
    let required_idx_bytes = (eff_h - 1) * pitch + eff_w * index_view.elem_bytes;
    if index_view.oracle.len() < required_idx_bytes {
        res.missing_input = true;
        res.reason_code = "truncated_index_uav".to_string();
        res.fail_reasons.push(format!(
            "index UAV {} truncated: len={} < required={} ({}x{}, pitch={}, elem={})",
            index_view.label,
            index_view.oracle.len(),
            required_idx_bytes,
            eff_w,
            eff_h,
            pitch,
            index_view.elem_bytes
        ));
        return Ok(res);
    }

    let classify_raw = |raw: u32| -> Option<usize> {
        if spec.sentinel == Some(raw) {
            None
        } else if raw >= spec.id_base {
            Some((raw - spec.id_base) as usize)
        } else {
            None
        }
    };

    let mut ora_seen: BTreeMap<usize, (u32, u32)> = BTreeMap::new();
    let mut cand_seen: BTreeMap<usize, (u32, u32)> = BTreeMap::new();
    let mut allocated_pairs: Vec<(u32, u32, usize, usize)> = Vec::new();

    for y in 0..eff_h {
        let row_off = y * pitch;
        for x in 0..eff_w {
            res.logical_tiles_total += 1;
            let off = row_off + x * index_view.elem_bytes;
            let ora_raw = read_index_elem(index_view.oracle, off, index_view.elem_bytes).unwrap();
            let cand_raw = read_index_elem(index_view.cand, off, index_view.elem_bytes).unwrap();

            let ora_pid = classify_raw(ora_raw);
            let cand_pid = classify_raw(cand_raw);

            if let Some(op) = ora_pid {
                res.allocated_tiles_oracle += 1;
                if let Some(&(px, py)) = ora_seen.get(&op) {
                    res.duplicate_ids += 1;
                    if res.top_diffs.len() < 16 {
                        res.top_diffs.push(DiffSample {
                            x: x as u32,
                            y: y as u32,
                            z: 0,
                            score: 100.0,
                            detail: format!(
                                "oracle duplicate physical_id={} at ({},{}) and ({},{})",
                                op, px, py, x, y
                            ),
                        });
                    }
                } else {
                    ora_seen.insert(op, (x as u32, y as u32));
                }
            }
            if let Some(cp) = cand_pid {
                res.allocated_tiles_cand += 1;
                if let Some(&(px, py)) = cand_seen.get(&cp) {
                    res.duplicate_ids += 1;
                    if res.top_diffs.len() < 16 {
                        res.top_diffs.push(DiffSample {
                            x: x as u32,
                            y: y as u32,
                            z: 1,
                            score: 100.0,
                            detail: format!(
                                "cand duplicate physical_id={} at ({},{}) and ({},{})",
                                cp, px, py, x, y
                            ),
                        });
                    }
                } else {
                    cand_seen.insert(cp, (x as u32, y as u32));
                }
            }

            match (ora_pid, cand_pid) {
                (None, None) => {
                    res.inline_tiles += 1;
                    if ora_raw != cand_raw {
                        res.inline_mismatches += 1;
                        if res.top_diffs.len() < 16 {
                            res.top_diffs.push(DiffSample {
                                x: x as u32,
                                y: y as u32,
                                z: 0,
                                score: 10.0,
                                detail: format!(
                                    "inline/sentinel mismatch at ({},{}): ora=0x{:X} cand=0x{:X}",
                                    x, y, ora_raw, cand_raw
                                ),
                            });
                        }
                    }
                }
                (Some(op), None) => {
                    res.missing_tile_allocations += 1;
                    if res.top_diffs.len() < 16 {
                        res.top_diffs.push(DiffSample {
                            x: x as u32,
                            y: y as u32,
                            z: 0,
                            score: 50.0,
                            detail: format!(
                                "missing tile allocation in cand at ({},{}): ora_pid={} cand_raw=0x{:X}",
                                x, y, op, cand_raw
                            ),
                        });
                    }
                }
                (None, Some(cp)) => {
                    res.missing_tile_allocations += 1;
                    if res.top_diffs.len() < 16 {
                        res.top_diffs.push(DiffSample {
                            x: x as u32,
                            y: y as u32,
                            z: 1,
                            score: 50.0,
                            detail: format!(
                                "extra tile allocation in cand at ({},{}): ora_raw=0x{:X} cand_pid={}",
                                x, y, ora_raw, cp
                            ),
                        });
                    }
                }
                (Some(op), Some(cp)) => {
                    if op != cp {
                        res.permuted_tiles += 1;
                    }
                    allocated_pairs.push((x as u32, y as u32, op, cp));
                }
            }
        }
    }

    // 3. Validate allocation counts & counter consistency
    if res.allocated_tiles_oracle != res.allocated_tiles_cand {
        res.fail_reasons.push(format!(
            "allocated logical tile count mismatch: oracle={} cand={}",
            res.allocated_tiles_oracle, res.allocated_tiles_cand
        ));
    }
    let valid_limit_ora = counter_vals.map_or(res.allocated_tiles_oracle, |v| v.0 as usize);
    let valid_limit_cand = counter_vals.map_or(res.allocated_tiles_cand, |v| v.1 as usize);

    if let Some((co, cc)) = counter_vals {
        if (co as usize) != res.allocated_tiles_oracle {
            res.dangling_ids += (co as usize).abs_diff(res.allocated_tiles_oracle);
            res.fail_reasons.push(format!(
                "oracle counter ({}) != allocated logical tiles in {} ({}) [dangling/unreferenced IDs]",
                co, index_view.label, res.allocated_tiles_oracle
            ));
        }
        if (cc as usize) != res.allocated_tiles_cand {
            res.dangling_ids += (cc as usize).abs_diff(res.allocated_tiles_cand);
            res.fail_reasons.push(format!(
                "cand counter ({}) != allocated logical tiles in {} ({}) [dangling/unreferenced IDs]",
                cc, index_view.label, res.allocated_tiles_cand
            ));
        }
    }

    // 4. Strict OOB check across counter bound AND every linked payload UAV capacity
    let ora_bound = valid_limit_ora.min(min_payload_cap);
    let cand_bound = valid_limit_cand.min(min_payload_cap);
    for (&op, &(x, y)) in &ora_seen {
        if op >= min_payload_cap || (spec.require_dense_bijection && op >= ora_bound) {
            res.oob_indices += 1;
            if res.top_diffs.len() < 16 {
                res.top_diffs.push(DiffSample {
                    x,
                    y,
                    z: 0,
                    score: 200.0,
                    detail: format!(
                        "oracle OOB physical_id={} at ({},{}) [valid_bound={}, payload_cap={}]",
                        op, x, y, valid_limit_ora, min_payload_cap
                    ),
                });
            }
        }
    }
    for (&cp, &(x, y)) in &cand_seen {
        if cp >= min_payload_cap || (spec.require_dense_bijection && cp >= cand_bound) {
            res.oob_indices += 1;
            if res.top_diffs.len() < 16 {
                res.top_diffs.push(DiffSample {
                    x,
                    y,
                    z: 1,
                    score: 200.0,
                    detail: format!(
                        "cand OOB physical_id={} at ({},{}) [valid_bound={}, payload_cap={}]",
                        cp, x, y, valid_limit_cand, min_payload_cap
                    ),
                });
            }
        }
    }

    // 5. Strict dense bijection check: every ID in 0..valid_limit must be referenced exactly once!
    if spec.require_dense_bijection {
        let mut missing_ora_ids = 0usize;
        for id in 0..valid_limit_ora {
            if !ora_seen.contains_key(&id) {
                missing_ora_ids += 1;
                res.dangling_ids += 1;
                if res.top_diffs.len() < 16 {
                    res.top_diffs.push(DiffSample {
                        x: id as u32,
                        y: 0,
                        z: 0,
                        score: 90.0,
                        detail: format!("oracle dangling/unreferenced physical_id={} in 0..{}", id, valid_limit_ora),
                    });
                }
            }
        }
        let mut missing_cand_ids = 0usize;
        for id in 0..valid_limit_cand {
            if !cand_seen.contains_key(&id) {
                missing_cand_ids += 1;
                res.dangling_ids += 1;
                if res.top_diffs.len() < 16 {
                    res.top_diffs.push(DiffSample {
                        x: id as u32,
                        y: 0,
                        z: 1,
                        score: 90.0,
                        detail: format!("cand dangling/unreferenced physical_id={} in 0..{}", id, valid_limit_cand),
                    });
                }
            }
        }
        if missing_ora_ids > 0 || missing_cand_ids > 0 {
            res.fail_reasons.push(format!(
                "dangling_indirect_id: unreferenced IDs in 0..valid_count (oracle_dangling={} cand_dangling={})",
                missing_ora_ids, missing_cand_ids
            ));
        }
    }

    // 6. Cross-UAV linked payload verification: for every logical tile (x,y), verify ALL payload UAVs jointly!
    let mut per_payload_tile_mm = vec![0usize; payloads.len()];
    for &(x, y, op, cp) in &allocated_pairs {
        if op >= min_payload_cap || cp >= min_payload_cap {
            continue; // Already recorded as OOB above
        }
        for (pi, p) in payloads.iter().enumerate() {
            let Some(ora_tile) = extract_tile_bytes(p, p.oracle, op) else {
                res.oob_indices += 1;
                continue;
            };
            let Some(cand_tile) = extract_tile_bytes(p, p.cand, cp) else {
                res.oob_indices += 1;
                continue;
            };
            let (ok, byte_mm, detail) = compare_tile_payload(p, &ora_tile, &cand_tile)?;
            if !ok {
                per_payload_tile_mm[pi] += 1;
                res.payload_tile_mismatches += 1;
                res.payload_byte_mismatches += byte_mm;
                if res.top_diffs.len() < 16 {
                    res.top_diffs.push(DiffSample {
                        x,
                        y,
                        z: pi as u32,
                        score: 30.0 + byte_mm as f64,
                        detail: format!(
                            "payload {} mismatch at logical_tile=({},{}) ora_pid={} cand_pid={}: {}",
                            p.label, x, y, op, cp, detail
                        ),
                    });
                }
            }
        }
    }

    // 7. Untouched tail verification for unallocated payload slots [valid_limit..capacity)
    if spec.check_untouched_tail
        && valid_limit_ora == valid_limit_cand
        && res.oob_indices == 0
    {
        let used_ora: BTreeSet<usize> = ora_seen.keys().copied().collect();
        let used_cand: BTreeSet<usize> = cand_seen.keys().copied().collect();
        for (pi, p) in payloads.iter().enumerate() {
            let cap = payload_caps[pi];
            for pid in 0..cap {
                if used_ora.contains(&pid) || used_cand.contains(&pid) {
                    continue;
                }
                if let (Some(ot), Some(ct)) = (
                    extract_tile_bytes(p, p.oracle, pid),
                    extract_tile_bytes(p, p.cand, pid),
                ) {
                    if ot != ct {
                        res.untouched_tail_mismatches += 1;
                        if res.top_diffs.len() < 16 {
                            res.top_diffs.push(DiffSample {
                                x: pid as u32,
                                y: 0,
                                z: pi as u32,
                                score: 5.0,
                                detail: format!(
                                    "untouched unallocated slot pid={} modified in payload {}",
                                    pid, p.label
                                ),
                            });
                        }
                    }
                }
            }
        }
    }

    // Aggregate structured fail_reasons & primary reason_code
    if res.oob_indices > 0 {
        res.fail_reasons
            .push(format!("oob_indirect_index: count={} (must be 0)", res.oob_indices));
    }
    if res.duplicate_ids > 0 {
        res.fail_reasons
            .push(format!("duplicate_indirect_id: count={} (must be 0)", res.duplicate_ids));
    }
    if res.missing_tile_allocations > 0 {
        res.fail_reasons.push(format!(
            "tile_allocation_mismatch: missing_or_extra_tiles={} (must be 0)",
            res.missing_tile_allocations
        ));
    }
    if res.inline_mismatches > 0 {
        res.fail_reasons.push(format!(
            "inline_value_mismatch: count={} (must be 0)",
            res.inline_mismatches
        ));
    }
    if res.payload_tile_mismatches > 0 {
        let per_p: Vec<String> = payloads
            .iter()
            .zip(per_payload_tile_mm.iter())
            .filter(|(_, m)| **m > 0)
            .map(|(p, m)| format!("{}={}", p.label, m))
            .collect();
        res.fail_reasons.push(format!(
            "linked_payload_mismatch: tiles={} bytes={} [{}]",
            res.payload_tile_mismatches,
            res.payload_byte_mismatches,
            per_p.join(", ")
        ));
    }
    if res.untouched_tail_mismatches > 0 {
        res.fail_reasons.push(format!(
            "untouched_tail_mismatch: slots={} (must be 0)",
            res.untouched_tail_mismatches
        ));
    }

    res.passed = res.fail_reasons.is_empty();
    if !res.passed {
        res.reason_code = if res.oob_indices > 0 {
            "oob_indirect_index"
        } else if res.duplicate_ids > 0 {
            "duplicate_indirect_id"
        } else if res.dangling_ids > 0 {
            "dangling_indirect_id"
        } else if res.missing_tile_allocations > 0 {
            "tile_allocation_mismatch"
        } else if res.inline_mismatches > 0 {
            "inline_value_mismatch"
        } else if res.payload_tile_mismatches > 0 {
            "linked_payload_mismatch"
        } else if res.untouched_tail_mismatches > 0 {
            "untouched_tail_mismatch"
        } else {
            "cross_uav_perm_mismatch"
        }
        .to_string();
    }
    Ok(res)
}

/// Standalone offline cross-UAV fixture manifest (for `--verify-cross-uav <manifest.txt>`).
///
/// Key=value text format (100% pure CPU, zero GPU/WARP):
/// ```text
/// # G6CROSSUAV1
/// group=b690_shadowmask
/// id_base=256
/// sentinel=none
/// require_pool0=1
/// pool0_atlas_present=1
/// dense=1
/// check_tail=1
/// counter=cnt_ora.bin,cnt_cand.bin,0
/// index=uav5,4,4,16,4,uav5_ora.bin,uav5_cand.bin
/// payload=uav3,atlas2d,4,8,0,16,16,16,1,none,uav3_ora.bin,uav3_cand.bin
/// payload=uav4,atlas2d,4,8,0,16,16,16,1,none,uav4_ora.bin,uav4_cand.bin
/// ```
pub fn run_standalone_cross_uav_manifest(manifest_path: &Path) -> Result<CrossUavEvalResult> {
    let base_dir = manifest_path.parent().unwrap_or_else(|| Path::new("."));
    let resolve = |raw: &str| -> PathBuf {
        let p = PathBuf::from(raw.trim());
        if p.is_absolute() { p } else { base_dir.join(p) }
    };

    if !manifest_path.is_file() {
        return Ok(make_missing_result(
            "cross_uav",
            "missing_manifest",
            format!("cross-UAV manifest missing: {}", manifest_path.display()),
        ));
    }
    let text = std::fs::read_to_string(manifest_path)
        .with_context(|| format!("reading cross-UAV manifest {}", manifest_path.display()))?;

    let mut group_name = "cross_uav".to_string();
    let mut id_base = 0u32;
    let mut sentinel: Option<u32> = None;
    let mut require_pool0 = false;
    let mut pool0_present = false;
    let mut dense = true;
    let mut check_tail = true;
    let mut required_files: Vec<PathBuf> = Vec::new();
    let mut counter_spec: Option<(PathBuf, PathBuf, usize)> = None;
    let mut index_spec: Option<(String, u32, u32, u32, usize, PathBuf, PathBuf)> = None;
    struct RawPayloadEntry {
        label: String,
        layout: PayloadLayoutSpec,
        width: u32,
        height: u32,
        row_pitch: u32,
        bpp: usize,
        eval_fmt: Option<u32>,
        ora_path: PathBuf,
        cand_path: PathBuf,
    }
    let mut raw_payloads: Vec<RawPayloadEntry> = Vec::new();

    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        let val = v.trim();
        match k.trim().to_ascii_lowercase().as_str() {
            "group" | "name" => group_name = val.to_string(),
            "id_base" => id_base = parse_u32_auto(val)?,
            "sentinel" => {
                if !val.eq_ignore_ascii_case("none") && val != "-" {
                    sentinel = Some(parse_u32_auto(val)?);
                }
            }
            "require_pool0" => {
                require_pool0 = matches!(val.to_ascii_lowercase().as_str(), "1" | "true" | "yes");
            }
            "pool0_atlas_present" => {
                pool0_present = matches!(val.to_ascii_lowercase().as_str(), "1" | "true" | "yes");
            }
            "require_file" => {
                if !val.is_empty() && val != "-" {
                    required_files.push(resolve(val));
                }
            }
            "dense" | "require_dense_bijection" => {
                dense = matches!(val.to_ascii_lowercase().as_str(), "1" | "true" | "yes");
            }
            "check_tail" | "check_untouched_tail" => {
                check_tail = matches!(val.to_ascii_lowercase().as_str(), "1" | "true" | "yes");
            }
            "counter" => {
                let p: Vec<&str> = val.split(',').map(str::trim).collect();
                ensure!(p.len() == 3, "counter requires 3 fields: ora_file,cand_file,byte_off");
                counter_spec = Some((resolve(p[0]), resolve(p[1]), p[2].parse()?));
            }
            "index" => {
                let p: Vec<&str> = val.split(',').map(str::trim).collect();
                ensure!(
                    p.len() == 7,
                    "index requires 7 fields: label,w,h,row_pitch,elem_bytes,ora_file,cand_file"
                );
                index_spec = Some((
                    p[0].to_string(),
                    p[1].parse()?,
                    p[2].parse()?,
                    p[3].parse()?,
                    p[4].parse()?,
                    resolve(p[5]),
                    resolve(p[6]),
                ));
            }
            "payload" => {
                let p: Vec<&str> = val.split(',').map(str::trim).collect();
                ensure!(p.len() >= 2, "invalid payload line {:?}", line);
                let label = p[0].to_string();
                let kind = p[1].to_ascii_lowercase();
                if kind == "atlas2d" {
                    ensure!(
                        p.len() == 12,
                        "atlas2d payload requires 12 fields: label,atlas2d,tile_w,tile_h,tpr,w,h,row_pitch,bpp,fmt|none,ora,cand"
                    );
                    let eval_fmt = if p[9].eq_ignore_ascii_case("none") || p[9] == "-" {
                        None
                    } else {
                        Some(p[9].parse()?)
                    };
                    raw_payloads.push(RawPayloadEntry {
                        label,
                        layout: PayloadLayoutSpec::Atlas2D {
                            tile_w: p[2].parse()?,
                            tile_h: p[3].parse()?,
                            tiles_per_row: p[4].parse()?,
                        },
                        width: p[5].parse()?,
                        height: p[6].parse()?,
                        row_pitch: p[7].parse()?,
                        bpp: p[8].parse()?,
                        eval_fmt,
                        ora_path: resolve(p[10]),
                        cand_path: resolve(p[11]),
                    });
                } else if kind == "stride" || kind == "linear" {
                    ensure!(
                        p.len() == 7,
                        "stride payload requires 7 fields: label,stride,stride_bytes,base_off,fmt|none,ora,cand"
                    );
                    let eval_fmt = if p[4].eq_ignore_ascii_case("none") || p[4] == "-" {
                        None
                    } else {
                        Some(p[4].parse()?)
                    };
                    raw_payloads.push(RawPayloadEntry {
                        label,
                        layout: PayloadLayoutSpec::LinearStride {
                            stride_bytes: p[2].parse()?,
                            base_byte_offset: p[3].parse()?,
                        },
                        width: 1,
                        height: 1,
                        row_pitch: 0,
                        bpp: 1,
                        eval_fmt,
                        ora_path: resolve(p[5]),
                        cand_path: resolve(p[6]),
                    });
                } else {
                    bail!("unknown payload kind {:?} in {:?}", kind, line);
                }
            }
            _ => {}
        }
    }

    // Strict capture completeness gates: NEVER return PASS when required real inputs (e.g. pool0) are absent!
    if require_pool0 && !pool0_present {
        return Ok(make_missing_result(
            &group_name,
            "missing_pool0_bindless_atlas",
            format!(
                "cross-UAV manifest '{}' declares require_pool0=1 but pool0_atlas_present=0 (cannot mark PASS with missing pool0 shadow-map atlas)",
                group_name
            ),
        ));
    }
    for rf in &required_files {
        if !rf.is_file() || std::fs::metadata(rf).map(|m| m.len()).unwrap_or(0) == 0 {
            return Ok(make_missing_result(
                &group_name,
                "missing_required_capture_input",
                format!("required capture input missing or empty: {}", rf.display()),
            ));
        }
    }
    let Some((idx_label, idx_w, idx_h, idx_pitch, idx_elem_b, idx_ora_p, idx_cand_p)) = index_spec
    else {
        return Ok(make_missing_result(
            &group_name,
            "missing_index_uav",
            "cross-UAV manifest missing index= entry".to_string(),
        ));
    };
    if raw_payloads.is_empty() {
        return Ok(make_missing_result(
            &group_name,
            "missing_payload_uav",
            "cross-UAV manifest requires at least one payload= entry".to_string(),
        ));
    }
    if !idx_ora_p.is_file() || !idx_cand_p.is_file() {
        return Ok(make_missing_result(
            &group_name,
            "missing_index_uav_file",
            format!(
                "index UAV file missing: ora={} cand={}",
                idx_ora_p.display(),
                idx_cand_p.display()
            ),
        ));
    }
    let idx_ora = std::fs::read(&idx_ora_p)?;
    let idx_cand = std::fs::read(&idx_cand_p)?;

    let counter_vals = if let Some((co_p, cc_p, off)) = counter_spec {
        if !co_p.is_file() || !cc_p.is_file() {
            return Ok(make_missing_result(
                &group_name,
                "missing_counter_uav_file",
                format!("counter UAV file missing: ora={} cand={}", co_p.display(), cc_p.display()),
            ));
        }
        let cob = std::fs::read(&co_p)?;
        let ccb = std::fs::read(&cc_p)?;
        if off + 4 > cob.len() || off + 4 > ccb.len() {
            return Ok(make_missing_result(
                &group_name,
                "truncated_counter_uav",
                format!("counter buffer too small for offset {}: ora={} cand={}", off, cob.len(), ccb.len()),
            ));
        }
        let vo = u32::from_le_bytes(cob[off..off + 4].try_into().unwrap());
        let vc = u32::from_le_bytes(ccb[off..off + 4].try_into().unwrap());
        Some((vo, vc))
    } else {
        None
    };

    let mut payload_bufs: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(raw_payloads.len());
    for rp in &raw_payloads {
        if !rp.ora_path.is_file() || !rp.cand_path.is_file() {
            return Ok(make_missing_result(
                &group_name,
                "missing_payload_uav_file",
                format!(
                    "payload {} file missing: ora={} cand={}",
                    rp.label,
                    rp.ora_path.display(),
                    rp.cand_path.display()
                ),
            ));
        }
        payload_bufs.push((std::fs::read(&rp.ora_path)?, std::fs::read(&rp.cand_path)?));
    }

    let spec = CrossUavPermSpec {
        group_name: group_name.clone(),
        index_target: UavTargetRef::Idx(0),
        id_base,
        sentinel,
        counter: None,
        payloads: raw_payloads
            .iter()
            .enumerate()
            .map(|(i, rp)| CrossUavPayloadSpec {
                target: UavTargetRef::Idx(i + 1),
                layout: rp.layout.clone(),
                eval_fmt: rp.eval_fmt,
            })
            .collect(),
        require_pool0,
        pool0_profile: None,
        required_slots: Vec::new(),
        strict_pool0: false,
        require_dense_bijection: dense,
        check_untouched_tail: check_tail,
    };

    let index_view = IndexTableView {
        label: idx_label,
        oracle: &idx_ora,
        cand: &idx_cand,
        width: idx_w,
        height: idx_h,
        row_pitch: idx_pitch,
        elem_bytes: idx_elem_b,
    };
    let payload_views: Vec<LinkedPayloadView<'_>> = raw_payloads
        .iter()
        .zip(payload_bufs.iter())
        .map(|(rp, (ob, cb))| LinkedPayloadView {
            label: rp.label.clone(),
            oracle: ob,
            cand: cb,
            width: rp.width,
            height: rp.height,
            row_pitch: rp.row_pitch,
            bpp: rp.bpp,
            layout: rp.layout.clone(),
            eval_fmt: rp.eval_fmt,
        })
        .collect();

    evaluate_cross_uav_permutation(&spec, &index_view, counter_vals, &payload_views)
}

fn make_missing_result(group_name: &str, reason_code: &str, detail: String) -> CrossUavEvalResult {
    CrossUavEvalResult {
        group_name: group_name.to_string(),
        passed: false,
        missing_input: true,
        reason_code: reason_code.to_string(),
        fail_reasons: vec![detail],
        logical_tiles_total: 0,
        inline_tiles: 0,
        allocated_tiles_oracle: 0,
        allocated_tiles_cand: 0,
        counter_oracle: None,
        counter_cand: None,
        permuted_tiles: 0,
        oob_indices: 0,
        duplicate_ids: 0,
        dangling_ids: 0,
        missing_tile_allocations: 0,
        inline_mismatches: 0,
        payload_tile_mismatches: 0,
        payload_byte_mismatches: 0,
        untouched_tail_mismatches: 0,
        top_diffs: Vec::new(),
    }
}
