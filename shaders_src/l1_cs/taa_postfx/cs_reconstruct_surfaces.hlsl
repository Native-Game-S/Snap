// Clean-room HLSL implementation of TAA_Utilities:CS_ReconstructSurfaces
// Target key: 3c3bda65d9009e11357802b627cf71ad (user_data_dwords=4, static_samplers=0)

#include "rage_abi.hlsli"

[numthreads(8, 8, 1)]
void CS_ReconstructSurfaces(uint3 gid : SV_GroupID, uint3 gtid : SV_GroupThreadID)
{
    const uint ud1 = g_rage_table_base_bytes.y;
    const uint2 px = (gid.xy << 3) + gtid.xy;

    Texture2D<float4> t_mv = ResourceDescriptorHeap[
        rage_table_view_slot(ud1, 1u, RAGE_NULL_SRV_TEX2D)];
    ByteAddressBuffer cb = rage_raw_srv(ud1, 3u);

    const float2 raw_mv = t_mv.Load(int3(px, 0)).xy;
    const float4 dims   = asfloat(cb.Load4(0u)); // (width, height, inv_w, inv_h)

    const float active_mask = (abs(raw_mv.x) > 0.01f || abs(raw_mv.y) > 0.01f) ? 1.0f : 0.0f;
    const float2 mv = raw_mv * active_mask;
    const float2 mv_uv = mv * dims.zw;
    const float  mv_len = sqrt(mad(mv_uv.x, mv_uv.x, mv_uv.y * mv_uv.y));

    const bool is_sentinel = (mv.x == -10000.0f && mv.y == -10000.0f);
    if (mv_len == 0.0f || mv_len > 0.2f || is_sentinel)
    {
        return;
    }

    Texture2D<uint> t_src = ResourceDescriptorHeap[
        rage_table_view_slot(ud1, 0u, RAGE_NULL_SRV_TEX2D)];
    const uint src_val   = t_src.Load(int3(px, 0));
    const uint copy_flag = cb.Load(16u);

    RWTexture2D<uint> u_dst = ResourceDescriptorHeap[
        rage_table_view_slot(ud1, 2u, RAGE_NULL_UAV_TEX2D)];

    if (copy_flag != 0u)
    {
        u_dst[px] = src_val;
        return;
    }

    const float fx = mad(dims.x, dims.z * (mv.x + (float(px.x) + 0.5f)), -0.5f);
    const float fy = mad(dims.y, dims.w * (mv.y + (float(px.y) + 0.5f)), -0.5f);
    const int   ix = int(floor(fx));
    const int   iy = int(floor(fy));
    const float tx = frac(fx);
    const float ty = frac(fy);
    const float omx = 1.0f - tx;
    const float omy = 1.0f - ty;

    const float w00 = omy * omx;
    const float w10 = omy * tx;
    const float w01 = omx * ty;
    const float w11 = ty * tx;

    const bool x0_ok = (ix >= 0 && float(ix) < dims.x);
    const bool y0_ok = (iy >= 0 && float(iy) < dims.y);
    const bool x1_ok = ((ix + 1) >= 0 && float(ix + 1) < dims.x);
    const bool y1_ok = ((iy + 1) >= 0 && float(iy + 1) < dims.y);

    if (w00 > 0.1f && x0_ok && y0_ok)
    {
        InterlockedMax(u_dst[uint2(ix, iy)], src_val);
    }
    if (w10 > 0.1f && x1_ok && y0_ok)
    {
        InterlockedMax(u_dst[uint2(ix + 1, iy)], src_val);
    }
    if (w01 > 0.1f && x0_ok && y1_ok)
    {
        InterlockedMax(u_dst[uint2(ix, iy + 1)], src_val);
    }
    if (w11 > 0.1f && x1_ok && y1_ok)
    {
        InterlockedMax(u_dst[uint2(ix + 1, iy + 1)], src_val);
    }
}
