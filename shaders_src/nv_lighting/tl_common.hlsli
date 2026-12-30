#ifndef NV_LIGHTING_TL_COMMON_HLSLI
#define NV_LIGHTING_TL_COMMON_HLSLI

// ============================================================================
// Clean-room Tiled Deferred Lighting (TL_PS_*) shared helpers
// Scope: shaders_src/nv_lighting/ only (Track 02). Zero runtime/global edits.
//
// Optimization toggles (independently measurable & CPU-verified equivalent):
//   TL_OPT_DEDUP_HANDLES : Reuse descriptor heap handles once per shader
//   TL_OPT_DEDUP_LOADS   : Eliminate exact-duplicate CBV/interior rawBufferLoads
//   TL_OPT_LIGHT_CACHE   : Load each 512B light's header fields once per iteration
//   TL_OPT_SAFE_MATH     : Use native uint div/mod for shadow atlas & clean algebra
// ============================================================================

#include "rage_abi.hlsli"

#ifndef TL_OPT_DEDUP_HANDLES
#define TL_OPT_DEDUP_HANDLES 1
#endif
#ifndef TL_OPT_DEDUP_LOADS
#define TL_OPT_DEDUP_LOADS 1
#endif
#ifndef TL_OPT_LIGHT_CACHE
#define TL_OPT_LIGHT_CACHE 1
#endif
#ifndef TL_OPT_SAFE_MATH
#define TL_OPT_SAFE_MATH 1
#endif

// 5 static samplers inherited verbatim from Oracle G6DX metadata (s0..s4, space0)
SamplerState g_tl_s0 : register(s0, space0);
SamplerState g_tl_s1 : register(s1, space0);
SamplerState g_tl_s2 : register(s2, space0);
SamplerState g_tl_s3 : register(s3, space0);
SamplerState g_tl_s4 : register(s4, space0);

// ---- Route A heap descriptor helpers ----
static inline Texture1D<float4> tl_tex1d(uint table_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_bytes, slot, RAGE_NULL_SRV_TEX1D)];
}

static inline Texture2D<float4> tl_tex2d(uint table_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_bytes, slot, RAGE_NULL_SRV_TEX2D)];
}

static inline Texture3D<float4> tl_tex3d(uint table_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_bytes, slot, RAGE_NULL_SRV_TEX3D)];
}

static inline Texture2DArray<float4> tl_tex2d_arr(uint table_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_bytes, slot, RAGE_NULL_SRV_TEX2D_ARR)];
}

static inline Buffer<float4> tl_tbuf_f4(uint table_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_bytes, slot, RAGE_NULL_SRV_TYPED_BUF)];
}

static inline Texture2D<float4> tl_bindless_tex2d(uint raw_slot)
{
    return ResourceDescriptorHeap[rage_bindless_view_slot(raw_slot, RAGE_NULL_SRV_TEX2D)];
}

static inline TextureCube<float4> tl_bindless_texcube(uint raw_slot)
{
    return ResourceDescriptorHeap[rage_bindless_view_slot(raw_slot, RAGE_NULL_SRV_TEXCUBE)];
}

// Guard against 0 * Inf = NaN matching GCN v_mul_legacy semantics when needed
static inline float tl_mul_z(float a, float b)
{
#if TL_OPT_SAFE_MATH
    return (a == 0.0f) ? 0.0f : (a * b);
#else
    return (a == 0.0f) ? 0.0f : (a * b);
#endif
}

static inline float tl_mul_zz(float a, float b)
{
    return (a == 0.0f || b == 0.0f) ? 0.0f : (a * b);
}

static inline float3 tl_normalize_safe(float3 v)
{
    float rlen = rsqrt(dot(v, v));
    return float3(
        (v.x == 0.0f) ? 0.0f : (v.x * rlen),
        (v.y == 0.0f) ? 0.0f : (v.y * rlen),
        (v.z == 0.0f) ? 0.0f : (v.z * rlen));
}

static inline float3 tl_normalize_safe_both(float3 v)
{
    float rlen = rsqrt(dot(v, v));
    return float3(
        tl_mul_zz(v.x, rlen),
        tl_mul_zz(v.y, rlen),
        tl_mul_zz(v.z, rlen));
}

// ---- GBuffer decoding ----
static inline float3 tl_decode_oct12_normal(float3 gba)
{
    uint b0 = uint(gba.x * 255.0f);
    uint b1 = uint(gba.y * 255.0f);
    uint b2 = uint(gba.z * 255.0f);
    uint packed = b0 | (b1 << 8) | (b2 << 16);
    uint qx = packed & 4095u;
    uint qy = (packed >> 12) & 4095u;

    const float kScale = asfloat(0x3a000801u); // 2.0f / 4095.0f
    float2 oct = mad(float2(float(qx), float(qy)), kScale, -1.0f);
    float nz = (1.0f - abs(oct.x)) - abs(oct.y);
    float t  = saturate(-nz);
    float nx = oct.x + ((oct.x >= 0.0f) ? -t : t);
    float ny = oct.y + ((oct.y >= 0.0f) ? -t : t);
    return tl_normalize_safe(float3(nx, ny, nz));
}

static inline float3 tl_decode_f0_quad(float3 c)
{
    float3 c2 = c * c;
    return c2 * (2.0f - c2);
}

static inline float3 tl_sample_albedo_lut16(Texture2D<float4> lut, float3 uvw)
{
    float z_scaled = max(0.0f, 15.0f * uvw.z);
    float z0 = floor(z_scaled);
    float zf = frac(z_scaled);
    float u_base = mad(uvw.x, 0.05859375f, 0.001953125f);
    float v_coord = mad(uvw.y, 0.9375f, 0.03125f);
    float u0 = mad(0.0625f, z0, u_base);
    float u1 = mad(0.0625f, z0 + 1.0f, u_base);
    float3 s0 = lut.SampleLevel(g_tl_s1, float2(u0, v_coord), 0.0f).rgb;
    float3 s1 = lut.SampleLevel(g_tl_s1, float2(u1, v_coord), 0.0f).rgb;
    return lerp(s0, s1, zf) * asfloat(0x3ea2f983u); // * (1/PI)
}

static inline float tl_linearize_depth(float raw_d, float near_p, float far_p)
{
    float diff = far_p - near_p;
    float prod = far_p * near_p;
    float inv_denom = rcp(mad(diff, raw_d, near_p));
    return (prod == 0.0f) ? 0.0f : (prod * inv_denom);
}

// ---- Underwater surface darkening of F0 ----
static inline float3 tl_underwater_f0_adjust(float3 f0)
{
    float3 s = sqrt(f0);
    float3 num = mad(2.32999992f, s, -0.330000043f);
    float3 den = mad(-0.330000043f, s, 2.32999992f);
    float3 inv_den = rcp(den);
    float3 q = float3(
        saturate(tl_mul_zz(num.x, inv_den.x)),
        saturate(tl_mul_zz(num.y, inv_den.y)),
        saturate(tl_mul_zz(num.z, inv_den.z)));
    return q * q;
}

// ---- Interior room lookup helper ----
static inline uint tl_lookup_room_id(ByteAddressBuffer buf_ent, uint id16)
{
    return buf_ent.Load(id16 * 48u + 12u) >> 16;
}

