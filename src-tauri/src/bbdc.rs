//! 不背单词（BBDC）官方 App 异步网关、记忆曲线状态机与持久化单请求词典缓存。
//!
//! 设计要点与安全不变量：
//! - **四层防清空保护**：
//!   1. `BbdcOp` 强类型枚举白名单 + 循环 URL 解码的 `is_forbidden_bbdc_service` 物理拦截所有
//!      `reset` / `reinit` / `clear` / `delete` / `remove-wordbook` / `reset-logs` 端点；
//!   2. `validate_outgoing_stat_record` 发送防火墙：仅允许完结正向状态 `st ∈ {3, 9}` 且 `tp >= 10000`
//!      上传至 `bb/user-stat/process`，物理封死 `st = 0`（重置为空白未学）上行；
//!   3. `hydrated_book` 服务端基线屏障：未完成该词书首次服务端 `diff` 基线同步前，拒绝任何本地答题写入与上行，
//!      杜绝用空白记录覆盖服务端已有记忆曲线；
//!   4. 切书前自动刷入旧书待同步完结记录，并先读取目标词书既有 `studyplan`（保留用户每日新词量与计划配置）。
//! - **隐私与零泄漏隔离**：
//!   - 独立微信扫码登录使用随机匿名 `udid`（不采集硬件指纹、不调用任何外部 ADB/命令）；
//!   - 官方会话 `token`/`secret` 仅发往 `api.beingfine.cn`（HTTPS + AES-256-CBC），绝不写入日志；
//!   - 公开词典/单条例句解析使用独立无 Cookie、禁重定向的 `dict_client`，仅发送英文单词本身。
//! - **高性能零阻塞流水线**：
//!   - 会话、状态、词表索引（`O(1)`）、词书目录（24h TTL）与词典缓存全部内存常驻，紧凑 JSON 原子落盘；
//!   - `bootstrap` 并行执行 `studyplan` + 词表加载 + 单次增量 `last_sync_time` 合并同步，并在返回前内联预取前 20 词；
//!   - `stage_answer` 纯内存 `O(1)` 推进官方 `LeitnerCardInMemoryImp` / `SuperMemoryInMemoryImp` 状态机，
//!     网络同步统一接入前端 `SyncCoordinator`（3s 防抖合并 + 关窗优雅强同步）。

use crate::auth::{QrPollResponse, QrStartResponse};
use crate::gateway::{
    group_senses, mix_ids, BatchWordsResponse, BookInfo, BooksResponse, BootstrapResponse,
    ExampleItem, SenseItem, ShelfBook, SimpleActionResponse, SyncCounts, SyncRequest, SyncResponse,
    WordDetail, USER_AGENT,
};
use crate::storage::{atomic_write_json, atomic_write_json_compact, read_json_bom_safe, AppLogger};
use aes::Aes256;
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use cbc::cipher::block_padding::{NoPadding, Pkcs7};
use cbc::cipher::{BlockDecryptMut, BlockEncryptMut, KeyIvInit};
use cbc::{Decryptor, Encryptor};
use chrono::{Local, NaiveDate};
use hmac::{Hmac, Mac};
use md5::Md5;
use percent_encoding::percent_decode_str;
use reqwest::header::{ACCEPT, CONTENT_TYPE, REFERER};
use reqwest::{redirect, Client};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha1::{Digest as Sha1Digest, Sha1};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{Cursor, Read};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{Mutex as AsyncMutex, Semaphore};
use url::Url;

pub const APP_ID: &str = "600000001";
pub const APP_VERSION: &str = "5.11.8";
pub const DEFAULT_API_BASE: &str = "https://api.beingfine.cn";
pub const DEFAULT_STATIC_BASE: &str = "https://static.beingfine.cn";
pub const DEFAULT_YOUDAO_BASE: &str = "https://dict.youdao.com";
pub const DEFAULT_LEXIS_BASE: &str = "https://langeasy.com.cn";
pub const IV: &[u8; 16] = b"IscoolInitVector";

const DB_KEY: &str = "arsenal iscool";
const WECHAT_APP_ID: &str = "wxd1c28eb2ddd752e8";
const WECHAT_APP_SECRET: &str = "692a13a745c67cbbeb3d925ca9f0bd90";
const FIXED_TOKEN: &str = "tk85bf4d7d70a4d5028187ba6dfb3649";
const FIXED_SECRET: &str = "v3secret220815b14bce52a606b2d488";
const API_PII_SECRET: &str = "c9619820c2cf473559d1d763ca1a9496";
const INITIAL_SYNC_EPOCH: &str = "1999-01-01 01:01:01";
const CATALOG_TTL_SECS: u64 = 24 * 3600;
const BATCH_SIZE: usize = 20;
const DICT_LOOKUP_CONCURRENCY: usize = 10;
const NEW_MAX_LEVEL: i32 = 3;
const DEFAULT_DIFFICULTY: f64 = 72.5;
const LEXICON_CACHE_VERSION: u32 = 1;

// ---------------------------------------------------------------- 强类型白名单与防清空拦截

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BbdcOp {
    LoginBySns,
    WordbooksByUpdateTime,
    StudyPlan,
    StudyPlanUpdate,
    UserWordbooks,
    UserStatProcess,
}

impl BbdcOp {
    fn service_and_post(self) -> (&'static str, bool) {
        match self {
            Self::LoginBySns => ("2/login/by-sns", true),
            Self::WordbooksByUpdateTime => ("bb/wordbooks/by-update-time", false),
            Self::StudyPlan => ("bb/studyplan", false),
            Self::StudyPlanUpdate => ("bb/studyplan/update", true),
            Self::UserWordbooks => ("bb/user/wordbooks", true),
            Self::UserStatProcess => ("bb/user-stat/process", true),
        }
    }
}

/// 严禁调用任何重置、清空或移除词书的官方接口，双重循环解码防御路径混淆。
pub fn is_forbidden_bbdc_service(raw: &str) -> bool {
    let mut cur = raw.split(['?', '#']).next().unwrap_or("").to_string();
    for _ in 0..5 {
        let decoded = percent_decode_str(&cur).decode_utf8_lossy().into_owned();
        if decoded == cur {
            break;
        }
        cur = decoded;
    }
    let normalized = cur.replace('\\', "/").to_ascii_lowercase();
    let mut collapsed = String::with_capacity(normalized.len());
    let mut prev_slash = false;
    for ch in normalized.chars() {
        if ch == '/' {
            if !prev_slash {
                collapsed.push('/');
            }
            prev_slash = true;
        } else {
            collapsed.push(ch);
            prev_slash = false;
        }
    }
    let trimmed = collapsed.trim_matches('/');
    const FORBIDDEN_TOKENS: [&str; 7] = [
        "reset",
        "reinit",
        "clear",
        "delete",
        "remove-wordbook",
        "remove_wordbook",
        "reset-logs",
    ];
    trimmed.split('/').any(|seg| {
        FORBIDDEN_TOKENS
            .iter()
            .any(|tok| seg == *tok || seg.contains(tok))
    })
}

// ---------------------------------------------------------------- 数据结构

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OfficialSession {
    pub user_id: String,
    pub token: String,
    pub secret: String,
    #[serde(default = "default_app_id")]
    pub app_id: String,
    #[serde(default = "default_version")]
    pub version: String,
    #[serde(default = "generate_anonymous_udid")]
    pub udid: String,
    #[serde(default = "default_channel")]
    pub channel: String,
    #[serde(default = "default_timezone")]
    pub timezone: String,
    #[serde(default = "default_pad")]
    pub pad: String,
    #[serde(default)]
    pub imported_at: String,
}

fn default_app_id() -> String {
    APP_ID.to_string()
}
fn default_version() -> String {
    APP_VERSION.to_string()
}
fn default_channel() -> String {
    "Baidu".to_string()
}
fn default_timezone() -> String {
    "480".to_string()
}
fn default_pad() -> String {
    "1".to_string()
}
fn default_daily() -> i64 {
    100
}
fn default_studymode() -> i64 {
    1
}

