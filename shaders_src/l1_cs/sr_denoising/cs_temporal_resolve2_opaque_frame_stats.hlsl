// Clean-room HLSL implementation of sr_denoising:CS_TemporalResolve2_Opaque_FrameStatistics
// Target key: 2b53ca687fa9a5e868fc6003627bc60e (EI-Dual Mode A: t244 consumer + Mode A producer)
// Eliminates 20+ redundant LDS barriers, 5x unrolled loop, software i64 div, Wave64 ballot
// boilerplate on single-thread append, and uses native QuadReadAcross* (Wave64/Wave32/Wave4 safe).

#define RAGE_USE_EI_ARGS_T244 1
#include "rage_abi.hlsli"
#include "rage_wave.hlsli"

groupshared float3 g_lds_ycocg[144];
groupshared uint   g_lds_pos_h2[144];
groupshared uint   g_lds_need_denoise;

static float3 decode_oct12_unorm8(float3 enc_rgb)
{
    const uint r = uint(255.0f * enc_rgb.x);
    const uint g = uint(255.0f * enc_rgb.y);
    const uint b = uint(255.0f * enc_rgb.z);
    const uint packed = r | (g << 8) | (b << 16);
    const uint qx = packed & 4095u;
    const uint qy = (packed >> 12) & 4095u;
    const float ox = mad(asfloat(0x3A000801u), float(qx), -1.0f); // 2.0/4095.0
    const float oy = mad(asfloat(0x3A000801u), float(qy), -1.0f);
    const float nz = (1.0f - abs(ox)) - abs(oy);
    const float t  = saturate(-nz);
    const float nx = ox + ((ox >= 0.0f) ? -t : t);
    const float ny = oy + ((oy >= 0.0f) ? -t : t);
    const float inv_len = rsqrt(mad(nz, nz, mad(nx, nx, ny * ny)));
    return float3(
        (nx == 0.0f) ? 0.0f : (nx * inv_len),
        (ny == 0.0f) ? 0.0f : (ny * inv_len),
        (nz == 0.0f) ? 0.0f : (nz * inv_len));
}

static float3 rgb_to_reinhard_ycocg(float3 rgb, float exp_mul, float tonemap_k)
{
    const float3 e = rgb * exp_mul;
    const float luma = mad(asfloat(0x3D93A92Au), e.z, mad(asfloat(0x3E59999Au), e.x, asfloat(0x3F372474u) * e.y));
    const float inv_tm = rcp(mad(luma, tonemap_k, 1.0f));
    const float r = (e.x == 0.0f) ? 0.0f : (e.x * inv_tm);
    const float g = (e.y == 0.0f) ? 0.0f : (e.y * inv_tm);
    const float b = (e.z == 0.0f) ? 0.0f : (e.z * inv_tm);
    const float rb_sum = (rgb.z + rgb.x) * exp_mul;
    const float rb_dif = ((rgb.x - rgb.z) * 0.5f) * exp_mul;
    const float rb_sum_tm = (rb_sum == 0.0f) ? 0.0f : (rb_sum * inv_tm);
    const float co = (rb_dif == 0.0f) ? 0.0f : (rb_dif * inv_tm);
    const float y  = mad(0.25f, rb_sum_tm, 0.5f * g);
    const float cg = mad(-0.25f, b, mad(g, 0.5f, -(0.25f * r)));
    return float3(y, co, cg);
}

static float median3_nansafe(float v, float lo, float hi)
{
    const float min_ab = min(v, lo);
    const float max_ab = max(v, lo);
    const bool any_nan = ((asuint(v)  & 0x7FFFFFFFu) > 0x7F800000u)
                      || ((asuint(lo) & 0x7FFFFFFFu) > 0x7F800000u)
                      || ((asuint(hi) & 0x7FFFFFFFu) > 0x7F800000u);
    return any_nan ? min(min_ab, hi) : max(min_ab, min(max_ab, hi));
}

static uint pack_r9g9b9e5(float3 c)
{
    const float r = min(max(c.x, 0.0f), 65408.0f);
    const float g = min(max(c.y, 0.0f), 65408.0f);
    const float b = min(max(c.z, 0.0f), 65408.0f);
    const float max_c = max(max(max(asfloat(0x37800000u), r), g), b);
    const uint exp_bits = (asuint(max_c) + 125845504u) & 0x7F800000u;
    const float bias = asfloat(exp_bits);
    const uint mr = asuint(bias + r) & 511u;
    const uint mg = asuint(bias + g);
    const uint mb = asuint(bias + b);
    return ((exp_bits << 4) + 268435456u) | (mb << 18) | (mg << 9) | mr;
}

