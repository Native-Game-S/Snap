// Clean-room HLSL implementation of standard_2lyr_pxm & standard_2lyr_pxm_ground:PS_DeferredTextured_1d195d65
// Round 2 Group 2 (PXM Family, parameterized via PXM_GROUND):
//   - R2-U5 (DT_12, PXM_GROUND=0): 8df2a5e8d89ea0b7c997b156a676f6ff (standard_2lyr_pxm)
//       6/9 multi-card scenes (historical NV_S06=0.146ms, RX=0.274ms, 2710 IR ops, 127 heap handles, 52 tex ops).
//   - R2-U6 (DT_25, PXM_GROUND=1): fbd186f2fd095ed32f5fd95f366588ca (standard_2lyr_pxm_ground)
//       4060 Ti 0.1.3b 09_s02 #24 overall GFX PSO = 0.167 ms/f (18.6 draws/f); shares identical VS
//       (22d79f48581b60efee38e97a343abb9d) and 2x15-step PXM raymarch with DT_12, adding ground puddle wetness.
//
// 5-RTV Two-Layer Deferred GBuffer PXM Material PS (SV_Target0..4, 0 static samplers, 0 discards):
//   1. Root-uniform 11-slot bindless material texture table fetch (t0[86] + ud[23]):
//      L0(albedo,mask,normal,spec), L1(albedo,mask,normal,spec), shared detail Texture2DArray,
//      blend mask, and dirt/grunge texture.
//   2. Dual 15-step Parallax Occlusion Mapping (PXM) raymarches on L0 & L1 mask.b with temporal IGN
//      step jitter and exact secant intersection -> shifts uv_l0, uv_l1, blend_mask UV (via pre-blend
//      weight), and dirt UV (via w1_nrm-lerped offset).
//   3. Conditional L0 & L1 PBR evaluation (selectable UV0/UV1 + T/B, vertex color tint, optional UV
//      rotation + detail Texture2DArray stochastic anti-tiling SampleGrad, whiteout normal blend,
//      grazing Fresnel roughness, tc1.z-modulated AO), blended via wear-modulated S-curve weight.
//   4. Dirt/grunge overlay (no palette pass) with PXM height smoothstep modulation from blended AO
//      and optional desaturating overlay blend.
//   5. World wetness (PXM_GROUND=0) OR ground/road puddle wetness (PXM_GROUND=1, road ID 4785,
//      COLOR1.w vertex channel, t0[131]/t0[133]/t0[98]), Schlick distance AO ramp, helper-lane-aware
//      2x2 quad subtype tag packing, coarse-derivative specular AA, 12+12-bit oct normal, dual-sqrt F0, motion XY.
//
// Simplification (NV_GBUF_R2_SIMPLIFY_2LPXM=1, independently revertible):
//   - Replaces Oracle's 2x15-step unrolled PXM chains + 60 per-step CreateHandleFromHeap ops with
//     hoisted-handle [loop] raymarches (collapsing ir_ops, heapH, and static tex_ops massively).
//   - Merges 11 scalar bindless descriptor loads into 3 uint4 loads (-8 rawLd), deduplicates
//     l1_albedo_s Sample (-1 dynamic tex), hoists CBV/sampler handles, eliminates 20 WaveReadLaneFirst
//     ops on draw-uniform slots/IDs, and replaces 33 software quadReadLaneAt ops with hardware DerivCoarseX/Y.

#include "nv_gbuf_r2_common.hlsli"

#ifndef PXM_GROUND
#define PXM_GROUND 0
#endif

#ifndef NV_GBUF_R2_SIMPLIFY_2LPXM
#define NV_GBUF_R2_SIMPLIFY_2LPXM 1
#endif

// Tightly packed ISG1 matching Oracle & real VS (22d79f48581b60efee38e97a343abb9d):
//   r0: SV_Position.xyw    r1: COLOR0.xyzw     r2: COLOR1 (.xyw for ground / .xy for non-ground)
//   r3: COLOR2.xyz         r4: TEXCOORD0.xyzw
//   r5: TEXCOORD1.z + TEXCOORD9.w
//   r6: TEXCOORD3.xyz + TEXCOORD10.w
//   r7: TEXCOORD4.xyz      r8: TEXCOORD5.xyz   r9: TEXCOORD6.xyz
//   r10: TEXCOORD7.xyz     r11: TEXCOORD8.xyz  r12: TEXCOORD19.xyw
//   r13: SV_IsFrontFace.x (unused)
struct PSInput
{
    float4 sv_pos   : SV_Position;
    float4 col0     : COLOR0;
    float4 col1     : COLOR1;
    float4 col2     : COLOR2;
    float4 uv01     : TEXCOORD0;
    float3 tc1_u    : TEXCOORD1;
    float  det_sc   : TEXCOORD9;
    float3 view_p   : TEXCOORD3;
    float  pxm_fade : TEXCOORD10;
    float3 nrm_g    : TEXCOORD4;
    float3 tan0     : TEXCOORD5;
    float3 bitan0   : TEXCOORD6;
    float3 tan1     : TEXCOORD7;
    float3 bitan1   : TEXCOORD8;
    float4 prev_p   : TEXCOORD19;
    uint   fface    : SV_IsFrontFace;
};

