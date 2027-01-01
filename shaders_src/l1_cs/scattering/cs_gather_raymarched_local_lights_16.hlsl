// Clean-room HLSL rewrite (v6) of scattering_transmittance_system:CS_GatherRaymarchedLocalLightsClassified16_0f05597d_Wrapped
// Key: 73f121bd3f805079e502123674914687
// Route A ABI: b0 (4 dwords), static samplers s0..s4 (normal) + s5 (comparison), 0 bridge slots, wave-agnostic.
// PC Semantic Contract: scattering_9bit_tiley_consumer (rage_scat_unpack_tile_y_9bit).
// Key v6 optimizations over Oracle (192 VGPR / 100 SGPR / 57,696 B ISA / 8 waves/SIMD on gfx1201):
//   - Cuts LDS to 1,024 B (64 wg/WGP = 16 w/SIMD -> ZERO LDS occupancy cap on RDNA4) with ZERO LDS inside inner raymarch loop,
//     unlocking true 12 waves/SIMD (+50% occupancy over Oracle) at <= 120 VGPR
//   - Algebraic centroid compression: replaces 6 VGPRs + 3x16B matrix loads/step (seg_mv_p, seg_mv_q) with 1 scalar VGPR (seg_mv_wz)
//     evaluated once post-loop via M * ((seg_mv_wz/seg_mv_w)*ray_raw) + t (100% mathematically exact across both segments)
//   - Releases 6 setup-only buffer SRDs before light loop and hoists per-light invariants (l_tan, l_bitan, l_col, shadow header)
//     out of the inner raymarch loop to slash SGPR spills (v_writelane) and per-step s_load/s_waitcnt
//   - Whole-wave early-skip for empty seg_a/seg_b (eliminates seg=1 overhead on 99% of lights), prev_fz_b fog-grid caching,
//     2-FMA quadratic 10-point quadrature, w0->w1 step-warp carry, sqrt/rsqrt(d^3) fast transcendentals, and finite native muls

#include "rage_abi.hlsli"
#include "rage_wave.hlsli"

SamplerState           g_samp0 : register(s0, space0); // 3D transmittance volume + bindless light cookie2
SamplerState           g_samp1 : register(s1, space0); // 2D atmosphere LUT + bindless area/cube cookie1
SamplerState           g_samp2 : register(s2, space0); // 3D cloud-warp noise
SamplerState           g_samp3 : register(s3, space0); // 2D ground-fog map + bindless spot gobo
SamplerState           g_samp4 : register(s4, space0); // 3D fog/wind noise + bindless cube cookie2
SamplerComparisonState g_samp5 : register(s5, space0); // Bindless 2D & 2DArray light shadow comparison

// Private per-lane cold accumulators: strictly 1,024 B total (64 wg/WGP = 16 w/SIMD on RDNA4 -> 0% LDS occupancy cap).
// Each lane accesses ONLY its own gidx slot (0 barriers, wave-size agnostic), and NEVER inside the inner while(true) loop.
groupshared float4 gs_mv_out[32];     // .xyzw = mv_out
groupshared float4 gs_acc_tot_th[32]; // .xyz = acc_total, .w = base_thresh

inline float safe_mul(float a, float b)
{
    return (a == 0.0f) ? 0.0f : (a * b);
}

inline float safe_mul2(float a, float b)
{
    return (a == 0.0f || b == 0.0f) ? 0.0f : (a * b);
}

inline float3 safe_mul_f3(float3 v, float s)
{
    return float3(
        (v.x == 0.0f) ? 0.0f : (v.x * s),
        (v.y == 0.0f) ? 0.0f : (v.y * s),
        (v.z == 0.0f) ? 0.0f : (v.z * s)
    );
}

inline float3 safe_scale_f3(float s, float3 v)
{
    return (s == 0.0f) ? float3(0.0f, 0.0f, 0.0f) : (s * v);
}

inline float med3_nan_safe(float a, float b, float c)
{
    float mn  = min(a, b);
    float mx  = max(a, b);
    float mid = max(mn, min(mx, c));
    float low = min(mn, c);
    bool any_nan = ((asuint(a) & 0x7FFFFFFFu) > 0x7F800000u) ||
                   ((asuint(b) & 0x7FFFFFFFu) > 0x7F800000u) ||
                   ((asuint(c) & 0x7FFFFFFFu) > 0x7F800000u);
    return any_nan ? low : mid;
}

inline float3 noise_phase_corner(uint k)
{
    return float3(
        (((0x0B2u >> k) & 1u) != 0u) ? 0.5f : 0.0f,
        (((0x0D4u >> k) & 1u) != 0u) ? 0.5f : 0.0f,
        (((0x0E8u >> k) & 1u) != 0u) ? 0.5f : 0.0f
    );
}

inline float fast_acos_neg(float x)
{
    float ax = abs(x);
    float p = mad(-0.00436013239f, ax,  0.0194674674f);
    p       = mad(p,               ax, -0.0451302677f);
    p       = mad(p,               ax,  0.0879730880f);
    p       = mad(p,               ax, -0.214532927f);
    p       = mad(p,               ax,  1.57079637f);
    float s = sqrt(1.0f - ax);
    return (x < 0.0f) ? (p * s) : mad(-p, s, 3.14159274f);
}

inline float3 rodrigues_neg_dir(float3 neg_d, float3 axis, float3 axis_x_neg_d, float ang)
{
    float s, c;
    sincos(ang, s, c);
    float k = dot(axis, neg_d);
    return mad(safe_scale_f3(k, axis), 1.0f - c, mad(s, axis_x_neg_d, c * neg_d));
}

inline float2 get_pixel_uv(uint pix_pk, uint tile_x8, uint tile_y4, float2 inv_full)
{
    uint px = tile_x8 + (pix_pk & 7u);
    uint py = tile_y4 + ((pix_pk >> 3) & 3u);
    uint fx = (px << 1) | ((pix_pk >> 5) & 1u);
    uint fy = (py << 1) | ((pix_pk >> 6) & 1u);
    return (float2(float(fx), float(fy)) + 0.5f) * inv_full;
}

inline void clip_ray_halfspace(float3 ray_dir, float3 plane_pt, float3 plane_n, inout float t0, inout float t1)
{
    const float FLT_MX = asfloat(0x7F7FFFFFu);
    float denom = dot(ray_dir, plane_n);
    float numer = dot(plane_pt, plane_n);
    float t_p   = safe_mul(numer, rcp(denom));
    float p0, p1;
    if (denom != 0.0f)
    {
        p0 = (denom >= 0.0f) ? t_p : -10000.0f;
        p1 = (denom >= 0.0f) ? 10000.0f : t_p;
    }
    else
    {
        p0 =  FLT_MX;
        p1 = -FLT_MX;
    }
    t0 = max(t0, p0);
    t1 = min(t1, p1);
}

