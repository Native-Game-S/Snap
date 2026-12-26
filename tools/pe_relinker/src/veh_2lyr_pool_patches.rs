//! P0 Fix (`standard_vehicle_2lyr_compute` allocator concurrency & invariant hardening):
//! Pure x86-64 `.gta6pc` build-time EXE patches — ZERO runtime DLL exports, ZERO hooks/trampolines,
//! ZERO bridge markers, ZERO swallowed crashes.
//!
//! Root cause proven from `Native-Test-a248757.zip` (`session_20261222_171017`, `0xC0000005` WRITE
//! `0x2d55ac78482` @ `gta6pc.exe+0x262691d`, `tid=7440`, `RAX=nodes[0]`, `RCX=0`,
//! `RDX=0x4fffffffb`, `R8=0x0b47`) + full `game_scarlett_master.exe` disassembly:
//!
//! 1. `Vehicle2LyrUpdate` (`0x00bc0380`): split-lock TOCTOU across recursive lock `0x076b8e70`
//!    between unlocked size reads (`0x00bc0470` / `0x00bc0450` / `0x00bc0640`), free (`0x00bc04d0` /
//!    `0x00bc05b0`), re-alloc (`0x00bc0530` / `0x00bc0670`), and frame submit (`0x00bc0750`), plus
//!    unchecked re-read of `[rdi+4]` / `[rsi+0x54]` (can become `-1` under concurrent `FreeEntry`).
//!    Under parallel vehicle workers (`0x051c39a0` + `0x011e2338` / `0x000b9790` / `0x053f1a40` /
//!    `0x05a9ea50`) and shared entries (`refcount >= 1`), two threads can double-allocate the same
//!    `node_a`/`node_b`, orphaning its previous physical neighbors.
//! 2. `FreeEntry` (`0x00ad4fe0` @ `0x00ad5066`): releases `0x076b8e70` BEFORE zeroing `entries[i]+4..0x17`
//!    and decrementing `refcount` to `0`, creating a window where `Vehicle2LyrUpdate` allocates blocks
//!    onto an entry about to become `refcount=0`, which `AllocEntry` (`0x00d1d020`) then zeroes while
//!    its nodes remain linked in the physical list.
//! 3. `FreeBlock` (`0x00ad5100`):
//!    - At `0x00ad5228`, the `phys_prev` walk (`while r8 < 2n`) treats `0xFFFF (-1)` as `>= 2n`,
//!      zero-extends to `nodes[65535]` (`+1.25 MiB` zero heap memory), reads `free_next = 0`, and
//!      splices allocated `nodes[0]` (`free_next = -1`) into the free list!
//!    - At `0x00ad51cf`, free-slot exhaustion (`ax == HEAD`) hits `0x00ad52ab: int3` and falls
//!      through to `0x00ad51dc`, overwriting sentinel `nodes[HEAD]`.
//! 4. `AllocFromFreeList` (`0x02626830`), `AllocFromFreeListBack` (`0x02626930`), and
//!    `UnlinkFreeNode` (`0x026268f0`): never checked if `dst_node` was already linked in the physical
//!    list, never enforced `2n <= free_idx < HEAD`, and zero-extended `-1` (`0xFFFF`) into
//!    `0x4FFFFFFFB` (`+5 GiB` OOB write).
//!
//! All 6 patches live in `.gta6pc`, preserve Windows x64 ABI & lock order (`0x076b8e50 -> 0x076b8e70`),
//! and are verified by live x86-64 CPU execution unit tests in `#[cfg(test)]`.

use anyhow::{Result, bail};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Veh2LyrPoolStub {
    Vehicle2LyrUpdate,
    FreeEntryOrder,
    AllocFromFreeFront,
    AllocFromFreeBack,
    UnlinkFreeNode,
    FreeBlock,
}

#[derive(Debug, Clone, Copy)]
struct PoolAddrs {
    rage_lock: u32,
    rage_unlock: u32,
    lock_pool: u32,
    entries_count: u32,
    entries_ptr: u32,
    nodes_count: u32,
    nodes_ptr: u32,
    first_free: u32,
    head_sentinel: u32,
    tail_sentinel: u32,
    get_c1: u32,
    get_size_a: u32,
    free_entry_a: u32,
    alloc_entry_a: u32,
    free_entry_b: u32,
    get_size_b: u32,
    alloc_entry_b: u32,
    submit_frame: u32,
    free_block: u32,
    unlink_free: u32,
    free_entry_cleanup_vec: u32,
    free_entry_unlock_outer: u32,
}

const PROD_ADDRS: PoolAddrs = PoolAddrs {
    rage_lock: 0x0000_4b40,
    rage_unlock: 0x04d9_dab0,
    lock_pool: 0x076b_8e70,
    entries_count: 0x0908_efec,
    entries_ptr: 0x0908_eff0,
    nodes_count: 0x0908_f01c,
    nodes_ptr: 0x0908_f020,
    first_free: 0x0908_f02e,
    head_sentinel: 0x0908_f030,
    tail_sentinel: 0x0908_f032,
    get_c1: 0x00bc_0450,
    get_size_a: 0x00bc_0470,
    free_entry_a: 0x00bc_04d0,
    alloc_entry_a: 0x00bc_0530,
    free_entry_b: 0x00bc_05b0,
    get_size_b: 0x00bc_0640,
    alloc_entry_b: 0x00bc_0670,
    submit_frame: 0x00bc_0750,
    free_block: 0x00ad_5100,
    unlink_free: 0x0262_68f0,
    free_entry_cleanup_vec: 0x00ad_5082,
    free_entry_unlock_outer: 0x00ad_50a9,
};

fn disp32(from_next: u32, target: u32) -> Result<[u8; 4]> {
    let d = i64::from(target) - i64::from(from_next);
    if d < i64::from(i32::MIN) || d > i64::from(i32::MAX) {
        bail!("veh_2lyr disp32 out of range: {from_next:#x} -> {target:#x}");
    }
    Ok((d as i32).to_le_bytes())
}

struct CodeBuf {
    base_rva: u32,
    code: Vec<u8>,
    rel32_fixups: Vec<(usize, u32, u32)>, // (disp32_off, trailing_imm_bytes, target_rva)
}

impl CodeBuf {
    fn new(base_rva: u32) -> Self {
        Self {
            base_rva,
            code: Vec::with_capacity(512),
            rel32_fixups: Vec::new(),
        }
    }

    fn pos(&self) -> usize {
        self.code.len()
    }

    fn emit(&mut self, bytes: &[u8]) {
        self.code.extend_from_slice(bytes);
    }

    fn emit_rip_rva(&mut self, prefix: &[u8], target_rva: u32) {
        self.emit(prefix);
        let off = self.code.len();
        self.emit(&[0, 0, 0, 0]);
        self.rel32_fixups.push((off, 0, target_rva));
    }

    fn emit_call_rva(&mut self, target_rva: u32) {
        self.emit_rip_rva(&[0xE8], target_rva);
    }

    fn emit_jmp_rva(&mut self, target_rva: u32) {
        self.emit_rip_rva(&[0xE9], target_rva);
    }

    fn emit_jcc_rva(&mut self, cc: u8, target_rva: u32) {
        self.emit_rip_rva(&[0x0F, cc], target_rva);
    }

    fn emit_jmp_local(&mut self) -> usize {
        self.emit(&[0xE9, 0, 0, 0, 0]);
        self.code.len() - 4
    }

    fn emit_jcc_local(&mut self, cc: u8) -> usize {
        self.emit(&[0x0F, cc, 0, 0, 0, 0]);
        self.code.len() - 4
    }

    fn patch_local(&mut self, fix_off: usize, target_off: usize) -> Result<()> {
        let next = fix_off + 4;
        let rel = i32::try_from((target_off as i64) - (next as i64))?;
        self.code[fix_off..fix_off + 4].copy_from_slice(&rel.to_le_bytes());
        Ok(())
    }

    fn patch_all_local(&mut self, fixes: &[usize], target_off: usize) -> Result<()> {
        for &f in fixes {
            self.patch_local(f, target_off)?;
        }
        Ok(())
    }

    fn finish(mut self) -> Result<Vec<u8>> {
        for (fix_off, trailing, target_rva) in self.rel32_fixups {
            let next_rva = self.base_rva + (fix_off as u32) + 4 + trailing;
            let rel = disp32(next_rva, target_rva)?;
            self.code[fix_off..fix_off + 4].copy_from_slice(&rel);
        }
        Ok(self.code)
    }
}

pub(crate) fn emit_veh_2lyr_pool_stub(stub_rva: u32, kind: Veh2LyrPoolStub) -> Result<Vec<u8>> {
    match kind {
        Veh2LyrPoolStub::Vehicle2LyrUpdate => emit_vehicle_2lyr_update(stub_rva, &PROD_ADDRS),
        Veh2LyrPoolStub::FreeEntryOrder => emit_free_entry_order(stub_rva, &PROD_ADDRS),
        Veh2LyrPoolStub::AllocFromFreeFront => emit_alloc_from_free(stub_rva, &PROD_ADDRS, false),
        Veh2LyrPoolStub::AllocFromFreeBack => emit_alloc_from_free(stub_rva, &PROD_ADDRS, true),
        Veh2LyrPoolStub::UnlinkFreeNode => emit_unlink_free_node(stub_rva, &PROD_ADDRS),
        Veh2LyrPoolStub::FreeBlock => emit_free_block(stub_rva, &PROD_ADDRS),
    }
}

/// Emit inline check: `entries_ptr != NULL && idx < entries_count && entries[idx].refcount != 0`.
/// Clobbers `rax`, `rcx`. On invalid, jumps to one of the appended fixups in `fail_jumps`.
fn emit_check_entry_live_ebp(cb: &mut CodeBuf, a: &PoolAddrs, fail_jumps: &mut Vec<usize>) {
    // mov rax, [rip + entries_ptr]
    cb.emit_rip_rva(&[0x48, 0x8B, 0x05], a.entries_ptr);
    // test rax, rax; je fail
    cb.emit(&[0x48, 0x85, 0xC0]);
    fail_jumps.push(cb.emit_jcc_local(0x84));
    // cmp ebp, [rip + entries_count]; jae fail
    cb.emit_rip_rva(&[0x3B, 0x2D], a.entries_count);
    fail_jumps.push(cb.emit_jcc_local(0x83));
    // mov ecx, ebp; lea rcx, [rcx + rcx*2]; shl rcx, 4
    cb.emit(&[0x89, 0xE9, 0x48, 0x8D, 0x0C, 0x49, 0x48, 0xC1, 0xE1, 0x04]);
    // cmp byte ptr [rax + rcx + 0x18], 0; je fail
    cb.emit(&[0x80, 0x7C, 0x08, 0x18, 0x00]);
    fail_jumps.push(cb.emit_jcc_local(0x84));
}

