// Clean-room HLSL implementation of postfx:PS_CopyDithering
// Key: 0a9331c25c76... (PS_CopyDithering_7a6caf71_Wrapped)
//
// Full-screen post-processing copy with 64x64x32 animated blue-noise dithering:
//   - Samples source texture at interpolated UV with s0.
//   - Fetches temporal blue-noise slice (frame_idx & 31) at (pixel_xy & 63).
//   - Adds scaled symmetric dither offset to RGB while preserving source alpha.
//
// Descriptor layout:
//   t0[6]  : ByteAddressBuffer     cb_frame      (+1520: uint frame_idx)
//   t0[21] : Texture2DArray<float4> blue_noise   (64x64x32 .x in [0, 1])
//   t1[0]  : Texture2D<float4>     src_tex       (sampled via s0)
//   t1[2]  : ByteAddressBuffer     cb_postfx     (+396: float dither_scale)

#include "rage_abi.hlsli"

SamplerState g_samp0 : register(s0, space0);

static inline Texture2D<float4> rage_tex2d_f4(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_SRV_TEX2D)];
}

static inline Texture2DArray<float4> rage_tex2darr_f4(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_SRV_TEX2D_ARR)];
}

struct PSInput
{
    float4 sv_pos : SV_Position;
    float2 uv     : TEXCOORD0;
};

float4 PS_CopyDithering(PSInput inp) : SV_Target0
{
    const uint t0 = g_rage_table_base_bytes.x;
    const uint t1 = g_rage_table_base_bytes.y;

    float4 src = rage_tex2d_f4(t1, 0u).Sample(g_samp0, inp.uv);

    uint frame_idx = rage_raw_srv(t0, 6u).Load<uint>(1520u);
    uint2 pix = uint2(uint(inp.sv_pos.x), uint(inp.sv_pos.y));
    float bn = rage_tex2darr_f4(t0, 21u).Load(int4(int(pix.x & 63u), int(pix.y & 63u), int(frame_idx & 31u), 0)).x;

    float dither_scale = rage_raw_srv(t1, 2u).Load<float>(396u);
    float signed_noise = mad(bn, 2.0f, -1.0f);
    float3 out_rgb = mad(dither_scale, signed_noise, src.rgb);
    return float4(out_rgb, src.a);
}
