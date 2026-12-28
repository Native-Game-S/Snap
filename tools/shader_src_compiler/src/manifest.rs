use anyhow::{Context, Result, anyhow, bail, ensure};
use std::collections::BTreeMap;
use std::path::Path;

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct Manifest {
    pub schema_version: u32,
    pub compiler: CompilerConfig,
    pub families: BTreeMap<String, FamilyConfig>,
    pub shaders: Vec<ShaderEntry>,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct CompilerConfig {
    pub preferred_dxc_version: String,
    pub extra_include_dirs: Vec<String>,
    pub default_flags: Vec<String>,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct FamilyConfig {
    pub enabled: bool,
    pub tier: String,
    pub owner_subsystem: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StaticSamplersSpec {
    InheritOracle,
    None,
    ExplicitHex(Vec<[u8; 40]>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WavePolicy {
    AutoWave64_32,
    Wave64ExplicitW32Agnostic,
    Wave64Only,
    Wave32Only,
    NoWaveDefine,
}

#[derive(Debug, Clone)]
pub struct FlagsOverride {
    pub fold_1d_x4: bool,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct ShaderEntry {
    pub key: [u8; 16],
    pub key_hex: String,
    pub name: String,
    pub family: String,
    pub enabled: bool,
    pub source: String,
    pub entry: String,
    pub stage: u8,
    pub stage_str: String,
    pub profile: String,
    pub defines: Vec<String>,
    pub extra_flags: Vec<String>,
    pub user_data_dwords: u16,
    pub root_cbvs: Vec<u8>,
    pub root_srvs: Vec<u8>,
    pub root_uavs: Vec<u8>,
    pub static_samplers: StaticSamplersSpec,
    pub flags_override: FlagsOverride,
    pub pc_semantic_contract: String,
    pub wave_policy: WavePolicy,
    pub verify_gate: Option<String>,
    pub verify_report: Option<String>,
}

pub fn parse_hex16(s: &str) -> Result<[u8; 16]> {
    let clean = s.trim();
    ensure!(
        clean.len() == 32,
        "shader key must be 32 hex chars, got {:?} (len {})",
        clean,
        clean.len()
    );
    let mut out = [0u8; 16];
    for i in 0..16 {
        out[i] = u8::from_str_radix(&clean[i * 2..i * 2 + 2], 16)
            .with_context(|| format!("invalid hex in shader key {:?}", clean))?;
    }
    Ok(out)
}

pub fn format_hex16(key: &[u8; 16]) -> String {
    let mut s = String::with_capacity(32);
    for b in key {
        use std::fmt::Write;
        let _ = write!(&mut s, "{:02x}", b);
    }
    s
}

pub fn parse_stage(s: &str) -> Result<u8> {
    match s.trim().to_ascii_uppercase().as_str() {
        "VS" => Ok(0),
        "PS" => Ok(1),
        "CS" => Ok(2),
        "MS" => Ok(3),
        "GS" => Ok(4),
        other => bail!("unsupported shader stage {:?}", other),
    }
}

#[derive(Debug, Clone)]
enum TomlVal {
    Str(String),
    Int(i64),
    Bool(bool),
    Array(Vec<TomlVal>),
    InlineTable(BTreeMap<String, TomlVal>),
}

impl TomlVal {
    fn as_str(&self) -> Result<&str> {
        match self {
            TomlVal::Str(s) => Ok(s),
            _ => bail!("expected string, got {:?}", self),
        }
    }
    fn as_int(&self) -> Result<i64> {
        match self {
            TomlVal::Int(i) => Ok(*i),
            _ => bail!("expected integer, got {:?}", self),
        }
    }
    fn as_bool(&self) -> Result<bool> {
        match self {
            TomlVal::Bool(b) => Ok(*b),
            _ => bail!("expected bool, got {:?}", self),
        }
    }
    fn as_str_array(&self) -> Result<Vec<String>> {
        match self {
            TomlVal::Array(a) => a.iter().map(|v| Ok(v.as_str()?.to_string())).collect(),
            _ => bail!("expected string array, got {:?}", self),
        }
    }
    fn as_u8_array(&self) -> Result<Vec<u8>> {
        match self {
            TomlVal::Array(a) => a
                .iter()
                .map(|v| {
                    let i = v.as_int()?;
                    u8::try_from(i).map_err(|_| anyhow!("u8 out of range: {}", i))
                })
                .collect(),
            _ => bail!("expected u8 array, got {:?}", self),
        }
    }
    fn as_inline_table(&self) -> Result<&BTreeMap<String, TomlVal>> {
        match self {
            TomlVal::InlineTable(m) => Ok(m),
            _ => bail!("expected inline table, got {:?}", self),
        }
    }
}

struct Scanner<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Scanner<'a> {
    fn new(s: &'a str) -> Self {
        Self { bytes: s.as_bytes(), pos: 0 }
    }
    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() && matches!(self.bytes[self.pos], b' ' | b'\t' | b'\r' | b'\n') {
            self.pos += 1;
        }
    }
    fn skip_ws_and_comments(&mut self) {
        loop {
            self.skip_ws();
            if self.pos < self.bytes.len() && self.bytes[self.pos] == b'#' {
                while self.pos < self.bytes.len() && self.bytes[self.pos] != b'\n' {
                    self.pos += 1;
                }
            } else {
                break;
            }
        }
    }
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }
    fn parse_string(&mut self) -> Result<String> {
        let quote = self.peek().ok_or_else(|| anyhow!("unexpected EOF in string"))?;
        ensure!(quote == b'"' || quote == b'\'', "expected quote");
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            self.pos += 1;
            if b == quote {
                return Ok(out);
            }
            if quote == b'"' && b == b'\\' {
                ensure!(self.pos < self.bytes.len(), "truncated escape");
                let esc = self.bytes[self.pos];
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    other => bail!("unsupported string escape \\{}", other as char),
                }
            } else {
                out.push(b as char);
            }
        }
        bail!("unterminated string literal")
    }
    fn parse_value(&mut self) -> Result<TomlVal> {
        self.skip_ws_and_comments();
        let b = self.peek().ok_or_else(|| anyhow!("expected TOML value"))?;
        match b {
            b'"' | b'\'' => Ok(TomlVal::Str(self.parse_string()?)),
            b'[' => {
                self.pos += 1;
                let mut items = Vec::new();
                loop {
                    self.skip_ws_and_comments();
                    if self.peek() == Some(b']') {
                        self.pos += 1;
                        return Ok(TomlVal::Array(items));
                    }
                    items.push(self.parse_value()?);
                    self.skip_ws_and_comments();
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b']') => {
                            self.pos += 1;
                            return Ok(TomlVal::Array(items));
                        }
                        other => bail!("expected ',' or ']' in array, got {:?}", other.map(|c| c as char)),
                    }
                }
            }
            b'{' => {
                self.pos += 1;
                let mut map = BTreeMap::new();
                loop {
                    self.skip_ws();
                    if self.peek() == Some(b'}') {
                        self.pos += 1;
                        return Ok(TomlVal::InlineTable(map));
                    }
                    let k = self.parse_bare_key()?;
                    self.skip_ws();
                    ensure!(self.peek() == Some(b'='), "expected '=' in inline table after {}", k);
                    self.pos += 1;
                    let v = self.parse_value()?;
                    map.insert(k, v);
                    self.skip_ws();
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b'}') => {
                            self.pos += 1;
                            return Ok(TomlVal::InlineTable(map));
                        }
                        other => bail!("expected ',' or '}}' in inline table, got {:?}", other.map(|c| c as char)),
                    }
                }
            }
            _ => {
                let start = self.pos;
                while self.pos < self.bytes.len()
                    && !matches!(
                        self.bytes[self.pos],
                        b' ' | b'\t' | b'\r' | b'\n' | b',' | b']' | b'}' | b'#'
                    )
                {
                    self.pos += 1;
                }
                let tok = std::str::from_utf8(&self.bytes[start..self.pos])?;
                match tok {
                    "true" => Ok(TomlVal::Bool(true)),
                    "false" => Ok(TomlVal::Bool(false)),
                    _ => {
                        let clean = tok.replace('_', "");
                        let n = clean
                            .parse::<i64>()
                            .with_context(|| format!("invalid TOML token {:?}", tok))?;
                        Ok(TomlVal::Int(n))
                    }
                }
            }
        }
    }
    fn parse_bare_key(&mut self) -> Result<String> {
        self.skip_ws();
        let start = self.pos;
        while self.pos < self.bytes.len() {
            let c = self.bytes[self.pos];
            if c.is_ascii_alphanumeric() || c == b'_' || c == b'-' {
                self.pos += 1;
            } else {
                break;
            }
        }
        ensure!(self.pos > start, "expected key identifier");
        Ok(std::str::from_utf8(&self.bytes[start..self.pos])?.to_string())
    }
}