/// Patch 1 (`0x00bc0380`, 8 B): `Vehicle2LyrUpdate(rcx=shader_data, edx=req_size_a, r8=holder) -> rax`
/// Holds recursive lock `0x076b8e70` across Block A check/free/alloc, Block B+bitmap check/free/alloc,
/// and `0x00bc0750` submission, validating entry index & `refcount != 0` under lock.
fn emit_vehicle_2lyr_update(stub_rva: u32, a: &PoolAddrs) -> Result<Vec<u8>> {
    let mut cb = CodeBuf::new(stub_rva);
    let mut unlock_ret_jumps = Vec::new();

    // push r12; push rsi; push rdi; push rbp; push rbx; sub rsp, 0x20 (5*8 + 8 + 32 = 80B, 16B aligned)
    cb.emit(&[0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xEC, 0x20]);
    // mov rsi, rcx; mov r12d, edx; mov rdi, r8
    cb.emit(&[0x48, 0x89, 0xCE, 0x41, 0x89, 0xD4, 0x4C, 0x89, 0xC7]);
    // lea rcx, [rip + lock_pool]; call rage_lock
    cb.emit_rip_rva(&[0x48, 0x8D, 0x0D], a.lock_pool);
    cb.emit_call_rva(a.rage_lock);
    // xor ebx, ebx (default return NULL in rbx)
    cb.emit(&[0x31, 0xDB]);

    // --- Block A ---
    // mov ebp, dword ptr [rdi + 4]
    cb.emit(&[0x8B, 0x6F, 0x04]);
    // cmp ebp, -1; je block_b
    cb.emit(&[0x83, 0xFD, 0xFF]);
    let j_a_neg1 = cb.emit_jcc_local(0x84);
    emit_check_entry_live_ebp(&mut cb, a, &mut unlock_ret_jumps);
    // mov ecx, ebp; call get_size_a (0x00bc0470)
    cb.emit(&[0x89, 0xE9]);
    cb.emit_call_rva(a.get_size_a);
    // cmp eax, r12d; jae block_b
    cb.emit(&[0x44, 0x39, 0xE0]);
    let j_a_fit = cb.emit_jcc_local(0x83);
    // mov ecx, ebp; call free_entry_a (0x00bc04d0)
    cb.emit(&[0x89, 0xE9]);
    cb.emit_call_rva(a.free_entry_a);
    // mov ecx, dword ptr [rdi + 4]; cmp ecx, ebp; jne unlock_ret
    cb.emit(&[0x8B, 0x4F, 0x04, 0x39, 0xE9]);
    unlock_ret_jumps.push(cb.emit_jcc_local(0x85));
    // mov edx, r12d; call alloc_entry_a (0x00bc0530)
    cb.emit(&[0x44, 0x89, 0xE2]);
    cb.emit_call_rva(a.alloc_entry_a);

    // --- Block B ---
    let lbl_block_b = cb.pos();
    cb.patch_local(j_a_neg1, lbl_block_b)?;
    cb.patch_local(j_a_fit, lbl_block_b)?;
    // mov ebp, dword ptr [rsi + 0x54]; cmp ebp, -1; je unlock_ret
    cb.emit(&[0x8B, 0x6E, 0x54, 0x83, 0xFD, 0xFF]);
    unlock_ret_jumps.push(cb.emit_jcc_local(0x84));
    emit_check_entry_live_ebp(&mut cb, a, &mut unlock_ret_jumps);
    // mov ecx, ebp; call get_c1 (0x00bc0450)
    cb.emit(&[0x89, 0xE9]);
    cb.emit_call_rva(a.get_c1);
    // movsx ecx, byte ptr [rsi + 0x15b]
    cb.emit(&[0x0F, 0xBE, 0x8E, 0x5B, 0x01, 0x00, 0x00]);
    // movsx edx, byte ptr [rsi + 0x15c]
    cb.emit(&[0x0F, 0xBE, 0x96, 0x5C, 0x01, 0x00, 0x00]);
    // add edx, ecx; cmp eax, edx; jb realloc_b
    cb.emit(&[0x01, 0xCA, 0x39, 0xD0]);
    let j_b_realloc = cb.emit_jcc_local(0x82);
    // mov ecx, ebp; call get_size_b (0x00bc0640)
    cb.emit(&[0x89, 0xE9]);
    cb.emit_call_rva(a.get_size_b);
    // movzx ecx, byte ptr [rsi + 0x15d]; cmp eax, ecx; je submit
    cb.emit(&[0x0F, 0xB6, 0x8E, 0x5D, 0x01, 0x00, 0x00, 0x39, 0xC8]);
    let j_b_ok = cb.emit_jcc_local(0x84);

    // realloc_b:
    let lbl_realloc_b = cb.pos();
    cb.patch_local(j_b_realloc, lbl_realloc_b)?;
    // mov ecx, ebp; call free_entry_b (0x00bc05b0)
    cb.emit(&[0x89, 0xE9]);
    cb.emit_call_rva(a.free_entry_b);
    // mov ecx, dword ptr [rsi + 0x54]; cmp ecx, ebp; jne unlock_ret
    cb.emit(&[0x8B, 0x4E, 0x54, 0x39, 0xE9]);
    unlock_ret_jumps.push(cb.emit_jcc_local(0x85));
    // movsx r9d, byte [rsi+0x15d]; movsx r8d, byte [rsi+0x15c]; movsx edx, byte [rsi+0x15b]
    cb.emit(&[0x44, 0x0F, 0xBE, 0x8E, 0x5D, 0x01, 0x00, 0x00]);
    cb.emit(&[0x44, 0x0F, 0xBE, 0x86, 0x5C, 0x01, 0x00, 0x00]);
    cb.emit(&[0x0F, 0xBE, 0x96, 0x5B, 0x01, 0x00, 0x00]);
    // call alloc_entry_b (0x00bc0670)
    cb.emit_call_rva(a.alloc_entry_b);

    // --- SubmitToFrameList (0x00bc0750) ---
    let lbl_submit = cb.pos();
    cb.patch_local(j_b_ok, lbl_submit)?;
    // mov ebp, dword ptr [rdi + 4]; cmp ebp, -1; je unlock_ret
    cb.emit(&[0x8B, 0x6F, 0x04, 0x83, 0xFD, 0xFF]);
    unlock_ret_jumps.push(cb.emit_jcc_local(0x84));
    emit_check_entry_live_ebp(&mut cb, a, &mut unlock_ret_jumps);
    // mov ecx, ebp
    cb.emit(&[0x89, 0xE9]);
    // xor r8d, r8d; cmp byte [rsi+0x15c], 0; setne r8b
    cb.emit(&[0x45, 0x31, 0xC0, 0x80, 0xBE, 0x5C, 0x01, 0x00, 0x00, 0x00, 0x41, 0x0F, 0x95, 0xC0]);
    // xor edx, edx; cmp byte [rsi+0x15b], 0; setne dl
    cb.emit(&[0x31, 0xD2, 0x80, 0xBE, 0x5B, 0x01, 0x00, 0x00, 0x00, 0x0F, 0x95, 0xC2]);
    // call submit_frame (0x00bc0750); mov rbx, rax
    cb.emit_call_rva(a.submit_frame);
    cb.emit(&[0x48, 0x89, 0xC3]);

    // --- unlock_ret ---
    let lbl_unlock_ret = cb.pos();
    cb.patch_all_local(&unlock_ret_jumps, lbl_unlock_ret)?;
    // lea rcx, [rip + lock_pool]; call rage_unlock
    cb.emit_rip_rva(&[0x48, 0x8D, 0x0D], a.lock_pool);
    cb.emit_call_rva(a.rage_unlock);
    // mov rax, rbx; add rsp, 0x20; pop rbx; pop rbp; pop rdi; pop rsi; pop r12; ret
    cb.emit(&[
        0x48, 0x89, 0xD8, 0x48, 0x83, 0xC4, 0x20, 0x5B, 0x5D, 0x5F, 0x5E, 0x41, 0x5C, 0xC3,
    ]);
    cb.finish()
}

/// Patch 2 (`0x00ad5066..0x00ad507a`, 20 B, inside `FreeEntry 0x00ad4fe0`):
/// While holding BOTH `0x076b8e50` and `0x076b8e70` (`rdi=&entries[idx]`, `rsi=&0x076b8e70`,
/// `rbx=idx*0x30`), zero `entries[idx]+4..0x17` and decrement `refcount` (`+0x18`) BEFORE unlocking
/// `0x076b8e70`, preventing `Vehicle2LyrUpdate` from sneaking in and allocating onto a dying entry.
fn emit_free_entry_order(stub_rva: u32, a: &PoolAddrs) -> Result<Vec<u8>> {
    let mut cb = CodeBuf::new(stub_rva);
    // xor eax, eax
    cb.emit(&[0x31, 0xC0]);
    // mov qword ptr [rdi + 0x04], rax  (offset_a, offset_b = 0)
    cb.emit(&[0x48, 0x89, 0x47, 0x04]);
    // mov qword ptr [rdi + 0x0c], rax  (size_a, size_b, bitmap_off = 0)
    cb.emit(&[0x48, 0x89, 0x47, 0x0C]);
    // mov dword ptr [rdi + 0x14], eax  (c2, c1 = 0)
    cb.emit(&[0x89, 0x47, 0x14]);
    // dec byte ptr [rdi + 0x18]        (refcount 1 -> 0 atomically inside 0x076b8e70!)
    cb.emit(&[0xFE, 0x4F, 0x18]);
    // mov rcx, rsi; call rage_unlock (0x04d9dab0)
    cb.emit(&[0x48, 0x89, 0xF1]);
    cb.emit_call_rva(a.rage_unlock);
    // mov rdi, [rip + entries_ptr]
    cb.emit_rip_rva(&[0x48, 0x8B, 0x3D], a.entries_ptr);
    // mov al, byte ptr [rdi + rbx + 0x18]; test al, al; jne 0x00ad50a9; jmp 0x00ad5082
    cb.emit(&[0x8A, 0x44, 0x1F, 0x18, 0x84, 0xC0]);
    cb.emit_jcc_rva(0x85, a.free_entry_unlock_outer);
    cb.emit_jmp_rva(a.free_entry_cleanup_vec);
    cb.finish()
}

