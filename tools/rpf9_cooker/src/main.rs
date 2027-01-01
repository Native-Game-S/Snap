#![allow(dead_code)]

mod addrlib;
mod bcpack;
mod cityhash;
mod cook_geom;
mod cook_input_icons;
mod cook_mod;
mod cook_pc_ui_prefabs;
mod cook_rsc;
mod cook_shaders;
mod cook_ttpf;
mod cook_ttpf_v2;
mod pc_input_icons_def;
mod pc_ovl_builder;
mod pc_ovl_format;
mod pc_v2_layout;
mod repack_deflate;
mod rpf9;
mod sha256;
mod sidecar;
mod tfit2;

use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::time::Instant;

/// Microsoft D3D12 Agility SDK 1.621.0 exports (`tools/rpf9_cooker.exe` -> `..\d3d12\D3D12Core.dll`).
/// Required on Windows 10 so `D3D12SerializeVersionedRootSignature` in `cook-shaders` loads the
/// bundled Agility SDK `D3D12Core.dll` (SM 6.6 `*_HEAP_DIRECTLY_INDEXED` root signature flags `0xc00`)
/// instead of the inbox Windows 10 runtime which rejects flags `0xc01` with `E_INVALIDARG`.
#[cfg(not(test))]
mod agility_sdk_exports {
    #[repr(transparent)]
    pub struct AgilitySdkPath(*const u8);
    unsafe impl Sync for AgilitySdkPath {}

    #[unsafe(no_mangle)]
    #[used]
    pub static D3D12SDKVersion: u32 = 621;

    #[unsafe(no_mangle)]
    #[used]
    pub static D3D12SDKPath: AgilitySdkPath = AgilitySdkPath(c"..\\d3d12\\".as_ptr().cast());

    #[unsafe(link_section = ".drectve")]
    #[used]
    static D3D12_AGILITY_EXPORTS: [u8; 56] =
        *b" /EXPORT:D3D12SDKVersion,DATA /EXPORT:D3D12SDKPath,DATA ";
}

#[derive(Parser)]
#[command(
    name = "rpf9_cooker",
    about = "snap Install-Time PC Asset Cooker"
)]
struct Cli {
    /// Path to original untouched game_scarlett_master.exe.bak (read-only, for TFIT2 tables)
    #[arg(
        long,
        global = true,
        default_value = r"game_scarlett_master.exe.bak"
    )]
    exe: PathBuf,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Cook one RPF9 archive into a PC-native unencrypted linear-texture RPF9 archive
    /// (optionally emitting its DXR geometry sidecar `.g6rg` in the exact same single pass)
    CookFile {
        src: PathBuf,
        dst: PathBuf,
        #[arg(long, default_value_t = 1)]
        level: i32,
        #[arg(long, default_value_t = 6)]
        threads: usize,
        /// Optional output `.g6rg` sidecar path for fused single-pass Step 2 + Step 4 cooking
        #[arg(long)]
        geom_dst: Option<PathBuf>,
        /// Canonical top-level archive key (required when --geom-dst is set, e.g. `levels.rpf`)
        #[arg(long)]
        top_key: Option<String>,
        /// Compression codec for fused `.g6rg` geometry blobs (`zstd` [v2 default] or `zlib` [v1])
        #[arg(long, default_value = "zstd")]
        geom_codec: String,
        /// Compression level for fused `.g6rg` geometry blobs (default 19 for zstd; 1..9 for zlib)
        #[arg(long, default_value_t = 19)]
        geom_level: i32,
        /// Emit legacy on-disk `IB_SWAPPED_R16` (default false = v2 derives swapped R16 at runtime)
        #[arg(long, default_value_t = false, action = clap::ArgAction::Set)]
        include_swapped_ib: bool,
    },
    /// Cook one TTPF (RDS5+ETPF) tiled texture pack into PC-linear Zlib TTPF (decodes BCPack & detiles offline)
    CookTtpf {
        src: PathBuf,
        dst: PathBuf,
        #[arg(long, default_value_t = 1)]
        level: i32,
        #[arg(long, default_value_t = 6)]
        threads: usize,
    },
    /// [Explicit opt-in, non-default] Cook one raw Xbox TTPF (`ETPF[7]=0x00`) into PC Native v2 TTPF
    /// (`ETPF[7]=0x52` + `G6T2 v2` + `pc_lut32` + level-aligned RDS5 chunks) with mandatory pre-publish verification
    CookTtpfV2 {
        src: PathBuf,
        dst: PathBuf,
        /// Compression codec for RDS5 texture chunks: `zstd` (default, `G6T2.flags=3`) or `zlib` (`flags=1`)
        #[arg(long, default_value = "zstd")]
        codec: String,
        /// Compression level (defaults to 15 for `zstd`, 1 for `zlib`)
        #[arg(long)]
        level: Option<i32>,
        #[arg(long, default_value_t = 6)]
        threads: usize,
        /// Optional isolated v2 checkpoint file written ONLY after verified atomic publish
        #[arg(long)]
        checkpoint_file: Option<PathBuf>,
        /// Token written into `--checkpoint-file` (must be non-empty when `--checkpoint-file` is set)
        #[arg(long, default_value = "pc_v2_done")]
        checkpoint_token: String,
    },
    /// [Explicit opt-in, non-default] Independently open, validate, decompress and read back a PC Native v2 TTPF
    /// (`ETPF[7]=0x52` + `G6T2 v2`); optionally compares every level/slice/mip/row against raw Xbox `--orig`
    VerifyTtpfV2 {
        cooked_v2: PathBuf,
        /// Optional untouched raw Xbox source `.ttpf` for full byte-for-byte payload comparison
        #[arg(long)]
        orig: Option<PathBuf>,
        /// Optional path to write the detailed per-texture verification report
        #[arg(long)]
        report_out: Option<PathBuf>,
    },
    /// Cook all .ttpf files recursively from src_root into dst_root preserving relative directory layout (legacy 0x50)
    CookAllTtpf {
        src_root: PathBuf,
        dst_root: PathBuf,
        #[arg(long, default_value_t = 1)]
        level: i32,
        #[arg(long, default_value_t = 6)]
        threads: usize,
        /// Optional checkpoint directory for per-file `ttpf_<safe_key>.done` resume markers
        #[arg(long)]
        checkpoint_dir: Option<PathBuf>,
        /// Token written into and required by each per-file checkpoint marker
        #[arg(long, default_value = "done")]
        checkpoint_token: String,
    },
    /// Cook all raw Xbox .ttpf files recursively into PC Native v2 (`ETPF[7]=0x52` + `G6T2 v2`)
    /// with bounded-memory streaming, pre-publish structural validation, and atomic per-pack checkpoints
    CookAllTtpfV2 {
        src_root: PathBuf,
        dst_root: PathBuf,
        /// Compression codec for RDS5 texture chunks: `zstd` (default, `G6T2.flags=3`) or `zlib` (`flags=1`)
        #[arg(long, default_value = "zstd")]
        codec: String,
        /// Compression level (defaults to 15 for `zstd`, 1 for `zlib`)
        #[arg(long)]
        level: Option<i32>,
        #[arg(long, default_value_t = 6)]
        threads: usize,
        /// Optional checkpoint directory for per-file `ttpf_<safe_key>.done` resume markers
        #[arg(long)]
        checkpoint_dir: Option<PathBuf>,
        /// Token written into and required by each per-file checkpoint marker
        #[arg(long, default_value = "pc_v2_done")]
        checkpoint_token: String,
    },
    /// Independently validate all PC Native v2 .ttpf packs recursively under v2_root (header/G6T2/LUT + full chunk decompression + zero-padding check)
    VerifyAllTtpfV2 {
        v2_root: PathBuf,
        #[arg(long, default_value_t = 6)]
        threads: usize,
    },
    /// Parallel SHA-NI verification of original Xbox 1.0.2.1 inputs listed in `inputs.csv`
    VerifyInputs {
        inputs_csv: PathBuf,
        src_root: PathBuf,
        /// Optional resolved path for `game_scarlett_master.exe.bak`
        #[arg(long)]
        exe_path: Option<PathBuf>,
        /// Optional resumable `step1_verified.tsv` checkpoint file
        #[arg(long)]
        checkpoint_tsv: Option<PathBuf>,
        /// Number of parallel SHA-NI reader/hasher threads (1 for HDD, 2-4 for NVMe)
        #[arg(long, default_value_t = 3)]
        threads: usize,
    },
    /// Verify a cooked RPF9 archive
    VerifyCooked {
        rpf: PathBuf,
        #[arg(long)]
        dump_mip0: Option<PathBuf>,
    },
    /// Build HC-1 zero-bypass PC-linear texture sidecar (`rpf_textures_pc.pak`) from untouched original RPFs
    BuildSidecar {
        src_root: PathBuf,
        dst_pak: PathBuf,
        #[arg(long, default_value_t = 1)]
        level: i32,
        #[arg(long, default_value_t = 8)]
        threads: usize,
    },
    /// Build companion `rpf_textures_fast.idx` (G6FI v1 4 KiB sampled fast-hash index) for existing sidecar pak
    BuildFastIndex {
        src_root: PathBuf,
        pak: PathBuf,
        dst_idx: PathBuf,
        #[arg(long, default_value_t = 3)]
        threads: usize,
    },
    /// Fast TOC + header audit across a top-level RPF9
    Audit { rpf: PathBuf },
    /// Deep audit of sidecar texture coverage & near-misses
    AuditSidecar { rpf: PathBuf },
    /// Re-chunk already-cooked PC-linear RSCs to match RAGE 0x04efcaa0 4-block physical boundaries
    RepackCookedChunks {
        src: PathBuf,
        dst: PathBuf,
        #[arg(long, default_value_t = 1)]
        level: i32,
        #[arg(long, default_value_t = 8)]
        threads: usize,
    },
    /// Generate offline static SHA-256 verification manifest (`archive_rel_path -> sha256`) covering
    /// the exact RSA-2048 signed TOC spans (`0x01fb2380`) for all repacked PC RPF9 archives
    /// (supports both standalone `.rpf` and Phase 2/3 `.rpf.pc_ovl` when `--orig-root` is given)
    BuildSignatureManifest {
        assets_root: PathBuf,
        out_tsv: PathBuf,
        /// Optional read-only original Xbox root so `.rpf.pc_ovl` overlays are hashed via their virtual RPF9 view
        #[arg(long)]
        orig_root: Option<PathBuf>,
    },
    /// Offline self-check across all 64KB `.ttpf` textures (`orig_root` vs `cooked_root`):
    /// verifies every slice & mip of all multi-slice and single-slice 64KB textures, and checks
    /// byte-for-byte single-slice equivalence across pre/post snapshots
    Verify64kbTtpf {
        orig_root: PathBuf,
        cooked_root: PathBuf,
        #[arg(long)]
        save_single_hashes: Option<PathBuf>,
        #[arg(long)]
        compare_single_hashes: Option<PathBuf>,
        #[arg(long)]
        check_recook_single_exact: bool,
        #[arg(long, default_value_t = 8)]
        threads: usize,
    },
    /// Offline self-check across all `bit59 == 1` (`SW_4KB_S` multi-LOD packed cubemap) `.ttpf`
    /// textures (`orig_root` vs `cooked_root`), plus span audit across all textures
    Verify4kbPackedTtpf {
        orig_root: PathBuf,
        cooked_root: PathBuf,
        #[arg(long, default_value_t = 8)]
        threads: usize,
    },
    /// Dump a cooked `.ttpf` subresource `(tex_idx, slice, mip)` raw PC-linear bytes (with 16B header `w, h, fmt, len`)
    DumpTtpfSubresource {
        cooked_ttpf: PathBuf,
        tex_idx: usize,
        slice: u32,
        mip: u32,
        out_bin: PathBuf,
    },
    /// Cook or audit PC DXR geometry sidecar (`.g6rg`) from read-only original RPF9 archive
    CookGeomSidecar {
        /// Read-only original Xbox RPF9 archive (`...`)
        orig_rpf: PathBuf,
        /// Canonical top-level archive key (e.g. `levels.rpf`, `packs.rpf`, `pack/story000/story000.rpf`)
        #[arg(long)]
        top_key: String,
        /// Optional repacked PC RPF9 path in `assets/` for matching runtime sub-archive `@0x...` offsets
        #[arg(long)]
        assets_rpf: Option<PathBuf>,
        /// Output `.g6rg` sidecar path (omit for read-only audit/benchmark mode)
        #[arg(long)]
        dst: Option<PathBuf>,
        /// Optional file listing canonical sub-archive keys to include (Stage 5a subset)
        #[arg(long)]
        only_keys: Option<PathBuf>,
        /// Optional limit on number of sub-RPFs to sample (`先抽样`)
        #[arg(long)]
        max_sub_rpfs: Option<usize>,
        /// Compression codec (`zstd` [v2 default] or `zlib` [v1] or `raw`)
        #[arg(long, default_value = "zstd")]
        codec: String,
        #[arg(long, default_value_t = 19)]
        level: i32,
        #[arg(long, default_value_t = 8)]
        threads: usize,
        /// Emit legacy on-disk `IB_SWAPPED_R16` (default false = v2 derives swapped R16 at runtime)
        #[arg(long, default_value_t = false, action = clap::ArgAction::Set)]
        include_swapped_ib: bool,
    },
    /// Losslessly recompress an existing `.g6rg` (v1 or v2) to `.g6rg` v2 (strips redundant IB_SWAP + Zstd)
    RecompressG6rg {
        src: PathBuf,
        dst: PathBuf,
        /// Target codec (`zstd` default, `zlib`, or `raw`)
        #[arg(long, default_value = "zstd")]
        codec: String,
        /// Compression level (default 19 for zstd)
        #[arg(long, default_value_t = 19)]
        level: i32,
        /// Strip redundant on-disk `IB_SWAPPED_R16` and enable runtime pure-PC R16 winding swap
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        strip_swapped_ib: bool,
        #[arg(long, default_value_t = 12)]
        threads: usize,
        /// Number of uniformly sampled records to independently decode & byte-verify after SHA-256 block check
        #[arg(long, default_value_t = 500)]
        verify_samples: usize,
    },
    /// Native Rust decompression/compression microbenchmark on a real `.g6rg` sidecar file
    BenchG6rg {
        g6rg: PathBuf,
        #[arg(long, default_value_t = 2000)]
        samples: usize,
        /// Optional comma-separated Zstd levels to benchmark (e.g. `12,15,17,19`)
        #[arg(long, default_value = "")]
        zstd_levels: String,
    },
    /// Generate `pc_rt_geom_signatures.tsv` SHA-256 verification manifest for all `.g6rg` sidecars
    BuildGeomSignatureManifest {
        sidecar_dir: PathBuf,
        out_tsv: PathBuf,
    },
    /// Verify `.g6rg` sidecar against `pc_rt_geom_signatures.tsv` and optionally run tamper counter-example test
    VerifyGeomSidecar {
        g6rg: PathBuf,
        manifest_tsv: PathBuf,
        #[arg(long, default_value_t = false)]
        run_tamper_test: bool,
    },
    /// Offline cook `shaders.rpf` (`SGD0`/`SGD2` -> PC SM 6.6 DXIL, bake RectList GS + `G6PR` `RTS0` + `root_srv_slots[6]`)
    CookShaders {
        #[arg(long)]
        orig_shaders_rpf: PathBuf,
        #[arg(long)]
        dxil_pak: PathBuf,
        /// Optional clean-room override G6DX v2 pack (`shaders.w{64,32}.src.pak`): checked before `--dxil-pak`
        #[arg(long)]
        override_pak: Option<PathBuf>,
        #[arg(long)]
        emb_dxil_pak: Option<PathBuf>,
        #[arg(long)]
        manifest: PathBuf,
        #[arg(long)]
        out_rpf: PathBuf,
        #[arg(long)]
        out_sh0: Option<PathBuf>,
        #[arg(long)]
        out_sh1: Option<PathBuf>,
        #[arg(long, default_value_t = 3)]
        level: i32,
    },
    /// Verify a cooked `shaders.w*.rpf` archive (all PC DXIL chunks, 0 PRIV, G6PR RTS0 blobs, footer checksum)
    VerifyShaders {
        rpf: PathBuf,
    },
    /// Export deterministic build-time compute shader `comp_prog_hash (u64) -> shader_name` TSV (`G6CN1`)
    /// directly from a cooked `shaders.rpf` / `shaders.w32.rpf` (`G6PR` + `SGD0`/`SGD2` `tables[5]`)
    ExportCompNames {
        #[arg(long)]
        rpf: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
    /// Export deterministic build-time graphics program `gfx_prog_hash (u64) -> VS/MS|PS|GS shader names` TSV (`G6GN1`)
    /// directly from a cooked `shaders.rpf` / `shaders.w32.rpf` (`G6PR` + `SGD0`/`SGD2` effects/passes)
    ExportGfxNames {
        #[arg(long)]
        rpf: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
    /// Offline embed 100 original vector PC keycap & mouse icons (`pc.input_icons.<Sym>` +
    /// `platform_xbsx.input_icons.Main_Button_<100..199>`) into `input_icons.gfx` inside a cooked
    /// `data.rpf` (preserving all 38 Xbox icons and all other files untouched; never modifies `src`)
    CookInputIcons {
        src: PathBuf,
        dst: PathBuf,
        #[arg(long, default_value_t = 3)]
        level: i32,
    },
    /// Independently verify cooked `input_icons.gfx` inside a `data.rpf` (checks all 38 Xbox icons + all 100 PC icons)
    VerifyInputIcons {
        rpf: PathBuf,
    },
    /// Offline cook PC Settings UI `RBF0` prefabs (`< Value >` steppers without X/Y counters and
    /// right-aligned keycap/value column on `settings_list_item_value_link`) inside a cooked `data.rpf`
    CookPcUiPrefabs {
        src: PathBuf,
        dst: PathBuf,
        #[arg(long, default_value_t = 3)]
        level: i32,
    },
    /// Independently verify cooked PC Settings UI `RBF0` prefabs inside a `data.rpf`
    VerifyPcUiPrefabs {
        rpf: PathBuf,
    },
    /// Shrink an already-cooked PC RPF9 into a bit-exact `G6OV` v1 `.pc_ovl` read-only extent overlay
    /// backed by the unmodified original Xbox 1.0.2.1 archive (preserves exact virtual offsets & HC-1 signatures)
    ShrinkRpf9Overlay {
        cooked_rpf: PathBuf,
        orig_rpf: PathBuf,
        out_ovl: PathBuf,
        /// Canonical relative path inside assets/source (e.g. `pack/story000/story000.rpf`)
        #[arg(long)]
        rel_path: String,
        /// Optional pre-verified original Xbox archive SHA-256 hex (64 chars; computed if omitted)
        #[arg(long)]
        base_sha256: Option<String>,
        /// Number of virtual boundary/slice samples to byte-verify against `cooked_rpf` before publish
        #[arg(long, default_value_t = 1000)]
        verify_samples: usize,
    },
    /// Verify a `G6OV` v1 `.pc_ovl` file's metadata SHA-256, extent coverage, base size, and optional virtual byte equivalence
    VerifyPcOvl {
        ovl: PathBuf,
        orig_rpf: PathBuf,
        #[arg(long)]
        cooked_rpf: Option<PathBuf>,
        #[arg(long, default_value_t = 1000)]
        verify_samples: usize,
    },
    /// Phase 4: Losslessly expand a `G6OV` v1 `.pc_ovl` back into a standalone full RPF9 (1-click revert to independent mode)
    ExpandPcOvl {
        ovl: PathBuf,
        orig_rpf: PathBuf,
        out_rpf: PathBuf,
        #[arg(long, default_value_t = 500)]
        verify_samples: usize,
    },
    /// Phase 4A: Empirical evaluation of Scheme B-2 (inner-RSC extent mapping across all modified sub-RPFs)
    ProbeB2InnerRsc {
        base_cooked_rpf: PathBuf,
        orig_rpf: PathBuf,
        #[arg(long)]
        p3_ovl: Option<PathBuf>,
    },
    /// Phase 4A (Scheme B-2): Upgrade an existing `.pc_ovl` to map unmodified inner RSCs & zero gaps
    /// back to read-only original Xbox archive (100% bit-exact virtual view, zero runtime/signature changes)
    UpgradeOvlB2InnerRsc {
        in_ovl: PathBuf,
        orig_rpf: PathBuf,
        out_ovl: PathBuf,
        #[arg(long, default_value_t = 0)]
        min_base_bytes: u64,
        #[arg(long, default_value_t = 2000)]
        verify_samples: usize,
    },
    /// Phase 3 (Scheme A-3a): Losslessly recompress an existing PC Native v2 `.ttpf` archive to Zstd (`flags=3`) or zlib (`flags=1`)
    RecompressTtpfV2 {
        src: PathBuf,
        dst: PathBuf,
        #[arg(long, default_value = "zstd")]
        codec: String,
        #[arg(long, default_value_t = 15)]
        level: i32,
        #[arg(long, default_value_t = 12)]
        threads: usize,
    },
    /// Phase 3 (Scheme A-3a): Losslessly recompress all PC Native v2 `.ttpf` archives under `src_root` into `dst_root`
    RecompressAllTtpfV2 {
        src_root: PathBuf,
        dst_root: PathBuf,
        #[arg(long, default_value = "zstd")]
        codec: String,
        #[arg(long, default_value_t = 15)]
        level: i32,
        #[arg(long, default_value_t = 12)]
        threads: usize,
    },
    /// Phase 3 (Scheme A-3b): Probe or losslessly recompress modified RPF9 `codec=3` zlib chunks with `libdeflater L12`
    RecompressRpf9Deflate {
        cooked_rpf: PathBuf,
        out_rpf: PathBuf,
        /// Optional original Xbox RPF9 so unmodified entries are copied verbatim (preserving RSA-2048 & `.pc_ovl` eligibility)
        #[arg(long)]
        orig_rpf: Option<PathBuf>,
        #[arg(long, default_value_t = 12)]
        level: i32,
        #[arg(long, default_value_t = 12)]
        threads: usize,
        /// Keep every top-level entry at its exact original byte offset (zero-padding freed gaps so `.g6rg` keys stay 100% valid)
        #[arg(long, default_value_t = true)]
        preserve_top_offsets: bool,
        /// If set (>0), run non-destructive sample probe on up to N modified sub-RPFs without writing `out_rpf`
        #[arg(long, default_value_t = 0)]
        sample_only: usize,
    },
    /// Phase 3: Realign an offset-shifted `.pc_ovl` back to `base_cooked_rpf`'s exact top-level virtual offsets
    /// (100% preserving `.g6rg` archive keys while keeping full L12 savings via zero-cost `EXTENT_SRC_ZERO` tail gaps)
    RealignOvlVirtOffsets {
        base_cooked_rpf: PathBuf,
        orig_rpf: PathBuf,
        shifted_ovl: PathBuf,
        out_ovl: PathBuf,
        #[arg(long)]
        rel_path: String,
        #[arg(long)]
        base_sha256: Option<String>,
    },
    /// Phase 3 Audit: Apples-to-apples 1T CPU decode benchmark (`zlib-rs` vs `zstd_safe::DCtx`) on real `.ttpf v2` chunks
    BenchTtpfDecode {
        zlib_ttpf: PathBuf,
        zstd_ttpf: PathBuf,
        #[arg(long, default_value_t = 10000)]
        max_chunks: usize,
    },
    /// Offline cook a community mod directory's raw Xbox `.ttpf` packs into a non-mutating
    /// SHA-256 PC Native v2 cache (`<cache-dir>/<sha256>.ttpf`), optionally detile embedded
    /// Xbox textures inside standalone uncompressed `RSC8` (`.zdd`/`.zft`/`.zdr`/`.ztd`) files,
    /// and (when `--assets-dir` is given and Add-on `pack/<name>/` or modified root RPF9s are
    /// present) offline-cook Add-on Packs + root RPF9 overrides (`data.rpf` + `data.g6rg` +
    /// `input_icons` + `pc_ui_prefabs`, `common.rpf`, `script.rpf`), rebuild signatures, and
    /// write `assets/pc_addon_packs.tsv` with automatic `_vanilla_backup/` protection.
    CookModAssets {
        /// Root directory of the community mod (e.g. `Mods/<mod_id>`)
        #[arg(long)]
        mod_dir: Option<PathBuf>,
        /// Destination cache directory for PC Native v2 `.ttpf` packs (e.g. `assets/_mod_ttpf_v2_cache`)
        #[arg(long)]
        cache_dir: Option<PathBuf>,
        /// Target Snap `assets/` directory (enables Add-on Pack & root RPF9 override cooking + signing)
        #[arg(long)]
        assets_dir: Option<PathBuf>,
        /// Optional explicit Add-on Pack directory(s) to cook into `<assets-dir>/pack/<dirname>/`
        #[arg(long = "mod-pack-dir")]
        mod_pack_dirs: Vec<PathBuf>,
        /// Optional explicit directory containing modified root RPF9 archives (`data.rpf`, `common.rpf`, `script.rpf`)
        #[arg(long)]
        mod_rpf_dir: Option<PathBuf>,
        /// Optional explicit pack name(s) to mark `pre_story000_catalog=1` in `pc_addon_packs.tsv`
        #[arg(long = "addon-pre-story000")]
        addon_pre_story000: Vec<String>,
        /// Optional vanilla backup directory (defaults to `<assets-dir>/_vanilla_backup`)
        #[arg(long)]
        backup_dir: Option<PathBuf>,
        /// If set, detile embedded Xbox textures inside standalone uncompressed `RSC8` files in place
        #[arg(long, default_value_t = false)]
        in_place_rsc: bool,
        #[arg(long, default_value_t = 1)]
        level: i32,
        #[arg(long, default_value_t = 4)]
        threads: usize,
    },
    /// Restore vanilla PC-cooked `assets/` files from `_vanilla_backup/` and remove imported
    /// Add-on Packs recorded in `assets/pc_addon_packs.tsv`
    RestoreVanillaAssets {
        /// Target Snap `assets/` directory
        #[arg(long)]
        assets_dir: PathBuf,
        /// Optional vanilla backup directory (defaults to `<assets-dir>/_vanilla_backup`)
        #[arg(long)]
        backup_dir: Option<PathBuf>,
    },
}

fn collect_rpfs(dir: &std::path::Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                if name.eq_ignore_ascii_case("_vanilla_backup")
                    || name.eq_ignore_ascii_case("_mod_ttpf_v2_cache")
                {
                    continue;
                }
            }
            collect_rpfs(&path, out)?;
        } else if path
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("rpf"))
        {
            out.push(path);
        }
    }
    Ok(())
}

