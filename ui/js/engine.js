/**
 * Shanbay Official Study Engine (1:1 port from wordsweb main bundle).
 *
 * Pure ES module (zero DOM, zero I/O):
 *   - 4-state schedule enum: INIT(0) -> UNKNOWN(1) -> TEST(2) -> KNOWN(3)
 *   - Re-insertion step table lr: 0->1: 9, 1->1: 9, 1->2: 17, 2->1: 9
 *   - failed_count tracking: +1 on unknown/hint/revert, +0.5 on hint-forget, -1 on too-easy
 *   - Study orders: REVIEW_FIRST, NEW_FIRST, MIXED (proportional interleaving)
 *   - Group boundary: every 7 operations (ru = 7), queue switch, or all queues empty
 *   - Dirty item sanitizer (kr.forGet / kr.forPut) & full-set sync payload builder
 */

export const SCHEDULE = Object.freeze({
  INIT: 0,
  UNKNOWN: 1,
  TEST: 2,
  KNOWN: 3,
});

export const STUDY_ORDER = Object.freeze({
  REVIEW_FIRST: 'REVIEW_FIRST',
  NEW_FIRST: 'NEW_FIRST',
  MIXED: 'MIXED',
});

export const GROUP_SIZE = 7;

export const TRANSITIONS = Object.freeze({
  [SCHEDULE.INIT]: { know: SCHEDULE.KNOWN, unknow: SCHEDULE.UNKNOWN },
  [SCHEDULE.UNKNOWN]: { know: SCHEDULE.TEST, unknow: SCHEDULE.UNKNOWN },
  [SCHEDULE.TEST]: { know: SCHEDULE.KNOWN, unknow: SCHEDULE.UNKNOWN },
});

export const INSERT_OFFSET = Object.freeze({
  [SCHEDULE.INIT]: { [SCHEDULE.UNKNOWN]: 9 },
  [SCHEDULE.UNKNOWN]: { [SCHEDULE.UNKNOWN]: 9, [SCHEDULE.TEST]: 17 },
  [SCHEDULE.TEST]: { [SCHEDULE.UNKNOWN]: 9 },
  [SCHEDULE.KNOWN]: {},
});

export function sanitizeItem(raw, typeTag) {
  const item = {
    item_id: String(raw.item_id || ''),
    schedule: typeof raw.schedule === 'number' ? raw.schedule : SCHEDULE.INIT,
    failed_count: typeof raw.failed_count === 'number' ? raw.failed_count : 0,
    updated_at: raw.updated_at || '',
  };
  if (typeTag || raw.type) {
    item.type = typeTag || raw.type;
  }
  if (raw.bbdcRev && typeof raw.bbdcRev === 'object') {
    item.bbdcRev = {
      r1: Number(raw.bbdcRev.r1) || 0,
      cFail: Number(raw.bbdcRev.cFail) || 0,
      reSuccess: Number(raw.bbdcRev.reSuccess) || 0,
      testMode: Number(raw.bbdcRev.testMode) || 0,
    };
  }
  if (item.schedule === SCHEDULE.KNOWN || item.failed_count === -1) {
    item.schedule = SCHEDULE.INIT;
    item.failed_count = 0;
    delete item.bbdcRev;
  }
  return item;
}

export function sanitizeNotFinished(list, typeTag) {
  if (!Array.isArray(list)) return [];
  return list.filter(x => x && x.item_id).map(x => sanitizeItem(x, typeTag));
}

export function mixArrays(arrA, arrB) {
  if (!arrA.length) return arrB.slice();
  if (!arrB.length) return arrA.slice();
  const [longer, shorter] = arrA.length >= arrB.length ? [arrA, arrB] : [arrB, arrA];
  const step = Math.floor(longer.length / shorter.length);
  let rem = longer.length % shorter.length;
  const merged = [];
  let offset = 0;
  for (let i = 0; i < shorter.length; i++) {
    let end = offset + step;
    if (rem > 0) {
      end += 1;
      rem -= 1;
    }
    for (let j = offset; j < end; j++) merged.push(longer[j]);
    merged.push(shorter[i]);
    offset = end;
  }
  for (let j = offset; j < longer.length; j++) merged.push(longer[j]);
  return merged;
}

export function buildQueues(aItems, cItems, order) {
  const a = aItems.slice();
  const c = cItems.slice();
  if (order === STUDY_ORDER.MIXED) return [mixArrays(a, c)];
  if (order === STUDY_ORDER.NEW_FIRST) return [a, c];
  return [c, a];
}

