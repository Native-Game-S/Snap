// Clean-room HLSL implementation of prop_2lyr_procedural_batch / prop_2lyr_batch:PS_DeferredTextured_aa5a1a1b
// Round 2 Group 1 (DT_15):
//   - Canonical: 731b7c2e831de965927d9290bb812314 (prop_2lyr_procedural_batch)
//   - Exact alias: f96fd7d27a0274349368727d3d21340b (prop_2lyr_batch, identical DXIL)
//   - Real 4060 Ti 0.1.3b 10_s04 (US-1 intersection walking 10.1m, NOT driving) #36 = 0.181 ms/f (50.5 draws/f);
//     7/9 multi-card scenes (historical NV_S06=0.231ms, RX=0.202ms, 268.3 calls).
//
// 5-RTV Two-Layer Prop Batch Deferred GBuffer PBR + Procedural COLOR3 Tint + Dirt/Palette PS:
//   1. Early screen-space 64-frame temporal IGN stipple crossfade discard (TEXCOORD20.x).
//   2. Root-uniform 11-slot bindless material texture table fetch (t0[86] + ud[23]):
//      L0(albedo,mask,normal,spec), L1(albedo,mask,normal,spec), shared detail Texture2DArray,
//      blend mask, and dirt/grunge texture.
//   3. Dynamic wear resolution with vertex-attribute override (TEXCOORD20.z for layer wear,
//      TEXCOORD20.w for dirt wear when cb_mat[32].z != 0 || cb_inst[36] != 0) or entity wear
//      table (t0[89] -> t0[14]), followed by blend-mask height/contrast S-curve weight.
//   4. Conditional Layer 0 & Layer 1 PBR evaluation (UV0/UV1 + T0/B0 or T1/B1, COLOR0/COLOR2
//      vertex tint, optional UV rotation + detail Texture2DArray, whiteout normal blend,
//      grazing Fresnel roughness, detail AO), blended with w1 / w1_nrm.
//   5. Procedural COLOR3 Rec.709-luminance tinting modulated by blended cavity alpha b_cav_a,
//      followed by dirt/grunge overlay (raw UV1, optional 3-stop palette, optional overlay blend).
//   6. World wetness (no rain-blocker pass, cb_env[352] dry base), Schlick distance AO ramp,
//      unconditional 2x2 quad subsurface flag reduction, coarse-derivative specular AA, and
//      5-RTV GBuffer packing.
//
// Simplification (NV_GBUF_R2_SIMPLIFY_P2LYR=1, independently revertible):
//   - Deduplicates Oracle's 4x repeated (cb_mat[32].z != 0 || cb_inst[36] != 0) + cb_wear(t0[14])
//     load chains down to 1 single check + 1 single cb_wear read (saving 6+ raw loads & 10+ heap
//     handles), merges 11 scalar bindless descriptor loads (+0,+8..+44) into 3 uint4 loads
//     (-8 rawLd), deduplicates l1_albedo_s Sample (tex 20->19), merges duplicate cb_mat reloads,
//     reuses normalized view_p once across L0/L1/AO, folds provably-false quadOp(0) dead guard,
//     eliminates 15 WaveReadLaneFirst calls on draw-uniform ud[23], hoists CBV/sampler handles,
//     and replaces 21 software quadReadLaneAt ops with hardware DerivCoarseX/Y.

#include "nv_gbuf_r2_common.hlsli"

#ifndef NV_GBUF_R2_SIMPLIFY_P2LYR
#define NV_GBUF_R2_SIMPLIFY_P2LYR 1
#endif

