/*
 * mod_hello.c — 100% original Phase 1 reference mod for doomsday native Mod SDK (ABI v1).
 *
 * Demonstrates:
 *   - Pure C ABI handshake (Gta6ModGetInfo / Gta6ModStart / Gta6ModStop / Gta6ModOnWorldReady)
 *   - Reading build metadata, guarded RVA read (DOS header "MZ" check), and protected-RVA verification
 *   - Logging to host doomsday.log + build/mods_logs/mod_hello.log
 *   - Clean hot-stop flag (supports_hot_stop = true) with zero background threads or GPU hooks
 */
#include "../../mods_sdk/doomsday_mod_api.h"
#include <stdio.h>
#include <stdint.h>

static const Gta6ModHostApiV1* g_host = NULL;
static Gta6ModHandle g_tick_handle = 0;
static uint32_t g_tick_count = 0;
static uint32_t g_world_ready_logged = 0;

static void hello_log(Gta6ModLogLevel level, const char* msg) {
    if (g_host && g_host->log_utf8) {
        g_host->log_utf8(g_host->host_ctx, level, msg);
    }
}

static void on_frame_tick(void* user_data, double delta_sec) {
    (void)user_data;
    g_tick_count++;
    /* Log only the first frame tick to prove frame-tick delivery with zero steady-state log noise. */
    if (g_tick_count == 1) {
        char buf[192];
        snprintf(
            buf,
            sizeof(buf),
            "first frame tick received (dt=%.4fs, 3d_active=%u)",
            delta_sec,
            g_host ? g_host->is_3d_world_active(g_host->host_ctx) : 0u
        );
        hello_log(GTA6_MOD_LOG_INFO, buf);
        /* Unregister after verifying tick delivery so steady-state frame cost returns to zero. */
        if (g_host && g_host->unregister_tick_cb && g_tick_handle != 0) {
            g_host->unregister_tick_cb(g_host->host_ctx, g_tick_handle);
            g_tick_handle = 0;
        }
    }
}

GTA6_MOD_EXPORT int32_t Gta6ModGetInfo(Gta6ModInfoV1* out_info) {
    if (!out_info) {
        return GTA6_MOD_ERR_INVALID_ARG;
    }
    out_info->struct_size = (uint32_t)sizeof(Gta6ModInfoV1);
    out_info->abi_version = GTA6_MOD_ABI_VERSION;
    out_info->mod_id      = "mod_hello";
    out_info->name        = "doomsday 示例 Mod";
    out_info->version     = "1.0.0";
    out_info->author      = "doomsday";
    out_info->flags       = GTA6_MOD_FLAG_SUPPORTS_HOT_STOP;
    out_info->reserved    = 0u;
    return GTA6_MOD_OK;
}

GTA6_MOD_EXPORT int32_t Gta6ModStart(const Gta6ModHostApiV1* host) {
    if (!host || host->abi_version != GTA6_MOD_ABI_VERSION) {
        return GTA6_MOD_ERR_INVALID_ARG;
    }
    g_host = host;
    g_tick_count = 0;
    g_world_ready_logged = 0;

    /* Exercise guarded RVA read (DOS header "MZ") and protected-RVA denylist check */
    uint8_t mz[2] = { 0, 0 };
    Gta6ModResult rd_rc = host->rva_read_safe(host->host_ctx, 0u, mz, sizeof(mz));
    uint32_t hdr_prot = host->is_rva_protected ? host->is_rva_protected(host->host_ctx, 0u, 4u) : 0u;
    uint32_t patch_prot = host->is_rva_protected ? host->is_rva_protected(host->host_ctx, 0x00b856a4u, 5u) : 0u;
    /* Attempt a guarded write into protected PE header — must be blocked with GTA6_MOD_ERR_PROTECTED_RVA */
    uint8_t dummy = 0x90u;
    Gta6ModResult wr_rc = host->rva_write_safe(host->host_ctx, 0u, &dummy, 1u);

    char dir_buf[260];
    dir_buf[0] = '\0';
    (void)host->get_mod_dir_utf8(host->host_ctx, dir_buf, sizeof(dir_buf));

    char msg[512];
    snprintf(
        msg,
        sizeof(msg),
        "post_init started: build=%s doomsday=%s base=0x%llx img_sz=0x%llx rva_read_mz=%d('%c%c') prot(hdr=%u,patch=%u) write_hdr_rc=%d dir=%s",
        host->game_build ? host->game_build : "?",
        host->doomsday_version ? host->doomsday_version : "?",
        (unsigned long long)host->game_base,
        (unsigned long long)host->game_image_size,
        (int)rd_rc,
        (mz[0] >= 32 && mz[0] < 127) ? (char)mz[0] : '?',
        (mz[1] >= 32 && mz[1] < 127) ? (char)mz[1] : '?',
        hdr_prot,
        patch_prot,
        (int)wr_rc,
        dir_buf
    );
    hello_log(GTA6_MOD_LOG_INFO, msg);

    if (host->register_tick_cb) {
        (void)host->register_tick_cb(host->host_ctx, on_frame_tick, NULL, &g_tick_handle);
    }
    return GTA6_MOD_OK;
}

GTA6_MOD_EXPORT void Gta6ModOnWorldReady(void) {
    if (!g_host || g_world_ready_logged) {
        return;
    }
    g_world_ready_logged = 1;
    uintptr_t ped = g_host->get_local_ped_ptr(g_host->host_ctx);
    uint32_t active3d = g_host->is_3d_world_active(g_host->host_ctx);
    char msg[256];
    snprintf(
        msg,
        sizeof(msg),
        "on_world_ready triggered: 3d_active=%u local_ped=0x%llx",
        active3d,
        (unsigned long long)ped
    );
    hello_log(GTA6_MOD_LOG_INFO, msg);
}

GTA6_MOD_EXPORT void Gta6ModStop(void) {
    if (g_host && g_host->unregister_tick_cb && g_tick_handle != 0) {
        g_host->unregister_tick_cb(g_host->host_ctx, g_tick_handle);
        g_tick_handle = 0;
    }
    hello_log(GTA6_MOD_LOG_INFO, "hot-stopped cleanly (Gta6ModStop)");
    g_host = NULL;
}
