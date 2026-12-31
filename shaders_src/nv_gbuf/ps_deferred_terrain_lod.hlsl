// Clean-room SM 6.6 HLSL implementation of Terrain LOD 6-RTV GBuffer PS family:
//   - terrain_lod (1-layer, no wetness):            949e74318ff3 + f96bfcb2bd47 (MirrorReflection)
//   - terrain_lod_grass_wetness (1-layer, wetness): 867d0aad37ee + 144ba36b5f2e (MirrorReflection)
//   - terrain_lod_2lyr_grass_wetness (2-layer):     ad7e3e30764f + e063e00d8ecf (MirrorReflection)
//
// RDNA 4 / Wave32+Wave64 optimizations over Oracle translated DXIL:
//   - Coalesces 4 (1-layer) or 8 (2-layer) scalar bindless texture slot loads into uint4 load(s).
//   - Eliminates Oracle's 18-op bitpack/unpack roundtrip on heightfield GetDimensions(w, h).
//   - Marks dynamic wind-volume accumulation loop [loop] and eliminates redundant handle rebuilds.
//   - Replaces two 15-instruction software NaN-checked med3 trees with single-cycle hardware clamp().
//   - Replaces 9 software quadReadLaneAt ops in specular AA with native hardware ddx_coarse/ddy_coarse.
//   - Eliminates redundant repeated descriptor heap handle constructions for cb_wind/cb_frame/cb_env.

#include "nv_gbuf_common.hlsli"

#ifndef TER_NUM_LAYERS
#define TER_NUM_LAYERS 1
#endif
#ifndef TER_HAS_WETNESS
#define TER_HAS_WETNESS 1
#endif
#ifndef TER_HAS_TC4
#define TER_HAS_TC4 1
#endif

static const float kTerNormEps        = 9.999999747e-05f; // 0x38d1b717
static const float kTerWindTanEps     = 0.001000000047f;  // 1e-3
static const float kTerAoBaseBias     = -0.4941176474f;   // -126 / 255
static const float kTerNdotVMin       = 0.1736399978f;    // cos(80 deg)
static const float kTerAoNormScale    = 2.879520893f;     // 0x40384a12
static const float kTerFourThirds     = 1.333333373f;     // 4 / 3
static const float kTerTagPlain       = 0.501960814f;     // 128 / 255
static const float kTerTagSubsurf     = 0.521568656f;     // 133 / 255

SamplerState g_s0 : register(s0);
SamplerState g_s1 : register(s1);
SamplerState g_s2 : register(s2);
SamplerState g_s3 : register(s3);
SamplerState g_s4 : register(s4);

