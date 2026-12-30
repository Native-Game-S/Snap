#ifndef NV_GBUF_R2_COMMON_HLSLI
#define NV_GBUF_R2_COMMON_HLSLI

// ============================================================================
// Clean-room Round 2 shared GBuffer material helpers for shaders_src/nv_gbuf/.
// Extends Round 1 nv_gbuf_common.hlsli WITHOUT modifying any Round 1 files.
// Shared across Round 2 families:
//   - Group 1: prop_2lyr_procedural_batch (DT_15), prop_batch_dirt (DT_17)
//   - Group 2: standard_dirt_pxm* (DT_11), standard_2lyr_pxm* (DT_12)
// Zero GPL dependency, zero edits to shared shaders_src/include/*.
// Targets SM 6.6 wave-agnostic w64/w32 dual-wave compilation under DXC -WX.
// ============================================================================

#include "nv_gbuf_common.hlsli"

// --- Rec.709 luminance (exact IEEE-754 weights matching deferred material PS) ---

static inline float nv_gbuf_r2_luma_rec709(float3 rgb)
{
    return mad(0.07209999859f, rgb.z, mad(0.212500006f, rgb.x, 0.7153999805f * rgb.y));
}

// --- Optional degree-based 2D UV rotation (turns-reduced trig) ---

static inline float2 nv_gbuf_r2_rot_uv(float2 uv, float rot_deg)
{
    if (asuint(rot_deg) == 0u)
        return uv;
    float s, c;
    nv_gbuf_sincos_turns(rot_deg * 0.002777777612f, s, c);
    return float2(mad(c, uv.x, -(s * uv.y)), mad(c, uv.y, s * uv.x));
}

// --- Detail AO overlay delta (shared across single-layer and 2-layer materials) ---

static inline float nv_gbuf_r2_overlay_delta(float m, float h)
{
    float lo = mad(2.0f * m, h, -m);
    float hi = mad(-2.0f * (1.0f - m), 1.0f - h, mad(-2.0f * m, h, 1.0f));
    return (m < 0.5f) ? lo : (hi + lo);
}

// --- Unpack 6-bit detail Texture2DArray slice index from 3x2-bit packed LUT ---

static inline float nv_gbuf_r2_unpack_detail_slice(
    ByteAddressBuffer cb_mat,
    uint lut_offset_bytes,
    float mask_y)
{
    uint3 lut = cb_mat.Load<uint3>(lut_offset_bytes);
    uint  sh  = (uint(16.0f * mask_y) << 1) & 31u;
    uint  b0  = (lut.x >> sh) & 3u;
    uint  b1  = (lut.y >> sh) & 3u;
    uint  b2  = (lut.z >> sh) & 3u;
    return float(b0 | (b1 << 2) | (b2 << 4));
}

// --- Grazing Fresnel roughness boost: rough0 + (1 - dot(N, -V))^10 * (graz_boost * rough0) ---
// Expects neg_v_unit = -normalize(view_pos) (i.e. direction from surface toward camera).

static inline float nv_gbuf_r2_grazing_rough(
    float rough0,
    float graz_boost,
    float3 n_w,
    float3 neg_v_unit)
{
    float ndotv = mad(n_w.z, neg_v_unit.z, mad(n_w.x, neg_v_unit.x, nv_gbuf_mul_zero_safe(n_w.y, neg_v_unit.y)));
    float fr1   = saturate(1.0f - ndotv);
    float fr2   = fr1 * fr1;
    float fr4   = fr2 * fr2;
    float fr8   = fr4 * fr4;
    float gdel  = mad(rough0, graz_boost + 1.0f, -rough0);
    return mad(fr8, fr2 * gdel, rough0);
}

// --- Dynamic wear / dirt byte lookup with vertex-attribute override ---
// Eliminates repeated cb_inst[36] + cb_wear loads across prop_batch_dirt and prop_2lyr_procedural_batch.
// byte_shift: 24u for layer wear (bits 24..31), 16u for dirt wear (bits 16..23).

static inline float nv_gbuf_r2_resolve_wear_u8(
    bool use_vtx_ovr,
    float vtx_val,
    ByteAddressBuffer cb_wear,
    uint wear_off,
    uint byte_shift)
{
    if (use_vtx_ovr)
        return vtx_val;
    uint word = cb_wear.Load<uint>(wear_off);
    return float((word >> byte_shift) & 0xFFu) * kNvGbufInv255;
}

