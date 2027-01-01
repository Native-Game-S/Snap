/*
 * snap_mod_api.h — Native Windows Mod SDK ABI v1 for snap (GTA VI PC Native Port)
 *
 * Original work. Pure C99/C11 ABI for native in-process Windows x64 mods hosted by
 * snap_platform.dll. Provides zero Xbox/D3D12X/XMem/UMA translation or bridge APIs.
 *
 * Required Mod DLL exports (C linkage, exact unmangled symbol names):
 *   __declspec(dllexport) int32_t Gta6ModGetInfo(Gta6ModInfoV1* out_info);
 *   __declspec(dllexport) int32_t Gta6ModStart(const Gta6ModHostApiV1* host);
 *   __declspec(dllexport) void    Gta6ModStop(void);
 *
 * Optional Mod DLL exports:
 *   __declspec(dllexport) void    Gta6ModOnWorldReady(void);
 *   __declspec(dllexport) void    Gta6ModUnload(void);
 */
#ifndef SNAP_MOD_API_H
#define SNAP_MOD_API_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define GTA6_MOD_ABI_VERSION   1u
#define GTA6_MOD_ABI_VERSION_2 2u
#define GTA6_MOD_POST_UPSCALE_FRAME_ABI_VERSION 1u

#if defined(_WIN32)
#define GTA6_MOD_EXPORT __declspec(dllexport)
#else
#define GTA6_MOD_EXPORT
#endif

typedef enum Gta6ModResult {
    GTA6_MOD_OK                = 0,
    GTA6_MOD_ERR_INVALID_ARG   = -1,
    GTA6_MOD_ERR_OUT_OF_RANGE  = -2,
    GTA6_MOD_ERR_PROTECTED_RVA = -3, /* Hit pe_relinker / PE header / .gta6pc protected region */
    GTA6_MOD_ERR_ACCESS_FAULT  = -4, /* SEH / VirtualQuery rejected memory access */
    GTA6_MOD_ERR_HOOK_CONFLICT = -5,
    GTA6_MOD_ERR_INTERNAL      = -6,
    GTA6_MOD_ERR_UNSUPPORTED   = -7  /* Reserved API not yet enabled in this host build */
} Gta6ModResult;

typedef enum Gta6ModLogLevel {
    GTA6_MOD_LOG_DEBUG = 0,
    GTA6_MOD_LOG_INFO  = 1,
    GTA6_MOD_LOG_WARN  = 2,
    GTA6_MOD_LOG_ERROR = 3
} Gta6ModLogLevel;

typedef enum Gta6ModFlags {
    GTA6_MOD_FLAG_NONE              = 0u,
    GTA6_MOD_FLAG_SUPPORTS_HOT_STOP = 1u << 0, /* Gta6ModStop() cleanly suspends features immediately */
    GTA6_MOD_FLAG_SUPPORTS_UNLOAD   = 1u << 1  /* Reserved; host defaults to keeping DLL mapped until exit */
} Gta6ModFlags;

typedef uint64_t Gta6ModHandle;

typedef void (*Gta6ModTickFn)(void* user_data, double delta_sec);

/*
 * Native Post-Upscale D3D12 Frame Context (ABI v2).
 * Delivered on RAGE's open Direct ID3D12GraphicsCommandList* immediately after upscaling
 * (TAA2 / AMD FSR 3.1 / FSR 4.1 / Intel XeSS 3 / NVIDIA DLSS 4.5 / External NGX), before
 * HUD/UI composition and before Frame Generation.
 *
 * Resource state contract:
 *   - output_resource is guaranteed in D3D12_RESOURCE_STATE_UNORDERED_ACCESS upon entry
 *     and MUST be left in D3D12_RESOURCE_STATE_UNORDERED_ACCESS upon return.
 *   - depth_resource and motion_vectors_resource are in PIXEL|NON_PIXEL_SHADER_RESOURCE.
 *   - Do NOT issue legacy ResourceBarrier calls on RAGE's output/depth/motion_vectors
 *     resources (they are Enhanced-Barrier managed); only transition your own private textures.
 *   - Host automatically restores RAGE descriptor heaps & PSO state after the callback returns.
 */
