//! 跨平台液态玻璃底层渲染引擎。
//!
//! - Windows 10 2004+ / Windows 11：单一纯 Win32 线程运行共享 `D3D11` + `DirectComposition` +
//!   `DXGI Desktop Duplication`（零 WinRT / `DispatcherQueue` 依赖），直接把预乘透明的
//!   `IDXGISwapChain1` 挂载到主窗与独立设置/登录悬浮窗各自 **同一 `HWND`**（`topmost = false`，
//!   位于 `WebView2` 正下方），另以轻量 `ShadowUnderlay` 仅承载外扩 `22px` 柔和超椭圆投影。
//!   - **真折射模式（`allow_capture = false`，默认）**：按需共享单份 `DXGI Desktop Duplication`
//!     桌面缓存与 9-tap 可分离高斯模糊金字塔，在 `liquid_glass.hlsl` 的 `PSLens` 中完成连续曲率
//!     圆角（squircle）SDF、单调凸弯月面折射位移、5-tap RGB 色散、双弧 Fresnel 细高光与
//!     4×4 Bayer 有序抖动；`0%` 不透明度对应真正零着色、零模糊的水晶清透态。依赖
//!     `WDA_EXCLUDEFROMCAPTURE` 避免自激回声。
//!   - **允许截图模式（`allow_capture = true`）**：释放 `IDXGIOutputDuplication` 与桌面缓存，
//!     解除 `WDA_EXCLUDEFROMCAPTURE`，在同一 `IDXGISwapChain1` 上切到单趟 `PSClear` 输出
//!     直通纯清透染色与同款单层 Fresnel 细高光，所有外部截图/录屏工具均可完整捕获，且线程
//!     严格阻塞在 `GetMessageW`（0 唤醒、0 CPU）。
//!   - **纯色模式（`enabled = false`）**：清空并提交所有 `IDCompositionTarget`，销毁投影窗与
//!     `D3D11`/`DXGI` 管线，卸载 `WinEventHook`，完全阻塞在 `GetMessageW`。
//!   - **多窗同源 / 物理防插队**：主窗与设置窗共享同一套 D3D11 着色器与桌面帧；玻璃本身与
//!     文字同属一个 `HWND`，外部窗口无法插队导致半边透明；窗口自身使用 `margin = 0` 与
//!     `DWMWCP_DONOTROUND`（不触碰 `DWMNCRP_DISABLED`），获焦/失焦态四角均零蓝边、零尖角阴影。
//! - macOS / Linux：零开销空桩，由 `window.rs` 的原生 `NSGlassEffectView` / `HudWindow` 或 CSS 处理。

#[cfg(not(target_os = "windows"))]
use crate::storage::AppLogger;
use std::sync::Arc;

/// 共享液态玻璃引擎管理的窗口槽位。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GlassSlot {
    Main = 0,
    Popover = 1,
}

#[cfg(target_os = "windows")]
impl GlassSlot {
    const ALL: [GlassSlot; 2] = [GlassSlot::Main, GlassSlot::Popover];

