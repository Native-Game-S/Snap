// Clean-room HLSL implementation of deferred_tiled:CS_DepthProcessingHBO
// Key: 6e87de15f83d... (deferred_tiled:CS_DepthProcessingHBO_59d77dff_Wrapped)
//
// Algorithm (8x8 threads = 16x16 full-res pixel tile, 2x2 pixels per thread):
//   1. Gather 2x2 full-res reverse-Z depth, GBuffer flags, material ID, and HBO/wetness height.
//   2. Linearize depths and apply conditional HBO (height-based offset) depth adjustment;
//      write half-res max linear depth (t1[9]).
//   3. Reconstruct camera ray & checkerboard world sample, locate active volumetric cascade,
//      and mark front-facing 2x2x2 voxel cells in t0[169] (RWTypedBuffer).
//   4. Write full-res signed/adjusted depths (t1[10]), half-res min raw depth (t1[3]),
//      and 2x2-reduced quarter-res min raw depth (t1[5]).
//   5. Reduce 8x8 tile min/max linear depth (t1[2]), non-sky max depth (t1[7]),
//      min/max F16-depth pixel coords (t1[8]), and tile material flags (t1[4]).
//      In w64 ([WaveSize(64)]), uses single-instruction WaveActive* intrinsics (0 s_barrier);
//      in w32 (wave-agnostic), uses compact groupshared tree reductions (WARP Wave4 safe,
//      eliminating Wave32 +77.9% DXIL / 33->90 wave-op bloat).
//   6. Evaluate per-pixel wetness/puddle/material flags and InterlockedOr into coarse tile map (t1[6]).

#include "rage_abi.hlsli"
#include "rage_wave.hlsli"

SamplerState g_samp0 : register(s0, space0);
SamplerState g_samp1 : register(s1, space0);

groupshared uint gs_raw_min[8][8]; // Quarter-res 2x2 unsigned min of raw depth bits (zero LDS atomics)

#if !(defined(RAGE_HOST_WAVE) && (RAGE_HOST_WAVE == 64))
// Up to 16 waves per 64-thread group (WARP Wave4 = 16, Intel Wave16 = 4, NVIDIA Wave32 = 2, AMD Wave64 = 1)
groupshared float gs_w_min_z[16];
groupshared float gs_w_max_z[16];
groupshared float gs_w_ns_max[16];
groupshared uint  gs_w_or[16];
groupshared uint  gs_w_and[16];
groupshared uint  gs_w_any_ns[16];
groupshared uint  gs_w_f16_min[16];
groupshared uint  gs_w_f16_max[16];
#endif

static inline Texture2D<float4> rage_tex2d_f4(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_SRV_TEX2D)];
}

static inline RWTexture2D<float4> rage_rwtex2d_f4(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_UAV_TEX2D)];
}

static inline RWTexture2D<uint> rage_rwtex2d_u1(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_UAV_TEX2D)];
}

static inline RWBuffer<float4> rage_rwtbuf_f4(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_UAV_TYPED_BUF)];
}

static inline bool is_hbo_eligible(float raw_d, uint flags, uint mat)
{
    if (raw_d == 0.0f)
        return false;
    uint f2 = flags & 3u;
    uint f3 = flags & 7u;
    if (f2 == 0u || f3 == 2u)
        return true;
    return (f2 == 1u) && (mat != 21u) && (mat != 22u) && (mat != 29u);
}

static inline void apply_hbo_tap(
    float raw_d,
    float lin_z,
    float hbo_r,
    uint flags,
    uint mat,
    float hbo_scale,
    out float out_lin_z,
    out float out_delta,
    out bool out_applied)
{
    if (is_hbo_eligible(raw_d, flags, mat))
    {
        float h = mad(hbo_r, 2.0f, -1.0f);
        float s = (2.879520893096924f * abs(h)) * h;
        out_delta = hbo_scale * s;
        out_lin_z = mad(-s, hbo_scale, lin_z);
        out_applied = true;
    }
    else
    {
        out_lin_z = lin_z;
        out_delta = 0.0f;
        out_applied = false;
    }
}

