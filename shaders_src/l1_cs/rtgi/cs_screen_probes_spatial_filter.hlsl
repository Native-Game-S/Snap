// Clean-room HLSL implementation of indirect_diffuse_lighting:CS_ScreenProbes_RadianceSpatialFilter
// Key: 7238682add31... (indirect_diffuse_lighting:CS_ScreenProbes_RadianceSpatialFilter_bd3e0c64_Wrapped)
//
// Algorithm (1 threadgroup = 8x8 octahedral probe tile, SV_GroupID.x = probe_idx):
//   1. Unpack probe pixel position, linear depth, and 8-bit normal; early-out if depth < 0.
//   2. Decode this thread's equal-area octahedral direction into probe-local & world space.
//   3. Pass 1 (Temporal Reprojection): search 2x2 reprojected previous-frame probe cells across
//      depth layers, weighting by screen-space distance, relative depth, and parallax-corrected
//      ray angle, accumulating history radiance, irradiance, frame count, and surface age.
//   4. Pass 2 (Spatial Filtering): filter neighboring current-frame probes in [-R..+R]^2 (R=2 main,
//      R=1 adaptive overflow) with depth, distance, and parallax-angle weights plus tonemapped
//      energy weighting; also accumulate irradiance moments.
//   5. Pass 3 (3x3 Local Octahedral Moments): gather 3x3 same-probe texels for mean/std clamping.
//   6. Pass 4 (Temporal Clamp, Firefly/Variance Disocclusion, Pack & Store): clamp history in
//      soft-sqrt domain, track per-probe disocclusion ratio via LDS atomics, output filtered
//      radiance (RGB9E5 or FP16), and on thread (0,0) write updated irradiance, metadata, and
//      effective history frame count.

#include "rage_abi.hlsli"

SamplerState g_linear_clamp : register(s0, space0);

groupshared uint gs_disocc_accum[2]; // [0] = total weight (2047/thread), [1] = disoccluded weight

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

static inline RWBuffer<float4> rage_rwtbuf_f4(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_UAV_TYPED_BUF)];
}

static inline float dot3_mad(float3 a, float3 b)
{
    return mad(a.z, b.z, mad(a.y, b.y, a.x * b.x));
}

static inline float3 decode_probe_normal8(uint packed)
{
    float3 n = float3(
        float(packed & 255u),
        float((packed >> 8) & 255u),
        float((packed >> 16) & 255u));
    n = mad(n, 0.007843137718737125f, -1.0f);
    float inv_len = rsqrt(dot3_mad(n, n));
    return float3(
        (n.x == 0.0f) ? 0.0f : (n.x * inv_len),
        (n.y == 0.0f) ? 0.0f : (n.y * inv_len),
        (n.z == 0.0f) ? 0.0f : (n.z * inv_len));
}

// Duff et al. orthonormal basis around unit normal N (matching RAGE convention)
static inline void build_probe_onb(float3 n, out float3 b1, out float3 b2)
{
    float s = (n.z >= 0.0f) ? 1.0f : -1.0f;
    float inv_a = rcp(n.z + s);
    float nx_a = (n.x == 0.0f) ? 0.0f : (n.x * inv_a);
    float ny_a = (n.y == 0.0f) ? 0.0f : (n.y * inv_a);
    float nxy_a = (n.x == 0.0f) ? 0.0f : (n.x * ny_a);
    b1 = float3(mad(nx_a, n.x * s, -1.0f), s * nxy_a, n.x * s);
    b2 = float3(nxy_a, mad(ny_a, n.y, -s), n.y);
}

static inline float3 world_to_probe_local(float3 n, float3 b1, float3 b2, float3 dir)
{
    return float3(dot3_mad(b1, dir), dot3_mad(b2, dir), dot3_mad(n, dir));
}

// Equal-area octahedral hemisphere encode -> [-1, 1]^2 (matches exact RAGE polynomial)
static inline float2 encode_equal_area_oct(float3 d)
{
    float ax = abs(d.x);
    float ay = abs(d.y);
    float az = abs(d.z);
    float mx = max(ax, ay);
    float mn = min(ax, ay);
    float t = mn * rcp(mx + 5.421010862427522e-20f);

    float p = mad(t, -0.02513909712433815f, 0.04190388321876526f);
    p = mad(p, t, 0.08817707002162933f);
    p = mad(p, t, -0.24733373522758484f);
    p = mad(p, t, 0.006157201714813709f);
    p = mad(p, t, 0.6362265348434448f);
    float phi = (ax < ay)
        ? mad(-p, t, 0.9999959468841553f)
        : mad( p, t, 4.067585450684419e-06f);

    float r = sqrt(1.0f - az);
    float u = mad(-r, phi, r);
    float v = (phi == 0.0f) ? 0.0f : (phi * r);
    if (d.z < 0.0f)
    {
        float ou = 1.0f - v;
        float ov = 1.0f - u;
        u = ou;
        v = ov;
    }
    uint sx = asuint(d.x) & 0x80000000u;
    uint sy = asuint(d.y) & 0x80000000u;
    float fu = asfloat(asuint(u) ^ sx);
    float fv = asfloat(asuint(v) ^ sy);
    return float2(fu + fv, fu - fv);
}

