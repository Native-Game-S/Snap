// Clean-room HLSL implementation of GTA VI cascaded sun shadow rendering.
// Covers all 8 variants via compile-time orthogonal macros:
//   USE_ALPHA        in {0, 1} : translucent colored shadow 12-tap / 6-tap filter
//   USE_CHECKERBOARD in {0, 1} : [numthreads(8,16,1)] 2-pixel checkerboard + depth discontinuity
//   USE_PPPC         in {0, 1} : interior per-portal-plane-clip (PPPC) frustum test
//
// Target keys (8):
//   c143868fdbb12d366ee2e01f76e4593d  (A=0, CB=0, PPPC=0) [16,16,1]
//   c50e8d3d5edda2655e8d0b8a6ea28049  (A=1, CB=0, PPPC=0) [16,16,1]
//   5e9fcef8720eceee9ccd9aa1ee0b1a8a  (A=0, CB=1, PPPC=0) [ 8,16,1]
//   80fc24c85c813dec7ee633d1ce451293  (A=1, CB=1, PPPC=0) [ 8,16,1]
//   39d2983b3f1a41e093907e218a8d1177  (A=0, CB=0, PPPC=1) [16,16,1]
//   77510107217bb5ff15b06a510ed1ea3c  (A=1, CB=0, PPPC=1) [16,16,1]
//   96145550a0c67e48d3e75f0b06011f7e  (A=0, CB=1, PPPC=1) [ 8,16,1]
//   e387b84fdc0cf22389a6f89195b72176  (A=1, CB=1, PPPC=1) [ 8,16,1]
//
// Route A Native PC ABI (zero bridge):
//   - b0 (space0): 36 x uint root constants (ud[0] = table0 byte base, ud[1] = table1 byte base)
//   - s0..s4 (space0): 5 inherited static samplers:
//       s0 = linear wrap, s1 = linear clamp, s2 = point clamp,
//       s3 = comparison clamp, s4 = point border
//   - Pool0 bindless input contract (1 slot):
//       CB0[0].x[68] + 536 -> Texture2D<float4> contact-shadow depth map
//       (masked with 0x07FFFFFFu via rage_bindless_view_slot -> RAGE_NULL_SRV_TEX2D)
//   - Zero LDS / zero barriers on Wave64 and all CB=0 variants; minimal 144 B LDS
//     paired-Wave32 64-lane reduction on CB=1 Wave32 (vs Oracle W32's 1,792 B LDS).

#include "rage_abi.hlsli"
#include "rage_wave.hlsli"

#ifndef USE_ALPHA
#define USE_ALPHA 0
#endif

#ifndef USE_CHECKERBOARD
#define USE_CHECKERBOARD 0
#endif

#ifndef USE_PPPC
#define USE_PPPC 0
#endif

#if (USE_CHECKERBOARD == 1) && (RAGE_HOST_WAVE == 32)
#define RAGE_CASC_W32_PAIR 1
#else
#define RAGE_CASC_W32_PAIR 0
#endif

#if RAGE_CASC_W32_PAIR
// 128 B LDS total (4 Wave32s = 2 logical 64-lane pairs, separate slots avoid trailing barriers)
groupshared uint  gs_col[4];    // [pair*2 + half]: bit0=p1_col, bit1=p2_col
groupshared float gs_sh_ref[8]; // [pair*4 + half*2 + {p1_ref, p2_ref}]
groupshared uint  gs_sh_st[4];  // [pair*2 + half]: bit0=has_p1, bit1=var_p1, bit2=has_p2, bit3=var_p2
groupshared uint  gs_prb[4];    // [pair*2 + half]: bit0=p1_prb, bit1=p2_prb
groupshared float gs_dep[8];    // [pair*4 + half*2 + {d_min, d_max}]
groupshared uint  gs_flg[4];    // [pair*2 + half]: bit0=eval_b, bit1=used_pcss
#endif

SamplerState           g_samp_linear_wrap  : register(s0, space0);
SamplerState           g_samp_linear_clamp : register(s1, space0);
SamplerState           g_samp_point_clamp  : register(s2, space0);
SamplerComparisonState g_samp_cmp_clamp    : register(s3, space0);
SamplerState           g_samp_point_border : register(s4, space0);

// ----------------------------------------------------------------------------
// Math & bit-exact helpers
// ----------------------------------------------------------------------------
static inline float mul_safe(float a, float b)
{
    return (a == 0.0f) ? 0.0f : (a * b);
}

static inline float3 mul_safe3(float3 v, float s)
{
    return float3(mul_safe(v.x, s), mul_safe(v.y, s), mul_safe(v.z, s));
}

static inline float linearize_depth_exact(float z_scale, float z_b_minus1, float d_abs)
{
    // Prevent DXC fast-math from reassociating (z_b_minus1 + 1.0f) - d_abs into (1.0f - d_abs) + z_b_minus1
    // (catastrophic cancellation on reversed-Z when z_b_minus1 ~= -1.000015f).
    // Uses SGPR runtime zero mask instead of HLSL `precise` to preserve v_fma_f32 shader-wide.
    uint  zrt  = (asuint(z_b_minus1) == 0xFFFFFFFFu) ? 1u : 0u;
    float z_b1 = asfloat(asuint(z_b_minus1 + 1.0f) ^ zrt);
    return mul_safe(z_scale, rcp(z_b1 - d_abs));
}

static inline float3 normalize_safe(float3 v)
{
    float inv_len = rsqrt(dot(v, v));
    return mul_safe3(v, inv_len);
}

static inline float3 decode_oct_12x2(float3 enc)
{
    uint b0 = (uint)(enc.x * 255.0f);
    uint b1 = (uint)(enc.y * 255.0f);
    uint b2 = (uint)(enc.z * 255.0f);
    uint packed = (b2 << 16) | (b1 << 8) | b0;
    float fx = mad(0.000244200259f * (float)(packed & 4095u), 2.0f, -1.0f);
    float fy = mad(0.000244200259f * (float)((packed >> 12) & 4095u), 2.0f, -1.0f);
    float z  = (1.0f - abs(fx)) - abs(fy);
    float t  = saturate(-z);
    fx += (fx >= 0.0f) ? -t : t;
    fy += (fy >= 0.0f) ? -t : t;
    // Exact Oracle y -> x -> z dot order (5e9fce_ora_w64.ll L394..403)
    float rlen = rsqrt(mad(z, z, mad(fx, fx, fy * fy)));
    return float3(mul_safe(fx, rlen), mul_safe(fy, rlen), mul_safe(z, rlen));
}

// Branchless zero-memory bitmask LUT (exact for mat_id 0..31; eliminates 30-level branch ladder)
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

static inline float3 compute_geo_normal(
    uint   t0,
    uint   t1,
    uint2  pix,
    float4 vp,
    float3 p0)
{
    Texture2D<float4> tex_depth = ResourceDescriptorHeap[rage_table_view_slot(t0, 42u, RAGE_NULL_SRV_TEX2D)];
    ByteAddressBuffer b_y4      = rage_raw_srv(t1, 4u);

    int max_x = (int)(vp.x - 1.0f);
    int max_y = (int)(vp.y - 1.0f);
    int dx = ((float)(int)pix.x == (vp.x - 1.0f)) ? -1 : 1;
    int dy = ((float)(int)pix.y == (vp.y - 1.0f)) ? -1 : 1;
    float flip_sign = (dx != dy) ? -1.0f : 1.0f;

    int cx  = clamp((int)pix.x, 0, max_x);
    int cy  = clamp((int)pix.y, 0, max_y);
    int nbx = clamp((int)pix.x + dx, 0, max_x);
    int nby = clamp((int)pix.y + dy, 0, max_y);

    float raw_dx = tex_depth.Load(int3(nbx, cy, 0)).x;
    float raw_dy = tex_depth.Load(int3(cx, nby, 0)).x;

    float4 y4_8  = asfloat(b_y4.Load4(8u));
    float4 y4_24 = asfloat(b_y4.Load4(24u));
    float3 y4_40 = asfloat(b_y4.Load3(40u));

    float z_scale = y4_8.x;
    float z_bm1   = y4_8.y;
    float3 rx = float3(y4_8.z,  y4_24.y, y4_40.x);
    float3 ry = float3(y4_8.w,  y4_24.z, y4_40.y);
    float3 r0 = float3(y4_24.x, y4_24.w, y4_40.z);

    float uv_x = ((float)(int)pix.x + 0.5f) * vp.z;
    float uv_y = ((float)(int)pix.y + 0.5f) * vp.w;
    float ndc_x = mad(uv_x, 2.0f, -1.0f);
    float ndc_y = mad(uv_y, -2.0f, 1.0f);
    float ndc_x_nb = mad(vp.z, (float)dx * 2.0f, ndc_x);
    float ndc_y_nb = mad(vp.w, (float)(-dy) * 2.0f, ndc_y);

    float lin_zx = linearize_depth_exact(z_scale, z_bm1, abs(raw_dx));
    float lin_zy = linearize_depth_exact(z_scale, z_bm1, abs(raw_dy));

    // Prevent DXC fast-math from reordering r0 ahead of mad(rx, ndc_x, ry * ndc_y) (avoids ~167 ULP drift under 1000x ex/ey cancellation)
    uint  zrt_g = (asuint(z_bm1) == 0xFFFFFFFFu) ? 1u : 0u;
    float3 ray_x = r0 + asfloat(asuint(mad(rx, ndc_x_nb, ry * ndc_y))    ^ zrt_g);
    float3 ray_y = r0 + asfloat(asuint(mad(rx, ndc_x,    ry * ndc_y_nb)) ^ zrt_g);
    float3 ex = mad(ray_x, lin_zx, -p0);
    float3 ey = mad(ray_y, lin_zy, -p0);
    // Exact Oracle cross(ey, ex) FMad order + double normalization with y -> x -> z dot order
    // (5e9fce_ora_w64.ll L675..711; prevents 1-ULP v_rsq_f32 drift on grazing mat_id==5 edges)
    float cr_y = mad(ex.x, ey.z, -(ex.z * ey.x));
    float cr_x = mad(ex.z, ey.y, -(ex.y * ey.z));
    float cr_z = mad(ex.y, ey.x, -(ex.x * ey.y));
    float r1   = rsqrt(mad(cr_z, cr_z, mad(cr_x, cr_x, cr_y * cr_y)));
    float3 c2  = float3(
        asfloat(asuint(flip_sign * (r1 * cr_x)) ^ zrt_g),
        asfloat(asuint(flip_sign * (r1 * cr_y)) ^ zrt_g),
        asfloat(asuint(flip_sign * (r1 * cr_z)) ^ zrt_g));
    float r2   = rsqrt(mad(c2.z, c2.z, mad(c2.x, c2.x, c2.y * c2.y)));
    return float3(r2 * c2.x, r2 * c2.y, r2 * c2.z);
}

static inline void compute_unit_turn_sincos(float turn_frac, out float sin_a, out float cos_a)
{
    // Exact Oracle PI*(2*turn_frac)*(1/(2*PI)) range reduction (5e9fce_ora_w64.ll L1583..1602)
    float a2pi = 3.14159274f * (turn_frac + turn_frac);
    float t    = 0.159154937f * a2pi;
    float d    = mad(a2pi, 0.159154937f, -trunc(t));
    float r    = (d == 0.0f) ? d : (d - round(d));
    float ang  = r * 6.28318548f;
    sin_a = (abs(r) == 0.5f)  ? 0.0f : sin(ang);
    cos_a = (abs(r) == 0.25f) ? 0.0f : cos(ang);
}

static inline void compute_rt_sincos(float turn_v, out float sin_a, out float cos_a)
{
    // Exact Oracle direct half-turn reduction for RT filter (80fc24_ora_w64.ll L21662..21693)
    // Avoids PI*(1/2PI) round-trip so turn_v==0.5 yields exact r==0.25 -> cos_a==0.0f.
    float t   = turn_v * 0.5f;
    float d   = mad(turn_v, 0.5f, -trunc(t));
    float r   = (d == 0.0f) ? d : (d - round(d));
    float ang = r * 6.28318548f;
    sin_a = (abs(r) == 0.5f)  ? 0.0f : sin(ang);
    cos_a = (abs(r) == 0.25f) ? 0.0f : cos(ang);
}

