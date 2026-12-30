// Clean-room HLSL implementation of TAA_Utilities:CS_SceneColorTemporalResolveDualOutputWithLumaDOFAware
// Key: 87e6a65cc86e... (TAA_Utilities:CS_SceneColorTemporalResolveDualOutputWithLumaDOFAware_ecd3fb1f_Wrapped)
//
// Algorithm:
//   1. Cooperative 10x10 LDS halo load of exposure-scaled scene color + optional DOF CoC flag
//      (|CoC| >= 0.5 px), with explicit GroupMemoryBarrierWithGroupSync() (0 s_barrier on AMD w64
//      via RAGE_CS_WAVESIZE_64_ONLY; wave-agnostic on w32/WARP Wave4, fixing +82.5% W32 DXIL bloat).
//   2. 3x3 Karis-weighted first & second moments over both full neighborhood and DOF-masked subset;
//      selects DOF-masked neighborhood statistics whenever any DOF-flagged neighbor exists.
//   3. Motion-vector reprojection with 5-tap Catmull-Rom bicubic history reconstruction,
//      4-tap GatherRed disocclusion max, velocity-adaptive variance box clamping, and temporal blend.
//   4. Writes luma UAV (t1[10]) and dual scene-color outputs as either packed R9G9B9E5 (t1[9], t1[11])
//      or uncompressed float4 (t1[7], t1[8]).
//
// Descriptor layout:
//   t0[4]  : ByteAddressBuffer  cb_exposure      (+0: curr_exp_scale, +4: out_inv_exp_scale)
//   t0[7]  : ByteAddressBuffer  cb_prev_exposure (+0: prev_exp_scale)
//   t0[18] : Texture2D<float4>  luma_exp_tex     ((0,0).x)
//   t1[0]  : ByteAddressBuffer  cb_dof_lens      (+4: f_val, +8: coc_scale, +12: focus_dist)
//   t1[1]  : ByteAddressBuffer  cb_vel           (+76: float2 vel_scale)
//   t1[2]  : Texture2D<float4>  depth_tex        (SampleLevel s1)
//   t1[3]  : Texture2D<float4>  history_tex      (5-tap Catmull-Rom via s0)
//   t1[4]  : Texture2D<float4>  velocity_tex     (SampleLevel s0)
//   t1[5]  : Texture2D<float4>  disocc_tex       (GatherRed s1)
//   t1[6]  : Texture2D<float4>  curr_color_tex   (SampleLevel s0)
//   t1[7]  : RWTexture2D<float4> out_color_0     (unpacked float4)
//   t1[8]  : RWTexture2D<float4> out_color_1     (unpacked float4)
//   t1[9]  : RWTexture2D<float4> out_packed_0    (asfloat(r9g9b9e5))
//   t1[10] : RWTexture2D<float4> out_luma        (curr_luma, prev_luma, curr_luma, curr_luma)
//   t1[11] : RWTexture2D<float4> out_packed_1    (asfloat(r9g9b9e5))
//   t1[12] : ByteAddressBuffer  cb_dof_proj      (+8: depth_proj, +80: coc_ranges, +144: coc_radii, +168/+180/+220/+232)
//   t1[13] : ByteAddressBuffer  cb_taa           (+0: float4(res, inv_res), +16: force_reset, +24: pack_r9g9b9e5)

#include "rage_abi.hlsli"
#include "rage_wave.hlsli"

SamplerState g_samp0 : register(s0, space0);
SamplerState g_samp1 : register(s1, space0);

static const float3 kLumaW = float3(0.21250000596046448f, 0.715399980545044f, 0.07209999859333038f);

groupshared float4 gs_halo[10][10]; // .rgb = exposure-scaled scene color, .w = dof_flag (0 or 1)

static inline Texture2D<float4> rage_tex2d_f4(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_SRV_TEX2D)];
}

static inline RWTexture2D<float4> rage_rwtex2d_f4(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_UAV_TEX2D)];
}

static inline float eval_luma(float3 c)
{
    return mad(kLumaW.z, c.b, mad(kLumaW.x, c.r, kLumaW.y * c.g));
}

static inline float eval_karis_w(float3 c, float luma_exp_scale)
{
    return rcp(mad(eval_luma(c), luma_exp_scale, 1.0f));
}