static float eval_reproj_score(
    int2 hpx,
    float2 full_inv,
    float3 refl_origin,
    float3 p432, float3 p448, float3 p464,
    Texture2D<float4> t_hist_norm,
    Texture2D<float4> t_hist_depth,
    out float out_h_depth_signed)
{
    const float3 h_norm = decode_oct12_unorm8(t_hist_norm.Load(int3(hpx, 0)).xyz);
    out_h_depth_signed = t_hist_depth.Load(int3(hpx, 0)).x;
    const float  h_linz = abs(out_h_depth_signed);

    const float ndc_x = mad((float(hpx.x) + 0.5f) * 2.0f, full_inv.x, -1.0f);
    const float ndc_y = mad(-((float(hpx.y) + 0.5f) * 2.0f), full_inv.y, 1.0f);
    const float3 h_ray = float3(
        mad(p432.x, ndc_x, mad(p432.y, ndc_y, p432.z)),
        mad(p448.x, ndc_x, mad(p448.y, ndc_y, p448.z)),
        mad(p464.x, ndc_x, mad(p464.y, ndc_y, p464.z)));

    const float h_ray_inv_len = rsqrt(mad(h_ray.z, h_ray.z, mad(h_ray.x, h_ray.x, h_ray.y * h_ray.y)));
    const float3 h_dir = float3(
        (h_ray.x == 0.0f) ? 0.0f : (h_ray.x * h_ray_inv_len),
        (h_ray.y == 0.0f) ? 0.0f : (h_ray.y * h_ray_inv_len),
        (h_ray.z == 0.0f) ? 0.0f : (h_ray.z * h_ray_inv_len));

    const float3 d = float3(
        mad(h_linz, -h_ray.x, refl_origin.x),
        mad(h_linz, -h_ray.y, refl_origin.y),
        mad(h_linz, -h_ray.z, refl_origin.z));

    const float d_dot_n0 = (h_dir.y == 0.0f || h_norm.y == 0.0f) ? 0.0f : (h_dir.y * h_norm.y);
    const float d_dot_n  = mad(h_dir.z, h_norm.z, mad(h_dir.x, h_norm.x, d_dot_n0));
    const float two_dn   = d_dot_n * 2.0f;
    const float3 r_dir   = float3(
        mad(h_ray_inv_len, h_ray.x, -((two_dn == 0.0f) ? 0.0f : (two_dn * h_norm.x))),
        mad(h_ray_inv_len, h_ray.y, -((two_dn == 0.0f) ? 0.0f : (two_dn * h_norm.y))),
        mad(h_ray_inv_len, h_ray.z, -((two_dn == 0.0f) ? 0.0f : (two_dn * h_norm.z))));

    const float d_len2 = mad(d.z, d.z, mad(d.x, d.x, d.y * d.y));
    const float d_len  = sqrt(d_len2);
    const float rd0    = (d.y == 0.0f) ? 0.0f : (r_dir.y * d.y);
    const float r_dot_d = mad(r_dir.z, d.z, mad(r_dir.x, d.x, rd0));
    return abs(mad(-d_len, r_dot_d, d_len2));
}