typedef enum Gta6ModUpscalerKind {
    GTA6_MOD_UPSCALER_TAA2    = 0u,
    GTA6_MOD_UPSCALER_FSR     = 1u,
    GTA6_MOD_UPSCALER_DLSS    = 2u,
    GTA6_MOD_UPSCALER_XESS    = 3u,
    GTA6_MOD_UPSCALER_EXT_NGX = 4u
} Gta6ModUpscalerKind;

typedef enum Gta6ModPostUpscaleFlags {
    GTA6_MOD_POST_UPSCALE_FLAG_HDR            = 1u << 0,
    GTA6_MOD_POST_UPSCALE_FLAG_RESET          = 1u << 1,
    GTA6_MOD_POST_UPSCALE_FLAG_DEPTH_INVERTED = 1u << 2
} Gta6ModPostUpscaleFlags;

typedef struct Gta6ModPostUpscaleFrameV1 {
    uint32_t struct_size;             /* sizeof(Gta6ModPostUpscaleFrameV1) == 136 */
    uint32_t abi_version;             /* GTA6_MOD_POST_UPSCALE_FRAME_ABI_VERSION (1) */
    void*    command_list;            /* ID3D12GraphicsCommandList* (DIRECT, open) */
    void*    output_resource;         /* ID3D12Resource* (HDR scene color, UAV state) */
    void*    depth_resource;          /* ID3D12Resource* (render-res depth, SRV state, nullable) */
    void*    motion_vectors_resource; /* ID3D12Resource* (render-res MVs, SRV state, nullable) */
    uint32_t render_width;
    uint32_t render_height;
    uint32_t output_width;
    uint32_t output_height;
    float    jitter_x;
    float    jitter_y;
    float    camera_pos[3];
    float    camera_right[3];
    float    camera_up[3];
    float    camera_forward[3];
    float    camera_near;
    float    camera_far;
    float    camera_fov_y;
    float    camera_aspect;
    uint32_t upscaler_kind;           /* Gta6ModUpscalerKind */
    uint32_t flags;                   /* Bitmask of Gta6ModPostUpscaleFlags */
} Gta6ModPostUpscaleFrameV1;

typedef void (*Gta6ModPostUpscaleFn)(void* user_data, const Gta6ModPostUpscaleFrameV1* frame);

/*
 * Native XInput Gamepad Filter Callback (ABI v2).
 * Invoked in-place immediately after XInputGetState succeeds so free-camera / photo-studio mods
 * can inspect or suppress controller buttons cleanly without IAT hooking.
 * `xinput_state` points to a Win32 XINPUT_STATE (16 bytes: dwPacketNumber + XINPUT_GAMEPAD).
 */
typedef void (*Gta6ModXInputFilterFn)(void* user_data, uint32_t slot, void* xinput_state);

/* Filled by the Mod inside Gta6ModGetInfo(). All strings must remain valid until Gta6ModStop(). */
typedef struct Gta6ModInfoV1 {
    uint32_t    struct_size; /* Must be set to sizeof(Gta6ModInfoV1) */
    uint32_t    abi_version; /* Must be GTA6_MOD_ABI_VERSION (1) */
    const char* mod_id;      /* UTF-8, must match mod.json "id" and folder name */
    const char* name;        /* UTF-8 display name */
    const char* version;     /* UTF-8 SemVer */
    const char* author;      /* UTF-8 author */
    uint32_t    flags;       /* Bitmask of Gta6ModFlags */
    uint32_t    reserved;    /* Must be 0 */
} Gta6ModInfoV1;

