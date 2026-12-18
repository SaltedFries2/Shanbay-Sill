import * as Engine from './engine.js';
import { createClient, createVocabCache } from './api.js';
import { createSyncCoordinator } from './sync.js';
import { createAudioController } from './audio.js';
import * as Motion from './motion.js';

const $ = sel => document.querySelector(sel);
const tauri = window.__TAURI__;
const appWindow = tauri && tauri.window ? tauri.window.getCurrentWindow() : null;
// 使用窗口级 listen（EventTarget::Window），确保仅接收发往 main 的定向事件。
const listen =
  appWindow && typeof appWindow.listen === 'function'
    ? (event, handler) => appWindow.listen(event, handler)
    : null;

const api = createClient((cmd, args) => {
  if (!tauri || !tauri.core) {
    return Promise.reject(new Error('Tauri runtime unavailable'));
  }
  return tauri.core.invoke(cmd, args);
});

const vocabCache = createVocabCache(api, { batchSize: 20, lowWatermark: 6 });
const audio = createAudioController();

window.addEventListener('error', e => {
  const src = (e.filename || '').split('/').pop();
  api.logError(`${e.message} (${src}:${e.lineno})`);
});
window.addEventListener('unhandledrejection', e => {
  api.logError('unhandledrejection: ' + String((e.reason && e.reason.message) || e.reason));
});

const CONCRETE_THEMES = new Set(['dark', 'forest', 'slate', 'espresso', 'light', 'paper', 'mist']);
const VALID_THEMES = new Set([...CONCRETE_THEMES, 'system']);
const VALID_MATERIALS = new Set(['solid', 'glass']);
const systemLightMq =
  typeof window.matchMedia === 'function' ? window.matchMedia('(prefers-color-scheme: light)') : null;

function setGlassEngineAttr(engine) {
  if (typeof engine === 'string') {
    app.glassEngine = engine;
  }
  if (app.settings.material !== 'glass' || !app.glassEngine || app.glassEngine === 'none') {
    document.documentElement.removeAttribute('data-glass-engine');
  } else {
    document.documentElement.setAttribute('data-glass-engine', app.glassEngine);
  }
}

function resolveTheme(pref) {
  if (pref === 'system') {
    return systemLightMq && systemLightMq.matches ? 'light' : 'dark';
  }
  return CONCRETE_THEMES.has(pref) ? pref : 'dark';
}

const DEFAULT_SETTINGS = {
  theme: 'dark',
  material: 'solid',
  opacity: 1,
  glassAllowCapture: false,
  accent: 'US',
  autoAudio: 'all',
  studyOrder: Engine.STUDY_ORDER.REVIEW_FIRST,
  showSummary: false,
  fontScale: 1,
  maskWord: false,
  maskDef: true,
  provider: 'shanbay',
};

function isBbdcMode() {
  return app.settings.provider === 'bbdc';
}

function normalizeOpacity(val, material = 'solid') {
  const n = Number(val);
  if (!Number.isFinite(n)) return 1;
  const min = material === 'glass' ? 0 : 0.2;
  return Math.round(Math.max(min, Math.min(1, n)) * 100) / 100;
}

const ACTIVE_IDLE_MS = 60_000;

const app = {
  settings: { ...DEFAULT_SETTINGS },
  appliedTheme: null,
  glassEngine: 'none',
  glassEngineEpoch: 0,
  book: null,
  session: null,
  phase: 'loading', // loading | setup | wait | test | detail | summary | done | error
  enteredFromKnow: false,
  revertedFromKnow: false,
  peekedSummaryIds: new Set(),
  activeSeconds: 0,
  lastActivityAt: Date.now(),
  waitTimer: null,
  bootSeq: 0,
  renderSeq: 0,
  sessionProvider: 'shanbay',
};

let suppressSyncAuthPopover = false;
// FIFO 内存推进队列：确保快速连续切词与切书/关窗 flush 之间严格保序且零竞态。
let stageChain = Promise.resolve();

const sync = createSyncCoordinator({
  debounceMs: 3000,
  sendSync: payload =>
    payload && payload.provider === 'bbdc' ? api.bbdcSync(payload) : api.syncQueue(payload),
  onStateChange: ({ learningTime, authExpired }) => {
    if (app.session && typeof learningTime === 'number') {
      app.session.study.learningTime = Math.max(app.session.study.learningTime, learningTime);
    }
    renderTopMeta();
    if (authExpired && app.phase !== 'setup') {
      handleAuthExpired({ openPopover: !suppressSyncAuthPopover });
    }
  },
});

async function flushStageAndSync(reason) {
  await stageChain;
  if (sync.isDirty()) {
    return await sync.flush(reason);
  }
  return { ok: true, auth_expired: false, error: null };
}

// ---------------- 通用工具 ----------------

function escapeHtml(str) {
  return String(str == null ? '' : str)
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;')
    .replace(/'/g, '&#39;');
}

function formatExampleHtml(raw) {
  return String(raw || '')
    .split(/(<vocab[^>]*>.*?<\/vocab>)/gi)
    .map(part => {
      const m = part.match(/^<vocab[^>]*>(.*?)<\/vocab>$/i);
      return m ? '<span class="vocab-hl">' + escapeHtml(m[1]) + '</span>' : escapeHtml(part);
    })
    .join('');
}

let toastTimer = null;
function toast(msg) {
  const el = $('#toast');
  if (!el) return;
  el.textContent = msg;
  Motion.animateToastShow(el);
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => Motion.animateToastHide(el), 1300);
}