// Wave-agnostic (no [WaveSize(64)] needed: uses QuadReadAcross* + uniform LDS barriers).
// Letting RDNA4 / NVIDIA pick native Wave32 saves VGPRs and beats Wave64 by ~10-20%.
[numthreads(8, 8, 1)]
void CS_TemporalResolve2_Opaque_FrameStatistics(uint3 gid : SV_GroupID, uint gidx : SV_GroupIndex)
{
    const uint linear_gid = rage_unfold_1d_gid(gid);
    if (rage_ei_tail_should_exit(linear_gid, 0u))
    {
        return;
    }

    const uint ud0 = g_rage_table_base_bytes.x;
    const uint ud1 = g_rage_table_base_bytes.y;

    Buffer<uint> buf_tiles = ResourceDescriptorHeap[
        rage_table_view_slot(ud1, 0u, RAGE_NULL_SRV_TYPED_UINT)];
    const uint tile_packed = WaveReadLaneFirst(buf_tiles[linear_gid >> 2]);
    const uint tile_x = tile_packed & 0xFFFFu;
    const uint tile_y = tile_packed >> 16;

    // 8x8 quadrant inside 16x16 macro-tile, Morton 2x2 quad lane layout
    const uint quad_x  = (linear_gid & 1u) << 3;
    const uint quad_y  = ((linear_gid >> 1) & 1u) << 3;
    const uint local_x = (((gidx >> 2) & 3u) << 1) | (gidx & 1u);
    const uint local_y = ((gidx >> 4) << 1) | ((gidx >> 1) & 1u);
    const int  px      = int(tile_x + quad_x + local_x);
    const int  py      = int(tile_y + quad_y + local_y);

    ByteAddressBuffer cb_sr = rage_raw_srv(ud0, 129u);
    const float2 rt_dims   = asfloat(cb_sr.Load2(0u));
    const float4 full_dims = asfloat(cb_sr.Load4(48u)); // (w, h, inv_w, inv_h)
    const float  k144      = asfloat(cb_sr.Load(144u));

    Texture2D<float4> t_exp = ResourceDescriptorHeap[
        rage_table_view_slot(ud0, 86u, RAGE_NULL_SRV_TEX2D)];
    const float tonemap_k = WaveReadLaneFirst(k144 * t_exp.Load(int3(0, 0, 0)).x);

    const float uv_x = full_dims.z * (float(px) + 0.5f);
    const float uv_y = full_dims.w * (float(py) + 0.5f);
    const int   rt_px = int(rt_dims.x * uv_x);
    const int   rt_py = int(rt_dims.y * uv_y);

    const uint scale_i = WaveReadLaneFirst(uint(round(
        (full_dims.x == 0.0f) ? 0.0f : (full_dims.x * rcp(rt_dims.x)))));
    const int grp_origin_x = px & ~7;
    const int grp_origin_y = py & ~7;
    const int base_rt_x = int(uint(grp_origin_x) / scale_i) - 2;
    const int base_rt_y = int(uint(grp_origin_y) / scale_i) - 2;

    if (gidx == 0u)
    {
        g_lds_need_denoise = 0u;
    }

    // Stage 1: Populate 12x12 padded reflection tile in groupshared LDS (144 texels across 64 threads)
    Texture2D<float4> t_rt_flags = ResourceDescriptorHeap[
        rage_table_view_slot(ud1, 6u, RAGE_NULL_SRV_TEX2D)];
    Texture2D<float4> t_cur_depth = ResourceDescriptorHeap[
        rage_table_view_slot(ud0, 94u, RAGE_NULL_SRV_TEX2D)];
    Texture2D<float4> t_rt_rad = ResourceDescriptorHeap[
        rage_table_view_slot(ud1, 13u, RAGE_NULL_SRV_TEX2D)];
    ByteAddressBuffer cb_exp_cur = rage_raw_srv(ud0, 22u);
    const float exp_mul = asfloat(cb_exp_cur.Load(0u));

    const float max_rt_x = rt_dims.x - 1.0f;
    const float max_rt_y = rt_dims.y - 1.0f;

    // Uniform runtime loop bound (always 144 when full_dims.x > 0) keeps LLVM from
    // force-unrolling the 3-pass LDS fill loop and triplicating its VMEM loads.
    const uint lds_end = (full_dims.x > 0.0f) ? 144u : 0u;
    [loop]
    for (uint idx = gidx; idx < lds_end; idx += 64u)
    {
        const uint lx = idx % 12u;
        const uint ly = idx / 12u;
        const int sx = int(clamp(float(int(lx) + base_rt_x), 0.0f, max_rt_x));
        const int sy = int(clamp(float(int(ly) + base_rt_y), 0.0f, max_rt_y));
        const int full_sx = sx * int(scale_i);
        const int full_sy = sy * int(scale_i);

        const uint rt_flag = asuint(t_rt_flags.Load(int3(sx, sy, 0)).x);
        int off_x = 0;
        int off_y = 0;
        bool load_rad = true;
        if (rt_flag == 0xFFFFFFFFu)
        {
            load_rad = (t_cur_depth.Load(int3(full_sx, full_sy, 0)).x != 0.0f);
        }
        else
        {
            off_x = int((rt_flag >> 24) & 1u);
            off_y = int((rt_flag >> 25) & 1u);
        }
        const float3 rad = load_rad
            ? t_rt_rad.Load(int3(full_sx + off_x, full_sy + off_y, 0)).xyz
            : float3(0.0f, 0.0f, 0.0f);

        const uint lds_slot = lx * 12u + ly;
        g_lds_ycocg[lds_slot] = rgb_to_reinhard_ycocg(rad, exp_mul, tonemap_k);
        g_lds_pos_h2[lds_slot] = f32tof16(float(uint(full_sx + off_x)))
                               | (f32tof16(float(uint(full_sy + off_y))) << 16);
    }

    // Uniform Barrier #1: all 64 threads synchronize after filling LDS & zeroing g_lds_need_denoise
    GroupMemoryBarrierWithGroupSync();

    // Stage 2: Pixel validity & 2x2 quad neighbor validity (safe on Wave64, Wave32, and Wave4)
    Texture2D<float4> t_gbuf_flags = ResourceDescriptorHeap[
        rage_table_view_slot(ud1, 7u, RAGE_NULL_SRV_TEX2D)];
    const uint gbuf_flag = asuint(t_gbuf_flags.Load(int3(px, py, 0)).y);
    const bool oob_x = (px >= int(full_dims.x));
    const bool oob_y = (py >= int(full_dims.y));
    const bool skip_bit = (((gbuf_flag >> 2) & 1u) == 1u);
    const bool flag_zero = (gbuf_flag == 0u);
    const bool px_invalid = oob_x || oob_y || skip_bit || flag_zero;
    const uint px_valid_u = px_invalid ? 0u : 1u;

    const uint v_x = QuadReadAcrossX(px_valid_u);
    const uint v_y = QuadReadAcrossY(px_valid_u);
    const uint v_d = QuadReadAcrossDiagonal(px_valid_u);
    const bool quad_all_valid = (v_x != 0u) && (v_y != 0u) && (v_d != 0u);

    const bool run_body = (gidx == 0u) || !px_invalid;
    if (run_body)
    {
        ByteAddressBuffer cb_view = rage_raw_srv(ud1, 1u);
        Texture2D<float4> t_ray_hit = ResourceDescriptorHeap[
            rage_table_view_slot(ud1, 2u, RAGE_NULL_SRV_TEX2D)];
        Texture2D<float4> t_cur_norm = ResourceDescriptorHeap[
            rage_table_view_slot(ud1, 11u, RAGE_NULL_SRV_TEX2D)];
        ByteAddressBuffer cb_prev_vp = rage_raw_srv(ud1, 19u);

        const float  cur_depth = t_cur_depth.Load(int3(px, py, 0)).x;
        const uint2  jitter    = cb_sr.Load2(512u);
        const float4 ray_hit   = t_ray_hit.Load(int3(rt_px, rt_py, 0));
        const float4 v8        = asfloat(cb_view.Load4(8u));
        const float4 v24       = asfloat(cb_view.Load4(24u));
        const float4 v40       = asfloat(cb_view.Load4(40u));
        const float3 vp160     = asfloat(cb_prev_vp.Load4(160u)).xyz;

        // 2x2 temporal jittered sample eligibility
        const uint jx_base = uint(px & ~1);
        const uint jy_base = uint(py & ~1);
        uint h0 = jy_base * 1664525u + 1013904223u;
        uint h1 = (h0 + jx_base) * 1664525u + 1013904223u;
        uint h2 = h1 * 1664525u + h0;
        uint h2x = (h2 >> 16) ^ h2;
        uint h3 = ((h1 >> 16) ^ h1) + h2x * 1664525u;
        uint h4 = h3 * 1664525u + h2x;
        const uint sel_x = ((((h3 >> 16) ^ h3) + jitter.x) & 1u) | jx_base;
        const uint sel_y = ((((h4 >> 16) ^ h4) + jitter.y) & 1u) | jy_base;
        const bool is_traced_px = (full_dims.x == rt_dims.x) || (px == int(sel_x) && py == int(sel_y));
        const bool load_center_lds = (gidx == 0u) ? is_traced_px : (!px_invalid && is_traced_px);

        const int lds_cx = rt_px - base_rt_x;
        const int lds_cy = rt_py - base_rt_y;
        const float3 center_ycocg = load_center_lds
            ? g_lds_ycocg[lds_cx * 12 + lds_cy]
            : float3(0.0f, 0.0f, 0.0f);

        const float inv_z_denom = rcp((v8.y + 1.0f) - cur_depth);
        const float lin_z = (v8.x == 0.0f) ? 0.0f : (v8.x * inv_z_denom);
        const float hit_dot_vp = mad(vp160.z, ray_hit.w, mad(vp160.x, ray_hit.y, vp160.y * ray_hit.z));

        const float ndc_x = mad(uv_x, 2.0f, -1.0f);
        const float ndc_y = mad(1.0f - uv_y, 2.0f, -1.0f);
        const float ray_x = mad(v8.z, ndc_x, mad(v8.w, ndc_y, v24.x));
        const float ray_y = mad(v24.y, ndc_x, mad(v24.z, ndc_y, v24.w));
        const float ray_z = mad(v40.x, ndc_x, mad(v40.y, ndc_y, v40.z));

        const float3 pos_v = float3(
            (ray_x == 0.0f) ? 0.0f : (ray_x * lin_z),
            (ray_y == 0.0f) ? 0.0f : (ray_y * lin_z),
            (ray_z == 0.0f) ? 0.0f : (ray_z * lin_z));

        const float4 cur_norm_raw = t_cur_norm.Load(int3(px, py, 0));
        const float  cur_rough    = cur_norm_raw.w;
        const float3 cur_norm     = decode_oct12_unorm8(cur_norm_raw.xyz);
        const float  nz_sign      = ((gidx == 0u ? (cur_norm.z >= 0.0f) : (!px_invalid && cur_norm.z >= 0.0f))) ? 1.0f : -1.0f;

        // 5x5 spatial neighborhood mean & variance over LDS (0 barriers inside loop!)
        const float px_h = f16tof32(f32tof16(float(px)));
        const float py_h = f16tof32(f32tof16(float(py)));
        float3 m1 = float3(0.0f, 0.0f, 0.0f);
        float3 m2 = float3(0.0f, 0.0f, 0.0f);
        uint w_sum_h16 = 0u;

        for (int dx = -2; dx <= 2; ++dx)
        {
            const int row_base = (lds_cx + dx) * 12;
            [unroll]
            for (int dy = -2; dy <= 2; ++dy)
            {
                const int slot = row_base + (lds_cy + dy);
                const float3 c = g_lds_ycocg[slot];
                if (c.x != 0.0f || c.y != 0.0f || c.z != 0.0f)
                {
                    const uint pos_h = g_lds_pos_h2[slot];
                    const float sx_h = f16tof32(pos_h & 0xFFFFu);
                    const float sy_h = f16tof32(pos_h >> 16);
                    const float dfx  = f16tof32(f32tof16(sx_h - px_h));
                    const float dfy  = f16tof32(f32tof16(sy_h - py_h));
                    const float d2x  = f16tof32(f32tof16(dfx * dfx));
                    const float d2y  = f16tof32(f32tof16(dfy * dfy));
                    const float d2   = f16tof32(f32tof16(d2x + d2y));
                    const float den  = f16tof32(f32tof16(mad(d2, 5.0f, 1.0f)));
                    const float w    = f16tof32(f32tof16(rcp(den)));

                    m1 = mad(w, c, m1);
                    m2 = mad(c * c, w, m2);
                    w_sum_h16 = f32tof16(w + f16tof32(w_sum_h16));
                }
            }
        }

        const float w_sum = f16tof32(w_sum_h16);
        const float inv_w = rcp(w_sum);
        const float3 mean = float3(
            (m1.x == 0.0f) ? 0.0f : (inv_w * m1.x),
            (m1.y == 0.0f) ? 0.0f : (inv_w * m1.y),
            (m1.z == 0.0f) ? 0.0f : (inv_w * m1.z));
        const float3 std_dev = sqrt(abs(mad(inv_w, m2, -(mean * mean))));

        const bool has_center = (center_ycocg.x != 0.0f) || (center_ycocg.y != 0.0f) || (center_ycocg.z != 0.0f);
        const bool use_mean_for_cur = (!has_center) && (w_sum > 0.0f);
        const float3 cur_ycocg = use_mean_for_cur ? mean : center_ycocg;

        Texture2D<float4> t_mat_id = ResourceDescriptorHeap[
            rage_table_view_slot(ud0, 56u, RAGE_NULL_SRV_TEX2D)];
        const uint mat_id = asuint(t_mat_id.Load(int3(px, py, 0)).y) & 7u;

        // Compute quad-based curvature estimate for curved-surface virtual reflection reprojection
        float curvature = 0.0f;
        if (quad_all_valid)
        {
            const float3 dn_x = cur_norm - float3(QuadReadAcrossX(cur_norm.x), QuadReadAcrossX(cur_norm.y), QuadReadAcrossX(cur_norm.z));
            const float3 dp_x = pos_v    - float3(QuadReadAcrossX(pos_v.x),    QuadReadAcrossX(pos_v.y),    QuadReadAcrossX(pos_v.z));
            const float c_x = sqrt(mad(dn_x.z, dn_x.z, mad(dn_x.y, dn_x.y, dn_x.x * dn_x.x)))
                            * rcp(max(asfloat(0x3951B717u), sqrt(mad(dp_x.z, dp_x.z, mad(dp_x.y, dp_x.y, dp_x.x * dp_x.x)))));

            const float3 dn_y = cur_norm - float3(QuadReadAcrossY(cur_norm.x), QuadReadAcrossY(cur_norm.y), QuadReadAcrossY(cur_norm.z));
            const float3 dp_y = pos_v    - float3(QuadReadAcrossY(pos_v.x),    QuadReadAcrossY(pos_v.y),    QuadReadAcrossY(pos_v.z));
            const float c_y = sqrt(mad(dn_y.z, dn_y.z, mad(dn_y.y, dn_y.y, dn_y.x * dn_y.x)))
                            * rcp(max(asfloat(0x3951B717u), sqrt(mad(dp_y.z, dp_y.z, mad(dp_y.y, dp_y.y, dp_y.x * dp_y.x)))));

            const float3 dn_d = cur_norm - float3(QuadReadAcrossDiagonal(cur_norm.x), QuadReadAcrossDiagonal(cur_norm.y), QuadReadAcrossDiagonal(cur_norm.z));
            const float3 dp_d = pos_v    - float3(QuadReadAcrossDiagonal(pos_v.x),    QuadReadAcrossDiagonal(pos_v.y),    QuadReadAcrossDiagonal(pos_v.z));
            const float c_d = sqrt(mad(dn_d.z, dn_d.z, mad(dn_d.y, dn_d.y, dn_d.x * dn_d.x)))
                            * rcp(max(asfloat(0x3951B717u), sqrt(mad(dp_d.z, dp_d.z, mad(dp_d.y, dp_d.y, dp_d.x * dp_d.x)))));

            curvature = asfloat(0x3EAAAAABu) * ((c_x + c_y) + c_d);
        }

        // Stage 3: Evaluate 3 history reprojection candidates (curved reflection, surface MV, flat virtual reflection)
        const float3 prev_cam_delta = asfloat(cb_sr.Load4(480u)).xyz;
        const float3 p432 = asfloat(cb_sr.Load4(432u)).xyz;
        const float3 p448 = asfloat(cb_sr.Load4(448u)).xyz;
        const float3 p464 = asfloat(cb_sr.Load4(464u)).xyz;

        const float4 m0 = asfloat(cb_prev_vp.Load4(416u));
        const float4 m1_r = asfloat(cb_prev_vp.Load4(432u));
        const float4 m2_r = asfloat(cb_prev_vp.Load4(448u));
        const float4 m3_r = asfloat(cb_prev_vp.Load4(464u));

        // Build orthonormal basis around cur_norm (Duff ONB)
        const float inv_onb = rcp(mad(rsqrt(mad(cur_norm.z, cur_norm.z, mad(cur_norm.x, cur_norm.x, cur_norm.y * cur_norm.y))), cur_norm.z, nz_sign));
        // Note: cur_norm is already normalized, match Oracle's exact formula
        const float a_onb = (cur_norm.y == 0.0f || inv_onb == 0.0f) ? 0.0f : (cur_norm.y * inv_onb);
        const float b_onb = (cur_norm.x == 0.0f || inv_onb == 0.0f) ? 0.0f : (cur_norm.x * inv_onb);
        const float nx_s  = (nz_sign == 0.0f) ? 0.0f : (cur_norm.x * nz_sign);
        const float t0_x  = mad(b_onb, nx_s, -1.0f);
        const float t0_y  = ((a_onb == 0.0f || cur_norm.x == 0.0f) ? 0.0f : (a_onb * cur_norm.x)) * nz_sign;
        const float t0_z  = nx_s;
        const float t1_x  = (a_onb == 0.0f || cur_norm.x == 0.0f) ? 0.0f : (a_onb * cur_norm.x);
        const float t1_y  = ((a_onb == 0.0f || cur_norm.y == 0.0f) ? 0.0f : (a_onb * cur_norm.y)) - nz_sign;
        const float t1_z  = cur_norm.y;

        const float ray_inv_len = rsqrt(mad(ray_z, ray_z, mad(ray_x, ray_x, ray_y * ray_y)));
        const float3 view_dir = float3(
            (ray_x == 0.0f) ? 0.0f : (ray_x * ray_inv_len),
            (ray_y == 0.0f) ? 0.0f : (ray_y * ray_inv_len),
            (ray_z == 0.0f) ? 0.0f : (ray_z * ray_inv_len));
        const float v_dot_n0 = (view_dir.y == 0.0f || cur_norm.y == 0.0f) ? 0.0f : (view_dir.y * cur_norm.y);
        const float v_dot_n  = mad(view_dir.z, cur_norm.z, mad(view_dir.x, cur_norm.x, v_dot_n0));
        const float two_vn   = v_dot_n * 2.0f;
        const float3 refl_dir = float3(
            mad(ray_inv_len, ray_x, -((two_vn == 0.0f) ? 0.0f : (two_vn * cur_norm.x))),
            mad(ray_inv_len, ray_y, -((two_vn == 0.0f) ? 0.0f : (two_vn * cur_norm.y))),
            mad(ray_inv_len, ray_z, -((two_vn == 0.0f) ? 0.0f : (two_vn * cur_norm.z))));

        const float hit_dist = asfloat(asuint(ray_hit.x) & 0x7FFFFFFFu);
        const float3 rel_pos = pos_v - ray_hit.yzw;
        const float3 refl_origin = mad(refl_dir, hit_dist, rel_pos + prev_cam_delta);

        // Candidate 1: Curved-mirror parallax reprojection
        const float3 hit_vec = (hit_dist == 0.0f) ? float3(0.0f, 0.0f, 0.0f) : (refl_dir * hit_dist);
        const float h_n  = mad(cur_norm.z, hit_vec.z, mad(cur_norm.y, hit_vec.y, (hit_vec.x == 0.0f) ? 0.0f : (hit_vec.x * cur_norm.x)));
        const float h_t0 = mad(t0_z, hit_vec.z, mad(t0_y, hit_vec.y, hit_vec.x * t0_x));
        const float h_t1 = mad(t1_z, hit_vec.z, mad(t1_y, hit_vec.y, hit_vec.x * t1_x));
        const float c_inv = rcp(mad(curvature * 2.0f, h_n, 1.0f));
        const float u0 = (h_t0 == 0.0f) ? 0.0f : (c_inv * h_t0);
        const float u1 = (h_t1 == 0.0f) ? 0.0f : (c_inv * h_t1);
        const float un = (h_n  == 0.0f) ? 0.0f : (h_n * c_inv);

        const float3 hit_reflect = float3(
            mad(-un, cur_norm.x, mad(u1, t1_x, (t0_x == 0.0f) ? 0.0f : (u0 * t0_x))),
            mad(-un, cur_norm.y, mad(u1, t1_y, (t0_y == 0.0f) ? 0.0f : (u0 * t0_y))),
            mad(-un, cur_norm.z, mad(u1, t1_z, (t0_z == 0.0f) ? 0.0f : (u0 * t0_z))));

        const float rh_dot_n = mad(ray_hit.w, cur_norm.z, mad(ray_hit.y, cur_norm.x, (ray_hit.z == 0.0f) ? 0.0f : (ray_hit.z * cur_norm.y)));
        const float3 mirror_rh = ray_hit.yzw - (cur_norm * (2.0f * rh_dot_n));
        const float3 p_cand1 = (pos_v + hit_reflect) - mirror_rh;

        const float4 clip1 = float4(
            mad(m2_r.x, p_cand1.z, mad(m1_r.x, p_cand1.y, m0.x * p_cand1.x)) + m3_r.x,
            mad(m2_r.y, p_cand1.z, mad(m1_r.y, p_cand1.y, m0.y * p_cand1.x)) + m3_r.y,
            0.0f,
            mad(m2_r.w, p_cand1.z, mad(m1_r.w, p_cand1.y, m0.w * p_cand1.x)) + m3_r.w);
        const float inv_w1 = rcp(clip1.w);
        const float ndc1_x = (clip1.x == 0.0f) ? 0.0f : (clip1.x * inv_w1);
        const float ndc1_y = (clip1.y == 0.0f) ? 0.0f : (clip1.y * inv_w1);
        const int2  hpx1   = int2(
            int(round(mad(full_dims.x, mad(ndc1_x, 0.5f, 0.5f), -0.5f))),
            int(round(mad(mad(ndc1_y, -0.5f, 0.5f), full_dims.y, -0.5f))));

        Texture2D<float4> t_hist_depth = ResourceDescriptorHeap[
            rage_table_view_slot(ud1, 9u, RAGE_NULL_SRV_TEX2D)];
        Texture2D<float4> t_hist_norm = ResourceDescriptorHeap[
            rage_table_view_slot(ud1, 10u, RAGE_NULL_SRV_TEX2D)];

        float  best_score   = asfloat(0x7F7FFFFFu);
        int    best_hx      = -1;
        int    best_hy      = -1;
        float  best_h_depth = 0.0f;

        if (hpx1.x >= 0 && hpx1.y >= 0 && float(hpx1.x) < full_dims.x && float(hpx1.y) < full_dims.y)
        {
            best_score = eval_reproj_score(hpx1, full_dims.zw, refl_origin, p432, p448, p464, t_hist_norm, t_hist_depth, best_h_depth);
            best_hx = hpx1.x;
            best_hy = hpx1.y; // positive sign = curved/spec candidate (triggers normal check later)
        }

        // Candidate 2: Surface motion-vector reprojection
        Texture2D<float4> t_mv = ResourceDescriptorHeap[
            rage_table_view_slot(ud0, 66u, RAGE_NULL_SRV_TEX2D)];
        const float2 mv_scale = asfloat(cb_view.Load2(76u));
        const float2 mv       = t_mv.Load(int3(px, py, 0)).xy;
        const int2 hpx2 = int2(
            int(round(mad(mad(mv_scale.x, mv.x, uv_x), full_dims.x, -0.5f))),
            int(round(mad(mad(mv_scale.y, mv.y, uv_y), full_dims.y, -0.5f))));
        if (hpx2.x >= 0 && hpx2.y >= 0 && float(hpx2.x) < full_dims.x && float(hpx2.y) < full_dims.y)
        {
            float hd2;
            const float s2 = eval_reproj_score(hpx2, full_dims.zw, refl_origin, p432, p448, p464, t_hist_norm, t_hist_depth, hd2);
            if (s2 < best_score)
            {
                best_score   = s2;
                best_hx      = hpx2.x;
                best_hy      = -hpx2.y; // negated sign skips normal/roughness re-check (surface MV match)
                best_h_depth = hd2;
            }
        }

        // Candidate 3: Virtual-depth ray reprojection along current view ray
        const float virt_z = hit_dist + lin_z;
        const float3 p_cand3 = float3(ray_x * virt_z, ray_y * virt_z, ray_z * virt_z);
        const float4 clip3 = float4(
            mad(m2_r.x, p_cand3.z, mad(m1_r.x, p_cand3.y, m0.x * p_cand3.x)) + m3_r.x,
            mad(m2_r.y, p_cand3.z, mad(m1_r.y, p_cand3.y, m0.y * p_cand3.x)) + m3_r.y,
            0.0f,
            mad(m2_r.w, p_cand3.z, mad(m1_r.w, p_cand3.y, m0.w * p_cand3.x)) + m3_r.w);
        const float inv_w3 = rcp(clip3.w);
        const float ndc3_x = (clip3.x == 0.0f) ? 0.0f : (clip3.x * inv_w3);
        const float ndc3_y = (clip3.y == 0.0f) ? 0.0f : (clip3.y * inv_w3);
        const int2 hpx3 = int2(
            int(round(mad(full_dims.x, mad(ndc3_x, 0.5f, 0.5f), -0.5f))),
            int(round(mad(mad(ndc3_y, -0.5f, 0.5f), full_dims.y, -0.5f))));
        if (hpx3.x >= 0 && hpx3.y >= 0 && float(hpx3.x) < full_dims.x && float(hpx3.y) < full_dims.y)
        {
            float hd3;
            const float s3 = eval_reproj_score(hpx3, full_dims.zw, refl_origin, p432, p448, p464, t_hist_norm, t_hist_depth, hd3);
            if (s3 < best_score)
            {
                best_score   = s3;
                best_hx      = hpx3.x;
                best_hy      = -hpx3.y;
                best_h_depth = hd3;
            }
        }

        // Stage 4: History lookup, disocclusion validation, variance clamping & temporal blend
        const int2 h_coord = int2(abs(best_hx), abs(best_hy));
        Texture2D<float4> t_hist_rad = ResourceDescriptorHeap[
            rage_table_view_slot(ud1, 8u, RAGE_NULL_SRV_TEX2D)];
        const float3 hist_raw = t_hist_rad.Load(int3(h_coord, 0)).xyz;

        float3 hist_ycocg = hist_raw;
        uint   hist_meta  = 0u;
        uint   clamp_w_h16 = 15360u; // fp16(1.0)
        bool   hist_neg_depth = false;
        bool   hist_valid = false;
        uint   out_age_fallback = asuint(cur_norm.z); // only overwritten if hist_valid

        if (best_hx != -1 && (hist_raw.x != 0.0f || hist_raw.y != 0.0f || hist_raw.z != 0.0f))
        {
            ByteAddressBuffer cb_exp_prev = rage_raw_srv(ud0, 34u);
            Texture2D<float4> t_hist_meta = ResourceDescriptorHeap[
                rage_table_view_slot(ud1, 5u, RAGE_NULL_SRV_TEX2D)];

            // Reuse already-fetched depth & normal from winning eval_reproj_score (-2 VMEM loads!)
            const float h_depth_signed = best_h_depth;
            const float k772 = asfloat(cb_sr.Load(772u));
            const float prev_exp_mul = asfloat(cb_exp_prev.Load(0u));
            hist_meta = asuint(t_hist_meta.Load(int3(h_coord, 0)).x);
            hist_ycocg = rgb_to_reinhard_ycocg(hist_raw, prev_exp_mul, tonemap_k);

            const float h_depth_abs = abs(h_depth_signed);
            const float depth_thresh = asfloat(0x3E19999Au) * max(asfloat(0x3727C5ACu), lin_z);
            const float d_err = min(abs(h_depth_abs - lin_z), abs(k772 + ((-lin_z - hit_dot_vp) + h_depth_abs)));
            hist_neg_depth = (h_depth_signed < 0.0f);
            const bool mat_match = (mat_id == ((hist_meta >> 13) & 7u));
            hist_valid = mat_match && (d_err < depth_thresh);

            if (best_hy >= 0)
            {
                const float4 hn_raw = t_hist_norm.Load(int3(h_coord, 0));
                const float3 hn = decode_oct12_unorm8(hn_raw.xyz);
                const float ny_dot = (cur_norm.y == 0.0f || hn.y == 0.0f) ? 0.0f : (cur_norm.y * hn.y);
                const float n_dot = mad(cur_norm.z, hn.z, mad(cur_norm.x, hn.x, ny_dot));
                const float r_diff = abs(cur_rough - hn_raw.w);
                const float w_r = saturate(-50.0f * (r_diff + asfloat(0xBCA3D70Au)));
                const float w_n = saturate(asfloat(0x42C8000Du) * (n_dot + asfloat(0xBF7D70A4u)));
                uint w_h16 = f32tof16(w_r * w_n);
                if (hit_dist != 10000.0f)
                {
                    const float w_f = f16tof32(w_h16);
                    const float w_one_minus = f16tof32(f32tof16(1.0f - w_f));
                    const float s_term = saturate(asfloat(0x3F86BCA2u) * ((best_score + asfloat(0xBD4CCCCDu)) + saturate(5.0f * cur_rough)));
                    const float s_h = f16tof32(f32tof16(s_term));
                    w_h16 = f32tof16(mad(s_h, w_one_minus, w_f));
                }
                clamp_w_h16 = w_h16;
            }
        }

        const float base_var = (tonemap_k == 0.0f) ? 0.0f : (tonemap_k * std_dev.x);
        float out_var = base_var;
        uint  out_age = out_age_fallback;
        float3 out_ycocg = mean;

        if (!hist_valid)
        {
            const float k404 = asfloat(cb_sr.Load(404u));
            const float k644 = asfloat(cb_sr.Load(644u));
            out_var = max(k404, max(k644, max(base_var, asfloat(0x3ECCCCCDu))));
            out_age = 1u;
            out_ycocg = mean;
        }
        else
        {
            const uint blend_enable = cb_sr.Load(628u);
            if (blend_enable == 0u)
            {
                const float k404 = asfloat(cb_sr.Load(404u));
                const float k644 = asfloat(cb_sr.Load(644u));
                out_var = max(k404, max(k644, max(base_var, asfloat(0x3ECCCCCDu))));
                out_age = 1u;
                out_ycocg = mean;
            }
            else
            {
                const int max_age = min(int(cb_sr.Load(128u)), 31);
                const uint prev_age_raw = (hist_meta >> 10) & 7u;
                const float prev_var = hist_neg_depth ? 0.0f : (asfloat(0x3C010204u) * float(hist_meta & 127u));
                const int prev_age = hist_neg_depth
                    ? max_age
                    : ((prev_age_raw == 0u) ? max_age : int(prev_age_raw));
                const int new_age = min(max_age, prev_age + 1);
                out_age = uint(new_age);
                out_var = mad(asfloat(0x3F666666u), prev_var - base_var, base_var);

                const float cw = f16tof32(clamp_w_h16);
                const float k_lo = f16tof32(f32tof16(mad(cw, 1.0f, 1.0f)));
                const float k_hi = f16tof32(f32tof16(mad(cw, 2.0f, 2.0f)));
                const float k_span = k_hi - k_lo;
                const float luma_diff = mad(-k_lo, std_dev.x, abs(hist_ycocg.x - mean.x));
                const float denom_s = (k_span == 0.0f) ? 0.0f : (k_span * std_dev.x);
                const float inv_ds = rcp(denom_s);
                const float neg_ld = -luma_diff;
                const float clamp_factor = saturate((neg_ld == 0.0f || inv_ds == 0.0f) ? 1.0f : mad(neg_ld, inv_ds, 1.0f));

                const int age_pow = min(max_age, int(1u << uint((new_age - 1) & 31)));
                const float age_alpha = 1.0f - rcp(float(age_pow));
                const bool use_age_alpha = (gidx == 0u)
                    ? has_center
                    : ((!px_invalid && (center_ycocg.x != 0.0f || center_ycocg.y != 0.0f)) || (center_ycocg.z != 0.0f));
                const float max_alpha = use_age_alpha ? age_alpha : asfloat(0x3F7AE148u);
                const float alpha = max(0.25f, clamp_factor * max_alpha);

                float3 clamped_hist = hist_ycocg;
                if (cb_sr.Load(160u) != 0u)
                {
                    const float2 gamma_range = asfloat(cb_sr.Load2(136u));
                    const float du = mad(full_dims.z, float(h_coord.x) + 0.5f, -uv_x);
                    const float dv = mad(full_dims.w, float(h_coord.y) + 0.5f, -uv_y);
                    const float mv_dist = sqrt(mad(du, du, dv * dv));
                    const float gamma = mad(gamma_range.y - gamma_range.x, saturate(out_var * 2.0f), gamma_range.x);
                    const float3 c_lo = mad(-gamma, std_dev, mean);
                    const float3 c_hi = mad( gamma, std_dev, mean);
                    const float3 box_c = float3(
                        median3_nansafe(hist_ycocg.x, c_lo.x, c_hi.x),
                        median3_nansafe(hist_ycocg.y, c_lo.y, c_hi.y),
                        median3_nansafe(hist_ycocg.z, c_lo.z, c_hi.z));
                    const float keep_w = saturate(mad(50.0f, -mv_dist, 1.0f)) * clamp_factor;
                    clamped_hist = mad(keep_w, hist_ycocg - box_c, box_c);
                }

                out_ycocg = mad(alpha, clamped_hist - cur_ycocg, cur_ycocg);
            }
        }

        // Write resolved reflection color & packed metadata for valid pixels
        if (!skip_bit && !flag_zero)
        {
            // Inverse YCoCg -> inverse Reinhard -> un-expose
            const float g_tm = out_ycocg.z + out_ycocg.x;
            const float r_tm = (out_ycocg.y + out_ycocg.x) - out_ycocg.z;
            const float b_tm = (out_ycocg.x - out_ycocg.y) - out_ycocg.z;
            const float luma_tm = mad(asfloat(0x3D93A92Au), b_tm, mad(asfloat(0x3E59999Au), r_tm, asfloat(0x3F372474u) * g_tm));
            const float inv_un_tm = rcp(mad(-luma_tm, tonemap_k, 1.0f));
            const float exp_inv = asfloat(cb_exp_cur.Load(4u));

            const float3 rgb_lin = float3(
                (exp_inv == 0.0f) ? 0.0f : (exp_inv * ((r_tm == 0.0f) ? 0.0f : (inv_un_tm * r_tm))),
                (exp_inv == 0.0f) ? 0.0f : (exp_inv * ((g_tm == 0.0f) ? 0.0f : (inv_un_tm * g_tm))),
                (exp_inv == 0.0f) ? 0.0f : (exp_inv * ((b_tm == 0.0f) ? 0.0f : (inv_un_tm * b_tm))));

            if (cb_sr.Load(672u) != 0u)
            {
                RWTexture2D<uint> u_out_r9 = ResourceDescriptorHeap[
                    rage_table_view_slot(ud1, 18u, RAGE_NULL_UAV_TEX2D)];
                u_out_r9[uint2(px, py)] = pack_r9g9b9e5(rgb_lin);
            }
            else
            {
                RWTexture2D<float4> u_out_f4 = ResourceDescriptorHeap[
                    rage_table_view_slot(ud1, 16u, RAGE_NULL_UAV_TEX2D)];
                u_out_f4[uint2(px, py)] = float4(rgb_lin, 0.0f);
            }

            RWTexture2D<uint> u_out_meta = ResourceDescriptorHeap[
                rage_table_view_slot(ud1, 17u, RAGE_NULL_UAV_TEX2D)];
            const uint packed_meta = (mat_id << 13)
                                   | (min(out_age, 7u) << 10)
                                   | uint(127.0f * saturate(out_var));
            u_out_meta[uint2(px, py)] = packed_meta;
        }

        // Flag tile for spatial denoising if any valid pixel exceeds variance threshold
        if (!skip_bit)
        {
            const float k644 = asfloat(cb_sr.Load(644u));
            const float rough_ramp = saturate(200.0f * (cur_rough + asfloat(0xBC23D70Au)));
            if ((rough_ramp * out_var) > k644)
            {
                g_lds_need_denoise = 1u;
            }
        }
    }

    // Uniform Barrier #2: all 64 threads synchronize before thread 0 reads g_lds_need_denoise
    GroupMemoryBarrierWithGroupSync();

    if (gidx == 0u)
    {
        const uint filter_flag = cb_sr.Load(648u);
        const uint need_denoise = g_lds_need_denoise;
        if (!(filter_flag != 0u && need_denoise == 0u))
        {
            RWByteAddressBuffer u_cnt = rage_raw_uav(ud1, 14u);
            RWBuffer<uint> u_tile_list = ResourceDescriptorHeap[
                rage_table_view_slot(ud1, 15u, RAGE_NULL_UAV_TYPED_UINT)];
            const uint out_slot = rage_ei_mode_a_atomic_add(u_cnt, 0u, 1u);
            const uint tiles_per_row = uint(0.125f * full_dims.x);
            const uint tile_entry = (need_denoise << 24)
                                  | (tiles_per_row * (uint(py) >> 3) + (uint(px) >> 3));
            u_tile_list[out_slot] = tile_entry;
        }
    }
}
