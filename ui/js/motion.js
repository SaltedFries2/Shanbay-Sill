/**
 * 基于 Anime.js v5.0.1 (MIT) 的轻量可中断动效封装。
 * - 自动遵循 `prefers-reduced-motion: reduce`；
 * - 每次触发前先 `remove()` 终止旧动画，保证高频键盘刷词零排队、零卡顿；
 * - 动画结束清理临时 inline transform/opacity，避免静态文字亚像素发虚；
 * - 每次调用新建 `spring()` 实例，避免并发动画共享可变弹簧状态。
 */
import { animate, spring, stagger, remove } from './vendor/anime.esm.min.js';

const reducedMq =
  typeof window !== 'undefined' && typeof window.matchMedia === 'function'
    ? window.matchMedia('(prefers-reduced-motion: reduce)')
    : null;
let reducedMotion = Boolean(reducedMq && reducedMq.matches);
if (reducedMq && typeof reducedMq.addEventListener === 'function') {
  reducedMq.addEventListener('change', e => {
    reducedMotion = e.matches;
  });
}

const springSnappy = () => spring({ bounce: 0.18, duration: 240 });
const springPopover = () => spring({ bounce: 0, duration: 220 });
const springToast = () => spring({ bounce: 0.24, duration: 250 });
const springShell = () => spring({ bounce: 0.12, duration: 280 });

function toArray(targets) {
  if (!targets) return [];
  if (Array.isArray(targets)) return targets.filter(Boolean);
  if (typeof targets.length === 'number' && !targets.tagName) return Array.from(targets).filter(Boolean);
  return [targets];
}

function clearInline(targets, clearOpacity = true) {
  for (const el of toArray(targets)) {
    if (!el.style) continue;
    el.style.transform = '';
    if (clearOpacity) el.style.opacity = '';
  }
}

export function animateShellEnter(shellEl) {
  if (!shellEl || reducedMotion) return;
  remove(shellEl);
  animate(shellEl, {
    opacity: { from: 0, to: 1, duration: 180, ease: 'outQuad' },
    translateY: [6, 0],
    scale: [0.975, 1],
    ease: springShell(),
    onComplete: () => clearInline(shellEl),
  });
}

export function animateFrontEnter(stageEl, direction = 'next') {
  if (!stageEl || reducedMotion) return;
  const word = stageEl.querySelector('.front-word');
  const phon = stageEl.querySelector('.phonetic-line');
  const dx = direction === 'back' ? -10 : 0;
  const dy = direction === 'back' ? 0 : 10;
  if (word) {
    remove(word);
    animate(word, {
      opacity: { from: 0, to: 1, duration: 140, ease: 'outQuad' },
      translateX: [dx, 0],
      translateY: [dy, 0],
      scale: [0.96, 1],
      ease: springSnappy(),
      onComplete: () => clearInline(word),
    });
  }
  if (phon) {
    remove(phon);
    animate(phon, {
      opacity: [0, 1],
      translateY: [6, 0],
      duration: 180,
      delay: 32,
      ease: 'outCubic',
      onComplete: () => clearInline(phon),
    });
  }
}

export function animateDetailEnter(stageEl) {
  if (!stageEl || reducedMotion) return;
  const top = stageEl.querySelector('.detail-top');
  const senses = toArray(stageEl.querySelectorAll('.sense-line'));
  const examples = toArray(stageEl.querySelectorAll('.ex-item'));

  if (top) {
    remove(top);
    animate(top, {
      opacity: [0, 1],
      translateY: [8, 0],
      duration: 190,
      ease: 'outQuart',
      onComplete: () => clearInline(top),
    });
  }
  if (senses.length) {
    remove(senses);
    animate(senses, {
      opacity: [0, 1],
      translateY: [8, 0],
      duration: 210,
      delay: stagger(24, { start: 26 }),
      ease: 'outCubic',
      onComplete: () => clearInline(senses),
    });
  }
  if (examples.length) {
    const cap = examples.slice(0, 6);
    remove(cap);
    animate(cap, {
      opacity: [0, 1],
      translateY: [10, 0],
      duration: 230,
      delay: stagger(32, { start: Math.min(72, 28 + senses.length * 20) }),
      ease: 'outCubic',
      onComplete: () => clearInline(cap),
    });
  }
}