    const fn index(self) -> usize {
        self as usize
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GlassAppearance {
    pub epoch: u64,
    pub enabled: bool,
    pub tint_rgb: (u8, u8, u8),
    pub is_dark: bool,
    pub topmost: bool,
    pub opacity: f32,
    pub allow_capture: bool,
}

impl Default for GlassAppearance {
    fn default() -> Self {
        Self {
            epoch: 0,
            enabled: false,
            tint_rgb: (0x16, 0x18, 0x1B),
            is_dark: true,
            topmost: false,
            opacity: 1.0,
            allow_capture: false,
        }
    }
}

/// 引擎状态变化回调：`(epoch, native_active)`，`true` 表示原生 D3D11/DComp 玻璃已激活，
/// `false` 表示 D3D11/DComp/着色器本身初始化失败需回退至系统材质。调用方按 `epoch` 丢弃过期通知。
pub type EngineStateCallback = Arc<dyn Fn(u64, bool) + Send + Sync>;

#[cfg(target_os = "windows")]
pub use imp::{is_native_supported, set_window_capture_excluded, LiquidGlassController};

#[cfg(not(target_os = "windows"))]
pub fn is_native_supported() -> bool {
    false
}

#[cfg(not(target_os = "windows"))]
pub fn set_window_capture_excluded(_hwnd_raw: isize, _exclude: bool) -> Option<String> {
    None
}

#[cfg(not(target_os = "windows"))]
pub struct LiquidGlassController;

#[cfg(not(target_os = "windows"))]
impl LiquidGlassController {
    pub fn new(_main_hwnd: isize, _logger: Arc<AppLogger>, _on_state: EngineStateCallback) -> Self {
        Self
    }

    pub fn register_window(&self, _slot: GlassSlot, _hwnd_raw: isize) {}
    pub fn configure(&self, _appearance: GlassAppearance) {}
    pub fn set_topmost(&self, _topmost: bool) {}
    pub fn set_opacity(&self, _epoch: u64, _opacity: f32) {}
    pub fn notify_changed(&self) {}
    pub fn shutdown(&self) {}
}

// ---------------------------------------------------------------- 纯光学曲线与常量（全平台可测）

#[cfg(target_os = "windows")]
const SHADOW_PAD_CSS: f32 = 22.0;
#[cfg(target_os = "windows")]
const CORNER_RADIUS_CSS: f32 = 20.0;
#[cfg(target_os = "windows")]
const BLUR_MARGIN_CSS: f32 = 40.0;
#[cfg(target_os = "windows")]
const BEZEL_CSS: f32 = 20.0;
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
const POPOVER_MIN_OPACITY: f32 = 0.42;

#[cfg(target_os = "windows")]
const UNDERLAY_MAX_DIM: u32 = 8192;
#[cfg(target_os = "windows")]
const SELF_RECT_TOLERANCE: i32 = 4;

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq)]
struct GlassOpticalParams {
    opacity_t: f32,
    base_tint: f32,
    center_frost: f32,
    adaptive_scale: f32,
    saturation: f32,
    bend_factor: f32,
    aberration: f32,
    highlight: f32,
    shadow_strength: f32,
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn clamp_op(opacity: f32) -> f32 {
    if opacity.is_finite() {
        opacity.clamp(0.0, 1.0)
    } else {
        1.0
    }
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn effective_slot_opacity(slot: GlassSlot, opacity: f32) -> f32 {
    let op = clamp_op(opacity);
    match slot {
        GlassSlot::Main => op,
        // 独立设置窗在 42% 以上与主窗同步；主窗拖到 0% 极透时仍保留控件可读性。
        GlassSlot::Popover => op.max(POPOVER_MIN_OPACITY),
    }
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0).max(1e-6)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn compute_optical_params(is_dark: bool, opacity: f32) -> GlassOpticalParams {
    let t = clamp_op(opacity);
    let t2 = t * t;
    // 0% 真正零着色、零模糊（清透水晶玻璃）；55% 约 0.36 通透液态玻璃；100% 落到 0.94 丝绒遮蔽。
    let base_tint = 0.94 * t.powf(1.60);
    let center_frost = t.powf(1.25);
    // 跨明暗自适应补色在 0% 严格关闭，仅在半透明中段平滑介入，避免低透发灰或 100% 过曝。
    let adaptive_scale = (4.0 * t * (1.0 - t) * smoothstep(0.05, 0.25, t)).clamp(0.0, 1.0);
    // 克制饱和度（1.03..1.11），杜绝把近中性灰白桌面放大成泛绿偏色。
    let saturation = 1.03 + 0.08 * (1.0 - t2);
    // 0%..55% 保持饱满可辨的凸透镜边缘弯曲，接近 100% 时收敛为克制缎面微弧。
    let bend_factor =
        (0.36 + 0.26 * (1.0 - (t - 0.30).abs() * 1.4).clamp(0.0, 1.0)) * (1.0 - 0.65 * t2);
    let aberration = 1.45 * (1.0 - 0.70 * t2);
    let highlight = (if is_dark { 0.56 } else { 0.64 }) * (0.85 - 0.35 * t);
    let shadow_strength = (if is_dark { 0.20 } else { 0.14 }) + 0.14 * t;
    GlassOpticalParams {
        opacity_t: t,
        base_tint,
        center_frost,
        adaptive_scale,
        saturation,
        bend_factor,
        aberration,
        highlight,
        shadow_strength,
    }
}

// ---------------------------------------------------------------- Windows 实现

#[cfg(target_os = "windows")]
mod imp {
    use super::{
        clamp_op, compute_optical_params, effective_slot_opacity, EngineStateCallback,
        GlassAppearance, GlassSlot, BEZEL_CSS, BLUR_MARGIN_CSS, CORNER_RADIUS_CSS,
        SELF_RECT_TOLERANCE, SHADOW_PAD_CSS, UNDERLAY_MAX_DIM,
    };
    use crate::storage::AppLogger;
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};
    use std::sync::{Arc, Mutex, Once};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};
    use windows::core::{s, w, Interface, Result, PCSTR, PCWSTR};
    use windows::Win32::Foundation::{HMODULE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows::Win32::Graphics::Direct3D::Fxc::{D3DCompile, D3DCOMPILE_OPTIMIZATION_LEVEL3};
    use windows::Win32::Graphics::Direct3D::{
        ID3DBlob, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D_DRIVER_TYPE_HARDWARE,
        D3D_DRIVER_TYPE_UNKNOWN, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0,
        D3D_FEATURE_LEVEL_11_1,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11PixelShader,
        ID3D11RenderTargetView, ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D,
        ID3D11VertexShader, D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET,
        D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_BUFFER_DESC, D3D11_COMPARISON_NEVER,
        D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_SAMPLER_DESC,
        D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_USAGE_DEFAULT,
        D3D11_VIEWPORT,
    };
    use windows::Win32::Graphics::DirectComposition::{
        DCompositionCreateDevice, IDCompositionDevice, IDCompositionTarget, IDCompositionVisual,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION_IDENTITY,
        DXGI_MODE_ROTATION_UNSPECIFIED, DXGI_SAMPLE_DESC,
    };
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, IDXGIAdapter1, IDXGIDevice, IDXGIFactory1, IDXGIFactory2, IDXGIOutput1,
        IDXGIOutput5, IDXGIOutputDuplication, IDXGIResource, IDXGISwapChain1,
        DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_INVALID_CALL, DXGI_ERROR_NOT_FOUND,
        DXGI_ERROR_UNSUPPORTED, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
        DXGI_OUTDUPL_MOVE_RECT, DXGI_PRESENT, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
        DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT,
    };
    use windows::Win32::Graphics::Gdi::{
        ClientToScreen, MonitorFromWindow, HMONITOR, MONITOR_DEFAULTTONEAREST,
    };
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::{GetCurrentProcessId, GetCurrentThreadId};
    use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
    use windows::Win32::UI::HiDpi::GetDpiForWindow;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect,
        GetMessageW, GetSystemMetrics, GetWindow, GetWindowDisplayAffinity, GetWindowLongW,
        GetWindowRect, IsIconic, IsWindow, IsWindowVisible, IsZoomed, MsgWaitForMultipleObjectsEx,
        PeekMessageW, PostThreadMessageW, RegisterClassExW, SetWindowDisplayAffinity, SetWindowPos,
        ShowWindow, TranslateMessage, EVENT_OBJECT_HIDE, EVENT_OBJECT_LOCATIONCHANGE,
        EVENT_OBJECT_REORDER, EVENT_OBJECT_SHOW, EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND,
        EVENT_SYSTEM_MINIMIZESTART, GWL_EXSTYLE, GW_HWNDNEXT, HTTRANSPARENT, HWND_NOTOPMOST,
        HWND_TOPMOST, MSG, MWMO_INPUTAVAILABLE, OBJID_WINDOW, PM_NOREMOVE, PM_REMOVE, QS_ALLINPUT,
        SM_REMOTESESSION, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSENDCHANGING, SWP_NOSIZE, SW_HIDE,
        SW_SHOWNOACTIVATE, WDA_EXCLUDEFROMCAPTURE, WDA_NONE, WINEVENT_OUTOFCONTEXT,
        WINEVENT_SKIPOWNPROCESS, WM_APP, WM_NCHITTEST, WNDCLASSEXW, WS_EX_NOACTIVATE,
        WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
    };

    const SHADER_SOURCE: &str = include_str!("liquid_glass.hlsl");
    const UNDERLAY_CLASS: PCWSTR = w!("ShanbaySillLiquidGlassUnderlay");
    const WM_APP_SYNC: u32 = WM_APP + 1;
    const CAPTURE_SETTLE_DELAY: Duration = Duration::from_millis(48);
    const DRAG_ACTIVE_WINDOW: Duration = Duration::from_millis(220);
    const IDLE_BG_REFRESH_INTERVAL: Duration = Duration::from_millis(33);
    const ZORDER_CHECK_INTERVAL: Duration = Duration::from_millis(250);
    const IDLE_CAPTURE_TIMEOUT_MS: u32 = 16;

    static REGISTER_CLASS: Once = Once::new();
    static HOOK_THREAD_ID: AtomicU32 = AtomicU32::new(0);
    static HOOK_TARGETS: [AtomicIsize; 2] = [AtomicIsize::new(0), AtomicIsize::new(0)];

    pub fn is_native_supported() -> bool {
        // D3D11 + DirectComposition 均在 Windows 10/11 可用；RDP 下会自动在 DXGI 缺席时
        // 保持 PSClear 透明玻璃态，仅当 D3D11/DComp/着色器本身初始化失败才回调回退 Acrylic。
        true
    }

    fn can_use_dxgi() -> bool {
        unsafe { GetSystemMetrics(SM_REMOTESESSION) == 0 }
    }

    /// 设置窗口的屏幕采集排除属性：开启真折射时置 `WDA_EXCLUDEFROMCAPTURE` 避免自激回声，
    /// 切到允许截图或纯色模式时恢复 `WDA_NONE`。失败或回读不一致时返回错误描述供日志记录。
    pub fn set_window_capture_excluded(hwnd_raw: isize, exclude: bool) -> Option<String> {
        if hwnd_raw == 0 {
            return None;
        }
        let hwnd = HWND(hwnd_raw as *mut c_void);
        let affinity = if exclude {
            WDA_EXCLUDEFROMCAPTURE
        } else {
            WDA_NONE
        };
        unsafe {
            if let Err(e) = SetWindowDisplayAffinity(hwnd, affinity) {
                return Some(format!("SetWindowDisplayAffinity({exclude}) failed: {e}"));
            }
            if exclude {
                let mut actual = 0u32;
                match GetWindowDisplayAffinity(hwnd, &mut actual) {
                    Ok(()) if actual != affinity.0 => {
                        return Some(format!(
                            "display affinity mismatch: expected 0x{:X}, got 0x{:X}",
                            affinity.0, actual
                        ));
                    }
                    Err(e) => {
                        return Some(format!("GetWindowDisplayAffinity failed: {e}"));
                    }
                    _ => {}
                }
            }
        }
        None
    }

    fn apply_exclusion_logged(
        hwnd: HWND,
        exclude: bool,
        stage: &str,
        logger: &AppLogger,
        warned: &mut bool,
    ) {
        match set_window_capture_excluded(hwnd.0 as isize, exclude) {
            Some(err) => {
                if !*warned {
                    *warned = true;
                    logger.log("GLASS", &format!("{stage}: {err}"));
                }
            }
            None if exclude => {
                *warned = false;
            }
            None => {}
        }
    }

    // ---------------------------------------------------------------- 控制器

    #[derive(Clone, Copy)]
    struct SharedState {
        appearance: GlassAppearance,
        targets: [isize; 2],
        shutdown: bool,
    }

    pub struct LiquidGlassController {
        shared: Arc<Mutex<SharedState>>,
        worker_tid: Arc<AtomicU32>,
        handle: Mutex<Option<JoinHandle<()>>>,
    }

    impl LiquidGlassController {
        pub fn new(
            main_hwnd: isize,
            logger: Arc<AppLogger>,
            on_state: EngineStateCallback,
        ) -> Self {
            let shared = Arc::new(Mutex::new(SharedState {
                appearance: GlassAppearance::default(),
                targets: [main_hwnd, 0],
                shutdown: false,
            }));
            let worker_tid = Arc::new(AtomicU32::new(0));
            let shared_bg = Arc::clone(&shared);
            let tid_bg = Arc::clone(&worker_tid);
            let handle = if main_hwnd != 0 {
                std::thread::Builder::new()
                    .name("sill-liquid-glass".into())
                    .spawn(move || worker_main(shared_bg, tid_bg, logger, on_state))
                    .ok()
            } else {
                None
            };
            Self {
                shared,
                worker_tid,
                handle: Mutex::new(handle),
            }
        }

        pub fn register_window(&self, slot: GlassSlot, hwnd_raw: isize) {
            {
                let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                if st.targets[slot.index()] == hwnd_raw {
                    return;
                }
                st.targets[slot.index()] = hwnd_raw;
            }
            HOOK_TARGETS[slot.index()].store(hwnd_raw, Ordering::Release);
            self.post_sync();
        }

        pub fn configure(&self, appearance: GlassAppearance) {
            {
                let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                if appearance.epoch < st.appearance.epoch {
                    return;
                }
                st.appearance = appearance;
            }
            self.post_sync();
        }

        pub fn set_topmost(&self, topmost: bool) {
            let changed = {
                let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                if st.appearance.topmost != topmost {
                    st.appearance.topmost = topmost;
                    true
                } else {
                    false
                }
            };
            if changed {
                self.post_sync();
            }
        }

        /// 滑条拖动热路径：仅当 `epoch` 匹配且处于激活态时更新不透明度并唤醒渲染，零管线重建。
        pub fn set_opacity(&self, epoch: u64, opacity: f32) {
            let clamped = clamp_op(opacity);
            let wake = {
                let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                if st.appearance.epoch == epoch
                    && st.appearance.enabled
                    && (st.appearance.opacity - clamped).abs() > 0.001
                {
                    st.appearance.opacity = clamped;
                    true
                } else {
                    false
                }
            };
            if wake {
                self.post_sync();
            }
        }

        pub fn notify_changed(&self) {
            self.post_sync();
        }

        pub fn shutdown(&self) {
            {
                let mut st = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                st.shutdown = true;
                st.appearance.enabled = false;
            }
            self.post_sync();
            let handle = self.handle.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(h) = handle {
                if h.thread().id() != std::thread::current().id() {
                    let _ = h.join();
                }
            }
        }

        fn post_sync(&self) {
            let tid = self.worker_tid.load(Ordering::SeqCst);
            if tid != 0 {
                unsafe {
                    let _ = PostThreadMessageW(tid, WM_APP_SYNC, WPARAM(0), LPARAM(0));
                }
            }
        }
    }

    impl Drop for LiquidGlassController {
        fn drop(&mut self) {
            self.shutdown();
        }
    }

    // ---------------------------------------------------------------- 纯几何辅助

    #[derive(Clone, Copy, PartialEq)]
    struct WindowGeom {
        visible: bool,
        win_rect: RECT,
        client_rect: RECT,
        dpi_q: u32,
        maximized: bool,
        topmost: bool,
        monitor_raw: isize,
    }

    impl WindowGeom {
        fn dpi(self) -> f32 {
            self.dpi_q as f32 / 100.0
        }

        fn monitor(self) -> HMONITOR {
            HMONITOR(self.monitor_raw as *mut c_void)
        }
    }

    fn query_window(hwnd: HWND) -> Option<WindowGeom> {
        if hwnd.0.is_null() {
            return None;
        }
        unsafe {
            if !IsWindow(Some(hwnd)).as_bool() {
                return None;
            }
            let visible = IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool();
            let mut win_rect = RECT::default();
            let _ = GetWindowRect(hwnd, &mut win_rect);
            let mut cr = RECT::default();
            let _ = GetClientRect(hwnd, &mut cr);
            let mut tl = POINT {
                x: cr.left,
                y: cr.top,
            };
            let mut br = POINT {
                x: cr.right,
                y: cr.bottom,
            };
            let _ = ClientToScreen(hwnd, &mut tl);
            let _ = ClientToScreen(hwnd, &mut br);
            let client_rect = RECT {
                left: tl.x,
                top: tl.y,
                right: br.x,
                bottom: br.y,
            };
            let dpi_raw = GetDpiForWindow(hwnd);
            let dpi = if dpi_raw == 0 {
                1.0
            } else {
                (dpi_raw as f32 / 96.0).clamp(0.75, 4.0)
            };
            let maximized = IsZoomed(hwnd).as_bool();
            let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
            let topmost = (ex & WS_EX_TOPMOST.0) != 0;
            Some(WindowGeom {
                visible,
                win_rect,
                client_rect,
                dpi_q: (dpi * 100.0).round() as u32,
                maximized,
                topmost,
                monitor_raw: hmon.0 as isize,
            })
        }
    }

    fn compute_underlay_rect(client: RECT, dpi: f32, maximized: bool) -> (RECT, i32) {
        let pad = if maximized {
            0
        } else {
            (SHADOW_PAD_CSS * dpi).round() as i32
        };
        (
            RECT {
                left: client.left - pad,
                top: client.top - pad,
                right: client.right + pad,
                bottom: client.bottom + pad,
            },
            pad,
        )
    }

    fn region_for_glass(client: RECT, dpi: f32) -> RECT {
        let m = (BLUR_MARGIN_CSS * dpi).round() as i32;
        RECT {
            left: client.left - m,
            top: client.top - m,
            right: client.right + m,
            bottom: client.bottom + m,
        }
    }

    fn rect_intersects(a: RECT, b: RECT) -> bool {
        a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom
    }

    fn nearly_equal_rect(a: RECT, b: RECT) -> bool {
        (a.left - b.left).abs() <= SELF_RECT_TOLERANCE
            && (a.top - b.top).abs() <= SELF_RECT_TOLERANCE
            && (a.right - b.right).abs() <= SELF_RECT_TOLERANCE
            && (a.bottom - b.bottom).abs() <= SELF_RECT_TOLERANCE
    }

    fn union_rect(acc: Option<RECT>, r: RECT) -> RECT {
        match acc {
            None => r,
            Some(a) => RECT {
                left: a.left.min(r.left),
                top: a.top.min(r.top),
                right: a.right.max(r.right),
                bottom: a.bottom.max(r.bottom),
            },
        }
    }

    fn compute_region_copy(region: RECT, desktop: RECT) -> Option<(D3D11_BOX, u32, u32, [f32; 4])> {
        let rw = (region.right - region.left).max(1) as f32;
        let rh = (region.bottom - region.top).max(1) as f32;
        let cl = region.left.max(desktop.left);
        let ct = region.top.max(desktop.top);
        let cr = region.right.min(desktop.right);
        let cb = region.bottom.min(desktop.bottom);
        if cr <= cl || cb <= ct {
            return None;
        }
        let src_box = D3D11_BOX {
            left: (cl - desktop.left) as u32,
            top: (ct - desktop.top) as u32,
            front: 0,
            right: (cr - desktop.left) as u32,
            bottom: (cb - desktop.top) as u32,
            back: 1,
        };
        let dst_x = (cl - region.left) as u32;
        let dst_y = (ct - region.top) as u32;
        let mut min_u = ((cl - region.left) as f32 + 0.5) / rw;
        let mut min_v = ((ct - region.top) as f32 + 0.5) / rh;
        let mut max_u = ((cr - region.left) as f32 - 0.5) / rw;
        let mut max_v = ((cb - region.top) as f32 - 0.5) / rh;
        if min_u > max_u {
            let mid = (min_u + max_u) * 0.5;
            min_u = mid;
            max_u = mid;
        }
        if min_v > max_v {
            let mid = (min_v + max_v) * 0.5;
            min_v = mid;
            max_v = mid;
        }
        Some((src_box, dst_x, dst_y, [min_u, min_v, max_u, max_v]))
    }

    // ---------------------------------------------------------------- WinEventHook 唤醒

    unsafe extern "system" fn win_event_proc(
        _hook: HWINEVENTHOOK,
        event: u32,
        hwnd: HWND,
        id_object: i32,
        _id_child: i32,
        _id_thread: u32,
        _time: u32,
    ) {
        let should_wake = if event == EVENT_SYSTEM_FOREGROUND {
            true
        } else {
            if id_object != OBJID_WINDOW.0 || hwnd.0.is_null() {
                return;
            }
            let raw = hwnd.0 as isize;
            raw == HOOK_TARGETS[0].load(Ordering::Relaxed)
                || raw == HOOK_TARGETS[1].load(Ordering::Relaxed)
        };
        if should_wake {
            let tid = HOOK_THREAD_ID.load(Ordering::Relaxed);
            if tid != 0 {
                let _ = PostThreadMessageW(tid, WM_APP_SYNC, WPARAM(0), LPARAM(0));
            }
        }
    }

    struct HookGuard([HWINEVENTHOOK; 5]);

    impl HookGuard {
        fn install() -> Self {
            let pid = unsafe { GetCurrentProcessId() };
            let reg_own = |min_ev: u32, max_ev: u32| unsafe {
                SetWinEventHook(
                    min_ev,
                    max_ev,
                    None,
                    Some(win_event_proc),
                    pid,
                    0,
                    WINEVENT_OUTOFCONTEXT,
                )
            };
            let fg_hook = unsafe {
                SetWinEventHook(
                    EVENT_SYSTEM_FOREGROUND,
                    EVENT_SYSTEM_FOREGROUND,
                    None,
                    Some(win_event_proc),
                    0,
                    0,
                    WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
                )
            };
            Self([
                reg_own(EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_LOCATIONCHANGE),
                reg_own(EVENT_OBJECT_SHOW, EVENT_OBJECT_HIDE),
                reg_own(EVENT_OBJECT_REORDER, EVENT_OBJECT_REORDER),
                reg_own(EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND),
                fg_hook,
            ])
        }
    }

    impl Drop for HookGuard {
        fn drop(&mut self) {
            for h in self.0 {
                if !h.0.is_null() {
                    unsafe {
                        let _ = UnhookWinEvent(h);
                    }
                }
            }
        }
    }

    // ---------------------------------------------------------------- DXGI 采集与缓存

    #[derive(Default)]
    struct DesktopCache {
        tex: Option<ID3D11Texture2D>,
        width: u32,
        height: u32,
        desktop_rect: Option<RECT>,
        monitor: Option<HMONITOR>,
        valid: bool,
    }

    impl DesktopCache {
        fn clear(&mut self) {
            self.tex = None;
            self.width = 0;
            self.height = 0;
            self.desktop_rect = None;
            self.monitor = None;
            self.valid = false;
        }

        fn matches_output(&self, desktop_rect: RECT, monitor: HMONITOR) -> bool {
            self.desktop_rect == Some(desktop_rect) && self.monitor == Some(monitor)
        }

        fn update(
            &mut self,
            device: &ID3D11Device,
            ctx: &ID3D11DeviceContext,
            src: &ID3D11Texture2D,
            dirty_local: RECT,
            force_full: bool,
        ) -> Result<()> {
            unsafe {
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                src.GetDesc(&mut desc);
                let mut full = force_full;
                if self.tex.is_none() || self.width != desc.Width || self.height != desc.Height {
                    desc.BindFlags = 0;
                    desc.MiscFlags = 0;
                    desc.Usage = D3D11_USAGE_DEFAULT;
                    desc.CPUAccessFlags = 0;
                    let mut tex = None;
                    device.CreateTexture2D(&desc, None, Some(&mut tex))?;
                    self.tex = tex;
                    self.width = desc.Width;
                    self.height = desc.Height;
                    full = true;
                }
                let Some(ref dst) = self.tex else {
                    return Ok(());
                };
                if full {
                    ctx.CopyResource(dst, src);
                    self.valid = true;
                    return Ok(());
                }
                let l = dirty_local.left.max(0);
                let t = dirty_local.top.max(0);
                let r = dirty_local.right.min(self.width as i32);
                let b = dirty_local.bottom.min(self.height as i32);
                if r > l && b > t {
                    let bx = D3D11_BOX {
                        left: l as u32,
                        top: t as u32,
                        front: 0,
                        right: r as u32,
                        bottom: b as u32,
                        back: 1,
                    };
                    ctx.CopySubresourceRegion(dst, 0, bx.left, bx.top, 0, src, 0, Some(&bx));
                }
                self.valid = true;
                Ok(())
            }
        }
    }

    enum FrameUpdate {
        Updated(RECT),
        Unchanged,
        AccessLost,
    }

    struct OutputInfo {
        adapter: IDXGIAdapter1,
        output1: IDXGIOutput1,
        desktop_rect: RECT,
        monitor: HMONITOR,
    }

    fn find_output_for_monitor(target_monitor: HMONITOR) -> Result<OutputInfo> {
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
            let mut fallback: Option<OutputInfo> = None;
            let mut ai = 0u32;
            loop {
                let adapter = match factory.EnumAdapters1(ai) {
                    Ok(a) => a,
                    Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                    Err(e) => return Err(e),
                };
                ai += 1;
                let mut oi = 0u32;
                loop {
                    let output = match adapter.EnumOutputs(oi) {
                        Ok(o) => o,
                        Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                        Err(e) => return Err(e),
                    };
                    oi += 1;
                    let Ok(desc) = output.GetDesc() else {
                        continue;
                    };
                    if !desc.AttachedToDesktop.as_bool() {
                        continue;
                    }
                    let Ok(output1) = output.cast::<IDXGIOutput1>() else {
                        continue;
                    };
                    let info = OutputInfo {
                        adapter: adapter.clone(),
                        output1,
                        desktop_rect: desc.DesktopCoordinates,
                        monitor: desc.Monitor,
                    };
                    if desc.Monitor == target_monitor && !target_monitor.0.is_null() {
                        return Ok(info);
                    }
                    if fallback.is_none() {
                        fallback = Some(info);
                    }
                }
            }
            fallback.ok_or_else(|| windows::core::Error::from(DXGI_ERROR_NOT_FOUND))
        }
    }

    fn create_d3d_device(
        target_monitor: HMONITOR,
    ) -> Result<(ID3D11Device, ID3D11DeviceContext, Option<OutputInfo>)> {
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        if let Ok(info) = find_output_for_monitor(target_monitor) {
            let mut device = None;
            let mut ctx = None;
            let ok = unsafe {
                D3D11CreateDevice(
                    &info.adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut ctx),
                )
            };
            if ok.is_ok() {
                if let (Some(d), Some(c)) = (device, ctx) {
                    return Ok((d, c, Some(info)));
                }
            }
        }
        for driver in [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP] {
            let mut device = None;
            let mut ctx = None;
            let ok = unsafe {
                D3D11CreateDevice(
                    None,
                    driver,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut ctx),
                )
            };
            if ok.is_ok() {
                if let (Some(d), Some(c)) = (device, ctx) {
                    return Ok((d, c, None));
                }
            }
        }
        Err(windows::core::Error::from(DXGI_ERROR_UNSUPPORTED))
    }

    struct DesktopCapture {
        dupl: IDXGIOutputDuplication,
        desktop_rect: RECT,
        monitor: HMONITOR,
        first_frame: bool,
        move_buf: Vec<DXGI_OUTDUPL_MOVE_RECT>,
        dirty_buf: Vec<RECT>,
    }

    impl DesktopCapture {
        fn open(output: &OutputInfo, device: &ID3D11Device) -> Result<Self> {
            unsafe {
                let dupl = if let Ok(output5) = output.output1.cast::<IDXGIOutput5>() {
                    let formats = [DXGI_FORMAT_B8G8R8A8_UNORM];
                    output5
                        .DuplicateOutput1(device, 0, &formats)
                        .or_else(|_| output.output1.DuplicateOutput(device))?
                } else {
                    output.output1.DuplicateOutput(device)?
                };
                let desc = dupl.GetDesc();
                if desc.Rotation != DXGI_MODE_ROTATION_IDENTITY
                    && desc.Rotation != DXGI_MODE_ROTATION_UNSPECIFIED
                {
                    return Err(windows::core::Error::from(DXGI_ERROR_UNSUPPORTED));
                }
                Ok(Self {
                    dupl,
                    desktop_rect: output.desktop_rect,
                    monitor: output.monitor,
                    first_frame: true,
                    move_buf: Vec::new(),
                    dirty_buf: Vec::new(),
                })
            }
        }

        fn acquire_and_update(
            &mut self,
            device: &ID3D11Device,
            ctx: &ID3D11DeviceContext,
            timeout_ms: u32,
            self_rects_virtual: &[RECT],
            cache: &mut DesktopCache,
        ) -> FrameUpdate {
            unsafe {
                let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
                let mut res: Option<IDXGIResource> = None;
                match self.dupl.AcquireNextFrame(timeout_ms, &mut info, &mut res) {
                    Ok(()) => {}
                    Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return FrameUpdate::Unchanged,
                    Err(e)
                        if e.code() == DXGI_ERROR_ACCESS_LOST
                            || e.code() == DXGI_ERROR_INVALID_CALL =>
                    {
                        return FrameUpdate::AccessLost;
                    }
                    Err(_) => return FrameUpdate::AccessLost,
                }

                let was_first = self.first_frame || !cache.valid;
                let dw = (self.desktop_rect.right - self.desktop_rect.left).max(1);
                let dh = (self.desktop_rect.bottom - self.desktop_rect.top).max(1);
                let mut dirty_local = RECT {
                    left: 0,
                    top: 0,
                    right: dw,
                    bottom: dh,
                };
                let mut updated = was_first || info.LastPresentTime != 0;

                if updated && !was_first && info.TotalMetadataBufferSize > 0 {
                    let needed = info.TotalMetadataBufferSize as usize;
                    let mut acc: Option<RECT> = None;
                    let mut have_meta = false;

                    let move_need = needed / size_of::<DXGI_OUTDUPL_MOVE_RECT>().max(1);
                    if self.move_buf.len() < move_need {
                        self.move_buf
                            .resize(move_need, DXGI_OUTDUPL_MOVE_RECT::default());
                    }
                    let mut move_bytes = 0u32;
                    let move_cap =
                        (self.move_buf.len() * size_of::<DXGI_OUTDUPL_MOVE_RECT>()) as u32;
                    if self
                        .dupl
                        .GetFrameMoveRects(move_cap, self.move_buf.as_mut_ptr(), &mut move_bytes)
                        .is_ok()
                    {
                        let count = move_bytes as usize / size_of::<DXGI_OUTDUPL_MOVE_RECT>();
                        for m in &self.move_buf[..count] {
                            acc = Some(union_rect(acc, m.DestinationRect));
                        }
                        let dirty_need = needed / size_of::<RECT>().max(1);
                        if self.dirty_buf.len() < dirty_need {
                            self.dirty_buf.resize(dirty_need, RECT::default());
                        }
                        let mut dirty_bytes = 0u32;
                        let dirty_cap = (self.dirty_buf.len() * size_of::<RECT>()) as u32;
                        if self
                            .dupl
                            .GetFrameDirtyRects(
                                dirty_cap,
                                self.dirty_buf.as_mut_ptr(),
                                &mut dirty_bytes,
                            )
                            .is_ok()
                        {
                            let dcount = dirty_bytes as usize / size_of::<RECT>();
                            for &dr in &self.dirty_buf[..dcount] {
                                let is_self = self_rects_virtual.iter().any(|sr| {
                                    let loc = RECT {
                                        left: sr.left - self.desktop_rect.left,
                                        top: sr.top - self.desktop_rect.top,
                                        right: sr.right - self.desktop_rect.left,
                                        bottom: sr.bottom - self.desktop_rect.top,
                                    };
                                    nearly_equal_rect(dr, loc)
                                });
                                if !is_self {
                                    acc = Some(union_rect(acc, dr));
                                }
                            }
                            have_meta = true;
                        }
                    }

                    if have_meta {
                        match acc {
                            None => updated = false,
                            Some(b) => dirty_local = b,
                        }
                    }
                }

                let mut result = FrameUpdate::Unchanged;
                if updated {
                    if let Some(tex) = res.and_then(|r| r.cast::<ID3D11Texture2D>().ok()) {
                        if cache
                            .update(device, ctx, &tex, dirty_local, was_first)
                            .is_ok()
                        {
                            cache.desktop_rect = Some(self.desktop_rect);
                            cache.monitor = Some(self.monitor);
                            self.first_frame = false;
                            result = FrameUpdate::Updated(RECT {
                                left: dirty_local.left + self.desktop_rect.left,
                                top: dirty_local.top + self.desktop_rect.top,
                                right: dirty_local.right + self.desktop_rect.left,
                                bottom: dirty_local.bottom + self.desktop_rect.top,
                            });
                        }
                    }
                } else {
                    self.first_frame = false;
                }

                let _ = self.dupl.ReleaseFrame();
                result
            }
        }
    }

    // ---------------------------------------------------------------- DirectComposition 表面

    fn create_comp_swap_chain(
        device: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        width: u32,
        height: u32,
    ) -> Result<IDXGISwapChain1> {
        let w = width.clamp(1, UNDERLAY_MAX_DIM);
        let h = height.clamp(1, UNDERLAY_MAX_DIM);
        unsafe {
            let dxgi_device: IDXGIDevice = device.cast()?;
            let factory: IDXGIFactory2 = dxgi_device.GetAdapter()?.GetParent()?;
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: w,
                Height: h,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                Stereo: false.into(),
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
                Flags: 0,
            };
            let sc = factory.CreateSwapChainForComposition(device, &desc, None)?;
            clear_swap_chain(device, ctx, &sc);
            Ok(sc)
        }
    }

    unsafe fn clear_swap_chain(
        device: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        sc: &IDXGISwapChain1,
    ) {
        let clear = [0.0f32; 4];
        for _ in 0..2 {
            if let Ok(bb) = sc.GetBuffer::<ID3D11Texture2D>(0) {
                let mut rtv = None;
                if device
                    .CreateRenderTargetView(&bb, None, Some(&mut rtv))
                    .is_ok()
                {
                    if let Some(r) = rtv {
                        ctx.ClearRenderTargetView(&r, &clear);
                    }
                }
            }
            let _ = sc.Present(0, DXGI_PRESENT(0));
        }
    }

    fn acquire_rtv(device: &ID3D11Device, sc: &IDXGISwapChain1) -> Option<ID3D11RenderTargetView> {
        unsafe {
            let bb: ID3D11Texture2D = sc.GetBuffer(0).ok()?;
            let mut rtv = None;
            device
                .CreateRenderTargetView(&bb, None, Some(&mut rtv))
                .ok()?;
            rtv
        }
    }

    /// 直接挂在目标窗口（`main` 或 `popover`）`HWND` 正下方的合成交换链（`topmost = false`）。
    struct GlassSurface {
        owner: HWND,
        dcomp: IDCompositionDevice,
        target: IDCompositionTarget,
        _visual: IDCompositionVisual,
        swap_chain: IDXGISwapChain1,
        width: u32,
        height: u32,
    }

    impl GlassSurface {
        fn new(
            device: &ID3D11Device,
            ctx: &ID3D11DeviceContext,
            dcomp: &IDCompositionDevice,
            owner: HWND,
            width: u32,
            height: u32,
        ) -> Result<Self> {
            let w = width.clamp(1, UNDERLAY_MAX_DIM);
            let h = height.clamp(1, UNDERLAY_MAX_DIM);
            let swap_chain = create_comp_swap_chain(device, ctx, w, h)?;
            unsafe {
                let target = dcomp.CreateTargetForHwnd(owner, false)?;
                let visual = dcomp.CreateVisual()?;
                visual.SetContent(&swap_chain)?;
                target.SetRoot(&visual)?;
                dcomp.Commit()?;
                Ok(Self {
                    owner,
                    dcomp: dcomp.clone(),
                    target,
                    _visual: visual,
                    swap_chain,
                    width: w,
                    height: h,
                })
            }
        }

        fn ensure_size(&mut self, width: u32, height: u32) -> Result<bool> {
            let w = width.clamp(1, UNDERLAY_MAX_DIM);
            let h = height.clamp(1, UNDERLAY_MAX_DIM);
            if self.width == w && self.height == h {
                return Ok(false);
            }
            unsafe {
                self.swap_chain.ResizeBuffers(
                    2,
                    w,
                    h,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                    DXGI_SWAP_CHAIN_FLAG(0),
                )?;
            }
            self.width = w;
            self.height = h;
            Ok(true)
        }

        fn present(&self) {
            unsafe {
                let _ = self.swap_chain.Present(0, DXGI_PRESENT(0));
            }
        }
    }

    impl Drop for GlassSurface {
        fn drop(&mut self) {
            unsafe {
                let _ = self.target.SetRoot(None);
                let _ = self.dcomp.Commit();
            }
        }
    }

    unsafe extern "system" fn underlay_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_NCHITTEST {
            return LRESULT(HTTRANSPARENT as isize);
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    /// 轻量 `WS_POPUP | WS_EX_NOREDIRECTIONBITMAP` 阴影底层窗：仅绘制外扩 `22px` 柔和投影。
    struct ShadowUnderlay {
        hwnd: HWND,
        dcomp: IDCompositionDevice,
        target: IDCompositionTarget,
        _visual: IDCompositionVisual,
        swap_chain: IDXGISwapChain1,
        rect: RECT,
        width: u32,
        height: u32,
        topmost: bool,
        visible: bool,
        excluded: bool,
        last_key: Option<(u32, u32, u32, bool, u32)>,
    }

    impl ShadowUnderlay {
        #[allow(clippy::too_many_arguments)]
        fn new(
            device: &ID3D11Device,
            ctx: &ID3D11DeviceContext,
            dcomp: &IDCompositionDevice,
            rect: RECT,
            topmost: bool,
            excluded: bool,
            logger: &AppLogger,
            wda_warned: &mut bool,
        ) -> Result<Self> {
            unsafe {
                let hinst = GetModuleHandleW(None)?;
                REGISTER_CLASS.call_once(|| {
                    let wc = WNDCLASSEXW {
                        cbSize: size_of::<WNDCLASSEXW>() as u32,
                        lpfnWndProc: Some(underlay_wnd_proc),
                        hInstance: hinst.into(),
                        lpszClassName: UNDERLAY_CLASS,
                        ..Default::default()
                    };
                    let _ = RegisterClassExW(&wc);
                });
                let w = ((rect.right - rect.left).max(1) as u32).min(UNDERLAY_MAX_DIM);
                let h = ((rect.bottom - rect.top).max(1) as u32).min(UNDERLAY_MAX_DIM);
                let mut ex = WS_EX_NOREDIRECTIONBITMAP
                    | WS_EX_TRANSPARENT
                    | WS_EX_NOACTIVATE
                    | WS_EX_TOOLWINDOW;
                if topmost {
                    ex |= WS_EX_TOPMOST;
                }
                let hwnd = CreateWindowExW(
                    ex,
                    UNDERLAY_CLASS,
                    w!(""),
                    WS_POPUP,
                    rect.left,
                    rect.top,
                    w as i32,
                    h as i32,
                    None,
                    None,
                    Some(hinst.into()),
                    None,
                )?;
                let swap_chain = match create_comp_swap_chain(device, ctx, w, h) {
                    Ok(sc) => sc,
                    Err(e) => {
                        let _ = DestroyWindow(hwnd);
                        return Err(e);
                    }
                };
                let target = match dcomp.CreateTargetForHwnd(hwnd, true) {
                    Ok(t) => t,
                    Err(e) => {
                        let _ = DestroyWindow(hwnd);
                        return Err(e);
                    }
                };
                let visual = match dcomp.CreateVisual() {
                    Ok(v) => v,
                    Err(e) => {
                        let _ = DestroyWindow(hwnd);
                        return Err(e);
                    }
                };
                if let Err(e) = visual
                    .SetContent(&swap_chain)
                    .and_then(|_| target.SetRoot(&visual))
                    .and_then(|_| dcomp.Commit())
                {
                    let _ = target.SetRoot(None);
                    let _ = dcomp.Commit();
                    let _ = DestroyWindow(hwnd);
                    return Err(e);
                }
                // 在 DComp 目标绑定并提交后再写入采集排除属性，且仍早于首次 ShowWindow。
                if excluded {
                    apply_exclusion_logged(hwnd, true, "shadow-init", logger, wda_warned);
                }
                Ok(Self {
                    hwnd,
                    dcomp: dcomp.clone(),
                    target,
                    _visual: visual,
                    swap_chain,
                    rect: RECT {
                        left: rect.left,
                        top: rect.top,
                        right: rect.left + w as i32,
                        bottom: rect.top + h as i32,
                    },
                    width: w,
                    height: h,
                    topmost,
                    visible: false,
                    excluded,
                    last_key: None,
                })
            }
        }

        fn set_excluded(
            &mut self,
            excluded: bool,
            logger: &AppLogger,
            wda_warned: &mut bool,
        ) -> bool {
            let newly_excluded = !self.excluded && excluded;
            if self.excluded != excluded {
                apply_exclusion_logged(self.hwnd, excluded, "shadow-toggle", logger, wda_warned);
                self.excluded = excluded;
            }
            newly_excluded
        }

        fn show(&mut self, logger: &AppLogger, wda_warned: &mut bool) -> bool {
            if !self.visible {
                unsafe {
                    let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                }
                if self.excluded {
                    // 隐藏/新建的 WS_EX_NOREDIRECTIONBITMAP 窗口在首次显示后复设一次排除属性，
                    // 确保 DWM 合成树将当前可见节点同步为 WDA_EXCLUDEFROMCAPTURE。
                    apply_exclusion_logged(self.hwnd, true, "shadow-show", logger, wda_warned);
                }
                self.visible = true;
                true
            } else {
                false
            }
        }

        fn hide(&mut self) {
            if self.visible {
                unsafe {
                    let _ = ShowWindow(self.hwnd, SW_HIDE);
                }
                self.visible = false;
            }
        }

        fn set_topmost_band(&mut self, topmost: bool) {
            if self.topmost == topmost {
                return;
            }
            self.topmost = topmost;
            let band = if topmost {
                HWND_TOPMOST
            } else {
                HWND_NOTOPMOST
            };
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(band),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOSENDCHANGING,
                );
            }
        }

        fn anchor_below(&mut self, owner: HWND, topmost: bool) {
            self.set_topmost_band(topmost);
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(owner),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOSENDCHANGING,
                );
            }
        }

        fn ensure_behind(&mut self, owner: HWND, topmost: bool) {
            if self.topmost != topmost {
                self.anchor_below(owner, topmost);
                return;
            }
            unsafe {
                let mut cur = GetWindow(owner, GW_HWNDNEXT).unwrap_or_default();
                for _ in 0..16 {
                    if cur.0.is_null() {
                        break;
                    }
                    if cur == self.hwnd {
                        return;
                    }
                    if IsWindowVisible(cur).as_bool() {
                        let mut r = RECT::default();
                        if GetClientRect(cur, &mut r).is_ok()
                            && (r.right - r.left) > 1
                            && (r.bottom - r.top) > 1
                        {
                            self.anchor_below(owner, topmost);
                            return;
                        }
                    }
                    cur = GetWindow(cur, GW_HWNDNEXT).unwrap_or_default();
                }
                self.anchor_below(owner, topmost);
            }
        }

        fn set_bounds(&mut self, rect: RECT, owner: HWND, topmost: bool) -> Result<()> {
            self.set_topmost_band(topmost);
            let w = ((rect.right - rect.left).max(1) as u32).min(UNDERLAY_MAX_DIM);
            let h = ((rect.bottom - rect.top).max(1) as u32).min(UNDERLAY_MAX_DIM);
            let next = RECT {
                left: rect.left,
                top: rect.top,
                right: rect.left + w as i32,
                bottom: rect.top + h as i32,
            };
            if next != self.rect {
                unsafe {
                    let _ = SetWindowPos(
                        self.hwnd,
                        Some(owner),
                        next.left,
                        next.top,
                        w as i32,
                        h as i32,
                        SWP_NOACTIVATE | SWP_NOSENDCHANGING,
                    );
                }
                self.rect = next;
            }
            if w != self.width || h != self.height {
                unsafe {
                    self.swap_chain.ResizeBuffers(
                        2,
                        w,
                        h,
                        DXGI_FORMAT_B8G8R8A8_UNORM,
                        DXGI_SWAP_CHAIN_FLAG(0),
                    )?;
                }
                self.width = w;
                self.height = h;
                self.last_key = None;
            }
            Ok(())
        }
    }

    impl Drop for ShadowUnderlay {
        fn drop(&mut self) {
            unsafe {
                let _ = self.target.SetRoot(None);
                let _ = self.dcomp.Commit();
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }

    // ---------------------------------------------------------------- D3D11 渲染器

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct GlassCBuffer {
        surface: [f32; 4],
        glass: [f32; 4],
        optics: [f32; 4],
        blur_pass: [f32; 4],
        valid_uv: [f32; 4],
        tint: [f32; 4],
        style: [f32; 4],
        misc: [f32; 4],
    }

    struct Target2D {
        _tex: ID3D11Texture2D,
        rtv: ID3D11RenderTargetView,
        srv: ID3D11ShaderResourceView,
        w: u32,
        h: u32,
    }

    impl Target2D {
        fn new(device: &ID3D11Device, w: u32, h: u32) -> Result<Self> {
            let w = w.max(1);
            let h = h.max(1);
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
                ..Default::default()
            };
            unsafe {
                let mut tex = None;
                device.CreateTexture2D(&desc, None, Some(&mut tex))?;
                let tex = tex.unwrap();
                let mut rtv = None;
                device.CreateRenderTargetView(&tex, None, Some(&mut rtv))?;
                let mut srv = None;
                device.CreateShaderResourceView(&tex, None, Some(&mut srv))?;
                Ok(Self {
                    _tex: tex,
                    rtv: rtv.unwrap(),
                    srv: srv.unwrap(),
                    w,
                    h,
                })
            }
        }
    }

    #[derive(Default)]
    struct ScratchTargets {
        region_tex: Option<ID3D11Texture2D>,
        region_srv: Option<ID3D11ShaderResourceView>,
        region_w: u32,
        region_h: u32,
        half_a: Option<Target2D>,
        half_b: Option<Target2D>,
        qtr_a: Option<Target2D>,
        qtr_b: Option<Target2D>,
    }

    impl ScratchTargets {
        fn ensure(&mut self, device: &ID3D11Device, rw: u32, rh: u32) -> Result<()> {
            let rw = rw.max(1);
            let rh = rh.max(1);
            if self.region_tex.is_some() && self.region_w == rw && self.region_h == rh {
                return Ok(());
            }
            let desc = D3D11_TEXTURE2D_DESC {
                Width: rw,
                Height: rh,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                ..Default::default()
            };
            unsafe {
                let mut tex = None;
                device.CreateTexture2D(&desc, None, Some(&mut tex))?;
                let tex = tex.unwrap();
                let mut srv = None;
                device.CreateShaderResourceView(&tex, None, Some(&mut srv))?;
                self.region_tex = Some(tex);
                self.region_srv = srv;
            }
            let hw = rw.div_ceil(2);
            let hh = rh.div_ceil(2);
            let qw = hw.div_ceil(2);
            let qh = hh.div_ceil(2);
            self.half_a = Some(Target2D::new(device, hw, hh)?);
            self.half_b = Some(Target2D::new(device, hw, hh)?);
            self.qtr_a = Some(Target2D::new(device, qw, qh)?);
            self.qtr_b = Some(Target2D::new(device, qw, qh)?);
            self.region_w = rw;
            self.region_h = rh;
            Ok(())
        }
    }

    struct GlassRenderer {
        vs: ID3D11VertexShader,
        ps_blur: ID3D11PixelShader,
        ps_lens: ID3D11PixelShader,
        ps_clear: ID3D11PixelShader,
        ps_shadow: ID3D11PixelShader,
        sampler: ID3D11SamplerState,
        cb: ID3D11Buffer,
    }

    impl GlassRenderer {
        fn new(device: &ID3D11Device) -> Result<Self> {
            unsafe {
                let vs_blob = compile_shader(s!("VSMain"), s!("vs_5_0"))?;
                let blur_blob = compile_shader(s!("PSBlur"), s!("ps_5_0"))?;
                let lens_blob = compile_shader(s!("PSLens"), s!("ps_5_0"))?;
                let clear_blob = compile_shader(s!("PSClear"), s!("ps_5_0"))?;
                let shadow_blob = compile_shader(s!("PSShadow"), s!("ps_5_0"))?;

                let mut vs = None;
                device.CreateVertexShader(blob_bytes(&vs_blob), None, Some(&mut vs))?;
                let mut ps_blur = None;
                device.CreatePixelShader(blob_bytes(&blur_blob), None, Some(&mut ps_blur))?;
                let mut ps_lens = None;
                device.CreatePixelShader(blob_bytes(&lens_blob), None, Some(&mut ps_lens))?;
                let mut ps_clear = None;
                device.CreatePixelShader(blob_bytes(&clear_blob), None, Some(&mut ps_clear))?;
                let mut ps_shadow = None;
                device.CreatePixelShader(blob_bytes(&shadow_blob), None, Some(&mut ps_shadow))?;

                let samp_desc = D3D11_SAMPLER_DESC {
                    Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                    AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                    ComparisonFunc: D3D11_COMPARISON_NEVER,
                    MaxLOD: f32::MAX,
                    ..Default::default()
                };
                let mut sampler = None;
                device.CreateSamplerState(&samp_desc, Some(&mut sampler))?;

                let cb_desc = D3D11_BUFFER_DESC {
                    ByteWidth: size_of::<GlassCBuffer>() as u32,
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                    ..Default::default()
                };
                let mut cb = None;
                device.CreateBuffer(&cb_desc, None, Some(&mut cb))?;

                Ok(Self {
                    vs: vs.unwrap(),
                    ps_blur: ps_blur.unwrap(),
                    ps_lens: ps_lens.unwrap(),
                    ps_clear: ps_clear.unwrap(),
                    ps_shadow: ps_shadow.unwrap(),
                    sampler: sampler.unwrap(),
                    cb: cb.unwrap(),
                })
            }
        }

        #[allow(clippy::too_many_arguments)]
        fn build_cbuffer(
            surface_w: f32,
            surface_h: f32,
            origin_x: f32,
            origin_y: f32,
            gw: f32,
            gh: f32,
            dpi: f32,
            radius: f32,
            shadow_pad: f32,
            valid_uv: [f32; 4],
            tint_rgb: (u8, u8, u8),
            is_dark: bool,
            opacity: f32,
        ) -> GlassCBuffer {
            let opt = compute_optical_params(is_dark, opacity);
            let half_min = gw.min(gh) * 0.5;
            let bezel = if radius <= 0.5 {
                0.0
            } else {
                (BEZEL_CSS * dpi).min(half_min * 0.45)
            };
            let margin = (BLUR_MARGIN_CSS * dpi).round();
            GlassCBuffer {
                surface: [surface_w, surface_h, origin_x, origin_y],
                glass: [gw, gh, radius, bezel],
                optics: [
                    margin,
                    bezel * opt.bend_factor,
                    opt.aberration,
                    opt.saturation,
                ],
                blur_pass: [0.0; 4],
                valid_uv,
                tint: [
                    tint_rgb.0 as f32 / 255.0,
                    tint_rgb.1 as f32 / 255.0,
                    tint_rgb.2 as f32 / 255.0,
                    opt.base_tint,
                ],
                style: [
                    if is_dark { 1.0 } else { 0.0 },
                    opt.highlight,
                    if shadow_pad > 0.5 {
                        opt.shadow_strength
                    } else {
                        0.0
                    },
                    shadow_pad,
                ],
                misc: [dpi, opt.center_frost, opt.adaptive_scale, opt.opacity_t],
            }
        }

        unsafe fn bind_common(&self, ctx: &ID3D11DeviceContext) {
            ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.IASetInputLayout(None);
            ctx.VSSetShader(&self.vs, None);
            ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            ctx.PSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            ctx.OMSetBlendState(None, None, 0xFFFF_FFFF);
        }

        #[allow(clippy::too_many_arguments)]
        fn render_lens(
            &self,
            scratch: &mut ScratchTargets,
            device: &ID3D11Device,
            ctx: &ID3D11DeviceContext,
            desktop_tex: &ID3D11Texture2D,
            desktop_rect: RECT,
            win_rect: RECT,
            client_rect: RECT,
            out_rtv: &ID3D11RenderTargetView,
            dpi: f32,
            radius: f32,
            tint_rgb: (u8, u8, u8),
            is_dark: bool,
            opacity: f32,
        ) -> Result<bool> {
            let region = region_for_glass(client_rect, dpi);
            let rw = (region.right - region.left).max(1) as u32;
            let rh = (region.bottom - region.top).max(1) as u32;
            let Some((src_box, dst_x, dst_y, valid_uv)) = compute_region_copy(region, desktop_rect)
            else {
                return Ok(false);
            };
            scratch.ensure(device, rw, rh)?;
            let region_tex = scratch.region_tex.as_ref().unwrap();
            let region_srv = scratch.region_srv.as_ref().unwrap();
            let half_a = scratch.half_a.as_ref().unwrap();
            let half_b = scratch.half_b.as_ref().unwrap();
            let qtr_a = scratch.qtr_a.as_ref().unwrap();
            let qtr_b = scratch.qtr_b.as_ref().unwrap();

            let sw = (win_rect.right - win_rect.left).max(1) as f32;
            let sh = (win_rect.bottom - win_rect.top).max(1) as f32;
            let gw = (client_rect.right - client_rect.left).max(1) as f32;
            let gh = (client_rect.bottom - client_rect.top).max(1) as f32;
            let ox = (client_rect.left - win_rect.left) as f32;
            let oy = (client_rect.top - win_rect.top) as f32;

            let mut params = Self::build_cbuffer(
                sw, sh, ox, oy, gw, gh, dpi, radius, 0.0, valid_uv, tint_rgb, is_dark, opacity,
            );
            let clear_srvs: [Option<ID3D11ShaderResourceView>; 3] = [None, None, None];
            let need_blur = params.misc[1] > 0.001 || params.misc[2] > 0.001;

            unsafe {
                ctx.CopySubresourceRegion(
                    region_tex,
                    0,
                    dst_x,
                    dst_y,
                    0,
                    desktop_tex,
                    0,
                    Some(&src_box),
                );
                self.bind_common(ctx);

                let set_vp = |w: u32, h: u32| {
                    let vp = D3D11_VIEWPORT {
                        TopLeftX: 0.0,
                        TopLeftY: 0.0,
                        Width: w as f32,
                        Height: h as f32,
                        MinDepth: 0.0,
                        MaxDepth: 1.0,
                    };
                    ctx.RSSetViewports(Some(&[vp]));
                };

                if need_blur {
                    ctx.PSSetShader(&self.ps_blur, None);
                    let half_spread = 1.15 * dpi;
                    params.blur_pass = [
                        half_spread / rw as f32,
                        0.0,
                        half_a.w as f32,
                        half_a.h as f32,
                    ];
                    ctx.UpdateSubresource(
                        &self.cb,
                        0,
                        None,
                        (&params as *const GlassCBuffer).cast(),
                        0,
                        0,
                    );
                    ctx.OMSetRenderTargets(Some(&[Some(half_a.rtv.clone())]), None);
                    set_vp(half_a.w, half_a.h);
                    ctx.PSSetShaderResources(0, Some(&[Some(region_srv.clone())]));
                    ctx.Draw(3, 0);
                    ctx.PSSetShaderResources(0, Some(&clear_srvs[..1]));

                    params.blur_pass = [
                        0.0,
                        half_spread / rh as f32,
                        half_b.w as f32,
                        half_b.h as f32,
                    ];
                    ctx.UpdateSubresource(
                        &self.cb,
                        0,
                        None,
                        (&params as *const GlassCBuffer).cast(),
                        0,
                        0,
                    );
                    ctx.OMSetRenderTargets(Some(&[Some(half_b.rtv.clone())]), None);
                    ctx.PSSetShaderResources(0, Some(&[Some(half_a.srv.clone())]));
                    ctx.Draw(3, 0);
                    ctx.PSSetShaderResources(0, Some(&clear_srvs[..1]));

                    let qtr_spread = 1.55 * dpi;
                    params.blur_pass = [
                        qtr_spread / half_b.w as f32,
                        0.0,
                        qtr_a.w as f32,
                        qtr_a.h as f32,
                    ];
                    ctx.UpdateSubresource(
                        &self.cb,
                        0,
                        None,
                        (&params as *const GlassCBuffer).cast(),
                        0,
                        0,
                    );
                    ctx.OMSetRenderTargets(Some(&[Some(qtr_a.rtv.clone())]), None);
                    set_vp(qtr_a.w, qtr_a.h);
                    ctx.PSSetShaderResources(0, Some(&[Some(half_b.srv.clone())]));
                    ctx.Draw(3, 0);
                    ctx.PSSetShaderResources(0, Some(&clear_srvs[..1]));

                    params.blur_pass = [
                        0.0,
                        qtr_spread / half_b.h as f32,
                        qtr_b.w as f32,
                        qtr_b.h as f32,
                    ];
                    ctx.UpdateSubresource(
                        &self.cb,
                        0,
                        None,
                        (&params as *const GlassCBuffer).cast(),
                        0,
                        0,
                    );
                    ctx.OMSetRenderTargets(Some(&[Some(qtr_b.rtv.clone())]), None);
                    ctx.PSSetShaderResources(0, Some(&[Some(qtr_a.srv.clone())]));
                    ctx.Draw(3, 0);
                    ctx.PSSetShaderResources(0, Some(&clear_srvs[..1]));
                }

                ctx.UpdateSubresource(
                    &self.cb,
                    0,
                    None,
                    (&params as *const GlassCBuffer).cast(),
                    0,
                    0,
                );
                ctx.OMSetRenderTargets(Some(&[Some(out_rtv.clone())]), None);
                set_vp(sw as u32, sh as u32);
                ctx.PSSetShader(&self.ps_lens, None);
                ctx.PSSetShaderResources(
                    0,
                    Some(&[
                        Some(region_srv.clone()),
                        Some(if need_blur {
                            half_b.srv.clone()
                        } else {
                            region_srv.clone()
                        }),
                        Some(if need_blur {
                            qtr_b.srv.clone()
                        } else {
                            region_srv.clone()
                        }),
                    ]),
                );
                ctx.Draw(3, 0);
                ctx.PSSetShaderResources(0, Some(&clear_srvs));
                ctx.OMSetRenderTargets(None, None);
            }
            Ok(true)
        }

        #[allow(clippy::too_many_arguments)]
        fn render_clear(
            &self,
            ctx: &ID3D11DeviceContext,
            win_rect: RECT,
            client_rect: RECT,
            out_rtv: &ID3D11RenderTargetView,
            dpi: f32,
            radius: f32,
            tint_rgb: (u8, u8, u8),
            is_dark: bool,
            opacity: f32,
        ) {
            let sw = (win_rect.right - win_rect.left).max(1) as f32;
            let sh = (win_rect.bottom - win_rect.top).max(1) as f32;
            let gw = (client_rect.right - client_rect.left).max(1) as f32;
            let gh = (client_rect.bottom - client_rect.top).max(1) as f32;
            let ox = (client_rect.left - win_rect.left) as f32;
            let oy = (client_rect.top - win_rect.top) as f32;
            let params = Self::build_cbuffer(
                sw,
                sh,
                ox,
                oy,
                gw,
                gh,
                dpi,
                radius,
                0.0,
                [0.0, 0.0, 1.0, 1.0],
                tint_rgb,
                is_dark,
                opacity,
            );
            unsafe {
                self.bind_common(ctx);
                ctx.UpdateSubresource(
                    &self.cb,
                    0,
                    None,
                    (&params as *const GlassCBuffer).cast(),
                    0,
                    0,
                );
                ctx.OMSetRenderTargets(Some(&[Some(out_rtv.clone())]), None);
                let vp = D3D11_VIEWPORT {
                    TopLeftX: 0.0,
                    TopLeftY: 0.0,
                    Width: sw,
                    Height: sh,
                    MinDepth: 0.0,
                    MaxDepth: 1.0,
                };
                ctx.RSSetViewports(Some(&[vp]));
                ctx.PSSetShader(&self.ps_clear, None);
                ctx.Draw(3, 0);
                ctx.OMSetRenderTargets(None, None);
            }
        }

        #[allow(clippy::too_many_arguments)]
        fn render_shadow(
            &self,
            ctx: &ID3D11DeviceContext,
            uw: u32,
            uh: u32,
            gw: f32,
            gh: f32,
            dpi: f32,
            radius: f32,
            shadow_pad: f32,
            is_dark: bool,
            opacity: f32,
            out_rtv: &ID3D11RenderTargetView,
        ) {
            let params = Self::build_cbuffer(
                uw as f32,
                uh as f32,
                shadow_pad,
                shadow_pad,
                gw,
                gh,
                dpi,
                radius,
                shadow_pad,
                [0.0, 0.0, 1.0, 1.0],
                (0, 0, 0),
                is_dark,
                opacity,
            );
            unsafe {
                self.bind_common(ctx);
                ctx.UpdateSubresource(
                    &self.cb,
                    0,
                    None,
                    (&params as *const GlassCBuffer).cast(),
                    0,
                    0,
                );
                ctx.OMSetRenderTargets(Some(&[Some(out_rtv.clone())]), None);
                let vp = D3D11_VIEWPORT {
                    TopLeftX: 0.0,
                    TopLeftY: 0.0,
                    Width: uw as f32,
                    Height: uh as f32,
                    MinDepth: 0.0,
                    MaxDepth: 1.0,
                };
                ctx.RSSetViewports(Some(&[vp]));
                ctx.PSSetShader(&self.ps_shadow, None);
                ctx.Draw(3, 0);
                ctx.OMSetRenderTargets(None, None);
            }
        }
    }

    unsafe fn compile_shader(entry: PCSTR, target: PCSTR) -> Result<ID3DBlob> {
        let mut blob: Option<ID3DBlob> = None;
        let mut errors: Option<ID3DBlob> = None;
        let res = D3DCompile(
            SHADER_SOURCE.as_ptr().cast(),
            SHADER_SOURCE.len(),
            None,
            None,
            None,
            entry,
            target,
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut blob,
            Some(&mut errors),
        );
        if let Err(err) = res {
            if let Some(eb) = errors {
                let msg = String::from_utf8_lossy(blob_bytes(&eb));
                return Err(windows::core::Error::new(err.code(), msg.trim()));
            }
            return Err(err);
        }
        blob.ok_or_else(|| windows::core::Error::from(DXGI_ERROR_UNSUPPORTED))
    }

    unsafe fn blob_bytes(blob: &ID3DBlob) -> &[u8] {
        std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize())
    }

    // ---------------------------------------------------------------- 共享双槽引擎

    #[derive(Clone, Copy, PartialEq)]
    struct RenderKey {
        win_rect: RECT,
        client_rect: RECT,
        dpi_q: u32,
        maximized: bool,
        tint_rgb: (u8, u8, u8),
        is_dark: bool,
        opacity_q: u32,
        used_refract: bool,
    }

    struct SlotState {
        surface: GlassSurface,
        shadow: Option<ShadowUnderlay>,
        scratch: ScratchTargets,
        was_visible: bool,
        last_geom: Option<WindowGeom>,
        last_key: Option<RenderKey>,
    }

    impl SlotState {
        #[allow(clippy::too_many_arguments)]
        fn new(
            device: &ID3D11Device,
            ctx: &ID3D11DeviceContext,
            dcomp: &IDCompositionDevice,
            owner: HWND,
            geom: WindowGeom,
            excluded: bool,
            logger: &AppLogger,
            wda_warned: &mut bool,
        ) -> Result<Self> {
            let sw = (geom.win_rect.right - geom.win_rect.left).max(1) as u32;
            let sh = (geom.win_rect.bottom - geom.win_rect.top).max(1) as u32;
            let surface = GlassSurface::new(device, ctx, dcomp, owner, sw, sh)?;
            let (u_rect, _) = compute_underlay_rect(geom.client_rect, geom.dpi(), geom.maximized);
            let shadow = ShadowUnderlay::new(
                device,
                ctx,
                dcomp,
                u_rect,
                geom.topmost,
                excluded,
                logger,
                wda_warned,
            )
            .ok();
            Ok(Self {
                surface,
                shadow,
                scratch: ScratchTargets::default(),
                was_visible: false,
                last_geom: None,
                last_key: None,
            })
        }

        fn hide(&mut self) {
            if let Some(ref mut sh) = self.shadow {
                sh.hide();
            }
        }

        fn shadow_rect(&self) -> Option<RECT> {
            self.shadow.as_ref().filter(|s| s.visible).map(|s| s.rect)
        }
    }

    struct GlassEngine {
        device: ID3D11Device,
        ctx: ID3D11DeviceContext,
        dcomp: IDCompositionDevice,
        renderer: GlassRenderer,
        output: Option<OutputInfo>,
        capture: Option<DesktopCapture>,
        cache: DesktopCache,
        capture_ready_at: Instant,
        capture_retry_at: Instant,
        capture_retry_count: u32,
        was_want_refract: bool,
        wda_warned: bool,
        slots: [Option<SlotState>; 2],
        last_z_check: Instant,
        last_active: Instant,
        last_bg_sample: Instant,
    }

    impl GlassEngine {
        fn new(target_monitor: HMONITOR) -> Result<Self> {
            let (device, ctx, output) = create_d3d_device(target_monitor)?;
            let dxgi: IDXGIDevice = device.cast()?;
            let dcomp: IDCompositionDevice = unsafe { DCompositionCreateDevice(&dxgi)? };
            let renderer = GlassRenderer::new(&device)?;
            let now = Instant::now();
            Ok(Self {
                device,
                ctx,
                dcomp,
                renderer,
                output,
                capture: None,
                cache: DesktopCache::default(),
                capture_ready_at: now,
                capture_retry_at: now,
                capture_retry_count: 0,
                was_want_refract: false,
                wda_warned: false,
                slots: [None, None],
                last_z_check: now,
                last_active: now,
                last_bg_sample: now - IDLE_BG_REFRESH_INTERVAL,
            })
        }

        fn adapter_monitor(&self) -> HMONITOR {
            self.output
                .as_ref()
                .map(|o| o.monitor)
                .unwrap_or(HMONITOR(std::ptr::null_mut()))
        }

        fn stop_capture(&mut self) {
            self.capture = None;
            self.cache.clear();
            self.capture_retry_count = 0;
        }

        /// 返回 `Some(wait_ms)` 表示保持折射循环（`wait_ms > 0` 时用可中断消息等待节流），
        /// 返回 `None` 表示当前无需轮询，主循环应严格阻塞在 `GetMessageW`。
        fn step(
            &mut self,
            appearance: GlassAppearance,
            targets: [isize; 2],
            geoms: [Option<WindowGeom>; 2],
            force_z: bool,
            logger: &AppLogger,
        ) -> Option<u32> {
            let want_refract = !appearance.allow_capture && can_use_dxgi() && self.output.is_some();
            let exclude_shadow = !appearance.allow_capture;
            let now = Instant::now();
            let mut any_visible = false;
            let mut any_geom_changed = false;
            let mut any_needs_render = false;
            let mut need_capture_settle = !self.was_want_refract && want_refract;
            self.was_want_refract = want_refract;

            // 1. 同步两个槽位的可见性、几何、ShadowUnderlay 与排除标志。
            for slot in GlassSlot::ALL {
                let idx = slot.index();
                let raw = targets[idx];
                let Some(geom) = geoms[idx] else {
                    self.slots[idx] = None;
                    continue;
                };
                if raw == 0
                    || !geom.visible
                    || (geom.client_rect.right - geom.client_rect.left) <= 1
                    || (geom.client_rect.bottom - geom.client_rect.top) <= 1
                {
                    if let Some(ref mut st) = self.slots[idx] {
                        if st.set_excluded_and_hide(exclude_shadow, logger, &mut self.wda_warned) {
                            need_capture_settle = true;
                        }
                    }
                    continue;
                }
                any_visible = true;
                let owner = HWND(raw as *mut c_void);
                let recreate = match self.slots[idx] {
                    None => true,
                    Some(ref st) => st.surface.owner != owner,
                };
                if recreate {
                    self.slots[idx] = None;
                    match SlotState::new(
                        &self.device,
                        &self.ctx,
                        &self.dcomp,
                        owner,
                        geom,
                        exclude_shadow,
                        logger,
                        &mut self.wda_warned,
                    ) {
                        Ok(st) => {
                            self.slots[idx] = Some(st);
                            any_geom_changed = true;
                            need_capture_settle = true;
                        }
                        Err(e) => {
                            logger.log("GLASS", &format!("GlassSurface init failed: {e}"));
                            continue;
                        }
                    }
                }
                let Some(ref mut st) = self.slots[idx] else {
                    continue;
                };
                if !st.was_visible {
                    st.was_visible = true;
                    need_capture_settle = true;
                }
                if let Some(ref mut sh) = st.shadow {
                    if sh.set_excluded(exclude_shadow, logger, &mut self.wda_warned) {
                        need_capture_settle = true;
                    }
                }
                let g_changed = st.last_geom != Some(geom);
                if g_changed {
                    let sw = (geom.win_rect.right - geom.win_rect.left).max(1) as u32;
                    let sh_px = (geom.win_rect.bottom - geom.win_rect.top).max(1) as u32;
                    if st.surface.ensure_size(sw, sh_px).is_err() {
                        self.slots[idx] = None;
                        continue;
                    }
                    st.last_geom = Some(geom);
                    any_geom_changed = true;
                }

                let eff_op = effective_slot_opacity(slot, appearance.opacity);
                let opt = compute_optical_params(appearance.is_dark, eff_op);
                let dpi = geom.dpi();
                let radius = if geom.maximized {
                    0.0
                } else {
                    CORNER_RADIUS_CSS * dpi
                };
                let (u_rect, pad) = compute_underlay_rect(geom.client_rect, dpi, geom.maximized);
                if let Some(ref mut sh) = st.shadow {
                    if pad > 0 {
                        if sh.set_bounds(u_rect, owner, geom.topmost).is_ok() {
                            let gw = (geom.client_rect.right - geom.client_rect.left).max(1) as u32;
                            let gh = (geom.client_rect.bottom - geom.client_rect.top).max(1) as u32;
                            let sk = (
                                gw,
                                gh,
                                geom.dpi_q,
                                geom.maximized,
                                (opt.shadow_strength * 1000.0).round() as u32,
                            );
                            if sh.last_key != Some(sk) {
                                if let Some(rtv) = acquire_rtv(&self.device, &sh.swap_chain) {
                                    self.renderer.render_shadow(
                                        &self.ctx,
                                        sh.width,
                                        sh.height,
                                        gw as f32,
                                        gh as f32,
                                        dpi,
                                        radius,
                                        pad as f32,
                                        appearance.is_dark,
                                        eff_op,
                                        &rtv,
                                    );
                                    drop(rtv);
                                    unsafe {
                                        let _ = sh.swap_chain.Present(0, DXGI_PRESENT(0));
                                    }
                                    sh.last_key = Some(sk);
                                }
                            }
                            if !sh.visible {
                                sh.anchor_below(owner, geom.topmost);
                                if sh.show(logger, &mut self.wda_warned) {
                                    need_capture_settle = true;
                                }
                            } else if force_z
                                || g_changed
                                || now.duration_since(self.last_z_check) >= ZORDER_CHECK_INTERVAL
                            {
                                sh.ensure_behind(owner, geom.topmost);
                            }
                        }
                    } else {
                        sh.hide();
                    }
                }

                let preview_key = RenderKey {
                    win_rect: geom.win_rect,
                    client_rect: geom.client_rect,
                    dpi_q: geom.dpi_q,
                    maximized: geom.maximized,
                    tint_rgb: appearance.tint_rgb,
                    is_dark: appearance.is_dark,
                    opacity_q: (eff_op * 1000.0).round() as u32,
                    used_refract: want_refract && self.cache.valid,
                };
                if st.last_key != Some(preview_key) {
                    any_needs_render = true;
                }
            }

            if any_geom_changed {
                self.last_active = now;
                self.last_z_check = now;
            } else if force_z || now.duration_since(self.last_z_check) >= ZORDER_CHECK_INTERVAL {
                self.last_z_check = now;
            }

            // 2. 若不可见或允许截图，立刻释放 DXGI 会话并退回零唤醒 GetMessageW；
            //    若有新槽位/投影显现或刚开启排除，先释放旧 DXGI（保留上一份干净桌面缓存避免闪烁），
            //    等 DWM 完成 WDA_EXCLUDEFROMCAPTURE 提交后再重开 DXGI 并执行首帧全量拷贝，
            //    使浮窗投影与主窗享有完全一致的生命周期，避免脏区过滤锁死瞬态黑框。
            let mut settle_cooldown_ms = 0u32;
            if !any_visible || !want_refract {
                if self.capture.is_some() {
                    self.stop_capture();
                }
            } else {
                if need_capture_settle {
                    self.capture = None;
                    self.capture_retry_count = 0;
                    self.capture_ready_at = self.capture_ready_at.max(now + CAPTURE_SETTLE_DELAY);
                }
                if self.capture.is_none() {
                    if now < self.capture_ready_at {
                        settle_cooldown_ms =
                            ((self.capture_ready_at - now).as_millis() as u32).max(1);
                    } else if now >= self.capture_retry_at {
                        if let Some(ref out) = self.output {
                            match DesktopCapture::open(out, &self.device) {
                                Ok(cap) => {
                                    if !self.cache.matches_output(cap.desktop_rect, cap.monitor) {
                                        self.cache.clear();
                                    }
                                    self.capture = Some(cap);
                                    self.capture_retry_count = 0;
                                }
                                Err(e) => {
                                    self.cache.clear();
                                    if self.capture_retry_count == 0 {
                                        logger.log(
                                            "GLASS",
                                            &format!(
                                                "DXGI DuplicateOutput failed, staying in clear mode: {e}"
                                            ),
                                        );
                                    }
                                    self.capture_retry_count =
                                        self.capture_retry_count.saturating_add(1);
                                    let backoff = match self.capture_retry_count {
                                        1 => 350,
                                        2 => 1000,
                                        _ => 3000,
                                    };
                                    self.capture_retry_at = now + Duration::from_millis(backoff);
                                }
                            }
                        }
                    }
                }
            }

            // 3. 采集最新桌面脏区：拖动/首帧 0ms 非阻塞全速跟随；窗口静止时将高刷背景采集节流至
            // 30 Hz，避免高刷屏全屏动画时每帧 90–165 次重复提交 D3D11 渲染。
            let mut dirty_virtual: Option<RECT> = None;
            let mut used_blocking_wait = false;
            let mut cooldown_ms = settle_cooldown_ms;
            let is_interactive = any_needs_render
                || any_geom_changed
                || now.duration_since(self.last_active) < DRAG_ACTIVE_WINDOW;
            if want_refract && any_visible && self.capture.is_some() {
                let now_cap = Instant::now();
                let need_first = self
                    .capture
                    .as_ref()
                    .map(|c| c.first_frame)
                    .unwrap_or(false)
                    || !self.cache.valid;
                if !need_first
                    && !is_interactive
                    && self.cache.valid
                    && now_cap.saturating_duration_since(self.last_bg_sample)
                        < IDLE_BG_REFRESH_INTERVAL
                {
                    let rem = IDLE_BG_REFRESH_INTERVAL
                        - now_cap.saturating_duration_since(self.last_bg_sample);
                    cooldown_ms = (rem.as_millis() as u32).max(1);
                } else {
                    let mut self_rects = [RECT::default(); 4];
                    let mut n_rects = 0usize;
                    for slot in GlassSlot::ALL {
                        let idx = slot.index();
                        if let (Some(g), Some(ref st)) = (geoms[idx], &self.slots[idx]) {
                            if g.visible {
                                self_rects[n_rects] = g.win_rect;
                                n_rects += 1;
                                if let Some(sr) = st.shadow_rect() {
                                    self_rects[n_rects] = sr;
                                    n_rects += 1;
                                }
                            }
                        }
                    }
                    let timeout_ms = if need_first {
                        used_blocking_wait = true;
                        24
                    } else if is_interactive {
                        0
                    } else {
                        used_blocking_wait = true;
                        IDLE_CAPTURE_TIMEOUT_MS
                    };
                    let upd = self.capture.as_mut().unwrap().acquire_and_update(
                        &self.device,
                        &self.ctx,
                        timeout_ms,
                        &self_rects[..n_rects],
                        &mut self.cache,
                    );
                    match upd {
                        FrameUpdate::Updated(r) => {
                            self.last_bg_sample = Instant::now();
                            dirty_virtual = Some(r);
                        }
                        FrameUpdate::Unchanged => {}
                        FrameUpdate::AccessLost => {
                            self.stop_capture();
                            self.capture_retry_at = Instant::now() + Duration::from_millis(350);
                        }
                    }
                }
            }

            // 4. 渲染每个可见槽位（真折射或允许截图清透态）。
            let cap_rect = self
                .capture
                .as_ref()
                .map(|c| c.desktop_rect)
                .or(self.cache.desktop_rect);
            let cap_mon = self
                .capture
                .as_ref()
                .map(|c| c.monitor)
                .or(self.cache.monitor);
            let mut did_present = false;
            for slot in GlassSlot::ALL {
                let idx = slot.index();
                let (Some(geom), Some(ref mut st)) = (geoms[idx], self.slots[idx].as_mut()) else {
                    continue;
                };
                if !geom.visible
                    || (geom.client_rect.right - geom.client_rect.left) <= 1
                    || (geom.client_rect.bottom - geom.client_rect.top) <= 1
                {
                    continue;
                }
                let dpi = geom.dpi();
                let radius = if geom.maximized {
                    0.0
                } else {
                    CORNER_RADIUS_CSS * dpi
                };
                let eff_op = effective_slot_opacity(slot, appearance.opacity);
                let can_refract_slot = want_refract
                    && self.cache.valid
                    && self.cache.tex.is_some()
                    && cap_rect.is_some()
                    && cap_mon.map(|m| m == geom.monitor()).unwrap_or(false);
                let key = RenderKey {
                    win_rect: geom.win_rect,
                    client_rect: geom.client_rect,
                    dpi_q: geom.dpi_q,
                    maximized: geom.maximized,
                    tint_rgb: appearance.tint_rgb,
                    is_dark: appearance.is_dark,
                    opacity_q: (eff_op * 1000.0).round() as u32,
                    used_refract: can_refract_slot,
                };
                let dirty_hit = can_refract_slot
                    && dirty_virtual
                        .map(|dr| rect_intersects(dr, region_for_glass(geom.client_rect, dpi)))
                        .unwrap_or(false);
                if st.last_key == Some(key) && !dirty_hit {
                    continue;
                }
                let Some(rtv) = acquire_rtv(&self.device, &st.surface.swap_chain) else {
                    continue;
                };
                let mut rendered_refract = false;
                if can_refract_slot {
                    let tex = self.cache.tex.as_ref().unwrap();
                    let drect = cap_rect.unwrap();
                    if let Ok(true) = self.renderer.render_lens(
                        &mut st.scratch,
                        &self.device,
                        &self.ctx,
                        tex,
                        drect,
                        geom.win_rect,
                        geom.client_rect,
                        &rtv,
                        dpi,
                        radius,
                        appearance.tint_rgb,
                        appearance.is_dark,
                        eff_op,
                    ) {
                        rendered_refract = true;
                    }
                }
                if !rendered_refract {
                    self.renderer.render_clear(
                        &self.ctx,
                        geom.win_rect,
                        geom.client_rect,
                        &rtv,
                        dpi,
                        radius,
                        appearance.tint_rgb,
                        appearance.is_dark,
                        eff_op,
                    );
                }
                drop(rtv);
                st.surface.present();
                st.last_key = Some(RenderKey {
                    used_refract: rendered_refract,
                    ..key
                });
                did_present = true;
            }

            if want_refract && any_visible {
                let wait_ms = if cooldown_ms > 0 {
                    cooldown_ms
                } else if did_present && !is_interactive {
                    IDLE_BG_REFRESH_INTERVAL.as_millis() as u32
                } else if !did_present && !used_blocking_wait {
                    if self.capture.is_none() {
                        33
                    } else {
                        4
                    }
                } else {
                    0
                };
                Some(wait_ms)
            } else {
                None
            }
        }
    }

    impl SlotState {
        fn set_excluded_and_hide(
            &mut self,
            excluded: bool,
            logger: &AppLogger,
            wda_warned: &mut bool,
        ) -> bool {
            let newly_excluded = self
                .shadow
                .as_mut()
                .map(|sh| sh.set_excluded(excluded, logger, wda_warned))
                .unwrap_or(false);
            self.was_visible = false;
            self.hide();
            newly_excluded
        }
    }

    impl Drop for GlassEngine {
        fn drop(&mut self) {
            self.stop_capture();
            self.slots = [None, None];
            unsafe {
                let _ = self.dcomp.Commit();
            }
        }
    }

    // ---------------------------------------------------------------- 工作线程主循环

    fn worker_main(
        shared: Arc<Mutex<SharedState>>,
        worker_tid: Arc<AtomicU32>,
        logger: Arc<AppLogger>,
        on_state: EngineStateCallback,
    ) {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let mut msg = MSG::default();
            let _ = PeekMessageW(&mut msg, None, WM_APP, WM_APP, PM_NOREMOVE);
        }
        {
            let st = shared.lock().unwrap_or_else(|e| e.into_inner());
            HOOK_TARGETS[0].store(st.targets[0], Ordering::Release);
            HOOK_TARGETS[1].store(st.targets[1], Ordering::Release);
        }
        let tid = unsafe { GetCurrentThreadId() };
        HOOK_THREAD_ID.store(tid, Ordering::SeqCst);
        worker_tid.store(tid, Ordering::SeqCst);

        let mut engine: Option<GlassEngine> = None;
        let mut hooks: Option<HookGuard> = None;
        let mut failed_until_disable = false;
        let mut reported: Option<(u64, bool)> = None;
        let mut force_z = true;

        loop {
            let (appearance, targets, shutdown) = {
                let st = shared.lock().unwrap_or_else(|e| e.into_inner());
                (st.appearance, st.targets, st.shutdown)
            };
            if shutdown {
                break;
            }
            if targets[0] != 0
                && !unsafe { IsWindow(Some(HWND(targets[0] as *mut c_void))) }.as_bool()
            {
                break;
            }

            let mut poll_wait_ms: Option<u32> = None;
            if !appearance.enabled {
                engine = None;
                hooks = None;
                failed_until_disable = false;
                reported = None;
            } else if !failed_until_disable {
                if hooks.is_none() {
                    hooks = Some(HookGuard::install());
                }
                let geoms = [
                    query_window(HWND(targets[0] as *mut c_void)),
                    query_window(HWND(targets[1] as *mut c_void)),
                ];
                let primary_mon = geoms[0]
                    .filter(|g| g.visible)
                    .or(geoms[1].filter(|g| g.visible))
                    .or(geoms[0])
                    .map(WindowGeom::monitor)
                    .unwrap_or(HMONITOR(std::ptr::null_mut()));

                let need_rebuild = match engine {
                    None => geoms[0].is_some() || geoms[1].is_some(),
                    Some(ref eng) => {
                        !appearance.allow_capture
                            && !primary_mon.0.is_null()
                            && eng.adapter_monitor() != primary_mon
                            && eng.output.is_some()
                    }
                };
                if need_rebuild {
                    engine = None;
                    match GlassEngine::new(primary_mon) {
                        Ok(eng) => {
                            engine = Some(eng);
                            force_z = true;
                            if reported != Some((appearance.epoch, true)) {
                                reported = Some((appearance.epoch, true));
                                on_state(appearance.epoch, true);
                            }
                        }
                        Err(e) => {
                            logger.log("GLASS", &format!("D3D11/DComp init failed: {e}"));
                            failed_until_disable = true;
                            if reported != Some((appearance.epoch, false)) {
                                reported = Some((appearance.epoch, false));
                                on_state(appearance.epoch, false);
                            }
                        }
                    }
                }
                if let Some(ref mut eng) = engine {
                    if reported != Some((appearance.epoch, true)) {
                        reported = Some((appearance.epoch, true));
                        on_state(appearance.epoch, true);
                    }
                    poll_wait_ms = eng.step(appearance, targets, geoms, force_z, &logger);
                    force_z = false;
                }
            }

            if let Some(wait_ms) = poll_wait_ms {
                unsafe {
                    if wait_ms > 0 {
                        let _ = MsgWaitForMultipleObjectsEx(
                            None,
                            wait_ms,
                            QS_ALLINPUT,
                            MWMO_INPUTAVAILABLE,
                        );
                    }
                    let mut msg = MSG::default();
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        if msg.message == WM_APP_SYNC {
                            force_z = true;
                        } else {
                            let _ = TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                    }
                }
            } else {
                // 纯色 / 允许截图 / 全隐藏态：严格阻塞在 GetMessageW，零轮询唤醒。
                unsafe {
                    let mut msg = MSG::default();
                    let got = GetMessageW(&mut msg, None, 0, 0).0;
                    if got <= 0 {
                        break;
                    }
                    if msg.message == WM_APP_SYNC {
                        force_z = true;
                        while PeekMessageW(&mut msg, None, WM_APP_SYNC, WM_APP_SYNC, PM_REMOVE)
                            .as_bool()
                        {}
                    } else {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
            }
        }

        drop(engine);
        drop(hooks);
        worker_tid.store(0, Ordering::SeqCst);
        let _ = HOOK_THREAD_ID.compare_exchange(tid, 0, Ordering::SeqCst, Ordering::Relaxed);
        unsafe {
            CoUninitialize();
        }
    }

    #[cfg(test)]
    mod win_tests {
        use super::*;
        use windows::Win32::Graphics::Direct3D11::{
            D3D11_CPU_ACCESS_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ,
            D3D11_SUBRESOURCE_DATA, D3D11_USAGE_STAGING,
        };

        fn readback_rt(
            device: &ID3D11Device,
            ctx: &ID3D11DeviceContext,
            tex: &ID3D11Texture2D,
            w: u32,
            h: u32,
        ) -> Vec<u8> {
            unsafe {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: w,
                    Height: h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_STAGING,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    ..Default::default()
                };
                let mut stg = None;
                device.CreateTexture2D(&desc, None, Some(&mut stg)).unwrap();
                let stg = stg.unwrap();
                ctx.CopyResource(&stg, tex);
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                ctx.Map(&stg, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .unwrap();
                let mut out = vec![0u8; (w * h * 4) as usize];
                for y in 0..h as usize {
                    let src = std::slice::from_raw_parts(
                        mapped.pData.cast::<u8>().add(y * mapped.RowPitch as usize),
                        w as usize * 4,
                    );
                    out[y * w as usize * 4..(y + 1) * w as usize * 4].copy_from_slice(src);
                }
                ctx.Unmap(&stg, 0);
                out
            }
        }

        fn maybe_dump_bmp(name: &str, w: u32, h: u32, bgra: &[u8]) {
            let Ok(dir) = std::env::var("SILL_DUMP_GLASS_TEST") else {
                return;
            };
            let _ = std::fs::create_dir_all(&dir);
            let img_sz = w * h * 4;
            let file_sz = 54 + img_sz;
            let mut buf = vec![0u8; file_sz as usize];
            buf[0] = b'B';
            buf[1] = b'M';
            buf[2..6].copy_from_slice(&file_sz.to_le_bytes());
            buf[10..14].copy_from_slice(&54u32.to_le_bytes());
            buf[14..18].copy_from_slice(&40u32.to_le_bytes());
            buf[18..22].copy_from_slice(&(w as i32).to_le_bytes());
            buf[22..26].copy_from_slice(&(-(h as i32)).to_le_bytes());
            buf[26..28].copy_from_slice(&1u16.to_le_bytes());
            buf[28..30].copy_from_slice(&32u16.to_le_bytes());
            buf[34..38].copy_from_slice(&img_sz.to_le_bytes());
            buf[54..].copy_from_slice(bgra);
            let _ = std::fs::write(std::path::Path::new(&dir).join(name), buf);
        }

        #[test]
        fn hlsl_compiles_and_renders_refraction_clear_and_shadow_offscreen() {
            assert_eq!(size_of::<GlassCBuffer>(), 128);
            let (device, ctx, _) = create_d3d_device(HMONITOR(std::ptr::null_mut())).unwrap();
            let renderer = GlassRenderer::new(&device).unwrap();
            let mut scratch = ScratchTargets::default();

            // 合成桌面：左侧 (234,238,235) 近中性浅灰，右侧垂直高对比条纹（验证真折射弯曲）。
            let (dw, dh) = (640u32, 420u32);
            let mut bg = vec![0u8; (dw * dh * 4) as usize];
            for y in 0..dh {
                for x in 0..dw {
                    let i = ((y * dw + x) * 4) as usize;
                    let (r, g, b) = if x < 320 {
                        (234u8, 238u8, 235u8)
                    } else if ((x / 18) + (y / 18)) % 2 == 0 {
                        (42, 118, 210)
                    } else {
                        (245, 247, 250)
                    };
                    bg[i] = b;
                    bg[i + 1] = g;
                    bg[i + 2] = r;
                    bg[i + 3] = 255;
                }
            }
            let bg_desc = D3D11_TEXTURE2D_DESC {
                Width: dw,
                Height: dh,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                ..Default::default()
            };
            let init = D3D11_SUBRESOURCE_DATA {
                pSysMem: bg.as_ptr().cast(),
                SysMemPitch: dw * 4,
                SysMemSlicePitch: 0,
            };
            let bg_tex = unsafe {
                let mut t = None;
                device
                    .CreateTexture2D(&bg_desc, Some(&init), Some(&mut t))
                    .unwrap();
                t.unwrap()
            };

            let (gw, gh) = (400u32, 240u32);
            let win_rc = RECT {
                left: 120,
                top: 90,
                right: 120 + gw as i32,
                bottom: 90 + gh as i32,
            };
            let drect = RECT {
                left: 0,
                top: 0,
                right: dw as i32,
                bottom: dh as i32,
            };
            let rt = Target2D::new(&device, gw, gh).unwrap();

            // 1. PSLens 0%：四角外全透明，左半中性区不偏绿且与底色一致，条纹中心保持锐利。
            let ok = renderer
                .render_lens(
                    &mut scratch,
                    &device,
                    &ctx,
                    &bg_tex,
                    drect,
                    win_rc,
                    win_rc,
                    &rt.rtv,
                    1.0,
                    CORNER_RADIUS_CSS,
                    (247, 248, 249),
                    false,
                    0.0,
                )
                .unwrap();
            assert!(ok);
            let lens0 = readback_rt(&device, &ctx, &rt._tex, gw, gh);
            assert_eq!(lens0[3], 0, "outer corner must be fully transparent");
            let neutral_i = ((140 * gw + 100) * 4) as usize;
            assert_eq!(lens0[neutral_i + 3], 255);
            assert!((lens0[neutral_i + 2] as i32 - 234).abs() <= 1);
            assert!((lens0[neutral_i + 1] as i32 - 238).abs() <= 1);
            assert!((lens0[neutral_i] as i32 - 235).abs() <= 1);
            // 确认边缘弯月区域相对底图产生真实位移/折射（与原始条纹存在显著差异）。
            let mut bent_pixels = 0u32;
            for y in 40..200 {
                for x in (gw - 16)..(gw - 4) {
                    let li = ((y * gw + x) * 4) as usize;
                    let bi = (((y + 90) * dw + (x + 120)) * 4) as usize;
                    let diff = (lens0[li] as i32 - bg[bi] as i32)
                        .abs()
                        .max((lens0[li + 2] as i32 - bg[bi + 2] as i32).abs());
                    if diff > 40 {
                        bent_pixels += 1;
                    }
                }
            }
            assert!(
                bent_pixels > 100,
                "bezel must visibly refract stripes, got {bent_pixels}"
            );
            maybe_dump_bmp("gpu_lens_light_0.bmp", gw, gh, &lens0);

            // 2. PSLens 100%：达到高遮蔽（约 0.94）。
            renderer
                .render_lens(
                    &mut scratch,
                    &device,
                    &ctx,
                    &bg_tex,
                    drect,
                    win_rc,
                    win_rc,
                    &rt.rtv,
                    1.0,
                    CORNER_RADIUS_CSS,
                    (247, 248, 249),
                    false,
                    1.0,
                )
                .unwrap();
            let lens100 = readback_rt(&device, &ctx, &rt._tex, gw, gh);
            // 在深蓝条纹上方也应被 0.94 浅色遮蔽到 > 230。
            let blue_i = ((140 * gw + 250) * 4) as usize;
            assert!(lens100[blue_i + 2] >= 228, "r={}", lens100[blue_i + 2]);

            // 3. PSClear 0%：中心 alpha == 0（完全直通），外角 alpha == 0，顶边有细高光。
            renderer.render_clear(
                &ctx,
                win_rc,
                win_rc,
                &rt.rtv,
                1.0,
                CORNER_RADIUS_CSS,
                (247, 248, 249),
                false,
                0.0,
            );
            let clr0 = readback_rt(&device, &ctx, &rt._tex, gw, gh);
            assert_eq!(clr0[3], 0);
            assert_eq!(clr0[neutral_i + 3], 0);
            assert!(clr0[((gw / 2) * 4 + 3) as usize] > 10);

            // 4. PSShadow：内部 alpha == 0，外缘 1px 处 alpha == 0，紧邻边界 > 0。
            let pad = 22u32;
            let srt = Target2D::new(&device, gw + pad * 2, gh + pad * 2).unwrap();
            renderer.render_shadow(
                &ctx,
                gw + pad * 2,
                gh + pad * 2,
                gw as f32,
                gh as f32,
                1.0,
                CORNER_RADIUS_CSS,
                pad as f32,
                false,
                0.2,
                &srt.rtv,
            );
            let sh = readback_rt(&device, &ctx, &srt._tex, gw + pad * 2, gh + pad * 2);
            let uw = gw + pad * 2;
            assert_eq!(sh[3], 0);
            assert_eq!(
                sh[(((pad + gh / 2) * uw + (pad + gw / 2)) * 4 + 3) as usize],
                0
            );
            assert!(sh[(((pad + gh + 2) * uw + (pad + gw / 2)) * 4 + 3) as usize] > 5);
        }

        #[test]
        fn geometry_helpers_handle_clipping_and_tolerance() {
            let desktop = RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            };
            let region = RECT {
                left: -20,
                top: 10,
                right: 180,
                bottom: 110,
            };
            let (bx, dx, dy, uv) = compute_region_copy(region, desktop).unwrap();
            assert_eq!((bx.left, bx.top, bx.right, bx.bottom), (0, 10, 180, 110));
            assert_eq!((dx, dy), (20, 0));
            assert!(uv[0] > 0.1 && uv[2] <= 1.0);
            assert!(nearly_equal_rect(
                RECT {
                    left: 10,
                    top: 20,
                    right: 100,
                    bottom: 80,
                },
                RECT {
                    left: 12,
                    top: 18,
                    right: 103,
                    bottom: 79,
                }
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn optical_curve_is_crystal_clear_at_zero_and_velvet_at_full() {
        for is_dark in [false, true] {
            let zero = compute_optical_params(is_dark, 0.0);
            let low = compute_optical_params(is_dark, 0.20);
            let mid = compute_optical_params(is_dark, 0.55);
            let full = compute_optical_params(is_dark, 1.00);
            assert_eq!(zero.base_tint, 0.0);
            assert_eq!(zero.center_frost, 0.0);
            assert_eq!(zero.adaptive_scale, 0.0);
            assert!(zero.saturation <= 1.12);
            assert!(low.base_tint > 0.03 && low.base_tint < 0.12);
            assert!(low.base_tint + 0.20 < mid.base_tint);
            assert!(mid.base_tint + 0.45 < full.base_tint);
            assert!(full.base_tint >= 0.92);
            assert!(zero.center_frost < low.center_frost);
            assert!(low.center_frost < mid.center_frost);
            assert!(mid.center_frost < full.center_frost);
            assert!(zero.bend_factor > full.bend_factor);
        }
        assert!((effective_slot_opacity(GlassSlot::Main, 0.0) - 0.0).abs() < 1e-4);
        assert!((effective_slot_opacity(GlassSlot::Main, -0.5) - 0.0).abs() < 1e-4);
        assert!(
            (effective_slot_opacity(GlassSlot::Popover, 0.0) - POPOVER_MIN_OPACITY).abs() < 1e-4
        );
        assert!((effective_slot_opacity(GlassSlot::Popover, 0.55) - 0.55).abs() < 1e-4);
    }
}
