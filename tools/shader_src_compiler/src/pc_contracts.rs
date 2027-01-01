use crate::g6dx::{ENTRY_FLAG_FOLD_1D_X4, G6dxOracleMeta};
use crate::manifest::{ShaderEntry, WavePolicy};
use anyhow::{Result, bail, ensure};
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::VecDeque;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PcContract {
    None,
    EiFoldConsumerModeA,
    EiFoldConsumerModeB,
    EiFoldDualModeA,
    EiFoldProducerModeA,
    EiFoldProducerModeB,
    DispatchMeshIndirectFix,
    ConsumerDirectFoldX4,
    Scattering9BitTileYProducer,
    Scattering9BitTileYConsumer,
    FpsIndependentSim,
    StochasticRoundUnorm8,
    WakeDtScale,
}

impl PcContract {
    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s.trim() {
            "" | "none" => Self::None,
            "ei_fold_consumer_mode_a" => Self::EiFoldConsumerModeA,
            "ei_fold_consumer_mode_b" => Self::EiFoldConsumerModeB,
            "ei_fold_dual_mode_a" => Self::EiFoldDualModeA,
            "ei_fold_producer_mode_a" => Self::EiFoldProducerModeA,
            "ei_fold_producer_mode_b" => Self::EiFoldProducerModeB,
            "dispatch_mesh_indirect_fix" => Self::DispatchMeshIndirectFix,
            "consumer_direct_fold_x4" => Self::ConsumerDirectFoldX4,
            "scattering_9bit_tiley_producer" => Self::Scattering9BitTileYProducer,
            "scattering_9bit_tiley_consumer" => Self::Scattering9BitTileYConsumer,
            "fps_independent_sim" => Self::FpsIndependentSim,
            "stochastic_round_unorm8" => Self::StochasticRoundUnorm8,
            "wake_dt_scale" => Self::WakeDtScale,
            other => bail!("unknown pc_semantic_contract {:?}", other),
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::EiFoldConsumerModeA => "ei_fold_consumer_mode_a",
            Self::EiFoldConsumerModeB => "ei_fold_consumer_mode_b",
            Self::EiFoldDualModeA => "ei_fold_dual_mode_a",
            Self::EiFoldProducerModeA => "ei_fold_producer_mode_a",
            Self::EiFoldProducerModeB => "ei_fold_producer_mode_b",
            Self::DispatchMeshIndirectFix => "dispatch_mesh_indirect_fix",
            Self::ConsumerDirectFoldX4 => "consumer_direct_fold_x4",
            Self::Scattering9BitTileYProducer => "scattering_9bit_tiley_producer",
            Self::Scattering9BitTileYConsumer => "scattering_9bit_tiley_consumer",
            Self::FpsIndependentSim => "fps_independent_sim",
            Self::StochasticRoundUnorm8 => "stochastic_round_unorm8",
            Self::WakeDtScale => "wake_dt_scale",
        }
    }
}

