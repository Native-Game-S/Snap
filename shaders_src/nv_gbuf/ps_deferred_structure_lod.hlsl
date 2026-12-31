// Clean-room SM 6.6 HLSL implementation of structure_lod_wetness 6-RTV GBuffer PS
// Covers 0ac63a074d37776658830368e6951e64 (main) and e03dd01ce45c3bd4b4df032e79e729da (MirrorReflection).
//
// RDNA 4 / Wave32+Wave64 optimizations over Oracle translated DXIL:
//   - Coalesces 4 separate scalar bindless texture slot loads (+0/+4/+8/+16) into uint4 + uint.
//   - Eliminates 5 redundant WaveReadLaneFirst + IsHelperLane selects on uniform cb_env f16 unpacks.
//   - Replaces two 15-instruction software NaN-checked med3 trees with single-cycle hardware clamp().
//   - Replaces 9 software quadReadLaneAt ops in specular AA with native hardware ddx_coarse/ddy_coarse.
//   - Eliminates redundant repeated descriptor heap handle constructions for cb_env/cb_frame.

#include "nv_gbuf_common.hlsli"

static const float kStructLodNormEps     = 9.999999747e-05f; // 0x38d1b717
static const float kStructLodAoBaseBias  = -0.4941176474f;   // -126 / 255
static const float kStructLodNdotVMin    = 0.1736399978f;    // cos(80 deg)
static const float kStructLodAoNormScale = 2.879520893f;     // 0x40384a12
static const float kStructLodFourThirds  = 1.333333373f;     // 4 / 3

SamplerState g_s0 : register(s0);
SamplerState g_s1 : register(s1);
SamplerState g_s2 : register(s2);
SamplerState g_s3 : register(s3);

struct PSInput
{
    float4 sv_pos     : SV_Position;
    float4 clip_dist  : SV_ClipDistance0;
    float4 color0     : COLOR0;
    float2 uv0        : TEXCOORD0;
    float3 pos_rel    : TEXCOORD3;
    float3 vtx_nrm    : TEXCOORD4;
    float3 vtx_bitan  : TEXCOORD5;
    float3 vtx_tan    : TEXCOORD6;
    float4 prev_clip  : TEXCOORD8;
};

struct PSOutput
{
    float4 gbuf0 : SV_Target0;
    float4 gbuf1 : SV_Target1;
    float4 gbuf2 : SV_Target2;
    float4 gbuf3 : SV_Target3;
    float2 gbuf4 : SV_Target4;
};

