//! Signs a macOS app and the programs in it. A signature covers everything inside, so the parts come
//! before the whole.

use anyhow::{bail, Context, Result};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct Signer<'a> {
    identity: &'a str,
    /// Whether Apple has to accept the result, and not just this Mac.
    for_distribution: bool,
}

impl<'a> Signer<'a> {
    /// `-` stands for a signature without an identity, which is enough to run the app on this Mac.
    pub fn new(identity: &'a str) -> Self {
        Self {
            identity,
            for_distribution: identity != "-",
        }
    }

    /// Signs the app, whose sidecars must be signed already.
    pub fn sign_app(&self, app: &Path) -> Result<()> {
        self.sign_code(app, None)?;
        let mut verify = Command::new("codesign");
        verify.args(["--verify", "--deep", "--strict"]).arg(app);
        run(verify, "the signature is not valid")
    }

    pub fn sign_disk_image(&self, image: &Path) -> Result<()> {
        let mut codesign = Command::new("codesign");
        codesign.args(["--force", "--timestamp", "--sign", self.identity]);
        run(codesign.arg(image), "cannot sign the disk image")
    }

    /// Signs a sidecar, which is a program or a directory.
    pub fn sign_sidecar(&self, sidecar: &Path, entitlements: Option<&Path>) -> Result<()> {
        if !sidecar.is_dir() {
            return self.sign_code(sidecar, entitlements);
        }
        let mut found = Vec::new();
        find_code(&sidecar.canonicalize()?, &mut found)?;
        for code in found {
            self.sign_code(&code.path, entitlements.filter(|_| code.is_program))?;
        }
        Ok(())
    }

    fn sign_code(&self, path: &Path, entitlements: Option<&Path>) -> Result<()> {
        let mut codesign = Command::new("codesign");
        codesign.args(["--force", "--sign", self.identity]);
        if self.for_distribution {
            // Notarization requires the hardened runtime. It stops programs like Node, which
            // generate code, unless they have the entitlements they were built with.
            codesign.args(["--timestamp", "--options", "runtime"]);
            if entitlements.is_none() {
                codesign.arg("--preserve-metadata=entitlements");
            }
        }
        if let Some(entitlements) = entitlements {
            codesign.arg("--entitlements").arg(entitlements);
        }
        run(codesign.arg(path), "cannot sign the app")
    }
}

