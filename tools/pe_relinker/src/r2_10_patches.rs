//! R2-10 / OI-014 Build-Time EXE Patches: Native PC Shaders, `G6PR` RootSigs & Direct COM PSOs.
//!
//! Eliminates `NativePso` wrapper, `LIVE_PSOS`, runtime root-signature synthesis, runtime DXBC
//! digest lookup, runtime `shaders.w*.dxil.pak` loading, and runtime `RectList (19)` GS injection.

use crate::{FnPatchSpec, PatchAction, TargetDll};
use anyhow::{Result, bail};

const INT_FMT_LO: u64 = 0x4a14_0c51_4206_5198;

struct Asm {
    base_rva: u32,
    buf: Vec<u8>,
    labels: Vec<Option<usize>>,
    rel32_fixups: Vec<(usize, usize)>,
}

impl Asm {
    fn new(base_rva: u32) -> Self {
        Self {
            base_rva,
            buf: Vec::with_capacity(512),
            labels: Vec::new(),
            rel32_fixups: Vec::new(),
        }
    }
    fn cur_rva(&self) -> u32 {
        self.base_rva + self.buf.len() as u32
    }
    fn new_label(&mut self) -> usize {
        let id = self.labels.len();
        self.labels.push(None);
        id
    }
    fn bind(&mut self, label: usize) {
        assert!(self.labels[label].is_none());
        self.labels[label] = Some(self.buf.len());
    }
    fn emit(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }
    fn emit_rip_rva(&mut self, prefix: &[u8], target_rva: u32, extra_imm: u32) -> Result<()> {
        self.buf.extend_from_slice(prefix);
        let next_rva = self.cur_rva() + 4 + extra_imm;
        let disp = i32::try_from(i64::from(target_rva) - i64::from(next_rva))?;
        self.buf.extend_from_slice(&disp.to_le_bytes());
        Ok(())
    }
    fn jmp(&mut self, label: usize) {
        self.buf.push(0xE9);
        let off = self.buf.len();
        self.buf.extend_from_slice(&0i32.to_le_bytes());
        self.rel32_fixups.push((off, label));
    }
    fn jcc(&mut self, cc2: u8, label: usize) {
        self.buf.extend_from_slice(&[0x0F, cc2]);
        let off = self.buf.len();
        self.buf.extend_from_slice(&0i32.to_le_bytes());
        self.rel32_fixups.push((off, label));
    }
    fn jmp_rva(&mut self, target_rva: u32) -> Result<()> {
        self.emit_rip_rva(&[0xE9], target_rva, 0)
    }
    fn call_rva(&mut self, target_rva: u32) -> Result<()> {
        self.emit_rip_rva(&[0xE8], target_rva, 0)
    }
    fn finish(mut self) -> Result<Vec<u8>> {
        for (off, lbl) in self.rel32_fixups {
            let Some(target) = self.labels[lbl] else {
                bail!("r2_10 asm unbound label {lbl}");
            };
            let rel = i32::try_from(target as i64 - (off as i64 + 4))?;
            self.buf[off..off + 4].copy_from_slice(&rel.to_le_bytes());
        }
        Ok(self.buf)
    }
}

