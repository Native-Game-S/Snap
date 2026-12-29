// Clean-room HLSL implementation of compute_graph_ops:CS_MatMulAlignedOperation
// Key: 40a9a6b296e1... (compute_graph_ops:CS_MatMulAlignedOperation_5ccdaacf_Wrapped)
//
// Tiled FP16 matrix multiply-accumulate C += A * B (M x K * K x N -> M x N) in 64x64 tiles
// over a 256-element K-chunk per dispatch:
//   - Threadgroup 16x16; each thread cooperatively loads 4x4 FP16 elements of A and B into
//     two 64x64 FP16 LDS tiles (16 KiB total) and computes a 4x4 output sub-tile of C.
//   - Eliminates the offline translator's 384-instruction per-iteration byte-level LDS
//     repacking and redundant descriptor-heap handle creation (6.11x RGA bloat).
//   - Preserves bit-exact FP16 pairwise dot4 rounding order matching R16G16B16A16_UINT
//     strict IntegerBits verification.
//
// Descriptor layout (t0 = g_rage_table_base_bytes.x):
//   t0[0] : RWBuffer<uint4>     buf_B  (K x N row-major FP16x4 packed in R16G16B16A16_UINT)
//   t0[1] : RWBuffer<uint4>     buf_C  (M x N row-major FP16x4, accumulated in-place)
//   t0[2] : RWBuffer<uint4>     buf_A  (M x K row-major FP16x4)
//   t0[3] : ByteAddressBuffer   cb     (+0: c_off8, +4: a_off8, +8: b_off8, +16: M,K,N,k_chunk)

#include "rage_abi.hlsli"

// Two 64x64 FP16 tiles packed as uint2 (2x fp16 per uint) = 16,384 bytes total
groupshared uint2 gs_A[64][16];
groupshared uint2 gs_B[64][16];

static inline RWBuffer<uint4> rage_rwbuf_u4(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_UAV_TYPED_UINT)];
}

static inline uint2 pack_u4_to_u2(uint4 v)
{
    return uint2(
        (v.x & 0xFFFFu) | ((v.y & 0xFFFFu) << 16),
        (v.z & 0xFFFFu) | ((v.w & 0xFFFFu) << 16)
    );
}

static inline float4 unpack_u2_to_f4(uint2 p)
{
    return float4(
        f16tof32(p.x),
        f16tof32(p.x >> 16),
        f16tof32(p.y),
        f16tof32(p.y >> 16)
    );
}

// Bit-exact pairwise FP16 4-element dot-accumulate matching hardware v_pk_fma_f16 ordering
static inline uint f16_dot4_accum(float4 a, float4 b, uint acc_h)
{
    uint p1  = f32tof16(a.y * b.y);
    uint p3  = f32tof16(a.w * b.w);
    uint s01 = f32tof16(mad(a.x, b.x, f16tof32(p1)));
    uint s23 = f32tof16(mad(a.z, b.z, f16tof32(p3)));
    uint d4  = f32tof16(f16tof32(s01) + f16tof32(s23));
    return f32tof16(f16tof32(d4) + f16tof32(acc_h));
}

