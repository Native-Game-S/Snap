// Clean-room HLSL rewrite of indirect_diffuse_lighting:CS_FinalGather_{0,1}_1_1_0_a1d0fa7d_Wrapped
// Keys:
//   FG_ENABLE_SSS=0 -> ff325958a4135c8645dedc534e1c2f3c (CS_FinalGather_0_1_1_0)
//   FG_ENABLE_SSS=1 -> f75c3d454a44e1f94debb9a70ca62527 (CS_FinalGather_1_1_1_0)
// Route A ABI: b0 (4 dwords), t244 space1 (EI Mode A folded args), static samplers s0 & s1, 0 bridge slots.

#ifndef FG_ENABLE_SSS
#define FG_ENABLE_SSS 0
#endif

#define RAGE_USE_EI_ARGS_T244
#include "rage_abi.hlsli"
#include "rage_wave.hlsli"

SamplerState g_linear_clamp  : register(s0, space0);
SamplerState g_linear_border : register(s1, space0);

// ---------------------------------------------------------------------------
// Exact RAGE encoding / math helpers
// ---------------------------------------------------------------------------

// Unpack 12-bit octahedral normal stored in R8G8B8 (24 bits)
float3 decode_oct_12bit(float3 rgb_unorm)
{
    uint3 b = uint3(rgb_unorm * 255.0f);
    uint packed24 = b.x | (b.y << 8) | (b.z << 16);
    float2 oct = float2(packed24 & 4095u, (packed24 >> 12) & 4095u) * (2.0f / 4095.0f) - 1.0f;
    float z = 1.0f - abs(oct.x) - abs(oct.y);
    float t = saturate(-z);
    float2 xy = oct + float2(oct.x >= 0.0f ? -t : t, oct.y >= 0.0f ? -t : t);
    float inv_l = rsqrt(mad(z, z, mad(xy.x, xy.x, xy.y * xy.y)));
    return float3(
        (xy.x == 0.0f) ? 0.0f : (xy.x * inv_l),
        (xy.y == 0.0f) ? 0.0f : (xy.y * inv_l),
        (z    == 0.0f) ? 0.0f : (z    * inv_l)
    );
}

// Unpack 8-bit xyz normal stored in 24 bits of a uint
float3 decode_probe_normal8(uint packed24)
{
    float3 v = mad(float3(
        float(packed24 & 255u),
        float((packed24 >> 8) & 255u),
        float((packed24 >> 16) & 255u)
    ), 2.0f / 255.0f, -1.0f);
    float inv_l = rsqrt(mad(v.z, v.z, mad(v.x, v.x, v.y * v.y)));
    float3 n = float3(
        (v.x == 0.0f) ? 0.0f : (v.x * inv_l),
        (v.y == 0.0f) ? 0.0f : (v.y * inv_l),
        (v.z == 0.0f) ? 0.0f : (v.z * inv_l)
    );
    return n;
}

// Unpack RGB9E5 shared-exponent color from uint (R9G9B9E5)
float3 unpack_rgb9e5(uint p)
{
    int e = int(p >> 27) - 24;
    float scale = exp2(float(e));
    float r = float(p & 511u);
    float g = float((p >> 9) & 511u);
    float b = float((p >> 18) & 511u);
    return float3(r, g, b) * scale;
}

// Pack linear float3 into RGB9E5 uint matching RAGE's hardware/shader bit-exact path
uint pack_rgb9e5(float3 rgb)
{
    float3 c = clamp(rgb, 0.0f, 65408.0f);
    float max_c = max(max(c.x, c.y), max(c.z, exp2(-16.0f)));
    uint max_bits = asuint(max_c);
    uint exp_bits = (max_bits + 125845504u) & 0x7F800000u;
    float addend = asfloat(exp_bits);
    uint rm = asuint(c.x + addend) & 511u;
    uint gm = asuint(c.y + addend) & 511u;
    uint bm = asuint(c.z + addend) & 511u;
    uint e_packed = (exp_bits << 4) + 0x10000000u;
    return e_packed | (bm << 18) | (gm << 9) | rm;
}

// 24-bit LCG/xorshift hash matching RAGE's probe reservoir RNG
float probe_hash_01(uint seed)
{
    uint h = ((seed & 0xFFFFFFu) * 12616645u + 1013904223u);
    h ^= (h >> 12);
    h = ((h & 0xFFFFFFu) * 12616645u + 1289706101u);
    h ^= (h >> 12);
    h = ((h & 0xFFFFFFu) * 12616645u + 1640531513u);
    h = (h & 0xFFFFFFu) ^ (h >> 12);
    return float(h) * (1.0f / 16777216.0f);
}

// Equal-area concentric-disk octahedral mapping of unit direction -> [0, 1]^2
float2 encode_equal_area_oct(float3 d)
{
    float ax = abs(d.x);
    float ay = abs(d.y);
    float az = abs(d.z);
    float mx = max(ax, ay);
    float mn = min(ax, ay);
    float r = sqrt(1.0f - az);
    float t = mn * rcp(mx + 5.42101086e-20f);
    // Degree-5 polynomial approximation of (2/pi)*atan(t)
    float p = -0.0251390971f;
    p = mad(p, t,  0.0419038832f);
    p = mad(p, t,  0.0881770700f);
    p = mad(p, t, -0.2473337350f);
    p = mad(p, t,  0.00615720171f);
    p = mad(p, t,  0.636226535f);
    float phi = (ax < ay) ? mad(-p, t, 0.999995947f) : mad(p, t, 4.06758545e-06f);
    float v = (phi == 0.0f) ? 0.0f : (phi * r);
    float u = mad(r, -phi, r);
    if (d.z < 0.0f)
    {
        float ou = mad(-phi, r, 1.0f);
        float ov = 1.0f - u;
        u = ou;
        v = ov;
    }
    u = asfloat(asuint(u) ^ (asuint(d.x) & 0x80000000u));
    v = asfloat(asuint(v) ^ (asuint(d.y) & 0x80000000u));
    // Rotate 45 deg into [0,1]^2 (matches lines 2956-2962 / 3192-3195)
    return float2(mad(u + v, 0.5f, 0.5f), mad(u - v, 0.5f, 0.5f));
}

// Build orthonormal basis from probe normal and transform world direction to probe-local space
// (Duff et al. Frisvad-revised basis, exact FMad order matching lines 2825-2898 & 3109-3145)
float3 world_to_probe_local(float3 dir_w, float3 probe_n)
{
    float s = (probe_n.z >= 0.0f) ? 1.0f : -1.0f;
    float a_pos = rcp(s + probe_n.z);
    float py_a = (probe_n.y == 0.0f || a_pos == 0.0f) ? 0.0f : (probe_n.y * a_pos);
    float px_a = (probe_n.x == 0.0f || a_pos == 0.0f) ? 0.0f : (probe_n.x * a_pos);
    float sx = s * probe_n.x;
    float neg_b = (py_a == 0.0f || probe_n.x == 0.0f) ? 0.0f : (py_a * probe_n.x);
    float neg_b2y = mad(py_a, probe_n.y, -s);
    float neg_b1x = mad(px_a, sx, -1.0f);
    float neg_b1y = s * neg_b;
    float lx = mad(sx, dir_w.z, mad(neg_b1y, dir_w.y, neg_b1x * dir_w.x));
    float ly = mad(probe_n.y, dir_w.z, mad(neg_b2y, dir_w.y, neg_b * dir_w.x));
    float lz = mad(probe_n.z, dir_w.z, mad(probe_n.y, dir_w.y, (dir_w.x == 0.0f) ? 0.0f : (probe_n.x * dir_w.x)));
    return float3(lx, ly, lz);
}

// Exact reflection matching Oracle y,x,z dot + FMad order (lines 2870-2885)
float3 reflect_exact(float3 v, float3 n)
{
    float d_vn = mad(v.z, n.z, mad(v.x, n.x, (v.y == 0.0f || n.y == 0.0f) ? 0.0f : (v.y * n.y)));
    float neg_2d = -(d_vn * 2.0f);
    return mad(neg_2d, n, v);
}