// --- 3-stop Rec.709 luminance palette recoloring (t0[35] -> t0[51]) ---

static inline float3 nv_gbuf_r2_eval_palette_3stop(
    ByteAddressBuffer cb_pal_idx,
    ByteAddressBuffer cb_pal_col,
    uint pal_slot,
    float3 dirt_rgb,
    float3 stops)
{
    int pal_id = asint(cb_pal_idx.Load<uint>(pal_slot << 3));
    if (pal_id < 0)
        return dirt_rgb;

    uint   poff  = uint(pal_id) * 36u;
    float3 c0    = cb_pal_col.Load<float3>(poff + 0u);
    float3 c1    = cb_pal_col.Load<float3>(poff + 12u);
    float3 c2    = cb_pal_col.Load<float3>(poff + 24u);
    float  dluma = nv_gbuf_r2_luma_rec709(dirt_rgb);
    float  t01   = saturate(max(0.0f, dluma - stops.x) * rcp(max(9.999999747e-05f, stops.y - stops.x)));
    float  t12   = saturate(max(0.0f, dluma - stops.y) * rcp(max(9.999999747e-05f, stops.z - stops.y)));
    return lerp(lerp(c0, c1, t01), c2, t12);
}

// --- Dirt coverage mask (linear vs contrast-sharpened mode) ---

static inline float nv_gbuf_r2_compute_dirt_alpha(
    float dirt_tx_a,
    float vtx_a,
    float dirt_str,
    float mode_flag,
    float contrast)
{
    float da_in = dirt_tx_a * vtx_a;
    if (mode_flag != 0.0f)
        return saturate(contrast * ((da_in - 1.0f) + dirt_str));
    return dirt_str * da_in;
}

// --- Desaturating Photoshop-style Overlay blend for dirt albedo ---

static inline float3 nv_gbuf_r2_apply_dirt_overlay(
    float3 base_albedo,
    float3 dirt_rgb,
    float alb_w)
{
    float  bluma = nv_gbuf_r2_luma_rec709(base_albedo);
    float3 desat = lerp(base_albedo, bluma.xxx, alb_w);
    float3 ovl_l = dirt_rgb * (desat + desat);
    float3 ovl_h = mad(-(2.0f * (1.0f - dirt_rgb)), 1.0f - desat, 1.0f);
    return float3(
        (dirt_rgb.x < 0.5f) ? ovl_l.x : ovl_h.x,
        (dirt_rgb.y < 0.5f) ? ovl_l.y : ovl_h.y,
        (dirt_rgb.z < 0.5f) ? ovl_l.z : ovl_h.z);
}

// --- Rec.709-luminance prop/region tinting (COLOR2 in prop_batch_dirt, COLOR3 in prop_2lyr) ---

static inline float3 nv_gbuf_r2_apply_color_luma_tint(
    float3 albedo,
    float4 tint_col,
    float cavity_inv,
    float blend_sc,
    float luma_sc)
{
    float luma = nv_gbuf_r2_luma_rec709(albedo);
    float w    = blend_sc * (cavity_inv * tint_col.w);
    return lerp(albedo, (luma_sc * luma) * tint_col.xyz, w);
}

// --- 2-layer blend-mask height/contrast S-curve weight (shared across 2lyr materials) ---

static inline float nv_gbuf_r2_2lyr_blend_weight(
    float4 bm_tx,
    float4 bm_w,
    bool bm_inv,
    float col1_x,
    float contrast,
    float wear_a,
    float wear_mode,
    float wear_max,
    float blend_bias)
{
    float bm_dot = mad(bm_w.z, bm_tx.z, mad(bm_w.w, bm_tx.w, mad(bm_w.x, bm_tx.x, bm_w.y * bm_tx.y)));
    float bm_val = bm_inv ? (1.0f - bm_dot) : bm_dot;

    float h_raw  = saturate(mad(bm_val, col1_x, col1_x));
    float inv_c2 = rcp(max(0.001000000047f, contrast * contrast));
    float h_s    = saturate(h_raw * rcp(max(0.01f, mad(1.0f - inv_c2, h_raw, inv_c2))));

    float wear_scale = ((wear_a + wear_mode) < 1.0f) ? wear_a : min(wear_max, 3.0f * wear_a);
    return saturate(mad(h_s, wear_scale, blend_bias));
}

// --- Unconditional 2x2 quad subsurface-only flag (folds Oracle's dead quadOp(0) guard) ---

