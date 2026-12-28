// Clean-room HLSL rewrite for GTA VI Native PC (zero GPL mix-in, zero runtime bridge).
// Shader: indirect_diffuse_lighting:CS_ScreenProbes_TemporalResolve_ReflectiveCaustics_a911b49c_Wrapped
// Key:    a3ab37da548ffa811c937735c8fe8058 (L1-A #4 hotspot)
// ABI:    Route A (rage_abi.hlsli) — 4 user-data DWORDs, 2 static samplers (s0, s1), 0 dynamic handles.

#include "rage_abi.hlsli"
#include "rage_wave.hlsli"

SamplerState g_sampler_point  : register(s0, space0);
SamplerState g_sampler_linear : register(s1, space0);

// Exact Rec.709-like luminance coefficients used by RAGE GI temporal tonemapping.
static const float3 kGiLumaWeights = float3(0.21250000596046448f, 0.715399980545044f, 0.07209999859333038f);

inline float Dot3Mad(float3 a, float3 b)
{
    return mad(a.z, b.z, mad(a.y, b.y, a.x * b.x));
}

inline float3 DecodeOctNormal(float2 oct)
{
    float nz = 1.0f - abs(oct.x) - abs(oct.y);
    float fold = saturate(-nz);
    float nx = oct.x + ((oct.x >= 0.0f) ? -fold : fold);
    float ny = oct.y + ((oct.y >= 0.0f) ? -fold : fold);
    float inv_len = rsqrt(mad(nz, nz, mad(nx, nx, ny * ny)));
    return float3(
        (nx == 0.0f) ? 0.0f : (nx * inv_len),
        (ny == 0.0f) ? 0.0f : (ny * inv_len),
        (nz == 0.0f) ? 0.0f : (nz * inv_len));
}

inline float2 EncodeOctNormalUnorm(float3 n)
{
    float inv_l1 = rcp((abs(n.y) + abs(n.x)) + abs(n.z));
    float ox = (n.x == 0.0f || inv_l1 == 0.0f) ? 0.0f : (n.x * inv_l1);
    float oy = (n.y == 0.0f || inv_l1 == 0.0f) ? 0.0f : (n.y * inv_l1);
    float neg_oz = (n.z == 0.0f || inv_l1 == 0.0f) ? 0.0f : (n.z * -inv_l1);
    float fold = saturate(neg_oz);
    float ex = mad(n.x, inv_l1, (ox >= 0.0f) ? fold : -fold);
    float ey = mad(n.y, inv_l1, (oy >= 0.0f) ? fold : -fold);
    return float2(mad(ex, 0.5f, 0.5f), mad(ey, 0.5f, 0.5f));
}

inline uint PackRgb9e5(float3 rgb)
{
    float3 c = clamp(rgb, 0.0f, 65408.0f);
    float max_c = max(max(c.r, c.g), max(c.b, asfloat(0x37800000u)));
    uint exp_bits = (asuint(max_c) + 0x07804000u) & 0x7F800000u;
    float scale = asfloat(exp_bits);
    uint r9 = asuint(scale + c.r) & 511u;
    uint g9 = asuint(scale + c.g);
    uint b9 = asuint(scale + c.b);
    uint e5 = (exp_bits << 4) + 0x10000000u;
    return (b9 << 18) | (g9 << 9) | r9 | e5;
}

inline float3 ApplyGiTonemap(float3 rgb, float tm_scale)
{
    float luma = Dot3Mad(rgb, kGiLumaWeights);
    float inv_denom = rcp(mad(tm_scale, luma, 1.0f));
    return float3(
        (rgb.r == 0.0f) ? 0.0f : (rgb.r * inv_denom),
        (rgb.g == 0.0f) ? 0.0f : (rgb.g * inv_denom),
        (rgb.b == 0.0f) ? 0.0f : (rgb.b * inv_denom));
}

inline float3 InvertGiTonemap(float3 rgb, float tm_scale)
{
    float luma = Dot3Mad(rgb, kGiLumaWeights);
    float inv_denom = rcp(mad(-luma, tm_scale, 1.0f));
    return float3(
        (rgb.r == 0.0f) ? 0.0f : (rgb.r * inv_denom),
        (rgb.g == 0.0f) ? 0.0f : (rgb.g * inv_denom),
        (rgb.b == 0.0f) ? 0.0f : (rgb.b * inv_denom));
}

inline float3 SqrtCompress(float3 c)
{
    return float3(
        (c.r > 1.0f) ? sqrt(c.r) : c.r,
        (c.g > 1.0f) ? sqrt(c.g) : c.g,
        (c.b > 1.0f) ? sqrt(c.b) : c.b);
}

inline float3 SqrtDecompress(float3 c)
{
    return float3(
        (c.r > 1.0f) ? (c.r * c.r) : c.r,
        (c.g > 1.0f) ? (c.g * c.g) : c.g,
        (c.b > 1.0f) ? (c.b * c.b) : c.b);
}

inline void ClearOutputs(uint t1_base, uint2 pix, uint pack_r9e5, float far_z)
{
    if (pack_r9e5 != 0u)
    {
        RWTexture2D<float4> out_rad_r9e5 = ResourceDescriptorHeap[rage_table_view_slot(t1_base, 23u, RAGE_NULL_UAV_TEX2D)];
        RWTexture2D<float4> out_cau_r9e5 = ResourceDescriptorHeap[rage_table_view_slot(t1_base, 20u, RAGE_NULL_UAV_TEX2D)];
        out_rad_r9e5[pix] = float4(0.0f, 0.0f, 0.0f, 0.0f);
        out_cau_r9e5[pix] = float4(0.0f, 0.0f, 0.0f, 0.0f);
    }
    else
    {
        RWTexture2D<float4> out_rad_f16 = ResourceDescriptorHeap[rage_table_view_slot(t1_base, 22u, RAGE_NULL_UAV_TEX2D)];
        RWTexture2D<float4> out_cau_f16 = ResourceDescriptorHeap[rage_table_view_slot(t1_base, 21u, RAGE_NULL_UAV_TEX2D)];
        out_rad_f16[pix] = float4(0.0f, 0.0f, 0.0f, 0.0f);
        out_cau_f16[pix] = float4(0.0f, 0.0f, 0.0f, 0.0f);
    }

    RWTexture2D<float4> out_depth = ResourceDescriptorHeap[rage_table_view_slot(t1_base, 16u, RAGE_NULL_UAV_TEX2D)];
    RWTexture2D<float4> out_norm  = ResourceDescriptorHeap[rage_table_view_slot(t1_base, 18u, RAGE_NULL_UAV_TEX2D)];
    out_depth[pix] = float4(far_z, far_z, far_z, far_z);
    out_norm[pix]  = float4(0.0f, 0.0f, 0.0f, 0.0f);
}

