//! Offline `RBF0` (`rage__fwuiPrefab`) PC Settings UI Prefab Cooker (`data.rpf:602`).
//!
//! Pure offline asset conversion (`AGENTS.md §2`, zero runtime hooks, zero self-drawn overlays):
//! 1. **PC Stepper Layout (`settings_list_item_stepper`, `_stepper_raw_text`, `_stepper_language`)**:
//!    Transforms Rockstar's console stepper layout (`Value  X / Y  < >`) into standard PC layout
//!    (`<  Value  >`), removing `TXT_StepperCountX`, `TXT_StepperDivider`, and `TXT_StepperCountY`,
//!    sandwiching centered `TXT_StepperLabel` directly between symmetric `PAN_ArrowLeft` and
//!    `PAN_ArrowRight` inside `SP_Stepper`, and updating `uiBehaviorStyledStateMultiTarget` and
//!    narration paths accordingly.
//! 2. **PC Keybind / Value-Link Right Column (`settings_list_item_value_link`)**:
//!    Adds a right-aligned `@IsRichText = true` `UIText` (`TXT_RightValue`, Grid `@column = 3`,
//!    `HAlign = RIGHT`) bound to `Transition` via `pc_settings+button_right_text` (`0xcf0d89bb`),
//!    styled by `common_controls+list_item_text_body_conversion` so focus flips text to dark ink.
//!    Keybinding rows display left-aligned action names and right-aligned PC vector keycap icons
//!    (`~INPUT_PCKEY_<100..199>~`) or live capture prompts, while vanilla/action buttons return `""`
//!    and stay visually identical to Rockstar's original links.

use anyhow::{Context, Result, bail};
use std::collections::HashMap;

pub const PREFAB_ID_STEPPER: &str = "settings_menu/controls/list_items/settings_list_item_stepper";
pub const PREFAB_ID_STEPPER_RAW: &str =
    "settings_menu/controls/list_items/settings_list_item_stepper_raw_text";
pub const PREFAB_ID_STEPPER_LANG: &str =
    "settings_menu/controls/list_items/settings_list_item_stepper_language";
pub const PREFAB_ID_VALUE_LINK: &str =
    "settings_menu/controls/list_items/settings_list_item_value_link";

pub const CONVERTER_BUTTON_RIGHT_TEXT: &str = "pc_settings+button_right_text";

// =============================================================================
// 1. Byte-Exact RAGE `RBF0` (v1 & GTA VI v2 `0xFFFB 0x0001`) AST Codec
// =============================================================================

