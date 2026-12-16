/**
 * 单实例音频控制器：切词或重新播放时立即终止上一条音频并清理高亮状态。
 */

export function createAudioController() {
  let current = null;
  let seq = 0;

  function clearHighlight() {
    document.querySelectorAll('.phonetic-line.playing').forEach(el => el.classList.remove('playing'));
  }

  function stop() {
    seq += 1;
    clearHighlight();
    if (!current) return;
    try {
      current.onended = null;
      current.onerror = null;
      current.pause();
      current.removeAttribute('src');
      current.load();
    } catch (_) {}
    current = null;
  }

  function play(url, highlightPhonetic = false) {
    stop();
    if (!url) return;
    const mySeq = seq;
    try {
      const audio = new Audio(url);
      current = audio;
      if (highlightPhonetic) {
        document.querySelectorAll('.phonetic-line').forEach(el => el.classList.add('playing'));
      }
      const finish = () => {
        if (current === audio && mySeq === seq) {
          clearHighlight();
        }
      };
      audio.onended = finish;
      audio.onerror = finish;
      const p = audio.play();
      if (p && typeof p.catch === 'function') {
        p.catch(finish);
      }
    } catch (_) {
      clearHighlight();
      current = null;
    }
  }

  return { play, stop };
}
