// Clean-room HLSL implementation of standard_dirt:PS_DeferredTextured_c5fd36bb
// Unit 8: 935e03a9f29c97024764c9310426d0ca (#3 hottest GBuffer 6RTV material PS, 7/9 scenes,
//         NV_S06=0.457/0.350ms, RX_mov=0.259ms, 777 calls)
//
// 5-RTV Deferred GBuffer PBR + Dynamic Dirt Layer PS (SV_Target0..4):
//   1. Root-uniform 6-texture bindless fetch (t0[86] + ud[23]):
//      albedo(+0), mask(+4), dirt(+12), detail_arr(+16), spec(+20), normal(+24).
//   2. FP16-rounded TBN basis + rain-blocker occlusion (s0 cmp / s1 linear).
//   3. Detail Texture2DArray (1-tap or stochastic 2-tap SampleGrad) + whiteout normal blend.
//   4. sRGB tint + cavity vertex-color blend + grazing Fresnel roughness.
//   5. Dynamic dirt layer system:
//      - Flipped-V dirt UV transform from TEXCOORD0.zw & dirt texture sampling;
//      - Per-entity dirt instance lookup (t0[89][mat_ids*48+12]) -> dynamic dirt level
//        (t0[14]) + optional 3-stop Rec.709-luma palette recoloring (t0[35] -> t0[51]);
//      - Optional sharpened coverage mask (COLOR0.a * dirt.a) + Photoshop Overlay desaturation
//        blend + dirt modulation of albedo, roughness, metallic, subsurface, and tag mask.
//   6. World/instance wetness, Schlick distance AO ramp, helper-lane-aware quad subtype tag,
//      coarse-derivative specular AA, and 5-RTV GBuffer packing.
//
// Simplification (NV_GBUF_SIMPLIFY_DIRT=1, independently revertible):
//   - Merges 6 scalar bindless material descriptor loads at t0[86] (+0,+4,+12,+16,+20,+24) into
//     uint4 + uint3 (2 loads), merges cb_frame[304..308] into float2, merges conditional cb_mat[20]
//     into the contiguous float4 cb_mat[16] load, deduplicates cb_env[504], hoists all CBV/sampler
//     heap handles, eliminates 6 WaveReadLaneFirst calls on draw-uniform ud[23], and uses native
//     hardware DerivCoarseX/Y instead of software quadReadLaneAt.

#include "nv_gbuf_common.hlsli"

#ifndef NV_GBUF_SIMPLIFY_DIRT
#define NV_GBUF_SIMPLIFY_DIRT 1
#endif

SamplerComparisonState g_samp_rain_cmp : register(s0, space0);
SamplerState           g_samp_rain_lin : register(s1, space0);

// Tightly packed ISG1 matching Oracle & upstream VS (0ad024c123d3):
//   r0: SV_Position.xyzw  r1: COLOR0.xyzw     r2: COLOR1.xyzw
//   r3: TEXCOORD0.xyzw    r4: TEXCOORD1.xyzw (reads .xyz only; reserves r4.w so DXC packs TEXCOORD9 at r6.w)
//   r5: TEXCOORD4.xyzw    r6: TEXCOORD3.xyz + TEXCOORD9.w     r7: TEXCOORD10.xyzw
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

