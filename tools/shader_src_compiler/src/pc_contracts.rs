use crate::g6dx::{ENTRY_FLAG_FOLD_1D_X4, G6dxOracleMeta};
use crate::manifest::{ShaderEntry, WavePolicy};
use anyhow::{Result, bail, ensure};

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

    Ok(())
}
