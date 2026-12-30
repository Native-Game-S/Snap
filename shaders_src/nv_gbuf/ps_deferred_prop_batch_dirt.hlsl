// Clean-room HLSL implementation of prop_batch_dirt:PS_DeferredTextured_942fcba4
// Round 2 Group 1 (DT_17): 30bc832803f9ca7f926456cb65c02fa7
//   - Historical NV_S06=0.218ms (non-driving ranking reference), shares dirt/palette/wear
//     and COLOR2 tinting with prop_2lyr_procedural_batch (DT_15) via nv_gbuf_r2_common.hlsli.
//
// 5-RTV Deferred GBuffer PBR + Dynamic Dirt + Prop Batch Stipple PS (SV_Target0..4):
//   1. Early screen-space 64-frame temporal IGN crossfade stipple discard (TEXCOORD17.x).
//   2. Root-uniform 6-slot bindless material texture table fetch (t0[86] + ud[23]):
//      albedo(+0), mask(+4), dirt(+12), detail_arr(+16), spec(+20), normal(+24).
//   3. FP16-rounded TBN basis reconstruction + rain-blocker occlusion (s0 cmp / s1 linear).
//   4. Optional UV rotation + detail Texture2DArray (1-tap or stochastic 2-tap anti-tiling
//      SampleGrad) + whiteout normal blend + sRGB tint & cavity blend + grazing Fresnel roughness.
//   5. Dynamic dirt layer with vertex-attribute wear override (TEXCOORD17.w when
//      cb_mat[32].z != 0 || cb_inst[36] != 0) or entity wear table (t0[89] -> t0[14]),
//      optional 3-stop Rec.709-luma palette recoloring (t0[35] -> t0[51]), contrast/linear
//      dirt coverage, optional desaturating overlay blend, followed by COLOR2 prop/region tinting.
//   6. World wetness + dry override, Schlick distance AO ramp, unconditional 2x2 quad
//      subsurface flag reduction, coarse-derivative specular AA, and 5-RTV GBuffer packing.
//
// Simplification (NV_GBUF_R2_SIMPLIFY_PBDIRT=1, independently revertible):
//   - Deduplicates Oracle's 2x repeated cb_inst[36] + cb_wear(t0[14]) dirt-level resolution
//     (eliminating redundant branch + 2 raw loads + 4 heap handles), merges 6 scalar bindless
//     descriptor loads at t0[86] (+0,+4,+12,+16,+20,+24) into uint4+uint3 (-4 rawLd), merges
//     cb_frame[304..308] into float2, deduplicates cb_env[504], folds provably-false quadOp(0)
//     dead guard, eliminates 6 WaveReadLaneFirst calls on draw-uniform ud[23], hoists CBV/sampler
//     heap handles, and uses native hardware DerivCoarseX/Y instead of software quadReadLaneAt.

#include "nv_gbuf_r2_common.hlsli"

#ifndef NV_GBUF_R2_SIMPLIFY_PBDIRT
#define NV_GBUF_R2_SIMPLIFY_PBDIRT 1
#endif

SamplerComparisonState g_samp_rain_cmp : register(s0, space0);
SamplerState           g_samp_rain_lin : register(s1, space0);

