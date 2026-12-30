// Clean-room HLSL implementation of PS_DeferredTextured_edc1bca3 (prop_batch_slod family)
// Covers:
//   - Unit 1 (SLOD_REGION_TINT_CPV=1): 0219632b701924ba098d004d16ac1639 (prop_batch_slod_regiontint_cpv)
//   - Unit 2 (SLOD_REGION_TINT_CPV=0): 275d45d2f68fc859d400dab9b3f44ef6 (prop_batch_slod)
//
// 5-RTV Deferred GBuffer material PS (SV_Target0..4):
//   1. Screen-space 64-frame temporal IGN LOD-crossfade stipple discard.
//   2. Camera view-ray & camera-relative world position reconstruction.
//   3. Rain-blocker heightmap/depth occlusion (s0 cmp / s1 linear).
//   4. World wetness lookup, upward-normal slope mask, Fresnel grazing roughness,
//      and Toksvig/Kaplanyan coarse-derivative specular AA.
//   5. 12+12-bit octahedral normal, dual-sqrt F0, IGN-dithered AO/wetness,
//      material IDs, and screen-space motion vector output.
//
// Simplification note:
//   Oracle DXIL retains a dead quad-sum(0) + WaveReadLaneFirst(0) + IsHelperLane()
//   branch and re-creates ByteAddressBuffer heap handles 19 times per pixel.
//   Clean-room HLSL hoists CBV handles once and folds the provably constant-zero
//   quad-sum branch (mat_flag=0.0, gbuf2.a=0.5), eliminating all wave/quad overhead
//   for zero-emissive SLOD geometry with zero semantic change.

#include "nv_gbuf_common.hlsli"

#ifndef SLOD_REGION_TINT_CPV
#define SLOD_REGION_TINT_CPV 1
#endif

SamplerComparisonState g_samp_rain_cmp : register(s0, space0);
SamplerState           g_samp_rain_lin : register(s1, space0);

struct PSInput
{
    float4 sv_pos : SV_Position;
#if SLOD_REGION_TINT_CPV
    float4 col0   : COLOR0;
    float3 nrm_w  : TEXCOORD1;
    float3 pos_w  : TEXCOORD3;
    float4 col2   : COLOR2;
    float4 prev_p : TEXCOORD10;
    nointerpolation float4 inst_p : TEXCOORD17;
#else
    float4 col1   : COLOR1;
    float3 nrm_w  : TEXCOORD1;
    float3 pos_w  : TEXCOORD3;
    float4 prev_p : TEXCOORD10;
    nointerpolation float4 inst_p : TEXCOORD17;
#endif
};

struct PSOutput
{
    float4 gbuf0 : SV_Target0; // diffuse albedo RGB + material subtype tag
    float4 gbuf1 : SV_Target1; // smoothness + 12+12-bit octahedral normal (3x UNORM8)
    float4 gbuf2 : SV_Target2; // dual-sqrt F0/specular RGB + auxiliary mask (0.5)
    float4 gbuf3 : SV_Target3; // dithered AO + dithered wetness + material IDs (u8x2)
    float2 gbuf4 : SV_Target4; // screen-space motion vector XY
};

