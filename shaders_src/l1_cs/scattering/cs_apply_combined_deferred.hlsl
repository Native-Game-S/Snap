// Clean-room HLSL rewrite for GTA VI Native PC (zero GPL mix-in, zero runtime bridge).
// Shader: scattering_transmittance_system:CS_ApplyCombinedDeferred_1e5750b4_Wrapped
// Key:    c557e10e99f864c803125be670be4390 (L1-A #26 hotspot; byte-identical to 76e419dde536)
// ABI:    Route A (rage_abi.hlsli) — 4 user-data DWORDs, 2 static samplers (s0, s1), 0 dynamic handles.

#include "rage_abi.hlsli"
#include "rage_wave.hlsli"

SamplerState g_sampler_point  : register(s0, space0);
SamplerState g_sampler_linear : register(s1, space0);

static const float3 kScatLumaWeights = float3(0.21250000596046448f, 0.715399980545044f, 0.07209999859333038f);

// 9-tap 3x3 ring search offsets packed as 2-bit axis codes (0=-1, 1=0, 2=+1):
// (-1,+1),(+1,+1),(+1,-1),(-1,-1),(-1,0),(0,+1),(+1,0),(0,-1),(0,0)
inline float2 GetSearchOffset(uint k)
{
    uint sh = k << 1;
    int ox = int((0x16428u >> sh) & 3u) - 1;
    int oy = int((0x1190Au >> sh) & 3u) - 1;
    return float2(float(ox), float(oy));
}