/// All 143 factual PC semantic contracts (126 EI/4K/DispatchMesh incl. BUG #30 shadowmask & gi=3 SR + 17 FPS-independent/stochastic).
/// Clean-room data table derived from game shader keys & docs/native/{OI_011_D3_AUDIT,HAIR_TIME_BASED,SHADER_SOURCE_REWRITE_PLAN}.md.
pub const KNOWN_PC_CONTRACTS: &[(&str, PcContract)] = &[
    // --- 1. R2-04 Folded EI Consumers (39: 24 Mode A + 15 Mode B) ---
    ("1dfa276634207ac4ece44b6e75e6fa59", PcContract::EiFoldConsumerModeA),
    ("1f20c5a40e91fbfb28ca47788e2d0e57", PcContract::EiFoldConsumerModeA),
    ("39f4c2a21a3053fd81148d27c1d3e95d", PcContract::EiFoldConsumerModeA),
    ("3dcbb353b81ebddaa8dfadfe69642b7a", PcContract::EiFoldConsumerModeA),
    ("40b353b4a749119569f7ad67d67f2932", PcContract::EiFoldConsumerModeA),
    ("489fa6032f235d7fa7a24ae56321ed52", PcContract::EiFoldConsumerModeA),
    ("4998aad07454015985960a4e1f566785", PcContract::EiFoldConsumerModeA),
    ("4e13aa943c3749185647d5135b8806ad", PcContract::EiFoldConsumerModeA),
    ("58b5b109afd3952c09e22150f4f8328d", PcContract::EiFoldConsumerModeA),
    ("751492cab00e6ba087d7370906edf20a", PcContract::EiFoldConsumerModeA),
    ("79c4fc6d8f0b7fb42720aa4ae9dc5948", PcContract::EiFoldConsumerModeA),
    ("cedd4718c72e757ef9c18237d4fc6dad", PcContract::EiFoldConsumerModeA),
    ("cf641f468ce0ff7611bd01aac2c2c1ef", PcContract::EiFoldConsumerModeA),
    ("e64945548af684d9bbc819472271d5f7", PcContract::EiFoldConsumerModeA),
    ("f75c3d454a44e1f94debb9a70ca62527", PcContract::EiFoldConsumerModeA),
    ("ff325958a4135c8645dedc534e1c2f3c", PcContract::EiFoldConsumerModeA),
    // 0.1.0..0.1.2 full-res SR (gi = 3) Mode A consumers (7) + 249288f GI3 water SR (1)
    ("a3d7a44a0e12b4cbeeb416038dd88011", PcContract::EiFoldConsumerModeA),
    ("8f62b5d5ce6bdc23820c428396d2fd61", PcContract::EiFoldConsumerModeA),
    ("1376d37ac5312faf96aed873be2f2ef1", PcContract::EiFoldConsumerModeA),
    ("e05f95f412cda57445f9f47de70d61dc", PcContract::EiFoldConsumerModeA),
    ("e165fd06c1d215559910e035cf67ced9", PcContract::EiFoldConsumerModeA),
    ("003252d6c545a5d73bbb65aebee4d82f", PcContract::EiFoldConsumerModeA),
    ("b53acd332b77592914cfa964cecfb122", PcContract::EiFoldConsumerModeA),
    ("cdbeec94723fcd7ae005918501ad65db", PcContract::EiFoldConsumerModeA),
    // Mode B Shadowmask consumers (2 original + 13 BUG #30 in 0.1.2)
    ("6497e1581ce50123b860aae7c8ba3afd", PcContract::EiFoldConsumerModeB),
    ("6d23364622418869dac8dae919206fde", PcContract::EiFoldConsumerModeB),
    ("ff9aae55aa673097eb8c23a0dc145fe8", PcContract::EiFoldConsumerModeB),
    ("4b48014769d4dcbd80ed6ce18f383e93", PcContract::EiFoldConsumerModeB),
    ("40b962f10dcf7f9c71adc8f29a1f2305", PcContract::EiFoldConsumerModeB),
    ("e7611b7d9e89f746039e20b4153337a8", PcContract::EiFoldConsumerModeB),
    ("c35d636fe3b6724f3a527917e348ddd9", PcContract::EiFoldConsumerModeB),
    ("bbb12270190f4bdefebd9347e44a10b8", PcContract::EiFoldConsumerModeB),
    ("8114a919cef52eef4669831952f131ef", PcContract::EiFoldConsumerModeB),
    ("7f86da71fd3b9b342e5085661281a0fb", PcContract::EiFoldConsumerModeB),
    ("c0673b5ec223d56879406808051fbf86", PcContract::EiFoldConsumerModeB),
    ("11f20e64179a01ca2572c6054cbd1f05", PcContract::EiFoldConsumerModeB),
    ("ea343a03f9669443a4d295f5fcc3d879", PcContract::EiFoldConsumerModeB),
    ("f9e72896d5ec699728dec21d782399d2", PcContract::EiFoldConsumerModeB),
    ("d8f82684be48e20f756e2cc7c2c70285", PcContract::EiFoldConsumerModeB),
    // --- 2. R2-04 Dual Consumer + Producer (1) ---
    ("2b53ca687fa9a5e868fc6003627bc60e", PcContract::EiFoldDualModeA),
    // --- 3. R2-04 Folded EI Producers (15: 13 Mode A + 2 Mode B) ---
    ("7334bda151abb113e80b8be963675504", PcContract::EiFoldProducerModeB),
    ("225f079ecfd85fb63e9b0454508f198d", PcContract::EiFoldProducerModeB),
    ("70e2fecb83daeb63322c226aeff9d0f4", PcContract::EiFoldProducerModeA),
    ("6086e1067597ff986789dcc0d2b73a0c", PcContract::EiFoldProducerModeA),
    ("108c1287b50d1363551e2be5f969799a", PcContract::EiFoldProducerModeA),
    ("581dab2cd8bcf22e5c964b98e90348d1", PcContract::EiFoldProducerModeA),
    ("0d9811418ea66c88af8729d1041504f8", PcContract::EiFoldProducerModeA),
    ("1226dd445b5f52ddc2ad8769278c3184", PcContract::EiFoldProducerModeA),
    ("5cc278124ffade39c5a70f8fd09c7be1", PcContract::EiFoldProducerModeA),
    ("d67829d296f5f652844a35fceeceaf97", PcContract::EiFoldProducerModeA),
    ("e54fe68e2e6ea2aca07e6e03f5fa4ecf", PcContract::EiFoldProducerModeA),
    ("1f8aa4fa99b9f5a46bcfa92c05470f38", PcContract::EiFoldProducerModeA),
    ("4802b393659156b58935189e5f6ee74a", PcContract::EiFoldProducerModeA),
    ("8bbe6eba16b3ddafe746db9fea37ea30", PcContract::EiFoldProducerModeA),
    ("82211dca23310740e78628c388ca0a5c", PcContract::EiFoldProducerModeA),
    // --- 4. Indirect DispatchMesh Fix (1) ---
    ("361772dcd2da74d851a222fca85492f5", PcContract::DispatchMeshIndirectFix),
    // --- 5. Direct 4x Fold Consumers without t244 (4) ---
    ("33ee11434222b2d87ab18f9bd6feccb6", PcContract::ConsumerDirectFoldX4),
    ("8f8078d6204b45d52d4b93a998d5621b", PcContract::ConsumerDirectFoldX4),
    ("97a2f12b45830578fe99028869ee60de", PcContract::ConsumerDirectFoldX4),
    ("ee754d94632112fd2a47fb2be97dda79", PcContract::ConsumerDirectFoldX4),
    // --- 6. 4K Scattering 9-bit tileY Producers (2) + Consumers (64) ---
    ("89b325ec22733a66440b8930b218128c", PcContract::Scattering9BitTileYProducer),
    ("fdb7312e9cb7ae10ea5a9eff989b3485", PcContract::Scattering9BitTileYProducer),
    ("010e8c9cdbf8649595e05c6ce1a0b0f2", PcContract::Scattering9BitTileYConsumer),
    ("09b56d9137b947596101f3bbf5856219", PcContract::Scattering9BitTileYConsumer),
    ("0c11cb44fc4cd2156e1f94a839699d65", PcContract::Scattering9BitTileYConsumer),
    ("0c9cfd1d7519cd5289bc67115a491b57", PcContract::Scattering9BitTileYConsumer),
    ("104f89040d0eea10ebbb24150aea8259", PcContract::Scattering9BitTileYConsumer),
    ("1bf8d215a344a7e99d38becc060984e6", PcContract::Scattering9BitTileYConsumer),
    ("1d00749fa2d1883347c4a4d056a4f864", PcContract::Scattering9BitTileYConsumer),
    ("28076f32b5a9ff406a65c464bcc78796", PcContract::Scattering9BitTileYConsumer),
    ("2b0872cd6e2a3b0fdc00e4897575f386", PcContract::Scattering9BitTileYConsumer),
    ("2cac8ec533d90a484cdd92bdfa4eed86", PcContract::Scattering9BitTileYConsumer),
    ("2fe15c6ebfcdd22c798f65b6a00f3789", PcContract::Scattering9BitTileYConsumer),
    ("356c30636cd001d0c72c546184aa0355", PcContract::Scattering9BitTileYConsumer),
    ("3c0825e6096204c5a6176657e45697e9", PcContract::Scattering9BitTileYConsumer),
    ("45717c3f1493773d16a8a449d8e6f32f", PcContract::Scattering9BitTileYConsumer),
    ("5433f226df109899b8ded4c233c8d69a", PcContract::Scattering9BitTileYConsumer),
    ("555ad4808296ff03fbc1e7b9224fb266", PcContract::Scattering9BitTileYConsumer),
    ("5b015d931c199162f85bf2dff226972c", PcContract::Scattering9BitTileYConsumer),
    ("5b210ee75f9323031bca9926fa7fe627", PcContract::Scattering9BitTileYConsumer),
    ("5cb53cb80fec4ae663cda4bd723b2644", PcContract::Scattering9BitTileYConsumer),
    ("601bf49777b5f7e48b0a31d8eb096bdf", PcContract::Scattering9BitTileYConsumer),
    ("631615e1e683f0665a11c61888580684", PcContract::Scattering9BitTileYConsumer),
    ("6bf5565fab251ceb8040ee0d31e0a465", PcContract::Scattering9BitTileYConsumer),
    ("6cad01081368f92424947fff3fca103b", PcContract::Scattering9BitTileYConsumer),
    ("6e181c562c48c07159fd2384baf02550", PcContract::Scattering9BitTileYConsumer),
    ("6e3a2b783bc3e6bd028d5f10abc459f4", PcContract::Scattering9BitTileYConsumer),
    ("73f121bd3f805079e502123674914687", PcContract::Scattering9BitTileYConsumer),
    ("74b53164bef9e65fe030ea0ea105bdba", PcContract::Scattering9BitTileYConsumer),
    ("7508d9d655ae33fe08286632e82418e8", PcContract::Scattering9BitTileYConsumer),
    ("7692dc0d54ee2fa1d93ada59d9148a58", PcContract::Scattering9BitTileYConsumer),
    ("7c9a75a749b639f09b8ee2b63aeeeeb6", PcContract::Scattering9BitTileYConsumer),
    ("8085e20c155beba9906ba6ab64293e48", PcContract::Scattering9BitTileYConsumer),
    ("88a15ef825aa30f5900dafdbe7ccc633", PcContract::Scattering9BitTileYConsumer),
    ("8a439421a496f842d8ab539cf7438528", PcContract::Scattering9BitTileYConsumer),
    ("989eabf27fea031dbda4dff67fd6b119", PcContract::Scattering9BitTileYConsumer),
    ("9aa20d21d3c1dcbda6ca3272269ee5f5", PcContract::Scattering9BitTileYConsumer),
    ("a13f45a599100ff8a099ed45e3008008", PcContract::Scattering9BitTileYConsumer),
    ("a28cfdc1ed6f1160d2fca69282583dec", PcContract::Scattering9BitTileYConsumer),
    ("a2f46f589a59a357c0d61159bbb973e0", PcContract::Scattering9BitTileYConsumer),
    ("a4c46cf4002b6f88073a9cc3c8631187", PcContract::Scattering9BitTileYConsumer),
    ("a7f1dfbcb6da569deab3643417f22c27", PcContract::Scattering9BitTileYConsumer),
    ("ada80bdebf4d7c2f542f66f769605e2f", PcContract::Scattering9BitTileYConsumer),
    ("b28ca7a6d2e8e7a6fea699918a9df98b", PcContract::Scattering9BitTileYConsumer),
    ("b5c2446f9cb3135c1f04c42ac6ce8a36", PcContract::Scattering9BitTileYConsumer),
    ("b72e58bd609c00ec4785907081ae414a", PcContract::Scattering9BitTileYConsumer),
    ("b988b1c640f56af55856ba9d25f281e8", PcContract::Scattering9BitTileYConsumer),
    ("c019e657bf9f2545d9dea2fbbe5bc61c", PcContract::Scattering9BitTileYConsumer),
    ("c1b264b2a319f1a970cab1df34d30d81", PcContract::Scattering9BitTileYConsumer),
    ("c98032ed41030ab4685a28296d44b4b7", PcContract::Scattering9BitTileYConsumer),
    ("d0fcdded51e2a10f94ff46ad86946f9b", PcContract::Scattering9BitTileYConsumer),
    ("d4c8a54ddfac55703bc44809fdf3eb25", PcContract::Scattering9BitTileYConsumer),
    ("d5692c1eb31abbfe152faeab73013624", PcContract::Scattering9BitTileYConsumer),
    ("d6d54794280a5be368bc1e89a9af7178", PcContract::Scattering9BitTileYConsumer),
    ("d774fbd1b42f623d6c1bd3ef25f0b875", PcContract::Scattering9BitTileYConsumer),
    ("d88be1703e8dfcf7b6859a6d53e7d1cb", PcContract::Scattering9BitTileYConsumer),
    ("d9c4384c7b90a0169e02c303d0a6bd90", PcContract::Scattering9BitTileYConsumer),
    ("dc6f23ab19f917df18b2b090c5f2b03f", PcContract::Scattering9BitTileYConsumer),
    ("e0dc5b7fd5988a671c38766ea0a79c74", PcContract::Scattering9BitTileYConsumer),
    ("e6ddf43c22ef7cfadacfe2025faa4060", PcContract::Scattering9BitTileYConsumer),
    ("f1df49dac92c1ff3ef12edcd6b6efbf5", PcContract::Scattering9BitTileYConsumer),
    ("f36d6204d2e717de0614f3609e7e25be", PcContract::Scattering9BitTileYConsumer),
    ("f4e1382cae6b87d3f2f8fbddfb3e9d9b", PcContract::Scattering9BitTileYConsumer),
    ("f83d7a833b0d473d0d8da751920f8273", PcContract::Scattering9BitTileYConsumer),
    ("f87fa26d044b4f82b05d3a8ce74f9140", PcContract::Scattering9BitTileYConsumer),
    ("fd5513a6699bd4cc968f1a9aa3cb0d97", PcContract::Scattering9BitTileYConsumer),
    // --- 7. FPS-Independent Physics & Stochastic Rounding (17: 14 smh_sim + 3 fx) ---
    ("1222260bb1cefe60ba7a74612924223f", PcContract::FpsIndependentSim),
    ("4dfd42d5c3705909a63ea82eba7041ff", PcContract::FpsIndependentSim),
    ("5b80c42d4d92585d093fd53677628ced", PcContract::FpsIndependentSim),
    ("625e69c58ef4c2d1cf8ffb1eace4f2c2", PcContract::FpsIndependentSim),
    ("6bd676040d232f0ca3fb20799e316262", PcContract::FpsIndependentSim),
    ("89229e860f9e2d7aaa8d61cad3e15070", PcContract::FpsIndependentSim),
    ("8bed7adccee783ed5be8520aa9dfff2d", PcContract::FpsIndependentSim),
    ("92caf8d70416643741d64db105762ba7", PcContract::FpsIndependentSim),
    ("95f3040d472ecf5f9bde92182c2eee1d", PcContract::FpsIndependentSim),
    ("ac96c851a7a218ec17ee02d5f7a55fd3", PcContract::FpsIndependentSim),
    ("b88860bd1098d755081063343131e8e4", PcContract::FpsIndependentSim),
    ("c746c1a58b490524a4cbc751f3dc859c", PcContract::FpsIndependentSim),
    ("d4da81d57493784f8868e8ce5d44759d", PcContract::FpsIndependentSim),
    ("fe2dd8c9c4e9d6f28d73eadf41398f22", PcContract::FpsIndependentSim),
    ("e2a4e9dd8e8d22e5ea384a4eb9864928", PcContract::StochasticRoundUnorm8),
    ("5ac75a6ec4b285ae762ab94865d0594a", PcContract::StochasticRoundUnorm8),
    ("77e8be7372d9290dc5d8d955217b43c9", PcContract::WakeDtScale),
];

pub fn expected_contract_for_key(key_hex: &str) -> Option<PcContract> {
    KNOWN_PC_CONTRACTS
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key_hex))
        .map(|(_, c)| *c)
}

#[derive(Debug, Default)]
pub struct DxilInspection {
    pub cbvs: Vec<(u32, u32)>,     // (reg, space)
    pub srvs: Vec<(u32, u32)>,     // (reg, space)
    pub uavs: Vec<(u32, u32)>,     // (reg, space)
    pub samplers: Vec<(u32, u32)>, // (reg, space)
    pub b0_size_bytes: Option<u32>,
    pub wave_size: Option<u32>,
    pub uses_group_id: bool,
    pub uses_atomic: bool,
}

fn parse_bind_token(tok: &str) -> Option<(char, u32, u32)> {
    // Examples: "cb0", "cb0,space0", "t244,space1", "u0,space1", "s1", "s1,space0"
    let (reg_part, space) = if let Some((l, r)) = tok.split_once(",space") {
        (l, r.parse::<u32>().ok()?)
    } else {
        (tok, 0u32)
    };
    if let Some(num) = reg_part.strip_prefix("cb") {
        Some(('b', num.parse::<u32>().ok()?, space))
    } else if let Some(num) = reg_part.strip_prefix('t') {
        Some(('t', num.parse::<u32>().ok()?, space))
    } else if let Some(num) = reg_part.strip_prefix('u') {
        Some(('u', num.parse::<u32>().ok()?, space))
    } else if let Some(num) = reg_part.strip_prefix('s') {
        Some(('s', num.parse::<u32>().ok()?, space))
    } else {
        None
    }
}

