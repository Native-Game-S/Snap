#ifndef NV_LIGHTING_TL_WETNESS_HLSLI
#define NV_LIGHTING_TL_WETNESS_HLSLI

// ============================================================================
// Clean-room Wetness Clearcoat Layer (eeda3dd7)
// Shared by all 8 TL_PS_*_WETNESS* variants (STANDARD / TRANSLUCENCY / TERRAIN_GLINTS).
// Pure SM 6.6 HLSL; compiled out completely when TL_HAS_WETNESS == 0.
// ============================================================================

#include "tl_common.hlsli"

// Compact live wetness state carried across directional + local light loops (6 VGPRs vs 12)
// R_wet, NdotV_wet, wet_alpha & wet_rough_mip are recomputed cheaply from N_wet, V_in & wet_rough.
struct TlWetState
{
    float3 N_wet;
    float  wet_amt;
    float  wet_rough;
    uint   ssr_lobe_sel; // 0 = base SSR slot 57, 3 = wet SSR slot 57 (dithered)
};

static inline float3 tl_wet_reflect(float3 V_in, float3 N_wet)
{
    return mad(-2.0f * dot(V_in, N_wet), N_wet, V_in);
}

static inline float tl_wet_ndotv(float3 V_in, float3 N_wet)
{
    return clamp(abs(-dot(V_in, N_wet)), asfloat(0x38d1b717u), 1.0f);
}

static inline float tl_wet_alpha(float wet_rough)
{
    return max(asfloat(0x3a83126fu), wet_rough * wet_rough);
}

static inline float tl_wet_rough_mip(float wet_amt, float wet_rough)
{
    return (wet_amt > 0.0f) ? saturate((wet_rough + asfloat(0xbda3d70au)) * asfloat(0x3f8b2164u)) : 0.0f;
}

static inline TlWetState tl_init_wetness(
    uint ud0,
    ByteAddressBuffer cb_global,
    ByteAddressBuffer cb_22,
    int2 px_i,
    float2 px_f,
    uint mat_flg,
    float rough,
    bool quad_avg_wet)
{
    TlWetState ws;
    float4 gb_wet = tl_tex2d(ud0, 109u).Load(int3(px_i, 0));
    ws.N_wet = tl_decode_oct12_normal(gb_wet.xyz);

    float wet_raw = 1.0f - gb_wet.w;
    float w_thr   = f16tof32(cb_22.Load(504u) >> 16);
    float inv_ws  = rcp(asfloat(0x3f010101u) - w_thr);
    uint  inv_u   = asuint(inv_ws);
    if (!IsHelperLane())
        inv_u = WaveReadLaneFirst(inv_u);
    if ((inv_u & 0x7FFFFFFFu) == 0x7F800000u)
        inv_u = 0x7F800000u;
    float wet_px = saturate(wet_raw * asfloat(inv_u));

    if (quad_avg_wet)
    {
        float s = wet_px + QuadReadAcrossX(wet_px);
        ws.wet_amt = 0.25f * (s + QuadReadAcrossY(s));
    }
    else
    {
        ws.wet_amt = wet_px;
    }

    ws.wet_rough = 0.0f;
    ws.ssr_lobe_sel = 0u;
    if (ws.wet_amt > 0.0f)
    {
        uint mt3 = mat_flg & 7u;
        if (mt3 == 2u)
        {
            ws.wet_rough = f16tof32(cb_22.Load(496u) >> 16);
        }
        else if ((mat_flg & 23u) == 3u)
        {
            ws.wet_rough = lerp(rough, asfloat(cb_22.Load(348u)), ws.wet_amt * ws.wet_amt);
        }
        else
        {
            float s = saturate(ws.N_wet.z);
            float s2 = s * s;
            float s4 = s2 * s2;
            float s8 = s4 * s4;
            float p  = saturate(mad(s8, s2 * ws.wet_amt, asfloat(0xbf7d70a4u)) * asfloat(0x42c8000du));
            float puddle = (p * p) * mad(-2.0f, p, 3.0f);
            float r344 = asfloat(cb_22.Load(344u));
            ws.wet_rough = lerp(rough, mad(-puddle, r344, r344), ws.wet_amt * ws.wet_amt);
        }

        // Dithered SSR / env lobe selection (IGN with frame+18 & 63)
        if (mt3 != 2u)
        {
            uint  frame_w = (cb_global.Load(1520u) + 18u) & 63u;
            float jitter  = float(frame_w) * asfloat(0x40b2d2d8u);
            float ign_in  = mad(asfloat(0x3d897143u), px_f.x + jitter, asfloat(0x3bbf4590u) * (px_f.y + jitter));
            float ign     = frac(asfloat(0x4253ee82u) * frac(ign_in));
            ws.ssr_lobe_sel = (ign < saturate(5.0f * ws.wet_amt)) ? 3u : 0u;
        }
    }

    return ws;
}

// Compute wet dielectric GGX clearcoat scalar (returns wet_F_amt and wet_spec_scalar)
// Note: `wet_ndf` is GGX NDF (or glint-modulated NDF when TL_MAT_TERRAIN_GLINTS && glint_mode == 2)
static inline float2 tl_eval_wet_coat_scalar(
    float wet_amt,
    float wet_alpha,
    float NdotV_wet,
    float NdotL_wet,
    float LdotH_wet,
    float wet_ndf,
    float area_norm_param)
{
    float wa2 = wet_alpha * wet_alpha;
    float one_m_wa2 = mad(-wet_alpha, wet_alpha, 1.0f);
    float v_sm_w = sqrt(mad(NdotV_wet * NdotV_wet, one_m_wa2, wa2));
    float l_sm_w = sqrt(mad(NdotL_wet * NdotL_wet, one_m_wa2, wa2));
    float vis_den = mad(l_sm_w, NdotV_wet, tl_mul_z(NdotL_wet, v_sm_w));
    float vis_half = 0.5f * rcp(vis_den);
    float spec_core = tl_mul_z(wet_ndf * NdotL_wet, vis_half);

    float lh_eps = LdotH_wet + asfloat(0x3a83126fu);
    float an_num = lh_eps * wa2;
    float an_den = mad(0.25f * area_norm_param, mad(3.0f, wet_alpha, area_norm_param), an_num);
    float area_norm = tl_mul_z(an_num, rcp(an_den));
    float spec_scalar = tl_mul_z(spec_core, area_norm);

    float om_lh = 1.0f - LdotH_wet;
    float om2 = om_lh * om_lh;
    float F_wet = mad(asfloat(0x3f7ae148u) * om_lh, om2 * om2, asfloat(0x3ca3d70au)); // 0.98*(1-lh)^5 + 0.02
    return float2(wet_amt * F_wet, spec_scalar);
}

#endif // NV_LIGHTING_TL_WETNESS_HLSLI
