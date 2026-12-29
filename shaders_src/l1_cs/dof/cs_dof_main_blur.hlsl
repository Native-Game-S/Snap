// Clean-room HLSL implementation of DepthOfField:CS_MainBlur
// Target key: 4ccc7f86b920132c5486868bc0183f17 (user_data_dwords=4, static_samplers=1)
// Unifies duplicated near/mid/far gather weighting across all 5 bokeh sampling loops
// into a single clean helper with zero i64 table-index bloat.

#include "rage_abi.hlsli"

SamplerState g_sampler0 : register(s0, space0);

static const float kRingScale[4] = { 1.0f, 3.0f, 1.5f, 1.0f };
static const int   kRingCount[7] = { 1, 2, 3, 3, 3, 3, 4 };

// 49 concentric disk sample offsets (index 0 = center, 1..8 = ring1, 9..24 = ring2, 25..48 = ring3)
static const float2 kDiskTaps[49] = {
    float2( 0.0f,                  0.0f                 ),
    float2( asfloat(0xBE71C71Du),  asfloat(0xBE71C71Du) ),
    float2( 0.0f,                  asfloat(0xBEAB1C7Fu) ),
    float2( asfloat(0xBEAB1C7Fu),  0.0f                 ),
    float2( asfloat(0x80000000u),  asfloat(0x3EAB1C7Fu) ),
    float2( asfloat(0x3E71C71Du),  asfloat(0xBE71C71Du) ),
    float2( asfloat(0xBE71C71Du),  asfloat(0x3E71C71Du) ),
    float2( asfloat(0x3EAB1C7Fu),  0.0f                 ),
    float2( asfloat(0x3E71C71Du),  asfloat(0x3E71C71Du) ),
    float2( asfloat(0x3EF1C71Fu),  asfloat(0xBEF1C71Du) ),
    float2( asfloat(0xBE830E1Au),  asfloat(0x3F1E1C2Fu) ),
    float2( asfloat(0xBEF1C71Du),  asfloat(0x3EF1C71Du) ),
    float2( asfloat(0x3F1E1C2Fu),  asfloat(0x3E830E1Au) ),
    float2( asfloat(0xBEF1C71Fu),  asfloat(0xBEF1C71Du) ),
    float2( asfloat(0xBE830E1Au),  asfloat(0xBF1E1C2Fu) ),
    float2( 0.0f,                  asfloat(0xBF2B1C70u) ),
    float2( asfloat(0x3E830E1Au),  asfloat(0xBF1E1C2Fu) ),
    float2( asfloat(0xBF1E1C2Fu),  asfloat(0x3E830E1Au) ),
    float2( asfloat(0x3F2B1C70u),  0.0f                 ),
    float2( asfloat(0xBF2B1C70u),  0.0f                 ),
    float2( asfloat(0xBF1E1C2Fu),  asfloat(0xBE830E1Au) ),
    float2( asfloat(0x3F1E1C2Fu),  asfloat(0xBE830E1Au) ),
    float2( asfloat(0x80000000u),  asfloat(0x3F2B1C70u) ),
    float2( asfloat(0x3E830E1Au),  asfloat(0x3F1E1C2Fu) ),
    float2( asfloat(0x3F1E1C2Fu),  asfloat(0x3EF1C71Du) ),
    float2( asfloat(0x3EF1C71Fu),  asfloat(0xBF779B7Du) ),
    float2( asfloat(0xBE84F0FDu),  asfloat(0x3F779B7Du) ),
    float2( asfloat(0xBE84F0FDu),  asfloat(0xBF357507u) ),
    float2( asfloat(0x3F357507u),  asfloat(0xBE84F0FDu) ),
    float2( asfloat(0x3F779B7Du),  asfloat(0x3F357507u) ),
    float2( asfloat(0xBF357507u),  asfloat(0xBF5E0890u) ),
    float2( asfloat(0xBF000000u),  asfloat(0x3F000000u) ),
    float2( asfloat(0xBF5E0890u),  asfloat(0x3E84F0FDu) ),
    float2( asfloat(0xBF779B7Du),  0.0f                 ),
    float2( asfloat(0xBF800000u),  asfloat(0x3F779B7Du) ),
    float2( asfloat(0x3E84F0FDu),  asfloat(0xBF5E0890u) ),
    float2( asfloat(0x3F000000u),  asfloat(0xBE84F0FDu) ),
    float2( asfloat(0xBF779B7Du),  asfloat(0xBF000000u) ),
    float2( asfloat(0xBF5E0890u),  asfloat(0xBF800000u) ),
    float2( 0.0f,                  asfloat(0x3F5E0890u) ),
    float2( asfloat(0xBF000000u),  asfloat(0x3F800000u) ),
    float2( 0.0f,                  asfloat(0x3F5E0890u) ),
    float2( asfloat(0x3F000000u),  asfloat(0xBF357507u) ),
    float2( asfloat(0xBF357507u),  asfloat(0xBF000000u) ),
    float2( asfloat(0x3F5E0890u),  asfloat(0xBF779B7Du) ),
    float2( asfloat(0x3E84F0FDu),  asfloat(0x80000000u) ),
    float2( asfloat(0x3F800000u),  asfloat(0x3E84F0FDu) ),
    float2( asfloat(0x3F779B7Du),  asfloat(0x3F000000u) ),
    float2( asfloat(0x3F5E0890u),  asfloat(0x3F357507u) )
};