pub fn inspect_dxil_disassembly(disasm: &str) -> DxilInspection {
    let mut info = DxilInspection::default();
    let mut in_bindings = false;
    let mut in_b0_cbuffer = false;

    for line in disasm.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("; WaveSize=") {
            if let Ok(w) = rest.trim().parse::<u32>() {
                info.wave_size = Some(w);
            }
        }
        if trimmed.contains("@dx.op.groupId") {
            info.uses_group_id = true;
        }
        if trimmed.contains("@dx.op.atomicBinOp") {
            info.uses_atomic = true;
        }

        // Track cbuffer size comment for b0 (e.g. "; cbuffer RageRootConstants" ... "; } ; Offset: 0, Size: 144")
        if trimmed.starts_with("; cbuffer ") {
            in_b0_cbuffer = true;
        } else if in_b0_cbuffer && trimmed.starts_with("; }") {
            if let Some(idx) = trimmed.find("Size:") {
                let tail = trimmed[idx + 5..].trim();
                let num_str: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
                if let Ok(sz) = num_str.parse::<u32>() {
                    if info.b0_size_bytes.is_none() {
                        info.b0_size_bytes = Some(sz);
                    }
                }
            }
            in_b0_cbuffer = false;
        }

        if trimmed == "; Resource Bindings:" {
            in_bindings = true;
            continue;
        }
        if in_bindings {
            if !trimmed.starts_with(';') {
                in_bindings = false;
                continue;
            }
            if trimmed == ";" || trimmed.starts_with("; Name") || trimmed.starts_with("; ---") {
                continue;
            }
            // Columns: Name, Type, Format, Dim, ID, HLSL Bind, Count
            let body = trimmed.trim_start_matches(';').trim();
            let cols: Vec<&str> = body.split_whitespace().collect();
            if cols.len() >= 7 {
                // HLSL Bind is the second-to-last token (last is Count)
                let bind_tok = cols[cols.len() - 2];
                if let Some((kind, reg, space)) = parse_bind_token(bind_tok) {
                    match kind {
                        'b' => info.cbvs.push((reg, space)),
                        't' => info.srvs.push((reg, space)),
                        'u' => info.uavs.push((reg, space)),
                        's' => info.samplers.push((reg, space)),
                        _ => {}
                    }
                }
            } else {
                in_bindings = false;
            }
        }
    }
    info
}

pub fn enforce_abi_and_contract_guard(
    entry: &ShaderEntry,
    wave: u32,
    static_sampler_count: usize,
    disasm: &str,
    oracle: Option<&G6dxOracleMeta>,
) -> Result<()> {
    let declared = PcContract::parse(&entry.pc_semantic_contract)?;

    // 1. Cross-check against built-in 142-rule PC semantic contract table (0.1.2 parity)
    if let Some(required) = expected_contract_for_key(&entry.key_hex) {
        ensure!(
            declared == required,
            "ABI GUARD FAIL [{}]: key is in 142-rule PC contract table requiring {:?}, but manifest declared {:?}",
            entry.key_hex,
            required.as_str(),
            declared.as_str()
        );
    }

    // 2. Cross-check against Oracle G6DX metadata when available
    if let Some(om) = oracle {
        ensure!(
            om.stage == entry.stage,
            "ABI GUARD FAIL [{}]: stage mismatch (manifest={}, oracle={})",
            entry.key_hex,
            entry.stage,
            om.stage
        );
        ensure!(
            om.user_data_dwords == entry.user_data_dwords,
            "ABI GUARD FAIL [{}]: user_data_dwords mismatch (manifest={}, oracle={})",
            entry.key_hex,
            entry.user_data_dwords,
            om.user_data_dwords
        );
        let oracle_fold = (om.flags & ENTRY_FLAG_FOLD_1D_X4) != 0;
        ensure!(
            oracle_fold == entry.flags_override.fold_1d_x4,
            "ABI GUARD FAIL [{}]: fold_1d_x4 mismatch (manifest={}, oracle={})",
            entry.key_hex,
            entry.flags_override.fold_1d_x4,
            oracle_fold
        );
        let oracle_has_t244 = om.root_srvs.contains(&244);
        ensure!(
            oracle_has_t244 == entry.root_srvs.contains(&244),
            "ABI GUARD FAIL [{}]: root_srvs t244 mismatch (manifest={:?}, oracle={:?})",
            entry.key_hex,
            entry.root_srvs,
            om.root_srvs
        );
    }

    let insp = inspect_dxil_disassembly(disasm);

    // 3. Zero tolerance for legacy bridge/scratch slots t255, t254, u253
    for &(reg, space) in &insp.srvs {
        ensure!(
            reg != 255 && reg != 254,
            "ABI GUARD FAIL [{}]: forbidden legacy bridge SRV t{},space{} in clean-room DXIL",
            entry.key_hex,
            reg,
            space
        );
    }
    for &(reg, space) in &insp.uavs {
        ensure!(
            reg != 253,
            "ABI GUARD FAIL [{}]: forbidden legacy bridge UAV u253,space{} in clean-room DXIL",
            entry.key_hex,
            space
        );
    }

    // 4. Root constants b0, space0 size <= 36 dwords (144 bytes)
    if let Some(sz) = insp.b0_size_bytes {
        ensure!(
            sz <= 144,
            "ABI GUARD FAIL [{}]: b0,space0 size {} B exceeds Route A 144 B (36 dwords)",
            entry.key_hex,
            sz
        );
    }
    for &(reg, space) in &insp.cbvs {
        if space == 0 {
            ensure!(
                reg == 0,
                "ABI GUARD FAIL [{}]: unexpected space0 CBV b{} (Route A only exposes b0)",
                entry.key_hex,
                reg
            );
        } else if space == 1 {
            ensure!(
                entry.root_cbvs.contains(&(reg as u8)),
                "ABI GUARD FAIL [{}]: DXIL uses root CBV b{},space1 not listed in manifest root_cbvs={:?}",
                entry.key_hex,
                reg,
                entry.root_cbvs
            );
        } else {
            bail!(
                "ABI GUARD FAIL [{}]: unsupported CBV space{} (b{})",
                entry.key_hex,
                space,
                reg
            );
        }
    }

    // 5. Root SRVs/UAVs in space1 must be declared in manifest
    for &(reg, space) in &insp.srvs {
        ensure!(
            space == 1 && entry.root_srvs.contains(&(reg as u8)),
            "ABI GUARD FAIL [{}]: DXIL binds t{},space{} not declared in manifest root_srvs={:?}",
            entry.key_hex,
            reg,
            space,
            entry.root_srvs
        );
    }
    for &(reg, space) in &insp.uavs {
        ensure!(
            space == 1 && entry.root_uavs.contains(&(reg as u8)),
            "ABI GUARD FAIL [{}]: DXIL binds u{},space{} not declared in manifest root_uavs={:?}",
            entry.key_hex,
            reg,
            space,
            entry.root_uavs
        );
    }

    // 6. Static samplers s<N>,space0 must fit within static_sampler_count
    for &(reg, space) in &insp.samplers {
        ensure!(
            space == 0 && (reg as usize) < static_sampler_count,
            "ABI GUARD FAIL [{}]: DXIL binds static sampler s{},space{} out of bounds (count={})",
            entry.key_hex,
            reg,
            space,
            static_sampler_count
        );
    }

    // 7. WaveSize enforcement
    if entry.stage == 2 {
        // CS
        match entry.wave_policy {
            WavePolicy::AutoWave64_32 => {
                ensure!(
                    insp.wave_size == Some(wave),
                    "ABI GUARD FAIL [{}]: CS compiled for w{} must declare [WaveSize({})] (found {:?})",
                    entry.key_hex,
                    wave,
                    wave,
                    insp.wave_size
                );
            }
            WavePolicy::Wave64ExplicitW32Agnostic => {
                if wave == 64 {
                    ensure!(
                        insp.wave_size == Some(64),
                        "ABI GUARD FAIL [{}]: wave64_explicit_w32_agnostic CS compiled for w64 must declare [WaveSize(64)] (found {:?})",
                        entry.key_hex,
                        insp.wave_size
                    );
                } else {
                    ensure!(
                        insp.wave_size.is_none(),
                        "ABI GUARD FAIL [{}]: wave64_explicit_w32_agnostic CS compiled for w32 must NOT declare [WaveSize] (found {:?}; WARP Wave4 OI-004 safety)",
                        entry.key_hex,
                        insp.wave_size
                    );
                }
            }
            WavePolicy::Wave64Only | WavePolicy::Wave32Only | WavePolicy::NoWaveDefine => {}
        }
    } else if matches!(entry.stage, 1 | 3) {
        // PS or MS must not declare [WaveSize(N)]
        ensure!(
            insp.wave_size.is_none(),
            "ABI GUARD FAIL [{}]: stage {} must not declare [WaveSize({:?})]",
            entry.key_hex,
            entry.stage_str,
            insp.wave_size
        );
    }

    // 8. Per-contract semantic requirements
    match declared {
        PcContract::EiFoldConsumerModeA | PcContract::EiFoldConsumerModeB => {
            ensure!(
                entry.flags_override.fold_1d_x4,
                "ABI GUARD FAIL [{}]: {} requires flags_override.fold_1d_x4 = true",
                entry.key_hex,
                declared.as_str()
            );
            ensure!(
                entry.root_srvs.contains(&244) && insp.srvs.contains(&(244, 1)),
                "ABI GUARD FAIL [{}]: {} requires root_srvs=[244] and DXIL binding t244,space1",
                entry.key_hex,
                declared.as_str()
            );
            ensure!(
                insp.uses_group_id,
                "ABI GUARD FAIL [{}]: {} must read SV_GroupID for 2D->1D unfold",
                entry.key_hex,
                declared.as_str()
            );
        }
        PcContract::EiFoldDualModeA => {
            ensure!(
                entry.flags_override.fold_1d_x4
                    && entry.root_srvs.contains(&244)
                    && insp.srvs.contains(&(244, 1))
                    && insp.uses_group_id
                    && insp.uses_atomic,
                "ABI GUARD FAIL [{}]: ei_fold_dual_mode_a requires fold_1d_x4, t244,space1, SV_GroupID, and atomics",
                entry.key_hex
            );
        }
        PcContract::ConsumerDirectFoldX4 => {
            ensure!(
                entry.flags_override.fold_1d_x4 && !entry.root_srvs.contains(&244) && insp.uses_group_id,
                "ABI GUARD FAIL [{}]: consumer_direct_fold_x4 requires fold_1d_x4=true, NO t244, and SV_GroupID",
                entry.key_hex
            );
        }
        PcContract::None
        | PcContract::EiFoldProducerModeA
        | PcContract::EiFoldProducerModeB
        | PcContract::DispatchMeshIndirectFix
        | PcContract::Scattering9BitTileYProducer
        | PcContract::Scattering9BitTileYConsumer
        | PcContract::FpsIndependentSim
        | PcContract::StochasticRoundUnorm8
        | PcContract::WakeDtScale => {
            ensure!(
                !entry.flags_override.fold_1d_x4 && !entry.root_srvs.contains(&244),
                "ABI GUARD FAIL [{}]: contract {} must not set fold_1d_x4 or bind t244",
                entry.key_hex,
                declared.as_str()
            );
        }
    }

    // 9. Static DXIL CFG guard against DXC LoopUnrollPass/StructurizeCFG closed infinite trap loops
    if let Err(msg) = verify_no_dxc_phi_trap_loops(disasm) {
        bail!("ABI GUARD FAIL [{}]: {}", entry.key_hex, msg);
    }

    // 10. Static DXIL CFG guard enforcing NVIDIA Ada (nvwgf2umx.dll) Mesh Shader invariants across
    //     all packShift (drawFlags >> 29) and indirect bufferLoad Mesh Shaders (207/207 MS keys).
    if entry.stage == 3 {
        if let Err(msg) = verify_no_interleaved_packshift_ms_cfg(disasm) {
            bail!("ABI GUARD FAIL [{}]: {}", entry.key_hex, msg);
        }
    }

    Ok(())
}

