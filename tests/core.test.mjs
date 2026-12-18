import test from 'node:test';
import assert from 'node:assert/strict';
import * as E from '../ui/js/engine.js';
import { createClient, createVocabCache } from '../ui/js/api.js';
import { createSyncCoordinator } from '../ui/js/sync.js';

function makeItems(prefix, n) {
  return Array.from({ length: n }, (_, i) => ({
    item_id: `${prefix}${i + 1}`,
    schedule: 0,
    failed_count: 0,
    updated_at: '2026-12-15T00:00:00Z',
  }));
}

function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

// ---------------- engine.js ----------------

test('engine: sanitizeNotFinished resets dirty finished markers', () => {
  const dirty = [
    { item_id: 'w1', schedule: 3, failed_count: 2 },
    { item_id: 'w2', schedule: 1, failed_count: -1 },
    { item_id: 'w3', schedule: 2, failed_count: 1 },
  ];
  const clean = E.sanitizeNotFinished(dirty, 'a');
  assert.equal(clean[0].schedule, 0);
  assert.equal(clean[0].failed_count, 0);
  assert.equal(clean[1].schedule, 0);
  assert.equal(clean[1].failed_count, 0);
  assert.equal(clean[2].schedule, 2);
  assert.equal(clean[2].failed_count, 1);
});

test('engine: full 0 -> 1 -> 2 -> 3 lifecycle and 9/17 splice offsets', () => {
  const s = E.createSession({
    queueData: { a_not_finished_items: makeItems('a', 25), c_not_finished_items: [] },
    statusData: {
      a_count: 25,
      a_finished_count: 0,
      c_count: 0,
      c_finished_count: 0,
      date: '2026-12-15',
      learning_time: 100,
    },
    studyOrder: E.STUDY_ORDER.NEW_FIRST,
  });

  assert.equal(E.selectCurrent(s).item.item_id, 'a1');
  E.markHint(s);
  E.markForget(s);
  const r1 = E.commitAndAdvance(s);
  assert.equal(r1.committed.schedule, E.SCHEDULE.UNKNOWN);
  assert.equal(r1.committed.failed_count, 1.5);
  assert.equal(s.study.count.newFinished, 0);
  assert.equal(s.queues[0].map(x => x.item_id).indexOf('a1'), 8);

  for (let step = 0; step < 8; step++) {
    E.markKnow(s);
    const res = E.commitAndAdvance(s);
    if (step === 5) {
      assert.equal(res.enterSummary, true);
      assert.equal(s.summaryItems.length, 7);
    }
  }

  assert.equal(E.selectCurrent(s).item.item_id, 'a1');
  assert.equal(E.selectCurrent(s).item.schedule, E.SCHEDULE.UNKNOWN);

  E.markKnow(s);
  const r2 = E.commitAndAdvance(s);
  assert.equal(r2.committed.schedule, E.SCHEDULE.TEST);
  assert.equal(r2.committed.failed_count, 1.5);
  assert.equal(s.finishedNewVocabs.some(x => x.item_id === 'a1'), false);
  assert.equal(s.queues[0].map(x => x.item_id).indexOf('a1'), 16);

  for (let step = 0; step < 16; step++) {
    E.markKnow(s);
    E.commitAndAdvance(s);
  }

  assert.equal(E.selectCurrent(s).item.item_id, 'a1');
  assert.equal(E.selectCurrent(s).item.schedule, E.SCHEDULE.TEST);
  E.markKnow(s);
  const r3 = E.commitAndAdvance(s);
  assert.equal(r3.committed.schedule, E.SCHEDULE.KNOWN);
  assert.equal(r3.committed.failed_count, 1.5);
  assert.equal(r3.allEmpty, true);
  assert.equal(s.study.count.newFinished, 25);

  const payload = E.buildPutPayload(s, 220);
  assert.equal(payload.a_items.length, 0);
  assert.equal(payload.a_items_known.length, 25);
  assert.equal(payload.learning_time, 220);
  const savedA1 = payload.a_items_known.find(x => x.item_id === 'a1');
  assert.equal(savedA1.schedule, 3);
  assert.equal(savedA1.failed_count, 1.5);
});

