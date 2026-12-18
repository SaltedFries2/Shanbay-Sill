//! Shanbay Sill —— Tauri v2 应用入口与 IPC 命令注册。

pub mod auth;
pub mod baydecode;
pub mod bbdc;
pub mod gateway;
pub mod liquid_glass;
pub mod storage;
pub mod window;

use auth::{QrPollResponse, QrStartResponse, SaveCookiesResponse, WechatAuth};
use bbdc::{BbdcAnswerResponse, BbdcGateway, StudyAnswerInput};
use gateway::{
    BatchWordsResponse, BooksResponse, BootstrapResponse, ShanbayGateway, SimpleActionResponse,
    SyncRequest, SyncResponse,
};
use liquid_glass::{set_window_capture_excluded, GlassSlot, LiquidGlassController};
use serde::Serialize;
use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use storage::{
    legacy_cookie_candidates, legacy_window_candidates, AppLogger, AppSettings, CookieStore,
    SettingsStore, WindowStateStore,
};
use tauri::{
    AppHandle, Emitter, LogicalSize, Manager, Position, Size, State, WebviewUrl, WebviewWindow,
    WebviewWindowBuilder, WindowEvent,
};
use tokio::sync::{Mutex as AsyncMutex, Notify};
use window::{
    anchor_popover_for_main, clamp_opacity_for_material, GlassEnginePayload, WindowController,
    WindowStatePayload, LOGIN_POPOVER_SIZE, POPOVER_LABEL, SETTINGS_POPOVER_SIZE,
};

const CLOSE_FLUSH_TIMEOUT: Duration = Duration::from_millis(2500);
const INFLIGHT_SYNC_GRACE: Duration = Duration::from_millis(800);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PopoverPayload {
    pub view: String,
    pub closable: bool,
    pub logged_in: bool,
    pub book_title: String,
    pub side: String,
    pub glass_engine: String,
    pub glass_engine_epoch: u64,
    pub seq: u64,
}

impl Default for PopoverPayload {
    fn default() -> Self {
        Self {
            view: "settings".to_string(),
            closable: true,
            logged_in: false,
            book_title: String::new(),
            side: "top".to_string(),
            glass_engine: "none".to_string(),
            glass_engine_epoch: 0,
            seq: 0,
        }
    }
}

pub struct AppState {
    pub logger: Arc<AppLogger>,
    pub settings: Arc<SettingsStore>,
    pub window_store: Arc<WindowStateStore>,
    pub window_ctrl: Arc<WindowController>,
    pub glass: Arc<LiquidGlassController>,
    pub popover_state: Arc<Mutex<PopoverPayload>>,
    pub popover_op: Arc<AsyncMutex<()>>,
    pub gateway: ShanbayGateway,
    pub auth: WechatAuth,
    pub bbdc: BbdcGateway,
    pub closing_started: Arc<AtomicBool>,
    pub closing_ready: Arc<AtomicBool>,
    pub close_ack: Arc<Notify>,
}

fn popover_logical_size(view: &str) -> (f64, f64) {
    if view == "login" {
        LOGIN_POPOVER_SIZE
    } else {
        SETTINGS_POPOVER_SIZE
    }
}

fn hide_popover_now(app: &AppHandle, glass: &LiquidGlassController) {
    if let Some(pop) = app.get_webview_window(POPOVER_LABEL) {
        let _ = pop.hide();
        glass.notify_changed();
        let _ = app.emit_to(POPOVER_LABEL, "sill://popover-hidden", ());
    }
}

// ---------------------------------------------------------------- IPC 命令

#[tauri::command]
fn get_settings(state: State<'_, AppState>) -> AppSettings {
    state.settings.get()
}

#[tauri::command]
fn save_settings(
    app: AppHandle,
    win: WebviewWindow,
    state: State<'_, AppState>,
    settings: AppSettings,
) -> Result<AppSettings, String> {
    let saved = state.settings.save(settings)?;
    // 仅通知对端窗口，避免回声打断本窗口滑块与分段胶囊动画。
    if win.label() != "main" {
        let _ = app.emit_to("main", "sill://settings-changed", &saved);
    }
    if win.label() != POPOVER_LABEL {
        let _ = app.emit_to(POPOVER_LABEL, "sill://settings-changed", &saved);
    }
    Ok(saved)
}

