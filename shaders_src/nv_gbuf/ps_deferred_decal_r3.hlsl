// Clean-room HLSL implementation of Round 3 Group 1 Decal Family (reusing R1 + R2 common modules)
// Covers 2 unique / 3 original keys (all 6-RTV GBuffer Deferred Decal PS, same paired VS 068d89cb1a8b):
//   - R3-U1 (DECAL_GROUND=1, DECAL_POW_ALPHA=1): 193414010471e16704e3c814776a436a (standard_decal_blend_ground)
//       4060 Ti 0.1.3b 09_s02 #16 overall GFX PSO = 0.225 ms/f (50.1 mesh/f);
//       10_s04 (US-1 walking 10.1 m, non-driving) #23 = 0.239 ms/f (23.5 mesh/f).
//       Reuses U6 (standard_decal_blend) 6-RTV decal material + R2 ground puddle wetness + height-bias term.
//   - R3-U2 (DECAL_GROUND=0, DECAL_POW_ALPHA=0): DT_21 standard_decal
//       33ccfb389b9cda65f97513d686aa988f + byte-identical alias 9387bea0f22c51d3c94600d72e7eb8f1
//       Historical NV_S06=0.064/0.079 ms (safehouse indoor reference, non-driving, 147.1 calls/f).
//       Shares 99% material logic with frozen U6 (shifted -32B detail CB offsets, uniform RT0..4 decal_alpha).
//
// Zero edits to frozen Round 1/2 shaders or shared headers (nv_gbuf_common.hlsli / nv_gbuf_r2_common.hlsli).
// Simplification (NV_GBUF_R3_SIMPLIFY_DECAL=1, independently revertible):
//   - Merges 5 contiguous scalar bindless material descriptor loads at t0[86] (+0..+16) into uint4 + uint,
//     merges cb_frame[304..308] into float2, deduplicates cb_env[504], hoists all CBV/sampler handles,
//     eliminates 6 WaveReadLaneFirst calls on draw-uniform ud[23], and uses hardware DerivCoarseX/Y.

#include "nv_gbuf_r2_common.hlsli"

#ifndef DECAL_GROUND
#define DECAL_GROUND 1
#endif

#ifndef DECAL_POW_ALPHA
#define DECAL_POW_ALPHA 1
#endif

#ifndef NV_GBUF_R3_SIMPLIFY_DECAL
#define NV_GBUF_R3_SIMPLIFY_DECAL 1
#endif

#if !DECAL_GROUND
SamplerComparisonState g_samp_rain_cmp : register(s0, space0);
SamplerState           g_samp_rain_lin : register(s1, space0);
#endif

// Tightly packed ISG1 matching Oracle & real upstream VS (068d89cb1a8b8b4834e6adc0daa4c377):
//   r0: SV_Position.xyzw  r1: COLOR0.xyzw     r2: COLOR1.xyzw
//   r3: TEXCOORD0.xy + TEXCOORD9.z            r4: TEXCOORD1.xyz
//   r5: TEXCOORD4.xyzw    r6: TEXCOORD3.xyz
struct PSInput
{
    float4 sv_pos : SV_Position;
    float4 col0   : COLOR0;
    float4 col1   : COLOR1;
    float2 uv0    : TEXCOORD0;
    float  det_sc : TEXCOORD9;
    float3 nrm_w  : TEXCOORD1;
    float4 tan_w  : TEXCOORD4;
    float3 pos_w  : TEXCOORD3;
};

struct PSOutput
{
    float4 gbuf0 : SV_Target0; // diffuse albedo RGB + RT0 decal alpha
    float4 gbuf1 : SV_Target1; // smoothness + oct12x12 low/mid bytes + RT1/2 decal alpha
    float4 gbuf2 : SV_Target2; // dual-sqrt F0/specular RGB + RT1/2 decal alpha
    float4 gbuf3 : SV_Target3; // dithered distance-scaled AO + wetness + mat_id0 + RT3 decal alpha
    float4 gbuf4 : SV_Target4; // world normal * 0.5 + 0.5 + RT4 decal normal alpha
    float4 gbuf5 : SV_Target5; // (0, 0, 0, RT5 decal aux/SS alpha)
};