// ---- Caustics bilateral upsample + animated dual-layer wave sample (shared by Channel A and B) ----
static inline float2 tl_eval_caustics_channel(
    uint ud0,
    ByteAddressBuffer cb_def,
    ByteAddressBuffer cb_global,
    ByteAddressBuffer cb_gi,
    Texture2D<float4> t_half_depth,
    uint2 px,
    float2 px_f,
    float2 screen_wh,
    float lin_z,
    float near_p,
    float far_minus_near,
    float near_times_far,
    float2 caustic_strength,
    float3 p_world,
    float3 N,
    uint4 g_raw,
    float4 c_mask,
    float4 c_aux,
    bool any_active_branch)
{
    // Depth-aware 2x2 bilateral filter over half-res caustic masks
    uint2 max_xy = uint2(screen_wh - 1.0f);
    uint2 base_xy = px & ~1u;
    uint2 c0 = min(base_xy, max_xy);
    uint2 c1 = min(base_xy + 2u, max_xy);

    float d_br = t_half_depth.Load(int3(c1.x, c1.y, 0)).x;
    float d_tl = t_half_depth.Load(int3(c0.x, c0.y, 0)).x;
    float d_bl = t_half_depth.Load(int3(c0.x, c1.y, 0)).x;
    float d_tr = t_half_depth.Load(int3(c1.x, c0.y, 0)).x;

    float2 f_half = frac(px_f * 0.5f);
    float2 inv_f  = 1.0f - f_half;
    float w_br = f_half.y * f_half.x;
    float w_bl = inv_f.x  * f_half.y;
    float w_tl = inv_f.y  * inv_f.x;
    float w_tr = inv_f.y  * f_half.x;

    float2 cb_caust = asfloat(cb_def.Load2(484u));
    float z_thresh = 0.125f * max(asfloat(0x3727c5acu), lin_z);

    float lz_br = near_times_far * rcp(mad(far_minus_near, d_br, near_p));
    float lz_tl = near_times_far * rcp(mad(far_minus_near, d_tl, near_p));
    float lz_bl = near_times_far * rcp(mad(far_minus_near, d_bl, near_p));
    float lz_tr = near_times_far * rcp(mad(far_minus_near, d_tr, near_p));

    float v_br = (abs(lz_br - lin_z) < z_thresh && any_active_branch) ? 1.0f : 0.0f;
    float v_tl = (abs(lz_tl - lin_z) < z_thresh && any_active_branch) ? 1.0f : 0.0f;
    float v_bl = (abs(lz_bl - lin_z) < z_thresh && any_active_branch) ? 1.0f : 0.0f;
    float v_tr = (abs(lz_tr - lin_z) < z_thresh && any_active_branch) ? 1.0f : 0.0f;

    float wb_br = w_br * v_br;
    float wb_tl = w_tl * v_tl;
    float wb_bl = w_bl * v_bl;
    float wb_tr = w_tr * v_tr;
    float w_sum = (wb_br + wb_bl) + (wb_tl + wb_tr);
    float inv_w = rcp(w_sum);

    // 6-bit depth/thickness channel unpacked from low 6 bits of gathered uints (order: bl=x, br=y, tr=z, tl=w)
    const float kInv63 = asfloat(0x3c820821u);
    float d6_bl = saturate(float(g_raw.x & 63u) * kInv63);
    float d6_br = saturate(float(g_raw.y & 63u) * kInv63);
    float d6_tr = saturate(float(g_raw.z & 63u) * kInv63);
    float d6_tl = saturate(float(g_raw.w & 63u) * kInv63);

    float sum_d6  = mad(d6_tr, wb_tr, mad(d6_tl, wb_tl, mad(d6_bl, wb_bl, d6_br * wb_br)));
    float sum_m   = mad(c_mask.z, wb_tr, mad(c_mask.w, wb_tl, mad(c_mask.x, wb_bl, c_mask.y * wb_br)));
    float sum_aux = mad(c_aux.z, wb_tr, mad(c_aux.w, wb_tl, mad(c_aux.x, wb_bl, c_aux.y * wb_br)));

    float f_d6  = saturate((sum_d6 == 0.0f) ? 0.0f : (sum_d6 * inv_w));
    float f_inv = saturate((-sum_d6 == 0.0f) ? 1.0f : mad(-sum_d6, inv_w, 1.0f));
    float f_m   = saturate((sum_m == 0.0f) ? 0.0f : (sum_m * inv_w));
    float f_aux = saturate((sum_aux == 0.0f) ? 0.0f : (sum_aux * inv_w));

    float q = f_d6 + asfloat(0x3e4ccccdu); // + 0.2f
    float atten_curve = mad(rcp(q * q), asfloat(0x3d23d70au), asfloat(0xbcea4a8cu)); // 0.04/q^2 - 0.0286
    float atten = mad(cb_caust.y, atten_curve - f_inv, f_inv);

    float out_c0 = (caustic_strength.x * f_m) * atten;
    float out_c1 = caustic_strength.y * (f_inv * f_aux);

    if (out_c0 > 0.0f || out_c1 > 0.0f)
    {
        float nz_w = saturate((abs(N.z) - 0.5f) * 2.0f);
        float nx_w = saturate((abs(N.x) - 0.5f) * 2.0f);
        float ny_w = saturate((abs(N.y) - 0.5f) * 2.0f);
        float z_proj = (p_world.z == 0.0f) ? 0.0f : (exp2(mad(-cb_caust.x, f_d6, -0.5f)) * p_world.z);

        uint frame_idx = cb_global.Load(1520u) & 63u;
        float time_s = asfloat(cb_global.Load(1544u));
        float jitter = float(frame_idx) * asfloat(0x40b2d2d8u); // 5.58823776
        float ign_in = mad(asfloat(0x3d897143u), px_f.x + jitter, asfloat(0x3bbf4590u) * (px_f.y + jitter));
        float ign = frac(asfloat(0x4253ee82u) * frac(ign_in));

        float w_xy = nx_w + ny_w;
        float r_pick = (w_xy + nz_w) * ign;
        float uv_a = (r_pick < nx_w) ? p_world.y : p_world.x;
        float uv_b = (r_pick < w_xy) ? z_proj : p_world.y;

        float caust_gain = asfloat(cb_gi.Load(1884u));
        float4 gi1892 = asfloat(cb_gi.Load4(1892u));
        float gi_mip_s = asfloat(cb_gi.Load(2764u));

        float phase = time_s * asfloat(0x3cc391d1u); // 0.0238732416
        float freq = gi1892.x;
        float u_base = freq * uv_a;
        float v_scroll = mad(freq, uv_b, phase);
        float2 flow = tl_tex2d(ud0, 84u).SampleLevel(
            g_tl_s2, float2(u_base * asfloat(0x3d99999au), v_scroll * asfloat(0x3d99999au)), 0.0f).yz;

        float lod = max(0.0f, log2(mad(gi_mip_s * f_d6, gi1892.z, 1.0f)));
        Texture2D<float4> t_caust = tl_tex2d(ud0, 155u);
        float2 uv0 = float2(mad(freq, uv_a, 0.5f) - phase - flow.x, mad(freq, uv_b, 0.5f) - flow.y);
        float2 uv1 = float2(mad(freq, uv_a, phase) + flow.x, mad(freq, uv_b, flow.y));
        float wave = 0.5f * (t_caust.SampleLevel(g_tl_s2, uv0, lod).z + t_caust.SampleLevel(g_tl_s2, uv1, lod).z);
        float mod = caust_gain * wave;
        out_c0 *= mod;
        out_c1 *= mod;
    }

    return float2(out_c0, out_c1);
}