static inline float3 decode_gbuffer_surface(
    uint  t0,
    uint  t1,
    uint2 pix,
    float4 vp,
    out float  out_lin_z,
    out float  out_rough,
    out float  out_slope_bias_term,
    out float  out_trans,
    out uint   out_mat_id,
    out uint   out_mat_flags,
    out uint   out_inst_id,
    out uint   out_stencil)
{
    Texture2D<float4> tex_g52   = ResourceDescriptorHeap[rage_table_view_slot(t0, 52u, RAGE_NULL_SRV_TEX2D)];
    Texture2D<float4> tex_g30   = ResourceDescriptorHeap[rage_table_view_slot(t0, 30u, RAGE_NULL_SRV_TEX2D)];
    Texture2D<float4> tex_g43   = ResourceDescriptorHeap[rage_table_view_slot(t0, 43u, RAGE_NULL_SRV_TEX2D)];
    Texture2D<float4> tex_depth = ResourceDescriptorHeap[rage_table_view_slot(t0, 42u, RAGE_NULL_SRV_TEX2D)];
    Texture2D<float4> tex_g34   = ResourceDescriptorHeap[rage_table_view_slot(t0, 34u, RAGE_NULL_SRV_TEX2D)];
    Texture2D<uint4>  tex_sten  = ResourceDescriptorHeap[rage_table_view_slot(t0, 25u, RAGE_NULL_SRV_TEX2D)];
    ByteAddressBuffer b_x10     = rage_raw_srv(t0, 10u);
    ByteAddressBuffer b_y4      = rage_raw_srv(t1, 4u);

    int3 p3 = int3((int)pix.x, (int)pix.y, 0);
    float4 g52   = tex_g52.Load(p3);
    float  g30_w = tex_g30.Load(p3).w;
    float4 g43   = tex_g43.Load(p3);
    float  raw_d = tex_depth.Load(p3).x;
    float4 g34   = tex_g34.Load(p3);
    uint   sten  = tex_sten.Load(p3).y;
    float  slope_scale = b_x10.Load<float>(308u);

    float3 N = decode_oct_12x2(g52.yzw);
    float  rough = 1.0f - g52.x;

    uint mat_id = ((uint)(g30_w * 255.0f)) & 31u;
    uint mat_flags = map_material_flags(mat_id);
    uint inst_id = (((uint)(g43.w * 255.0f)) << 8) | ((uint)(g43.z * 255.0f));

    float s_signed = mad(g43.x, 2.0f, -1.0f);
    float slope_bias_term = ((0.5f * slope_scale) * 5.75904179f) * (s_signed * abs(s_signed));

    float2 y4_8 = asfloat(b_y4.Load2(8u));
    float  lin_z0 = linearize_depth_exact(y4_8.x, y4_8.y, abs(raw_d));

    // Material flags refinement & coat / foliage normal adjustments
    float trans = g34.w;
    if ((mat_flags & 128u) == 0u)
    {
        if ((mat_flags & 9216u) == 0u)
        {
            if (((mat_flags & 5u) == 5u) ||
                ((mat_flags & 32769u) == 32769u) ||
                ((mat_flags & 3u) == 3u) ||
                ((mat_flags & 4097u) == 4097u))
            {
                trans = 0.0f;
            }
            else if (((mat_flags & 12u) == 12u) || ((mat_flags & 10u) == 10u))
            {
                trans = g34.w;
                if (g34.w > 0.0f) mat_flags |= 16u;
            }
            else if ((mat_flags & 32832u) == 32832u)
            {
                trans = 0.0f;
            }
            else if ((mat_flags & 4096u) != 0u)
            {
                if ((mat_flags & 131088u) == 131088u)
                    trans = (float)(((uint)(g34.w * 255.0f) >> 4) & 15u) * 0.0666666701f;
                else
                    trans = 0.0f;
            }
            else if ((mat_flags & 16u) != 0u)
            {
                if (mat_id == 27u)
                    trans = (float)(((uint)(g34.w * 255.0f) >> 4) & 15u) * 0.0666666701f;
                else
                    trans = g34.w;
            }
            else
            {
                if (((mat_flags & 16897u) == 0u) && (mat_flags != 0u) && (g34.w > 0.0f))
                {
                    trans = g34.w;
                    mat_flags |= 16u;
                }
                else
                {
                    trans = 0.0f;
                }
            }
        }
        else
        {
            // Foliage / hair / coat path (mat_flags & 9216 != 0)
            Texture2D<float4> tex_g36 = ResourceDescriptorHeap[rage_table_view_slot(t0, 36u, RAGE_NULL_SRV_TEX2D)];
            Texture2D<float4> tex_g58 = ResourceDescriptorHeap[rage_table_view_slot(t0, 58u, RAGE_NULL_SRV_TEX2D)];
            Buffer<uint>      buf_x5  = ResourceDescriptorHeap[rage_table_view_slot(t0, 5u,  RAGE_NULL_SRV_TYPED_UINT)];

            float4 g36 = tex_g36.Load(p3);
            float4 g58 = tex_g58.Load(p3);

            uint lin_px = (uint)((float)pix.y * vp.x + (float)pix.x);
            bool in_x5 = (buf_x5[lin_px >> 5] & (1u << (lin_px & 31u))) != 0u;

            float3 N_coat = decode_oct_12x2(g36.xyz);
            float  coat_w = 1.0f - g36.w;
            float3 N_blend_src = N_coat;
            float  blend_w_final = 0.0f;
            uint   apply_coat = 0u;

            if ((mat_flags & 8192u) == 0u)
            {
                trans = 0.0f;
                if ((mat_flags & 1024u) != 0u)
                {
                    uint g43_bit6 = ((uint)(g43.x * 255.0f) >> 6) & 1u;
                    uint g58_x = (uint)(g58.x * 255.0f);
                    uint g58_y = (uint)(g58.y * 255.0f);
                    uint fidx = ((g58_y << 8) & 1792u) | g58_x;
                    float fol_blend = ((g58_y & 8u) == 0u) ? g58.z : 0.0f;

                    float3 T_vec = float3(1.0f, 0.0f, 0.0f);
                    float3 B_vec = float3(0.0f, 1.0f, 0.0f);
                    float3 N_ref = float3(0.0f, 0.0f, 1.0f);
                    float3 N_det = N;

                    if (fidx != 2047u)
                    {
                        ByteAddressBuffer b_x15 = rage_raw_srv(t0, 15u);
                        uint off15 = fidx << 5;
                        float3 T_raw = asfloat(b_x15.Load3(off15));
                        N_ref = asfloat(b_x15.Load3(off15 + 12u));
                        T_vec = normalize_safe(T_raw - N_ref * dot(T_raw, N_ref));
                        B_vec = normalize_safe(cross(T_raw, N_ref));

                        if (g58.z < 1.0f)
                        {
                            RageCBV b_x66 = rage_cbv(t0, 66u);
                            Texture2D<float4> tex_fol = ResourceDescriptorHeap[rage_table_view_slot(t0, 22u, RAGE_NULL_SRV_TEX2D)];
                            float2 p56 = asfloat(b_x66.Load2(56u));
                            float2 dn = (tex_fol.SampleLevel(g_samp_linear_wrap, g34.yz * p56.y, 0.0f).xy * 2.0f - 1.0f) * p56.x;
                            float3 delta = mul_safe3(B_vec, dn.y) + T_vec * dn.x;
                            N_det = normalize_safe(N + delta * (1.0f - g58.z));
                        }
                    }

                    N_blend_src = normalize_safe(N_det + (N_coat - N_det) * coat_w);

                    if ((fidx != 2047u) && (fol_blend > 0.0196078438f))
                    {
                        RageCBV b_x66 = rage_cbv(t0, 66u);
                        float3 p80 = asfloat(b_x66.Load3(80u));
                        float  r64 = b_x66.Load<float>(64u);
                        float2 uv2 = g34.yz * 2.0f - 1.0f;
                        float3 dir_tb = T_vec * uv2.x + B_vec * uv2.y;
                        float  inv_tb = rsqrt(dot(dir_tb, dir_tb));
                        float  e = exp2(mul_safe(p80.z, log2(saturate(p80.x * length(uv2)))));
                        float3 diff_v = (-dir_tb) * inv_tb - N_ref;
                        float3 scaled_d = mul_safe3(diff_v, p80.y);
                        float3 v_mid = (N_ref + diff_v * p80.y) - e * scaled_d;
                        float  inv_vm = rsqrt(dot(v_mid, v_mid));
                        N = normalize_safe(N + (v_mid * inv_vm - N) * fol_blend);
                        rough = r64;
                        mat_flags |= 2053u;
                    }
                    else
                    {
                        mat_flags |= 1u;
                    }

                    slope_bias_term = 0.0f;
                    apply_coat = g43_bit6;
                    blend_w_final = coat_w;
                }
            }
            else
            {
                float w_use = in_x5 ? coat_w : 0.0f;
                if (in_x5)
                {
                    N_blend_src = normalize_safe(N + (N_coat - N) * w_use);
                    blend_w_final = coat_w;
                }
                else
                {
                    N_blend_src = N_coat;
                    blend_w_final = 0.0f;
                }
                uint g58_bit7 = ((uint)(g58.x * 255.0f)) & 128u;
                apply_coat = ((g58_bit7 != 0u) || in_x5) ? (((uint)(g43.x * 255.0f) >> 6) & 1u) : 0u;
                mat_flags |= 16u;
                slope_bias_term = 0.0f;
                trans = g58.w;
            }

            if ((apply_coat != 0u) && (((mat_flags & 1024u) != 0u) || in_x5))
            {
                N = normalize_safe(N + (N_blend_src - N) * blend_w_final);
            }
        }
    }

    out_lin_z           = lin_z0;
    out_rough           = rough;
    out_slope_bias_term = slope_bias_term;
    out_trans           = trans;
    out_mat_id          = mat_id;
    out_mat_flags       = mat_flags;
    out_inst_id         = inst_id;
    out_stencil         = sten;
    return N;
}

// ----------------------------------------------------------------------------
// PPPC Interior Portal Frustum Clip Test (USE_PPPC == 1)
// ----------------------------------------------------------------------------
#if USE_PPPC == 1
static inline bool test_portal_volume(ByteAddressBuffer b_y3, uint vol_idx, float3 wp)
{
    // Manually unrolled 4 frustum planes without [unroll]+early-return so DXC's
    // LoopUnrollPass/StructurizeCFG cannot synthesize a closed phi-i1 infinite trap loop.
    // Preserves exact Oracle `fcmp ule 0.0, dot(pl.xyz, wp) + pl.w` semantics (NaN-safe).
    uint base_off = vol_idx << 6;
    float4 p0 = asfloat(b_y3.Load4(base_off));
    if (dot(p0.xyz, wp) + p0.w < 0.0f) return false;
    float4 p1 = asfloat(b_y3.Load4(base_off + 16u));
    if (dot(p1.xyz, wp) + p1.w < 0.0f) return false;
    float4 p2 = asfloat(b_y3.Load4(base_off + 32u));
    if (dot(p2.xyz, wp) + p2.w < 0.0f) return false;
    float4 p3 = asfloat(b_y3.Load4(base_off + 48u));
    return !(dot(p3.xyz, wp) + p3.w < 0.0f);
}

static inline bool test_pppc_interior(
    uint t1,
    uint tile_flags,
    uint y6_word,
    uint portal_word,
    float3 world_pos)
{
    ByteAddressBuffer b_y3 = rage_raw_srv(t1, 3u);
    if ((tile_flags & 4096u) != 0u)
    {
        if (portal_word == 0u) return false;
        uint total_vols = (y6_word >> 5) & 511u;
        uint bucket_sz  = (total_vols + 31u) >> 5;
        uint mask = portal_word;
        [loop]
        while (mask != 0u)
        {
            uint bit = firstbitlow(mask);
            uint v_start = bit * bucket_sz;
            uint v_end   = min(v_start + bucket_sz, total_vols);
            [loop]
            for (uint v = v_start; v < v_end; ++v)
            {
                if (test_portal_volume(b_y3, v, world_pos))
                    return true;
            }
            mask ^= (1u << (bit & 31u));
        }
        return false;
    }
    else
    {
        // Manually unrolled 4 packed byte portal indices (0xFF terminator) to produce a
        // straight-line CFG identical to Oracle and prevent DXC nested-[unroll]+return bugs.
        uint idx0 = portal_word & 255u;
        if (idx0 == 255u) return false;
        if (test_portal_volume(b_y3, idx0, world_pos)) return true;

        uint idx1 = (portal_word >> 8) & 255u;
        if (idx1 == 255u) return false;
        if (test_portal_volume(b_y3, idx1, world_pos)) return true;

        uint idx2 = (portal_word >> 16) & 255u;
        if (idx2 == 255u) return false;
        if (test_portal_volume(b_y3, idx2, world_pos)) return true;

        uint idx3 = (portal_word >> 24) & 255u;
        if (idx3 == 255u) return false;
        return test_portal_volume(b_y3, idx3, world_pos);
    }
}
#endif

// ----------------------------------------------------------------------------
// Volumetric Cloud Shadow + Atmospheric Softness Attenuation
// ----------------------------------------------------------------------------
static inline float eval_cloud_shadow(uint t0, uint t1, uint tile_flags, float3 world_pos)
{
    if ((tile_flags & 8u) == 0u) return 1.0f;

    ByteAddressBuffer b_x9 = rage_raw_srv(t0, 9u);
    RageCBV b_y7 = rage_cbv(t1, 7u);
    float2 cloud_fb = asfloat(b_x9.Load2(580u));
    float4 r0 = asfloat(b_y7.Load4(528u));
    float4 r1 = asfloat(b_y7.Load4(544u));
    float4 r2 = asfloat(b_y7.Load4(560u));

    float u = dot(r0.xyz, world_pos) + r0.w;
    float v = dot(r1.xyz, world_pos) + r1.w;
    float z = dot(r2.xyz, world_pos) + r2.w;

    float nu = u * 2.0f - 1.0f;
    float nv = v * 2.0f - 1.0f;

    float3 s39 = float3(0.0f, 0.0f, 0.0f);
    float edge_fade = 1.0f;
    if (abs(nu) <= 1.0f && abs(nv) <= 1.0f)
    {
        Texture2D<float4> tex_cloud = ResourceDescriptorHeap[rage_table_view_slot(t0, 39u, RAGE_NULL_SRV_TEX2D)];
        s39 = tex_cloud.SampleLevel(g_samp_linear_clamp, float2(u, v), 1.0f).xyz;
        edge_fade = saturate((max(abs(nu), abs(nv)) - 0.899999976f) * 10.0f);
    }

    float od = min(s39.z, max(0.0f, s39.y * z - s39.x));
    float tr = saturate(exp2(-1.44269502f * od) + cloud_fb.y);
    return tr + (cloud_fb.x - tr) * edge_fade;
}

static inline float eval_atmo_softness(
    uint t0,
    uint t1,
    float3 world_pos,
    float  sun_z_dir,
    float  base_softness)
{
    RageCBV b_y8  = rage_cbv(t1, 8u);
    RageCBV b_x67 = rage_cbv(t0, 67u);
    float3 origin = asfloat(b_y8.Load3(192u));
    uint   flags  = b_x67.Load(1852u);
    float4 d1856  = asfloat(b_x67.Load4(1856u));

    float rel_z = world_pos.z - origin.z;
    if (((flags & 3u) == 0u) || !(rel_z < d1856.w))
        return base_softness;

    float3 c_a = asfloat(b_x67.Load3(1840u));
    float3 c_b = d1856.xyz;

    if ((flags & 8u) != 0u)
    {
        RageCBV b_x69 = rage_cbv(t0, 69u);
        float4 p0 = asfloat(b_x69.Load4(0u));
        float4 p1 = asfloat(b_x69.Load4(16u));

        float rx = world_pos.x - origin.x;
        float ry = world_pos.y - origin.y;
        float ax = saturate(mul_safe(abs((rx - 0.5f * p1.z) - p1.x), rcp(p1.z * 0.5f)));
        float ay = saturate(mul_safe(abs((ry - 0.5f * p1.w) - p1.y), rcp(p1.w * 0.5f)));
        float t  = saturate((max(ax, ay) - 0.800000012f) * 5.00000048f);
        float w  = t * t * (3.0f - 2.0f * t);

        float2 uv1 = float2(mul_safe(rx - p1.x, rcp(p1.z)), 1.0f - (ry - p1.y) * rcp(p1.w));
        float2 uv0 = float2(mul_safe(rx - p0.x, rcp(p0.z)), 1.0f - (ry - p0.y) * rcp(p0.w));

        Texture2D<float4> tex38 = ResourceDescriptorHeap[rage_table_view_slot(t0, 38u, RAGE_NULL_SRV_TEX2D)];
        Texture2D<float4> tex28 = ResourceDescriptorHeap[rage_table_view_slot(t0, 28u, RAGE_NULL_SRV_TEX2D)];
        Texture2D<float4> tex57 = ResourceDescriptorHeap[rage_table_view_slot(t0, 57u, RAGE_NULL_SRV_TEX2D)];
        Texture2D<float4> tex26 = ResourceDescriptorHeap[rage_table_view_slot(t0, 26u, RAGE_NULL_SRV_TEX2D)];

        float4 m0 = lerp(tex38.SampleLevel(g_samp_linear_clamp, uv1, 0.0f),
                         tex28.SampleLevel(g_samp_linear_clamp, uv0, 0.0f), w);
        float4 m1 = lerp(tex57.SampleLevel(g_samp_linear_clamp, uv1, 0.0f),
                         tex26.SampleLevel(g_samp_linear_clamp, uv0, 0.0f), w);

        c_a = m0.xyz * m0.w;
        c_b = m1.xyz * m1.w;
    }

    if ((flags & 40u) == 40u)
    {
        c_a *= asfloat(b_x67.Load3(1840u));
        c_b *= d1856.xyz;
    }

    if ((flags & 16u) != 0u)
    {
        float4 o0 = asfloat(b_x67.Load4(1792u));
        float3 o1 = asfloat(b_x67.Load3(1808u));
        c_a = lerp(c_a, o0.xyz, o0.w);
        c_b = lerp(c_b, o1.xyz, o0.w);
    }

    float3 cm = max(c_a, c_b);
    float sum_c = cm.x + cm.y + cm.z;
    float denom = max(9.99999975e-05f, -sun_z_dir);
    float dist_h = max(0.0f, (d1856.w - rel_z) * rcp(denom));
    float atmo_scale = rage_cbv(t1, 7u).Load<float>(76u);
    float att = 1.0f - exp2((-1.44269502f * sum_c) * dist_h * atmo_scale);
    return max(base_softness, att);
}

