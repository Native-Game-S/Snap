// Clean-room HLSL implementation of water_shading:CS_TransmissionVolumetricsTemporal_Tiled
// Key: 3d3cf5bfbddc... (water_shading:CS_TransmissionVolumetricsTemporal_Tiled_60c4612a_Wrapped)
//
// Tiled temporal reprojection & neighborhood-clamped accumulation for water volumetric
// transmission (companion to CS_TransmissionVolumetrics_Tiled):
//   - Decodes 8x8 sub-tile pixel coordinates from the packed active water tile list.
//   - Filters pixels against water vs opaque depth gather and early-clears inactive pixels.
//   - Computes a depth-weighted 3x3 spatial average and color AABB over the exact 8-offset
//     neighbor kernel, reprojects world position into the previous frame UV, validates the
//     2x2 bilinear history footprint against the 8x4 tile validity bitmask, applies exposure
//     renormalization + AABB clamping + temporal blend, and writes either R9G9B9E5 or RGBA16F.
//   - Eliminates the Wave32 offline translator's +82.2% lane_pairs bloat (purely uniform
//     tile decode with zero cross-lane dependencies).
//
// Descriptor layout (t0 = ud[0], t1 = ud[1], mode_flag = ud[10]):
//   t0[9]  : ByteAddressBuffer   cb_exp_curr  (+4: curr_exposure)
//   t0[19] : ByteAddressBuffer   cb_exp_prev  (+0: inv_prev_exposure)
//   t1[0]  : Buffer<float4>      tile_list    (packed u16 x | (u16 y << 16))
//   t1[1]  : ByteAddressBuffer   cb_view      (+8..+52: depth-to-view & ray basis)
//   t1[3]  : Texture2D<float4>   prev_mask    (u32 bitmask per 8x4 tile block)
//   t1[4]  : Texture2D<float4>   curr_weight  (.w = sample validity weight)
//   t1[6]  : Texture2D<float4>   depth_a      (comparison depth A)
//   t1[7]  : Texture2D<float4>   prev_color   (previous frame volumetric color)
//   t1[8]  : Texture2D<float4>   curr_color   (current frame volumetric color)
//   t1[9]  : Texture2D<float4>   curr_lin_z   (linear depth for spatial weights)
//   t1[10] : Texture2D<float4>   depth_b      (comparison depth B)
//   t1[11] : RWTexture2D<float4> dst_r9g9b9e5 (packed R9G9B9E5 output UAV)
//   t1[12] : RWTexture2D<float4> dst_rgba     (unpacked RGBA output UAV)
//   t1[13] : ByteAddressBuffer   cb_prev_vp   (+416..+479: prev view-proj 4x4)
//   t1[14] : ByteAddressBuffer   cb_water     (+16: dims, +48: sub_thr, +132: blend, +236: r9_flag)

#include "rage_abi.hlsli"

SamplerState g_samp0 : register(s0, space0);

static inline Texture2D<float4> rage_tex2d_f4(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_SRV_TEX2D)];
}

static inline RWTexture2D<float4> rage_rwtex2d_f4(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_UAV_TEX2D)];
}

static inline Buffer<float4> rage_tbuf_f4(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_SRV_TYPED_BUF)];
}

static inline float safe_mul(float a, float b)
{
    return (a == 0.0f) ? 0.0f : (a * b);
}

static inline uint pack_r9g9b9e5(float3 rgb)
{
    float3 c = clamp(rgb, 0.0f, 65408.0f);
    float m = max(max(1.52587890625e-5f, c.r), max(c.g, c.b));
    uint exp_bits = (asuint(m) + 0x07804000u) & 0x7F800000u;
    float bias_f = asfloat(exp_bits);
    uint rb = asuint(bias_f + c.r) & 0x1FFu;
    uint gb = asuint(bias_f + c.g);
    uint bb = asuint(bias_f + c.b);
    return ((exp_bits << 4) + 0x10000000u) | (bb << 18) | (gb << 9) | rb;
}

static inline void write_output(uint t1, ByteAddressBuffer cb_water, uint2 px, float3 rgb)
{
    if (cb_water.Load<uint>(236u) != 0u)
    {
        float p = asfloat(pack_r9g9b9e5(rgb));
        rage_rwtex2d_f4(t1, 11u)[px] = float4(p, p, p, p);
    }
    else
    {
        rage_rwtex2d_f4(t1, 12u)[px] = float4(rgb, 0.0f);
    }
}

