/*
 * mod_fault_test.c — 100% original Phase 1 SEH isolation test mod (NOT for distribution).
 *
 * Deliberately triggers an access violation (0xC0000005) inside Gta6ModStart() so we can verify
 * that doomsday_platform.dll's SEH guard catches the fault, marks mod_fault_test as FAULTED in
 * mods_state.json, and lets the host game continue cleanly without crashing.
 */
#include "../../mods_sdk/doomsday_mod_api.h"
#include <stdint.h>

static volatile uintptr_t g_fault_addr = 0x10u;

GTA6_MOD_EXPORT int32_t Gta6ModGetInfo(Gta6ModInfoV1* out_info) {
    if (!out_info) {
        return GTA6_MOD_ERR_INVALID_ARG;
    }
    out_info->struct_size = (uint32_t)sizeof(Gta6ModInfoV1);
    out_info->abi_version = GTA6_MOD_ABI_VERSION;
    out_info->mod_id      = "mod_fault_test";
    out_info->name        = "SEH 故障隔离测试 Mod";
    out_info->version     = "1.0.0";
    out_info->author      = "doomsday";
    out_info->flags       = GTA6_MOD_FLAG_NONE;
    out_info->reserved    = 0u;
    return GTA6_MOD_OK;
}

GTA6_MOD_EXPORT int32_t Gta6ModStart(const Gta6ModHostApiV1* host) {
    if (host && host->log_utf8) {
        host->log_utf8(
            host->host_ctx,
            GTA6_MOD_LOG_WARN,
            "intentionally triggering 0xC0000005 AV to verify SEH isolation"
        );
    }
    /* Intentional null-page write to raise STATUS_ACCESS_VIOLATION (0xC0000005) */
    volatile uint32_t* bad_ptr = (volatile uint32_t*)g_fault_addr;
    *bad_ptr = 0xBAD0F00Du;
    return GTA6_MOD_OK;
}

GTA6_MOD_EXPORT void Gta6ModStop(void) {
}