PSOutput PS_DeferredTextured_StandardDirt(PSInput inp)
{
    const uint t0 = g_rage_table_base_bytes.x;
    const uint t1 = g_rage_table_base_bytes.y;
    const uint t2 = g_rage_table_base_bytes.z;
    const uint mat_desc_off = g_rage_inline_4.w; // ud[23]

    // Hoisted CBV handles
    ByteAddressBuffer cb_mat_desc  = rage_raw_srv(t0, 86u); // +2752
    ByteAddressBuffer cb_dirt_inst = rage_raw_srv(t0, 89u); // +2848
    ByteAddressBuffer cb_dirt_lvl  = rage_raw_srv(t0, 14u); // +448
    ByteAddressBuffer cb_env       = rage_raw_srv(t0, 50u); // +1600
    ByteAddressBuffer cb_frame     = rage_raw_srv(t0, 55u); // +1760
    ByteAddressBuffer cb_inst      = rage_raw_srv(t1, 1u);  // +32
    ByteAddressBuffer cb_cam       = rage_raw_srv(t1, 3u);  // +96
    RageCBV cb_world     = rage_cbv(t1, 5u);  // +160
    RageCBV cb_mat       = rage_cbv(t2, 0u);  // +0

    // Stage 1: Fetch 6 bindless material texture heap slots (draw-uniform via ud[23])
#if NV_GBUF_SIMPLIFY_DIRT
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

    // Per-instance material IDs & dirt instance table lookup
    uint  mat_ids       = cb_inst.Load<uint>(20u);
    uint2 dirt_inst_rec = cb_dirt_inst.Load<uint2>((mat_ids * 48u) | 12u);
    uint  dirt_lvl_idx  = dirt_inst_rec.x >> 16;
    uint  dirt_pal_slot = dirt_inst_rec.y & 0xFFFFu;

    // Stage 2: Rain-blocker occlusion
    uint2 env_532      = cb_env.Load<uint2>(532u);
    uint  env_flags    = env_532.x;
    float wet_uv_scale = asfloat(env_532.y);
    uint  env_p504     = cb_env.Load<uint>(504u);

    float rain_occ = nv_gbuf_eval_rain_occlusion(
        t0, cb_env, env_flags, env_p504, rel_world, g_samp_rain_cmp, g_samp_rain_lin);

    // Stage 3: Material parameters & base/dirt texture sampling
    float4 mat_32  = cb_mat.Load<float4>(32u);  // dirt UV: .xy=scale, .zw=bias
    float4 mat_48  = cb_mat.Load<float4>(48u);  // .x=dirt_r_add, .y=dirt_ss_att, .z=dirt_met_sub, .w=dirt_ovl
    float4 mat_96  = cb_mat.Load<float4>(96u);  // .x=dry_scale, .y=graz_boost, .z=tag_id, .w=f0_scale
    float  ss_bias = cb_mat.Load<float>(112u);
    float  bump_sc = cb_mat.Load<float>(188u);
    float2 mat_232 = cb_mat.Load<float2>(232u); // .x=subsurf_thresh, .y=tint_blend
    float3 det_p1  = cb_mat.Load<float3>(260u); // .x=det_bump, .y=det_uv_x, .z=det_uv_y
    float4 det_p2  = cb_mat.Load<float4>(272u); // .x=det_w_ovr, .y=det_slice_ovr, .z=stoch, .w=uv_rot_deg
    float3 det_p3  = cb_mat.Load<float3>(288u); // .x=det_alb_sc, .y=det_r_lo, .z=det_r_hi

    SamplerState smp_67 = nv_gbuf_heap_sampler(67u);
    SamplerState smp_82 = nv_gbuf_heap_sampler(82u);
    SamplerState smp_75 = nv_gbuf_heap_sampler(75u);

    float2 dirt_uv = float2(
        mad(mat_32.x, inp.uv01.z, mat_32.z),
        mat_32.w + mad(-mat_32.y, 1.0f - inp.uv01.w, 1.0f));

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
    float subsurf_v  = saturate(ss_bias + saturate(inv_mask_w - mat_232.x));
    float cavity_a   = mat_232.x * inv_mask_w;
    float cavity_inv = mad(-inv_mask_w, mat_232.x, 1.0f);

    float2 det_uv_base = inp.uv01.xy;
    if (asuint(det_p2.w) != 0u)
    {
        float rot_s, rot_c;
        nv_gbuf_sincos_turns(det_p2.w * 0.002777777612f, rot_s, rot_c);
        det_uv_base = float2(
            mad(rot_c, inp.uv01.x, -(rot_s * inp.uv01.y)),
            mad(rot_c, inp.uv01.y,   rot_s * inp.uv01.x));
    }

    // Stage 4: Optional detail Texture2DArray (skip when det_uv_scale == (24, 24))
    float2 det_s_xy = float2(0.0f, 0.0f);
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
            uint3 lut = cb_mat.Load<uint3>(320u);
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

        det_h    = mad(det_rgb.z - 0.5f, det_w, 0.5f);
        det_s_xy = (det_rgb.xy * 2.0f - 1.0f) * (det_p1.x * det_w);
    }

    // Stage 5: Base normal map + whiteout detail normal blend + world transform
    float2 nrm_tx   = nv_gbuf_bindless_tex2d(normal_s).Sample(smp_75, inp.uv01.xy).xy;
    float2 base_n   = mad(nrm_tx, 2.0f, -1.0f);
    float  wn_k     = (2.0f - dot(base_n, det_s_xy)) * 0.5f;
    float2 comb_n   = mad(wn_k, base_n, det_s_xy);
    float  comb_z   = sqrt(max(9.999999747e-05f, 1.0f - dot(comb_n, comb_n)));
    float2 scaled_n = (bump_sc != 1.0f) ? (bump_sc * comb_n) : comb_n;

    float3 n_world_raw = mad(t_unit, scaled_n.x, mad(b_unit, scaled_n.y, n_unit * comb_z));
    float3 n_w         = nv_gbuf_normalize_zero_safe(n_world_raw);

    // Stage 6: Detail roughness / albedo / tint & grazing Fresnel roughness
    float3 tint_lin = nv_gbuf_srgb_to_linear(cb_mat.Load<float3>(240u));
    float  det_ao_k = cb_mat.Load<float4>(304u).w;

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
    float cav_ss = mad(mat_232.y, (cav_2 * cav_2) * mad(cav_2, -2.0f, 3.0f) - cavity_inv, cavity_inv);
    float cav_t  = saturate((0.5f - cavity_a) * 2.0f);
    float tint_w = mat_232.y * ((cav_t * cav_t) * mad(cav_t, -2.0f, 3.0f));

    float3 vcol_mod   = mad(cav_ss, inp.col1.xyz - 1.0f, 1.0f);
    float3 tint_col   = lerp(vcol_mod, tint_lin, tint_w);
    float3 base_alb_0 = (albedo_tx * alb_det) * tint_col;

    // View direction & grazing Fresnel: (1 - dot(N, -V))^10
    float  v_rlen    = rsqrt(dot(cam.view_pos, cam.view_pos));
    float3 neg_vdir  = nv_gbuf_mul_zero_safe3(cam.view_pos, -v_rlen);
    float  ndotv_w   = mad(n_w.z, neg_vdir.z, mad(n_w.x, neg_vdir.x, nv_gbuf_mul_zero_safe(n_w.y, neg_vdir.y)));
    float  fr1       = saturate(1.0f - ndotv_w);
    float  fr2       = fr1 * fr1;
    float  fr4       = fr2 * fr2;
    float  fr10      = (fr4 * fr4) * fr2;
    float  rough_grz = mad(fr10, mad(mat_96.y + 1.0f, rough_0, -rough_0), rough_0);

    // Stage 7: Dynamic dirt palette recoloring, coverage mask, and optional overlay blend
    float2 mat_64   = cb_mat.Load<float2>(64u); // .x=dirt_col_strength, .y=dirt_palette_en
    float3 dirt_col = dirt_tx.xyz;
    if (mat_64.y != 0.0f)
    {
        int pal_id = asint(rage_raw_srv(t0, 35u).Load<uint>(dirt_pal_slot << 3));
        if (pal_id >= 0)
        {
            ByteAddressBuffer cb_pal = rage_raw_srv(t0, 51u);
            float3 stops = cb_mat.Load<float3>(80u);
            float  dluma = mad(0.07209999859f, dirt_tx.z, mad(0.212500006f, dirt_tx.x, 0.7153999805f * dirt_tx.y));
            uint   poff  = uint(pal_id) * 36u;
            float3 c0    = cb_pal.Load<float3>(poff + 0u);
            float3 c1    = cb_pal.Load<float3>(poff + 12u);
            float3 c2    = cb_pal.Load<float3>(poff + 24u);
            float  t01   = saturate(max(0.0f, dluma - stops.x) * rcp(max(9.999999747e-05f, stops.y - stops.x)));
            float  t12   = saturate(max(0.0f, dluma - stops.y) * rcp(max(9.999999747e-05f, stops.z - stops.y)));
            dirt_col = lerp(lerp(c0, c1, t01), c2, t12);
        }
    }

    uint  dirt_lvl_word = cb_dirt_lvl.Load<uint>(dirt_lvl_idx << 5);
    float dyn_dirt_lvl  = float((dirt_lvl_word >> 16) & 0xFFu) * kNvGbufInv255;

