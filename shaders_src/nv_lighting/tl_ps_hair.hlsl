// ============================================================================
// Clean-room Tiled Deferred Lighting Pixel Shader: PBR_MATERIAL_HAIR
// Target Oracle (Unit 9):
//   TL_PS_NoDir_PBR_MATERIAL_HAIR_42ad1e50_Wrapped (fe1a36873ca3a48ff78ede1b11f102fc)
//
// Scope: shaders_src/nv_lighting/ ONLY (Track 02). Zero runtime/global edits.
// ABI  : PS (SM 6.6), ud=4 (b0,space0), 5 static samplers (s0..s4,space0),
//        SV_Position -> SV_Target0 (float4) + SV_Target1 (uint), NO [WaveSize].
// ============================================================================

#include "tl_common.hlsli"

struct PSOutput
{
    float4 rt0 : SV_Target0;
    uint   rt1 : SV_Target1;
};

static inline float3 tl_mul_z3(float a, float3 b)
{
    return (a == 0.0f) ? float3(0.0f, 0.0f, 0.0f) : (a * b);
}

static inline float3 tl_mul_z3_v(float3 a, float b)
{
    return float3(
        (a.x == 0.0f) ? 0.0f : (a.x * b),
        (a.y == 0.0f) ? 0.0f : (a.y * b),
        (a.z == 0.0f) ? 0.0f : (a.z * b));
}

static inline float3 tl_mul_zz3(float3 a, float3 b)
{
    return float3(
        tl_mul_zz(a.x, b.x),
        tl_mul_zz(a.y, b.y),
        tl_mul_zz(a.z, b.z));
}

