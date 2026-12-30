// Clean-room HLSL implementation of standard_decal_blend:PS_DeferredTextured_c5fd36bb
// Unit 6 (1 unique = 2 alias keys, 6-RTV GBuffer Deferred Decal Blend PS):
//   - 22f33b3ce624a5ff0a9b212287391c57 (standard_decal_blend)
//   - 99c99f76b3573a84acb9c14a67f8f7a7 (standard_decal_blend_no_ss_write)
//
// 6-RTV Deferred GBuffer Decal Blend PS (SV_Target0..5):
//   1. Root-uniform bindless material texture table fetch (t0[86] + ud[23]):
//      contiguous 5-slot layout: detail(+0), spec(+4), albedo(+8), normal(+12), mask(+16).
//   2. FP16-rounded TBN basis reconstruction + rain-blocker occlusion (s0 cmp / s1 linear).
//   3. Optional UV rotation + detail Texture2DArray (1-tap or stochastic 2-tap SampleGrad)
//      with whiteout normal blend, roughness/albedo/AO detail modulation.
//   4. sRGB tint + cavity vertex-color blend, world/instance wetness + dry override, grazing
//      Fresnel roughness, Schlick distance AO ramp, and coarse-derivative specular AA.
//   5. Per-RT power-curved decal alpha channels driven by (inst_alpha * COLOR0.a * saturate(albedo.a)):
//      SV_Target0 (albedo + rt0_alpha), SV_Target1 (smoothness + oct12x12 lo/mid + rt12_alpha),
//      SV_Target2 (dual-sqrt F0 + rt12_alpha), SV_Target3 (dithered AO/wetness + mat_id0 + rt3_alpha),
//      SV_Target4 (uncompressed world normal * 0.5 + 0.5 + rt4_alpha),
//      SV_Target5 (0, 0, 0, rt5_alpha).
//
// Simplification (NV_GBUF_SIMPLIFY_DECAL=1, independently revertible):
//   - Merges 5 contiguous scalar bindless material descriptor loads at t0[86] (+0,+4,+8,+12,+16)
//     into uint4 + uint (2 loads), merges cb_frame[304..308] into float2, deduplicates cb_env[504],
//     hoists all CBV/sampler heap handles, eliminates 5 WaveReadLaneFirst calls on draw-uniform
//     ud[23], and uses native hardware DerivCoarseX/Y instead of software quadReadLaneAt.

#include "nv_gbuf_common.hlsli"

#ifndef NV_GBUF_SIMPLIFY_DECAL
#define NV_GBUF_SIMPLIFY_DECAL 1
#endif

SamplerComparisonState g_samp_rain_cmp : register(s0, space0);
SamplerState           g_samp_rain_lin : register(s1, space0);

// Tightly packed ISG1 matching Oracle & upstream VS (068d89cb1a8b):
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

static inline float nv_gbuf_decal_pow_alpha(float scale, float exponent, float log2_alpha)
{
    float p = exp2(nv_gbuf_mul_zero_safe(exponent, log2_alpha));
    return nv_gbuf_mul_zero_safe(scale, p);
}

