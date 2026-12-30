// Clean-room HLSL implementation of indirect_diffuse_lighting:CS_ScreenProbes_Inject
// Key: 0f42d8e0b8e9... (indirect_diffuse_lighting:CS_ScreenProbes_Inject_19876d57_Wrapped)
//
// Injects up to 128 traced GI rays per screen probe into an 8x8 octahedral radiance + hit-distance
// atlas, plus optional 8-ray Karis-weighted sky/bounce summary and volumetric rain/cloud probe
// shadowing (using explicit GroupMemoryBarrierWithGroupSync around all LDS communication):
//   - Eliminates the offline translator's 2.35x RGA bloat (30x scalar WaveReadLaneFirst overhead,
//     redundant heap handle creation, and 300-line unrolled 8-ray Karis loop).
//   - Uses wave_policy = "wave64_explicit_w32_agnostic" so AMD Wave64 runs the 8x8 group as a
//     single wave while Wave32 remains wave-agnostic (WARP Wave4 safe).
//
// Descriptor layout (t0 = ud[0], t1 = ud[1], static samplers s0, s1, s2):
//   t0[7]   : Buffer<float4>      ray_dir_packed     (u32 packed octahedral ray dir, bit31 = invalid)
//   t0[19]  : ByteAddressBuffer   mat_table          (stride 116 B: +0 flags, +88 signed R9G9B9E5 color)
//   t0[21]  : ByteAddressBuffer   env_height_table   (stride 4 B: f16 rain ceiling height)
//   t0[23]  : ByteAddressBuffer   cb_inv_exp         (+0: inv_exposure)
//   t0[28]  : ByteAddressBuffer   cb_gi_grid         (cascaded probe grid + sun dir + cloud shadow params)
//   t0[31]  : ByteAddressBuffer   cb_world           (+836: rain map bounds, +1324: csm cascade0 flag)
//   t0[50]  : Buffer<float4>      probe_grid_cells   (packed cell descriptor)
//   t0[57]  : Texture2D<float4>   probe_grid_depth   (octahedral probe visibility depth atlas)
//   t0[60]  : Texture2D<float4>   sun_csm_tex        (4-cascade sun shadow map, SampleCmpLevelZero s2)
//   t0[80]  : Texture2D<float4>   auto_exp_tex       (texel (0,0).x = auto exposure)
//   t0[89]  : Texture2D<float4>   cloud_shadow_tex   (SampleLevel s1 mip 1)
//   t0[93]  : Texture2D<float4>   rain_density_tex   (SampleLevel s1 mip 0 .z)
//   t0[123] : ByteAddressBuffer   cb_rain_misc       (+1888: rain scale, +2764: rain max height)
//   t1[0]   : ByteAddressBuffer   cb_csm_bias        (+272: .z bias scale)
//   t1[1]   : ByteAddressBuffer   inst_mat_b         (stride 64 B, +52: base material index)
//   t1[2]   : Buffer<uint4>       cell_height_buf    (f16 ceiling height per grid cell)
//   t1[3]   : Buffer<float4>      ray_hit_meta       (3 dwords per ray: w0, w1, w2)
//   t1[4]   : Buffer<float4>      ray_radiance       (packed R9G9B9E5)
//   t1[5]   : Buffer<float4>      ray_hit_dist       (float hit distance)
//   t1[6]   : Buffer<float4>      probe_init_weight  (initial u32 weight)
//   t1[7]   : ByteAddressBuffer   inst_mat_a         (stride 64 B, +52: base material index)
//   t1[8]   : ByteAddressBuffer   cb_view            (+16/+28/+40: ray basis, +72/+76: sub scale & inv dim)
//   t1[9]   : ByteAddressBuffer   probe_header       (stride 12 B: packed_xy_flags, lin_z, packed_n_mat)
//   t1[10]  : RWBuffer<float4>    dst_rain_stats     (packed u16 rain/cloud stats)
//   t1[11]  : RWBuffer<float4>    dst_sub_weight     (u32 sub weight)
//   t1[12]  : RWBuffer<float4>    dst_sky_avg        (packed R9G9B9E5 8-ray average)
//   t1[13]  : RWTexture2D<float4> dst_probe_dist     (8x8 octahedral hit distance)
//   t1[14]  : RWTexture2D<float4> dst_probe_rad_fp   (8x8 octahedral radiance RGBA16F)
//   t1[15]  : RWTexture2D<float4> dst_probe_rad_r9   (8x8 octahedral radiance R9G9B9E5)
//   t1[16]  : ByteAddressBuffer   cb_csm_cloud       (cloud shadow + 4-cascade sun CSM params)
//   t1[17]  : ByteAddressBuffer   cb_gi_misc         (+84: sub scale, +192: rain origin, +200: rain dz)
//   t1[18]  : ByteAddressBuffer   cb_probe_cfg       (+44: use_r9g9b9e5, +476: hg_g)

#include "rage_abi.hlsli"
#include "rage_wave.hlsli"

SamplerState           g_samp0 : register(s0, space0); // point clamp (probe depth gather)
SamplerState           g_samp1 : register(s1, space0); // linear clamp (rain & cloud maps)
SamplerComparisonState g_samp2 : register(s2, space0); // comparison linear (sun CSM)

// LDS layout (matching exact 768-dword / 3072-byte footprint, explicit barriers around all sync)
groupshared uint   gs_max_rain_h;
groupshared uint   gs_sum_cloud;
groupshared uint   gs_sum_lit;
groupshared uint   gs_valid_cnt;
groupshared uint   gs_sub_weight;
groupshared float3 gs_ray_dir[128];
groupshared uint2  gs_ray_rad_dist[128];

