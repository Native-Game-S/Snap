#ifndef NV_GBUF_COMMON_HLSLI
#define NV_GBUF_COMMON_HLSLI

// ============================================================================
// Clean-room shared GBuffer material pixel shader utilities for shaders_src/nv_gbuf/.
// Zero GPL dependency, zero modifications to shared shaders_src/include/*.
// Targets SM 6.6 wave-agnostic w64/w32 dual-wave compilation under DXC -WX.
// ============================================================================

#include "rage_abi.hlsli"

// --- Exact IEEE-754 numeric constants shared across RAGE deferred material PS ---
static const float kNvGbufInv255          = 0.003921568859f;   // 1 / 255
static const float kNvGbufTwoOver255      = 0.007843137719f;   // 2 / 255
static const float kNvGbufNegInv255       = -0.003921568859f;  // -1 / 255
static const float kNvGbufFiveOver255     = 0.01960784383f;    // 5 / 255
static const float kNvGbufWetBias         = 0.5039215684f;     // 128.5 / 255
static const float kNvGbufWetSlopeScale   = 1.538461566f;      // 1 / 0.65
static const float kNvGbufNegLog2E        = -1.442695022f;     // -log2(e)
static const float kNvGbufInvTwoPi        = 0.1591549367f;     // 1 / (2*pi)
static const float kNvGbufTwoPi           = 6.283185482f;      // 2*pi
static const float kNvGbufSpecAaMaxVar    = 0.1800000072f;     // Toksvig/Kaplanyan variance cap
static const float kNvGbufDielectricF0    = 0.03999999911f;    // 0.04
static const float kNvGbufIgnFrameMul     = 5.588237762f;
static const float kNvGbufIgnDotX         = 0.06711056083f;
static const float kNvGbufIgnDotY         = 0.005837149918f;
static const float kNvGbufIgnScale        = 52.98291779f;

// --- Bindless descriptor helpers (table-indexed and guard-zero dynamic) ---

static inline Texture2D<float4> nv_gbuf_table_tex2d(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_SRV_TEX2D)];
}

static inline Texture2DArray<float4> nv_gbuf_table_tex2d_arr(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_SRV_TEX2D_ARR)];
}

static inline Texture2D<float4> nv_gbuf_bindless_tex2d(uint raw_slot)
{
    return ResourceDescriptorHeap[rage_bindless_view_slot(raw_slot, RAGE_NULL_SRV_TEX2D)];
}

static inline Texture2DArray<float4> nv_gbuf_bindless_tex2d_arr(uint raw_slot)
{
    return ResourceDescriptorHeap[rage_bindless_view_slot(raw_slot, RAGE_NULL_SRV_TEX2D_ARR)];
}

static inline SamplerState nv_gbuf_heap_sampler(uint raw_slot)
{
    return SamplerDescriptorHeap[rage_bindless_sampler_slot(raw_slot)];
}

// --- Safe arithmetic matching legacy-mul zero preservation (0 * inf = 0) ---

static inline float nv_gbuf_mul_zero_safe(float a, float b)
{
    return (a == 0.0f) ? 0.0f : (a * b);
}

static inline float3 nv_gbuf_mul_zero_safe3(float3 v, float s)
{
    return float3(
        (v.x == 0.0f) ? 0.0f : (v.x * s),
        (v.y == 0.0f) ? 0.0f : (v.y * s),
        (v.z == 0.0f) ? 0.0f : (v.z * s));
}

static inline float3 nv_gbuf_normalize_zero_safe(float3 v)
{
    float rlen = rsqrt(dot(v, v));
    return (rlen == 0.0f) ? float3(0.0f, 0.0f, 0.0f) : nv_gbuf_mul_zero_safe3(v, rlen);
}

static inline float3 nv_gbuf_round_f16_3(float3 v)
{
    return float3(
        f16tof32(f32tof16(v.x)),
        f16tof32(f32tof16(v.y)),
        f16tof32(f32tof16(v.z)));
}

static inline float2 nv_gbuf_unpack_f16x2(uint packed)
{
    return float2(f16tof32(packed & 0xFFFFu), f16tof32(packed >> 16));
}

static inline float nv_gbuf_rcp_posinf(float x)
{
    float r = rcp(x);
    uint bits = asuint(r);
    uint ab = bits & 0x7FFFFFFFu;
    return asfloat((ab == 0x7F800000u) ? ab : bits);
}

