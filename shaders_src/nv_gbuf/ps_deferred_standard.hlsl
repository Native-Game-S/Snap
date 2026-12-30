// Clean-room HLSL implementation of standard:PS_DeferredTextured[_AlphaClip]_c5fd36bb
// Covers:
//   - Unit 3 (STD_ALPHA_CLIP=0): adea052c8df7dc1dc31a6f7c3e6d9af1 (#1 hottest 9/9 scenes)
//   - Unit 5 (STD_ALPHA_CLIP=1): f30c0d74abb303ce0a76523a238b9876 (AlphaClip, NV_S06=0.103/0.075ms)
//
// 5-RTV Deferred GBuffer PBR Material PS (SV_Target0..4):
//   1. Root-uniform bindless material texture table fetch (t0[86] + ud[23]):
//      albedo, mask, detail Texture2DArray, spec(metallic/roughness), tangent normal.
//   2. FP16-rounded TBN basis reconstruction (TEXCOORD1 normal + TEXCOORD4 tangent/sign).
//   3. Rain-blocker heightmap/depth occlusion (s0 cmp / s1 linear).
//   4. Optional UV rotation + detail Texture2DArray (1-tap or stochastic 2-tap anti-tiling
//      SampleGrad) with whiteout normal blending, roughness modulation, and detail albedo gain.
//   5. sRGB-to-linear material tint, cavity/subsurface vertex-color blending, world wetness
//      + per-instance wetness/dry override, grazing Fresnel roughness, Schlick distance AO ramp,
//      helper-lane-aware quad subtype tagging, and coarse-derivative specular AA.
//   6. 12+12-bit octahedral normal, dual-sqrt F0, IGN-dithered AO/wetness + material IDs,
//      and screen-space motion vector output.
//
// Simplification (NV_GBUF_SIMPLIFY_STD=1, independently revertible):
//   - Merges 5 scalar bindless material descriptor loads at t0[86] (+0,+4,+12,+16,+20) into
//     2 vector loads (uint4 + uint2), merges cb_frame[304..308] into float2, deduplicates
//     cb_env[504] across rain/wetness, hoists all CBV & sampler heap handles, eliminates
//     unnecessary WaveReadLaneFirst on draw-uniform root-constant descriptor loads, and uses
//     native hardware DerivCoarseX/Y instead of software quadReadLaneAt.

#include "nv_gbuf_common.hlsli"

#ifndef NV_GBUF_SIMPLIFY_STD
#define NV_GBUF_SIMPLIFY_STD 1
#endif

#ifndef STD_ALPHA_CLIP
#define STD_ALPHA_CLIP 0
#endif

SamplerComparisonState g_samp_rain_cmp : register(s0, space0);
SamplerState           g_samp_rain_lin : register(s1, space0);

// Tightly packed ISG1 matching Oracle & upstream MS_VS_TransformD_c5fd36bb (1f7f366b2cb3):
//   r0: SV_Position.xyzw  r1: COLOR1.xyzw  r2: TEXCOORD0.xy + TEXCOORD9.z
//   r3: TEXCOORD1.xyz     r4: TEXCOORD4.xyzw  r5: TEXCOORD3.xyz  r6: TEXCOORD10.xyzw
struct PSInput
{
    float4 sv_pos : SV_Position;
    float4 col1   : COLOR1;
    float2 uv0    : TEXCOORD0;
    float  det_sc : TEXCOORD9;
    float3 nrm_w  : TEXCOORD1;
    float4 tan_w  : TEXCOORD4;
    float3 pos_w  : TEXCOORD3;
    float4 prev_p : TEXCOORD10;
};

struct PSOutput
{
    float4 gbuf0 : SV_Target0; // diffuse albedo RGB + material subtype tag
    float4 gbuf1 : SV_Target1; // smoothness + 12+12-bit octahedral normal (3x UNORM8)
    float4 gbuf2 : SV_Target2; // dual-sqrt F0/specular RGB + auxiliary subtype payload
    float4 gbuf3 : SV_Target3; // dithered distance-scaled AO + wetness + material IDs (u8x2)
    float2 gbuf4 : SV_Target4; // screen-space motion vector XY
};