// Tightly packed ISG1 matching Oracle & upstream VS (4fdec7226a6f):
//   r0: SV_Position.xyzw   r1: COLOR0.xyzw (.w)    r2: COLOR1.xyzw (.xyz)
//   r3: TEXCOORD0.xyzw     r4: TEXCOORD1.xyzw (reads .xyz only; reserves r4.w so DXC packs TEXCOORD9 at r6.w)
//   r5: TEXCOORD4.xyzw     r6: TEXCOORD3.xyz + TEXCOORD9.w
//   r7: COLOR2.xyzw        r8: TEXCOORD10.xyzw     r9: nointerpolation TEXCOORD17.xyzw (.x,.w)
// NOTE: TEXCOORD1 is declared float4 (rw_mask=0x7) so DXC -pack-prefix-stable keeps TEXCOORD9 on r6.w;
//       flagged for WARP/Debug Layer CreatePipelineState validation.
struct PSInput
{
    float4 sv_pos : SV_Position;
    float4 col0   : COLOR0;
    float4 col1   : COLOR1;
    float4 uv01   : TEXCOORD0; // .xy = base UV, .zw = dirt UV
    linear centroid float3 nrm_w : TEXCOORD1; // linear centroid keeps r4 mask=0x7 & TEXCOORD9 at r6.w (0-ULP identical on non-MSAA)
    float4 tan_w  : TEXCOORD4;
    float3 pos_w  : TEXCOORD3;
    float  det_sc : TEXCOORD9;
    float4 col2   : COLOR2;
    float4 prev_p : TEXCOORD10;
    nointerpolation float4 inst_p : TEXCOORD17; // .x = stipple fade, .w = vertex dirt wear override
};

struct PSOutput
{
    float4 gbuf0 : SV_Target0; // diffuse albedo RGB + subsurface subtype flag (0 or 5/255)
    float4 gbuf1 : SV_Target1; // smoothness + 12+12-bit octahedral normal (3x UNORM8)
    float4 gbuf2 : SV_Target2; // dual-sqrt F0/specular RGB + subsurface payload (or 0.5)
    float4 gbuf3 : SV_Target3; // dithered distance-scaled AO + wetness + material IDs (u8x2)
    float2 gbuf4 : SV_Target4; // screen-space motion vector XY
};

PSOutput PS_DeferredTextured_PropBatchDirt(PSInput inp)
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
    ByteAddressBuffer cb_fade     = rage_raw_srv(t1, 0u);  // +0
    ByteAddressBuffer cb_inst     = rage_raw_srv(t1, 2u);  // +64
    ByteAddressBuffer cb_cam      = rage_raw_srv(t1, 5u);  // +160
    RageCBV cb_world    = rage_cbv(t1, 9u);  // +288
    RageCBV cb_mat      = rage_cbv(t2, 0u);  // +0

    // Stage 1: Early temporal IGN stipple crossfade discard
    uint  frame_idx   = cb_frame.Load<uint>(1520u);
    uint  fade_invert = cb_fade.Load<uint>(32u);
    float fade_thresh = (fade_invert != 0u) ? (1.0f - inp.inst_p.x) : inp.inst_p.x;
    float stipple_ign = nv_gbuf_ign(inp.sv_pos.xy, frame_idx, 9u);
    if (stipple_ign > fade_thresh)
    {
        discard;
    }

    // Stage 2: Fetch 6 bindless material texture heap slots (draw-uniform via ud[23])
#if NV_GBUF_R2_SIMPLIFY_PBDIRT
    uint4 slots_03 = cb_mat_desc.Load<uint4>(mat_desc_off);
    uint3 slots_46 = cb_mat_desc.Load<uint3>(mat_desc_off + 16u);
    uint  albedo_s = slots_03.x;
    uint  mask_s   = slots_03.y;
    uint  dirt_s   = slots_03.w;
    uint  detail_s = slots_46.x;
    uint  spec_s   = slots_46.y;
    uint  normal_s = slots_46.z;
#else
    uint  albedo_s = cb_mat_desc.Load<uint>(mat_desc_off + 0u);
    uint  mask_s   = cb_mat_desc.Load<uint>(mat_desc_off + 4u);
    uint  dirt_s   = cb_mat_desc.Load<uint>(mat_desc_off + 12u);
    uint  detail_s = cb_mat_desc.Load<uint>(mat_desc_off + 16u);
    uint  spec_s   = cb_mat_desc.Load<uint>(mat_desc_off + 20u);
    uint  normal_s = cb_mat_desc.Load<uint>(mat_desc_off + 24u);
