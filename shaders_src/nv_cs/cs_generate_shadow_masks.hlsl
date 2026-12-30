// Clean-room HLSL implementation of GTA VI local shadow mask generation.
// Covers both variants via compile-time macro SHADOW_CHECKERBOARD:
//   - SHADOW_CHECKERBOARD=1 : shadowmask:CS_GenerateShadowMasks_Checkerboard_NoHair
//                             key b690dcdb564a9e2589e317b5f33c6962, [numthreads(4,8,1)], Wave32
//   - SHADOW_CHECKERBOARD=0 : shadowmask:CS_GenerateShadowMasks_HairOnly
//                             key ee48bcb1aac85b7a51a61c237a4e104b, [numthreads(8,8,1)], Wave64/Wave32
//
// Route A Native PC ABI (zero bridge):
//   - b0 (space0): 36 x uint root constants (ud[0] = table0 byte base, ud[1] = table1 byte base)
//   - s0..s3 (space0): 4 inherited static samplers (s0 linear wrap, s1 cmp4 clamp, s2 point clamp, s3 point border)
//   - Bindless pool0 shadow atlases loaded from table0[0] (+4 per 136B caster) and table0[178] (+536/+540)

#include "rage_abi.hlsli"
#include "rage_wave.hlsli"

#ifndef SHADOW_CHECKERBOARD
#define SHADOW_CHECKERBOARD 1
#endif

SamplerState           g_samp_linear_wrap  : register(s0, space0);
SamplerComparisonState g_samp_cmp_clamp    : register(s1, space0);
SamplerState           g_samp_point_clamp  : register(s2, space0);
SamplerState           g_samp_point_border : register(s3, space0);

// ----------------------------------------------------------------------------
// Zero shared memory across all variants:
//   - Checkerboard 4x8 (Wave32): single wave, 0 B LDS, 0 barriers
//   - HairOnly 8x8 (Wave64):     single wave, 0 B LDS, 0 barriers
//   - HairOnly 32x1 (Wave32):    single wave (2 px/lane, matches Oracle W32), 0 B LDS, 0 barriers
// ----------------------------------------------------------------------------

// ----------------------------------------------------------------------------
// Math & bit-exact helpers (matching legacy zero-preserving multiplies)
// ----------------------------------------------------------------------------
static inline float mul_safe(float a, float b)
{
    return (a == 0.0f) ? 0.0f : (a * b);
}

static inline float3 mul_safe3(float3 v, float s)
{
    return float3(mul_safe(v.x, s), mul_safe(v.y, s), mul_safe(v.z, s));
}

static inline float dot2_yx(float2 a, float2 b)
{
    return mad(a.x, b.x, a.y * b.y);
}

static inline float dot3_yxz(float3 a, float3 b)
{
    return mad(a.z, b.z, mad(a.x, b.x, a.y * b.y));
}

static inline float3 normalize_safe(float3 v)
{
    float inv_len = rsqrt(dot3_yxz(v, v));
    return mul_safe3(v, inv_len);
}

static inline float3 decode_oct_12x2(float3 enc)
{
    uint b0 = (uint)(enc.x * 255.0f);
    uint b1 = (uint)(enc.y * 255.0f);
    uint b2 = (uint)(enc.z * 255.0f);
    uint packed = (b2 << 16) | (b1 << 8) | b0;
    float2 f = float2((float)(packed & 4095u), (float)((packed >> 12) & 4095u)) * 0.000488400517f - 1.0f;
    float z = 1.0f - abs(f.x) - abs(f.y);
    float t = saturate(-z);
    f.x += (f.x >= 0.0f) ? -t : t;
    f.y += (f.y >= 0.0f) ? -t : t;
    return normalize_safe(float3(f.x, f.y, z));
}

static inline float3 decode_oct_unorm2(float2 enc)
{
    float2 f = enc * 2.0f - 1.0f;
    float z = 1.0f - abs(f.x) - abs(f.y);
    float t = saturate(-z);
    f.x += (f.x >= 0.0f) ? -t : t;
    f.y += (f.y >= 0.0f) ? -t : t;
    return normalize_safe(float3(f.x, f.y, z));
}

static inline float3 unpack_f16x3_norm(uint word0, uint word1)
{
    float x = f16tof32(word0 & 0xFFFFu);
    float y = f16tof32(word0 >> 16);
    float z = f16tof32(word1 & 0xFFFFu);
    float inv_len = rsqrt(mad(z, z, mad(x, x, y * y)));
    return float3(x * inv_len, y * inv_len, z * inv_len);
}

// Branchless zero-memory bitmask LUT (exact for mat_id 0..31; eliminates 30-level v_cmpx ladder)
static inline uint map_material_flags(uint mat_id)
{
    uint b = 1u << (mat_id & 31u);
    uint f = 0u;
    if ((b & 0x0003e002u) != 0u) f |= 1u;
    if ((b & 0x00710008u) != 0u) f |= 2u;
    if ((b & 0x000c2004u) != 0u) f |= 4u;
    if ((b & 0x001c0080u) != 0u) f |= 8u;
    if ((b & 0x08000020u) != 0u) f |= 16u;
    if ((b & 0x20680000u) != 0u) f |= 32u;
    if ((b & 0x01800010u) != 0u) f |= 64u;
    if ((b & 0x00000040u) != 0u) f |= 128u;
    if ((b & 0x02c00200u) != 0u) f |= 512u;
    if ((b & 0x00600000u) != 0u) f |= 1024u;
    if ((b & 0x0c020100u) != 0u) f |= 4096u;
    if ((b & 0x20000000u) != 0u) f |= 8192u;
    if ((b & 0x00000400u) != 0u) f |= 16384u;
    if ((b & 0x0300d800u) != 0u) f |= 32768u;
    if ((b & 0x00009000u) != 0u) f |= 65536u;
    if ((b & 0x0c000000u) != 0u) f |= 131072u;
    if ((b & 0x10000000u) != 0u) f |= 262144u;
    return f;
}

static inline void compute_blue_noise_rot(float bn0, uint frame_idx, out float sin_a, out float cos_a)
{
    float u = frac(mad(0.618034005f, (float)(frame_idx & 63u), bn0));
    float d = u - trunc(u);
    float r = (d == 0.0f) ? d : (d - round(d));
    // Runtime SGPR zero mask prevents LLPC from cancelling (r * 2*pi) * (1/(2*pi)) -> r
    // before v_sin_f32/v_cos_f32, preserving Oracle's exact 2-mul rounding on RDNA4.
    uint  zrt = (frame_idx == 0xFFFFFFFFu) ? 1u : 0u;
    float ang = asfloat(asuint(r * 6.28318548f) ^ zrt);
    sin_a = (abs(r) == 0.5f)  ? 0.0f : sin(ang);
    cos_a = (abs(r) == 0.25f) ? 0.0f : cos(ang);
}

static inline float3 build_ortho_up(float3 dir)
{
    float3 a = abs(dir);
    if (a.z >= a.x && a.z >= a.y)
    {
        float s = (dir.z != 0.0f) ? ((dir.z < 0.0f) ? 1.0f : -1.0f) : 0.0f;
        return float3(s, 0.0f, 0.0f);
    }
    if (a.y < a.x || a.y < a.z)
    {
        float s = (dir.x != 0.0f) ? ((dir.x < 0.0f) ? 1.0f : -1.0f) : 0.0f;
        return float3(0.0f, 0.0f, s);
    }
    float s = (dir.y != 0.0f) ? ((dir.y < 0.0f) ? 1.0f : -1.0f) : 0.0f;
    return float3(s, 0.0f, 0.0f);
}

static inline float3 cube_dir_to_uv_slice(float3 v, uint slice_shift)
{
    float3 a = abs(v);
    bool is_z = (a.z >= a.x) && (a.z >= a.y);
    bool is_y = (a.y >= a.x);
    uint face_z = (v.z < 0.0f) ? 5u : 4u;
    uint face_y = (v.y < 0.0f) ? 3u : 2u;
    uint face_x = (v.x < 0.0f) ? 1u : 0u;
    uint face   = is_z ? face_z : (is_y ? face_y : face_x);
    float ma    = (is_z ? v.z : (is_y ? v.y : v.x)) * 2.0f;
    float sc_z  = (v.z < 0.0f) ? -v.x : v.x;
    float sc_x  = (v.x < 0.0f) ?  v.z : -v.z;
    float sc    = is_z ? sc_z : (is_y ? v.x : sc_x);
    float tc_y  = (v.y < 0.0f) ? -v.z : v.z;
    float tc    = is_z ? -v.y : (is_y ? tc_y : -v.y);
    float inv_ma = rcp(abs(ma));
    return float3(mad(sc, inv_ma, 0.5f), mad(tc, inv_ma, 0.5f), (float)(face >> slice_shift));
}

// ----------------------------------------------------------------------------
// Threadgroup-wide reduction helpers (single-wave across all variants!)
// ----------------------------------------------------------------------------
static inline bool tg_any(bool cond, uint gidx)
{
    return WaveActiveAnyTrue(cond);
}

static inline bool tg_all_equal_u32(uint val, bool active, uint gidx)
{
    uint4 b = WaveActiveBallot(active);
    uint first_lane = (b.x != 0u) ? firstbitlow(b.x) : (firstbitlow(b.y) + 32u);
    uint ref_v = WaveReadLaneAt(val, first_lane);
    return !WaveActiveAnyTrue(active && (val != ref_v));
}

static inline void tg_aabb_minmax(float3 p_min, float3 p_max, uint gidx, out float3 out_min, out float3 out_max)
{
    out_min = float3(WaveActiveMin(p_min.x), WaveActiveMin(p_min.y), WaveActiveMin(p_min.z));
    out_max = float3(WaveActiveMax(p_max.x), WaveActiveMax(p_max.y), WaveActiveMax(p_max.z));
}

// Compute geometric normal on-demand (only called when contact_extra_nrm is true!)
static inline float3 compute_geo_normal(
    uint px,
    uint py,
    float4 vp_dims,
    float2 inv_vp,
    float4 v_c0,
    float4 v_c1,
    float3 v_c2,
    float3 world_pos,
    Texture2D<float4> tex_depth)
{
    float2 pix_center = float2((float)px + 0.5f, (float)py + 0.5f);
    float2 ndc = float2(pix_center.x * 2.0f * inv_vp.x - 1.0f, 1.0f - pix_center.y * 2.0f * inv_vp.y);

    int max_x = (int)(vp_dims.x - 1.0f);
    int max_y = (int)(vp_dims.y - 1.0f);
    int step_x = ((float)px == (vp_dims.x - 1.0f)) ? -1 : 1;
    int step_y = ((float)py == (vp_dims.y - 1.0f)) ? -1 : 1;
    int nx_p = clamp((int)px + step_x, 0, max_x);
    int ny_p = clamp((int)py + step_y, 0, max_y);
    int cx_p = clamp((int)px, 0, max_x);
    int cy_p = clamp((int)py, 0, max_y);

    float d_dx = abs(tex_depth.Load(int3(nx_p, cy_p, 0)).x);
    float d_dy = abs(tex_depth.Load(int3(cx_p, ny_p, 0)).x);
    float lz_dx = mul_safe(v_c0.x, rcp((v_c0.y + 1.0f) - d_dx));
    float lz_dy = mul_safe(v_c0.x, rcp((v_c0.y + 1.0f) - d_dy));

    float2 ndc_x = float2(ndc.x + (float)(step_x * 2) * vp_dims.z, ndc.y);
    float2 ndc_y = float2(ndc.x, ndc.y - (float)(step_y * 2) * vp_dims.w);
    float3 ray_x = float3(
        v_c0.z * ndc_x.x + v_c0.w * ndc_x.y + v_c1.x,
        v_c1.y * ndc_x.x + v_c1.z * ndc_x.y + v_c1.w,
        v_c2.x * ndc_x.x + v_c2.y * ndc_x.y + v_c2.z);
    float3 ray_y = float3(
        v_c0.z * ndc_y.x + v_c0.w * ndc_y.y + v_c1.x,
        v_c1.y * ndc_y.x + v_c1.z * ndc_y.y + v_c1.w,
        v_c2.x * ndc_y.x + v_c2.y * ndc_y.y + v_c2.z);

    float3 dp_x = ray_x * lz_dx - world_pos;
    float3 dp_y = ray_y * lz_dy - world_pos;
    float  g_flip = (step_x != step_y) ? -1.0f : 1.0f;
    float3 geo_cross = cross(dp_y, dp_x);
    // Match Oracle LL L600-633 exact (z*z + x*x + y*y) dot order in both normalizations.
    float  gc_inv1 = mul_safe(g_flip, rsqrt(mad(geo_cross.y, geo_cross.y, mad(geo_cross.x, geo_cross.x, geo_cross.z * geo_cross.z))));
    float3 gc_n1 = mul_safe3(geo_cross, gc_inv1);
    float  gc_inv2 = rsqrt(mad(gc_n1.y, gc_n1.y, mad(gc_n1.x, gc_n1.x, gc_n1.z * gc_n1.z)));
    return mul_safe3(gc_n1, gc_inv2);
}

// ----------------------------------------------------------------------------
// Local Shadow Map Evaluator (shared by both blend caster and primary caster)
// ----------------------------------------------------------------------------
struct ShadowEvalResult
{
    float s0;
    float s1;
    uint  is_pcss;
};

static const float kPcssRingR[8] = {
    0.03515625f, 0.09765625f, 0.19140625f, 0.31640625f,
    0.47265625f, 0.66015625f, 0.87890625f, 1.12890625f
};
static const float kPcssBlockerW[8] = {
    0.96484375f, 0.90234375f, 0.80859375f, 0.68359375f,
    0.52734375f, 0.33984375f, 0.12109375f, -0.12890625f
};
static const float kPcssRingCdf[9] = {
    0.0009765625f, 0.00123596191f, 0.00953674316f,
    0.0366363525f, 0.100112915f,   0.223403931f,
    0.435806274f,  0.772476196f,   1.27442932f
};

static inline float integrate_radial_pcss(
    float penumbra,
    float max_radius,
    float pcf3_sum,
    uint  blocked_bits)
{
    float norm_p = saturate(mul_safe(penumbra, rcp(max_radius)));
    float p = max(0.03125f, norm_p);
    float p2 = p * p;

    float acc = 0.000325520843f * pcf3_sum;
    [unroll]
    for (uint k = 0u; k < 8u; ++k)
    {
        float seg = saturate(min(kPcssRingCdf[k + 1u], p2) - kPcssRingCdf[k]);
        if (((blocked_bits >> k) & 1u) == 0u)
            acc += seg;
    }
    return mul_safe(acc, rcp(p2));
}