function pickPhonetic(detail) {
  if (!detail) return '';
  const ipa =
    app.settings.accent === 'UK' ? detail.ipa_uk || detail.ipa_us : detail.ipa_us || detail.ipa_uk;
  return ipa ? `/${ipa}/` : '';
}

function pickWordAudioUrl(detail) {
  if (!detail) return '';
  return app.settings.accent === 'UK'
    ? detail.audio_uk || detail.audio_us || ''
    : detail.audio_us || detail.audio_uk || '';
}

function pickExampleAudioUrl(ex) {
  if (!ex) return '';
  return app.settings.accent === 'UK'
    ? ex.audio_uk || ex.audio_us || ''
    : ex.audio_us || ex.audio_uk || '';
}

function playCurrentWordAudio() {
  if (!app.session) return;
  const cur = Engine.selectCurrent(app.session);
  const d = cur.item && vocabCache.get(cur.item.item_id);
  const url = pickWordAudioUrl(d);
  if (url) audio.play(url, true);
}

function playFirstExampleAudio() {
  if (!app.session) return;
  const cur = Engine.selectCurrent(app.session);
  const d = cur.item && vocabCache.get(cur.item.item_id);
  const ex0 = d && d.examples && d.examples[0];
  const url = pickExampleAudioUrl(ex0);
  if (url) audio.play(url, false);
}

function buildSyncPayload() {
  if (!app.session || !app.book) return null;
  const body = Engine.buildPutPayload(app.session, app.session.study.learningTime);
  body.book = app.book.book_id;
  body.session_seconds = app.activeSeconds;
  body.provider = app.sessionProvider;
  return body;
}

// ---------------- 设置与视觉 ----------------

function persistSettings() {
  api.saveSettings(app.settings);
}

function applyOpacityVisual(opacity, material = app.settings.material) {
  const op = normalizeOpacity(opacity, material);
  document.documentElement.style.setProperty('--win-opacity', String(op));
  document.documentElement.setAttribute('data-translucent', op < 0.995 ? '1' : '0');
  return op;
}

function applyVisualSettings(pushChrome = false) {
  const pref = VALID_THEMES.has(app.settings.theme) ? app.settings.theme : 'dark';
  const material = VALID_MATERIALS.has(app.settings.material) ? app.settings.material : 'solid';
  const opacity = applyOpacityVisual(app.settings.opacity, material);
  app.settings.opacity = opacity;
  const resolved = resolveTheme(pref);
  document.documentElement.setAttribute('data-theme', resolved);
  document.documentElement.setAttribute('data-material', material);
  if (material !== 'glass') {
    const shell = $('.app-shell');
    if (shell) {
      shell.style.removeProperty('--mx');
      shell.style.removeProperty('--my');
    }
  }
  setGlassEngineAttr();
  document.documentElement.style.setProperty('--font-scale', String(app.settings.fontScale || 1));
  const allowCapture = Boolean(app.settings.glassAllowCapture);
  const chromeKey = `${pref}:${resolved}:${material}:${allowCapture ? 1 : 0}`;
  const changed = app.appliedTheme !== chromeKey;
  app.appliedTheme = chromeKey;
  if (pushChrome && changed) {
    api.setChromeTheme(pref, material, opacity, allowCapture).then(engine => {
      if (app.appliedTheme === chromeKey && typeof engine === 'string' && app.glassEngineEpoch === 0) {
        setGlassEngineAttr(engine);
      }
    });
  }
}

let lastProgText = '';
function renderTopMeta() {
  if (!app.session) return;
  const c = app.session.study.count;
  const nextText = `${c.oldFinished}/${c.oldTotal} · ${c.newFinished}/${c.newTotal}`;
  const progEl = $('#progText');
  progEl.textContent = nextText;
  if (lastProgText && lastProgText !== nextText) {
    Motion.animateProgressTick(progEl);
  }
  lastProgText = nextText;
  const bookName = (app.book && app.book.title) || '';
  $('#topMeta').title = `${bookName} | 复习 ${c.oldFinished}/${c.oldTotal} · 新词 ${c.newFinished}/${c.newTotal}`;
  $('#syncRetryBtn').hidden = !sync.getError();
}

let lastDockSig = '';
function setDock(mode, html) {
  const dock = $('#dock');
  if (!mode) {
    lastDockSig = '';
    dock.hidden = true;
    dock.innerHTML = '';
    return;
  }
  const sig = `${mode}:${html}`;
  if (sig === lastDockSig && !dock.hidden) return;
  lastDockSig = sig;
  dock.hidden = false;
  dock.className = 'dock ' + mode;
  dock.innerHTML = html;
  Motion.animateDockEnter(dock);
}

// ---------------- 独立悬浮窗（设置 / 登录） ----------------

function openSettingsPopover(toggle = false) {
  api.openPopover('settings', {
    closable: true,
    loggedIn: app.phase !== 'setup',
    bookTitle: (app.book && app.book.title) || '',
    toggle,
  });
}

function openLoginPopover(closable = true) {
  api.openPopover('login', {
    closable,
    loggedIn: false,
    toggle: false,
  });
}

