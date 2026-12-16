# 架构与维护说明（v1.2.1）

本项目（**Shanbay Sill**）是**扇贝单词全平台桌面小窗客户端**，基于 **Tauri v2（Rust + 系统原生 WebView）+ 零框架原生 HTML/CSS/ESM 前端**，无本地 HTTP 服务器与端口占用。

---

## 一、架构分层

```text
系统原生 WebView (ui/index.html + settings.html + style.css + ui/js/*.js)
  ├─ engine.js：纯逻辑，1:1 复刻扇贝 wordsweb 日内四态机
  ├─ api.js：IPC 封装 + 低水位(<6) 满额 20 词 Promise 级预取缓存
  ├─ sync.js：SyncCoordinator（3s 防抖、versioned flush、epoch 隔离）
  ├─ motion.js：基于 Anime.js v5 的轻量弹簧与交错动效
  └─ app.js / settings.js：主窗与独立设置/登录悬浮窗（窗口级 listen + 单飞 latest-wins IPC）
       │  Tauri IPC (invoke / emit_to，无 TCP 端口与 CORS)
       ▼
Rust 核心 (src-tauri/src/)
  ├─ gateway.rs：UpstreamOp 枚举白名单 + reinit 封锁 + bootstrap 并行预取 + learning_time 保护
  ├─ baydecode.rs：TinyMT + 扁平 32 槽 Base32 前缀树解码器
  ├─ auth.rs：微信扫码异步长轮询 + 手动 Cookie 导入 + 退出登录
  ├─ storage.rs：无 BOM UTF-8 原子读写 (cookies/settings/window) + 旧数据迁移 + 滚动 app.log
  ├─ window.rs：UI 线程单写者 DWM/外观同步（单调 epoch）、DPI 恢复、浮窗锚定与 CloseRequested 拦截
  └─ liquid_glass.rs + liquid_glass.hlsl：Windows 原生纯 Win32 DXGI + D3D11 + DirectComposition
       双槽同窗液态玻璃引擎（PSLens 真折射 / PSClear 允许截图纯清透 / PSShadow 外投影）
       │  HTTPS (reqwest / rustls-tls，HTTP/2 连接池 + gzip/brotli)
       ▼
apiv3.shanbay.com (扇贝官方后端：跨天记忆曲线排期与持久化)
```

---

## 二、五条不可违反的硬约束

1. **`PUT .../learning/items/sync` 必须携带整轮完整集合**
   `a_items`（未完成新词）+ `a_items_known`（本会话已完成新词）+ `c_items`（未完成复习词）+ `c_items_known`（本会话已完成复习词）必须完整，且未完成集合严禁混入 `schedule === 3` 或 `failed_count === -1`（由 `engine.js` 与 `gateway.rs::sanitize_sync_items` 双重清洗）。
2. **严禁调用 `POST .../reinit`**
   该接口会**清空整本词书的全部历史进度**且不可恢复。`gateway.rs` 同时使用 `UpstreamOp` 枚举白名单、动态路径段百分号编码与循环 URL 解码后的 `is_forbidden_path()` 物理拦截（403），切勿新增任意路径透传接口。跨天 `412` 只能靠 `get_with_not_ready_retry` 被动轮询。
3. **日内调度必须走官方四态机，不能原样丢回队首**
   扇贝服务端只持久化 `a_items` / `c_items` 顺序与字段，**不会自动重排 `unknown` 词**。必须由 `ui/js/engine.js` 执行 `0(INIT) → 1(UNKNOWN) → 2(TEST) → 3(KNOWN)` 状态转移、按 `lr` 步长表（9 / 17）插回队列后方，并真实累加 `failed_count`（`+1` / `+0.5`）。
4. **`learning_time` 单调不减**
   `learning_time` 是当日累计秒数。`gateway.rs::compute_monotonic_lt` 按 `(book, date)` 记录服务端基线与历史峰值并用 `max()` 兜底（离线拉取基线失败时不写入虚假 `(0, 0)`）；前端仅在 60 秒内有真实交互且窗口可见时累计 `activeSeconds`。