static inline Texture2D<float4> rage_tex2d_f4(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_SRV_TEX2D)];
}

static inline RWTexture2D<float4> rage_rwtex2d_f4(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_UAV_TEX2D)];
}

static inline Buffer<float4> rage_tbuf_f4(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_SRV_TYPED_BUF)];
}

static inline Buffer<uint4> rage_tbuf_u4(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_SRV_TYPED_UINT)];
}

static inline RWBuffer<float4> rage_rwbuf_f4(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_UAV_TYPED_BUF)];
}

static inline float safe_mul(float a, float b)
{
    return (a == 0.0f) ? 0.0f : (a * b);
}

static inline uint pack_r9g9b9e5(float3 rgb)
{
    float3 c = clamp(rgb, 0.0f, 65408.0f);
    float m = max(max(1.52587890625e-5f, c.r), max(c.g, c.b));
    uint exp_bits = (asuint(m) + 0x07804000u) & 0x7F800000u;
    float bias_f = asfloat(exp_bits);
    uint rb = asuint(bias_f + c.r) & 0x1FFu;
    uint gb = asuint(bias_f + c.g);
    uint bb = asuint(bias_f + c.b);
    return ((exp_bits << 4) + 0x10000000u) | (bb << 18) | (gb << 9) | rb;
}

static inline float3 unpack_r9g9b9e5(uint p)
{
    float scale = exp2(float(int(p >> 27) - 24));
    return float3(
        safe_mul(float(p & 511u), scale),
        safe_mul(float((p >> 9) & 511u), scale),
        safe_mul(float((p >> 18) & 511u), scale)
    );
}

// Equal-area concentric octahedral map [-1, 1]^2 -> unit sphere direction
// Uses an opaque bitwise-OR on `ang = t2 * 2*pi` (NO `precise` keyword, so `mad()` stays
// `v_fma_f32`) to stop AMD's backend from folding `(t2 * 2*pi) * (1 / 2*pi)` into bare `t2`.
static inline float3 concentric_oct_to_dir(float u, float v, uint opaque_zero)
{
    float au = abs(u);
    float av = abs(v);
    float d  = (1.0f - au) - av;
    float r  = 1.0f - abs(d);
    float phi = (r != 0.0f) ? (0.785398185f * mad(av - au, rcp(r), 1.0f)) : 0.0f;

    // Exact quadrant-0 range-reduced trig matching hardware sin/cos + 0.25/0.5 exact zeros
    float t0 = phi * 0.159154937f;
    float t1 = mad(phi, 0.159154937f, -trunc(t0));
    float t2 = (t1 == 0.0f) ? t1 : (t1 - round(t1));
    float ang_bar = asfloat(asuint(t2 * 6.28318548f) | opaque_zero);
    float at2 = abs(t2);
    float sp = (at2 == 0.5f)  ? 0.0f : sin(ang_bar);
    float cp = (at2 == 0.25f) ? 0.0f : cos(ang_bar);

    float s = safe_mul(sqrt(mad(-r, r, 2.0f)), r);
    float sx = (u < 0.0f) ? -abs(cp) : abs(cp);
    float sy = (v < 0.0f) ? -abs(sp) : abs(sp);
    float az = abs(mad(-r, r, 1.0f));
    float sz = (d < 0.0f) ? -az : az;

    return float3(safe_mul(sx, s), safe_mul(sy, s), sz);
}

// Fast polynomial equal-area unit sphere -> octahedral [0, 1]^2 encoding (matching L733)
static inline float2 dir_to_concentric_oct01(float3 d)
{
    float ax = abs(d.x);
    float ay = abs(d.y);
    float mx = max(ax, ay);
    float mn = min(ax, ay);
    float t  = mn * rcp(mx + 5.42101086e-20f);

    float p = 0.0419038832f - 0.0251390971f * t;
    p = 0.08817707f    + t * p;
    p = -0.247333735f  + t * p;
    p = 0.00615720171f + t * p;
    p = 0.636226535f   + t * p;
    p = t * p;

    float phi = (ax < ay) ? (0.999995947f - p) : (4.06758545e-06f + p);
    float r   = sqrt(1.0f - abs(d.z));
    float v   = safe_mul(r, phi);
    float u   = r - v;

    float ou = (d.z < 0.0f) ? (1.0f - v) : u;
    float ov = (d.z < 0.0f) ? (1.0f - u) : v;

    ou = (d.x < 0.0f) ? -ou : ou;
    ov = (d.y < 0.0f) ? -ov : ov;

    return float2(ou * 0.5f + 0.5f, ov * 0.5f + 0.5f);
}