export function animateSummaryEnter(stageEl) {
  if (!stageEl || reducedMotion) return;
  const rows = toArray(stageEl.querySelectorAll('.sum-row')).slice(0, 12);
  if (!rows.length) return;
  remove(rows);
  animate(rows, {
    opacity: [0, 1],
    translateY: [7, 0],
    duration: 200,
    delay: stagger(18, { start: 15 }),
    ease: 'outCubic',
    onComplete: () => clearInline(rows),
  });
}

export function animateCenterEnter(stageEl) {
  if (!stageEl || reducedMotion) return;
  const msg = stageEl.querySelector('.center-msg');
  if (!msg) return;
  remove(msg);
  animate(msg, {
    opacity: [0, 1],
    scale: [0.96, 1],
    translateY: [5, 0],
    duration: 200,
    ease: 'outCubic',
    onComplete: () => clearInline(msg),
  });
}

export function animateDockEnter(dockEl) {
  if (!dockEl || reducedMotion) return;
  remove(dockEl);
  animate(dockEl, {
    opacity: [0.35, 1],
    translateY: [3, 0],
    duration: 150,
    ease: 'outCubic',
    onComplete: () => clearInline(dockEl),
  });
}

const popoverTokens = new WeakMap();

function originForSide(side) {
  switch (side) {
    case 'top':
      return '85% 100%';
    case 'bottom':
      return '85% 0%';
    case 'left':
      return '100% 85%';
    case 'right':
      return '0% 85%';
    default:
      return '50% 50%';
  }
}

export function cancelPopoverMotion(shellEl) {
  if (!shellEl) return;
  popoverTokens.set(shellEl, (popoverTokens.get(shellEl) || 0) + 1);
  remove(shellEl);
  clearInline(shellEl);
}

function isNativeGlassSurface() {
  return (
    typeof document !== 'undefined' &&
    document.documentElement.getAttribute('data-glass-engine') === 'native-dcomp'
  );
}

function slideOffsetForSide(side) {
  if (side === 'top') return { x: 0, y: 6 };
  if (side === 'bottom') return { x: 0, y: -6 };
  if (side === 'left') return { x: 6, y: 0 };
  if (side === 'right') return { x: -6, y: 0 };
  return { x: 0, y: 5 };
}

export function preparePopoverOpen(shellEl, side) {
  if (!shellEl) return;
  popoverTokens.set(shellEl, (popoverTokens.get(shellEl) || 0) + 1);
  remove(shellEl);
  if (reducedMotion) {
    clearInline(shellEl);
    return;
  }
  shellEl.style.opacity = '0';
  if (isNativeGlassSurface()) {
    const off = slideOffsetForSide(side);
    shellEl.style.transform = `translate3d(${off.x}px, ${off.y}px, 0)`;
  } else {
    shellEl.style.transformOrigin = originForSide(side);
    shellEl.style.transform = 'scale(0.96)';
  }
}

export function animatePopoverOpen(shellEl, side) {
  if (!shellEl) return;
  const token = (popoverTokens.get(shellEl) || 0) + 1;
  popoverTokens.set(shellEl, token);
  remove(shellEl);
  if (reducedMotion) {
    clearInline(shellEl);
    return;
  }
  if (isNativeGlassSurface()) {
    const off = slideOffsetForSide(side);
    animate(shellEl, {
      opacity: { from: 0, to: 1, duration: 150, ease: 'outQuad' },
      translateX: [off.x, 0],
      translateY: [off.y, 0],
      ease: springPopover(),
      onComplete: () => {
        if (popoverTokens.get(shellEl) === token) clearInline(shellEl);
      },
    });
    return;
  }
  shellEl.style.transformOrigin = originForSide(side);
  animate(shellEl, {
    opacity: { from: 0, to: 1, duration: 145, ease: 'outQuad' },
    scale: [0.96, 1],
    ease: springPopover(),
    onComplete: () => {
      if (popoverTokens.get(shellEl) === token) clearInline(shellEl);
    },
  });
}