static inline uint classify_or_mask(uint flags)
{
    uint m = ((flags & 3u) == 1u) ? 1u : 0u;
    if ((flags & 7u) == 7u) m |= 2u;
    m |= (flags >> 1) & 4u;
    if ((flags & 7u) == 3u) m |= 8u;
    return m;
}

static inline uint classify_and_mask(uint flags, uint or_m)
{
    return ((flags & 7u) == 7u) ? 45u : or_m;
}

static inline float store_signed_depth_tap(
    RWTexture2D<float4> out_full_uav,
    uint2 coord,
    float raw_d,
    float denom_z,
    float hbo_delta,
    bool hbo_applied,
    uint flags,
    uint mat,
    float proj_a,
    float proj_b_p1)
{
    bool neg = (mat == 6u) || (((flags & 7u) == 3u) && (mat == 5u));
    float sign_f = neg ? -1.0f : 1.0f;
    float eff_raw_d;
    if (!hbo_applied)
    {
        float sd = raw_d * sign_f;
        out_full_uav[coord] = sd.xxxx;
        eff_raw_d = raw_d;
    }
    else
    {
        eff_raw_d = mad(rcp(mad(hbo_delta, -denom_z, proj_a)), -(proj_a * denom_z), proj_b_p1);
        float sd = eff_raw_d * sign_f;
        out_full_uav[coord] = sd.xxxx;
    }
    return eff_raw_d;
}

static inline uint eval_wet_tap_flags(
    float raw_d,
    float wet_raw,
    uint flags,
    uint mat,
    float puddle_w,
    float inv_w)
{
    float wet_b = 0.0f;
    float neg_wet = 0.0f;
    bool delta_flag = false;

    if (raw_d > 0.0f)
    {
        float w_pos = saturate(wet_raw);
        float wet_a = saturate(inv_w * (w_pos + (-0.019999999552965164f)));

        bool apply_puddle = ((flags & 8u) == 0u) && (((flags & 64u) == 0u) || ((flags & 71u) == 67u));
        float eff_wet = wet_raw;
        if (apply_puddle)
        {
            float dry_m = saturate(mad(10.0f, -w_pos, 1.0f));
            eff_wet = clamp(mad(-dry_m, max(saturate(-wet_raw), puddle_w), w_pos), -1.0f, 1.0f);
            wet_b = saturate(inv_w * (saturate(eff_wet) + (-0.019999999552965164f)));
        }
        else
        {
            wet_b = wet_a;
        }

        delta_flag = abs(wet_a - wet_b) > 0.0010000000474974513f;
        neg_wet = saturate(1.0204081535339355f * (saturate(-eff_wet) + (-0.019999999552965164f)));
    }

    uint out_f = 0u;
    if (((flags & 3u) == 1u) && (mat == 21u || mat == 22u || mat == 29u))
    {
        out_f |= 16u;
        wet_b = 0.0f;
        neg_wet = 0.0f;
    }
    if (mat != 0u)
        out_f |= 32u;
    if (wet_b > 0.019999999552965164f)
        out_f |= 1u;
    if (delta_flag || neg_wet > 0.019999999552965164f)
        out_f |= 4u;
    return out_f;
}

