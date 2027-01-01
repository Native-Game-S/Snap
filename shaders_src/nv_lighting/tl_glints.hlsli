#ifndef NV_LIGHTING_TL_GLINTS_HLSLI
#define NV_LIGHTING_TL_GLINTS_HLSLI

// ============================================================================
// Clean-room Anisotropic Terrain Microfacet Glints (Deliot & Belcour 2023)
// Shared by all 8 TL_PS_*_TERRAIN_GLINTS* variants (dry 42ad1e50 & wet eeda3dd7).
// Pure SM 6.6 HLSL with quad-uniform cross-lane ops (100% legal on AMD W64 & NV W32).
// ============================================================================

#include "tl_common.hlsli"

// Compact live glint state carried across directional + local light loops (14 VGPRs total)
struct TlGlintState
{
    uint   flags;          // bits 0..1 = glint_mode_quad (0=off,1=base,2=wet); bit 2 = self_valid
    float  ndf_max_scale;  // max(1, cb[3*idx+2].x) * (1/PI)
    float3 N_v;            // microfacet counts at 3 simplex vertices
    float3 w_v;            // simplex barycentric weights / N_v
    float2 o0;             // per-vertex slope-grid random offsets
    float2 o1;
    float2 o2;
};

static inline uint tl_glint_mode(TlGlintState gs)
{
    return gs.flags & 3u;
}

static inline bool tl_glint_self_valid(TlGlintState gs)
{
    return (gs.flags & 4u) != 0u;
}

static inline float tl_quad_sum_f(float v)
{
    float s = v + QuadReadAcrossX(v);
    return s + QuadReadAcrossY(s);
}

static inline bool tl_quad_any_b(bool b)
{
    uint u = b ? 1u : 0u;
    uint s = u + QuadReadAcrossX(u);
    return (s + QuadReadAcrossY(s)) != 0u;
}

static inline uint tl_glint_lcg24(uint x)
{
    return ((x & 0xFFFFFFu) * 12616645u) + 1013904223u;
}

static inline uint3 tl_glint_hash3(uint hx, uint hy, uint hs)
{
    uint hs24 = hs & 0xFFFFFFu;
    uint t1 = ((hy & 0xFFFFFFu) * hs24) + hx;
    uint t2 = ((t1 & 0xFFFFFFu) * hs24) + hy;
    uint t3 = ((t1 & 0xFFFFFFu) * (t2 & 0xFFFFFFu)) + hs;
    uint a = t1 ^ (t1 >> 12);
    uint b = t2 ^ (t2 >> 12);
    uint c = t3 ^ (t3 >> 12);
    uint c24 = c & 0xFFFFFFu;
    uint r0 = ((b & 0xFFFFFFu) * c24) + a;
    uint r0_24 = r0 & 0xFFFFFFu;
    uint r1 = (r0_24 * c24) + b;
    uint r2 = (r0_24 * (r1 & 0xFFFFFFu)) + c;
    return uint3(r0, r1, r2);
}

// Fast atan2(y, x) matching Oracle's degree-4 odd minimax polynomial
static inline float tl_glint_atan2(float y, float x)
{
    float r = tl_mul_z(y, rcp(x));
    float ar = abs(r);
    bool gt1 = (ar > 1.0f);
    float z = gt1 ? rcp(ar) : ar;
    float z2 = z * z;
    float p = mad(z2, asfloat(0x3caaae5fu), asfloat(0xbdae5a36u));
    p = mad(p, z2, asfloat(0x3e3876e2u));
    p = mad(p, z2, asfloat(0xbea91d04u));
    p = mad(p, z2, asfloat(0x3f7ff738u));
    float ang = gt1 ? mad(-z, p, asfloat(0x3fc90fdbu)) : (z * p);
    float a = (r < 0.0f) ? -ang : ang;
    if (x < 0.0f)
    {
        a = (y >= 0.0f) ? (a + asfloat(0x40490fdbu)) : (a - asfloat(0x40490fdbu));
    }
    if (x == 0.0f)
    {
        if (y < 0.0f)       a = asfloat(0xbfc90fdbu);
        else if (y >= 0.0f) a = asfloat(0x3fc90fdbu);
    }
    return a;
}

// Normal quantile approximation for log-density jitter
static inline float tl_glint_norm_q(uint r0_raw, float dens_base, float micro_spread)
{
    float g = mad(asfloat(0x34000000u), float(r0_raw & 0xFFFFFFu), -1.0f);
    float ag = abs(g);
    float t = max(0.0f, ag + asfloat(0xbe7dc8b8u));
    float q = mad(asfloat(0x3fa06c99u), ag, -asfloat(0x3e831e5cu) * log2(mad(asfloat(0xbfe2209bu), t * t, 1.0f)));
    float sgn = (g > 0.0f) ? 1.0f : ((g < 0.0f) ? -1.0f : 0.0f);
    float log_n = clamp(mad(q * micro_spread, sgn, dens_base), 0.0f, 50.0f);
    return exp2(asfloat(0x3fb8aa3bu) * log_n);
}