#endif

    // Camera view ray & camera-relative world position
    NvGbufCamFrame cam = nv_gbuf_reconstruct_view(cb_cam, inp.sv_pos);
    float3 cam_origin  = cb_world.Load<float3>(192u);
    float3 rel_world   = inp.pos_w - cam_origin;

    // FP16-rounded TBN basis construction
    float3 n_f16  = nv_gbuf_round_f16_3(inp.nrm_w.xyz);
    float3 t_f16  = nv_gbuf_round_f16_3(inp.tan_w.xyz);
    float  t_sign = f16tof32(f32tof16(inp.tan_w.w));
    float3 b_raw  = cross(t_f16, n_f16) * t_sign;

    // Per-instance material IDs & object dirt/palette metadata
    uint  mat_ids  = cb_inst.Load<uint>(20u);
    uint2 obj_meta = cb_obj_meta.Load<uint2>((mat_ids * 48u) | 12u);
    uint  wear_off = (obj_meta.x >> 16) << 5;
    uint  pal_slot = obj_meta.y & 0xFFFFu;

    // Stage 3: Rain-blocker occlusion
    uint2 env_532      = cb_env.Load<uint2>(532u);
    uint  env_flags    = env_532.x;
    float wet_uv_scale = asfloat(env_532.y);
    uint  env_p504     = cb_env.Load<uint>(504u);

    float rain_occ = nv_gbuf_eval_rain_occlusion(
        t0, cb_env, env_flags, env_p504, rel_world, g_samp_rain_cmp, g_samp_rain_lin);

    // Stage 4: Material parameters & base/dirt texture sampling
    float3 mat_64  = cb_mat.Load<float3>(64u);  // .x=dirt_mode, .y=dirt_uv_sx, .z=dirt_uv_sy
    float4 mat_80  = cb_mat.Load<float4>(80u);  // .x=dirt_uv_ox, .y=dirt_uv_oy, .z=dirt_r_add, .w=dirt_ss_atten
    float4 mat_128 = cb_mat.Load<float4>(128u); // .x=dry_scale, .y=graz_boost, .z=f0_scale, .w=subsurf_bias
    float  bump_sc = cb_mat.Load<float>(204u);
    float2 mat_244 = cb_mat.Load<float2>(244u); // .x=subsurf_thresh, .y=tint_blend
    float3 det_p1  = cb_mat.Load<float3>(276u); // .x=det_bump, .y=det_uv_x, .z=det_uv_y
    float4 det_p2  = cb_mat.Load<float4>(288u); // .x=det_w_ovr, .y=det_slice_ovr, .z=stoch, .w=uv_rot_deg
    float3 det_p3  = cb_mat.Load<float3>(304u); // .x=det_alb_sc, .y=det_r_lo, .z=det_r_hi

    SamplerState smp_67 = nv_gbuf_heap_sampler(67u);
    SamplerState smp_82 = nv_gbuf_heap_sampler(82u);
    SamplerState smp_75 = nv_gbuf_heap_sampler(75u);

    float2 dirt_uv = float2(
        mad(mat_64.y, inp.uv01.z, mat_80.x),
        mat_80.y + mad(-mat_64.z, 1.0f - inp.uv01.w, 1.0f));

    float4 mask_tx   = nv_gbuf_bindless_tex2d(mask_s).Sample(smp_67, inp.uv01.xy);
    float3 albedo_tx = nv_gbuf_bindless_tex2d(albedo_s).Sample(smp_82, inp.uv01.xy).xyz;
    float2 spec_tx   = nv_gbuf_bindless_tex2d(spec_s).Sample(smp_67, inp.uv01.xy).xy;
    float4 dirt_tx   = nv_gbuf_bindless_tex2d(dirt_s).Sample(smp_75, dirt_uv);

    // Normalize TBN vectors
    float3 t_unit = t_f16 * rsqrt(dot(t_f16, t_f16));
    float3 b_unit = nv_gbuf_normalize_zero_safe(b_raw);
    float3 n_unit = n_f16 * rsqrt(dot(n_f16, n_f16));

    // Subsurface / cavity mask & optional UV rotation
    float inv_mask_w = 1.0f - mask_tx.w;
    float subsurf_v  = saturate(mat_128.w + saturate(inv_mask_w - mat_244.x));
    float cavity_a   = mat_244.x * inv_mask_w;
    float cavity_inv = mad(-inv_mask_w, mat_244.x, 1.0f);

    float2 det_uv_base = nv_gbuf_r2_rot_uv(inp.uv01.xy, det_p2.w);

    // Stage 5: Optional detail Texture2DArray (skip when det_uv_scale == (24, 24))
    float2 det_s_xy = float2(0.0f, 0.0f);
    float  det_h    = 0.5f;
    if (!(det_p1.y == 24.0f && det_p1.z == 24.0f))
    {
        float det_w     = (det_p2.x < 0.0f) ? mask_tx.x : det_p2.x;
        float det_slice = (det_p2.y >= 0.0f)
            ? det_p2.y
            : nv_gbuf_r2_unpack_detail_slice(cb_mat, 336u, mask_tx.y);

        float2 det_uv  = float2(det_p1.y * inp.det_sc, det_p1.z * inp.det_sc) * det_uv_base;
        float  slice_r = round(trunc(det_slice));
        float3 det_rgb = nv_gbuf_sample_detail_array(
            t0, detail_s, det_uv, slice_r, (det_p2.z != 0.0f));

        det_h    = mad(det_rgb.z - 0.5f, det_w, 0.5f);
        det_s_xy = (det_rgb.xy * 2.0f - 1.0f) * (det_p1.x * det_w);
    }

    // Stage 6: Base normal map + whiteout detail normal blend + world transform
    float2 nrm_tx   = nv_gbuf_bindless_tex2d(normal_s).Sample(smp_75, inp.uv01.xy).xy;
    float2 base_n   = mad(nrm_tx, 2.0f, -1.0f);
    float  wn_k     = (2.0f - dot(base_n, det_s_xy)) * 0.5f;
    float2 comb_n   = mad(wn_k, base_n, det_s_xy);
    float  comb_z   = sqrt(max(9.999999747e-05f, 1.0f - dot(comb_n, comb_n)));
    float2 scaled_n = (bump_sc != 1.0f) ? (bump_sc * comb_n) : comb_n;

    float3 n_world_raw = mad(t_unit, scaled_n.x, mad(b_unit, scaled_n.y, n_unit * comb_z));
    float3 n_w         = nv_gbuf_normalize_zero_safe(n_world_raw);

    // Stage 7: Detail roughness / albedo / tint & grazing Fresnel roughness
    float3 tint_lin = nv_gbuf_srgb_to_linear(cb_mat.Load<float3>(256u));
    float  det_ao_k = cb_mat.Load<float4>(320u).w;

    float r_lo_w  = saturate(mad(det_h, -2.0f, 1.0f));
    float r_hi_w  = saturate(mad(det_h,  2.0f, -1.0f)) * 0.5f;
    float rough_0 = saturate(mad(r_hi_w, det_p3.z, mad(det_p3.y, r_lo_w, spec_tx.y)));
    float alb_det = mad(mad(saturate(det_h), 2.0f, -1.0f), det_p3.x, 1.0f);

    float det_ao_delta = det_ao_k * nv_gbuf_r2_overlay_delta(mask_tx.z, det_h);

    float cav_2  = saturate(cavity_inv * 2.0f);
    float cav_ss = mad(mat_244.y, (cav_2 * cav_2) * mad(cav_2, -2.0f, 3.0f) - cavity_inv, cavity_inv);
    float cav_t  = saturate((0.5f - cavity_a) * 2.0f);
    float tint_w = mat_244.y * ((cav_t * cav_t) * mad(cav_t, -2.0f, 3.0f));

    float3 vcol_mod   = mad(cav_ss, inp.col1.xyz - 1.0f, 1.0f);
    float3 tint_col   = lerp(vcol_mod, tint_lin, tint_w);
    float3 base_alb_0 = (albedo_tx * alb_det) * tint_col;

    // View direction & grazing Fresnel: (1 - dot(N, -V))^10
    float  v_rlen    = rsqrt(dot(cam.view_pos, cam.view_pos));
    float3 neg_vdir  = nv_gbuf_mul_zero_safe3(cam.view_pos, -v_rlen);
    float  rough_grz = nv_gbuf_r2_grazing_rough(rough_0, mat_128.y, n_w, neg_vdir);

    // Stage 8: Dynamic dirt layer (palette + vertex/table wear + overlay) then COLOR2 tinting
    float4 mat_96   = cb_mat.Load<float4>(96u); // .x=dirt_met_sub, .y=dirt_ovl_en, .z=dirt_alb_str, .w=dirt_pal_en
    float3 dirt_col = dirt_tx.xyz;
    if (mat_96.w != 0.0f)
    {
        float3 stops = cb_mat.Load<float3>(112u);
        dirt_col = nv_gbuf_r2_eval_palette_3stop(cb_pal_idx, cb_pal_col, pal_slot, dirt_col, stops);
    }

    float3 mat_32 = cb_mat.Load<float3>(32u); // .x=col2_blend, .y=col2_luma_sc, .z=mat_use_vtx_dirt