fn collect_ovls(dir: &std::path::Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                if name.eq_ignore_ascii_case("_vanilla_backup")
                    || name.eq_ignore_ascii_case("_mod_ttpf_v2_cache")
                {
                    continue;
                }
            }
            collect_ovls(&path, out)?;
        } else if path
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|n| n.to_ascii_lowercase().ends_with(".rpf.pc_ovl"))
        {
            out.push(path);
        }
    }
    Ok(())
}

fn infer_orig_root_from_ro_manifest(assets_root: &std::path::Path) -> Option<PathBuf> {
    let manifest = assets_root.join("ro_reuse_manifest.tsv");
    let text = std::fs::read_to_string(&manifest).ok()?;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("source_root=") {
            let p = PathBuf::from(rest.trim());
            if p.is_dir() {
                return Some(p);
            }
        }
    }
    None
}

pub(crate) fn build_signature_manifest_for_assets(
    assets_root: &std::path::Path,
    out_tsv: &std::path::Path,
    tfit: &tfit2::Tfit2Context,
) -> Result<(usize, usize, usize, usize, usize)> {
    let inferred_orig = infer_orig_root_from_ro_manifest(assets_root);
    build_signature_manifest_for_assets_with_orig(
        assets_root,
        out_tsv,
        tfit,
        inferred_orig.as_deref(),
    )
}