#[derive(Clone, Debug, PartialEq)]
pub struct RbfDoc {
    pub v2_hdr: Option<[u8; 4]>,
    pub root: RbfElem,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RbfElem {
    pub name: String,
    pub unk: u32,
    pub xml_attr_count: u16,
    pub items: Vec<RbfItem>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum RbfItem {
    Elem(RbfElem),
    Raw { dt: u8, bytes: Vec<u8> },
    Prop { name: String, val: RbfVal },
}

#[derive(Clone, Debug, PartialEq)]
pub enum RbfVal {
    Int(u64),
    Bool(bool),
    Float(f64),
    Vec3([f64; 3]),
    Str(Vec<u8>),
}

impl RbfElem {
    fn new(name: &str, xml_attr_count: u16, items: Vec<RbfItem>) -> Self {
        Self {
            name: name.to_string(),
            unk: 0,
            xml_attr_count,
            items,
        }
    }

    fn text_elem(name: &str, text: &str) -> Self {
        let mut bytes = text.as_bytes().to_vec();
        bytes.push(0);
        Self::new(name, 0, vec![RbfItem::Raw { dt: 0xFF, bytes }])
    }

    fn raw_text(&self) -> Option<&str> {
        for it in &self.items {
            if let RbfItem::Raw { bytes, .. } = it {
                let trimmed = bytes.strip_suffix(&[0]).unwrap_or(bytes);
                return std::str::from_utf8(trimmed).ok();
            }
        }
        None
    }

    fn set_raw_text(&mut self, text: &str) {
        let mut bytes = text.as_bytes().to_vec();
        bytes.push(0);
        for it in &mut self.items {
            if let RbfItem::Raw { bytes: b, .. } = it {
                *b = bytes;
                return;
            }
        }
        self.items.push(RbfItem::Raw { dt: 0xFF, bytes });
    }

    fn type_attr(&self) -> Option<&str> {
        for it in &self.items {
            if let RbfItem::Prop {
                name,
                val: RbfVal::Str(s),
            } = it
                && name == "type"
            {
                return std::str::from_utf8(s).ok();
            }
        }
        None
    }

    fn child_text(&self, tag: &str) -> Option<&str> {
        self.find_child(tag).and_then(RbfElem::raw_text)
    }

    fn find_child(&self, tag: &str) -> Option<&RbfElem> {
        self.items.iter().find_map(|it| match it {
            RbfItem::Elem(e) if e.name == tag => Some(e),
            _ => None,
        })
    }

    fn find_child_mut(&mut self, tag: &str) -> Option<&mut RbfElem> {
        self.items.iter_mut().find_map(|it| match it {
            RbfItem::Elem(e) if e.name == tag => Some(e),
            _ => None,
        })
    }

    fn find_named_item_index(&self, ui_name: &str) -> Option<usize> {
        self.items.iter().position(|it| {
            matches!(it, RbfItem::Elem(e) if e.name == "Item" && e.child_text("Name") == Some(ui_name))
        })
    }

    fn find_named_item_mut(&mut self, ui_name: &str) -> Option<&mut RbfElem> {
        let idx = self.find_named_item_index(ui_name)?;
        match &mut self.items[idx] {
            RbfItem::Elem(e) => Some(e),
            _ => None,
        }
    }

    fn remove_prop(&mut self, prop_name: &str) {
        self.items
            .retain(|it| !matches!(it, RbfItem::Prop { name, .. } if name == prop_name));
    }

    fn set_float_prop(&mut self, prop_name: &str, v: f64) {
        for it in &mut self.items {
            if let RbfItem::Prop { name, val } = it
                && name == prop_name
            {
                *val = RbfVal::Float(v);
                return;
            }
        }
        // Insert float layout props before the first child element (matching Rockstar order).
        let insert_at = self
            .items
            .iter()
            .position(|it| !matches!(it, RbfItem::Prop { .. }))
            .unwrap_or(self.items.len());
        self.items.insert(
            insert_at,
            RbfItem::Prop {
                name: prop_name.to_string(),
                val: RbfVal::Float(v),
            },
        );
    }

    fn set_child_text(&mut self, tag: &str, text: &str) {
        if let Some(ch) = self.find_child_mut(tag) {
            ch.set_raw_text(text);
        } else {
            self.items.push(RbfItem::Elem(RbfElem::text_elem(tag, text)));
        }
    }
}

pub fn decode_rbf0(data: &[u8]) -> Result<RbfDoc> {
    if data.len() < 8 || &data[0..4] != b"RBF0" {
        bail!("not an RBF0 document");
    }
    let mut pos = 4usize;
    let v2_hdr = if data[4] == 0xFB && data[5] == 0xFF {
        let hdr = [data[4], data[5], data[6], data[7]];
        pos = 8;
        Some(hdr)
    } else {
        None
    };
    let is_v2 = v2_hdr.is_some();

    let ru8 = |p: &mut usize| -> Result<u8> {
        let v = *data.get(*p).context("RBF0 EOF reading u8")?;
        *p += 1;
        Ok(v)
    };
    let ru16 = |p: &mut usize| -> Result<u16> {
        let s = data.get(*p..*p + 2).context("RBF0 EOF reading u16")?;
        *p += 2;
        Ok(u16::from_le_bytes([s[0], s[1]]))
    };
    let ru32 = |p: &mut usize| -> Result<u32> {
        let s = data.get(*p..*p + 4).context("RBF0 EOF reading u32")?;
        *p += 4;
        Ok(u32::from_le_bytes(s.try_into().unwrap()))
    };
    let ru64 = |p: &mut usize| -> Result<u64> {
        let s = data.get(*p..*p + 8).context("RBF0 EOF reading u64")?;
        *p += 8;
        Ok(u64::from_le_bytes(s.try_into().unwrap()))
    };
    let rf32 = |p: &mut usize| -> Result<f32> {
        let s = data.get(*p..*p + 4).context("RBF0 EOF reading f32")?;
        *p += 4;
        Ok(f32::from_le_bytes(s.try_into().unwrap()))
    };
    let rf64 = |p: &mut usize| -> Result<f64> {
        let s = data.get(*p..*p + 8).context("RBF0 EOF reading f64")?;
        *p += 8;
        Ok(f64::from_le_bytes(s.try_into().unwrap()))
    };

    let mut descs: Vec<String> = Vec::with_capacity(64);
    let mut stack: Vec<RbfElem> = Vec::with_capacity(16);
    let mut root: Option<RbfElem> = None;

    while pos < data.len() {
        let di = ru8(&mut pos)?;
        if di == 0xFF {
            let dt = ru8(&mut pos)?;
            if dt != 0xFF {
                bail!("unexpected RBF0 end tag 0xFF 0x{dt:02x} at {pos:#x}");
            }
            let finished = stack.pop().context("RBF0 stack underflow")?;
            if let Some(parent) = stack.last_mut() {
                parent.items.push(RbfItem::Elem(finished));
            } else {
                root = Some(finished);
            }
            continue;
        }
        if di == 0xFD {
            let dt = ru8(&mut pos)?;
            let blen = ru32(&mut pos)? as usize;
            let bytes = data
                .get(pos..pos + blen)
                .context("RBF0 EOF reading raw payload")?
                .to_vec();
            pos += blen;
            let parent = stack.last_mut().context("RBF0 raw outside element")?;
            parent.items.push(RbfItem::Raw { dt, bytes });
            continue;
        }

        let (desc_idx, dt) = if di == 0xFE {
            let d16 = ru16(&mut pos)? as usize;
            let dt = ru8(&mut pos)?;
            (d16, dt)
        } else {
            let dt = ru8(&mut pos)?;
            (di as usize, dt)
        };

        let name = if desc_idx == descs.len() {
            let nlen = ru16(&mut pos)? as usize;
            let nb = data
                .get(pos..pos + nlen)
                .context("RBF0 EOF reading descriptor name")?;
            pos += nlen;
            let s = std::str::from_utf8(nb)
                .context("non-UTF8 RBF0 descriptor name")?
                .to_string();
            descs.push(s.clone());
            s
        } else if desc_idx < descs.len() {
            descs[desc_idx].clone()
        } else {
            bail!(
                "RBF0 descriptor index {desc_idx} out of range (len={}) at {pos:#x}",
                descs.len()
            );
        };

        match dt {
            0x00 => {
                let unk = ru32(&mut pos)?;
                let xml_attr_count = ru16(&mut pos)?;
                stack.push(RbfElem {
                    name,
                    unk,
                    xml_attr_count,
                    items: Vec::new(),
                });
            }
            0x10 => {
                let v = if is_v2 {
                    ru64(&mut pos)?
                } else {
                    ru32(&mut pos)? as u64
                };
                stack
                    .last_mut()
                    .context("RBF0 int outside element")?
                    .items
                    .push(RbfItem::Prop {
                        name,
                        val: RbfVal::Int(v),
                    });
            }
            0x20 => {
                stack
                    .last_mut()
                    .context("RBF0 true outside element")?
                    .items
                    .push(RbfItem::Prop {
                        name,
                        val: RbfVal::Bool(true),
                    });
            }
            0x30 => {
                stack
                    .last_mut()
                    .context("RBF0 false outside element")?
                    .items
                    .push(RbfItem::Prop {
                        name,
                        val: RbfVal::Bool(false),
                    });
            }
            0x40 => {
                let v = if is_v2 {
                    rf64(&mut pos)?
                } else {
                    rf32(&mut pos)? as f64
                };
                stack
                    .last_mut()
                    .context("RBF0 float outside element")?
                    .items
                    .push(RbfItem::Prop {
                        name,
                        val: RbfVal::Float(v),
                    });
            }
            0x50 => {
                let v = if is_v2 {
                    [rf64(&mut pos)?, rf64(&mut pos)?, rf64(&mut pos)?]
                } else {
                    [
                        rf32(&mut pos)? as f64,
                        rf32(&mut pos)? as f64,
                        rf32(&mut pos)? as f64,
                    ]
                };
                stack
                    .last_mut()
                    .context("RBF0 vec3 outside element")?
                    .items
                    .push(RbfItem::Prop {
                        name,
                        val: RbfVal::Vec3(v),
                    });
            }
            0x60 => {
                let slen = ru16(&mut pos)? as usize;
                let s = data
                    .get(pos..pos + slen)
                    .context("RBF0 EOF reading string prop")?
                    .to_vec();
                pos += slen;
                stack
                    .last_mut()
                    .context("RBF0 string outside element")?
                    .items
                    .push(RbfItem::Prop {
                        name,
                        val: RbfVal::Str(s),
                    });
            }
            _ => bail!("unsupported RBF0 data type 0x{dt:02x} for '{name}' at {pos:#x}"),
        }
    }

    if !stack.is_empty() {
        bail!("unclosed RBF0 elements remaining: {}", stack.len());
    }
    let root = root.context("empty RBF0 document")?;
    Ok(RbfDoc { v2_hdr, root })
}

pub fn encode_rbf0(doc: &RbfDoc) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(8192);
    out.extend_from_slice(b"RBF0");
    if let Some(hdr) = doc.v2_hdr {
        out.extend_from_slice(&hdr);
    }
    let is_v2 = doc.v2_hdr.is_some();
    let mut desc_map: HashMap<String, usize> = HashMap::with_capacity(64);

    fn emit_ref(out: &mut Vec<u8>, desc_map: &mut HashMap<String, usize>, name: &str, dt: u8) {
        if let Some(&idx) = desc_map.get(name) {
            if idx < 0xFD {
                out.push(idx as u8);
                out.push(dt);
            } else {
                out.push(0xFE);
                out.extend_from_slice(&(idx as u16).to_le_bytes());
                out.push(dt);
            }
        } else {
            let idx = desc_map.len();
            desc_map.insert(name.to_string(), idx);
            let nb = name.as_bytes();
            if idx < 0xFD {
                out.push(idx as u8);
                out.push(dt);
            } else {
                out.push(0xFE);
                out.extend_from_slice(&(idx as u16).to_le_bytes());
                out.push(dt);
            }
            out.extend_from_slice(&(nb.len() as u16).to_le_bytes());
            out.extend_from_slice(nb);
        }
    }

    fn emit_elem(
        out: &mut Vec<u8>,
        desc_map: &mut HashMap<String, usize>,
        is_v2: bool,
        elem: &RbfElem,
    ) {
        emit_ref(out, desc_map, &elem.name, 0x00);
        out.extend_from_slice(&elem.unk.to_le_bytes());
        out.extend_from_slice(&elem.xml_attr_count.to_le_bytes());
        for it in &elem.items {
            match it {
                RbfItem::Elem(child) => emit_elem(out, desc_map, is_v2, child),
                RbfItem::Raw { dt, bytes } => {
                    out.push(0xFD);
                    out.push(*dt);
                    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
                    out.extend_from_slice(bytes);
                }
                RbfItem::Prop { name, val } => match val {
                    RbfVal::Int(v) => {
                        emit_ref(out, desc_map, name, 0x10);
                        if is_v2 {
                            out.extend_from_slice(&v.to_le_bytes());
                        } else {
                            out.extend_from_slice(&(*v as u32).to_le_bytes());
                        }
                    }
                    RbfVal::Bool(true) => emit_ref(out, desc_map, name, 0x20),
                    RbfVal::Bool(false) => emit_ref(out, desc_map, name, 0x30),
                    RbfVal::Float(v) => {
                        emit_ref(out, desc_map, name, 0x40);
                        if is_v2 {
                            out.extend_from_slice(&v.to_le_bytes());
                        } else {
                            out.extend_from_slice(&(*v as f32).to_le_bytes());
                        }
                    }
                    RbfVal::Vec3(v) => {
                        emit_ref(out, desc_map, name, 0x50);
                        for f in v {
                            if is_v2 {
                                out.extend_from_slice(&f.to_le_bytes());
                            } else {
                                out.extend_from_slice(&(*f as f32).to_le_bytes());
                            }
                        }
                    }
                    RbfVal::Str(s) => {
                        emit_ref(out, desc_map, name, 0x60);
                        out.extend_from_slice(&(s.len() as u16).to_le_bytes());
                        out.extend_from_slice(s);
                    }
                },
            }
        }
        out.push(0xFF);
        out.push(0xFF);
    }

    emit_elem(&mut out, &mut desc_map, is_v2, &doc.root);
    Ok(out)
}

// =============================================================================
// 2. Fast Prefab Detection & PC Settings Layout Transforms
// =============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetPrefabKind {
    Stepper,
    StepperRaw,
    StepperLang,
    ValueLink,
}