static inline void nv_gbuf_r2_pack_subsurf_quad(
    float subsurf_v,
    out float out_gbuf0_a,
    out float out_gbuf2_a)
{
    float sub_x   = subsurf_v + QuadReadAcrossX(subsurf_v);
    bool  has_sub = ((sub_x + QuadReadAcrossY(sub_x)) > 0.0f);
    out_gbuf0_a   = has_sub ? kNvGbufFiveOver255 : 0.0f;
    out_gbuf2_a   = has_sub ? subsurf_v : 0.5f;
}

// ============================================================================
// Group 2 Shared Helpers: PXM Parallax Occlusion Mapping & Ground Puddle Wetness
// Shared across standard_dirt_pxm_ground (DT_11), standard_dirt_pxm (DT_31),
// standard_2lyr_pxm (DT_12), and standard_2lyr_pxm_ground (DT_25).
// ============================================================================

// --- 15-step PXM heightfield raymarch (1 initial + up to 15 stepped SampleGrad) + secant hit ---
// Hoists Texture2D + SamplerState handles outside the march (eliminating 30-60 redundant
// CreateHandleFromHeap ops vs Oracle's unrolled chain). Loop variant collapses code/IR size;
// unrolled variant preserves Oracle's unrolled CFG for baseline (=0) comparison.

static inline float nv_gbuf_r2_pxm_secant_hit(
    float prev_ray_h,
    float prev_h,
    float cur_ray_h,
    float cur_h)
{
    float d_cur  = cur_ray_h - cur_h;
    float d_prev = prev_ray_h - prev_h;
    float denom  = d_prev - d_cur;
    float hit_h  = (denom > 0.0f)
        ? (mad(cur_ray_h, d_prev, -(prev_ray_h * d_cur)) * rcp(denom))
        : cur_h;
    return saturate(hit_h);
}

static inline float nv_gbuf_r2_pxm_raymarch_loop(
    Texture2D<float4> mask_tex,
    SamplerState smp_67,
    float2 start_uv,
    float2 step_uv_total,
    float2 ddx_uv,
    float2 ddy_uv,
    float  steps_f)
{
    float  inv_steps = rcp(steps_f);
    float2 duv       = float2(
        nv_gbuf_mul_zero_safe(step_uv_total.x, inv_steps),
        nv_gbuf_mul_zero_safe(step_uv_total.y, inv_steps));

    float  cur_ray_h  = 1.0f;
    float  cur_h      = mask_tex.SampleGrad(smp_67, start_uv, ddx_uv, ddy_uv).z + 9.999999975e-07f;
    float  prev_ray_h = 1.0f;
    float  prev_h     = cur_h;
    float2 cur_uv     = start_uv;

    if (cur_h < 1.0f)
    {
        [loop]
        for (int i = 0; i < 15; ++i)
        {
            prev_ray_h = cur_ray_h;
            prev_h     = cur_h;
            cur_uv    += duv;
            cur_ray_h -= inv_steps;
            cur_h      = mask_tex.SampleGrad(smp_67, cur_uv, ddx_uv, ddy_uv).z;
            if (cur_h >= cur_ray_h)
                break;
        }
    }

    return nv_gbuf_r2_pxm_secant_hit(prev_ray_h, prev_h, cur_ray_h, cur_h);
}

static inline float nv_gbuf_r2_pxm_raymarch_unroll(
    Texture2D<float4> mask_tex,
    SamplerState smp_67,
    float2 start_uv,
    float2 step_uv_total,
    float2 ddx_uv,
    float2 ddy_uv,
    float  steps_f)
{
    float  inv_steps = rcp(steps_f);
    float2 duv       = float2(
        nv_gbuf_mul_zero_safe(step_uv_total.x, inv_steps),
        nv_gbuf_mul_zero_safe(step_uv_total.y, inv_steps));

    float  cur_ray_h  = 1.0f;
    float  cur_h      = mask_tex.SampleGrad(smp_67, start_uv, ddx_uv, ddy_uv).z + 9.999999975e-07f;
    float  prev_ray_h = 1.0f;
    float  prev_h     = cur_h;
    float2 cur_uv     = start_uv;

    if (cur_h < 1.0f)
    {
        [unroll]
        for (int i = 0; i < 15; ++i)
        {
            prev_ray_h = cur_ray_h;
            prev_h     = cur_h;
            cur_uv    += duv;
            cur_ray_h -= inv_steps;
            cur_h      = mask_tex.SampleGrad(smp_67, cur_uv, ddx_uv, ddy_uv).z;
            if (cur_h >= cur_ray_h)
                break;
        }
    }

    return nv_gbuf_r2_pxm_secant_hit(prev_ray_h, prev_h, cur_ray_h, cur_h);
}