inline void EvalHistoryTap(
    int2 tap_coord,
    int2 max_coord,
    float tap_depth,
    uint tap_meta,
    float2 tap_oct_unorm,
    float bilinear_w,
    float lin_z,
    float prev_z_bias,
    float z_thresh,
    float norm_bias,
    float norm_motion_bias,
    float motion_s1,
    uint mat_class,
    float3 curr_n,
    out float out_w,
    out float out_rough,
    inout float io_w_sum,
    inout float io_norm_conf,
    inout float io_frames_sum,
    inout float io_motion_conf_sum)
{
    out_w = 0.0f;
    out_rough = 0.0f;

    if (tap_coord.x < 0 || tap_coord.y < 0 || tap_coord.x >= max_coord.x || tap_coord.y >= max_coord.y || tap_depth == 0.0f)
    {
        return;
    }

    float inv_z = rcp(max(9.999999747378752e-06f, lin_z));
    float dz = tap_depth - lin_z;
    float rel_z = min(abs(dz) * inv_z, abs(dz + prev_z_bias) * inv_z);

    uint prev_class = tap_meta >> 6;
    uint prev_rough_bin = (tap_meta >> 4) & 3u;
    uint prev_frames = tap_meta & 15u;

    out_rough = float(prev_rough_bin) * 0.3333333432674408f;
    float reject = (prev_class == mat_class) ? saturate(rel_z * z_thresh) : 1.0f;

    if (norm_bias > 0.0f)
    {
        float3 prev_n = DecodeOctNormal(mad(tap_oct_unorm, 2.0f, -1.0f));
        float ndot = Dot3Mad(prev_n, curr_n);

        if ((mat_class - 1u) < 2u)
        {
            float n_conf = saturate((ndot + (0.009999999776482582f - norm_motion_bias)) * 100.0f);
            io_norm_conf = max(io_norm_conf, n_conf);
        }
        else
        {
            io_norm_conf = 1.0f;
        }

        if (ndot < 0.75f)
        {
            reject = 1.0f;
        }
    }

    float depth_motion_penalty = saturate(rel_z * 64.0f);
    float w = bilinear_w * (1.0f - reject);
    float m_conf = mad(-0.5f * depth_motion_penalty, motion_s1, 1.0f);

    out_w = w;
    io_w_sum += w;
    io_frames_sum = mad(w, float(prev_frames), io_frames_sum);
    io_motion_conf_sum = mad(m_conf, w, io_motion_conf_sum);
}