#[tauri::command]
async fn bootstrap(
    state: State<'_, AppState>,
    order: String,
    prefetch: Option<usize>,
) -> Result<BootstrapResponse, String> {
    Ok(state
        .gateway
        .bootstrap(&order, prefetch.unwrap_or(20))
        .await)
}

#[tauri::command]
async fn fetch_words_batch(
    state: State<'_, AppState>,
    ids: Vec<String>,
    dict_id: String,
    book_id: String,
) -> Result<BatchWordsResponse, String> {
    Ok(state
        .gateway
        .fetch_words_batch(&ids, &dict_id, &book_id)
        .await)
}

#[tauri::command]
async fn sync_queue(
    state: State<'_, AppState>,
    payload: SyncRequest,
) -> Result<SyncResponse, String> {
    Ok(state.gateway.sync_queue(payload).await)
}

#[tauri::command]
async fn get_books(state: State<'_, AppState>) -> Result<BooksResponse, String> {
    Ok(state.gateway.get_books().await)
}

#[tauri::command]
async fn select_book(
    state: State<'_, AppState>,
    book_id: String,
) -> Result<SimpleActionResponse, String> {
    Ok(state.gateway.select_book(&book_id).await)
}

#[tauri::command]
async fn next_turn(
    state: State<'_, AppState>,
    book_id: String,
) -> Result<SimpleActionResponse, String> {
    Ok(state.gateway.next_turn(&book_id).await)
}

#[tauri::command]
async fn start_qr(state: State<'_, AppState>) -> Result<QrStartResponse, String> {
    Ok(state.auth.start_qr().await)
}

#[tauri::command]
async fn poll_qr(
    state: State<'_, AppState>,
    uuid: String,
    last: Option<String>,
) -> Result<QrPollResponse, String> {
    Ok(state.auth.poll_qr(&uuid, last.as_deref()).await)
}

#[tauri::command]
fn save_cookies(state: State<'_, AppState>, raw: String) -> SaveCookiesResponse {
    state.auth.save_cookies_raw(&raw)
}

#[tauri::command]
fn logout(state: State<'_, AppState>) -> Result<(), String> {
    state.auth.logout()
}

// ---------------------------------------------------------------- 不背单词（官方 App 通道）对称 IPC

#[tauri::command]
async fn bbdc_start_qr(state: State<'_, AppState>) -> Result<QrStartResponse, String> {
    Ok(state.bbdc.qr_start().await)
}

#[tauri::command]
async fn bbdc_poll_qr(
    state: State<'_, AppState>,
    uuid: String,
    last: Option<String>,
) -> Result<QrPollResponse, String> {
    Ok(state.bbdc.qr_poll(&uuid, last.as_deref()).await)
}

#[tauri::command]
async fn bbdc_logout(state: State<'_, AppState>) -> Result<(), String> {
    state.bbdc.logout().await
}

#[tauri::command]
async fn bbdc_bootstrap(
    state: State<'_, AppState>,
    order: String,
    prefetch: Option<usize>,
) -> Result<BootstrapResponse, String> {
    Ok(state.bbdc.bootstrap(&order, prefetch.unwrap_or(20)).await)
}

#[tauri::command]
async fn bbdc_fetch_words(
    state: State<'_, AppState>,
    ids: Vec<String>,
) -> Result<BatchWordsResponse, String> {
    Ok(state.bbdc.fetch_words_batch(&ids).await)
}

#[tauri::command]
fn bbdc_stage_answer(state: State<'_, AppState>, payload: StudyAnswerInput) -> BbdcAnswerResponse {
    state.bbdc.stage_answer(payload)
}

#[tauri::command]
async fn bbdc_sync(
    state: State<'_, AppState>,
    payload: SyncRequest,
) -> Result<SyncResponse, String> {
    Ok(state.bbdc.sync_queue(payload).await)
}

#[tauri::command]
async fn bbdc_get_books(state: State<'_, AppState>) -> Result<BooksResponse, String> {
    Ok(state.bbdc.get_books().await)
}