// ---- Cube-face reprojection shared by Sphere & Capsule env-map reflection ----
static inline float3 tl_reproject_cube_dir(float3 d)
{
    float3 ad = abs(d);
    bool z_dom = (ad.z >= ad.x) && (ad.z >= ad.y);
    bool y_dom = (ad.y >= ad.x);

    float major = z_dom ? d.z : (y_dom ? d.y : d.x);
    float inv_2m = rcp(abs(major * 2.0f));

#if TL_OPT_SAFE_MATH
    // Branchless face selection & coordinate reprojection (eliminates ~18 divergent BBs)
    float tc_u = z_dom ? ((d.z < 0.0f) ? -d.x : d.x)
                       : (y_dom ? d.x : ((d.x < 0.0f) ? d.z : -d.z));
    float tc_v = z_dom ? -d.y
                       : (y_dom ? ((d.y < 0.0f) ? -d.z : d.z) : -d.y);
    uint face = z_dom ? ((d.z < 0.0f) ? 5u : 4u)
                      : (y_dom ? ((d.y < 0.0f) ? 3u : 2u) : ((d.x < 0.0f) ? 1u : 0u));

    float su = mad(tc_u, inv_2m, 1.5f) * 2.0f - 3.0f;
    float sv = mad(tc_v, inv_2m, 1.5f) * 2.0f - 3.0f;

    float rx = (face == 0u) ? 1.0f : ((face == 1u) ? -1.0f : ((face == 5u) ? -su : su));
    float ry = (face == 2u) ? 1.0f : ((face == 3u) ? -1.0f : -sv);
    float rz = (face == 0u) ? -su  : ((face == 1u) ? su :
               ((face == 2u) ? sv  : ((face == 3u) ? -sv : ((face == 4u) ? 1.0f : -1.0f))));
    return float3(rx, ry, rz);
#else
    float tc_u, tc_v;
    uint face;
    if (z_dom)
    {
        tc_u = (d.z < 0.0f) ? -d.x : d.x;
        tc_v = -d.y;
        face = (d.z < 0.0f) ? 5u : 4u;
    }
    else if (y_dom)
    {
        tc_u = d.x;
        tc_v = (d.y < 0.0f) ? -d.z : d.z;
        face = (d.y < 0.0f) ? 3u : 2u;
    }
    else
    {
        tc_u = (d.x < 0.0f) ? d.z : -d.z;
        tc_v = -d.y;
        face = (d.x < 0.0f) ? 1u : 0u;
    }

    float su = mad(tc_u, inv_2m, 1.5f) * 2.0f - 3.0f;
    float sv = mad(tc_v, inv_2m, 1.5f) * 2.0f - 3.0f;

    float rx, ry, rz;
    if (face == 0u)      { rx =  1.0f; ry = -sv;   rz = -su;   }
    else if (face == 1u) { rx = -1.0f; ry = -sv;   rz =  su;   }
    else if (face == 2u) { rx =  su;   ry =  1.0f; rz =  sv;   }
    else if (face == 3u) { rx =  su;   ry = -1.0f; rz = -sv;   }
    else if (face == 4u) { rx =  su;   ry = -sv;   rz =  1.0f; }
    else                 { rx = -su;   ry = -sv;   rz = -1.0f; }
    return float3(rx, ry, rz);
#endif
}

// ---- Exact degree-4 Horner acos polynomial (used by Rectangular Area Light solid angle) ----
static inline float tl_acos_poly(float x)
{
    float ax = abs(x);
    float p = mad(asfloat(0xbb8edf71u), ax, asfloat(0x3c9f7a3du));
    p = mad(p, ax, asfloat(0xbd38da84u));
    p = mad(p, ax, asfloat(0x3db42b3cu));
    p = mad(p, ax, asfloat(0xbe5bae85u));
    p = mad(p, ax, asfloat(0x3fc90fdbu));
    float sq = sqrt(1.0f - ax);
    float pos_branch = mad(-p, sq, asfloat(0x40490fdbu));
    float neg_branch = (p == 0.0f) ? 0.0f : (p * sq);
    return (x < 0.0f) ? neg_branch : pos_branch;
}

// ---- Shadow mask evaluation (coarse tile + fine packed 4-bit/8-bit atlas) ----
static inline float tl_eval_shadow_mask(
    ByteAddressBuffer cb_def,
    ByteAddressBuffer buf_sh_off,
    Texture2D<float4> t_sh_coarse,
    Texture2D<float4> t_sh_fine,
    uint shadow_slot,
    int2 px_i,
    uint pack_flag,
    uint atlas_stride)
{
    int2 sh_off = asint(buf_sh_off.Load2(shadow_slot << 3));
    int2 spx = px_i + sh_off;
    bool is_4bit = ((pack_flag & 1u) == 1u);

    // Signed division by 8 toward zero (matches Oracle ashr/lshr bias)
    int2 tile_xy = spx / 8;
    uint coarse = asuint(t_sh_coarse.Load(int3(tile_xy, 0)).x);

    float sh_even, sh_odd;
    if (coarse <= 255u)
    {
        float denom = is_4bit ? 15.0f : 255.0f;
        float val = (coarse == 0u) ? 0.0f : (float(coarse) * rcp(denom));
        sh_even = val;
        sh_odd  = val;
    }
    else
    {
        uint tile_idx = coarse - 256u;
#if TL_OPT_DEDUP_LOADS
        uint stride = atlas_stride;
#else
        uint stride = cb_def.Load(80u);
#endif
        uint x_div  = is_4bit ? 2u : 1u;
        uint tile_w = is_4bit ? 4u : 8u;
        uint x_mask = is_4bit ? 3u : 7u;

        // Exact integer division/modulo (eliminates Oracle's 64-bit mulhi + w32 34-inst refine_rcp!)
        uint row = tile_idx / stride;
        uint col = tile_idx - row * stride;
        uint x_sub = uint(px_i.x) / x_div;
        uint tx = col * tile_w + (x_sub & x_mask);
        uint ty = (row << 3) | (uint(px_i.y) & 7u);
        uint packed = asuint(t_sh_fine.Load(int3(int(tx), int(ty), 0)).x);

        if (is_4bit)
        {
            sh_even = float(packed & 15u) * asfloat(0x3d888889u);
            sh_odd  = float((packed >> 4) & 15u) * asfloat(0x3d888889u);
        }
        else
        {
            float v = float(packed) * asfloat(0x3b808081u);
            sh_even = v;
            sh_odd  = v;
        }
    }
    return ((uint(px_i.x) & 1u) == 1u) ? sh_odd : sh_even;
}

// ---- Standard PBR BRDF evaluation (Disney/Burley diffuse + GGX + Area Norm + Multi-Scattering) ----
struct TlBrdfAccum
{
    float3 diff;
    float3 spec;
    float3 aux_diff;
};