// Tightly packed ISG1 matching Oracle & upstream VS (0181a2b5564a):
//   r0: SV_Position.xyzw   r1: COLOR0.xyzw     r2: COLOR1.xyzw (.xy)   r3: COLOR2.xyzw (.xyz)
//   r4: TEXCOORD0.xyzw     r5: TEXCOORD1.xyz (unused) + TEXCOORD9.w
//   r6: TEXCOORD3.xyz      r7: TEXCOORD4.xyz   r8: TEXCOORD5.xyz       r9: TEXCOORD6.xyz
//   r10: TEXCOORD7.xyz     r11: TEXCOORD8.xyz  r12: TEXCOORD19.xyzw
//   r13: nointerpolation TEXCOORD20.xyzw (.x=stipple, .z=vtx_wear_a, .w=vtx_dirt_wear)
//   r14: COLOR3.xyzw       r15: SV_IsFrontFace.x (unused)
struct PSInput
{
    float4 sv_pos : SV_Position;
    float4 col0   : COLOR0;
    float4 col1   : COLOR1;
    float4 col2   : COLOR2;
    float4 uv01   : TEXCOORD0;
    float3 tc1_u  : TEXCOORD1;
    float  det_sc : TEXCOORD9;
    float3 view_p : TEXCOORD3;
    float3 nrm_g  : TEXCOORD4;
    float3 tan0   : TEXCOORD5;
    float3 bitan0 : TEXCOORD6;
    float3 tan1   : TEXCOORD7;
    float3 bitan1 : TEXCOORD8;
    float4 prev_p : TEXCOORD19;
    nointerpolation float4 inst_p : TEXCOORD20;
    float4 col3   : COLOR3;
    uint   fface  : SV_IsFrontFace;
};

struct PSOutput
{
    float4 gbuf0 : SV_Target0; // diffuse albedo RGB + subsurface flag (0 or 5/255)
    float4 gbuf1 : SV_Target1; // smoothness + 12+12-bit octahedral normal (3x UNORM8)
    float4 gbuf2 : SV_Target2; // dual-sqrt F0/specular RGB + subsurface payload (or 0.5)
    float4 gbuf3 : SV_Target3; // dithered distance-scaled AO + wetness + material IDs (u8x2)
    float2 gbuf4 : SV_Target4; // screen-space motion vector XY
};

PSOutput PS_DeferredTextured_Prop2Lyr(PSInput inp)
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
    ByteAddressBuffer cb_world    = rage_raw_srv(t1, 8u);  // +256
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

    // Stage 2: Fetch 11 bindless material texture slots (t0[86] + ud[23])
#if NV_GBUF_R2_SIMPLIFY_P2LYR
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

    // Instance metadata -> wear/dirt table & palette slot
    uint  mat_ids  = cb_inst.Load<uint>(20u);
    uint2 obj_meta = cb_obj_meta.Load<uint2>((mat_ids * 48u) | 12u);
    uint  wear_off = (obj_meta.x >> 16) << 5;
    uint  pal_slot = obj_meta.y & 0xFFFFu;

    // Shared material CB parameters (prop_2lyr_procedural_batch layout)
    float4 mat_32  = cb_mat.Load<float4>(32u);  // .x=col3_blend, .y=col3_luma_sc, .z=mat_use_vtx_wear, .w=l0_f0_scale_p
    float3 mat_48  = cb_mat.Load<float3>(48u);  // .x=l0_bump_sc, .y=l0_vcol_mul, .z=l0_uv_sel
    float4 mat_80  = cb_mat.Load<float4>(80u);  // .x=l0_ao_base, .y=l0_graz, .z=l0_sub_bias, .w=l0_vcol_sel
    float4 mat_96  = cb_mat.Load<float4>(96u);  // .x=l1_f0_scale_p, .y=l1_bump_sc, .z=l1_vcol_mul, .w=l1_uv_sel
    float4 mat_112 = cb_mat.Load<float4>(112u); // .x=l1_uv_sx, .y=l1_uv_sy, .w=l1_det_ao_sc
    float4 mat_128 = cb_mat.Load<float4>(128u); // .x=l1_ao_base, .y=l1_graz, .z=l1_sub_bias, .w=l1_vcol_sel
    float2 mat_144 = cb_mat.Load<float2>(144u); // .x=bmask_uv_sel, .y=bmask_inv
    float4 mat_160 = cb_mat.Load<float4>(160u); // blend mask channel weights
    float4 mat_176 = cb_mat.Load<float4>(176u); // .x=contrast, .y=wear_mode, .z=wear_max, .w=blend_bias
    float3 mat_272 = cb_mat.Load<float3>(272u); // .x=sub_thresh, .z=spec_aa_str
    float2 mat_288 = cb_mat.Load<float2>(288u); // .x=l1_alpha_blend_dis, .y=l1_alt_active_mode

    // UV & tangent basis selection for L0, L1, and blend mask
    bool   l0_uv0 = (asuint(mat_48.z) == 0x3F800000u);
    float2 uv_l0  = l0_uv0 ? inp.uv01.xy : inp.uv01.zw;
    float3 t_l0   = l0_uv0 ? inp.tan0    : inp.tan1;
    float3 b_l0   = l0_uv0 ? inp.bitan0  : inp.bitan1;

    bool   l1_uv0    = (asuint(mat_96.w) == 0x3F800000u);
    float2 uv_l1_raw = l1_uv0 ? inp.uv01.xy : inp.uv01.zw;
    float3 t_l1      = l1_uv0 ? inp.tan0    : inp.tan1;
    float3 b_l1      = l1_uv0 ? inp.bitan0  : inp.bitan1;
    float2 uv_l1     = float2(mat_112.x * uv_l1_raw.x, mad(-mat_112.y, 1.0f - uv_l1_raw.y, 1.0f));

    bool   bm_uv0 = (asuint(mat_144.x) == 0x3F800000u);
    float2 uv_bm  = bm_uv0 ? inp.uv01.xy : inp.uv01.zw;

    SamplerState smp_67 = nv_gbuf_heap_sampler(67u);
    SamplerState smp_75 = nv_gbuf_heap_sampler(75u);