PSOutput TL_PS_NoDir_PBR_MATERIAL_HAIR(float4 sv_pos : SV_Position)
{
    const uint ud0 = g_rage_table_base_bytes[0];
    const uint ud1 = g_rage_table_base_bytes[1];

    uint2  px        = uint2(sv_pos.xy);
    int2   px_i      = int2(px);
    float2 px_f      = float2(px);
    float2 px_center = px_f + 0.5f;

    // ------------------------------------------------------------------------
    // 1. GBuffer + View / Global Constant Buffer Loads
    // ------------------------------------------------------------------------
    ByteAddressBuffer cb_view   = rage_raw_srv(ud1, 4u);
    ByteAddressBuffer cb_global = rage_raw_srv(ud0, 24u);
    ByteAddressBuffer cb_def    = rage_raw_srv(ud0, 178u);
    ByteAddressBuffer cb_gi     = rage_raw_srv(ud0, 177u);
    ByteAddressBuffer cb_cam    = rage_raw_srv(ud1, 12u);
    ByteAddressBuffer cb_sun    = rage_raw_srv(ud1, 0u);
    ByteAddressBuffer buf_ent   = rage_raw_srv(ud0, 42u);
    ByteAddressBuffer buf_room  = rage_raw_srv(ud0, 7u);
    ByteAddressBuffer buf_lgt   = rage_raw_srv(ud0, 27u);

    Texture2D<float4> t_half_depth = tl_tex2d(ud0, 110u);
    Texture2D<float4> t_sphere_lut = tl_tex2d(ud0, 100u);
    Texture2D<float4> t_dfg_lut    = tl_tex2d(ud0, 132u);

    float4 v68 = asfloat(cb_view.Load4(68u)); // (W, H, 1/W, 1/H)
    uint2  wmask_max = cb_global.Load2(900u);
    uint   g_flags   = cb_global.Load(1804u);

    float4 gb_146 = tl_tex2d(ud0, 146u).Load(int3(px_i, 0));
    float4 gb_125 = tl_tex2d(ud0, 125u).Load(int3(px_i, 0));
    uint   mat_flg = asuint(tl_tex2d(ud0, 54u).Load(int3(px_i, 0)).y);
    uint   raw_d_u = asuint(tl_tex2d(ud0, 124u).Load(int3(px_i, 0)).x) & 0x7FFFFFFFu;
    float  raw_d   = asfloat(raw_d_u);
    float4 gb_94   = tl_tex2d(ud0, 94u).Load(int3(px_i, 0));
    float4 gb_158  = tl_tex2d(ud0, 158u).Load(int3(px_i, 0));
    float4 gb_73   = tl_tex2d(ud0, 73u).Load(int3(px_i, 0));

    uint2 wmask_px = min(uint2(px.x, px.y >> 4), wmask_max - 1u);
    uint  wmask_v  = asuint(tl_tex2d(ud0, 61u).Load(int3(int2(wmask_px), 0)).x);
    bool  is_water = ((wmask_v & (1u << (px.y & 15u))) != 0u);

    float3 ray_x    = asfloat(cb_view.Load4(16u)).xyz;
    float4 ray_y_zx = asfloat(cb_view.Load4(28u));
    float4 ray_z_nf = asfloat(cb_view.Load4(44u));

    float2 ndc;
    ndc.x = mad(px_center.x + px_center.x, v68.z, -1.0f);
    ndc.y = mad(-(px_center.y + px_center.y), v68.w, 1.0f);
    float3 ray_dir = float3(
        mad(ray_x.x,    ndc.x, mad(ray_x.y,    ndc.y, ray_x.z)),
        mad(ray_y_zx.x, ndc.x, mad(ray_y_zx.y, ndc.y, ray_y_zx.z)),
        mad(ray_y_zx.w, ndc.x, mad(ray_z_nf.x, ndc.y, ray_z_nf.y)));

    float3 N_geom = tl_decode_oct12_normal(gb_146.gba);
    float  smooth = gb_146.x;
    float  rough  = 1.0f - smooth;
    float  rough2 = max(asfloat(0x3a83126fu), rough * rough);
    float  f0_raw = gb_94.x;
    float  hair_trans_mask = gb_94.w;

    uint   id16 = uint(gb_125.z * 255.0f) | (uint(gb_125.w * 255.0f) << 8);
    float  ped_flag_f = (((mat_flg >> 3) & 1u) == 1u) ? 1.0f : 0.0f;
    bool   no_int_fade = ((g_flags & 0x200000u) == 0u);

    // ------------------------------------------------------------------------
    // 2. Interior Fade + Cached Room Lookup
    // ------------------------------------------------------------------------
    bool   has_valid_id = (id16 != 65535u);
    uint   cached_room_id = 0u;
    uint   cached_room_flags = 0u;
    float  cached_def492 = 0.0f;
#if TL_OPT_DEDUP_LOADS
    if (has_valid_id)
    {
        cached_room_id    = tl_lookup_room_id(buf_ent, id16);
        cached_room_flags = buf_room.Load((cached_room_id << 5) + 4u);
        cached_def492     = asfloat(cb_def.Load(492u));
    }
#endif

    float int_fade = 0.0f;
    if (!no_int_fade)
    {
        uint mt = mat_flg & 7u;
        if (mt == 2u)
        {
            int_fade = float((uint(gb_73.w * 255.0f) >> 7) & 1u);
        }
        else if (mt == 0u || (mat_flg & 3u) == 1u)
        {
#if TL_OPT_DEDUP_LOADS
            uint rid = has_valid_id ? cached_room_id : tl_lookup_room_id(buf_ent, id16);
#else
            uint rid = tl_lookup_room_id(buf_ent, id16);
#endif
            uint fade_u = buf_room.Load((rid << 5) + 24u) & 255u;
            int_fade = float(fade_u) * asfloat(0x3b808081u);
        }
    }

    // ------------------------------------------------------------------------
    // 3. Linear Depth & Camera-Relative World Position
    // ------------------------------------------------------------------------
#if TL_OPT_DEDUP_LOADS
    float near_p = ray_z_nf.z;
    float far_p  = ray_z_nf.w;
#else
    float4 nf_dup = asfloat(cb_view.Load4(44u));
    float near_p = nf_dup.z;
    float far_p  = nf_dup.w;
#endif
    float far_minus_near = far_p - near_p;
    float near_times_far = far_p * near_p;
    float lin_z = tl_linearize_depth(raw_d, near_p, far_p);
    float3 P_rel = float3(
        (ray_dir.x == 0.0f) ? 0.0f : (lin_z * ray_dir.x),
        (ray_dir.y == 0.0f) ? 0.0f : (lin_z * ray_dir.y),
        (ray_dir.z == 0.0f) ? 0.0f : (lin_z * ray_dir.z));

    // ------------------------------------------------------------------------
    // 4. Water Surface Depth
    // ------------------------------------------------------------------------
    float water_depth = 0.0f;
    if (is_water)
    {
        float cam_z  = asfloat(cb_cam.Load(200u));
        float w_lvl  = asfloat(cb_gi.Load(2352u));
        if (w_lvl == -1.0f)
        {
            w_lvl = asfloat(cb_gi.Load(1868u));
        }
        float wf_d = tl_tex2d(ud0, 164u).Load(int3(px_i, 0)).x;
        float wb_d = tl_tex2d(ud0, 83u).Load(int3(px_i, 0)).x;

        float surf_z = -1000.0f;
        if (wf_d > 0.0f || wb_d > 0.0f)
        {
            bool back_gt_front = (wb_d > wf_d);
            if (back_gt_front)
            {
                surf_z = asfloat(cb_global.Load(880u));
            }
            else
            {
#if TL_OPT_DEDUP_LOADS
                float wf_lin = tl_linearize_depth(wf_d, near_p, far_p);
#else
                float np2 = asfloat(cb_view.Load4(44u)).z;
                float wf_lin = (near_times_far == 0.0f) ? 0.0f : (near_times_far * rcp(mad(far_minus_near, wf_d, np2)));
#endif
                surf_z = mad(wf_lin, ray_dir.z, -cam_z);
            }
        }
        float eff_z = (surf_z != -1000.0f) ? surf_z : w_lvl;
        water_depth = max(asfloat(0x38d1b717u), (cam_z - P_rel.z) + eff_z);
    }

    // ------------------------------------------------------------------------
    // 5. Hair Tangent / Macro Normal / Bitangent Basis + Beer-Lambert Extinction
    // ------------------------------------------------------------------------
    uint  y_u       = uint(gb_158.y * 255.0f);
    float scatter_i = float(y_u & 15u);
    float scatter_01    = asfloat(0x3d888889u) * scatter_i;
    float scatter_lut_v = mad(asfloat(0x3cda740eu), scatter_i, 0.5f);

    // Decode hair tangent in Duff/Frisvad branchless ONB around N_geom
    float t_a = asfloat(0x3f3504f3u) * gb_158.x;
    float t_b = sqrt(saturate(mad(-t_a, t_a, 1.0f)));
    bool  bit4 = (((y_u >> 4) & 1u) == 1u);
    bool  bit5 = (((y_u >> 5) & 1u) == 1u);
    bool  bit6 = (((y_u >> 6) & 1u) == 1u);
    float t_u  = bit4 ? t_a : t_b;
    float t_v  = bit4 ? t_b : t_a;
    t_v = bit5 ? -t_v : t_v;
    t_u = bit6 ? -t_u : t_u;

    float onb_sgn = (N_geom.z >= 0.0f) ? 1.0f : -1.0f;
    float onb_inv = rcp(onb_sgn + N_geom.z);
    float k_ny    = tl_mul_zz(onb_inv, N_geom.y);
    float k_nxny  = tl_mul_zz(k_ny, N_geom.x);
    float s_nx    = tl_mul_z(onb_sgn, N_geom.x);
    float s_nx2   = tl_mul_z(s_nx, N_geom.x);
    float b1_x    = mad(s_nx2, onb_inv, -1.0f);
    float b2_y    = mad(k_ny, N_geom.y, -onb_sgn);
    float3 T_hair = float3(
        mad(k_nxny, t_u, tl_mul_z(t_v, b1_x)),
        mad(b2_y,   t_u, (t_v * onb_sgn) * k_nxny),
        mad(t_u, N_geom.y, t_v * s_nx));

    // Decode head/macro normal N_head from gb_158.zw (octahedral)
    float2 oct_h = mad(gb_158.zw, 2.0f, -1.0f);
    float  hz    = (1.0f - abs(oct_h.x)) - abs(oct_h.y);
    float  ht    = saturate(-hz);
    float  hx    = oct_h.x + ((oct_h.x >= 0.0f) ? -ht : ht);
    float  hy    = oct_h.y + ((oct_h.y >= 0.0f) ? -ht : ht);
    float3 N_head = tl_normalize_safe(float3(hx, hy, hz));

    bool   is_mat5 = ((mat_flg & 7u) == 5u);
    float3 N_macro = is_mat5 ? N_geom : N_head;

    // Bitangent B_hair = normalize(cross(T_hair, N_geom))
    float3 B_raw = float3(
        mad(T_hair.y, N_geom.z, -tl_mul_z(T_hair.z, N_geom.y)),
        mad(T_hair.z, N_geom.x, -tl_mul_z(T_hair.x, N_geom.z)),
        mad(T_hair.x, N_geom.y, -tl_mul_z(T_hair.y, N_geom.x)));
    float3 B_hair = tl_normalize_safe(B_raw);

    // Hair IBL F0 / F90
    float f0_quad = (asfloat(0x41ac3006u) * (f0_raw * f0_raw)) * mad(-f0_raw, f0_raw, 2.0f);
    float hair_f0_base = is_water ? asfloat(0x3bbf35bau) : asfloat(0x3d3e4dd8u);
    float hair_ibl_f0  = max(0.5f, saturate(f0_quad)) * hair_f0_base;
    float hair_ibl_f90 = saturate(49.5f * hair_f0_base);

    // World position + underwater extinction RGB
    float3 cam_pos = asfloat(cb_cam.Load4(192u)).xyz;
    float3 P_world = P_rel - cam_pos;

    float3 ext_a   = asfloat(cb_gi.Load4(1840u)).xyz;
    uint   ext_flg = cb_gi.Load(1852u);
    float3 ext_b   = asfloat(cb_gi.Load4(1856u)).xyz;

    float3 ext_a_eff = ext_a;
    float3 ext_b_eff = ext_b;
    if ((ext_flg & 8u) != 0u)
    {
        ByteAddressBuffer cb_ext = rage_raw_srv(ud0, 180u);
        float4 r_outer = asfloat(cb_ext.Load4(0u));
        float4 r_inner = asfloat(cb_ext.Load4(16u));

        float2 uv_in  = float2(tl_mul_z(P_world.x - r_inner.x, rcp(r_inner.z)),
                               mad(-(P_world.y - r_inner.y), rcp(r_inner.w), 1.0f));
        float2 uv_out = float2(tl_mul_z(P_world.x - r_outer.x, rcp(r_outer.z)),
                               mad(-(P_world.y - r_outer.y), rcp(r_outer.w), 1.0f));

        float4 s_in_a  = tl_tex2d(ud0, 116u).SampleLevel(g_tl_s0, uv_in,  0.0f);
        float4 s_out_a = tl_tex2d(ud0, 67u ).SampleLevel(g_tl_s0, uv_out, 0.0f);
        float4 s_in_b  = tl_tex2d(ud0, 156u).SampleLevel(g_tl_s0, uv_in,  0.0f);
        float4 s_out_b = tl_tex2d(ud0, 55u ).SampleLevel(g_tl_s0, uv_out, 0.0f);

        float2 half_in = r_inner.zw * 0.5f;
        float2 edge_d  = saturate(float2(
            tl_mul_z(abs((P_world.x - half_in.x) - r_inner.x), rcp(half_in.x)),
            tl_mul_z(abs((P_world.y - half_in.y) - r_inner.y), rcp(half_in.y))));
        float bt = saturate((max(edge_d.x, edge_d.y) + asfloat(0xbf4ccccdu)) * asfloat(0x40a00001u));
        float bs = (bt * bt) * mad(-2.0f, bt, 3.0f);

        float4 m_a = lerp(s_in_a, s_out_a, bs);
        float4 m_b = lerp(s_in_b, s_out_b, bs);
        ext_a_eff = m_a.rgb * m_a.a;
        ext_b_eff = m_b.rgb * m_b.a;
    }
    if ((ext_flg & 40u) == 40u)
    {
        ext_a_eff *= ext_a;
        ext_b_eff *= ext_b;
    }
    if ((ext_flg & 16u) != 0u)
    {
        float4 ov_a = asfloat(cb_gi.Load4(1792u));
        float3 ov_b = asfloat(cb_gi.Load4(1808u)).xyz;
        ext_a_eff = lerp(ext_a_eff, ov_a.rgb, ov_a.w);
        ext_b_eff = lerp(ext_b_eff, ov_b.rgb, ov_a.w);
    }
    float3 ext_rgb = max(ext_a_eff, ext_b_eff);

    // ------------------------------------------------------------------------
    // 6. View Vectors, Chiang Hair Fresnel/Absorption & Albedo GI LUT
    // ------------------------------------------------------------------------
    float3 V_in = tl_normalize_safe(ray_dir);
    float3 V    = -V_in;

    float sin_theta_o  = mad(V.z, T_hair.z, mad(V.x, T_hair.x, -tl_mul_z(T_hair.y, V_in.y)));
    float sin2_theta_o = sin_theta_o * sin_theta_o;
    float cos2_theta_o = mad(-sin_theta_o, sin_theta_o, 1.0f);
    float inv_cos_theta_o = rsqrt(max(asfloat(0x34000000u), cos2_theta_o));

    float VdotN_geom = mad(V.z, N_geom.z, mad(V.x, N_geom.x, -tl_mul_zz(V_in.y, N_geom.y)));
    float VdotB_hair = mad(V.z, B_hair.z, mad(V.x, B_hair.x, -tl_mul_zz(V_in.y, B_hair.y)));
    float VdotN_macro = mad(V.z, N_macro.z, mad(V.x, N_macro.x, -tl_mul_z(N_macro.y, V_in.y)));

    float cos_phi_o           = clamp(VdotB_hair * inv_cos_theta_o, -1.0f, 1.0f);
    float NdotV_macro_clamped = clamp(VdotN_macro, asfloat(0x38d1b717u), 1.0f);
    float abs_NdotV_geom      = max(asfloat(0x38d1b717u), abs(VdotN_geom));

    // Reflection vector around N_geom (matching Oracle reflect(V_in, N_geom))
    float two_vn = 2.0f * mad(V_in.z, N_geom.z, mad(V_in.x, N_geom.x, tl_mul_zz(V_in.y, N_geom.y)));
#if TL_OPT_SAFE_MATH
    float3 R_vec = mad(-two_vn, N_geom, V_in);
#else
    float inv_ray = rsqrt(dot(ray_dir, ray_dir));
    float3 R_vec = float3(
        mad(inv_ray, ray_dir.x, -tl_mul_z(two_vn, N_geom.x)),
        mad(inv_ray, ray_dir.y, -tl_mul_z(two_vn, N_geom.y)),
        mad(inv_ray, ray_dir.z, -tl_mul_z(two_vn, N_geom.z)));
#endif

    // Hair Fresnel & absorption path length LUT (Tex2D[T(ud0,75)])
    float4 h_lut = tl_tex2d(ud0, 75u).SampleLevel(g_tl_s0, float2(saturate(sin2_theta_o), 0.5f), 0.0f);
    float  F_hair = mad(h_lut.y - h_lut.x, (water_depth > 0.0f) ? 1.0f : 0.0f, h_lut.x);
    float  one_m_F_hair  = 1.0f - F_hair;
    float  one_m_F_hair2 = one_m_F_hair * one_m_F_hair;

    float3 log_a = log2(max(asfloat(0x33d6bf95u), gb_73.rgb));
    float3 sigma = asfloat(0x3d43fe7du) * (log_a * log_a);
    float3 A_rgb = exp2(sigma * (-h_lut.w));

    float3 A_tt       = tl_mul_z3(one_m_F_hair2, A_rgb);
    float3 F_A        = tl_mul_z3(F_hair, A_rgb);
    float3 A_trt      = tl_mul_zz3(F_A, A_tt);
    float3 A_trtp_num = float3(
        (A_trt.x == 0.0f) ? 0.0f : (F_A.x * A_trt.x),
        (A_trt.y == 0.0f) ? 0.0f : (F_A.y * A_trt.y),
        (A_trt.z == 0.0f) ? 0.0f : (F_A.z * A_trt.z));
    float3 A_trtp_den = max(asfloat(0x38d1b717u), mad(-F_hair, A_rgb, 1.0f));
    float3 A_trtp     = A_trtp_num * rcp(A_trtp_den);

    float3 diff_lut_inv_pi = tl_sample_albedo_lut16(tl_tex2d(ud0, 93u), gb_73.rgb);

    // Hair env-map roughness mix & mip factors (base rough, no cb_global@2044)
    float hair_env_mix = mad(rough, asfloat(0x3f0f5c28u), asfloat(0x3eae147bu));
    float hair_env_mip = mad(rough, asfloat(0x3eb33334u), asfloat(0x3f266666u));

    // Interior desaturation factor
    float desat_factor = 0.0f;
    if (has_valid_id)
    {
#if TL_OPT_DEDUP_LOADS
        if (((cached_room_flags >> 2) & 1u) == 1u)
            desat_factor = cached_def492;
#else
        uint rid = tl_lookup_room_id(buf_ent, id16);
        uint rf  = buf_room.Load((rid << 5) + 4u);
        if (((rf >> 2) & 1u) == 1u)
            desat_factor = asfloat(cb_def.Load(492u));
#endif
    }

    // ------------------------------------------------------------------------
    // 7. 16-tap 4x4 Screen-Space Hair Depth Occlusion + Caustics
    // ------------------------------------------------------------------------
    int2 max_px = int2(v68.xy) - 1;
    int  x_m2 = clamp(px_i.x - 2, 0, max_px.x);
    int  x_m1 = clamp(px_i.x - 1, 0, max_px.x);
    int  x_p1 = clamp(px_i.x + 1, 0, max_px.x);
    int  x_p2 = clamp(px_i.x + 2, 0, max_px.x);
    int  y_m2 = clamp(px_i.y - 2, 0, max_px.y);
    int  y_m1 = clamp(px_i.y - 1, 0, max_px.y);
    int  y_p1 = clamp(px_i.y + 1, 0, max_px.y);
    int  y_p2 = clamp(px_i.y + 2, 0, max_px.y);

    const float kW0 = asfloat(0x3e56a461u); // 0.209611431
    const float kW1 = asfloat(0x3ec0d22cu); // 0.376603484
    const float kW2 = asfloat(0x3f2d37e1u); // 0.676633894

    float d_sum = 0.0f;
    d_sum += (raw_d >= t_half_depth.Load(int3(x_m2, y_m2, 0)).x) ? kW0 : 0.0f;
    d_sum += (raw_d >= t_half_depth.Load(int3(x_m1, y_m2, 0)).x) ? kW1 : 0.0f;
    d_sum += (raw_d >= t_half_depth.Load(int3(x_p1, y_m2, 0)).x) ? kW1 : 0.0f;
    d_sum += (raw_d >= t_half_depth.Load(int3(x_p2, y_m2, 0)).x) ? kW0 : 0.0f;

    d_sum += (raw_d >= t_half_depth.Load(int3(x_m2, y_m1, 0)).x) ? kW1 : 0.0f;
    d_sum += (raw_d >= t_half_depth.Load(int3(x_m1, y_m1, 0)).x) ? kW2 : 0.0f;
    d_sum += (raw_d >= t_half_depth.Load(int3(x_p1, y_m1, 0)).x) ? kW2 : 0.0f;
    d_sum += (raw_d >= t_half_depth.Load(int3(x_p2, y_m1, 0)).x) ? kW1 : 0.0f;

    d_sum += (raw_d >= t_half_depth.Load(int3(x_m2, y_p1, 0)).x) ? kW1 : 0.0f;
    d_sum += (raw_d >= t_half_depth.Load(int3(x_m1, y_p1, 0)).x) ? kW2 : 0.0f;
    d_sum += (raw_d >= t_half_depth.Load(int3(x_p1, y_p1, 0)).x) ? kW2 : 0.0f;
    d_sum += (raw_d >= t_half_depth.Load(int3(x_p2, y_p1, 0)).x) ? kW1 : 0.0f;

    d_sum += (raw_d >= t_half_depth.Load(int3(x_m2, y_p2, 0)).x) ? kW0 : 0.0f;
    d_sum += (raw_d >= t_half_depth.Load(int3(x_m1, y_p2, 0)).x) ? kW1 : 0.0f;
    d_sum += (raw_d >= t_half_depth.Load(int3(x_p1, y_p2, 0)).x) ? kW1 : 0.0f;
    d_sum += (raw_d >= t_half_depth.Load(int3(x_p2, y_p2, 0)).x) ? kW0 : 0.0f;

    float hair_ss_occ   = saturate(asfloat(0x3e1c2652u) * d_sum);
    float hair_occ_sqrt = exp2(0.5f * log2(scatter_01 * hair_ss_occ));
    float hair_spec_occ = mad(hair_occ_sqrt, asfloat(0x3fb33334u), asfloat(0x3e99999au));

    float2 caustic_str = asfloat(cb_def.Load2(472u));
    float  ped_mask    = max(ped_flag_f, tl_tex2d(ud0, 160u).Load(int3(px_i, 0)).x);

    float2 caustic_out = float2(0.0f, 0.0f);
    if (caustic_str.x > 0.0f || caustic_str.y > 0.0f)
    {
        float2 g_uv = (px_f + 1.0f) * v68.zw;
        uint4  g_raw = asuint(tl_tex2d(ud1, 9u).GatherRed(g_tl_s0, g_uv, int2(0, 0)));
        const float kInv31 = asfloat(0x3d042108u);
        float4 ch_a = saturate(float4((g_raw >> 6)  & 31u) * kInv31);
        float4 ch_b = saturate(float4((g_raw >> 11) & 31u) * kInv31);

        bool any_a = (ch_a.x > 0.0f) || (ch_a.y > 0.0f) || (ch_a.z > 0.0f) || (ch_a.w > 0.0f);
        bool any_b = (ch_b.x > 0.0f) || (ch_b.y > 0.0f) || (ch_b.z > 0.0f) || (ch_b.w > 0.0f);

#if TL_OPT_SAFE_MATH
        if (any_a || any_b)
        {
            caustic_out = tl_eval_caustics_channel(
                ud0, cb_def, cb_global, cb_gi, t_half_depth,
                px, px_f, v68.xy, lin_z, near_p, far_minus_near, near_times_far,
                caustic_str, P_world, N_macro, g_raw, ch_a, ch_b, true);
        }
#else
        if (any_a)
        {
            caustic_out = tl_eval_caustics_channel(
                ud0, cb_def, cb_global, cb_gi, t_half_depth,
                px, px_f, v68.xy, lin_z, near_p, far_minus_near, near_times_far,
                caustic_str, P_world, N_macro, g_raw, ch_a, ch_b, true);
        }
        else if (any_b)
        {
            caustic_out = tl_eval_caustics_channel(
                ud0, cb_def, cb_global, cb_gi, t_half_depth,
                px, px_f, v68.xy, lin_z, near_p, far_minus_near, near_times_far,
                caustic_str, P_world, N_macro, g_raw, ch_a, ch_b, true);
        }
#endif
    }

    TlBrdfAccum acc;
    acc.diff     = float3(0.0f, 0.0f, 0.0f);
    acc.spec     = float3(0.0f, 0.0f, 0.0f);
    acc.aux_diff = float3(0.0f, 0.0f, 0.0f);

    if (caustic_out.x > 0.0f)
    {
        float c_u = exp2(0.25f * log2(P_world.z * asfloat(0x3903126fu)));
        float3 c_lut = tl_tex1d(ud0, 153u).SampleLevel(g_tl_s0, c_u, 0.0f).rgb;
        float sun_scale = asfloat(rage_raw_srv(ud0, 29u).Load(84u));
        float3 sun_dir = asfloat(cb_sun.Load4(272u)).xyz;
        float3 sun_col = asfloat(cb_sun.Load4(300u)).xyz * sun_scale;

        float sz_flip = -sun_dir.z;
        float ndl = saturate(mad(-sz_flip, N_macro.z, mad(-sun_dir.x, N_macro.x, -sun_dir.y * N_macro.y)));
        float omz = 1.0f - abs(sz_flip);
        float omz2 = omz * omz;
        float fres = mad(0.980000019f * omz, omz2 * omz2, 0.0199999996f);
        float c_fac = (caustic_out.x * asfloat(0x3ea2f983u)) * ndl * fres;
        acc.diff = mad(sun_col * c_lut, c_fac, acc.diff);
    }

    // ------------------------------------------------------------------------
    // 8. Tiled Local Light Loop (Tex3D[T(ud1,10)], Dual-Scattering Hair BRDF)
    // ------------------------------------------------------------------------
    Texture3D<float4> t_tile_grid = tl_tex3d(ud1, 10u);
    uint2 tile_xy  = uint2(px_center * 0.125f);
    uint  tile_hdr = asuint(t_tile_grid.Load(int4(int2(tile_xy), 0, 0)).x);

    if (tile_hdr != 0xFFFFFFFFu)
    {
        uint min_word = WaveActiveMin(tile_hdr & 0xFFFFu);
        uint max_word = WaveActiveMax(tile_hdr >> 16);

        if (min_word <= max_word)
        {
            // Hair multiple-scattering energy LUT (Tex3D[T(ud0,78)]) — 1x per channel outside loop
            Texture3D<float4> t_hair_ms = tl_tex3d(ud0, 78u);
            float3 ms_lut_rgb = float3(
                t_hair_ms.SampleLevel(g_tl_s0, float3(gb_73.r, scatter_lut_v, rough), 0.0f).x,
                t_hair_ms.SampleLevel(g_tl_s0, float3(gb_73.g, scatter_lut_v, rough), 0.0f).x,
                t_hair_ms.SampleLevel(g_tl_s0, float3(gb_73.b, scatter_lut_v, rough), 0.0f).x);

            // Pre-bind loop-invariant descriptors
            ByteAddressBuffer buf_hair_sh   = rage_raw_srv(ud0, 0u);
            ByteAddressBuffer buf_spot_near = rage_raw_srv(ud0, 10u);
            ByteAddressBuffer buf_light_col = rage_raw_srv(ud0, 30u);
            ByteAddressBuffer buf_sh_off    = rage_raw_srv(ud1, 3u);
            Texture2D<float4> t_sh_coarse   = tl_tex2d(ud0, 121u);
            Texture2D<float4> t_sh_fine     = tl_tex2d(ud0, 145u);
            Texture3D<float4> t_hair_m_lut  = tl_tex3d(ud0, 107u);
            Texture3D<float4> t_hair_n_lut  = tl_tex3d(ud0, 59u);
#if TL_OPT_DEDUP_LOADS
            uint sh_pack_flag_inv = cb_def.Load(136u);
            uint sh_stride_inv    = cb_def.Load(80u);
#endif

            bool   is_ped_mat    = ((mat_flg & 3u) == 1u);
            bool   is_char_hair  = (((mat_flg >> 6) & 1u) == 1u);
            float  v_theta_o     = saturate(mad(sin_theta_o, 0.5f, 0.5f));
            float  u59           = saturate(abs(sin2_theta_o) * abs(sin_theta_o));
            float  w59           = saturate(mad(cos_phi_o, 0.5f, 0.5f));
            float3 s_tt          = A_tt * scatter_lut_v;
            float3 s_tt2         = s_tt * s_tt;
            float3 aux_albedo    = diff_lut_inv_pi * one_m_F_hair;
            float3 inv_albedo    = rcp(max(asfloat(0x358637bdu), gb_73.rgb));
            float  vn_b_len2     = mad(VdotB_hair, VdotB_hair, VdotN_geom * VdotN_geom);

            for (uint word = min_word; word <= max_word; ++word)
            {
                uint w_uni     = WaveReadLaneFirst(word);
                uint tile_mask = asuint(t_tile_grid.Load(int4(int2(tile_xy), int(w_uni + 1u), 0)).x);
                uint wave_mask = WaveActiveBitOr(tile_mask);

                while (wave_mask != 0u)
                {
                    uint wm_uni   = WaveReadLaneFirst(wave_mask);
                    uint bit      = firstbitlow(wm_uni);
                    uint bit_mask = 1u << (bit & 31u);
                    wave_mask = wm_uni ^ bit_mask;

                    if ((tile_mask & bit_mask) == 0u)
                        continue;

                    uint light_idx = (w_uni << 5) + bit;
                    uint lb        = light_idx << 9;

                    uint4 l_hdr64 = buf_lgt.Load4(lb + 64u);
                    float l_rough_boost = float(l_hdr64.w >> 24) * asfloat(0x3b808081u);
                    float l_rough  = rough;
                    float l_rough2 = rough2;
                    if (l_rough_boost > 0.0f)
                    {
                        l_rough  = mad(l_rough_boost, smooth, rough);
                        l_rough2 = max(asfloat(0x3a83126fu), l_rough * l_rough);
                    }

                    uint4 l_pos_u = buf_lgt.Load4(lb + 0u);
                    uint4 l_d16   = buf_lgt.Load4(lb + 16u);
                    uint4 l_d32   = buf_lgt.Load4(lb + 32u);

                    float3 l_pos        = asfloat(l_pos_u.xyz);
                    float  l_inv_r2_f16 = f16tof32(l_pos_u.w);

                    float3 raw_dir = float3(f16tof32(l_d16.y), f16tof32(l_d16.y >> 16), f16tof32(l_d16.z));
                    float3 raw_tan = float3(f16tof32(l_d32.x), f16tof32(l_d32.x >> 16), f16tof32(l_d32.y));
                    float3 l_dir   = tl_normalize_safe(raw_dir);
                    float3 l_tan   = tl_normalize_safe(raw_tan);
                    float3 l_bitan = cross(l_dir, l_tan);

                    float  l_radius = f16tof32(l_d32.w);
                    float  l_length = f16tof32(l_d32.w >> 16);
                    uint   l_flags  = l_d16.z;
                    uint   l_type   = l_flags >> 30;
                    bool   flag_no_nonped = ((l_flags & 0x20000u) == 0u);

                    float3 to_light = l_pos - P_rel;
                    float  dist2    = dot(to_light, to_light);
                    float  inv_dist = rsqrt(dist2);
                    float  dist     = sqrt(dist2);
                    float3 L_center = float3(
                        (to_light.x == 0.0f) ? 0.0f : (to_light.x * inv_dist),
                        (to_light.y == 0.0f) ? 0.0f : (to_light.y * inv_dist),
                        (to_light.z == 0.0f) ? 0.0f : (to_light.z * inv_dist));

                    // ---- Visibility / ped-flag / interior-fade / clip-plane gating ----
                    float vis = 0.0f;
                    bool skip_vis = (!is_ped_mat && !flag_no_nonped);
                    if (!skip_vis)
                    {
#if TL_OPT_LIGHT_CACHE
                        uint lf24 = l_flags;
#else
                        uint lf24 = buf_lgt.Load(lb + 24u);
#endif
                        bool ped_excl = (((lf24 >> 26) & 1u) == 1u);
                        bool culled   = is_ped_mat ? ped_excl : (!flag_no_nonped);
                        if (!culled)
                        {
                            vis = 1.0f;
                            if (!no_int_fade)
                            {
#if !TL_OPT_LIGHT_CACHE
                                lf24 = buf_lgt.Load(lb + 24u);
#endif
                                if (((lf24 >> 22) & 1u) == 1u)
                                    vis = int_fade;
                                if (((lf24 >> 23) & 1u) == 1u)
                                    vis = 1.0f - int_fade;
                            }
#if !TL_OPT_LIGHT_CACHE
                            lf24 = buf_lgt.Load(lb + 24u);
#endif
                            if (((lf24 >> 20) & 1u) == 1u)
                                vis *= ped_mask;
                            if (((lf24 >> 21) & 1u) == 1u)
                                vis *= (1.0f - ped_mask);

                            if ((lf24 & 0x1000000u) != 0u)
                            {
                                uint clip_word = buf_lgt.Load(lb + 60u);
                                uint n_clips   = clip_word >> 24;
                                float clip_acc = 1.0f;
                                for (uint ci = 0u; ci < n_clips; ++ci)
                                {
                                    float4 pl = asfloat(buf_lgt.Load4(lb + 160u + (ci << 5)));
                                    float d_pl = saturate(dot(-to_light, pl.xyz) + pl.w);
                                    clip_acc *= (d_pl * d_pl);
                                }
#if !TL_OPT_LIGHT_CACHE
                                lf24 = buf_lgt.Load(lb + 24u);
#endif
                                if (((lf24 >> 27) & 1u) == 1u)
                                    clip_acc = 1.0f - clip_acc;
                                vis *= clip_acc;
                            }
                        }
                    }

                    if (vis == 0.0f)
                        continue;

                    // ---- Shadow mask + Hair deep-opacity distance term (Raw[T(ud0,0)]) ----
                    uint4 l_d80   = buf_lgt.Load4(lb + 80u);
                    uint  sh_slot = l_d80.y & 511u;
#if TL_OPT_LIGHT_CACHE
                    uint  hair_sh_idx = (l_d16.x >> 9) & 511u;
#else
                    uint  hair_sh_idx = (buf_lgt.Load(lb + 16u) >> 9) & 511u;
#endif
                    float sh_val = 1.0f;
                    if (sh_slot != 511u)
                    {
#if TL_OPT_DEDUP_LOADS
                        sh_val = tl_eval_shadow_mask(cb_def, buf_sh_off, t_sh_coarse, t_sh_fine,
                                                     sh_slot, px_i, sh_pack_flag_inv, sh_stride_inv);
#else
                        uint pf = cb_def.Load(136u);
                        sh_val = tl_eval_shadow_mask(cb_def, buf_sh_off, t_sh_coarse, t_sh_fine,
                                                     sh_slot, px_i, pf, 0u);
#endif
                    }

                    uint2 l_d96  = buf_lgt.Load2(lb + 96u);
                    float sh_str = float(l_d96.x >> 24) * asfloat(0x3b808081u);

                    uint  hair_sh_active = 0u;
                    float hair_sh_dist   = 1.0f;
                    if (hair_sh_idx != 511u)
                    {
                        uint h_off = hair_sh_idx * 136u;
                        uint h_flag = 1u;
                        float h_bias = 0.0f;
                        if (is_char_hair)
                        {
                            h_flag = (buf_hair_sh.Load(h_off) >> 3) & 1u;
                            h_bias = 1.0f - asfloat(buf_hair_sh.Load(h_off + 104u));
                        }
                        hair_sh_dist   = h_bias + asfloat(buf_hair_sh.Load(h_off + 108u)) * dist;
                        hair_sh_active = (sh_str >= 0.5f) ? h_flag : 0u;
                    }

                    float vis_sh = mad(sh_str, sh_val - 1.0f, 1.0f) * vis;
                    if (vis_sh == 0.0f)
                        continue;

                    // ---- Fetch remaining light parameters ----
                    uint4 l_d48  = buf_lgt.Load4(lb + 48u);
                    uint4 l_d112 = buf_lgt.Load4(lb + 112u);

                    float  l_rad2     = l_radius * l_radius;
                    float  dot_to_dir = dot(to_light, l_dir);
                    float2 rect_inv_sz = float2(f16tof32(l_d80.x), f16tof32(l_d80.x >> 16));
                    float  l_intensity = asfloat(l_d80.z);

                    bool  no_deep_sh = ((l_flags & 0x10000000u) != 0u);
                    float hair_depth_val = (1.0f - sh_str) + (no_deep_sh ? 1.0f : hair_sh_dist);

                    uint proj_handle = l_d48.x & 0xFFFFFFu;
                    uint env_handle  = l_hdr64.w & 0xFFFFFFu;
                    bool has_proj = (proj_handle != 0u);
                    bool has_env  = (env_handle != 0u);

                    float  dist_fade_bias  = asfloat(l_d48.z);
                    float  dist_fade_slope = f16tof32(l_d48.w);
                    float  max_mip         = float((l_d16.x >> 18) & 15u);
                    float  env_mip_spec    = max_mip * hair_env_mip;
                    float2 env_uv_scale    = float2(f16tof32(l_d112.y), f16tof32(l_d112.y >> 16));
                    float2 env_uv_bias     = float2(f16tof32(l_d112.z), f16tof32(l_d112.z >> 16));

                    float NdotL_center = dot(N_macro, L_center);

                    float  out_dist2      = dist2;
                    float3 L_diff         = L_center;
                    float3 L_spec         = L_center;
                    float  inv_spec_dist  = 1.0f;
                    float  atten_diff     = 0.0f;
                    float  atten_diff_vis = 0.0f;
                    float  atten_spec     = 0.0f;
                    float3 proj_col       = float3(1.0f, 1.0f, 1.0f);
                    float3 env_spec_col   = float3(1.0f, 1.0f, 1.0f);
                    float3 env_diff_col   = float3(1.0f, 1.0f, 1.0f);

                    // ========================================================
                    // Light Type Dispatch: 0=Sphere, 1=Spot, 2=Capsule, 3=Rect
                    // ========================================================
                    if (l_type == 1u)
                    {
                        // ---- TYPE 1: SPOT / DISK LIGHT ----
                        float spot_off = float(l_hdr64.x >> 24) * asfloat(0x3b808081u);
                        float3 pos_off = l_pos + l_dir * spot_off;
                        float3 to_l_off = pos_off - P_rel;
                        float  d2_off = dot(to_l_off, to_l_off);
                        float  inv_d_off = rsqrt(d2_off);
                        float  d_along_off = dot(l_dir, to_l_off);
                        float  neg_dot_dir = -dot_to_dir;

                        float  near_clip = asfloat(buf_spot_near.Load(light_idx << 3));
                        float  near_pass = (neg_dot_dir <= near_clip) ? 1.0f : 0.0f;

                        float3 perp_vec = mad(-l_dir, neg_dot_dir, -to_light);
                        float  perp_len = sqrt(dot(perp_vec, perp_vec));

                        float  sin_max = f16tof32(l_hdr64.y);
                        float  sin_min = f16tof32(l_hdr64.y >> 16);
                        float  vol_s   = f16tof32(l_d80.w);
                        float  vol_b   = f16tof32(l_d80.w >> 16);
                        float  cone_s  = f16tof32(l_d16.w);
                        float  cone_b  = f16tof32(l_d16.w >> 16);

                        float  r_ratio = (l_rad2 == 0.0f) ? 0.0f : (l_rad2 * rcp(l_rad2 + d2_off));
                        float  lut_v   = sqrt(saturate(mad(rsqrt(r_ratio), asfloat(0x3c257eb5u), asfloat(0xbc257eb5u))));
                        float  sq_ndl  = sqrt(abs(NdotL_center));
                        float  lut_u   = mad((NdotL_center < 0.0f) ? -sq_ndl : sq_ndl, 0.5f, 0.5f);
                        float  horizon_vis = t_sphere_lut.SampleLevel(g_tl_s0, float2(lut_u, lut_v), 0.0f).x;

                        float  RdotD   = saturate(dot(l_dir, R_vec));
                        float3 R_adj   = R_vec - l_dir * (RdotD + asfloat(0x3a83126fu));
                        float  t_plane = (d_along_off == 0.0f) ? 0.0f : (d_along_off * rcp(dot(l_dir, R_adj)));
                        float3 p_hit   = mad(R_adj, t_plane, -to_l_off);
                        float  disk_k  = saturate((l_radius == 0.0f) ? 0.0f : (l_radius * rsqrt(dot(p_hit, p_hit))));
                        float3 rep_v   = mad(disk_k, p_hit, to_l_off);
                        float  rep_inv = rsqrt(dot(rep_v, rep_v) + asfloat(0x358637bdu));

                        float  w_rng = saturate(mad(-l_inv_r2_f16 * dist2, l_inv_r2_f16 * dist2, 1.0f));
                        float  w_df  = saturate(mad(dist_fade_slope, dist2, dist_fade_bias));
                        float  cos_a = saturate(dot(-l_dir, L_center));
                        float  c_t   = saturate(mad(cos_a, cone_s, cone_b));
                        float  c_t2  = c_t * c_t;
                        float  cone_w = c_t * mad(c_t2 * c_t2, mad(-c_t, c_t, mad(-c_t, c_t, 3.0f)), mad(c_t, -c_t, c_t));

                        float  v_t       = saturate(max(0.0f, neg_dot_dir - vol_b) * vol_s);
                        float  pen_w     = mad((sin_max - sin_min) * (v_t * v_t), mad(v_t, -2.0f, 3.0f), sin_min);
                        float  p_t       = saturate(pen_w * perp_len);
                        float  pen_atten = mad(-(p_t * p_t), mad(p_t, -2.0f, 3.0f), 1.0f);

                        float  a_base  = (((w_rng * w_rng) * (near_pass * vis_sh)) * w_df) * cone_w * pen_atten;
                        atten_diff     = (l_intensity == 0.0f) ? 0.0f : (l_intensity * r_ratio) * a_base;
                        atten_diff_vis = atten_diff * horizon_vis;
                        atten_spec     = (rep_inv * rep_inv) * a_base;
                        inv_spec_dist  = rep_inv;
                        L_spec = rep_v * rep_inv;
                        L_diff = float3(
                            (to_l_off.x == 0.0f) ? 0.0f : (to_l_off.x * inv_d_off),
                            (to_l_off.y == 0.0f) ? 0.0f : (to_l_off.y * inv_d_off),
                            (to_l_off.z == 0.0f) ? 0.0f : (to_l_off.z * inv_d_off));

                        if (has_proj)
                        {
                            float2 sp_s = float2(f16tof32(l_d32.z), f16tof32(l_d32.z >> 16));
                            float2 uv_s = float2(f16tof32(l_d112.x), f16tof32(l_d112.x >> 16));
                            float  inv_pz = rcp(dot(l_dir, L_center) * sp_s.y);
                            float  px_u = dot(l_bitan, L_center) * sp_s.x;
                            float  px_v = dot(l_tan,   L_center) * sp_s.x;
                            float2 gobo_uv = float2(
                                mad(0.5f * uv_s.x, (px_u == 0.0f) ? 0.0f : (px_u * inv_pz), 0.5f),
                                mad(-0.5f * uv_s.y, (px_v == 0.0f) ? 0.0f : (px_v * inv_pz), 0.5f));
                            uint ph = WaveReadLaneFirst(proj_handle);
                            proj_col = tl_bindless_tex2d(ph).SampleLevel(g_tl_s3, gobo_uv, 0.0f).rgb;
                        }
                        if (has_env)
                        {
                            float  dz_off = neg_dot_dir - spot_off;
                            float  inv_z1 = rcp(1.0f + dz_off);
                            float  emip_d = max_mip * saturate(dz_off * rect_inv_sz.x);
                            float2 e_uv_d = float2(
                                mad(dot(-to_l_off, l_bitan) * env_uv_scale.x, inv_z1, env_uv_bias.x),
                                mad(-dot(-to_l_off, l_tan)  * env_uv_scale.y, inv_z1, env_uv_bias.y));
                            float2 e_uv_s = float2(
                                mad(dot(p_hit, l_bitan), env_uv_scale.x, env_uv_bias.x),
                                mad(-dot(p_hit, l_tan),  env_uv_scale.y, env_uv_bias.y));
                            uint eh = WaveReadLaneFirst(env_handle);
                            Texture2D<float4> t_env = tl_bindless_tex2d(eh);
                            env_diff_col = t_env.SampleLevel(g_tl_s1, e_uv_d, emip_d).rgb;
                            env_spec_col = t_env.SampleLevel(g_tl_s1, e_uv_s, env_mip_spec).rgb;
                        }
                    }
                    else if (l_type == 0u)
                    {
                        // ---- TYPE 0: SPHERE / POINT LIGHT ----
                        float r_ratio = (l_rad2 == 0.0f) ? 0.0f : (l_rad2 * rcp(dist2));
                        float lut_v   = sqrt(saturate(mad(rsqrt(r_ratio), asfloat(0x3c257eb5u), asfloat(0xbc257eb5u))));
                        float sq_ndl  = sqrt(abs(NdotL_center));
                        float lut_u   = mad((NdotL_center < 0.0f) ? -sq_ndl : sq_ndl, 0.5f, 0.5f);
                        float horizon_vis = t_sphere_lut.SampleLevel(g_tl_s0, float2(lut_u, lut_v), 0.0f).x;

                        float  RdotL    = dot(to_light, R_vec);
                        float3 c_to_ray = mad(RdotL, R_vec, -to_light);
                        float  sp_k     = saturate((l_radius == 0.0f) ? 0.0f : (rsqrt(dot(c_to_ray, c_to_ray)) * l_radius));
                        float3 rep_v    = mad(sp_k, c_to_ray, to_light);
                        float  rep_inv  = rsqrt(dot(rep_v, rep_v));

                        float w_rng  = saturate(mad(-l_inv_r2_f16 * dist2, l_inv_r2_f16 * dist2, 1.0f));
                        float w_df   = saturate(mad(dist_fade_slope, dist2, dist_fade_bias));
                        float a_base = ((w_rng * w_rng) * vis_sh) * w_df;
                        atten_diff     = (l_intensity == 0.0f) ? 0.0f : (l_intensity * r_ratio) * a_base;
                        atten_diff_vis = atten_diff * horizon_vis;
                        atten_spec     = (a_base == 0.0f) ? 0.0f : ((rep_inv * rep_inv) * a_base);
                        inv_spec_dist  = rep_inv;
                        L_spec = float3(
                            (rep_v.x == 0.0f) ? 0.0f : (rep_v.x * rep_inv),
                            (rep_v.y == 0.0f) ? 0.0f : (rep_v.y * rep_inv),
                            (rep_v.z == 0.0f) ? 0.0f : (rep_v.z * rep_inv));

                        float3 cube_d = float3(dot(l_bitan, L_center), -dot(l_tan, L_center), dot(l_dir, L_center));
                        if (has_proj)
                        {
                            uint ph = WaveReadLaneFirst(proj_handle);
                            proj_col = tl_bindless_texcube(ph).SampleLevel(g_tl_s0, cube_d, 0.0f).rgb;
                        }
                        if (has_env)
                        {
                            uint eh = WaveReadLaneFirst(env_handle);
                            TextureCube<float4> t_ecube = tl_bindless_texcube(eh);
                            env_diff_col = t_ecube.SampleLevel(g_tl_s2, cube_d, 40.0f * l_radius).rgb;
                            float3 d_blend = lerp(L_spec, L_center, l_rough);
                            float  b_dot   = dot(d_blend, to_light);
                            float  t_sph   = b_dot - sqrt(mad(b_dot, b_dot, l_rad2 - dist2));
                            float3 hit_v   = mad(t_sph, d_blend, -to_light);
                            float3 hit_local = float3(-dot(l_bitan, hit_v), dot(l_tan, hit_v), -dot(l_dir, hit_v));
                            float3 re_dir  = tl_reproject_cube_dir(hit_local);
                            env_spec_col   = t_ecube.SampleLevel(g_tl_s2, re_dir, env_mip_spec).rgb;
                        }
                    }
                    else if (l_type == 2u)
                    {
                        // ---- TYPE 2: CAPSULE / TUBE LIGHT ----
                        float3 seg_vec   = l_dir * l_length;
                        float3 p0        = l_pos - seg_vec * 0.5f;
                        float3 p0_to_p   = P_rel - p0;
                        float  t_diff    = saturate(tl_mul_z(dot(seg_vec, p0_to_p), rcp(dot(seg_vec, seg_vec))));
                        float3 p_closest = mad(t_diff, seg_vec, p0);
                        float3 to_c      = p_closest - P_rel;
                        float  d2_c      = dot(to_c, to_c);
                        float  inv_dc    = rsqrt(d2_c);
                        float3 L_cap     = float3(
                            (to_c.x == 0.0f) ? 0.0f : (to_c.x * inv_dc),
                            (to_c.y == 0.0f) ? 0.0f : (to_c.y * inv_dc),
                            (to_c.z == 0.0f) ? 0.0f : (to_c.z * inv_dc));

                        float r_ratio = (l_rad2 == 0.0f) ? 0.0f : (l_rad2 * rcp(d2_c));
                        float ndl_c   = dot(N_macro, L_cap);
                        float lut_v   = sqrt(saturate(mad(rsqrt(r_ratio), asfloat(0x3c257eb5u), asfloat(0xbc257eb5u))));
                        float sq_ndl  = sqrt(abs(ndl_c));
                        float lut_u   = mad((ndl_c < 0.0f) ? -sq_ndl : sq_ndl, 0.5f, 0.5f);
                        float horizon_vis = t_sphere_lut.SampleLevel(g_tl_s0, float2(lut_u, lut_v), 0.0f).x;

                        float3 R_cap      = lerp(R_vec, L_cap, l_rough2 * l_rough2);
                        float3 p0_rel     = p0 - P_rel;
                        float  SdR        = dot(seg_vec, R_cap);
                        float  SdP        = dot(seg_vec, p0_rel);
                        float  RdP        = dot(R_cap, p0_rel);
                        float  t_spec     = saturate(tl_mul_z(mad(SdR, RdP, -SdP), rcp(mad(-SdR, SdR, l_length * l_length))));
                        float3 p_seg_spec = mad(seg_vec, t_spec, p0_rel);
                        float3 c_to_ray   = mad(dot(p_seg_spec, R_cap), R_cap, -p_seg_spec);
                        float  sp_k       = saturate(rsqrt(dot(c_to_ray, c_to_ray) + asfloat(0x38d1b717u)) * l_radius);
                        float3 sp_off     = sp_k * c_to_ray;
                        float3 rep_v      = p_seg_spec + sp_off;
                        float  rep_inv    = rsqrt(dot(rep_v, rep_v) + asfloat(0x38d1b717u));

                        float w_rng  = saturate(mad(-l_inv_r2_f16 * d2_c, l_inv_r2_f16 * d2_c, 1.0f));
                        float w_df   = saturate(mad(dist_fade_slope, d2_c, dist_fade_bias));
                        float a_base = ((w_rng * w_rng) * vis_sh) * w_df;
                        atten_diff     = (l_intensity == 0.0f) ? 0.0f : (l_intensity * r_ratio) * a_base;
                        atten_diff_vis = atten_diff * horizon_vis;
                        atten_spec     = (rep_inv * rep_inv) * a_base;
                        inv_spec_dist  = rep_inv;
                        out_dist2      = d2_c;
                        L_diff         = L_cap;
                        L_spec         = rep_v * rep_inv;

                        float  cap_bias = float(l_d48.x >> 24) * asfloat(0x3b808081u);
                        float3 cube_v   = mad(cap_bias, l_pos - p_closest, to_c);
                        float3 cube_d   = float3(dot(l_bitan, cube_v), -dot(l_tan, cube_v), dot(l_dir, cube_v));
                        if (has_proj)
                        {
                            uint ph = WaveReadLaneFirst(proj_handle);
                            proj_col = tl_bindless_texcube(ph).SampleLevel(g_tl_s0, cube_d, 0.0f).rgb;
                        }
                        if (has_env)
                        {
                            uint eh = WaveReadLaneFirst(env_handle);
                            TextureCube<float4> t_ecube = tl_bindless_texcube(eh);
                            env_diff_col = t_ecube.SampleLevel(g_tl_s2, cube_d, 40.0f * l_radius).rgb;
                            float3 d_blend = mad(-sp_off, l_rough, rep_v) * rep_inv;
                            float  b_dot   = dot(d_blend, p_seg_spec);
                            float  t_sph   = b_dot - sqrt(mad(b_dot, b_dot, l_rad2 - dot(p_seg_spec, p_seg_spec)));
                            float3 hit_v   = mad(t_sph, d_blend, P_rel - l_pos);
                            float3 hit_local = float3(-dot(l_bitan, hit_v), dot(l_tan, hit_v), -dot(l_dir, hit_v));
                            float3 re_dir  = tl_reproject_cube_dir(hit_local);
                            env_spec_col   = t_ecube.SampleLevel(g_tl_s2, re_dir, env_mip_spec).rgb;
                        }
                    }
                    else
                    {
                        // ---- TYPE 3: RECTANGULAR AREA LIGHT ----
                        if (dot_to_dir < 0.0f)
                        {
                            float3 p_from_l = -to_light;
                            float  lx = dot(p_from_l, l_tan);
                            float  ly = dot(p_from_l, l_bitan);

                            float  cl_x = (lx >= 0.0f) ? l_radius : -l_radius;
                            float  cl_y = (ly >= 0.0f) ? l_length : -l_length;
                            float3 ex_n = tl_normalize_safe(mad(-cl_x, l_tan,   mad(-ly, l_bitan, p_from_l)));
                            float3 ey_n = tl_normalize_safe(mad(-cl_y, l_bitan, mad(-lx, l_tan,   p_from_l)));
                            float  cos_x = dot(ex_n, l_tan);
                            float  cos_y = dot(ey_n, l_bitan);
                            cos_x = (lx >= 0.0f) ? -cos_x : cos_x;
                            cos_y = (ly >= 0.0f) ? -cos_y : cos_y;

                            float2 bd_x = float2(f16tof32(l_d16.w), f16tof32(l_d16.w >> 16));
                            float2 bd_y = float2(f16tof32(l_d32.z), f16tof32(l_d32.z >> 16));
                            float  tx   = saturate(mad(cos_x, bd_x.x, bd_x.y));
                            float  ty   = saturate(mad(cos_y, bd_y.x, bd_y.y));
                            float  w_rng = saturate(mad(-l_inv_r2_f16 * dist2, l_inv_r2_f16 * dist2, 1.0f));
                            float  w_df  = saturate(mad(dist_fade_slope, dist2, dist_fade_bias));
                            float  sm_xy = (w_rng * tx * ty) * (w_rng * tx * ty) * mad(-2.0f, tx, 3.0f) * mad(ty, -2.0f, 3.0f);
                            float  a_base = (w_df * vis_sh) * sm_xy;

                            float3 rx_v = l_tan * l_radius;
                            float3 ry_v = l_bitan * l_length;
                            float3 c0 = tl_normalize_safe(to_light + rx_v + ry_v);
                            float3 c1 = tl_normalize_safe(to_light + (rx_v - ry_v));
                            float3 c2 = tl_normalize_safe(to_light - (rx_v - ry_v));
                            float3 c3 = tl_normalize_safe(to_light - rx_v - ry_v);

                            float3 n01 = tl_normalize_safe(cross(c0, c1));
                            float3 n13 = tl_normalize_safe(cross(c1, c3));
                            float3 n32 = tl_normalize_safe(cross(c3, c2));
                            float3 n20 = tl_normalize_safe(cross(c2, c0));

                            float omega = max(0.0f,
                                (tl_acos_poly(dot(n13, n01)) - asfloat(0x40c90fdbu)) +
                                tl_acos_poly(dot(n01, n20)) +
                                tl_acos_poly(dot(n20, n32)) +
                                tl_acos_poly(dot(n32, n13)));

                            float ndl_avg = mad(4.0f, saturate(NdotL_center),
                                saturate(dot(N_macro, c0)) + saturate(dot(N_macro, c1)) +
                                saturate(dot(N_macro, c2)) + saturate(dot(N_macro, c3)));
                            atten_diff     = (l_intensity * a_base) * omega;
                            atten_diff_vis = (atten_diff * asfloat(0x3d22f983u)) * ndl_avg;

                            float  RdotD = saturate(dot(l_dir, R_vec));
                            float3 R_adj = R_vec - l_dir * (RdotD + asfloat(0x3a83126fu));
                            float  t_pl  = dot_to_dir * rcp(dot(l_dir, R_adj));
                            float3 p_hit = mad(R_adj, t_pl, p_from_l);
                            float  hx_r  = clamp(dot(p_hit, l_tan),   -l_radius, l_radius);
                            float  hy_r  = clamp(dot(p_hit, l_bitan), -l_length, l_length);
                            float3 rep_v = mad(l_bitan, hy_r, mad(l_tan, hx_r, to_light));
                            float  rep_inv = rsqrt(dot(rep_v, rep_v) + asfloat(0x358637bdu));
                            L_spec = rep_v * rep_inv;
                            inv_spec_dist = rep_inv;
                            atten_spec = ((rep_inv * rep_inv) * a_base) * saturate(-dot(l_dir, L_spec));

                            if (has_proj)
                            {
                                float2 uv_s = float2(f16tof32(l_d112.x), f16tof32(l_d112.x >> 16));
                                float  inv_1md = 0.5f * rcp(1.0f - dot_to_dir);
                                float2 p_uv = float2(
                                    mad(uv_s.x * (rect_inv_sz.y * ly), inv_1md, 0.5f),
                                    mad(-(uv_s.y * (rect_inv_sz.x * lx)), inv_1md, 0.5f));
                                uint ph = WaveReadLaneFirst(proj_handle);
                                proj_col = tl_bindless_tex2d(ph).SampleLevel(g_tl_s0, p_uv, 0.0f).rgb;
                            }
                            if (has_env)
                            {
                                float inv_1md = rcp(1.0f - dot_to_dir);
                                float emip_d  = max_mip * saturate((-0.5f * dot_to_dir) * (rect_inv_sz.x + rect_inv_sz.y));
                                float2 e_uv_d = float2(
                                    mad(env_uv_scale.x * ly, inv_1md, env_uv_bias.x),
                                    mad(-(env_uv_scale.y * lx), inv_1md, env_uv_bias.y));
                                float2 e_uv_s = float2(
                                    mad(hy_r, env_uv_scale.x, env_uv_bias.x),
                                    mad(-hx_r, env_uv_scale.y, env_uv_bias.y));
                                uint eh = WaveReadLaneFirst(env_handle);
                                Texture2D<float4> t_env = tl_bindless_tex2d(eh);
                                env_diff_col = t_env.SampleLevel(g_tl_s1, e_uv_d, emip_d).rgb;
                                env_spec_col = t_env.SampleLevel(g_tl_s1, e_uv_s, env_mip_spec).rgb;
                            }
                        }
                    }

                    // ========================================================
                    // Light Color, Tint, Underwater Extinction & Env Mod
                    // ========================================================
                    uint   col_idx = l_d16.x & 511u;
                    float4 lc_raw  = asfloat(buf_light_col.Load4(col_idx << 4));
                    float3 l_col   = lc_raw.rgb * lc_raw.a;
                    float  ind_scale      = f16tof32((l_hdr64.z << 5) & 0x7FE0u);
                    float  area_norm_base = f16tof32(l_hdr64.z >> 16);

                    if (has_proj)
                    {
                        uint tint24 = l_hdr64.x & 0xFFFFFFu;
                        float3 pc = proj_col;
                        if (tint24 != 0u)
                        {
                            float3 tint_rgb = float3(
                                float(tint24 & 255u),
                                float((tint24 >> 8) & 255u),
                                float(tint24 >> 16)) * asfloat(0x3b808081u);
                            pc = saturate(tint_rgb + (1.0f - pc.g)) * pc.r;
                        }
                        float fade_t = saturate(mad(f16tof32(l_d48.y), out_dist2, asfloat(l_d96.y)));
                        pc = lerp(pc, float3(1.0f, 1.0f, 1.0f), fade_t);
                        l_col *= pc;
                        ind_scale = (ind_scale * asfloat(0x3eaaaaabu)) * (pc.r + pc.g + pc.b);
                    }

                    if ((l_flags & 0x40000u) != 0u)
                    {
                        float3 ext_tr = exp2((asfloat(0xbfb8aa3bu) * ext_rgb) * dist);
                        float  up     = max(0.0f, -L_center.z);
                        l_col *= (ext_tr * ((up * up) * up));
                    }

                    float3 l_col_diff = l_col;
                    float3 l_col_spec = l_col;
                    if (has_env)
                    {
                        float  env_blend  = float((l_d80.y >> 9) & 255u) * asfloat(0x3b808081u);
                        float3 env_diff_w = lerp(float3(1.0f, 1.0f, 1.0f), env_diff_col, env_blend);
                        float3 env_spec_w = lerp(env_spec_col, env_diff_w, hair_env_mix);
                        l_col_diff = l_col * env_diff_w;
                        l_col_spec = l_col * env_spec_w;
                    }

                    const float3 kLuma = float3(asfloat(0x3e59999au), asfloat(0x3f372474u), asfloat(0x3d93a92au));
                    float ls_luma = dot(kLuma, l_col_spec);
                    l_col_spec = lerp(l_col_spec, ls_luma.xxx, desat_factor);

                    // ========================================================
                    // Dual-Scattering Marschner/Chiang Hair BRDF
                    // ========================================================
                    if (atten_diff > 0.0f)
                    {
                        float L_n = mad(N_geom.z, L_spec.z, mad(N_geom.x, L_spec.x, tl_mul_z(L_spec.y, N_geom.y)));
                        float L_t = mad(T_hair.z, L_spec.z, mad(T_hair.x, L_spec.x, T_hair.y * L_spec.y));
                        float L_b = mad(B_hair.z, L_spec.z, mad(B_hair.x, L_spec.x, tl_mul_z(L_spec.y, B_hair.y)));

                        float area_p = area_norm_base * inv_spec_dist;
                        float aux_sc = (lc_raw.a * atten_diff_vis) * ind_scale;

                        float u_theta_i = saturate(mad(L_t, 0.5f, 0.5f));
                        float om_r      = 1.0f - l_rough;
                        float z1        = mad(0.75f, l_rough - om_r, om_r);
                        float om_z1     = 1.0f - z1;
                        float z2        = mad(0.75f, z1 - om_z1, om_z1);

                        float4 lut107_a = t_hair_m_lut.SampleLevel(g_tl_s0, float3(u_theta_i, v_theta_o, z1),      0.0f);
                        float4 lut107_b = t_hair_m_lut.SampleLevel(g_tl_s0, float3(u_theta_i, v_theta_o, l_rough), 0.0f);
                        float4 lut107_c = t_hair_m_lut.SampleLevel(g_tl_s0, float3(u_theta_i, v_theta_o, z2),      0.0f);

                        float len2_prod = vn_b_len2 * mad(L_b, L_b, L_n * L_n);
                        float dot_nb    = mad(L_b, VdotB_hair, L_n * VdotN_geom);
                        float cos_dphi  = clamp(dot_nb * rsqrt(max(asfloat(0x34000000u), len2_prod)), -1.0f, 1.0f);
                        float u_dphi    = saturate(mad(cos_dphi, 0.5f, 0.5f));

                        float v59_a = mad(u_dphi, asfloat(0x3ef7df7eu), asfloat(0x3f041041u));
                        float v59_b = asfloat(0x3ef7df7eu) * u_dphi;
                        float3 lut59_a = t_hair_n_lut.SampleLevel(g_tl_s0, float3(u59, v59_a, w59), 0.0f).xyz;
                        float3 lut59_b = t_hair_n_lut.SampleLevel(g_tl_s0, float3(u59, v59_b, w59), 0.0f).xyz;

                        // Area-light normalization
                        float r_p       = l_rough2 + asfloat(0x3dcccccd);
                        float an_num    = asfloat(0x3f8020c5u) * (r_p * r_p);
                        float an_den    = mad(0.25f * area_p, mad(3.0f, r_p, area_p), an_num);
                        float area_norm = (an_num == 0.0f) ? 0.0f : (an_num * rcp(an_den));

                        float3 c_diff_s = tl_mul_z3_v(l_col_diff * atten_spec, area_norm);
                        float3 c_spec_s = tl_mul_z3_v(l_col_spec * atten_spec, area_norm);

                        acc.aux_diff = mad(aux_albedo, aux_sc, acc.aux_diff);

                        // Hair deep-shadow & back-scatter occlusion
                        float ndl_head  = saturate(mad(N_head.z, L_diff.z, mad(N_head.x, L_diff.x, tl_mul_z(L_diff.y, N_head.y))));
                        float deep_fade = (hair_sh_active != 0u)
                            ? saturate(asfloat(0xc2de38e4u) * (hair_depth_val + asfloat(0xbc23d70au)))
                            : 0.0f;
                        float ht_w      = deep_fade * hair_trans_mask;
                        float hair_occ  = mad(mad(-deep_fade, hair_trans_mask, 1.0f) * ndl_head,
                                              saturate(cos_dphi + 1.0f), ht_w) * mad(-0.5f, ht_w, 1.5f);

                        // Chiang longitudinal + azimuthal R, TT, TRT, TRT+ and dual-scatter lobes
                        const float kInv2Pi = asfloat(0x3e22f983u);
                        const float kInvPi  = asfloat(0x3ea2f983u);
                        const float kThird  = asfloat(0x3eaa7efau); // 0.333f

                        float cos_theta_i = sqrt(saturate(mad(-L_t, L_t, 1.0f)));

                        float3 m_c = mad(s_tt2, kInv2Pi * cos_theta_i, (kInv2Pi * F_hair) * lut107_c.x);
                        m_c = mad(kInv2Pi * lut107_c.z, A_trt,  m_c);
                        m_c = mad(kInv2Pi * lut107_c.w, A_trtp, m_c);
                        m_c = mad(kInv2Pi * lut107_c.y, A_tt,   m_c);

                        float az_r_a   = mad(kThird, mad(kInvPi, cos_theta_i, -lut59_a.x), lut59_a.x);
                        float az_trt_a = mad(0.25f,  cos_theta_i - lut59_a.z, lut59_a.z);
                        float az_tt_b  = mad(kThird, lut59_a.y - lut59_b.y,   lut59_b.y);
                        float az_trt_b = mad(0.25f,  az_trt_a  - lut59_b.z,   lut59_b.z);
                        float az_r_b   = mad(kThird, az_r_a    - lut59_b.x,   lut59_b.x);

                        float3 m_a = (az_r_a * F_hair) * lut107_a.x;
                        m_a = mad(lut107_a.z * az_trt_a, A_trt,  m_a);
                        m_a = mad(kInv2Pi * lut107_a.w,  A_trtp, m_a);
                        m_a = mad(lut107_a.y * lut59_a.y, A_tt,  m_a);

                        float3 m_b = (kInv2Pi * lut107_b.w) * A_trtp;
                        m_b = mad(az_tt_b  * lut107_b.y, A_tt,  m_b);
                        m_b = mad(az_trt_b * lut107_b.z, A_trt, m_b);
                        m_b = mad(s_tt2, m_c, m_b);

                        float3 diff_scat = (mad(m_a, s_tt, m_b) * ms_lut_rgb) * hair_occ;
                        float  spec_r    = ((lut107_b.x * F_hair) * az_r_b) * hair_occ;

                        acc.diff = mad(c_diff_s, diff_scat * inv_albedo, acc.diff);
                        acc.spec = mad(c_spec_s, spec_r, acc.spec);
                    }
                }
            }
        }
    }

    // ------------------------------------------------------------------------
    // 9. Post-Light-Loop Hair IBL (DFG LUT + SSR + SSGI, No Bent Normal)
    // ------------------------------------------------------------------------
    float2 exp_pair = asfloat(rage_raw_srv(ud0, 21u).Load2(0u));
#if TL_OPT_DEDUP_LOADS
    float2 inv_wh = v68.zw;
#else
    float2 inv_wh = asfloat(rage_raw_srv(ud1, 4u).Load2(76u));
#endif
    float2 scr_uv = px_center * inv_wh;

    float2 dfg = t_dfg_lut.SampleLevel(g_tl_s1, float2(abs_NdotV_geom, mad(rough, 0.5f, 0.5f)), 0.0f).xy;
    float3 ssr = tl_tex2d(ud0, 57u ).SampleLevel(g_tl_s4, scr_uv, 0.0f).rgb * exp_pair.x;
    float3 gi  = tl_tex2d(ud0, 126u).SampleLevel(g_tl_s0, scr_uv, 0.0f).rgb;

    const float3 kLuma = float3(asfloat(0x3e59999au), asfloat(0x3f372474u), asfloat(0x3d93a92au));
    float exp_in       = (asfloat(0xc0e6d4cau) * smooth) * mad(one_m_F_hair + sqrt(saturate(cos2_theta_o)), -0.5f, 1.0f);
    float diff_env_w   = mad(exp2(exp_in), asfloat(0x3f2e833eu), asfloat(0x3ea2f983u));
    float occ_diff_w   = mad(hair_occ_sqrt, asfloat(0x3f68f5c3u), asfloat(0x3e47ae15u));
    float diff_env_sc  = tl_mul_zz(diff_env_w, occ_diff_w);

    float spec_env_a   = mad(rough2, asfloat(0x3f266667u), asfloat(0x3f0ccccdu));
    float spec_env_b   = mad(rough2, asfloat(0x3e23d708u), asfloat(0x3fb33333u));
    float spec_env_k   = mad(spec_env_b - spec_env_a, rough2, spec_env_a);
    float spec_env_occ = (spec_env_k == 0.0f) ? 0.0f : (hair_spec_occ * spec_env_k);

    float f_env      = mad(dfg.x, hair_ibl_f90 - hair_ibl_f0, dfg.y * hair_ibl_f0);
    float ms_env     = mad(rcp(dfg.y) - 1.0f, hair_ibl_f0, 1.0f);
    float spec_env_t = spec_env_occ * f_env;
    float spec_env_f = (spec_env_t == 0.0f) ? 0.0f : (spec_env_t * ms_env);

    float  ssr_luma  = dot(kLuma, ssr);
    float3 ssr_desat = lerp(ssr, ssr_luma.xxx, desat_factor);
    float3 ibl_diff  = (exp_pair.x * (diff_env_sc * mad(-spec_env_occ, f_env, 1.0f))) * gi;
    float3 ibl_spec  = spec_env_f * ssr_desat;

    // ------------------------------------------------------------------------
    // 10. Optional Ped / Interior Rim Boost (uses N_macro)
    // ------------------------------------------------------------------------
    uint rim_flag = ((mat_flg & 3u) == 1u) ? 1u : 0u;
    if (has_valid_id)
    {
#if TL_OPT_DEDUP_LOADS
        rim_flag |= ((cached_room_flags >> 1) & 1u);
#else
        uint rid = tl_lookup_room_id(buf_ent, id16);
        uint rf  = buf_room.Load((rid << 5) + 4u);
        rim_flag |= ((rf >> 1) & 1u);
#endif
    }

    if (rim_flag != 0u)
    {
        ByteAddressBuffer cb_rim = rage_raw_srv(ud0, 44u);
        float4 r144 = asfloat(cb_rim.Load4(144u));
        float3 r164 = asfloat(cb_rim.Load4(164u)).xyz;
        float  r24  = asfloat(cb_rim.Load(24u));
        float3 r0   = asfloat(cb_rim.Load4(0u)).xyz;

        float f_pow = exp2(tl_mul_z(r144.w, log2(saturate(1.0f - NdotV_macro_clamped))));
        float d_t   = saturate(tl_mul_zz(lin_z, rcp(r144.x)));
        float d_fac = lerp(r144.y, r144.z, d_t);
        float n_fac = saturate(N_macro.z + r164.z);
        float a_fac = lerp(r164.x, r164.y, f_pow);
        float rim_w = r24 * tl_mul_z(n_fac * d_fac, a_fac);
        float3 rim_c = r0 * rim_w;
        ibl_diff = mad(rim_c, ibl_diff, ibl_diff);
        ibl_spec = mad(rim_c, ibl_spec, ibl_spec);
    }

    float3 total_diff = mad(ibl_diff, caustic_out.y, ibl_diff + acc.diff);
    float3 final_spec = (acc.aux_diff + acc.spec) + ibl_spec;

    // ------------------------------------------------------------------------
    // 11. Optional Interior Pulsing Highlight
    // ------------------------------------------------------------------------
    if (has_valid_id)
    {
#if TL_OPT_DEDUP_LOADS
        uint rid     = cached_room_id;
        uint rf      = cached_room_flags;
        float def492 = cached_def492;
#else
        uint rid     = tl_lookup_room_id(buf_ent, id16);
        uint rf      = buf_room.Load((rid << 5) + 4u);
        float def492 = asfloat(cb_def.Load(492u));
#endif
        float pulse_amp = (1.0f - def492) * (float(rf >> 24) * asfloat(0x3b808081u));
        if (asuint(pulse_amp) != 0u)
        {
            float  r_phase = asfloat(buf_room.Load((rid << 5) + 20u));
            uint   pal_off = (14u + ((rf >> 2) & 14u)) << 4;
            float3 pal_col = asfloat(cb_def.Load3(pal_off)) * pulse_amp;
            float  time_s  = asfloat(cb_global.Load(1544u));
            float4 p176    = asfloat(cb_def.Load4(176u));
            float3 p208    = asfloat(cb_def.Load4(208u)).xyz;

            float arg = (p176.x * time_s) + (r_phase + P_world.x);
            float cyc = arg * asfloat(0x3e22f983u);
            float f_cyc = mad(arg, asfloat(0x3e22f983u), -trunc(cyc));
            float r_cyc = (f_cyc == 0.0f) ? f_cyc : (f_cyc - round(f_cyc));
            float s_abs = (abs(r_cyc) == 0.5f) ? 0.0f : abs(sin(r_cyc * asfloat(0x40c90fdbu)));
            float wave  = s_abs * rcp(max(asfloat(0x3c23d70au), mad(s_abs, 1.0f - p208.z, p208.z)));

            float dt       = mad(p208.x, lin_z, p208.y);
            float dist_env = saturate((dt * dt) * mad(-2.0f, dt, 3.0f));
            float lum_env  = max(asfloat(0x3e4ccccdu), dot(kLuma, total_diff));
            final_spec = mad((pal_col * (wave * dist_env)) * p176.w, lum_env, final_spec);
        }
    }

    // ------------------------------------------------------------------------
    // 12. Final Composite & MRT0 + MRT1
    // ------------------------------------------------------------------------
    float  diff_luma       = dot(kLuma, total_diff);
    float  luma_diff_scale = asfloat(cb_def.Load(64u));
    float3 diff_out = lerp(total_diff, diff_luma.xxx, desat_factor) * exp_pair.y;
    float3 spec_out = final_spec * exp_pair.y;

    PSOutput o;
    o.rt0.rgb = mad(diff_out, gb_73.rgb, spec_out);
    o.rt0.a   = dot(kLuma, mad(luma_diff_scale, diff_out, spec_out));

    float3 clamped_d = min(float3(65504.0f, 65504.0f, 65504.0f), diff_out);
    uint r16 = f32tof16(clamped_d.r);
    uint g16 = f32tof16(clamped_d.g);
    uint b16 = f32tof16(clamped_d.b);
    o.rt1 = ((r16 << 17) & 0xFFC00000u) | ((g16 << 7) & 0x003FF000u) | ((b16 >> 3) & 0x00000FFCu);
    return o;
}
