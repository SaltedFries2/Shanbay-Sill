# 架构与维护说明（v2.0.0）

本项目（**Shanbay Sill**）是**扇贝单词 & 不背单词全平台桌面小窗客户端**，基于 **Tauri v2（Rust + 系统原生 WebView）+ 零框架原生 HTML/CSS/ESM 前端**，无本地 HTTP 服务器与端口占用。

---

## 一、架构分层

```text
系统原生 WebView (ui/index.html + settings.html + style.css + ui/js/*.js)
  ├─ engine.js：纯逻辑，1:1 复刻扇贝 wordsweb 四态机与不背单词 Leitner / SuperMemory 会话推进
  ├─ api.js：双平台对称 IPC 封装 + 低水位(<6) 满额 20 词 Promise 级预取缓存
  ├─ sync.js：SyncCoordinator（3s 防抖、versioned flush、epoch 隔离，扇贝与不背单词共用）
  ├─ motion.js：基于 Anime.js v5 的轻量弹簧与交错动效
  └─ app.js / settings.js：主窗（单条高亮双语例句契约）与独立设置/登录悬浮窗（平台切换 + 单飞 latest-wins IPC）
       │  Tauri IPC (invoke / emit_to，无 TCP 端口与 CORS)
       ▼
Rust 核心 (src-tauri/src/)
  ├─ gateway.rs：扇贝 UpstreamOp 白名单 + reinit 封锁 + bootstrap 并行预取 + learning_time 保护
  ├─ bbdc.rs：不背单词 BbdcOp 白名单 + v3 签名/AES-CBC/令牌轮换 + 常驻内存 O(1) 状态与持久化词典缓存
  ├─ baydecode.rs：扇贝 TinyMT + 扁平 32 槽 Base32 前缀树解码器
  ├─ auth.rs：扇贝微信扫码异步长轮询 + 手动 Cookie 导入 + 退出登录
  ├─ storage.rs：无 BOM UTF-8 原子读写 + 日志敏感字段自动脱敏 + 旧数据迁移 + 滚动 app.log
  ├─ window.rs：UI 线程单写者 DWM/外观同步（单调 epoch）、DPI 恢复、浮窗锚定与 CloseRequested 双端强同步拦截
  └─ liquid_glass.rs + liquid_glass.hlsl：Windows 原生纯 Win32 DXGI + D3D11 + DirectComposition
       双槽同窗液态玻璃引擎（PSLens 真折射 / PSClear 允许截图纯清透 / PSShadow 外投影）
       │  HTTPS (reqwest / rustls-tls，账号 API 与无 Cookie 公共词典客户端物理隔离)
       ▼
apiv3.shanbay.com (扇贝官方后端)  |  api.beingfine.cn (不背单词官方 App v3 后端)
```

---

## 二、七条不可违反的硬约束

1. **扇贝 `PUT .../learning/items/sync` 必须携带整轮完整集合**
   `a_items`（未完成新词）+ `a_items_known`（本会话已完成新词）+ `c_items`（未完成复习词）+ `c_items_known`（本会话已完成复习词）必须完整，且未完成集合严禁混入 `schedule === 3` 或 `failed_count === -1`（由 `engine.js` 与 `gateway.rs::sanitize_sync_items` 双重清洗）。
2. **严禁调用任何重置/删书接口（扇贝 `*/reinit` 与不背单词 `remove-wordbook` / `reset-logs`）**
   这两类接口会**不可恢复地清空词书全部历史进度**。`gateway.rs` 与 `bbdc.rs` 同时使用封闭枚举白名单（`UpstreamOp` / `BbdcOp`）与 5 轮循环 URL 解码黑名单（拦截 `reinit`、`reset`、`clear`、`delete`、`remove-wordbook`、`reset-logs`），严禁新增任意路径透传接口。
