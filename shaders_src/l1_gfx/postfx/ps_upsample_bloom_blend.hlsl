// Clean-room HLSL implementation of Bloom:PS_UpSampleBloomFilterBlend
// Key: d9ab76ae3ff6... (PS_UpSampleBloomFilterBlend_6504420a_Wrapped)
//
// Full-screen 3x3 tent upsample filter for the HDR bloom mip pyramid (7 draws/frame):
//   - Samples a 3x3 neighborhood around interpolated UV with texel offset (dx, dy) from t1[1].
//   - Applies normalized tent weights: center 4/16, cardinals 2/16 each, corners 1/16 each.
//   - Clamps filtered RGB to 65000.0 (FP16 headroom guard) and outputs blend alpha from t1[1].
//
// Descriptor layout:
//   t1[0] : Texture2D<float4> src_tex  (sampled via static sampler s0, linear clamp)
//   t1[1] : ByteAddressBuffer cb_bloom (+16: float3(dx, dy, blend_alpha))

#include "rage_abi.hlsli"

SamplerState g_samp0 : register(s0, space0);

static inline Texture2D<float4> rage_tex2d_f4(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_SRV_TEX2D)];
}

struct PSInput
{
    float4 sv_pos : SV_Position;
    float2 uv     : TEXCOORD0;
};

float4 PS_UpSampleBloomFilterBlend(PSInput inp) : SV_Target0
{
    const uint t1 = g_rage_table_base_bytes.y;

    Texture2D<float4> src_tex = rage_tex2d_f4(t1, 0u);
    float3 params = rage_raw_srv(t1, 1u).Load<float3>(16u);
    const float dx = params.x;
    const float dy = params.y;
    const float alpha = params.z;

    const float u_m = inp.uv.x - dx;
    const float u_0 = inp.uv.x;
    const float u_p = inp.uv.x + dx;
    const float v_m = inp.uv.y - dy;
    const float v_0 = inp.uv.y;
    const float v_p = inp.uv.y + dy;

    float3 c00 = src_tex.Sample(g_samp0, float2(u_0, v_0)).rgb;
    float3 cp0 = src_tex.Sample(g_samp0, float2(u_p, v_0)).rgb;
    float3 cm0 = src_tex.Sample(g_samp0, float2(u_m, v_0)).rgb;
    float3 cpm = src_tex.Sample(g_samp0, float2(u_p, v_m)).rgb;
    float3 c0m = src_tex.Sample(g_samp0, float2(u_0, v_m)).rgb;
    float3 cmm = src_tex.Sample(g_samp0, float2(u_m, v_m)).rgb;
    float3 cmp = src_tex.Sample(g_samp0, float2(u_m, v_p)).rgb;
    float3 c0p = src_tex.Sample(g_samp0, float2(u_0, v_p)).rgb;
    float3 cpp = src_tex.Sample(g_samp0, float2(u_p, v_p)).rgb;

    float3 cardinals = ((cm0 + c0m) + cp0) + c0p;
    float3 corners   = ((cpm + cmm) + cmp) + cpp;

    float3 filtered = mad(0.0625f, corners, mad(0.125f, cardinals, 0.25f * c00));
    float3 out_rgb  = min(65000.0f, filtered);
    return float4(out_rgb, alpha);
}