function handleAuthExpired({ openPopover = true } = {}) {
  audio.stop();
  clearTimeout(app.waitTimer);
  sync.reset();
  vocabCache.clear();
  app.phase = 'setup';
  app.session = null;
  app.book = null;
  $('#progText').textContent = '未登录';
  $('#syncRetryBtn').hidden = true;
  $('#stage').innerHTML = `<div class="center-msg">${
    isBbdcMode() ? '不背单词登录态已过期，请重新扫码' : '登录态已过期，请重新扫码'
  }</div>`;
  setDock('one', '<button class="stealth-btn" data-action="openLogin" type="button">扫码登录</button>');
  if (openPopover) openLoginPopover(false);
}

// ---------------- 初始化与视图渲染 ----------------

async function boot({ openLogin = true } = {}) {
  const myBoot = ++app.bootSeq;
  app.renderSeq += 1;
  clearTimeout(app.waitTimer);
  audio.stop();
  sync.reset();
  const bbdcMode = isBbdcMode();
  if (app.sessionProvider !== (bbdcMode ? 'bbdc' : 'shanbay')) {
    vocabCache.clear();
  }
  app.sessionProvider = bbdcMode ? 'bbdc' : 'shanbay';
  app.phase = 'loading';
  app.session = null;
  app.book = null;
  setDock(null, '');
  $('#syncRetryBtn').hidden = true;
  $('#stage').innerHTML = '<div class="center-msg">加载中…</div>';

  const data = bbdcMode
    ? await api.bbdcBootstrap(app.settings.studyOrder, 20)
    : await api.bootstrap(app.settings.studyOrder, 20);
  if (myBoot !== app.bootSeq) return;

  if (!data || data._ipcError) {
    app.phase = 'error';
    $('#progText').textContent = '异常';
    $('#stage').innerHTML = `<div class="center-msg">${escapeHtml((data && data.error) || '连接失败')}</div>`;
    setDock('one', '<button class="stealth-btn" data-action="boot" type="button">重连</button>');
    return;
  }

  if (!data.logged_in) {
    if (data.auth_expired) {
      handleAuthExpired({ openPopover: openLogin });
      return;
    }
    app.phase = 'setup';
    app.session = null;
    app.book = null;
    $('#progText').textContent = '未登录';
    $('#stage').innerHTML = `<div class="center-msg">${
      bbdcMode ? '请使用微信扫码登录不背单词' : '请扫码登录扇贝'
    }</div>`;
    setDock('one', '<button class="stealth-btn" data-action="openLogin" type="button">扫码登录</button>');
    if (openLogin) openLoginPopover(false);
    return;
  }

  if (data.error) {
    app.phase = 'error';
    $('#progText').textContent = '离线';
    $('#stage').innerHTML = `<div class="center-msg">${escapeHtml(data.error)}</div>`;
    setDock('one', '<button class="stealth-btn" data-action="boot" type="button">重试</button>');
    return;
  }

  if (!data.book || !data.book.book_id) {
    app.phase = 'error';
    app.book = null;
    $('#progText').textContent = '未选书';
    $('#stage').innerHTML = '<div class="center-msg">请在设置中选择词书</div>';
    setDock('one', '<button class="stealth-btn" data-action="openSettings" type="button">打开设置</button>');
    if (bbdcMode && openLogin) openSettingsPopover(false);
    return;
  }

  app.book = data.book;

  if (data.not_ready) {
    app.phase = 'wait';
    $('#progText').textContent = '准备中';
    $('#stage').innerHTML = '<div class="center-msg">今日词表准备中…</div>';
    app.waitTimer = setTimeout(() => {
      if (myBoot === app.bootSeq) boot();
    }, 3000);
    return;
  }

  if (data.prefetched_words) {
    vocabCache.seed(data.prefetched_words);
  }

  app.session = Engine.createSession({
    queueData: data.queue || {},
    statusData: data.statuses || {},
    studyOrder: app.settings.studyOrder,
    bbdc: bbdcMode,
  });
  app.activeSeconds = 0;
  app.lastActivityAt = Date.now();
  renderTopMeta();

  await showCurrentOrDone();
}

async function showCurrentOrDone() {
  const myRender = ++app.renderSeq;
  audio.stop();
  if (!app.session) return;

  const cur = Engine.selectCurrent(app.session);
  renderTopMeta();

  if (!cur.item) {
    renderDoneView();
    return;
  }

  const pending = Engine.listPendingIds(app.session);
  const ctx = {
    dictId: (app.book && app.book.dictionary_id) || '',
    bookId: (app.book && app.book.book_id) || '',
  };

  let detail = vocabCache.get(cur.item.item_id);
  if (!detail) {
    $('#stage').innerHTML = '<div class="center-msg">…</div>';
    setDock(null, '');
    const res = await vocabCache.ensure(cur.item.item_id, pending, ctx);
    if (myRender !== app.renderSeq) return;
    if (res.authExpired) {
      handleAuthExpired();
      return;
    }
    detail = res.detail;
  } else {
    vocabCache.maybePrefetch(pending, ctx);
  }

  if (!detail) {
    app.phase = 'error';
    $('#stage').innerHTML = '<div class="center-msg">加载失败</div>';
    setDock('one', '<button class="stealth-btn" data-action="retryWord" type="button">重试</button>');
    return;
  }

  app.phase = 'test';
  app.enteredFromKnow = false;
  app.revertedFromKnow = false;
  renderFrontView(detail);

  if (app.settings.autoAudio === 'all') {
    const url = pickWordAudioUrl(detail);
    if (url) audio.play(url, true);
  }
}

