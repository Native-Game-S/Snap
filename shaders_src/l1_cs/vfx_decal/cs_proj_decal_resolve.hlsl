// Clean-room HLSL rewrite of vfx_proj_decal_vbuffer:CS_ProjDecalResolve_{Scalarized,Vectorized}_466256e5_Wrapped
// Keys:
//   DECAL_TILE_REVERSE=0, DECAL_SCALARIZED=1 -> 489fa6032f235d7fa7a24ae56321ed52 (CS_ProjDecalResolve_Scalarized)
//   DECAL_TILE_REVERSE=1, DECAL_SCALARIZED=0 -> 40b353b4a749119569f7ad67d67f2932 (CS_ProjDecalResolve_Vectorized)
// Route A ABI: b0 (4 dwords), t244 space1 (EI Mode A folded args), static sampler s0, 0 bridge slots.
//
// Eliminates the dead WaveActiveBallot uniformity branch around all 5 decal SampleLevel calls
// (both branches sampled LOD 0.0f unconditionally), completely removing +98.5% / +135.3% Wave32 lane_pairs bloat.
// All intra-quad derivative shuffles operate strictly within 4-lane Morton 2x2 quads (Wave64/Wave32/WARP Wave4 safe).

#ifndef DECAL_TILE_REVERSE
#define DECAL_TILE_REVERSE 0
#endif

#ifndef DECAL_SCALARIZED
#define DECAL_SCALARIZED 0
#endif

#define RAGE_USE_EI_ARGS_T244
#include "rage_abi.hlsli"
#include "rage_wave.hlsli"

SamplerState g_decal_sampler : register(s0, space0);

// ---------------------------------------------------------------------------
// Exact RAGE encoding & math helpers
// ---------------------------------------------------------------------------

inline float3 dec_oct_unit(float2 oct)
{
    float z = 1.0f - abs(oct.x) - abs(oct.y);
    float t = saturate(-z);
    float2 xy = oct + float2(oct.x >= 0.0f ? -t : t, oct.y >= 0.0f ? -t : t);
    float rsq = rsqrt(mad(z, z, mad(xy.x, xy.x, xy.y * xy.y)));
    return float3(
        (xy.x == 0.0f) ? 0.0f : (xy.x * rsq),
        (xy.y == 0.0f) ? 0.0f : (xy.y * rsq),
        (z    == 0.0f) ? 0.0f : (z    * rsq)
    );
}

inline float3 dec_oct_12bit_rgb(float3 rgb_unorm)
{
    uint3 b = uint3(rgb_unorm * 255.0f);
    uint packed24 = b.x | (b.y << 8) | (b.z << 16);
    float2 oct = mad(float2(packed24 & 4095u, (packed24 >> 12) & 4095u), 0.000488400517f, -1.0f);
    return dec_oct_unit(oct);
}

inline float srgb_to_lin_ch(float c)
{
    return (c > 0.0404499993f)
        ? exp2(2.4000001f * log2(0.947867334f * (c + 0.0549999997f)))
        : (0.0773993805f * c);
}

inline float lin_to_srgb_ch(float c)
{
    return (c > 0.00313080009f)
        ? mad(exp2(0.416666657f * log2(c)), 1.05499995f, -0.0549999997f)
        : (12.9200001f * c);
}

inline uint read_meshlet_u16(ByteAddressBuffer ml_buf, uint byte_addr)
{
    uint word = ml_buf.Load(byte_addr & ~3u);
    return ((byte_addr & 2u) != 0u) ? (word >> 16) : (word & 65535u);
}

inline float3 unpack_vb_pos(ByteAddressBuffer vb_buf, uint pos_desc, uint vi)
{
    uint pos_fmt = pos_desc & 31u;
    uint stride  = (pos_desc >> 3) & 60u;
    uint base    = (pos_desc >> 7) & 33554428u;
    uint addr    = vi * stride + base;

    if (pos_fmt == 3u)
    {
        return asfloat(vb_buf.Load3(addr));
    }
    if (pos_fmt == 2u)
    {
        uint4 q0 = vb_buf.Load4(96u);
        uint3 q1 = vb_buf.Load3(112u);
        uint2 raw = vb_buf.Load2(addr);

        uint qa = raw.x >> 8;
        uint qb = (raw.x & 255u) | ((raw.y & 65535u) << 8);
        uint qc = raw.y >> 16;

        float fa = mad(float(qa), asfloat(q1.x), asfloat(q0.x));
        float fb = mad(float(qb), asfloat(q1.y), asfloat(q0.y));
        float fc = mad(float(qc), asfloat(q1.z), asfloat(q0.z));

        uint swiz = q0.w;
        if (swiz == 0u) return float3(fc, fb, fa);
        if (swiz == 1u) return float3(fb, fc, fa);
        return float3(fa, fb, fc);
    }
    return float3(0.0f, 0.0f, 0.0f);
}

inline float3 unpack_vb_norm(ByteAddressBuffer vb_buf, uint norm_desc, uint vi)
{
    uint norm_fmt = norm_desc & 31u;
    uint stride   = (norm_desc >> 3) & 60u;
    uint base     = (norm_desc >> 7) & 33554428u;
    uint addr     = vi * stride + base;

    if (norm_fmt == 1u)
    {
        uint w = vb_buf.Load(addr);
        if (int(w) < 0)
        {
            float2 oct = mad(float2(w & 1023u, (w >> 10) & 1023u), 0.00195503421f, -1.0f);
            return dec_oct_unit(oct);
        }
        else
        {
            float2 oct = mad(float2(w & 255u, (w >> 8) & 255u), 0.00784313772f, -1.0f);
            return dec_oct_unit(oct);
        }
    }
    if (norm_fmt == 7u)
    {
        uint w = vb_buf.Load(addr);
        return mad(float3(w & 1023u, (w >> 10) & 1023u, (w >> 20) & 1023u), 0.00195503421f, -1.0f);
    }
    return float3(0.0f, 0.0f, 0.0f);
}

inline float unpack_vb_alpha(ByteAddressBuffer vb_buf, uint col_desc, uint vi)
{
    uint col_fmt = col_desc & 31u;
    uint stride  = (col_desc >> 3) & 60u;
    uint base    = (col_desc >> 7) & 33554428u;
    uint addr    = vi * stride + base;

    if (col_fmt == 6u)
    {
        uint w = vb_buf.Load(addr);
        return float(w >> 24) * 0.00392156886f;
    }
    if (col_fmt == 4u)
    {
        return asfloat(vb_buf.Load(addr + 12u));
    }
    return 0.0f;
}