struct PSOutput
{
    float4 gbuf0 : SV_Target0; // diffuse albedo RGB + subtype tag byte (0, 5, 26, or 27)/255
    float4 gbuf1 : SV_Target1; // smoothness + 12+12-bit octahedral normal (3x UNORM8)
    float4 gbuf2 : SV_Target2; // dual-sqrt F0/specular RGB + subsurface / tag payload
    float4 gbuf3 : SV_Target3; // dithered distance-scaled AO + wetness + material IDs (u8x2)
    float2 gbuf4 : SV_Target4; // screen-space motion vector XY
};

static float2 pxm2_eval_layer_offset(
    Texture2D<float4> mask_tex,
    SamplerState smp_67,
    float2 base_uv,
    float3 tan_v,
    float3 bitan_v,
    float3 v_unit,
    float  inv_ndotv,
    float  scale_eff,
    float  bias_eff,
    float  steps_f)
{
    float2 ddx_uv = ddx_coarse(base_uv);
    float2 ddy_uv = ddy_coarse(base_uv);

    float2 ts_xy = float2(
        dot(tan_v, v_unit) * inv_ndotv,
        dot(bitan_v, v_unit) * inv_ndotv);
    float2 bias_off   = bias_eff * ts_xy;
    float2 step_total = -scale_eff * ts_xy;
    float2 start_uv   = base_uv + bias_off;

#if NV_GBUF_R2_SIMPLIFY_2LPXM
    float hit_h = nv_gbuf_r2_pxm_raymarch_loop(mask_tex, smp_67, start_uv, step_total, ddx_uv, ddy_uv, steps_f);
#else
    float hit_h = nv_gbuf_r2_pxm_raymarch_unroll(mask_tex, smp_67, start_uv, step_total, ddx_uv, ddy_uv, steps_f);
#endif
    return mad(1.0f - hit_h, step_total, bias_off);
}