struct DofAccum
{
    float3 near_rgb;
    float  near_w;
    float  near_area_w;
    float  near_coc_w;

    float3 mid_rgb;
    float  mid_w;
    float  mid_area_w;
    float  mid_coc_w;

    float3 far_rgb;
    float  far_w;
    float  far_area_w;
    float  far_coc_w;
};

static DofAccum dof_accum_zero()
{
    DofAccum a;
    a.near_rgb    = float3(0.0f, 0.0f, 0.0f);
    a.near_w      = 0.0f;
    a.near_area_w = 0.0f;
    a.near_coc_w  = 0.0f;
    a.mid_rgb     = float3(0.0f, 0.0f, 0.0f);
    a.mid_w       = 0.0f;
    a.mid_area_w  = 0.0f;
    a.mid_coc_w   = 0.0f;
    a.far_rgb     = float3(0.0f, 0.0f, 0.0f);
    a.far_w       = 0.0f;
    a.far_area_w  = 0.0f;
    a.far_coc_w   = 0.0f;
    return a;
}

static void dof_add_sample(
    inout DofAccum acc,
    float4 s_rgba,
    float  center_coc,
    bool   relative_mode,
    float  mid_thresh,
    float  inv_mid_span)
{
    const float scoc = s_rgba.w;
    const float abs_scoc = abs(scoc);
    bool is_mid;
    bool is_near;
    if (relative_mode)
    {
        is_near = (scoc < (center_coc - mid_thresh));
        const bool is_far = (scoc > (center_coc + mid_thresh));
        is_mid = !(is_near || is_far);
    }
    else
    {
        is_mid  = (abs_scoc <= mid_thresh);
        is_near = (scoc < -1.0f);
    }

    const float kArea = asfloat(0x3F350481u); // ~0.7071
    const float area_w = saturate(kArea * rcp(max(kArea, scoc * scoc)));

    float w_mid = 0.0f;
    if (is_mid)
    {
        if (relative_mode)
        {
            w_mid = 1.0f;
        }
        else
        {
            const float neg_d = -(abs_scoc - 1.0f);
            w_mid = saturate((neg_d == 0.0f) ? 1.0f : mad(neg_d, inv_mid_span, 1.0f));
        }
        acc.mid_coc_w  = mad(w_mid, scoc, acc.mid_coc_w);
        acc.mid_area_w = mad(area_w, w_mid, acc.mid_area_w);
    }

    const float w_rem = saturate(1.0f - w_mid);
    const float rem_area = area_w * w_rem;
    const float rem_coc  = w_rem * scoc;
    float w_near = 0.0f;
    float w_far  = 0.0f;
    if (is_near)
    {
        acc.near_area_w += rem_area;
        acc.near_coc_w  += rem_coc;
        w_near = w_rem;
    }
    else
    {
        acc.far_area_w += rem_area;
        acc.far_coc_w  += rem_coc;
        w_far = w_rem;
    }

    acc.far_rgb  = mad(w_far,  s_rgba.xyz, acc.far_rgb);
    acc.far_w   += w_far;
    acc.near_rgb = mad(w_near, s_rgba.xyz, acc.near_rgb);
    acc.near_w  += w_near;
    acc.mid_rgb  = mad(w_mid,  s_rgba.xyz, acc.mid_rgb);
    acc.mid_w   += w_mid;
}