// --- Interleaved Gradient Noise (temporal 64-frame cycle) ---

static inline float nv_gbuf_ign(float2 screen_xy, uint frame_idx, uint phase_offset)
{
    float f = float((frame_idx + phase_offset) & 63u);
    float2 p = mad(kNvGbufIgnFrameMul, f, screen_xy);
    float g = frac(mad(kNvGbufIgnDotX, p.x, kNvGbufIgnDotY * p.y));
    return frac(kNvGbufIgnScale * g);
}

// --- IEC 61966-2-1 sRGB to Linear ---

static inline float nv_gbuf_srgb_to_linear_ch(float c)
{
    if (c > 0.04044999927f)
        return exp2(2.400000095f * log2((c + 0.0549999997f) * 0.9478673339f));
    return 0.07739938051f * c;
}

static inline float3 nv_gbuf_srgb_to_linear(float3 c)
{
    return float3(
        nv_gbuf_srgb_to_linear_ch(c.x),
        nv_gbuf_srgb_to_linear_ch(c.y),
        nv_gbuf_srgb_to_linear_ch(c.z));
}

// --- Camera view ray reconstruction from screen-space SV_Position & cb_cam ---
// cb_cam layout:
//   +16: float3 cam_right_x  (row X)
//   +28: float3 cam_up_y     (row Y)
//   +40: float3 cam_fwd_z    (row Z)
//   +68: float4(jitter_dx, jitter_dy, inv_w, inv_h)

struct NvGbufCamFrame
{
    float3 view_pos;      // camera-space ray scaled by sv_pos.w
    float2 jitter_half;   // 0.5 * jitter_xy for motion vector
};

static inline NvGbufCamFrame nv_gbuf_reconstruct_view(
    ByteAddressBuffer cb_cam,
    float4 sv_pos)
{
    float3 row_x = cb_cam.Load<float3>(16u);
    float3 row_y = cb_cam.Load<float3>(28u);
    float3 row_z = cb_cam.Load<float3>(40u);
    float4 vp    = cb_cam.Load<float4>(68u);

    float ndc_x = mad(2.0f * sv_pos.x, vp.z, -1.0f);
    float ndc_y = mad(-2.0f * sv_pos.y, vp.w, 1.0f);

    float3 ray = float3(
        mad(row_x.x, ndc_x, mad(ndc_y, row_x.y, row_x.z)),
        mad(row_y.x, ndc_x, mad(ndc_y, row_y.y, row_y.z)),
        mad(row_z.x, ndc_x, mad(ndc_y, row_z.y, row_z.z)));

    NvGbufCamFrame out_f;
    out_f.view_pos    = ray * sv_pos.w;
    out_f.jitter_half = vp.xy * 0.5f;
    return out_f;
}

// --- Rain / Wetness heightmap blocker occlusion ---
// Uses static samplers s0 (ComparisonLinearBorder) and s1 (LinearBorder).

static inline float nv_gbuf_eval_rain_occlusion(
    uint t0,
    ByteAddressBuffer cb_env,
    uint env_flags,
    uint env_p504,
    float3 rel_world_pos,
    SamplerComparisonState samp_cmp_s0,
    SamplerState samp_lin_s1)
{
    if ((env_flags & 1u) != 0u)
    {
        float3 sc   = cb_env.Load<float3>(172u);
        float3 bias = cb_env.Load<float3>(184u);
        uint2  p468 = cb_env.Load<uint2>(468u);

        float2 uv = mad(sc.xy, rel_world_pos.xy, bias.xy);
        float  h  = saturate(mad(sc.z, rel_world_pos.z, bias.z));

        float blocker_h = nv_gbuf_table_tex2d(t0, 162u).Sample(samp_lin_s1, uv).x;

        float2 h_range = nv_gbuf_unpack_f16x2(p468.y); // .x = max, .y = min
        float2 e_range = nv_gbuf_unpack_f16x2(p468.x); // .x = hi,  .y = decay_k
        float  e_min   = f16tof32(env_p504 & 0xFFFFu);

        float inv_hspan = nv_gbuf_rcp_posinf(h_range.x - h_range.y);
        float inv_espan = nv_gbuf_rcp_posinf(e_range.x - e_min);

        float dh   = saturate(((h - blocker_h) - h_range.y) * inv_hspan);
        float atten = exp2((kNvGbufNegLog2E * dh) * e_range.y) - e_min;
        return saturate(nv_gbuf_mul_zero_safe(inv_espan, atten));
    }
    else
    {
        float3 sc   = cb_env.Load<float3>(148u);
        float3 bias = cb_env.Load<float3>(160u);

        float2 uv  = mad(sc.xy, rel_world_pos.xy, bias.xy);
        float  cmp = saturate(mad(sc.z, rel_world_pos.z, bias.z));
        return nv_gbuf_table_tex2d(t0, 163u).SampleCmpLevelZero(samp_cmp_s0, uv, cmp);
    }
}

