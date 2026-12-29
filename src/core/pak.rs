#[cfg(feature = "dev-cli")]
use crate::core::deps::{self, PKG_SUBDIR};
#[cfg(feature = "dev-cli")]
use crate::core::manifest::AppManifest;
#[cfg(feature = "dev-cli")]
use crate::core::pack_graph;
use crate::core::pe;
#[cfg(feature = "dev-cli")]
use crate::core::transpiler::{self, TranspileConfig};
#[cfg(feature = "dev-cli")]
use anyhow::bail;
use anyhow::{anyhow, Result};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::fs;
#[cfg(feature = "dev-cli")]
use std::io::Write;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::Path;
use zip::ZipArchive;
#[cfg(feature = "dev-cli")]
use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

pub const LOCK_FILE_NAME: &str = "potto.lock";
pub const TRAILER_MAGIC: &[u8; 8] = b"POTTOPAK";
pub const TRAILER_LEN: usize = 32;

#[derive(Debug, Default, Deserialize)]
pub struct StandaloneLock {
    #[serde(default)]
    pub imports: BTreeMap<String, String>,
}
#[cfg(feature = "dev-cli")]
use std::collections::BTreeSet;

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

    #[cfg(all(test, feature = "dev-cli"))]
    pub fn file_count(&self) -> usize {
        self.files.len()
    }
}

/// Packs an app directory deterministically into `app.pak`, pre-transpiling TS/JSX/TSX
/// and embedding mirrored offline `.potto/pkg/*` dependencies under `__pkg__/`.
#[cfg(feature = "dev-cli")]
#[allow(dead_code)]
pub fn pack_directory(app_dir: &Path) -> Result<(Vec<u8>, String, usize)> {
    let (bytes, digest, count, _) = pack_directory_with_warnings(app_dir)?;
    Ok((bytes, digest, count))
}

#[cfg(feature = "dev-cli")]
pub fn pack_directory_with_warnings(
    app_dir: &Path,
) -> Result<(Vec<u8>, String, usize, Vec<String>)> {
    let manifest = AppManifest::load_from_dir(app_dir)?;
    let (lock_opt, _) = deps::ensure_synced(app_dir, &manifest, false)?;
    let mut cfg = TranspileConfig::from_manifest(app_dir, &manifest);
    if let Some(ref lock) = lock_opt {
        cfg.import_map = lock.imports.clone();
    }

    let reach = pack_graph::collect_reachable_files_with_warnings(app_dir, &manifest)?;
    let mut rel_set: BTreeSet<String> = reach.files.into_iter().collect();
    if app_dir.join("app.toml").is_file() {
        rel_set.insert("app.toml".into());
    } else {
        bail!("app.toml missing in {}", app_dir.display());
    }
    if app_dir.join(LOCK_FILE_NAME).is_file() {
        rel_set.insert(LOCK_FILE_NAME.into());
    }
    let rel_files: Vec<String> = rel_set.into_iter().collect();

    let mut count = 0usize;
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut writer = ZipWriter::new(&mut cursor);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for rel in &rel_files {
            writer.start_file(rel, opts)?;
            let src_path = app_dir.join(rel);
            if transpiler::is_script_path(&src_path) && !manifest.is_raw_path(Path::new(rel)) {
                let raw = fs::read_to_string(&src_path)?;
                let js =
                    transpiler::transpile_source(Path::new(rel), &raw, &cfg).map_err(|diags| {
                        let msg = diags
                            .iter()
                            .map(|d| format!("{}:{}:{}: {}", d.file, d.line, d.col, d.message))
                            .collect::<Vec<_>>()
                            .join("; ");
                        anyhow!("script syntax error while packing: {msg}")
                    })?;
                writer.write_all(js.as_bytes())?;
            } else {
                writer.write_all(&fs::read(&src_path)?)?;
            }
            count += 1;
        }

        // Embed mirrored offline npm ESM packages under `__pkg__/`
        if let Some(ref lock) = lock_opt {
            let pkg_dir = app_dir.join(PKG_SUBDIR);
            for fname in lock.files.keys() {
                let src = pkg_dir.join(fname);
                if src.is_file() {
                    writer.start_file(format!("__pkg__/{fname}"), opts)?;
                    writer.write_all(&fs::read(&src)?)?;
                    count += 1;
                }
            }
        }
        writer.finish()?;
    }

    let bytes = cursor.into_inner();
    let digest = hex::encode(Sha256::digest(&bytes));
    Ok((bytes, digest, count, reach.warnings))
}