3. **不背单词 `bb/user-stat/process` 上传防清空三重门禁**
   - **基线门禁（`hydrated_book`）**：未成功完成当前 `(user_id, book_code)` 的服务端 `diff` 拉取前，严禁调用 `stage_answer` 或上传任何进度，防止本地空缓存覆盖云端历史。
   - **记录状态门禁（`validate_outgoing_stat_record`）**：仅允许上传已完结的 `st ∈ {3, 9}` 且 `tp >= 10000` 的记录；物理拒绝上传 `st = 0`（单条重置）或半程态 `st ∈ {2, 4}`，且严禁递增 `tp` 的万位批次号（`TotalProcessUtils.RESET_TOTAL_PROCESS`）。
   - **切书先刷盘（`flush_pending_inner`）**：切换不背单词词书前必须先把旧词书待同步记录上传成功（失败即中止切书），并先查询目标词书已有 `bb/studyplan` 以保留用户自定义每日词量。
4. **日内调度必须严格走各自官方状态机**
   - 扇贝走 `0(INIT) → 1(UNKNOWN) → 2(TEST) → 3(KNOWN)` 四态机与 `9 / 17` 步长表。
   - 不背单词新词走 `LeitnerCardInMemoryImp` 三级连续认识（`level 1 → 2 → 3`，不认识保持当前 `level`，毕业按 `fail` 写入 `rh/ah` 与初始 `ef=2.5, du=3|1`）；复习词走 `SuperMemoryInMemoryImp`（`r1/r2/re_fail/c_fail/re_success` 评级 `A..F`、`10/15` 重插偏移与 `too_easy` 保留原 `du/rd`）。
5. **`learning_time` 单调不减**
   `learning_time` 是当日累计秒数。`gateway.rs` 与 `bbdc.rs` 均按日期单调取 `max()` 兜底；前端仅在 60 秒内有真实交互且窗口可见时累计 `activeSeconds`。
6. **隐私隔离与日志脱敏**
   不背单词公共词典查询必须走无 Cookie、禁重定向的独立 `dict_client`，绝不携带账号凭据或真实设备硬件 ID（仅用随机匿名 `udid`）；`storage.rs::redact_sensitive_log` 对所有日志中的 `token` / `secret` / `cookie` / `unionid` 自动脱敏。
7. **UTF-8 无 BOM 编码安全**
   禁止使用 PowerShell 5.1 默认编码（GBK）或带 BOM 编码读写项目源码与数据文件；`storage.rs` 写入统一无 BOM UTF-8，读取自动剥离旧版可能遗留的 `\u{feff}`。

---

## 三、Tauri IPC 命令速查

| 命令 | 说明 |
|---|---|
| `get_settings` / `save_settings` | 读写 `settings.json`（含 `provider` 平台选择、`glassAllowCapture` 与按材质区分的不透明度钳制，原子落盘） |
| `bootstrap(order, prefetch)` / `bbdc_bootstrap(order, prefetch)` | 扇贝 / 不背单词并行拉取计划与进度，内联预取首屏前 `prefetch`（最多 20）词 |
| `fetch_words_batch(ids, dictId, bookId)` / `bbdc_fetch_words(ids)` | 并发拉取词义、英美发音与单条高亮例句（不背单词带本地持久化词典缓存） |
| `bbdc_stage_answer(payload)` | 不背单词 `O(1)` 纯内存推进 `LeitnerCard` / `SuperMemory` 状态并异步紧凑落盘 |
| `sync_queue(payload)` / `bbdc_sync(payload)` | 扇贝整轮 `PUT` 同步 / 不背单词 `bb/user-stat/process` 完结记录批量上传 |
| `get_books` / `select_book` / `bbdc_get_books` / `bbdc_select_book` | 读取书架或官方词书目录（24h 本地缓存）、安全切书 |
| `next_turn` / `bbdc_next_turn` | 今日完成后加练一组 |
| `start_qr` / `poll_qr` / `save_cookies` / `logout` | 扇贝微信扫码登录、手动 Cookie 导入与退出登录 |
| `bbdc_start_qr` / `bbdc_poll_qr` / `bbdc_logout` | 不背单词官方 App 微信扫码换取 v3 `token/secret` 与退出登录 |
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