// --- World wetness lookup & slope/rain exposure modulation ---

static inline float nv_gbuf_sample_world_wetness(
    uint t0,
    ByteAddressBuffer cb_env,
    uint env_p504,
    float wetness_uv_scale,
    float2 rel_view_xy,
    float rain_occ,
    float normal_z_f16,
    out float out_wet_bias_factor)
{
    float2 wet_uv = mad(wetness_uv_scale, rel_view_xy, 0.5f);
    float raw_wet = nv_gbuf_table_tex2d(t0, 98u).SampleLevel(nv_gbuf_heap_sampler(66u), wet_uv, 0.0f).x;

    float slope_off = cb_env.Load<float>(232u);
    uint  p548      = cb_env.Load<uint>(548u);

    float2 wet_minmax = nv_gbuf_unpack_f16x2(p548); // .x = min, .y = max
    float  wet_clamp  = clamp(raw_wet, wet_minmax.x, wet_minmax.y);

    float slope_mask = saturate(kNvGbufWetSlopeScale * (normal_z_f16 - slope_off));
    float wet_scale  = kNvGbufWetBias - f16tof32(env_p504 >> 16);
    out_wet_bias_factor = wet_scale;
    return ((wet_clamp * rain_occ) * slope_mask) * wet_scale;
}

// --- Specular AA (Toksvig/Kaplanyan normal derivative roughness inflation) ---
// Uses ddx_coarse / ddy_coarse matching Oracle quadReadLaneAt(1)-quadReadLaneAt(0) & (2)-(0).

static inline float nv_gbuf_apply_specular_aa(
    float3 world_n,
    float base_roughness,
    float spec_aa_strength,
    ByteAddressBuffer cb_frame)
{
    if (spec_aa_strength <= 0.0f)
        return base_roughness;

    float3 dndx = ddx_coarse(world_n);
    float3 dndy = ddy_coarse(world_n);
    float  curv = dot(dndx, dndx) + dot(dndy, dndy);
    float  frame_aa_boost = cb_frame.Load<float>(1568u) + 1.0f;
    float  var_term = min(kNvGbufSpecAaMaxVar, (spec_aa_strength * kNvGbufInvTwoPi) * curv * frame_aa_boost);
    return saturate(base_roughness + sqrt(var_term));
}

// --- 12+12-bit Octahedral Normal packing into 3 UNORM8 channels (.gba of SV_Target1) ---

static inline float3 nv_gbuf_encode_oct12x12_unorm8x3(float3 n)
{
    float inv_l1 = rcp(abs(n.x) + abs(n.y) + abs(n.z));
    float nx = nv_gbuf_mul_zero_safe(n.x, inv_l1);
    float ny = nv_gbuf_mul_zero_safe(n.y, inv_l1);
    float nz_fold = saturate(nv_gbuf_mul_zero_safe(n.z, -inv_l1));

    float oct_x = mad(n.x, inv_l1, (nx >= 0.0f) ? nz_fold : -nz_fold);
    float oct_y = mad(n.y, inv_l1, (ny >= 0.0f) ? nz_fold : -nz_fold);

    uint qx = uint(mad(2047.5f, oct_x, 2047.5f));
    uint qy = uint(mad(2047.5f, oct_y, 2047.5f));
    uint packed = (qy << 12) | qx;

    return float3(
        float(packed & 0xFFu) * kNvGbufInv255,
        float((packed >> 8) & 0xFFu) * kNvGbufInv255,
        float((packed >> 16) & 0xFFu) * kNvGbufInv255);
}

// --- Dual-sqrt metallic/F0 encoding for SV_Target2.rgb ---