#[cfg(feature = "dev-cli")]
pub fn build_trailer(offset: u64, pak_bytes: &[u8]) -> [u8; TRAILER_LEN] {
    let hash = Sha256::digest(pak_bytes);
    let mut trailer = [0u8; TRAILER_LEN];
    trailer[0..8].copy_from_slice(TRAILER_MAGIC);
    trailer[8..16].copy_from_slice(&offset.to_le_bytes());
    trailer[16..24].copy_from_slice(&(pak_bytes.len() as u64).to_le_bytes());
    trailer[24..32].copy_from_slice(&hash[0..8]);
    trailer
}

#[cfg(feature = "dev-cli")]
pub fn append_pak_trailer(stub_bytes: &[u8], pak_bytes: &[u8]) -> Vec<u8> {
    let mut out = stub_bytes.to_vec();
    // A signature starts at a multiple of 8. If the file ends at one, signing adds nothing between
    // the trailer and the signature.
    let end = stub_bytes.len() + pak_bytes.len() + TRAILER_LEN;
    out.resize(stub_bytes.len() + end.next_multiple_of(8) - end, 0);
    let trailer = build_trailer(out.len() as u64, pak_bytes);
    out.extend_from_slice(pak_bytes);
    out.extend_from_slice(&trailer);
    out
}

/// Reads the trailer from the end of the file, or from in front of the signature if the file was
/// signed after packing. Returns it with the position of its end.
fn find_trailer(file: &mut fs::File) -> Result<Option<([u8; TRAILER_LEN], u64)>> {
    let file_len = file.metadata()?.len();
    let mut header = Vec::new();
    file.take(4096).read_to_end(&mut header)?;
    let signature = pe::signature_start(&header).filter(|start| *start <= file_len);
    // Files packed by potto 0.9.0 and older may have been padded for signing.
    let before_signature = signature
        .into_iter()
        .flat_map(|start| (0..8).map(move |padding| start.saturating_sub(padding)));
    for end in std::iter::once(file_len).chain(before_signature) {
        let Some(start) = end.checked_sub(TRAILER_LEN as u64) else {
            continue;
        };
        let mut trailer = [0u8; TRAILER_LEN];
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut trailer)?;
        if trailer.starts_with(TRAILER_MAGIC) {
            return Ok(Some((trailer, end)));
        }
    }
    Ok(None)
}

pub fn read_pak_trailer_from_file(exe_path: &Path) -> Result<Option<PakArchive>> {
    let mut f = fs::File::open(exe_path)?;
    let Some((trailer, trailer_end)) = find_trailer(&mut f)? else {
        return Ok(None);
    };
    let offset = u64::from_le_bytes(trailer[8..16].try_into().unwrap());
    let len = u64::from_le_bytes(trailer[16..24].try_into().unwrap());
    let end = offset
        .checked_add(len)
        .and_then(|end| end.checked_add(TRAILER_LEN as u64));
    if end != Some(trailer_end) {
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

#[cfg(all(test, feature = "dev-cli"))]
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

    #[test]
    fn finds_the_app_in_a_signed_executable() {
        let dir = std::env::temp_dir().join(format!("potto-pak-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("app.toml"), "id = \"dev.potto.t\"\nname = \"T\"\n").unwrap();
        fs::write(dir.join("index.html"), "<h1>packed</h1>").unwrap();
        let (pak, _, _) = pack_directory(&dir).unwrap();
        let exe_path = dir.join("test.exe");
        let read = |exe: &[u8]| {
            fs::write(&exe_path, exe).unwrap();
            read_pak_trailer_from_file(&exe_path)
        };

        for magic in [0x10b, 0x20b] {
            let stub = pe::sample(magic);
            assert!(read(&stub).unwrap().is_none());
            let mut signed_stub = stub.clone();
            pe::sign(&mut signed_stub);
            assert!(read(&signed_stub).unwrap().is_none());

            let mut exe = append_pak_trailer(&stub, &pak);
            assert_eq!(exe.len() % 8, 0);
            pe::sign(&mut exe);
            assert_eq!(read(&exe).unwrap().unwrap().file_count(), 2);

            // As older versions did it: without regard for alignment.
            for padding in 0..8 {
                let mut exe = [&stub[..], &vec![0; padding]].concat();
                let trailer = build_trailer(exe.len() as u64, &pak);
                exe.extend_from_slice(&pak);
                exe.extend_from_slice(&trailer);
                pe::sign(&mut exe);
                assert_eq!(read(&exe).unwrap().unwrap().file_count(), 2, "{padding}");
            }
        }

        let mut damaged = append_pak_trailer(&pe::sample(0x20b), &pak);
        let len_field = damaged.len() - TRAILER_LEN + 16;
        damaged[len_field..len_field + 8].fill(0xff);
        assert!(read(&damaged).is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}