function renderFrontView(detail, direction = 'next') {
  const phon = pickPhonetic(detail);
  const stage = $('#stage');
  stage.innerHTML = `
    <div class="front-wrap">
      <div class="corner-actions">
        <button class="quiet-chip" data-action="tooSimple" type="button" title="太简单 (9)">太简单</button>
      </div>
      <div class="front-word" data-action="playWord" title="点击发音 (P)">${escapeHtml(detail.word)}</div>
      ${phon ? `<div class="phonetic-line" data-action="playWord" title="点击发音 (P)">${escapeHtml(phon)}</div>` : ''}
    </div>
  `;
  Motion.animateFrontEnter(stage, direction);
  setDock(
    'two',
    `
    <button class="stealth-btn" data-action="know" type="button">认识</button>
    <span class="dock-sep" aria-hidden="true"></span>
    <button class="stealth-btn" data-action="unknow" type="button">不认识</button>
  `
  );
}

function renderDetailView(animateIn = false) {
  if (!app.session) return;
  const cur = Engine.selectCurrent(app.session);
  if (!cur.item) return;
  const detail = vocabCache.get(cur.item.item_id);
  if (!detail) return;

  const phon = pickPhonetic(detail);
  const u = app.session.vocabUpdater;
  const isEasy = u.failed_count === -1;

  let toolsHtml = '';
  if (isEasy) {
    toolsHtml = `<button class="quiet-chip always" data-action="revertEasy" type="button">撤销简单</button>`;
  } else if (app.enteredFromKnow && !app.revertedFromKnow) {
    toolsHtml = `
      <button class="quiet-chip always" data-action="revertUnknow" type="button" title="改判为不认识 (2)">不认识</button>
      <button class="quiet-chip always" data-action="tooSimple" type="button" title="太简单 (9)">太简单</button>
    `;
  } else if (app.enteredFromKnow && app.revertedFromKnow) {
    toolsHtml = `
      <button class="quiet-chip always" data-action="revertKnow" type="button" title="恢复为认识 (1)">恢复认识</button>
      <button class="quiet-chip always" data-action="tooSimple" type="button" title="太简单 (9)">太简单</button>
    `;
  } else {
    toolsHtml = `<button class="quiet-chip always" data-action="tooSimple" type="button" title="太简单 (9)">太简单</button>`;
  }

  const sensesHtml =
    detail.senses && detail.senses.length
      ? detail.senses
          .map(
            s =>
              `<div class="sense-line">${
                s.pos ? `<span class="sense-pos">${escapeHtml(s.pos)}</span>` : ''
              }${escapeHtml(s.definition_cn)}</div>`
          )
          .join('')
      : '<div class="sense-line">（无释义）</div>';

  // 270x310 紧凑小窗契约：详情卡严格只展示 1 条精选例句，与 V 键 / 自动朗读首条例句保持 1:1 对齐。
  const primaryEx = (detail.examples && detail.examples[0]) || null;
  const exHtml = primaryEx
    ? `
      <div class="examples-list">
        <div class="ex-item" data-ex-idx="0" title="点击播放例句 (V)">
          <div class="ex-en">${formatExampleHtml(primaryEx.content_en)}</div>
          ${primaryEx.content_cn ? `<div class="ex-cn">${escapeHtml(primaryEx.content_cn)}</div>` : ''}
        </div>
      </div>
    `
    : '';

  const stage = $('#stage');
  stage.innerHTML = `
    <div class="detail-wrap">
      <div class="detail-top">
        <div class="detail-word-group">
          <span class="detail-word" data-action="playWord" title="点击发音 (P)">${escapeHtml(detail.word)}</span>
          ${phon ? `<span class="phonetic-line" data-action="playWord" title="点击发音 (P)">${escapeHtml(phon)}</span>` : ''}
        </div>
        <div class="detail-tools">${toolsHtml}</div>
      </div>
      <div class="senses-list">${sensesHtml}</div>
      ${exHtml}
    </div>
  `;
  if (animateIn) Motion.animateDetailEnter(stage);
  setDock('one', '<button class="stealth-btn" data-action="next" type="button">下一个</button>');
}

function renderSummaryView() {
  audio.stop();
  const items = (app.session && app.session.summaryItems) || [];
  const maskW = Boolean(app.settings.maskWord);
  const maskD = Boolean(app.settings.maskDef);

  const rowsHtml = items
    .map(row => {
      const d = vocabCache.get(row.id) || {};
      const s0 = (d.senses && d.senses[0]) || {};
      const def = (s0.pos ? s0.pos + ' ' : '') + (s0.definition_cn || '');
      const peeked = app.peekedSummaryIds.has(row.id);
      return `
        <div class="sum-row" data-sum-id="${escapeHtml(row.id)}">
          <span class="sum-w ${row.isWrong ? 'wrong' : ''} ${maskW && !peeked ? 'masked' : ''}">${escapeHtml(
        d.word || row.id
      )}</span>
          <span class="sum-d ${maskD && !peeked ? 'masked' : ''}">${escapeHtml(def)}</span>
        </div>
      `;
    })
    .join('');

  const stage = $('#stage');
  stage.innerHTML = `
    <div class="summary-wrap">
      <div class="summary-bar">
        <span>小结 (${items.length})</span>
        <div class="summary-toggles">
          <button class="quiet-chip always" id="toggleMaskWord" data-action="toggleMaskWord" type="button">${maskW ? '显词' : '遮词'}</button>
          <button class="quiet-chip always" id="toggleMaskDef" data-action="toggleMaskDef" type="button">${maskD ? '显义' : '遮义'}</button>
        </div>
      </div>
      <div class="summary-list">${rowsHtml}</div>
    </div>
  `;
  Motion.animateSummaryEnter(stage);
  setDock('one', '<button class="stealth-btn" data-action="sumNext" type="button">继续</button>');
}