pub(crate) fn build_signature_manifest_for_assets_with_orig(
    assets_root: &std::path::Path,
    out_tsv: &std::path::Path,
    tfit: &tfit2::Tfit2Context,
    orig_root: Option<&std::path::Path>,
) -> Result<(usize, usize, usize, usize, usize)> {
    use std::io::{Read, Seek, SeekFrom, Write};
    sha256::verify_self_test();
    let mut rpfs = Vec::new();
    collect_rpfs(assets_root, &mut rpfs)?;
    rpfs.sort();

    let mut ovls = Vec::new();
    collect_ovls(assets_root, &mut ovls)?;
    ovls.sort();

    let mut entries_out: Vec<(String, String)> = Vec::new();
    let mut top_pc = 0usize;
    let mut top_orig_rsa = 0usize;
    let mut nested_pc = 0usize;
    let mut nested_orig_rsa = 0usize;

    enum SigReader {
        Plain(std::fs::File),
        Ovl {
            ovl: pc_ovl_format::ParsedPcOvl,
            base: std::fs::File,
            delta: std::fs::File,
        },
    }
    impl SigReader {
        fn read_exact_at(&mut self, off: u64, dst: &mut [u8]) -> Result<()> {
            match self {
                SigReader::Plain(f) => {
                    f.seek(SeekFrom::Start(off))?;
                    f.read_exact(dst)?;
                    Ok(())
                }
                SigReader::Ovl { ovl, base, delta } => {
                    pc_ovl_builder::read_virtual_range_from_ovl(ovl, base, delta, off, dst)
                }
            }
        }
    }

    fn collect_rpf_sigs(
        r: &mut SigReader,
        file_len: u64,
        base_off: u64,
        key: &str,
        is_top: bool,
        tfit: &tfit2::Tfit2Context,
        entries_out: &mut Vec<(String, String)>,
        top_pc: &mut usize,
        top_orig_rsa: &mut usize,
        nested_pc: &mut usize,
        nested_orig_rsa: &mut usize,
    ) -> Result<()> {
        if base_off + 0x40 > file_len {
            return Ok(());
        }
        let mut hdr = [0u8; 0x40];
        r.read_exact_at(base_off, &mut hdr)?;
        if &hdr[0..4] != rpf9::RPF9_MAGIC {
            return Ok(());
        }
        if hdr[0x2e] != 0 {
            if is_top {
                *top_orig_rsa += 1;
            } else {
                *nested_orig_rsa += 1;
            }
            return Ok(());
        }
        let sz1 = u32::from_le_bytes(hdr[4..8].try_into()?) as usize;
        if base_off + sz1 as u64 > file_len {
            anyhow::bail!("RPF9 {key} sz1={sz1:#x} exceeds file_len");
        }
        let mut toc_raw = vec![0u8; sz1];
        r.read_exact_at(base_off, &mut toc_raw)?;
        let digest = rpf9::compute_rpf9_rsa_covered_sha256(&toc_raw)?;
        entries_out.push((key.to_string(), sha256::hex_encode_32(&digest)));
        if is_top {
            *top_pc += 1;
        } else {
            *nested_pc += 1;
        }

        let toc = rpf9::parse_and_decrypt_toc(&toc_raw, tfit)?;
        let Some(ft) = toc.tables.get(&rpf9::TBL_FILES).copied() else {
            return Ok(());
        };
        let mut file_is_enc = vec![false; ft.count as usize];
        if let Some(et) = toc.tables.get(&rpf9::TBL_ENC).copied() {
            for e in 0..toc.num_entries {
                if toc.cell(e, et.col_idx).is_some()
                    && let Some(fi) = toc.cell(e, ft.col_idx)
                    && fi < file_is_enc.len()
                {
                    file_is_enc[fi] = true;
                }
            }
        }
        for fi in 0..ft.count as usize {
            if file_is_enc[fi] {
                continue;
            }
            let eo = toc.sec5 + ft.offset as usize + fi * ft.stride as usize;
            let q0 = u64::from_le_bytes(toc.bytes[eo..eo + 8].try_into()?);
            let q1 = u64::from_le_bytes(toc.bytes[eo + 8..eo + 16].try_into()?);
            let flags = q0 >> 40;
            let rel_off = (q0 & 0x00FF_FFFF_FFFF) * 16;
            let disk_len = q1 * 16;
            if flags == 0 && disk_len >= 0x40 {
                let child_key = format!("{key}@{rel_off:#x}");
                collect_rpf_sigs(
                    r,
                    file_len,
                    base_off + rel_off,
                    &child_key,
                    false,
                    tfit,
                    entries_out,
                    top_pc,
                    top_orig_rsa,
                    nested_pc,
                    nested_orig_rsa,
                )?;
            }
        }
        Ok(())
    }

    let mut seen_rel = std::collections::HashSet::new();
    for rpf in &rpfs {
        let rel = rpf
            .strip_prefix(assets_root)?
            .to_string_lossy()
            .replace('\\', "/")
            .to_ascii_lowercase();
        seen_rel.insert(rel.clone());
        let f = std::fs::File::open(rpf)?;
        let flen = f.metadata()?.len();
        let mut reader = SigReader::Plain(f);
        collect_rpf_sigs(
            &mut reader,
            flen,
            0,
            &rel,
            true,
            tfit,
            &mut entries_out,
            &mut top_pc,
            &mut top_orig_rsa,
            &mut nested_pc,
            &mut nested_orig_rsa,
        )?;
    }
    if !ovls.is_empty() {
        let oroot = orig_root.ok_or_else(|| {
            anyhow::anyhow!(
                "found {} .rpf.pc_ovl files under {} — pass --orig-root <xbox_dir> to hash them",
                ovls.len(),
                assets_root.display()
            )
        })?;
        for ovl_path in &ovls {
            let rel_ovl = ovl_path
                .strip_prefix(assets_root)?
                .to_string_lossy()
                .replace('\\', "/")
                .to_ascii_lowercase();
            let rel = rel_ovl
                .strip_suffix(".pc_ovl")
                .unwrap_or(&rel_ovl)
                .to_string();
            if seen_rel.contains(&rel) {
                continue;
            }
            let mut delta_f = std::fs::File::open(ovl_path)?;
            let parsed = pc_ovl_format::parse_and_validate_pc_ovl_handle(&mut delta_f)
                .map_err(|e| anyhow::anyhow!("parse {}: {e}", ovl_path.display()))?;
            let base_path = oroot.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
            let base_f = std::fs::File::open(&base_path).map_err(|e| {
                anyhow::anyhow!("open orig base for ovl {}: {e}", base_path.display())
            })?;
            let vlen = parsed.virtual_size;
            let mut reader = SigReader::Ovl {
                ovl: parsed,
                base: base_f,
                delta: delta_f,
            };
            collect_rpf_sigs(
                &mut reader,
                vlen,
                0,
                &rel,
                true,
                tfit,
                &mut entries_out,
                &mut top_pc,
                &mut top_orig_rsa,
                &mut nested_pc,
                &mut nested_orig_rsa,
            )?;
        }
    }

    entries_out.sort_by(|a, b| a.0.cmp(&b.0));
    if let Some(parent) = out_tsv.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_tsv = out_tsv.with_extension("tsv.tmp");
    {
        let mut out_f = std::fs::File::create(&tmp_tsv)?;
        writeln!(
            out_f,
            "# snap PC Repacked RPF9 TOC SHA-256 Verification Manifest"
        )?;
        for (k, h) in &entries_out {
            writeln!(out_f, "{k}\t{h}")?;
        }
        out_f.sync_all()?;
    }
    if out_tsv.exists() {
        let _ = std::fs::remove_file(out_tsv);
    }
    std::fs::rename(&tmp_tsv, out_tsv)?;
    Ok((
        entries_out.len(),
        top_pc,
        nested_pc,
        top_orig_rsa,
        nested_orig_rsa,
    ))
}

fn collect_ttpfs(dir: &std::path::Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_ttpfs(&path, out)?;
        } else if path
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("ttpf"))
        {
            out.push(path);
        }
    }
    Ok(())
}

fn checkpoint_marker_matches(marker: &std::path::Path, expected_token: &str) -> bool {
    let exp = expected_token.trim_start_matches('\u{feff}').trim();
    if exp.is_empty() {
        return false;
    }
    std::fs::read_to_string(marker)
        .ok()
        .is_some_and(|s| s.trim_start_matches('\u{feff}').trim() == exp)
}