#[derive(Debug, Default)]
struct CfgBlock {
    /// `%phi_name -> { pred_label -> Some(true|false) if literal constant, None if runtime }`
    phi_i1: FxHashMap<String, FxHashMap<String, Option<bool>>>,
    /// `%lhs -> %rhs` for `xor i1 %rhs, true` (or `xor i1 true, %rhs`) inside this block.
    not_i1: FxHashMap<String, String>,
    term: CfgTerm,
}

#[derive(Debug, Default)]
enum CfgTerm {
    #[default]
    Other,
    Uncond(String),
    Cond {
        cond: String,
        t_lbl: String,
        f_lbl: String,
    },
}

fn parse_label_token(tok: &str) -> Option<String> {
    let s = tok.trim().trim_end_matches(',').trim();
    let rest = s.strip_prefix("label")?.trim();
    let name = rest.strip_prefix('%')?;
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

fn parse_block_header_label(line: &str) -> Option<String> {
    let trimmed = line.trim();
    // Standard LLVM/DXIL unnamed block header: `; <label>:1304      ; preds = ...`
    if let Some(rest) = trimmed.strip_prefix("; <label>:") {
        let lbl = rest.split_whitespace().next()?;
        if !lbl.is_empty() {
            return Some(lbl.to_string());
        }
    }
    // Named block header at column 0: `entry:` or `for.body: ; preds = ...`
    if !line.starts_with(' ') && !line.starts_with('\t') && !trimmed.starts_with(';') {
        let before_comment = trimmed.split(';').next().unwrap_or("").trim();
        if let Some(lbl) = before_comment.strip_suffix(':') {
            if !lbl.is_empty() && !lbl.contains(' ') && !lbl.contains('\t') {
                return Some(lbl.to_string());
            }
        }
    }
    None
}

fn parse_phi_i1(trimmed: &str) -> Option<(String, FxHashMap<String, Option<bool>>)> {
    // Example: `%1305 = phi i1 [ true, %1320 ], [ false, %1303 ]`
    let (lhs, rhs) = trimmed.split_once(" = phi i1 ")?;
    let lhs = lhs.trim();
    if !lhs.starts_with('%') {
        return None;
    }
    let mut incoming = FxHashMap::default();
    let mut rest = rhs;
    while let Some(open) = rest.find('[') {
        let after_open = &rest[open + 1..];
        let Some(close) = after_open.find(']') else {
            break;
        };
        let inside = &after_open[..close];
        if let Some((val_raw, pred_raw)) = inside.split_once(',') {
            let val = val_raw.trim();
            let pred = pred_raw.trim().strip_prefix('%').unwrap_or("").trim();
            if !pred.is_empty() {
                let c = match val {
                    "true" => Some(true),
                    "false" => Some(false),
                    _ => None,
                };
                incoming.insert(pred.to_string(), c);
            }
        }
        rest = &after_open[close + 1..];
    }
    Some((lhs.to_string(), incoming))
}

fn parse_xor_not_i1(trimmed: &str) -> Option<(String, String)> {
    // Example: `%10 = xor i1 %9, true` or `%10 = xor i1 true, %9`
    let (lhs, rhs) = trimmed.split_once(" = xor i1 ")?;
    let lhs = lhs.trim();
    if !lhs.starts_with('%') {
        return None;
    }
    let (a, b) = rhs.split_once(',')?;
    let a = a.trim();
    let b = b.trim();
    if b == "true" && a.starts_with('%') {
        Some((lhs.to_string(), a.to_string()))
    } else if a == "true" && b.starts_with('%') {
        Some((lhs.to_string(), b.to_string()))
    } else {
        None
    }
}

fn parse_branch_term(trimmed: &str) -> Option<CfgTerm> {
    if let Some(rest) = trimmed.strip_prefix("br label ") {
        let lbl = rest.trim().strip_prefix('%')?.split_whitespace().next()?;
        return Some(CfgTerm::Uncond(lbl.trim_end_matches(',').to_string()));
    }
    if let Some(rest) = trimmed.strip_prefix("br i1 ") {
        let mut parts = rest.split(',');
        let cond = parts.next()?.trim().to_string();
        let t_lbl = parse_label_token(parts.next()?)?;
        let f_lbl = parse_label_token(parts.next()?)?;
        return Some(CfgTerm::Cond { cond, t_lbl, f_lbl });
    }
    None
}

fn eval_det_next<'a>(
    blocks: &'a FxHashMap<String, CfgBlock>,
    prev: &str,
    cur: &str,
) -> Option<&'a str> {
    let blk = blocks.get(cur)?;
    match &blk.term {
        CfgTerm::Other => None,
        CfgTerm::Uncond(dst) => Some(dst.as_str()),
        CfgTerm::Cond { cond, t_lbl, f_lbl } => {
            if cond == "true" {
                return Some(t_lbl.as_str());
            }
            if cond == "false" {
                return Some(f_lbl.as_str());
            }
            let (var, invert) = if let Some(inner) = blk.not_i1.get(cond) {
                (inner.as_str(), true)
            } else {
                (cond.as_str(), false)
            };
            let phi_map = blk.phi_i1.get(var)?;
            let val = (*phi_map.get(prev)?)?;
            let effective = if invert { !val } else { val };
            Some(if effective {
                t_lbl.as_str()
            } else {
                f_lbl.as_str()
            })
        }
    }
}

fn check_function_cfg(
    fn_name: &str,
    entry_label: &str,
    blocks: &FxHashMap<String, CfgBlock>,
) -> std::result::Result<(), String> {
    if blocks.is_empty() {
        return Ok(());
    }

    // 1. BFS reachability from entry block across all CFG successor edges.
    let mut reachable: FxHashSet<&str> = FxHashSet::default();
    let mut queue: VecDeque<&str> = VecDeque::new();
    if let Some((k, _)) = blocks.get_key_value(entry_label) {
        reachable.insert(k.as_str());
        queue.push_back(k.as_str());
    }
    while let Some(u) = queue.pop_front() {
        let Some(blk) = blocks.get(u) else { continue };
        let mut push_succ = |dst: &str| {
            if let Some((k, _)) = blocks.get_key_value(dst) {
                if reachable.insert(k.as_str()) {
                    queue.push_back(k.as_str());
                }
            }
        };
        match &blk.term {
            CfgTerm::Uncond(dst) => push_succ(dst),
            CfgTerm::Cond { t_lbl, f_lbl, .. } => {
                push_succ(t_lbl);
                push_succ(f_lbl);
            }
            CfgTerm::Other => {}
        }
    }

    // 2. For every reachable directed edge (u -> v), follow deterministic constant-phi /
    //    unconditional transitions. Any revisit proves an unconditional closed trap loop
    //    with zero runtime exit condition (e.g. DXC nested-[unroll]+return miscompilation).
    let mut trap_cycles: Vec<String> = Vec::new();
    let mut seen_cycle_sigs: FxHashSet<String> = FxHashSet::default();

    let mut edges: Vec<(&str, &str)> = Vec::new();
    for &u in &reachable {
        let Some(blk) = blocks.get(u) else { continue };
        match &blk.term {
            CfgTerm::Uncond(dst) => {
                if let Some((k, _)) = blocks.get_key_value(dst.as_str()) {
                    edges.push((u, k.as_str()));
                }
            }
            CfgTerm::Cond { t_lbl, f_lbl, .. } => {
                if let Some((k, _)) = blocks.get_key_value(t_lbl.as_str()) {
                    edges.push((u, k.as_str()));
                }
                if let Some((k, _)) = blocks.get_key_value(f_lbl.as_str()) {
                    edges.push((u, k.as_str()));
                }
            }
            CfgTerm::Other => {}
        }
    }
    edges.sort_unstable();

    for (start_u, start_v) in edges {
        let mut path: Vec<(&str, &str)> = Vec::new();
        let mut in_path: FxHashMap<(&str, &str), usize> = FxHashMap::default();
        let mut prev = start_u;
        let mut cur = start_v;
        loop {
            if let Some(&idx) = in_path.get(&(prev, cur)) {
                let cyc_blocks: Vec<&str> = path[idx..].iter().map(|&(_, b)| b).collect();
                // Canonicalize cycle rotation for deduplicated diagnostics
                if let Some((min_pos, _)) = cyc_blocks.iter().enumerate().min_by_key(|(_, b)| *b) {
                    let mut rot = Vec::with_capacity(cyc_blocks.len() + 1);
                    for i in 0..cyc_blocks.len() {
                        rot.push(cyc_blocks[(min_pos + i) % cyc_blocks.len()]);
                    }
                    rot.push(rot[0]);
                    let sig = rot.iter().map(|b| format!("%{b}")).collect::<Vec<_>>().join(" -> ");
                    if seen_cycle_sigs.insert(sig.clone()) {
                        trap_cycles.push(sig);
                    }
                }
                break;
            }
            in_path.insert((prev, cur), path.len());
            path.push((prev, cur));
            let Some(next) = eval_det_next(blocks, prev, cur) else {
                break;
            };
            prev = cur;
            cur = next;
        }
    }

    if !trap_cycles.is_empty() {
        return Err(format!(
            "DXC miscompilation guard: detected {} unconditional constant-phi/CFG infinite trap loop(s) in {}: {}",
            trap_cycles.len(),
            fn_name,
            trap_cycles.join("; ")
        ));
    }
    Ok(())
}