function updateSummaryMaskClasses() {
  const maskW = Boolean(app.settings.maskWord);
  const maskD = Boolean(app.settings.maskDef);
  const wBtn = $('#toggleMaskWord');
  const dBtn = $('#toggleMaskDef');
  if (wBtn) wBtn.textContent = maskW ? '显词' : '遮词';
  if (dBtn) dBtn.textContent = maskD ? '显义' : '遮义';
  document.querySelectorAll('.sum-row').forEach(row => {
    const peeked = app.peekedSummaryIds.has(row.dataset.sumId);
    const wEl = row.querySelector('.sum-w');
    const dEl = row.querySelector('.sum-d');
    if (wEl) wEl.classList.toggle('masked', maskW && !peeked);
    if (dEl) dEl.classList.toggle('masked', maskD && !peeked);
  });
}

function renderDoneView() {
  app.phase = 'done';
  audio.stop();
  const c = app.session.study.count;
  const stage = $('#stage');
  stage.innerHTML = `
    <div class="center-msg">
      今日已完成<br>
      <span class="done-sub">${c.oldFinished} 复习 · ${c.newFinished} 新词</span>
    </div>
  `;
  Motion.animateCenterEnter(stage);
  setDock('one', '<button class="stealth-btn" id="btnNextTurn" data-action="nextTurn" type="button">再来一组</button>');
}

// ---------------- 学习交互 ----------------

function enterDetail() {
  audio.stop();
  app.phase = 'detail';
  renderDetailView(true);
  if (app.settings.autoAudio !== 'off') {
    playFirstExampleAudio();
  }
}

function handleKnow() {
  if (app.phase !== 'test' || !app.session) return;
  app.enteredFromKnow = true;
  app.revertedFromKnow = false;
  Engine.markKnow(app.session);
  enterDetail();
}

function handleUnknow() {
  if (app.phase !== 'test' || !app.session) return;
  app.enteredFromKnow = false;
  app.revertedFromKnow = false;
  Engine.markUnknow(app.session);
  enterDetail();
}

function handleTooSimple() {
  if (!['test', 'detail'].includes(app.phase) || !app.session) return;
  Engine.markTooSimple(app.session);
  toast('已标为太简单');
  if (app.phase === 'detail') renderDetailView();
  else enterDetail();
}

function handleRevertSimple() {
  if (app.phase !== 'detail' || !app.session) return;
  const res = Engine.revertSimple(app.session);
  if (res.backToTest) {
    const cur = Engine.selectCurrent(app.session);
    const d = cur.item && vocabCache.get(cur.item.item_id);
    if (d) {
      app.phase = 'test';
      renderFrontView(d, 'back');
    } else {
      showCurrentOrDone();
    }
  } else {
    renderDetailView();
  }
}

function handleRevertToUnknow() {
  if (app.phase !== 'detail' || !app.session) return;
  Engine.revertToUnknow(app.session);
  app.revertedFromKnow = true;
  toast('已改为不认识');
  renderDetailView();
}

function handleRevertToKnow() {
  if (app.phase !== 'detail' || !app.session) return;
  Engine.revertToKnow(app.session);
  app.enteredFromKnow = true;
  app.revertedFromKnow = false;
  toast('已改为认识');
  renderDetailView();
}

async function handleNext() {
  if (app.phase !== 'detail' || !app.session) return;
  audio.stop();
  const step = Engine.commitAndAdvance(app.session);
  if (!step.moved) return;

  const immediate = Boolean(step.enterSummary || step.allEmpty);
  const reason = step.allEmpty ? 'done' : step.enterSummary ? 'summary' : 'step';

  if (app.sessionProvider === 'bbdc' && step.committed) {
    const myBoot = app.bootSeq;
    const answerPayload = {
      item_id: step.committed.item_id,
      item_type: step.committed.type || '',
      action: step.action || '',
    };
    // 0ms 立即推进下一词视图；后台按 FIFO 顺序完成内存入队并交由 SyncCoordinator 3s 防抖合并上传。
    stageChain = stageChain
      .then(async () => {
        const ar = await api.bbdcStageAnswer(answerPayload);
        if (myBoot !== app.bootSeq) return;
        if (ar && ar.auth_expired) {
          handleAuthExpired();
          return;
        }
        if (ar && !ar.ok && ar.error) {
          toast(ar.error);
          return;
        }
        sync.schedule(buildSyncPayload, { immediate, reason });
      })
      .catch(() => {});
  } else {
    sync.schedule(buildSyncPayload, { immediate, reason });
  }

  if (step.enterSummary && app.settings.showSummary && !step.allEmpty) {
    app.phase = 'summary';
    app.peekedSummaryIds.clear();
    renderSummaryView();
    return;
  }

  await showCurrentOrDone();
}