5. **UTF-8 无 BOM 编码安全**
   禁止使用 PowerShell 5.1 默认编码（GBK）或带 BOM 编码读写项目源码与数据文件；`storage.rs` 写入统一无 BOM UTF-8，读取自动剥离旧版可能遗留的 `\u{feff}`。

---

## 三、Tauri IPC 命令速查

| 命令 | 说明 |
|---|---|
| `get_settings` / `save_settings` | 读写 `settings.json`（含 `glassAllowCapture` 与按材质区分的不透明度钳制，原子落盘） |
| `bootstrap(order, prefetch)` | 并发拉取当前词书 + `statuses` + `queue`，`queue` 到达即并行预取前 `prefetch`（最多 20）词 |
| `fetch_words_batch(ids, dictId, bookId)` | 并发拉取词义与例句（自动 `baydecode`、按词性聚合、缺项有界并发回退） |
| `sync_queue(payload)` | 串行化整轮 `PUT` 同步（四桶清洗、`learning_time` 防回退、最多重试 2 次） |
| `get_books` / `select_book` | 并发读取书架与当前词书、切换当前词书 |
| `next_turn` | 今日完成后加练一组 |
| `start_qr` / `poll_qr` / `save_cookies` / `logout` | 微信扫码登录、手动 Cookie 导入与退出登录 |
| `get_window_state` / `toggle_topmost` | 窗口置顶与最大化状态查询/切换 |
| `set_chrome_theme` / `set_window_opacity` | 按单调 `epoch` 同步主窗与浮窗的主题、材质、不透明度与 `allowCapture` |
| `open_popover` / `get_popover_state` / `popover_ready` / `hide_popover` / `resize_popover` | 独立设置/登录悬浮窗锚定、创建、显隐与视图切换 |
| `dispatch_main_action` / `reply_popover_result` | 悬浮窗与主窗间的单向事件桥接 |
| `confirm_close` | 收到 `sill://close-requested` 并完成 `sync.flush` 后通知 Rust 销毁窗口 |
| `log_client_error` | 将前端异常写入滚动日志 `app.log`（上限 512 KB） |

---

## 四、Windows 液态玻璃关键不变量

- `NativeGlass` 在 Windows 上使用 `shadow(false)`、`margin = 0`、`DWMWCP_DONOTROUND`、`DWMWA_COLOR_NONE`、`DWMWA_USE_HOSTBACKDROPBRUSH = 0`，**严禁写入 `DWMNCRP_DISABLED`**（否则获焦/失焦触发 `WM_NCACTIVATE` 时 `WS_OVERLAPPEDWINDOW` 会退回 Aero Basic 蓝框）。
- 主窗与设置窗通过 `CreateTargetForHwnd(owner, false)` 各自挂在自身 `HWND` 上（WebView2 正下方），外扩 `22px` 投影由独立 `WS_POPUP | WS_EX_NOREDIRECTIONBITMAP` 窗口 `ShadowUnderlay` 承载。
- 切入真折射前由 UI 线程先置 `WDA_EXCLUDEFROMCAPTURE` 再唤醒 DXGI；切出或开启「允许截图」前先通知释放 DXGI 再恢复 `WDA_NONE`。
- 前端跨窗监听必须使用窗口级 `getCurrentWindow().listen`（避免 `EventTarget::Any` 收到发往另一窗口的回声）。

---

## 五、测试

- JS 核心测试：`npm run test:js`（覆盖 `engine.js` 状态机、`api.js` IPC 与低水位预取/epoch 隔离、`sync.js` 防抖/并发 `flush`/错书隔离、`anime.esm.min.js` 导入）。
- Rust 测试：`npm run test:rust`（覆盖 `baydecode` 确定性向量与畸形输入、`reinit` 编码绕过、BOM 读写与原子替换、四桶清洗、离线 D3D11 HLSL `PSLens`/`PSClear`/`PSShadow` 渲染、光学曲线与本地 Mock `TcpListener` 端到端集成测试）。