static inline void tl_eval_brdf_standard(
    inout TlBrdfAccum acc,
    float alpha,
    float v_smith,
    float NdotV,
    float3 f0,
    float f0_lum,
    float3 diff_lut_inv_pi,
    float NdotL_diff,
    float NdotL_spec,
    float LdotH_diff,
    float NdotH_spec,
    float LdotH_spec,
    float area_norm_param,
    float atten_diff_vis,
    float atten_spec,
    float aux_scale,
    float3 light_col_diff,
    float3 light_col_spec)
{
    // 1. Disney/Burley-style diffuse retro-reflection with alpha-dependent energy scaling
    float one_m_nv = 1.0f - NdotV;
    float one_m_nl = 1.0f - NdotL_diff;
    float nv2 = one_m_nv * one_m_nv;
    float nl2 = one_m_nl * one_m_nl;
    float nv5 = (nv2 * nv2) * one_m_nv;
    float nl5 = (nl2 * nl2) * one_m_nl;

    float two_a = alpha + alpha;
    float lh2 = LdotH_diff * LdotH_diff;
    float fd90_m1 = mad(alpha, 0.5f, -1.0f);
    float f_base = mad(nl5, fd90_m1, 1.0f) * mad(fd90_m1, nv5, 1.0f);
    float retro_k = mad(lh2, two_a, -1.0f);
    float retro_sum = mad(retro_k * nv5, nl5, nl5 + nv5);
    float diff_raw = mad(retro_sum, lh2 * two_a, f_base);
    float diff_brdf = mad(asfloat(0xbeaced5au), alpha, 1.0f) * diff_raw * asfloat(0x3ea2f983u);

    // 2. GGX NDF + Height-Correlated Smith GGX Visibility + Area-Light Normalization
    float a2 = alpha * alpha;
    float one_m_a2 = mad(-alpha, alpha, 1.0f);
    float nh_a = NdotH_spec * alpha;
    float one_m_nh2 = mad(-NdotH_spec, NdotH_spec, 1.0f);
    float ndf_den = mad(nh_a, nh_a, one_m_nh2);
    float ndf_q = (alpha == 0.0f) ? 0.0f : (alpha * rcp(ndf_den));
    float ndf_term = (ndf_q * ndf_q) * (NdotL_spec * asfloat(0x3ea2f983u));

    float l_smith = sqrt(mad(NdotL_spec * NdotL_spec, one_m_a2, a2));
    float vis_den = mad(l_smith, NdotV, NdotL_spec * v_smith);
    float vis_half = 0.5f * rcp(vis_den);
    float spec_core = (ndf_term == 0.0f) ? 0.0f : (ndf_term * vis_half);

    float lh_eps = LdotH_spec + asfloat(0x3a83126fu); // + 0.001f
    float an_num = lh_eps * a2;
    float an_den = mad(0.25f * area_norm_param, mad(3.0f, alpha, area_norm_param), an_num);
    float area_norm = (an_num == 0.0f) ? 0.0f : (an_num * rcp(an_den));
    float spec_scalar = (spec_core == 0.0f) ? 0.0f : (spec_core * area_norm);

    // 3. Schlick Fresnel (grazing F90 = f0_lum)
    float one_m_lh = 1.0f - LdotH_spec;
    float lh_s2 = one_m_lh * one_m_lh;
    float lh_s5 = (lh_s2 * lh_s2) * one_m_lh;
    float3 F = mad(lh_s5, f0_lum - f0, f0);

    // 4. Kulla-Conty / Turquin Multi-Scattering polynomial energy compensation
    float pa = mad(alpha, asfloat(0x3f3bc212u), asfloat(0xc02784cbu));
    pa = mad(pa, alpha, asfloat(0x403168f1u));
    pa = mad(pa, alpha, asfloat(0xbe4fa051u));
    float pn = mad(NdotL_spec, asfloat(0x4090924fu), asfloat(0xc15b4140u));
    pn = mad(pn, NdotL_spec, asfloat(0x417e370du));
    pn = mad(pn, NdotL_spec, asfloat(0xc111d1a2u));
    pn = mad(pn, NdotL_spec, asfloat(0x404615a0u));
    float E_val = mad((asfloat(0xbfbacd9fu) * alpha * pa) * NdotL_spec, pn, 1.0f);
    float ms_k = rcp(E_val) - 1.0f;
    float3 ms_comp = mad(ms_k, f0, 1.0f);

    float3 spec_f = F * spec_scalar;
    float3 spec_brdf = float3(
        (spec_f.x == 0.0f) ? 0.0f : (spec_f.x * ms_comp.x),
        (spec_f.y == 0.0f) ? 0.0f : (spec_f.y * ms_comp.y),
        (spec_f.z == 0.0f) ? 0.0f : (spec_f.z * ms_comp.z));

    float3 one_m_F = 1.0f - F;
    acc.diff     = mad(light_col_diff * atten_diff_vis, diff_brdf * one_m_F, acc.diff);
    acc.aux_diff = mad(diff_lut_inv_pi * one_m_F, aux_scale, acc.aux_diff);
    acc.spec     = mad(light_col_spec * spec_brdf, atten_spec, acc.spec);
}

// ---- Thin-slab Henyey-Greenstein Translucency parameters & BRDF (Units 3 & 4) ----
struct TlTransParams
{
    float trans_coeff; // Kubelka-Munk thin-slab transmission scalar (0 => opaque fallback)
    float diff_scale;  // 1.0 - 0.6 * saturate(2 * trans_mask)
    float hg_t;        // saturate(2 * (trans_mask - 0.5))
    float hg_g;        // 0.9 * hg_t
};

static inline TlTransParams tl_decode_translucency(float gb73_w, float gb94_w, float gb125_y)
{
    TlTransParams tp;
    uint mat_sub = uint(gb73_w * 255.0f) & 31u;
    float t_raw = gb94_w;
    if (mat_sub == 27u)
    {
        t_raw = float((uint(gb94_w * 255.0f) >> 4) & 15u) * asfloat(0x3d888889u);
    }
    float trans_mask = saturate(t_raw * (1.0f - gb125_y));
    float trans_t2   = saturate(trans_mask + trans_mask);
    float trans_sc   = asfloat(0x3e4ccccdu) * trans_mask; // 0.2f * trans_mask

    tp.trans_coeff = 0.0f;
    if (trans_sc > 0.0f)
    {
        float sc = max(asfloat(0x38d1b717u), trans_sc);
        float e_arg = mad(trans_t2 * trans_t2, asfloat(0x3dbb208eu), asfloat(0xbdc4f9d9u)) * rcp(sc);
        float e_val = exp2(e_arg);
        tp.trans_coeff = (0.25f * e_val) * mad(e_val, e_val, 3.0f);
    }
    tp.diff_scale = mad(asfloat(0xbf19999au), trans_t2, 1.0f);
    tp.hg_t       = saturate((trans_mask - 0.5f) * 2.0f);
    tp.hg_g       = asfloat(0x3f666666u) * tp.hg_t;
    return tp;
}

