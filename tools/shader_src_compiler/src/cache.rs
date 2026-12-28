use anyhow::Result;
use std::path::{Path, PathBuf};

pub struct DiskCache {
    dir: PathBuf,
}

pub struct CacheInputs<'a> {
    pub entry_id: &'a str,
    pub source_bytes: &'a [u8],
    pub entry: &'a str,
    pub profile: &'a str,
    pub defines: &'a [String],
    pub flags: &'a [String],
    pub wave: u32,
    pub dxcompiler_hash: &'a [u8; 32],
    pub dxil_hash: &'a [u8; 32],
}

#[allow(dead_code)]
pub struct CachedArtifact {
    pub dxil: Vec<u8>,
    pub disassembly: String,
    pub cache_key_hex: String,
}

impl DiskCache {
    pub fn new(dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(dir)?;
        Ok(Self {
            dir: dir.to_path_buf(),
        })
    }

    fn compute_key(inp: &CacheInputs<'_>, includes: &[(String, Vec<u8>)]) -> String {
        let mut h = blake3::Hasher::new();
        h.update(b"G6SRC_CACHE_V1\0");
        h.update(&(inp.source_bytes.len() as u64).to_le_bytes());
        h.update(inp.source_bytes);

        let mut sorted_inc: Vec<&(String, Vec<u8>)> = includes.iter().collect();
        sorted_inc.sort_by(|a, b| a.0.cmp(&b.0));
        h.update(&(sorted_inc.len() as u64).to_le_bytes());
        for (p, b) in sorted_inc {
            h.update(&(p.len() as u64).to_le_bytes());
            h.update(p.as_bytes());
            h.update(&(b.len() as u64).to_le_bytes());
            h.update(b);
        }

        h.update(inp.entry.as_bytes());
        h.update(&[0]);
        h.update(inp.profile.as_bytes());
        h.update(&[0]);

        let mut sorted_defs = inp.defines.to_vec();
        sorted_defs.sort();
        h.update(&(sorted_defs.len() as u64).to_le_bytes());
        for d in &sorted_defs {
            h.update(&(d.len() as u64).to_le_bytes());
            h.update(d.as_bytes());
        }

        h.update(&(inp.flags.len() as u64).to_le_bytes());
        for f in inp.flags {
            h.update(&(f.len() as u64).to_le_bytes());
            h.update(f.as_bytes());
        }

        h.update(&inp.wave.to_le_bytes());
        h.update(inp.dxcompiler_hash);
        h.update(inp.dxil_hash);
        h.finalize().to_hex().to_string()
    }

    fn meta_path(&self, entry_id: &str, wave: u32) -> PathBuf {
        self.dir.join(format!("meta_{}_w{}.txt", entry_id, wave))
    }

    /// Attempts fast incremental lookup using previously recorded transitive include paths.
    pub fn try_get(&self, inp: &CacheInputs<'_>) -> Option<CachedArtifact> {
        let meta = std::fs::read_to_string(self.meta_path(inp.entry_id, inp.wave)).ok()?;
        let mut includes = Vec::new();
        for line in meta.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let bytes = std::fs::read(trimmed).ok()?;
            includes.push((trimmed.to_string(), bytes));
        }
        let key_hex = Self::compute_key(inp, &includes);
        let dxil = std::fs::read(self.dir.join(format!("{}.dxil", key_hex))).ok()?;
        let disassembly = std::fs::read_to_string(self.dir.join(format!("{}.disasm", key_hex))).ok()?;
        if !crate::g6dx::is_dxbc_signed(&dxil) {
            return None;
        }
        Some(CachedArtifact {
            dxil,
            disassembly,
            cache_key_hex: key_hex,
        })
    }

    pub fn put(
        &self,
        inp: &CacheInputs<'_>,
        includes: &[(String, Vec<u8>)],
        dxil: &[u8],
        disassembly: &str,
    ) -> Result<String> {
        let key_hex = Self::compute_key(inp, includes);
        let dxil_path = self.dir.join(format!("{}.dxil", key_hex));
        let disasm_path = self.dir.join(format!("{}.disasm", key_hex));
        if !dxil_path.is_file() {
            let tmp = self.dir.join(format!("{}.dxil.tmp", key_hex));
            std::fs::write(&tmp, dxil)?;
            let _ = std::fs::rename(&tmp, &dxil_path);
        }
        if !disasm_path.is_file() {
            let tmp = self.dir.join(format!("{}.disasm.tmp", key_hex));
            std::fs::write(&tmp, disassembly.as_bytes())?;
            let _ = std::fs::rename(&tmp, &disasm_path);
        }

        let mut inc_paths: Vec<&str> = includes.iter().map(|(p, _)| p.as_str()).collect();
        inc_paths.sort_unstable();
        inc_paths.dedup();
        let meta_content = inc_paths.join("\n");
        let meta_dst = self.meta_path(inp.entry_id, inp.wave);
        let meta_tmp = self.dir.join(format!("meta_{}_w{}.tmp", inp.entry_id, inp.wave));
        std::fs::write(&meta_tmp, meta_content.as_bytes())?;
        let _ = std::fs::rename(&meta_tmp, &meta_dst);
        Ok(key_hex)
    }
}