#if NV_GBUF_R2_SIMPLIFY_PBDIRT
    bool  use_vtx_dirt = (mat_32.z != 0.0f) || (cb_inst.Load<uint>(36u) != 0u);
    float dyn_dirt_lvl = nv_gbuf_r2_resolve_wear_u8(use_vtx_dirt, inp.inst_p.w, cb_wear, wear_off, 16u);
    float dirt_lvl     = (dyn_dirt_lvl < 1.0f) ? dyn_dirt_lvl : cb_mat.Load<float>(56u);
#else
    float dyn_dirt_chk = ((mat_32.z != 0.0f) || (cb_inst.Load<uint>(36u) != 0u))
        ? inp.inst_p.w
        : (float((cb_wear.Load<uint>(wear_off) >> 16) & 0xFFu) * kNvGbufInv255);
    float dirt_lvl;
    if (dyn_dirt_chk < 1.0f)
    {
        dirt_lvl = ((mat_32.z != 0.0f) || (cb_inst.Load<uint>(36u) != 0u))
            ? inp.inst_p.w
            : (float((cb_wear.Load<uint>(wear_off) >> 16) & 0xFFu) * kNvGbufInv255);
    }
    else
    {
        dirt_lvl = cb_mat.Load<float>(56u);
    }
#endif

    float dirt_contrast = (mat_64.x != 0.0f) ? cb_mat.Load<float>(60u) : 0.0f;
    float dirt_w        = nv_gbuf_r2_compute_dirt_alpha(dirt_tx.w, inp.col0.w, dirt_lvl, mat_64.x, dirt_contrast);
    float dirt_col_w    = mat_96.z * dirt_w;

    if (mat_96.y != 0.0f)
    {
        dirt_col = nv_gbuf_r2_apply_dirt_overlay(base_alb_0, dirt_col, dirt_col_w);
    }

    float3 alb_dirt      = lerp(base_alb_0, dirt_col, dirt_col_w);
    float  rough_dirt    = saturate(mad(mat_80.z, dirt_w, rough_grz));
    float  metallic_dirt = saturate(mad(-mat_96.x, dirt_w, spec_tx.x));
    float  subsurf_dirt  = subsurf_v * mad(-mat_80.w, dirt_w, 1.0f);

    // COLOR2 prop/region tint applied AFTER dirt overlay (matches Oracle lines 1320-1394)
    float3 base_albedo = nv_gbuf_r2_apply_color_luma_tint(
        alb_dirt, inp.col2, cavity_inv, mat_32.x, mat_32.y);

    // Stage 9: World wetness, Schlick distance AO ramp, 2x2 quad subsurface flag, specular AA
    float wet_bias_unused = 0.0f;
    float world_wet = nv_gbuf_sample_world_wetness(
        t0, cb_env, env_p504, wet_uv_scale, cam.view_pos.xy - cam_origin.xy, rain_occ, n_f16.z, wet_bias_unused);

    float inst_wet_dis = cb_inst.Load<float>(0u);
    float eff_wet      = (inst_wet_dis <= 0.0f) ? world_wet : 0.0f;
    float dry_atten    = saturate(mad(-10.0f, eff_wet, 1.0f));
    float wetness      = clamp(mad(-dry_atten, mat_128.x, eff_wet), -1.0f, 1.0f);

    float4 dist_p = cb_frame.Load<float4>(312u);
    float  dist_t = saturate((inp.sv_pos.w - dist_p.x) * nv_gbuf_rcp_posinf(dist_p.y - dist_p.x));
    float  dist_w = nv_gbuf_schlick_gain(dist_t, dist_p.z, dist_p.w);

