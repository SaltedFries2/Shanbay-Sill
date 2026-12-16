/**
 * 同步协调器 (SyncCoordinator)。
 *
 * - 普通步骤通过防抖合并 (默认 3s)，减少每词一次的整轮 PUT 风暴；
 * - 7 词小结/切书/隐藏/完成/关窗调用 flush()，返回真正等待该版本落盘的 Promise；
 * - 通过 epoch 隔离会话，切书或重新登录后旧请求回调绝不污染新会话；
 * - 仅在 flushRequestedVersion > ackedVersion 时继续循环，确保在途同步期间的普通防抖仍会合并。
 */

export function createSyncCoordinator({ sendSync, debounceMs = 3000, onStateChange } = {}) {
  let epoch = 0;
  let version = 0;
  let ackedVersion = 0;
  let flushRequestedVersion = 0;
  let lastGetPayload = null;
  let lastReason = 'step';
  let timer = null;
  let inFlightPromise = null;
  let error = '';

  function clearTimer() {
    if (timer !== null) {
      clearTimeout(timer);
      timer = null;
    }
  }

  function isDirty() {
    return version > ackedVersion;
  }

  function emit(extra) {
    if (typeof onStateChange === 'function') {
      onStateChange({ dirty: isDirty(), error, epoch, ...extra });
    }
  }

  function reset() {
    clearTimer();
    epoch += 1;
    version = 0;
    ackedVersion = 0;
    flushRequestedVersion = 0;
    lastGetPayload = null;
    error = '';
    emit({ reset: true });
    return epoch;
  }

  function runLoop() {
    const p = (async () => {
      let lastRes = { ok: true, skipped: true };
      try {
        while (version > ackedVersion && flushRequestedVersion > ackedVersion) {
          const myEpoch = epoch;
          const targetVersion = version;
          const reason = lastReason;
          const payload = lastGetPayload ? lastGetPayload() : null;
          if (!payload) {
            ackedVersion = Math.max(ackedVersion, targetVersion);
            break;
          }

          let res;
          try {
            res = await sendSync(payload, reason);
          } catch (err) {
            res = { ok: false, error: (err && err.message) || 'network_error' };
          }

          if (myEpoch !== epoch) {
            lastRes = { ok: true, stale: true };
            continue;
          }

          lastRes = res || { ok: false, error: 'empty_response' };
          if (lastRes.ok) {
            ackedVersion = Math.max(ackedVersion, targetVersion);
            error = '';
            emit({
              learningTime:
                typeof lastRes.learning_time === 'number' ? lastRes.learning_time : undefined,
            });
          } else {
            error = lastRes.error || 'sync_failed';
            flushRequestedVersion = ackedVersion;
            emit({ authExpired: Boolean(lastRes.auth_expired) });
            break;
          }
        }
        return lastRes;
      } finally {
        if (inFlightPromise === p) {
          inFlightPromise = null;
        }
        // 若在途期间又有新的非立即变更且尚未排期，确保最终仍会落盘。
        if (version > ackedVersion && !error && timer === null) {
          timer = setTimeout(() => {
            timer = null;
            flush('debounce');
          }, debounceMs);
        }
      }
    })();
    inFlightPromise = p;
    return p;
  }

  function flush(reason = 'flush') {
    clearTimer();
    lastReason = reason;
    if (!isDirty()) {
      return inFlightPromise || Promise.resolve({ ok: true, skipped: true });
    }
    flushRequestedVersion = version;
    if (inFlightPromise) {
      return inFlightPromise;
    }
    return runLoop();
  }

  function schedule(getPayload, { immediate = false, reason = 'step' } = {}) {
    version += 1;
    lastGetPayload = getPayload;
    lastReason = reason;
    emit({});
    if (immediate) {
      return flush(reason);
    }
    clearTimer();
    timer = setTimeout(() => {
      timer = null;
      flush('debounce');
    }, debounceMs);
    return Promise.resolve({ ok: true, queued: true });
  }

  return {
    reset,
    schedule,
    flush,
    isDirty,
    getError: () => error,
    getEpoch: () => epoch,
    destroy: clearTimer,
  };
}