#[tauri::command]
async fn bbdc_select_book(
    state: State<'_, AppState>,
    book_id: String,
) -> Result<SimpleActionResponse, String> {
    Ok(state.bbdc.select_book(&book_id).await)
}

#[tauri::command]
async fn bbdc_next_turn(state: State<'_, AppState>) -> Result<SimpleActionResponse, String> {
    Ok(state.bbdc.next_turn().await)
}

#[tauri::command]
async fn get_window_state(win: WebviewWindow) -> Result<WindowStatePayload, String> {
    Ok(WindowController::current_state(&win))
}

#[tauri::command]
async fn toggle_topmost(
    app: AppHandle,
    state: State<'_, AppState>,
    win: WebviewWindow,
) -> Result<WindowStatePayload, String> {
    let main = app.get_webview_window("main").unwrap_or(win);
    let next = !main.is_always_on_top().unwrap_or(false);
    let _ = main.set_always_on_top(next);
    state.glass.set_topmost(next);
    if let Some(pop) = app.get_webview_window(POPOVER_LABEL) {
        let _ = pop.set_always_on_top(next);
    }
    state
        .window_ctrl
        .capture_and_save(&main, &state.window_store);
    Ok(state.window_ctrl.emit_state_if_changed(&main, false))
}

#[tauri::command]
fn set_chrome_theme(
    app: AppHandle,
    state: State<'_, AppState>,
    theme: String,
    material: Option<String>,
    opacity: Option<f64>,
    allow_capture: Option<bool>,
) -> Result<String, String> {
    let Some(main) = app.get_webview_window("main") else {
        return Ok("none".to_string());
    };
    let mat = if material.as_deref() == Some("glass") {
        "glass"
    } else {
        "solid"
    };
    let cur = state.settings.get();
    let op = clamp_opacity_for_material(mat, opacity.unwrap_or(cur.opacity));
    let capture_ok = allow_capture.unwrap_or(cur.glass_allow_capture);
    let pop = app.get_webview_window(POPOVER_LABEL);
    let out = state.window_ctrl.apply_appearance(
        &main,
        pop.as_ref(),
        &state.glass,
        &theme,
        mat,
        op,
        capture_ok,
    );
    {
        let mut st = state
            .popover_state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        st.glass_engine = out.pop_engine.to_string();
        st.glass_engine_epoch = out.epoch;
    }
    if pop.is_some() {
        let _ = app.emit_to(
            POPOVER_LABEL,
            "sill://glass-engine",
            GlassEnginePayload {
                engine: out.pop_engine,
                material: mat,
                epoch: out.epoch,
            },
        );
    }
    let _ = app.emit_to(
        "main",
        "sill://glass-engine",
        GlassEnginePayload {
            engine: out.engine,
            material: mat,
            epoch: out.epoch,
        },
    );
    Ok(out.engine.to_string())
}

#[tauri::command]
fn set_window_opacity(
    app: AppHandle,
    state: State<'_, AppState>,
    theme: String,
    material: String,
    opacity: f64,
) -> Result<(), String> {
    if let Some(main) = app.get_webview_window("main") {
        if let Some(applied) =
            state
                .window_ctrl
                .apply_opacity(&main, &state.glass, &theme, &material, opacity)
        {
            let _ = app.emit_to("main", "sill://opacity-preview", applied);
        }
    }
    Ok(())
}