#if DECAL_POW_ALPHA
static inline float r3_decal_pow_alpha(float scale, float exponent, float log2_alpha)
{
    float p = exp2(nv_gbuf_mul_zero_safe(exponent, log2_alpha));
    return nv_gbuf_mul_zero_safe(scale, p);
}
#endif

#if DECAL_GROUND
// Ground/road puddle + world wetness with decal height-bias modulation (cb_mat[128].z, cb_env[780].zw).
// Kept local to ps_deferred_decal_r3.hlsl to keep frozen nv_gbuf_r2_common.hlsli untouched.
static inline float r3_decal_eval_ground_puddle_wetness(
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
    float  puddle_h_bias,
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
    float4 env_780   = cb_env.Load<float4>(780u);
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

    // Decal ground height-bias modulation (cb_mat[128].z + cb_env[780].zw)
    float bias_neg   = clamp(puddle_h_bias, -1.0f, 0.0f);
    float bias_pos   = saturate(puddle_h_bias);
    float noise_ao_k = mad(8.0f, mad(-noise_m, puddle_h_src, 1.0f), -4.0f);
    float wet_h_term = (noise_ao_k - puddle_h_bias) * puddle_vtx_eff;
    float pud_h_term = env_780.w * mad(abs(bias_neg), noise_ao_k - bias_neg, -bias_pos);

    float p_t2      = saturate(mad(env_824.x, p_t1, pud_h_term));
    float w_ramp    = saturate(max(wr.x, mad(env_780.z, wet_h_term, mad(wr.y - wr.x, w_t0, wr.x))));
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
#endif

PSOutput PS_DeferredTextured_DecalR3(PSInput inp)
{
    const uint t0 = g_rage_table_base_bytes.x;
    const uint t1 = g_rage_table_base_bytes.y;
    const uint t2 = g_rage_table_base_bytes.z;
    const uint mat_desc_off = g_rage_inline_4.w; // ud[23]

    // Hoisted CBV handles
    ByteAddressBuffer cb_mat_desc   = rage_raw_srv(t0, 86u); // +2752
    ByteAddressBuffer cb_env        = rage_raw_srv(t0, 50u); // +1600
    ByteAddressBuffer cb_frame      = rage_raw_srv(t0, 55u); // +1760
    ByteAddressBuffer cb_inst_alpha = rage_raw_srv(t1, 0u);  // +0
    ByteAddressBuffer cb_inst       = rage_raw_srv(t1, 1u);  // +32
    ByteAddressBuffer cb_cam        = rage_raw_srv(t1, 3u);  // +96
    ByteAddressBuffer cb_world      = rage_raw_srv(t1, 5u);  // +160
    ByteAddressBuffer cb_mat        = rage_raw_srv(t2, 0u);  // +0

    // Stage 1: Fetch contiguous 5-slot bindless material descriptors (decal layout)
#if NV_GBUF_R3_SIMPLIFY_DECAL
    uint4 slots_03 = cb_mat_desc.Load<uint4>(mat_desc_off);
    uint  mask_s   = cb_mat_desc.Load<uint>(mat_desc_off + 16u);
    uint  detail_s = slots_03.x;
    uint  spec_s   = slots_03.y;
    uint  albedo_s = slots_03.z;
    uint  normal_s = slots_03.w;
#else
    uint  detail_s = cb_mat_desc.Load<uint>(mat_desc_off + 0u);
    uint  spec_s   = cb_mat_desc.Load<uint>(mat_desc_off + 4u);
    uint  albedo_s = cb_mat_desc.Load<uint>(mat_desc_off + 8u);
    uint  normal_s = cb_mat_desc.Load<uint>(mat_desc_off + 12u);
    uint  mask_s   = cb_mat_desc.Load<uint>(mat_desc_off + 16u);
#endif

    // Camera view ray (no motion vector -> only inv_wh at cb_cam+76 needed)
    float3 cam_rx = cb_cam.Load<float3>(16u);
    float3 cam_ry = cb_cam.Load<float3>(28u);
    float3 cam_rz = cb_cam.Load<float3>(40u);
    float2 inv_wh = cb_cam.Load<float2>(76u);
    float  ndc_x  = mad(2.0f * inp.sv_pos.x, inv_wh.x, -1.0f);
    float  ndc_y  = mad(-2.0f * inp.sv_pos.y, inv_wh.y, 1.0f);
    float3 view_pos = float3(
        mad(cam_rx.x, ndc_x, mad(ndc_y, cam_rx.y, cam_rx.z)),
        mad(cam_ry.x, ndc_x, mad(ndc_y, cam_ry.y, cam_ry.z)),
        mad(cam_rz.x, ndc_x, mad(ndc_y, cam_rz.y, cam_rz.z))) * inp.sv_pos.w;

    // FP16-rounded TBN basis construction
    float3 n_f16  = nv_gbuf_round_f16_3(inp.nrm_w);
    float3 t_f16  = nv_gbuf_round_f16_3(inp.tan_w.xyz);
    float  t_sign = f16tof32(f32tof16(inp.tan_w.w));
    float3 b_raw  = cross(t_f16, n_f16) * t_sign;

#if !DECAL_GROUND
    // Stage 2 (non-ground): Rain-blocker occlusion
    float3 cam_origin  = cb_world.Load<float3>(192u);
    float3 rel_world   = inp.pos_w - cam_origin;
    uint2  env_532     = cb_env.Load<uint2>(532u);
    uint   env_flags   = env_532.x;
    float  wet_uv_sc   = asfloat(env_532.y);
    uint   env_p504    = cb_env.Load<uint>(504u);

    float rain_occ = nv_gbuf_eval_rain_occlusion(
        t0, cb_env, env_flags, env_p504, rel_world, g_samp_rain_cmp, g_samp_rain_lin);
#else
    float2 cam_origin_xy = cb_world.Load<float2>(192u);
    float2 rel_xy        = inp.pos_w.xy - cam_origin_xy;
#endif

    // Stage 3: Material parameters & base texture sampling
    float  inst_alpha = cb_inst_alpha.Load<float>(0u);
    float  det_ao_sc  = cb_mat.Load<float>(12u);
    float4 mat_16     = cb_mat.Load<float4>(16u);  // .x=ao_base, .y=dry_scale(non-gnd), .z=graz_boost, .w=f0_scale
    float2 mat_144    = cb_mat.Load<float2>(144u); // .x=cavity_sc, .y=tint_blend

#if DECAL_GROUND
    uint2  mat_108_u  = cb_mat.Load<uint2>(108u);  // .x=bump_sc (f32), .y=mat_puddle_id (u32)
    float  bump_sc    = asfloat(mat_108_u.x);
    uint   puddle_id  = mat_108_u.y;
    float4 mat_128    = cb_mat.Load<float4>(128u); // .x=puddle_vtx_scale, .z=puddle_h_bias, .w=puddle_noise_sc
#else
    float  bump_sc    = cb_mat.Load<float>(108u);
#endif

#if DECAL_POW_ALPHA
    const uint kDetP1Off  = 228u;
    const uint kDetP2Off  = 240u;
    const uint kDetP3Off  = 256u;
    const uint kDetAoKOff = 284u;
    const uint kDetLutOff = 288u;
#else
    const uint kDetP1Off  = 196u;
    const uint kDetP2Off  = 208u;
    const uint kDetP3Off  = 224u;
    const uint kDetAoKOff = 252u;
    const uint kDetLutOff = 256u;
#endif

    float3 det_p1 = cb_mat.Load<float3>(kDetP1Off); // .x=det_bump, .y=det_uv_x, .z=det_uv_y
    float4 det_p2 = cb_mat.Load<float4>(kDetP2Off); // .x=det_w_ovr, .y=det_slice_ovr, .z=stoch, .w=uv_rot_deg
    float3 det_p3 = cb_mat.Load<float3>(kDetP3Off); // .x=det_alb_sc, .y=det_r_lo, .z=det_r_hi

    SamplerState smp_67 = nv_gbuf_heap_sampler(67u);
    SamplerState smp_82 = nv_gbuf_heap_sampler(82u);
    SamplerState smp_75 = nv_gbuf_heap_sampler(75u);

    float4 mask_tx    = nv_gbuf_bindless_tex2d(mask_s).Sample(smp_67, inp.uv0);
    float2 spec_tx    = nv_gbuf_bindless_tex2d(spec_s).Sample(smp_67, inp.uv0).xy;
    float4 albedo_tx4 = nv_gbuf_bindless_tex2d(albedo_s).Sample(smp_82, inp.uv0);

    // Normalize TBN vectors
    float3 t_unit = t_f16 * rsqrt(dot(t_f16, t_f16));
    float3 b_unit = nv_gbuf_normalize_zero_safe(b_raw);
    float3 n_unit = n_f16 * rsqrt(dot(n_f16, n_f16));

    // Cavity mask & optional UV rotation (reusing nv_gbuf_r2_rot_uv)
    float  inv_mask_w  = 1.0f - mask_tx.w;
    float  cavity_a    = mat_144.x * inv_mask_w;
    float  cavity_inv  = mad(-inv_mask_w, mat_144.x, 1.0f);
    float2 det_uv_base = nv_gbuf_r2_rot_uv(inp.uv0, det_p2.w);

    // Stage 4: Optional detail Texture2DArray (skip when det_uv_scale == (24, 24))
    float2 det_n_xy = float2(0.0f, 0.0f);
    float  det_h    = 0.5f;
    if (!(det_p1.y == 24.0f && det_p1.z == 24.0f))
    {
        float det_w = (det_p2.x < 0.0f) ? mask_tx.x : det_p2.x;
        float det_slice = (det_p2.y >= 0.0f)
            ? det_p2.y
            : nv_gbuf_r2_unpack_detail_slice(cb_mat, kDetLutOff, mask_tx.y);

        float2 det_uv  = float2(det_p1.y * inp.det_sc, det_p1.z * inp.det_sc) * det_uv_base;
        float  slice_r = round(trunc(det_slice));
        float3 det_rgb = nv_gbuf_sample_detail_array(
            t0, detail_s, det_uv, slice_r, (det_p2.z != 0.0f));

        float2 dn_s = (det_rgb.xy * 2.0f - 1.0f) * det_p1.x;
        det_h       = mad(det_rgb.z - 0.5f, det_w, 0.5f);
        float2 dn_w = mad(dn_s * det_w, 0.5f, 0.5f);
        det_n_xy    = mad(dn_w, -2.0f, 1.0f);
    }

    // Stage 5: Base normal map + whiteout detail normal blend + world transform
    float2 nrm_tx   = nv_gbuf_bindless_tex2d(normal_s).Sample(smp_75, inp.uv0).xy;
    float2 base_n   = mad(nrm_tx, 2.0f, -1.0f);
    float  wn_k     = (mad(base_n.x, det_n_xy.x, mad(base_n.y, det_n_xy.y, 2.0f))) * 0.5f;
    float2 comb_n   = mad(wn_k, base_n, -det_n_xy);
    float  comb_z   = sqrt(max(9.999999747e-05f, 1.0f - dot(comb_n, comb_n)));
    float2 scaled_n = (bump_sc != 1.0f) ? (bump_sc * comb_n) : comb_n;

    float3 n_world_raw = mad(t_unit, scaled_n.x, mad(b_unit, scaled_n.y, n_unit * comb_z));
    float3 n_w         = nv_gbuf_normalize_zero_safe(n_world_raw);

    // Stage 6: Detail roughness / albedo / tint modulation (reusing nv_gbuf_r2_overlay_delta)
    float4 mat_160  = cb_mat.Load<float4>(160u); // .xyz=tint_srgb, .w=rt5_alpha_scale
#if DECAL_POW_ALPHA
    float4 mat_176  = cb_mat.Load<float4>(176u); // .x=rt5_mode, .z=rt0_alpha_sc, .w=rt4_alpha_sc
#else
    float  rt5_mode = cb_mat.Load<float>(176u);
#endif
    float  det_ao_k = cb_mat.Load<float>(kDetAoKOff);
    float3 tint_lin = nv_gbuf_srgb_to_linear(mat_160.xyz);

    float r_lo_w  = saturate(mad(det_h, -2.0f, 1.0f));
    float r_hi_w  = saturate(mad(det_h,  2.0f, -1.0f)) * 0.5f;
    float rough_0 = saturate(mad(r_hi_w, det_p3.z, mad(det_p3.y, r_lo_w, spec_tx.y)));
    float alb_det = mad(mad(saturate(det_h), 2.0f, -1.0f), det_p3.x, 1.0f);

    float det_ao_delta = det_ao_k * nv_gbuf_r2_overlay_delta(mask_tx.z, det_h);
    float mask_ao_mod  = mask_tx.z + det_ao_delta;

    // Smoothstep cavity & sRGB tint blend
    float cav_2  = saturate(cavity_inv * 2.0f);
    float cav_ss = mad(mat_144.y, (cav_2 * cav_2) * mad(cav_2, -2.0f, 3.0f) - cavity_inv, cavity_inv);
    float cav_t  = saturate((0.5f - cavity_a) * 2.0f);
    float tint_w = mat_144.y * ((cav_t * cav_t) * mad(cav_t, -2.0f, 3.0f));

    float3 vcol_mod    = mad(cav_ss, inp.col1.xyz - 1.0f, 1.0f);
    float3 tint_col    = lerp(vcol_mod, tint_lin, tint_w);
    float3 base_albedo = (albedo_tx4.xyz * alb_det) * tint_col;

    // Stage 7: Wetness (ground puddle vs rain-blocker world wetness), grazing Fresnel roughness, Schlick AO
#if DECAL_GROUND
    float wetness = r3_decal_eval_ground_puddle_wetness(
        t0, cb_env, cb_inst, rel_xy, n_f16.z, n_w.z, mask_ao_mod,
        puddle_id, mat_128.w, mat_128.x, mat_128.z, inp.col0.y);
#else
    float wet_bias_factor = 0.0f;
    float world_wet = nv_gbuf_sample_world_wetness(
        t0, cb_env, env_p504, wet_uv_sc, view_pos.xy - cam_origin.xy, rain_occ, n_f16.z, wet_bias_factor);

    float inst_wet_dis  = cb_inst.Load<float>(0u);
    uint  inst_wet_word = cb_inst.Load<uint>(12u);
    float inst_wet_val  = float(inst_wet_word & 0xFFu) * kNvGbufInv255;
    bool  inst_dry_mode = (((inst_wet_word >> 11) & 1u) != 0u);

    float world_wet_en = (inst_wet_dis <= 0.0f) ? world_wet : 0.0f;
    float forced_wet   = inst_dry_mode ? 0.0f : (inst_wet_val * wet_bias_factor);
    float eff_wet      = max(world_wet_en, forced_wet);
    float eff_dry_sc   = max(mat_16.y, inst_dry_mode ? inst_wet_val : 0.0f);
    float dry_atten    = saturate(mad(-10.0f, eff_wet, 1.0f));
    float wetness      = clamp(mad(-dry_atten, eff_dry_sc, eff_wet), -1.0f, 1.0f);
#endif

    // View direction & grazing Fresnel roughness (reusing nv_gbuf_r2_grazing_rough)
    float  v_rlen    = rsqrt(dot(view_pos, view_pos));
    float3 neg_vdir  = nv_gbuf_mul_zero_safe3(view_pos, -v_rlen);
    float  rough_grz = nv_gbuf_r2_grazing_rough(rough_0, mat_16.z, n_w, neg_vdir);

    // Distance Schlick-gain AO ramp
    float4 dist_p = cb_frame.Load<float4>(312u); // .x=min, .y=max, .z=k, .w=pivot
    float  dist_t = saturate((inp.sv_pos.w - dist_p.x) * nv_gbuf_rcp_posinf(dist_p.y - dist_p.x));
    float  dist_w = nv_gbuf_schlick_gain(dist_t, dist_p.z, dist_p.w);

#if NV_GBUF_R3_SIMPLIFY_DECAL
    float2 dist_ao_nf = cb_frame.Load<float2>(304u); // .x=near(+304), .y=far(+308)
    float  dist_ao_n  = dist_ao_nf.x;
    float  dist_ao_f  = dist_ao_nf.y;
#else
    float  dist_ao_f  = cb_frame.Load<float>(308u);
    float  dist_ao_n  = cb_frame.Load<float>(304u);
#endif
    uint  frame_idx  = cb_frame.Load<uint>(1520u);
    float dither_ign = nv_gbuf_ign(inp.sv_pos.xy, frame_idx, 19u);

    float raw_ao    = mat_16.x + det_ao_sc * (mask_ao_mod - 0.4941176474f);
    float ao_scaled = mad(dist_ao_f - dist_ao_n, dist_w, dist_ao_n) * raw_ao;
    float ndotv_f16 = max(0.1736399978f, dot(n_f16, neg_vdir));
    float ao_norm   = nv_gbuf_mul_zero_safe(ao_scaled, rcp((2.879520893f * ndotv_f16) * dist_ao_f));
    float ao_signed = asfloat((asuint(ao_norm) & 0x80000000u) | (asuint(sqrt(abs(ao_norm))) & 0x7FFFFFFFu));
    float ao_packed = saturate(mad(ao_signed, 0.5f, 0.5f));

    // Specular AA
    float spec_aa_str = cb_mat.Load<float>(124u);
    float final_rough = nv_gbuf_apply_specular_aa(n_w, rough_grz, spec_aa_str, cb_frame);

    // Stage 8: Multi-RT decal alpha + 6-RTV GBuffer packing
    float decal_alpha = (inst_alpha * inp.col0.w) * saturate(albedo_tx4.w);

#if DECAL_POW_ALPHA
    float4 mat_192    = cb_mat.Load<float4>(192u); // .x=rt12_sc, .y=rt3_sc, .z=rt0_pow, .w=rt4_pow
    float2 mat_208    = cb_mat.Load<float2>(208u); // .x=rt12_pow, .y=rt3_pow
    float  log2_alpha = log2(decal_alpha);

    float alpha_rt0  = r3_decal_pow_alpha(mat_176.z, mat_192.z, log2_alpha);
    float alpha_rt12 = r3_decal_pow_alpha(mat_192.x, mat_208.x, log2_alpha);
    float alpha_rt3  = r3_decal_pow_alpha(mat_192.y, mat_208.y, log2_alpha);
    float alpha_rt4  = r3_decal_pow_alpha(mat_176.w, mat_192.w, log2_alpha);
    float alpha_rt5  = ((mat_176.x != 2.0f) ? mat_160.w : 0.0f) * decal_alpha;
#else
    float alpha_rt0  = decal_alpha;
    float alpha_rt12 = decal_alpha;
    float alpha_rt3  = decal_alpha;
    float alpha_rt4  = decal_alpha;
    float alpha_rt5  = ((rt5_mode != 2.0f) ? mat_160.w : 0.0f) * decal_alpha;
#endif

    float3 oct_nrm   = nv_gbuf_encode_oct12x12_unorm8x3(n_w);
    float  f0_scale  = saturate(mad(mat_16.w, kNvGbufDielectricF0, kNvGbufDielectricF0));
    float3 f0_enc    = nv_gbuf_encode_f0_dual_sqrt(base_albedo, spec_tx.x, f0_scale, cb_frame);

    uint  mat_ids    = cb_inst.Load<uint>(20u);
    float mat_id0    = float(mat_ids & 0xFFu) * kNvGbufInv255;

    float dither_off = mad(dither_ign, kNvGbufTwoOver255, kNvGbufNegInv255);
    float one_m_met  = saturate(1.0f - spec_tx.x);

    PSOutput out_g;
    out_g.gbuf0 = float4(base_albedo * one_m_met, alpha_rt0);
    out_g.gbuf1 = float4(1.0f - final_rough, oct_nrm.x, oct_nrm.y, alpha_rt12);
    out_g.gbuf2 = float4(f0_enc, alpha_rt12);
    out_g.gbuf3 = float4(saturate(ao_packed + dither_off), saturate(wetness + dither_off), mat_id0, alpha_rt3);
    out_g.gbuf4 = float4(mad(n_w, 0.5f, 0.5f), alpha_rt4);
    out_g.gbuf5 = float4(0.0f, 0.0f, 0.0f, alpha_rt5);
    return out_g;
}
