//! The few fields of a Windows executable that packing has to know.

/// Finds the optional header. Returns where it is and where its data directories start.
fn optional_header(exe: &[u8]) -> Option<(usize, usize)> {
    if !exe.starts_with(b"MZ") {
        return None;
    }
    let pe = u32_at(exe, 0x3c)? as usize;
    if exe.get(pe..pe.checked_add(4)?)? != b"PE\0\0" {
        return None;
    }
    let header = pe + 24;
    match exe.get(header..header + 2)? {
        [0x0b, 0x01] => Some((header, header + 96)),  // 32-bit
        [0x0b, 0x02] => Some((header, header + 112)), // 64-bit
        _ => None,
    }
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    let field = bytes.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes(field.try_into().ok()?))
}

/// Where the directory entry of the signature is. The entry holds a position in the file and a size.
fn signature_entry(exe: &[u8]) -> Option<usize> {
    let (_, directories) = optional_header(exe)?;
    let count = u32_at(exe, directories - 4)?;
    (count > 4).then_some(directories + 4 * 8)
}

/// Where in the file its signature starts, if it has one. The start of the file is enough to tell.
pub fn signature_start(exe: &[u8]) -> Option<u64> {
    let start = u32_at(exe, signature_entry(exe)?)?;
    (start != 0).then_some(u64::from(start))
}

/// Has Windows run the executable without a console window. Returns whether it is an executable.
#[cfg(feature = "dev-cli")]
pub fn make_windowed(exe: &mut [u8]) -> bool {
    const IMAGE_SUBSYSTEM_WINDOWS_GUI: u16 = 2;
    let subsystem =
        optional_header(exe).and_then(|(header, _)| exe.get_mut(header + 68..header + 70));
    match subsystem {
        Some(subsystem) => {
            subsystem.copy_from_slice(&IMAGE_SUBSYSTEM_WINDOWS_GUI.to_le_bytes());
            true
        }
        None => false,
    }
}

/// Removes a signature, which is not valid any more after a change to the file.
#[cfg(feature = "dev-cli")]
pub fn remove_signature(exe: &mut Vec<u8>) {
    let (Some(entry), Some(start)) = (signature_entry(exe), signature_start(exe)) else {
        return;
    };
    let size = u32_at(exe, entry + 4).map_or(0, u64::from);
    if start + size == exe.len() as u64 {
        exe.truncate(start as usize);
    }
    exe[entry..entry + 8].fill(0);
}

/// A console program that does nothing, for tests.
#[cfg(all(test, feature = "dev-cli"))]
pub fn sample(magic: u16) -> Vec<u8> {
    let directories = if magic == 0x20b { 112 } else { 96 };
    let mut exe = vec![0u8; 0x80 + 24 + directories + 16 * 8 + 5];
    exe[..2].copy_from_slice(b"MZ");
    exe[0x3c] = 0x80;
    exe[0x80..0x84].copy_from_slice(b"PE\0\0");
    let header = 0x80 + 24;
    exe[header..header + 2].copy_from_slice(&magic.to_le_bytes());
    exe[header + 68] = 3;
    exe[header + directories - 4] = 16;
    exe
}

/// Does to an executable what `signtool` does.
#[cfg(all(test, feature = "dev-cli"))]
pub fn sign(exe: &mut Vec<u8>) {
    exe.resize(exe.len().next_multiple_of(8), 0);
    let start = exe.len() as u32;
    let certificate = [0x5au8; 1208];
    exe.extend_from_slice(&certificate);
    let entry = signature_entry(exe).unwrap();
    exe[entry..entry + 4].copy_from_slice(&start.to_le_bytes());
    exe[entry + 4..entry + 8].copy_from_slice(&(certificate.len() as u32).to_le_bytes());
}

#[cfg(all(test, feature = "dev-cli"))]
mod tests {
    use super::*;

    #[test]
    fn turns_a_console_program_into_a_windowed_one() {
        for magic in [0x10b, 0x20b] {
            let mut exe = sample(magic);
            assert!(make_windowed(&mut exe));
            assert_eq!(exe[0x80 + 24 + 68..][..2], [2, 0]);
        }
        for other in [
            &b""[..],
            b"MZ",
            b"\xcf\xfa\xed\xfe rest of a Mach-O file",
            &[0x4d; 200],
        ] {
            assert!(!make_windowed(&mut other.to_vec()));
        }
        let mut endless = b"MZ".to_vec();
        endless.resize(0x40, 0xff);
        assert!(!make_windowed(&mut endless));
        assert_eq!(signature_start(&endless), None);
    }

    #[test]
    fn finds_and_removes_a_signature() {
        for magic in [0x10b, 0x20b] {
            let unsigned = sample(magic);
            assert_eq!(signature_start(&unsigned), None);
            let mut exe = unsigned.clone();
            sign(&mut exe);
            let aligned = unsigned.len().next_multiple_of(8);
            assert_eq!(signature_start(&exe), Some(aligned as u64));
            remove_signature(&mut exe);
            assert_eq!(signature_start(&exe), None);
            assert_eq!(exe.len(), aligned);
            assert_eq!(exe[..unsigned.len()], unsigned);
        }
    }
}