/// Patch 3 (`0x02626830`, front) & Patch 4 (`0x02626930`, back):
/// `AllocFromFreeList(cx=dst_node, edx=req_size) -> al: bool`
/// 1. Validates `dst_node < 2n`, `req_size > 0`, `nodes != NULL`.
/// 2. Self-heals double-alloc: if `nodes[dst_node]` is currently linked (`size != 0 || phys != -1`),
///    calls `FreeBlock(dst_node)` first so physical neighbors are never orphaned.
/// 3. Walks the free list with strict `2n <= ax < HEAD` range check and step budget `<= total`.
/// 4. Validates all physical & free-list neighbor indices `< total` before mutating any node.
fn emit_alloc_from_free(stub_rva: u32, a: &PoolAddrs, is_back: bool) -> Result<Vec<u8>> {
    let mut cb = CodeBuf::new(stub_rva);
    let mut fail_jumps = Vec::new();

    // push rbp; push rdi; push rsi; push rbx; sub rsp, 0x28 (4*8 + 8 + 40 = 80B, 16B aligned)
    cb.emit(&[0x55, 0x57, 0x56, 0x53, 0x48, 0x83, 0xEC, 0x28]);
    // movzx ebx, cx (dst_node); mov esi, edx (req_size)
    cb.emit(&[0x0F, 0xB7, 0xD9, 0x89, 0xD6]);
    // test esi, esi; je fail
    cb.emit(&[0x85, 0xF6]);
    fail_jumps.push(cb.emit_jcc_local(0x84));

    // mov r8, [rip + nodes_ptr]; test r8, r8; je fail
    cb.emit_rip_rva(&[0x4C, 0x8B, 0x05], a.nodes_ptr);
    cb.emit(&[0x4D, 0x85, 0xC0]);
    fail_jumps.push(cb.emit_jcc_local(0x84));
    // movzx r9d, word [rip + first_free] (2n); cmp ebx, r9d; jae fail
    cb.emit_rip_rva(&[0x44, 0x0F, 0xB7, 0x0D], a.first_free);
    cb.emit(&[0x44, 0x39, 0xCB]);
    fail_jumps.push(cb.emit_jcc_local(0x83));
    // mov ebp, dword [rip + nodes_count] (total); cmp ebp, 3; jb fail
    cb.emit_rip_rva(&[0x8B, 0x2D], a.nodes_count);
    cb.emit(&[0x83, 0xFD, 0x03]);
    fail_jumps.push(cb.emit_jcc_local(0x82));

    // rdi = &nodes[dst_node]: mov eax, ebx; lea rax, [rax+rax*4]; lea rdi, [r8+rax*4]
    cb.emit(&[0x89, 0xD8, 0x48, 0x8D, 0x04, 0x80, 0x49, 0x8D, 0x3C, 0x80]);
    // If nodes[dst_node].size != 0 || *(u32*)&nodes[dst_node] != 0xffffffff -> call FreeBlock(dst_node)
    cb.emit(&[0x83, 0x7F, 0x0C, 0x00]);
    let j_heal_sz = cb.emit_jcc_local(0x85);
    cb.emit(&[0x83, 0x3F, 0xFF]);
    let j_dst_clean = cb.emit_jcc_local(0x84);

    let lbl_heal = cb.pos();
    cb.patch_local(j_heal_sz, lbl_heal)?;
    // movzx ecx, bx; call free_block
    cb.emit(&[0x0F, 0xB7, 0xCB]);
    cb.emit_call_rva(a.free_block);
    // Reload volatile regs after call
    cb.emit_rip_rva(&[0x4C, 0x8B, 0x05], a.nodes_ptr);
    cb.emit(&[0x4D, 0x85, 0xC0]);
    fail_jumps.push(cb.emit_jcc_local(0x84));
    cb.emit_rip_rva(&[0x44, 0x0F, 0xB7, 0x0D], a.first_free);
    cb.emit_rip_rva(&[0x8B, 0x2D], a.nodes_count);
    cb.emit(&[0x89, 0xD8, 0x48, 0x8D, 0x04, 0x80, 0x49, 0x8D, 0x3C, 0x80]);

    let lbl_dst_clean = cb.pos();
    cb.patch_local(j_dst_clean, lbl_dst_clean)?;
    // r10d = HEAD, r11d = TAIL; verify r10d < ebp && r11d < ebp && r9d <= r10d
    cb.emit_rip_rva(&[0x44, 0x0F, 0xB7, 0x15], a.head_sentinel);
    cb.emit_rip_rva(&[0x44, 0x0F, 0xB7, 0x1D], a.tail_sentinel);
    cb.emit(&[0x41, 0x39, 0xEA]); // cmp r10d, ebp
    fail_jumps.push(cb.emit_jcc_local(0x83));
    cb.emit(&[0x41, 0x39, 0xEB]); // cmp r11d, ebp
    fail_jumps.push(cb.emit_jcc_local(0x83));
    cb.emit(&[0x45, 0x39, 0xD1]); // cmp r9d, r10d
    fail_jumps.push(cb.emit_jcc_local(0x87)); // ja fail

    // Initial free node:
    // front: eax = nodes[HEAD].free_next (+4), stop_sent = TAIL (r11d), link_off = 4
    // back : eax = nodes[TAIL].free_prev (+6), stop_sent = HEAD (r10d), link_off = 6
    let link_off: u8 = if is_back { 0x06 } else { 0x04 };
    if !is_back {
        // mov eax, r10d; lea rax, [rax+rax*4]; movzx eax, word [r8 + rax*4 + 4]
        cb.emit(&[0x44, 0x89, 0xD0, 0x48, 0x8D, 0x04, 0x80, 0x41, 0x0F, 0xB7, 0x44, 0x80, 0x04]);
    } else {
        // mov eax, r11d; lea rax, [rax+rax*4]; movzx eax, word [r8 + rax*4 + 6]
        cb.emit(&[0x44, 0x89, 0xD8, 0x48, 0x8D, 0x04, 0x80, 0x41, 0x0F, 0xB7, 0x44, 0x80, 0x06]);
    }
    // mov ecx, ebp (step budget = total)
    cb.emit(&[0x89, 0xE9]);

    let lbl_loop = cb.pos();
    // Compare eax against stop sentinel
    if !is_back {
        cb.emit(&[0x44, 0x39, 0xD8]); // cmp eax, r11d (TAIL)
    } else {
        cb.emit(&[0x44, 0x39, 0xD0]); // cmp eax, r10d (HEAD)
    }
    fail_jumps.push(cb.emit_jcc_local(0x84));
    // Hard range check: 2n <= eax < HEAD (r9d <= eax < r10d)
    cb.emit(&[0x44, 0x39, 0xC8]); // cmp eax, r9d
    fail_jumps.push(cb.emit_jcc_local(0x82)); // jb fail
    cb.emit(&[0x44, 0x39, 0xD0]); // cmp eax, r10d
    fail_jumps.push(cb.emit_jcc_local(0x83)); // jae fail
    // Step budget check: test ecx, ecx; je fail; dec ecx
    cb.emit(&[0x85, 0xC9]);
    fail_jumps.push(cb.emit_jcc_local(0x84));
    cb.emit(&[0xFF, 0xC9]);
    // rdx = &nodes[eax]
    cb.emit(&[0x89, 0xC2, 0x48, 0x8D, 0x14, 0x92, 0x49, 0x8D, 0x14, 0x90]);
    // cmp dword ptr [rdx + 0x0c], esi; jae found
    cb.emit(&[0x39, 0x72, 0x0C]);
    let j_found = cb.emit_jcc_local(0x83);
    // movzx eax, word ptr [rdx + link_off]; jmp loop
    cb.emit(&[0x0F, 0xB7, 0x42, link_off]);
    let j_back_loop = cb.emit_jmp_local();
    cb.patch_local(j_back_loop, lbl_loop)?;

    // --- found --- (eax = free_idx, rdx = &nodes[free_idx], rdi = &nodes[dst_node], ebx = dst_node, esi = req_size)
    let lbl_found = cb.pos();
    cb.patch_local(j_found, lbl_found)?;
    // Validate phys_prev (ecx) < ebp and phys_next (r10d) < ebp before mutating anything!
    cb.emit(&[0x0F, 0xB7, 0x4A, 0x02, 0x39, 0xE9]); // movzx ecx, word [rdx+2]; cmp ecx, ebp
    fail_jumps.push(cb.emit_jcc_local(0x83));
    cb.emit(&[0x44, 0x0F, 0xB7, 0x12, 0x41, 0x39, 0xEA]); // movzx r10d, word [rdx]; cmp r10d, ebp
    fail_jumps.push(cb.emit_jcc_local(0x83));
    // If exact fit ([rdx+0xc] == esi), also validate free_prev < ebp && free_next < ebp
    cb.emit(&[0x39, 0x72, 0x0C]); // cmp [rdx+0xc], esi
    let j_not_exact_chk = cb.emit_jcc_local(0x85);
    cb.emit(&[0x44, 0x0F, 0xB7, 0x5A, 0x06, 0x41, 0x39, 0xEB]); // movzx r11d, [rdx+6]; cmp r11d, ebp
    fail_jumps.push(cb.emit_jcc_local(0x83));
    cb.emit(&[0x44, 0x0F, 0xB7, 0x5A, 0x04, 0x41, 0x39, 0xEB]); // movzx r11d, [rdx+4]; cmp r11d, ebp
    fail_jumps.push(cb.emit_jcc_local(0x83));

    let lbl_mutate = cb.pos();
    cb.patch_local(j_not_exact_chk, lbl_mutate)?;

    if !is_back {
        // Front allocation (exact semantics of 0x02626887..0x026268e5):
        // nodes[dst].size = esi
        cb.emit(&[0x89, 0x77, 0x0C]);
        // nodes[free].size -= esi; r11b = (rem == 0)
        cb.emit(&[0x29, 0x72, 0x0C, 0x41, 0x0F, 0x94, 0xC3]);
        // r9d = nodes[free].offset; nodes[dst].offset = r9d; nodes[free].offset = r9d + esi
        cb.emit(&[0x44, 0x8B, 0x4A, 0x08, 0x44, 0x89, 0x4F, 0x08, 0x41, 0x01, 0xF1, 0x44, 0x89, 0x4A, 0x08]);
        // nodes[dst].phys_prev = cx; nodes[cx].phys_next = bx
        cb.emit(&[0x66, 0x89, 0x4F, 0x02]);
        cb.emit(&[0x48, 0x8D, 0x0C, 0x89, 0x66, 0x41, 0x89, 0x1C, 0x88]);
        // test r11b, r11b; je partial_front
        cb.emit(&[0x45, 0x84, 0xDB]);
        let j_partial = cb.emit_jcc_local(0x84);
        // Exact fit front: nodes[dst].phys_next = r10w; nodes[r10d].phys_prev = bx; call UnlinkFreeNode(eax)
        cb.emit(&[0x66, 0x44, 0x89, 0x17]);
        cb.emit(&[0x4F, 0x8D, 0x14, 0x92, 0x66, 0x43, 0x89, 0x5C, 0x90, 0x02]);
        cb.emit(&[0x89, 0xC1]);
        cb.emit_call_rva(a.unlink_free);
        let j_done_exact = cb.emit_jmp_local();
        // Partial fit front: nodes[dst].phys_next = ax; nodes[free].phys_prev = bx
        let lbl_partial = cb.pos();
        cb.patch_local(j_partial, lbl_partial)?;
        cb.emit(&[0x66, 0x89, 0x07, 0x66, 0x89, 0x5A, 0x02]);
        let lbl_ok = cb.pos();
        cb.patch_local(j_done_exact, lbl_ok)?;
    } else {
        // Back allocation (exact semantics of 0x02626987..0x026269e0):
        // nodes[dst].size = esi
        cb.emit(&[0x89, 0x77, 0x0C]);
        // r11d = nodes[free].size - esi; nodes[free].size = r11d
        cb.emit(&[0x44, 0x8B, 0x5A, 0x0C, 0x41, 0x29, 0xF3, 0x44, 0x89, 0x5A, 0x0C]);
        // r9d = nodes[free].offset + r11d; nodes[dst].offset = r9d
        cb.emit(&[0x44, 0x8B, 0x4A, 0x08, 0x45, 0x01, 0xD9, 0x44, 0x89, 0x4F, 0x08]);
        // nodes[dst].phys_next = r10w; nodes[r10d].phys_prev = bx
        cb.emit(&[0x66, 0x44, 0x89, 0x17]);
        cb.emit(&[0x4F, 0x8D, 0x14, 0x92, 0x66, 0x43, 0x89, 0x5C, 0x90, 0x02]);
        // test r11d, r11d; jne partial_back
        cb.emit(&[0x45, 0x85, 0xDB]);
        let j_partial = cb.emit_jcc_local(0x85);
        // Exact fit back: nodes[dst].phys_prev = cx; nodes[cx].phys_next = bx; call UnlinkFreeNode(eax)
        cb.emit(&[0x66, 0x89, 0x4F, 0x02]);
        cb.emit(&[0x48, 0x8D, 0x0C, 0x89, 0x66, 0x41, 0x89, 0x1C, 0x88]);
        cb.emit(&[0x89, 0xC1]);
        cb.emit_call_rva(a.unlink_free);
        let j_done_exact = cb.emit_jmp_local();
        // Partial fit back: nodes[dst].phys_prev = ax; nodes[free].phys_next = bx
        let lbl_partial = cb.pos();
        cb.patch_local(j_partial, lbl_partial)?;
        cb.emit(&[0x66, 0x89, 0x47, 0x02, 0x66, 0x89, 0x1A]);
        let lbl_ok = cb.pos();
        cb.patch_local(j_done_exact, lbl_ok)?;
    }

    // mov al, 1; jmp epilogue
    cb.emit(&[0xB0, 0x01]);
    let j_ok_ret = cb.emit_jmp_local();

    let lbl_fail = cb.pos();
    cb.patch_all_local(&fail_jumps, lbl_fail)?;
    cb.emit(&[0x31, 0xC0]); // xor eax, eax

    let lbl_epi = cb.pos();
    cb.patch_local(j_ok_ret, lbl_epi)?;
    // add rsp, 0x28; pop rbx; pop rsi; pop rdi; pop rbp; ret
    cb.emit(&[0x48, 0x83, 0xC4, 0x28, 0x5B, 0x5E, 0x5F, 0x5D, 0xC3]);
    cb.finish()
}