test('engine: revert actions, queue switch boundary, and MIXED interleaving', () => {
  const s = E.createSession({
    queueData: { a_not_finished_items: makeItems('x', 1), c_not_finished_items: makeItems('c', 1) },
    statusData: { a_count: 1, c_count: 1, date: '2026-12-15', learning_time: 10 },
    studyOrder: E.STUDY_ORDER.REVIEW_FIRST,
  });

  E.markTooSimple(s);
  assert.equal(s.vocabUpdater.failed_count, -1);
  assert.equal(E.revertSimple(s).backToTest, true);

  E.markKnow(s);
  E.markTooSimple(s);
  assert.equal(E.revertSimple(s).backToTest, false);
  assert.equal(s.vocabUpdater.schedule, E.SCHEDULE.KNOWN);
  assert.equal(s.vocabUpdater.failed_count, 0);

  E.revertToUnknow(s);
  assert.equal(s.vocabUpdater.schedule, E.SCHEDULE.UNKNOWN);
  assert.equal(s.vocabUpdater.failed_count, 1);

  E.revertToKnow(s);
  const step = E.commitAndAdvance(s);
  assert.equal(step.enterSummary, true, 'switching from review queue to new queue enters summary');
  assert.equal(E.selectCurrent(s).item.item_id, 'x1');

  const mixed = E.createSession({
    queueData: { a_not_finished_items: makeItems('a', 4), c_not_finished_items: makeItems('c', 8) },
    statusData: { a_count: 4, c_count: 8, date: '2026-12-15', learning_time: 50 },
    studyOrder: E.STUDY_ORDER.MIXED,
  });
  assert.deepEqual(
    mixed.queues[0].slice(0, 6).map(x => x.item_id),
    ['c1', 'c2', 'a1', 'c3', 'c4', 'a2']
  );
  const p = E.buildPutPayload(mixed, 60);
  assert.equal(p.a_items.length + p.a_items_known.length, 4);
  assert.equal(p.c_items.length + p.c_items_known.length, 8);
});

test('engine (bbdc): Leitner 3-level new-word progression, level retention, and revert actions', () => {
  const s = E.createSession({
    bbdc: true,
    queueData: { a_not_finished_items: makeItems('n', 12), c_not_finished_items: [] },
    statusData: { a_count: 12, a_finished_count: 0, c_count: 0, c_finished_count: 0, date: '2026-12-18' },
    studyOrder: E.STUDY_ORDER.NEW_FIRST,
  });

  // Level 0 初见点认识 + 标太简单 + 撤销太简单：必须恢复到认识预览态 (schedule=1, action='know') 而非退回正面
  E.markKnow(s);
  assert.equal(s.vocabUpdater.schedule, 1);
  E.markTooSimple(s);
  assert.equal(s.vocabUpdater.schedule, E.SCHEDULE.KNOWN);
  const rev = E.revertSimple(s);
  assert.equal(rev.backToTest, false);
  assert.equal(s.vocabUpdater.schedule, 1);

  // 第 1 次认识：0 -> 1，插回第 9 位 (index 8)，尚未毕业
  const r1 = E.commitAndAdvance(s);
  assert.equal(r1.action, 'know');
  assert.equal(r1.committed.schedule, 1);
  assert.equal(s.study.count.newFinished, 0);
  assert.equal(s.queues[0].map(x => x.item_id).indexOf('n1'), 8);

  // 把前 8 个词用太简单出队，让 n1 回到队首
  for (let i = 0; i < 8; i++) {
    E.markTooSimple(s);
    const step = E.commitAndAdvance(s);
    assert.equal(step.action, 'too_easy');
  }
  assert.equal(E.selectCurrent(s).item.item_id, 'n1');
  assert.equal(E.selectCurrent(s).item.schedule, 1);

  // 在 level 1 点不认识：必须保持当前级别 1（不退回 0），且 newFinished 保持之前已完结的 8 不增
  E.markKnow(s);
  E.revertToUnknow(s);
  const rFail = E.commitAndAdvance(s);
  assert.equal(rFail.action, 'unknow');
  assert.equal(rFail.committed.schedule, 1);
  assert.equal(s.study.count.newFinished, 8);

  // 清空其余 3 个词，只剩 n1 连续通过 level 1 -> 2 -> 3 毕业
  for (let i = 0; i < 3; i++) {
    E.markTooSimple(s);
    E.commitAndAdvance(s);
  }
  assert.equal(E.selectCurrent(s).item.item_id, 'n1');
  E.markUnknow(s);
  E.revertToKnow(s);
  const r2 = E.commitAndAdvance(s);
  assert.equal(r2.action, 'know');
  assert.equal(r2.committed.schedule, 2);
  assert.equal(r2.allEmpty, false);

  E.markKnow(s);
  const r3 = E.commitAndAdvance(s);
  assert.equal(r3.action, 'know');
  assert.equal(r3.committed.schedule, E.SCHEDULE.KNOWN);
  assert.equal(r3.allEmpty, true);
  assert.equal(s.study.count.newFinished, 12);
});