/* Provided by snap_platform.dll to Gta6ModStart(); pointer remains valid until process exit. */
typedef struct Gta6ModHostApiV1 {
    uint32_t    struct_size;
    uint32_t    abi_version;         /* GTA6_MOD_ABI_VERSION (1) */
    void*       host_ctx;            /* Opaque per-mod context, pass back as first arg */

    /* Primary game image facts (native snap.exe, zero spoofing) */
    uintptr_t   game_base;           /* GetModuleHandleW(NULL) */
    size_t      game_image_size;     /* SizeOfImage of snap.exe */
    const char* game_build;          /* e.g. "1.0.2.1" */
    const char* snap_version;    /* e.g. "0.1.0" / VERSION file string */

    /* Logging & directories (UTF-8; directory getters return byte length excluding NUL, or <0 on error) */
    void        (*log_utf8)(void* host_ctx, Gta6ModLogLevel level, const char* msg);
    int32_t     (*get_mod_dir_utf8)(void* host_ctx, char* out_buf, size_t out_cap);
    int32_t     (*get_mod_config_dir_utf8)(void* host_ctx, char* out_buf, size_t out_cap);

    /* Guarded RVA memory access (bounds + VirtualQuery + SEH + pe_relinker denylist on write) */
    Gta6ModResult (*rva_read_safe)(void* host_ctx, uint32_t rva, void* out_buf, size_t len);
    Gta6ModResult (*rva_write_safe)(void* host_ctx, uint32_t rva, const void* data, size_t len);

    /* Optional managed gameplay-only inline hook (blocked on protected RVAs; Phase 1 returns UNSUPPORTED) */
    Gta6ModResult (*hook_install)(
        void*          host_ctx,
        uint32_t       rva,
        void*          detour_fn,
        void**         out_orig_trampoline,
        Gta6ModHandle* out_handle
    );
    Gta6ModResult (*hook_remove)(void* host_ctx, Gta6ModHandle handle);

    /* Main-thread frame tick & read-only world queries */
    Gta6ModResult (*register_tick_cb)(
        void*          host_ctx,
        Gta6ModTickFn  fn,
        void*          user_data,
        Gta6ModHandle* out_handle
    );
    Gta6ModResult (*unregister_tick_cb)(void* host_ctx, Gta6ModHandle handle);

    uint32_t    (*is_3d_world_active)(void* host_ctx);  /* 1 when 3D world active, else 0 */
    uintptr_t   (*get_local_ped_ptr)(void* host_ctx);   /* Safe read of [game_base + 0x0ab56e38] */
    void*       (*get_game_hwnd)(void* host_ctx);       /* Native Win32 HWND (nullable before window init) */

    /* Returns 1 if [rva, rva + len) overlaps any PE header / pe_relinker patch / .gta6pc region */
    uint32_t    (*is_rva_protected)(void* host_ctx, uint32_t rva, size_t len);
} Gta6ModHostApiV1;

/*
 * Extended ABI v2 Host API table (strict prefix-compatible with Gta6ModHostApiV1).
 * Mods declaring abi_version=2 (or v1 mods verifying host->struct_size >= sizeof(Gta6ModHostApiV2))
 * may safely cast `const Gta6ModHostApiV1*` to `const Gta6ModHostApiV2*`.
 */
typedef struct Gta6ModHostApiV2 {
    Gta6ModHostApiV1 v1;

    /* Native vendor-agnostic post-upscale D3D12 render callback (all GPUs, all upscalers) */
    Gta6ModResult (*register_post_upscale_cb)(
        void*                 host_ctx,
        Gta6ModPostUpscaleFn  fn,
        void*                 user_data,
        Gta6ModHandle*        out_handle
    );
    Gta6ModResult (*unregister_post_upscale_cb)(void* host_ctx, Gta6ModHandle handle);

    /* Native XInput gamepad state filter callback (zero cost when unregistered) */
    Gta6ModResult (*register_xinput_filter_cb)(
        void*                  host_ctx,
        Gta6ModXInputFilterFn  fn,
        void*                  user_data,
        Gta6ModHandle*         out_handle
    );
    Gta6ModResult (*unregister_xinput_filter_cb)(void* host_ctx, Gta6ModHandle handle);
} Gta6ModHostApiV2;

#define GTA6_MOD_HOST_AS_V2(host_ptr) \
    (((host_ptr) && (host_ptr)->struct_size >= (uint32_t)sizeof(Gta6ModHostApiV2)) \
        ? (const Gta6ModHostApiV2*)(host_ptr) : NULL)

typedef int32_t (*Gta6ModGetInfoFn)(Gta6ModInfoV1* out_info);
typedef int32_t (*Gta6ModStartFn)(const Gta6ModHostApiV1* host);
typedef void    (*Gta6ModStopFn)(void);
typedef void    (*Gta6ModOnWorldReadyFn)(void);
typedef void    (*Gta6ModUnloadFn)(void);

#ifdef __cplusplus
}
#endif

#endif /* SNAP_MOD_API_H */