#if NV_GBUF_R2_SIMPLIFY_P2LYR
    float3 neg_v_unit = -nv_gbuf_normalize_zero_safe(inp.view_p);
#endif

    // Stage 3: Wear/dirt source resolution & 2-layer blend weight
#if NV_GBUF_R2_SIMPLIFY_P2LYR
    bool  use_vtx_wear = (mat_32.z != 0.0f) || (cb_inst.Load<uint>(36u) != 0u);
    uint  wear_word    = use_vtx_wear ? 0u : cb_wear.Load<uint>(wear_off);
    float wear_a       = use_vtx_wear ? inp.inst_p.z : (float(wear_word >> 24) * kNvGbufInv255);
    float dirt_wear_v  = use_vtx_wear ? inp.inst_p.w : (float((wear_word >> 16) & 0xFFu) * kNvGbufInv255);

    float4 bm_w = mat_160;
    if (asuint(mat_176.y) == 0x3F800000u && wear_a < 1.0f)
    {
        bm_w.z = wear_a;
    }
#else
    float4 bm_w = mat_160;
    if (asuint(mat_176.y) == 0x3F800000u)
    {
        float w_chk = ((cb_mat.Load<float4>(32u).z != 0.0f) || (cb_inst.Load<uint>(36u) != 0u))
            ? inp.inst_p.z
            : (float(cb_wear.Load<uint>(wear_off) >> 24) * kNvGbufInv255);
        if (w_chk < 1.0f)
        {
            bm_w.z = ((cb_mat.Load<float4>(32u).z != 0.0f) || (cb_inst.Load<uint>(36u) != 0u))
                ? inp.inst_p.z
                : (float(cb_wear.Load<uint>(wear_off) >> 24) * kNvGbufInv255);
        }
    }
    float wear_a = ((cb_mat.Load<float4>(32u).z != 0.0f) || (cb_inst.Load<uint>(36u) != 0u))
        ? inp.inst_p.z
        : (float(cb_wear.Load<uint>(wear_off) >> 24) * kNvGbufInv255);
