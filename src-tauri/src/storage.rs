//! 无 BOM UTF-8 原子持久化：CookieStore、SettingsStore、WindowStateStore 与滚动日志。

use chrono::Local;
use reqwest::header::{HeaderMap, SET_COOKIE};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

const MAX_LOG_BYTES: u64 = 512 * 1024;
static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn lock_unpoisoned<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn read_json_bom_safe<T: DeserializeOwned>(path: &Path) -> Option<T> {
    let raw = fs::read_to_string(path).ok()?;
    let trimmed = raw.trim_start_matches('\u{feff}');
    serde_json::from_str(trimmed).ok()
}

fn atomic_write_bytes(
    path: &Path,
    bytes: &[u8],
    restricted: bool,
    sync_disk: bool,
) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| format!("create dir failed: {e}"))?;
        }
    }

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("data.json");
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = path.with_file_name(format!("{file_name}.tmp.{}.{seq}", std::process::id()));

    let write_res = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        #[cfg(unix)]
        if restricted {
            use std::os::unix::fs::PermissionsExt;
            let _ = f.set_permissions(fs::Permissions::from_mode(0o600));
        }
        #[cfg(not(unix))]
        let _ = restricted;
        f.write_all(bytes)?;
        f.write_all(b"\n")?;
        f.flush()?;
        if sync_disk {
            let _ = f.sync_data();
        }
        Ok(())
    })();

    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("write temp file failed: {e}"));
    }

    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("atomic rename failed: {e}"));
    }
    Ok(())
}

pub fn atomic_write_json<T: Serialize>(
    path: &Path,
    value: &T,
    restricted: bool,
) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(value).map_err(|e| format!("serialize failed: {e}"))?;
    atomic_write_bytes(path, &bytes, restricted, true)
}

pub fn atomic_write_json_compact<T: Serialize>(
    path: &Path,
    value: &T,
    restricted: bool,
    sync_disk: bool,
) -> Result<(), String> {
    let bytes = serde_json::to_vec(value).map_err(|e| format!("serialize failed: {e}"))?;
    atomic_write_bytes(path, &bytes, restricted, sync_disk)
}

// ---------------------------------------------------------------- 日志

/// 自动遮蔽日志中可能由上游错误或异常栈携带的敏感键值，杜绝凭据落入 `app.log`。
pub fn redact_sensitive_log(input: &str) -> String {
    const KEYS: [&str; 12] = [
        "auth_token",
        "access_token",
        "user_secret",
        "user_token",
        "jsessionid",
        "csrftoken",
        "wx_code",
        "unionid",
        "union_id",
        "openid",
        "secret",
        "token",
    ];
    let mut out = input.to_string();
    for key in KEYS {
        let mut search_from = 0usize;
        while search_from < out.len() {
            let lower = out[search_from..].to_ascii_lowercase();
            let Some(rel) = lower.find(key) else {
                break;
            };
            let idx = search_from + rel;
            let prev_ok = idx == 0
                || !out.as_bytes()[idx - 1].is_ascii_alphanumeric()
                    && out.as_bytes()[idx - 1] != b'_';
            let after_key = idx + key.len();
            if !prev_ok || after_key >= out.len() {
                search_from = after_key;
                continue;
            }
            let rest = &out[after_key..];
            let trimmed = rest.trim_start_matches([' ', '"', '\'']);
            if let Some(after_sep) = trimmed
                .strip_prefix('=')
                .or_else(|| trimmed.strip_prefix(':'))
            {
                let sep_offset = rest.len() - after_sep.len();
                let val_start = after_key + sep_offset;
                let bytes = out.as_bytes();
                let mut p = val_start;
                while p < bytes.len() && matches!(bytes[p], b' ' | b'"' | b'\'') {
                    p += 1;
                }
                let secret_start = p;
                while p < bytes.len()
                    && !matches!(
                        bytes[p],
                        b'&' | b';' | b' ' | b'"' | b'\'' | b',' | b'}' | b')' | b'\r' | b'\n'
                    )
                {
                    p += 1;
                }
                if p > secret_start {
                    out.replace_range(secret_start..p, "***");
                    search_from = secret_start + 3;
                    continue;
                }
            }
            search_from = after_key;
        }
    }
    out
}

pub struct AppLogger {
    path: PathBuf,
    lock: Mutex<()>,
}