// Sample 8x8 octahedral probe atlas with manual trilinear mip interpolation across mips 0..3
float3 sample_probe_atlas_trilinear(
    Texture2D<float4> atlas_tex,
    uint probe_id,
    float2 oct_uv,
    float mip_f,
    float2 inv_atlas_size)
{
    float mip_clamped = min(2.0f, mip_f);
    float m0_f = floor(mip_clamped);
    float mf = frac(mip_clamped);
    float m1_f = min(3.0f, m0_f + 1.0f);
    uint m0 = uint(m0_f);
    uint m1 = uint(m1_f);

    float tile_x = float((probe_id << 3) & 2040u);
    float tile_y = float((probe_id >> 5) & 134217720u);

    float res0 = float(8u >> (m0 & 31u));
    float hi0 = max(0.5f, res0 - 0.5f);
    float lo0 = min(0.5f, res0 - 0.5f);
    float inv_res0 = rcp(res0);
    float2 c0 = clamp(oct_uv * res0, lo0, hi0) * 8.0f;
    float2 uv0 = mad(c0, inv_res0, float2(tile_x, tile_y)) * inv_atlas_size;

    float res1 = float(8u >> (m1 & 31u));
    float hi1 = max(0.5f, res1 - 0.5f);
    float lo1 = min(0.5f, res1 - 0.5f);
    float inv_res1 = rcp(res1);
    float2 c1 = clamp(oct_uv * res1, lo1, hi1) * 8.0f;
    float2 uv1 = mad(c1, inv_res1, float2(tile_x, tile_y)) * inv_atlas_size;

    float3 s0 = atlas_tex.SampleLevel(g_linear_clamp, uv0, m0_f).rgb;
    float3 s1 = atlas_tex.SampleLevel(g_linear_clamp, uv1, m1_f).rgb;
    return lerp(s0, s1, mf);
}

// Evaluate L2 9-coefficient FP16 SH stored in 56 bytes/probe at ud[0][33]
float3 eval_probe_sh9(ByteAddressBuffer sh_buf, uint probe_id, float sh_w0, float3 sh_w1, float3 sh_w2_a, float sh_w2_xxyy, float sh_w2_zz)
{
    uint base = probe_id * 56u;
    uint4 d0 = sh_buf.Load4(base + 0u);
    uint4 d1 = sh_buf.Load4(base + 16u);
    uint4 d2 = sh_buf.Load4(base + 32u);
    uint2 d3 = sh_buf.Load2(base + 48u);

    // Unpack interleaved 27 fp16 coefficients matching exact layout (lines 2021-2087)
    float3 c0      = float3(f16tof32(d0.x),       f16tof32(d0.x >> 16), f16tof32(d0.y));
    float3 c1_x    = float3(f16tof32(d0.y >> 16), f16tof32(d0.w >> 16), f16tof32(d1.y >> 16));
    float3 c1_y    = float3(f16tof32(d0.z),       f16tof32(d0.z >> 16), f16tof32(d0.w));
    float3 c1_z    = float3(f16tof32(d1.x),       f16tof32(d1.x >> 16), f16tof32(d1.y));
    float3 c2_xz   = float3(f16tof32(d1.z),       f16tof32(d1.z >> 16), f16tof32(d1.w));
    float3 c2_xxyy = float3(f16tof32(d1.w >> 16), f16tof32(d2.y >> 16), f16tof32(d2.w >> 16));
    float3 c2_yz   = float3(f16tof32(d2.x),       f16tof32(d2.x >> 16), f16tof32(d2.y));
    float3 c2_xy   = float3(f16tof32(d2.z),       f16tof32(d2.z >> 16), f16tof32(d2.w));
    float3 c2_zz   = float3(f16tof32(d3.x),       f16tof32(d3.x >> 16), f16tof32(d3.y));

    float3 acc = c0 * sh_w0;
    acc = mad(c1_x, sh_w1.x, acc);
    acc = mad(c1_y, sh_w1.y, acc);
    acc = mad(c1_z, sh_w1.z, acc);
    acc = mad(c2_xz, sh_w2_a.x, acc);
    acc = mad(c2_xxyy, sh_w2_xxyy, acc);
    acc = mad(c2_yz, sh_w2_a.y, acc);
    acc = mad(c2_xy, sh_w2_a.z, acc);
    acc = mad(c2_zz, sh_w2_zz, acc);
    return max(0.0f, acc);
}

// ---------------------------------------------------------------------------
// Probe Reservoir Structure & Cell Evaluator (eliminates 3x Oracle duplication)
// ---------------------------------------------------------------------------

struct ProbeReservoir
{
    int4   ids;
    float4 weights;
    int    best_id;
    float  best_score;
    int    wrs_id;
    float  w_sum;
};

struct ProbeQueryCtx
{
    uint   grid_w;
    uint   grid_h;
    int    max_layers;
    float2 cell_pos;       // (cell_x, cell_y) in probe-grid coordinates
    float2 inv_full_size;  // (1/W, 1/H) of full GBuffer
    float3 cam_col0;       // ray basis X
    float3 cam_col1;       // ray basis Y
    float3 cam_col2;       // ray basis origin/Z
    float  lin_depth;
    float  inv_lin_depth;
    float3 surf_normal;
    float  plane_d;        // -dot(surf_pos_cam, surf_normal)
    uint   rng_seed_base;
};

void evaluate_probe_cell(
    ByteAddressBuffer probe_buf,
    int cell_x,
    int cell_y,
    ProbeQueryCtx ctx,
    inout ProbeReservoir res)
{
    if (ctx.max_layers < 1) return;
    int cx = clamp(cell_x, 0, int(ctx.grid_w) - 1);
    int cy = clamp(cell_y, 0, int(ctx.grid_h) - 1);
    uint cell_base = uint(cy) * ctx.grid_w + uint(cx);
    uint layer_stride = ctx.grid_w * ctx.grid_h;

    for (int layer = 0; layer < ctx.max_layers; ++layer)
    {
        uint probe_id = uint(layer) * layer_stride + cell_base;
        uint3 raw = probe_buf.Load3(probe_id * 12u);
        uint packed_xy = raw.x;
        float p_depth = asfloat(raw.y);
        uint packed_n = raw.z;

        if (p_depth < 0.0f) break;

        float px = float(packed_xy & 8191u) + 0.5f;
        float py = float((packed_xy >> 13) & 8191u) + 0.5f;
        // Guard p_uv with max(0.0f, ...) so backend rounds p_uv before p_ndc (matches Oracle v_mul + v_add mul:2)
        float2 p_uv = max(float2(0.0f, 0.0f), float2(px, py) * ctx.inv_full_size);
        float2 p_ndc = float2(mad(p_uv.x, 2.0f, -1.0f), mad(p_uv.y, -2.0f, 1.0f));
        float3 p_ray = mad(ctx.cam_col0, p_ndc.x, mad(ctx.cam_col1, p_ndc.y, ctx.cam_col2));
        float3 p_pos = p_ray * p_depth;
        float3 p_n = decode_probe_normal8(packed_n);

        // Spatial Gaussian weight in probe-grid coordinates (exp(-2 * d^2))
        float dx_g = abs(mad(float(ctx.grid_w), p_uv.x, -ctx.cell_pos.x));
        float dy_g = abs(mad(float(ctx.grid_h), p_uv.y, -ctx.cell_pos.y));
        float w_spatial = exp2(-2.88539004f * mad(dx_g, dx_g, dy_g * dy_g));

        // Normal similarity weight
        float ndot = mad(p_n.z, ctx.surf_normal.z, mad(p_n.x, ctx.surf_normal.x, p_n.y * ctx.surf_normal.y));
        float w_norm = max(0.0f, ndot);
        w_norm *= w_norm;

        // Plane-distance weight (exp(-5e5 * (plane_dist / depth)^2))
        float plane_dist = abs(mad(p_pos.x, ctx.surf_normal.x, mad(p_pos.y, ctx.surf_normal.y, mad(p_pos.z, ctx.surf_normal.z, ctx.plane_d))));
        float rel_plane = plane_dist * ctx.inv_lin_depth;
        float w_plane = exp2(-500000.0f * (rel_plane * rel_plane));

        // Relative depth discontinuity weight
        float d_depth = abs(p_depth - ctx.lin_depth);
        float w_depth = saturate(mad(1.33333337f, -(d_depth * rcp(max(1e-5f, ctx.lin_depth))), 1.0f));

        float w = ((w_norm * w_spatial) * w_plane) * w_depth;

        // Fallback best-probe score: strongly prefer same-hemisphere probes (avoiding back-facing
        // probes whose SH back hemisphere evaluates to 0) and closer depth/screen distance.
        float ndot_pos = max(0.0f, ndot);
        float score = mad(ndot_pos, ndot_pos, 0.001f) * rcp((d_depth + 0.25f) * mad(dx_g, dx_g, mad(dy_g, dy_g, 1.0f)));
        if (score > res.best_score)
        {
            res.best_score = score;
            res.best_id = int(probe_id);
        }

        if (w > 0.0f)
        {
            res.w_sum += w;
            float r = probe_hash_01(probe_id + ctx.rng_seed_base);
            float inv_wsum = rcp(res.w_sum);
            float wrs_prob = w * inv_wsum;
            if (r < wrs_prob)
            {
                res.wrs_id = int(probe_id);
            }

            // Find slot with smallest stored weight
            uint min_idx = (res.weights.y < res.weights.x) ? 1u : 0u;
            float min_w = min(res.weights.x, res.weights.y);
            if (res.weights.z < min_w) { min_idx = 2u; min_w = res.weights.z; }
            if (res.weights.w < min_w) { min_idx = 3u; min_w = res.weights.w; }

            float inv_w = rcp(w);
            float log_r = log2(r);
            float key = exp2((log_r == 0.0f || inv_w == 0.0f) ? 0.0f : (log_r * inv_w));
            if (key > min_w)
            {
                if (min_idx == 0u)      { res.ids.x = int(probe_id); res.weights.x = w; }
                else if (min_idx == 1u) { res.ids.y = int(probe_id); res.weights.y = w; }
                else if (min_idx == 2u) { res.ids.z = int(probe_id); res.weights.z = w; }
                else                    { res.ids.w = int(probe_id); res.weights.w = w; }
            }
        }

        // Bit 31 of packed_xy == 0 terminates layer chain (signed > -1, i.e., >= 0)
        if (int(packed_xy) >= 0) break;
    }
}