#endif

    float4 bm_tx = nv_gbuf_bindless_tex2d(blend_mask_s).Sample(smp_67, uv_bm);
    float  w1_0  = nv_gbuf_r2_2lyr_blend_weight(
        bm_tx, bm_w, (mat_144.y != 0.0f), inp.col1.x,
        mat_176.x, wear_a, mat_176.y, mat_176.z, mat_176.w);

    // Deduplicate l1_albedo_s Sample when simplified (Oracle samples it twice at identical uv_l1/smp_75)
#if NV_GBUF_R2_SIMPLIFY_P2LYR
    float4 l1_alb = nv_gbuf_bindless_tex2d(l1_albedo_s).Sample(smp_75, uv_l1);
    float  w1     = (mat_288.x != 0.0f) ? w1_0 : (w1_0 * l1_alb.w);
#else
    float w1 = w1_0;
    if (mat_288.x == 0.0f)
    {
        w1 *= nv_gbuf_bindless_tex2d(l1_albedo_s).Sample(smp_75, uv_l1).w;
    }
#endif
    float w1_nrm = max(0.0f, w1 - inp.col1.y);

    // Stage 4: Layer 0 evaluation (guarded by l0_alb.w != 0)
    float4 l0_alb    = nv_gbuf_bindless_tex2d(l0_albedo_s).Sample(smp_75, uv_l0);
    float3 l0_det_p1 = cb_mat.Load<float3>(356u);
    float3 l1_det_p1 = cb_mat.Load<float3>(436u);

    float  l0_met     = 0.0f;
    float  l0_rough   = 0.0f;
    float3 l0_alb_col = float3(0.0f, 0.0f, 0.0f);
    float  l0_subsurf = 0.0f;
    float3 l0_n_w     = float3(0.0f, 0.0f, 0.0f);
    float  l0_f0_p    = 0.0f;
    float  l0_ao_raw  = 0.0f;
    float  l0_cav_a   = 0.0f;
    float  l0_det_h   = 0.0f;

    if (l0_alb.w != 0.0f)
    {
        float3 l0_vcol   = ((mat_80.w - 1.0f) < 0.1000000015f) ? inp.col0.xyz : inp.col2.xyz;
        float2 l0_nrm_tx = nv_gbuf_bindless_tex2d(l0_nrm_s).Sample(smp_75, uv_l0).xy;
        float4 l0_mask   = nv_gbuf_bindless_tex2d(l0_mask_s).Sample(smp_67, uv_l0);
        float2 l0_spec   = nv_gbuf_bindless_tex2d(l0_spec_s).Sample(smp_67, uv_l0).xy;

#if !NV_GBUF_R2_SIMPLIFY_P2LYR
        float  l0_vcol_mul = cb_mat.Load<float4>(48u).y;
        float  l0_sub_bias = cb_mat.Load<float4>(80u).z;
        float  l0_f0_p_v   = cb_mat.Load<float4>(32u).w;
        float  l0_bump_sc  = cb_mat.Load<float4>(48u).x;
        float2 l0_ao_grz   = cb_mat.Load<float2>(80u);
#else
        float  l0_vcol_mul = mat_48.y;
        float  l0_sub_bias = mat_80.z;
        float  l0_f0_p_v   = mat_32.w;
        float  l0_bump_sc  = mat_48.x;
        float2 l0_ao_grz   = mat_80.xy;
#endif
        float4 l0_det_p2 = cb_mat.Load<float4>(368u);

        float l0_inv_mw = 1.0f - l0_mask.w;
        l0_cav_a        = mad(-mat_272.x, l0_inv_mw, 1.0f);
        l0_subsurf      = saturate(saturate(l0_inv_mw - mat_272.x) + l0_sub_bias);
        l0_alb_col      = mad(l0_vcol_mul * l0_cav_a, mad(l0_alb.xyz, l0_vcol, -l0_alb.xyz), l0_alb.xyz);

        float2 l0_duv_base = nv_gbuf_r2_rot_uv(uv_l0, l0_det_p2.w);
        float2 l0_dn       = float2(0.0f, 0.0f);
        l0_det_h           = 0.5f;
        if (!(l0_det_p1.y == 24.0f && l0_det_p1.z == 24.0f))
        {
            float det_w     = (l0_det_p2.x < 0.0f) ? l0_mask.x : l0_det_p2.x;
            float det_slice = (l0_det_p2.y >= 0.0f)
                ? l0_det_p2.y
                : nv_gbuf_r2_unpack_detail_slice(cb_mat, 416u, l0_mask.y);

            float2 det_uv  = float2(l0_det_p1.y * inp.det_sc, l0_det_p1.z * inp.det_sc) * l0_duv_base;
            float  slice_r = round(trunc(det_slice));
            float3 det_rgb = nv_gbuf_sample_detail_array(t0, detail_arr_s, det_uv, slice_r, (l0_det_p2.z != 0.0f));
            l0_dn    = mad(det_rgb.xy, 2.0f, -1.0f) * (l0_det_p1.x * det_w);
            l0_det_h = mad(det_rgb.z - 0.5f, det_w, 0.5f);
        }

        float2 l0_bn  = mad(l0_nrm_tx, 2.0f, -1.0f);
        float  l0_wn2 = 2.0f - dot(l0_bn, l0_dn);
        float2 l0_cn  = mad(l0_nrm_tx - 0.5f, l0_wn2, l0_dn);
        float  l0_cz  = sqrt(max(9.999999747e-05f, 1.0f - dot(l0_cn, l0_cn)));
        float2 l0_sn  = (l0_bump_sc != 1.0f) ? (l0_bump_sc * l0_cn) : l0_cn;

        float3 l0_nw_raw = mad(inp.nrm_g, l0_cz, mad(t_l0, l0_sn.x, b_l0 * l0_sn.y));
        l0_n_w = nv_gbuf_normalize_zero_safe(l0_nw_raw);

#if !NV_GBUF_R2_SIMPLIFY_P2LYR
        float3 neg_v_l0 = -nv_gbuf_normalize_zero_safe(inp.view_p);
#else
        float3 neg_v_l0 = neg_v_unit;
#endif
        float  l0_det_ao_sc = cb_mat.Load<float>(76u);
        float2 l0_dr        = cb_mat.Load<float2>(388u); // .x=r_lo, .y=r_hi
        float  l0_dao_k     = cb_mat.Load<float4>(400u).w;

        float r_lo_w = saturate(mad(l0_det_h, -2.0f, 1.0f));
        float r_hi_w = saturate(mad(l0_det_h,  2.0f, -1.0f)) * 0.5f;
        float r0     = saturate(mad(r_hi_w, l0_dr.y, mad(l0_dr.x, r_lo_w, l0_spec.y)));

        l0_rough  = nv_gbuf_r2_grazing_rough(r0, l0_ao_grz.y, l0_n_w, neg_v_l0);
        l0_ao_raw = mad(l0_det_ao_sc, mad(l0_dao_k, nv_gbuf_r2_overlay_delta(l0_mask.z, l0_det_h), l0_mask.z - 0.4941176474f), l0_ao_grz.x + 0.4941176474f);
        l0_met    = l0_spec.x;
        l0_f0_p   = l0_f0_p_v;
    }

    // Stage 5: Layer 1 evaluation & blend with Layer 0
