/**
 * Tauri IPC 封装与低水位 Promise 级批量词条缓存。
 */

function toErrMessage(err) {
  if (!err) return '未知错误';
  if (typeof err === 'string') return err;
  return err.message || String(err);
}

export function createClient(invokeFn, { timeoutMs = 25000 } = {}) {
  async function call(cmd, args, customTimeout = timeoutMs) {
    let timer = null;
    try {
      const work = Promise.resolve().then(() => invokeFn(cmd, args));
      if (!customTimeout || customTimeout <= 0) {
        return await work;
      }
      return await Promise.race([
        work,
        new Promise((_, reject) => {
          timer = setTimeout(() => reject(new Error('请求超时')), customTimeout);
        }),
      ]);
    } catch (err) {
      return { ok: false, auth_expired: false, error: toErrMessage(err), _ipcError: true };
    } finally {
      if (timer !== null) clearTimeout(timer);
    }
  }

  return {
    getSettings: () => call('get_settings', undefined, 5000),
    saveSettings: settings => call('save_settings', { settings }, 5000),
    bootstrap: (order, prefetch = 20) => call('bootstrap', { order, prefetch }, 35000),
    fetchWordsBatch: (ids, dictId, bookId) =>
      dictId === 'bbdc'
        ? call('bbdc_fetch_words', { ids }, 25000)
        : call('fetch_words_batch', { ids, dictId: dictId || '', bookId: bookId || '' }, 25000),
    syncQueue: payload => call('sync_queue', { payload }, 30000),
    getBooks: () => call('get_books', undefined, 20000),
    selectBook: bookId => call('select_book', { bookId }, 20000),
    nextTurn: bookId => call('next_turn', { bookId }, 20000),
    startQr: () => call('start_qr', undefined, 25000),
    pollQr: (uuid, last) => call('poll_qr', { uuid, last: last || null }, 22000),
    saveCookies: raw => call('save_cookies', { raw }, 5000),
    logout: () => call('logout', undefined, 5000),
    bbdcBootstrap: (order, prefetch = 20) => call('bbdc_bootstrap', { order, prefetch }, 35000),
    bbdcStageAnswer: payload => call('bbdc_stage_answer', { payload }, 5000),
    bbdcSync: payload => call('bbdc_sync', { payload }, 30000),
    bbdcGetBooks: () => call('bbdc_get_books', undefined, 35000),
    bbdcSelectBook: bookId => call('bbdc_select_book', { bookId }, 35000),
    bbdcNextTurn: () => call('bbdc_next_turn', undefined, 15000),
    bbdcStartQr: () => call('bbdc_start_qr', undefined, 30000),
    bbdcPollQr: (uuid, last) => call('bbdc_poll_qr', { uuid, last: last || null }, 65000),
    bbdcLogout: () => call('bbdc_logout', undefined, 10000),
    getWindowState: () => call('get_window_state', undefined, 3000),
    toggleTopmost: () => call('toggle_topmost', undefined, 3000),
    setChromeTheme: (theme, material, opacity, allowCapture) =>
      call(
        'set_chrome_theme',
        allowCapture === undefined
          ? { theme, material, opacity }
          : { theme, material, opacity, allowCapture: Boolean(allowCapture) },
        3000
      ),
    setWindowOpacity: (theme, material, opacity) =>
      call('set_window_opacity', { theme, material, opacity }, 1500),
    openPopover: (view, { closable = true, loggedIn = false, bookTitle = '', toggle = false } = {}) =>
      call('open_popover', { view, closable, loggedIn, bookTitle, toggle }, 5000),
    getPopoverState: () => call('get_popover_state', undefined, 3000),
    popoverReady: () => call('popover_ready', undefined, 3000),
    hidePopover: () => call('hide_popover', undefined, 3000),
    resizePopover: view => call('resize_popover', { view }, 3000),
    dispatchMainAction: action => call('dispatch_main_action', { action }, 2000),
    replyPopoverResult: result => call('reply_popover_result', { result }, 2000),
    confirmClose: () => call('confirm_close', undefined, 3000),
    logError: msg => {
      try {
        Promise.resolve(invokeFn('log_client_error', { msg: String(msg).slice(0, 800) })).catch(
          () => {}
        );
      } catch (_) {}
    },
  };
}

