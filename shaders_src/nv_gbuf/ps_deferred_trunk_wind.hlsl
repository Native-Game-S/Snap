// Clean-room HLSL implementation of trunk_wind:PS_DeferredTextured_a9c57b97
// Unit 10: 238900f9ae8e0cfad2bf5dea7a3380bc (6/9 scenes, NV_S06=0.257/0.187ms, RX_drv=0.074ms,
//          249 calls, 5-RTV tree-trunk GBuffer PS with 3D voxel-carving destruction loop)
//
// 5-RTV Deferred GBuffer PBR Material PS with Voxel-Carving Destruction (SV_Target0..4):
//   1. Root-uniform bindless material texture table fetch (t0[86] + ud[23]):
//      albedo(+0), mask(+4), detail Texture2DArray(+12), spec(+16), tangent normal(+20).
//   2. FP16-rounded TBN basis reconstruction + rain-blocker occlusion (s0 cmp / s1 linear).
//   3. Optional UV rotation + detail Texture2DArray (1-tap or stochastic 2-tap anti-tiling
//      SampleGrad) with whiteout normal blending, roughness modulation, and detail albedo gain.
//   4. sRGB-to-linear material tint, direct COLOR1 lerp, Rec.709-luminance COLOR2 tinting,
//      world wetness + dry override, grazing Fresnel roughness, Schlick distance AO ramp,
//      subsurface flag packing, and coarse-derivative specular AA.
//   5. 12+12-bit octahedral normal, dual-sqrt F0, IGN-dithered AO/wetness + material IDs,
//      and screen-space motion vector evaluation.
//   6. Late 3D voxel-carving destruction filter (t0[9] cfg, t0[89] instance map, t0[25] volume
//      list, t0[71] oriented voxel volumes, t0[86] bitfield) with 3x3x3 radial falloff filter,
//      followed by temporal IGN stipple crossfade/carve discard (t1[1]).
//
// Simplification (NV_GBUF_SIMPLIFY_TRUNK=1, independently revertible):
//   - Hoists CBV/sampler heap handles AND loop-invariant voxel_max_dist out of both the volume
//     search loop and the 27-iteration 3x3x3 voxel bitfield filter loop, merges 5 scalar bindless
//     descriptor loads (+0,+4,+12,+16,+20) into uint4+uint2, merges cb_frame[304..308] into
//     float2, deduplicates cb_env[504], eliminates 5 WaveReadLaneFirst calls on draw-uniform
//     ud[23], collapses draw-uniform subsurf_v quad/helper-lane reduction to scalar (subsurf_v > 0),
//     and replaces 15 software quadReadLaneAt ops with hardware DerivCoarseX/Y.

#include "nv_gbuf_common.hlsli"

#ifndef NV_GBUF_SIMPLIFY_TRUNK
#define NV_GBUF_SIMPLIFY_TRUNK 1
#endif

// Parameterizable CBV slot / cb_mat shift for sibling trunk variants (verified by full Oracle DXIL diff):
//   - U10 (238900f9ae8e, trunk_wind a9c57b97): FADE=1, INST=3, CAM=7, WORLD=13, MAT_SHIFT=0
//   - U11 (8e8ca0b8ba6c, trunk_wind 942fcba4): FADE=1, INST=3, CAM=6, WORLD=11, MAT_SHIFT=0
//   - U14 (395ca5cf8baa, trunk      942fcba4): FADE=0, INST=2, CAM=5, WORLD=9,  MAT_SHIFT=16
#ifndef TRUNK_FADE_SLOT
#define TRUNK_FADE_SLOT 1u
#endif
#ifndef TRUNK_INST_SLOT
#define TRUNK_INST_SLOT 3u
#endif
#ifndef TRUNK_CAM_SLOT
#define TRUNK_CAM_SLOT 7u
#endif
#ifndef TRUNK_WORLD_SLOT
#define TRUNK_WORLD_SLOT 13u
#endif
#ifndef TRUNK_MAT_SHIFT
#define TRUNK_MAT_SHIFT 0u
#endif

SamplerComparisonState g_samp_rain_cmp : register(s0, space0);
SamplerState           g_samp_rain_lin : register(s1, space0);

// Tightly packed ISG1 matching Oracle & upstream VS (728311fabccf):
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