RAGE_CS_WAVESIZE_64_ONLY
[numthreads(8, 8, 1)]
void CS_ScreenProbes_Inject(uint3 gid : SV_GroupID, uint3 gtid : SV_GroupThreadID)
{
    const uint t0 = g_rage_table_base_bytes.x;
    const uint t1 = g_rage_table_base_bytes.y;
    const uint probe_id = gid.x;
    const uint flat_tid = (gtid.y << 3) + gtid.x;
    const uint opaque_zero = (t0 == 0xFFFFFFFFu) ? 1u : 0u;

    // 1. Load probe header & early-exit invalid probes
    const uint3 hdr_raw = rage_raw_srv(t1, 9u).Load<uint3>(probe_id * 12u);
    const float lin_z   = asfloat(hdr_raw.y);
    if (lin_z < 0.0f)
        return;

    const uint packed_xy_flags = hdr_raw.x;
    const uint packed_n_mat    = hdr_raw.z;
    const uint probe_flags     = packed_xy_flags >> 26;

    // Decode probe world normal & Duff ONB (precise prevents AMD FMA-contraction drift vs Oracle)
    precise float3 n_scaled = float3(
        float(packed_n_mat & 255u),
        float((packed_n_mat >> 8) & 255u),
        float((packed_n_mat >> 16) & 255u)
    ) * 0.00784313772f;
    precise float3 n_raw = n_scaled - 1.0f;

    precise float n_len2 = (n_raw.y * n_raw.y + n_raw.x * n_raw.x) + n_raw.z * n_raw.z;
    const float inv_nlen = rsqrt(asfloat(asuint(n_len2)));
    const float3 N = float3(
        safe_mul(n_raw.x, inv_nlen),
        safe_mul(n_raw.y, inv_nlen),
        safe_mul(n_raw.z, inv_nlen)
    );

    const float sgn    = (N.z >= 0.0f) ? 1.0f : -1.0f;
    const float inv_zp = rcp(N.z + sgn);
    const float ax     = safe_mul(N.x, inv_zp);
    const float ay     = safe_mul(N.y, inv_zp);
    const float nx_sgn = safe_mul(N.x, sgn);
    // Prevent AMD FMA-contraction on `nx_sgn * ax - 1.0f` while keeping `inv_zp` as v_rcp_f32
    precise float onb_b0x_prod = asfloat(asuint(safe_mul(nx_sgn, ax)) | opaque_zero);
    precise float onb_b0x_p    = onb_b0x_prod - 1.0f;
    const float onb_b0x = onb_b0x_p;
    const float onb_b1x = safe_mul(N.x, ay);
    const float onb_b0y = onb_b1x * sgn;
    precise float onb_b1y_prod = asfloat(asuint(safe_mul(N.y, ay)) | opaque_zero);
    precise float onb_b1y_p    = onb_b1y_prod - sgn;
    const float onb_b1y = onb_b1y_p;

    // Reconstruct probe camera-relative world position
    ByteAddressBuffer cb_view = rage_raw_srv(t1, 8u);
    const float2 inv_dim = cb_view.Load<float2>(76u);
    const float3 r0      = cb_view.Load<float3>(16u);
    const float3 r1      = cb_view.Load<float3>(28u);
    const float3 r2      = cb_view.Load<float3>(40u);

    const float px_f  = float(packed_xy_flags & 8191u) + 0.5f;
    const float py_f  = float((packed_xy_flags >> 13) & 8191u) + 0.5f;
    const float ndc_x = px_f * (inv_dim.x + inv_dim.x) - 1.0f;
    const float ndc_y = 1.0f - py_f * (inv_dim.y + inv_dim.y);

    const float3 probe_pos = float3(
        ((r0.y * ndc_y) + (r0.x * ndc_x)) + r0.z,
        ((r1.y * ndc_y) + (r1.x * ndc_x)) + r1.z,
        ((r2.y * ndc_y) + (r2.x * ndc_x)) + r2.z
    ) * lin_z;

    // Initialize LDS counters on thread 0
    if (flat_tid == 0u)
    {
        gs_max_rain_h = 0u;
        gs_sum_cloud  = 0u;
        gs_sum_lit    = 0u;
        gs_valid_cnt  = 0u;
        gs_sub_weight = asuint(rage_tbuf_f4(t1, 6u)[probe_id].x);
    }
    GroupMemoryBarrierWithGroupSync();

    // 2. Process up to 128 rays (2 passes of 64 threads)
    Buffer<float4>    ray_dir_buf  = rage_tbuf_f4(t0, 7u);
    Buffer<float4>    ray_meta_buf = rage_tbuf_f4(t1, 3u);
    Buffer<float4>    ray_rad_buf  = rage_tbuf_f4(t1, 4u);
    Buffer<float4>    ray_dist_buf = rage_tbuf_f4(t1, 5u);
    ByteAddressBuffer cb_gi_grid   = rage_raw_srv(t0, 28u);
    ByteAddressBuffer cb_gi_misc   = rage_raw_srv(t1, 17u);
    ByteAddressBuffer cb_rain_misc = rage_raw_srv(t0, 123u);

    uint  local_valid_cnt = 0u;
    float local_max_rain  = 0.0f;
    float local_sum_cloud = 0.0f;
    float local_sum_lit   = 0.0f;

    const bool has_sky8 = ((probe_flags & 1u) != 0u);
    const bool probe_mat_skip = (((packed_n_mat >> 24) & 3u) == 1u) || (((packed_n_mat >> 24) & 7u) == 2u);

    for (uint ray_idx = flat_tid; ray_idx < 128u; ray_idx += 64u)
    {
        const uint global_ray = (probe_id << 7) + ray_idx;
        const uint packed_dir = asuint(ray_dir_buf[global_ray].x);
        if (int(packed_dir) < 0)
            continue;

        local_valid_cnt += 1u;

        // Decode ray direction
        const float ru = mad(0.000244170427f, float(packed_dir & 8191u), -1.0f);
        const float rv = mad(0.000244170427f, float((packed_dir >> 13) & 8191u), -1.0f);
        const float3 ray_dir = concentric_oct_to_dir(ru, rv, opaque_zero);

        // Decode radiance & hit distance
        const uint  packed_rad = asuint(ray_rad_buf[global_ray].x);
        const float hit_dist   = ray_dist_buf[global_ray].x;
        float3 rad = unpack_r9g9b9e5(packed_rad);

        if (has_sky8 && (ray_idx > 119u))
        {
            float att = saturate(10.0f * (hit_dist - 0.100000001f));
            rad = float3(safe_mul(att, rad.r), safe_mul(att, rad.g), safe_mul(att, rad.b));
        }

        // Load ray hit metadata (3 dwords per ray)
        const uint meta_base = global_ray * 3u;
        const uint w0 = asuint(ray_meta_buf[meta_base + 0u].x);
        const uint w1 = asuint(ray_meta_buf[meta_base + 1u].x);
        const uint w2 = asuint(ray_meta_buf[meta_base + 2u].x);

        const bool has_hit   = (int(w2) < 0);
        const uint mat_off   = w1 & 1023u;
        const bool valid_mat = (mat_off != 1023u);
        const uint env_idx   = w0 >> 27;

        float sub_w  = 0.0f;
        float ceil_h = -1000.0f;

        if (has_hit && valid_mat)
        {
            const uint inst_idx = w1 >> 17;
            const uint base_mat = ((w2 & 0x20000000u) == 0u)
                ? rage_raw_srv(t1, 7u).Load<uint>((inst_idx << 6) + 52u)
                : rage_raw_srv(t1, 1u).Load<uint>((inst_idx << 6) + 52u);

            if (!probe_mat_skip)
            {
                ByteAddressBuffer mat_tbl = rage_raw_srv(t0, 19u);
                const uint mat_byte = ((base_mat + mat_off) & 16383u) * 116u;
                const uint mflags   = mat_tbl.Load<uint>(mat_byte);
                const bool is_type1 = ((mflags & 3u) == 1u);
                const bool is_type2 = ((mflags & 7u) == 2u);
                if (is_type1 || is_type2)
                {
                    const float3 hit_p = mad(hit_dist, ray_dir, probe_pos);
                    const float  inv_h = rsqrt(mad(hit_p.z, hit_p.z, mad(hit_p.x, hit_p.x, hit_p.y * hit_p.y))) * 0.5f;
                    const float2 vw72  = cb_view.Load<float2>(72u);
                    const float  sc84  = cb_gi_misc.Load<float>(84u);

                    // Signed R9G9B9E5 color at mat_byte + 88
                    const uint sc_raw = mat_tbl.Load<uint>(mat_byte + 88u);
                    const float sc_exp = exp2(float(int(sc_raw >> 27) - 24));
                    const float sx = ((sc_raw & 1u) != 0u) ? -1.0f : 1.0f;
                    const float sy = (((sc_raw >> 9) & 1u) != 0u) ? -1.0f : 1.0f;
                    const float sz = (((sc_raw >> 18) & 1u) != 0u) ? -1.0f : 1.0f;
                    const float3 sc_v = float3(
                        safe_mul(sx * float(sc_raw & 510u), sc_exp),
                        safe_mul(sy * float((sc_raw >> 9) & 510u), sc_exp),
                        safe_mul(sz * float((sc_raw >> 18) & 510u), sc_exp)
                    );
                    const float sc_len = sqrt(mad(sc_v.z, sc_v.z, mad(sc_v.y, sc_v.y, sc_v.x * sc_v.x)));
                    const float dist_thr = is_type2 ? 2.0f : 1.0f;
                    const float k_fade   = -2.0f * rcp(dist_thr);
                    const float w_dist   = saturate(k_fade * (hit_dist - dist_thr));
                    const float w_rad    = saturate(32.0f * safe_mul(safe_mul(vw72.x, safe_mul(sc84, sc_len)), inv_h) * vw72.y);
                    sub_w = w_dist * w_rad;
                }
            }

            if (env_idx != 31u)
                ceil_h = f16tof32(rage_raw_srv(t0, 21u).Load<uint>(env_idx << 2));
        }
        else if (ray_dir.z < 0.0f)
        {
            // Sky / miss downward ray: query cascaded irradiance grid for rain ceiling height
            const uint num_casc = cb_gi_grid.Load<uint>(1836u);
            uint casc = 0u;
            float4 c_prm = cb_gi_grid.Load<float4>(1200u);
            float  c_sz  = cb_gi_grid.Load<float>(1292u);
            float3 gpos  = float3(
                c_prm.x + c_prm.w * probe_pos.x,
                c_prm.y + c_prm.w * probe_pos.y,
                c_prm.z + c_sz    * probe_pos.z
            );

            while (true)
            {
                bool inside = (abs(gpos.x) <= 1.0f) && (abs(gpos.y) <= 1.0f) && (abs(gpos.z) <= 1.0f);
                if (inside || (casc + 1u >= num_casc))
                    break;
                casc += 1u;
                c_prm = cb_gi_grid.Load<float4>(1200u + (casc << 4));
                c_sz  = cb_gi_grid.Load<float>(1292u + (casc << 4));
                gpos  = float3(
                    c_prm.x + c_prm.w * probe_pos.x,
                    c_prm.y + c_prm.w * probe_pos.y,
                    c_prm.z + c_sz    * probe_pos.z
                );
            }

            float max_g = max(max(abs(gpos.x), abs(gpos.y)), abs(gpos.z));
            if (!((casc == num_casc - 1u) && (max_g >= 1.0f)))
            {
                const uint2 grid_dim  = cb_gi_grid.Load<uint2>(1032u); // xy, z
                const int2  grid_lim  = cb_gi_grid.Load<int2>(1420u);  // xy, z
                const float2 inv_atlas = cb_gi_grid.Load<float2>(1360u);
                const uint  oct_res   = cb_gi_grid.Load<uint>(1416u);

                const float3 fcell = float3(
                    (gpos.x * 0.5f + 0.5f) * float(grid_dim.x) - 0.5f,
                    (gpos.y * 0.5f + 0.5f) * float(grid_dim.x) - 0.5f,
                    (gpos.z * 0.5f + 0.5f) * float(grid_dim.y) - 0.5f
                );
                const int3 base_cell = int3(floor(fcell));

                const float4 w_prm = cb_gi_grid.Load<float4>(1040u + (casc << 4));
                const float  w_sz  = cb_gi_grid.Load<float>(1132u + (casc << 4));
                const float  inv_gx = rcp(float(grid_dim.x));
                const float  inv_gz = rcp(float(grid_dim.y));

                Buffer<float4>    cell_buf   = rage_tbuf_f4(t0, 50u);
                Texture2D<float4> gdepth_tex = rage_tex2d_f4(t0, 57u);
                Buffer<uint4>     height_buf = rage_tbuf_u4(t1, 2u);

                float best_w = 0.0f;
                [loop]
                for (uint corner = 0u; corner < 8u; ++corner)
                {
                    int cx = base_cell.x + int(corner >> 2);
                    int cy = base_cell.y + int((corner >> 1) & 1u);
                    int cz = base_cell.z + int(corner & 1u);

                    if (((cx | cy | cz) < 0) || (cx >= grid_lim.x) || (cy >= grid_lim.x) || (cz >= grid_lim.y))
                        continue;

                    uint cell_idx = (uint(casc) * grid_dim.x * grid_dim.x + uint(cx) * grid_dim.x + uint(cy)) * grid_dim.y + uint(cz);
                    uint cell_val = asuint(cell_buf[cell_idx].x);
                    if (cell_val == 0xFFFFFFFFu || (((cell_val >> 29) & 1u) != 0u))
                        continue;

                    uint cell_id   = cell_val & 131071u;
                    uint cell_flag = (((cell_val >> 29) & 4u) == 0u) ? ((cell_val >> 17) & 4095u) : 8189u;

                    float3 cell_wpos = float3(
                        w_prm.x + w_prm.w * (((float(cx) + 0.5f) * inv_gx) * 2.0f - 1.0f),
                        w_prm.y + w_prm.w * (((float(cy) + 0.5f) * inv_gx) * 2.0f - 1.0f),
                        w_prm.z + w_sz    * (((float(cz) + 0.5f) * inv_gz) * 2.0f - 1.0f)
                    );

                    float3 delta = cell_wpos - probe_pos;
                    float  d2    = (delta.y * delta.y + delta.x * delta.x) + delta.z * delta.z;
                    float  dist  = sqrt(d2);
                    float  inv_d = rcp(dist);
                    float  rsq_d = rsqrt(d2);

                    float3 dir_c = float3(safe_mul(delta.x, inv_d), safe_mul(delta.y, inv_d), safe_mul(delta.z, inv_d));
                    float2 oct01 = dir_to_concentric_oct01(-dir_c);

                    float2 tex_p = oct01 * float(oct_res);
                    uint   tile_x = cell_val & 127u;
                    uint   tile_y = (cell_val >> 7) & 1023u;
                    uint   stride = oct_res + 2u;
                    float2 uv = float2(
                        (float(stride * tile_x + 1u) + tex_p.x) * inv_atlas.x,
                        (float(stride * tile_y + 1u) + tex_p.y) * inv_atlas.y
                    );

                    float4 gd = max(0.0f, gdepth_tex.GatherRed(g_samp0, uv));
                    float  v00 = (dist <= gd.w) ? 1.0f : 0.0f;
                    float  v10 = (dist <= gd.z) ? 1.0f : 0.0f;
                    float  v01 = (dist <= gd.x) ? 1.0f : 0.0f;
                    float  v11 = (dist <= gd.y) ? 1.0f : 0.0f;

                    float fx = frac(tex_p.x - 0.5f);
                    float fy = frac(tex_p.y - 0.5f);
                    float vis = lerp(lerp(v00, v10, fx), lerp(v01, v11, fx), fy);

                    float3 dir_n = float3(safe_mul(delta.x, rsq_d), safe_mul(delta.y, rsq_d), safe_mul(delta.z, rsq_d));
                    float  ndotl = (safe_mul(N.y, dir_n.y) + safe_mul(N.x, dir_n.x)) + safe_mul(N.z, dir_n.z);

                    float w = max(0.0f, ndotl) * max(0.0f, vis);
                    if ((cell_flag != 0u) && (cell_flag != 8189u))
                        w = 0.0f;
                    if (w < 0.200000003f)
                        w = w * (24.9999981f * (w * w));

                    if (w > best_w)
                    {
                        best_w = w;
                        ceil_h = f16tof32(height_buf[cell_id].x);
                    }
                }
            }
        }

        // Pack & store ray radiance/hit_dist and direction into LDS
        const float3 rad_clamped = min(65504.0f, rad);
        const uint r16 = f32tof16(rad_clamped.r);
        const uint g16 = f32tof16(rad_clamped.g);
        const uint b16 = f32tof16(rad_clamped.b);
        const uint d16 = f32tof16(hit_dist);
        gs_ray_rad_dist[ray_idx] = uint2(r16 | (g16 << 16), b16 | (d16 << 16));
        gs_ray_dir[ray_idx]      = ray_dir;

        if ((ray_idx < 32u) && (sub_w > 0.0f))
        {
            uint dummy_sw;
            InterlockedAdd(gs_sub_weight, uint(255.0f * sub_w), dummy_sw);
        }

        // Volumetric rain / cloud probe shadowing (rays 0..31)
        if (ray_idx < 32u)
        {
            bool do_rain = false;
            float rain_h = ceil_h;
            if ((probe_flags & 2u) != 0u)
            {
                rain_h = probe_pos.z - cb_gi_misc.Load<float>(200u);
                do_rain = true;
            }
            else if ((ray_dir.z < 0.0f) && (ceil_h != -1000.0f))
            {
                do_rain = true;
            }

            if (do_rain)
            {
                const float3 rain_orig = cb_gi_misc.Load<float3>(192u);
                const float  dz_pos    = max(0.0f, (probe_pos.z - rain_h) - rain_orig.z);
                const float  t_rain    = max(9.99999975e-05f, safe_mul(dz_pos, rcp(abs(ray_dir.z))));
                if (t_rain < hit_dist)
                {
                    const float3 sun_dir   = cb_gi_grid.Load<float3>(236u);
                    const float  hg_g      = rage_raw_srv(t1, 18u).Load<float>(476u);
                    const float3 rain_bnds = rage_raw_srv(t0, 31u).Load<float3>(836u);
                    const float3 rpos      = mad(t_rain, ray_dir, probe_pos);

                    // Henyey-Greenstein phase with exact Quake-III fast rsqrt bit-hack matching Oracle
                    const float cos_th = mad(sun_dir.z, -ray_dir.z, mad(sun_dir.x, ray_dir.x, sun_dir.y * ray_dir.y));
                    const float g2     = hg_g * hg_g;
                    const float denom  = mad(hg_g, -(2.0f * cos_th), 1.0f + g2);
                    const float d3     = (denom * denom) * denom;
                    const float rsq_d3 = asfloat(0x5F3759DF - (asint(d3) >> 1));
                    const float hg     = (1.0f - g2) * rsq_d3;

                    const float inv_span = rcp(rain_bnds.z - rain_bnds.x);
                    const float ru_map   = safe_mul((rpos.x - rain_bnds.x) - rain_orig.x, inv_span);
                    const float rv_map   = safe_mul((rpos.y - rain_bnds.y) - rain_orig.y, inv_span);

                    float rain_dens = 0.0f;
                    if ((ru_map == saturate(ru_map)) && (rv_map == saturate(rv_map)))
                    {
                        float r_scale = cb_rain_misc.Load<float>(1888u);
                        rain_dens = saturate(r_scale * rage_tex2d_f4(t0, 93u).SampleLevel(g_samp1, float2(ru_map, rv_map), 0.0f).z);
                    }

                    // Cloud shadow map
                    ByteAddressBuffer cb_csm = rage_raw_srv(t1, 16u);
                    const float4 cm0 = cb_csm.Load<float4>(528u);
                    const float4 cm1 = cb_csm.Load<float4>(544u);
                    const float4 cm2 = cb_csm.Load<float4>(560u);
                    const float2 cl_prm = cb_gi_grid.Load<float2>(580u);

                    const float cl_u = mad(cm0.z, rpos.z, mad(cm0.y, rpos.y, cm0.x * rpos.x)) + cm0.w;
                    const float cl_v = mad(cm1.z, rpos.z, mad(cm1.y, rpos.y, cm1.x * rpos.x)) + cm1.w;
                    const float cl_z = mad(cm2.z, rpos.z, mad(cm2.y, rpos.y, cm2.x * rpos.x)) + cm2.w;

                    const float ndc_cu = mad(cl_u, 2.0f, -1.0f);
                    const float ndc_cv = mad(cl_v, 2.0f, -1.0f);

                    float3 cl_tex = float3(0.0f, 0.0f, 0.0f);
                    float  cl_edge = 1.0f;
                    if ((abs(ndc_cu) <= 1.0f) && (abs(ndc_cv) <= 1.0f))
                    {
                        cl_tex  = rage_tex2d_f4(t0, 89u).SampleLevel(g_samp1, float2(cl_u, cl_v), 1.0f).xyz;
                        cl_edge = saturate(10.0f * (max(abs(ndc_cu), abs(ndc_cv)) - 0.899999976f));
                    }
                    const float cl_od  = min(cl_tex.z, max(0.0f, mad(cl_tex.y, cl_z, -cl_tex.x)));
                    const float cl_tr  = saturate(exp2(-1.44269502f * cl_od) + cl_prm.y);
                    float shadow = mad(cl_prm.x - cl_tr, cl_edge, cl_tr);

                    // 4-cascade sun CSM
                    if (shadow > 0.0f)
                    {
                        float csm_vis = 0.0f;
                        if (cb_csm.Load<uint>(60u) != 0u)
                        {
                            const float3 sm0 = cb_csm.Load<float3>(0u);
                            const float3 sm1 = cb_csm.Load<float3>(16u);
                            const float3 sm2 = cb_csm.Load<float3>(32u);
                            const float  s_rad = 0.5f - cb_csm.Load<float>(72u);

                            const float3 ls = float3(
                                mad(sm2.x, rpos.z, mad(sm1.x, rpos.y, sm0.x * rpos.x)),
                                mad(sm2.y, rpos.z, mad(sm1.y, rpos.y, sm0.y * rpos.x)),
                                mad(sm2.z, rpos.z, mad(sm1.z, rpos.y, sm0.z * rpos.x))
                            );

                            const float3 sc0 = cb_csm.Load<float3>(144u);
                            const float3 sc1 = cb_csm.Load<float3>(160u);
                            const float3 sc2 = cb_csm.Load<float3>(176u);
                            const float3 sc3 = cb_csm.Load<float3>(192u);
                            const float3 of0 = cb_csm.Load<float3>(208u);
                            const float3 of1 = cb_csm.Load<float3>(224u);
                            const float3 of2 = cb_csm.Load<float3>(240u);
                            const float3 of3 = cb_csm.Load<float3>(256u);

                            const float3 p0 = mad(sc0, ls, of0);
                            const float3 p1 = mad(sc1, ls, of1);
                            const float3 p2 = mad(sc2, ls, of2);
                            const float3 p3 = mad(sc3, ls, of3);

                            uint mask = 8u;
                            if (max(abs(p0.x), abs(p0.y)) < s_rad)
                            {
                                if (rage_raw_srv(t0, 31u).Load<uint>(1324u) == 0x3F800000u)
                                    mask |= 1u;
                            }
                            if (max(abs(p1.x), abs(p1.y)) < s_rad) mask |= 2u;
                            if (max(abs(p2.x), abs(p2.y)) < s_rad) mask |= 4u;

                            const uint ci = firstbitlow(mask);
                            const float4 b_base  = cb_csm.Load<float4>(272u);
                            const float4 b_slope = cb_csm.Load<float4>(288u);
                            const float4 b_clamp = cb_csm.Load<float4>(304u);
                            const float  b_div   = cb_csm.Load<float>(336u);
                            const float  b_z     = rage_raw_srv(t1, 0u).Load<float4>(272u).z;

                            const float3 cp = (ci == 3u) ? p3 : ((ci == 2u) ? p2 : ((ci == 1u) ? p1 : p0));
                            const float  bb = (ci == 3u) ? b_base.w  : ((ci == 2u) ? b_base.z  : ((ci == 1u) ? b_base.y  : b_base.x));
                            const float  bs = (ci == 3u) ? b_slope.w : ((ci == 2u) ? b_slope.z : ((ci == 1u) ? b_slope.y : b_slope.x));
                            const float  bc = (ci == 3u) ? b_clamp.w : ((ci == 2u) ? b_clamp.z : ((ci == 1u) ? b_clamp.y : b_clamp.x));

                            const float bias_t = safe_mul(saturate(b_z + 1.0f), rcp(b_div));
                            const float bias   = min(mad(bias_t, bs, bb), bc);
                            const float cmp_z  = mad(-0.5f, bias, cp.z - bb);
                            const float csm_u  = cp.x + 0.5f;
                            const float csm_v  = ((float(ci) + 0.5f) + cp.y) * 0.25f;

                            csm_vis = rage_tex2d_f4(t0, 60u).SampleCmpLevelZero(g_samp2, float2(csm_u, csm_v), cmp_z);
                        }
                        shadow *= csm_vis;
                    }

                    local_sum_cloud += rain_dens;
                    local_sum_lit    = mad(hg * rain_dens, shadow, local_sum_lit);
                    local_max_rain   = max(local_max_rain, cb_rain_misc.Load<float>(2764u) - dz_pos);
                }
            }
        }
    }

    // Reduce per-thread rain & valid-ray counters into LDS
    uint dummy;
    if (local_valid_cnt != 0u)
        InterlockedAdd(gs_valid_cnt, local_valid_cnt, dummy);
    InterlockedAdd(gs_sum_lit,   uint(255.0f * local_sum_lit),   dummy);
    InterlockedAdd(gs_sum_cloud, uint(255.0f * local_sum_cloud), dummy);
    InterlockedMax(gs_max_rain_h, uint(255.0f * local_max_rain), dummy);

    GroupMemoryBarrierWithGroupSync();

    // 3. Reconstruct 8x8 probe octahedral texels & thread-0 8-ray Karis sky average
    const uint total_valid = gs_valid_cnt;
    float3 out_rad  = float3(0.0f, 0.0f, 0.0f);
    float  out_dist = 0.0f;
    float3 sky_avg  = float3(0.0f, 0.0f, 0.0f);

    if (total_valid != 0u)
    {
        const uint n_rays = has_sky8 ? (total_valid - 8u) : total_valid;
        float3 best_rad = float3(0.0f, 0.0f, 0.0f);
        float  best_dst = 0.0f;
        float3 wsum_rad = float3(0.0f, 0.0f, 0.0f);
        float  wsum_inv_dst = 0.0f;
        float  wsum_tot = 0.0f;

        if (n_rays != 0u)
        {
            const float tu = mad(0.25f, float(gtid.x) + 0.5f, -1.0f);
            const float tv = mad(0.25f, float(gtid.y) + 0.5f, -1.0f);
            const float hemi_u = (tv + tu) * 0.5f;
            const float hemi_v = (tu - tv) * 0.5f;
            const float3 local_dir = concentric_oct_to_dir(hemi_u, hemi_v, opaque_zero);

            const float3 texel_dir = float3(
                mad(N.x, local_dir.z, mad(onb_b1x, local_dir.y, onb_b0x * local_dir.x)),
                mad(N.y, local_dir.z, mad(onb_b1y, local_dir.y, onb_b0y * local_dir.x)),
                mad(N.z, local_dir.z, mad(N.y,     local_dir.y, nx_sgn  * local_dir.x))
            );

            float best_cos = 0.0f;
            for (uint i = 0u; i < n_rays; ++i)
            {
                const float3 rd = gs_ray_dir[i];
                const uint2  pk = gs_ray_rad_dist[i];
                const float3 rr = float3(f16tof32(pk.x), f16tof32(pk.x >> 16), f16tof32(pk.y));
                const float  dd = f16tof32(pk.y >> 16);

                const float cos_a = saturate(mad(texel_dir.z, rd.z, mad(texel_dir.x, rd.x, rd.y * texel_dir.y)));
                if (cos_a > best_cos)
                {
                    best_cos = cos_a;
                    best_rad = rr;
                    best_dst = dd;
                }
                const float w = saturate(64.0f * (cos_a - 0.984375f));
                wsum_rad = mad(rr, w, wsum_rad);
                // Harmonic-mean hit distance preserves near-occluder parallax when a texel mixes
                // close bright geometry (e.g. streetlamp shade at ~0.1 m) with sky misses (10000 m),
                // while leaving pure sky and uniform-distance surfaces unchanged.
                wsum_inv_dst = mad(rcp(max(dd, 0.05f)), w, wsum_inv_dst);
                wsum_tot += w;
            }
        }

        if (flat_tid == 0u && has_sky8)
        {
            const float inv_exp  = rage_raw_srv(t0, 23u).Load<float>(0u);
            const float auto_exp = rage_tex2d_f4(t0, 80u).Load(int3(0, 0, 0)).x;
            const float luma_k   = 0.00999999978f * auto_exp;

            float3 acc_rgb = float3(0.0f, 0.0f, 0.0f);
            float  acc_w   = 0.0f;

            [unroll]
            for (uint i = 0u; i < 8u; ++i)
            {
                uint2 pk = gs_ray_rad_dist[120u + i];
                float3 rgb = float3(f16tof32(pk.x), f16tof32(pk.x >> 16), f16tof32(pk.y));
                float3 er  = rgb * inv_exp;
                float luma = (0.715399981f * er.g + 0.212500006f * er.r) + 0.0720999986f * er.b;
                float wi   = rcp(1.0f + luma * luma_k);
                acc_rgb += float3(safe_mul(rgb.r, wi), safe_mul(rgb.g, wi), safe_mul(rgb.b, wi));
                acc_w   += wi;
            }

            if (acc_w > 0.0f)
            {
                float inv_aw = rcp(acc_w);
                sky_avg = float3(safe_mul(acc_rgb.r, inv_aw), safe_mul(acc_rgb.g, inv_aw), safe_mul(acc_rgb.b, inv_aw));
            }
            else
            {
                sky_avg = acc_rgb;
            }
        }

        if (wsum_tot > 0.0f)
        {
            const float inv_wt = rcp(wsum_tot);
            out_rad  = wsum_rad * inv_wt;
            out_dist = (wsum_inv_dst > 0.0f) ? min(10000.0f, wsum_tot * rcp(wsum_inv_dst)) : best_dst;
        }
        else
        {
            out_rad  = best_rad;
            out_dist = best_dst;
        }
    }

    // 4. Write probe atlas outputs
    const uint2 atlas_px = uint2(
        ((probe_id << 3) & 2040u) + gtid.x,
        ((probe_id >> 5) & 134217720u) + gtid.y
    );

    if (rage_raw_srv(t1, 18u).Load<uint>(44u) != 0u)
    {
        float p = asfloat(pack_r9g9b9e5(out_rad));
        rage_rwtex2d_f4(t1, 15u)[atlas_px] = float4(p, p, p, p);
    }
    else
    {
        rage_rwtex2d_f4(t1, 14u)[atlas_px] = float4(out_rad, 0.0f);
    }
    rage_rwtex2d_f4(t1, 13u)[atlas_px] = float4(out_dist, 0.0f, 0.0f, 0.0f);

    // 5. Thread 0 writes per-probe summaries
    if (flat_tid == 0u)
    {
        const uint sub_out = uint(float(gs_sub_weight) * 0.03125f);
        rage_rwbuf_f4(t1, 11u)[probe_id] = float4(asfloat(sub_out), 0.0f, 0.0f, 0.0f);

        const float sky_p = asfloat(pack_r9g9b9e5(sky_avg));
        rage_rwbuf_f4(t1, 12u)[probe_id] = float4(sky_p, sky_p, sky_p, sky_p);

        const float rain_max_h_cfg = cb_rain_misc.Load<float>(2764u);
        const float max_h_f = float(gs_max_rain_h) * 0.00392156886f;
        const uint  b0_5    = uint(63.0f * saturate(1.0f - safe_mul(max_h_f, rcp(rain_max_h_cfg))));
        const uint  b6_10   = uint(31.0f * saturate(float(gs_sum_lit)   * 0.000122549027f));
        const uint  b11_15  = uint(31.0f * saturate(float(gs_sum_cloud) * 0.000122549027f));
        const float rstat_p = asfloat((b11_15 << 11) | (b6_10 << 6) | b0_5);
        rage_rwbuf_f4(t1, 10u)[probe_id] = float4(rstat_p, rstat_p, rstat_p, rstat_p);
    }
}
