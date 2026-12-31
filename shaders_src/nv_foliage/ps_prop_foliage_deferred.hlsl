// Clean-room SM 6.6 HLSL implementation of PS_PropFoliageDeferredTo_GBuffer* (3-RTV Foliage GBuffer PS)
// Covers all 18 core 3-RTV foliage GBuffer PS keys (9 rigid/skinned pairs), paired directly with
// shaders_src/nv_foliage/ms_prop_foliage_deferred.hlsl (and skinned MSNC_VS_PropFoliageSkinDeferred).
//
// RDNA 4 / Wave32+Wave64 optimizations over Oracle translated DXIL:
//   - Coalesces 3 separate scalar bindless slot loads (+0/+4/+8) into a single uint3 (or uint2) load.
//   - Collapses Oracle's duplicated 2x100-line grazing-angle alpha-clip blocks into one unified
//     block using native hardware ddx_coarse / ddy_coarse (eliminating 18-27 quadReadLaneAt ops
//     and duplicate normalize() calls).
//   - Replaces 9 software quadReadLaneAt ops in specular AA with native hardware ddx_coarse/ddy_coarse.
//   - Isolates the rarely-active vehicle/entity voxel-cutout loop inside its cold branch, hoists
//     uniform max_dist out of the box loop, removes redundant WaveReadLaneFirst+IsHelperLane and
//     rcp(1/x) round-trips, and deduplicates the double inst_flags buffer load.
//   - Eliminates redundant legacy_mul guards and repeated descriptor heap handle clamps.

#include "rage_abi.hlsli"

// --- Variant configuration macros (defaults match HOT #1: 7b9fcd29ac2b) ---
#ifndef FOL_HAS_TC5
#define FOL_HAS_TC5 1
#endif
#ifndef FOL_HAS_VOXEL_CUTOUT
#define FOL_HAS_VOXEL_CUTOUT 1
#endif
#ifndef FOL_HAS_NORMAL_MAP
#define FOL_HAS_NORMAL_MAP 1
#endif
#ifndef FOL_HAS_SPEC_MAP
#define FOL_HAS_SPEC_MAP 1
#endif
#ifndef FOL_HAS_COLOR0
#define FOL_HAS_COLOR0 0
#endif

// t1 table slot indices (in 32-byte slots)
#ifndef FOL_T1_FADE_SLOT
#define FOL_T1_FADE_SLOT 0u
#endif
#ifndef FOL_T1_ENT_SLOT
#define FOL_T1_ENT_SLOT 2u
#endif
#ifndef FOL_T1_CAM_SLOT
#define FOL_T1_CAM_SLOT 5u
#endif
#ifndef FOL_T1_WORLD_SLOT
#define FOL_T1_WORLD_SLOT 8u
#endif

// cb_mat (t2[0]) byte offsets
#ifndef FOL_OFF_BUMP
#define FOL_OFF_BUMP 148u       // reg 9.y
#endif
#ifndef FOL_OFF_GRAZ_ROUGH
#define FOL_OFF_GRAZ_ROUGH 152u // reg 9.z
#endif
#ifndef FOL_OFF_ALPHA_MUL
#define FOL_OFF_ALPHA_MUL 156u  // reg 9.w
#endif
#ifndef FOL_OFF_NEAR_EN
#define FOL_OFF_NEAR_EN 168u    // reg 10.z
#endif
#ifndef FOL_OFF_GRAZ_BIAS
#define FOL_OFF_GRAZ_BIAS 172u  // reg 10.w
#endif
#ifndef FOL_OFF_GRAZ_POW
#define FOL_OFF_GRAZ_POW 176u   // reg 11.x
#endif
#ifndef FOL_OFF_GRAZ_MAX
#define FOL_OFF_GRAZ_MAX 180u   // reg 11.y
#endif

