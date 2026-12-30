// Clean-room HLSL implementation of tiled_lighting:CS_GenerateMaterialMasks_5305082e_Wrapped
// Key: e006fc6e5e9cd5ed601132d81d76bfc2
//
// Route A Native PC ABI (zero bridge):
//   - b0 (space0): 12 x uint root constants
//       ud[0]  = table0 byte base (g_rage_table_base_bytes.x)
//       ud[1]  = table1 byte base (g_rage_table_base_bytes.y)
//       ud[10] = material override flag (g_rage_inline_1.z == CB0[2].z)
//   - s0 (space0): 1 inherited static sampler (linear wrap)
//   - Wave64: [WaveSize(64)] [numthreads(64, 1, 1)], 1 pixel/lane, 8x8 Morton Z-order tile
//   - Wave32: [WaveSize(32)] [numthreads(32, 1, 1)], 2 pixels/lane (u & u|32 -> py & py+4),
//     matching Oracle W32's 57,600 wave count while keeping VGPR <= 64 (vs Oracle W32 192 VGPRs)
//   - 0 B LDS, 0 barriers, 0 atomics, 0 .rodata (branchless 17-mask map_material_flags)
//   - T1 Depth UAV (`table1+2`, `LOCAL+64`) stripped offline to align with master d1a1ed3
//     (`PS_T1MaterialDepth` writes `D24_UNORM_S8_UINT` directly; zero `u_mat_depth` stores).

#include "rage_abi.hlsli"
#include "rage_wave.hlsli"

SamplerState g_samp_linear_wrap : register(s0, space0);

// ----------------------------------------------------------------------------
// Zero-preserving math & encoding helpers
// ----------------------------------------------------------------------------
static inline float mul_safe(float a, float b)
{
    return (a == 0.0f) ? 0.0f : (a * b);
}

static inline float mul_safe_both(float a, float b)
{
    return (a == 0.0f || b == 0.0f) ? 0.0f : (a * b);
}

static inline float3 mul_safe3(float3 v, float s)
{
    return float3(mul_safe(v.x, s), mul_safe(v.y, s), mul_safe(v.z, s));
}

static inline float3 normalize_safe(float3 v)
{
    float inv_len = rsqrt(dot(v, v));
    return mul_safe3(v, inv_len);
}

static inline float sanitize_pos_inf(float v)
{
    uint bits = asuint(v);
    uint mag = bits & 0x7FFFFFFFu;
    return (mag == 0x7F800000u) ? asfloat(mag) : v;
}

// Branchless zero-memory bitmask LUT (exact for mat_id 0..31; zero .rodata)
static inline uint map_material_flags(uint mat_id)
{
    uint b = 1u << (mat_id & 31u);
    uint f = 0u;
    if ((b & 0x0003e002u) != 0u) f |= 1u;
    if ((b & 0x00710008u) != 0u) f |= 2u;
    if ((b & 0x000c2004u) != 0u) f |= 4u;
    if ((b & 0x001c0080u) != 0u) f |= 8u;
    if ((b & 0x08000020u) != 0u) f |= 16u;
    if ((b & 0x20680000u) != 0u) f |= 32u;
    if ((b & 0x01800010u) != 0u) f |= 64u;
    if ((b & 0x00000040u) != 0u) f |= 128u;
    if ((b & 0x02c00200u) != 0u) f |= 512u;
    if ((b & 0x00600000u) != 0u) f |= 1024u;
    if ((b & 0x0c020100u) != 0u) f |= 4096u;
    if ((b & 0x20000000u) != 0u) f |= 8192u;
    if ((b & 0x00000400u) != 0u) f |= 16384u;
    if ((b & 0x0300d800u) != 0u) f |= 32768u;
    if ((b & 0x00009000u) != 0u) f |= 65536u;
    if ((b & 0x0c000000u) != 0u) f |= 131072u;
    if ((b & 0x10000000u) != 0u) f |= 262144u;
    return f;
}

static inline float3 decode_oct_12x2(float3 enc)
{
    uint b0 = (uint)(enc.x * 255.0f);
    uint b1 = (uint)(enc.y * 255.0f);
    uint b2 = (uint)(enc.z * 255.0f);
    uint packed = (b2 << 16) | (b1 << 8) | b0;
    float2 f = float2((float)(packed & 4095u), (float)((packed >> 12) & 4095u)) * 0.000488400517f - 1.0f;
    float z = 1.0f - abs(f.x) - abs(f.y);
    float t = saturate(-z);
    f.x += (f.x >= 0.0f) ? -t : t;
    f.y += (f.y >= 0.0f) ? -t : t;
    return normalize_safe(float3(f.x, f.y, z));
}

static inline float3 decode_oct_unorm2(float2 enc)
{
    float2 f = enc * 2.0f - 1.0f;
    float z = 1.0f - abs(f.x) - abs(f.y);
    float t = saturate(-z);
    f.x += (f.x >= 0.0f) ? -t : t;
    f.y += (f.y >= 0.0f) ? -t : t;
    return normalize_safe(float3(f.x, f.y, z));
}

static inline float3 decode_hemi_oct_local(float2 enc)
{
    float2 a = enc * 2.0f - 1.0f;
    float ox = (a.x + a.y) * 0.5f;
    float oy = (a.x - a.y) * 0.5f;
    float oz = 1.0f - abs(ox) - abs(oy);
    return normalize_safe(float3(ox, oy, oz));
}

static inline float3 encode_oct_12x2(float3 n)
{
    float inv_l1 = rcp(abs(n.x) + abs(n.y) + abs(n.z));
    float ox = mul_safe(n.x, inv_l1);
    float oy = mul_safe(n.y, inv_l1);
    float neg_oz = saturate(mul_safe(n.z, -inv_l1));
    float fx = n.x * inv_l1 + ((ox >= 0.0f) ? neg_oz : -neg_oz);
    float fy = n.y * inv_l1 + ((oy >= 0.0f) ? neg_oz : -neg_oz);
    uint qx = (uint)(fx * 2047.5f + 2047.5f);
    uint qy = (uint)(fy * 2047.5f + 2047.5f);
    uint packed = (qy << 12) | qx;
    return float3(
        (float)(packed & 255u) * 0.00392156886f,
        (float)((packed >> 8) & 255u) * 0.00392156886f,
        (float)((packed >> 16) & 255u) * 0.00392156886f);
}

// Revised Duff orthonormal basis matching legacy zero-preserving signs
static inline void duff_basis(float3 n, out float3 b1, out float3 b2)
{
    float s = (n.z >= 0.0f) ? 1.0f : -1.0f;
    float inv_snz = rcp(s + n.z);
    float s_nx = mul_safe(s, n.x);
    float m0 = mul_safe(s_nx, n.x) * inv_snz - 1.0f;
    float m1 = mul_safe_both(mul_safe_both(inv_snz, n.y), n.x);
    float m2 = mul_safe_both(inv_snz, n.y) * n.y - s;
    b1 = float3(m0, s * m1, s_nx);
    b2 = float3(m1, m2, n.y);
}

static inline float srgb5_to_lin(uint c5)
{
    float cf = (float)c5;
    float cn = cf * 0.0322580636f;
    if (cn > 0.0404499993f)
        return exp(2.4000001f * log(cf * 0.0305763651f + 0.0521327034f));
    return cf * 0.00249675405f;
}

static inline float3 darken_by_ior(float3 c, float f0, float weight)
{
    float sf = sqrt(f0);
    float inv_m = rcp(1.0f - sf);
    float r_num = (1.0f + sf) * inv_m;
    float a = 1.0f - r_num;
    float b = 1.0f + r_num;
    float3 sc = sqrt(c);
    float3 d0 = saturate(float3(
        mul_safe_both(b * sc.x + a, rcp(a * sc.x + b)),
        mul_safe_both(b * sc.y + a, rcp(a * sc.y + b)),
        mul_safe_both(b * sc.z + a, rcp(a * sc.z + b))));
    return lerp(c, d0 * d0, weight);
}

static inline float3 darken_wet_water(float3 c)
{
    float3 sc = sqrt(c);
    float3 d = saturate(float3(
        mul_safe_both(2.32999992f * sc.x - 0.330000043f, rcp(-0.330000043f * sc.x + 2.32999992f)),
        mul_safe_both(2.32999992f * sc.y - 0.330000043f, rcp(-0.330000043f * sc.y + 2.32999992f)),
        mul_safe_both(2.32999992f * sc.z - 0.330000043f, rcp(-0.330000043f * sc.z + 2.32999992f))));
    return d * d;
}

static inline bool eval_ssr_stochastic(
    float2 pc, uint frame_sub, float3 view_dir, float3 n_spec,
    float rough_clamped, float rough_scaled, float4 cb_refl,
    bool sten_bit3, RageCBV b_t0_172)
{
    float4 p256 = asfloat(b_t0_172.Load4(256u));
    float ign_f = (float)(((frame_sub & 7u) + 4u) & 255u);
    float2 ign_p = pc + 5.58823776f * ign_f;
    float ign = frac(52.9829178f * frac(0.0671105608f * ign_p.x + 0.00583714992f * ign_p.y));

    float ndotv = dot(view_dir, n_spec);
    float t_b3 = sten_bit3 ? 1.0f : 0.0f;
    float a = lerp(cb_refl.z, cb_refl.x, t_b3);
    float b = lerp(cb_refl.w, cb_refl.y, t_b3);
    float p_angle = saturate((ndotv + rough_clamped) * a + b) * rough_scaled;

    float2 pr = sten_bit3 ? p256.xy : p256.zw;
    float p_rough = saturate(pr.x * rough_clamped + pr.y);
    return (max(p_rough, p_angle) > ign);
}