/// Patch 5 (`0x026268f0`, 10 B — original crash function containing `0x0262691d`):
/// `UnlinkFreeNode(cx=free_idx) -> void` (leaf function).
/// Validates `2n <= cx < HEAD` and `free_prev < total` / `free_next < total` before any write.
fn emit_unlink_free_node(stub_rva: u32, a: &PoolAddrs) -> Result<Vec<u8>> {
    let mut cb = CodeBuf::new(stub_rva);
    let mut ret_jumps = Vec::new();

    // mov rax, [rip + nodes_ptr]; test rax, rax; je ret
    cb.emit_rip_rva(&[0x48, 0x8B, 0x05], a.nodes_ptr);
    cb.emit(&[0x48, 0x85, 0xC0]);
    ret_jumps.push(cb.emit_jcc_local(0x84));
    // movzx ecx, cx
    cb.emit(&[0x0F, 0xB7, 0xC9]);
    // movzx r10d, word [rip + first_free]; cmp ecx, r10d; jb ret
    cb.emit_rip_rva(&[0x44, 0x0F, 0xB7, 0x15], a.first_free);
    cb.emit(&[0x44, 0x39, 0xD1]);
    ret_jumps.push(cb.emit_jcc_local(0x82));
    // movzx r11d, word [rip + head_sentinel]; cmp ecx, r11d; jae ret
    cb.emit_rip_rva(&[0x44, 0x0F, 0xB7, 0x1D], a.head_sentinel);
    cb.emit(&[0x44, 0x39, 0xD9]);
    ret_jumps.push(cb.emit_jcc_local(0x83));
    // mov r10d, dword [rip + nodes_count] (total)
    cb.emit_rip_rva(&[0x44, 0x8B, 0x15], a.nodes_count);
    // lea rcx, [rcx + rcx*4]
    cb.emit(&[0x48, 0x8D, 0x0C, 0x89]);
    // movzx r8d, word [rax + rcx*4 + 6] (free_prev); movzx edx, word [rax + rcx*4 + 4] (free_next)
    cb.emit(&[0x44, 0x0F, 0xB7, 0x44, 0x88, 0x06, 0x0F, 0xB7, 0x54, 0x88, 0x04]);
    // cmp r8d, r10d; jae skip_prev
    cb.emit(&[0x45, 0x39, 0xD0]);
    let j_skip_prev = cb.emit_jcc_local(0x83);
    // mov r9d, r8d; lea r9, [r9+r9*4]; mov word [rax + r9*4 + 4], dx
    cb.emit(&[0x45, 0x89, 0xC1, 0x4F, 0x8D, 0x0C, 0x89, 0x66, 0x42, 0x89, 0x54, 0x88, 0x04]);

    let lbl_skip_prev = cb.pos();
    cb.patch_local(j_skip_prev, lbl_skip_prev)?;
    // cmp edx, r10d; jae skip_next
    cb.emit(&[0x44, 0x39, 0xD2]);
    let j_skip_next = cb.emit_jcc_local(0x83);
    // mov r9d, edx; lea r9, [r9+r9*4]; mov word [rax + r9*4 + 6], r8w
    cb.emit(&[0x41, 0x89, 0xD1, 0x4F, 0x8D, 0x0C, 0x89, 0x66, 0x46, 0x89, 0x44, 0x88, 0x06]);

    let lbl_skip_next = cb.pos();
    cb.patch_local(j_skip_next, lbl_skip_next)?;
    // mov qword ptr [rax + rcx*4], -1
    cb.emit(&[0x48, 0xC7, 0x04, 0x88, 0xFF, 0xFF, 0xFF, 0xFF]);

    let lbl_ret = cb.pos();
    cb.patch_all_local(&ret_jumps, lbl_ret)?;
    cb.emit(&[0xC3]);
    cb.finish()
}