static float2 square_to_concentric_disk(float sx, float sy, float sy_inv, bool sy_nz)
{
    const float sx2 = sx * sx;
    const float sy2 = sy * sy;
    float r;
    float phi;
    if (sx2 > sy2)
    {
        r   = sx;
        phi = asfloat(0x3F490FDBu) * (sy * rcp(sx)); // pi/4 * (sy/sx)
    }
    else
    {
        r = sy;
        if (sy_nz)
        {
            const float q = (sx == 0.0f) ? 0.0f : (sx * sy_inv);
            phi = mad(q, asfloat(0xBF490FDBu), asfloat(0x3FC90FDBu)); // pi/2 - pi/4*(sx/sy)
        }
        else
        {
            phi = 0.0f;
        }
    }
    // Exact range-reduced sin/cos matching Xbox HW trig reduction
    const float turns = phi * asfloat(0x3E22F983u); // 1/(2*pi)
    const float frac_t = mad(phi, asfloat(0x3E22F983u), -trunc(turns));
    const float wrapped = (frac_t == 0.0f) ? frac_t : (frac_t - round(frac_t));
    const float rad = wrapped * asfloat(0x40C90FDBu); // 2*pi
    const float abs_w = abs(wrapped);
    const float c = (abs_w == 0.25f) ? 0.0f : cos(rad);
    const float s = (abs_w == 0.5f)  ? 0.0f : sin(rad);
    return float2(r * c, r * s);
}