/**
 * 词条缓存与低水位预取器：
 * - 仅当队首连续已缓存/在途词数 < lowWatermark (默认 6) 时才触发下一批；
 * - 每次拉满 batchSize (默认 20)，避免旧版“每切一词发一次 1 词请求”的放大；
 * - 使用 Map<id, Promise> 合并并发请求，切到正在预取中的词时直接 await 而不是误报失败；
 * - clear() 递增 epoch，切书后旧批次返回绝不污染新词书缓存。
 */
export function createVocabCache(client, { batchSize = 20, lowWatermark = 6 } = {}) {
  const cache = new Map();
  const inFlight = new Map();
  let epoch = 0;

  function seed(wordsMap) {
    if (!wordsMap || typeof wordsMap !== 'object') return;
    for (const [vid, detail] of Object.entries(wordsMap)) {
      if (vid && detail) cache.set(vid, detail);
    }
  }

  function get(id) {
    return cache.get(id) || null;
  }

  function clear() {
    epoch += 1;
    cache.clear();
    inFlight.clear();
  }

  function launchBatch(candidateIds, { dictId, bookId }) {
    const batch = [];
    const seen = new Set();
    for (const id of candidateIds) {
      if (!id || seen.has(id) || cache.has(id) || inFlight.has(id)) continue;
      seen.add(id);
      batch.push(id);
      if (batch.length >= batchSize) break;
    }
    if (!batch.length) return null;

    const myEpoch = epoch;
    const promise = (async () => {
      try {
        const res = await client.fetchWordsBatch(batch, dictId, bookId);
        if (myEpoch !== epoch) {
          return { ok: true, stale: true, authExpired: false, error: null };
        }
        if (res && res.words && typeof res.words === 'object') {
          for (const [vid, detail] of Object.entries(res.words)) {
            cache.set(vid, detail);
          }
        }
        return {
          ok: Boolean(res && res.ok),
          stale: false,
          authExpired: Boolean(res && res.auth_expired),
          error: (res && res.error) || null,
        };
      } finally {
        if (myEpoch === epoch) {
          for (const id of batch) {
            if (inFlight.get(id) === promise) inFlight.delete(id);
          }
        }
      }
    })();

    for (const id of batch) inFlight.set(id, promise);
    return promise;
  }

  function maybePrefetch(pendingIds, ctx) {
    if (!Array.isArray(pendingIds) || !pendingIds.length) return;
    let covered = 0;
    for (const id of pendingIds) {
      if (cache.has(id) || inFlight.has(id)) {
        covered += 1;
        if (covered >= lowWatermark) return;
      } else {
        break;
      }
    }
    launchBatch(pendingIds, ctx);
  }

  async function ensure(vid, pendingIds, ctx) {
    if (!vid) return { ok: true, detail: null, authExpired: false, error: null };

    if (cache.has(vid)) {
      maybePrefetch(pendingIds, ctx);
      return { ok: true, detail: cache.get(vid), authExpired: false, error: null };
    }

    const existing = inFlight.get(vid);
    if (existing) {
      const outcome = await existing;
      const detail = cache.get(vid) || null;
      if (detail) {
        maybePrefetch(pendingIds, ctx);
        return { ok: true, detail, authExpired: false, error: null };
      }
      return {
        ok: outcome.ok,
        detail: null,
        authExpired: outcome.authExpired,
        error: outcome.error,
      };
    }

    const ordered = Array.isArray(pendingIds)
      ? [vid, ...pendingIds.filter(x => x !== vid)]
      : [vid];
    const req = launchBatch(ordered, ctx);
    const outcome = req
      ? await req
      : { ok: true, stale: false, authExpired: false, error: null };
    return {
      ok: outcome.ok,
      detail: cache.get(vid) || null,
      authExpired: outcome.authExpired,
      error: outcome.error,
    };
  }

  return {
    seed,
    get,
    clear,
    ensure,
    maybePrefetch,
    size: () => cache.size,
  };
}