impl TargetPrefabKind {
    pub fn prefab_id(self) -> &'static str {
        match self {
            Self::Stepper => PREFAB_ID_STEPPER,
            Self::StepperRaw => PREFAB_ID_STEPPER_RAW,
            Self::StepperLang => PREFAB_ID_STEPPER_LANG,
            Self::ValueLink => PREFAB_ID_VALUE_LINK,
        }
    }
}

/// Fast zero-allocation header check (`O(1)`): identifies whether raw bytes are one of our 4
/// target `rage__fwuiPrefab` RBF0 files inside `data.rpf:602`.
pub fn detect_target_prefab_kind(raw: &[u8]) -> Option<TargetPrefabKind> {
    if raw.len() < 96 || &raw[0..4] != b"RBF0" {
        return None;
    }
    let head = &raw[..raw.len().min(200)];
    if contains_subslice(head, b"settings_menu/controls/list_items/settings_list_item_stepper\0") {
        Some(TargetPrefabKind::Stepper)
    } else if contains_subslice(
        head,
        b"settings_menu/controls/list_items/settings_list_item_stepper_raw_text\0",
    ) {
        Some(TargetPrefabKind::StepperRaw)
    } else if contains_subslice(
        head,
        b"settings_menu/controls/list_items/settings_list_item_stepper_language\0",
    ) {
        Some(TargetPrefabKind::StepperLang)
    } else if contains_subslice(
        head,
        b"settings_menu/controls/list_items/settings_list_item_value_link\0",
    ) {
        Some(TargetPrefabKind::ValueLink)
    } else {
        None
    }
}