static inline float3 zmul3(float s, float3 v)
{
    return float3(
        (v.x == 0.0f) ? 0.0f : (s * v.x),
        (v.y == 0.0f) ? 0.0f : (s * v.y),
        (v.z == 0.0f) ? 0.0f : (s * v.z));
}

static inline float eval_dof_coc_flag(
    Texture2D<float4> depth_tex,
    float2 sample_uv,
    float f_val,
    float coc_scale,
    float focus_dist,
    float2 depth_proj,
    uint simple_mode,
    float4 coc_ranges,
    float2 coc_radii,
    float inv_near_span,
    float inv_far_span,
    float sensor_scale,
    float max_coc_px,
    float coc_res_scale)
{
    if (f_val >= focus_dist)
        return 0.0f;

    float raw_d = depth_tex.SampleLevel(g_samp1, sample_uv, 0.0f).x;
    float denom = (1.0f - raw_d) + depth_proj.y;
    float lin_z = (depth_proj.x == 0.0f) ? 0.0f : (depth_proj.x * rcp(denom));

    float coc = 0.0f;
    if (simple_mode != 0u)
    {
        if (lin_z < coc_ranges.y)
        {
            float d = lin_z - coc_ranges.x;
            float t = saturate((d == 0.0f) ? 0.0f : (d * inv_near_span));
            coc = coc_radii.x * mad(t * t, mad(-2.0f, t, 3.0f), -1.0f);
        }
        else if (lin_z > coc_ranges.z)
        {
            float d = lin_z - coc_ranges.z;
            float t = saturate((d == 0.0f) ? 0.0f : (d * inv_far_span));
            coc = (coc_radii.y * (t * t)) * mad(-2.0f, t, 3.0f);
        }
    }
    else
    {
        float z_mm = 1000.0f * lin_z;
        float num = mad(1000.0f, lin_z, -focus_dist);
        float q1 = (num == 0.0f) ? 0.0f : (num * rcp(z_mm));
        float q2 = (f_val == 0.0f) ? 0.0f : (f_val * rcp(focus_dist - f_val));
        float ks = coc_scale * sensor_scale;
        float p1 = (ks == 0.0f) ? 0.0f : (ks * q1);
        float p2 = (p1 == 0.0f) ? 0.0f : (p1 * q2);
        coc = coc_res_scale * (0.5f * (max_coc_px * clamp(p2, -1.0f, 1.0f)));

        if (coc_radii.x > 0.0f || coc_radii.y > 0.0f)
        {
            if (lin_z < coc_ranges.y)
            {
                float d = lin_z - coc_ranges.x;
                float t = saturate((d == 0.0f) ? 0.0f : (d * inv_near_span));
                float near_coc = coc_radii.x * mad(t * t, mad(-2.0f, t, 3.0f), -1.0f);
                coc = min(coc, near_coc);
            }
            else if (lin_z > coc_ranges.z)
            {
                float d = lin_z - coc_ranges.z;
                float t = saturate((d == 0.0f) ? 0.0f : (d * inv_far_span));
                float far_coc = (coc_radii.y * (t * t)) * mad(-2.0f, t, 3.0f);
                coc = max(coc, far_coc);
            }
        }
    }

    coc = clamp(coc, -23.0f, 23.0f);
    return (abs(coc) < 0.5f) ? 0.0f : 1.0f;
}

static inline uint pack_r9g9b9e5(float3 rgb)
{
    float3 c = clamp(rgb, 0.0f, 65408.0f);
    float max_c = max(max(max(1.52587890625e-05f, c.r), c.g), c.b);
    uint shared_exp = (asuint(max_c) + 0x07804000u) & 0x7F800000u;
    float scale_f = asfloat(shared_exp);
    uint r9 = asuint(scale_f + c.r) & 511u;
    uint g9 = asuint(scale_f + c.g);
    uint b9 = asuint(scale_f + c.b);
    uint exp_bits = (shared_exp << 4) + 0x10000000u;
    return exp_bits | (b9 << 18) | (g9 << 9) | r9;
}

