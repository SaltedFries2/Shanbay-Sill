//! 跨平台无边框窗口控制：DPI 感知尺寸、多屏边界校验、独立悬浮窗锚定、DWM 边框跟随与状态去重推送。

use crate::liquid_glass::{
    is_native_supported, set_window_capture_excluded, GlassAppearance, LiquidGlassController,
};
use crate::storage::{AppSettings, WindowState, WindowStateStore};
use serde::Serialize;
use std::sync::Mutex;
use tauri::utils::config::WindowEffectsConfig;
use tauri::window::{Color, Effect, EffectState};
use tauri::{Emitter, LogicalSize, PhysicalPosition, Position, Size, Theme, WebviewWindow};

pub const VALID_THEMES: [&str; 8] = [
    "dark", "forest", "slate", "espresso", "light", "paper", "mist", "system",
];

pub fn is_valid_theme(name: &str) -> bool {
    VALID_THEMES.contains(&name)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ThemeSpec {
    is_dark: bool,
    bg: (u8, u8, u8),
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    border_bgr: u32,
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
const fn rgb_to_colorref(r: u8, g: u8, b: u8) -> u32 {
    ((b as u32) << 16) | ((g as u32) << 8) | (r as u32)
}

fn theme_spec(name: &str) -> ThemeSpec {
    match name {
        "forest" => ThemeSpec {
            is_dark: true,
            bg: (0x14, 0x1A, 0x18),
            border_bgr: rgb_to_colorref(0x23, 0x30, 0x2B),
        },
        "slate" => ThemeSpec {
            is_dark: true,
            bg: (0x1C, 0x22, 0x2B),
            border_bgr: rgb_to_colorref(0x2E, 0x37, 0x45),
        },
        "espresso" => ThemeSpec {
            is_dark: true,
            bg: (0x1B, 0x19, 0x17),
            border_bgr: rgb_to_colorref(0x30, 0x2B, 0x26),
        },
        "light" => ThemeSpec {
            is_dark: false,
            bg: (0xF7, 0xF8, 0xF9),
            border_bgr: rgb_to_colorref(0xDF, 0xE3, 0xE7),
        },
        "paper" => ThemeSpec {
            is_dark: false,
            bg: (0xF4, 0xEF, 0xE6),
            border_bgr: rgb_to_colorref(0xE0, 0xD8, 0xCB),
        },
        "mist" => ThemeSpec {
            is_dark: false,
            bg: (0xED, 0xF2, 0xF0),
            border_bgr: rgb_to_colorref(0xD5, 0xE0, 0xDC),
        },
        _ => ThemeSpec {
            is_dark: true,
            bg: (0x16, 0x18, 0x1B),
            border_bgr: rgb_to_colorref(0x26, 0x2A, 0x2F),
        },
    }
}

pub const VALID_MATERIALS: [&str; 2] = ["solid", "glass"];

pub fn is_valid_material(name: &str) -> bool {
    VALID_MATERIALS.contains(&name)
}

pub const MIN_W: f64 = 165.0;
pub const MIN_H: f64 = 135.0;
pub const DEF_W: f64 = 270.0;
pub const DEF_H: f64 = 310.0;

pub const POPOVER_LABEL: &str = "settings";
pub const SETTINGS_POPOVER_SIZE: (f64, f64) = (348.0, 578.0);
pub const LOGIN_POPOVER_SIZE: (f64, f64) = (316.0, 368.0);
const POPOVER_GAP_CSS: f64 = 12.0;
const POPOVER_WORK_AREA_MARGIN_CSS: f64 = 24.0;
const POPOVER_MIN_HEIGHT_CSS: f64 = 280.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct WindowStatePayload {
    pub topmost: bool,
    pub maximized: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppearanceOutcome {
    pub engine: &'static str,
    pub pop_engine: &'static str,
    pub epoch: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct GlassEnginePayload {
    pub engine: &'static str,
    pub material: &'static str,
    pub epoch: u64,
}

#[derive(Default)]
struct ControllerInner {
    last_pushed: Option<WindowStatePayload>,
    epoch: u64,
    theme: String,
    is_glass: bool,
    allow_capture: bool,
    solid_translucent: Option<bool>,
    live_opacity: Option<f64>,
    main_mode: Option<BackdropMode>,
    pop_mode: Option<BackdropMode>,
}

#[derive(Default)]
pub struct WindowController {
    inner: Mutex<ControllerInner>,
}

impl WindowController {
    /// 仅在纯内存状态读写期间持锁，禁止在持锁时调用任何 `win.*` / I/O，
    /// 避免 Windows `SetWindowPos` 同步回调 `WindowEvent::Resized` 造成自死锁。
    fn with_state<R>(&self, f: impl FnOnce(&mut ControllerInner) -> R) -> R {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut guard)
    }

    pub fn restore_and_show(
        &self,
        win: &WebviewWindow,
        glass: &LiquidGlassController,
        store: &WindowStateStore,
        settings: &AppSettings,
    ) {
        let _ = win.set_min_size(Some(Size::Logical(LogicalSize::new(MIN_W, MIN_H))));

        let scale = win.scale_factor().unwrap_or(1.0).max(0.5);
        let monitors = win.available_monitors().unwrap_or_default();
        let primary = win.primary_monitor().ok().flatten();

        let (mut target_pos, mut target_size) = if let Some(ref m) = primary {
            let wa = m.work_area();
            let ms = m.scale_factor().max(0.5);
            let phys_w = (DEF_W * ms).round() as i32;
            let phys_h = (DEF_H * ms).round() as i32;
            let margin_x = (48.0 * ms).round() as i32;
            let margin_y = (64.0 * ms).round() as i32;
            let x = wa.position.x + (wa.size.width as i32 - phys_w - margin_x).max(0);
            let y = wa.position.y + (wa.size.height as i32 - phys_h - margin_y).max(0);
            (PhysicalPosition::new(x, y), LogicalSize::new(DEF_W, DEF_H))
        } else {
            (
                PhysicalPosition::new(120, 120),
                LogicalSize::new(DEF_W, DEF_H),
            )
        };

        let mut topmost = false;
        if let Some(st) = store.load() {
            topmost = st.top_most;
            let (lw, lh) = if st.logical {
                (st.width.max(MIN_W), st.height.max(MIN_H))
            } else {
                // 兼容旧版 C# 物理像素保存的 window.json。
                (
                    (st.width / scale).max(MIN_W),
                    (st.height / scale).max(MIN_H),
                )
            };
            let pw = (lw * scale).round() as i32;
            let ph = (lh * scale).round() as i32;

            let visible = monitors.iter().any(|m| {
                let wa = m.work_area();
                let ms = m.scale_factor().max(0.5);
                let inter_w =
                    (st.x + pw).min(wa.position.x + wa.size.width as i32) - st.x.max(wa.position.x);
                let inter_h = (st.y + ph).min(wa.position.y + wa.size.height as i32)
                    - st.y.max(wa.position.y);
                inter_w >= (80.0 * ms).round() as i32 && inter_h >= (60.0 * ms).round() as i32
            });

            if visible {
                target_pos = PhysicalPosition::new(st.x, st.y);
                target_size = LogicalSize::new(lw, lh);
            }
        }

        // 原生液态玻璃需先关闭系统阴影再设尺寸，避免 Windows 非客户区 inset 改变保存的宽高。
        if cfg!(target_os = "windows") && settings.material == "glass" && is_native_supported() {
            let _ = win.set_shadow(false);
        }
        let _ = win.set_size(Size::Logical(target_size));
        let _ = win.set_position(Position::Physical(target_pos));
        let _ = win.set_always_on_top(topmost);
        self.apply_appearance(
            win,
            None,
            glass,
            &settings.theme,
            &settings.material,
            settings.opacity,
            settings.glass_allow_capture,
        );

        let _ = win.show();
        #[cfg(target_os = "windows")]
        if self.main_excludes_capture() {
            if let Ok(hwnd) = win.hwnd() {
                let _ = set_window_capture_excluded(hwnd.0 as isize, true);
            }
        }
        let _ = win.set_focus();
        glass.notify_changed();
        self.emit_state_if_changed(win, true);
    }

    pub fn current_state(win: &WebviewWindow) -> WindowStatePayload {
        WindowStatePayload {
            topmost: win.is_always_on_top().unwrap_or(false),
            maximized: win.is_maximized().unwrap_or(false),
        }
    }

    pub fn emit_state_if_changed(&self, win: &WebviewWindow, force: bool) -> WindowStatePayload {
        let state = Self::current_state(win);
        let should_emit = self.with_state(|inner| {
            if force || inner.last_pushed != Some(state) {
                inner.last_pushed = Some(state);
                true
            } else {
                false
            }
        });
        if should_emit {
            let _ = win.emit_to(win.label(), "sill://window-state", state);
        }
        state
    }

    pub fn capture_and_save(&self, win: &WebviewWindow, store: &WindowStateStore) {
        if win.is_minimized().unwrap_or(false) || win.is_maximized().unwrap_or(false) {
            return;
        }
        let Ok(pos) = win.outer_position() else {
            return;
        };
        let Ok(phys_size) = win.inner_size() else {
            return;
        };
        let scale = win.scale_factor().unwrap_or(1.0).max(0.5);
        let (x, y, width, height) = (
            pos.x,
            pos.y,
            phys_size.width as f64 / scale,
            phys_size.height as f64 / scale,
        );
        if width < MIN_W - 1.0 || height < MIN_H - 1.0 {
            return;
        }
        let _ = store.save(&WindowState {
            x,
            y,
            width: width.round(),
            height: height.round(),
            top_most: win.is_always_on_top().unwrap_or(false),
            logical: true,
        });
    }

    pub fn live_opacity(&self, fallback: f64) -> f64 {
        self.with_state(|inner| inner.live_opacity.unwrap_or(fallback))
    }

    pub fn current_engine_snapshot(&self, fallback_material: &str) -> (&'static str, u64) {
        self.with_state(|inner| {
            let mode = inner.pop_mode.or(inner.main_mode);
            let eng = match mode {
                Some(BackdropMode::NativeGlass) => "native-dcomp",
                Some(BackdropMode::SystemAcrylic) => "system",
                Some(BackdropMode::FlatGlass) => "flat-glass",
                Some(BackdropMode::Solid) => "none",
                None => popover_glass_engine(fallback_material),
            };
            (eng, inner.epoch)
        })
    }

    pub fn clear_popover_mode(&self) {
        self.with_state(|inner| {
            inner.pop_mode = None;
        });
    }

    #[cfg(target_os = "windows")]
    fn main_excludes_capture(&self) -> bool {
        self.with_state(|inner| {
            inner.is_glass
                && !inner.allow_capture
                && inner.main_mode == Some(BackdropMode::NativeGlass)
        })
    }

    pub fn popover_excludes_capture(&self) -> bool {
        self.with_state(|inner| {
            inner.is_glass
                && !inner.allow_capture
                && inner.pop_mode == Some(BackdropMode::NativeGlass)
        })
    }

    /// 在 UI 主线程按单调 `epoch` 原子切换主窗与（可选）浮窗的主题、材质、不透明度与截图模式：
    /// - 停用玻璃或开启允许截图时先通知工作线程释放 DXGI，再解除 `WDA_EXCLUDEFROMCAPTURE` 与恢复 DWM；
    /// - 进入真折射玻璃时先由 UI 线程写入 `WDA_EXCLUDEFROMCAPTURE` 与 `margin = 0` / `DWMWCP_DONOTROUND`
    ///   （不触碰 `DWMNCRP_DISABLED`，避免获焦/失焦退回 Aero Basic 蓝框），再唤醒渲染线程；
    /// - 不再经由异步 `run_on_main_thread` 或 `async fn` 乱序重排。
    #[allow(clippy::too_many_arguments)]
    pub fn apply_appearance(
        &self,
        win: &WebviewWindow,
        pop: Option<&WebviewWindow>,
        glass: &LiquidGlassController,
        theme_name: &str,
        material: &str,
        opacity: f64,
        allow_capture: bool,
    ) -> AppearanceOutcome {
        let op = clamp_opacity_for_material(material, opacity);
        let is_glass = material == "glass";
        let solid_trans = (!is_glass).then_some(op < 0.995);
        let (epoch, prev_main, prev_pop) = self.with_state(|inner| {
            inner.epoch = inner.epoch.saturating_add(1);
            inner.theme.clear();
            inner.theme.push_str(theme_name);
            inner.is_glass = is_glass;
            inner.allow_capture = allow_capture;
            inner.live_opacity = Some(op);
            inner.solid_translucent = solid_trans;
            (inner.epoch, inner.main_mode, inner.pop_mode)
        });

        let (spec, native_theme) = resolve_theme_spec(win, theme_name);
        let topmost = win.is_always_on_top().unwrap_or(false);
        let (mode, engine) = target_backdrop_mode(material);
        let exclude_capture = mode == BackdropMode::NativeGlass && !allow_capture;
        let appearance = GlassAppearance {
            epoch,
            enabled: mode == BackdropMode::NativeGlass,
            tint_rgb: spec.bg,
            is_dark: spec.is_dark,
            topmost,
            opacity: op as f32,
            allow_capture,
        };

        if !exclude_capture {
            glass.configure(appearance);
        }

        apply_backdrop_now(
            win,
            spec,
            native_theme,
            mode,
            prev_main,
            op,
            exclude_capture,
        );
        let pop_engine = if let Some(p) = pop {
            let (pspec, pnative) = resolve_theme_spec(p, theme_name);
            let (pmode, peng) = target_backdrop_mode(material);
            let pop_op = popover_backdrop_opacity(is_glass, op);
            let pop_exclude = pmode == BackdropMode::NativeGlass && !allow_capture;
            apply_backdrop_now(p, pspec, pnative, pmode, prev_pop, pop_op, pop_exclude);
            self.with_state(|inner| {
                inner.main_mode = Some(mode);
                inner.pop_mode = Some(pmode);
            });
            peng
        } else {
            self.with_state(|inner| {
                inner.main_mode = Some(mode);
            });
            popover_glass_engine(material)
        };

        if exclude_capture {
            glass.configure(appearance);
        }

        AppearanceOutcome {
            engine,
            pop_engine,
            epoch,
        }
    }

    /// 供 `open_popover` 在 UI 主线程按权威外观状态同步浮窗 DWM/底色（必须在注册玻璃槽位前调用）。
    pub fn sync_popover_appearance_now(
        &self,
        pop: &WebviewWindow,
        fallback_theme: &str,
        fallback_material: &str,
        fallback_opacity: f64,
        fallback_allow_capture: bool,
    ) -> (&'static str, &'static str, u64) {
        let (epoch, theme, is_glass, allow_capture, op, prev_pop, main_mode) =
            self.with_state(|inner| {
                let theme = if inner.theme.is_empty() {
                    fallback_theme.to_string()
                } else {
                    inner.theme.clone()
                };
                let is_glass = if inner.epoch == 0 {
                    fallback_material == "glass"
                } else {
                    inner.is_glass
                };
                let allow_capture = if inner.epoch == 0 {
                    fallback_allow_capture
                } else {
                    inner.allow_capture
                };
                let op = inner.live_opacity.unwrap_or(fallback_opacity);
                (
                    inner.epoch,
                    theme,
                    is_glass,
                    allow_capture,
                    op,
                    inner.pop_mode,
                    inner.main_mode,
                )
            });
        let mat = if is_glass { "glass" } else { "solid" };
        let (mode, engine) = match main_mode {
            Some(BackdropMode::SystemAcrylic) if is_glass => {
                (BackdropMode::SystemAcrylic, "system")
            }
            _ => target_backdrop_mode(mat),
        };
        let (pspec, pnative) = resolve_theme_spec(pop, &theme);
        let pop_op = popover_backdrop_opacity(is_glass, op);
        let pop_exclude = mode == BackdropMode::NativeGlass && !allow_capture;
        apply_backdrop_now(pop, pspec, pnative, mode, prev_pop, pop_op, pop_exclude);
        self.with_state(|inner| {
            if inner.epoch == epoch {
                inner.pop_mode = Some(mode);
            }
        });
        (engine, mat, epoch)
    }

    /// 供原生 Windows 液态玻璃工作线程在初始化/同步失败或恢复时调用（须在主线程调用）。
    /// 仅当 `epoch` 仍为最新、仍处于玻璃模式且实际模式发生变化时才改写 DWM，返回新引擎标识。
    pub fn sync_native_glass_fallback(
        &self,
        main: Option<&WebviewWindow>,
        pop: Option<&WebviewWindow>,
        epoch: u64,
        native_active: bool,
    ) -> Option<&'static str> {
        let target_mode = if native_active {
            BackdropMode::NativeGlass
        } else {
            BackdropMode::SystemAcrylic
        };
        let (theme, op, allow_capture, prev_main, prev_pop) = self.with_state(|inner| {
            if inner.epoch != epoch || !inner.is_glass {
                return None;
            }
            let main_same = main.is_none() || inner.main_mode == Some(target_mode);
            let pop_same = pop.is_none() || inner.pop_mode == Some(target_mode);
            if main_same && pop_same {
                return None;
            }
            Some((
                inner.theme.clone(),
                inner.live_opacity.unwrap_or(1.0),
                inner.allow_capture,
                inner.main_mode,
                inner.pop_mode,
            ))
        })?;
        let exclude = native_active && !allow_capture;

        if let Some(w) = main {
            let (spec, native_theme) = resolve_theme_spec(w, &theme);
            apply_backdrop_now(w, spec, native_theme, target_mode, prev_main, op, exclude);
        }
        if let Some(p) = pop {
            let (pspec, pnative) = resolve_theme_spec(p, &theme);
            apply_backdrop_now(
                p,
                pspec,
                pnative,
                target_mode,
                prev_pop,
                popover_backdrop_opacity(true, op),
                exclude,
            );
        }
        self.with_state(|inner| {
            if inner.epoch == epoch {
                if main.is_some() {
                    inner.main_mode = Some(target_mode);
                }
                if pop.is_some() {
                    inner.pop_mode = Some(target_mode);
                }
            }
        });
        Some(if native_active {
            "native-dcomp"
        } else {
            "system"
        })
    }

    /// 滑条拖动轻量化路径（在 UI 主线程同步执行）：
    /// - 丢弃与当前权威材质不匹配的迟到请求，防止旧纯色 `1.0` 给液态玻璃刷上不透明底色；
    /// - 纯色模式仅在跨越 100% 实色与半透明边界时切换 WebView2 背景色；
    /// - Windows 原生液态玻璃按 `epoch` 直接把最新不透明度推送给合成线程。
    pub fn apply_opacity(
        &self,
        win: &WebviewWindow,
        glass: &LiquidGlassController,
        theme_name: &str,
        material: &str,
        opacity: f64,
    ) -> Option<f64> {
        let op = clamp_opacity_for_material(material, opacity);
        let req_glass = material == "glass";
        let (epoch, auth_theme, prev_trans) = self.with_state(|inner| {
            if inner.epoch > 0 && inner.is_glass != req_glass {
                return None;
            }
            inner.live_opacity = Some(op);
            let theme = if inner.theme.is_empty() {
                theme_name.to_string()
            } else {
                inner.theme.clone()
            };
            let prev = if req_glass {
                inner.solid_translucent = None;
                None
            } else {
                inner.solid_translucent.replace(op < 0.995)
            };
            Some((inner.epoch, theme, prev))
        })?;

        if req_glass {
            glass.set_opacity(epoch, op as f32);
            #[cfg(target_os = "macos")]
            {
                let (spec, _) = resolve_theme_spec(win, &auth_theme);
                let (r, g, b) = spec.bg;
                let tint_alpha = acrylic_tint_alpha(spec.is_dark, op);
                let _ = win.set_effects(WindowEffectsConfig {
                    effects: vec![Effect::LiquidGlassClear, Effect::HudWindow],
                    state: Some(EffectState::Active),
                    radius: Some(20.0),
                    color: Some(Color(r, g, b, tint_alpha)),
                    interactive: true,
                });
            }
            #[cfg(not(target_os = "macos"))]
            let _ = (win, auth_theme);
            return Some(op);
        }

        let want_trans = op < 0.995;
        if prev_trans == Some(want_trans) {
            return Some(op);
        }
        let (spec, _) = resolve_theme_spec(win, &auth_theme);
        let (r, g, b) = spec.bg;
        let bg = if want_trans {
            Color(0, 0, 0, 0)
        } else {
            Color(r, g, b, 255)
        };
        let _ = win.set_background_color(Some(bg));
        Some(op)
    }
}

pub const MIN_SOLID_OPACITY: f64 = 0.20;
pub const MIN_GLASS_OPACITY: f64 = 0.0;

pub fn min_opacity_for_material(material: &str) -> f64 {
    if material == "glass" {
        MIN_GLASS_OPACITY
    } else {
        MIN_SOLID_OPACITY
    }
}

pub fn clamp_opacity_for_material(material: &str, opacity: f64) -> f64 {
    if opacity.is_finite() {
        opacity.clamp(min_opacity_for_material(material), 1.0)
    } else {
        1.0
    }
}

pub fn clamp_opacity(opacity: f64) -> f64 {
    clamp_opacity_for_material("solid", opacity)
}

fn acrylic_tint_alpha(_is_dark: bool, opacity: f64) -> u8 {
    let t = clamp_opacity_for_material("glass", opacity);
    (235.0 * t.powf(1.50)).round().clamp(0.0, 255.0) as u8
}

fn resolve_theme_spec(win: &WebviewWindow, theme_name: &str) -> (ThemeSpec, Option<Theme>) {
    if theme_name == "system" {
        let resolved = if win.theme().ok() == Some(Theme::Light) {
            "light"
        } else {
            "dark"
        };
        (theme_spec(resolved), None)
    } else {
        let s = theme_spec(theme_name);
        let native = if s.is_dark { Theme::Dark } else { Theme::Light };
        (s, Some(native))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
enum BackdropMode {
    Solid,
    NativeGlass,
    SystemAcrylic,
    FlatGlass,
}

fn target_backdrop_mode(material: &str) -> (BackdropMode, &'static str) {
    if material != "glass" {
        return (BackdropMode::Solid, "none");
    }
    #[cfg(target_os = "windows")]
    {
        if is_native_supported() {
            (BackdropMode::NativeGlass, "native-dcomp")
        } else {
            (BackdropMode::SystemAcrylic, "system")
        }
    }
    #[cfg(target_os = "macos")]
    {
        let _ = is_native_supported();
        (BackdropMode::SystemAcrylic, "system")
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = is_native_supported();
        (BackdropMode::FlatGlass, "flat-glass")
    }
}

fn popover_backdrop_opacity(is_glass: bool, opacity: f64) -> f64 {
    // 纯色模式保持 WebView2 透明底色，让浮窗缩放淡入动画边缘无实色底露边；
    // 玻璃回退模式不透明度下限锁定 0.42，避免拖低滑条时看不清控件本身。
    if is_glass {
        clamp_opacity_for_material("glass", opacity).max(0.42)
    } else {
        0.92
    }
}

fn mode_wants_shadow(mode: BackdropMode) -> bool {
    mode != BackdropMode::NativeGlass
}

fn set_shadow_preserving_size(win: &WebviewWindow, enable: bool) {
    let prev = if cfg!(target_os = "windows") && !win.is_maximized().unwrap_or(false) {
        win.inner_size().ok()
    } else {
        None
    };
    let _ = win.set_shadow(enable);
    if let (Some(before), Ok(after)) = (prev, win.inner_size()) {
        if before != after && before.width >= 100 && before.height >= 100 {
            let _ = win.set_size(Size::Physical(before));
        }
    }
}

fn apply_backdrop_now(
    win: &WebviewWindow,
    spec: ThemeSpec,
    native_theme: Option<Theme>,
    mode: BackdropMode,
    prev_mode: Option<BackdropMode>,
    opacity: f64,
    exclude_capture: bool,
) {
    let _ = win.set_theme(native_theme);
    let (r, g, b) = spec.bg;
    let want_shadow = mode_wants_shadow(mode);
    let shadow_changed = prev_mode.map(mode_wants_shadow) != Some(want_shadow);
    let leaving_acrylic = prev_mode == Some(BackdropMode::SystemAcrylic);

    match mode {
        BackdropMode::Solid => {
            #[cfg(not(target_os = "windows"))]
            let _ = win.set_effects(None);
            if shadow_changed {
                set_shadow_preserving_size(win, true);
            }
            apply_windows_dwm(win, spec, mode, leaving_acrylic, false);
            let bg = if opacity < 0.995 {
                Color(0, 0, 0, 0)
            } else {
                Color(r, g, b, 255)
            };
            let _ = win.set_background_color(Some(bg));
        }
        BackdropMode::NativeGlass => {
            #[cfg(not(target_os = "windows"))]
            let _ = win.set_effects(None);
            if shadow_changed {
                set_shadow_preserving_size(win, false);
            }
            apply_windows_dwm(win, spec, mode, leaving_acrylic, exclude_capture);
            let _ = win.set_background_color(Some(Color(0, 0, 0, 0)));
        }
        BackdropMode::SystemAcrylic => {
            if shadow_changed {
                set_shadow_preserving_size(win, true);
            }
            apply_windows_dwm(win, spec, mode, false, false);
            let _ = win.set_background_color(Some(Color(0, 0, 0, 0)));
            let tint_alpha = acrylic_tint_alpha(spec.is_dark, opacity);
            let _ = win.set_effects(WindowEffectsConfig {
                effects: vec![Effect::LiquidGlassClear, Effect::HudWindow, Effect::Acrylic],
                state: Some(EffectState::Active),
                radius: Some(20.0),
                color: Some(Color(r, g, b, tint_alpha)),
                interactive: true,
            });
        }
        BackdropMode::FlatGlass => {
            let _ = win.set_effects(None);
            if shadow_changed {
                set_shadow_preserving_size(win, true);
            }
            let _ = win.set_background_color(Some(Color(0, 0, 0, 0)));
        }
    }
}

#[cfg(target_os = "windows")]
fn apply_windows_dwm(
    win: &WebviewWindow,
    spec: ThemeSpec,
    mode: BackdropMode,
    leaving_system_acrylic: bool,
    exclude_capture: bool,
) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Dwm::{
        DwmExtendFrameIntoClientArea, DwmSetWindowAttribute, DWMSBT_NONE, DWMWA_BORDER_COLOR,
        DWMWA_COLOR_NONE, DWMWA_SYSTEMBACKDROP_TYPE, DWMWA_USE_HOSTBACKDROPBRUSH,
        DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND,
        DWMWCP_ROUND,
    };
    use windows::Win32::UI::Controls::MARGINS;

    let Ok(hwnd) = win.hwnd() else {
        return;
    };
    let raw = HWND(hwnd.0);
    let _ = set_window_capture_excluded(raw.0 as isize, exclude_capture);

    // 原生液态玻璃使用 margin = 0 + DWMWCP_DONOTROUND + DWMWA_COLOR_NONE + use_hbb = 0，
    // 严禁写入 DWMNCRP_DISABLED（否则获焦/失焦触发 WM_NCACTIVATE 时会退回 Aero Basic 蓝框），
    // 也不再使用 margin = -1（避免 WS_OVERLAPPEDWINDOW 在外接矩形外侧画出 12 级灰角阴影）。
    let (margin, corner_pref, border_color, use_hbb) = match mode {
        BackdropMode::Solid => (0, DWMWCP_ROUND, spec.border_bgr, 0i32),
        BackdropMode::NativeGlass => (0, DWMWCP_DONOTROUND, DWMWA_COLOR_NONE, 0i32),
        BackdropMode::SystemAcrylic | BackdropMode::FlatGlass => {
            let border = if spec.is_dark {
                rgb_to_colorref(0x52, 0x5B, 0x66)
            } else {
                rgb_to_colorref(0xFF, 0xFF, 0xFF)
            };
            (-1, DWMWCP_ROUND, border, 0i32)
        }
    };

    let dark_flag: i32 = i32::from(spec.is_dark);
    let corner_val: i32 = corner_pref.0;
    let margins = MARGINS {
        cxLeftWidth: margin,
        cxRightWidth: margin,
        cyTopHeight: margin,
        cyBottomHeight: margin,
    };
    unsafe {
        // 仅在真正离开回退 `SystemAcrylic` 时同步清除系统背景；避免 `win.set_effects(None)`
        // 异步投递到 `run_on_main_thread` 后在 `apply_windows_dwm` 之后执行 `ACCENT_DISABLED`。
        if leaving_system_acrylic {
            let none_backdrop: i32 = DWMSBT_NONE.0;
            let cleared = DwmSetWindowAttribute(
                raw,
                DWMWA_SYSTEMBACKDROP_TYPE,
                (&none_backdrop as *const i32).cast(),
                std::mem::size_of::<i32>() as u32,
            );
            if cleared.is_err() {
                let _ = win.set_effects(None);
            }
        }
        let _ = DwmExtendFrameIntoClientArea(raw, &margins);
        let _ = DwmSetWindowAttribute(
            raw,
            DWMWA_USE_HOSTBACKDROPBRUSH,
            (&use_hbb as *const i32).cast(),
            std::mem::size_of::<i32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            raw,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&corner_val as *const i32).cast(),
            std::mem::size_of::<i32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            raw,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&dark_flag as *const i32).cast(),
            std::mem::size_of::<i32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            raw,
            DWMWA_BORDER_COLOR,
            (&border_color as *const u32).cast(),
            std::mem::size_of::<u32>() as u32,
        );
    }
}

#[cfg(not(target_os = "windows"))]
fn apply_windows_dwm(
    _win: &WebviewWindow,
    _spec: ThemeSpec,
    _mode: BackdropMode,
    _leaving_system_acrylic: bool,
    _exclude_capture: bool,
) {
    let _ = set_window_capture_excluded(0, _exclude_capture);
}

fn clamp_popover_height_logical(logical_h: f64, work_area_h_px: i32, scale: f64) -> f64 {
    let s = scale.max(0.5);
    let max_h = (work_area_h_px.max(0) as f64 / s).max(1.0);
    let avail_h = max_h - POPOVER_WORK_AREA_MARGIN_CSS;
    if avail_h >= POPOVER_MIN_HEIGHT_CSS {
        logical_h.min(avail_h)
    } else {
        logical_h.min(max_h)
    }
}

/// 计算独立悬浮窗（设置/登录）相对主窗口的物理像素位置、弹出方向与按工作区裁剪后的逻辑尺寸。
pub fn anchor_popover_for_main(
    main_win: &WebviewWindow,
    logical_w: f64,
    logical_h: f64,
) -> (PhysicalPosition<i32>, &'static str, (f64, f64)) {
    let scale = main_win.scale_factor().unwrap_or(1.0).max(0.5);
    let main_pos = main_win
        .outer_position()
        .unwrap_or(PhysicalPosition::new(120, 120));
    let main_size = main_win
        .inner_size()
        .unwrap_or(tauri::PhysicalSize::new(270, 310));
    let raw_w = (logical_w * scale).round() as i32;
    let raw_h = (logical_h * scale).round() as i32;
    let gap = (POPOVER_GAP_CSS * scale).round() as i32;
    let work_area = main_win
        .current_monitor()
        .ok()
        .flatten()
        .or_else(|| main_win.primary_monitor().ok().flatten())
        .map(|m| {
            let wa = m.work_area();
            (
                wa.position.x,
                wa.position.y,
                wa.size.width as i32,
                wa.size.height as i32,
            )
        })
        .unwrap_or((0, 0, raw_w + 400, raw_h + 400));

    let clamped_h = clamp_popover_height_logical(logical_h, work_area.3, scale);
    let pop_w = raw_w;
    let pop_h = (clamped_h * scale).round() as i32;
    let (x, y, side) = compute_popover_position(
        (main_pos.x, main_pos.y),
        (main_size.width as i32, main_size.height as i32),
        (pop_w, pop_h),
        gap,
        work_area,
    );
    (PhysicalPosition::new(x, y), side, (logical_w, clamped_h))
}

/// 返回当前平台浮窗在给定材质下应使用的引擎标识（与 `WindowController::sync_popover_appearance_now` 一致）。
pub fn popover_glass_engine(material: &str) -> &'static str {
    target_backdrop_mode(material).1
}