#if FG_ENABLE_SSS
// Decode RAGE GBuffer material ID (0..31) -> material flag bitmask (pure ALU bit-masks, zero .rodata)
uint decode_material_flags(uint mat_id)
{
    uint bit = 1u << (mat_id & 31u);
    uint flags = 0u;
    if ((bit & 0x0003E002u) != 0u) flags |= 1u;
    if ((bit & 0x00710008u) != 0u) flags |= 2u;
    if ((bit & 0x000C2004u) != 0u) flags |= 4u;
    if ((bit & 0x001C0080u) != 0u) flags |= 8u;
    if ((bit & 0x08000020u) != 0u) flags |= 16u;
    if ((bit & 0x20680000u) != 0u) flags |= 32u;
    if ((bit & 0x01800010u) != 0u) flags |= 64u;
    if ((bit & 0x00000040u) != 0u) flags |= 128u;
    if ((bit & 0x02C00200u) != 0u) flags |= 512u;
    if ((bit & 0x00600000u) != 0u) flags |= 1024u;
    if ((bit & 0x0C020100u) != 0u) flags |= 4096u;
    if ((bit & 0x20000000u) != 0u) flags |= 8192u;
    if ((bit & 0x00000400u) != 0u) flags |= 16384u;
    if ((bit & 0x0300D800u) != 0u) flags |= 32768u;
    if ((bit & 0x00009000u) != 0u) flags |= 65536u;
    if ((bit & 0x0C000000u) != 0u) flags |= 131072u;
    if ((bit & 0x10000000u) != 0u) flags |= 262144u;
    return flags;
}
#endif

// ---------------------------------------------------------------------------
// Main Compute Kernel
// ---------------------------------------------------------------------------

