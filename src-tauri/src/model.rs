use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use url::Url;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskStatus {
    Queued,
    Scheduled,
    Running,
    Paused,
    Done,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum TransferPhase {
    Connecting,
    Waiting,
    Checking,
    Retrying(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PostAction {
    None,
    Shutdown,
    Sleep,
    Hibernate,
    Exit,
    Sound,
}

impl Default for PostAction {
    fn default() -> Self {
        Self::None
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CategoryRule {
    pub name: String,
    pub extensions: Vec<String>,
}

pub fn default_categories() -> Vec<CategoryRule> {
    vec![
        CategoryRule {
            name: "软件安装包".into(),
            extensions: words("exe msi msix msp apk deb rpm ipa dmg pkg appimage iso msixbundle"),
        },
        CategoryRule {
            name: "压缩文件".into(),
            extensions: words("zip rar tar gz xz bz2 tgz tbz2 7z zst cab lz4 txz"),
        },
        CategoryRule {
            name: "文档".into(),
            extensions: words("pdf doc docx ppt pptx xls xlsx csv txt md json epub mobi rtf odt ods log"),
        },
        CategoryRule {
            name: "视频".into(),
            extensions: words("mp4 mov mkv webm ts flv avi mpeg m4v wmv m3u8 mpg"),
        },
        CategoryRule {
            name: "音乐".into(),
            extensions: words("mp3 wav aac m4a flac ogg opus wma"),
        },
        CategoryRule {
            name: "图片".into(),
            extensions: words("png jpg jpeg gif webp svg avif tiff bmp ico psd heic"),
        },
    ]
}

pub fn default_clipboard_exts() -> String {
    "zip rar 7z tar gz xz bz2 exe msi msix iso dmg apk deb rpm mp4 mkv mov webm m3u8 mp3 flac wav pdf epub".into()
}

fn words(raw: &str) -> Vec<String> {
    raw.split(|c: char| c.is_whitespace() || matches!(c, ',' | '，' | ';' | '；'))
        .map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Settings {
    pub folder: String,
    pub auto_category: bool,
    pub categories: Vec<CategoryRule>,
    pub threads: u32,
    pub concurrent: u32,
    pub retries: u32,
    pub limit: u64,
    pub theme: String,
    pub proxy: String,
    pub verify_https: bool,
    pub clipboard: bool,
    pub clipboard_exts: String,
    pub auto_start: bool,
    pub notify: bool,
    pub confirm: bool,
    pub post_action: PostAction,
}

impl Default for Settings {
    fn default() -> Self {
        let folder = if Path::new("D:\\").exists() {
            "D:\\Downloads".into()
        } else {
            default_user_downloads_dir()
        };
        Self {
            folder,
            auto_category: true,
            categories: default_categories(),
            threads: 8,
            concurrent: 5,
            retries: 5,
            limit: 0,
            theme: "system".into(),
            proxy: "system".into(),
            verify_https: true,
            clipboard: false,
            clipboard_exts: default_clipboard_exts(),
            auto_start: false,
            notify: true,
            confirm: true,
            post_action: PostAction::None,
        }
    }
}

fn default_user_downloads_dir() -> String {
    if let Ok(profile) = std::env::var("USERPROFILE") {
        PathBuf::from(profile)
            .join("Downloads")
            .to_string_lossy()
            .into_owned()
    } else {
        "C:\\Downloads".into()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Task {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_id: Option<String>,
    #[serde(default)]
    pub keep_name: bool,
    pub id: String,
    pub url: String,
    pub name: String,
    pub path: String,
    pub category: String,
    pub threads: u32,
    pub limit: u64,
    #[serde(default)]
    pub priority: i64,
    pub created: u64,
    #[serde(default)]
    pub scheduled: u64,
    pub status: TaskStatus,
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub phase: Option<TransferPhase>,
    #[serde(default)]
    pub done: u64,
    #[serde(default)]
    pub total: u64,
    #[serde(default)]
    pub speed: u64,
    #[serde(default)]
    pub parts: Vec<f32>,
    #[serde(default)]
    pub history: Vec<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub md5: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub has_headers: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hls_variant: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Offer {
    pub id: String,
    pub name: String,
    pub url: String,
    pub source: String,
    pub size: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AddInput {
    pub url: String,
    pub name: Option<String>,
    pub folder: Option<String>,
    pub threads: Option<u32>,
    pub limit: Option<u64>,
    pub scheduled: Option<u64>,
    pub expected_hash: Option<String>,
    pub headers: Option<HashMap<String, String>>,
    pub offer_id: Option<String>,
    pub remember: Option<bool>,
    pub hls_variant: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StateSnapshot {
    pub version: &'static str,
    pub tasks: Vec<Task>,
    pub deleted: Vec<Task>,
    pub settings: Settings,
    pub offers: Vec<Offer>,
    pub history: Vec<u64>,
    pub speed: u64,
    pub integration: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub post_action_seconds: Option<u64>,
    pub post_action_kind: PostAction,
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn validate_http_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let mut parsed = Url::parse(trimmed).map_err(|_| "需要有效的 HTTP 或 HTTPS 链接".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("需要有效的 HTTP 或 HTTPS 链接".into());
    }
    if parsed.host_str().is_none() {
        return Err("链接缺少有效主机名".into());
    }
    parsed.set_fragment(None);
    Ok(parsed.into())
}

pub fn validate_proxy_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if matches!(trimmed, "system" | "direct") {
        return Ok(trimmed.into());
    }
    let parsed = Url::parse(trimmed).map_err(|_| "代理地址无效".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https" | "socks5" | "socks5h") || parsed.host_str().is_none() {
        return Err("仅支持 http / https / socks5 / socks5h 代理".into());
    }
    Ok(trimmed.trim_end_matches('/').into())
}

pub fn sanitize_filename(url_str: &str, name: Option<&str>) -> String {
    let parsed = Url::parse(url_str).ok();
    let mut n = name.map(str::trim).unwrap_or("").to_string();
    if n.is_empty() {
        if let Some(ref u) = parsed {
            let last = u.path_segments().and_then(|mut s| s.next_back()).unwrap_or("");
            n = percent_decode_str(last).decode_utf8_lossy().into_owned();
        }
    }
    if let Some(pos) = n.rfind(['/', '\\']) {
        n = n[pos + 1..].to_string();
    }
    let mut cleaned: String = n
        .chars()
        .map(|c| {
            if matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*')
                || (c as u32) < 0x20
                || ('\u{202a}'..='\u{202e}').contains(&c)
                || ('\u{2066}'..='\u{2069}').contains(&c)
            {
                '_'
            } else {
                c
            }
        })
        .collect();
    cleaned = cleaned.trim().trim_end_matches(['.', ' ']).to_string();
    if cleaned.is_empty() {
        cleaned = "download".into();
    }
    if is_windows_reserved_name(&cleaned) {
        cleaned.insert(0, '_');
    }
    if let Some(ref u) = parsed {
        if u.path().to_ascii_lowercase().ends_with(".m3u8") {
            let stem = strip_media_ext(&cleaned);
            cleaned = format!("{stem}.ts");
        }
    }
    truncate_filename(&cleaned, 190)
}

fn is_windows_reserved_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("").trim().to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn strip_media_ext(name: &str) -> &str {
    for ext in [".m3u8", ".ts", ".mp4"] {
        if name.len() > ext.len() && name[name.len() - ext.len()..].eq_ignore_ascii_case(ext) {
            return &name[..name.len() - ext.len()];
        }
    }
    name
}

fn truncate_filename(name: &str, max_chars: usize) -> String {
    let count = name.chars().count();
    if count <= max_chars {
        return name.to_string();
    }
    let head: String = name.chars().take(max_chars.saturating_sub(32)).collect();
    let tail: String = name.chars().skip(count.saturating_sub(30)).collect();
    format!("{head}_{tail}")
}

pub fn reserve_paths(tasks: &[Task]) -> HashSet<String> {
    let mut set = HashSet::with_capacity(tasks.len() * 3);
    for t in tasks {
        let lower = t.path.to_ascii_lowercase();
        set.insert(format!("{lower}.part"));
        set.insert(format!("{lower}.part.json"));
        set.insert(format!("{lower}.part.segs"));
        set.insert(lower);
    }
    set
}

pub fn unique_file(dir: &Path, name: &str, reserved: &mut HashSet<String>) -> PathBuf {
    let p = Path::new(name);
    let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("download");
    for i in 0usize.. {
        let candidate = if i == 0 {
            name.to_string()
        } else if ext.is_empty() {
            format!("{stem} ({i})")
        } else {
            format!("{stem} ({i}).{ext}")
        };
        let dest = dir.join(&candidate);
        let base = dest.to_string_lossy().to_string();
        let keys = [
            base.clone(),
            format!("{base}.part"),
            format!("{base}.part.json"),
            format!("{base}.part.segs"),
        ];
        let taken = keys
            .iter()
            .any(|k| reserved.contains(&k.to_ascii_lowercase()) || Path::new(k).exists());
        if !taken {
            for k in keys {
                reserved.insert(k.to_ascii_lowercase());
            }
            return dest;
        }
    }
    unreachable!()
}

pub fn validate_folder(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    if bytes.len() < 3
        || !bytes[0].is_ascii_alphabetic()
        || bytes[1] != b':'
        || (bytes[2] != b'\\' && bytes[2] != b'/')
    {
        return Err("请输入本地绝对目录，例如 D:\\Downloads".into());
    }
    if trimmed[2..].chars().any(|c| {
        matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*') || (c as u32) < 0x20
    }) {
        return Err("目录包含非法字符".into());
    }
    let normalized = trimmed.replace('/', "\\");
    let pb = PathBuf::from(&normalized);
    Ok(pb.to_string_lossy().into_owned())
}

pub fn match_category(name: &str, rules: &[CategoryRule]) -> String {
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !ext.is_empty() {
        for rule in rules {
            if rule.extensions.iter().any(|e| e.eq_ignore_ascii_case(&ext)) {
                return rule.name.clone();
            }
        }
    }
    "其他".into()
}

pub fn validate_settings(mut s: Settings) -> Result<Settings, String> {
    s.folder = validate_folder(&s.folder)?;
    if !(1..=32).contains(&s.threads) {
        return Err("单任务线程数需在 1 – 32 之间".into());
    }
    if !(1..=20).contains(&s.concurrent) {
        return Err("同时下载任务数需在 1 – 20 之间".into());
    }
    if s.retries > 20 {
        return Err("重试次数需在 0 – 20 之间".into());
    }
    if !matches!(s.theme.as_str(), "system" | "light" | "dark") {
        s.theme = "system".into();
    }
    s.proxy = validate_proxy_url(&s.proxy)?;
    for rule in &mut s.categories {
        rule.name = rule.name.trim().to_string();
        rule.extensions = rule
            .extensions
            .iter()
            .flat_map(|x| words(x))
            .collect();
    }
    s.categories.retain(|r| !r.name.is_empty());
    Ok(s)
}

pub fn normalize_expected_hash(raw: Option<&str>) -> Result<Option<String>, String> {
    let Some(val) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let clean = val
        .strip_prefix("sha256:")
        .or_else(|| val.strip_prefix("SHA256:"))
        .or_else(|| val.strip_prefix("sha-256:"))
        .or_else(|| val.strip_prefix("md5:"))
        .or_else(|| val.strip_prefix("MD5:"))
        .unwrap_or(val)
        .trim();
    if (clean.len() == 32 || clean.len() == 64) && clean.chars().all(|c| c.is_ascii_hexdigit()) {
        Ok(Some(clean.to_ascii_lowercase()))
    } else {
        Err("请输入有效的 32 位 MD5 或 64 位 SHA256".into())
    }
}

pub fn sanitize_custom_headers(
    headers: Option<HashMap<String, String>>,
) -> Result<HashMap<String, String>, String> {
    let mut out = HashMap::new();
    let Some(map) = headers else {
        return Ok(out);
    };
    for (k, v) in map {
        let key = k.trim();
        let val = v.trim();
        if key.is_empty() || val.is_empty() {
            continue;
        }
        if key.chars().any(|c| c.is_control() || c == ':') || val.chars().any(|c| c == '\r' || c == '\n') {
            return Err("请求头包含非法字符".into());
        }
        out.insert(key.to_string(), val.to_string());
    }
    Ok(out)
}

pub fn create_task(
    input: AddInput,
    settings: &Settings,
    reserved: &mut HashSet<String>,
) -> Result<(Task, HashMap<String, String>), String> {
    let url = validate_http_url(&input.url)?;
    let name = sanitize_filename(&url, input.name.as_deref());
    let dir_str = match input.folder.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(f) => validate_folder(f)?,
        None => settings.folder.clone(),
    };
    let dir = PathBuf::from(&dir_str);
    let group = match_category(&name, &settings.categories);
    let auto = settings.auto_category && dir_str.eq_ignore_ascii_case(&settings.folder);
    let target_dir = if auto { dir.join(&group) } else { dir };
    let dest = unique_file(&target_dir, &name, reserved);
    let threads = input.threads.unwrap_or(settings.threads);
    if !(1..=32).contains(&threads) {
        return Err("线程数需在 1 – 32 之间".into());
    }
    let scheduled = input.scheduled.unwrap_or(0);
    let now = now_ms();
    let expected_hash = normalize_expected_hash(input.expected_hash.as_deref())?;
    let headers = sanitize_custom_headers(input.headers)?;
    let has_headers = !headers.is_empty();
    let final_name = dest
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(&name)
        .to_string();

    let task = Task {
        deleted_at: None,
        file_id: None,
        keep_name: input.name.as_ref().is_some_and(|s| !s.trim().is_empty()),
        id: Uuid::new_v4().to_string(),
        url,
        name: final_name,
        path: dest.to_string_lossy().into_owned(),
        category: group,
        threads,
        limit: input.limit.unwrap_or(0),
        priority: 0,
        created: now,
        scheduled,
        status: if scheduled > now {
            TaskStatus::Scheduled
        } else {
            TaskStatus::Queued
        },
        done: 0,
        phase: None,
        total: 0,
        speed: 0,
        parts: Vec::new(),
        history: Vec::new(),
        expected_hash,
        md5: None,
        sha256: None,
        error: None,
        has_headers,
        hls_variant: input.hls_variant,
    };
    Ok((task, headers))
}

/// Expand numeric wildcard patterns like `https://example.com/part_[01-10].zip` (max 500 items).
pub fn expand_wildcard_url(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let Some(open) = trimmed.find('[') else {
        return vec![trimmed.to_string()];
    };
    let Some(rel_close) = trimmed[open + 1..].find(']') else {
        return vec![trimmed.to_string()];
    };
    let close = open + 1 + rel_close;
    let inside = &trimmed[open + 1..close];
    let Some((start_s, end_s)) = inside.split_once('-') else {
        return vec![trimmed.to_string()];
    };
    if start_s.is_empty()
        || end_s.is_empty()
        || !start_s.chars().all(|c| c.is_ascii_digit())
        || !end_s.chars().all(|c| c.is_ascii_digit())
    {
        return vec![trimmed.to_string()];
    }
    let Ok(start) = start_s.parse::<u64>() else {
        return vec![trimmed.to_string()];
    };
    let Ok(end) = end_s.parse::<u64>() else {
        return vec![trimmed.to_string()];
    };
    if end < start || end - start >= 500 {
        return vec![trimmed.to_string()];
    }
    let width = if start_s.starts_with('0') && start_s.len() > 1 {
        start_s.len()
    } else {
        0
    };
    let prefix = &trimmed[..open];
    let suffix = &trimmed[close + 1..];
    (start..=end)
        .map(|n| {
            if width > 0 {
                format!("{prefix}{n:0width$}{suffix}")
            } else {
                format!("{prefix}{n}{suffix}")
            }
        })
        .collect()
}

pub fn parse_content_disposition(header_val: &str) -> Option<String> {
    for part in header_val.split(';') {
        let part = part.trim();
        if let Some(rest) = strip_prefix_ignore_ascii_case(part, "filename*=") {
            let val = rest.trim().trim_matches('"');
            if let Some(idx) = val.find("''") {
                let encoded = &val[idx + 2..];
                let decoded = percent_decode_str(encoded).decode_utf8_lossy().trim().to_string();
                if !decoded.is_empty() {
                    return Some(decoded);
                }
            }
        }
    }
    for part in header_val.split(';') {
        let part = part.trim();
        if let Some(rest) = strip_prefix_ignore_ascii_case(part, "filename=") {
            let val = rest.trim().trim_matches('"').trim();
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
    }
    None
}

fn strip_prefix_ignore_ascii_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(prefix) {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

pub fn matches_clipboard_filter(raw_url: &str, exts_setting: &str) -> bool {
    let Ok(url) = validate_http_url(raw_url) else {
        return false;
    };
    let allowed = words(exts_setting);
    if allowed.is_empty() || allowed.iter().any(|e| e == "*" || e == "*.*") {
        return true;
    }
    let Ok(parsed) = Url::parse(&url) else {
        return false;
    };
    let seg = parsed.path_segments().and_then(|mut s| s.next_back()).unwrap_or("");
    let ext = Path::new(seg)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    !ext.is_empty() && allowed.iter().any(|a| a == &ext)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn https_verification_defaults_on_and_preserves_explicit_choice() {
        let mut settings: Settings = serde_json::from_str(r#"{"proxy":"direct"}"#).unwrap();
        assert!(settings.verify_https);
        settings.verify_https = false;
        let saved = serde_json::to_value(settings).unwrap();
        assert_eq!(saved["verifyHttps"], false);
        assert!(!serde_json::from_value::<Settings>(saved).unwrap().verify_https);
    }

    #[test]
    fn test_sanitize_filename_reserved_and_illegal() {
        assert_eq!(sanitize_filename("https://a.b/con.txt", None), "_con.txt");
        assert_eq!(
            sanitize_filename("https://a.b/hello%20world.zip", None),
            "hello world.zip"
        );
        assert_eq!(
            sanitize_filename("https://a.b/x", Some("a<b>c:d\\e.exe")),
            "e.exe"
        );
        assert_eq!(
            sanitize_filename("https://a.b/video/master.m3u8", None),
            "master.ts"
        );
    }

    #[test]
    fn test_expand_wildcard_url() {
        let items = expand_wildcard_url("https://cdn.example.com/img_[08-10].jpg");
        assert_eq!(
            items,
            vec![
                "https://cdn.example.com/img_08.jpg",
                "https://cdn.example.com/img_09.jpg",
                "https://cdn.example.com/img_10.jpg",
            ]
        );
        assert_eq!(
            expand_wildcard_url("https://cdn.example.com/single.zip"),
            vec!["https://cdn.example.com/single.zip"]
        );
    }

    #[test]
    fn test_content_disposition_parse() {
        assert_eq!(
            parse_content_disposition("attachment; filename=\"test.zip\""),
            Some("test.zip".into())
        );
        assert_eq!(
            parse_content_disposition("attachment; filename*=UTF-8''%E6%B5%8B%E8%AF%95.pdf; filename=\"fallback.pdf\""),
            Some("测试.pdf".into())
        );
    }

    #[test]
    fn test_clipboard_filter() {
        let exts = default_clipboard_exts();
        assert!(matches_clipboard_filter("https://example.com/file.zip?token=123", &exts));
        assert!(!matches_clipboard_filter("https://example.com/article/123", &exts));
        assert!(matches_clipboard_filter("https://example.com/article/123", "*"));
    }

    #[test]
    fn test_unique_file_and_category() {
        let mut used = HashSet::new();
        let dir = std::env::temp_dir();
        let p1 = unique_file(&dir, "flux_unique_test_123.zip", &mut used);
        let p2 = unique_file(&dir, "flux_unique_test_123.zip", &mut used);
        assert_ne!(p1, p2);
        assert!(p2.to_string_lossy().contains("(1)"));
        assert_eq!(match_category("setup.exe", &default_categories()), "软件安装包");
        assert_eq!(match_category("unknown.xyz", &default_categories()), "其他");
    }
}