PSOutput PS_DeferredTextured_Standard(PSInput inp)
{
    const uint t0 = g_rage_table_base_bytes.x;
    const uint t1 = g_rage_table_base_bytes.y;
    const uint t2 = g_rage_table_base_bytes.z;
    const uint mat_desc_off = g_rage_inline_4.w; // ud[23]

    // Hoisted CBV handles (replaces 46 repeated createHandleFromHeap ops)
    ByteAddressBuffer cb_mat_desc = rage_raw_srv(t0, 86u); // +2752
    ByteAddressBuffer cb_env      = rage_raw_srv(t0, 50u); // +1600
    ByteAddressBuffer cb_frame    = rage_raw_srv(t0, 55u); // +1760
    ByteAddressBuffer cb_inst     = rage_raw_srv(t1, 1u);  // +32
    ByteAddressBuffer cb_cam      = rage_raw_srv(t1, 3u);  // +96
    ByteAddressBuffer cb_world    = rage_raw_srv(t1, 5u);  // +160
    ByteAddressBuffer cb_mat      = rage_raw_srv(t2, 0u);  // +0

    // Stage 1: Fetch bindless material texture heap slots (draw-uniform via root constant ud[23])
#if NV_GBUF_SIMPLIFY_STD
    uint4 slots_03   = cb_mat_desc.Load<uint4>(mat_desc_off);
    uint2 slots_45   = cb_mat_desc.Load<uint2>(mat_desc_off + 16u);
    uint  albedo_s   = slots_03.x;
    uint  mask_s     = slots_03.y;
    uint  detail_s   = slots_03.w;
    uint  spec_s     = slots_45.x;
    uint  normal_s   = slots_45.y;
#else
    uint  albedo_s   = cb_mat_desc.Load<uint>(mat_desc_off + 0u);
    uint  mask_s     = cb_mat_desc.Load<uint>(mat_desc_off + 4u);
    uint  detail_s   = cb_mat_desc.Load<uint>(mat_desc_off + 12u);
    uint  spec_s     = cb_mat_desc.Load<uint>(mat_desc_off + 16u);
    uint  normal_s   = cb_mat_desc.Load<uint>(mat_desc_off + 20u);
#endif

    SamplerState smp_82 = nv_gbuf_heap_sampler(82u);

#if STD_ALPHA_CLIP
    // Early LOD-sharpened stochastic IGN alpha-clip discard; reuses albedo_tx4.rgb afterwards
    // (eliminates Oracle's duplicate albedo Texture2D.Sample before & after discard).
    Texture2D<float4> albedo_tex = nv_gbuf_bindless_tex2d(albedo_s);
    float4 albedo_tx4  = albedo_tex.Sample(smp_82, inp.uv0);
    float  inst_alpha  = rage_raw_srv(t1, 0u).Load<float>(0u);
    float  alpha_sharp = cb_mat.Load<float>(116u);
    float  alpha_raw   = inst_alpha * albedo_tx4.w;

    float lod_fade = 1.0f;
    if (alpha_sharp > 0.0f)
    {
        lod_fade = saturate(1.0f - albedo_tex.CalculateLevelOfDetail(smp_82, inp.uv0));
    }

    uint  frame_idx    = cb_frame.Load<uint>(1520u);
    float alpha_ref    = cb_env.Load<float>(4u);
    float half_band    = max(9.999999747e-05f, mad(-alpha_sharp, lod_fade, 1.0f));
    float sharp_w      = alpha_sharp * lod_fade;
    float band_hi      = saturate(alpha_ref + half_band);
    float band_lo      = saturate(alpha_ref - half_band);
    float alpha_remap  = saturate((alpha_raw - band_lo) * nv_gbuf_rcp_posinf(band_hi - band_lo));
    float eff_alpha    = mad(alpha_remap - alpha_raw, sharp_w, alpha_raw);
    float ign_clip     = nv_gbuf_ign(inp.sv_pos.xy, frame_idx, 9u);
    if (ign_clip > eff_alpha)
    {
        discard;
    }
#endif

    // Camera view ray & relative world position
    NvGbufCamFrame cam = nv_gbuf_reconstruct_view(cb_cam, inp.sv_pos);
    float3 cam_origin  = cb_world.Load<float3>(192u);
    float3 rel_world   = inp.pos_w - cam_origin;

    // FP16-rounded TBN basis construction
    float3 n_f16   = nv_gbuf_round_f16_3(inp.nrm_w);
    float3 t_f16   = nv_gbuf_round_f16_3(inp.tan_w.xyz);
    float  t_sign  = f16tof32(f32tof16(inp.tan_w.w));
    float3 b_raw   = cross(t_f16, n_f16) * t_sign;

    // Stage 2: Rain-blocker occlusion
    uint2 env_532      = cb_env.Load<uint2>(532u);
    uint  env_flags    = env_532.x;
    float wet_uv_scale = asfloat(env_532.y);
    uint  env_p504     = cb_env.Load<uint>(504u);

    float rain_occ = nv_gbuf_eval_rain_occlusion(
        t0, cb_env, env_flags, env_p504, rel_world, g_samp_rain_cmp, g_samp_rain_lin);

    // Stage 3: Material base texture sampling
    float2 mat_152 = cb_mat.Load<float2>(152u); // .x = subsurf_thresh, .y = tint_blend
    float  bump_sc = cb_mat.Load<float>(108u);
    float3 det_p1  = cb_mat.Load<float3>(180u); // .x = det_bump, .y = det_uv_x, .z = det_uv_y
    float4 mat_16  = cb_mat.Load<float4>(16u);  // .x = ao_base, .y = dry_scale, .w = graz_boost
    float3 mat_32  = cb_mat.Load<float3>(32u);  // .x = tag_id, .y = f0_scale, .z = subsurf_bias
    float4 det_p2  = cb_mat.Load<float4>(192u); // .x = det_w_ovr, .y = det_slice_ovr, .z = stoch, .w = uv_rot_deg
    float3 det_p3  = cb_mat.Load<float3>(208u); // .x = det_alb_sc, .y = det_r_lo, .z = det_r_hi

    SamplerState smp_67 = nv_gbuf_heap_sampler(67u);
    SamplerState smp_75 = nv_gbuf_heap_sampler(75u);

    float4 mask_tx   = nv_gbuf_bindless_tex2d(mask_s).Sample(smp_67, inp.uv0);
    float2 spec_tx   = nv_gbuf_bindless_tex2d(spec_s).Sample(smp_67, inp.uv0).xy;
#if STD_ALPHA_CLIP && NV_GBUF_SIMPLIFY_STD
    float3 albedo_tx = albedo_tx4.xyz;
#else
    float3 albedo_tx = nv_gbuf_bindless_tex2d(albedo_s).Sample(smp_82, inp.uv0).xyz;
#endif

    // Normalize TBN vectors
    float3 t_unit = t_f16 * rsqrt(dot(t_f16, t_f16));
    float3 b_unit = nv_gbuf_normalize_zero_safe(b_raw);
    float3 n_unit = n_f16 * rsqrt(dot(n_f16, n_f16));

    // Subsurface / cavity mask & optional UV rotation
    float inv_mask_w = 1.0f - mask_tx.w;
    float subsurf_v  = saturate(mat_32.z + saturate(inv_mask_w - mat_152.x));
    float cavity_a   = mat_152.x * inv_mask_w;
    float cavity_inv = mad(-inv_mask_w, mat_152.x, 1.0f);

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
            uint3 lut = cb_mat.Load<uint3>(240u);
            uint  sh  = (uint(16.0f * mask_tx.y) << 1) & 31u;
            uint  b0  = (lut.x >> sh) & 3u;
            uint  b1  = (lut.y >> sh) & 3u;
            uint  b2  = (lut.z >> sh) & 3u;
            det_slice = float(b0 | (b1 << 2) | (b2 << 4));
        }

        float2 det_uv = float2(det_p1.y * inp.det_sc, det_p1.z * inp.det_sc) * det_uv_base;
        float  slice_r = round(trunc(det_slice));
        float3 det_rgb = nv_gbuf_sample_detail_array(
            t0, detail_s, det_uv, slice_r, (det_p2.z != 0.0f));

        float2 dn_s = (det_rgb.xy * 2.0f - 1.0f) * det_p1.x;
        det_h       = mad(det_rgb.z - 0.5f, det_w, 0.5f);
        float2 dn_w = mad(dn_s * det_w, 0.5f, 0.5f);
        det_n_xy    = mad(dn_w, -2.0f, 1.0f);
    }

    // Stage 5: Base normal map + whiteout detail normal blend + world transform
    float2 nrm_tx = nv_gbuf_bindless_tex2d(normal_s).Sample(smp_75, inp.uv0).xy;
    float2 base_n = mad(nrm_tx, 2.0f, -1.0f);
    float  wn_k   = (mad(base_n.x, det_n_xy.x, mad(base_n.y, det_n_xy.y, 2.0f))) * 0.5f;
    float2 comb_n = mad(wn_k, base_n, -det_n_xy);
    float  comb_z = sqrt(max(9.999999747e-05f, 1.0f - dot(comb_n, comb_n)));
    float2 scaled_n = (bump_sc != 1.0f) ? (bump_sc * comb_n) : comb_n;

    float3 n_world_raw = mad(t_unit, scaled_n.x, mad(b_unit, scaled_n.y, n_unit * comb_z));
    float3 n_w         = nv_gbuf_normalize_zero_safe(n_world_raw);

    // Stage 6: Detail roughness / albedo / tint modulation
    float3 tint_lin = nv_gbuf_srgb_to_linear(cb_mat.Load<float3>(160u));
    float  det_ao_k = cb_mat.Load<float4>(224u).w;

    float r_lo_w  = saturate(mad(det_h, -2.0f, 1.0f));
    float r_hi_w  = saturate(mad(det_h,  2.0f, -1.0f)) * 0.5f;
    float rough_0 = saturate(mad(r_hi_w, det_p3.z, mad(det_p3.y, r_lo_w, spec_tx.y)));
    float alb_det = mad(mad(saturate(det_h), 2.0f, -1.0f), det_p3.x, 1.0f);

    // Overlay blend of mask_tx.z with detail height
    float ovl_lo = mad(2.0f * mask_tx.z, det_h, -mask_tx.z);
    float ovl_hi = mad(-2.0f * (1.0f - mask_tx.z), 1.0f - det_h, mad(-2.0f * mask_tx.z, det_h, 1.0f));
    float det_ao_delta = det_ao_k * ((mask_tx.z < 0.5f) ? ovl_lo : (ovl_hi + ovl_lo));

    // Smoothstep cavity & tint blend
    float cav_2 = saturate(cavity_inv * 2.0f);
    float cav_ss = mad(mat_152.y, (cav_2 * cav_2) * mad(cav_2, -2.0f, 3.0f) - cavity_inv, cavity_inv);
    float cav_t  = saturate((0.5f - cavity_a) * 2.0f);
    float tint_w = mat_152.y * ((cav_t * cav_t) * mad(cav_t, -2.0f, 3.0f));

    float3 vcol_mod = mad(cav_ss, inp.col1.xyz - 1.0f, 1.0f);
    float3 tint_col = lerp(vcol_mod, tint_lin, tint_w);
    float3 base_albedo = (albedo_tx * alb_det) * tint_col;

    // Stage 7: Wetness, grazing Fresnel roughness, and Schlick distance AO ramp
    float wet_bias_factor = 0.0f;
    float world_wet = nv_gbuf_sample_world_wetness(
        t0, cb_env, env_p504, wet_uv_scale, cam.view_pos.xy - cam_origin.xy, rain_occ, n_f16.z, wet_bias_factor);

    float inst_wet_dis  = cb_inst.Load<float>(0u);
    uint  inst_wet_word = cb_inst.Load<uint>(12u);
    float inst_wet_val  = float(inst_wet_word & 0xFFu) * kNvGbufInv255;
    bool  inst_dry_mode = (((inst_wet_word >> 11) & 1u) != 0u);

    float world_wet_en  = (inst_wet_dis <= 0.0f) ? world_wet : 0.0f;
    float forced_wet    = inst_dry_mode ? 0.0f : (inst_wet_val * wet_bias_factor);
    float eff_wet       = max(world_wet_en, forced_wet);
    float eff_dry_sc    = max(mat_16.y, inst_dry_mode ? inst_wet_val : 0.0f);
    float dry_atten     = saturate(mad(-10.0f, eff_wet, 1.0f));
    float wetness       = clamp(mad(-dry_atten, eff_dry_sc, eff_wet), -1.0f, 1.0f);

    // View direction & grazing Fresnel: (1 - dot(N, -V))^10
    float  v_rlen    = rsqrt(dot(cam.view_pos, cam.view_pos));
    float3 neg_vdir  = nv_gbuf_mul_zero_safe3(cam.view_pos, -v_rlen);
    float  ndotv_w   = mad(n_w.z, neg_vdir.z, mad(n_w.x, neg_vdir.x, nv_gbuf_mul_zero_safe(n_w.y, neg_vdir.y)));
    float  fr1       = saturate(1.0f - ndotv_w);
    float  fr2       = fr1 * fr1;
    float  fr4       = fr2 * fr2;
    float  fr10      = (fr4 * fr4) * fr2;
    float  rough_grz = mad(fr10, mad(mat_16.w + 1.0f, rough_0, -rough_0), rough_0);

    // Distance Schlick-gain AO/POM scale
    float4 dist_p    = cb_frame.Load<float4>(312u); // .x=min, .y=max, .z=k, .w=pivot
    float  dist_t    = saturate((inp.sv_pos.w - dist_p.x) * nv_gbuf_rcp_posinf(dist_p.y - dist_p.x));
    float  dist_w    = nv_gbuf_schlick_gain(dist_t, dist_p.z, dist_p.w);

