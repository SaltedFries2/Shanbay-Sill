# 扇贝官方逻辑逆向与实测证据链

本文档记录 `Shanbay Sill` 所遵循的每一条协议与调度规则的源码出处（来自扇贝官方 `wordsweb` 前端包 `main.5c4a9048.chunk.js` 与 `apiv3.shanbay.com` 实测）。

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
