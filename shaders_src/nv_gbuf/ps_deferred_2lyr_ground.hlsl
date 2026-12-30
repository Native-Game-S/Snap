// Clean-room HLSL implementation of standard_2lyr_ground:PS_DeferredTextured_4dbafe93
// Round 3 Group 1 (R3-U3, 1 unique = 2 original alias keys, reusing R1 + R2 common modules):
//   - f9402f0645cea5011b15a9190b7fa91b (standard_2lyr_ground:PS_DeferredTextured_4dbafe93_Wrapped)
//   - 679dfa6281866cdddb80cf841d820546 (byte-identical alias, PS_MirrorReflectionDeferredTextured_5cbcacdf_Wrapped)
//   4060 Ti 0.1.3b 09_s02 #41 overall GFX PSO = 0.087 ms/f (6.0 draws/f);
//   RX_08b_mov = 0.027 ms/f (8.3 draws/f), RX_b4_lanto = 0.017 ms/f.
//
// 5-RTV Two-Layer Ground Deferred GBuffer PBR Material PS (SV_Target0..4, 0 static samplers, 0 discards):
//   1. Shares identical 15-element tightly packed ISG1, 5-RTV OSG1, paired VS (2bf203159351),
//      11-slot bindless material texture table (t0[86] + ud[23]), L0/L1 PBR blend, and dirt overlay
//      with frozen R1 U15 (standard_2lyr).
//   2. Replaces U15's palette + world-wetness stage with R2's shared nv_gbuf_r2_eval_ground_puddle_wetness
//      (road puddle mask t0[131], noise t0[133], world wet/puddle t0[98], road ID 4785 curb attenuation,
//      COLOR1.w vertex puddle channel, instance wet/dry override).
//   3. Zero edits to frozen R1/R2 shaders or shared headers (nv_gbuf_common.hlsli / nv_gbuf_r2_common.hlsli).
//
// Simplification (NV_GBUF_R3_SIMPLIFY_2LGND=1, independently revertible):
//   - Merges 11 scalar bindless descriptor loads (+0,+8..+44) into 3 uint4 loads (-8 rawLd),
//     deduplicates l1_albedo_s Texture2D.Sample (-1 real dynamic texture fetch), deduplicates
//     cb_wear & cb_mat reloads, reuses normalized view_p across L0/L1/AO, hoists all CBV/sampler
//     handles, eliminates 16 WaveReadLaneFirst ops, and uses hardware DerivCoarseX/Y.

#include "nv_gbuf_r2_common.hlsli"

#ifndef NV_GBUF_R3_SIMPLIFY_2LGND
#define NV_GBUF_R3_SIMPLIFY_2LGND 1
#endif

// Tightly packed ISG1 matching Oracle & real upstream VS (2bf203159351ca3f9ca75d1291ee048a):
//   r0: SV_Position.xyzw   r1: COLOR0.xyzw     r2: COLOR1.xyzw (xy=blend/nrm, w=vtx_puddle_ch)
//   r3: COLOR2.xyzw        r4: TEXCOORD0.xyzw  r5: TEXCOORD1.xyz (unused) + TEXCOORD9.w
//   r6: TEXCOORD3.xyz      r7: TEXCOORD4.xyz   r8: TEXCOORD5.xyz   r9: TEXCOORD6.xyz
//   r10: TEXCOORD7.xyz     r11: TEXCOORD8.xyz  r12: TEXCOORD19.xyzw
//   r13: SV_IsFrontFace.x (unused)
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
    uint   fface  : SV_IsFrontFace;
};

struct PSOutput
{
    float4 gbuf0 : SV_Target0; // diffuse albedo RGB + subtype tag byte (0, 5, 26, or 27)/255
    float4 gbuf1 : SV_Target1; // smoothness + 12+12-bit octahedral normal (3x UNORM8)
    float4 gbuf2 : SV_Target2; // dual-sqrt F0/specular RGB + subsurface / tag payload
    float4 gbuf3 : SV_Target3; // dithered distance-scaled AO + ground puddle wetness + material IDs (u8x2)
    float2 gbuf4 : SV_Target4; // screen-space motion vector XY
};

