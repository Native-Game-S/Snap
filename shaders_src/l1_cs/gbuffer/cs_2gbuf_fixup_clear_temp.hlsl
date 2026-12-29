// Clean-room HLSL implementation of deferred_to_gbuffer_fill:CS_2GBufFixupAndClearTemp
// Target key: 85bcfd2711919d2831bd354e7b159631 (user_data_dwords=12, static_samplers=1)

#include "rage_abi.hlsli"

SamplerState g_sampler0 : register(s0, space0);

[numthreads(8, 8, 1)]
void CS_2GBufFixupAndClearTemp(uint3 gid : SV_GroupID, uint3 gtid : SV_GroupThreadID)
{
    const uint ud0 = g_rage_table_base_bytes.x;
    const uint ud1 = g_rage_table_base_bytes.y;
    const uint2 px = (gid.xy << 3) + gtid.xy;

    Texture2D<float4> t_flags = ResourceDescriptorHeap[
        rage_table_view_slot(ud1, 2u, RAGE_NULL_SRV_TEX2D)];
    const uint flag_bits = asuint(t_flags.Load(int3(px, 0)).y);
    if ((flag_bits & 23u) != 3u)
    {
        return;
    }

    const float rough_param = asfloat(g_rage_inline_1.z);

    ByteAddressBuffer cb_view = rage_raw_srv(ud1, 0u);
    Texture2D<float4> t_depth = ResourceDescriptorHeap[
        rage_table_view_slot(ud1, 1u, RAGE_NULL_SRV_TEX2D)];
    ByteAddressBuffer cb_mat  = rage_raw_srv(ud0, 50u);
    ByteAddressBuffer cb_off  = rage_raw_srv(ud1, 7u);
    Texture2D<float4> t_wet   = ResourceDescriptorHeap[
        rage_table_view_slot(ud0, 98u, RAGE_NULL_SRV_TEX2D)];

    RWTexture2D<float4> u_gb0 = ResourceDescriptorHeap[
        rage_table_view_slot(ud1, 3u, RAGE_NULL_UAV_TEX2D)];
    RWTexture2D<float4> u_gb1 = ResourceDescriptorHeap[
        rage_table_view_slot(ud1, 4u, RAGE_NULL_UAV_TEX2D)];
    RWTexture2D<float4> u_gb2 = ResourceDescriptorHeap[
        rage_table_view_slot(ud1, 5u, RAGE_NULL_UAV_TEX2D)];
    RWTexture2D<float4> u_gb3 = ResourceDescriptorHeap[
        rage_table_view_slot(ud1, 6u, RAGE_NULL_UAV_TEX2D)];

    const float4 v8     = asfloat(cb_view.Load4(8u));
    const float4 v24    = asfloat(cb_view.Load4(24u));
    const float2 inv_wh = asfloat(cb_view.Load2(76u));
    const float  depth  = t_depth.Load(int3(px, 0)).x;

    const float  m352   = asfloat(cb_mat.Load(352u));
    const uint   m504   = cb_mat.Load(504u);
    const uint   m548   = cb_mat.Load(548u);
    const float  m536   = asfloat(cb_mat.Load(536u));
    const float2 off192 = asfloat(cb_off.Load2(192u));

    const float4 gb2_in = u_gb2[px];
    const float4 gb0_in = u_gb0[px];

    // Reconstruct world-space XY sample coordinates for wetness modulation texture
    const float ndc_x = mad((float(px.x) + 0.5f) * 2.0f, inv_wh.x, -1.0f);
    const float ndc_y = mad(-((float(px.y) + 0.5f) * 2.0f), inv_wh.y, 1.0f);
    const float inv_d = rcp((v8.y + 1.0f) - depth);
    const float lin_z = (v8.x == 0.0f) ? 0.0f : (v8.x * inv_d);

    const float dir_x = mad(v8.z, ndc_x, mad(v8.w, ndc_y, v24.x));
    const float dir_y = mad(v24.y, ndc_x, mad(v24.z, ndc_y, v24.w));
    const float2 wet_uv = float2(
        mad(m536, mad(dir_x, lin_z, -off192.x), 0.5f),
        mad(m536, mad(dir_y, lin_z, -off192.y), 0.5f));
    const float wet_s = t_wet.SampleLevel(g_sampler0, wet_uv, 0.0f).x;

    // Decode octahedral normal from gb2.xy -> normalize -> re-encode to 12+12 bit UNORM8x3
    const float2 oct = mad(gb2_in.xy, 2.0f, -1.0f);
    const float  nz0 = (1.0f - abs(oct.x)) - abs(oct.y);
    const float  t   = saturate(-nz0);
    const float  nx0 = oct.x + ((oct.x >= 0.0f) ? -t : t);
    const float  ny0 = oct.y + ((oct.y >= 0.0f) ? -t : t);

    const float inv_len = rsqrt(mad(nz0, nz0, mad(nx0, nx0, ny0 * ny0)));
    const float nx = (nx0 == 0.0f) ? 0.0f : (nx0 * inv_len);
    const float ny = (ny0 == 0.0f) ? 0.0f : (ny0 * inv_len);
    const float nz = (nz0 == 0.0f) ? 0.0f : (nz0 * inv_len);

    const float inv_l1 = rcp((abs(ny) + abs(nx)) + abs(nz));
    const float px0 = (nx == 0.0f || inv_l1 == 0.0f) ? 0.0f : (nx * inv_l1);
    const float py0 = (ny == 0.0f || inv_l1 == 0.0f) ? 0.0f : (ny * inv_l1);
    const float neg_inv_l1 = -inv_l1;
    const float pz_fold = saturate((nz == 0.0f || neg_inv_l1 == 0.0f) ? 0.0f : (nz * neg_inv_l1));

    const float enc_x = mad(nx, inv_l1, (px0 >= 0.0f) ? pz_fold : -pz_fold);
    const float enc_y = mad(ny, inv_l1, (py0 >= 0.0f) ? pz_fold : -pz_fold);
    const uint  qx = uint(mad(2047.5f, enc_x, 2047.5f));
    const uint  qy = uint(mad(2047.5f, enc_y, 2047.5f));
    const uint  packed = (qy << 12) | qx;

    const float inv255 = asfloat(0x3B808081u); // 1.0f / 255.0f
    const float c1 = float(qx & 255u) * inv255;
    const float c2 = float((packed >> 8) & 255u) * inv255;
    const float c3 = float((packed >> 16) & 255u) * inv255;

    // Roughness & wetness modulation (median-of-3 clamp)
    const float r_out = sqrt(1.0f - sqrt(1.0f - rough_param));
    const float lo_w  = f16tof32(m548 & 0xFFFFu);
    const float hi_w  = f16tof32(m548 >> 16);
    const float scale = asfloat(0x3F010101u) - f16tof32(m504 >> 16); // 128/255 - bias

    const float min_ab = min(wet_s, lo_w);
    const float max_ab = max(wet_s, lo_w);
    const float med = max(min_ab, min(max_ab, hi_w));

    const float p = scale * med;
    const float damp = m352 * saturate(mad(10.0f, -p, 1.0f));
    const float w_out = clamp(mad(scale, med, -damp), -1.0f, 1.0f);
    const float gb0_a = (gb2_in.z > 0.0f) ? asfloat(0x3CA0A0A1u) : 0.0f; // 5/255

    u_gb0[px] = float4(gb0_in.xyz, gb0_a);
    u_gb2[px] = float4(gb0_in.w, c1, c2, c3);
    u_gb3[px] = float4(r_out, r_out, r_out, gb2_in.z);
    u_gb1[px] = float4(0.5f, w_out, 1.0f, 1.0f);
}