static float3 trunk_mul_zero_safe3v(float3 a, float3 b)
{
    return float3(
        (a.x == 0.0f) ? 0.0f : (a.x * b.x),
        (a.y == 0.0f) ? 0.0f : (a.y * b.y),
        (a.z == 0.0f) ? 0.0f : (a.z * b.z));
}

PSOutput PS_DeferredTextured_TrunkWind(PSInput inp)
{
    const uint t0 = g_rage_table_base_bytes.x;
    const uint t1 = g_rage_table_base_bytes.y;
    const uint t2 = g_rage_table_base_bytes.z;
    const uint mat_desc_off = g_rage_inline_4.w; // ud[23]

    // Hoisted CBV handles (also hoisted outside voxel carving loops)
    ByteAddressBuffer cb_voxel_cfg  = rage_raw_srv(t0, 9u);  // +288
    ByteAddressBuffer cb_voxel_list = rage_raw_srv(t0, 25u); // +800
    ByteAddressBuffer cb_env        = rage_raw_srv(t0, 50u); // +1600
    ByteAddressBuffer cb_frame      = rage_raw_srv(t0, 55u); // +1760
    ByteAddressBuffer cb_voxel_vols = rage_raw_srv(t0, 71u); // +2272
    ByteAddressBuffer cb_mat_desc   = rage_raw_srv(t0, 86u); // +2752 (also voxel bitfield store)
    ByteAddressBuffer cb_voxel_inst = rage_raw_srv(t0, 89u); // +2848
    ByteAddressBuffer cb_fade       = rage_raw_srv(t1, TRUNK_FADE_SLOT);  // +32 (or +0)
    ByteAddressBuffer cb_inst       = rage_raw_srv(t1, TRUNK_INST_SLOT);  // +96 (or +64)
    ByteAddressBuffer cb_cam        = rage_raw_srv(t1, TRUNK_CAM_SLOT);   // +224/+192/+160
    ByteAddressBuffer cb_world      = rage_raw_srv(t1, TRUNK_WORLD_SLOT); // +416/+352/+288
    ByteAddressBuffer cb_mat        = rage_raw_srv(t2, 0u);  // +0

    // Stage 1: Fetch bindless material texture heap slots (draw-uniform via ud[23])
#if NV_GBUF_SIMPLIFY_TRUNK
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

    // Instance material IDs & voxel-carving object lookup
    uint mat_ids     = cb_inst.Load<uint>(20u);
    uint vox_obj_idx = cb_voxel_inst.Load<uint>(mat_ids * 48u + 36u) & 0xFFFFu;

    // Stage 2: Rain-blocker occlusion
    uint2 env_532      = cb_env.Load<uint2>(532u);
    uint  env_flags    = env_532.x;
    float wet_uv_scale = asfloat(env_532.y);
    uint  env_p504     = cb_env.Load<uint>(504u);

    float rain_occ = nv_gbuf_eval_rain_occlusion(
        t0, cb_env, env_flags, env_p504, rel_world, g_samp_rain_cmp, g_samp_rain_lin);

    // Stage 3: Material parameters & base texture sampling (trunk_wind cb_mat layout)
    float2 mat_32  = cb_mat.Load<float2>(32u);                    // .x = col2_tint_blend, .y = col2_luma_scale
    float  mat_76  = cb_mat.Load<float>(76u  + TRUNK_MAT_SHIFT);  // det_ao_sc
    float4 mat_80  = cb_mat.Load<float4>(80u + TRUNK_MAT_SHIFT);  // .x = ao_base, .y = dry_scale, .z = graz_boost, .w = f0_scale
    float  mat_96  = cb_mat.Load<float>(96u  + TRUNK_MAT_SHIFT);  // subsurf_bias
    float  bump_sc = cb_mat.Load<float>(116u + TRUNK_MAT_SHIFT);
    float2 mat_152 = cb_mat.Load<float2>(152u + TRUNK_MAT_SHIFT); // .x = neg_subsurf_base, .y = tint_blend
    float3 det_p1  = cb_mat.Load<float3>(212u + TRUNK_MAT_SHIFT); // .x = det_bump, .y = det_uv_x, .z = det_uv_y
    float4 det_p2  = cb_mat.Load<float4>(224u + TRUNK_MAT_SHIFT); // .x = det_w_ovr, .y = det_slice_ovr, .z = stoch, .w = uv_rot_deg
    float3 det_p3  = cb_mat.Load<float3>(240u + TRUNK_MAT_SHIFT); // .x = det_alb_sc, .y = det_r_lo, .z = det_r_hi

    SamplerState smp_67 = nv_gbuf_heap_sampler(67u);
    SamplerState smp_82 = nv_gbuf_heap_sampler(82u);
    SamplerState smp_75 = nv_gbuf_heap_sampler(75u);

    float3 mask_tx   = nv_gbuf_bindless_tex2d(mask_s).Sample(smp_67, inp.uv0).xyz;
    float2 spec_tx   = nv_gbuf_bindless_tex2d(spec_s).Sample(smp_67, inp.uv0).xy;
    float3 albedo_tx = nv_gbuf_bindless_tex2d(albedo_s).Sample(smp_82, inp.uv0).xyz;

    // Normalize TBN vectors
    float3 t_unit = t_f16 * rsqrt(dot(t_f16, t_f16));
    float3 b_unit = nv_gbuf_normalize_zero_safe(b_raw);
    float3 n_unit = n_f16 * rsqrt(dot(n_f16, n_f16));

    // Draw-uniform subsurface factor (derived solely from cb_mat[96] and cb_mat[152].x)
    float subsurf_v = saturate(mat_96 + saturate(-mat_152.x));

    // Optional UV rotation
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
            uint3 lut = cb_mat.Load<uint3>(272u + TRUNK_MAT_SHIFT);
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

        float det_sc_w = det_p1.x * det_w;
        det_n_xy       = mad(det_rgb.xy, 2.0f, -1.0f) * det_sc_w;
        det_h          = mad(det_rgb.z - 0.5f, det_w, 0.5f);
    }

    // Stage 5: Base normal map + whiteout detail normal blend + world transform
    float2 nrm_tx   = nv_gbuf_bindless_tex2d(normal_s).Sample(smp_75, inp.uv0).xy;
    float2 base_n   = mad(nrm_tx, 2.0f, -1.0f);
    float  wn_k     = (2.0f - dot(base_n, det_n_xy)) * 0.5f;
    float2 comb_n   = mad(wn_k, base_n, det_n_xy);
    float  comb_z   = sqrt(max(9.999999747e-05f, 1.0f - dot(comb_n, comb_n)));
    float2 scaled_n = (bump_sc != 1.0f) ? (bump_sc * comb_n) : comb_n;

    float3 n_world_raw = mad(t_unit, scaled_n.x, mad(b_unit, scaled_n.y, n_unit * comb_z));
    float3 n_w         = nv_gbuf_normalize_zero_safe(n_world_raw);

    // Stage 6: Detail roughness / albedo / tint + COLOR2 Rec.709-luminance tinting
    float3 tint_lin = nv_gbuf_srgb_to_linear(cb_mat.Load<float3>(160u + TRUNK_MAT_SHIFT));
    float  det_ao_k = cb_mat.Load<float4>(256u + TRUNK_MAT_SHIFT).z;

    float r_lo_w  = saturate(mad(det_h, -2.0f, 1.0f));
    float r_hi_w  = saturate(mad(det_h,  2.0f, -1.0f)) * 0.5f;
    float rough_0 = saturate(mad(r_hi_w, det_p3.z, mad(det_p3.y, r_lo_w, spec_tx.y)));
    float alb_det = mad(mad(saturate(det_h), 2.0f, -1.0f), det_p3.x, 1.0f);

    // Overlay blend of mask_tx.z with detail height
    float ovl_lo       = mad(2.0f * mask_tx.z, det_h, -mask_tx.z);
    float ovl_hi       = mad(-2.0f * (1.0f - mask_tx.z), 1.0f - det_h, mad(-2.0f * mask_tx.z, det_h, 1.0f));
    float det_ao_delta = det_ao_k * ((mask_tx.z < 0.5f) ? ovl_lo : (ovl_hi + ovl_lo));

    // Direct COLOR1-to-material-tint lerp + COLOR2 luminance tinting
    float3 tint_col    = lerp(inp.col1.xyz, tint_lin, mat_152.y);
    float3 base_alb_0  = (albedo_tx * alb_det) * tint_col;
    float  luma        = mad(0.07209999859f, base_alb_0.z, mad(0.212500006f, base_alb_0.x, 0.7153999805f * base_alb_0.y));
    float  col2_blend  = mat_32.x * inp.col2.w;
    float3 base_albedo = lerp(base_alb_0, (mat_32.y * luma) * inp.col2.xyz, col2_blend);

    // Stage 7: Wetness, grazing Fresnel roughness, and Schlick distance AO ramp
    float wet_bias_unused = 0.0f;
    float world_wet = nv_gbuf_sample_world_wetness(
        t0, cb_env, env_p504, wet_uv_scale, cam.view_pos.xy - cam_origin.xy, rain_occ, n_f16.z, wet_bias_unused);

    float inst_wet_dis = cb_inst.Load<float>(0u);
    float eff_wet      = (inst_wet_dis <= 0.0f) ? world_wet : 0.0f;
    float dry_atten    = saturate(mad(-10.0f, eff_wet, 1.0f));
    float wetness      = clamp(mad(-dry_atten, mat_80.y, eff_wet), -1.0f, 1.0f);

    // View direction & grazing Fresnel: (1 - dot(N, -V))^10
    float  v_rlen    = rsqrt(dot(cam.view_pos, cam.view_pos));
    float3 neg_vdir  = nv_gbuf_mul_zero_safe3(cam.view_pos, -v_rlen);
    float  ndotv_w   = mad(n_w.z, neg_vdir.z, mad(n_w.x, neg_vdir.x, nv_gbuf_mul_zero_safe(n_w.y, neg_vdir.y)));
    float  fr1       = saturate(1.0f - ndotv_w);
    float  fr2       = fr1 * fr1;
    float  fr4       = fr2 * fr2;
    float  fr10      = (fr4 * fr4) * fr2;
    float  rough_grz = mad(fr10, mad(mat_80.z + 1.0f, rough_0, -rough_0), rough_0);

    // Distance Schlick-gain AO/POM scale
    float4 dist_p = cb_frame.Load<float4>(312u);
    float  dist_t = saturate((inp.sv_pos.w - dist_p.x) * nv_gbuf_rcp_posinf(dist_p.y - dist_p.x));
    float  dist_w = nv_gbuf_schlick_gain(dist_t, dist_p.z, dist_p.w);