static inline bool eval_mirror_or_stochastic(
    uint sten_type, float2 pc, float raw_d, uint frame_sub,
    float3 view_dir, float3 n_spec, float rough_clamped, float rough_scaled,
    float4 cb_refl, bool sten_bit3,
    ByteAddressBuffer b_t1_0, ByteAddressBuffer b_t0_24, RageCBV b_t0_172)
{
    if (sten_type == 6u)
    {
        float3 v16 = asfloat(b_t1_0.Load3(16u));
        float4 v28 = asfloat(b_t1_0.Load4(28u));
        float4 v44 = asfloat(b_t1_0.Load4(44u));
        float2 inv_vp = asfloat(b_t1_0.Load2(76u));
        float2 ndc = float2(pc.x * 2.0f * inv_vp.x - 1.0f, 1.0f - pc.y * 2.0f * inv_vp.y);

        float3 ray_m = float3(
            v16.x * ndc.x + v16.y * ndc.y + v16.z,
            v28.x * ndc.x + v28.y * ndc.y + v28.z,
            v28.w * ndc.x + v44.x * ndc.y + v44.y);

        float z_near = v44.z;
        float z_far  = v44.w;
        float lin_z  = mul_safe(z_far * z_near, rcp((z_far - z_near) * raw_d + z_near));
        float3 wp_m  = mul_safe3(ray_m, lin_z);

        float3 pl_n = asfloat(b_t0_24.Load3(524u));
        float  pl_d = b_t0_24.Load<float>(540u);
        bool on_plane = (abs(dot(wp_m, pl_n) + pl_d) <= 0.100000001f);

        bool in_box = false;
        if (on_plane)
        {
            float4 f0 = asfloat(b_t0_24.Load4(756u));
            if (dot(wp_m, f0.xyz) + f0.w > 0.0f)
            {
                float4 f1 = asfloat(b_t0_24.Load4(772u));
                if (dot(wp_m, f1.xyz) + f1.w > 0.0f)
                {
                    float4 f2 = asfloat(b_t0_24.Load4(788u));
                    if (dot(wp_m, f2.xyz) + f2.w > 0.0f)
                    {
                        float4 f3 = asfloat(b_t0_24.Load4(804u));
                        in_box = (dot(wp_m, f3.xyz) + f3.w > 0.0f);
                    }
                }
            }
        }

        if (in_box && (b_t0_24.Load<float>(352u) == 1.0f))
            return true;
    }

    return eval_ssr_stochastic(pc, frame_sub, view_dir, n_spec, rough_clamped, rough_scaled, cb_refl, sten_bit3, b_t0_172);
}