test('engine (bbdc): SuperMemory review offsets (10/15), 3-fail promotion, and mid-review resume', () => {
  const cItems = makeItems('r', 20);
  // r2 模拟重启后从服务端/本地恢复的 st=4 半程复习词 (r1=1, cFail=0, reSuccess=1, testMode=1)
  cItems[1] = {
    item_id: 'r2',
    schedule: 2,
    failed_count: 1,
    type: 'c',
    bbdcRev: { r1: 1, cFail: 0, reSuccess: 1, testMode: 1 },
  };
  const s = E.createSession({
    bbdc: true,
    queueData: { a_not_finished_items: [], c_not_finished_items: cItems },
    statusData: { a_count: 0, c_count: 20, date: '2026-12-18' },
    studyOrder: E.STUDY_ORDER.REVIEW_FIRST,
  });

  // r1 初见不认识：插回第 10 位 (index 9)
  E.markUnknow(s);
  const step1 = E.commitAndAdvance(s);
  assert.equal(step1.action, 'unknow');
  assert.equal(s.queues[0].map(x => x.item_id).indexOf('r1'), 9);

  // r2 已处于 cFail=0 的二次确认态：一次认识即可直接毕业
  assert.equal(E.selectCurrent(s).item.item_id, 'r2');
  E.markKnow(s);
  const stepR2 = E.commitAndAdvance(s);
  assert.equal(stepR2.committed.schedule, E.SCHEDULE.KNOWN);
  assert.equal(s.study.count.oldFinished, 1);

  // 将 r3..r10 直接认识毕业（共 8 词），使 r1 回到队首
  for (let i = 0; i < 8; i++) {
    E.markKnow(s);
    E.commitAndAdvance(s);
  }
  assert.equal(E.selectCurrent(s).item.item_id, 'r1');

  // r1 第 2 次不认识 + 第 3 次不认识：触发 SuperMemory cFail >= 3 晋级清零 cFail，再点 1 次认识直接毕业
  E.markUnknow(s);
  E.commitAndAdvance(s);
  while (E.selectCurrent(s).item.item_id !== 'r1') {
    E.markKnow(s);
    E.commitAndAdvance(s);
  }
  E.markUnknow(s);
  const thirdFail = E.commitAndAdvance(s);
  assert.equal(thirdFail.committed.schedule, E.SCHEDULE.TEST, '3rd consecutive fail resets cFail to 0');
  while (E.selectCurrent(s).item.item_id !== 'r1') {
    E.markKnow(s);
    E.commitAndAdvance(s);
  }
  E.markKnow(s);
  const grad = E.commitAndAdvance(s);
  assert.equal(grad.committed.schedule, E.SCHEDULE.KNOWN);
  assert.equal(grad.allEmpty, true);
  assert.equal(s.study.count.oldFinished, 20);
});

// ---------------- api.js ----------------