struct PSInput
{
    float4 sv_pos     : SV_Position;
    float4 clip_dist  : SV_ClipDistance0;
    float2 uv0        : TEXCOORD0;
#if TER_NUM_LAYERS == 2
    float2 uv1        : TEXCOORD1;
    float  blend_w    : TEXCOORD2;
#endif
    float3 pos_rel    : TEXCOORD3;
#if TER_HAS_TC4
    float3 unused_tc4 : TEXCOORD4;
#endif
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

PSOutput PS_TerrainLod(PSInput inp)
{
    const uint t0 = g_rage_table_base_bytes.x;
    const uint t1 = g_rage_table_base_bytes.y;
#if TER_HAS_WETNESS
    const uint mat_off      = g_rage_inline_4.w; // ud[23]
    const uint t1_ent_slot  = 1u;                // +32
    const uint t1_cam_slot  = 3u;                // +96
    const uint t1_world_slot = 5u;               // +160
#else
    const uint mat_off      = g_rage_inline_3.y; // ud[17]
    const uint t1_cam_slot  = 2u;                // +64
    const uint t1_world_slot = 4u;               // +128
#endif

    // Hoisted uniform buffer handles
    ByteAddressBuffer cb_wind     = rage_raw_srv(t0, 28u);  // +896
    ByteAddressBuffer cb_frame    = rage_raw_srv(t0, 55u);  // +1760
    ByteAddressBuffer cb_mat_desc = rage_raw_srv(t0, 86u);  // +2752
    ByteAddressBuffer cb_cam      = rage_raw_srv(t1, t1_cam_slot);
    RageCBV           cb_world    = rage_cbv(t1, t1_world_slot);
    Texture2D<float4> hf_tex      = nv_gbuf_table_tex2d(t0, 147u); // +4704

    // Stage 1: Coalesced material bindless texture sampling (1-layer or 2-layer blend)
    float3 alb_rgb;
    float3 nrm_tex_rgb;
    float3 spec_tex;
    float3 macro_tex;

#if TER_NUM_LAYERS == 2
    float bw = inp.blend_w;
    {
        uint4 slots_lo = cb_mat_desc.Load<uint4>(mat_off); // +0:spec0, +4:alb0, +8:nrm0, +12:macro1
        float3 sp0  = nv_gbuf_bindless_tex2d(slots_lo.x).Sample(g_s1, inp.uv0).xyz;
        float3 alb0 = nv_gbuf_bindless_tex2d(slots_lo.y).Sample(g_s0, inp.uv0).xyz;
        float3 nrm0 = nv_gbuf_bindless_tex2d(slots_lo.z).Sample(g_s1, inp.uv0).xyz;
        float3 mac1 = nv_gbuf_bindless_tex2d(slots_lo.w).Sample(g_s1, inp.uv1).xyz;

        uint4 slots_hi = cb_mat_desc.Load<uint4>(mat_off + 16u); // +16:macro0, +20:spec1, +24:nrm1, +28:alb1
        float3 mac0 = nv_gbuf_bindless_tex2d(slots_hi.x).Sample(g_s1, inp.uv0).xyz;
        float3 sp1  = nv_gbuf_bindless_tex2d(slots_hi.y).Sample(g_s1, inp.uv1).xyz;
        float3 nrm1 = nv_gbuf_bindless_tex2d(slots_hi.z).Sample(g_s1, inp.uv1).xyz;
        float3 alb1 = nv_gbuf_bindless_tex2d(slots_hi.w).Sample(g_s0, inp.uv1).xyz;

        alb_rgb     = lerp(alb0, alb1, bw);
        nrm_tex_rgb = lerp(nrm0, nrm1, bw);
        spec_tex    = lerp(sp0,  sp1,  bw);
        macro_tex   = lerp(mac0, mac1, bw);
    }
#else
    uint4 slots   = cb_mat_desc.Load<uint4>(mat_off); // +0:spec, +4:alb, +8:nrm, +12:macro
    nrm_tex_rgb   = nv_gbuf_bindless_tex2d(slots.z).Sample(g_s1, inp.uv0).xyz;
    macro_tex     = nv_gbuf_bindless_tex2d(slots.w).Sample(g_s1, inp.uv0).xyz;
    spec_tex      = nv_gbuf_bindless_tex2d(slots.x).Sample(g_s1, inp.uv0).xyz;
    alb_rgb       = nv_gbuf_bindless_tex2d(slots.y).Sample(g_s2, inp.uv0).xyz;
#endif

    // Stage 2: Heightfield gather & world-space position / slope normal
    uint hf_w, hf_h;
    hf_tex.GetDimensions(hf_w, hf_h);

    float3 cam_origin = cb_world.Load<float3>(192u);
    float3 world_pos  = inp.pos_rel - cam_origin;

    uint   wind_cnt   = cb_wind.Load<uint>(0u);
    float3 hf_origin  = cb_wind.Load<float3>(236u);
    float3 hf_scale   = cb_wind.Load<float3>(256u);
    float4 hf_cell    = cb_wind.Load<float4>(268u);

    float2 hf_uv = float2(
        hf_scale.y * (world_pos.x - hf_origin.x),
        mad(-(world_pos.y - hf_origin.y), hf_scale.z, 1.0f));

#if TER_NUM_LAYERS == 2
    float4 hfg = hf_tex.Gather(g_s2, hf_uv);
#else
    float4 hfg = hf_tex.Gather(g_s0, hf_uv);
#endif

    float2 ft = frac(mad(float2(float(hf_w), float(hf_h)), hf_uv, -0.5f));
    float  h_top = mad(hfg.z - hfg.w, ft.x, hfg.w);
    float  h_bot = mad(hfg.y - hfg.x, ft.x, hfg.x);
    float  hf_z  = mad(hf_scale.x, mad(h_bot - h_top, ft.y, h_top), hf_origin.z);

    float  dx_top  = hf_cell.z * (hfg.z - hfg.w);
    float  dx_diff = mad(hf_cell.z, hfg.y, mad(-hf_cell.z, hfg.z - hfg.w, -(hf_cell.z * hfg.x)));
    float  dh_dx   = mad(dx_diff, ft.y, dx_top);

    float  dy_left = hf_cell.z * (hfg.x - hfg.w);
    float  dy_diff = hf_cell.z * ((hfg.y - hfg.z) - (hfg.x - hfg.w));
    float  dh_dy   = mad(dy_diff, ft.x, dy_left);

    float  cy2 = 2.0f * hf_cell.y;
    float  cx2 = 2.0f * hf_cell.x;
    float3 hf_n_raw = float3(cy2 * dh_dx, -cx2 * dh_dy, -(cy2 * cx2));
    float3 hf_n     = nv_gbuf_normalize_zero_safe(hf_n_raw);

    // Stage 3: View direction & distance-biased terrain normal
    float  pos_len2 = dot(inp.pos_rel, inp.pos_rel);
    float  dist     = sqrt(pos_len2);
    float  rdist    = rsqrt(pos_len2);
    float3 p_dir    = nv_gbuf_mul_zero_safe3(inp.pos_rel, rdist); // camera -> surface
    float3 v_dir    = -p_dir;                                      // surface -> camera

    float2 grass_cfg = cb_frame.Load<float2>(1900u); // .x = rough_mod_scale, .y = grass_density_bias
    float3 nbias_cfg = cb_frame.Load<float3>(1956u); // .x = dist_scale, .y = dist_bias, .z = view_pull

    float  dist_fade = saturate(mad(nbias_cfg.x, dist, nbias_cfg.y));
    float3 n_base    = mad(nrm_tex_rgb, 2.0f, -1.0f);
    float3 n_surf    = nv_gbuf_normalize_zero_safe(mad(-(p_dir * (macro_tex.y * dist_fade)), nbias_cfg.z, n_base));

    // Stage 4: Dynamic wind volume accumulation loop (cold-friendly [loop])
    float3 wind_acc = float3(0.0f, 0.0f, 0.0f);
    [branch]
    if (wind_cnt != 0u)
    {
        ByteAddressBuffer cb_wind_vols = rage_raw_srv(t0, 83u); // +2656
        float dz_above = world_pos.z - hf_z;
        float dz_below = hf_z - world_pos.z;

        [loop]
        for (uint wi = 0u; wi < wind_cnt; ++wi)
        {
            uint   off  = wi * 144u;
            uint4  w128 = cb_wind_vols.Load<uint4>(off + 128u);
            float3 w0   = cb_wind_vols.Load<float3>(off);
            float2 w24  = cb_wind_vols.Load<float2>(off + 24u);

            float2 w_uv = float2(
                w24.x * (world_pos.x - w0.x),
                mad(-(world_pos.y - w0.y), w24.y, 1.0f));
            float  w_lod = asfloat(w128.y) * (world_pos.z - w0.z);
            float3 ws    = nv_gbuf_bindless_tex2d(w128.w).SampleLevel(g_s3, w_uv, w_lod).xyz;

            float3 w64  = cb_wind_vols.Load<float3>(off + 64u);
            float3 w80  = cb_wind_vols.Load<float3>(off + 80u);
            float3 w96  = cb_wind_vols.Load<float3>(off + 96u);
            float3 w112 = cb_wind_vols.Load<float3>(off + 112u);
            float4 w36  = cb_wind_vols.Load<float4>(off + 36u);
            float3 w52  = cb_wind_vols.Load<float3>(off + 52u);

            float3 wv = mad(saturate((ws - w64) * w80), w112, w96);
            if (w128.z == 1u)
            {
                float l2 = dot(wv.xy, wv.xy);
                float rl = (l2 > kTerNormEps) ? rsqrt(l2) : 0.0f;
                wv.xy *= rl;
            }
            else if (w128.z == 2u)
            {
                float l2 = dot(wv, wv);
                float rl = (l2 > kTerNormEps) ? rsqrt(l2) : 0.0f;
                wv *= rl;
            }

            float t_abv = saturate((dz_above - w52.y) * w52.z);
            float t_blw = saturate((dz_below + w36.w) * w52.x);
            float w_xy  = (t_abv > 0.0f) ? (w36.y * t_abv) : (w36.x * t_blw);
            float w_z   = (w36.z * wv.z) * (1.0f - max(t_abv, t_blw));
            float w_en  = (t_abv < 1.0f) ? asfloat(w128.x) : 0.0f;

            wind_acc = mad(w_en, float3(w_xy * wv.x, w_xy * wv.y, w_z), wind_acc);
        }
    }

    // Add global wind & project onto terrain tangent plane
    float4 gw_dir = cb_wind.Load<float4>(160u);
    float2 gw_amp = cb_wind.Load<float2>(176u);
    float  gw_s   = lerp(gw_amp.x, gw_amp.y, saturate(gw_dir.w * world_pos.z));
    float3 wind   = wind_acc + gw_dir.xyz * gw_s;

    float  w_dot_n = dot(hf_n, wind);
    float3 wind_t  = mad(hf_n, -w_dot_n, wind);
    float  wt_l2   = dot(wind_t, wind_t);
    float  w_len   = sqrt(dot(wind, wind));
    float2 wind_proj_xy = (wt_l2 > kTerWindTanEps) ? (wind_t.xy * (rsqrt(wt_l2) * w_len)) : float2(0.0f, 0.0f);

    float3 bend_cfg = cb_wind.Load<float3>(224u);
    float  bend_w   = bend_cfg.z * saturate(((hf_z - world_pos.z) + bend_cfg.x) * bend_cfg.y);
    float2 wind_xy  = lerp(wind.xy, wind_proj_xy, bend_w);

    // Stage 5: Wind-advected grass micro-normal & blade-glint perturbation
    float2 ao_gain   = cb_frame.Load<float2>(320u);
    float4 gr_1852   = cb_frame.Load<float4>(1852u); // .xy=dist_fade, .z=cell_freq, .w=cell_step
    float4 gr_1868   = cb_frame.Load<float4>(1868u); // .x=lo, .y=hi, .z=span, .w=ao_min
    float4 gr_1884   = cb_frame.Load<float4>(1884u); // .x=ao_max, .y=dens_scale, .z=nrm_str, .w=subsurf_mod
    float4 ao_cfg    = cb_frame.Load<float4>(304u);

    float  grass_dens = saturate((macro_tex.x + grass_cfg.y) * nv_gbuf_rcp_posinf(grass_cfg.y + 1.0f));
    float  dens4      = 4.0f * grass_dens;
    float  bend_sc    = (0.25f * hf_cell.w) * max(0.1000000015f, 0.25f * floor(dens4));

    float  cell_t     = floor(nv_gbuf_mul_zero_safe(gr_1852.z * dist, rcp(gr_1852.w)));
    float  inv_cell   = rcp(gr_1852.w * (cell_t + 1.0f));
    float2 gr_uv      = float2(
        nv_gbuf_mul_zero_safe(mad(bend_sc, wind_xy.x, world_pos.x), inv_cell),
        nv_gbuf_mul_zero_safe(mad(bend_sc, wind_xy.y, world_pos.y), inv_cell));

    Texture2D<float4> grass_tex = nv_gbuf_table_tex2d(t0, 137u); // +4384
    float3 gr_s = grass_tex.SampleLevel(g_s4, gr_uv, 0.0f).xyz;

    // Frisvad ONB around v_dir = -p_dir
    float  v_sgn = (v_dir.z >= 0.0f) ? 1.0f : -1.0f;
    float  v_inv = rcp(v_sgn + v_dir.z);
    float  v_a   = nv_gbuf_mul_zero_safe(v_dir.y, v_inv);
    float  v_b   = nv_gbuf_mul_zero_safe(v_dir.x, v_a);
    float  v_t0x = mad(v_dir.x * (v_dir.x * v_sgn), v_inv, -1.0f);
    float  v_t0y = v_b;
    float  v_t0z = v_dir.x * v_sgn;
    float  v_t1x = v_b * v_sgn;
    float  v_t1y = mad(v_a, v_dir.y, -v_sgn);
    float  v_t1z = v_dir.y;

    float2 gr_nxy = mad(gr_s.xy, 2.0f, -1.0f) * gr_1884.z;
    float3 gr_n_raw = float3(
        mad(gr_nxy.y, v_t0y, mad(gr_nxy.x, v_t0x, v_dir.x)),
        mad(gr_nxy.y, v_t1y, mad(gr_nxy.x, v_t1x, v_dir.y)),
        mad(gr_nxy.y, v_t1z, mad(gr_nxy.x, v_t0z, v_dir.z)));
    float3 gr_n = gr_n_raw * rsqrt(dot(gr_n_raw, gr_n_raw));

    float  gr_lo   = lerp(gr_1868.x, gr_1868.y, saturate(dens4));
    float  gr_min  = saturate(gr_lo * gr_s.z);
    float  gr_max  = saturate((gr_lo + gr_1868.z) * gr_s.z);
    float  gr_cov  = saturate((macro_tex.y - gr_min) * nv_gbuf_rcp_posinf(gr_max - gr_min));

    float3 n_mid   = lerp(n_surf, gr_n, gr_cov);
    n_mid         *= rsqrt(dot(n_mid, n_mid));

    float  gr_df   = saturate(mad(dist, gr_1852.x, gr_1852.y));
    float  gr_w    = saturate(grass_dens * nv_gbuf_rcp_posinf(gr_1884.y)) * gr_df;
    float3 n_comb  = nv_gbuf_normalize_zero_safe(lerp(n_surf, n_mid, gr_w));

    float  ao_add  = lerp(gr_1868.w, gr_1884.x, saturate(kTerFourThirds * (grass_dens - 0.25f))) * gr_cov;
    float  dist_t  = saturate((dist - ao_cfg.z) * nv_gbuf_rcp_posinf(ao_cfg.w - ao_cfg.z));
    float  gain_t  = nv_gbuf_schlick_gain(dist_t, ao_gain.x, ao_gain.y);
    float  ao_dist = mad(ao_cfg.y - ao_cfg.x, gain_t, ao_cfg.x);

    float  ndotv_0 = dot(n_comb, v_dir);
    float  vn_dot  = max(kTerNdotVMin, ndotv_0);
    float  ao_raw  = ao_dist * ((spec_tex.x + kTerAoBaseBias) + ao_add);
    float  ao_val  = nv_gbuf_mul_zero_safe(ao_raw * rcp(vn_dot) * gr_df, rcp(kTerAoNormScale * ao_cfg.y));

    float  gr_mod  = (mad(gr_s.z, 2.0f, -1.0f) * gr_df) * gr_cov;
    float  rough_0 = saturate(mad(grass_cfg.x, gr_mod, 1.0f - spec_tex.y));
    float  subsurf = saturate(mad(gr_mod, gr_1884.w, macro_tex.y));

    // Distant specular grass glint perturbation
    float2 glint_d = cb_frame.Load<float2>(1932u);
    float  glint_f = saturate(mad(dist, glint_d.x, glint_d.y));

    float3 world_n = n_comb;
    float  ndotv   = ndotv_0;
    [branch]
    if (glint_f != 0.0f)
    {
        float4 gl_cfg = cb_frame.Load<float4>(1940u); // .x=freq, .y=step, .z=sub_min, .w=strength
        float  gl_t   = floor(nv_gbuf_mul_zero_safe(gl_cfg.x * dist, rcp(gl_cfg.y)));
        float  gl_inv = rcp(gl_cfg.x * (gl_t + 1.0f));
        float2 gl_uv  = float2(
            nv_gbuf_mul_zero_safe(world_pos.x + world_pos.z, gl_inv),
            nv_gbuf_mul_zero_safe(world_pos.y + world_pos.z, gl_inv));
        float3 gl_s   = grass_tex.SampleLevel(g_s4, gl_uv, 0.0f).xyz;

        // Frisvad ONB around n_comb (y, x, z convention matching Oracle)
        float  ns   = (n_comb.z >= 0.0f) ? 1.0f : -1.0f;
        float  ni   = rcp(ns + n_comb.z);
        float  na   = nv_gbuf_mul_zero_safe(n_comb.y, ni);
        float  nb   = nv_gbuf_mul_zero_safe(n_comb.x, na);
        float3 nt0  = float3(mad(n_comb.x * (n_comb.x * ns), ni, -1.0f), nb, n_comb.x * ns);
        float3 nt1  = float3(nb * ns, mad(na, n_comb.y, -ns), n_comb.y);

        // Project v_dir into n_comb local frame
        float  vx_l = mad(n_comb.y, v_dir.z, mad(nt1.y, v_dir.y, nt1.x * v_dir.x));
        float  vy_l = mad(nt0.z,    v_dir.z, mad(nt0.y, v_dir.y, nt0.x * v_dir.x));
        float3 v_loc = nv_gbuf_normalize_zero_safe(float3(vx_l, vy_l, ndotv_0));

        float  sin_a, cos_a;
        nv_gbuf_sincos_turns(gl_s.y, sin_a, cos_a);
        float  proj = mad(cos_a, v_loc.y, nv_gbuf_mul_zero_safe(sin_a, v_loc.x));
        float  p2   = proj * proj;
        float  d2   = mad(v_loc.z, v_loc.z, p2);
        float  inv_d2 = rcp(d2);
        float  c2   = mad(mad(-p2, inv_d2, 1.0f), gl_s.x, nv_gbuf_mul_zero_safe(p2, inv_d2));
        float  sc   = sqrt(c2);
        float  ss   = sqrt(1.0f - c2);

        float  sa_s = nv_gbuf_mul_zero_safe(ss, sin_a);
        float  ca_s = nv_gbuf_mul_zero_safe(ss, cos_a);
        float3 g_n_raw = float3(
            mad(sc, n_comb.x, mad(sa_s, nt1.x, nv_gbuf_mul_zero_safe(ca_s, nt0.x))),
            mad(sc, n_comb.y, mad(sa_s, nt1.y, nv_gbuf_mul_zero_safe(ca_s, nt0.y))),
            mad(sc, n_comb.z, mad(sa_s, nt1.z, nv_gbuf_mul_zero_safe(ca_s, nt0.z))));
        float3 g_n = g_n_raw * rsqrt(dot(g_n_raw, g_n_raw));

        float  sub_t = saturate((subsurf - gl_cfg.z) * nv_gbuf_rcp_posinf(-gl_cfg.z));
        float  gl_w  = gl_cfg.w * ((gl_s.z * glint_f) * sub_t);
        world_n      = lerp(n_comb, g_n, gl_w);
#if TER_HAS_WETNESS
        ndotv        = dot(world_n, v_dir);
#endif
    }

    // Stage 6: Optional World Wetness / Puddle & Grazing Roughness
#if TER_HAS_WETNESS
    ByteAddressBuffer cb_env = rage_raw_srv(t0, 50u); // +1600
    ByteAddressBuffer cb_ent = rage_raw_srv(t1, t1_ent_slot);

    float  f1    = saturate(1.0f - ndotv);
    float  f2    = f1 * f1;
    float  f4    = f2 * f2;
    float  f8    = f4 * f4;
    float  f10   = f8 * f2;
    float  graz_r = mad(f10, mad(2.0f * spec_tex.z, rough_0, -rough_0), rough_0);

    uint2  env_p500 = cb_env.Load<uint2>(500u);
    uint4  env_536  = cb_env.Load<uint4>(536u);
    float4 env_384  = cb_env.Load<float4>(384u);
    float4 env_400  = cb_env.Load<float4>(400u);
    float4 env_764  = cb_env.Load<float4>(764u);
    float2 env_780  = cb_env.Load<float2>(780u);
    float  env_800  = cb_env.Load<float>(800u);

    float  wet_uv_scale = asfloat(env_536.x);
    float  pud_thresh   = asfloat(env_536.y);
    float2 pud_minmax   = nv_gbuf_unpack_f16x2(env_536.z);
    float2 wet_minmax   = nv_gbuf_unpack_f16x2(env_536.w);
    float  wet_scale    = kNvGbufWetBias - f16tof32(env_p500.y >> 16);
    float  wet_slope_o  = f16tof32(env_p500.x >> 16);

    float2 wet_uv   = mad(wet_uv_scale, world_pos.xy, 0.5f);
    float2 mask_uv  = float2(mad(env_384.y, world_pos.x, env_384.w),
                             mad(env_384.z, world_pos.y, env_400.x));
    float2 noise_uv = world_pos.xy * (2.0f * env_800);

    float2 wet_raw = nv_gbuf_table_tex2d(t0,  98u).SampleLevel(g_s4, wet_uv,   0.0f).xy;
    float  rain_m  = nv_gbuf_table_tex2d(t0, 131u).SampleLevel(g_s3, mask_uv,  0.0f).x;
    float  noise_s = nv_gbuf_table_tex2d(t0, 133u).SampleLevel(g_s4, noise_uv, 0.0f).x;

    float wet_clamped = clamp(wet_raw.x, wet_minmax.x, wet_minmax.y);
    float pud_clamped = clamp(wet_raw.y, pud_minmax.x, pud_minmax.y);

    float por_inv   = saturate(env_780.y * 0.5f);
    float slope_a   = saturate((world_n.z - env_764.x) * nv_gbuf_rcp_posinf(1.0f - env_764.x));
    float slope_b   = saturate((world_n.z - env_764.y) * nv_gbuf_rcp_posinf(1.0f - env_764.y));
    float slope_pud = max(slope_a, por_inv * slope_b);

    float pud_t     = saturate((pud_clamped - pud_thresh) * nv_gbuf_rcp_posinf(1.0f - pud_thresh));
    float macro_z8  = saturate(8.0f * (macro_tex.z - 0.125f));
    float pud_curve = mad(mad(-pud_t, pud_t, sqrt(pud_t)), macro_z8, pud_t * pud_t);
    float pud_noise = mad(env_400.w, mad(noise_s, 2.0f, -1.0f), lerp(env_400.y, env_400.z, rain_m));
    float pud_mod   = mad(env_384.x, max(0.0f, mad(macro_z8, 2.0f, -1.0f)) * pud_t, pud_noise);
    float pud_mask  = (pud_curve * saturate(pud_mod * saturate(20.0f * rain_m))) * slope_pud;

    float slope_wet = saturate(5.0f * (world_n.z - wet_slope_o));
    float wet_base  = wet_scale * (slope_wet * wet_clamped);
    float wet_por   = saturate(kTerFourThirds * (macro_tex.z - 0.25f));

    float edge_fade = 1.0f;
    [branch]
    if (macro_tex.z <= 0.125f)
    {
        uint   p860    = cb_env.Load<uint>(860u);
        float2 e_cfg   = nv_gbuf_unpack_f16x2(p860);
        float  mz_8    = saturate(8.0f * macro_tex.z);
        float  e_noise = nv_gbuf_table_tex2d(t0, 133u).SampleLevel(g_s4, world_pos.xy * e_cfg.y, 0.0f).x;
        float  e_ramp  = saturate(((mz_8 - 1.0f) + e_cfg.x) * nv_gbuf_rcp_posinf(e_cfg.x));
        edge_fade      = max(mz_8, saturate(mad(e_noise, e_ramp, mz_8)));
    }

    float2 env_836 = cb_env.Load<float2>(836u);
    float  env_352 = cb_env.Load<float>(352u);
    float3 env_824 = cb_env.Load<float3>(824u);
    uint2  env_852 = cb_env.Load<uint2>(852u);
    uint   ent_f   = cb_ent.Load<uint>(12u);

    float  nz_up    = saturate(mad(world_n.z, 64.0f, -63.0f));
    float  rain_slp = max(saturate((env_764.z + nz_up) * env_764.w),
                          por_inv * saturate((world_n.z - env_780.x) * nv_gbuf_rcp_posinf(1.0f - env_780.x)));

    float  por_t1 = saturate(nv_gbuf_mul_zero_safe(wet_por - env_824.y, rcp(env_836.x)));
    float  por_t2 = saturate(nv_gbuf_mul_zero_safe(wet_por - env_824.z, rcp(env_836.y)));
    float2 r_w1   = nv_gbuf_unpack_f16x2(env_852.x);
    float2 r_w2   = nv_gbuf_unpack_f16x2(env_852.y);

    float  rw1 = saturate(max(r_w1.x, mad(r_w1.y - r_w1.x, por_t1, r_w1.x)));
    float  rw2 = saturate(env_824.x * saturate((por_t2 - r_w2.x) * nv_gbuf_rcp_posinf(r_w2.y - r_w2.x)));

    float  ent_w = float(ent_f & 0xFFu) * kNvGbufInv255;
    bool   ent_dry_mode = ((ent_f >> 11) & 1u) != 0u;

    float  wet_a = saturate(max(wet_base, wet_scale * rw1) * edge_fade);
    float  wet_b = min(edge_fade, max(pud_mask, rain_slp * mad(mad(-wet_scale, rw1, rw2), rw2, wet_scale * rw1)));
    float  wet_c = max(saturate(max(wet_a, wet_b)), ent_dry_mode ? 0.0f : (wet_scale * ent_w));
    float  dry_m = max(env_352, ent_dry_mode ? ent_w : 0.0f);
    float  wet_final = clamp(mad(-saturate(mad(-10.0f, wet_c, 1.0f)), dry_m, wet_c), -1.0f, 1.0f);
#else
    float  graz_r    = rough_0;
    float  wet_final = 0.0f;
#endif

    // Stage 7: Helper-lane-aware quad subsurf check + Specular AA + IGN dither
    uint   frame_idx = cb_frame.Load<uint>(1520u);
    float  ign       = nv_gbuf_ign(inp.sv_pos.xy, frame_idx, 19u);
    float  dither    = mad(ign, kNvGbufTwoOver255, kNvGbufNegInv255);

    uint is_helper  = IsHelperLane() ? 1u : 0u;
    uint h_x        = is_helper + QuadReadAcrossX(is_helper);
    uint h_y        = QuadReadAcrossY(h_x);
    bool any_helper = (h_x != (0u - h_y));
    bool has_sub;
    if (!any_helper)
    {
        float s_x = subsurf + QuadReadAcrossX(subsurf);
        has_sub   = ((s_x + QuadReadAcrossY(s_x)) > 0.0f);
    }
    else
    {
        has_sub = (subsurf > 0.0f);
    }

    float3 dndx     = ddx_coarse(world_n);
    float3 dndy     = ddy_coarse(world_n);
    float  curv     = dot(dndx, dndx) + dot(dndy, dndy);
    float  aa_boost = cb_frame.Load<float>(1568u) + 1.0f;
    float  aa_rough = sqrt(min(kNvGbufSpecAaMaxVar, (kNvGbufInvTwoPi * curv) * aa_boost));
    float  smooth_o = saturate(1.0f - (graz_r + aa_rough));

    // Stage 8: AO sign-sqrt, dielectric F0, 12+12 oct normal, motion vector, 5-RTV export
    float  ao_ssq  = asfloat((asuint(ao_val) & 0x80000000u) | (asuint(sqrt(abs(ao_val))) & 0x7FFFFFFFu));
    float  ao_enc  = saturate(mad(ao_ssq, 0.5f, 0.5f));

    float2 lum_range = cb_frame.Load<float2>(1728u);
    float  max_ch    = max(max(alb_rgb.x, alb_rgb.y), alb_rgb.z);
    float  lum_t     = saturate((max_ch - lum_range.x) * nv_gbuf_rcp_posinf(lum_range.y - lum_range.x));
    float  f0_val    = sqrt(1.0f - sqrt(mad(-kNvGbufDielectricF0, lum_t, 1.0f)));

    float3 oct_enc     = nv_gbuf_encode_oct12x12_unorm8x3(world_n);
    float2 jitter_half = cb_cam.Load<float2>(68u) * 0.5f;
    float2 mv          = nv_gbuf_compute_motion_vector(inp.prev_clip, inp.sv_pos.xy, jitter_half);

    PSOutput o;
    o.gbuf0 = float4(alb_rgb, has_sub ? kTerTagSubsurf : kTerTagPlain);
    o.gbuf1 = float4(smooth_o, oct_enc);
    o.gbuf2 = float4(f0_val, f0_val, f0_val, has_sub ? subsurf : 0.5f);
    o.gbuf3 = float4(saturate(ao_enc + dither), saturate(wet_final + dither), 1.0f, 1.0f);
    o.gbuf4 = mv;
    return o;
}