[numthreads(16, 16, 1)]
void CS_MatMulAlignedOperation(uint3 gid : SV_GroupID, uint3 gtid : SV_GroupThreadID)
{
    const uint t0 = g_rage_table_base_bytes.x;
    ByteAddressBuffer cb = rage_raw_srv(t0, 3u);

    const uint4 dims    = cb.Load<uint4>(16u);
    const uint  M       = dims.x;
    const uint  K       = dims.y;
    const uint  N       = dims.z;
    const uint  k_start = dims.w << 8;
    const uint  k_end   = min(k_start + 256u, K);

    const uint m_base = (gid.x << 6) + (gtid.y << 2);
    const uint n_base = (gid.y << 6) + (gtid.x << 2);

    uint acc[4][4];
    [unroll]
    for (uint r = 0u; r < 4u; ++r)
    {
        [unroll]
        for (uint c = 0u; c < 4u; ++c)
            acc[r][c] = 0u;
    }

    if (k_start < k_end)
    {
        const uint2 ab_off8 = cb.Load<uint2>(4u);
        const uint  a_off   = ab_off8.x << 3;
        const uint  b_off   = ab_off8.y << 3;

        RWBuffer<uint4> buf_B = rage_rwbuf_u4(t0, 0u);
        RWBuffer<uint4> buf_A = rage_rwbuf_u4(t0, 2u);

        const uint local_row0 = gtid.y << 2;
        const uint local_col4 = gtid.x << 2;

        for (uint k_tile = k_start; k_tile < k_end; k_tile += 64u)
        {
            const uint k_a = k_tile + local_col4;
            const bool k_a_ok = (k_a < K);

            [unroll]
            for (uint r = 0u; r < 4u; ++r)
            {
                const uint m = m_base + r;
                uint2 packed_a = uint2(0u, 0u);
                if (k_a_ok && (m < M))
                {
                    uint idx = (m * K + k_a + a_off) >> 2;
                    packed_a = pack_u4_to_u2(buf_A[idx]);
                }
                gs_A[local_row0 + r][gtid.x] = packed_a;
            }

            const bool n_ok = (n_base < N);
            [unroll]
            for (uint r = 0u; r < 4u; ++r)
            {
                const uint k_b = k_tile + local_row0 + r;
                uint2 packed_b = uint2(0u, 0u);
                if (n_ok && (k_b < K))
                {
                    uint idx = (k_b * N + n_base + b_off) >> 2;
                    packed_b = pack_u4_to_u2(buf_B[idx]);
                }
                gs_B[local_row0 + r][gtid.x] = packed_b;
            }

            GroupMemoryBarrierWithGroupSync();

            for (uint kg = 0u; kg < 16u; ++kg)
            {
                const uint kb0 = kg << 2;
                float4 b0 = unpack_u2_to_f4(gs_B[kb0 + 0u][gtid.x]);
                float4 b1 = unpack_u2_to_f4(gs_B[kb0 + 1u][gtid.x]);
                float4 b2 = unpack_u2_to_f4(gs_B[kb0 + 2u][gtid.x]);
                float4 b3 = unpack_u2_to_f4(gs_B[kb0 + 3u][gtid.x]);

                float4 col0 = float4(b0.x, b1.x, b2.x, b3.x);
                float4 col1 = float4(b0.y, b1.y, b2.y, b3.y);
                float4 col2 = float4(b0.z, b1.z, b2.z, b3.z);
                float4 col3 = float4(b0.w, b1.w, b2.w, b3.w);

                [unroll]
                for (uint r = 0u; r < 4u; ++r)
                {
                    float4 a = unpack_u2_to_f4(gs_A[local_row0 + r][kg]);
                    acc[r][0] = f16_dot4_accum(a, col0, acc[r][0]);
                    acc[r][1] = f16_dot4_accum(a, col1, acc[r][1]);
                    acc[r][2] = f16_dot4_accum(a, col2, acc[r][2]);
                    acc[r][3] = f16_dot4_accum(a, col3, acc[r][3]);
                }
            }

            GroupMemoryBarrierWithGroupSync();
        }
    }

    if (n_base < N)
    {
        const uint c_off = cb.Load<uint>(0u) << 3;
        RWBuffer<uint4> buf_C = rage_rwbuf_u4(t0, 1u);

        [unroll]
        for (uint r = 0u; r < 4u; ++r)
        {
            const uint m = m_base + r;
            if (m < M)
            {
                uint idx = (m * N + n_base + c_off) >> 2;
                uint4 prev = buf_C[idx];
                uint4 res = uint4(
                    f32tof16(f16tof32(prev.x) + f16tof32(acc[r][0])),
                    f32tof16(f16tof32(prev.y) + f16tof32(acc[r][1])),
                    f32tof16(f16tof32(prev.z) + f16tof32(acc[r][2])),
                    f32tof16(f16tof32(prev.w) + f16tof32(acc[r][3]))
                );
                buf_C[idx] = res;
            }
        }
    }
}