#if NV_GBUF_SIMPLIFY_TRUNK
    float2 dist_ao_nf = cb_frame.Load<float2>(304u); // .x=near(+304), .y=far(+308)
    float  dist_ao_n  = dist_ao_nf.x;
    float  dist_ao_f  = dist_ao_nf.y;
#else
    float  dist_ao_f  = cb_frame.Load<float>(308u);
    float  dist_ao_n  = cb_frame.Load<float>(304u);
#endif
    uint  frame_idx  = cb_frame.Load<uint>(1520u);
    float dither_ign = nv_gbuf_ign(inp.sv_pos.xy, frame_idx, 19u);

    float raw_ao    = mat_80.x + mat_76 * ((mask_tx.z - 0.4941176474f) + det_ao_delta);
    float ao_scaled = mad(dist_ao_f - dist_ao_n, dist_w, dist_ao_n) * raw_ao;
    float ndotv_f16 = max(0.1736399978f, dot(n_f16, neg_vdir));
    float ao_norm   = nv_gbuf_mul_zero_safe(ao_scaled, rcp((2.879520893f * ndotv_f16) * dist_ao_f));
    float ao_signed = asfloat((asuint(ao_norm) & 0x80000000u) | (asuint(sqrt(abs(ao_norm))) & 0x7FFFFFFFu));
    float ao_packed = saturate(mad(ao_signed, 0.5f, 0.5f));

    // Stage 8: Subsurface subtype flag + coarse-derivative specular AA