RAGE_CS_WAVESIZE_64_ONLY
[numthreads(8, 8, 1)]
void CS_DepthProcessingHBO(
    uint3 gid : SV_GroupID,
    uint3 tid : SV_GroupThreadID,
    uint  flat_tid : SV_GroupIndex)
{
    const uint t0 = g_rage_table_base_bytes.x;
    const uint t1 = g_rage_table_base_bytes.y;

    const uint2 half_px = (gid.xy << 3) + tid.xy;
    const uint2 full_base = half_px << 1;

    RageCBV cb_depth = rage_cbv(t1, 12u);
    float4 depth_p = cb_depth.Load<float4>(0u);
    float2 inv_res = depth_p.xy;
    float  proj_a = depth_p.z;
    float  proj_b_p1 = depth_p.w + 1.0f;

    float2 uv = float2(full_base | 1u) * inv_res;

    // Stage 1: Gather 2x2 depth, GBuffer flags, material IDs, HBO height
    Texture2D<float4> depth_tex      = rage_tex2d_f4(t0, 110u);
    Texture2D<float4> gbuf_flags_tex = rage_tex2d_f4(t0, 54u);
    Texture2D<float4> gbuf_mat_tex   = rage_tex2d_f4(t0, 73u);
    Texture2D<float4> hbo_wet_tex    = rage_tex2d_f4(t0, 125u);

    float4 raw_d = depth_tex.GatherRed(g_samp0, uv);
    uint4  gflg  = asuint(gbuf_flags_tex.GatherGreen(g_samp0, uv));
    float4 gmatf = gbuf_mat_tex.GatherAlpha(g_samp0, uv);
    float4 hbo_r = hbo_wet_tex.GatherRed(g_samp0, uv);

    uint4 mat = uint4(255.0f * gmatf) & 31u;

    float4 denom_z = proj_b_p1 - raw_d;
    float4 lin_z = (proj_a == 0.0f) ? float4(0.0f, 0.0f, 0.0f, 0.0f) : (proj_a * rcp(denom_z));

    // Stage 2: Conditional HBO depth offset for all 4 pixels in 2x2 quad
    ByteAddressBuffer cb_hbo = rage_raw_srv(t0, 24u);
    float hbo_scale = cb_hbo.Load<float>(308u);
    float adj_z0, adj_z1, adj_z2, adj_z3;
    float dlt0, dlt1, dlt2, dlt3;
    bool  app0, app1, app2, app3;

    apply_hbo_tap(raw_d.x, lin_z.x, hbo_r.x, gflg.x, mat.x, hbo_scale, adj_z0, dlt0, app0);
    apply_hbo_tap(raw_d.y, lin_z.y, hbo_r.y, gflg.y, mat.y, hbo_scale, adj_z1, dlt1, app1);
    apply_hbo_tap(raw_d.z, lin_z.z, hbo_r.z, gflg.z, mat.z, hbo_scale, adj_z2, dlt2, app2);
    apply_hbo_tap(raw_d.w, lin_z.w, hbo_r.w, gflg.w, mat.w, hbo_scale, adj_z3, dlt3, app3);

    float min_lin_z = min(adj_z0, min(min(adj_z1, adj_z2), adj_z3));
    float max_lin_z = max(adj_z0, max(max(adj_z1, adj_z2), adj_z3));
    rage_rwtex2d_f4(t1, 9u)[half_px] = max_lin_z.xxxx;

    // Stage 3: View ray reconstruction + volumetric cascade occupancy marking
    ByteAddressBuffer cb_cam   = rage_raw_srv(t1, 0u);
    ByteAddressBuffer cb_scene = rage_raw_srv(t0, 22u);

    float3 r0 = cb_cam.Load<float3>(16u);
    float3 r1 = cb_cam.Load<float3>(28u);
    float3 r2 = cb_cam.Load<float3>(40u);
    float ndc_x = mad(uv.x,  2.0f, -1.0f);
    float ndc_y = mad(uv.y, -2.0f,  1.0f);

    float3 ray = float3(
        mad(r0.x, ndc_x, mad(ndc_y, r0.y, r0.z)),
        mad(r1.x, ndc_x, mad(ndc_y, r1.y, r1.z)),
        mad(r2.x, ndc_x, mad(ndc_y, r2.y, r2.z)));

    float pick_z = (((half_px.x ^ half_px.y) & 1u) == 0u) ? max_lin_z : min_lin_z;
    float3 pos = ray * pick_z;
    float inv_rlen = rsqrt(mad(ray.z, ray.z, mad(ray.x, ray.x, ray.y * ray.y)));
    float3 ray_dir = float3(
        (ray.x == 0.0f) ? 0.0f : (ray.x * inv_rlen),
        (ray.y == 0.0f) ? 0.0f : (ray.y * inv_rlen),
        (ray.z == 0.0f) ? 0.0f : (ray.z * inv_rlen));

    uint cascade = 0u;
    float4 sb = cb_scene.Load<float4>(1200u);
    float  sz = cb_scene.Load<float>(1292u);
    float3 gpos = float3(mad(sb.w, pos.x, sb.x), mad(sb.w, pos.y, sb.y), mad(sz, pos.z, sb.z));

    bool out_of_box = (abs(gpos.x) > 1.0f) || (abs(gpos.y) > 1.0f) || (abs(gpos.z) > 1.0f);
    while (out_of_box)
    {
        uint num_casc = cb_scene.Load<uint>(1836u);
        if (cascade + 1u >= num_casc)
            break;
        ++cascade;
        sb = cb_scene.Load<float4>(1200u + (cascade << 4));
        sz = cb_scene.Load<float>(1292u + (cascade << 4));
        gpos = float3(mad(sb.w, pos.x, sb.x), mad(sb.w, pos.y, sb.y), mad(sz, pos.z, sb.z));
        out_of_box = (abs(gpos.x) > 1.0f) || (abs(gpos.y) > 1.0f) || (abs(gpos.z) > 1.0f);
    }

    if (!out_of_box)
    {
        uint2 gdims = cb_scene.Load<uint2>(1032u);
        uint gxy = gdims.x;
        uint gz  = gdims.y;
        float3 uvw = mad(gpos, 0.5f, 0.5f);
        float fx_g = mad(float(gxy), uvw.x, -0.5f);
        float fy_g = mad(float(gxy), uvw.y, -0.5f);
        float fz_g = mad(float(gz),  uvw.z, -0.5f);
        int bx = int(fx_g);
        int by = int(fy_g);
        int bz = int(fz_g);

        uint casc_base = cascade * gxy * gxy * gz;
        RWBuffer<float4> voxel_uav = rage_rwtbuf_f4(t0, 169u);
        const float kMarkVal = asfloat(2u);

        [unroll]
        for (int dx = 0; dx < 2; ++dx)
        {
            int cx = bx + dx;
            if (uint(cx) >= gxy)
                continue;
            float ox = float(cx) - fx_g;
            [unroll]
            for (int dy = 0; dy < 2; ++dy)
            {
                int cy = by + dy;
                if (uint(cy) >= gxy)
                    continue;
                float oy = float(cy) - fy_g;
                [unroll]
                for (int dz = 0; dz < 2; ++dz)
                {
                    int cz = bz + dz;
                    if (uint(cz) >= gz)
                        continue;
                    float oz = float(cz) - fz_g;
                    float inv_d = rsqrt(mad(oz, oz, mad(ox, ox, oy * oy)));
                    float nx = (ox == 0.0f) ? 0.0f : (ox * inv_d);
                    float ny = (oy == 0.0f) ? 0.0f : (oy * inv_d);
                    float nz = (oz == 0.0f) ? 0.0f : (oz * inv_d);
                    float ndot = mad(nz, -ray_dir.z, mad(-ray_dir.x, nx, ((-ray_dir.y == 0.0f) ? 0.0f : (-ray_dir.y * ny))));
                    if (saturate(ndot) > 0.0f)
                    {
                        uint vidx = casc_base + uint(cz) + gz * (uint(cy) + gxy * uint(cx));
                        voxel_uav[vidx] = kMarkVal.xxxx;
                    }
                }
            }
        }
    }

    // Stage 4: Classify 2x2 material masks + store full-res signed depth + half/quarter min raw depth
    uint m0 = classify_or_mask(gflg.x);
    uint m1 = classify_or_mask(gflg.y);
    uint m2 = classify_or_mask(gflg.z);
    uint m3 = classify_or_mask(gflg.w);
    uint local_or  = (m0 | m1) | (m2 | m3);
    uint local_and = (classify_and_mask(gflg.x, m0) & classify_and_mask(gflg.y, m1))
                   & (classify_and_mask(gflg.z, m2) & classify_and_mask(gflg.w, m3));

    RWTexture2D<float4> out_full_uav = rage_rwtex2d_f4(t1, 10u);
    float er0 = store_signed_depth_tap(out_full_uav, uint2(full_base.x,      full_base.y | 1u), raw_d.x, denom_z.x, dlt0, app0, gflg.x, mat.x, proj_a, proj_b_p1);
    float er1 = store_signed_depth_tap(out_full_uav, uint2(full_base.x | 1u, full_base.y | 1u), raw_d.y, denom_z.y, dlt1, app1, gflg.y, mat.y, proj_a, proj_b_p1);
    float er2 = store_signed_depth_tap(out_full_uav, uint2(full_base.x | 1u, full_base.y     ), raw_d.z, denom_z.z, dlt2, app2, gflg.z, mat.z, proj_a, proj_b_p1);
    float er3 = store_signed_depth_tap(out_full_uav, uint2(full_base.x,      full_base.y     ), raw_d.w, denom_z.w, dlt3, app3, gflg.w, mat.w, proj_a, proj_b_p1);

    float min_eff_raw = min(min(min(min(1.0e7f, er0), er1), er2), er3);
    rage_rwtex2d_f4(t1, 3u)[half_px] = min_eff_raw.xxxx;

    // Quarter-res 2x2 min raw depth via LDS (exact unsigned-bit min matching atomicrmw umin, 0 atomics)
    gs_raw_min[tid.y][tid.x] = asuint(min_eff_raw);
    GroupMemoryBarrierWithGroupSync();
    if (((tid.x | tid.y) & 1u) == 0u)
    {
        uint q0 = min(gs_raw_min[tid.y][tid.x],      gs_raw_min[tid.y][tid.x + 1u]);
        uint q1 = min(gs_raw_min[tid.y + 1u][tid.x], gs_raw_min[tid.y + 1u][tid.x + 1u]);
        float qmin = asfloat(min(min(q0, q1), 0x7F7FFFFFu));
        rage_rwtex2d_f4(t1, 5u)[half_px >> 1] = qmin.xxxx;
    }

    // Stage 5: 8x8 tile reductions (depths, non-sky max, F16 depth-coord extrema, tile flags)
    float ns0 = (raw_d.x == 0.0f) ? 0.0f : adj_z0;
    float ns1 = (raw_d.y == 0.0f) ? 0.0f : adj_z1;
    float ns2 = (raw_d.z == 0.0f) ? 0.0f : adj_z2;
    float ns3 = (raw_d.w == 0.0f) ? 0.0f : adj_z3;
    float local_ns_max = max(ns0, max(max(ns1, ns2), ns3));
    bool  local_any_ns = (raw_d.x != 0.0f) || (raw_d.y != 0.0f) || (raw_d.z != 0.0f) || (raw_d.w != 0.0f);

    uint base_xy = ((full_base.x & 14u) << 8) | (full_base.y & 14u);
    uint pk3 = (f32tof16(adj_z3) << 16) | base_xy;
    uint pk2 = (f32tof16(adj_z2) << 16) | base_xy | 256u;
    uint pk1 = (f32tof16(adj_z1) << 16) | base_xy | 257u;
    uint pk0 = (f32tof16(adj_z0) << 16) | base_xy | 1u;

    uint local_f16_min = min(
        min((raw_d.x != 0.0f) ? pk0 : 0xFFFFFFFFu, (raw_d.y != 0.0f) ? pk1 : 0xFFFFFFFFu),
        min((raw_d.z != 0.0f) ? pk2 : 0xFFFFFFFFu, (raw_d.w != 0.0f) ? pk3 : 0xFFFFFFFFu));
    uint local_f16_max = max(
        max((raw_d.x != 0.0f) ? pk0 : 0u, (raw_d.y != 0.0f) ? pk1 : 0u),
        max((raw_d.z != 0.0f) ? pk2 : 0u, (raw_d.w != 0.0f) ? pk3 : 0u));

    uint  tile_or, tile_and, tile_f16_min, tile_f16_max;
    float tile_min_z, tile_max_z, tile_ns_max;
    bool  tile_any_ns;

#if defined(RAGE_HOST_WAVE) && (RAGE_HOST_WAVE == 64)
    tile_or      = WaveActiveBitOr(local_or);
    tile_and     = WaveActiveBitAnd(local_and);
    tile_min_z   = WaveActiveMin(min_lin_z);
    tile_max_z   = WaveActiveMax(max_lin_z);
    tile_ns_max  = WaveActiveMax(local_ns_max);
    tile_any_ns  = WaveActiveAnyTrue(local_any_ns);
    tile_f16_min = WaveActiveMin(local_f16_min);
    tile_f16_max = WaveActiveMax(local_f16_max);
#else
    // Wave-size-agnostic hardware warp reduction + single-barrier LDS combine (1 barrier vs 14, WARP Wave4 safe)
    uint  w_or      = WaveActiveBitOr(local_or);
    uint  w_and     = WaveActiveBitAnd(local_and);
    float w_min_z   = WaveActiveMin(min_lin_z);
    float w_max_z   = WaveActiveMax(max_lin_z);
    float w_ns_max  = WaveActiveMax(local_ns_max);
    uint  w_any_ns  = WaveActiveAnyTrue(local_any_ns) ? 1u : 0u;
    uint  w_f16_min = WaveActiveMin(local_f16_min);
    uint  w_f16_max = WaveActiveMax(local_f16_max);

    const uint w_cnt = WaveGetLaneCount();
    const uint w_id  = flat_tid / w_cnt;
    const uint n_wav = 64u / w_cnt;
    if (WaveIsFirstLane())
    {
        gs_w_min_z[w_id]   = w_min_z;
        gs_w_max_z[w_id]   = w_max_z;
        gs_w_ns_max[w_id]  = w_ns_max;
        gs_w_or[w_id]      = w_or;
        gs_w_and[w_id]     = w_and;
        gs_w_any_ns[w_id]  = w_any_ns;
        gs_w_f16_min[w_id] = w_f16_min;
        gs_w_f16_max[w_id] = w_f16_max;
    }
    GroupMemoryBarrierWithGroupSync();

    tile_min_z   = gs_w_min_z[0];
    tile_max_z   = gs_w_max_z[0];
    tile_ns_max  = gs_w_ns_max[0];
    tile_or      = gs_w_or[0];
    tile_and     = gs_w_and[0];
    uint any_u   = gs_w_any_ns[0];
    tile_f16_min = gs_w_f16_min[0];
    tile_f16_max = gs_w_f16_max[0];
    if (flat_tid == 0u)
    {
        for (uint wi = 1u; wi < n_wav; ++wi)
        {
            tile_min_z   = min(tile_min_z, gs_w_min_z[wi]);
            tile_max_z   = max(tile_max_z, gs_w_max_z[wi]);
            tile_ns_max  = max(tile_ns_max, gs_w_ns_max[wi]);
            tile_or     |= gs_w_or[wi];
            tile_and    &= gs_w_and[wi];
            any_u       |= gs_w_any_ns[wi];
            tile_f16_min = min(tile_f16_min, gs_w_f16_min[wi]);
            tile_f16_max = max(tile_f16_max, gs_w_f16_max[wi]);
        }
    }
    tile_any_ns = (any_u != 0u);
#endif

    if (flat_tid == 0u)
    {
        uint tile_flags = (((tile_and & 32u) != 0u) ? 2u : (tile_and & 15u)) | (tile_or << 4);
        float out_ns = tile_any_ns ? tile_ns_max : cb_cam.Load<float>(56u);
        uint packed_bounds = (tile_f16_min << 16) | (tile_f16_max & 0xFFFFu);

        rage_rwtex2d_f4(t1, 2u)[gid.xy] = float4(tile_min_z, tile_max_z, 0.0f, 0.0f);
        rage_rwtex2d_f4(t1, 7u)[gid.xy] = out_ns.xxxx;
        rage_rwtex2d_f4(t1, 8u)[gid.xy] = asfloat(packed_bounds).xxxx;
        rage_rwtex2d_f4(t1, 4u)[gid.xy] = asfloat(tile_flags).xxxx;
    }

    // Stage 6: Wetness / puddle / material coarse tile flags -> InterlockedOr into t1[6]
    uint local_wet = 0u;
    if ((raw_d.x > 0.0f) || (raw_d.y > 0.0f) || (raw_d.z > 0.0f) || (raw_d.w > 0.0f))
    {
        float4 wet_g = hbo_wet_tex.GatherGreen(g_samp0, uv);
        float puddle_w = 0.0f;
        if ((gflg.x & 72u) == 0u)
        {
            float2 cam_xy = rage_cbv(t1, 11u).Load<float2>(192u);
            uint3 pxform = cb_scene.Load<uint3>(524u);
            float2 rel = pos.xy - cam_xy;
            float2 p_scale = float2(f16tof32(pxform.x >> 16), f16tof32(pxform.x));
            float2 p_bias  = float2(f16tof32(pxform.y >> 16), f16tof32(pxform.y));
            float2 p_uv = mad(p_scale, rel, p_bias);
            float4 pm = rage_tex2d_f4(t1, 1u).SampleLevel(g_samp1, p_uv, 0.0f);
            float pw = saturate(1.1111111640930176f * (pm.g + (-0.10000000149011612f)));
            if ((gflg.x & 7u) == 4u)
                pw *= pm.b;
            if (((pxform.z >> 12) & 1u) != 0u)
                puddle_w = pw;
        }

        uint packed_wt = cb_scene.Load<uint>(504u);
        float wt = f16tof32(packed_wt >> 16);
        float inv_w = rcp(mad(0.4839215576648712f, 1.0f, -wt));
        if (isinf(inv_w))
            inv_w = abs(inv_w);

        local_wet |= eval_wet_tap_flags(raw_d.x, wet_g.x, gflg.x, mat.x, puddle_w, inv_w);
        local_wet |= eval_wet_tap_flags(raw_d.y, wet_g.y, gflg.y, mat.y, puddle_w, inv_w);
        local_wet |= eval_wet_tap_flags(raw_d.z, wet_g.z, gflg.z, mat.z, puddle_w, inv_w);
        local_wet |= eval_wet_tap_flags(raw_d.w, wet_g.w, gflg.w, mat.w, puddle_w, inv_w);
    }

    uint group_wet = 0u;
#if defined(RAGE_HOST_WAVE) && (RAGE_HOST_WAVE == 64)
    group_wet = WaveActiveBitOr(local_wet);
#else
    uint w_wet = WaveActiveBitOr(local_wet);
    if (WaveIsFirstLane())
        gs_w_or[w_id] = w_wet;
    GroupMemoryBarrierWithGroupSync();
    if (flat_tid == 0u)
    {
        group_wet = gs_w_or[0];
        for (uint wi2 = 1u; wi2 < n_wav; ++wi2)
            group_wet |= gs_w_or[wi2];
    }
#endif

    if (flat_tid == 0u)
    {
        uint dummy;
        InterlockedOr(rage_rwtex2d_u1(t1, 6u)[half_px >> 4], group_wet, dummy);
    }
}
