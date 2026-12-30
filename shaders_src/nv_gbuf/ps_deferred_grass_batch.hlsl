// Clean-room HLSL implementation of grass_batch_wind:PS_DeferredTexturedStdNC_48fb7423
// Unit 9: f0093eca3807ec3ecf5c83818901faab (8/9 scenes, NV_S06=0.161/0.242ms, RX_drv=0.148ms,
//         799 calls, 3-RTV grass GBuffer PS with SV_ClipDistance0 + SV_IsFrontFace)
//
// 3-RTV Compact Vegetation/Grass Deferred GBuffer PS (SV_Target0..2):
//   1. Early temporal IGN blade-fade stipple discard (packed0.y hi16 squared).
//   2. Root-uniform 3-texture bindless fetch (t0[86] + ud[23]):
//      albedo(+0), spec_mask(+4), normal(+8).
//   3. Optional near-plane distance stipple discard (cb_mat[200] -> cb_frame[1512]).
//   4. Double-sided (SV_IsFrontFace) FP16 TBN + fast-approx-sqrt tangent normal + octahedral
//      terrain normal unpack (packed0.z) & terrain-normal blending.
//   5. Grazing Fresnel roughness + dual grass tint mode (luminance-modulated or multiplicative
//      FP16x3 vertex tint from packed0.xy).
//   6. Clamped-LOD stochastic IGN alpha discard (lod <= 0) or hard alpha-ref clip (lod > 0).
//   7. Always-on coarse-derivative specular AA + unquantized octahedral normal (SV_Target1.xy)
//      + smoothness (SV_Target0.a) + 1-spec.x (SV_Target1.z) + motion vector (SV_Target2.xy).
//
// Simplification (NV_GBUF_SIMPLIFY_GRASS=1, independently revertible):
//   - Merges 3 contiguous scalar bindless descriptor loads (+0,+4,+8) into a single uint3 load,
//     reuses already-computed ign_fade in the lod<=0 alpha-clip branch (eliminating duplicate
//     cb_frame[1520] load + 8 IGN ALU ops), removes redundant WaveReadLaneFirst + IsHelperLane
//     on uniform CBV jitter_half and draw-uniform ud[23] slots, hoists CBV/sampler heap handles,
//     and replaces 9 software quadReadLaneAt ops with native hardware DerivCoarseX/Y.

#include "nv_gbuf_common.hlsli"

#ifndef NV_GBUF_SIMPLIFY_GRASS
#define NV_GBUF_SIMPLIFY_GRASS 1
#endif

// Parameterizable CBV slot / cb_mat offsets for sibling grass_batch variants (verified by Oracle DXIL diff):
//   - U9  (f0093eca3807, grass_batch_wind):       WORLD_SLOT=10u, NEAR=200u, BLEND=176u, ALPHA=184u, GRAZ=256u
//   - U12 (cb0937a37037, grass_batch_lod_wind):   WORLD_SLOT=9u,  NEAR=200u, BLEND=176u, ALPHA=184u, GRAZ=256u
//   - U13 (f392b3729189, grass_batch_underwater): WORLD_SLOT=10u, NEAR=224u, BLEND=200u, ALPHA=208u, GRAZ=288u
#ifndef GRASS_WORLD_SLOT
#define GRASS_WORLD_SLOT 10u
#endif
#ifndef GRASS_MAT_OFF_NEAR
#define GRASS_MAT_OFF_NEAR 200u
#endif
#ifndef GRASS_MAT_OFF_BLEND
#define GRASS_MAT_OFF_BLEND 176u
#endif
#ifndef GRASS_MAT_OFF_ALPHA
#define GRASS_MAT_OFF_ALPHA 184u
#endif
#ifndef GRASS_MAT_OFF_GRAZ
#define GRASS_MAT_OFF_GRAZ 256u
#endif

