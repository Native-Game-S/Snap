// Clean-room HLSL implementation of prop_batch:PS_DeferredTextured_942fcba4
// Unit 4: d1121ca89fe3f52d5ec464208065f83b (#2 hottest GBuffer 6RTV material PS across 8/9 scenes)
//
// 5-RTV Deferred GBuffer PBR Material PS (SV_Target0..4):
//   1. Early screen-space 64-frame temporal IGN crossfade stipple discard (TEXCOORD17.x).
//   2. Root-uniform bindless material texture table fetch (t0[86] + ud[23]):
//      albedo, mask, detail Texture2DArray, spec(metallic/roughness), tangent normal.
//   3. FP16-rounded TBN basis reconstruction + rain-blocker occlusion (s0 cmp / s1 linear).
//   4. Optional UV rotation + detail Texture2DArray (1-tap or stochastic 2-tap anti-tiling
//      SampleGrad) with whiteout normal blending, roughness modulation, and detail albedo gain.
//   5. sRGB-to-linear material tint, cavity vertex-color blending, Rec.709-luminance COLOR2
//      prop/region tinting, world wetness + dry override, grazing Fresnel roughness, Schlick
//      distance AO ramp, 2x2 quad subsurface flag reduction, and coarse-derivative specular AA.
//   6. 12+12-bit octahedral normal, dual-sqrt F0, IGN-dithered AO/wetness + material IDs,
//      and screen-space motion vector output.
//
// Simplification (NV_GBUF_SIMPLIFY_PB=1, independently revertible):
//   - Folds Oracle's provably-false quadOp(0)/quadOp(0) dead guard branch (keeping the active
//     2x2 QuadReadAcrossX/Y subsurface sum), merges 5 scalar bindless material descriptor loads
//     at t0[86] (+0,+4,+12,+16,+20) into uint4+uint2, merges cb_frame[304..308] into float2,
//     deduplicates cb_env[504], hoists CBV/sampler heap handles, eliminates 5 WaveReadLaneFirst
//     calls on draw-uniform ud[23], and uses hardware DerivCoarseX/Y.

#include "nv_gbuf_common.hlsli"

#ifndef NV_GBUF_SIMPLIFY_PB
#define NV_GBUF_SIMPLIFY_PB 1
#endif

SamplerComparisonState g_samp_rain_cmp : register(s0, space0);
SamplerState           g_samp_rain_lin : register(s1, space0);

// Tightly packed ISG1 matching Oracle & upstream VS (7b6d2d595413):
//   r0: SV_Position.xyzw  r1: COLOR1.xyzw      r2: TEXCOORD0.xy + TEXCOORD9.z
//   r3: TEXCOORD1.xyz     r4: TEXCOORD4.xyzw   r5: TEXCOORD3.xyz
//   r6: COLOR2.xyzw       r7: TEXCOORD10.xyzw  r8: nointerpolation TEXCOORD17.xyzw
struct PSInput
{
    float4 sv_pos : SV_Position;
    float4 col1   : COLOR1;
    float2 uv0    : TEXCOORD0;
    float  det_sc : TEXCOORD9;
    float3 nrm_w  : TEXCOORD1;
    float4 tan_w  : TEXCOORD4;
    float3 pos_w  : TEXCOORD3;
    float4 col2   : COLOR2;
    float4 prev_p : TEXCOORD10;
    nointerpolation float4 inst_p : TEXCOORD17;
};

struct PSOutput
{
    float4 gbuf0 : SV_Target0; // diffuse albedo RGB + subsurface subtype flag (0 or 5/255)
    float4 gbuf1 : SV_Target1; // smoothness + 12+12-bit octahedral normal (3x UNORM8)
    float4 gbuf2 : SV_Target2; // dual-sqrt F0/specular RGB + subsurface payload (or 0.5)
    float4 gbuf3 : SV_Target3; // dithered distance-scaled AO + wetness + material IDs (u8x2)
    float2 gbuf4 : SV_Target4; // screen-space motion vector XY
};

