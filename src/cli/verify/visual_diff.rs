use anyhow::{anyhow, bail, Context, Result};
use crc32fast::Hasher;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{Read, Write};
use std::path::Path;

const PNG_SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
/// Per-channel tolerance (out of 255) to ignore minor GPU subpixel anti-aliasing drift.
const CHANNEL_TOLERANCE: u8 = 4;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VisualDiffOutcome {
    pub ok: bool,
    pub baseline: String,
    pub actual: String,
    pub baseline_width: u32,
    pub baseline_height: u32,
    pub actual_width: u32,
    pub actual_height: u32,
    pub dimensions_match: bool,
    pub total_pixels: u64,
    pub changed_pixels: u64,
    pub diff_pct: f64,
    pub max_diff_pct: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff_image: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RgbaImage {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>, // width * height * 4
}

pub fn compare_png_files(
    baseline_path: &Path,
    actual_path: &Path,
    max_diff_pct: f64,
    diff_out: Option<&Path>,
) -> Result<VisualDiffOutcome> {
    if !max_diff_pct.is_finite() || max_diff_pct < 0.0 {
        bail!("max_diff_pct must be a non-negative finite number");
    }
    let base_bytes = fs::read(baseline_path)
        .with_context(|| format!("failed to read baseline PNG '{}'", baseline_path.display()))?;
    let act_bytes = fs::read(actual_path)
        .with_context(|| format!("failed to read actual PNG '{}'", actual_path.display()))?;

    let base = decode_png_rgba(&base_bytes)
        .with_context(|| format!("failed to decode baseline PNG '{}'", baseline_path.display()))?;
    let act = decode_png_rgba(&act_bytes)
        .with_context(|| format!("failed to decode actual PNG '{}'", actual_path.display()))?;

    let dims_match = base.width == act.width && base.height == act.height;
    let out_w = base.width.max(act.width);
    let out_h = base.height.max(act.height);
    let total_pixels = u64::from(out_w) * u64::from(out_h);
    let mut changed_pixels = 0u64;
    let mut diff_rgba = if diff_out.is_some() {
        vec![0u8; (out_w as usize) * (out_h as usize) * 4]
    } else {
        Vec::new()
    };

    for y in 0..out_h {
        for x in 0..out_w {
            let in_base = x < base.width && y < base.height;
            let in_act = x < act.width && y < act.height;
            let changed = if in_base && in_act {
                let bi = ((y as usize) * (base.width as usize) + (x as usize)) * 4;
                let ai = ((y as usize) * (act.width as usize) + (x as usize)) * 4;
                base.pixels[bi].abs_diff(act.pixels[ai]) > CHANNEL_TOLERANCE
                    || base.pixels[bi + 1].abs_diff(act.pixels[ai + 1]) > CHANNEL_TOLERANCE
                    || base.pixels[bi + 2].abs_diff(act.pixels[ai + 2]) > CHANNEL_TOLERANCE
                    || base.pixels[bi + 3].abs_diff(act.pixels[ai + 3]) > CHANNEL_TOLERANCE
            } else {
                true
            };
            if changed {
                changed_pixels += 1;
            }
            if !diff_rgba.is_empty() {
                let di = ((y as usize) * (out_w as usize) + (x as usize)) * 4;
                if changed {
                    diff_rgba[di] = 239;
                    diff_rgba[di + 1] = 68;
                    diff_rgba[di + 2] = 68;
                    diff_rgba[di + 3] = 255;
                } else if in_act {
                    let ai = ((y as usize) * (act.width as usize) + (x as usize)) * 4;
                    let lum = ((u16::from(act.pixels[ai]) * 3
                        + u16::from(act.pixels[ai + 1]) * 6
                        + u16::from(act.pixels[ai + 2]))
                        / 25) as u8;
                    diff_rgba[di] = lum;
                    diff_rgba[di + 1] = lum;
                    diff_rgba[di + 2] = lum;
                    diff_rgba[di + 3] = 255;
                }
            }
        }
    }

    let raw_pct = if total_pixels == 0 {
        0.0
    } else {
        (changed_pixels as f64) * 100.0 / (total_pixels as f64)
    };
    let diff_pct = (raw_pct * 10_000.0).round() / 10_000.0;
    let ok = dims_match && diff_pct <= max_diff_pct;

    let mut saved_diff = None;
    if let Some(dst) = diff_out {
        if let Some(parent) = dst.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let encoded = encode_png_rgba(out_w, out_h, &diff_rgba)?;
        fs::write(dst, encoded)?;
        saved_diff = Some(dst.to_string_lossy().into_owned());
    }

    Ok(VisualDiffOutcome {
        ok,
        baseline: baseline_path.to_string_lossy().into_owned(),
        actual: actual_path.to_string_lossy().into_owned(),
        baseline_width: base.width,
        baseline_height: base.height,
        actual_width: act.width,
        actual_height: act.height,
        dimensions_match: dims_match,
        total_pixels,
        changed_pixels,
        diff_pct,
        max_diff_pct,
        diff_image: saved_diff,
    })
}

pub fn decode_png_rgba(data: &[u8]) -> Result<RgbaImage> {
    if data.len() < 8 || &data[..8] != PNG_SIG {
        bail!("invalid PNG signature");
    }
    let mut pos = 8usize;
    let mut width = 0u32;
    let mut height = 0u32;
    let mut bit_depth = 0u8;
    let mut color_type = 0u8;
    let mut interlace = 0u8;
    let mut palette: Vec<[u8; 3]> = Vec::new();
    let mut trns: Vec<u8> = Vec::new();
    let mut idat = Vec::new();
    let mut saw_ihdr = false;

    while pos + 12 <= data.len() {
        let len = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        let kind = &data[pos + 4..pos + 8];
        let body_start = pos + 8;
        let body_end = body_start
            .checked_add(len)
            .ok_or_else(|| anyhow!("PNG chunk length overflow"))?;
        if body_end + 4 > data.len() {
            bail!("truncated PNG chunk");
        }
        let body = &data[body_start..body_end];
        match kind {
            b"IHDR" => {
                if body.len() != 13 {
                    bail!("invalid IHDR length");
                }
                width = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
                height = u32::from_be_bytes([body[4], body[5], body[6], body[7]]);
                bit_depth = body[8];
                color_type = body[9];
                interlace = body[12];
                saw_ihdr = true;
            }
            b"PLTE" => {
                for chunk in body.chunks_exact(3) {
                    palette.push([chunk[0], chunk[1], chunk[2]]);
                }
            }
            b"tRNS" => {
                trns.extend_from_slice(body);
            }
            b"IDAT" => idat.extend_from_slice(body),
            b"IEND" => break,
            _ => {}
        }
        pos = body_end + 4;
    }

    if !saw_ihdr || width == 0 || height == 0 {
        bail!("PNG missing valid IHDR");
    }
    if width > 16_384 || height > 16_384 {
        bail!("PNG dimensions {width}x{height} exceed 16384px safety cap");
    }
    if interlace != 0 {
        bail!("interlaced PNGs are not supported by visual diff");
    }
    if bit_depth != 8 {
        bail!("unsupported PNG bit depth {bit_depth} (expected 8-bit)");
    }

    let bpp: usize = match color_type {
        0 => 1, // Grayscale
        2 => 3, // RGB
        3 => 1, // Indexed
        4 => 2, // Grayscale + Alpha
        6 => 4, // RGBA
        other => bail!("unsupported PNG color type {other}"),
    };

    let mut decoder = ZlibDecoder::new(idat.as_slice());
    let mut inflated = Vec::new();
    decoder
        .read_to_end(&mut inflated)
        .context("failed to inflate PNG IDAT")?;

    let row_bytes = (width as usize)
        .checked_mul(bpp)
        .ok_or_else(|| anyhow!("PNG row width overflow"))?;
    let expected = (height as usize)
        .checked_mul(row_bytes + 1)
        .ok_or_else(|| anyhow!("PNG buffer size overflow"))?;
    if inflated.len() < expected {
        bail!("PNG IDAT shorter than expected ({} < {})", inflated.len(), expected);
    }

    let mut prev_row = vec![0u8; row_bytes];
    let mut cur_row = vec![0u8; row_bytes];
    let mut pixels = Vec::with_capacity((width as usize) * (height as usize) * 4);

    for y in 0..(height as usize) {
        let base = y * (row_bytes + 1);
        let filter = inflated[base];
        let raw = &inflated[base + 1..base + 1 + row_bytes];
        unfilter_scanline(filter, raw, &prev_row, &mut cur_row, bpp)?;

        match color_type {
            6 => pixels.extend_from_slice(&cur_row),
            2 => {
                for rgb in cur_row.chunks_exact(3) {
                    pixels.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
                }
            }
            0 => {
                for &g in &cur_row {
                    pixels.extend_from_slice(&[g, g, g, 255]);
                }
            }
            4 => {
                for ga in cur_row.chunks_exact(2) {
                    pixels.extend_from_slice(&[ga[0], ga[0], ga[0], ga[1]]);
                }
            }
            3 => {
                for &idx in &cur_row {
                    let [r, g, b] = palette.get(idx as usize).copied().unwrap_or([0, 0, 0]);
                    let a = trns.get(idx as usize).copied().unwrap_or(255);
                    pixels.extend_from_slice(&[r, g, b, a]);
                }
            }
            _ => unreachable!(),
        }
        prev_row.copy_from_slice(&cur_row);
    }

    Ok(RgbaImage {
        width,
        height,
        pixels,
    })
}

fn unfilter_scanline(
    filter: u8,
    raw: &[u8],
    prev: &[u8],
    out: &mut [u8],
    bpp: usize,
) -> Result<()> {
    match filter {
        0 => out.copy_from_slice(raw),
        1 => {
            for i in 0..raw.len() {
                let left = if i >= bpp { out[i - bpp] } else { 0 };
                out[i] = raw[i].wrapping_add(left);
            }
        }
        2 => {
            for i in 0..raw.len() {
                out[i] = raw[i].wrapping_add(prev[i]);
            }
        }
        3 => {
            for i in 0..raw.len() {
                let left = if i >= bpp { u16::from(out[i - bpp]) } else { 0 };
                let up = u16::from(prev[i]);
                out[i] = raw[i].wrapping_add(((left + up) / 2) as u8);
            }
        }
        4 => {
            for i in 0..raw.len() {
                let a = if i >= bpp { out[i - bpp] } else { 0 };
                let b = prev[i];
                let c = if i >= bpp { prev[i - bpp] } else { 0 };
                out[i] = raw[i].wrapping_add(paeth_predictor(a, b, c));
            }
        }
        other => bail!("unknown PNG scanline filter {other}"),
    }
    Ok(())
}

fn paeth_predictor(a: u8, b: u8, c: u8) -> u8 {
    let a = i32::from(a);
    let b = i32::from(b);
    let c = i32::from(c);
    let p = a + b - c;
    let pa = (p - a).abs();
    let pb = (p - b).abs();
    let pc = (p - c).abs();
    if pa <= pb && pa <= pc {
        a as u8
    } else if pb <= pc {
        b as u8
    } else {
        c as u8
    }
}

pub fn encode_png_rgba(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>> {
    let expected = (width as usize) * (height as usize) * 4;
    if rgba.len() != expected {
        bail!("RGBA buffer length mismatch ({} != {expected})", rgba.len());
    }
    let mut out = Vec::with_capacity(expected / 2 + 128);
    out.extend_from_slice(PNG_SIG);

    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.push(8); // 8-bit
    ihdr.push(6); // RGBA
    ihdr.push(0); // deflate
    ihdr.push(0); // adaptive filter
    ihdr.push(0); // non-interlaced
    write_chunk(&mut out, b"IHDR", &ihdr);

    let row_len = (width as usize) * 4;
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
    for y in 0..(height as usize) {
        enc.write_all(&[0u8])?;
        let start = y * row_len;
        enc.write_all(&rgba[start..start + row_len])?;
    }
    let idat = enc.finish()?;
    write_chunk(&mut out, b"IDAT", &idat);
    write_chunk(&mut out, b"IEND", &[]);
    Ok(out)
}

fn write_chunk(out: &mut Vec<u8>, kind: &[u8; 4], body: &[u8]) {
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(body);
    let mut crc = Hasher::new();
    crc.update(kind);
    crc.update(body);
    out.extend_from_slice(&crc.finalize().to_be_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn encodes_decodes_and_diffs_pngs_accurately() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("potto-vdiff-{nanos}"));
        fs::create_dir_all(&dir).unwrap();

        // 10x10 solid navy image (100 pixels)
        let mut base = Vec::with_capacity(400);
        for _ in 0..100 {
            base.extend_from_slice(&[11, 13, 18, 255]);
        }
        // 5 pixels changed -> 5.0% diff
        let mut changed = base.clone();
        for p in 0..5 {
            changed[p * 4] = 250;
            changed[p * 4 + 1] = 250;
            changed[p * 4 + 2] = 250;
        }

        let p_base = dir.join("base.png");
        let p_same = dir.join("same.png");
        let p_diff = dir.join("changed.png");
        let p_out = dir.join("diff_highlight.png");
        fs::write(&p_base, encode_png_rgba(10, 10, &base).unwrap()).unwrap();
        fs::write(&p_same, encode_png_rgba(10, 10, &base).unwrap()).unwrap();
        fs::write(&p_diff, encode_png_rgba(10, 10, &changed).unwrap()).unwrap();

        let same_res = compare_png_files(&p_base, &p_same, 0.5, None).unwrap();
        assert!(same_res.ok);
        assert_eq!(same_res.changed_pixels, 0);
        assert_eq!(same_res.diff_pct, 0.0);

        let diff_res = compare_png_files(&p_base, &p_diff, 1.0, Some(&p_out)).unwrap();
        assert!(!diff_res.ok);
        assert_eq!(diff_res.changed_pixels, 5);
        assert_eq!(diff_res.diff_pct, 5.0);
        assert!(p_out.is_file());
        let decoded_out = decode_png_rgba(&fs::read(&p_out).unwrap()).unwrap();
        assert_eq!(decoded_out.width, 10);
        assert_eq!(decoded_out.pixels[0], 239); // red highlight on changed pixel

        let _ = fs::remove_dir_all(&dir);
    }
}
