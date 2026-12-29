// Clean-room HLSL implementation of shader_binning_utils:CS_GenerateShaderBinOffsets
// Target key: 919fa8da66a6eee03bbca04385f0fc36 (user_data_dwords=16, static_samplers=0)
// Eliminates Wave64-hardcoded lane_pairs expansion, 40-inst software i64 division,
// and wasted global InterlockedAdd(..., 0) on empty 64-bin groups.

#include "rage_abi.hlsli"
#include "rage_wave.hlsli"

#if !(defined(RAGE_HOST_WAVE) && (RAGE_HOST_WAVE == 64))
groupshared uint g_wave_sum0[16];
groupshared uint g_wave_sum1[16];
groupshared uint g_group_base0;
groupshared uint g_group_base1;
#endif

RAGE_CS_WAVESIZE_64_ONLY
[numthreads(64, 1, 1)]
void CS_GenerateShaderBinOffsets(uint3 gid : SV_GroupID, uint gidx : SV_GroupIndex)
{
    const uint ud0         = g_rage_table_base_bytes.x;
    const uint ud1         = g_rage_table_base_bytes.y;
    const uint num_buckets = g_rage_inline_1.z;
    const uint group_size  = g_rage_inline_1.w;
    const uint has_stream1 = g_rage_inline_2.x;
    const uint num_bins    = g_rage_inline_2.y;

    const uint bin_id    = (gid.x << 6) + gidx;
    const bool in_bounds = (bin_id < num_bins);

    uint count0 = 0u;
    uint count1 = 0u;
    if (in_bounds)
    {
        Buffer<uint> buf_count0 = ResourceDescriptorHeap[
            rage_table_view_slot(ud1, 1u, RAGE_NULL_SRV_TYPED_UINT)];
        count0 = buf_count0[bin_id];

        if (has_stream1 != 0u)
        {
            Buffer<uint> buf_count1 = ResourceDescriptorHeap[
                rage_table_view_slot(ud1, 0u, RAGE_NULL_SRV_TYPED_UINT)];
            count1 = buf_count1[bin_id];
        }
    }

    RWByteAddressBuffer uav_totals = rage_raw_uav(ud1, 2u);

    uint off0 = 0u;
    uint off1 = 0u;

#if defined(RAGE_HOST_WAVE) && (RAGE_HOST_WAVE == 64)
    // Wave64 native single-wave path: 0 LDS, 0 barriers, atomic only for non-empty groups.
    const uint pref0 = WavePrefixSum(count0);
    const uint tot0  = WaveActiveSum(count0);
    uint base0 = 0u;
    if (tot0 != 0u && WaveIsFirstLane())
    {
        uav_totals.InterlockedAdd(0u, tot0, base0);
    }
    off0 = WaveReadLaneFirst(base0) + pref0;

    if (has_stream1 != 0u)
    {
        const uint pref1 = WavePrefixSum(count1);
        const uint tot1  = WaveActiveSum(count1);
        uint base1 = 0u;
        if (tot1 != 0u && WaveIsFirstLane())
        {
            uav_totals.InterlockedAdd(4u, tot1, base1);
        }
        off1 = WaveReadLaneFirst(base1) + pref1;
    }
#else
    // Wave-agnostic path (Wave32 NVIDIA/AMD & Wave4 WARP): preserves 64-bin group allocation.
    const uint lane_cnt = WaveGetLaneCount();
    const uint pref0 = WavePrefixSum(count0);
    const uint wtot0 = WaveActiveSum(count0);
    const uint pref1 = (has_stream1 != 0u) ? WavePrefixSum(count1) : 0u;
    const uint wtot1 = (has_stream1 != 0u) ? WaveActiveSum(count1) : 0u;

    if (lane_cnt == 32u)
    {
        // Fast 2-wave path (NVIDIA / RDNA w32): zero integer division, zero loop.
        const uint wave_id = gidx >> 5;
        if (WaveIsFirstLane())
        {
            g_wave_sum0[wave_id] = wtot0;
            if (has_stream1 != 0u)
            {
                g_wave_sum1[wave_id] = wtot1;
            }
        }
        GroupMemoryBarrierWithGroupSync();

        if (gidx == 0u)
        {
            const uint s0_0 = g_wave_sum0[0];
            const uint acc0 = s0_0 + g_wave_sum0[1];
            uint b0 = 0u;
            if (acc0 != 0u)
            {
                uav_totals.InterlockedAdd(0u, acc0, b0);
            }
            g_wave_sum0[0] = b0;
            g_wave_sum0[1] = b0 + s0_0;

            if (has_stream1 != 0u)
            {
                const uint s1_0 = g_wave_sum1[0];
                const uint acc1 = s1_0 + g_wave_sum1[1];
                uint b1 = 0u;
                if (acc1 != 0u)
                {
                    uav_totals.InterlockedAdd(4u, acc1, b1);
                }
                g_wave_sum1[0] = b1;
                g_wave_sum1[1] = b1 + s1_0;
            }
        }
        GroupMemoryBarrierWithGroupSync();

        off0 = g_wave_sum0[wave_id] + pref0;
        if (has_stream1 != 0u)
        {
            off1 = g_wave_sum1[wave_id] + pref1;
        }
    }
    else
    {
        // Generic fallback (Wave4 WARP / Wave16 / Wave64 without WaveSize attr): bitshift, no udiv.
        const uint lane_shift = firstbitlow(lane_cnt);
        const uint wave_id    = gidx >> lane_shift;
        const uint num_waves  = 64u >> lane_shift;

        if (WaveIsFirstLane())
        {
            g_wave_sum0[wave_id] = wtot0;
            if (has_stream1 != 0u)
            {
                g_wave_sum1[wave_id] = wtot1;
            }
        }
        GroupMemoryBarrierWithGroupSync();

        if (gidx == 0u)
        {
            uint acc0 = 0u;
            uint acc1 = 0u;
            for (uint w = 0u; w < num_waves; ++w)
            {
                uint s0 = g_wave_sum0[w];
                g_wave_sum0[w] = acc0;
                acc0 += s0;
                if (has_stream1 != 0u)
                {
                    uint s1 = g_wave_sum1[w];
                    g_wave_sum1[w] = acc1;
                    acc1 += s1;
                }
            }
            uint b0 = 0u;
            uint b1 = 0u;
            if (acc0 != 0u)
            {
                uav_totals.InterlockedAdd(0u, acc0, b0);
            }
            if (has_stream1 != 0u && acc1 != 0u)
            {
                uav_totals.InterlockedAdd(4u, acc1, b1);
            }
            g_group_base0 = b0;
            g_group_base1 = b1;
        }
        GroupMemoryBarrierWithGroupSync();

        off0 = g_group_base0 + g_wave_sum0[wave_id] + pref0;
        if (has_stream1 != 0u)
        {
            off1 = g_group_base1 + g_wave_sum1[wave_id] + pref1;
        }
    }
#endif

    if (!in_bounds)
    {
        return;
    }

    RWBuffer<uint> uav_off0 = ResourceDescriptorHeap[
        rage_table_view_slot(ud1, 7u, RAGE_NULL_UAV_TYPED_UINT)];
    uav_off0[bin_id] = off0;

    uint bucket;
    if (bin_id == num_bins - 1u)
    {
        bucket = num_buckets - 1u;
    }
    else if (bin_id == num_bins - 2u)
    {
        bucket = num_buckets - 2u;
    }
    else
    {
        ByteAddressBuffer buf_meta = rage_raw_srv(ud0, 36u);
        bucket = buf_meta.Load(bin_id * 116u) >> 22;
    }

    const uint bucket_byte_off = bucket << 5;
    const uint bucket_list_base = bucket * num_bins;

    if (count0 != 0u)
    {
        const uint groups0 = (count0 + group_size - 1u) / group_size;
        RWByteAddressBuffer uav_args0 = rage_raw_uav(ud1, 4u);
        RWBuffer<uint> uav_list0 = ResourceDescriptorHeap[
            rage_table_view_slot(ud1, 8u, RAGE_NULL_UAV_TYPED_UINT)];
        uint dummy = 0u;
        uint slot0 = 0u;
        uav_args0.InterlockedMax(bucket_byte_off, groups0, dummy);
        uav_args0.InterlockedAdd(bucket_byte_off + 4u, 1u, slot0);
        uav_list0[bucket_list_base + slot0] = bin_id;
    }

    if (has_stream1 != 0u)
    {
        RWBuffer<uint> uav_off1 = ResourceDescriptorHeap[
            rage_table_view_slot(ud1, 5u, RAGE_NULL_UAV_TYPED_UINT)];
        uav_off1[bin_id] = off1;

        if (count1 != 0u)
        {
            const uint groups1 = (count1 + group_size - 1u) / group_size;
            RWByteAddressBuffer uav_args1 = rage_raw_uav(ud1, 6u);
            RWBuffer<uint> uav_list1 = ResourceDescriptorHeap[
                rage_table_view_slot(ud1, 3u, RAGE_NULL_UAV_TYPED_UINT)];
            uint dummy = 0u;
            uint slot1 = 0u;
            uav_args1.InterlockedMax(bucket_byte_off, groups1, dummy);
            uav_args1.InterlockedAdd(bucket_byte_off + 4u, 1u, slot1);
            uav_list1[bucket_list_base + slot1] = bin_id;
        }
    }
}
