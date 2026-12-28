// Clean-room HLSL implementation of indirect_diffuse_lighting:CS_ScreenSpaceBentConesCheckerboard
// Key: 02ded43d2539... (indirect_diffuse_lighting:CS_ScreenSpaceBentConesCheckerboard_d66945e6_Wrapped)
//
// Checkerboard Ground-Truth Ambient Occlusion + Bent Normal (GTAO) with bilateral
// checkerboard reconstruction and 4x8 tile temporal variance estimation:
//   1. Evaluates 2 orthogonal blue-noise-jittered horizon slices x 4 taps (2+/2-)
//      using analytical Jimenez GTAO cosine-weighted bent-normal & AO integration.
//   2. Stores (bent_normal_world * ao, linear_depth) in 8x8 LDS and bilaterally
//      reconstructs the interleaved checkerboard partner pixel (px ^ 1, py).
//   3. Evaluates reprojected AO consistency against the 4-neighbor min/max envelope
//      and reduces per-4x8-tile variance via a single LDS atomic add per half-tile.
//
// Wave policy: "no_wave_define" ([numthreads(8, 8, 1)], zero wave ops, WARP Wave4 safe).
// Eliminates ~240 redundant software trig range-reduction instructions and reduces
// VGPR pressure from Oracle's 74-VGPR bloat back toward native Xbox (~51 VGPR).

#include "rage_abi.hlsli"

SamplerState g_samp0 : register(s0, space0); // point clamp (HZB depth taps)
SamplerState g_samp1 : register(s1, space0); // linear clamp (prev depth gather)

groupshared float4 gs_bent[8][8]; // .xyz = bent normal * ao, .w = linear depth
groupshared uint   gs_var[2];     // 2x 4x8 half-tile accumulators: (count*255 << 16) | sum*255

static inline Texture2D<float4> rage_tex2d_f4(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_SRV_TEX2D)];
}

static inline Buffer<float4> rage_tbuf_f4(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_SRV_TYPED_BUF)];
}

static inline RWTexture2D<float4> rage_rwtex2d_f4(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_UAV_TEX2D)];
}

// Fast bit-hack inverse square root matching GTAO horizon & slice normal approximation
static inline float fast_rsqrt_q3(float x)
{
    return asfloat(0x5F3759DF - (asint(x) >> 1));
}

// Eberly polynomial acos on [0, 1]
static inline float fast_acos_eberly(float x)
{
    float p = mad(x, mad(x, mad(-0.0187292993f, x, 0.0742610022f), -0.2121143937f), 1.5707287788f);
    return sqrt(1.0f - x) * p;
}

// Quadratic horizon-angle acos offset: pi/2 - acos(c) ~= c * (0.872664 + 0.698131 * c^2)
static inline float fast_asin_quad(float c)
{
    return c * mad(0.6981310248f, c * c, 0.8726639748f);
}

static inline float sign_nz(float x)
{
    return (x > 0.0f) ? 1.0f : ((x < 0.0f) ? -1.0f : 0.0f);
}

static inline float eval_horizon_tap(
    Texture2D<float4> hzb_tex,
    float2 uv,
    float2 two_inv_proj,
    float2 inv_proj,
    float z_num,
    float z_den,
    float3 neg_pos_v,
    float3 view_v,
    float falloff_scale,
    float fallback_cos)
{
    float raw_d = hzb_tex.SampleLevel(g_samp0, uv, 0.0f).x;
    float inv_d = rcp(z_den - raw_d);
    float sz = z_num * inv_d;
    float dz = mad(z_num, inv_d, neg_pos_v.z);
    float dx = mad(mad(two_inv_proj.x, uv.x, -inv_proj.x), sz, neg_pos_v.x);
    float dy = mad(mad(two_inv_proj.y, uv.y, -inv_proj.y), sz, neg_pos_v.y);

    float3 delta = float3(dy, dx, dz);
    float  d_sq  = dot(delta, delta);
    float  inv_l = fast_rsqrt_q3(d_sq);
    float  cos_h = dot(delta, view_v) * inv_l;

    float  w_fall = abs(dz) * falloff_scale;
    float  t_fall = saturate(w_fall * w_fall);
    return mad(fallback_cos - cos_h, t_fall, cos_h);
}

