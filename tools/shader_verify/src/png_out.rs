//! Minimal RFC 2083 PNG encoder using `zlib-rs` (zero external image crate dependencies).

use anyhow::Result;
use std::path::Path;

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320u32 & mask);
        }
    }
    !crc
}

fn push_chunk(out: &mut Vec<u8>, tag: &[u8; 4], payload: &[u8]) {
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(tag);
    out.extend_from_slice(payload);
    let crc = crc32_ieee(&out[start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

pub fn encode_rgb8_png(width: u32, height: u32, rgb: &[u8]) -> Result<Vec<u8>> {
    anyhow::ensure!(
        width > 0 && height > 0 && rgb.len() == (width as usize) * (height as usize) * 3,
        "invalid RGB8 buffer dimensions {}x{} len={}",
        width,
        height,
        rgb.len()
    );
    let row_bytes = (width as usize) * 3;
    let mut raw = Vec::with_capacity((row_bytes + 1) * (height as usize));
    for y in 0..height as usize {
        raw.push(0u8); // filter type 0 (None)
        raw.extend_from_slice(&rgb[y * row_bytes..(y + 1) * row_bytes]);
    }
    // Compress with standard zlib wrapper (window_bits = 15)
    let mut comp = vec![0u8; raw.len() + raw.len() / 16 + 64];
    let cfg = zlib_rs::DeflateConfig::new(1);
    let (written, rc) = zlib_rs::compress_slice(&mut comp, &raw, cfg);
    anyhow::ensure!(rc == zlib_rs::ReturnCode::Ok, "zlib compress failed: {rc:?}");
    let comp_len = written.len();

    let mut out = Vec::with_capacity(comp_len + 128);
    out.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]); // PNG signature
    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8; // bit depth
    ihdr[9] = 2; // RGB
    ihdr[10] = 0;
    ihdr[11] = 0;
    ihdr[12] = 0;
    push_chunk(&mut out, b"IHDR", &ihdr);
    push_chunk(&mut out, b"IDAT", &comp[..comp_len]);
    push_chunk(&mut out, b"IEND", &[]);
    Ok(out)
}

pub fn write_rgb8_png(path: &Path, width: u32, height: u32, rgb: &[u8]) -> Result<()> {
    if let Some(p) = path.parent() {
        if !p.as_os_str().is_empty() {
            std::fs::create_dir_all(p)?;
        }
    }
    let bytes = encode_rgb8_png(width, height, rgb)?;
    std::fs::write(path, bytes)?;
    Ok(())
}
