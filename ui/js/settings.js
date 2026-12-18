/**
 * 独立悬浮设置与登录窗体脚本：
 * 主背词窗体保持尺寸与位置完全不变；本窗体通过 Rust IPC 与主窗体双向同步。
 */
import { createClient } from './api.js';
import { createAuthController } from './auth.js';
import * as Motion from './motion.js';

const $ = sel => document.querySelector(sel);
const tauri = window.__TAURI__;
const curWindow = tauri && tauri.window ? tauri.window.getCurrentWindow() : null;
// 使用窗口级 listen（EventTarget::Window）而非全局 event.listen（EventTarget::Any），
// 避免设置窗收到 Rust 仅发往 main 的 sill://settings-changed 回声而把材质/不透明度覆盖回旧值。
const listen =
  curWindow && typeof curWindow.listen === 'function'
    ? (event, handler) => curWindow.listen(event, handler)
    : null;

const api = createClient((cmd, args) => {
  if (!tauri || !tauri.core) return Promise.reject(new Error('Tauri runtime unavailable'));
  return tauri.core.invoke(cmd, args);
});

window.addEventListener('error', e => {
  const src = (e.filename || '').split('/').pop();
  api.logError(`[popover] ${e.message} (${src}:${e.lineno})`);
});
window.addEventListener('unhandledrejection', e => {
  api.logError('[popover] unhandledrejection: ' + String((e.reason && e.reason.message) || e.reason));
});

const CONCRETE_THEMES = new Set(['dark', 'forest', 'slate', 'espresso', 'light', 'paper', 'mist']);
const VALID_THEMES = new Set([...CONCRETE_THEMES, 'system']);
const VALID_MATERIALS = new Set(['solid', 'glass']);
const SEG_SELECTORS = [
  '#providerSeg',
  '#materialSeg',
  '#captureSeg',
  '#accentSeg',
  '#autoAudioSeg',
  '#orderSeg',
  '#summarySeg',
  '#scaleSeg',
];
const BOOKS_CACHE_TTL_MS = 5 * 60_000;
const GLASS_DEFAULT_OPACITY = 0.55;

const isBbdcProvider = () => state.settings.provider === 'bbdc';

function syncProviderUi() {
  const hint = $('#providerHint');
  if (hint) {
    hint.textContent = isBbdcProvider()
      ? '不背单词模式：官方 App 账号扫码、词书目录与记忆曲线同步。'
      : '扇贝模式：官方 wordsweb 四态引擎与云端进度同步。';
  }
}

const systemLightMq =
  typeof window.matchMedia === 'function' ? window.matchMedia('(prefers-color-scheme: light)') : null;

function resolveTheme(pref) {
  if (pref === 'system') return systemLightMq && systemLightMq.matches ? 'light' : 'dark';
  return CONCRETE_THEMES.has(pref) ? pref : 'dark';
}

function normalizeOpacity(val, material = 'solid') {
  const n = Number(val);
  if (!Number.isFinite(n)) return 1;
  const min = material === 'glass' ? 0 : 0.2;
  return Math.round(Math.max(min, Math.min(1, n)) * 100) / 100;
}

function escapeHtml(str) {
  return String(str == null ? '' : str)
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;')
    .replace(/'/g, '&#39;');
}

const state = {
  settings: {
    theme: 'dark',
    material: 'solid',
    opacity: 1,
    glassAllowCapture: false,
    accent: 'US',
    autoAudio: 'all',
    studyOrder: 'REVIEW_FIRST',
    showSummary: false,
    fontScale: 1,
    maskWord: false,
    maskDef: true,
    provider: 'shanbay',
  },
  view: 'settings',
  closable: true,
  loggedIn: false,
  bookTitle: '',
  side: 'top',
  glassEngine: 'none',
  glassEngineEpoch: 0,
  lastSeq: 0,
  isOpen: false,
  booksCache: null,
  booksCacheAt: 0,
  booksCacheProvider: '',
  prevBookId: '',
  appliedChromeKey: '',
};

let toastTimer = null;
function toast(msg) {
  const el = $('#toast');
  if (!el) return;
  el.textContent = msg;
  Motion.animateToastShow(el);
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => Motion.animateToastHide(el), 1300);
}