PSOutput PS_DeferredTextured_PropBatch(PSInput inp)
{
    const uint t0 = g_rage_table_base_bytes.x;
    const uint t1 = g_rage_table_base_bytes.y;
    const uint t2 = g_rage_table_base_bytes.z;
    const uint mat_desc_off = g_rage_inline_4.w; // ud[23]

    // Hoisted CBV handles
    ByteAddressBuffer cb_frame    = rage_raw_srv(t0, 55u); // +1760
    ByteAddressBuffer cb_env      = rage_raw_srv(t0, 50u); // +1600
    ByteAddressBuffer cb_mat_desc = rage_raw_srv(t0, 86u); // +2752
    ByteAddressBuffer cb_fade     = rage_raw_srv(t1, 0u);  // +0
    ByteAddressBuffer cb_inst     = rage_raw_srv(t1, 2u);  // +64
    ByteAddressBuffer cb_cam      = rage_raw_srv(t1, 5u);  // +160
    ByteAddressBuffer cb_world    = rage_raw_srv(t1, 9u);  // +288
    ByteAddressBuffer cb_mat      = rage_raw_srv(t2, 0u);  // +0

    // Stage 1: Early temporal IGN stipple crossfade discard
    uint  frame_idx   = cb_frame.Load<uint>(1520u);
    uint  fade_invert = cb_fade.Load<uint>(32u);
    float fade_thresh = (fade_invert != 0u) ? (1.0f - inp.inst_p.x) : inp.inst_p.x;
    float stipple_ign = nv_gbuf_ign(inp.sv_pos.xy, frame_idx, 9u);
    if (stipple_ign > fade_thresh)
    {
        discard;
    }

    // Stage 2: Fetch bindless material texture heap slots (draw-uniform via root constant ud[23])
#if NV_GBUF_SIMPLIFY_PB
    uint4 slots_03 = cb_mat_desc.Load<uint4>(mat_desc_off);
    uint2 slots_45 = cb_mat_desc.Load<uint2>(mat_desc_off + 16u);
    uint  albedo_s = slots_03.x;
    uint  mask_s   = slots_03.y;
    uint  detail_s = slots_03.w;
    uint  spec_s   = slots_45.x;
    uint  normal_s = slots_45.y;
#else
    uint  albedo_s = cb_mat_desc.Load<uint>(mat_desc_off + 0u);
    uint  mask_s   = cb_mat_desc.Load<uint>(mat_desc_off + 4u);
    uint  detail_s = cb_mat_desc.Load<uint>(mat_desc_off + 12u);
    uint  spec_s   = cb_mat_desc.Load<uint>(mat_desc_off + 16u);
    uint  normal_s = cb_mat_desc.Load<uint>(mat_desc_off + 20u);
#endif

    // Camera view ray & camera-relative world position
    NvGbufCamFrame cam = nv_gbuf_reconstruct_view(cb_cam, inp.sv_pos);
    float3 cam_origin  = cb_world.Load<float3>(192u);
    float3 rel_world   = inp.pos_w - cam_origin;

    // FP16-rounded TBN basis construction
    float3 n_f16  = nv_gbuf_round_f16_3(inp.nrm_w);
    float3 t_f16  = nv_gbuf_round_f16_3(inp.tan_w.xyz);
    float  t_sign = f16tof32(f32tof16(inp.tan_w.w));
    float3 b_raw  = cross(t_f16, n_f16) * t_sign;

    // Stage 3: Rain-blocker occlusion
    uint2 env_532      = cb_env.Load<uint2>(532u);
    uint  env_flags    = env_532.x;
    float wet_uv_scale = asfloat(env_532.y);
    uint  env_p504     = cb_env.Load<uint>(504u);

    float rain_occ = nv_gbuf_eval_rain_occlusion(
        t0, cb_env, env_flags, env_p504, rel_world, g_samp_rain_cmp, g_samp_rain_lin);

    // Stage 4: Material parameters & base texture sampling (prop_batch cb_mat layout)
    float2 mat_32  = cb_mat.Load<float2>(32u);  // .x = col2_tint_blend, .y = col2_luma_scale
    float4 mat_48  = cb_mat.Load<float4>(48u);  // .x = det_ao_sc, .y = ao_base, .z = dry_scale, .w = graz_boost
    float2 mat_64  = cb_mat.Load<float2>(64u);  // .x = f0_scale, .y = subsurf_bias
    float  bump_sc = cb_mat.Load<float>(140u);
    float2 mat_176 = cb_mat.Load<float2>(176u); // .x = subsurf_thresh, .y = tint_blend
    float3 det_p1  = cb_mat.Load<float3>(212u); // .x = det_bump, .y = det_uv_x, .z = det_uv_y
    float4 det_p2  = cb_mat.Load<float4>(224u); // .x = det_w_ovr, .y = det_slice_ovr, .z = stoch, .w = uv_rot_deg
    float3 det_p3  = cb_mat.Load<float3>(240u); // .x = det_alb_sc, .y = det_r_lo, .z = det_r_hi

    SamplerState smp_67 = nv_gbuf_heap_sampler(67u);
    SamplerState smp_82 = nv_gbuf_heap_sampler(82u);
    SamplerState smp_75 = nv_gbuf_heap_sampler(75u);

    float4 mask_tx   = nv_gbuf_bindless_tex2d(mask_s).Sample(smp_67, inp.uv0);
    float2 spec_tx   = nv_gbuf_bindless_tex2d(spec_s).Sample(smp_67, inp.uv0).xy;
    float3 albedo_tx = nv_gbuf_bindless_tex2d(albedo_s).Sample(smp_82, inp.uv0).xyz;

    // Normalize TBN vectors
    float3 t_unit = t_f16 * rsqrt(dot(t_f16, t_f16));
    float3 b_unit = nv_gbuf_normalize_zero_safe(b_raw);
    float3 n_unit = n_f16 * rsqrt(dot(n_f16, n_f16));

    // Subsurface / cavity mask & optional UV rotation
    float inv_mask_w = 1.0f - mask_tx.w;
    float subsurf_v  = saturate(mat_64.y + saturate(inv_mask_w - mat_176.x));
    float cavity_a   = mat_176.x * inv_mask_w;
    float cavity_inv = mad(-inv_mask_w, mat_176.x, 1.0f);

    float2 det_uv_base = inp.uv0;
    if (asuint(det_p2.w) != 0u)
    {
        float rot_s, rot_c;
        nv_gbuf_sincos_turns(det_p2.w * 0.002777777612f, rot_s, rot_c);
        det_uv_base = float2(
            mad(rot_c, inp.uv0.x, -(rot_s * inp.uv0.y)),
            mad(rot_c, inp.uv0.y,   rot_s * inp.uv0.x));
    }

    // Stage 5: Optional detail Texture2DArray (skip when det_uv_scale == (24, 24))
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
            uint3 lut = cb_mat.Load<uint3>(272u);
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

    // Stage 6: Base normal map + whiteout detail normal blend + world transform
    float2 nrm_tx   = nv_gbuf_bindless_tex2d(normal_s).Sample(smp_75, inp.uv0).xy;
    float2 base_n   = mad(nrm_tx, 2.0f, -1.0f);
    float  wn_k     = (mad(base_n.x, det_n_xy.x, mad(base_n.y, det_n_xy.y, 2.0f))) * 0.5f;
    float2 comb_n   = mad(wn_k, base_n, -det_n_xy);
    float  comb_z   = sqrt(max(9.999999747e-05f, 1.0f - dot(comb_n, comb_n)));
    float2 scaled_n = (bump_sc != 1.0f) ? (bump_sc * comb_n) : comb_n;

    float3 n_world_raw = mad(t_unit, scaled_n.x, mad(b_unit, scaled_n.y, n_unit * comb_z));
    float3 n_w         = nv_gbuf_normalize_zero_safe(n_world_raw);

    // Stage 7: Detail roughness / albedo / tint + COLOR2 Rec.709-luminance prop tinting
    float3 tint_lin = nv_gbuf_srgb_to_linear(cb_mat.Load<float3>(192u));
    float  det_ao_k = cb_mat.Load<float4>(256u).w;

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
    float cav_ss = mad(mat_176.y, (cav_2 * cav_2) * mad(cav_2, -2.0f, 3.0f) - cavity_inv, cavity_inv);
    float cav_t  = saturate((0.5f - cavity_a) * 2.0f);
    float tint_w = mat_176.y * ((cav_t * cav_t) * mad(cav_t, -2.0f, 3.0f));

    float3 vcol_mod    = mad(cav_ss, inp.col1.xyz - 1.0f, 1.0f);
    float3 tint_col    = lerp(vcol_mod, tint_lin, tint_w);
    float3 base_alb_0  = (albedo_tx * alb_det) * tint_col;

    // COLOR2 prop/region tint modulated by Rec.709 luminance & cavity_inv * col2.a
    float  luma        = mad(0.07209999859f, base_alb_0.z, mad(0.212500006f, base_alb_0.x, 0.7153999805f * base_alb_0.y));
    float  col2_blend  = mat_32.x * (cavity_inv * inp.col2.w);
    float3 base_albedo = lerp(base_alb_0, (mat_32.y * luma) * inp.col2.xyz, col2_blend);

    // Stage 8: Wetness, grazing Fresnel roughness, and Schlick distance AO ramp
    float wet_bias_unused = 0.0f;
    float world_wet = nv_gbuf_sample_world_wetness(
        t0, cb_env, env_p504, wet_uv_scale, cam.view_pos.xy - cam_origin.xy, rain_occ, n_f16.z, wet_bias_unused);

    float inst_wet_dis = cb_inst.Load<float>(0u);
    float eff_wet      = (inst_wet_dis <= 0.0f) ? world_wet : 0.0f;
    float dry_atten    = saturate(mad(-10.0f, eff_wet, 1.0f));
    float wetness      = clamp(mad(-dry_atten, mat_48.z, eff_wet), -1.0f, 1.0f);

    // View direction & grazing Fresnel: (1 - dot(N, -V))^10
    float  v_rlen    = rsqrt(dot(cam.view_pos, cam.view_pos));
    float3 neg_vdir  = nv_gbuf_mul_zero_safe3(cam.view_pos, -v_rlen);
    float  ndotv_w   = mad(n_w.z, neg_vdir.z, mad(n_w.x, neg_vdir.x, nv_gbuf_mul_zero_safe(n_w.y, neg_vdir.y)));
    float  fr1       = saturate(1.0f - ndotv_w);
    float  fr2       = fr1 * fr1;
    float  fr4       = fr2 * fr2;
    float  fr10      = (fr4 * fr4) * fr2;
    float  rough_grz = mad(fr10, mad(mat_48.w + 1.0f, rough_0, -rough_0), rough_0);

    // Distance Schlick-gain AO/POM scale
    float4 dist_p = cb_frame.Load<float4>(312u); // .x=min, .y=max, .z=k, .w=pivot
    float  dist_t = saturate((inp.sv_pos.w - dist_p.x) * nv_gbuf_rcp_posinf(dist_p.y - dist_p.x));
    float  dist_w = nv_gbuf_schlick_gain(dist_t, dist_p.z, dist_p.w);

#if NV_GBUF_SIMPLIFY_PB
    float2 dist_ao_nf = cb_frame.Load<float2>(304u); // .x=near(+304), .y=far(+308)
    float  dist_ao_n  = dist_ao_nf.x;
    float  dist_ao_f  = dist_ao_nf.y;
#else
    float  dist_ao_f  = cb_frame.Load<float>(308u);
    float  dist_ao_n  = cb_frame.Load<float>(304u);
#endif
    float dither_ign = nv_gbuf_ign(inp.sv_pos.xy, frame_idx, 19u);

    float raw_ao    = mat_48.y + mat_48.x * ((mask_tx.z - 0.4941176474f) + det_ao_delta);
    float ao_scaled = mad(dist_ao_f - dist_ao_n, dist_w, dist_ao_n) * raw_ao;
    float ndotv_f16 = max(0.1736399978f, dot(n_f16, neg_vdir));
    float ao_norm   = nv_gbuf_mul_zero_safe(ao_scaled, rcp((2.879520893f * ndotv_f16) * dist_ao_f));
    float ao_signed = asfloat((asuint(ao_norm) & 0x80000000u) | (asuint(sqrt(abs(ao_norm))) & 0x7FFFFFFFu));
    float ao_packed = saturate(mad(ao_signed, 0.5f, 0.5f));

    // Stage 9: 2x2 quad subsurface flag reduction + specular AA
    // (Oracle's quadOp(0)/quadOp(0) guard is statically false; active path is unconditional 2x2 sum)
    float sub_x    = subsurf_v + QuadReadAcrossX(subsurf_v);
    bool  has_sub  = ((sub_x + QuadReadAcrossY(sub_x)) > 0.0f);
    float gbuf0_a  = has_sub ? kNvGbufFiveOver255 : 0.0f;
    float gbuf2_a  = has_sub ? subsurf_v : 0.5f;

    float spec_aa_str = cb_mat.Load<float>(156u);
    float final_rough = nv_gbuf_apply_specular_aa(n_w, rough_grz, spec_aa_str, cb_frame);

    // Stage 10: Pack 5-RTV GBuffer outputs
    float3 oct_nrm   = nv_gbuf_encode_oct12x12_unorm8x3(n_w);
    float  f0_scale  = saturate(mad(mat_64.x, kNvGbufDielectricF0, kNvGbufDielectricF0));
    float3 f0_enc    = nv_gbuf_encode_f0_dual_sqrt(base_albedo, spec_tx.x, f0_scale, cb_frame);
    float2 motion_xy = nv_gbuf_compute_motion_vector(inp.prev_p, inp.sv_pos.xy, cam.jitter_half);

    uint  mat_ids    = cb_inst.Load<uint>(20u);
    float mat_id0    = float(mat_ids & 0xFFu) * kNvGbufInv255;
    float mat_id1    = float((mat_ids >> 8) & 0xFFu) * kNvGbufInv255;

    float dither_off = mad(dither_ign, kNvGbufTwoOver255, kNvGbufNegInv255);
    float one_m_met  = saturate(1.0f - spec_tx.x);

    PSOutput out_g;
    out_g.gbuf0 = float4(base_albedo * one_m_met, gbuf0_a);
    out_g.gbuf1 = float4(1.0f - final_rough, oct_nrm);
    out_g.gbuf2 = float4(f0_enc, gbuf2_a);
    out_g.gbuf3 = float4(saturate(ao_packed + dither_off), saturate(wetness + dither_off), mat_id0, mat_id1);
    out_g.gbuf4 = motion_xy;
    return out_g;
}