static inline float3 unpack_rgb9e5(uint packed)
{
    float scale = exp2(float(int(packed >> 27) - 24));
    float3 m = float3(
        float(packed & 511u),
        float((packed >> 9) & 511u),
        float((packed >> 18) & 511u));
    return m * scale;
}

static inline uint pack_rgb9e5(float3 rgb)
{
    float3 c = clamp(rgb, 0.0f, 65408.0f);
    float max_c = max(1.52587890625e-05f, max(c.r, max(c.g, c.b)));
    uint exp_bits = (asuint(max_c) + 125845504u) & 2139095040u;
    float bias = asfloat(exp_bits);
    uint rm = asuint(bias + c.r) & 511u;
    uint gm = asuint(bias + c.g);
    uint bm = asuint(bias + c.b);
    uint shared_e = (exp_bits << 4) + 268435456u;
    return shared_e | (bm << 18) | (gm << 9) | rm;
}

static inline float luma_rec709(float3 c)
{
    return dot3_mad(c, float3(0.21250000596046448f, 0.715399980545044f, 0.07209999859333038f));
}

static inline float3 reconstruct_pos(float3 rx, float3 ry, float3 rz, float2 uv, float lin_z)
{
    float ndc_x = mad(uv.x, 2.0f, -1.0f);
    float ndc_y = mad(uv.y, -2.0f, 1.0f);
    float3 ray = float3(
        mad(rx.x, ndc_x, mad(rx.y, ndc_y, rx.z)),
        mad(ry.x, ndc_x, mad(ry.y, ndc_y, ry.z)),
        mad(rz.x, ndc_x, mad(rz.y, ndc_y, rz.z)));
    return ray * lin_z;
}

static inline float soft_compress(float x)
{
    return (x > 1.0f) ? sqrt(x) : x;
}

static inline float3 soft_compress3(float3 v)
{
    return float3(soft_compress(v.x), soft_compress(v.y), soft_compress(v.z));
}

static inline float3 soft_uncompress3(float3 v)
{
    return float3(
        (v.x > 1.0f) ? (v.x * v.x) : v.x,
        (v.y > 1.0f) ? (v.y * v.y) : v.y,
        (v.z > 1.0f) ? (v.z * v.z) : v.z);
}

