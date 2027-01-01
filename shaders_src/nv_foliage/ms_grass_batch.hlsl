// ============================================================================
// GTA VI Native PC — Clean-Room Register-Diet Grass Batch Mesh Shader (Unit 5)
// ============================================================================
// Parameterized across all 5 Grass Batch MS variants (identical 9-elem/7-vec OSG1):
//   - 0a2843cebe7e: NV_GRASS_WIND_MODE=0, NV_GRASS_HAS_TRAMPLE=0, NV_GRASS_HAS_FLUTTER=0
//   - 068d14cfd88b: NV_GRASS_WIND_MODE=1, NV_GRASS_HAS_TRAMPLE=1, NV_GRASS_HAS_FLUTTER=1
//   - 09a644b69369: NV_GRASS_WIND_MODE=3, NV_GRASS_HAS_TRAMPLE=0, NV_GRASS_HAS_FLUTTER=0 (#5 S06)
//   - 0a3418f14723: NV_GRASS_WIND_MODE=2, NV_GRASS_HAS_TRAMPLE=1, NV_GRASS_HAS_FLUTTER=0
//   - 25631bb47653: NV_GRASS_WIND_MODE=3, NV_GRASS_HAS_TRAMPLE=1, NV_GRASS_HAS_FLUTTER=1 (#1 S05/#2 S02)
//
// Register-diet design (cuts 25631bb47653 live SSA from 151 -> <= 75):
//   - Writes tex0, tex1.xyz, tex2, tex5 IMMEDIATELY before wind/trample (frees ~25 VGPRs!)
//   - Single [loop] over frame = 0 (curr) / 1 (prev): eliminates 2x 5-layer wind & 2x trample
//     inlining AND prevents curr/prev live-range overlap!
//   - Reloads chunkMat/camMat from L0 constant cache inside each frame phase.
// ============================================================================

#include "nv_foliage_grass.hlsli"

#if NV_GRASS_WIND_MODE >= 2
SamplerState g_s0 : register(s0, space0);
#endif

// Exact 9-element / 7-vector OSG1 layout shared across all 5 Grass Batch MS keys:
//   r0.x    : SV_ClipDistance0  (float,  linear)
//   r1.xyzw : SV_Position       (precise float4, noperspective)
//   r2.xyzw : TEXCOORD0         (nointerpolation uint4, constant)
//   r3.xyzw : TEXCOORD1         (float4, linear, fp16-quantized)
//   r4.xyzw : TEXCOORD2         (float4, linear, fp16-quantized)
//   r5.xy   : TEXCOORD4         (float2, linear)
//   r5.zw   : TEXCOORD5         (float2, linear)
//   r6.xyz  : TEXCOORD6         (float3, linear)
//   r6.w    : TEXCOORD7         (float,  linear)
struct GrassVertexOut
{
    float                  clipDist : SV_ClipDistance0;
    precise float4         clipPos  : SV_Position;
    nointerpolation uint4  tex0     : TEXCOORD0;
    float4                 tex1     : TEXCOORD1;
    float4                 tex2     : TEXCOORD2;
    float2                 tex4     : TEXCOORD4;
    float2                 tex5     : TEXCOORD5;
    float3                 tex6     : TEXCOORD6;
    float                  tex7     : TEXCOORD7;
};

inline float nv_grass_q16(float x)
{
    return f16tof32(f32tof16(x));
}

groupshared uint4 gs_grassHdr;
groupshared uint4 gs_grassSub[128];