// ----------------------------------------------------------------------------
// PCSS Kernel Tables (12-tap spiral, 8-tap CB spiral, 6-tap Alpha color spiral)
// ----------------------------------------------------------------------------
static const float kPcss12R[12] = {
    0.0441941731f, 0.0950907245f, 0.157517999f,  0.229639664f,
    0.310293138f,  0.398655891f,  0.494105875f,  0.596151292f,
    0.704390585f,  0.818487585f,  0.938155591f,  1.06314647f
};
static const float kPcss12W[12] = {
    0.955805838f,  0.904909253f,  0.842481971f,  0.770360351f,
    0.689706862f,  0.601344109f,  0.505894125f,  0.403848708f,
    0.295609415f,  0.181512415f,  0.0618444085f, -0.063146472f
};
static const float kPcss12Cos[12] = {
    0.258819073f, -0.70710665f,   0.965925813f, -0.965925694f,
    0.707106829f, -0.258819491f, -0.258817255f,  0.707106531f,
   -0.965925634f,  0.965926647f, -0.707107961f,  0.258819222f
};
static const float kPcss12Sin[12] = {
   -0.965925813f,  0.707106888f, -0.258819163f, -0.258819431f,
    0.707106769f, -0.965925694f,  0.96592629f,  -0.707107067f,
    0.258819818f,  0.258816004f, -0.707105637f,  0.965925753f
};
static const float kPcss12Cdf[13] = {
    9.765625e-04f,  0.00195312488f, 0.00904224627f, 0.0248119198f,
    0.052734375f,   0.0962818339f,  0.158926517f,   0.24414061f,
    0.35539636f,    0.49616611f,    0.669921935f,   0.880135894f,
    1.13028038f
};

static const float kPcss8R[8] = {
    0.0811898857f, 0.174692824f, 0.28937906f, 0.421875f,
    0.570044875f,  0.732377589f, 0.90773046f, 1.09519994f
};
static const float kPcss8W[8] = {
    0.918810129f,  0.82530719f,  0.71062094f, 0.578125f,
    0.429955125f,  0.267622411f, 0.0922695398f, -0.0951999426f
};
static const float kPcss8Cos[8] = {
    0.382683426f, -0.923879504f, 0.923879743f, -0.382683903f,
   -0.382683843f,  0.923879325f, -0.923879743f, 0.382683903f
};
static const float kPcss8Sin[8] = {
   -0.923879504f,  0.382683426f, 0.382682979f, -0.923879325f,
    0.923879385f, -0.382683903f, -0.382682949f, 0.923879325f
};
static const float kPcss8Cdf[9] = {
    9.765625e-04f, 0.00659179734f, 0.0305175837f, 0.0837402418f,
    0.177978516f,  0.324951172f,   0.536376953f,  0.823974609f,
    1.19946289f
};

#if USE_ALPHA == 1
static const float kColor6R[6] = {
    0.125f, 0.268957138f, 0.445528179f, 0.649519026f, 0.877641559f, 1.1275692f
};
static const float kColor6Cos[6] = {
   -0.866025388f, -3.37766238e-07f, 0.866025269f,
    0.866025031f,  5.9624405e-08f, -0.866024971f
};
static const float kColor6Sin[6] = {
   -0.50000006f, -1.0f, -0.500000238f,
    0.500000715f, 1.0f,  0.500000775f
};
static const float kColor6Cdf[7] = {
    9.765625e-04f, 0.015625f, 0.0723379403f, 0.198495358f,
    0.42187497f,   0.770254731f, 1.27141225f
};
#endif

static inline float eval_pcf3(
    Texture2D<float4> tex_sh,
    float2 uv,
    float  z_ref,
    float2 texel,
    float  sin_a,
    float  cos_a,
    out float  out_sum)
{
    // Exact Oracle eval_pcf3 FMad order (5e9fce_ora_w64.ll L2431..2466)
    float tx2  = texel.x + texel.x;
    float ty2  = (0.25f * texel.y) + (0.25f * texel.y);
    float s_ty = sin_a * ty2;
    float c_ty = cos_a * ty2;
    float c_tx = tx2 * cos_a;
    float s_tx = tx2 * sin_a;
    float2 uv0 = float2(mad(sin_a, tx2, uv.x),  mad(cos_a, ty2, uv.y));
    float2 uv1 = float2(mad(-c_tx, 0.5f, uv.x), mad(0.5f, s_ty, uv.y));
    float2 uv2 = float2(mad(0.25f, s_tx, uv.x), mad(0.25f, -c_ty, uv.y));
    float s0 = tex_sh.SampleCmpLevelZero(g_samp_cmp_clamp, uv0, z_ref);
    float s1 = tex_sh.SampleCmpLevelZero(g_samp_cmp_clamp, uv1, z_ref);
    float s2 = tex_sh.SampleCmpLevelZero(g_samp_cmp_clamp, uv2, z_ref);
    out_sum = s0 + s1 + s2;
    return out_sum * 0.333333343f;
}

static inline float eval_pcss_12tap(
    Texture2D<float4> tex_sh,
    float2 uv,
    float  z_ref,
    float  texel_x,
    float  ty_quarter,
    float  filter_rad,
    float  blocker_scale,
    float  const_bias,
    float  pen_mask,
    float  sin_a,
    float  cos_a,
    bool   ndotl_pos,
    float  pcf3_sum,
    float  pcf3_avg)
{
    float s_rad = filter_rad * sin_a;
    float c_rad = filter_rad * cos_a;
    float sx = texel_x    * s_rad;
    float cx = texel_x    * c_rad;
    float sy = ty_quarter * s_rad;
    float cy = ty_quarter * c_rad;

    float z_bias_slope = filter_rad * ((pen_mask * 0.5f + 0.5f) * 2.0f) * const_bias;

    float w_sum = 0.0f;
    float d_sum = 0.0f;
    uint  hit_mask = 0u;

    [unroll]
    for (uint k = 0u; k < 12u; ++k)
    {
        float dx = kPcss12Cos[k] * cx + kPcss12Sin[k] * sx;
        float dy = kPcss12Cos[k] * sy - kPcss12Sin[k] * cy;
        float2 tuv = uv + kPcss12R[k] * float2(dx, dy);
        float d = tex_sh.SampleLevel(g_samp_point_clamp, tuv, 0.0f).x;
        float z_cmp = z_ref - kPcss12R[k] * z_bias_slope;
        if (d < z_cmp)
        {
            hit_mask |= (1u << k);
            w_sum += kPcss12W[k];
            d_sum += kPcss12W[k] * d;
        }
    }

    float penumbra = 0.0f;
    if (w_sum != 0.0f)
    {
        float avg_b = d_sum * rcp(max(9.99999975e-06f, w_sum));
        penumbra = (z_ref - avg_b) * blocker_scale;
    }

    float p = max(0.03125f, saturate(mul_safe(penumbra, rcp(filter_rad))));
    float p2 = p * p;
    float smooth_w = saturate(3.0f * p) * pen_mask;

    float acc = ndotl_pos ? 9.765625e-04f : (0.000325520843f * pcf3_sum);
    [unroll]
    for (uint k = 0u; k < 12u; ++k)
    {
        float seg = saturate(min(kPcss12Cdf[k + 1u], p2) - kPcss12Cdf[k]);
        if ((hit_mask & (1u << k)) == 0u)
            acc += seg;
    }

    float lit = mul_safe(acc, rcp(p2));
    float base = ndotl_pos ? mul_safe(lit, pcf3_avg) : lit;
    float sq = base * base;
    float sc = sq * (3.0f - 2.0f * base);
    return sq + smooth_w * (sc - sq);
}

static inline float eval_pcss_8tap(
    Texture2D<float4> tex_sh,
    float2 uv,
    float  z_ref,
    float  texel_x,
    float  ty_quarter,
    float  filter_rad,
    float  blocker_scale,
    float  const_bias,
    float  pen_mask,
    float  sin_a,
    float  cos_a,
    bool   ndotl_pos,
    float  pcf3_sum,
    float  pcf3_avg)
{
    float s_rad = filter_rad * sin_a;
    float c_rad = filter_rad * cos_a;
    float sx = texel_x    * s_rad;
    float cx = texel_x    * c_rad;
    float sy = ty_quarter * s_rad;
    float cy = ty_quarter * c_rad;

    float z_bias_slope = filter_rad * ((pen_mask * 0.5f + 0.5f) * 2.0f) * const_bias;

    float w_sum = 0.0f;
    float d_sum = 0.0f;
    uint  hit_mask = 0u;

    [unroll]
    for (uint k = 0u; k < 8u; ++k)
    {
        float dx = kPcss8Cos[k] * cx + kPcss8Sin[k] * sx;
        float dy = kPcss8Cos[k] * sy - kPcss8Sin[k] * cy;
        float2 tuv = uv + kPcss8R[k] * float2(dx, dy);
        float d = tex_sh.SampleLevel(g_samp_point_clamp, tuv, 0.0f).x;
        float z_cmp = z_ref - kPcss8R[k] * z_bias_slope;
        if (d < z_cmp)
        {
            hit_mask |= (1u << k);
            w_sum += kPcss8W[k];
            d_sum += kPcss8W[k] * d;
        }
    }

    float penumbra = 0.0f;
    if (w_sum != 0.0f)
    {
        float avg_b = d_sum * rcp(max(9.99999975e-06f, w_sum));
        penumbra = (z_ref - avg_b) * blocker_scale;
    }

    float p = max(0.03125f, saturate(mul_safe(penumbra, rcp(filter_rad))));
    float p2 = p * p;
    float smooth_w = saturate(3.0f * p) * pen_mask;

    float acc = ndotl_pos ? 9.765625e-04f : (0.000325520843f * pcf3_sum);
    [unroll]
    for (uint k = 0u; k < 8u; ++k)
    {
        float seg = saturate(min(kPcss8Cdf[k + 1u], p2) - kPcss8Cdf[k]);
        if ((hit_mask & (1u << k)) == 0u)
            acc += seg;
    }

    float lit = mul_safe(acc, rcp(p2));
    float base = ndotl_pos ? mul_safe(lit, pcf3_avg) : lit;
    float sq = base * base;
    float sc = sq * (3.0f - 2.0f * base);
    return sq + smooth_w * (sc - sq);
}

#if USE_ALPHA == 1
static inline void load_pcss12_pair(
    uint step,
    out float r0, out float w0, out float c0, out float s0,
    out float r1, out float w1, out float c1, out float s1)
{
    switch (step)
    {
        case 0u:
            r0 = kPcss12R[0];  w0 = kPcss12W[0];  c0 = kPcss12Cos[0];  s0 = kPcss12Sin[0];
            r1 = kPcss12R[1];  w1 = kPcss12W[1];  c1 = kPcss12Cos[1];  s1 = kPcss12Sin[1];
            break;
        case 1u:
            r0 = kPcss12R[2];  w0 = kPcss12W[2];  c0 = kPcss12Cos[2];  s0 = kPcss12Sin[2];
            r1 = kPcss12R[3];  w1 = kPcss12W[3];  c1 = kPcss12Cos[3];  s1 = kPcss12Sin[3];
            break;
        case 2u:
            r0 = kPcss12R[4];  w0 = kPcss12W[4];  c0 = kPcss12Cos[4];  s0 = kPcss12Sin[4];
            r1 = kPcss12R[5];  w1 = kPcss12W[5];  c1 = kPcss12Cos[5];  s1 = kPcss12Sin[5];
            break;
        case 3u:
            r0 = kPcss12R[6];  w0 = kPcss12W[6];  c0 = kPcss12Cos[6];  s0 = kPcss12Sin[6];
            r1 = kPcss12R[7];  w1 = kPcss12W[7];  c1 = kPcss12Cos[7];  s1 = kPcss12Sin[7];
            break;
        case 4u:
            r0 = kPcss12R[8];  w0 = kPcss12W[8];  c0 = kPcss12Cos[8];  s0 = kPcss12Sin[8];
            r1 = kPcss12R[9];  w1 = kPcss12W[9];  c1 = kPcss12Cos[9];  s1 = kPcss12Sin[9];
            break;
        default:
            r0 = kPcss12R[10]; w0 = kPcss12W[10]; c0 = kPcss12Cos[10]; s0 = kPcss12Sin[10];
            r1 = kPcss12R[11]; w1 = kPcss12W[11]; c1 = kPcss12Cos[11]; s1 = kPcss12Sin[11];
            break;
    }
}