// Exact wave-scalarized rcp with +Inf clamp matching Oracle's distance fade helper
static inline float tl_fade_rcp_safe(float denom)
{
    float inv_d = rcp(denom);
    uint u = asuint(inv_d);
    if (!IsHelperLane())
        u = WaveReadLaneFirst(u);
    if ((u & 0x7FFFFFFFu) == 0x7F800000u)
        u = 0x7F800000u;
    return asfloat(u);
}

// Shared camera-distance glint fade factor (0 = full glints, 1 = faded to GGX)
static inline float tl_glint_cam_fade(
    ByteAddressBuffer cb_global,
    RageCBV cb_12,
    float screen_h,
    float lin_z)
{
    float denom = asfloat(cb_12.Load(84u)) * screen_h;
    float dist_norm = tl_mul_zz(lin_z, rcp(denom));
    float2 nf = asfloat(cb_global.Load2(1640u));
    float near_hi = nf.x + nf.y;
    if (dist_norm < near_hi)
    {
        return saturate((dist_norm - near_hi) * tl_fade_rcp_safe(-nf.y));
    }
    float2 ff = asfloat(cb_global.Load2(1648u));
    float far_lo = ff.x - ff.y;
    if (dist_norm > far_lo)
    {
        return saturate((dist_norm - far_lo) * tl_fade_rcp_safe(ff.y));
    }
    return 0.0f;
}

