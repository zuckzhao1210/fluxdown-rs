//! Windows shell operations run on a blocking worker, never on the UI thread.
use std::collections::HashSet;
use std::path::Path;

#[cfg(windows)]
pub use platform::*;

#[cfg(windows)]
mod platform {
    use super::*;
    use std::fs::{self, OpenOptions};
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use std::path::PathBuf;
    use windows::core::{Result as WinResult, HSTRING};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::UI::Shell::*;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };

    // Paths, size and original name alone cannot distinguish different downloads.
    pub fn stamp(path: &Path) -> Option<String> {
        if !fs::symlink_metadata(path).ok()?.is_file() {
            return None;
        }
        let f = OpenOptions::new().access_mode(0).open(path).ok()?;
        let mut i: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        if unsafe { GetFileInformationByHandle(f.as_raw_handle(), &mut i) } == 0 {
            return None;
        }
        let pair = |h: u32, l: u32| (u64::from(h) << 32) | u64::from(l);
        let index = pair(i.nFileIndexHigh, i.nFileIndexLow);
        if index == 0 {
            return None;
        }
        Some(format!(
            "{:x}:{:x}:{:x}:{:x}:{:x}",
            i.dwVolumeSerialNumber,
            index,
            pair(
                i.ftCreationTime.dwHighDateTime,
                i.ftCreationTime.dwLowDateTime
            ),
            pair(
                i.ftLastWriteTime.dwHighDateTime,
                i.ftLastWriteTime.dwLowDateTime
            ),
            pair(i.nFileSizeHigh, i.nFileSizeLow)
        ))
    }

    struct Apartment;
    impl Apartment {
        fn enter() -> Result<Self, String> {
            unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok() }
                .map_err(|e| format!("无法初始化回收站服务：{e}"))?;
            Ok(Self)
        }
    }
    impl Drop for Apartment {
        fn drop(&mut self) {
            unsafe { CoUninitialize() }
        }
    }

    fn item_path(item: &IShellItem) -> Option<PathBuf> {
        unsafe {
            let raw = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
            let path = raw.to_string().ok().map(PathBuf::from);
            CoTaskMemFree(Some(raw.0.cast()));
            path
        }
    }

    fn visit(mut check: impl FnMut(&IShellItem, &str) -> bool) -> WinResult<()> {
        unsafe {
            let bin: IShellItem =
                SHGetKnownFolderItem(&FOLDERID_RecycleBinFolder, KF_FLAG_DEFAULT, None)?;
            let items: IEnumShellItems = bin.BindToHandler(None, &BHID_EnumItems)?;
            loop {
                let mut row = [None];
                items.Next(&mut row, None)?;
                let Some(item) = row[0].take() else { break };
                let Some(id) = item_path(&item).and_then(|p| stamp(&p)) else {
                    continue;
                };
                if check(&item, &id) {
                    break;
                }
            }
        }
        Ok(())
    }

    pub fn available(wanted: &HashSet<String>) -> Result<HashSet<String>, String> {
        let _apt = Apartment::enter()?;
        let mut found = HashSet::new();
        visit(|_, id| {
            if wanted.contains(id) {
                found.insert(id.to_owned());
            }
            found.len() == wanted.len()
        })
        .map_err(|e| format!("无法读取回收站：{e}"))?;
        Ok(found)
    }

    fn operate(item: &IShellItem, target: Option<&Path>) -> WinResult<bool> {
        unsafe {
            let op: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER)?;
            let silent = FOF_NOCONFIRMATION | FOF_NOERRORUI | FOF_SILENT | FOFX_EARLYFAILURE;
            if let Some(path) = target {
                let folder: IShellItem = SHCreateItemFromParsingName(
                    &HSTRING::from(path.parent().unwrap().as_os_str()),
                    None,
                )?;
                op.SetOperationFlags(silent | FOF_RENAMEONCOLLISION)?;
                op.MoveItem(
                    item,
                    &folder,
                    &HSTRING::from(path.file_name().unwrap()),
                    None,
                )?;
            } else {
                op.SetOperationFlags(silent | FOFX_RECYCLEONDELETE | FOF_ALLOWUNDO)?;
                op.DeleteItem(item, None)?;
            }
            op.PerformOperations()?;
            Ok(!op.GetAnyOperationsAborted()?.as_bool())
        }
    }

    pub fn recycle(path: &Path, expected: &str) -> Result<(), String> {
        let _apt = Apartment::enter()?;
        if stamp(path).as_deref() != Some(expected) {
            return Err("原文件已变化，未移入回收站".into());
        }
        let item: IShellItem =
            unsafe { SHCreateItemFromParsingName(&HSTRING::from(path.as_os_str()), None) }
                .map_err(|e| format!("无法读取原文件：{e}"))?;
        // On volumes that silently bypass the recycle bin a spare link keeps the bytes safe.
        let backup = path.with_file_name(format!(".fluxdown-{}.bak", uuid::Uuid::new_v4()));
        fs::hard_link(path, &backup).map_err(|e| format!("无法保护原文件，已取消回收：{e}"))?;
        if stamp(&backup).as_deref() != Some(expected) || stamp(path).as_deref() != Some(expected) {
            return Err(format!(
                "文件已变化，未执行回收，备份位于 {}",
                backup.display()
            ));
        }
        let result = operate(&item, None);
        let recycled = if path.exists() {
            false
        } else {
            let mut found = false;
            let _ = visit(|_, id| {
                found = id == expected;
                found
            });
            found
        };
        if !recycled && stamp(path).as_deref() != Some(expected) {
            fs::hard_link(&backup, path)
                .map_err(|e| format!("无法还原原路径，文件保存在 {}：{e}", backup.display()))?;
        }
        fs::remove_file(&backup).map_err(|e| format!("无法清理备份 {}：{e}", backup.display()))?;
        if recycled {
            return Ok(());
        }
        result.map_err(|e| format!("移入回收站失败，已保留原文件：{e}"))?;
        Err("系统未确认回收，已保留原文件".into())
    }

    pub fn restore(expected: &str, path: &Path) -> Result<(), String> {
        let _apt = Apartment::enter()?;
        let mut source = None;
        visit(|item, id| {
            if id != expected {
                return false;
            }
            source = Some(item.clone());
            true
        })
        .map_err(|e| format!("无法访问回收站：{e}"))?;
        let item = source.ok_or("回收站中找不到原文件，请重新下载")?;
        let dir = path.parent().ok_or("原目录无效")?;
        fs::create_dir_all(dir).map_err(|e| format!("无法创建恢复目录：{e}"))?;
        if path.exists() {
            return Err("路径已被占用，请重试".into());
        }
        let done = operate(&item, Some(path)).map_err(|e| format!("还原文件失败：{e}"))?;
        if !done || stamp(path).as_deref() != Some(expected) {
            return Err("无法确认已还原，请检查原目录".into());
        }
        Ok(())
    }
}