test('api: createClient catches IPC rejection and timeout without throwing', async () => {
  const failing = createClient(() => Promise.reject(new Error('ipc down')));
  const r1 = await failing.bootstrap('REVIEW_FIRST');
  assert.equal(r1.ok, false);
  assert.equal(r1._ipcError, true);
  assert.equal(r1.error, 'ipc down');

  const invoked = [];
  const recorder = createClient((cmd, args) => {
    invoked.push({ cmd, args });
    return cmd === 'set_chrome_theme' ? 'native-dcomp' : null;
  });
  assert.equal(await recorder.setChromeTheme('light', 'glass', 0.72), 'native-dcomp');
  assert.equal(await recorder.setChromeTheme('dark', 'glass', 0, true), 'native-dcomp');
  await recorder.setWindowOpacity('light', 'glass', 0.65);
  await recorder.openPopover('settings', { loggedIn: true, bookTitle: 'CET-6', toggle: true });
  await recorder.dispatchMainAction({ type: 'selectBook', bookId: 'b1' });
  assert.deepEqual(invoked, [
    { cmd: 'set_chrome_theme', args: { theme: 'light', material: 'glass', opacity: 0.72 } },
    {
      cmd: 'set_chrome_theme',
      args: { theme: 'dark', material: 'glass', opacity: 0, allowCapture: true },
    },
    { cmd: 'set_window_opacity', args: { theme: 'light', material: 'glass', opacity: 0.65 } },
    {
      cmd: 'open_popover',
      args: { view: 'settings', closable: true, loggedIn: true, bookTitle: 'CET-6', toggle: true },
    },
    { cmd: 'dispatch_main_action', args: { action: { type: 'selectBook', bookId: 'b1' } } },
  ]);

  // 对称 BBDC IPC 路由与词典隔离：dictId === 'bbdc' 走 bbdc_fetch_words，其余走扇贝 fetch_words_batch
  invoked.length = 0;
  await recorder.bbdcBootstrap('MIXED', 20);
  await recorder.fetchWordsBatch(['abandon', 'conduct'], 'bbdc', 'cet4');
  await recorder.fetchWordsBatch(['101'], 'dict_sb', 'book_sb');
  await recorder.bbdcStageAnswer({ item_id: 'conduct', item_type: 'a', action: 'know' });
  await recorder.bbdcSync({ learning_time: 85 });
  await recorder.bbdcGetBooks();
  await recorder.bbdcSelectBook('cet6');
  await recorder.bbdcNextTurn();
  await recorder.bbdcStartQr();
  await recorder.bbdcPollQr('wx-state', '408');
  await recorder.bbdcLogout();
  assert.deepEqual(invoked, [
    { cmd: 'bbdc_bootstrap', args: { order: 'MIXED', prefetch: 20 } },
    { cmd: 'bbdc_fetch_words', args: { ids: ['abandon', 'conduct'] } },
    { cmd: 'fetch_words_batch', args: { ids: ['101'], dictId: 'dict_sb', bookId: 'book_sb' } },
    {
      cmd: 'bbdc_stage_answer',
      args: { payload: { item_id: 'conduct', item_type: 'a', action: 'know' } },
    },
    { cmd: 'bbdc_sync', args: { payload: { learning_time: 85 } } },
    { cmd: 'bbdc_get_books', args: undefined },
    { cmd: 'bbdc_select_book', args: { bookId: 'cet6' } },
    { cmd: 'bbdc_next_turn', args: undefined },
    { cmd: 'bbdc_start_qr', args: undefined },
    { cmd: 'bbdc_poll_qr', args: { uuid: 'wx-state', last: '408' } },
    { cmd: 'bbdc_logout', args: undefined },
  ]);
});

test('vendor: anime.esm.min.js exposes standalone ESM animation primitives', async () => {
  const anime = await import('../ui/js/vendor/anime.esm.min.js');
  assert.equal(typeof anime.animate, 'function');
  assert.equal(typeof anime.spring, 'function');
  assert.equal(typeof anime.stagger, 'function');
  assert.equal(typeof anime.remove, 'function');
  const s = anime.spring({ bounce: 0.2, duration: 240 });
  assert.equal(typeof s.ease, 'function');
  assert.equal(s.duration, 240);
});

test('api: vocabCache batches at low watermark, deduplicates in-flight, and isolates epochs', async () => {
  const calls = [];
  const pendingReq = deferred();
  const fakeClient = {
    fetchWordsBatch(ids) {
      calls.push(ids.slice());
      return pendingReq.promise;
    },
  };
  const vc = createVocabCache(fakeClient, { batchSize: 20, lowWatermark: 6 });
  const allIds = Array.from({ length: 40 }, (_, i) => `w${i + 1}`);
  const initial = {};
  for (let i = 0; i < 20; i++) initial[allIds[i]] = { id: allIds[i], word: allIds[i] };
  vc.seed(initial);

  // w1..w15 剩余覆盖 >= 6，不应触发任何预取请求
  for (let i = 0; i < 15; i++) {
    const r = await vc.ensure(allIds[i], allIds.slice(i), { dictId: 'd', bookId: 'b' });
    assert.equal(r.detail.id, allIds[i]);
  }
  assert.equal(calls.length, 0);

  // 到 w16 时剩余连续覆盖仅 5 个 (w16..w20)，触发一次满额 20 词预取 (w21..w40)
  await vc.ensure('w16', allIds.slice(15), { dictId: 'd', bookId: 'b' });
  assert.equal(calls.length, 1);
  assert.equal(calls[0].length, 20);
  assert.equal(calls[0][0], 'w21');

  // w17..w20 在途期间不再重复发请求
  for (let i = 16; i < 20; i++) {
    await vc.ensure(allIds[i], allIds.slice(i), { dictId: 'd', bookId: 'b' });
  }
  assert.equal(calls.length, 1);

  // 快速切到正在预取中的 w21：必须等待已有 Promise，不能返回 null 或重发请求
  const waitW21 = vc.ensure('w21', allIds.slice(20), { dictId: 'd', bookId: 'b' });
  assert.equal(calls.length, 1);
  const nextWords = {};
  for (let i = 20; i < 40; i++) nextWords[allIds[i]] = { id: allIds[i], word: allIds[i] };
  pendingReq.resolve({ ok: true, auth_expired: false, words: nextWords });
  const r21 = await waitW21;
  assert.equal(r21.detail.id, 'w21');

  // clear() 后旧在途批次绝不污染新词书缓存
  const staleDef = deferred();
  const vc2 = createVocabCache({ fetchWordsBatch: () => staleDef.promise }, { batchSize: 10, lowWatermark: 3 });
  const pOld = vc2.ensure('old1', ['old1'], { dictId: 'd1', bookId: 'b1' });
  vc2.clear();
  staleDef.resolve({ ok: true, words: { old1: { id: 'old1', word: 'stale' } } });
  await pOld;
  assert.equal(vc2.get('old1'), null);
});