#if NV_GBUF_R2_SIMPLIFY_PBDIRT
    float2 dist_ao_nf = cb_frame.Load<float2>(304u);
    float  dist_ao_n  = dist_ao_nf.x;
    float  dist_ao_f  = dist_ao_nf.y;
#else
    float  dist_ao_f  = cb_frame.Load<float>(308u);
    float  dist_ao_n  = cb_frame.Load<float>(304u);
#endif
    float dither_ign = nv_gbuf_ign(inp.sv_pos.xy, frame_idx, 19u);

    float2 mat_48   = cb_mat.Load<float2>(48u); // .x=det_ao_sc, .y=ao_base
    float raw_ao    = mat_48.y + mat_48.x * ((mask_tx.z - 0.4941176474f) + det_ao_delta);
    float ao_scaled = mad(dist_ao_f - dist_ao_n, dist_w, dist_ao_n) * raw_ao;
    float ndotv_f16 = max(0.1736399978f, dot(n_f16, neg_vdir));
    float ao_norm   = nv_gbuf_mul_zero_safe(ao_scaled, rcp((2.879520893f * ndotv_f16) * dist_ao_f));
    float ao_signed = asfloat((asuint(ao_norm) & 0x80000000u) | (asuint(sqrt(abs(ao_norm))) & 0x7FFFFFFFu));
    float ao_packed = saturate(mad(ao_signed, 0.5f, 0.5f));

    float gbuf0_a, gbuf2_a;
    nv_gbuf_r2_pack_subsurf_quad(subsurf_dirt, gbuf0_a, gbuf2_a);

    float spec_aa_str = cb_mat.Load<float>(224u);
    float final_rough = nv_gbuf_apply_specular_aa(n_w, rough_dirt, spec_aa_str, cb_frame);

    // Stage 10: Pack 5-RTV GBuffer outputs
    float3 oct_nrm   = nv_gbuf_encode_oct12x12_unorm8x3(n_w);
    float  f0_scale  = saturate(mad(mat_128.z, kNvGbufDielectricF0, kNvGbufDielectricF0));
    float3 f0_enc    = nv_gbuf_encode_f0_dual_sqrt(base_albedo, metallic_dirt, f0_scale, cb_frame);
    float2 motion_xy = nv_gbuf_compute_motion_vector(inp.prev_p, inp.sv_pos.xy, cam.jitter_half);

    float mat_id0    = float(mat_ids & 0xFFu) * kNvGbufInv255;
    float mat_id1    = float((mat_ids >> 8) & 0xFFu) * kNvGbufInv255;
    float dither_off = mad(dither_ign, kNvGbufTwoOver255, kNvGbufNegInv255);
    float one_m_met  = saturate(1.0f - metallic_dirt);

    PSOutput out_g;
    out_g.gbuf0 = float4(base_albedo * one_m_met, gbuf0_a);
    out_g.gbuf1 = float4(1.0f - final_rough, oct_nrm);
    out_g.gbuf2 = float4(f0_enc, gbuf2_a);
    out_g.gbuf3 = float4(saturate(ao_packed + dither_off), saturate(wetness + dither_off), mat_id0, mat_id1);
    out_g.gbuf4 = motion_xy;
    return out_g;
}