fn write_checkpoint_marker_atomic(marker: &std::path::Path, token: &str) -> Result<()> {
    if let Some(parent) = marker.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = marker.with_extension("done.tmp");
    std::fs::write(&tmp, token)?;
    if marker.exists() {
        let _ = std::fs::remove_file(marker);
    }
    std::fs::rename(&tmp, marker)?;
    Ok(())
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.cmd {
        Cmd::CookFile {
            src,
            dst,
            level,
            threads,
            geom_dst,
            top_key,
            geom_codec,
            geom_level,
            include_swapped_ib,
        } => {
            let t0 = Instant::now();
            let tfit = tfit2::Tfit2Context::load_from_exe(&cli.exe)?;
            println!(
                "Loaded {} TFIT2 keys in {:.1} ms",
                tfit.keys.len(),
                t0.elapsed().as_secs_f64() * 1000.0
            );
            let start = Instant::now();
            let geom_target = match geom_dst.as_deref() {
                Some(gp) => {
                    let tk = top_key.unwrap_or_else(|| {
                        src.file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("archive.rpf")
                            .to_ascii_lowercase()
                    });
                    let parsed_gcodec = cook_geom::GeomCodec::parse(&geom_codec, geom_level)?;
                    println!(
                        "Cooking (FUSED RPF9+G6RG) {} -> {} + {} (rpf_level={}, geom={:?}, swap_disk={}, threads={})...",
                        src.display(),
                        dst.display(),
                        gp.display(),
                        level,
                        parsed_gcodec,
                        include_swapped_ib,
                        threads
                    );
                    Some(rpf9::FusedGeomTarget {
                        dst_g6rg: gp,
                        top_key: tk,
                        config: rpf9::FusedGeomConfig {
                            codec: parsed_gcodec,
                            include_swapped_ib,
                        },
                    })
                }
                None => {
                    println!(
                        "Cooking {} -> {} (zlib level={}, threads={})...",
                        src.display(),
                        dst.display(),
                        level,
                        threads
                    );
                    None
                }
            };
            let fused = rpf9::cook_top_level_rpf_fused(
                &src,
                &dst,
                geom_target,
                &tfit,
                level,
                threads,
                false,
            )?;
            let s = &fused.rpf;
            let dt = start.elapsed().as_secs_f64();
            println!(
                "DONE in {:.2}s ({:.1} MB/s): nested_rpfs={}/{} modified, rsc_modified={}, raw_files={}, textures={}/{} cooked (unsupported={}), tex_bytes {:.1} MB -> {:.1} MB, archive {:.1} MB -> {:.1} MB",
                dt,
                (s.bytes_in as f64 / (1024.0 * 1024.0)) / dt.max(0.001),
                s.nested_rpfs_modified,
                s.nested_rpfs_total,
                s.resources_modified,
                s.raw_files_copied,
                s.rsc_stats.textures_cooked,
                s.rsc_stats.textures_found,
                s.rsc_stats.textures_skipped_unsupported,
                s.rsc_stats.xbox_bytes_in as f64 / (1024.0 * 1024.0),
                s.rsc_stats.pc_bytes_out as f64 / (1024.0 * 1024.0),
                s.bytes_in as f64 / (1024.0 * 1024.0),
                s.bytes_out as f64 / (1024.0 * 1024.0),
            );
            if let Some(g) = &fused.geom {
                println!(
                    "FUSED GEOM DONE in {:.2}s: raw_pc={:.1} MB -> g6rg={:.1} MB (archives={}, geoms_written={}, decode_errors={}, skipped_zero_gfx={} [{:.1} MB])",
                    dt,
                    g.raw_sidecar_bytes as f64 / (1024.0 * 1024.0),
                    g.sidecar_bytes_out as f64 / (1024.0 * 1024.0),
                    g.archives_recorded,
                    g.geoms_written,
                    g.audit.decode_errors,
                    g.audit.rsc_skipped_zero_gfx,
                    g.audit.bytes_skipped_zero_gfx as f64 / (1024.0 * 1024.0),
                );
            }
        }
        Cmd::RepackCookedChunks {
            src,
            dst,
            level,
            threads,
        } => {
            let tfit = tfit2::Tfit2Context::load_from_exe(&cli.exe)?;
            let start = Instant::now();
            println!(
                "Repacking 4-block chunks {} -> {} (zlib level={}, threads={})...",
                src.display(),
                dst.display(),
                level,
                threads
            );
            let s = rpf9::cook_top_level_rpf_ex(&src, &dst, &tfit, level, threads, true)?;
            let dt = start.elapsed().as_secs_f64();
            println!(
                "REPACK DONE in {:.2}s ({:.1} MB/s): nested_rpfs={}/{} modified, rsc_rechunked={}, archive {:.1} MB -> {:.1} MB",
                dt,
                (s.bytes_in as f64 / (1024.0 * 1024.0)) / dt.max(0.001),
                s.nested_rpfs_modified,
                s.nested_rpfs_total,
                s.resources_modified,
                s.bytes_in as f64 / (1024.0 * 1024.0),
                s.bytes_out as f64 / (1024.0 * 1024.0),
            );
        }
        Cmd::CookTtpf {
            src,
            dst,
            level,
            threads,
        } => {
            let tables = bcpack::Tables::builtin()
                .map_err(|e| anyhow::anyhow!("loading bcpack tables: {e}"))?;
            let start = Instant::now();
            let s = cook_ttpf::cook_ttpf_file(&src, &dst, &tables, level, threads)?;
            let dt = start.elapsed().as_secs_f64();
            println!(
                "TTPF DONE in {:.2}s ({:.1} MB/s): {} -> {} | textures={}/{}, chunks={} (bcpack_decoded={}, zlib={}, raw={}), {:.1} MB -> {:.1} MB",
                dt,
                (s.bytes_in as f64 / (1024.0 * 1024.0)) / dt.max(0.001),
                src.display(),
                dst.display(),
                s.textures_cooked,
                s.textures_total,
                s.chunks_total,
                s.chunks_bcpack_decoded,
                s.chunks_zlib,
                s.chunks_raw,
                s.bytes_in as f64 / (1024.0 * 1024.0),
                s.bytes_out as f64 / (1024.0 * 1024.0),
            );
        }
        Cmd::CookTtpfV2 {
            src,
            dst,
            codec,
            level,
            threads,
            checkpoint_file,
            checkpoint_token,
        } => {
            let use_zstd = match codec.to_ascii_lowercase().as_str() {
                "zstd" => true,
                "zlib" => false,
                other => anyhow::bail!("unsupported --codec '{other}' (expected zstd|zlib)"),
            };
            let eff_level = level.unwrap_or(if use_zstd { 15 } else { 1 });
            let tables = bcpack::Tables::builtin()
                .map_err(|e| anyhow::anyhow!("loading bcpack tables: {e}"))?;
            let start = Instant::now();
            let cp_arg = checkpoint_file
                .as_deref()
                .map(|p| (p, checkpoint_token.as_str()));
            let s = cook_ttpf_v2::cook_ttpf_v2_file_with_codec(
                &src, &dst, cp_arg, &tables, use_zstd, eff_level, threads, true,
            )?;
            let dt = start.elapsed().as_secs_f64();
            println!(
                "TTPF_V2 DONE in {:.3}s: {} -> {} | marker=0x52 g6t2_ver=2 textures={} (sparse_single={}, sparse_array={}, bit59={}, linear4k={}) chunks={} uncomp_total={} bytes_in={} bytes_out={} sha256={} lut29={}",
                dt,
                src.display(),
                dst.display(),
                s.textures_total,
                s.textures_sparse_single,
                s.textures_sparse_array,
                s.textures_4kb_bit59,
                s.textures_4kb_linear,
                s.rds5_chunks_out,
                s.uncomp_total,
                s.bytes_in,
                s.bytes_out,
                s.sha256_out,
                s.pc_lut32[29],
            );
        }
        Cmd::VerifyTtpfV2 {
            cooked_v2,
            orig,
            report_out,
        } => {
            let tables = bcpack::Tables::builtin()
                .map_err(|e| anyhow::anyhow!("loading bcpack tables: {e}"))?;
            let s = cook_ttpf_v2::verify_ttpf_v2_file(&cooked_v2, orig.as_deref(), &tables)?;
            let rep = cook_ttpf_v2::format_verify_v2_report(&cooked_v2, &s);
            if let Some(ref out_p) = report_out {
                if let Some(parent) = out_p.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(out_p, &rep)?;
            }
            print!("{rep}");
        }
        Cmd::CookAllTtpf {
            src_root,
            dst_root,
            level,
            threads,
            checkpoint_dir,
            checkpoint_token,
        } => {
            use std::io::Write;
            let tables = bcpack::Tables::builtin()
                .map_err(|e| anyhow::anyhow!("loading bcpack tables: {e}"))?;
            let mut files = Vec::new();
            collect_ttpfs(&src_root, &mut files)?;
            files.sort();
            let mut file_sizes = Vec::with_capacity(files.len());
            let mut total_bytes = 0u64;
            for src in &files {
                let sz = std::fs::metadata(src)?.len().max(1);
                file_sizes.push(sz);
                total_bytes += sz;
            }
            let total_bytes = total_bytes.max(1);

            if let Some(ref cp) = checkpoint_dir {
                std::fs::create_dir_all(cp)?;
            }

            let total_start = Instant::now();
            let mut tot_tex = 0usize;
            let mut tot_bc = 0usize;
            let mut tot_in = 0u64;
            let mut tot_out = 0u64;
            let mut done_bytes = 0u64;
            println!(
                "Cooking {} TTPF archives (zlib level={}, threads={})...",
                files.len(),
                level,
                threads
            );
            println!("@@PROGRESS step=ttpf done=0 total={total_bytes}");
            let _ = std::io::stdout().flush();
            for (idx, src) in files.iter().enumerate() {
                let rel = src.strip_prefix(&src_root)?;
                let rel_slash = rel.to_string_lossy().replace('\\', "/");
                let dst = dst_root.join(rel);
                let sz = file_sizes[idx];
                let marker_opt = checkpoint_dir.as_ref().map(|cp| {
                    let safe = rel_slash.replace(['/', '\\', ':'], "_");
                    cp.join(format!("ttpf_{safe}.done"))
                });
                if let Some(ref marker) = marker_opt
                    && checkpoint_marker_matches(marker, &checkpoint_token)
                    && cook_ttpf::is_valid_cooked_ttpf_header(&dst)
                {
                    done_bytes += sz;
                    println!("@@PROGRESS step=ttpf done={done_bytes} total={total_bytes}");
                    let _ = std::io::stdout().flush();
                    continue;
                }
                if let Some(ref marker) = marker_opt
                    && marker.exists()
                {
                    let _ = std::fs::remove_file(marker);
                }
                let t0 = Instant::now();
                let s = cook_ttpf::cook_ttpf_file(src, &dst, &tables, level, threads)?;
                if let Some(ref marker) = marker_opt {
                    write_checkpoint_marker_atomic(marker, &checkpoint_token)?;
                }
                tot_tex += s.textures_cooked;
                tot_bc += s.chunks_bcpack_decoded;
                tot_in += s.bytes_in;
                tot_out += s.bytes_out;
                done_bytes += sz;
                println!(
                    "  [{:2}/{}] {:55} {:6} tex, {:5} bcpack, {:.1} -> {:.1} MB ({:.2}s)",
                    idx + 1,
                    files.len(),
                    rel_slash,
                    s.textures_cooked,
                    s.chunks_bcpack_decoded,
                    s.bytes_in as f64 / 1e6,
                    s.bytes_out as f64 / 1e6,
                    t0.elapsed().as_secs_f64()
                );
                println!("@@PROGRESS step=ttpf done={done_bytes} total={total_bytes}");
                let _ = std::io::stdout().flush();
            }
            let dt = total_start.elapsed().as_secs_f64();
            println!(
                "ALL {} TTPF DONE in {:.1}s ({:.1} MB/s): {} textures cooked, {} BCPack chunks decoded, {:.2} GB -> {:.2} GB",
                files.len(),
                dt,
                (tot_in as f64 / 1e6) / dt.max(0.001),
                tot_tex,
                tot_bc,
                tot_in as f64 / 1e9,
                tot_out as f64 / 1e9,
            );
        }
        Cmd::CookAllTtpfV2 {
            src_root,
            dst_root,
            codec,
            level,
            threads,
            checkpoint_dir,
            checkpoint_token,
        } => {
            use std::io::Write;
            let use_zstd = match codec.to_ascii_lowercase().as_str() {
                "zstd" => true,
                "zlib" => false,
                other => anyhow::bail!("unsupported --codec '{other}' (expected zstd|zlib)"),
            };
            let eff_level = level.unwrap_or(if use_zstd { 15 } else { 1 });
            let tables = bcpack::Tables::builtin()
                .map_err(|e| anyhow::anyhow!("loading bcpack tables: {e}"))?;
            let mut files = Vec::new();
            collect_ttpfs(&src_root, &mut files)?;
            files.sort();
            let mut file_sizes = Vec::with_capacity(files.len());
            let mut total_bytes = 0u64;
            for src in &files {
                let sz = std::fs::metadata(src)?.len().max(1);
                file_sizes.push(sz);
                total_bytes += sz;
            }
            let total_bytes = total_bytes.max(1);

            if let Some(ref cp) = checkpoint_dir {
                std::fs::create_dir_all(cp)?;
            }

            let total_start = Instant::now();
            let mut tot_tex = 0usize;
            let mut tot_sparse_s = 0usize;
            let mut tot_sparse_a = 0usize;
            let mut tot_bit59 = 0usize;
            let mut tot_lin4k = 0usize;
            let mut tot_chunks = 0usize;
            let mut tot_in = 0u64;
            let mut tot_out = 0u64;
            let mut skipped = 0usize;
            let mut done_bytes = 0u64;
            println!(
                "Cooking {} PC Native v2 TTPF archives (marker=0x52, G6T2 v2, codec={}, level={}, threads={})...",
                files.len(),
                if use_zstd { "zstd(flags=3)" } else { "zlib(flags=1)" },
                eff_level,
                threads
            );
            println!("@@PROGRESS step=ttpf done=0 total={total_bytes}");
            let _ = std::io::stdout().flush();
            for (idx, src) in files.iter().enumerate() {
                let rel = src.strip_prefix(&src_root)?;
                let rel_slash = rel.to_string_lossy().replace('\\', "/");
                let dst = dst_root.join(rel);
                let sz = file_sizes[idx];
                let marker_opt = checkpoint_dir.as_ref().map(|cp| {
                    let safe = rel_slash.replace(['/', '\\', ':'], "_");
                    cp.join(format!("ttpf_{safe}.done"))
                });
                if let Some(ref marker) = marker_opt
                    && checkpoint_marker_matches(marker, &checkpoint_token)
                    && cook_ttpf_v2::is_valid_cooked_ttpf_v2_header(&dst)
                {
                    skipped += 1;
                    done_bytes += sz;
                    println!("@@PROGRESS step=ttpf done={done_bytes} total={total_bytes}");
                    let _ = std::io::stdout().flush();
                    continue;
                }
                if let Some(ref marker) = marker_opt
                    && marker.exists()
                {
                    let _ = std::fs::remove_file(marker);
                }
                let t0 = Instant::now();
                let cp_arg = marker_opt
                    .as_deref()
                    .map(|p| (p, checkpoint_token.as_str()));
                let s = cook_ttpf_v2::cook_ttpf_v2_file_with_codec(
                    src, &dst, cp_arg, &tables, use_zstd, eff_level, threads, false,
                )?;
                tot_tex += s.textures_total;
                tot_sparse_s += s.textures_sparse_single;
                tot_sparse_a += s.textures_sparse_array;
                tot_bit59 += s.textures_4kb_bit59;
                tot_lin4k += s.textures_4kb_linear;
                tot_chunks += s.rds5_chunks_out;
                tot_in += s.bytes_in;
                tot_out += s.bytes_out;
                done_bytes += sz;
                println!(
                    "  [{:2}/{}] {:55} {:6} tex (sp1={} spA={} b59={} l4k={}) lut29={} {:.2} -> {:.2} MiB ({:.2}s)",
                    idx + 1,
                    files.len(),
                    rel_slash,
                    s.textures_total,
                    s.textures_sparse_single,
                    s.textures_sparse_array,
                    s.textures_4kb_bit59,
                    s.textures_4kb_linear,
                    s.pc_lut32[29],
                    s.bytes_in as f64 / (1024.0 * 1024.0),
                    s.bytes_out as f64 / (1024.0 * 1024.0),
                    t0.elapsed().as_secs_f64()
                );
                println!("@@PROGRESS step=ttpf done={done_bytes} total={total_bytes}");
                let _ = std::io::stdout().flush();
            }
            let dt = total_start.elapsed().as_secs_f64();
            println!(
                "ALL {} TTPF_V2 DONE in {:.1}s ({:.1} MiB/s, skipped={}): {} textures (sp1={}, spA={}, bit59={}, lin4k={}), {} chunks, {:.3} GiB -> {:.3} GiB",
                files.len(),
                dt,
                (tot_in as f64 / (1024.0 * 1024.0)) / dt.max(0.001),
                skipped,
                tot_tex,
                tot_sparse_s,
                tot_sparse_a,
                tot_bit59,
                tot_lin4k,
                tot_chunks,
                tot_in as f64 / (1024.0 * 1024.0 * 1024.0),
                tot_out as f64 / (1024.0 * 1024.0 * 1024.0),
            );
        }
        Cmd::VerifyAllTtpfV2 { v2_root, threads } => {
            let mut files = Vec::new();
            collect_ttpfs(&v2_root, &mut files)?;
            files.sort();
            let t_all = Instant::now();
            let mut tot_tex = 0usize;
            let mut tot_levels = 0usize;
            let mut tot_subs = 0usize;
            let mut tot_valid = 0u64;
            let mut tot_pad = 0u64;
            let mut tot_bytes = 0u64;
            let mut lut29_packs = 0usize;
            for (idx, p) in files.iter().enumerate() {
                let rel = p
                    .strip_prefix(&v2_root)
                    .unwrap_or(p)
                    .to_string_lossy()
                    .replace('\\', "/");
                let t0 = Instant::now();
                let s = cook_ttpf_v2::verify_ttpf_v2_file_parallel(p, threads)?;
                tot_tex += s.textures_checked;
                tot_levels += s.levels_checked;
                tot_subs += s.subs_checked;
                tot_valid += s.valid_bytes_checked as u64;
                tot_pad += s.padding_bytes_checked as u64;
                tot_bytes += s.file_bytes;
                if s.pc_lut32[29] != 0 {
                    lut29_packs += 1;
                }
                println!(
                    "  [PASS {:2}/{}] {:55} {:6} tex {:6} lv {:7} subs {:.2} MiB lut29={} ({:.2}s)",
                    idx + 1,
                    files.len(),
                    rel,
                    s.textures_checked,
                    s.levels_checked,
                    s.subs_checked,
                    s.file_bytes as f64 / (1024.0 * 1024.0),
                    s.pc_lut32[29],
                    t0.elapsed().as_secs_f64()
                );
            }
            println!(
                "ALL {}/{} TTPF_V2 VERIFIED PASS in {:.1}s: textures={} levels={} subs={} valid_bytes={} pad_zero_bytes={} total_bytes={} ({:.3} GiB) lut29_packs={}",
                files.len(),
                files.len(),
                t_all.elapsed().as_secs_f64(),
                tot_tex,
                tot_levels,
                tot_subs,
                tot_valid,
                tot_pad,
                tot_bytes,
                tot_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
                lut29_packs,
            );
        }
        Cmd::VerifyInputs {
            inputs_csv,
            src_root,
            exe_path,
            checkpoint_tsv,
            threads,
        } => {
            use rustc_hash::FxHashMap;
            use std::io::{Read, Write};
            use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
            use std::sync::{Arc, Mutex};
            use std::time::UNIX_EPOCH;

            sha256::verify_self_test();
            let t0 = Instant::now();

            struct VerifyItem {
                rel_path: String,
                full_path: PathBuf,
                expected_bytes: u64,
                expected_sha256: String,
                mtime_ticks: u64,
                priority: u8,
            }

            let csv_text = std::fs::read_to_string(&inputs_csv)?;
            let mut items = Vec::new();
            let mut total_bytes = 0u64;
            for line in csv_text.lines() {
                let t = line.trim().trim_start_matches('\u{feff}');
                if t.is_empty()
                    || t.starts_with('#')
                    || t.to_ascii_lowercase().starts_with("\"path\"")
                    || t.to_ascii_lowercase().starts_with("path,")
                    || t.to_ascii_lowercase().starts_with("rel_path,")
                {
                    continue;
                }
                let mut cols: Vec<String> = Vec::with_capacity(4);
                let mut cur = String::new();
                let mut in_q = false;
                for ch in t.chars() {
                    if ch == '"' {
                        in_q = !in_q;
                    } else if ch == ',' && !in_q {
                        cols.push(std::mem::take(&mut cur));
                    } else {
                        cur.push(ch);
                    }
                }
                cols.push(cur);
                if cols.len() < 3 {
                    continue;
                }
                let rel = cols[0].trim().to_string();
                let exp_bytes: u64 = cols[1].trim().parse()?;
                let exp_sha = cols[2].trim().to_ascii_uppercase();
                let full_path = if rel.eq_ignore_ascii_case("game_scarlett_master.exe.bak") {
                    if let Some(ref ep) = exe_path {
                        ep.clone()
                    } else {
                        let p_bak = src_root.join(&rel);
                        if p_bak.exists() {
                            p_bak
                        } else {
                            src_root.join("game_scarlett_master.exe")
                        }
                    }
                } else {
                    src_root.join(rel.replace('/', "\\"))
                };
                if !full_path.exists() {
                    anyhow::bail!("缺少原版文件：{}", rel);
                }
                let meta = std::fs::metadata(&full_path)?;
                let actual_len = meta.len();
                if actual_len != exp_bytes {
                    anyhow::bail!(
                        "原版文件大小不匹配：{}（期望 {} 字节，实际 {} 字节），请确认是 1.0.2.1 原件。",
                        rel,
                        exp_bytes,
                        actual_len
                    );
                }
                let mtime_ticks = meta
                    .modified()
                    .ok()
                    .and_then(|st| st.duration_since(UNIX_EPOCH).ok())
                    .map(|d| {
                        d.as_secs()
                            .saturating_mul(10_000_000)
                            .saturating_add((d.subsec_nanos() / 100) as u64)
                            .saturating_add(621_355_968_000_000_000)
                    })
                    .unwrap_or(0);

                // Priority 0: critical fast-unlock files (exe, shaders, bink, movies, small RPFs)
                // Priority 1: huge RPFs (levels, story000) so Step 2+4 unlocks promptly
                // Priority 2: remaining copies & TTPFs
                let rel_low = rel.to_ascii_lowercase();
                let priority = if matches!(
                    rel_low.as_str(),
                    "game_scarlett_master.exe.bak"
                        | "shaders.rpf"
                        | "bink2scarlett.dll"
                        | "movies.rpf"
                        | "data.rpf"
                        | "textures.rpf"
                        | "packs.rpf"
                        | "pack/core_restofworld/core_restofworld.rpf"
                        | "pack/story000_restofworld/story000_restofworld.rpf"
                        | "pack/shared_minigame000/shared_minigame000.rpf"
                ) {
                    0
                } else if rel_low == "levels.rpf" || rel_low == "pack/story000/story000.rpf" {
                    1
                } else {
                    2
                };

                total_bytes += exp_bytes;
                items.push(VerifyItem {
                    rel_path: rel,
                    full_path,
                    expected_bytes: exp_bytes,
                    expected_sha256: exp_sha,
                    mtime_ticks,
                    priority,
                });
            }

            let mut cached: FxHashMap<String, String> = FxHashMap::default();
            if let Some(ref cp) = checkpoint_tsv
                && cp.exists()
                && let Ok(text) = std::fs::read_to_string(cp)
            {
                for ln in text.lines() {
                    let p: Vec<&str> = ln.split('\t').collect();
                    if p.len() >= 4 {
                        cached.insert(
                            p[0].to_ascii_lowercase(),
                            format!("{}|{}|{}", p[1], p[2], p[3].to_ascii_uppercase()),
                        );
                    }
                }
            }

            let total_count = items.len();
            let total_bytes_nz = total_bytes.max(1);
            let mut pending = Vec::new();
            let bytes_done = Arc::new(AtomicU64::new(0));
            let files_done = Arc::new(AtomicUsize::new(0));

            for it in items {
                let sig = format!("{}|{}|{}", it.expected_bytes, it.mtime_ticks, it.expected_sha256);
                if cached
                    .get(&it.rel_path.to_ascii_lowercase())
                    .is_some_and(|v| v == &sig)
                {
                    let bd = bytes_done.fetch_add(it.expected_bytes, Ordering::Relaxed)
                        + it.expected_bytes;
                    files_done.fetch_add(1, Ordering::Relaxed);
                    println!("@@VERIFIED {}", it.rel_path);
                    println!("@@PROGRESS step=verify done={bd} total={total_bytes_nz}");
                } else {
                    pending.push(it);
                }
            }
            let _ = std::io::stdout().flush();

            // Sort pending: Priority 0 smallest first (unlocks Step 6/7/5 in <4s), then Priority 1 largest first, then Priority 2
            pending.sort_by(|a, b| {
                a.priority.cmp(&b.priority).then_with(|| {
                    if a.priority == 0 {
                        a.expected_bytes.cmp(&b.expected_bytes)
                    } else {
                        b.expected_bytes.cmp(&a.expected_bytes)
                    }
                })
            });

            if !pending.is_empty() {
                let n_workers = threads.max(1).min(pending.len());
                println!(
                    "Verifying {} files ({:.2} GiB) with {} threads (SHA-NI={})...",
                    pending.len(),
                    pending.iter().map(|i| i.expected_bytes).sum::<u64>() as f64
                        / (1024.0 * 1024.0 * 1024.0),
                    n_workers,
                    sha256::has_sha_ni()
                );
                let _ = std::io::stdout().flush();

                let next_idx = Arc::new(AtomicUsize::new(0));
                let failed = Arc::new(AtomicBool::new(false));
                let first_err: Arc<Mutex<Option<anyhow::Error>>> = Arc::new(Mutex::new(None));
                let out_lock = Arc::new(Mutex::new(()));
                let cp_lock = Arc::new(Mutex::new(()));
                let pending_ref = &pending;
                let cp_ref = &checkpoint_tsv;

                std::thread::scope(|s| {
                    for _ in 0..n_workers {
                        let nidx = Arc::clone(&next_idx);
                        let fl = Arc::clone(&failed);
                        let ferr = Arc::clone(&first_err);
                        let olk = Arc::clone(&out_lock);
                        let clk = Arc::clone(&cp_lock);
                        let bdone = Arc::clone(&bytes_done);
                        let fdone = Arc::clone(&files_done);
                        s.spawn(move || {
                            let mut buf = vec![0u8; 4 * 1024 * 1024];
                            loop {
                                if fl.load(Ordering::Relaxed) {
                                    break;
                                }
                                let i = nidx.fetch_add(1, Ordering::Relaxed);
                                if i >= pending_ref.len() {
                                    break;
                                }
                                let it = &pending_ref[i];
                                let res = (|| -> Result<String> {
                                    let mut f = std::fs::File::open(&it.full_path)?;
                                    let mut hasher = sha256::Sha256::new();
                                    let mut since_report = 0u64;
                                    loop {
                                        if fl.load(Ordering::Relaxed) {
                                            anyhow::bail!("aborted");
                                        }
                                        let n = f.read(&mut buf)?;
                                        if n == 0 {
                                            break;
                                        }
                                        hasher.update(&buf[..n]);
                                        let cur_b =
                                            bdone.fetch_add(n as u64, Ordering::Relaxed) + n as u64;
                                        since_report += n as u64;
                                        if since_report >= 64 * 1024 * 1024 {
                                            since_report = 0;
                                            let _g = olk.lock().unwrap();
                                            println!(
                                                "@@PROGRESS step=verify done={cur_b} total={total_bytes_nz}"
                                            );
                                            let _ = std::io::stdout().flush();
                                        }
                                    }
                                    let hex = sha256::hex_encode_32(&hasher.finalize())
                                        .to_ascii_uppercase();
                                    if hex != it.expected_sha256 {
                                        anyhow::bail!(
                                            "文件哈希校验失败：{}\n期望 SHA-256：{}\n实际 SHA-256：{}\n请检查原件是否损坏或被修改。",
                                            it.rel_path,
                                            it.expected_sha256,
                                            hex
                                        );
                                    }
                                    Ok(hex)
                                })();

                                match res {
                                    Ok(actual) => {
                                        if let Some(cp) = cp_ref {
                                            let _g = clk.lock().unwrap();
                                            if let Some(parent) = cp.parent() {
                                                let _ = std::fs::create_dir_all(parent);
                                            }
                                            if let Ok(mut cf) = std::fs::OpenOptions::new()
                                                .create(true)
                                                .append(true)
                                                .open(cp)
                                            {
                                                let _ = writeln!(
                                                    cf,
                                                    "{}\t{}\t{}\t{}",
                                                    it.rel_path,
                                                    it.expected_bytes,
                                                    it.mtime_ticks,
                                                    actual
                                                );
                                            }
                                        }
                                        let fc = fdone.fetch_add(1, Ordering::Relaxed) + 1;
                                        let cur_b = bdone.load(Ordering::Relaxed);
                                        let _g = olk.lock().unwrap();
                                        println!("SHA256 OK [{fc}/{total_count}] {}", it.rel_path);
                                        println!("@@VERIFIED {}", it.rel_path);
                                        println!(
                                            "@@PROGRESS step=verify done={cur_b} total={total_bytes_nz}"
                                        );
                                        let _ = std::io::stdout().flush();
                                    }
                                    Err(e) => {
                                        fl.store(true, Ordering::Relaxed);
                                        let mut eg = ferr.lock().unwrap();
                                        if eg.is_none() {
                                            *eg = Some(e);
                                        }
                                        break;
                                    }
                                }
                            }
                        });
                    }
                });

                if let Some(e) = first_err.lock().unwrap().take() {
                    return Err(e);
                }
            }

            let dt = t0.elapsed().as_secs_f64();
            println!(
                "VERIFY_INPUTS DONE in {:.2}s ({:.1} MB/s): {} files verified (SHA-NI={})",
                dt,
                (total_bytes as f64 / (1024.0 * 1024.0)) / dt.max(0.001),
                total_count,
                sha256::has_sha_ni()
            );
        }
        Cmd::VerifyCooked { rpf, dump_mip0 } => {
            use std::io::{Read, Seek, SeekFrom};
            let tfit = tfit2::Tfit2Context::load_from_exe(&cli.exe)?;
            let mut f = std::fs::File::open(&rpf)?;
            let flen = f.metadata()?.len();
            let mut hdr = [0u8; 0x40];
            f.read_exact(&mut hdr)?;
            anyhow::ensure!(
                hdr[0x2e] == 0,
                "expected unencrypted PC RPF9 (hdr[0x2e]==0), got {:#x}",
                hdr[0x2e]
            );
            let sz1 = u32::from_le_bytes(hdr[4..8].try_into()?) as usize;
            f.seek(SeekFrom::Start(0))?;
            let mut toc_raw = vec![0u8; sz1];
            f.read_exact(&mut toc_raw)?;
            let toc = rpf9::parse_and_decrypt_toc(&toc_raw, &tfit)?;

            let mut total_cooked_tex = 0usize;
            let mut total_unmodified_tex = 0usize;
            let mut dumped = false;

            fn verify_rpf_buf(
                sub: &[u8],
                tfit: &tfit2::Tfit2Context,
                dump_mip0: &Option<PathBuf>,
                dumped: &mut bool,
                total_cooked_tex: &mut usize,
                total_unmodified_tex: &mut usize,
            ) -> Result<()> {
                if sub.len() < 0x40 || &sub[0..4] != rpf9::RPF9_MAGIC {
                    return Ok(());
                }
                let stoc = rpf9::parse_and_decrypt_toc(sub, tfit)?;
                let ftbl = stoc.tables.get(&rpf9::TBL_FILES).copied();
                let rtbl = stoc.tables.get(&rpf9::TBL_RSC).copied();
                let ctbl = stoc.tables.get(&rpf9::TBL_CHUNKS).copied();
                let etbl = stoc.tables.get(&rpf9::TBL_ENC).copied();

                let mut file_is_enc = ftbl.map_or_else(Vec::new, |ft| vec![false; ft.count as usize]);
                let mut rsc_is_enc = rtbl.map_or_else(Vec::new, |rt| vec![false; rt.count as usize]);
                if let Some(et) = etbl {
                    for e in 0..stoc.num_entries {
                        if stoc.cell(e, et.col_idx).is_some() {
                            if let Some(ft) = ftbl
                                && let Some(fi) = stoc.cell(e, ft.col_idx)
                                && fi < file_is_enc.len()
                            {
                                file_is_enc[fi] = true;
                            }
                            if let Some(rt) = rtbl
                                && let Some(ri) = stoc.cell(e, rt.col_idx)
                                && ri < rsc_is_enc.len()
                            {
                                rsc_is_enc[ri] = true;
                            }
                        }
                    }
                }

                if let Some(ft) = ftbl {
                    for fi in 0..ft.count as usize {
                        if file_is_enc[fi] {
                            continue;
                        }
                        let eo = stoc.sec5 + ft.offset as usize + fi * ft.stride as usize;
                        let q0 = u64::from_le_bytes(stoc.bytes[eo..eo + 8].try_into()?);
                        let q1 = u64::from_le_bytes(stoc.bytes[eo + 8..eo + 16].try_into()?);
                        let off = ((q0 & 0x00FF_FFFF_FFFF) * 16) as usize;
                        let len = ((q1 * 16) as usize).min(sub.len().saturating_sub(off));
                        if (q0 >> 40) == 0 && len >= 0x40 && &sub[off..off + 4] == rpf9::RPF9_MAGIC {
                            verify_rpf_buf(
                                &sub[off..off + len],
                                tfit,
                                dump_mip0,
                                dumped,
                                total_cooked_tex,
                                total_unmodified_tex,
                            )?;
                        }
                    }
                }

                let (Some(rt), Some(ct)) = (rtbl, ctbl) else {
                    return Ok(());
                };
                let mut rsc_to_chunk = vec![None; rt.count as usize];
                for e in 0..stoc.num_entries {
                    if let (Some(ri), Some(ci)) = (stoc.cell(e, rt.col_idx), stoc.cell(e, ct.col_idx))
                        && ri < rsc_to_chunk.len()
                        && ci < ct.count as usize
                    {
                        rsc_to_chunk[ri] = Some(ci);
                    }
                }
                for ri in 0..rt.count as usize {
                    if rsc_is_enc[ri] {
                        continue;
                    }
                    let Some(ci) = rsc_to_chunk[ri] else { continue };
                    let ro = stoc.sec5 + rt.offset as usize + ri * rt.stride as usize;
                    let sys_w = u32::from_le_bytes(stoc.bytes[ro..ro + 4].try_into()?);
                    let gfx_w = u32::from_le_bytes(stoc.bytes[ro + 4..ro + 8].try_into()?);
                    let r_off16 = u32::from_le_bytes(stoc.bytes[ro + 12..ro + 16].try_into()?) as usize;
                    let sys_sz = (sys_w & !0xF) as usize;
                    let gfx_sz = (gfx_w & !0xF) as usize;
                    if gfx_sz == 0 || r_off16 * 16 + 0x10 > sub.len() {
                        continue;
                    }
                    let co = stoc.sec5 + ct.offset as usize + ci * ct.stride as usize;
                    let c_rel = u32::from_le_bytes(stoc.bytes[co..co + 4].try_into()?) as usize;
                    let n_ch = u16::from_le_bytes(stoc.bytes[co + 4..co + 6].try_into()?) as usize;
                    let cver = (u16::from_le_bytes(stoc.bytes[co + 6..co + 8].try_into()?) >> 8) as u8;
                    if n_ch == 0 || !matches!(cver, 2 | 4) {
                        continue;
                    }
                    let mut raw = Vec::with_capacity(sys_sz + gfx_sz);
                    let mut cur = r_off16 * 16 + 0x10;
                    let mut ok = true;
                    for k in 0..n_ch {
                        let cpos = co + c_rel + k * 8;
                        if cpos + 8 > stoc.bytes.len() {
                            ok = false;
                            break;
                        }
                        let val = u64::from_le_bytes(stoc.bytes[cpos..cpos + 8].try_into()?);
                        let Some(dc) = rpf9::decode_chunk_entry(val, cver) else {
                            ok = false;
                            break;
                        };
                        if cur + dc.comp_aligned as usize > sub.len() {
                            ok = false;
                            break;
                        }
                        let s = &sub[cur..cur + dc.comp_exact as usize];
                        if dc.codec == 3 {
                            match rpf9::zlib_decompress_exact(s, dc.uncomp_bytes as usize) {
                                Ok(v) => raw.extend_from_slice(&v),
                                Err(_) => {
                                    ok = false;
                                    break;
                                }
                            }
                        } else if dc.codec == 0 {
                            raw.extend_from_slice(s);
                        } else {
                            ok = false;
                            break;
                        }
                        cur += dc.comp_aligned as usize;
                    }
                    if !ok || raw.len() < sys_sz + gfx_sz {
                        continue;
                    }
                    let sys_seg = &raw[..sys_sz];
                    let gfx_seg = &raw[sys_sz..sys_sz + gfx_sz];
                    let mut o = 0usize;
                    while o + 0x48 <= sys_seg.len() {
                        let vtbl = u64::from_le_bytes(sys_seg[o..o + 8].try_into().unwrap());
                        let ptr18 = u64::from_le_bytes(sys_seg[o + 0x18..o + 0x20].try_into().unwrap());
                        let ptr20 = u64::from_le_bytes(sys_seg[o + 0x20..o + 0x28].try_into().unwrap());
                        let rtype = u16::from_le_bytes(sys_seg[o + 14..o + 16].try_into().unwrap());
                        if vtbl == 0
                            && ptr20 == 0
                            && (ptr18 >> 28) == 6
                            && (ptr18 >> 32) == 0
                            && rtype == 8
                            && (sys_seg[o + 0x44] & cook_rsc::PC_COOKED_LINEAR_FLAG) != 0
                            && sys_seg[o + 0x40] == 0
                        {
                            *total_cooked_tex += 1;
                            if !*dumped
                                && let Some(ref dump_path) = *dump_mip0
                            {
                                let w = u16::from_le_bytes(sys_seg[o + 0x38..o + 0x3a].try_into().unwrap());
                                let h = u16::from_le_bytes(sys_seg[o + 0x3a..o + 0x3c].try_into().unwrap());
                                let fmt = sys_seg[o + 0x3f];
                                let mips = sys_seg[o + 0x42];
                                let gfx_off = (ptr18 & 0x0FFF_FFFF) as usize;
                                let cnt = u32::from_le_bytes(sys_seg[o + 8..o + 12].try_into().unwrap()) as usize;
                                let bpe = u16::from_le_bytes(sys_seg[o + 12..o + 14].try_into().unwrap()) as usize;
                                let bytes = cnt * bpe;
                                println!("Dumping first PC-linear texture: {w}x{h} fmt={fmt} mips={mips} gfx_off={gfx_off:#x} bytes={bytes}");
                                std::fs::write(dump_path, &gfx_seg[gfx_off..gfx_off + bytes])?;
                                *dumped = true;
                            }
                            o += 0x70;
                            continue;
                        }
                        o += 8;
                    }
                    for u in cook_rsc::detect_grc_textures(sys_seg, gfx_seg.len()) {
                        if !u.desc.swizzle.xor() {
                            *total_unmodified_tex += 1;
                        }
                    }
                }
                Ok(())
            }

            if toc.tables.contains_key(&rpf9::TBL_RSC) || !toc.tables.contains_key(&rpf9::TBL_FILES) {
                let mut all = Vec::with_capacity(flen as usize);
                f.seek(SeekFrom::Start(0))?;
                f.read_to_end(&mut all)?;
                verify_rpf_buf(
                    &all,
                    &tfit,
                    &dump_mip0,
                    &mut dumped,
                    &mut total_cooked_tex,
                    &mut total_unmodified_tex,
                )?;
            } else {
                let ftbl = toc.tables.get(&rpf9::TBL_FILES).copied().unwrap();
                let mut top_enc = vec![false; ftbl.count as usize];
                if let Some(et) = toc.tables.get(&rpf9::TBL_ENC).copied() {
                    for e in 0..toc.num_entries {
                        if toc.cell(e, et.col_idx).is_some()
                            && let Some(fi) = toc.cell(e, ftbl.col_idx)
                            && fi < top_enc.len()
                        {
                            top_enc[fi] = true;
                        }
                    }
                }
                println!("Verified top-level PC RPF9: enc=0, {} entries", ftbl.count);
                for i in 0..ftbl.count as usize {
                    if top_enc[i] {
                        continue;
                    }
                    let eo = toc.sec5 + ftbl.offset as usize + i * ftbl.stride as usize;
                    let q0 = u64::from_le_bytes(toc.bytes[eo..eo + 8].try_into()?);
                    let q1 = u64::from_le_bytes(toc.bytes[eo + 8..eo + 16].try_into()?);
                    let off = (q0 & 0x00FF_FFFF_FFFF) * 16;
                    let len = (q1 * 16) as usize;
                    if (q0 >> 40) != 0 || len < 0x40 || off + (len as u64) > flen {
                        continue;
                    }
                    let mut shdr = [0u8; 4];
                    f.seek(SeekFrom::Start(off))?;
                    f.read_exact(&mut shdr)?;
                    if &shdr != rpf9::RPF9_MAGIC {
                        continue;
                    }
                    let mut sub = vec![0u8; len];
                    f.seek(SeekFrom::Start(off))?;
                    f.read_exact(&mut sub)?;
                    verify_rpf_buf(
                        &sub,
                        &tfit,
                        &dump_mip0,
                        &mut dumped,
                        &mut total_cooked_tex,
                        &mut total_unmodified_tex,
                    )?;
                }
            }
            println!(
                "VERIFICATION RESULT: cooked_pc_linear_textures={total_cooked_tex}, remaining_uncooked_textures={total_unmodified_tex}"
            );
        }
        Cmd::BuildSidecar {
            src_root,
            dst_pak,
            level,
            threads,
        } => {
            let t0 = Instant::now();
            let tfit = tfit2::Tfit2Context::load_from_exe(&cli.exe)?;
            println!(
                "Loaded {} TFIT2 keys in {:.1} ms; building HC-1 PC-linear sidecar {}...",
                tfit.keys.len(),
                t0.elapsed().as_secs_f64() * 1000.0,
                dst_pak.display()
            );
            let s = sidecar::build_sidecar_pack(&src_root, &dst_pak, &tfit, level, threads)?;
            let dt = t0.elapsed().as_secs_f64();
            println!(
                "SIDECAR DONE in {:.1}s: rpfs={}, nested={}, found={}, unique={}, deduped={}, skipped={}, raw_pc={:.2} GB, pak={:.2} GB",
                dt,
                s.rpfs_scanned,
                s.nested_rpfs_scanned,
                s.textures_found,
                s.textures_unique,
                s.textures_deduped,
                s.textures_skipped,
                s.raw_pc_bytes as f64 / 1e9,
                s.pak_bytes as f64 / 1e9,
            );
        }
        Cmd::BuildFastIndex {
            src_root,
            pak,
            dst_idx,
            threads,
        } => {
            let t0 = Instant::now();
            let tfit = tfit2::Tfit2Context::load_from_exe(&cli.exe)?;
            let (pak_count, entries, matched, collisions) =
                sidecar::build_fast_index(&src_root, &pak, &dst_idx, &tfit, threads)?;
            println!(
                "FAST INDEX DONE in {:.1}s -> {}: pak_count={}, fast_entries={}, matched={}/{} ({:.2}%), collisions={}",
                t0.elapsed().as_secs_f64(),
                dst_idx.display(),
                pak_count,
                entries,
                matched,
                pak_count,
                100.0 * matched as f64 / pak_count.max(1) as f64,
                collisions,
            );
        }
        Cmd::AuditSidecar { rpf } => {
            let tfit = tfit2::Tfit2Context::load_from_exe(&cli.exe)?;
            sidecar::audit_sidecar_rpf(&rpf, &tfit)?;
        }
        Cmd::Audit { rpf } => {
            use rustc_hash::FxHashMap;
            use std::io::{Read, Seek, SeekFrom};
            let tfit = tfit2::Tfit2Context::load_from_exe(&cli.exe)?;
            let mut f = std::fs::File::open(&rpf)?;
            let mut hdr = [0u8; 0x40];
            f.read_exact(&mut hdr)?;
            let sz1 = u32::from_le_bytes(hdr[4..8].try_into()?) as usize;
            f.seek(SeekFrom::Start(0))?;
            let mut toc_raw = vec![0u8; sz1];
            f.read_exact(&mut toc_raw)?;
            let toc = rpf9::parse_and_decrypt_toc(&toc_raw, &tfit)?;
            let ftbl = toc.tables.get(&rpf9::TBL_FILES).copied().expect("TBL_FILES");
            let mut ver_stats: FxHashMap<u32, (u64, u64, u64, u64)> = FxHashMap::default();
            let mut enc_nested = 0u64;
            let mut sub_file_rpfs = 0u64;
            let mut raw_bytes = 0u64;
            let mut nested_bytes = 0u64;
            for i in 0..ftbl.count as usize {
                let eo = toc.sec5 + ftbl.offset as usize + i * ftbl.stride as usize;
                let q0 = u64::from_le_bytes(toc.bytes[eo..eo + 8].try_into()?);
                let q1 = u64::from_le_bytes(toc.bytes[eo + 8..eo + 16].try_into()?);
                let off = (q0 & 0x00FF_FFFF_FFFF) * 16;
                let len = q1 * 16;
                if (q0 >> 40) != 0 || len < 0x40 {
                    raw_bytes += len;
                    continue;
                }
                f.seek(SeekFrom::Start(off))?;
                let mut shdr = [0u8; 0x40];
                f.read_exact(&mut shdr)?;
                if &shdr[0..4] != rpf9::RPF9_MAGIC {
                    raw_bytes += len;
                    continue;
                }
                nested_bytes += len;
                let ssz1 = u32::from_le_bytes(shdr[4..8].try_into()?) as usize;
                f.seek(SeekFrom::Start(off))?;
                let mut stoc_raw = vec![0u8; ssz1];
                f.read_exact(&mut stoc_raw)?;
                let stoc = rpf9::parse_and_decrypt_toc(&stoc_raw, &tfit)?;
                if stoc.tables.contains_key(&rpf9::TBL_ENC) {
                    enc_nested += 1;
                }
                if stoc.tables.contains_key(&rpf9::TBL_FILES) {
                    sub_file_rpfs += 1;
                }
                if let Some(rtbl) = stoc.tables.get(&rpf9::TBL_RSC).copied() {
                    for ri in 0..rtbl.count as usize {
                        let ro = stoc.sec5 + rtbl.offset as usize + ri * rtbl.stride as usize;
                        let sw = u32::from_le_bytes(stoc.bytes[ro..ro + 4].try_into()?) as u64;
                        let gw = u32::from_le_bytes(stoc.bytes[ro + 4..ro + 8].try_into()?) as u64;
                        let od = u32::from_le_bytes(stoc.bytes[ro + 8..ro + 12].try_into()?) as u64 * 16;
                        let ver = u32::from_le_bytes(stoc.bytes[ro + 16..ro + 20].try_into()?);
                        let e = ver_stats.entry(ver).or_default();
                        e.0 += 1;
                        e.1 += od;
                        e.2 += sw & !0xF;
                        e.3 += gw & !0xF;
                    }
                }
            }
            println!(
                "Audit {}: entries={} nested={:.2}GB raw={:.2}GB enc_nested={} multi_level={}",
                rpf.display(),
                ftbl.count,
                nested_bytes as f64 / 1e9,
                raw_bytes as f64 / 1e9,
                enc_nested,
                sub_file_rpfs
            );
            let mut rows: Vec<_> = ver_stats.into_iter().collect();
            rows.sort_by(|a, b| b.1.1.cmp(&a.1.1));
            println!("  Ver |   Count |  Disk GB |   Sys GB |   Gfx GB");
            for (ver, (cnt, disk, sys, gfx)) in rows {
                println!(
                    "  {:3} | {:7} | {:8.2} | {:8.2} | {:8.2}",
                    ver,
                    cnt,
                    disk as f64 / 1e9,
                    sys as f64 / 1e9,
                    gfx as f64 / 1e9
                );
            }
        }
        Cmd::BuildSignatureManifest {
            assets_root,
            out_tsv,
            orig_root,
        } => {
            let tfit = tfit2::Tfit2Context::load_from_exe(&cli.exe)?;
            let fallback_orig = if orig_root.is_none() {
                infer_orig_root_from_ro_manifest(&assets_root)
            } else {
                None
            };
            let eff_orig = orig_root.as_deref().or(fallback_orig.as_deref());
            let (total, top_pc, nested_pc, top_orig_rsa, nested_orig_rsa) =
                build_signature_manifest_for_assets_with_orig(
                    &assets_root,
                    &out_tsv,
                    &tfit,
                    eff_orig,
                )?;
            println!(
                "Wrote {} RPF9 SHA-256 signature entries to {} (top_pc={}, nested_pc={}; untouched_orig_rsa: top={}, nested={})",
                total,
                out_tsv.display(),
                top_pc,
                nested_pc,
                top_orig_rsa,
                nested_orig_rsa
            );
        }
        Cmd::Verify64kbTtpf {
            orig_root,
            cooked_root,
            save_single_hashes,
            compare_single_hashes,
            check_recook_single_exact,
            threads,
        } => {
            use rustc_hash::FxHashMap;
            use std::io::{Read, Write};
            let tables = bcpack::Tables::builtin()
                .map_err(|e| anyhow::anyhow!("loading bcpack tables: {e}"))?;
            let saved_map: Option<FxHashMap<(String, usize), (usize, [u8; 32])>> =
                if let Some(ref p) = compare_single_hashes {
                    let mut raw = Vec::new();
                    std::fs::File::open(p)?.read_to_end(&mut raw)?;
                    let mut cur = 0usize;
                    let count = u32::from_le_bytes(raw[0..4].try_into()?) as usize;
                    cur += 4;
                    let mut m = FxHashMap::default();
                    for _ in 0..count {
                        let klen = u16::from_le_bytes(raw[cur..cur + 2].try_into()?) as usize;
                        cur += 2;
                        let key = String::from_utf8(raw[cur..cur + klen].to_vec())?;
                        cur += klen;
                        let ti = u32::from_le_bytes(raw[cur..cur + 4].try_into()?) as usize;
                        cur += 4;
                        let blen = u32::from_le_bytes(raw[cur..cur + 4].try_into()?) as usize;
                        cur += 4;
                        let mut h = [0u8; 32];
                        h.copy_from_slice(&raw[cur..cur + 32]);
                        cur += 32;
                        m.insert((key, ti), (blen, h));
                    }
                    Some(m)
                } else {
                    None
                };

            let out_hashes_mtx = save_single_hashes
                .is_some()
                .then(|| parking_lot::Mutex::new(Vec::new()));

            let mut files = Vec::new();
            collect_ttpfs(&orig_root, &mut files)?;
            files.sort();
            let t0 = Instant::now();
            let mut tot = cook_ttpf::Verify64kbStats::default();
            for orig in &files {
                let rel = orig.strip_prefix(&orig_root)?;
                let rel_key = rel.to_string_lossy().replace('\\', "/");
                let cooked = cooked_root.join(rel);
                let st = cook_ttpf::verify_64kb_ttpf_pair(
                    &rel_key,
                    orig,
                    &cooked,
                    &tables,
                    check_recook_single_exact,
                    saved_map.as_ref(),
                    out_hashes_mtx.as_ref(),
                    threads,
                )?;
                if st.array_checked > 0 || st.single_anomalous > 0 || st.single_recook_byte_diff > 0 || st.single_hash_diff_vs_saved > 0 {
                    println!(
                        "  {:48} | single={:5} (anom={}, recook_diff={}, saved_diff={}) | array={:3} (anom={:3}) | subs={:6} (anom={:5})",
                        rel_key,
                        st.single_checked,
                        st.single_anomalous,
                        st.single_recook_byte_diff,
                        st.single_hash_diff_vs_saved,
                        st.array_checked,
                        st.array_anomalous,
                        st.subresources_checked,
                        st.subresources_anomalous,
                    );
                }
                tot.files_checked += st.files_checked;
                tot.single_checked += st.single_checked;
                tot.single_anomalous += st.single_anomalous;
                tot.single_recook_byte_diff += st.single_recook_byte_diff;
                tot.single_hash_diff_vs_saved += st.single_hash_diff_vs_saved;
                tot.array_checked += st.array_checked;
                tot.array_anomalous += st.array_anomalous;
                tot.subresources_checked += st.subresources_checked;
                tot.subresources_anomalous += st.subresources_anomalous;
            }

            if let (Some(out_p), Some(mtx)) = (save_single_hashes, out_hashes_mtx) {
                let mut vec = mtx.into_inner();
                vec.sort_by(|a, b| a.0.cmp(&b.0));
                if let Some(parent) = out_p.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let mut f = std::fs::File::create(&out_p)?;
                f.write_all(&(vec.len() as u32).to_le_bytes())?;
                for ((k, ti), (blen, h)) in &vec {
                    let kb = k.as_bytes();
                    f.write_all(&(kb.len() as u16).to_le_bytes())?;
                    f.write_all(kb)?;
                    f.write_all(&(*ti as u32).to_le_bytes())?;
                    f.write_all(&(*blen as u32).to_le_bytes())?;
                    f.write_all(h)?;
                }
                f.flush()?;
                println!("Saved {} single-slice 64KB hashes to {}", vec.len(), out_p.display());
            }

            println!(
                "VERIFY_64KB SUMMARY ({:.1}s across {} TTPFs): total_64kb={} | array_checked={} array_anomalous={} | single_checked={} single_anomalous={} single_recook_byte_diff={} single_hash_diff_vs_saved={} | subresources_checked={} subresources_anomalous={}",
                t0.elapsed().as_secs_f64(),
                tot.files_checked,
                tot.single_checked + tot.array_checked,
                tot.array_checked,
                tot.array_anomalous,
                tot.single_checked,
                tot.single_anomalous,
                tot.single_recook_byte_diff,
                tot.single_hash_diff_vs_saved,
                tot.subresources_checked,
                tot.subresources_anomalous,
            );
        }
        Cmd::Verify4kbPackedTtpf {
            orig_root,
            cooked_root,
            threads,
        } => {
            let tables = bcpack::Tables::builtin()
                .map_err(|e| anyhow::anyhow!("loading bcpack tables: {e}"))?;
            let mut files = Vec::new();
            collect_ttpfs(&orig_root, &mut files)?;
            files.sort();
            let t0 = Instant::now();
            let mut tot = cook_ttpf::Verify4kbPackedStats::default();
            for orig in &files {
                let rel = orig.strip_prefix(&orig_root)?;
                let rel_key = rel.to_string_lossy().replace('\\', "/");
                let cooked = cooked_root.join(rel);
                let st = cook_ttpf::verify_4kb_packed_ttpf_pair(
                    &rel_key,
                    orig,
                    &cooked,
                    &tables,
                    threads,
                )?;
                if st.packed_checked > 0 || st.span_mismatches > 0 {
                    println!(
                        "  {:52} | tex={:5} span_mis={} | packed={:3} (anom={:3}) | lv={:4} (anom={:4}) | subs={:6} (anom={:6}) | pad_nz={}",
                        rel_key,
                        st.total_textures,
                        st.span_mismatches,
                        st.packed_checked,
                        st.packed_anomalous,
                        st.levels_checked,
                        st.levels_anomalous,
                        st.subresources_checked,
                        st.subresources_anomalous,
                        st.orig_pad_nonzero,
                    );
                }
                tot.files_checked += st.files_checked;
                tot.total_textures += st.total_textures;
                tot.span_mismatches += st.span_mismatches;
                tot.packed_checked += st.packed_checked;
                tot.packed_anomalous += st.packed_anomalous;
                tot.levels_checked += st.levels_checked;
                tot.levels_anomalous += st.levels_anomalous;
                tot.subresources_checked += st.subresources_checked;
                tot.subresources_anomalous += st.subresources_anomalous;
                tot.orig_pad_nonzero += st.orig_pad_nonzero;
            }
            println!(
                "VERIFY_4KB_PACKED SUMMARY ({:.1}s across {} TTPFs, {} textures): span_mismatches={} | packed_checked={} packed_anomalous={} | levels_checked={} levels_anomalous={} | subresources_checked={} subresources_anomalous={} | orig_pad_nonzero={}",
                t0.elapsed().as_secs_f64(),
                tot.files_checked,
                tot.total_textures,
                tot.span_mismatches,
                tot.packed_checked,
                tot.packed_anomalous,
                tot.levels_checked,
                tot.levels_anomalous,
                tot.subresources_checked,
                tot.subresources_anomalous,
                tot.orig_pad_nonzero,
            );
        }
        Cmd::DumpTtpfSubresource {
            cooked_ttpf,
            tex_idx,
            slice,
            mip,
            out_bin,
        } => {
            use std::io::Write;
            let tables = bcpack::Tables::builtin()
                .map_err(|e| anyhow::anyhow!("loading bcpack tables: {e}"))?;
            let (w, h, fmt, data) =
                cook_ttpf::dump_cooked_ttpf_subresource(&cooked_ttpf, tex_idx, slice, mip, &tables)?;
            if let Some(parent) = out_bin.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut f = std::fs::File::create(&out_bin)?;
            f.write_all(&w.to_le_bytes())?;
            f.write_all(&h.to_le_bytes())?;
            f.write_all(&fmt.to_le_bytes())?;
            f.write_all(&(data.len() as u32).to_le_bytes())?;
            f.write_all(&data)?;
            f.flush()?;
            println!(
                "Dumped tex[{tex_idx}] s={slice} mip={mip} ({w}x{h} fmt={fmt}, {} bytes) -> {}",
                data.len(),
                out_bin.display()
            );
        }
        Cmd::CookGeomSidecar {
            orig_rpf,
            top_key,
            assets_rpf,
            dst,
            only_keys,
            max_sub_rpfs,
            codec,
            level,
            threads,
            include_swapped_ib,
        } => {
            let parsed_codec = cook_geom::GeomCodec::parse(&codec, level)?;
            let tfit = tfit2::Tfit2Context::load_from_exe(&cli.exe)?;
            let filter_set = if let Some(kp) = only_keys {
                let text = std::fs::read_to_string(&kp)?;
                let set: rustc_hash::FxHashSet<String> = text
                    .lines()
                    .map(|l| l.trim().replace('\\', "/").to_ascii_lowercase())
                    .filter(|l| !l.is_empty() && !l.starts_with('#'))
                    .collect();
                println!("Loaded {} filter archive keys from {}", set.len(), kp.display());
                Some(set)
            } else {
                None
            };
            let t0 = Instant::now();
            let s = cook_geom::cook_or_audit_top_rpf_geoms(
                &orig_rpf,
                assets_rpf.as_deref(),
                &top_key,
                dst.as_deref(),
                &tfit,
                parsed_codec,
                threads,
                include_swapped_ib,
                filter_set.as_ref(),
                max_sub_rpfs,
            )?;
            let dt = t0.elapsed().as_secs_f64();
            let a = &s.audit;
            let mut vers: Vec<_> = a.rsc_ver_hist.iter().collect();
            vers.sort_by_key(|(k, _)| **k);
            let mut pfmts: Vec<_> = a.pos_fmt_hist.iter().collect();
            pfmts.sort_by_key(|(k, _)| **k);
            println!(
                "GEOM SIDECAR DONE in {:.2}s ({:.1} MB/s in): top_key='{}' in={:.1} MB -> raw_pc={:.1} MB -> g6rg={:.1} MB (archives={}, geoms_written={})",
                dt,
                (s.bytes_in as f64 / (1024.0 * 1024.0)) / dt.max(0.001),
                top_key,
                s.bytes_in as f64 / (1024.0 * 1024.0),
                s.raw_sidecar_bytes as f64 / (1024.0 * 1024.0),
                s.sidecar_bytes_out as f64 / (1024.0 * 1024.0),
                s.archives_recorded,
                s.geoms_written,
            );
            println!(
                "  AUDIT: sub_rpfs={}/{} with_geoms | rsc={}/{} with_geoms (skipped_zero_gfx={} [{:.1} MB]) | geoms_total={} need_sidecar={} (pos_fmt16={}, pos_fmt6={}, pos_other={}; idx_fmt53={}, idx_std={}) | decode_errors={}",
                a.nested_rpfs_with_geoms,
                a.nested_rpfs_total,
                a.rsc_with_geoms,
                a.rsc_total,
                a.rsc_skipped_zero_gfx,
                a.bytes_skipped_zero_gfx as f64 / (1024.0 * 1024.0),
                a.geoms_total,
                a.geoms_need_sidecar,
                a.geoms_pos_fmt16,
                a.geoms_pos_fmt6,
                a.geoms_pos_other,
                a.geoms_idx_fmt53,
                a.geoms_idx_std,
                a.decode_errors,
            );
            println!(
                "  RAW BREAKDOWN: verts={} tris={} | vb_float3={:.1} MB, ib_norm_r16={:.1} MB, ib_swap_r16={:.1} MB | rsc_vers={:?} | pos_fmts={:?}",
                a.total_vertices,
                a.total_triangles,
                a.raw_vb_bytes as f64 / (1024.0 * 1024.0),
                a.raw_ib_normal_bytes as f64 / (1024.0 * 1024.0),
                a.raw_ib_swapped_bytes as f64 / (1024.0 * 1024.0),
                vers,
                pfmts,
            );
        }
        Cmd::RecompressG6rg {
            src,
            dst,
            codec,
            level,
            strip_swapped_ib,
            threads,
            verify_samples,
        } => {
            let parsed_codec = cook_geom::GeomCodec::parse(&codec, level)?;
            let t0 = Instant::now();
            let s = cook_geom::recompress_g6rg_file(
                &src,
                &dst,
                parsed_codec,
                strip_swapped_ib,
                threads,
                verify_samples,
            )?;
            let dt = t0.elapsed().as_secs_f64();
            let saved_pct = if s.bytes_in > 0 {
                (1.0 - (s.bytes_out as f64 / s.bytes_in as f64)) * 100.0
            } else {
                0.0
            };
            println!(
                "RECOMPRESS_G6RG DONE in {:.2}s: v{} -> v{} | codec={:?} strip_swap={} | {:.3} GiB -> {:.3} GiB (saved {:.3} GiB / {:.1}%) | raw {:.2} -> {:.2} GiB | geoms={} (stripped_swap={}) verified={}",
                dt,
                s.src_version,
                s.dst_version,
                parsed_codec,
                strip_swapped_ib,
                s.bytes_in as f64 / 1073741824.0,
                s.bytes_out as f64 / 1073741824.0,
                (s.bytes_in.saturating_sub(s.bytes_out)) as f64 / 1073741824.0,
                saved_pct,
                s.raw_bytes_in as f64 / 1073741824.0,
                s.raw_bytes_out as f64 / 1073741824.0,
                s.geoms,
                s.stripped_swap_count,
                s.verified_samples,
            );
        }
        Cmd::BenchG6rg {
            g6rg,
            samples,
            zstd_levels,
        } => {
            let levels: Vec<i32> = zstd_levels
                .split(',')
                .filter(|s| !s.trim().is_empty())
                .map(|s| s.trim().parse::<i32>())
                .collect::<std::result::Result<Vec<_>, _>>()?;
            cook_geom::bench_g6rg_file(&g6rg, samples, &levels)?;
        }
        Cmd::BuildGeomSignatureManifest {
            sidecar_dir,
            out_tsv,
        } => {
            let t0 = Instant::now();
            let n = cook_geom::build_geom_signature_manifest(&sidecar_dir, &out_tsv)?;
            println!(
                "Built PC DXR geometry sidecar SHA-256 manifest ({n} sidecars) -> {} in {:.2}s",
                out_tsv.display(),
                t0.elapsed().as_secs_f64()
            );
        }
        Cmd::VerifyGeomSidecar {
            g6rg,
            manifest_tsv,
            run_tamper_test,
        } => {
            cook_geom::verify_sidecar_against_manifest(&g6rg, &manifest_tsv)?;
            println!("OK: genuine sidecar '{}' passed SHA-256 manifest + block verification.", g6rg.display());
            if run_tamper_test {
                let tmp_dir = std::env::temp_dir().join("gta6_g6rg_tamper_test");
                std::fs::create_dir_all(&tmp_dir)?;
                let fname = g6rg.file_name().unwrap();
                let tampered = tmp_dir.join(fname);

                // Counter-example 1: 1-bit flip inside payload block
                std::fs::copy(&g6rg, &tampered)?;
                {
                    use std::io::{Read, Seek, SeekFrom, Write};
                    let mut f = std::fs::OpenOptions::new().read(true).write(true).open(&tampered)?;
                    let flen = f.metadata()?.len();
                    anyhow::ensure!(flen > 80, "sidecar too small for tamper test");
                    f.seek(SeekFrom::Start(64))?;
                    let mut b = [0u8; 1];
                    f.read_exact(&mut b)?;
                    b[0] ^= 0x01;
                    f.seek(SeekFrom::Start(64))?;
                    f.write_all(&b)?;
                    f.flush()?;
                }
                match cook_geom::verify_sidecar_against_manifest(&tampered, &manifest_tsv) {
                    Ok(()) => anyhow::bail!("SECURITY FAILURE: payload-tampered sidecar was NOT rejected!"),
                    Err(e) => println!("TAMPER COUNTER-EXAMPLE #1 (payload bit flip) REJECTED as required: {e}"),
                }

                // Counter-example 2: 1-bit flip inside tail index/metadata
                std::fs::copy(&g6rg, &tampered)?;
                {
                    use std::io::{Read, Seek, SeekFrom, Write};
                    let mut f = std::fs::OpenOptions::new().read(true).write(true).open(&tampered)?;
                    let flen = f.metadata()?.len();
                    let pos = flen - 36;
                    f.seek(SeekFrom::Start(pos))?;
                    let mut b = [0u8; 1];
                    f.read_exact(&mut b)?;
                    b[0] ^= 0x80;
                    f.seek(SeekFrom::Start(pos))?;
                    f.write_all(&b)?;
                    f.flush()?;
                }
                match cook_geom::verify_sidecar_against_manifest(&tampered, &manifest_tsv) {
                    Ok(()) => anyhow::bail!("SECURITY FAILURE: metadata-tampered sidecar was NOT rejected!"),
                    Err(e) => println!("TAMPER COUNTER-EXAMPLE #2 (index/meta bit flip) REJECTED as required: {e}"),
                }
                let _ = std::fs::remove_file(&tampered);
            }
        }
        Cmd::CookShaders {
            orig_shaders_rpf,
            dxil_pak,
            override_pak,
            emb_dxil_pak,
            manifest,
            out_rpf,
            out_sh0,
            out_sh1,
            level,
        } => {
            let t0 = Instant::now();
            cook_shaders::cook_shaders_rpf(
                &orig_shaders_rpf,
                &cli.exe,
                &dxil_pak,
                override_pak.as_deref(),
                emb_dxil_pak.as_deref(),
                &manifest,
                &out_rpf,
                out_sh0.as_deref(),
                out_sh1.as_deref(),
                level,
            )?;
            println!("CookShaders finished in {:.2}s", t0.elapsed().as_secs_f64());
        }
        Cmd::VerifyShaders { rpf } => {
            let t0 = Instant::now();
            cook_shaders::verify_cooked_shaders_rpf(&rpf, &cli.exe)?;
            println!("VerifyShaders OK in {:.2}s", t0.elapsed().as_secs_f64());
        }
        Cmd::ExportCompNames { rpf, out } => {
            let t0 = Instant::now();
            cook_shaders::export_comp_names_from_rpf(&rpf, &out)?;
            println!("ExportCompNames OK in {:.2}s", t0.elapsed().as_secs_f64());
        }
        Cmd::ExportGfxNames { rpf, out } => {
            let t0 = Instant::now();
            cook_shaders::export_gfx_names_from_rpf(&rpf, &out)?;
            println!("ExportGfxNames OK in {:.2}s", t0.elapsed().as_secs_f64());
        }
        Cmd::CookInputIcons { src, dst, level } => {
            let t0 = Instant::now();
            let cooked = rpf9::cook_input_icons_in_rpf(&src, &dst, level)?;
            println!(
                "CookInputIcons OK in {:.2}s: cooked {} input_icons.gfx file(s) -> {}",
                t0.elapsed().as_secs_f64(),
                cooked,
                dst.display()
            );
        }
        Cmd::VerifyInputIcons { rpf } => {
            let t0 = Instant::now();
            let (xbox_ok, pc_ok, sprites) = rpf9::verify_input_icons_in_rpf(&rpf)?;
            println!(
                "VerifyInputIcons OK in {:.2}s: xbox_icons={xbox_ok} pc_icons={pc_ok} total_sprites={sprites} ({})",
                t0.elapsed().as_secs_f64(),
                rpf.display()
            );
        }
        Cmd::CookPcUiPrefabs { src, dst, level } => {
            let t0 = Instant::now();
            let cooked = rpf9::cook_pc_ui_prefabs_in_rpf(&src, &dst, &cli.exe, level)?;
            println!(
                "CookPcUiPrefabs OK in {:.2}s: cooked {} UI prefab(s) -> {}",
                t0.elapsed().as_secs_f64(),
                cooked,
                dst.display()
            );
        }
        Cmd::VerifyPcUiPrefabs { rpf } => {
            let t0 = Instant::now();
            let verified = rpf9::verify_pc_ui_prefabs_in_rpf(&rpf, Some(&cli.exe))?;
            println!(
                "VerifyPcUiPrefabs OK in {:.2}s: verified {} PC Settings UI prefab(s) ({})",
                t0.elapsed().as_secs_f64(),
                verified,
                rpf.display()
            );
        }
        Cmd::ShrinkRpf9Overlay {
            cooked_rpf,
            orig_rpf,
            out_ovl,
            rel_path,
            base_sha256,
            verify_samples,
        } => {
            let _ = pc_ovl_builder::shrink_rpf9_to_overlay(
                &cooked_rpf,
                &orig_rpf,
                &out_ovl,
                &rel_path,
                &cli.exe,
                base_sha256.as_deref(),
                verify_samples,
            )?;
        }
        Cmd::VerifyPcOvl {
            ovl,
            orig_rpf,
            cooked_rpf,
            verify_samples,
        } => {
            let t0 = Instant::now();
            let (parsed, checked) = pc_ovl_builder::verify_pc_ovl_file(
                &ovl,
                &orig_rpf,
                cooked_rpf.as_deref(),
                verify_samples,
            )?;
            println!(
                "VerifyPcOvl OK in {:.2}s: {} | virt={:.3} GiB delta={:.3} GiB extents={} checked_slices={checked}",
                t0.elapsed().as_secs_f64(),
                parsed.rel_path,
                parsed.virtual_size as f64 / (1024.0 * 1024.0 * 1024.0),
                parsed.delta_file_size as f64 / (1024.0 * 1024.0 * 1024.0),
                parsed.extents.len(),
            );
        }
        Cmd::RecompressTtpfV2 {
            src,
            dst,
            codec,
            level,
            threads,
        } => {
            let use_zstd = match codec.to_ascii_lowercase().as_str() {
                "zstd" => true,
                "zlib" => false,
                other => anyhow::bail!("unsupported --codec '{other}' (expected zstd|zlib)"),
            };
            let t0 = Instant::now();
            let s = cook_ttpf_v2::recompress_ttpf_v2_file(&src, &dst, use_zstd, level, threads)?;
            let dt = t0.elapsed().as_secs_f64();
            let pct = if s.bytes_in > 0 {
                (s.bytes_out as f64 - s.bytes_in as f64) * 100.0 / s.bytes_in as f64
            } else {
                0.0
            };
            println!(
                "RecompressTtpfV2 OK in {:.2}s ({codec} L{level}): {} -> {} | {:.2} MiB -> {:.2} MiB ({:+.2}%) | chunks={} (comp={}, raw={})",
                dt,
                src.display(),
                dst.display(),
                s.bytes_in as f64 / (1024.0 * 1024.0),
                s.bytes_out as f64 / (1024.0 * 1024.0),
                pct,
                s.chunks_total,
                s.chunks_compressed,
                s.chunks_raw,
            );
        }
        Cmd::RecompressAllTtpfV2 {
            src_root,
            dst_root,
            codec,
            level,
            threads,
        } => {
            use std::io::Write;
            let use_zstd = match codec.to_ascii_lowercase().as_str() {
                "zstd" => true,
                "zlib" => false,
                other => anyhow::bail!("unsupported --codec '{other}' (expected zstd|zlib)"),
            };
            let mut files = Vec::new();
            collect_ttpfs(&src_root, &mut files)?;
            files.sort();
            let t_all = Instant::now();
            let mut tot_in = 0u64;
            let mut tot_out = 0u64;
            let mut tot_chunks = 0usize;
            for (idx, src) in files.iter().enumerate() {
                let rel = src.strip_prefix(&src_root).unwrap_or(src);
                let dst = dst_root.join(rel);
                let t0 = Instant::now();
                let s = cook_ttpf_v2::recompress_ttpf_v2_file(src, &dst, use_zstd, level, threads)?;
                tot_in += s.bytes_in;
                tot_out += s.bytes_out;
                tot_chunks += s.chunks_total;
                let pct = if s.bytes_in > 0 {
                    (s.bytes_out as f64 - s.bytes_in as f64) * 100.0 / s.bytes_in as f64
                } else {
                    0.0
                };
                println!(
                    "  [{:2}/{}] {:55} {:7.2} -> {:7.2} MiB ({:+6.2}%) chunks={:5} ({:.2}s)",
                    idx + 1,
                    files.len(),
                    rel.to_string_lossy().replace('\\', "/"),
                    s.bytes_in as f64 / (1024.0 * 1024.0),
                    s.bytes_out as f64 / (1024.0 * 1024.0),
                    pct,
                    s.chunks_total,
                    t0.elapsed().as_secs_f64(),
                );
                let _ = std::io::stdout().flush();
            }
            let dt = t_all.elapsed().as_secs_f64();
            let saved_gib = (tot_in as f64 - tot_out as f64) / (1024.0 * 1024.0 * 1024.0);
            println!(
                "RECOMPRESS_ALL_TTPF_V2 DONE ({codec} L{level}) in {:.1}s: {} files, {} chunks | {:.3} GiB -> {:.3} GiB (saved {:.3} GiB / {:+.2}%)",
                dt,
                files.len(),
                tot_chunks,
                tot_in as f64 / (1024.0 * 1024.0 * 1024.0),
                tot_out as f64 / (1024.0 * 1024.0 * 1024.0),
                saved_gib,
                if tot_in > 0 { (tot_out as f64 - tot_in as f64) * 100.0 / tot_in as f64 } else { 0.0 },
            );
        }
        Cmd::RecompressRpf9Deflate {
            cooked_rpf,
            out_rpf,
            orig_rpf,
            level,
            threads,
            preserve_top_offsets,
            sample_only,
        } => {
            let t0 = Instant::now();
            if sample_only > 0 {
                let orig = orig_rpf
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("--orig-rpf is required for --sample-only"))?;
                let p = repack_deflate::probe_rpf9_deflate_sample(
                    &cooked_rpf,
                    orig,
                    &cli.exe,
                    sample_only,
                )?;
                let cur_gib = p.cur_comp_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
                let z9_gib = p.z9_comp_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
                let ld12_gib = p.ld12_comp_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
                let scale = if p.cur_mod_rpf_bytes_probed > 0 {
                    p.total_mod_rpf_bytes as f64 / p.cur_mod_rpf_bytes_probed as f64
                } else {
                    1.0
                };
                let proj_z9_saved = (cur_gib - z9_gib) * scale;
                let proj_ld12_saved = (cur_gib - ld12_gib) * scale;
                println!(
                    "RPF9_DEFLATE_PROBE in {:.2}s: probed {}/{} mod sub-RPFs ({} chunks, uncomp={:.3} GiB) | cur={:.3} GiB -> z9={:.3} GiB ({:+.2}%, proj -{:.2} GiB) | ld12={:.3} GiB ({:+.2}%, proj -{:.2} GiB) | inflate: cur={:.1} MB/s -> ld12={:.1} MB/s",
                    t0.elapsed().as_secs_f64(),
                    p.subrpfs_probed,
                    p.subrpfs_total_modified,
                    p.chunks_probed,
                    p.uncomp_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
                    cur_gib,
                    z9_gib,
                    (z9_gib - cur_gib) * 100.0 / cur_gib.max(1e-9),
                    proj_z9_saved,
                    ld12_gib,
                    (ld12_gib - cur_gib) * 100.0 / cur_gib.max(1e-9),
                    proj_ld12_saved,
                    p.cur_inflate_mbs,
                    p.ld12_inflate_mbs,
                );
            } else {
                let s = repack_deflate::recompress_rpf9_deflate(
                    &cooked_rpf,
                    orig_rpf.as_deref(),
                    &out_rpf,
                    &cli.exe,
                    level,
                    threads,
                    preserve_top_offsets,
                )?;
                let dt = t0.elapsed().as_secs_f64();
                println!(
                    "RECOMPRESS_RPF9_DEFLATE DONE (L{level}, preserve_off={preserve_top_offsets}) in {:.1}s: {} -> {} | {:.3} GiB -> {:.3} GiB (saved {:.3} GiB) | subrpfs(repacked={}, verbatim={}) top_rscs={} chunks(shrunk={}, kept={})",
                    dt,
                    cooked_rpf.display(),
                    out_rpf.display(),
                    s.bytes_in as f64 / (1024.0 * 1024.0 * 1024.0),
                    s.bytes_out as f64 / (1024.0 * 1024.0 * 1024.0),
                    (s.bytes_in as f64 - s.bytes_out as f64) / (1024.0 * 1024.0 * 1024.0),
                    s.subrpfs_repacked,
                    s.subrpfs_verbatim,
                    s.top_rscs_repacked,
                    s.chunks_shrunk,
                    s.chunks_kept,
                );
            }
        }
        Cmd::RealignOvlVirtOffsets {
            base_cooked_rpf,
            orig_rpf,
            shifted_ovl,
            out_ovl,
            rel_path,
            base_sha256,
        } => {
            let _ = repack_deflate::realign_ovl_preserve_top_offsets(
                &base_cooked_rpf,
                &orig_rpf,
                &shifted_ovl,
                &out_ovl,
                &rel_path,
                &cli.exe,
                base_sha256.as_deref(),
            )?;
        }
        Cmd::BenchTtpfDecode {
            zlib_ttpf,
            zstd_ttpf,
            max_chunks,
        } => {
            repack_deflate::bench_ttpf_decode(&zlib_ttpf, &zstd_ttpf, max_chunks)?;
        }
        Cmd::ExpandPcOvl {
            ovl,
            orig_rpf,
            out_rpf,
            verify_samples,
        } => {
            let _ = pc_ovl_builder::expand_pc_ovl_to_rpf9(&ovl, &orig_rpf, &out_rpf, verify_samples)?;
        }
        Cmd::ProbeB2InnerRsc {
            base_cooked_rpf,
            orig_rpf,
            p3_ovl,
        } => {
            repack_deflate::probe_b2_inner_rsc(
                &base_cooked_rpf,
                &orig_rpf,
                p3_ovl.as_deref(),
                &cli.exe,
            )?;
        }
        Cmd::UpgradeOvlB2InnerRsc {
            in_ovl,
            orig_rpf,
            out_ovl,
            min_base_bytes,
            verify_samples,
        } => {
            repack_deflate::upgrade_ovl_b2_inner_rsc(
                &in_ovl,
                &orig_rpf,
                &out_ovl,
                &cli.exe,
                min_base_bytes,
                verify_samples,
            )?;
        }
        Cmd::CookModAssets {
            mod_dir,
            cache_dir,
            assets_dir,
            mod_pack_dirs,
            mod_rpf_dir,
            addon_pre_story000,
            backup_dir,
            in_place_rsc,
            level,
            threads,
        } => {
            let t0 = Instant::now();
            let tables = bcpack::Tables::builtin()
                .map_err(|e| anyhow::anyhow!("loading bcpack tables: {e}"))?;
            let resolved_cache = cache_dir.unwrap_or_else(|| {
                assets_dir
                    .as_deref()
                    .map(|a| a.join("_mod_ttpf_v2_cache"))
                    .unwrap_or_else(|| PathBuf::from("_mod_ttpf_v2_cache"))
            });
            let opts = cook_mod::CookModAssetsOptions {
                mod_dir,
                cache_dir: resolved_cache,
                assets_dir,
                exe_path: Some(cli.exe.clone()),
                mod_pack_dirs,
                mod_rpf_dir,
                addon_pre_story000,
                backup_dir,
                in_place_rsc,
                zlib_level: level,
                threads,
            };
            let summary = cook_mod::cook_mod_assets(&opts, &tables)?;
            println!(
                "CookModAssets finished in {:.2}s (ttpf_failed={}, rsc_failed={}, addon_packs={}, root_rpfs={})",
                t0.elapsed().as_secs_f64(),
                summary.ttpf_failed,
                summary.rsc_failed,
                summary.addon_packs_cooked,
                summary.root_rpfs_cooked,
            );
            if summary.ttpf_failed > 0 || summary.rsc_failed > 0 {
                anyhow::bail!(
                    "CookModAssets failed: ttpf_failed={} rsc_failed={}",
                    summary.ttpf_failed,
                    summary.rsc_failed
                );
            }
        }
        Cmd::RestoreVanillaAssets {
            assets_dir,
            backup_dir,
        } => {
            let t0 = Instant::now();
            let res = cook_mod::restore_vanilla_assets(&assets_dir, backup_dir.as_deref())?;
            println!(
                "RESTORE_VANILLA_SUMMARY restored_files={} removed_packs={} elapsed_s={:.2}",
                res.restored_files,
                res.removed_packs,
                t0.elapsed().as_secs_f64()
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod r48_tests {
    use super::*;

    #[test]
    fn test_checkpoint_marker_requires_exact_token() {
        let dir = std::env::temp_dir().join(format!(
            "rpf9_cooker_cp_test_{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("ttpf_sample.done");
        assert!(!checkpoint_marker_matches(&marker, "v3:s3:abc:toolA"));
        assert!(!checkpoint_marker_matches(&marker, ""));
        std::fs::write(&marker, "v3:s3:abc:toolA\n").unwrap();
        assert!(checkpoint_marker_matches(&marker, "v3:s3:abc:toolA"));
        assert!(!checkpoint_marker_matches(&marker, ""));
        std::fs::write(&marker, "\u{feff}v3:s3:abc:toolA\r\n").unwrap();
        assert!(checkpoint_marker_matches(&marker, "v3:s3:abc:toolA"));
        assert!(!checkpoint_marker_matches(&marker, "v3:s3:abc:toolB"));
        write_checkpoint_marker_atomic(&marker, "v3:s3:xyz:toolC").unwrap();
        assert!(checkpoint_marker_matches(&marker, "v3:s3:xyz:toolC"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_sha256_self_test_passes() {
        sha256::verify_self_test();
    }
}