let opacityRaf = 0;
let pendingOpacity = 1;
let persistTimer = null;
let syncInFlight = false;
let dirtyPersist = false;
let dirtyChrome = null;
let dirtyOpacity = null;

function cancelPendingOpacity() {
  if (opacityRaf) {
    cancelAnimationFrame(opacityRaf);
    opacityRaf = 0;
  }
}

// 单飞 latest-wins IPC 串行器：Tauri v2 的 http://ipc.localhost 请求可能并行超车，
// 串行合并可确保 saveSettings 始终先于 setChromeTheme、杜绝旧值反超，并跳过连点期间的中间态。
async function flushPendingSync() {
  if (syncInFlight) return;
  syncInFlight = true;
  try {
    while (dirtyPersist || dirtyChrome || dirtyOpacity) {
      if (dirtyPersist) {
        dirtyPersist = false;
        const snapshot = { ...state.settings };
        await api.saveSettings(snapshot);
        if (dirtyPersist) continue;
      }
      if (dirtyChrome) {
        const req = dirtyChrome;
        dirtyChrome = null;
        dirtyOpacity = null;
        await api.setChromeTheme(req.pref, req.material, req.op, req.allowCapture);
      } else if (dirtyOpacity) {
        const req = dirtyOpacity;
        dirtyOpacity = null;
        await api.setWindowOpacity(req.pref, req.material, req.op);
      }
    }
  } finally {
    syncInFlight = false;
  }
}

function persistSettings() {
  if (persistTimer) {
    clearTimeout(persistTimer);
    persistTimer = null;
  }
  dirtyPersist = true;
  flushPendingSync();
}

function schedulePersistSettings(delayMs = 220) {
  if (persistTimer) clearTimeout(persistTimer);
  persistTimer = setTimeout(() => {
    persistTimer = null;
    dirtyPersist = true;
    flushPendingSync();
  }, delayMs);
}

function queueChromeSync(pref, material, op, allowCapture = Boolean(state.settings.glassAllowCapture)) {
  dirtyChrome = { pref, material, op, allowCapture: Boolean(allowCapture) };
  dirtyOpacity = null;
  flushPendingSync();
}

function queueOpacitySync(pref, material, op) {
  dirtyOpacity = { pref, material, op };
  flushPendingSync();
}

function applyOpacityVisual(opacity, material = state.settings.material) {
  const minPct = material === 'glass' ? 0 : 20;
  const op = normalizeOpacity(opacity, material);
  const pct = Math.round(op * 100);
  const fillPct = ((pct - minPct) / (100 - minPct)) * 100;
  document.documentElement.style.setProperty('--win-opacity', String(op));
  document.documentElement.setAttribute('data-translucent', op < 0.995 ? '1' : '0');
  const captureSeg = $('#captureSeg');
  if (captureSeg) {
    captureSeg.onclick = e => {
      const btn = e.target.closest('[data-capture-opt]');
      if (!btn) return;
      const next = btn.dataset.captureOpt === '1';
      if (Boolean(state.settings.glassAllowCapture) === next) return;
      state.settings.glassAllowCapture = next;
      persistSettings();
      applyVisual(false, true);
    };
  }

  const slider = $('#opacitySlider');
  if (slider) {
    // 先更新 min 再写 value，避免浏览器在 min=20 时静默夹断 0..19。
    slider.min = String(minPct);
    slider.value = String(pct);
    slider.style.setProperty('--slider-pct', `${fillPct.toFixed(1)}%`);
  }
  const valEl = $('#opacityVal');
  if (valEl) valEl.textContent = `${pct}%`;
  return op;
}

function syncAllSegThumbs(immediate = false) {
  for (const sel of SEG_SELECTORS) {
    Motion.syncSegmentedThumb($(sel), immediate);
  }
}

function setGlassEngineAttr(engine) {
  const prevEngine = document.documentElement.getAttribute('data-glass-engine');
  if (typeof engine === 'string') state.glassEngine = engine;
  const active =
    state.settings.material === 'glass' && state.glassEngine && state.glassEngine !== 'none';
  if (!active) {
    document.documentElement.removeAttribute('data-glass-engine');
  } else {
    document.documentElement.setAttribute('data-glass-engine', state.glassEngine);
    if (prevEngine !== state.glassEngine && state.glassEngine === 'native-dcomp') {
      Motion.syncSegmentedThumb($('#captureSeg'), true);
    }
  }
}