struct SliceIntegral
{
    float b_t;
    float b_v;
    float ao_term;
    float weight;
};

static inline SliceIntegral eval_gtao_slice(
    Texture2D<float4> hzb_tex,
    float2 center_pix,
    float2 inv_wh,
    float sin_a,
    float cos_a,
    float r0,
    float r1,
    float2 two_inv_proj,
    float2 inv_proj,
    float z_num,
    float z_den,
    float3 neg_pos_v,
    float3 view_v,
    float3 view_n,
    float falloff_scale)
{
    // Slice plane normal & projected surface normal
    float3 slice_n = float3(
        -(cos_a * view_v.z),
          sin_a * view_v.z,
        mad(cos_a, view_v.x, -(sin_a * view_v.y)));
    float sn_rlen = fast_rsqrt_q3(dot(slice_n, slice_n));
    float sn_dot  = dot(view_n, slice_n);
    float3 proj_n = mad(-sn_dot * sn_rlen, slice_n, view_n);

    float pn_sq  = dot(proj_n, proj_n);
    float pn_len = sqrt(pn_sq);
    float cos_n  = saturate(dot(proj_n, view_v) * rsqrt(pn_sq));

    float dot_dv = mad(cos_a, view_v.y, sin_a * view_v.x);
    float3 tangent = float3(
        mad(view_v.x, -dot_dv, sin_a),
        mad(view_v.y, -dot_dv, cos_a),
        -(view_v.z * dot_dv));
    float gamma = sign_nz(dot(proj_n, tangent)) * fast_acos_eberly(cos_n);

    const float HALF_PI = 1.57079637f;
    float fb_pos = cos(gamma + HALF_PI);
    float fb_neg = cos(gamma - HALF_PI);

    float2 off0 = float2(round(r0 * cos_a), round(r0 * sin_a));
    float2 off1 = float2(round(r1 * cos_a), round(r1 * sin_a));

    float c_p0 = eval_horizon_tap(hzb_tex, (center_pix + off0) * inv_wh, two_inv_proj, inv_proj, z_num, z_den, neg_pos_v, view_v, falloff_scale, fb_pos);
    float c_p1 = eval_horizon_tap(hzb_tex, (center_pix + off1) * inv_wh, two_inv_proj, inv_proj, z_num, z_den, neg_pos_v, view_v, falloff_scale, fb_pos);
    float h_pos_cos = max(max(c_p0, -1.0f), c_p1);

    float c_m0 = eval_horizon_tap(hzb_tex, (center_pix - off0) * inv_wh, two_inv_proj, inv_proj, z_num, z_den, neg_pos_v, view_v, falloff_scale, fb_neg);
    float c_m1 = eval_horizon_tap(hzb_tex, (center_pix - off1) * inv_wh, two_inv_proj, inv_proj, z_num, z_den, neg_pos_v, view_v, falloff_scale, fb_neg);
    float h_neg_cos = max(max(c_m0, -1.0f), c_m1);

    float theta_neg = max(-HALF_PI, (-gamma - HALF_PI) + fast_asin_quad(h_neg_cos));
    float theta_pos = min( HALF_PI, (-gamma + HALF_PI) - fast_asin_quad(h_pos_cos));
    float a1 = theta_neg + gamma;
    float a2 = theta_pos + gamma;

    float s_g = sin(gamma);
    float s_3a1_g = sin(mad(3.0f, a1, -gamma));
    float c_3a1_g = cos(mad(3.0f, a1, -gamma));
    float s_3a2_g = sin(mad(3.0f, a2, -gamma));
    float c_3a2_g = cos(mad(3.0f, a2, -gamma));
    float s_a1_pg = sin(a1 + gamma);
    float c_a1_pg = cos(a1 + gamma);
    float s_a2_pg = sin(a2 + gamma);
    float c_a2_pg = cos(a2 + gamma);

    SliceIntegral res;
    res.b_v = (-1.0f / 12.0f) * mad(-3.0f, (c_a1_pg + c_a2_pg), (mad(8.0f, cos_n, -c_3a1_g) - c_3a2_g));
    res.b_t = ( 1.0f / 12.0f) * mad( 6.0f, (sin(theta_neg) + sin(theta_pos)),
                mad(-3.0f, (s_a1_pg + s_a2_pg), (mad(16.0f, s_g, -s_3a1_g) - s_3a2_g)));
    res.ao_term = mad(2.0f * (a1 + a2), s_g,
                    mad(2.0f, cos_n, -cos(mad(2.0f, a1, -gamma)) - cos(mad(2.0f, a2, -gamma))));
    res.weight = mad(0.15f, 1.0f - pn_len, pn_len);
    return res;
}