static inline float eval_pcss_12tap_alpha_color(
    Texture2D<float4> tex_sh,
    Texture2D<float4> tex_cdepth,
    Texture2D<float4> tex_color,
    float2 uv,
    float  z_ref,
    float  texel_x,
    float  texel_y,
    float  ty_quarter,
    float  filter_rad,
    float  blocker_scale,
    float  const_bias,
    float  pen_mask,
    float  sin_a,
    float  cos_a,
    bool   ndotl_pos,
    float  pcf3_sum,
    float  pcf3_avg,
    uint   n_pairs,
    out float3 out_rgb)
{
    float s_rad = filter_rad * sin_a;
    float c_rad = filter_rad * cos_a;
    float sx = texel_x    * s_rad;
    float cx = texel_x    * c_rad;
    float sy = ty_quarter * s_rad;
    float cy = ty_quarter * c_rad;

    float z_bias_slope = filter_rad * ((pen_mask * 0.5f + 0.5f) * 2.0f) * const_bias;

    // 6x2 SGPR-uniform loop keeps 4 in-flight texture samples (vs 25 unrolled) with 0 .rodata / 0 scratch;
    // pack hit_mask (bits 0..11) + chit_mask (bits 16..21) into 1 uint to hit <=64 VGPRs (8 waves/SIMD) on c50e
    float w_sum = 0.0f,  d_sum = 0.0f;
    float cw_sum = 0.0f, cd_sum = 0.0f;
    uint  hit_masks = 0u;

    [loop]
    for (uint step = 0u; step < n_pairs; ++step)
    {
        float r0, w0, c0, s0, r1, w1, c1, s1;
        load_pcss12_pair(step, r0, w0, c0, s0, r1, w1, c1, s1);

        float2 tuv0 = uv + r0 * float2(c0 * cx + s0 * sx, c0 * sy - s0 * cy);
        float2 tuv1 = uv + r1 * float2(c1 * cx + s1 * sx, c1 * sy - s1 * cy);
        float d0  = tex_sh.SampleLevel(g_samp_point_clamp, tuv0, 0.0f).x;
        float cd0 = tex_cdepth.SampleLevel(g_samp_point_clamp, tuv0, 0.0f).x;
        float d1  = tex_sh.SampleLevel(g_samp_point_clamp, tuv1, 0.0f).x;
        float cd1 = tex_cdepth.SampleLevel(g_samp_point_clamp, tuv1, 0.0f).x;

        uint k0 = step << 1;
        float z_cmp0 = z_ref - r0 * z_bias_slope;
        if (d0 < z_cmp0)
        {
            hit_masks |= (1u << k0);
            w_sum += w0;
            d_sum += w0 * d0;
        }
        if (cd0 < z_cmp0)
        {
            if (k0 < 6u) hit_masks |= (65536u << k0);
            cw_sum += w0;
            cd_sum += w0 * cd0;
        }

        uint k1 = k0 | 1u;
        float z_cmp1 = z_ref - r1 * z_bias_slope;
        if (d1 < z_cmp1)
        {
            hit_masks |= (1u << k1);
            w_sum += w1;
            d_sum += w1 * d1;
        }
        if (cd1 < z_cmp1)
        {
            if (k1 < 6u) hit_masks |= (65536u << k1);
            cw_sum += w1;
            cd_sum += w1 * cd1;
        }
    }

    float cd_center = tex_cdepth.SampleLevel(g_samp_point_clamp, uv, 0.0f).x;

    float inv_frad = rcp(filter_rad);
    float penumbra = 0.0f;
    if (w_sum != 0.0f)
        penumbra = (z_ref - d_sum * rcp(max(9.99999975e-06f, w_sum))) * blocker_scale;

    float p = max(0.03125f, saturate(mul_safe(penumbra, inv_frad)));
    float p2 = p * p;

    float acc = ndotl_pos ? 9.765625e-04f : (0.000325520843f * pcf3_sum);
    [unroll]
    for (uint k = 0u; k < 12u; ++k)
    {
        float seg = saturate(min(kPcss12Cdf[k + 1u], p2) - kPcss12Cdf[k]);
        if ((hit_masks & (1u << k)) == 0u)
            acc += seg;
    }

    float lit = mul_safe(acc, rcp(p2));
    float base = ndotl_pos ? mul_safe(lit, pcf3_avg) : lit;
    float sq = base * base;
    float sc = sq * (3.0f - 2.0f * base);
    float sh_out = sq + (saturate(3.0f * p) * pen_mask) * (sc - sq);

    // Recompute pcf_uv0/1/2 locally here to free 6 VGPRs across the tap loop above
    float3 c_center = float3(1.0f, 1.0f, 1.0f);
    if (cd_center < z_ref)
    {
        float2 pcf_uv0 = float2(uv.x + texel_x * (2.0f * sin_a),  uv.y + texel_y * (0.5f * cos_a));
        float2 pcf_uv1 = float2(uv.x + texel_x * (-cos_a),        uv.y + texel_y * (0.25f * sin_a));
        float2 pcf_uv2 = float2(uv.x + texel_x * (0.5f * sin_a),  uv.y + texel_y * (-0.125f * cos_a));
        float3 c0 = tex_color.SampleLevel(g_samp_linear_clamp, pcf_uv0, z_ref).xyz;
        float3 c1 = tex_color.SampleLevel(g_samp_linear_clamp, pcf_uv1, z_ref).xyz;
        float3 c2 = tex_color.SampleLevel(g_samp_linear_clamp, pcf_uv2, z_ref).xyz;
        c_center = 1.0f + ((c0 + c1 + c2) * 0.333333343f - 1.0f) * pcf3_avg;
    }

    float c_pen = 0.0f;
    if (cw_sum != 0.0f)
        c_pen = (z_ref - cd_sum * rcp(max(9.99999975e-06f, cw_sum))) * blocker_scale;

    float cp = max(0.03125f, saturate(mul_safe(c_pen, inv_frad)));
    float cp2 = cp * cp;

    float3 c_acc = c_center * 9.765625e-04f;
    [unroll]
    for (uint j = 0u; j < 6u; ++j)
    {
        float dx = kColor6Cos[j] * cx + kColor6Sin[j] * sx;
        float dy = kColor6Cos[j] * sy - kColor6Sin[j] * cy;
        float2 cuv = uv + kColor6R[j] * float2(dx, dy);
        float3 cs = tex_color.SampleLevel(g_samp_point_clamp, cuv, 0.0f).xyz;
        float seg = saturate(min(kColor6Cdf[j + 1u], cp2) - kColor6Cdf[j]);
        bool hit = ((hit_masks & (65536u << j)) != 0u);
        c_acc += hit ? (cs * seg) : float3(seg, seg, seg);
    }

    float inv_cp2 = rcp(cp2);
    out_rgb = mul_safe3(c_acc, inv_cp2);
    return sh_out;
}
#endif

// ----------------------------------------------------------------------------
// Half-res / Full-res RT / Prepass Shadow Filter (t0[55], t0[53])
// ----------------------------------------------------------------------------
static inline float eval_rt_shadow(
    uint  t0,
    uint2 pix,
    uint  frame_idx,
    bool  full_res_rt,
    bool  ignore_fade,
    float fade_1m,
    float lin_z_sel)
{
    Texture2D<uint> tex_rt = ResourceDescriptorHeap[rage_table_view_slot(t0, 55u, RAGE_NULL_SRV_TEX2D)];
    float fade_add = ignore_fade ? 0.0f : fade_1m;

    if (full_res_rt)
    {
        uint v = tex_rt.Load(int3((int)pix.x, (int)pix.y, 0)) & 255u;
        float f = (float)v * 0.00392156886f;
        return saturate(f * f + fade_add);
    }

    ByteAddressBuffer b_x10 = rage_raw_srv(t0, 10u);
    Texture2D<float4> tex_hd = ResourceDescriptorHeap[rage_table_view_slot(t0, 53u, RAGE_NULL_SRV_TEX2D)];

    uint2 joff = b_x10.Load2(1532u);
    uint2 jp = pix + joff;
    float fx = (float)jp.x * 0.333333343f;
    float fy = (float)jp.y * 0.333333343f;
    float rx = frac(fx);
    float ry = frac(fy);
    int idx9 = (int)((frame_idx + (uint)(int)(ry * 9.0f + rx * 3.0f)) % 9u);

    float turn_v = 0.9f;
    if (idx9 != 0)
    {
        uint nib = (407331666u >> (((uint)idx9 * 4u + 28u) & 28u)) & 15u;
        turn_v = (float)nib * 0.100000001f;
    }

    float s_a, c_a;
    compute_rt_sincos(turn_v, s_a, c_a);

    float pxf = (float)pix.x;
    float pyf = (float)pix.y;
    uint x_m = ((uint)(pxf - 1.04999995f * c_a)) >> 1;
    uint x_p = ((uint)(pxf + 1.04999995f * c_a)) >> 1;
    uint x_s = ((uint)(pxf + 1.04999995f * s_a)) >> 1;
    uint y_c = ((uint)(pyf + 1.04999995f * c_a)) >> 1;
    uint y_p = ((uint)(pyf + 1.04999995f * s_a)) >> 1;
    uint y_m = ((uint)(pyf - 1.04999995f * s_a)) >> 1;

    int3 c0 = int3((int)x_m, (int)y_p, 0);
    int3 c1 = int3((int)x_s, (int)y_c, 0);
    int3 c2 = int3((int)x_p, (int)y_m, 0);
    int3 c3 = int3((int)x_m, (int)y_m, 0);

    float d0 = abs(tex_hd.Load(c0).x);
    float d1 = abs(tex_hd.Load(c1).x);
    float d2 = abs(tex_hd.Load(c2).x);
    float d3 = abs(tex_hd.Load(c3).x);

    uint r0 = tex_rt.Load(c0);
    uint r1 = tex_rt.Load(c1);
    uint r2 = tex_rt.Load(c2);
    uint r3 = tex_rt.Load(c3);
    uint rc = tex_rt.Load(int3((int)(pix.x >> 1), (int)(pix.y >> 1), 0));

    float lz = abs(lin_z_sel);
    float w0 = (abs(1.0f - lz * rcp(d0)) < 0.075000003f) ? 1.0f : 0.0f;
    float w1 = (abs(1.0f - lz * rcp(d1)) < 0.075000003f) ? 1.0f : 0.0f;
    float w2 = (abs(1.0f - lz * rcp(d2)) < 0.075000003f) ? 1.0f : 0.0f;
    float w3 = (abs(1.0f - lz * rcp(d3)) < 0.075000003f) ? 1.0f : 0.0f;

    float f0 = (float)(r0 & 255u) * 0.00392156886f;
    float f1 = (float)(r1 & 255u) * 0.00392156886f;
    float f2 = (float)(r2 & 255u) * 0.00392156886f;
    float f3 = (float)(r3 & 255u) * 0.00392156886f;
    float fc = (float)(rc & 255u) * 0.00392156886f;

    float w_sum = w0 + w1 + w2 + w3;
    float val_sum = (f1 * f1) * w1 + (f0 * f0) * w0 + (f2 * f2) * w2 + (f3 * f3) * w3;

    bool any_flag13 = (((rc >> 13) & 1u) != 0u) ||
                      ((((r0 >> 13) & 1u) + ((r1 >> 13) & 1u) + ((r2 >> 13) & 1u) + ((r3 >> 13) & 1u)) != 0u);

    float avg = (w_sum == 0.0f) ? (any_flag13 ? 0.0f : (fc * fc)) : mul_safe(val_sum, rcp(w_sum));
    return any_flag13 ? avg : saturate(avg + fade_add);
}