// ----------------------------------------------------------------------------
// Per-pixel geometry pipeline (Stages 1..6) — shared by Wave64 and Wave32-2px
// ----------------------------------------------------------------------------
static inline void process_material_pixel(
    uint t0,
    uint t1,
    uint override_mat_flag,
    uint px,
    uint py,
    float raw_d,
    bool is_sky_or_masked,
    float2 vp,
    RageCBV b_t0_177,
    ByteAddressBuffer b_t1_0)
{
    ByteAddressBuffer b_t0_22  = rage_raw_srv(t0, 22u);
    ByteAddressBuffer b_t0_24  = rage_raw_srv(t0, 24u);
    RageCBV b_t0_172 = rage_cbv(t0, 172u);

    Texture2D<float4> tex_mat  = ResourceDescriptorHeap[rage_table_view_slot(t0, 73u,  RAGE_NULL_SRV_TEX2D)];
    Texture2D<float4> tex_coat = ResourceDescriptorHeap[rage_table_view_slot(t0, 109u, RAGE_NULL_SRV_TEX2D)];
    Texture2D<uint>   tex_wm   = ResourceDescriptorHeap[rage_table_view_slot(t0, 61u,  RAGE_NULL_SRV_TEX2D)];
    Texture2D<float4> tex_nrm  = ResourceDescriptorHeap[rage_table_view_slot(t0, 146u, RAGE_NULL_SRV_TEX2D)];
    Texture2D<float4> tex_sub  = ResourceDescriptorHeap[rage_table_view_slot(t0, 94u,  RAGE_NULL_SRV_TEX2D)];
    Texture2D<uint2>  tex_sten = ResourceDescriptorHeap[rage_table_view_slot(t0, 54u,  RAGE_NULL_SRV_TEX2D)];
    Texture2D<float4> tex_ext  = ResourceDescriptorHeap[rage_table_view_slot(t0, 125u, RAGE_NULL_SRV_TEX2D)];
    Texture2D<float4> tex_hair = ResourceDescriptorHeap[rage_table_view_slot(t0, 158u, RAGE_NULL_SRV_TEX2D)];

    // Packed metadata (frees 6 VGPRs across Stages 1..6):
    //   [4:0] mat_id, [15:8] sten_y, [16] is_underwater, [20] need_duff_tan, [21] need_duff_coat,
    //   [22] coat_flip, [23] fuzz_desat, [24] ior_is_08, [25] has_fuzz_nz, [26] sat_c1
    uint   meta          = 0u;
    uint   mat_flags_eff = 0u;
    uint   spec_mode     = 0u;
    int    lobe_sel      = -1;
    float  wet_param     = 0.0f;
    float  aniso_eff     = 0.0f;
    float  rough_main    = 0.0f;
    float  r_spec        = 0.0f;
    float3 surf_nrm_spec = float3(0.0f, 0.0f, 1.0f);
    float3 n_diff_out    = float3(0.0f, 0.0f, 1.0f);
    float3 n_spec        = float3(0.0f, 0.0f, 1.0f);
    float3 tangent_v     = float3(0.0f, 0.0f, 1.0f);

    if (!is_sky_or_masked)
    {
        // --------------------------------------------------------------------
        // Stage 1 & 2: Compact GBuffer Unpack (keep minimum live VGPRs across Stage 3)
        // Cold-branch tex_mat.rgb / tex_ext.xzw / tex_sub.yz use local handles so Stage-1 loads
        // stay narrow (dmask:0x8 / 0x2 -> frees 6 VGPRs!).
        // --------------------------------------------------------------------
        int3 pcoord = int3((int)px, (int)py, 0);

        float  gb_mat_w = tex_mat.Load(pcoord).w;
        float4 gb_coat  = tex_coat.Load(pcoord);
        float4 gb_nrm   = tex_nrm.Load(pcoord);
        float4 gb_sub   = tex_sub.Load(pcoord);
        uint   sten_y   = tex_sten.Load(pcoord).y;
        float  gb_ext_y = tex_ext.Load(pcoord).y;
        float4 gb_hair  = tex_hair.Load(pcoord);

        uint2 wm_dims = b_t0_24.Load2(900u);
        uint  wm_x = min(px, wm_dims.x - 1u);
        uint  wm_y = min(py >> 4, wm_dims.y - 1u);
        bool  is_uw = ((tex_wm.Load(int3((int)wm_x, (int)wm_y, 0)) & (1u << (py & 15u))) != 0u);

        uint mat_id    = ((uint)(gb_mat_w * 255.0f)) & 31u;
        uint mat_flags = map_material_flags(mat_id);
        meta = mat_id | ((sten_y & 255u) << 8) | (is_uw ? (1u << 16) : 0u);

        surf_nrm_spec        = decode_oct_12x2(gb_nrm.yzw);
        float3 surf_nrm_diff = surf_nrm_spec;
        // Disjoint 3-way alias: coat_top_nrm (bit0), hair_nrm (bit7), fuzz_col (bit3)
        float3 coat_top_nrm  = surf_nrm_spec;
        float3 wet_coat_nrm  = decode_oct_12x2(gb_coat.xyz);

        wet_param           = 1.0f - gb_coat.w;
        float rough_out     = 1.0f - gb_nrm.x;
        float inv_rough_out = 1.0f - gb_ext_y;
        float sub_w         = gb_sub.w;

        float3 sub_sq   = gb_sub.xyz * gb_sub.xyz;
        float3 base_col = sub_sq * (2.0f - sub_sq);

        // --------------------------------------------------------------------
        // Stage 3: Per-Material Parameter Unpack (Standard / Foliage / Skin / Hair)
        // Disjoint 3-way alias: rough_2 = clearcoat rough (bit0) / fuzz_rough (bit3) / skin_rough (bit13)
        // --------------------------------------------------------------------
        float  rough_2    = 0.0f;
        float  aniso_raw  = 0.0f;
        float  coat_w_raw = 0.0f;
        float2 duff_tan_uv = float2(0.0f, 0.0f);

        if ((mat_flags & 128u) == 0u)
        {
            if ((mat_flags & 9216u) == 0u)
            {
                if ((mat_flags & 5u) == 5u)
                {
                    // Branch A: Clearcoat + Anisotropic
                    uint q_b = (uint)(gb_hair.x * 3.98437476f + 0.00392156886f);
                    bool swp = (q_b & 1u) != 0u;
                    if (((q_b >> 1) & 1u) != 0u) meta |= (1u << 22);
                    float pt = saturate((gb_hair.x - (float)q_b * 0.250980407f) * 4.04761887f);
                    float u0 = 0.707106769f * pt;
                    float v0 = sqrt(1.0f - u0 * u0);
                    meta |= (3u << 20);
                    duff_tan_uv  = float2(swp ? v0 : u0, swp ? u0 : v0);
                    coat_top_nrm = decode_hemi_oct_local(gb_hair.zw);

                    uint wb = (uint)(sub_w * 1.99218738f + 0.00392156886f);
                    coat_w_raw = saturate((sub_w - (float)wb * 0.501960814f) * 2.00787401f);
                    if (wb != 0u) meta |= (1u << 24);
                    aniso_raw = asfloat(1061997773u); // 0.8f
                    rough_2 = gb_hair.y;
                }
                else if ((mat_flags & 32769u) == 32769u)
                {
                    // Branch B: Aniso or 4+4 Clearcoat
                    uint hy_b = (uint)(gb_hair.y * 255.0f);
                    if ((mat_flags & 65536u) == 0u)
                    {
                        bool swp = (hy_b & 1u) != 0u;
                        bool nv  = ((hy_b >> 1) & 1u) != 0u;
                        bool nu  = ((hy_b >> 2) & 1u) != 0u;
                        float u0 = 0.707106769f * gb_hair.z;
                        float v0 = sqrt(1.0f - u0 * u0);
                        float vv = swp ? u0 : v0;
                        float uu = swp ? v0 : u0;
                        if (nv) vv = -vv;
                        if (nu) uu = -uu;
                        meta |= (1u << 20);
                        duff_tan_uv = float2(uu, vv);

                        uint wb = (uint)(sub_w * 1.99218738f + 0.00392156886f);
                        coat_w_raw = saturate((sub_w - (float)wb * 0.501960814f) * 2.00787401f);
                        if (wb != 0u) meta |= (1u << 24);
                        rough_2 = gb_hair.w;
                    }
                    else
                    {
                        uint sw_b = (uint)(sub_w * 255.0f);
                        coat_w_raw = (float)(sw_b & 15u) * 0.0666666701f;
                        rough_2 = (float)((sw_b >> 4) & 15u) * 0.0666666701f;
                        meta |= (2u << 20);
                        coat_top_nrm = decode_hemi_oct_local(gb_hair.zw);
                        tangent_v = float3(0.0f, 0.0f, 0.0f);
                        if (hy_b != 0u) meta |= (1u << 24);
                    }
                }
                else if ((mat_flags & 3u) == 3u)
                {
                    // Branch C: Dual-layer 4+4 Clearcoat
                    meta |= (2u << 20);
                    coat_top_nrm = decode_hemi_oct_local(gb_hair.zw);
                    uint sw_b = (uint)(sub_w * 255.0f);
                    coat_w_raw = (float)(sw_b & 15u) * 0.0666666701f;
                    rough_2 = (float)((sw_b >> 4) & 15u) * 0.0666666701f;
                    uint wb = (uint)(gb_hair.y * 1.99218738f + 0.00392156886f);
                    if (wb != 0u) meta |= (1u << 24);
                }
                else if ((mat_flags & 4097u) == 4097u)
                {
                    // Branch D: Clearcoat + Transmission
                    meta |= (2u << 20);
                    coat_top_nrm = decode_hemi_oct_local(gb_hair.zw);
                    uint wb = (uint)(sub_w * 1.99218738f + 0.00392156886f);
                    coat_w_raw = saturate((sub_w - (float)wb * 0.501960814f) * 2.00787401f);
                    if (wb != 0u) meta |= (1u << 24);
                    rough_2 = gb_hair.y;
                }
                else if ((mat_flags & 12u) == 12u)
                {
                    // Branch E: Cloth / Fabric + Aniso + RGB555 Fuzz (fuzz_col in coat_top_nrm, fuzz_rough in rough_2)
                    uint wb = (uint)(gb_hair.y * 1.99218738f + 0.00392156886f);
                    bool swp = (wb & 1u) != 0u;
                    float au = saturate((gb_hair.y - (float)wb * 0.501960814f) * 2.00787401f);
                    aniso_raw = au * 2.0f - 1.0f;
                    float u0 = 0.707106769f * gb_hair.x;
                    float v0 = sqrt(1.0f - u0 * u0);
                    meta |= (1u << 20);
                    duff_tan_uv = float2(swp ? v0 : u0, swp ? u0 : v0);

                    uint f555 = ((uint)(gb_hair.w * 255.0f) << 8) + (uint)(gb_hair.z * 255.0f);
                    coat_top_nrm = float3(
                        srgb5_to_lin(f555 & 31u),
                        srgb5_to_lin((f555 >> 5) & 31u),
                        srgb5_to_lin((f555 >> 10) & 31u));
                    if (f555 > 32767u) meta |= (1u << 23);

                    if ((mat_flags & 32u) == 0u)
                    {
                        rough_2 = b_t0_22.Load<float>(316u);
                    }
                    else
                    {
                        Texture2D<float4> tex_sub_e = ResourceDescriptorHeap[rage_table_view_slot(t0, 94u, RAGE_NULL_SRV_TEX2D)];
                        rough_2 = tex_sub_e.Load(pcoord).y;
                        base_col = float3(base_col.x, base_col.x, base_col.x);
                    }
                    if (sub_w > 0.0f) mat_flags |= 16u;
                }
                else if ((mat_flags & 10u) == 10u)
                {
                    // Branch F: Sheen / Velvet (fuzz_col in coat_top_nrm; local handle keeps Stage-1 tex_mat narrow)
                    Texture2D<float4> tex_mat_f = ResourceDescriptorHeap[rage_table_view_slot(t0, 73u, RAGE_NULL_SRV_TEX2D)];
                    float3 sq_m = sqrt(tex_mat_f.Load(pcoord).rgb);
                    coat_top_nrm = float3(
                        mul_safe(gb_hair.w, sq_m.x),
                        mul_safe(gb_hair.w, sq_m.y),
                        mul_safe(gb_hair.w, sq_m.z));
                    if (sub_w > 0.0f) mat_flags |= 16u;
                }
                else if ((mat_flags & 32832u) == 32832u)
                {
                    // Branch G: Aniso-only octant tangent
                    uint qb = (uint)(sub_w * 7.96874952f + 0.00392156886f);
                    bool swp = (qb & 1u) != 0u;
                    bool nv  = ((qb >> 1) & 1u) != 0u;
                    bool nu  = ((qb >> 2) & 1u) != 0u;
                    float pt = saturate((sub_w - (float)qb * 0.125490203f) * 8.22580624f);
                    float u0 = 0.707106769f * pt;
                    float v0 = sqrt(1.0f - u0 * u0);
                    float vv = swp ? u0 : v0;
                    float uu = swp ? v0 : u0;
                    if (nv) vv = -vv;
                    if (nu) uu = -uu;
                    meta |= (1u << 20);
                    duff_tan_uv = float2(uu, vv);
                }
                else
                {
                    // Branch H: General / Clearcoat / Aniso / Fuzz
                    if ((mat_flags & 4096u) == 0u && (mat_flags & 16912u) == 0u)
                    {
                        if ((mat_flags & 1u) == 0u)
                        {
                            if (mat_flags != 0u && sub_w > 0.0f)
                                mat_flags |= 16u;
                        }
                        else
                        {
                            coat_top_nrm = decode_oct_12x2(gb_hair.yzw);
                            uint wb = (uint)(sub_w * 1.99218738f + 0.00392156886f);
                            coat_w_raw = saturate((sub_w - (float)wb * 0.501960814f) * 2.00787401f);
                            if (wb != 0u) meta |= (1u << 24);
                            rough_2 = gb_hair.x;
                        }
                    }

                    if (((mat_flags >> 2) & 1u) != 0u)
                    {
                        uint wb = (uint)(gb_hair.y * 1.99218738f + 0.00392156886f);
                        bool swp = (wb & 1u) != 0u;
                        float au = saturate((gb_hair.y - (float)wb * 0.501960814f) * 2.00787401f);
                        aniso_raw = au * 2.0f - 1.0f;
                        float u0 = 0.707106769f * gb_hair.x;
                        float v0 = sqrt(1.0f - u0 * u0);
                        meta |= (1u << 20);
                        duff_tan_uv = float2(swp ? v0 : u0, swp ? u0 : v0);
                    }

                    if ((mat_flags & 33280u) == 32768u)
                    {
                        if ((mat_flags & 65536u) == 0u)
                        {
                            uint hy_b = (uint)(gb_hair.y * 255.0f);
                            bool swp = (hy_b & 1u) != 0u;
                            bool nv  = ((hy_b >> 1) & 1u) != 0u;
                            bool nu  = ((hy_b >> 2) & 1u) != 0u;
                            float u0 = 0.707106769f * gb_hair.z;
                            float v0 = sqrt(1.0f - u0 * u0);
                            float vv = swp ? u0 : v0;
                            float uu = swp ? v0 : u0;
                            if (nv) vv = -vv;
                            if (nu) uu = -uu;
                            meta |= (1u << 20);
                            duff_tan_uv = float2(uu, vv);
                        }
                        else
                        {
                            meta &= ~(1u << 20);
                            tangent_v = float3(0.0f, 0.0f, 0.0f);
                        }
                    }

                    if (((mat_flags >> 3) & 1u) != 0u)
                    {
                        coat_top_nrm = gb_hair.xyz;
                        rough_2      = gb_hair.w;
                    }
                }
            }
            else
            {
                // Foliage / Skin / Coat path (local handles keep Stage-1 loads narrow!)
                Texture2D<float4> tex_ext_fs = ResourceDescriptorHeap[rage_table_view_slot(t0, 125u, RAGE_NULL_SRV_TEX2D)];
                float4 gb_ext = tex_ext_fs.Load(pcoord);

                uint flat_px = (uint)((float)py * vp.x + (float)px);
                Buffer<uint> buf_mask = ResourceDescriptorHeap[rage_table_view_slot(t0, 13u, RAGE_NULL_SRV_TYPED_UINT)];
                uint bit_val = buf_mask[flat_px >> 5] & (1u << (flat_px & 31u));

                uint   use_blend   = 0u;
                float  blend_alpha = 0.0f;
                float  fol_w       = 0.0f;
                float3 blended_nrm = wet_coat_nrm;

                if ((mat_flags & 8192u) == 0u)
                {
                    if (((mat_flags >> 10) & 1u) != 0u)
                    {
                        Texture2D<float4> tex_sub_fs = ResourceDescriptorHeap[rage_table_view_slot(t0, 94u, RAGE_NULL_SRV_TEX2D)];
                        float2 sub_yz = tex_sub_fs.Load(pcoord).yz;
                        inv_rough_out = 1.0f - sub_w;
                        use_blend = ((uint)(gb_ext.x * 255.0f) >> 6) & 1u;
                        uint hx = (uint)(gb_hair.x * 255.0f);
                        uint hy = (uint)(gb_hair.y * 255.0f);
                        uint frame_id = ((hy << 8) & 1792u) | hx;
                        fol_w = ((hy & 8u) == 0u) ? gb_hair.z : 0.0f;

                        float3 base_n = surf_nrm_spec;
                        float3 f_t = float3(1.0f, 0.0f, 0.0f);
                        float3 f_b = float3(0.0f, 1.0f, 0.0f);
                        float3 f_n = float3(0.0f, 0.0f, 1.0f);

                        if (frame_id != 2047u)
                        {
                            ByteAddressBuffer b_fol = rage_raw_srv(t0, 31u);
                            float3 raw_t = asfloat(b_fol.Load3(frame_id * 32u));
                            f_n = asfloat(b_fol.Load3(frame_id * 32u + 12u));
                            f_t = normalize_safe(raw_t - f_n * dot(raw_t, f_n));
                            f_b = normalize_safe(cross(f_n, raw_t));

                            if (gb_hair.z < 1.0f)
                            {
                                RageCBV b_det = rage_cbv(t0, 174u);
                                float2 det_p = asfloat(b_det.Load2(56u));
                                Texture2D<float4> tex_det = ResourceDescriptorHeap[rage_table_view_slot(t0, 46u, RAGE_NULL_SRV_TEX2D)];
                                float2 dn = tex_det.SampleLevel(g_samp_linear_wrap, sub_yz * det_p.y, 0.0f).xy * 2.0f - 1.0f;
                                float2 ds = dn * det_p.x;
                                float3 pert = mul_safe3(f_b, ds.y) + f_t * ds.x;
                                base_n = normalize_safe(base_n + pert * (1.0f - gb_hair.z));
                            }
                        }

                        RageCBV b_det = rage_cbv(t0, 174u);
                        float2 wet_rng = asfloat(b_det.Load2(48u));
                        float  cw = wet_param;
                        blended_nrm = normalize_safe(lerp(base_n, wet_coat_nrm, cw));
                        wet_param = lerp(wet_rng.x, wet_rng.y, cw);
                        blend_alpha = cw;

                        base_col = float3(base_col.x, base_col.x, base_col.x);
                        coat_top_nrm = base_n;
                        coat_w_raw = 1.0f;
                        rough_2 = rough_out;
                        mat_flags |= 1u;

                        if (frame_id != 2047u && fol_w > 0.0196078438f)
                        {
                            float2 fol_rp = asfloat(b_det.Load2(64u));
                            float3 fol_p  = asfloat(b_det.Load3(80u));
                            float2 uv_m = sub_yz * 2.0f - 1.0f;
                            float r_m = saturate(fol_p.x * length(uv_m));
                            float fall = exp(mul_safe(fol_p.z, log(r_m)));
                            float3 rad_dir = normalize_safe(f_t * uv_m.x + f_b * uv_m.y);
                            float3 tilt = normalize_safe(f_n + (-rad_dir - f_n) * (fol_p.y * (1.0f - fall)));

                            float3 new_n = normalize_safe(lerp(surf_nrm_spec, tilt, fol_w));
                            surf_nrm_spec = new_n;
                            surf_nrm_diff = new_n;

                            float3 neg_rad = -rad_dir;
                            tangent_v = normalize_safe(neg_rad - tilt * dot(neg_rad, tilt));
                            rough_out = fol_rp.x;
                            aniso_raw = fol_rp.y;
                            mat_flags |= 2053u;
                        }
                        else
                        {
                            surf_nrm_diff = base_n;
                        }
                    }
                }
                else
                {
                    inv_rough_out = 1.0f - sub_w;
                    mat_flags |= 16u;
                    bool bit_or_h = (bit_val != 0u) || ((((uint)(gb_hair.x * 255.0f)) & 128u) != 0u);
                    use_blend = bit_or_h ? (((uint)(gb_ext.x * 255.0f) >> 6) & 1u) : 0u;

                    uint inst_id = ((uint)(gb_ext.w * 255.0f) << 8) | (uint)(gb_ext.z * 255.0f);
                    float skin_t = 0.0f;
                    if (inst_id != 65535u && (((meta >> 8) & 3u) == 1u))
                    {
                        ByteAddressBuffer b_t0_42 = rage_raw_srv(t0, 42u);
                        ByteAddressBuffer b_t0_2  = rage_raw_srv(t0, 2u);
                        ByteAddressBuffer b_t0_15 = rage_raw_srv(t0, 15u);
                        uint w28  = b_t0_42.Load(inst_id * 48u + 28u) >> 16;
                        uint w356 = b_t0_2.Load(w28 * 416u + 356u);
                        skin_t = b_t0_15.Load<float>(w356 * 60u + 52u);
                    }
                    // Aliased in rough_2 (skin never sets clearcoat bit 1)
                    rough_2 = lerp(rough_out, gb_hair.y, skin_t);

                    if (bit_val != 0u)
                    {
                        RageCBV b_det = rage_cbv(t0, 174u);
                        float cw = wet_param;
                        blended_nrm = normalize_safe(lerp(surf_nrm_spec, wet_coat_nrm, cw));
                        wet_param = b_det.Load<float>(52u) * cw;
                        blend_alpha = cw;
                    }
                    else
                    {
                        blend_alpha = 0.0f;
                    }
                }

                if (((mat_flags & 1024u) | bit_val) != 0u)
                {
                    if ((mat_flags & 1024u) != 0u)
                        inv_rough_out = 1.0f - sub_w;
                    if (use_blend != 0u)
                    {
                        surf_nrm_diff = normalize_safe(lerp(surf_nrm_diff, blended_nrm, blend_alpha));
                        surf_nrm_spec = normalize_safe(lerp(surf_nrm_spec, blended_nrm, blend_alpha));
                    }
                }

                wet_coat_nrm = blended_nrm;

                if (((mat_flags >> 11) & 1u) != 0u)
                {
                    Texture2D<float4> tex_mat_fs = ResourceDescriptorHeap[rage_table_view_slot(t0, 73u, RAGE_NULL_SRV_TEX2D)];
                    float3 mat_rgb = tex_mat_fs.Load(pcoord).rgb;
                    RageCBV b_det = rage_cbv(t0, 174u);
                    float sat_k = b_det.Load<float>(72u) * fol_w;
                    float luma = dot(mat_rgb, float3(0.212500006f, 0.715399981f, 0.0720999986f));
                    float sat_w = saturate((luma - 0.00200000009f) * 333.333344f);
                    base_col = lerp(base_col.xxx, mat_rgb, sat_k) * sat_w;
                }
            }
        }
        else
        {
            // Hair material path (hair_nrm stored in coat_top_nrm; hair_scat folded directly into base_col)
            coat_top_nrm = decode_oct_unorm2(gb_hair.zw);
            float hair_scat = saturate(21.5234489f * base_col.x);
            float hair_f0 = ((meta & (1u << 16)) != 0u) ? asfloat(1002386874u) : asfloat(1027493336u);
            base_col = float3(hair_f0, hair_f0, hair_f0) * max(0.5f, hair_scat);

            uint hy_b = (uint)(gb_hair.y * 255.0f);
            bool swp = ((hy_b >> 4) & 1u) != 0u;
            bool nu  = ((hy_b >> 5) & 1u) != 0u;
            bool nv  = ((hy_b >> 6) & 1u) != 0u;
            float u0 = 0.707106769f * gb_hair.x;
            float v0 = sqrt(saturate(1.0f - u0 * u0));
            float uu = swp ? v0 : u0;
            float vv = swp ? u0 : v0;
            if (nu) uu = -uu;
            if (nv) vv = -vv;
            meta |= (1u << 20);
            duff_tan_uv = float2(uu, vv);
        }

        // Shared single Duff basis evaluation (surf_nrm_spec == original surf_nrm whenever meta & (3<<20) != 0)
        if ((meta & (3u << 20)) != 0u)
        {
            float3 db1, db2;
            duff_basis(surf_nrm_spec, db1, db2);
            float ds = (surf_nrm_spec.z >= 0.0f) ? 1.0f : -1.0f;
            if ((meta & (1u << 20)) != 0u)
            {
                tangent_v = float3(
                    db2.x * duff_tan_uv.y + mul_safe(duff_tan_uv.x, db1.x),
                    db2.y * duff_tan_uv.y + (duff_tan_uv.x * ds) * db2.x,
                    db2.z * duff_tan_uv.y + duff_tan_uv.x * db1.z);
            }
            if ((meta & (2u << 20)) != 0u)
            {
                float3 loc_n = coat_top_nrm;
                coat_top_nrm = float3(
                    db1.x * loc_n.x + db2.x * loc_n.y + mul_safe_both(loc_n.z, surf_nrm_spec.x),
                    mul_safe(loc_n.x * ds, db2.x) + db2.y * loc_n.y + mul_safe_both(loc_n.z, surf_nrm_spec.y),
                    loc_n.x * db1.z + mul_safe_both(loc_n.y, surf_nrm_spec.y) + loc_n.z * surf_nrm_spec.z);
            }
        }

        // --------------------------------------------------------------------
        // Stage 4: Underwater Depth (sunk here), Wetness / Roughness / Albedo
        // --------------------------------------------------------------------
        float water_depth = 0.0f;
        if ((meta & (1u << 16)) != 0u)
        {
            float3 v40    = asfloat(b_t1_0.Load3(40u));
            float2 znf    = asfloat(b_t1_0.Load2(52u));
            float2 inv_vp = asfloat(b_t1_0.Load2(76u));
            float2 ndc_uw = float2(((float)px + 0.5f) * 2.0f * inv_vp.x - 1.0f, 1.0f - ((float)py + 0.5f) * 2.0f * inv_vp.y);
            float  ray_z  = v40.x * ndc_uw.x + v40.y * ndc_uw.y + v40.z;

            float depth_eff = raw_d;
            if (b_t0_172.Load(392u) != 0u)
            {
                Texture2D<float4> tex_d124 = ResourceDescriptorHeap[rage_table_view_slot(t0, 124u, RAGE_NULL_SRV_TEX2D)];
                depth_eff = abs(tex_d124.Load(pcoord).x);
            }

            RageCBV b_t1_8 = rage_cbv(t1, 8u);
            float cam_z = b_t1_8.Load<float>(200u);
            float water_z_def = b_t0_177.Load<float>(2352u);
            if (water_z_def == -1.0f)
                water_z_def = b_t0_177.Load<float>(1868u);

            float lin_z = mul_safe(znf.y * znf.x, rcp((znf.y - znf.x) * depth_eff + znf.x));
            float surf_rel_z = mul_safe(lin_z, ray_z);

            Texture2D<float4> tex_wd0 = ResourceDescriptorHeap[rage_table_view_slot(t0, 164u, RAGE_NULL_SRV_TEX2D)];
            Texture2D<float4> tex_wd1 = ResourceDescriptorHeap[rage_table_view_slot(t0, 83u,  RAGE_NULL_SRV_TEX2D)];
            float w_d0 = tex_wd0.Load(pcoord).x;
            float w_d1 = tex_wd1.Load(pcoord).x;

            float water_plane_z = -1000.0f;
            if (w_d0 > 0.0f || w_d1 > 0.0f)
            {
                if (w_d0 > 0.0f && !(w_d1 > w_d0))
                {
                    float lin_wd = (znf.y * znf.x) * rcp((znf.y - znf.x) * w_d0 + znf.x);
                    water_plane_z = lin_wd * ray_z - cam_z;
                }
                else if (w_d1 > w_d0)
                {
                    water_plane_z = b_t0_24.Load<float>(880u);
                }
            }

            float wz_eff = (water_plane_z != -1000.0f) ? water_plane_z : water_z_def;
            water_depth = max((cam_z - surf_rel_z) + wz_eff, 9.99999975e-05f);
        }

        uint  w504         = b_t0_22.Load(504u);
        float wet_inv_span = sanitize_pos_inf(rcp(0.503921568f - f16tof32(w504 >> 16)));
        float rough_bias   = b_t0_172.Load<float>(416u);
        uint  sten_type    = (meta >> 8) & 7u;

        bool  is_hair_orig = ((mat_flags & 128u) != 0u);
        float rough_1      = saturate(rough_out + rough_bias);

        float wet_eff = saturate(wet_inv_span * wet_param);
        aniso_eff = clamp((((meta & (1u << 22)) != 0u) ? -1.0f : 1.0f) * aniso_raw, -0.949999988f, 0.949999988f) * inv_rough_out;
        bool  is_fol_orig = (((mat_flags >> 10) & 1u) != 0u);
        if (is_fol_orig)
            wet_eff *= inv_rough_out;

        bool   has_fuzz = (((mat_flags >> 3) & 1u) != 0u);
        float3 fuzz_eff = has_fuzz ? (coat_top_nrm * inv_rough_out) : float3(1.0f, 1.0f, 1.0f);
        if (has_fuzz && water_depth <= 0.0f)
            fuzz_eff = (1.0f - wet_eff) * (coat_top_nrm * inv_rough_out);

        bool  has_coat = ((mat_flags & 1u) != 0u);
        float coat_f0  = (has_coat && ((meta & (1u << 24)) != 0u)) ? asfloat(1034147594u) : asfloat(1025758986u);
        float coat_w   = has_coat ? (coat_w_raw * inv_rough_out) : 0.0f;

        mat_flags_eff = (is_fol_orig && (inv_rough_out < 1.0f)) ? (mat_flags & 522239u) : mat_flags;
        bool is_skin_eff = (((mat_flags_eff >> 13) & 1u) != 0u);

        // Effective roughness
        float rough_m = 0.0f;
        float rough_fuzz_out = 0.0f;
        if ((mat_flags_eff & 16384u) == 0u)
        {
            float r_tmp = rough_1;
            if ((mat_flags_eff & 8u) == 0u)
            {
                if ((mat_flags_eff & 9344u) == 0u)
                {
                    float3 r_adj = asfloat(b_t0_24.Load3(1588u));
                    float r_s = saturate(r_adj.x + rough_1);
                    r_tmp = lerp(r_s, r_adj.y, r_adj.z);
                }
                rough_m = r_tmp;
            }
            else
            {
                float r_a = (((mat_flags_eff >> 1) & 1u) != 0u) ? b_t0_22.Load<float>(312u) : r_tmp;
                float r_b = (((mat_flags_eff >> 1) & 1u) != 0u) ? r_tmp : rough_2;
                if (water_depth <= 0.0f)
                {
                    uint  w448 = b_t0_22.Load(448u);
                    float f_lo = f16tof32(w448 & 0xFFFFu);
                    float f_hi = f16tof32(w448 >> 16);
                    float inv_f = sanitize_pos_inf(rcp(f_hi - f_lo));
                    float k428 = b_t0_22.Load<float>(428u);
                    float t_w = saturate((wet_eff - f_lo) * inv_f);
                    r_b = 1.0f - min(0.899999976f, (1.0f - r_b) + k428 * t_w);
                }
                rough_fuzz_out = r_a;
                rough_m = lerp(r_a, r_b, inv_rough_out);
            }
        }

        float rough_coat_out = 0.0f;
        if ((mat_flags_eff & 1u) != 0u)
        {
            float rough_2_clamped = saturate(rough_2 + rough_bias);
            rough_coat_out = rough_2_clamped;
            rough_m = lerp(rough_m, max(rough_m, rough_2_clamped), coat_w);
        }

        bool is_fol_eff = (((mat_flags_eff >> 10) & 1u) != 0u);
        float rough_wet_out = 0.0f;
        if ((wet_eff > 0.0f) && !is_fol_eff)
        {
            if ((mat_flags_eff & 128u) != 0u)
            {
                rough_wet_out = 1.0f - 0.399999976f * wet_eff;
            }
            else if ((mat_flags_eff & 8192u) != 0u)
            {
                RageCBV b_det = rage_cbv(t0, 174u);
                float2 wr = asfloat(b_det.Load2(28u));
                float tw = wr.y * wet_eff;
                rough_wet_out = lerp(rough_m, wr.x, saturate(tw * tw));
            }
            else
            {
                rough_wet_out = rough_m * (1.0f - wet_eff * wet_eff);
            }
        }

        // Stochastic specular lobe mode selection (mode in {0, 1, 2, 3})
        uint  frame_1520 = b_t0_24.Load(1520u);
        float ign18_f = (float)((frame_1520 + 18u) & 63u);
        float2 ign18_p = float2((float)(int)px, (float)(int)py) + 5.58823776f * ign18_f;
        float ign18 = frac(52.9829178f * frac(0.0671105608f * ign18_p.x + 0.00583714992f * ign18_p.y));

        bool is_sten2 = (sten_type == 2u);
        if (wet_eff > 0.0f)
        {
            if (is_fol_eff || (ign18 < saturate(5.0f * wet_eff)))
            {
                lobe_sel  = is_sten2 ? 3 : 0;
                spec_mode = is_sten2 ? 0u : 3u;
            }
        }

        if (((mat_flags_eff & 1025u) == 1u) && (coat_w > 0.0f))
        {
            if (ign18 < saturate(coat_w * 2.0f))
            {
                if ((wet_eff > 0.0f) && is_sten2)
                {
                    lobe_sel  = 2;
                    spec_mode = 3u;
                }
                else if (lobe_sel == -1)
                {
                    lobe_sel  = 0;
                    spec_mode = 2u;
                }
                else
                {
                    lobe_sel  = 2;
                }
            }
        }

        bool has_fuzz_eff = (((mat_flags_eff >> 3) & 1u) != 0u);
        if (has_fuzz_eff && (fuzz_eff.x > 0.0f || fuzz_eff.y > 0.0f || fuzz_eff.z > 0.0f))
        {
            meta |= (1u << 25);
            if (lobe_sel == -1)
                spec_mode = 1u;
        }

        // Albedo darkening -> immediately collapse to 1-bit sat_c1 in meta[26] (frees 3 VGPRs across Stages 5..6)
        float3 col_f = base_col;
        if ((mat_flags_eff & 12u) == 12u)
        {
            float3 fc = saturate(25.0f * fuzz_eff * base_col);
            if ((meta & (1u << 23)) != 0u)
            {
                float lum = dot(fc, float3(0.212500006f, 0.715399981f, 0.0720999986f));
                fc = lerp(fc, float3(lum, lum, lum), b_t0_22.Load<float>(320u));
            }
            float bw = inv_rough_out;
            if ((mat_flags_eff & 9248u) == 32u)
            {
                float mf = saturate(33.3333359f * max(max(fuzz_eff.x, fuzz_eff.y), fuzz_eff.z));
                bw = (mf * mf * (3.0f - 2.0f * mf)) * inv_rough_out;
            }
            col_f = lerp(base_col, fc, bw);
        }

        if ((mat_flags_eff & 1u) != 0u)
            col_f = darken_by_ior(col_f, coat_f0, coat_w);

        bool is_hair_eff = ((mat_flags_eff & 128u) != 0u);
        if ((wet_eff > 0.0f) && !is_hair_eff)
        {
            float3 col_w = darken_wet_water(col_f);
            float w_blend = ((mat_flags_eff & 1u) != 0u) ? (wet_eff * (1.0f - coat_w)) : wet_eff;
            col_f = lerp(col_f, col_w, w_blend);
        }

        if ((water_depth > 0.0f) && !is_hair_eff)
        {
            float3 col_uw = darken_wet_water(col_f);
            col_f = ((mat_flags_eff & 1u) != 0u) ? lerp(col_f, col_uw, 1.0f - coat_w) : col_uw;
        }

        float max_c = max(max(col_f.x, col_f.y), col_f.z);
        if (saturate((max_c - 0.0799999982f) * 2.70270276f) == 1.0f)
            meta |= (1u << 26);

        rough_main = is_skin_eff ? rough_2 : rough_m;

        // Resolve n_diff_out and n_spec/r_spec right now so surf_nrm_diff, coat_top_nrm, wet_coat_nrm ALL die!
        float3 n_sel_diff = (!is_hair_orig || (sten_type == 5u)) ? surf_nrm_diff : coat_top_nrm;
        n_diff_out = (!is_hair_eff) ? n_sel_diff : coat_top_nrm;
        if (is_hair_eff && (sten_type == 5u))
            n_diff_out = normalize(surf_nrm_spec * 0.99000001f + coat_top_nrm);

        n_spec = surf_nrm_spec;
        r_spec = rough_main;
        if (spec_mode == 1u)
        {
            r_spec = rough_fuzz_out;
        }
        else if (spec_mode == 2u)
        {
            n_spec = coat_top_nrm;
            r_spec = rough_coat_out;
        }
        else if (spec_mode == 3u)
        {
            n_spec = wet_coat_nrm;
            r_spec = rough_wet_out;
        }
    }

    // ------------------------------------------------------------------------
    // Stage 5: Half-Res 2x2 Quad Material Mask (u_quad_mask, R8_UINT)
    // All 4 lanes of every 2x2 quad participate cleanly (safe on W64, W32, and WARP W4)
    // ------------------------------------------------------------------------
    uint quad_shift = ((py & 1u) << 2) | ((px & 1u) << 1);
    uint quad_flag  = (!is_sky_or_masked && (((meta >> 8) & 3u) == 1u)) ? 1u : 0u;
    uint pix_2bit   = is_sky_or_masked ? 0u : (((((mat_flags_eff >> 10) & 1u) | ((mat_flags_eff >> 6) & 2u)) ^ 1u) << quad_shift);

    uint lane = WaveGetLaneIndex();
    uint qf1  = quad_flag | WaveReadLaneAt(quad_flag, lane ^ 1u);
    uint qf2  = qf1       | WaveReadLaneAt(qf1,       lane ^ 2u);
    uint qm1  = pix_2bit  | WaveReadLaneAt(pix_2bit,  lane ^ 1u);
    uint qm2  = qm1       | WaveReadLaneAt(qm1,       lane ^ 2u);

    if (quad_shift == 0u && qf2 != 0u)
    {
        RWTexture2D<uint> u_quad_mask = ResourceDescriptorHeap[rage_table_view_slot(t1, 1u, RAGE_NULL_UAV_TEX2D)];
        u_quad_mask[uint2(px >> 1, py >> 1)] = qm2;
    }

    if (is_sky_or_masked)
        return;

    // ------------------------------------------------------------------------
    // Stage 6: Flush u_diff_nrm first (frees n_diff_out + rough_main before SSR),
    //          then Specular Normal + Roughness (u_spec_nrm) and u_mat_flags
    // ------------------------------------------------------------------------
    {
        uint a5_u = (uint)(rough_main * 127.0f) | (mat_flags_eff & 128u);
        RWTexture2D<float4> u_diff_nrm = ResourceDescriptorHeap[rage_table_view_slot(t1, 5u, RAGE_NULL_UAV_TEX2D)];
        u_diff_nrm[uint2(px, py)] = float4(encode_oct_12x2(n_diff_out), (float)a5_u * 0.00392156886f);
    }

    float rough_bias = b_t0_172.Load<float>(416u);
    float r_spec_c   = saturate(r_spec + rough_bias);
    float r_spec_ssr = (spec_mode == 3u && wet_param < 0.5f) ? ((r_spec_c + 0.100000001f) * 0.909090877f) : r_spec_c;

    uint sten_type   = (meta >> 8) & 7u;
    bool sten_bit3   = (((meta >> 11) & 1u) != 0u);
    bool is_sten2    = (sten_type == 2u);
    bool is_fol_eff  = (((mat_flags_eff >> 10) & 1u) != 0u);
    bool is_hair_eff = ((mat_flags_eff & 128u) != 0u);

    float4 cb172_736  = asfloat(b_t0_172.Load4(736u));
    float2 r_scale_ab = is_sten2 ? cb172_736.zw : cb172_736.xy;
    float  rough_scaled = saturate(r_scale_ab.x * r_spec_ssr + r_scale_ab.y);

    float4 cb_refl = (spec_mode == 3u) ? asfloat(b_t0_172.Load4(192u)) : asfloat(b_t0_172.Load4(304u));

    // Reconstruct pc + view_dir locally here (only needed for SSR + aniso bend)
    float2 pc = float2((float)px + 0.5f, (float)py + 0.5f);
    float3 view_dir;
    {
        float3 v16    = asfloat(b_t1_0.Load3(16u));
        float3 v28    = asfloat(b_t1_0.Load3(28u));
        float3 v40    = asfloat(b_t1_0.Load3(40u));
        float2 inv_vp = asfloat(b_t1_0.Load2(76u));
        float2 ndc    = float2(pc.x * 2.0f * inv_vp.x - 1.0f, 1.0f - pc.y * 2.0f * inv_vp.y);
        float3 ray_dir = float3(
            v16.x * ndc.x + v16.y * ndc.y + v16.z,
            v28.x * ndc.x + v28.y * ndc.y + v28.z,
            v40.x * ndc.x + v40.y * ndc.y + v40.z);
        view_dir = mul_safe3(ray_dir, -rsqrt(dot(ray_dir, ray_dir)));
    }

    bool use_rt_refl = true;
    bool run_mirror_eval = false;
    if (b_t0_172.Load(508u) != 0u)
    {
        if (is_fol_eff)
        {
            use_rt_refl = false;
        }
        else if (is_hair_eff || (spec_mode == 1u))
        {
            use_rt_refl = true;
        }
        else if (b_t0_172.Load(696u) != 0u)
        {
            bool force_rt = (sten_type == 3u) ||
                            ((sten_type == 4u) && (((mat_flags_eff >> 4) & 1u) != 0u) && (r_spec_ssr > 0.0f));
            if (force_rt)
            {
                use_rt_refl = true;
            }
            else if ((meta & (1u << 16)) != 0u)
            {
                uint2 wm_dims = b_t0_24.Load2(900u);
                uint  wm_x = min(px, wm_dims.x - 1u);
                uint  wm_y = min(py >> 4, wm_dims.y - 1u);
                Texture2D<uint> tex_wm2 = ResourceDescriptorHeap[rage_table_view_slot(t0, 127u, RAGE_NULL_SRV_TEX2D)];
                run_mirror_eval = ((tex_wm2.Load(int3((int)wm_x, (int)wm_y, 0)) & (1u << (py & 15u))) != 0u);
            }
            else
            {
                run_mirror_eval = true;
            }
        }
        else
        {
            run_mirror_eval = true;
        }
    }
    if (run_mirror_eval)
    {
        uint frame_sub = b_t0_172.Load(384u);
        use_rt_refl = eval_mirror_or_stochastic(
            sten_type, pc, raw_d, frame_sub, view_dir, n_spec,
            r_spec_ssr, rough_scaled, cb_refl, sten_bit3, b_t1_0, b_t0_24, b_t0_172);
    }

    // Sunk anisotropic reflection bent normal (only evaluated on aniso + spec_mode==0 + RT refl)
    bool has_aniso_flag = (((mat_flags_eff >> 2) & 1u) != 0u);
    float3 n_spec_out = n_spec;
    if ((spec_mode == 0u) && has_aniso_flag && use_rt_refl)
    {
        float3 t_frame = tangent_v;
        float3 b_frame;
        if ((mat_flags_eff & 33280u) == 33280u)
        {
            float3 n_s = surf_nrm_spec;
            bool lt = (abs(n_s.z) < 0.99000001f);
            float3 raw_t = lt ? float3(-n_s.y, n_s.x, 0.0f) : float3(0.0f, -n_s.z, n_s.y);
            t_frame = normalize_safe(raw_t);
            b_frame = float3(
                n_s.y * t_frame.z - mul_safe(t_frame.y, n_s.z),
                n_s.z * t_frame.x - mul_safe(t_frame.z, n_s.x),
                n_s.x * t_frame.y - mul_safe(t_frame.x, n_s.y));
        }
        else
        {
            b_frame = normalize_safe(cross(t_frame, surf_nrm_spec));
        }
        float3 aniso_dir = (aniso_eff < 0.0f) ? t_frame : b_frame;
        float3 c_av = cross(aniso_dir, view_dir);
        float3 bent = cross(c_av, aniso_dir);
        float  r2 = r_spec_c * r_spec_c;
        float  bend_w = saturate(5.0f * (r2 * r2)) * abs(aniso_eff);
        n_spec_out = normalize_safe(lerp(n_spec, bent, bend_w));
    }

    RWTexture2D<float4> u_spec_nrm = ResourceDescriptorHeap[rage_table_view_slot(t1, 3u, RAGE_NULL_UAV_TEX2D)];
    u_spec_nrm[uint2(px, py)] = float4(encode_oct_12x2(n_spec_out), r_spec_c);

    // Final per-pixel flag byte (u_mat_flags, R8_UINT)
    int lobe2 = lobe_sel;
    if ((meta & (1u << 25)) != 0u)
        lobe2 = (lobe2 != -1) ? 1 : 0;

    uint out_mask = (spec_mode << 4) | ((lobe2 != -1) ? 8u : 0u);
    if (use_rt_refl)
    {
        out_mask |= 4u;
    }
    else
    {
        uint sub_mat = (override_mat_flag == 1u) ? 30u : (meta & 31u);
        uint m_eff = ((spec_mode == 0u) && has_aniso_flag) ? sub_mat : 0u;
        uint low2 = (m_eff == 30u || m_eff == 2u) ? 2u : ((m_eff == 13u) ? 3u : 1u);
        out_mask |= low2;

        if (((meta & (1u << 26)) != 0u) && (r_spec_ssr < 0.0500000007f) && ((spec_mode - 1u) > 1u))
            out_mask |= 128u;
    }

    RWTexture2D<uint> u_mat_flags = ResourceDescriptorHeap[rage_table_view_slot(t1, 6u, RAGE_NULL_UAV_TEX2D)];
    u_mat_flags[uint2(px, py)] = out_mask;
}