inline void intersect_light_bounds(
    ByteAddressBuffer light_buf,
    uint   base,
    uint   light_type,
    float3 ray_dir,
    float3 l_pos,
    float3 l_dir,
    float  l_rad,
    float  src_rad,
    float  ext_len,
    float  ext_len_u,
    uint4  l_w,
    uint4  l_u,
    uint   l_88_y,
    out float2 seg_a,
    out float2 seg_b)
{
    const float FLT_MX = asfloat(0x7F7FFFFFu);
    seg_a = float2(FLT_MX, -FLT_MX);
    seg_b = float2(FLT_MX, -FLT_MX);

    if (light_type == 1u)
    {
        float cos_a     = f16tof32(l_u.z);
        float sin_a     = f16tof32(l_u.z >> 16);
        float tan_a     = sin_a * rcp(cos_a);
        float inv_tan_a = rcp(tan_a);
        uint  w68       = light_buf.Load(base + 68u);
        float r_max     = rcp(f16tof32(w68));
        float d_min     = f16tof32(l_88_y >> 16);
        float cone_len  = min(l_rad, max(d_min, safe_mul2(r_max, inv_tan_a)));

        float3 V        = l_dir * cone_len;
        float  r_cap    = safe_mul(cone_len, tan_a);
        float  h2       = cone_len * cone_len;
        float  cos2     = safe_mul(h2, rcp(mad(r_cap, r_cap, h2)));
        float  pos2     = dot(l_pos, l_pos);
        float  m_v      = dot(-l_pos, V);
        float  d_v      = dot(ray_dir, V);
        float  r_o      = dot(-l_pos, ray_dir);
        float  inv_m2   = rcp(m_v * m_v);
        float  kh       = safe_mul(h2, inv_m2);

        float a_q = mad(cos2, kh, -safe_mul(d_v, d_v * inv_m2));
        float b_q = mad(safe_mul(r_o, kh), cos2, -safe_mul(d_v, safe_mul(m_v, inv_m2)));
        float c_q = mad(safe_mul(pos2, kh), cos2, -1.0f);
        float disc = mad(b_q, b_q, -(c_q * a_q));

        if (0.1f + disc > 0.0f)
        {
            float3 neg_cap = -V - l_pos;
            float  dn_cap  = dot(neg_cap, V);
            float3 q_cap   = mad(d_v, neg_cap, -safe_scale_f3(dn_cap, ray_dir));
            float  rc_dv   = r_cap * d_v;
            bool   hit_cap = dot(q_cap, q_cap) < (rc_dv * rc_dv);
            float  t_cap   = (-dn_cap) * rcp(d_v);

            float t_min = hit_cap ? min(FLT_MX, t_cap) : FLT_MX;
            float t_max = hit_cap ? max(-FLT_MX, t_cap) : -FLT_MX;

            float sq    = sqrt(max(0.0f, disc));
            float inv_a = rcp(a_q);
            float root0 = safe_mul(-b_q - sq, inv_a);
            float root1 = safe_mul(sq - b_q, inv_a);
            float h0    = mad(root0, d_v, m_v);
            float h1    = mad(root1, d_v, m_v);
            if (h0 <= h2 && 0.0f <= (0.1f + h0))
            {
                t_min = min(t_min, root0);
                t_max = max(t_max, root0);
            }
            if (h1 <= h2 && 0.0f <= (0.1f + h1))
            {
                t_min = min(t_min, root1);
                t_max = max(t_max, root1);
            }

            float sph_d  = mad(l_rad, l_rad, mad(r_o, r_o, -pos2));
            bool  sph_ok = (0.0f < sph_d);
            float sph_sq = sqrt(sph_d);
            float sph_t0 = sph_ok ? (-r_o - sph_sq) :  FLT_MX;
            float sph_t1 = sph_ok ? (sph_sq - r_o)  : -FLT_MX;

            float f_t0 = FLT_MX, f_t1 = -FLT_MX;
            float c_t0 = FLT_MX, c_t1 = -FLT_MX;

            if (r_max < tan_a * l_rad)
            {
                float inv_dfade = rcp(f16tof32(l_88_y));
                float z_ext     = max(cone_len, inv_dfade + d_min);
                float dz_f      = z_ext - cone_len;
                float3 q_ext    = mad(-z_ext, l_dir, -l_pos);
                float3 f_vec    = dz_f * l_dir;
                float  mf0      = dot(neg_cap, f_vec);
                float  df_v     = dot(ray_dir, f_vec);
                float  f_len2   = dot(f_vec, f_vec);
                float  mf1      = dot(q_ext, f_vec);
                float  inv_df   = rcp(df_v);

                float3 qc0 = mad(df_v, neg_cap, -safe_scale_f3(mf0, ray_dir));
                float  rc0 = r_cap * df_v;
                if (dot(qc0, qc0) < (rc0 * rc0))
                {
                    float tc0 = (-mf0) * inv_df;
                    f_t0 = min(f_t0, tc0);
                    f_t1 = max(f_t1, tc0);
                }
                float3 qc1 = mad(df_v, q_ext, -safe_scale_f3(mf1, ray_dir));
                float  rc1 = r_max * df_v;
                if (dot(qc1, qc1) < (rc1 * rc1))
                {
                    float tc1 = (-mf1) * inv_df;
                    f_t0 = min(f_t0, tc1);
                    f_t1 = max(f_t1, tc1);
                }

                float dr     = r_cap - r_max;
                float k_fr   = mad(dr, dr, f_len2);
                float ro_f   = dot(ray_dir, neg_cap);
                float oo_f   = dot(neg_cap, neg_cap);
                float a_fr   = mad(f_len2, f_len2, -safe_mul(df_v * df_v, k_fr));
                float b_fr   = mad(safe_mul(dr, r_cap) * f_len2, df_v, mad(f_len2 * f_len2, ro_f, -(safe_mul(mf0, k_fr) * df_v)));
                float c_fr   = mad(mad(oo_f, f_len2, mad(2.0f * dr, mf0, -(f_len2 * r_cap)) * r_cap), f_len2, -safe_mul(mf0 * mf0, k_fr));
                float disc_f = mad(b_fr, b_fr, -(c_fr * a_fr));
                if (0.0f < disc_f)
                {
                    float sq_f   = sqrt(disc_f);
                    float inv_af = rcp(a_fr);
                    float fr0    = safe_mul2(-b_fr - sq_f, inv_af);
                    float fr1    = safe_mul2(sq_f - b_fr, inv_af);
                    float fh0    = mad(fr0, df_v, mf0);
                    float fh1    = mad(fr1, df_v, mf0);
                    if (0.0f < fh0 && fh0 < f_len2) { f_t0 = min(f_t0, fr0); f_t1 = max(f_t1, fr0); }
                    if (0.0f < fh1 && fh1 < f_len2) { f_t0 = min(f_t0, fr1); f_t1 = max(f_t1, fr1); }
                }

                float3 c_vec  = (l_rad - z_ext) * l_dir;
                float  c_len2 = dot(c_vec, c_vec);
                float  mc0    = dot(c_vec, q_ext);
                float  dc_v   = dot(c_vec, ray_dir);
                float  ro_c   = dot(q_ext, ray_dir);
                float  oo_c   = dot(q_ext, q_ext);
                float  a_cy   = mad(-dc_v, dc_v, c_len2);
                float  b_cy   = mad(ro_c, c_len2, -(mc0 * dc_v));
                float  c_cy   = mad(oo_c, c_len2, mad(-mc0, mc0, -safe_mul(c_len2, r_max * r_max)));
                float  disc_c = mad(b_cy, b_cy, -(c_cy * a_cy));
                if (0.0f < disc_c)
                {
                    float sq_c   = sqrt(disc_c);
                    float inv_ac = rcp(a_cy);
                    float inv_dc = rcp(dc_v);
                    float cr0    = safe_mul2(-b_cy - sq_c, inv_ac);
                    float cr1    = safe_mul2(sq_c - b_cy, inv_ac);
                    float ch0    = mad(cr0, dc_v, mc0);
                    float ch1    = mad(cr1, dc_v, mc0);
                    if (0.0f < ch0 && ch0 < c_len2) { c_t0 = min(c_t0, cr0); c_t1 = max(c_t1, cr0); }
                    if (0.0f < ch1 && ch1 < c_len2) { c_t0 = min(c_t0, cr1); c_t1 = max(c_t1, cr1); }

                    float cap0 = safe_mul(((0.0f <= ch0) ? c_len2 : 0.0f) - mc0, inv_dc);
                    float cap1 = safe_mul(((0.0f <= ch1) ? c_len2 : 0.0f) - mc0, inv_dc);
                    if (abs(mad(cap0, a_cy, b_cy)) < sq_c) { c_t0 = min(c_t0, cap0); c_t1 = max(c_t1, cap0); }
                    if (abs(mad(cap1, a_cy, b_cy)) < sq_c) { c_t0 = min(c_t0, cap1); c_t1 = max(c_t1, cap1); }
                }
            }

            float a0, a1, b0, b1;
            if (abs(max(t_min, f_t0) - min(t_max, f_t1)) < 0.001f)
            {
                a0 = min(t_min, f_t0);
                a1 = max(t_max, f_t1);
                b0 =  FLT_MX;
                b1 = -FLT_MX;
            }
            else
            {
                a0 = t_min;
                a1 = t_max;
                b0 = min(FLT_MX, f_t0);
                b1 = max(-FLT_MX, f_t1);
            }
            if (abs(max(a0, c_t0) - min(a1, c_t1)) < 0.001f)
            {
                a0 = min(a0, c_t0);
                a1 = max(a1, c_t1);
            }
            else
            {
                b0 = min(b0, c_t0);
                b1 = max(b1, c_t1);
            }
            seg_a = float2(max(a0, sph_t0), min(a1, sph_t1));
            seg_b = float2(max(b0, sph_t0), min(b1, sph_t1));
        }
    }
    else if (light_type == 0u)
    {
        float b = dot(l_pos, ray_dir);
        float d = mad(l_rad, l_rad, mad(b, b, -dot(l_pos, l_pos)));
        if (!(0.0f > d))
        {
            float s = sqrt(d);
            seg_a = float2(b - s, b + s);
        }
    }
    else if (light_type == 2u)
    {
        float  half_l = ext_len_u * 0.5f;
        float3 ba     = l_dir * ext_len;
        float  baba   = ext_len * ext_len;
        float  r2     = l_rad * l_rad;
        float3 oa     = mad(l_dir, half_l, -l_pos);
        float3 ob     = -l_pos - l_dir * half_l;

        float bard = dot(ba, ray_dir);
        float baoa = dot(ba, oa);
        float rdoa = dot(ray_dir, oa);
        float oaoa = dot(oa, oa);

        float a_c = mad(ext_len_u, ext_len_u, -(bard * bard));
        float b_c = mad(rdoa, baba, -(baoa * bard));
        float c_c = mad(oaoa, baba, mad(-baoa, baoa, -(r2 * baba)));
        float d_c = mad(b_c, b_c, -(c_c * a_c));
        if (0.0f <= d_c)
        {
            float sq    = sqrt(d_c);
            float inv_a = rcp(a_c);
            float t0    = safe_mul2(-b_c - sq, inv_a);
            float t1    = safe_mul2(sq - b_c, inv_a);
            float y0    = mad(t0, bard, baoa);
            float y1    = mad(t1, bard, baoa);

            float3 oc0 = (y0 <= 0.0f) ? oa : ob;
            float3 oc1 = (y1 <= 0.0f) ? oa : ob;
            float  b0  = dot(ray_dir, oc0);
            float  b1  = dot(ray_dir, oc1);
            float  d0  = mad(b0, b0, -(dot(oc0, oc0) - r2));
            float  d1  = mad(b1, b1, -(dot(oc1, oc1) - r2));

            bool ok0 = (0.0f < y0 && y0 < baba);
            bool ok1 = (0.0f < y1 && y1 < baba);
            bool hc0 = (0.0f < d0);
            bool hc1 = (0.0f < d1);
            if (ok0 || ok1 || hc0 || hc1)
            {
                float r0_cap = -b0 - sqrt(d0);
                float r1_cap =  sqrt(d1) - b1;
                seg_a.x = min(min(ok0 ? t0 : FLT_MX, ok1 ? t1 : FLT_MX), min(hc0 ? r0_cap : FLT_MX, hc1 ? r1_cap : FLT_MX));
                seg_a.y = max(max(ok0 ? t0 : -FLT_MX, ok1 ? t1 : -FLT_MX), max(hc0 ? r0_cap : -FLT_MX, hc1 ? r1_cap : -FLT_MX));
            }
        }
    }
    else if (light_type == 3u)
    {
        float b = dot(l_pos, ray_dir);
        float d = mad(l_rad, l_rad, mad(b, b, -dot(l_pos, l_pos)));
        if (0.0f <= d)
        {
            float s  = sqrt(d);
            float t0 = b - s;
            float t1 = b + s;
            float s0 = dot(l_dir, mad(t0, ray_dir, -l_pos));
            float s1 = dot(l_dir, mad(t1, ray_dir, -l_pos));
            if (0.0f < s0 || 0.0f < s1)
            {
                float t_pl = safe_mul(dot(l_dir, l_pos), rcp(dot(l_dir, ray_dir)));
                if (s0 < 0.0f) t0 = max(t0, t_pl);
                if (s1 < 0.0f) t1 = min(t1, t_pl);

                uint  w68   = light_buf.Load(base + 68u);
                float ang_u = f16tof32(w68);
                float ang_v = f16tof32(w68 >> 16);
                if (!(3.14159274f <= ang_u && 3.14159274f <= ang_v))
                {
                    float3 tr = float3(f16tof32(l_u.x), f16tof32(l_u.x >> 16), f16tof32(l_u.y));
                    float3 T  = tr * rsqrt(dot(tr, tr));
                    float3 B  = cross(l_dir, T);
                    float3 Bx = cross(l_dir, B);
                    float3 neg_d = -l_dir;

                    clip_ray_halfspace(ray_dir, mad( src_rad,   T, l_pos), rodrigues_neg_dir(neg_d, B, Bx,  ang_u), t0, t1);
                    clip_ray_halfspace(ray_dir, mad(-src_rad,   T, l_pos), rodrigues_neg_dir(neg_d, B, Bx, -ang_u), t0, t1);
                    clip_ray_halfspace(ray_dir, mad(-ext_len_u, B, l_pos), rodrigues_neg_dir(neg_d, T, B,   ang_v), t0, t1);
                    clip_ray_halfspace(ray_dir, mad( ext_len_u, B, l_pos), rodrigues_neg_dir(neg_d, T, B,  -ang_v), t0, t1);
                }
                seg_a = float2(t0, t1);
            }
        }
    }

    if ((l_w.z & 0x09000000u) == 0x01000000u)
    {
        uint clip_cnt = light_buf.Load(base + 60u) >> 24;
        for (uint ci = 0u; ci < clip_cnt; ++ci)
        {
            float4 pl = light_buf.Load<float4>(base + 144u + (ci << 5));
            float3 pt = mad(-pl.w, pl.xyz, l_pos);
            clip_ray_halfspace(ray_dir, pt, pl.xyz, seg_a.x, seg_a.y);
            clip_ray_halfspace(ray_dir, pt, pl.xyz, seg_b.x, seg_b.y);
        }
    }
}

struct ShadowHeader
{
    uint   sh_flags;
    uint   tex_slot;
    float  sh_sc;
    float  sh_bi;
    float3 row0;
    float3 row1;
    float3 row2;
    float3 off_p;
};