impl AppLogger {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            lock: Mutex::new(()),
        }
    }

    pub fn log(&self, level: &str, msg: &str) {
        let _guard = lock_unpoisoned(&self.lock);
        if let Some(parent) = self.path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(meta) = fs::metadata(&self.path) {
            if meta.len() >= MAX_LOG_BYTES {
                let backup = self.path.with_extension("log.1");
                let _ = fs::rename(&self.path, backup);
            }
        }
        let redacted = redact_sensitive_log(msg);
        let clean: String = redacted
            .chars()
            .take(1000)
            .map(|c| if c == '\r' || c == '\n' { ' ' } else { c })
            .collect();
        let line = format!(
            "[{}] [{}] {}\n",
            Local::now().format("%Y-%m-%d %H:%M:%S"),
            level,
            clean
        );
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            let _ = f.write_all(line.as_bytes());
        }
    }
}

// ---------------------------------------------------------------- CookieStore

pub struct CookieStore {
    path: PathBuf,
    jar: Mutex<BTreeMap<String, String>>,
}

impl CookieStore {
    pub fn new(path: PathBuf) -> Self {
        let initial = load_cookie_map(&path).unwrap_or_default();
        Self {
            path,
            jar: Mutex::new(initial),
        }
    }

    /// 首次启动时兼容导入旧版 `cookies.json`（不修改/删除源文件）。
    pub fn new_with_migration(target: PathBuf, legacy_candidates: &[PathBuf]) -> Self {
        if !target.exists() {
            for cand in legacy_candidates {
                if cand == &target || !cand.is_file() {
                    continue;
                }
                if let Some(map) = load_cookie_map(cand) {
                    if !map.is_empty() {
                        let _ = atomic_write_json(&target, &map, true);
                        return Self {
                            path: target,
                            jar: Mutex::new(map),
                        };
                    }
                }
            }
        }
        Self::new(target)
    }

    pub fn snapshot(&self) -> BTreeMap<String, String> {
        lock_unpoisoned(&self.jar).clone()
    }

    pub fn has_auth_token(&self) -> bool {
        lock_unpoisoned(&self.jar)
            .get("auth_token")
            .is_some_and(|v| !v.is_empty())
    }

    pub fn merge_and_save(
        &self,
        incoming: BTreeMap<String, String>,
    ) -> Result<Vec<String>, String> {
        let mut guard = lock_unpoisoned(&self.jar);
        let mut next = guard.clone();
        for (k, v) in incoming {
            if !k.is_empty() && !v.is_empty() {
                next.insert(k, v);
            }
        }
        atomic_write_json(&self.path, &next, true)?;
        let keys: Vec<String> = next.keys().cloned().collect();
        *guard = next;
        Ok(keys)
    }

    pub fn clear(&self) -> Result<(), String> {
        let mut guard = lock_unpoisoned(&self.jar);
        let empty = BTreeMap::<String, String>::new();
        atomic_write_json(&self.path, &empty, true)?;
        *guard = empty;
        Ok(())
    }

    /// 在单锁内吸收响应头中的 `Set-Cookie`（每条 header 独立解析，不受 Expires 逗号影响）。
    pub fn absorb_set_cookies(&self, headers: &HeaderMap) -> Result<bool, String> {
        let mut updates: Vec<(String, String)> = Vec::new();
        for raw_val in headers.get_all(SET_COOKIE) {
            let Ok(s) = raw_val.to_str() else {
                continue;
            };
            let first = s.split(';').next().unwrap_or("").trim();
            let Some((name, val)) = first.split_once('=') else {
                continue;
            };
            let name = name.trim();
            let val = val.trim().trim_matches('"');
            if !name.is_empty() {
                updates.push((name.to_string(), val.to_string()));
            }
        }
        if updates.is_empty() {
            return Ok(false);
        }

        let mut guard = lock_unpoisoned(&self.jar);
        let mut next = guard.clone();
        let mut changed = false;
        for (name, val) in updates {
            if val.is_empty() || val == "deleted" {
                if next.remove(&name).is_some() {
                    changed = true;
                }
            } else if next.get(&name).map(String::as_str) != Some(val.as_str()) {
                next.insert(name, val);
                changed = true;
            }
        }
        if changed {
            atomic_write_json(&self.path, &next, true)?;
            *guard = next;
        }
        Ok(changed)
    }
}