async function handleNextTurn() {
  if (!app.book) return;
  const btn = $('#btnNextTurn');
  if (btn) btn.disabled = true;
  try {
    const sr = await flushStageAndSync('next_turn');
    if (!sr.ok) {
      toast('同步失败，请先重试同步');
      return;
    }
    const r =
      app.sessionProvider === 'bbdc'
        ? await api.bbdcNextTurn()
        : await api.nextTurn(app.book.book_id);
    if (r && r.auth_expired) {
      handleAuthExpired();
      return;
    }
    if (r && r.ok) {
      await boot();
    } else {
      toast((r && r.error) || '已达今日上限');
    }
  } finally {
    const curBtn = $('#btnNextTurn');
    if (curBtn) curBtn.disabled = false;
  }
}

// ---------------- 事件委托 ----------------

function handleAction(action) {
  switch (action) {
    case 'boot':
      boot();
      break;
    case 'openLogin':
      openLoginPopover(false);
      break;
    case 'openSettings':
      openSettingsPopover(false);
      break;
    case 'retryWord':
    case 'sumNext':
      showCurrentOrDone();
      break;
    case 'playWord':
      playCurrentWordAudio();
      Motion.animateWordPulse($('.front-word') || $('.detail-word'));
      break;
    case 'know':
      handleKnow();
      break;
    case 'unknow':
      handleUnknow();
      break;
    case 'tooSimple':
      handleTooSimple();
      break;
    case 'revertEasy':
      handleRevertSimple();
      break;
    case 'revertUnknow':
      handleRevertToUnknow();
      break;
    case 'revertKnow':
      handleRevertToKnow();
      break;
    case 'next':
      handleNext();
      break;
    case 'nextTurn':
      handleNextTurn();
      break;
    case 'toggleMaskWord':
      app.settings.maskWord = !app.settings.maskWord;
      app.peekedSummaryIds.clear();
      persistSettings();
      updateSummaryMaskClasses();
      break;
    case 'toggleMaskDef':
      app.settings.maskDef = !app.settings.maskDef;
      app.peekedSummaryIds.clear();
      persistSettings();
      updateSummaryMaskClasses();
      break;
    default:
      break;
  }
}