// ----------------------------------------------------------------------------
// Entry Point (Wave64: 64x1x1 1px/lane; Wave32: 32x1x1 2px/lane = same 57,600 waves)
// ----------------------------------------------------------------------------
RAGE_CS_WAVESIZE
#if RAGE_HOST_WAVE == 32
[numthreads(32, 1, 1)]
#else
[numthreads(64, 1, 1)]
#endif
void CS_GenerateMaterialMasks(
    uint3 gid  : SV_GroupID,
    uint3 gtid : SV_GroupThreadID)
{
    const uint t0 = g_rage_table_base_bytes.x;
    const uint t1 = g_rage_table_base_bytes.y;
    const uint override_mat_flag = g_rage_inline_1.z; // CB0[2].z (ud[10])

#if RAGE_HOST_WAVE == 32
    // Morton Z-order 8x8 tile FIRST so Morton VALU overlaps the root-constant s_load_b64:
    // u in 0..31 covers top 8x4 (py0), u|32 covers bottom 8x4 (py0+4), same px!
    uint u   = gtid.x & 31u;
    uint lx  = (u & 1u) | ((u & 4u) >> 1) | ((u & 16u) >> 2);
    uint ly0 = ((u & 2u) >> 1) | ((u & 8u) >> 2);
    uint px  = (gid.x << 3) + lx;
    uint py0 = (gid.y << 3) + ly0;

    // Issue b_t1_0 and tex_depth_ms descriptor loads TOGETHER, then vp + 2x depth loads IN PARALLEL
    // (putting vp before raw_d lets LLPC batch both descriptor s_loads behind ONE s_wait_kmcnt!)
    ByteAddressBuffer b_t1_0       = rage_raw_srv(t1, 0u);
    Texture2D<float4> tex_depth_ms = ResourceDescriptorHeap[rage_table_view_slot(t0, 110u, RAGE_NULL_SRV_TEX2D)];

    float2 vp    = asfloat(b_t1_0.Load2(68u));
    float raw_d0 = tex_depth_ms.Load(int3((int)px, (int)py0, 0)).x;
    float raw_d1 = tex_depth_ms.Load(int3((int)px, (int)(py0 + 4u), 0)).x;

    bool vp_ok     = (asuint(vp.x) != 0xFFFFFFFFu);
    bool any_depth = WaveActiveAnyTrue((raw_d0 != 0.0f) || (raw_d1 != 0.0f)) && vp_ok;
    bool tile_masked = false;
    RageCBV b_t0_177 = rage_cbv(t0, 177u);
    if (any_depth)
    {
        if (b_t0_177.Load(2520u) != 0u)
        {
            uint tm = 0u;
            if (WaveIsFirstLane())
            {
                Texture2D<uint> tex_tile_m = ResourceDescriptorHeap[rage_table_view_slot(t0, 52u, RAGE_NULL_SRV_TEX2D)];
                tm = tex_tile_m.Load(int3((int)(gid.x >> 1), (int)(gid.y >> 1), 0));
            }
            tile_masked = (WaveReadLaneFirst(tm) != 0u);
        }
    }

    bool sky0 = (raw_d0 == 0.0f) || tile_masked;
    bool sky1 = (raw_d1 == 0.0f) || tile_masked;
    bool all_sky = !any_depth || tile_masked;

    // Fast pure-sky wave exit:
    // - Empty 0x0 viewport (vp <= 0): SGPR-uniform (gid.x|gid.y)!=0 skips u_clr_b/u_clr_a
    //   descriptor loads & redundant (0,0) global writes across 57,599/57,600 threadgroups!
    // - Non-empty viewport: load all 3 UAV descriptors in parallel behind ONE s_wait_kmcnt.
    if (all_sky)
    {
        RWTexture2D<uint> u_mat_flags = ResourceDescriptorHeap[rage_table_view_slot(t1, 6u, RAGE_NULL_UAV_TEX2D)];
        if ((vp.x <= 0.0f) && (vp.y <= 0.0f))
        {
            u_mat_flags[uint2(px, py0)]      = 0u;
            u_mat_flags[uint2(px, py0 + 4u)] = 0u;
            if ((gid.x | gid.y) == 0u)
            {
                RWTexture2D<float4> u_clr_b = ResourceDescriptorHeap[rage_table_view_slot(t1, 7u, RAGE_NULL_UAV_TEX2D)];
                RWTexture2D<uint>   u_clr_a = ResourceDescriptorHeap[rage_table_view_slot(t1, 4u, RAGE_NULL_UAV_TEX2D)];
                if (u == 0u)
                {
                    u_clr_b[uint2(0u, 0u)] = float4(0.0f, 0.0f, 0.0f, 0.0f);
                    u_clr_a[uint2(0u, 0u)] = 0u;
                }
            }
            return;
        }
        RWTexture2D<float4> u_clr_b = ResourceDescriptorHeap[rage_table_view_slot(t1, 7u, RAGE_NULL_UAV_TEX2D)];
        RWTexture2D<uint>   u_clr_a = ResourceDescriptorHeap[rage_table_view_slot(t1, 4u, RAGE_NULL_UAV_TEX2D)];
        uint max_x = (uint)max(vp.x - 1.0f, 0.0f);
        uint max_y = (uint)max(vp.y - 1.0f, 0.0f);
        uint cx    = min(px, max_x);
        uint cy0   = min(py0, max_y);
        uint cy1   = min(py0 + 4u, max_y);
        u_clr_b[uint2(cx, cy0)]          = float4(0.0f, 0.0f, 0.0f, 0.0f);
        u_clr_b[uint2(cx, cy1)]          = float4(0.0f, 0.0f, 0.0f, 0.0f);
        u_clr_a[uint2(cx, cy0)]          = 0u;
        u_clr_a[uint2(cx, cy1)]          = 0u;
        u_mat_flags[uint2(px, py0)]      = 0u;
        u_mat_flags[uint2(px, py0 + 4u)] = 0u;
        return;
    }
    if (WaveActiveAnyTrue(sky0 || sky1))
    {
        RWTexture2D<float4> u_clr_b     = ResourceDescriptorHeap[rage_table_view_slot(t1, 7u, RAGE_NULL_UAV_TEX2D)];
        RWTexture2D<uint>   u_clr_a     = ResourceDescriptorHeap[rage_table_view_slot(t1, 4u, RAGE_NULL_UAV_TEX2D)];
        RWTexture2D<uint>   u_mat_flags = ResourceDescriptorHeap[rage_table_view_slot(t1, 6u, RAGE_NULL_UAV_TEX2D)];
        uint max_x = (uint)max(vp.x - 1.0f, 0.0f);
        uint max_y = (uint)max(vp.y - 1.0f, 0.0f);
        uint cx    = min(px, max_x);
        if (sky0)
        {
            uint cy0 = min(py0, max_y);
            u_clr_b[uint2(cx, cy0)]     = float4(0.0f, 0.0f, 0.0f, 0.0f);
            u_clr_a[uint2(cx, cy0)]     = 0u;
            u_mat_flags[uint2(px, py0)] = 0u;
        }
        if (sky1)
        {
            uint cy1 = min(py0 + 4u, max_y);
            u_clr_b[uint2(cx, cy1)]          = float4(0.0f, 0.0f, 0.0f, 0.0f);
            u_clr_a[uint2(cx, cy1)]          = 0u;
            u_mat_flags[uint2(px, py0 + 4u)] = 0u;
        }
    }

    // Non-unrolled SGPR-uniform 2-half loop keeps VGPR minimal (vs Oracle W32 192 VGPRs)
    uint n_halves = vp_ok ? 2u : 0u;
    [loop]
    for (uint h = 0u; h < n_halves; ++h)
    {
        bool  is_sky = (h == 0u) ? sky0 : sky1;
        if (!WaveActiveAnyTrue(!is_sky))
            continue;
        float raw_d = (h == 0u) ? raw_d0 : raw_d1;
        uint  py    = py0 + (h << 2);
        process_material_pixel(t0, t1, override_mat_flag, px, py, raw_d, is_sky, vp, b_t0_177, b_t1_0);
    }
#else
    // Morton Z-order 8x8 pixel mapping FIRST so Morton VALU overlaps root-constant s_load_b64
    uint u  = gtid.x & 63u;
    uint lx = (u & 1u) | ((u & 4u) >> 1) | ((u & 16u) >> 2);
    uint ly = ((u & 2u) >> 1) | ((u & 8u) >> 2) | ((u & 32u) >> 3);
    uint px = (gid.x << 3) + lx;
    uint py = (gid.y << 3) + ly;

    // Issue b_t1_0 and tex_depth_ms descriptor loads TOGETHER, then vp + depth loads IN PARALLEL
    // (putting vp before raw_d lets LLPC batch both descriptor s_loads behind ONE s_wait_kmcnt!)
    ByteAddressBuffer b_t1_0       = rage_raw_srv(t1, 0u);
    Texture2D<float4> tex_depth_ms = ResourceDescriptorHeap[rage_table_view_slot(t0, 110u, RAGE_NULL_SRV_TEX2D)];

    float2 vp    = asfloat(b_t1_0.Load2(68u));
    float  raw_d = tex_depth_ms.Load(int3((int)px, (int)py, 0)).x;

    bool vp_ok       = (asuint(vp.x) != 0xFFFFFFFFu);
    bool any_depth   = WaveActiveAnyTrue(raw_d != 0.0f) && vp_ok;
    bool tile_masked = false;
    RageCBV b_t0_177 = rage_cbv(t0, 177u);
    if (any_depth)
    {
        if (b_t0_177.Load(2520u) != 0u)
        {
            uint tm = 0u;
            if (WaveIsFirstLane())
            {
                Texture2D<uint> tex_tile_m = ResourceDescriptorHeap[rage_table_view_slot(t0, 52u, RAGE_NULL_SRV_TEX2D)];
                tm = tex_tile_m.Load(int3((int)(gid.x >> 1), (int)(gid.y >> 1), 0));
            }
            tile_masked = (WaveReadLaneFirst(tm) != 0u);
        }
    }

    bool all_sky = !any_depth || tile_masked;
    if (all_sky)
    {
        // Fast pure-sky wave exit:
        // - Empty 0x0 viewport (vp <= 0): SGPR-uniform (gid.x|gid.y)!=0 skips u_clr_b/u_clr_a
        //   descriptor loads & redundant (0,0) global writes across 57,599/57,600 threadgroups!
        // - Non-empty viewport: load all 3 UAV descriptors in parallel behind ONE s_wait_kmcnt.
        RWTexture2D<uint> u_mat_flags = ResourceDescriptorHeap[rage_table_view_slot(t1, 6u, RAGE_NULL_UAV_TEX2D)];
        if ((vp.x <= 0.0f) && (vp.y <= 0.0f))
        {
            u_mat_flags[uint2(px, py)] = 0u;
            if ((gid.x | gid.y) == 0u)
            {
                RWTexture2D<float4> u_clr_b = ResourceDescriptorHeap[rage_table_view_slot(t1, 7u, RAGE_NULL_UAV_TEX2D)];
                RWTexture2D<uint>   u_clr_a = ResourceDescriptorHeap[rage_table_view_slot(t1, 4u, RAGE_NULL_UAV_TEX2D)];
                if (u == 0u)
                {
                    u_clr_b[uint2(0u, 0u)] = float4(0.0f, 0.0f, 0.0f, 0.0f);
                    u_clr_a[uint2(0u, 0u)] = 0u;
                }
            }
            return;
        }
        RWTexture2D<float4> u_clr_b = ResourceDescriptorHeap[rage_table_view_slot(t1, 7u, RAGE_NULL_UAV_TEX2D)];
        RWTexture2D<uint>   u_clr_a = ResourceDescriptorHeap[rage_table_view_slot(t1, 4u, RAGE_NULL_UAV_TEX2D)];
        uint max_x = (uint)max(vp.x - 1.0f, 0.0f);
        uint max_y = (uint)max(vp.y - 1.0f, 0.0f);
        uint cx = min(px, max_x);
        uint cy = min(py, max_y);
        u_clr_b[uint2(cx, cy)]     = float4(0.0f, 0.0f, 0.0f, 0.0f);
        u_clr_a[uint2(cx, cy)]     = 0u;
        u_mat_flags[uint2(px, py)] = 0u;
        return;
    }

    bool is_sky_or_masked = (raw_d == 0.0f);
    if (is_sky_or_masked)
    {
        RWTexture2D<float4> u_clr_b     = ResourceDescriptorHeap[rage_table_view_slot(t1, 7u, RAGE_NULL_UAV_TEX2D)];
        RWTexture2D<uint>   u_clr_a     = ResourceDescriptorHeap[rage_table_view_slot(t1, 4u, RAGE_NULL_UAV_TEX2D)];
        RWTexture2D<uint>   u_mat_flags = ResourceDescriptorHeap[rage_table_view_slot(t1, 6u, RAGE_NULL_UAV_TEX2D)];
        uint max_x = (uint)max(vp.x - 1.0f, 0.0f);
        uint max_y = (uint)max(vp.y - 1.0f, 0.0f);
        uint cx    = min(px, max_x);
        uint cy    = min(py, max_y);
        u_clr_b[uint2(cx, cy)]     = float4(0.0f, 0.0f, 0.0f, 0.0f);
        u_clr_a[uint2(cx, cy)]     = 0u;
        u_mat_flags[uint2(px, py)] = 0u;
    }

    process_material_pixel(t0, t1, override_mat_flag, px, py, raw_d, is_sky_or_masked, vp, b_t0_177, b_t1_0);
#endif
}