[numthreads(8, 4, 1)]
void CS_ScreenProbes_TemporalResolve(
    uint3 gid  : SV_GroupID,
    uint3 gtid : SV_GroupThreadID)
{
    uint t0_base = g_rage_table_base_bytes.x;
    uint t1_base = g_rage_table_base_bytes.y;

    uint2 pix = uint2((gid.x << 3) + gtid.x, (gid.y << 2) + gtid.y);
    float2 pix_f = float2(pix);

    ByteAddressBuffer cb_tr = rage_raw_srv(t1_base, 28u);
    float4 dims = cb_tr.Load<float4>(16u); // (w, h, inv_w, inv_h)
    float2 max_coord_f = dims.xy - 1.0f;
    if (pix_f.x > max_coord_f.x || pix_f.y > max_coord_f.y)
    {
        return;
    }

    Texture2D<float4> depth_tex = ResourceDescriptorHeap[rage_table_view_slot(t0_base, 86u, RAGE_NULL_SRV_TEX2D)];
    ByteAddressBuffer cb_cam    = rage_raw_srv(t1_base, 0u);

    float raw_depth = depth_tex.Load(int3(pix, 0)).x;
    if (raw_depth == 0.0f)
    {
        uint pack_r9e5 = cb_tr.Load<uint>(44u);
        float far_z = cb_cam.Load<float>(56u);
        ClearOutputs(t1_base, pix, pack_r9e5, far_z);
        return;
    }

    float2 uv = saturate((pix_f + 0.5f) * dims.zw);

    ByteAddressBuffer cb_flags = rage_raw_srv(t0_base, 123u);
    uint2 skip_en = cb_flags.Load<uint2>(2520u);
    if (skip_en.x != 0u && skip_en.y != 0u)
    {
        Texture2D<float4> tile_skip_tex = ResourceDescriptorHeap[rage_table_view_slot(t0_base, 56u, RAGE_NULL_SRV_TEX2D)];
        if (asuint(tile_skip_tex.Load(int3(pix >> 4, 0)).x) != 0u)
        {
            uint pack_r9e5 = cb_tr.Load<uint>(44u);
            float far_z = cb_cam.Load<float>(56u);
            ClearOutputs(t1_base, pix, pack_r9e5, far_z);
            return;
        }
    }

    // Load G-buffer normal, material, flags, exposure, and current-frame radiance.
    Texture2D<float4> gbuf_norm_tex  = ResourceDescriptorHeap[rage_table_view_slot(t1_base, 2u, RAGE_NULL_SRV_TEX2D)];
    Texture2D<float4> gbuf_mat_tex   = ResourceDescriptorHeap[rage_table_view_slot(t1_base, 6u, RAGE_NULL_SRV_TEX2D)];
    ByteAddressBuffer cb_exp         = rage_raw_srv(t0_base, 23u);
    Texture2D<float4> gbuf_flags_tex = ResourceDescriptorHeap[rage_table_view_slot(t0_base, 58u, RAGE_NULL_SRV_TEX2D)];
    Texture2D<float4> curr_rad_tex   = ResourceDescriptorHeap[rage_table_view_slot(t1_base, 15u, RAGE_NULL_SRV_TEX2D)];

    float3 n_rgb = gbuf_norm_tex.Load(int3(pix, 0)).xyz;
    uint gbuf_mat   = asuint(gbuf_mat_tex.Load(int3(pix, 0)).x);
    float2 exp_pair = cb_exp.Load<float2>(0u); // (curr_scale, inv_curr_scale)
    uint gbuf_flags = asuint(gbuf_flags_tex.Load(int3(pix, 0)).y);
    float3 curr_rad = curr_rad_tex.Load(int3(pix, 0)).xyz * exp_pair.x;

    // Reconstruct linear depth and camera-relative position.
    float4 cam0 = cb_cam.Load<float4>(8u);
    float4 cam1 = cb_cam.Load<float4>(24u);
    float3 cam2 = cb_cam.Load<float3>(40u);

    float ndc_x = mad(uv.x, 2.0f, -1.0f);
    float ndc_y = mad(uv.y, -2.0f, 1.0f);
    float inv_depth_denom = rcp((cam0.y + 1.0f) - raw_depth);
    float lin_z = (cam0.x == 0.0f) ? 0.0f : (cam0.x * inv_depth_denom);

    float ray_x = mad(cam0.z, ndc_x, mad(cam0.w, ndc_y, cam1.x));
    float ray_y = mad(cam1.y, ndc_x, mad(cam1.z, ndc_y, cam1.w));
    float ray_z = mad(cam2.x, ndc_x, mad(cam2.y, ndc_y, cam2.z));
    float3 rel_pos = float3(
        (ray_x == 0.0f) ? 0.0f : (ray_x * lin_z),
        (ray_y == 0.0f) ? 0.0f : (ray_y * lin_z),
        (ray_z == 0.0f) ? 0.0f : (ray_z * lin_z));

    // Unpack 12-bit + 12-bit octahedral G-buffer normal.
    uint packed_n = uint(n_rgb.x * 255.0f) | (uint(n_rgb.y * 255.0f) << 8) | (uint(n_rgb.z * 255.0f) << 16);
    float2 curr_oct = float2(
        mad(0.0004884005174972117f, float(packed_n & 4095u), -1.0f),
        mad(0.0004884005174972117f, float((packed_n >> 12) & 4095u), -1.0f));
    float3 curr_n = DecodeOctNormal(curr_oct);

    // Unpack surface roughness, frame hint, and material class.
    uint rough3 = (gbuf_mat >> 4) & 7u;
    float rough_f = float(rough3) * 0.1428571492433548f;
    float inv_mat_flag = (((gbuf_mat >> 7) & 1u) == 1u) ? 0.0f : 1.0f;
    float frame_hint = float(gbuf_mat & 15u) * 0.06666667014360428f;

    uint m_lo3 = gbuf_flags & 7u;
    uint m_lo2 = gbuf_flags & 3u;
    bool is_mat_class1 = (m_lo2 == 1u);
    uint mat_class;
    if (is_mat_class1)
    {
        mat_class = 1u;
    }
    else if (m_lo3 == 2u)
    {
        mat_class = 2u;
    }
    else if (m_lo3 == 3u || (((gbuf_flags >> 6) & 1u) == 1u))
    {
        mat_class = 3u;
    }
    else
    {
        mat_class = 0u;
    }

    // Reproject via motion vector.
    Texture2D<float4> vel_tex = ResourceDescriptorHeap[rage_table_view_slot(t0_base, 65u, RAGE_NULL_SRV_TEX2D)];
    float2 vel_scale = cb_cam.Load<float2>(76u);
    uint4 tr_flags = cb_tr.Load<uint4>(32u); // .x = temporal_en, .w = pack_r9e5
    uint temporal_en = tr_flags.x;
    uint pack_r9e5   = tr_flags.w;

    float2 vel = vel_tex.SampleLevel(g_sampler_point, uv, 0.0f).xy;
    float2 prev_uv = mad(vel, vel_scale, uv);
    float2 prev_px = mad(prev_uv, dims.xy, -0.5f);
    float2 gather_uv = (floor(prev_px) + 1.0f) * dims.zw;

    // Temporal accumulation state (defaults when history is disabled or out of bounds).
    float4 tap_w = float4(0.0f, 0.0f, 0.0f, 0.0f); // (w0=(0,0), w1=(1,0), w2=(0,1), w3=(1,1))
    float3 resolved_rad = curr_rad;
    float hist_alpha = 0.0f;
    float max_hist_scale = 1.0f;
    int hist_frames = 1;
    float neg_max_prev_z = -0.0f;

    if (temporal_en != 0u)
    {
        float2 prev_ndc = float2(mad(prev_uv.x, 2.0f, -1.0f), mad(prev_uv.y, -2.0f, 1.0f));
        if (abs(prev_ndc.x) < 1.0f && abs(prev_ndc.y) < 1.0f)
        {
            Texture2D<float4> prev_depth_tex = ResourceDescriptorHeap[rage_table_view_slot(t1_base, 1u, RAGE_NULL_SRV_TEX2D)];
            Texture2D<float4> prev_meta_tex  = ResourceDescriptorHeap[rage_table_view_slot(t1_base, 4u, RAGE_NULL_SRV_TEX2D)];
            Texture2D<float4> prev_norm_tex  = ResourceDescriptorHeap[rage_table_view_slot(t1_base, 14u, RAGE_NULL_SRV_TEX2D)];

            float4 prev_d_raw = prev_depth_tex.GatherRed(g_sampler_point, gather_uv);
            float4 prev_nx    = prev_norm_tex.GatherRed(g_sampler_point, gather_uv);
            float4 prev_ny    = prev_norm_tex.GatherGreen(g_sampler_point, gather_uv);
            uint4  prev_meta  = asuint(prev_meta_tex.GatherRed(g_sampler_point, gather_uv));

            // Compare actual motion vector against camera-only reprojection to detect dynamic motion.
            ByteAddressBuffer cb_prev_vp = rage_raw_srv(t1_base, 27u);
            float4 pvp0 = cb_prev_vp.Load<float4>(416u);
            float4 pvp1 = cb_prev_vp.Load<float4>(432u);
            float4 pvp2 = cb_prev_vp.Load<float4>(448u);
            float4 pvp3 = cb_prev_vp.Load<float4>(464u);

            float clip_x = mad(rel_pos.z, pvp2.x, mad(rel_pos.y, pvp1.x, mad(rel_pos.x, pvp0.x, pvp3.x)));
            float clip_y = mad(rel_pos.z, pvp2.y, mad(rel_pos.y, pvp1.y, mad(rel_pos.x, pvp0.y, pvp3.y)));
            float clip_w = mad(rel_pos.z, pvp2.w, mad(rel_pos.y, pvp1.w, mad(rel_pos.x, pvp0.w, pvp3.w)));
            precise float inv_clip_w = rcp(clip_w);
            precise float reproj_ndc_x = (clip_x == 0.0f) ? 0.0f : (clip_x * inv_clip_w);
            precise float reproj_ndc_y = (clip_y == 0.0f) ? 0.0f : (clip_y * inv_clip_w);

            precise float du = mad(-0.5f, reproj_ndc_x, prev_uv.x - 0.5f);
            precise float dv = prev_uv.y - mad(reproj_ndc_y, -0.5f, 0.5f);
            float vel_diff = sqrt(mad(dv, dv, du * du));

            float motion_s1 = saturate(vel_diff * 999.9999389648438f);
            float motion_s2 = saturate(vel_diff * 250.0f);

            float4 prev_d = abs(prev_d_raw);
            float max_prev_z = max(max(prev_d.w, prev_d.z), max(prev_d.x, prev_d.y));

            float z_thresh = (motion_s1 > 0.5f) ? cb_tr.Load<float>(264u) : cb_tr.Load<float>(124u);
            float3 tr_hist_cfg = cb_tr.Load<float3>(132u);
            int max_hist0 = asint(tr_hist_cfg.x);
            int max_hist1 = asint(tr_hist_cfg.y);
            float norm_bias = tr_hist_cfg.z;
            float prev_z_bias = cb_tr.Load<float>(268u);

            float2 fxy = frac(prev_px);
            float2 one_m_fxy = 1.0f - fxy;
            float norm_motion_bias = norm_bias * motion_s2;

            int2 base_coord = int2(prev_px);
            int2 max_coord  = int2(max_coord_f);

            float w_sum = 0.0f;
            float norm_conf = 0.0f;
            float frames_sum = 0.0f;
            float motion_conf_sum = 0.0f;

            float w0, w1, w2, w3;
            float r0, r1, r2, r3;

            // Gather order: .w=(0,0), .z=(1,0), .x=(0,1), .y=(1,1)
            EvalHistoryTap(
                base_coord, max_coord, prev_d.w, prev_meta.w, float2(prev_nx.w, prev_ny.w),
                one_m_fxy.x * one_m_fxy.y, lin_z, prev_z_bias, z_thresh, norm_bias, norm_motion_bias,
                motion_s1, mat_class, curr_n, w0, r0, w_sum, norm_conf, frames_sum, motion_conf_sum);
            EvalHistoryTap(
                base_coord + int2(1, 0), max_coord, prev_d.z, prev_meta.z, float2(prev_nx.z, prev_ny.z),
                fxy.x * one_m_fxy.y, lin_z, prev_z_bias, z_thresh, norm_bias, norm_motion_bias,
                motion_s1, mat_class, curr_n, w1, r1, w_sum, norm_conf, frames_sum, motion_conf_sum);
            EvalHistoryTap(
                base_coord + int2(0, 1), max_coord, prev_d.x, prev_meta.x, float2(prev_nx.x, prev_ny.x),
                one_m_fxy.x * fxy.y, lin_z, prev_z_bias, z_thresh, norm_bias, norm_motion_bias,
                motion_s1, mat_class, curr_n, w2, r2, w_sum, norm_conf, frames_sum, motion_conf_sum);
            EvalHistoryTap(
                base_coord + int2(1, 1), max_coord, prev_d.y, prev_meta.y, float2(prev_nx.y, prev_ny.y),
                fxy.x * fxy.y, lin_z, prev_z_bias, z_thresh, norm_bias, norm_motion_bias,
                motion_s1, mat_class, curr_n, w3, r3, w_sum, norm_conf, frames_sum, motion_conf_sum);

            bool has_valid_hist = (w_sum > 0.0f);
            float inv_w_sum = rcp(w_sum);
            float avg_conf = has_valid_hist ? ((motion_conf_sum * inv_w_sum) * norm_conf) : 1.0f;
            int accum_frames = has_valid_hist ? (int(mad(frames_sum, inv_w_sum, 0.5f)) + 1) : 1;

            if (has_valid_hist)
            {
                tap_w = float4(w0, w1, w2, w3) * inv_w_sum;
            }
            else
            {
                tap_w = float4(w0, w1, w2, w3);
            }

            // Reduce r0..r3 immediately so they don't overlap with prev_rad/half_z gathers.
            float avg_prev_rough = mad(r2, tap_w.z, mad(r3, tap_w.w, mad(r0, tap_w.x, r1 * tap_w.y)));

            // Sample previous radiance (s1) and reduce to float3 before half-res AO gathers.
            float3 prev_rad;
            {
                Texture2D<float4> prev_rad_tex = ResourceDescriptorHeap[rage_table_view_slot(t1_base, 9u, RAGE_NULL_SRV_TEX2D)];
                ByteAddressBuffer cb_prev_exp  = rage_raw_srv(t0_base, 38u);
                float prev_scale = cb_prev_exp.Load<float>(0u);

                float4 prad_r = prev_rad_tex.GatherRed(g_sampler_linear, gather_uv);
                float pr = mad((tap_w.z > 0.0f) ? prad_r.x : 0.0f, tap_w.z,
                           mad((tap_w.w > 0.0f) ? prad_r.y : 0.0f, tap_w.w,
                           mad((tap_w.x > 0.0f) ? prad_r.w : 0.0f, tap_w.x,
                               ((tap_w.y > 0.0f) ? prad_r.z : 0.0f) * tap_w.y)));
                float4 prad_g = prev_rad_tex.GatherGreen(g_sampler_linear, gather_uv);
                float pg = mad((tap_w.z > 0.0f) ? prad_g.x : 0.0f, tap_w.z,
                           mad((tap_w.w > 0.0f) ? prad_g.y : 0.0f, tap_w.w,
                           mad((tap_w.x > 0.0f) ? prad_g.w : 0.0f, tap_w.x,
                               ((tap_w.y > 0.0f) ? prad_g.z : 0.0f) * tap_w.y)));
                float4 prad_b = prev_rad_tex.GatherBlue(g_sampler_linear, gather_uv);
                float pb = mad((tap_w.z > 0.0f) ? prad_b.x : 0.0f, tap_w.z,
                           mad((tap_w.w > 0.0f) ? prad_b.y : 0.0f, tap_w.w,
                           mad((tap_w.x > 0.0f) ? prad_b.w : 0.0f, tap_w.x,
                               ((tap_w.y > 0.0f) ? prad_b.z : 0.0f) * tap_w.y)));
                prev_rad = float3(pr, pg, pb) * prev_scale;
            }

            // Half-res AO depth bilateral upsample (s1) + confidence modulation via AO^4 and roughness diff.
            float3 half_cfg = cb_tr.Load<float3>(512u); // (half_w, half_h, rough_scale)
            float2 r_range  = cb_tr.Load<float2>(184u); // (r_hi, r_lo)
            float ao_en     = cb_tr.Load<float>(220u);

            if (has_valid_hist && ((gbuf_flags & 23u) != 3u) && (ao_en > 0.0f) && (inv_mat_flag > 0.0f) && (m_lo3 != 5u))
            {
                Texture2D<float4> half_depth_ao = ResourceDescriptorHeap[rage_table_view_slot(t1_base, 7u, RAGE_NULL_SRV_TEX2D)];
                float4 half_z = half_depth_ao.GatherGreen(g_sampler_linear, uv);

                float2 h_fxy = frac(mad(half_cfg.xy, uv, -0.5f));
                float2 h_omf = 1.0f - h_fxy;
                float inv_lin_z_ao = rcp(max(0.0010000000474974513f, lin_z));

                float4 h_valid = float4(
                    (abs(half_z.x - lin_z) * inv_lin_z_ao < 0.05000000074505806f) ? 1.0f : 0.0f,
                    (abs(half_z.y - lin_z) * inv_lin_z_ao < 0.05000000074505806f) ? 1.0f : 0.0f,
                    (abs(half_z.z - lin_z) * inv_lin_z_ao < 0.05000000074505806f) ? 1.0f : 0.0f,
                    (abs(half_z.w - lin_z) * inv_lin_z_ao < 0.05000000074505806f) ? 1.0f : 0.0f);
                float4 h_w = float4(
                    h_valid.x * h_fxy.y * h_omf.x,
                    h_valid.y * h_fxy.x * h_fxy.y,
                    h_valid.z * h_fxy.x * h_omf.y,
                    h_valid.w * h_omf.x * h_omf.y);

                float half_ao = 1.0f;
                if (h_w.x > 0.0f || h_w.y > 0.0f || h_w.z > 0.0f || h_w.w > 0.0f)
                {
                    float4 h_ao = half_depth_ao.GatherRed(g_sampler_linear, uv);
                    float hw_sum = (h_w.x + h_w.y) + (h_w.z + h_w.w);
                    float ao_num = mad(h_ao.z, h_w.z, mad(h_ao.w, h_w.w, mad(h_ao.x, h_w.x, h_ao.y * h_w.y)));
                    half_ao = (ao_num == 0.0f) ? 0.0f : (ao_num * rcp(hw_sum));
                }

                float ao_sat = saturate(half_ao);
                float ao2 = ao_sat * ao_sat;
                float ao4 = ao2 * ao2;
                float rough_mod = mad(half_cfg.z, rough_f - 1.0f, 1.0f);
                float inv_r_span = rcp(r_range.x - r_range.y);
                if (isinf(inv_r_span))
                {
                    inv_r_span = abs(inv_r_span);
                }
                float r_diff_w = saturate((abs(rough_f - avg_prev_rough) - r_range.y) * inv_r_span);
                avg_conf = (ao4 * avg_conf) * r_diff_w * rough_mod;
            }

            bool is_mat_class2 = (m_lo3 == 2u);
            float eff_hint = frame_hint;
            if (is_mat_class1 || is_mat_class2)
            {
                float2 mat_cfg = cb_tr.Load<float2>(400u);
                if (mat_cfg.x > 0.0f)
                {
                    eff_hint = mad(mat_cfg.y, 1.0f - frame_hint, frame_hint);
                }
            }

            float max_hist_mul = cb_tr.Load<float>(488u);
            max_hist_scale = max_hist_mul * eff_hint;

            int cap_frames = int(max(1.0f, (16.0f * avg_conf * eff_hint) * max_hist_mul));
            hist_frames = has_valid_hist ? min(cap_frames, accum_frames) : 1;

            int max_hist_limit = (is_mat_class1 || is_mat_class2) ? max_hist1 : max_hist0;
            int eff_frames = min(max_hist_limit, hist_frames);

            hist_alpha = 1.0f - rcp(float(eff_frames));

            float3 c_comp = SqrtCompress(curr_rad);
            float3 p_comp = SqrtCompress(prev_rad);
            float3 blended = mad(p_comp - c_comp, hist_alpha, c_comp);
            resolved_rad = SqrtDecompress(blended);
            neg_max_prev_z = -max_prev_z;
        }
    }

    // Write temporally resolved diffuse radiance (R9G9B9E5 or F16).
    float3 out_rad = resolved_rad * exp_pair.y;
    if (pack_r9e5 != 0u)
    {
        float packed_f = asfloat(PackRgb9e5(out_rad));
        RWTexture2D<float4> out_rad_r9e5 = ResourceDescriptorHeap[rage_table_view_slot(t1_base, 23u, RAGE_NULL_UAV_TEX2D)];
        out_rad_r9e5[pix] = float4(packed_f, packed_f, packed_f, packed_f);
    }
    else
    {
        RWTexture2D<float4> out_rad_f16 = ResourceDescriptorHeap[rage_table_view_slot(t1_base, 22u, RAGE_NULL_UAV_TEX2D)];
        out_rad_f16[pix] = float4(out_rad, 0.0f);
    }

    // Compute view-ray alignment confidence for reflections & caustics, and write depth/normal/meta outputs.
    Texture2D<float4> gbuf_mask2_tex = ResourceDescriptorHeap[rage_table_view_slot(t1_base, 8u, RAGE_NULL_SRV_TEX2D)];
    uint gbuf_mask2 = asuint(gbuf_mask2_tex.Load(int3(pix, 0)).y);
    bool has_refl = (((gbuf_mask2 >> 2) & 1u) == 1u);
    bool has_caustics = ((gbuf_mask2 & 8u) != 0u);

    float3 pc0 = cb_tr.Load<float3>(336u);
    float3 pc1 = cb_tr.Load<float3>(352u);
    float3 pc2 = cb_tr.Load<float3>(368u);
    float2 prev_ndc_ang = float2(mad(prev_uv.x, 2.0f, -1.0f), mad(prev_uv.y, -2.0f, 1.0f));

    float3 prev_ray = float3(
        mad(pc0.x, prev_ndc_ang.x, mad(pc0.y, prev_ndc_ang.y, pc0.z)),
        mad(pc1.x, prev_ndc_ang.x, mad(pc1.y, prev_ndc_ang.y, pc1.z)),
        mad(pc2.x, prev_ndc_ang.x, mad(pc2.y, prev_ndc_ang.y, pc2.z)));
    float3 prev_vec = neg_max_prev_z * prev_ray;
    float prev_len_sq = Dot3Mad(prev_vec, prev_vec);
    float prev_inv_len = rsqrt(prev_len_sq);
    float3 prev_dir = float3(
        (prev_vec.x == 0.0f) ? 0.0f : (prev_vec.x * prev_inv_len),
        (prev_vec.y == 0.0f) ? 0.0f : (prev_vec.y * prev_inv_len),
        (prev_vec.z == 0.0f) ? 0.0f : (prev_vec.z * prev_inv_len));

    float curr_inv_len = rsqrt(mad(rel_pos.z, rel_pos.z, mad(rel_pos.x, rel_pos.x, rel_pos.y * rel_pos.y)));
    float3 curr_dir = float3(
        (rel_pos.x == 0.0f) ? 0.0f : (rel_pos.x * curr_inv_len),
        (rel_pos.y == 0.0f) ? 0.0f : (rel_pos.y * curr_inv_len),
        (rel_pos.z == 0.0f) ? 0.0f : (rel_pos.z * curr_inv_len));

    float ray_cos = mad(-curr_dir.z, prev_dir.z, mad(-curr_dir.y, prev_dir.y, -(curr_dir.x * prev_dir.x)));
    float angle_w = saturate((ray_cos - 0.9950000047683716f) * 200.0001983642578f);

    float signed_z = has_refl ? -lin_z : lin_z;
    float2 out_oct = EncodeOctNormalUnorm(curr_n);
    uint out_rough2 = uint(float(rough3) * 0.4285714626312256f);
    uint out_frames4 = uint(min(hist_frames, 15));
    uint out_meta = (mat_class << 6) | (out_rough2 << 4) | out_frames4;

    RWTexture2D<float4> out_depth_uav = ResourceDescriptorHeap[rage_table_view_slot(t1_base, 16u, RAGE_NULL_UAV_TEX2D)];
    RWTexture2D<float4> out_norm_uav  = ResourceDescriptorHeap[rage_table_view_slot(t1_base, 18u, RAGE_NULL_UAV_TEX2D)];
    RWTexture2D<float4> out_meta_uav  = ResourceDescriptorHeap[rage_table_view_slot(t1_base, 17u, RAGE_NULL_UAV_TEX2D)];
    out_depth_uav[pix] = float4(signed_z, signed_z, signed_z, signed_z);
    out_norm_uav[pix]  = float4(out_oct.x, out_oct.y, 0.0f, 0.0f);
    out_meta_uav[pix]  = float4(asfloat(out_meta), asfloat(out_meta), asfloat(out_meta), asfloat(out_meta));

    // Temporal resolve for glossy reflections (when mask bit 2 is set).
    if (has_refl)
    {
        Texture2D<float4> curr_refl_tex = ResourceDescriptorHeap[rage_table_view_slot(t1_base, 11u, RAGE_NULL_SRV_TEX2D)];
        Texture2D<float4> exposure_tex  = ResourceDescriptorHeap[rage_table_view_slot(t0_base, 80u, RAGE_NULL_SRV_TEX2D)];
        ByteAddressBuffer cb_gi_tm      = rage_raw_srv(t0_base, 120u);

        float3 curr_refl = curr_refl_tex.Load(int3(pix, 0)).xyz * exp_pair.x;
        float exp0 = exposure_tex.Load(int3(0, 0, 0)).x;
        float tm_k = cb_gi_tm.Load<float>(144u);
        float tm_scale = tm_k * exp0;

        float3 curr_tm = ApplyGiTonemap(curr_refl, tm_scale);
        float3 res_tm = curr_tm;

        if (hist_alpha > 0.0f)
        {
            Texture2D<float4> prev_refl_tex = ResourceDescriptorHeap[rage_table_view_slot(t1_base, 5u, RAGE_NULL_SRV_TEX2D)];
            ByteAddressBuffer cb_prev_exp   = rage_raw_srv(t0_base, 38u);
            float prev_scale = cb_prev_exp.Load<float>(0u);

            float4 pr_r = prev_refl_tex.GatherRed(g_sampler_linear, gather_uv);
            float4 pr_g = prev_refl_tex.GatherGreen(g_sampler_linear, gather_uv);
            float4 pr_b = prev_refl_tex.GatherBlue(g_sampler_linear, gather_uv);

            float3 prev_refl = float3(
                ((tap_w.y > 0.0f) ? pr_r.z : 0.0f) * tap_w.y +
                ((tap_w.x > 0.0f) ? pr_r.w : 0.0f) * tap_w.x +
                ((tap_w.w > 0.0f) ? pr_r.y : 0.0f) * tap_w.w +
                ((tap_w.z > 0.0f) ? pr_r.x : 0.0f) * tap_w.z,
                ((tap_w.y > 0.0f) ? pr_g.z : 0.0f) * tap_w.y +
                ((tap_w.x > 0.0f) ? pr_g.w : 0.0f) * tap_w.x +
                ((tap_w.w > 0.0f) ? pr_g.y : 0.0f) * tap_w.w +
                ((tap_w.z > 0.0f) ? pr_g.x : 0.0f) * tap_w.z,
                ((tap_w.y > 0.0f) ? pr_b.z : 0.0f) * tap_w.y +
                ((tap_w.x > 0.0f) ? pr_b.w : 0.0f) * tap_w.x +
                ((tap_w.w > 0.0f) ? pr_b.y : 0.0f) * tap_w.w +
                ((tap_w.z > 0.0f) ? pr_b.x : 0.0f) * tap_w.z) * prev_scale;

            float refl_alpha = (hist_alpha * max_hist_scale) * angle_w;
            float prev_luma = Dot3Mad(prev_refl, kGiLumaWeights);
            float3 prev_tm = prev_refl * rcp(mad(prev_luma, tm_scale, 1.0f));
            res_tm = mad(prev_tm - curr_tm, refl_alpha, curr_tm);
        }

        float3 res_refl = InvertGiTonemap(res_tm, tm_scale);
        float3 out_refl = (exp_pair.y == 0.0f) ? float3(0.0f, 0.0f, 0.0f) : (res_refl * exp_pair.y);
        uint pack_refl_r9e5 = cb_gi_tm.Load<uint>(672u);

        if (pack_refl_r9e5 != 0u)
        {
            float packed_f = asfloat(PackRgb9e5(out_refl));
            RWTexture2D<float4> out_refl_r9e5 = ResourceDescriptorHeap[rage_table_view_slot(t1_base, 19u, RAGE_NULL_UAV_TEX2D)];
            out_refl_r9e5[pix] = float4(packed_f, packed_f, packed_f, packed_f);
        }
        else
        {
            RWTexture2D<float4> out_refl_f16 = ResourceDescriptorHeap[rage_table_view_slot(t1_base, 25u, RAGE_NULL_UAV_TEX2D)];
            out_refl_f16[pix] = float4(out_refl, 0.0f);
        }

        RWTexture2D<float4> out_refl_copy = ResourceDescriptorHeap[rage_table_view_slot(t1_base, 24u, RAGE_NULL_UAV_TEX2D)];
        out_refl_copy[pix] = float4(out_refl, 0.0f);
    }

    // Temporal resolve for reflective caustics (when mask bit 3 is set).
    ByteAddressBuffer cb_gi_tm_c = rage_raw_srv(t0_base, 120u);
    uint pack_cau_r9e5 = cb_gi_tm_c.Load<uint>(672u);
    if (!has_caustics)
    {
        if (pack_cau_r9e5 != 0u)
        {
            RWTexture2D<float4> out_cau_r9e5 = ResourceDescriptorHeap[rage_table_view_slot(t1_base, 20u, RAGE_NULL_UAV_TEX2D)];
            out_cau_r9e5[pix] = float4(0.0f, 0.0f, 0.0f, 0.0f);
        }
        else
        {
            RWTexture2D<float4> out_cau_f16 = ResourceDescriptorHeap[rage_table_view_slot(t1_base, 21u, RAGE_NULL_UAV_TEX2D)];
            out_cau_f16[pix] = float4(0.0f, 0.0f, 0.0f, 0.0f);
        }
    }
    else
    {
        Texture2D<float4> curr_cau_tex = ResourceDescriptorHeap[rage_table_view_slot(t1_base, 3u, RAGE_NULL_SRV_TEX2D)];
        float3 curr_cau = curr_cau_tex.Load(int3(pix, 0)).xyz * exp_pair.x;
        float3 res_cau = curr_cau;

        if (hist_alpha > 0.0f)
        {
            Texture2D<float4> prev_cau_tex = ResourceDescriptorHeap[rage_table_view_slot(t1_base, 13u, RAGE_NULL_SRV_TEX2D)];
            Texture2D<float4> exposure_tex = ResourceDescriptorHeap[rage_table_view_slot(t0_base, 80u, RAGE_NULL_SRV_TEX2D)];

            float4 pc_g = prev_cau_tex.GatherGreen(g_sampler_linear, gather_uv);
            float4 pc_r = prev_cau_tex.GatherRed(g_sampler_linear, gather_uv);
            float4 pc_b = prev_cau_tex.GatherBlue(g_sampler_linear, gather_uv);

            float tm_k = cb_gi_tm_c.Load<float>(144u);
            float exp0 = exposure_tex.Load(int3(0, 0, 0)).x;
            float tm_scale = tm_k * exp0;

            float4 nz_mask = float4(
                ((pc_r.w + pc_g.w + pc_b.w) > 0.0f) ? 1.0f : 0.0f,
                ((pc_r.z + pc_g.z + pc_b.z) > 0.0f) ? 1.0f : 0.0f,
                ((pc_r.x + pc_g.x + pc_b.x) > 0.0f) ? 1.0f : 0.0f,
                ((pc_r.y + pc_g.y + pc_b.y) > 0.0f) ? 1.0f : 0.0f);

            float4 cw = nz_mask * tap_w;
            float cw_sum = (cw.y + cw.x) + (cw.w + cw.z);
            float inv_cw_sum = rcp(cw_sum);

            float3 pc_num = float3(
                ((cw.y > 0.0f) ? pc_r.z : 0.0f) * cw.y +
                ((cw.x > 0.0f) ? pc_r.w : 0.0f) * cw.x +
                ((cw.w > 0.0f) ? pc_r.y : 0.0f) * cw.w +
                ((cw.z > 0.0f) ? pc_r.x : 0.0f) * cw.z,
                ((cw.y > 0.0f) ? pc_g.z : 0.0f) * cw.y +
                ((cw.x > 0.0f) ? pc_g.w : 0.0f) * cw.x +
                ((cw.w > 0.0f) ? pc_g.y : 0.0f) * cw.w +
                ((cw.z > 0.0f) ? pc_g.x : 0.0f) * cw.z,
                ((cw.y > 0.0f) ? pc_b.z : 0.0f) * cw.y +
                ((cw.x > 0.0f) ? pc_b.w : 0.0f) * cw.x +
                ((cw.w > 0.0f) ? pc_b.y : 0.0f) * cw.w +
                ((cw.z > 0.0f) ? pc_b.x : 0.0f) * cw.z);

            float3 prev_cau_raw = float3(
                (pc_num.r == 0.0f) ? 0.0f : (pc_num.r * inv_cw_sum),
                (pc_num.g == 0.0f) ? 0.0f : (pc_num.g * inv_cw_sum),
                (pc_num.b == 0.0f) ? 0.0f : (pc_num.b * inv_cw_sum));

            float3 curr_cau_tm = ApplyGiTonemap(curr_cau, tm_scale);
            float3 res_cau_tm = curr_cau_tm;

            if (prev_cau_raw.r > 0.0f || prev_cau_raw.g > 0.0f || prev_cau_raw.b > 0.0f)
            {
                ByteAddressBuffer cb_prev_exp = rage_raw_srv(t0_base, 38u);
                float prev_scale = cb_prev_exp.Load<float>(0u);
                float3 prev_cau = (prev_scale == 0.0f) ? float3(0.0f, 0.0f, 0.0f) : (prev_cau_raw * prev_scale);

                float cau_alpha = (hist_alpha * max_hist_scale) * angle_w;
                float prev_luma = Dot3Mad(prev_cau, kGiLumaWeights);
                float3 prev_cau_tm = prev_cau * rcp(mad(prev_luma, tm_scale, 1.0f));
                res_cau_tm = mad(prev_cau_tm - curr_cau_tm, cau_alpha, curr_cau_tm);
            }

            res_cau = InvertGiTonemap(res_cau_tm, tm_scale);
        }

        float3 out_cau = res_cau * exp_pair.y;
        if (pack_cau_r9e5 != 0u)
        {
            float packed_f = asfloat(PackRgb9e5(out_cau));
            RWTexture2D<float4> out_cau_r9e5 = ResourceDescriptorHeap[rage_table_view_slot(t1_base, 20u, RAGE_NULL_UAV_TEX2D)];
            out_cau_r9e5[pix] = float4(packed_f, packed_f, packed_f, packed_f);
        }
        else
        {
            RWTexture2D<float4> out_cau_f16 = ResourceDescriptorHeap[rage_table_view_slot(t1_base, 21u, RAGE_NULL_UAV_TEX2D)];
            out_cau_f16[pix] = float4(out_cau, 0.0f);
        }
    }

    // Half-resolution 5-5-6 packed history update on even (2x2) pixels.
    if (((pix.x | pix.y) & 1u) == 0u)
    {
        Texture2D<float4> curr_half_tex = ResourceDescriptorHeap[rage_table_view_slot(t1_base, 12u, RAGE_NULL_SRV_TEX2D)];
        uint curr_p = asuint(curr_half_tex.Load(int3(pix >> 1, 0)).x);

        float c0 = saturate(float(curr_p & 63u) * 0.01587301678955555f);
        float c1 = saturate(float((curr_p >> 6) & 31u) * 0.032258063554763794f);
        float c2 = saturate(float((curr_p >> 11) & 31u) * 0.032258063554763794f);

        if (saturate(prev_uv.x) == prev_uv.x && saturate(prev_uv.y) == prev_uv.y)
        {
            Texture2D<float4> prev_half_tex = ResourceDescriptorHeap[rage_table_view_slot(t1_base, 10u, RAGE_NULL_SRV_TEX2D)];
            uint2 prev_half_coord = uint2(round(prev_px * 0.5f));
            uint prev_p = asuint(prev_half_tex.Load(int3(prev_half_coord, 0)).x);

            float p0 = saturate(float(prev_p & 63u) * 0.01587301678955555f);
            float p1 = saturate(float((prev_p >> 6) & 31u) * 0.032258063554763794f);
            float p2 = saturate(float((prev_p >> 11) & 31u) * 0.032258063554763794f);

            c0 = mad(p0 - c0, hist_alpha, c0);
            c1 = mad(p1 - c1, hist_alpha, c1);
            c2 = mad(p2 - c2, hist_alpha, c2);
        }

        uint out_p = uint(saturate(c0) * 63.0f)
                   | (uint(saturate(c1) * 31.0f) << 6)
                   | (uint(saturate(c2) * 31.0f) << 11);
        float out_pf = asfloat(out_p);

        RWTexture2D<float4> out_half_uav = ResourceDescriptorHeap[rage_table_view_slot(t1_base, 26u, RAGE_NULL_UAV_TEX2D)];
        out_half_uav[(pix + 1u) >> 1] = float4(out_pf, out_pf, out_pf, out_pf);
    }
}