function bindEvents() {
  const touch = () => {
    app.lastActivityAt = Date.now();
  };
  document.addEventListener('pointerdown', touch, { passive: true });
  document.addEventListener('keydown', touch, { passive: true });
  document.addEventListener('wheel', touch, { passive: true });

  $('#stage').addEventListener('click', e => {
    const actEl = e.target.closest('[data-action]');
    if (actEl) {
      handleAction(actEl.dataset.action);
      return;
    }
    const exEl = e.target.closest('.ex-item');
    if (exEl && app.session) {
      const cur = Engine.selectCurrent(app.session);
      const d = cur.item && vocabCache.get(cur.item.item_id);
      const ex = d && d.examples && d.examples[Number(exEl.dataset.exIdx)];
      const url = pickExampleAudioUrl(ex);
      if (url) audio.play(url, false);
      return;
    }
    const sumRow = e.target.closest('.sum-row');
    if (sumRow) {
      const id = sumRow.dataset.sumId;
      if (app.peekedSummaryIds.has(id)) app.peekedSummaryIds.delete(id);
      else app.peekedSummaryIds.add(id);
      // 仅更新遮罩 class，不整页重绘，避免掐断正在播放的发音。
      const peeked = app.peekedSummaryIds.has(id);
      const wEl = sumRow.querySelector('.sum-w');
      const dEl = sumRow.querySelector('.sum-d');
      if (wEl) wEl.classList.toggle('masked', Boolean(app.settings.maskWord) && !peeked);
      if (dEl) dEl.classList.toggle('masked', Boolean(app.settings.maskDef) && !peeked);
      const d = vocabCache.get(id);
      const url = pickWordAudioUrl(d);
      if (url) audio.play(url, false);
    }
  });

  $('#dock').addEventListener('click', e => {
    const actEl = e.target.closest('[data-action]');
    if (actEl) handleAction(actEl.dataset.action);
  });

  $('#settingsBtn').onclick = () => openSettingsPopover(true);
  $('#syncRetryBtn').onclick = () => sync.flush('manual_retry');

  // 仅在液态玻璃模式下用 rAF 节流更新光标镜面高光坐标
  const shellEl = $('.app-shell');
  let sheenRaf = 0;
  let sheenX = 0;
  let sheenY = 0;
  document.addEventListener(
    'pointermove',
    e => {
      if (app.settings.material !== 'glass' || !shellEl) return;
      sheenX = e.clientX;
      sheenY = e.clientY;
      if (sheenRaf) return;
      sheenRaf = requestAnimationFrame(() => {
        sheenRaf = 0;
        shellEl.style.setProperty('--mx', `${Math.round(sheenX)}px`);
        shellEl.style.setProperty('--my', `${Math.round(sheenY)}px`);
      });
    },
    { passive: true }
  );

  if (systemLightMq && typeof systemLightMq.addEventListener === 'function') {
    systemLightMq.addEventListener('change', () => {
      if (app.settings.theme === 'system') applyVisualSettings(true);
    });
  }

  // 键盘快捷键
  document.addEventListener('keydown', e => {
    if (e.ctrlKey || e.metaKey || e.altKey) return;
    const tag = (e.target && e.target.tagName) || '';
    if (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT') return;

    const k = e.key;
    const low = k.toLowerCase();

    if (k === '1' || low === 'j') {
      e.preventDefault();
      if (app.phase === 'test') handleKnow();
      else if (
        app.phase === 'detail' &&
        app.session &&
        ((app.enteredFromKnow && app.revertedFromKnow) ||
          app.session.vocabUpdater.schedule === Engine.SCHEDULE.UNKNOWN)
      ) {
        handleRevertToKnow();
      }
      return;
    }
    if (k === '2' || low === 'k') {
      e.preventDefault();
      if (app.phase === 'test') handleUnknow();
      else if (app.phase === 'detail' && app.session) {
        const u = app.session.vocabUpdater;
        if (u.failed_count !== -1 && (u.schedule === Engine.SCHEDULE.KNOWN || u.schedule === Engine.SCHEDULE.TEST)) {
          handleRevertToUnknow();
        }
      }
      return;
    }
    if (k === '9' || low === 'l') {
      e.preventDefault();
      if (app.phase === 'detail' && app.session && app.session.vocabUpdater.failed_count === -1) {
        handleRevertSimple();
      } else {
        handleTooSimple();
      }
      return;
    }
    if (k === ' ' || k === 'Enter' || k === 'ArrowRight' || low === 'd' || k === '>' || k === '.') {
      e.preventDefault();
      if (app.phase === 'detail') handleNext();
      else if (app.phase === 'summary') showCurrentOrDone();
      return;
    }
    if (low === 'p') {
      e.preventDefault();
      playCurrentWordAudio();
      return;
    }
    if (low === 'v') {
      e.preventDefault();
      if (app.phase === 'detail') playFirstExampleAudio();
      return;
    }
    if (app.phase === 'summary' && low === 'w') {
      e.preventDefault();
      handleAction('toggleMaskWord');
      return;
    }
    if (app.phase === 'summary' && low === 'e') {
      e.preventDefault();
      handleAction('toggleMaskDef');
    }
  });

  // 窗口隐藏时立即把防抖中的进度落盘并同步
  document.addEventListener('visibilitychange', () => {
    if (document.hidden) {
      flushStageAndSync('hidden');
    }
  });

  // 仅在近期有真实交互时累加学习时长，避免挂机虚增
  setInterval(() => {
    if (document.hidden || !app.session) return;
    if (!['test', 'detail', 'summary'].includes(app.phase)) return;
    if (Date.now() - app.lastActivityAt > ACTIVE_IDLE_MS) return;
    app.activeSeconds += 5;
    app.session.study.learningTime += 5;
  }, 5000);
}

// ---------------- 原生窗口控制 ----------------

function applyWindowState(st) {
  if (!st) return;
  const pinned = Boolean(st.topmost);
  $('#pinBtn').classList.toggle('pinned', pinned);
  $('#pinBtn').title = pinned ? '取消置顶' : '窗口置顶';
  document.documentElement.setAttribute('data-maximized', st.maximized ? '1' : '0');
}

function initWindowBridge() {
  if (!appWindow) return;

  $('#resizeLayer').addEventListener('mousedown', e => {
    const rz = e.target.closest('[data-rz]');
    if (!rz || e.button !== 0) return;
    e.preventDefault();
    e.stopPropagation();
    appWindow.startResizeDragging(rz.dataset.rz).catch(() => {});
  });

  const canDrag = target =>
    !target.closest(
      'button, select, input, textarea, [data-rz], .front-word, .phonetic-line, .detail-word, .sense-line, .ex-item, .sum-row'
    );

  const QUICK_DBLCLICK_MS = 320;
  const QUICK_DBLCLICK_DIST = 6;
  let lastBlankDown = { at: 0, x: 0, y: 0 };

  const isBlankHideZone = target =>
    Boolean(target && canDrag(target) && (target.closest('#topbar') || target.closest('.front-wrap')));

  const hideToTaskbar = () => {
    lastBlankDown.at = 0;
    appWindow.minimize().catch(() => {});
  };

  // 使用屏幕坐标检测快速双击，避免 Windows 上 startDragging() 吞掉 dblclick 或拖窗后同相对位置误触。
  document.addEventListener('mousedown', e => {
    if (e.button !== 0 || !isBlankHideZone(e.target)) {
      lastBlankDown.at = 0;
      return;
    }
    const now = Date.now();
    const moved = Math.hypot(e.screenX - lastBlankDown.x, e.screenY - lastBlankDown.y);
    if (e.detail >= 2 || (now - lastBlankDown.at <= QUICK_DBLCLICK_MS && moved <= QUICK_DBLCLICK_DIST)) {
      e.preventDefault();
      hideToTaskbar();
      return;
    }
    lastBlankDown = { at: now, x: e.screenX, y: e.screenY };
    e.preventDefault();
    appWindow.startDragging().catch(() => {});
  });

  // 取消双击全屏，兼容未被 startDragging 吞并的原生 dblclick，直接快速隐藏到任务栏。
  document.addEventListener('dblclick', e => {
    if (isBlankHideZone(e.target)) {
      e.preventDefault();
      hideToTaskbar();
    }
  });

  window.addEventListener('blur', () => {
    lastBlankDown.at = 0;
  });

  $('#pinBtn').onclick = async () => {
    const st = await api.toggleTopmost();
    applyWindowState(st);
    Motion.animatePinToggle($('#pinBtn'), Boolean(st && st.topmost));
  };
  $('#minBtn').onclick = () => appWindow.minimize().catch(() => {});
  // 统一走 appWindow.close()，由 Rust CloseRequested 拦截并等待 sync.flush 完成
  $('#closeBtn').onclick = () => appWindow.close().catch(() => {});

  if (listen) {
    listen('sill://window-state', ev => applyWindowState(ev.payload)).catch(() => {});
    listen('sill://glass-engine', ev => {
      const p = ev.payload;
      if (p && typeof p === 'object' && typeof p.engine === 'string') {
        const ep = Number(p.epoch) || 0;
        if (ep < app.glassEngineEpoch) return;
        app.glassEngineEpoch = ep;
        setGlassEngineAttr(p.engine);
      } else if (typeof p === 'string') {
        setGlassEngineAttr(p);
      }
    }).catch(() => {});
    listen('sill://opacity-preview', ev => {
      app.settings.opacity = applyOpacityVisual(ev.payload, app.settings.material);
    }).catch(() => {});
    listen('sill://settings-changed', async ev => {
      const next = ev.payload;
      if (!next || typeof next !== 'object') return;
      const prevAccent = app.settings.accent;
      const prevOrder = app.settings.studyOrder;
      const prevProvider = app.settings.provider;
      app.settings = { ...app.settings, ...next };
      applyVisualSettings(false);
      if (prevProvider !== app.settings.provider) {
        suppressSyncAuthPopover = true;
        try {
          await flushStageAndSync('switch_provider');
        } catch (_) {
        } finally {
          suppressSyncAuthPopover = false;
        }
        vocabCache.clear();
        await boot({ openLogin: false });
        return;
      }
      if (prevAccent !== app.settings.accent && app.session) {
        const cur = Engine.selectCurrent(app.session);
        const d = cur.item && vocabCache.get(cur.item.item_id);
        if (d) {
          if (app.phase === 'test') {
            const phonEl = $('.phonetic-line');
            const nextPhon = pickPhonetic(d);
            if (phonEl && nextPhon) phonEl.textContent = nextPhon;
            else renderFrontView(d);
          } else if (app.phase === 'detail') {
            renderDetailView(false);
          }
        }
      }
      if (prevOrder !== app.settings.studyOrder && app.session && ['test', 'detail'].includes(app.phase)) {
        await flushStageAndSync('change_order');
        if (!app.session) return;
        Engine.setStudyOrder(app.session, app.settings.studyOrder);
        await showCurrentOrDone();
      }
    }).catch(() => {});
    listen('sill://main-action', async ev => {
      const act = ev.payload || {};
      if (act.type === 'selectBook') {
        const bid = String(act.bookId || '').trim();
        if (!bid || (app.book && app.book.book_id === bid)) {
          await api.replyPopoverResult({ type: 'selectBook', ok: true });
          return;
        }
        suppressSyncAuthPopover = true;
        let sr;
        try {
          sr = await flushStageAndSync('switch_book');
        } finally {
          suppressSyncAuthPopover = false;
        }
        if (!sr.ok) {
          if (sr.auth_expired) {
            await api.replyPopoverResult({ type: 'selectBook', ok: false, authExpired: true });
          } else {
            await api.replyPopoverResult({
              type: 'selectBook',
              ok: false,
              error: '进度同步失败，请先重试同步',
            });
          }
          return;
        }
        const res = isBbdcMode() ? await api.bbdcSelectBook(bid) : await api.selectBook(bid);
        if (res && res.auth_expired) {
          handleAuthExpired({ openPopover: false });
          await api.replyPopoverResult({ type: 'selectBook', ok: false, authExpired: true });
          return;
        }
        if (res && res.ok) {
          await api.replyPopoverResult({ type: 'selectBook', ok: true });
          vocabCache.clear();
          await boot();
        } else {
          await api.replyPopoverResult({
            type: 'selectBook',
            ok: false,
            error: (res && res.error) || '词书切换失败',
          });
        }
      } else if (act.type === 'logout') {
        try {
          suppressSyncAuthPopover = true;
          try {
            await flushStageAndSync('logout');
          } finally {
            suppressSyncAuthPopover = false;
          }
          const bbdcMode = isBbdcMode();
          if (bbdcMode) {
            await api.bbdcLogout();
          } else {
            await api.logout();
          }
          audio.stop();
          clearTimeout(app.waitTimer);
          vocabCache.clear();
          sync.reset();
          app.session = null;
          app.book = null;
          app.phase = 'setup';
          $('#progText').textContent = '未登录';
          $('#syncRetryBtn').hidden = true;
          $('#stage').innerHTML = `<div class="center-msg">${
            bbdcMode ? '请使用微信扫码登录不背单词' : '请扫码登录扇贝'
          }</div>`;
          setDock('one', '<button class="stealth-btn" data-action="openLogin" type="button">扫码登录</button>');
        } finally {
          await api.replyPopoverResult({ type: 'logout' });
        }
      } else if (act.type === 'loggedIn') {
        vocabCache.clear();
        await boot();
      } else if (act.type === 'authExpired') {
        handleAuthExpired({ openPopover: false });
      }
    }).catch(() => {});
    listen('sill://close-requested', async () => {
      audio.stop();
      clearTimeout(app.waitTimer);
      try {
        await flushStageAndSync('app_close');
      } finally {
        sync.destroy();
        await api.confirmClose();
      }
    }).catch(() => {});
  }

  api.getWindowState().then(applyWindowState);
}

// ---------------- 启动 ----------------

async function start() {
  bindEvents();
  initWindowBridge();

  const saved = await api.getSettings();
  if (saved && !saved._ipcError && typeof saved.theme === 'string') {
    app.settings = { ...DEFAULT_SETTINGS, ...saved };
  }
  applyVisualSettings(true);
  Motion.animateShellEnter($('.app-shell'));
  await boot();
}

start();
