// Clean-room HLSL implementation of TAA_Utilities:CS_Disocclusion
// Key: 4791687e3a14... (TAA_Utilities:CS_Disocclusion_6789256b_Wrapped)
//
// Algorithm:
//   1. Cooperative 10x10 halo load of scene depth into LDS (with explicit group sync,
//      eliminating the Xbox Wave64 implicit lockstep assumption that bloated Wave32 DXIL +83.8%).
//   2. 3x3 nearest-depth (max reverse-Z) search within screen bounds to select dilated
//      pixel coordinate and sample its motion vector (with 0.01 px deadzone).
//   3. Cooperative 10x10 halo load of GBuffer material/object flags into LDS (with explicit sync),
//      classifying into 3-bit temporal category mask {1, 4, 8} and 3x3 bitwise-OR dilating it.
//   4. 2x2 bilinear reprojection against previous-frame dilated mask & depth: any tap whose
//      category mask is disjoint or whose linearized depth delta exceeds depth_thresh marks
//      disocclusion; weighted average is written to out_disocc_uav alongside dilated mask.
//
// Descriptor layout (t1 = g_rage_table_base_bytes.y):
//   t1[0] : ByteAddressBuffer  cb_proj        (+8: proj_scale, +12: proj_offset)
//   t1[1] : Texture2D<float4>  curr_depth_tex (.x = reverse-Z depth)
//   t1[2] : Texture2D<float4>  gbuf_flags_tex (.y bitcast uint flags)
//   t1[3] : Texture2D<float4>  prev_mask_tex  (.x bitcast uint mask)
//   t1[4] : Texture2D<float4>  velocity_tex   (.xy pixel motion vector)
//   t1[5] : Texture2D<float4>  prev_depth_tex (.x = previous reverse-Z depth)
//   t1[6] : RWTexture2D<float4> out_mask_uav  (asfloat(dilated_mask))
//   t1[7] : RWTexture2D<float4> out_disocc_uav (disocclusion factor in [0, 1])
//   t1[8] : ByteAddressBuffer  cb_params      (+0: res_xy, +8: inv_res_xy, +20: depth_thresh)

#include "rage_abi.hlsli"
#include "rage_wave.hlsli"

groupshared float gs_depth[10][10];
groupshared uint  gs_mask[10][10];

static inline Texture2D<float4> rage_tex2d_f4(uint table_base_bytes, uint slot_in_table)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot_in_table, RAGE_NULL_SRV_TEX2D)];
}

static inline RWTexture2D<float4> rage_rwtex2d_f4(uint table_base_bytes, uint slot_in_table)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot_in_table, RAGE_NULL_UAV_TEX2D)];
}

static inline uint classify_gbuf_temporal_mask(uint raw_flags)
{
    uint m = ((raw_flags & 3u) == 1u) ? 1u : 0u;
    if ((raw_flags & 7u) == 2u)
        m |= 4u;
    return (m == 0u) ? 8u : m;
}

static inline float eval_tap_disocclusion(
    Texture2D<float4> prev_mask_tex,
    Texture2D<float4> prev_depth_tex,
    int2 tap_coord,
    uint dilated_mask,
    float proj_scale,
    float denom_base,
    float curr_lin_z,
    float depth_thresh)
{
    uint prev_mask = asuint(prev_mask_tex.Load(int3(tap_coord, 0)).x);
    if ((prev_mask & dilated_mask) == 0u)
        return 1.0f;

    float prev_d = prev_depth_tex.Load(int3(tap_coord, 0)).x;
    float delta_z = saturate((-proj_scale) * rcp(denom_base - prev_d) + curr_lin_z);
    return (delta_z > depth_thresh) ? 1.0f : 0.0f;
}