static inline void tl_eval_brdf_translucency(
    inout TlBrdfAccum acc,
    TlTransParams tp,
    float alpha,
    float v_smith,
    float NdotV,
    float3 f0,
    float f0_lum,
    float3 diff_lut_inv_pi,
    float NdotL_diff,
    float NdotL_spec,
    float LdotH_diff,
    float NdotH_spec,
    float LdotH_spec,
    float VdotL_back,
    float area_norm_param,
    float atten_diff_vis,
    float atten_back_scaled,
    float atten_spec,
    float aux_scale,
    float3 light_col_diff,
    float3 light_col_spec)
{
    // 1. Disney/Burley diffuse (with fd90_m1 = -0.5 when translucent)
    float one_m_nv = 1.0f - NdotV;
    float one_m_nl = 1.0f - NdotL_diff;
    float nv2 = one_m_nv * one_m_nv;
    float nl2 = one_m_nl * one_m_nl;
    float nv5 = (nv2 * nv2) * one_m_nv;
    float nl5 = (nl2 * nl2) * one_m_nl;

    float two_a = alpha + alpha;
    float lh2 = LdotH_diff * LdotH_diff;
    float fd90_m1 = (tp.trans_coeff == 0.0f) ? mad(alpha, 0.5f, -1.0f) : -0.5f;
    float f_base = mad(nl5, fd90_m1, 1.0f) * mad(fd90_m1, nv5, 1.0f);
    float retro_k = mad(lh2, two_a, -1.0f);
    float retro_sum = mad(retro_k * nv5, nl5, nl5 + nv5);
    float diff_raw = mad(retro_sum, lh2 * two_a, f_base);
    float diff_brdf = mad(asfloat(0xbddc2d7du), alpha, asfloat(0x3ea2f983u)) * diff_raw;

    // 2. Henyey-Greenstein thin-slab back-face transmission lobe
    float  trans_brdf = 0.0f;
    float3 diff_lut_eff = diff_lut_inv_pi;
    if (tp.trans_coeff > 0.0f)
    {
        diff_brdf *= tp.diff_scale;
        diff_lut_eff = diff_lut_inv_pi * tp.diff_scale;

        float g2_p1 = mad(tp.hg_g, tp.hg_g, 1.0f);
        float two_g = asfloat(0x3fe66666u) * tp.hg_t;
        float hg_den = exp2(1.5f * log2(mad(two_g, VdotL_back, g2_p1)));
        float hg_phase = mad(mad(-tp.hg_g, tp.hg_g, 1.0f), rcp(hg_den), 2.0f);
        float t_pre = ((asfloat(0x3ea2f983u) * tp.trans_coeff) * mad(asfloat(0xbf5410bbu), tp.hg_t, 1.0f)) * f_base;
        trans_brdf = (t_pre == 0.0f) ? 0.0f : (t_pre * hg_phase);
    }

    // 3. GGX NDF + Height-Correlated Smith GGX Visibility + Area-Light Normalization
    float a2 = alpha * alpha;
    float one_m_a2 = mad(-alpha, alpha, 1.0f);
    float nh_a = NdotH_spec * alpha;
    float one_m_nh2 = mad(-NdotH_spec, NdotH_spec, 1.0f);
    float ndf_den = mad(nh_a, nh_a, one_m_nh2);
    float ndf_q = (alpha == 0.0f) ? 0.0f : (alpha * rcp(ndf_den));
    float ndf_term = (ndf_q * ndf_q) * (NdotL_spec * asfloat(0x3ea2f983u));

    float l_smith = sqrt(mad(NdotL_spec * NdotL_spec, one_m_a2, a2));
    float vis_den = mad(l_smith, NdotV, NdotL_spec * v_smith);
    float vis_half = 0.5f * rcp(vis_den);
    float spec_core = (ndf_term == 0.0f) ? 0.0f : (ndf_term * vis_half);

    float lh_eps = LdotH_spec + asfloat(0x3a83126fu);
    float an_num = lh_eps * a2;
    float an_den = mad(0.25f * area_norm_param, mad(3.0f, alpha, area_norm_param), an_num);
    float area_norm = (an_num == 0.0f) ? 0.0f : (an_num * rcp(an_den));
    float spec_scalar = (spec_core == 0.0f) ? 0.0f : (spec_core * area_norm);

    // 4. Schlick Fresnel + Kulla-Conty Multi-Scattering
    float one_m_lh = 1.0f - LdotH_spec;
    float lh_s2 = one_m_lh * one_m_lh;
    float lh_s5 = (lh_s2 * lh_s2) * one_m_lh;
    float3 F = mad(lh_s5, f0_lum - f0, f0);

    float pa = mad(alpha, asfloat(0x3f3bc212u), asfloat(0xc02784cbu));
    pa = mad(pa, alpha, asfloat(0x403168f1u));
    pa = mad(pa, alpha, asfloat(0xbe4fa051u));
    float pn = mad(NdotL_spec, asfloat(0x4090924fu), asfloat(0xc15b4140u));
    pn = mad(pn, NdotL_spec, asfloat(0x417e370du));
    pn = mad(pn, NdotL_spec, asfloat(0xc111d1a2u));
    pn = mad(pn, NdotL_spec, asfloat(0x404615a0u));
    float E_val = mad((asfloat(0xbfbacd9fu) * alpha * pa) * NdotL_spec, pn, 1.0f);
    float ms_k = rcp(E_val) - 1.0f;
    float3 ms_comp = mad(ms_k, f0, 1.0f);

    float3 spec_f = F * spec_scalar;
    float3 spec_brdf = float3(
        (spec_f.x == 0.0f) ? 0.0f : (spec_f.x * ms_comp.x),
        (spec_f.y == 0.0f) ? 0.0f : (spec_f.y * ms_comp.y),
        (spec_f.z == 0.0f) ? 0.0f : (spec_f.z * ms_comp.z));

    float3 one_m_F = 1.0f - F;
    float  trans_term = trans_brdf * atten_back_scaled;
    float3 diff_comb = mad(one_m_F * diff_brdf, atten_diff_vis, trans_term);
    acc.diff     = mad(diff_comb, light_col_diff, acc.diff);
    acc.aux_diff = mad(diff_lut_eff * one_m_F, aux_scale, acc.aux_diff);
    acc.spec     = mad(light_col_spec * spec_brdf, atten_spec, acc.spec);
}

// ---- Estevez & Kulla (2017) Charlie Microfiber Sheen helpers & BRDF (Units 7 & 8) ----
static inline float tl_charlie_lambda(float x, float sheen_alpha)
{
    float one_m_a = 1.0f - sheen_alpha;
    float r = mad(-one_m_a, one_m_a, 1.0f);
    float a = mad(r, asfloat(0xc071bda0u), asfloat(0x41ca9893u)); // 25.3245 - 3.7772*r
    float b = mad(r, asfloat(0x3f0169c0u), asfloat(0x4054c227u)); // 3.32435 + 0.50552*r
    float c = mad(r, asfloat(0x3cf78ff0u), asfloat(0x3e2c0ad0u)); // 0.16801 + 0.03022*r
    float d = mad(r, asfloat(0xbf3423b8u), asfloat(0xbfa31023u)); // -1.27393 - 0.70367*r
    float e_r = asfloat(0x3f0a0470u) * r;                         // 0.53913*r
    float e = e_r + asfloat(0xc09b826bu);                         // -4.85967 + 0.53913*r

    float L_val;
    if (x < 0.5f)
    {
        float denom = mad(b, exp2(log2(x) * c), 1.0f);
        L_val = mad(a, rcp(denom), mad(d, x, e));
    }
    else
    {
        float omx = 1.0f - x;
        float L_half = mad(a, rcp(mad(b, exp2(-c), 1.0f)),
                           mad(asfloat(0xbeb423b8u), r, e_r + asfloat(0xc0afe46fu)));
        float d1 = mad(b, exp2(tl_mul_z(c, log2(omx))), 1.0f);
        float base = mad(2.0f, L_half, mad(-d, omx, asfloat(0x409b826bu) - e_r));
        L_val = mad(-a, rcp(d1), base);
    }
    return exp2(asfloat(0x3fb8aa3bu) * L_val);
}