RAGE_CS_WAVESIZE_64_ONLY
[numthreads(8, 8, 1)]
void CS_SceneColorTemporalResolveDualOutputWithLumaDOFAware(
    uint3 gid : SV_GroupID,
    uint3 tid : SV_GroupThreadID)
{
    const uint t0 = g_rage_table_base_bytes.x;
    const uint t1 = g_rage_table_base_bytes.y;

    const int2 group_origin = int2(gid.xy << 3);
    const uint2 pix = (gid.xy << 3) + tid.xy;
    const uint flat_tid = (tid.y << 3) + tid.x;

    float luma_exp_scale = rage_tex2d_f4(t0, 18u).Load(int3(0, 0, 0)).x;

    ByteAddressBuffer cb_taa = rage_raw_srv(t1, 13u);
    float4 res_inv = cb_taa.Load<float4>(0u);
    float2 res = res_inv.xy;
    float2 inv_res = res_inv.zw;

    // Stage 1: Cooperative 10x10 halo load into LDS (64 threads -> 100 elements)
    {
        int max_x = int(res.x) - 1;
        int max_y = int(res.y) - 1;

        ByteAddressBuffer cb_dof_proj = rage_raw_srv(t1, 12u);
        float2 depth_proj = cb_dof_proj.Load<float2>(8u);
        float4 coc_ranges = cb_dof_proj.Load<float4>(80u);
        float2 coc_radii  = cb_dof_proj.Load<float2>(144u);
        float  sensor_scale  = cb_dof_proj.Load<float>(168u);
        float  coc_res_scale = cb_dof_proj.Load<float>(180u);
        float  max_coc_px    = cb_dof_proj.Load<float>(220u);
        uint   simple_mode   = cb_dof_proj.Load<uint>(232u);
        float  inv_near_span = rcp(coc_ranges.y - coc_ranges.x);
        float  inv_far_span  = rcp(coc_ranges.w - coc_ranges.z);

        ByteAddressBuffer cb_exp      = rage_raw_srv(t0, 4u);
        ByteAddressBuffer cb_dof_lens = rage_raw_srv(t1, 0u);
        float  curr_exp_scale = cb_exp.Load<float>(0u);
        float3 lens3          = cb_dof_lens.Load<float3>(4u);
        float  f_val          = lens3.x;
        float  coc_scale      = lens3.y;
        float  focus_dist     = lens3.z;

        Texture2D<float4> curr_color_tex = rage_tex2d_f4(t1, 6u);
        Texture2D<float4> depth_tex      = rage_tex2d_f4(t1, 2u);

        // Uniform runtime loop bound (always 100 when res.x > 0) keeps LLVM from
        // force-unrolling the 2-pass halo loop and duplicating eval_dof_coc_flag.
        const uint halo_end = (res.x > 0.0f) ? 100u : 0u;
        [loop]
        for (uint idx = flat_tid; idx < halo_end; idx += 64u)
        {
            uint row = idx / 10u;
            uint col = idx - row * 10u;
            int px = clamp(group_origin.x - 1 + int(col), 0, max_x);
            int py = clamp(group_origin.y - 1 + int(row), 0, max_y);
            float2 suv = (float2(uint(px), uint(py)) + 0.5f) * inv_res;

            float3 c = curr_color_tex.SampleLevel(g_samp0, suv, 0.0f).rgb * curr_exp_scale;
            float dof_flag = eval_dof_coc_flag(
                depth_tex, suv, f_val, coc_scale, focus_dist, depth_proj,
                simple_mode, coc_ranges, coc_radii, inv_near_span, inv_far_span,
                sensor_scale, max_coc_px, coc_res_scale);
            gs_halo[row][col] = float4(c, dof_flag);
        }
    }
    GroupMemoryBarrierWithGroupSync();

    // Stage 2: 3x3 Karis-weighted first & second moments (center first, then 8 neighbors)
    float4 center_s = gs_halo[tid.y + 1u][tid.x + 1u];
    float  c_kw     = eval_karis_w(center_s.rgb, luma_exp_scale);
    float3 c_kc     = zmul3(c_kw, center_s.rgb);
    float  c_f      = center_s.w;
    float4 c_full   = float4(c_kc, c_kw);

    float4 full_m1 = c_full;
    float4 full_m2 = c_full * c_full;
    float4 dof_m1  = (c_f == 0.0f) ? float4(0.0f, 0.0f, 0.0f, 0.0f) : c_full;
    float4 dof_m2  = dof_m1 * dof_m1;
    float  dof_cnt = c_f;

    [unroll]
    for (int dx = -1; dx <= 1; ++dx)
    {
        uint hx = uint(int(tid.x) + 1 + dx);
        [unroll]
        for (int dy = -1; dy <= 1; ++dy)
        {
            if (dx == 0 && dy == 0)
                continue;
            uint hy = uint(int(tid.y) + 1 + dy);
            float4 s = gs_halo[hy][hx];
            float  kw = eval_karis_w(s.rgb, luma_exp_scale);
            float3 kc = zmul3(kw, s.rgb);
            float  f  = s.w;
            float4 kv = float4(kc, kw);
            float4 dv = (f == 0.0f) ? float4(0.0f, 0.0f, 0.0f, 0.0f) : kv;

            dof_cnt += f;
            full_m1.rgb = mad(kw, s.rgb, full_m1.rgb);
            full_m1.w  += kw;
            full_m2     = mad(kv, kv, full_m2);
            dof_m1      = mad(kv, f, dof_m1);
            dof_m2      = mad(dv, dv, dof_m2);
        }
    }

    bool use_dof     = (dof_m1.w > 0.0f);
    bool partial_dof = use_dof && (dof_cnt < 9.0f);
    float4 sel_center = (use_dof && c_f == 0.0f) ? float4(0.0f, 0.0f, 0.0f, 0.0f) : c_full;
    float4 sel_m1     = use_dof ? dof_m1  : full_m1;
    float4 sel_m2     = use_dof ? dof_m2  : full_m2;
    float  sel_cnt    = use_dof ? dof_cnt : 9.0f;

    // Stage 3: Velocity reprojection, 5-tap Catmull-Rom history, variance box clamp & blend
    float2 pix_uv = (float2(pix) + 0.5f) * inv_res;
    float2 vel_scale = rage_raw_srv(t1, 1u).Load<float2>(76u);
    float2 vel = rage_tex2d_f4(t1, 4u).SampleLevel(g_samp0, pix_uv, 0.0f).xy;
    float2 prev_uv = mad(vel_scale, vel, pix_uv);

    bool in_screen = (prev_uv.x > 0.0f) && (prev_uv.y > 0.0f) && (prev_uv.x < 1.0f) && (prev_uv.y < 1.0f);
    uint force_reset = cb_taa.Load<uint>(16u);

    float4 resolved;
    float3 prev_luma_rgb;

    if (!in_screen || force_reset != 0u)
    {
        float inv_n = rcp(sel_cnt);
        resolved = sel_m1 * inv_n;
        prev_luma_rgb = float3(0.0f, 0.0f, 0.0f);
    }
    else
    {
        // 5-tap Catmull-Rom bicubic history filter
        float2 sample_pos = mad(res, prev_uv, -0.5f);
        float2 fl = floor(sample_pos);
        float2 tc1 = fl + 0.5f;
        float2 f = mad(res, prev_uv, -tc1);
        float2 f2 = f * f;
        float2 f3 = f2 * f;

        float2 w0  = mad(f, f, -0.5f * mad(f, f2, f));
        // Preserve exact fused mad(1.5, f^3, -2.5*f^2) + 1.0 ordering (prevents backend Horner
        // factoring across 0.5/256 texel quantization boundaries without !dx.precise disabling FMA).
        uint   z_op  = (res.x == 0.0f) ? 1u : 0u;
        float2 f3_op = asfloat(asuint(f3) | z_op);
        float2 w1_t  = mad(1.5f, f3_op, -(2.5f * f2));
        float2 w1    = asfloat(asuint(w1_t) | z_op) + 1.0f;
        float2 f2mf  = mad(f, f, -f);
        float2 w3    = (0.5f * f) * f2mf;
        float2 w12   = mad(-0.5f * f, f2mf, 1.0f) - w0;
        float2 w2    = w12 - asfloat(asuint(w1) | z_op);

        float2 rcp_res = rcp(res);
        float2 tc0  = (fl - 0.5f) * rcp_res;
        float2 tc12 = mad(w2, rcp(w12), tc1) * rcp_res;
        float2 tc3  = (fl + 2.5f) * rcp_res;

        float wt_top = w12.x * w0.y;
        float wt_l   = w0.x  * w12.y;
        float wt_c   = w12.x * w12.y;
        float wt_r   = w3.x  * w12.y;
        float wt_bot = w12.x * w3.y;
        float wt_sum = mad(w12.y, w3.x, mad(w12.y, w12.x, mad(w12.x, mad(0.5f * f.y, f2mf.y, w0.y), wt_l)));

        Texture2D<float4> hist_tex = rage_tex2d_f4(t1, 3u);
        float3 h_sum = hist_tex.SampleLevel(g_samp0, float2(tc12.x, tc0.y), 0.0f).rgb * wt_top;
        h_sum = mad(hist_tex.SampleLevel(g_samp0, float2(tc0.x, tc12.y), 0.0f).rgb, wt_l, h_sum);
        h_sum = mad(hist_tex.SampleLevel(g_samp0, float2(tc12.x, tc12.y), 0.0f).rgb, wt_c, h_sum);
        h_sum = mad(hist_tex.SampleLevel(g_samp0, float2(tc3.x, tc12.y), 0.0f).rgb, wt_r, h_sum);
        h_sum = mad(hist_tex.SampleLevel(g_samp0, float2(tc12.x, tc3.y), 0.0f).rgb, wt_bot, h_sum);

        float prev_exp_scale = rage_raw_srv(t0, 7u).Load<float>(0u);
        float3 hist_rgb = zmul3(prev_exp_scale, zmul3(rcp(wt_sum), h_sum));
        float  hist_kw  = eval_karis_w(hist_rgb, luma_exp_scale);
        float4 hist_k   = float4(zmul3(hist_kw, hist_rgb), hist_kw);

        // Disocclusion max & velocity-adaptive blend / variance clamp
        float4 dis_g = rage_tex2d_f4(t1, 5u).GatherRed(g_samp1, pix_uv);
        float max_disocc = max(max(max(dis_g.x, dis_g.y), dis_g.z), dis_g.w);

        float speed_t = saturate(0.10000000149011612f * sqrt(mad(vel.x, vel.x, vel.y * vel.y)));
        float base_alpha   = mad(speed_t, -0.050000011920928955f, 0.949999988079071f);
        float disocc_slope = mad(speed_t,  0.050000011920928955f, -0.699999988079071f);
        float blend        = mad(max_disocc, disocc_slope, base_alpha);
        float sigma_scale  = mad(-0.75f, speed_t, 1.5f);

        float  inv_n = rcp(sel_cnt);
        float4 mean  = float4(zmul3(inv_n, sel_m1.rgb), (sel_m1.w == 0.0f) ? 0.0f : (inv_n * sel_m1.w));
        float4 var   = mad(inv_n, sel_m2, -(mean * mean));
        float4 stdv  = sqrt(abs(var));
        float4 ext   = (sigma_scale == 0.0f) ? float4(0.0f, 0.0f, 0.0f, 0.0f) : (stdv * sigma_scale);
        float4 box_min = mad(inv_n, sel_m1, -ext);
        float4 box_max = mad(stdv, sigma_scale, mean);

        float4 clamped_hist = clamp(hist_k, box_min, box_max);
        resolved = mad(clamped_hist - sel_center, blend, sel_center);
        prev_luma_rgb = partial_dof ? resolved.rgb : hist_k.rgb;
    }

    // Stage 4: Luma UAV + dual output (packed R9G9B9E5 or float4)
    float luma_curr = eval_luma(resolved.rgb) * luma_exp_scale;
    float luma_prev = eval_luma(prev_luma_rgb) * luma_exp_scale;
    rage_rwtex2d_f4(t1, 10u)[pix] = float4(luma_curr, luma_prev, luma_curr, luma_curr);

    float out_inv_exp = rage_raw_srv(t0, 4u).Load<float>(4u);
    float3 out_rgb = zmul3(out_inv_exp, zmul3(rcp(resolved.w), resolved.rgb));

    if (cb_taa.Load<uint>(24u) != 0u)
    {
        float pf = asfloat(pack_r9g9b9e5(out_rgb));
        rage_rwtex2d_f4(t1, 9u)[pix]  = pf.xxxx;
        rage_rwtex2d_f4(t1, 11u)[pix] = pf.xxxx;
    }
    else
    {
        rage_rwtex2d_f4(t1, 7u)[pix] = float4(out_rgb, 0.0f);
        rage_rwtex2d_f4(t1, 8u)[pix] = float4(out_rgb, 0.0f);
    }
}