#[inline]
fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

pub fn is_uncooked_pc_ui_prefab(raw: &[u8]) -> Option<TargetPrefabKind> {
    let kind = detect_target_prefab_kind(raw)?;
    match kind {
        TargetPrefabKind::Stepper
        | TargetPrefabKind::StepperRaw
        | TargetPrefabKind::StepperLang => {
            if verify_cooked_stepper_bytes(raw).is_ok() {
                None
            } else {
                Some(kind)
            }
        }
        TargetPrefabKind::ValueLink => {
            if verify_cooked_value_link_bytes(raw).is_ok() {
                None
            } else {
                Some(kind)
            }
        }
    }
}

pub fn cook_pc_ui_prefab_bytes(raw: &[u8]) -> Result<(TargetPrefabKind, Vec<u8>)> {
    let kind = detect_target_prefab_kind(raw).context("not a target settings UI prefab")?;
    let mut doc = decode_rbf0(raw)?;
    match kind {
        TargetPrefabKind::Stepper
        | TargetPrefabKind::StepperRaw
        | TargetPrefabKind::StepperLang => {
            transform_stepper_doc(&mut doc)?;
        }
        TargetPrefabKind::ValueLink => {
            transform_value_link_doc(&mut doc)?;
        }
    }
    let cooked = encode_rbf0(&doc)?;
    match kind {
        TargetPrefabKind::Stepper
        | TargetPrefabKind::StepperRaw
        | TargetPrefabKind::StepperLang => verify_cooked_stepper_bytes(&cooked)?,
        TargetPrefabKind::ValueLink => verify_cooked_value_link_bytes(&cooked)?,
    }
    Ok((kind, cooked))
}