static inline TlTransParams tl_decode_sheen_trans(float gb94_w, float inv_thick)
{
    TlTransParams tp;
    tp.trans_coeff = 0.0f;
    tp.diff_scale  = 1.0f;
    tp.hg_t        = 0.0f;
    tp.hg_g        = 0.0f;
    if (gb94_w > 0.0f)
    {
        float trans_mask = saturate(gb94_w * inv_thick);
        float trans_t2   = saturate(trans_mask + trans_mask);
        float trans_sc   = asfloat(0x3e4ccccdu) * trans_mask;
        if (trans_sc > 0.0f)
        {
            float sc = max(asfloat(0x38d1b717u), trans_sc);
            float e_arg = mad(trans_t2 * trans_t2, asfloat(0x3dbb208eu), asfloat(0xbdc4f9d9u)) * rcp(sc);
            float e_val = exp2(e_arg);
            tp.trans_coeff = (0.25f * e_val) * mad(e_val, e_val, 3.0f);
        }
        tp.diff_scale = mad(asfloat(0xbf19999au), trans_t2, 1.0f);
        tp.hg_t       = saturate((trans_mask - 0.5f) * 2.0f);
        tp.hg_g       = asfloat(0x3f666666u) * tp.hg_t;
    }
    return tp;
}

static inline void tl_eval_brdf_sheen(
    inout TlBrdfAccum acc,
    TlTransParams tp,
    bool has_trans_flag,
    float3 sheen_col,
    float sheen_alpha,
    float sheen_lambda_v,
    float sheen_dfg_w,
    float alpha,
    float v_smith,
    float NdotV,
    float3 f0,
    float f0_lum,
    float3 diff_lut_inv_pi,
    float NdotL_diff,
    float NdotL_spec,
    float LdotH_diff,
    float NdotH_spec,
    float LdotH_spec,
    float VdotL_back,
    float area_norm_param,
    float atten_diff_vis,
    float atten_back_scaled,
    float atten_spec,
    float aux_scale,
    float3 light_col_diff,
    float3 light_col_spec)
{
    // 1. Disney/Burley diffuse + optional HG thin-slab transmission
    float one_m_nv = 1.0f - NdotV;
    float one_m_nl = 1.0f - NdotL_diff;
    float nv2 = one_m_nv * one_m_nv;
    float nl2 = one_m_nl * one_m_nl;
    float nv5 = (nv2 * nv2) * one_m_nv;
    float nl5 = (nl2 * nl2) * one_m_nl;

    float two_a = alpha + alpha;
    float lh2 = LdotH_diff * LdotH_diff;
    float fd90_m1 = (tp.trans_coeff == 0.0f) ? mad(alpha, 0.5f, -1.0f) : -0.5f;
    float f_base = mad(nl5, fd90_m1, 1.0f) * mad(fd90_m1, nv5, 1.0f);
    float retro_k = mad(lh2, two_a, -1.0f);
    float retro_sum = mad(retro_k * nv5, nl5, nl5 + nv5);
    float diff_raw = mad(retro_sum, lh2 * two_a, f_base);
    float diff_brdf = mad(asfloat(0xbddc2d7du), alpha, asfloat(0x3ea2f983u)) * diff_raw;

    float  trans_brdf = 0.0f;
    float3 diff_lut_eff = diff_lut_inv_pi;
    if (has_trans_flag && tp.trans_coeff > 0.0f)
    {
        diff_brdf *= tp.diff_scale;
        diff_lut_eff = diff_lut_inv_pi * tp.diff_scale;

        float g2_p1 = mad(tp.hg_g, tp.hg_g, 1.0f);
        float two_g = tp.hg_g + tp.hg_g;
        float hg_den = exp2(1.5f * log2(mad(two_g, VdotL_back, g2_p1)));
        float hg_phase = mad(mad(-tp.hg_g, tp.hg_g, 1.0f), rcp(hg_den), 2.0f);
        float t_pre = ((asfloat(0x3ea2f983u) * tp.trans_coeff) * mad(asfloat(0xbf6ba0d0u), tp.hg_g, 1.0f)) * f_base;
        trans_brdf = (t_pre == 0.0f) ? 0.0f : (t_pre * hg_phase);
    }

    // 2. Base-layer GGX specular + multi-scattering
    float a2 = alpha * alpha;
    float one_m_a2 = mad(-alpha, alpha, 1.0f);
    float sin2_nh = mad(-NdotH_spec, NdotH_spec, 1.0f);
    float nh_a = NdotH_spec * alpha;
    float ndf_den = mad(nh_a, nh_a, sin2_nh);
    float ndf_q = (alpha == 0.0f) ? 0.0f : (alpha * rcp(ndf_den));
    float ndf_term = (ndf_q * ndf_q) * asfloat(0x3ea2f983u);

    float l_smith = sqrt(mad(NdotL_spec * NdotL_spec, one_m_a2, a2));
    float vis_den = mad(l_smith, NdotV, NdotL_spec * v_smith);
    float vis_half = 0.5f * rcp(vis_den);
    float spec_core = ((NdotL_spec == 0.0f) ? 0.0f : (vis_half * NdotL_spec)) * ndf_term;

    float lh_eps = LdotH_spec + asfloat(0x3a83126fu);
    float an_num = lh_eps * a2;
    float an_den = mad(0.25f * area_norm_param, mad(3.0f, alpha, area_norm_param), an_num);
    float area_norm = (an_num == 0.0f) ? 0.0f : (an_num * rcp(an_den));
    float spec_scalar = (spec_core == 0.0f) ? 0.0f : (spec_core * area_norm);

    float one_m_lh = 1.0f - LdotH_spec;
    float lh_s2 = one_m_lh * one_m_lh;
    float lh_s5 = (lh_s2 * lh_s2) * one_m_lh;
    float3 F = mad(lh_s5, f0_lum - f0, f0);

    float pa = mad(alpha, asfloat(0x3f3bc212u), asfloat(0xc02784cbu));
    pa = mad(pa, alpha, asfloat(0x403168f1u));
    pa = mad(pa, alpha, asfloat(0xbe4fa051u));
    float pn = mad(NdotL_spec, asfloat(0x4090924fu), asfloat(0xc15b4140u));
    pn = mad(pn, NdotL_spec, asfloat(0x417e370du));
    pn = mad(pn, NdotL_spec, asfloat(0xc111d1a2u));
    pn = mad(pn, NdotL_spec, asfloat(0x404615a0u));
    float E_val = mad((asfloat(0xbfbacd9fu) * alpha * pa) * NdotL_spec, pn, 1.0f);
    float ms_k = rcp(E_val) - 1.0f;
    float3 ms_comp = mad(ms_k, f0, 1.0f);

    float3 spec_f = F * spec_scalar;
    float3 base_spec_brdf = float3(
        (spec_f.x == 0.0f) ? 0.0f : (spec_f.x * ms_comp.x),
        (spec_f.y == 0.0f) ? 0.0f : (spec_f.y * ms_comp.y),
        (spec_f.z == 0.0f) ? 0.0f : (spec_f.z * ms_comp.z));

    // 3. Charlie Microfiber Sheen NDF + Visibility + Area Normalization
    float inv_sa = rcp(sheen_alpha);
    float sin_pow = exp2(tl_mul_zz(0.5f * inv_sa, log2(sin2_nh)));
    float ndf_c = tl_mul_z(tl_mul_z(asfloat(0x3e22f983u) * NdotL_spec, 2.0f + inv_sa), sin_pow);
    float sheen_lambda_l = tl_charlie_lambda(NdotL_spec, sheen_alpha);
    float vis_den_c = max(asfloat(0x38d1b717u), tl_mul_z((4.0f * NdotV) * NdotL_spec, (1.0f + sheen_lambda_v) + sheen_lambda_l));
    float inv_vis_c = rcp(vis_den_c);
    float sheen_core = (inv_vis_c == 0.0f) ? 0.0f : (ndf_c * inv_vis_c);

    float sh_an_num = asfloat(0x3f8020c5u) * (sheen_alpha * sheen_alpha);
    float sh_an_den = mad(0.25f * area_norm_param, mad(3.0f, sheen_alpha, area_norm_param), sh_an_num);
    float sheen_an = (sh_an_num == 0.0f) ? 0.0f : (sh_an_num * rcp(sh_an_den));
    float sheen_s = (sheen_core == 0.0f) ? 0.0f : (sheen_core * sheen_an);

    // 4. Energy-conserving layering under sheen albedo
    float  sheen_max = max(sheen_col.r, max(sheen_col.g, sheen_col.b));
    float  sheen_trans = max(0.0f, mad(-sheen_max, sheen_dfg_w, 1.0f));
    float3 one_m_F = 1.0f - F;
    float  trans_term = trans_brdf * atten_back_scaled;

    float3 diff_comb = mad((one_m_F * diff_brdf) * atten_diff_vis, sheen_trans, trans_term);
    float3 spec_comb = mad(base_spec_brdf, sheen_trans, sheen_s * sheen_col);

    acc.diff     = mad(diff_comb, light_col_diff, acc.diff);
    acc.aux_diff = mad((diff_lut_eff * one_m_F) * aux_scale, sheen_trans, acc.aux_diff);
    acc.spec     = mad(light_col_spec * atten_spec, spec_comb, acc.spec);
}

