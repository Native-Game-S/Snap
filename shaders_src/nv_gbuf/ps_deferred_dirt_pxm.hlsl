// Clean-room HLSL implementation of standard_dirt_pxm_ground & standard_dirt_pxm:PS_DeferredTextured_5defd7c1
// Round 2 Group 2 (PXM Family, parameterized via PXM_GROUND):
//   - R2-U3 (DT_11, PXM_GROUND=1): 75833c1659e797f90a645beb1658ff15 (standard_dirt_pxm_ground)
//       4060 Ti 0.1.3b 09_s02 #12 overall GFX PSO = 0.284 ms/f (7.4 draws/f); RX_08b_mov = 0.348 ms/f (114.2 draws/f).
//   - R2-U4 (DT_31, PXM_GROUND=0): 95ce9f47e05e9a75a059b11df530fbb1 (standard_dirt_pxm)
//       Sibling sharing identical VS (8e877c030d736a38ef33faee3b4f7e8b), PXM raymarch, detail array, and dirt/palette pipeline;
//       replaces ground puddle wetness with rain-blocker (s0/s1) + standard world wetness.
//
// 5-RTV Deferred GBuffer PXM Dirt Material PS (SV_Target0..4, 0 discards):
//   1. Root-uniform 6-slot bindless material texture table fetch (t0[86] + ud[23]):
//      albedo (+0), mask (+4), dirt (+12), detail Texture2DArray (+16), spec (+20), normal (+24).
//   2. 15-step Parallax Occlusion Mapping (PXM) raymarch against mask.b with temporal IGN step jitter
//      and exact secant intersection -> shifts both base UV0 and dirt UV1, and modulates dirt mask
//      via signed-threshold smoothstep.
//   3. Detail Texture2DArray (optional UV rotation + stochastic 2-tap anti-tiling SampleGrad),
//      whiteout normal blend, sRGB-to-linear cavity/vertex-color tint, grazing Fresnel roughness,
//      3-stop Rec.709 luminance palette dirt recoloring (t0[35] -> t0[51]), and optional overlay blend.
//   4. Ground/road puddle wetness (PXM_GROUND=1, road ID 4785 curb-edge mask, t0[131]/t0[133]/t0[98])
//      OR rain-blocker (s0/s1) + world wetness (PXM_GROUND=0), Schlick distance AO ramp, helper-lane-aware
//      2x2 quad subtype tag packing, coarse-derivative specular AA, 12+12-bit oct normal, dual-sqrt F0, motion XY.
//
// Simplification (NV_GBUF_R2_SIMPLIFY_DPXM=1, independently revertible):
//   - Replaces Oracle's 15-step unrolled PXM chain + 30 per-step CreateHandleFromHeap ops with a single
//     hoisted-handle [loop] raymarch (collapsing ir_ops, heapH, and static tex_ops dramatically).
//   - Merges 6 scalar bindless descriptor loads into uint4 + uint3 (-4 rawLd), hoists all CBV/sampler handles,
//     eliminates 6 WaveReadLaneFirst ops on draw-uniform slots, and replaces 21 software quadReadLaneAt ops
//     (PXM UV grads + detail UV grads + spec AA) with hardware DerivCoarseX/Y.

#include "nv_gbuf_r2_common.hlsli"

#ifndef PXM_GROUND
#define PXM_GROUND 1
#endif

#ifndef NV_GBUF_R2_SIMPLIFY_DPXM
#define NV_GBUF_R2_SIMPLIFY_DPXM 1
#endif

#if !PXM_GROUND
SamplerComparisonState g_samp_cmp : register(s0);
SamplerState           g_samp_lin : register(s1);
#endif