pub(crate) const R2_10_PATCHES: &[FnPatchSpec] = &[
    // 1. PC Mesh / Amplification shader subobject tags in `0x0086f090`:
    //    Xbox 0x18 -> PC MS 0x19; Xbox 0x17 -> PC AS 0x18.
    FnPatchSpec {
        label: "r2_10_ms_tag_0x86f2e3",
        phase: "R2-10",
        rva: 0x0086_f2e3,
        expected: &[0xc7, 0x46, 0x10, 0x18, 0x00, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0xc7, 0x46, 0x10, 0x19, 0x00, 0x00, 0x00]),
    },
    FnPatchSpec {
        label: "r2_10_as_tag_0x86f86f",
        phase: "R2-10",
        rva: 0x0086_f86f,
        expected: &[0xc7, 0x46, 0x58, 0x17, 0x00, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0xc7, 0x46, 0x58, 0x18, 0x00, 0x00, 0x00]),
    },
    // 2. `DSVFormat == 0` -> normalize DS state index to `[0x09dd6f40]` matching `0x00b5a63b`.
    FnPatchSpec {
        label: "r2_10_ds_norm_0x86f356",
        phase: "R2-10",
        rva: 0x0086_f356,
        expected: &[0x0f, 0xb7, 0x47, 0x1a, 0x48, 0x8b, 0x44, 0xc1, 0x10],
        action: PatchAction::PcR210DsNorm,
    },
    // 3. Padding zero + DepthBounds cap gate + int-RTV blend disable + Mesh compact repack
    //    (returns exact `SizeInBytes` in `eax`: `0x2b0` for VS/GS, `568/592/616` for MS/AS).
    FnPatchSpec {
        label: "r2_10_stream_fixup_0x86f475",
        phase: "R2-10",
        rva: 0x0086_f475,
        expected: &[
            0x89, 0x86, 0xa4, 0x02, 0x00, 0x00, 0x0f, 0xb6, 0x47, 0x27, 0x89, 0x86, 0xac, 0x02,
            0x00, 0x00,
        ],
        action: PatchAction::PcR210StreamFixup,
    },
    // 4. Zero-initialize Blend (`0x158` B) and DepthStencil (`0x50` B) state allocations.
    FnPatchSpec {
        label: "r2_10_zero_blend_0x1819538",
        phase: "R2-10",
        rva: 0x0181_9538,
        expected: &[0xb9, 0x58, 0x01, 0x00, 0x00, 0xe8, 0xee, 0xdb, 0x77, 0x03],
        action: PatchAction::PcR210ZeroAlloc {
            bytes: 0x158,
            resume_rva: 0x0181_9542,
        },
    },
    FnPatchSpec {
        label: "r2_10_zero_ds_0x11bc929",
        phase: "R2-10",
        rva: 0x011b_c929,
        expected: &[0xb9, 0x50, 0x00, 0x00, 0x00, 0xe8, 0xfd, 0xa7, 0xdd, 0x03],
        action: PatchAction::PcR210ZeroAlloc {
            bytes: 0x50,
            resume_rva: 0x011b_c933,
        },
    },
    // 5. Restore native `ID3D12GraphicsCommandList1::OMSetDepthBounds` (`+0x1f0`), skipped if unsupported.
    FnPatchSpec {
        label: "r2_10_depth_bounds_0x33390",
        phase: "R2-10",
        rva: 0x0003_3390,
        expected: &[0xff, 0x90, 0x30, 0x02, 0x00, 0x00],
        action: PatchAction::PcR210DepthBoundsCall,
    },
    // 6. `.rdata` topology table slot 17 (`0x061edaac[17]`): Xbox `RectList (19)` -> PC `TRIANGLE (3)`.
    FnPatchSpec {
        label: "r2_10_topo_rect_0x61edaf0",
        phase: "R2-10",
        rva: 0x061e_daf0,
        expected: &[0x13, 0x00, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0x03, 0x00, 0x00, 0x00]),
    },
    // 7. Repoint embedded `Sh#1` (`0x05904dd1`) and `Sh#2` (`0x05804502`) to cooked PC blobs in `.gta6pc`.
    FnPatchSpec {
        label: "r2_10_emb_sh0_0x5904dd1",
        phase: "R2-10",
        rva: 0x0590_4dd1,
        expected: &[
            0x4c, 0x8d, 0x05, 0x38, 0x93, 0xf8, 0x00, 0x41, 0xb9, 0xc4, 0x38, 0x00, 0x00,
        ],
        action: PatchAction::PcR210EmbeddedSh { which: 0 },
    },
    FnPatchSpec {
        label: "r2_10_emb_sh1_0x5804502",
        phase: "R2-10",
        rva: 0x0580_4502,
        expected: &[
            0x4c, 0x8d, 0x05, 0x27, 0xd5, 0x08, 0x01, 0x41, 0xb9, 0x7c, 0x0f, 0x00, 0x00,
        ],
        action: PatchAction::PcR210EmbeddedSh { which: 1 },
    },
    // 8. Program RootSignature init from cooked `G6PR` (`RTS0` + `root_srv_slots[6]`).
    FnPatchSpec {
        label: "r2_10_gfx_prog_rs_0x2476e20",
        phase: "R2-10",
        rva: 0x0247_6e20,
        expected: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x54, 0x56, 0x57, 0x53, 0xb8, 0x48, 0x20, 0x03, 0x00,
        ],
        action: PatchAction::JumpToExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_init_prog_rs_gfx",
        },
    },
    FnPatchSpec {
        label: "r2_10_comp_prog_rs1_0xf9f7a0",
        phase: "R2-10",
        rva: 0x00f9_f7a0,
        expected: &[
            0x48, 0x8b, 0x95, 0x80, 0x1f, 0x03, 0x00, 0x4c, 0x8d, 0x86, 0x18, 0x01, 0x00, 0x00,
            0x48, 0x83, 0xec, 0x20, 0xb9, 0x01, 0x00, 0x00, 0x00, 0xe8, 0x34, 0x12, 0x00, 0x00,
            0x48, 0x83, 0xc4, 0x20,
        ],
        action: PatchAction::CallExportJmpBack {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_init_prog_rs_comp",
            prefix: &[0x48, 0x89, 0xf1, 0x48, 0x83, 0xec, 0x20], // mov rcx, rsi; sub rsp, 0x20
            suffix: &[0x48, 0x83, 0xc4, 0x20],                   // add rsp, 0x20
            resume_rva: 0x00f9_f7c0,
        },
    },
    FnPatchSpec {
        label: "r2_10_comp_prog_rs2_0xf9faa2",
        phase: "R2-10",
        rva: 0x00f9_faa2,
        expected: &[
            0x48, 0x8b, 0x55, 0x80, 0x4c, 0x8d, 0x86, 0x18, 0x01, 0x00, 0x00, 0x48, 0x83, 0xec,
            0x20, 0xb9, 0x01, 0x00, 0x00, 0x00, 0xe8, 0x35, 0x0f, 0x00, 0x00, 0x48, 0x83, 0xc4,
            0x20, 0x85, 0xc0, 0x40, 0x0f, 0x99, 0xc7, 0x78, 0x3b, 0x48, 0x8d, 0x9d, 0x90, 0x1f,
            0x03, 0x00, 0xc7, 0x03, 0x01, 0x00, 0x00, 0x00, 0x48, 0x83, 0xec, 0x20, 0x48, 0x89,
            0xd9, 0xe8, 0x60, 0x01, 0x4e, 0x01, 0x48, 0x83, 0xc4, 0x20, 0x48, 0x89, 0x86, 0x28,
            0x01, 0x00, 0x00, 0x48, 0x83, 0xec, 0x20, 0x48, 0x89, 0xd9, 0xe8, 0x49, 0x01, 0x4e,
            0x01, 0x48, 0x83, 0xc4, 0x20, 0x48, 0x89, 0x86, 0x30, 0x01, 0x00, 0x00,
        ],
        action: PatchAction::CallExportJmpBack {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_init_prog_rs_comp",
            prefix: &[0x48, 0x89, 0xf1, 0x48, 0x83, 0xec, 0x20],
            suffix: &[0x48, 0x83, 0xc4, 0x20, 0x85, 0xc0, 0x40, 0x0f, 0x99, 0xc7], // test eax, eax; setns dil
            resume_rva: 0x00f9_fb02,
        },
    },
    // 9. Thin native PC PSO creation (returns real COM `ID3D12PipelineState*`).
    //    Passes the offline `G6PR` `rts0_idx` tag directly from creation source:
    //    - Graphics & Mesh: `[GraphicsProgram + 0x7c]` (`[rsi + 0x08]`, written by `init_prog_rs_gfx`)
    //    - Compute:         `[ComputeProgram  + 0xe4]` (`rsi`,          written by `init_prog_rs_comp`)
    FnPatchSpec {
        label: "r2_10_pc_gfx_pso_0x2479a59",
        phase: "R2-10",
        rva: 0x0247_9a59,
        expected: &[
            0x48, 0x8b, 0x0d, 0xa0, 0x55, 0x16, 0x05, 0x48, 0x8d, 0x95, 0x30, 0x06, 0x00, 0x00,
            0x48, 0xc7, 0x02, 0xb0, 0x02, 0x00, 0x00, 0x48, 0x89, 0x7a, 0x08, 0x48, 0x8b, 0x01,
            0x48, 0x83, 0xec, 0x20, 0x4c, 0x8d, 0x05, 0x38, 0x6c, 0xd6, 0x03, 0x4c, 0x8d, 0x8d,
            0x58, 0x06, 0x00, 0x00, 0xff, 0x90, 0xb0, 0x02, 0x00, 0x00, 0x48, 0x83, 0xc4, 0x20,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_pc_create_gfx_pso",
            prefix: &[
                0x48, 0x89, 0xf9,                         // mov rcx, rdi (stream)
                0x89, 0xc2,                               // mov edx, eax (exact size from 0x0086f090)
                0x4c, 0x8b, 0x46, 0x28,                   // mov r8, [rsi + 0x28] (key_u64)
                0x4c, 0x8d, 0x8d, 0x58, 0x06, 0x00, 0x00, // lea r9, [rbp + 0x658] (out_pso)
                0x48, 0x83, 0xec, 0x30,                   // sub rsp, 0x30 (32B shadow + 8B arg5 + 8B align)
                0x48, 0x8b, 0x46, 0x08,                   // mov rax, [rsi + 0x08] (GraphicsProgram*)
                0x8b, 0x40, 0x7c,                         // mov eax, [rax + 0x7c] (rts0_idx_tagged)
                0x89, 0x44, 0x24, 0x20,                   // mov [rsp + 0x20], eax (arg5)
            ],
            suffix: &[0x48, 0x83, 0xc4, 0x30],
        },
    },
    FnPatchSpec {
        label: "r2_10_pc_comp_pso_0x247fe39",
        phase: "R2-10",
        rva: 0x0247_fe39,
        expected: &[
            0x48, 0x8b, 0x0d, 0xc0, 0x9e, 0x2d, 0x06, 0x48, 0x8d, 0x86, 0x20, 0x01, 0x00, 0x00,
            0x48, 0x8d, 0x54, 0x24, 0x40, 0x45, 0x31, 0xc0, 0x45, 0x31, 0xc9, 0x4c, 0x8b, 0x11,
            0x48, 0x89, 0x44, 0x24, 0x28, 0x48, 0x8d, 0x05, 0x57, 0x08, 0xd6, 0x03, 0x48, 0x89,
            0x44, 0x24, 0x20, 0x41, 0xff, 0x92, 0xf0, 0x01, 0x00, 0x00,
        ],
        action: PatchAction::CallExport {
            dll: TargetDll::Gta6Native,
            symbol: "gta6_native_pc_create_comp_pso",
            prefix: &[
                0x48, 0x8d, 0x4c, 0x24, 0x40,             // lea rcx, [rsp + 0x40] (desc)
                0x48, 0x8b, 0x56, 0x18,                   // mov rdx, [rsi + 0x18] (key_u64)
                0x4c, 0x8d, 0x86, 0x20, 0x01, 0x00, 0x00, // lea r8, [rsi + 0x120] (out_pso)
                0x44, 0x8b, 0x8e, 0xe4, 0x00, 0x00, 0x00, // mov r9d, [rsi + 0xe4] (rts0_idx_tagged)
            ],
            suffix: &[],
        },
    },
    // 10. Route all 3 PC CL SetPipelineState sites to native on-demand PSO resident cache; keep 3 direct Set*RootSignature calls!
    FnPatchSpec {
        label: "r2_10_cl_gfxps_pso_0x327b6",
        phase: "R2-10",
        rva: 0x0003_27b6,
        expected: &[0xff, 0x90, 0xc8, 0x00, 0x00, 0x00],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Native, symbol: "gta6_native_cl_set_pso", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "r2_10_cl_gfxps_rs_0x327c5",
        phase: "R2-10",
        rva: 0x0003_27c5,
        expected: &[0xff, 0x90, 0x10, 0x01, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0xff, 0x90, 0xf0, 0x00, 0x00, 0x00]), // SetGraphicsRootSignature (+0xf0)
    },
    FnPatchSpec {
        label: "r2_10_cl_cgfx_pso_0x248c33b",
        phase: "R2-10",
        rva: 0x0248_c33b,
        expected: &[0xff, 0x90, 0xc8, 0x00, 0x00, 0x00],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Native, symbol: "gta6_native_cl_set_pso", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "r2_10_cl_cgfx_rs_0x248c373",
        phase: "R2-10",
        rva: 0x0248_c373,
        expected: &[0xff, 0x90, 0x08, 0x01, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0xff, 0x90, 0xe8, 0x00, 0x00, 0x00]), // SetComputeRootSignature (+0xe8)
    },
    FnPatchSpec {
        label: "r2_10_cl_ccomp_pso_0x248c72e",
        phase: "R2-10",
        rva: 0x0248_c72e,
        expected: &[0xff, 0x90, 0xc8, 0x00, 0x00, 0x00],
        action: PatchAction::CallExport { dll: TargetDll::Gta6Native, symbol: "gta6_native_cl_set_pso", prefix: &[], suffix: &[] },
    },
    FnPatchSpec {
        label: "r2_10_cl_ccomp_rs_0x248c74a",
        phase: "R2-10",
        rva: 0x0248_c74a,
        expected: &[0xff, 0x90, 0x08, 0x01, 0x00, 0x00],
        action: PatchAction::RawBytes(&[0xff, 0x90, 0xe8, 0x00, 0x00, 0x00]), // SetComputeRootSignature (+0xe8)
    },
    // 11. Bump RAGE's temporary startup shader arena (`0x374f3a1`) from Xbox 420 MiB (`0x1a400000`)
    //     to RAGE's own 900 MiB (`0x38400000`, matching `0x374f3a6`) so cooked PC DXIL archives fit.
    FnPatchSpec {
        label: "r2_10_shader_arena_0x374f3a1",
        phase: "R2-10",
        rva: 0x0374_f3a1,
        expected: &[0xb8, 0x00, 0x00, 0x40, 0x1a],
        action: PatchAction::RawBytes(&[0xb8, 0x00, 0x00, 0x40, 0x38]),
    },
];