static ShadowEvalResult eval_local_shadow_map(
    int   caster_idx,
    uint  light_byte_off,
    float3 world_pos,
    float3 surf_normal,
    float3 light_dir_norm,
    float3 cam_offset,
    uint  instance_id,
    float slope_param,
    bool  slope_neg,
    bool  normal_bias_flag,
    bool  is_hair_mat,
    bool  is_trans_mat,
    bool  is_mat_flag_bit0,
    bool  is_mat_flag_bit12,
    uint  bn_px,
    uint  bn_py,
    float depth_bias_cb,
    bool  lane_valid,
    uint  gidx,
    ByteAddressBuffer b_casters,
    ByteAddressBuffer b_lights,
    ByteAddressBuffer b_frame,
    ByteAddressBuffer b_inst,
    ByteAddressBuffer b_thick,
    Texture2DArray<float4> tex_bn)
{
    ShadowEvalResult out_r;
    out_r.s0 = 1.0f;
    out_r.s1 = 1.0f;
    out_r.is_pcss = 0u;

    uint c_off = (uint)caster_idx * 136u;
    uint word0 = b_casters.Load(c_off);
    bool fast_2tap = (((word0 >> 5) & 1u) != 0u);
    bool half_slice = (((word0 >> 6) & 1u) != 0u);
    uint slice_shift = half_slice ? 1u : 0u;

    float ndotl = mad(surf_normal.z, light_dir_norm.z, mad(surf_normal.x, light_dir_norm.x, mul_safe(surf_normal.y, light_dir_norm.y)));
    float ndotl_sat = saturate(ndotl);
    bool  back_facing = (ndotl <= 0.0f);

    float inst_bias = 0.0f;
    if (lane_valid && instance_id != 65535u)
    {
        uint inst_w = b_inst.Load(instance_id * 48u + 12u);
        uint thick_w = b_thick.Load((inst_w >> 16) * 32u + 24u);
        inst_bias = (float)(thick_w >> 24) * 0.00392156886f;
    }

    float extra_bias = inst_bias + (normal_bias_flag ? 0.155000001f : 0.0f);
    float3 biased_pos = world_pos + surf_normal * extra_bias;

    uint frame_idx = b_frame.Load(1520u);
    uint bn_zrt = (frame_idx == 0xFFFFFFFFu) ? 1u : 0u;
#if SHADOW_CHECKERBOARD == 1
    uint bn_x = ((bn_px ^ bn_zrt) >> 1) & 63u;
#else
    uint bn_x = (bn_px ^ bn_zrt) & 63u;
#endif
    uint bn_y = (bn_py ^ bn_zrt) & 63u;
    float bn0 = tex_bn.Load(int4((int)bn_x, (int)bn_y, 0, 0)).x;
    float bn1 = tex_bn.Load(int4((int)bn_x, (int)bn_y, 1, 0)).x;
    float sin_a, cos_a;
    compute_blue_noise_rot(bn0, frame_idx, sin_a, cos_a);
    float bn1_rot = frac(bn1 + 0.618034005f * (float)(frame_idx & 63u));

    uint2 l_w20 = b_lights.Load2(light_byte_off + 20u);
    uint light_shape = l_w20.y >> 30;
    float3 l_axis = unpack_f16x3_norm(l_w20.x, l_w20.y);

    float fast_radius = b_casters.Load<float>(c_off + 96u);
    float pcf_radius = asfloat(b_casters.Load(c_off + 112u) & 0x7FFFFFFFu);

    float depth_offset = 0.0f;
    if (lane_valid && slope_neg && (ndotl_sat > 0.0f))
    {
        float slope_scale = b_frame.Load<float>(308u);
        float3 v_dir = normalize_safe(biased_pos);
        float ndotv = -dot(surf_normal, v_dir);
        float clamped = clamp(ndotv * slope_param, -0.5f * slope_scale, 0.5f * slope_scale);
        depth_offset = abs(clamped) * rcp(max(0.03125f, ndotl_sat));
    }

    float abs_ndotl = is_hair_mat ? 1.0f : abs(ndotl);
    float slope_factor = saturate(abs_ndotl) - 1.0f;
    if (!is_hair_mat)
    {
        if (back_facing && is_trans_mat && !is_mat_flag_bit12 && !is_mat_flag_bit0)
            depth_offset += 0.075000003f;
    }
    else
    {
        depth_offset = 0.0f;
    }

    uint caster_type = (caster_idx >= 0) ? (word0 & 3u) : 0u;
    float3 c_pos = asfloat(b_casters.Load3(c_off + 52u));
    uint   c_zrt = (frame_idx == 0xFFFFFFFFu) ? 1u : 0u;
    float3 rel_p = asfloat(asuint(biased_pos + c_pos) ^ c_zrt) + cam_offset;

    float4 m0 = asfloat(b_casters.Load4(c_off + 16u));
    float2 m1 = asfloat(b_casters.Load2(c_off + 32u));
    float3 m_z = asfloat(b_casters.Load3(c_off + 40u));
    float  proj_a = b_casters.Load<float>(c_off + 92u);
    float  proj_b = b_casters.Load<float>(c_off + 100u);
    uint   tex_slot = b_casters.Load(c_off + 4u);

    if (caster_type == 3u)
    {
        // ===================== SPOT LIGHT SHADOW MAP (Texture2D) =====================
        float3 ls;
        ls.x = dot3_yxz(rel_p, m0.xyz);
        ls.y = dot3_yxz(rel_p, float3(m0.w, m1.x, m1.y));
        ls.z = dot3_yxz(rel_p, m_z);
        float dist = sqrt(dot3_yxz(rel_p, rel_p));
        float inv_z = rcp(ls.z);
        float2 uv = float2(
            mul_safe(ls.x, inv_z) * -0.5f + 0.5f,
            mul_safe(ls.y, inv_z) *  0.5f + 0.5f);
        float ref_z = proj_a * (dist - depth_offset) - proj_b;

        float tex_w = (float)(((word0 >> 8) & 255u) << 7);
        float tex_h = (float)(((word0 >> 16) & 255u) << 7);
        float aspect = mul_safe(tex_w, rcp(tex_h));

        Texture2D<float4> spot_tex = ResourceDescriptorHeap[rage_bindless_view_slot(tex_slot, RAGE_NULL_SRV_TEX2D)];

        if (fast_2tap)
        {
            float2 o0 = float2(fast_radius * sin_a, fast_radius * cos_a * aspect);
            float t0 = spot_tex.SampleCmpLevelZero(g_samp_cmp_clamp, uv + o0, ref_z);
#if SHADOW_CHECKERBOARD == 1
            float2 o1 = float2(-fast_radius * cos_a, -fast_radius * sin_a * aspect);
            float t1 = spot_tex.SampleCmpLevelZero(g_samp_cmp_clamp, uv + o1, ref_z);
            out_r.s0 = t0;
            out_r.s1 = t1;
#else
            out_r.s0 = t0;
            out_r.s1 = t0;
#endif
            return out_r;
        }

        // 3-tap (HairOnly) or 6-tap (NoHair) rotated PCF
        float ry = mul_safe(pcf_radius, aspect);
        float2 d0 = float2(pcf_radius * sin_a,          ry * cos_a);
        float2 d1 = float2(-0.5f * pcf_radius * cos_a,  0.5f * ry * sin_a);
        float2 d2 = float2(0.25f * pcf_radius * cos_a, -0.25f * ry * sin_a);

        float z0 = ref_z + length(d0) * slope_factor;
        float z1 = ref_z + length(d1) * slope_factor;
        float z2 = ref_z + length(d2) * slope_factor;

        float a0 = spot_tex.SampleCmpLevelZero(g_samp_cmp_clamp, uv + d0, z0);
        float a1 = spot_tex.SampleCmpLevelZero(g_samp_cmp_clamp, uv + d1, z1);
        float a2 = spot_tex.SampleCmpLevelZero(g_samp_cmp_clamp, uv + d2, z2);
        float sum0 = a0 + a1 + a2;
        out_r.s0 = sum0 * 0.333333343f;

#if SHADOW_CHECKERBOARD == 1
        float b0 = spot_tex.SampleCmpLevelZero(g_samp_cmp_clamp, uv - d0, z0);
        float b1 = spot_tex.SampleCmpLevelZero(g_samp_cmp_clamp, uv - d1, z1);
        float b2 = spot_tex.SampleCmpLevelZero(g_samp_cmp_clamp, uv - d2, z2);
        out_r.s1 = (b0 + b1 + b2) * 0.333333343f;
#else
        out_r.s1 = out_r.s0;
#endif

        float search_r = b_casters.Load<float>(c_off + 76u);
        bool lane_pcss = lane_valid && !back_facing && (search_r > 0.0f) && (search_r >= pcf_radius);
        if (!tg_any(lane_pcss, gidx))
            return out_r;

        // Oracle L4833->L5203 / L8215->L8591: every lane entering the PCSS branch
        // emits a single scalar shadow (pcss_val if active, else s0) into BOTH s0 and s1.
        if (lane_pcss)
            out_r.s1 = out_r.s0;

        float penumbra = 0.0f;
        uint blocked_bits = 0u;
        float inv_tw = rcp(tex_w);

        if (lane_pcss)
        {
            // 8-tap Spot PCSS blocker search
            float inv_th = rcp(tex_h);
            float sx = mul_safe(search_r, mul_safe(tex_w * cos_a, inv_tw));
            float sy = mul_safe(search_r * tex_w * sin_a, inv_th);
            float tx = mul_safe(search_r, mul_safe(tex_w * sin_a, inv_tw));
            float ty = mul_safe(search_r * tex_w * cos_a, inv_th);

            float cm_s = cos_a - sin_a;
            float cp_s = cos_a + sin_a;
            float sm_c = sin_a - cos_a;
            float d4x = mul_safe(search_r, mul_safe(tex_w * cm_s, inv_tw));
            float d5x = mul_safe(search_r, mul_safe(tex_w * sm_c, inv_tw));
            float d6y = mul_safe(search_r * tex_w * cm_s, inv_th);
            float d7y = mul_safe(search_r * tex_w * sm_c, inv_th);

            float2 uvs[8];
            uvs[0] = uv + float2( 0.03515625f * sx,  0.03515625f * sy);
            uvs[1] = uv + float2(-0.09765625f * sx, -0.09765625f * sy);
            uvs[2] = uv + float2(-0.19140625f * tx,  0.19140625f * ty);
            uvs[3] = uv + float2( 0.31640625f * tx, -0.31640625f * ty);
            uvs[4] = uv + float2( 0.334167987f * d4x,  mul_safe(search_r * (0.334167987f * cp_s * tex_w), inv_th));
            uvs[5] = uv + float2( 0.466730475f * d5x, -mul_safe(search_r * (0.466730475f * cp_s * tex_w), inv_th));
            uvs[6] = uv + float2(-search_r * mul_safe(0.621386707f * cp_s * tex_w, inv_tw), 0.621386707f * d6y);
            uvs[7] = uv + float2( search_r * mul_safe(0.798136711f * cp_s * tex_w, inv_tw), 0.798136711f * d7y);

            float slope_bias = min(0.0199999996f, abs(depth_bias_cb) * abs_ndotl + proj_b) * bn1_rot + search_r * proj_b;

            float blk_w_sum = 0.0f;
            float blk_z_sum = 0.0f;
            [unroll]
            for (uint k = 0u; k < 8u; ++k)
            {
                float z_tap = spot_tex.SampleLevel(g_samp_point_clamp, uvs[k], 0.0f).x;
                float z_cmp = ref_z - kPcssRingR[k] * slope_bias;
                bool blk = (z_cmp > z_tap);
                if (blk)
                {
                    blk_w_sum += kPcssBlockerW[k];
                    blk_z_sum += kPcssBlockerW[k] * z_tap;
                    blocked_bits |= (1u << k);
                }
            }

            float inv_w = rcp(max(9.99999975e-06f, blk_w_sum));
            float avg_z = blk_z_sum * inv_w;
            float pen_num = (blk_w_sum != 0.0f) ? (search_r * (ref_z - avg_z)) : 0.0f;
            penumbra = pen_num * rcp(max(9.99999975e-05f, avg_z));
        }

        bool all_blocked_tg = !tg_any(lane_pcss && (blocked_bits != 255u), gidx);
        if (lane_pcss && !all_blocked_tg && (penumbra > 2.0f * inv_tw))
        {
            float pcss_val = integrate_radial_pcss(penumbra, search_r, sum0, blocked_bits);
            out_r.s0 = pcss_val;
            out_r.s1 = pcss_val;
            out_r.is_pcss = 1u;
        }
        return out_r;
    }

    // ===================== OMNI / CUBE SHADOW MAP (Texture2DArray) =====================
    float3 ls;
    ls.x = dot3_yxz(rel_p, m0.xyz);
    ls.y = dot3_yxz(rel_p, float3(m0.w, m1.x, m1.y));
    ls.z = dot3_yxz(rel_p, m_z);
    // Oracle L6464-6470 computes cube dist2 in x->y->z order.
    float dist2 = mad(ls.z, ls.z, mad(ls.y, ls.y, ls.x * ls.x));
    float dist = sqrt(dist2);
    float inv_dist = rsqrt(dist2);
    float3 dir = mul_safe3(-ls, inv_dist);
    float ref_z = proj_a * (dist - depth_offset) - proj_b;

    Texture2DArray<float4> cube_tex = ResourceDescriptorHeap[rage_bindless_view_slot(tex_slot, RAGE_NULL_SRV_TEX2D_ARR)];

    if (fast_2tap)
    {
        float3 up_v = build_ortho_up(dir);
        float3 t1 = normalize_safe(cross(dir, up_v));
        float3 t2 = cross(dir, t1);
        float r2 = 1.60000002f * abs(fast_radius);
        float rx = r2 * cos_a;
        float ry = r2 * sin_a;
        float3 off = t1 * rx + t2 * ry;
        float z_cmp = ref_z + 0.5f * sqrt(rx * rx + ry * ry) * slope_factor;

        float3 c0 = cube_dir_to_uv_slice(dir + off, slice_shift);
        float s0 = cube_tex.SampleCmpLevelZero(g_samp_cmp_clamp, c0, z_cmp);
#if SHADOW_CHECKERBOARD == 1
        float3 c1 = cube_dir_to_uv_slice(dir - off, slice_shift);
        float s1 = cube_tex.SampleCmpLevelZero(g_samp_cmp_clamp, c1, z_cmp);
        out_r.s0 = s0;
        out_r.s1 = s1;
#else
        out_r.s0 = s0;
        out_r.s1 = s0;
#endif
        return out_r;
    }

    // Tangent basis for cube PCF & PCSS
    float3 t1;
    if ((light_shape & 2u) != 0u || light_shape == 1u)
    {
        float3 raw_t = asfloat(b_casters.Load3(c_off + 64u));
        t1 = normalize_safe(raw_t - dir * dot3_yxz(raw_t, dir));
    }
    else
    {
        t1 = build_ortho_up(dir);
    }
    float sum0 = 0.0f;
    {
        float3 c_raw_pcf = cross(dir, t1);
        float  c_inv_pcf = rsqrt(dot3_yxz(c_raw_pcf, c_raw_pcf));

        float  r_diam = pcf_radius * 2.0f;
        float  rsin = r_diam * sin_a;
        float  rcos = r_diam * cos_a;
        float3 pcf_a = asfloat(asuint(t1 * rsin) ^ c_zrt);
        float3 c2c   = asfloat(asuint(c_raw_pcf * rcos) ^ c_zrt);
        float3 pcf_b = mul_safe3(c2c, c_inv_pcf);

        float3 d0 = mad(c2c, c_inv_pcf, pcf_a);
        float  z0 = ref_z + sqrt(dot3_yxz(d0, d0)) * slope_factor;
        float  a0 = cube_tex.SampleCmpLevelZero(g_samp_cmp_clamp, cube_dir_to_uv_slice(dir + d0, slice_shift), z0);

        float3 ab_diff = mad(rsin, t1, -pcf_b);
        float3 d1 = ab_diff * 0.5f;
        float  z1 = ref_z + sqrt(dot3_yxz(d1, d1)) * slope_factor;
        float  a1 = cube_tex.SampleCmpLevelZero(g_samp_cmp_clamp, cube_dir_to_uv_slice(mad(0.5f, ab_diff, dir), slice_shift), z1);

        float3 ba_diff = mad(c2c, c_inv_pcf, -pcf_a);
        float3 d2 = ba_diff * 0.25f;
        float  z2 = ref_z + sqrt(dot3_yxz(d2, d2)) * slope_factor;
        float  a2 = cube_tex.SampleCmpLevelZero(g_samp_cmp_clamp, cube_dir_to_uv_slice(mad(0.25f, ba_diff, dir), slice_shift), z2);

#if SHADOW_CHECKERBOARD == 1
        float  b0 = cube_tex.SampleCmpLevelZero(g_samp_cmp_clamp, cube_dir_to_uv_slice(dir - d0, slice_shift), z0);
        float3 dn1 = ba_diff * 0.5f;
        float  zn1 = ref_z + sqrt(dot3_yxz(dn1, dn1)) * slope_factor;
        float  b1 = cube_tex.SampleCmpLevelZero(g_samp_cmp_clamp, cube_dir_to_uv_slice(mad(0.5f, ba_diff, dir), slice_shift), zn1);
        float3 dn2 = ab_diff * 0.25f;
        float  zn2 = ref_z + sqrt(dot3_yxz(dn2, dn2)) * slope_factor;
        float  b2 = cube_tex.SampleCmpLevelZero(g_samp_cmp_clamp, cube_dir_to_uv_slice(mad(0.25f, ab_diff, dir), slice_shift), zn2);
        sum0 = a0 + a1 + a2;
        out_r.s0 = sum0 * 0.333333343f;
        out_r.s1 = (b0 + b1 + b2) * 0.333333343f;
#else
        sum0 = a0 + a1 + a2;
        out_r.s0 = sum0 * 0.333333343f;
        out_r.s1 = out_r.s0;
#endif
    }

    float2 search_r2 = asfloat(b_casters.Load2(c_off + 76u));
    float max_sr = max(search_r2.x, search_r2.y);
    bool lane_pcss = lane_valid && !back_facing && (max_sr > 0.0f) && (pcf_radius <= max_sr);
    if (!tg_any(lane_pcss, gidx))
        return out_r;

    // Oracle L6284->(L6304|L7201|L8579)->L8587->L8591: every lane entering the PCSS branch
    // (including word0 bit-4 early-out and penumbra<=2/tex_w fallback) assigns BOTH s0 and s1
    // from the single scalar result (pcss_val if integrated, else s0).
    if (lane_pcss)
        out_r.s1 = out_r.s0;

    float sr_y = ((light_shape & 2u) == 0u) ? search_r2.x : search_r2.y;
    float sr_max_xy = max(sr_y, search_r2.x);
    float slope_jit = min(0.0199999996f, abs(depth_bias_cb) * abs_ndotl + proj_b) * bn1_rot;

    // Optional wave-uniform early-out tap (word0 bit 4; uniform condition)
    if (((word0 >> 4) & 1u) != 0u)
    {
        float eo_v = 0.0f;
        if (lane_pcss)
        {
            float3 c_raw_eo = cross(dir, t1);
            float  c_inv_eo = rsqrt(dot3_yxz(c_raw_eo, c_raw_eo));
            float3 c_cos_eo = asfloat(asuint(c_raw_eo * cos_a) ^ c_zrt);
            float3 eo_dir = mad(c_cos_eo, c_inv_eo, t1 * sin_a);
            float3 eo_off = mul_safe3(eo_dir, sr_max_xy);
            float3 eo_c = cube_dir_to_uv_slice(mad(eo_dir, sr_max_xy, dir), slice_shift);
            float  eo_z = ref_z - slope_jit * sqrt(sin_a * sin_a + cos_a * cos_a) + sqrt(dot3_yxz(eo_off, eo_off)) * slope_factor;
            eo_v = cube_tex.SampleCmpLevelZero(g_samp_cmp_clamp, eo_c, eo_z);
        }
        if (tg_all_equal_u32(asuint(eo_v), lane_pcss, gidx))
            return out_r;
    }

    float tex_w = (float)(((word0 >> 8) & 255u) << 7);
    float inv_tw = rcp(tex_w);
    float penumbra = 0.0f;
    uint blocked_bits = 0u;

    if (lane_pcss)
    {
        // Optional capsule/tube tangent alignment (light_shape == 2)
        float3 c_raw_pcss = cross(dir, t1);
        float3 pcss_t2 = mul_safe3(c_raw_pcss, rsqrt(dot3_yxz(c_raw_pcss, c_raw_pcss)));
        if (light_shape == 2u)
        {
            float3 lt_ls = float3(
                dot3_yxz(l_axis, m0.xyz),
                dot3_yxz(l_axis, float3(m0.w, m1.x, m1.y)),
                dot3_yxz(l_axis, m_z));
            pcss_t2 = normalize_safe(lt_ls - t1 * dot3_yxz(lt_ls, t1));
        }

        float sc_cos = tex_w * cos_a;
        float sc_sin = tex_w * sin_a;
        float rx_c = mul_safe(search_r2.x * sc_cos, inv_tw);
        float ry_s = mul_safe(sr_y        * sc_sin, inv_tw);
        float rx_s = mul_safe(search_r2.x * sc_sin, inv_tw);
        float ry_c = mul_safe(sr_y        * sc_cos, inv_tw);

        float s_axis = (light_shape == 3u) ? 0.966215074f : 1.0f;
        float s_diag = (light_shape == 3u) ? 0.835924804f : 0.707000017f;
        float slope_bias = proj_b * sr_max_xy + slope_jit;
        float blk_w_sum = 0.0f;
        float blk_z_sum = 0.0f;

        // 4x2-tap loop (opaque bound since max_sr > 0 in lane_pcss => never -0.0f):
        // keeps 2-deep overlapped fetches + branchless cube_dir_to_uv_slice while bounding peak VGPRs <= 96 (16 waves/SIMD).
        uint n_batches = (asuint(max_sr) == 0x80000000u) ? 1u : 4u;
        [loop]
        for (uint batch = 0u; batch < n_batches; ++batch)
        {
            float2 tap_uv[2];
            float  rr[2];
            float  bw_v[2];
            if (batch == 0u)
            {
                tap_uv[0] = float2( kPcssRingR[0] * s_axis * rx_c,  kPcssRingR[0] * s_axis * ry_s);
                tap_uv[1] = float2(-kPcssRingR[1] * s_axis * rx_c, -kPcssRingR[1] * s_axis * ry_s);
                rr[0]   = kPcssRingR[0];    rr[1]   = kPcssRingR[1];
                bw_v[0] = kPcssBlockerW[0]; bw_v[1] = kPcssBlockerW[1];
            }
            else if (batch == 1u)
            {
                tap_uv[0] = float2(-kPcssRingR[2] * s_axis * rx_s,  kPcssRingR[2] * s_axis * ry_c);
                tap_uv[1] = float2( kPcssRingR[3] * s_axis * rx_s, -kPcssRingR[3] * s_axis * ry_c);
                rr[0]   = kPcssRingR[2];    rr[1]   = kPcssRingR[3];
                bw_v[0] = kPcssBlockerW[2]; bw_v[1] = kPcssBlockerW[3];
            }
            else if (batch == 2u)
            {
                float c_m_s   = cos_a - sin_a;
                float c_p_s   = cos_a + sin_a;
                float sr_x_tw = asfloat(asuint(search_r2.x * tex_w) ^ c_zrt);
                float sr_y_tw = asfloat(asuint(sr_y * tex_w) ^ c_zrt);
                float k4_sd   = kPcssRingR[4] * s_diag;
                float k5_nsd  = kPcssRingR[5] * (-s_diag);
                float cms_x   = asfloat(asuint(c_m_s * sr_x_tw) ^ c_zrt);
                float cps_y   = asfloat(asuint(c_p_s * sr_y_tw) ^ c_zrt);
                tap_uv[0] = float2(
                    mul_safe(k4_sd * cms_x, inv_tw),
                    mul_safe(k4_sd * cps_y, inv_tw));
                tap_uv[1] = float2(
                    mul_safe(k5_nsd * cms_x, inv_tw),
                    mul_safe(k5_nsd * cps_y, inv_tw));
                rr[0]   = kPcssRingR[4];    rr[1]   = kPcssRingR[5];
                bw_v[0] = kPcssBlockerW[4]; bw_v[1] = kPcssBlockerW[5];
            }
            else
            {
                tap_uv[0] = float2(
                    kPcssRingR[6] * mad(rx_c, -s_diag, -(s_diag * rx_s)),
                    kPcssRingR[6] * mad(ry_s, -s_diag,  (s_diag * ry_c)));
                tap_uv[1] = float2(
                    kPcssRingR[7] * mad(rx_c,  s_diag, -((-s_diag) * rx_s)),
                    kPcssRingR[7] * mad(ry_s,  s_diag,  ((-s_diag) * ry_c)));
                rr[0]   = kPcssRingR[6];    rr[1]   = kPcssRingR[7];
                bw_v[0] = kPcssBlockerW[6]; bw_v[1] = kPcssBlockerW[7];
            }

            uint b_shift = batch * 2u;
            float3 c_uv0  = cube_dir_to_uv_slice(dir + t1 * tap_uv[0].x + pcss_t2 * tap_uv[0].y, slice_shift);
            float  z_tap0 = cube_tex.SampleLevel(g_samp_point_clamp, c_uv0, 0.0f).x;
            float3 c_uv1  = cube_dir_to_uv_slice(dir + t1 * tap_uv[1].x + pcss_t2 * tap_uv[1].y, slice_shift);
            float  z_tap1 = cube_tex.SampleLevel(g_samp_point_clamp, c_uv1, 0.0f).x;
            if ((ref_z - rr[0] * slope_bias) > z_tap0)
            {
                blk_w_sum += bw_v[0];
                blk_z_sum += bw_v[0] * z_tap0;
                blocked_bits |= (1u << b_shift);
            }
            if ((ref_z - rr[1] * slope_bias) > z_tap1)
            {
                blk_w_sum += bw_v[1];
                blk_z_sum += bw_v[1] * z_tap1;
                blocked_bits |= (1u << (b_shift + 1u));
            }
        }

        float inv_w = rcp(max(9.99999975e-06f, blk_w_sum));
        float avg_z = blk_z_sum * inv_w;
        float pen_num = (blk_w_sum != 0.0f) ? ((ref_z - avg_z) * max_sr) : 0.0f;
        penumbra = pen_num * rcp(max(9.99999975e-05f, avg_z));
    }

    bool all_blocked_tg = !tg_any(lane_pcss && (blocked_bits != 255u), gidx);
    if (lane_pcss && !all_blocked_tg && (penumbra > 2.0f * inv_tw))
    {
        float pcss_val = integrate_radial_pcss(penumbra, sr_max_xy, sum0, blocked_bits);
        out_r.s0 = pcss_val;
        out_r.s1 = pcss_val;
        out_r.is_pcss = 1u;
    }
    return out_r;
}

// ============================================================================
// Main Compute Entry Points
// ============================================================================
#if (SHADOW_CHECKERBOARD == 1) || (RAGE_HOST_WAVE == 64)