#if NV_GBUF_SIMPLIFY_DIRT
    float4 mat_16       = cb_mat.Load<float4>(16u); // .x=ao_base, .y=dirt_lvl_fb, .z=dirt_sharp, .w=dirt_sharp_en
    float  dirt_lvl     = (dyn_dirt_lvl < 1.0f) ? dyn_dirt_lvl : mat_16.y;
#else
    float  dirt_lvl     = (dyn_dirt_lvl < 1.0f) ? dyn_dirt_lvl : cb_mat.Load<float>(20u);
    float4 mat_16       = cb_mat.Load<float4>(16u);
#endif

    float dirt_mask  = dirt_tx.w * inp.col0.w;
    float dirt_w     = (mat_16.w != 0.0f)
        ? saturate(mat_16.z * ((dirt_mask - 1.0f) + dirt_lvl))
        : (dirt_mask * dirt_lvl);
    float dirt_col_w = mat_64.x * dirt_w;

    if (mat_48.w != 0.0f)
    {
        float  bluma = mad(0.07209999859f, base_alb_0.z, mad(0.212500006f, base_alb_0.x, 0.7153999805f * base_alb_0.y));
        float3 desat = lerp(base_alb_0, bluma.xxx, dirt_col_w);
        float3 ovl_l = dirt_col * (desat + desat);
        float3 ovl_h = mad(-(2.0f * (1.0f - dirt_col)), 1.0f - desat, 1.0f);
        dirt_col = float3(
            (dirt_col.x < 0.5f) ? ovl_l.x : ovl_h.x,
            (dirt_col.y < 0.5f) ? ovl_l.y : ovl_h.y,
            (dirt_col.z < 0.5f) ? ovl_l.z : ovl_h.z);
    }

    float3 base_albedo   = lerp(base_alb_0, dirt_col, dirt_col_w);
    float  rough_dirt    = saturate(mad(mat_48.x, dirt_w, rough_grz));
    float  metallic_dirt = saturate(mad(dirt_w, -mat_48.z, spec_tx.x));
    float  subsurf_dirt  = subsurf_v * mad(-mat_48.y, dirt_w, 1.0f);

    // Stage 8: Wetness, Schlick distance AO ramp, helper-lane-aware subtype tag, and specular AA
    float wet_bias_factor = 0.0f;
    float world_wet = nv_gbuf_sample_world_wetness(
        t0, cb_env, env_p504, wet_uv_scale, cam.view_pos.xy - cam_origin.xy, rain_occ, n_f16.z, wet_bias_factor);

    float inst_wet_dis  = cb_inst.Load<float>(0u);
    uint  inst_wet_word = cb_inst.Load<uint>(12u);
    float inst_wet_val  = float(inst_wet_word & 0xFFu) * kNvGbufInv255;
    bool  inst_dry_mode = (((inst_wet_word >> 11) & 1u) != 0u);

    float world_wet_en = (inst_wet_dis <= 0.0f) ? world_wet : 0.0f;
    float forced_wet   = inst_dry_mode ? 0.0f : (inst_wet_val * wet_bias_factor);
    float eff_wet      = max(world_wet_en, forced_wet);
    float eff_dry_sc   = max(mat_96.x, inst_dry_mode ? inst_wet_val : 0.0f);
    float dry_atten    = saturate(mad(-10.0f, eff_wet, 1.0f));
    float wetness      = clamp(mad(-dry_atten, eff_dry_sc, eff_wet), -1.0f, 1.0f);

    float4 dist_p = cb_frame.Load<float4>(312u);
    float  dist_t = saturate((inp.sv_pos.w - dist_p.x) * nv_gbuf_rcp_posinf(dist_p.y - dist_p.x));
    float  dist_w = nv_gbuf_schlick_gain(dist_t, dist_p.z, dist_p.w);

