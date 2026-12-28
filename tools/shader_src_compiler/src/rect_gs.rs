//! Clean-room dynamic OSG1-driven `rect_list_gs` HLSL generator for VS overrides (Step 3+).
//! Step 2 migrates compute shaders only; this module is reserved and unit-tested so any future
//! VS override that alters OSG1 automatically emits a matching signed GS into `src.pak.rect_gs`.

use anyhow::{Result, bail, ensure};
use std::fmt::Write;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Osg1Element {
    pub semantic_name: String,
    pub semantic_index: u32,
    pub system_value_type: u32,
    pub component_type: u32, // 1=uint, 2=sint, 3=float
    pub register: u32,
    pub mask: u8,
    pub rw_mask: u8,
}

/// Parses a DXBC `OSG1` (Output Signature v1) chunk into structured elements.
pub fn parse_osg1(osg1: &[u8]) -> Result<Vec<Osg1Element>> {
    ensure!(osg1.len() >= 8, "OSG1 chunk too short ({} bytes)", osg1.len());
    let param_count = u32::from_le_bytes(osg1[0..4].try_into()?) as usize;
    let _param_offset = u32::from_le_bytes(osg1[4..8].try_into()?);
    // OSG1 entries are 32 bytes each (stream, name_off, sem_idx, sys_val, comp_type, reg, mask/rw, min_prec)
    ensure!(
        8 + param_count * 32 <= osg1.len(),
        "OSG1 truncated: param_count={} len={}",
        param_count,
        osg1.len()
    );
    let mut out = Vec::with_capacity(param_count);
    for i in 0..param_count {
        let o = 8 + i * 32;
        let _stream = u32::from_le_bytes(osg1[o..o + 4].try_into()?);
        let name_off = u32::from_le_bytes(osg1[o + 4..o + 8].try_into()?) as usize;
        let semantic_index = u32::from_le_bytes(osg1[o + 8..o + 12].try_into()?);
        let system_value_type = u32::from_le_bytes(osg1[o + 12..o + 16].try_into()?);
        let component_type = u32::from_le_bytes(osg1[o + 16..o + 20].try_into()?);
        let register = u32::from_le_bytes(osg1[o + 20..o + 24].try_into()?);
        let mask = osg1[o + 24];
        let rw_mask = osg1[o + 25];

        ensure!(name_off < osg1.len(), "OSG1 semantic name offset out of range");
        let name_end = osg1[name_off..]
            .iter()
            .position(|&b| b == 0)
            .map(|p| name_off + p)
            .unwrap_or(osg1.len());
        let semantic_name = std::str::from_utf8(&osg1[name_off..name_end])?.to_string();
        out.push(Osg1Element {
            semantic_name,
            semantic_index,
            system_value_type,
            component_type,
            register,
            mask,
            rw_mask,
        });
    }
    Ok(out)
}

fn hlsl_type(comp_type: u32, mask: u8) -> Result<&'static str> {
    let lanes = mask.count_ones();
    let scalar = match comp_type {
        1 => "uint",
        2 => "int",
        3 => "float",
        other => bail!("unsupported OSG1 component_type {}", other),
    };
    Ok(match (scalar, lanes) {
        ("uint", 1) => "uint",
        ("uint", 2) => "uint2",
        ("uint", 3) => "uint3",
        ("uint", 4) => "uint4",
        ("int", 1) => "int",
        ("int", 2) => "int2",
        ("int", 3) => "int3",
        ("int", 4) => "int4",
        ("float", 1) => "float",
        ("float", 2) => "float2",
        ("float", 3) => "float3",
        ("float", 4) => "float4",
        _ => bail!("invalid OSG1 mask {:#x}", mask),
    })
}

/// Generates clean-room HLSL geometry shader expanding a 3-vertex rect list primitive into a
/// 4-vertex triangle strip (`v3 = a + b - corner` for float attributes, flat vertex 0 for ints).
pub fn generate_rect_list_gs_hlsl(elements: &[Osg1Element]) -> Result<String> {
    let mut s = String::new();
    writeln!(&mut s, "// Auto-generated clean-room rect-list GS from VS OSG1 signature")?;
    writeln!(&mut s, "struct VsOut {{")?;
    let mut pos_field = None;
    for (idx, e) in elements.iter().enumerate() {
        let ty = hlsl_type(e.component_type, e.mask)?;
        let sem = if e.semantic_name.eq_ignore_ascii_case("SV_Position") {
            pos_field = Some(format!("f{}", idx));
            "SV_Position".to_string()
        } else {
            format!("{}{}", e.semantic_name, e.semantic_index)
        };
        let interp = if e.component_type != 3 { "nointerpolation " } else { "" };
        writeln!(&mut s, "    {}{} f{} : {};", interp, ty, idx, sem)?;
    }
    writeln!(&mut s, "}};\n")?;
    let pos_f = pos_field.ok_or_else(|| anyhow::anyhow!("OSG1 missing SV_Position"))?;

    writeln!(&mut s, "[maxvertexcount(4)]")?;
    writeln!(
        &mut s,
        "void main(triangle VsOut v[3], inout TriangleStream<VsOut> stream) {{"
    )?;
    writeln!(&mut s, "    // Identify 90-degree corner by longest opposite edge in XY")?;
    writeln!(&mut s, "    float2 p0 = v[0].{}.xy;", pos_f)?;
    writeln!(&mut s, "    float2 p1 = v[1].{}.xy;", pos_f)?;
    writeln!(&mut s, "    float2 p2 = v[2].{}.xy;", pos_f)?;
    writeln!(&mut s, "    float d01 = dot(p1 - p0, p1 - p0);")?;
    writeln!(&mut s, "    float d12 = dot(p2 - p1, p2 - p1);")?;
    writeln!(&mut s, "    float d20 = dot(p0 - p2, p0 - p2);")?;
    writeln!(&mut s, "    VsOut c, a, b;")?;
    writeln!(&mut s, "    if (d12 >= d01 && d12 >= d20) {{ c = v[0]; a = v[1]; b = v[2]; }}")?;
    writeln!(&mut s, "    else if (d20 >= d01) {{ c = v[1]; a = v[2]; b = v[0]; }}")?;
    writeln!(&mut s, "    else {{ c = v[2]; a = v[0]; b = v[1]; }}")?;
    writeln!(&mut s, "    VsOut d = a;")?;
    for (idx, e) in elements.iter().enumerate() {
        if e.component_type == 3 {
            writeln!(&mut s, "    d.f{} = a.f{} + b.f{} - c.f{};", idx, idx, idx, idx)?;
        } else {
            writeln!(&mut s, "    d.f{} = v[0].f{};", idx, idx)?;
        }
    }
    writeln!(&mut s, "    stream.Append(c);")?;
    writeln!(&mut s, "    stream.Append(a);")?;
    writeln!(&mut s, "    stream.Append(b);")?;
    writeln!(&mut s, "    stream.Append(d);")?;
    writeln!(&mut s, "    stream.RestartStrip();")?;
    writeln!(&mut s, "}}")?;
    Ok(s)
}