#if !NV_GBUF_R2_SIMPLIFY_P2LYR
    float4 l1_alb = nv_gbuf_bindless_tex2d(l1_albedo_s).Sample(smp_75, uv_l1);
#endif
    bool  use_l1_a      = (mat_288.x == 0.0f) || (mat_288.y != 0.0f);
    float l1_active_val = use_l1_a ? l1_alb.w : l0_alb.w;

    float  b_met     = l0_met;
    float  b_rough   = l0_rough;
    float3 b_albedo  = l0_alb_col;
    float  b_subsurf = l0_subsurf;
    float3 b_n_w     = l0_n_w;
    float  b_f0_p    = l0_f0_p;
    float  b_ao_raw  = l0_ao_raw;
    float  b_cav_a   = l0_cav_a;

    if (l1_active_val != 0.0f)
    {
#if !NV_GBUF_R2_SIMPLIFY_P2LYR
        float  l1_vcol_mul = cb_mat.Load<float4>(96u).z;
        float  l1_sub_bias = cb_mat.Load<float4>(128u).z;
        float  l1_f0_p     = cb_mat.Load<float4>(96u).x;
        float  l1_bump_sc  = cb_mat.Load<float4>(96u).y;
        float  l1_det_ao_s = cb_mat.Load<float4>(112u).w;
        float2 l1_ao_grz   = cb_mat.Load<float4>(128u).xy;
#else
        float  l1_vcol_mul = mat_96.z;
        float  l1_sub_bias = mat_128.z;
        float  l1_f0_p     = mat_96.x;
        float  l1_bump_sc  = mat_96.y;
        float  l1_det_ao_s = mat_112.w;
        float2 l1_ao_grz   = mat_128.xy;
#endif
        float3 l1_vcol   = ((mat_128.w - 1.0f) < 0.1000000015f) ? inp.col0.xyz : inp.col2.xyz;
        float2 l1_nrm_tx = nv_gbuf_bindless_tex2d(l1_nrm_s).Sample(smp_75, uv_l1).xy;
        float4 l1_mask   = nv_gbuf_bindless_tex2d(l1_mask_s).Sample(smp_67, uv_l1);
        float2 l1_spec   = nv_gbuf_bindless_tex2d(l1_spec_s).Sample(smp_67, uv_l1).xy;

        float4 l1_det_p2 = cb_mat.Load<float4>(448u);
        float3 l1_det_p3 = cb_mat.Load<float3>(464u);

        float  l1_inv_mw  = 1.0f - l1_mask.w;
        float  l1_cav_a   = mad(-mat_272.x, l1_inv_mw, 1.0f);
        float  l1_subsurf = saturate(saturate(l1_inv_mw - mat_272.x) + l1_sub_bias);
        float3 l1_alb_col = mad(l1_vcol_mul * l1_cav_a, mad(l1_alb.xyz, l1_vcol, -l1_alb.xyz), l1_alb.xyz);

        float2 l1_duv_base = nv_gbuf_r2_rot_uv(uv_l1, l1_det_p2.w);
        float2 l1_dn       = float2(0.0f, 0.0f);
        float  l1_det_h    = 0.5f;
        if (!(l1_det_p1.y == 24.0f && l1_det_p1.z == 24.0f))
        {
            float det_w     = (l1_det_p2.x < 0.0f) ? l1_mask.x : l1_det_p2.x;
            float det_slice = (l1_det_p2.y >= 0.0f)
                ? l1_det_p2.y
                : nv_gbuf_r2_unpack_detail_slice(cb_mat, 496u, l1_mask.y);

            float2 det_uv  = float2(l1_det_p1.y * inp.det_sc, l1_det_p1.z * inp.det_sc) * l1_duv_base;
            float  slice_r = round(trunc(det_slice));
            float3 det_rgb = nv_gbuf_sample_detail_array(t0, detail_arr_s, det_uv, slice_r, (l1_det_p2.z != 0.0f));
            l1_dn    = mad(det_rgb.xy, 2.0f, -1.0f) * (l1_det_p1.x * det_w);
            l1_det_h = mad(det_rgb.z - 0.5f, det_w, 0.5f);
        }

        float2 l1_bn  = mad(l1_nrm_tx, 2.0f, -1.0f);
        float  l1_wn2 = 2.0f - dot(l1_bn, l1_dn);
        float2 l1_cn  = mad(l1_nrm_tx - 0.5f, l1_wn2, l1_dn);
        float  l1_cz  = sqrt(max(9.999999747e-05f, 1.0f - dot(l1_cn, l1_cn)));
        float2 l1_sn  = (l1_bump_sc != 1.0f) ? (l1_bump_sc * l1_cn) : l1_cn;

        float3 l1_nw_raw = mad(inp.nrm_g, l1_cz, mad(t_l1, l1_sn.x, b_l1 * l1_sn.y));
        float3 l1_n_w    = nv_gbuf_normalize_zero_safe(l1_nw_raw);

        b_n_w = nv_gbuf_normalize_zero_safe(lerp(l0_n_w, l1_n_w, w1_nrm));

#if !NV_GBUF_R2_SIMPLIFY_P2LYR
        float3 neg_v_l1 = -nv_gbuf_normalize_zero_safe(inp.view_p);
#else
        float3 neg_v_l1 = neg_v_unit;
#endif
        float l0_alb_sc = cb_mat.Load<float>(384u);
        float l1_dao_k  = cb_mat.Load<float4>(480u).w;

        float r_lo_w   = saturate(mad(l1_det_h, -2.0f, 1.0f));
        float r_hi_w   = saturate(mad(l1_det_h,  2.0f, -1.0f)) * 0.5f;
        float l1_r0    = saturate(mad(r_hi_w, l1_det_p3.z, mad(l1_det_p3.y, r_lo_w, l1_spec.y)));
        float l1_rough = nv_gbuf_r2_grazing_rough(l1_r0, l1_ao_grz.y, l1_n_w, neg_v_l1);
        float l1_ao    = mad(l1_det_ao_s, mad(l1_dao_k, nv_gbuf_r2_overlay_delta(l1_mask.z, l1_det_h), l1_mask.z - 0.4941176474f), l1_ao_grz.x + 0.4941176474f);

        float l0_alb_g = mad(mad(saturate(l0_det_h), 2.0f, -1.0f), l0_alb_sc, 1.0f);
        float l1_alb_g = mad(mad(saturate(l1_det_h), 2.0f, -1.0f), l1_det_p3.x, 1.0f);
        float comb_g   = lerp(l0_alb_g, l1_alb_g, w1);

        b_albedo  = lerp(l0_alb_col, l1_alb_col, w1) * comb_g;
        b_met     = lerp(l0_met, l1_spec.x, w1);
        b_rough   = lerp(l0_rough, l1_rough, w1);
        b_subsurf = lerp(l0_subsurf, l1_subsurf, w1);
        b_f0_p    = lerp(l0_f0_p, l1_f0_p, w1);
        b_ao_raw  = lerp(l0_ao_raw, l1_ao, w1);
        b_cav_a   = lerp(l0_cav_a, l1_cav_a, w1);
    }

    // Stage 6: Procedural COLOR3 Rec.709-luminance tinting (BEFORE dirt overlay)
    b_albedo = nv_gbuf_r2_apply_color_luma_tint(
        b_albedo, inp.col3, b_cav_a, mat_32.x, mat_32.y);

    // Stage 7: Dirt / grunge overlay (raw UV1, optional 3-stop palette, optional overlay blend)
    float2 mat_224  = cb_mat.Load<float2>(224u); // .x=dirt_met_sub, .y=dirt_pal_en
    float4 dirt_tx  = nv_gbuf_bindless_tex2d(dirt_s).Sample(smp_75, inp.uv01.zw);
    float3 dirt_rgb = dirt_tx.xyz;

    if (mat_224.y != 0.0f)
    {
        float3 stops = cb_mat.Load<float3>(240u);
        dirt_rgb = nv_gbuf_r2_eval_palette_3stop(cb_pal_idx, cb_pal_col, pal_slot, dirt_rgb, stops);
    }