PSOutput PS_DeferredTextured_2LyrGround(PSInput inp)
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
#if NV_GBUF_R3_SIMPLIFY_2LGND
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

    // Instance metadata -> wear/dirt table offset
    uint mat_ids  = cb_inst.Load<uint>(20u);
    uint obj_m0   = cb_obj_meta.Load<uint>(mat_ids * 48u + 12u);
    uint wear_off = (obj_m0 >> 16) << 5;

    // Shared material CB parameters (standard_2lyr_ground layout: no palette, +ground puddle fields)
    float2 mat_16  = cb_mat.Load<float2>(16u);  // .x=l0_vcol_mul, .y=l0_uv_sel
    float4 mat_48  = cb_mat.Load<float4>(48u);  // .x=l0_sub_bias, .y=l0_vcol_sel, .z=l0_sub_id, .w=l1_f0_scale_p
    float4 mat_64  = cb_mat.Load<float4>(64u);  // .x=l1_bump_sc, .y=l1_vcol_mul, .z=l1_uv_sel
    float4 mat_80  = cb_mat.Load<float4>(80u);  // .x=l1_uv_sx, .y=l1_uv_sy, .w=l1_det_ao_sc
    float4 mat_96  = cb_mat.Load<float4>(96u);  // .x=l1_ao_base, .y=l1_graz, .z=l1_sub_bias, .w=l1_vcol_sel
    float3 mat_112 = cb_mat.Load<float3>(112u); // .x=l1_sub_id, .y=bmask_uv_sel, .z=bmask_inv
    float4 mat_128 = cb_mat.Load<float4>(128u); // blend mask channel weights
    float4 mat_144 = cb_mat.Load<float4>(144u); // .x=contrast, .y=wear_mode, .z=wear_max, .w=blend_bias
    uint3  mat_228 = cb_mat.Load<uint3>(228u);  // .x=puddle_noise_sc(f32), .y=mat_puddle_id(u32), .z=sub_thresh(f32)
    float  puddle_noise_sc = asfloat(mat_228.x);
    uint   mat_puddle_id   = mat_228.y;
    float  sub_thresh      = asfloat(mat_228.z);
    float2 mat_256 = cb_mat.Load<float2>(256u); // .x=l1_alpha_blend_dis, .y=l1_alt_active_mode

    // UV & tangent basis selection for L0, L1, and blend mask
    bool   l0_uv0 = (asuint(mat_16.y) == 0x3F800000u);
    float2 uv_l0  = l0_uv0 ? inp.uv01.xy : inp.uv01.zw;
    float3 t_l0   = l0_uv0 ? inp.tan0    : inp.tan1;
    float3 b_l0   = l0_uv0 ? inp.bitan0  : inp.bitan1;

    bool   l1_uv0    = (asuint(mat_64.z) == 0x3F800000u);
    float2 uv_l1_raw = l1_uv0 ? inp.uv01.xy : inp.uv01.zw;
    float3 t_l1      = l1_uv0 ? inp.tan0    : inp.tan1;
    float3 b_l1      = l1_uv0 ? inp.bitan0  : inp.bitan1;
    float2 uv_l1     = float2(mat_80.x * uv_l1_raw.x, mad(-mat_80.y, 1.0f - uv_l1_raw.y, 1.0f));

    bool   bm_uv0 = (asuint(mat_112.y) == 0x3F800000u);
    float2 uv_bm  = bm_uv0 ? inp.uv01.xy : inp.uv01.zw;

    uint l0_sub_id = uint(mat_48.z);
    uint l1_sub_id = uint(mat_112.x);

    SamplerState smp_67 = nv_gbuf_heap_sampler(67u);
    SamplerState smp_75 = nv_gbuf_heap_sampler(75u);

#if NV_GBUF_R3_SIMPLIFY_2LGND
    float3 neg_v_unit = -nv_gbuf_normalize_zero_safe(inp.view_p);