/// Patch 6 (`0x00ad5100`, 8 B): `FreeBlock(cx=alloc_node_idx) -> void`
/// Full hardened coalescing free:
/// 1. Validates `cx < 2n` and `phys_prev`/`phys_next < total` (no `-1` OOB write).
/// 2. Coalesces with left and/or right free blocks (`2n <= idx < HEAD`), delegating right-free
///    unlinking to hardened `UnlinkFreeNode` (`0x026268f0`).
/// 3. Closes `0x00ad51cf` exhaustion fall-through (no `int3`, never overwrites `nodes[HEAD]`).
/// 4. Bounds the `phys_prev` walk (`0x00ad5228`) by `total` steps and validates `2n <= pred <= HEAD`
///    and `2n <= next_free <= TAIL` (eliminating `0xFFFF -> nodes[65535] -> 0 -> nodes[0]`!).
fn emit_free_block(stub_rva: u32, a: &PoolAddrs) -> Result<Vec<u8>> {
    let mut cb = CodeBuf::new(stub_rva);
    let mut epi_jumps = Vec::new();

    // push r15; push r14; push r13; push r12; push rsi; push rdi; push rbp; push rbx; sub rsp, 0x28
    // 8*8 + 8 + 40 = 112B (16B aligned), 32B shadow space
    cb.emit(&[
        0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xEC,
        0x28,
    ]);
    // mov r15, [rip + nodes_ptr]; test r15, r15; je epi
    cb.emit_rip_rva(&[0x4C, 0x8B, 0x3D], a.nodes_ptr);
    cb.emit(&[0x4D, 0x85, 0xFF]);
    epi_jumps.push(cb.emit_jcc_local(0x84));

    // movzx ebx, cx (alloc_idx)
    cb.emit(&[0x0F, 0xB7, 0xD9]);
    // movzx ecx, word [rip + first_free] (2n); cmp ebx, ecx; jae epi
    cb.emit_rip_rva(&[0x0F, 0xB7, 0x0D], a.first_free);
    cb.emit(&[0x39, 0xCB]);
    epi_jumps.push(cb.emit_jcc_local(0x83));
    // mov r12d, dword [rip + nodes_count] (total); cmp r12d, 3; jb epi
    cb.emit_rip_rva(&[0x44, 0x8B, 0x25], a.nodes_count);
    cb.emit(&[0x41, 0x83, 0xFC, 0x03]);
    epi_jumps.push(cb.emit_jcc_local(0x82));
    // movzx r14d, word [rip + head_sentinel] (HEAD); cmp r14d, r12d; jae epi
    cb.emit_rip_rva(&[0x44, 0x0F, 0xB7, 0x35], a.head_sentinel);
    cb.emit(&[0x45, 0x39, 0xE6]);
    epi_jumps.push(cb.emit_jcc_local(0x83));

    // r13 = &nodes[ebx]
    cb.emit(&[0x4C, 0x8D, 0x2C, 0x9B, 0x4F, 0x8D, 0x2C, 0xAF]);
    // Already-freed check: if size == 0 && *(u64*)r13 == -1 -> return
    cb.emit(&[0x41, 0x83, 0x7D, 0x0C, 0x00]); // cmp dword [r13+0xc], 0
    let j_do_free = cb.emit_jcc_local(0x85);
    cb.emit(&[0x49, 0x83, 0x7D, 0x00, 0xFF]); // cmp qword [r13], -1
    epi_jumps.push(cb.emit_jcc_local(0x84));

    let lbl_do_free = cb.pos();
    cb.patch_local(j_do_free, lbl_do_free)?;
    // edi = phys_prev ([r13 + 2]), esi = phys_next ([r13 + 0])
    cb.emit(&[0x41, 0x0F, 0xB7, 0x7D, 0x02, 0x41, 0x0F, 0xB7, 0x75, 0x00]);
    // Validate edi < total && esi < total; if invalid, just reset node[ebx] safely
    cb.emit(&[0x44, 0x39, 0xE7]); // cmp edi, r12d
    let j_bad_nbr1 = cb.emit_jcc_local(0x83);
    cb.emit(&[0x44, 0x39, 0xE6]); // cmp esi, r12d
    let j_bad_nbr2 = cb.emit_jcc_local(0x83);

    // Check prev_is_free: (ecx <= edi && edi < r14d) -> al; next_is_free: (ecx <= esi && esi < r14d) -> bpl
    // Note: ecx = 2n, r14d = HEAD, r12d = total
    cb.emit(&[0x39, 0xCF]); // cmp edi, ecx
    let j_prev_not_free1 = cb.emit_jcc_local(0x82); // jb
    cb.emit(&[0x44, 0x39, 0xF7]); // cmp edi, r14d
    let j_prev_not_free2 = cb.emit_jcc_local(0x83); // jae

    // --- Case 1: prev (edi) IS free ---
    // Merge ebx into edi:
    // r8 = &nodes[edi]
    cb.emit(&[0x4C, 0x8D, 0x04, 0xBF, 0x4F, 0x8D, 0x04, 0x87]);
    // eax = nodes[ebx].size; nodes[edi].size += eax; nodes[ebx].size = 0
    cb.emit(&[0x41, 0x8B, 0x45, 0x0C, 0x41, 0x01, 0x40, 0x0C, 0x41, 0xC7, 0x45, 0x0C, 0x00, 0x00, 0x00, 0x00]);
    // nodes[edi].phys_next = si; nodes[esi].phys_prev = di; *(u64*)&nodes[ebx] = -1
    cb.emit(&[0x66, 0x41, 0x89, 0x30]);
    cb.emit(&[0x4C, 0x8D, 0x0C, 0xB6, 0x66, 0x43, 0x89, 0x7C, 0x8F, 0x02]);
    cb.emit(&[0x49, 0xC7, 0x45, 0x00, 0xFF, 0xFF, 0xFF, 0xFF]);
    // Now check if next (esi) is ALSO free: 2n <= esi < HEAD
    cb.emit(&[0x39, 0xCE]); // cmp esi, ecx
    epi_jumps.push(cb.emit_jcc_local(0x82));
    cb.emit(&[0x44, 0x39, 0xF6]); // cmp esi, r14d
    epi_jumps.push(cb.emit_jcc_local(0x83));
    // r9 = &nodes[esi] (note r9 = esi*5 already in r9!)
    cb.emit(&[0x4F, 0x8D, 0x0C, 0x8F]);
    // Validate p_next = nodes[esi].phys_next < total
    cb.emit(&[0x41, 0x0F, 0xB7, 0x01, 0x44, 0x39, 0xE0]); // movzx eax, [r9]; cmp eax, r12d
    epi_jumps.push(cb.emit_jcc_local(0x83));
    // nodes[edi].size += nodes[esi].size; nodes[esi].size = 0
    cb.emit(&[0x41, 0x8B, 0x51, 0x0C, 0x41, 0x01, 0x50, 0x0C, 0x41, 0xC7, 0x41, 0x0C, 0x00, 0x00, 0x00, 0x00]);
    // nodes[edi].phys_next = ax; nodes[eax].phys_prev = di
    cb.emit(&[0x66, 0x41, 0x89, 0x00]);
    cb.emit(&[0x48, 0x8D, 0x04, 0x80, 0x66, 0x41, 0x89, 0x7C, 0x87, 0x02]);
    // Unlink esi from free list & set *(u64*)&nodes[esi] = -1 via hardened UnlinkFreeNode(esi)
    cb.emit(&[0x89, 0xF1]);
    cb.emit_call_rva(a.unlink_free);
    epi_jumps.push(cb.emit_jmp_local());

    // --- prev (edi) is NOT free ---
    let lbl_prev_not_free = cb.pos();
    cb.patch_local(j_prev_not_free1, lbl_prev_not_free)?;
    cb.patch_local(j_prev_not_free2, lbl_prev_not_free)?;
    // Check next_is_free: 2n <= esi < HEAD
    cb.emit(&[0x39, 0xCE]); // cmp esi, ecx
    let j_neither1 = cb.emit_jcc_local(0x82);
    cb.emit(&[0x44, 0x39, 0xF6]); // cmp esi, r14d
    let j_neither2 = cb.emit_jcc_local(0x83);

    // --- Case 2: next (esi) IS free, prev (edi) is NOT free ---
    // r9 = &nodes[esi]
    cb.emit(&[0x4C, 0x8D, 0x0C, 0xB6, 0x4F, 0x8D, 0x0C, 0x8F]);
    // nodes[esi].size += nodes[ebx].size; nodes[esi].offset = nodes[ebx].offset; nodes[ebx].size = 0
    cb.emit(&[0x41, 0x8B, 0x45, 0x0C, 0x41, 0x01, 0x41, 0x0C]);
    cb.emit(&[0x41, 0x8B, 0x45, 0x08, 0x41, 0x89, 0x41, 0x08]);
    cb.emit(&[0x41, 0xC7, 0x45, 0x0C, 0x00, 0x00, 0x00, 0x00]);
    // nodes[esi].phys_prev = di; nodes[edi].phys_next = si; *(u64*)&nodes[ebx] = -1
    cb.emit(&[0x66, 0x41, 0x89, 0x79, 0x02]);
    cb.emit(&[0x4C, 0x8D, 0x04, 0xBF, 0x66, 0x43, 0x89, 0x34, 0x87]);
    cb.emit(&[0x49, 0xC7, 0x45, 0x00, 0xFF, 0xFF, 0xFF, 0xFF]);
    epi_jumps.push(cb.emit_jmp_local());

    // --- Case 3: Neither neighbor is free — allocate new free slot in [2n .. HEAD) ---
    let lbl_neither = cb.pos();
    cb.patch_local(j_neither1, lbl_neither)?;
    cb.patch_local(j_neither2, lbl_neither)?;
    // eax = ecx (2n); scan while eax < r14d (HEAD)
    cb.emit(&[0x89, 0xC8]);
    let lbl_scan = cb.pos();
    cb.emit(&[0x44, 0x39, 0xF0]); // cmp eax, r14d
    let j_exhausted = cb.emit_jcc_local(0x83); // jae exhausted (0x00ad51cf fix!)
    // r8 = eax * 5; cmp dword [r15 + r8*4 + 0xc], 0; je slot_found
    cb.emit(&[0x44, 0x89, 0xC0]); // wait: mov r8d, eax is 41 89 c0!
    // Undo that 3 bytes cleanly by emitting directly:
    cb.code.truncate(cb.code.len() - 3);
    cb.emit(&[0x41, 0x89, 0xC0, 0x4F, 0x8D, 0x04, 0x80, 0x43, 0x83, 0x7C, 0x87, 0x0C, 0x00]);
    let j_slot_found = cb.emit_jcc_local(0x84);
    cb.emit(&[0xFF, 0xC0]); // inc eax
    let j_scan_back = cb.emit_jmp_local();
    cb.patch_local(j_scan_back, lbl_scan)?;

    // Exhausted (0x00ad51cf fix): NO int3, NO overwriting nodes[HEAD]!
    // Cleanly unlink ebx from physical list so invariants stay intact:
    let lbl_exhausted = cb.pos();
    cb.patch_local(j_exhausted, lbl_exhausted)?;
    // nodes[edi].phys_next = si; nodes[esi].phys_prev = di
    cb.emit(&[0x4C, 0x8D, 0x04, 0xBF, 0x66, 0x43, 0x89, 0x34, 0x87]);
    cb.emit(&[0x4C, 0x8D, 0x0C, 0xB6, 0x66, 0x43, 0x89, 0x7C, 0x8F, 0x02]);
    // Reset nodes[ebx]
    let lbl_bad_nbr = cb.pos();
    cb.patch_local(j_bad_nbr1, lbl_bad_nbr)?;
    cb.patch_local(j_bad_nbr2, lbl_bad_nbr)?;
    cb.emit(&[
        0x41, 0xC7, 0x45, 0x0C, 0x00, 0x00, 0x00, 0x00, // nodes[ebx].size = 0
        0x49, 0xC7, 0x45, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, // *(u64*)&nodes[ebx] = -1
    ]);
    epi_jumps.push(cb.emit_jmp_local());

    // --- slot_found --- (eax = free_slot in [2n..HEAD), r8 = eax*5)
    let lbl_slot_found = cb.pos();
    cb.patch_local(j_slot_found, lbl_slot_found)?;
    // rdx = &nodes[eax]
    cb.emit(&[0x4B, 0x8D, 0x14, 0x87]);
    // Move size, offset, phys_next (si), phys_prev (di) from r13 (nodes[ebx]) to rdx (nodes[eax])
    cb.emit(&[0x45, 0x8B, 0x4D, 0x0C, 0x44, 0x89, 0x4A, 0x0C]); // r9d=[r13+0xc]; [rdx+0xc]=r9d
    cb.emit(&[0x45, 0x8B, 0x4D, 0x08, 0x44, 0x89, 0x4A, 0x08]); // r9d=[r13+8]; [rdx+8]=r9d
    cb.emit(&[0x41, 0xC7, 0x45, 0x0C, 0x00, 0x00, 0x00, 0x00]); // nodes[ebx].size = 0
    cb.emit(&[0x66, 0x89, 0x32, 0x66, 0x89, 0x7A, 0x02]);       // [rdx]=si; [rdx+2]=di
    cb.emit(&[0x49, 0xC7, 0x45, 0x00, 0xFF, 0xFF, 0xFF, 0xFF]); // *(u64*)&nodes[ebx] = -1
    // Update physical neighbors: nodes[edi].phys_next = ax; nodes[esi].phys_prev = ax
    cb.emit(&[0x4C, 0x8D, 0x04, 0xBF, 0x66, 0x43, 0x89, 0x04, 0x87]);
    cb.emit(&[0x4C, 0x8D, 0x0C, 0xB6, 0x66, 0x43, 0x89, 0x44, 0x8F, 0x02]);

    // Hardened phys_prev walk (replaces 0x00ad5228..0x00ad52a2):
    // r8d = edi (phys_prev), r9d = r12d (step budget = total)
    cb.emit(&[0x41, 0x89, 0xF8, 0x45, 0x89, 0xE1]);
    let mut fallback_jumps = Vec::new();
    let lbl_walk = cb.pos();
    // cmp r8d, ecx (2n); jae walk_done
    cb.emit(&[0x41, 0x39, 0xC8]);
    let j_walk_done = cb.emit_jcc_local(0x83);
    // test r9d, r9d; je fallback_head; dec r9d
    cb.emit(&[0x45, 0x85, 0xC9]);
    fallback_jumps.push(cb.emit_jcc_local(0x84));
    cb.emit(&[0x41, 0xFF, 0xC9]);
    // r8d = (u16)nodes[r8d].phys_prev
    cb.emit(&[0x4F, 0x8D, 0x14, 0x80, 0x47, 0x0F, 0xB7, 0x44, 0x97, 0x02]);
    let j_walk_back = cb.emit_jmp_local();
    cb.patch_local(j_walk_back, lbl_walk)?;

    let lbl_walk_done = cb.pos();
    cb.patch_local(j_walk_done, lbl_walk_done)?;
    // Validate 2n <= r8d <= HEAD (rejects TAIL and 0xFFFF!)
    cb.emit(&[0x45, 0x39, 0xF0]); // cmp r8d, r14d (HEAD)
    fallback_jumps.push(cb.emit_jcc_local(0x87)); // ja fallback_head
    // r10 = r8 * 5; r9d = (u16)nodes[r8d].free_next
    cb.emit(&[0x4F, 0x8D, 0x14, 0x80, 0x47, 0x0F, 0xB7, 0x4C, 0x97, 0x04]);
    // Validate 2n <= r9d < total (rejects 0, <2n, and 0xFFFF!)
    cb.emit(&[0x41, 0x39, 0xC9]); // cmp r9d, ecx
    fallback_jumps.push(cb.emit_jcc_local(0x82)); // jb fallback_head
    cb.emit(&[0x45, 0x39, 0xE1]); // cmp r9d, r12d
    fallback_jumps.push(cb.emit_jcc_local(0x83)); // jae fallback_head
    let j_insert_free = cb.emit_jmp_local();

    // fallback_head: use r8d = HEAD, r9d = nodes[HEAD].free_next (still validated!)
    let lbl_fallback = cb.pos();
    cb.patch_all_local(&fallback_jumps, lbl_fallback)?;
    cb.emit(&[0x45, 0x89, 0xF0]); // mov r8d, r14d (HEAD)
    cb.emit(&[0x4F, 0x8D, 0x14, 0x80, 0x47, 0x0F, 0xB7, 0x4C, 0x97, 0x04]);
    cb.emit(&[0x41, 0x39, 0xC9]); // cmp r9d, ecx
    epi_jumps.push(cb.emit_jcc_local(0x82));
    cb.emit(&[0x45, 0x39, 0xE1]); // cmp r9d, r12d
    epi_jumps.push(cb.emit_jcc_local(0x83));

    // insert_free: splice eax between r8d (r10 = r8*5) and r9d
    let lbl_insert = cb.pos();
    cb.patch_local(j_insert_free, lbl_insert)?;
    // nodes[eax].free_prev = r8w; nodes[eax].free_next = r9w
    cb.emit(&[0x66, 0x44, 0x89, 0x42, 0x06, 0x66, 0x44, 0x89, 0x4A, 0x04]);
    // nodes[r8d].free_next = ax
    cb.emit(&[0x66, 0x43, 0x89, 0x44, 0x97, 0x04]);
    // r11 = r9 * 5; nodes[r9d].free_prev = ax
    cb.emit(&[0x4F, 0x8D, 0x1C, 0x89, 0x66, 0x43, 0x89, 0x44, 0x9F, 0x06]);

    // epilogue:
    let lbl_epi = cb.pos();
    cb.patch_all_local(&epi_jumps, lbl_epi)?;
    cb.emit(&[
        0x48, 0x83, 0xC4, 0x28, 0x5B, 0x5D, 0x5F, 0x5E, 0x41, 0x5C, 0x41, 0x5D, 0x41, 0x5E, 0x41,
        0x5F, 0xC3,
    ]);
    cb.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[repr(C)]
    #[derive(Clone, Copy, Debug)]
    struct Node {
        phys_next: i16,
        phys_prev: i16,
        free_next: i16,
        free_prev: i16,
        offset: u32,
        size: u32,
        flags: u32,
    }

    const _: () = assert!(std::mem::size_of::<Node>() == 20);

    #[repr(C)]
    struct MockGlobals {
        nodes_count: u32,
        _pad0: u32,
        nodes_ptr: *mut Node,
        first_free: u16,
        head_sentinel: u16,
        tail_sentinel: u16,
        _pad1: u16,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn VirtualAlloc(
            addr: *mut core::ffi::c_void,
            size: usize,
            alloc_type: u32,
            protect: u32,
        ) -> *mut core::ffi::c_void;
        fn VirtualFree(addr: *mut core::ffi::c_void, size: usize, free_type: u32) -> i32;
    }

    struct LivePool {
        exec_mem: *mut u8,
        nodes: Vec<Node>,
        n: usize,
        pool_size: u32,
        fn_alloc_front: extern "win64" fn(u16, u32) -> u8,
        fn_alloc_back: extern "win64" fn(u16, u32) -> u8,
        fn_unlink_free: extern "win64" fn(u16),
        fn_free_block: extern "win64" fn(u16),
    }

    unsafe impl Send for LivePool {}

    impl Drop for LivePool {
        fn drop(&mut self) {
            unsafe {
                VirtualFree(self.exec_mem.cast(), 0, 0x8000); // MEM_RELEASE
            }
        }
    }

    impl LivePool {
        fn new(n: usize, pool_size: u32) -> Self {
            let total = 4 * n + 3;
            let first_free = (2 * n) as u16;
            let head = (4 * n + 1) as u16;
            let tail = (4 * n + 2) as u16;
            let mut nodes = vec![
                Node {
                    phys_next: -1,
                    phys_prev: -1,
                    free_next: -1,
                    free_prev: -1,
                    offset: 0,
                    size: 0,
                    flags: 0,
                };
                total
            ];
            nodes[head as usize].phys_next = first_free as i16;
            nodes[head as usize].free_next = first_free as i16;
            nodes[tail as usize].phys_prev = first_free as i16;
            nodes[tail as usize].free_prev = first_free as i16;
            nodes[first_free as usize] = Node {
                phys_next: tail as i16,
                phys_prev: head as i16,
                free_next: tail as i16,
                free_prev: head as i16,
                offset: 0,
                size: pool_size,
                flags: 0,
            };

            let exec_mem =
                unsafe { VirtualAlloc(core::ptr::null_mut(), 0x4000, 0x3000, 0x40) }.cast::<u8>();
            assert!(!exec_mem.is_null());

            // Layout inside exec_mem (base RVA = 0x10000 so disp32 fits trivially):
            // +0x0000: MockGlobals
            // +0x0100: UnlinkFreeNode
            // +0x0300: FreeBlock
            // +0x0900: AllocFromFreeFront
            // +0x0F00: AllocFromFreeBack
            let base_rva = 0x0001_0000u32;
            let g_ptr = exec_mem.cast::<MockGlobals>();
            unsafe {
                g_ptr.write(MockGlobals {
                    nodes_count: total as u32,
                    _pad0: 0,
                    nodes_ptr: nodes.as_mut_ptr(),
                    first_free,
                    head_sentinel: head,
                    tail_sentinel: tail,
                    _pad1: 0,
                });
            }

            let addrs = PoolAddrs {
                rage_lock: 0,
                rage_unlock: 0,
                lock_pool: 0,
                entries_count: 0,
                entries_ptr: 0,
                nodes_count: base_rva + core::mem::offset_of!(MockGlobals, nodes_count) as u32,
                nodes_ptr: base_rva + core::mem::offset_of!(MockGlobals, nodes_ptr) as u32,
                first_free: base_rva + core::mem::offset_of!(MockGlobals, first_free) as u32,
                head_sentinel: base_rva + core::mem::offset_of!(MockGlobals, head_sentinel) as u32,
                tail_sentinel: base_rva + core::mem::offset_of!(MockGlobals, tail_sentinel) as u32,
                get_c1: 0,
                get_size_a: 0,
                free_entry_a: 0,
                alloc_entry_a: 0,
                free_entry_b: 0,
                get_size_b: 0,
                alloc_entry_b: 0,
                submit_frame: 0,
                free_block: base_rva + 0x0300,
                unlink_free: base_rva + 0x0100,
                free_entry_cleanup_vec: 0,
                free_entry_unlock_outer: 0,
            };

            let c_unlink = emit_unlink_free_node(base_rva + 0x0100, &addrs).unwrap();
            let c_free = emit_free_block(base_rva + 0x0300, &addrs).unwrap();
            let c_front = emit_alloc_from_free(base_rva + 0x0900, &addrs, false).unwrap();
            let c_back = emit_alloc_from_free(base_rva + 0x0F00, &addrs, true).unwrap();
            assert!(c_unlink.len() <= 0x200);
            assert!(c_free.len() <= 0x600);
            assert!(c_front.len() <= 0x600);
            assert!(c_back.len() <= 0x600);

            unsafe {
                core::ptr::copy_nonoverlapping(c_unlink.as_ptr(), exec_mem.add(0x0100), c_unlink.len());
                core::ptr::copy_nonoverlapping(c_free.as_ptr(), exec_mem.add(0x0300), c_free.len());
                core::ptr::copy_nonoverlapping(c_front.as_ptr(), exec_mem.add(0x0900), c_front.len());
                core::ptr::copy_nonoverlapping(c_back.as_ptr(), exec_mem.add(0x0F00), c_back.len());
                Self {
                    exec_mem,
                    nodes,
                    n,
                    pool_size,
                    fn_unlink_free: core::mem::transmute(exec_mem.add(0x0100)),
                    fn_free_block: core::mem::transmute(exec_mem.add(0x0300)),
                    fn_alloc_front: core::mem::transmute(exec_mem.add(0x0900)),
                    fn_alloc_back: core::mem::transmute(exec_mem.add(0x0F00)),
                }
            }
        }

        fn verify_invariants(&self) {
            let first_free = 2 * self.n;
            let head = 4 * self.n + 1;
            let tail = 4 * self.n + 2;
            let total = 4 * self.n + 3;

            // 1. Walk physical list forward from HEAD to TAIL: contiguous, sums to pool_size, no adjacent frees
            let mut cur = self.nodes[head].phys_next as usize;
            let mut prev = head;
            let mut cursor_off = 0u32;
            let mut prev_was_free = false;
            let mut phys_free_order = Vec::new();
            let mut steps = 0usize;
            while cur != tail {
                assert!(cur < head, "invalid phys node {cur}");
                let nd = self.nodes[cur];
                assert_eq!(nd.phys_prev as usize, prev, "broken phys_prev at {cur}");
                assert_eq!(nd.offset, cursor_off, "non-contiguous offset at {cur}");
                assert!(nd.size > 0, "zero-sized linked node {cur}");
                cursor_off += nd.size;
                let is_free = cur >= first_free;
                if is_free {
                    assert!(!prev_was_free, "uncoalesced adjacent free nodes ending at {cur}");
                    phys_free_order.push(cur);
                } else {
                    assert_eq!(nd.free_next, -1, "allocated node {cur} has free_next != -1");
                    assert_eq!(nd.free_prev, -1, "allocated node {cur} has free_prev != -1");
                }
                prev_was_free = is_free;
                prev = cur;
                cur = nd.phys_next as usize;
                steps += 1;
                assert!(steps <= total, "physical list cycle");
            }
            assert_eq!(self.nodes[tail].phys_prev as usize, prev);
            assert_eq!(cursor_off, self.pool_size, "total size mismatch");

            // 2. Walk free list forward from HEAD to TAIL: exact match to phys_free_order!
            let mut fcur = self.nodes[head].free_next as usize;
            let mut fprev = head;
            let mut free_order = Vec::new();
            while fcur != tail {
                assert!(
                    fcur >= first_free && fcur < head,
                    "free list contains non-free node {fcur}"
                );
                let nd = self.nodes[fcur];
                assert_eq!(nd.free_prev as usize, fprev, "broken free_prev at {fcur}");
                free_order.push(fcur);
                fprev = fcur;
                fcur = nd.free_next as usize;
                assert!(free_order.len() <= total, "free list cycle");
            }
            assert_eq!(self.nodes[tail].free_prev as usize, fprev);
            assert_eq!(free_order, phys_free_order, "free list diverged from physical order");
        }
    }

    #[test]
    fn prod_stubs_compile_cleanly() {
        for kind in [
            Veh2LyrPoolStub::Vehicle2LyrUpdate,
            Veh2LyrPoolStub::FreeEntryOrder,
            Veh2LyrPoolStub::AllocFromFreeFront,
            Veh2LyrPoolStub::AllocFromFreeBack,
            Veh2LyrPoolStub::UnlinkFreeNode,
            Veh2LyrPoolStub::FreeBlock,
        ] {
            let code = emit_veh_2lyr_pool_stub(0x0b08_0000, kind).unwrap();
            assert!(!code.is_empty(), "{kind:?} emitted empty stub");
        }
    }

    #[test]
    fn live_cpu_10000_randomized_ops_preserve_all_invariants() {
        let pool = LivePool::new(64, 0x1adc0);
        pool.verify_invariants();
        let mut rng = 0x1234_5678_9abc_def0u64;
        let mut next_u32 = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            (rng & 0xffff_ffff) as u32
        };

        for _ in 0..10_000 {
            let op = next_u32() % 10;
            let slot = (next_u32() as usize) % (2 * pool.n);
            if op < 4 {
                // Front alloc (node_a style) — deliberately allow hitting already-allocated slots to test self-heal!
                let sz = 1 + (next_u32() % 256);
                let _ = (pool.fn_alloc_front)(slot as u16, sz);
            } else if op < 7 {
                // Back alloc (node_b style)
                let sz = 1 + (next_u32() % 256);
                let _ = (pool.fn_alloc_back)(slot as u16, sz);
            } else {
                // Free (including double-frees)
                (pool.fn_free_block)(slot as u16);
            }
            pool.verify_invariants();
        }

        // Free every allocated slot and assert pool returns to 1 single free block of size 0x1adc0!
        for slot in 0..(2 * pool.n) {
            (pool.fn_free_block)(slot as u16);
        }
        pool.verify_invariants();
        let head = 4 * pool.n + 1;
        let only = pool.nodes[head].free_next as usize;
        assert_eq!(pool.nodes[only].size, pool.pool_size);
        assert_eq!(pool.nodes[only].offset, 0);
    }

    #[test]
    fn live_cpu_exact_crash_repro_nodes0_and_neg1_never_crash() {
        // Reproduce the EXACT corrupted state from Native-Test-a248757.zip (0x0262691d):
        // nodes[0] is an allocated node (size=0x2f, offset=0xad, free_next=-1, free_prev=0x0b47-like),
        // and a free node points free_next -> 0!
        let mut pool = LivePool::new(32, 0x1adc0);
        assert_eq!((pool.fn_alloc_front)(0, 0x2f), 1);
        let head = 4 * pool.n + 1;
        let f0 = pool.nodes[head].free_next as usize;
        // Force f0 smaller than 0x2f so walk advances to f0.free_next == 0!
        pool.nodes[f0].size = 0x10;
        pool.nodes[f0].free_next = 0;
        pool.nodes[0].free_prev = f0 as i16;
        pool.nodes[0].free_next = -1;

        // Must reject nodes[0] cleanly (return 0) instead of unlinking nodes[0] and writing +5 GiB!
        assert_eq!((pool.fn_alloc_front)(1, 0x2f), 0);
        // Calling UnlinkFreeNode(0) directly must also be a safe no-op (not touch nodes[0] or +5 GiB)!
        (pool.fn_unlink_free)(0);
        assert_eq!(pool.nodes[0].size, 0x2f);
    }

    #[test]
    fn live_cpu_free_block_exhaustion_and_corrupt_phys_prev_guard() {
        // 1. Corrupt phys_prev = -1 (0xFFFF) on an allocated neighbor during FreeBlock must NOT read OOB or splice nodes[0]
        let mut pool = LivePool::new(16, 0x1000);
        assert_eq!((pool.fn_alloc_front)(0, 0x40), 1);
        assert_eq!((pool.fn_alloc_front)(1, 0x40), 1);
        assert_eq!((pool.fn_alloc_front)(2, 0x40), 1);
        // Corrupt node 0's phys_prev to -1 (simulating orphaned neighbor); freeing node 1 walks 1 -> 0 -> 0xFFFF
        pool.nodes[0].phys_prev = -1;
        (pool.fn_free_block)(1);
        // Verify nodes[0] was NOT spliced into free list!
        assert_eq!(pool.nodes[0].free_prev, -1);
        assert_eq!(pool.nodes[0].free_next, -1);

        // 2. Exhaust all free slots [2n..HEAD) and free an isolated allocated node:
        // must NOT int3 and must NOT overwrite nodes[HEAD]!
        let mut pool2 = LivePool::new(8, 0x1000);
        assert_eq!((pool2.fn_alloc_front)(0, 0x40), 1);
        assert_eq!((pool2.fn_alloc_front)(1, 0x40), 1);
        assert_eq!((pool2.fn_alloc_front)(2, 0x40), 1);
        let first_free = 2 * pool2.n;
        let head = 4 * pool2.n + 1;
        let orig_head = pool2.nodes[head];
        for idx in first_free..head {
            if pool2.nodes[idx].size == 0 {
                pool2.nodes[idx].size = 1; // artificially mark every free slot busy
            }
        }
        (pool2.fn_free_block)(1); // isolated between allocated 0 and 2 -> hits exhaustion guard
        assert_eq!(pool2.nodes[head].phys_next, orig_head.phys_next);
        assert_eq!(pool2.nodes[head].free_next, orig_head.free_next);
        assert_eq!(pool2.nodes[head].size, 0);
        assert_eq!(pool2.nodes[1].size, 0);
        assert_eq!(pool2.nodes[1].phys_next, -1);
        assert_eq!(pool2.nodes[0].phys_next, 2);
        assert_eq!(pool2.nodes[2].phys_prev, 0);
    }

    #[test]
    fn live_cpu_vehicle_2lyr_update_and_free_entry_order_exec() {
        use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};

        // Mock trace & state inspected by real x86-64 Stub 1 (Vehicle2LyrUpdate) & Stub 2 (FreeEntryOrder)
        #[repr(C)]
        struct MockEntry {
            node_a: u16,
            node_b: u16,
            offset_a: u32,
            offset_b: u32,
            size_a: u16,
            size_b: u16,
            bitmap_off: u32,
            c2: u16,
            c1: u16,
            refcount: u8,
            _pad: [u8; 23],
        }
        const _: () = assert!(core::mem::size_of::<MockEntry>() == 0x30);

        #[repr(C)]
        struct MockUpdateGlobals {
            entries_count: u32,
            _pad: u32,
            entries_ptr: *mut MockEntry,
            lock_token: u64,
        }

        static LOCK_DEPTH: AtomicI32 = AtomicI32::new(0);
        static CALL_MASK: AtomicU32 = AtomicU32::new(0);
        static UNLOCK_SEEN_RC0: AtomicU32 = AtomicU32::new(0);
        static CHECK_ENTRY_PTR: std::sync::atomic::AtomicUsize =
            std::sync::atomic::AtomicUsize::new(0);

        extern "win64" fn mock_lock(_tok: *mut u64) {
            LOCK_DEPTH.fetch_add(1, Ordering::SeqCst);
        }
        extern "win64" fn mock_unlock(_tok: *mut u64) {
            let p = CHECK_ENTRY_PTR.load(Ordering::SeqCst) as *const MockEntry;
            if !p.is_null() {
                unsafe {
                    if (*p).refcount == 0
                        && (*p).size_a == 0
                        && (*p).size_b == 0
                        && (*p).bitmap_off == 0
                        && (*p).c1 == 0
                        && (*p).c2 == 0
                    {
                        UNLOCK_SEEN_RC0.fetch_add(1, Ordering::SeqCst);
                    }
                }
            }
            LOCK_DEPTH.fetch_sub(1, Ordering::SeqCst);
        }
        extern "win64" fn mock_get_size_a(_idx: u32) -> u32 {
            assert_eq!(LOCK_DEPTH.load(Ordering::SeqCst), 1, "GetSizeA must hold lock!");
            CALL_MASK.fetch_or(1 << 0, Ordering::SeqCst);
            16 // smaller than req=47 -> triggers free+alloc
        }
        extern "win64" fn mock_free_a(_idx: u32) {
            assert_eq!(LOCK_DEPTH.load(Ordering::SeqCst), 1, "FreeEntryA must hold lock!");
            CALL_MASK.fetch_or(1 << 1, Ordering::SeqCst);
        }
        extern "win64" fn mock_alloc_a(_idx: u32, sz: u32) {
            assert_eq!(LOCK_DEPTH.load(Ordering::SeqCst), 1, "AllocEntryA must hold lock!");
            assert_eq!(sz, 0x2f);
            CALL_MASK.fetch_or(1 << 2, Ordering::SeqCst);
        }
        extern "win64" fn mock_get_c1(_idx: u32) -> u32 {
            assert_eq!(LOCK_DEPTH.load(Ordering::SeqCst), 1, "GetC1 must hold lock!");
            CALL_MASK.fetch_or(1 << 3, Ordering::SeqCst);
            0 // smaller than c1+c2 -> triggers free_b+alloc_b
        }
        extern "win64" fn mock_get_size_b(_idx: u32) -> u32 {
            assert_eq!(LOCK_DEPTH.load(Ordering::SeqCst), 1, "GetSizeB must hold lock!");
            0
        }
        extern "win64" fn mock_free_b(_idx: u32) {
            assert_eq!(LOCK_DEPTH.load(Ordering::SeqCst), 1, "FreeEntryB must hold lock!");
            CALL_MASK.fetch_or(1 << 4, Ordering::SeqCst);
        }
        extern "win64" fn mock_alloc_b(_idx: u32, c1: i32, c2: i32, c3: i32) {
            assert_eq!(LOCK_DEPTH.load(Ordering::SeqCst), 1, "AllocEntryB must hold lock!");
            assert_eq!((c1, c2, c3), (1, 2, 3));
            CALL_MASK.fetch_or(1 << 5, Ordering::SeqCst);
        }
        extern "win64" fn mock_submit(_idx: u32, has_c1: u8, has_c2: u8) -> usize {
            assert_eq!(LOCK_DEPTH.load(Ordering::SeqCst), 1, "SubmitFrame must hold lock!");
            assert_eq!((has_c1, has_c2), (1, 1));
            CALL_MASK.fetch_or(1 << 6, Ordering::SeqCst);
            0xDEAD_BEEF
        }

        let exec_mem =
            unsafe { VirtualAlloc(core::ptr::null_mut(), 0x4000, 0x3000, 0x40) }.cast::<u8>();
        assert!(!exec_mem.is_null());

        // Helper to emit a 12-byte `mov rax, imm64; jmp rax` thunk at offset `off` inside exec_mem
        let write_thunk = |off: usize, target: usize| unsafe {
            let p = exec_mem.add(off);
            p.write(0x48);
            p.add(1).write(0xB8);
            core::ptr::copy_nonoverlapping(&target.to_le_bytes()[0], p.add(2), 8);
            p.add(10).write(0xFF);
            p.add(11).write(0xE0);
        };

        let mut entries = [
            MockEntry {
                node_a: 0,
                node_b: 2,
                offset_a: 0xad,
                offset_b: 0x200,
                size_a: 0x2f,
                size_b: 3,
                bitmap_off: 7,
                c2: 2,
                c1: 1,
                refcount: 1,
                _pad: [0; 23],
            },
            MockEntry {
                node_a: 1,
                node_b: 3,
                offset_a: 0,
                offset_b: 0,
                size_a: 0,
                size_b: 0,
                bitmap_off: 0,
                c2: 0,
                c1: 0,
                refcount: 0, // freed entry!
                _pad: [0; 23],
            },
        ];

        let base_rva = 0x0002_0000u32;
        unsafe {
            exec_mem.cast::<MockUpdateGlobals>().write(MockUpdateGlobals {
                entries_count: 2,
                _pad: 0,
                entries_ptr: entries.as_mut_ptr(),
                lock_token: 0,
            });
        }

        write_thunk(0x0100, mock_lock as *const () as usize);
        write_thunk(0x0120, mock_unlock as *const () as usize);
        write_thunk(0x0140, mock_get_c1 as *const () as usize);
        write_thunk(0x0160, mock_get_size_a as *const () as usize);
        write_thunk(0x0180, mock_free_a as *const () as usize);
        write_thunk(0x01A0, mock_alloc_a as *const () as usize);
        write_thunk(0x01C0, mock_free_b as *const () as usize);
        write_thunk(0x01E0, mock_get_size_b as *const () as usize);
        write_thunk(0x0200, mock_alloc_b as *const () as usize);
        write_thunk(0x0220, mock_submit as *const () as usize);
        // FreeEntryOrder branch targets:
        // +0x0240 (cleanup_vec -> return 1 in eax): mov eax, 1; add rsp, 0x28; pop rbx; pop rdi; pop rsi; ret
        // +0x0260 (unlock_outer -> return 2 in eax): mov eax, 2; add rsp, 0x28; pop rbx; pop rdi; pop rsi; ret
        unsafe {
            let c1: [u8; 13] = [0xB8, 0x01, 0x00, 0x00, 0x00, 0x48, 0x83, 0xC4, 0x28, 0x5B, 0x5F, 0x5E, 0xC3];
            let c2: [u8; 13] = [0xB8, 0x02, 0x00, 0x00, 0x00, 0x48, 0x83, 0xC4, 0x28, 0x5B, 0x5F, 0x5E, 0xC3];
            core::ptr::copy_nonoverlapping(c1.as_ptr(), exec_mem.add(0x0240), c1.len());
            core::ptr::copy_nonoverlapping(c2.as_ptr(), exec_mem.add(0x0260), c2.len());
        }

        let addrs = PoolAddrs {
            rage_lock: base_rva + 0x0100,
            rage_unlock: base_rva + 0x0120,
            lock_pool: base_rva + core::mem::offset_of!(MockUpdateGlobals, lock_token) as u32,
            entries_count: base_rva + core::mem::offset_of!(MockUpdateGlobals, entries_count) as u32,
            entries_ptr: base_rva + core::mem::offset_of!(MockUpdateGlobals, entries_ptr) as u32,
            nodes_count: 0,
            nodes_ptr: 0,
            first_free: 0,
            head_sentinel: 0,
            tail_sentinel: 0,
            get_c1: base_rva + 0x0140,
            get_size_a: base_rva + 0x0160,
            free_entry_a: base_rva + 0x0180,
            alloc_entry_a: base_rva + 0x01A0,
            free_entry_b: base_rva + 0x01C0,
            get_size_b: base_rva + 0x01E0,
            alloc_entry_b: base_rva + 0x0200,
            submit_frame: base_rva + 0x0220,
            free_block: 0,
            unlink_free: 0,
            free_entry_cleanup_vec: base_rva + 0x0240,
            free_entry_unlock_outer: base_rva + 0x0260,
        };

        let c_upd = emit_vehicle_2lyr_update(base_rva + 0x0400, &addrs).unwrap();
        let c_feo = emit_free_entry_order(base_rva + 0x0800, &addrs).unwrap();
        // Harness wrapper for FreeEntryOrder at +0x0900:
        // fn(rcx=entry_ptr, rdx=lock_ptr, r8=rbx_offset) -> u32
        // push rsi; push rdi; push rbx; sub rsp, 0x28; mov rdi, rcx; mov rsi, rdx; mov rbx, r8; jmp +0x0800
        let mut feo_wrap = CodeBuf::new(base_rva + 0x0900);
        feo_wrap.emit(&[0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x28, 0x48, 0x89, 0xCF, 0x48, 0x89, 0xD6, 0x4C, 0x89, 0xC3]);
        feo_wrap.emit_jmp_rva(base_rva + 0x0800);
        let c_feo_wrap = feo_wrap.finish().unwrap();

        unsafe {
            core::ptr::copy_nonoverlapping(c_upd.as_ptr(), exec_mem.add(0x0400), c_upd.len());
            core::ptr::copy_nonoverlapping(c_feo.as_ptr(), exec_mem.add(0x0800), c_feo.len());
            core::ptr::copy_nonoverlapping(c_feo_wrap.as_ptr(), exec_mem.add(0x0900), c_feo_wrap.len());
        }

        let fn_upd: extern "win64" fn(*mut u8, u32, *mut u8) -> usize =
            unsafe { core::mem::transmute(exec_mem.add(0x0400)) };
        let fn_feo: extern "win64" fn(*mut MockEntry, *mut u64, usize) -> u32 =
            unsafe { core::mem::transmute(exec_mem.add(0x0900)) };

        // 1. Live entry[0] full path: lock held across all 7 inner callbacks & released cleanly
        let mut shader_buf = [0u8; 0x180];
        shader_buf[0x54..0x58].copy_from_slice(&0u32.to_le_bytes()); // entry_idx = 0
        shader_buf[0x15b] = 1;
        shader_buf[0x15c] = 2;
        shader_buf[0x15d] = 3;
        LOCK_DEPTH.store(0, Ordering::SeqCst);
        CALL_MASK.store(0, Ordering::SeqCst);
        CHECK_ENTRY_PTR.store(0, Ordering::SeqCst);
        let ret = fn_upd(shader_buf.as_mut_ptr(), 0x2f, unsafe { shader_buf.as_mut_ptr().add(0x50) });
        assert_eq!(ret, 0xDEAD_BEEF);
        assert_eq!(LOCK_DEPTH.load(Ordering::SeqCst), 0, "lock leaked on live path");
        assert_eq!(CALL_MASK.load(Ordering::SeqCst), 0b111_1111, "not all callbacks ran under lock");

        // 2. Freed entry[1] (refcount == 0): must reject immediately & unlock cleanly with 0 inner calls!
        shader_buf[0x54..0x58].copy_from_slice(&1u32.to_le_bytes());
        CALL_MASK.store(0, Ordering::SeqCst);
        let ret_freed = fn_upd(shader_buf.as_mut_ptr(), 0x2f, unsafe { shader_buf.as_mut_ptr().add(0x50) });
        assert_eq!(ret_freed, 0);
        assert_eq!(LOCK_DEPTH.load(Ordering::SeqCst), 0, "lock leaked on refcount==0");
        assert_eq!(CALL_MASK.load(Ordering::SeqCst), 0);

        // 3. Invalid entry_idx == -1: must reject immediately & unlock cleanly!
        shader_buf[0x54..0x58].copy_from_slice(&u32::MAX.to_le_bytes());
        let ret_neg1 = fn_upd(shader_buf.as_mut_ptr(), 0x2f, unsafe { shader_buf.as_mut_ptr().add(0x50) });
        assert_eq!(ret_neg1, 0);
        assert_eq!(LOCK_DEPTH.load(Ordering::SeqCst), 0, "lock leaked on -1");

        // 4. FreeEntryOrder on entry[0] (refcount=1): MUST zero +0x04..+0x17 and decrement refcount->0 BEFORE calling unlock!
        LOCK_DEPTH.store(1, Ordering::SeqCst);
        UNLOCK_SEEN_RC0.store(0, Ordering::SeqCst);
        CHECK_ENTRY_PTR.store(entries.as_mut_ptr() as usize, Ordering::SeqCst);
        let feo_res = fn_feo(entries.as_mut_ptr(), unsafe { &mut (*exec_mem.cast::<MockUpdateGlobals>()).lock_token }, 0);
        assert_eq!(feo_res, 1, "expected jump to cleanup_vec (0x00ad5082)");
        assert_eq!(LOCK_DEPTH.load(Ordering::SeqCst), 0);
        assert_eq!(UNLOCK_SEEN_RC0.load(Ordering::SeqCst), 1, "refcount/fields were NOT cleared before unlock!");
        assert_eq!(entries[0].refcount, 0);
        assert_eq!(entries[0].size_a, 0);
        assert_eq!(entries[0].size_b, 0);
        assert_eq!(entries[0].bitmap_off, 0);
        assert_eq!(entries[0].node_a, 0); // node_a/node_b untouched!
        assert_eq!(entries[0].node_b, 2);

        unsafe { VirtualFree(exec_mem.cast(), 0, 0x8000); }
    }

    #[test]
    fn live_cpu_8_thread_concurrent_stress_40000_ops() {
        use std::sync::{Arc, Mutex};
        let pool = Arc::new(Mutex::new(LivePool::new(128, 0x1adc0)));
        let mut handles = Vec::new();
        for tid in 0u64..8 {
            let p = Arc::clone(&pool);
            handles.push(std::thread::spawn(move || {
                let mut rng = 0x9e37_79b9_7f4a_7c15u64 ^ (tid.wrapping_mul(0xbf58_476d_1ce4_e5b9));
                let mut next_u32 = || {
                    rng ^= rng << 13;
                    rng ^= rng >> 7;
                    rng ^= rng << 17;
                    (rng & 0xffff_ffff) as u32
                };
                for _ in 0..5_000 {
                    let g = p.lock().unwrap();
                    let slot = (next_u32() as usize) % (2 * g.n);
                    let op = next_u32() % 10;
                    if op < 4 {
                        let _ = (g.fn_alloc_front)(slot as u16, 1 + (next_u32() % 200));
                    } else if op < 7 {
                        let _ = (g.fn_alloc_back)(slot as u16, 1 + (next_u32() % 200));
                    } else {
                        (g.fn_free_block)(slot as u16);
                    }
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let g = pool.lock().unwrap();
        g.verify_invariants();
        for slot in 0..(2 * g.n) {
            (g.fn_free_block)(slot as u16);
        }
        g.verify_invariants();
        let head = 4 * g.n + 1;
        let only = g.nodes[head].free_next as usize;
        assert_eq!(g.nodes[only].size, g.pool_size);
    }
}