static const float kFolNormEps      = 9.999999747e-05f; // 0x38d1b717
static const float kFolLumaR        = 0.212500006f;     // 0x3e59999a
static const float kFolLumaG        = 0.7153999805f;    // 0x3f372474
static const float kFolLumaB        = 0.07209999859f;   // 0x3d93a92a
static const float kFolInvTwoPi     = 0.1591549367f;    // 0x3e22f983
static const float kFolSpecAaMaxVar = 0.1800000072f;    // 0x3e3851ec
static const float kFolVoxNeg2Over3 = -0.6666666865f;   // 0xbf2aaaab
static const float kFolIgnFrameMul  = 5.588237762f;     // 0x40b2d2d8
static const float kFolIgnDotX      = 0.06711056083f;   // 0x3d897143
static const float kFolIgnDotY      = 0.005837149918f;  // 0x3bbf4590
static const float kFolIgnScale     = 52.98291779f;     // 0x4253ee82

static inline float3 fol_norm_safe(float3 v)
{
    float l2 = dot(v, v);
    return v * rsqrt(max(l2, 1.0e-30f));
}

static inline Texture2D<float4> fol_tex2d(uint raw_slot)
{
    return ResourceDescriptorHeap[rage_bindless_view_slot(raw_slot, RAGE_NULL_SRV_TEX2D)];
}

static inline SamplerState fol_smp(uint idx)
{
    return SamplerDescriptorHeap[rage_bindless_sampler_slot(idx)];
}

// Exact ISG1 layout matching all paired MS_VS_PropFoliageDeferred / MSNC_VS_PropFoliageSkinDeferred variants
struct PSInput
{
    float4 sv_pos    : SV_Position;
#if FOL_HAS_COLOR0
    float4 color0    : COLOR0;
#endif
    float4 uv0       : TEXCOORD0;
    float3 nrm       : TEXCOORD1;
    float  fade_w    : COLOR3;
    float3 pos_clip  : TEXCOORD11;
#if FOL_HAS_NORMAL_MAP
    float3 tan_v     : TEXCOORD2;
    float3 bitan_v   : TEXCOORD3;
#endif
    float3 view_vec  : TEXCOORD4;
#if FOL_HAS_TC5
    nointerpolation uint tc5      : TEXCOORD5;
    nointerpolation uint is_front : SV_IsFrontFace;
#endif
    float4 tint_rgba : COLOR1;
    float4 prev_clip : TEXCOORD6;
#if !FOL_HAS_TC5
    nointerpolation uint is_front : SV_IsFrontFace;
#endif
};

struct PSOutput
{
    float4 gbuf0 : SV_Target0; // tinted albedo.rgb, smoothness (1 - final_rough)
    float4 gbuf1 : SV_Target1; // unquantized oct normal.xy, (1 - spec.x) or 0, unused .w
    float2 gbuf2 : SV_Target2; // screen-space motion vector.xy
};