/// Verifies that the disassembled DXIL contains no reachable unconditional infinite trap loop
/// (such as DXC's `LoopUnrollPass`/`StructurizeCFG` constant `phi i1` 2-block ping-pong bug
/// triggered by nested `[unroll]` loops with early `return`).
pub fn verify_no_dxc_phi_trap_loops(disasm: &str) -> std::result::Result<(), String> {
    let mut in_fn = false;
    let mut fn_name = String::new();
    let mut entry_label = String::new();
    let mut cur_label = String::new();
    let mut blocks: FxHashMap<String, CfgBlock> = FxHashMap::default();

    for line in disasm.lines() {
        let trimmed = line.trim();
        if !in_fn {
            if trimmed.starts_with("define ") && trimmed.ends_with('{') {
                in_fn = true;
                fn_name = trimmed
                    .split('@')
                    .nth(1)
                    .and_then(|s| s.split('(').next())
                    .map(|s| format!("@{s}"))
                    .unwrap_or_else(|| "@unknown".to_string());
                entry_label = "0".to_string();
                cur_label = "0".to_string();
                blocks.clear();
                blocks.insert("0".to_string(), CfgBlock::default());
            }
            continue;
        }

        if trimmed == "}" {
            check_function_cfg(&fn_name, &entry_label, &blocks)?;
            in_fn = false;
            blocks.clear();
            continue;
        }

        if let Some(lbl) = parse_block_header_label(line) {
            // If entry block "0" had no instructions yet and the first line of the function
            // was an explicit named label (e.g. `entry:`), adopt it as the real entry block.
            if blocks.len() == 1
                && cur_label == "0"
                && blocks
                    .get("0")
                    .is_some_and(|b| matches!(b.term, CfgTerm::Other) && b.phi_i1.is_empty())
            {
                blocks.remove("0");
                entry_label = lbl.clone();
            }
            cur_label = lbl.clone();
            blocks.entry(lbl).or_default();
            continue;
        }

        if trimmed.is_empty() || trimmed.starts_with(';') {
            continue;
        }

        let blk = blocks.entry(cur_label.clone()).or_default();
        if let Some((lhs, incoming)) = parse_phi_i1(trimmed) {
            blk.phi_i1.insert(lhs, incoming);
        } else if let Some((lhs, rhs)) = parse_xor_not_i1(trimmed) {
            blk.not_i1.insert(lhs, rhs);
        } else if let Some(term) = parse_branch_term(trimmed) {
            blk.term = term;
        }
    }

    Ok(())
}