#[allow(clippy::too_many_arguments)]
fn compute_popover_position(
    main_pos: (i32, i32),
    main_size: (i32, i32),
    pop_size: (i32, i32),
    gap: i32,
    work_area: (i32, i32, i32, i32),
) -> (i32, i32, &'static str) {
    let (mx, my) = main_pos;
    let (mw, mh) = main_size;
    let (pw, ph) = pop_size;
    let (wx, wy, ww, wh) = work_area;
    let max_x = (wx + ww - pw).max(wx);
    let max_y = (wy + wh - ph).max(wy);
    // 优先与主窗口右对齐（贴近右上角设置按钮），并裁剪在工作区内。
    let aligned_x = (mx + mw - pw).clamp(wx, max_x);
    let aligned_y = (my + mh - ph).clamp(wy, max_y);

    if my - gap - ph >= wy {
        (aligned_x, my - gap - ph, "top")
    } else if my + mh + gap + ph <= wy + wh {
        (aligned_x, my + mh + gap, "bottom")
    } else if mx - gap - pw >= wx {
        (mx - gap - pw, aligned_y, "left")
    } else if mx + mw + gap + pw <= wx + ww {
        (mx + mw + gap, aligned_y, "right")
    } else {
        let cx = (mx + (mw - pw) / 2).clamp(wx, max_x);
        let cy = (my + (mh - ph) / 2).clamp(wy, max_y);
        (cx, cy, "center")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn popover_positions_above_below_side_and_clamps_work_area() {
        // 右下角常用位置：向上弹出并右对齐
        let (x, y, side) =
            compute_popover_position((2191, 1193), (336, 181), (336, 502), 10, (0, 0, 2560, 1392));
        assert_eq!((x, y, side), (2191, 681, "top"));

        // 顶部停靠：上方空间不足，向下弹出
        let (x2, y2, side2) =
            compute_popover_position((2191, 20), (336, 181), (336, 502), 10, (0, 0, 2560, 1392));
        assert_eq!((x2, y2, side2), (2191, 211, "bottom"));

        // 超高窄窗停靠右侧：上下都不够，向左弹出
        let (x3, y3, side3) =
            compute_popover_position((2100, 100), (336, 1200), (336, 502), 10, (0, 0, 2560, 1392));
        assert_eq!(side3, "left");
        assert_eq!(x3, 1754);
        assert!(y3 >= 0 && y3 + 502 <= 1392);

        // 超高窄窗停靠左侧：向右弹出
        let (x4, _, side4) =
            compute_popover_position((20, 100), (336, 1200), (336, 502), 10, (0, 0, 2560, 1392));
        assert_eq!(side4, "right");
        assert_eq!(x4, 366);

        // 最大化满屏：居中回退
        let (_, _, side5) =
            compute_popover_position((0, 0), (2560, 1392), (336, 502), 10, (0, 0, 2560, 1392));
        assert_eq!(side5, "center");
    }

    #[test]
    fn popover_height_clamps_to_compact_work_area() {
        // 宽裕屏幕保持原始 578px
        assert!((clamp_popover_height_logical(578.0, 1392, 1.0) - 578.0).abs() < 1e-6);
        assert!((clamp_popover_height_logical(578.0, 1020, 1.5) - 578.0).abs() < 1e-6);
        // 1920x1080 @ 200%（工作区约 984px = 492 逻辑 px）：预留 24px 边距裁剪到 468px
        assert!((clamp_popover_height_logical(578.0, 984, 2.0) - 468.0).abs() < 1e-6);
        // 1366x768 @ 125%（工作区约 720px = 576 逻辑 px）：裁剪到 552px
        assert!((clamp_popover_height_logical(578.0, 720, 1.25) - 552.0).abs() < 1e-6);
        // 极矮工作区不低于可用高度本身
        assert!((clamp_popover_height_logical(578.0, 240, 1.0) - 240.0).abs() < 1e-6);
    }

    #[test]
    fn theme_specs_and_colorref_encoding() {
        assert_eq!(rgb_to_colorref(0x26, 0x2A, 0x2F), 0x002F_2A26);
        assert_eq!(rgb_to_colorref(0xDF, 0xE3, 0xE7), 0x00E7_E3DF);
        assert!(is_valid_theme("paper"));
        assert!(is_valid_theme("forest"));
        assert!(is_valid_theme("system"));
        assert!(!is_valid_theme("neon"));
        assert!(!theme_spec("paper").is_dark);
        assert!(theme_spec("forest").is_dark);
        assert_eq!(theme_spec("unknown"), theme_spec("dark"));
        assert!(is_valid_material("solid"));
        assert!(is_valid_material("glass"));
        assert!(!is_valid_material("wood"));
    }

    #[test]
    fn with_state_releases_lock_immediately_for_reentrant_reads() {
        let ctrl = WindowController::default();
        ctrl.with_state(|s| {
            s.live_opacity = Some(0.65);
        });
        assert!((ctrl.live_opacity(1.0) - 0.65).abs() < 1e-6);
        assert_eq!(clamp_opacity(0.01), 0.20);
        assert_eq!(clamp_opacity_for_material("solid", 0.0), 0.20);
        assert_eq!(clamp_opacity_for_material("glass", 0.0), 0.0);
        assert_eq!(clamp_opacity_for_material("glass", -0.2), 0.0);
        assert_eq!(clamp_opacity(f64::NAN), 1.0);
        assert_eq!(acrylic_tint_alpha(false, 0.0), 0);
        assert!(acrylic_tint_alpha(false, 1.0) >= 230);
        assert_eq!(ctrl.current_engine_snapshot("solid"), ("none", 0));
        ctrl.with_state(|s| {
            s.epoch = 4;
            s.main_mode = Some(BackdropMode::NativeGlass);
            s.pop_mode = Some(BackdropMode::NativeGlass);
            s.is_glass = true;
        });
        assert_eq!(ctrl.current_engine_snapshot("glass"), ("native-dcomp", 4));
        // 过期 epoch 或非玻璃态不会触发回退改写。
        assert_eq!(ctrl.sync_native_glass_fallback(None, None, 3, false), None);
        ctrl.clear_popover_mode();
        assert_eq!(ctrl.with_state(|s| s.pop_mode), None);
    }
}