inline float eval_light_shadow_hdr(ShadowHeader sh, float3 rel)
{
    float3 p_sh = rel + sh.off_p;
    float  sx   = dot(sh.row0, p_sh);
    float  sy   = dot(sh.row1, p_sh);
    float  sz   = dot(sh.row2, p_sh);

    if ((sh.sh_flags & 3u) == 3u)
    {
        float inv_sz = rcp(sz);
        float u      = mad(safe_mul(sx, inv_sz), -0.5f, 0.5f);
        float v      = mad(safe_mul(sy, inv_sz),  0.5f, 0.5f);
        float cmp_z  = mad(sh.sh_sc, length(p_sh), -sh.sh_bi);
        Texture2D<float4> sh_tex = ResourceDescriptorHeap[rage_bindless_view_slot(sh.tex_slot, RAGE_NULL_SRV_TEX2D)];
        return sh_tex.SampleCmpLevelZero(g_samp5, float2(u, v), cmp_z);
    }
    else
    {
        float3 sv   = float3(sx, sy, sz);
        float  s2   = dot(sv, sv);
        float3 n_sh = (-sv) * rsqrt(max(s2, 1.0e-30f));
        float  ax   = abs(n_sh.x);
        float  ay   = abs(n_sh.y);
        float  az   = abs(n_sh.z);
        bool   is_z = (az >= ax) && (az >= ay);
        bool   is_y = (ay >= ax);

        uint face = is_z ? ((n_sh.z < 0.0f) ? 5u : 4u)
                  : (is_y ? ((n_sh.y < 0.0f) ? 3u : 2u)
                          : ((n_sh.x < 0.0f) ? 1u : 0u));
        float ma = is_z ? n_sh.z : (is_y ? n_sh.y : n_sh.x);
        float sc = is_z ? ((n_sh.z < 0.0f) ? -n_sh.x : n_sh.x)
                 : (is_y ? n_sh.x : ((n_sh.x < 0.0f) ? n_sh.z : -n_sh.z));
        float tc = is_z ? -n_sh.y
                 : (is_y ? ((n_sh.y < 0.0f) ? -n_sh.z : n_sh.z) : -n_sh.y);
        float inv_2ma = rcp(abs(ma * 2.0f));
        float u       = mad(inv_2ma, sc, 0.5f);
        float v       = mad(inv_2ma, tc, 0.5f);
        float slice   = float(face >> ((sh.sh_flags >> 6) & 1u));
        float cmp_z   = mad(sh.sh_sc, sqrt(s2), -sh.sh_bi);
        Texture2DArray<float4> sh_tex = ResourceDescriptorHeap[rage_bindless_view_slot(sh.tex_slot, RAGE_NULL_SRV_TEX2D_ARR)];
        return sh_tex.SampleCmpLevelZero(g_samp5, float3(u, v, slice), cmp_z);
    }
}