fn strip_comment(line: &str) -> &str {
    let mut in_dq = false;
    let mut in_sq = false;
    let mut escaped = false;
    for (i, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_dq {
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_dq = false;
            }
        } else if in_sq {
            if ch == '\'' {
                in_sq = false;
            }
        } else {
            match ch {
                '"' => in_dq = true,
                '\'' => in_sq = true,
                '#' => return &line[..i],
                _ => {}
            }
        }
    }
    line
}

enum Section {
    Root,
    Compiler,
    Family(String),
    Shader(usize),
}

impl Manifest {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading manifest {}", path.display()))?;
        Self::parse_str(&text)
    }

    pub fn parse_str(text: &str) -> Result<Self> {
        let mut root_map: BTreeMap<String, TomlVal> = BTreeMap::new();
        let mut compiler_map: BTreeMap<String, TomlVal> = BTreeMap::new();
        let mut family_maps: BTreeMap<String, BTreeMap<String, TomlVal>> = BTreeMap::new();
        let mut shader_maps: Vec<BTreeMap<String, TomlVal>> = Vec::new();
        let mut section = Section::Root;

        let text = text.trim_start_matches('\u{FEFF}');
        let lines: Vec<&str> = text.lines().collect();
        let mut li = 0usize;
        while li < lines.len() {
            let raw = strip_comment(lines[li]).trim();
            li += 1;
            if raw.is_empty() {
                continue;
            }
            if raw.starts_with("[[") && raw.ends_with("]]") {
                let hdr = raw[2..raw.len() - 2].trim();
                ensure!(hdr == "shaders", "unsupported array table [[{}]]", hdr);
                shader_maps.push(BTreeMap::new());
                section = Section::Shader(shader_maps.len() - 1);
                continue;
            }
            if raw.starts_with('[') && raw.ends_with(']') {
                let hdr = raw[1..raw.len() - 1].trim();
                if hdr == "compiler" {
                    section = Section::Compiler;
                } else if let Some(fam) = hdr.strip_prefix("families.") {
                    let fam = fam.trim().to_string();
                    ensure!(!fam.is_empty(), "empty family name");
                    family_maps.entry(fam.clone()).or_default();
                    section = Section::Family(fam);
                } else {
                    bail!("unsupported manifest table [{}]", hdr);
                }
                continue;
            }

            // Key = Value (supporting multi-line arrays)
            let eq = raw
                .find('=')
                .ok_or_else(|| anyhow!("expected '=' on manifest line {}: {:?}", li, raw))?;
            let key = raw[..eq].trim().to_string();
            let mut val_buf = raw[eq + 1..].trim().to_string();

            // Accumulate continuation lines if '[' brackets are open
            let mut bracket_depth: i32 = 0;
            let count_brackets = |s: &str, depth: &mut i32| {
                let mut in_dq = false;
                let mut in_sq = false;
                let mut esc = false;
                for c in s.chars() {
                    if esc {
                        esc = false;
                        continue;
                    }
                    if in_dq {
                        if c == '\\' {
                            esc = true;
                        } else if c == '"' {
                            in_dq = false;
                        }
                    } else if in_sq {
                        if c == '\'' {
                            in_sq = false;
                        }
                    } else {
                        match c {
                            '"' => in_dq = true,
                            '\'' => in_sq = true,
                            '[' => *depth += 1,
                            ']' => *depth -= 1,
                            _ => {}
                        }
                    }
                }
            };
            count_brackets(&val_buf, &mut bracket_depth);
            while bracket_depth > 0 && li < lines.len() {
                let cont = strip_comment(lines[li]).trim();
                li += 1;
                if !cont.is_empty() {
                    val_buf.push(' ');
                    val_buf.push_str(cont);
                    count_brackets(cont, &mut bracket_depth);
                }
            }
            ensure!(bracket_depth == 0, "unclosed '[' for key {:?}", key);

            let mut sc = Scanner::new(&val_buf);
            let val = sc
                .parse_value()
                .with_context(|| format!("parsing value for key {:?} around line {}", key, li))?;

            let target = match &section {
                Section::Root => &mut root_map,
                Section::Compiler => &mut compiler_map,
                Section::Family(f) => family_maps.get_mut(f).unwrap(),
                Section::Shader(idx) => &mut shader_maps[*idx],
            };
            target.insert(key, val);
        }

        let schema_version = root_map
            .get("schema_version")
            .ok_or_else(|| anyhow!("missing schema_version"))?
            .as_int()? as u32;
        ensure!(
            schema_version == 1,
            "unsupported manifest schema_version {} (expected 1)",
            schema_version
        );

        let compiler = CompilerConfig {
            preferred_dxc_version: compiler_map
                .get("preferred_dxc_version")
                .map(|v| v.as_str())
                .transpose()?
                .unwrap_or("1.8.2502.11")
                .to_string(),
            extra_include_dirs: compiler_map
                .get("extra_include_dirs")
                .map(|v| v.as_str_array())
                .transpose()?
                .unwrap_or_else(|| vec!["shaders_src/include".to_string()]),
            default_flags: compiler_map
                .get("default_flags")
                .map(|v| v.as_str_array())
                .transpose()?
                .unwrap_or_else(|| {
                    vec![
                        "-O3".to_string(),
                        "-HV".to_string(),
                        "2021".to_string(),
                        "-enable-16bit-types".to_string(),
                        "-WX".to_string(),
                    ]
                }),
        };

        let mut families = BTreeMap::new();
        for (fname, fmap) in family_maps {
            let enabled = fmap
                .get("enabled")
                .map(|v| v.as_bool())
                .transpose()?
                .unwrap_or(true);
            let tier = fmap
                .get("tier")
                .map(|v| v.as_str())
                .transpose()?
                .unwrap_or("L1")
                .to_string();
            let owner_subsystem = fmap
                .get("owner_subsystem")
                .map(|v| v.as_str())
                .transpose()?
                .unwrap_or("")
                .to_string();
            families.insert(
                fname,
                FamilyConfig {
                    enabled,
                    tier,
                    owner_subsystem,
                },
            );
        }

        let mut shaders = Vec::with_capacity(shader_maps.len());
        let mut seen_keys = std::collections::BTreeSet::new();
        for (idx, smap) in shader_maps.into_iter().enumerate() {
            let key_str = smap
                .get("key")
                .ok_or_else(|| anyhow!("[[shaders]][{}] missing key", idx))?
                .as_str()?;
            let key = parse_hex16(key_str)?;
            let key_hex = format_hex16(&key);
            ensure!(
                seen_keys.insert(key),
                "duplicate shader key {} in manifest",
                key_hex
            );

            let name = smap
                .get("name")
                .ok_or_else(|| anyhow!("shader {} missing name", key_hex))?
                .as_str()?
                .to_string();
            let family = smap
                .get("family")
                .ok_or_else(|| anyhow!("shader {} missing family", key_hex))?
                .as_str()?
                .to_string();
            ensure!(
                families.contains_key(&family),
                "shader {} references undeclared family {:?}",
                key_hex,
                family
            );
            let enabled = smap
                .get("enabled")
                .map(|v| v.as_bool())
                .transpose()?
                .unwrap_or(true);
            let source = smap
                .get("source")
                .ok_or_else(|| anyhow!("shader {} missing source", key_hex))?
                .as_str()?
                .to_string();
            let entry = smap
                .get("entry")
                .ok_or_else(|| anyhow!("shader {} missing entry", key_hex))?
                .as_str()?
                .to_string();
            let stage_str = smap
                .get("stage")
                .ok_or_else(|| anyhow!("shader {} missing stage", key_hex))?
                .as_str()?
                .to_ascii_uppercase();
            let stage = parse_stage(&stage_str)?;
            let profile = smap
                .get("profile")
                .ok_or_else(|| anyhow!("shader {} missing profile", key_hex))?
                .as_str()?
                .to_string();
            let defines = smap
                .get("defines")
                .map(|v| v.as_str_array())
                .transpose()?
                .unwrap_or_default();
            let extra_flags = smap
                .get("extra_flags")
                .map(|v| v.as_str_array())
                .transpose()?
                .unwrap_or_default();
            let ud_i = smap
                .get("user_data_dwords")
                .ok_or_else(|| anyhow!("shader {} missing user_data_dwords", key_hex))?
                .as_int()?;
            ensure!(
                (0..=36).contains(&ud_i),
                "shader {} user_data_dwords={} exceeds Route A limit 36",
                key_hex,
                ud_i
            );
            let user_data_dwords = ud_i as u16;
            let root_cbvs = smap
                .get("root_cbvs")
                .map(|v| v.as_u8_array())
                .transpose()?
                .unwrap_or_default();
            let root_srvs = smap
                .get("root_srvs")
                .map(|v| v.as_u8_array())
                .transpose()?
                .unwrap_or_default();
            let root_uavs = smap
                .get("root_uavs")
                .map(|v| v.as_u8_array())
                .transpose()?
                .unwrap_or_default();

            let static_samplers = match smap.get("static_samplers") {
                None => StaticSamplersSpec::InheritOracle,
                Some(TomlVal::Str(s)) if s == "inherit_oracle" => StaticSamplersSpec::InheritOracle,
                Some(TomlVal::Str(s)) if s == "none" => StaticSamplersSpec::None,
                Some(TomlVal::Array(arr)) => {
                    let mut raw = Vec::with_capacity(arr.len());
                    for item in arr {
                        let hx = item.as_str()?.trim();
                        ensure!(
                            hx.len() == 80,
                            "explicit static sampler hex must be 80 hex chars (40 bytes)"
                        );
                        let mut b40 = [0u8; 40];
                        for i in 0..40 {
                            b40[i] = u8::from_str_radix(&hx[i * 2..i * 2 + 2], 16)?;
                        }
                        raw.push(b40);
                    }
                    StaticSamplersSpec::ExplicitHex(raw)
                }
                Some(other) => bail!("invalid static_samplers for {}: {:?}", key_hex, other),
            };

            let flags_override = match smap.get("flags_override") {
                None => FlagsOverride { fold_1d_x4: false },
                Some(v) => {
                    let tbl = v.as_inline_table()?;
                    let fold_1d_x4 = tbl
                        .get("fold_1d_x4")
                        .map(|x| x.as_bool())
                        .transpose()?
                        .unwrap_or(false);
                    FlagsOverride { fold_1d_x4 }
                }
            };

            let pc_semantic_contract = smap
                .get("pc_semantic_contract")
                .map(|v| v.as_str())
                .transpose()?
                .unwrap_or("none")
                .to_string();

            let wave_policy = match smap
                .get("wave_policy")
                .map(|v| v.as_str())
                .transpose()?
                .unwrap_or("auto_wave64_32")
            {
                "auto_wave64_32" => WavePolicy::AutoWave64_32,
                "wave64_explicit_w32_agnostic" => WavePolicy::Wave64ExplicitW32Agnostic,
                "wave64_only" => WavePolicy::Wave64Only,
                "wave32_only" => WavePolicy::Wave32Only,
                "no_wave_define" => WavePolicy::NoWaveDefine,
                other => bail!("invalid wave_policy {:?} for {}", other, key_hex),
            };

            let verify_gate = smap
                .get("verify_gate")
                .map(|v| Ok::<_, anyhow::Error>(v.as_str()?.to_string()))
                .transpose()?;
            let verify_report = smap
                .get("verify_report")
                .map(|v| Ok::<_, anyhow::Error>(v.as_str()?.to_string()))
                .transpose()?;

            shaders.push(ShaderEntry {
                key,
                key_hex,
                name,
                family,
                enabled,
                source,
                entry,
                stage,
                stage_str,
                profile,
                defines,
                extra_flags,
                user_data_dwords,
                root_cbvs,
                root_srvs,
                root_uavs,
                static_samplers,
                flags_override,
                pc_semantic_contract,
                wave_policy,
                verify_gate,
                verify_report,
            });
        }

        Ok(Self {
            schema_version,
            compiler,
            families,
            shaders,
        })
    }

    pub fn is_shader_active(&self, s: &ShaderEntry) -> bool {
        if !s.enabled {
            return false;
        }
        self.families.get(&s.family).map(|f| f.enabled).unwrap_or(false)
    }
}