PSOutput PS_DeferredTextured_DecalBlend(PSInput inp)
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
#if NV_GBUF_SIMPLIFY_DECAL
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

    float3 cam_origin = cb_world.Load<float3>(192u);
    float3 rel_world  = inp.pos_w - cam_origin;

    // FP16-rounded TBN basis construction
    float3 n_f16  = nv_gbuf_round_f16_3(inp.nrm_w);
    float3 t_f16  = nv_gbuf_round_f16_3(inp.tan_w.xyz);
    float  t_sign = f16tof32(f32tof16(inp.tan_w.w));
    float3 b_raw  = cross(t_f16, n_f16) * t_sign;

    // Stage 2: Rain-blocker occlusion
    uint2 env_532      = cb_env.Load<uint2>(532u);
    uint  env_flags    = env_532.x;
    float wet_uv_scale = asfloat(env_532.y);
    uint  env_p504     = cb_env.Load<uint>(504u);

    float rain_occ = nv_gbuf_eval_rain_occlusion(
        t0, cb_env, env_flags, env_p504, rel_world, g_samp_rain_cmp, g_samp_rain_lin);

    // Stage 3: Material parameters & base texture sampling
    float  inst_alpha = cb_inst_alpha.Load<float>(0u);
    float  det_ao_sc  = cb_mat.Load<float>(12u);
    float4 mat_16     = cb_mat.Load<float4>(16u);  // .x=ao_base, .y=dry_scale, .z=graz_boost, .w=f0_scale
    float  bump_sc    = cb_mat.Load<float>(108u);
    float2 mat_144    = cb_mat.Load<float2>(144u); // .x=cavity_sc, .y=tint_blend
    float3 det_p1     = cb_mat.Load<float3>(228u); // .x=det_bump, .y=det_uv_x, .z=det_uv_y
    float4 det_p2     = cb_mat.Load<float4>(240u); // .x=det_w_ovr, .y=det_slice_ovr, .z=stoch, .w=uv_rot_deg
    float3 det_p3     = cb_mat.Load<float3>(256u); // .x=det_alb_sc, .y=det_r_lo, .z=det_r_hi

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

    // Cavity mask & optional UV rotation
    float inv_mask_w = 1.0f - mask_tx.w;
    float cavity_a   = mat_144.x * inv_mask_w;
    float cavity_inv = mad(-inv_mask_w, mat_144.x, 1.0f);

    float2 det_uv_base = inp.uv0;
    if (asuint(det_p2.w) != 0u)
    {
        float rot_s, rot_c;
        nv_gbuf_sincos_turns(det_p2.w * 0.002777777612f, rot_s, rot_c);
        det_uv_base = float2(
            mad(rot_c, inp.uv0.x, -(rot_s * inp.uv0.y)),
            mad(rot_c, inp.uv0.y,   rot_s * inp.uv0.x));
    }

    // Stage 4: Optional detail Texture2DArray (skip when det_uv_scale == (24, 24))
    float2 det_n_xy = float2(0.0f, 0.0f);
    float  det_h    = 0.5f;
    if (!(det_p1.y == 24.0f && det_p1.z == 24.0f))
    {
        float det_w = (det_p2.x < 0.0f) ? mask_tx.x : det_p2.x;
        float det_slice;
        if (det_p2.y >= 0.0f)
        {
            det_slice = det_p2.y;
        }
        else
        {
            uint3 lut = cb_mat.Load<uint3>(288u);
            uint  sh  = (uint(16.0f * mask_tx.y) << 1) & 31u;
            uint  b0  = (lut.x >> sh) & 3u;
            uint  b1  = (lut.y >> sh) & 3u;
            uint  b2  = (lut.z >> sh) & 3u;
            det_slice = float(b0 | (b1 << 2) | (b2 << 4));
        }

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

    // Stage 6: Detail roughness / albedo / tint modulation
    float4 mat_160  = cb_mat.Load<float4>(160u); // .xyz=tint_srgb, .w=rt5_alpha_scale
    float4 mat_176  = cb_mat.Load<float4>(176u); // .x=rt5_mode, .z=rt0_alpha_sc, .w=rt4_alpha_sc
    float  det_ao_k = cb_mat.Load<float>(284u);
    float3 tint_lin = nv_gbuf_srgb_to_linear(mat_160.xyz);

    float r_lo_w  = saturate(mad(det_h, -2.0f, 1.0f));
    float r_hi_w  = saturate(mad(det_h,  2.0f, -1.0f)) * 0.5f;
    float rough_0 = saturate(mad(r_hi_w, det_p3.z, mad(det_p3.y, r_lo_w, spec_tx.y)));
    float alb_det = mad(mad(saturate(det_h), 2.0f, -1.0f), det_p3.x, 1.0f);

    // Overlay blend of mask_tx.z with detail height
    float ovl_lo = mad(2.0f * mask_tx.z, det_h, -mask_tx.z);
    float ovl_hi = mad(-2.0f * (1.0f - mask_tx.z), 1.0f - det_h, mad(-2.0f * mask_tx.z, det_h, 1.0f));
    float det_ao_delta = det_ao_k * ((mask_tx.z < 0.5f) ? ovl_lo : (ovl_hi + ovl_lo));

    // Smoothstep cavity & sRGB tint blend
    float cav_2  = saturate(cavity_inv * 2.0f);
    float cav_ss = mad(mat_144.y, (cav_2 * cav_2) * mad(cav_2, -2.0f, 3.0f) - cavity_inv, cavity_inv);
    float cav_t  = saturate((0.5f - cavity_a) * 2.0f);
    float tint_w = mat_144.y * ((cav_t * cav_t) * mad(cav_t, -2.0f, 3.0f));

    float3 vcol_mod    = mad(cav_ss, inp.col1.xyz - 1.0f, 1.0f);
    float3 tint_col    = lerp(vcol_mod, tint_lin, tint_w);
    float3 base_albedo = (albedo_tx4.xyz * alb_det) * tint_col;

    // Stage 7: Wetness, grazing Fresnel roughness, and Schlick distance AO ramp
    float wet_bias_factor = 0.0f;
    float world_wet = nv_gbuf_sample_world_wetness(
        t0, cb_env, env_p504, wet_uv_scale, view_pos.xy - cam_origin.xy, rain_occ, n_f16.z, wet_bias_factor);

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

    // View direction & grazing Fresnel: (1 - dot(N, -V))^10
    float  v_rlen    = rsqrt(dot(view_pos, view_pos));
    float3 neg_vdir  = nv_gbuf_mul_zero_safe3(view_pos, -v_rlen);
    float  ndotv_w   = mad(n_w.z, neg_vdir.z, mad(n_w.x, neg_vdir.x, nv_gbuf_mul_zero_safe(n_w.y, neg_vdir.y)));
    float  fr1       = saturate(1.0f - ndotv_w);
    float  fr2       = fr1 * fr1;
    float  fr4       = fr2 * fr2;
    float  fr10      = (fr4 * fr4) * fr2;
    float  rough_grz = mad(fr10, mad(mat_16.z + 1.0f, rough_0, -rough_0), rough_0);

    // Distance Schlick-gain AO/POM scale
    float4 dist_p = cb_frame.Load<float4>(312u); // .x=min, .y=max, .z=k, .w=pivot
    float  dist_t = saturate((inp.sv_pos.w - dist_p.x) * nv_gbuf_rcp_posinf(dist_p.y - dist_p.x));
    float  dist_w = nv_gbuf_schlick_gain(dist_t, dist_p.z, dist_p.w);

#if NV_GBUF_SIMPLIFY_DECAL
    float2 dist_ao_nf = cb_frame.Load<float2>(304u); // .x=near(+304), .y=far(+308)
    float  dist_ao_n  = dist_ao_nf.x;
    float  dist_ao_f  = dist_ao_nf.y;
#else
    float  dist_ao_f  = cb_frame.Load<float>(308u);
    float  dist_ao_n  = cb_frame.Load<float>(304u);
#endif
    uint  frame_idx  = cb_frame.Load<uint>(1520u);
    float dither_ign = nv_gbuf_ign(inp.sv_pos.xy, frame_idx, 19u);

    float raw_ao    = mat_16.x + det_ao_sc * ((mask_tx.z - 0.4941176474f) + det_ao_delta);
    float ao_scaled = mad(dist_ao_f - dist_ao_n, dist_w, dist_ao_n) * raw_ao;
    float ndotv_f16 = max(0.1736399978f, dot(n_f16, neg_vdir));
    float ao_norm   = nv_gbuf_mul_zero_safe(ao_scaled, rcp((2.879520893f * ndotv_f16) * dist_ao_f));
    float ao_signed = asfloat((asuint(ao_norm) & 0x80000000u) | (asuint(sqrt(abs(ao_norm))) & 0x7FFFFFFFu));
    float ao_packed = saturate(mad(ao_signed, 0.5f, 0.5f));

    // Specular AA
    float spec_aa_str = cb_mat.Load<float>(124u);
    float final_rough = nv_gbuf_apply_specular_aa(n_w, rough_grz, spec_aa_str, cb_frame);

    // Stage 8: Multi-RT decal blend alpha curves + 6-RTV GBuffer packing
    float4 mat_192 = cb_mat.Load<float4>(192u); // .x=rt12_sc, .y=rt3_sc, .z=rt0_pow, .w=rt4_pow
    float2 mat_208 = cb_mat.Load<float2>(208u); // .x=rt12_pow, .y=rt3_pow

    float decal_alpha = (inst_alpha * inp.col0.w) * saturate(albedo_tx4.w);
    float log2_alpha  = log2(decal_alpha);

    float alpha_rt0  = nv_gbuf_decal_pow_alpha(mat_176.z, mat_192.z, log2_alpha);
    float alpha_rt12 = nv_gbuf_decal_pow_alpha(mat_192.x, mat_208.x, log2_alpha);
    float alpha_rt3  = nv_gbuf_decal_pow_alpha(mat_192.y, mat_208.y, log2_alpha);
    float alpha_rt4  = nv_gbuf_decal_pow_alpha(mat_176.w, mat_192.w, log2_alpha);
    float alpha_rt5  = ((mat_176.x != 2.0f) ? mat_160.w : 0.0f) * decal_alpha;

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