#endif

    // Stage 2: Wear table & 2-layer blend weight calculation
    uint  wear_word = cb_wear.Load<uint>(wear_off);
    float wear_a    = float(wear_word >> 24) * kNvGbufInv255;

    float4 bm_w = mat_128;
    if (asuint(mat_144.y) == 0x3F800000u && wear_a < 1.0f)
    {
        bm_w.z = wear_a;
    }

#if !NV_GBUF_R3_SIMPLIFY_2LGND
    uint  wear_word2 = cb_wear.Load<uint>(wear_off);
    float wear_a2    = float(wear_word2 >> 24) * kNvGbufInv255;
    float wear_b3    = float(wear_word2 >> 24) * 0.01176470611f;
#else
    uint  wear_word2 = wear_word;
    float wear_a2    = wear_a;
    float wear_b3    = float(wear_word >> 24) * 0.01176470611f;
#endif

    float4 bm_tx      = nv_gbuf_bindless_tex2d(blend_mask_s).Sample(smp_67, uv_bm);
    float  bm_dot     = mad(bm_w.z, bm_tx.z, mad(bm_w.w, bm_tx.w, mad(bm_w.x, bm_tx.x, bm_w.y * bm_tx.y)));
    float  bm_val     = (mat_112.z != 0.0f) ? (1.0f - bm_dot) : bm_dot;
    float  h_raw      = saturate(mad(bm_val, inp.col1.x, inp.col1.x));
    float  inv_c2     = rcp(max(0.001000000047f, mat_144.x * mat_144.x));
    float  h_s        = saturate(h_raw * rcp(max(0.01f, mad(1.0f - inv_c2, h_raw, inv_c2))));
    float  wear_scale = ((wear_a2 + mat_144.y) < 1.0f) ? wear_a2 : min(mat_144.z, wear_b3);
    float  w1_0       = saturate(mad(h_s, wear_scale, mat_144.w));

    // Deduplicate l1_albedo_s Sample when simplified (Oracle samples it twice at identical uv_l1/smp_75)
#if NV_GBUF_R3_SIMPLIFY_2LGND
    float4 l1_alb = nv_gbuf_bindless_tex2d(l1_albedo_s).Sample(smp_75, uv_l1);
    float  w1     = (mat_256.x != 0.0f) ? w1_0 : (w1_0 * l1_alb.w);
#else
    float w1 = w1_0;
    if (mat_256.x == 0.0f)
    {
        w1 *= nv_gbuf_bindless_tex2d(l1_albedo_s).Sample(smp_75, uv_l1).w;
    }
#endif
    float w1_nrm = max(0.0f, w1 - inp.col1.y);

    // Stage 3: Layer 0 evaluation (guarded by l0_alb.w != 0)
    float4 l0_alb    = nv_gbuf_bindless_tex2d(l0_albedo_s).Sample(smp_75, uv_l0);
    float3 l0_det_p1 = cb_mat.Load<float3>(324u);
    float3 l1_det_p1 = cb_mat.Load<float3>(404u);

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
        float3 l0_vcol   = ((mat_48.y - 1.0f) < 0.1000000015f) ? inp.col0.xyz : inp.col2.xyz;
        float4 l0_mask   = nv_gbuf_bindless_tex2d(l0_mask_s).Sample(smp_67, uv_l0);
        float2 l0_nrm_tx = nv_gbuf_bindless_tex2d(l0_nrm_s).Sample(smp_75, uv_l0).xy;
        float2 l0_spec   = nv_gbuf_bindless_tex2d(l0_spec_s).Sample(smp_67, uv_l0).xy;

#if !NV_GBUF_R3_SIMPLIFY_2LGND
        float  l0_sub_bias = cb_mat.Load<float>(48u);
#else
        float  l0_sub_bias = mat_48.x;