[numthreads(8, 8, 1)]
void CS_ScreenProbes_RadianceSpatialFilter(
    uint3 gid3 : SV_GroupID,
    uint3 tid3 : SV_GroupThreadID)
{
    const uint probe_idx = gid3.x;
    const uint t0 = g_rage_table_base_bytes.x;
    const uint t1 = g_rage_table_base_bytes.y;

    ByteAddressBuffer curr_probes_buf = rage_raw_srv(t0, 35u);
    uint3 probe_raw = curr_probes_buf.Load3(probe_idx * 12u);
    float curr_z = asfloat(probe_raw.y);
    if (curr_z < 0.0f)
        return;

    const uint oct_x = tid3.x;
    const uint oct_y = tid3.y;
    const uint px = probe_raw.x & 8191u;
    const uint py = (probe_raw.x >> 13) & 8191u;
    const uint curr_flags = probe_raw.x >> 26;

    // Decode probe normal and construct orthonormal tangent frame
    float3 curr_N = decode_probe_normal8(probe_raw.z);
    float3 curr_b1, curr_b2;
    build_probe_onb(curr_N, curr_b1, curr_b2);

    // Load camera reconstruction matrix and screen inv-res
    ByteAddressBuffer cb_cam = rage_raw_srv(t1, 3u);
    float3 cam_rx = cb_cam.Load<float3>(16u);
    float3 cam_ry = cb_cam.Load<float3>(28u);
    float3 cam_rz = cb_cam.Load<float3>(40u);
    float2 inv_res = cb_cam.Load<float2>(76u);

    float2 curr_uv = (float2(float(px), float(py)) + 0.5f) * inv_res;
    float3 curr_pos = reconstruct_pos(cam_rx, cam_ry, cam_rz, curr_uv, curr_z);

    // Decode this thread's equal-area octahedral ray direction
    float ou = mad(0.25f, float(oct_x) + 0.5f, -1.0f);
    float ov = mad(0.25f, float(oct_y) + 0.5f, -1.0f);
    float da = (ou + ov) * 0.5f;
    float db = (ou - ov) * 0.5f;
    float dd = 1.0f - abs(da) - abs(db);
    float rr = 1.0f - abs(dd);
    float phi = (rr != 0.0f) ? (0.7853981852531433f * mad(abs(db) - abs(da), rcp(rr), 1.0f)) : 0.0f;
    float r_xy = (rr == 0.0f) ? 0.0f : (sqrt(mad(-rr, rr, 2.0f)) * rr);
    float lz_mag = abs(mad(-rr, rr, 1.0f));
    float lz = (dd < 0.0f) ? -lz_mag : lz_mag;
    float c_phi = cos(phi);
    float s_phi = sin(phi);
    float lx = ((da < 0.0f) ? -abs(c_phi) : abs(c_phi)) * r_xy;
    float ly = ((db < 0.0f) ? -abs(s_phi) : abs(s_phi)) * r_xy;
    float3 world_dir = mad(lz, curr_N, mad(ly, curr_b2, lx * curr_b1));

    // Load grid & spatial filter parameters
    ByteAddressBuffer cb_grid = rage_raw_srv(t0, 28u);
    uint3 grid_info = cb_grid.Load3(1796u);
    uint grid_w = grid_info.x;
    uint grid_h = grid_info.y;
    uint probe_spacing = grid_info.z;
    float2 inv_atlas_res = cb_grid.Load<float2>(1812u);

    ByteAddressBuffer cb_sp = rage_raw_srv(t1, 16u);
    float tonemap_k       = cb_sp.Load<float>(84u);
    float min_reproj_cos  = cb_sp.Load<float>(112u);
    float prev_z_bias     = cb_sp.Load<float>(268u);
    float3 prev_cam_rx    = cb_sp.Load<float3>(336u);
    float3 prev_cam_ry    = cb_sp.Load<float3>(352u);
    float3 prev_cam_rz    = cb_sp.Load<float3>(368u);
    int   max_layers      = cb_sp.Load<int>(500u);

    const uint atlas_base_x = (probe_idx << 3) & 2040u;
    const uint atlas_base_y = (probe_idx >> 5) & 134217720u;
    const uint atlas_x = atlas_base_x | oct_x;
    const uint atlas_y = atlas_base_y + oct_y;

    float2 vel = rage_tex2d_f4(t0, 65u).Load(int3(int(px), int(py), 0)).xy;
    Texture2D<float4> curr_hitdist_tex = rage_tex2d_f4(t1, 6u);
    float curr_hitdist = curr_hitdist_tex.Load(int3(int(atlas_x), int(atlas_y), 0)).x;
    Texture2D<float4> exposure_tex = rage_tex2d_f4(t0, 80u);
    float scene_exposure = exposure_tex.Load(int3(0, 0, 0)).x;

    // =========================================================================
    // Pass 1: Temporal reprojection across 2x2 previous-frame probe cells
    // =========================================================================
    float2 prev_uv_center = (float2(float(px), float(py)) + 0.5f + vel) * inv_res;
    int2 base_prev_cell = int2(mad(prev_uv_center, float2(float(grid_w), float(grid_h)), -0.5f));

    float inv_curr_z = rcp(max(9.999999747378752e-06f, curr_z));
    float inv_reproj_denom = rcp(1.0f - min_reproj_cos);
    if (isinf(inv_reproj_denom))
        inv_reproj_denom = abs(inv_reproj_denom);

    ByteAddressBuffer prev_probes_buf = rage_raw_srv(t1, 4u);
    Buffer<float4> prev_irrad_buf     = rage_tbuf_f4(t1, 0u);
    Buffer<float4> prev_frames_buf    = rage_tbuf_f4(t1, 1u);
    Buffer<float4> prev_age_buf       = rage_tbuf_f4(t1, 2u);
    Texture2D<float4> prev_rad_tex     = rage_tex2d_f4(t1, 7u);
    Texture2D<float4> prev_hitdist_tex = rage_tex2d_f4(t1, 9u);

    float3 prev_irr_sum = float3(0.0f, 0.0f, 0.0f);
    float  prev_irr_wsum = 0.0f;
    float3 hist_rad_sum = float3(0.0f, 0.0f, 0.0f);
    float  hist_rad_wsum = 0.0f;
    float  age_wsum = 0.0f;
    float  age_sum = 0.0f;
    float  hist_frames_sum = 0.0f;
    float  hist_frames_wsum = 0.0f;

    for (int ox = 0; ox < 2; ++ox)
    {
        int cx = base_prev_cell.x + ox;
        for (int oy = 0; oy < 2; ++oy)
        {
            int cy = base_prev_cell.y + oy;
            if ((cx | cy) < 0 || uint(cx) >= grid_w || uint(cy) >= grid_h || max_layers <= 0)
                continue;

            uint base_cell_idx = uint(cy) * grid_w + uint(cx);
            for (int layer = 0; layer < max_layers; ++layer)
            {
                uint prev_idx = uint(layer) * (grid_w * grid_h) + base_cell_idx;
                uint3 pr = prev_probes_buf.Load3(prev_idx * 12u);
                float pz = asfloat(pr.y);
                if (pz < 0.0f)
                    break;

                uint ppx = pr.x & 8191u;
                uint ppy = (pr.x >> 13) & 8191u;
                uint pflags = pr.x >> 26;
                float2 p_uv = (float2(float(ppx), float(ppy)) + 0.5f) * inv_res;
                float3 prev_N = decode_probe_normal8(pr.z);
                float3 prev_b1, prev_b2;
                build_probe_onb(prev_N, prev_b1, prev_b2);

                float p_age = float(asuint(prev_age_buf.Load(int(prev_idx)).x));
                float rel_dz = min(abs(pz - curr_z) * inv_curr_z, abs((pz + prev_z_bias) - curr_z) * inv_curr_z);
                float w_depth = saturate(mad(-4.0f, rel_dz, 1.0f));

                float2 duv = (curr_uv - p_uv) * float2(float(grid_w), float(grid_h));
                float w_dist = rcp(mad(0.25f, mad(duv.y, duv.y, duv.x * duv.x), 1.0f));
                float w_comb = w_dist * w_depth;

                age_wsum += w_depth;
                age_sum = mad(p_age, w_depth, age_sum);

                float ndot = max(0.0f, dot3_mad(curr_N, prev_N));
                if (layer == 0 && (pflags & 1u) != 0u)
                {
                    float w_irr = w_comb * ndot;
                    prev_irr_wsum += w_irr;
                    prev_irr_sum = mad(unpack_rgb9e5(asuint(prev_irrad_buf.Load(int(prev_idx)).x)), w_irr, prev_irr_sum);
                }

                float3 prev_ldir = world_to_probe_local(prev_N, prev_b1, prev_b2, world_dir);
                float2 prev_oct = encode_equal_area_oct(prev_ldir);
                uint poct_x = min(7u, uint(mad(prev_oct.x, 4.0f, 4.0f)));
                uint poct_y = min(7u, uint(mad(prev_oct.y, 4.0f, 4.0f)));
                uint pat_x = ((prev_idx << 3) & 2040u) | poct_x;
                uint pat_y = ((prev_idx >> 5) & 134217720u) | poct_y;

                float prev_frames = float(asuint(prev_frames_buf.Load(int(prev_idx)).x));
                float prev_hit = prev_hitdist_tex.Load(int3(int(pat_x), int(pat_y), 0)).x;
                float3 prev_rad = prev_rad_tex.Load(int3(int(pat_x), int(pat_y), 0)).xyz;

                float3 prev_pos = reconstruct_pos(prev_cam_rx, prev_cam_ry, prev_cam_rz, p_uv, pz + prev_z_bias);
                float hit_d = min(curr_hitdist, prev_hit);
                float3 reproj_vec = mad(hit_d, world_dir, prev_pos - curr_pos);
                float inv_rlen = rsqrt(dot3_mad(reproj_vec, reproj_vec));
                float3 reproj_dir = float3(
                    (reproj_vec.x == 0.0f) ? 0.0f : (reproj_vec.x * inv_rlen),
                    (reproj_vec.y == 0.0f) ? 0.0f : (reproj_vec.y * inv_rlen),
                    (reproj_vec.z == 0.0f) ? 0.0f : (reproj_vec.z * inv_rlen));
                float cos_err = dot3_mad(reproj_dir, world_dir);
                float w_par = saturate((cos_err - min_reproj_cos) * inv_reproj_denom);
                float w_hemi = (prev_ldir.z > 0.0f) ? 1.0f : 0.0f;
                // Gate temporal radiance by normal agreement (matching prev_irr and hist_frames)
                // to prevent cross-face light bleeding across thin opposite surfaces.
                float w_rad = (w_comb * w_par) * (w_hemi * ndot);

                hist_frames_sum  = mad(prev_frames, ndot * w_depth, hist_frames_sum);
                hist_frames_wsum = mad(ndot, w_depth, hist_frames_wsum);
                hist_rad_wsum   += w_rad;
                hist_rad_sum     = mad(w_rad, prev_rad, hist_rad_sum);

                if ((pflags & 32u) == 0u)
                    break;
            }
        }
    }

    float prev_scale = rage_raw_srv(t0, 38u).Load<float>(0u);
    float3 hist_rad = hist_rad_sum;
    if (hist_rad_wsum > 0.0f)
    {
        float inv_w = rcp(hist_rad_wsum);
        hist_rad = float3(
            (hist_rad_sum.x == 0.0f) ? 0.0f : (hist_rad_sum.x * inv_w),
            (hist_rad_sum.y == 0.0f) ? 0.0f : (hist_rad_sum.y * inv_w),
            (hist_rad_sum.z == 0.0f) ? 0.0f : (hist_rad_sum.z * inv_w));
        hist_rad = (prev_scale == 0.0f) ? float3(0.0f, 0.0f, 0.0f) : (hist_rad * prev_scale);
    }

    uint hist_frames = (hist_frames_wsum > 0.0f) ? uint(mad(hist_frames_sum, rcp(hist_frames_wsum), 0.5f)) : 0u;
    float3 prev_irr = prev_irr_sum;
    float  prev_irr_valid = prev_irr_wsum;
    if (prev_irr_wsum > 0.0f)
    {
        float inv_w = rcp(prev_irr_wsum);
        prev_irr = float3(
            (prev_irr_sum.x == 0.0f) ? 0.0f : (prev_irr_sum.x * inv_w),
            (prev_irr_sum.y == 0.0f) ? 0.0f : (prev_irr_sum.y * inv_w),
            (prev_irr_sum.z == 0.0f) ? 0.0f : (prev_irr_sum.z * inv_w));
        prev_irr = (prev_scale == 0.0f) ? float3(0.0f, 0.0f, 0.0f) : (prev_irr * prev_scale);
        prev_irr_valid = 1.0f;
    }
    float avg_age = (age_wsum > 0.0f) ? ((age_sum == 0.0f) ? 0.0f : (age_sum * rcp(age_wsum))) : age_sum;

    // =========================================================================
    // Pass 2: Spatial filtering across neighboring current-frame probes
    // =========================================================================
    ByteAddressBuffer cb_exp = rage_raw_srv(t0, 23u);
    float2 curr_exp = cb_exp.Load<float2>(0u);
    float curr_scale = curr_exp.x;
    float inv_curr_scale = curr_exp.y;
    float tm_scale = tonemap_k * scene_exposure;

    Texture2D<float4> curr_rad_tex = rage_tex2d_f4(t1, 8u);
    float3 center_rad = curr_rad_tex.Load(int3(int(atlas_x), int(atlas_y), 0)).xyz * curr_scale;
    float center_tm_w = rcp(mad(luma_rec709(center_rad), tm_scale, 1.0f));

    float  sp_rad_wsum = center_tm_w;
    float3 sp_rad_sum  = float3(
        (center_rad.x == 0.0f) ? 0.0f : (center_rad.x * center_tm_w),
        (center_rad.y == 0.0f) ? 0.0f : (center_rad.y * center_tm_w),
        (center_rad.z == 0.0f) ? 0.0f : (center_rad.z * center_tm_w));

    float  m1_w = 1.0f;
    float3 m1_sum = center_rad;
    float3 m2_sum = center_rad * center_rad;

    float  irr_wsum = 0.0f;
    float3 irr_sum  = float3(0.0f, 0.0f, 0.0f);
    float  irr_m1_w = 0.0f;
    float3 irr_m1_sum = float3(0.0f, 0.0f, 0.0f);
    float3 irr_m2_sum = float3(0.0f, 0.0f, 0.0f);

    const int radius = (probe_idx >= (grid_w * grid_h)) ? 1 : 2;
    const int center_cell_x = int(px / probe_spacing);
    const int center_cell_y = int(py / probe_spacing);
    const float sp_dist_scale = (hist_frames == 0u) ? 0.0625f : 0.5f;
    const float2 grid_sp_scale = float2(float(grid_w), float(grid_h)) * sp_dist_scale;
    const bool curr_has_irr = (curr_flags & 1u) != 0u;
    Buffer<float4> curr_irrad_buf = rage_tbuf_f4(t1, 5u);

    for (int dx = -radius; dx <= radius; ++dx)
    {
        int cx = center_cell_x + dx;
        for (int dy = -radius; dy <= radius; ++dy)
        {
            int cy = center_cell_y + dy;
            if ((cx | cy) < 0 || uint(cx) >= grid_w || uint(cy) >= grid_h || max_layers == 0)
                continue;

            bool is_outer_ring = (abs(dx) > 1 || abs(dy) > 1);
            uint base_nb_idx = uint(cy) * grid_w + uint(cx);

            for (int layer = 0; layer < max_layers; ++layer)
            {
                // Allow depth-overflow layers (L1..L3) within the inner 3x3 so thin foreground
                // geometry (e.g. lamp posts, poles, foliage edges) shares same-depth spatial support,
                // while keeping the outer 5x5 ring on layer 0 for bounded cost.
                if (is_outer_ring && layer > 0)
                    break;

                uint nb_idx = uint(layer) * (grid_w * grid_h) + base_nb_idx;
                uint3 nr = curr_probes_buf.Load3(nb_idx * 12u);
                float nz = asfloat(nr.y);
                if (nz < 0.0f)
                    break;

                uint npx = nr.x & 8191u;
                uint npy = (nr.x >> 13) & 8191u;
                uint nflags = nr.x >> 26;

                float3 nb_N = decode_probe_normal8(nr.z);
                float3 nb_b1, nb_b2;
                build_probe_onb(nb_N, nb_b1, nb_b2);

                float w_z = saturate(mad(-4.0f, abs(nz - curr_z) * inv_curr_z, 1.0f));
                float2 nb_uv = (float2(float(npx), float(npy)) + 0.5f) * inv_res;
                float3 nb_pos = reconstruct_pos(cam_rx, cam_ry, cam_rz, nb_uv, nz);

                float2 dgrid = (nb_uv - curr_uv) * grid_sp_scale;
                float w_sp = w_z * rcp(mad(dgrid.y, dgrid.y, mad(dgrid.x, dgrid.x, 1.0f)));

                if (layer == 0 && curr_has_irr && (nflags & 1u) != 0u)
                {
                    float3 nb_irr = unpack_rgb9e5(asuint(curr_irrad_buf.Load(int(nb_idx)).x)) * curr_scale;
                    float w_n = saturate(dot3_mad(curr_N, nb_N));
                    float w_i = w_sp * w_n;
                    float irr_tm = rcp(mad(luma_rec709(nb_irr), tm_scale, 1.0f));
                    float3 nb_irr_tm = float3(
                        (nb_irr.x == 0.0f) ? 0.0f : (nb_irr.x * irr_tm),
                        (nb_irr.y == 0.0f) ? 0.0f : (nb_irr.y * irr_tm),
                        (nb_irr.z == 0.0f) ? 0.0f : (nb_irr.z * irr_tm));

                    irr_wsum   += w_i;
                    irr_sum     = mad(w_i, nb_irr_tm, irr_sum);
                    irr_m1_w   += w_i;
                    irr_m1_sum  = mad(w_i, nb_irr_tm, irr_m1_sum);
                    irr_m2_sum  = mad(w_i, nb_irr_tm * nb_irr_tm, irr_m2_sum);
                }

                if (nb_idx != probe_idx)
                {
                    float3 nb_ldir = world_to_probe_local(nb_N, nb_b1, nb_b2, world_dir);
                    float2 nb_oct = encode_equal_area_oct(nb_ldir);
                    float2 tile_xy = mad(nb_oct, 4.0f, 4.0f);
                    uint nb_ax_base = (nb_idx << 3) & 2040u;
                    uint nb_ay_base = (nb_idx >> 5) & 134217720u;

                    float2 clamped_xy = clamp(tile_xy, 0.5f, 7.5f);
                    float2 sample_uv = float2(
                        (float(nb_ax_base) + clamped_xy.x) * inv_atlas_res.x,
                        (float(nb_ay_base) + clamped_xy.y) * inv_atlas_res.y);
                    float3 nb_rad = curr_rad_tex.SampleLevel(g_linear_clamp, sample_uv, 0.0f).xyz * curr_scale;

                    // Conservative min hit distance across the exact 2x2 bilinear footprint of nb_rad
                    // so bright near-occluder texels blended by SampleLevel cannot inherit a far sky hit_dist.
                    uint nb_x0 = min(7u, uint(max(0.0f, floor(clamped_xy.x - 0.5f))));
                    uint nb_y0 = min(7u, uint(max(0.0f, floor(clamped_xy.y - 0.5f))));
                    uint nb_x1 = min(7u, nb_x0 + 1u);
                    uint nb_y1 = min(7u, nb_y0 + 1u);
                    float h00 = curr_hitdist_tex.Load(int3(int(nb_ax_base + nb_x0), int(nb_ay_base + nb_y0), 0)).x;
                    float h10 = curr_hitdist_tex.Load(int3(int(nb_ax_base + nb_x1), int(nb_ay_base + nb_y0), 0)).x;
                    float h01 = curr_hitdist_tex.Load(int3(int(nb_ax_base + nb_x0), int(nb_ay_base + nb_y1), 0)).x;
                    float h11 = curr_hitdist_tex.Load(int3(int(nb_ax_base + nb_x1), int(nb_ay_base + nb_y1), 0)).x;
                    float nb_hit = min(min(h00, h10), min(h01, h11));

                    float hit_d = min(curr_hitdist, nb_hit);
                    float3 rvec = mad(hit_d, world_dir, nb_pos - curr_pos);
                    float inv_rl = rsqrt(dot3_mad(rvec, rvec));
                    float3 rdir = float3(
                        (rvec.x == 0.0f) ? 0.0f : (rvec.x * inv_rl),
                        (rvec.y == 0.0f) ? 0.0f : (rvec.y * inv_rl),
                        (rvec.z == 0.0f) ? 0.0f : (rvec.z * inv_rl));
                    float cos_e = dot3_mad(rdir, world_dir);
                    float w_ang = saturate(19.999996185302734f * (cos_e - 0.949999988079071f));
                    float w_hemi = (nb_ldir.z > 0.0f) ? 1.0f : 0.0f;
                    float nb_ndot = saturate(dot3_mad(curr_N, nb_N));

                    float nb_tm = rcp(mad(luma_rec709(nb_rad), tm_scale, 1.0f));
                    float w_r = (w_sp * w_ang) * (w_hemi * nb_ndot);
                    float w_rtm = (w_r == 0.0f) ? 0.0f : (w_r * nb_tm);

                    sp_rad_wsum = mad(w_r, nb_tm, sp_rad_wsum);
                    sp_rad_sum  = mad(w_rtm, nb_rad, sp_rad_sum);

                    float w_mom = w_z * w_hemi;
                    m1_w  += w_mom;
                    m1_sum = mad(w_mom, nb_rad, m1_sum);
                    m2_sum = mad(w_mom, nb_rad * nb_rad, m2_sum);
                }

                if ((nflags & 32u) == 0u)
                    break;
            }
        }
    }

    float3 spatial_rad = sp_rad_sum;
    if (sp_rad_wsum > 0.0f)
    {
        float inv_w = rcp(sp_rad_wsum);
        spatial_rad = float3(
            (sp_rad_sum.x == 0.0f) ? 0.0f : (sp_rad_sum.x * inv_w),
            (sp_rad_sum.y == 0.0f) ? 0.0f : (sp_rad_sum.y * inv_w),
            (sp_rad_sum.z == 0.0f) ? 0.0f : (sp_rad_sum.z * inv_w));
    }

    float3 spatial_irr = irr_sum;
    if (irr_wsum > 0.0f)
    {
        float inv_w = rcp(irr_wsum);
        spatial_irr = float3(
            (irr_sum.x == 0.0f) ? 0.0f : (irr_sum.x * inv_w),
            (irr_sum.y == 0.0f) ? 0.0f : (irr_sum.y * inv_w),
            (irr_sum.z == 0.0f) ? 0.0f : (irr_sum.z * inv_w));
    }

    // =========================================================================
    // Pass 3: 3x3 local octahedral neighborhood moments inside this probe
    // =========================================================================
    if (oct_x == 0u && oct_y == 0u)
    {
        gs_disocc_accum[0] = 0u;
        gs_disocc_accum[1] = 0u;
    }
    GroupMemoryBarrierWithGroupSync();

    [unroll]
    for (int dx = -1; dx <= 1; ++dx)
    {
        int nx = int(oct_x) + dx;
        [unroll]
        for (int dy = -1; dy <= 1; ++dy)
        {
            int ny = int(oct_y) + dy;
            // Exact match to Oracle: skips (nx, ny) == (0, 0) for dy in {-1, 0} as well as out-of-range [0..7]
            if ((nx | ny) < 0 || nx > 7 || ny > 7 || (dy <= 0 && (nx | ny) == 0))
                continue;
            float3 c = curr_rad_tex.Load(int3(int(atlas_base_x) + nx, int(atlas_base_y) + ny, 0)).xyz * curr_scale;
            m1_w += 1.0f;
            m1_sum += c;
            m2_sum = mad(c, c, m2_sum);
        }
    }

    // =========================================================================
    // Pass 4: Temporal blend with variance clamping & LDS disocclusion tracking
    // =========================================================================
    uint4 sp_flags = cb_sp.Load4(32u);
    uint temporal_enable = sp_flags.x;
    uint pack_r9e5       = sp_flags.w;

    uint   out_frames = 1u;
    float  temporal_alpha = 0.0f;
    float  disocc_flag = 0.0f;
    float3 out_rad = spatial_rad;

    if (temporal_enable != 0u)
    {
        float max_alpha = cb_sp.Load<float>(56u);
        uint  max_hist  = cb_sp.Load<uint>(456u);
        out_frames = min(max_hist, hist_frames + 1u);
        temporal_alpha = min(max_alpha, 1.0f - rcp(float(int(out_frames))));

        if (hist_rad_wsum > 0.0f)
        {
            float inv_m1 = rcp(m1_w);
            float3 mean = float3(
                (m1_sum.x == 0.0f) ? 0.0f : (m1_sum.x * inv_m1),
                (m1_sum.y == 0.0f) ? 0.0f : (m1_sum.y * inv_m1),
                (m1_sum.z == 0.0f) ? 0.0f : (m1_sum.z * inv_m1));
            float3 m2 = float3(
                (m2_sum.x == 0.0f) ? 0.0f : (m2_sum.x * inv_m1),
                (m2_sum.y == 0.0f) ? 0.0f : (m2_sum.y * inv_m1),
                (m2_sum.z == 0.0f) ? 0.0f : (m2_sum.z * inv_m1));
            float3 std = sqrt(abs(mad(-mean, mean, m2)));

            float3 ff = cb_sp.Load<float3>(528u);
            float ff_scale = mad(ff.x, scene_exposure, ff.y);
            float lum_h = luma_rec709(hist_rad * ff_scale);
            float lum_m = luma_rec709((ff_scale == 0.0f) ? float3(0.0f, 0.0f, 0.0f) : (mean * ff_scale));
            float lum_s = max(0.009999999776482582f, luma_rec709(std * ff_scale));
            float err = mad(-ff.z, soft_compress(lum_s), abs(soft_compress(lum_h) - soft_compress(lum_m)));
            disocc_flag = (err > 0.0f) ? 1.0f : 0.0f;

            float3 clamped_h = clamp(hist_rad, mean - std, mean + std);
            float3 adj_h = mad(clamped_h - hist_rad, disocc_flag, hist_rad);
            float3 sp_comp = soft_compress3(spatial_rad);
            float3 blended = mad(soft_compress3(adj_h) - sp_comp, temporal_alpha, sp_comp);
            out_rad = soft_uncompress3(blended);
        }
    }

    if (disocc_flag > 0.0f)
    {
        uint dummy = 0u;
        InterlockedAdd(gs_disocc_accum[1], uint(2047.0f * disocc_flag), dummy);
    }
    {
        uint dummy = 0u;
        InterlockedAdd(gs_disocc_accum[0], 2047u, dummy);
    }
    GroupMemoryBarrierWithGroupSync();

    // Store filtered radiance texel
    float3 out_rad_unscaled = out_rad * inv_curr_scale;
    if (pack_r9e5 != 0u)
    {
        uint packed = pack_rgb9e5(out_rad_unscaled);
        rage_rwtex2d_f4(t1, 14u)[uint2(atlas_x, atlas_y)] = asfloat(packed).xxxx;
    }
    else
    {
        rage_rwtex2d_f4(t1, 13u)[uint2(atlas_x, atlas_y)] = float4(out_rad_unscaled, 0.0f);
    }

    // Thread (0, 0) updates per-probe metadata, irradiance, and effective frame count
    if (oct_x != 0u || oct_y != 0u)
        return;

    float rad_disocc = 0.0f;
    uint disocc_num = gs_disocc_accum[1];
    if (disocc_num != 0u)
    {
        float num_f = float(disocc_num) * 0.0004885197849944234f;
        float den_f = float(gs_disocc_accum[0]) * 0.0004885197849944234f;
        float ratio = (num_f == 0.0f) ? 0.0f : (num_f * rcp(den_f));
        float gain = cb_sp.Load<float>(468u);
        float scaled = saturate((gain == 0.0f) ? 0.0f : (gain * ratio));
        float shaped = saturate((scaled - 0.10000000149011612f) * 1.1111111640930176f);
        // Smooth sqrt ramp avoids the singular x^0.15 cliff (where 7/64 sparse-ray outliers jump
        // rad_disocc from 0 to 0.50 and wipe out TemporalResolve history) while keeping instant
        // responsiveness on genuine lighting changes (>=25% texels -> conf <= 1).
        rad_disocc = sqrt(shaped);
    }

    RWBuffer<float4> probe_meta_uav = rage_rwtbuf_f4(t1, 10u);
    uint mat_bits = probe_raw.z >> 24;
    float age_disocc = 0.0f;
    if (age_wsum > 0.0f && (mat_bits & 3u) != 1u && (mat_bits & 7u) != 2u)
    {
        uint curr_meta_x = asuint(probe_meta_uav.Load(int(probe_idx)).x);
        float meta_gain = cb_sp.Load<float>(484u);
        age_disocc = saturate(meta_gain * (abs(float(curr_meta_x) - avg_age) * 0.003921568859368563f));
    }

    float max_disocc = max(rad_disocc, age_disocc);
    float3 out_irr = spatial_irr;
    if (prev_irr_valid > 0.0f)
    {
        float inv_iw = rcp(irr_m1_w);
        float3 im2 = float3(
            (irr_m2_sum.x == 0.0f) ? 0.0f : (irr_m2_sum.x * inv_iw),
            (irr_m2_sum.y == 0.0f) ? 0.0f : (irr_m2_sum.y * inv_iw),
            (irr_m2_sum.z == 0.0f) ? 0.0f : (irr_m2_sum.z * inv_iw));
        float inv_im1 = rcp(m1_w);
        float3 im1 = float3(
            (irr_m1_sum.x == 0.0f) ? 0.0f : (irr_m1_sum.x * inv_im1),
            (irr_m1_sum.y == 0.0f) ? 0.0f : (irr_m1_sum.y * inv_im1),
            (irr_m1_sum.z == 0.0f) ? 0.0f : (irr_m1_sum.z * inv_im1));
        float3 istd = sqrt(abs(mad(-im1, im1, im2)));

        float prev_tm = rcp(mad(luma_rec709(prev_irr), tm_scale, 1.0f));
        float3 prev_irr_tm = float3(
            (prev_irr.x == 0.0f) ? 0.0f : (prev_irr.x * prev_tm),
            (prev_irr.y == 0.0f) ? 0.0f : (prev_irr.y * prev_tm),
            (prev_irr.z == 0.0f) ? 0.0f : (prev_irr.z * prev_tm));
        float3 clamped_irr = clamp(prev_irr_tm, im1 - istd, im1 + istd);

        float stab_pow = cb_sp.Load<float>(128u);
        float stab = exp2((stab_pow == 0.0f) ? 0.0f : (stab_pow * log2(1.0f - rad_disocc)));
        float irr_alpha = (temporal_alpha == 0.0f) ? 0.0f : (stab * temporal_alpha);
        float3 blended_irr = mad(clamped_irr - spatial_irr, irr_alpha, spatial_irr);

        float un_tm = rcp(mad(-luma_rec709(blended_irr), tm_scale, 1.0f));
        out_irr = float3(
            (blended_irr.x == 0.0f) ? 0.0f : (blended_irr.x * un_tm),
            (blended_irr.y == 0.0f) ? 0.0f : (blended_irr.y * un_tm),
            (blended_irr.z == 0.0f) ? 0.0f : (blended_irr.z * un_tm));
    }

    float4 old_meta = probe_meta_uav.Load(int(probe_idx));
    uint packed_disocc = (uint(15.0f * age_disocc) << 4) | uint(15.0f * rad_disocc);
    probe_meta_uav[probe_idx] = float4(old_meta.x, asfloat(packed_disocc), old_meta.z, old_meta.w);

    uint packed_irr = pack_rgb9e5(out_irr * inv_curr_scale);
    rage_rwtbuf_f4(t1, 11u)[probe_idx] = float4(asfloat(packed_irr), 0.0f, 0.0f, 0.0f);

    int eff_frames = max(1, int((1.0f - max_disocc) * float(int(out_frames))));
    rage_rwtbuf_f4(t1, 12u)[probe_idx] = asfloat(eff_frames).xxxx;
}