function applyVisual(immediateThumbs = false, pushChrome = false) {
  const pref = VALID_THEMES.has(state.settings.theme) ? state.settings.theme : 'dark';
  const material = VALID_MATERIALS.has(state.settings.material) ? state.settings.material : 'solid';
  const op = applyOpacityVisual(state.settings.opacity, material);
  state.settings.opacity = op;
  const resolved = resolveTheme(pref);

  const wasCaptureVisible =
    document.documentElement.getAttribute('data-material') === 'glass' &&
    document.documentElement.getAttribute('data-glass-engine') === 'native-dcomp';
  const allowCapture = Boolean(state.settings.glassAllowCapture);
  document.documentElement.setAttribute('data-theme', resolved);
  document.documentElement.setAttribute('data-material', material);
  setGlassEngineAttr();
  document.documentElement.style.setProperty('--font-scale', '1');

  const chromeKey = `${pref}:${resolved}:${material}:${allowCapture ? 1 : 0}`;
  if (pushChrome || state.appliedChromeKey !== chromeKey) {
    state.appliedChromeKey = chromeKey;
    if (pushChrome) {
      queueChromeSync(pref, material, op, allowCapture);
    }
  }

  const bindActive = (sel, attr, val) => {
    document.querySelectorAll(`${sel} button`).forEach(b => {
      const on = String(b.dataset[attr]) === String(val);
      b.classList.toggle('active', on);
      if (sel === '#themeSeg' || sel === '#providerSeg') {
        b.setAttribute('aria-checked', on ? 'true' : 'false');
      }
    });
  };
  bindActive('#themeSeg', 'themeOpt', pref);
  bindActive('#providerSeg', 'providerOpt', isBbdcProvider() ? 'bbdc' : 'shanbay');
  bindActive('#materialSeg', 'materialOpt', material);
  bindActive('#captureSeg', 'captureOpt', allowCapture ? '1' : '0');
  bindActive('#accentSeg', 'accentOpt', state.settings.accent);
  bindActive('#autoAudioSeg', 'autoaudio', state.settings.autoAudio);
  bindActive('#orderSeg', 'order', state.settings.studyOrder);
  bindActive('#summarySeg', 'summary', state.settings.showSummary ? '1' : '0');
  bindActive('#scaleSeg', 'scale', state.settings.fontScale);
  const nowCaptureVisible =
    material === 'glass' &&
    document.documentElement.getAttribute('data-glass-engine') === 'native-dcomp';
  syncAllSegThumbs(immediateThumbs);
  if (!wasCaptureVisible && nowCaptureVisible) {
    Motion.syncSegmentedThumb($('#captureSeg'), true);
  }
}

function renderBooksSelect(books) {
  const sel = $('#bookSelect');
  if (!books || !books.length) return;
  const bbdc = isBbdcProvider();
  sel.innerHTML = books
    .map(b => {
      const meta = bbdc
        ? b.is_current && b.finished_count > 0
          ? `${b.finished_count}/${b.word_num} 词`
          : `${b.word_num} 词`
        : `${b.finished_count}/${b.word_num}`;
      return `<option value="${escapeHtml(b.book_id)}" ${b.is_current ? 'selected' : ''}>${escapeHtml(
        b.title
      )} (${meta})</option>`;
    })
    .join('');
  state.prevBookId = sel.value || '';
}