PSOutput PS_StructureLodWetness(PSInput inp)
{
    const uint t0 = g_rage_table_base_bytes.x;
    const uint t1 = g_rage_table_base_bytes.y;
    const uint t2 = g_rage_table_base_bytes.z;
    const uint mat_off = g_rage_inline_4.w; // ud[23]

    // Hoisted uniform buffer handles
    ByteAddressBuffer cb_mat_desc = rage_raw_srv(t0, 86u); // +2752
    ByteAddressBuffer cb_env      = rage_raw_srv(t0, 50u); // +1600
    ByteAddressBuffer cb_frame    = rage_raw_srv(t0, 55u); // +1760
    ByteAddressBuffer cb_ent      = rage_raw_srv(t1, 1u);  // +32
    ByteAddressBuffer cb_cam      = rage_raw_srv(t1, 3u);  // +96
    RageCBV           cb_world    = rage_cbv(t1, 5u);      // +160
    RageCBV           cb_mat      = rage_cbv(t2, 0u);

    // Stage 1: Coalesced bindless texture slot loads & primary texture samples
    uint4 slots03 = cb_mat_desc.Load<uint4>(mat_off);
    uint  slot4   = cb_mat_desc.Load<uint>(mat_off + 16u);

    float2 uv = inp.uv0;
    float3 macro_t = nv_gbuf_bindless_tex2d(slot4).Sample(g_s0, uv).xyz;
    float3 alb_t   = nv_gbuf_bindless_tex2d(slots03.y).Sample(g_s1, uv).xyz;
    float2 nrm_t   = nv_gbuf_bindless_tex2d(slots03.z).Sample(g_s1, uv).xy;
    float2 spec_t  = nv_gbuf_bindless_tex2d(slots03.x).Sample(g_s0, uv).xy;

    // Stage 2: Material CBuffer + vertex-color & dirt sRGB-to-linear tinting
    float4 mat_r0 = cb_mat.Load<float4>(0u);  // .z = ao_scale, .w = ao_bias
    float2 mat_r1 = cb_mat.Load<float2>(16u); // .x = dirt_thresh, .y = dirt_tint_strength
    float4 mat_r2 = cb_mat.Load<float4>(32u); // .xyz = dirt_srgb, .w = graz_rough_scale

    float dirt_thresh = mat_r1.x;
    float dirt_str    = mat_r1.y;
    float d0          = mad(-dirt_thresh, macro_t.z, 1.0f);
    float sm_a        = saturate(2.0f * mad(-dirt_thresh, macro_t.z, 0.5f));
    float sm_b        = saturate(2.0f * d0);
    float w_tint      = dirt_str * ((sm_a * sm_a) * mad(sm_a, -2.0f, 3.0f));
    float w_vc        = mad(dirt_str, mad((sm_b * sm_b), mad(sm_b, -2.0f, 3.0f), -d0), d0);
    float subsurf_val = saturate(macro_t.z - dirt_thresh);

    float3 dirt_lin = nv_gbuf_srgb_to_linear(mat_r2.xyz);
    float3 vc_mod   = mad(w_vc, inp.color0.xyz - 1.0f, 1.0f);
    float3 base_alb = mad(dirt_lin - vc_mod, w_tint, vc_mod) * alb_t;

    // Stage 3: TBN world normal & view vector
    float2 tn      = mad(nrm_t, 2.0f, -1.0f);
    float  tn_z    = sqrt(max(kStructLodNormEps, 1.0f - dot(tn, tn)));
    float3 world_n = mad(tn.x, inp.vtx_tan, mad(tn.y, inp.vtx_bitan, tn_z * inp.vtx_nrm));

    // Specular AA immediately while world_n is hot, freeing curvature intermediates early
    float3 dndx     = ddx_coarse(world_n);
    float3 dndy     = ddy_coarse(world_n);
    float  curv     = dot(dndx, dndx) + dot(dndy, dndy);
    float  aa_boost = cb_frame.Load<float>(1568u) + 1.0f;
    float  aa_rough = sqrt(min(kNvGbufSpecAaMaxVar, (kNvGbufInvTwoPi * curv) * aa_boost));

    // Grazing-angle roughness + smoothness + 12+12 oct normal (lets world_n.xy die early!)
    float  neg_inv_dist = -rsqrt(max(dot(inp.pos_rel, inp.pos_rel), 1.0e-30f));
    float3 v_dir        = inp.pos_rel * neg_inv_dist;
    float  ndotv        = dot(world_n, v_dir);
    float  f1           = saturate(1.0f - ndotv);
    float  f2           = f1 * f1;
    float  f4           = f2 * f2;
    float  f10          = (f4 * f4) * f2;
    float  graz_r       = mad(f10, mad(mat_r2.w + 1.0f, spec_t.y, -spec_t.y), spec_t.y);
    float  smooth_o     = saturate(1.0f - (graz_r + aa_rough));
    float  vn_dot       = max(kStructLodNdotVMin, dot(inp.vtx_nrm, v_dir));
    float3 oct_enc      = nv_gbuf_encode_oct12x12_unorm8x3(world_n);
    float  wn_z         = world_n.z;
    float  vtx_nz       = inp.vtx_nrm.z;

    // Stage 4: World wetness & puddle mask
    float2 cam_origin_xy = cb_world.Load<float2>(192u);
    float2 world_xy      = inp.pos_rel.xy - cam_origin_xy;

    uint   env_p504 = cb_env.Load<uint>(504u);
    uint4  env_536  = cb_env.Load<uint4>(536u);
    float4 env_764  = cb_env.Load<float4>(764u);
    float2 env_780  = cb_env.Load<float2>(780u);
    float  env_800  = cb_env.Load<float>(800u);
    float4 env_384  = cb_env.Load<float4>(384u);
    float4 env_400  = cb_env.Load<float4>(400u);
    float  env_232  = cb_env.Load<float>(232u);

    float  wet_uv_scale = asfloat(env_536.x);
    float  pud_thresh   = asfloat(env_536.y);
    float2 pud_minmax   = nv_gbuf_unpack_f16x2(env_536.z);
    float2 wet_minmax   = nv_gbuf_unpack_f16x2(env_536.w);
    float  wet_scale    = kNvGbufWetBias - f16tof32(env_p504 >> 16);

    float2 noise_uv = world_xy * (2.0f * env_800);
    float2 mask_uv  = float2(mad(env_384.y, world_xy.x, env_384.w),
                             mad(env_384.z, world_xy.y, env_400.x));
    float2 wet_uv   = mad(wet_uv_scale, world_xy, 0.5f);

    float  noise_s = nv_gbuf_table_tex2d(t0, 133u).SampleLevel(g_s2, noise_uv, 0.0f).x;
    float  rain_m  = nv_gbuf_table_tex2d(t0, 131u).SampleLevel(g_s3, mask_uv,  0.0f).x;
    float2 wet_raw = nv_gbuf_table_tex2d(t0,  98u).SampleLevel(g_s2, wet_uv,   0.0f).xy;

    float wet_clamped = clamp(wet_raw.x, wet_minmax.x, wet_minmax.y);
    float pud_clamped = clamp(wet_raw.y, pud_minmax.x, pud_minmax.y);

    float nz_max = max(vtx_nz, wn_z);
    float slope_a = saturate((nz_max - env_764.x) * nv_gbuf_rcp_posinf(1.0f - env_764.x));
    float slope_b = saturate((nz_max - env_764.y) * nv_gbuf_rcp_posinf(1.0f - env_764.y));
    float por_inv = saturate(env_780.y * (1.0f - macro_t.x));
    float slope_pud = max(slope_a, por_inv * slope_b);

    float pud_t = saturate((pud_clamped - pud_thresh) * nv_gbuf_rcp_posinf(1.0f - pud_thresh));
    float macro_y8 = saturate(8.0f * (macro_t.y - 0.125f));
    float pud_curve = mad(mad(-pud_t, pud_t, sqrt(pud_t)), macro_y8, pud_t * pud_t);
    float pud_noise = mad(env_400.w, mad(noise_s, 2.0f, -1.0f), lerp(env_400.y, env_400.z, rain_m));
    float pud_mod   = mad(env_384.x, max(0.0f, mad(macro_y8, 2.0f, -1.0f)) * pud_t, pud_noise);
    float pud_mask  = (pud_curve * saturate(pud_mod * saturate(20.0f * rain_m))) * slope_pud;

    float slope_wet = saturate(kNvGbufWetSlopeScale * (vtx_nz - env_232));
    float wet_base  = wet_scale * (slope_wet * wet_clamped);
    float wet_por   = saturate(kStructLodFourThirds * (macro_t.y - 0.25f));

    // Optional edge puddle breakup when macro_t.y <= 0.125
    float edge_fade = 1.0f;
    [branch]
    if (macro_t.y <= 0.125f)
    {
        uint   p860    = cb_env.Load<uint>(860u);
        float2 e_cfg   = nv_gbuf_unpack_f16x2(p860); // .x = width, .y = uv_scale
        float  my_8    = saturate(8.0f * macro_t.y);
        float  e_noise = nv_gbuf_table_tex2d(t0, 133u).SampleLevel(g_s2, world_xy * e_cfg.y, 0.0f).x;
        float  e_ramp  = saturate(((my_8 - 1.0f) + e_cfg.x) * nv_gbuf_rcp_posinf(e_cfg.x));
        edge_fade      = max(my_8, saturate(mad(e_noise, e_ramp, my_8)));
    }

    // Wetness / puddle combination with entity rain-override flags
    float2 env_836 = cb_env.Load<float2>(836u);
    float  env_352 = cb_env.Load<float>(352u);
    float3 env_824 = cb_env.Load<float3>(824u);
    uint2  env_852 = cb_env.Load<uint2>(852u);
    uint   ent_f   = cb_ent.Load<uint>(12u);

    float  nz_up    = saturate(mad(vtx_nz, 64.0f, -63.0f));
    float  rain_slp = max(saturate((env_764.z + nz_up) * env_764.w),
                          por_inv * saturate((vtx_nz - env_780.x) * nv_gbuf_rcp_posinf(1.0f - env_780.x)));

    float  por_t1 = saturate(nv_gbuf_mul_zero_safe(wet_por - env_824.y, rcp(env_836.x)));
    float  por_t2 = saturate(nv_gbuf_mul_zero_safe(wet_por - env_824.z, rcp(env_836.y)));

    float2 r_w1 = nv_gbuf_unpack_f16x2(env_852.x);
    float2 r_w2 = nv_gbuf_unpack_f16x2(env_852.y);

    float  rw1 = saturate(max(r_w1.x, mad(r_w1.y - r_w1.x, por_t1, r_w1.x)));
    float  rw2 = saturate(env_824.x * saturate((por_t2 - r_w2.x) * nv_gbuf_rcp_posinf(r_w2.y - r_w2.x)));

    float  ent_w = float(ent_f & 0xFFu) * kNvGbufInv255;
    bool   ent_dry_mode = ((ent_f >> 11) & 1u) != 0u;

    float  wet_a = saturate(max(wet_base, wet_scale * rw1) * edge_fade);
    float  wet_b = min(edge_fade, max(pud_mask, rain_slp * mad(mad(-wet_scale, rw1, rw2), rw2, wet_scale * rw1)));
    float  wet_c = max(saturate(max(wet_a, wet_b)), ent_dry_mode ? 0.0f : (wet_scale * ent_w));
    float  dry_m = max(env_352, ent_dry_mode ? ent_w : 0.0f);
    float  wet_final = clamp(mad(-saturate(mad(-10.0f, wet_c, 1.0f)), dry_m, wet_c), -1.0f, 1.0f);

    // Stage 5: Distance-modulated AO/cavity + Quad subtype flag
    float4 ao_cfg  = cb_frame.Load<float4>(304u);
    float2 ao_gain = cb_frame.Load<float2>(320u);
    float  dist_t  = saturate((inp.sv_pos.w - ao_cfg.z) * nv_gbuf_rcp_posinf(ao_cfg.w - ao_cfg.z));
    float  gain_t  = nv_gbuf_schlick_gain(dist_t, ao_gain.x, ao_gain.y);
    float  ao_dist = mad(ao_cfg.y - ao_cfg.x, gain_t, ao_cfg.x);
    float  ao_raw  = ao_dist * (mat_r0.w + mat_r0.z * (macro_t.x + kStructLodAoBaseBias));
    float  ao_val  = nv_gbuf_mul_zero_safe(ao_raw, rcp(ao_cfg.y * (kStructLodAoNormScale * vn_dot)));
    float  ao_ssq  = asfloat((asuint(ao_val) & 0x80000000u) | (asuint(sqrt(abs(ao_val))) & 0x7FFFFFFFu));
    float  ao_enc  = saturate(mad(ao_ssq, 0.5f, 0.5f));

    uint   frame_idx = cb_frame.Load<uint>(1520u);
    float  ign       = nv_gbuf_ign(inp.sv_pos.xy, frame_idx, 19u);
    float  dither    = mad(ign, kNvGbufTwoOver255, kNvGbufNegInv255);

    // Helper-lane-aware quad check for subsurf_val > 0
    uint is_helper = IsHelperLane() ? 1u : 0u;
    uint h_x       = is_helper + QuadReadAcrossX(is_helper);
    uint h_y       = QuadReadAcrossY(h_x);
    bool any_helper = (h_x != (0u - h_y));
    bool has_sub;
    if (!any_helper)
    {
        float s_x = subsurf_val + QuadReadAcrossX(subsurf_val);
        has_sub   = ((s_x + QuadReadAcrossY(s_x)) > 0.0f);
    }
    else
    {
        has_sub = (subsurf_val > 0.0f);
    }

    // Stage 6: Motion vector, F0 dual-sqrt, 5-RTV GBuffer export
    float2 jitter_half = cb_cam.Load<float2>(68u) * 0.5f;
    float2 mv          = nv_gbuf_compute_motion_vector(inp.prev_clip, inp.sv_pos.xy, jitter_half);
    float3 f0_enc      = nv_gbuf_encode_f0_dual_sqrt(base_alb, spec_t.x, kNvGbufDielectricF0, cb_frame);

    PSOutput o;
    o.gbuf0 = float4(base_alb * saturate(1.0f - spec_t.x), has_sub ? kNvGbufFiveOver255 : 0.0f);
    o.gbuf1 = float4(smooth_o, oct_enc);
    o.gbuf2 = float4(f0_enc, has_sub ? subsurf_val : 0.5f);
    o.gbuf3 = float4(saturate(ao_enc + dither), saturate(wet_final + dither), 1.0f, 1.0f);
    o.gbuf4 = mv;
    return o;
}
