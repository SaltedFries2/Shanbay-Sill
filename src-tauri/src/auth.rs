//! 微信扫码登录（异步长轮询）与手动 Cookie 导入 / 退出登录。

use crate::gateway::{USER_AGENT, WEB_BASE};
use crate::storage::{parse_cookie_input, AppLogger, CookieStore};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use reqwest::cookie::CookieStore as _;
use reqwest::header::{CONTENT_TYPE, LOCATION, REFERER};
use reqwest::{redirect, Client};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use url::Url;

const WX_DEFAULT_APPID: &str = "wxe92337fbb21dfc9e";
const QR_SESSION_TTL: Duration = Duration::from_secs(600);

struct QrSession {
    redirect_uri: String,
    created_at: Instant,
}

#[derive(Debug, Clone, Serialize)]
pub struct QrStartResponse {
    pub ok: bool,
    pub uuid: Option<String>,
    pub qr_image: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct QrPollResponse {
    pub status: String,
    pub code: i32,
    pub msg: Option<String>,
    pub saved: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SaveCookiesResponse {
    pub ok: bool,
    pub saved: Vec<String>,
    pub error: Option<String>,
}

pub struct WechatAuth {
    api_base: String,
    client: Client,
    no_redirect: Client,
    cookies: Arc<CookieStore>,
    logger: Arc<AppLogger>,
    sessions: Mutex<HashMap<String, QrSession>>,
}

impl WechatAuth {
    pub fn new(
        api_base: String,
        client: Client,
        cookies: Arc<CookieStore>,
        logger: Arc<AppLogger>,
    ) -> Result<Self, String> {
        let no_redirect = Client::builder()
            .user_agent(USER_AGENT)
            .redirect(redirect::Policy::none())
            .connect_timeout(Duration::from_secs(8))
            .timeout(Duration::from_secs(12))
            .build()
            .map_err(|e| format!("failed to build no-redirect client: {e}"))?;
        Ok(Self {
            api_base,
            client,
            no_redirect,
            cookies,
            logger,
            sessions: Mutex::new(HashMap::new()),
        })
    }

    fn default_complete_url() -> String {
        let mut u = Url::parse("https://www.shanbay.com/web/account/social-login/complete")
            .expect("static URL");
        u.query_pairs_mut()
            .append_pair("app_name", "wechat_app")
            .append_pair("next", &format!("{WEB_BASE}/wordsweb/"))
            .append_pair("from", "bayaccount")
            .append_pair("channel", "wechat")
            .append_pair("quick_access", "false");
        u.into()
    }

    pub async fn start_qr(&self) -> QrStartResponse {
        match self.start_qr_inner().await {
            Ok((uuid, qr_image)) => QrStartResponse {
                ok: true,
                uuid: Some(uuid),
                qr_image: Some(qr_image),
                error: None,
            },
            Err(e) => {
                self.logger.log("WARN", &format!("start_qr failed: {e}"));
                QrStartResponse {
                    ok: false,
                    uuid: None,
                    qr_image: None,
                    error: Some(e),
                }
            }
        }
    }

    async fn start_qr_inner(&self) -> Result<(String, String), String> {
        let complete_url = Self::default_complete_url();
        let mut auth_entry = Url::parse(&format!("{}/bayuser/auth/wechat", self.api_base))
            .map_err(|e| format!("invalid auth URL: {e}"))?;
        auth_entry
            .query_pairs_mut()
            .append_pair("app_name", "wechat_app")
            .append_pair("redirect_url", &complete_url);

        let mut wx_qr_page_url: Option<String> = None;
        if let Ok(resp) = self.no_redirect.get(auth_entry).send().await {
            if let Some(loc) = resp.headers().get(LOCATION).and_then(|v| v.to_str().ok()) {
                if loc.contains("open.weixin.qq.com") {
                    wx_qr_page_url = Some(loc.split('#').next().unwrap_or(loc).to_string());
                }
            }
        }

        let wx_qr_page_url = wx_qr_page_url.unwrap_or_else(|| {
            let mut u =
                Url::parse("https://open.weixin.qq.com/connect/qrconnect").expect("static URL");
            u.query_pairs_mut()
                .append_pair("appid", WX_DEFAULT_APPID)
                .append_pair("redirect_uri", &complete_url)
                .append_pair("response_type", "code")
                .append_pair("scope", "snsapi_login");
            u.into()
        });

        let html = self
            .client
            .get(&wx_qr_page_url)
            .timeout(Duration::from_secs(12))
            .send()
            .await
            .map_err(|e| format!("请求微信扫码页失败: {e}"))?
            .text()
            .await
            .map_err(|e| format!("读取微信扫码页失败: {e}"))?;

        let uuid = extract_qr_uuid(&html)
            .ok_or_else(|| "未能从微信开放平台解析二维码 UUID".to_string())?;

        let img_resp = self
            .client
            .get(format!("https://open.weixin.qq.com/connect/qrcode/{uuid}"))
            .header(REFERER, &wx_qr_page_url)
            .timeout(Duration::from_secs(12))
            .send()
            .await
            .map_err(|e| format!("下载二维码失败: {e}"))?;

        let ctype = img_resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.split(';').next())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("image/jpeg")
            .to_string();
        let img_bytes = img_resp
            .bytes()
            .await
            .map_err(|e| format!("读取二维码数据失败: {e}"))?;

        {
            let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            guard.retain(|_, v| now.saturating_duration_since(v.created_at) <= QR_SESSION_TTL);
            guard.insert(
                uuid.clone(),
                QrSession {
                    redirect_uri: complete_url,
                    created_at: now,
                },
            );
        }

        let data_url = format!("data:{ctype};base64,{}", BASE64.encode(img_bytes));
        Ok((uuid, data_url))
    }

    pub async fn poll_qr(&self, uuid: &str, last: Option<&str>) -> QrPollResponse {
        let uuid = uuid.trim();
        if uuid.is_empty() {
            return QrPollResponse {
                status: "error".into(),
                code: 400,
                msg: Some("uuid required".into()),
                saved: None,
            };
        }

        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        let mut poll_url =
            Url::parse("https://long.open.weixin.qq.com/connect/l/qrconnect").expect("static URL");
        {
            let mut pairs = poll_url.query_pairs_mut();
            pairs.append_pair("uuid", uuid);
            if let Some(l) = last.map(str::trim).filter(|s| !s.is_empty()) {
                pairs.append_pair("last", l);
            }
            pairs.append_pair("_", &ts.to_string());
        }

        let txt = match self
            .client
            .get(poll_url)
            .header(REFERER, "https://open.weixin.qq.com/")
            .timeout(Duration::from_secs(15))
            .send()
            .await
        {
            Ok(resp) => resp.text().await.unwrap_or_default(),
            Err(e) if e.is_timeout() => {
                return QrPollResponse {
                    status: "waiting".into(),
                    code: 408,
                    msg: None,
                    saved: None,
                };
            }
            Err(e) => {
                return QrPollResponse {
                    status: "error".into(),
                    code: 0,
                    msg: Some(e.to_string()),
                    saved: None,
                };
            }
        };

        let errcode = extract_js_int(&txt, "wx_errcode").unwrap_or(408);
        let wx_code = extract_js_str(&txt, "wx_code").unwrap_or_default();

        match errcode {
            408 => QrPollResponse {
                status: "waiting".into(),
                code: 408,
                msg: None,
                saved: None,
            },
            404 => QrPollResponse {
                status: "scanned".into(),
                code: 404,
                msg: None,
                saved: None,
            },
            403 => QrPollResponse {
                status: "cancelled".into(),
                code: 403,
                msg: None,
                saved: None,
            },
            405 if !wx_code.is_empty() => self.complete_callback(uuid, &wx_code).await,
            other => QrPollResponse {
                status: "expired".into(),
                code: other,
                msg: None,
                saved: None,
            },
        }
    }

    async fn complete_callback(&self, uuid: &str, wx_code: &str) -> QrPollResponse {
        let base_cb = {
            let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            guard.remove(uuid).map(|s| s.redirect_uri)
        }
        .unwrap_or_else(Self::default_complete_url);

        let Ok(mut cb_url) = Url::parse(&base_cb) else {
            return QrPollResponse {
                status: "error".into(),
                code: 0,
                msg: Some("回调地址无效".into()),
                saved: None,
            };
        };
        cb_url
            .query_pairs_mut()
            .append_pair("code", wx_code)
            .append_pair("state", "");

        let jar = Arc::new(reqwest::cookie::Jar::default());
        let cb_client = match Client::builder()
            .user_agent(USER_AGENT)
            .cookie_provider(Arc::clone(&jar))
            .redirect(redirect::Policy::limited(10))
            .timeout(Duration::from_secs(20))
            .build()
        {
            Ok(c) => c,
            Err(e) => {
                return QrPollResponse {
                    status: "error".into(),
                    code: 0,
                    msg: Some(format!("初始化回调客户端失败: {e}")),
                    saved: None,
                };
            }
        };

        let final_url = match cb_client
            .get(cb_url)
            .header(REFERER, "https://open.weixin.qq.com/")
            .send()
            .await
        {
            Ok(resp) => resp.url().to_string(),
            Err(e) => {
                return QrPollResponse {
                    status: "error".into(),
                    code: 0,
                    msg: Some(format!("回调登录失败: {e}")),
                    saved: None,
                };
            }
        };

        let mut extracted = BTreeMap::new();
        for host in [
            "https://shanbay.com",
            "https://www.shanbay.com",
            "https://web.shanbay.com",
            "https://apiv3.shanbay.com",
        ] {
            if let Ok(u) = Url::parse(host) {
                if let Some(hv) = jar.cookies(&u) {
                    if let Ok(s) = hv.to_str() {
                        for pair in s.split(';') {
                            if let Some((k, v)) = pair.split_once('=') {
                                let key = k.trim();
                                let val = v.trim();
                                if !key.is_empty() && !val.is_empty() {
                                    extracted.insert(key.to_string(), val.to_string());
                                }
                            }
                        }
                    }
                }
            }
        }

        if !extracted.get("auth_token").is_some_and(|v| !v.is_empty()) {
            let msg = if final_url.contains("socials/complete") {
                "该微信尚未绑定扇贝手机号，请先在网页端完成首次绑定"
            } else {
                "未获取到 auth_token，请重试"
            };
            return QrPollResponse {
                status: "error".into(),
                code: 0,
                msg: Some(msg.into()),
                saved: None,
            };
        }

        match self.cookies.merge_and_save(extracted) {
            Ok(saved) => QrPollResponse {
                status: "confirmed".into(),
                code: 405,
                msg: None,
                saved: Some(saved),
            },
            Err(e) => QrPollResponse {
                status: "error".into(),
                code: 0,
                msg: Some(format!("保存 Cookie 失败: {e}")),
                saved: None,
            },
        }
    }

    pub fn save_cookies_raw(&self, raw: &str) -> SaveCookiesResponse {
        let incoming = match parse_cookie_input(raw) {
            Ok(map) => map,
            Err(e) => {
                return SaveCookiesResponse {
                    ok: false,
                    saved: Vec::new(),
                    error: Some(format!("Cookie 解析失败: {e}")),
                };
            }
        };
        if !incoming.get("auth_token").is_some_and(|v| !v.is_empty()) {
            return SaveCookiesResponse {
                ok: false,
                saved: Vec::new(),
                error: Some("缺少关键字段 auth_token".into()),
            };
        }
        match self.cookies.merge_and_save(incoming) {
            Ok(saved) => SaveCookiesResponse {
                ok: true,
                saved,
                error: None,
            },
            Err(e) => SaveCookiesResponse {
                ok: false,
                saved: Vec::new(),
                error: Some(format!("保存 Cookie 失败: {e}")),
            },
        }
    }

    pub fn logout(&self) -> Result<(), String> {
        self.cookies.clear()
    }
}

fn extract_qr_uuid(html: &str) -> Option<String> {
    const MARKER: &str = "/connect/qrcode/";
    let idx = html.find(MARKER)?;
    let rest = &html[idx + MARKER.len()..];
    let uuid: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect();
    if uuid.is_empty() {
        None
    } else {
        Some(uuid)
    }
}

fn extract_js_int(txt: &str, name: &str) -> Option<i32> {
    let idx = txt.find(name)?;
    let rest = txt[idx + name.len()..].trim_start();
    let rest = rest.strip_prefix('=')?.trim_start();
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

fn extract_js_str(txt: &str, name: &str) -> Option<String> {
    let idx = txt.find(name)?;
    let rest = txt[idx + name.len()..].trim_start();
    let rest = rest.strip_prefix('=')?.trim_start();
    let mut chars = rest.chars();
    let quote = chars.next()?;
    if quote != '\'' && quote != '"' {
        return None;
    }
    let inner = chars.as_str();
    let end = inner.find(quote)?;
    Some(inner[..end].to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_wechat_qr_responses() {
        let html = r#"<img src="/connect/qrcode/071aB_c-9XYZ" />"#;
        assert_eq!(extract_qr_uuid(html).as_deref(), Some("071aB_c-9XYZ"));
        assert_eq!(extract_qr_uuid("no qr here"), None);

        let js = "window.wx_errcode = 405; window.wx_code = '061abcXYZ';";
        assert_eq!(extract_js_int(js, "wx_errcode"), Some(405));
        assert_eq!(extract_js_str(js, "wx_code").as_deref(), Some("061abcXYZ"));
        assert_eq!(
            extract_js_str("wx_code=\"\"", "wx_code").as_deref(),
            Some("")
        );
    }
}