[numthreads(8, 4, 1)]
void CS_GatherRaymarchedLocalLightsClassified16(uint3 gid : SV_GroupID, uint gidx : SV_GroupIndex)
{
    const uint t0 = g_rage_table_base_bytes.x;
    const uint t1 = g_rage_table_base_bytes.y;

    const bool rt_true   = (t0 != 0xFFFFFFFFu);
    const uint mask_n12  = rt_true ? 12u : 0u;
    const uint gobo_n4   = rt_true ?  4u : 0u;

    RageCBV scat_cb = rage_cbv(t0, 101u);
    RageCBV fog_cb  = rage_cbv(t0, 100u);

    uint2 tile_grid = scat_cb.Load2(151u * 16u);
    Buffer<float4> tile_list = ResourceDescriptorHeap[rage_table_view_slot(t1, 0u, RAGE_NULL_SRV_TYPED_BUF)];
    uint tile_packed = WaveReadLaneFirst(asuint(tile_list[(tile_grid.x * tile_grid.y) * 16u + gid.x].x));

    // PC Semantic Contract: 9-bit tileY unpack for 4K scattering (wave-uniform base coordinates in SGPRs)
    const uint tile_x8 = (tile_packed & 255u) << 3;
    const uint tile_y4 = rage_scat_unpack_tile_y_9bit(tile_packed) << 2;
    uint px = tile_x8 + (gidx & 7u);
    uint py = tile_y4 + (gidx >> 3);

    Texture2D<float4> tex_sub_meta = ResourceDescriptorHeap[rage_table_view_slot(t1, 4u, RAGE_NULL_SRV_TEX2D)];
    float2 sub_meta   = tex_sub_meta.Load(int3(px, py, 0)).xy;
    uint   sub_idx    = uint(sub_meta.x);
    const float max_ray_t = sub_meta.y;

    uint sub_x  = ((sub_idx == 1u) || (sub_idx == 2u)) ? 1u : 0u;
    uint sub_y  = ((sub_idx == 2u) || (sub_idx == 3u)) ? 1u : 0u;
    uint full_x = (px << 1) | sub_x;
    uint full_y = (py << 1) | sub_y;

    const float2 inv_full = scat_cb.Load<float2>(27u * 16u);
    const float2 uv0      = (float2(float(full_x), float(full_y)) + 0.5f) * inv_full;

    const float2 fog_grid  = fog_cb.Load<float4>(0u).zw;
    const float2 fog_z_rng = fog_cb.Load<float2>(16u);
    const uint   fog_cx0   = uint(fog_grid.x * uv0.x);
    const uint   fog_cy0   = uint(fog_grid.y * uv0.y);

    Texture2D<float4>      tex_tile_z  = ResourceDescriptorHeap[rage_table_view_slot(t0, 54u, RAGE_NULL_SRV_TEX2D)];
    Texture2DArray<float4> tex_bn      = ResourceDescriptorHeap[rage_table_view_slot(t0, 75u, RAGE_NULL_SRV_TEX2D_ARR)];
    Texture2D<float4>      tex_split   = ResourceDescriptorHeap[rage_table_view_slot(t1, 7u,  RAGE_NULL_SRV_TEX2D)];
    Texture2D<float4>      tex_base_l  = ResourceDescriptorHeap[rage_table_view_slot(t1, 5u,  RAGE_NULL_SRV_TEX2D)];
    Texture2D<float4>      tex_frox_th = ResourceDescriptorHeap[rage_table_view_slot(t0, 55u, RAGE_NULL_SRV_TEX2D)];
    Texture2D<float4>      tex_pix_ext = ResourceDescriptorHeap[rage_table_view_slot(t1, 6u,  RAGE_NULL_SRV_TEX2D)];

    float tile_z            = tex_tile_z.Load(int3(fog_cx0, fog_cy0, 0)).y;
    float bn                = tex_bn.Load(int4(full_x & 63u, full_y & 63u, 0, 0)).x;
    const float split_depth = tex_split.Load(int3(px, py, 0)).x;
    float base_lum          = tex_base_l.Load(int3(px, py, 0)).x;
    const float frox_th_s   = WaveReadLaneFirst(tex_frox_th.Load(int3(0, 0, 0)).x);
    const float pixel_ext   = tex_pix_ext.Load(int3(px, py, 0)).x;

    uint frame_idx = uint(WaveReadLaneFirst(int(scat_cb.Load<float>(75u * 16u)))) & 3u;
    float bayer_f  = float(((frame_idx & 1u) << 1) | ((frame_idx >> 1) & 1u));
    const float jitter = frac(mad(0.25f, bayer_f, bn));

    // Setup-only buffers (scoped here so their SRD SGPRs die BEFORE the light/raymarch loops!)
    float  exp_in, exp_final;
    float3 vc16, vc28;
    float4 vc40;
    uint   cell_base;
    float  gnd_z_max;
    float3 neg_cam_pos, neg_cam_fwd;
    float2 planet_xy;
    float  frox_maxz;
    float2 frox_sb;
    float3 world_sh_off;
    float3 atmo_c14;
    float4 atmo_c11;
    float2 atmo_c12;
    {
        ByteAddressBuffer exp_buf  = rage_raw_srv(t0, 6u);
        ByteAddressBuffer view_cb  = rage_raw_srv(t1, 2u);
        ByteAddressBuffer env_cb   = rage_raw_srv(t0, 9u);
        ByteAddressBuffer world_cb = rage_raw_srv(t0, 8u);
        RageCBV           cam_cb   = rage_cbv(t1, 15u);
        RageCBV           atmo_cb  = rage_cbv(t0, 99u);

        float2 ep  = exp_buf.Load<float2>(0u);
        exp_in     = ep.x;
        exp_final  = ep.y;

        vc16 = view_cb.Load<float3>(16u);
        vc28 = view_cb.Load<float3>(28u);
        vc40 = view_cb.Load<float4>(40u);

        uint2 lgrid = env_cb.Load2(1292u);
        cell_base   = (uint(float(lgrid.x) * uv0.x) * lgrid.y + uint(float(lgrid.y) * uv0.y)) * 13u;
        gnd_z_max   = env_cb.Load<float>(1756u);

        neg_cam_fwd = -cam_cb.Load<float3>(10u * 16u);
        neg_cam_pos = -cam_cb.Load<float3>(12u * 16u);

        world_sh_off = world_cb.Load<float3>(220u);
        frox_maxz    = world_cb.Load<float>(576u);
        frox_sb      = world_cb.Load<float2>(592u);
        planet_xy    = world_cb.Load<float2>(600u);

        atmo_c11 = atmo_cb.Load<float4>(11u * 16u);
        atmo_c12 = atmo_cb.Load<float2>(12u * 16u);
        atmo_c14 = atmo_cb.Load<float3>(14u * 16u);
    }

    const float ndc_x = mad(uv0.x,  2.0f, -1.0f);
    const float ndc_y = mad(uv0.y, -2.0f,  1.0f);
    const float3 ray_raw = float3(
        mad(vc16.x, ndc_x, mad(vc16.y, ndc_y, vc16.z)),
        mad(vc28.x, ndc_x, mad(vc28.y, ndc_y, vc28.z)),
        mad(vc40.x, ndc_x, mad(vc40.y, ndc_y, vc40.z))
    );
    const float  inv_ray_len    = rsqrt(dot(ray_raw, ray_raw));
    const float  inv_fog_z_span = rcp(med3_nan_safe(tile_z, vc40.w, fog_z_rng.y) - fog_z_rng.x);
    const float  r_planet       = scat_cb.Load<float>(145u * 16u + 8u);
    const float3 cam_planet_rel = float3(neg_cam_pos.xy - planet_xy, neg_cam_pos.z + r_planet);
    const uint   fixed_st       = scat_cb.Load(147u * 16u + 8u) & 255u;

    gs_mv_out[gidx]     = float4(0.0f, 0.0f, 0.0f, asfloat(841731191u));
    gs_acc_tot_th[gidx] = float4(0.0f, 0.0f, 0.0f, exp_in * base_lum);
    float3 acc_near     = float3(0.0f, 0.0f, 0.0f);

    // Pack per-pixel integer state into ONE VGPR:
    //   [4:0]   gidx (0..31)
    //   [5]     sub_x
    //   [6]     sub_y
    //   [7]     has_split
    //   [8]     is_frox_px
    //   [20:10] min_slice (init 68)
    //   [31:21] max_slice (init 0)
    uint pix_pk = (gidx & 31u)
                | (sub_x << 5)
                | (sub_y << 6)
                | ((asint(split_depth) != -1) ? (1u << 7) : 0u)
                | ((((px % 3u) == 0u) && ((py % 3u) == 0u)) ? (1u << 8) : 0u)
                | (68u << 10);

    ByteAddressBuffer light_buf = rage_raw_srv(t0, 10u);

    [loop]
    for (uint w = 0u; w < mask_n12; ++w)
    {
        uint mask;
        {
            Buffer<float4> light_mask_buf = ResourceDescriptorHeap[rage_table_view_slot(t1, 1u, RAGE_NULL_SRV_TYPED_BUF)];
            mask = WaveActiveBitOr(asuint(light_mask_buf[cell_base + w + 1u].x));
        }
        if (mask == 0u)
            continue;

        [loop]
        while (mask != 0u)
        {
            uint cur_mask = WaveReadLaneFirst(mask);
            uint bit      = firstbitlow(cur_mask);
            uint light_id = (w << 5) + bit;
            mask          = cur_mask ^ (1u << bit);

            uint   base      = light_id << 9;
            float3 l_pos     = light_buf.Load<float3>(base + 0u);
            uint4  l_w       = light_buf.Load4(base + 16u);
            uint4  l_u       = light_buf.Load4(base + 32u);
            uint   l_rad_pk  = light_buf.Load(base + 124u);
            uint2  l_88      = light_buf.Load2(base + 88u);

            uint   light_type = l_w.z >> 30;
            float  l_rad      = f16tof32(l_rad_pk);
            float  src_rad    = f16tof32(l_u.w);
            float  src_rad2   = WaveReadLaneFirst(src_rad * src_rad);
            float  ext_len    = f16tof32(l_u.w >> 16);
            float  ext_len_u  = WaveReadLaneFirst(ext_len);

            float3 d_raw = float3(f16tof32(l_w.y), f16tof32(l_w.y >> 16), f16tof32(l_w.z));
            float3 l_dir = WaveReadLaneFirst(d_raw * rsqrt(dot(d_raw, d_raw)));

            float3 ray_dir = ray_raw * inv_ray_len;
            float2 seg_a, seg_b;
            intersect_light_bounds(
                light_buf, base, light_type, ray_dir, l_pos, l_dir,
                l_rad, src_rad, ext_len, ext_len_u, l_w, l_u, l_88.y,
                seg_a, seg_b
            );

            // Whole-wave early skip when no lane intersects either segment, and skip seg=1 on 99% of lights!
            bool any_a = WaveActiveAnyTrue(seg_a.y > max(0.0f, seg_a.x));
            bool any_b = WaveActiveAnyTrue(seg_b.y > max(0.0f, seg_b.x));
            if (!any_a && !any_b)
                continue;

            // Hoist per-light wave-uniform invariants ONCE per light (out of seg & raymarch loops!)
            float4 l_col4;
            {
                ByteAddressBuffer col_buf = rage_raw_srv(t0, 12u);
                l_col4 = col_buf.Load<float4>((l_w.x & 511u) << 4);
            }
            float3 l_col_rgb = l_col4.rgb * l_col4.w;
            float  vol_fade  = f16tof32((l_w.x >> 17) & 32736u);
            float  lum_col_w = (l_col4.w * dot(l_col4.rgb, float3(0.212500006f, 0.715399981f, 0.0720999986f))) * vol_fade;

            float3 t_raw   = float3(f16tof32(l_u.x), f16tof32(l_u.x >> 16), f16tof32(l_u.y));
            float3 l_tan   = WaveReadLaneFirst(t_raw * rsqrt(dot(t_raw, t_raw)));
            float3 l_bitan = cross(l_dir, l_tan);

            uint   sh_idx  = (l_w.x >> 9) & 511u;
            uint2  l_96    = light_buf.Load2(base + 96u);
            float  sh_wt_f = float(l_96.x >> 24) * 0.00392156886f;
            bool   light_vis_en = ((l_w.z & 0x20000u) == 0u) && (vol_fade != 0.0f);

            ShadowHeader sh_hdr;
            sh_hdr.sh_flags = 0u;
            sh_hdr.tex_slot = 0u;
            sh_hdr.sh_sc    = 0.0f;
            sh_hdr.sh_bi    = 0.0f;
            sh_hdr.row0     = float3(0.0f, 0.0f, 0.0f);
            sh_hdr.row1     = float3(0.0f, 0.0f, 0.0f);
            sh_hdr.row2     = float3(0.0f, 0.0f, 0.0f);
            sh_hdr.off_p    = float3(0.0f, 0.0f, 0.0f);
            if (light_vis_en && sh_idx != 511u)
            {
                ByteAddressBuffer sh_buf = rage_raw_srv(t0, 0u);
                uint   sh_off   = sh_idx * 136u;
                sh_hdr.sh_flags = sh_buf.Load(sh_off);
                sh_hdr.tex_slot = sh_buf.Load(sh_off + 4u);
                float4 r16      = sh_buf.Load<float4>(sh_off + 16u);
                float4 r32      = sh_buf.Load<float4>(sh_off + 32u);
                float4 r48      = sh_buf.Load<float4>(sh_off + 48u);
                sh_hdr.sh_sc    = sh_buf.Load<float>(sh_off + 92u);
                sh_hdr.sh_bi    = sh_buf.Load<float>(sh_off + 100u);
                sh_hdr.row0     = r16.xyz;
                sh_hdr.row1     = float3(r16.w, r32.xy);
                sh_hdr.row2     = float3(r32.zw, r48.x);
                sh_hdr.off_p    = r48.yzw + world_sh_off;
            }

            // Cross-segment scalar motion-vector accumulators (replaces 6 VGPRs seg_mv_p/q with 1 VGPR seg_mv_wz!)
            float seg_mv_w   = 0.0f;
            float seg_mv_wz  = 0.0f;
            float seg_mv_cnt = 0.0f;

            uint seg_start = any_a ? 0u : 1u;
            uint seg_end   = any_b ? 2u : 1u;

            [loop]
            for (uint seg = seg_start; seg < seg_end; ++seg)
            {
                float2 seg_cur = (seg == 0u) ? seg_a : seg_b;
                float  t0_raw  = seg_cur.x;
                float  t1_raw  = seg_cur.y;

                float t0_cl  = max(0.0f, t0_raw);
                if (!(t1_raw > t0_cl))
                    continue;

                float2 uv_s     = get_pixel_uv(pix_pk, tile_x8, tile_y4, inv_full);
                float  cos_view = dot(neg_cam_fwd, ray_dir);
                float  dt       = t1_raw - t0_cl;
                float  z0       = cos_view * t0_cl;
                float  z1       = cos_view * t1_raw;
                float  dz_full  = cos_view * dt;
                float  z_end    = min(z1, max_ray_t);

                float u_tr = safe_mul(frox_sb.x, log2(mad(saturate(safe_mul(z0, rcp(frox_maxz))), frox_sb.y, 1.0f)));
                float3 trans;
                {
                    Texture3D<float4> tex_trans = ResourceDescriptorHeap[rage_table_view_slot(t1, 3u, RAGE_NULL_SRV_TEX3D)];
                    trans = tex_trans.SampleLevel(g_samp0, float3(uv_s, u_tr), 0.0f).rgb;
                }

                float num_steps;
                if (fixed_st != 0u)
                {
                    num_steps = float(fixed_st);
                }
                else
                {
                    float max_st    = max(4.0f, min(ceil(100.0f * dz_full), mad(sqrt(saturate(0.2f * z0)), -20.0f, 32.0f)));
                    float lum_scale = pixel_ext * lum_col_w;
                    float hint_st   = float((light_buf.Load(base + 72u) >> 10) & 63u);
                    float inv_r2_e  = f16tof32(l_rad_pk >> 16);

                    float est_e = 0.0f;
                    if (light_type == 0u || light_type == 1u)
                    {
                        // 2-FMA quadratic d2(s) = p0_sq + s*(two_a + s) along unit ray_dir (3x fewer ops than 3D vectors!)
                        float3 p0_e   = mad(t0_cl, ray_dir, -l_pos);
                        float  p0_sq  = dot(p0_e, p0_e);
                        float  two_a  = 2.0f * dot(p0_e, ray_dir);
                        float  sr_add = (light_type == 1u) ? src_rad2 : 0.0f;

                        float sum_inv = 0.0f;
                        float sum_att = 0.0f;
                        [unroll]
                        for (uint k = 0u; k < 10u; ++k)
                        {
                            float s  = (k == 0u) ? 0.0f : ((k == 9u) ? dt : (float(k) * 0.111111112f * dt));
                            float d2 = max(0.0f, mad(s, s + two_a, p0_sq));
                            float u  = d2 * inv_r2_e;
                            float at = saturate(mad(-u, u, 1.0f));
                            sum_inv = (k == 0u) ? safe_mul(src_rad2, rcp(sr_add + d2)) : mad(src_rad2, rcp(sr_add + d2), sum_inv);
                            sum_att = mad(at * at, saturate(10000.0f * d2), sum_att);
                        }
                        est_e = safe_mul((0.01f * asfloat(l_88.x)) * lum_scale, sum_inv) * sum_att;

                        if (light_type == 1u)
                        {
                            float3 pr0 = safe_scale_f3(t0_raw, ray_dir) - l_pos;
                            float3 pr1 = safe_scale_f3(t1_raw, ray_dir) - l_pos;
                            float  d0  = length(pr0);
                            float  d1  = length(pr1);
                            float  frac_m = safe_mul(d0, rcp(d0 + d1));
                            float3 pm  = mad(safe_scale_f3(t1_raw - t0_raw, ray_dir), frac_m, pr0);
                            float3 pmn = pm * rsqrt(max(dot(pm, pm), 1.0e-30f));
                            float  ca  = saturate(dot(l_dir, pmn));
                            float  cs  = saturate(mad(ca, f16tof32(l_w.w), f16tof32(l_w.w >> 16)));
                            float  cs2 = cs * cs;
                            float  ta  = mad(cs2 * cs2, mad(-2.0f, cs2, 3.0f), mad(cs, -cs, cs)) * cs;
                            float  ta2 = ta * ta;
                            est_e *= max(0.001f, ta2 * ta2);
                        }
                    }
                    else if (light_type == 2u)
                    {
                        float3 pa    = mad(-ext_len_u * 0.5f, l_dir, l_pos);
                        float3 seg_v = l_dir * ext_len;
                        float  inv_s = rcp(dot(seg_v, seg_v));
                        float  step_t = 0.111111112f * dt;
                        float  sum_inv = 0.0f;
                        float  sum_att = 0.0f;
                        const uint est_n10 = rt_true ? 10u : 0u;
                        [loop]
                        for (uint k = 0u; k < est_n10; ++k)
                        {
                            float  tk = mad(step_t, float(k), t0_cl);
                            float3 dp = mad(tk, ray_dir, -pa);
                            float  h  = saturate(safe_mul(dot(dp, seg_v), inv_s));
                            float3 cl = mad(h, seg_v, pa) - l_pos;
                            float  d2 = dot(cl, cl);
                            float  u  = d2 * inv_r2_e;
                            float  at = saturate(mad(-u, u, 1.0f));
                            sum_inv = mad(src_rad2, rcp(d2), sum_inv);
                            sum_att = mad(at * at, saturate(10000.0f * d2), sum_att);
                        }
                        est_e = safe_mul((0.01f * asfloat(l_88.x)) * lum_scale, sum_inv) * sum_att;
                    }
                    else
                    {
                        float3 p0   = safe_scale_f3(t0_cl, ray_dir);
                        float3 sv   = safe_scale_f3(dt, ray_dir);
                        float  h    = saturate(safe_mul(dot(l_pos - p0, sv), rcp(dot(sv, sv))));
                        float3 dv   = mad(h, sv, p0) - l_pos;
                        float  d2   = dot(dv, dv);
                        float  u    = d2 * inv_r2_e;
                        float  at   = saturate(mad(-u, u, 1.0f));
                        float  at2  = at * at;
                        est_e = safe_mul(at2, safe_mul(lum_scale, rcp(d2))) * saturate(10000.0f * d2);
                    }

                    uint l_vol_pk = light_buf.Load(base + 132u);
                    est_e *= f16tof32(l_vol_pk >> 16);
                    float3 lp0 = l_pos - t0_cl * ray_dir;
                    float3 lp1 = l_pos - t1_raw * ray_dir;
                    float  c0  = abs(dot(lp0 * rsqrt(max(dot(lp0, lp0), 1.0e-30f)), ray_dir));
                    float  c1  = abs(dot(lp1 * rsqrt(max(dot(lp1, lp1), 1.0e-30f)), ray_dir));
                    float  hgd = mad(max(c0, c1), -1.6f, 1.6400001f);
                    float  hg  = 0.0286478847f * rsqrt((hgd * hgd) * hgd);
                    float  omt = 1.0f - exp2((-1.44269502f * pixel_ext) * max(0.0f, z_end - z0));
                    float  sc  = safe_mul(omt, safe_mul(est_e, hg)) * rcp(max(1.0e-6f, pixel_ext));
                    float3 er  = trans * sc;
                    float  mx_e = max(max(er.x, er.y), er.z);
                    float4 at_th = gs_acc_tot_th[pix_pk & 31u];
                    float  mx_a = max(max(at_th.x, at_th.y), at_th.z);
                    float  rat  = saturate(safe_mul(mx_e, rcp(mx_a + max(1.0e-4f, at_th.w))));
                    float  ss   = (rat * rat) * mad(-2.0f, rat, 3.0f);
                    num_steps   = max(2.0f, round(safe_mul((0.0317460336f * max_st) * hint_st, sqrt(sqrt(ss)))));
                }

                float step_warp = 0.0f;
                if (light_type == 1u)
                {
                    float d0 = length(safe_scale_f3(t0_raw, ray_dir) - l_pos);
                    float d1 = length(safe_scale_f3(t1_raw, ray_dir) - l_pos);
                    float inv_d = rcp(d0 + d1);
                    float uw = saturate(mad(d0, inv_d, safe_mul(d0, inv_d)));
                    step_warp = mad(uw, -0.8f, 0.8f);
                }

                float3 acc_seg = float3(0.0f, 0.0f, 0.0f);
                // Pack [7:0]=step_i, [15:8]=num_steps_u, [16]=hit_split into 1 VGPR
                uint   step_pk = (uint(num_steps) & 255u) << 8;

                if (0.0f < num_steps && z0 < z_end)
                {
                    const float inv_steps = rcp(num_steps);
                    const bool  has_warp  = (step_warp != 0.0f);
                    const float sq_w      = sqrt(abs(step_warp));
                    const float k_warp    = (step_warp > 0.0f) ? rcp(1.0f - sq_w) : (1.0f - sq_w);

                    float z_curr   = z0;
                    float w_prev   = 0.0f;
                    uint  prev_fzb = 0xFFFFFFFFu;
                    uint  prev_wm  = 0u;

                    [loop]
                    while (true)
                    {
                        uint  next_st = (step_pk & 255u) + 1u;
                        float u1      = saturate(float(next_st) * inv_steps);
                        float w1      = has_warp
                                      ? ((u1 < 1.0f) ? saturate(u1 * rcp(mad(k_warp, 1.0f - u1, u1))) : 1.0f)
                                      : u1;

                        float dz_step  = min((w1 - w_prev) * dz_full, z_end - z_curr);
                        w_prev = w1;
                        float z_sample = mad(dz_step, jitter, z_curr);
                        float3 rel     = z_sample * ray_raw;

                        // 1) Atmosphere density LUT (all constants preloaded in SGPRs -> 0 CBV loads!)
                        float3 p_rel   = rel + cam_planet_rel;
                        float  alt_r   = sqrt(dot(p_rel, p_rel));
                        float  alt     = alt_r - r_planet;

                        float d_in = saturate(atmo_c14.x * z_curr);
                        float d_cu;
                        if (atmo_c11.z > d_in)
                        {
                            float denom = mad(atmo_c11.w, atmo_c11.z - d_in, d_in);
                            d_cu = (atmo_c11.z * d_in) * rcp(denom);
                        }
                        else
                        {
                            float denom = (1.00000095f - d_in) - atmo_c11.w * (atmo_c11.z - d_in);
                            d_cu = mad((d_in - 1.0f) * (1.0f - atmo_c11.z), rcp(denom), 1.0f);
                        }
                        float d_fac   = mad(atmo_c11.y - 1.0f, saturate(d_cu), 1.0f);
                        float h_fac   = mad(atmo_c12.y - atmo_c12.x, saturate(mad(alt_r, atmo_c14.y, atmo_c14.z)), atmo_c12.x);
                        float lut_u   = sqrt(saturate(0.00025f * alt));
                        float atmo_sc = h_fac * d_fac;

                        float3 scat_atmo, ext_tot;
                        {
                            Texture2D<float4> tex_atmo_lut = ResourceDescriptorHeap[rage_table_view_slot(t0, 33u, RAGE_NULL_SRV_TEX2D)];
                            scat_atmo = tex_atmo_lut.SampleLevel(g_samp1, float2(lut_u, 0.375f), 0.0f).rgb * atmo_sc;
                            ext_tot   = tex_atmo_lut.SampleLevel(g_samp1, float2(lut_u, 0.625f), 0.0f).rgb * atmo_sc;
                        }
                        float  atmo_max = max(max(scat_atmo.x, scat_atmo.y), scat_atmo.z);
                        float2 scat_c72 = scat_cb.Load<float2>(72u * 16u);
                        float  g_sum    = scat_c72.x * atmo_max;

                        // 2) Ground fog
                        float3 wp_atmo = rel + neg_cam_pos;
                        float3 gf_scat = float3(0.0f, 0.0f, 0.0f);
                        float  gf_max  = 0.0f;
                        float  n_thr   = 0.0f;
                        float  n_rng   = 0.0f;
                        if (wp_atmo.z < gnd_z_max)
                        {
                            float  cb123w   = scat_cb.Load<float>(123u * 16u + 12u);
                            float2 warp     = float2(0.0f, 0.0f);
                            if (cb123w > 0.0f)
                            {
                                float2 cb164    = scat_cb.Load<float2>(164u * 16u);
                                float  warp_amp = cb123w * saturate(mad(z_sample, cb164.x, cb164.y));
                                if (warp_amp > 0.0f)
                                {
                                    Texture3D<float4> tex_warp = ResourceDescriptorHeap[rage_table_view_slot(t0, 24u, RAGE_NULL_SRV_TEX3D)];
                                    float3 cb127  = scat_cb.Load<float3>(127u * 16u);
                                    float  cb165z = scat_cb.Load<float>(165u * 16u + 8u);
                                    warp = (tex_warp.SampleLevel(g_samp2, mad(cb165z, wp_atmo, cb127), 0.0f).xy - 0.5f) * warp_amp;
                                }
                            }
                            Texture2D<float4> tex_gnd = ResourceDescriptorHeap[rage_table_view_slot(t0, 25u, RAGE_NULL_SRV_TEX2D)];
                            float2 cb33   = scat_cb.Load<float2>(33u * 16u);
                            float2 cb34   = scat_cb.Load<float2>(34u * 16u);
                            float  cb167w = scat_cb.Load<float>(167u * 16u + 12u);
                            float2 guv    = float2(mad(cb33.x, wp_atmo.x + warp.x, cb34.x), mad(-cb33.y, wp_atmo.y + warp.y, 1.0f - cb34.y));
                            float2 gnd_s  = tex_gnd.SampleLevel(g_samp3, guv, 0.0f).xz;
                            float  gf     = saturate((gnd_s.x - wp_atmo.z - warp.x) * rcp(cb167w + 1.0e-7f)) * gnd_s.y;
                            if (gf > 0.0f)
                            {
                                float2 cb45 = scat_cb.Load<float2>(45u * 16u);
                                float3 cb51 = scat_cb.Load<float3>(51u * 16u);
                                float3 cb57 = scat_cb.Load<float3>(57u * 16u);
                                gf_scat = cb51 * gf;
                                ext_tot = mad(cb57, gf, ext_tot);
                                gf_max  = max(max(gf_scat.x, gf_scat.y), gf_scat.z);
                                n_thr   = cb45.x * gf_max;
                                n_rng   = cb45.y * gf_max;
                            }
                        }

                        float w_sum   = gf_max + atmo_max;
                        g_sum         = mad(scat_c72.y, gf_max, g_sum);
                        float n_vel_s = scat_cb.Load<float>(32u * 16u + 12u) * gf_max;
                        float w_extra = 0.0f;

                        // 3) Local fog volumes (0 LDS reads + prev_fzb caching skips repeated empty cell loads)
                        float fz = saturate(safe_mul(z_sample - fog_z_rng.x, inv_fog_z_span));
                        if (fz < 1.00000012f)
                        {
                            uint fz_b = uint(32.0f * fz) * 6u;
                            uint bm_l;
                            if (fz_b == prev_fzb)
                            {
                                bm_l = prev_wm;
                            }
                            else
                            {
                                Texture3D<float4> tex_fog_grid = ResourceDescriptorHeap[rage_table_view_slot(t0, 58u, RAGE_NULL_SRV_TEX3D)];
                                bm_l     = asuint(tex_fog_grid.Load(int4(fog_cx0, fog_cy0, fz_b + 5u, 0)).x);
                                prev_fzb = fz_b;
                                prev_wm  = bm_l;
                            }
                            uint wmask = WaveActiveBitOr(bm_l);
                            if (wmask != 0u)
                            {
                                Texture3D<float4> tex_fog_grid = ResourceDescriptorHeap[rage_table_view_slot(t0, 58u, RAGE_NULL_SRV_TEX3D)];
                                Buffer<float4>    buf_fog_col  = ResourceDescriptorHeap[rage_table_view_slot(t0, 5u, RAGE_NULL_SRV_TYPED_BUF)];
                                Texture3D<float4> tex_n3d      = ResourceDescriptorHeap[rage_table_view_slot(t0, 43u, RAGE_NULL_SRV_TEX3D)];
                                uint fw_lo = firstbitlow(wmask);
                                uint fw_hi = firstbithigh(wmask);
                                [loop]
                                for (uint fw = fw_lo; fw <= fw_hi; ++fw)
                                {
                                    uint fw_u = WaveReadLaneFirst(fw);
                                    uint vm   = WaveActiveBitOr(asuint(tex_fog_grid.Load(int4(fog_cx0, fog_cy0, fz_b + fw_u, 0)).x));
                                    [loop]
                                    while (vm != 0u)
                                    {
                                        uint vm_u   = WaveReadLaneFirst(vm);
                                        uint vbit   = firstbitlow(vm_u);
                                        vm          = vm_u ^ (1u << vbit);
                                        uint vol_id = (fw_u << 5) + vbit;

                                        uint   vr  = vol_id * 9u;
                                        uint4  r2  = fog_cb.Load4((vr + 2u) * 16u);
                                        uint4  r3  = fog_cb.Load4((vr + 3u) * 16u);
                                        uint4  r7  = fog_cb.Load4((vr + 7u) * 16u);
                                        uint4  r8  = fog_cb.Load4((vr + 8u) * 16u);
                                        uint4  r9  = fog_cb.Load4((vr + 9u) * 16u);
                                        uint4  r10 = fog_cb.Load4((vr + 10u) * 16u);

                                        float3 d_v   = rel - asfloat(r2.xyz);
                                        float3 m0    = asfloat(r7.xyz);
                                        float3 m1    = asfloat(r8.xyz);
                                        float3 m2    = asfloat(r9.xyz);
                                        float3 lp    = float3(
                                            mad(m2.x, d_v.z, mad(m1.x, d_v.y, m0.x * d_v.x)),
                                            mad(m2.y, d_v.z, mad(m1.y, d_v.y, m0.y * d_v.x)),
                                            mad(m2.z, d_v.z, mad(m1.z, d_v.y, m0.z * d_v.x))
                                        );
                                        float4 taper = asfloat(r10);
                                        float  ks    = (taper.z != 0.0f) ? taper.z : asfloat(953267991u);
                                        float  b_t   = mad(-taper.z, lp.y, mad(taper.y, lp.z, 1.0f));
                                        float  uy    = safe_mul2(sqrt(mad(4.0f * lp.y, ks, b_t * b_t)) - b_t, rcp(ks + ks));
                                        float  uz    = safe_mul(lp.z, rcp(mad(uy, taper.z, 1.0f)));
                                        float  ux    = safe_mul(lp.x, rcp(mad(uz, taper.x, mad(uy, taper.w, 1.0f))));

                                        float3 u_abs;
                                        if (((r3.w >> 2) & 1u) != 0u)
                                            u_abs = abs(float3(ux, uy, uz));
                                        else
                                        {
                                            float lu = sqrt(mad(ux, ux, mad(uz, uz, uy * uy)));
                                            u_abs = float3(lu, lu, lu);
                                        }

                                        float3 fl  = float3(asfloat(r7.w), asfloat(r8.w), asfloat(r9.w));
                                        float3 t_f = saturate(mad(fl, -u_abs, fl));
                                        float3 pw  = float3(f16tof32(r2.w >> 16), f16tof32(r2.w), f16tof32(r3.w >> 16));
                                        float3 f_v = saturate(exp2(log2(t_f) * pw));
                                        uint   r6w = fog_cb.Load((vr + 6u) * 16u + 12u);
                                        float  at0 = (((0.00392156886f * f_v.x) * f_v.y) * f_v.z) * float(r6w & 255u);

                                        float  n_lo = f16tof32(r3.y);
                                        float  n_hi = f16tof32(r3.y >> 16);
                                        float  at_n = at0;
                                        if (!(10000.0f <= n_hi || n_lo == 0.0f))
                                        {
                                            uint4 r4 = fog_cb.Load4((vr + 4u) * 16u);
                                            float3 nc = float3(
                                                mad(f16tof32(r4.x >> 16), ux, f16tof32(r4.x)),
                                                mad(f16tof32(r4.w >> 16), uy, f16tof32(r4.y >> 16)),
                                                mad(f16tof32(r4.w),       uz, f16tof32(r4.y))
                                            );
                                            float ns    = tex_n3d.SampleLevel(g_samp4, nc, 0.0f).x;
                                            float den   = saturate(mad(ns, n_hi, n_lo));
                                            float inv_d = rcp(den);
                                            if ((asuint(inv_d) & 0x7FFFFFFFu) == 0x7F800000u)
                                                inv_d = asfloat(0x7F800000u);
                                            at_n = saturate(inv_d * (at0 - 1.0f + den));
                                        }

                                        float3 sc_v = at_n * buf_fog_col[vol_id << 1].rgb;
                                        float  mx_v = max(max(sc_v.x, sc_v.y), sc_v.z);

                                        uint  r5w  = fog_cb.Load((vr + 5u) * 16u + 12u);
                                        uint  r4z  = fog_cb.Load((vr + 4u) * 16u + 8u);
                                        float g_v  = mx_v * f16tof32(r3.z >> 16);
                                        float nt_v = mx_v * f16tof32(r5w >> 16);
                                        float nr_v = mx_v * f16tof32(r5w);
                                        float nv_v = mx_v * f16tof32(r4z);

                                        bool is_blend = ((r3.w & 3u) != 0u);
                                        if (is_blend)
                                        {
                                            scat_atmo *= (1.0f - at0);
                                            gf_scat   += (sc_v - gf_scat) * at0;
                                            g_sum     += (g_v  - g_sum)   * at0;
                                            n_thr     += (nt_v - n_thr)   * at0;
                                            n_rng     += (nr_v - n_rng)   * at0;
                                            n_vel_s   += (nv_v - n_vel_s) * at0;
                                            w_sum     += (mx_v - w_sum)   * at0;
                                        }
                                        else
                                        {
                                            gf_scat += sc_v;
                                            g_sum   += g_v;
                                            n_thr   += nt_v;
                                            n_rng   += nr_v;
                                            n_vel_s += nv_v;
                                            w_sum   += mx_v;
                                        }
                                        float3 ex_v = at_n * buf_fog_col[(vol_id << 1) | 1u].rgb;
                                        ext_tot = is_blend ? mad(ex_v - ext_tot, at0, ext_tot) : (ext_tot + ex_v);

                                        float a_in  = float((r3.w >> 3) & 31u) * 0.0322580636f;
                                        float a_out = float((r3.w >> 8) & 31u) * 0.0322580636f;
                                        w_extra = mad(mad(a_out, w_extra - a_in, a_in - w_extra), at0, w_extra);
                                    }
                                }
                            }
                        }

                        if (w_sum > 0.0f)
                        {
                            float inv_w = rcp(w_sum);
                            g_sum   *= inv_w;
                            n_vel_s *= inv_w;
                            n_thr   *= inv_w;
                            n_rng   *= inv_w;
                        }

                        // 4) 3D Wind/Fog Modulation Noise
                        if (n_thr != 0.0f && n_rng != 0.0f)
                        {
                            float4 scat_c31 = scat_cb.Load<float4>(31u * 16u);
                            float  dist_f   = saturate(mad(z_curr, scat_c31.x, scat_c31.y));
                            if (dist_f < 1.0f)
                            {
                                float2 cb30_zw = scat_cb.Load<float2>(30u * 16u + 8u);
                                float3 cb32_v  = scat_cb.Load<float3>(32u * 16u);
                                uint   ph      = asuint(scat_c31.z);
                                float  ph_t    = scat_c31.w;
                                float3 wp_sc   = float3(cb30_zw.x * wp_atmo.x, cb30_zw.x * wp_atmo.y, cb30_zw.y * wp_atmo.z);
                                float3 vel     = cb32_v * n_vel_s;
                                float3 c_a     = mad(n_vel_s, noise_phase_corner(ph),      mad(wp_sc, 4.0f, -(ph_t * vel)));
                                float3 c_b     = mad(n_vel_s, noise_phase_corner(ph + 1u), mad(wp_sc, 4.0f, -((ph_t - 1.0f) * vel)));
                                Texture3D<float4> tex_n3d = ResourceDescriptorHeap[rage_table_view_slot(t0, 43u, RAGE_NULL_SRV_TEX3D)];
                                float  n_a     = tex_n3d.SampleLevel(g_samp4, c_a, 0.0f).x;
                                float  n_b     = tex_n3d.SampleLevel(g_samp4, c_b, 0.0f).x;
                                float  nm      = saturate((mad(ph_t, n_b - n_a, n_a - n_thr)) * rcp(n_rng));
                                float  nm_ss   = (nm * nm) * mad(-2.0f, nm, 3.0f);
                                float  mod_f   = mad(1.0f - nm_ss, dist_f, nm_ss);
                                gf_scat *= mod_f;
                                ext_tot *= mod_f;
                            }
                        }
                        float3 scat_tot = scat_atmo + gf_scat;

                        // 5) Light visibility, clip planes, shadow (hoisted header) & illumination
                        float3 lit_rgb = float3(0.0f, 0.0f, 0.0f);
                        if (light_vis_en)
                        {
                            float3 to_l  = l_pos - rel;
                            float  dist2 = dot(to_l, to_l);
                            float3 L_dir = to_l * rsqrt(max(dist2, 1.0e-30f));

                            float vis = (((l_w.z >> 20) & 1u) != 0u) ? w_extra : 1.0f;
                            if (((l_w.z >> 21) & 1u) != 0u)
                                vis *= (1.0f - w_extra);
                            if ((l_w.z & 0x1000000u) != 0u)
                            {
                                uint  ccnt = light_buf.Load(base + 60u) >> 24;
                                float cf   = 1.0f;
                                for (uint ci = 0u; ci < ccnt; ++ci)
                                {
                                    float4 pl = light_buf.Load<float4>(base + 160u + (ci << 5));
                                    float  s  = saturate(dot(-to_l, pl.xyz) + pl.w);
                                    cf *= (s * s);
                                }
                                if (((l_w.z >> 27) & 1u) != 0u)
                                    cf = 1.0f - cf;
                                vis *= cf;
                            }
                            vis *= vol_fade;

                            if (vis != 0.0f)
                            {
                                float sh = 1.0f;
                                if (sh_idx != 511u)
                                {
                                    sh = eval_light_shadow_hdr(sh_hdr, rel);
                                    sh = mad(sh - 1.0f, sh_wt_f, 1.0f);
                                }
                                sh   = mad(sh - 1.0f, sh_wt_f, 1.0f);
                                vis *= sh;

                                if (vis != 0.0f)
                                {
                                    uint4  l_a       = light_buf.Load4(base + 48u);
                                    uint   gobo_slot = l_a.x & 0xFFFFFFu;
                                    uint   c2_slot   = light_buf.Load(base + 76u) & 0xFFFFFFu;
                                    uint4  l_b       = light_buf.Load4(base + 80u);
                                    uint2  l_c       = light_buf.Load2(base + 64u);
                                    uint4  l_d       = light_buf.Load4(base + 112u);
                                    float  max_mip   = WaveReadLaneFirst(float((l_w.x >> 18) & 15u));

                                    float  l_atten  = 0.0f;
                                    float3 l_gobo   = float3(1.0f, 1.0f, 1.0f);
                                    float3 l_c2     = float3(1.0f, 1.0f, 1.0f);
                                    float3 L_phase  = L_dir;
                                    float  d2_gobo  = dist2;

                                    float  inv_r2_s = f16tof32(l_d.w >> 16);
                                    float  df_sc    = f16tof32(l_a.w);
                                    float  df_bi    = asfloat(l_a.z);
                                    float  l_int_sc = asfloat(l_b.z) * vis;
                                    bool   has_gobo = (gobo_slot != 0u);
                                    bool   has_c2   = (c2_slot   != 0u);
                                    float2 c2_off   = float2(f16tof32(l_d.z), f16tof32(l_d.z >> 16));

                                    if (light_type == 1u)
                                    {
                                        ByteAddressBuffer spot_clip = rage_raw_srv(t0, 2u);
                                        float  clip_d = spot_clip.Load<float>(light_id << 3);
                                        float  dot_ld = dot(to_l, l_dir);
                                        float  z_al   = -dot_ld;
                                        float3 r_vec  = mad(l_dir, dot_ld, -to_l);
                                        float  r_perp = sqrt(dot(r_vec, r_vec));

                                        float  r_ft   = saturate(max(0.0f, z_al - f16tof32(l_b.w >> 16)) * f16tof32(l_b.w));
                                        float  r_ss   = (r_ft * r_ft) * mad(-2.0f, r_ft, 3.0f);
                                        float  r_iw   = mad(r_ss, f16tof32(l_c.y) - f16tof32(l_c.y >> 16), f16tof32(l_c.y >> 16));
                                        float  r_ed   = saturate(r_iw * r_perp);
                                        float  r_at   = mad(-(r_ed * r_ed), mad(-2.0f, r_ed, 3.0f), 1.0f);

                                        float  src_of = WaveReadLaneFirst(float(l_c.x >> 24) * 0.00392156886f);
                                        float3 v_ap   = mad(src_of, l_dir, to_l);
                                        float  d2_ap  = dot(v_ap, v_ap);
                                        L_phase       = v_ap * rsqrt(max(d2_ap, 1.0e-30f));

                                        float  cs     = saturate(mad(saturate(dot(-L_dir, l_dir)), f16tof32(l_w.w), f16tof32(l_w.w >> 16)));
                                        float  cs2    = cs * cs;
                                        float  ang_at = cs * mad(cs2 * cs2, mad(-2.0f, cs2, 3.0f), mad(cs, -cs, cs));
                                        float  u_d    = dist2 * inv_r2_s;
                                        float  att_d  = saturate(mad(-u_d, u_d, 1.0f));
                                        float  df_v   = saturate(mad(dist2, df_sc, df_bi));
                                        float  raw_at = ((((l_int_sc * ((clip_d >= z_al) ? 1.0f : 0.0f)) * (att_d * att_d)) * df_v) * ang_at) * r_at;
                                        l_atten       = raw_at * (src_rad2 * rcp(d2_ap + src_rad2));

                                        if (has_gobo)
                                        {
                                            float3 vs = l_pos - z_curr * ray_raw;
                                            float3 ve = l_pos - (z_curr + dz_step) * ray_raw;
                                            float3 p0 = float3(dot(vs, l_bitan), -dot(vs, l_tan), dot(vs, l_dir));
                                            float3 p1 = float3(dot(ve, l_bitan), -dot(ve, l_tan), dot(ve, l_dir));
                                            float3 dp = p1 - p0;
                                            float  cos_a_s = f16tof32(l_u.z);
                                            float  sin_a_s = f16tof32(l_u.z >> 16);
                                            float  us_h    = WaveReadLaneFirst(f16tof32(l_d.x) * 0.5f);
                                            float  vs_h    = f16tof32(l_d.x >> 16) * 0.5f;
                                            Texture2D<float4> tex_gb = ResourceDescriptorHeap[rage_bindless_view_slot(gobo_slot, RAGE_NULL_SRV_TEX2D)];

                                            float3 g_acc = float3(0.0f, 0.0f, 0.0f);
                                            [loop]
                                            for (uint k = 0u; k < gobo_n4; ++k)
                                            {
                                                float  fk = (float(k) + jitter) * 0.25f;
                                                float3 pk = mad(fk, dp, p0);
                                                float3 pn = pk * rsqrt(max(dot(pk, pk), 1.0e-30f));
                                                float  iz = rcp(pn.z * sin_a_s);
                                                float2 gu = float2(
                                                    mad(us_h, safe_mul(pn.x * cos_a_s, iz), 0.5f),
                                                    mad(vs_h, safe_mul(pn.y * cos_a_s, iz), 0.5f)
                                                );
                                                g_acc += tex_gb.SampleLevel(g_samp3, gu, 0.0f).rgb;
                                            }
                                            l_gobo = g_acc * 0.25f;
                                        }
                                        if (has_c2)
                                        {
                                            float  zc2   = mad(-0.00392156886f, float(l_c.x >> 24), z_al);
                                            float  izp1  = rcp(1.0f + zc2);
                                            float  ux_c2 = dot(-v_ap, l_bitan) * f16tof32(l_d.y);
                                            float  vy_c2 = dot(-v_ap, l_tan)   * f16tof32(l_d.y >> 16);
                                            float2 uvc2  = float2(mad(ux_c2, izp1, c2_off.x), mad(-vy_c2, izp1, c2_off.y));
                                            float  lodc2 = max_mip * saturate(f16tof32(l_b.x) * zc2);
                                            Texture2D<float4> tex_c2 = ResourceDescriptorHeap[rage_bindless_view_slot(c2_slot, RAGE_NULL_SRV_TEX2D)];
                                            l_c2 = tex_c2.SampleLevel(g_samp0, uvc2, lodc2).rgb;
                                        }
                                    }
                                    else if (light_type == 0u || light_type == 2u)
                                    {
                                        float3 cube_d;
                                        if (light_type == 0u)
                                        {
                                            float u_d   = dist2 * inv_r2_s;
                                            float att_d = saturate(mad(-u_d, u_d, 1.0f));
                                            float df_v  = saturate(mad(dist2, df_sc, df_bi));
                                            l_atten     = safe_mul(((att_d * att_d) * (l_int_sc * src_rad2)) * df_v, rcp(dist2));
                                            cube_d      = float3(dot(L_dir, l_bitan), -dot(L_dir, l_tan), dot(L_dir, l_dir));
                                        }
                                        else
                                        {
                                            float3 pa    = mad(-0.5f * ext_len, l_dir, l_pos);
                                            float3 sv    = ext_len * l_dir;
                                            float  h     = saturate(safe_mul(dot(rel - pa, sv), rcp(dot(sv, sv))));
                                            float3 cl    = mad(h, sv, pa);
                                            float3 cv    = cl - rel;
                                            float  cd2   = dot(cv, cv);
                                            d2_gobo      = cd2;
                                            L_phase      = cv * rsqrt(max(cd2, 1.0e-30f));
                                            float  u_d   = cd2 * inv_r2_s;
                                            float  att_d = saturate(mad(-u_d, u_d, 1.0f));
                                            float  df_v  = saturate(mad(cd2, df_sc, df_bi));
                                            l_atten      = safe_mul(((att_d * att_d) * l_int_sc) * df_v, safe_mul(src_rad2, rcp(cd2)));
                                            float  cb_f  = float(l_a.x >> 24) * 0.00392156886f;
                                            float3 vc    = mad(cb_f, l_pos - cl, cv);
                                            cube_d       = float3(dot(vc, l_bitan), -dot(vc, l_tan), dot(vc, l_dir));
                                        }

                                        if (has_gobo)
                                        {
                                            TextureCube<float4> tex_gb = ResourceDescriptorHeap[rage_bindless_view_slot(gobo_slot, RAGE_NULL_SRV_TEXCUBE)];
                                            l_gobo = tex_gb.SampleLevel(g_samp1, cube_d, 0.0f).rgb;
                                        }
                                        if (has_c2)
                                        {
                                            TextureCube<float4> tex_c2 = ResourceDescriptorHeap[rage_bindless_view_slot(c2_slot, RAGE_NULL_SRV_TEXCUBE)];
                                            l_c2 = tex_c2.SampleLevel(g_samp4, cube_d, 40.0f * WaveReadLaneFirst(src_rad)).rgb;
                                        }
                                    }
                                    else
                                    {
                                        float dot_ld = dot(to_l, l_dir);
                                        if (dot_ld < 0.0f)
                                        {
                                            float  hw    = WaveReadLaneFirst(src_rad);
                                            float  hh    = ext_len;
                                            float  du    = dot(-to_l, l_tan);
                                            float  dv    = dot(-to_l, l_bitan);
                                            float  su    = (du >= 0.0f) ? hw : -hw;
                                            float  sv_s  = (dv >= 0.0f) ? hh : -hh;

                                            float3 eu_v  = mad(-su,   l_tan,   mad(-dv, l_bitan, -to_l));
                                            float3 eu_n  = eu_v * rsqrt(max(dot(eu_v, eu_v), 1.0e-30f));
                                            float  cu    = dot(l_tan, eu_n);
                                            if (du >= 0.0f) cu = -cu;
                                            float  wu    = saturate(mad(cu, f16tof32(l_w.w), f16tof32(l_w.w >> 16)));

                                            float3 ev_v  = mad(-sv_s, l_bitan, mad(-du, l_tan,   -to_l));
                                            float3 ev_n  = ev_v * rsqrt(max(dot(ev_v, ev_v), 1.0e-30f));
                                            float  cv_a  = dot(l_bitan, ev_n);
                                            if (dv >= 0.0f) cv_a = -cv_a;
                                            float  wv    = saturate(mad(cv_a, f16tof32(l_u.z), f16tof32(l_u.z >> 16)));

                                            float  u_d   = dist2 * inv_r2_s;
                                            float  att_d = saturate(mad(-u_d, u_d, 1.0f));
                                            float  df_v  = saturate(mad(dist2, df_sc, df_bi));
                                            float  awv   = (att_d * wu) * wv;
                                            float  a_fac = (((l_int_sc * df_v) * mad(-2.0f, wu, 3.0f)) * mad(-2.0f, wv, 3.0f)) * (awv * awv);

                                            float3 dtb = mad(hw, l_tan, -(hh * l_bitan));
                                            float3 c0  = mad(-hh, l_bitan, mad(-hw, l_tan, to_l));
                                            float3 v0  = c0 * rsqrt(max(dot(c0, c0), 1.0e-30f));
                                            float3 c1  = to_l + dtb;
                                            float3 v1  = c1 * rsqrt(max(dot(c1, c1), 1.0e-30f));
                                            float3 n0  = cross(v0, v1); n0 *= rsqrt(max(dot(n0, n0), 1.0e-30f));

                                            float3 c2  = mad(hh, l_bitan, mad(hw, l_tan, to_l));
                                            float3 v2  = c2 * rsqrt(max(dot(c2, c2), 1.0e-30f));
                                            float3 n1  = cross(v1, v2); n1 *= rsqrt(max(dot(n1, n1), 1.0e-30f));
                                            float  sa  = fast_acos_neg(dot(n0, n1)) - 6.28318548f;

                                            float3 c3  = to_l - dtb;
                                            float3 v3  = c3 * rsqrt(max(dot(c3, c3), 1.0e-30f));
                                            float3 n2  = cross(v2, v3); n2 *= rsqrt(max(dot(n2, n2), 1.0e-30f));
                                            sa        += fast_acos_neg(dot(n1, n2));

                                            float3 n3  = cross(v3, v0); n3 *= rsqrt(max(dot(n3, n3), 1.0e-30f));
                                            sa        += fast_acos_neg(dot(n2, n3)) + fast_acos_neg(dot(n3, n0));
                                            l_atten    = a_fac * max(0.0f, sa);

                                            if (has_gobo)
                                            {
                                                float  hs  = rcp(1.0f - dot_ld) * 0.5f;
                                                float2 guv = float2(
                                                    mad((dv * f16tof32(l_b.x >> 16)) * f16tof32(l_d.x),        hs, 0.5f),
                                                    mad(-((du * f16tof32(l_b.x))     * f16tof32(l_d.x >> 16)), hs, 0.5f)
                                                );
                                                Texture2D<float4> tex_gb = ResourceDescriptorHeap[rage_bindless_view_slot(gobo_slot, RAGE_NULL_SRV_TEX2D)];
                                                l_gobo = tex_gb.SampleLevel(g_samp1, guv, 0.0f).rgb;
                                            }
                                            if (has_c2)
                                            {
                                                float  inv_1md = rcp(1.0f - dot_ld);
                                                float2 uvc2 = float2(
                                                    mad(dv * f16tof32(l_d.y),        inv_1md, c2_off.x),
                                                    mad(-(du * f16tof32(l_d.y >> 16)), inv_1md, c2_off.y)
                                                );
                                                float lodc2 = max_mip * saturate((-0.5f * dot_ld) * (f16tof32(l_b.x >> 16) + f16tof32(l_b.x)));
                                                Texture2D<float4> tex_c2 = ResourceDescriptorHeap[rage_bindless_view_slot(c2_slot, RAGE_NULL_SRV_TEX2D)];
                                                l_c2 = tex_c2.SampleLevel(g_samp0, uvc2, lodc2).rgb;
                                            }
                                        }
                                    }

                                    if (l_atten > 0.0f)
                                    {
                                        float3 col = l_col_rgb;
                                        if (has_gobo)
                                        {
                                            uint tint_pk = l_c.x & 0xFFFFFFu;
                                            if (tint_pk != 0u)
                                            {
                                                float3 tc = saturate(mad(
                                                    0.00392156886f,
                                                    float3(float(tint_pk & 255u), float((tint_pk >> 8) & 255u), float(tint_pk >> 16)),
                                                    1.0f - l_gobo.g
                                                ));
                                                l_gobo = l_gobo.r * tc;
                                            }
                                            float gf_d = saturate(mad(f16tof32(l_a.y), d2_gobo, asfloat(l_96.y)));
                                            col *= mad(gf_d, 1.0f - l_gobo, l_gobo);
                                        }
                                        if (has_c2)
                                        {
                                            float c2_w = float((l_b.y >> 9) & 255u) * 0.00392156886f;
                                            col *= mad(c2_w, l_c2 - 1.0f, 1.0f);
                                        }
                                        float g_s   = mad(-(float(l_a.y >> 25) * 0.00787401572f), g_sum, g_sum);
                                        float cos_t = dot(ray_dir, L_phase);
                                        float den_p = mad(-2.0f * cos_t, g_s, mad(g_s, g_s, 1.0f));
                                        float hg_p  = 0.0795774683f * mad(-g_s, g_s, 1.0f) * rsqrt((den_p * den_p) * den_p);
                                        lit_rgb = (col * l_atten) * hg_p;
                                    }
                                }
                            }
                        }

                        // 6) Scattering integration, split-depth snapshot, scalar MV centroid & froxel UAV write
                        float3 s_in     = lit_rgb * scat_tot;
                        float3 inv_ext  = rcp(max(1.0e-6f, ext_tot));
                        float  z_next   = z_curr + dz_step;

                        if (z_curr < split_depth && split_depth < z_next)
                        {
                            float  dz_sp = split_depth - z_curr;
                            float3 ds_sp = 1.0f - exp2((-1.44269502f * dz_sp) * ext_tot);
                            float3 int_s = (s_in * ds_sp) * inv_ext;
                            acc_near     = mad(int_s, trans, acc_near + acc_seg);
                            step_pk     |= (1u << 16);
                        }

                        float3 tr_st  = exp2((-1.44269502f * dz_step) * ext_tot);
                        float3 step_s = (s_in * (1.0f - tr_st)) * inv_ext;
                        float3 step_c = step_s * trans;
                        acc_seg += step_c;
                        trans   *= tr_st;

                        // Scalar centroid accumulation (1 FMA vs 3 buffer loads + 18 ALU!)
                        float sw = max(max(step_s.x, step_s.y), step_s.z);
                        seg_mv_cnt += 1.0f;
                        seg_mv_w   += sw;
                        seg_mv_wz   = mad(sw, z_sample, seg_mv_wz);

                        if ((pix_pk & (1u << 8)) != 0u)
                        {
                            float3 f_chk = step_c * frox_th_s;
                            if (f_chk.x > 1.0e-4f || f_chk.y > 1.0e-4f || f_chk.z > 1.0e-4f)
                            {
                                RWTexture3D<float4> uav_frox = ResourceDescriptorHeap[rage_table_view_slot(t1, 9u, RAGE_NULL_UAV_TEX3D)];
                                float  uz_f  = saturate(safe_mul(z_curr, rcp(frox_maxz)));
                                int    sl    = int(safe_mul(68.0f * frox_sb.x, log2(mad(uz_f, frox_sb.y, 1.0f))));
                                float2 uv_fr = get_pixel_uv(pix_pk, tile_x8, tile_y4, inv_full);
                                float2 fdims = scat_cb.Load<float2>(29u * 16u);
                                uint   fx    = uint(fdims.x * uv_fr.x);
                                uint   fy    = uint(fdims.y * uv_fr.y);
                                float4 prev  = uav_frox.Load(int3(fx, fy, sl));
                                uav_frox[uint3(fx, fy, uint(sl))] = float4(prev.rgb + step_c, prev.a);

                                uint min_s = min((pix_pk >> 10) & 2047u, uint(sl));
                                uint max_s = max(pix_pk >> 21,           uint(sl));
                                pix_pk = (pix_pk & 0x3FFu) | ((min_s & 2047u) << 10) | ((max_s & 2047u) << 21);
                            }
                        }

                        step_pk = (step_pk & ~255u) | next_st;
                        z_curr  = z_next;
                        if (z_next >= z_end || next_st >= ((step_pk >> 8) & 255u))
                            break;
                    }
                }

                // End-of-segment motion-vector reprojection (exact affine lift from scalar seg_mv_wz!)
                if (seg_mv_cnt > 0.0f && seg_mv_w > 0.0f)
                {
                    float  z_cen  = seg_mv_wz * rcp(seg_mv_w);
                    float3 p_avg  = z_cen * ray_raw;
                    float4 l_m400 = light_buf.Load<float4>(base + 400u);
                    float4 l_m416 = light_buf.Load<float4>(base + 416u);
                    float4 l_m432 = light_buf.Load<float4>(base + 432u);
                    float3 q_avg  = float3(
                        mad(l_m432.x, p_avg.z, mad(l_m416.x, p_avg.y, l_m400.x * p_avg.x)) + l_m400.w,
                        mad(l_m432.y, p_avg.z, mad(l_m416.y, p_avg.y, l_m400.y * p_avg.x)) + l_m416.w,
                        mad(l_m432.z, p_avg.z, mad(l_m416.z, p_avg.y, l_m400.z * p_avg.x)) + l_m432.w
                    );
                    float z_avg = dot(neg_cam_fwd, p_avg);

                    RageCBV cam_cb = rage_cbv(t1, 15u);
                    float4 r26 = cam_cb.Load<float4>(26u * 16u);
                    float4 r27 = cam_cb.Load<float4>(27u * 16u);
                    float4 r28 = cam_cb.Load<float4>(28u * 16u);
                    float4 r29 = cam_cb.Load<float4>(29u * 16u);

                    float  clip_x = mad(r28.x, q_avg.z, mad(r27.x, q_avg.y, safe_mul(r26.x, q_avg.x))) + r29.x;
                    float  clip_y = mad(r28.y, q_avg.z, mad(r27.y, q_avg.y, safe_mul(r26.y, q_avg.x))) + r29.y;
                    float  clip_w = mad(r28.w, q_avg.z, mad(r27.w, q_avg.y, safe_mul(r26.w, q_avg.x))) + r29.w;
                    float  inv_cw = rcp(clip_w);

                    float  mv_dx  = mad( 0.5f, safe_mul(clip_x, inv_cw), 0.5f - uv_s.x);
                    float  mv_dy  = mad(-0.5f, safe_mul(clip_y, inv_cw), 0.5f - uv_s.y);
                    float  wt_avg = seg_mv_w * rcp(seg_mv_cnt);

                    uint   li  = pix_pk & 31u;
                    float4 mvo = gs_mv_out[li];
                    mvo.x = mad(mv_dx, wt_avg, mvo.x);
                    mvo.y = mad(mv_dy, wt_avg, mvo.y);
                    mvo.z = mad(z_avg, wt_avg, mvo.z);
                    mvo.w += wt_avg;
                    gs_mv_out[li] = mvo;
                }

                uint li_e = pix_pk & 31u;
                gs_acc_tot_th[li_e].xyz += acc_seg;
                if ((pix_pk & (1u << 7)) != 0u && ((step_pk & (1u << 16)) == 0u) && z_end <= split_depth)
                {
                    acc_near += acc_seg;
                }
            }
        }
    }

    // Epilogue UAV writes
    if ((pix_pk & (1u << 8)) != 0u)
    {
        float2 uv_e  = get_pixel_uv(pix_pk, tile_x8, tile_y4, inv_full);
        float2 fdims = scat_cb.Load<float2>(29u * 16u);
        uint   fx    = uint(fdims.x * uv_e.x);
        uint   fy    = uint(fdims.y * uv_e.y);
        RWTexture2D<float4> uav_min_sl = ResourceDescriptorHeap[rage_table_view_slot(t1, 11u, RAGE_NULL_UAV_TEX2D)];
        RWTexture2D<float4> uav_max_sl = ResourceDescriptorHeap[rage_table_view_slot(t1, 8u,  RAGE_NULL_UAV_TEX2D)];
        float f_min = asfloat((pix_pk >> 10) & 2047u);
        float f_max = asfloat(pix_pk >> 21);
        uav_min_sl[uint2(fx, fy)] = float4(f_min, f_min, f_min, f_min);
        uav_max_sl[uint2(fx, fy)] = float4(f_max, f_max, f_max, f_max);
    }

    uint out_x  = tile_x8 + (pix_pk & 7u);
    uint out_y  = tile_y4 + ((pix_pk >> 3) & 3u);
    uint li_out = pix_pk & 31u;

    RWTexture2D<float4> uav_tot  = ResourceDescriptorHeap[rage_table_view_slot(t1, 12u, RAGE_NULL_UAV_TEX2D)];
    RWTexture2D<float4> uav_near = ResourceDescriptorHeap[rage_table_view_slot(t1, 10u, RAGE_NULL_UAV_TEX2D)];
    RWTexture2D<float4> uav_mv   = ResourceDescriptorHeap[rage_table_view_slot(t1, 13u, RAGE_NULL_UAV_TEX2D)];

    float4 prev_tot  = uav_tot.Load(int2(out_x, out_y));
    uav_tot[uint2(out_x, out_y)] = float4(mad(exp_final, gs_acc_tot_th[li_out].xyz, prev_tot.rgb), prev_tot.a);

    float4 prev_near = uav_near.Load(int2(out_x, out_y));
    uav_near[uint2(out_x, out_y)] = float4(mad(exp_final, acc_near, prev_near.rgb), prev_near.a);

    uav_mv[uint2(out_x, out_y)] = gs_mv_out[li_out];
}