async function loadBooksIfNeeded({ autoSwitchLogin = true } = {}) {
  const sel = $('#bookSelect');
  if (!sel) return;
  syncProviderUi();
  if (!state.loggedIn) {
    sel.innerHTML = '<option value="">请先登录</option>';
    sel.disabled = true;
    return;
  }
  const provider = isBbdcProvider() ? 'bbdc' : 'shanbay';
  const now = Date.now();
  if (
    state.booksCache &&
    state.booksCacheProvider === provider &&
    now - state.booksCacheAt < BOOKS_CACHE_TTL_MS
  ) {
    sel.disabled = false;
    renderBooksSelect(state.booksCache);
    return;
  }
  sel.disabled = bbdcLoadingLock(provider);
  sel.innerHTML = `<option value="">${escapeHtml(state.bookTitle || '读取词书中…')}</option>`;
  const r = provider === 'bbdc' ? await api.bbdcGetBooks() : await api.getBooks();
  if ((isBbdcProvider() ? 'bbdc' : 'shanbay') !== provider) return;
  if (r && r.auth_expired) {
    state.booksCache = null;
    state.booksCacheProvider = '';
    state.loggedIn = false;
    $('#logoutBtn').hidden = true;
    sel.innerHTML = '<option value="">请先扫码登录</option>';
    sel.disabled = true;
    api.dispatchMainAction({ type: 'authExpired' });
    if (autoSwitchLogin) await switchView('login', false);
    return;
  }
  if (r && r.ok && Array.isArray(r.books)) {
    state.booksCache = r.books;
    state.booksCacheAt = Date.now();
    state.booksCacheProvider = provider;
    sel.disabled = false;
    renderBooksSelect(r.books);
  } else {
    sel.disabled = true;
    sel.innerHTML = `<option value="">${escapeHtml((r && r.error) || '读取词书失败')}</option>`;
  }
}

function bbdcLoadingLock(provider) {
  return provider === 'bbdc';
}

function requestClose(immediate = false) {
  if (!state.closable && state.view === 'login') return;
  cancelPendingOpacity();
  if (persistTimer) persistSettings();
  auth.stop();
  state.isOpen = false;
  const shell = $('#popoverShell');
  if (immediate) {
    Motion.cancelPopoverMotion(shell);
    api.hidePopover();
    return;
  }
  Motion.animatePopoverClose(shell, state.side, () => {
    if (!state.isOpen) api.hidePopover();
  });
}

const auth = createAuthController({
  api,
  $,
  getProvider: () => state.settings.provider,
  closeModal: () => {
    state.closable = true;
    requestClose(false);
  },
  toast,
  onLoggedIn: async () => {
    state.booksCache = null;
    state.booksCacheAt = 0;
    state.booksCacheProvider = '';
    state.loggedIn = true;
    api.dispatchMainAction({ type: 'loggedIn' });
  },
});

async function switchView(view, closable = true) {
  const next = view === 'login' ? 'login' : 'settings';
  state.view = next;
  state.closable = closable;
  if (next === 'settings') {
    auth.stop();
    $('#cookieModal').hidden = true;
    $('#settingsView').hidden = false;
    $('#logoutBtn').hidden = !state.loggedIn;
  } else {
    $('#settingsView').hidden = true;
    $('#cookieModal').hidden = false;
    $('#cookieModalClose').hidden = !closable;
    auth.setMode(false);
  }
  const side = await api.resizePopover(next);
  if (typeof side === 'string') state.side = side;
  if (next === 'settings') {
    requestAnimationFrame(() => syncAllSegThumbs(true));
    loadBooksIfNeeded();
  }
}

async function presentPayload(payload) {
  if (!payload || (payload.seq && payload.seq === state.lastSeq && state.isOpen)) return;
  if (payload.seq) state.lastSeq = payload.seq;
  state.view = payload.view === 'login' ? 'login' : 'settings';
  state.closable = payload.closable !== false;
  state.loggedIn = Boolean(payload.loggedIn);
  if (typeof payload.bookTitle === 'string') state.bookTitle = payload.bookTitle;
  state.side = payload.side || 'top';
  if (typeof payload.glassEngine === 'string') {
    const ep = Number(payload.glassEngineEpoch) || 0;
    if (ep >= state.glassEngineEpoch) {
      state.glassEngineEpoch = ep;
      state.glassEngine = payload.glassEngine;
    }
  }

  const saved = await api.getSettings();
  if (saved && !saved._ipcError && typeof saved.theme === 'string') {
    state.settings = { ...state.settings, ...saved };
  }
  applyVisual(true, false);
  syncProviderUi();

  if (state.view === 'settings') {
    auth.stop();
    $('#cookieModal').hidden = true;
    $('#settingsView').hidden = false;
    $('#logoutBtn').hidden = !state.loggedIn;
  } else {
    $('#settingsView').hidden = true;
    $('#cookieModal').hidden = false;
    $('#cookieModalClose').hidden = !state.closable;
    auth.setMode(false);
  }

  state.isOpen = true;
  const shell = $('#popoverShell');
  Motion.preparePopoverOpen(shell, state.side);
  await api.popoverReady();
  requestAnimationFrame(() => {
    if (state.view === 'settings') syncAllSegThumbs(true);
    Motion.animatePopoverOpen(shell, state.side);
  });

  if (state.view === 'settings') loadBooksIfNeeded();
}