inline void EvalVolumetricFog(
    uint t0_base,
    uint t1_base,
    uint2 pix,
    uint2 tile_coord,
    uint bit_mask,
    float2 uv,
    float lin_z,
    bool is_sky,
    bool mask_is_zero,
    out float3 out_trans,
    out float3 out_inscatter)
{
    Texture2DArray<float4> blue_noise_tex = ResourceDescriptorHeap[rage_table_view_slot(t0_base, 75u, RAGE_NULL_SRV_TEX2D_ARR)];
    Texture2D<float4>      vol_trans_tex  = ResourceDescriptorHeap[rage_table_view_slot(t1_base, 3u, RAGE_NULL_SRV_TEX2D)];
    Texture2D<float4>      vol_insc_tex   = ResourceDescriptorHeap[rage_table_view_slot(t1_base, 2u, RAGE_NULL_SRV_TEX2D)];
    Texture2D<float4>      vol_depth_tex  = ResourceDescriptorHeap[rage_table_view_slot(t1_base, 4u, RAGE_NULL_SRV_TEX2D)];

    ByteAddressBuffer cb_tile = rage_raw_srv(t0_base, 9u);
    ByteAddressBuffer cb_fog  = rage_raw_srv(t0_base, 101u);
    ByteAddressBuffer cb_view = rage_raw_srv(t1_base, 0u);
    ByteAddressBuffer cb_exp  = rage_raw_srv(t0_base, 6u);

    // Temporal blue-noise jitter scaled by local volume transmittance alpha & linear depth.
    uint frame_idx = cb_tile.Load<uint>(1520u) & 15u;
    uint2 bn_xy = pix & 63u;
    float bn0 = blue_noise_tex.Load(int4(bn_xy.x, bn_xy.y, 0, 0)).x;
    float bn1 = blue_noise_tex.Load(int4(bn_xy.y, bn_xy.x, 0, 0)).x;

    float2 inv_vol_res  = cb_fog.Load<float2>(432u);
    float2 jitter_lo_hi = cb_fog.Load<float2>(1264u);
    float3 jitter_cfg   = cb_fog.Load<float3>(1280u);

    float4 alpha_g = vol_trans_tex.GatherAlpha(g_sampler_point, uv);
    float4 alpha_s = mad(alpha_g, 3.0f, 1.0f);
    float max_alpha = max(max(alpha_s.x, alpha_s.y), max(alpha_s.z, alpha_s.w)) - 1.0f;
    float t_alpha = min(3.0f, max_alpha);

    float dist_t = saturate(mad(lin_z, jitter_cfg.y, jitter_cfg.z));
    float jitter_span = mad(jitter_cfg.x - jitter_lo_hi.y, dist_t, jitter_lo_hi.y - jitter_lo_hi.x);
    float jitter_scale = mad(jitter_span, mad(-0.3333333432674408f, t_alpha, 1.0f), jitter_lo_hi.x);

    precise float2 jitter_raw = float2(
        frac(mad(0.6180340051651001f, float(frame_idx), bn0)),
        frac(mad(0.6180340051651001f, float(frame_idx), bn1))) * jitter_scale;
    precise float2 jitter_uv = jitter_raw * inv_vol_res;

    // For sky pixels (raw_depth <= 0), intersect view ray against planet atmosphere sphere.
    float eff_z = lin_z;
    if (is_sky)
    {
        float planet_r = cb_fog.Load<float>(2332u);
        ByteAddressBuffer cb_sky = rage_raw_srv(t1_base, 7u);
        float cam_alt = cb_sky.Load<float>(200u);

        float h = (planet_r + 1.0f) + max(cam_alt, 0.0f) - cam_alt;
        float c_term = mad(h, h, -(planet_r * planet_r));

        float2 ndc = float2(mad(uv.x, 2.0f, -1.0f), mad(uv.y, -2.0f, 1.0f));
        float3 r0 = cb_view.Load<float3>(16u);
        float3 r1 = cb_view.Load<float3>(28u);
        float3 r2 = cb_view.Load<float3>(40u);

        float3 ray = float3(
            mad(r0.x, ndc.x, mad(r0.y, ndc.y, r0.z)),
            mad(r1.x, ndc.x, mad(r1.y, ndc.y, r1.z)),
            mad(r2.x, ndc.x, mad(r2.y, ndc.y, r2.z)));

        float a = mad(ray.z, ray.z, mad(ray.x, ray.x, ray.y * ray.y));
        float b = mad(h, ray.z, h * ray.z);
        float disc = mad(b, b, (-4.0f * a) * c_term);

        float t0 = -1.0f;
        float t1 = -1.0f;
        if (a != 0.0f && disc >= 0.0f)
        {
            float sq = sqrt(disc);
            float inv_2a = rcp(a + a);
            t0 = (-b - sq) * inv_2a;
            t1 = (sq - b) * inv_2a;
        }

        float max_sky_z = planet_r + planet_r;
        eff_z = (t0 < 0.0f && t1 < 0.0f) ? max_sky_z : min(min(max_sky_z, t0), t1);
    }

    // 4-tap jittered bilateral upsample of screen-space volumetric fog.
    float far_clip = cb_view.Load<float>(56u);
    float2 c0 = float2(mad(-0.5f, jitter_uv.x, uv.x), mad( 0.5f, jitter_uv.y, uv.y));
    float2 c1 = float2(mad( 0.5f, jitter_uv.x, uv.x), mad( 0.5f, jitter_uv.y, uv.y));
    float2 c2 = float2(mad( 0.5f, jitter_uv.x, uv.x), mad(-0.5f, jitter_uv.y, uv.y));
    float2 c3 = float2(mad(-0.5f, jitter_uv.x, uv.x), mad(-0.5f, jitter_uv.y, uv.y));

    float4 d = float4(
        vol_depth_tex.SampleLevel(g_sampler_linear, c0, 0.0f).x,
        vol_depth_tex.SampleLevel(g_sampler_linear, c1, 0.0f).x,
        vol_depth_tex.SampleLevel(g_sampler_linear, c2, 0.0f).x,
        vol_depth_tex.SampleLevel(g_sampler_linear, c3, 0.0f).x);

    bool sky_z = (eff_z > far_clip);
    float4 dz = abs(d - eff_z);
    if (sky_z)
    {
        if (d.x > far_clip) dz.x = 0.0f;
        if (d.y > far_clip) dz.y = 0.0f;
        if (d.z > far_clip) dz.z = 0.0f;
        if (d.w > far_clip) dz.w = 0.0f;
    }

    float4 rel_err = dz * rcp(max(d, 9.999999747378752e-06f));
    bool4 valid = (rel_err < 0.25f);

    float3 trans = float3(0.0f, 0.0f, 0.0f);
    float3 insc  = float3(0.0f, 0.0f, 0.0f);

    if (any(valid))
    {
        float cnt = 0.0f;
        if (valid.x)
        {
            insc  += vol_insc_tex.SampleLevel(g_sampler_linear, c0, 0.0f).xyz;
            trans += vol_trans_tex.SampleLevel(g_sampler_linear, c0, 0.0f).xyz;
            cnt += 1.0f;
        }
        if (valid.y)
        {
            insc  += vol_insc_tex.SampleLevel(g_sampler_linear, c1, 0.0f).xyz;
            trans += vol_trans_tex.SampleLevel(g_sampler_linear, c1, 0.0f).xyz;
            cnt += 1.0f;
        }
        if (valid.z)
        {
            insc  += vol_insc_tex.SampleLevel(g_sampler_linear, c2, 0.0f).xyz;
            trans += vol_trans_tex.SampleLevel(g_sampler_linear, c2, 0.0f).xyz;
            cnt += 1.0f;
        }
        if (valid.w)
        {
            insc  += vol_insc_tex.SampleLevel(g_sampler_linear, c3, 0.0f).xyz;
            trans += vol_trans_tex.SampleLevel(g_sampler_linear, c3, 0.0f).xyz;
            cnt += 1.0f;
        }
        float inv_cnt = rcp(cnt);
        insc  = float3(insc.x == 0.0f ? 0.0f : insc.x * inv_cnt,
                       insc.y == 0.0f ? 0.0f : insc.y * inv_cnt,
                       insc.z == 0.0f ? 0.0f : insc.z * inv_cnt);
        trans = float3(trans.x == 0.0f ? 0.0f : trans.x * inv_cnt,
                       trans.y == 0.0f ? 0.0f : trans.y * inv_cnt,
                       trans.z == 0.0f ? 0.0f : trans.z * inv_cnt);
    }
    else
    {
        // Fallback 1: 3x3 ring search at full volume-texel stride, stopping once 4 valid taps found.
        float cnt = 0.0f;
        [loop]
        for (uint k = 0u; k < 9u; ++k)
        {
            float2 sc = mad(inv_vol_res, GetSearchOffset(k), uv);
            float dk = vol_depth_tex.SampleLevel(g_sampler_linear, sc, 0.0f).x;
            float rk = abs(dk - eff_z) * rcp(max(dk, 9.999999747378752e-06f));
            if (rk < 0.25f)
            {
                insc  += vol_insc_tex.SampleLevel(g_sampler_linear, sc, 0.0f).xyz;
                trans += vol_trans_tex.SampleLevel(g_sampler_linear, sc, 0.0f).xyz;
                cnt += 1.0f;
                if (cnt == 4.0f)
                {
                    break;
                }
            }
        }

        if (cnt > 0.0f)
        {
            float inv_cnt = rcp(cnt);
            insc  *= inv_cnt;
            trans *= inv_cnt;
        }
        else
        {
            // Fallback 2: sample 3D frustum volume LUTs directly.
            ByteAddressBuffer cb_vol3d = rage_raw_srv(t0_base, 8u);
            Texture3D<float4> vol3d_trans = ResourceDescriptorHeap[rage_table_view_slot(t0_base, 38u, RAGE_NULL_SRV_TEX3D)];
            Texture3D<float4> vol3d_insc  = ResourceDescriptorHeap[rage_table_view_slot(t0_base, 78u, RAGE_NULL_SRV_TEX3D)];

            float max_z = cb_vol3d.Load<float>(576u);
            float2 log_cfg = cb_vol3d.Load<float2>(592u);
            float pre_exp = cb_exp.Load<float>(4u);

            float zn = (eff_z == 0.0f) ? 0.0f : saturate(eff_z * rcp(max_z));
            float w_log = log2(mad(zn, log_cfg.y, 1.0f));
            float w_coord = (log_cfg.x == 0.0f) ? 0.0f : (log_cfg.x * w_log);

            insc  = vol3d_insc.SampleLevel(g_sampler_linear, float3(uv, w_coord), 0.0f).xyz * pre_exp;
            trans = vol3d_trans.SampleLevel(g_sampler_linear, float3(uv, w_coord), 0.0f).xyz;
        }
    }

    // Apply exposure scale to inscattering.
    float2 exp_mul = cb_exp.Load<float2>(0u);
    insc = (insc * exp_mul.x) * exp_mul.y;

    // Optional interior/entity FogMod attenuation (non-sky pixels only).
    if (!is_sky)
    {
        float4 fm_cfg = cb_fog.Load<float4>(2944u); // (strength, near_scale, z_start, z_end)
        if (fm_cfg.x > 0.0f)
        {
            Texture2D<float4> gbuf_id_tex = ResourceDescriptorHeap[rage_table_view_slot(t0_base, 69u, RAGE_NULL_SRV_TEX2D)];
            float2 id_zw = gbuf_id_tex.Load(int3(pix, 0)).zw;
            uint id16 = uint(id_zw.x * 255.0f) | (uint(id_zw.y * 255.0f) << 8);
            if (id16 != 65535u)
            {
                ByteAddressBuffer obj_buf = rage_raw_srv(t0_base, 16u);
                ByteAddressBuffer mat_buf = rage_raw_srv(t0_base, 1u);
                uint obj_word  = obj_buf.Load<uint>(id16 * 48u + 12u);
                uint mat_flags = mat_buf.Load<uint>((obj_word >> 16) * 32u + 4u);
                if ((mat_flags & 32772u) == 4u)
                {
                    Texture2D<float4> fm_mask_tex = ResourceDescriptorHeap[rage_table_view_slot(t0_base, 23u, RAGE_NULL_SRV_TEX2D)];
                    uint fm_word = asuint(fm_mask_tex.Load(int3(tile_coord, 0)).x);
                    bool fm_bit_set = ((fm_word & bit_mask) != 0u);
                    bool apply_fm = mask_is_zero ? (!fm_bit_set) : fm_bit_set;
                    if (apply_fm)
                    {
                        float inv_span = rcp(max(9.999999747378752e-05f, fm_cfg.w - fm_cfg.z));
                        float t = saturate((lin_z - fm_cfg.z) * inv_span);
                        float factor = mad(fm_cfg.y - 1.0f, t, 1.0f);
                        float w_insc  = mad(-fm_cfg.x, factor, 1.0f);
                        float w_trans = fm_cfg.x * factor;
                        insc  *= w_insc;
                        trans = mad(w_trans, 1.0f - trans, trans);
                    }
                }
            }
        }
    }

    out_trans = trans;
    out_inscatter = insc;
}