static inline float3 nv_gbuf_encode_f0_dual_sqrt(
    float3 base_albedo,
    float metallic,
    float f0_scale,
    ByteAddressBuffer cb_frame)
{
    float2 lum_range = cb_frame.Load<float2>(1728u);
    float  max_ch    = max(max(base_albedo.x, base_albedo.y), base_albedo.z);
    float  inv_span  = nv_gbuf_rcp_posinf(lum_range.y - lum_range.x);
    float  lum_t     = saturate((max_ch - lum_range.x) * inv_span);

    float3 adj_alb = mad(-lum_t, f0_scale, base_albedo);
    float  one_m_f = mad(-lum_t, f0_scale, 1.0f);
    float3 spec_t  = mad(metallic, -adj_alb, one_m_f);
    return sqrt(1.0f - sqrt(spec_t));
}

// --- Motion vector calculation (prev clip xy / prev clip w - cur screen xy + 0.5*jitter) ---

static inline float2 nv_gbuf_compute_motion_vector(
    float4 prev_pos_clip,
    float2 sv_pos_xy,
    float2 jitter_half)
{
    float inv_w = rcp(prev_pos_clip.w);
    float2 prev_xy = float2(
        nv_gbuf_mul_zero_safe(prev_pos_clip.x, inv_w),
        nv_gbuf_mul_zero_safe(prev_pos_clip.y, inv_w));
    return (prev_xy - sv_pos_xy) + jitter_half;
}

// --- Range-reduced turns trigonometry (matches GCN v_sin_f32 / v_cos_f32 zero-crossing guards) ---

static inline float nv_gbuf_reduce_turns(float turns)
{
    float t = turns - trunc(turns);
    return (t == 0.0f) ? t : (t - round(t));
}

static inline float nv_gbuf_sin_turns(float turns)
{
    float t = nv_gbuf_reduce_turns(turns);
    float s = sin(t * kNvGbufTwoPi);
    return (abs(t) == 0.5f) ? 0.0f : s;
}

static inline void nv_gbuf_sincos_turns(float turns, out float out_s, out float out_c)
{
    float t = nv_gbuf_reduce_turns(turns);
    float rad = t * kNvGbufTwoPi;
    float at = abs(t);
    out_s = (at == 0.5f) ? 0.0f : sin(rad);
    out_c = (at == 0.25f) ? 0.0f : cos(rad);
}

// --- Generalized Schlick S-curve gain (used for distance-based AO/POM ramp) ---

static inline float nv_gbuf_schlick_gain(float t, float k, float pivot)
{
    float s = 1.0f - sqrt(abs(k));
    float g = (k > 0.0f) ? rcp(s) : s;
    float d = (pivot - t) * g;
    float u;
    if (t < pivot)
        u = (pivot * t) * rcp(d + t);
    else
        u = mad((1.0f - pivot) * (t - 1.0f), rcp((1.000000954f - t) - d), 1.0f);
    return saturate(u);
}

// --- Detail Texture2DArray sampling (1-tap or stochastic 2-tap anti-tiling SampleGrad) ---

static inline float3 nv_gbuf_sample_detail_array(
    uint t0,
    uint detail_arr_slot,
    float2 detail_uv,
    float slice_idx,
    bool stochastic_blend)
{
    Texture2DArray<float4> detail_tex = nv_gbuf_bindless_tex2d_arr(detail_arr_slot);
    SamplerState smp_detail = nv_gbuf_heap_sampler(75u);

    if (!stochastic_blend)
    {
        return detail_tex.Sample(smp_detail, float3(detail_uv, slice_idx)).xyz;
    }

    float2 ddx_uv = ddx_coarse(detail_uv);
    float2 ddy_uv = ddy_coarse(detail_uv);
    float  noise_v = nv_gbuf_table_tex2d_arr(t0, 158u).SampleLevel(
        nv_gbuf_heap_sampler(66u), float3(detail_uv * 0.01999999955f, 0.0f), 0.0f).x;

    float scaled = 8.0f * noise_v;
    float f0     = floor(scaled);
    float frac_n = frac(scaled);

    float off0 = nv_gbuf_sin_turns(f0 * 0.4774647951f);
    float off1 = nv_gbuf_sin_turns((f0 + 1.0f) * 0.4774647951f);

    float3 c0 = detail_tex.SampleGrad(smp_detail, float3(detail_uv + off0, slice_idx), ddx_uv, ddy_uv).xyz;
    float3 c1 = detail_tex.SampleGrad(smp_detail, float3(detail_uv + off1, slice_idx), ddx_uv, ddy_uv).xyz;

    float sum_diff = ((c0.x + c0.z) + c0.y) - c1.z - c1.x - c1.y;
    float blend_w  = saturate(mad(-0.1000000015f, sum_diff, frac_n));
    return lerp(c0, c1, blend_w);
}