#if NV_GBUF_SIMPLIFY_TRUNK
    // subsurf_v is draw-uniform and non-negative (from saturate(cb_mat[96] + saturate(-cb_mat[152].x))),
    // so 2x2 quad sum > 0 is identical to scalar subsurf_v > 0 across all active and helper lanes.
    bool has_sub = (subsurf_v > 0.0f);
#else
    uint hl  = IsHelperLane() ? 1u : 0u;
    uint hlx = hl + QuadReadAcrossX(hl);
    bool any_helper = ((hlx + QuadReadAcrossY(hlx)) != 0u);
    bool has_sub;
    if (!any_helper)
    {
        float sub_x = subsurf_v + QuadReadAcrossX(subsurf_v);
        has_sub     = ((sub_x + QuadReadAcrossY(sub_x)) > 0.0f);
    }
    else
    {
        has_sub = (subsurf_v > 0.0f);
    }
#endif
    float gbuf0_a = has_sub ? kNvGbufFiveOver255 : 0.0f;
    float gbuf2_a = has_sub ? subsurf_v : 0.5f;

    float spec_aa_str = cb_mat.Load<float>(132u + TRUNK_MAT_SHIFT);
    float final_rough = nv_gbuf_apply_specular_aa(n_w, rough_grz, spec_aa_str, cb_frame);

    // Stage 9: Pack 5-RTV GBuffer outputs (computed before late discard so derivatives stay valid)
    float3 oct_nrm   = nv_gbuf_encode_oct12x12_unorm8x3(n_w);
    float  f0_scale  = saturate(mad(mat_80.w, kNvGbufDielectricF0, kNvGbufDielectricF0));
    float3 f0_enc    = nv_gbuf_encode_f0_dual_sqrt(base_albedo, spec_tx.x, f0_scale, cb_frame);
    float2 motion_xy = nv_gbuf_compute_motion_vector(inp.prev_p, inp.sv_pos.xy, cam.jitter_half);

    float mat_id0    = float(mat_ids & 0xFFu) * kNvGbufInv255;
    float mat_id1    = float((mat_ids >> 8) & 0xFFu) * kNvGbufInv255;
    float dither_off = mad(dither_ign, kNvGbufTwoOver255, kNvGbufNegInv255);
    float one_m_met  = saturate(1.0f - spec_tx.x);

    // Stage 10: Late 3D voxel-carving destruction filter + temporal IGN stipple discard
    float carve_alpha = 1.0f;
    uint  voxel_flags = cb_voxel_cfg.Load<uint>(40u);
    if ((voxel_flags & 1u) != 0u)
    {
        uint obj_base  = vox_obj_idx * 76u;
        uint obj_flags = cb_voxel_list.Load<uint>(obj_base + 72u);
        if ((obj_flags & 16u) == 0u)
        {
            uint n_vols = cb_voxel_list.Load<uint>(obj_base);
#if NV_GBUF_SIMPLIFY_TRUNK
            float max_hit_dist = max(cb_voxel_cfg.Load<float>(32u), 0.0f);
#endif
            bool   found_vol = false;
            int    hit_bit_off = -1;
            uint3  hit_dims = uint3(0u, 0u, 0u);
            float3 hit_vc = float3(0.0f, 0.0f, 0.0f);
            float  hit_sdist = 1.0f;

            for (uint vi = 0u; vi < n_vols; ++vi)
            {
                uint vol_id = cb_voxel_list.Load<uint>(obj_base + 4u + vi * 4u);
                uint voff   = vol_id * 84u;

                float4 c0   = cb_voxel_vols.Load<float4>(voff + 4u);
                float4 c1   = cb_voxel_vols.Load<float4>(voff + 20u);
                float4 c2   = cb_voxel_vols.Load<float4>(voff + 36u);
                float4 dmin = cb_voxel_vols.Load<float4>(voff + 52u);
                float3 bmax = cb_voxel_vols.Load<float3>(voff + 68u);
                int    bit_off = asint(cb_voxel_vols.Load<uint>(voff));

                uint   dp     = asuint(dmin.x);
                uint3  dims   = uint3(dp & 1023u, (dp >> 10) & 1023u, (dp >> 20) & 1023u);
                float3 dims_f = float3(dims);
                float3 bmin   = dmin.yzw;

                float3 step = trunk_mul_zero_safe3v(bmax - bmin, rcp(dims_f));
                float3 dp_w = rel_world - float3(c0.w, c1.w, c2.w);
                float3 p_loc = mad(c2.xyz, dp_w.z, mad(c1.xyz, dp_w.y, c0.xyz * dp_w.x));
                float3 vc    = trunk_mul_zero_safe3v(p_loc - bmin, rcp(step));

                float sdist;
                if (vc.x >= 0.0f && vc.y >= 0.0f && vc.z >= 0.0f &&
                    vc.x < dims_f.x && vc.y < dims_f.y && vc.z < dims_f.z)
                {
                    float3 d_in = trunk_mul_zero_safe3v(min(dims_f - vc, vc), step);
                    sdist = -min(min(d_in.x, d_in.y), d_in.z);
                }
                else
                {
                    float3 clamped = clamp(vc, float3(0.0f, 0.0f, 0.0f), dims_f);
                    float3 d_out   = trunk_mul_zero_safe3v(vc - clamped, step);
                    sdist = sqrt(dot(d_out, d_out));
                }

#if !NV_GBUF_SIMPLIFY_TRUNK
                float max_hit_dist = max(cb_voxel_cfg.Load<float>(32u), 0.0f);
#endif
                if (bit_off != -1 && sdist <= max_hit_dist)
                {
                    found_vol   = true;
                    hit_bit_off = bit_off;
                    hit_dims    = dims;
                    hit_vc      = vc;
                    hit_sdist   = sdist;
                    break;
                }
            }

            if (found_vol && hit_sdist <= 0.0f)
            {
                float  falloff_pow = cb_voxel_cfg.Load<float>(12u);
                int3   base_i      = int3(floor(hit_vc));
                float3 half_m_vc   = 0.5f - hit_vc;
                float  total_w     = 0.0f;
                float  carved_w    = 0.0f;

                [loop]
                for (int dx = -1; dx <= 1; ++dx)
                {
                    int   gx   = base_i.x + dx;
                    float fx   = float(gx) + half_m_vc.x;
                    float fx2  = fx * fx;
                    bool  in_x = (uint(gx) < hit_dims.x);

                    [loop]
                    for (int dy = -1; dy <= 1; ++dy)
                    {
                        int   gy    = base_i.y + dy;
                        float fy    = float(gy) + half_m_vc.y;
                        float fxy2  = mad(fy, fy, fx2);
                        bool  in_xy = in_x && (uint(gy) < hit_dims.y);

                        [loop]
                        for (int dz = -1; dz <= 1; ++dz)
                        {
                            int   gz   = base_i.z + dz;
                            float fz   = float(gz) + half_m_vc.z;
                            float dist = sqrt(mad(fz, fz, fxy2));
                            float t    = saturate((dist - 1.5f) * -0.6666666865f);
                            float w    = exp2(nv_gbuf_mul_zero_safe(falloff_pow, log2(t)));

                            if (in_xy && (uint(gz) < hit_dims.z))
                            {
                                uint bit_idx  = (uint(gz) * hit_dims.y + uint(gy)) * hit_dims.x + uint(gx);
                                uint word_off = uint(hit_bit_off) + ((bit_idx >> 3) & 0x1FFFFFFCu);
                                uint word     = cb_mat_desc.Load<uint>(word_off);
                                if ((word & (1u << (bit_idx & 31u))) != 0u)
                                {
                                    carved_w += w;
                                }
                            }
                            total_w += w;
                        }
                    }
                }
                carve_alpha = mad(-carved_w, rcp(total_w), 1.0f);
            }
        }
    }

    uint  fade_invert = cb_fade.Load<uint>(32u);
    float eff_fade    = (fade_invert != 0u)
        ? mad(-carve_alpha, inp.inst_p.x, 1.0f)
        : (carve_alpha * inp.inst_p.x);
    float ign_fade = nv_gbuf_ign(inp.sv_pos.xy, frame_idx, 9u);
    if (ign_fade > eff_fade)
    {
        discard;
    }

    PSOutput out_g;
    out_g.gbuf0 = float4(base_albedo * one_m_met, gbuf0_a);
    out_g.gbuf1 = float4(1.0f - final_rough, oct_nrm);
    out_g.gbuf2 = float4(f0_enc, gbuf2_a);
    out_g.gbuf3 = float4(saturate(ao_packed + dither_off), saturate(wetness + dither_off), mat_id0, mat_id1);
    out_g.gbuf4 = motion_xy;
    return out_g;
}
