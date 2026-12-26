use crate::model::PostAction;
use std::path::Path;

#[cfg(windows)]
mod imp {
    use super::*;
    use std::ffi::OsStr;
    use std::fs;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::{LocalFree, HLOCAL, HWND};
    use windows_sys::Win32::Networking::WinHttp::{
        WinHttpGetIEProxyConfigForCurrentUser, WinHttpGetProxyForUrl, WinHttpOpen,
        WinHttpCloseHandle, WINHTTP_ACCESS_TYPE_NO_PROXY, WINHTTP_AUTOPROXY_OPTIONS,
        WINHTTP_AUTO_DETECT_TYPE_DHCP, WINHTTP_AUTO_DETECT_TYPE_DNS_A,
        WINHTTP_CURRENT_USER_IE_PROXY_CONFIG, WINHTTP_PROXY_INFO,
    };
    use windows_sys::Win32::Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    use windows_sys::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, GetClipboardData, GetClipboardSequenceNumber, OpenClipboard,
    };
    use windows_sys::Win32::System::Memory::{
        GetProcessHeap, GlobalLock, GlobalUnlock, HeapCompact,
    };
    use windows_sys::Win32::System::Power::SetSuspendState;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};
    use windows_sys::Win32::UI::Shell::{
        ILCreateFromPathW, ILFree, SHOpenFolderAndSelectItems,
        ShellExecuteW,
    };
    use windows_sys::Win32::System::Diagnostics::Debug::MessageBeep;
    use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONASTERISK, SW_SHOWNORMAL};

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CF_UNICODETEXT: u32 = 13;

    fn to_wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
    }

    fn path_wide(p: &Path) -> Vec<u16> {
        p.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
    }

    unsafe fn take_wide_ptr(ptr: *mut u16) -> Option<String> {
        if ptr.is_null() {
            return None;
        }
        let mut len = 0usize;
        while *ptr.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(ptr, len);
        let text = String::from_utf16_lossy(slice);
        LocalFree(ptr as HLOCAL);
        Some(text)
    }

    pub fn dpapi_encrypt(data: &[u8]) -> Result<Vec<u8>, String> {
        if data.is_empty() {
            return Ok(Vec::new());
        }
        let input = CRYPT_INTEGER_BLOB {
            cbData: data.len() as u32,
            pbData: data.as_ptr() as *mut u8,
        };
        let mut output = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: null_mut(),
        };
        let ok = unsafe {
            CryptProtectData(
                &input,
                null(),
                null(),
                null_mut(),
                null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if ok == 0 {
            return Err("DPAPI 加密失败".into());
        }
        let bytes = unsafe {
            let slice = std::slice::from_raw_parts(output.pbData, output.cbData as usize);
            let vec = slice.to_vec();
            LocalFree(output.pbData as HLOCAL);
            vec
        };
        Ok(bytes)
    }

    pub fn dpapi_decrypt(data: &[u8]) -> Result<Vec<u8>, String> {
        if data.is_empty() {
            return Ok(Vec::new());
        }
        let input = CRYPT_INTEGER_BLOB {
            cbData: data.len() as u32,
            pbData: data.as_ptr() as *mut u8,
        };
        let mut output = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: null_mut(),
        };
        let ok = unsafe {
            CryptUnprotectData(
                &input,
                null_mut(),
                null(),
                null_mut(),
                null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if ok == 0 {
            return Err("DPAPI 解密失败".into());
        }
        let bytes = unsafe {
            let slice = std::slice::from_raw_parts(output.pbData, output.cbData as usize);
            let vec = slice.to_vec();
            LocalFree(output.pbData as HLOCAL);
            vec
        };
        Ok(bytes)
    }

    pub fn parse_proxy_routes(raw: &str, target_is_https: bool) -> Vec<String> {
        let mut out = Vec::new();
        for entry in raw.split(';').map(str::trim).filter(|s| !s.is_empty()) {
            let mut chosen = entry;
            let mut is_socks = false;
            if let Some((scheme, addr)) = entry.split_once('=') {
                let s = scheme.trim().to_ascii_lowercase();
                is_socks = matches!(s.as_str(), "socks" | "socks5" | "socks5h");
                if (target_is_https && s != "https" && !is_socks)
                    || (!target_is_https && s != "http" && !is_socks)
                {
                    continue;
                }
                chosen = addr.trim();
            }
            if chosen.eq_ignore_ascii_case("DIRECT") {
                continue;
            }
            let url = if chosen.contains("://") {
                chosen.to_string()
            } else if is_socks {
                format!("socks5://{chosen}")
            } else {
                format!("http://{chosen}")
            };
            if !out.contains(&url) {
                out.push(url);
            }
        }
        out
    }

    pub fn resolve_system_proxy(target_url: &str) -> Vec<String> {
        let target_is_https = target_url.to_ascii_lowercase().starts_with("https://");
        unsafe {
            let mut ie = WINHTTP_CURRENT_USER_IE_PROXY_CONFIG {
                fAutoDetect: 0,
                lpszAutoConfigUrl: null_mut(),
                lpszProxy: null_mut(),
                lpszProxyBypass: null_mut(),
            };
            if WinHttpGetIEProxyConfigForCurrentUser(&mut ie) == 0 {
                return Vec::new();
            }
            let auto_detect = ie.fAutoDetect != 0;
            let pac_url = take_wide_ptr(ie.lpszAutoConfigUrl);
            let static_proxy = take_wide_ptr(ie.lpszProxy);
            let _bypass = take_wide_ptr(ie.lpszProxyBypass);

            if auto_detect || pac_url.is_some() {
                let agent = to_wide("FluxDown/2.0");
                let session = WinHttpOpen(
                    agent.as_ptr(),
                    WINHTTP_ACCESS_TYPE_NO_PROXY,
                    null(),
                    null(),
                    0,
                );
                if !session.is_null() {
                    let pac_w = pac_url.as_deref().map(to_wide);
                    let mut opts = WINHTTP_AUTOPROXY_OPTIONS {
                        dwFlags: if pac_w.is_some() { 0x0000_0002 } else { 0x0000_0001 },
                        dwAutoDetectFlags: WINHTTP_AUTO_DETECT_TYPE_DHCP
                            | WINHTTP_AUTO_DETECT_TYPE_DNS_A,
                        lpszAutoConfigUrl: pac_w.as_ref().map_or(null(), |v| v.as_ptr()),
                        lpvReserved: null_mut(),
                        dwReserved: 0,
                        fAutoLogonIfChallenged: 1,
                    };
                    let mut info = WINHTTP_PROXY_INFO {
                        dwAccessType: 0,
                        lpszProxy: null_mut(),
                        lpszProxyBypass: null_mut(),
                    };
                    let url_w = to_wide(target_url);
                    let ok = WinHttpGetProxyForUrl(session, url_w.as_ptr(), &mut opts, &mut info);
                    let resolved = take_wide_ptr(info.lpszProxy);
                    let _ = take_wide_ptr(info.lpszProxyBypass);
                    WinHttpCloseHandle(session);
                    if ok != 0 {
                        if let Some(p) = resolved {
                            let routes = parse_proxy_routes(&p, target_is_https);
                            if !routes.is_empty() {
                                return routes;
                            }
                        }
                    }
                }
            }

            if let Some(p) = static_proxy {
                return parse_proxy_routes(&p, target_is_https);
            }
        }
        Vec::new()
    }

    pub fn free_disk_space(dir: &Path) -> Option<u64> {
        let mut probe = dir.to_path_buf();
        while !probe.exists() {
            if !probe.pop() {
                break;
            }
        }
        let wide = path_wide(&probe);
        let mut avail: u64 = 0;
        let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, null_mut(), null_mut()) };
        if ok != 0 {
            Some(avail)
        } else {
            None
        }
    }

    pub fn clipboard_sequence() -> u32 {
        unsafe { GetClipboardSequenceNumber() }
    }

    pub fn trim_process_memory() {
        unsafe {
            let heap = GetProcessHeap();
            if !heap.is_null() {
                let _ = HeapCompact(heap, 0);
            }
            let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
        }
    }

    pub fn get_clipboard_text() -> Option<String> {
        unsafe {
            if OpenClipboard(0 as HWND) == 0 {
                return None;
            }
            let handle = GetClipboardData(CF_UNICODETEXT);
            let text = if !handle.is_null() {
                let ptr = GlobalLock(handle) as *const u16;
                if !ptr.is_null() {
                    let mut len = 0usize;
                    while *ptr.add(len) != 0 {
                        len += 1;
                    }
                    let s = String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len));
                    GlobalUnlock(handle);
                    Some(s)
                } else {
                    None
                }
            } else {
                None
            };
            CloseClipboard();
            text
        }
    }

    pub fn write_zone_identifier(path: &Path) {
        let ads = format!("{}:Zone.Identifier", path.to_string_lossy());
        let _ = fs::write(ads, "[ZoneTransfer]\r\nZoneId=3\r\n");
    }

    pub fn reveal_in_folder(path: &Path) -> Result<(), String> {
        let parent = path.parent().ok_or("下载目录无效")?;
        if let Some(target) = reveal_target(path) {
            let wide = path_wide(&target);
            // A single absolute PIDL selects the file without Explorer command-line quoting.
            unsafe {
                let initialized = CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32) >= 0;
                let pidl = ILCreateFromPathW(wide.as_ptr());
                let selected = !pidl.is_null() && SHOpenFolderAndSelectItems(pidl, 0, null(), 0) >= 0;
                if !pidl.is_null() {
                    ILFree(pidl);
                }
                if initialized {
                    CoUninitialize();
                }
                if selected {
                    return Ok(());
                }
            }
        }
        if !parent.is_dir() {
            return Err("下载目录不存在或无法访问".into());
        }
        open_path(parent)
    }

    pub fn open_path(path: &Path) -> Result<(), String> {
        let op = to_wide("open");
        let target = path_wide(path);
        let rc = unsafe {
            ShellExecuteW(
                0 as HWND,
                op.as_ptr(),
                target.as_ptr(),
                null(),
                null(),
                SW_SHOWNORMAL,
            )
        } as isize;
        if rc <= 32 {
            Err("无法打开目标路径".into())
        } else {
            Ok(())
        }
    }

    pub fn open_url(url: &str) -> Result<(), String> {
        let parsed = url::Url::parse(url.trim()).map_err(|_| "链接格式无效".to_string())?;
        if parsed.scheme() != "https" || parsed.host_str().is_none() {
            return Err("仅允许打开 HTTPS 外部链接".into());
        }
        let op = to_wide("open");
        let target = to_wide(parsed.as_str());
        let rc = unsafe {
            ShellExecuteW(
                0 as HWND,
                op.as_ptr(),
                target.as_ptr(),
                null(),
                null(),
                SW_SHOWNORMAL,
            )
        } as isize;
        if rc <= 32 {
            Err("无法调用系统浏览器打开链接".into())
        } else {
            Ok(())
        }
    }

    pub fn set_autostart(enabled: bool, exe: &Path) -> Result<(), String> {
        let key = "HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Run";
        if enabled {
            let val = format!("\"{}\" --tray", exe.to_string_lossy());
            let out = Command::new("reg.exe")
                .args(["add", key, "/v", "FluxDown", "/t", "REG_SZ", "/d", &val, "/f"])
                .creation_flags(CREATE_NO_WINDOW)
                .output()
                .map_err(|e| format!("设置自启失败: {e}"))?;
            if !out.status.success() {
                return Err("写入开机自启注册表失败".into());
            }
        } else {
            let _ = Command::new("reg.exe")
                .args(["delete", key, "/v", "FluxDown", "/f"])
                .creation_flags(CREATE_NO_WINDOW)
                .output();
        }
        Ok(())
    }

    pub fn run_post_action(action: PostAction) {
        match action {
            PostAction::Shutdown => {
                let _ = Command::new("shutdown.exe")
                    .args(["/s", "/t", "0"])
                    .creation_flags(CREATE_NO_WINDOW)
                    .spawn();
            }
            PostAction::Sleep => unsafe {
                SetSuspendState(0, 0, 0);
            },
            PostAction::Hibernate => unsafe {
                SetSuspendState(1, 0, 0);
            },
            PostAction::Sound => unsafe {
                MessageBeep(MB_ICONASTERISK);
            },
            PostAction::None | PostAction::Exit => {}
        }
    }

    const BROWSER_KEYS: &[(&str, &str)] = &[
        ("Chrome", "HKCU\\Software\\Google\\Chrome\\NativeMessagingHosts\\com.fluxdown.host"),
        ("Edge", "HKCU\\Software\\Microsoft\\Edge\\NativeMessagingHosts\\com.fluxdown.host"),
        ("Brave", "HKCU\\Software\\BraveSoftware\\Brave-Browser\\NativeMessagingHosts\\com.fluxdown.host"),
        ("Vivaldi", "HKCU\\Software\\Vivaldi\\NativeMessagingHosts\\com.fluxdown.host"),
        ("Opera", "HKCU\\Software\\Opera Software\\Opera Stable\\NativeMessagingHosts\\com.fluxdown.host"),
        ("Arc", "HKCU\\Software\\Arc\\NativeMessagingHosts\\com.fluxdown.host"),
    ];

    pub fn registered_host(manifest_path: &Path) -> bool {
        if !manifest_path.exists() {
            return false;
        }
        let target = manifest_path.to_string_lossy().to_ascii_lowercase();
        for (_, key) in &BROWSER_KEYS[..2] {
            let Ok(out) = Command::new("reg.exe")
                .args(["query", key, "/ve"])
                .creation_flags(CREATE_NO_WINDOW)
                .output() else {
                return false;
            };
            let stdout = String::from_utf8_lossy(&out.stdout).to_ascii_lowercase();
            if !out.status.success() || !stdout.contains(&target) {
                return false;
            }
        }
        true
    }

    pub fn register_host(manifest_path: &Path, host_exe: &Path) -> Result<Vec<String>, String> {
        if !host_exe.exists() {
            return Err("未找到 FluxDownHost.exe".into());
        }
        if let Some(parent) = manifest_path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("创建桥接目录失败: {e}"))?;
        }
        let json = serde_json::json!({
            "name": "com.fluxdown.host",
            "description": "FluxDown browser bridge",
            "path": host_exe.to_string_lossy(),
            "type": "stdio",
            "allowed_origins": [
                "chrome-extension://mjocmfdkpccgegmhpkjlnfddgnngpile/"
            ]
        });
        fs::write(
            manifest_path,
            serde_json::to_string_pretty(&json).map_err(|e| e.to_string())?,
        )
        .map_err(|e| format!("写入宿主清单失败: {e}"))?;

        let val = manifest_path.to_string_lossy().to_string();
        let mut ok_browsers = Vec::new();
        for (name, key) in BROWSER_KEYS {
            if let Ok(out) = Command::new("reg.exe")
                .args(["add", key, "/ve", "/t", "REG_SZ", "/d", &val, "/f"])
                .creation_flags(CREATE_NO_WINDOW)
                .output()
            {
                if out.status.success() {
                    ok_browsers.push((*name).to_string());
                }
            }
        }
        if ok_browsers.is_empty() {
            Err("写入浏览器宿主注册表失败".into())
        } else {
            Ok(ok_browsers)
        }
    }

    pub fn unregister_host(manifest_path: &Path) {
        let target = manifest_path.to_string_lossy().to_ascii_lowercase();
        for (_, key) in BROWSER_KEYS {
            if let Ok(out) = Command::new("reg.exe")
                .args(["query", key, "/ve"])
                .creation_flags(CREATE_NO_WINDOW)
                .output()
            {
                let stdout = String::from_utf8_lossy(&out.stdout).to_ascii_lowercase();
                if out.status.success() && stdout.contains(&target) {
                    let _ = Command::new("reg.exe")
                        .args(["delete", key, "/f"])
                        .creation_flags(CREATE_NO_WINDOW)
                        .output();
                }
            }
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::*;
    pub fn dpapi_encrypt(data: &[u8]) -> Result<Vec<u8>, String> { Ok(data.to_vec()) }
    pub fn dpapi_decrypt(data: &[u8]) -> Result<Vec<u8>, String> { Ok(data.to_vec()) }
    pub fn parse_proxy_routes(_raw: &str, _https: bool) -> Vec<String> { Vec::new() }
    pub fn resolve_system_proxy(_target_url: &str) -> Vec<String> { Vec::new() }
    pub fn free_disk_space(_dir: &Path) -> Option<u64> { None }
    pub fn clipboard_sequence() -> u32 { 0 }
    pub fn trim_process_memory() {}
    pub fn get_clipboard_text() -> Option<String> { None }
    pub fn write_zone_identifier(_path: &Path) {}
    pub fn reveal_in_folder(_path: &Path) -> Result<(), String> { Ok(()) }
    pub fn open_path(_path: &Path) -> Result<(), String> { Ok(()) }
    pub fn open_url(url: &str) -> Result<(), String> {
        let parsed = url::Url::parse(url.trim()).map_err(|_| "链接格式无效".to_string())?;
        if parsed.scheme() != "https" || parsed.host_str().is_none() {
            return Err("仅允许打开 HTTPS 外部链接".into());
        }
        Ok(())
    }
    pub fn set_autostart(_enabled: bool, _exe: &Path) -> Result<(), String> { Ok(()) }
    pub fn run_post_action(_action: PostAction) {}
    pub fn registered_host(_manifest_path: &Path) -> bool { false }
    pub fn register_host(_manifest_path: &Path, _host_exe: &Path) -> Result<Vec<String>, String> {
        Ok(Vec::new())
    }
    pub fn unregister_host(_manifest_path: &Path) {}
}

pub use imp::*;

#[cfg(windows)]
fn reveal_target(path: &Path) -> Option<std::path::PathBuf> {
    if path.is_file() {
        return Some(path.to_owned());
    }
    let mut partial = path.as_os_str().to_owned();
    partial.push(".part");
    let partial = std::path::PathBuf::from(partial);
    partial.is_file().then_some(partial)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn reveal_prefers_completed_file_then_partial_then_directory() {
        let dir = std::env::temp_dir().join(format!("flux {}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("中文, 发票 (1).pdf");
        let part = dir.join("中文, 发票 (1).pdf.part");
        assert_eq!(reveal_target(&path), None);
        std::fs::write(&part, b"partial").unwrap();
        assert_eq!(reveal_target(&path).as_ref(), Some(&part));
        std::fs::write(&path, b"complete").unwrap();
        assert_eq!(reveal_target(&path).as_ref(), Some(&path));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn test_dpapi_roundtrip() {
        let secret = b"https://example.com/private?token=abc";
        let enc = dpapi_encrypt(secret).expect("encrypt");
        assert_ne!(enc, secret);
        let dec = dpapi_decrypt(&enc).expect("decrypt");
        assert_eq!(dec, secret);
        assert!(dpapi_encrypt(b"").unwrap().is_empty());
    }

    #[test]
    fn test_proxy_route_parsing() {
        let routes = parse_proxy_routes("http=127.0.0.1:7890;https=127.0.0.1:7891;DIRECT", true);
        assert_eq!(routes, vec!["http://127.0.0.1:7891"]);
        let single = parse_proxy_routes("127.0.0.1:10808", false);
        assert_eq!(single, vec!["http://127.0.0.1:10808"]);
        let socks = parse_proxy_routes("socks=127.0.0.1:1080", true);
        assert_eq!(socks, vec!["socks5://127.0.0.1:1080"]);
    }

    #[test]
    fn open_url_rejects_non_https_schemes() {
        assert!(open_url("file:///C:/Windows/System32/calc.exe").is_err());
        assert!(open_url("http://example.com").is_err());
        assert!(open_url("cmd.exe /c whoami").is_err());
    }
}
