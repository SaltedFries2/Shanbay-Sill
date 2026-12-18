# 官方逻辑逆向与实测证据链（扇贝单词 & 不背单词）

本文档记录 `Shanbay Sill` 所遵循的每一条协议与调度规则的源码出处（扇贝来自官方 `wordsweb` 前端包 `main.5c4a9048.chunk.js`；不背单词来自官方 Android App `cn.com.langeasy.LangEasyLexis` v5.9.x 核心引擎类与 v3 网关协议）。

---

## 1. 跨天记忆曲线 vs 日内巩固调度的职责边界

- **服务端职责（跨天记忆曲线）**：
  - 跨天首次访问 `GET /wordsapp/user_material_books/{book}/learning/statuses` 时，若后端尚未生成当日任务会返回 `412 {"msg":"后端暂时没有准备好数据"}`，约 2 秒后生成完毕并由 `items/sync` 下发 `a_not_finished_items`（今日新词）与 `c_not_finished_items`（按记忆曲线筛选的今日复习词）。
  - 前端包中不含任何跨天间隔算法（无 `interval` / `ease` / `next_review_date` 计算），`PUT .../learning/items/sync` 仅提交 `{item_id, schedule, failed_count, updated_at}`，跨天排期完全由服务端根据最终 `schedule` 与 `failed_count` 结算。
- **客户端职责（日内四态机、重插步长与 `failed_count` 累加）**：
  - 服务端只按原序存取 `a_items` / `c_items`，**不会替客户端把不认识的词挪到队尾，也不会自动递增 `failed_count`**。全部日内调度均在前端 Redux store（`mr` / `fr`）与学习容器（`ou`）中完成。

---

## 2. 四态状态机 `rr` 与转移表 `nu`（官方源码）

```js
// 状态枚举 rr
INIT = 0, UNKNOWN = 1, TEST = 2, KNOWN = 3

// 转移表 nu
nu = {
  0: { know: () => 3, unknow: () => 1 }, // INIT: 初见认识直接毕业(3)；不认识进 UNKNOWN(1)
  1: { know: () => 2, unknow: () => 1 }, // UNKNOWN: 认识只进二次检验 TEST(2)，不算毕业！
  2: { know: () => 3, unknow: () => 1 }, // TEST: 再次认识才变 KNOWN(3)；若又忘则退回 UNKNOWN(1)
}
```

## 3. 队列重插步长表 `lr` 与出词顺序 `STUDY_ORDER`（官方源码）

```js
// lr[旧 schedule][新 schedule] = 插回当前队列的第 N 位 (splice 下标 l - 1)
lr = {
  0: { 1: 9 },          // 初见不认识：插到往后第 8 个词之后
  1: { 1: 9, 2: 17 },   // 再次不认识：往后 8 个词；进入 TEST 巩固：往后 16 个词
  2: { 1: 9 },          // TEST 检验失败：重新往后 8 个词
  3: {}                 // KNOWN：移入 finishedNewVocabs / finishedOldVocabs
}
```

`vocabs/INIT_QUEUE` 支持三种出词顺序：
- `REVIEW_FIRST`（默认）：`queues = [c, a]`（先复习旧词，再学新词）
- `NEW_FIRST`：`queues = [a, c]`
- `MIXED`：按长短数组比例均匀切片穿插合并为单队列 `[merged]`。

---

## 4. `failed_count` 遗忘计数规则（官方源码）

- **正面点「提示」(`handleHint`) 或「不认识」(`handleUnknow`)**：`failed_count = item.failed_count + 1`，`schedule = nu[item.schedule].unknow()`。
- **提示后点「想起来了」(`handleRemember`)**：保留上述 `+1` 与 `UNKNOWN(1)` 进详解页。
- **提示后点「没想起来」(`handleForget`)**：在提示基础上再 `+0.5`（即单次共 `+1.5`）。
- **详解页点击「不认识」撤销 (`handleRevertKnown`)**：`schedule = UNKNOWN(1)`，`failed_count = item.failed_count + 1`。
- **标记「太简单」(`handleSimple`)**：`schedule = KNOWN(3)`，`failed_count = -1`（提交后服务端将该词标为永久掌握）。

---

## 5. 批量词条、例句解码与生词本接口（官方源码 + 实测）

- **批量释义与发音**：`GET /wordsapp/words/vocab_senses?vocab_ids={csv}&dict_id={dict}`（响应经 `baydecode` 解码，`objects[]` 顶层含 `word`、`sound.ipa_us/uk`、`sound.audio_us_urls/audio_uk_urls`；注意 `senses[].sound` 内为中文释义朗读 `audio_def_cn_url`，不可混用）。
- **批量例句**：`GET /wordsapp/words/vocab_examples?vocab_ids={csv}&dict_id={dict}`（经 `baydecode` 解码，`content_en` 内目标词由 `<vocab>...</vocab>` 包裹）。
- **生词本**：
  - 查询：`GET /wordscollection/words_check?vocab_ids={csv}`
  - 收藏：`POST /wordscollection/words` `{"vocab_id": id, "business_id": 6}`
  - 取消：`DELETE /wordscollection/words` `{"vocab_ids": [id]}`