#if NV_GBUF_SIMPLIFY_STD
    float2 dist_ao_nf = cb_frame.Load<float2>(304u); // .x=near(+304), .y=far(+308)
    float  dist_ao_n  = dist_ao_nf.x;
    float  dist_ao_f  = dist_ao_nf.y;
#else
    float  dist_ao_f  = cb_frame.Load<float>(308u);
    float  dist_ao_n  = cb_frame.Load<float>(304u);
#endif
#if !STD_ALPHA_CLIP
    uint  frame_idx  = cb_frame.Load<uint>(1520u);
#endif
    float dither_ign = nv_gbuf_ign(inp.sv_pos.xy, frame_idx, 19u);

    float det_ao_sc  = cb_mat.Load<float>(12u);
    float raw_ao     = mat_16.x + det_ao_sc * ((mask_tx.z - 0.4941176474f) + det_ao_delta);
    float ao_scaled  = mad(dist_ao_f - dist_ao_n, dist_w, dist_ao_n) * raw_ao;
    float ndotv_f16  = max(0.1736399978f, dot(n_f16, neg_vdir));
    float ao_norm    = nv_gbuf_mul_zero_safe(ao_scaled, rcp((2.879520893f * ndotv_f16) * dist_ao_f));
    float ao_signed  = asfloat((asuint(ao_norm) & 0x80000000u) | (asuint(sqrt(abs(ao_norm))) & 0x7FFFFFFFu));
    float ao_packed  = saturate(mad(ao_signed, 0.5f, 0.5f));

    // Stage 8: Quad subtype tagging + specular AA
    uint  mat_tag_id = (mask_tx.w > 0.5f) ? uint(mat_32.x) : 0u;
    float gbuf0_a, gbuf2_a;
#if STD_ALPHA_CLIP
    uint alpha_edge_flag = 0u;
    if (eff_alpha > 0.0f && eff_alpha < 1.0f)
    {
        if (cb_mat.Load<float>(128u) > 0.5f)
            alpha_edge_flag = 64u;
    }
    nv_gbuf_pack_subtype_tag_quad(subsurf_v, mat_tag_id, dither_ign, alpha_edge_flag, gbuf0_a, gbuf2_a);
#else
    nv_gbuf_pack_subtype_tag(subsurf_v, mat_tag_id, dither_ign, gbuf0_a, gbuf2_a);
#endif

    float spec_aa_str = cb_mat.Load<float>(132u);
    float final_rough = nv_gbuf_apply_specular_aa(n_w, rough_grz, spec_aa_str, cb_frame);

    // Stage 9: Pack 5-RTV GBuffer outputs
    float3 oct_nrm   = nv_gbuf_encode_oct12x12_unorm8x3(n_w);
    float  f0_scale  = saturate(mad(mat_32.y, kNvGbufDielectricF0, kNvGbufDielectricF0));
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
