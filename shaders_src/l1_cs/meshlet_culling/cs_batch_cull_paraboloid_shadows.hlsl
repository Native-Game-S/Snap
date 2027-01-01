// Clean-room SM 6.6 HLSL implementation of:
//   meshlet_culling:CS_BatchCullMeshlets_ParaboloidShadows_445ed429_Wrapped      (ef64f7cec8c32f42068118e45d63b1f0)
//   meshlet_culling:CS_BatchCullMeshlets_ParaboloidShadows_Prev_445ed429_Wrapped (ca2dfbd3c420fdc9b2c50bf3e95ec223)
//   (Both Oracle keys are 100% bit-identical; UD=8, [numthreads(64,1,1)], static_samplers=inherit_oracle)
//
// Key optimizations vs Xbox-translated Oracle (38 VGPR / 96 SGPR / 75 KB ISA / 9,143 VALU / 9,607 SALU / 256 IMG):
//   1. Collapsed 16x tail-cloned CFG (4x 12-plane loop, 8x frustum-4plane, 16x Hi-Z projection) into
//      single sequential short-circuiting culling pipeline (~90% ISA size reduction -> zero I-cache thrashing).
//   2. Replaced 48-register preloaded plane array + 63-case VGPR select ladder with direct bounded loop
//      loading planes from cb_batch[260 + i*16] only when plane culling is active.
//   3. Collapsed 64x GetDimensions + 256x textureLoad Hi-Z quad pyramid into 1 GetDimensions + exact
//      min(td.x,4) x min(td.y,4) loop (eliminating masked-out texel fetches on small meshlets).
//   4. Unified early-out & final append into a single wave-coalesced atomic append (WaveActiveCountBits +
//      WaveIsFirstLane InterlockedAdd + WavePrefixCountBits): up to 64x reduction in global atomic contention
//      on Wave64 (RDNA4) and zero atomics on fully culled workgroups.

#include "rage_abi.hlsli"
#include "rage_wave.hlsli"

static inline float mc_mul_z(float a, float b)
{
    return (a == 0.0f) ? 0.0f : (a * b);
}

static inline float3 mc_normalize_safe(float3 v)
{
    float rlen = rsqrt(dot(v, v));
    return float3(mc_mul_z(v.x, rlen), mc_mul_z(v.y, rlen), mc_mul_z(v.z, rlen));
}

static inline bool mc_test_frustum_plane(float3 vc, float4 p, float neg_r)
{
    float rlen = rsqrt(dot(p, p));
    float3 pn = float3(mc_mul_z(p.x, rlen), mc_mul_z(p.y, rlen), mc_mul_z(p.z, rlen));
    float d = mad(vc.z, pn.z, mad(rlen, p.w, mad(vc.x, pn.x, mc_mul_z(vc.y, pn.y))));
    return d >= neg_r;
}

static inline void mc_load_mat34(ByteAddressBuffer buf, uint byte_off,
                                 out float3 ax, out float3 ay, out float3 az, out float3 tr)
{
    float4 r0 = asfloat(buf.Load4(byte_off));
    float4 r1 = asfloat(buf.Load4(byte_off + 16u));
    float4 r2 = asfloat(buf.Load4(byte_off + 32u));
    ax = r0.xyz;
    ay = r1.xyz;
    az = r2.xyz;
    tr = float3(r0.w, r1.w, r2.w);
}