- **每组小结与同步**：常量 `ru = 7`，每完成 7 次词条推进、或新旧队列切换、或队列清空时进入 `Summary` 并触发 `putQueue`。
- **`reinit` 禁令**：`POST /wordsapp/user_material_books/{book}/reinit` 实测会将 `finished_count` 归零，清空整本书历史进度，已在服务端永久拦截。

---

## 6. 不背单词官方 App v3 协议与签名加密（`SyncChainServiceV2` / `V3Security`）

- **网关端点**：`https://api.beingfine.cn/v3/{service}/`（公共查询参数含 `token`、`timestamp`、`sign`、`app_id=600000001`、`version=5.11.8`、`udid=<随机匿名 16 位 hex>`）。
- **请求签名与加密**：
  - 响应 `data_body`（`data_encrypted=1`）使用当前会话 `secret`（32 字节 ASCII）作为 256-bit key、固定 16 字节 `IV = "IscoolInitVector"` 执行 `AES-256-CBC` Base64 解密。
  - 参数按 key 字典序拼接键值并追加会话 `secret` 计算 MD5 小写十六进制作为 `sign`。
  - 响应若携带 `v3_security.security_overwrite == 1`，客户端先用新下发的 `v3_security.secret` 解密本次 `data_body`，随后原子持久化轮换后的 `token` 与 `secret`。

## 7. 不背单词新词与复习核心引擎（`LeitnerCardInMemoryImp` & `SuperMemoryInMemoryImp`）

- **新词学习（`LeitnerCardInMemoryImp.java`）**：
  - 新词初始 `st = 2, level = 1, tp = 10000`；每次「认识」（`iReallyKnow`）令 `level += 1`；「不认识」（`iDontKnow`）令 `fail += 1`（若 `level > 1` 则 `c_fail += 1`）并**保留当前 `level`**。
  - 连续达到 `level == 3` 时新词毕业：`st = 3, level = 0, ef = 2.5`，无失误 `du = 3`、有失误 `du = 1`，`rd = today + du`，并调用 `setLearnHistory(true, String.valueOf(Math.min(fail, 9)), "0")` 与 `setLearnAnswerHistory` 写入首次学习失误历史，供首次复习时 `reps_of(rh)` 精确判定加速区间。
- **复习调度（`SuperMemoryInMemoryImp.java` & `BBWordProcess.java`）**：
  - 到期条件：`st ∈ {3, 4}` 且 `rd <= today`（`YYYYMMDD`）。
  - 会话内评级状态机：由首答 `r1`、末答 `r2`、累计失误 `re_fail`、当前连续失误 `c_fail` 与通过轮次 `re_success` 共同驱动 `test_mode (0..3)`；失误重插偏移 `REVIEW_FAIL_INSERT_POS = 10`，待复核通过重插偏移 `REVIEW_PASS_INSERT_POS = 15`；连续 3 次失误（`c_fail >= 3 && test_mode != 2`）自动推进一轮 `re_success` 并重置 `c_fail = 0`。
  - 完结时按 `(r1, r2, re_fail)` 给出 `user_rating ∈ 1..6`（对应 `rh` 标签 `'A'..'F'`），结合逾期天数 `days_late`、`reps_of(rh)`、`pre_reps_of(rh)` 与词项难度系数更新 `ef` 与下次间隔 `du`（当 `user_rating == 1` 且实际间隔 `>= 55` 天时晋升 `st = 9, du >= 91` 永久掌握）。
  - 标记「太简单」（`tooEasy_internal`）：复习词置 `st = 9`（原已 `st == 9` 则 `du = 89`），`pr == 0` 时置 `pr = 1`，**严格保留原有 `du` 与 `rd`**，不清空复习日期。

## 8. 不背单词进度清空触发源与物理封锁机制（`ResetWordBookActivity` / `TotalProcessUtils`）

官方源码分析表明，词书进度被清空仅来自以下四条路径，已在 `src-tauri/src/bbdc.rs` 全部物理阻断：
1. **删书/重置日志接口**：`bb/user/remove-wordbook` 与 `bb/process/reset-logs` —— 已从 `BbdcOp` 枚举中彻底剔除，并经 5 轮 URL 解码黑名单双重拦截。
2. **万位批次号重置（`TotalProcessUtils.RESET_TOTAL_PROCESS`）**：将 `tp` 递增至 `(tp / 10000 + 1) * 10000 + 1000` 会指示服务端作废旧批次 —— `bbdc.rs` 永远保持服务端既有 `tp >= 10000`，绝不执行万位跳变。
3. **上传 `st = 0` 重置记录**：向 `bb/user-stat/process` 的 `modify` 数组提交 `st = 0` 会重置对应词条 —— `validate_outgoing_stat_record` 严格校验 `matches!(rec.st, 3 | 9) && rec.tp >= 10000`，其余记录一律拒绝出站。
4. **未同步基线前盲建空白记录**：本地无缓存时若未先从服务端 `diff` 拉取历史就直接答题上传，可能用初始 `ef=2.5, du=3` 覆盖老词 —— `hydrated_book` 门禁强制要求当前 `(user_id, book_code)` 完成服务端基线同步后才允许写入或上传。