PSOutput PS_DeferredTextured_2LyrPxm(PSInput inp)
{
    const uint t0 = g_rage_table_base_bytes.x;
    const uint t1 = g_rage_table_base_bytes.y;
    const uint t2 = g_rage_table_base_bytes.z;
    const uint mat_desc_off = g_rage_inline_4.w; // ud[23]

    // Hoisted CBV handles
    ByteAddressBuffer cb_wear     = rage_raw_srv(t0, 14u); // +448
    ByteAddressBuffer cb_env      = rage_raw_srv(t0, 50u); // +1600
    ByteAddressBuffer cb_frame    = rage_raw_srv(t0, 55u); // +1760
    ByteAddressBuffer cb_mat_desc = rage_raw_srv(t0, 86u); // +2752
    ByteAddressBuffer cb_obj_meta = rage_raw_srv(t0, 89u); // +2848
    ByteAddressBuffer cb_inst     = rage_raw_srv(t1, 1u);  // +32
    ByteAddressBuffer cb_cam      = rage_raw_srv(t1, 3u);  // +96
    ByteAddressBuffer cb_world    = rage_raw_srv(t1, 5u);  // +160
    ByteAddressBuffer cb_mat      = rage_raw_srv(t2, 0u);  // +0

    // Stage 1: Fetch 11 bindless material texture slots (t0[86] + ud[23])
#if NV_GBUF_R2_SIMPLIFY_2LPXM
    uint4 d0 = cb_mat_desc.Load<uint4>(mat_desc_off);        // +0,+4(unused),+8,+12
    uint4 d1 = cb_mat_desc.Load<uint4>(mat_desc_off + 16u);  // +16,+20,+24,+28
    uint4 d2 = cb_mat_desc.Load<uint4>(mat_desc_off + 32u);  // +32,+36,+40,+44
    uint l0_albedo_s  = d0.x;
    uint l1_spec_s    = d0.z;
    uint detail_arr_s = d0.w;
    uint l1_albedo_s  = d1.x;
    uint l1_mask_s    = d1.y;
    uint l0_nrm_s     = d1.z;
    uint l0_mask_s    = d1.w;
    uint dirt_s       = d2.x;
    uint l0_spec_s    = d2.y;
    uint l1_nrm_s     = d2.z;
    uint blend_mask_s = d2.w;
#else
    uint l0_albedo_s  = cb_mat_desc.Load<uint>(mat_desc_off + 0u);
    uint l1_spec_s    = cb_mat_desc.Load<uint>(mat_desc_off + 8u);
    uint detail_arr_s = cb_mat_desc.Load<uint>(mat_desc_off + 12u);
    uint l1_albedo_s  = cb_mat_desc.Load<uint>(mat_desc_off + 16u);
    uint l1_mask_s    = cb_mat_desc.Load<uint>(mat_desc_off + 20u);
    uint l0_nrm_s     = cb_mat_desc.Load<uint>(mat_desc_off + 24u);
    uint l0_mask_s    = cb_mat_desc.Load<uint>(mat_desc_off + 28u);
    uint dirt_s       = cb_mat_desc.Load<uint>(mat_desc_off + 32u);
    uint l0_spec_s    = cb_mat_desc.Load<uint>(mat_desc_off + 36u);
    uint l1_nrm_s     = cb_mat_desc.Load<uint>(mat_desc_off + 40u);
    uint blend_mask_s = cb_mat_desc.Load<uint>(mat_desc_off + 44u);
#endif

    // Minimal early material CB loads (UV selectors for Stage 2 PXM);
    // all remaining CB parameters are loaded at first use to minimize SGPR/VGPR live ranges.
    float2 mat_16 = cb_mat.Load<float2>(16u); // .x=l0_vcol_mul, .y=l0_uv_sel
    float3 mat_80 = cb_mat.Load<float3>(80u); // .x=l1_uv_sel, .y=l1_uv_sx, .z=l1_uv_sy

    bool   l0_uv0    = (asuint(mat_16.y) == 0x3F800000u);
    float2 uv_l0     = l0_uv0 ? inp.uv01.xy : inp.uv01.zw;
    bool   l1_uv0    = (asuint(mat_80.x) == 0x3F800000u);
    float2 uv_l1_raw = l1_uv0 ? inp.uv01.xy : inp.uv01.zw;
    float2 uv_l1     = float2(mat_80.y * uv_l1_raw.x, mad(-mat_80.z, 1.0f - uv_l1_raw.y, 1.0f));

    SamplerState      smp_67    = nv_gbuf_heap_sampler(67u);
    SamplerState      smp_75    = nv_gbuf_heap_sampler(75u);
    Texture2D<float4> l0_m_tex  = nv_gbuf_bindless_tex2d(l0_mask_s);
    Texture2D<float4> l1_m_tex  = nv_gbuf_bindless_tex2d(l1_mask_s);

    // Stage 2: View & geometric normal setup + dual 15-step PXM raymarch (L0 & L1)
    float  vp_len2  = dot(inp.view_p, inp.view_p);
    float3 v_unit   = inp.view_p * rsqrt(vp_len2);
    float3 n_geo_u  = inp.nrm_g * rsqrt(dot(inp.nrm_g, inp.nrm_g));
    float  one_m_t1 = 1.0f - inp.tc1_u.z;

    float  abs_ndv  = abs(dot(n_geo_u, v_unit));
    int    steps_i  = int(mad(saturate(mad(0.8000000119f, inp.pxm_fade, 0.200000003f * abs_ndv)), -14.0f, 15.0f));
    float  steps_fl = float(steps_i);
    float  pxm_att  = (((1.0f - inp.pxm_fade) * one_m_t1) * saturate(steps_fl - 1.0f))
                    * saturate(4.0f * (1.0f - abs_ndv));

    float2 l0_pxm_off = float2(0.0f, 0.0f);
    float2 l1_pxm_off = float2(0.0f, 0.0f);
    uint   frame_idx  = cb_frame.Load<uint>(1520u);

    if (pxm_att > 0.0f)
    {
        float dist      = sqrt(vp_len2);
        float jit_fade  = 1.0f - saturate(0.05555555224f * dist);
        float env_964   = cb_env.Load<float>(964u);
        float jit_ign   = nv_gbuf_ign(inp.sv_pos.xy, frame_idx, 3u);
        float steps_f   = steps_fl + (env_964 * jit_fade) * jit_ign;
        float inv_ndotv = rcp(dot(inp.nrm_g, v_unit));

        float2 mat_36_xy = cb_mat.Load<float2>(36u); // .x=l0_pxm_scale, .y=l0_pxm_bias
        float  l0_sc_eff = mat_36_xy.x * pxm_att;
        float  l0_bs_eff = mat_36_xy.y * pxm_att;
        if (steps_i >= 1 && l0_sc_eff != 0.0f)
        {
            float3 t_l0 = l0_uv0 ? inp.tan0   : inp.tan1;
            float3 b_l0 = l0_uv0 ? inp.bitan0 : inp.bitan1;
            l0_pxm_off = pxm2_eval_layer_offset(
                l0_m_tex, smp_67, uv_l0, t_l0, b_l0, v_unit, inv_ndotv, l0_sc_eff, l0_bs_eff, steps_f);
        }
        uv_l0 += l0_pxm_off;

        float2 mat_96_xy = cb_mat.Load<float2>(96u); // .x=l1_pxm_scale, .y=l1_pxm_bias
        float  l1_sc_eff = mat_96_xy.x * pxm_att;
        float  l1_bs_eff = mat_96_xy.y * pxm_att;
        if (steps_i >= 1 && l1_sc_eff != 0.0f)
        {
            float3 t_l1 = l1_uv0 ? inp.tan0   : inp.tan1;
            float3 b_l1 = l1_uv0 ? inp.bitan0 : inp.bitan1;
            l1_pxm_off = pxm2_eval_layer_offset(
                l1_m_tex, smp_67, uv_l1, t_l1, b_l1, v_unit, inv_ndotv, l1_sc_eff, l1_bs_eff, steps_f);
        }
        uv_l1 += l1_pxm_off;
    }

    // Stage 3: Layer 0 evaluation (guarded by l0_alb.w != 0).
    // Evaluated BEFORE blend-mask/L1 albedo so l1_alb, wear_word, w1, and dirt_pxm_off
    // are NOT held live across L0's detail-array SampleGrad VGPR peak.
    float4 l0_alb = nv_gbuf_bindless_tex2d(l0_albedo_s).Sample(smp_75, uv_l0);
    float  sub_thresh = cb_mat.Load<float>(256u); // mat_256.x

    float  l0_met      = 0.0f;
    float  l0_rough    = 0.0f;
    float3 l0_alb_col  = float3(0.0f, 0.0f, 0.0f);
    float  l0_subsurf  = 0.0f;
    float3 l0_n_w      = float3(0.0f, 0.0f, 0.0f);
    uint   l0_sid_out  = 0u;
    float  l0_mask_w   = 0.0f;
    float  l0_f0_p     = 0.0f;
    float  l0_ao_raw   = 0.0f;
    float  l0_det_h    = 0.0f;

    if (l0_alb.w != 0.0f)
    {
        float4 mat_48    = cb_mat.Load<float4>(48u); // .x=l0_ao_base, .y=l0_graz, .z=l0_sub_bias, .w=l0_vcol_sel
        float3 l0_vcol   = ((mat_48.w - 1.0f) < 0.1000000015f) ? inp.col0.xyz : inp.col2.xyz;
        float4 l0_mask   = l0_m_tex.Sample(smp_67, uv_l0);
        float3 l0_det_p1 = cb_mat.Load<float3>(340u);
        float4 l0_det_p2 = cb_mat.Load<float4>(352u);

        float l0_inv_mw = 1.0f - l0_mask.w;
        float l0_cav_a  = mad(-sub_thresh, l0_inv_mw, 1.0f);
        l0_subsurf      = saturate(saturate(l0_inv_mw - sub_thresh) + mat_48.z);
        l0_alb_col      = mad(mat_16.x * l0_cav_a, mad(l0_alb.xyz, l0_vcol, -l0_alb.xyz), l0_alb.xyz);

        float2 l0_duv_base = nv_gbuf_r2_rot_uv(uv_l0, l0_det_p2.w);
        float2 l0_dn       = float2(0.0f, 0.0f);
        l0_det_h           = 0.5f;
        if (!(l0_det_p1.y == 24.0f && l0_det_p1.z == 24.0f))
        {
            float  det_w   = (l0_det_p2.x < 0.0f) ? l0_mask.x : l0_det_p2.x;
            float  slice_f = (l0_det_p2.y >= 0.0f) ? l0_det_p2.y : nv_gbuf_r2_unpack_detail_slice(cb_mat, 400u, l0_mask.y);
            float2 det_uv  = float2(l0_det_p1.y * inp.det_sc, l0_det_p1.z * inp.det_sc) * l0_duv_base;
            float3 det_rgb = nv_gbuf_sample_detail_array(t0, detail_arr_s, det_uv, round(trunc(slice_f)), (l0_det_p2.z != 0.0f));
            l0_dn    = mad(det_rgb.xy, 2.0f, -1.0f) * (l0_det_p1.x * det_w);
            l0_det_h = mad(det_rgb.z - 0.5f, det_w, 0.5f);
        }

        // Sample L0 normal/spec and select T/B AFTER detail-array peak to reduce live VGPRs.
        float2 l0_nrm_tx = nv_gbuf_bindless_tex2d(l0_nrm_s).Sample(smp_75, uv_l0).xy;
        float2 l0_spec   = nv_gbuf_bindless_tex2d(l0_spec_s).Sample(smp_67, uv_l0).xy;

        float2 l0_bn     = mad(l0_nrm_tx, 2.0f, -1.0f);
        float  l0_wn2    = 2.0f - dot(l0_bn, l0_dn);
        float2 l0_cn     = mad(l0_nrm_tx - 0.5f, l0_wn2, l0_dn);
        float  l0_cz     = sqrt(max(9.999999747e-05f, 1.0f - dot(l0_cn, l0_cn)));
        float2 l0_m8     = cb_mat.Load<float2>(8u); // .x=f0_scale_p, .y=bump_sc
        float2 l0_sn     = (l0_m8.y != 1.0f) ? (l0_m8.y * l0_cn) : l0_cn;

        float3 t_l0      = l0_uv0 ? inp.tan0   : inp.tan1;
        float3 b_l0      = l0_uv0 ? inp.bitan0 : inp.bitan1;
        float3 l0_nw_raw = mad(inp.nrm_g, l0_cz, mad(t_l0, l0_sn.x, b_l0 * l0_sn.y));
        l0_n_w = nv_gbuf_normalize_zero_safe(l0_nw_raw);

        float2 l0_dr     = cb_mat.Load<float2>(372u); // .x=r_lo, .y=r_hi
        float  l0_dao_k  = cb_mat.Load<float4>(384u).w;
        float  l0_det_ao_sc = cb_mat.Load<float>(44u); // mat_36.z

        float r_lo_w = saturate(mad(l0_det_h, -2.0f, 1.0f));
        float r_hi_w = saturate(mad(l0_det_h,  2.0f, -1.0f)) * 0.5f;
        float r0     = saturate(mad(r_hi_w, l0_dr.y, mad(l0_dr.x, r_lo_w, l0_spec.y)));

        l0_rough   = nv_gbuf_r2_grazing_rough(r0, mat_48.y, l0_n_w, -v_unit);
        float l0_ao_d = mad(l0_det_ao_sc, mad(l0_dao_k, nv_gbuf_r2_overlay_delta(l0_mask.z, l0_det_h), l0_mask.z - 0.4941176474f), mat_48.x);
        l0_ao_raw  = mad(l0_ao_d, one_m_t1, 0.4941176474f);
        l0_met     = l0_spec.x;
        l0_sid_out = uint(cb_mat.Load<float>(64u)); // mat_64.x = l0_sub_id
        l0_mask_w  = l0_mask.w;
        l0_f0_p    = l0_m8.x;
    }

    // Stage 4: Wear table, pre-pass PXM UV offset for blend mask, and 2-layer blend weight
    uint   mat_ids   = cb_inst.Load<uint>(20u);
    uint   obj_m0    = cb_obj_meta.Load<uint>(mat_ids * 48u + 12u);
    uint   wear_off  = (obj_m0 >> 16) << 5;
    uint   wear_word = cb_wear.Load<uint>(wear_off);
    float2 mat_128   = cb_mat.Load<float2>(128u); // .x=bmask_uv_sel, .y=bmask_inv
    float4 mat_144   = cb_mat.Load<float4>(144u); // blend mask channel weights
    float4 mat_160   = cb_mat.Load<float4>(160u); // .x=contrast, .y=wear_mode, .z=wear_max, .w=blend_bias
    float2 mat_276   = cb_mat.Load<float2>(276u); // .x=l1_alpha_blend_dis, .y=l1_alt_active_mode

    float wear_a     = float(wear_word >> 24) * kNvGbufInv255;
    float wear_b3    = float(wear_word >> 24) * 0.01176470611f;
    float wear_scale = ((wear_a + mat_160.y) < 1.0f) ? wear_a : min(mat_160.z, wear_b3);

    bool   bm_uv0   = (asuint(mat_128.x) == 0x3F800000u);
    float2 uv_bm0   = bm_uv0 ? inp.uv01.xy : inp.uv01.zw;
    bool   bm_inv   = (mat_128.y != 0.0f);
    float  inv_c2   = rcp(max(0.001000000047f, mat_160.x * mat_160.x));

    // Pre-pass blend weight (before blend_mask sample) interpolates L0/L1 PXM offset for uv_bm
    float  bm_pre_v = bm_inv ? 1.0f : 0.0f;
    float  h_pre    = saturate(mad(bm_pre_v, inp.col1.x, inp.col1.x));
    float  hs_pre   = saturate(h_pre * rcp(max(0.01f, mad(1.0f - inv_c2, h_pre, inv_c2))));
    float  w1_pre   = saturate(mad(hs_pre, wear_scale, mat_160.w));
    float2 uv_bm    = uv_bm0 + lerp(l0_pxm_off, l1_pxm_off, w1_pre);

    float4 bm_w = mat_144;
    if (asuint(mat_160.y) == 0x3F800000u && wear_a < 1.0f)
    {
        bm_w.z = wear_a;
    }

    float4 bm_tx  = nv_gbuf_bindless_tex2d(blend_mask_s).Sample(smp_67, uv_bm);
    float  bm_dot = mad(bm_w.z, bm_tx.z, mad(bm_w.w, bm_tx.w, mad(bm_w.x, bm_tx.x, bm_w.y * bm_tx.y)));
    float  bm_val = bm_inv ? (1.0f - bm_dot) : bm_dot;
    float  h_raw  = saturate(mad(bm_val, inp.col1.x, inp.col1.x));
    float  h_s    = saturate(h_raw * rcp(max(0.01f, mad(1.0f - inv_c2, h_raw, inv_c2))));
    float  w1_0   = saturate(mad(h_s, wear_scale, mat_160.w));

    // Deduplicate l1_albedo_s Sample when simplified
#if NV_GBUF_R2_SIMPLIFY_2LPXM
    float4 l1_alb = nv_gbuf_bindless_tex2d(l1_albedo_s).Sample(smp_75, uv_l1);
    float  w1     = (mat_276.x != 0.0f) ? w1_0 : (w1_0 * l1_alb.w);
#else
    float w1 = w1_0;
    if (mat_276.x == 0.0f)
    {
        w1 *= nv_gbuf_bindless_tex2d(l1_albedo_s).Sample(smp_75, uv_l1).w;
    }
#endif
    float  w1_nrm       = max(0.0f, w1 - inp.col1.y);
    // Note: when pxm_att <= 0, both l0_pxm_off and l1_pxm_off are (0,0), so lerp yields (0,0).
    float2 dirt_pxm_off = lerp(l0_pxm_off, l1_pxm_off, w1_nrm);

    // Stage 5: Layer 1 evaluation & blend with Layer 0
#if !NV_GBUF_R2_SIMPLIFY_2LPXM
    float4 l1_alb = nv_gbuf_bindless_tex2d(l1_albedo_s).Sample(smp_75, uv_l1);
#endif
    bool  use_l1_a      = (mat_276.x == 0.0f) || (mat_276.y != 0.0f);
    float l1_active_val = use_l1_a ? l1_alb.w : l0_alb.w;

    float  b_met     = l0_met;
    float  b_rough   = l0_rough;
    float3 b_albedo  = l0_alb_col;
    float  b_subsurf = l0_subsurf;
    float3 b_n_w     = l0_n_w;
    uint   b_sub_id  = l0_sid_out;
    float  b_mask_w  = l0_mask_w;
    float  b_f0_p    = l0_f0_p;
    float  b_ao_raw  = l0_ao_raw;

    if (l1_active_val != 0.0f)
    {
        float4 mat_64    = cb_mat.Load<float4>(64u);  // .y=l1_f0_scale_p, .z=l1_bump_sc, .w=l1_vcol_mul
        float4 mat_112   = cb_mat.Load<float4>(112u); // .x=l1_graz, .y=l1_sub_bias, .z=l1_vcol_sel, .w=l1_sub_id
        float3 l1_vcol   = ((mat_112.z - 1.0f) < 0.1000000015f) ? inp.col0.xyz : inp.col2.xyz;
        float4 l1_mask   = l1_m_tex.Sample(smp_67, uv_l1);

        float3 l1_det_p1 = cb_mat.Load<float3>(420u);
        float4 l1_det_p2 = cb_mat.Load<float4>(432u);

        float  l1_inv_mw  = 1.0f - l1_mask.w;
        float  l1_cav_a   = mad(-sub_thresh, l1_inv_mw, 1.0f);
        float  l1_subsurf = saturate(saturate(l1_inv_mw - sub_thresh) + mat_112.y);
        float3 l1_alb_col = mad(mat_64.w * l1_cav_a, mad(l1_alb.xyz, l1_vcol, -l1_alb.xyz), l1_alb.xyz);

        float2 l1_duv_base = nv_gbuf_r2_rot_uv(uv_l1, l1_det_p2.w);
        float2 l1_dn       = float2(0.0f, 0.0f);
        float  l1_det_h    = 0.5f;
        if (!(l1_det_p1.y == 24.0f && l1_det_p1.z == 24.0f))
        {
            float  det_w   = (l1_det_p2.x < 0.0f) ? l1_mask.x : l1_det_p2.x;
            float  slice_f = (l1_det_p2.y >= 0.0f) ? l1_det_p2.y : nv_gbuf_r2_unpack_detail_slice(cb_mat, 480u, l1_mask.y);
            float2 det_uv  = float2(l1_det_p1.y * inp.det_sc, l1_det_p1.z * inp.det_sc) * l1_duv_base;
            float3 det_rgb = nv_gbuf_sample_detail_array(t0, detail_arr_s, det_uv, round(trunc(slice_f)), (l1_det_p2.z != 0.0f));
            l1_dn    = mad(det_rgb.xy, 2.0f, -1.0f) * (l1_det_p1.x * det_w);
            l1_det_h = mad(det_rgb.z - 0.5f, det_w, 0.5f);
        }

        // Sample L1 normal/spec and select T/B AFTER detail-array peak to reduce live VGPRs.
        float2 l1_nrm_tx = nv_gbuf_bindless_tex2d(l1_nrm_s).Sample(smp_75, uv_l1).xy;
        float2 l1_spec   = nv_gbuf_bindless_tex2d(l1_spec_s).Sample(smp_67, uv_l1).xy;

        float2 l1_bn  = mad(l1_nrm_tx, 2.0f, -1.0f);
        float  l1_wn2 = 2.0f - dot(l1_bn, l1_dn);
        float2 l1_cn  = mad(l1_nrm_tx - 0.5f, l1_wn2, l1_dn);
        float  l1_cz  = sqrt(max(9.999999747e-05f, 1.0f - dot(l1_cn, l1_cn)));
        float2 l1_sn  = (mat_64.z != 1.0f) ? (mat_64.z * l1_cn) : l1_cn;

        float3 t_l1      = l1_uv0 ? inp.tan0   : inp.tan1;
        float3 b_l1      = l1_uv0 ? inp.bitan0 : inp.bitan1;
        float3 l1_nw_raw = mad(inp.nrm_g, l1_cz, mad(t_l1, l1_sn.x, b_l1 * l1_sn.y));
        float3 l1_n_w    = nv_gbuf_normalize_zero_safe(l1_nw_raw);

        b_n_w = nv_gbuf_normalize_zero_safe(lerp(l0_n_w, l1_n_w, w1_nrm));

        float3 l1_det_p3 = cb_mat.Load<float3>(448u);
        float2 mat_96_zw = cb_mat.Load<float2>(104u); // .x=l1_det_ao_sc, .y=l1_ao_base
        float  l0_alb_sc = cb_mat.Load<float>(368u);
        float  l1_dao_k  = cb_mat.Load<float4>(464u).w;

        float r_lo_w   = saturate(mad(l1_det_h, -2.0f, 1.0f));
        float r_hi_w   = saturate(mad(l1_det_h,  2.0f, -1.0f)) * 0.5f;
        float l1_r0    = saturate(mad(r_hi_w, l1_det_p3.z, mad(l1_det_p3.y, r_lo_w, l1_spec.y)));
        float l1_rough = nv_gbuf_r2_grazing_rough(l1_r0, mat_112.x, l1_n_w, -v_unit);
        float l1_ao_d  = mad(mat_96_zw.x, mad(l1_dao_k, nv_gbuf_r2_overlay_delta(l1_mask.z, l1_det_h), l1_mask.z - 0.4941176474f), mat_96_zw.y);
        float l1_ao    = mad(l1_ao_d, one_m_t1, 0.4941176474f);

        float l0_alb_g = mad(mad(saturate(l0_det_h), 2.0f, -1.0f), l0_alb_sc, 1.0f);
        float l1_alb_g = mad(mad(saturate(l1_det_h), 2.0f, -1.0f), l1_det_p3.x, 1.0f);
        float comb_g   = lerp(l0_alb_g, l1_alb_g, w1);

        b_albedo  = lerp(l0_alb_col, l1_alb_col, w1) * comb_g;
        b_met     = lerp(l0_met, l1_spec.x, w1);
        b_rough   = lerp(l0_rough, l1_rough, w1);
        b_subsurf = lerp(l0_subsurf, l1_subsurf, w1);
        b_mask_w  = lerp(l0_mask_w, l1_mask.w, w1);
        b_f0_p    = lerp(l0_f0_p, mat_64.y, w1);
        b_ao_raw  = lerp(l0_ao_raw, l1_ao, w1);
        b_sub_id  = (w1 > 0.5f) ? uint(mat_112.w) : l0_sid_out;
    }

    // Stage 6: Dirt / grunge overlay (no palette pass, PXM height smoothstep from b_ao_raw)
    float3 mat_212 = cb_mat.Load<float3>(212u); // .x=dirt_met_sub, .y=uv_sx, .z=uv_sy
    float4 mat_224 = cb_mat.Load<float4>(224u); // .x=uv_ox, .y=uv_oy, .z=dirt_pxm_thresh, .w=puddle_vtx_scale
    float2 dirt_uv = float2(
        mad(mat_212.y, inp.uv01.z, dirt_pxm_off.x) + mat_224.x,
        mad(-mat_212.z, 1.0f - inp.uv01.w, 1.0f + dirt_pxm_off.y) + mat_224.y);

    float4 dirt_tx    = nv_gbuf_bindless_tex2d(dirt_s).Sample(smp_75, dirt_uv);
    float  dirt_h_mod = nv_gbuf_r2_pxm_dirt_height_mod(b_ao_raw, mat_224.z);

    float  dirt_wear = float((wear_word >> 16) & 0xFFu) * kNvGbufInv255;
    float  dirt_str  = (dirt_wear < 1.0f) ? dirt_wear : cb_mat.Load<float>(180u);
    float2 mat_184   = cb_mat.Load<float2>(184u); // .x=dirt_mode, .y=dirt_contrast
    float  dirt_a    = nv_gbuf_r2_compute_dirt_alpha(dirt_tx.w * dirt_h_mod, inp.col0.w, dirt_str, mat_184.x, mat_184.y);

    if (dirt_a != 0.0f)
    {
        float4 mat_192  = cb_mat.Load<float4>(192u); // .x=ovl_en, .y=alb_str, .z=rough_add, .w=ss_atten
        float  alb_w    = mat_192.y * dirt_a;
        float3 dirt_rgb = dirt_tx.xyz;
        if (mat_192.x != 0.0f)
        {
            dirt_rgb = nv_gbuf_r2_apply_dirt_overlay(b_albedo, dirt_rgb, alb_w);
        }
        b_albedo   = lerp(b_albedo, dirt_rgb, alb_w);
        b_rough    = saturate(mad(mat_192.z, dirt_a, b_rough));
        b_met      = saturate(mad(-mat_212.x, dirt_a, b_met));
        b_subsurf *= mad(-mat_192.w, dirt_a, 1.0f);
        b_mask_w  *= (1.0f - dirt_a);
    }

    // Stage 7: Schlick distance AO ramp, wetness (world or ground puddle), subtype tag, specular AA
    float4 dist_01 = cb_frame.Load<float4>(304u); // .x=near, .y=far, .z=min, .w=max
    float2 dist_kp = cb_frame.Load<float2>(320u); // .x=k, .y=pivot
    float  dist_t  = saturate((inp.sv_pos.w - dist_01.z) * nv_gbuf_rcp_posinf(dist_01.w - dist_01.z));
    float  dist_w  = nv_gbuf_schlick_gain(dist_t, dist_kp.x, dist_kp.y);
    float  ao_scl  = mad(dist_01.y - dist_01.x, dist_w, dist_01.x) * (b_ao_raw - 0.4941176474f);

    float2 cam_origin = cb_world.Load<float2>(192u);
#if PXM_GROUND
    float2 mat_248 = cb_mat.Load<float2>(248u); // .x=puddle_noise_sc, .y=asfloat(mat_puddle_id)
    float  wetness = nv_gbuf_r2_eval_ground_puddle_wetness(
        t0, cb_env, cb_inst, inp.view_p.xy - cam_origin, inp.nrm_g.z, b_n_w.z, b_ao_raw,
        asuint(mat_248.y), mat_248.x, mat_224.w, inp.col1.w);
#else
    float  inst_wet_occ = 1.0f - cb_inst.Load<float>(0u);
    uint   inst_wet_pk  = cb_inst.Load<uint>(12u);
    uint   env_p504     = cb_env.Load<uint>(504u);
    float  wet_uv_scale = cb_env.Load<float>(536u);
    float  env_dry_base = cb_env.Load<float>(352u);

    float wet_bias  = 0.0f;
    float world_wet = nv_gbuf_sample_world_wetness(
        t0, cb_env, env_p504, wet_uv_scale, inp.view_p.xy - cam_origin, inst_wet_occ, inp.nrm_g.z, wet_bias);

    float inst_wet_v = float(inst_wet_pk & 0xFFu) * kNvGbufInv255;
    bool  dry_mode   = (((inst_wet_pk >> 11) & 1u) == 1u);
    float wet_ovr    = dry_mode ? 0.0f : (inst_wet_v * wet_bias);
    float dry_ovr    = dry_mode ? inst_wet_v : 0.0f;
    float eff_wet    = max(world_wet, wet_ovr);
    float dry_sc     = max(env_dry_base, dry_ovr);
    float dry_atten  = saturate(mad(-10.0f, eff_wet, 1.0f));
    float wetness    = clamp(mad(-dry_atten, dry_sc, eff_wet), -1.0f, 1.0f);
#endif

    float dither_ign = nv_gbuf_ign(inp.sv_pos.xy, frame_idx, 19u);

    uint  sub_id_eff = (b_mask_w > 0.5f) ? b_sub_id : 0u;
    float gbuf0_a, gbuf2_a;
    nv_gbuf_pack_subtype_tag(b_subsurf, sub_id_eff, dither_ign, gbuf0_a, gbuf2_a);

    float spec_aa_str = cb_mat.Load<float>(268u); // mat_256.w
    float final_rough = nv_gbuf_apply_specular_aa(b_n_w, b_rough, spec_aa_str, cb_frame);

    // Stage 8: Pack 5-RTV GBuffer outputs
    float ndotv_g   = mad(-inp.nrm_g.z, v_unit.z, mad(inp.nrm_g.x, -v_unit.x, -nv_gbuf_mul_zero_safe(inp.nrm_g.y, v_unit.y)));
    float ao_norm   = nv_gbuf_mul_zero_safe(ao_scl, rcp((2.879520893f * max(0.1736399978f, ndotv_g)) * dist_01.y));
    float ao_signed = asfloat((asuint(ao_norm) & 0x80000000u) | (asuint(sqrt(abs(ao_norm))) & 0x7FFFFFFFu));
    float ao_packed = saturate(mad(ao_signed, 0.5f, 0.5f));

    float3 oct_nrm   = nv_gbuf_encode_oct12x12_unorm8x3(b_n_w);
    float  f0_scale  = saturate(mad(b_f0_p, kNvGbufDielectricF0, kNvGbufDielectricF0));
    float3 f0_enc    = nv_gbuf_encode_f0_dual_sqrt(b_albedo, b_met, f0_scale, cb_frame);
    float2 jit_half  = cb_cam.Load<float2>(68u) * 0.5f;
    float2 motion_xy = nv_gbuf_compute_motion_vector(inp.prev_p, inp.sv_pos.xy, jit_half);

    float mat_id0    = float(mat_ids & 0xFFu) * kNvGbufInv255;
    float mat_id1    = float((mat_ids >> 8) & 0xFFu) * kNvGbufInv255;
    float dither_off = mad(dither_ign, kNvGbufTwoOver255, kNvGbufNegInv255);
    float one_m_met  = saturate(1.0f - b_met);

    PSOutput out_g;
    out_g.gbuf0 = float4(b_albedo * one_m_met, gbuf0_a);
    out_g.gbuf1 = float4(1.0f - final_rough, oct_nrm);
    out_g.gbuf2 = float4(f0_enc, gbuf2_a);
    out_g.gbuf3 = float4(saturate(ao_packed + dither_off), saturate(wetness + dither_off), mat_id0, mat_id1);
    out_g.gbuf4 = motion_xy;
    return out_g;
}