/// Verifies that EVERY Mesh Shader using `packShift = drawFlags >> 29` (`lshr i32 ..., 29`)
/// OR indirect meshlet dispatch (`@dx.op.bufferLoad.*`) before `SetMeshOutputCounts` satisfies
/// all NVIDIA Ada (`nvwgf2umx.dll`, drivers 560.94 & 621.47) correctness invariants (zero
/// exemptions across all 207/207 clean-room MS keys in both W64 and W32):
///
/// Proven by controlled RTX 4060 Ti runs (R1–R17, F1–F17):
///   - Factor A: Without pre-SMOC `groupshared` (`addrspace(3)`) + `dx.op.barrier`
///     (`GroupMemoryBarrierWithGroupSync()`) broadcast, `nvwgf2umx.dll` diverges dispatch state
///     across the 4 Wave32 warps of the 128-thread workgroup (v0.1.8/F2/F5A/F7A/F7B/F8/F9/F10:
///     ~430 stretched-triangle explosions/run).
///   - Factor B: Even with `groupshared` + barrier, an interleaved multi-diamond `packShift` CFG
///     before the lane-0 store corrupts `gtid == 0` itself (F11: 18 intact prop teleportations/run).
///   - Factor C: Leaving `packShift != 0u` barrier-free with a conditional barrier inside
///     `if (packShift == 0u)` and pre-SMOC `WaveReadLaneFirst` leaves a residual ~1-in-3-run
///     explosion (F12C: 4 frames, F13C: 6 frames; F15 unconditional barrier + packed LDS + 0
///     pre-SMOC `WaveReadLaneFirst` achieved 0/5 across 3,973 frames).
///   - Factor D: Non-`packShift` indirect MS shaders (`TD_MODE == 0` standard, `TD_MODE == 2`
///     SLOD, `terrain_lod`, `CSM`) using barrier-free per-lane `WaveReadLaneFirst(indBuf.Load)`
///     still hit residual 1-frame explosions (F16_b f0431 vs Pure Oracle 0/10 across 9,116 frames);
///     lane-0 decode + 16–20B `groupshared` + unconditional barrier + 0 pre-SMOC `WaveReadLaneFirst`
///     unifies all 207/207 MS keys while cutting indirect loads 4x–128x and lowering SGPR on RDNA 4.
///
///   - Factor E (F18): `packShift`-capable MS shaders emit vertices & indices from a single
///     tight post-SMOC block each (`svo_bbs <= 1`, `ei_bbs <= 1`, `ret_count <= 1`) after a late
///     `SetMeshOutputCounts` at shader end (eliminates scattered-export divergence AND AMD RDNA 4
///     16–20 KB LDS vertex-output spill).
///   - Factor F (F19): Even with Factors A–E satisfied, populating large per-instance `groupshared`
///     context structs (`gs_treeCtx`/`gs_trunkCtx`/`gs_instCtx`, 40–60 LDS globals / 59–89 stores)
///     with lane-0 texture fetches (`SampleLevel`/`GatherRed`/`GetDimensions`) and
///     `NonUniformResourceIndex` waterfall loops BEFORE the pre-SMOC `GroupMemoryBarrierWithGroupSync()`
///     caused ~16% single-frame explosions on RTX 4060 Ti (F18 2/15, `f18_nvf_ctx` 1/1 on run 0).
///     Removing pre-barrier `gs_*Ctx` so only compact dispatch decode (`bufferLoad`, `<= 16` LDS
///     stores, 0 texture ops, 0 `NonUniformResourceIndex`) runs before the barrier achieved `0/20`
///     (15,197 frames) on RTX 4060 Ti while cutting RDNA 4 ISA by 22%–38% and VGPRs by 37–65.
///
/// Enforced static DXIL properties for any MS with `packShift` branch or indirect `bufferLoad`
/// before `SetMeshOutputCounts`:
///   1. `pre_smoc_gs_stores >= 1` and `pre_smoc_barriers >= 1` (Factor A).
///   2. If `pre_smoc_ps_brs > 0`: `pre_barrier_ps_brs <= 1` (Factor B).
///   3. CFG reachability proof: ZERO barrier-free paths from entry to `SetMeshOutputCounts`
///      (unconditional pre-SMOC `dx.op.barrier` post-dominates all dispatch paths, Factors C+D).
///   4. `pre_smoc_wave_read_first == 0` (uniform counts broadcast via LDS, zero Wave32 cross-warp
///      `WaveReadLaneFirst` divergence before `SetMeshOutputCounts`, Factors C+D).
///   5. If `pre_smoc_ps_brs > 0`: `svo_bbs <= 1`, `ei_bbs <= 1`, `ret_count <= 1` (Factor E).
///   6. Pre-barrier work must stay compact dispatch-only: `pre_barrier_tex_ops == 0`,
///      `pre_barrier_nu_handles == 0`, and `pre_barrier_gs_stores <= 24` (Factor F).
pub fn verify_no_interleaved_packshift_ms_cfg(disasm: &str) -> std::result::Result<(), String> {
    if !disasm.contains("dx.op.setMeshOutputCounts") {
        return Ok(());
    }

    #[derive(Default)]
    struct MsBlock {
        succs: Vec<String>,
        has_barrier: bool,
        has_smoc_before_barrier: bool,
    }

    let mut in_fn = false;
    let mut fn_name = String::new();
    let mut entry_label = String::new();
    let mut cur_label = String::new();
    let mut blocks: FxHashMap<String, MsBlock> = FxHashMap::default();
    let mut shift29_vars: FxHashSet<String> = FxHashSet::default();
    let mut pred_vars: FxHashSet<String> = FxHashSet::default();
    let mut seen_smoc = false;
    let mut seen_barrier = false;
    let mut pre_smoc_ps_brs: usize = 0;
    let mut pre_barrier_ps_brs: usize = 0;
    let mut pre_smoc_ind_loads: usize = 0;
    let mut pre_smoc_barriers: usize = 0;
    let mut pre_smoc_gs_stores: usize = 0;
    let mut pre_barrier_gs_stores: usize = 0;
    let mut pre_barrier_tex_ops: usize = 0;
    let mut pre_barrier_nu_handles: usize = 0;
    let mut pre_smoc_wave_read_first: usize = 0;
    let mut svo_bbs: FxHashSet<String> = FxHashSet::default();
    let mut ei_bbs: FxHashSet<String> = FxHashSet::default();
    let mut ret_count: usize = 0;

    let finish_fn = |fn_name: &str,
                     entry_label: &str,
                     blocks: &FxHashMap<String, MsBlock>,
                     pre_smoc_ps_brs: usize,
                     pre_barrier_ps_brs: usize,
                     pre_smoc_ind_loads: usize,
                     pre_smoc_barriers: usize,
                     pre_smoc_gs_stores: usize,
                     pre_barrier_gs_stores: usize,
                     pre_barrier_tex_ops: usize,
                     pre_barrier_nu_handles: usize,
                     pre_smoc_wave_read_first: usize,
                     svo_bb_count: usize,
                     ei_bb_count: usize,
                     ret_count: usize|
     -> std::result::Result<(), String> {
        if pre_smoc_ps_brs == 0 && pre_smoc_ind_loads == 0 {
            return Ok(());
        }
        let reason = if pre_smoc_ps_brs > 0 {
            "branches on packShift (lshr i32 ..., 29)"
        } else {
            "performs indirect dx.op.bufferLoad"
        };
        // 1. Factor A: pre-SMOC groupshared + barrier broadcast required.
        if pre_smoc_barriers == 0 || pre_smoc_gs_stores == 0 {
            return Err(format!(
                "NVIDIA MS CFG guard: {} {} before SetMeshOutputCounts without pre-SMOC \
                 groupshared+barrier broadcast (pre_smoc_barriers={}, pre_smoc_gs_stores={}); \
                 decode meshlet dispatch on lane 0 / sub-lanes and broadcast via groupshared + \
                 unconditional GroupMemoryBarrierWithGroupSync() before SetMeshOutputCounts",
                fn_name, reason, pre_smoc_barriers, pre_smoc_gs_stores
            ));
        }
        // 2. Factor B: single top-level packShift branch before the pre-SMOC dispatch barrier.
        //    (Post-barrier packShift branches for unpacking gs_*Sub / reading gs_*Ctx before a
        //    late SetMeshOutputCounts at shader end are safe because dispatch is barrier-isolated.)
        if pre_barrier_ps_brs > 1 {
            return Err(format!(
                "NVIDIA MS CFG guard: {} has interleaved packShift branches before \
                 pre-SMOC barrier (pre_barrier_ps_brs={}, pre_smoc_ps_brs={}); \
                 isolate packShift == 0u under a single top-level draw-uniform branch",
                fn_name, pre_barrier_ps_brs, pre_smoc_ps_brs
            ));
        }
        // 3. Factors C+D (a): CFG reachability proof — ZERO barrier-free paths from entry to SMOC.
        let mut visited: FxHashSet<&str> = FxHashSet::default();
        let mut stack: Vec<&str> = vec![entry_label];
        while let Some(lbl) = stack.pop() {
            if !visited.insert(lbl) {
                continue;
            }
            if let Some(blk) = blocks.get(lbl) {
                if blk.has_smoc_before_barrier {
                    return Err(format!(
                        "NVIDIA MS CFG guard: {} has a barrier-free CFG path from entry %{} to \
                         SetMeshOutputCounts (block %{}); place GroupMemoryBarrierWithGroupSync() \
                         UNCONDITIONALLY before SetMeshOutputCounts across all dispatch paths",
                        fn_name, entry_label, lbl
                    ));
                }
                if !blk.has_barrier {
                    for s in &blk.succs {
                        stack.push(s.as_str());
                    }
                }
            }
        }
        // 4. Factors C+D (b): zero WaveReadLaneFirst before SetMeshOutputCounts (use LDS broadcast).
        if pre_smoc_wave_read_first > 0 {
            return Err(format!(
                "NVIDIA MS CFG guard: {} calls WaveReadLaneFirst {} time(s) before \
                 SetMeshOutputCounts; broadcast uniform dispatch/counts via groupshared + \
                 unconditional GroupMemoryBarrierWithGroupSync() instead",
                fn_name, pre_smoc_wave_read_first
            ));
        }
        // 5. Factor E (F18): packShift-capable MS shaders must emit vertices and indices from a
        //    single tight post-SMOC block each (svoBB <= 1, eiBB <= 1, single ret void), matching
        //    Oracle's end-of-shader SetMeshOutputCounts structure. Prevents both NVIDIA nvwgf2umx
        //    scattered-export / partial-warp early-return divergence AND AMD RDNA 4 16-20 KB LDS
        //    vertex-output spill.
        if pre_smoc_ps_brs > 0 && (svo_bb_count > 1 || ei_bb_count > 1 || ret_count > 1) {
            return Err(format!(
                "NVIDIA MS CFG guard: {} scatters mesh output emits or early returns across \
                 multiple blocks (svo_bbs={}, ei_bbs={}, ret_count={}); stage vertex/primitive \
                 outputs in locals and emit from a single post-SMOC block after a late \
                 SetMeshOutputCounts at shader end",
                fn_name, svo_bb_count, ei_bb_count, ret_count
            ));
        }
        // 6. Factor F (F19): keep pre-barrier work strictly to compact indirect dispatch decode
        //    (bufferLoad + <=24 LDS stores). Ban lane-0 pre-barrier texture fetches,
        //    NonUniformResourceIndex waterfall loops, and large gs_*Ctx LDS structs before the
        //    workgroup dispatch barrier (which triggered ~16% 1-frame explosions on NVIDIA Ada).
        if pre_barrier_tex_ops > 0 || pre_barrier_nu_handles > 0 || pre_barrier_gs_stores > 24 {
            return Err(format!(
                "NVIDIA MS CFG guard: {} performs heavy pre-barrier context work \
                 (pre_barrier_tex_ops={}, pre_barrier_nu_handles={}, pre_barrier_gs_stores={}); \
                 keep pre-barrier LDS broadcast to compact dispatch metadata only (0 texture ops, \
                 0 NonUniformResourceIndex, <= 24 LDS stores) and evaluate instance/wind context \
                 after GroupMemoryBarrierWithGroupSync()",
                fn_name, pre_barrier_tex_ops, pre_barrier_nu_handles, pre_barrier_gs_stores
            ));
        }
        Ok(())
    };

    for line in disasm.lines() {
        let trimmed = line.trim();
        if !in_fn {
            if trimmed.starts_with("define ") && trimmed.ends_with('{') {
                in_fn = true;
                fn_name = trimmed
                    .split('@')
                    .nth(1)
                    .and_then(|s| s.split('(').next())
                    .map(|s| format!("@{s}"))
                    .unwrap_or_else(|| "@unknown".to_string());
                entry_label = "0".to_string();
                cur_label = "0".to_string();
                blocks.clear();
                blocks.insert("0".to_string(), MsBlock::default());
                shift29_vars.clear();
                pred_vars.clear();
                seen_smoc = false;
                seen_barrier = false;
                pre_smoc_ps_brs = 0;
                pre_barrier_ps_brs = 0;
                pre_smoc_ind_loads = 0;
                pre_smoc_barriers = 0;
                pre_smoc_gs_stores = 0;
                pre_barrier_gs_stores = 0;
                pre_barrier_tex_ops = 0;
                pre_barrier_nu_handles = 0;
                pre_smoc_wave_read_first = 0;
                svo_bbs.clear();
                ei_bbs.clear();
                ret_count = 0;
            }
            continue;
        }

        if trimmed == "}" {
            finish_fn(
                &fn_name,
                &entry_label,
                &blocks,
                pre_smoc_ps_brs,
                pre_barrier_ps_brs,
                pre_smoc_ind_loads,
                pre_smoc_barriers,
                pre_smoc_gs_stores,
                pre_barrier_gs_stores,
                pre_barrier_tex_ops,
                pre_barrier_nu_handles,
                pre_smoc_wave_read_first,
                svo_bbs.len(),
                ei_bbs.len(),
                ret_count,
            )?;
            in_fn = false;
            blocks.clear();
            continue;
        }

        if let Some(lbl) = parse_block_header_label(line) {
            if blocks.len() == 1
                && cur_label == "0"
                && blocks.get("0").is_some_and(|b| {
                    b.succs.is_empty() && !b.has_barrier && !b.has_smoc_before_barrier
                })
            {
                blocks.remove("0");
                entry_label = lbl.clone();
            }
            cur_label = lbl.clone();
            blocks.entry(lbl).or_default();
            continue;
        }

        if trimmed.is_empty() || trimmed.starts_with(';') {
            continue;
        }
        let code = trimmed.split(';').next().unwrap_or("").trim();

        if let Some(term) = parse_branch_term(code) {
            let blk = blocks.entry(cur_label.clone()).or_default();
            match term {
                CfgTerm::Uncond(dst) => blk.succs.push(dst),
                CfgTerm::Cond { t_lbl, f_lbl, .. } => {
                    blk.succs.push(t_lbl);
                    blk.succs.push(f_lbl);
                }
                CfgTerm::Other => {}
            }
        }

        if code.contains("@dx.op.setMeshOutputCounts") {
            let blk = blocks.entry(cur_label.clone()).or_default();
            if !blk.has_barrier {
                blk.has_smoc_before_barrier = true;
            }
            seen_smoc = true;
            continue;
        }
        if code.contains("@dx.op.barrier(") {
            let blk = blocks.entry(cur_label.clone()).or_default();
            blk.has_barrier = true;
            seen_barrier = true;
            if !seen_smoc {
                pre_smoc_barriers += 1;
            }
            continue;
        }
        if !seen_smoc && code.contains("@dx.op.bufferLoad.") {
            pre_smoc_ind_loads += 1;
        }
        if !seen_smoc && code.contains("@dx.op.waveReadLaneFirst") {
            pre_smoc_wave_read_first += 1;
        }
        if !seen_smoc && code.starts_with("store ") && code.contains("addrspace(3)") {
            pre_smoc_gs_stores += 1;
        }
        if !seen_barrier {
            if code.starts_with("store ") && code.contains("addrspace(3)") {
                pre_barrier_gs_stores += 1;
            }
            if code.contains("@dx.op.sample")
                || code.contains("@dx.op.textureGather")
                || code.contains("@dx.op.getDimensions")
                || code.contains("@dx.op.textureLoad")
            {
                pre_barrier_tex_ops += 1;
            }
            if code.contains("@dx.op.createHandleFromHeap") && code.contains(", i1 true)") {
                pre_barrier_nu_handles += 1;
            }
        }
        if code.contains("@dx.op.storeVertexOutput") {
            svo_bbs.insert(cur_label.clone());
        }
        if code.contains("@dx.op.emitIndices") {
            ei_bbs.insert(cur_label.clone());
        }
        if code == "ret void" {
            ret_count += 1;
        }

        // Match `%23 = lshr i32 %11, 29`
        if let Some((lhs, rhs)) = code.split_once(" = lshr i32 ") {
            let lhs = lhs.trim();
            if lhs.starts_with('%') {
                if let Some((_, shamt)) = rhs.split_once(',') {
                    if shamt.trim() == "29" {
                        shift29_vars.insert(lhs.to_string());
                    }
                }
            }
        }

        // Match `%24 = icmp eq i32 %23, 0` or `%24 = icmp ne i32 %23, 0`
        if let Some((lhs, rhs)) = code.split_once(" = icmp ") {
            let lhs = lhs.trim();
            if lhs.starts_with('%') {
                let mut parts = rhs.split_whitespace();
                let pred_kind = parts.next().unwrap_or("");
                let ty = parts.next().unwrap_or("");
                if matches!(pred_kind, "eq" | "ne") && ty == "i32" {
                    let rest: String = parts.collect::<Vec<_>>().join(" ");
                    if let Some((a, b)) = rest.split_once(',') {
                        let a = a.trim();
                        let b = b.trim();
                        if (shift29_vars.contains(a) && b == "0")
                            || (shift29_vars.contains(b) && a == "0")
                        {
                            pred_vars.insert(lhs.to_string());
                        }
                    }
                }
            }
        }

        // Match `br i1 %24, label %..., label %...`
        if let Some(rest) = code.strip_prefix("br i1 ") {
            if let Some((cond, _)) = rest.split_once(',') {
                let cond = cond.trim();
                if pred_vars.contains(cond) {
                    if !seen_smoc {
                        pre_smoc_ps_brs += 1;
                    }
                    if !seen_barrier {
                        pre_barrier_ps_brs += 1;
                    }
                }
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_exact_dxc_pppc_two_block_phi_trap_loop() {
        // Exact DXIL IR fragment miscompiled by DXC from cs_shadow_render_tiled_cascades.hlsl
        // (nested [unroll] + early return in test_pppc_interior -> test_portal_volume).
        let miscompiled_ir = r#"
define void @main() {
  br label %1303

; <label>:1303                                    ; preds = %0
  br label %1304

; <label>:1304                                    ; preds = %1320, %1303
  %1305 = phi i1 [ true, %1320 ], [ false, %1303 ]
  br i1 %1305, label %1320, label %1306

; <label>:1306                                    ; preds = %1304
  %1319 = fcmp fast olt float 0.000000e+00, 0.000000e+00
  br label %1320

; <label>:1320                                    ; preds = %1306, %1304
  %1321 = phi i1 [ false, %1304 ], [ %1319, %1306 ]
  br i1 %1321, label %4393, label %1304

; <label>:4393                                    ; preds = %1320
  ret void
}
"#;
        let err = verify_no_dxc_phi_trap_loops(miscompiled_ir)
            .expect_err("must reject 2-block constant phi i1 trap loop");
        assert!(
            err.contains("%1304 -> %1320 -> %1304"),
            "unexpected diagnostic: {err}"
        );
    }

    #[test]
    fn rejects_inverted_xor_phi_trap_loop() {
        let ir = r#"
define void @main() {
entry:
  br label %a

a:
  %p = phi i1 [ false, %b ], [ true, %entry ]
  %inv = xor i1 %p, true
  br i1 %inv, label %b, label %work

work:
  %cmp = icmp eq i32 0, 1
  br label %b

b:
  %q = phi i1 [ false, %a ], [ %cmp, %work ]
  br i1 %q, label %exit, label %a

exit:
  ret void
}
"#;
        let err = verify_no_dxc_phi_trap_loops(ir)
            .expect_err("must reject inverted xor+phi trap loop");
        assert!(err.contains("%a -> %b -> %a"), "unexpected diagnostic: {err}");
    }

    #[test]
    fn accepts_clean_unrolled_and_runtime_bounded_loops() {
        let clean_ir = r#"
define void @main() {
  br label %10

; <label>:10                                      ; preds = %0
  %11 = fcmp fast olt float 1.000000e+00, 0.000000e+00
  br i1 %11, label %30, label %20

; <label>:20                                      ; preds = %10, %20
  %21 = phi i32 [ 0, %10 ], [ %22, %20 ]
  %22 = add nuw nsw i32 %21, 1
  %23 = icmp ult i32 %22, 4
  br i1 %23, label %20, label %30

; <label>:30                                      ; preds = %20, %10
  ret void
}
"#;
        verify_no_dxc_phi_trap_loops(clean_ir)
            .expect("valid straight-line + runtime-bounded loop must pass");
    }

    #[test]
    fn rejects_packshift_ms_without_pre_smoc_groupshared_and_barrier() {
        // Rejects v0.1.8, F5A, F6, F7A/F7B, F8, F9 (no barrier/groupshared), F10 (barrier without
        // groupshared), AND legacy post-SMOC-only ms_prop_foliage_deferred.
        let no_barrier_ir = r#"
define void @MS_VS_TransformD() {
  %28 = lshr i32 %11, 29
  %29 = icmp eq i32 %28, 0
  br i1 %29, label %32, label %113
; <label>:32
  %73 = call %dx.types.ResRet.f32 @dx.op.bufferLoad.f32(i32 68, %dx.types.Handle %72, i32 %65, i32 undef)
  br label %200
; <label>:113
  %160 = call %dx.types.ResRet.f32 @dx.op.bufferLoad.f32(i32 68, %dx.types.Handle %159, i32 %152, i32 undef)
  br label %200
; <label>:200
  call void @dx.op.setMeshOutputCounts(i32 168, i32 %201, i32 %202)
  ret void
}
"#;
        let err = verify_no_interleaved_packshift_ms_cfg(no_barrier_ir)
            .expect_err("must reject packShift MS without pre-SMOC groupshared+barrier");
        assert!(err.contains("pre-SMOC groupshared+barrier"), "unexpected diagnostic: {err}");

        let barrier_only_f10_ir = r#"
define void @MS_VS_TransformD() {
  %28 = lshr i32 %11, 29
  %29 = icmp eq i32 %28, 0
  br i1 %29, label %32, label %113
; <label>:32
  %73 = call %dx.types.ResRet.f32 @dx.op.bufferLoad.f32(i32 68, %dx.types.Handle %72, i32 %65, i32 undef)
  br label %200
; <label>:113
  br label %200
; <label>:200
  call void @dx.op.barrier(i32 80, i32 9)
  call void @dx.op.setMeshOutputCounts(i32 168, i32 %201, i32 %202)
  ret void
}
"#;
        let err_f10 = verify_no_interleaved_packshift_ms_cfg(barrier_only_f10_ir)
            .expect_err("must reject F10 barrier without groupshared store");
        assert!(err_f10.contains("pre_smoc_gs_stores=0"), "unexpected diagnostic: {err_f10}");

        let post_smoc_foliage_ir = r#"
@gs_instCtx = addrspace(3) global i32 undef, align 4
define void @MS_VS_PropFoliageDeferred() {
  %23 = lshr i32 %11, 29
  %24 = icmp eq i32 %23, 0
  br i1 %24, label %37, label %25
; <label>:25
  br label %37
; <label>:37
  %94 = call %dx.types.ResRet.f32 @dx.op.bufferLoad.f32(i32 68, %dx.types.Handle %93, i32 %88, i32 undef)
  call void @dx.op.setMeshOutputCounts(i32 168, i32 %158, i32 %159)
  store i32 %160, i32 addrspace(3)* @gs_instCtx, align 4
  call void @dx.op.barrier(i32 80, i32 9)
  ret void
}
"#;
        let err_fol = verify_no_interleaved_packshift_ms_cfg(post_smoc_foliage_ir)
            .expect_err("must reject legacy post-SMOC-only barrier in ms_prop_foliage_deferred");
        assert!(err_fol.contains("pre_smoc_barriers=0"), "unexpected diagnostic: {err_fol}");
    }

    #[test]
    fn rejects_interleaved_packshift_even_with_pre_smoc_groupshared_barrier() {
        // Rejects BOTH F11 (4-store dispatch broadcast) AND legacy nv_foliage tree_wind/trunk_wind
        // (65-store gs_treeCtx with interleaved packShift CFG before lane-0 store).
        let f11_ir = r#"
@gs_disp_u = addrspace(3) global i32 undef, align 4
define void @MS_VS_TransformD() {
  %23 = lshr i32 %11, 29
  %24 = icmp eq i32 %23, 0
  br i1 %24, label %37, label %25
; <label>:25
  br label %37
; <label>:37
  %94 = call %dx.types.ResRet.f32 @dx.op.bufferLoad.f32(i32 68, %dx.types.Handle %93, i32 %88, i32 undef)
  br i1 %24, label %152, label %139
; <label>:139
  br label %152
; <label>:152
  store i32 %95, i32 addrspace(3)* @gs_disp_u, align 4
  call void @dx.op.barrier(i32 80, i32 9)
  call void @dx.op.setMeshOutputCounts(i32 168, i32 %158, i32 %159)
  ret void
}
"#;
        let err = verify_no_interleaved_packshift_ms_cfg(f11_ir)
            .expect_err("must reject interleaved packShift before pre-SMOC groupshared barrier");
        assert!(err.contains("interleaved packShift branches"), "unexpected diagnostic: {err}");
    }

    #[test]
    fn rejects_conditional_barrier_and_pre_smoc_wave_read_first() {
        // Exact F12/F13 pattern: barrier only inside packShift == 0u branch, packShift != 0u
        // reaches SetMeshOutputCounts without crossing dx.op.barrier -> MUST BE REJECTED!
        let f12_conditional_barrier_ir = r#"
@gs_td_disp_u.0 = addrspace(3) global i32 undef, align 4
define void @MS_VS_TransformD() {
  %28 = lshr i32 %11, 29
  %29 = icmp eq i32 %28, 0
  br i1 %29, label %30, label %117
; <label>:30
  %73 = call %dx.types.ResRet.f32 @dx.op.bufferLoad.f32(i32 68, %dx.types.Handle %72, i32 %65, i32 undef)
  store i32 %88, i32 addrspace(3)* @gs_td_disp_u.0, align 4
  call void @dx.op.barrier(i32 80, i32 9)
  %111 = load i32, i32 addrspace(3)* @gs_td_disp_u.0, align 4
  br label %200
; <label>:117
  %160 = call %dx.types.ResRet.f32 @dx.op.bufferLoad.f32(i32 68, %dx.types.Handle %159, i32 %152, i32 undef)
  br label %200
; <label>:200
  call void @dx.op.setMeshOutputCounts(i32 168, i32 %201, i32 %202)
  ret void
}
"#;
        let err = verify_no_interleaved_packshift_ms_cfg(f12_conditional_barrier_ir)
            .expect_err("must reject F12/F13 conditional barrier with barrier-free packShift != 0u path");
        assert!(err.contains("barrier-free CFG path"), "unexpected diagnostic: {err}");

        // Rejects pre-SMOC WaveReadLaneFirst even when barrier is unconditional.
        let pre_smoc_wrlf_ir = r#"
@gs_td_hdr.0 = addrspace(3) global i32 undef, align 4
define void @MS_VS_TransformD() {
  %28 = lshr i32 %11, 29
  %29 = icmp eq i32 %28, 0
  br i1 %29, label %30, label %117
; <label>:30
  store i32 %88, i32 addrspace(3)* @gs_td_hdr.0, align 4
  br label %200
; <label>:117
  store i32 %160, i32 addrspace(3)* @gs_td_hdr.0, align 4
  br label %200
; <label>:200
  call void @dx.op.barrier(i32 80, i32 9)
  %205 = call i32 @dx.op.waveReadLaneFirst.i32(i32 118, i32 %201)
  call void @dx.op.setMeshOutputCounts(i32 168, i32 %205, i32 %202)
  ret void
}
"#;
        let err_wrlf = verify_no_interleaved_packshift_ms_cfg(pre_smoc_wrlf_ir)
            .expect_err("must reject pre-SMOC WaveReadLaneFirst in packShift MS");
        assert!(err_wrlf.contains("WaveReadLaneFirst"), "unexpected diagnostic: {err_wrlf}");
    }

    #[test]
    fn rejects_non_packshift_indirect_ms_without_lds_barrier_or_with_wrlf() {
        // Rejects legacy v0.1.8/F16 Mode 0 (standard), Mode 2 (SLOD), terrain_lod, and CSM MS
        // that performed indirect indBuf.Load + WaveReadLaneFirst without lane-0 LDS + barrier.
        let legacy_mode0_ir = r#"
define void @MS_VS_TransformD() {
  %12 = call %dx.types.ResRet.f32 @dx.op.bufferLoad.f32(i32 68, %dx.types.Handle %11, i32 %10, i32 undef)
  %13 = call i32 @dx.op.waveReadLaneFirst.i32(i32 118, i32 %14)
  call void @dx.op.setMeshOutputCounts(i32 168, i32 %15, i32 %16)
  ret void
}
"#;
        let err = verify_no_interleaved_packshift_ms_cfg(legacy_mode0_ir)
            .expect_err("must reject non-packShift indirect MS without pre-SMOC LDS+barrier");
        assert!(err.contains("indirect dx.op.bufferLoad"), "unexpected diagnostic: {err}");

        // Rejects non-packShift indirect MS that has LDS+barrier but still calls pre-SMOC WaveReadLaneFirst.
        let ind_wrlf_ir = r#"
@gs_td_simple.0 = addrspace(3) global i32 undef, align 4
define void @MS_VS_TransformD() {
  %12 = call %dx.types.ResRet.f32 @dx.op.bufferLoad.f32(i32 68, %dx.types.Handle %11, i32 %10, i32 undef)
  store i32 %14, i32 addrspace(3)* @gs_td_simple.0, align 4
  call void @dx.op.barrier(i32 80, i32 9)
  %15 = call i32 @dx.op.waveReadLaneFirst.i32(i32 118, i32 %14)
  call void @dx.op.setMeshOutputCounts(i32 168, i32 %15, i32 %16)
  ret void
}
"#;
        let err_wrlf = verify_no_interleaved_packshift_ms_cfg(ind_wrlf_ir)
            .expect_err("must reject pre-SMOC WaveReadLaneFirst in non-packShift indirect MS");
        assert!(err_wrlf.contains("WaveReadLaneFirst"), "unexpected diagnostic: {err_wrlf}");
    }

    #[test]
    fn accepts_unconditional_pre_smoc_barrier_for_packshift_and_indirect_ms() {
        // Matches F15/F16/F17 packShift MS: single top-level packShift == 0u branch, both
        // packShift == 0u and packShift != 0u write groupshared before ONE unconditional
        // GroupMemoryBarrierWithGroupSync(), zero pre-SMOC WaveReadLaneFirst.
        let f15_ir = r#"
@gs_td_hdr.0 = addrspace(3) global i32 undef, align 4
define void @MS_VS_TransformD() {
  %28 = lshr i32 %11, 29
  %29 = icmp eq i32 %28, 0
  br i1 %29, label %30, label %117
; <label>:30
  %73 = call %dx.types.ResRet.f32 @dx.op.bufferLoad.f32(i32 68, %dx.types.Handle %72, i32 %65, i32 undef)
  store i32 %88, i32 addrspace(3)* @gs_td_hdr.0, align 4
  br label %200
; <label>:117
  %160 = call %dx.types.ResRet.f32 @dx.op.bufferLoad.f32(i32 68, %dx.types.Handle %159, i32 %152, i32 undef)
  store i32 %161, i32 addrspace(3)* @gs_td_hdr.0, align 4
  br label %200
; <label>:200
  call void @dx.op.barrier(i32 80, i32 9)
  %201 = load i32, i32 addrspace(3)* @gs_td_hdr.0, align 4
  call void @dx.op.setMeshOutputCounts(i32 168, i32 %201, i32 %202)
  ret void
}
"#;
        verify_no_interleaved_packshift_ms_cfg(f15_ir)
            .expect("F15/F16/F17 packShift MS with unconditional pre-SMOC barrier must pass");

        // Matches F17 non-packShift indirect MS (Mode 0, Mode 2, terrain_lod, CSM).
        let f17_simple_ir = r#"
@gs_csm_simple.0 = addrspace(3) global i32 undef, align 4
define void @MS_VS_CascadeShadows_draw() {
  %5 = icmp eq i32 %4, 0
  br i1 %5, label %6, label %20
; <label>:6
  %12 = call %dx.types.ResRet.f32 @dx.op.bufferLoad.f32(i32 68, %dx.types.Handle %11, i32 %10, i32 undef)
  store i32 %14, i32 addrspace(3)* @gs_csm_simple.0, align 4
  br label %20
; <label>:20
  call void @dx.op.barrier(i32 80, i32 9)
  %21 = load i32, i32 addrspace(3)* @gs_csm_simple.0, align 4
  call void @dx.op.setMeshOutputCounts(i32 168, i32 %21, i32 %22)
  ret void
}
"#;
        verify_no_interleaved_packshift_ms_cfg(f17_simple_ir)
            .expect("F17 non-packShift indirect MS with lane-0 LDS + unconditional barrier must pass");

        // Trivial direct MS with neither packShift nor indirect bufferLoad.
        let trivial_direct_ir = r#"
define void @MS_VS_SimpleDirect() {
  call void @dx.op.setMeshOutputCounts(i32 168, i32 %10, i32 %11)
  ret void
}
"#;
        verify_no_interleaved_packshift_ms_cfg(trivial_direct_ir)
            .expect("trivial MS without packShift or indirect bufferLoad must pass");
    }

    #[test]
    fn rejects_scattered_post_smoc_emits_and_accepts_f18_late_smoc() {
        // Exact F17 nv_foliage failure pattern: early SMOC + scattered storeVertexOutput across
        // multiple BBs (caused 1/9 single-frame explosions on RTX 4060 Ti + 19.5 KB LDS spill on RDNA 4).
        let f17_scattered_ir = r#"
@gs_treeHdr.0 = addrspace(3) global i32 undef, align 4
define void @MS_VS_TreeWindDeferred() {
  %28 = lshr i32 %11, 29
  %29 = icmp eq i32 %28, 0
  br i1 %29, label %30, label %40
; <label>:30
  store i32 %31, i32 addrspace(3)* @gs_treeHdr.0, align 4
  br label %50
; <label>:40
  store i32 %41, i32 addrspace(3)* @gs_treeHdr.0, align 4
  br label %50
; <label>:50
  call void @dx.op.barrier(i32 80, i32 9)
  call void @dx.op.setMeshOutputCounts(i32 168, i32 %51, i32 %52)
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 0, float %53, i32 %1)
  br i1 %54, label %60, label %70
; <label>:60
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 1, i32 0, i8 0, float %61, i32 %1)
  br label %70
; <label>:70
  ret void
}
"#;
        let err = verify_no_interleaved_packshift_ms_cfg(f17_scattered_ir)
            .expect_err("must reject packShift MS scattering storeVertexOutput across multiple BBs");
        assert!(err.contains("svo_bbs=2"), "unexpected diagnostic: {err}");

        // F18 late-SMOC pattern: post-barrier packShift unpack before late SMOC + 1 svoBB + 1 eiBB + 1 ret.
        let f18_late_smoc_ir = r#"
@gs_treeHdr.0 = addrspace(3) global i32 undef, align 4
define void @MS_VS_TreeWindDeferred() {
  %28 = lshr i32 %11, 29
  %29 = icmp eq i32 %28, 0
  br i1 %29, label %30, label %40
; <label>:30
  store i32 %31, i32 addrspace(3)* @gs_treeHdr.0, align 4
  br label %50
; <label>:40
  store i32 %41, i32 addrspace(3)* @gs_treeHdr.0, align 4
  br label %50
; <label>:50
  call void @dx.op.barrier(i32 80, i32 9)
  br i1 %29, label %55, label %56
; <label>:55
  br label %60
; <label>:56
  br label %60
; <label>:60
  call void @dx.op.setMeshOutputCounts(i32 168, i32 %61, i32 %62)
  br i1 %63, label %64, label %65
; <label>:64
  call void @dx.op.emitIndices(i32 169, i32 %1, i32 0, i32 1, i32 2)
  br label %65
; <label>:65
  br i1 %66, label %67, label %68
; <label>:67
  call void @dx.op.storeVertexOutput.f32(i32 171, i32 0, i32 0, i8 0, float %69, i32 %1)
  br label %68
; <label>:68
  ret void
}
"#;
        verify_no_interleaved_packshift_ms_cfg(f18_late_smoc_ir)
            .expect("F18 late-SMOC single-svoBB single-eiBB packShift MS must pass");
    }

    #[test]
    fn rejects_pre_barrier_texture_nonuniform_or_heavy_ctx_lds_f19() {
        // Exact F18 nv_foliage failure pattern (gs_treeCtx/gs_trunkCtx/gs_instCtx):
        // lane-0 texture SampleLevel/GatherRed or NonUniformResourceIndex before the pre-SMOC
        // barrier triggered 2/15 in F18 full and 1/1 on run 0 in f18_nvf_ctx on RTX 4060 Ti.
        let pre_bar_tex_ir = r#"
@gs_treeHdr.0 = addrspace(3) global i32 undef, align 4
define void @MS_VS_TreeWindDeferred() {
  %28 = lshr i32 %11, 29
  %29 = icmp eq i32 %28, 0
  br i1 %29, label %30, label %40
; <label>:30
  %31 = call %dx.types.ResRet.f32 @dx.op.sampleLevel.f32(i32 62, %dx.types.Handle %1, %dx.types.Handle %2, float 0.0, float 0.0, float undef, float undef, i32 0, i32 0, i32 undef, float 0.0)
  store i32 %32, i32 addrspace(3)* @gs_treeHdr.0, align 4
  br label %50
; <label>:40
  store i32 %41, i32 addrspace(3)* @gs_treeHdr.0, align 4
  br label %50
; <label>:50
  call void @dx.op.barrier(i32 80, i32 9)
  call void @dx.op.setMeshOutputCounts(i32 168, i32 %51, i32 %52)
  ret void
}
"#;
        let err_tex = verify_no_interleaved_packshift_ms_cfg(pre_bar_tex_ir)
            .expect_err("must reject pre-barrier texture SampleLevel in MS");
        assert!(
            err_tex.contains("pre_barrier_tex_ops=1"),
            "unexpected diagnostic: {err_tex}"
        );

        let pre_bar_nu_ir = r#"
@gs_treeHdr.0 = addrspace(3) global i32 undef, align 4
define void @MS_VS_TreeWindDeferred() {
  %28 = lshr i32 %11, 29
  %29 = icmp eq i32 %28, 0
  br i1 %29, label %30, label %40
; <label>:30
  %31 = call %dx.types.Handle @dx.op.createHandleFromHeap(i32 218, i32 %10, i1 false, i1 true)
  store i32 %32, i32 addrspace(3)* @gs_treeHdr.0, align 4
  br label %50
; <label>:40
  store i32 %41, i32 addrspace(3)* @gs_treeHdr.0, align 4
  br label %50
; <label>:50
  call void @dx.op.barrier(i32 80, i32 9)
  call void @dx.op.setMeshOutputCounts(i32 168, i32 %51, i32 %52)
  ret void
}
"#;
        let err_nu = verify_no_interleaved_packshift_ms_cfg(pre_bar_nu_ir)
            .expect_err("must reject pre-barrier NonUniformResourceIndex in MS");
        assert!(
            err_nu.contains("pre_barrier_nu_handles=1"),
            "unexpected diagnostic: {err_nu}"
        );

        let mut heavy_lds_ir = String::from(
            "@gs_treeCtx = addrspace(3) global i32 undef, align 4\n\
             define void @MS_VS_TreeWindDeferred() {\n\
             \x20 %28 = lshr i32 %11, 29\n\
             \x20 %29 = icmp eq i32 %28, 0\n\
             \x20 br i1 %29, label %30, label %40\n\
             ; <label>:30\n",
        );
        for _ in 0..25 {
            heavy_lds_ir.push_str("  store i32 %32, i32 addrspace(3)* @gs_treeCtx, align 4\n");
        }
        heavy_lds_ir.push_str(
            "  br label %50\n\
             ; <label>:40\n\
             \x20 store i32 %41, i32 addrspace(3)* @gs_treeCtx, align 4\n\
             \x20 br label %50\n\
             ; <label>:50\n\
             \x20 call void @dx.op.barrier(i32 80, i32 9)\n\
             \x20 call void @dx.op.setMeshOutputCounts(i32 168, i32 %51, i32 %52)\n\
             \x20 ret void\n\
             }\n",
        );
        let err_lds = verify_no_interleaved_packshift_ms_cfg(&heavy_lds_ir)
            .expect_err("must reject >24 pre-barrier groupshared stores in MS");
        assert!(
            err_lds.contains("pre_barrier_gs_stores=26"),
            "unexpected diagnostic: {err_lds}"
        );
    }
}
