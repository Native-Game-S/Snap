// Clean-room HLSL implementation of WindNew:CS_ProjectionIteration
// Key: 80b5ede01fb8... (WindNew:CS_ProjectionIteration_51f8fc6e_Wrapped)
//
// 3D Jacobi Poisson pressure projection iteration on a 4x4x4 interior voxel tile
// (runs ~6x/frame on async compute Q_COMP):
//   - Cooperatively loads a 4x4x4 core plus all six 4x4 face halos into a 6x6x6 LDS tile.
//   - Solid/obstacle boundary cells are marked with NaN in pressure channel (.x);
//     solid center cells are skipped and solid neighbors apply homogeneous Neumann BC (p_n = p_c).
//   - Updates p_new = (1/6) * (sum_6_neighbors - h^2 * divergence) while preserving dst_tex.y.
//   - Eliminates both the 7x 23-instruction software v_cmp_class_f32 NaN checks and the
//     Wave32 offline translator's (32,1,1) 2x threadgroup folding (+46.2% DXIL bloat).
//
// Descriptor layout:
//   t1[0] : ByteAddressBuffer  cb_wind  (+168: float cell_size h)
//   t1[1] : RWTexture3D<float4> dst_tex (.x/.z/.w = updated pressure, .y preserved)
//   t1[2] : RWTexture3D<float4> src_tex (.x = pressure [NaN = solid], .y = divergence rhs)

#include "rage_abi.hlsli"
#include "rage_wave.hlsli"

groupshared float gs_pressure[6][6][6];

static inline RWTexture3D<float4> rage_rwtex3d_f4(uint table_base_bytes, uint slot)
{
    return ResourceDescriptorHeap[rage_table_view_slot(table_base_bytes, slot, RAGE_NULL_UAV_TEX3D)];
}

RAGE_CS_WAVESIZE_64_ONLY
[numthreads(4, 4, 4)]
void CS_ProjectionIteration(uint3 gid : SV_GroupID, uint3 gtid : SV_GroupThreadID)
{
    const uint t1 = g_rage_table_base_bytes.y;

    RWTexture3D<float4> src_tex = rage_rwtex3d_f4(t1, 2u);

    const uint3 tile_origin = (gid << 2) + 1u;
    const uint3 pos = tile_origin + gtid;

    // 1. Load 4x4x4 tile interior into gs_pressure[1..4][1..4][1..4]
    float4 src_val = src_tex[pos];
    const float p_center = src_val.x;
    const float rhs      = src_val.y;
    gs_pressure[gtid.x + 1u][gtid.y + 1u][gtid.z + 1u] = p_center;

    // 2. All 64 threads load the 4 X/Y halo faces (4 faces x 4x4 = 64 cells)
    int hx = (gtid.y < 2u) ? int(gtid.x) : ((gtid.y < 3u) ? -1 : 4);
    int hy = (gtid.y < 2u) ? ((gtid.y == 0u) ? -1 : 4) : int(gtid.x);
    int3 xy_halo_coord = int3(tile_origin) + int3(hx, hy, int(gtid.z));
    gs_pressure[uint(hx + 1)][uint(hy + 1)][gtid.z + 1u] = src_tex[xy_halo_coord].x;

    // 3. First 32 threads (gtid.z < 2) load the 2 Z halo faces (2 faces x 4x4 = 32 cells)
    if (gtid.z < 2u)
    {
        int hz = (gtid.z == 0u) ? -1 : 4;
        int3 z_halo_coord = int3(tile_origin) + int3(int(gtid.x), int(gtid.y), hz);
        gs_pressure[gtid.x + 1u][gtid.y + 1u][uint(hz + 1)] = src_tex[z_halo_coord].x;
    }

    // Barrier must precede the per-cell NaN early exit so all threads synchronize uniformly
    GroupMemoryBarrierWithGroupSync();

    if (isnan(p_center))
        return;

    const uint lx = gtid.x + 1u;
    const uint ly = gtid.y + 1u;
    const uint lz = gtid.z + 1u;

    float p_xm = gs_pressure[lx - 1u][ly][lz];
    float p_xp = gs_pressure[lx + 1u][ly][lz];
    float p_ym = gs_pressure[lx][ly - 1u][lz];
    float p_yp = gs_pressure[lx][ly + 1u][lz];
    float p_zm = gs_pressure[lx][ly][lz - 1u];
    float p_zp = gs_pressure[lx][ly][lz + 1u];

    // Homogeneous Neumann boundary condition against NaN obstacle neighbors
    p_xm = isnan(p_xm) ? p_center : p_xm;
    p_xp = isnan(p_xp) ? p_center : p_xp;
    p_ym = isnan(p_ym) ? p_center : p_ym;
    p_yp = isnan(p_yp) ? p_center : p_yp;
    p_zm = isnan(p_zm) ? p_center : p_zm;
    p_zp = isnan(p_zp) ? p_center : p_zp;

    float sum = (((((p_xp + p_xm) + p_yp) + p_ym) + p_zp) + p_zm);

    float h = rage_raw_srv(t1, 0u).Load<float>(168u);
    float p_new = (1.0f / 6.0f) * mad(-(h * h), rhs, sum);

    RWTexture3D<float4> dst_tex = rage_rwtex3d_f4(t1, 1u);
    float dst_y = dst_tex[pos].y;
    dst_tex[pos] = float4(p_new, dst_y, p_new, p_new);
}