#if SHADOW_CHECKERBOARD == 1
[WaveSize(32)]
[numthreads(4, 8, 1)]
void CS_GenerateShadowMasks_Checkerboard_NoHair(
#else
RAGE_CS_WAVESIZE
[numthreads(8, 8, 1)]
void CS_GenerateShadowMasks_HairOnly(
#endif
    uint3 gid  : SV_GroupID,
    uint3 gtid : SV_GroupThreadID,
    uint  gidx : SV_GroupIndex)
{
    const uint t0 = g_rage_table_base_bytes.x;
    const uint t1 = g_rage_table_base_bytes.y;

    // Threadgroup-uniform scalar early exits: load only on lane 0 (exec=1 -> 16x/8x lower TA traffic!)
    Texture2D<uint> tex_tile_mask = ResourceDescriptorHeap[rage_table_view_slot(t1, 5u, RAGE_NULL_SRV_TEX2D)];
    uint tile_mask_raw = 0u;
    if (WaveIsFirstLane())
        tile_mask_raw = tex_tile_mask.Load(int3((int)(gid.x >> 1), (int)(gid.y >> 1), 0));
    uint tile_mask_val = WaveReadLaneFirst(tile_mask_raw);
#if SHADOW_CHECKERBOARD == 1
    if ((tile_mask_val & 64u) != 0u) return;
#else
    if ((tile_mask_val & 64u) == 0u) return;
#endif

    int2 grid_xy = int2((int)gid.x, (int)gid.y);
    Texture3D<uint> tex_light_grid = ResourceDescriptorHeap[rage_table_view_slot(t1, 6u, RAGE_NULL_SRV_TEX3D)];
    uint grid_hdr_raw = 0u;
    if (WaveIsFirstLane())
        grid_hdr_raw = tex_light_grid.Load(int4(grid_xy, 0, 0));
    uint grid_hdr = WaveReadLaneFirst(grid_hdr_raw);
    if (grid_hdr == 0xFFFFFFFFu) return;
    uint min_word = grid_hdr & 0xFFFFu;
    uint max_word = grid_hdr >> 16;
    if (min_word > max_word) return;

    ByteAddressBuffer b_view  = rage_raw_srv(t1, 4u);
    ByteAddressBuffer b_frame = rage_raw_srv(t0, 24u);

    // Linearize (lx, ly) from WaveGetLaneIndex() so RDNA 2x2 quad-swizzled 2D threadgroups
    // match Oracle's exact lane -> (lx, ly) mapping for WaveReadLaneAt neighbor lookups!
#if SHADOW_CHECKERBOARD == 1
    uint lane = WaveGetLaneIndex();
    uint lx = lane & 3u;
    uint ly = (lane >> 2) & 7u;
    uint tx = gid.x * 4u + lx;
    uint ty = gid.y * 8u + ly;
    uint frame_idx0 = b_frame.Load(1520u);
    uint cb_parity = (frame_idx0 + ty) & 1u;
    uint px = (tx << 1) | cb_parity;
    uint py = ty;
#else
    uint lane = WaveGetLaneIndex();
    uint lx = lane & 7u;
    uint ly = (lane >> 3) & 7u;
    uint px = gid.x * 8u + lx;
    uint py = gid.y * 8u + ly;
#endif

    float4 vp_dims = asfloat(b_view.Load4(68u)); // width, height, rcp_w, rcp_h
    if ((float)px >= vp_dims.x || (float)py >= vp_dims.y) return;
    const bool in_bounds = true;

    // ------------------------------------------------------------------------
    // Reconstruct camera-relative world position & GBuffer (geo_normal sunk to rare branch)
    // ------------------------------------------------------------------------
    float2 pix_center = float2((float)px + 0.5f, (float)py + 0.5f);
    float2 inv_vp = asfloat(b_view.Load2(76u));
    float2 ndc = float2(pix_center.x * 2.0f * inv_vp.x - 1.0f, 1.0f - pix_center.y * 2.0f * inv_vp.y);

    RageCBV b_pass = rage_cbv(t0, 178u);
    uint pass_flags = b_pass.Load(136u);
    bool is_4bit_mode = ((pass_flags & 1u) != 0u);
    uint tile_w_px = is_4bit_mode ? 4u : 8u;
    bool clip_plane_mode = ((pass_flags & 8u) != 0u);

    float4 v_c0 = asfloat(b_view.Load4(8u));
    float4 v_c1 = asfloat(b_view.Load4(24u));
    float3 v_c2 = asfloat(b_view.Load3(40u));

    float3 ray_dir;
    ray_dir.x = v_c0.z * ndc.x + v_c0.w * ndc.y + v_c1.x;
    ray_dir.y = v_c1.y * ndc.x + v_c1.z * ndc.y + v_c1.w;
    ray_dir.z = v_c2.x * ndc.x + v_c2.y * ndc.y + v_c2.z;

    Texture2D<float4> tex_depth = ResourceDescriptorHeap[rage_table_view_slot(t0, 124u, RAGE_NULL_SRV_TEX2D)];
    Texture2D<uint2>  tex_sten  = ResourceDescriptorHeap[rage_table_view_slot(t0, 54u,  RAGE_NULL_SRV_TEX2D)];
    Texture2D<float4> tex_mat   = ResourceDescriptorHeap[rage_table_view_slot(t0, 73u,  RAGE_NULL_SRV_TEX2D)];
    Texture2D<float4> tex_nrm   = ResourceDescriptorHeap[rage_table_view_slot(t0, 146u, RAGE_NULL_SRV_TEX2D)];
    Texture2D<float4> tex_sub   = ResourceDescriptorHeap[rage_table_view_slot(t0, 94u,  RAGE_NULL_SRV_TEX2D)];
    Texture2D<float4> tex_ext   = ResourceDescriptorHeap[rage_table_view_slot(t0, 125u, RAGE_NULL_SRV_TEX2D)];

    float  raw_d    = abs(tex_depth.Load(int3((int)px, (int)py, 0)).x);
    uint   sten_y   = tex_sten.Load(int3((int)px, (int)py, 0)).y;
    float  mat_w    = tex_mat.Load(int3((int)px, (int)py, 0)).w;
    float4 nrm_raw  = tex_nrm.Load(int3((int)px, (int)py, 0));
    float4 sub_raw  = tex_sub.Load(int3((int)px, (int)py, 0));
    float4 ext_raw  = tex_ext.Load(int3((int)px, (int)py, 0));

    uint mat_byte = (uint)(mat_w * 255.0f);
    uint mat_id   = mat_byte & 31u;
    bool mat_bit7 = (((mat_byte >> 7) & 1u) != 0u);
    uint mat_flags = map_material_flags(mat_id);

    float3 surf_normal = decode_oct_12x2(nrm_raw.yzw);
    float  slope_scale_frame = b_frame.Load<float>(308u);
    float  slope_s = ext_raw.x * 2.0f - 1.0f;
    uint   slope_zrt = (asuint(slope_scale_frame) == 0xFFFFFFFFu) ? 1u : 0u;
    float  slope_param = slope_scale_frame * asfloat(asuint((ext_raw.x * 5.75904179f - 2.87952089f) * abs(slope_s)) ^ slope_zrt);
    uint   instance_id = ((uint)(ext_raw.w * 255.0f) << 8) | (uint)(ext_raw.z * 255.0f);
    float  inv_rough = 1.0f - ext_raw.y;

    float lin_depth = mul_safe(v_c0.x, rcp((v_c0.y + 1.0f) - raw_d));
    float3 world_pos = float3(
        mul_safe(lin_depth, ray_dir.x),
        mul_safe(lin_depth, ray_dir.y),
        mul_safe(lin_depth, ray_dir.z));

    uint sten_type = sten_y & 7u;
    bool is_sten_4 = (sten_type == 4u);

    // ------------------------------------------------------------------------
    // Material / Hair / Foliage / Clearcoat normal & transmission override
    // ------------------------------------------------------------------------
    float trans_param = sub_raw.w;
    float3 hair_nrm = float3(0.0f, 0.0f, 1.0f);

    if ((mat_flags & 128u) == 0u)
    {
        if ((mat_flags & 9216u) == 0u)
        {
            if ((mat_flags & 5u) == 5u || (mat_flags & 32769u) == 32769u ||
                (mat_flags & 3u) == 3u || (mat_flags & 4097u) == 4097u)
            {
                trans_param = 0.0f;
            }
            else if ((mat_flags & 12u) == 12u || (mat_flags & 10u) == 10u)
            {
                if (sub_raw.w > 0.0f) mat_flags |= 16u;
                trans_param = sub_raw.w;
            }
            else if ((mat_flags & 32832u) == 32832u)
            {
                trans_param = 0.0f;
            }
            else if ((mat_flags & 4096u) != 0u)
            {
                if ((mat_flags & 131072u) != 0u && (mat_flags & 16u) != 0u)
                    trans_param = (float)(((uint)(sub_raw.w * 255.0f) >> 4) & 15u) * 0.0666666701f;
                else
                    trans_param = 0.0f;
            }
            else if ((mat_flags & 16u) != 0u)
            {
                if (mat_id == 27u)
                    trans_param = (float)(((uint)(sub_raw.w * 255.0f) >> 4) & 15u) * 0.0666666701f;
                else
                    trans_param = sub_raw.w;
            }
            else if ((mat_flags & 16896u) == 0u)
            {
                if ((mat_flags & 1u) == 0u && mat_flags != 0u && sub_raw.w > 0.0f)
                {
                    mat_flags |= 16u;
                    trans_param = sub_raw.w;
                }
                else
                {
                    trans_param = 0.0f;
                }
            }
            else
            {
                trans_param = 0.0f;
            }
        }
        else
        {
            // Foliage / Coat / Detail normal perturbation
            Texture2D<float4> tex_hair = ResourceDescriptorHeap[rage_table_view_slot(t0, 158u, RAGE_NULL_SRV_TEX2D)];
            float4 hair_raw = tex_hair.Load(int3((int)px, (int)py, 0));
            uint flat_px = (uint)((float)py * vp_dims.x + (float)px);
            Buffer<uint> buf_mask = ResourceDescriptorHeap[rage_table_view_slot(t0, 13u, RAGE_NULL_SRV_TYPED_UINT)];
            uint bit_val = buf_mask[flat_px >> 5] & (1u << (flat_px & 31u));

            Texture2D<float4> tex_coat = ResourceDescriptorHeap[rage_table_view_slot(t0, 109u, RAGE_NULL_SRV_TEX2D)];
            float4 coat_raw = tex_coat.Load(int3((int)px, (int)py, 0));
            float3 coat_nrm = decode_oct_12x2(coat_raw.xyz);
            float  coat_w   = 1.0f - coat_raw.w;

            uint use_blend = 0u;
            float3 blended_nrm = coat_nrm;
            float blend_alpha = 0.0f;

            if ((mat_flags & 8192u) == 0u)
            {
                if (((mat_flags >> 10) & 1u) != 0u)
                {
                    slope_param = 0.0f;
                    inv_rough = 1.0f - sub_raw.w;
                    use_blend = ((uint)(ext_raw.x * 255.0f) >> 6) & 1u;
                    uint h_x = (uint)(hair_raw.x * 255.0f);
                    uint h_y = (uint)(hair_raw.y * 255.0f);
                    uint frame_id = ((h_y << 8) & 1792u) | h_x;
                    float fol_w = ((h_y & 8u) == 0u) ? hair_raw.z : 0.0f;

                    float3 base_n = surf_normal;
                    float3 f_t = float3(1.0f, 0.0f, 0.0f);
                    float3 f_b = float3(0.0f, 1.0f, 0.0f);
                    float3 f_n = float3(0.0f, 0.0f, 1.0f);

                    if (frame_id != 2047u)
                    {
                        ByteAddressBuffer b_fol = rage_raw_srv(t0, 31u);
                        float3 raw_t = asfloat(b_fol.Load3(frame_id * 32u));
                        f_n = asfloat(b_fol.Load3(frame_id * 32u + 12u));
                        f_t = normalize_safe(raw_t - f_n * dot(raw_t, f_n));
                        f_b = normalize_safe(cross(raw_t, f_n));

                        if (hair_raw.z < 1.0f)
                        {
                            RageCBV b_det = rage_cbv(t0, 174u);
                            float2 det_p = asfloat(b_det.Load2(56u));
                            Texture2D<float4> tex_det = ResourceDescriptorHeap[rage_table_view_slot(t0, 46u, RAGE_NULL_SRV_TEX2D)];
                            float2 dn = tex_det.SampleLevel(g_samp_linear_wrap, sub_raw.yz * det_p.y, 0.0f).xy * 2.0f - 1.0f;
                            float2 d_s = dn * det_p.x;
                            float3 pert = f_b * d_s.y + f_t * d_s.x;
                            base_n = normalize_safe(base_n + pert * (1.0f - hair_raw.z));
                        }
                    }

                    blended_nrm = normalize_safe(lerp(base_n, coat_nrm, coat_w));
                    blend_alpha = coat_w;
                    mat_flags |= 1u;

                    if (frame_id != 2047u && fol_w > 0.0196078438f)
                    {
                        RageCBV b_det = rage_cbv(t0, 174u);
                        float3 fol_p = asfloat(b_det.Load3(80u));
                        float2 uv_m = sub_raw.yz * 2.0f - 1.0f;
                        float r_m = saturate(fol_p.x * length(uv_m));
                        float fall = exp2(mul_safe(fol_p.z, log2(r_m)));
                        float3 rad_dir = normalize_safe(f_t * uv_m.x + f_b * uv_m.y);
                        float3 tilt = normalize_safe(f_n + (-rad_dir - f_n) * (fol_p.y * (1.0f - fall)));
                        surf_normal = normalize_safe(lerp(surf_normal, tilt, fol_w));
                        mat_flags |= 2053u;
                    }
                    trans_param = 0.0f;
                }
            }
            else
            {
                slope_param = 0.0f;
                inv_rough = 1.0f - sub_raw.w;
                trans_param = hair_raw.w;
                mat_flags |= 16u;
                bool bit_or_h = (bit_val != 0u) || ((((uint)(hair_raw.x * 255.0f)) & 128u) != 0u);
                use_blend = bit_or_h ? (((uint)(ext_raw.x * 255.0f) >> 6) & 1u) : 0u;
                if (bit_val != 0u)
                {
                    blended_nrm = normalize_safe(lerp(surf_normal, coat_nrm, coat_w));
                    blend_alpha = coat_w;
                }
                else
                {
                    blend_alpha = 0.0f;
                }
            }

            if (((mat_flags & 1024u) | bit_val) != 0u)
            {
                if ((mat_flags & 1024u) != 0u) inv_rough = 1.0f - sub_raw.w;
                if (use_blend != 0u)
                    surf_normal = normalize_safe(lerp(surf_normal, blended_nrm, blend_alpha));
            }
        }
    }
    else
    {
        Texture2D<float4> tex_hair = ResourceDescriptorHeap[rage_table_view_slot(t0, 158u, RAGE_NULL_SRV_TEX2D)];
        float4 hair_raw = tex_hair.Load(int3((int)px, (int)py, 0));
        hair_nrm = decode_oct_unorm2(hair_raw.zw);
    }

    // Final normal selection (hair vs surface)
    bool use_surf_n = ((mat_flags & 128u) == 0u) || (sten_type == 5u);
    float3 eval_normal = use_surf_n ? surf_normal : hair_nrm;

    uint mat_flags_eff = mat_flags;
    if (((mat_flags >> 10) & 1u) != 0u && inv_rough < 1.0f)
        mat_flags_eff = mat_flags & 522239u;

    float trans_eff = ((mat_flags & 160u) == 0u) ? ((((mat_flags >> 4) & 1u) != 0u) ? saturate(inv_rough * trans_param) : 0.0f) : trans_param;

    bool is_hair_mat       = (((mat_flags_eff >> 7) & 1u) != 0u);
    bool is_trans_mat      = (((mat_flags_eff >> 4) & 1u) != 0u);
    bool is_foliage_mat    = (((mat_flags_eff >> 10) & 1u) != 0u);
    bool bypass_backface   = ((((mat_flags_eff >> 4) | (mat_flags_eff >> 7) | (mat_flags_eff >> 10)) & 1u) != 0u) || (mat_flags_eff == 512u);
    bool is_mat_flag_bit0  = ((sten_y & 3u) == 1u);
    bool is_mat_flag_bit12 = ((sten_y & 6u) == 2u);
    bool slope_neg         = (slope_param < -0.00100000005f);

    // ------------------------------------------------------------------------
    // Checkerboard neighbor depth (quad recon sunk into 8-bit branch below!)
    // ------------------------------------------------------------------------
#if SHADOW_CHECKERBOARD == 1
    Texture2D<float4> tex_depth_other = ResourceDescriptorHeap[rage_table_view_slot(t0, 110u, RAGE_NULL_SRV_TEX2D)];
    int px_other = (int)(px + 1u) - (int)(cb_parity << 1);
    float raw_d_other = tex_depth_other.Load(int3(px_other, (int)py, 0)).x;
    float lin_d_other = mul_safe(v_c0.x, rcp((v_c0.y + 1.0f) - raw_d_other));
#endif

    // Preload pass constants & shared handles
    uint3 pass_cfg = b_pass.Load3(80u); // tiles_per_row, max_tiles, pcss_min_count
    uint  num_occluders = min(b_pass.Load(96u), 256u);
    float2 clip_range = asfloat(b_pass.Load2(120u));
    uint2 contact_slots = b_pass.Load2(536u);
    float quant_scale = is_4bit_mode ? 15.0f : 255.0f;

    ByteAddressBuffer b_casters  = rage_raw_srv(t0, 0u);
    ByteAddressBuffer b_thick    = rage_raw_srv(t0, 7u);
    ByteAddressBuffer b_cam_off  = rage_raw_srv(t0, 22u);
    ByteAddressBuffer b_lights   = rage_raw_srv(t0, 27u);
    ByteAddressBuffer b_inst     = rage_raw_srv(t0, 42u);
    Texture2DArray<float4> tex_bn = ResourceDescriptorHeap[rage_table_view_slot(t0, 137u, RAGE_NULL_SRV_TEX2D_ARR)];

    ByteAddressBuffer b_occ      = rage_raw_srv(t1, 1u);
    ByteAddressBuffer b_tile_off = rage_raw_srv(t1, 3u);
    RageCBV b_bias_cb  = rage_cbv(t1, 16u);
    RageCBV b_cam_vp   = rage_cbv(t1, 17u);

    RWBuffer<uint>      u_counters = ResourceDescriptorHeap[rage_table_view_slot(t1, 7u,  RAGE_NULL_UAV_TYPED_UINT)];
    RWByteAddressBuffer u_list1    = rage_raw_uav(t1, 8u);
    RWByteAddressBuffer u_list2    = rage_raw_uav(t1, 9u);
    RWTexture2D<uint>   u_atlas0   = ResourceDescriptorHeap[rage_table_view_slot(t1, 12u, RAGE_NULL_UAV_TEX2D)];
    RWTexture2D<uint>   u_atlas1   = ResourceDescriptorHeap[rage_table_view_slot(t1, 13u, RAGE_NULL_UAV_TEX2D)];
    RWTexture2D<uint>   u_tile_ind = ResourceDescriptorHeap[rage_table_view_slot(t1, 14u, RAGE_NULL_UAV_TEX2D)];

    float3 cam_offset = asfloat(b_cam_off.Load3(220u));
    float  depth_bias_cb = b_bias_cb.Load<float>(420u);

    bool contact_nrm_bias_cond = ((sten_y & 3u) == 0u) || (sten_type == 2u);
    float contact_nrm_scale = lin_depth * (contact_nrm_bias_cond ? 1.0f : 0.25f);
    bool contact_extra_nrm = is_mat_flag_bit0 || ((sten_type != 5u) && ((mat_flags_eff & 3104u) == 0u) && (trans_eff > 0.0f));
    float foliage_cs_scale = is_foliage_mat ? 20.0f : 1.0f;
    float dist_fade_10_30 = saturate((lin_depth - 10.0f) * 0.0500000007f);
    bool  far_75 = (lin_depth > 75.0f);
    bool  normal_bias_flag = is_sten_4 && (mat_bit7 || far_75);

    uint gid_packed16 = (gid.y << 16) | gid.x;
    uint gid_packed11 = (gid.y << 11) | gid.x;

    // ------------------------------------------------------------------------
    // Loop over all active shadow-casting lights in the 8x8 tile's light list
    // ------------------------------------------------------------------------
    for (uint word_i = min_word; word_i <= max_word; ++word_i)
    {
        uint light_mask_raw = 0u;
        if (WaveIsFirstLane())
            light_mask_raw = tex_light_grid.Load(int4(grid_xy, (int)(word_i + 1u), 0));
        uint light_mask = WaveReadLaneFirst(light_mask_raw);
        uint word_base = word_i << 5;

        while (light_mask != 0u)
        {
            uint bit = firstbitlow(light_mask);
            light_mask ^= (1u << bit);

            uint light_idx = word_base + bit;
            uint l_off = light_idx << 9;

            uint w84 = b_lights.Load(l_off + 84u);
            uint shadow_slot = w84 & 511u;
            if (shadow_slot == 511u) continue;

            // Load light core properties
            float4 l_pos_rad  = asfloat(b_lights.Load4(l_off));
            uint4  l_w16      = b_lights.Load4(l_off + 16u);
            uint   l_w44      = b_lights.Load(l_off + 44u);
            float2 l_w56      = asfloat(b_lights.Load2(l_off + 56u));
            uint   l_w60      = asuint(l_w56.y);

            float3 to_light = l_pos_rad.xyz - world_pos;
            float  dist2 = dot3_yxz(to_light, to_light);
            float  dist  = sqrt(dist2);
            float3 light_dir = mul_safe3(to_light, rsqrt(dist2));

            float3 l_dir_axis = unpack_f16x3_norm(l_w16.y, l_w16.z);
            float  l_radius   = f16tof32(l_w44 & 0xFFFFu);
            float  l_length   = f16tof32(l_w44 >> 16);
            float  falloff_k  = f16tof32(l_w60 & 0xFFFFu);
            uint   clip_cnt   = l_w60 >> 24;

            float axial_proj = -dot3_yxz(to_light, l_dir_axis);

            // Clip planes attenuation
            float plane_atten = 1.0f;
            if (clip_cnt > 0u)
            {
                for (uint pi = 0u; pi < clip_cnt; ++pi)
                {
                    float4 pl = asfloat(b_lights.Load4(l_off + 144u + (pi << 5) + 16u));
                    float d = saturate(dot(-to_light, pl.xyz) + pl.w);
                    plane_atten *= (d * d);
                }
            }

            uint l_w24 = b_lights.Load(l_off + 24u);
            uint light_type = l_w24 >> 30;
            if (((l_w24 >> 27) & 1u) != 0u)
                plane_atten = 1.0f - plane_atten;

            uint2 l_w136 = b_lights.Load2(l_off + 136u);
            float clip_smooth = 1.0f;
            if ((clip_cnt > 0u) && (plane_atten < 1.0f) && (((l_w136.y >> 2) & 1u) != 0u))
            {
                float inv_cr = rcp(clip_range.y - clip_range.x);
                for (uint pi = 0u; pi < clip_cnt; ++pi)
                {
                    float4 pl = asfloat(b_lights.Load4(l_off + 144u + (pi << 5)));
                    float l_side = pl.w - dot(l_pos_rad.xyz, pl.xyz);
                    if (clip_plane_mode && (l_side >= 0.0f)) continue;
                    float3 pn = normalize_safe(pl.xyz);
                    float t = saturate(mul_safe(-dot(pn, eval_normal) - clip_range.x, inv_cr));
                    clip_smooth *= (t * t) * (3.0f - 2.0f * t);
                }
            }

            float occ_rad = f16tof32(l_w136.x >> 16);
            bool  in_occ_range = (dist2 < occ_rad * occ_rad);

            // Light type attenuation (0=point, 1=spot, 2=capsule, 3=area/sphere)
            float atten = 0.0f;
            float backface_tol = l_radius;
            if (light_type == 1u)
            {
                float3 perp = (-to_light) - l_dir_axis * axial_proj;
                float  perp_len = length(perp);
                float  cos_cone = saturate(-dot(l_dir_axis, light_dir));

                uint w68 = b_lights.Load(l_off + 68u);
                uint w92 = b_lights.Load(l_off + 92u);
                float r_inv2 = f16tof32(asuint(l_pos_rad.w) & 0xFFFFu);
                float d_norm = r_inv2 * dist2;
                float d_att = saturate(1.0f - d_norm * d_norm);
                d_att *= d_att;

                float c_scale = f16tof32(l_w16.w & 0xFFFFu);
                float c_bias  = f16tof32(l_w16.w >> 16);
                float cone_t = saturate(cos_cone * c_scale + c_bias);
                float cone_s = cone_t * (cone_t * cone_t * (3.0f - 2.0f * cone_t) + cone_t - cone_t * cone_t);

                float near_c = f16tof32(w92 >> 16);
                float near_s = f16tof32(w92 & 0xFFFFu);
                float ax_t = saturate(max(0.0f, axial_proj - near_c) * near_s);
                float ax_s = ax_t * ax_t * (3.0f - 2.0f * ax_t);

                float w68_lo = f16tof32(w68 & 0xFFFFu);
                float w68_hi = f16tof32(w68 >> 16);
                float edge_r = saturate((ax_s * (w68_lo - w68_hi) + w68_hi) * perp_len);
                float edge_att = 1.0f - edge_r * edge_r * (3.0f - 2.0f * edge_r);

                float dist_fade = saturate(dist2 * falloff_k + l_w56.x);
                atten = d_att * plane_atten * dist_fade * cone_s * edge_att;
            }
            else if (light_type == 0u)
            {
                float r_inv2 = f16tof32(asuint(l_pos_rad.w) & 0xFFFFu);
                float d_norm = r_inv2 * dist2;
                float d_att = saturate(1.0f - d_norm * d_norm);
                atten = (d_att * d_att) * plane_atten * saturate(dist2 * falloff_k + l_w56.x);
            }
            else if (light_type == 2u)
            {
                backface_tol = l_radius + 0.5f * l_length;
                float3 seg = l_dir_axis * l_length;
                float3 seg_start = l_pos_rad.xyz - 0.5f * seg;
                float  seg_t = saturate(mul_safe(dot(world_pos - seg_start, seg), rcp(dot(seg, seg))));
                float3 closest = seg_start + seg * seg_t - world_pos;
                float  cd2 = dot(closest, closest);
                float  r_inv2 = f16tof32(asuint(l_pos_rad.w) & 0xFFFFu);
                float  d_norm = cd2 * r_inv2;
                float  d_att = saturate(1.0f - d_norm * d_norm);
                atten = (d_att * d_att) * plane_atten * saturate(cd2 * falloff_k + l_w56.x);
            }
            else
            {
                backface_tol = sqrt(l_radius * l_radius + l_length * l_length);
                float r_inv2 = f16tof32(asuint(l_pos_rad.w) & 0xFFFFu);
                float d_norm = r_inv2 * dist2;
                float d_att = saturate(1.0f - d_norm * d_norm);
                atten = (d_att * d_att) * plane_atten * saturate(dist2 * falloff_k + l_w56.x);
            }

            float ndotl_tol = dot3_yxz(eval_normal, to_light);
            bool  vis_atten = (atten * clip_smooth > 0.0f);
            bool  vis_front = (ndotl_tol > -backface_tol);
            bool  lane_lit  = in_bounds && vis_atten && (bypass_backface || vis_front);

            float shadow_fade = 0.0f;
            float sh0 = 0.0f;
            float sh1 = 0.0f;
            uint  pcss_flag = 0u;

            uint caster_id = (l_w16.x >> 9) & 511u;
            bool no_caster = (caster_id == 511u);

            if (lane_lit && (light_type == 1u) && !no_caster)
            {
                float2 fd = asfloat(b_casters.Load2(caster_id * 136u + 128u));
                shadow_fade = saturate(dist * fd.x + fd.y);
            }

            bool lane_need_shadow = lane_lit && (shadow_fade < 1.0f);
            if (lane_lit)
            {
                sh0 = 1.0f;
                sh1 = 1.0f;
            }

            // Hoist uniform control flow across the threadgroup so Wave32 barriers stay 100% uniform
            if (tg_any(lane_need_shadow, gidx))
            {
                // ---------------- Shadow Map Evaluation (with optional caster blend) ----------------
                if (!no_caster)
                {
                    uint3 bl0 = b_pass.Load3(144u);
                    bool has_blend = false;
                    int  blend_caster = 0;
                    float blend_param = 0.0f;
                    if (bl0.x == caster_id)
                    {
                        has_blend = true;
                        blend_caster = (int)bl0.y;
                        blend_param = asfloat(bl0.z);
                    }
                    else
                    {
                        uint3 bl1 = b_pass.Load3(160u);
                        if (bl1.x == caster_id)
                        {
                            has_blend = true;
                            blend_caster = (int)bl1.y;
                            blend_param = asfloat(bl1.z);
                        }
                    }

                    int   primary_caster = (int)caster_id;
                    float blend_s0 = 0.0f;
                    float blend_s1 = 1.0f;
                    float blend_w  = 0.0f;

                    if (has_blend)
                    {
                        uint bc_off = (uint)blend_caster * 136u;
                        float3 bc_mz  = asfloat(b_casters.Load3(bc_off + 40u));
                        float3 bc_pos = asfloat(b_casters.Load3(bc_off + 52u));
                        float3 rel_b  = world_pos + bc_pos + cam_offset;
                        float  bz     = dot(rel_b, bc_mz);

                        float edge_fade = 1.0f;
                        if (lane_need_shadow && (bz < 0.0f))
                        {
                            float4 bm0 = asfloat(b_casters.Load4(bc_off + 16u));
                            float2 bm1 = asfloat(b_casters.Load2(bc_off + 32u));
                            float3 bf  = asfloat(b_casters.Load3(bc_off + 116u));
                            float  inv_nz = abs(rcp(-bz));
                            float  bx = mul_safe(abs(dot(rel_b, bm0.xyz)), inv_nz);
                            float  by = mul_safe(abs(dot(rel_b, float3(bm0.w, bm1.x, bm1.y))), inv_nz);
                            float  f_t = saturate(bf.y * lin_depth + bf.z);
                            float  df = bf.x - 0.925000012f;
                            float  denom = 0.0749999881f - f_t * df;
                            float  numer = max(bx, by) + (-0.925000012f - f_t * df);
                            edge_fade = saturate(mul_safe(numer, rcp(denom)));
                        }

                        float rem = 1.0f + (edge_fade - 1.0f) * blend_param;
                        if (tg_any(lane_need_shadow && (rem < 1.0f), gidx))
                        {
                            if (tg_any(lane_need_shadow && (rem >= 0.00999999978f), gidx))
                            {
                                ShadowEvalResult br = eval_local_shadow_map(
                                    blend_caster, l_off, world_pos, eval_normal, light_dir,
                                    cam_offset, instance_id, slope_param, slope_neg, normal_bias_flag,
                                    is_hair_mat, is_trans_mat, is_mat_flag_bit0, is_mat_flag_bit12,
                                    px, py, depth_bias_cb, lane_need_shadow, lane,
                                    b_casters, b_lights, b_frame, b_inst, b_thick, tex_bn);
                                blend_s0 = br.s0;
                                blend_s1 = br.s1;
                                blend_w  = (1.0f - edge_fade) * blend_param;
                            }
                            else
                            {
                                primary_caster = blend_caster;
                            }
                        }
                    }

                    ShadowEvalResult pr = eval_local_shadow_map(
                        primary_caster, l_off, world_pos, eval_normal, light_dir,
                        cam_offset, instance_id, slope_param, slope_neg, normal_bias_flag,
                        is_hair_mat, is_trans_mat, is_mat_flag_bit0, is_mat_flag_bit12,
                        px, py, depth_bias_cb, lane_need_shadow, lane,
                        b_casters, b_lights, b_frame, b_inst, b_thick, tex_bn);

                    if (lane_need_shadow)
                    {
                        sh0 = lerp(pr.s0, blend_s0, blend_w);
                        sh1 = lerp(pr.s1, blend_s1, blend_w);
                        pcss_flag = pr.is_pcss;
                    }
                }

                // ---------------- Screen-Space Contact Shadow Raymarch ----------------
                if ((l_w16.z & 65536u) != 0u)
                {
                    bool lane_cs = lane_need_shadow && (sh0 >= 0.03125f);
                    bool use_alt_depth = tg_any(lane_cs && normal_bias_flag, gidx);
                    if (lane_cs)
                    {
                        uint cs_frame = b_frame.Load(1520u);
                        uint cs_bn_zrt = (cs_frame == 0xFFFFFFFFu) ? 1u : 0u;
                        float bn_cs = tex_bn.Load(int4((int)((px ^ cs_bn_zrt) & 63u), (int)((py ^ cs_bn_zrt) & 63u), 0, 0)).x;
                        float cs_jit0 = frac(mad(0.618034005f, (float)(cs_frame & 63u), bn_cs));

                        uint w96 = b_lights.Load(l_off + 96u);
                        float cs_strength = mad(-0.00392156886f, (float)(w96 >> 24), 1.0f);

                        float3 cs_vec = to_light;
                        float3 cs_dir = light_dir;
                        if ((l_w16.z & 0xC0000000u) == 0x80000000u)
                        {
                            float3 cap_axis = unpack_f16x3_norm(l_w16.y, l_w16.z);
                            float  cap_proj = clamp(dot(world_pos - l_pos_rad.xyz, cap_axis), -0.5f * l_length, 0.5f * l_length);
                            cs_vec = to_light + cap_axis * cap_proj;
                            cs_dir = normalize_safe(cs_vec);
                        }

                        // Oracle LL L9275-9283 / ISA L10491-10495 computes cs_d2 in (x,y,z) order.
                        float cs_d2 = mad(cs_vec.z, cs_vec.z, mad(cs_vec.y, cs_vec.y, cs_vec.x * cs_vec.x));
                        float cs_dist = sqrt(cs_d2);
                        // Oracle ISA L10602 -> L10607 computes (b_view[260] * (0.5 + 0.5*cs_jit0)) FIRST,
                        // then multiplies by contact_nrm_scale, then mad(eval_normal, cs_off, world_pos).
                        // cs_bn_zrt prevents LLPC from reassociating contact_nrm_scale ahead of b_view[260].
                        float cs_ray_off = asfloat(asuint(b_view.Load<float>(260u) * mad(cs_jit0, 0.5f, 0.5f)) ^ cs_bn_zrt);
                        float cs_off = contact_nrm_scale * cs_ray_off;
                        float3 cs_start = mad(eval_normal, cs_off, world_pos);

                        if (contact_extra_nrm)
                        {
                            uint gn_zrt = (asuint(vp_dims.x) == 0xFFFFFFFFu) ? 1u : 0u;
                            float3 geo_normal = compute_geo_normal(px ^ gn_zrt, py ^ gn_zrt, vp_dims, inv_vp, v_c0, v_c1, v_c2, world_pos, tex_depth);
                            float gn = mad(geo_normal.z, eval_normal.z, mad(geo_normal.x, eval_normal.x, mul_safe(eval_normal.y, geo_normal.y)));
                            float g2 = gn * gn;
                            float extra_s = saturate(mad(-g2, g2, 1.0f)) * mad(cs_jit0, 0.00499999989f, 0.00499999989f);
                            cs_start += eval_normal * extra_s;
                        }

                        if (instance_id != 65535u)
                        {
                            uint inst_w = b_inst.Load(instance_id * 48u + 12u);
                            uint thick_w = b_thick.Load((inst_w >> 16) * 32u + 24u);
                            float inst_cs_b = (float)(thick_w >> 24) * 0.00392156886f;
                            cs_start += eval_normal * inst_cs_b;
                        }

                        float cs_p240 = b_view.Load<float>(240u);
                        float2 cs_p276 = asfloat(b_view.Load2(276u));
                        float cs_thick = lerp(cs_p276.y * foliage_cs_scale, cs_p276.x, cs_strength);

                        float cs_min_r = f16tof32(w84 >> 17);
                        float cs_avail = max(0.0f, cs_dist - cs_min_r);

                        float cs_max_len;
                        if ((l_w16.x & 261632u) == 261632u)
                        {
                            float cs_p244 = b_view.Load<float>(244u);
                            cs_max_len = clamp(mul_safe(cs_p240, lin_depth), 0.0f, cs_p244);
                        }
                        else
                        {
                            cs_max_len = cs_p240 + (4.5f * dist_fade_10_30 + (1.5f - cs_p240)) * cs_strength;
                        }

                        if (cs_avail > 0.0f)
                        {
                            uint cs_tex_slot = use_alt_depth ? contact_slots.y : contact_slots.x;
                            Texture2D<float4> tex_cs_depth = ResourceDescriptorHeap[rage_bindless_view_slot(cs_tex_slot, RAGE_NULL_SRV_TEX2D)];

                            float step_len = min(cs_max_len, cs_avail);
                            float3 cs_end = mad(mul_safe3(cs_vec, rsqrt(cs_d2)), step_len, cs_start);

                            float4 vp0 = asfloat(b_cam_vp.Load4(352u));
                            float4 vp1 = asfloat(b_cam_vp.Load4(368u));
                            float4 vp2 = asfloat(b_cam_vp.Load4(384u));
                            float4 vp3 = asfloat(b_cam_vp.Load4(400u));

                            // SGPR runtime zero mask prevents DXC/LLPC from reordering vp3 ahead of
                            // vp0*x + vp1*y + vp2*z or fusing -inv_vp*pix_center into duv (matches Oracle ISA).
                            uint   cs_zrt = (asuint(vp3.w) == 0xFFFFFFFFu) ? 1u : 0u;
                            float4 ce0 = asfloat(asuint(vp0 * cs_end.x) ^ cs_zrt);
                            float4 ce2 = asfloat(asuint(mad(vp2, cs_end.z, mad(vp1, cs_end.y, ce0))) ^ cs_zrt);
                            float  clip_ex = ce2.x + vp3.x;
                            float  clip_ny = (-vp3.y) + (-ce2.y);
                            float  clip_ez = ce2.z + vp3.z;
                            float  clip_ew = ce2.w + vp3.w;

                            float  inv_we = rcp(clip_ew);
                            float  half_inv_we = 0.5f * inv_we;
                            float2 cs_pix_c = float2((float)(px ^ cs_zrt) + 0.5f, (float)(py ^ cs_zrt) + 0.5f);
                            float2 uv_start = asfloat(asuint(cs_pix_c * inv_vp) ^ cs_zrt);
                            float2 duv = mad(float2(clip_ex + clip_ew, clip_ny + clip_ew), half_inv_we, -uv_start);

                            float2 duv_step0 = duv * 0.03125f;
                            float2 duv_px = float2(mul_safe(vp_dims.x, duv_step0.x), mul_safe(vp_dims.y, duv_step0.y));
                            float  inv_px_len = rsqrt(dot2_yx(duv_px, duv_px));
                            float2 uv_base = mad(duv_step0, inv_px_len, uv_start);

                            float  ign_f = (float)((cs_frame + 1u) & 63u);
                            float  ign_y = mad(ign_f, 5.58823776f, cs_pix_c.y);
                            float  ign_x = mad(ign_f, 5.58823776f, cs_pix_c.x);
                            float  ign_dot = mad(0.0671105608f, ign_x, asfloat(asuint(0.00583714992f * ign_y) ^ cs_zrt));
                            float  j0 = frac(52.9829178f * frac(ign_dot));
                            float  j1 = frac(j0 + 0.618034005f);

                            static const float kStepW[6] = {
                                0.03125f, 0.0406249985f, 0.0528124943f,
                                0.0686562434f, 0.0892531127f, 0.116029039f
                            };

                            // Precompute all UV taps & issue all depth samples back-to-back in a single
                            // s_clause batch so clip_sw/clip_sz/dz/thick_z overlap with texture latency!
                            float d_s0_arr[6];
#if SHADOW_CHECKERBOARD == 1
                            float d_s1_arr[6];
#endif
                            {
                                float2 cur_uv = uv_base;
                                [unroll]
                                for (uint s = 0u; s < 6u; ++s)
                                {
                                    float  sw       = kStepW[s];
                                    float2 step_duv = duv * sw;
                                    float2 s_uv0    = mad(j0, step_duv, cur_uv);
                                    d_s0_arr[s]     = tex_cs_depth.SampleLevel(g_samp_point_border, s_uv0, 0.0f).x;
#if SHADOW_CHECKERBOARD == 1
                                    float2 s_uv1    = mad(j1, step_duv, cur_uv);
                                    d_s1_arr[s]     = tex_cs_depth.SampleLevel(g_samp_point_border, s_uv1, 0.0f).x;
#endif
                                    cur_uv = mad(sw, duv, cur_uv);
                                }
                            }

                            float  csw0 = asfloat(asuint(vp0.w * cs_start.x) ^ cs_zrt);
                            float  csw2 = asfloat(asuint(mad(vp2.w, cs_start.z, mad(vp1.w, cs_start.y, csw0))) ^ cs_zrt);
                            float  clip_sw = csw2 + vp3.w;
                            float  csz0 = asfloat(asuint(vp0.z * cs_start.x) ^ cs_zrt);
                            float  csz2 = asfloat(asuint(mad(vp2.z, cs_start.z, mad(vp1.z, cs_start.y, csz0))) ^ cs_zrt);
                            float  clip_sz = csz2 + vp3.z;

                            float  z_end   = mul_safe(clip_ez, inv_we);
                            float  inv_ws  = rcp(clip_sw);
                            float  z_start = mul_safe(clip_sz, inv_ws);
                            float  dz      = mad(-clip_sz, inv_ws, z_end);
                            float  z_base  = mad(dz * 0.03125f, inv_px_len, z_start);
                            float  dz_rem  = mad(clip_ez, inv_we, -z_base);
                            float  thick_z = max(abs(dz_rem), mul_safe(cs_thick, z_base - dz_rem));

                            float  occ_hi = b_view.Load<float>(252u);
                            float  occ_lo = b_view.Load<float>(272u);
                            float  cs_fade_k = b_view.Load<float>(256u);

                            float vis0 = 1.0f;
                            float vis1 = 1.0f;
                            float f5_0 = 1.0f;
                            float f5_1 = 1.0f;
                            float cur_z = z_base;

                            [unroll]
                            for (uint s = 0u; s < 6u; ++s)
                            {
                                float sw      = kStepW[s];
                                float step_dz = dz * sw;
                                float step_th = sw * thick_z;

                                float s_z0 = (s < 3u)
                                    ? mad(sw, thick_z, mad(step_dz, j0, cur_z))
                                    : asfloat(asuint(asfloat(asuint(mad(step_dz, j0, step_th)) ^ cs_zrt) + cur_z) ^ cs_zrt);
                                float d_s0 = d_s0_arr[s];
                                float pen0 = (d_s0 < 0.0f) ? occ_hi : occ_lo;
                                float fac0 = (abs(s_z0 - abs(d_s0)) < step_th) ? (1.0f - pen0) : 1.0f;
                                if (s < 5u) vis0 *= fac0; else f5_0 = fac0;

#if SHADOW_CHECKERBOARD == 1
                                float s_z1 = mad(j1, step_dz, mad(sw, thick_z, cur_z));
                                float d_s1 = d_s1_arr[s];
                                float pen1 = (d_s1 < 0.0f) ? occ_hi : occ_lo;
                                float fac1 = (abs(s_z1 - abs(d_s1)) < step_th) ? (1.0f - pen1) : 1.0f;
                                if (s < 5u) vis1 *= fac1; else f5_1 = fac1;
#endif
                                cur_z = mad(sw, dz, cur_z);
                            }

                            float ndotl_cs = saturate(max(0.0f, dot3_yxz(eval_normal, cs_dir)) * 20.0f);
                            float depth_w  = saturate(mul_safe(cs_fade_k, lin_depth));
                            float avail_w  = saturate(cs_avail * 13.333333f);

                            float cs_f0 = mad(mad(vis0, f5_0, -1.0f), ndotl_cs, 1.0f);
                            float cs_o0 = saturate(mad(mad(vis0, f5_0, -cs_f0), depth_w, cs_f0));
                            sh0 *= mad(cs_o0 - 1.0f, avail_w, 1.0f);

#if SHADOW_CHECKERBOARD == 1
                            float cs_f1 = mad(mad(vis1, f5_1, -1.0f), ndotl_cs, 1.0f);
                            float cs_o1 = saturate(mad(mad(vis1, f5_1, -cs_f1), depth_w, cs_f1));
                            sh1 *= mad(cs_o1 - 1.0f, avail_w, 1.0f);
#endif
                        }
                    }
                }
            }

            // ----------------------------------------------------------------
            // Occluder AABB ray-box cull (for UAV2 refinement tile list)
            // ----------------------------------------------------------------
            float sh0_clipped = sh0 * clip_smooth;
            uint  q_pre = (uint)(sh0_clipped * quant_scale + 0.5f);
            bool  occ_test_active = in_bounds && in_occ_range && (q_pre != 0u);
            bool  occ_hit = false;
            bool  occ_any_lit = tg_any(occ_test_active, gidx);

            if (occ_any_lit)
            {
                uint w140 = b_lights.Load(l_off + 140u);
                if ((w140 & 1u) != 0u)
                {
                    if ((l_w24 & 268435456u) != 0u)
                    {
                        float3 cam_pos = asfloat(b_cam_vp.Load3(192u));
                        float3 rel_w = world_pos - cam_pos;
                        bool   box_lane = in_bounds && (q_pre != 0u) && vis_atten && (bypass_backface || vis_front);
                        float3 p_mn = box_lane ? rel_w : float3(1.00000002e+30f, 1.00000002e+30f, 1.00000002e+30f);
                        float3 p_mx = box_lane ? rel_w : float3(-1.00000002e+30f, -1.00000002e+30f, -1.00000002e+30f);
                        float3 tile_min, tile_max;
                        tg_aabb_minmax(p_mn, p_mx, gidx, tile_min, tile_max);

                        float3 tile_center = (tile_max + tile_min) * 0.5f;
                        float3 tile_ext    = (tile_max - tile_min) * 0.5f;
                        float3 l_rel = l_pos_rad.xyz - cam_pos;
                        float3 inv_ray = rcp(tile_center - l_rel);
                        uint   skip_occ_id = b_lights.Load(l_off + 508u) - 2u;

#if SHADOW_CHECKERBOARD == 1
                        uint occ_step = 32u;
#else
                        uint occ_step = 64u;
#endif
                        uint occ_lim = (num_occluders + occ_step - 1u) & ~(occ_step - 1u);
                        for (uint oi = lane; oi < occ_lim; oi += occ_step)
                        {
                            bool hit_lane = false;
                            if (oi < num_occluders && oi != skip_occ_id)
                            {
                                float3 bmin = asfloat(b_occ.Load3(oi * 24u)) - tile_ext;
                                float3 bmax = asfloat(b_occ.Load3(oi * 24u + 12u)) + tile_ext;
                                bool inside = (l_rel.x > bmin.x && l_rel.y > bmin.y && l_rel.z > bmin.z &&
                                               l_rel.x < bmax.x && l_rel.y < bmax.y && l_rel.z < bmax.z);
                                if (inside)
                                {
                                    hit_lane = true;
                                }
                                else
                                {
                                    float3 t_lo = float3(mul_safe(bmin.x - l_rel.x, inv_ray.x),
                                                         mul_safe(bmin.y - l_rel.y, inv_ray.y),
                                                         mul_safe(bmin.z - l_rel.z, inv_ray.z));
                                    float3 t_hi = float3(mul_safe(bmax.x - l_rel.x, inv_ray.x),
                                                         mul_safe(bmax.y - l_rel.y, inv_ray.y),
                                                         mul_safe(bmax.z - l_rel.z, inv_ray.z));
                                    float3 t0_v = min(t_lo, t_hi);
                                    float3 t1_v = max(t_lo, t_hi);
                                    float  t_enter = max(max(t0_v.x, t0_v.y), t0_v.z);
                                    float  t_exit  = min(min(t1_v.x, t1_v.y), t1_v.z);
                                    hit_lane = (t_enter < 1.0f) && (t_enter < t_exit) && (t_exit > 0.0f);
                                }
                            }
                            if (tg_any(hit_lane, gidx))
                            {
                                occ_hit = true;
                                break;
                            }
                        }
                    }
                    else
                    {
                        occ_hit = false;
                    }
                }
                else
                {
                    occ_hit = true;
                }
            }

            // ----------------------------------------------------------------
            // Tile uniformity / variance check & UAV0/UAV1/UAV2/UAV5 emission
            // ----------------------------------------------------------------
            float s0_final = saturate(sh0_clipped + shadow_fade);
            float s1_final = saturate(sh1 + shadow_fade);
            uint  q0 = (uint)(s0_final * quant_scale + 0.5f);
            bool  is_pcss_lane = (pcss_flag != 0u);

#if SHADOW_CHECKERBOARD == 1
            uint  q1_cmp = (uint)(s1_final * quant_scale + 0.5f);
            uint  act_mask = WaveActiveBallot(true).x;
            uint  first_l  = firstbitlow(act_mask);
            uint  ref_q0   = WaveReadLaneAt(q0, first_l);
            bool  uniform_tile = !WaveActiveAnyTrue(q0 != ref_q0);
            if (uniform_tile)
            {
                float ref_s1 = WaveReadLaneAt(s1_final, first_l);
                uniform_tile = !WaveActiveAnyTrue(s1_final != ref_s1);
            }
            if (uniform_tile)
            {
                uniform_tile = (WaveReadLaneAt(q0, first_l) == WaveReadLaneAt(q1_cmp, first_l));
            }
            float sum_s   = WaveActiveSum(s0_final);
            float sum_s2  = WaveActiveSum(s0_final * s0_final);
            uint  act_cnt = countbits(act_mask) & 255u;
            uint  pcss_cnt = countbits(WaveActiveBallot(is_pcss_lane).x);
#else // HairOnly Wave64
            uint2 act_b   = WaveActiveBallot(true).xy;
            uint  first_l = (act_b.x != 0u) ? firstbitlow(act_b.x) : (firstbitlow(act_b.y) + 32u);
            uint  ref_q0  = WaveReadLaneAt(q0, first_l);
            bool  uniform_tile = !WaveActiveAnyTrue(q0 != ref_q0);
            float sum_s   = WaveActiveSum(s0_final);
            float sum_s2  = WaveActiveSum(s0_final * s0_final);
            uint  act_cnt = (countbits(act_b.x) + countbits(act_b.y)) & 255u;
            uint2 pcss_b  = WaveActiveBallot(is_pcss_lane).xy;
            uint  pcss_cnt = countbits(pcss_b.x) + countbits(pcss_b.y);
#endif

            uint tile_code = 0u;
            if (WaveIsFirstLane())
            {
                float var_thresh = asfloat(u_counters[3]);
                int2  tile_off_px = asint(b_tile_off.Load2(shadow_slot << 3));
                int2  tile_xy = int2((int)gid.x + (tile_off_px.x / 8),
                                     (int)gid.y + (tile_off_px.y / 8));

                float inv_n = rcp((float)act_cnt);
                float mean  = mul_safe(sum_s, inv_n);
                float mean2 = mul_safe(sum_s2, inv_n);
                float variance = mean2 - mean * mean;

                uint list2_flag31 = 0u;
                if (uniform_tile || (var_thresh >= variance))
                {
                    tile_code = (uint)(mean * quant_scale + 0.5f);
                }
                else
                {
                    uint alloc_idx = 0u;
                    InterlockedAdd(u_counters[0], 1u, alloc_idx);
                    if (alloc_idx < pass_cfg.y)
                    {
                        uint dummy_max;
                        InterlockedMax(u_counters[1], alloc_idx, dummy_max);
                        if (pcss_cnt >= pass_cfg.z)
                        {
                            uint l1_idx = 0u;
                            InterlockedAdd(u_counters[4], 1u, l1_idx);
                            uint w0_l1 = ((uint)tile_xy.x & 16383u) |
                                         (((uint)tile_xy.y << 14) & 16760832u) |
                                         33554432u;
                            u_list1.Store3(l1_idx * 12u, uint3(w0_l1, gid_packed16, 0u));
                            list2_flag31 = 0x80000000u;
                        }
                        tile_code = 256u + alloc_idx;
                    }
                    else
                    {
                        tile_code = (uint)(mean * quant_scale + 0.5f);
                    }
                }

                u_tile_ind[tile_xy] = tile_code;

                if (occ_hit)
                {
                    uint l2_idx = 0u;
                    InterlockedAdd(u_counters[5], 1u, l2_idx);
                    uint w1_l2 = (light_idx << 22) | gid_packed11 | list2_flag31;
                    u_list2.Store2(l2_idx << 3, uint2(tile_code, w1_l2));
                }
            }

            tile_code = WaveReadLaneFirst(tile_code);

            // ----------------------------------------------------------------
            // Store non-uniform tile pixels into duplicate shadow atlases UAV3 & UAV4
            // ----------------------------------------------------------------
            if (tile_code >= 256u && in_bounds)
            {
                uint slot_idx = tile_code - 256u;
                uint tile_row = slot_idx / pass_cfg.x;
                uint tile_col = slot_idx - tile_row * pass_cfg.x;
                uint dst_x0 = tile_col * tile_w_px;
                uint dst_y0 = tile_row << 3;
                uint out_zrt = (tile_code == 0u) ? 1u : 0u;
                uint out_lane = lane ^ out_zrt;

#if SHADOW_CHECKERBOARD == 1
                uint out_lx = out_lane & 3u;
                uint out_ly = (out_lane >> 2) & 7u;
                uint out_cb = (px ^ out_zrt) & 1u;
                if (is_4bit_mode)
                {
                    // 4-bit checkerboard: reconstruct neighbor from 8 spatial wave neighbors
                    // (out_lx, out_ly) are linearized from WaveGetLaneIndex(), so lane == (out_ly << 2) + out_lx!
                    float inv_dself = rcp(abs(lin_depth));
                    float best_err = abs(1.0f - abs(lin_d_other) * inv_dself);
                    uint  best_q   = (uint)(s1_final * 15.0f + 0.5f);

                    int cx_m = clamp((int)out_lx - 1, 0, 4);
                    int cx_0 = clamp((int)out_lx,     0, 4);
                    int cx_p = clamp((int)out_lx + 1, 0, 4);
                    int cy_m = clamp((int)out_ly - 1, 0, 8);
                    int cy_0 = clamp((int)out_ly,     0, 8);
                    int cy_p = clamp((int)out_ly + 1, 0, 8);

                    uint nb_lanes[8] = {
                        (uint)((cy_m << 2) + cx_m) & 31u,
                        (uint)((cy_0 << 2) + cx_m) & 31u,
                        (uint)((cy_p << 2) + cx_m) & 31u,
                        (uint)((cy_m << 2) + cx_0) & 31u,
                        (uint)((cy_p << 2) + cx_0) & 31u,
                        (uint)((cy_m << 2) + cx_p) & 31u,
                        (uint)((cy_0 << 2) + cx_p) & 31u,
                        (uint)((cy_p << 2) + cx_p) & 31u
                    };

                    uint wave_act = WaveActiveBallot(true).x;
                    float abs_do = abs(lin_d_other);
                    [unroll]
                    for (uint ni = 0u; ni < 8u; ++ni)
                    {
                        uint nl = nb_lanes[ni];
                        if ((wave_act & (1u << nl)) != 0u)
                        {
                            float nd = abs(WaveReadLaneAt(lin_depth, nl));
                            uint  nq = WaveReadLaneAt(q0, nl);
                            float err = abs(1.0f - abs_do * rcp(nd));
                            if (err < best_err)
                            {
                                best_err = err;
                                best_q = nq;
                            }
                        }
                    }

                    uint packed = (out_cb == 0u) ? ((best_q << 4) | q0) : ((q0 << 4) | best_q);
                    uint2 dst_xy = uint2(dst_x0 + out_lx, dst_y0 + out_ly);
                    u_atlas0[dst_xy] = packed;
                    u_atlas1[dst_xy] = packed;
                }
                else
                {
                    // 8-bit checkerboard: reconstruct neighbor from quad lanes
                    float d_q1 = WaveReadLaneAt(lin_depth, lane ^ 1u);
                    float d_q2 = WaveReadLaneAt(lin_depth, lane ^ 2u);
                    float d_q3 = WaveReadLaneAt(lin_depth, lane ^ 3u);
                    float e0 = abs(1.0f - lin_d_other * rcp(lin_depth));
                    float e1 = abs(1.0f - lin_d_other * rcp(d_q1));
                    float e2 = abs(1.0f - lin_d_other * rcp(d_q2));
                    float e3 = abs(1.0f - lin_d_other * rcp(d_q3));
                    float min_eq = min(min(e1, e2), e3);
                    bool  use_quad_recon = (e0 > 0.0250000004f) && (e0 > min_eq);
                    bool  quad_pick_3 = (min_eq == e3);
                    bool  quad_pick_2 = (min_eq == e2);

                    uint q_l1 = WaveReadLaneAt(q0, lane ^ 1u);
                    uint q_l2 = WaveReadLaneAt(q0, lane ^ 2u);
                    uint q_l3 = WaveReadLaneAt(q0, lane ^ 3u);
                    uint q_fb = (uint)(s1_final * 255.0f + 0.5f);

                    uint q_quad = quad_pick_3 ? q_l3 : (quad_pick_2 ? q_l2 : q_l1);
                    uint q_other = use_quad_recon ? q_quad : q_fb;

                    uint x_a = (dst_x0 + (out_lx << 1)) | out_cb;
                    uint x_b = x_a ^ 1u;
                    uint y_d = dst_y0 + out_ly;

                    uint v_a = (out_cb == 0u) ? q0 : q_other;
                    uint v_b = (out_cb == 0u) ? q_other : q0;
                    u_atlas0[uint2(x_a, y_d)] = v_a;
                    u_atlas1[uint2(x_a, y_d)] = v_a;
                    u_atlas0[uint2(x_b, y_d)] = v_b;
                    u_atlas1[uint2(x_b, y_d)] = v_b;
                }
#else
                uint out_lx = out_lane & 7u;
                uint out_ly = (out_lane >> 3) & 7u;
                if (is_4bit_mode)
                {
                    uint q_odd = WaveReadLaneAt(q0, lane ^ 1u);
                    if ((out_lx & 1u) == 0u)
                    {
                        uint packed = (q_odd << 4) | q0;
                        uint2 dst_xy = uint2(dst_x0 + (out_lx >> 1), dst_y0 + out_ly);
                        u_atlas0[dst_xy] = packed;
                        u_atlas1[dst_xy] = packed;
                    }
                }
                else
                {
                    uint2 dst_xy = uint2(dst_x0 + out_lx, dst_y0 + out_ly);
                    u_atlas0[dst_xy] = q0;
                    u_atlas1[dst_xy] = q0;
                }
#endif
            }
        }
    }
}

#else // (SHADOW_CHECKERBOARD == 0) && (RAGE_HOST_WAVE == 32): single-wave [numthreads(32,1,1)], 2 px/lane, 0 B LDS

struct HairPxGeom
{
    float3 world_pos;
    float3 eval_normal;
    float  lin_depth;
    float  slope_param;
    uint   meta; // [0..15] inst_id, [16..23] sten_y, 24:in_b, 25:hair, 26:trans, 27:fol, 28:bypass_bf, 29:extra_nrm, 30:nbf, 31:slope_neg
};

static HairPxGeom decode_hair_px(
    uint t0,
    uint px,
    uint py,
    float4 vp_dims,
    float2 inv_vp,
    float4 v_c0,
    float4 v_c1,
    float3 v_c2,
    float  slope_scale_frame,
    Texture2D<float4> tex_depth,
    Texture2D<uint2>  tex_sten,
    Texture2D<float4> tex_mat,
    Texture2D<float4> tex_nrm,
    Texture2D<float4> tex_sub,
    Texture2D<float4> tex_ext)
{
    HairPxGeom g;
    bool in_b = ((float)px < vp_dims.x) && ((float)py < vp_dims.y);
    float2 pix_center = float2((float)px + 0.5f, (float)py + 0.5f);
    float2 ndc = float2(pix_center.x * 2.0f * inv_vp.x - 1.0f, 1.0f - pix_center.y * 2.0f * inv_vp.y);

    float3 ray_dir;
    ray_dir.x = v_c0.z * ndc.x + v_c0.w * ndc.y + v_c1.x;
    ray_dir.y = v_c1.y * ndc.x + v_c1.z * ndc.y + v_c1.w;
    ray_dir.z = v_c2.x * ndc.x + v_c2.y * ndc.y + v_c2.z;

    float  raw_d   = abs(tex_depth.Load(int3((int)px, (int)py, 0)).x);
    uint   sten_y  = tex_sten.Load(int3((int)px, (int)py, 0)).y;
    float  mat_w   = tex_mat.Load(int3((int)px, (int)py, 0)).w;
    float4 nrm_raw = tex_nrm.Load(int3((int)px, (int)py, 0));
    float4 sub_raw = tex_sub.Load(int3((int)px, (int)py, 0));
    float4 ext_raw = tex_ext.Load(int3((int)px, (int)py, 0));

    uint mat_byte = (uint)(mat_w * 255.0f);
    uint mat_id   = mat_byte & 31u;
    bool mat_bit7 = (((mat_byte >> 7) & 1u) != 0u);
    uint mat_flags = map_material_flags(mat_id);

    float3 surf_normal = decode_oct_12x2(nrm_raw.yzw);
    float  slope_s = ext_raw.x * 2.0f - 1.0f;
    uint   slope_zrt = (asuint(slope_scale_frame) == 0xFFFFFFFFu) ? 1u : 0u;
    float  slope_param = slope_scale_frame * asfloat(asuint((ext_raw.x * 5.75904179f - 2.87952089f) * abs(slope_s)) ^ slope_zrt);
    uint   instance_id = ((uint)(ext_raw.w * 255.0f) << 8) | (uint)(ext_raw.z * 255.0f);
    float  inv_rough = 1.0f - ext_raw.y;

    float lin_depth = mul_safe(v_c0.x, rcp((v_c0.y + 1.0f) - raw_d));
    float3 world_pos = float3(
        mul_safe(lin_depth, ray_dir.x),
        mul_safe(lin_depth, ray_dir.y),
        mul_safe(lin_depth, ray_dir.z));

    uint sten_type = sten_y & 7u;
    float trans_param = sub_raw.w;
    float3 hair_nrm = float3(0.0f, 0.0f, 1.0f);

    if ((mat_flags & 128u) == 0u)
    {
        if ((mat_flags & 9216u) == 0u)
        {
            if ((mat_flags & 5u) == 5u || (mat_flags & 32769u) == 32769u ||
                (mat_flags & 3u) == 3u || (mat_flags & 4097u) == 4097u)
                trans_param = 0.0f;
            else if ((mat_flags & 12u) == 12u || (mat_flags & 10u) == 10u)
            {
                if (sub_raw.w > 0.0f) mat_flags |= 16u;
                trans_param = sub_raw.w;
            }
            else if ((mat_flags & 32832u) == 32832u)
                trans_param = 0.0f;
            else if ((mat_flags & 4096u) != 0u)
                trans_param = ((mat_flags & 131072u) != 0u && (mat_flags & 16u) != 0u)
                    ? ((float)(((uint)(sub_raw.w * 255.0f) >> 4) & 15u) * 0.0666666701f) : 0.0f;
            else if ((mat_flags & 16u) != 0u)
                trans_param = (mat_id == 27u)
                    ? ((float)(((uint)(sub_raw.w * 255.0f) >> 4) & 15u) * 0.0666666701f) : sub_raw.w;
            else if ((mat_flags & 16896u) == 0u)
            {
                if ((mat_flags & 1u) == 0u && mat_flags != 0u && sub_raw.w > 0.0f)
                {
                    mat_flags |= 16u;
                    trans_param = sub_raw.w;
                }
                else
                    trans_param = 0.0f;
            }
            else
                trans_param = 0.0f;
        }
        else
        {
            Texture2D<float4> tex_hair = ResourceDescriptorHeap[rage_table_view_slot(t0, 158u, RAGE_NULL_SRV_TEX2D)];
            float4 hair_raw = tex_hair.Load(int3((int)px, (int)py, 0));
            uint flat_px = (uint)((float)py * vp_dims.x + (float)px);
            Buffer<uint> buf_mask = ResourceDescriptorHeap[rage_table_view_slot(t0, 13u, RAGE_NULL_SRV_TYPED_UINT)];
            uint bit_val = buf_mask[flat_px >> 5] & (1u << (flat_px & 31u));
            Texture2D<float4> tex_coat = ResourceDescriptorHeap[rage_table_view_slot(t0, 109u, RAGE_NULL_SRV_TEX2D)];
            float4 coat_raw = tex_coat.Load(int3((int)px, (int)py, 0));
            float3 coat_nrm = decode_oct_12x2(coat_raw.xyz);
            float  coat_w   = 1.0f - coat_raw.w;
            uint use_blend = 0u;
            float3 blended_nrm = coat_nrm;
            float blend_alpha = 0.0f;
            if ((mat_flags & 8192u) == 0u)
            {
                if (((mat_flags >> 10) & 1u) != 0u)
                {
                    slope_param = 0.0f;
                    inv_rough = 1.0f - sub_raw.w;
                    use_blend = ((uint)(ext_raw.x * 255.0f) >> 6) & 1u;
                    uint h_x = (uint)(hair_raw.x * 255.0f);
                    uint h_y = (uint)(hair_raw.y * 255.0f);
                    uint frame_id = ((h_y << 8) & 1792u) | h_x;
                    float fol_w = ((h_y & 8u) == 0u) ? hair_raw.z : 0.0f;
                    float3 base_n = surf_normal;
                    float3 f_t = float3(1.0f, 0.0f, 0.0f);
                    float3 f_b = float3(0.0f, 1.0f, 0.0f);
                    float3 f_n = float3(0.0f, 0.0f, 1.0f);
                    if (frame_id != 2047u)
                    {
                        ByteAddressBuffer b_fol = rage_raw_srv(t0, 31u);
                        float3 raw_t = asfloat(b_fol.Load3(frame_id * 32u));
                        f_n = asfloat(b_fol.Load3(frame_id * 32u + 12u));
                        f_t = normalize_safe(raw_t - f_n * dot(raw_t, f_n));
                        f_b = normalize_safe(cross(raw_t, f_n));
                        if (hair_raw.z < 1.0f)
                        {
                            RageCBV b_det = rage_cbv(t0, 174u);
                            float2 det_p = asfloat(b_det.Load2(56u));
                            Texture2D<float4> tex_det = ResourceDescriptorHeap[rage_table_view_slot(t0, 46u, RAGE_NULL_SRV_TEX2D)];
                            float2 dn = tex_det.SampleLevel(g_samp_linear_wrap, sub_raw.yz * det_p.y, 0.0f).xy * 2.0f - 1.0f;
                            float2 d_s = dn * det_p.x;
                            base_n = normalize_safe(base_n + (f_b * d_s.y + f_t * d_s.x) * (1.0f - hair_raw.z));
                        }
                    }
                    blended_nrm = normalize_safe(lerp(base_n, coat_nrm, coat_w));
                    blend_alpha = coat_w;
                    mat_flags |= 1u;
                    if (frame_id != 2047u && fol_w > 0.0196078438f)
                    {
                        RageCBV b_det = rage_cbv(t0, 174u);
                        float3 fol_p = asfloat(b_det.Load3(80u));
                        float2 uv_m = sub_raw.yz * 2.0f - 1.0f;
                        float r_m = saturate(fol_p.x * length(uv_m));
                        float fall = exp2(mul_safe(fol_p.z, log2(r_m)));
                        float3 rad_dir = normalize_safe(f_t * uv_m.x + f_b * uv_m.y);
                        float3 tilt = normalize_safe(f_n + (-rad_dir - f_n) * (fol_p.y * (1.0f - fall)));
                        surf_normal = normalize_safe(lerp(surf_normal, tilt, fol_w));
                        mat_flags |= 2053u;
                    }
                    trans_param = 0.0f;
                }
            }
            else
            {
                slope_param = 0.0f;
                inv_rough = 1.0f - sub_raw.w;
                trans_param = hair_raw.w;
                mat_flags |= 16u;
                bool bit_or_h = (bit_val != 0u) || ((((uint)(hair_raw.x * 255.0f)) & 128u) != 0u);
                use_blend = bit_or_h ? (((uint)(ext_raw.x * 255.0f) >> 6) & 1u) : 0u;
                if (bit_val != 0u)
                {
                    blended_nrm = normalize_safe(lerp(surf_normal, coat_nrm, coat_w));
                    blend_alpha = coat_w;
                }
            }
            if (((mat_flags & 1024u) | bit_val) != 0u)
            {
                if ((mat_flags & 1024u) != 0u) inv_rough = 1.0f - sub_raw.w;
                if (use_blend != 0u)
                    surf_normal = normalize_safe(lerp(surf_normal, blended_nrm, blend_alpha));
            }
        }
    }
    else
    {
        Texture2D<float4> tex_hair = ResourceDescriptorHeap[rage_table_view_slot(t0, 158u, RAGE_NULL_SRV_TEX2D)];
        float4 hair_raw = tex_hair.Load(int3((int)px, (int)py, 0));
        hair_nrm = decode_oct_unorm2(hair_raw.zw);
    }

    bool use_surf_n = ((mat_flags & 128u) == 0u) || (sten_type == 5u);
    uint mat_flags_eff = mat_flags;
    if (((mat_flags >> 10) & 1u) != 0u && inv_rough < 1.0f)
        mat_flags_eff = mat_flags & 522239u;
    float trans_eff = ((mat_flags & 160u) == 0u) ? ((((mat_flags >> 4) & 1u) != 0u) ? saturate(inv_rough * trans_param) : 0.0f) : trans_param;

    bool is_hair_mat = (((mat_flags_eff >> 7) & 1u) != 0u);
    bool is_trans_mat = (((mat_flags_eff >> 4) & 1u) != 0u);
    bool is_foliage_mat = (((mat_flags_eff >> 10) & 1u) != 0u);
    bool bypass_bf = ((((mat_flags_eff >> 4) | (mat_flags_eff >> 7) | (mat_flags_eff >> 10)) & 1u) != 0u) || (mat_flags_eff == 512u);
    bool extra_nrm = ((sten_y & 3u) == 1u) || ((sten_type != 5u) && ((mat_flags_eff & 3104u) == 0u) && (trans_eff > 0.0f));
    bool nbf = (sten_type == 4u) && (mat_bit7 || (lin_depth > 75.0f));
    bool sneg = (slope_param < -0.00100000005f);

    g.world_pos = world_pos;
    g.eval_normal = use_surf_n ? surf_normal : hair_nrm;
    g.lin_depth = lin_depth;
    g.slope_param = slope_param;
    g.meta = (instance_id & 0xFFFFu)
           | ((sten_y & 0xFFu) << 16)
           | (in_b ? (1u << 24) : 0u)
           | (is_hair_mat ? (1u << 25) : 0u)
           | (is_trans_mat ? (1u << 26) : 0u)
           | (is_foliage_mat ? (1u << 27) : 0u)
           | (bypass_bf ? (1u << 28) : 0u)
           | (extra_nrm ? (1u << 29) : 0u)
           | (nbf ? (1u << 30) : 0u)
           | (sneg ? (1u << 31) : 0u);
    return g;
}

static void eval_local_shadow_map_x2(
    int   caster_idx,
    uint  light_byte_off,
    HairPxGeom g[2],
    float3 light_dir_norm[2],
    float3 cam_offset,
    uint  bn_x,
    uint  bn_y0,
    float depth_bias_cb,
    bool  lane_valid[2],
    ByteAddressBuffer b_casters,
    ByteAddressBuffer b_lights,
    ByteAddressBuffer b_frame,
    ByteAddressBuffer b_inst,
    ByteAddressBuffer b_thick,
    Texture2DArray<float4> tex_bn,
    out float out_s0[2],
    out uint  out_pcss[2])
{
    out_s0[0] = 1.0f; out_s0[1] = 1.0f;
    out_pcss[0] = 0u; out_pcss[1] = 0u;

    uint c_off = (uint)caster_idx * 136u;
    uint word0 = b_casters.Load(c_off);
    bool fast_2tap = (((word0 >> 5) & 1u) != 0u);
    uint slice_shift = (((word0 >> 6) & 1u) != 0u) ? 1u : 0u;
    uint frame_idx = b_frame.Load(1520u);
    uint2 l_w20 = b_lights.Load2(light_byte_off + 20u);
    uint light_shape = l_w20.y >> 30;
    float3 l_axis = unpack_f16x3_norm(l_w20.x, l_w20.y);
    float fast_radius = b_casters.Load<float>(c_off + 96u);
    float pcf_radius = asfloat(b_casters.Load(c_off + 112u) & 0x7FFFFFFFu);
    uint caster_type = (caster_idx >= 0) ? (word0 & 3u) : 0u;
    float3 c_pos = asfloat(b_casters.Load3(c_off + 52u));
    float4 m0 = asfloat(b_casters.Load4(c_off + 16u));
    float2 m1 = asfloat(b_casters.Load2(c_off + 32u));
    float3 m_z = asfloat(b_casters.Load3(c_off + 40u));
    float proj_a = b_casters.Load<float>(c_off + 92u);
    float proj_b = b_casters.Load<float>(c_off + 100u);
    uint  tex_slot = b_casters.Load(c_off + 4u);
    float tex_w = (float)(((word0 >> 8) & 255u) << 7);
    float inv_tw = rcp(tex_w);

    float sum0_a[2] = { 0.0f, 0.0f };
    float ref_z_a[2] = { 0.0f, 0.0f };
    float sin_a_arr[2] = { 0.0f, 0.0f };
    float cos_a_arr[2] = { 0.0f, 0.0f };
    float bn1_rot_a[2] = { 0.0f, 0.0f };
    float abs_ndotl_a[2] = { 0.0f, 0.0f };
    bool  lpcss[2] = { false, false };

    if (caster_type == 3u)
    {
        float tex_h = (float)(((word0 >> 16) & 255u) << 7);
        float aspect = mul_safe(tex_w, rcp(tex_h));
        float search_r = b_casters.Load<float>(c_off + 76u);
        Texture2D<float4> spot_tex = ResourceDescriptorHeap[rage_bindless_view_slot(tex_slot, RAGE_NULL_SRV_TEX2D)];
        float2 uv_a[2];

        [unroll]
        for (uint h = 0u; h < 2u; ++h)
        {
            uint inst_id = g[h].meta & 0xFFFFu;
            uint sten_y = (g[h].meta >> 16) & 0xFFu;
            bool is_hair = ((g[h].meta >> 25) & 1u) != 0u;
            bool is_trans = ((g[h].meta >> 26) & 1u) != 0u;
            bool nbf = ((g[h].meta >> 30) & 1u) != 0u;
            bool sneg = ((g[h].meta >> 31) & 1u) != 0u;
            float ndotl = mad(g[h].eval_normal.z, light_dir_norm[h].z, mad(g[h].eval_normal.x, light_dir_norm[h].x, mul_safe(g[h].eval_normal.y, light_dir_norm[h].y)));
            float ndotl_sat = saturate(ndotl);
            bool back_facing = (ndotl <= 0.0f);
            float inst_bias = 0.0f;
            if (lane_valid[h] && inst_id != 65535u)
            {
                uint iw = b_inst.Load(inst_id * 48u + 12u);
                uint tw = b_thick.Load((iw >> 16) * 32u + 24u);
                inst_bias = (float)(tw >> 24) * 0.00392156886f;
            }
            float3 bpos = g[h].world_pos + g[h].eval_normal * (inst_bias + (nbf ? 0.155000001f : 0.0f));
            uint bny = (bn_y0 + (h << 2)) & 63u;
            float bn0 = tex_bn.Load(int4((int)bn_x, (int)bny, 0, 0)).x;
            float bn1 = tex_bn.Load(int4((int)bn_x, (int)bny, 1, 0)).x;
            compute_blue_noise_rot(bn0, frame_idx, sin_a_arr[h], cos_a_arr[h]);
            bn1_rot_a[h] = frac(bn1 + 0.618034005f * (float)(frame_idx & 63u));
            float dofs = 0.0f;
            if (lane_valid[h] && sneg && (ndotl_sat > 0.0f))
            {
                float ss = b_frame.Load<float>(308u);
                float ndv = -dot(g[h].eval_normal, normalize_safe(bpos));
                dofs = abs(clamp(ndv * g[h].slope_param, -0.5f * ss, 0.5f * ss)) * rcp(max(0.03125f, ndotl_sat));
            }
            float abs_n = is_hair ? 1.0f : abs(ndotl);
            abs_ndotl_a[h] = abs_n;
            float sf = saturate(abs_n) - 1.0f;
            if (!is_hair)
            {
                if (back_facing && is_trans && ((sten_y & 6u) != 2u) && ((sten_y & 3u) != 1u))
                    dofs += 0.075000003f;
            }
            else dofs = 0.0f;

            uint c_zrt = (frame_idx == 0xFFFFFFFFu) ? 1u : 0u;
            float3 rp = asfloat(asuint(bpos + c_pos) ^ c_zrt) + cam_offset;
            float3 ls = float3(dot3_yxz(rp, m0.xyz), dot3_yxz(rp, float3(m0.w, m1.x, m1.y)), dot3_yxz(rp, m_z));
            float inv_z = rcp(ls.z);
            uv_a[h] = float2(mul_safe(ls.x, inv_z) * -0.5f + 0.5f, mul_safe(ls.y, inv_z) * 0.5f + 0.5f);
            ref_z_a[h] = proj_a * (sqrt(dot3_yxz(rp, rp)) - dofs) - proj_b;

            if (fast_2tap)
            {
                float2 o0 = float2(fast_radius * sin_a_arr[h], fast_radius * cos_a_arr[h] * aspect);
                out_s0[h] = spot_tex.SampleCmpLevelZero(g_samp_cmp_clamp, uv_a[h] + o0, ref_z_a[h]);
            }
            else
            {
                float ry = mul_safe(pcf_radius, aspect);
                float2 d0 = float2(pcf_radius * sin_a_arr[h], ry * cos_a_arr[h]);
                float2 d1 = float2(-0.5f * pcf_radius * cos_a_arr[h], 0.5f * ry * sin_a_arr[h]);
                float2 d2 = float2(0.25f * pcf_radius * cos_a_arr[h], -0.25f * ry * sin_a_arr[h]);
                float a0 = spot_tex.SampleCmpLevelZero(g_samp_cmp_clamp, uv_a[h] + d0, ref_z_a[h] + length(d0) * sf);
                float a1 = spot_tex.SampleCmpLevelZero(g_samp_cmp_clamp, uv_a[h] + d1, ref_z_a[h] + length(d1) * sf);
                float a2 = spot_tex.SampleCmpLevelZero(g_samp_cmp_clamp, uv_a[h] + d2, ref_z_a[h] + length(d2) * sf);
                sum0_a[h] = a0 + a1 + a2;
                out_s0[h] = sum0_a[h] * 0.333333343f;
                lpcss[h] = lane_valid[h] && !back_facing && (search_r > 0.0f) && (search_r >= pcf_radius);
            }
        }
        if (fast_2tap || !WaveActiveAnyTrue(lpcss[0] || lpcss[1])) return;

        float pen[2] = { 0.0f, 0.0f };
        uint bb[2] = { 0u, 0u };
        float inv_th = rcp(tex_h);
        [unroll]
        for (uint h = 0u; h < 2u; ++h)
        {
            if (lpcss[h])
            {
                float ca = cos_a_arr[h], sa = sin_a_arr[h];
                float sx = mul_safe(search_r, mul_safe(tex_w * ca, inv_tw));
                float sy = mul_safe(search_r * tex_w * sa, inv_th);
                float tx = mul_safe(search_r, mul_safe(tex_w * sa, inv_tw));
                float ty = mul_safe(search_r * tex_w * ca, inv_th);
                float cm_s = ca - sa, cp_s = ca + sa, sm_c = sa - ca;
                float d4x = mul_safe(search_r, mul_safe(tex_w * cm_s, inv_tw));
                float d5x = mul_safe(search_r, mul_safe(tex_w * sm_c, inv_tw));
                float d6y = mul_safe(search_r * tex_w * cm_s, inv_th);
                float d7y = mul_safe(search_r * tex_w * sm_c, inv_th);
                float2 uvs[8] = {
                    uv_a[h] + float2( 0.03515625f * sx,  0.03515625f * sy),
                    uv_a[h] + float2(-0.09765625f * sx, -0.09765625f * sy),
                    uv_a[h] + float2(-0.19140625f * tx,  0.19140625f * ty),
                    uv_a[h] + float2( 0.31640625f * tx, -0.31640625f * ty),
                    uv_a[h] + float2( 0.334167987f * d4x,  mul_safe(search_r * (0.334167987f * cp_s * tex_w), inv_th)),
                    uv_a[h] + float2( 0.466730475f * d5x, -mul_safe(search_r * (0.466730475f * cp_s * tex_w), inv_th)),
                    uv_a[h] + float2(-search_r * mul_safe(0.621386707f * cp_s * tex_w, inv_tw), 0.621386707f * d6y),
                    uv_a[h] + float2( search_r * mul_safe(0.798136711f * cp_s * tex_w, inv_tw), 0.798136711f * d7y)
                };
                float sb = min(0.0199999996f, abs(depth_bias_cb) * abs_ndotl_a[h] + proj_b) * bn1_rot_a[h] + search_r * proj_b;
                float bw = 0.0f, bz = 0.0f;
                [unroll]
                for (uint k = 0u; k < 8u; ++k)
                {
                    float zt = spot_tex.SampleLevel(g_samp_point_clamp, uvs[k], 0.0f).x;
                    if ((ref_z_a[h] - kPcssRingR[k] * sb) > zt)
                    {
                        bw += kPcssBlockerW[k]; bz += kPcssBlockerW[k] * zt; bb[h] |= (1u << k);
                    }
                }
                float avg_z = bz * rcp(max(9.99999975e-06f, bw));
                pen[h] = ((bw != 0.0f) ? (search_r * (ref_z_a[h] - avg_z)) : 0.0f) * rcp(max(9.99999975e-05f, avg_z));
            }
        }
        bool all_blk = !WaveActiveAnyTrue((lpcss[0] && bb[0] != 255u) || (lpcss[1] && bb[1] != 255u));
        [unroll]
        for (uint h = 0u; h < 2u; ++h)
        {
            if (lpcss[h] && !all_blk && (pen[h] > 2.0f * inv_tw))
            {
                out_s0[h] = integrate_radial_pcss(pen[h], search_r, sum0_a[h], bb[h]);
                out_pcss[h] = 1u;
            }
        }
        return;
    }

    // Cube shadow map (2 pixels / lane)
    float2 search_r2 = asfloat(b_casters.Load2(c_off + 76u));
    float max_sr = max(search_r2.x, search_r2.y);
    float sr_y = ((light_shape & 2u) == 0u) ? search_r2.x : search_r2.y;
    float sr_max_xy = max(sr_y, search_r2.x);
    Texture2DArray<float4> cube_tex = ResourceDescriptorHeap[rage_bindless_view_slot(tex_slot, RAGE_NULL_SRV_TEX2D_ARR)];

    float3 dir_a[2], t1_a[2], c_raw_a[2];
    float  c_inv_a[2];
    float sf_a[2];
    [unroll]
    for (uint h = 0u; h < 2u; ++h)
    {
        uint inst_id = g[h].meta & 0xFFFFu;
        uint sten_y = (g[h].meta >> 16) & 0xFFu;
        bool is_hair = ((g[h].meta >> 25) & 1u) != 0u;
        bool is_trans = ((g[h].meta >> 26) & 1u) != 0u;
        bool nbf = ((g[h].meta >> 30) & 1u) != 0u;
        bool sneg = ((g[h].meta >> 31) & 1u) != 0u;
        float ndotl = mad(g[h].eval_normal.z, light_dir_norm[h].z, mad(g[h].eval_normal.x, light_dir_norm[h].x, mul_safe(g[h].eval_normal.y, light_dir_norm[h].y)));
        float ndotl_sat = saturate(ndotl);
        bool back_facing = (ndotl <= 0.0f);
        float inst_bias = 0.0f;
        if (lane_valid[h] && inst_id != 65535u)
        {
            uint iw = b_inst.Load(inst_id * 48u + 12u);
            uint tw = b_thick.Load((iw >> 16) * 32u + 24u);
            inst_bias = (float)(tw >> 24) * 0.00392156886f;
        }
        float3 bpos = g[h].world_pos + g[h].eval_normal * (inst_bias + (nbf ? 0.155000001f : 0.0f));
        uint bny = (bn_y0 + (h << 2)) & 63u;
        float bn0 = tex_bn.Load(int4((int)bn_x, (int)bny, 0, 0)).x;
        float bn1 = tex_bn.Load(int4((int)bn_x, (int)bny, 1, 0)).x;
        compute_blue_noise_rot(bn0, frame_idx, sin_a_arr[h], cos_a_arr[h]);
        bn1_rot_a[h] = frac(bn1 + 0.618034005f * (float)(frame_idx & 63u));
        float dofs = 0.0f;
        if (lane_valid[h] && sneg && (ndotl_sat > 0.0f))
        {
            float ss = b_frame.Load<float>(308u);
            float ndv = -dot(g[h].eval_normal, normalize_safe(bpos));
            dofs = abs(clamp(ndv * g[h].slope_param, -0.5f * ss, 0.5f * ss)) * rcp(max(0.03125f, ndotl_sat));
        }
        float abs_n = is_hair ? 1.0f : abs(ndotl);
        abs_ndotl_a[h] = abs_n;
        sf_a[h] = saturate(abs_n) - 1.0f;
        if (!is_hair)
        {
            if (back_facing && is_trans && ((sten_y & 6u) != 2u) && ((sten_y & 3u) != 1u))
                dofs += 0.075000003f;
        }
        else dofs = 0.0f;

        uint c_zrt = (frame_idx == 0xFFFFFFFFu) ? 1u : 0u;
        float3 rp = asfloat(asuint(bpos + c_pos) ^ c_zrt) + cam_offset;
        float3 ls = float3(dot3_yxz(rp, m0.xyz), dot3_yxz(rp, float3(m0.w, m1.x, m1.y)), dot3_yxz(rp, m_z));
        float d2 = mad(ls.z, ls.z, mad(ls.y, ls.y, ls.x * ls.x));
        dir_a[h] = mul_safe3(-ls, rsqrt(d2));
        ref_z_a[h] = proj_a * (sqrt(d2) - dofs) - proj_b;

        if (fast_2tap)
        {
            float3 up_v = build_ortho_up(dir_a[h]);
            float3 t1 = normalize_safe(cross(dir_a[h], up_v));
            float3 t2 = cross(dir_a[h], t1);
            float r2 = 1.60000002f * abs(fast_radius);
            float rx = r2 * cos_a_arr[h], ry = r2 * sin_a_arr[h];
            float3 off = t1 * rx + t2 * ry;
            out_s0[h] = cube_tex.SampleCmpLevelZero(g_samp_cmp_clamp, cube_dir_to_uv_slice(dir_a[h] + off, slice_shift),
                                                    ref_z_a[h] + 0.5f * sqrt(rx * rx + ry * ry) * sf_a[h]);
        }
        else
        {
            if ((light_shape & 2u) != 0u || light_shape == 1u)
            {
                float3 raw_t = asfloat(b_casters.Load3(c_off + 64u));
                t1_a[h] = normalize_safe(raw_t - dir_a[h] * dot3_yxz(raw_t, dir_a[h]));
            }
            else
                t1_a[h] = build_ortho_up(dir_a[h]);
            c_raw_a[h] = cross(dir_a[h], t1_a[h]);
            c_inv_a[h] = rsqrt(dot3_yxz(c_raw_a[h], c_raw_a[h]));
            float rd = pcf_radius * 2.0f;
            float rsin = rd * sin_a_arr[h];
            float rcos = rd * cos_a_arr[h];
            float3 pcf_a = asfloat(asuint(t1_a[h] * rsin) ^ c_zrt);
            float3 c2c   = asfloat(asuint(c_raw_a[h] * rcos) ^ c_zrt);
            float3 pcf_b = mul_safe3(c2c, c_inv_a[h]);
            float3 d0 = mad(c2c, c_inv_a[h], pcf_a);
            float3 ab_diff = mad(rsin, t1_a[h], -pcf_b);
            float3 ba_diff = mad(c2c, c_inv_a[h], -pcf_a);
            float3 d1 = ab_diff * 0.5f;
            float3 d2v = ba_diff * 0.25f;
            float a0 = cube_tex.SampleCmpLevelZero(g_samp_cmp_clamp, cube_dir_to_uv_slice(dir_a[h] + d0, slice_shift), ref_z_a[h] + sqrt(dot3_yxz(d0, d0)) * sf_a[h]);
            float a1 = cube_tex.SampleCmpLevelZero(g_samp_cmp_clamp, cube_dir_to_uv_slice(mad(0.5f, ab_diff, dir_a[h]), slice_shift), ref_z_a[h] + sqrt(dot3_yxz(d1, d1)) * sf_a[h]);
            float a2 = cube_tex.SampleCmpLevelZero(g_samp_cmp_clamp, cube_dir_to_uv_slice(mad(0.25f, ba_diff, dir_a[h]), slice_shift), ref_z_a[h] + sqrt(dot3_yxz(d2v, d2v)) * sf_a[h]);
            sum0_a[h] = a0 + a1 + a2;
            out_s0[h] = sum0_a[h] * 0.333333343f;
            lpcss[h] = lane_valid[h] && !back_facing && (max_sr > 0.0f) && (pcf_radius <= max_sr);
        }
    }
    if (fast_2tap || !WaveActiveAnyTrue(lpcss[0] || lpcss[1])) return;

    float sj_a[2];
    [unroll] for (uint h = 0u; h < 2u; ++h)
        sj_a[h] = min(0.0199999996f, abs(depth_bias_cb) * abs_ndotl_a[h] + proj_b) * bn1_rot_a[h];

    if (((word0 >> 4) & 1u) != 0u)
    {
        uint eo_u[2] = { 0u, 0u };
        [unroll]
        for (uint h = 0u; h < 2u; ++h)
        {
            if (lpcss[h])
            {
                uint eo_zrt = (frame_idx == 0xFFFFFFFFu) ? 1u : 0u;
                float3 eo_dir = mad(asfloat(asuint(c_raw_a[h] * cos_a_arr[h]) ^ eo_zrt), c_inv_a[h], t1_a[h] * sin_a_arr[h]);
                float3 eo_off = mul_safe3(eo_dir, sr_max_xy);
                float eo_z = ref_z_a[h] - sj_a[h] * sqrt(sin_a_arr[h] * sin_a_arr[h] + cos_a_arr[h] * cos_a_arr[h]) + sqrt(dot3_yxz(eo_off, eo_off)) * sf_a[h];
                eo_u[h] = asuint(cube_tex.SampleCmpLevelZero(g_samp_cmp_clamp, cube_dir_to_uv_slice(mad(eo_dir, sr_max_xy, dir_a[h]), slice_shift), eo_z));
            }
        }
        uint m0b = WaveActiveBallot(lpcss[0]).x;
        uint m1b = WaveActiveBallot(lpcss[1]).x;
        uint ref_v = (m0b != 0u) ? WaveReadLaneAt(eo_u[0], firstbitlow(m0b)) : WaveReadLaneAt(eo_u[1], firstbitlow(m1b));
        if (!WaveActiveAnyTrue((lpcss[0] && eo_u[0] != ref_v) || (lpcss[1] && eo_u[1] != ref_v)))
            return;
    }

    float pen[2] = { 0.0f, 0.0f };
    uint bb[2] = { 0u, 0u };
    float s_axis = (light_shape == 3u) ? 0.966215074f : 1.0f;
    float s_diag = (light_shape == 3u) ? 0.835924804f : 0.707000017f;
    [unroll]
    for (uint h = 0u; h < 2u; ++h)
    {
        if (lpcss[h])
        {
            float3 pt2 = mul_safe3(c_raw_a[h], c_inv_a[h]);
            if (light_shape == 2u)
            {
                float3 lt_ls = float3(dot3_yxz(l_axis, m0.xyz), dot3_yxz(l_axis, float3(m0.w, m1.x, m1.y)), dot3_yxz(l_axis, m_z));
                pt2 = normalize_safe(lt_ls - t1_a[h] * dot3_yxz(lt_ls, t1_a[h]));
            }
            float sc_cos = tex_w * cos_a_arr[h], sc_sin = tex_w * sin_a_arr[h];
            float rx_c = mul_safe(search_r2.x * sc_cos, inv_tw), ry_s = mul_safe(sr_y * sc_sin, inv_tw);
            float rx_s = mul_safe(search_r2.x * sc_sin, inv_tw), ry_c = mul_safe(sr_y * sc_cos, inv_tw);
            uint p_zrt = (frame_idx == 0xFFFFFFFFu) ? 1u : 0u;
            float sb = proj_b * sr_max_xy + sj_a[h];
            float bw = 0.0f, bz = 0.0f;
            uint n_batches = (asuint(max_sr) == 0x80000000u) ? 1u : 4u;
            [loop]
            for (uint batch = 0u; batch < n_batches; ++batch)
            {
                float2 tuv[2];
                float  rr[2];
                float  bw_v[2];
                if (batch == 0u)
                {
                    tuv[0] = float2( kPcssRingR[0] * s_axis * rx_c,  kPcssRingR[0] * s_axis * ry_s);
                    tuv[1] = float2(-kPcssRingR[1] * s_axis * rx_c, -kPcssRingR[1] * s_axis * ry_s);
                    rr[0]   = kPcssRingR[0];    rr[1]   = kPcssRingR[1];
                    bw_v[0] = kPcssBlockerW[0]; bw_v[1] = kPcssBlockerW[1];
                }
                else if (batch == 1u)
                {
                    tuv[0] = float2(-kPcssRingR[2] * s_axis * rx_s,  kPcssRingR[2] * s_axis * ry_c);
                    tuv[1] = float2( kPcssRingR[3] * s_axis * rx_s, -kPcssRingR[3] * s_axis * ry_c);
                    rr[0]   = kPcssRingR[2];    rr[1]   = kPcssRingR[3];
                    bw_v[0] = kPcssBlockerW[2]; bw_v[1] = kPcssBlockerW[3];
                }
                else if (batch == 2u)
                {
                    float c_m_s   = cos_a_arr[h] - sin_a_arr[h];
                    float c_p_s   = cos_a_arr[h] + sin_a_arr[h];
                    float sr_x_tw = asfloat(asuint(search_r2.x * tex_w) ^ p_zrt);
                    float sr_y_tw = asfloat(asuint(sr_y * tex_w) ^ p_zrt);
                    float k4_sd   = kPcssRingR[4] * s_diag;
                    float k5_nsd  = kPcssRingR[5] * (-s_diag);
                    float cms_x   = asfloat(asuint(c_m_s * sr_x_tw) ^ p_zrt);
                    float cps_y   = asfloat(asuint(c_p_s * sr_y_tw) ^ p_zrt);
                    tuv[0] = float2(mul_safe(k4_sd * cms_x, inv_tw), mul_safe(k4_sd * cps_y, inv_tw));
                    tuv[1] = float2(mul_safe(k5_nsd * cms_x, inv_tw), mul_safe(k5_nsd * cps_y, inv_tw));
                    rr[0]   = kPcssRingR[4];    rr[1]   = kPcssRingR[5];
                    bw_v[0] = kPcssBlockerW[4]; bw_v[1] = kPcssBlockerW[5];
                }
                else
                {
                    tuv[0] = float2(kPcssRingR[6] * mad(rx_c, -s_diag, -(s_diag * rx_s)),
                                    kPcssRingR[6] * mad(ry_s, -s_diag,  (s_diag * ry_c)));
                    tuv[1] = float2(kPcssRingR[7] * mad(rx_c,  s_diag, -((-s_diag) * rx_s)),
                                    kPcssRingR[7] * mad(ry_s,  s_diag,  ((-s_diag) * ry_c)));
                    rr[0]   = kPcssRingR[6];    rr[1]   = kPcssRingR[7];
                    bw_v[0] = kPcssBlockerW[6]; bw_v[1] = kPcssBlockerW[7];
                }
                uint b_shift = batch * 2u;
                float zt0 = cube_tex.SampleLevel(g_samp_point_clamp, cube_dir_to_uv_slice(dir_a[h] + t1_a[h] * tuv[0].x + pt2 * tuv[0].y, slice_shift), 0.0f).x;
                float zt1 = cube_tex.SampleLevel(g_samp_point_clamp, cube_dir_to_uv_slice(dir_a[h] + t1_a[h] * tuv[1].x + pt2 * tuv[1].y, slice_shift), 0.0f).x;
                if ((ref_z_a[h] - rr[0] * sb) > zt0)
                {
                    bw += bw_v[0]; bz += bw_v[0] * zt0; bb[h] |= (1u << b_shift);
                }
                if ((ref_z_a[h] - rr[1] * sb) > zt1)
                {
                    bw += bw_v[1]; bz += bw_v[1] * zt1; bb[h] |= (1u << (b_shift + 1u));
                }
            }
            float avg_z = bz * rcp(max(9.99999975e-06f, bw));
            pen[h] = ((bw != 0.0f) ? ((ref_z_a[h] - avg_z) * max_sr) : 0.0f) * rcp(max(9.99999975e-05f, avg_z));
        }
    }
    bool all_blk = !WaveActiveAnyTrue((lpcss[0] && bb[0] != 255u) || (lpcss[1] && bb[1] != 255u));
    [unroll]
    for (uint h = 0u; h < 2u; ++h)
    {
        if (lpcss[h] && !all_blk && (pen[h] > 2.0f * inv_tw))
        {
            out_s0[h] = integrate_radial_pcss(pen[h], sr_max_xy, sum0_a[h], bb[h]);
            out_pcss[h] = 1u;
        }
    }
}

[WaveSize(32)]
[numthreads(32, 1, 1)]
void CS_GenerateShadowMasks_HairOnly(
    uint3 gid  : SV_GroupID,
    uint3 gtid : SV_GroupThreadID,
    uint  gidx : SV_GroupIndex)
{
    const uint t0 = g_rage_table_base_bytes.x;
    const uint t1 = g_rage_table_base_bytes.y;

    // 1 Wave32 per 8x8 tile (57,600 waves, 0 B LDS, 0 barriers — single-lane uniform mask/grid loads!)
    Texture2D<uint> tex_tile_mask = ResourceDescriptorHeap[rage_table_view_slot(t1, 5u, RAGE_NULL_SRV_TEX2D)];
    uint tile_mask_raw = 0u;
    if (WaveIsFirstLane())
        tile_mask_raw = tex_tile_mask.Load(int3((int)(gid.x >> 1), (int)(gid.y >> 1), 0));
    uint tile_mask_val = WaveReadLaneFirst(tile_mask_raw);
    if ((tile_mask_val & 64u) == 0u) return;

    int2 grid_xy = int2((int)gid.x, (int)gid.y);
    Texture3D<uint> tex_light_grid = ResourceDescriptorHeap[rage_table_view_slot(t1, 6u, RAGE_NULL_SRV_TEX3D)];
    uint grid_hdr_raw = 0u;
    if (WaveIsFirstLane())
        grid_hdr_raw = tex_light_grid.Load(int4(grid_xy, 0, 0));
    uint grid_hdr = WaveReadLaneFirst(grid_hdr_raw);
    if (grid_hdr == 0xFFFFFFFFu) return;
    uint min_word = grid_hdr & 0xFFFFu;
    uint max_word = grid_hdr >> 16;
    if (min_word > max_word) return;

    ByteAddressBuffer b_view  = rage_raw_srv(t1, 4u);
    float4 vp_dims = asfloat(b_view.Load4(68u));
    if ((float)(gid.x * 8u) >= vp_dims.x || (float)(gid.y * 8u) >= vp_dims.y) return;

    uint lane = WaveGetLaneIndex();
    uint lx = lane & 7u;
    uint ly0 = lane >> 3;
    uint px = gid.x * 8u + lx;
    uint py_a[2] = { gid.y * 8u + ly0, gid.y * 8u + ly0 + 4u };

    ByteAddressBuffer b_frame = rage_raw_srv(t0, 24u);
    RageCBV b_pass  = rage_cbv(t0, 178u);
    uint pass_flags = b_pass.Load(136u);
    bool is_4bit_mode = ((pass_flags & 1u) != 0u);
    uint tile_w_px = is_4bit_mode ? 4u : 8u;
    bool clip_plane_mode = ((pass_flags & 8u) != 0u);

    float2 inv_vp = asfloat(b_view.Load2(76u));
    float4 v_c0   = asfloat(b_view.Load4(8u));
    float4 v_c1   = asfloat(b_view.Load4(24u));
    float3 v_c2   = asfloat(b_view.Load3(40u));
    float  slope_scale_frame = b_frame.Load<float>(308u);

    Texture2D<float4> tex_depth = ResourceDescriptorHeap[rage_table_view_slot(t0, 124u, RAGE_NULL_SRV_TEX2D)];
    Texture2D<uint2>  tex_sten  = ResourceDescriptorHeap[rage_table_view_slot(t0, 54u,  RAGE_NULL_SRV_TEX2D)];
    Texture2D<float4> tex_mat   = ResourceDescriptorHeap[rage_table_view_slot(t0, 73u,  RAGE_NULL_SRV_TEX2D)];
    Texture2D<float4> tex_nrm   = ResourceDescriptorHeap[rage_table_view_slot(t0, 146u, RAGE_NULL_SRV_TEX2D)];
    Texture2D<float4> tex_sub   = ResourceDescriptorHeap[rage_table_view_slot(t0, 94u,  RAGE_NULL_SRV_TEX2D)];
    Texture2D<float4> tex_ext   = ResourceDescriptorHeap[rage_table_view_slot(t0, 125u, RAGE_NULL_SRV_TEX2D)];

    HairPxGeom g[2];
    g[0] = decode_hair_px(t0, px, py_a[0], vp_dims, inv_vp, v_c0, v_c1, v_c2, slope_scale_frame, tex_depth, tex_sten, tex_mat, tex_nrm, tex_sub, tex_ext);
    g[1] = decode_hair_px(t0, px, py_a[1], vp_dims, inv_vp, v_c0, v_c1, v_c2, slope_scale_frame, tex_depth, tex_sten, tex_mat, tex_nrm, tex_sub, tex_ext);

    uint3  pass_cfg      = b_pass.Load3(80u);
    uint   num_occluders = min(b_pass.Load(96u), 256u);
    float2 clip_range    = asfloat(b_pass.Load2(120u));
    uint2  contact_slots = b_pass.Load2(536u);
    float  quant_scale   = is_4bit_mode ? 15.0f : 255.0f;

    ByteAddressBuffer b_casters  = rage_raw_srv(t0, 0u);
    ByteAddressBuffer b_thick    = rage_raw_srv(t0, 7u);
    ByteAddressBuffer b_cam_off  = rage_raw_srv(t0, 22u);
    ByteAddressBuffer b_lights   = rage_raw_srv(t0, 27u);
    ByteAddressBuffer b_inst     = rage_raw_srv(t0, 42u);
    Texture2DArray<float4> tex_bn = ResourceDescriptorHeap[rage_table_view_slot(t0, 137u, RAGE_NULL_SRV_TEX2D_ARR)];

    ByteAddressBuffer b_occ      = rage_raw_srv(t1, 1u);
    ByteAddressBuffer b_tile_off = rage_raw_srv(t1, 3u);
    RageCBV b_bias_cb  = rage_cbv(t1, 16u);
    RageCBV b_cam_vp   = rage_cbv(t1, 17u);

    RWBuffer<uint>      u_counters = ResourceDescriptorHeap[rage_table_view_slot(t1, 7u,  RAGE_NULL_UAV_TYPED_UINT)];
    RWByteAddressBuffer u_list1    = rage_raw_uav(t1, 8u);
    RWByteAddressBuffer u_list2    = rage_raw_uav(t1, 9u);
    RWTexture2D<uint>   u_atlas0   = ResourceDescriptorHeap[rage_table_view_slot(t1, 12u, RAGE_NULL_UAV_TEX2D)];
    RWTexture2D<uint>   u_atlas1   = ResourceDescriptorHeap[rage_table_view_slot(t1, 13u, RAGE_NULL_UAV_TEX2D)];
    RWTexture2D<uint>   u_tile_ind = ResourceDescriptorHeap[rage_table_view_slot(t1, 14u, RAGE_NULL_UAV_TEX2D)];

    float3 cam_offset    = asfloat(b_cam_off.Load3(220u));
    float  depth_bias_cb = b_bias_cb.Load<float>(420u);
    uint   bn_x          = px & 63u;
    uint   bn_y0         = py_a[0] & 63u;
    uint   gid_packed16  = (gid.y << 16) | gid.x;
    uint   gid_packed11  = (gid.y << 11) | gid.x;

    for (uint word_i = min_word; word_i <= max_word; ++word_i)
    {
        uint light_mask_raw = 0u;
        if (WaveIsFirstLane())
            light_mask_raw = tex_light_grid.Load(int4(grid_xy, (int)(word_i + 1u), 0));
        uint light_mask = WaveReadLaneFirst(light_mask_raw);
        uint word_base = word_i << 5;

        while (light_mask != 0u)
        {
            uint bit = firstbitlow(light_mask);
            light_mask ^= (1u << bit);
            uint light_idx = word_base + bit;
            uint l_off = light_idx << 9;

            uint w84 = b_lights.Load(l_off + 84u);
            uint shadow_slot = w84 & 511u;
            if (shadow_slot == 511u) continue;

            float4 l_pos_rad = asfloat(b_lights.Load4(l_off));
            uint4  l_w16     = b_lights.Load4(l_off + 16u);
            uint   l_w24     = b_lights.Load(l_off + 24u);
            uint   l_w44     = b_lights.Load(l_off + 44u);
            float2 l_w56     = asfloat(b_lights.Load2(l_off + 56u));
            uint   l_w60     = asuint(l_w56.y);
            uint2  l_w136    = b_lights.Load2(l_off + 136u);
            uint   light_type = l_w24 >> 30;
            uint   caster_id  = (l_w16.x >> 9) & 511u;
            bool   no_caster  = (caster_id == 511u);
            float3 l_dir_axis = unpack_f16x3_norm(l_w16.y, l_w16.z);
            float  l_radius   = f16tof32(l_w44 & 0xFFFFu);
            float  l_length   = f16tof32(l_w44 >> 16);
            float  falloff_k  = f16tof32(l_w60 & 0xFFFFu);
            uint   clip_cnt   = l_w60 >> 24;
            float  occ_rad    = f16tof32(l_w136.x >> 16);

            float3 to_light[2], light_dir[2];
            float  clip_smooth[2], shadow_fade[2], sh0[2];
            uint   pcss_flag[2] = { 0u, 0u };
            bool   in_occ[2], lane_lit[2], lane_need[2];

            [unroll]
            for (uint h = 0u; h < 2u; ++h)
            {
                bool in_b = ((g[h].meta >> 24) & 1u) != 0u;
                bool bypass_bf = ((g[h].meta >> 28) & 1u) != 0u;
                to_light[h] = l_pos_rad.xyz - g[h].world_pos;
                float dist2 = dot3_yxz(to_light[h], to_light[h]);
                float dist  = sqrt(dist2);
                light_dir[h] = mul_safe3(to_light[h], rsqrt(dist2));
                float axial_proj = -dot3_yxz(to_light[h], l_dir_axis);

                float plane_atten = 1.0f;
                if (clip_cnt > 0u)
                {
                    for (uint pi = 0u; pi < clip_cnt; ++pi)
                    {
                        float4 pl = asfloat(b_lights.Load4(l_off + 144u + (pi << 5) + 16u));
                        float d = saturate(dot(-to_light[h], pl.xyz) + pl.w);
                        plane_atten *= (d * d);
                    }
                }
                if (((l_w24 >> 27) & 1u) != 0u) plane_atten = 1.0f - plane_atten;

                clip_smooth[h] = 1.0f;
                if ((clip_cnt > 0u) && (plane_atten < 1.0f) && (((l_w136.y >> 2) & 1u) != 0u))
                {
                    float inv_cr = rcp(clip_range.y - clip_range.x);
                    for (uint pi = 0u; pi < clip_cnt; ++pi)
                    {
                        float4 pl = asfloat(b_lights.Load4(l_off + 144u + (pi << 5)));
                        if (clip_plane_mode && ((pl.w - dot(l_pos_rad.xyz, pl.xyz)) >= 0.0f)) continue;
                        float3 pn = normalize_safe(pl.xyz);
                        float t = saturate(mul_safe(-dot(pn, g[h].eval_normal) - clip_range.x, inv_cr));
                        clip_smooth[h] *= (t * t) * (3.0f - 2.0f * t);
                    }
                }

                in_occ[h] = (dist2 < occ_rad * occ_rad);
                float atten = 0.0f;
                float bf_tol = l_radius;
                float r_inv2 = f16tof32(asuint(l_pos_rad.w) & 0xFFFFu);
                if (light_type == 1u)
                {
                    float perp_len = length((-to_light[h]) - l_dir_axis * axial_proj);
                    float cos_cone = saturate(-dot(l_dir_axis, light_dir[h]));
                    uint w68 = b_lights.Load(l_off + 68u);
                    uint w92 = b_lights.Load(l_off + 92u);
                    float dn = r_inv2 * dist2;
                    float da = saturate(1.0f - dn * dn); da *= da;
                    float ct = saturate(cos_cone * f16tof32(l_w16.w & 0xFFFFu) + f16tof32(l_w16.w >> 16));
                    float cs = ct * (ct * ct * (3.0f - 2.0f * ct) + ct - ct * ct);
                    float at = saturate(max(0.0f, axial_proj - f16tof32(w92 >> 16)) * f16tof32(w92 & 0xFFFFu));
                    float as_v = at * at * (3.0f - 2.0f * at);
                    float wlo = f16tof32(w68 & 0xFFFFu), whi = f16tof32(w68 >> 16);
                    float er = saturate((as_v * (wlo - whi) + whi) * perp_len);
                    atten = da * plane_atten * saturate(dist2 * falloff_k + l_w56.x) * cs * (1.0f - er * er * (3.0f - 2.0f * er));
                }
                else if (light_type == 0u)
                {
                    float dn = r_inv2 * dist2; float da = saturate(1.0f - dn * dn);
                    atten = (da * da) * plane_atten * saturate(dist2 * falloff_k + l_w56.x);
                }
                else if (light_type == 2u)
                {
                    bf_tol = l_radius + 0.5f * l_length;
                    float3 seg = l_dir_axis * l_length;
                    float3 s0 = l_pos_rad.xyz - 0.5f * seg;
                    float st = saturate(mul_safe(dot(g[h].world_pos - s0, seg), rcp(dot(seg, seg))));
                    float3 cl = s0 + seg * st - g[h].world_pos;
                    float cd2 = dot(cl, cl); float dn = cd2 * r_inv2; float da = saturate(1.0f - dn * dn);
                    atten = (da * da) * plane_atten * saturate(cd2 * falloff_k + l_w56.x);
                }
                else
                {
                    bf_tol = sqrt(l_radius * l_radius + l_length * l_length);
                    float dn = r_inv2 * dist2; float da = saturate(1.0f - dn * dn);
                    atten = (da * da) * plane_atten * saturate(dist2 * falloff_k + l_w56.x);
                }

                lane_lit[h] = in_b && (atten * clip_smooth[h] > 0.0f) && (bypass_bf || (dot3_yxz(g[h].eval_normal, to_light[h]) > -bf_tol));
                shadow_fade[h] = 0.0f;
                if (lane_lit[h] && (light_type == 1u) && !no_caster)
                {
                    float2 fd = asfloat(b_casters.Load2(caster_id * 136u + 128u));
                    shadow_fade[h] = saturate(dist * fd.x + fd.y);
                }
                lane_need[h] = lane_lit[h] && (shadow_fade[h] < 1.0f);
                sh0[h] = lane_lit[h] ? 1.0f : 0.0f;
            }

            if (WaveActiveAnyTrue(lane_need[0] || lane_need[1]))
            {
                if (!no_caster)
                {
                    uint3 bl0 = b_pass.Load3(144u);
                    bool has_blend = false;
                    int  blend_caster = 0;
                    float blend_param = 0.0f;
                    if (bl0.x == caster_id) { has_blend = true; blend_caster = (int)bl0.y; blend_param = asfloat(bl0.z); }
                    else
                    {
                        uint3 bl1 = b_pass.Load3(160u);
                        if (bl1.x == caster_id) { has_blend = true; blend_caster = (int)bl1.y; blend_param = asfloat(bl1.z); }
                    }
                    int primary_caster = (int)caster_id;
                    float bs0[2] = { 0.0f, 0.0f };
                    float bw[2]  = { 0.0f, 0.0f };
                    if (has_blend)
                    {
                        uint bc_off = (uint)blend_caster * 136u;
                        float3 bc_mz = asfloat(b_casters.Load3(bc_off + 40u));
                        float3 bc_pos = asfloat(b_casters.Load3(bc_off + 52u));
                        float ef[2] = { 1.0f, 1.0f };
                        float rem[2];
                        [unroll]
                        for (uint h = 0u; h < 2u; ++h)
                        {
                            float3 rb = g[h].world_pos + bc_pos + cam_offset;
                            float bz = dot(rb, bc_mz);
                            if (lane_need[h] && (bz < 0.0f))
                            {
                                float4 bm0 = asfloat(b_casters.Load4(bc_off + 16u));
                                float2 bm1 = asfloat(b_casters.Load2(bc_off + 32u));
                                float3 bf  = asfloat(b_casters.Load3(bc_off + 116u));
                                float inv_nz = abs(rcp(-bz));
                                float bx = mul_safe(abs(dot(rb, bm0.xyz)), inv_nz);
                                float by = mul_safe(abs(dot(rb, float3(bm0.w, bm1.x, bm1.y))), inv_nz);
                                float f_t = saturate(bf.y * g[h].lin_depth + bf.z);
                                float df = bf.x - 0.925000012f;
                                ef[h] = saturate(mul_safe(max(bx, by) + (-0.925000012f - f_t * df), rcp(0.0749999881f - f_t * df)));
                            }
                            rem[h] = 1.0f + (ef[h] - 1.0f) * blend_param;
                        }
                        if (WaveActiveAnyTrue((lane_need[0] && rem[0] < 1.0f) || (lane_need[1] && rem[1] < 1.0f)))
                        {
                            if (WaveActiveAnyTrue((lane_need[0] && rem[0] >= 0.00999999978f) || (lane_need[1] && rem[1] >= 0.00999999978f)))
                            {
                                uint dummy_p[2];
                                eval_local_shadow_map_x2(blend_caster, l_off, g, light_dir, cam_offset, bn_x, bn_y0, depth_bias_cb, lane_need,
                                    b_casters, b_lights, b_frame, b_inst, b_thick, tex_bn, bs0, dummy_p);
                                bw[0] = (1.0f - ef[0]) * blend_param;
                                bw[1] = (1.0f - ef[1]) * blend_param;
                            }
                            else primary_caster = blend_caster;
                        }
                    }
                    float ps0[2];
                    uint  ppcss[2];
                    eval_local_shadow_map_x2(primary_caster, l_off, g, light_dir, cam_offset, bn_x, bn_y0, depth_bias_cb, lane_need,
                        b_casters, b_lights, b_frame, b_inst, b_thick, tex_bn, ps0, ppcss);
                    [unroll]
                    for (uint h = 0u; h < 2u; ++h)
                    {
                        if (lane_need[h])
                        {
                            sh0[h] = lerp(ps0[h], bs0[h], bw[h]);
                            pcss_flag[h] = ppcss[h];
                        }
                    }
                }

                // Screen-Space Contact Shadows (2 px / lane)
                if ((l_w16.z & 65536u) != 0u)
                {
                    bool lcs[2] = { lane_need[0] && (sh0[0] >= 0.03125f), lane_need[1] && (sh0[1] >= 0.03125f) };
                    bool nbf0 = ((g[0].meta >> 30) & 1u) != 0u;
                    bool nbf1 = ((g[1].meta >> 30) & 1u) != 0u;
                    bool use_alt_depth = WaveActiveAnyTrue((lcs[0] && nbf0) || (lcs[1] && nbf1));
                    if (WaveActiveAnyTrue(lcs[0] || lcs[1]))
                    {
                        uint cs_frame = b_frame.Load(1520u);
                        uint cs_bn_zrt = (cs_frame == 0xFFFFFFFFu) ? 1u : 0u;
                        uint w96 = b_lights.Load(l_off + 96u);
                        float cs_strength = mad(-0.00392156886f, (float)(w96 >> 24), 1.0f);
                        float cs_p240 = b_view.Load<float>(240u);
                        float2 cs_p276 = asfloat(b_view.Load2(276u));
                        float cs_min_r = f16tof32(w84 >> 17);
                        uint cs_tex_slot = use_alt_depth ? contact_slots.y : contact_slots.x;
                        Texture2D<float4> tex_cs_depth = ResourceDescriptorHeap[rage_bindless_view_slot(cs_tex_slot, RAGE_NULL_SRV_TEX2D)];
                        float4 vp0 = asfloat(b_cam_vp.Load4(352u));
                        float4 vp1 = asfloat(b_cam_vp.Load4(368u));
                        float4 vp2 = asfloat(b_cam_vp.Load4(384u));
                        float4 vp3 = asfloat(b_cam_vp.Load4(400u));
                        float occ_hi = b_view.Load<float>(252u);
                        float occ_lo = b_view.Load<float>(272u);
                        float cs_fade_k = b_view.Load<float>(256u);
                        float ign_f = (float)((cs_frame + 1u) & 63u);

                        [unroll]
                        for (uint h = 0u; h < 2u; ++h)
                        {
                            if (!lcs[h]) continue;
                            float2 pc = float2((float)px + 0.5f, (float)py_a[h] + 0.5f);
                            float bn_cs = tex_bn.Load(int4((int)((uint)pc.x & 63u), (int)((uint)pc.y & 63u), 0, 0)).x;
                            float cs_jit0 = frac(mad(0.618034005f, (float)(cs_frame & 63u), bn_cs));
                            float3 cs_vec = to_light[h];
                            float3 cs_dir = light_dir[h];
                            if ((l_w16.z & 0xC0000000u) == 0x80000000u)
                            {
                                float cap_proj = clamp(dot(g[h].world_pos - l_pos_rad.xyz, l_dir_axis), -0.5f * l_length, 0.5f * l_length);
                                cs_vec = to_light[h] + l_dir_axis * cap_proj;
                                cs_dir = normalize_safe(cs_vec);
                            }
                            uint sten_y = (g[h].meta >> 16) & 0xFFu;
                            bool cn_cond = ((sten_y & 3u) == 0u) || ((sten_y & 7u) == 2u);
                            float cs_ray_off = asfloat(asuint(b_view.Load<float>(260u) * mad(cs_jit0, 0.5f, 0.5f)) ^ cs_bn_zrt);
                            float cs_off = (g[h].lin_depth * (cn_cond ? 1.0f : 0.25f)) * cs_ray_off;
                            float3 cs_start = mad(g[h].eval_normal, cs_off, g[h].world_pos);
                            if (((g[h].meta >> 29) & 1u) != 0u)
                            {
                                float3 gn_v = compute_geo_normal(px, py_a[h], vp_dims, inv_vp, v_c0, v_c1, v_c2, g[h].world_pos, tex_depth);
                                float gn = mad(gn_v.z, g[h].eval_normal.z, mad(gn_v.x, g[h].eval_normal.x, mul_safe(g[h].eval_normal.y, gn_v.y)));
                                float g2 = gn * gn;
                                cs_start += g[h].eval_normal * (saturate(mad(-g2, g2, 1.0f)) * mad(cs_jit0, 0.00499999989f, 0.00499999989f));
                            }
                            uint inst_id = g[h].meta & 0xFFFFu;
                            if (inst_id != 65535u)
                            {
                                uint iw = b_inst.Load(inst_id * 48u + 12u);
                                uint tw = b_thick.Load((iw >> 16) * 32u + 24u);
                                cs_start += g[h].eval_normal * ((float)(tw >> 24) * 0.00392156886f);
                            }
                            float fol_s = (((g[h].meta >> 27) & 1u) != 0u) ? 20.0f : 1.0f;
                            float cs_thick = lerp(cs_p276.y * fol_s, cs_p276.x, cs_strength);
                            float cs_d2 = mad(cs_vec.z, cs_vec.z, mad(cs_vec.y, cs_vec.y, cs_vec.x * cs_vec.x));
                            float cs_avail = max(0.0f, sqrt(cs_d2) - cs_min_r);
                            float cs_max_len = ((l_w16.x & 261632u) == 261632u)
                                ? clamp(mul_safe(cs_p240, g[h].lin_depth), 0.0f, b_view.Load<float>(244u))
                                : (cs_p240 + (4.5f * saturate((g[h].lin_depth - 10.0f) * 0.0500000007f) + (1.5f - cs_p240)) * cs_strength);
                            if (cs_avail > 0.0f)
                            {
                                float3 cs_end = mad(mul_safe3(cs_vec, rsqrt(cs_d2)), min(cs_max_len, cs_avail), cs_start);
                                uint   cs_zrt = (asuint(vp3.w) == 0xFFFFFFFFu) ? 1u : 0u;
                                float4 ce0 = asfloat(asuint(vp0 * cs_end.x) ^ cs_zrt);
                                float4 ce2 = asfloat(asuint(mad(vp2, cs_end.z, mad(vp1, cs_end.y, ce0))) ^ cs_zrt);
                                float  clip_ex = ce2.x + vp3.x;
                                float  clip_ny = (-vp3.y) + (-ce2.y);
                                float  clip_ez = ce2.z + vp3.z;
                                float  clip_ew = ce2.w + vp3.w;
                                float  inv_we = rcp(clip_ew);
                                float  half_inv_we = 0.5f * inv_we;
                                float2 uv_start = asfloat(asuint(pc * inv_vp) ^ cs_zrt);
                                float2 duv = mad(float2(clip_ex + clip_ew, clip_ny + clip_ew), half_inv_we, -uv_start);
                                float2 duv0 = duv * 0.03125f;
                                float2 dpx = float2(mul_safe(vp_dims.x, duv0.x), mul_safe(vp_dims.y, duv0.y));
                                float  ipl = rsqrt(dot2_yx(dpx, dpx));
                                float2 cur_uv = mad(duv0, ipl, uv_start);
                                float  ign_y = mad(ign_f, 5.58823776f, asfloat(asuint(pc.y) ^ cs_zrt));
                                float  ign_x = mad(ign_f, 5.58823776f, asfloat(asuint(pc.x) ^ cs_zrt));
                                float  j0 = frac(52.9829178f * frac(mad(0.0671105608f, ign_x, asfloat(asuint(0.00583714992f * ign_y) ^ cs_zrt))));
                                static const float kStepW[6] = { 0.03125f, 0.0406249985f, 0.0528124943f, 0.0686562434f, 0.0892531127f, 0.116029039f };
                                float d_s0_arr[6];
                                [unroll]
                                for (uint s = 0u; s < 6u; ++s)
                                {
                                    float sw = kStepW[s];
                                    float2 s_uv0 = mad(j0, duv * sw, cur_uv);
                                    d_s0_arr[s] = tex_cs_depth.SampleLevel(g_samp_point_border, s_uv0, 0.0f).x;
                                    cur_uv = mad(sw, duv, cur_uv);
                                }
                                float  csw0 = asfloat(asuint(vp0.w * cs_start.x) ^ cs_zrt);
                                float  clip_sw = asfloat(asuint(mad(vp2.w, cs_start.z, mad(vp1.w, cs_start.y, csw0))) ^ cs_zrt) + vp3.w;
                                float  csz0 = asfloat(asuint(vp0.z * cs_start.x) ^ cs_zrt);
                                float  clip_sz = asfloat(asuint(mad(vp2.z, cs_start.z, mad(vp1.z, cs_start.y, csz0))) ^ cs_zrt) + vp3.z;
                                float  z_end = mul_safe(clip_ez, inv_we);
                                float  inv_ws = rcp(clip_sw);
                                float  z_start = mul_safe(clip_sz, inv_ws);
                                float  dz = mad(-clip_sz, inv_ws, z_end);
                                float  cur_z = mad(dz * 0.03125f, ipl, z_start);
                                float  dz_rem = mad(clip_ez, inv_we, -cur_z);
                                float  thick_z = max(abs(dz_rem), mul_safe(cur_z - dz_rem, cs_thick));
                                float  vis0 = 1.0f;
                                float  f5_0 = 1.0f;
                                [unroll]
                                for (uint s = 0u; s < 6u; ++s)
                                {
                                    float sw = kStepW[s];
                                    float step_dz = dz * sw;
                                    float step_th = sw * thick_z;
                                    float s_z0 = (s < 3u)
                                        ? mad(sw, thick_z, mad(step_dz, j0, cur_z))
                                        : asfloat(asuint(asfloat(asuint(mad(step_dz, j0, step_th)) ^ cs_zrt) + cur_z) ^ cs_zrt);
                                    float d_s0 = d_s0_arr[s];
                                    float fac0 = (abs(s_z0 - abs(d_s0)) < step_th) ? (1.0f - ((d_s0 < 0.0f) ? occ_hi : occ_lo)) : 1.0f;
                                    if (s < 5u) vis0 *= fac0; else f5_0 = fac0;
                                    cur_z = mad(sw, dz, cur_z);
                                }
                                float ndotl_cs = saturate(max(0.0f, dot3_yxz(g[h].eval_normal, cs_dir)) * 20.0f);
                                float depth_w = saturate(mul_safe(cs_fade_k, g[h].lin_depth));
                                float avail_w = saturate(cs_avail * 13.333333f);
                                float cs_f0 = mad(mad(vis0, f5_0, -1.0f), ndotl_cs, 1.0f);
                                float cs_o0 = saturate(mad(mad(vis0, f5_0, -cs_f0), depth_w, cs_f0));
                                sh0[h] *= mad(cs_o0 - 1.0f, avail_w, 1.0f);
                            }
                        }
                    }
                }
            }

            // Occluder AABB ray-box cull (single-wave across all 64 pixels, 0 B LDS!)
            float sh0_c[2] = { sh0[0] * clip_smooth[0], sh0[1] * clip_smooth[1] };
            uint  q_pre[2] = { (uint)(sh0_c[0] * quant_scale + 0.5f), (uint)(sh0_c[1] * quant_scale + 0.5f) };
            bool  in_b[2]  = { ((g[0].meta >> 24) & 1u) != 0u, ((g[1].meta >> 24) & 1u) != 0u };
            bool  occ_hit = false;
            if (WaveActiveAnyTrue((in_b[0] && in_occ[0] && q_pre[0] != 0u) || (in_b[1] && in_occ[1] && q_pre[1] != 0u)))
            {
                if ((b_lights.Load(l_off + 140u) & 1u) != 0u)
                {
                    if ((l_w24 & 268435456u) != 0u)
                    {
                        float3 cam_pos = asfloat(b_cam_vp.Load3(192u));
                        bool bl0 = lane_lit[0] && (q_pre[0] != 0u);
                        bool bl1 = lane_lit[1] && (q_pre[1] != 0u);
                        float3 p_mn = min(bl0 ? (g[0].world_pos - cam_pos) : float3(1.00000002e+30f, 1.00000002e+30f, 1.00000002e+30f),
                                          bl1 ? (g[1].world_pos - cam_pos) : float3(1.00000002e+30f, 1.00000002e+30f, 1.00000002e+30f));
                        float3 p_mx = max(bl0 ? (g[0].world_pos - cam_pos) : float3(-1.00000002e+30f, -1.00000002e+30f, -1.00000002e+30f),
                                          bl1 ? (g[1].world_pos - cam_pos) : float3(-1.00000002e+30f, -1.00000002e+30f, -1.00000002e+30f));
                        float3 tile_min = float3(WaveActiveMin(p_mn.x), WaveActiveMin(p_mn.y), WaveActiveMin(p_mn.z));
                        float3 tile_max = float3(WaveActiveMax(p_mx.x), WaveActiveMax(p_mx.y), WaveActiveMax(p_mx.z));
                        float3 tile_center = (tile_max + tile_min) * 0.5f;
                        float3 tile_ext    = (tile_max - tile_min) * 0.5f;
                        float3 l_rel = l_pos_rad.xyz - cam_pos;
                        float3 inv_ray = rcp(tile_center - l_rel);
                        uint   skip_occ_id = b_lights.Load(l_off + 508u) - 2u;
                        uint   occ_lim = (num_occluders + 31u) & ~31u;
                        for (uint oi = lane; oi < occ_lim; oi += 32u)
                        {
                            bool hit_lane = false;
                            if (oi < num_occluders && oi != skip_occ_id)
                            {
                                float3 bmin = asfloat(b_occ.Load3(oi * 24u)) - tile_ext;
                                float3 bmax = asfloat(b_occ.Load3(oi * 24u + 12u)) + tile_ext;
                                if (l_rel.x > bmin.x && l_rel.y > bmin.y && l_rel.z > bmin.z &&
                                    l_rel.x < bmax.x && l_rel.y < bmax.y && l_rel.z < bmax.z)
                                    hit_lane = true;
                                else
                                {
                                    float3 t_lo = float3(mul_safe(bmin.x - l_rel.x, inv_ray.x), mul_safe(bmin.y - l_rel.y, inv_ray.y), mul_safe(bmin.z - l_rel.z, inv_ray.z));
                                    float3 t_hi = float3(mul_safe(bmax.x - l_rel.x, inv_ray.x), mul_safe(bmax.y - l_rel.y, inv_ray.y), mul_safe(bmax.z - l_rel.z, inv_ray.z));
                                    float3 t0_v = min(t_lo, t_hi), t1_v = max(t_lo, t_hi);
                                    float t_enter = max(max(t0_v.x, t0_v.y), t0_v.z);
                                    float t_exit  = min(min(t1_v.x, t1_v.y), t1_v.z);
                                    hit_lane = (t_enter < 1.0f) && (t_enter < t_exit) && (t_exit > 0.0f);
                                }
                            }
                            if (WaveActiveAnyTrue(hit_lane)) { occ_hit = true; break; }
                        }
                    }
                }
                else occ_hit = true;
            }

            // Tile uniformity / variance & emission (single-wave across all 64 pixels, 0 B LDS!)
            float s0_f[2] = { saturate(sh0_c[0] + shadow_fade[0]), saturate(sh0_c[1] + shadow_fade[1]) };
            uint  q0_a[2] = { (uint)(s0_f[0] * quant_scale + 0.5f), (uint)(s0_f[1] * quant_scale + 0.5f) };
            uint  m0_b    = WaveActiveBallot(in_b[0]).x;
            uint  m1_b    = WaveActiveBallot(in_b[1]).x;
            uint  act_cnt = (countbits(m0_b) + countbits(m1_b)) & 255u;
            uint  ref_q0  = (m0_b != 0u) ? WaveReadLaneAt(q0_a[0], firstbitlow(m0_b)) : WaveReadLaneAt(q0_a[1], firstbitlow(m1_b));
            bool  uniform_tile = !WaveActiveAnyTrue((in_b[0] && q0_a[0] != ref_q0) || (in_b[1] && q0_a[1] != ref_q0));
            float sum_s   = WaveActiveSum((in_b[0] ? s0_f[0] : 0.0f) + (in_b[1] ? s0_f[1] : 0.0f));
            float sum_s2  = WaveActiveSum((in_b[0] ? s0_f[0] * s0_f[0] : 0.0f) + (in_b[1] ? s0_f[1] * s0_f[1] : 0.0f));
            uint  pcss_cnt = countbits(WaveActiveBallot(in_b[0] && pcss_flag[0] != 0u).x)
                           + countbits(WaveActiveBallot(in_b[1] && pcss_flag[1] != 0u).x);

            uint tile_code = 0u;
            if (WaveIsFirstLane())
            {
                float var_thresh = asfloat(u_counters[3]);
                int2  tile_off_px = asint(b_tile_off.Load2(shadow_slot << 3));
                int2  tile_xy = int2((int)gid.x + (tile_off_px.x / 8), (int)gid.y + (tile_off_px.y / 8));
                float inv_n = rcp((float)act_cnt);
                float mean  = mul_safe(sum_s, inv_n);
                float variance = mul_safe(sum_s2, inv_n) - mean * mean;
                uint list2_flag31 = 0u;
                if (uniform_tile || (var_thresh >= variance))
                {
                    tile_code = (uint)(mean * quant_scale + 0.5f);
                }
                else
                {
                    uint alloc_idx = 0u;
                    InterlockedAdd(u_counters[0], 1u, alloc_idx);
                    if (alloc_idx < pass_cfg.y)
                    {
                        uint dummy_max;
                        InterlockedMax(u_counters[1], alloc_idx, dummy_max);
                        if (pcss_cnt >= pass_cfg.z)
                        {
                            uint l1_idx = 0u;
                            InterlockedAdd(u_counters[4], 1u, l1_idx);
                            uint w0_l1 = ((uint)tile_xy.x & 16383u) | (((uint)tile_xy.y << 14) & 16760832u) | 33554432u;
                            u_list1.Store3(l1_idx * 12u, uint3(w0_l1, gid_packed16, 0u));
                            list2_flag31 = 0x80000000u;
                        }
                        tile_code = 256u + alloc_idx;
                    }
                    else tile_code = (uint)(mean * quant_scale + 0.5f);
                }
                u_tile_ind[tile_xy] = tile_code;
                if (occ_hit)
                {
                    uint l2_idx = 0u;
                    InterlockedAdd(u_counters[5], 1u, l2_idx);
                    u_list2.Store2(l2_idx << 3, uint2(tile_code, (light_idx << 22) | gid_packed11 | list2_flag31));
                }
            }
            tile_code = WaveReadLaneFirst(tile_code);

            if (tile_code >= 256u)
            {
                uint slot_idx = tile_code - 256u;
                uint tile_row = slot_idx / pass_cfg.x;
                uint tile_col = slot_idx - tile_row * pass_cfg.x;
                uint dst_x0 = tile_col * tile_w_px;
                uint dst_y0 = tile_row << 3;

                if (is_4bit_mode)
                {
                    uint qo0 = WaveReadLaneAt(q0_a[0], lane ^ 1u);
                    uint qo1 = WaveReadLaneAt(q0_a[1], lane ^ 1u);
                    if ((lx & 1u) == 0u)
                    {
                        if (in_b[0]) { uint p0 = (qo0 << 4) | q0_a[0]; uint2 d0 = uint2(dst_x0 + (lx >> 1), dst_y0 + ly0);      u_atlas0[d0] = p0; u_atlas1[d0] = p0; }
                        if (in_b[1]) { uint p1 = (qo1 << 4) | q0_a[1]; uint2 d1 = uint2(dst_x0 + (lx >> 1), dst_y0 + ly0 + 4u); u_atlas0[d1] = p1; u_atlas1[d1] = p1; }
                    }
                }
                else
                {
                    if (in_b[0]) { uint2 d0 = uint2(dst_x0 + lx, dst_y0 + ly0);      u_atlas0[d0] = q0_a[0]; u_atlas1[d0] = q0_a[0]; }
                    if (in_b[1]) { uint2 d1 = uint2(dst_x0 + lx, dst_y0 + ly0 + 4u); u_atlas0[d1] = q0_a[1]; u_atlas1[d1] = q0_a[1]; }
                }
            }
        }
    }
}
#endif