static const int2 kNeighborOffsets[8] = {
    int2( 1,  0), int2(-1,  0),
    int2( 0,  1), int2( 0, -1),
    int2( 1,  1), int2(-1,  1),
    int2(-1,  1), int2(-1, -1)
};

[numthreads(8, 8, 1)]
void CS_TransmissionVolumetricsTemporal_Tiled(uint3 gid : SV_GroupID, uint3 gtid : SV_GroupThreadID)
{
    const uint t0        = g_rage_table_base_bytes.x;
    const uint t1        = g_rage_table_base_bytes.y;
    const uint mode_flag = g_rage_inline_1.z;

    ByteAddressBuffer cb_water = rage_raw_srv(t1, 14u);
    const float4 dim     = cb_water.Load<float4>(16u); // w, h, inv_w, inv_h
    const float  sub_thr = cb_water.Load<float>(48u);

    const bool  is_sub2  = (dim.x >= sub_thr);
    const uint  tile_idx = is_sub2 ? (gid.x >> 2) : gid.x;
    const uint  sub_rem  = is_sub2 ? (gid.x & 3u) : 0u;
    const uint  sub_x    = sub_rem & 1u;
    const uint  sub_y    = sub_rem >> 1;

    const uint packed_tile = asuint(rage_tbuf_f4(t1, 0u)[tile_idx].x);
    const uint px = (packed_tile & 0xFFFFu) + (sub_x << 3) + gtid.x;
    const uint py = (packed_tile >> 16)     + (sub_y << 3) + gtid.y;

    const uint dim_w = uint(dim.x);
    const uint dim_h = uint(dim.y);
    if (px >= dim_w || py >= dim_h)
        return;

    const uint opaque_zero = (g_rage_table_base_bytes.x == 0xFFFFFFFFu) ? 1u : 0u;
    const float2 px_center = asfloat(asuint(float2(float(px) + 0.5f, float(py) + 0.5f)) | opaque_zero);
    const float2 uv = asfloat(asuint(px_center * dim.zw) | opaque_zero);

    Texture2D<float4> depth_a = rage_tex2d_f4(t1, 6u);
    Texture2D<float4> depth_b = rage_tex2d_f4(t1, 10u);

    float4 gB = depth_b.GatherRed(g_samp0, uv);
    float4 gA = depth_a.GatherRed(g_samp0, uv);

    float maxB = max(max(gB.x, gB.y), max(gB.z, gB.w));
    float maxA = max(max(gA.x, gA.y), max(gA.z, gA.w));
    bool b_gt_a = (maxB > maxA);

    bool active = (mode_flag == 0u) ? b_gt_a : !b_gt_a;
    if (!active)
    {
        write_output(t1, cb_water, uint2(px, py), float3(0.0f, 0.0f, 0.0f));
        return;
    }

    float4 g_sel = b_gt_a ? gB : gA;
    if (g_sel.x == 0.0f && g_sel.y == 0.0f && g_sel.z == 0.0f && g_sel.w == 0.0f)
    {
        write_output(t1, cb_water, uint2(px, py), float3(0.0f, 0.0f, 0.0f));
        return;
    }

    // Spatial neighborhood average & min/max envelope
    Texture2D<float4> lin_z_tex = rage_tex2d_f4(t1, 9u);
    Texture2D<float4> curr_tex  = rage_tex2d_f4(t1, 8u);
    Texture2D<float4> wgt_tex   = rage_tex2d_f4(t1, 4u);

    const float  center_d = lin_z_tex.Load(int3(px, py, 0)).x;
    const float3 center_c = curr_tex.Load(int3(px, py, 0)).rgb;
    const float  center_w = wgt_tex.Load(int3(px, py, 0)).w;

    const float inv_d = rcp(max(asfloat(0x3727C5ACu), center_d));
    const int2  dim_i = int2(int(dim.x), int(dim.y));

    float3 sum_c = center_c;
    float  sum_w = center_w;
    float3 c_min = center_c;
    float3 c_max = center_c;

    for (uint i = 0u; i < 8u; ++i)
    {
        int2 ofs = kNeighborOffsets[i];
        int2 nc  = clamp(int2(int(px), int(py)) + ofs, int2(0, 0), dim_i);

        float nd = lin_z_tex.Load(int3(nc, 0)).x;
        float nw = wgt_tex.Load(int3(nc, 0)).w;
        float ad = abs(center_d - nd);
        float rel = mad(ad, inv_d, ad * inv_d);
        if (saturate(1.0f - rel) * nw > 0.0f)
        {
            float3 col = curr_tex.Load(int3(nc, 0)).rgb;
            float kw = mad(float(ofs.x), float(ofs.x), mad(float(ofs.y), float(ofs.y), 1.0f));
            sum_w += kw;
            sum_c = mad(kw, col, sum_c);
            c_max = max(c_max, col);
            c_min = min(c_min, col);
        }
    }

    float3 filtered_c = sum_c;
    if (sum_w > 0.0f)
    {
        float inv_sw = rcp(sum_w);
        filtered_c = float3(
            safe_mul(sum_c.r, inv_sw),
            safe_mul(sum_c.g, inv_sw),
            safe_mul(sum_c.b, inv_sw)
        );
    }

    // Reproject pixel world-ray position into previous frame UV
    ByteAddressBuffer cb_view = rage_raw_srv(t1, 1u);
    const float4 p8  = cb_view.Load<float4>(8u);
    const float4 p24 = cb_view.Load<float4>(24u);
    const float3 p40 = cb_view.Load<float3>(40u);

    const float min_g = min(min(min(g_sel.x, g_sel.y), g_sel.z), g_sel.w);
    const float ndc_x = asfloat(asuint(mad(uv.x, 2.0f, -1.0f)) | opaque_zero);
    const float one_minus_uvy = asfloat(asuint(1.0f - uv.y) | opaque_zero);
    const float ndc_y = asfloat(asuint(mad(one_minus_uvy, 2.0f, -1.0f)) | opaque_zero);

    const float p8y_p1 = asfloat(asuint(p8.y + 1.0f) | opaque_zero);
    const float rcp_den = asfloat(asuint(rcp(p8y_p1 - min_g)) | opaque_zero);
    const float lin_z = asfloat(asuint(safe_mul(p8.x, rcp_den)) | opaque_zero);
    const float rx = asfloat(asuint(mad(p8.z,  ndc_x, mad(p8.w,  ndc_y, p24.x))) | opaque_zero);
    const float ry = asfloat(asuint(mad(p24.y, ndc_x, mad(p24.z, ndc_y, p24.w))) | opaque_zero);
    const float rz = asfloat(asuint(mad(p40.x, ndc_x, mad(p40.y, ndc_y, p40.z))) | opaque_zero);

    const float vx = asfloat(asuint(safe_mul(rx, lin_z)) | opaque_zero);
    const float vy = asfloat(asuint(safe_mul(ry, lin_z)) | opaque_zero);
    const float vz = asfloat(asuint(safe_mul(rz, lin_z)) | opaque_zero);

    ByteAddressBuffer cb_prev = rage_raw_srv(t1, 13u);
    const float4 m0 = cb_prev.Load<float4>(416u);
    const float4 m1 = cb_prev.Load<float4>(432u);
    const float4 m2 = cb_prev.Load<float4>(448u);
    const float4 m3 = cb_prev.Load<float4>(464u);

    const float3 clip_lin = mad(m2.xyw, vz, mad(m1.xyw, vy, m0.xyw * vx));
    const float3 clip = asfloat(asuint(clip_lin) | opaque_zero) + m3.xyw;
    const float  inv_w = asfloat(asuint(rcp(clip.z)) | opaque_zero);
    const float2 prev_uv = asfloat(asuint(float2(
        mad(safe_mul(clip.x, inv_w),  0.5f, 0.5f),
        mad(safe_mul(clip.y, inv_w), -0.5f, 0.5f)
    )) | opaque_zero);

    float3 out_rgb = filtered_c;

    if (prev_uv.x > 0.0f && prev_uv.y > 0.0f && prev_uv.x < 1.0f && prev_uv.y < 1.0f)
    {
        const float2 p_lo = mad(prev_uv, dim.xy, -0.5f);
        const float2 p_hi = mad(prev_uv, dim.xy,  0.5f);

        const uint2 t_lo = uint2(p_lo * 0.125f);
        const uint2 t_hi = uint2(p_hi * 0.125f);

        Texture2D<float4> mask_tex = rage_tex2d_f4(t1, 3u);
        const uint mw00 = asuint(mask_tex.Load(int3(t_lo.x >> 3, t_lo.y >> 2, 0)).x);
        const uint mw10 = asuint(mask_tex.Load(int3(t_hi.x >> 3, t_lo.y >> 2, 0)).x);
        const uint mw01 = asuint(mask_tex.Load(int3(t_lo.x >> 3, t_hi.y >> 2, 0)).x);
        const uint mw11 = asuint(mask_tex.Load(int3(t_hi.x >> 3, t_hi.y >> 2, 0)).x);

        const uint b00 = 1u << (((t_lo.y & 3u) << 3) | (t_lo.x & 7u));
        const uint b10 = 1u << (((t_lo.y & 3u) << 3) | (t_hi.x & 7u));
        const uint b01 = 1u << (((t_hi.y & 3u) << 3) | (t_lo.x & 7u));
        const uint b11 = 1u << (((t_hi.y & 3u) << 3) | (t_hi.x & 7u));

        const bool v00 = ((mw00 & b00) != 0u);
        const bool v10 = ((mw10 & b10) != 0u);
        const bool v01 = ((mw01 & b01) != 0u);
        const bool v11 = ((mw11 & b11) != 0u);

        const float2 gather_uv = float2(floor(p_lo.x) + 1.0f, floor(p_lo.y) + 1.0f) * dim.zw;
        Texture2D<float4> prev_tex = rage_tex2d_f4(t1, 7u);
        float4 hr = prev_tex.GatherRed(g_samp0, gather_uv);
        float4 hg = prev_tex.GatherGreen(g_samp0, gather_uv);
        float4 hb = prev_tex.GatherBlue(g_samp0, gather_uv);

        const float2 f = frac(p_lo);
        const float2 of = 1.0f - f;

        // DXIL TextureGather corners: w=(0,0), z=(1,0), x=(0,1), y=(1,1)
        const float3 c00 = float3(hr.w, hg.w, hb.w);
        const float3 c10 = float3(hr.z, hg.z, hb.z);
        const float3 c01 = float3(hr.x, hg.x, hb.x);
        const float3 c11 = float3(hr.y, hg.y, hb.y);

        float w00 = (v00 && ((c00.r + c00.g) + c00.b > 0.0f)) ? (of.y * of.x) : 0.0f;
        float w10 = (v10 && ((c10.r + c10.g) + c10.b > 0.0f)) ? (of.y * f.x)  : 0.0f;
        float w01 = (v01 && ((c01.r + c01.g) + c01.b > 0.0f)) ? (of.x * f.y)  : 0.0f;
        float w11 = (v11 && ((c11.r + c11.g) + c11.b > 0.0f)) ? (f.y  * f.x)  : 0.0f;

        if (w00 > 0.0f || w10 > 0.0f || w01 > 0.0f || w11 > 0.0f)
        {
            float3 h00 = v00 ? c00 : float3(0.0f, 0.0f, 0.0f);
            float3 h10 = v10 ? c10 : float3(0.0f, 0.0f, 0.0f);
            float3 h01 = v01 ? c01 : float3(0.0f, 0.0f, 0.0f);
            float3 h11 = v11 ? c11 : float3(0.0f, 0.0f, 0.0f);

            float3 h_sum = mad(h01, w01, mad(h11, w11, mad(h00, w00, h10 * w10)));
            float  w_tot = asfloat(asuint(w00 + w10) | opaque_zero) + (w01 + w11);
            float  inv_wt = rcp(w_tot);

            float3 hist = float3(
                safe_mul(h_sum.r, inv_wt),
                safe_mul(h_sum.g, inv_wt),
                safe_mul(h_sum.b, inv_wt)
            );

            float inv_prev_exp = rage_raw_srv(t0, 19u).Load<float>(0u);
            float curr_exp     = rage_raw_srv(t0, 9u).Load<float>(4u);
            hist = float3(
                safe_mul(inv_prev_exp, hist.r),
                safe_mul(inv_prev_exp, hist.g),
                safe_mul(inv_prev_exp, hist.b)
            ) * curr_exp;

            float3 hist_clamped = clamp(hist, c_min, c_max);
            float  blend = cb_water.Load<float>(132u);
            float3 diff_c = asfloat(asuint(hist_clamped - filtered_c) | opaque_zero);
            out_rgb = mad(blend, diff_c, filtered_c);
        }
    }

    write_output(t1, cb_water, uint2(px, py), out_rgb);
}