// ---- Directional shadow 13-tap depth-aware bilateral filter (Dir variants) ----
static inline float tl_eval_dir_shadow_vis(
    uint ud0,
    ByteAddressBuffer cb_def,
    Texture2D<float4> t_half_depth,
    uint2 px,
    int2 px_i,
    float2 screen_wh,
    float raw_d)
{
    if (cb_def.Load(48u) == 0u)
    {
        return 0.0f;
    }

    uint w = uint(screen_wh.x);
    uint h = uint(screen_wh.y);
    uint tiles_x = (w + 15u) >> 4;
    uint tiles_y = (h + 15u) >> 4;
    uint tile_idx = tiles_x * (px.y >> 4) + (px.x >> 4) + ((tiles_y * tiles_x) << 1);

    uint tile_flags = asuint(tl_tbuf_f4(ud0, 4u).Load(tile_idx).x);
    Texture2D<float4> t_dir_sh = tl_tex2d(ud0, 95u);
    float sh0 = t_dir_sh.Load(int3(px_i, 0)).x;
    float sh0_sq = sh0 * sh0;

    if (((tile_flags >> 14) & 1u) != 1u)
    {
        return sh0_sq;
    }

    float d_thresh = asfloat(0x3b343958u) * raw_d; // 0.00275f * raw_d
    static const int2 kOffsets[12] = {
        int2(-1, -1), int2( 1, -1), int2(-1,  1), int2( 1,  1),
        int2(-2,  0), int2( 2,  0), int2( 0, -2), int2( 0,  2),
        int2(-4,  0), int2( 4,  0), int2( 0, -4), int2( 0,  4)
    };

    float sum_sh = sh0_sq;
    float sum_w  = 1.0f;
    [unroll]
    for (int i = 0; i < 12; ++i)
    {
        int2 p = px_i + kOffsets[i];
        float dk = t_half_depth.Load(int3(p, 0)).x;
        float sk = t_dir_sh.Load(int3(p, 0)).x;
        if (abs(dk - raw_d) < d_thresh)
        {
            sum_sh = mad(sk, sk, sum_sh);
            sum_w += 1.0f;
        }
    }
    return (sum_sh == 0.0f) ? 0.0f : (sum_sh * rcp(sum_w));
}

// ---- Directional cloud shadow volume transmittance (Dir variants) ----
static inline float tl_eval_dir_cloud_trans(
    uint ud0,
    uint ud1,
    ByteAddressBuffer cb_22,
    float3 P_rel)
{
    ByteAddressBuffer cb_dir11 = rage_raw_srv(ud1, 11u);
    float4 m0 = asfloat(cb_dir11.Load4(528u));
    float4 m1 = asfloat(cb_dir11.Load4(544u));
    float4 m2 = asfloat(cb_dir11.Load4(560u));
    float2 cb22_580 = asfloat(cb_22.Load2(580u));

    float3 cp = float3(
        mad(m0.z, P_rel.z, mad(m0.y, P_rel.y, m0.x * P_rel.x)) + m0.w,
        mad(m1.z, P_rel.z, mad(m1.y, P_rel.y, m1.x * P_rel.x)) + m1.w,
        mad(m2.z, P_rel.z, mad(m2.y, P_rel.y, m2.x * P_rel.x)) + m2.w);

    float2 c_abs = abs(mad(cp.xy, 2.0f, -1.0f));
    float  edge_fade = 1.0f;
    float3 cld = float3(0.0f, 0.0f, 0.0f);
    if (c_abs.x <= 1.0f && c_abs.y <= 1.0f)
    {
        cld = tl_tex2d(ud0, 117u).SampleLevel(g_tl_s0, cp.xy, 1.0f).rgb;
        edge_fade = saturate((max(c_abs.x, c_abs.y) + asfloat(0xbf666666u)) * 10.0f);
    }

    float tau = min(cld.z, max(0.0f, mad(cld.y, cp.z, -cld.x)));
    float trans_raw = saturate(exp2(asfloat(0xbfb8aa3bu) * tau) + cb22_580.y);
    return mad(cb22_580.x - trans_raw, edge_fade, trans_raw);
}

// ---- Directional sun/moon + L2 SH cloud-bounce radiance evaluation ----
struct TlDirLightInfo
{
    float3 L_sun;
    float3 L_spec;
    float3 col_diff;
    float3 col_spec;
    float3 sun_dir;
    float3 sun_col_scaled;
    float3 sun_atten;
    float2 dir_horizon_vis;
    float  tan_sun_r;
    float  cos_sun_r;
    float  rough_boost;
    float  ndl_raw;
};