#if NV_GBUF_R2_SIMPLIFY_P2LYR
    float dirt_str = (dirt_wear_v < 1.0f) ? dirt_wear_v : cb_mat.Load<float>(192u);
#else
    float dirt_chk = ((cb_mat.Load<float4>(32u).z != 0.0f) || (cb_inst.Load<uint>(36u) != 0u))
        ? inp.inst_p.w
        : (float((cb_wear.Load<uint>(wear_off) >> 16) & 0xFFu) * kNvGbufInv255);
    float dirt_str;
    if (dirt_chk < 1.0f)
    {
        dirt_str = ((cb_mat.Load<float4>(32u).z != 0.0f) || (cb_inst.Load<uint>(36u) != 0u))
            ? inp.inst_p.w
            : (float((cb_wear.Load<uint>(wear_off) >> 16) & 0xFFu) * kNvGbufInv255);
    }
    else
    {
        dirt_str = cb_mat.Load<float>(192u);
    }
#endif

    float3 mat_196 = cb_mat.Load<float3>(196u); // .x=dirt_mode, .y=dirt_contrast, .z=dirt_ovl_en
    float  dirt_a  = nv_gbuf_r2_compute_dirt_alpha(dirt_tx.w, inp.col0.w, dirt_str, mat_196.x, mat_196.y);

    if (dirt_a != 0.0f)
    {
        float3 mat_208 = cb_mat.Load<float3>(208u); // .x=alb_str, .y=rough_add, .z=subsurf_atten
        float  alb_w   = mat_208.x * dirt_a;
        if (mat_196.z != 0.0f)
        {
            dirt_rgb = nv_gbuf_r2_apply_dirt_overlay(b_albedo, dirt_rgb, alb_w);
        }
        b_albedo   = lerp(b_albedo, dirt_rgb, alb_w);
        b_rough    = saturate(mad(mat_208.y, dirt_a, b_rough));
        b_met      = saturate(mad(-mat_224.x, dirt_a, b_met));
        b_subsurf *= mad(-mat_208.z, dirt_a, 1.0f);
    }

    // Stage 8: Schlick distance AO ramp, world wetness, 2x2 quad subsurface flag, specular AA
    float4 dist_01 = cb_frame.Load<float4>(304u); // .x=near, .y=far, .z=min, .w=max
    float2 dist_kp = cb_frame.Load<float2>(320u); // .x=k, .y=pivot
    float  dist_t  = saturate((inp.sv_pos.w - dist_01.z) * nv_gbuf_rcp_posinf(dist_01.w - dist_01.z));
    float  dist_w  = nv_gbuf_schlick_gain(dist_t, dist_kp.x, dist_kp.y);
    float  ao_scl  = mad(dist_01.y - dist_01.x, dist_w, dist_01.x) * (b_ao_raw - 0.4941176474f);

    float  inst_wet_occ = 1.0f - cb_inst.Load<float>(0u);
    float2 cam_origin   = cb_world.Load<float2>(192u);
    uint   env_p504     = cb_env.Load<uint>(504u);
    float  wet_uv_scale = cb_env.Load<float>(536u);
    float  env_dry_base = cb_env.Load<float>(352u);

    float wet_bias_unused = 0.0f;
    float world_wet = nv_gbuf_sample_world_wetness(
        t0, cb_env, env_p504, wet_uv_scale, inp.view_p.xy - cam_origin, inst_wet_occ, inp.nrm_g.z, wet_bias_unused);

    float dry_atten = saturate(mad(-10.0f, world_wet, 1.0f));
    float wetness   = clamp(mad(-dry_atten, env_dry_base, world_wet), -1.0f, 1.0f);

    float dither_ign = nv_gbuf_ign(inp.sv_pos.xy, frame_idx, 19u);

    float gbuf0_a, gbuf2_a;
    nv_gbuf_r2_pack_subsurf_quad(b_subsurf, gbuf0_a, gbuf2_a);

    float final_rough = nv_gbuf_apply_specular_aa(b_n_w, b_rough, mat_272.z, cb_frame);

    // Stage 9: Pack 5-RTV GBuffer outputs
#if !NV_GBUF_R2_SIMPLIFY_P2LYR
    float3 neg_v_ao = -nv_gbuf_normalize_zero_safe(inp.view_p);
#else
    float3 neg_v_ao = neg_v_unit;
#endif
    float ndotv_g   = mad(inp.nrm_g.z, neg_v_ao.z, mad(inp.nrm_g.x, neg_v_ao.x, nv_gbuf_mul_zero_safe(inp.nrm_g.y, neg_v_ao.y)));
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