// ----------------------------------------------------------------------------
// 12-Step Screen-Space Contact Shadow Raymarch (pool0 depth: t0[68] + 536)
// ----------------------------------------------------------------------------
static inline float eval_contact_shadows(
    uint   t0,
    uint   t1,
    uint2  pix,
    float4 vp,
    float  lin_z0,
    float3 N,
    float  bn_frac,
    float  fade_1m,
    uint   stencil_packed,
    float  y9_48_w,
    bool   in_p2,
    uint   lin_idx,
    bool   cs_active,
    bool   tg_uniform_probe,
    bool   is_pixel_b)
{
    ByteAddressBuffer b_y0 = rage_raw_srv(t1, 0u);
    RageCBV b_y8 = rage_cbv(t1, 8u);
    RageCBV b_y9 = rage_cbv(t1, 9u);

    // Reconstruct uv_start + p0 locally (frees 8 VGPRs across PCSS + Pass 2 + RT)
    float2 uv_start = (float2((float)(int)pix.x, (float)(int)pix.y) + 0.5f) * vp.zw;
    float4 cam_r   = asfloat(b_y9.Load4(0u));
    float4 cam_u   = asfloat(b_y9.Load4(16u));
    float3 cam_fwd = asfloat(b_y9.Load3(32u));
    float2 cam_jit = asfloat(b_y9.Load2(64u));
    // Runtime SGPR zero mask (always 0) blocks DXC/LLPC fast-math reassociation
    // WITHOUT triggering HLSL `precise` backward propagation (preserves all v_fma_f32 shader-wide).
    uint   _zrt     = (asuint(y9_48_w) == 0xFFFFFFFFu) ? 1u : 0u;
    float2 _uv_st   = asfloat(asuint(uv_start) ^ _zrt);
    float2 ndc_px   = float2(mad(_uv_st.x, 2.0f, -1.0f), cam_jit.y - mad(_uv_st.y, 2.0f, -1.0f));
    float3 _vr_sum  = asfloat(asuint(mad(cam_u.xyz, cam_u.w * ndc_px.y, cam_r.xyz * (cam_r.w * (ndc_px.x + cam_jit.x)))) ^ _zrt);
    float3 view_ray = _vr_sum - cam_fwd;
    float3 p0 = mul_safe3(view_ray, lin_z0);

    float3 sun_dir = asfloat(b_y0.Load3(272u));
    float4 cs_base = asfloat(b_y9.Load4(96u)); // len, thick, att, normal_bias
    uint   step_2x = b_y9.Load(296u);
    float3 cs_t2   = asfloat(b_y9.Load3(240u)); // thick2_base, thick2_delta, thick2_alt
    uint   cs_flags = b_y9.Load(252u);

    uint sten_type   = stencil_packed & 7u;
    uint sten_lo2    = stencil_packed & 3u;
    bool sten_b3     = ((stencil_packed >> 3) & 1u) != 0u;
    bool sten_b6     = ((stencil_packed >> 6) & 1u) != 0u;
    bool cs_trans_ok = ((stencil_packed >> 8) & 1u) != 0u;

    float t_fade = saturate(1.0f - 2.0f * fade_1m);
    bool  alt_mode = (t_fade == 0.0f) && ((sten_lo2 == 1u) || sten_b3);

    float cs_len    = cs_base.x;
    float cs_thick  = cs_base.y;
    float cs_att    = cs_base.z;
    float cs_thick2 = cs_t2.x;

    if (alt_mode)
    {
        cs_thick  = b_y9.Load<float>(184u);
        cs_att    = b_y9.Load<float>(152u);
        cs_thick2 = cs_t2.z;
        cs_len    = b_y9.Load<float>(180u);
    }
    else
    {
        cs_thick  = b_y9.Load<float>(116u) * t_fade + cs_base.y;
        cs_att    = b_y9.Load<float>(120u) * t_fade + cs_base.z;
        cs_thick2 = cs_t2.y * t_fade + cs_t2.x;
        cs_len    = b_y9.Load<float>(112u) * t_fade + cs_base.x;
    }

    if (t_fade > 0.0f)
    {
        float4 d256 = asfloat(b_y9.Load4(256u)); // dist0, dist1, dist_thick2, dist_len
        float  d272 = b_y9.Load<float>(272u);    // dist_att
        float  u = saturate(mul_safe(lin_z0 - d256.x, rcp(d256.y - d256.x)));
        float  s = u * u * (3.0f - 2.0f * u);
        cs_att    = lerp(cs_att,    d272,   s);
        cs_len    = lerp(cs_len,    d256.w, s);
        cs_thick2 = lerp(cs_thick2, d256.z, s);
    }

    float cs_str_alt = sten_b3 ? 0.9f : b_y9.Load<float>(276u);

    float3 _n_lz   = mul_safe3(N, lin_z0);
    float3 p_start = mad(cs_base.w, _n_lz, p0);
    if (cs_active && (alt_mode || sten_b6 || cs_trans_ok))
    {
        // Sunk geo_n: only evaluated for pixels needing grazing offset (frees 3 VGPRs & 2 depth loads on ~95% pixels)
        float3 geo_n = compute_geo_normal(t0, t1, pix, vp, p0);
        // Exact Oracle y -> x -> z dot order (5e9fce_ora_w64.ll L3750..3753)
        float ng = mad(geo_n.z, N.z, mad(geo_n.x, N.x, geo_n.y * N.y));
        float ng2 = ng * ng;
        float ofs = saturate(1.0f - ng2 * ng2) * (0.00499999989f * bn_frac + 0.00499999989f);
        p_start = mad(geo_n, ofs, p_start);
    }

    float base_ray_len = max(lin_z0, alt_mode ? 0.400000006f : 2.5f) * cs_len;
    float ray_len;
    if (t_fade == 0.0f)
    {
        ray_len = min(alt_mode ? 0.200000003f : 8.0f, base_ray_len);
    }
    else
    {
        ray_len = 8.0f + (base_ray_len * (1.0f + 0.649999976f * t_fade) - 8.0f) * t_fade;
        if (t_fade > bn_frac)
            cs_flags &= ~16u;
    }

    float sqrt_att = sqrt(cs_att);
    float n_facing = (dot(N, sun_dir) < 0.0f) ? 1.0f : 0.0f;
    float dist_fade_k = (!alt_mode && ((uint)(sten_type - 3u) > 1u)) ? b_y9.Load<float>(156u) : 0.0125f;

    // Exact Oracle FMA & rcp(sqrt) sequence (verified against 5e9fce_ora_w64.ll L3966..4051)
    float3 _sray = asfloat(asuint(sun_dir * ray_len) ^ _zrt);
    float3 p_end = p_start - _sray;

    float4 m0 = asfloat(b_y9.Load4(496u));
    float4 m1 = asfloat(b_y9.Load4(512u));
    float4 m2 = asfloat(b_y9.Load4(528u));
    float4 m3 = asfloat(b_y9.Load4(544u));
    float4 clip_end = m3 + asfloat(asuint(mad(m2, p_end.z, mad(m1, p_end.y, m0 * p_end.x))) ^ _zrt);
    float inv_we = rcp(clip_end.w);
    float _ce_xn = mad(0.5f, clip_end.x, 0.5f * clip_end.w);
    float _ce_yn = mad(0.5f, clip_end.w, -0.5f * clip_end.y);
    float2 uv_end = float2(_ce_xn * inv_we, _ce_yn * inv_we);
    float  z_end  = clip_end.z * inv_we;

    float2 y8_0 = asfloat(b_y8.Load2(360u));
    float2 y8_1 = asfloat(b_y8.Load2(376u));
    float2 y8_2 = asfloat(b_y8.Load2(392u));
    float2 y8_3 = asfloat(b_y8.Load2(408u));
    float z_st_c = y8_3.x + asfloat(asuint(mad(y8_2.x, p_start.z, mad(y8_1.x, p_start.y, y8_0.x * p_start.x))) ^ _zrt);
    float w_st_c = y8_3.y + asfloat(asuint(mad(y8_2.y, p_start.z, mad(y8_1.y, p_start.y, y8_0.y * p_start.x))) ^ _zrt);
    float z_start = asfloat(asuint(z_st_c * rcp(w_st_c)) ^ _zrt);
    float2 uv_st_p = asfloat(asuint(uv_start) ^ _zrt);

    float inv_steps = rcp(alt_mode ? 6.0f : 32.0f);
    float step_grow = alt_mode ? 1.15f : 1.25f;
    float start_mul = (step_2x != 0u) ? 2.0f : 1.0f;

    float duv_x = mad(_ce_xn, inv_we, -uv_st_p.x) * inv_steps;
    float duv_y = mad(_ce_yn, inv_we, -uv_st_p.y) * inv_steps;
    float dz    = mad(clip_end.z, inv_we, -z_start) * inv_steps;
    float2 duv = float2(duv_x, duv_y);

    float px_sx = vp.x * duv_x;
    float px_sy = vp.y * duv_y;
    float _px_len2   = mad(px_sx, px_sx, px_sy * px_sy);
    // Exact Oracle Sqrt + rcp (5e9fce_ora_w64.ll L4029, L4041; _zrt stops DXC/LLPC folding back to v_rsq_f32)
    float _px_len    = asfloat(asuint(sqrt(_px_len2)) ^ _zrt);
    float inv_px_len = rcp(_px_len);

    float _sm_dx  = asfloat(asuint(start_mul * duv_x) ^ _zrt);
    float _sm_dy  = asfloat(asuint(start_mul * duv_y) ^ _zrt);
    float _sm_dz  = asfloat(asuint(start_mul * dz)    ^ _zrt);
    float _pos_ux = mad(_sm_dx, inv_px_len, uv_st_p.x);
    float _pos_uy = mad(_sm_dy, inv_px_len, uv_st_p.y);
    float pos_z   = mad(_sm_dz, inv_px_len, z_start);
    float2 pos_uv = float2(_pos_ux, _pos_uy);

    bool use_linear_mode = ((cs_flags >> 9) & 1u) != 0u;
    bool use_alt_thick   = ((cs_flags >> 2) & 1u) != 0u;
    bool use_probe_mode  = (cs_flags & 32u) != 0u;
    bool ignore_pos_far  = (cs_flags & 16u) != 0u;

    float z_thick_scale = use_linear_mode ? max(abs(z_end - pos_z), pos_z - (z_end - pos_z)) : 1.0f;
    float alt_thick     = use_alt_thick ? cs_thick2 : cs_thick;
    float alt_str       = use_alt_thick ? cs_str_alt : sqrt_att;

    // Pool0 bindless contact-shadow depth map: CB0[0].x[68] + 536
    uint pool0_raw = rage_cbv(t0, 68u).Load(536u) & 0x07FFFFFFu;
    Texture2D<float4> tex_cs_depth = ResourceDescriptorHeap[rage_bindless_view_slot(pool0_raw, RAGE_NULL_SRV_TEX2D)];

    float2 step_uv = duv;
    float  step_z  = dz;
    float  thick_cur = inv_steps;
    float  vis = 1.0f;

    // Split 12 contact-shadow taps into three 4-tap sample bursts (0..3, 4..7, 8..11) so LLPC
    // clusters all 4 image_sample_lz instructions per burst into one s_clause with zero _zrt
    // dependencies between samples, cutting ~9 serialized sample waits while keeping VGPRs low.
    [unroll]
    for (uint grp = 0u; grp < 3u; ++grp)
    {
        // Phase A: precompute 4 tap UVs & issue 4-tap burst with zero _zrt math in between
        float2 suv_b[4];
        [unroll]
        for (uint k = 0u; k < 4u; ++k)
        {
            suv_b[k] = mad(bn_frac, step_uv, pos_uv);
            pos_uv   = pos_uv  + step_uv;
            if ((grp < 2u) || (k < 3u))
                step_uv = step_uv * step_grow;
        }
        float d_b[4];
        [unroll]
        for (uint k = 0u; k < 4u; ++k)
        {
            d_b[k] = cs_active ? tex_cs_depth.SampleLevel(g_samp_point_border, suv_b[k], 0.0f).x : 0.0f;
        }

        // Phase B: evaluate visibility for all 4 taps in exact Oracle float32 order
        [unroll]
        for (uint k = 0u; k < 4u; ++k)
        {
            float sz     = mad(bn_frac, step_z, pos_z);
            float d_raw  = d_b[k];
            bool  is_neg = (d_raw < 0.0f);
            float d_abs  = abs(d_raw);

            float occ;
            if (grp == 0u)
                occ = is_neg ? sqrt_att : alt_str;
            else if (use_probe_mode || ignore_pos_far)
                occ = is_neg ? sqrt_att : 0.0f;
            else
                occ = is_neg ? sqrt_att : alt_str;

            float step_vis = 1.0f;
            if (!use_linear_mode)
            {
                float th = is_neg ? alt_thick : cs_thick;
                float _lhs, _rhs;
                if (is_pixel_b)
                {
                    // Oracle Pixel B DXIL (80fc24_ora_w64.ll L16893, 5e9fce_ora_w64.ll L14764..22158)
                    // evaluates (y9_48.w + 1.0) - sz and (y9_48.w + 1.0) - d_abs.
                    float _cs_zb1 = asfloat(asuint(y9_48_w + 1.0f) ^ _zrt);
                    _lhs = _cs_zb1 - sz;
                    _rhs = th * (_cs_zb1 - d_abs);
                }
                else
                {
                    // Oracle Pixel A DXIL (L4953..4961) evaluates y9_48.w + (1.0 - sz) and y9_48.w + (1.0 - d_abs).
                    float _one_m_d  = asfloat(asuint(1.0f - d_abs) ^ _zrt);
                    float _one_m_sz = asfloat(asuint(1.0f - sz)    ^ _zrt);
                    _lhs = y9_48_w + _one_m_sz;
                    _rhs = th * (y9_48_w + _one_m_d);
                }
                if ((d_abs >= sz) && (_lhs < _rhs))
                    step_vis = 1.0f - occ;
            }
            else
            {
                float hw = z_thick_scale * thick_cur;
                if (abs((sz + hw) - d_abs) < hw)
                    step_vis = 1.0f - occ;
            }
            if (cs_active) vis *= step_vis;

            pos_z     = pos_z + step_z;
            step_z    = step_z * step_grow;
            thick_cur *= step_grow;
        }

        if ((grp == 0u) && use_probe_mode)
        {
            Texture2D<float4> tex_scene_d = ResourceDescriptorHeap[rage_table_view_slot(t0, 42u, RAGE_NULL_SRV_TEX2D)];
            float2 probe_uv = mad(bn_frac, asfloat(asuint(uv_end - pos_uv) ^ _zrt), pos_uv);
            float  probe_d  = cs_active ? tex_scene_d.SampleLevel(g_samp_point_border, probe_uv, 0.0f).x : 0.0f;
#if RAGE_CASC_W32_PAIR
            if (tg_uniform_probe)
            {
                uint pair_id = lin_idx >> 6;
                uint slot_id = lin_idx >> 5;
                uint m_prb = (WaveActiveAnyTrue(cs_active && !in_p2 && (probe_d < 0.0f)) ? 1u : 0u)
                           | (WaveActiveAnyTrue(cs_active &&  in_p2 && (probe_d < 0.0f)) ? 2u : 0u);
                if (WaveIsFirstLane()) gs_prb[slot_id] = m_prb;
                GroupMemoryBarrierWithGroupSync();
                uint merged_p = gs_prb[pair_id << 1] | gs_prb[(pair_id << 1) | 1u];
                if (merged_p == 0u) break;
                if ((merged_p & (in_p2 ? 2u : 1u)) == 0u) cs_active = false;
            }
            else
#endif
            {
                bool wave_mixed = WaveActiveAnyTrue(in_p2) && WaveActiveAnyTrue(!in_p2);
                if (!wave_mixed)
                {
                    if (!WaveActiveAnyTrue(probe_d < 0.0f))
                        break;
                }
                else
                {
                    bool p1_prb = WaveActiveAnyTrue(!in_p2 && (probe_d < 0.0f));
                    bool p2_prb = WaveActiveAnyTrue( in_p2 && (probe_d < 0.0f));
                    if (!(in_p2 ? p2_prb : p1_prb))
                        break;
                }
            }
        }
    }

    float cs_base_v = 1.0f + (vis - 1.0f) * n_facing;
    float fade_dist = saturate(mul_safe(dist_fade_k, lin_z0));
    return saturate(lerp(cs_base_v, vis, fade_dist));
}

// ----------------------------------------------------------------------------
// Unified Per-Pixel Sun Cascade Shadow Evaluator
// ----------------------------------------------------------------------------
struct PixelShadowOut
{
    float  sh0;
    float  sh1;       // Only used when USE_CHECKERBOARD == 1 && !is_pixel_b
    float3 sh_rgb;
    uint   used_pcss;
};