fn value_to_cookie_str(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.trim().to_string()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn load_cookie_map(path: &Path) -> Option<BTreeMap<String, String>> {
    let val: Value = read_json_bom_safe(path)?;
    let obj = val.as_object()?;
    let mut out = BTreeMap::new();
    for (k, v) in obj {
        if let Some(s) = value_to_cookie_str(v) {
            if !s.is_empty() {
                out.insert(k.clone(), s);
            }
        }
    }
    Some(out)
}

pub fn cookie_header(jar: &BTreeMap<String, String>) -> String {
    jar.iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ")
}

/// 支持 JSON 对象（含 `{"cookies":{...}}`）或浏览器原始 `Cookie: k=v; ...` 字符串。
pub fn parse_cookie_input(raw: &str) -> Result<BTreeMap<String, String>, String> {
    let s = raw.trim().trim_start_matches('\u{feff}');
    if s.is_empty() {
        return Ok(BTreeMap::new());
    }
    if s.starts_with('{') {
        let val: Value = serde_json::from_str(s).map_err(|e| format!("JSON 格式无效: {e}"))?;
        let obj = val
            .get("cookies")
            .and_then(Value::as_object)
            .or_else(|| val.as_object())
            .ok_or_else(|| "Cookie JSON 必须是对象".to_string())?;
        let mut out = BTreeMap::new();
        for (k, v) in obj {
            let key = k.trim();
            if key.is_empty() {
                continue;
            }
            if let Some(vs) = value_to_cookie_str(v) {
                if !vs.is_empty() {
                    out.insert(key.to_string(), vs);
                }
            }
        }
        return Ok(out);
    }

    let body = if s.len() >= 7 && s[..7].eq_ignore_ascii_case("cookie:") {
        s[7..].trim()
    } else {
        s
    };
    let mut out = BTreeMap::new();
    for part in body.split(';') {
        if let Some((k, v)) = part.split_once('=') {
            let key = k.trim();
            let val = v.trim();
            if !key.is_empty() && !val.is_empty() {
                out.insert(key.to_string(), val.to_string());
            }
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------- SettingsStore

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct AppSettings {
    pub theme: String,
    pub material: String,
    pub opacity: f64,
    pub glass_allow_capture: bool,
    pub accent: String,
    pub auto_audio: String,
    pub study_order: String,
    pub show_summary: bool,
    pub font_scale: f64,
    pub mask_word: bool,
    pub mask_def: bool,
    /// 账号平台：`shanbay`（默认，完全兼容旧配置）或 `bbdc`（不背单词官方 App 通道）。
    pub provider: String,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            theme: "dark".to_string(),
            material: "solid".to_string(),
            opacity: 1.0,
            glass_allow_capture: false,
            accent: "US".to_string(),
            auto_audio: "all".to_string(),
            study_order: "REVIEW_FIRST".to_string(),
            show_summary: false,
            font_scale: 1.0,
            mask_word: false,
            mask_def: true,
            provider: "shanbay".to_string(),
        }
    }
}

impl AppSettings {
    pub fn normalize(mut self) -> Self {
        if !crate::window::is_valid_theme(&self.theme) {
            self.theme = "dark".to_string();
        }
        if !crate::window::is_valid_material(&self.material) {
            self.material = "solid".to_string();
        }
        if self.accent != "UK" && self.accent != "US" {
            self.accent = "US".to_string();
        }
        if self.auto_audio == "word" {
            self.auto_audio = "all".to_string();
        }
        if !matches!(self.auto_audio.as_str(), "all" | "example" | "off") {
            self.auto_audio = "all".to_string();
        }
        if !matches!(
            self.study_order.as_str(),
            "REVIEW_FIRST" | "NEW_FIRST" | "MIXED"
        ) {
            self.study_order = "REVIEW_FIRST".to_string();
        }
        if !matches!(self.provider.as_str(), "shanbay" | "bbdc") {
            self.provider = "shanbay".to_string();
        }
        if !self.font_scale.is_finite() {
            self.font_scale = 1.0;
        }
        self.font_scale = self.font_scale.clamp(0.75, 1.5);
        if !self.opacity.is_finite() {
            self.opacity = 1.0;
        }
        let min_op = crate::window::min_opacity_for_material(&self.material);
        self.opacity = (self.opacity.clamp(min_op, 1.0) * 100.0).round() / 100.0;
        self
    }
}

pub struct SettingsStore {
    path: PathBuf,
    current: Mutex<AppSettings>,
}

impl SettingsStore {
    pub fn new(path: PathBuf) -> Self {
        let initial = read_json_bom_safe::<AppSettings>(&path)
            .unwrap_or_default()
            .normalize();
        Self {
            path,
            current: Mutex::new(initial),
        }
    }

    pub fn get(&self) -> AppSettings {
        lock_unpoisoned(&self.current).clone()
    }

    pub fn save(&self, settings: AppSettings) -> Result<AppSettings, String> {
        let normalized = settings.normalize();
        let mut guard = lock_unpoisoned(&self.current);
        atomic_write_json(&self.path, &normalized, false)?;
        *guard = normalized.clone();
        Ok(normalized)
    }
}

// ---------------------------------------------------------------- WindowStateStore

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowState {
    #[serde(alias = "X")]
    pub x: i32,
    #[serde(alias = "Y")]
    pub y: i32,
    #[serde(alias = "Width")]
    pub width: f64,
    #[serde(alias = "Height")]
    pub height: f64,
    #[serde(default, alias = "TopMost")]
    pub top_most: bool,
    /// `true` 表示 `width`/`height` 为逻辑 DPI 像素；旧版 C# 文件缺省为 `false`。
    #[serde(default)]
    pub logical: bool,
}

pub struct WindowStateStore {
    path: PathBuf,
}

impl WindowStateStore {
    pub fn new_with_migration(target: PathBuf, legacy_candidates: &[PathBuf]) -> Self {
        if !target.exists() {
            for cand in legacy_candidates {
                if cand == &target || !cand.is_file() {
                    continue;
                }
                if let Some(st) = read_json_bom_safe::<WindowState>(cand) {
                    let _ = atomic_write_json(&target, &st, false);
                    break;
                }
            }
        }
        Self { path: target }
    }

    pub fn load(&self) -> Option<WindowState> {
        read_json_bom_safe(&self.path)
    }

    pub fn save(&self, state: &WindowState) -> Result<(), String> {
        atomic_write_json(&self.path, state, false)
    }
}

/// 收集旧版 Windows 桌面端与开发目录的迁移候选路径。
pub fn legacy_cookie_candidates(exe_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(dir) = exe_dir {
        out.push(dir.join("cookies.json"));
    }
    #[cfg(target_os = "windows")]
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        out.push(
            PathBuf::from(local_app_data)
                .join("shanbay-mini-app")
                .join("cookies.json"),
        );
    }
    if cfg!(debug_assertions) {
        if let Ok(cwd) = std::env::current_dir() {
            out.push(cwd.join("cookies.json"));
            if let Some(parent) = cwd.parent() {
                out.push(parent.join("cookies.json"));
            }
        }
    }
    out
}

pub fn legacy_window_candidates() -> Vec<PathBuf> {
    #[cfg(target_os = "windows")]
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        return vec![PathBuf::from(local_app_data)
            .join("shanbay-mini-app")
            .join("window.json")];
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::HeaderValue;

    fn temp_file(name: &str) -> PathBuf {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir()
            .join(format!("shanbay_sill_test_{}_{seq}", std::process::id()))
            .join(name)
    }

    #[test]
    fn parse_cookie_formats() {
        let c1 = parse_cookie_input(r#"{"auth_token":"tok1","userid":12345}"#).unwrap();
        assert_eq!(c1.get("auth_token").map(String::as_str), Some("tok1"));
        assert_eq!(c1.get("userid").map(String::as_str), Some("12345"));

        let c2 =
            parse_cookie_input("Cookie: auth_token=tok2; csrftoken=csrf9; userid=888").unwrap();
        assert_eq!(c2.get("auth_token").map(String::as_str), Some("tok2"));
        assert_eq!(c2.get("csrftoken").map(String::as_str), Some("csrf9"));
    }

    #[test]
    fn cookie_store_reads_bom_and_writes_without_bom() {
        let legacy = temp_file("legacy.json");
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        let mut with_bom = vec![0xEF, 0xBB, 0xBF];
        with_bom.extend_from_slice(br#"{"auth_token":"abc","userid":"7"}"#);
        fs::write(&legacy, with_bom).unwrap();

        let target = temp_file("cookies.json");
        let store = CookieStore::new_with_migration(target.clone(), std::slice::from_ref(&legacy));
        assert!(store.has_auth_token());

        let written = fs::read(&target).unwrap();
        assert!(!written.starts_with(&[0xEF, 0xBB, 0xBF]));

        let mut headers = HeaderMap::new();
        headers.append(
            SET_COOKIE,
            HeaderValue::from_static(
                "SERVERID=s2; Expires=Tue, 15 Dec 2026 16:00:00 GMT; Path=/; HttpOnly",
            ),
        );
        headers.append(
            SET_COOKIE,
            HeaderValue::from_static("userid=deleted; Path=/"),
        );
        assert!(store.absorb_set_cookies(&headers).unwrap());
        let snap = store.snapshot();
        assert_eq!(snap.get("SERVERID").map(String::as_str), Some("s2"));
        assert!(!snap.contains_key("userid"));
        assert!(!snap.contains_key("Expires"));

        let _ = fs::remove_dir_all(legacy.parent().unwrap());
        let _ = fs::remove_dir_all(target.parent().unwrap());
    }

    #[test]
    fn settings_normalize_and_persist() {
        let path = temp_file("settings.json");
        let store = SettingsStore::new(path.clone());
        let saved = store
            .save(AppSettings {
                theme: "invalid".into(),
                material: "invalid".into(),
                opacity: 0.05,
                auto_audio: "word".into(),
                font_scale: 9.9,
                ..AppSettings::default()
            })
            .unwrap();
        assert_eq!(saved.theme, "dark");
        assert_eq!(saved.material, "solid");
        assert!((saved.opacity - 0.20).abs() < 1e-6);
        let glass_zero = AppSettings {
            material: "glass".into(),
            opacity: -0.1,
            ..AppSettings::default()
        }
        .normalize();
        assert!((glass_zero.opacity - 0.0).abs() < 1e-6);
        assert_eq!(saved.auto_audio, "all");
        assert!((saved.font_scale - 1.5).abs() < 1e-6);

        let hi = AppSettings {
            opacity: 2.5,
            ..AppSettings::default()
        }
        .normalize();
        assert!((hi.opacity - 1.0).abs() < 1e-6);
        let nan = AppSettings {
            opacity: f64::NAN,
            ..AppSettings::default()
        }
        .normalize();
        assert!((nan.opacity - 1.0).abs() < 1e-6);
        let mid = AppSettings {
            opacity: 0.734,
            ..AppSettings::default()
        }
        .normalize();
        assert!((mid.opacity - 0.73).abs() < 1e-6);

        let reloaded = SettingsStore::new(path.clone()).get();
        assert_eq!(reloaded, saved);

        for name in crate::window::VALID_THEMES {
            let kept = store
                .save(AppSettings {
                    theme: name.into(),
                    ..AppSettings::default()
                })
                .unwrap();
            assert_eq!(kept.theme, name);
        }
        let bbdc_saved = store
            .save(AppSettings {
                provider: "bbdc".into(),
                ..AppSettings::default()
            })
            .unwrap();
        assert_eq!(bbdc_saved.provider, "bbdc");
        let fallback_saved = store
            .save(AppSettings {
                provider: "unknown".into(),
                ..AppSettings::default()
            })
            .unwrap();
        assert_eq!(fallback_saved.provider, "shanbay");
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn logger_redacts_sensitive_tokens_and_secrets() {
        let raw = "url?token=abcd1234&secret=xyz987&wx_code=code001; auth_token=shanbay_tok {\"access_token\":\"wx_acc\",\"openid\":\"oid_1\"}";
        let masked = redact_sensitive_log(raw);
        assert!(!masked.contains("abcd1234"), "{masked}");
        assert!(!masked.contains("xyz987"), "{masked}");
        assert!(!masked.contains("code001"), "{masked}");
        assert!(!masked.contains("shanbay_tok"), "{masked}");
        assert!(!masked.contains("wx_acc"), "{masked}");
        assert!(!masked.contains("oid_1"), "{masked}");
        assert!(masked.contains("token=***"));
        assert!(masked.contains("secret=***"));
    }
}