pub(crate) fn emit_ds_norm_stub(stub_rva: u32) -> Result<Vec<u8>> {
    let mut a = Asm::new(stub_rva);
    let use_def = a.new_label();
    let load = a.new_label();
    // cmp byte [rdi + 0x27], 0
    a.emit(&[0x80, 0x7f, 0x27, 0x00]);
    a.jcc(0x84, use_def);
    // movzx eax, word [rdi + 0x1a]
    a.emit(&[0x0f, 0xb7, 0x47, 0x1a]);
    a.jmp(load);
    a.bind(use_def);
    // movzx eax, word [rip + 0x09dd6f40]
    a.emit_rip_rva(&[0x0f, 0xb7, 0x05], 0x09dd_6f40, 0)?;
    a.bind(load);
    // mov rax, qword [rcx + rax*8 + 0x10]
    a.emit(&[0x48, 0x8b, 0x44, 0xc1, 0x10]);
    a.jmp_rva(0x0086_f35f)?;
    a.finish()
}

pub(crate) fn emit_zero_alloc_stub(stub_rva: u32, bytes: u32, resume_rva: u32) -> Result<Vec<u8>> {
    assert_eq!(bytes % 8, 0);
    let mut a = Asm::new(stub_rva);
    let done = a.new_label();
    let lp = a.new_label();
    // mov ecx, bytes
    a.emit(&[0xb9]);
    a.emit(&bytes.to_le_bytes());
    a.call_rva(0x04f9_7130)?;
    // test rax, rax; je done
    a.emit(&[0x48, 0x85, 0xc0]);
    a.jcc(0x84, done);
    // xor r8d, r8d; mov r9, rax; mov ecx, bytes/8
    a.emit(&[0x45, 0x31, 0xc0, 0x49, 0x89, 0xc1, 0xb9]);
    a.emit(&(bytes / 8).to_le_bytes());
    a.bind(lp);
    // mov [r9], r8; add r9, 8; dec ecx; jne lp
    a.emit(&[0x4d, 0x89, 0x01, 0x49, 0x83, 0xc1, 0x08, 0xff, 0xc9]);
    a.jcc(0x85, lp);
    a.bind(done);
    a.jmp_rva(resume_rva)?;
    a.finish()
}