#if NV_GBUF_SIMPLIFY_DIRT
    float2 dist_ao_nf = cb_frame.Load<float2>(304u);
    float  dist_ao_n  = dist_ao_nf.x;
    float  dist_ao_f  = dist_ao_nf.y;
#else
    float  dist_ao_f  = cb_frame.Load<float>(308u);
    float  dist_ao_n  = cb_frame.Load<float>(304u);
#endif
    uint  frame_idx  = cb_frame.Load<uint>(1520u);
    float dither_ign = nv_gbuf_ign(inp.sv_pos.xy, frame_idx, 19u);

    float det_ao_sc = cb_mat.Load<float>(12u);
    float raw_ao    = mat_16.x + det_ao_sc * ((mask_tx.z - 0.4941176474f) + det_ao_delta);
    float ao_scaled = mad(dist_ao_f - dist_ao_n, dist_w, dist_ao_n) * raw_ao;
    float ndotv_f16 = max(0.1736399978f, dot(n_f16, neg_vdir));
    float ao_norm   = nv_gbuf_mul_zero_safe(ao_scaled, rcp((2.879520893f * ndotv_f16) * dist_ao_f));
    float ao_signed = asfloat((asuint(ao_norm) & 0x80000000u) | (asuint(sqrt(abs(ao_norm))) & 0x7FFFFFFFu));
    float ao_packed = saturate(mad(ao_signed, 0.5f, 0.5f));

    uint  mat_tag_id = (((1.0f - dirt_w) * mask_tx.w) > 0.5f) ? uint(mat_96.z) : 0u;
    float gbuf0_a, gbuf2_a;
    nv_gbuf_pack_subtype_tag(subsurf_dirt, mat_tag_id, dither_ign, gbuf0_a, gbuf2_a);

    float spec_aa_str = cb_mat.Load<float>(212u);
    float final_rough = nv_gbuf_apply_specular_aa(n_w, rough_dirt, spec_aa_str, cb_frame);

    // Stage 9: Pack 5-RTV GBuffer outputs
    float3 oct_nrm   = nv_gbuf_encode_oct12x12_unorm8x3(n_w);
    float  f0_scale  = saturate(mad(mat_96.w, kNvGbufDielectricF0, kNvGbufDielectricF0));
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