#[tauri::command]
async fn open_popover(
    app: AppHandle,
    state: State<'_, AppState>,
    view: String,
    closable: Option<bool>,
    logged_in: Option<bool>,
    book_title: Option<String>,
    toggle: Option<bool>,
) -> Result<(), String> {
    let _op_guard = state.popover_op.lock().await;
    let Some(main) = app.get_webview_window("main") else {
        return Ok(());
    };
    let view_norm = if view == "login" { "login" } else { "settings" };
    let (req_w, req_h) = popover_logical_size(view_norm);
    let (pos, side, (lw, lh)) = anchor_popover_for_main(&main, req_w, req_h);
    let topmost = main.is_always_on_top().unwrap_or(false);
    let cur = state.settings.get();
    let op = state.window_ctrl.live_opacity(cur.opacity);

    if let Some(pop) = app.get_webview_window(POPOVER_LABEL) {
        let same_view = state
            .popover_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .view
            == view_norm;
        let visible = pop.is_visible().unwrap_or(false);
        if toggle == Some(true) && same_view && visible {
            let _ = app.emit_to(POPOVER_LABEL, "sill://popover-request-close", ());
            return Ok(());
        }
        if view_norm == "login" && same_view && visible {
            let mut st = state
                .popover_state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(c) = closable {
                st.closable = c;
            }
            let target = pop.clone();
            let _ = app.run_on_main_thread(move || {
                let _ = target.set_focus();
            });
            return Ok(());
        }
        let (pop_engine, pop_epoch) = state.window_ctrl.current_engine_snapshot(&cur.material);
        let payload = {
            let mut st = state
                .popover_state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            st.view = view_norm.to_string();
            st.closable = closable.unwrap_or(true);
            st.logged_in = logged_in.unwrap_or(st.logged_in);
            if let Some(bt) = book_title {
                st.book_title = bt;
            }
            st.side = side.to_string();
            st.glass_engine = pop_engine.to_string();
            st.glass_engine_epoch = pop_epoch;
            st.seq = st.seq.saturating_add(1);
            st.clone()
        };
        let target = pop.clone();
        let glass_ref = Arc::clone(&state.glass);
        let ctrl_ref = Arc::clone(&state.window_ctrl);
        let app_ref = app.clone();
        let fb_theme = cur.theme.clone();
        let fb_mat = cur.material.clone();
        let fb_cap = cur.glass_allow_capture;
        let _ = app.run_on_main_thread(move || {
            let (eng, mat, epoch) =
                ctrl_ref.sync_popover_appearance_now(&target, &fb_theme, &fb_mat, op, fb_cap);
            let _ = target.set_size(Size::Logical(LogicalSize::new(lw, lh)));
            let _ = target.set_position(Position::Physical(pos));
            let _ = target.set_always_on_top(topmost);
            let _ = app_ref.emit_to(
                POPOVER_LABEL,
                "sill://glass-engine",
                GlassEnginePayload {
                    engine: eng,
                    material: mat,
                    epoch,
                },
            );
            glass_ref.notify_changed();
        });
        let _ = app.emit_to(POPOVER_LABEL, "sill://popover-show", &payload);
        return Ok(());
    }

    let (initial_engine, initial_epoch) = state.window_ctrl.current_engine_snapshot(&cur.material);
    {
        let mut st = state
            .popover_state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        st.view = view_norm.to_string();
        st.closable = closable.unwrap_or(true);
        st.logged_in = logged_in.unwrap_or(false);
        st.book_title = book_title.unwrap_or_default();
        st.side = side.to_string();
        st.glass_engine = initial_engine.to_string();
        st.glass_engine_epoch = initial_epoch;
        st.seq = st.seq.saturating_add(1);
    }

    let pop =
        WebviewWindowBuilder::new(&app, POPOVER_LABEL, WebviewUrl::App("settings.html".into()))
            .title("Shanbay Sill 设置")
            .inner_size(lw, lh)
            .resizable(false)
            .decorations(false)
            .transparent(true)
            .shadow(initial_engine != "native-dcomp")
            .skip_taskbar(true)
            .visible(false)
            .always_on_top(topmost)
            .build()
            .map_err(|e| format!("create settings popover failed: {e}"))?;

    #[cfg(target_os = "windows")]
    let pop_hwnd_raw = pop.hwnd().map(|h| h.0 as isize).unwrap_or(0);
    #[cfg(not(target_os = "windows"))]
    let pop_hwnd_raw = 0isize;

    let target = pop.clone();
    let glass_ref = Arc::clone(&state.glass);
    let ctrl_ref = Arc::clone(&state.window_ctrl);
    let fb_theme = cur.theme.clone();
    let fb_mat = cur.material.clone();
    let fb_cap = cur.glass_allow_capture;
    // 先在 UI 主线程完成浮窗 DWM 属性写入，再注册到原生玻璃槽位，维持单写者不变量。
    let _ = app.run_on_main_thread(move || {
        let _ = ctrl_ref.sync_popover_appearance_now(&target, &fb_theme, &fb_mat, op, fb_cap);
        let _ = target.set_position(Position::Physical(pos));
        glass_ref.register_window(GlassSlot::Popover, pop_hwnd_raw);
        glass_ref.notify_changed();
    });
    Ok(())
}