[numthreads(128, 1, 1)]
[outputtopology("triangle")]
void MS_VS_GrassBatch(
    uint gtid : SV_GroupIndex,
    uint3 gid : SV_GroupID,
    out vertices GrassVertexOut verts[128],
    out indices uint3 tris[128])
{
    uint table0Bytes = g_rage_table_base_bytes.x;
    uint table1Bytes = g_rage_table_base_bytes.y;
    uint table2Bytes = g_rage_table_base_bytes.z;
    uint drawFlags   = g_rage_inline_4.z;

    // 1. Meshlet dispatch decode (top-level packShift == 0u split + 16B LDS broadcast)
    ByteAddressBuffer meshletBuf = nv_fol_raw_srv_byteoff(table1Bytes, NV_GRASS_T1_MESHLET);
    uint2 hdr01 = meshletBuf.Load2(0u);
    uint hdr0 = hdr01.x;
    uint hdr1 = hdr01.y;
    uint numMeshlets = hdr0 & 0x1FFFFu;
    uint primTableBase = ((hdr0 << 4) & 0x1FFFF0u) | 12u;
    uint vertIndexTableBase = primTableBase + (hdr1 << 2);

    uint packShift = drawFlags >> 29;
    if (packShift == 0u)
    {
        if (gtid == 0u)
        {
            uint4 d0 = nv_fol_decode_meshlet_uniform_nocull_lane0(
                meshletBuf, gid.x, numMeshlets, vertIndexTableBase);
            gs_grassSub[0] = d0;
            gs_grassHdr = uint4(d0.w & 0xFFFFu, d0.w >> 16, 0u, 0u);
        }
    }
    else
    {
        uint packed0 = meshletBuf.Load(12u);
        uint v0 = (packed0 & 127u) + 1u;
        uint p0 = ((packed0 >> 7) & 127u) + 1u;
        if (gtid * v0 < 128u)
        {
            uint baseInstMeshletIdx = gid.x << packShift;
            uint totalBatchedCount = 0u;
            uint4 subDisp = nv_fol_decode_meshlet_packed_nocull_sub(
                meshletBuf, baseInstMeshletIdx + gtid, table0Bytes, drawFlags,
                numMeshlets, vertIndexTableBase, 2752u, totalBatchedCount);
            gs_grassSub[gtid] = subDisp;
            if (gtid == 0u)
            {
                uint endBatch = baseInstMeshletIdx + (1u << packShift);
                uint activeBatch = ((endBatch < totalBatchedCount) ? endBatch : totalBatchedCount) - baseInstMeshletIdx;
                gs_grassHdr = uint4(activeBatch * (subDisp.w & 0xFFFFu), activeBatch * (subDisp.w >> 16), v0, p0);
            }
        }
    }
    GroupMemoryBarrierWithGroupSync();

    uint4 bcastHdr = gs_grassHdr;
    bool validCounts = (bcastHdr.x != 0u) && (bcastHdr.y != 0u) &&
                       (bcastHdr.x <= 128u) && (bcastHdr.y <= 128u);
    uint emitV = validCounts ? bcastHdr.x : 0u;
    uint emitP = validCounts ? bcastHdr.y : 0u;

    NvFolMeshletDispatch disp = (NvFolMeshletDispatch)0;
    if (validCounts)
    {
        if (packShift == 0u)
        {
            disp = nv_fol_unpack_uniform_disp(gs_grassSub[0], gtid, primTableBase);
        }
        else
        {
            uint localSubIdxV = gtid / bcastHdr.z;
            uint localSubIdxP = gtid / bcastHdr.w;
            disp = nv_fol_unpack_packed_sub(
                gs_grassSub[localSubIdxV], gs_grassSub[localSubIdxP], gtid, emitV, emitP, localSubIdxV, localSubIdxP, primTableBase);
        }
    }

    GrassVertexOut vOut = (GrassVertexOut)0;
    if (gtid < emitV)
    {
    // 3. Batch & Chunk Metadata
    ByteAddressBuffer drawBatchBuf   = nv_fol_raw_srv_byteoff(table1Bytes, NV_GRASS_T1_BATCH);
    ByteAddressBuffer chunkMetaBuf   = nv_fol_raw_srv_byteoff(table0Bytes, 2848u);
    ByteAddressBuffer terrainTileTbl = nv_fol_raw_srv_byteoff(table0Bytes, 1920u);
    ByteAddressBuffer grassGlobalCbv = nv_fol_raw_srv_byteoff(table0Bytes, 2528u);
    RageCBV           matCbv         = nv_fol_cbv_byteoff(table2Bytes, 0u);

    uint batchIdx     = drawBatchBuf.Load(20u);
    uint chunkIdx     = chunkMetaBuf.Load((batchIdx * 48u) | 8u) >> 16;
    uint batchTileIdx = chunkMetaBuf.Load(batchIdx * 48u + 24u) >> 16;
    uint tileBaseByte = batchTileIdx * 912u;

    // 4. Vertex Fetch (tex0/tex1/tex2/tex5 assembled AFTER wind loop -> 0 vertex-LDS spill!)
    uint vertIdx = nv_fol_load_vertex_index(meshletBuf, disp.vertByteBase, disp.localVertIdx);
    NvFolGeomHeader geomHdr = nv_fol_load_geom_header();

    float3 localPos = nv_fol_decode_quantized_pos(geomHdr, vertIdx);

    float3 localN, localT;
    float  bitanSign;
    nv_fol_decode_tangent_frame(geomHdr, vertIdx, true, localN, localT, bitanSign);

    float4 col1 = float4(0.0f, 0.0f, 0.0f, 0.0f);
#if (NV_GRASS_WIND_MODE != 0) || NV_GRASS_HAS_TRAMPLE
    {
        uint col1Base   = (geomHdr.streamDescs.y >> 7) & 0x1FFFFFCu;
        uint col1Stride = (geomHdr.streamDescs.y >> 3) & 60u;
        uint col1Addr   = col1Base + col1Stride * vertIdx;
        if ((geomHdr.streamDescs.y & 15u) == 6u)
        {
            uint c = rage_load_t3<uint>(col1Addr);
            col1 = float4(
                (float)(c & 255u),
                (float)((c >> 8) & 255u),
                (float)((c >> 16) & 255u),
                (float)(c >> 24)) / 255.0f;
        }
        else
        {
            col1 = rage_load_t3<float4>(col1Addr);
        }
    }
#endif

    uint  col2Raw = rage_load_t3<uint>(((geomHdr.col2Desc >> 3) & 60u) * vertIdx + ((geomHdr.col2Desc >> 7) & 0x1FFFFFCu));
    float col2R   = (float)(col2Raw & 255u) / 255.0f;
    float col2G   = (float)((col2Raw >> 8) & 255u) / 255.0f;
    float col2B   = (float)((col2Raw >> 16) & 255u) / 255.0f;

    // 5. Instance Unpack & Tilt-Yaw Orientation Matrix M
    uint4 tileHdr = terrainTileTbl.Load4(tileBaseByte + 124u);
    uint  nonUniformScaleFlag = tileHdr.x;
    float bladeMinH           = asfloat(tileHdr.y);
    float bladeMaxH           = asfloat(tileHdr.z);
    int   numTerrainTiles     = asint(tileHdr.w);

    ByteAddressBuffer visInstIdxBuf = nv_fol_raw_srv_byteoff(table1Bytes, NV_GRASS_T1_VIS_IDX);
    ByteAddressBuffer instDataBuf   = nv_fol_raw_srv_byteoff(table1Bytes, NV_GRASS_T1_INST);
    ByteAddressBuffer chunkBuf      = nv_fol_raw_srv_byteoff(table0Bytes, 928u);
    ByteAddressBuffer yawDirBuf     = nv_fol_raw_srv_byteoff(table0Bytes, 256u);

    uint  visInstPacked = visInstIdxBuf.Load(disp.instIdx << 2);
    uint  instSlot      = visInstPacked & 0xFFFFu;
    float instFade      = (float)((visInstPacked >> 16) & 255u) * 0.00392156886f;

    uint   chunkOff    = chunkIdx << 6;
    float3 chunkMin    = chunkBuf.Load<float3>(chunkOff + 0u);
    float3 chunkScale  = chunkBuf.Load<float3>(chunkOff + 12u);
    float2 scaleMinMax = chunkBuf.Load<float2>(chunkOff + 28u);

    uint4  instW   = instDataBuf.Load4(instSlot << 4);
    float3 instPos = float3(
        (float)(instW.x & 0xFFFFu) * 1.52590219e-05f * chunkScale.x + chunkMin.x,
        (float)(instW.x >> 16)     * 1.52590219e-05f * chunkScale.y + chunkMin.y,
        (float)(instW.y & 0xFFFFu) * 1.52590219e-05f * chunkScale.z + chunkMin.z);

    float3 tintRgb = float3(
        (float)(instW.z & 255u) * 0.00392156886f,
        (float)((instW.z >> 8) & 255u) * 0.00392156886f,
        (float)((instW.z >> 16) & 255u) * 0.00392156886f);
    float scaleZ = max(0.0f,
        ((float)(instW.z >> 24) * 0.00392156886f) * (scaleMinMax.y - scaleMinMax.x) + scaleMinMax.x);
    float scaleXY = (nonUniformScaleFlag == 0u) ? scaleZ : 1.0f;

    uint   yawOff = (((instW.w >> 8) & 255u) % 72u) * 48u;
    float3 yawR0  = yawDirBuf.Load<float3>(yawOff + 0u);
    float3 yawR1  = yawDirBuf.Load<float3>(yawOff + 16u);
    float3 yawR2  = yawDirBuf.Load<float3>(yawOff + 32u);

    float  nx    = (float)((instW.y >> 16) & 255u) * 0.00784313772f - 1.0f;
    float  ny    = (float)(instW.y >> 24)          * 0.00784313772f - 1.0f;
    float  nz    = sqrt(max(9.99999975e-05f, 1.0f - nx * nx - ny * ny));
    float3 instN = float3(nx, ny, nz);

    float3 M0, M1, M2;
    nv_grass_build_tilt_matrix(instN, yawR0, yawR1, yawR2, M0, M1, M2);

    float  scaledZ      = localPos.z * scaleZ;
    float3 localXYWorld = (localPos.x * scaleXY) * M0 + (localPos.y * scaleXY) * M1;
    float3 restOffset   = localXYWorld + scaledZ * M2;
    float3 vertWorld0   = instPos + restOffset;
    float3 baseClumpPos = float3(instPos.x + localXYWorld.x, instPos.y + localXYWorld.y, vertWorld0.z);
    float3 clumpPos     = baseClumpPos;
    float  scaledBladeH = bladeMaxH * scaleZ;

    // 6. Optional Blade Pivot Lookup
#if NV_GRASS_HAS_TRAMPLE
#if NV_GRASS_WIND_MODE == 1
    uint2 trampleHdr = matCbv.Load2(216u);
#elif NV_GRASS_WIND_MODE == 2
    uint2 trampleHdr = matCbv.Load2(132u);
#else
    uint2 trampleHdr = matCbv.Load2(192u);
#endif
    uint  trampleAllowStiff = trampleHdr.x;
    float trampleStiffness  = asfloat(trampleHdr.y);

    if (trampleAllowStiff != 0u)
    {
        Buffer<float4> pivotBuf = nv_fol_typed_f4_byteoff(table1Bytes, NV_GRASS_T1_PIVOT);
        int pivotIdx = (int)(col1.a * 255.0f + 0.5f);
        float2 piv = pivotBuf.Load(pivotIdx).xy * scaleXY;
        clumpPos = instPos + piv.x * M0 + piv.y * M1;
        clumpPos.z += scaledZ * M2.z;
    }
#endif

    // 7. Flatten / Cut / Burn Mask Lookup (terrain normal & tex0/1/2/5 deferred until AFTER wind loop!)
    NvGrassFlattenResult flatRes = nv_grass_eval_flatten_mask(
        clumpPos, instPos, scaledBladeH, table1Bytes, grassGlobalCbv);

    float windSheenOut = 0.0f;
#if NV_GRASS_WIND_MODE == 0
    (void)bladeMinH;
    (void)col2G;
    (void)col2B;

    float3 currPos = vertWorld0;
    if (flatRes.isCulled)
    {
        currPos.z = -10000.0f;
    }

    ByteAddressBuffer chunkMatBuf = nv_fol_raw_srv_byteoff(table1Bytes, NV_GRASS_T1_CHUNKMAT);
    RageCBV           camCbv      = nv_fol_cbv_byteoff(table1Bytes, NV_GRASS_T1_CAMCBV);
    ByteAddressBuffer mvCbv       = nv_fol_raw_srv_byteoff(table1Bytes, NV_GRASS_T1_MV);
    float2            mvScale     = mvCbv.Load<float2>(68u);

    precise float3 currCamRel = chunkMatBuf.Load<float3>(0u)  * currPos.x
                              + chunkMatBuf.Load<float3>(16u) * currPos.y
                              + chunkMatBuf.Load<float3>(32u) * currPos.z
                              + chunkMatBuf.Load<float3>(48u);
    precise float4 clipPos    = camCbv.Load<float4>(352u) * currCamRel.x
                              + camCbv.Load<float4>(368u) * currCamRel.y
                              + camCbv.Load<float4>(384u) * currCamRel.z
                              + camCbv.Load<float4>(400u);

    float3 prevCamRel = chunkMatBuf.Load<float3>(64u)  * vertWorld0.x
                      + chunkMatBuf.Load<float3>(80u)  * vertWorld0.y
                      + chunkMatBuf.Load<float3>(96u)  * vertWorld0.z
                      + chunkMatBuf.Load<float3>(112u);
    float4 vpP0 = camCbv.Load<float4>(416u);
    float4 vpP1 = camCbv.Load<float4>(432u);
    float4 vpP2 = camCbv.Load<float4>(448u);
    float4 vpP3 = camCbv.Load<float4>(464u);
    float  prevClipX = vpP0.x * prevCamRel.x + vpP1.x * prevCamRel.y + vpP2.x * prevCamRel.z + vpP3.x;
    float  prevClipY = vpP0.y * prevCamRel.x + vpP1.y * prevCamRel.y + vpP2.y * prevCamRel.z + vpP3.y;
    float  prevClipW = vpP0.w * prevCamRel.x + vpP1.w * prevCamRel.y + vpP2.w * prevCamRel.z + vpP3.w;

    vOut.clipDist = (currPos.z < -5000.0f) ? -1.0f : 0.0f;
    vOut.clipPos  = clipPos;
    vOut.tex4     = float2((prevClipX * 0.5f) * mvScale.x, (-0.5f * prevClipY) * mvScale.y);
    vOut.tex6     = currPos;
    vOut.tex7     = prevClipW;

#else // NV_GRASS_WIND_MODE == 1, 2, or 3
    // 8. Strictly Sequential 2-Frame [loop] (only currPosOut + prevTex4/tex7 + windSheenOut live!)
    float3 currPosOut = float3(0.0f, 0.0f, 0.0f);
    [loop]
    for (uint frame = 0u; frame < 2u; ++frame)
    {
        bool   isPrev = (frame != 0u);
        float3 pos    = vertWorld0;

        ByteAddressBuffer timeCbv = nv_fol_raw_srv_byteoff(table0Bytes, 1760u);
        float frameTime = timeCbv.Load<float>(isPrev ? 1548u : 1544u);

#if NV_GRASS_WIND_MODE == 2
        float  procWindStrength = matCbv.Load<float>(68u);
        float4 procSpdFreq      = matCbv.Load<float4>(80u);
        float2 procAmp          = matCbv.Load<float2>(96u);

        float phaseBase = (col1.g * NV_FOL_TWO_PI + instPos.z)
                        + (nv_fol_frac_clamped(instPos.x * 0.100000001f)
                         + nv_fol_frac_clamped(instPos.y * 0.100000001f)
                         + nv_fol_frac_clamped(instPos.x * 10.0f)
                         + nv_fol_frac_clamped(instPos.y * 10.0f)) * NV_FOL_TWO_PI;
        float windMask   = (flatRes.strength <= 0.850000024f) ? 0.25f : 0.0f;
        float bendWeight = (procWindStrength * windMask) * min(col1.r, saturate(scaledZ * 2.0f));

        float3 dynW   = nv_fol_eval_dynamic_wind_field(baseClumpPos, table0Bytes, 0.0f, isPrev, g_s0, false);
        float3 bentUp = nv_grass_eval_proc_bent_up(dynW, frameTime, phaseBase, bendWeight, M0, M2, procSpdFreq, procAmp);
        pos = instPos + localXYWorld + scaledZ * bentUp;

#else // WIND_MODE == 1 or 3
        uint  grassFlags    = grassGlobalCbv.Load(0u);
        bool  useAltAttr    = (((grassFlags >> 1) & 1u) != 0u);
        float flutterWeight = useAltAttr ? col2B : col1.b;
        uint  attrBits      = asuint(useAltAttr ? col1.a : col1.g);

        Texture2D<float4> gustTex  = nv_fol_tex2d_byteoff(table0Bytes, 3840u);
        Texture1D<float4> curveTex = nv_fol_tex1d_byteoff(table1Bytes, NV_GRASS_T1_CURVETEX);

#if NV_GRASS_WIND_MODE == 1
        float3 windVec = matCbv.Load<float3>(80u);
#else
        float  fluidAlphaScale = matCbv.Load<float>(160u);
        float3 windVec = nv_fol_eval_dynamic_wind_field(baseClumpPos, table0Bytes, fluidAlphaScale, isPrev, g_s0, true);
#endif

        float  windLenSq = dot(windVec, windVec);
        float  windSpeed = sqrt(windLenSq);
        float3 windDir   = (windLenSq > 0.00100000005f)
            ? (windVec * rsqrt(windLenSq)) : float3(0.0f, 0.0f, 0.0f);

        // Pass 1: Micro-flutter (exact skip when col1.r == 0)
        float3 flDisp = float3(0.0f, 0.0f, 0.0f);
#if NV_GRASS_HAS_FLUTTER
        uint flutterEnable = matCbv.Load(68u);
        if (flutterEnable != 0u && col1.r != 0.0f)
        {
            NvGrassFlutterParams fp;
#if NV_GRASS_WIND_MODE == 1
            fp.spdRange   = matCbv.Load<float2>(104u);
            float4 f112   = matCbv.Load<float4>(112u);
            float4 f128   = matCbv.Load<float4>(128u);
            fp.freq       = f112.xy;
            fp.ampZ       = f112.zw;
            fp.ampX       = f128.xy;
            fp.ampY       = f128.zw;
            fp.phaseScale = matCbv.Load<float>(144u);
#else
            float4 f80    = matCbv.Load<float4>(80u);
            float4 f96    = matCbv.Load<float4>(96u);
            float3 f112   = matCbv.Load<float3>(112u);
            fp.spdRange   = f80.xy;
            fp.freq       = f80.zw;
            fp.ampZ       = f96.xy;
            fp.ampX       = f96.zw;
            fp.ampY       = f112.xy;
            fp.phaseScale = f112.z;
#endif
            float2 flBaseUV, flDir;
            nv_grass_pcg4_uv_dir(instPos, attrBits, flBaseUV, flDir);

            flDisp = nv_grass_eval_gust_flutter(
                windSpeed, frameTime, col1.r, flBaseUV, flDir, M0, M1, M2, fp, gustTex, curveTex);
        }
#endif

        // Pass 2: Clump bend + wave map (exact skip when flatRes.strength > 0.85f!)
        float  bendAmt = 0.0f;
        float3 bendDir = windDir;
        bool   allowWindBend = (flatRes.strength <= 0.850000024f);

#if NV_GRASS_WIND_MODE == 1
        uint gustBendEnable = matCbv.Load(148u);
#else
        uint gustBendEnable = matCbv.Load(124u);
#endif

        if (gustBendEnable != 0u && allowWindBend)
        {
            NvGrassGustBendParams gp;
#if NV_GRASS_WIND_MODE == 1
            gp.spdRange   = matCbv.Load<float2>(152u);
            float4 g160   = matCbv.Load<float4>(160u);
            gp.freq       = g160.xy;
            gp.amp        = g160.zw;
            float2 g176   = matCbv.Load<float2>(176u);
            gp.phaseScale = g176.x;
            gp.bendBias   = g176.y;
#else
            float4 g128   = matCbv.Load<float4>(128u);
            float4 g144f  = matCbv.Load<float4>(144u);
            gp.spdRange   = g128.xy;
            gp.freq       = g128.zw;
            gp.amp        = g144f.xy;
            gp.phaseScale = g144f.z;
            gp.bendBias   = g144f.w;
#endif
            float2 gbBaseUV, gbDir;
            nv_grass_pcg4_uv_dir(instPos + M2, attrBits, gbBaseUV, gbDir);

            nv_grass_eval_gust_bend(
                windDir, windSpeed, frameTime, flutterWeight,
                instPos, localPos.z, bladeMinH, bladeMaxH, gbBaseUV, gbDir,
                grassFlags, isPrev, table0Bytes, grassGlobalCbv, gp, gustTex, curveTex,
                bendAmt, bendDir);
        }

        float3 bentRaw = allowWindBend ? (M2 + bendDir * bendAmt) : M2;
        float3 bentUp  = nv_grass_safe_normalize3(bentRaw);
        pos = (instPos + flDisp) + (localXYWorld + scaledZ * bentUp);

        if (!isPrev)
        {
#if NV_GRASS_WIND_MODE == 1
            float windSheenScale = matCbv.Load<float>(196u);
#else
            float windSheenScale = matCbv.Load<float>(172u);
#endif
            float2 sheenSpd = grassGlobalCbv.Load<float2>(204u);
            float  sheenMul = grassGlobalCbv.Load<float>(216u);
            float  shNum    = windSpeed - sheenSpd.x;
            float  shT      = saturate((shNum == 0.0f) ? 0.0f : (shNum / (sheenSpd.y - sheenSpd.x)));
            float  viewFac  = 1.0f;
            if ((grassFlags & 8u) != 0u)
            {
#if NV_GRASS_HAS_FLUTTER
                float  angDeg = 90.0f - grassGlobalCbv.Load<float>(212u);
                float  cosDen = max(0.00100000005f, abs(cos((angDeg * 0.00277777761f) * NV_FOL_TWO_PI)));
                float3 flNorm = nv_grass_safe_normalize3(flDisp);
                viewFac = saturate(abs(dot(flNorm, bentRaw)) / cosDen);
#else
                viewFac = 0.0f;
#endif
            }
            float windSheen = (windSheenScale * sheenMul) * shT * viewFac;
            windSheenOut = nv_grass_q16(windSheen);
        }
#endif // WIND_MODE == 2 vs 1/3

        // Trample + Flatten for this single frame
#if NV_GRASS_HAS_TRAMPLE
        float heightRamp       = saturate((scaledBladeH - 0.100000001f) * 4.99999952f);
        float shortGrassFactor = saturate(1.0f - (scaledBladeH - 0.100000001f) * 4.99999952f);
        float tallGrassFactor  = saturate((scaledBladeH - 0.25f) * 2.85714269f);

        if (shortGrassFactor < 1.0f)
        {
            float3 projOnGround = vertWorld0 - dot(restOffset, instN) * instN;
#if NV_GRASS_WIND_MODE == 1
            float trampleHeightOvr = matCbv.Load<float>(284u);
#elif NV_GRASS_WIND_MODE == 2
            float trampleHeightOvr = matCbv.Load<float>(188u);
#else
            float trampleHeightOvr = matCbv.Load<float>(252u);
#endif
            pos = nv_grass_eval_trample_frame(
                pos, instPos, clumpPos, projOnGround, instN, localN, scaledZ,
                col2G, col2B, tallGrassFactor, shortGrassFactor, heightRamp,
                trampleAllowStiff, trampleStiffness, trampleHeightOvr,
                tileBaseByte,
                isPrev ? 1280u : 1376u,
                isPrev ? 60u   : 20u,
                isPrev ? 64u   : 24u,
                isPrev ? 40u   : 0u,
                isPrev ? 44u   : 4u,
                table0Bytes, terrainTileTbl, grassGlobalCbv);
        }

        if (flatRes.isCulled)
        {
            if (!isPrev)
            {
                pos.z = -10000.0f;
            }
        }
        else
        {
            float flattenStrengthScale = matCbv.Load<float>(64u);
            float flattenAmt = (flattenStrengthScale * flatRes.strength) * saturate(col2B * 2.0999999f);
            if (flattenAmt != 0.0f)
            {
                pos = nv_grass_apply_flatten_bend(
                    pos, instPos, instN, flatRes.flatDir, scaledZ, shortGrassFactor, flatRes.isBurnNoLift, flattenAmt);
            }
        }
#else
        if (!isPrev && flatRes.isCulled)
        {
            pos.z = -10000.0f;
        }
#endif

        // Project & Emit for this single frame
        ByteAddressBuffer chunkMatBuf = nv_fol_raw_srv_byteoff(table1Bytes, NV_GRASS_T1_CHUNKMAT);
        RageCBV           camCbv      = nv_fol_cbv_byteoff(table1Bytes, NV_GRASS_T1_CAMCBV);

        if (!isPrev)
        {
            currPosOut = pos;
        }
        else
        {
            float3 prevCamRel = chunkMatBuf.Load<float3>(64u)  * pos.x
                              + chunkMatBuf.Load<float3>(80u)  * pos.y
                              + chunkMatBuf.Load<float3>(96u)  * pos.z
                              + chunkMatBuf.Load<float3>(112u);
            float4 vpP0 = camCbv.Load<float4>(416u);
            float4 vpP1 = camCbv.Load<float4>(432u);
            float4 vpP2 = camCbv.Load<float4>(448u);
            float4 vpP3 = camCbv.Load<float4>(464u);
            float  prevClipX = vpP0.x * prevCamRel.x + vpP1.x * prevCamRel.y + vpP2.x * prevCamRel.z + vpP3.x;
            float  prevClipY = vpP0.y * prevCamRel.x + vpP1.y * prevCamRel.y + vpP2.y * prevCamRel.z + vpP3.y;
            float  prevClipW = vpP0.w * prevCamRel.x + vpP1.w * prevCamRel.y + vpP2.w * prevCamRel.z + vpP3.w;

            ByteAddressBuffer mvCbv = nv_fol_raw_srv_byteoff(table1Bytes, NV_GRASS_T1_MV);
            float2 mvScale = mvCbv.Load<float2>(68u);
            vOut.tex4 = float2((prevClipX * 0.5f) * mvScale.x, (-0.5f * prevClipY) * mvScale.y);
            vOut.tex7 = prevClipW;
        }
    }

    // Project curr frame AFTER loop
    {
        ByteAddressBuffer chunkMatBuf = nv_fol_raw_srv_byteoff(table1Bytes, NV_GRASS_T1_CHUNKMAT);
        RageCBV           camCbv      = nv_fol_cbv_byteoff(table1Bytes, NV_GRASS_T1_CAMCBV);
        precise float3 currCamRel = chunkMatBuf.Load<float3>(0u)  * currPosOut.x
                                  + chunkMatBuf.Load<float3>(16u) * currPosOut.y
                                  + chunkMatBuf.Load<float3>(32u) * currPosOut.z
                                  + chunkMatBuf.Load<float3>(48u);
        precise float4 clipPos    = camCbv.Load<float4>(352u) * currCamRel.x
                                  + camCbv.Load<float4>(368u) * currCamRel.y
                                  + camCbv.Load<float4>(384u) * currCamRel.z
                                  + camCbv.Load<float4>(400u);
        vOut.clipDist = (currPosOut.z < -5000.0f) ? -1.0f : 0.0f;
        vOut.clipPos  = clipPos;
        vOut.tex6     = currPosOut;
    }
#endif // WIND_MODE != 0

    // 9. Terrain Normal & Final Vertex Output Assembly AFTER wind loop (0 vertex-LDS spill, 1 tight emit BB!)
    {
        ByteAddressBuffer chunkMatBuf = nv_fol_raw_srv_byteoff(table1Bytes, NV_GRASS_T1_CHUNKMAT);
        RageCBV           camCbv      = nv_fol_cbv_byteoff(table1Bytes, NV_GRASS_T1_CAMCBV);

        float3 camPosRel = chunkMatBuf.Load<float3>(0u)  * baseClumpPos.x
                         + chunkMatBuf.Load<float3>(16u) * baseClumpPos.y
                         + chunkMatBuf.Load<float3>(32u) * baseClumpPos.z
                         + chunkMatBuf.Load<float3>(48u);
        float3 viewPos   = camCbv.Load<float3>(0u)  * camPosRel.x
                         + camCbv.Load<float3>(16u) * camPosRel.y
                         + camCbv.Load<float3>(32u) * camPosRel.z
                         + camCbv.Load<float3>(48u);
        float  viewDist  = sqrt(dot(viewPos, viewPos));

        float3 terrainN = nv_grass_eval_terrain_normal(
            clumpPos, viewDist, tileBaseByte, numTerrainTiles, terrainTileTbl, grassGlobalCbv);

#if NV_GRASS_WIND_MODE == 0
        float2 mat104 = matCbv.Load<float2>(104u);
        float  terrainNRemapScale = mat104.x;
        float  terrainNormalBlend = mat104.y;
#elif NV_GRASS_WIND_MODE == 1
        float  terrainNRemapScale = matCbv.Load<float>(188u);
        float  terrainNormalBlend = matCbv.Load<float>(192u);
#elif NV_GRASS_WIND_MODE == 2
        float2 mat104 = matCbv.Load<float2>(104u);
        float  terrainNRemapScale = mat104.x;
        float  terrainNormalBlend = mat104.y;
#else
        float2 mat164 = matCbv.Load<float2>(164u);
        float  terrainNRemapScale = mat164.x;
        float  terrainNormalBlend = mat164.y;
#endif

        float3 upBlend = nv_grass_safe_normalize3(
            float3(M2.x + terrainN.x * terrainNormalBlend, M2.y + terrainN.y * terrainNormalBlend, M2.z));
        float3 frameY = cross(upBlend, M0);
        float3 frameX = cross(frameY, upBlend);

        float3 worldN = nv_grass_safe_normalize3(localN.x * frameX + localN.y * frameY + localN.z * upBlend);
        float3 worldT = nv_grass_safe_normalize3(localT.x * frameX + localT.y * frameY + localT.z * upBlend);

        float3 tintFinal  = lerp(float3(1.0f, 1.0f, 1.0f), tintRgb * tintRgb, col2R);
        float3 blendInstN = nv_grass_safe_normalize3(
            float3(instN.x + terrainN.x * terrainNormalBlend, instN.y + terrainN.y * terrainNormalBlend, instN.z));
        float2 octN = nv_grass_oct_encode_unorm(blendInstN);

        vOut.tex0 = uint4(
            f32tof16(tintFinal.r) | (f32tof16(tintFinal.g) << 16),
            f32tof16(tintFinal.b) | (f32tof16(instFade) << 16),
            f32tof16(octN.y)      | (f32tof16(octN.x) << 16),
            f32tof16(bitanSign) << 16);
        vOut.tex1 = float4(nv_grass_q16(worldN.x), nv_grass_q16(worldN.y), nv_grass_q16(worldN.z), windSheenOut);
        vOut.tex2 = float4(
            nv_grass_q16(worldT.x),
            nv_grass_q16(worldT.y),
            nv_grass_q16(worldT.z),
            nv_grass_q16((terrainN.z - 0.5f) * terrainNRemapScale));
        vOut.tex5 = nv_fol_decode_uv0(geomHdr, vertIdx);
    }
    } // gtid < emitV

    uint3 triOut = uint3(0u, 0u, 0u);
    if (gtid < emitP)
    {
        triOut = nv_fol_load_triangle_indices(
            meshletBuf, disp.primTableBase, disp.primStart,
            disp.localPrimIdx, disp.primVertOffset, emitV);
    }

    SetMeshOutputCounts(emitV, emitP);
    if (gtid < emitP)
    {
        tris[gtid] = triOut;
    }
    if (gtid < emitV)
    {
        verts[gtid] = vOut;
    }
}