[numthreads(8, 8, 1)]
void CS_ApplyCombinedDeferredAddFogMod(
    uint3 gid  : SV_GroupID,
    uint3 gtid : SV_GroupThreadID)
{
    uint t0_base = g_rage_table_base_bytes.x;
    uint t1_base = g_rage_table_base_bytes.y;

    uint2 pix = uint2((gid.x << 3) + gtid.x, (gid.y << 3) + gtid.y);

    ByteAddressBuffer cb_tile = rage_raw_srv(t0_base, 9u);
    ByteAddressBuffer cb_view = rage_raw_srv(t1_base, 0u);
    ByteAddressBuffer cb_fog  = rage_raw_srv(t0_base, 101u);

    Texture2D<float4> depth_tex     = ResourceDescriptorHeap[rage_table_view_slot(t1_base, 1u, RAGE_NULL_SRV_TEX2D)];
    Texture2D<float4> skip_mask_tex = ResourceDescriptorHeap[rage_table_view_slot(t0_base, 71u, RAGE_NULL_SRV_TEX2D)];

    uint2 tile_dim = cb_tile.Load<uint2>(900u);
    uint2 tile_coord = uint2(min(pix.x, tile_dim.x - 1u), min(pix.y >> 4, tile_dim.y - 1u));
    uint bit_mask = 1u << (pix.y & 15u);

    float raw_depth = depth_tex.Load(int3(pix, 0)).x;
    uint mask_word  = asuint(skip_mask_tex.Load(int3(tile_coord, 0)).x);

    float2 inv_res = cb_view.Load<float2>(76u);
    float2 proj    = cb_fog.Load<float2>(424u);
    float2 uv = (float2(pix) + 0.5f) * inv_res;
    float lin_z = proj.x * rcp((proj.y + 1.0f) - raw_depth);

    bool is_sky = (raw_depth <= 0.0f);
    bool mask_is_zero = ((mask_word & bit_mask) == 0u);

    float3 trans = float3(1.0f, 1.0f, 1.0f);
    float3 insc  = float3(0.0f, 0.0f, 0.0f);

    if (mask_is_zero)
    {
        EvalVolumetricFog(t0_base, t1_base, pix, tile_coord, bit_mask, uv, lin_z, is_sky, true, trans, insc);
    }
    else
    {
        Texture2D<float4> alt_depth_tex = ResourceDescriptorHeap[rage_table_view_slot(t1_base, 5u, RAGE_NULL_SRV_TEX2D)];
        float alt_raw = alt_depth_tex.Load(int3(pix, 0)).x;
        float2 alt_proj = cb_view.Load<float2>(8u);
        float alt_lin_z = alt_proj.x * rcp((alt_proj.y + 1.0f) - alt_raw);
        if (!(alt_lin_z > lin_z))
        {
            EvalVolumetricFog(t0_base, t1_base, pix, tile_coord, bit_mask, uv, lin_z, is_sky, false, trans, insc);
        }
    }

    RWTexture2D<float4> scene_uav = ResourceDescriptorHeap[rage_table_view_slot(t1_base, 6u, RAGE_NULL_UAV_TEX2D)];
    float4 dst = scene_uav[pix];
    float max_trans = max(max(trans.r, trans.g), trans.b);
    float luma_insc = mad(insc.b, kScatLumaWeights.b, mad(insc.g, kScatLumaWeights.g, insc.r * kScatLumaWeights.r));
    scene_uav[pix] = float4(mad(dst.rgb, trans, insc), mad(dst.a, max_trans, luma_insc));
}