PSOutput PS_DeferredTextured_PropBatchSlod(PSInput inp)
{
    const uint t0 = g_rage_table_base_bytes.x;
    const uint t1 = g_rage_table_base_bytes.y;
    const uint t2 = g_rage_table_base_bytes.z;

    // Hoisted ByteAddressBuffer handles (eliminates repeated heap descriptor creation)
    ByteAddressBuffer cb_frame = rage_raw_srv(t0, 55u);  // +1760
    ByteAddressBuffer cb_env   = rage_raw_srv(t0, 50u);  // +1600
    ByteAddressBuffer cb_fade  = rage_raw_srv(t1, 0u);   // +0
    ByteAddressBuffer cb_inst  = rage_raw_srv(t1, 2u);   // +64
    ByteAddressBuffer cb_cam   = rage_raw_srv(t1, 5u);   // +160
    ByteAddressBuffer cb_world = rage_raw_srv(t1, 9u);   // +288
    ByteAddressBuffer cb_mat   = rage_raw_srv(t2, 0u);   // +0

    // Stage 1: Temporal IGN crossfade stipple discard
    uint  frame_idx   = cb_frame.Load<uint>(1520u);
    uint  fade_invert = cb_fade.Load<uint>(32u);
    float fade_thresh = (fade_invert != 0u) ? (1.0f - inp.inst_p.x) : inp.inst_p.x;
    float stipple_ign = nv_gbuf_ign(inp.sv_pos.xy, frame_idx, 9u);
    if (stipple_ign > fade_thresh)
    {
        discard;
    }

    // Stage 2: View ray & camera-relative world position
    NvGbufCamFrame cam = nv_gbuf_reconstruct_view(cb_cam, inp.sv_pos);
    float3 cam_origin  = cb_world.Load<float3>(192u);
    float3 rel_world   = inp.pos_w - cam_origin;

    // Env flags, wetness UV scale, and shared packed wetness/rain params (merged vector loads)
    uint2 env_532      = cb_env.Load<uint2>(532u);
    uint  env_flags    = env_532.x;
    float wet_uv_scale = asfloat(env_532.y);
    uint  env_p504     = cb_env.Load<uint>(504u);

    // Stage 3: Rain-blocker heightmap / depth occlusion
    float rain_occ = nv_gbuf_eval_rain_occlusion(
        t0, cb_env, env_flags, env_p504, rel_world, g_samp_rain_cmp, g_samp_rain_lin);

    // Stage 4: FP16-rounded normal double-normalization (matches Xbox half-precision GBuffer normal)
    float3 n_f16  = nv_gbuf_round_f16_3(inp.nrm_w);
    float3 n_pass = n_f16 * rsqrt(dot(n_f16, n_f16));
    float3 n_w    = nv_gbuf_normalize_zero_safe(n_pass);

    // Material metallic / roughness selection (single contiguous float3 CBV vector load)
#if SLOD_REGION_TINT_CPV
    float3 mat_pbr      = cb_mat.Load<float3>(44u); // .x=use_inst, .y=metallic, .z=roughness
    float  metallic     = (mat_pbr.x != 0.0f) ? inp.inst_p.z : mat_pbr.y;
    float  roughness    = (mat_pbr.x != 0.0f) ? inp.inst_p.w : mat_pbr.z;
    float2 mat_wet_grz  = cb_mat.Load<float2>(60u);
    float3 base_albedo  = lerp(inp.col2.xyz, inp.col0.xyz, inp.col0.w);
#else
    float3 mat_pbr      = cb_mat.Load<float3>(36u); // .x=use_inst, .y=metallic, .z=roughness
    float  metallic     = (mat_pbr.x != 0.0f) ? inp.inst_p.z : mat_pbr.y;
    float  roughness    = (mat_pbr.x != 0.0f) ? inp.inst_p.w : mat_pbr.z;
    float2 mat_wet_grz  = cb_mat.Load<float2>(52u);
    float3 base_albedo  = inp.col1.xyz;
#endif

    // Grazing Fresnel roughness inflation: (1 - saturate(-dot(N, V)))^10
    float3 view_dir   = nv_gbuf_normalize_zero_safe(cam.view_pos);
    float  neg_ndotv  = -(nv_gbuf_mul_zero_safe(n_w.x, view_dir.x)
                        + nv_gbuf_mul_zero_safe(n_w.y, view_dir.y)
                        + nv_gbuf_mul_zero_safe(n_w.z, view_dir.z));
    float  fresnel_1m = saturate(1.0f - neg_ndotv);
    float  fresnel_2  = fresnel_1m * fresnel_1m;
    float  fresnel_4  = fresnel_2 * fresnel_2;
    float  fresnel_10 = (fresnel_4 * fresnel_4) * fresnel_2;
    float  rough_graz = mad(fresnel_10, mad(mat_wet_grz.y + 1.0f, roughness, -roughness), roughness);

    // World wetness & dry-roughness modulation
    float wet_bias_unused = 0.0f;
    float world_wet = nv_gbuf_sample_world_wetness(
        t0, cb_env, env_p504, wet_uv_scale, cam.view_pos.xy - cam_origin.xy, rain_occ, n_f16.z, wet_bias_unused);
    float inst_wet_disable = cb_inst.Load<float>(0u);
    float eff_wet   = (inst_wet_disable <= 0.0f) ? world_wet : 0.0f;
    float dry_atten = saturate(mad(-10.0f, eff_wet, 1.0f));
    float wetness   = clamp(mad(-dry_atten, mat_wet_grz.x, eff_wet), -1.0f, 1.0f);

    // Specular AA via coarse normal derivatives
    float spec_aa_str = cb_mat.Load<float>(136u);
    float final_rough = nv_gbuf_apply_specular_aa(n_w, rough_graz, spec_aa_str, cb_frame);

    // Stage 5: Pack 5-RTV GBuffer outputs
    float3 oct_nrm   = nv_gbuf_encode_oct12x12_unorm8x3(n_w);
    float3 f0_enc    = nv_gbuf_encode_f0_dual_sqrt(base_albedo, metallic, kNvGbufDielectricF0, cb_frame);
    float2 motion_xy = nv_gbuf_compute_motion_vector(inp.prev_p, inp.sv_pos.xy, cam.jitter_half);

    uint  mat_ids    = cb_inst.Load<uint>(20u);
    float mat_id0    = float(mat_ids & 0xFFu) * kNvGbufInv255;
    float mat_id1    = float((mat_ids >> 8) & 0xFFu) * kNvGbufInv255;

    float dither_ign = nv_gbuf_ign(inp.sv_pos.xy, frame_idx, 19u);
    float dither_off = mad(dither_ign, kNvGbufTwoOver255, kNvGbufNegInv255);

    float one_m_met  = saturate(1.0f - metallic);

    PSOutput out_g;
    out_g.gbuf0 = float4(base_albedo * one_m_met, 0.0f);
    out_g.gbuf1 = float4(1.0f - final_rough, oct_nrm);
    out_g.gbuf2 = float4(f0_enc, 0.5f);
    out_g.gbuf3 = float4(saturate(0.5f + dither_off), saturate(wetness + dither_off), mat_id0, mat_id1);
    out_g.gbuf4 = motion_xy;
    return out_g;
}
