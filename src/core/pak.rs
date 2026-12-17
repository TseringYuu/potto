use crate::core::transpiler;
use anyhow::{anyhow, bail, Result};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::io::{Cursor, Read, Seek, SeekFrom, Write};
use std::path::Path;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

pub const TRAILER_MAGIC: &[u8; 8] = b"POTTOPAK";
pub const TRAILER_LEN: usize = 32; // 8B magic + 8B offset + 8B len + 8B sha256 prefix
const IGNORED_DIRS: &[&str] = &[".potto", ".git", "target", "dist", "node_modules"];

#[derive(Debug, Clone)]
pub struct PakArchive {
    files: HashMap<String, Vec<u8>>,
}

impl PakArchive {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let mut archive = ZipArchive::new(Cursor::new(bytes))?;
        let mut files = HashMap::with_capacity(archive.len());
        for i in 0..archive.len() {
            let mut entry = archive.by_index(i)?;
            if entry.is_dir() {
                continue;
            }
            let name = entry.name().trim_start_matches('/').replace('\\', "/");
            let mut buf = Vec::with_capacity(entry.size() as usize);
            entry.read_to_end(&mut buf)?;
            files.insert(name, buf);
        }
        Ok(Self { files })
    }

    pub fn get(&self, rel_path: &str) -> Option<&[u8]> {
        let norm = rel_path.trim_start_matches("./").trim_start_matches('/');
        self.files.get(norm).map(Vec::as_slice)
    }

    pub fn get_text(&self, rel_path: &str) -> Option<String> {
        self.get(rel_path)
            .and_then(|b| std::str::from_utf8(b).ok())
            .map(String::from)
    }

    #[cfg(test)]
    pub fn file_count(&self) -> usize {
        self.files.len()
    }
}

/// Packs an app directory deterministically into compressed `app.pak` bytes and returns (bytes, sha256_hex, file_count).
pub fn pack_directory(app_dir: &Path) -> Result<(Vec<u8>, String, usize)> {
    let mut rel_files = Vec::new();
    collect_files(app_dir, app_dir, &mut rel_files)?;
    rel_files.sort();

    if !rel_files.iter().any(|f| f == "app.toml") {
        bail!("app.toml missing in {}", app_dir.display());
    }

    let mut cursor = Cursor::new(Vec::new());
    {
        let mut writer = ZipWriter::new(&mut cursor);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for rel in &rel_files {
            writer.start_file(rel, opts)?;
            let src_path = app_dir.join(rel);
            if transpiler::is_ts_path(&src_path) {
                let raw = fs::read_to_string(&src_path)?;
                let js = transpiler::transpile_source(Path::new(rel), &raw).map_err(|diags| {
                    let msg = diags
                        .iter()
                        .map(|d| format!("{}:{}:{}: {}", d.file, d.line, d.col, d.message))
                        .collect::<Vec<_>>()
                        .join("; ");
                    anyhow!("TypeScript syntax error while packing: {msg}")
                })?;
                writer.write_all(js.as_bytes())?;
            } else {
                let data = fs::read(&src_path)?;
                writer.write_all(&data)?;
            }
        }
        writer.finish()?;
    }

    let bytes = cursor.into_inner();
    let digest = hex::encode(Sha256::digest(&bytes));
    Ok((bytes, digest, rel_files.len()))
}

/// Builds a 32-byte trailer `[magic: 8B][offset: u64 LE][len: u64 LE][sha256_prefix: 8B]`.
pub fn build_trailer(offset: u64, pak_bytes: &[u8]) -> [u8; TRAILER_LEN] {
    let hash = Sha256::digest(pak_bytes);
    let mut trailer = [0u8; TRAILER_LEN];
    trailer[0..8].copy_from_slice(TRAILER_MAGIC);
    trailer[8..16].copy_from_slice(&offset.to_le_bytes());
    trailer[16..24].copy_from_slice(&(pak_bytes.len() as u64).to_le_bytes());
    trailer[24..32].copy_from_slice(&hash[0..8]);
    trailer
}