function extractByType(queues, type) {
  const out = [];
  for (const q of queues || []) {
    for (const it of q) {
      if (it.type === type) out.push(it);
    }
  }
  return out;
}

export function createSession(opts) {
  const qData = (opts && opts.queueData) || {};
  const sData = (opts && opts.statusData) || {};
  const order = (opts && opts.studyOrder) || STUDY_ORDER.REVIEW_FIRST;

  const aItems = sanitizeNotFinished(qData.a_not_finished_items, 'a');
  const cItems = sanitizeNotFinished(qData.c_not_finished_items, 'c');

  return {
    studyOrder: order,
    bbdc: Boolean(opts && opts.bbdc),
    pendingAction: '',
    queues: buildQueues(aItems, cItems, order),
    finishedNewVocabs: [],
    finishedOldVocabs: [],
    currGroupItems: [],
    summaryItems: [],
    learnedCount: 1,
    vocabUpdater: {},
    markedSimpleFromKnown: false,
    study: {
      date: sData.date || qData.date || '',
      learningTime: Number(sData.learning_time || qData.learning_time || 0),
      canNextTurn: Boolean(sData.can_init_next_turn),
      isFinished: Boolean(sData.is_finished),
      turnCount: Number(sData.turn_count || 0),
      count: {
        newTotal: Number(sData.a_count || 0),
        newFinished: Number(sData.a_finished_count || 0),
        oldTotal: Number(sData.c_count || 0),
        oldFinished: Number(sData.c_finished_count || 0),
      },
    },
  };
}

export function setStudyOrder(session, newOrder) {
  if (!Object.values(STUDY_ORDER).includes(newOrder)) return session;
  const aRemaining = extractByType(session.queues, 'a');
  const cRemaining = extractByType(session.queues, 'c');
  session.studyOrder = newOrder;
  session.queues = buildQueues(aRemaining, cRemaining, newOrder);
  session.vocabUpdater = {};
  session.pendingAction = '';
  session.markedSimpleFromKnown = false;
  return session;
}

export function selectCurrent(session) {
  let item = null;
  let belongQueue = null;
  for (let i = 0; i < session.queues.length; i++) {
    if (session.queues[i].length > 0) {
      item = session.queues[i][0];
      belongQueue = item.type;
      break;
    }
  }
  const allEmpty = session.queues.every(q => q.length === 0);
  const hasFinishedAny =
    session.finishedNewVocabs.length > 0 ||
    session.finishedOldVocabs.length > 0 ||
    session.study.count.newFinished > 0 ||
    session.study.count.oldFinished > 0;

  return { item, belongQueue, allEmpty, isSuccess: allEmpty && hasFinishedAny };
}

export function listPendingIds(session) {
  const ids = [];
  const seen = new Set();
  for (const q of session.queues) {
    for (const it of q) {
      if (!seen.has(it.item_id)) {
        seen.add(it.item_id);
        ids.push(it.item_id);
      }
    }
  }
  return ids;
}

// 1:1 对应不背单词官方 SuperMemoryInMemoryImp.reviewTheWord 的会话内状态推进，确保前端出队与后端结算严格同构。
function stepBbdcReview(rawRev, action) {
  const rev = rawRev
    ? {
        r1: Number(rawRev.r1) || 0,
        cFail: Number(rawRev.cFail) || 0,
        reSuccess: Number(rawRev.reSuccess) || 0,
        testMode: Number(rawRev.testMode) || 0,
      }
    : { r1: 0, cFail: 0, reSuccess: 0, testMode: 0 };
  const code = action === 'know' ? 3 : 1;
  const oldMode = rev.testMode;
  let r2;
  if (rev.r1 === 0) {
    rev.r1 = code;
    r2 = code;
    rev.cFail = 0;
    if (code === 1) rev.cFail += 1;
  } else {
    r2 = rev.cFail > 0 && code === 3 ? 2 : code;
    if (code === 1) {
      rev.cFail += 1;
      if (rev.cFail >= 3 && rev.testMode !== 2) {
        rev.reSuccess += 1;
      }
    }
    if (r2 === 2) rev.reSuccess += 1;
  }
  rev.testMode = r2 === 3 ? 3 : Math.min(3, Math.max(0, rev.reSuccess));
  if (oldMode !== rev.testMode) rev.cFail = 0;
  if (rev.testMode === 3) {
    return {
      schedule: SCHEDULE.KNOWN,
      bbdcRev: { r1: 0, cFail: 0, reSuccess: 0, testMode: 0 },
    };
  }
  return {
    schedule: rev.cFail === 0 ? SCHEDULE.TEST : SCHEDULE.UNKNOWN,
    bbdcRev: rev,
  };
}