// --- Helper-lane-aware 2x2 quad reduction for material subtype tag & GBuffer2.a encoding ---

static inline void nv_gbuf_pack_subtype_tag(
    float subsurf_val,
    uint  mat_tag_id,
    float dither_ign,
    out float out_gbuf0_a,
    out float out_gbuf2_a)
{
    uint is_helper = IsHelperLane() ? 1u : 0u;
    uint h_x       = is_helper + QuadReadAcrossX(is_helper);
    uint h_y       = QuadReadAcrossY(h_x);
    bool any_helper = (h_x != (0u - h_y)); // true when sum(4 lanes) != 0

    uint has_sub;
    bool has_tag;
    if (!any_helper)
    {
        float s_x = subsurf_val + QuadReadAcrossX(subsurf_val);
        float s_all = s_x + QuadReadAcrossY(s_x);
        uint  t_x = mat_tag_id + QuadReadAcrossX(mat_tag_id);
        uint  t_y = QuadReadAcrossY(t_x);
        has_sub = (s_all > 0.0f) ? 1u : 0u;
        has_tag = (t_x != (0u - t_y));
    }
    else
    {
        has_sub = (subsurf_val > 0.0f) ? 1u : 0u;
        has_tag = (mat_tag_id != 0u);
    }

    uint  tag_byte;
    float aux_val;
    if (!has_tag)
    {
        tag_byte = (has_sub != 0u) ? 5u : 0u;
        aux_val  = (has_sub != 0u) ? subsurf_val : 0.5f;
    }
    else if (has_sub != 0u)
    {
        tag_byte = 27u;
        float q_s = saturate(mad(0.1333333403f, dither_ign, subsurf_val - 0.06666667014f));
        uint  q4  = uint(15.0f * q_s);
        aux_val   = float(((q4 << 4) | mat_tag_id) & 0xFFu) * kNvGbufInv255;
    }
    else
    {
        tag_byte = 26u;
        aux_val  = float(mat_tag_id) * kNvGbufInv255;
    }

    out_gbuf0_a = float(tag_byte & 0xFFu) * kNvGbufInv255;
    out_gbuf2_a = (tag_byte != 0u) ? aux_val : 0.5f;
}

// --- Unconditional 2x2 quad reduction for discard-bearing shaders (Oracle folds helper check to 0) ---
// Supports optional alpha-edge flag bit (e.g. 64u) OR'd into gbuf0.a without affecting gbuf2.a selection.

static inline void nv_gbuf_pack_subtype_tag_quad(
    float subsurf_val,
    uint  mat_tag_id,
    float dither_ign,
    uint  extra_tag_bits,
    out float out_gbuf0_a,
    out float out_gbuf2_a)
{
    float s_x   = subsurf_val + QuadReadAcrossX(subsurf_val);
    float s_all = s_x + QuadReadAcrossY(s_x);
    uint  t_x   = mat_tag_id + QuadReadAcrossX(mat_tag_id);
    uint  t_y   = QuadReadAcrossY(t_x);
    uint  has_sub = (s_all > 0.0f) ? 1u : 0u;
    bool  has_tag = (t_x != (0u - t_y));

    uint  tag_byte;
    float aux_val;
    if (!has_tag)
    {
        tag_byte = (has_sub != 0u) ? 5u : 0u;
        aux_val  = (has_sub != 0u) ? subsurf_val : 0.5f;
    }
    else if (has_sub != 0u)
    {
        tag_byte = 27u;
        float q_s = saturate(mad(0.1333333403f, dither_ign, subsurf_val - 0.06666667014f));
        uint  q4  = uint(15.0f * q_s);
        aux_val   = float(((q4 << 4) | mat_tag_id) & 0xFFu) * kNvGbufInv255;
    }
    else
    {
        tag_byte = 26u;
        aux_val  = float(mat_tag_id) * kNvGbufInv255;
    }

    out_gbuf0_a = float((tag_byte | extra_tag_bits) & 0xFFu) * kNvGbufInv255;
    out_gbuf2_a = (tag_byte != 0u) ? aux_val : 0.5f;
}

#endif // NV_GBUF_COMMON_HLSLI