export function animatePopoverClose(shellEl, side, onDone) {
  if (!shellEl) {
    if (onDone) onDone();
    return;
  }
  const token = (popoverTokens.get(shellEl) || 0) + 1;
  popoverTokens.set(shellEl, token);
  remove(shellEl);
  if (reducedMotion || isNativeGlassSurface()) {
    shellEl.style.opacity = '0';
    if (onDone) onDone();
    return;
  }
  shellEl.style.transformOrigin = originForSide(side);
  let finished = false;
  animate(shellEl, {
    opacity: 0,
    scale: 0.96,
    duration: 120,
    ease: 'inQuad',
    onComplete: () => {
      if (finished || popoverTokens.get(shellEl) !== token) return;
      finished = true;
      // 保持 opacity=0 直到原生 hidePopover 完成，避免隐藏前闪现一帧。
      if (onDone) onDone();
    },
  });
}

export function animateToastShow(toastEl) {
  if (!toastEl) return;
  remove(toastEl);
  toastEl.classList.add('visible');
  if (reducedMotion) {
    toastEl.style.opacity = '1';
    toastEl.style.transform = '';
    return;
  }
  animate(toastEl, {
    opacity: { from: 0, to: 1, duration: 120, ease: 'outQuad' },
    translateY: [8, 0],
    scale: [0.93, 1],
    ease: springToast(),
  });
}

export function animateToastHide(toastEl) {
  if (!toastEl) return;
  remove(toastEl);
  if (reducedMotion) {
    toastEl.classList.remove('visible');
    clearInline(toastEl);
    return;
  }
  animate(toastEl, {
    opacity: 0,
    translateY: 6,
    scale: 0.96,
    duration: 140,
    ease: 'outQuad',
    onComplete: () => {
      toastEl.classList.remove('visible');
      clearInline(toastEl);
    },
  });
}

/**
 * 为 `.seg` 分段控件驱动弹性滑动胶囊指示器。
 */
export function syncSegmentedThumb(segEl, immediate = false) {
  if (!segEl) return false;
  const active = segEl.querySelector('button.active');
  if (!active || active.offsetWidth <= 0) return false;

  let thumb = segEl.querySelector(':scope > .seg-thumb');
  if (!thumb) {
    thumb = document.createElement('span');
    thumb.className = 'seg-thumb';
    thumb.setAttribute('aria-hidden', 'true');
    segEl.insertBefore(thumb, segEl.firstChild);
  }
  const x = active.offsetLeft;
  const w = active.offsetWidth;
  const first = segEl.dataset.thumbReady !== '1';

  remove(thumb);
  if (first || immediate || reducedMotion) {
    thumb.style.transform = `translateX(${x}px)`;
    thumb.style.width = `${w}px`;
    segEl.dataset.thumbReady = '1';
  } else {
    animate(thumb, {
      translateX: x,
      width: w,
      ease: springSnappy(),
    });
  }
  segEl.classList.add('has-thumb');
  return true;
}

export function animatePinToggle(btnEl, pinned) {
  if (!btnEl || reducedMotion) return;
  remove(btnEl);
  animate(btnEl, {
    scale: [1, 1.18, 1],
    rotate: pinned ? [0, -16, 0] : [0, 12, 0],
    duration: 280,
    ease: 'outCubic',
    onComplete: () => clearInline(btnEl, false),
  });
}

export function animatePop(el, peak = 1.06) {
  if (!el || reducedMotion) return;
  remove(el);
  animate(el, {
    scale: [0.95, peak, 1],
    duration: 230,
    ease: 'outCubic',
    onComplete: () => clearInline(el, false),
  });
}

export function animateWordPulse(el) {
  if (!el || reducedMotion) return;
  remove(el);
  animate(el, {
    scale: [1, 1.038, 1],
    duration: 220,
    ease: 'outQuad',
    onComplete: () => clearInline(el, false),
  });
}

export function animateProgressTick(el) {
  if (!el || reducedMotion) return;
  remove(el);
  animate(el, {
    scale: [1, 1.08, 1],
    duration: 210,
    ease: 'outQuad',
    onComplete: () => clearInline(el, false),
  });
}