fn run(mut command: impl std::borrow::BorrowMut<Command>, failure: &str) -> Result<()> {
    let output = command
        .borrow_mut()
        .output()
        .context("cannot run codesign")?;
    if !output.status.success() {
        bail!(
            "{failure}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

struct Code {
    path: PathBuf,
    is_program: bool,
}

/// Finds everything in a directory that has a signature of its own, parts before the whole.
fn find_code(directory: &Path, found: &mut Vec<Code>) -> Result<()> {
    let mut entries: Vec<_> = fs::read_dir(directory)?.collect::<Result<_, _>>()?;
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            find_code(&path, found)?;
            if let Some(main) = main_executable(&path) {
                // To codesign, the main executable is the bundle, which is not complete before its
                // other parts are signed.
                found.retain(|code| code.path != main);
                let is_program = path
                    .extension()
                    .is_some_and(|kind| kind == "app" || kind == "appex" || kind == "xpc");
                found.push(Code { path, is_program });
            }
        } else if kind.is_file() {
            if let Some(file_type) = mach_o_type(&path) {
                const MH_EXECUTE: u32 = 2;
                let is_program = file_type == MH_EXECUTE;
                found.push(Code { path, is_program });
            }
        }
    }
    Ok(())
}

/// The main executable of a directory that is a bundle.
fn main_executable(directory: &Path) -> Option<PathBuf> {
    let extension = directory.extension()?.to_str()?;
    if !["app", "appex", "bundle", "framework", "plugin", "xpc"].contains(&extension) {
        return None;
    }
    [
        ("Contents/Info.plist", "Contents/MacOS"),
        ("Resources/Info.plist", ""),
        ("Info.plist", ""),
    ]
    .iter()
    .map(|(info, executables)| (directory.join(info), directory.join(executables)))
    .find(|(info, _)| info.is_file())
    .and_then(|(info, executables)| {
        let output = Command::new("plutil")
            .args(["-extract", "CFBundleExecutable", "raw", "-o", "-"])
            .arg(info)
            .output()
            .ok()
            .filter(|output| output.status.success())?;
        let name = String::from_utf8(output.stdout).ok()?;
        // In a framework this is a link to the current version.
        executables.join(name.trim()).canonicalize().ok()
    })
}

/// The file type from the header of a Mach-O file.
fn mach_o_type(path: &Path) -> Option<u32> {
    let mut file = fs::File::open(path).ok()?;
    let mut read = |at: u64| {
        let mut word = [0u8; 4];
        file.seek(SeekFrom::Start(at)).ok()?;
        file.read_exact(&mut word).ok()?;
        Some(word)
    };
    let mut header = 0;
    if read(0)? == [0xca, 0xfe, 0xba, 0xbe] {
        // Code for several processors. A Java class starts the same, but has its version in place
        // of their number, which is 45 at least.
        if u32::from_be_bytes(read(4)?) >= 45 {
            return None;
        }
        header = u64::from(u32::from_be_bytes(read(16)?));
    }
    let file_type = read(header + 12)?;
    match read(header)? {
        [0xce | 0xcf, 0xfa, 0xed, 0xfe] => Some(u32::from_le_bytes(file_type)),
        [0xfe, 0xed, 0xfa, 0xce | 0xcf] => Some(u32::from_be_bytes(file_type)),
        _ => None,
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    const JIT: &str = "com.apple.security.cs.allow-jit";

    fn plist(key: &str, value: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict><key>{key}</key>{value}</dict></plist>"#
        )
    }

    fn entitlements(path: &Path) -> String {
        let output = Command::new("codesign")
            .args(["-d", "--entitlements", "-", "--xml"])
            .arg(path)
            .output()
            .unwrap();
        String::from_utf8(output.stdout).unwrap()
    }

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("potto-sign-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    #[test]
    fn signs_the_parts_of_a_sidecar_before_the_whole() {
        let dir = temp_dir();
        let program = fs::read("/usr/bin/true").unwrap();
        let info = |name: &str| plist("CFBundleExecutable", &format!("<string>{name}</string>"));
        let java_class = b"\xca\xfe\xba\xbe\x00\x00\x00\x34\x00\x10 not Mach-O";
        for (path, content) in [
            ("bin/tool", &program[..]),
            ("lib/Main.class", java_class),
            // The helpers come after the main executables, which are not complete without them.
            ("Bar.app/Contents/Info.plist", info("Bar").as_bytes()),
            ("Bar.app/Contents/MacOS/Bar", &program),
            ("Bar.app/Contents/MacOS/helper", &program),
            ("Foo.framework/Versions/A/Foo", &program),
            ("Foo.framework/Versions/A/Helpers/tool", &program),
            (
                "Foo.framework/Versions/A/Resources/Info.plist",
                info("Foo").as_bytes(),
            ),
        ] {
            let path = dir.join("kit").join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        let framework = dir.join("kit/Foo.framework");
        symlink("A", framework.join("Versions/Current")).unwrap();
        for name in ["Foo", "Helpers", "Resources"] {
            symlink(format!("Versions/Current/{name}"), framework.join(name)).unwrap();
        }
        let jit = dir.join("jit.plist");
        fs::write(&jit, plist(JIT, "<true/>")).unwrap();

        let kit = dir.join("kit");
        Signer::new("-").sign_sidecar(&kit, Some(&jit)).unwrap();
        for code in [
            "bin/tool",
            "Bar.app",
            "Bar.app/Contents/MacOS/helper",
            "Foo.framework",
            "Foo.framework/Helpers/tool",
        ] {
            let mut verify = Command::new("codesign");
            verify.args(["--verify", "--deep", "--strict"]);
            run(verify.arg(kit.join(code)), code).unwrap();
        }
        assert!(entitlements(&kit.join("bin/tool")).contains(JIT));
        assert!(entitlements(&kit.join("Bar.app")).contains(JIT));
        assert!(!entitlements(&framework).contains(JIT));
        assert_eq!(mach_o_type(&kit.join("lib/Main.class")), None);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn programs_keep_their_entitlements_in_a_distributed_app() {
        let dir = temp_dir();
        let tool = dir.join("tool");
        fs::copy("/usr/bin/true", &tool).unwrap();
        let jit = dir.join("jit.plist");
        fs::write(&jit, plist(JIT, "<true/>")).unwrap();
        Signer::new("-").sign_sidecar(&tool, Some(&jit)).unwrap();

        let distribution = Signer {
            identity: "-",
            for_distribution: true,
        };
        distribution.sign_sidecar(&tool, None).unwrap();
        assert!(entitlements(&tool).contains(JIT));

        let error = Signer::new("No Such Identity")
            .sign_sidecar(&tool, None)
            .unwrap_err()
            .to_string();
        // What codesign says about it depends on the keychain.
        let reason = error.strip_prefix("cannot sign the app: ");
        assert!(reason.is_some_and(|reason| !reason.is_empty()), "{error}");
        fs::remove_dir_all(dir).unwrap();
    }
}