function nextUpdateFor(item, action, bbdc = false) {
  const cur = item && TRANSITIONS[item.schedule] ? item.schedule : SCHEDULE.INIT;
  if (bbdc && item) {
    // 不背单词官方新词引擎 (LeitnerCardInMemoryImp)：需连续通过 level 1 -> 2 -> 3 三级认识，不认识保持当前级别。
    if (item.type === 'a') {
      const level = Math.min(2, Math.max(0, Number.isFinite(item.schedule) ? item.schedule : 0));
      return {
        schedule: action === 'know' ? (level >= 2 ? SCHEDULE.KNOWN : level + 1) : level,
      };
    }
    if (item.type === 'c') {
      return stepBbdcReview(item.bbdcRev, action);
    }
  }
  return { schedule: TRANSITIONS[cur][action] };
}

export function markKnow(session) {
  const { item } = selectCurrent(session);
  if (!item) return null;
  session.markedSimpleFromKnown = false;
  session.pendingAction = 'know';
  session.vocabUpdater = {
    ...nextUpdateFor(item, 'know', session.bbdc),
    failed_count: item.failed_count || 0,
  };
  return { ...item, ...session.vocabUpdater };
}

export function markHint(session) {
  const { item } = selectCurrent(session);
  if (!item) return null;
  session.markedSimpleFromKnown = false;
  session.pendingAction = 'unknow';
  session.vocabUpdater = {
    ...nextUpdateFor(item, 'unknow', session.bbdc),
    failed_count: (item.failed_count || 0) + 1,
  };
  return { ...item, ...session.vocabUpdater };
}

export function markRemember(session) {
  const { item } = selectCurrent(session);
  if (!item) return null;
  if (session.vocabUpdater.schedule === undefined) return markHint(session);
  return { ...item, ...session.vocabUpdater };
}

export function markForget(session) {
  const { item } = selectCurrent(session);
  if (!item) return null;
  const baseFailed =
    session.vocabUpdater.failed_count !== undefined
      ? session.vocabUpdater.failed_count
      : (item.failed_count || 0) + 1;
  session.pendingAction = 'unknow';
  session.vocabUpdater = {
    ...nextUpdateFor(item, 'unknow', session.bbdc),
    failed_count: baseFailed + 0.5,
  };
  return { ...item, ...session.vocabUpdater };
}

export function markUnknow(session) {
  const { item } = selectCurrent(session);
  if (!item) return null;
  session.markedSimpleFromKnown = false;
  session.pendingAction = 'unknow';
  session.vocabUpdater = {
    ...nextUpdateFor(item, 'unknow', session.bbdc),
    failed_count: (item.failed_count || 0) + 1,
  };
  return { ...item, ...session.vocabUpdater };
}

export function markTooSimple(session) {
  const { item } = selectCurrent(session);
  if (!item) return null;
  session.markedSimpleFromKnown =
    session.pendingAction === 'know' || session.vocabUpdater.schedule === SCHEDULE.KNOWN;
  session.pendingAction = 'too_easy';
  session.vocabUpdater = {
    schedule: SCHEDULE.KNOWN,
    failed_count: -1,
  };
  return { ...item, ...session.vocabUpdater };
}

export function revertSimple(session) {
  const { item } = selectCurrent(session);
  if (!item) return { backToTest: false };
  if (session.markedSimpleFromKnown) {
    session.markedSimpleFromKnown = false;
    session.pendingAction = 'know';
    session.vocabUpdater = {
      ...nextUpdateFor(item, 'know', session.bbdc),
      failed_count: item.failed_count || 0,
    };
    return { backToTest: false, preview: { ...item, ...session.vocabUpdater } };
  }
  session.markedSimpleFromKnown = false;
  session.pendingAction = '';
  session.vocabUpdater = {};
  return { backToTest: true, preview: { ...item } };
}

export function revertToUnknow(session) {
  const { item } = selectCurrent(session);
  if (!item) return null;
  session.markedSimpleFromKnown = false;
  session.pendingAction = 'unknow';
  session.vocabUpdater = {
    ...nextUpdateFor(item, 'unknow', session.bbdc),
    failed_count: (item.failed_count || 0) + 1,
  };
  return { ...item, ...session.vocabUpdater };
}