static inline PixelShadowOut eval_shadow_pixel(
    uint   t0,
    uint   t1,
    uint2  pix,
    float4 vp,
    uint   tile_flags,
    uint   frame_idx,
    uint   y6_word,
    uint   portal_word,
    bool   is_pixel_b,
    uint   lin_idx,
    bool   lane_alive)
{
    PixelShadowOut res;
    res.sh0       = 0.0f;
    res.sh1       = 0.0f;
    res.sh_rgb    = float3(0.0f, 0.0f, 0.0f);
    res.used_pcss = 0u;

    ByteAddressBuffer b_y0 = rage_raw_srv(t1, 0u);
    ByteAddressBuffer b_y4 = rage_raw_srv(t1, 4u);
    RageCBV b_y7 = rage_cbv(t1, 7u);
    RageCBV b_y9 = rage_cbv(t1, 9u);

    float2 uv_px = (float2((float)(int)pix.x, (float)(int)pix.y) + 0.5f) * vp.zw;

    float  lin_z0 = 0.0f, rough = 0.0f, slope_bias_term = 0.0f, trans = 0.0f;
    uint   mat_id = 0u, mat_flags = 0u, inst_id = 0u, stencil = 7u;
    float3 N = float3(0.0f, 0.0f, 1.0f);
#if RAGE_CASC_W32_PAIR
    if (lane_alive)
#endif
    {
        N = decode_gbuffer_surface(
            t0, t1, pix, vp,
            lin_z0, rough, slope_bias_term, trans,
            mat_id, mat_flags, inst_id, stencil);
    }

    uint sten_type = stencil & 7u;
    float3 sun_dir = asfloat(b_y0.Load3(272u));
    float  NdotL = dot(N, -sun_dir);
    bool   in_p2 = ((mat_flags & 1168u) != 0u);

#if RAGE_CASC_W32_PAIR
    if (sten_type == 7u) lane_alive = false;
    if (!in_p2 && (NdotL + 0.00999999978f < 0.0f)) lane_alive = false;
#else
    if (sten_type == 7u)
        return res;
    if (!in_p2 && (NdotL + 0.00999999978f < 0.0f))
        return res;
#endif

    // Compute view_ray only for live pixels (preserve exact Oracle mul -> fma -> sub order;
    // block LLPC from reassociating (cam_r*sx - cam_fwd) + cam_u*sy which drifts 1 ULP on z_ref & sh_uv)
    float4 cam_r   = asfloat(b_y9.Load4(0u));
    float4 cam_u   = asfloat(b_y9.Load4(16u));
    float3 cam_fwd = asfloat(b_y9.Load3(32u));
    float2 cam_jit = asfloat(b_y9.Load2(64u));
    uint   _zrt_vr = (asuint(cam_r.w) == 0xFFFFFFFFu) ? 1u : 0u;
    float2 _uv_g   = asfloat(asuint(uv_px) ^ _zrt_vr);
    float2 ndc_px  = float2(mad(_uv_g.x, 2.0f, -1.0f), cam_jit.y - mad(_uv_g.y, 2.0f, -1.0f));
    float3 _vr_sum = asfloat(asuint(mad(cam_u.xyz, cam_u.w * ndc_px.y, cam_r.xyz * (cam_r.w * (ndc_px.x + cam_jit.x)))) ^ _zrt_vr);
    float3 view_ray = _vr_sum - cam_fwd;

    // Select depth (t0[37] alt depth for smooth flag-64 surfaces)
    float4 y9_48   = asfloat(b_y9.Load4(48u));
    float  lin_z_sel = lin_z0;
    if (lane_alive && ((mat_flags & 64u) != 0u) && (rough == 0.0f))
    {
        Texture2D<float4> tex_d37 = ResourceDescriptorHeap[rage_table_view_slot(t0, 37u, RAGE_NULL_SRV_TEX2D)];
        float raw_d37 = tex_d37.Load(int3((int)pix.x, (int)pix.y, 0)).x;
        float z_scale = b_y4.Load<float>(8u);
        float z_bm1   = b_y4.Load<float>(12u);
        lin_z_sel = linearize_depth_exact(z_scale, z_bm1, raw_d37);
    }

    float3 world_pos = view_ray * lin_z_sel + y9_48.xyz;

#if USE_PPPC == 1
    if (lane_alive && ((stencil & 8u) != 0u))
    {
        if (!test_pppc_interior(t1, tile_flags, y6_word, portal_word, world_pos))
        {
#if RAGE_CASC_W32_PAIR
            lane_alive = false;
#else
            return res;
#endif
        }
    }
#endif

    uint  rt_flags    = b_y9.Load(280u);
    bool  full_res_rt = (rt_flags & 2u) != 0u;
    bool  ignore_fade = ((rt_flags >> 1) & 1u) != 0u;
    float cloud_sh    = lane_alive ? eval_cloud_shadow(t0, t1, tile_flags, world_pos) : 1.0f;

    float4 sh_m2 = asfloat(b_y7.Load4(32u));
    float base_soft = saturate((1.0f - cloud_sh) * 1.33333337f);
    float soft_val  = lane_alive ? saturate(eval_atmo_softness(t0, t1, world_pos, sh_m2.z, base_soft)) : 0.0f;
    // world_pos is now dead (frees 3 VGPRs before cascade selection & PCSS)

    Texture2DArray<float4> tex_bn = ResourceDescriptorHeap[rage_table_view_slot(t0, 47u, RAGE_NULL_SRV_TEX2D_ARR)];
    float frame_f  = (float)(frame_idx & 63u);
    float bn_phase = 0.618034005f * frame_f;
    float bn0 = lane_alive ? tex_bn.Load(int4((int)(pix.x & 63u), (int)(pix.y & 63u), 0, 0)).x : 0.0f;
    float bn_frac = frac(mad(0.618034005f, frame_f, bn0));
    float sin_a, cos_a;
    compute_unit_turn_sincos(bn_frac, sin_a, cos_a);

    // Pack trans/mat_flags predicate into bit 8 of stencil (frees 2 VGPRs across cascades + Pass 2 + RT)
    uint stencil_packed = (stencil & 255u)
                        | (((trans > 0.0f) && ((mat_flags & 3104u) == 0u) && (sten_type != 5u)) ? 256u : 0u);

    // Instance shadow flags (only when trans > 0 && sten_type == 0)
    bool inst_backface_fade = false;
    bool inst_extra_bias    = false;
    if (lane_alive && (trans > 0.0f) && (sten_type == 0u))
    {
        uint w19 = rage_raw_srv(t0, 19u).Load(inst_id * 48u + 12u);
        uint w3  = rage_raw_srv(t0, 3u).Load(((w19 >> 16) << 5) + 24u);
        inst_backface_fade = ((w3 >> 20) & 1u) != 0u;
        inst_extra_bias    = ((w3 & 3145728u) == 2097152u);
    }

    float sh0 = 0.0f;
    float sh1 = 0.0f;
    float3 sh_rgb = float3(1.0f, 1.0f, 1.0f);
    float fade_c3 = 0.0f;
    uint  used_pcss = 0u;

    if (b_y7.Load(60u) != 0u)
    {
        float4 sh_m0 = asfloat(b_y7.Load4(0u));
        float4 sh_m1 = asfloat(b_y7.Load4(16u));
        float3 sh_ray = mad(sh_m2.xyz, view_ray.z, mad(sh_m1.xyz, view_ray.y, sh_m0.xyz * view_ray.x));
        float3 sh_pos = sh_ray * lin_z_sel;

        float  slope_scale = rage_raw_srv(t0, 10u).Load<float>(308u);
        float  half_ss = 0.5f * slope_scale;

        float  v_dot = dot(N, -view_ray);
        // view_ray is now dead across PCSS + Pass 2 + RT shadows (frees 3 VGPRs)
        float  clamped_s = clamp(v_dot * slope_bias_term, -half_ss, half_ss);
        float  base_s = (mat_id != 6u) ? (min(abs(slope_bias_term), half_ss) * 0.5f) : 0.0f;
        float  slope_ofs_raw = 1.5f * abs(clamped_s) + base_s;

        float4 rad4    = asfloat(b_y7.Load4(96u));
        float4 blk4    = asfloat(b_y7.Load4(112u));
        float4 d336    = asfloat(b_y7.Load4(336u));
        uint   fade_en = b_y7.Load(136u);
        float  num_c_f = b_y7.Load<float>(140u);
        bool   chk_z   = (b_y7.Load(452u) != 0u);

        float texel_x    = d336.z;
        float texel_y    = d336.w;
        float ty_quarter = 0.25f * texel_y;
        float dither_thr = 0.5f - sh_m2.w * bn_frac;

        // Stream cascades 0..3 sequentially (frees 10+ VGPRs vs holding c_pos[4] + c_met[4] simultaneously)
        float3 sel_p  = float3(0.0f, 0.0f, 0.0f);
        float  sel_sz = 0.0f;
        uint   cidx   = 3u;
        float  m3     = 1.0f;
        float  m4     = 1.0f;
        {
            // Cascade 0
            float3 sc0 = asfloat(b_y7.Load3(144u));
            float3 bi0 = asfloat(b_y7.Load3(208u));
            float3 p0c = mad(sc0, sh_pos, bi0);
            float  mt0 = max(abs(p0c.x), abs(p0c.y));
            if (chk_z)
                mt0 = max(mt0, max(0.0f, abs(p0c.z - 0.5f) - 0.400000006f) * 5.00000048f);
            m3 = min(m3, mt0);
            if (mt0 < (dither_thr - rad4.x * texel_x))
            {
                bool c0_ok = true;
                if (lane_alive && (rage_raw_srv(t0, 10u).Load(1324u) != 0x3F800000u))
                {
                    uint p_lin = (uint)vp.x * pix.y + pix.x;
                    uint w17 = rage_raw_srv(t0, 17u).Load((p_lin >> 5) << 2);
                    c0_ok = ((w17 & (1u << (p_lin & 31u))) != 0u);
                }
                if (c0_ok) { cidx = 0u; sel_p = p0c; sel_sz = sc0.z; }
            }

            // Cascade 1
            float3 sc1 = asfloat(b_y7.Load3(160u));
            float3 bi1 = asfloat(b_y7.Load3(224u));
            float3 p1c = mad(sc1, sh_pos, bi1);
            float  mt1 = max(abs(p1c.x), abs(p1c.y));
            if (chk_z)
                mt1 = max(mt1, max(0.0f, abs(p1c.z - 0.5f) - 0.400000006f) * 5.00000048f);
            m3 = min(m3, mt1);
            if ((cidx == 3u) && (mt1 < (dither_thr - rad4.y * texel_x)))
            {
                cidx = 1u; sel_p = p1c; sel_sz = sc1.z;
            }

            // Cascade 2
            float3 sc2 = asfloat(b_y7.Load3(176u));
            float3 bi2 = asfloat(b_y7.Load3(240u));
            float3 p2c = mad(sc2, sh_pos, bi2);
            float  mt2 = max(abs(p2c.x), abs(p2c.y));
            if (chk_z)
                mt2 = max(mt2, max(0.0f, abs(p2c.z - 0.5f) - 0.400000006f) * 5.00000048f);
            m3 = min(m3, mt2);
            if ((cidx == 3u) && (mt2 < (dither_thr - rad4.z * texel_x)))
            {
                cidx = 2u; sel_p = p2c; sel_sz = sc2.z;
            }

            // Cascade 3
            float3 sc3 = asfloat(b_y7.Load3(192u));
            float3 bi3 = asfloat(b_y7.Load3(256u));
            float3 p3c = mad(sc3, sh_pos, bi3);
            float  mt3 = max(abs(p3c.x), abs(p3c.y));
            if (chk_z)
                mt3 = max(mt3, max(0.0f, abs(p3c.z - 0.5f) - 0.400000006f) * 5.00000048f);
            m4 = min(m3, mt3);
            if (cidx == 3u)
            {
                sel_p = p3c; sel_sz = sc3.z;
            }
        }

        // Reduce cascade outer-edge fade immediately
        float fade_add = 0.0f;
        fade_c3 = 1.0f;
        if (fade_en != 0u)
        {
            float mf = ((int)num_c_f == 3) ? m3 : m4;
            float f7 = saturate(mf * 16.6666679f - 7.0f);
            fade_c3  = saturate(mf * 16.6666679f - 6.0f);
            fade_add = f7 * f7;
        }

        float4 cbias4  = asfloat(b_y7.Load4(272u));
        float4 sbias4  = asfloat(b_y7.Load4(288u));
        float4 mbias4  = asfloat(b_y7.Load4(304u));
        float  cbias   = (cidx == 0u) ? cbias4.x : ((cidx == 1u) ? cbias4.y : ((cidx == 2u) ? cbias4.z : cbias4.w));
        float  sbias   = (cidx == 0u) ? sbias4.x : ((cidx == 1u) ? sbias4.y : ((cidx == 2u) ? sbias4.z : sbias4.w));
        float  mbias   = (cidx == 0u) ? mbias4.x : ((cidx == 1u) ? mbias4.y : ((cidx == 2u) ? mbias4.z : mbias4.w));
        float  frad    = (cidx == 0u) ? rad4.x   : ((cidx == 1u) ? rad4.y   : ((cidx == 2u) ? rad4.z   : rad4.w));
        float  blk_c   = (cidx == 0u) ? blk4.x   : ((cidx == 1u) ? blk4.y   : ((cidx == 2u) ? blk4.z   : blk4.w));

        float2 sh_uv = float2(sel_p.x + 0.5f, mad(0.25f, sel_p.y, 0.25f * ((float)cidx + 0.5f)));

        float  ndotsun = mad(sun_dir.z, N.z, mad(sun_dir.x, N.x, sun_dir.y * N.y));
        bool   ndotl_pos = (ndotsun > 0.0f);
        float  slope_f = mul_safe(saturate(ndotsun + 1.0f), rcp(d336.x));
        float  bias_var = min(mad(sbias, slope_f, cbias), mbias);

        float  near_f = saturate((lin_z_sel - 35.0f) * -0.0500000007f);
        float  slope_ofs = mul_safe(slope_ofs_raw, rcp(mad((float)cidx, near_f + near_f, 1.0f)));
        float  z_adj = mad(-slope_ofs, sel_sz, sel_p.z);

        float  bv_bn = bias_var * bn_frac;
        float  bv_tot = bv_bn;
        float  const_sub = cbias;
        if (inst_extra_bias && (cidx == 0u) && ndotl_pos)
        {
            float extra = mad(7.0f, 1.0f - abs(ndotsun), 2.0f);
            bv_tot = mad(bias_var, extra, bv_bn);
            const_sub = extra * cbias;
        }
        // Prevent DXC fast-math from reassociating z_adj - (const_sub + bv_tot) into (z_adj - bv_tot) - const_sub
        uint  _zrt_z = (asuint(y9_48.w) == 0xFFFFFFFFu) ? 1u : 0u;
        float z_ref  = z_adj - asfloat(asuint(const_sub + bv_tot) ^ _zrt_z);

        bool use_minmax_t41 = (b_y9.Load(292u) != 0u);
        Texture2D<float4> tex_sh     = ResourceDescriptorHeap[rage_table_view_slot(t0, 27u, RAGE_NULL_SRV_TEX2D)];
        Texture2D<float4> tex_cdepth = ResourceDescriptorHeap[rage_table_view_slot(t0, 33u, RAGE_NULL_SRV_TEX2D)];
        Texture2D<float4> tex_color  = ResourceDescriptorHeap[rage_table_view_slot(t0, 31u, RAGE_NULL_SRV_TEX2D)];
        Texture2D<float4> tex_minmax = ResourceDescriptorHeap[rage_table_view_slot(t0, 41u, RAGE_NULL_SRV_TEX2D)];

#if !RAGE_CASC_W32_PAIR
        bool wave_mixed = WaveActiveAnyTrue(in_p2) && WaveActiveAnyTrue(!in_p2);
#endif

#if USE_ALPHA == 1
        float3 col_probe = lane_alive ? tex_color.SampleLevel(g_samp_linear_clamp, sh_uv, 0.0f).xyz : float3(1.0f, 1.0f, 1.0f);
        bool   is_col    = lane_alive && (col_probe.x != 1.0f || col_probe.y != 1.0f || col_probe.z != 1.0f);
        bool   any_colored;
#if RAGE_CASC_W32_PAIR
        {
            uint pair_id = lin_idx >> 6;
            uint slot_id = lin_idx >> 5;
            uint m_col = (WaveActiveAnyTrue(!in_p2 && is_col) ? 1u : 0u)
                       | (WaveActiveAnyTrue( in_p2 && is_col) ? 2u : 0u);
            if (WaveIsFirstLane()) gs_col[slot_id] = m_col;
            GroupMemoryBarrierWithGroupSync();
            uint merged_c = gs_col[pair_id << 1] | gs_col[(pair_id << 1) | 1u];
            any_colored = (merged_c != 0u) && ((merged_c & (in_p2 ? 2u : 1u)) != 0u);
        }
#else
        if (!wave_mixed)
        {
            any_colored = WaveActiveAnyTrue(is_col);
        }
        else
        {
            bool p1_col = WaveActiveAnyTrue(!in_p2 && is_col);
            bool p2_col = WaveActiveAnyTrue( in_p2 && is_col);
            any_colored = in_p2 ? p2_col : p1_col;
        }
#endif
#endif

        float3 p80      = asfloat(b_y7.Load3(80u));
        float  blk_scale = (p80.y * soft_val + p80.x) * blk_c;

        float pen_raw = 1.0f;
        if (lane_alive && ((stencil & 8u) == 0u))
        {
            Texture2D<float4> tex_pen = ResourceDescriptorHeap[rage_table_view_slot(t0, 59u, RAGE_NULL_SRV_TEX2D)];
            pen_raw = tex_pen.Load(int3((int)pix.x, (int)pix.y, 0)).x;
        }
        float pen_mask = 0.0f;
        if (pen_raw > 0.0f)
        {
            pen_mask = pen_raw;
            frad *= (1.0f + (p80.z - 1.0f) * pen_raw);
        }

        // Helper predicate: skip PCSS if cascade 3, radius < 2, or t0[41] min/max says uniform
        bool skip_pcss = (cidx == 3u) || (frad < 2.0f);

#if USE_ALPHA == 0
        if (lane_alive)
        {
            if (use_minmax_t41 && !skip_pcss)
            {
                float2 mm = tex_minmax.SampleLevel(g_samp_point_clamp, sh_uv, 0.0f).xy;
                if ((z_ref > (mm.y + 0.5f * sel_sz)) || !((z_ref - mm.x) * blk_scale > 2.0f))
                    skip_pcss = true;
            }

            float pcf3_sum;
            float pcf3_avg = eval_pcf3(tex_sh, sh_uv, z_ref, float2(texel_x, texel_y), sin_a, cos_a, pcf3_sum);

            if (skip_pcss)
            {
                sh0 = pcf3_avg;
                used_pcss = 0u;
            }
            else
            {
                used_pcss = 1u;
                if (ndotl_pos && (pcf3_avg < 9.99999975e-05f))
                {
                    sh0 = 0.0f;
                }
                else
                {
#if USE_CHECKERBOARD == 1
                    sh0 = eval_pcss_8tap(tex_sh, sh_uv, z_ref, texel_x, ty_quarter, frad, blk_scale, cbias, pen_mask, sin_a, cos_a, ndotl_pos, pcf3_sum, pcf3_avg);
#else
                    sh0 = eval_pcss_12tap(tex_sh, sh_uv, z_ref, texel_x, ty_quarter, frad, blk_scale, cbias, pen_mask, sin_a, cos_a, ndotl_pos, pcf3_sum, pcf3_avg);
#endif
                }
            }
        }
#else // USE_ALPHA == 1
        if (lane_alive)
        {
            if (any_colored)
            {
                used_pcss = 1u;
                float pcf3_sum;
                float pcf3_avg = eval_pcf3(tex_sh, sh_uv, z_ref, float2(texel_x, texel_y), sin_a, cos_a, pcf3_sum);

                if (ndotl_pos && (pcf3_avg < 9.99999975e-05f))
                {
                    sh0 = 0.0f;
                    sh_rgb = float3(1.0f, 1.0f, 1.0f);
                }
                else if (is_pixel_b)
                {
                    sh0 = eval_pcss_12tap(tex_sh, sh_uv, z_ref, texel_x, ty_quarter, frad, blk_scale, cbias, pen_mask, sin_a, cos_a, ndotl_pos, pcf3_sum, pcf3_avg);
                    sh_rgb = float3(1.0f, 1.0f, 1.0f);
                }
                else
                {
                    uint n_alpha_pairs = (asuint(num_c_f) != 0xFFFFFFFFu) ? 6u : 0u;
                    sh0 = eval_pcss_12tap_alpha_color(
                        tex_sh, tex_cdepth, tex_color,
                        sh_uv, z_ref, texel_x, texel_y, ty_quarter, frad, blk_scale, cbias, pen_mask,
                        sin_a, cos_a, ndotl_pos, pcf3_sum, pcf3_avg, n_alpha_pairs, sh_rgb);
                }
            }
            else
            {
                if (use_minmax_t41 && !skip_pcss)
                {
                    float2 mm = tex_minmax.SampleLevel(g_samp_point_clamp, sh_uv, 0.0f).xy;
                    if ((z_ref > (mm.y + 0.5f * sel_sz)) || !((z_ref - mm.x) * blk_scale > 2.0f))
                        skip_pcss = true;
                }

                float pcf3_sum;
                float pcf3_avg = eval_pcf3(tex_sh, sh_uv, z_ref, float2(texel_x, texel_y), sin_a, cos_a, pcf3_sum);

                if (skip_pcss)
                {
                    sh0 = pcf3_avg;
                    used_pcss = 0u;
                }
                else
                {
                    used_pcss = 1u;
                    if (ndotl_pos && (pcf3_avg < 9.99999975e-05f))
                    {
                        sh0 = 0.0f;
                    }
                    else if (is_pixel_b)
                    {
                        sh0 = eval_pcss_8tap(tex_sh, sh_uv, z_ref, texel_x, ty_quarter, frad, blk_scale, cbias, pen_mask, sin_a, cos_a, ndotl_pos, pcf3_sum, pcf3_avg);
                    }
                    else
                    {
                        sh0 = eval_pcss_12tap(tex_sh, sh_uv, z_ref, texel_x, ty_quarter, frad, blk_scale, cbias, pen_mask, sin_a, cos_a, ndotl_pos, pcf3_sum, pcf3_avg);
                    }
                }
            }
        }
#endif

        // Checkerboard pass-2:
        // - Pixel A (!is_pixel_b): evaluate neighbor rotation sh1 whenever sh0 varies across the wave.
        // - Pixel B (is_pixel_b): outB.sh1 is never written out; sh1 can only affect outB.sh0 via
        //   any_lit/do_cs when sh0_b > 0 (otherwise sh0*cloud*rt*cs == 0) AND sh0_b*cloud_sh <= 1e-4
        //   (otherwise any_lit/do_cs is already true from sh0 alone). Gating on WaveActiveAnyTrue
        //   skips Pass-2 on >99.9% of Pixel B waves while remaining exact (e.g. 80fc (1633,590)).
#if USE_CHECKERBOARD == 1
        sh1 = sh0;
        if (!is_pixel_b)
        {
            bool sh_varies;
#if RAGE_CASC_W32_PAIR
            {
                uint pair_id = lin_idx >> 6;
                uint slot_id = lin_idx >> 5;
                uint m_p1 = WaveActiveBallot(lane_alive && !in_p2).x;
                uint m_p2 = WaveActiveBallot(lane_alive &&  in_p2).x;
                float ref_p1 = WaveReadLaneAt(sh0, (m_p1 != 0u) ? firstbitlow(m_p1) : 0u);
                float ref_p2 = WaveReadLaneAt(sh0, (m_p2 != 0u) ? firstbitlow(m_p2) : 0u);
                uint st = ((m_p1 != 0u) ? 1u : 0u)
                        | (((m_p1 != 0u) && WaveActiveAnyTrue(lane_alive && !in_p2 && (sh0 != ref_p1))) ? 2u : 0u)
                        | ((m_p2 != 0u) ? 4u : 0u)
                        | (((m_p2 != 0u) && WaveActiveAnyTrue(lane_alive &&  in_p2 && (sh0 != ref_p2))) ? 8u : 0u);
                if (WaveIsFirstLane())
                {
                    gs_sh_ref[(slot_id << 1) + 0u] = ref_p1;
                    gs_sh_ref[(slot_id << 1) + 1u] = ref_p2;
                    gs_sh_st[slot_id] = st;
                }
                GroupMemoryBarrierWithGroupSync();
                uint h0  = pair_id << 1;
                uint h1  = h0 | 1u;
                uint st0 = gs_sh_st[h0];
                uint st1 = gs_sh_st[h1];
                bool p1_var = (((st0 | st1) & 2u) != 0u)
                           || (((st0 & st1 & 1u) != 0u) && (gs_sh_ref[(h0 << 1) + 0u] != gs_sh_ref[(h1 << 1) + 0u]));
                bool p2_var = (((st0 | st1) & 8u) != 0u)
                           || (((st0 & st1 & 4u) != 0u) && (gs_sh_ref[(h0 << 1) + 1u] != gs_sh_ref[(h1 << 1) + 1u]));
                sh_varies = lane_alive && (in_p2 ? p2_var : p1_var);
            }
#else
            if (!wave_mixed)
            {
                float sh_ref = WaveReadLaneFirst(sh0);
                sh_varies = WaveActiveAnyTrue(sh0 != sh_ref);
            }
            else
            {
                uint4 m_p1 = WaveActiveBallot(!in_p2);
                uint  l_p1 = (m_p1.x != 0u) ? firstbitlow(m_p1.x) : (32u + firstbitlow(m_p1.y));
                float ref_p1 = WaveReadLaneAt(sh0, l_p1);
                bool  p1_var = WaveActiveAnyTrue(!in_p2 && (sh0 != ref_p1));

                uint4 m_p2 = WaveActiveBallot(in_p2);
                uint  l_p2 = (m_p2.x != 0u) ? firstbitlow(m_p2.x) : (32u + firstbitlow(m_p2.y));
                float ref_p2 = WaveReadLaneAt(sh0, l_p2);
                bool  p2_var = WaveActiveAnyTrue(in_p2 && (sh0 != ref_p2));

                sh_varies = in_p2 ? p2_var : p1_var;
            }
#endif
            if (sh_varies)
            {
                float bn_nb = tex_bn.Load(int4((int)((pix.x ^ 1u) & 63u), (int)(pix.y & 63u), 0, 0)).x;
                float s_nb, c_nb;
                compute_unit_turn_sincos(frac(bn_nb + bn_phase), s_nb, c_nb);

                // Reuse Pass-1 skip_pcss (eliminates redundant tex_minmax fetch except when USE_ALPHA && any_colored)
                bool skip2 = skip_pcss;
#if USE_ALPHA == 1
                if (any_colored && use_minmax_t41 && !skip2)
                {
                    float2 mm = tex_minmax.SampleLevel(g_samp_point_clamp, sh_uv, 0.0f).xy;
                    if ((z_ref > (mm.y + 0.5f * sel_sz)) || !((z_ref - mm.x) * blk_scale > 2.0f))
                        skip2 = true;
                }
#endif

                float p2_sum;
                float p2_avg = eval_pcf3(tex_sh, sh_uv, z_ref, float2(texel_x, texel_y), s_nb, c_nb, p2_sum);
                if (skip2)
                {
                    sh1 = p2_avg;
                    used_pcss = 0u;
                }
                else
                {
                    used_pcss = 1u;
                    sh1 = (ndotl_pos && (p2_avg < 9.99999975e-05f))
                        ? 0.0f
                        : eval_pcss_8tap(tex_sh, sh_uv, z_ref, texel_x, ty_quarter, frad, blk_scale, cbias, pen_mask, s_nb, c_nb, ndotl_pos, p2_sum, p2_avg);
                }
            }
        }
        else
        {
            float fade_1_b = saturate(fade_add + 1.0f);
            float sh0_b    = saturate(sh0 + fade_add) * fade_1_b;
            if (lane_alive && inst_backface_fade)
            {
                float tb = saturate(5.0f * dot(N, sun_dir));
                sh0_b *= saturate(1.0f - (tb * tb) * (3.0f - 2.0f * tb));
            }
            float cs_gate = ((tile_flags & 8196u) != 0u) ? 0.002f : 9.99999975e-05f;
            bool need_p2_b = lane_alive && (sh0_b > 0.0f) && (sh0_b * cloud_sh <= cs_gate);
#if RAGE_CASC_W32_PAIR
            uint b_any_slot = WaveActiveAnyTrue(need_p2_b) ? 1u : 0u;
            if (WaveIsFirstLane()) gs_flg[lin_idx >> 5] = b_any_slot;
            GroupMemoryBarrierWithGroupSync();
            uint b_any_tg = gs_flg[0] | gs_flg[1] | gs_flg[2] | gs_flg[3];
            if (b_any_tg != 0u)
#else
            if (WaveActiveAnyTrue(need_p2_b))
#endif
            {
                bool sh_varies;
#if RAGE_CASC_W32_PAIR
                {
                    uint pair_id = lin_idx >> 6;
                    uint slot_id = lin_idx >> 5;
                    uint m_p1 = WaveActiveBallot(lane_alive && !in_p2).x;
                    uint m_p2 = WaveActiveBallot(lane_alive &&  in_p2).x;
                    float ref_p1 = WaveReadLaneAt(sh0, (m_p1 != 0u) ? firstbitlow(m_p1) : 0u);
                    float ref_p2 = WaveReadLaneAt(sh0, (m_p2 != 0u) ? firstbitlow(m_p2) : 0u);
                    uint st = ((m_p1 != 0u) ? 1u : 0u)
                            | (((m_p1 != 0u) && WaveActiveAnyTrue(lane_alive && !in_p2 && (sh0 != ref_p1))) ? 2u : 0u)
                            | ((m_p2 != 0u) ? 4u : 0u)
                            | (((m_p2 != 0u) && WaveActiveAnyTrue(lane_alive &&  in_p2 && (sh0 != ref_p2))) ? 8u : 0u);
                    if (WaveIsFirstLane())
                    {
                        gs_sh_ref[(slot_id << 1) + 0u] = ref_p1;
                        gs_sh_ref[(slot_id << 1) + 1u] = ref_p2;
                        gs_sh_st[slot_id] = st;
                    }
                    GroupMemoryBarrierWithGroupSync();
                    uint h0  = pair_id << 1;
                    uint h1  = h0 | 1u;
                    uint st0 = gs_sh_st[h0];
                    uint st1 = gs_sh_st[h1];
                    bool p1_var = (((st0 | st1) & 2u) != 0u)
                               || (((st0 & st1 & 1u) != 0u) && (gs_sh_ref[(h0 << 1) + 0u] != gs_sh_ref[(h1 << 1) + 0u]));
                    bool p2_var = (((st0 | st1) & 8u) != 0u)
                               || (((st0 & st1 & 4u) != 0u) && (gs_sh_ref[(h0 << 1) + 1u] != gs_sh_ref[(h1 << 1) + 1u]));
                    sh_varies = lane_alive && (in_p2 ? p2_var : p1_var);
                }
#else
                if (!wave_mixed)
                {
                    float sh_ref = WaveReadLaneFirst(sh0);
                    sh_varies = WaveActiveAnyTrue(sh0 != sh_ref);
                }
                else
                {
                    uint4 m_p1 = WaveActiveBallot(!in_p2);
                    uint  l_p1 = (m_p1.x != 0u) ? firstbitlow(m_p1.x) : (32u + firstbitlow(m_p1.y));
                    float ref_p1 = WaveReadLaneAt(sh0, l_p1);
                    bool  p1_var = WaveActiveAnyTrue(!in_p2 && (sh0 != ref_p1));

                    uint4 m_p2 = WaveActiveBallot(in_p2);
                    uint  l_p2 = (m_p2.x != 0u) ? firstbitlow(m_p2.x) : (32u + firstbitlow(m_p2.y));
                    float ref_p2 = WaveReadLaneAt(sh0, l_p2);
                    bool  p2_var = WaveActiveAnyTrue(in_p2 && (sh0 != ref_p2));

                    sh_varies = in_p2 ? p2_var : p1_var;
                }
#endif
                if (sh_varies && need_p2_b)
                {
                    float bn_nb = tex_bn.Load(int4((int)((pix.x ^ 1u) & 63u), (int)(pix.y & 63u), 0, 0)).x;
                    float s_nb, c_nb;
                    compute_unit_turn_sincos(frac(bn_nb + bn_phase), s_nb, c_nb);

                    bool skip2 = skip_pcss;
#if USE_ALPHA == 1
                    if (any_colored && use_minmax_t41 && !skip2)
                    {
                        float2 mm = tex_minmax.SampleLevel(g_samp_point_clamp, sh_uv, 0.0f).xy;
                        if ((z_ref > (mm.y + 0.5f * sel_sz)) || !((z_ref - mm.x) * blk_scale > 2.0f))
                            skip2 = true;
                    }
#endif

                    float p2_sum;
                    float p2_avg = eval_pcf3(tex_sh, sh_uv, z_ref, float2(texel_x, texel_y), s_nb, c_nb, p2_sum);
                    if (skip2)
                    {
                        sh1 = p2_avg;
                    }
                    else
                    {
                        sh1 = (ndotl_pos && (p2_avg < 9.99999975e-05f))
                            ? 0.0f
                            : eval_pcss_8tap(tex_sh, sh_uv, z_ref, texel_x, ty_quarter, frad, blk_scale, cbias, pen_mask, s_nb, c_nb, ndotl_pos, p2_sum, p2_avg);
                    }
                }
            }
        }
#endif

#if USE_ALPHA == 0
        if (lane_alive && !is_pixel_b)
        {
            float cd_center = tex_cdepth.SampleLevel(g_samp_point_clamp, sh_uv, 0.0f).x;
            if (cd_center < z_ref)
                sh_rgb = tex_color.SampleLevel(g_samp_linear_clamp, sh_uv, 0.0f).xyz;
        }
#endif

        float fade_1 = saturate(fade_add + 1.0f);
        sh0    = saturate(sh0 + fade_add) * fade_1;
        sh1    = saturate(sh1 + fade_add) * fade_1;
        sh_rgb = saturate(sh_rgb + fade_add);
    }

    if (lane_alive && inst_backface_fade)
    {
        float t = saturate(5.0f * dot(N, sun_dir));
        float f = saturate(1.0f - (t * t) * (3.0f - 2.0f * t));
        sh0 *= f;
        sh1 *= f;
    }

#if USE_CHECKERBOARD == 1
    bool any_lit = lane_alive && ((sh0 > 9.99999975e-05f) || (sh1 > 9.99999975e-05f));
#else
    bool any_lit = lane_alive && (sh0 > 9.99999975e-05f);
#endif
    if (any_lit)
    {
        sh0 *= cloud_sh;
        sh1 *= cloud_sh;
    }

#if USE_CHECKERBOARD == 1
    any_lit = lane_alive && ((sh0 > 9.99999975e-05f) || (sh1 > 9.99999975e-05f));
#else
    any_lit = lane_alive && (sh0 > 9.99999975e-05f);
#endif
    float fade_1m = 1.0f - fade_c3;
    if (any_lit && ((tile_flags & 8196u) != 0u))
    {
        float rt_s = eval_rt_shadow(t0, pix, frame_idx, full_res_rt, ignore_fade, fade_1m, lin_z_sel);
        sh0 *= rt_s;
        sh1 *= rt_s;
    }

#if USE_CHECKERBOARD == 1
    bool do_cs = lane_alive && ((sh0 > 9.99999975e-05f) || (sh1 > 9.99999975e-05f));
#else
    bool do_cs = lane_alive && (sh0 > 9.99999975e-05f);
#endif

#if RAGE_CASC_W32_PAIR
    // SGPR-uniform dispatch check: probe mode bit 5 requires TG-uniform entry; fast path has zero barriers
    if ((b_y9.Load(252u) & 32u) != 0u)
    {
        float cs = eval_contact_shadows(
            t0, t1, pix, vp, lin_z0, N,
            bn_frac, fade_1m, stencil_packed, y9_48.w, in_p2, lin_idx, do_cs, true, is_pixel_b);
        if (do_cs) { sh0 *= cs; sh1 *= cs; }
    }
    else if (do_cs)
    {
        float cs = eval_contact_shadows(
            t0, t1, pix, vp, lin_z0, N,
            bn_frac, fade_1m, stencil_packed, y9_48.w, in_p2, lin_idx, true, false, is_pixel_b);
        sh0 *= cs;
        sh1 *= cs;
    }
#else
    if (do_cs)
    {
        float cs = eval_contact_shadows(
            t0, t1, pix, vp, lin_z0, N,
            bn_frac, fade_1m, stencil_packed, y9_48.w, in_p2, lin_idx, true, false, is_pixel_b);
        sh0 *= cs;
        sh1 *= cs;
    }
#endif

    if (!lane_alive)
        return res;

    float fade_to_1 = b_y9.Load<float>(88u);
    res.sh0       = sh0    + fade_to_1 * (1.0f - sh0);
    res.sh1       = sh1    + fade_to_1 * (1.0f - sh1);
    res.sh_rgb    = sh_rgb + fade_to_1 * (1.0f - sh_rgb);
    res.used_pcss = used_pcss;
    return res;
}