// ---------------- sync.js ----------------

test('sync: debounces rapid steps into a single PUT and flush awaits latest version', async () => {
  const sent = [];
  const d1 = deferred();
  const d2 = deferred();
  let callIdx = 0;

  const coord = createSyncCoordinator({
    debounceMs: 25,
    sendSync(payload, reason) {
      sent.push({ payload, reason });
      callIdx += 1;
      return callIdx === 1 ? d1.promise : d2.promise;
    },
  });

  // 连续 3 次非立即调度合并为 1 次
  let counter = 0;
  coord.schedule(() => ({ n: ++counter }));
  coord.schedule(() => ({ n: ++counter }));
  coord.schedule(() => ({ n: ++counter }));
  assert.equal(sent.length, 0);
  assert.equal(coord.isDirty(), true);

  await new Promise(r => setTimeout(r, 45));
  assert.equal(sent.length, 1);

  // 第一次同步在途期间发生新变更并调用 flush()，flush 必须等第二次同步完成
  let flushDone = false;
  coord.schedule(() => ({ n: 99 }));
  const flushPromise = coord.flush('app_close').then(r => {
    flushDone = true;
    return r;
  });

  d1.resolve({ ok: true, learning_time: 120 });
  await new Promise(r => setTimeout(r, 10));
  assert.equal(flushDone, false, 'flush must wait for the newer in-flight version');
  assert.equal(sent.length, 2);
  assert.equal(sent[1].payload.n, 99);

  d2.resolve({ ok: true, learning_time: 125 });
  const res = await flushPromise;
  assert.equal(res.ok, true);
  assert.equal(flushDone, true);
  assert.equal(coord.isDirty(), false);
  coord.destroy();
});

test('sync: reset mid-flight ignores stale response and still flushes new epoch', async () => {
  const sent = [];
  const dOld = deferred();
  const dNew = deferred();
  let n = 0;
  const events = [];

  const coord = createSyncCoordinator({
    debounceMs: 1000,
    sendSync(payload) {
      sent.push(payload);
      return ++n === 1 ? dOld.promise : dNew.promise;
    },
    onStateChange: ev => events.push(ev),
  });

  coord.schedule(() => ({ book: 'old' }), { immediate: true });
  coord.reset();
  const newFlush = coord.schedule(() => ({ book: 'new' }), { immediate: true });

  // 旧书请求迟到返回错误，不应污染新书
  dOld.resolve({ ok: false, error: 'old_book_err' });
  await new Promise(r => setTimeout(r, 10));
  assert.equal(coord.getError(), '');
  assert.equal(sent.length, 2);
  assert.equal(sent[1].book, 'new');

  dNew.resolve({ ok: true, learning_time: 50 });
  const res = await newFlush;
  assert.equal(res.ok, true);
  assert.equal(coord.isDirty(), false);
  assert.equal(events.some(e => e.error === 'old_book_err'), false);
  coord.destroy();
});

test('sync: failure preserves dirty flag and surfaces authExpired', async () => {
  let sawExpired = false;
  const coord = createSyncCoordinator({
    debounceMs: 1000,
    sendSync: async () => ({ ok: false, auth_expired: true, error: 'expired' }),
    onStateChange: ev => {
      if (ev.authExpired) sawExpired = true;
    },
  });

  const res = await coord.schedule(() => ({ x: 1 }), { immediate: true });
  assert.equal(res.ok, false);
  assert.equal(coord.isDirty(), true);
  assert.equal(coord.getError(), 'expired');
  assert.equal(sawExpired, true);
  coord.destroy();
});