inline float4 sample_decal_tex2d(uint raw_handle, float2 uv)
{
    uint slot = rage_bindless_view_slot(raw_handle & 0x07FFFFFFu, RAGE_NULL_SRV_TEX2D);
#if DECAL_SCALARIZED
    Texture2D<float4> tex = ResourceDescriptorHeap[slot];
#else
    Texture2D<float4> tex = ResourceDescriptorHeap[NonUniformResourceIndex(slot)];
#endif
    return tex.SampleLevel(g_decal_sampler, uv, 0.0f);
}

// Intra-quad (4-lane Morton 2x2) read: safe on Wave64, Wave32, and WARP Wave4
inline float3 quad_read_f3(float3 v, uint q_lane)
{
    uint base = WaveGetLaneIndex() & ~3u;
    return float3(
        WaveReadLaneAt(v.x, base | q_lane),
        WaveReadLaneAt(v.y, base | q_lane),
        WaveReadLaneAt(v.z, base | q_lane)
    );
}

// ---------------------------------------------------------------------------
// Main Compute Kernel
// ---------------------------------------------------------------------------

[numthreads(64, 1, 1)]
void CS_ProjDecalResolve(uint3 gid : SV_GroupID, uint gidx : SV_GroupIndex)
{
    const uint linear_gid = rage_unfold_1d_gid(gid);
    if (rage_ei_tail_should_exit(linear_gid, 0u))
    {
        return;
    }

    const uint lane = gidx & 63u;
    const uint t0 = g_rage_table_base_bytes.x;
    const uint t1 = g_rage_table_base_bytes.y;

    ByteAddressBuffer cfg_cb = rage_raw_srv(t1, 13u);
    uint4 dims = cfg_cb.Load4(0u); // (screen_w, screen_h, tiles_x, tiles_y)

#if DECAL_TILE_REVERSE
    const uint tile_slot = (dims.z * dims.w - 1u) - linear_gid;
#else
    const uint tile_slot = linear_gid;
#endif

    RWByteAddressBuffer tile_coord_buf = rage_raw_uav(t1, 5u);
    uint tile_packed = WaveReadLaneFirst(tile_coord_buf.Load(tile_slot << 2));
    if (tile_packed == 0xFFFFFFFFu)
    {
        return;
    }

    // Morton 2x2 quad layout inside 8x8 tile
    const uint lx = ((lane >> 1) & 6u) | (lane & 1u);
    const uint ly = ((lane >> 3) & ~1u) | ((lane >> 1) & 1u);
    const uint px = ((tile_packed & 65535u) << 3) | lx;
    const uint py = ((tile_packed >> 16) << 3) + ly;

    if (px >= dims.x || py >= dims.y)
    {
        return;
    }

    RWByteAddressBuffer tile_mask_buf = rage_raw_uav(t1, 4u);
    uint4 tile_mask = tile_mask_buf.Load4(tile_slot << 4);
#if DECAL_SCALARIZED
    tile_mask = uint4(
        WaveReadLaneFirst(tile_mask.x),
        WaveReadLaneFirst(tile_mask.y),
        WaveReadLaneFirst(tile_mask.z),
        WaveReadLaneFirst(tile_mask.w)
    );
#endif

    Texture2D<uint4> vbuf_tex = ResourceDescriptorHeap[rage_table_view_slot(t1, 3u, RAGE_NULL_SRV_TEX2D)];
    uint4 vbuf = vbuf_tex.Load(int3(px, py, 0));
    if (vbuf.y == 0u)
    {
        return;
    }

    ByteAddressBuffer view_cb = rage_raw_srv(t1, 2u);
    float4 vc8  = view_cb.Load<float4>(8u);
    float4 vc24 = view_cb.Load<float4>(24u);
    float3 vc40 = view_cb.Load<float3>(40u);
    float2 full_dims = view_cb.Load<float2>(68u);
    float2 inv_dims  = view_cb.Load<float2>(76u);

    float fx = float(px);
    float fy = float(py);
    float ndc_x = mad(fx + fx, inv_dims.x, -1.0f);
    float ndc_y = mad(-(fy + fy), inv_dims.y, 1.0f);
    float2 uv_depth = float2((fx + 0.5f) * inv_dims.x, (fy + 0.5f) * inv_dims.y);
    uint depth_px = uint(full_dims.x * uv_depth.x);
    uint depth_py = uint(full_dims.y * uv_depth.y);

    Texture2D<float4> depth_tex = ResourceDescriptorHeap[rage_table_view_slot(t0, 74u, RAGE_NULL_SRV_TEX2D)];
    float depth_raw = depth_tex.Load(int3(depth_px, depth_py, 0)).x;
    float inv_d = rcp((vc8.y + 1.0f) - depth_raw);
    float lin_depth = (vc8.x == 0.0f) ? 0.0f : (vc8.x * inv_d);

    float3 cam_ray = float3(
        mad(vc8.z,  ndc_x, mad(vc8.w,  ndc_y, vc24.x)),
        mad(vc24.y, ndc_x, mad(vc24.z, ndc_y, vc24.w)),
        mad(vc40.x, ndc_x, mad(vc40.y, ndc_y, vc40.z))
    );
    float3 cam_pos = float3(
        (cam_ray.x == 0.0f) ? 0.0f : (cam_ray.x * lin_depth),
        (cam_ray.y == 0.0f) ? 0.0f : (cam_ray.y * lin_depth),
        (cam_ray.z == 0.0f) ? 0.0f : (cam_ray.z * lin_depth)
    );

    float3 geom_n = dec_oct_unit(mad(float2(vbuf.z >> 24, vbuf.w >> 24), 0.00784313772f, -1.0f));

    uint raw_bu = vbuf.z & 16777215u;
    uint raw_bv = vbuf.w & 16777215u;
    float b0 = saturate(float(raw_bu) * 5.96046519e-08f);
    float b1 = saturate(float(raw_bv) * 5.96046519e-08f);
    float b2 = saturate(mad(-float(raw_bu), 5.96046519e-08f, 1.0f)) - b1;

    uint inst_idx = vbuf.y >> 16;
    uint draw_idx = (vbuf.y & 65535u) - 1u;
    uint2 mask_bits = cfg_cb.Load2(16u);

    RWByteAddressBuffer draw_buf = rage_raw_uav(t0, 108u);
    uint draw_flags = draw_buf.Load(draw_idx * 12u + 8u);

    ByteAddressBuffer inst_buf = rage_raw_srv(t0, 43u);
    uint inst_w28 = inst_buf.Load(inst_idx * 48u + 28u);
    uint inst_w32 = inst_buf.Load(inst_idx * 48u + 32u);
    uint mat_id_hi = inst_w28 >> 16;
    uint decal_obj_key = inst_w32 & 65535u;

    ByteAddressBuffer decal_map_buf = rage_raw_srv(t0, 30u);
    uint decal_obj_idx = decal_map_buf.Load(decal_obj_key << 3);

    uint sub_slot = (draw_flags & mask_bits.x) >> (firstbitlow(mask_bits.x) & 31u);
    uint layer_id = (draw_flags & mask_bits.y) >> (firstbitlow(mask_bits.y) & 31u);

    if (decal_obj_key == 0u || sub_slot > 63u || decal_obj_idx == 0xFFFFFFFFu)
    {
        return;
    }

    // VBuffer triangle vertex index decode (meshlet vs index buffer)
    uint2 draw_h = draw_buf.Load2(draw_idx * 12u);
    uint prim_id = vbuf.x & 524287u;
    uint vi0, vi1, vi2;

    if (int(draw_h.x) < 0)
    {
        ByteAddressBuffer ml_buf = ResourceDescriptorHeap[NonUniformResourceIndex(
            rage_bindless_view_slot(draw_h.x & 0x07FFFFFFu, RAGE_NULL_SRV_RAW_BUF))];
        uint2 hdr = ml_buf.Load2(0u);
        uint prim_base = ((hdr.x << 4) & 2097136u) | 12u;
        uint prim_word = ml_buf.Load(prim_base + (prim_id << 2));
        uint2 ml_desc = ml_buf.Load2(12u + ((prim_word >> 17) & 32752u));
        uint vert_start = ((ml_desc.x << 2) & 65536u) | (ml_desc.y & 65535u);
        uint vidx_base = prim_base + (hdr.y << 2) + (vert_start << 1);

        vi0 = read_meshlet_u16(ml_buf, vidx_base + ((prim_word << 1) & 254u));
        vi1 = read_meshlet_u16(ml_buf, vidx_base + ((prim_word >> 6) & 254u));
        vi2 = read_meshlet_u16(ml_buf, vidx_base + ((prim_word >> 13) & 254u));
    }
    else
    {
        Buffer<uint> ib_buf = ResourceDescriptorHeap[NonUniformResourceIndex(
            rage_bindless_view_slot(draw_h.x & 0x07FFFFFFu, RAGE_NULL_SRV_TYPED_BUF))];
        uint i0 = (prim_id & 0xFFFFFFu) * 3u;
        vi0 = ib_buf[i0];
        vi1 = ib_buf[i0 + 1u];
        vi2 = ib_buf[i0 + 2u];
    }

    // Vertex buffer position, normal & vertex alpha interpolation
    ByteAddressBuffer vb_buf = ResourceDescriptorHeap[NonUniformResourceIndex(
        rage_bindless_view_slot(draw_h.y & 0x07FFFFFFu, RAGE_NULL_SRV_RAW_BUF))];
    uint pos_desc  = vb_buf.Load(0u);
    uint norm_desc = vb_buf.Load(8u);

    float3 p0 = unpack_vb_pos(vb_buf, pos_desc, vi0);
    float3 n0 = unpack_vb_norm(vb_buf, norm_desc, vi0);
    float3 p1 = unpack_vb_pos(vb_buf, pos_desc, vi1);
    float3 n1 = unpack_vb_norm(vb_buf, norm_desc, vi1);
    float3 p2 = unpack_vb_pos(vb_buf, pos_desc, vi2);
    float3 n2 = unpack_vb_norm(vb_buf, norm_desc, vi2);

    float3 obj_pos   = mad(p2, b2, mad(p1, b1, p0 * b0));
    float3 obj_n_raw = mad(n2, b2, mad(n1, b1, n0 * b0));

    // Vertex alpha (matches Oracle evaluating vi0 across barycentric weights)
    uint col_desc = vb_buf.Load(4u);
    float va0 = unpack_vb_alpha(vb_buf, col_desc, vi0);
    float vtx_alpha = mad(va0, b2, mad(va0, b1, va0 * b0));
    if (!(vtx_alpha > 0.0f))
    {
        return;
    }

    // Read GBuffer0 albedo + material ID (t1[11]) and GBuffer normal (t1[10])
    RWTexture2D<float4> gbuf0_tex = ResourceDescriptorHeap[rage_table_view_slot(t1, 11u, RAGE_NULL_UAV_TEX2D)];
    float4 gb0 = gbuf0_tex[uint2(px, py)];
    uint mat_byte = uint(gb0.w * 255.0f);
    uint mat_id = mat_byte & 31u;

    float3 gbuf_albedo_lin = float3(
        srgb_to_lin_ch(gb0.x),
        srgb_to_lin_ch(gb0.y),
        srgb_to_lin_ch(gb0.z)
    );

    // Special wetness-exempt material flag (matches mat_id == 21, 22, 29)
    bool mat_special = (mat_id == 29u || mat_id == 21u || mat_id == 22u);

    RWTexture2D<float4> gbuf10_tex = ResourceDescriptorHeap[rage_table_view_slot(t1, 10u, RAGE_NULL_UAV_TEX2D)];
    float4 gb10_init = gbuf10_tex[uint2(px, py)];
    float3 gbuf_n = dec_oct_12bit_rgb(gb10_init.yzw);

    // Normalize interpolated object normal
    float obj_n_rsq = rsqrt(mad(obj_n_raw.z, obj_n_raw.z, mad(obj_n_raw.x, obj_n_raw.x, obj_n_raw.y * obj_n_raw.y)));
    float3 obj_n = float3(
        (obj_n_raw.x == 0.0f) ? 0.0f : (obj_n_raw.x * obj_n_rsq),
        (obj_n_raw.y == 0.0f) ? 0.0f : (obj_n_raw.y * obj_n_rsq),
        (obj_n_raw.z == 0.0f) ? 0.0f : (obj_n_raw.z * obj_n_rsq)
    );

    // Material tint inverse base (t0[1], t0[12])
    ByteAddressBuffer mat_idx_buf = rage_raw_srv(t0, 1u);
    uint spec_idx = mat_idx_buf.Load(mat_id_hi * 416u + 356u);
    ByteAddressBuffer spec_tbl_buf = rage_raw_srv(t0, 12u);
    float3 base_inv_src = spec_tbl_buf.Load<float3>(spec_idx * 60u);
    float3 inv_base_col = float3(rcp(base_inv_src.x), rcp(base_inv_src.y), rcp(base_inv_src.z));
    float3 albedo_minus_inv = gbuf_albedo_lin - inv_base_col;

    // Decal object record (t0[40])
#if DECAL_SCALARIZED
    uint obj_id_s  = WaveReadLaneFirst(decal_obj_idx);
    uint sub_id_s  = WaveReadLaneFirst(sub_slot);
    uint layer_v_s = WaveReadLaneFirst(layer_id);
#else
    uint obj_id_s  = decal_obj_idx;
    uint sub_id_s  = sub_slot;
    uint layer_v_s = layer_id;
#endif

    ByteAddressBuffer decal_obj_buf = rage_raw_srv(t0, 40u);
    uint obj_base = obj_id_s * 1472u;
    uint4 obj_mask = decal_obj_buf.Load4(obj_base + 448u + (sub_id_s << 4));
    uint decal_base_idx = decal_obj_buf.Load(obj_base + 160u);
    float3 bbox_min = decal_obj_buf.Load<float3>(obj_base + 128u);
    float3 bbox_ext = decal_obj_buf.Load<float3>(obj_base + 144u);
    float layer_scale = (layer_v_s != 1u) ? 1.0f : 0.0f;
    uint layer_off = layer_v_s * 92u;
    uint obj_wear_off = obj_base + 192u + (sub_id_s << 2);

    ByteAddressBuffer decal_buf     = rage_raw_srv(t0, 17u);
    ByteAddressBuffer decal_tex_buf = rage_raw_srv(t0, 24u);
    Texture2D<uint>   decal_pos_tex = ResourceDescriptorHeap[rage_table_view_slot(t0, 59u, RAGE_NULL_SRV_TEX2D)];

    // Precompute quad derivatives of obj_pos and cam_pos outside the decal loop
    // (pure 4-lane quad reads, identical to Oracle L1875 & L2368 and safe under divergent decal tests)
    float3 op_q0 = quad_read_f3(obj_pos, 0u);
    float3 op_q1 = quad_read_f3(obj_pos, 1u);
    float3 op_q2 = quad_read_f3(obj_pos, 2u);
    float3 pos_dx = obj_pos + (op_q1 - op_q0);
    float3 pos_dy = obj_pos + (op_q2 - op_q0);

    float3 cp_q0 = quad_read_f3(cam_pos, 0u);
    float3 cp_q1 = quad_read_f3(cam_pos, 1u);
    float3 cp_q2 = quad_read_f3(cam_pos, 2u);
    float3 dp_dx = cp_q1 - cp_q0;
    float3 dp_dy = cp_q2 - cp_q0;

    // Cross products with geom_n (exact Oracle L2408-L2448):
    // perp_dx = cross(dp_dx, geom_n), perp_dy = cross(geom_n, dp_dy)
    float3 perp_dx = float3(
        mad(dp_dx.y, geom_n.z, -((dp_dx.z == 0.0f) ? 0.0f : (dp_dx.z * geom_n.y))),
        mad(dp_dx.z, geom_n.x, -((dp_dx.x == 0.0f) ? 0.0f : (dp_dx.x * geom_n.z))),
        mad(dp_dx.x, geom_n.y, -((dp_dx.y == 0.0f) ? 0.0f : (dp_dx.y * geom_n.x)))
    );
    float3 perp_dy = float3(
        mad(dp_dy.z, geom_n.y, -((dp_dy.y == 0.0f) ? 0.0f : (dp_dy.y * geom_n.z))),
        mad(dp_dy.x, geom_n.z, -((dp_dy.z == 0.0f) ? 0.0f : (dp_dy.z * geom_n.x))),
        mad(dp_dy.y, geom_n.x, -((dp_dy.x == 0.0f) ? 0.0f : (dp_dy.x * geom_n.y)))
    );

    // Decal blend accumulators
    float  acc_rough  = 0.0f;
    float  acc_metal  = 0.0f;
    float3 acc_n      = float3(0.0f, 0.0f, 0.0f);
    float3 acc_albedo = gbuf_albedo_lin;
    float  rem_n      = 1.0f;
    float  min_wear   = 1.0f;
    float  rem_rm     = 1.0f;
    float  rem_alb    = 1.0f;

    // Single flat loop over the 128-bit decal mask prevents backend 4x unrolling of the inner body
    uint4 rem_mask = tile_mask & obj_mask;
    uint cur_word = 0u;
    uint mask_word = rem_mask.x;
    [loop]
    while (true)
    {
        if (mask_word == 0u)
        {
            cur_word += 1u;
            if (cur_word >= 4u)
            {
                break;
            }
            mask_word = (cur_word == 1u) ? rem_mask.y : ((cur_word == 2u) ? rem_mask.z : rem_mask.w);
            continue;
        }

        uint bit_i = firstbitlow(mask_word);
        mask_word ^= (1u << bit_i);

        uint decal_idx = decal_base_idx + (cur_word << 5) + bit_i;
        uint d_off = decal_idx * 420u;

            int d_pos_idx = int(decal_buf.Load<float>(d_off));
            uint packed_center = decal_pos_tex.Load(int3(d_pos_idx, int(obj_id_s), 0));
#if DECAL_SCALARIZED
            packed_center = WaveReadLaneFirst(packed_center);
#endif
            float3 d_center = float3(
                mad(bbox_ext.x * 0.000488519785f, float(packed_center >> 21) + 0.5f,          bbox_min.x),
                mad(bbox_ext.y * 0.000977517106f, float((packed_center >> 11) & 1023u) + 0.5f, bbox_min.y),
                mad(bbox_ext.z * 0.000488519785f, float(packed_center & 2047u) + 0.5f,         bbox_min.z)
            );

            uint l_off = d_off + layer_off;
            uint3 p_tint = decal_buf.Load3(l_off + 160u);
            uint4 p0     = decal_buf.Load4(l_off + 176u);
            uint4 p1     = decal_buf.Load4(l_off + 192u);
            uint3 p2     = decal_buf.Load3(l_off + 208u);
            float d_rad_scale = decal_buf.Load<float>(d_off + 12u);

            float radius = f16tof32(p1.x) * d_rad_scale;
            float inv_rad = rcp(radius);
            float3 d_rel = obj_pos - d_center;
            float3 d_norm = float3(
                (d_rel.x == 0.0f) ? 0.0f : (d_rel.x * inv_rad),
                (d_rel.y == 0.0f) ? 0.0f : (d_rel.y * inv_rad),
                (d_rel.z == 0.0f) ? 0.0f : (d_rel.z * inv_rad)
            );
            float d_sq = mad(d_norm.z, d_norm.z, mad(d_norm.x, d_norm.x, d_norm.y * d_norm.y));

            if (d_sq < 1.0f)
            {
                float3 d_u_axis = decal_buf.Load<float3>(d_off + 32u);
                float3 d_v_axis = decal_buf.Load<float3>(d_off + 48u);
                float4 proj_box = decal_buf.Load<float4>(l_off + 220u); // (orig_v, orig_u, inv_su, inv_sv)

                float3 proj_origin = mad(proj_box.x, d_v_axis, mad(-proj_box.y, d_u_axis, d_center));
                float3 q_cur = obj_pos - proj_origin;
                float3 q_dx  = pos_dx  - proj_origin;
                float3 q_dy  = pos_dy  - proj_origin;

                float u_raw = mad(d_u_axis.z, q_cur.z, mad(d_u_axis.x, q_cur.x, d_u_axis.y * q_cur.y));
                float v_raw = mad(d_v_axis.z, -q_cur.z, -mad(d_v_axis.x, q_cur.x, d_v_axis.y * q_cur.y));
                float u_sat = saturate(u_raw * proj_box.z);
                float v_sat = saturate(v_raw * proj_box.w);

                float u_dx_raw = mad(d_u_axis.z, q_dx.z, mad(d_u_axis.x, q_dx.x, d_u_axis.y * q_dx.y));
                float v_dx_raw = mad(d_v_axis.z, q_dx.z, mad(d_v_axis.x, q_dx.x, d_v_axis.y * q_dx.y));
                float u_dy_raw = mad(d_u_axis.z, q_dy.z, mad(d_u_axis.x, q_dy.x, d_u_axis.y * q_dy.y));
                float v_dy_raw = mad(d_v_axis.z, q_dy.z, mad(d_v_axis.x, q_dy.x, d_v_axis.y * q_dy.y));

                float du_dx = mad(u_dx_raw, proj_box.z, -u_sat);
                float du_dy = mad(u_dy_raw, proj_box.z, -u_sat);
                float dv_dx = mad(-proj_box.w, v_dx_raw, -v_sat);
                float dv_dy = mad(-proj_box.w, v_dy_raw, -v_sat);

                uint mat_tex_idx = decal_buf.Load(l_off + 144u);
                uint4 dtex0 = decal_tex_buf.Load4(mat_tex_idx << 5);
                uint4 dtex1 = decal_tex_buf.Load4((mat_tex_idx << 5) | 16u);
                uint atlas_tiles = decal_buf.Load(l_off + 152u);

                // Albedo atlas UV & sample (LOD 0.0f)
                uint a_shift = dtex1.z & 31u;
                uint a_tile  = atlas_tiles & 255u;
                uint a_tx    = a_tile & ((1u << a_shift) - 1u);
                uint a_ty    = a_tile >> a_shift;
                float2 a_scale = float2(
                    float((dtex1.z >> 16) & 255u) * 0.00392156886f,
                    float(dtex1.z >> 24) * 0.00392156886f
                );
                float2 uv_albedo = float2((u_sat + float(a_tx)) * a_scale.x, (v_sat + float(a_ty)) * a_scale.y);
                float4 s_albedo = sample_decal_tex2d(dtex0.x, uv_albedo);

                // Mask atlas parameters
                uint m_shift = dtex1.w & 31u;
                uint m_mask  = (1u << m_shift) - 1u;
                float2 m_scale = float2(
                    float((dtex1.w >> 16) & 255u) * 0.00392156886f,
                    float(dtex1.w >> 24) * 0.00392156886f
                );
                uint flags_mask = decal_buf.Load(l_off + 148u);
                bool mask_from_albedo_a = ((flags_mask & 1u) != 0u);

                // Mask 1
                float m1_val;
                if (mask_from_albedo_a)
                {
                    m1_val = s_albedo.w;
                }
                else
                {
                    uint m1_tile = (atlas_tiles >> 8) & 255u;
                    float2 uv_m1 = float2((u_sat + float(m1_tile & m_mask)) * m_scale.x,
                                          (v_sat + float(m1_tile >> m_shift)) * m_scale.y);
                    m1_val = sample_decal_tex2d(dtex1.x, uv_m1).x;
                }

                // Mask 2
                uint m2_tile = (atlas_tiles >> 16) & 255u;
                float2 uv_m2 = float2((u_sat + float(m2_tile & m_mask)) * m_scale.x,
                                      (v_sat + float(m2_tile >> m_shift)) * m_scale.y);
                float m2_raw = sample_decal_tex2d(dtex1.x, uv_m2).x;

                float m1_rng = f16tof32(p0.x);
                float m1_lo  = f16tof32(p0.x >> 16);
                float m1_hi  = f16tof32(p0.y);
                float m1_t   = saturate(((m1_rng - 1.0f) + m1_val) * rcp(m1_rng));
                float m1_num = m1_t - m1_lo;
                float m1_f   = saturate((m1_num == 0.0f) ? 0.0f : (m1_num * rcp(m1_hi - m1_lo)));

                float m2_en = f16tof32(p0.w >> 16);
                float m2_f  = 1.0f;
                if (m2_en != 0.0f)
                {
                    float m2_rng = f16tof32(p0.z);
                    float m2_lo  = f16tof32(p0.z >> 16);
                    float m2_hi  = f16tof32(p0.w);
                    float m2_num0 = (m2_rng - 1.0f) + m2_raw;
                    float m2_t = saturate((m2_num0 == 0.0f) ? 0.0f : (m2_num0 * rcp(m2_rng)));
                    float m2_num1 = m2_t - m2_lo;
                    m2_f = saturate((m2_num1 == 0.0f) ? 0.0f : (m2_num1 * rcp(m2_hi - m2_lo)));
                }
                float mask_comb = m1_f * m2_f;

                // Mask 3 (wear)
                float m3_val;
                if (mask_from_albedo_a)
                {
                    m3_val = s_albedo.w;
                }
                else
                {
                    uint m3_tile = atlas_tiles >> 24;
                    float2 uv_m3 = float2((u_sat + float(m3_tile & m_mask)) * m_scale.x,
                                          (v_sat + float(m3_tile >> m_shift)) * m_scale.y);
                    m3_val = sample_decal_tex2d(dtex1.x, uv_m3).x;
                }

                float wear_hi1 = f16tof32(p1.y);
                float wear_ramp1 = 1.0f;
                if (wear_hi1 > (0.949999988f * wear_hi1))
                {
                    float wn = wear_hi1 - m3_val;
                    wear_ramp1 = saturate((wn == 0.0f) ? 0.0f : (wn * rcp(0.0500000119f * wear_hi1)));
                }
                float wear_amp = f16tof32(p1.w >> 16);
                float wear_term1 = mad(-wear_ramp1, wear_amp, 1.0f);

                float4 d_proj = decal_buf.Load<float4>(d_off + 16u);
                uint d_flags = asuint(d_proj.w);

                float norm_alpha_base = f16tof32(p1.w);
                if ((d_flags & 8u) != 0u)
                {
                    norm_alpha_base = decal_obj_buf.Load<float>(obj_wear_off) * norm_alpha_base;
                }

                // Specular/roughness texture (dtex0.z) & Normal texture (dtex0.y)
                float2 s_rm = sample_decal_tex2d(dtex0.z, uv_albedo).xy;
                float d_metal = saturate(s_rm.x + f16tof32(p_tint.z));
                float d_rough = saturate(s_rm.y + f16tof32(p_tint.z >> 16));

                float2 s_nrm = sample_decal_tex2d(dtex0.y, uv_albedo).xy;
                float2 n_xy  = mad(s_nrm, 2.0f, -1.0f);
                float  n_z   = sqrt(max(9.99999975e-05f, mad(-n_xy.x, n_xy.x, mad(-n_xy.y, n_xy.y, 1.0f))));
                float  n_str = f16tof32(p2.x);
                float2 n_xy_s = n_xy * n_str;

                // Tangent basis from screen-space quad derivatives (exact Oracle L2434-L2567)
                float3 tan_x = mad(perp_dy, du_dx, perp_dx * du_dy);
                float3 tan_y = mad(perp_dy, dv_dx, perp_dx * dv_dy);
                float  tan_len2 = max(
                    mad(tan_x.z, tan_x.z, mad(tan_x.x, tan_x.x, tan_x.y * tan_x.y)),
                    mad(tan_y.z, tan_y.z, mad(tan_y.x, tan_y.x, tan_y.y * tan_y.y))
                );
                float inv_tan = rsqrt(tan_len2);
                if ((asuint(inv_tan) & 0x7FFFFFFFu) == 0x7F800000u)
                {
                    inv_tan = 0.0f;
                }
                float n_z_eff = max(9.99999975e-05f, n_z * mask_comb);
                float3 pert_n = mad(n_z_eff, geom_n, mad(n_xy_s.y, tan_y * inv_tan, (tan_x * n_xy_s.x) * inv_tan));
                float  pn_rsq = rsqrt(mad(pert_n.z, pert_n.z, mad(pert_n.x, pert_n.x, pert_n.y * pert_n.y)));
                float3 d_normal = float3(
                    (pert_n.x == 0.0f) ? 0.0f : (pert_n.x * pn_rsq),
                    (pert_n.y == 0.0f) ? 0.0f : (pert_n.y * pn_rsq),
                    (pert_n.z == 0.0f) ? 0.0f : (pert_n.z * pn_rsq)
                );

                // Sphere edge fade + projection normal back-face fade
                float sphere_fade = saturate(mad(2.85714293f, -(d_sq - 0.649999976f), 1.0f));
                float ndot_proj = saturate(mad(d_proj.z, obj_n.z,
                    mad(d_proj.x, obj_n.x, (d_proj.y == 0.0f) ? 0.0f : (d_proj.y * obj_n.y))));
                float face_fade = saturate(ndot_proj + ndot_proj);
                float alpha_scale = f16tof32(p0.y >> 16);
                float decal_alpha = ((s_albedo.w * alpha_scale) * mask_comb) * sphere_fade * face_fade;

                // AO / mask texture (dtex1.y)
                float ao_tex = sample_decal_tex2d(dtex1.y, uv_albedo).x;
                float one_minus_ao = 1.0f - ao_tex;

                // Tint & albedo color
                float3 tint_f = float3(
                    0.00392156886f * f16tof32(p_tint.x),
                    0.00392156886f * f16tof32(p_tint.x >> 16),
                    0.00392156886f * f16tof32(p_tint.y)
                ) * s_albedo.xyz;

                uint d_tint_u8 = decal_buf.Load(d_off + 140u);
                float3 tint_mul = float3(
                    float(d_tint_u8 & 255u),
                    float((d_tint_u8 >> 8) & 255u),
                    float((d_tint_u8 >> 16) & 255u)
                );
                float3 base_rgb = float3(
                    float(p2.z & 255u) * 0.00392156886f,
                    float((p2.z >> 8) & 255u) * 0.00392156886f,
                    float((p2.z >> 16) & 255u) * 0.00392156886f
                );
                float base_blend = float(p2.z >> 24) * 0.00392156886f;
                float3 d_albedo = lerp(tint_f * tint_mul, base_rgb, base_blend);

                // Luminance preservation modulation (L2593-L2668)
                float wear_hi2 = f16tof32(p2.y >> 16);
                float wear_ramp2 = 1.0f;
                if (wear_hi2 > (0.949999988f * wear_hi2))
                {
                    float wn2 = wear_hi2 - m3_val;
                    wear_ramp2 = saturate((wn2 == 0.0f) ? 0.0f : (wn2 * rcp(0.0500000119f * wear_hi2)));
                }
                float wear_term2 = mad(-wear_ramp2, wear_amp, 1.0f);
                float lum_blend  = layer_scale * mad(-wear_term2, mask_comb, 1.0f);

                uint2 d_lum_base = decal_buf.Load2(d_off + 300u);
                float lum_max_b = f16tof32(d_lum_base.x >> 16);
                float lum_min_b = f16tof32(d_lum_base.y);
                float lum_max   = mad(lum_blend, f16tof32(p2.x >> 16) - lum_max_b, lum_max_b);
                float lum_min   = mad(lum_blend, f16tof32(p2.y)       - lum_min_b, lum_min_b);

                if (lum_max > 0.0f)
                {
                    float3 ref_col = mad(lum_blend, albedo_minus_inv, inv_base_col);
                    float ref_lum = saturate(mad(0.0720999986f, ref_col.z, mad(0.212500006f, ref_col.x, 0.715399981f * ref_col.y)));
                    float lum_norm = saturate((ref_lum == 0.0f) ? 0.0f : (ref_lum * rcp(lum_max)));
                    float lum_scale = mad(lum_norm, 1.0f - lum_min, lum_min);
                    d_albedo *= lum_scale;
                }

                // Channel blend alphas
                float rm_scale = f16tof32(p1.z >> 16);
                float d_rough_s = d_rough * rm_scale;
                float d_metal_s = d_metal * rm_scale;
                float a_rm = decal_alpha * rm_scale;
                if (((d_flags >> 4) & 1u) != 0u)
                {
                    a_rm *= one_minus_ao;
                }
                float a_alb = (decal_alpha * (f16tof32(p1.z) * f16tof32(p_tint.y >> 16))) * one_minus_ao;
                float a_nrm = decal_alpha * norm_alpha_base;
                float wear_out = mad(-(mask_comb * f16tof32(p1.y >> 16)), wear_term1, 1.0f);

                // Blend into accumulators (L2687-L2738)
                acc_albedo = mad(a_alb, d_albedo - acc_albedo, acc_albedo);
                rem_alb   *= (1.0f - a_alb);
                acc_metal  = mad(a_rm, d_metal_s - acc_metal, acc_metal);
                acc_rough  = mad(a_rm, d_rough_s - acc_rough, acc_rough);
                rem_rm    *= (1.0f - a_rm);
                min_wear   = min(min_wear, wear_out);
                acc_n      = mad(a_nrm, d_normal - acc_n, acc_n);
                rem_n     *= (1.0f - a_nrm);
        }
    }

    // -----------------------------------------------------------------------
    // Final Normal Quaternion Alignment, Octahedral Roundtrip & Toksvig AA
    // -----------------------------------------------------------------------
    float alpha_alb = (1.0f - rem_alb) * vtx_alpha;
    float alpha_rm  = (1.0f - rem_rm)  * vtx_alpha;
    float alpha_n   = (1.0f - rem_n)   * vtx_alpha;
    float wear_w    = min_wear * vtx_alpha;

    float acc_n_len2 = mad(acc_n.z, acc_n.z, mad(acc_n.x, acc_n.x, acc_n.y * acc_n.y));
    float3 dec_n = (acc_n_len2 > 9.99999975e-06f) ? (acc_n * rsqrt(acc_n_len2)) : float3(0.0f, 0.0f, 0.0f);

    // Shortest-arc quaternion from geom_n to gbuf_n, interpolated by wear_w (L2795-L2928)
    float gn_dot = mad(geom_n.z, gbuf_n.z,
        mad(geom_n.x, gbuf_n.x, (geom_n.y == 0.0f || gbuf_n.y == 0.0f) ? 0.0f : (geom_n.y * gbuf_n.y)));
    float4 q_rot = float4(0.0f, 0.0f, 0.0f, 0.0f);
    if (abs(gn_dot - 1.0f) >= 9.99999975e-05f)
    {
        float3 q_ref;
        if (abs(gn_dot + 1.0f) < 9.99999975e-05f)
        {
            bool z_dom = (abs(geom_n.z) > abs(geom_n.x)) && (abs(geom_n.z) > abs(geom_n.y));
            q_ref = z_dom ? float3(0.0f, 1.0f, 0.0f) : float3(0.0f, 0.0f, 1.0f);
        }
        else
        {
            q_ref = gbuf_n;
        }
        q_rot.x = mad(q_ref.z, geom_n.y, -((q_ref.y == 0.0f) ? 0.0f : (q_ref.y * geom_n.z)));
        q_rot.y = mad(q_ref.x, geom_n.z, -((q_ref.z == 0.0f) ? 0.0f : (q_ref.z * geom_n.x)));
        q_rot.z = mad(q_ref.y, geom_n.x, -((q_ref.x == 0.0f) ? 0.0f : (q_ref.x * geom_n.y)));
        q_rot.w = gn_dot; // note L2833: (gn_dot + 1) - 1 = gn_dot, then L2847: mad(gn_dot, wear_w, 1)
    }

    float4 q_slerp = float4(q_rot.xyz * wear_w, mad(q_rot.w, wear_w, 1.0f));
    float q_rsq = rsqrt(mad(q_slerp.z, q_slerp.z, mad(q_slerp.w, q_slerp.w, mad(q_slerp.x, q_slerp.x, q_slerp.y * q_slerp.y))));
    float4 qn = float4(
        (q_slerp.x == 0.0f) ? 0.0f : (q_slerp.x * q_rsq),
        (q_slerp.y == 0.0f) ? 0.0f : (q_slerp.y * q_rsq),
        (q_slerp.z == 0.0f) ? 0.0f : (q_slerp.z * q_rsq),
        (q_slerp.w == 0.0f) ? 0.0f : (q_slerp.w * q_rsq)
    );

    // Rotate dec_n by unit quaternion qn: v' = v + 2 * cross(q.xyz, cross(q.xyz, v) + q.w * v)
    float3 q_cross1 = float3(
        mad(qn.w, dec_n.x, mad(qn.y, dec_n.z, -((dec_n.y == 0.0f) ? 0.0f : (qn.z * dec_n.y)))),
        mad(qn.w, dec_n.y, mad(qn.z, dec_n.x, -((dec_n.z == 0.0f) ? 0.0f : (qn.x * dec_n.z)))),
        mad(qn.w, dec_n.z, mad(qn.x, dec_n.y, -((dec_n.x == 0.0f) ? 0.0f : (qn.y * dec_n.x))))
    );
    float3 rot_n = float3(
        mad(2.0f, mad(qn.y, q_cross1.z, -((q_cross1.y == 0.0f) ? 0.0f : (qn.z * q_cross1.y))), dec_n.x),
        mad(2.0f, mad(qn.z, q_cross1.x, -((q_cross1.z == 0.0f) ? 0.0f : (qn.x * q_cross1.z))), dec_n.y),
        mad(2.0f, mad(qn.x, q_cross1.y, -((q_cross1.x == 0.0f) ? 0.0f : (qn.y * q_cross1.x))), dec_n.z)
    );

    // Quad derivatives of rot_n for Toksvig specular roughness AA (L2929-L3077)
    float3 rn_q0 = quad_read_f3(rot_n, 0u);
    float3 rn_q1 = quad_read_f3(rot_n, 1u);
    float3 rn_q2 = quad_read_f3(rot_n, 2u);
    float3 drn_dx = rn_q1 - rn_q0;
    float3 drn_dy = rn_q2 - rn_q0;
    float toksvig_sum = mad(drn_dx.z, drn_dx.z, mad(drn_dx.x, drn_dx.x, drn_dx.y * drn_dx.y))
                      + mad(drn_dy.z, drn_dy.z, mad(drn_dy.x, drn_dy.x, drn_dy.y * drn_dy.y));

    ByteAddressBuffer env_cb = rage_raw_srv(t0, 23u);
    float aa_boost = env_cb.Load<float>(1568u);
    float2 metal_rng = env_cb.Load<float2>(1728u);

    float rough_aa = sqrt(min(0.180000007f, (0.159154937f * toksvig_sum) * (aa_boost + 1.0f)));
    float smooth_out = saturate(1.0f - (rough_aa + acc_rough));

    // 12-bit octahedral encode -> quantized 24-bit roundtrip decode (exact Oracle L2941-L3194)
    float l1_n = abs(rot_n.x) + abs(rot_n.y) + abs(rot_n.z);
    float inv_l1 = rcp(l1_n);
    float2 oct_e = float2(
        (rot_n.x == 0.0f) ? 0.0f : (rot_n.x * inv_l1),
        (rot_n.y == 0.0f) ? 0.0f : (rot_n.y * inv_l1)
    );
    float oct_wrap = saturate((rot_n.z == 0.0f) ? 0.0f : (rot_n.z * -inv_l1));
    float2 oct_f = float2(
        mad(rot_n.x, inv_l1, (oct_e.x >= 0.0f) ? oct_wrap : -oct_wrap),
        mad(rot_n.y, inv_l1, (oct_e.y >= 0.0f) ? oct_wrap : -oct_wrap)
    );
    uint qx12 = uint(mad(2047.5f, oct_f.x, 2047.5f));
    uint qy12 = uint(mad(2047.5f, oct_f.y, 2047.5f));
    uint pack24 = (qy12 << 12) | qx12;
    // Exact 3-byte mask roundtrip matching L2981-L3007
    uint b0_n = pack24 & 255u;
    uint b1_n = (pack24 >> 8) & 255u;
    uint b2_n = (pack24 >> 16) & 255u;
    uint rpack = b0_n | (b1_n << 8) | (b2_n << 16);
    float2 oct_rt = mad(float2(rpack & 4095u, (rpack >> 12) & 4095u), 0.000488400517f, -1.0f);
    float3 dec_rt_n = dec_oct_unit(oct_rt);
    float3 n_unorm = mad(dec_rt_n, 0.5f, 0.5f);

    // Metallic / dielectric F0 & diffuse albedo split (L3019-L3126)
    float max_alb = max(max(acc_albedo.x, acc_albedo.y), acc_albedo.z);
    float inv_mr = rcp(metal_rng.y - metal_rng.x);
    if ((asuint(inv_mr) & 0x7FFFFFFFu) == 0x7F800000u)
    {
        inv_mr = asfloat(asuint(inv_mr) & 0x7FFFFFFFu);
    }
    float metal_t = saturate((max_alb - metal_rng.x) * inv_mr);
    float dielec_f = saturate(1.0f - acc_metal);
    float3 diff_lin = acc_albedo * dielec_f;
    float3 f0_base = mad(-0.0416000001f, metal_t, float3(1.0f, 1.0f, 1.0f));
    float3 f0_arg = float3(
        mad(acc_metal, -mad(-0.0416000001f, metal_t, acc_albedo.x), f0_base.x),
        mad(acc_metal, -mad(-0.0416000001f, metal_t, acc_albedo.y), f0_base.y),
        mad(acc_metal, -mad(-0.0416000001f, metal_t, acc_albedo.z), f0_base.z)
    );
    float3 spec_out = sqrt(1.0f - sqrt(f0_arg));

    float3 srgb_out = float3(
        lin_to_srgb_ch(diff_lin.x),
        lin_to_srgb_ch(diff_lin.y),
        lin_to_srgb_ch(diff_lin.z)
    );

    // -----------------------------------------------------------------------
    // 6 GBuffer RMW Output Writes (t1[11], t1[10], t1[7], t1[8], t1[6], t1[9])
    // -----------------------------------------------------------------------
    gbuf0_tex[uint2(px, py)] = float4(srgb_out, gb0.w);

    float4 gb10 = gbuf10_tex[uint2(px, py)];
    gbuf10_tex[uint2(px, py)] = float4(mad(smooth_out - gb10.x, alpha_rm, gb10.x), gb10.yzw);

    RWTexture2D<float4> gbuf7_tex = ResourceDescriptorHeap[rage_table_view_slot(t1, 7u, RAGE_NULL_UAV_TEX2D)];
    float4 gb7 = gbuf7_tex[uint2(px, py)];
    gbuf7_tex[uint2(px, py)] = float4(mad(spec_out - gb7.xyz, alpha_alb, gb7.xyz), gb7.w);

    RWTexture2D<float4> gbuf8_tex = ResourceDescriptorHeap[rage_table_view_slot(t1, 8u, RAGE_NULL_UAV_TEX2D)];
    float4 gb8 = gbuf8_tex[uint2(px, py)];
    float wet_scale = env_cb.Load<float>(308u);
    float wet_s = mad(gb8.x, 2.0f, -1.0f);
    float wet_val = (2.87952089f * abs(wet_s)) * wet_s;
    float wet_att = mat_special ? 0.0f : (1.0f - wear_w);
    float wet_num = mad(wet_val, wet_scale, -(wet_scale * wet_val) * wet_att);
    float wet_div = (wet_num == 0.0f) ? 0.0f : (wet_num * rcp(2.87952089f * wet_scale));
    float wet_signed = asfloat((asuint(wet_div) & 0x80000000u) | (asuint(sqrt(abs(wet_div))) & 0x7FFFFFFFu));
    gbuf8_tex[uint2(px, py)] = float4(saturate(mad(wet_signed, 0.5f, 0.5f)), gb8.yzw);

    RWTexture2D<float4> gbuf6_tex = ResourceDescriptorHeap[rage_table_view_slot(t1, 6u, RAGE_NULL_UAV_TEX2D)];
    float4 gb6 = gbuf6_tex[uint2(px, py)];
    gbuf6_tex[uint2(px, py)] = float4(mad(n_unorm - gb6.xyz, alpha_n, gb6.xyz), gb6.w * (1.0f - alpha_n));

    RWTexture2D<float4> gbuf9_tex = ResourceDescriptorHeap[rage_table_view_slot(t1, 9u, RAGE_NULL_UAV_TEX2D)];
    float4 gb9 = gbuf9_tex[uint2(px, py)];
    gbuf9_tex[uint2(px, py)] = float4(
        mad(alpha_rm, -gb9.x, gb9.x),
        mad(alpha_rm, -gb9.y, gb9.y),
        mad(alpha_rm, -gb9.z, gb9.z),
        gb9.w * (1.0f - alpha_rm)
    );
}