RAGE_CS_WAVESIZE_64_ONLY
[numthreads(64, 1, 1)]
void CS_BatchCullMeshlets_ParaboloidShadows(uint3 gid : SV_GroupID, uint gidx : SV_GroupIndex)
{
    const uint ud0   = g_rage_table_base_bytes.x;
    const uint ud1_x = g_rage_inline_0.x;
    const uint ud1_y = g_rage_inline_0.y;

    // 1. Coalesced descriptor handles (all uniform across workgroup)
    ByteAddressBuffer cb_0     = rage_raw_srv(ud0, 0u); // ud0 + 0
    ByteAddressBuffer cb_batch = rage_raw_srv(ud0, 1u); // ud0 + 32
    ByteAddressBuffer buf_inst = ResourceDescriptorHeap[
        rage_bindless_view_slot(ud1_y & 0x07FFFFFFu, RAGE_NULL_SRV_RAW_BUF)];

    // 2. Load 24-byte batch record (workgroup-uniform)
    const uint  rec_off = cb_batch.Load(0u) + gid.x * 24u;
    const uint2 r01     = buf_inst.Load2(rec_off);
    const uint  w2      = buf_inst.Load(rec_off + 8u);
    const uint2 r34     = buf_inst.Load2(rec_off + 12u);

    const uint w0 = r01.x;
    const uint w1 = r01.y;
    const uint w3 = r34.x;
    const uint w4 = r34.y;

    const bool is_static = (asint(w4) > -1);

    uint ind_mask = 0u;
    uint ind_stride = 0u;
    uint bone_map_off = 0u;
    uint bone_base_idx = 0u;
    if (!is_static)
    {
        const uint w5 = buf_inst.Load(rec_off + 20u);
        ind_mask      = w2 >> 24;
        bone_map_off  = (w5 << 4) & 0x0FFFFFF0u;
        bone_base_idx = ((w5 >> 24) << 8) | (w2 >> 24);
    }
    else
    {
        ind_stride = (w2 >> 22) & 252u;
        const uint sh = (~(w2 >> 27)) & 24u;
        ind_mask = 0xFFFFFFFFu >> sh;
    }

    const uint mesh_slot     = w0 & 0xFFFFFFu;
    const uint cull_mask     = w0 >> 24;
    const uint mat_ref       = w1 & 0xFFFFFFu;
    const uint mat_mode      = (w1 >> 30) & 1u;
    const uint mat_has_sec   = (w1 >> 30) & 2u;
    const uint mat_stride    = (w1 >> 22) & 252u;
    const uint aux_off       = (w2 << 4) & 0x0FFFFFF0u;
    const uint draw_idx      = w3 >> 16;
    const uint first_meshlet = w3 & 0xFFFFu;
    const uint out_base      = w4 & 0xFFFFFu;
    const uint out_bucket    = (w4 >> 20) & 1023u;

    // 3. Load workgroup-uniform world transform (mat34V: basis axes ax, ay, az + translation tr)
    float3 ax, ay, az, tr;
    if (mat_mode == 0u)
    {
        const uint mat_off = cb_batch.Load(4u) + mat_ref * 48u;
        mc_load_mat34(buf_inst, mat_off, ax, ay, az, tr);
    }
    else
    {
        uint inst_idx = draw_idx;
        if (ind_stride != 0u)
        {
            inst_idx = buf_inst.Load(aux_off + draw_idx * ind_stride) & ind_mask;
        }
        const uint mat_off = (mat_ref << 4) + inst_idx * mat_stride;
        mc_load_mat34(buf_inst, mat_off, ax, ay, az, tr);

        const uint4  cam_sec_u = cb_batch.Load4(204u);
        const float3 cam_off   = asfloat(cam_sec_u.xyz);
        const int    cam_sx    = asint(cam_sec_u.w << 16) >> 16;
        const int    cam_sy    = asint(cam_sec_u.w) >> 16;

        const float raw_tx = tr.x;
        const float raw_ty = tr.y;
        float tx = raw_tx - cam_off.x;
        float ty = raw_ty - cam_off.y;
        const float tz = tr.z - cam_off.z;

        if (mat_has_sec != 0u)
        {
            const uint obj_sec = buf_inst.Load(mat_off + 100u);
            const int  obj_sx  = asint(obj_sec << 16) >> 16;
            const int  obj_sy  = asint(obj_sec) >> 16;
            tx += float((obj_sx - cam_sx) << 5);
            ty += float((obj_sy - cam_sy) << 5);
        }
        else
        {
            const float sx = trunc(raw_tx * 0.03125f);
            const float sy = trunc(raw_ty * 0.03125f);
            tx = mad(32.0f, sx - float(cam_sx), mad(-32.0f, sx, tx));
            ty = mad(32.0f, sy - float(cam_sy), mad(-32.0f, sy, ty));
        }
        tr = float3(tx, ty, tz);
    }

    // 4. Per-lane meshlet bounds check
    ByteAddressBuffer buf_mesh = ResourceDescriptorHeap[
        rage_bindless_view_slot(mesh_slot, RAGE_NULL_SRV_RAW_BUF)];
    const uint meshlet_idx   = first_meshlet + gidx;
    const uint meshlet_count = buf_mesh.Load(0u) & 0x1FFFFu;

    bool visible = false;
    if (meshlet_idx < meshlet_count)
    {
        const uint m_off = 12u + (meshlet_idx << 4);
        const uint w0_m  = buf_mesh.Load(m_off);

        // 5. Optional skinned per-meshlet bone transform
        bool force_visible = false;
        if (!is_static)
        {
            const uint3 hdr = buf_mesh.Load3(0u);
            int bone_idx;
            if ((hdr.x & 0x20000000u) != 0u)
            {
                bone_idx = int((hdr.x >> 17) & 4095u);
            }
            else
            {
                const uint tbl_off = (12u | ((hdr.x << 4) & 0x1FFFF0u)) + (hdr.z << 1) + (hdr.y << 2);
                const uint byte_pos = tbl_off + (meshlet_idx << 1);
                const uint word = buf_mesh.Load(byte_pos & ~3u);
                bone_idx = (((byte_pos >> 1) & 1u) != 0u) ? (asint(word) >> 16) : (asint(word << 16) >> 16);
            }

            if (bone_idx < 0)
            {
                // Multi-bone skinned meshlet: conservatively keep without culling
                force_visible = true;
            }
            else
            {
                uint b_slot = uint(bone_idx);
                if (bone_map_off != 0u && bone_map_off != 0xFFFFFFFFu)
                {
                    const uint bi = bone_base_idx + b_slot;
                    const uint bit = 1u << (bi & 15u);
                    const uint hi = bi & 0xFFFFF000u;
                    const uint entry = buf_inst.Load(bone_map_off + ((bi >> 2) & 1020u));
                    const uint mask16 = entry & 0xFFFFu;
                    const uint base16 = entry >> 16;
                    b_slot = ((mask16 & bit) != 0u)
                        ? (hi | (base16 + countbits(mask16 & (bit - 1u)) + 1u))
                        : hi;
                }

                const uint bone_off = aux_off + b_slot * 48u;
                const float4 b0 = asfloat(buf_inst.Load4(bone_off));
                const float4 b1 = asfloat(buf_inst.Load4(bone_off + 16u));
                const float4 b2 = asfloat(buf_inst.Load4(bone_off + 32u));

                const float3 nax = mad(b2.x, az, mad(b1.x, ay, b0.x * ax));
                const float3 nay = mad(b2.y, az, mad(b1.y, ay, b0.y * ax));
                const float3 naz = mad(b2.z, az, mad(b1.z, ay, b0.z * ax));
                const float3 ntr = mad(b2.w, az, mad(b1.w, ay, b0.w * ax)) + tr;
                ax = nax; ay = nay; az = naz; tr = ntr;
            }
        }

        if (force_visible)
        {
            visible = true;
        }
        else
        {
            const float4 sphere_cull   = asfloat(cb_batch.Load4(244u));
            const bool   en_sphere     = (((ud1_x >> 28) & 1u) != 0u) && (sphere_cull.w > 0.0f);
            const bool   en_planes     = ((ud1_x & 0x08000000u) != 0u);
            const bool   no_cull       = ((cull_mask & 7u) == 0u) && !en_planes && !en_sphere;

            if (no_cull)
            {
                visible = true;
            }
            else
            {
                // 6. Unpack meshlet bounding sphere & normal cone
                const uint2 m_sc = buf_mesh.Load2(m_off + 8u);
                const uint  exp_s = (7u + (m_sc.x >> 28)) & 31u;
                const float half_ext = float(1u << exp_s);
                const float step_s   = asfloat(0x3a000801u) * half_ext;

                const float3 local_c = mad(step_s, float3(
                    float(m_sc.x & 4095u),
                    float((m_sc.x >> 12) & 4095u),
                    float(m_sc.y & 4095u)), -half_ext);

                const float3 world_c = mad(local_c.z, az, mad(local_c.y, ay, local_c.x * ax)) + tr;
                const float  max_scale = max(max(length(ax), length(ay)), length(az));
                const float  radius = max_scale * f16tof32(w0_m >> 16);

                bool vis = true;

                // Stage 1: Backface normal-cone culling
                if (((cull_mask & 1u) != 0u) && ((m_sc.y >> 14) != 0u))
                {
                    const float kS6 = asfloat(0x3d020821u); // 2.0f / 63.0f
                    const float ox = mad(kS6, float((m_sc.y >> 14) & 63u), -1.0f);
                    const float oy = mad(kS6, float((m_sc.y >> 20) & 63u), -1.0f);
                    const float cz = (1.0f - abs(ox)) - abs(oy);
                    const float t  = saturate(-cz);
                    const float cx = ox + ((ox >= 0.0f) ? -t : t);
                    const float cy = oy + ((oy >= 0.0f) ? -t : t);
                    const float3 cone_l = mc_normalize_safe(float3(cx, cy, cz));
                    const float  cone_cut = mad(kS6, float(m_sc.y >> 26), -1.0f);

                    const float3 cone_w = mc_normalize_safe(
                        mad(cone_l.z, az, mad(cone_l.y, ay, cone_l.x * ax)));

                    if ((cull_mask & 8u) != 0u)
                    {
                        const float3 odir = asfloat(cb_batch.Load3(220u));
                        const float  d = mad(odir.z, cone_w.z, mad(odir.x, cone_w.x, mc_mul_z(odir.y, cone_w.y)));
                        vis = (d > cone_cut);
                    }
                    else
                    {
                        const float3 v = world_c - asfloat(cb_batch.Load3(232u));
                        const float  d = mad(v.z, cone_w.z, mad(v.x, cone_w.x, mc_mul_z(v.y, cone_w.y)));
                        vis = (d < mad(cone_cut, -length(v), radius));
                    }
                }

                // Stage 2: Paraboloid / bounding-sphere range culling
                if (vis && en_sphere)
                {
                    vis = (length(world_c - sphere_cull.xyz) < abs(sphere_cull.w + radius));
                }

                // Stage 3: Up to 12 general clip planes (direct indexed loads, zero 63-case VGPR mux)
                if (vis && en_planes)
                {
                    if (!(radius > 0.0f))
                    {
                        vis = false;
                    }
                    else
                    {
                        const uint num_planes = min(cb_batch.Load(452u), 12u);
                        const float neg_r = -radius;
                        [loop]
                        for (uint pi = 0u; pi < num_planes; ++pi)
                        {
                            const float4 pl = asfloat(cb_batch.Load4(260u + (pi << 4)));
                            const float  dist = mad(pl.x, world_c.x, mad(pl.y, world_c.y, mad(pl.z, world_c.z, pl.w)));
                            if (!(dist >= neg_r))
                            {
                                vis = false;
                                break;
                            }
                        }
                    }
                }

                // Stage 4: 4-plane view-projection frustum culling
                if (vis && ((cull_mask & 2u) != 0u))
                {
                    if (!(radius > 0.0f))
                    {
                        vis = false;
                    }
                    else
                    {
                        const float3 v0 = asfloat(cb_batch.Load3(12u));
                        const float3 v1 = asfloat(cb_batch.Load3(28u));
                        const float3 v2 = asfloat(cb_batch.Load3(44u));
                        const float3 v3 = asfloat(cb_batch.Load3(60u));
                        const float3 vc = mad(world_c.z, v2, mad(world_c.y, v1, world_c.x * v0)) + v3;

                        const float2 p76  = asfloat(cb_batch.Load2(76u));
                        const float3 p88  = asfloat(cb_batch.Load3(88u));
                        const float3 p104 = asfloat(cb_batch.Load3(104u));
                        const float3 p120 = asfloat(cb_batch.Load3(120u));
                        const float  p136 = asfloat(cb_batch.Load(136u));

                        const float4 col_w = float4(p88.x, p104.x, p120.x, p136);
                        const float4 col_x = float4(p76.x, p88.y,  p104.y, p120.y);
                        const float4 col_y = float4(p76.y, p88.z,  p104.z, p120.z);
                        const float  neg_r = -radius;

                        vis = mc_test_frustum_plane(vc, col_w + col_x, neg_r)
                           && mc_test_frustum_plane(vc, col_w - col_x, neg_r)
                           && mc_test_frustum_plane(vc, col_w - col_y, neg_r)
                           && mc_test_frustum_plane(vc, col_w + col_y, neg_r);
                    }
                }

                // Stage 5: 8-corner AABB projection + Hi-Z occlusion (1 GetDimensions, compact <=4x4 loop)
                if (vis && ((cull_mask & 4u) != 0u))
                {
                    const float4 vp0 = asfloat(cb_batch.Load4(140u));
                    const float4 vp1 = asfloat(cb_batch.Load4(156u));
                    const float4 vp2 = asfloat(cb_batch.Load4(172u));
                    const float4 vp3 = asfloat(cb_batch.Load4(188u));

                    const float3 bmin = world_c - radius;
                    const float3 bmax = world_c + radius;

                    // Precompute base clip = bmin.x*vp0 + bmin.y*vp1 + bmin.z*vp2 + vp3 and delta vectors
                    const float4 c000 = mad(bmin.z, vp2, mad(bmin.y, vp1, mad(bmin.x, vp0, vp3)));
                    const float4 dxv  = (bmax.x - bmin.x) * vp0;
                    const float4 dyv  = (bmax.y - bmin.y) * vp1;
                    const float4 dzv  = (bmax.z - bmin.z) * vp2;

                    float max_z = -1.0f;
                    float ndc_x_min = 1.0f,  ndc_x_max = -1.0f;
                    float ndc_y_min = 1.0f,  ndc_y_max = -1.0f;

                    [unroll]
                    for (uint ci = 0u; ci < 8u; ++ci)
                    {
                        float4 c = c000;
                        if ((ci & 1u) != 0u) c += dxv;
                        if ((ci & 2u) != 0u) c += dyv;
                        if ((ci & 4u) != 0u) c += dzv;
                        const float inv_w = rcp(c.w);
                        const float cz = (c.z <= c.w) ? mc_mul_z(c.z, inv_w) : 1.0f;
                        max_z = max(max_z, cz);
                        const float cx = mc_mul_z(c.x, inv_w);
                        const float cy = mc_mul_z(c.y, inv_w);
                        ndc_x_min = min(ndc_x_min, cx);
                        ndc_x_max = max(ndc_x_max, cx);
                        ndc_y_min = min(ndc_y_min, cy);
                        ndc_y_max = max(ndc_y_max, cy);
                    }

                    if (max_z < 1.0f)
                    {
                        const float2 hiz_size = asfloat(cb_0.Load2(68u));
                        const float2 hiz_dim  = exp2(floor(log2(hiz_size * 0.5f)));

                        const float u_min = mad(ndc_x_min,  0.5f, 0.5f);
                        const float u_max = mad(ndc_x_max,  0.5f, 0.5f);
                        const float v_min = mad(ndc_y_max, -0.5f, 0.5f);
                        const float v_max = mad(ndc_y_min, -0.5f, 0.5f);

                        const float px0 = floor(mc_mul_z(u_min, hiz_dim.x));
                        const float px1 = ceil( mc_mul_z(u_max, hiz_dim.x));
                        const float py0 = floor(mc_mul_z(v_min, hiz_dim.y));
                        const float py1 = ceil( mc_mul_z(v_max, hiz_dim.y));

                        const float span   = max(px1 - px0, py1 - py0);
                        const float mip_hi = max(0.0f, ceil(log2(span)) - 1.0f);
                        float mip_f = max(0.0f, mip_hi - 1.0f);
                        float sc    = exp2(-mip_f);

                        int2 t0 = int2(int(floor(px0 * sc)), int(floor(py0 * sc)));
                        int2 td = int2(int(ceil(px1 * sc)),  int(ceil(py1 * sc))) - t0;

                        if (td.x > 4 || td.y > 4)
                        {
                            mip_f = mip_hi;
                            sc = exp2(-mip_hi);
                            t0 = int2(int(floor(px0 * sc)), int(floor(py0 * sc)));
                            td = int2(int(ceil(px1 * sc)),  int(ceil(py1 * sc))) - t0;
                        }

                        float min_z = 1.0f;
                        if (td.x > 0 && td.y > 0)
                        {
                            const float2 mip_dim_f = floor(float2(mc_mul_z(sc, hiz_dim.x), mc_mul_z(sc, hiz_dim.y)));
                            const float  u0 = mc_mul_z(float(t0.x) + 0.5f, rcp(mip_dim_f.x));
                            const float  v0 = mc_mul_z(float(t0.y) + 0.5f, rcp(mip_dim_f.y));

                            const uint mip_u = uint(round(max(mip_f, 0.0f)));
                            Texture2D<float4> tex_hiz = ResourceDescriptorHeap[
                                rage_table_view_slot(ud0, 2u, RAGE_NULL_SRV_TEX2D)]; // ud0 + 64
                            uint tw, th, tlevels;
                            tex_hiz.GetDimensions(mip_u, tw, th, tlevels);

                            const float base_x = floor(u0 * float(tw) - 0.5f);
                            const float base_y = floor(v0 * float(th) - 0.5f);
                            const float max_tx = float(tw) - 1.0f;
                            const float max_ty = float(th) - 1.0f;

                            const int nx = min(td.x, 4);
                            const int ny = min(td.y, 4);

                            [loop]
                            for (int dy = 0; dy < ny; ++dy)
                            {
                                const int ty = int(min(max(base_y + float(dy), 0.0f), max_ty));
                                [loop]
                                for (int dx = 0; dx < nx; ++dx)
                                {
                                    const int tx = int(min(max(base_x + float(dx), 0.0f), max_tx));
                                    min_z = min(min_z, tex_hiz.Load(int3(tx, ty, int(mip_u))).x);
                                }
                            }
                        }
                        vis = (max_z >= min_z);
                    }
                }

                visible = vis;
            }
        }
    }

    // 7. Wave-coalesced single-atomic append (1 atomic/wave vs up to 64/wave; 0 on culled groups)
    const uint wave_cnt = WaveActiveCountBits(visible);
    if (wave_cnt != 0u)
    {
        RWByteAddressBuffer uav_cnt = rage_raw_uav(ud0, 4u); // ud0 + 128
        RWBuffer<float4>    uav_out = ResourceDescriptorHeap[
            rage_table_view_slot(ud0, 3u, RAGE_NULL_UAV_TYPED_BUF)]; // ud0 + 96

        const uint atomic_off = out_bucket * (ud1_x & 0x03FFFFFFu);
        uint wave_base = 0u;
        if (WaveIsFirstLane())
        {
            uav_cnt.InterlockedAdd(atomic_off, wave_cnt, wave_base);
        }
        wave_base = WaveReadLaneFirst(wave_base);

        if (visible)
        {
            const uint lane_slot = out_base + wave_base + WavePrefixCountBits(visible);
            const float fval = asfloat((draw_idx << 16) | meshlet_idx);
            uav_out[lane_slot] = fval.xxxx;
        }
    }
}
