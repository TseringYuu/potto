use std::path::Path;

/// Moves a file or directory to the system trash. On error it is still where it was: some volumes
/// have no trash, and deleting for good is only ever done through `fs.remove`.
pub fn move_to_trash(path: &Path) -> Result<(), String> {
    recycle(path).map_err(|reason| {
        format!(
            "could not move '{}' to the trash ({reason}); nothing was deleted",
            path.display()
        )
    })
}

#[cfg(target_os = "macos")]
fn recycle(path: &Path) -> Result<(), String> {
    use objc2_foundation::{NSFileManager, NSString, NSURL};
    let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
    NSFileManager::defaultManager()
        .trashItemAtURL_resultingItemURL_error(&url, None)
        .map_err(|error| error.localizedDescription().to_string())?;
    // It reports success for protected files too, after merely copying them to the trash.
    if path.symlink_metadata().is_ok() {
        return Err("the system does not let go of it".into());
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn recycle(path: &Path) -> Result<(), String> {
    windows_shell::recycle(path).map_err(|error| error.message())
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn recycle(_path: &Path) -> Result<(), String> {
    Err("no trash on this system".into())
}

#[cfg(target_os = "windows")]
mod windows_shell {
    use std::path::Path;
    use windows::Win32::Foundation::E_ABORT;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_APARTMENTTHREADED,
        COINIT_DISABLE_OLE1DDE,
    };
    use windows::Win32::UI::Shell::{
        FileOperation, IFileOperation, IFileOperationProgressSink, IFileOperationProgressSink_Impl,
        IShellItem, SHCreateItemFromParsingName, FOFX_ADDUNDORECORD, FOFX_RECYCLEONDELETE,
        FOF_NO_UI, TSF_DELETE_RECYCLE_IF_POSSIBLE,
    };
    use windows_core::{implement, Error, Ref, Result, HRESULT, HSTRING, PCWSTR};

    pub fn recycle(path: &Path) -> Result<()> {
        // SAFETY: COM is initialized on this thread for as long as its objects live.
        unsafe {
            let initialized =
                CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE).is_ok();
            let outcome = recycle_with_shell(path);
            if initialized {
                CoUninitialize();
            }
            outcome
        }
    }

    unsafe fn recycle_with_shell(path: &Path) -> Result<()> {
        let operation: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_ALL)?;
        operation.SetOperationFlags(FOF_NO_UI | FOFX_ADDUNDORECORD | FOFX_RECYCLEONDELETE)?;
        let item: IShellItem = SHCreateItemFromParsingName(&HSTRING::from(shell_path(path)), None)?;
        let sink: IFileOperationProgressSink = OnlyRecycle.into();
        operation.DeleteItem(&item, &sink)?;
        operation.PerformOperations()?;
        if operation.GetAnyOperationsAborted()?.as_bool() {
            return Err(Error::from_hresult(E_ABORT));
        }
        Ok(())
    }

    /// The shell does not take the `\\?\` form that canonical paths have.
    fn shell_path(path: &Path) -> String {
        let path = path.to_string_lossy();
        if let Some(share) = path.strip_prefix(r"\\?\UNC\") {
            format!(r"\\{share}")
        } else {
            path.strip_prefix(r"\\?\").unwrap_or(&path).to_string()
        }
    }

    /// Stops the operation when Windows is about to delete for good: the file is too big for the
    /// Recycle Bin, or the drive has none. Without it, `FOF_NO_UI` answers "yes" to that question.
    #[implement(IFileOperationProgressSink)]
    struct OnlyRecycle;

    impl IFileOperationProgressSink_Impl for OnlyRecycle_Impl {
        fn PreDeleteItem(&self, flags: u32, _: Ref<IShellItem>) -> Result<()> {
            if flags & TSF_DELETE_RECYCLE_IF_POSSIBLE.0 as u32 == 0 {
                return Err(Error::new(E_ABORT, "the Recycle Bin cannot take it"));
            }
            Ok(())
        }

        fn PostDeleteItem(
            &self,
            _: u32,
            _: Ref<IShellItem>,
            outcome: HRESULT,
            _: Ref<IShellItem>,
        ) -> Result<()> {
            outcome.ok()
        }

        fn StartOperations(&self) -> Result<()> {
            Ok(())
        }
        fn FinishOperations(&self, _: HRESULT) -> Result<()> {
            Ok(())
        }
        fn PreRenameItem(&self, _: u32, _: Ref<IShellItem>, _: &PCWSTR) -> Result<()> {
            Ok(())
        }
        fn PostRenameItem(
            &self,
            _: u32,
            _: Ref<IShellItem>,
            _: &PCWSTR,
            _: HRESULT,
            _: Ref<IShellItem>,
        ) -> Result<()> {
            Ok(())
        }
        fn PreMoveItem(
            &self,
            _: u32,
            _: Ref<IShellItem>,
            _: Ref<IShellItem>,
            _: &PCWSTR,
        ) -> Result<()> {
            Ok(())
        }
        fn PostMoveItem(
            &self,
            _: u32,
            _: Ref<IShellItem>,
            _: Ref<IShellItem>,
            _: &PCWSTR,
            _: HRESULT,
            _: Ref<IShellItem>,
        ) -> Result<()> {
            Ok(())
        }
        fn PreCopyItem(
            &self,
            _: u32,
            _: Ref<IShellItem>,
            _: Ref<IShellItem>,
            _: &PCWSTR,
        ) -> Result<()> {
            Ok(())
        }
        fn PostCopyItem(
            &self,
            _: u32,
            _: Ref<IShellItem>,
            _: Ref<IShellItem>,
            _: &PCWSTR,
            _: HRESULT,
            _: Ref<IShellItem>,
        ) -> Result<()> {
            Ok(())
        }
        fn PreNewItem(&self, _: u32, _: Ref<IShellItem>, _: &PCWSTR) -> Result<()> {
            Ok(())
        }
        fn PostNewItem(
            &self,
            _: u32,
            _: Ref<IShellItem>,
            _: &PCWSTR,
            _: &PCWSTR,
            _: u32,
            _: HRESULT,
            _: Ref<IShellItem>,
        ) -> Result<()> {
            Ok(())
        }
        fn UpdateProgress(&self, _: u32, _: u32) -> Result<()> {
            Ok(())
        }
        fn ResetTimer(&self) -> Result<()> {
            Ok(())
        }
        fn PauseTimer(&self) -> Result<()> {
            Ok(())
        }
        fn ResumeTimer(&self) -> Result<()> {
            Ok(())
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn shell_paths_have_no_verbatim_prefix() {
            assert_eq!(shell_path(Path::new(r"\\?\C:\a\b.txt")), r"C:\a\b.txt");
            assert_eq!(shell_path(Path::new(r"\\?\UNC\srv\s\b")), r"\\srv\s\b");
            assert_eq!(shell_path(Path::new(r"C:\a")), r"C:\a");
        }

        #[test]
        fn a_file_is_recycled_or_left_alone() {
            let name = format!("potto-trash-{}.txt", uuid::Uuid::new_v4().simple());
            let file = std::env::temp_dir().join(name);
            std::fs::write(&file, "x").unwrap();
            let outcome = recycle(&file.canonicalize().unwrap());
            assert_eq!(outcome.is_ok(), !file.exists(), "{outcome:?}");
            let _ = std::fs::remove_file(file);
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn what_cannot_be_trashed_stays_and_says_why() {
        use std::fs::{self, Permissions};
        use std::os::unix::fs::PermissionsExt;
        let name = format!("potto-trash-{}", uuid::Uuid::new_v4().simple());
        let dir = std::env::temp_dir().join(name);
        fs::create_dir_all(&dir).unwrap();
        let kept = dir.join("kept.txt");
        fs::write(&kept, "x").unwrap();
        fs::set_permissions(&dir, Permissions::from_mode(0o555)).unwrap();

        let outcome = move_to_trash(&kept);

        fs::set_permissions(&dir, Permissions::from_mode(0o755)).unwrap();
        let error = outcome.unwrap_err();
        assert!(error.contains("nothing was deleted"), "{error}");
        assert_eq!(fs::read_to_string(&kept).unwrap(), "x");
        let _ = fs::remove_dir_all(dir);
    }
}