// Tightly packed ISG1 matching Oracle & real VS (8e877c030d736a38ef33faee3b4f7e8b):
//   r0: SV_Position.xyw     r1: COLOR0 (.yw for ground / .w for non-ground)
//   r2: COLOR1.xyz          r3: TEXCOORD0.xyzw
//   r4: TEXCOORD1.xyz       (declared float4, reads .xyz only [rw_mask=0x7] so DXC -pack-prefix-stable
//                            packs TEXCOORD9 at r6.w; flagged for WARP/Debug Layer CreatePipelineState check)
//   r5: TEXCOORD4.xyzw      r6: TEXCOORD3.xyz + TEXCOORD9.w
//   r7: TEXCOORD7.xy        r8: TEXCOORD10.xyw
struct PSInput
{
    float4 sv_pos : SV_Position;
    float4 col0   : COLOR0;
    float4 col1   : COLOR1;
    float4 uv01   : TEXCOORD0;
    linear centroid float3 nrm_w : TEXCOORD1; // linear centroid keeps r4 mask=0x7 & TEXCOORD9 at r6.w (0-ULP identical on non-MSAA)
    float4 tan_w  : TEXCOORD4;
    float3 pos_w  : TEXCOORD3;
    float  det_sc : TEXCOORD9;
    float2 pxm_p  : TEXCOORD7;
    float4 prev_p : TEXCOORD10;
};

struct PSOutput
{
    float4 gbuf0 : SV_Target0; // diffuse albedo RGB + subtype tag byte (0, 5, 26, or 27)/255
    float4 gbuf1 : SV_Target1; // smoothness + 12+12-bit octahedral normal (3x UNORM8)
    float4 gbuf2 : SV_Target2; // dual-sqrt F0/specular RGB + subsurface / tag payload
    float4 gbuf3 : SV_Target3; // dithered distance-scaled AO + wetness + material IDs (u8x2)
    float2 gbuf4 : SV_Target4; // screen-space motion vector XY
};

