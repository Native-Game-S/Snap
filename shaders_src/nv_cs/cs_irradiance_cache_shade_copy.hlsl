// Clean-room HLSL implementation of GTA VI Irradiance Cache Shade Copy compute shader.
// Target key: 52e3c7ab1e49cdc15823cce73a702cf7
// Name: indirect_light_probes:CS_IrradianceCache_ShadeCopy_2762fde6_Wrapped
//
// Threadgroup: [numthreads(32, 1, 1)], wave-size agnostic (0 wave ops, 0 LDS, 0 barriers, 0 Pool0).
// Route A Native PC ABI (zero bridge):
//   - b0 (space0): 36 x uint root constants (ud=4; uses ud[1] = table1 byte base)
//   - 0 static samplers
//   - table1[0]: Buffer<uint2>         pair_buf   (dst_idx, src_idx; 0xFFFFFFFF = skip)
//   - table1[1]: ByteAddressBuffer     src_data   (56-byte probe payload records)
//   - table1[2]: Buffer<float4>        src_scalar (per-probe scalar float)
//   - table1[3]: RWByteAddressBuffer   dst_data   (56-byte probe payload records)
//   - table1[4]: RWBuffer<float4>      dst_scalar (per-probe scalar float)
//   - table1[5]: RWBuffer<uint>        count_buf  (element 19 = active copy count)

#include "rage_abi.hlsli"

[numthreads(32, 1, 1)]
void CS_IrradianceCache_ShadeCopy(uint3 gid : SV_GroupID, uint3 gtid : SV_GroupThreadID)
{
    const uint t1  = g_rage_table_base_bytes.y;
    const uint idx = (gid.x << 5) + gtid.x;

    RWBuffer<uint> count_buf =
        ResourceDescriptorHeap[rage_table_view_slot(t1, 5u, RAGE_NULL_UAV_TYPED_UINT)];
    const uint copy_count = count_buf[19u];
    if (idx >= copy_count)
    {
        return;
    }

    Buffer<uint2> pair_buf =
        ResourceDescriptorHeap[rage_table_view_slot(t1, 0u, RAGE_NULL_SRV_TYPED_UINT)];
    const uint2 pair = pair_buf[idx];
    const uint dst_idx = pair.x;
    const uint src_idx = pair.y;
    if (dst_idx == 0xFFFFFFFFu)
    {
        return;
    }

    Buffer<float4> src_scalar =
        ResourceDescriptorHeap[rage_table_view_slot(t1, 2u, RAGE_NULL_SRV_TYPED_BUF)];
    const float scalar_val = src_scalar[src_idx].x;

    ByteAddressBuffer src_data = rage_raw_srv(t1, 1u);
    const uint src_off = src_idx * 56u;
    const uint4 w0 = src_data.Load4(src_off + 0u);
    const uint4 w1 = src_data.Load4(src_off + 16u);
    const uint4 w2 = src_data.Load4(src_off + 32u);
    const uint2 w3 = src_data.Load2(src_off + 48u);

    RWByteAddressBuffer dst_data = rage_raw_uav(t1, 3u);
    const uint dst_off = dst_idx * 56u;
    dst_data.Store4(dst_off + 0u,  w0);
    dst_data.Store4(dst_off + 16u, w1);
    dst_data.Store4(dst_off + 32u, w2);
    dst_data.Store2(dst_off + 48u, w3);

    RWBuffer<float4> dst_scalar =
        ResourceDescriptorHeap[rage_table_view_slot(t1, 4u, RAGE_NULL_UAV_TYPED_BUF)];
    dst_scalar[dst_idx] = scalar_val.xxxx;
}