/// 生成不含任何本机硬件序列号、MAC 或用户信息的随机匿名会话标识。
fn generate_anonymous_udid() -> String {
    format!("bbdc{}", &random_nonce()[..20])
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct BookMeta {
    id: i64,
    code: String,
    name: String,
    version: i64,
    #[serde(default)]
    count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StudyPlan {
    #[serde(default)]
    mainbook_type: i64,
    #[serde(default)]
    mainbook_id: i64,
    #[serde(default = "default_daily")]
    mainbook_daily_learn: i64,
    #[serde(default)]
    mainbook_chapter_nos: Option<Value>,
    #[serde(default)]
    matebook_id: i64,
    #[serde(default)]
    matebook_daily_learn: i64,
    #[serde(default)]
    newword: i64,
    #[serde(default = "default_studymode")]
    studymode: i64,
}

impl Default for StudyPlan {
    fn default() -> Self {
        Self {
            mainbook_type: 0,
            mainbook_id: 0,
            mainbook_daily_learn: 100,
            mainbook_chapter_nos: None,
            matebook_id: 0,
            matebook_daily_learn: 0,
            newword: 0,
            studymode: 1,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WordRecord {
    #[serde(default)]
    pub wd: String,
    #[serde(default)]
    pub wi: String,
    #[serde(default)]
    pub st: i32,
    #[serde(default)]
    pub rd: String,
    #[serde(default)]
    pub pr: i32,
    #[serde(default)]
    pub du: i32,
    #[serde(default)]
    pub ef: f64,
    #[serde(default)]
    pub cf: i32,
    #[serde(default)]
    pub zu: String,
    #[serde(default)]
    pub lt: String,
    #[serde(default)]
    pub tp: i64,
    #[serde(default)]
    pub ut: String,
    #[serde(default)]
    pub rh: String,
    #[serde(default)]
    pub dh: String,
    #[serde(default)]
    pub ah: String,
    #[serde(default)]
    pub bt: String,
    #[serde(default)]
    pub bi: String,
    #[serde(default)]
    pub ft: String,
    // 日内与跨轮未完结内存/本地字段
    #[serde(default)]
    pub r1: i32,
    #[serde(default)]
    pub r2: i32,
    #[serde(default)]
    pub re_fail: i32,
    #[serde(default)]
    pub re_success: i32,
    #[serde(default)]
    pub c_fail: i32,
    #[serde(default)]
    pub test_mode: i32,
    #[serde(default)]
    pub user_rating: i32,
    #[serde(default)]
    pub level: i32,
    #[serde(default)]
    pub fail: i32,
    #[serde(default)]
    pub success: i32,
}

/// 上行记录防火墙：物理拒绝 `st = 0`（会重置单条学习进度）及未完结中间态上行。
pub fn validate_outgoing_stat_record(rec: &WordRecord) -> Result<(), String> {
    if rec.wd.trim().is_empty() {
        return Err("拒绝上传空词条记录".to_string());
    }
    if !matches!(rec.st, 3 | 9) {
        return Err(format!(
            "安全拦截：拒绝上传非完结或重置态记录 (st={})",
            rec.st
        ));
    }
    if rec.tp < 10000 {
        return Err(format!("安全拦截：记录 total_process 异常 (tp={})", rec.tp));
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct OfficialState {
    #[serde(default)]
    owner: String,
    #[serde(default)]
    book: Option<BookMeta>,
    #[serde(default)]
    plan: StudyPlan,
    #[serde(default)]
    records: HashMap<String, WordRecord>,
    #[serde(default)]
    pending: HashSet<String>,
    #[serde(default)]
    last_sync_time: String,
    /// 已完成服务端首次 `diff` 基线校验的词书代码；兼容已有非空记录旧存档在加载时自动补齐。
    #[serde(default)]
    hydrated_book: Option<String>,
    #[serde(default)]
    learning_date: String,
    #[serde(default)]
    learning_time: i64,
    #[serde(default)]
    updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct CatalogBook {
    #[serde(default)]
    id: i64,
    #[serde(default)]
    code: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    count: i64,
    #[serde(default)]
    version: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct CatalogCacheFile {
    #[serde(default)]
    fetched_epoch_secs: u64,
    #[serde(default)]
    books: Vec<CatalogBook>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct BookWord {
    #[serde(default)]
    id: i64,
    #[serde(default)]
    word: String,
    #[serde(default)]
    seq: i64,
    #[serde(default)]
    zpk: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct BookWordsCache {
    #[serde(default)]
    code: String,
    #[serde(default)]
    version: i64,
    #[serde(default)]
    words: Vec<BookWord>,
}

struct LoadedBook {
    code: String,
    version: i64,
    words: Vec<BookWord>,
    by_key: HashMap<String, usize>,
}

impl LoadedBook {
    fn new(code: String, version: i64, words: Vec<BookWord>) -> Self {
        let mut by_key = HashMap::with_capacity(words.len());
        for (idx, w) in words.iter().enumerate() {
            by_key.entry(record_key(&w.word)).or_insert(idx);
        }
        Self {
            code,
            version,
            words,
            by_key,
        }
    }

    fn get_by_key(&self, key: &str) -> Option<&BookWord> {
        self.by_key.get(key).and_then(|&idx| self.words.get(idx))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct LexiconCacheFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    entries: HashMap<String, CachedWordDetail>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedSense {
    pos: String,
    definition_cn: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedExample {
    id: String,
    content_en: String,
    content_cn: String,
    audio_us: String,
    audio_uk: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedWordDetail {
    word: String,
    ipa_uk: String,
    ipa_us: String,
    audio_uk: String,
    audio_us: String,
    senses: Vec<CachedSense>,
    example: Option<CachedExample>,
}

impl CachedWordDetail {
    fn into_word_detail(self, id: String) -> WordDetail {
        WordDetail {
            id,
            word: self.word,
            ipa_uk: self.ipa_uk,
            ipa_us: self.ipa_us,
            audio_uk: self.audio_uk,
            audio_us: self.audio_us,
            senses: self
                .senses
                .into_iter()
                .map(|s| SenseItem {
                    pos: s.pos,
                    definition_cn: s.definition_cn,
                })
                .collect(),
            examples: self
                .example
                .into_iter()
                .map(|e| ExampleItem {
                    id: e.id,
                    content_en: e.content_en,
                    content_cn: e.content_cn,
                    audio_us: e.audio_us,
                    audio_uk: e.audio_uk,
                })
                .collect(),
        }
    }

    fn from_word_detail(d: &WordDetail) -> Self {
        Self {
            word: d.word.clone(),
            ipa_uk: d.ipa_uk.clone(),
            ipa_us: d.ipa_us.clone(),
            audio_uk: d.audio_uk.clone(),
            audio_us: d.audio_us.clone(),
            senses: d
                .senses
                .iter()
                .map(|s| CachedSense {
                    pos: s.pos.clone(),
                    definition_cn: s.definition_cn.clone(),
                })
                .collect(),
            // 严格保证本地缓存与小窗展示至多保存 1 条精选例句。
            example: d.examples.first().map(|e| CachedExample {
                id: e.id.clone(),
                content_en: e.content_en.clone(),
                content_cn: e.content_cn.clone(),
                audio_us: e.audio_us.clone(),
                audio_uk: e.audio_uk.clone(),
            }),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct BbdcAnswerResponse {
    pub ok: bool,
    pub auth_expired: bool,
    pub error: Option<String>,
    pub completed: bool,
    pub state: i32,
}

#[derive(Debug, Clone, Deserialize)]
pub struct StudyAnswerInput {
    #[serde(default)]
    pub item_id: String,
    #[serde(default)]
    pub item_type: String,
    #[serde(default)]
    pub action: String,
}

#[derive(Debug)]
struct ApiError {
    message: String,
    auth_expired: bool,
}

impl ApiError {
    fn auth(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            auth_expired: true,
        }
    }
    fn other(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            auth_expired: false,
        }
    }
}

struct ApiResult {
    data: Value,
    sync_time: String,
    security_overwrite: bool,
    issued_token: Option<String>,
    issued_secret: Option<String>,
}

struct MemoryStore {
    loaded_from_disk: bool,
    session: Option<OfficialSession>,
    state: OfficialState,
    book_words: Option<Arc<LoadedBook>>,
    catalog: Option<CatalogCacheFile>,
    lexicon_loaded: bool,
    lexicon: HashMap<String, CachedWordDetail>,
}

struct BbdcInner {
    api_base: String,
    static_base: String,
    youdao_base: String,
    lexis_base: String,
    books_dir: PathBuf,
    session_path: PathBuf,
    state_path: PathBuf,
    catalog_path: PathBuf,
    lexicon_path: PathBuf,
    app_client: Client,
    dict_client: Client,
    logger: Arc<AppLogger>,
    mem: Mutex<MemoryStore>,
    /// 串行化 `bb/user-stat/process` 与词书切换，避免服务端 `#30134` 自碰撞并支持关窗优雅等待。
    sync_lock: AsyncMutex<()>,
}

#[derive(Clone)]
pub struct BbdcGateway {
    inner: Arc<BbdcInner>,
}

// ---------------------------------------------------------------- 签名、加解密与日期工具

fn sign_params(params: &BTreeMap<String, String>, secret: &str) -> Result<String, String> {
    if secret.len() != 32 {
        return Err("不背单词会话密钥长度异常，请重新扫码登录".to_string());
    }
    let content = params
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&");
    let cipher = Encryptor::<Aes256>::new(secret.as_bytes().into(), IV.into());
    let encrypted = cipher.encrypt_padded_vec_mut::<Pkcs7>(content.as_bytes());
    let b64 = BASE64.encode(encrypted);
    let digest = Md5::digest(b64.as_bytes());
    Ok(hex_lower(&digest))
}

fn aes_encrypt_pii_b64(plain: &str) -> Result<String, String> {
    let cipher = Encryptor::<Aes256>::new(API_PII_SECRET.as_bytes().into(), IV.into());
    let encrypted = cipher.encrypt_padded_vec_mut::<Pkcs7>(plain.as_bytes());
    Ok(BASE64.encode(encrypted))
}

fn wechat_qr_signature(app_id: &str, nonce: &str, sdk_ticket: &str, timestamp: &str) -> String {
    let raw =
        format!("appid={app_id}&noncestr={nonce}&sdk_ticket={sdk_ticket}&timestamp={timestamp}");
    hex_lower(&<Sha1 as Sha1Digest>::digest(raw.as_bytes()))
}

fn random_nonce() -> String {
    static NONCE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = NONCE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let seed = format!("{nanos}:{}:{seq}", std::process::id());
    hex_lower(&<Sha1 as Sha1Digest>::digest(seed.as_bytes()))[..32].to_string()
}

fn decrypt_body(text: &str, secret: &str) -> Result<Vec<u8>, String> {
    if secret.len() != 32 {
        return Err("响应密钥长度异常".to_string());
    }
    let trimmed = text.trim();
    let raw = BASE64
        .decode(trimmed)
        .or_else(|_| {
            let padded = format!("{}{}", trimmed, "=".repeat((4 - trimmed.len() % 4) % 4));
            BASE64.decode(padded)
        })
        .map_err(|e| format!("响应 Base64 解码失败: {e}"))?;
    let cipher = Decryptor::<Aes256>::new(secret.as_bytes().into(), IV.into());
    cipher
        .decrypt_padded_vec_mut::<Pkcs7>(&raw)
        .map_err(|e| format!("响应解密失败: {e}"))
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn today_ymd() -> String {
    Local::now().format("%Y%m%d").to_string()
}

fn today_iso() -> String {
    Local::now().format("%Y-%m-%d").to_string()
}

fn today_sql() -> String {
    Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

fn now_ymd_hms() -> String {
    Local::now().format("%Y%m%d%H%M%S").to_string()
}

fn parse_ymd(raw: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(raw.trim(), "%Y%m%d").ok()
}

fn days_since_review(raw: &str) -> i64 {
    let Some(d) = parse_ymd(raw) else {
        return 0;
    };
    (Local::now().date_naive() - d).num_days()
}

fn today_after(days: i32) -> String {
    let date = Local::now().date_naive() + chrono::Duration::days(i64::from(days.max(0)));
    date.format("%Y%m%d").to_string()
}

fn record_key(word: &str) -> String {
    word.trim().to_ascii_lowercase()
}

// ---------------------------------------------------------------- SQLCipher 2 内存解密与最小 SQLite B-tree 读取

fn pbkdf2_hmac_sha1(
    password: &[u8],
    salt: &[u8],
    iterations: u32,
    out_len: usize,
) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(out_len);
    let mut block_index: u32 = 1;
    while out.len() < out_len {
        let mut mac = Hmac::<Sha1>::new_from_slice(password).map_err(|e| e.to_string())?;
        mac.update(salt);
        mac.update(&block_index.to_be_bytes());
        let mut u: [u8; 20] = mac.finalize().into_bytes().into();
        let mut t = u;
        for _ in 1..iterations.max(1) {
            let mut mac = Hmac::<Sha1>::new_from_slice(password).map_err(|e| e.to_string())?;
            mac.update(&u);
            u.copy_from_slice(&mac.finalize().into_bytes());
            for (ti, ui) in t.iter_mut().zip(u.iter()) {
                *ti ^= *ui;
            }
        }
        out.extend_from_slice(&t);
        block_index += 1;
    }
    out.truncate(out_len);
    Ok(out)
}

fn sqlcipher_page_hmac_sha1(key: &[u8], data: &[u8], page_no: u32) -> Result<[u8; 20], String> {
    let mut mac = Hmac::<Sha1>::new_from_slice(key).map_err(|e| e.to_string())?;
    mac.update(data);
    mac.update(&page_no.to_le_bytes());
    Ok(mac.finalize().into_bytes().into())
}

/// 纯内存解密 SQLCipher 2 词书容器（页大小 1024，PBKDF2-HMAC-SHA1 4000 轮，明文数据库不落盘）。
pub fn decrypt_sqlcipher_v2(encrypted: &[u8]) -> Result<Vec<u8>, String> {
    const PAGE: usize = 1024;
    const IV_OFF: usize = 976;
    const HMAC_OFF: usize = 992;
    const RESERVE: usize = 48;
    if encrypted.len() < PAGE || encrypted.len() % PAGE != 0 {
        return Err("词库数据库长度不符合 SQLCipher 页大小".to_string());
    }
    let salt = &encrypted[..16];
    let key = pbkdf2_hmac_sha1(DB_KEY.as_bytes(), salt, 4000, 32)?;
    let hmac_salt: Vec<u8> = salt.iter().map(|b| b ^ 0x3a).collect();
    let hmac_key = pbkdf2_hmac_sha1(&key, &hmac_salt, 2, 32)?;
    let pages = encrypted.len() / PAGE;
    let mut plain = Vec::with_capacity(encrypted.len());
    for p in 0..pages {
        let pg = &encrypted[p * PAGE..(p + 1) * PAGE];
        let start = if p == 0 { 16 } else { 0 };
        let cipher_len = PAGE - RESERVE - start;
        let iv = &pg[IV_OFF..HMAC_OFF];
        let mac = &pg[HMAC_OFF..HMAC_OFF + 20];
        let calc = sqlcipher_page_hmac_sha1(&hmac_key, &pg[start..HMAC_OFF], (p + 1) as u32)?;
        if calc.as_slice() != mac {
            return Err(format!("词库第 {} 页完整性校验失败", p + 1));
        }
        let cipher = Decryptor::<Aes256>::new(key.as_slice().into(), iv.into());
        let part = cipher
            .decrypt_padded_vec_mut::<NoPadding>(&pg[start..start + cipher_len])
            .map_err(|e| format!("词库第 {} 页解密失败: {e}", p + 1))?;
        if p == 0 {
            plain.extend_from_slice(b"SQLite format 3\0");
        }
        plain.extend_from_slice(&part);
        plain.resize(plain.len() + RESERVE, 0u8);
    }
    if plain.len() < 100
        || &plain[..16] != b"SQLite format 3\0"
        || u16::from_be_bytes([plain[16], plain[17]]) != 1024
        || plain[20] != 48
    {
        return Err("词库解密后的 SQLite 头校验失败".to_string());
    }
    Ok(plain)
}

#[derive(Debug, Clone)]
enum SqlValue {
    Null,
    Int(i64),
    Float,
    Text(String),
    Blob,
}

impl SqlValue {
    fn int_value(&self) -> Option<i64> {
        match self {
            Self::Int(v) => Some(*v),
            _ => None,
        }
    }
    fn text_value(&self) -> Option<&str> {
        match self {
            Self::Text(v) => Some(v.as_str()),
            _ => None,
        }
    }
}

fn sqlite_varint(data: &[u8], pos: &mut usize) -> Result<u64, String> {
    let mut value: u64 = 0;
    for i in 0..8 {
        if *pos >= data.len() {
            return Err("SQLite varint 越界".to_string());
        }
        let b = data[*pos];
        *pos += 1;
        value = (value << 7) | u64::from(b & 0x7f);
        if b < 0x80 {
            return Ok(value);
        }
        if i == 7 {
            if *pos >= data.len() {
                return Err("SQLite varint 越界".to_string());
            }
            let last = data[*pos];
            *pos += 1;
            return Ok((value << 8) | u64::from(last));
        }
    }
    Ok(value)
}

fn sqlite_serial_len(serial: u64) -> Result<usize, String> {
    Ok(match serial {
        0 | 8 | 9 => 0,
        1 => 1,
        2 => 2,
        3 => 3,
        4 => 4,
        5 => 6,
        6 | 7 => 8,
        10 | 11 => return Err("SQLite record 保留 serial type".to_string()),
        s if s >= 12 => ((s - 12) / 2) as usize,
        _ => 0,
    })
}

fn sqlite_read_record(payload: &[u8]) -> Result<Vec<SqlValue>, String> {
    let mut pos = 0usize;
    let header_len = sqlite_varint(payload, &mut pos)? as usize;
    if header_len < pos || header_len > payload.len() {
        return Err("SQLite record header 长度异常".to_string());
    }
    let mut serials = Vec::new();
    while pos < header_len {
        serials.push(sqlite_varint(payload, &mut pos)?);
    }
    let mut body = header_len;
    let mut out = Vec::with_capacity(serials.len());
    for serial in serials {
        let len = sqlite_serial_len(serial)?;
        if body + len > payload.len() {
            return Err("SQLite record body 越界".to_string());
        }
        let bytes = &payload[body..body + len];
        body += len;
        let value = match serial {
            0 => SqlValue::Null,
            1..=6 => {
                let mut v: i64 = if bytes.first().is_some_and(|b| b & 0x80 != 0) {
                    -1
                } else {
                    0
                };
                for b in bytes {
                    v = (v << 8) | i64::from(*b);
                }
                SqlValue::Int(v)
            }
            7 => SqlValue::Float,
            8 => SqlValue::Int(0),
            9 => SqlValue::Int(1),
            s if s >= 12 && s % 2 == 0 => SqlValue::Blob,
            _ => SqlValue::Text(String::from_utf8_lossy(bytes).into_owned()),
        };
        out.push(value);
    }
    Ok(out)
}

fn sqlite_walk_table(
    db: &[u8],
    page_size: usize,
    usable: usize,
    page_no: u32,
    rows: &mut Vec<Vec<SqlValue>>,
    depth: usize,
    rowid_as_col0: bool,
) -> Result<(), String> {
    if depth > 32 || page_no == 0 {
        return Err("SQLite B-tree 深度或页号异常".to_string());
    }
    let base = (page_no as usize - 1) * page_size;
    if base + page_size > db.len() {
        return Err("SQLite B-tree 页越界".to_string());
    }
    let page = &db[base..base + page_size];
    let hdr = if page_no == 1 { 100 } else { 0 };
    let page_type = page[hdr];
    let cell_count = u16::from_be_bytes([page[hdr + 3], page[hdr + 4]]) as usize;
    let ptr_start = hdr + if matches!(page_type, 2 | 5) { 12 } else { 8 };
    if ptr_start + cell_count * 2 > page_size {
        return Err("SQLite B-tree 单元指针越界".to_string());
    }
    match page_type {
        5 => {
            for i in 0..cell_count {
                let cell_off =
                    u16::from_be_bytes([page[ptr_start + i * 2], page[ptr_start + i * 2 + 1]])
                        as usize;
                if cell_off + 4 > page_size {
                    return Err("SQLite 内部页单元越界".to_string());
                }
                let child = u32::from_be_bytes([
                    page[cell_off],
                    page[cell_off + 1],
                    page[cell_off + 2],
                    page[cell_off + 3],
                ]);
                sqlite_walk_table(db, page_size, usable, child, rows, depth + 1, rowid_as_col0)?;
            }
            let right =
                u32::from_be_bytes([page[hdr + 8], page[hdr + 9], page[hdr + 10], page[hdr + 11]]);
            sqlite_walk_table(db, page_size, usable, right, rows, depth + 1, rowid_as_col0)?;
        }
        13 => {
            for i in 0..cell_count {
                let cell_off =
                    u16::from_be_bytes([page[ptr_start + i * 2], page[ptr_start + i * 2 + 1]])
                        as usize;
                if cell_off >= page_size - 4 {
                    return Err("SQLite 叶子单元越界".to_string());
                }
                let mut cell_pos = cell_off;
                let payload_len = sqlite_varint(&page[..usable], &mut cell_pos)? as usize;
                let rowid = sqlite_varint(&page[..usable], &mut cell_pos)?;
                let max_local = usable.saturating_sub(35);
                let min_local = ((usable.saturating_sub(12)) * 32 / 255).saturating_sub(23);
                let local_len = if payload_len <= max_local {
                    payload_len
                } else {
                    let k = min_local + ((payload_len - min_local) % (usable - 4));
                    if k <= max_local {
                        k
                    } else {
                        min_local
                    }
                };
                if cell_pos + local_len > page_size {
                    return Err("SQLite payload 本地部分越界".to_string());
                }
                let mut payload = page[cell_pos..cell_pos + local_len].to_vec();
                if payload_len > local_len {
                    let ov_off = cell_pos + local_len;
                    if ov_off + 4 > page_size {
                        return Err("SQLite overflow 指针越界".to_string());
                    }
                    let mut ov_page = u32::from_be_bytes([
                        page[ov_off],
                        page[ov_off + 1],
                        page[ov_off + 2],
                        page[ov_off + 3],
                    ]);
                    let mut remaining = payload_len - local_len;
                    while remaining > 0 {
                        if ov_page == 0 {
                            return Err("SQLite overflow 链提前结束".to_string());
                        }
                        let off = (ov_page as usize - 1) * page_size;
                        if off + page_size > db.len() {
                            return Err("SQLite overflow 页越界".to_string());
                        }
                        let ov = &db[off..off + page_size];
                        let next = u32::from_be_bytes([ov[0], ov[1], ov[2], ov[3]]);
                        let take = remaining.min(usable - 4);
                        payload.extend_from_slice(&ov[4..4 + take]);
                        remaining -= take;
                        ov_page = next;
                    }
                }
                let mut rec = sqlite_read_record(&payload)?;
                if rowid_as_col0 && matches!(rec.first(), Some(SqlValue::Null)) {
                    rec[0] = SqlValue::Int(rowid as i64);
                }
                rows.push(rec);
            }
        }
        _ => return Err(format!("SQLite 页类型 {page_type} 不支持")),
    }
    Ok(())
}

fn parse_book_words_from_sqlite(db: &[u8], code: &str) -> Result<Vec<BookWord>, String> {
    if db.len() < 100 || &db[..16] != b"SQLite format 3\0" {
        return Err("词库不是有效 SQLite 数据库".to_string());
    }
    let page_size = match u16::from_be_bytes([db[16], db[17]]) {
        1 => 65536usize,
        n if n >= 512 => n as usize,
        _ => return Err("SQLite 页大小异常".to_string()),
    };
    let reserved = db[20] as usize;
    if page_size <= reserved + 35 {
        return Err("SQLite 可用页大小异常".to_string());
    }
    let usable = page_size - reserved;
    let mut master = Vec::new();
    sqlite_walk_table(db, page_size, usable, 1, &mut master, 0, false)?;
    let table_name = format!("LangEasyLexisV3_{code}");
    let root_page = master
        .iter()
        .find(|row| {
            row.len() >= 4
                && row[0].text_value() == Some("table")
                && row[1].text_value() == Some(table_name.as_str())
        })
        .and_then(|row| row[3].int_value())
        .map(|v| v as u32)
        .ok_or_else(|| "词库中未找到单词表".to_string())?;
    let mut rows = Vec::new();
    sqlite_walk_table(db, page_size, usable, root_page, &mut rows, 0, true)?;
    let mut words = Vec::with_capacity(rows.len());
    for row in rows {
        if row.len() < 8 {
            continue;
        }
        let id = row[0].int_value().unwrap_or(0);
        let word = row[1].text_value().unwrap_or("").trim().to_string();
        let seq = row[3].int_value().unwrap_or(id);
        let zpk = row[7].text_value().unwrap_or("").trim().to_string();
        if id > 0 && !word.is_empty() {
            words.push(BookWord { id, word, seq, zpk });
        }
    }
    if words.is_empty() {
        return Err("词库单词表为空".to_string());
    }
    words.sort_by_key(|w| w.seq);
    Ok(words)
}

// ---------------------------------------------------------------- 官方记忆曲线引擎 (1:1 LeitnerCardInMemoryImp + SuperMemoryInMemoryImp)

fn word_difficulty(_word: &str) -> f64 {
    DEFAULT_DIFFICULTY
}

fn first_a_level_duration(diff: f64) -> i32 {
    ((diff / 10.0).round() as i32 - 1).clamp(5, 9)
}

fn speed_up_duration(diff: f64) -> i32 {
    ((diff * 0.056).exp() * 0.21).round() as i32
}

fn speed_up_duration_clamped(diff: f64) -> i32 {
    speed_up_duration(diff).clamp(7, 54)
}

/// 1:1 对应 `BBWordProcess.countConsecutiveScores`（忽略 `'X'/'x'`，区分 `'0'/'A'/'B'` 与 `'1'..='9'/'D'/'E'/'F'`）。
fn count_consecutive_scores(text: &str, pre: bool) -> i32 {
    let chars: Vec<char> = text.chars().collect();
    let len = if pre && !chars.is_empty() {
        chars.len() - 1
    } else {
        chars.len()
    };
    let mut low = 0;
    let mut high = 0;
    for c in chars.iter().take(len) {
        if matches!(c, '0' | 'A' | 'B' | 'a' | 'b') {
            low += 1;
            high = 0;
        } else if matches!(c, '1'..='9' | 'D' | 'E' | 'F' | 'd' | 'e' | 'f') {
            high += 1;
            low = 0;
        } else if !matches!(c, 'X' | 'x') && matches!(c, 'C' | 'c') && low >= high && low > 0 {
            high -= 1;
        }
    }
    if low >= high {
        low
    } else {
        -high
    }
}

fn reps_of(rh: &str) -> i32 {
    let seg = rh.rsplit('#').next().unwrap_or("");
    count_consecutive_scores(seg, false)
}

fn pre_reps_of(rh: &str) -> i32 {
    let seg = rh.rsplit('#').next().unwrap_or("");
    count_consecutive_scores(seg, true)
}

fn rating_tag(rating: i32) -> &'static str {
    match rating {
        1 => "A",
        2 => "B",
        3 => "C",
        4 => "D",
        5 => "E",
        6 => "F",
        _ => "",
    }
}

/// 1:1 对应 `BBWordProcess.setLearnHistory(isLearn, rhTag, dhTag)`。
fn set_learn_history(rec: &mut WordRecord, is_learn: bool, rh_tag: &str, dh_tag: &str) {
    if is_learn {
        if rec.dh.is_empty() {
            rec.dh = dh_tag.to_string();
        } else {
            let tail = rec.dh.rsplit('#').next().unwrap_or("").to_string();
            rec.dh = format!("{tail}#{dh_tag}");
        }
        if rec.rh.is_empty() {
            rec.rh = rh_tag.to_string();
        } else {
            let tail = rec.rh.rsplit('#').next().unwrap_or("").to_string();
            rec.rh = format!("{tail}#{rh_tag}");
        }
    } else {
        if rec.dh.is_empty() {
            rec.dh = dh_tag.to_string();
        } else {
            rec.dh = format!("{},{dh_tag}", rec.dh);
        }
        if rec.rh.is_empty() {
            rec.rh = rh_tag.to_string();
        } else {
            rec.rh.push_str(rh_tag);
        }
    }
}

fn set_learn_answer_history(rec: &mut WordRecord, fail_clamped: i32) {
    let tag = fail_clamped.clamp(0, 9).to_string();
    if rec.ah.is_empty() {
        rec.ah = tag;
    } else {
        let tail = rec.ah.rsplit('#').next().unwrap_or("").to_string();
        rec.ah = format!("{tail}#{tag}");
    }
}

fn review_test_mode(rec: &WordRecord) -> i32 {
    if rec.r2 == 3 {
        return 3;
    }
    match rec.re_success {
        0 => 0,
        1 => 1,
        2 => 2,
        _ => 3,
    }
}

fn review_rating(rec: &WordRecord) -> i32 {
    if rec.r1 == 3 {
        return 1;
    }
    if rec.r1 == 2 && rec.r2 == 3 && rec.re_fail == 0 {
        return 2;
    }
    if (rec.r1 == 2 && rec.r2 == 3 && rec.re_fail == 1)
        || (rec.r1 == 2 && rec.r2 == 2 && rec.re_fail == 0)
    {
        return 3;
    }
    if rec.r1 == 2 && rec.r2 == 2 && rec.re_fail == 1 {
        return 4;
    }
    if rec.r1 == 1 && rec.r2 == 3 && rec.re_fail == 1 {
        return 4;
    }
    if !(rec.r1 == 1 && rec.r2 == 2) && rec.re_fail < 2 {
        6
    } else {
        5
    }
}

fn calculate_review_duration(rec: &mut WordRecord, days_late: i64) {
    if rec.ef > 0.01 && rec.ef < 1.3 {
        rec.ef = 1.3;
    }
    let reps = reps_of(&rec.rh);
    let pre_reps = pre_reps_of(&rec.rh);
    let diff = word_difficulty(&rec.wd);
    match rec.user_rating {
        1 => {
            rec.ef += 0.15;
            if days_late > 0 {
                rec.du += (days_late / 2) as i32;
            }
            if reps == 2 && rec.pr == 1 {
                let round = (rec.ef * f64::from(rec.du)).round() as i32;
                rec.du = round.max(speed_up_duration_clamped(diff));
            } else if reps < 2 && rec.du < 3 {
                rec.du = first_a_level_duration(diff);
            } else {
                rec.du = (rec.ef * f64::from(rec.du)).round() as i32;
            }
        }
        2 => {
            if days_late > 0 {
                rec.du += (days_late / 4) as i32;
            }
            if reps == 2 && rec.pr == 1 {
                let round = (rec.ef * f64::from(rec.du)).round() as i32;
                let half = (f64::from(speed_up_duration_clamped(diff)) * 0.5).ceil() as i32;
                rec.du = round.max(half);
            } else if reps < 2 && rec.du < 3 {
                rec.du = (f64::from(first_a_level_duration(diff)) * 0.8).ceil() as i32;
            } else {
                rec.du = (f64::from(rec.du) * 1.2).round() as i32;
            }
        }
        3 => {
            rec.ef = (rec.ef - 0.25).max(1.3);
            rec.du = if pre_reps <= 1 { 3 } else { pre_reps * 3 };
        }
        4 => {
            rec.ef = (rec.ef - 0.5).max(1.3);
            rec.du = if rec.ef >= 1.7 { 2 } else { 1 };
            rec.pr = 1;
        }
        5 | 6 => {
            rec.ef = (rec.ef - 0.75).max(1.3);
            rec.du = 1;
            rec.pr = 1;
        }
        _ => {}
    }
    if rec.du < 1 {
        rec.du = 1;
    }
}

fn is_review_due(rec: &WordRecord, today: &str) -> bool {
    matches!(rec.st, 3 | 4) && !rec.rd.is_empty() && rec.rd.as_str() <= today
}

fn new_record(word: &BookWord, now: &str) -> WordRecord {
    WordRecord {
        wd: word.word.clone(),
        wi: word.id.to_string(),
        st: 2,
        level: 1,
        ef: 0.0,
        tp: 10000,
        zu: word.zpk.clone(),
        ut: now.to_string(),
        lt: "19990101010101".to_string(),
        ..Default::default()
    }
}

/// 1:1 对应 `LeitnerCardInMemoryImp`（`iReallyKnow` / `iDontKnow` / `tooEasy_internal`）。
pub fn apply_new_answer(rec: &mut WordRecord, action: &str) -> bool {
    rec.ut = today_sql();
    if rec.tp < 10000 {
        rec.tp = 10000;
    }
    if action == "too_easy" {
        rec.st = 9;
        rec.level = 0;
        rec.lt = now_ymd_hms();
        if rec.du <= 0 {
            rec.du = 1;
        }
        return true;
    }
    if action == "know" {
        rec.success += 1;
        if rec.level < 1 {
            rec.level = 1;
        }
        if rec.level >= NEW_MAX_LEVEL {
            rec.st = 3;
            rec.level = 0;
            if rec.ef > 0.0 {
                rec.du = 1;
            } else {
                rec.ef = 2.5;
                rec.du = if rec.fail > 0 { 1 } else { 3 };
            }
            rec.rd = today_after(rec.du);
            rec.lt = now_ymd_hms();
            rec.pr = 0;
            let fail_clamped = rec.fail.clamp(0, 9);
            let rh_tag = fail_clamped.to_string();
            set_learn_history(rec, true, &rh_tag, "0");
            set_learn_answer_history(rec, fail_clamped);
            rec.r1 = 0;
            rec.r2 = 0;
            rec.re_fail = 0;
            rec.re_success = 0;
            rec.c_fail = 0;
            rec.test_mode = 0;
            rec.user_rating = 0;
            return true;
        }
        rec.level += 1;
        rec.st = 2;
        false
    } else {
        rec.fail += 1;
        if rec.level > 1 {
            rec.c_fail += 1;
        }
        rec.st = 2;
        false
    }
}

/// 1:1 对应 `SuperMemoryInMemoryImp`（`reviewTheWord` / `tooEasy_internal`）。
pub fn apply_review_answer(rec: &mut WordRecord, action: &str) -> bool {
    rec.ut = today_sql();
    if rec.tp < 10000 {
        rec.tp = 10000;
    }
    if action == "too_easy" {
        if rec.st == 9 {
            rec.du = 89;
        } else if rec.du <= 0 {
            rec.du = 1;
        }
        rec.st = 9;
        if rec.pr == 0 {
            rec.pr = 1;
        }
        rec.r1 = 0;
        rec.r2 = 0;
        rec.re_fail = 0;
        rec.re_success = 0;
        rec.c_fail = 0;
        rec.test_mode = 0;
        rec.user_rating = 0;
        return true;
    }
    let code = match action {
        "know" => 3,
        "may_know" | "hint" | "remember" => 2,
        _ => 1,
    };
    let old_test_mode = rec.test_mode;
    if rec.r1 == 0 {
        rec.r1 = code;
        rec.r2 = code;
        rec.c_fail = 0;
        if code == 1 {
            rec.re_fail += 1;
            rec.c_fail += 1;
        }
        if code == 2 {
            rec.re_success += 1;
        }
    } else {
        if rec.c_fail > 0 && code == 3 {
            rec.r2 = 2;
        } else {
            rec.r2 = code;
        }
        if code == 1 {
            rec.re_fail += 1;
            rec.c_fail += 1;
            if rec.c_fail >= 3 && rec.test_mode != 2 {
                rec.re_success += 1;
            }
        }
        if rec.r2 == 2 {
            rec.re_success += 1;
        }
    }
    rec.test_mode = review_test_mode(rec);
    if old_test_mode != rec.test_mode {
        rec.c_fail = 0;
    }
    if rec.test_mode == 3 {
        rec.user_rating = review_rating(rec);
    }
    if rec.user_rating == 0 {
        rec.st = 4;
        return false;
    }
    rec.st = 3;
    rec.r1 = 0;
    rec.r2 = 0;
    rec.re_fail = 0;
    rec.c_fail = 0;
    rec.re_success = 0;
    rec.test_mode = 0;
    rec.pr += 1;

    let duration_before = rec.du.max(1);
    let days = days_since_review(&rec.rd);
    let duration2 = if days > 0 {
        duration_before + days as i32
    } else {
        duration_before
    };
    let dh_seg = if days > 0 {
        format!("{duration_before}+{days}")
    } else {
        duration_before.to_string()
    };
    let tag = rating_tag(rec.user_rating);
    if !tag.is_empty() {
        set_learn_history(rec, false, tag, &dh_seg);
    }
    calculate_review_duration(rec, days);
    if rec.user_rating == 1 && duration2 >= 55 {
        rec.st = 9;
        if rec.du <= 90 {
            rec.du = 91;
        }
    } else if rec.du > 90 {
        if rec.user_rating == 1 || rec.user_rating == 2 {
            rec.du = (duration_before + 90) / 2;
        } else {
            rec.du = duration_before;
        }
    }
    rec.rd = today_after(rec.du);
    rec.user_rating = 0;
    true
}

// ---------------------------------------------------------------- 单请求词典 + 单条高亮例句解析

const POS_PREFIXES: [&str; 22] = [
    "vt. & vi.",
    "vi. & vt.",
    "int. n.",
    "adj.",
    "adv.",
    "prep.",
    "pron.",
    "conj.",
    "abbr.",
    "aux.",
    "art.",
    "num.",
    "int.",
    "phr.",
    "vt.",
    "vi.",
    "pl.",
    "n.",
    "v.",
    "a.",
    "ad.",
    "excl.",
];

pub fn split_pos_and_definition(raw_line: &str) -> Option<(String, String)> {
    let trimmed = raw_line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    for prefix in POS_PREFIXES {
        if lower.starts_with(prefix) {
            let rest = trimmed[prefix.len()..].trim();
            if !rest.is_empty() {
                return Some((trimmed[..prefix.len()].to_string(), rest.to_string()));
            }
        }
    }
    if let Some(dot_idx) = trimmed.find('.') {
        if dot_idx > 0
            && dot_idx <= 12
            && trimmed[..dot_idx]
                .chars()
                .all(|c| c.is_ascii_alphabetic() || c == '&' || c == ' ')
        {
            let pos = trimmed[..=dot_idx].trim().to_string();
            let rest = trimmed[dot_idx + 1..].trim();
            if !rest.is_empty() {
                return Some((pos, rest.to_string()));
            }
        }
    }
    Some((String::new(), trimmed.to_string()))
}

fn parse_interpret_lines(raw: &str) -> Vec<SenseItem> {
    let mut raw_values = Vec::new();
    for line in raw.lines() {
        if let Some((pos, def)) = split_pos_and_definition(line) {
            raw_values.push(json!({ "pos": pos, "definition_cn": def }));
        }
    }
    group_senses(&raw_values)
}

/// 将有道 `sentence-eng` 中的 `<b>...</b>` 安全转为扇贝同款 `<vocab>...</vocab>`，剥离其它 HTML 标签；
/// 若源句未带 `<b>`，则对首个匹配的单词边界做 `<vocab>` 包裹。
pub fn normalize_example_highlight(sentence_plain: &str, sentence_eng: &str, word: &str) -> String {
    if !sentence_eng.trim().is_empty() {
        let mut out = String::with_capacity(sentence_eng.len() + 16);
        let mut rest = sentence_eng.trim();
        while let Some(lt) = rest.find('<') {
            out.push_str(&rest[..lt]);
            let after_lt = &rest[lt + 1..];
            if let Some(gt) = after_lt.find('>') {
                let tag = after_lt[..gt].trim().to_ascii_lowercase();
                if tag == "b" {
                    out.push_str("<vocab>");
                } else if tag == "/b" {
                    out.push_str("</vocab>");
                }
                rest = &after_lt[gt + 1..];
            } else {
                out.push('<');
                rest = after_lt;
            }
        }
        out.push_str(rest);
        if out.contains("<vocab>") && out.contains("</vocab>") {
            return out;
        }
    }

    let plain = sentence_plain.trim();
    let target = word.trim();
    if plain.is_empty() || target.is_empty() || !plain.is_ascii() || !target.is_ascii() {
        return plain.to_string();
    }
    let p_low = plain.to_ascii_lowercase();
    let t_low = target.to_ascii_lowercase();
    let mut from = 0usize;
    while let Some(rel) = p_low[from..].find(&t_low) {
        let start = from + rel;
        let end = start + t_low.len();
        let left_ok = start == 0 || !p_low.as_bytes()[start - 1].is_ascii_alphabetic();
        let right_ok =
            end >= p_low.len() || !p_low.as_bytes()[end].is_ascii_alphabetic() || t_low.len() >= 4;
        if left_ok && right_ok {
            return format!(
                "{}<vocab>{}</vocab>{}",
                &plain[..start],
                &plain[start..end],
                &plain[end..]
            );
        }
        from = start + 1;
    }
    plain.to_string()
}

fn build_dictvoice_url(
    youdao_base: &str,
    fragment_or_word: &str,
    fallback_type: Option<&str>,
) -> String {
    let base = youdao_base.trim_end_matches('/');
    let s = fragment_or_word.trim();
    if s.is_empty() {
        return String::new();
    }
    if s.contains('=') || s.contains('&') || s.contains('+') {
        return format!("{base}/dictvoice?audio={s}");
    }
    let Ok(mut u) = Url::parse(&format!("{base}/dictvoice")) else {
        return String::new();
    };
    {
        let mut qp = u.query_pairs_mut();
        qp.append_pair("audio", s);
        if let Some(t) = fallback_type {
            qp.append_pair("type", t);
        } else {
            qp.append_pair("le", "eng");
        }
    }
    u.into()
}

/// 从有道双语例句列表中**严格遴选至多 1 条**最适配 270×310 小窗的例句（绝不返回 3 条）。
pub fn pick_single_youdao_example(val: &Value, word: &str, youdao_base: &str) -> Vec<ExampleItem> {
    let Some(pairs) = val
        .pointer("/blng_sents_part/sentence-pair")
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };

    let mut best: Option<(i32, usize, ExampleItem)> = None;
    for (idx, pair) in pairs.iter().enumerate() {
        let plain_en = pair
            .get("sentence")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if plain_en.is_empty() {
            continue;
        }
        let eng_hl = pair
            .get("sentence-eng")
            .and_then(Value::as_str)
            .unwrap_or("");
        let cn = pair
            .get("sentence-translation")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let content_en = normalize_example_highlight(plain_en, eng_hl, word);
        let len = plain_en.chars().count();

        // 评分：有中文翻译优先 + 含目标词高亮优先 + 适合 270x310 小窗的中短句优先。
        let mut score = 0i32;
        if !cn.is_empty() {
            score += 40;
        }
        if content_en.contains("<vocab>") {
            score += 20;
        }
        if (24..=96).contains(&len) {
            score += 25;
        } else if (14..=130).contains(&len) {
            score += 12;
        }

        let speech = pair
            .get("sentence-speech")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let audio = if !speech.is_empty() {
            build_dictvoice_url(youdao_base, speech, None)
        } else {
            build_dictvoice_url(youdao_base, plain_en, None)
        };
        let candidate = ExampleItem {
            id: format!("yd-{idx}"),
            content_en,
            content_cn: cn,
            audio_us: audio.clone(),
            audio_uk: audio,
        };

        let replace = match &best {
            None => true,
            Some((best_score, best_idx, _)) => {
                score > *best_score || (score == *best_score && idx < *best_idx)
            }
        };
        if replace {
            best = Some((score, idx, candidate));
        }
    }

    best.into_iter().map(|(_, _, item)| item).collect()
}

pub fn parse_youdao_word_detail(
    id: &str,
    fallback_word: &str,
    val: &Value,
    youdao_base: &str,
) -> Option<WordDetail> {
    let ec_word = val
        .pointer("/ec/word")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())?;

    let canonical = ec_word
        .pointer("/return-phrase/l/i")
        .and_then(|v| {
            v.as_str()
                .map(str::to_string)
                .or_else(|| v.as_array()?.first()?.as_str().map(str::to_string))
        })
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback_word.to_string());

    let clean_ipa = |k: &str| -> String {
        ec_word
            .get(k)
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .trim_matches('/')
            .trim()
            .to_string()
    };
    let ipa_uk = clean_ipa("ukphone");
    let ipa_us = clean_ipa("usphone");

    let uk_speech = ec_word
        .get("ukspeech")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let us_speech = ec_word
        .get("usspeech")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let audio_uk = if !uk_speech.is_empty() {
        build_dictvoice_url(youdao_base, uk_speech, Some("1"))
    } else {
        build_dictvoice_url(youdao_base, &canonical, Some("1"))
    };
    let audio_us = if !us_speech.is_empty() {
        build_dictvoice_url(youdao_base, us_speech, Some("2"))
    } else {
        build_dictvoice_url(youdao_base, &canonical, Some("2"))
    };

    let mut raw_senses = Vec::new();
    if let Some(trs) = ec_word.get("trs").and_then(Value::as_array) {
        for tr_entry in trs {
            let text = tr_entry
                .pointer("/tr/0/l/i/0")
                .and_then(Value::as_str)
                .or_else(|| tr_entry.pointer("/tr/0/l/i").and_then(Value::as_str))
                .unwrap_or("");
            for line in text.lines() {
                if let Some((pos, def)) = split_pos_and_definition(line) {
                    raw_senses.push(json!({ "pos": pos, "definition_cn": def }));
                }
            }
        }
    }
    let senses = group_senses(&raw_senses);
    if senses.is_empty() {
        return None;
    }

    let examples = pick_single_youdao_example(val, &canonical, youdao_base);

    Some(WordDetail {
        id: id.to_string(),
        word: canonical,
        ipa_uk,
        ipa_us,
        audio_uk,
        audio_us,
        senses,
        examples,
    })
}

async fn lookup_single_word_remote(
    client: &Client,
    youdao_base: &str,
    lexis_base: &str,
    id: &str,
) -> Option<WordDetail> {
    let query_word = id.trim();
    if query_word.is_empty() {
        return None;
    }

    let mut youdao_val: Option<Value> = None;
    if let Ok(mut u) = Url::parse(&format!("{}/jsonapi", youdao_base.trim_end_matches('/'))) {
        u.query_pairs_mut()
            .append_pair("q", query_word)
            .append_pair(
                "dicts",
                r#"{"count":2,"dicts":[["ec"],["blng_sents_part"]]}"#,
            );
        if let Ok(resp) = client
            .get(u)
            .header(REFERER, "https://www.youdao.com/")
            .header(ACCEPT, "application/json, text/plain, */*")
            .timeout(Duration::from_secs(10))
            .send()
            .await
        {
            if resp.status().is_success() {
                if let Ok(val) = resp.json::<Value>().await {
                    if let Some(detail) =
                        parse_youdao_word_detail(id, query_word, &val, youdao_base)
                    {
                        return Some(detail);
                    }
                    youdao_val = Some(val);
                }
            }
        }
    }

    // 罕见短语在有道 `ec` 未命中时才回退一次 `loadLexisList.action`。
    let mut fb_url = Url::parse(&format!(
        "{}/loadLexisList.action",
        lexis_base.trim_end_matches('/')
    ))
    .ok()?;
    fb_url
        .query_pairs_mut()
        .append_pair("strict", "1")
        .append_pair("word", query_word);
    let resp = client
        .get(fb_url)
        .header(ACCEPT, "application/json, text/plain, */*")
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let val: Value = resp.json().await.ok()?;
    let first = val.get("wordlist")?.as_array()?.first()?;
    let interpret = first
        .get("interpret")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if interpret.is_empty() {
        return None;
    }
    let canonical = first
        .get("word")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(query_word)
        .to_string();
    let clean = |k: &str| {
        first
            .get(k)
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .trim_matches('/')
            .to_string()
    };
    let senses = parse_interpret_lines(interpret);
    let examples = youdao_val
        .as_ref()
        .map(|v| pick_single_youdao_example(v, &canonical, youdao_base))
        .unwrap_or_default();

    Some(WordDetail {
        id: id.to_string(),
        word: canonical.clone(),
        ipa_uk: clean("uk_pron"),
        ipa_us: clean("us_pron"),
        audio_uk: build_dictvoice_url(youdao_base, &canonical, Some("1")),
        audio_us: build_dictvoice_url(youdao_base, &canonical, Some("2")),
        senses,
        examples,
    })
}

// ---------------------------------------------------------------- BbdcGateway 实现

struct OutgoingStatSnapshot {
    book_code: String,
    last_sync: String,
    uploaded_keys: Vec<String>,
    stat_values: Vec<Value>,
}

impl BbdcGateway {
    pub fn new(data_dir: PathBuf, logger: Arc<AppLogger>) -> Result<Self, String> {
        Self::with_bases(
            data_dir,
            logger,
            DEFAULT_API_BASE,
            DEFAULT_STATIC_BASE,
            DEFAULT_YOUDAO_BASE,
            DEFAULT_LEXIS_BASE,
        )
    }

    pub fn with_bases(
        data_dir: PathBuf,
        logger: Arc<AppLogger>,
        api_base: impl Into<String>,
        static_base: impl Into<String>,
        youdao_base: impl Into<String>,
        lexis_base: impl Into<String>,
    ) -> Result<Self, String> {
        let app_client = Client::builder()
            .user_agent("okhttp/4.12.0")
            .pool_max_idle_per_host(12)
            .connect_timeout(Duration::from_secs(8))
            .timeout(Duration::from_secs(25))
            .build()
            .map_err(|e| format!("failed to build BBDC app client: {e}"))?;

        // 严格无 Cookie、禁止重定向的公共词典客户端，物理隔离用户身份与查词流量。
        let dict_client = Client::builder()
            .user_agent(USER_AGENT)
            .redirect(redirect::Policy::none())
            .pool_max_idle_per_host(16)
            .connect_timeout(Duration::from_secs(6))
            .timeout(Duration::from_secs(12))
            .build()
            .map_err(|e| format!("failed to build BBDC dict client: {e}"))?;

        let books_dir = data_dir.join("bbdc-books");
        fs::create_dir_all(&books_dir)
            .map_err(|e| format!("create bbdc book cache dir failed: {e}"))?;

        Ok(Self {
            inner: Arc::new(BbdcInner {
                api_base: api_base.into().trim_end_matches('/').to_string(),
                static_base: static_base.into().trim_end_matches('/').to_string(),
                youdao_base: youdao_base.into().trim_end_matches('/').to_string(),
                lexis_base: lexis_base.into().trim_end_matches('/').to_string(),
                session_path: data_dir.join("bbdc-session.json"),
                state_path: data_dir.join("bbdc-official.json"),
                catalog_path: data_dir.join("bbdc-catalog.json"),
                lexicon_path: books_dir.join("lexicon-cache.json"),
                books_dir,
                app_client,
                dict_client,
                logger,
                mem: Mutex::new(MemoryStore {
                    loaded_from_disk: false,
                    session: None,
                    state: OfficialState::default(),
                    book_words: None,
                    catalog: None,
                    lexicon_loaded: false,
                    lexicon: HashMap::new(),
                }),
                sync_lock: AsyncMutex::new(()),
            }),
        })
    }

    /// 等待当前在途的 `bb/user-stat/process` 同步结束（用于关窗优雅停机）。
    pub async fn wait_for_inflight_sync(&self, timeout: Duration) {
        let _ = tokio::time::timeout(timeout, self.inner.sync_lock.lock()).await;
    }

    fn ensure_store_loaded<'a>(&'a self, guard: &'a mut std::sync::MutexGuard<'_, MemoryStore>) {
        if !guard.loaded_from_disk {
            guard.session = read_json_bom_safe::<OfficialSession>(&self.inner.session_path);
            let mut st =
                read_json_bom_safe::<OfficialState>(&self.inner.state_path).unwrap_or_default();
            // 兼容旧版存档：若已有该账号、词书与服务端 sync_time，标记已同步基线。
            if st.hydrated_book.is_none() && !st.last_sync_time.is_empty() {
                if let Some(book) = st.book.as_ref() {
                    st.hydrated_book = Some(book.code.clone());
                }
            }
            if let Some(sess) = guard.session.as_ref() {
                if !st.owner.is_empty() && st.owner != sess.user_id {
                    st = OfficialState {
                        owner: sess.user_id.clone(),
                        ..Default::default()
                    };
                } else if st.owner.is_empty() {
                    st.owner = sess.user_id.clone();
                }
            }
            guard.state = st;
            guard.loaded_from_disk = true;
        }
    }

    fn ensure_lexicon_loaded(&self, guard: &mut std::sync::MutexGuard<'_, MemoryStore>) {
        if !guard.lexicon_loaded {
            if let Some(file) = read_json_bom_safe::<LexiconCacheFile>(&self.inner.lexicon_path) {
                if file.version == LEXICON_CACHE_VERSION {
                    guard.lexicon = file.entries;
                }
            }
            guard.lexicon_loaded = true;
        }
    }

    fn session_snapshot(&self) -> Option<OfficialSession> {
        let mut guard = self.inner.mem.lock().unwrap_or_else(|e| e.into_inner());
        self.ensure_store_loaded(&mut guard);
        guard.session.clone()
    }

    fn persist_session(&self, session: OfficialSession) -> Result<(), String> {
        atomic_write_json(&self.inner.session_path, &session, true)?;
        let mut guard = self.inner.mem.lock().unwrap_or_else(|e| e.into_inner());
        self.ensure_store_loaded(&mut guard);
        if guard.state.owner != session.user_id {
            guard.state = OfficialState {
                owner: session.user_id.clone(),
                ..Default::default()
            };
            let _ = atomic_write_json_compact(&self.inner.state_path, &guard.state, true, true);
        }
        guard.session = Some(session);
        Ok(())
    }

    fn persist_state_snapshot(
        &self,
        snapshot: &OfficialState,
        sync_disk: bool,
    ) -> Result<(), String> {
        atomic_write_json_compact(&self.inner.state_path, snapshot, true, sync_disk)
    }

    // ------------------------------------------------------------ 微信独立扫码登录

    async fn wechat_get_json(&self, url: Url) -> Result<Value, ApiError> {
        let resp = self
            .inner
            .app_client
            .get(url)
            .timeout(Duration::from_secs(20))
            .send()
            .await
            .map_err(|e| ApiError::other(format!("微信登录接口网络错误: {e}")))?;
        if !resp.status().is_success() {
            return Err(ApiError::other(format!(
                "微信登录接口 HTTP {}",
                resp.status().as_u16()
            )));
        }
        resp.json::<Value>()
            .await
            .map_err(|e| ApiError::other(format!("微信登录响应解析失败: {e}")))
    }

    async fn wechat_sdk_ticket(&self) -> Result<String, ApiError> {
        let mut token_url = Url::parse("https://api.weixin.qq.com/cgi-bin/token")
            .map_err(|e| ApiError::other(e.to_string()))?;
        token_url
            .query_pairs_mut()
            .append_pair("grant_type", "client_credential")
            .append_pair("appid", WECHAT_APP_ID)
            .append_pair("secret", WECHAT_APP_SECRET);
        let token_resp = self.wechat_get_json(token_url).await?;
        let access_token = token_resp
            .get("access_token")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ApiError::other(format!(
                    "获取微信令牌失败: {}",
                    token_resp
                        .get("errmsg")
                        .and_then(Value::as_str)
                        .unwrap_or("未知错误")
                ))
            })?;

        let mut ticket_url = Url::parse("https://api.weixin.qq.com/cgi-bin/ticket/getticket")
            .map_err(|e| ApiError::other(e.to_string()))?;
        ticket_url
            .query_pairs_mut()
            .append_pair("access_token", access_token)
            .append_pair("type", "2");
        let ticket_resp = self.wechat_get_json(ticket_url).await?;
        ticket_resp
            .get("ticket")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .ok_or_else(|| {
                ApiError::other(format!(
                    "获取微信 sdk_ticket 失败: {}",
                    ticket_resp
                        .get("errmsg")
                        .and_then(Value::as_str)
                        .unwrap_or("未知错误")
                ))
            })
    }

    pub async fn qr_start(&self) -> QrStartResponse {
        match self.qr_start_inner().await {
            Ok((uuid, qr_image)) => QrStartResponse {
                ok: true,
                uuid: Some(uuid),
                qr_image: Some(qr_image),
                error: None,
            },
            Err(e) => QrStartResponse {
                ok: false,
                uuid: None,
                qr_image: None,
                error: Some(e.message),
            },
        }
    }

    async fn qr_start_inner(&self) -> Result<(String, String), ApiError> {
        let ticket = self.wechat_sdk_ticket().await?;
        let nonce = random_nonce();
        let ts = now_epoch_secs().to_string();
        let signature = wechat_qr_signature(WECHAT_APP_ID, &nonce, &ticket, &ts);
        let mut url = Url::parse("https://open.weixin.qq.com/connect/sdk/qrconnect")
            .map_err(|e| ApiError::other(e.to_string()))?;
        url.query_pairs_mut()
            .append_pair("appid", WECHAT_APP_ID)
            .append_pair("noncestr", &nonce)
            .append_pair("timestamp", &ts)
            .append_pair("scope", "snsapi_userinfo")
            .append_pair("signature", &signature);
        let resp = self.wechat_get_json(url).await?;
        let errcode = resp.get("errcode").and_then(as_i64).unwrap_or(-1);
        if errcode != 0 {
            return Err(ApiError::other(format!(
                "微信二维码生成失败: {}",
                resp.get("errmsg")
                    .and_then(Value::as_str)
                    .unwrap_or("未知错误")
            )));
        }
        let uuid = resp
            .get("uuid")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ApiError::other("微信二维码响应缺少 uuid"))?
            .to_string();
        let qr_b64 = resp
            .pointer("/qrcode/qrcodebase64")
            .and_then(Value::as_str)
            .or_else(|| resp.pointer("/qrcode/qrcodeBase64").and_then(Value::as_str))
            .or_else(|| resp.get("qrcode").and_then(Value::as_str))
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ApiError::other("微信二维码响应缺少图像"))?;
        Ok((uuid, format!("data:image/jpeg;base64,{qr_b64}")))
    }

    async fn complete_qr_login(&self, wx_code: &str) -> Result<(), ApiError> {
        let mut token_url = Url::parse("https://api.weixin.qq.com/sns/oauth2/access_token")
            .map_err(|e| ApiError::other(e.to_string()))?;
        token_url
            .query_pairs_mut()
            .append_pair("appid", WECHAT_APP_ID)
            .append_pair("secret", WECHAT_APP_SECRET)
            .append_pair("code", wx_code)
            .append_pair("grant_type", "authorization_code");
        let token_resp = self.wechat_get_json(token_url).await?;
        if let Some(code) = token_resp.get("errcode").and_then(as_i64) {
            if code != 0 {
                return Err(ApiError::other(format!(
                    "微信授权码换取令牌失败: {}",
                    token_resp
                        .get("errmsg")
                        .and_then(Value::as_str)
                        .unwrap_or("未知错误")
                )));
            }
        }
        let wx_access_token = token_resp
            .get("access_token")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ApiError::other("微信授权响应缺少 access_token"))?
            .to_string();
        let openid = token_resp
            .get("openid")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ApiError::other("微信授权响应缺少 openid"))?
            .to_string();
        let unionid_from_token = token_resp
            .get("unionid")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        let mut info_url = Url::parse("https://api.weixin.qq.com/sns/userinfo")
            .map_err(|e| ApiError::other(e.to_string()))?;
        info_url
            .query_pairs_mut()
            .append_pair("access_token", &wx_access_token)
            .append_pair("openid", &openid)
            .append_pair("lang", "zh_CN");
        let info = self
            .wechat_get_json(info_url)
            .await
            .unwrap_or_else(|_| json!({}));
        let nickname = info.get("nickname").and_then(Value::as_str).unwrap_or("");
        let unionid = if !unionid_from_token.is_empty() {
            unionid_from_token
        } else {
            info.get("unionid")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        };
        let sex = info.get("sex").and_then(as_i64).unwrap_or(0).to_string();
        let avatar = info.get("headimgurl").and_then(Value::as_str).unwrap_or("");

        // 仅按协议加密必填字段，地区与个人主页留空，最小化个人信息传输。
        let anon_udid = generate_anonymous_udid();
        let guest = OfficialSession {
            user_id: "0".to_string(),
            token: FIXED_TOKEN.to_string(),
            secret: FIXED_SECRET.to_string(),
            app_id: default_app_id(),
            version: default_version(),
            udid: anon_udid.clone(),
            channel: default_channel(),
            timezone: default_timezone(),
            pad: default_pad(),
            imported_at: today_sql(),
        };
        let empty_enc = aes_encrypt_pii_b64("").map_err(ApiError::other)?;
        let extras = vec![
            ("platform", "wechat".to_string()),
            ("sns_id", openid),
            ("sns_id_v27", unionid.clone()),
            (
                "nickname",
                aes_encrypt_pii_b64(nickname).map_err(ApiError::other)?,
            ),
            (
                "gender",
                aes_encrypt_pii_b64(&sex).map_err(ApiError::other)?,
            ),
            (
                "avatar",
                aes_encrypt_pii_b64(avatar).map_err(ApiError::other)?,
            ),
            ("profile_page", empty_enc.clone()),
            ("location", empty_enc),
            ("union_id", unionid),
            ("access_token", wx_access_token),
        ];
        let login = self.api_call(&guest, BbdcOp::LoginBySns, &extras).await?;
        let user_id = login
            .data
            .pointer("/user_info/id")
            .and_then(as_i64)
            .filter(|id| *id > 0)
            .ok_or_else(|| ApiError::other("官方登录响应缺少用户标识"))?
            .to_string();
        let token = login
            .issued_token
            .filter(|s| s.len() == 32)
            .ok_or_else(|| ApiError::other("官方登录响应缺少会话凭证"))?;
        let secret = login
            .issued_secret
            .filter(|s| s.len() == 32)
            .ok_or_else(|| ApiError::other("官方登录响应缺少会话密钥"))?;

        let new_session = OfficialSession {
            user_id,
            token,
            secret,
            app_id: default_app_id(),
            version: default_version(),
            udid: anon_udid,
            channel: default_channel(),
            timezone: default_timezone(),
            pad: default_pad(),
            imported_at: today_sql(),
        };
        self.persist_session(new_session).map_err(ApiError::other)?;
        self.inner
            .logger
            .log("INFO", "BBDC official session established");
        Ok(())
    }

    pub async fn qr_poll(&self, uuid: &str, _last: Option<&str>) -> QrPollResponse {
        if uuid.trim().is_empty() {
            return QrPollResponse {
                status: "error".to_string(),
                code: 0,
                msg: Some("缺少二维码标识".to_string()),
                saved: None,
            };
        }
        let Ok(mut url) = Url::parse("https://long.open.weixin.qq.com/connect/l/qrconnect") else {
            return QrPollResponse {
                status: "error".to_string(),
                code: 0,
                msg: Some("无效的轮询地址".to_string()),
                saved: None,
            };
        };
        url.query_pairs_mut()
            .append_pair("f", "json")
            .append_pair("uuid", uuid.trim());
        let resp = match self
            .inner
            .app_client
            .get(url)
            .timeout(Duration::from_secs(40))
            .send()
            .await
        {
            Ok(r) if r.status().is_success() => r,
            Ok(r) => {
                return QrPollResponse {
                    status: "error".to_string(),
                    code: i32::from(r.status().as_u16()),
                    msg: Some("微信登录轮询失败".to_string()),
                    saved: None,
                }
            }
            Err(e) if e.is_timeout() => {
                return QrPollResponse {
                    status: "waiting".to_string(),
                    code: 408,
                    msg: None,
                    saved: None,
                }
            }
            Err(e) => {
                return QrPollResponse {
                    status: "error".to_string(),
                    code: 0,
                    msg: Some(format!("微信登录轮询网络错误: {e}")),
                    saved: None,
                }
            }
        };
        let val: Value = match resp.json().await {
            Ok(v) => v,
            Err(e) => {
                return QrPollResponse {
                    status: "error".to_string(),
                    code: 0,
                    msg: Some(format!("微信登录轮询响应解析失败: {e}")),
                    saved: None,
                }
            }
        };
        let errcode = val.get("wx_errcode").and_then(as_i64).unwrap_or(0) as i32;
        let wx_code = val.get("wx_code").and_then(Value::as_str).unwrap_or("");
        match errcode {
            408 => QrPollResponse {
                status: "waiting".to_string(),
                code: 408,
                msg: None,
                saved: None,
            },
            404 => QrPollResponse {
                status: "scanned".to_string(),
                code: 404,
                msg: None,
                saved: None,
            },
            405 => {
                if wx_code.is_empty() {
                    return QrPollResponse {
                        status: "error".to_string(),
                        code: 405,
                        msg: Some("微信已确认但未返回授权码".to_string()),
                        saved: None,
                    };
                }
                match self.complete_qr_login(wx_code).await {
                    Ok(()) => QrPollResponse {
                        status: "confirmed".to_string(),
                        code: 405,
                        msg: None,
                        saved: Some(vec!["bbdc-session".to_string()]),
                    },
                    Err(e) => QrPollResponse {
                        status: "error".to_string(),
                        code: 405,
                        msg: Some(e.message),
                        saved: None,
                    },
                }
            }
            402 | 500 => QrPollResponse {
                status: "expired".to_string(),
                code: errcode,
                msg: Some("二维码已过期".to_string()),
                saved: None,
            },
            403 => QrPollResponse {
                status: "cancelled".to_string(),
                code: 403,
                msg: Some("已取消扫码登录".to_string()),
                saved: None,
            },
            _ => QrPollResponse {
                status: "error".to_string(),
                code: errcode,
                msg: Some(format!("微信登录轮询返回异常状态 {errcode}")),
                saved: None,
            },
        }
    }

    pub async fn logout(&self) -> Result<(), String> {
        let _sync_guard = self.inner.sync_lock.lock().await;
        {
            let mut guard = self.inner.mem.lock().unwrap_or_else(|e| e.into_inner());
            guard.session = None;
            guard.state = OfficialState::default();
            guard.loaded_from_disk = true;
        }
        for p in [&self.inner.session_path, &self.inner.state_path] {
            if p.exists() {
                fs::remove_file(p).map_err(|e| format!("删除登录态失败: {e}"))?;
            }
        }
        self.inner.logger.log("INFO", "BBDC session cleared");
        Ok(())
    }

    // ------------------------------------------------------------ 官方 API v3 通信

    async fn api_call(
        &self,
        session: &OfficialSession,
        op: BbdcOp,
        extra: &[(&str, String)],
    ) -> Result<ApiResult, ApiError> {
        let (service, post) = op.service_and_post();
        if is_forbidden_bbdc_service(service) {
            return Err(ApiError::other("安全拦截：禁止调用任何重置或删除词书端点"));
        }
        let mut last_error = None;
        for attempt in 0..5u64 {
            match self.api_call_once(session, service, extra, post).await {
                Ok(res) => {
                    if res.security_overwrite && session.user_id != "0" {
                        self.apply_rotated_security(
                            &session.user_id,
                            res.issued_token.as_deref(),
                            res.issued_secret.as_deref(),
                        );
                    }
                    return Ok(res);
                }
                Err(e) if e.message.contains("#30134") && attempt < 4 => {
                    last_error = Some(e);
                    tokio::time::sleep(Duration::from_millis(300 * (attempt + 1))).await;
                }
                Err(e) => return Err(e),
            }
        }
        Err(last_error.unwrap_or_else(|| ApiError::other("数据同步中，请稍后重试")))
    }

    fn apply_rotated_security(
        &self,
        user_id: &str,
        issued_token: Option<&str>,
        issued_secret: Option<&str>,
    ) {
        let next_session = {
            let mut guard = self.inner.mem.lock().unwrap_or_else(|e| e.into_inner());
            self.ensure_store_loaded(&mut guard);
            let Some(cur) = guard.session.as_mut() else {
                return;
            };
            if cur.user_id != user_id {
                return;
            }
            let mut changed = false;
            if let Some(tok) = issued_token.filter(|s| s.len() == 32 && *s != cur.token) {
                cur.token = tok.to_string();
                changed = true;
            }
            if let Some(sec) = issued_secret.filter(|s| s.len() == 32 && *s != cur.secret) {
                cur.secret = sec.to_string();
                changed = true;
            }
            if !changed {
                return;
            }
            cur.clone()
        };
        let _ = atomic_write_json(&self.inner.session_path, &next_session, true);
    }

    async fn api_call_once(
        &self,
        session: &OfficialSession,
        service: &str,
        extra: &[(&str, String)],
        post: bool,
    ) -> Result<ApiResult, ApiError> {
        if session.user_id.trim().is_empty() || session.token.trim().is_empty() {
            return Err(ApiError::auth("不背单词登录态不完整"));
        }
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .to_string();
        let mut params = BTreeMap::new();
        params.insert("app_id".to_string(), session.app_id.clone());
        params.insert("udid".to_string(), session.udid.clone());
        params.insert("version".to_string(), session.version.clone());
        params.insert("channel".to_string(), session.channel.clone());
        params.insert("umid".to_string(), String::new());
        params.insert("device".to_string(), String::new());
        params.insert("timezone".to_string(), session.timezone.clone());
        params.insert("pad".to_string(), session.pad.clone());
        params.insert("type".to_string(), service.to_string());
        params.insert("user_id".to_string(), session.user_id.clone());
        params.insert("token".to_string(), session.token.clone());
        params.insert("timestamp".to_string(), ts.clone());
        for (k, v) in extra {
            params.insert((*k).to_string(), v.clone());
        }
        let sign = sign_params(&params, &session.secret).map_err(ApiError::other)?;
        params.insert("sign".to_string(), sign);
        let url = format!("{}/v3/{service}/{ts}", self.inner.api_base);
        let response = if post {
            self.inner
                .app_client
                .post(&url)
                .header(ACCEPT, "application/json")
                .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(REFERER, "https://app.bbdc.cn")
                .form(&params)
                .send()
                .await
        } else {
            self.inner
                .app_client
                .get(&url)
                .header(ACCEPT, "application/json")
                .header(REFERER, "https://app.bbdc.cn")
                .query(&params)
                .send()
                .await
        }
        .map_err(|e| ApiError::other(format!("不背单词接口网络错误: {e}")))?;

        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(ApiError::other(format!("不背单词接口 HTTP {status}")));
        }
        let root: Value = serde_json::from_str(&text)
            .map_err(|_| ApiError::other("不背单词接口返回了无法解析的数据"))?;
        let code = root.get("result_code").and_then(as_i64).unwrap_or(-1);
        if code != 200 {
            let msg = root
                .pointer("/error_body/user_msg")
                .and_then(Value::as_str)
                .unwrap_or("不背单词接口拒绝了请求")
                .to_string();
            if matches!(code, 30102 | 30104 | 30108 | 30109 | 30175 | 30176) {
                return Err(ApiError::auth(format!("{msg} (#{code})")));
            }
            return Err(ApiError::other(format!("{msg} (#{code})")));
        }

        let security_overwrite = root
            .get("security_overwrite")
            .or_else(|| root.get("v3_security_overwrite"))
            .and_then(as_i64)
            .unwrap_or(0)
            == 1;
        let issued_token = root
            .pointer("/v3_security/token")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let issued_secret = root
            .pointer("/v3_security/secret")
            .and_then(Value::as_str)
            .filter(|s| s.len() == 32)
            .map(str::to_string);

        let mut body = String::new();
        let data_encrypted = root.get("data_encrypted").and_then(as_i64).unwrap_or(0);
        if let Some(s) = root.get("data_body").and_then(Value::as_str) {
            if data_encrypted == 1 && !s.is_empty() {
                let decrypt_key = issued_secret.as_deref().unwrap_or(&session.secret);
                let plain = decrypt_body(s, decrypt_key).map_err(ApiError::other)?;
                body = String::from_utf8(plain)
                    .map_err(|e| ApiError::other(format!("响应不是 UTF-8: {e}")))?;
            } else if !s.is_empty() {
                body = s.to_string();
            }
        }
        let data = if body.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(&body).unwrap_or_else(|_| json!({ "text": body }))
        };
        let sync_time = data
            .get("sync_time")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        Ok(ApiResult {
            data,
            sync_time,
            security_overwrite,
            issued_token,
            issued_secret,
        })
    }

    // ------------------------------------------------------------ 词书目录（内存 + 本地 TTL 缓存）与选书

    async fn get_catalog(&self, session: &OfficialSession) -> Result<Vec<CatalogBook>, ApiError> {
        let now = now_epoch_secs();
        {
            let mut guard = self.inner.mem.lock().unwrap_or_else(|e| e.into_inner());
            if guard.catalog.is_none() {
                guard.catalog = read_json_bom_safe::<CatalogCacheFile>(&self.inner.catalog_path);
            }
            if let Some(cached) = guard.catalog.as_ref() {
                if !cached.books.is_empty()
                    && now.saturating_sub(cached.fetched_epoch_secs) < CATALOG_TTL_SECS
                {
                    return Ok(cached.books.clone());
                }
            }
        }

        let data = self
            .api_call(session, BbdcOp::WordbooksByUpdateTime, &[])
            .await?
            .data;
        let raw_books = data
            .get("books")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut books = Vec::with_capacity(raw_books.len());
        for b in raw_books {
            if let Ok(book) = serde_json::from_value::<CatalogBook>(b) {
                if !book.code.is_empty() {
                    books.push(book);
                }
            }
        }
        if books.is_empty() {
            return Err(ApiError::other("官方词书目录为空"));
        }

        let cache_file = CatalogCacheFile {
            fetched_epoch_secs: now,
            books: books.clone(),
        };
        let _ = atomic_write_json_compact(&self.inner.catalog_path, &cache_file, false, false);
        {
            let mut guard = self.inner.mem.lock().unwrap_or_else(|e| e.into_inner());
            guard.catalog = Some(cache_file);
        }
        Ok(books)
    }

    async fn fetch_plan(
        &self,
        session: &OfficialSession,
        book_id: i64,
    ) -> Result<StudyPlan, ApiError> {
        let data = self
            .api_call(
                session,
                BbdcOp::StudyPlan,
                &[
                    ("mainbook_type", "0".to_string()),
                    ("mainbook_id", book_id.to_string()),
                ],
            )
            .await?
            .data;
        let plan_val = match data.get("studyplan") {
            Some(Value::String(s)) => {
                serde_json::from_str::<Value>(s).unwrap_or_else(|_| json!({}))
            }
            Some(v) => v.clone(),
            None => json!({}),
        };
        let mut p = StudyPlan::default();
        if let Some(obj) = plan_val.as_object() {
            p.mainbook_type = obj.get("mainbook_type").and_then(as_i64).unwrap_or(0);
            p.mainbook_id = obj.get("mainbook_id").and_then(as_i64).unwrap_or(book_id);
            p.mainbook_daily_learn = obj
                .get("mainbook_daily_learn")
                .and_then(as_i64)
                .filter(|&v| v > 0)
                .unwrap_or(100);
            p.mainbook_chapter_nos = obj.get("mainbook_chapter_nos").cloned();
            p.matebook_id = obj.get("matebook_id").and_then(as_i64).unwrap_or(0);
            p.matebook_daily_learn = obj
                .get("matebook_daily_learn")
                .and_then(as_i64)
                .unwrap_or(0);
            p.newword = obj.get("newword").and_then(as_i64).unwrap_or(0);
            p.studymode = obj.get("studymode").and_then(as_i64).unwrap_or(1);
        } else {
            p.mainbook_id = book_id;
        }
        Ok(p)
    }

    /// 设置页词书下拉：命中缓存时 0 网络请求、`< 2ms` 返回与扇贝对称的 `BooksResponse`。
    pub async fn get_books(&self) -> BooksResponse {
        let Some(session) = self.session_snapshot() else {
            return BooksResponse {
                ok: false,
                auth_expired: true,
                error: Some("请先扫码登录不背单词".to_string()),
                current_book_id: None,
                books: Vec::new(),
            };
        };
        let catalog = match self.get_catalog(&session).await {
            Ok(v) => v,
            Err(e) => {
                return BooksResponse {
                    ok: false,
                    auth_expired: e.auth_expired,
                    error: Some(e.message),
                    current_book_id: None,
                    books: Vec::new(),
                };
            }
        };

        let (cur_book, learned_in_cur) = {
            let mut guard = self.inner.mem.lock().unwrap_or_else(|e| e.into_inner());
            self.ensure_store_loaded(&mut guard);
            let learned = guard
                .state
                .records
                .values()
                .filter(|r| matches!(r.st, 3 | 4 | 9))
                .count() as i64;
            (guard.state.book.clone(), learned)
        };

        let mut current_code = None;
        let mut books: Vec<ShelfBook> = catalog
            .into_iter()
            .map(|b| {
                let is_cur = cur_book
                    .as_ref()
                    .is_some_and(|c| c.code == b.code || (c.id != 0 && c.id == b.id));
                if is_cur {
                    current_code = Some(b.code.clone());
                }
                ShelfBook {
                    book_id: b.code,
                    title: b.name,
                    dictionary_id: "bbdc".to_string(),
                    word_num: b.count,
                    finished_count: if is_cur { learned_in_cur } else { 0 },
                    is_current: is_cur,
                }
            })
            .collect();

        // 当前词书置顶，其余维持官方目录顺序。
        books.sort_by_key(|b| !b.is_current);

        BooksResponse {
            ok: true,
            auth_expired: false,
            error: None,
            current_book_id: current_code,
            books,
        }
    }

    pub async fn select_book(&self, code: &str) -> SimpleActionResponse {
        let _sync_guard = self.inner.sync_lock.lock().await;
        let Some(session) = self.session_snapshot() else {
            return SimpleActionResponse {
                ok: false,
                http_status: 401,
                auth_expired: true,
                error: Some("请先扫码登录不背单词".to_string()),
            };
        };
        let code = code.trim();
        if code.is_empty() || !code.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return SimpleActionResponse {
                ok: false,
                http_status: 400,
                auth_expired: false,
                error: Some("词书标识无效".to_string()),
            };
        }

        // 切书前先把旧书所有待同步完结进度安全刷到服务端，绝不丢弃旧书进度。
        if let Err(e) = self.flush_pending_inner(&session).await {
            return SimpleActionResponse {
                ok: false,
                http_status: if e.auth_expired { 401 } else { 502 },
                auth_expired: e.auth_expired,
                error: Some(format!(
                    "旧词书进度尚未同步完成，已中止切书以防丢进度: {}",
                    e.message
                )),
            };
        }

        let catalog = match self.get_catalog(&session).await {
            Ok(v) => v,
            Err(e) => {
                return SimpleActionResponse {
                    ok: false,
                    http_status: if e.auth_expired { 401 } else { 502 },
                    auth_expired: e.auth_expired,
                    error: Some(e.message),
                };
            }
        };
        let Some(book) = catalog.into_iter().find(|b| b.code == code) else {
            return SimpleActionResponse {
                ok: false,
                http_status: 404,
                auth_expired: false,
                error: Some("官方词书目录中没有该词书".to_string()),
            };
        };

        let fallback_plan = {
            let mut guard = self.inner.mem.lock().unwrap_or_else(|e| e.into_inner());
            self.ensure_store_loaded(&mut guard);
            if guard
                .state
                .book
                .as_ref()
                .is_some_and(|cur| cur.code == book.code)
            {
                return SimpleActionResponse {
                    ok: true,
                    http_status: 200,
                    auth_expired: false,
                    error: None,
                };
            }
            guard.state.plan.clone()
        };

        // 优先拉取目标词书在服务端已有的计划配置，保留用户设置的每日词量与模式。
        let mut plan = self
            .fetch_plan(&session, book.id)
            .await
            .unwrap_or(fallback_plan);
        plan.mainbook_type = 0;
        plan.mainbook_id = book.id;
        plan.mainbook_chapter_nos = None;
        if plan.mainbook_daily_learn <= 0 {
            plan.mainbook_daily_learn = 100;
        }

        let mut extra = vec![
            ("mainbook_type", "0".to_string()),
            ("mainbook_id", book.id.to_string()),
            (
                "mainbook_daily_learn",
                plan.mainbook_daily_learn.to_string(),
            ),
        ];
        if let Some(ch) = plan.mainbook_chapter_nos.as_ref().filter(|v| !v.is_null()) {
            extra.push(("mainbook_chapter_nos", ch.to_string()));
        }
        extra.extend([
            ("matebook_id", plan.matebook_id.to_string()),
            (
                "matebook_daily_learn",
                plan.matebook_daily_learn.to_string(),
            ),
            ("newword", plan.newword.to_string()),
            ("studymode", plan.studymode.to_string()),
        ]);

        if let Err(e) = self
            .api_call(&session, BbdcOp::StudyPlanUpdate, &extra)
            .await
        {
            return SimpleActionResponse {
                ok: false,
                http_status: if e.auth_expired { 401 } else { 502 },
                auth_expired: e.auth_expired,
                error: Some(e.message),
            };
        }
        let _ = self
            .api_call(
                &session,
                BbdcOp::UserWordbooks,
                &[
                    ("book_code", book.code.clone()),
                    ("book_version", book.version.to_string()),
                    ("newword", "0".to_string()),
                ],
            )
            .await;

        let snapshot = {
            let mut guard = self.inner.mem.lock().unwrap_or_else(|e| e.into_inner());
            self.ensure_store_loaded(&mut guard);
            guard.state.owner = session.user_id.clone();
            guard.state.book = Some(BookMeta {
                id: book.id,
                code: book.code,
                name: book.name,
                version: book.version,
                count: book.count,
            });
            guard.state.plan = plan;
            guard.state.records.clear();
            guard.state.pending.clear();
            guard.state.last_sync_time.clear();
            guard.state.hydrated_book = None;
            guard.state.updated_at = today_sql();
            guard.state.clone()
        };

        if let Err(e) = self.persist_state_snapshot(&snapshot, true) {
            return SimpleActionResponse {
                ok: false,
                http_status: 500,
                auth_expired: false,
                error: Some(e),
            };
        }

        SimpleActionResponse {
            ok: true,
            http_status: 200,
            auth_expired: false,
            error: None,
        }
    }

    // ------------------------------------------------------------ 词书词表（内存 O(1) 索引 + 本地缓存）

    async fn ensure_book_loaded(&self, book: &BookMeta) -> Result<Arc<LoadedBook>, ApiError> {
        let version = if book.version > 0 { book.version } else { 1 };
        {
            let guard = self.inner.mem.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(loaded) = guard.book_words.as_ref() {
                if loaded.code == book.code && loaded.version == version {
                    return Ok(Arc::clone(loaded));
                }
            }
        }

        if !book
            .code
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            return Err(ApiError::other("词书标识包含非法字符"));
        }

        let path = self
            .inner
            .books_dir
            .join(format!("{}.words.json", book.code));
        if let Some(cache) = read_json_bom_safe::<BookWordsCache>(&path) {
            if cache.version == version && !cache.words.is_empty() {
                let loaded = Arc::new(LoadedBook::new(book.code.clone(), version, cache.words));
                let mut guard = self.inner.mem.lock().unwrap_or_else(|e| e.into_inner());
                guard.book_words = Some(Arc::clone(&loaded));
                return Ok(loaded);
            }
        }

        let code = &book.code;
        let url = format!(
            "{}/dicts/v3/{code}/{version}/LangEasyLexisV3_{code}.db.zip",
            self.inner.static_base
        );
        let resp = self
            .inner
            .app_client
            .get(&url)
            .header(REFERER, "https://app.bbdc.cn")
            .send()
            .await
            .map_err(|e| ApiError::other(format!("词库下载失败: {e}")))?;
        if !resp.status().is_success() {
            return Err(ApiError::other(format!("词库下载 HTTP {}", resp.status())));
        }
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| ApiError::other(format!("词库读取失败: {e}")))?;
        let mut zip = zip::ZipArchive::new(Cursor::new(bytes))
            .map_err(|e| ApiError::other(format!("词库压缩包损坏: {e}")))?;
        let mut extracted = None;
        for i in 0..zip.len() {
            let mut file = zip
                .by_index(i)
                .map_err(|e| ApiError::other(e.to_string()))?;
            if file.name().ends_with(".db") {
                let mut db = Vec::new();
                file.read_to_end(&mut db)
                    .map_err(|e| ApiError::other(e.to_string()))?;
                extracted = Some(db);
                break;
            }
        }
        let Some(encrypted_db) = extracted else {
            return Err(ApiError::other("词库压缩包内没有数据库文件"));
        };
        let plain_db = decrypt_sqlcipher_v2(&encrypted_db).map_err(ApiError::other)?;
        let words = parse_book_words_from_sqlite(&plain_db, code).map_err(ApiError::other)?;
        let cache = BookWordsCache {
            code: book.code.clone(),
            version,
            words: words.clone(),
        };
        let _ = atomic_write_json_compact(&path, &cache, false, false);
        let loaded = Arc::new(LoadedBook::new(book.code.clone(), version, words));
        {
            let mut guard = self.inner.mem.lock().unwrap_or_else(|e| e.into_inner());
            guard.book_words = Some(Arc::clone(&loaded));
        }
        Ok(loaded)
    }

    // ------------------------------------------------------------ 单次增量合并同步（上传完结 pending + 拉取增量 diff）

    fn prepare_outgoing_stat_snapshot(
        &self,
        expected_user: &str,
    ) -> Result<Option<OutgoingStatSnapshot>, String> {
        let mut guard = self.inner.mem.lock().unwrap_or_else(|e| e.into_inner());
        self.ensure_store_loaded(&mut guard);
        if guard.state.owner != expected_user {
            return Ok(None);
        }
        let Some(book) = guard.state.book.clone() else {
            return Ok(None);
        };
        let hydrated = guard.state.hydrated_book.as_deref() == Some(book.code.as_str());
        let last_sync = if hydrated && !guard.state.last_sync_time.is_empty() {
            guard.state.last_sync_time.clone()
        } else {
            INITIAL_SYNC_EPOCH.to_string()
        };

        let mut uploaded_keys = Vec::new();
        let mut stat_values = Vec::new();
        if hydrated {
            for key in &guard.state.pending {
                if let Some(rec) = guard.state.records.get(key) {
                    if matches!(rec.st, 3 | 9) {
                        validate_outgoing_stat_record(rec)?;
                        uploaded_keys.push(key.clone());
                        stat_values.push(record_to_stat_value(rec));
                    }
                }
            }
        }
        Ok(Some(OutgoingStatSnapshot {
            book_code: book.code,
            last_sync,
            uploaded_keys,
            stat_values,
        }))
    }

    async fn sync_process_combined(&self, session: &OfficialSession) -> Result<usize, ApiError> {
        let Some(OutgoingStatSnapshot {
            book_code,
            last_sync,
            uploaded_keys,
            stat_values,
        }) = self
            .prepare_outgoing_stat_snapshot(&session.user_id)
            .map_err(ApiError::other)?
        else {
            return Ok(0);
        };

        let stat_str =
            serde_json::to_string(&stat_values).map_err(|e| ApiError::other(e.to_string()))?;
        let extra = vec![
            ("mainbook", book_code.clone()),
            ("newword", "0".to_string()),
            ("matebook", String::new()),
            ("last_sync_time", last_sync.clone()),
            ("stat", stat_str),
        ];

        let res = self
            .api_call(session, BbdcOp::UserStatProcess, &extra)
            .await?;
        let mut diff_records = Vec::new();
        if let Some(arr) = res.data.get("diff").and_then(Value::as_array) {
            for item in arr {
                if let Ok(rec) = parse_record(item) {
                    if !rec.wd.is_empty() {
                        diff_records.push(rec);
                    }
                }
            }
        }

        let submitted_count = uploaded_keys.len();
        let snapshot = {
            let mut guard = self.inner.mem.lock().unwrap_or_else(|e| e.into_inner());
            self.ensure_store_loaded(&mut guard);
            let same_ctx = guard.state.owner == session.user_id
                && guard
                    .state
                    .book
                    .as_ref()
                    .is_some_and(|b| b.code == book_code);
            if !same_ctx {
                return Ok(0);
            }

            if last_sync == INITIAL_SYNC_EPOCH && guard.state.hydrated_book.is_none() {
                // 首次全量基线拉取：以服务端记录为权威基底，叠加任何本地未完结态。
                let pending_local: HashMap<String, WordRecord> = guard
                    .state
                    .records
                    .iter()
                    .filter(|(k, _)| guard.state.pending.contains(*k))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                let mut merged = HashMap::with_capacity(diff_records.len() + pending_local.len());
                for rec in diff_records {
                    merged.insert(record_key(&rec.wd), rec);
                }
                for (k, mut loc) in pending_local {
                    if let Some(srv) = merged.get(&k) {
                        preserve_server_metadata(&mut loc, srv);
                    }
                    merged.insert(k, loc);
                }
                guard.state.records = merged;
            } else {
                // 增量同步：仅更新服务端变更且未被本地新动作覆盖的词条。
                for srv in diff_records {
                    let k = record_key(&srv.wd);
                    if guard.state.pending.contains(&k) && !uploaded_keys.contains(&k) {
                        if let Some(loc) = guard.state.records.get_mut(&k) {
                            preserve_server_metadata(loc, &srv);
                        }
                    } else {
                        guard.state.records.insert(k, srv);
                    }
                }
            }

            for k in &uploaded_keys {
                guard.state.pending.remove(k);
            }
            if !res.sync_time.is_empty() {
                guard.state.last_sync_time = res.sync_time;
            } else if guard.state.last_sync_time.is_empty() {
                guard.state.last_sync_time = today_sql();
            }
            guard.state.hydrated_book = Some(book_code);
            guard.state.updated_at = today_sql();
            guard.state.clone()
        };

        let _ = self.persist_state_snapshot(&snapshot, true);
        Ok(submitted_count)
    }

    async fn flush_pending_inner(&self, session: &OfficialSession) -> Result<usize, ApiError> {
        let has_uploadable = {
            let mut guard = self.inner.mem.lock().unwrap_or_else(|e| e.into_inner());
            self.ensure_store_loaded(&mut guard);
            let hydrated = guard
                .state
                .book
                .as_ref()
                .is_some_and(|b| guard.state.hydrated_book.as_deref() == Some(b.code.as_str()));
            hydrated
                && guard.state.pending.iter().any(|k| {
                    guard
                        .state
                        .records
                        .get(k)
                        .is_some_and(|r| matches!(r.st, 3 | 9))
                })
        };
        if !has_uploadable {
            let snapshot = {
                let mut guard = self.inner.mem.lock().unwrap_or_else(|e| e.into_inner());
                self.ensure_store_loaded(&mut guard);
                guard.state.clone()
            };
            let _ = self.persist_state_snapshot(&snapshot, false);
            return Ok(0);
        }
        self.sync_process_combined(session).await
    }

    // ------------------------------------------------------------ 并行 Bootstrap + 内联 20 词预取

    pub async fn bootstrap(&self, order: &str, prefetch: usize) -> BootstrapResponse {
        let _sync_guard = self.inner.sync_lock.lock().await;
        let Some(session) = self.session_snapshot() else {
            return empty_bootstrap(false, false, None);
        };

        let book_opt = {
            let mut guard = self.inner.mem.lock().unwrap_or_else(|e| e.into_inner());
            self.ensure_store_loaded(&mut guard);
            guard.state.book.clone()
        };
        let Some(book) = book_opt else {
            return BootstrapResponse {
                logged_in: true,
                auth_expired: false,
                not_ready: false,
                error: None,
                book: None,
                statuses: json!({}),
                queue: json!({}),
                prefetched_words: HashMap::new(),
            };
        };

        // 三路并行：拉取学习计划 + 词表内存/本地/CDN 加载 + 单次增量进度合并同步。
        let (plan_res, words_res, sync_res) = tokio::join!(
            self.fetch_plan(&session, book.id),
            self.ensure_book_loaded(&book),
            self.sync_process_combined(&session),
        );

        let plan = match plan_res {
            Ok(p) => p,
            Err(e) if e.auth_expired => return empty_bootstrap(false, true, Some(e.message)),
            Err(e) => return empty_bootstrap(true, false, Some(e.message)),
        };
        let loaded_book = match words_res {
            Ok(w) => w,
            Err(e) => return empty_bootstrap(!e.auth_expired, e.auth_expired, Some(e.message)),
        };
        if let Err(e) = sync_res {
            return empty_bootstrap(!e.auth_expired, e.auth_expired, Some(e.message));
        }

        let today_ymd_str = today_ymd();
        let today_iso_str = today_iso();

        let (book_info, statuses, queue, prefetch_ids, snapshot_to_save) = {
            let mut guard = self.inner.mem.lock().unwrap_or_else(|e| e.into_inner());
            self.ensure_store_loaded(&mut guard);
            guard.state.plan = plan;
            if guard.state.learning_date != today_iso_str {
                guard.state.learning_date = today_iso_str.clone();
                guard.state.learning_time = 0;
            }
            let learning_time = guard.state.learning_time;

            let learned_today = guard
                .state
                .records
                .values()
                .filter(|r| r.st >= 3 && r.lt.starts_with(&today_ymd_str))
                .count() as i64;

            let mut due: Vec<&WordRecord> = guard
                .state
                .records
                .values()
                .filter(|r| is_review_due(r, &today_ymd_str))
                .collect();
            due.sort_by(|a, b| a.rd.cmp(&b.rd).then_with(|| a.wd.cmp(&b.wd)));
            let due_total = due.len();

            let mut new_candidates: Vec<&BookWord> = Vec::new();
            for w in &loaded_book.words {
                let is_unlearned = match guard.state.records.get(&record_key(&w.word)) {
                    None => true,
                    Some(r) => matches!(r.st, 0..=2),
                };
                if is_unlearned {
                    new_candidates.push(w);
                }
            }
            let unlearned_count = new_candidates.len() as i64;
            let plan_daily = guard.state.plan.mainbook_daily_learn.max(0);
            let remaining_quota = (plan_daily - learned_today).max(0) as usize;
            let new_total = if unlearned_count + learned_today < plan_daily && plan_daily > 0 {
                unlearned_count + learned_today
            } else {
                plan_daily.max(learned_today)
            };

            // 今日计划内剩余额度 > 0 时按额度切片；若已完成今日额度则为空（点「再来一组」时才继续取）。
            let new_take = remaining_quota.min(BATCH_SIZE).min(new_candidates.len());
            let new_batch = &new_candidates[..new_take];
            let review_batch = &due[..due.len().min(BATCH_SIZE)];

            let mut a_ids = Vec::with_capacity(new_batch.len());
            let a_items: Vec<Value> = new_batch
                .iter()
                .map(|w| {
                    let key = record_key(&w.word);
                    let sched = guard
                        .state
                        .records
                        .get(&key)
                        .map(|r| (r.level.max(1) - 1).clamp(0, NEW_MAX_LEVEL - 1))
                        .unwrap_or(0);
                    a_ids.push(w.word.clone());
                    json!({
                        "item_id": w.word,
                        "schedule": sched,
                        "failed_count": 0,
                        "type": "a"
                    })
                })
                .collect();

            let mut c_ids = Vec::with_capacity(review_batch.len());
            let c_items: Vec<Value> = review_batch
                .iter()
                .map(|r| {
                    c_ids.push(r.wd.clone());
                    if r.st == 4 && r.r1 != 0 {
                        let sched = if r.c_fail == 0 { 2 } else { 1 };
                        json!({
                            "item_id": r.wd,
                            "schedule": sched,
                            "failed_count": r.re_fail,
                            "type": "c",
                            "bbdcRev": {
                                "r1": r.r1,
                                "cFail": r.c_fail,
                                "reSuccess": r.re_success,
                                "testMode": r.test_mode
                            }
                        })
                    } else {
                        json!({
                            "item_id": r.wd,
                            "schedule": 0,
                            "failed_count": 0,
                            "type": "c"
                        })
                    }
                })
                .collect();

            let ordered_ids: Vec<String> = match order {
                "MIXED" => mix_ids(&a_ids, &c_ids),
                "NEW_FIRST" => a_ids.into_iter().chain(c_ids).collect(),
                _ => c_ids.into_iter().chain(a_ids).collect(),
            };
            let prefetch_cap = prefetch.min(BATCH_SIZE);
            let mut seen = HashSet::new();
            let pf_ids: Vec<String> = ordered_ids
                .into_iter()
                .filter(|id| seen.insert(record_key(id)))
                .take(prefetch_cap)
                .collect();

            let has_more = !new_candidates.is_empty() || due_total > BATCH_SIZE;
            let statuses = json!({
                "date": today_iso_str,
                "learning_time": learning_time,
                "can_init_next_turn": has_more,
                "is_finished": false,
                "turn_count": 0,
                "a_count": new_total,
                "a_finished_count": learned_today,
                "c_count": due_total,
                "c_finished_count": 0
            });
            let queue = json!({
                "date": today_iso_str,
                "learning_time": learning_time,
                "a_not_finished_items": a_items,
                "c_not_finished_items": c_items
            });
            let learned_total = guard
                .state
                .records
                .values()
                .filter(|r| matches!(r.st, 3 | 4 | 9))
                .count() as i64;
            let info = BookInfo {
                book_id: book.code.clone(),
                title: book.name.clone(),
                dictionary_id: "bbdc".to_string(),
                finished_count: learned_total,
                total_count: loaded_book.words.len() as i64,
            };
            (info, statuses, queue, pf_ids, guard.state.clone())
        };

        let _ = self.persist_state_snapshot(&snapshot_to_save, false);

        // 内联预取首屏 20 词：缓存命中 0ms，冷词单波并发预取，返回即渲染首词。
        let prefetched_words = if prefetch_ids.is_empty() {
            HashMap::new()
        } else {
            self.fetch_words_batch(&prefetch_ids).await.words
        };

        BootstrapResponse {
            logged_in: true,
            auth_expired: false,
            not_ready: false,
            error: None,
            book: Some(book_info),
            statuses,
            queue,
            prefetched_words,
        }
    }

    /// 今日额度完成后「再来一组」：不修改或重置任何历史记录，仅临时上调当日可学计划数以加载下一批新词。
    pub async fn next_turn(&self) -> SimpleActionResponse {
        let Some(_session) = self.session_snapshot() else {
            return SimpleActionResponse {
                ok: false,
                http_status: 401,
                auth_expired: true,
                error: Some("请先扫码登录不背单词".to_string()),
            };
        };
        let book_opt = {
            let mut guard = self.inner.mem.lock().unwrap_or_else(|e| e.into_inner());
            self.ensure_store_loaded(&mut guard);
            guard.state.book.clone()
        };
        let Some(book) = book_opt else {
            return SimpleActionResponse {
                ok: false,
                http_status: 400,
                auth_expired: false,
                error: Some("尚未选择词书".to_string()),
            };
        };
        let Ok(loaded) = self.ensure_book_loaded(&book).await else {
            return SimpleActionResponse {
                ok: false,
                http_status: 502,
                auth_expired: false,
                error: Some("读取词书词表失败".to_string()),
            };
        };

        let (ok, err, snapshot) =
            {
                let mut guard = self.inner.mem.lock().unwrap_or_else(|e| e.into_inner());
                self.ensure_store_loaded(&mut guard);
                let today = today_ymd();
                let has_due = guard
                    .state
                    .records
                    .values()
                    .any(|r| is_review_due(r, &today));
                let has_unlearned = loaded.words.iter().any(|w| {
                    match guard.state.records.get(&record_key(&w.word)) {
                        None => true,
                        Some(r) => matches!(r.st, 0..=2),
                    }
                });
                if !has_due && !has_unlearned {
                    (
                        false,
                        Some("当前词书已全部学完且无到期复习".to_string()),
                        None,
                    )
                } else {
                    let learned_today = guard
                        .state
                        .records
                        .values()
                        .filter(|r| r.st >= 3 && r.lt.starts_with(&today))
                        .count() as i64;
                    if guard.state.plan.mainbook_daily_learn <= learned_today {
                        guard.state.plan.mainbook_daily_learn = learned_today + BATCH_SIZE as i64;
                    }
                    (true, None, Some(guard.state.clone()))
                }
            };
        if let Some(snap) = snapshot {
            let _ = self.persist_state_snapshot(&snap, false);
        }
        SimpleActionResponse {
            ok,
            http_status: if ok { 200 } else { 400 },
            auth_expired: false,
            error: err,
        }
    }

    // ------------------------------------------------------------ O(1) 纯内存推进与异步防抖同步

    /// 纯内存 `O(1)` 答题状态推进（`< 0.1ms`，零网络阻塞），网络上传交由 `sync_queue` 批量合并完成。
    pub fn stage_answer(&self, input: StudyAnswerInput) -> BbdcAnswerResponse {
        let word = input.item_id.trim().to_string();
        if word.is_empty() {
            return BbdcAnswerResponse {
                ok: false,
                auth_expired: false,
                error: Some("学习条目为空".to_string()),
                completed: false,
                state: 0,
            };
        }

        let (resp, snapshot) = {
            let mut guard = self.inner.mem.lock().unwrap_or_else(|e| e.into_inner());
            self.ensure_store_loaded(&mut guard);
            if guard.session.is_none() {
                return BbdcAnswerResponse {
                    ok: false,
                    auth_expired: true,
                    error: Some("登录态已失效，请重新扫码".to_string()),
                    completed: false,
                    state: 0,
                };
            }
            let Some(book) = guard.state.book.clone() else {
                return BbdcAnswerResponse {
                    ok: false,
                    auth_expired: false,
                    error: Some("尚未选择词书".to_string()),
                    completed: false,
                    state: 0,
                };
            };
            if guard.state.hydrated_book.as_deref() != Some(book.code.as_str()) {
                return BbdcAnswerResponse {
                    ok: false,
                    auth_expired: false,
                    error: Some("词书服务端进度尚未完成基线校验，已拒绝覆盖写入".to_string()),
                    completed: false,
                    state: 0,
                };
            }

            let key = record_key(&word);
            if !guard.state.records.contains_key(&key) {
                let record = guard
                    .book_words
                    .as_ref()
                    .filter(|lb| lb.code == book.code)
                    .and_then(|lb| lb.get_by_key(&key))
                    .map(|bw| new_record(bw, &today_sql()))
                    .unwrap_or_else(|| WordRecord {
                        wd: word.clone(),
                        wi: "0".to_string(),
                        st: 2,
                        level: 1,
                        tp: 10000,
                        ut: today_sql(),
                        lt: "19990101010101".to_string(),
                        ..Default::default()
                    });
                guard.state.records.insert(key.clone(), record);
            }

            let rec = guard.state.records.get_mut(&key).expect("record exists");
            let completed = if matches!(input.item_type.as_str(), "a" | "A") {
                apply_new_answer(rec, &input.action)
            } else {
                apply_review_answer(rec, &input.action)
            };
            let st_after = rec.st;
            guard.state.pending.insert(key);
            guard.state.updated_at = today_sql();

            (
                BbdcAnswerResponse {
                    ok: true,
                    auth_expired: false,
                    error: None,
                    completed,
                    state: st_after,
                },
                guard.state.clone(),
            )
        };

        // 后台非阻塞落盘，不拖慢前端切词动画。
        let gw = self.clone();
        tauri::async_runtime::spawn_blocking(move || {
            let _ = gw.persist_state_snapshot(&snapshot, false);
        });

        resp
    }

    /// 供 `SyncCoordinator` 统一调度（3s 防抖合并 + 小结/切书/隐藏/关窗强同步）。
    pub async fn sync_queue(&self, payload: SyncRequest) -> SyncResponse {
        let _sync_guard = self.inner.sync_lock.lock().await;
        let empty = SyncCounts {
            a_items: 0,
            a_items_known: 0,
            c_items: 0,
            c_items_known: 0,
        };
        let Some(session) = self.session_snapshot() else {
            return SyncResponse {
                ok: false,
                http_status: 401,
                auth_expired: true,
                learning_time: payload.learning_time.unwrap_or(0),
                error: Some("不背单词登录态已失效".to_string()),
                submitted: empty,
            };
        };

        let lt = {
            let mut guard = self.inner.mem.lock().unwrap_or_else(|e| e.into_inner());
            self.ensure_store_loaded(&mut guard);
            let today = today_iso();
            if guard.state.learning_date != today {
                guard.state.learning_date = today;
                guard.state.learning_time = 0;
            }
            let mut best = guard.state.learning_time;
            if let Some(ct) = payload.learning_time {
                best = best.max(ct.max(0));
            }
            if let Some(sd) = payload.session_seconds {
                best = best.max(sd.max(0));
            }
            guard.state.learning_time = best;
            best
        };

        match self.flush_pending_inner(&session).await {
            Ok(uploaded) => SyncResponse {
                ok: true,
                http_status: 200,
                auth_expired: false,
                learning_time: lt,
                error: None,
                submitted: SyncCounts {
                    a_items: 0,
                    a_items_known: uploaded,
                    c_items: 0,
                    c_items_known: 0,
                },
            },
            Err(e) => SyncResponse {
                ok: false,
                http_status: if e.auth_expired { 401 } else { 502 },
                auth_expired: e.auth_expired,
                learning_time: lt,
                error: Some(e.message),
                submitted: empty,
            },
        }
    }

    // ------------------------------------------------------------ 批量词条与单条例句（内存 + 磁盘缓存 + 单波并发）

    pub async fn fetch_words_batch(&self, ids: &[String]) -> BatchWordsResponse {
        let mut unique: Vec<(String, String)> = Vec::new();
        let mut seen = HashSet::new();
        for raw in ids {
            let trimmed = raw.trim();
            let key = record_key(trimmed);
            if !trimmed.is_empty() && seen.insert(key.clone()) {
                unique.push((trimmed.to_string(), key));
                if unique.len() >= BATCH_SIZE {
                    break;
                }
            }
        }
        if unique.is_empty() {
            return BatchWordsResponse {
                ok: true,
                auth_expired: false,
                error: None,
                words: HashMap::new(),
            };
        }

        let mut words = HashMap::with_capacity(unique.len());
        let mut missing: Vec<(String, String)> = Vec::new();

        {
            let mut guard = self.inner.mem.lock().unwrap_or_else(|e| e.into_inner());
            self.ensure_lexicon_loaded(&mut guard);
            for (orig_id, key) in unique {
                if let Some(cached) = guard.lexicon.get(&key).cloned() {
                    words.insert(orig_id.clone(), cached.into_word_detail(orig_id));
                } else {
                    missing.push((orig_id, key));
                }
            }
        }

        if !missing.is_empty() {
            let sem = Arc::new(Semaphore::new(DICT_LOOKUP_CONCURRENCY));
            let mut handles = Vec::with_capacity(missing.len());
            for (orig_id, key) in missing {
                let sem_c = Arc::clone(&sem);
                let client = self.inner.dict_client.clone();
                let yd = self.inner.youdao_base.clone();
                let lx = self.inner.lexis_base.clone();
                handles.push(tokio::spawn(async move {
                    let Ok(_permit) = sem_c.acquire_owned().await else {
                        return (orig_id, key, None);
                    };
                    let detail = lookup_single_word_remote(&client, &yd, &lx, &orig_id).await;
                    (orig_id, key, detail)
                }));
            }

            let mut newly_cached: Vec<(String, CachedWordDetail)> = Vec::new();
            for h in handles {
                let Ok((orig_id, key, detail_opt)) = h.await else {
                    continue;
                };
                if let Some(detail) = detail_opt {
                    newly_cached.push((key, CachedWordDetail::from_word_detail(&detail)));
                    words.insert(orig_id, detail);
                } else {
                    // 网络离线降级：仍返回可发音的词面骨架，不写入永久词典缓存以便联网后自动补齐。
                    let fallback = WordDetail {
                        id: orig_id.clone(),
                        word: orig_id.clone(),
                        ipa_uk: String::new(),
                        ipa_us: String::new(),
                        audio_uk: build_dictvoice_url(&self.inner.youdao_base, &orig_id, Some("1")),
                        audio_us: build_dictvoice_url(&self.inner.youdao_base, &orig_id, Some("2")),
                        senses: Vec::new(),
                        examples: Vec::new(),
                    };
                    words.insert(orig_id, fallback);
                }
            }

            if !newly_cached.is_empty() {
                let cache_snapshot = {
                    let mut guard = self.inner.mem.lock().unwrap_or_else(|e| e.into_inner());
                    self.ensure_lexicon_loaded(&mut guard);
                    for (k, v) in newly_cached {
                        guard.lexicon.insert(k, v);
                    }
                    LexiconCacheFile {
                        version: LEXICON_CACHE_VERSION,
                        entries: guard.lexicon.clone(),
                    }
                };
                let lex_path = self.inner.lexicon_path.clone();
                tauri::async_runtime::spawn_blocking(move || {
                    let _ = atomic_write_json_compact(&lex_path, &cache_snapshot, false, false);
                });
            }
        }

        BatchWordsResponse {
            ok: true,
            auth_expired: false,
            error: None,
            words,
        }
    }
}

fn preserve_server_metadata(loc: &mut WordRecord, srv: &WordRecord) {
    if (loc.wi.is_empty() || loc.wi == "0") && !srv.wi.is_empty() {
        loc.wi = srv.wi.clone();
    }
    if loc.zu.is_empty() && !srv.zu.is_empty() {
        loc.zu = srv.zu.clone();
    }
    if srv.tp >= 10000 {
        loc.tp = srv.tp;
    }
    if loc.bt.is_empty() && !srv.bt.is_empty() {
        loc.bt = srv.bt.clone();
    }
    if loc.bi.is_empty() && !srv.bi.is_empty() {
        loc.bi = srv.bi.clone();
    }
    if loc.ft.is_empty() && !srv.ft.is_empty() {
        loc.ft = srv.ft.clone();
    }
}

fn empty_bootstrap(
    logged_in: bool,
    auth_expired: bool,
    error: Option<String>,
) -> BootstrapResponse {
    BootstrapResponse {
        logged_in,
        auth_expired,
        not_ready: false,
        error,
        book: None,
        statuses: json!({}),
        queue: json!({}),
        prefetched_words: HashMap::new(),
    }
}

fn parse_record(v: &Value) -> Result<WordRecord, String> {
    let obj = v
        .as_object()
        .ok_or_else(|| "record not object".to_string())?;
    let s = |k: &str| -> String {
        match obj.get(k) {
            Some(Value::String(x)) => x.clone(),
            Some(Value::Number(n)) => n.to_string(),
            Some(Value::Bool(b)) => b.to_string(),
            _ => String::new(),
        }
    };
    let i = |k: &str| -> i32 { obj.get(k).and_then(as_i64).unwrap_or(0) as i32 };
    let l = |k: &str| -> i64 { obj.get(k).and_then(as_i64).unwrap_or(0) };
    let f = |k: &str| -> f64 {
        obj.get(k)
            .and_then(|x| {
                x.as_f64()
                    .or_else(|| x.as_str().and_then(|s| s.parse::<f64>().ok()))
            })
            .unwrap_or(0.0)
    };
    Ok(WordRecord {
        wd: s("wd"),
        wi: s("wi"),
        st: i("st"),
        rd: s("rd"),
        pr: i("pr"),
        du: i("du"),
        ef: f("ef"),
        cf: i("cf"),
        zu: s("zu"),
        lt: s("lt"),
        tp: l("tp").max(10000),
        ut: s("ut"),
        rh: s("rh"),
        dh: s("dh"),
        ah: s("ah"),
        bt: s("bt"),
        bi: s("bi"),
        ft: s("ft"),
        ..Default::default()
    })
}

fn record_to_stat_value(rec: &WordRecord) -> Value {
    json!({
        "wd": rec.wd,
        "wi": rec.wi,
        "st": rec.st,
        "rd": rec.rd,
        "pr": rec.pr,
        "du": rec.du,
        "ef": rec.ef,
        "cf": rec.cf,
        "zu": rec.zu,
        "lt": rec.lt,
        "tp": rec.tp,
        "ut": rec.ut,
        "rh": rec.rh,
        "dh": rec.dh,
        "ah": rec.ah,
        "bt": rec.bt,
        "bi": rec.bi,
        "ft": rec.ft
    })
}

fn as_i64(v: &Value) -> Option<i64> {
    v.as_i64()
        .or_else(|| v.as_u64().map(|x| x as i64))
        .or_else(|| v.as_f64().map(|x| x as i64))
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
}

// ---------------------------------------------------------------- 单元测试与本地 Mock 端到端测试

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    fn temp_dir() -> PathBuf {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("shanbay_sill_bbdc_{}_{seq}", std::process::id()))
    }

    fn encrypt_body_b64(plain_json: &Value, secret: &str) -> String {
        let raw = serde_json::to_vec(plain_json).unwrap();
        let cipher = Encryptor::<Aes256>::new(secret.as_bytes().into(), IV.into());
        let encrypted = cipher.encrypt_padded_vec_mut::<Pkcs7>(&raw);
        BASE64.encode(encrypted)
    }

    #[test]
    fn sign_and_decrypt_match_protocol_vectors() {
        let secret = "01234567890123456789012345678901";
        let mut p = BTreeMap::new();
        p.insert("a".to_string(), "1".to_string());
        assert_eq!(
            sign_params(&p, secret).unwrap(),
            "b995b0af45b4ca4016455973528805f6"
        );

        let content = b"{\"hello\":\"world\"}";
        let cipher = Encryptor::<Aes256>::new(secret.as_bytes().into(), IV.into());
        let b64 = BASE64.encode(cipher.encrypt_padded_vec_mut::<Pkcs7>(content));
        assert_eq!(decrypt_body(&b64, secret).unwrap(), content);
        assert_eq!(
            aes_encrypt_pii_b64("1").unwrap(),
            "R7LtQfE4DW3A3gOYu+DPVQ=="
        );
    }

    #[test]
    fn anti_wipe_firewall_blocks_reset_endpoints_and_zero_state_uploads() {
        assert!(is_forbidden_bbdc_service("bb/user/remove-wordbook"));
        assert!(is_forbidden_bbdc_service("bb/process/reset-logs"));
        assert!(is_forbidden_bbdc_service("bb/wordbook/%72eset"));
        assert!(is_forbidden_bbdc_service("bb/studyplan/%2572einit"));
        assert!(is_forbidden_bbdc_service("/bb/user//delete/"));
        assert!(!is_forbidden_bbdc_service("bb/user-stat/process"));
        assert!(!is_forbidden_bbdc_service("bb/studyplan/update"));
        assert!(!is_forbidden_bbdc_service("bb/wordbooks/by-update-time"));

        // st=0（重置）、st=2（学习中）、st=4（复习中）或低 tp 一律物理拦截
        let mut rec = WordRecord {
            wd: "conduct".into(),
            wi: "100".into(),
            st: 0,
            tp: 10000,
            ..Default::default()
        };
        assert!(validate_outgoing_stat_record(&rec).is_err());
        rec.st = 2;
        assert!(validate_outgoing_stat_record(&rec).is_err());
        rec.st = 4;
        assert!(validate_outgoing_stat_record(&rec).is_err());
        rec.st = 3;
        rec.tp = 0;
        assert!(validate_outgoing_stat_record(&rec).is_err());
        rec.tp = 10000;
        assert!(validate_outgoing_stat_record(&rec).is_ok());
        rec.st = 9;
        assert!(validate_outgoing_stat_record(&rec).is_ok());
    }

    #[test]
    fn official_leitner_and_supermemo_match_java_reference() {
        // 1. 新词带失误完成时，rh 必须记录失误数（避免首次复习误触发 speedUpDuration），无失误记 "0"。
        let w = BookWord {
            id: 28377,
            word: "conduct".into(),
            seq: 1,
            zpk: "0_28377".into(),
        };
        let mut clean_new = new_record(&w, "2026-12-18 10:00:00");
        assert!(!apply_new_answer(&mut clean_new, "know"));
        assert!(!apply_new_answer(&mut clean_new, "know"));
        assert!(apply_new_answer(&mut clean_new, "know"));
        assert_eq!(clean_new.st, 3);
        assert_eq!(clean_new.du, 3);
        assert_eq!(clean_new.rh, "0");
        assert_eq!(clean_new.dh, "0");

        let mut failed_new = new_record(&w, "2026-12-18 10:00:00");
        assert!(!apply_new_answer(&mut failed_new, "unknow"));
        assert!(!apply_new_answer(&mut failed_new, "unknow"));
        assert_eq!(failed_new.level, 1);
        assert!(!apply_new_answer(&mut failed_new, "know"));
        assert!(!apply_new_answer(&mut failed_new, "know"));
        assert!(apply_new_answer(&mut failed_new, "know"));
        assert_eq!(failed_new.st, 3);
        assert_eq!(failed_new.du, 1);
        assert_eq!(failed_new.rh, "2");
        assert_eq!(failed_new.ah, "2");

        // 2. 无失误新词首次到期复习一遍认识：rh "0" -> "0A" (reps=2, pr=1) 触发官方 speedUpDuration。
        clean_new.rd = today_after(0);
        assert!(apply_review_answer(&mut clean_new, "know"));
        assert_eq!(clean_new.st, 3);
        assert_eq!(clean_new.pr, 1);
        assert_eq!(clean_new.rh, "0A");
        assert_eq!(clean_new.dh, "0,3");
        assert!(clean_new.du >= 7);

        // 3. 有失误新词首次复习一遍认识：rh "2" -> "2A" (reps=1 < 2, du=1 < 3) 走 firstALevelReviewDuration (6 天) 而非跳级。
        failed_new.rd = today_after(0);
        assert!(apply_review_answer(&mut failed_new, "know"));
        assert_eq!(failed_new.rh, "2A");
        assert_eq!(failed_new.du, 6);

        // 4. 复习词标太简单：置 st=9，且保留原 rd / du，不清空已有排期元数据。
        let prev_rd = failed_new.rd.clone();
        let prev_du = failed_new.du;
        assert!(apply_review_answer(&mut failed_new, "too_easy"));
        assert_eq!(failed_new.st, 9);
        assert_eq!(failed_new.rd, prev_rd);
        assert_eq!(failed_new.du, prev_du);
    }

    #[test]
    fn youdao_combined_parser_enforces_single_highlighted_example_and_pos_split() {
        let payload = json!({
            "ec": {
                "word": [{
                    "usphone": "kənˈdʌkt",
                    "ukphone": "ˈkɒndʌkt",
                    "ukspeech": "conduct&type=1",
                    "usspeech": "conduct&type=2",
                    "return-phrase": { "l": { "i": "conduct" } },
                    "trs": [
                        { "tr": [{ "l": { "i": ["v. 实施，进行；指挥"] } }] },
                        { "tr": [{ "l": { "i": ["n. 行为，举止"] } }] }
                    ]
                }]
            },
            "blng_sents_part": {
                "sentence-pair": [
                    {
                        "sentence": "First long or unhighlighted sentence without translation.",
                        "sentence-translation": ""
                    },
                    {
                        "sentence": "He will conduct the orchestra tonight.",
                        "sentence-eng": "He will <b>conduct</b> the orchestra tonight.",
                        "sentence-translation": "今晚他将指挥管弦乐队。",
                        "sentence-speech": "He+will+conduct+the+orchestra+tonight.&le=eng"
                    },
                    {
                        "sentence": "A third sentence that must never be rendered simultaneously.",
                        "sentence-eng": "A third <b>conduct</b> sentence.",
                        "sentence-translation": "绝不能同时出现的第三条冗余例句。"
                    }
                ]
            }
        });

        let detail =
            parse_youdao_word_detail("conduct", "conduct", &payload, DEFAULT_YOUDAO_BASE).unwrap();
        assert_eq!(detail.word, "conduct");
        assert_eq!(detail.ipa_uk, "ˈkɒndʌkt");
        assert_eq!(detail.ipa_us, "kənˈdʌkt");
        assert!(detail.audio_uk.contains("type=1"));
        assert!(detail.audio_us.contains("type=2"));
        assert_eq!(detail.senses.len(), 2);
        assert_eq!(detail.senses[0].pos, "v.");
        assert_eq!(detail.senses[0].definition_cn, "实施，进行；指挥");
        assert_eq!(detail.senses[1].pos, "n.");
        assert_eq!(detail.senses[1].definition_cn, "行为，举止");

        // 核心断言：无论上游返回多少条例句，严格只保留 1 条带 <vocab> 高亮的精选双语例句。
        assert_eq!(detail.examples.len(), 1);
        assert_eq!(
            detail.examples[0].content_en,
            "He will <vocab>conduct</vocab> the orchestra tonight."
        );
        assert_eq!(detail.examples[0].content_cn, "今晚他将指挥管弦乐队。");
        assert!(detail.examples[0].audio_us.contains("dictvoice?audio="));
    }

    #[tokio::test]
    async fn end_to_end_incremental_sync_prefetch_lexicon_cache_and_hydration_guard() {
        let secret = "0123456789abcdef0123456789abcdef";
        let dir = temp_dir();
        fs::create_dir_all(dir.join("bbdc-books")).unwrap();

        let session = OfficialSession {
            user_id: "10086".into(),
            token: "fedcba9876543210fedcba9876543210".into(),
            secret: secret.into(),
            app_id: default_app_id(),
            version: default_version(),
            udid: "bbdc_test_anon_udid_0001".into(),
            channel: default_channel(),
            timezone: default_timezone(),
            pad: default_pad(),
            imported_at: "2026-12-18 09:00:00".into(),
        };
        atomic_write_json(&dir.join("bbdc-session.json"), &session, true).unwrap();

        // 预置已选词书与本地词表（避免走外网 CDN），且初始未完成服务端基线同步 (hydrated_book = None)。
        let initial_state = OfficialState {
            owner: "10086".into(),
            book: Some(BookMeta {
                id: 738,
                code: "TESTBOOK".into(),
                name: "测试词书".into(),
                version: 1,
                count: 2,
            }),
            ..Default::default()
        };
        atomic_write_json_compact(&dir.join("bbdc-official.json"), &initial_state, true, true)
            .unwrap();
        let words_cache = BookWordsCache {
            code: "TESTBOOK".into(),
            version: 1,
            words: vec![
                BookWord {
                    id: 1,
                    word: "ambition".into(),
                    seq: 1,
                    zpk: "z1".into(),
                },
                BookWord {
                    id: 2,
                    word: "conduct".into(),
                    seq: 2,
                    zpk: "z2".into(),
                },
            ],
        };
        atomic_write_json_compact(
            &dir.join("bbdc-books").join("TESTBOOK.words.json"),
            &words_cache,
            false,
            true,
        )
        .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let dict_hits = Arc::new(AtomicUsize::new(0));
        let process_sync_times = Arc::new(Mutex::new(Vec::<String>::new()));
        let uploaded_stats = Arc::new(Mutex::new(Vec::<String>::new()));

        let dh = Arc::clone(&dict_hits);
        let pst = Arc::clone(&process_sync_times);
        let us = Arc::clone(&uploaded_stats);

        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut raw_req = Vec::new();
                let mut chunk = [0u8; 4096];
                let mut expected_total: Option<usize> = None;
                while let Ok(n) = sock.read(&mut chunk).await {
                    if n == 0 {
                        break;
                    }
                    raw_req.extend_from_slice(&chunk[..n]);
                    if expected_total.is_none() {
                        if let Some(pos) = raw_req.windows(4).position(|w| w == b"\r\n\r\n") {
                            let head = String::from_utf8_lossy(&raw_req[..pos]);
                            let cl = head
                                .lines()
                                .find_map(|l| {
                                    let (k, v) = l.split_once(':')?;
                                    k.trim()
                                        .eq_ignore_ascii_case("content-length")
                                        .then(|| v.trim().parse::<usize>().ok())
                                        .flatten()
                                })
                                .unwrap_or(0);
                            expected_total = Some(pos + 4 + cl);
                        }
                    }
                    if let Some(total) = expected_total {
                        if raw_req.len() >= total {
                            break;
                        }
                    }
                }
                if raw_req.is_empty() {
                    continue;
                }
                let req = String::from_utf8_lossy(&raw_req).into_owned();
                let first_line = req.lines().next().unwrap_or("");
                let target = first_line.split_whitespace().nth(1).unwrap_or("");
                let path = target.split('?').next().unwrap_or("");
                let body = req.split_once("\r\n\r\n").map_or("", |(_, b)| b);

                let resp_json = if path.starts_with("/v3/bb/studyplan/") {
                    let enc = encrypt_body_b64(
                        &json!({ "studyplan": { "mainbook_id": 738, "mainbook_daily_learn": 20, "studymode": 1 } }),
                        secret,
                    );
                    json!({ "result_code": 200, "data_encrypted": 1, "data_body": enc })
                } else if path.starts_with("/v3/bb/user-stat/process/") {
                    let form: HashMap<String, String> =
                        url::form_urlencoded::parse(body.as_bytes())
                            .into_owned()
                            .collect();
                    let lst = form.get("last_sync_time").cloned().unwrap_or_default();
                    let st = form.get("stat").cloned().unwrap_or_default();
                    pst.lock().unwrap().push(lst.clone());
                    us.lock().unwrap().push(st);
                    let diff = if lst == INITIAL_SYNC_EPOCH {
                        json!([{
                            "wd": "ambition", "wi": "1", "st": 3, "rd": today_ymd(),
                            "pr": 1, "du": 3, "ef": 2.5, "tp": 10000, "rh": "0A", "dh": "0,3", "ah": "0"
                        }])
                    } else {
                        json!([])
                    };
                    let enc = encrypt_body_b64(
                        &json!({ "sync_time": "2026-12-18 12:00:00", "diff": diff }),
                        secret,
                    );
                    json!({ "result_code": 200, "data_encrypted": 1, "data_body": enc })
                } else if path == "/jsonapi" {
                    dh.fetch_add(1, Ordering::SeqCst);
                    let q = target
                        .split('?')
                        .nth(1)
                        .and_then(|qs| {
                            url::form_urlencoded::parse(qs.as_bytes())
                                .find(|(k, _)| k == "q")
                                .map(|(_, v)| v.into_owned())
                        })
                        .unwrap_or_else(|| "word".into());
                    json!({
                        "ec": { "word": [{
                            "ukphone": "p_uk", "usphone": "p_us",
                            "return-phrase": { "l": { "i": q } },
                            "trs": [{ "tr": [{ "l": { "i": ["n. 测试释义"] } }] }]
                        }] },
                        "blng_sents_part": { "sentence-pair": [
                            { "sentence": format!("Example one for {q}."), "sentence-translation": "例句一。" },
                            { "sentence": format!("Example two for {q}."), "sentence-translation": "例句二。" }
                        ] }
                    })
                } else {
                    json!({ "result_code": 404 })
                };

                let body_str = resp_json.to_string();
                let raw = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body_str.len(),
                    body_str
                );
                let _ = sock.write_all(raw.as_bytes()).await;
            }
        });

        let base = format!("http://{addr}");
        let logger = Arc::new(AppLogger::new(dir.join("app.log")));
        let gw = BbdcGateway::with_bases(
            dir.clone(),
            logger,
            base.clone(),
            base.clone(),
            base.clone(),
            base,
        )
        .unwrap();

        // 1. 未同步基线前拒绝答题写入，保护服务端历史记录不被空白覆盖。
        let pre_ans = gw.stage_answer(StudyAnswerInput {
            item_id: "ambition".into(),
            item_type: "c".into(),
            action: "know".into(),
        });
        assert!(!pre_ans.ok);

        // 2. 首次 bootstrap：拉取基线 + 内联预取全部 2 个词（仅 2 次单请求查词，且每词仅 1 条例句）。
        let boot1 = gw.bootstrap("REVIEW_FIRST", 20).await;
        assert!(boot1.logged_in && boot1.error.is_none());
        assert_eq!(boot1.prefetched_words.len(), 2);
        assert_eq!(dict_hits.load(Ordering::SeqCst), 2);
        assert_eq!(boot1.prefetched_words["ambition"].examples.len(), 1);

        // 3. 二次 bootstrap：必须走增量 sync_time（非 1999），且命中内存词典缓存（查词 HTTP 0 次新增）！
        let boot2 = gw.bootstrap("REVIEW_FIRST", 20).await;
        assert!(boot2.error.is_none());
        assert_eq!(dict_hits.load(Ordering::SeqCst), 2);
        let sync_times = process_sync_times.lock().unwrap().clone();
        assert_eq!(sync_times[0], INITIAL_SYNC_EPOCH);
        assert_eq!(sync_times[1], "2026-12-18 12:00:00");

        // 4. 复习一遍认识 -> 纯内存 O(1) 完成 -> sync_queue 批量上传 st=3 记录（保留原 wi/rh/dh 演进）。
        let ans = gw.stage_answer(StudyAnswerInput {
            item_id: "ambition".into(),
            item_type: "c".into(),
            action: "know".into(),
        });
        assert!(ans.ok && ans.completed && ans.state == 3);
        let sr = gw
            .sync_queue(SyncRequest {
                book: "TESTBOOK".into(),
                date: "2026-12-18".into(),
                learning_time: Some(45),
                session_seconds: Some(45),
                a_items: vec![],
                a_items_known: vec![],
                c_items: vec![],
                c_items_known: vec![],
            })
            .await;
        assert!(sr.ok);
        assert_eq!(sr.learning_time, 45);
        let last_stat = uploaded_stats.lock().unwrap().last().cloned().unwrap();
        assert!(last_stat.contains("\"wd\":\"ambition\""));
        assert!(last_stat.contains("\"st\":3"));
        assert!(last_stat.contains("\"rh\":\"0AA\""));

        srv.abort();
        let _ = fs::remove_dir_all(&dir);
    }
}