// Precompute anisotropic MIP-pyramid + simplex glint parameters across the 2x2 pixel quad
static inline TlGlintState tl_precompute_glints(
    uint ud0,
    ByteAddressBuffer cb_global,
    ByteAddressBuffer cb_22,
    Texture2D<float4> t_half_depth,
    uint2 px,
    float2 px_center,
    float2 inv_wh,
    float2 taa_jit,
    float ndc_x,
    float3 ray_dir,
    float3 cam_origin,
    float near_p,
    float far_minus_near,
    float near_times_far,
    float4 gb_73,
    float gb_94_w,
    float gb_125_y,
    float rough,
    float wet_amt,
    float wet_rough)
{
    // 1. Sub-ID decode & spec-compliant quad-uniform neighbor propagation
#if TL_MAT_TRANSLUCENCY
    bool is_glint_px = ((uint(gb_73.w * 255.0f) & 31u) == 27u);
    uint g_idx_self  = is_glint_px ? (uint(gb_94_w * 255.0f) & 15u) : 0u;
#else
    bool is_glint_px = ((uint(gb_73.w * 255.0f) & 31u) == 26u);
    uint g_idx_self  = is_glint_px ? uint(gb_94_w * 255.0f) : 0u;
#endif
    uint is_g_u = is_glint_px ? 1u : 0u;
    uint gx = QuadReadAcrossX(is_g_u);
    uint gy = QuadReadAcrossY(is_g_u);
    uint gd = QuadReadAcrossDiagonal(is_g_u);
    uint ix_q = QuadReadAcrossX(g_idx_self);
    uint iy_q = QuadReadAcrossY(g_idx_self);
    uint id_q = QuadReadAcrossDiagonal(g_idx_self);
    uint glint_idx = is_glint_px ? g_idx_self
                   : ((gx != 0u) ? ix_q : ((gy != 0u) ? iy_q : ((gd != 0u) ? id_q : 0u)));

    // 2. Unjittered depth sample -> P_rel_g & P_world_g for stable quad derivatives
    float uv_dx = mad(ndc_x, 0.5f, 0.5f);
    float uv_dy = mad((px_center.y + px_center.y) * inv_wh.y + (taa_jit.y - 1.0f), 0.5f, 0.5f);
    float d_g = t_half_depth.SampleLevel(g_tl_s1, float2(uv_dx, uv_dy), 0.0f).x;
    float lz_g = (near_times_far == 0.0f) ? 0.0f : (near_times_far * rcp(mad(far_minus_near, d_g, near_p)));
    float3 P_rel_g = float3(
        (ray_dir.x == 0.0f) ? 0.0f : (lz_g * ray_dir.x),
        (ray_dir.y == 0.0f) ? 0.0f : (lz_g * ray_dir.y),
        (ray_dir.z == 0.0f) ? 0.0f : (lz_g * ray_dir.z));
    float3 P_world_g = P_rel_g - cam_origin;

    // 3. Glint material CBV lookup (cb_glints = T(ud0, 181), 3 float4s per material)
    float ndf_max_scale = asfloat(0x3ea2f983u);
    uint  glint_mode    = 1u;
    float micro_rough_raw = 0.0f;
    float log_dens_raw    = 1.0f;

    if (glint_idx != 0u && glint_idx < 16u)
    {
        RageCBV cb_glints = rage_cbv(ud0, 181u);
        uint base_off = (3u * glint_idx) << 4;
        uint4 r2 = cb_glints.Load4(base_off + 32u);
        uint mode_raw = r2.y;
        float eff_r = rough;

#if TL_HAS_WETNESS
        if (mode_raw == 2u)
        {
            if (wet_amt <= asfloat(cb_global.Load(1620u)))
            {
                if (wet_amt <= asfloat(cb_global.Load(1616u)))
                {
                    glint_mode = 1u;
                    eff_r = rough;
                }
                else
                {
                    glint_mode = 2u;
                    eff_r = wet_rough;
                }
            }
            else
            {
                glint_mode = 0u;
                eff_r = rough;
            }
        }
        else
        {
            glint_mode = (mode_raw == 1u && wet_amt > asfloat(0x3e99999au)) ? 0u : 1u;
            eff_r = rough;
        }
#else
        // Dry shader: wet_amt == 0.0f statically!
        if (mode_raw == 2u)
        {
            float thr1620 = asfloat(cb_global.Load(1620u));
            if (0.0f <= thr1620)
            {
                float thr1616 = asfloat(cb_global.Load(1616u));
                if (0.0f <= thr1616) { glint_mode = 1u; eff_r = rough; }
                else                 { glint_mode = 2u; eff_r = 0.0f;  }
            }
            else
            {
                glint_mode = 0u;
                eff_r = rough;
            }
        }
        else
        {
            glint_mode = 1u;
            eff_r = rough;
        }
#endif

        float4 r0 = asfloat(cb_glints.Load4(base_off + 0u));
        float4 r1 = asfloat(cb_glints.Load4(base_off + 16u));
        const float3 kLuma = float3(asfloat(0x3e59999au), asfloat(0x3f372474u), asfloat(0x3d93a92au));
        float luma = dot(kLuma, gb_73.rgb);
        log_dens_raw    = lerp(lerp(r0.x, r0.y, luma), lerp(r0.z, r0.w, luma), eff_r);
        micro_rough_raw = lerp(lerp(r1.x, r1.y, luma), lerp(r1.z, r1.w, luma), eff_r);
        ndf_max_scale   = max(1.0f, asfloat(r2.x)) * asfloat(0x3ea2f983u);
    }

    // 4. Coarse 2x2 quad derivatives & triplanar UV + 2x2 Jacobian
    float3 dPdx_w = float3(
        QuadReadLaneAt(P_world_g.x, 1) - QuadReadLaneAt(P_world_g.x, 0),
        QuadReadLaneAt(P_world_g.y, 1) - QuadReadLaneAt(P_world_g.y, 0),
        QuadReadLaneAt(P_world_g.z, 1) - QuadReadLaneAt(P_world_g.z, 0));
    float3 dPdy_w = float3(
        QuadReadLaneAt(P_world_g.x, 2) - QuadReadLaneAt(P_world_g.x, 0),
        QuadReadLaneAt(P_world_g.y, 2) - QuadReadLaneAt(P_world_g.y, 0),
        QuadReadLaneAt(P_world_g.z, 2) - QuadReadLaneAt(P_world_g.z, 0));
    float3 dPdx_r = float3(
        QuadReadLaneAt(P_rel_g.x, 1) - QuadReadLaneAt(P_rel_g.x, 0),
        QuadReadLaneAt(P_rel_g.y, 1) - QuadReadLaneAt(P_rel_g.y, 0),
        QuadReadLaneAt(P_rel_g.z, 1) - QuadReadLaneAt(P_rel_g.z, 0));
    float3 dPdy_r = float3(
        QuadReadLaneAt(P_rel_g.x, 2) - QuadReadLaneAt(P_rel_g.x, 0),
        QuadReadLaneAt(P_rel_g.y, 2) - QuadReadLaneAt(P_rel_g.y, 0),
        QuadReadLaneAt(P_rel_g.z, 2) - QuadReadLaneAt(P_rel_g.z, 0));

    float3 gn_raw = cross(dPdx_w, dPdy_w);
    float  gn_rlen = abs(rsqrt(dot(gn_raw, gn_raw)));
    float3 gn = float3(
        (abs(gn_raw.x) == 0.0f) ? 0.0f : (abs(gn_raw.x) * gn_rlen),
        (abs(gn_raw.y) == 0.0f) ? 0.0f : (abs(gn_raw.y) * gn_rlen),
        (abs(gn_raw.z) == 0.0f) ? 0.0f : (abs(gn_raw.z) * gn_rlen));
    float gn_max = max(max(gn.x, gn.y), gn.z);
    bool x_dom = (gn_max == gn.x);
    bool y_dom = (gn_max == gn.y);
    bool xy_dom = x_dom || y_dom;

    float uv_u = x_dom ? P_world_g.y : P_world_g.x;
    float uv_v = xy_dom ? P_world_g.z : P_world_g.y;
    float du_dx_l = x_dom ? dPdx_r.y : dPdx_r.x;
    float du_dy_l = x_dom ? dPdy_r.y : dPdy_r.x;
    float dv_dx_l = xy_dom ? dPdx_r.z : dPdx_r.y;
    float dv_dy_l = xy_dom ? dPdy_r.z : dPdy_r.y;

    float u_avg     = 0.25f * tl_quad_sum_f(uv_u);
    float v_avg     = 0.25f * tl_quad_sum_f(uv_v);
    float du_dx     = 0.25f * tl_quad_sum_f(du_dx_l);
    float du_dy     = 0.25f * tl_quad_sum_f(du_dy_l);
    float dv_dx     = 0.25f * tl_quad_sum_f(dv_dx_l);
    float dv_dy     = 0.25f * tl_quad_sum_f(dv_dy_l);
    float log_d_sum = tl_quad_sum_f(log_dens_raw);
    float mr_sum    = tl_quad_sum_f(micro_rough_raw);

    uint gm_x = min(glint_mode, QuadReadAcrossX(glint_mode));
    uint glint_mode_quad = min(gm_x, QuadReadAcrossY(gm_x));

    float one_m_ao = 1.0f - gb_125_y;
    float dens_base    = 32.0f * mad(mad(0.25f, log_d_sum, -1.0f), one_m_ao, 1.0f);
    float micro_spread = (12.5f * one_m_ao) * mr_sum;

    TlGlintState gs;
    gs.flags         = glint_mode_quad;
    gs.ndf_max_scale = ndf_max_scale;
    gs.N_v           = float3(0.0f, 0.0f, 0.0f);
    gs.w_v           = float3(0.0f, 0.0f, 0.0f);
    gs.o0            = float2(0.0f, 0.0f);
    gs.o1            = float2(0.0f, 0.0f);
    gs.o2            = float2(0.0f, 0.0f);

    float det_j = mad(du_dx, dv_dy, -(du_dy * dv_dx));
    if (det_j != 0.0f)
    {
        float inv_det = rcp(det_j);
        // Inverse 2x2 Jacobian J^-1 = [ j00 j01 ; j10 j11 ]
        float j00 = tl_mul_z(dv_dy,  inv_det);
        float j01 = tl_mul_z(-du_dy, inv_det);
        float j10 = tl_mul_z(-dv_dx, inv_det);
        float j11 = tl_mul_z(du_dx,  inv_det);

        // Covariance matrix M = (J^-1)^T * J^-1 = [ m00 m01 ; m01 m11 ]
        float m00 = mad(j10, j10, j00 * j00);
        float m11 = mad(j11, j11, j01 * j01);
        float m01 = mad(j10, j11, tl_mul_zz(j01, j00));

        float tr = m11 + m00;
        float half_tr = asfloat(0x3f00000au) * tr;
        float disc = sqrt(mad(half_tr, half_tr, mad(m01, m01, -(m11 * m00))));
        float lam_min = mad(asfloat(0x3f00000au), tr, -disc);
        float lam_max = mad(asfloat(0x3f00000au), tr,  disc);

        float aniso = min(1024.0f, tl_mul_zz(rsqrt(lam_min), sqrt(lam_max)));
        float glint_scale_cb = asfloat(cb_22.Load(288u));
        float minor_s = max(asfloat(0x38d1b717u), tl_mul_z(glint_scale_cb, 0.5f * rsqrt(lam_max)));

        // Principal eigenvector orientation theta = atan2(-ev.y, ev.x)
        float ev_y_raw = mad(-j11, j11, mad(-j01, j01, lam_min));
        float ev_rlen  = rsqrt(mad(ev_y_raw, ev_y_raw, m01 * m01));
        float ev_x = tl_mul_z(m01, ev_rlen);
        float ev_y = tl_mul_z(ev_y_raw, ev_rlen);
        float theta = tl_glint_atan2(-ev_y, ev_x);

        int   aniso_lvl_i = int(log2(aniso));
        float aniso_exp   = exp2(float(aniso_lvl_i));
        float aniso_base  = max(1.0f, aniso_exp);
        float aniso_m     = max(aniso_exp, 2.0f);
        float inv_an_b    = rcp(aniso_base);
        float inv_an_m    = rcp(aniso_m);

        float aniso_f      = saturate(tl_mul_z(inv_an_b, aniso - aniso_base));
        float one_m_an_f   = saturate(mad(-inv_an_b, aniso - aniso_base, 1.0f));
        float log2_ms      = log2(minor_s);
        int   scale_lvl_i  = int(log2_ms);
        float scale_f      = frac(log2_ms);
        float s0_val       = exp2(float(scale_lvl_i));
        float s1_val       = exp2(float(scale_lvl_i + 1));

        float th_step  = asfloat(0x3fc90fdbu) * inv_an_m;
        int   th_slot  = int(tl_mul_z(theta, rcp(th_step)));
        float th0      = float(th_slot) * th_step;
        float th_mid   = (float(th_slot) + 0.5f) * th_step;
        float th_base  = (theta < th_mid) ? th0 : th_mid;
        float theta_f  = saturate((theta - th_base) * (asfloat(0x3fa2f983u) * aniso_m));
        float th_pos   = (th_base <= 0.0f) ? (th_base + asfloat(0x40490fdbu)) : th_base;
        float th_p1    = mad(asfloat(0x3ec90fdbu), inv_an_m, th_base);
        float th_p2    = mad(asfloat(0x3f490fdbu), inv_an_m, th_base);

        // 5. Anisotropic MIP-pyramid 9-tetrahedron decomposition
        bool is_iso = (aniso_base == 1.0f);
        float p_th = is_iso ? (theta_f * aniso_f) : theta_f;
        float3 vA, vB, vC, vD;

        if (is_iso)
        {
            if (scale_f <= one_m_an_f)
            {
                vA = float3(0.0f, 0.0f, 0.0f); vB = float3(0.0f, 1.0f, 0.0f);
                vC = float3(1.0f, 1.0f, 0.0f); vD = float3(0.0f, 0.0f, 1.0f);
            }
            else if (saturate(tl_mul_z(scale_f - 1.0f + aniso_f, rcp(aniso_f))) <= theta_f)
            {
                vA = float3(1.0f, 1.0f, 1.0f); vB = float3(0.0f, 0.0f, 1.0f);
                vC = float3(1.0f, 1.0f, 0.0f); vD = float3(0.0f, 1.0f, 0.0f);
            }
            else
            {
                vA = float3(0.0f, 1.0f, 0.0f); vB = float3(0.0f, 0.0f, 1.0f);
                vC = float3(0.0f, 1.0f, 1.0f); vD = float3(1.0f, 1.0f, 1.0f);
            }
        }
        else if (theta_f < 0.5f && (theta_f + theta_f) < aniso_f)
        {
            if (scale_f <= one_m_an_f)
            {
                vA = float3(0.0f, 0.0f, 0.0f); vB = float3(0.0f, 1.0f, 0.0f);
                vC = float3(0.5f, 1.0f, 0.0f); vD = float3(0.0f, 0.0f, 1.0f);
            }
            else
            {
                float inv_a = rcp(aniso_f);
                bool c_l = saturate(tl_mul_z(scale_f - 1.0f + aniso_f, inv_a))
                        <= saturate(tl_mul_z(theta_f + theta_f, inv_a));
                if (c_l)
                {
                    vA = float3(0.5f, 1.0f, 0.0f); vB = float3(0.0f, 1.0f, 0.0f);
                    vC = float3(0.5f, 1.0f, 1.0f); vD = float3(0.0f, 0.0f, 1.0f);
                }
                else
                {
                    vA = float3(0.0f, 1.0f, 0.0f); vB = float3(0.0f, 1.0f, 1.0f);
                    vC = float3(0.5f, 1.0f, 1.0f); vD = float3(0.0f, 0.0f, 1.0f);
                }
            }
        }
        else if (mad(theta_f - 0.5f, -2.0f, 1.0f) > aniso_f)
        {
            if (scale_f >= one_m_an_f)
            {
                vA = float3(0.5f, 1.0f, 0.0f); vB = float3(0.0f, 0.0f, 1.0f);
                vC = float3(0.5f, 1.0f, 1.0f); vD = float3(1.0f, 0.0f, 1.0f);
            }
            else
            {
                float lo = mad(one_m_an_f, -0.5f, 0.5f);
                float hi = mad(one_m_an_f,  0.5f, 0.5f);
                float inv_om = rcp(one_m_an_f);
                if ((asuint(inv_om) & 0x7FFFFFFFu) == 0x7F800000u) inv_om = asfloat(0x7F800000u);
                float inv_sp = rcp(hi - lo);
                if ((asuint(inv_sp) & 0x7FFFFFFFu) == 0x7F800000u) inv_sp = asfloat(0x7F800000u);
                if (saturate(scale_f * inv_om) <= saturate((theta_f - lo) * inv_sp))
                {
                    vA = float3(1.0f, 0.0f, 0.0f); vB = float3(0.0f, 0.0f, 0.0f);
                    vC = float3(0.5f, 1.0f, 0.0f); vD = float3(1.0f, 0.0f, 1.0f);
                }
                else
                {
                    vA = float3(0.0f, 0.0f, 0.0f); vB = float3(0.0f, 0.0f, 1.0f);
                    vC = float3(1.0f, 0.0f, 1.0f); vD = float3(0.5f, 1.0f, 0.0f);
                }
            }
        }
        else
        {
            if (scale_f <= one_m_an_f)
            {
                vA = float3(1.0f, 0.0f, 0.0f); vB = float3(1.0f, 1.0f, 0.0f);
                vC = float3(0.5f, 1.0f, 0.0f); vD = float3(1.0f, 0.0f, 1.0f);
            }
            else
            {
                float inv_a = rcp(aniso_f);
                float rhs_t = (theta_f - 0.5f) * 2.0f - 1.0f + aniso_f;
                if (saturate(tl_mul_z(scale_f - 1.0f + aniso_f, inv_a)) <= saturate(tl_mul_z(rhs_t, inv_a)))
                {
                    vA = float3(1.0f, 1.0f, 0.0f); vB = float3(1.0f, 0.0f, 1.0f);
                    vC = float3(0.5f, 1.0f, 0.0f); vD = float3(1.0f, 1.0f, 1.0f);
                }
                else
                {
                    vA = float3(0.5f, 1.0f, 0.0f); vB = float3(1.0f, 1.0f, 1.0f);
                    vC = float3(0.5f, 1.0f, 1.0f); vD = float3(1.0f, 0.0f, 1.0f);
                }
            }
        }

        // Exact 3x3 barycentric solve for p = (p_th, aniso_f, scale_f) in tetrahedron (vA, vB, vC, vD)
        float3 eA = vA - vD;
        float3 eB = vB - vD;
        float3 eC = vC - vD;
        float3 dp = float3(p_th, aniso_f, scale_f) - vD;
        float3 cBC = cross(eB, eC);
        float3 cCA = cross(eC, eA);
        float3 cAB = cross(eA, eB);
        float  inv_vol = rcp(dot(eA, cBC));
        float  wA = dot(dp, cBC) * inv_vol;
        float  wB = dot(dp, cCA) * inv_vol;
        float  wC = dot(dp, cAB) * inv_vol;
        float  wD = 1.0f - (wA + wB + wC);

        // Quad lane selects one of the 4 tetrahedron vertices (matches ((px.x&1)<<1)|(px.y&1))
        uint q_idx = ((px.x & 1u) << 1) | (px.y & 1u);
        float3 sel_v = (q_idx == 0u) ? vA : ((q_idx == 1u) ? vB : ((q_idx == 2u) ? vC : vD));
        float  w_tet = (q_idx == 0u) ? wA : ((q_idx == 1u) ? wB : ((q_idx == 2u) ? wC : wD));

        uint an_sel = uint(sel_v.y);
        uint th_sel = uint(sel_v.x + sel_v.x);
        uint sc_sel = uint(sel_v.z);

        float an_v = (an_sel == 1u) ? (aniso_base + aniso_base) : aniso_base;
        float th_v = 0.0f;
        if (!(is_iso && an_sel == 0u))
        {
            if (th_sel == 0u)      th_v = th_pos;
            else if (th_sel == 1u) th_v = th_p1;
            else if (th_sel == 2u) th_v = th_p2;
        }
        float sc_v  = (sc_sel == 1u) ? s1_val : s0_val;
        float sc_lv = (sc_sel == 1u) ? float(scale_lvl_i + 1) : float(scale_lvl_i);
        float sc_sq = sc_v * sc_v;

        // Wrap angle to [-PI, PI] for sin/cos + 3D level hash
        float cyc = th_v * asfloat(0x3e22f983u);
        float th_mod = mad(asfloat(0xc0c90fdbu), trunc(cyc), th_v);
        float f_cyc = mad(th_v, asfloat(0x3e22f983u), -trunc(cyc));
        float r_cyc = (f_cyc == 0.0f) ? f_cyc : (f_cyc - round(f_cyc));
        float ang_rad = r_cyc * asfloat(0x40c90fdbu);
        float s_th = (abs(r_cyc) == 0.5f)  ? 0.0f : sin(ang_rad);
        float c_th = (abs(r_cyc) == 0.25f) ? 0.0f : cos(ang_rad);

        // Rotate & scale UV into anisotropic simplex lattice
        float inv_sc = rcp(sc_v);
        float inv_an_sc = rcp(an_v * sc_v);
        float ru = tl_mul_z(mad(c_th, u_avg,  s_th * v_avg), inv_sc);
        float rv = tl_mul_z(mad(c_th, v_avg, -s_th * u_avg), inv_an_sc);
        float su = mad(asfloat(0xbf13cd3au), rv, ru);
        float sv = asfloat(0x3f93cd3au) * rv;

        // 3D level seed hash (exact component swizzle dot(h3, h3.xzy + 33.33) matching Oracle L1916-1950)
        float3 h3 = frac(float3(th_mod, an_v, sc_lv) * asfloat(0x3dd32618u));
        float  hd = dot(h3, h3.xzy + asfloat(0x420551ecu));
        float  hf = frac(((h3.x + h3.z) + 2.0f * hd) * (h3.y + hd));
        uint   s_lvl = tl_glint_lcg24(uint(hf * asfloat(0x4f800000u)));

        // Simplex triangle vertex indices & barycentric coordinates
        int   iu = int(floor(su));
        int   iv = int(floor(sv));
        float fu = frac(su);
        float fv = frac(sv);
        float rem = (1.0f - fu) - fv;
        int   tri_off = (rem > 0.0f) ? 0 : 1;
        int   tri_opp = 1 - tri_off;
        float tri_f   = float(tri_off);
        float s_tri   = mad(tri_f, 2.0f, -1.0f);

        uint hx0 = tl_glint_lcg24(asuint(iu + tri_off));
        uint hy0 = tl_glint_lcg24(asuint(iv + tri_off));
        uint hy1 = tl_glint_lcg24(asuint(iv + tri_opp));
        uint hx1 = tl_glint_lcg24(asuint(iu + tri_opp));

        uint3 hv0 = tl_glint_hash3(hx0, hy0, s_lvl);
        uint3 hv1 = tl_glint_hash3(hx0, hy1, s_lvl);
        uint3 hv2 = tl_glint_hash3(hx1, hy0, s_lvl);

        float cell_area = sc_sq * an_v;
        float N0 = max(asfloat(0x38d1b717u), tl_mul_z(cell_area, tl_glint_norm_q(hv0.x, dens_base, micro_spread)));
        float N1 = max(asfloat(0x38d1b717u), tl_mul_z(cell_area, tl_glint_norm_q(hv1.x, dens_base, micro_spread)));
        float N2 = max(asfloat(0x38d1b717u), tl_mul_z(cell_area, tl_glint_norm_q(hv2.x, dens_base, micro_spread)));

        float b0 = rem * s_tri;
        float b1 = mad(-s_tri, fv, tri_f);
        float b2 = mad(-s_tri, fu, tri_f);

        gs.flags |= (is_glint_px ? 4u : 0u);
        gs.N_v = float3(N0, N1, N2) * w_tet;
        gs.w_v = float3(tl_mul_z(b0, rcp(-N0)), b1 * rcp(N1), b2 * rcp(N2));
        gs.o0  = float2(float(hv0.y & 0xFFFFFFu), float(hv0.z & 0xFFFFFFu)) * asfloat(0x38000000u);
        gs.o1  = float2(float(hv1.y & 0xFFFFFFu), float(hv1.z & 0xFFFFFFu)) * asfloat(0x38000000u);
        gs.o2  = float2(float(hv2.y & 0xFFFFFFu), float(hv2.z & 0xFFFFFFu)) * asfloat(0x38000000u);
    }

    return gs;
}