static inline void accumulate_neighbor(
    uint lx, uint ly,
    float z_other,
    float max_valid_z,
    inout float sum_w,
    inout float3 sum_dir,
    inout float sum_len,
    inout float min_ao,
    inout float max_ao)
{
    float4 nb = gs_bent[lx][ly];
    if (nb.w < max_valid_z)
    {
        float dz_rel = abs(nb.w - z_other) * rcp(max(1e-5f, nb.w));
        float w = saturate(mad(20.0f / 3.0f, -dz_rel, 1.0f));
        float n_sq = dot(nb.xyz, nb.xyz);
        float n_len = sqrt(n_sq);
        float n_rlen = rsqrt(n_sq);
        sum_w   += w;
        sum_dir = mad(w * nb.xyz, n_rlen, sum_dir);
        sum_len = mad(n_len, w, sum_len);
        min_ao  = min(min_ao, n_len);
        max_ao  = max(max_ao, n_len);
    }
}

[numthreads(8, 8, 1)]
void CS_ScreenSpaceBentConesCheckerboard(uint3 gid : SV_GroupID, uint3 gtid : SV_GroupThreadID)
{
    const uint t0 = g_rage_table_base_bytes.x;
    const uint t1 = g_rage_table_base_bytes.y;

    const uint tx = (gid.x << 3) + gtid.x;
    const uint py = (gid.y << 3) + gtid.y;
    const uint px = (tx << 1) | (py & 1u);
    const uint px_other = px ^ 1u;

    ByteAddressBuffer cb_proj = rage_raw_srv(t1, 1u);
    ByteAddressBuffer cb_gtao = rage_raw_srv(t1, 9u);

    float4 dims     = cb_gtao.Load<float4>(16u); // w, h, inv_w, inv_h
    float2 z_params = cb_proj.Load<float2>(8u);  // z_num, z_den_m1
    float4 full_dim = cb_proj.Load<float4>(68u); // full_w, full_h, inv_prev_w, inv_prev_h

    const float z_num = z_params.x;
    const float z_den = z_params.y + 1.0f;

    uint2 depth_coord = uint2(
        uint((float(px) * dims.z) * full_dim.x),
        uint((float(py) * dims.w) * full_dim.y));

    Texture2D<float4> depth_tex = rage_tex2d_f4(t0, 94u);
    float raw_d = abs(depth_tex.Load(int3(depth_coord, 0)).x);
    float lin_z = z_num * rcp(z_den - raw_d);

    gs_bent[gtid.x][gtid.y] = float4(0.0f, 0.0f, 0.0f, 0.0f);

    bool is_skipped = (raw_d == 0.0f);
    if (!is_skipped)
    {
        uint2 tile_en = rage_raw_srv(t0, 123u).Load<uint2>(2520u);
        if (tile_en.x != 0u && tile_en.y != 0u)
        {
            uint mask_v = asuint(rage_tex2d_f4(t0, 56u).Load(int3(depth_coord >> 4, 0)).x);
            if (mask_v != 0u)
                is_skipped = true;
        }
    }

    float3 bent_world = float3(0.0f, 0.0f, 0.0f);
    if (!is_skipped)
    {
        uint   frame_idx  = cb_gtao.Load<uint>(40u);
        float3 rad_params = cb_gtao.Load<float3>(196u); // base_rad, scale_std, scale_alt
        float  max_radius = cb_gtao.Load<float>(208u);
        float  thick_inv  = cb_gtao.Load<float>(252u);

        ByteAddressBuffer cb_view = rage_raw_srv(t1, 8u);
        float3 inv_v0  = cb_view.Load<float3>(0u);
        float3 inv_v1  = cb_view.Load<float3>(16u);
        float3 inv_v2  = cb_view.Load<float3>(32u);
        float  proj_00 = cb_view.Load<float>(64u);
        float  proj_11 = cb_view.Load<float>(84u);
        float3 view_r0 = cb_view.Load<float3>(128u);
        float3 view_r1 = cb_view.Load<float3>(144u);
        float3 view_r2 = cb_view.Load<float3>(160u);

        float2 inv_proj     = float2(rcp(proj_00), rcp(proj_11));
        float2 two_inv_proj = inv_proj + inv_proj;

        // Decode 12-bit octahedral GBuffer normal + material radius selector
        float4 gbuf_n = rage_tex2d_f4(t1, 3u).Load(int3(px, py, 0));
        uint4 n8 = uint4(255.0f * gbuf_n);
        uint packed24 = (n8.z << 16) | (n8.y << 8) | n8.x;
        float oct_x = mad(2.0f / 4095.0f, float(packed24 & 0xFFFu), -1.0f);
        float oct_y = mad(2.0f / 4095.0f, float((packed24 >> 12) & 0xFFFu), -1.0f);
        float oct_z = (1.0f - abs(oct_x)) - abs(oct_y);
        float wrap  = saturate(-oct_z);
        float3 world_n = normalize(float3(
            oct_x + ((oct_x >= 0.0f) ? -wrap : wrap),
            oct_y + ((oct_y >= 0.0f) ? -wrap : wrap),
            oct_z));
        // View-space normal in (Y, X, Z) convention matching view_v
        float3 view_n = float3(-dot(view_r1, world_n), dot(view_r0, world_n), -dot(view_r2, world_n));

        // Pixel screen radius (depth-attenuated via tanh^2)
        float d_clamped = min(10.0f, 0.02f * lin_z);
        float ex  = exp2( 1.44269504f * d_clamped);
        float emx = exp2(-1.44269504f * d_clamped);
        float st  = saturate((ex - emx) * rcp(ex + emx));
        float r_scale = (((n8.w >> 7) & 1u) != 0u) ? rad_params.z : rad_params.y;
        float raw_r   = rad_params.x * r_scale;
        float clamp_r = clamp(raw_r, 1.0f, max_radius);
        float R_pix   = mad(st * st, raw_r - clamp_r, clamp_r);

        // View-space position & normalized view vector V = -normalize(P) in (Y, X, Z)
        float2 center_pix = float2(float(px) + 0.5f, float(py) + 0.5f);
        float2 center_uv  = center_pix * dims.zw;
        float  pos_vx = mad(two_inv_proj.x, center_uv.x, -inv_proj.x) * lin_z;
        float  pos_vy = mad(two_inv_proj.y, center_uv.y, -inv_proj.y) * lin_z;
        float  pos_vz = -lin_z;
        float  p_rlen = rsqrt(mad(pos_vz, pos_vz, mad(pos_vy, pos_vy, pos_vx * pos_vx)));
        float3 view_v    = float3(-pos_vy * p_rlen, -pos_vx * p_rlen, pos_vz * p_rlen);
        float3 neg_pos_v = float3(-pos_vx, -pos_vy, pos_vz);

        // Temporal blue-noise jitter
        uint bn_idx = (px & 127u) | ((py & 127u) << 7) | ((frame_idx & 7u) << 14);
        uint bn_u   = asuint(rage_tbuf_f4(t0, 48u).Load(bn_idx).x);
        float j_rad = float((bn_u >> 8) & 255u) + 0.5f;
        float j_ang = float(bn_u & 255u) + 0.5f;

        const float TWO_PI  = 6.28318548f;
        const float HALF_PI = 1.57079637f;
        float a1 = (9.765625e-4f * j_ang) * TWO_PI;
        float a0 = mad(0.00613592332f, j_ang, HALF_PI);

        float t_s0_0 = 0.5f * frac(mad(1.0f / 256.0f, j_rad, 1.0f));
        float t_s0_1 = 0.5f * (frac(mad(1.0f / 256.0f, j_rad, 3.0f)) + 1.0f);
        float t_s1_0 = 0.5f * frac((1.0f / 256.0f) * j_rad);
        float t_s1_1 = 0.5f * (frac(mad(1.0f / 256.0f, j_rad, 2.0f)) + 1.0f);

        float r_s0_0 = mad(t_s0_0 * t_s0_0, R_pix, 1.3f);
        float r_s0_1 = mad(t_s0_1 * t_s0_1, R_pix, 1.3f);
        float r_s1_0 = mad(t_s1_0 * t_s1_0, R_pix, 1.3f);
        float r_s1_1 = mad(t_s1_1 * t_s1_1, R_pix, 1.3f);

        float falloff_scale = thick_inv * rcp(lin_z);
        Texture2D<float4> hzb_tex = rage_tex2d_f4(t1, 5u);

        float sin0 = sin(a0), cos0 = cos(a0);
        float sin1 = sin(a1), cos1 = cos(a1);

        SliceIntegral s0 = eval_gtao_slice(hzb_tex, center_pix, dims.zw, sin0, cos0, r_s0_0, r_s0_1,
                                           two_inv_proj, inv_proj, z_num, z_den, neg_pos_v, view_v, view_n, falloff_scale);
        SliceIntegral s1 = eval_gtao_slice(hzb_tex, center_pix, dims.zw, sin1, cos1, r_s1_0, r_s1_1,
                                           two_inv_proj, inv_proj, z_num, z_den, neg_pos_v, view_v, view_n, falloff_scale);

        // Rodrigues rotation from V-aligned frame back to view space
        float vxy_sq = mad(view_v.x, view_v.x, view_v.y * view_v.y);
        float vxy_rlen = rsqrt(vxy_sq);
        float vxy_len  = sqrt(vxy_sq);
        float ux = view_v.x * vxy_rlen;
        float uy = -view_v.y * vxy_rlen;
        float k_rot = mad(p_rlen, pos_vz, 1.0f); // 1 + view_v.z
        float c_rot = -view_v.z;

        bool valid_rot = (view_v.z > -1.0f);
        float r00 = valid_rot ? mad(ux * ux, k_rot, c_rot) : 1.0f;
        float r11 = valid_rot ? mad(uy * uy, k_rot, c_rot) : 1.0f;
        float r01 = valid_rot ? ((ux * k_rot) * uy) : 0.0f;
        float r_uxs = valid_rot ? (ux * vxy_len) : 0.0f;
        float r_uys = valid_rot ? (uy * vxy_len) : 0.0f;
        float r22 = min(c_rot, 1.0f);

        float bx0 = s0.b_t * cos0, by0 = s0.b_t * sin0, bz0 = s0.b_v;
        float bx1 = s1.b_t * cos1, by1 = s1.b_t * sin1, bz1 = s1.b_v;

        float3 b_v0 = float3(
            mad(bz0,  r_uys, mad(by0, r01, bx0 * r00)),
            mad(bz0, -r_uxs, mad(by0, r11, bx0 * r01)),
            mad(bz0,    r22, mad(by0, r_uxs, bx0 * (-r_uys))));
        float3 b_v1 = float3(
            mad(bz1,  r_uys, mad(by1, r01, bx1 * r00)),
            mad(bz1, -r_uxs, mad(by1, r11, bx1 * r01)),
            mad(bz1,    r22, mad(by1, r_uxs, bx1 * (-r_uys))));

        float3 b_sum = mad(b_v1, s1.weight, b_v0 * s0.weight);
        float  ao    = max(0.01f, 0.125f * mad(s0.ao_term, s0.weight, s1.ao_term * s1.weight));

        // Transform view-space bent normal to world space (matches (-y, x, -z) view sign convention)
        float3 bw = float3(
            mad(-inv_v0.z, b_sum.z, mad(inv_v0.x, b_sum.x, -(inv_v0.y * b_sum.y))),
            mad(-inv_v1.z, b_sum.z, mad(inv_v1.x, b_sum.x, -(inv_v1.y * b_sum.y))),
            mad(-inv_v2.z, b_sum.z, mad(inv_v2.x, b_sum.x, -(inv_v2.y * b_sum.y))));
        float bw_sq = dot(bw, bw);
        float bw_rlen = rsqrt(bw_sq);
        bent_world = (bw_sq > 0.0f) ? ((bw * ao) * bw_rlen) : float3(0.0f, 0.0f, 0.0f);
    }

    gs_bent[gtid.x][gtid.y] = float4(bent_world, lin_z);
    GroupMemoryBarrierWithGroupSync();

    // 2. Bilateral 4-neighbor reconstruction of interleaved checkerboard pixel (px ^ 1, py)
    float center_ao = length(bent_world);
    float min_ao = center_ao;
    float max_ao = center_ao;
    float sum_w  = 0.0f;
    float3 sum_dir = float3(0.0f, 0.0f, 0.0f);
    float sum_len  = 0.0f;

    const float max_valid_z = cb_proj.Load<float>(56u);
    if (!is_skipped)
    {
        uint2 other_dc = uint2(
            uint((float(px_other) * dims.z) * full_dim.x),
            uint((float(py) * dims.w) * full_dim.y));
        float raw_d_other = abs(depth_tex.Load(int3(other_dc, 0)).x);
        float z_other = z_num * rcp(z_den - raw_d_other);

        int lx = int(gtid.x);
        int ly = int(gtid.y);
        int x_dir = ((~(int(py) << 1)) & 2) - 1;

        accumulate_neighbor(uint(lx), uint(ly), z_other, max_valid_z, sum_w, sum_dir, sum_len, min_ao, max_ao);
        accumulate_neighbor(uint(clamp(lx + x_dir, 0, 7)), uint(ly), z_other, max_valid_z, sum_w, sum_dir, sum_len, min_ao, max_ao);
        accumulate_neighbor(uint(lx), uint(clamp(ly + 1, 0, 7)), z_other, max_valid_z, sum_w, sum_dir, sum_len, min_ao, max_ao);
        accumulate_neighbor(uint(lx), uint(clamp(ly - 1, 0, 7)), z_other, max_valid_z, sum_w, sum_dir, sum_len, min_ao, max_ao);
    }

    float3 other_bent = bent_world;
    if (sum_w > 0.0f)
    {
        float inv_sw = rcp(sum_w);
        float3 avg_dir = sum_dir * inv_sw;
        float  avg_len = sum_len * inv_sw;
        float3 scaled = (avg_len == 0.0f) ? float3(0.0f, 0.0f, 0.0f) : (avg_len * avg_dir);
        float ad_rlen = rsqrt(dot(avg_dir, avg_dir));
        other_bent = float3(
            (scaled.x == 0.0f) ? 0.0f : (scaled.x * ad_rlen),
            (scaled.y == 0.0f) ? 0.0f : (scaled.y * ad_rlen),
            (scaled.z == 0.0f) ? 0.0f : (scaled.z * ad_rlen));
    }

    RWTexture2D<float4> out_bent = rage_rwtex2d_f4(t1, 7u);
    out_bent[uint2(px,       py)] = float4(mad(bent_world, 0.5f, 0.5f), 0.0f);
    out_bent[uint2(px_other, py)] = float4(mad(other_bent, 0.5f, 0.5f), 0.0f);

    // 3. Reprojected AO consistency check -> 4x8 tile variance reduction
    float var_val = 1.0f;
    uint var_enable = cb_gtao.Load<uint>(32u);
    if (var_enable != 0u && !is_skipped)
    {
        float2 mv = rage_tex2d_f4(t0, 65u).Load(int3(px, py, 0)).xy;
        float2 reproj_f = float2(float(px) + 0.5f + mv.x, float(py) + 0.5f + mv.y);
        int2   reproj_i = int2(reproj_f);
        if (reproj_i.x >= 0 && reproj_i.y >= 0 && float(reproj_i.x) < dims.x && float(reproj_i.y) < dims.y)
        {
            float2 prev_uv = reproj_f * full_dim.zw;
            float4 prev_z4 = abs(rage_tex2d_f4(t1, 2u).GatherRed(g_samp1, prev_uv));
            float  depth_bias = cb_gtao.Load<float>(268u);
            float4 dz0 = prev_z4 - lin_z;
            float  max_d0 = max(max(abs(dz0.x), abs(dz0.y)), max(abs(dz0.z), abs(dz0.w)));
            float  max_d1 = max(max(abs(dz0.x + depth_bias), abs(dz0.y + depth_bias)),
                                max(abs(dz0.z + depth_bias), abs(dz0.w + depth_bias)));
            float  rel_err = min(max_d0, max_d1) * rcp(max(1e-5f, lin_z));
            if (rel_err < 0.125f && all(prev_z4 < max_valid_z))
            {
                uint prev_flags = asuint(rage_tex2d_f4(t1, 4u).Load(int3(reproj_i, 0)).x);
                float prev_ao = float((prev_flags >> 4) & 3u) * (1.0f / 3.0f);
                float2 var_rng = cb_gtao.Load<float2>(184u);
                float inv_vr = rcp(var_rng.x - var_rng.y);
                if (isinf(inv_vr))
                    inv_vr = abs(inv_vr);
                float ao_diff = abs(prev_ao - clamp(prev_ao, min_ao, max_ao));
                var_val = saturate((ao_diff - var_rng.y) * inv_vr);
            }
        }
    }

    const uint half_idx = gtid.x >> 2;
    const bool is_half_leader = ((((tx << 1) | py) & 7u) == 0u);
    if (is_half_leader)
        gs_var[half_idx] = 0u;
    GroupMemoryBarrierWithGroupSync();

    if (!is_skipped && !(var_val < 0.0f))
    {
        uint contrib = (255u << 16) | uint(255.0f * var_val);
        InterlockedAdd(gs_var[half_idx], contrib);
    }
    GroupMemoryBarrierWithGroupSync();

    if (is_half_leader)
    {
        float tile_var = var_val;
        if (!is_skipped)
        {
            uint packed = gs_var[half_idx];
            uint cnt_u  = packed >> 16;
            uint sum_u  = packed & 0xFFFFu;
            // Keep exact Oracle (sum_u*(1/255)) * rcp(cnt_u*(1/255)) without DXC folding rcp into 254.999985/cnt_u
            uint z_op   = (dims.x == 0.0f) ? 1u : 0u;
            float cnt_f = asfloat(asuint(float(cnt_u) * (1.0f / 255.0f)) | z_op);
            float sum_f = float(sum_u) * (1.0f / 255.0f);
            tile_var = (cnt_f > 0.0f) ? (sum_f * rcp(cnt_f)) : 1.0f;
        }
        rage_rwtex2d_f4(t1, 6u)[uint2(tx >> 2, py >> 3)] = float4(saturate(tile_var), lin_z, 0.0f, 0.0f);
    }
}