export function revertToKnow(session) {
  const { item } = selectCurrent(session);
  if (!item) return null;
  session.markedSimpleFromKnown = false;
  session.pendingAction = 'know';
  session.vocabUpdater = {
    ...nextUpdateFor(item, 'know', session.bbdc),
    failed_count: item.failed_count || 0,
  };
  return { ...item, ...session.vocabUpdater };
}

export function commitAndAdvance(session) {
  const cur = selectCurrent(session);
  if (!cur.item || session.vocabUpdater.schedule === undefined) {
    return { moved: false, enterSummary: false };
  }

  const activeQueue = session.queues.find(q => q.length > 0);
  if (!activeQueue) {
    return { moved: false, enterSummary: true };
  }

  const prevBelong = cur.belongQueue;
  const rawItem = activeQueue.shift();
  const oldSchedule = rawItem.schedule;
  const updated = { ...rawItem, ...session.vocabUpdater };
  const action =
    session.pendingAction ||
    (updated.failed_count === -1
      ? 'too_easy'
      : updated.schedule === SCHEDULE.KNOWN
        ? 'know'
        : 'unknow');

  session.currGroupItems.push({
    id: updated.item_id,
    type: updated.type,
    schedule: updated.schedule,
    failed_count: updated.failed_count,
    isWrong: session.bbdc
      ? action === 'unknow'
      : !(updated.schedule === SCHEDULE.KNOWN || updated.schedule === SCHEDULE.TEST),
  });

  if (updated.schedule !== SCHEDULE.KNOWN) {
    let pos;
    if (session.bbdc) {
      // 官方 SuperMemoryInMemoryImp: REVIEW_FAIL_INSERT_POS=10, REVIEW_PASS_INSERT_POS=15；新词组内重排步长 9。
      pos = updated.type === 'c' ? (action === 'unknow' ? 10 : 15) : 9;
    } else {
      pos = (INSERT_OFFSET[oldSchedule] && INSERT_OFFSET[oldSchedule][updated.schedule]) || 9;
    }
    activeQueue.splice(pos - 1, 0, updated);
  } else if (updated.type === 'a') {
    session.finishedNewVocabs.push(updated);
    session.study.count.newFinished += 1;
  } else {
    session.finishedOldVocabs.push(updated);
    session.study.count.oldFinished += 1;
  }

  session.vocabUpdater = {};
  session.pendingAction = '';
  session.markedSimpleFromKnown = false;

  const after = selectCurrent(session);
  const orderIsSequential =
    session.studyOrder === STUDY_ORDER.REVIEW_FIRST ||
    session.studyOrder === STUDY_ORDER.NEW_FIRST;
  const switchedQueue =
    orderIsSequential && Boolean(after.belongQueue) && prevBelong !== after.belongQueue;
  const hitGroupCap = session.learnedCount >= GROUP_SIZE;

  if (switchedQueue || hitGroupCap || after.allEmpty) {
    session.summaryItems = session.currGroupItems.slice();
    session.currGroupItems = [];
    session.learnedCount = 1;
    return { moved: true, enterSummary: true, allEmpty: after.allEmpty, committed: updated, action };
  }

  session.learnedCount += 1;
  return { moved: true, enterSummary: false, allEmpty: false, committed: updated, action };
}

function serializeSyncItem(item) {
  const out = {
    failed_count: item.failed_count,
    item_id: item.item_id,
    schedule: item.schedule,
  };
  if (item.updated_at) out.updated_at = item.updated_at;
  return out;
}

export function buildPutPayload(session, learningTimeSec) {
  const aNotFinished = sanitizeNotFinished(extractByType(session.queues, 'a')).map(
    serializeSyncItem
  );
  const cNotFinished = sanitizeNotFinished(extractByType(session.queues, 'c')).map(
    serializeSyncItem
  );
  const aKnown = session.finishedNewVocabs.map(serializeSyncItem);
  const cKnown = session.finishedOldVocabs.map(serializeSyncItem);

  const lt =
    typeof learningTimeSec === 'number'
      ? Math.max(session.study.learningTime, Math.floor(learningTimeSec))
      : session.study.learningTime;

  return {
    a_items: aNotFinished,
    a_items_known: aKnown,
    c_items: cNotFinished,
    c_items_known: cKnown,
    date: session.study.date,
    learning_time: lt,
  };
}