// Single simplex-vertex 2x2 bilinear binomial-Gaussian slope-grid microfacet counter
// Computing per-vertex binomial moments inside keeps peak VGPRs minimal across the 3 vertices.
static inline float tl_glint_eval_vertex(
    float sx,
    float sy,
    float N_cnt,
    float p_step,
    float one_m_p,
    float log2_1mp)
{
    float mean_k = (N_cnt - 1.0f) * p_step;
    float std_k  = sqrt(mean_k * one_m_p);
    float p_zero = exp2(tl_mul_z(N_cnt, log2_1mp));
    float p_hit  = 1.0f - p_zero;
    float w_sm   = (asfloat(0x3dcccccdu) * saturate(10.0f * p_hit)) * saturate(10.0f * p_zero);

    uint ix = uint(floor(sx)) & 0xFFFFFFu;
    uint iy = uint(floor(sy)) & 0xFFFFFFu;
    uint m  = ix * 12616645u;
    uint hx0 = m + 1013904223u;
    uint hx1 = (((m + 1640531513u) & 0xFFFFFFu) * 12616645u) + 1013904223u;
    uint hy  = (iy * 12616645u) + 1013904223u;
    uint h0  = ((hy & 0xFFFFFFu) * (hx1 & 0xFFFFFFu)) + hx0;
    uint h0x = h0 ^ (h0 >> 12);
    uint h0_24 = h0 & 0xFFFFFFu;

    // Hash stream A -> Bernoulli uniforms p00, p01, p10, p11 in [0, 1)
    uint a1 = (h0_24 * 15614726u) + hy;
    uint a1_24 = a1 & 0xFFFFFFu;
    uint a2 = (h0_24 * a1_24) + 0x98EE4306u;
    uint a3 = (a1_24 * (a2 & 0xFFFFFFu)) + hx1;
    uint ax = a1 ^ (a1 >> 12);
    uint ay = a3 ^ (a3 >> 12);
    uint az = a2 ^ (a2 >> 12);
    uint u00 = ((ax & 0xFFFFFFu) * (ay & 0xFFFFFFu)) + h0x;
    uint u01 = ((u00 & 0xFFFFFFu) * (az & 0xFFFFFFu)) + ax;
    uint u10 = ((u00 & 0xFFFFFFu) * (u01 & 0xFFFFFFu)) + az;
    uint u11 = ((u01 & 0xFFFFFFu) * (u10 & 0xFFFFFFu)) + ay;
    float4 pu = float4(
        float(u00 & 0xFFFFFFu), float(u01 & 0xFFFFFFu),
        float(u10 & 0xFFFFFFu), float(u11 & 0xFFFFFFu)) * asfloat(0x33800000u);

    // Hash stream B -> Gaussian uniforms g00, g01, g10, g11 in [-1, 1)
    uint b1 = (h0_24 * 5876295u) + hy;
    uint b1_24 = b1 & 0xFFFFFFu;
    uint b2 = (h0_24 * b1_24) + 0x9359AA47u;
    uint b3 = (b1_24 * (b2 & 0xFFFFFFu)) + hx1;
    uint bx = b1 ^ (b1 >> 12);
    uint by = b3 ^ (b3 >> 12);
    uint bz = b2 ^ (b2 >> 12);
    uint v00 = ((bx & 0xFFFFFFu) * (by & 0xFFFFFFu)) + h0x;
    uint v01 = ((v00 & 0xFFFFFFu) * (bz & 0xFFFFFFu)) + bx;
    uint v10 = ((v00 & 0xFFFFFFu) * (v01 & 0xFFFFFFu)) + bz;
    uint v11 = ((v01 & 0xFFFFFFu) * (v10 & 0xFFFFFFu)) + by;
    float4 gu = mad(asfloat(0x34000000u), float4(
        float(v00 & 0xFFFFFFu), float(v01 & 0xFFFFFFu),
        float(v10 & 0xFFFFFFu), float(v11 & 0xFFFFFFu)), -1.0f);

    float4 bern;
    if (w_sm > asfloat(0x33d6bf95u))
    {
        float inv_2w = -0.5f * rcp(w_sm);
        float thr = p_hit + w_sm;
        float4 d = pu - thr;
        bern = float4(
            saturate(tl_mul_z(d.x, inv_2w)),
            saturate(tl_mul_z(d.y, inv_2w)),
            saturate(tl_mul_z(d.z, inv_2w)),
            saturate(tl_mul_z(d.w, inv_2w)));
    }
    else
    {
        bern = float4(
            (pu.x < p_hit) ? 1.0f : 0.0f,
            (pu.y < p_hit) ? 1.0f : 0.0f,
            (pu.z < p_hit) ? 1.0f : 0.0f,
            (pu.w < p_hit) ? 1.0f : 0.0f);
    }

    // Clean clamp(floor(mean + std*g), 0, N_cnt) replaces Oracle's 132 NaN-med3 instructions!
    float4 cnt = (1.0f + clamp(floor(mad(gu, std_k, mean_k)), 0.0f, N_cnt)) * bern;
    float fx = frac(sx);
    float fy = frac(sy);
    float bot = lerp(cnt.x, cnt.z, fx); // c00 -> c10
    float top = lerp(cnt.y, cnt.w, fx); // c01 -> c11
    return lerp(bot, top, fy);
}