// Tightly packed ISG1 matching Oracle & upstream MS (25631bb47653):
//   r0: SV_ClipDistance0.x  r1: SV_Position.xyzw  r2: nointerpolation uint4 TEXCOORD0
//   r3: TEXCOORD1.xyzw      r4: TEXCOORD2.xyzw    r5: TEXCOORD4.xy + TEXCOORD5.zw
//   r6: TEXCOORD6.xyz + TEXCOORD7.w               r7: SV_IsFrontFace.x
struct PSInput
{
    float  clip0        : SV_ClipDistance0;
    float4 sv_pos       : SV_Position;
    nointerpolation uint4 packed0 : TEXCOORD0;
    float4 nrm_ao       : TEXCOORD1;
    float4 tan_r        : TEXCOORD2;
    float2 prev_xy      : TEXCOORD4;
    float2 uv0          : TEXCOORD5;
    float3 view_pos_off : TEXCOORD6;
    float  prev_w       : TEXCOORD7;
    uint   is_front     : SV_IsFrontFace;
};

struct PSOutput
{
    float4 gbuf0 : SV_Target0; // grass albedo RGB + smoothness (1 - final_rough)
    float4 gbuf1 : SV_Target1; // unquantized oct normal XY (0..1) + (1 - spec.x) + unused W
    float2 gbuf2 : SV_Target2; // screen-space motion vector XY
};

