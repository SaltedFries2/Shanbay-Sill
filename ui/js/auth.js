/**
 * 登录弹窗控制器：扇贝 / 不背单词双通道微信扫码异步长轮询 + 扇贝手动粘贴 Cookie 兜底。
 */

export function createAuthController({
  api,
  $,
  onLoggedIn,
  closeModal,
  toast,
  getProvider = () => 'shanbay',
}) {
  let pollToken = 0;
  let manualMode = false;

  const isBbdc = () => getProvider() === 'bbdc';
  const providerName = () => (isBbdc() ? '不背单词' : '扇贝');

  function syncLabels() {
    const bbdc = isBbdc();
    const name = providerName();
    if (bbdc) manualMode = false;
    $('#cookieModalTitle').textContent = manualMode ? '手动粘贴 Cookie' : `扫码登录${name}`;
    $('#toggleLoginModeBtn').hidden = bbdc;
    $('#toggleLoginModeBtn').textContent = manualMode ? '返回微信扫码登录' : '改用手动粘贴 Cookie';
    const stEl = $('#qrStatus');
    if (stEl) stEl.textContent = `请使用微信扫一扫登录${name}`;
  }

  function stop() {
    pollToken += 1;
  }

  async function startQrFlow() {
    stop();
    const myToken = pollToken;
    const imgEl = $('#qrImg');
    const ovEl = $('#qrOverlay');
    const stEl = $('#qrStatus');
    const bbdc = isBbdc();

    imgEl.hidden = true;
    ovEl.hidden = false;
    ovEl.textContent = '获取二维码…';
    stEl.textContent = `请使用微信扫一扫登录${providerName()}`;

    const startRes = bbdc ? await api.bbdcStartQr() : await api.startQr();
    if (myToken !== pollToken) return;
    if (!startRes || !startRes.ok || !startRes.uuid) {
      ovEl.textContent = '获取失败 · 点击重试';
      stEl.textContent = (startRes && startRes.error) || '网络异常';
      return;
    }

    imgEl.src = startRes.qr_image;
    imgEl.hidden = false;
    ovEl.hidden = true;

    const uuid = startRes.uuid;
    let lastCode = '';

    while (myToken === pollToken && !$('#cookieModal').hidden && !manualMode) {
      const pollRes = bbdc
        ? await api.bbdcPollQr(uuid, lastCode)
        : await api.pollQr(uuid, lastCode);
      if (myToken !== pollToken) return;

      if (!pollRes || pollRes._ipcError) {
        await new Promise(r => setTimeout(r, 1200));
        continue;
      }

      const status = pollRes.status;
      if (status === 'waiting') {
        if (bbdc) await new Promise(r => setTimeout(r, 400));
        continue;
      }

      if (status === 'scanned') {
        lastCode = '404';
        ovEl.hidden = false;
        ovEl.textContent = '已扫码 · 请在手机确认';
        stEl.textContent = '在微信中点击「允许」即可自动保存登录';
        continue;
      }
      if (status === 'confirmed') {
        ovEl.hidden = false;
        ovEl.textContent = '登录成功！';
        stEl.textContent = '登录态已保存，正在进入词书…';
        toast('扫码登录成功');
        stop();
        closeModal('cookieModal');
        await onLoggedIn();
        return;
      }
      if (status === 'cancelled') {
        ovEl.hidden = false;
        ovEl.textContent = '已取消 · 点击刷新';
        stEl.textContent = '你已取消此次扫码登录';
        return;
      }
      if (status === 'expired') {
        ovEl.hidden = false;
        ovEl.textContent = '已过期 · 点击刷新';
        stEl.textContent = '二维码已过期，点击上方刷新';
        return;
      }

      ovEl.hidden = false;
      ovEl.textContent = '点击重试';
      stEl.textContent = pollRes.msg || pollRes.error || '登录异常';
      return;
    }
  }

  function setMode(manual) {
    manualMode = isBbdc() ? false : Boolean(manual);
    $('#qrPane').hidden = manualMode;
    $('#manualCookiePane').hidden = !manualMode;
    syncLabels();
    if (manualMode) {
      stop();
    } else if (!$('#cookieModal').hidden) {
      startQrFlow();
    }
  }

  async function submitManualCookie() {
    if (isBbdc()) return;
    const btn = $('#saveCookieBtn');
    const raw = $('#cookieInput').value.trim();
    const errEl = $('#cookieErr');
    errEl.hidden = true;
    if (!raw) {
      errEl.textContent = '请粘贴 Cookie';
      errEl.hidden = false;
      return;
    }
    btn.disabled = true;
    try {
      const r = await api.saveCookies(raw);
      if (r && r.ok) {
        closeModal('cookieModal');
        $('#cookieInput').value = '';
        await onLoggedIn();
      } else {
        errEl.textContent = (r && r.error) || '保存失败';
        errEl.hidden = false;
      }
    } finally {
      btn.disabled = false;
    }
  }

  function bind() {
    $('#qrBox').onclick = () => {
      if (!$('#qrOverlay').hidden) startQrFlow();
    };
    $('#toggleLoginModeBtn').onclick = () => {
      if (!isBbdc()) setMode(!manualMode);
    };
    $('#saveCookieBtn').onclick = submitManualCookie;
  }

  return { bind, setMode, stop };
}