// Shared Binomial Glint NDF Evaluator (replaces GGX NDF for base or wet coat when mode matches)
static inline float tl_eval_glint_ndf(
    TlGlintState gs,
    float2 H_xy,
    float alpha,
    float ggx_ndf,
    float glint_fade)
{
    if (!tl_quad_any_b(glint_fade < 1.0f))
        return ggx_ndf;

    bool self_v = tl_glint_self_valid(gs);
    float self_vf = self_v ? 1.0f : 0.0f;
    float alpha_c = min(asfloat(0x3f7ff972u), alpha);
    float inv_a   = tl_mul_z(alpha, rcp(alpha * alpha));
    float ndf_max = (inv_a * inv_a) * gs.ndf_max_scale;

    // Masked quad average over valid glint lanes (all QuadReadAcross* in quad-uniform control flow!)
    float s_max = self_v ? ndf_max : 0.0f;
    float s_ggx = self_v ? ggx_ndf : 0.0f;
    float s_alp = self_v ? alpha_c : 0.0f;
    float cnt   = self_vf;

    float vx_f = QuadReadAcrossX(self_vf);
    float vy_f = QuadReadAcrossY(self_vf);
    float vd_f = QuadReadAcrossDiagonal(self_vf);

    float mx_x = QuadReadAcrossX(ndf_max), gx_x = QuadReadAcrossX(ggx_ndf), ax_x = QuadReadAcrossX(alpha_c);
    float mx_y = QuadReadAcrossY(ndf_max), gx_y = QuadReadAcrossY(ggx_ndf), ax_y = QuadReadAcrossY(alpha_c);
    float mx_d = QuadReadAcrossDiagonal(ndf_max), gx_d = QuadReadAcrossDiagonal(ggx_ndf), ax_d = QuadReadAcrossDiagonal(alpha_c);

    if (vx_f != 0.0f) { s_max += mx_x; s_ggx += gx_x; s_alp += ax_x; cnt += 1.0f; }
    if (vy_f != 0.0f) { s_max += mx_y; s_ggx += gx_y; s_alp += ax_y; cnt += 1.0f; }
    if (vd_f != 0.0f) { s_max += mx_d; s_ggx += gx_d; s_alp += ax_d; cnt += 1.0f; }

    float glint_ndf = ggx_ndf;
    if (cnt != 0.0f)
    {
        float inv_cnt   = rcp(cnt);
        float max_avg   = tl_mul_z(s_max, inv_cnt);
        float ggx_avg   = tl_mul_z(s_ggx, inv_cnt);
        float alpha_avg = tl_mul_z(s_alp, inv_cnt);
        float inv_alpha = rcp(alpha_avg);
        float inv_max   = rcp(max_avg);

        float prob_raw  = tl_mul_zz(ggx_avg, inv_max);
        float p_step    = tl_mul_zz(alpha_avg, prob_raw);
        float one_m_p   = mad(-alpha_avg, prob_raw, 1.0f);
        float log2_1mp  = log2(one_m_p);

        float hx_s = tl_mul_z(abs(H_xy.x), inv_alpha);
        float hy_s = tl_mul_z(abs(H_xy.y), inv_alpha);

        float acc = 0.0f;
        acc = mad(tl_glint_eval_vertex(hx_s + gs.o0.x, hy_s + gs.o0.y, gs.N_v.x, p_step, one_m_p, log2_1mp), gs.w_v.x, acc);
        acc = mad(tl_glint_eval_vertex(hx_s + gs.o1.x, hy_s + gs.o1.y, gs.N_v.y, p_step, one_m_p, log2_1mp), gs.w_v.y, acc);
        acc = mad(tl_glint_eval_vertex(hx_s + gs.o2.x, hy_s + gs.o2.y, gs.N_v.z, p_step, one_m_p, log2_1mp), gs.w_v.z, acc);

        // Quad average: self (always weight 1) + valid neighbors (all QuadReadAcross* quad-uniform!)
        float acc_x = QuadReadAcrossX(acc);
        float acc_y = QuadReadAcrossY(acc);
        float acc_d = QuadReadAcrossDiagonal(acc);
        float q_sum = acc;
        float q_cnt = 1.0f;
        if (vx_f != 0.0f) { q_sum += acc_x; q_cnt += 1.0f; }
        if (vy_f != 0.0f) { q_sum += acc_y; q_cnt += 1.0f; }
        if (vd_f != 0.0f) { q_sum += acc_d; q_cnt += 1.0f; }

        float avg_val   = tl_mul_z(q_sum, rcp(q_cnt));
        float scale_ndf = tl_mul_z(4.0f * max_avg, inv_alpha);
        glint_ndf = tl_mul_zz(scale_ndf, avg_val);
    }
    return lerp(glint_ndf, ggx_ndf, glint_fade);
}

#endif // NV_LIGHTING_TL_GLINTS_HLSLI