fn emit_lazy_db_init(a: &mut Asm, db_state_rva: u32, iat_db: u32, ready_lbl: usize) -> Result<()> {
    // cmp byte [rip + db_state], 0; jne ready
    a.emit_rip_rva(&[0x80, 0x3d], db_state_rva, 1)?;
    a.emit(&[0x00]);
    a.jcc(0x85, ready_lbl);
    // push rcx; push rax; sub rsp, 0x40; movdqu [rsp+0x20], xmm1; movdqu [rsp+0x30], xmm2
    a.emit(&[
        0x51, 0x50, 0x48, 0x83, 0xec, 0x40, 0xf3, 0x0f, 0x7f, 0x4c, 0x24, 0x20, 0xf3, 0x0f, 0x7f,
        0x54, 0x24, 0x30,
    ]);
    // call [rip + iat_db]
    a.emit_rip_rva(&[0xff, 0x15], iat_db, 0)?;
    // test eax, eax; setne al; inc al; mov [rip + db_state], al
    a.emit(&[0x85, 0xc0, 0x0f, 0x95, 0xc0, 0xfe, 0xc0]);
    a.emit_rip_rva(&[0x88, 0x05], db_state_rva, 0)?;
    // movdqu xmm1, [rsp+0x20]; movdqu xmm2, [rsp+0x30]; add rsp, 0x40; pop rax; pop rcx
    a.emit(&[
        0xf3, 0x0f, 0x6f, 0x4c, 0x24, 0x20, 0xf3, 0x0f, 0x6f, 0x54, 0x24, 0x30, 0x48, 0x83, 0xc4,
        0x40, 0x58, 0x59,
    ]);
    Ok(())
}