#[tauri::command]
fn get_popover_state(state: State<'_, AppState>) -> PopoverPayload {
    state
        .popover_state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

#[tauri::command]
async fn popover_ready(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    if let Some(pop) = app.get_webview_window(POPOVER_LABEL) {
        let target = pop.clone();
        let glass_ref = Arc::clone(&state.glass);
        let ctrl_ref = Arc::clone(&state.window_ctrl);
        let log_ref = Arc::clone(&state.logger);
        let _ = app.run_on_main_thread(move || {
            let _ = target.show();
            if ctrl_ref.popover_excludes_capture() {
                #[cfg(target_os = "windows")]
                let raw = target.hwnd().map(|h| h.0 as isize).unwrap_or(0);
                #[cfg(not(target_os = "windows"))]
                let raw = 0isize;
                if let Some(err) = set_window_capture_excluded(raw, true) {
                    log_ref.log("GLASS", &format!("popover-show: {err}"));
                }
            }
            let _ = target.set_focus();
            glass_ref.notify_changed();
        });
    }
    Ok(())
}

#[tauri::command]
async fn hide_popover(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    let handle = app.clone();
    let glass_ref = Arc::clone(&state.glass);
    let _ = app.run_on_main_thread(move || {
        if let Some(pop) = handle.get_webview_window(POPOVER_LABEL) {
            let _ = pop.hide();
            glass_ref.notify_changed();
        }
    });
    Ok(())
}

#[tauri::command]
async fn resize_popover(
    app: AppHandle,
    state: State<'_, AppState>,
    view: String,
) -> Result<String, String> {
    let view_norm = if view == "login" { "login" } else { "settings" };
    let (req_w, req_h) = popover_logical_size(view_norm);
    let side = if let Some(main) = app.get_webview_window("main") {
        let (pos, side, (lw, lh)) = anchor_popover_for_main(&main, req_w, req_h);
        if let Some(pop) = app.get_webview_window(POPOVER_LABEL) {
            let target = pop.clone();
            let glass_ref = Arc::clone(&state.glass);
            let _ = app.run_on_main_thread(move || {
                let _ = target.set_size(Size::Logical(LogicalSize::new(lw, lh)));
                let _ = target.set_position(Position::Physical(pos));
                glass_ref.notify_changed();
            });
        }
        side
    } else {
        "center"
    };
    let mut st = state
        .popover_state
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    st.view = view_norm.to_string();
    st.side = side.to_string();
    Ok(side.to_string())
}

#[tauri::command]
fn dispatch_main_action(app: AppHandle, action: Value) {
    let _ = app.emit_to("main", "sill://main-action", action);
}

#[tauri::command]
fn reply_popover_result(app: AppHandle, result: Value) {
    let _ = app.emit_to(POPOVER_LABEL, "sill://popover-result", result);
}

#[tauri::command]
fn confirm_close(state: State<'_, AppState>) {
    state.closing_ready.store(true, Ordering::SeqCst);
    state.close_ack.notify_waiters();
}

#[tauri::command]
fn log_client_error(state: State<'_, AppState>, msg: String) {
    state.logger.log("CLIENT", &msg);
}

// ---------------------------------------------------------------- 应用启动

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(win) = app.get_webview_window("main") {
                let _ = win.unminimize();
                let _ = win.show();
                let _ = win.set_focus();
            }
        }))
        .setup(|app| {
            let data_dir = app
                .path()
                .app_data_dir()
                .map_err(|e| format!("resolve app_data_dir failed: {e}"))?;
            std::fs::create_dir_all(&data_dir)?;

            let exe_dir = std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(std::path::Path::to_path_buf));

            let logger = Arc::new(AppLogger::new(data_dir.join("app.log")));
            let cookies = Arc::new(CookieStore::new_with_migration(
                data_dir.join("cookies.json"),
                &legacy_cookie_candidates(exe_dir.as_deref()),
            ));
            let settings = Arc::new(SettingsStore::new(data_dir.join("settings.json")));
            let window_store = Arc::new(WindowStateStore::new_with_migration(
                data_dir.join("window.json"),
                &legacy_window_candidates(),
            ));
            let window_ctrl = Arc::new(WindowController::default());

            let gateway = ShanbayGateway::new(Arc::clone(&cookies), Arc::clone(&logger))?;
            let auth = WechatAuth::new(
                gateway.api_base().to_string(),
                gateway.client().clone(),
                Arc::clone(&cookies),
                Arc::clone(&logger),
            )?;
            let bbdc = BbdcGateway::new(data_dir.clone(), Arc::clone(&logger))?;

            let init_settings = settings.get();
            let popover_state = Arc::new(Mutex::new(PopoverPayload::default()));

            #[cfg(target_os = "windows")]
            let main_hwnd_raw = app
                .get_webview_window("main")
                .and_then(|w| w.hwnd().ok())
                .map(|h| h.0 as isize)
                .unwrap_or(0);
            #[cfg(not(target_os = "windows"))]
            let main_hwnd_raw = 0isize;

            let app_handle_for_glass = app.handle().clone();
            let ctrl_for_glass = Arc::clone(&window_ctrl);
            let pop_state_for_glass = Arc::clone(&popover_state);
            let glass = Arc::new(LiquidGlassController::new(
                main_hwnd_raw,
                Arc::clone(&logger),
                Arc::new(move |epoch, native_active| {
                    let handle = app_handle_for_glass.clone();
                    let ctrl_ref = Arc::clone(&ctrl_for_glass);
                    let pop_st_ref = Arc::clone(&pop_state_for_glass);
                    let _ = app_handle_for_glass.run_on_main_thread(move || {
                        let main = handle.get_webview_window("main");
                        let pop = handle.get_webview_window(POPOVER_LABEL);
                        if let Some(tag) = ctrl_ref.sync_native_glass_fallback(
                            main.as_ref(),
                            pop.as_ref(),
                            epoch,
                            native_active,
                        ) {
                            {
                                let mut st = pop_st_ref.lock().unwrap_or_else(|e| e.into_inner());
                                if epoch >= st.glass_engine_epoch {
                                    st.glass_engine = tag.to_string();
                                    st.glass_engine_epoch = epoch;
                                }
                            }
                            let payload = GlassEnginePayload {
                                engine: tag,
                                material: "glass",
                                epoch,
                            };
                            if main.is_some() {
                                let _ = handle.emit_to("main", "sill://glass-engine", &payload);
                            }
                            if pop.is_some() {
                                let _ =
                                    handle.emit_to(POPOVER_LABEL, "sill://glass-engine", &payload);
                            }
                        }
                    });
                }),
            ));

            let ctrl_for_show = Arc::clone(&window_ctrl);
            let glass_for_show = Arc::clone(&glass);
            let win_store_for_show = Arc::clone(&window_store);

            app.manage(AppState {
                logger,
                settings,
                window_store,
                window_ctrl,
                glass,
                popover_state,
                popover_op: Arc::new(AsyncMutex::new(())),
                gateway,
                auth,
                bbdc,
                closing_started: Arc::new(AtomicBool::new(false)),
                closing_ready: Arc::new(AtomicBool::new(false)),
                close_ack: Arc::new(Notify::new()),
            });

            if let Some(win) = app.get_webview_window("main") {
                ctrl_for_show.restore_and_show(
                    &win,
                    &glass_for_show,
                    &win_store_for_show,
                    &init_settings,
                );
            }
            Ok(())
        })
        .on_window_event(|win, event| {
            let app = win.app_handle();
            let Some(state) = app.try_state::<AppState>() else {
                return;
            };
            if win.label() == POPOVER_LABEL {
                match event {
                    WindowEvent::Moved(_)
                    | WindowEvent::Resized(_)
                    | WindowEvent::ScaleFactorChanged { .. }
                    | WindowEvent::Focused(true) => {
                        state.glass.notify_changed();
                    }
                    WindowEvent::Destroyed => {
                        state.glass.register_window(GlassSlot::Popover, 0);
                        state.window_ctrl.clear_popover_mode();
                    }
                    WindowEvent::CloseRequested { api, .. }
                        if !state.closing_started.load(Ordering::SeqCst) =>
                    {
                        api.prevent_close();
                        hide_popover_now(app, &state.glass);
                    }
                    _ => {}
                }
                return;
            }
            if win.label() != "main" {
                return;
            }
            let Some(web_win) = app.get_webview_window("main") else {
                return;
            };
            match event {
                WindowEvent::Moved(_)
                | WindowEvent::ScaleFactorChanged { .. }
                | WindowEvent::Focused(true) => {
                    state.glass.notify_changed();
                }
                WindowEvent::Resized(_) => {
                    state.window_ctrl.emit_state_if_changed(&web_win, false);
                    state.glass.notify_changed();
                    if web_win.is_minimized().unwrap_or(false) {
                        hide_popover_now(app, &state.glass);
                    }
                }
                WindowEvent::Destroyed => {
                    if let Some(pop) = app.get_webview_window(POPOVER_LABEL) {
                        let _ = pop.destroy();
                    }
                    state.glass.shutdown();
                }
                WindowEvent::Focused(false) => {
                    if !state.closing_started.load(Ordering::SeqCst) {
                        state
                            .window_ctrl
                            .capture_and_save(&web_win, &state.window_store);
                    }
                }
                WindowEvent::CloseRequested { api, .. } => {
                    if state.closing_ready.load(Ordering::SeqCst) {
                        return;
                    }
                    api.prevent_close();
                    if state
                        .closing_started
                        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                        .is_err()
                    {
                        return;
                    }
                    state
                        .window_ctrl
                        .capture_and_save(&web_win, &state.window_store);
                    // 确定性落盘滑条拖动中的最新不透明度，不依赖浮窗防抖回调时序。
                    let cur_settings = state.settings.get();
                    let live_op = state.window_ctrl.live_opacity(cur_settings.opacity);
                    if (live_op - cur_settings.opacity).abs() > 0.004 {
                        let mut flushed = cur_settings;
                        flushed.opacity = (live_op * 100.0).round() / 100.0;
                        let _ = state.settings.save(flushed);
                    }

                    let ack = Arc::clone(&state.close_ack);
                    let ready = Arc::clone(&state.closing_ready);
                    let gw = state.gateway.clone();
                    let bbdc_gw = state.bbdc.clone();
                    let glass = Arc::clone(&state.glass);
                    let target = web_win.clone();
                    let app_handle = app.clone();
                    let pop_opt = app.get_webview_window(POPOVER_LABEL);
                    tauri::async_runtime::spawn(async move {
                        let notified = ack.notified();
                        tokio::pin!(notified);
                        notified.as_mut().enable();
                        if pop_opt.is_some() {
                            let _ = app_handle.emit_to(POPOVER_LABEL, "sill://close-requested", ());
                        }
                        let _ = app_handle.emit_to("main", "sill://close-requested", ());
                        if !ready.load(Ordering::SeqCst) {
                            let _ = tokio::time::timeout(CLOSE_FLUSH_TIMEOUT, notified).await;
                        }
                        tokio::join!(
                            gw.wait_for_inflight_sync(INFLIGHT_SYNC_GRACE),
                            bbdc_gw.wait_for_inflight_sync(INFLIGHT_SYNC_GRACE),
                        );
                        glass.shutdown();
                        if let Some(pop) = pop_opt {
                            let _ = pop.destroy();
                        }
                        ready.store(true, Ordering::SeqCst);
                        let _ = target.destroy();
                    });
                }
                _ => {}
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_settings,
            save_settings,
            bootstrap,
            fetch_words_batch,
            sync_queue,
            get_books,
            select_book,
            next_turn,
            start_qr,
            poll_qr,
            save_cookies,
            logout,
            bbdc_start_qr,
            bbdc_poll_qr,
            bbdc_logout,
            bbdc_bootstrap,
            bbdc_fetch_words,
            bbdc_stage_answer,
            bbdc_sync,
            bbdc_get_books,
            bbdc_select_book,
            bbdc_next_turn,
            get_window_state,
            toggle_topmost,
            set_chrome_theme,
            set_window_opacity,
            open_popover,
            get_popover_state,
            popover_ready,
            hide_popover,
            resize_popover,
            dispatch_main_action,
            reply_popover_result,
            confirm_close,
            log_client_error,
        ])
        .run(tauri::generate_context!())
        .expect("error while running Shanbay Sill");
}