#[cfg(not(windows))]
pub fn stamp(_path: &Path) -> Option<String> {
    None
}
#[cfg(not(windows))]
pub fn available(_: &HashSet<String>) -> Result<HashSet<String>, String> {
    Ok(HashSet::new())
}
#[cfg(not(windows))]
pub fn restore(_: &str, _: &Path) -> Result<(), String> {
    Err("当前平台不支持回收站".into())
}
#[cfg(not(windows))]
pub fn recycle(_: &Path, _: &str) -> Result<(), String> {
    Err("当前平台不支持回收站".into())
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    #[test]
    #[ignore = "round trip a newly generated temporary file through Windows Recycle Bin"]
    fn shell_round_trip() {
        let dir = std::env::temp_dir().join(format!("flux-bin-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("恢复 (1).txt");
        std::fs::write(&path, b"unique test file").unwrap();
        let key = stamp(&path).unwrap();
        recycle(&path, &key).unwrap();
        assert!(!path.exists());
        assert!(available(&HashSet::from([key.clone()]))
            .unwrap()
            .contains(&key));
        std::fs::write(&path, b"other file").unwrap();
        assert!(restore(&key, &path).is_err());
        let target = dir.join("恢复 (2).txt");
        restore(&key, &target).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"unique test file");
        assert_eq!(std::fs::read(&path).unwrap(), b"other file");
        std::fs::remove_file(target).unwrap();
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }
}