[numthreads(8, 8, 1)]
void CS_MainBlur(uint3 gid : SV_GroupID, uint3 gtid : SV_GroupThreadID)
{
    const uint ud0 = g_rage_table_base_bytes.x;
    const uint ud1 = g_rage_table_base_bytes.y;

    RWBuffer<uint> u_tile_list = ResourceDescriptorHeap[
        rage_table_view_slot(ud1, 4u, RAGE_NULL_UAV_TYPED_UINT)];
    const uint tile_xy = WaveReadLaneFirst(u_tile_list[gid.x]);
    const uint2 px = uint2((tile_xy & 0xFFFFu) + gtid.x, (tile_xy >> 16) + gtid.y);

    ByteAddressBuffer cb_res = rage_raw_srv(ud1, 8u);
    const float2 inv_out = asfloat(cb_res.Load2(24u));
    const float2 center_uv = float2(inv_out.x * (float(px.x) + 0.5f), inv_out.y * (float(px.y) + 0.5f));

    Texture2D<float4> t_src = ResourceDescriptorHeap[
        rage_table_view_slot(ud1, 2u, RAGE_NULL_SRV_TEX2D)];
    const float4 center_rgba = t_src.SampleLevel(g_sampler0, center_uv, 0.0f);
    const float  center_coc  = center_rgba.w;

    ByteAddressBuffer cb_dof = rage_raw_srv(ud1, 7u);
    const int4   tile_info = asint(cb_dof.Load4(184u));
    const float3 dof_flags = asfloat(cb_dof.Load4(240u)).xyz; // (mode_sel, rel_flag, jitter_scale)

    const int tx = min(tile_info.x, int(floor(asfloat(0x3D2AAAABu) * floor(float(tile_info.z) * center_uv.x))));
    const int ty = min(tile_info.y, int(floor(asfloat(0x3D2AAAABu) * floor(float(tile_info.w) * center_uv.y))));
    Texture2D<float4> t_tile_coc = ResourceDescriptorHeap[
        rage_table_view_slot(ud1, 3u, RAGE_NULL_SRV_TEX2D)];
    const float tile_max_coc = t_tile_coc.Load(int3(tx, ty, 0)).x;

    const float4 res_info   = asfloat(cb_res.Load4(0u)); // (inv_w, inv_h, w, h)
    const float2 dof_200    = asfloat(cb_dof.Load2(200u));
    const float  dof_224    = asfloat(cb_dof.Load(224u));
    const bool   rel_mode   = (dof_flags.y > 0.0f);
    const float  mid_thresh = rel_mode ? 1.0f : 2.0f;
    const float  inv_mid_sp = rcp(mid_thresh - 1.0f);

    DofAccum acc = dof_accum_zero();

    if (tile_max_coc > 8.0f)
    {
        // Large-CoC concentric-disk bokeh gather with blue-noise jitter
        ByteAddressBuffer cb_frame = rage_raw_srv(ud0, 6u);
        Buffer<uint> buf_bn = ResourceDescriptorHeap[
            rage_table_view_slot(ud0, 8u, RAGE_NULL_SRV_TYPED_UINT)];
        const uint frame_idx = cb_frame.Load(1520u);
        const uint bn_x = uint(int(res_info.z * center_uv.x)) & 127u;
        const uint bn_y = (uint(int(res_info.w * center_uv.y)) & 127u) << 7;
        const uint bn_idx = ((frame_idx << 14) & 114688u) | bn_y | bn_x;
        const uint bn_val = buf_bn[bn_idx];
        const float jx = mad(3.90625e-3f, float(bn_val & 255u) + 0.5f, -0.5f);
        const float jy = mad(3.90625e-3f, float((bn_val >> 8) & 255u) + 0.5f, -0.5f);

        if (dof_flags.x > 0.0f)
        {
            const float step_sz = max(4.0f, asfloat(0x3E924925u) * tile_max_coc);
            const float start_v = mad(step_sz, 0.5f, -tile_max_coc);
            const float inv_2c  = rcp(tile_max_coc * 2.0f);
            const float jit_s   = dof_flags.z * step_sz;
            const float off_jx  = mad(jit_s, jx, tile_max_coc);
            const float off_jy  = mad(jit_s, jy, tile_max_coc);

            for (float gy = start_v; gy < tile_max_coc; gy += step_sz)
            {
                const float y_raw = off_jy + gy;
                const float y_n   = (y_raw == 0.0f) ? 0.0f : (y_raw * inv_2c);
                const float sy    = mad(y_n, 2.0f, -1.0f);
                const float sy_d  = mad(y_n, 2.0f, asfloat(0xBF7FFFFEu));
                const float sy_i  = rcp(sy_d);
                const bool  sy_nz = (sy != 0.0f);

                for (float gx = start_v; gx < tile_max_coc; gx += step_sz)
                {
                    const float x_raw = off_jx + gx;
                    const float x_n   = (x_raw == 0.0f) ? 0.0f : (x_raw * inv_2c);
                    const float sx    = mad(x_n, 2.0f, -1.0f);

                    const float2 disk = square_to_concentric_disk(sx, sy, sy_i, sy_nz);
                    const float ox = round(dof_224 * (dof_200.y * (disk.x * tile_max_coc)));
                    const float oy = round(dof_200.y * (disk.y * tile_max_coc));
                    const float2 duv = float2(res_info.x * ox, res_info.y * oy);
                    const float4 s_rgba = t_src.SampleLevel(g_sampler0, center_uv + duv, 0.0f);
                    const float dist = dof_200.x * length(res_info.zw * duv);
                    if (abs(s_rgba.w) >= dist)
                    {
                        dof_add_sample(acc, s_rgba, center_coc, rel_mode, mid_thresh, inv_mid_sp);
                    }
                }
            }
        }
        else
        {
            const float jit_x = dof_flags.z * jx;
            const float jit_y = dof_flags.z * jy;

            for (int iy = 0; iy < 7; ++iy)
            {
                const float y_v  = float(iy) + jit_y;
                const float sy   = mad(asfloat(0x3EAAAAABu), y_v, -1.0f);
                const float sy_d = mad(y_v, asfloat(0x3EAAAAABu), asfloat(0xBF7FFFFEu));
                const float sy_i = rcp(sy_d);
                const bool  sy_nz = (sy != 0.0f);

                for (int ix = 0; ix < 7; ++ix)
                {
                    const float sx = mad(asfloat(0x3EAAAAABu), float(ix) + jit_x, -1.0f);
                    const float2 disk = square_to_concentric_disk(sx, sy, sy_i, sy_nz);
                    const float ox = dof_224 * (dof_200.y * (disk.x * tile_max_coc));
                    const float oy = dof_200.y * (disk.y * tile_max_coc);
                    const float2 duv = float2(res_info.x * ox, res_info.y * oy);
                    const float4 s_rgba = t_src.SampleLevel(g_sampler0, center_uv + duv, 0.0f);
                    const float dist = dof_200.x * length(res_info.zw * round(duv));
                    if (abs(s_rgba.w) >= dist)
                    {
                        dof_add_sample(acc, s_rgba, center_coc, rel_mode, mid_thresh, inv_mid_sp);
                    }
                }
            }
        }

        if (acc.mid_area_w == 0.0f)
        {
            dof_add_sample(acc, center_rgba, center_coc, rel_mode, mid_thresh, inv_mid_sp);
        }
    }
    else
    {
        // Small-CoC fixed concentric-ring bokeh gather (0, 8, 24, or 48 taps)
        const int level = clamp(int(floor(tile_max_coc + 0.5f)), 0, 6);
        const int rcnt  = kRingCount[level];
        const float rad = tile_max_coc * kRingScale[rcnt - 1];

        dof_add_sample(acc, center_rgba, center_coc, rel_mode, mid_thresh, inv_mid_sp);

        const int tap_end = (level == 0) ? 1 : ((level == 1) ? 9 : ((level < 6) ? 25 : 49));
        for (int t = 1; t < tap_end; ++t)
        {
            const float2 tap = kDiskTaps[t] * rad;
            const float ox = round(res_info.z * (res_info.x * (dof_224 * (dof_200.y * tap.x))));
            const float oy = round(res_info.w * (res_info.y * (dof_200.y * tap.y)));
            const float2 duv = float2(res_info.x * ox, res_info.y * oy);
            const float4 s_rgba = t_src.SampleLevel(g_sampler0, center_uv + duv, 0.0f);
            const float dist = dof_200.x * length(res_info.zw * duv);
            if (abs(s_rgba.w) >= dist)
            {
                dof_add_sample(acc, s_rgba, center_coc, rel_mode, mid_thresh, inv_mid_sp);
            }
        }
    }

    // Epilogue: Normalize near / mid / far layers and composite
    const float inv_near = rcp(max(asfloat(0x3727C5ACu), acc.near_w));
    const float inv_mid  = rcp(max(asfloat(0x3727C5ACu), acc.mid_w));
    const float inv_tot  = rcp((acc.near_w + acc.far_w) + acc.mid_w);

    const float3 near_rgb = acc.near_rgb * inv_near;
    const float  near_coc = acc.near_coc_w * inv_near;
    const float  near_abs = abs(near_coc);
    const float3 mid_rgb  = acc.mid_rgb * inv_mid;
    const float  mid_coc  = acc.mid_coc_w * inv_mid;
    const float  mid_abs  = abs(mid_coc);
    const float  near_frac = (acc.near_w == 0.0f) ? 0.0f : (acc.near_w * inv_tot);

    float3 out_rgb;
    float  out_coc_abs;
    float  out_coc_signed;

    if (acc.far_w == 0.0f)
    {
        out_rgb        = mad(near_frac, near_rgb - mid_rgb, mid_rgb);
        out_coc_abs    = mad(near_abs - mid_abs, near_frac, mid_abs);
        out_coc_signed = mad(near_coc - mid_coc, near_frac, mid_coc);
    }
    else
    {
        const float inv_far = rcp(max(asfloat(0x3727C5ACu), acc.far_w));
        const float3 far_rgb = acc.far_rgb * inv_far;
        const float  far_coc = acc.far_coc_w * inv_far;
        const float  far_abs = abs(far_coc);

        const float mid_frac = (acc.mid_w == 0.0f) ? 0.0f : (acc.mid_w * inv_tot);
        const float num_m = mad(acc.mid_area_w, 23.0f, asfloat(0x322BCC77u));
        const float den_m = mad(23.0f, acc.near_area_w + acc.far_area_w, mad(acc.mid_area_w, 23.0f, asfloat(0x3300D959u)));
        const float m_cov = max((num_m == 0.0f) ? 0.0f : (num_m * rcp(den_m)), mid_frac);

        const float3 bg_rgb = mad(m_cov, mid_rgb - far_rgb, far_rgb);
        const float  bg_abs = mad(mid_abs - far_abs, m_cov, far_abs);
        const float  bg_sgn = mad(mid_coc - far_coc, m_cov, far_coc);

        out_rgb        = mad(near_frac, near_rgb - bg_rgb, bg_rgb);
        out_coc_abs    = mad(near_abs - bg_abs, near_frac, bg_abs);
        out_coc_signed = mad(near_coc - bg_sgn, near_frac, bg_sgn);
    }

    const float coc_sign = (out_coc_signed < 0.0f) ? -1.0f : 1.0f;
    const float out_coc_enc = mad(coc_sign, saturate(out_coc_abs), 1.0f);

    RWTexture2D<float4> u_color = ResourceDescriptorHeap[
        rage_table_view_slot(ud1, 5u, RAGE_NULL_UAV_TEX2D)];
    RWTexture2D<float4> u_coc = ResourceDescriptorHeap[
        rage_table_view_slot(ud1, 6u, RAGE_NULL_UAV_TEX2D)];
    u_color[px] = float4(out_rgb, 1.0f);
    u_coc[px]   = float4(out_coc_enc, out_coc_enc, out_coc_enc, out_coc_enc);
}