// ----------------------------------------------------------------------------
// Main Compute Entry Point
// ----------------------------------------------------------------------------
RAGE_CS_WAVESIZE
#if USE_CHECKERBOARD == 1
[numthreads(8, 16, 1)]
#else
[numthreads(16, 16, 1)]
#endif
void CS_ShadowRenderTiledCascades(
    uint3 gid  : SV_GroupID,
    uint  gidx : SV_GroupIndex)
{
    // Linearize SV_GroupIndex to match Xbox/Oracle wave-lane grouping (undoes RDNA4 2x2 quad-swizzle;
    // constant-folds under [WaveSize(64/32)], falls back to gidx on WARP wave=4 where 2x2 quads span rows)
    uint lin_idx = (WaveGetLaneCount() >= 32u)
                 ? ((WaveReadLaneFirst(gidx) & ~(WaveGetLaneCount() - 1u)) + WaveGetLaneIndex())
                 : gidx;
#if USE_CHECKERBOARD == 1
    uint ltx = lin_idx & 7u;
    uint lty = (lin_idx >> 3) & 15u;
#else
    uint ltx = lin_idx & 15u;
    uint lty = (lin_idx >> 4) & 15u;
#endif

    uint t0 = g_rage_table_base_bytes.x;
    uint t1 = g_rage_table_base_bytes.y;

    ByteAddressBuffer b_y1 = rage_raw_srv(t1, 1u);
    ByteAddressBuffer b_y4 = rage_raw_srv(t1, 4u);
    RageCBV b_y6 = rage_cbv(t1, 6u);
    RWBuffer<uint>    u_tile_list = ResourceDescriptorHeap[rage_table_view_slot(t0, 60u, RAGE_NULL_UAV_TYPED_UINT)];

    uint y6_word = b_y6.Load(0u);
    uint tile_word = 0u;
    if (WaveIsFirstLane())
    {
        uint tile_base = b_y1.Load((y6_word & 31u) << 3);
        tile_word = u_tile_list[tile_base + gid.x];
    }
    tile_word = WaveReadLaneFirst(tile_word);

    uint tile_x     = tile_word & 255u;
    uint tile_y     = (tile_word >> 8) & 255u;
    uint tile_flags = tile_word >> 16;
    uint tile_x_px  = tile_x << 4;
    uint tile_y_px  = tile_y << 4;

    float4 vp = asfloat(b_y4.Load4(68u));
    uint frame_idx = rage_raw_srv(t0, 10u).Load(1520u);

#if USE_CHECKERBOARD == 1
    uint lx0 = (ltx << 1) | ((frame_idx + lty) & 1u);
    uint pxA = tile_x_px + lx0;
    uint py  = tile_y_px + lty;
    bool in_bounds = ((float)pxA < vp.x && (float)py < vp.y);
#if !RAGE_CASC_W32_PAIR
    if (!in_bounds)
        return;
#endif
#else
    uint pxA = tile_x_px + ltx;
    uint py  = tile_y_px + lty;
    if (!((float)pxA < vp.x && (float)py < vp.y))
        return;
    bool in_bounds = true;
#endif

    uint tiles_x = ((uint)vp.x + 15u) >> 4;
    uint tiles_y = ((uint)vp.y + 15u) >> 4;

    uint portal_word = 0u;
#if USE_PPPC == 1
    if (WaveIsFirstLane())
    {
        uint portal_idx = 3u * tiles_x * tiles_y + tile_y * tiles_x + tile_x;
        portal_word = u_tile_list[portal_idx];
    }
    portal_word = WaveReadLaneFirst(portal_word);
#endif

    PixelShadowOut outA = eval_shadow_pixel(
        t0, t1, uint2(pxA, py), vp, tile_flags, frame_idx, y6_word, portal_word, false, lin_idx, in_bounds);

    RWTexture2D<float4> u_sh_scalar = ResourceDescriptorHeap[rage_table_view_slot(t0, 63u, RAGE_NULL_UAV_TEX2D)];
    RWTexture2D<float4> u_sh_color  = ResourceDescriptorHeap[rage_table_view_slot(t0, 62u, RAGE_NULL_UAV_TEX2D)];

#if USE_CHECKERBOARD == 1
    uint pxB = tile_x_px + (lx0 ^ 1u);
    float shB = outA.sh1;

    // Flush Pixel-A scalar + shared color outputs BEFORE dA/dB reduction & Pixel-B evaluation
    // (frees 4 VGPRs of outA.sh0 + outA.sh_rgb across WWM WaveActiveMin/Max & outB)
#if RAGE_CASC_W32_PAIR
    if (in_bounds)
    {
        float sA = sqrt(outA.sh0);
        float4 cA = float4(outA.sh_rgb, outA.sh_rgb.x);
        u_sh_scalar[uint2(pxA, py)] = float4(sA, sA, sA, sA);
        u_sh_color[uint2(pxA, py)]  = cA;
        u_sh_color[uint2(pxB, py)]  = cA;
    }
#else
    {
        float sA = sqrt(outA.sh0);
        float4 cA = float4(outA.sh_rgb, outA.sh_rgb.x);
        u_sh_scalar[uint2(pxA, py)] = float4(sA, sA, sA, sA);
        u_sh_color[uint2(pxA, py)]  = cA;
        u_sh_color[uint2(pxB, py)]  = cA;
        if (WaveActiveAnyTrue(outA.used_pcss != 0u) && WaveIsFirstLane())
        {
            uint flag_idx = 2u * tiles_x * tiles_y + tile_y * tiles_x + tile_x;
            u_tile_list[flag_idx] = u_tile_list[flag_idx] | 16384u;
        }
    }
#endif

    // Depth-discontinuity check on t0[37] between Pixel A and Pixel B
    Texture2D<float4> tex_d37 = ResourceDescriptorHeap[rage_table_view_slot(t0, 37u, RAGE_NULL_SRV_TEX2D)];
    float z_scale = b_y4.Load<float>(8u);
    float z_bm1   = b_y4.Load<float>(12u);
    float dA = in_bounds ? linearize_depth_exact(z_scale, z_bm1, tex_d37.Load(int3((int)pxA, (int)py, 0)).x) : 0.0f;
    float dB = in_bounds ? linearize_depth_exact(z_scale, z_bm1, tex_d37.Load(int3((int)pxB, (int)py, 0)).x) : 0.0f;

#if RAGE_CASC_W32_PAIR
    float w_min, w_max;
    {
        uint pair_id = lin_idx >> 6;
        uint slot_id = lin_idx >> 5;
        float h_min = WaveActiveMin(in_bounds ? min(dA, dB) :  1e30f);
        float h_max = WaveActiveMax(in_bounds ? max(dA, dB) : -1e30f);
        if (WaveIsFirstLane())
        {
            gs_dep[(slot_id << 1) + 0u] = h_min;
            gs_dep[(slot_id << 1) + 1u] = h_max;
        }
        GroupMemoryBarrierWithGroupSync();
        uint p_dep = pair_id << 2;
        w_min = min(gs_dep[p_dep + 0u], gs_dep[p_dep + 2u]);
        w_max = max(gs_dep[p_dep + 1u], gs_dep[p_dep + 3u]);
    }
#else
    float w_min = WaveActiveMin(min(dA, dB));
    float w_max = WaveActiveMax(max(dA, dB));
#endif
    bool same_depth = true;
    if (!(abs(1.0f - abs(w_max) * rcp(abs(w_min))) < 0.00999999978f))
    {
        same_depth = (abs(1.0f - abs(dB) * rcp(abs(dA))) <= 0.00999999978f);
    }

    bool eval_b = false;
    if (in_bounds && !same_depth)
    {
        if (rage_cbv(t1, 7u).Load(396u) == 0u)
        {
            eval_b = true;
        }
        else
        {
            uint tile_mask_bit = 0u;
            if (WaveIsFirstLane())
            {
                Texture2D<uint> tex_y5 = ResourceDescriptorHeap[rage_table_view_slot(t1, 5u, RAGE_NULL_SRV_TEX2D)];
                tile_mask_bit = (tex_y5.Load(int3((int)tile_x, (int)tile_y, 0)) >> 6) & 1u;
            }
            eval_b = (WaveReadLaneFirst(tile_mask_bit) != 0u);
        }
    }

#if RAGE_CASC_W32_PAIR
    uint tg_flags;
    {
        uint slot_id = lin_idx >> 5;
        uint lf = (WaveActiveAnyTrue(eval_b) ? 1u : 0u)
                | (WaveActiveAnyTrue(in_bounds && (outA.used_pcss != 0u)) ? 2u : 0u);
        if (WaveIsFirstLane()) gs_flg[slot_id] = lf;
        GroupMemoryBarrierWithGroupSync();
        tg_flags = gs_flg[0] | gs_flg[1] | gs_flg[2] | gs_flg[3];
    }
    if (((tg_flags & 2u) != 0u) && (lin_idx == 0u))
    {
        uint flag_idx = 2u * tiles_x * tiles_y + tile_y * tiles_x + tile_x;
        u_tile_list[flag_idx] = u_tile_list[flag_idx] | 16384u;
    }
    if ((tg_flags & 1u) != 0u)
    {
        PixelShadowOut outB = eval_shadow_pixel(
            t0, t1, uint2(pxB, py), vp, tile_flags, frame_idx, y6_word, portal_word, true, lin_idx, eval_b);
        if (eval_b) shB = outB.sh0;
    }

    if (in_bounds)
    {
        float sB = sqrt(shB);
        u_sh_scalar[uint2(pxB, py)] = float4(sB, sB, sB, sB);
    }
#else
    if (eval_b)
    {
        PixelShadowOut outB = eval_shadow_pixel(
            t0, t1, uint2(pxB, py), vp, tile_flags, frame_idx, y6_word, portal_word, true, lin_idx, true);
        shB = outB.sh0;
    }

    float sB = sqrt(shB);
    u_sh_scalar[uint2(pxB, py)] = float4(sB, sB, sB, sB);
#endif
#else
    float sA = sqrt(outA.sh0);
    u_sh_scalar[uint2(pxA, py)] = float4(sA, sA, sA, sA);
    u_sh_color[uint2(pxA, py)]  = float4(outA.sh_rgb, outA.sh_rgb.x);

    if (WaveActiveAnyTrue(outA.used_pcss != 0u) && WaveIsFirstLane())
    {
        uint flag_idx = 2u * tiles_x * tiles_y + tile_y * tiles_x + tile_x;
        u_tile_list[flag_idx] = u_tile_list[flag_idx] | 16384u;
    }
#endif
}
