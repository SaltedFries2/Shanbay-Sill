//! 扇贝官方 API 异步网关。
//!
//! 关键安全与性能保障：
//! - 所有上游路径由 `UpstreamOp` 枚举强类型白名单生成，且对动态段做严格百分号编码；
//! - `is_forbidden_path` 在发包前先循环 URL 解码再拦截 `*/reinit`，双重防止误清空词书；
//! - `bootstrap` 在拿到 `queue` 后立即并发预取前 20 个词，不等待 `statuses` 返回；
//! - `sync_queue` 串行化执行、强制四桶清洗 (`kr.forPut`) 并保证 `learning_time` 单调不减。

use crate::baydecode;
use crate::storage::{cookie_header, AppLogger, CookieStore};
use chrono::Local;
use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, ACCEPT_LANGUAGE, COOKIE, ORIGIN, REFERER};
use reqwest::{Client, Method};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Number, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Mutex as AsyncMutex, Semaphore};

pub const DEFAULT_API_BASE: &str = "https://apiv3.shanbay.com";
pub const WEB_BASE: &str = "https://web.shanbay.com";
pub const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
    (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36 Edg/131.0.0.0";

const PATH_SEGMENT_SET: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_');
const NOT_READY_MSGS: [&str; 3] = ["准备好", "尚未初始化", "稍后再试"];
const AUTH_EXPIRED_MSGS: [&str; 5] = ["登录", "未认证", "过期", "authentication", "unauthorized"];
const MAX_BATCH_SIZE: usize = 20;
const FALLBACK_CONCURRENCY: usize = 4;

fn encode_segment(seg: &str) -> String {
    utf8_percent_encode(seg.trim(), PATH_SEGMENT_SET).to_string()
}

/// 严禁调用任何 `reinit` 端点——会清空整本词书历史进度且不可恢复。
pub fn is_forbidden_path(path: &str) -> bool {
    let mut cur = path.split(['?', '#']).next().unwrap_or("").to_string();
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
    let trimmed = collapsed.trim_end_matches('/');
    trimmed == "/reinit"
        || trimmed == "reinit"
        || trimmed.ends_with("/reinit")
        || trimmed.contains("/reinit/")
}

#[derive(Debug, Clone)]
enum UpstreamOp {
    CurrentBook,
    SelectBook,
    UserBooks,
    Statuses(String),
    GetQueue(String),
    PutSync(String),
    NextTurn(String),
    VocabSenses,
    VocabExamples,
    WordFallback(String, String),
}

impl UpstreamOp {
    fn method_and_path(&self) -> (Method, String) {
        match self {
            Self::CurrentBook => (Method::GET, "/wordsapp/user_material_books/current".into()),
            Self::SelectBook => (Method::PUT, "/wordsapp/user_material_books/current".into()),
            Self::UserBooks => (Method::GET, "/wordsapp/user_material_books".into()),
            Self::Statuses(b) => (
                Method::GET,
                format!(
                    "/wordsapp/user_material_books/{}/learning/statuses",
                    encode_segment(b)
                ),
            ),
            Self::GetQueue(b) => (
                Method::GET,
                format!(
                    "/wordsapp/user_material_books/{}/learning/items/sync",
                    encode_segment(b)
                ),
            ),
            Self::PutSync(b) => (
                Method::PUT,
                format!(
                    "/wordsapp/user_material_books/{}/learning/items/sync",
                    encode_segment(b)
                ),
            ),
            Self::NextTurn(b) => (
                Method::POST,
                format!(
                    "/wordsapp/user_material_books/{}/learning/next_turn",
                    encode_segment(b)
                ),
            ),
            Self::VocabSenses => (Method::GET, "/wordsapp/words/vocab_senses".into()),
            Self::VocabExamples => (Method::GET, "/wordsapp/words/vocab_examples".into()),
            Self::WordFallback(b, v) => (
                Method::GET,
                format!(
                    "/apollo/phrase/user_phrase_word/learning_book/{}/vocabulary_id/{}",
                    encode_segment(b),
                    encode_segment(v)
                ),
            ),
        }
    }
}

// ---------------------------------------------------------------- DTO

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BookInfo {
    pub book_id: String,
    pub title: String,
    pub dictionary_id: String,
    pub finished_count: i64,
    pub total_count: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ShelfBook {
    pub book_id: String,
    pub title: String,
    pub dictionary_id: String,
    pub word_num: i64,
    pub finished_count: i64,
    pub is_current: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct SenseItem {
    pub pos: String,
    pub definition_cn: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExampleItem {
    pub id: String,
    pub content_en: String,
    pub content_cn: String,
    pub audio_us: String,
    pub audio_uk: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct WordDetail {
    pub id: String,
    pub word: String,
    pub ipa_uk: String,
    pub ipa_us: String,
    pub audio_uk: String,
    pub audio_us: String,
    pub senses: Vec<SenseItem>,
    pub examples: Vec<ExampleItem>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BootstrapResponse {
    pub logged_in: bool,
    pub auth_expired: bool,
    pub not_ready: bool,
    pub error: Option<String>,
    pub book: Option<BookInfo>,
    pub statuses: Value,
    pub queue: Value,
    pub prefetched_words: HashMap<String, WordDetail>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BatchWordsResponse {
    pub ok: bool,
    pub auth_expired: bool,
    pub error: Option<String>,
    pub words: HashMap<String, WordDetail>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BooksResponse {
    pub ok: bool,
    pub auth_expired: bool,
    pub error: Option<String>,
    pub current_book_id: Option<String>,
    pub books: Vec<ShelfBook>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncItemInput {
    #[serde(default)]
    pub item_id: String,
    #[serde(default)]
    pub schedule: i64,
    #[serde(default)]
    pub failed_count: f64,
    #[serde(default)]
    pub updated_at: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SyncRequest {
    #[serde(default)]
    pub book: String,
    #[serde(default)]
    pub date: String,
    #[serde(default)]
    pub learning_time: Option<i64>,
    #[serde(default)]
    pub session_seconds: Option<i64>,
    #[serde(default)]
    pub a_items: Vec<SyncItemInput>,
    #[serde(default)]
    pub a_items_known: Vec<SyncItemInput>,
    #[serde(default)]
    pub c_items: Vec<SyncItemInput>,
    #[serde(default)]
    pub c_items_known: Vec<SyncItemInput>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SyncCounts {
    pub a_items: usize,
    pub a_items_known: usize,
    pub c_items: usize,
    pub c_items_known: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct SyncResponse {
    pub ok: bool,
    pub http_status: u16,
    pub auth_expired: bool,
    pub learning_time: i64,
    pub error: Option<String>,
    pub submitted: SyncCounts,
}

#[derive(Debug, Clone, Serialize)]
pub struct SimpleActionResponse {
    pub ok: bool,
    pub http_status: u16,
    pub auth_expired: bool,
    pub error: Option<String>,
}

struct RawResp {
    status: u16,
    text: String,
    json: Option<Value>,
}

struct PollFetch {
    status: u16,
    not_ready: bool,
    auth_expired: bool,
    data: Value,
    error: Option<String>,
}

// ---------------------------------------------------------------- Gateway

struct GatewayInner {
    api_base: String,
    client: Client,
    cookies: Arc<CookieStore>,
    logger: Arc<AppLogger>,
    /// `(book_id, date) -> (first_seen_server_lt, highest_lt)`
    lt_state: Mutex<HashMap<(String, String), (i64, i64)>>,
    /// 串行化所有 `PUT /items/sync`，避免乱序覆盖并支持关窗优雅等待。
    sync_lock: AsyncMutex<()>,
    not_ready_tries: usize,
    not_ready_delay: Duration,
    sync_retry_delay: Duration,
}

#[derive(Clone)]
pub struct ShanbayGateway {
    inner: Arc<GatewayInner>,
}

pub fn build_http_client() -> Result<Client, String> {
    let mut default_headers = HeaderMap::new();
    default_headers.insert(
        ACCEPT,
        HeaderValue::from_static("application/json, text/plain, */*"),
    );
    default_headers.insert(
        ACCEPT_LANGUAGE,
        HeaderValue::from_static("zh-CN,zh;q=0.9,en;q=0.8"),
    );

    Client::builder()
        .user_agent(USER_AGENT)
        .default_headers(default_headers)
        .pool_max_idle_per_host(16)
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(|e| format!("failed to build HTTP client: {e}"))
}

impl ShanbayGateway {
    pub fn new(cookies: Arc<CookieStore>, logger: Arc<AppLogger>) -> Result<Self, String> {
        let base = std::env::var("SHANBAY_API_BASE")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_API_BASE.to_string());
        Self::with_base_url(base, cookies, logger)
    }

    pub fn with_base_url(
        api_base: String,
        cookies: Arc<CookieStore>,
        logger: Arc<AppLogger>,
    ) -> Result<Self, String> {
        let client = build_http_client()?;
        Ok(Self {
            inner: Arc::new(GatewayInner {
                api_base: api_base.trim_end_matches('/').to_string(),
                client,
                cookies,
                logger,
                lt_state: Mutex::new(HashMap::new()),
                sync_lock: AsyncMutex::new(()),
                not_ready_tries: 5,
                not_ready_delay: Duration::from_millis(1200),
                sync_retry_delay: Duration::from_millis(500),
            }),
        })
    }

    pub fn client(&self) -> &Client {
        &self.inner.client
    }

    pub fn api_base(&self) -> &str {
        &self.inner.api_base
    }

    /// 等待当前正在执行的 `sync_queue` 结束（用于关窗优雅停机）。
    pub async fn wait_for_inflight_sync(&self, timeout: Duration) {
        let _ = tokio::time::timeout(timeout, self.inner.sync_lock.lock()).await;
    }

    async fn request(
        &self,
        op: UpstreamOp,
        query: &[(&str, &str)],
        body: Option<&Value>,
        absorb_cookies: bool,
    ) -> RawResp {
        let (method, path) = op.method_and_path();
        if is_forbidden_path(&path) {
            let msg = json!({"error": "reinit endpoint is permanently blocked for safety"});
            return RawResp {
                status: 403,
                text: msg.to_string(),
                json: Some(msg),
            };
        }

        let mut url = format!("{}{}", self.inner.api_base, path);
        let non_empty_q: Vec<(&str, &str)> = query
            .iter()
            .copied()
            .filter(|(_, v)| !v.is_empty())
            .collect();
        if !non_empty_q.is_empty() {
            if let Ok(mut parsed) = url::Url::parse(&url) {
                {
                    let mut pairs = parsed.query_pairs_mut();
                    for (k, v) in non_empty_q {
                        pairs.append_pair(k, v);
                    }
                }
                url = parsed.into();
            }
        }

        let mut req = self
            .inner
            .client
            .request(method.clone(), &url)
            .header(ORIGIN, WEB_BASE)
            .header(REFERER, format!("{WEB_BASE}/wordsweb/"));

        let jar = self.inner.cookies.snapshot();
        if !jar.is_empty() {
            let ch = cookie_header(&jar);
            if let Ok(hv) = HeaderValue::from_str(&ch) {
                req = req.header(COOKIE, hv);
            }
            if method != Method::GET && method != Method::HEAD && method != Method::OPTIONS {
                if let Some(csrf) = jar.get("csrftoken").filter(|s| !s.is_empty()) {
                    if let Ok(hv) = HeaderValue::from_str(csrf) {
                        req = req.header("X-CSRFToken", hv);
                    }
                }
            }
        }

        if let Some(b) = body {
            req = req
                .header(
                    reqwest::header::CONTENT_TYPE,
                    "application/json;charset=UTF-8",
                )
                .json(b);
        }

        match req.send().await {
            Ok(resp) => {
                let status = resp.status().as_u16();
                if absorb_cookies {
                    if let Err(e) = self.inner.cookies.absorb_set_cookies(resp.headers()) {
                        self.inner
                            .logger
                            .log("WARN", &format!("save cookie failed: {e}"));
                    }
                }
                let text = resp.text().await.unwrap_or_default();
                let parsed = serde_json::from_str::<Value>(&text).ok();
                RawResp {
                    status,
                    text,
                    json: parsed,
                }
            }
            Err(e) => {
                let msg = format!("network error: {e}");
                self.inner
                    .logger
                    .log("WARN", &format!("{method} {path} -> {msg}"));
                let val = json!({"error": msg});
                RawResp {
                    status: 0,
                    text: val.to_string(),
                    json: Some(val),
                }
            }
        }
    }

    async fn get_with_not_ready_retry(&self, op: UpstreamOp, query: &[(&str, &str)]) -> RawResp {
        let tries = self.inner.not_ready_tries.max(1);
        let mut last = None;
        for i in 0..tries {
            let resp = self.request(op.clone(), query, None, false).await;
            let not_ready = is_not_ready(resp.status, resp.json.as_ref());
            if !not_ready {
                return resp;
            }
            last = Some(resp);
            if i + 1 < tries {
                tokio::time::sleep(self.inner.not_ready_delay).await;
            }
        }
        last.expect("not_ready_tries >= 1")
    }

    pub fn record_server_lt(&self, book: &str, date: &str, server_lt: i64) {
        let mut map = self
            .inner
            .lt_state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let key = (book.to_string(), date.to_string());
        map.entry(key)
            .and_modify(|(_, max_lt)| {
                if server_lt > *max_lt {
                    *max_lt = server_lt;
                }
            })
            .or_insert((server_lt, server_lt));
    }

    pub async fn compute_monotonic_lt(
        &self,
        book: &str,
        date: &str,
        client_total: Option<i64>,
        session_delta: Option<i64>,
    ) -> i64 {
        let has_entry = {
            let map = self
                .inner
                .lt_state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            map.contains_key(&(book.to_string(), date.to_string()))
        };

        let mut resolved_date = date.to_string();
        if !has_entry {
            let stt = self.fetch_statuses(book).await;
            if stt.status == 200 {
                if let Some(d) = stt
                    .data
                    .get("date")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    resolved_date = d.to_string();
                }
                let srv = json_i64(stt.data.get("learning_time")).unwrap_or(0).max(0);
                self.record_server_lt(book, &resolved_date, srv);
            }
        }

        let mut map = self
            .inner
            .lt_state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let key = (book.to_string(), resolved_date);
        if let Some((base, max_lt)) = map.get_mut(&key) {
            let mut best = *max_lt;
            if let Some(ct) = client_total {
                best = best.max(ct.max(0));
            }
            if let Some(sd) = session_delta {
                best = best.max(*base + sd.max(0));
            }
            *max_lt = best;
            best
        } else {
            // 离线导致拉取基线失败时，不向缓存写入虚假的 (0, 0) 基线。
            let mut best = 0i64;
            if let Some(ct) = client_total {
                best = best.max(ct.max(0));
            }
            if let Some(sd) = session_delta {
                best = best.max(sd.max(0));
            }
            best
        }
    }

    async fn fetch_current_book(&self) -> (u16, bool, Option<BookInfo>, Option<String>) {
        let r = self.request(UpstreamOp::CurrentBook, &[], None, true).await;
        if is_auth_expired(r.status, r.json.as_ref(), &r.text) {
            return (
                r.status,
                true,
                None,
                extract_err_msg(r.json.as_ref(), &r.text),
            );
        }
        if r.status != 200 {
            return (
                r.status,
                false,
                None,
                extract_err_msg(r.json.as_ref(), &r.text),
            );
        }
        let Some(j) = r.json.as_ref() else {
            return (
                r.status,
                false,
                None,
                Some("invalid JSON from current_book".into()),
            );
        };
        let mb = j.get("materialbook").and_then(Value::as_object);
        let book_id = first_non_empty(&[
            mb.and_then(|m| m.get("id")).and_then(json_str),
            j.get("material_book_id").and_then(json_str),
        ]);
        if book_id.is_empty() {
            return (200, false, None, None);
        }
        let title = first_non_empty(&[
            mb.and_then(|m| m.get("title")).and_then(json_str),
            mb.and_then(|m| m.get("name")).and_then(json_str),
            Some("未命名词书".into()),
        ]);
        let dictionary_id = mb
            .and_then(|m| m.get("dictionary_id"))
            .and_then(json_str)
            .unwrap_or_default();
        let total_count = mb
            .and_then(|m| json_i64(m.get("word_num")))
            .or_else(|| json_i64(j.get("total_count")))
            .unwrap_or(0);
        let finished_count = json_i64(j.get("finished_count"))
            .or_else(|| json_i64(j.get("finish_count")))
            .unwrap_or(0);

        (
            200,
            false,
            Some(BookInfo {
                book_id,
                title,
                dictionary_id,
                finished_count,
                total_count,
            }),
            None,
        )
    }

    async fn fetch_statuses(&self, book: &str) -> PollFetch {
        let today = today_str();
        let r = self
            .get_with_not_ready_retry(UpstreamOp::Statuses(book.to_string()), &[("date", &today)])
            .await;
        let auth_expired = is_auth_expired(r.status, r.json.as_ref(), &r.text);
        let not_ready = is_not_ready(r.status, r.json.as_ref());
        let data = r.json.clone().unwrap_or_else(|| json!({}));
        if r.status == 200 && !not_ready {
            if let Some(lt) = json_i64(data.get("learning_time")) {
                let date = data
                    .get("date")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&today);
                self.record_server_lt(book, date, lt.max(0));
            }
        }
        let error = if r.status != 200 && !not_ready && !auth_expired {
            extract_err_msg(r.json.as_ref(), &r.text)
        } else {
            None
        };
        PollFetch {
            status: r.status,
            not_ready,
            auth_expired,
            data,
            error,
        }
    }

    async fn fetch_queue(&self, book: &str) -> PollFetch {
        let today = today_str();
        let r = self
            .get_with_not_ready_retry(UpstreamOp::GetQueue(book.to_string()), &[])
            .await;
        let auth_expired = is_auth_expired(r.status, r.json.as_ref(), &r.text);
        let not_ready = is_not_ready(r.status, r.json.as_ref());
        let data = r.json.clone().unwrap_or_else(|| json!({}));
        if r.status == 200 && !not_ready {
            if let Some(lt) = json_i64(data.get("learning_time")) {
                let date = data
                    .get("date")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&today);
                self.record_server_lt(book, date, lt.max(0));
            }
        }
        let error = if r.status != 200 && !not_ready && !auth_expired {
            extract_err_msg(r.json.as_ref(), &r.text)
        } else {
            None
        };
        PollFetch {
            status: r.status,
            not_ready,
            auth_expired,
            data,
            error,
        }
    }

    /// 并发初始化：`current_book` -> `statuses` 与 `queue` 并行，且 `queue` 一到达立刻预取前 N 个词。
    pub async fn bootstrap(&self, order: &str, prefetch: usize) -> BootstrapResponse {
        if !self.inner.cookies.has_auth_token() {
            return BootstrapResponse {
                logged_in: false,
                auth_expired: false,
                not_ready: false,
                error: None,
                book: None,
                statuses: json!({}),
                queue: json!({}),
                prefetched_words: HashMap::new(),
            };
        }

        let (st_book, auth_exp, book, book_err) = self.fetch_current_book().await;
        if auth_exp {
            return BootstrapResponse {
                logged_in: false,
                auth_expired: true,
                not_ready: false,
                error: book_err,
                book: None,
                statuses: json!({}),
                queue: json!({}),
                prefetched_words: HashMap::new(),
            };
        }
        if st_book != 200 {
            return BootstrapResponse {
                logged_in: true,
                auth_expired: false,
                not_ready: false,
                error: book_err.or_else(|| Some(format!("获取词书失败 (HTTP {st_book})"))),
                book: None,
                statuses: json!({}),
                queue: json!({}),
                prefetched_words: HashMap::new(),
            };
        }
        let Some(book) = book else {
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

        let bid = book.book_id.clone();
        let did = book.dictionary_id.clone();
        let prefetch_cap = prefetch.min(MAX_BATCH_SIZE);

        let (stt, (que, prefetched)) = tokio::join!(self.fetch_statuses(&bid), async {
            let q = self.fetch_queue(&bid).await;
            if q.auth_expired || q.not_ready || q.status != 200 || prefetch_cap == 0 {
                return (q, HashMap::new());
            }
            let ids = pick_prefetch_ids(&q.data, order, prefetch_cap);
            if ids.is_empty() {
                return (q, HashMap::new());
            }
            let batch = self.fetch_words_batch(&ids, &did, &bid).await;
            (q, batch.words)
        });

        if stt.auth_expired || que.auth_expired {
            return BootstrapResponse {
                logged_in: false,
                auth_expired: true,
                not_ready: false,
                error: Some("登录态已过期".into()),
                book: None,
                statuses: json!({}),
                queue: json!({}),
                prefetched_words: HashMap::new(),
            };
        }

        let not_ready = stt.not_ready || que.not_ready;
        let error = if !not_ready {
            que.error.or(stt.error)
        } else {
            None
        };

        BootstrapResponse {
            logged_in: true,
            auth_expired: false,
            not_ready,
            error,
            book: Some(book),
            statuses: stt.data,
            queue: que.data,
            prefetched_words: prefetched,
        }
    }

    /// 并发拉取词义与例句（最多 20 词），缺项短语词条做有界并发回退。
    pub async fn fetch_words_batch(
        &self,
        raw_ids: &[String],
        dict_id: &str,
        book: &str,
    ) -> BatchWordsResponse {
        let mut seen = HashSet::new();
        let mut clean_ids = Vec::new();
        for id in raw_ids {
            let trimmed = id.trim();
            if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
                clean_ids.push(trimmed.to_string());
                if clean_ids.len() >= MAX_BATCH_SIZE {
                    break;
                }
            }
        }
        if clean_ids.is_empty() {
            return BatchWordsResponse {
                ok: true,
                auth_expired: false,
                error: None,
                words: HashMap::new(),
            };
        }
        let csv = clean_ids.join(",");
        let params = [("vocab_ids", csv.as_str()), ("dict_id", dict_id)];

        let (r_senses, r_examples) = tokio::join!(
            self.request(UpstreamOp::VocabSenses, &params, None, false),
            self.request(UpstreamOp::VocabExamples, &params, None, false),
        );

        if is_auth_expired(r_senses.status, r_senses.json.as_ref(), &r_senses.text)
            || is_auth_expired(
                r_examples.status,
                r_examples.json.as_ref(),
                &r_examples.text,
            )
        {
            return BatchWordsResponse {
                ok: false,
                auth_expired: true,
                error: Some("登录态已过期".into()),
                words: HashMap::new(),
            };
        }

        if r_senses.status != 200 {
            return BatchWordsResponse {
                ok: false,
                auth_expired: false,
                error: extract_err_msg(r_senses.json.as_ref(), &r_senses.text)
                    .or_else(|| Some(format!("拉取词义失败 (HTTP {})", r_senses.status))),
                words: HashMap::new(),
            };
        }

        let mut senses_map: HashMap<String, Value> = HashMap::new();
        if let Some(raw) = r_senses.json {
            let decoded = baydecode::maybe_decode(raw);
            if let Some(objs) = decoded.get("objects").and_then(Value::as_array) {
                for item in objs {
                    if let Some(vid) = item.get("vocabulary_id").and_then(json_str) {
                        if !vid.is_empty() {
                            senses_map.insert(vid, item.clone());
                        }
                    }
                }
            }
        }

        let mut examples_map: HashMap<String, Vec<Value>> = HashMap::new();
        if r_examples.status == 200 {
            if let Some(raw) = r_examples.json {
                let decoded = baydecode::maybe_decode(raw);
                if let Some(objs) = decoded.get("objects").and_then(Value::as_array) {
                    for item in objs {
                        if let Some(vid) = item.get("vocab_id").and_then(json_str) {
                            if let Some(exs) = item.get("examples").and_then(Value::as_array) {
                                examples_map.insert(vid, exs.clone());
                            }
                        }
                    }
                }
            }
        }

        // 仅当主批量接口成功且存在个别未命中词条时，并发回退单条接口（罕见短语词书）。
        if !book.is_empty() {
            let missing: Vec<String> = clean_ids
                .iter()
                .filter(|vid| !senses_map.contains_key(*vid))
                .cloned()
                .collect();
            if !missing.is_empty() {
                let sem = Arc::new(Semaphore::new(FALLBACK_CONCURRENCY));
                let mut handles = Vec::with_capacity(missing.len());
                for vid in missing {
                    let gw = self.clone();
                    let sem_c = Arc::clone(&sem);
                    let book_owned = book.to_string();
                    handles.push(tokio::spawn(async move {
                        let Ok(_permit) = sem_c.acquire_owned().await else {
                            return (vid, None);
                        };
                        let resp = gw
                            .request(
                                UpstreamOp::WordFallback(book_owned, vid.clone()),
                                &[],
                                None,
                                false,
                            )
                            .await;
                        if resp.status == 200 {
                            (vid, resp.json)
                        } else {
                            (vid, None)
                        }
                    }));
                }
                for h in handles {
                    if let Ok((vid, Some(val))) = h.await {
                        if val.as_object().is_some_and(|m| !m.is_empty()) {
                            senses_map.insert(vid, val);
                        }
                    }
                }
            }
        }

        let mut words = HashMap::new();
        for vid in clean_ids {
            let Some(s_obj) = senses_map.get(&vid) else {
                continue;
            };
            let snd = s_obj.get("sound").and_then(Value::as_object);
            let raw_senses = s_obj
                .get("senses")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let senses = group_senses(raw_senses);

            let mut examples = Vec::new();
            if let Some(raw_exs) = examples_map.get(&vid) {
                for ex in raw_exs {
                    let en = first_non_empty(&[
                        ex.get("content_en").and_then(json_str),
                        ex.get("content_en_v2").and_then(json_str),
                    ]);
                    if en.is_empty() {
                        continue;
                    }
                    examples.push(ExampleItem {
                        id: ex.get("id").and_then(json_str).unwrap_or_default(),
                        content_en: en,
                        content_cn: ex.get("content_cn").and_then(json_str).unwrap_or_default(),
                        audio_us: pick_http_url(ex.get("audio_us_urls")),
                        audio_uk: pick_http_url(ex.get("audio_uk_urls")),
                    });
                }
            }

            let word = first_non_empty(&[
                s_obj.get("word").and_then(json_str),
                s_obj.get("content").and_then(json_str),
            ]);
            words.insert(
                vid.clone(),
                WordDetail {
                    id: vid,
                    word,
                    ipa_uk: snd
                        .and_then(|s| s.get("ipa_uk"))
                        .and_then(json_str)
                        .unwrap_or_default(),
                    ipa_us: snd
                        .and_then(|s| s.get("ipa_us"))
                        .and_then(json_str)
                        .unwrap_or_default(),
                    audio_uk: pick_http_url(snd.and_then(|s| s.get("audio_uk_urls"))),
                    audio_us: pick_http_url(snd.and_then(|s| s.get("audio_us_urls"))),
                    senses,
                    examples,
                },
            );
        }

        BatchWordsResponse {
            ok: true,
            auth_expired: false,
            error: None,
            words,
        }
    }

    pub async fn get_books(&self) -> BooksResponse {
        let (curr_res, list_res) = tokio::join!(
            self.fetch_current_book(),
            self.request(
                UpstreamOp::UserBooks,
                &[("page", "1"), ("ipp", "30")],
                None,
                false
            ),
        );

        let (_, curr_auth, curr_book, _) = curr_res;
        if curr_auth || is_auth_expired(list_res.status, list_res.json.as_ref(), &list_res.text) {
            return BooksResponse {
                ok: false,
                auth_expired: true,
                error: Some("登录态已过期".into()),
                current_book_id: None,
                books: Vec::new(),
            };
        }
        if list_res.status != 200 {
            return BooksResponse {
                ok: false,
                auth_expired: false,
                error: extract_err_msg(list_res.json.as_ref(), &list_res.text),
                current_book_id: None,
                books: Vec::new(),
            };
        }

        let curr_id = curr_book.map(|b| b.book_id);
        let mut books = Vec::new();
        if let Some(objs) = list_res
            .json
            .as_ref()
            .and_then(|j| j.get("objects"))
            .and_then(Value::as_array)
        {
            for row in objs {
                let mb = row.get("materialbook").and_then(Value::as_object);
                let bid = first_non_empty(&[
                    mb.and_then(|m| m.get("id")).and_then(json_str),
                    row.get("materialbook_id").and_then(json_str),
                    row.get("material_book_id").and_then(json_str),
                ]);
                if bid.is_empty() {
                    continue;
                }
                let title = first_non_empty(&[
                    mb.and_then(|m| m.get("title")).and_then(json_str),
                    mb.and_then(|m| m.get("name")).and_then(json_str),
                    Some(bid.clone()),
                ]);
                books.push(ShelfBook {
                    is_current: curr_id.as_deref() == Some(bid.as_str()),
                    book_id: bid,
                    title,
                    dictionary_id: mb
                        .and_then(|m| m.get("dictionary_id"))
                        .and_then(json_str)
                        .unwrap_or_default(),
                    word_num: mb
                        .and_then(|m| json_i64(m.get("word_num")))
                        .or_else(|| json_i64(row.get("total_count")))
                        .unwrap_or(0),
                    finished_count: json_i64(row.get("finished_count"))
                        .or_else(|| json_i64(row.get("finish_count")))
                        .unwrap_or(0),
                });
            }
        }

        BooksResponse {
            ok: true,
            auth_expired: false,
            error: None,
            current_book_id: curr_id,
            books,
        }
    }

    pub async fn select_book(&self, book_id: &str) -> SimpleActionResponse {
        let bid = book_id.trim();
        if bid.is_empty() {
            return SimpleActionResponse {
                ok: false,
                http_status: 400,
                auth_expired: false,
                error: Some("book_id required".into()),
            };
        }
        let body = json!({ "materialbook_id": bid });
        let r = self
            .request(UpstreamOp::SelectBook, &[], Some(&body), true)
            .await;
        let auth_expired = is_auth_expired(r.status, r.json.as_ref(), &r.text);
        SimpleActionResponse {
            ok: r.status == 200,
            http_status: r.status,
            auth_expired,
            error: if r.status == 200 {
                None
            } else {
                extract_err_msg(r.json.as_ref(), &r.text)
            },
        }
    }

    pub async fn next_turn(&self, book_id: &str) -> SimpleActionResponse {
        let mut bid = book_id.trim().to_string();
        if bid.is_empty() {
            let (_, _, b, _) = self.fetch_current_book().await;
            bid = b.map(|x| x.book_id).unwrap_or_default();
        }
        if bid.is_empty() {
            return SimpleActionResponse {
                ok: false,
                http_status: 400,
                auth_expired: false,
                error: Some("no book".into()),
            };
        }
        let body = json!({});
        let r = self
            .request(UpstreamOp::NextTurn(bid), &[], Some(&body), true)
            .await;
        let auth_expired = is_auth_expired(r.status, r.json.as_ref(), &r.text);
        SimpleActionResponse {
            ok: r.status == 200,
            http_status: r.status,
            auth_expired,
            error: if r.status == 200 {
                None
            } else {
                extract_err_msg(r.json.as_ref(), &r.text)
            },
        }
    }

    pub async fn sync_queue(&self, req: SyncRequest) -> SyncResponse {
        let _guard = self.inner.sync_lock.lock().await;

        let mut book = req.book.trim().to_string();
        if book.is_empty() {
            let (_, _, b, _) = self.fetch_current_book().await;
            book = b.map(|x| x.book_id).unwrap_or_default();
        }
        if book.is_empty() {
            return SyncResponse {
                ok: false,
                http_status: 400,
                auth_expired: false,
                learning_time: 0,
                error: Some("no book".into()),
                submitted: SyncCounts {
                    a_items: 0,
                    a_items_known: 0,
                    c_items: 0,
                    c_items_known: 0,
                },
            };
        }

        let date = if req.date.trim().is_empty() {
            today_str()
        } else {
            req.date.trim().to_string()
        };
        let lt = self
            .compute_monotonic_lt(&book, &date, req.learning_time, req.session_seconds)
            .await;

        let a_items = sanitize_sync_items(req.a_items, false);
        let c_items = sanitize_sync_items(req.c_items, false);
        let a_known = sanitize_sync_items(req.a_items_known, true);
        let c_known = sanitize_sync_items(req.c_items_known, true);
        let submitted = SyncCounts {
            a_items: a_items.len(),
            a_items_known: a_known.len(),
            c_items: c_items.len(),
            c_items_known: c_known.len(),
        };

        let body = json!({
            "a_items": a_items,
            "a_items_known": a_known,
            "c_items": c_items,
            "c_items_known": c_known,
            "date": date,
            "learning_time": lt,
        });

        let mut last = None;
        for attempt in 0..=2 {
            let r = self
                .request(UpstreamOp::PutSync(book.clone()), &[], Some(&body), true)
                .await;
            let done = r.status == 200 || ((400..500).contains(&r.status) && r.status != 429);
            last = Some(r);
            if done {
                break;
            }
            if attempt < 2 {
                tokio::time::sleep(self.inner.sync_retry_delay).await;
            }
        }
        let r = last.expect("at least one attempt");
        let auth_expired = is_auth_expired(r.status, r.json.as_ref(), &r.text);
        if r.status != 200 {
            self.inner.logger.log(
                "WARN",
                &format!(
                    "sync failed HTTP {} ({})",
                    r.status,
                    extract_err_msg(r.json.as_ref(), &r.text).unwrap_or_default()
                ),
            );
        }
        SyncResponse {
            ok: r.status == 200,
            http_status: r.status,
            auth_expired,
            learning_time: lt,
            error: if r.status == 200 {
                None
            } else {
                extract_err_msg(r.json.as_ref(), &r.text)
            },
            submitted,
        }
    }
}

// ---------------------------------------------------------------- 纯函数辅助

fn today_str() -> String {
    Local::now().format("%Y-%m-%d").to_string()
}

pub fn is_not_ready(status: u16, json: Option<&Value>) -> bool {
    if status == 412 {
        return true;
    }
    if status == 200 {
        if let Some(obj) = json.and_then(Value::as_object) {
            if obj.contains_key("a_not_finished_items") || obj.contains_key("a_count") {
                return false;
            }
            for key in ["msg", "message", "error"] {
                if let Some(s) = obj.get(key).and_then(Value::as_str) {
                    if NOT_READY_MSGS.iter().any(|m| s.contains(m)) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

pub fn is_auth_expired(status: u16, json: Option<&Value>, raw_text: &str) -> bool {
    if status == 401 {
        return true;
    }
    if status == 403 {
        if let Some(obj) = json.and_then(Value::as_object) {
            for key in ["msg", "message", "error"] {
                if let Some(s) = obj.get(key).and_then(Value::as_str) {
                    let low = s.to_lowercase();
                    if AUTH_EXPIRED_MSGS.iter().any(|m| low.contains(m)) {
                        return true;
                    }
                }
            }
        }
        let low = raw_text.to_lowercase();
        return AUTH_EXPIRED_MSGS.iter().any(|m| low.contains(m));
    }
    false
}

fn extract_err_msg(json: Option<&Value>, raw_text: &str) -> Option<String> {
    if let Some(obj) = json.and_then(Value::as_object) {
        for key in ["msg", "message", "error"] {
            if let Some(s) = obj.get(key).and_then(Value::as_str) {
                let t = s.trim();
                if !t.is_empty() {
                    return Some(t.to_string());
                }
            }
        }
    }
    let t = raw_text.trim();
    if t.is_empty() {
        None
    } else {
        Some(t.chars().take(240).collect())
    }
}

pub fn sanitize_sync_items(items: Vec<SyncItemInput>, is_known: bool) -> Vec<Value> {
    let mut out = Vec::with_capacity(items.len());
    for it in items {
        let id = it.item_id.trim();
        if id.is_empty() {
            continue;
        }
        let mut sched = if is_known { 3 } else { it.schedule };
        let mut fc = if it.failed_count.is_finite() {
            it.failed_count
        } else {
            0.0
        };
        if !is_known && (sched == 3 || (fc + 1.0).abs() < 1e-6) {
            sched = 0;
            fc = 0.0;
        }
        let fc_num = if (fc - fc.round()).abs() < 1e-6 {
            Number::from(fc.round() as i64)
        } else {
            Number::from_f64(fc).unwrap_or_else(|| Number::from(0))
        };
        let mut row = Map::new();
        row.insert("item_id".into(), Value::String(id.to_string()));
        row.insert("schedule".into(), Value::Number(Number::from(sched)));
        row.insert("failed_count".into(), Value::Number(fc_num));
        if let Some(ua) = it
            .updated_at
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            row.insert("updated_at".into(), Value::String(ua.to_string()));
        }
        out.push(Value::Object(row));
    }
    out
}

pub fn group_senses(raw_senses: &[Value]) -> Vec<SenseItem> {
    let mut order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Vec<String>> = HashMap::new();
    for s in raw_senses {
        let Some(obj) = s.as_object() else {
            continue;
        };
        let pos = obj
            .get("pos")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let cn = obj
            .get("definition_cn")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if cn.is_empty() {
            continue;
        }
        let entry = groups.entry(pos.clone()).or_insert_with(|| {
            order.push(pos);
            Vec::new()
        });
        if !entry.contains(&cn) {
            entry.push(cn);
        }
    }
    order
        .into_iter()
        .map(|pos| {
            let defs = groups.remove(&pos).unwrap_or_default().join("；");
            SenseItem {
                pos,
                definition_cn: defs,
            }
        })
        .collect()
}

/// 与 `ui/js/engine.js` 的 `mixArrays` 保持 1:1 一致，确保首屏预取的 20 词即实际展示顺序。
pub fn mix_ids(a: &[String], c: &[String]) -> Vec<String> {
    if a.is_empty() {
        return c.to_vec();
    }
    if c.is_empty() {
        return a.to_vec();
    }
    let (longer, shorter) = if a.len() >= c.len() { (a, c) } else { (c, a) };
    let step = longer.len() / shorter.len();
    let mut rem = longer.len() % shorter.len();
    let mut merged = Vec::with_capacity(a.len() + c.len());
    let mut offset = 0usize;
    for item in shorter {
        let mut end = offset + step;
        if rem > 0 {
            end += 1;
            rem -= 1;
        }
        merged.extend_from_slice(&longer[offset..end]);
        merged.push(item.clone());
        offset = end;
    }
    merged.extend_from_slice(&longer[offset..]);
    merged
}

fn extract_item_ids(queue_data: &Value, key: &str) -> Vec<String> {
    queue_data
        .get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.get("item_id").and_then(json_str))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn pick_prefetch_ids(queue_data: &Value, order: &str, limit: usize) -> Vec<String> {
    let a = extract_item_ids(queue_data, "a_not_finished_items");
    let c = extract_item_ids(queue_data, "c_not_finished_items");
    let ordered: Vec<String> = match order {
        "MIXED" => mix_ids(&a, &c),
        "NEW_FIRST" => a.into_iter().chain(c).collect(),
        _ => c.into_iter().chain(a).collect(),
    };
    let mut seen = HashSet::new();
    ordered
        .into_iter()
        .filter(|id| seen.insert(id.clone()))
        .take(limit)
        .collect()
}

fn json_str(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn json_i64(v: Option<&Value>) -> Option<i64> {
    match v? {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn first_non_empty(items: &[Option<String>]) -> String {
    for item in items.iter().flatten() {
        let t = item.trim();
        if !t.is_empty() {
            return t.to_string();
        }
    }
    String::new()
}

fn pick_http_url(v: Option<&Value>) -> String {
    let Some(arr) = v.and_then(Value::as_array) else {
        return String::new();
    };
    for item in arr {
        if let Some(u) = item.as_str() {
            if u.starts_with("http://") || u.starts_with("https://") {
                return u.to_string();
            }
        }
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    fn temp_dir() -> PathBuf {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("shanbay_sill_gw_{}_{seq}", std::process::id()))
    }

    #[test]
    fn forbidden_reinit_blocks_encoded_and_normalized_paths() {
        assert!(is_forbidden_path(
            "/wordsapp/user_material_books/qowcn/reinit"
        ));
        assert!(is_forbidden_path(
            "/wordsapp/user_material_books/qowcn/reinit?foo=1"
        ));
        assert!(is_forbidden_path(
            "/wordsapp/user_material_books/qowcn/REINIT/"
        ));
        assert!(is_forbidden_path(
            "/wordsapp/user_material_books/qowcn/%72einit"
        ));
        assert!(is_forbidden_path(
            "/wordsapp/user_material_books/qowcn/%2572einit"
        ));
        assert!(is_forbidden_path("/wordsapp//books\\x\\reinit\\sub"));
        assert!(!is_forbidden_path(
            "/wordsapp/user_material_books/qowcn/learning/statuses"
        ));
        assert!(!is_forbidden_path(
            "/wordsapp/user_material_books/qowcn/reinitialize"
        ));
    }

    #[test]
    fn encode_segment_prevents_traversal() {
        assert_eq!(encode_segment("qowcn_1-2"), "qowcn_1-2");
        assert!(!encode_segment("../reinit").contains('/'));
        assert!(!encode_segment("../reinit").contains(".."));
    }

    #[test]
    fn not_ready_ignores_normal_payload_containing_chinese_phrase() {
        assert!(is_not_ready(412, None));
        assert!(is_not_ready(
            200,
            Some(&json!({"msg": "后端暂时没有准备好数据"}))
        ));
        assert!(!is_not_ready(
            200,
            Some(&json!({"a_not_finished_items": [{"item_id": "1", "note": "准备好"}]}))
        ));
        assert!(!is_not_ready(
            200,
            Some(&json!({"a_count": 10, "msg": "准备好"}))
        ));
    }

    #[test]
    fn sanitize_items_enforces_kr_for_put() {
        let cleaned = sanitize_sync_items(
            vec![
                SyncItemInput {
                    item_id: "w1".into(),
                    schedule: 3,
                    failed_count: 2.0,
                    updated_at: None,
                },
                SyncItemInput {
                    item_id: "w2".into(),
                    schedule: 1,
                    failed_count: -1.0,
                    updated_at: None,
                },
                SyncItemInput {
                    item_id: "w3".into(),
                    schedule: 2,
                    failed_count: 1.5,
                    updated_at: Some("t".into()),
                },
            ],
            false,
        );
        assert_eq!(cleaned[0]["schedule"], 0);
        assert_eq!(cleaned[0]["failed_count"], 0);
        assert_eq!(cleaned[1]["schedule"], 0);
        assert_eq!(cleaned[1]["failed_count"], 0);
        assert_eq!(cleaned[2]["schedule"], 2);
        assert_eq!(cleaned[2]["failed_count"], 1.5);
        assert_eq!(cleaned[2]["updated_at"], "t");

        let known = sanitize_sync_items(
            vec![SyncItemInput {
                item_id: "w4".into(),
                schedule: 0,
                failed_count: -1.0,
                updated_at: None,
            }],
            true,
        );
        assert_eq!(known[0]["schedule"], 3);
        assert_eq!(known[0]["failed_count"], -1);
    }

    #[test]
    fn group_senses_and_mix_ids() {
        let grouped = group_senses(&[
            json!({"pos": "n.", "definition_cn": "收藏品"}),
            json!({"pos": "n.", "definition_cn": "收集"}),
            json!({"pos": "n.", "definition_cn": "收集"}),
            json!({"pos": "vt.", "definition_cn": "使集合"}),
        ]);
        assert_eq!(grouped.len(), 2);
        assert_eq!(grouped[0].pos, "n.");
        assert_eq!(grouped[0].definition_cn, "收藏品；收集");
        assert_eq!(grouped[1].pos, "vt.");

        let a: Vec<String> = (1..=4).map(|i| format!("a{i}")).collect();
        let c: Vec<String> = (1..=8).map(|i| format!("c{i}")).collect();
        assert_eq!(&mix_ids(&a, &c)[..6], &["c1", "c2", "a1", "c3", "c4", "a2"]);
    }

    #[tokio::test]
    async fn end_to_end_bootstrap_prefetch_sync_and_cookie_absorption() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let status_hits = Arc::new(AtomicUsize::new(0));
        let sync_hits = Arc::new(AtomicUsize::new(0));
        let last_sync_body = Arc::new(Mutex::new(String::new()));

        let sh = Arc::clone(&status_hits);
        let syh = Arc::clone(&sync_hits);
        let lsb = Arc::clone(&last_sync_body);

        let srv = tokio::spawn(async move {
            for _ in 0..12 {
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
                let mut parts = first_line.split_whitespace();
                let method = parts.next().unwrap_or("");
                let target = parts.next().unwrap_or("");
                let body = req.split_once("\r\n\r\n").map_or("", |(_, b)| b);

                let (code, extra_hdr, resp_body) = match (method, target.split('?').next().unwrap_or("")) {
                    ("GET", "/wordsapp/user_material_books/current") => (
                        "200 OK",
                        "Set-Cookie: SERVERID=edge9; Path=/; HttpOnly\r\n",
                        r#"{"materialbook":{"id":"bk1","title":"Test","dictionary_id":"d1","word_num":100},"finished_count":5}"#.to_string(),
                    ),
                    ("GET", "/wordsapp/user_material_books/bk1/learning/statuses") => {
                        let k = sh.fetch_add(1, Ordering::SeqCst);
                        if k == 0 {
                            ("412 Precondition Failed", "", r#"{"msg":"后端暂时没有准备好数据"}"#.to_string())
                        } else {
                            ("200 OK", "", r#"{"date":"2099-01-01","learning_time":3600,"a_count":1,"a_finished_count":0,"c_count":0,"c_finished_count":0}"#.to_string())
                        }
                    }
                    ("GET", "/wordsapp/user_material_books/bk1/learning/items/sync") => (
                        "200 OK",
                        "",
                        r#"{"a_not_finished_items":[{"item_id":"abc12","schedule":0,"failed_count":0}],"c_not_finished_items":[]}"#.to_string(),
                    ),
                    ("GET", "/wordsapp/words/vocab_senses") => (
                        "200 OK",
                        "",
                        r#"{"data":"ABJYBMZOGBBFCF6S3VSFC6VM44G5SZS3DFBMZOGXUDFXURP4KFC2GKKVHFCTZGDGTZXUVSPJ5SZVKLVFC7IGSZDBYT5LVNDHG6VDF6VGPJ5SZVKLVORXUVSVHDFH5VH52GRPVSDF2GRPVSORZO5NB7I6VVHLVORIRG4G5SZVKLVDFLVOWLVNDHGPJDZ7IDZS3DFF6VSZUX57IRGSTTZXURPST5SZVKLVDGNBLOTZDGFC6H2V52G6ALNNFKK6ARG"}"#.to_string(),
                    ),
                    ("GET", "/wordsapp/words/vocab_examples") => (
                        "200 OK",
                        "",
                        r#"{"objects":[{"vocab_id":"abc12","examples":[{"id":"e1","content_en":"On the <vocab>sill</vocab>.","content_cn":"在窗台上。"}]}]}"#.to_string(),
                    ),
                    ("PUT", "/wordsapp/user_material_books/bk1/learning/items/sync") => {
                        *lsb.lock().unwrap() = body.to_string();
                        let k = syh.fetch_add(1, Ordering::SeqCst);
                        if k == 0 {
                            ("500 Internal Server Error", "", r#"{"error":"boom"}"#.to_string())
                        } else {
                            ("200 OK", "", r#"{"ok":true}"#.to_string())
                        }
                    }
                    _ => ("404 Not Found", "", r#"{"error":"not found"}"#.to_string()),
                };

                let raw = format!(
                    "HTTP/1.1 {code}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{extra_hdr}\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = sock.write_all(raw.as_bytes()).await;
            }
        });

        let dir = temp_dir();
        let cookies = Arc::new(CookieStore::new(dir.join("cookies.json")));
        let mut init = BTreeMap::new();
        init.insert("auth_token".into(), "tok".into());
        init.insert("csrftoken".into(), "csrf".into());
        cookies.merge_and_save(init).unwrap();
        let logger = Arc::new(AppLogger::new(dir.join("app.log")));

        let gw = ShanbayGateway {
            inner: Arc::new(GatewayInner {
                api_base: format!("http://{addr}"),
                client: Client::builder().no_proxy().build().unwrap(),
                cookies: Arc::clone(&cookies),
                logger,
                lt_state: Mutex::new(HashMap::new()),
                sync_lock: AsyncMutex::new(()),
                not_ready_tries: 3,
                not_ready_delay: Duration::from_millis(10),
                sync_retry_delay: Duration::from_millis(10),
            }),
        };

        let boot = gw.bootstrap("REVIEW_FIRST", 20).await;
        assert!(boot.logged_in && !boot.not_ready && boot.error.is_none());
        assert_eq!(boot.book.as_ref().unwrap().book_id, "bk1");
        let w = boot.prefetched_words.get("abc12").unwrap();
        assert_eq!(w.word, "sill");
        assert_eq!(w.senses[0].definition_cn, "窗台");
        assert_eq!(w.examples.len(), 1);
        assert_eq!(
            cookies.snapshot().get("SERVERID").map(String::as_str),
            Some("edge9")
        );

        // 故意提交更小的 learning_time (25 < 3600)，验证单调不减与 500 重试。
        let sync = gw
            .sync_queue(SyncRequest {
                book: "bk1".into(),
                date: "2099-01-01".into(),
                learning_time: Some(25),
                session_seconds: Some(15),
                a_items: vec![],
                a_items_known: vec![SyncItemInput {
                    item_id: "abc12".into(),
                    schedule: 3,
                    failed_count: 1.5,
                    updated_at: None,
                }],
                c_items: vec![],
                c_items_known: vec![],
            })
            .await;
        assert!(sync.ok);
        assert_eq!(sync.learning_time, 3615);
        assert_eq!(sync_hits.load(Ordering::SeqCst), 2);
        let sent: Value = serde_json::from_str(&last_sync_body.lock().unwrap()).unwrap();
        assert_eq!(sent["learning_time"], 3615);
        assert_eq!(sent["a_items_known"][0]["failed_count"], 1.5);

        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