// 32 threads = 1 native Wave32 on both AMD RDNA and NVIDIA/Intel/WARP (no Wave64 half-mask waste)
[numthreads(8, 4, 1)]
void CS_FinalGather(uint3 gid : SV_GroupID, uint3 gtid : SV_GroupThreadID)
{
    const uint linear_gid = rage_unfold_1d_gid(gid);
    if (rage_ei_tail_should_exit(linear_gid, 0u))
    {
        return;
    }

    const uint t0 = g_rage_table_base_bytes.x;
    const uint t1 = g_rage_table_base_bytes.y;

    ByteAddressBuffer fg_cb = rage_raw_srv(t1, 18u);
    uint2 dispatch_cfg = fg_cb.Load2(500u);
    int max_layers = int(dispatch_cfg.x);
    uint checkerboard = dispatch_cfg.y;

    Buffer<uint> tile_list = ResourceDescriptorHeap[rage_table_view_slot(t1, 1u, RAGE_NULL_SRV_TYPED_BUF)];
    uint tile_idx = linear_gid >> (checkerboard != 0u ? 2u : 3u);
#if FG_ENABLE_SSS
    // SSS pass reads the second half of tile_list starting at tiles_x * tiles_y
    ByteAddressBuffer view_cb = rage_raw_srv(t1, 3u);
    float4 full_dims = view_cb.Load<float4>(68u); // (full_w, full_h, inv_full_w, inv_full_h)
    uint tiles_x = (WaveReadLaneFirst(uint(full_dims.x)) + 15u) >> 4;
    uint tiles_y = (WaveReadLaneFirst(uint(full_dims.y)) + 15u) >> 4;
    tile_idx += tiles_x * tiles_y;
#endif
    uint tile_packed = WaveReadLaneFirst(tile_list[tile_idx]);
    uint tile_x0 = tile_packed & 0xFFFFu;
    uint tile_y0 = tile_packed >> 16;

    uint local_x = ((linear_gid << 3) & 8u) + gtid.x;
    uint local_y = (((linear_gid & (checkerboard != 0u ? 2u : 6u)) << 1) + gtid.y);
    uint px = tile_x0 + local_x;
    uint py = (checkerboard != 0u) ? (tile_y0 + (local_y << 1) + ((tile_packed + local_x) & 1u)) : (tile_y0 + local_y);

    float4 rt_dims = fg_cb.Load<float4>(16u); // (width, height, inv_w, inv_h)
    if (float(px) > (rt_dims.x - 1.0f) || float(py) > (rt_dims.y - 1.0f))
    {
        return;
    }

    Texture2D<float4> depth_tex = ResourceDescriptorHeap[rage_table_view_slot(t0, 86u, RAGE_NULL_SRV_TEX2D)];
    float raw_depth0 = depth_tex.Load(int3(px, py, 0)).x;
    if (raw_depth0 == 0.0f)
    {
        uint pack_fmt = fg_cb.Load(44u);
        if (pack_fmt != 0u)
        {
            RWTexture2D<uint> out_packed = ResourceDescriptorHeap[rage_table_view_slot(t1, 15u, RAGE_NULL_UAV_TEX2D)];
            out_packed[uint2(px, py)] = 0u;
        }
        else
        {
            RWTexture2D<float4> out_diff = ResourceDescriptorHeap[rage_table_view_slot(t1, 14u, RAGE_NULL_UAV_TEX2D)];
            out_diff[uint2(px, py)] = float4(0.0f, 0.0f, 0.0f, 0.0f);
        }
        return;
    }

    float2 screen_uv = saturate((float2(px, py) + 0.5f) * rt_dims.zw);

    // Optional 16x16 tile mask early-out (ud[0][123]@2520 + ud[0][56])
    ByteAddressBuffer world_cb = rage_raw_srv(t0, 123u);
    uint2 mask_en = world_cb.Load2(2520u);
    if (mask_en.x != 0u && mask_en.y != 0u)
    {
        Texture2D<uint> tile_mask = ResourceDescriptorHeap[rage_table_view_slot(t0, 56u, RAGE_NULL_SRV_TEX2D)];
        if (tile_mask.Load(int3(px >> 4, py >> 4, 0)).x != 0u)
        {
            uint pack_fmt = fg_cb.Load(44u);
            if (pack_fmt != 0u)
            {
                RWTexture2D<uint> out_packed = ResourceDescriptorHeap[rage_table_view_slot(t1, 15u, RAGE_NULL_UAV_TEX2D)];
                out_packed[uint2(px, py)] = 0u;
            }
            else
            {
                RWTexture2D<float4> out_diff = ResourceDescriptorHeap[rage_table_view_slot(t1, 14u, RAGE_NULL_UAV_TEX2D)];
                out_diff[uint2(px, py)] = float4(0.0f, 0.0f, 0.0f, 0.0f);
            }
            return;
        }
    }

    // Reconstruct full-res GBuffer pixel coord & camera ray from ud[1][3]
#if !FG_ENABLE_SSS
    ByteAddressBuffer view_cb = rage_raw_srv(t1, 3u);
    float4 full_dims = view_cb.Load<float4>(68u); // (full_w, full_h, inv_full_w, inv_full_h)
#endif
    float4 vc8  = view_cb.Load<float4>(8u);       // (proj_scale, proj_bias, cam_col0.x, cam_col1.x)
    float4 vc24 = view_cb.Load<float4>(24u);      // (cam_col2.x, cam_col0.y, cam_col1.y, cam_col2.y)
    float3 vc40 = view_cb.Load<float3>(40u);      // (cam_col0.z, cam_col1.z, cam_col2.z)

    uint full_x = uint(full_dims.x * screen_uv.x);
    uint full_y = uint(full_dims.y * screen_uv.y);
    float2 ndc = float2(
        mad(WaveReadLaneFirst(full_dims.z * 2.0f), float(full_x) + 0.5f, -1.0f),
        mad(-(full_dims.w * 2.0f),                 float(full_y) + 0.5f,  1.0f)
    );
    float3 cam_col0 = float3(vc8.z, vc24.y, vc40.x);
    float3 cam_col1 = float3(vc8.w, vc24.z, vc40.y);
    float3 cam_col2 = float3(vc24.x, vc24.w, vc40.z);
    float3 cam_ray = mad(cam_col0, ndc.x, mad(cam_col1, ndc.y, cam_col2));

    uint fg_flags = fg_cb.Load(324u);
    float depth_sample;
    if ((fg_flags & 1u) != 0u)
    {
        Texture2D<float4> alt_depth = ResourceDescriptorHeap[rage_table_view_slot(t0, 94u, RAGE_NULL_SRV_TEX2D)];
        depth_sample = abs(alt_depth.Load(int3(full_x, full_y, 0)).x);
    }
    else
    {
        depth_sample = depth_tex.Load(int3(full_x, full_y, 0)).x;
    }

    float inv_d = rcp((vc8.y + 1.0f) - depth_sample);
    float lin_depth = (vc8.x == 0.0f) ? 0.0f : (vc8.x * inv_d);
    float3 cam_pos = float3(
        (cam_ray.x == 0.0f) ? 0.0f : (cam_ray.x * lin_depth),
        (cam_ray.y == 0.0f) ? 0.0f : (cam_ray.y * lin_depth),
        (cam_ray.z == 0.0f) ? 0.0f : (cam_ray.z * lin_depth)
    );
    float vd_rsq = rsqrt(mad(cam_ray.z, cam_ray.z, mad(cam_ray.x, cam_ray.x, cam_ray.y * cam_ray.y)));
    float3 view_dir = float3(
        (cam_ray.x == 0.0f) ? 0.0f : (cam_ray.x * vd_rsq),
        (cam_ray.y == 0.0f) ? 0.0f : (cam_ray.y * vd_rsq),
        (cam_ray.z == 0.0f) ? 0.0f : (cam_ray.z * vd_rsq)
    );

    ByteAddressBuffer cam_cb = rage_raw_srv(t1, 17u);

    // Load GBuffer normal + roughness (ud[1][5]) and stencil/flags (ud[0][58])
    Texture2D<float4> gbuf_norm_tex = ResourceDescriptorHeap[rage_table_view_slot(t1, 5u, RAGE_NULL_SRV_TEX2D)];
    float4 gbuf_nr = gbuf_norm_tex.Load(int3(px, py, 0));
    float3 surf_normal = decode_oct_12bit(gbuf_nr.rgb);
    float rough_u = float(uint(gbuf_nr.a * 255.0f) & 127u) * (1.0f / 127.0f);
    float roughness = max(0.001f, rough_u * rough_u);

    Texture2D<uint4> stencil_tex = ResourceDescriptorHeap[rage_table_view_slot(t0, 58u, RAGE_NULL_SRV_TEX2D)];
    uint stencil_g = stencil_tex.Load(int3(full_x, full_y, 0)).y;
    bool is_interior = (((stencil_g >> 3) & 1u) != 0u);
    float interior_f = is_interior ? 1.0f : 0.0f;

    ByteAddressBuffer gi_cb = rage_raw_srv(t0, 28u);
    ByteAddressBuffer env_cb = rage_raw_srv(t0, 31u);

    // Blue-noise spatial jitter & probe-grid lookup (ud[0][48], ud[0][28]@1796, ud[1][18]@40,104)
    uint2 frame_and_pack = fg_cb.Load2(40u);
    uint frame_idx = frame_and_pack.x;
    uint pack_fmt  = frame_and_pack.y;
    float jitter_amp = fg_cb.Load<float>(104u);

    uint3 grid_info = gi_cb.Load3(1796u); // (grid_w, grid_h, cell_px_size)
    uint grid_w = grid_info.x;
    uint grid_h = grid_info.y;
    float cell_px = float(grid_info.z);

    Buffer<uint> bn_buf = ResourceDescriptorHeap[rage_table_view_slot(t0, 48u, RAGE_NULL_SRV_TYPED_BUF)];
    uint bn_idx = ((tile_packed + local_x) & 127u) | ((py << 7) & 16256u) | ((frame_idx << 14) & 114688u);
    uint bn_raw = bn_buf[bn_idx];
    float3 bn = (float3(bn_raw & 255u, (bn_raw >> 8) & 255u, (bn_raw >> 16) & 255u) + 0.5f) * (1.0f / 256.0f);
    float2 jitter_dir = (bn.xy * 2.0f - 1.0f) * jitter_amp;

    // Sample jittered depth to damp jitter across geometric edges
    uint jit_x = uint(mad(cell_px, jitter_dir.x, full_dims.x * screen_uv.x));
    uint jit_y = uint(mad(cell_px, jitter_dir.y, full_dims.y * screen_uv.y));
    float2 jit_ndc = float2(
        mad(WaveReadLaneFirst(full_dims.z * 2.0f), float(jit_x) + 0.5f, -1.0f),
        mad(-(full_dims.w * 2.0f),                 float(jit_y) + 0.5f,  1.0f)
    );
    float3 jit_ray = mad(cam_col0, jit_ndc.x, mad(cam_col1, jit_ndc.y, cam_col2));
    float jit_depth_raw;
    if ((fg_flags & 1u) != 0u)
    {
        Texture2D<float4> alt_depth = ResourceDescriptorHeap[rage_table_view_slot(t0, 94u, RAGE_NULL_SRV_TEX2D)];
        jit_depth_raw = abs(alt_depth.Load(int3(jit_x, jit_y, 0)).x);
    }
    else
    {
        jit_depth_raw = depth_tex.Load(int3(jit_x, jit_y, 0)).x;
    }
    float jit_inv_d = rcp((vc8.y + 1.0f) - jit_depth_raw);
    float jit_lin_depth = (vc8.x == 0.0f) ? 0.0f : (vc8.x * jit_inv_d);
    float3 jit_pos = float3(
        (jit_ray.x == 0.0f) ? 0.0f : (jit_ray.x * jit_lin_depth),
        (jit_ray.y == 0.0f) ? 0.0f : (jit_ray.y * jit_lin_depth),
        (jit_ray.z == 0.0f) ? 0.0f : (jit_ray.z * jit_lin_depth)
    );
    float plane_d = mad(-cam_pos.z, surf_normal.z, -mad(cam_pos.x, surf_normal.x, cam_pos.y * surf_normal.y));
    float inv_lin_depth = rcp(lin_depth);
    float jit_plane_err = abs(mad(jit_pos.x, surf_normal.x, mad(jit_pos.y, surf_normal.y, mad(jit_pos.z, surf_normal.z, plane_d)))) * inv_lin_depth;
    float jit_weight = mad(exp2(-10000.0f * (jit_plane_err * jit_plane_err)), 0.75f, 0.25f);

    float inv_cell_px = rcp(cell_px);
    float2 cell_pos = float2(
        mad(jit_weight, jitter_dir.x, (full_dims.x * screen_uv.x) * inv_cell_px),
        mad(jit_weight, jitter_dir.y, (full_dims.y * screen_uv.y) * inv_cell_px)
    );

    // -----------------------------------------------------------------------
    // 2x2 Probe Grid + 2 Fallback Cells Weighted Reservoir Sampling (ud[0][35])
    // -----------------------------------------------------------------------
    ByteAddressBuffer probe_buf = rage_raw_srv(t0, 35u);
    ProbeQueryCtx qctx;
    qctx.grid_w        = grid_w;
    qctx.grid_h        = grid_h;
    qctx.max_layers    = max_layers;
    qctx.cell_pos      = cell_pos;
    qctx.inv_full_size = full_dims.zw;
    qctx.cam_col0      = cam_col0;
    qctx.cam_col1      = cam_col1;
    qctx.cam_col2      = cam_col2;
    qctx.lin_depth     = lin_depth;
    qctx.inv_lin_depth = inv_lin_depth;
    qctx.surf_normal   = surf_normal;
    qctx.plane_d       = plane_d;
    qctx.rng_seed_base = asuint(bn.z);

    ProbeReservoir res;
    res.ids        = int4(-1, -1, -1, -1);
    res.weights    = float4(0.0f, 0.0f, 0.0f, 0.0f);
    res.best_id    = -1;
    res.best_score = 0.0f;
    res.wrs_id     = -1;
    res.w_sum      = 0.0f;

    int base_cx = int(cell_pos.x - 0.5f);
    int base_cy = int(cell_pos.y - 0.5f);

    // Single unified zero-alloca cell loop: 4 cells (2x2: cx outer, cy inner) + up to 5 remaining 3x3 fallback cells
    // when res.w_sum == 0.0f (zero extra cost on 99% common case where 2x2 already finds a valid probe).
    int center_cx = int(cell_pos.x);
    int center_cy = int(cell_pos.y);
    int step_x = (((floor(cell_pos.x) + 0.5f) - cell_pos.x) > 0.0f) ? 1 : -1;
    int step_y = (((floor(cell_pos.y) + 0.5f) - cell_pos.y) > 0.0f) ? 1 : -1;

    [loop]
    for (uint pass_i = 0u; pass_i < 9u; ++pass_i)
    {
        int cx, cy;
        if (pass_i < 4u)
        {
            cx = base_cx + int(pass_i >> 1);
            cy = base_cy + int(pass_i & 1u);
        }
        else
        {
            if (res.w_sum > 0.0f)
            {
                break;
            }
            if (pass_i == 4u)
            {
                cx = center_cx + step_x;
                cy = center_cy;
            }
            else if (pass_i == 5u)
            {
                cx = center_cx;
                cy = center_cy + step_y;
            }
            else if (pass_i == 6u)
            {
                cx = center_cx - step_x;
                cy = center_cy + step_y;
            }
            else if (pass_i == 7u)
            {
                cx = center_cx + step_x;
                cy = center_cy - step_y;
            }
            else
            {
                cx = center_cx + step_x;
                cy = center_cy + step_y;
            }
        }
        evaluate_probe_cell(probe_buf, cx, cy, qctx, res);
    }

    const int chosen_probe = (res.wrs_id != -1) ? res.wrs_id : res.best_id;

    // -----------------------------------------------------------------------
    // 5-tap Bent-Normal & AO Filter (ud[0][100])
    // -----------------------------------------------------------------------
    Texture2D<float4> bn_ao_tex = ResourceDescriptorHeap[rage_table_view_slot(t0, 100u, RAGE_NULL_SRV_TEX2D)];
    float3 b_c = bn_ao_tex.Load(int3(px,     py,     0)).rgb * 2.0f - 1.0f;
    float3 b_r = bn_ao_tex.Load(int3(px + 1, py,     0)).rgb * 2.0f - 1.0f;
    float3 b_l = bn_ao_tex.Load(int3(px - 1, py,     0)).rgb * 2.0f - 1.0f;
    float3 b_d = bn_ao_tex.Load(int3(px,     py + 1, 0)).rgb * 2.0f - 1.0f;
    float3 b_u = bn_ao_tex.Load(int3(px,     py - 1, 0)).rgb * 2.0f - 1.0f;

    float wr = (mad(b_r.z, surf_normal.z, mad(b_r.x, surf_normal.x, b_r.y * surf_normal.y)) > 0.0f) ? 0.8f : 0.0f;
    float wl = (mad(b_l.z, surf_normal.z, mad(b_l.x, surf_normal.x, b_l.y * surf_normal.y)) > 0.0f) ? 0.8f : 0.0f;
    float wd = (mad(b_d.z, surf_normal.z, mad(b_d.x, surf_normal.x, b_d.y * surf_normal.y)) > 0.0f) ? 0.8f : 0.0f;
    float wu = (mad(b_u.z, surf_normal.z, mad(b_u.x, surf_normal.x, b_u.y * surf_normal.y)) > 0.0f) ? 0.8f : 0.0f;

    float inv_bw = rcp((((1.0f + wr) + wl) + wd) + wu);
    float3 b_sum = mad(wu, b_u, mad(wd, b_d, mad(wl, b_l, mad(wr, b_r, b_c))));
    float3 b_avg = float3(
        (b_sum.x == 0.0f) ? 0.0f : (b_sum.x * inv_bw),
        (b_sum.y == 0.0f) ? 0.0f : (b_sum.y * inv_bw),
        (b_sum.z == 0.0f) ? 0.0f : (b_sum.z * inv_bw)
    );
    float lc = sqrt(mad(b_c.z, b_c.z, mad(b_c.x, b_c.x, b_c.y * b_c.y)));
    float lr = sqrt(mad(b_r.z, b_r.z, mad(b_r.x, b_r.x, b_r.y * b_r.y)));
    float ll = sqrt(mad(b_l.z, b_l.z, mad(b_l.x, b_l.x, b_l.y * b_l.y)));
    float ld = sqrt(mad(b_d.z, b_d.z, mad(b_d.x, b_d.x, b_d.y * b_d.y)));
    float lu = sqrt(mad(b_u.z, b_u.z, mad(b_u.x, b_u.x, b_u.y * b_u.y)));
    float ao_len_sum = mad(wu, lu, mad(wd, ld, mad(wl, ll, mad(wr, lr, lc))));
    float ao_len_avg = (ao_len_sum == 0.0f) ? 0.0f : (ao_len_sum * inv_bw);

    float  b_rsq = rsqrt(mad(b_avg.z, b_avg.z, mad(b_avg.x, b_avg.x, b_avg.y * b_avg.y)));
    float3 bv_scaled = float3(
        (b_avg.x == 0.0f || ao_len_avg == 0.0f) ? 0.0f : (b_avg.x * ao_len_avg),
        (b_avg.y == 0.0f || ao_len_avg == 0.0f) ? 0.0f : (b_avg.y * ao_len_avg),
        (b_avg.z == 0.0f || ao_len_avg == 0.0f) ? 0.0f : (b_avg.z * ao_len_avg)
    );
    float3 bent_vec = float3(
        (bv_scaled.x == 0.0f) ? 0.0f : (bv_scaled.x * b_rsq),
        (bv_scaled.y == 0.0f) ? 0.0f : (bv_scaled.y * b_rsq),
        (bv_scaled.z == 0.0f) ? 0.0f : (bv_scaled.z * b_rsq)
    );
    float  bent_len = sqrt(mad(bent_vec.z, bent_vec.z, mad(bent_vec.x, bent_vec.x, bent_vec.y * bent_vec.y)));

#if FG_ENABLE_SSS
    // Deferred Subsurface / Foliage decode (past 2x2 probe reservoir + bent-normal peak VGPR region).
    // gbuf_aux_tex is loaded lazily only in the 3 material sub-branches that read aux4.
    float sss_thickness = 0.0f;
    float3 sss_contrib = float3(0.0f, 0.0f, 0.0f);
    bool sss_use_alt_spec_occ = false;
    bool no_sss = (((stencil_g & 7u) == 4u) || ((stencil_g & 3u) == 1u));
    if (!no_sss)
    {
        float2 sss_uv = saturate((float2(px, py) + 0.5f) * rt_dims.zw);
        uint sss_fx = uint(full_dims.x * sss_uv.x);
        uint sss_fy = uint(full_dims.y * sss_uv.y);

        Texture2D<float4> gbuf_mat_tex = ResourceDescriptorHeap[rage_table_view_slot(t0, 70u, RAGE_NULL_SRV_TEX2D)];
        Texture2D<float4> gbuf_sss_tex = ResourceDescriptorHeap[rage_table_view_slot(t0, 78u, RAGE_NULL_SRV_TEX2D)];
        Texture2D<float4> gbuf_ao_tex  = ResourceDescriptorHeap[rage_table_view_slot(t0, 95u, RAGE_NULL_SRV_TEX2D)];
        Texture2D<float4> gbuf_aux_tex = ResourceDescriptorHeap[rage_table_view_slot(t0, 113u, RAGE_NULL_SRV_TEX2D)];
        ByteAddressBuffer sss_prof_buf = rage_raw_srv(t0, 51u);

        float mat_a = gbuf_mat_tex.Load(int3(sss_fx, sss_fy, 0)).w;
        float sss_a = gbuf_sss_tex.Load(int3(sss_fx, sss_fy, 0)).w;
        float ao_g  = gbuf_ao_tex.Load(int3(sss_fx, sss_fy, 0)).y;

        uint mat_id = uint(mat_a * 255.0f) & 31u;
        uint mat_flags = decode_material_flags(mat_id);
        float sss_weight = 1.0f - ao_g;
        float sss_amount = sss_a;
        float3 sss_radius = float3(0.0f, 0.0f, 0.0f);
        uint sss_profile_idx = 0u;

        if ((mat_flags & 128u) == 0u)
        {
            if ((mat_flags & 9216u) == 0u)
            {
                bool handled_simple = ((mat_flags & 5u) == 5u) || ((mat_flags & 32769u) == 32769u)
                                   || ((mat_flags & 3u) == 3u) || ((mat_flags & 4097u) == 4097u);
                if (!handled_simple)
                {
                    if ((mat_flags & 12u) == 12u)
                    {
                        if ((mat_flags & 32u) != 0u)
                        {
                            float4 aux4 = gbuf_aux_tex.Load(int3(sss_fx, sss_fy, 0));
                            uint key16 = (uint(aux4.w * 255.0f) << 8) + uint(aux4.z * 255.0f);
                            sss_profile_idx = (key16 > 32767u) ? env_cb.Load(1504u) : env_cb.Load(1508u);
                            float3 p_rad = sss_prof_buf.Load<float3>(sss_profile_idx * 48u + 16u);
                            sss_radius = p_rad * 0.001f;
                        }
                        if (sss_a > 0.0f) mat_flags |= 16u;
                    }
                    else if ((mat_flags & 10u) == 10u)
                    {
                        if (sss_a > 0.0f) mat_flags |= 16u;
                    }
                    else if ((mat_flags & 32832u) != 32832u)
                    {
                        if ((mat_flags & 4096u) != 0u)
                        {
                            bool has_sub = ((mat_flags & 131072u) != 0u) && ((mat_flags & 16u) != 0u);
                            uint nibble = (uint(sss_a * 255.0f) >> 4) & 15u;
                            sss_amount = has_sub ? (float(nibble) * (1.0f / 15.0f)) : 0.0f;
                        }
                        else if ((mat_flags & 16u) != 0u)
                        {
                            if (mat_id == 27u)
                            {
                                uint nibble = (uint(sss_a * 255.0f) >> 4) & 15u;
                                sss_amount = float(nibble) * (1.0f / 15.0f);
                            }
                        }
                        else if ((mat_flags & 16896u) == 0u)
                        {
                            if ((mat_flags & 1u) == 0u)
                            {
                                if (mat_flags != 0u && sss_a > 0.0f)
                                {
                                    mat_flags |= 16u;
                                    sss_amount = sss_a;
                                }
                                else
                                {
                                    sss_amount = 0.0f;
                                }
                            }
                            else
                            {
                                sss_amount = 0.0f;
                            }
                        }
                        else
                        {
                            sss_amount = 0.0f;
                        }
                    }
                    else
                    {
                        sss_amount = 0.0f;
                    }
                }
                else
                {
                    sss_amount = 0.0f;
                }
            }
            else
            {
                if ((mat_flags & 8192u) != 0u)
                {
                    float4 aux4 = gbuf_aux_tex.Load(int3(sss_fx, sss_fy, 0));
                    mat_flags |= 16u;
                    sss_profile_idx = uint(aux4.x * 255.0f) & 127u;
                    sss_radius = sss_prof_buf.Load<float3>(sss_profile_idx * 48u + 16u) * 0.001f;
                    sss_weight = 1.0f - sss_a;
                    sss_amount = aux4.w;
                }
                else if ((mat_flags & 1024u) != 0u)
                {
                    float4 aux4 = gbuf_aux_tex.Load(int3(sss_fx, sss_fy, 0));
                    mat_flags |= 1u;
                    sss_profile_idx = env_cb.Load(1500u);
                    float mask_v = (((uint(aux4.y * 255.0f) & 8u) == 0u) ? aux4.z : 0.0f);
                    float scale = (1.0f - mask_v) * 0.001f;
                    sss_radius = sss_prof_buf.Load<float3>(sss_profile_idx * 48u + 16u) * scale;
                    sss_weight = 1.0f - sss_a;
                    sss_amount = 0.0f;
                }
                else
                {
                    sss_amount = 0.0f;
                }
            }
        }

        uint mat_flags_eff = (((mat_flags & 1024u) != 0u) && (sss_weight < 1.0f)) ? (mat_flags & 522239u) : mat_flags;
        no_sss = ((mat_flags_eff & 11264u) != 0u) || ((mat_flags_eff & 262168u) == 0u);
        if (!no_sss)
        {
            sss_use_alt_spec_occ = ((stencil_g & 7u) == 3u);
            sss_thickness = sss_amount;
            float3 sss_trans_raw = float3(0.0f, 0.0f, 0.0f);
            if ((mat_flags & 32u) == 0u)
            {
                if ((mat_flags & 128u) == 0u)
                {
                    if ((mat_flags & 16u) != 0u)
                    {
                        sss_thickness = saturate(sss_weight * sss_amount);
                        float t_rad = 0.2f * sss_thickness;
                        if (t_rad > 0.0f)
                        {
                            float s_cl = saturate(sss_thickness * 2.0f);
                            float e_arg = mad(s_cl * s_cl, 0.0913706869f, -0.0961796716f) * rcp(max(1e-4f, t_rad));
                            float e_v = exp2(e_arg);
                            float tr = (0.25f * e_v) * mad(e_v, e_v, 3.0f);
                            sss_trans_raw = float3(tr, tr, tr);
                        }
                    }
                    else
                    {
                        sss_thickness = 0.0f;
                    }
                }
            }
            else if (any(sss_radius > 0.0f))
            {
                float p_pow = sss_prof_buf.Load<float>(sss_profile_idx * 48u + 36u);
                float p_lo  = sss_prof_buf.Load<float>(sss_profile_idx * 48u + 40u);
                float p_hi  = sss_prof_buf.Load<float>(sss_profile_idx * 48u + 44u);
                float d_eff = lerp(p_lo, p_hi, (p_pow == 0.0f) ? 1.0f : exp2(p_pow * log2(1.0f - sss_thickness)));
                float3 e_v = exp2((-0.48089835f * d_eff) * rcp(max(1e-4f, sss_radius)));
                sss_trans_raw = (0.25f * e_v) * mad(e_v, e_v, 3.0f);
            }

            // Evaluate back-face SSS probe buffer BEFORE SH9 so res.ids/res.weights die inside SH9
            Buffer<uint> sss_probe_buf = ResourceDescriptorHeap[rage_table_view_slot(t1, 4u, RAGE_NULL_SRV_TYPED_BUF)];
            float3 sss_acc = float3(0.0f, 0.0f, 0.0f);
            float  sss_w   = 0.0f;
            [loop]
            for (uint k = 0u; k < 4u; ++k)
            {
                float wk = (k == 0u) ? res.weights.x : ((k == 1u) ? res.weights.y : ((k == 2u) ? res.weights.z : res.weights.w));
                int   ik = (k == 0u) ? res.ids.x     : ((k == 1u) ? res.ids.y     : ((k == 2u) ? res.ids.z     : res.ids.w));
                if (wk > 0.0f)
                {
                    sss_acc += unpack_rgb9e5(sss_probe_buf[uint(ik)]) * wk;
                    sss_w   += wk;
                }
            }
            float3 sss_rad = (sss_w > 0.0f) ? (sss_acc * rcp(sss_w)) : unpack_rgb9e5(sss_probe_buf[uint(chosen_probe)]);
            sss_contrib = sss_rad * (sss_trans_raw * 0.954929531f);
        }
    }
#endif

    float3 sh_dir = surf_normal;
    float  ao_vis = bent_len;
    float  cos_cap = -1.0f;

    if (bent_len < 1.0f)
    {
        float fov_scale = cam_cb.Load<float>(84u);
        float dist_t = saturate((0.05f * fov_scale * full_dims.y) * inv_lin_depth);
        float2 ao_cfg = fg_cb.Load<float2>(220u); // (ao_strength, ao_exp_base)
        float ao_exp_far = is_interior ? fg_cb.Load<float>(228u) : fg_cb.Load<float>(508u);
        float ao_exp = lerp(ao_cfg.y, ao_exp_far, dist_t);
        ao_vis = exp2(ao_exp * log2(bent_len));

        float ao_str = ao_cfg.x;
#if FG_ENABLE_SSS
        if (!no_sss)
        {
            float ao_str_sss = fg_cb.Load<float>(248u);
            ao_str = lerp(ao_cfg.x, ao_str_sss, saturate(sss_thickness * 2.0f));
        }
#endif
        float occ = mad(ao_str, ao_vis - 1.0f, 1.0f);
        if (occ > 0.0f)
        {
            float inv_ao_vis = rcp(ao_vis);
            float3 sh_raw = mad(mad(inv_ao_vis, -bent_vec, surf_normal), occ, bent_vec * inv_ao_vis);
            float sh_rsq = rsqrt(mad(sh_raw.z, sh_raw.z, mad(sh_raw.x, sh_raw.x, sh_raw.y * sh_raw.y)));
            sh_dir = float3(
                (sh_raw.x == 0.0f) ? 0.0f : (sh_raw.x * sh_rsq),
                (sh_raw.y == 0.0f) ? 0.0f : (sh_raw.y * sh_rsq),
                (sh_raw.z == 0.0f) ? 0.0f : (sh_raw.z * sh_rsq)
            );
        }
        cos_cap = saturate(1.0f - occ);
    }

    // -----------------------------------------------------------------------
    // L2 Spherical Harmonics Evaluation (ud[0][33], 56B/probe)
    // -----------------------------------------------------------------------
    float c2 = cos_cap * cos_cap;
    float z0 = 1.0f - c2;
    float z1 = 0.488602519f * (1.0f - c2 * cos_cap);
    float z2 = 3.0f * (1.0f - c2 * c2) - 2.0f * z0;

    float  sh_w0      = 0.886227012f * z0;
    float3 sh_w1      = (2.09439516f * z1) * sh_dir;
    float3 sh_w2_a    = (0.858085513f * z2) * float3(sh_dir.x * sh_dir.z, sh_dir.y * sh_dir.z, sh_dir.x * sh_dir.y);
    float  sh_w2_xxyy = (0.429042757f * z2) * (sh_dir.x * sh_dir.x - sh_dir.y * sh_dir.y);
    float  sh_w2_zz   = z2 * mad(sh_dir.z * sh_dir.z, 0.743123889f, -0.247707963f);

    ByteAddressBuffer sh_buf  = rage_raw_srv(t0, 33u);
    ByteAddressBuffer exp_cb  = rage_raw_srv(t0, 23u);
    float gi_scale_in = exp_cb.Load<float>(0u);

    float3 diff_acc = float3(0.0f, 0.0f, 0.0f);
    float  diff_w   = 0.0f;
    [loop]
    for (uint k = 0u; k < 4u; ++k)
    {
        float wk = (k == 0u) ? res.weights.x : ((k == 1u) ? res.weights.y : ((k == 2u) ? res.weights.z : res.weights.w));
        int   ik = (k == 0u) ? res.ids.x     : ((k == 1u) ? res.ids.y     : ((k == 2u) ? res.ids.z     : res.ids.w));
        if (wk > 0.0f && ik != -1)
        {
            float3 rad = eval_probe_sh9(sh_buf, uint(ik), sh_w0, sh_w1, sh_w2_a, sh_w2_xxyy, sh_w2_zz);
            // Firefly compression above 1.0 (sqrt compress -> weighted blend -> square restore)
            float3 comp = float3(
                rad.x > 1.0f ? sqrt(rad.x) : rad.x,
                rad.y > 1.0f ? sqrt(rad.y) : rad.y,
                rad.z > 1.0f ? sqrt(rad.z) : rad.z
            );
            diff_acc += comp * wk;
            diff_w   += wk;
        }
    }

    float3 diffuse_irrad;
    if (diff_w > 0.0f)
    {
        float3 avg = diff_acc * rcp(diff_w);
        float3 restored = float3(
            avg.x > 1.0f ? avg.x * avg.x : avg.x,
            avg.y > 1.0f ? avg.y * avg.y : avg.y,
            avg.z > 1.0f ? avg.z * avg.z : avg.z
        );
        diffuse_irrad = restored * (0.318309873f * gi_scale_in);
    }
    else
    {
        float3 rad = eval_probe_sh9(sh_buf, uint(chosen_probe), sh_w0, sh_w1, sh_w2_a, sh_w2_xxyy, sh_w2_zz);
        diffuse_irrad = rad * (0.318309873f * gi_scale_in);
    }

#if FG_ENABLE_SSS
    if (!no_sss)
    {
        diffuse_irrad += sss_contrib * gi_scale_in;
    }
#endif

    // -----------------------------------------------------------------------
    // World-Space Heightfield Occlusion & Distant Sky / Ground Bounce Ambient
    // (Deferred past probe-reservoir + SH9 peak register pressure region)
    // -----------------------------------------------------------------------
    float3 world_pos = cam_pos - cam_cb.Load<float3>(192u);

    // Heightfield / roof occlusion tint (ud[0][52], ud[0][107], ud[0][28]@1944..1988, ud[0][31]@1744..1776)
    float2 hf_bias  = env_cb.Load<float2>(1772u);
    float  hf_zmin  = env_cb.Load<float>(1744u);
    float3 hf_scale = env_cb.Load<float3>(1756u); // (zmax, scale_x, scale_y)
    float2 hf_uv = float2(mad(hf_scale.y, world_pos.x, hf_bias.x), mad(hf_scale.z, world_pos.y, hf_bias.y));

    Texture2D<float4> hf_tex0 = ResourceDescriptorHeap[rage_table_view_slot(t0, 52u, RAGE_NULL_SRV_TEX2D)];
    Texture2D<float4> hf_tex1 = ResourceDescriptorHeap[rage_table_view_slot(t0, 107u, RAGE_NULL_SRV_TEX2D)];
    float hf_s0 = hf_tex0.SampleLevel(g_linear_clamp, hf_uv, 0.0f).x;
    float hf_s1 = hf_tex1.SampleLevel(g_linear_clamp, hf_uv, 0.0f).x;

    float4 gi_1944 = gi_cb.Load<float4>(1944u);
    float3 gi_1960 = gi_cb.Load<float3>(1960u);
    float3 gi_1972 = gi_cb.Load<float3>(1972u);
    float  gi_1988 = gi_cb.Load<float>(1988u);

    float dist_fade = max(0.0f, (1.0f - interior_f) - saturate(mad(lin_depth, gi_1944.x, gi_1944.y)));
    float3 roof_tint = lerp(gi_1960, gi_1972, dist_fade);
    float hf_dz = (world_pos.z - hf_zmin) - (hf_scale.x - hf_zmin) * hf_s0 - gi_1988;
    float inv_z_span = WaveReadLaneFirst(rcp(gi_1944.z));
    if (!isfinite(inv_z_span)) inv_z_span = abs(inv_z_span);
    float hf_t = saturate(mad(-gi_1944.z, hf_s1, hf_dz) * inv_z_span);
    float hf_a = saturate(hf_s1 * gi_1944.w);
    float3 hf_color_mult = lerp(float3(1.0f, 1.0f, 1.0f), lerp(roof_tint, float3(1.0f, 1.0f, 1.0f), hf_t), hf_a);

    // Distant Sky / Ground Bounce Ambient (ud[0][28]@1860,1868,2016 + ud[0][92])
    float4 dist_amb_cfg = fg_cb.Load<float4>(416u);
    float  dist_amb_lerp = fg_cb.Load<float>(472u);
    float  far_w = lerp(saturate(mad(lin_depth, dist_amb_cfg.x, dist_amb_cfg.y)),
                        saturate(mad(lin_depth, dist_amb_cfg.z, dist_amb_cfg.w)),
                        dist_amb_lerp);

    float3 interior_amb = gi_cb.Load<float3>(2016u);
    diffuse_irrad += interior_amb * (far_w * interior_f);

    float bounce_str = gi_cb.Load<float>(1860u);
    if (bounce_str > 0.0f)
    {
        float2 z_ramp = fg_cb.Load<float2>(432u);
        float  z_pow  = gi_cb.Load<float>(1868u);
        float  map_lod_max = world_cb.Load<float>(2220u);
        float4 map_uv_xform = world_cb.Load<float4>(2224u); // (off_x, off_y, scale_x, scale_y)
        float3 bounce_tint = env_cb.Load<float3>(1276u);

        float z_att = exp2(z_pow * log2(saturate(mad(world_pos.z, z_ramp.x, z_ramp.y))));
        float map_lod = map_lod_max * saturate(1.0f - z_att);
        float2 map_uv = float2(mad(map_uv_xform.z, world_pos.x, map_uv_xform.x),
                               mad(map_uv_xform.w, world_pos.y, map_uv_xform.y));

        Texture2D<float4> world_bounce_tex = ResourceDescriptorHeap[rage_table_view_slot(t0, 92u, RAGE_NULL_SRV_TEX2D)];
        float3 map_col = world_bounce_tex.SampleLevel(g_linear_border, map_uv, map_lod).rgb;

        float4 fade_ring = world_cb.Load<float4>(2256u);
        float3 amb_base  = world_cb.Load<float3>(2884u);

        float nz_term = 0.1f - surf_normal.z;
        float up_fade = mad(saturate(1.0f - nz_term), z_att, saturate(nz_term));
        float3 bounce_col = mad(map_col, bounce_str * (far_w * ao_vis), amb_base) * bounce_tint * up_fade;

        float ring_w = 1.0f;
        if (fade_ring.z != -1.0f)
        {
            float d2 = length(world_pos.xy - fade_ring.xy);
            float rt = saturate(mad(fade_ring.z, d2, -fade_ring.w) * rcp(1.0f - fade_ring.w));
            ring_w = mad(rt * rt, mad(-2.0f, rt, 3.0f), 1e-4f);
        }
        diffuse_irrad += bounce_col * ring_w;
    }

    // Apply heightfield tint + final exposure scale (ud[0][23]@4) and write diffuse UAV (ud[1][14] or ud[1][15])
    float out_scale = exp_cb.Load<float>(4u);
    float3 final_diff = diffuse_irrad * hf_color_mult * out_scale;
    if (pack_fmt != 0u)
    {
        RWTexture2D<uint> out_packed = ResourceDescriptorHeap[rage_table_view_slot(t1, 15u, RAGE_NULL_UAV_TEX2D)];
        out_packed[uint2(px, py)] = pack_rgb9e5(final_diff);
    }
    else
    {
        RWTexture2D<float4> out_diff = ResourceDescriptorHeap[rage_table_view_slot(t1, 14u, RAGE_NULL_UAV_TEX2D)];
        out_diff[uint2(px, py)] = float4(final_diff, 0.0f);
    }

    // -----------------------------------------------------------------------
    // Write Packed AO / Confidence / Probe-Miss Byte UAV (ud[1][11])
    // -----------------------------------------------------------------------
    Buffer<uint2> probe_meta_buf = ResourceDescriptorHeap[rage_table_view_slot(t0, 46u, RAGE_NULL_SRV_TYPED_BUF)];
    uint probe_conf_u8 = probe_meta_buf[uint(chosen_probe)].y;
    float conf_exp = fg_cb.Load<float>(128u);
    float conf_base = mad(-1.0f / 255.0f, float(probe_conf_u8), 1.0f);
    float conf_val = (conf_exp == 0.0f) ? 1.0f : exp2(conf_exp * log2(conf_base));
    float3 bent_sh = float3(
        (sh_dir.x == 0.0f) ? 0.0f : (sh_dir.x * bent_len),
        (sh_dir.y == 0.0f) ? 0.0f : (sh_dir.y * bent_len),
        (sh_dir.z == 0.0f) ? 0.0f : (sh_dir.z * bent_len)
    );
    float bent_ao_n = saturate(mad(bent_sh.z, surf_normal.z, mad(bent_sh.x, surf_normal.x, bent_sh.y * surf_normal.y)) * asfloat(0x3F969696u));
    uint miss_flag = (res.w_sum == 0.0f) ? 128u : 0u;
    uint packed_ao = miss_flag | (uint(bent_ao_n * 7.0f) << 4) | uint(conf_val * 15.0f);

    RWTexture2D<uint> out_ao = ResourceDescriptorHeap[rage_table_view_slot(t1, 11u, RAGE_NULL_UAV_TEX2D)];
    out_ao[uint2(px, py)] = packed_ao;

    // Read spec/clearcoat flags from ud[1][8]
    Texture2D<uint4> spec_flags_tex = ResourceDescriptorHeap[rage_table_view_slot(t1, 8u, RAGE_NULL_SRV_TEX2D)];
    uint sf_g = spec_flags_tex.Load(int3(px, py, 0)).y;
    bool has_spec      = ((sf_g & 4u) != 0u);
    bool has_clearcoat = (((sf_g >> 3) & 1u) != 0u);

    Texture2D<float4> probe_atlas = ResourceDescriptorHeap[rage_table_view_slot(t0, 79u, RAGE_NULL_SRV_TEX2D)];
    RWTexture2D<float4> out_spec  = ResourceDescriptorHeap[rage_table_view_slot(t1, 12u, RAGE_NULL_UAV_TEX2D)];

    if (!has_spec)
    {
        out_spec[uint2(px, py)] = float4(0.0f, 0.0f, 0.0f, 0.0f);
    }
    else
    {
        // Primary specular probe radiance (ud[1][12]) using clearcoat/detail normal texture ud[1][10]
        Texture2D<float4> spec_norm_tex = ResourceDescriptorHeap[rage_table_view_slot(t1, 10u, RAGE_NULL_SRV_TEX2D)];
        float4 sn4 = spec_norm_tex.Load(int3(px, py, 0));
        float3 spec_n = decode_oct_12bit(sn4.rgb);
        float spec_rough = max(0.001f, sn4.a * sn4.a);

        uint probe_n_packed = probe_buf.Load(uint(chosen_probe) * 12u + 8u);
        float3 probe_n = decode_probe_normal8(probe_n_packed);
        float3 refl_w = reflect_exact(view_dir, spec_n);
        float3 refl_local = world_to_probe_local(refl_w, probe_n);
        float2 oct_uv = encode_equal_area_oct(refl_local);

        float rough_lod_scale = fg_cb.Load<float>(260u);
        float mip_f = log2(mad(8.0f, max(0.0f, mad(rough_lod_scale, spec_rough, -0.125f)), 1.0f));
        float2 inv_atlas_size = gi_cb.Load<float2>(1812u);
        float3 spec_col = sample_probe_atlas_trilinear(probe_atlas, uint(chosen_probe), oct_uv, mip_f, inv_atlas_size);

        // Specular occlusion attenuation (tanh(min(10, 0.02 * depth))^2)
        float x_tanh = min(10.0f, 0.02f * lin_depth);
        float ep = exp2(1.44269502f * x_tanh);
        float em = exp2(-1.44269502f * x_tanh);
        float th = saturate((ep - em) * rcp(ep + em));
        float th2 = th * th;

#if FG_ENABLE_SSS
        float2 occ_cfg = sss_use_alt_spec_occ ? fg_cb.Load<float2>(240u) : fg_cb.Load<float2>(232u);
#else
        float2 occ_cfg = fg_cb.Load<float2>(232u);
#endif
        float occ_pow = max(occ_cfg.x, occ_cfg.y * th2);
        float spec_occ = (occ_pow == 0.0f) ? 1.0f : exp2(occ_pow * log2(saturate(bent_ao_n)));
        out_spec[uint2(px, py)] = float4(spec_col * spec_occ, 0.0f);
    }

    if (has_clearcoat)
    {
        // Secondary clearcoat specular probe radiance (ud[1][13]) using primary surf_normal & roughness
        uint probe_n_packed = probe_buf.Load(uint(chosen_probe) * 12u + 8u);
        float3 probe_n = decode_probe_normal8(probe_n_packed);
        float3 refl_w = reflect_exact(view_dir, surf_normal);
        float3 refl_local = world_to_probe_local(refl_w, probe_n);
        float2 oct_uv = encode_equal_area_oct(refl_local);

        float rough_lod_scale = fg_cb.Load<float>(260u);
        float mip_f = log2(mad(8.0f, max(0.0f, mad(rough_lod_scale, roughness, -0.125f)), 1.0f));
        float2 inv_atlas_size = gi_cb.Load<float2>(1812u);
        float3 cc_col = sample_probe_atlas_trilinear(probe_atlas, uint(chosen_probe), oct_uv, mip_f, inv_atlas_size);

        RWTexture2D<float4> out_cc = ResourceDescriptorHeap[rage_table_view_slot(t1, 13u, RAGE_NULL_UAV_TEX2D)];
        out_cc[uint2(px, py)] = float4(cc_col, 0.0f);
    }

    // -----------------------------------------------------------------------
    // Half-Res Probe Depth / History UAV (ud[1][16], even pixels only)
    // -----------------------------------------------------------------------
    if (((px | py) & 1u) == 0u)
    {
        uint2 p_xy_d = probe_buf.Load2(uint(chosen_probe) * 12u);
        float p_depth = asfloat(p_xy_d.y);
        float2 p_ndc = float2(
            mad(WaveReadLaneFirst(full_dims.z * 2.0f), float(p_xy_d.x & 8191u) + 0.5f, -1.0f),
            mad(-(full_dims.w * 2.0f),                 float((p_xy_d.x >> 13) & 8191u) + 0.5f, 1.0f)
        );
        float p_ray_z = mad(cam_col0.z, p_ndc.x, mad(cam_col1.z, p_ndc.y, cam_col2.z));
        float dz = mad(-p_ray_z, p_depth, cam_pos.z);

        Buffer<uint> hist_buf = ResourceDescriptorHeap[rage_table_view_slot(t1, 0u, RAGE_NULL_SRV_TYPED_BUF)];
        uint h_in = hist_buf[uint(chosen_probe)];
        float z_range = world_cb.Load<float>(2764u);
        float h0 = saturate(float(h_in & 63u) * (1.0f / 63.0f));
        float h1 = saturate(float((h_in >> 6) & 31u) * (1.0f / 31.0f));
        float h2 = saturate(float((h_in >> 11) & 31u) * (1.0f / 31.0f));
        float h0_new = saturate(mad(z_range, h0, dz) * rcp(z_range));

        uint h_out = uint(h0_new * 63.0f) | (uint(h1 * 31.0f) << 6) | (uint(h2 * 31.0f) << 11);
        RWTexture2D<uint> out_half = ResourceDescriptorHeap[rage_table_view_slot(t1, 16u, RAGE_NULL_UAV_TEX2D)];
        out_half[uint2((px + 1u) >> 1, (py + 1u) >> 1)] = h_out;
    }
}
