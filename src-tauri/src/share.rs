use std::cell::RefCell;
use std::path::PathBuf;
use tauri::{AppHandle, Manager};
use windows::core::{factory, Interface, Result, HSTRING};
use windows::ApplicationModel::DataTransfer::{
    DataPackage, DataRequestedEventArgs, DataTransferManager,
};
use windows::Foundation::TypedEventHandler;
use windows::Storage::{IStorageItem, StorageFile};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Shell::IDataTransferManagerInterop;
use windows_collections::IIterable;

// DataTransferManager belongs to the window's UI thread. Keep only the current
// request registered, including when the preceding share sheet was dismissed.
thread_local! {
    static REQUEST: RefCell<Option<(DataTransferManager, i64)>> = const { RefCell::new(None) };
}

async fn file_package(path: &std::path::Path) -> Result<DataPackage> {
    let file = StorageFile::GetFileFromPathAsync(&HSTRING::from(path.as_os_str()))?.await?;
    let items = IIterable::<IStorageItem>::from(vec![Some(file.cast()?)]);
    let package = DataPackage::new()?;
    package.Properties()?.SetTitle(&file.Name()?)?;
    package.SetStorageItemsReadOnly(&items)?;
    Ok(package)
}

fn show_for_window(hwnd: HWND, package: DataPackage) -> Result<()> {
    let interop = factory::<DataTransferManager, IDataTransferManagerInterop>()?;
    let manager: DataTransferManager = unsafe { interop.GetForWindow(hwnd)? };
    if let Some((previous, token)) = REQUEST.take() {
        previous.RemoveDataRequested(token)?;
    }
    let handler =
        TypedEventHandler::<DataTransferManager, DataRequestedEventArgs>::new(move |_, args| {
            args.ok()?.Request()?.SetData(&package)
        });
    let token = manager.DataRequested(&handler)?;
    if let Err(err) = unsafe { interop.ShowShareUIForWindow(hwnd) } {
        let _ = manager.RemoveDataRequested(token);
        return Err(err);
    }
    REQUEST.set(Some((manager, token)));
    Ok(())
}

pub async fn show(app: &AppHandle, path: PathBuf) -> std::result::Result<(), String> {
    let window = app.get_webview_window("main").ok_or("主窗口不可用")?;
    let package = file_package(&path)
        .await
        .map_err(|e| format!("无法读取共享文件: {e}"))?;
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.run_on_main_thread(move || {
        let result = window.hwnd().map_err(|e| e.to_string()).and_then(|hwnd| {
            show_for_window(hwnd, package).map_err(|e| format!("无法打开系统共享: {e}"))
        });
        let _ = tx.send(result);
    })
    .map_err(|e| e.to_string())?;
    rx.await.map_err(|_| "共享窗口已关闭".to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::ApplicationModel::DataTransfer::StandardDataFormats;

    #[tokio::test]
    async fn share_package_contains_only_the_chosen_local_file() -> Result<()> {
        let name = format!("下载 ({}).txt", uuid::Uuid::new_v4());
        let path = std::env::temp_dir().join(&name);
        std::fs::write(&path, "test").unwrap();
        let view = file_package(&path).await?.GetView()?;
        let items = view.GetStorageItemsAsync()?.await?;
        assert_eq!(items.Size()?, 1);
        // WinRT expands 8.3 aliases that can appear in the runner's TEMP path.
        let shared = PathBuf::from(items.GetAt(0)?.Path()?.to_os_string());
        assert_eq!(shared.canonicalize().unwrap(), path.canonicalize().unwrap());
        assert_eq!(view.Properties()?.Title()?, HSTRING::from(name.as_str()));
        assert!(!view.Contains(&StandardDataFormats::Text()?)?);
        assert!(!view.Contains(&StandardDataFormats::WebLink()?)?);
        std::fs::remove_file(&path).unwrap();
        assert!(file_package(&path).await.is_err());
        Ok(())
    }
}