#endif
        float4 l0_det_p2   = cb_mat.Load<float4>(336u);

        float l0_inv_mw = 1.0f - l0_mask.w;
        float l0_cav_a  = mad(-sub_thresh, l0_inv_mw, 1.0f);
        l0_subsurf      = saturate(saturate(l0_inv_mw - sub_thresh) + l0_sub_bias);
        l0_alb_col      = mad(mat_16.x * l0_cav_a, mad(l0_alb.xyz, l0_vcol, -l0_alb.xyz), l0_alb.xyz);

        float2 l0_duv_base = nv_gbuf_r2_rot_uv(uv_l0, l0_det_p2.w);
        float2 l0_dn       = float2(0.0f, 0.0f);
        l0_det_h           = 0.5f;
        if (!(l0_det_p1.y == 24.0f && l0_det_p1.z == 24.0f))
        {
            float det_w = (l0_det_p2.x < 0.0f) ? l0_mask.x : l0_det_p2.x;
            float det_slice = (l0_det_p2.y >= 0.0f)
                ? l0_det_p2.y
                : nv_gbuf_r2_unpack_detail_slice(cb_mat, 384u, l0_mask.y);

            float2 det_uv  = float2(l0_det_p1.y * inp.det_sc, l0_det_p1.z * inp.det_sc) * l0_duv_base;
            float  slice_r = round(trunc(det_slice));
            float3 det_rgb = nv_gbuf_sample_detail_array(t0, detail_arr_s, det_uv, slice_r, (l0_det_p2.z != 0.0f));
            l0_dn    = mad(det_rgb.xy, 2.0f, -1.0f) * (l0_det_p1.x * det_w);
            l0_det_h = mad(det_rgb.z - 0.5f, det_w, 0.5f);
        }

        float2 l0_bn    = mad(l0_nrm_tx, 2.0f, -1.0f);
        float  l0_wn2   = 2.0f - dot(l0_bn, l0_dn);
        float2 l0_cn    = mad(l0_nrm_tx - 0.5f, l0_wn2, l0_dn);
        float  l0_cz    = sqrt(max(9.999999747e-05f, 1.0f - dot(l0_cn, l0_cn)));
        float2 l0_m8    = cb_mat.Load<float2>(8u); // .x=f0_scale_p, .y=bump_sc
        float2 l0_sn    = (l0_m8.y != 1.0f) ? (l0_m8.y * l0_cn) : l0_cn;

        float3 l0_nw_raw = mad(inp.nrm_g, l0_cz, mad(t_l0, l0_sn.x, b_l0 * l0_sn.y));
        l0_n_w = nv_gbuf_normalize_zero_safe(l0_nw_raw);

#if !NV_GBUF_R3_SIMPLIFY_2LGND
        float3 neg_v_l0 = -nv_gbuf_normalize_zero_safe(inp.view_p);
#else
        float3 neg_v_l0 = neg_v_unit;
#endif
        float2 l0_dr     = cb_mat.Load<float2>(356u); // .x=r_lo, .y=r_hi
        float3 l0_m36    = cb_mat.Load<float3>(36u);  // .x=det_ao_sc, .y=ao_base, .z=graz_boost
        float  l0_dao_k  = cb_mat.Load<float4>(368u).w;

        float r_lo_w = saturate(mad(l0_det_h, -2.0f, 1.0f));
        float r_hi_w = saturate(mad(l0_det_h,  2.0f, -1.0f)) * 0.5f;
        float r0     = saturate(mad(r_hi_w, l0_dr.y, mad(l0_dr.x, r_lo_w, l0_spec.y)));

        l0_rough   = nv_gbuf_r2_grazing_rough(r0, l0_m36.z, l0_n_w, neg_v_l0);
        l0_ao_raw  = mad(l0_m36.x, mad(l0_dao_k, nv_gbuf_r2_overlay_delta(l0_mask.z, l0_det_h), l0_mask.z - 0.4941176474f), l0_m36.y + 0.4941176474f);
        l0_met     = l0_spec.x;
        l0_sid_out = l0_sub_id;
        l0_mask_w  = l0_mask.w;
        l0_f0_p    = l0_m8.x;
    }

    // Stage 4: Layer 1 evaluation & blend with Layer 0