function bindEvents() {
  $('#settingsCloseBtn').onclick = () => requestClose(false);
  $('#cookieModalClose').onclick = () => requestClose(false);

  // 允许拖拽标题栏微调悬浮窗位置
  document.querySelectorAll('.popover-drag').forEach(hdr => {
    hdr.addEventListener('mousedown', e => {
      if (e.button !== 0 || e.target.closest('button')) return;
      e.preventDefault();
      if (curWindow) curWindow.startDragging().catch(() => {});
    });
  });

  document.addEventListener('keydown', e => {
    if (e.key === 'Escape') {
      requestClose(false);
    }
  });

  $('#providerSeg').onclick = e => {
    const btn = e.target.closest('[data-provider-opt]');
    if (!btn) return;
    const next = btn.dataset.providerOpt === 'bbdc' ? 'bbdc' : 'shanbay';
    if (state.settings.provider === next) return;
    state.settings.provider = next;
    state.booksCache = null;
    state.booksCacheAt = 0;
    state.booksCacheProvider = '';
    state.bookTitle = '';
    state.prevBookId = '';
    state.loggedIn = true;
    $('#logoutBtn').hidden = false;
    persistSettings();
    applyVisual(false, false);
    syncProviderUi();
    loadBooksIfNeeded({ autoSwitchLogin: false });
    Motion.animatePop(btn, 1.05);
  };

  $('#bookSelect').onchange = e => {
    const sel = e.target;
    const bid = sel.value;
    if (!bid || bid === state.prevBookId) return;
    sel.disabled = true;
    api.dispatchMainAction({ type: 'selectBook', bookId: bid });
  };

  $('#themeSeg').onclick = e => {
    const btn = e.target.closest('[data-theme-opt]');
    if (!btn) return;
    state.settings.theme = btn.dataset.themeOpt;
    persistSettings();
    applyVisual(true, true);
    Motion.animatePop(btn, 1.05);
  };

  $('#materialSeg').onclick = e => {
    const btn = e.target.closest('[data-material-opt]');
    if (!btn) return;
    const prev = state.settings.material;
    const next = btn.dataset.materialOpt;
    if (prev === next) return;
    cancelPendingOpacity();
    state.settings.material = next;
    // 从 100% 纯色切到液态玻璃时自动落到 55% 通透甜点；从 0..19% 玻璃切回纯色时夹到纯色下限 20%。
    if (next === 'glass' && normalizeOpacity(state.settings.opacity, next) >= 0.95) {
      state.settings.opacity = GLASS_DEFAULT_OPACITY;
    } else {
      state.settings.opacity = normalizeOpacity(state.settings.opacity, next);
    }
    // 先落盘并通知主窗更新 data-material，再切换原生外观与派发带 epoch 的引擎事件。
    persistSettings();
    applyVisual(false, true);
  };

  const captureSeg = $('#captureSeg');
  if (captureSeg) {
    captureSeg.onclick = e => {
      const btn = e.target.closest('[data-capture-opt]');
      if (!btn) return;
      const next = btn.dataset.captureOpt === '1';
      if (Boolean(state.settings.glassAllowCapture) === next) return;
      state.settings.glassAllowCapture = next;
      persistSettings();
      applyVisual(false, true);
    };
  }

  const slider = $('#opacitySlider');
  const emitOpacity = op => {
    const pref = VALID_THEMES.has(state.settings.theme) ? state.settings.theme : 'dark';
    const material = VALID_MATERIALS.has(state.settings.material) ? state.settings.material : 'solid';
    queueOpacitySync(pref, material, op);
  };
  slider.addEventListener('input', () => {
    const op = applyOpacityVisual(Number(slider.value) / 100, state.settings.material);
    state.settings.opacity = op;
    pendingOpacity = op;
    schedulePersistSettings(220);
    if (opacityRaf) return;
    opacityRaf = requestAnimationFrame(() => {
      opacityRaf = 0;
      emitOpacity(pendingOpacity);
    });
  });
  slider.addEventListener('change', () => {
    cancelPendingOpacity();
    const op = applyOpacityVisual(Number(slider.value) / 100, state.settings.material);
    state.settings.opacity = op;
    emitOpacity(op);
    persistSettings();
  });

  $('#accentSeg').onclick = e => {
    const btn = e.target.closest('[data-accent-opt]');
    if (!btn) return;
    state.settings.accent = btn.dataset.accentOpt;
    applyVisual(false, false);
    persistSettings();
  };

  $('#autoAudioSeg').onclick = e => {
    const btn = e.target.closest('[data-autoaudio]');
    if (!btn) return;
    state.settings.autoAudio = btn.dataset.autoaudio;
    applyVisual(false, false);
    persistSettings();
  };

  $('#orderSeg').onclick = e => {
    const btn = e.target.closest('[data-order]');
    if (!btn) return;
    state.settings.studyOrder = btn.dataset.order;
    applyVisual(false, false);
    persistSettings();
  };

  $('#summarySeg').onclick = e => {
    const btn = e.target.closest('[data-summary]');
    if (!btn) return;
    state.settings.showSummary = btn.dataset.summary === '1';
    applyVisual(false, false);
    persistSettings();
  };

  $('#scaleSeg').onclick = e => {
    const btn = e.target.closest('[data-scale]');
    if (!btn) return;
    state.settings.fontScale = Number(btn.dataset.scale);
    applyVisual(false, false);
    persistSettings();
  };

  $('#openCookieBtn').onclick = () => switchView('login', true);

  $('#logoutBtn').onclick = () => {
    $('#logoutBtn').disabled = true;
    api.dispatchMainAction({ type: 'logout' });
  };

  if (systemLightMq && typeof systemLightMq.addEventListener === 'function') {
    systemLightMq.addEventListener('change', () => {
      if (state.settings.theme === 'system') applyVisual(true, false);
    });
  }

  if (listen) {
    listen('sill://glass-engine', ev => {
      const p = ev.payload;
      if (p && typeof p === 'object' && typeof p.engine === 'string') {
        const ep = Number(p.epoch) || 0;
        if (ep < state.glassEngineEpoch) return;
        state.glassEngineEpoch = ep;
        setGlassEngineAttr(p.engine);
      } else if (typeof p === 'string') {
        setGlassEngineAttr(p);
      }
    }).catch(() => {});
    listen('sill://popover-show', ev => presentPayload(ev.payload)).catch(() => {});
    listen('sill://popover-request-close', () => requestClose(false)).catch(() => {});
    listen('sill://popover-hidden', () => {
      if (persistTimer) persistSettings();
      auth.stop();
      state.isOpen = false;
    }).catch(() => {});
    listen('sill://close-requested', () => {
      if (persistTimer) persistSettings();
      auth.stop();
    }).catch(() => {});
    listen('sill://settings-changed', ev => {
      if (ev.payload && typeof ev.payload === 'object') {
        state.settings = { ...state.settings, ...ev.payload };
        syncProviderUi();
        if (state.isOpen) applyVisual(true, false);
      }
    }).catch(() => {});
    listen('sill://popover-result', async ev => {
      const r = ev.payload || {};
      if (r.type === 'selectBook') {
        const sel = $('#bookSelect');
        sel.disabled = false;
        if (r.ok) {
          state.booksCache = null;
          state.booksCacheAt = 0;
          state.booksCacheProvider = '';
          state.prevBookId = sel.value;
          requestClose(false);
        } else if (r.authExpired) {
          state.loggedIn = false;
          await switchView('login', false);
        } else {
          sel.value = state.prevBookId;
          if (r.error) toast(r.error);
        }
      } else if (r.type === 'logout') {
        $('#logoutBtn').disabled = false;
        state.booksCache = null;
        state.booksCacheAt = 0;
        state.booksCacheProvider = '';
        state.loggedIn = false;
        await switchView('login', false);
      }
    }).catch(() => {});
  }
}

async function start() {
  auth.bind();
  bindEvents();
  const initial = await api.getPopoverState();
  if (initial && !initial._ipcError) {
    await presentPayload(initial);
  }
}

start();