PSOutput PS_DeferredTextured_GrassBatch(PSInput inp)
{
    const uint t0 = g_rage_table_base_bytes.x;
    const uint t1 = g_rage_table_base_bytes.y;
    const uint t2 = g_rage_table_base_bytes.z;
    const uint mat_desc_off = g_rage_inline_4.w; // ud[23]

    // Hoisted CBV handles
    ByteAddressBuffer cb_frame     = rage_raw_srv(t0, 55u); // +1760
    ByteAddressBuffer cb_env       = rage_raw_srv(t0, 50u); // +1600
    ByteAddressBuffer cb_grass_cfg = rage_raw_srv(t0, 79u); // +2528
    ByteAddressBuffer cb_mat_desc  = rage_raw_srv(t0, 86u); // +2752
    ByteAddressBuffer cb_cam       = rage_raw_srv(t1, 4u);  // +128
    ByteAddressBuffer cb_world     = rage_raw_srv(t1, GRASS_WORLD_SLOT); // +320 (or +288)
    ByteAddressBuffer cb_mat       = rage_raw_srv(t2, 0u);  // +0

    // Stage 1: Early temporal IGN blade-fade stipple discard
    uint  frame_idx = cb_frame.Load<uint>(1520u);
    float ign_fade  = nv_gbuf_ign(inp.sv_pos.xy, frame_idx, 9u);
    float fade_h    = f16tof32(inp.packed0.y >> 16);
    if (ign_fade > (fade_h * fade_h))
    {
        discard;
    }

    // Stage 2: Fetch 3 contiguous bindless material slots (+0=albedo, +4=spec_mask, +8=normal)
#if NV_GBUF_SIMPLIFY_GRASS
    uint3 slots    = cb_mat_desc.Load<uint3>(mat_desc_off);
    uint  albedo_s = slots.x;
    uint  spec_s   = slots.y;
    uint  normal_s = slots.z;
#else
    uint  albedo_s = cb_mat_desc.Load<uint>(mat_desc_off + 0u);
    uint  spec_s   = cb_mat_desc.Load<uint>(mat_desc_off + 4u);
    uint  normal_s = cb_mat_desc.Load<uint>(mat_desc_off + 8u);
#endif

    // Pre-discard clamped LOD calculation on albedo texture (valid quad derivatives)
    SamplerState smp_82 = nv_gbuf_heap_sampler(82u);
    SamplerState smp_67 = nv_gbuf_heap_sampler(67u);
    Texture2D<float4> albedo_tex = nv_gbuf_bindless_tex2d(albedo_s);
    float albedo_lod = albedo_tex.CalculateLevelOfDetail(smp_82, inp.uv0);

    // Stage 3: Optional near-plane distance stipple discard
    uint near_fade_en = cb_mat.Load<uint>(GRASS_MAT_OFF_NEAR);
    float near_a = 1.0f;
    if (near_fade_en != 0u)
    {
        float2 nf = cb_frame.Load<float2>(1512u);
        near_a = saturate(nf.y * (inp.sv_pos.w - nf.x));
    }
    if (ign_fade > min(1.0f, near_a))
    {
        discard;
    }

    // Stage 4: Unpack octahedral terrain normal (packed0.z) & FP16 blade TBN
    float2 oct_t  = mad(nv_gbuf_unpack_f16x2(inp.packed0.z), 2.0f, -1.0f);
    float  oct_z  = (1.0f - abs(oct_t.x)) - abs(oct_t.y);
    float  fold   = saturate(-oct_z);
    float3 tn_raw = float3(
        oct_t.x + ((oct_t.x >= 0.0f) ? -fold : fold),
        oct_t.y + ((oct_t.y >= 0.0f) ? -fold : fold),
        oct_z);
    float3 terrain_n = nv_gbuf_normalize_zero_safe(tn_raw);

    float3 n_f16  = nv_gbuf_round_f16_3(inp.nrm_ao.xyz);
    float3 t_f16  = nv_gbuf_round_f16_3(inp.tan_r.xyz);
    float  t_sign = f16tof32(inp.packed0.w >> 16);
    float3 b_raw  = cross(t_f16, n_f16) * t_sign;

    float  bump_sc  = cb_mat.Load<float>(44u);
    float3 t_scaled = bump_sc * t_f16;
    float3 b_scaled = bump_sc * b_raw;
    float3 n_face   = (inp.is_front != 0u) ? n_f16 : -n_f16;

    // Sample normal, spec/mask, and albedo textures
    float2 nrm_tx     = nv_gbuf_bindless_tex2d(normal_s).Sample(smp_67, inp.uv0).xy;
    float3 spec_tx    = nv_gbuf_bindless_tex2d(spec_s).Sample(smp_67, inp.uv0).xyz;
    float4 albedo_tx4 = albedo_tex.Sample(smp_82, inp.uv0);

    // Fast IEEE-754 bit-hack sqrt(max(1e-4, 1 - bn^2)) matching Oracle exact normal Z
    float2 bn        = mad(nrm_tx, 2.0f, -1.0f);
    float  nz_sq     = max(9.999999747e-05f, 1.0f - dot(bn, bn));
    float  nz_approx = asfloat((asint(nz_sq) >> 1) + 532487669);
    float3 blade_n   = mad(n_face, nz_approx, mad(t_scaled, bn.x, b_scaled * bn.y));

    // Blend blade normal toward terrain normal
    float ovr_blend  = cb_grass_cfg.Load<float>(24u);
    float base_blend = (ovr_blend >= 0.0f) ? ovr_blend : cb_mat.Load<float>(GRASS_MAT_OFF_BLEND);
    float nrm_blend  = saturate(f16tof32(f32tof16(inp.nrm_ao.w)) + base_blend);
    float3 n_w       = nv_gbuf_normalize_zero_safe(lerp(blade_n, terrain_n, nrm_blend));

    // Stage 5: Grazing Fresnel roughness & dual grass tinting
    float  rough_0   = saturate(f16tof32(f32tof16(inp.tan_r.w)) + spec_tx.y);
    float3 cam_orig  = cb_world.Load<float3>(192u);
    float3 v_dir     = nv_gbuf_normalize_zero_safe(inp.view_pos_off + cam_orig);
    float  neg_ndotv = mad(-n_w.z, v_dir.z, mad(n_w.x, -v_dir.x, -nv_gbuf_mul_zero_safe(n_w.y, v_dir.y)));
    float  fr1       = saturate(1.0f - neg_ndotv);
    float  fr2       = fr1 * fr1;
    float  fr4       = fr2 * fr2;
    float  fr10      = (fr4 * fr4) * fr2;
    float  graz_b    = cb_mat.Load<float>(GRASS_MAT_OFF_GRAZ);
    float  rough_grz = mad(fr10, mad(graz_b + 1.0f, rough_0, -rough_0), rough_0);

    uint   grass_flags = cb_grass_cfg.Load<uint>(0u);
    bool   flag0       = ((grass_flags & 1u) != 0u);
    float2 mat_184     = cb_mat.Load<float2>(GRASS_MAT_OFF_ALPHA); // .x=alpha_mat_sc, .y=tint_param
    float3 v_tint      = float3(
        f16tof32(inp.packed0.x & 0xFFFFu),
        f16tof32(inp.packed0.x >> 16),
        f16tof32(inp.packed0.y & 0xFFFFu));

    float3 albedo_rgb;
    if (flag0 && (asuint(mat_184.y) != 0u))
    {
        float tint_w  = spec_tx.z;
        float luma    = mad(0.07209999859f, albedo_tx4.z, mad(0.212500006f, albedo_tx4.x, 0.7153999805f * albedo_tx4.y));
        float luma_sc = saturate((16.0f * mat_184.y) * luma);
        albedo_rgb    = lerp(albedo_tx4.xyz, luma_sc * v_tint, tint_w);
    }
    else
    {
        float tint_w = mat_184.y;
        albedo_rgb   = albedo_tx4.xyz * mad(tint_w, v_tint - 1.0f, 1.0f);
    }

    // Stage 6: LOD-driven stochastic IGN or hard alpha-ref discard
    float alpha_val = saturate((mat_184.x * albedo_tx4.w) * cb_env.Load<float>(628u));
    if (albedo_lod <= 0.0f)
    {
#if NV_GBUF_SIMPLIFY_GRASS
        float ign_alpha = ign_fade;
#else
        float ign_alpha = nv_gbuf_ign(inp.sv_pos.xy, cb_frame.Load<uint>(1520u), 9u);
#endif
        if (ign_alpha > (2.0f * alpha_val))
        {
            discard;
        }
    }
    else
    {
        if (cb_env.Load<float>(12u) > alpha_val)
        {
            discard;
        }
    }

    // Stage 7: Specular AA (always enabled), unquantized oct normal, motion vector, 3-RTV pack
    float3 dndx = ddx_coarse(n_w);
    float3 dndy = ddy_coarse(n_w);
    float  curv = dot(dndx, dndx) + dot(dndy, dndy);
    float  aa_v = min(kNvGbufSpecAaMaxVar, (kNvGbufInvTwoPi * curv) * (cb_frame.Load<float>(1568u) + 1.0f));
    float  smoothness = saturate(1.0f - (rough_grz + sqrt(aa_v)));

    float inv_l1  = rcp(abs(n_w.x) + abs(n_w.y) + abs(n_w.z));
    float nx      = nv_gbuf_mul_zero_safe(n_w.x, inv_l1);
    float ny      = nv_gbuf_mul_zero_safe(n_w.y, inv_l1);
    float nz_fold = saturate(nv_gbuf_mul_zero_safe(n_w.z, -inv_l1));
    float oct_x   = mad(n_w.x, inv_l1, (nx >= 0.0f) ? nz_fold : -nz_fold);
    float oct_y   = mad(n_w.y, inv_l1, (ny >= 0.0f) ? nz_fold : -nz_fold);

    float2 jitter_half = cb_cam.Load<float2>(68u) * 0.5f;
    float  inv_pw      = rcp(inp.prev_w);
    float2 motion_xy   = float2(
        nv_gbuf_mul_zero_safe(inp.prev_xy.x, inv_pw) - inp.sv_pos.x + jitter_half.x,
        nv_gbuf_mul_zero_safe(inp.prev_xy.y, inv_pw) - inp.sv_pos.y + jitter_half.y);

    PSOutput out_g;
    out_g.gbuf0 = float4(albedo_rgb, smoothness);
    out_g.gbuf1 = float4(mad(oct_x, 0.5f, 0.5f), mad(oct_y, 0.5f, 0.5f), 1.0f - spec_tx.x, 0.0f);
    out_g.gbuf2 = motion_xy;
    return out_g;
}
