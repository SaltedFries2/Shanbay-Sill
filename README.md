<div align="center">

<img src="src-tauri/icons/128x128.png" width="76" height="76" alt="Shanbay Sill Logo" />

# Shanbay Sill

**静默克制的扇贝单词 & 不背单词全平台桌面小窗客户端**

窗台一隅的轻量化背词伙伴 —— 基于 **Tauri v2 + Rust + 零框架原生前端**，1:1 复刻扇贝官方 `wordsweb` 与不背单词官方 App（`LeitnerCard` + `SuperMemory`）学习状态机，内置原生液态玻璃引擎与 8 款精选主题。

[![Release](https://img.shields.io/badge/release-v2.0.0-2b9e84?style=flat-square)](https://github.com/SaltedFries2/Shanbay-Sill/releases)
[![Platforms](https://img.shields.io/badge/platform-Windows%20%7C%20macOS%20%7C%20Linux-4a6fa5?style=flat-square)](#安装与使用)
[![Tauri](https://img.shields.io/badge/Tauri-v2-f2a65a?style=flat-square)](https://v2.tauri.app/)
[![Rust](https://img.shields.io/badge/Rust-1.77.2%2B-c2633e?style=flat-square)](https://www.rust-lang.org/)
[![License](https://img.shields.io/badge/license-MIT-6c757d?style=flat-square)](LICENSE)

<br />

<img src="docs/hero.png" alt="Shanbay Sill 主窗正面识词、词义详解与独立设置悬浮窗（原生液态玻璃）" width="100%" />

<sub><em>* 演示图使用真实应用界面与生产级 HLSL 着色器在合成背景上离线渲染，不含任何真实账号或个人桌面信息。</em></sub>

</div>

> **免责声明**：本项目为个人自用与学习交流的非官方第三方桌面客户端，与扇贝网及不背单词（朗易思听）无任何隶属关系。全部登录凭据仅保存在本地应用数据目录，跨天记忆曲线与进度直接与所选官方后端同步结算。

---

## 动态演示

<div align="center">
  <img src="docs/demo.gif" alt="Shanbay Sill 实时液态玻璃折射、0%–88% 不透明度调节与背词流程演示" width="84%" />
</div>

- **实时弯月折射**：拖动经过桌面背景线条与色块时，20px 连续曲率圆角（squircle）边缘产生真实凸透镜位移与微弱 RGB 色散。
- **宽幅通透调节**：液态玻璃支持 `0%–100%` 连续滑条（`0%` 为零着色、零模糊的清透水晶态，`100%` 为 `0.94` 丝绒高遮蔽）；纯色支持 `20%–100%`；独立设置窗自动维持 `42%` 可读下限。
- **流畅背词节奏**：键盘优先的正面识词 → 词义详解 → 下一词切换，搭配 Anime.js v5 轻量弹簧动效。

---

## 核心特性

- **原生液态玻璃与低占用渲染**
  - **Windows 10/11**：纯 Win32 `DXGI Desktop Duplication + D3D11 + DirectComposition + HLSL`（零 WinRT / `DispatcherQueue` 依赖），主窗与独立设置/登录窗各自通过 `CreateTargetForHwnd(hwnd, false)` 挂载到自身 `HWND` 正下方，物理杜绝跨窗穿插分层与四角蓝边/尖角阴影。
  - **智能功耗节流**：拖动、缩放或调节滑条时 `0 ms` 非阻塞全速跟随；窗口静止时通过可中断 `MsgWaitForMultipleObjectsEx` 将高刷背景折射节流至 `30 Hz`；纯色、允许截图与隐藏态严格阻塞在 `GetMessageW`（0 轮询唤醒）。
  - **跨平台适配**：macOS 使用原生 `LiquidGlassClear` / `HudWindow`；Linux 使用轻量化 CSS 透光材质。
- **零存在感角落小窗**
  - 独立设置/登录悬浮窗按屏幕工作区自动锚定，打开时不拉伸主背词窗尺寸。
  - 顶栏图标仅在悬停时显现；支持空白处拖拽、八向边缘缩放、快速双击最小化、一键置顶与单实例精准唤醒。
- **0 依赖、无本地端口**
  - 复用系统原生 WebView（WebView2 / WKWebView / WebKitGTK），Windows 单文件可执行程序约 **5 MB**，无需 Python 或 .NET 运行时。
  - 前后端全部通过 Tauri IPC（`invoke` / `emit_to`）通信，不监听本地 HTTP 端口，无 CORS 与端口冲突。
- **双平台 1:1 官方学习引擎与多重防清空保护**
  - **扇贝单词**：[engine.js](ui/js/engine.js) + [gateway.rs](src-tauri/src/gateway.rs) 完整复刻官方日内四态机（`INIT(0) → UNKNOWN(1) → TEST(2) → KNOWN(3)`）、9/17 步长插队与 `failed_count` 累加；物理封锁 `*/reinit`。
  - **不背单词（v2.0 新增）**：[bbdc.rs](src-tauri/src/bbdc.rs) + [engine.js](ui/js/engine.js) 1:1 对齐官方 App v3 加密协议（HMAC-SHA1 + AES-256-CBC + `v3_security` 轮换）、`LeitnerCardInMemoryImp` 新词三级递进与 `SuperMemoryInMemoryImp` 动态间隔算法；单请求聚合词义发音与**单条 `<vocab>` 高亮双语例句** + 本地持久化词典缓存；物理封锁 `remove-wordbook` / `reset-logs` / `st=0` 重置记录与未完成基线拉取前的盲写覆盖。
  - **0ms 无感切词与强同步**：首屏 `bootstrap` 并行拉取并内联预取前 20 词，低水位（`<6`）自动满额 20 词去重预取；答题纯内存 `O(1)` 推进 + 3 秒防抖合并 + 切书 / 小结 / 隐藏 / 完成 / 关窗强同步（拦截 `×`、`Alt+F4`、`Cmd+Q`，等待双端在途同步完成后再退出）。
  - **隐私隔离与脱敏**：公共词典查询使用独立无 Cookie、禁重定向客户端并剔除匿名设备硬件指纹；`app.log` 自动对全部 `token` / `secret` / `cookie` / `unionid` 脱敏。
- **内置双平台微信扫码登录**：设置页顶部一键切换「扇贝 / 不背单词」，各自独立持久化登录凭据，扇贝同时保留手动粘贴 Cookie 导入。

---

## 液态玻璃与截图模式

<div align="center">
  <img src="docs/glass-modes.png" alt="0% 真折射、38% 真折射与允许截图纯清透模式对比" width="100%" />
</div>

Windows 公开且不注入系统进程的 API 无法同时实现“实时采样桌面做像素折射”与“对外部截图工具可见”。为此，Shanbay Sill 在设置页（仅 Windows 液态玻璃下显示）提供了 **「允许截图」** 开关，按需一键切换：

| 模式 | `0%` 下限 | 实时模糊 / 边缘折射 | 外部截图 / 录屏 | 适用场景 |
|---|:---:|:---:|:---:|---|
| **液态玻璃 · 真折射**（默认） | `0%`（零模糊零着色） | 支持（HLSL + DXGI） | 默认隐藏（`WDA_EXCLUDEFROMCAPTURE`） | 日常桌面伴随背词，兼顾防截屏/共享屏幕隐私 |
| **液态玻璃 · 允许截图** | `0%`（直通全透） | 仅保留单层 Fresnel 高光与投影 | 完整可见（`WDA_NONE`） | 需要用系统截图、微信/QQ 或 OBS 捕获窗口时 |
| **纯色** | `20%` | 无 | 完整可见 | 极简纯色、零 DXGI 采样开销 |

---

## 精选主题

内置 **8 个主题选项**（4 款深色 + 3 款浅色 + 跟随系统），支持纯色与液态玻璃两种材质自由组合：

<div align="center">
  <img src="docs/themes.png" alt="Shanbay Sill 7 款预设主题与 0% 清透液态玻璃总览" width="100%" />
</div>

---

## 安装与使用

前往 [**Releases**](https://github.com/SaltedFries2/Shanbay-Sill/releases) 下载 `v2.0.0` 对应平台安装包：

- **Windows (x64)**
  - 免管理员 NSIS 安装包（`*-setup.exe`）或 `.msi` 安装包（缺少 WebView2 时自动引导安装）。
  - 单文件便携版 `Shanbay-Sill-2.0.0-windows-x64-portable.exe`（可对照 `SHA256SUMS-windows.txt` 校验）。
  - *旧版兼容*：首次启动若新数据目录无 `cookies.json` / `window.json`，会自动从 `%LOCALAPPDATA%\shanbay-mini-app\` 或程序同目录只读复制迁移。
- **macOS (Universal)**：`.dmg`（同时支持 Apple Silicon 与 Intel）。
- **Linux**：`.AppImage` / `.deb`。

> 项目未配置商业代码签名证书，首次运行可能弹出系统未签名提示，确认来源后信任即可。

---

## 交互与快捷键

| 场景 | 操作 / 快捷键 |
|---|---|
| **窗口操作** | 空白处拖拽移动 · 八向边缘拉伸 · 快速双击最小化 · 右上角悬停打开设置 / 置顶 / 最小化 / 关闭 |
| **正面识词** | `1` / `J` 认识 · `2` / `K` 不认识 · `9` / `L` 太简单 · `P` 单词发音 |
| **词义详解** | `Space` / `Enter` / `D` / `→` 下一个 · `2` / `K` 改判不认识 · `1` / `J` 恢复认识 · `9` / `L` 太简单/撤销 · `P` 单词发音 · `V` 例句发音 |
| **本组小结**（默认隐藏，可在设置开启） | `W` 遮词 · `E` 遮义 · `Space` / `Enter` 继续 · 点击行偷看并发音 |

---

## 目录结构

```text
├── src-tauri/                     # Rust 后端与三端桌面壳 (Tauri v2)
│   ├── Cargo.toml
│   ├── tauri.conf.json
│   ├── capabilities/default.json
│   ├── icons/                     # 全平台应用图标
│   └── src/
│       ├── main.rs / lib.rs       # 入口、单实例、双平台 IPC 命令与关窗强同步拦截
│       ├── gateway.rs             # 扇贝官方 API 异步网关、白名单与 reinit 封锁
│       ├── bbdc.rs                # 不背单词官方 v3 网关、Leitner/SuperMemory 引擎与词典缓存
│       ├── baydecode.rs           # 扇贝响应解码器（TinyMT + 扁平 Base32 前缀树）
│       ├── auth.rs                # 微信扫码异步长轮询与 Cookie 持久化
│       ├── storage.rs             # 无 BOM UTF-8 原子存储、旧数据迁移与滚动日志
│       ├── window.rs              # UI 线程单写者 DWM/外观同步、浮窗锚定与 DPI 恢复
│       ├── liquid_glass.rs        # Windows 纯 Win32 DXGI + D3D11 + DComp 双槽引擎
│       └── liquid_glass.hlsl      # VSMain / PSBlur / PSLens / PSClear / PSShadow
├── ui/                            # 零框架原生 HTML / CSS / ESM 前端
│   ├── index.html                 # 主背词窗口
│   ├── settings.html              # 独立设置 / 登录悬浮窗
│   ├── style.css / favicon.svg
│   └── js/
│       ├── engine.js              # 官方四态学习引擎（纯逻辑）
│       ├── api.js                 # Tauri IPC 封装与低水位 20 词预取缓存
│       ├── sync.js                # SyncCoordinator（防抖、versioned flush、epoch 隔离）
│       ├── motion.js              # Anime.js v5 弹簧动效封装
│       ├── audio.js               # 单实例发音控制
│       ├── auth.js                # 登录弹窗交互
│       ├── app.js                 # 主窗视图渲染与窗口级事件桥接
│       ├── settings.js            # 悬浮窗控制与单飞 latest-wins IPC 串行器
│       └── vendor/anime.esm.min.js
├── tests/core.test.mjs            # Node 前端核心单元测试
├── docs/                          # README 展示图与动图
├── .github/workflows/
│   ├── ci.yml                     # push / PR：JS 测试 + Linux cargo fmt / clippy / test
│   └── release.yml                # v* tag：三端安装包 + Windows 便携单文件自动发布
├── HANDOFF.md                     # 架构说明、硬约束与 IPC 速查
├── EVIDENCE.md                    # 协议与官方状态机证据链
├── THIRD_PARTY_NOTICES.md         # 第三方开源组件与设计致谢
├── cookies.example.json           # Cookie 手动导入占位示例
└── LICENSE                        # MIT License
```

---

## 从源码构建

### 环境要求

- **Node.js** 18+
- **Rust** 1.77.2+（通过 `rustup` 安装）
- **Windows**：Visual Studio 2022 Build Tools（勾选 *使用 C++ 的桌面开发*）
- **macOS**：Xcode Command Line Tools
- **Linux (Debian/Ubuntu)**：
  ```bash
  sudo apt-get install -y libwebkit2gtk-4.1-dev libappindicator3-dev librsvg2-dev patchelf
  ```

### 常用命令

```bash
# 安装 Tauri CLI
npm install

# 开发模式运行
npm run dev

# 仅编译单文件可执行程序（跳过安装包，Windows 产物在 src-tauri/target/release/shanbay-sill.exe）
npm run build:bin

# 快速调试版单文件可执行程序（跳过 LTO）
npm run build:dev

# 打包当前平台安装包（产物在 src-tauri/target/release/bundle/）
npm run build

# 运行全部离线测试（JS + Rust，含本地 Mock 集成测试与离线 HLSL 渲染测试）
npm test
```

---

## 致谢与协议

- 开源组件与光学设计致谢详见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)（[Anime.js](https://github.com/juliangarnier/anime)、`wynter-yaxley/atrium-desktop`、`hicccc77/electron-liquid-glass`、`xiruizhang675-cloud/liquid-glass-widget` 等 MIT 项目）。
- 架构约束与协议依据详见 [HANDOFF.md](HANDOFF.md) 与 [EVIDENCE.md](EVIDENCE.md)。
- 本项目基于 [MIT License](LICENSE) 开源。