pub(crate) fn emit_depth_bounds_call_stub(
    stub_rva: u32,
    db_state_rva: u32,
    iat_db: u32,
) -> Result<Vec<u8>> {
    let mut a = Asm::new(stub_rva);
    let ready = a.new_label();
    let skip = a.new_label();
    emit_lazy_db_init(&mut a, db_state_rva, iat_db, ready)?;
    a.bind(ready);
    // cmp byte [rip + db_state], 2; jne skip
    a.emit_rip_rva(&[0x80, 0x3d], db_state_rva, 1)?;
    a.emit(&[0x02]);
    a.jcc(0x85, skip);
    // call qword [rax + 0x1f0] (PC ID3D12GraphicsCommandList1::OMSetDepthBounds)
    a.emit(&[0xff, 0x90, 0xf0, 0x01, 0x00, 0x00]);
    a.bind(skip);
    a.jmp_rva(0x0003_3396)?;
    a.finish()
}

pub(crate) fn emit_stream_fixup_stub(
    stub_rva: u32,
    db_state_rva: u32,
    iat_db: u32,
) -> Result<Vec<u8>> {
    let mut a = Asm::new(stub_rva);
    // Replay 0x0086f475..0x0086f485:
    // mov [rsi+0x2a4], eax; movzx eax, byte [rdi+0x27]; mov [rsi+0x2ac], eax
    a.emit(&[
        0x89, 0x86, 0xa4, 0x02, 0x00, 0x00, 0x0f, 0xb6, 0x47, 0x27, 0x89, 0x86, 0xac, 0x02, 0x00,
        0x00,
    ]);

    // Zero BLEND padding (8 x 3B at rsi + 0x8c + 8 + i*40 + 37) and DS1 padding (rsi + 0x214 + 18..20).
    let pad_lp = a.new_label();
    // lea r8, [rsi + 0x94 + 37]; mov ecx, 8
    a.emit(&[0x4c, 0x8d, 0x86, 0xb9, 0x00, 0x00, 0x00, 0xb9, 0x08, 0x00, 0x00, 0x00]);
    a.bind(pad_lp);
    // mov word [r8], 0; mov byte [r8+2], 0; add r8, 40; dec ecx; jne pad_lp
    a.emit(&[
        0x66, 0x41, 0xc7, 0x00, 0x00, 0x00, 0x41, 0xc6, 0x40, 0x02, 0x00, 0x49, 0x83, 0xc0, 0x28,
        0xff, 0xc9,
    ]);
    a.jcc(0x85, pad_lp);
    // mov word [rsi + 0x226], 0  (DS1+18..20)
    a.emit(&[0x66, 0xc7, 0x86, 0x26, 0x02, 0x00, 0x00, 0x00, 0x00]);

    // DepthBoundsTestSupported gate (clear [rsi + 0x248] if unsupported).
    let db_ready = a.new_label();
    let db_ok = a.new_label();
    emit_lazy_db_init(&mut a, db_state_rva, iat_db, db_ready)?;
    a.bind(db_ready);
    a.emit_rip_rva(&[0x80, 0x3d], db_state_rva, 1)?;
    a.emit(&[0x02]);
    a.jcc(0x84, db_ok);
    // mov dword [rsi + 0x248], 0
    a.emit(&[0xc7, 0x86, 0x48, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
    a.bind(db_ok);

    // Integer RTV blend disable (matches HEAD pipeline.rs is_int_fmt).
    let check_done = a.new_label();
    let check_lp = a.new_label();
    let check_next = a.new_label();
    let check_indep = a.new_label();
    let need_fix = a.new_label();
    let fix_start = a.new_label();
    let already_indep = a.new_label();
    let expand_lp = a.new_label();
    let clear_lp = a.new_label();
    let clear_next = a.new_label();
    let blend_done = a.new_label();

    // r11 = INT_FMT_LO
    a.emit(&[0x49, 0xbb]);
    a.emit(&INT_FMT_LO.to_le_bytes());
    // ecx = min([rsi + 0x2a4], 8)
    a.emit(&[0x8b, 0x8e, 0xa4, 0x02, 0x00, 0x00]);
    a.emit(&[0x83, 0xf9, 0x08, 0x76, 0x05, 0xb9, 0x08, 0x00, 0x00, 0x00]);
    a.emit(&[0x85, 0xc9]);
    a.jcc(0x84, blend_done);
    // r8d = 0 (i), r10d = [rsi + 0x90] (IndependentBlendEnable)
    a.emit(&[0x45, 0x31, 0xc0, 0x44, 0x8b, 0x96, 0x90, 0x00, 0x00, 0x00]);
    a.bind(check_lp);
    // eax = [rsi + 0x284 + r8*4]
    a.emit(&[0x42, 0x8b, 0x84, 0x86, 0x84, 0x02, 0x00, 0x00]);
    // is_int_fmt(eax)
    let is_int_lbl = a.new_label();
    // cmp eax, 64; je is_int; ja check_next; bt r11, rax; jc is_int; jmp check_next
    a.emit(&[0x83, 0xf8, 0x40]);
    a.jcc(0x84, is_int_lbl);
    a.jcc(0x87, check_next);
    // bt r11, rax (49 0f a3 c3)
    a.emit(&[0x49, 0x0f, 0xa3, 0xc3]);
    a.jcc(0x82, is_int_lbl);
    a.jmp(check_next);
    a.bind(is_int_lbl);
    // test r10d, r10d; jne check_indep
    a.emit(&[0x45, 0x85, 0xd2]);
    a.jcc(0x85, check_indep);
    // cmp dword [rsi + 0x94], 0; jne need_fix; jmp check_next
    a.emit(&[0x83, 0xbe, 0x94, 0x00, 0x00, 0x00, 0x00]);
    a.jcc(0x85, need_fix);
    a.jmp(check_next);
    a.bind(check_indep);
    // imul edx, r8d, 40; cmp dword [rsi + rdx + 0x94], 0; jne need_fix
    a.emit(&[0x41, 0x6b, 0xd0, 0x28, 0x83, 0xbc, 0x16, 0x94, 0x00, 0x00, 0x00, 0x00]);
    a.jcc(0x85, need_fix);
    a.bind(check_next);
    // inc r8d; cmp r8d, ecx; jb check_lp
    a.emit(&[0x41, 0xff, 0xc0, 0x41, 0x39, 0xc8]);
    a.jcc(0x82, check_lp);
    a.bind(check_done);
    a.jmp(blend_done);

    a.bind(need_fix);
    a.bind(fix_start);
    // If IndependentBlendEnable == 0: copy rt[0] (40B = 5 qwords) to rt[1..8], set IndependentBlendEnable = 1.
    a.emit(&[0x45, 0x85, 0xd2]);
    a.jcc(0x85, already_indep);
    // mov dword [rsi + 0x90], 1
    a.emit(&[0xc7, 0x86, 0x90, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00]);
    // lea r8, [rsi + 0x94 + 40]; mov edx, 7
    a.emit(&[0x4c, 0x8d, 0x86, 0xbc, 0x00, 0x00, 0x00, 0xba, 0x07, 0x00, 0x00, 0x00]);
    a.bind(expand_lp);
    for q in 0..5u8 {
        // mov rax, [rsi + 0x94 + q*8]; mov [r8 + q*8], rax
        a.emit(&[0x48, 0x8b, 0x86]);
        a.emit(&(0x94u32 + u32::from(q) * 8).to_le_bytes());
        a.emit(&[0x49, 0x89, 0x40, q * 8]);
    }
    a.emit(&[0x49, 0x83, 0xc0, 0x28, 0xff, 0xca]);
    a.jcc(0x85, expand_lp);

    a.bind(already_indep);
    // Clear BlendEnable (+0) and LogicOpEnable (+4) on every integer RTV in 0..ecx.
    a.emit(&[0x45, 0x31, 0xc0]);
    a.bind(clear_lp);
    a.emit(&[0x42, 0x8b, 0x84, 0x86, 0x84, 0x02, 0x00, 0x00]);
    let clr_hit = a.new_label();
    a.emit(&[0x83, 0xf8, 0x40]);
    a.jcc(0x84, clr_hit);
    a.jcc(0x87, clear_next);
    a.emit(&[0x49, 0x0f, 0xa3, 0xc3]);
    a.jcc(0x82, clr_hit);
    a.jmp(clear_next);
    a.bind(clr_hit);
    // imul edx, r8d, 40; mov qword [rsi + rdx + 0x94], 0 (BlendEnable + LogicOpEnable)
    a.emit(&[
        0x41, 0x6b, 0xd0, 0x28, 0x48, 0xc7, 0x84, 0x16, 0x94, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00,
    ]);
    a.bind(clear_next);
    a.emit(&[0x41, 0xff, 0xc0, 0x41, 0x39, 0xc8]);
    a.jcc(0x82, clear_lp);
    a.bind(blend_done);

    // Mesh compact repack if [rsi + 0x10] == 0x19 (PC MS).
    let not_mesh = a.new_label();
    let skip_as = a.new_label();
    let skip_ps = a.new_label();
    let copy_blend_lp = a.new_label();
    let copy_rast_lp = a.new_label();
    let copy_ds1_lp = a.new_label();
    let copy_rtv_lp = a.new_label();

    a.emit(&[0x83, 0x7e, 0x10, 0x19]);
    a.jcc(0x85, not_mesh);

    // Stack scratch: 0x60 bytes (16B-aligned: 0x00=MS(24), 0x18=PS(24), 0x30=AS(24), 0x48=SD(16)).
    a.emit(&[0x48, 0x83, 0xec, 0x60]);
    for (src_off, dst_off) in [
        (0x10u32, 0x00u8),
        (0x18, 0x08),
        (0x20, 0x10),
        (0x28, 0x18),
        (0x30, 0x20),
        (0x38, 0x28),
        (0x58, 0x30),
        (0x60, 0x38),
        (0x68, 0x40),
        (0x250, 0x48),
        (0x258, 0x50),
    ] {
        // mov rax, [rsi + src_off]; mov [rsp + dst_off], rax
        a.emit(&[0x48, 0x8b, 0x86]);
        a.emit(&src_off.to_le_bytes());
        a.emit(&[0x48, 0x89, 0x44, 0x24, dst_off]);
    }
    // r8 = dst = rsi + 0x10 (RS already sits at rsi + 0x00..0x10!)
    a.emit(&[0x4c, 0x8d, 0x46, 0x10]);

    // Optional AS ([rsp+0x38] != 0 && [rsp+0x40] != 0)
    a.emit(&[0x48, 0x83, 0x7c, 0x24, 0x38, 0x00]);
    a.jcc(0x84, skip_as);
    a.emit(&[0x48, 0x83, 0x7c, 0x24, 0x40, 0x00]);
    a.jcc(0x84, skip_as);
    for q in 0..3u8 {
        a.emit(&[0x48, 0x8b, 0x44, 0x24, 0x30 + q * 8, 0x49, 0x89, 0x40, q * 8]);
    }
    a.emit(&[0x49, 0x83, 0xc0, 0x18]);
    a.bind(skip_as);

    // MS (always present, 24B)
    for q in 0..3u8 {
        a.emit(&[0x48, 0x8b, 0x44, 0x24, q * 8, 0x49, 0x89, 0x40, q * 8]);
    }
    a.emit(&[0x49, 0x83, 0xc0, 0x18]);

    // Optional PS ([rsp+0x20] != 0 && [rsp+0x28] != 0)
    a.emit(&[0x48, 0x83, 0x7c, 0x24, 0x20, 0x00]);
    a.jcc(0x84, skip_ps);
    a.emit(&[0x48, 0x83, 0x7c, 0x24, 0x28, 0x00]);
    a.jcc(0x84, skip_ps);
    for q in 0..3u8 {
        a.emit(&[0x48, 0x8b, 0x44, 0x24, 0x18 + q * 8, 0x49, 0x89, 0x40, q * 8]);
    }
    a.emit(&[0x49, 0x83, 0xc0, 0x18]);
    a.bind(skip_ps);

    // BLEND (336B = 42 qwords from rsi + 0x88)
    a.emit(&[0x4c, 0x8d, 0x8e, 0x88, 0x00, 0x00, 0x00, 0xb9, 42, 0x00, 0x00, 0x00]);
    a.bind(copy_blend_lp);
    a.emit(&[0x49, 0x8b, 0x01, 0x49, 0x89, 0x00, 0x49, 0x83, 0xc1, 0x08, 0x49, 0x83, 0xc0, 0x08, 0xff, 0xc9]);
    a.jcc(0x85, copy_blend_lp);

    // SAMPLE_MASK (8B from rsi + 0x1d8)
    a.emit(&[0x48, 0x8b, 0x86, 0xd8, 0x01, 0x00, 0x00, 0x49, 0x89, 0x00, 0x49, 0x83, 0xc0, 0x08]);

    // RAST (48B = 6 qwords from rsi + 0x1e0)
    a.emit(&[0x4c, 0x8d, 0x8e, 0xe0, 0x01, 0x00, 0x00, 0xb9, 6, 0x00, 0x00, 0x00]);
    a.bind(copy_rast_lp);
    a.emit(&[0x49, 0x8b, 0x01, 0x49, 0x89, 0x00, 0x49, 0x83, 0xc1, 0x08, 0x49, 0x83, 0xc0, 0x08, 0xff, 0xc9]);
    a.jcc(0x85, copy_rast_lp);

    // DS1 (64B = 8 qwords from rsi + 0x210)
    a.emit(&[0x4c, 0x8d, 0x8e, 0x10, 0x02, 0x00, 0x00, 0xb9, 8, 0x00, 0x00, 0x00]);
    a.bind(copy_ds1_lp);
    a.emit(&[0x49, 0x8b, 0x01, 0x49, 0x89, 0x00, 0x49, 0x83, 0xc1, 0x08, 0x49, 0x83, 0xc0, 0x08, 0xff, 0xc9]);
    a.jcc(0x85, copy_ds1_lp);

    // TOPO (8B: tag=14, val=3 TRIANGLE)
    a.emit(&[
        0x41, 0xc7, 0x00, 0x0e, 0x00, 0x00, 0x00, 0x41, 0xc7, 0x40, 0x04, 0x03, 0x00, 0x00, 0x00,
        0x49, 0x83, 0xc0, 0x08,
    ]);

    // RTV_FMTS (40B = 5 qwords from rsi + 0x280)
    a.emit(&[0x4c, 0x8d, 0x8e, 0x80, 0x02, 0x00, 0x00, 0xb9, 5, 0x00, 0x00, 0x00]);
    a.bind(copy_rtv_lp);
    a.emit(&[0x49, 0x8b, 0x01, 0x49, 0x89, 0x00, 0x49, 0x83, 0xc1, 0x08, 0x49, 0x83, 0xc0, 0x08, 0xff, 0xc9]);
    a.jcc(0x85, copy_rtv_lp);

    // DSV_FMT (8B from rsi + 0x2a8)
    a.emit(&[0x48, 0x8b, 0x86, 0xa8, 0x02, 0x00, 0x00, 0x49, 0x89, 0x00, 0x49, 0x83, 0xc0, 0x08]);

    // SAMPLE_DESC (16B from [rsp+0x48])
    a.emit(&[
        0x48, 0x8b, 0x44, 0x24, 0x48, 0x49, 0x89, 0x00, 0x48, 0x8b, 0x44, 0x24, 0x50, 0x49, 0x89,
        0x40, 0x08, 0x49, 0x83, 0xc0, 0x10,
    ]);

    // eax = r8 - rsi; add rsp, 0x60; jmp 0x0086f485
    a.emit(&[0x4c, 0x89, 0xc0, 0x48, 0x29, 0xf0, 0x48, 0x83, 0xc4, 0x60]);
    a.jmp_rva(0x0086_f485)?;

    a.bind(not_mesh);
    // mov eax, 0x2b0; jmp 0x0086f485
    a.emit(&[0xb8, 0xb0, 0x02, 0x00, 0x00]);
    a.jmp_rva(0x0086_f485)?;
    a.finish()
}