static inline TlDirLightInfo tl_eval_dir_light_info(
    uint ud0,
    uint ud1,
    ByteAddressBuffer cb_22,
    ByteAddressBuffer cb_sun,
    Texture2D<float4> t_sphere_lut,
    float2 screen_uv,
    float3 P_rel,
    float  P_world_z,
    float3 N,
    float3 R_vec,
    float  dir_vis,
    float  cloud_trans,
    float  ped_mask,
    float  desat_factor)
{
    TlDirLightInfo o;
    float  c_u = exp2(0.25f * log2(P_world_z * asfloat(0x3903126fu)));
    float2 dir_ang  = asfloat(cb_22.Load2(280u));
    float4 dir_264  = asfloat(cb_22.Load4(264u));
    float3 sh_map   = asfloat(cb_22.Load4(1996u)).xyz;
    float3 sh_dir   = asfloat(cb_22.Load4(236u)).xyz;

    float2 sh_uv = mad(sh_map.z, P_rel.xy, sh_map.xy);
    Texture2DArray<float4> t_sh = tl_tex2d_arr(ud0, 72u);
    float4 s0 = t_sh.SampleLevel(g_tl_s0, float3(sh_uv, 0.0f), 0.0f);
    float4 s2 = t_sh.SampleLevel(g_tl_s0, float3(sh_uv, 2.0f), 0.0f);
    float4 s1 = t_sh.SampleLevel(g_tl_s0, float3(sh_uv, 1.0f), 0.0f);
    float4 s3 = t_sh.SampleLevel(g_tl_s0, float3(sh_uv, 3.0f), 0.0f);
    float4 s4 = t_sh.SampleLevel(g_tl_s0, float3(sh_uv, 4.0f), 0.0f);
    float4 s6 = t_sh.SampleLevel(g_tl_s0, float3(sh_uv, 6.0f), 0.0f);
    float4 s5 = t_sh.SampleLevel(g_tl_s0, float3(sh_uv, 5.0f), 0.0f);

    // L2 Spherical Harmonics reconstruction
    const float kC0 = asfloat(0x3f62dfcfu); // 0.886227548
    const float kC1 = asfloat(0x3f82fc67u); // 1.02332771
    const float kC2 = asfloat(0x3f5bab79u); // 0.858085215
    float c1_x = kC1 * sh_dir.x;
    float c1_y = kC1 * sh_dir.y;
    float c1_z = kC1 * sh_dir.z;
    float c2_yz = (kC2 * sh_dir.y) * sh_dir.z;
    float c2_xz = (kC2 * sh_dir.x) * sh_dir.z;
    float c2_xy = (kC2 * sh_dir.y) * sh_dir.x;
    float c2_z2 = mad(asfloat(0x3f3e3d6fu), sh_dir.z * sh_dir.z, asfloat(0xbe7da73eu));
    float c2_d2 = asfloat(0x3edbab79u) * (sh_dir.x * sh_dir.x - sh_dir.y * sh_dir.y);

    float3 sh_raw = kC0 * s0.rgb;
    sh_raw = mad(c1_z, s2.rgb, sh_raw);
    sh_raw = mad(c1_y, s1.rgb, sh_raw);
    sh_raw = mad(c1_x, float3(s0.a, s1.a, s2.a), sh_raw);
    sh_raw = mad(c2_yz, s4.rgb, sh_raw);
    sh_raw = mad(c2_xz, s3.rgb, sh_raw);
    sh_raw = mad(c2_xy, s5.rgb, sh_raw);
    sh_raw = mad(c2_z2, s6.rgb, sh_raw);
    sh_raw = mad(c2_d2, float3(s3.a, s4.a, s5.a), sh_raw);

    float  sh_scale  = asfloat(rage_raw_srv(ud0, 21u).Load(8u));
    float  sun_scale = asfloat(rage_raw_srv(ud0, 29u).Load(84u));
    float3 sun_dir   = asfloat(cb_sun.Load4(272u)).xyz;
    float3 sun_col   = asfloat(cb_sun.Load4(300u)).xyz * sun_scale;
    float3 ped_tint  = asfloat(cb_sun.Load4(328u)).xyz;
    float3 sun_atten = tl_tex1d(ud0, 153u).SampleLevel(g_tl_s0, c_u, 0.0f).rgb;
    float3 ss_col    = tl_tex2d(ud0, 101u).SampleLevel(g_tl_s1, screen_uv, 0.0f).rgb;

    float3 sh_rgb = (max(0.0f, sh_raw * sh_scale) * dir_264.z) * rcp(max(asfloat(0x3a83126fu), cloud_trans));
    float3 sun_lit = sun_col * sun_atten;
    float  sh_blend = dir_264.w * (1.0f - cloud_trans);
    float3 dir_rad = mad(sh_blend, sh_rgb - sun_lit, sun_lit) * dir_vis;
    float3 ped_scale = mad(ped_tint - 1.0f, ped_mask, 1.0f);
    float3 l_diff = (dir_rad * ss_col) * ped_scale;

    float luma = mad(asfloat(0x3d93a92au), l_diff.b, mad(asfloat(0x3e59999au), l_diff.r, asfloat(0x3f372474u) * l_diff.g));
    float3 l_spec = mad(luma - l_diff, desat_factor, l_diff);

    float3 L_sun = -sun_dir;
    float  ndl_raw = mad(L_sun.z, N.z, mad(L_sun.x, N.x, tl_mul_z(L_sun.y, N.y)));
    float  sq_ndl  = sqrt(abs(ndl_raw));
    float  lut_u   = mad((ndl_raw < 0.0f) ? -sq_ndl : sq_ndl, 0.5f, 0.5f);
    float2 h_vis   = t_sphere_lut.SampleLevel(g_tl_s0, float2(lut_u, 1.0f), 0.0f).xy;

    // Karis sun-disk representative specular direction
    float RdotL = saturate(mad(L_sun.z, R_vec.z, mad(L_sun.x, R_vec.x, tl_mul_z(L_sun.y, R_vec.y))));
    float3 L_spec = R_vec;
    if (RdotL < dir_ang.y)
    {
        float3 perp = mad(L_sun, -RdotL, R_vec);
        float  p_rlen = rsqrt(dot(perp, perp));
        float3 scaled_p = float3(
            tl_mul_z(dir_ang.x, perp.x),
            tl_mul_z(dir_ang.x, perp.y),
            tl_mul_z(dir_ang.x, perp.z));
        L_spec = tl_normalize_safe_both(mad(scaled_p, p_rlen, L_sun));
    }

    o.L_sun = L_sun;
    o.L_spec = L_spec;
    o.col_diff = l_diff;
    o.col_spec = l_spec;
    o.sun_dir = sun_dir;
    o.sun_col_scaled = sun_col;
    o.sun_atten = sun_atten;
    o.dir_horizon_vis = h_vis;
    o.tan_sun_r = dir_ang.x;
    o.cos_sun_r = dir_ang.y;
    o.rough_boost = mad(dir_264.x - dir_264.y, cloud_trans, dir_264.y);
    o.ndl_raw = ndl_raw;
    return o;
}

#endif // NV_LIGHTING_TL_COMMON_HLSLI