fn transform_stepper_doc(doc: &mut RbfDoc) -> Result<()> {
    let prefab_obj = doc
        .root
        .find_child_mut("PrefabObject")
        .context("stepper prefab missing PrefabObject")?;

    // 1. Update BehaviorSet: drop TXT_StepperCountX/Divider/CountY and retarget TXT_StepperLabel
    //    to `GRD_StepperContent.SP_Stepper.TXT_StepperLabel`.
    if let Some(bset) = prefab_obj.find_child_mut("BehaviorSet")
        && let Some(behaviors) = bset.find_child_mut("Behaviors")
    {
        for it in &mut behaviors.items {
            let RbfItem::Elem(beh) = it else { continue };
            match beh.type_attr() {
                Some("uiBehaviorStyledStateMultiTarget") => {
                    if let Some(contexts) = beh.find_child_mut("Contexts") {
                        contexts.items.retain(|ctx_it| {
                            if let RbfItem::Elem(ctx) = ctx_it
                                && let Some(p) = ctx.child_text("Path")
                            {
                                return !p.contains("TXT_StepperCountX")
                                    && !p.contains("TXT_StepperDivider")
                                    && !p.contains("TXT_StepperCountY");
                            }
                            true
                        });
                        for ctx_it in &mut contexts.items {
                            if let RbfItem::Elem(ctx) = ctx_it
                                && ctx.child_text("Path")
                                    == Some("GRD_StepperContent.TXT_StepperLabel")
                            {
                                ctx.set_child_text(
                                    "Path",
                                    "GRD_StepperContent.SP_Stepper.TXT_StepperLabel",
                                );
                            }
                        }
                    }
                }
                Some("rage__fwuiNarrationSourceOnReactionBehavior") => {
                    if let Some(sources) = beh.find_child_mut("Sources") {
                        sources.items.retain(|src_it| {
                            if let RbfItem::Elem(src) = src_it
                                && src.type_attr() == Some("rage__fwuiAggregateNarrationSource")
                            {
                                return false;
                            }
                            true
                        });
                        for src_it in &mut sources.items {
                            if let RbfItem::Elem(src) = src_it
                                && let Some(ctx) = src.find_child_mut("Context")
                                && ctx.child_text("Path")
                                    == Some("GRD_StepperContent.TXT_StepperLabel")
                            {
                                ctx.set_child_text(
                                    "Path",
                                    "GRD_StepperContent.SP_Stepper.TXT_StepperLabel",
                                );
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    // 2. Transform GRD_StepperContent:
    //    Move TXT_StepperLabel into SP_Stepper cleanly sandwiched as [PAN_ArrowLeft, TXT_StepperLabel, PAN_ArrowRight]
    //    and drop TXT_StepperCountX, TXT_StepperDivider, TXT_StepperCountY.
    let top_children = prefab_obj
        .find_child_mut("Children")
        .context("stepper PrefabObject missing Children")?;
    let grd = top_children
        .find_named_item_mut("GRD_StepperContent")
        .context("stepper missing GRD_StepperContent")?;

    // Collapse GRD_StepperContent from 2 columns to 1 AUTO column (SP_Stepper only).
    if let Some(spec) = grd.find_child_mut("SpecializedLayoutParams")
        && let Some(cols) = spec.find_child_mut("columns")
    {
        cols.items.truncate(1);
    }

    let grd_children = grd
        .find_child_mut("Children")
        .context("GRD_StepperContent missing Children")?;
    let lbl_idx = grd_children
        .find_named_item_index("TXT_StepperLabel")
        .context("GRD_StepperContent missing TXT_StepperLabel")?;
    let RbfItem::Elem(mut txt_label) = grd_children.items.remove(lbl_idx) else {
        bail!("TXT_StepperLabel not an element");
    };

    // Strip GridChildParams (no longer direct Grid child) and center between < and >.
    txt_label
        .items
        .retain(|it| !matches!(it, RbfItem::Elem(e) if e.name == "DependencyLayoutParams"));
    if let Some(lp) = txt_label.find_child_mut("LayoutParams") {
        lp.remove_prop("rightMargin");
        lp.remove_prop("leftMargin");
        lp.set_float_prop("leftMargin", 8.0);
        lp.set_float_prop("rightMargin", 8.0);
        lp.set_float_prop("minWidth", 220.0);
        lp.set_float_prop("maxWidth", 680.0);
        lp.set_child_text("horizontalAlignment", "HALIGN_CENTER");
        lp.set_child_text("verticalAlignment", "VALIGN_CENTER");
    }
    txt_label.set_child_text("HAlign", "CENTER");

    let sp = grd_children
        .find_named_item_mut("SP_Stepper")
        .context("GRD_StepperContent missing SP_Stepper")?;
    if let Some(dep) = sp.find_child_mut("DependencyLayoutParams") {
        dep.remove_prop("column");
    }

    let sp_children = sp
        .find_child_mut("Children")
        .context("SP_Stepper missing Children")?;
    let left_idx = sp_children
        .find_named_item_index("PAN_ArrowLeft")
        .context("SP_Stepper missing PAN_ArrowLeft")?;
    let RbfItem::Elem(mut arrow_left) = sp_children.items.remove(left_idx) else {
        bail!("PAN_ArrowLeft not an element");
    };
    let right_idx = sp_children
        .find_named_item_index("PAN_ArrowRight")
        .context("SP_Stepper missing PAN_ArrowRight")?;
    let RbfItem::Elem(mut arrow_right) = sp_children.items.remove(right_idx) else {
        bail!("PAN_ArrowRight not an element");
    };

    // Symmetric arrow panels flanking TXT_StepperLabel cleanly.
    if let Some(lp) = arrow_left.find_child_mut("LayoutParams") {
        lp.remove_prop("leftMargin");
        lp.remove_prop("rightMargin");
        lp.set_float_prop("rightMargin", 4.0);
        lp.set_float_prop("width", 48.0);
        lp.set_float_prop("height", 64.0);
        lp.set_child_text("horizontalAlignment", "HALIGN_CENTER");
        lp.set_child_text("verticalAlignment", "VALIGN_CENTER");
    }
    if let Some(ch) = arrow_left.find_child_mut("Children")
        && let Some(img) = ch.find_named_item_mut("IMG_ArrowLeft")
        && let Some(lp) = img.find_child_mut("LayoutParams")
    {
        lp.remove_prop("rightMargin");
        lp.remove_prop("leftMargin");
        lp.set_float_prop("topMargin", 4.0);
    }

    if let Some(lp) = arrow_right.find_child_mut("LayoutParams") {
        lp.remove_prop("leftMargin");
        lp.remove_prop("rightMargin");
        lp.set_float_prop("leftMargin", 4.0);
        lp.set_float_prop("rightMargin", 8.0);
        lp.set_float_prop("width", 48.0);
        lp.set_float_prop("height", 64.0);
        lp.set_child_text("horizontalAlignment", "HALIGN_CENTER");
        lp.set_child_text("verticalAlignment", "VALIGN_CENTER");
    }
    if let Some(ch) = arrow_right.find_child_mut("Children")
        && let Some(img) = ch.find_named_item_mut("IMG_ArrowRight")
        && let Some(lp) = img.find_child_mut("LayoutParams")
    {
        lp.remove_prop("rightMargin");
        lp.remove_prop("leftMargin");
        lp.set_float_prop("topMargin", 4.0);
    }

    // Replace SP_Stepper children with exact `[ < , OptionLabel , > ]` (zero X / Y counters!).
    sp_children.items = vec![
        RbfItem::Elem(arrow_left),
        RbfItem::Elem(txt_label),
        RbfItem::Elem(arrow_right),
    ];

    Ok(())
}

fn transform_value_link_doc(doc: &mut RbfDoc) -> Result<()> {
    let prefab_obj = doc
        .root
        .find_child_mut("PrefabObject")
        .context("value_link prefab missing PrefabObject")?;

    // 1. Add styled-state behavior for TXT_RightValue so white focus highlight bar turns text dark.
    if let Some(bset) = prefab_obj.find_child_mut("BehaviorSet")
        && let Some(behaviors) = bset.find_child_mut("Behaviors")
    {
        let already = behaviors.items.iter().any(|it| {
            matches!(
                it,
                RbfItem::Elem(e)
                    if e.type_attr() == Some("uiBehaviorStyledState")
                        && e.find_child("Context").and_then(|c| c.child_text("Path"))
                            == Some("TXT_RightValue")
            )
        });
        if !already {
            let styled_beh = RbfElem::new(
                "Item",
                1,
                vec![
                    RbfItem::Prop {
                        name: "type".to_string(),
                        val: RbfVal::Str(b"uiBehaviorStyledState".to_vec()),
                    },
                    RbfItem::Elem(RbfElem::new(
                        "StyleConversion",
                        0,
                        vec![RbfItem::Elem(RbfElem::text_elem(
                            "SourceID",
                            "common_controls+list_item_text_body_conversion",
                        ))],
                    )),
                    RbfItem::Elem(RbfElem::new(
                        "Context",
                        0,
                        vec![
                            RbfItem::Elem(RbfElem::text_elem("PathType", "PATH_LOCAL")),
                            RbfItem::Elem(RbfElem::text_elem("Path", "TXT_RightValue")),
                        ],
                    )),
                ],
            );
            behaviors.items.push(RbfItem::Elem(styled_beh));
        }
    }

    // 2. Append right-aligned RichText UIText (`TXT_RightValue`) at Grid column 3, matching
    //    `settings_list_item_value`'s `TXT_Value` layout (`MENU_LISTITEM_LAYOUT_PARAMS` 5-col grid)
    //    and bound to `Transition` via `pc_settings+button_right_text`.
    let children = prefab_obj
        .find_child_mut("Children")
        .context("value_link PrefabObject missing Children")?;
    if children.find_named_item_index("TXT_RightValue").is_none() {
        let right_text = RbfElem::new(
            "Item",
            1,
            vec![
                RbfItem::Prop {
                    name: "type".to_string(),
                    val: RbfVal::Str(b"UIText".to_vec()),
                },
                RbfItem::Elem(RbfElem::new(
                    "LayoutParams",
                    0,
                    vec![
                        RbfItem::Elem(RbfElem::text_elem("widthContentMode", "CONTENT_MODE_AUTO")),
                        RbfItem::Elem(RbfElem::text_elem(
                            "heightContentMode",
                            "CONTENT_MODE_AUTO",
                        )),
                        RbfItem::Elem(RbfElem::text_elem(
                            "horizontalAlignment",
                            "HALIGN_STRETCH",
                        )),
                        RbfItem::Elem(RbfElem::text_elem("verticalAlignment", "VALIGN_CENTER")),
                    ],
                )),
                RbfItem::Elem(RbfElem::new(
                    "BindingSet",
                    0,
                    vec![RbfItem::Elem(RbfElem::new(
                        "LinkRequests",
                        0,
                        vec![RbfItem::Elem(RbfElem::new(
                            "Item",
                            0,
                            vec![
                                RbfItem::Elem(RbfElem::new(
                                    "MemberPath",
                                    0,
                                    vec![
                                        RbfItem::Elem(RbfElem::text_elem("PathType", "PATH_LOCAL")),
                                        RbfItem::Elem(RbfElem::text_elem("Path", "Text")),
                                    ],
                                )),
                                RbfItem::Elem(RbfElem::new(
                                    "BindingSetup",
                                    0,
                                    vec![RbfItem::Elem(RbfElem::text_elem("Path", "Transition"))],
                                )),
                                RbfItem::Elem(RbfElem::text_elem(
                                    "ConversionID",
                                    CONVERTER_BUTTON_RIGHT_TEXT,
                                )),
                            ],
                        ))],
                    ))],
                )),
                RbfItem::Elem(RbfElem::new(
                    "DependencyLayoutParams",
                    1,
                    vec![
                        RbfItem::Prop {
                            name: "type".to_string(),
                            val: RbfVal::Str(b"rage__GridChildParams".to_vec()),
                        },
                        RbfItem::Prop {
                            name: "column".to_string(),
                            val: RbfVal::Int(3),
                        },
                    ],
                )),
                RbfItem::Elem(RbfElem::text_elem("Style", "MENU_TEXT_NEUTRAL_ENABLED")),
                RbfItem::Elem(RbfElem::text_elem("Name", "TXT_RightValue")),
                RbfItem::Elem(RbfElem::text_elem("HAlign", "RIGHT")),
                RbfItem::Prop {
                    name: "IsRichText".to_string(),
                    val: RbfVal::Bool(true),
                },
            ],
        );
        children.items.push(RbfItem::Elem(right_text));
    }

    Ok(())
}

// =============================================================================
// 3. Independent Structural Verification
// =============================================================================

pub fn verify_cooked_stepper_bytes(raw: &[u8]) -> Result<()> {
    let doc = decode_rbf0(raw)?;
    let prefab_obj = doc
        .root
        .find_child("PrefabObject")
        .context("missing PrefabObject")?;
    let top_children = prefab_obj
        .find_child("Children")
        .context("missing Children")?;
    let grd = top_children
        .items
        .iter()
        .find_map(|it| match it {
            RbfItem::Elem(e) if e.child_text("Name") == Some("GRD_StepperContent") => Some(e),
            _ => None,
        })
        .context("missing GRD_StepperContent")?;
    let grd_ch = grd
        .find_child("Children")
        .context("GRD_StepperContent missing Children")?;
    let sp = grd_ch
        .items
        .iter()
        .find_map(|it| match it {
            RbfItem::Elem(e) if e.child_text("Name") == Some("SP_Stepper") => Some(e),
            _ => None,
        })
        .context("missing SP_Stepper")?;
    let sp_ch = sp
        .find_child("Children")
        .context("SP_Stepper missing Children")?;
    let names: Vec<Option<&str>> = sp_ch
        .items
        .iter()
        .filter_map(|it| match it {
            RbfItem::Elem(e) => Some(e.child_text("Name")),
            _ => None,
        })
        .collect();
    if names != vec![Some("PAN_ArrowLeft"), Some("TXT_StepperLabel"), Some("PAN_ArrowRight")] {
        bail!("unexpected SP_Stepper children order: {names:?}");
    }
    if contains_subslice(raw, b"TXT_StepperCountX")
        || contains_subslice(raw, b"TXT_StepperDivider")
        || contains_subslice(raw, b"TXT_StepperCountY")
    {
        bail!("stale TXT_StepperCount* node still present in stepper prefab");
    }
    Ok(())
}

pub fn verify_cooked_value_link_bytes(raw: &[u8]) -> Result<()> {
    let doc = decode_rbf0(raw)?;
    let prefab_obj = doc
        .root
        .find_child("PrefabObject")
        .context("missing PrefabObject")?;
    let children = prefab_obj
        .find_child("Children")
        .context("missing Children")?;
    let right = children
        .items
        .iter()
        .find_map(|it| match it {
            RbfItem::Elem(e) if e.child_text("Name") == Some("TXT_RightValue") => Some(e),
            _ => None,
        })
        .context("value_link missing TXT_RightValue")?;
    if right.child_text("HAlign") != Some("RIGHT") {
        bail!("TXT_RightValue missing HAlign=RIGHT");
    }
    let has_rich = right.items.iter().any(|it| {
        matches!(
            it,
            RbfItem::Prop {
                name,
                val: RbfVal::Bool(true)
            } if name == "IsRichText"
        )
    });
    if !has_rich {
        bail!("TXT_RightValue missing IsRichText=true");
    }
    if !contains_subslice(raw, CONVERTER_BUTTON_RIGHT_TEXT.as_bytes()) {
        bail!("TXT_RightValue missing pc_settings+button_right_text binding");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_synthetic_stepper_rbf() -> Vec<u8> {
        let mk_ctx = |p: &str| {
            RbfItem::Elem(RbfElem::new(
                "Item",
                0,
                vec![
                    RbfItem::Elem(RbfElem::text_elem("PathType", "PATH_LOCAL")),
                    RbfItem::Elem(RbfElem::text_elem("Path", p)),
                ],
            ))
        };
        let doc = RbfDoc {
            v2_hdr: Some([0xFB, 0xFF, 0x01, 0x00]),
            root: RbfElem::new(
                "rage__fwuiPrefab",
                0,
                vec![
                    RbfItem::Elem(RbfElem::text_elem("Id", PREFAB_ID_STEPPER)),
                    RbfItem::Elem(RbfElem::new(
                        "PrefabObject",
                        1,
                        vec![
                            RbfItem::Prop {
                                name: "type".to_string(),
                                val: RbfVal::Str(b"rage__fwuiGrid".to_vec()),
                            },
                            RbfItem::Elem(RbfElem::new(
                                "BehaviorSet",
                                0,
                                vec![RbfItem::Elem(RbfElem::new(
                                    "Behaviors",
                                    0,
                                    vec![RbfItem::Elem(RbfElem::new(
                                        "Item",
                                        1,
                                        vec![
                                            RbfItem::Prop {
                                                name: "type".to_string(),
                                                val: RbfVal::Str(
                                                    b"uiBehaviorStyledStateMultiTarget".to_vec(),
                                                ),
                                            },
                                            RbfItem::Elem(RbfElem::new(
                                                "Contexts",
                                                0,
                                                vec![
                                                    mk_ctx("GRD_StepperContent.TXT_StepperLabel"),
                                                    mk_ctx("GRD_StepperContent.SP_Stepper.TXT_StepperCountX"),
                                                    mk_ctx("GRD_StepperContent.SP_Stepper.TXT_StepperDivider"),
                                                    mk_ctx("GRD_StepperContent.SP_Stepper.TXT_StepperCountY"),
                                                    mk_ctx("GRD_StepperContent.SP_Stepper.PAN_ArrowLeft.IMG_ArrowLeft"),
                                                    mk_ctx("GRD_StepperContent.SP_Stepper.PAN_ArrowRight.IMG_ArrowRight"),
                                                ],
                                            )),
                                        ],
                                    ))],
                                ))],
                            )),
                            RbfItem::Elem(RbfElem::new(
                                "Children",
                                0,
                                vec![RbfItem::Elem(RbfElem::new(
                                    "Item",
                                    1,
                                    vec![
                                        RbfItem::Prop {
                                            name: "type".to_string(),
                                            val: RbfVal::Str(b"rage__fwuiGrid".to_vec()),
                                        },
                                        RbfItem::Elem(RbfElem::new(
                                            "SpecializedLayoutParams",
                                            1,
                                            vec![
                                                RbfItem::Prop {
                                                    name: "type".to_string(),
                                                    val: RbfVal::Str(b"rage__GridParams".to_vec()),
                                                },
                                                RbfItem::Elem(RbfElem::new(
                                                    "columns",
                                                    0,
                                                    vec![
                                                        RbfItem::Elem(RbfElem::new("Item", 0, vec![])),
                                                        RbfItem::Elem(RbfElem::new("Item", 0, vec![])),
                                                    ],
                                                )),
                                            ],
                                        )),
                                        RbfItem::Elem(RbfElem::text_elem(
                                            "Name",
                                            "GRD_StepperContent",
                                        )),
                                        RbfItem::Elem(RbfElem::new(
                                            "Children",
                                            0,
                                            vec![
                                                RbfItem::Elem(RbfElem::new(
                                                    "Item",
                                                    1,
                                                    vec![
                                                        RbfItem::Prop {
                                                            name: "type".to_string(),
                                                            val: RbfVal::Str(b"UIText".to_vec()),
                                                        },
                                                        RbfItem::Elem(RbfElem::new(
                                                            "LayoutParams",
                                                            0,
                                                            vec![
                                                                RbfItem::Prop {
                                                                    name: "rightMargin".to_string(),
                                                                    val: RbfVal::Float(32.0),
                                                                },
                                                                RbfItem::Elem(RbfElem::text_elem(
                                                                    "horizontalAlignment",
                                                                    "HALIGN_RIGHT",
                                                                )),
                                                                RbfItem::Elem(RbfElem::text_elem(
                                                                    "verticalAlignment",
                                                                    "VALIGN_TOP",
                                                                )),
                                                            ],
                                                        )),
                                                        RbfItem::Elem(RbfElem::new(
                                                            "DependencyLayoutParams",
                                                            1,
                                                            vec![RbfItem::Prop {
                                                                name: "type".to_string(),
                                                                val: RbfVal::Str(
                                                                    b"rage__GridChildParams"
                                                                        .to_vec(),
                                                                ),
                                                            }],
                                                        )),
                                                        RbfItem::Elem(RbfElem::text_elem(
                                                            "Name",
                                                            "TXT_StepperLabel",
                                                        )),
                                                    ],
                                                )),
                                                RbfItem::Elem(RbfElem::new(
                                                    "Item",
                                                    1,
                                                    vec![
                                                        RbfItem::Prop {
                                                            name: "type".to_string(),
                                                            val: RbfVal::Str(
                                                                b"rage__fwuiStackPanel".to_vec(),
                                                            ),
                                                        },
                                                        RbfItem::Elem(RbfElem::new(
                                                            "DependencyLayoutParams",
                                                            1,
                                                            vec![
                                                                RbfItem::Prop {
                                                                    name: "type".to_string(),
                                                                    val: RbfVal::Str(
                                                                        b"rage__GridChildParams"
                                                                            .to_vec(),
                                                                    ),
                                                                },
                                                                RbfItem::Prop {
                                                                    name: "column".to_string(),
                                                                    val: RbfVal::Int(1),
                                                                },
                                                            ],
                                                        )),
                                                        RbfItem::Elem(RbfElem::text_elem(
                                                            "Name",
                                                            "SP_Stepper",
                                                        )),
                                                        RbfItem::Elem(RbfElem::new(
                                                            "Children",
                                                            0,
                                                            vec![
                                                                RbfItem::Elem(RbfElem::new(
                                                                    "Item",
                                                                    1,
                                                                    vec![
                                                                        RbfItem::Prop {
                                                                            name: "type".to_string(),
                                                                            val: RbfVal::Str(
                                                                                b"UIText".to_vec(),
                                                                            ),
                                                                        },
                                                                        RbfItem::Elem(
                                                                            RbfElem::text_elem(
                                                                                "Name",
                                                                                "TXT_StepperCountX",
                                                                            ),
                                                                        ),
                                                                    ],
                                                                )),
                                                                RbfItem::Elem(RbfElem::new(
                                                                    "Item",
                                                                    1,
                                                                    vec![
                                                                        RbfItem::Prop {
                                                                            name: "type".to_string(),
                                                                            val: RbfVal::Str(
                                                                                b"rage__fwuiPanel"
                                                                                    .to_vec(),
                                                                            ),
                                                                        },
                                                                        RbfItem::Elem(
                                                                            RbfElem::new(
                                                                                "LayoutParams",
                                                                                0,
                                                                                vec![],
                                                                            ),
                                                                        ),
                                                                        RbfItem::Elem(
                                                                            RbfElem::text_elem(
                                                                                "Name",
                                                                                "PAN_ArrowLeft",
                                                                            ),
                                                                        ),
                                                                    ],
                                                                )),
                                                                RbfItem::Elem(RbfElem::new(
                                                                    "Item",
                                                                    1,
                                                                    vec![
                                                                        RbfItem::Prop {
                                                                            name: "type".to_string(),
                                                                            val: RbfVal::Str(
                                                                                b"rage__fwuiPanel"
                                                                                    .to_vec(),
                                                                            ),
                                                                        },
                                                                        RbfItem::Elem(
                                                                            RbfElem::new(
                                                                                "LayoutParams",
                                                                                0,
                                                                                vec![],
                                                                            ),
                                                                        ),
                                                                        RbfItem::Elem(
                                                                            RbfElem::text_elem(
                                                                                "Name",
                                                                                "PAN_ArrowRight",
                                                                            ),
                                                                        ),
                                                                    ],
                                                                )),
                                                            ],
                                                        )),
                                                    ],
                                                )),
                                            ],
                                        )),
                                    ],
                                ))],
                            )),
                        ],
                    )),
                ],
            ),
        };
        encode_rbf0(&doc).unwrap()
    }

    #[test]
    fn stepper_cook_and_idempotency() {
        let orig = build_synthetic_stepper_rbf();
        assert_eq!(is_uncooked_pc_ui_prefab(&orig), Some(TargetPrefabKind::Stepper));
        let (kind, cooked) = cook_pc_ui_prefab_bytes(&orig).unwrap();
        assert_eq!(kind, TargetPrefabKind::Stepper);
        verify_cooked_stepper_bytes(&cooked).unwrap();
        // Idempotent: already cooked returns None
        assert_eq!(is_uncooked_pc_ui_prefab(&cooked), None);
        // Byte-exact round-trip of cooked output
        let reparsed = decode_rbf0(&cooked).unwrap();
        assert_eq!(encode_rbf0(&reparsed).unwrap(), cooked);
    }

    #[test]
    fn value_link_cook_and_idempotency() {
        let doc = RbfDoc {
            v2_hdr: Some([0xFB, 0xFF, 0x01, 0x00]),
            root: RbfElem::new(
                "rage__fwuiPrefab",
                0,
                vec![
                    RbfItem::Elem(RbfElem::text_elem("Id", PREFAB_ID_VALUE_LINK)),
                    RbfItem::Elem(RbfElem::new(
                        "PrefabObject",
                        1,
                        vec![
                            RbfItem::Prop {
                                name: "type".to_string(),
                                val: RbfVal::Str(b"rage__fwuiGrid".to_vec()),
                            },
                            RbfItem::Elem(RbfElem::new(
                                "BehaviorSet",
                                0,
                                vec![RbfItem::Elem(RbfElem::new("Behaviors", 0, vec![]))],
                            )),
                            RbfItem::Elem(RbfElem::new("Children", 0, vec![])),
                        ],
                    )),
                ],
            ),
        };
        let orig = encode_rbf0(&doc).unwrap();
        assert_eq!(is_uncooked_pc_ui_prefab(&orig), Some(TargetPrefabKind::ValueLink));
        let (kind, cooked) = cook_pc_ui_prefab_bytes(&orig).unwrap();
        assert_eq!(kind, TargetPrefabKind::ValueLink);
        verify_cooked_value_link_bytes(&cooked).unwrap();
        assert_eq!(is_uncooked_pc_ui_prefab(&cooked), None);
        let reparsed = decode_rbf0(&cooked).unwrap();
        assert_eq!(encode_rbf0(&reparsed).unwrap(), cooked);
    }
}