/// Appends `app.pak` + 32-byte trailer onto an executable stub (used for Windows PE single-exe packing).
pub fn append_pak_trailer(stub_bytes: &[u8], pak_bytes: &[u8]) -> Vec<u8> {
    let offset = stub_bytes.len() as u64;
    let trailer = build_trailer(offset, pak_bytes);
    let mut out = Vec::with_capacity(stub_bytes.len() + pak_bytes.len() + TRAILER_LEN);
    out.extend_from_slice(stub_bytes);
    out.extend_from_slice(pak_bytes);
    out.extend_from_slice(&trailer);
    out
}

/// Extracts an embedded `app.pak` from a binary containing a valid `POTTOPAK` trailer.
pub fn read_pak_trailer_from_file(exe_path: &Path) -> Result<Option<PakArchive>> {
    let mut f = fs::File::open(exe_path)?;
    let total_len = f.metadata()?.len();
    if total_len < TRAILER_LEN as u64 {
        return Ok(None);
    }
    f.seek(SeekFrom::End(-(TRAILER_LEN as i64)))?;
    let mut trailer = [0u8; TRAILER_LEN];
    f.read_exact(&mut trailer)?;
    if &trailer[0..8] != TRAILER_MAGIC {
        return Ok(None);
    }
    let offset = u64::from_le_bytes(trailer[8..16].try_into().unwrap());
    let len = u64::from_le_bytes(trailer[16..24].try_into().unwrap());
    if offset + len + TRAILER_LEN as u64 != total_len {
        return Err(anyhow!("corrupt POTTOPAK trailer geometry"));
    }
    f.seek(SeekFrom::Start(offset))?;
    let mut pak_bytes = vec![0u8; len as usize];
    f.read_exact(&mut pak_bytes)?;
    let hash = Sha256::digest(&pak_bytes);
    if hash[0..8] != trailer[24..32] {
        return Err(anyhow!("POTTOPAK SHA-256 integrity mismatch"));
    }
    Ok(Some(PakArchive::from_bytes(&pak_bytes)?))
}

/// Detects standalone packaged app mode:
/// 1. macOS `.app` bundle: `<exe>/../Resources/app.pak`
/// 2. Windows/single-binary PE trailer appended to `current_exe()`
pub fn detect_embedded_pak() -> Result<Option<PakArchive>> {
    let exe = std::env::current_exe()?;
    if let Some(macos_dir) = exe.parent() {
        let bundle_pak = macos_dir.join("../Resources/app.pak");
        if bundle_pak.is_file() {
            let bytes = fs::read(&bundle_pak)?;
            return Ok(Some(PakArchive::from_bytes(&bytes)?));
        }
    }
    read_pak_trailer_from_file(&exe)
}

fn collect_files(root: &Path, dir: &Path, out: &mut Vec<String>) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if path.is_dir() {
            if IGNORED_DIRS.contains(&name_str.as_ref()) {
                continue;
            }
            collect_files(root, &path, out)?;
        } else if path.is_file() {
            if name_str == ".DS_Store" {
                continue;
            }
            if let Ok(rel) = path.strip_prefix(root) {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn packs_and_extracts_windows_pe_trailer_roundtrip() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("potto-pak-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("app.toml"), "id = \"dev.potto.t\"\nname = \"T\"\n").unwrap();
        fs::write(dir.join("index.html"), "<h1>packed</h1>").unwrap();

        let (pak_bytes, _sha, count) = pack_directory(&dir).unwrap();
        assert_eq!(count, 2);

        let fake_exe = b"MZ\x90\x00FAKE_PE_BINARY_CONTENT";
        let combined = append_pak_trailer(fake_exe, &pak_bytes);
        let exe_path = dir.join("test.exe");
        fs::write(&exe_path, &combined).unwrap();

        let loaded = read_pak_trailer_from_file(&exe_path).unwrap().unwrap();
        assert_eq!(loaded.file_count(), 2);
        assert_eq!(loaded.get_text("index.html").unwrap(), "<h1>packed</h1>");

        let _ = fs::remove_dir_all(dir);
    }
}