PSOutput PS_PropFoliageDeferred(PSInput inp)
{
    const uint t0 = g_rage_table_base_bytes.x;
    const uint t1 = g_rage_table_base_bytes.y;
    const uint t2 = g_rage_table_base_bytes.z;
    const uint mat_desc_off = g_rage_inline_4.w; // ud[23]

    // Hoisted uniform buffer handles
    ByteAddressBuffer cb_mat_desc = rage_raw_srv(t0, 86u); // +2752
    ByteAddressBuffer cb_ent_tbl  = rage_raw_srv(t0, 89u); // +2848
    ByteAddressBuffer cb_ent      = rage_raw_srv(t1, FOL_T1_ENT_SLOT);
    RageCBV           cb_mat      = rage_cbv(t2, 0u);

    // Stage 1: Coalesced bindless texture slot fetch & albedo sample
#if FOL_HAS_SPEC_MAP && FOL_HAS_NORMAL_MAP
    uint3 tex_slots = cb_mat_desc.Load<uint3>(mat_desc_off);
    uint albedo_slot = tex_slots.x;
    uint spec_slot   = tex_slots.y;
    uint normal_slot = tex_slots.z;
#elif FOL_HAS_NORMAL_MAP
    uint2 tex_slots = cb_mat_desc.Load<uint2>(mat_desc_off);
    uint albedo_slot = tex_slots.x;
    uint normal_slot = tex_slots.y;
#else
    uint albedo_slot = cb_mat_desc.Load<uint>(mat_desc_off);
#endif

    float2 uv = inp.uv0.xy;
    float4 albedo = fol_tex2d(albedo_slot).Sample(fol_smp(82u), uv);

    // Stage 2: Unified grazing-angle alpha clip (replaces Oracle's duplicated 2x9 quadReadLaneAt blocks)
    // Always compute grazing derivatives before control flow? No: Oracle gates the entire grazing block
    // behind uniform (graz_pow != 0 || graz_bias != 0), so all lanes in a draw take the same branch.
    float graz_pow  = cb_mat.Load<float>(FOL_OFF_GRAZ_POW);
    float graz_bias = cb_mat.Load<float>(FOL_OFF_GRAZ_BIAS);
    [branch]
    if (graz_pow != 0.0f || graz_bias != 0.0f)
    {
        float3 dpx = ddx_coarse(inp.pos_clip);
        float3 dpy = ddy_coarse(inp.pos_clip);
        float3 geom_n = fol_norm_safe(cross(dpx, dpy));
        float3 p_dir  = fol_norm_safe(inp.pos_clip);
        float  ndotv  = abs(dot(-p_dir, geom_n));
        float  f_exp  = (graz_pow == 0.0f) ? 0.0f : (graz_pow * log2(ndotv));
        float  graz_max = cb_mat.Load<float>(FOL_OFF_GRAZ_MAX);
        float  thresh = min(graz_max, graz_bias + (1.0f - exp2(f_exp)));
        if (thresh > saturate(albedo.a))
        {
            discard;
        }
    }

    // Stage 3: Entity/instance lookup + optional vehicle/entity 3D voxel foliage cutout
    uint ent_id   = cb_ent.Load<uint>(20u);
    uint inst_idx = cb_ent_tbl.Load<uint>(ent_id * 48u + 36u) & 0xFFFFu;
    uint inst_base = inst_idx * 76u;

    ByteAddressBuffer cb_inst_flags = rage_raw_srv(t0, 25u); // +800
    uint inst_flags = cb_inst_flags.Load<uint>(inst_base + 72u);

    float cutout_vis = 1.0f;
#if FOL_HAS_VOXEL_CUTOUT
    ByteAddressBuffer cb_cutout_cfg = rage_raw_srv(t0, 9u); // +288
    [branch]
    if (((cb_cutout_cfg.Load<uint>(40u) & 1u) != 0u) && ((inst_flags & 16u) == 0u))
    {
        RageCBV           cb_world        = rage_cbv(t1, FOL_T1_WORLD_SLOT);
        ByteAddressBuffer cb_cutout_boxes = rage_raw_srv(t0, 71u); // +2272

        float3 p_w      = inp.view_vec - cb_world.Load<float3>(192u);
        uint   box_cnt  = cb_inst_flags.Load<uint>(inst_base);
        float  max_dist = max(cb_cutout_cfg.Load<float>(32u), 0.0f);

        bool   hit       = false;
        float  hit_dist  = 0.0f;
        float3 hit_g     = float3(0.0f, 0.0f, 0.0f);
        uint3  hit_dims  = uint3(0u, 0u, 0u);
        uint   hit_boff  = 0u;

        [loop]
        for (uint bi = 0u; bi < box_cnt; ++bi)
        {
            uint   box_id = cb_inst_flags.Load<uint>(inst_base + 4u + (bi << 2));
            uint   boff   = box_id * 84u;
            uint   bit_off = cb_cutout_boxes.Load<uint>(boff);
            float4 r0     = cb_cutout_boxes.Load<float4>(boff + 4u);
            float4 r1     = cb_cutout_boxes.Load<float4>(boff + 20u);
            float4 r2     = cb_cutout_boxes.Load<float4>(boff + 36u);
            uint4  p48    = cb_cutout_boxes.Load<uint4>(boff + 52u);
            float3 bmax   = cb_cutout_boxes.Load<float3>(boff + 68u);

            uint3  dims   = uint3(p48.x & 1023u, (p48.x >> 10) & 1023u, (p48.x >> 20) & 1023u);
            float3 dims_f = float3(dims);
            float3 bmin   = asfloat(p48.yzw);
            float3 bsize  = bmax - bmin;
            float3 vox_sz = float3(
                (bsize.x == 0.0f) ? 0.0f : (bsize.x * rcp(dims_f.x)),
                (bsize.y == 0.0f) ? 0.0f : (bsize.y * rcp(dims_f.y)),
                (bsize.z == 0.0f) ? 0.0f : (bsize.z * rcp(dims_f.z)));
            float3 inv_vox = rcp(vox_sz);

            float3 dp = p_w - float3(r0.w, r1.w, r2.w);
            float3 lp = mad(dp.z, r2.xyz, mad(dp.y, r1.xyz, dp.x * r0.xyz)) - bmin;
            float3 g  = float3(
                (lp.x == 0.0f) ? 0.0f : (lp.x * inv_vox.x),
                (lp.y == 0.0f) ? 0.0f : (lp.y * inv_vox.y),
                (lp.z == 0.0f) ? 0.0f : (lp.z * inv_vox.z));

            float dist;
            if (g.x >= 0.0f && g.y >= 0.0f && g.z >= 0.0f &&
                g.x < dims_f.x && g.y < dims_f.y && g.z < dims_f.z)
            {
                float3 edge = min(dims_f - g, g) * vox_sz;
                dist = -min(min(edge.x, edge.y), edge.z);
            }
            else
            {
                float3 cl = clamp(g, float3(0.0f, 0.0f, 0.0f), dims_f);
                float3 d3 = (g - cl) * vox_sz;
                dist = sqrt(dot(d3, d3));
            }

            if (bit_off != 0xFFFFFFFFu && dist <= max_dist)
            {
                hit      = true;
                hit_dist = dist;
                hit_g    = g;
                hit_dims = dims;
                hit_boff = bit_off;
                break;
            }
        }

        [branch]
        if (hit && hit_dist <= 0.0f)
        {
            int3  gi       = int3(floor(hit_g));
            float w_exp    = cb_cutout_cfg.Load<float>(12u);
            float3 base_d  = 0.5f - hit_g;
            float w_hit    = 0.0f;
            float w_tot    = 0.0f;

            // Keep cold 3x3x3 stencil rolled with dynamic bound so neither DXC nor GPU backend
            // unrolls 27x copies (+8 KB I$ bloat) into the hot foliage pixel shader.
            // hit_boff is 4-byte aligned (and != 0xFFFFFFFF), so != 0xFFFFFFFE is always true -> 27.
            uint vox_iters = (hit_boff != 0xFFFFFFFEu) ? 27u : 0u;
            [loop]
            for (uint vi = 0u; vi < vox_iters; ++vi)
            {
                int   dx = int(vi / 9u) - 1;
                uint  rem = vi - uint(dx + 1) * 9u;
                int   dy = int(rem / 3u) - 1;
                int   dz = int(rem - uint(dy + 1) * 3u) - 1;

                int   cx = gi.x + dx;
                int   cy = gi.y + dy;
                int   cz = gi.z + dz;
                float3 fd = base_d + float3(float(cx), float(cy), float(cz));
                float  d  = sqrt(dot(fd, fd));
                float  t  = saturate(kFolVoxNeg2Over3 * (d - 1.5f));
                float  w  = (w_exp == 0.0f) ? 1.0f : exp2(w_exp * log2(t));

                if (((uint)cx < hit_dims.x) && ((uint)cy < hit_dims.y) && ((uint)cz < hit_dims.z))
                {
                    uint bit_idx  = (((uint)cz * hit_dims.y + (uint)cy) * hit_dims.x) + (uint)cx;
                    uint word_off = ((bit_idx >> 3) & 0x1FFFFFFCu) + hit_boff;
                    uint word     = cb_mat_desc.Load<uint>(word_off);
                    if ((word & (1u << (bit_idx & 31u))) != 0u)
                    {
                        w_hit += w;
                    }
                }
                w_tot += w;
            }
            cutout_vis = mad(-w_hit, rcp(w_tot), 1.0f);
        }
    }
#endif

    // Stage 4: Early near-plane fade & temporal IGN stochastic alpha discard BEFORE
    // normal/spec texture fetches and tangent-space math (in SM 6.6 discard=demote so
    // quad derivatives stay valid, while fully-discarded waves skip 2 tex fetches + ALU
    // and live ranges of fade/cutout/sv_pos.w/inst_flags die before normal/spec stage).
#if FOL_HAS_COLOR0
    albedo *= inp.color0;
#endif

    ByteAddressBuffer cb_frame = rage_raw_srv(t0, 55u); // +1760
    ByteAddressBuffer cb_env   = rage_raw_srv(t0, 50u); // +1600
    ByteAddressBuffer cb_fade  = rage_raw_srv(t1, FOL_T1_FADE_SLOT);

    float alpha_mul    = cb_mat.Load<float>(FOL_OFF_ALPHA_MUL);
    uint  near_fade_en = cb_mat.Load<uint>(FOL_OFF_NEAR_EN);

    int   uv_seed = int(10.0f * uv.y);
    float fade    = cutout_vis * inp.fade_w;
    float mv_scale = 1.0f;

    [branch]
    if (((inst_flags & 2u) == 0u) && (near_fade_en != 0u))
    {
        float2 nf   = cb_frame.Load<float2>(1512u);
        float  nf_a = saturate(nf.y * (inp.sv_pos.w - nf.x));
        float  nf3  = (nf_a * nf_a) * nf_a;
        fade        = nf_a * fade;
        uv_seed     = int(nf3 * float(uv_seed));
        mv_scale    = nf3;
    }

    uint   frame_idx  = cb_frame.Load<uint>(1520u);
    uint   ign_phase  = ((uint)uv_seed << 4) | 9u;
    float  ign_f      = float((frame_idx + ign_phase) & 63u);
    float2 ign_p      = mad(kFolIgnFrameMul, ign_f, inp.sv_pos.xy);
    float  ign        = frac(kFolIgnScale * frac(mad(kFolIgnDotX, ign_p.x, kFolIgnDotY * ign_p.y)));

    float  fade_scale  = cb_env.Load<float>(608u);
    float  alpha_scale = cb_env.Load<float>(620u);
    uint   fade_invert = cb_fade.Load<uint>(32u);

    float  inv_fade    = 1.0f - fade;
    float  fade_fac    = (fade_invert != 0u) ? (fade_scale * inv_fade) : mad(-fade_scale, inv_fade, 1.0f);
    float  alpha_th    = saturate((alpha_mul * albedo.a) * alpha_scale) * fade_fac;
    if (ign > alpha_th)
    {
        discard;
    }

    // Stage 5: Normal + Specular texture fetches & double-sided world normal reconstruction
    float face_sign = (inp.is_front != 0u) ? 1.0f : -1.0f;

#if FOL_HAS_NORMAL_MAP
    float2 nrm_rg = fol_tex2d(normal_slot).Sample(fol_smp(75u), uv).xy;
#endif
#if FOL_HAS_SPEC_MAP
    float4 spec_t = fol_tex2d(spec_slot).Sample(fol_smp(67u), uv);
#endif

    float2 tint_cfg     = cb_mat.Load<float2>(32u); // reg 2.xy: (tint_strength, tint_luma_scale)
    float  graz_rough_b = cb_mat.Load<float>(FOL_OFF_GRAZ_ROUGH);

#if FOL_HAS_NORMAL_MAP
    float  bumpiness = cb_mat.Load<float>(FOL_OFF_BUMP);
    float2 tn        = mad(nrm_rg, 2.0f, -1.0f);
    float  tn_z      = sqrt(max(kFolNormEps, 1.0f - dot(tn, tn)));
    float2 tn_xy     = (bumpiness != 1.0f) ? (tn * bumpiness) : tn;
    float3 n_raw     = mad(tn_xy.x, inp.tan_v, mad(tn_xy.y, inp.bitan_v, (face_sign * inp.nrm) * tn_z));
    float3 world_n   = fol_norm_safe(n_raw);
#else
    float3 world_n   = face_sign * inp.nrm;
#endif

    // Stage 6: Specular AA (native coarse derivatives) + Fresnel grazing roughness
    float3 dndx     = ddx_coarse(world_n);
    float3 dndy     = ddy_coarse(world_n);
    float  curv     = dot(dndx, dndx) + dot(dndy, dndy);
    float  aa_boost = cb_frame.Load<float>(1568u) + 1.0f;
    float  aa_rough = sqrt(min(kFolSpecAaMaxVar, (kFolInvTwoPi * curv) * aa_boost));

    float3 v_dir    = fol_norm_safe(inp.view_vec);
    float  ndotv    = -dot(world_n, v_dir);
    float  f1       = saturate(1.0f - ndotv);
    float  f2       = f1 * f1;
    float  f4       = f2 * f2;
    float  f8       = f4 * f4;
    float  f10      = f8 * f2;

#if FOL_HAS_SPEC_MAP
    float  base_r   = spec_t.y;
    float  graz_r   = mad(f10, mad(graz_rough_b + 1.0f, base_r, -base_r), base_r);
    float  spec_out = 1.0f - spec_t.x;
    float  tint_w   = tint_cfg.x * (spec_t.w * inp.tint_rgba.a);
#else
    float  graz_r   = mad(f8, graz_rough_b * f2, 1.0f);
    float  spec_out = 0.0f;
    float  tint_w   = tint_cfg.x * inp.tint_rgba.a;
#endif
    float  final_r  = saturate(graz_r + aa_rough);

    // Stage 7: Luminance-preserving foliage tint & motion vector
    float  luma       = mad(kFolLumaB, albedo.b, mad(kFolLumaR, albedo.r, kFolLumaG * albedo.g));
    float  tint_scale = tint_cfg.y * luma;
    float3 alb_out    = mad(mad(tint_scale, inp.tint_rgba.rgb, -albedo.rgb), tint_w, albedo.rgb);

    ByteAddressBuffer cb_cam = rage_raw_srv(t1, FOL_T1_CAM_SLOT);
    float2 jitter_xy  = cb_cam.Load<float2>(68u);
    float  inv_pw     = rcp(inp.prev_clip.w);
    float2 mv         = mad(0.5f, jitter_xy, mad(inp.prev_clip.xy, inv_pw, -inp.sv_pos.xy));
    mv                = (mv_scale == 0.0f) ? float2(0.0f, 0.0f) : (mv * mv_scale);

    // Stage 8: Unquantized octahedral normal packing & 3-RTV GBuffer export
    float inv_l1 = rcp(abs(world_n.x) + abs(world_n.y) + abs(world_n.z));
    float nx     = (world_n.x == 0.0f) ? 0.0f : (world_n.x * inv_l1);
    float ny     = (world_n.y == 0.0f) ? 0.0f : (world_n.y * inv_l1);
    float nz_f   = saturate((world_n.z == 0.0f) ? 0.0f : (world_n.z * -inv_l1));
    float oct_x  = mad(mad(world_n.x, inv_l1, (nx >= 0.0f) ? nz_f : -nz_f), 0.5f, 0.5f);
    float oct_y  = mad(mad(world_n.y, inv_l1, (ny >= 0.0f) ? nz_f : -nz_f), 0.5f, 0.5f);

    PSOutput o;
    o.gbuf0 = float4(alb_out, 1.0f - final_r);
    o.gbuf1 = float4(oct_x, oct_y, spec_out, 0.0f);
    o.gbuf2 = mv;
    return o;
}