#if !NV_GBUF_R3_SIMPLIFY_2LGND
    float4 l1_alb = nv_gbuf_bindless_tex2d(l1_albedo_s).Sample(smp_75, uv_l1);
#endif
    bool  use_l1_a      = (mat_256.x == 0.0f) || (mat_256.y != 0.0f);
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
#if !NV_GBUF_R3_SIMPLIFY_2LGND
        float  l1_vcol_mul = cb_mat.Load<float4>(64u).y;
        float  l1_sub_bias = cb_mat.Load<float4>(96u).z;
        float  l1_f0_p     = cb_mat.Load<float4>(48u).w;
        float  l1_bump_sc  = cb_mat.Load<float4>(64u).x;
        float  l1_det_ao_s = cb_mat.Load<float4>(80u).w;
        float2 l1_ao_grz   = cb_mat.Load<float4>(96u).xy;
#else
        float  l1_vcol_mul = mat_64.y;
        float  l1_sub_bias = mat_96.z;
        float  l1_f0_p     = mat_48.w;
        float  l1_bump_sc  = mat_64.x;
        float  l1_det_ao_s = mat_80.w;
        float2 l1_ao_grz   = mat_96.xy;
#endif
        float3 l1_vcol   = ((mat_96.w - 1.0f) < 0.1000000015f) ? inp.col0.xyz : inp.col2.xyz;
        float2 l1_nrm_tx = nv_gbuf_bindless_tex2d(l1_nrm_s).Sample(smp_75, uv_l1).xy;
        float4 l1_mask   = nv_gbuf_bindless_tex2d(l1_mask_s).Sample(smp_67, uv_l1);
        float2 l1_spec   = nv_gbuf_bindless_tex2d(l1_spec_s).Sample(smp_67, uv_l1).xy;

        float4 l1_det_p2 = cb_mat.Load<float4>(416u);
        float3 l1_det_p3 = cb_mat.Load<float3>(432u);

        float  l1_inv_mw  = 1.0f - l1_mask.w;
        float  l1_cav_a   = mad(-sub_thresh, l1_inv_mw, 1.0f);
        float  l1_subsurf = saturate(saturate(l1_inv_mw - sub_thresh) + l1_sub_bias);
        float3 l1_alb_col = mad(l1_vcol_mul * l1_cav_a, mad(l1_alb.xyz, l1_vcol, -l1_alb.xyz), l1_alb.xyz);

        float2 l1_duv_base = nv_gbuf_r2_rot_uv(uv_l1, l1_det_p2.w);
        float2 l1_dn       = float2(0.0f, 0.0f);
        float  l1_det_h    = 0.5f;
        if (!(l1_det_p1.y == 24.0f && l1_det_p1.z == 24.0f))
        {
            float det_w = (l1_det_p2.x < 0.0f) ? l1_mask.x : l1_det_p2.x;
            float det_slice = (l1_det_p2.y >= 0.0f)
                ? l1_det_p2.y
                : nv_gbuf_r2_unpack_detail_slice(cb_mat, 464u, l1_mask.y);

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

#if !NV_GBUF_R3_SIMPLIFY_2LGND
        float3 neg_v_l1 = -nv_gbuf_normalize_zero_safe(inp.view_p);
#else
        float3 neg_v_l1 = neg_v_unit;
#endif
        float l0_alb_sc = cb_mat.Load<float>(352u);
        float l1_dao_k  = cb_mat.Load<float4>(448u).w;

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
        b_mask_w  = lerp(l0_mask_w, l1_mask.w, w1);
        b_f0_p    = lerp(l0_f0_p, l1_f0_p, w1);
        b_ao_raw  = lerp(l0_ao_raw, l1_ao, w1);
        b_sub_id  = (w1 > 0.5f) ? l1_sub_id : l0_sid_out;
    }

    // Stage 5: Dirt / grunge overlay (no palette pass; mat_208.z = puddle_vtx_scale)
    float3 mat_192 = cb_mat.Load<float3>(192u); // .x=dirt_met_sub, .y=uv_sx, .z=uv_sy
    float3 mat_208 = cb_mat.Load<float3>(208u); // .x=uv_ox, .y=uv_oy, .z=puddle_vtx_scale
    float2 dirt_uv = float2(
        mad(mat_192.y, inp.uv01.z, mat_208.x),
        mad(-mat_192.z, 1.0f - inp.uv01.w, 1.0f) + mat_208.y);
    float4 dirt_tx  = nv_gbuf_bindless_tex2d(dirt_s).Sample(smp_75, dirt_uv);
    float3 dirt_rgb = dirt_tx.xyz;

    float  dirt_wear = float((wear_word2 >> 16) & 0xFFu) * kNvGbufInv255;
    float  dirt_str  = (dirt_wear < 1.0f) ? dirt_wear : cb_mat.Load<float>(160u);
    float3 mat_164   = cb_mat.Load<float3>(164u); // .x=mode, .y=contrast, .z=overlay_en
    float  dirt_a    = nv_gbuf_r2_compute_dirt_alpha(dirt_tx.w, inp.col0.w, dirt_str, mat_164.x, mat_164.y);

    if (dirt_a != 0.0f)
    {
        float3 mat_176 = cb_mat.Load<float3>(176u); // .x=alb_str, .y=rough_add, .z=subsurf_atten
        float  alb_w   = mat_176.x * dirt_a;
        if (mat_164.z != 0.0f)
        {
            dirt_rgb = nv_gbuf_r2_apply_dirt_overlay(b_albedo, dirt_rgb, alb_w);
        }
        b_albedo   = lerp(b_albedo, dirt_rgb, alb_w);
        b_rough    = saturate(mad(mat_176.y, dirt_a, b_rough));
        b_met      = saturate(mad(-mat_192.x, dirt_a, b_met));
        b_subsurf *= mad(-mat_176.z, dirt_a, 1.0f);
        b_mask_w  *= (1.0f - dirt_a);
    }

    // Stage 6: Schlick distance AO ramp, ground puddle wetness (direct reuse of R2 helper), subtype tag, SpecAA
    float4 dist_01 = cb_frame.Load<float4>(304u); // .x=near, .y=far, .z=min, .w=max
    float2 dist_kp = cb_frame.Load<float2>(320u); // .x=k, .y=pivot
    float  dist_t  = saturate((inp.sv_pos.w - dist_01.z) * nv_gbuf_rcp_posinf(dist_01.w - dist_01.z));
    float  dist_w  = nv_gbuf_schlick_gain(dist_t, dist_kp.x, dist_kp.y);
    float  ao_scl  = mad(dist_01.y - dist_01.x, dist_w, dist_01.x) * (b_ao_raw - 0.4941176474f);

    float2 cam_origin = cb_world.Load<float2>(192u);
    float  wetness    = nv_gbuf_r2_eval_ground_puddle_wetness(
        t0, cb_env, cb_inst, inp.view_p.xy - cam_origin, inp.nrm_g.z, b_n_w.z,
        b_ao_raw, mat_puddle_id, puddle_noise_sc, mat_208.z, inp.col1.w);

    uint  frame_idx  = cb_frame.Load<uint>(1520u);
    float dither_ign = nv_gbuf_ign(inp.sv_pos.xy, frame_idx, 19u);

    // Helper-lane-aware 2x2 quad subtype tag packing
    uint  sub_id_eff = (b_mask_w > 0.5f) ? b_sub_id : 0u;
    float gbuf0_a, gbuf2_a;
    nv_gbuf_pack_subtype_tag(b_subsurf, sub_id_eff, dither_ign, gbuf0_a, gbuf2_a);

    // Coarse-derivative specular AA
    float spec_aa_str = cb_mat.Load<float>(248u);
    float final_rough = nv_gbuf_apply_specular_aa(b_n_w, b_rough, spec_aa_str, cb_frame);

    // Stage 7: Pack 5-RTV GBuffer outputs
#if !NV_GBUF_R3_SIMPLIFY_2LGND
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