PSOutput PS_DeferredTextured_DirtPxm(PSInput inp)
{
    const uint t0 = g_rage_table_base_bytes.x;
    const uint t1 = g_rage_table_base_bytes.y;
    const uint t2 = g_rage_table_base_bytes.z;
    const uint mat_desc_off = g_rage_inline_4.w; // ud[23]

    // Hoisted CBV handles
    ByteAddressBuffer cb_wear     = rage_raw_srv(t0, 14u); // +448
    ByteAddressBuffer cb_pal_idx  = rage_raw_srv(t0, 35u); // +1120
    ByteAddressBuffer cb_env      = rage_raw_srv(t0, 50u); // +1600
    ByteAddressBuffer cb_pal_col  = rage_raw_srv(t0, 51u); // +1632
    ByteAddressBuffer cb_frame    = rage_raw_srv(t0, 55u); // +1760
    ByteAddressBuffer cb_mat_desc = rage_raw_srv(t0, 86u); // +2752
    ByteAddressBuffer cb_obj_meta = rage_raw_srv(t0, 89u); // +2848
    ByteAddressBuffer cb_inst     = rage_raw_srv(t1, 1u);  // +32
    ByteAddressBuffer cb_cam      = rage_raw_srv(t1, 3u);  // +96
    RageCBV cb_world    = rage_cbv(t1, 5u);  // +160
    RageCBV cb_mat      = rage_cbv(t2, 0u);  // +0

    // Stage 1: Reconstruct camera ray & TBN basis (FP16-rounded geometric N & T)
    NvGbufCamFrame cam = nv_gbuf_reconstruct_view(cb_cam, inp.sv_pos);

    float3 n_f16  = nv_gbuf_round_f16_3(inp.nrm_w.xyz);
    float3 t_f16  = nv_gbuf_round_f16_3(inp.tan_w.xyz);
    float  t_sign = f16tof32(f32tof16(inp.tan_w.w));
    float3 b_raw  = cross(n_f16, t_f16) * t_sign;

    float3 n_unit  = n_f16 * rsqrt(dot(n_f16, n_f16));
    float3 n_unit2 = nv_gbuf_normalize_zero_safe(n_unit);
    float3 t_unit  = t_f16 * rsqrt(dot(t_f16, t_f16));
    float3 b_unit  = nv_gbuf_normalize_zero_safe(b_raw);

    // Fetch 6 bindless material texture slots (t0[86] + ud[23])
#if NV_GBUF_R2_SIMPLIFY_DPXM
    uint4 d0 = cb_mat_desc.Load<uint4>(mat_desc_off);        // +0,+4,+8(unused),+12
    uint3 d1 = cb_mat_desc.Load<uint3>(mat_desc_off + 16u);  // +16,+20,+24
    uint albedo_s     = d0.x;
    uint mask_s       = d0.y;
    uint dirt_s       = d0.w;
    uint detail_arr_s = d1.x;
    uint spec_s       = d1.y;
    uint normal_s     = d1.z;
#else
    uint albedo_s     = cb_mat_desc.Load<uint>(mat_desc_off + 0u);
    uint mask_s       = cb_mat_desc.Load<uint>(mat_desc_off + 4u);
    uint dirt_s       = cb_mat_desc.Load<uint>(mat_desc_off + 12u);
    uint detail_arr_s = cb_mat_desc.Load<uint>(mat_desc_off + 16u);
    uint spec_s       = cb_mat_desc.Load<uint>(mat_desc_off + 20u);
    uint normal_s     = cb_mat_desc.Load<uint>(mat_desc_off + 24u);
#endif

    // Instance metadata -> wear/dirt table & palette slot
    uint  mat_ids  = cb_inst.Load<uint>(20u);
    uint2 obj_meta = cb_obj_meta.Load<uint2>(mat_ids * 48u + 12u);
    uint  wear_off = (obj_meta.x >> 16) << 5;
    uint  pal_slot = obj_meta.y & 0xFFFFu;

    uint frame_idx = cb_frame.Load<uint>(1520u);

#if !PXM_GROUND
    float3 world_origin = cb_world.Load<float3>(192u);
    uint2  env_532      = cb_env.Load<uint2>(532u); // .x=flags, .y=wet_uv_scale
    uint   env_p504     = cb_env.Load<uint>(504u);
    float  rain_occ     = nv_gbuf_eval_rain_occlusion(
        t0, cb_env, env_532.x, env_p504, inp.pos_w - world_origin, g_samp_cmp, g_samp_lin);
#endif

    // Material CB loads
    float3 mat_32  = cb_mat.Load<float3>(32u);  // .x=dirt_mode, .y=dirt_uv_sx, .z=dirt_uv_sy
    float4 mat_48  = cb_mat.Load<float4>(48u);  // .x=dirt_uv_ox, .y=dirt_uv_oy, .z=dirt_r_add, .w=dirt_ss_atten
    float4 mat_64  = cb_mat.Load<float4>(64u);  // .x=dirt_met_sub, .y=dirt_ovl_en, .z=dirt_alb_str, .w=dirt_pxm_thresh
    float3 mat_112 = cb_mat.Load<float3>(112u); // .x=tag_id, .y=f0_scale_p, .z=subsurf_bias
    float3 mat_188 = cb_mat.Load<float3>(188u); // .x=bump_sc, .y=pxm_scale, .z=pxm_bias
    float2 mat_240 = cb_mat.Load<float2>(240u); // .x=subsurf_thresh, .y=tint_blend

    // Stage 2: PXM parallax ray setup & 15-step raymarch against mask_tex.b
    float  pos_len2 = dot(inp.pos_w, inp.pos_w);
    float  pos_dist = sqrt(pos_len2);
    float  rpos     = rsqrt(pos_len2);
    float3 neg_v_p  = nv_gbuf_mul_zero_safe3(-inp.pos_w, rpos);

    float  fade_d    = saturate((pos_dist - 3.0f) * 0.05555555597f);
    float  abs_ndotv = abs(mad(n_unit2.z, neg_v_p.z, mad(n_unit2.x, neg_v_p.x, nv_gbuf_mul_zero_safe(n_unit2.y, neg_v_p.y))));
    int    steps_i   = int(mad(saturate(mad(0.200000003f, abs_ndotv, 0.8000000119f * fade_d)), -14.0f, 15.0f));
    float  steps_fl  = float(steps_i);
    float  pxm_att   = (((1.0f - fade_d) * (1.0f - saturate(inp.pxm_p.x))) * saturate(steps_fl))
                     * saturate(4.0f * (1.0f - abs_ndotv));

    float3 v_ts_raw = float3(
        mad(t_unit.z, neg_v_p.z, mad(t_unit.x, neg_v_p.x, nv_gbuf_mul_zero_safe(t_unit.y, neg_v_p.y))),
        mad(b_unit.z, neg_v_p.z, mad(b_unit.x, neg_v_p.x, nv_gbuf_mul_zero_safe(b_unit.y, neg_v_p.y))),
        mad(n_unit.z, neg_v_p.z, mad(n_unit.x, neg_v_p.x, nv_gbuf_mul_zero_safe(n_unit.y, neg_v_p.y))));
    float3 v_ts   = nv_gbuf_normalize_zero_safe(v_ts_raw);
    float  min_vz = clamp(1.0f - inp.pxm_p.y, 0.1000000015f, 1.0f);
    float  inv_vz = rcp(max(min_vz, v_ts.z));

    float2 step_uv_total = float2(
        ((-v_ts.x * inv_vz) * mat_188.y) * pxm_att,
        ((-v_ts.y * inv_vz) * mat_188.y) * pxm_att);
    float2 bias_uv_off = float2(
        nv_gbuf_mul_zero_safe(v_ts.x, inv_vz) * (mat_188.z * pxm_att),
        nv_gbuf_mul_zero_safe(v_ts.y, inv_vz) * (mat_188.z * pxm_att));

    float2 uv0_ddx = ddx_coarse(inp.uv01.xy);
    float2 uv0_ddy = ddy_coarse(inp.uv01.xy);

    SamplerState      smp_67   = nv_gbuf_heap_sampler(67u);
    SamplerState      smp_75   = nv_gbuf_heap_sampler(75u);
    SamplerState      smp_82   = nv_gbuf_heap_sampler(82u);
    Texture2D<float4> mask_tex = nv_gbuf_bindless_tex2d(mask_s);

    float pxm_hit_h = 0.0f;
    if (steps_i != 0)
    {
        float  jit_fade = saturate(mad(-0.05555555224f, pos_dist, 1.0f));
        float  jit_ign  = nv_gbuf_ign(inp.sv_pos.xy, frame_idx, 3u);
        float  env_964  = cb_env.Load<float>(964u);
        float  steps_f  = mad(env_964 * jit_ign, jit_fade, steps_fl);
        float2 start_uv = inp.uv01.xy + bias_uv_off;

#if NV_GBUF_R2_SIMPLIFY_DPXM
        pxm_hit_h = nv_gbuf_r2_pxm_raymarch_loop(mask_tex, smp_67, start_uv, step_uv_total, uv0_ddx, uv0_ddy, steps_f);
#else
        pxm_hit_h = nv_gbuf_r2_pxm_raymarch_unroll(mask_tex, smp_67, start_uv, step_uv_total, uv0_ddx, uv0_ddy, steps_f);
#endif
    }

    float2 pxm_uv_off = mad(1.0f - pxm_hit_h, step_uv_total, bias_uv_off);
    float2 uv0_pxm    = inp.uv01.xy + pxm_uv_off;
    float2 dirt_uv0   = float2(
        mad(mat_32.y, inp.uv01.z, mat_48.x),
        mad(-mat_32.z, 1.0f - inp.uv01.w, 1.0f) + mat_48.y);
    float2 dirt_uv    = dirt_uv0 + pxm_uv_off;

    // PXM height smoothstep modulation for dirt mask
    float dirt_h_mod = nv_gbuf_r2_pxm_dirt_height_mod(pxm_hit_h, mat_64.w);

    // Stage 3: Base material & detail Texture2DArray sampling
    float4 mask_tx  = mask_tex.Sample(smp_67, uv0_pxm);
    float4 dirt_tx  = nv_gbuf_bindless_tex2d(dirt_s).Sample(smp_75, dirt_uv);
    float2 spec_tx  = nv_gbuf_bindless_tex2d(spec_s).Sample(smp_67, uv0_pxm).xy;
    float3 alb_tx   = nv_gbuf_bindless_tex2d(albedo_s).Sample(smp_82, uv0_pxm).xyz;

    float3 det_p1   = cb_mat.Load<float3>(276u); // .x=bump_w, .y=tile_u, .z=tile_v
    float4 det_p2   = cb_mat.Load<float4>(288u); // .x=mask_ovr, .y=slice_ovr, .z=stoch_en, .w=rot_deg
    float3 det_p3   = cb_mat.Load<float3>(304u); // .x=alb_sc, .y=rough_lo, .z=rough_hi

    float  inv_mw    = 1.0f - mask_tx.w;
    float  cav_a     = mad(-mat_240.x, inv_mw, 1.0f);
    float  subsurf0  = saturate(saturate(inv_mw - mat_240.x) + mat_112.z);

    float2 det_uv_base = nv_gbuf_r2_rot_uv(uv0_pxm, det_p2.w);
    float2 det_n       = float2(0.0f, 0.0f);
    float  det_h       = 0.5f;
    if (!(det_p1.y == 24.0f && det_p1.z == 24.0f))
    {
        float  det_w   = (det_p2.x < 0.0f) ? mask_tx.x : det_p2.x;
        float  slice_f = (det_p2.y >= 0.0f) ? det_p2.y : nv_gbuf_r2_unpack_detail_slice(cb_mat, 336u, mask_tx.y);
        float2 det_uv  = float2(det_p1.y * inp.det_sc, det_p1.z * inp.det_sc) * det_uv_base;
        float3 det_rgb = nv_gbuf_sample_detail_array(t0, detail_arr_s, det_uv, round(trunc(slice_f)), (det_p2.z != 0.0f));
        det_n = mad(det_rgb.xy, 2.0f, -1.0f) * (det_p1.x * det_w);
        det_h = mad(det_rgb.z - 0.5f, det_w, 0.5f);
    }

    // Normal reconstruction & detail AO / roughness modulation
    float2 nrm_tx   = nv_gbuf_bindless_tex2d(normal_s).Sample(smp_75, uv0_pxm).xy;
    float2 base_n   = mad(nrm_tx, 2.0f, -1.0f);
    float  wn2      = 2.0f - dot(base_n, det_n);
    float2 comb_n   = mad(nrm_tx - 0.5f, wn2, det_n);
    float  comb_z   = sqrt(max(9.999999747e-05f, 1.0f - dot(comb_n, comb_n)));
    float2 scaled_n = (mat_188.x != 1.0f) ? (mat_188.x * comb_n) : comb_n;

    float3 n_w_raw = mad(n_unit, comb_z, mad(t_unit, scaled_n.x, b_unit * scaled_n.y));
    float3 n_w     = nv_gbuf_normalize_zero_safe(n_w_raw);

    float  det_ao_k  = cb_mat.Load<float4>(320u).w;
    float  mask_ao   = mad(det_ao_k, nv_gbuf_r2_overlay_delta(mask_tx.z, det_h), mask_tx.z);

    float  det_alb_g = mad(mad(saturate(det_h), 2.0f, -1.0f), det_p3.x, 1.0f);
    float  r_lo_w    = saturate(mad(det_h, -2.0f, 1.0f));
    float  r_hi_w    = saturate(mad(det_h,  2.0f, -1.0f)) * 0.5f;
    float  rough0    = saturate(mad(r_hi_w, det_p3.z, mad(det_p3.y, r_lo_w, spec_tx.y)));

    // Cavity/sRGB tint + vertex color tint
    float  tint_t1  = saturate(2.0f * cav_a);
    float  s1       = (tint_t1 * tint_t1) * mad(-2.0f, tint_t1, 3.0f);
    float  vcol_w   = mad(mat_240.y, s1 - cav_a, cav_a);
    float  tint_t2  = saturate(2.0f * (0.5f - mat_240.x * inv_mw));
    float  tint_w   = mat_240.y * ((tint_t2 * tint_t2) * mad(-2.0f, tint_t2, 3.0f));
    float3 tint_lin = nv_gbuf_srgb_to_linear(cb_mat.Load<float3>(256u));
    float3 vcol_mod = mad(vcol_w, inp.col1.xyz - 1.0f, 1.0f);
    float3 albedo   = (alb_tx * det_alb_g) * lerp(vcol_mod, tint_lin, tint_w);

    // Grazing Fresnel roughness (uses camera-reconstructed view ray)
    float3 neg_v_cam = nv_gbuf_normalize_zero_safe(-cam.view_pos);
    float  graz_b    = cb_mat.Load<float>(108u);
    float  rough1    = nv_gbuf_r2_grazing_rough(rough0, graz_b, n_w, neg_v_cam);

    // Stage 4: Dirt / grunge overlay + optional 3-stop Rec.709 palette recoloring
    float4 mat_80   = cb_mat.Load<float4>(80u); // .x=pal_en, .yzw=stops
    float3 dirt_rgb = dirt_tx.xyz;
    if (mat_80.x != 0.0f)
    {
        dirt_rgb = nv_gbuf_r2_eval_palette_3stop(cb_pal_idx, cb_pal_col, pal_slot, dirt_rgb, mat_80.yzw);
    }

    uint  wear_word = cb_wear.Load<uint>(wear_off);
    float dirt_wear = float((wear_word >> 16) & 0xFFu) * kNvGbufInv255;
    float dirt_str  = (dirt_wear < 1.0f) ? dirt_wear : cb_mat.Load<float>(24u);
    float dirt_con  = cb_mat.Load<float>(28u);
    float dirt_a    = nv_gbuf_r2_compute_dirt_alpha(dirt_tx.w * dirt_h_mod, inp.col0.w, dirt_str, mat_32.x, dirt_con);

    float alb_w = mat_64.z * dirt_a;
    if (mat_64.y != 0.0f)
    {
        dirt_rgb = nv_gbuf_r2_apply_dirt_overlay(albedo, dirt_rgb, alb_w);
    }

    albedo         = lerp(albedo, dirt_rgb, alb_w);
    float rough2   = saturate(mad(mat_48.z, dirt_a, rough1));
    float metallic = saturate(mad(-mat_64.x, dirt_a, spec_tx.x));
    float subsurf  = subsurf0 * mad(-mat_48.w, dirt_a, 1.0f);
    float mask_w_e = mask_tx.w * (1.0f - dirt_a);

    // Stage 5: Ground puddle wetness (DT_11) OR rain-blocker world wetness (DT_31)
#if PXM_GROUND
    float2 world_orig_xy  = cb_world.Load<float2>(192u);
    uint   mat_puddle_id  = cb_mat.Load<uint>(204u);
    float4 mat_224        = cb_mat.Load<float4>(224u); // .x=puddle_vtx_scale, .w=puddle_noise_sc
    float  wetness        = nv_gbuf_r2_eval_ground_puddle_wetness(
        t0, cb_env, cb_inst, inp.pos_w.xy - world_orig_xy, n_f16.z, n_w.z, mask_ao,
        mat_puddle_id, mat_224.w, mat_224.x, inp.col0.y);
#else
    float  inst_wet_dis   = cb_inst.Load<float>(0u);
    uint   inst_wet_pk    = cb_inst.Load<uint>(12u);
    float  env_dry_base   = cb_env.Load<float>(352u);
    float  wet_uv_scale   = asfloat(env_532.y);
    float  wet_bias       = 0.0f;
    float  world_wet_raw  = nv_gbuf_sample_world_wetness(
        t0, cb_env, env_p504, wet_uv_scale, cam.view_pos.xy - world_origin.xy, rain_occ, n_f16.z, wet_bias);
    float  world_wet      = (inst_wet_dis <= 0.0f) ? world_wet_raw : 0.0f;

    float  inst_wet_v     = float(inst_wet_pk & 0xFFu) * kNvGbufInv255;
    bool   dry_mode       = (((inst_wet_pk >> 11) & 1u) == 1u);
    float  wet_ovr        = dry_mode ? 0.0f : (inst_wet_v * wet_bias);
    float  dry_ovr        = dry_mode ? inst_wet_v : 0.0f;
    float  eff_wet        = max(world_wet, wet_ovr);
    float  dry_sc         = max(env_dry_base, dry_ovr);
    float  dry_atten      = saturate(mad(-10.0f, eff_wet, 1.0f));
    float  wetness        = clamp(mad(-dry_atten, dry_sc, eff_wet), -1.0f, 1.0f);
#endif

    // Stage 6: Schlick distance AO ramp, helper-lane-aware 2x2 quad subtype tag, specular AA
    float2 mat_12  = cb_mat.Load<float2>(12u);  // .x=det_ao_sc, .y=ao_base
    float4 dist_01 = cb_frame.Load<float4>(304u); // .x=near, .y=far, .z=min, .w=max
    float2 dist_kp = cb_frame.Load<float2>(320u); // .x=k, .y=pivot
    float  dist_t  = saturate((inp.sv_pos.w - dist_01.z) * nv_gbuf_rcp_posinf(dist_01.w - dist_01.z));
    float  dist_w  = nv_gbuf_schlick_gain(dist_t, dist_kp.x, dist_kp.y);
    float  ao_scl  = mad(dist_01.y - dist_01.x, dist_w, dist_01.x)
                   * (mat_12.y + mat_12.x * (mask_ao - 0.4941176474f));

    float dither_ign = nv_gbuf_ign(inp.sv_pos.xy, frame_idx, 19u);

    uint  tag_id_eff = (mask_w_e > 0.5f) ? uint(mat_112.x) : 0u;
    float gbuf0_a, gbuf2_a;
    nv_gbuf_pack_subtype_tag(subsurf, tag_id_eff, dither_ign, gbuf0_a, gbuf2_a);

    float spec_aa_str = cb_mat.Load<float>(220u);
    float final_rough = nv_gbuf_apply_specular_aa(n_w, rough2, spec_aa_str, cb_frame);

    // Stage 7: Pack 5-RTV GBuffer outputs
    float ndotv_g   = mad(n_f16.z, neg_v_cam.z, mad(n_f16.x, neg_v_cam.x, n_f16.y * neg_v_cam.y));
    float ao_norm   = nv_gbuf_mul_zero_safe(ao_scl, rcp((2.879520893f * max(0.1736399978f, ndotv_g)) * dist_01.y));
    float ao_signed = asfloat((asuint(ao_norm) & 0x80000000u) | (asuint(sqrt(abs(ao_norm))) & 0x7FFFFFFFu));
    float ao_packed = saturate(mad(ao_signed, 0.5f, 0.5f));

    float3 oct_nrm   = nv_gbuf_encode_oct12x12_unorm8x3(n_w);
    float  f0_scale  = saturate(mad(mat_112.y, kNvGbufDielectricF0, kNvGbufDielectricF0));
    float3 f0_enc    = nv_gbuf_encode_f0_dual_sqrt(albedo, metallic, f0_scale, cb_frame);
    float2 motion_xy = nv_gbuf_compute_motion_vector(inp.prev_p, inp.sv_pos.xy, cam.jitter_half);

    float mat_id0    = float(mat_ids & 0xFFu) * kNvGbufInv255;
    float mat_id1    = float((mat_ids >> 8) & 0xFFu) * kNvGbufInv255;
    float dither_off = mad(dither_ign, kNvGbufTwoOver255, kNvGbufNegInv255);
    float one_m_met  = saturate(1.0f - metallic);

    PSOutput out_g;
    out_g.gbuf0 = float4(albedo * one_m_met, gbuf0_a);
    out_g.gbuf1 = float4(1.0f - final_rough, oct_nrm);
    out_g.gbuf2 = float4(f0_enc, gbuf2_a);
    out_g.gbuf3 = float4(saturate(ao_packed + dither_off), saturate(wetness + dither_off), mat_id0, mat_id1);
    out_g.gbuf4 = motion_xy;
    return out_g;
}
