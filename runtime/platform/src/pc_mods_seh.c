/*
 * pc_mods_seh.c — Minimal MSVC x64 Structured Exception Handling (SEH) guard
 * for synchronous host-to-mod ABI calls and guarded RVA memory reads/writes.
 *
 * Original work. Zero vectored exception interception; only guards explicit
 * synchronous mod boundaries so a faulty mod cannot crash the host main thread.
 */
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>

typedef void (*Gta6ModSehThunk)(void* ctx);

typedef struct Gta6ModSehResult {
    uint32_t caught;          /* 0 = clean return, 1 = exception caught */
    uint32_t exception_code;  /* NTSTATUS exception code */
    uint64_t exception_addr;  /* Faulting instruction address */
} Gta6ModSehResult;

static int gta6_mod_seh_filter(
    unsigned int code,
    EXCEPTION_POINTERS* ep,
    Gta6ModSehResult* out
) {
    /* Never swallow debugger / thread-name / OutputDebugString notifications */
    if (code == 0x406D1388u || code == 0x40010006u || code == 0x4001000Au) {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    if (out) {
        out->caught = 1u;
        out->exception_code = code;
        out->exception_addr = (ep && ep->ExceptionRecord)
            ? (uint64_t)(uintptr_t)ep->ExceptionRecord->ExceptionAddress
            : 0ull;
    }
    return EXCEPTION_EXECUTE_HANDLER;
}

void gta6_mod_seh_call(Gta6ModSehThunk thunk, void* ctx, Gta6ModSehResult* out) {
    if (out) {
        out->caught = 0u;
        out->exception_code = 0u;
        out->exception_addr = 0ull;
    }
    if (!thunk) {
        return;
    }
    __try {
        thunk(ctx);
    } __except (gta6_mod_seh_filter(GetExceptionCode(), GetExceptionInformation(), out)) {
        /* Recorded in *out */
    }
}

uint32_t gta6_mod_seh_memcpy(void* dst, const void* src, size_t len, Gta6ModSehResult* out) {
    if (out) {
        out->caught = 0u;
        out->exception_code = 0u;
        out->exception_addr = 0ull;
    }
    if (len == 0) {
        return 1u;
    }
    if (!dst || !src) {
        return 0u;
    }
    __try {
        memcpy(dst, src, len);
        return 1u;
    } __except (gta6_mod_seh_filter(GetExceptionCode(), GetExceptionInformation(), out)) {
        return 0u;
    }
}