// --- Signed-threshold PXM height smoothstep modulation for dirt coverage ---

static inline float nv_gbuf_r2_pxm_dirt_height_mod(float h_val, float thresh)
{
    float inv_t = rcp(thresh);
    float t_in  = (thresh < 0.0f) ? (h_val - 1.0f) : h_val;
    float t     = saturate(nv_gbuf_mul_zero_safe(t_in, inv_t));
    return (t * t) * mad(-2.0f, t, 3.0f);
}

// --- Ground / Road Puddle + World Wetness evaluation (shared by DT_11 & DT_25) ---
// Combines road puddle mask (t0[131]), puddle noise/ripple map (t0[133]), world wetness/puddle
// map (t0[98]), material road ID 4785 curb-edge attenuation, vertex puddle channel, and
// instance wet/dry overrides (cb_inst[0], cb_inst[12]).

static inline float nv_gbuf_r2_eval_ground_puddle_wetness(
    uint t0,
    ByteAddressBuffer cb_env,
    ByteAddressBuffer cb_inst,
    float2 rel_xy,
    float  n_geo_z,
    float  n_w_z,
    float  puddle_h_src,
    uint   mat_puddle_id,
    float  puddle_noise_sc,
    float  puddle_vtx_scale,
    float  vtx_puddle_ch)
{
    float inst_wet_dis = cb_inst.Load<float>(0u);
    uint  inst_wet_pk  = cb_inst.Load<uint>(12u);

    float  env_800 = cb_env.Load<float>(800u);
    float4 env_384 = cb_env.Load<float4>(384u);
    float4 env_400 = cb_env.Load<float4>(400u);

    float2 road_uv = float2(
        mad(env_384.y, rel_xy.x, env_384.w),
        mad(env_384.z, rel_xy.y, env_400.x));

    SamplerState      smp_64    = nv_gbuf_heap_sampler(64u);
    SamplerState      smp_66    = nv_gbuf_heap_sampler(66u);
    Texture2D<float4> noise_tex = nv_gbuf_table_tex2d(t0, 133u);

    float puddle_m = nv_gbuf_table_tex2d(t0, 131u).SampleLevel(smp_64, road_uv, 0.0f).x;
    float noise_m  = noise_tex.SampleLevel(smp_66, (env_800 * rel_xy) * puddle_noise_sc, 0.0f).x;

    float puddle_base    = mad(env_400.w, mad(noise_m, 2.0f, -1.0f), mad(env_400.z - env_400.y, puddle_m, env_400.y));
    float puddle_nz_mask = saturate(20.0f * puddle_m);

    bool  is_road_4785 = (mat_puddle_id == 4785u);
    float road_edge    = is_road_4785 ? saturate(8.0f * (vtx_puddle_ch - 0.125f)) : 0.0f;
    float road_edge_hi = max(0.0f, mad(road_edge, 2.0f, -1.0f));

    float4 env_536   = cb_env.Load<float4>(536u);
    float4 env_764   = cb_env.Load<float4>(764u);
    float2 env_780   = cb_env.Load<float2>(780u);
    float  slope_off = cb_env.Load<float>(232u);
    uint   env_p504  = cb_env.Load<uint>(504u);

    float2 wet_uv  = mad(env_536.x, rel_xy, 0.5f);
    float2 wet_raw = nv_gbuf_table_tex2d(t0, 98u).SampleLevel(smp_66, wet_uv, 0.0f).xy;

    float2 p_mm      = nv_gbuf_unpack_f16x2(asuint(env_536.z));
    float2 w_mm      = nv_gbuf_unpack_f16x2(asuint(env_536.w));
    float  p_clamped = clamp(wet_raw.y, p_mm.x, p_mm.y);
    float  w_clamped = clamp(wet_raw.x, w_mm.x, w_mm.y);

    float p_norm    = saturate((p_clamped - env_536.y) * nv_gbuf_rcp_posinf(1.0f - env_536.y));
    float wet_bias  = kNvGbufWetBias - f16tof32(env_p504 >> 16);
    float slope_w   = saturate(kNvGbufWetSlopeScale * (n_geo_z - slope_off));
    float n_max_z   = max(n_geo_z, n_w_z);
    float inv_ao_w  = saturate(env_780.y * (1.0f - puddle_h_src));
    float n_slope1  = saturate((n_max_z - env_764.y) * nv_gbuf_rcp_posinf(1.0f - env_764.y));
    float n_slope0  = saturate((n_max_z - env_764.x) * nv_gbuf_rcp_posinf(1.0f - env_764.x));
    float p_slope_w = max(n_slope0, inv_ao_w * n_slope1);

    float p_map_v = saturate(mad(env_384.x, road_edge_hi * p_norm, puddle_base) * puddle_nz_mask);
    float p_sq    = p_norm * p_norm;
    float p_curve = mad(mad(-p_norm, p_norm, sqrt(p_norm)), road_edge, p_sq);

    bool  wet_dis = (inst_wet_dis != 0.0f);
    float w_world = wet_dis ? 0.0f : ((slope_w * w_clamped) * wet_bias);
    float p_world = wet_dis ? 0.0f : ((p_curve * p_map_v) * p_slope_w);

    float road_border_atten = 1.0f;
    float puddle_vtx_eff;
    if (is_road_4785)
    {
        puddle_vtx_eff = puddle_vtx_scale * saturate(1.333333373f * (vtx_puddle_ch - 0.25f));
        if (vtx_puddle_ch <= 0.125f)
        {
            float  edge8   = saturate(8.0f * vtx_puddle_ch);
            uint   env_860 = cb_env.Load<uint>(860u);
            float2 e860    = nv_gbuf_unpack_f16x2(env_860);
            float  n2      = noise_tex.SampleLevel(smp_66, e860.y * rel_xy, 0.0f).x;
            float  fade_t  = saturate(((edge8 - 1.0f) + e860.x) * nv_gbuf_rcp_posinf(e860.x));
            road_border_atten = max(edge8, saturate(mad(n2, fade_t, edge8)));
        }
    }
    else
    {
        puddle_vtx_eff = puddle_vtx_scale * vtx_puddle_ch;
    }

    float flat_w    = saturate((env_764.z + saturate(mad(n_geo_z, 64.0f, -63.0f))) * env_764.w);
    float geo_z_w   = saturate((n_geo_z - env_780.x) * nv_gbuf_rcp_posinf(1.0f - env_780.x));
    float vtx_slope = max(flat_w, inv_ao_w * geo_z_w);

    float2 env_836 = cb_env.Load<float2>(836u);
    uint2  env_852 = cb_env.Load<uint2>(852u);
    float3 env_824 = cb_env.Load<float3>(824u);
    float  env_dry = cb_env.Load<float>(352u);

    float2 wr = nv_gbuf_unpack_f16x2(env_852.x);
    float2 pr = nv_gbuf_unpack_f16x2(env_852.y);

    float p_t0 = saturate(nv_gbuf_mul_zero_safe(puddle_vtx_eff - env_824.z, rcp(env_836.y)));
    float w_t0 = saturate(nv_gbuf_mul_zero_safe(puddle_vtx_eff - env_824.y, rcp(env_836.x)));

    float p_t1 = saturate((p_t0 - pr.x) * nv_gbuf_rcp_posinf(pr.y - pr.x));
    float p_t2 = saturate(env_824.x * p_t1);

    float w_ramp    = saturate(max(wr.x, mad(wr.y - wr.x, w_t0, wr.x)));
    float w_vtx     = wet_bias * w_ramp;
    float p_vtx_raw = mad(mad(w_ramp, -wet_bias, p_t2), p_t2, w_vtx);
    float p_vtx     = vtx_slope * p_vtx_raw;

    float comb_w   = saturate(max(w_world, w_vtx) * road_border_atten);
    float comb_p   = min(road_border_atten, max(p_world, p_vtx));
    float ground_w = saturate(max(comb_w, comb_p));

    float inst_wet_v = float(inst_wet_pk & 0xFFu) * kNvGbufInv255;
    bool  dry_mode   = (((inst_wet_pk >> 11) & 1u) == 1u);
    float wet_ovr    = dry_mode ? 0.0f : (inst_wet_v * wet_bias);
    float dry_ovr    = dry_mode ? inst_wet_v : 0.0f;

    float eff_wet   = max(ground_w, wet_ovr);
    float dry_sc    = max(env_dry, dry_ovr);
    float dry_atten = saturate(mad(-10.0f, eff_wet, 1.0f));
    return clamp(mad(-dry_atten, dry_sc, eff_wet), -1.0f, 1.0f);
}

#endif // NV_GBUF_R2_COMMON_HLSLI