RAGE_CS_WAVESIZE_64_ONLY
[numthreads(8, 8, 1)]
void CS_Disocclusion(
    uint3 gid : SV_GroupID,
    uint3 tid : SV_GroupThreadID)
{
    const uint t1 = g_rage_table_base_bytes.y;
    const int2 group_origin = int2(gid.xy << 3);
    const int2 pix = group_origin + int2(tid.xy);
    const uint flat_tid = (tid.y << 3) + tid.x;

    ByteAddressBuffer cb_params = rage_raw_srv(t1, 8u);
    float4 res_and_inv = cb_params.Load<float4>(0u);
    float2 res = res_and_inv.xy;
    float2 inv_res = res_and_inv.zw;

    // Stage 1: Cooperative 10x10 depth halo load into LDS (64 threads -> 100 elements: 1 + 0..1)
    Texture2D<float4> curr_depth_tex = rage_tex2d_f4(t1, 1u);
    {
        uint row0 = flat_tid / 10u;
        uint col0 = flat_tid - row0 * 10u;
        int2 coord0 = group_origin + int2(int(col0) - 1, int(row0) - 1);
        gs_depth[row0][col0] = curr_depth_tex.Load(int3(coord0, 0)).x;
        if (flat_tid < 36u)
        {
            uint idx1 = flat_tid + 64u;
            uint row1 = idx1 / 10u;
            uint col1 = idx1 - row1 * 10u;
            int2 coord1 = group_origin + int2(int(col1) - 1, int(row1) - 1);
            gs_depth[row1][col1] = curr_depth_tex.Load(int3(coord1, 0)).x;
        }
    }
    GroupMemoryBarrierWithGroupSync();

    // Stage 2: 3x3 nearest-depth (max reverse-Z) search within screen bounds
    float best_depth = -3.4028234663852886e+38f;
    int2 best_coord = int2(0, 0);
    [unroll]
    for (int dx = -1; dx <= 1; ++dx)
    {
        int nx = pix.x + dx;
        [unroll]
        for (int dy = -1; dy <= 1; ++dy)
        {
            int ny = pix.y + dy;
            if ((nx | ny) >= 0 && float(nx) < res.x && float(ny) < res.y)
            {
                float d = gs_depth[int(tid.y) + 1 + dy][int(tid.x) + 1 + dx];
                if (d > best_depth)
                {
                    best_depth = d;
                    best_coord = int2(nx, ny);
                }
            }
        }
    }

    // Sample velocity at dilated nearest-depth pixel with 0.01 px deadzone
    Texture2D<float4> velocity_tex = rage_tex2d_f4(t1, 4u);
    float2 vel = velocity_tex.Load(int3(best_coord, 0)).xy;
    float vel_enable = (abs(vel.x) > 0.01f || abs(vel.y) > 0.01f) ? 1.0f : 0.0f;
    float2 curr_uv = (float2(pix) + 0.5f) * inv_res;
    float2 prev_uv = (vel * vel_enable) * inv_res + curr_uv;

    // Stage 3: Cooperative 10x10 GBuffer flags load & 3x3 bitwise-OR mask dilation
    Texture2D<float4> gbuf_flags_tex = rage_tex2d_f4(t1, 2u);
    {
        uint row0 = flat_tid / 10u;
        uint col0 = flat_tid - row0 * 10u;
        int2 coord0 = group_origin + int2(int(col0) - 1, int(row0) - 1);
        uint raw_flags0 = asuint(gbuf_flags_tex.Load(int3(coord0, 0)).y);
        gs_mask[row0][col0] = classify_gbuf_temporal_mask(raw_flags0);
        if (flat_tid < 36u)
        {
            uint idx1 = flat_tid + 64u;
            uint row1 = idx1 / 10u;
            uint col1 = idx1 - row1 * 10u;
            int2 coord1 = group_origin + int2(int(col1) - 1, int(row1) - 1);
            uint raw_flags1 = asuint(gbuf_flags_tex.Load(int3(coord1, 0)).y);
            gs_mask[row1][col1] = classify_gbuf_temporal_mask(raw_flags1);
        }
    }
    GroupMemoryBarrierWithGroupSync();

    uint dilated_mask = 0u;
    [unroll]
    for (uint my = 0u; my < 3u; ++my)
    {
        [unroll]
        for (uint mx = 0u; mx < 3u; ++mx)
        {
            dilated_mask |= gs_mask[tid.y + my][tid.x + mx];
        }
    }

    // Stage 4: 2x2 bilinear reprojection disocclusion test
    float2 prev_px = prev_uv * res - 0.5f;
    int2 p00 = int2(floor(prev_px));
    float2 f = frac(prev_px);
    float omx = 1.0f - f.x;
    float omy = 1.0f - f.y;
    float w00 = omy * omx;
    float w10 = omy * f.x;
    float w01 = omx * f.y;
    float w11 = f.y * f.x;

    // Hoist uniform projection constants & current linear depth out of all 4 bilinear branches
    ByteAddressBuffer cb_proj = rage_raw_srv(t1, 0u);
    float2 proj = cb_proj.Load<float2>(8u);
    float depth_thresh = cb_params.Load<float>(20u);
    float denom_base = proj.y + 1.0f;
    float curr_lin_z = (proj.x == 0.0f) ? 0.0f : (proj.x * rcp(denom_base - best_depth));

    Texture2D<float4> prev_mask_tex  = rage_tex2d_f4(t1, 3u);
    Texture2D<float4> prev_depth_tex = rage_tex2d_f4(t1, 5u);

    float d00 = eval_tap_disocclusion(prev_mask_tex, prev_depth_tex, p00 + int2(0, 0), dilated_mask, proj.x, denom_base, curr_lin_z, depth_thresh);
    float d10 = eval_tap_disocclusion(prev_mask_tex, prev_depth_tex, p00 + int2(1, 0), dilated_mask, proj.x, denom_base, curr_lin_z, depth_thresh);
    float d01 = eval_tap_disocclusion(prev_mask_tex, prev_depth_tex, p00 + int2(0, 1), dilated_mask, proj.x, denom_base, curr_lin_z, depth_thresh);
    float d11 = eval_tap_disocclusion(prev_mask_tex, prev_depth_tex, p00 + int2(1, 1), dilated_mask, proj.x, denom_base, curr_lin_z, depth_thresh);

    float weighted_sum = d00 * w00 + d10 * w10 + d01 * w01 + d11 * w11;
    float weight_sum = (w00 + w10) + w01 + w11;
    float disocc = (weighted_sum == 0.0f) ? 0.0f : (weighted_sum * rcp(weight_sum));

    RWTexture2D<float4> out_mask_uav   = rage_rwtex2d_f4(t1, 6u);
    RWTexture2D<float4> out_disocc_uav = rage_rwtex2d_f4(t1, 7u);
    out_mask_uav[pix]   = asfloat(dilated_mask).xxxx;
    out_disocc_uav[pix] = disocc.xxxx;
}
