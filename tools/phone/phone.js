/* Browser controller. Only the single-use enrollment QR uses a URL fragment. */
(() => {
  "use strict";
  const byId = id => document.getElementById(id);
  const remote = byId("remote");
  const screen = byId("screen");
  const video = byId("video");
  const live = byId("live");
  const sound = byId("sound");
  const outerStage = byId("stage");
  const stage = byId("picture");
  const surface = byId("surface");
  const scrollArea = byId("scroll-area");
  const viewport = byId("viewport");
  const displayChoice = byId("display");
  const zoom = byId("zoom");
  const magnification = byId("magnification");
  const zoomIn = byId("zoom-in");
  const zoomOut = byId("zoom-out");
  const zoomFill = byId("zoom-fill");
  const touchMode = byId("touch-mode");
  const trackpad = byId("trackpad");
  const pointerMode = byId("pointer-mode");
  const padDrag = byId("pad-drag");
  const panToggle = byId("pan-view");
  const focusMode = byId("focus-mode");
  const toolbar = remote.querySelector(".toolbar");
  const readHint = byId("read-hint");
  const mark = byId("touch-mark");
  const holdRing = byId("hold-ring");
  const audioIndicator = byId("audio-indicator");
  const aim = byId("aim");
  const panMap = byId("pan-map");
  const overview = byId("overview");
  const visibleArea = byId("visible-area");
  const loupe = byId("loupe");
  const lens = loupe.querySelector("canvas");
  let cursor = null;
  const typing = byId("typing");
  const inputWait = byId("input-wait");
  const keyboard = byId("keyboard");
  const status = byId("status");
  const info = byId("session-info");
  const browserLink = byId("browser-link");
  const linkMessage = byId("link-message");
  const linkAddress = byId("link-address");
  const saveData = byId("save-data");
  const naturalScroll = byId("natural-scroll");
  const scrollDirHint = byId("scroll-dir-hint");
  const padSpeedRow = byId("pad-speed-row");
  const padSpeedGroup = byId("pad-speed");
  const linePaste = byId("line-paste");
  const recovery = byId("recovery");
  const retry = byId("retry");
  const utf8 = new TextEncoder();
  const byteLength = text => utf8.encode(text).length;
  const prefsKey = "jwm-remote-prefs-v1";
  const padSpeedScales = { fine: .65, normal: 1, fast: 1.55 };
  let naturalScrollEnabled = true;
  let padSpeed = "normal";
  let padSpeedScale = 1;
  function syncInputPrefs() {
    naturalScroll.checked = naturalScrollEnabled;
    scrollDirHint.textContent = naturalScrollEnabled
      ? "当前：自然滚动（内容随手指移动）" : "当前：传统滚动（内容与手指反向）";
    padSpeedScale = padSpeedScales[padSpeed] || 1;
    for (const button of padSpeedGroup.querySelectorAll("[data-speed]")) {
      button.setAttribute("aria-pressed", String(button.dataset.speed === padSpeed));
    }
  }
  function saveInputPrefs() {
    try {
      if (naturalScrollEnabled && padSpeed === "normal") localStorage.removeItem(prefsKey);
      else localStorage.setItem(prefsKey, JSON.stringify({ naturalScroll: naturalScrollEnabled, padSpeed }));
    } catch {}
  }
  try {
    const stored = JSON.parse(localStorage.getItem(prefsKey) || "null");
    if (stored && typeof stored === "object") {
      if (typeof stored.naturalScroll === "boolean") naturalScrollEnabled = stored.naturalScroll;
      if (typeof stored.padSpeed === "string" && Object.hasOwn(padSpeedScales, stored.padSpeed)) {
        padSpeed = stored.padSpeed;
      }
    }
  } catch {}
  syncInputPrefs();
  naturalScroll.addEventListener("change", () => {
    naturalScrollEnabled = naturalScroll.checked;
    syncInputPrefs();
    saveInputPrefs();
  });
  padSpeedGroup.addEventListener("click", event => {
    const speed = event.target.closest("[data-speed]")?.dataset.speed;
    if (!speed || !Object.hasOwn(padSpeedScales, speed)) return;
    padSpeed = speed;
    syncInputPrefs();
    saveInputPrefs();
  });
  let session = null;
  let pageVersion = 0;
  let wakeSentinel = null, wakeRequesting = false;
  function haptic(pattern) {
    if (typeof navigator.vibrate === "function") {
      try { navigator.vibrate(pattern); } catch {}
    }
  }
  async function acquireWakeLock() {
    if (!session || document.hidden || wakeSentinel || wakeRequesting || !navigator.wakeLock?.request) return;
    wakeRequesting = true;
    try {
      const lock = await navigator.wakeLock.request("screen");
      if (!session || document.hidden) {
        lock?.release?.().catch(() => {});
        return;
      }
      wakeSentinel = lock;
      lock?.addEventListener?.("release", () => { if (wakeSentinel === lock) wakeSentinel = null; });
    } catch {} finally {
      wakeRequesting = false;
    }
  }
  function releaseWakeLock() {
    const lock = wakeSentinel;
    wakeSentinel = null;
    lock?.release?.().catch(() => {});
  }
  function updateQuality(owner = session) {
    if (!owner?.ready || document.body.dataset.state !== "connected") {
      delete document.body.dataset.quality;
      return;
    }
    const rtt = owner.requestMs || 0;
    const quality = rtt > 450 ? "weak" : rtt > 150 ? "fair" : "good";
    document.body.dataset.quality = quality;
    const audio = owner.audio ? "，正在播放声音" : "";
    const tag = quality === "weak" ? "，弱网" : quality === "fair" ? "，网络一般" : "";
    byId("details").setAttribute("aria-label", status.textContent + tag + audio + "，会话详情");
  }
  const standalone = () => navigator.standalone || matchMedia("(display-mode: standalone)").matches;
  let installPrompt;
  window.addEventListener("beforeinstallprompt", event => {
    event.preventDefault();
    installPrompt = event;
    byId("install").hidden = false;
  });
  byId("install").addEventListener("click", async () => {
    const prompt = installPrompt;
    installPrompt = null;
    byId("install").hidden = true;
    if (prompt) await prompt.prompt().catch(() => {});
  });
  window.addEventListener("appinstalled", () => { byId("home-install").hidden = true; });

  function closeDirect(owner) {
    if (!owner) return;
    owner.keepDirectOnAbort = false;
    owner.directAbort?.abort();
    owner.directAbort = null;
    owner.direct?.close();
    owner.direct = null;
    owner.directInput = null;
    owner.directPause = null;
    if (session === owner) byId("route").textContent = owner.baseRoute;
  }
  function cancelQuickPaste(owner) {
    if (!owner?.quickPasteAbort) return;
    owner.quickPasteAbort.abort();
    owner.quickPasteAbort = null;
  }

  function wantsDetail(owner) {
    const monitorHasVideo = owner.monitorVideo && owner.video && live.checked
      && performance.now() >= owner.videoRetry;
    return owner.zoomDetail && !saveData.checked
      && (requestedZoom() > 1 || (!!owner.monitor && !monitorHasVideo))
      && performance.now() >= owner.detailRetry;
  }

  async function post(path, owner, data, detail = false, signal) {
    const headers = { "Content-Type": "application/json" };
    if (owner) headers.Authorization = "Bearer " + owner.token;
    if (owner?.layout && (path === "/frame" || (path === "/input" && owner.monitor && data.type !== "release"))) {
      headers["X-JWM-Layout"] = "1";
    }
    // Confirm only an image we decoded. Zero requests a full image after
    // reconnect, visibility changes or a missing revision.
    const controller = new AbortController();
    const cancel = () => controller.abort();
    if (signal?.aborted) cancel();
    signal?.addEventListener("abort", cancel, { once: true });
    if (path === "/frame") {
      headers["X-JWM-Frame"] = (owner.ready && owner.frameId) || "0";
      if (owner.cursorlessReading && reading) headers["X-JWM-Reading"] = "1";
      if (saveData.checked) headers["X-JWM-Data-Saver"] = "1";
      else if (detail) headers["X-JWM-Detail"] = "1";
      owner.frameRequest = controller;
    }
    const timer = setTimeout(() => controller.abort(), 5000);
    try {
      const response = await fetch(path, {
        method: "POST", headers, body: data && JSON.stringify(data),
        mode: "same-origin", credentials: "omit", redirect: "error",
        cache: "no-store", referrerPolicy: "same-origin", signal: controller.signal,
        keepalive: path === "/disconnect" || data?.type === "release",
      });
      if (response.status !== 200) return { code: response.status };
      if (path === "/frame") {
        const id = response.headers.get("X-JWM-Frame");
        const frameId = /^[0-9]{1,10}$/.test(id) && Number(id) <= 0xffffffff ? id : null;
        return { code: 200, data: await response.blob(), frameId };
      }
      return { code: 200, data: await response.json() };
    } finally {
      signal?.removeEventListener("abort", cancel);
      if (path === "/frame") owner.frameRequest = null;
      clearTimeout(timer);
    }
  }

  function state(name, message) {
    document.body.dataset.state = name;
    inputWait.hidden = true;
    byId("notice").hidden = true;
    byId("loading").hidden = name !== "connecting" || !recovery.hidden;
    status.textContent = name === "connected" && session?.remembered ? session.remembered : message;
    byId("details").setAttribute("aria-label", status.textContent + "，会话详情");
    updateQuality();
  }

  function notice(message) {
    const owner = session;
    if (!owner?.ready) return;
    clearTimeout(owner.noticeTimer);
    const bubble = byId("notice");
    bubble.textContent = message;
    bubble.hidden = false;
    owner.noticeTimer = setTimeout(() => {
      if (session === owner) bubble.hidden = true;
    }, 2200);
  }

  function finished(message) {
    terminalLink(false);
    byId("remote").hidden = true;
    byId("pair").hidden = false;
    pinVisible(false);
    byId("pair-title").textContent = "连接已结束";
    byId("pair-error").textContent = message;
    byId("connect").disabled = true;
    byId("connect").textContent = "连接已结束";
    state("ended", "已断开");
  }

  function end(message, disconnect = false) {
    const owner = session;
    if (!owner) return;
    releaseWakeLock();
    stopInertia();
    stopSound(owner);
    cancelQuickPaste(owner);
    closeDirect(owner);
    setDraft(null);
    session = null;
    owner.frameRequest?.abort();
    clearPictures(owner);
    clearTimeout(owner.timer);
    clearTimeout(owner.bookmarkTimer);
    byId("bookmark-hint").hidden = true;
    clearTimeout(owner.noticeTimer);
    clearTimeout(owner.markTimer);
    mark.hidden = true;
    hideHoldRing();
    setFocusMode(false);
    clearTimeout(owner.clock);
    info.close();
    stopRepeat();
    resetGesture();
    setTrackpad(false);
    syncPadButtons();
    setZoom(1);
    updateDisplays();
    zoom.disabled = true;
    owner.queue.length = 0;
    typing.blur();
    finished(message);
    if (owner.remembered) {
      savedPage(message, owner.remembered);
      if (owner.automatic) {
        document.querySelector(".privacy").textContent = "请使用原来配对的浏览器重新连接。锁屏时需开启锁屏键盘权限。";
      }
      recovery.hidden = true;
    }
    if (disconnect) post("/disconnect", owner).catch(() => {});
  }

  function expired() {
    end(session?.remembered
      ? "会话已过期、已撤销或已在其他页面连接。请确认共享状态后再重连。"
      : "连接已过期，请在电脑上重新开启连接");
  }

  function permissions(allowed) {
    session.control = allowed;
    document.body.dataset.mode = allowed ? "control" : "view";
    byId("access").textContent = allowed ? "可控制" : "仅查看";
    pointerMode.hidden = !allowed;
    byId("view-mode").hidden = allowed;
    // View-only sessions have no input dock. Keep Reading beside the zoom
    // controls instead of requiring a reach to the top of a tall screen.
    byId(allowed ? "session-bar" : "view-tools").append(focusMode);
    updateFocusLabel();
    trackpad.closest("label").hidden = !allowed;
    padSpeedRow.hidden = !allowed;
    naturalScroll.closest("label").hidden = !allowed;
    pointerMode.disabled = trackpad.disabled = !allowed || !session.ready;
    syncPadButtons();
    setTrackpad(false);
    refreshZoomButtons();
    byId("controls").hidden = !allowed;
    linePaste.hidden = !(allowed && session.services.clipboard);
    byId("typing-help").hidden = !allowed;
    byId("horizontal-help").hidden = !session.horizontalScroll;
    setupShortcuts(allowed ? session.shortcuts : null);
    const names = { clipboard: "剪贴板", files: "文件", audio: "电脑声音", wake: "唤醒", direct: "局域网直连" };
    const extras = Object.keys(names).filter(key => allowed && session.services[key]).map(key => names[key]);
    byId("service-list").textContent = !allowed ? "仅查看" : extras.length
      ? "已允许 · " + extras.join("、") : "可控制 · 未开启传输、声音、唤醒或局域网直连";
    const hint = byId("permission-hint");
    hint.hidden = !allowed || !session.browserId;
    if (!hint.hidden) {
      hint.textContent = "在电脑按 Alt+R → Ctrl+D，选此浏览器 → Permissions 修改权限。保存后重连。";
    }
    updateDisplayHint();
    if (!allowed) {
      cancelQuickPaste(session);
      setDraft(null);
      typing.blur();
    }
  }

  function imageSize(bytes) {
    if (bytes < 1024) return bytes + " B";
    if (bytes < 1024 ** 2) return (bytes / 1024).toFixed(1) + " KiB";
    if (bytes < 1024 ** 3) return (bytes / 1024 ** 2).toFixed(1) + " MiB";
    return (bytes / 1024 ** 3).toFixed(2) + " GiB";
  }

  // The server enforces the actual deadline. Never store the grant or timer.
  function countdown() {
    if (!session || !info.open) return;
    const seconds = Math.max(0, Math.ceil((session.until - Date.now()) / 1000));
    const two = n => String(n).padStart(2, "0");
    byId("remaining").textContent = two(Math.floor(seconds / 60)) + ":" + two(seconds % 60);
    byId("frame-time").textContent = session.ready ? session.requestMs + " ms" : "—";
    byId("frame-bytes").textContent = imageSize(session.imageBytes);
    const stats = session.stats;
    byId("video-rate").textContent = stats ? (stats.fps ? stats.fps + " FPS" : "画面静止")
      : session.detail ? "高清" : saveData.checked ? "省流量" : session.streaming ? "连接中" : "静帧";
    byId("video-bitrate").textContent = stats ? stats.kbps + " kbps" : "—";
    byId("quality-summary").textContent = [session.video && byId("video-rate").textContent,
      byId("frame-time").textContent].filter(Boolean).join(" · ");
    if (seconds) session.clock = setTimeout(countdown, 1000);
  }

  let transferTool, tabVersion = 0;
  const tabs = [...byId("session-tabs").querySelectorAll("button")];
  function closeTools() {
    tabVersion++;
    transferTool?.destroy();
    transferTool = null;
    byId("transfer-tab").removeAttribute("data-busy");
  }

  function stopSound(owner, message = "播放系统输出，切到后台自动关闭") {
    if (owner?.audio) {
      owner.audio.abort();
      owner.audio = null;
    }
    sound.checked = false;
    audioIndicator.hidden = true;
    byId("sound-hint").textContent = message;
    updateQuality(owner);
  }

  sound.addEventListener("change", async () => {
    const owner = session;
    if (!sound.checked || !owner?.ready || !owner.services.audio) return stopSound(owner);
    const controller = owner.audio = new AbortController();
    const { signal } = controller;
    let timer;
    const watch = () => {
      clearTimeout(timer);
      timer = setTimeout(() => {
        if (owner.audio === controller) stopSound(owner, "声音中断，可重新开启");
      }, 4500);
    };
    try {
      // Start Web Audio inside the user gesture, before any network await.
      const Context = window.AudioContext || window.webkitAudioContext;
      const ctx = new Context({ latencyHint: "interactive" });
      signal.addEventListener("abort", () => ctx.close().catch(() => {}), { once: true });
      byId("sound-hint").textContent = "正在连接电脑声音…";
      watch();
      await ctx.resume();
      const response = await fetch("/audio", {
        method: "POST", mode: "same-origin", credentials: "omit", redirect: "error", cache: "no-store",
        headers: { Authorization: "Bearer " + owner.token, "Content-Type": "application/json" }, signal,
      });
      if (signal.aborted) return;
      if (response.status === 429) return stopSound(owner, "其他浏览器正在播放，稍后再试");
      if (response.status !== 200) throw new Error();
      const reader = response.body.getReader();
      byId("sound-hint").textContent = "正在播放系统输出";
      audioIndicator.hidden = false;
      updateQuality(owner);
      let next = 0, pending = null;
      while (!signal.aborted) {
        const { done, value } = await reader.read();
        if (signal.aborted) return;
        if (done) throw new Error();
        watch();
        // Fetch chunks need not end on a 16-bit sample boundary.
        const bytes = new Uint8Array(value.length + (pending == null ? 0 : 1));
        if (pending != null) bytes[0] = pending;
        bytes.set(value, pending == null ? 0 : 1);
        pending = bytes.length % 2 ? bytes[bytes.length - 1] : null;
        const count = bytes.length >> 1;
        const now = ctx.currentTime;
        if (!count || next - now > .18) continue;
        const samples = new DataView(bytes.buffer);
        const buffer = ctx.createBuffer(1, Math.min(2880, count), 24000);
        const mono = buffer.getChannelData(0);
        for (let i = 0; i < mono.length; i++) {
          mono[i] = samples.getInt16(2 * (count - mono.length + i), true) / 32768;
        }
        const source = ctx.createBufferSource();
        source.buffer = buffer;
        source.connect(ctx.destination);
        if (next < now) next = now + .06;
        source.start(next);
        next += buffer.duration;
      }
    } catch {
      if (owner.audio === controller) stopSound(owner, "无法播放，请检查电脑的默认输出、pactl 和 parec");
    } finally {
      clearTimeout(timer);
    }
  });
  async function selectTab(selected, onTransferReady) {
    const version = ++tabVersion;
    for (const button of tabs) {
      const active = selected === button;
      button.setAttribute("aria-pressed", String(active));
      byId(button.getAttribute("aria-controls")).hidden = !active;
    }
    byId("session-pages").scrollTop = 0;
    const owner = session;
    if (!owner || selected !== byId("transfer-tab")) {
      transferTool?.hide();
      return;
    }
    const { files, clipboard } = owner.services;
    byId("file-tools").hidden = !files;
    byId("clipboard-tools").hidden = !clipboard;
    const hint = byId("transfer-hint");
    hint.textContent = files && clipboard ? "" : owner.browserId && owner.control
      ? "在电脑按 Alt+R → Ctrl+D → " + owner.browserId + " → Permissions 开通所需功能，保存后重连。"
      : "传输需要电脑端先为可控制的浏览器授权。";
    if (!files && !clipboard) return;
    if (transferTool) {
      onTransferReady?.(transferTool);
      return;
    }
    try {
      const { mount } = await import("/transfer.js");
      if (version !== tabVersion || session !== owner || !info.open || !owner.ready) return;
      transferTool = mount((path, data, signal) => post(path, owner, data, false, signal), imageSize, {
        onBusy: active => byId("transfer-tab").toggleAttribute("data-busy", active),
      });
      onTransferReady?.(transferTool);
    } catch {
      if (version === tabVersion) hint.textContent = "加载失败，请检查网络再打开传输。";
    }
  }
  for (const button of tabs) button.addEventListener("click", () => {
    // Tapping the current destination again must not discard a transfer or its draft.
    if (button.getAttribute("aria-pressed") !== "true") selectTab(button);
  });

  // Browsers isolate pairing keys by origin. Save only explicitly added
  // public bookmark addresses, never QR fragments, queries or credentials.
  const devicesKey = "jwm-remote-links-v1";
  function bookmark(value) {
    if (typeof value !== "string" || value.length > 300 || /[?#@\\\s]/.test(value)) return null;
    try {
      const url = new URL(value);
      if (url.protocol !== "https:" || !/^\/connect\/?$/.test(url.pathname)
          || url.origin === location.origin || url.username || url.password) return null;
      return url.origin + "/connect";
    } catch { return null; }
  }
  function savedDevices() {
    try {
      const entries = JSON.parse(localStorage.getItem(devicesKey) || "[]");
      return entries.filter(d => d && typeof d.name === "string" && d.name.length <= 40 &&
        d.link && bookmark(d.link) === d.link).slice(0, 24);
    } catch { return []; }
  }
  function writeDevices(entries) {
    try {
      if (entries.length) localStorage.setItem(devicesKey, JSON.stringify(entries));
      else localStorage.removeItem(devicesKey);
      showDevices();
      return true;
    } catch {
      byId("device-message").textContent = "无法保存，请允许网站存储或退出无痕模式。";
      return false;
    }
  }
  function showDevices() {
    const saved = savedDevices();
    for (const container of [byId("device-list"), byId("saved-device-list")]) {
      container.replaceChildren();
      for (const device of saved) {
        const row = document.createElement("div");
        row.className = "device-row";
        const link = document.createElement("a");
        link.href = device.link;
        link.rel = "noreferrer noopener";
        link.textContent = device.name;
        const origin = document.createElement("small");
        origin.textContent = new URL(device.link).host;
        link.append(origin);
        row.append(link);
        if (container.id === "device-list") {
          const remove = document.createElement("button");
          remove.type = "button";
          remove.textContent = "移除";
          remove.setAttribute("aria-label", "移除 " + device.name);
          remove.onclick = () => {
            if (writeDevices(savedDevices().filter(d => d.link !== device.link))) {
              byId("device-message").textContent = "已移除链接。若要撤销配对，请在电脑上管理浏览器。";
            }
          };
          row.append(remove);
        }
        container.append(row);
      }
    }
  }
  byId("save-device").addEventListener("click", () => {
    const name = byId("device-name").value.trim();
    const link = bookmark(byId("device-url").value.trim());
    const message = byId("device-message");
    byId("device-url").value = "";
    if (!name || !link) {
      message.textContent = "请填名称和另一台电脑的 HTTPS 远控链接，结尾为 /connect，不含配对码。";
      return;
    }
    const rest = savedDevices().filter(d => d.link !== link);
    if (rest.length >= 24) { message.textContent = "最多 24 台，请先移除一台。"; return; }
    if (writeDevices([{ name, link }, ...rest])) {
      byId("device-name").value = "";
      byId("add-device").open = false;
      message.textContent = "已保存，点电脑名称即可打开。";
    }
  });
  showDevices();
  window.addEventListener("storage", event => { if (event.key === devicesKey) showDevices(); });

  async function wakeComputer(id) {
    const owner = session;
    if (!owner?.services.wake || !owner.ready) return;
    const target = byId("wake-targets");
    const message = byId("wake-message");
    const list = byId("wake-list");
    target.replaceChildren();
    list.disabled = true;
    message.textContent = "正在请求…";
    try {
      const { code, data } = await post("/wake", owner, id ? { op: "send", id } : { op: "list" });
      if (owner !== session) return;
      if (code === 429) { message.textContent = "请等 5 秒再试"; return; }
      if (code === 204 && id) {
        message.textContent = id + " 的唤醒包已发出，请稍后检查是否上线。";
        return;
      }
      if (code !== 200 || !Array.isArray(data?.targets)) throw new Error();
      for (const name of data.targets) {
        const button = document.createElement("button");
        button.type = "button";
        button.textContent = "唤醒 " + name;
        button.onclick = () => wakeComputer(name);
        target.append(button);
      }
      message.textContent = data.targets.length ? "" : "请先在电脑端 Remote Control → Wake a computer 添加设备。";
    } catch {
      if (owner === session) message.textContent = "操作未确认，请核对电脑的局域网和唤醒设置。";
    } finally { list.disabled = false; }
  }
  byId("wake-list").addEventListener("click", () => wakeComputer());

  byId("details").addEventListener("click", () => {
    if (!session) return;
    interrupt();
    typing.blur();
    linkAddress.hidden = true;
    linkMessage.textContent = "新浏览器仍需配对";
    info.showModal();
    selectTab(tabs[0]);
    countdown();
  });
  byId("close-info").addEventListener("click", () => {
    if (transferTool?.isBusy() && !window.confirm("文件正在传输，关闭面板将取消传输。仍要关闭吗？")) return;
    info.close();
  });
  info.addEventListener("close", () => {
    closeTools();
    clearTimeout(session?.clock);
  });
  byId("copy-link").addEventListener("click", async () => {
    const owner = session;
    if (!owner?.remembered) return;
    // Never copy the incoming QR fragment, a query string or a session token.
    const url = location.origin + "/connect";
    try {
      await navigator.clipboard.writeText(url);
      if (session !== owner || !info.open) return;
      linkAddress.hidden = true;
      linkMessage.textContent = "已复制链接，请在新浏览器中打开。";
    } catch {
      if (session !== owner || !info.open) return;
      linkAddress.value = url;
      linkAddress.hidden = false;
      linkAddress.focus();
      linkAddress.select();
      linkMessage.textContent = "请长按下方链接复制。";
    }
  });

  function ready(value) {
    session.ready = value;
    displayChoice.disabled = !value || !session.layout;
    if (value && session.layout) {
      displayChoice.value = session.monitor ? String(session.layout.monitors.indexOf(session.monitor)) : "all";
    }
    zoom.disabled = focusMode.disabled = !value;
    refreshZoomButtons();
    panToggle.disabled = trackpad.disabled = !value || !session.control;
    padDrag.disabled = panToggle.disabled || panMode;
    aim.hidden = !value || !cursor;
    if (value && cursor) moveAim();
    if (value && panMode) refitZoom();
    for (const button of document.querySelectorAll("#controls button, #tool-row button")) {
      button.disabled = !value || !session.control;
    }
  }

  // Only remembered relay pages touch browser storage. Save a non-exportable
  // signing key, never the invitation, a PIN, the relay key or a session token.
  async function phoneKey(machine, enroll) {
    const db = await new Promise((resolve, reject) => {
      const open = indexedDB.open("jwm-phone-v1", 1);
      open.onupgradeneeded = () => open.result.createObjectStore("machines");
      open.onsuccess = () => resolve(open.result);
      open.onerror = open.onblocked = () => reject(new Error());
    });
    function useStore(value) {
      return new Promise((resolve, reject) => {
        const tx = db.transaction("machines", value ? "readwrite" : "readonly");
        const store = tx.objectStore("machines");
        const request = value ? store.add(value, machine) : store.get(machine);
        tx.oncomplete = () => resolve(request.result);
        tx.onabort = () => reject(tx.error);
      });
    }
    try {
      const saved = await useStore();
      if (saved || !enroll) return saved;
      const keys = await crypto.subtle.generateKey(
        { name: "ECDSA", namedCurve: "P-256" }, false, ["sign", "verify"]);
      const raw = await crypto.subtle.exportKey("raw", keys.publicKey);
      // Commit before consuming the single-use QR. Verify the browser can
      // actually load the key back from its database.
      try {
        await useStore({ key: keys.privateKey, public_key: Array.from(new Uint8Array(raw)) });
      } catch (error) {
        // Two tabs may scan at once. Neither may replace a key the other
        // tab just enrolled on the computer.
        if (error?.name !== "ConstraintError") throw error;
      }
      return await useStore();
    } finally {
      db.close();
    }
  }

  const lockField = byId("lock-input");
  const cancelLock = byId("cancel-lock");
  let lockTicket = null;
  function clearLock() {
    lockTicket = null;
    lockField.value = "";
    lockField.disabled = lockField.hidden = cancelLock.hidden = true;
    document.querySelector('label[for="lock-input"]').hidden = true;
  }

  function lockPage(data, message) {
    pinVisible(false);
    lockTicket = data.lock_keyboard;
    lockField.disabled = lockField.hidden = cancelLock.hidden = false;
    document.querySelector('label[for="lock-input"]').hidden = false;
    byId("pair-title").textContent = data.remembered + " 已锁屏";
    byId("pair-error").textContent = message;
    byId("connect").textContent = "解锁并连接";
    document.querySelector(".privacy").textContent =
      "仅向 JWM 锁屏发送按键。电脑验证通过后才会显示桌面。请先核对连接地址和证书。";
  }

  cancelLock.addEventListener("click", () => savedPage("已取消解锁。"));

  async function sendLockKeys() {
    if (!/^[ -~]{1,128}$/.test(lockField.value)) {
      byId("pair-error").textContent = "请输入 1 至 128 个英文字符、数字、空格或半角符号。";
      return;
    }
    const version = pageVersion;
    const form = byId("pair-form");
    const button = byId("connect");
    const ticket = lockTicket;
    const keys = Array.from(lockField.value, ch => ch.charCodeAt(0));
    clearLock();
    button.disabled = true;
    form.setAttribute("aria-busy", "true");
    byId("pair-title").textContent = "正在等待电脑解锁";
    button.textContent = "正在验证…";
    byId("pair-error").textContent = "";
    // Never queue or retry lock input, even if the response is lost.
    const sent = post("/lock-keys", { token: ticket }, keys);
    keys.fill(0);
    const result = await sent.catch(() => null);
    if (version !== pageVersion) return;
    if (result && result.code !== 200) {
      form.removeAttribute("aria-busy");
      return savedPage(result.code === 429 ? "请稍候再连接。"
        : result.code === 422 ? "电脑键盘布局不支持此输入。"
        : "锁屏状态已变化或验证已过期，请重新连接。");
    }
    await new Promise(resolve => setTimeout(resolve, 5200));
    if (version !== pageVersion) return;
    form.removeAttribute("aria-busy");
    button.disabled = false;
    if (document.hidden) return savedPage("请重新连接以查看解锁结果。");
    await connectDevice(null, true);
  }

  let enrollMachine = null;
  const checkBrowser = byId("check-browser");
  const steps = byId("enroll-steps");
  function pinVisible(show, machine = null) {
    clearLock();
    enrollMachine = machine;
    byId("pair-form").toggleAttribute("data-enroll", !!machine);
    checkBrowser.hidden = steps.hidden = !machine;
    const label = document.querySelector('label[for="pin"]');
    label.textContent = machine ? "输入 8 位浏览器配对码" : "输入电脑上的 8 位配对码";
    byId("pin").hidden = !show;
    label.hidden = !show;
    byId("pin").disabled = !show;
    if (!show) byId("pin").value = "";
  }

  function newBrowser(machine, message = "") {
    forgetInvitation();
    pinVisible(true, machine);
    byId("pair-title").textContent = "添加此浏览器";
    steps.textContent = "电脑端打开 Remote Control\n按 Ctrl+P → Add browser → Show code";
    byId("pair-error").textContent = message;
    byId("connect").textContent = "配对并连接";
    byId("connect").disabled = false;
    document.querySelector(".privacy").textContent = "配对码 2 分钟内有效，请勿分享。\n下次打开同一链接即可连接。";
  }
  checkBrowser.addEventListener("click", () => connectDevice());

  // Keep the scanner's fragment out of browser history and storage. A failed
  // first request can be retried explicitly while this page is still open.
  let invitation, invitationTimer;
  function forgetInvitation() {
    clearTimeout(invitationTimer);
    invitation = null;
  }

  function savedPage(message, name) {
    pinVisible(false);
    byId("pair-title").textContent = name || "连接到电脑";
    byId("pair-error").textContent = message;
    byId("connect").textContent = invitation ? "重试配对" : "重新连接";
    byId("connect").disabled = false;
    document.querySelector(".privacy").textContent = invitation
      ? "请勿刷新此页。二维码有效期为 2 分钟，过期后请在电脑端重新生成。"
      : "请保持电脑上的手机共享开启，用同一浏览器打开此书签。";
  }

  function temporaryPage(message) {
    forgetInvitation();
    pinVisible(true);
    byId("connect").textContent = "临时连接";
    byId("pair-error").textContent = message;
    document.querySelector(".privacy").textContent = "扫描电脑上的二维码可记住此设备。输入配对码仅连接一次。";
  }

  async function connectDevice(browserCode = null, afterUnlock = false) {
    const form = byId("pair-form");
    const button = byId("connect");
    const error = byId("pair-error");
    if (session || button.disabled) return;
    const version = pageVersion;
    const target = enrollMachine;
    button.disabled = true;
    form.setAttribute("aria-busy", "true");
    pinVisible(false);
    button.textContent = "连接中…";
    document.querySelector(".privacy").textContent = "请使用常用浏览器，连接成功后收藏此页。";
    error.textContent = invitation || browserCode ? "正在配对这台电脑…" : "正在检查已保存的配对…";
    let enrolled = false;
    try {
      // Reloading or switching phones can briefly occupy every HTTPS
      // slot. Retry only the unauthenticated challenge, never a proof.
      let challenge;
      for (let remaining = afterUnlock ? 8 : 1; remaining >= 0; remaining--) {
        challenge = await post("/challenge").catch(() => null);
        if (challenge && challenge.code < 500) break;
        if (!remaining || version !== pageVersion) throw new Error();
        await new Promise(resolve => setTimeout(resolve, afterUnlock ? 1100 : 600));
        if (version !== pageVersion) throw new Error();
      }
      const { code, data } = challenge;
      if (version !== pageVersion) return;
      if (code >= 500) throw new Error();
      if (code === 423) return savedPage("电脑正在邀请新设备，请在邀请结束后重新连接。");
      if (code !== 200 || !/^[a-f0-9]{64}$/.test(data?.machine) ||
          !/^jwm-phone-v1:[a-f0-9]{64}:[a-f0-9]{64}$/.test(data.challenge) ||
          !data.challenge.startsWith("jwm-phone-v1:" + data.machine + ":")) {
        forgetInvitation();
        savedPage("此入口未启用持久配对，请检查电脑端的共享方式。");
        return;
      }
      enrolled = data.enrolled;
      if (browserCode && (!enrolled || target !== data.machine || !data.browser_codes)) {
        forgetInvitation();
        return savedPage("电脑入口已变化，请重新检查配对。");
      }
      if (browserCode && !data.adding) {
        return newBrowser(data.machine, "电脑上没有有效的浏览器配对码，请先生成。");
      }
      if (enrolled && !data.adding) forgetInvitation();
      const adding = enrolled && !!invitation;
      if (!enrolled && !invitation) return temporaryPage("");
      let device;
      try {
        device = await phoneKey(data.machine, !enrolled || adding || !!browserCode);
      } catch {
        if (version !== pageVersion) return;
        if (enrolled) {
          savedPage("浏览器无法读取配对，请允许网站存储并退出无痕模式。");
        } else {
          temporaryPage("浏览器无法保存配对。可用配对码临时连接，或换用支持网站存储的浏览器扫码。");
        }
        return;
      }
      if (version !== pageVersion) return;
      if (!device) {
        if (data.browser_codes) return newBrowser(data.machine);
        savedPage("此电脑已与其他浏览器配对。在电脑上打开 Remote Control → Ctrl+P → Add browser，用此浏览器扫描新二维码。");
        return;
      }
      const signature = await crypto.subtle.sign(
        { name: "ECDSA", hash: "SHA-256" }, device.key, new TextEncoder().encode(data.challenge));
      if (version !== pageVersion) return;
      const proof = {
        challenge: data.challenge, public_key: device.public_key,
        signature: Array.from(new Uint8Array(signature)),
      };
      if (!enrolled || adding) {
        if (!invitation) return savedPage("二维码已失效，请扫描电脑上的新二维码。");
        proof.invitation = invitation;
      } else if (browserCode) {
        proof.browser_code = browserCode;
      }
      const result = await post("/pair", null, proof);
      if (version !== pageVersion) return;
      if (result.code === 409) return savedPage("电脑正在共享屏幕，请在其他远控会话结束后重新连接。配对已保留。");
      if (result.code === 423) return savedPage("电脑正在邀请新设备，请在邀请结束后重新连接。");
      if (result.code >= 500) throw new Error();
      forgetInvitation();
      if (result.code === 200 && enrolled && !adding && !browserCode &&
          result.data?.remembered && /^[a-f0-9]{64}$/.test(result.data.lock_keyboard)) {
        return lockPage(result.data, afterUnlock ? "电脑仍处于锁屏状态，请核对密码后重试。" : "");
      }
      if (result.code !== 200 || !result.data?.token || !result.data.remembered) {
        if (browserCode) {
          return newBrowser(data.machine, result.code === 429
            ? "此配对码已停用，请重新生成。"
            : "配对码不正确或已失效，请核对后重试。");
        } else if (enrolled && !adding && data.browser_codes) {
          return newBrowser(data.machine, "此浏览器未获授权，请重新配对。");
        } else if (adding) {
          savedPage("请用尚未配对的浏览器扫描新二维码。已配对的浏览器可以直接打开书签。");
        } else {
          savedPage(enrolled ? "此浏览器未获授权。请在电脑上选择 Ctrl+P → Add browser，扫描新二维码。" : "二维码已失效，请扫描电脑上的新二维码。");
        }
        return;
      }
      connected(result.data, !enrolled || adding || !!browserCode);
    } catch {
      if (version === pageVersion) savedPage("暂时无法连接，请检查网络和电脑端共享状态。");
    } finally {
      button.disabled = false;
      form.removeAttribute("aria-busy");
    }
  }

  function terminalLink(available) {
    const link = byId("open-terminal");
    if (!link) return;
    byId("terminal-link").hidden = !available;
    // The terminal has an independent pairing. Never forward a desktop URL or its invitation.
    if (available) link.setAttribute("href", "/terminal/connect");
    else link.removeAttribute("href");
  }

  function connected(data, showBookmark = false) {
    terminalLink(data.remembered && data.terminal_available === true && location.pathname === "/connect");
    browserLink.hidden = !data.remembered;
    byId("home-install").hidden = !data.remembered || !!standalone();
    byId("connected-name").textContent = data.remembered || "临时连接";
    byId("browser-id").textContent = data.remembered ? "" : "本次连接不会保存配对";
    if (data.remembered) {
      const installStatus = byId("install-status");
      const unavailable = "此浏览器未启用离线重试页。请收藏当前链接，联网后即可打开。";
      installStatus.textContent = unavailable;
      if ("serviceWorker" in navigator && location.pathname === "/connect") {
        navigator.serviceWorker.register("/offline.js", { scope: "/connect", updateViaCache: "none" })
          .then(() => navigator.serviceWorker.ready)
          .then(() => { installStatus.textContent = "离线重试页已就绪，不会缓存桌面画面。"; })
          .catch(() => { installStatus.textContent = unavailable; });
      }
      document.title = data.remembered + " · JWM Remote";
      byId("device-hint").hidden = false;
      const browser = data.browser_id ? " · 浏览器 " + data.browser_id : "";
      byId("device-hint").textContent = "已配对 " + data.remembered + browser + (data.automatic
        ? (data.can_unlock ? "。已开启自动连接，锁屏后可重新连接解锁。" : "。已开启自动连接，电脑锁屏时暂停。")
        : "。收藏此页，下次直接打开即可连接。");
    }
    const owner = session = {
      remembered: data.remembered, automatic: data.automatic, token: data.token, queue: [], failures: 0, generation: 0,
      imageBytes: 0, unchanged: 0, showBookmark,
      layout: monitorLayout(data.layout), monitor: null, shortcuts: data.jwm_shortcuts,
      horizontalScroll: data.horizontal_scroll === true,
      swipes: swipeBindings(data.jwm_shortcuts, data.jwm_swipes),
      textLimit: data.text_limit === 128 ? 128 : 32,
      unicode: data.unicode_input === true,
      inputBatch: data.input_batch === true,
      middleClick: data.middle_click === true,
      monitorVideo: data.monitor_video === true,
      directVideoPause: data.direct_video_pause === true,
      videoCropped: false,
      zoomDetail: data.zoom_detail === true, detailRetry: 0,
      cursorlessReading: data.cursorless_reading === true, readingFrame: false,
      video: data.video === "avc1.42C02A" && typeof VideoDecoder !== "undefined" &&
        typeof EncodedVideoChunk !== "undefined" && typeof ReadableStream !== "undefined" && data.video,
      onVideoFrame: refreshPreviews,
      onDirectClose: () => { if (session === owner) byId("route").textContent = owner.baseRoute; },
      videoRetry: 0, videoFailures: 0, directRetry: 0, baseRoute: data.relayed ? "公网中继" : "直连",
      services: data.allow_input ? data.services || {} : {}, browserId: data.browser_id,
      idleSeconds: Number(data.idle_seconds) || 90, failedSince: 0,
      until: Date.now() + data.session_seconds * 1000,
    };
    byId("route").textContent = session.baseRoute;
    byId("idle-hint").textContent = `${data.idle_seconds} 秒未收到手机请求将自动断开。`;
    saveData.checked = false;
    live.checked = !!session.video;
    live.disabled = false;
    sound.closest("label").hidden = !session.services.audio;
    byId("wake-tools").hidden = !session.services.wake;
    byId("wake-message").textContent = "";
    byId("wake-targets").replaceChildren();
    stopSound(session);
    live.closest("label").hidden = byId("video-stats").hidden =
      byId("video-bandwidth").hidden = !session.video;
    updateDisplays();
    permissions(data.allow_input === true);
    ready(false);
    byId("pair").hidden = true;
    byId("remote").hidden = false;
    if (!history.state?.jwmPhone) {
      try { history.pushState({ jwmPhone: true }, "", location.pathname); } catch {}
    }
    acquireWakeLock();
    state("connecting", "正在连接");
    poll(session);
  }

  document.body.dataset.state = "pairing";
  // Match the desktop's grouped digits without truncating the last digit
  // when the input's eight-character limit is applied to a paste.
  byId("pin").addEventListener("paste", event => {
    const text = event.clipboardData?.getData("text/plain");
    if (text == null) return;
    event.preventDefault();
    const digits = text.trim().replace(/^(\d{4})[ \u00a0\u202f](\d{4})$/, "$1$2");
    if (/^[0-9]{8}$/.test(digits)) {
      byId("pin").value = digits;
      byId("pair-error").textContent = "";
    } else {
      byId("pin").value = "";
      byId("pair-error").textContent = "请只粘贴 8 位配对码";
    }
  });
  byId("pair-form").addEventListener("submit", async event => {
    event.preventDefault();
    const button = byId("connect");
    const pin = byId("pin");
    const error = byId("pair-error");
    if (session || button.disabled) return;
    if (lockTicket) return sendLockKeys();
    if (pin.hidden) return connectDevice();
    if (!/^[0-9]{8}$/.test(pin.value)) {
      error.textContent = "请输入完整的 8 位配对码";
      pin.focus();
      return;
    }
    if (enrollMachine) {
      pin.blur();
      return connectDevice(pin.value);
    }
    button.disabled = true;
    byId("pair-form").setAttribute("aria-busy", "true");
    error.textContent = "正在配对…";
    pin.blur();
    const request = post("/pair", null, { pin: pin.value });
    const version = pageVersion;
    pin.value = "";
    try {
      const { code, data } = await request;
      if (version !== pageVersion) return;
      if (code === 429 || code === 409) {
        return finished(code === 429 ? "尝试次数过多，请在电脑上重新开启连接" : "已有设备连接，请在电脑上开启新会话");
      }
      if (code !== 200 || !data?.token) {
        error.textContent = code === 401 ? "配对码不正确或已过期，请核对电脑上的配对码" : "无法配对，请检查电脑端服务";
        button.disabled = false;
        return;
      }
      connected(data);
    } catch {
      button.disabled = false;
      error.textContent = "连接失败，请检查网络和电脑端服务";
    } finally {
      byId("pair-form").removeAttribute("aria-busy");
    }
  });

  async function display(owner, blob, current, detail) {
    const image = new Image();
    const url = URL.createObjectURL(blob);
    try {
      image.src = url;
      await image.decode();
      if (!current()) return;
      const resized = owner.width !== image.width || owner.height !== image.height;
      // Only a negotiated rendition change is allowed to resize the JPEG
      // during a gesture. Source geometry remains guarded on the host.
      const qualityChange = owner.url && owner.zoomDetail && owner.detail !== detail;
      if (owner.url && resized && !qualityChange) {
        if (owner.layout) return switchDisplay(null, true);
        interrupt();
      }
      screen.src = url;
      video.hidden = true;
      if (owner.url) URL.revokeObjectURL(owner.url);
      owner.url = url;
      owner.detail = detail;
      byId("detail-quality").hidden = !detail;
      byId("resolution").textContent = `${image.width} × ${image.height}`;
      if (resized) {
        owner.width = image.width;
        owner.height = image.height;
        if (!qualityChange) {
          owner.lastTarget = null;
          fitSurface();
          refitZoom();
        }
      }
    } finally {
      if (owner.url !== url) URL.revokeObjectURL(url);
    }
  }

  // Count transfer and decode time toward the active period. Leave room
  // for input on busy links and respect the host's 75 ms capture interval.
  const activeDelay = 110;
  const activeWait = owner => Math.max(20, activeDelay - (performance.now() - owner.frameStart));
  function schedule(owner, delay) {
    clearTimeout(owner.timer);
    owner.due = performance.now() + delay;
    owner.timer = setTimeout(() => poll(owner), delay);
  }

  function wake(owner) {
    if (!owner.ready || document.hidden) return;
    if (owner.streaming && !wantsVideo(owner)) {
      owner.streaming = false;
      owner.keepDirectOnAbort = owner.directVideoPause && !!owner.direct?.isOpen();
      owner.frameRequest?.abort();
    }
    owner.unchanged = 0;
    const delay = activeWait(owner);
    if (!saveData.checked && !owner.polling && owner.due > performance.now() + delay) {
      schedule(owner, delay);
    }
  }

  function wantsVideo(owner) {
    // A JPEG request updates the host's cursor preference before video
    // resumes. Keep the last frame on screen throughout the transition.
    return owner.video && owner.ready && !owner.detail && !wantsDetail(owner)
      && owner.readingFrame === (owner.cursorlessReading && !!reading)
      && (!owner.monitor || owner.monitorVideo) && requestedZoom() === 1 && live.checked && !saveData.checked
      && performance.now() >= owner.videoRetry;
  }

  function changeQuality() {
    if (!session) return;
    live.disabled = saveData.checked;
    session.detailRetry = session.videoRetry = session.videoFailures = 0;
    wake(session);
    if (!session.polling) schedule(session, 0);
  }
  live.addEventListener("change", changeQuality);
  saveData.addEventListener("change", changeQuality);

  // Start only after a normal authorized JPEG. When leaving video force a
  // fresh JPEG even if its revision matches the last pre-video picture.
  async function stream(owner, current) {
    const controller = new AbortController();
    owner.frameRequest = controller;
    owner.streaming = true;
    owner.keepDirectOnAbort = false;
    owner.directFailed = false;
    owner.frameId = null;
    try {
      const { play } = await import("/media.js");
      if (!current() || controller.signal.aborted) return;
      const code = await play(owner, video, controller, current, data => post("/feedback", owner, data));
      if (!current()) return;
      if (code === 415) {
        owner.video = false;
        live.checked = false;
        live.closest("label").hidden = byId("video-stats").hidden = byId("video-bandwidth").hidden = true;
        return;
      }
      if (code === 400 && owner.monitor) {
        owner.monitorVideo = false;
        owner.detailRetry = 0;
        return;
      }
      if (code === 401) return expired();
      if (code === 409 && owner.layout) return switchDisplay(null, true);
      if (code === 423) return recover();
      throw new Error("video unavailable");
    } catch {
      if (current() && owner.streaming && wantsVideo(owner)) {
        const now = performance.now();
        if (owner.directFailed) {
          owner.directRetry = now + 60000;
          owner.videoRetry = 0;
        } else {
          // A transient busy worker or a lost initial request shouldn't
          // cost a whole interaction. Space out repeated failures on JPEG.
          if (!video.hidden && now - owner.frameStart >= 5000) owner.videoFailures = 0;
          owner.videoRetry = now + [900, 2000, 5000, 15000][Math.min(3, owner.videoFailures++)];
        }
        // Stop sending input until a fresh frame confirms the connection.
        if (!video.hidden) recover();
      }
    } finally {
      owner.streaming = false;
      owner.keepDirectOnAbort = false;
      owner.videoCropped = false;
      delete video.dataset.target;
      delete video.dataset.fps;
      if (session === owner && !owner.directInput) byId("route").textContent = owner.baseRoute;
      owner.stats = owner.frameRequest = null;
    }
  }

  // Only one frame request or decode at a time. Never replay input on reconnect.
  async function poll(owner) {
    if (owner.polling || document.hidden || session !== owner) return;
    owner.polling = true;
    retry.disabled = true;
    const generation = owner.generation;
    const current = () => session === owner && generation === owner.generation && !document.hidden;
    let backoff;
    const detail = wantsDetail(owner);
    try {
      const start = owner.frameStart = performance.now();
      if (wantsVideo(owner)) {
        await stream(owner, current);
        backoff = 0;
        return;
      }
      const readingFrame = owner.cursorlessReading && !!reading;
      const { code, data, frameId } = await post("/frame", owner, undefined, detail);
      if (!current()) return;
      if (code === 401) return expired();
      if (code === 423) {
        if (owner.ready) pause();
        state("retrying", "配对中");
        recovery.hidden = false;
        byId("recovery-message").textContent = "电脑正在添加浏览器，配对结束后自动恢复";
        owner.failures = 0;
        backoff = 800;
        return;
      }
      if (code === 409 && owner.layout) return switchDisplay(null, true);
      owner.requestMs = Math.round(performance.now() - start);
      if (code === 200) {
        owner.imageBytes += data.size;
        await display(owner, data, current, detail);
      } else if (code !== 204) throw new Error();
      if (!current()) return;
      owner.readingFrame = readingFrame;
      if (code === 200) owner.frameId = frameId;
      owner.unchanged = code === 204 && owner.ready && owner.frameId ? owner.unchanged + 1 : 0;
      owner.failures = 0;
      owner.failedSince = 0;
      // A 204 cannot tell us whether a frame was lost. Wait for a new image
      // before allowing gestures against a previously interrupted desktop.
      if (!owner.ready && code === 200) {
        ready(true);
        recovery.hidden = true;
        state("connected", "已连接");
        if (owner.draft) {
          notice(owner.draft.pending || owner.draft.uncertain
            ? "请先核对电脑画面，未自动重发 · 点草稿继续"
            : "已保留整行文字，点草稿继续");
        } else if (owner.viewMessage) {
          notice(owner.viewMessage);
        } else if (owner.uncertain) {
          notice("请核对上次操作，未自动重发");
        }
        owner.uncertain = false;
        owner.viewMessage = null;
        if (owner.showBookmark && !owner.bookmarkTimer) {
          byId("bookmark-hint").hidden = false;
          owner.bookmarkTimer = setTimeout(() => { byId("bookmark-hint").hidden = true; }, 3500);
        }
      } else if (!owner.ready && !recovery.hidden) {
        byId("recovery-message").textContent = "网络已恢复，正在等待最新画面";
      } else {
        updateQuality(owner);
      }
    } catch {
      if (!current()) return;
      // If a large transfer fails, retry at the ordinary size. Keep the
      // zoom and the usual fresh-frame requirement before resuming input.
      if (detail) owner.detailRetry = performance.now() + 30000;
      owner.failedSince ||= performance.now();
      owner.failures++;
      const retryWindow = Math.max(90000, (owner.idleSeconds || 90) * 1000);
      if (owner.failures >= 12 && performance.now() - owner.failedSince >= retryWindow) {
        return end("连接已中断，请检查电脑端服务", true);
      }
      recover();
      backoff = Math.min(4000, 400 * owner.failures);
    } finally {
      owner.polling = false;
      if (session === owner) retry.disabled = false;
      const delay = saveData.checked ? 500 : owner.unchanged >= 10 ? 350 : activeWait(owner);
      if (session === owner && !document.hidden) schedule(owner, backoff ?? delay);
    }
  }

  function retryNow() {
    if (!session || recovery.hidden || session.polling || document.hidden) return;
    session.failures = Math.min(session.failures, 1);
    clearTimeout(session.timer);
    poll(session);
  }
  retry.addEventListener("click", retryNow);
  window.addEventListener("online", retryNow);
  window.addEventListener("offline", () => {
    if (session && !document.hidden) recover();
  });

  const canControl = () => session?.ready && session.control && !document.hidden && !info.open;
  // Match Rust char boundaries, including supplementary Han characters.
  const textLength = text => Array.from(text).length;
  const cost = action => action.type === "text" ? textLength(action.text) : 1;

  const maxScroll = 5; // Host limit per input batch.
  const maxBatchEvents = 16;
  const maxBatchBytes = 960; // Safe margin below 1024-byte MAX_BODY.
  // Coalesce adjacent motion, wheel ticks or text behind an in-flight
  // request. Never delay the first input or merge across a shortcut.
  function send(action) {
    if (!canControl()) return;
    // Reading keeps the wheel live, but never activates a link, starts a
    // drag, types into the host, or changes the current JWM workspace.
    if (reading && action.type !== "scroll" && action.type !== "release") return;
    // Keep a confirmed IME candidate ahead of the next key or pointer action.
    finishComposition();
    const queue = session.queue;
    const clickTarget = ["tap", "double", "right", "middle"].includes(action.type) ? action : null;
    if (session.monitor && action.x != null) {
      // The host continues to receive normalized points on the same
      // authorized root. Include both edges of the selected monitor.
      const { x, y, width, height } = session.monitor;
      action = {
        ...action,
        x: (x + action.x * (width - 1)) / (session.layout.width - 1),
        y: (y + action.y * (height - 1)) / (session.layout.height - 1),
      };
    }
    // The host injects the destination before every click and drag end.
    // Fold only the immediately preceding unsent move to that exact point
    // into the same request. Compare after mapping both points to the root.
    const previous = queue.at(-1);
    if (previous?.type === "move") {
      const samePoint = previous.x === action.x && previous.y === action.y;
      if (action.type === "move" || (samePoint && (clickTarget || action.type === "up"))) queue.pop();
    }
    if (action.type === "scroll" && previous?.type === "scroll" &&
        previous.x === action.x && previous.y === action.y) {
      const axis = action.dx ? "dx" : "dy";
      if (previous[axis] * action[axis] > 0) {
        const total = previous[axis] + action[axis];
        previous[axis] = Math.max(-maxScroll, Math.min(maxScroll, total));
        if (previous[axis] === total) return true;
        action[axis] = total - previous[axis];
      }
    }
    // Reserve room for one complete paste. Keep the action backlog bounded
    // separately so a slow link cannot collect hundreds of special keys.
    const tail = queue.at(-1);
    const merge = action.type === "text" && action !== pendingLine && tail?.type === "text" && tail !== pendingLine &&
      cost(tail) + cost(action) <= session.textLimit;
    if ((!merge && queue.length >= 48) ||
        queue.reduce((sum, item) => sum + cost(item), cost(action)) > session.textLimit + 48) {
      if (action.type !== "text" && action.type !== "key") interrupt();
      notice("输入过快，请稍后再试");
      return;
    }
    if (merge) {
      tail.text += action.text;
      return true;
    }
    if (clickTarget) showTarget(clickTarget);
    queue.push(action);
    if (!inputWait.hidden) showInputWait(session);
    drain(session);
    return true;
  }

  function showInputWait(owner) {
    const waiting = owner.queue.length;
    inputWait.textContent = waiting ? "输入发送中 · 待发 " + waiting + " 项" : "输入发送中…";
    inputWait.hidden = false;
  }

  async function drain(owner) {
    if (owner.sending) return;
    owner.sending = true;
    const canBatch = item => item && item.type !== "text" && item.type !== "jwm"
      && item.type !== "batch" && item.type !== "release"
      && item !== pendingLine && item !== owner.draft?.pending;
    while (session === owner && owner.queue.length) {
      const action = owner.queue.shift();
      const generation = owner.generation;
      const events = [action];
      if (owner.inputBatch && canBatch(action) && owner.queue.length && canBatch(owner.queue[0])) {
        let bytes = 27 + byteLength(JSON.stringify(action));
        while (events.length < maxBatchEvents && owner.queue.length && canBatch(owner.queue[0])) {
          const next = owner.queue[0];
          const nextBytes = 1 + byteLength(JSON.stringify(next));
          if (bytes + nextBytes > maxBatchBytes) break;
          events.push(owner.queue.shift());
          bytes += nextBytes;
        }
      }
      const payload = events.length > 1 ? { type: "batch", events } : action;
      if (events.some(item => item.type === "down")) owner.held = true;
      if (payload.type === "release") {
        // Blur, visibility loss and pointer cancellation can arrive in the
        // same turn. Keep a pending release but never queue a second one
        // behind a release that is already on the wire.
        if (!owner.held) continue;
        owner.held = false;
      }
      // Avoid flashing on ordinary taps or a stream of pointer motion.
      // Never display the contents of the queue, even for text.
      let delay;
      if (!inputWait.hidden) showInputWait(owner);
      else if (payload.type !== "move" && payload.type !== "release") {
        delay = setTimeout(() => {
          if (owner === session && owner.generation === generation && owner.ready) showInputWait(owner);
        }, 450);
      }
      const local = owner.directInput;
      const request = local ? local(payload) : post("/input", owner, payload);
      const { code } = await request.catch(() => ({ code: 0 }));
      clearTimeout(delay);
      if (session !== owner) return;
      if (code === 401) return expired();
      // Only a matching request can resolve a line interrupted by a pause.
      // The user may already have reopened it while the reply was in flight.
      if (payload === pendingLine) finishLine(payload, code);
      else if (payload === owner.draft?.pending) {
        if (code === 204 && owner.draft.text === payload.text) setDraft(null);
        else {
          owner.draft.pending = null;
          owner.draft.uncertain = !code || code >= 500;
        }
      }
      if (code === 204) {
        for (const item of events) {
          if (item.type === "down") owner.held = true;
          else if (item.type === "up" || item.type === "release") owner.held = false;
        }
      }
      if (code === 403) {
        interrupt();
        permissions(false);
        notice("仅查看");
      } else if (generation !== owner.generation) {
        // A release from the interrupted gesture can still be queued.
        continue;
      } else if (code === 423 || code === 429) {
        interrupt();
        notice(code === 423 ? "正在添加浏览器" : "其他浏览器正在拖动，请稍候");
      } else if (code === 409 && owner.layout) {
        switchDisplay(null, true);
      } else if (code === 204) {
        if (payload.type !== "release") wake(owner);
      } else if (!code || code === 410 || code >= 500) {
        if (local) owner.directRetry = performance.now() + 60000;
        recover();
      } else {
        if (payload.type === "batch" && code === 400) owner.inputBatch = false;
        interrupt();
        if (!controls.hasAttribute("data-line")) {
          const isJwm = events.some(item => item.type === "jwm");
          notice(isJwm ? "JWM 当前无法执行此操作"
            : payload.type === "text" && code === 422 ? "请核对电脑输入，松开修饰键或分段输入"
            : code === 422 ? "暂不支持此操作" : "输入未送达");
        }
      }
    }
    owner.sending = false;
    inputWait.hidden = true;
  }

  const fingers = new Map();
  const swipePreview = byId("swipe-preview");
  let gesture;
  let padTap = null;
  let inertia = null;
  function stopInertia() {
    clearTimeout(inertia?.timer);
    inertia = null;
  }
  function hideHoldRing() {
    clearTimeout(gesture?.holdRingTimer);
    if (gesture) gesture.holdRingTimer = null;
    holdRing.hidden = true;
  }
  function showHoldRing(target) {
    hideHoldRing();
    if (!target || reading) return;
    const g = gesture;
    g.holdRingTimer = setTimeout(() => {
      if (gesture !== g || !session?.ready || reading) return;
      const image = imageBounds();
      const view = stage.getBoundingClientRect();
      holdRing.style.left = image.left - view.left + target.x * image.width + "px";
      holdRing.style.top = image.top - view.top + target.y * image.height + "px";
      holdRing.hidden = false;
    }, 120);
  }
  function resetGesture() {
    const wasZoomPan = gesture?.mode === "zoompan";
    finishLocate();
    hideLoupe();
    hideHoldRing();
    mapDrag = null;
    swipePreview.hidden = true;
    if (dragArmed) armDrag(false);
    clearTimeout(gesture?.hold);
    clearTimeout(gesture?.settle);
    if (gesture?.frame != null) cancelAnimationFrame(gesture.frame);
    fingers.clear();
    gesture = null;
    if (wasZoomPan && !panMode) clearOverview();
  }

  function interrupt() {
    padTap = null;
    stopInertia();
    stopRepeat();
    resetGesture();
    // A live candidate waiting for the blur check is still unsent input.
    if (finishing?.text) cancelComposition();
    if (!session) return;
    if (pendingLine && session.queue.includes(pendingLine)) finishLine(pendingLine, 0);
    if (session.draft?.pending && session.queue.includes(session.draft.pending)) {
      session.draft.pending = null;
    }
    session.queue.length = 0;
    if (!inputWait.hidden) showInputWait(session);
    if (session.held) {
      session.queue.push({ type: "release" });
      drain(session);
    }
  }

  function clearPictures(owner) {
    clearOverview();
    hideLoupe();
    video.hidden = true;
    video.width = video.height = 0;
    screen.removeAttribute("src");
    if (owner.url) URL.revokeObjectURL(owner.url);
    owner.url = owner.frameId = null;
  }

  function pause() {
    releaseWakeLock();
    stopInertia();
    stopSound(session);
    cancelQuickPaste(session);
    closeDirect(session);
    if (info.open) info.close();
    if (session.sending) session.uncertain = true;
    ready(false);
    saveInterruptedLine();
    setFocusMode(false);
    mark.hidden = true;
    hideHoldRing();
    session.generation++;
    session.unchanged = 0;
    session.frameRequest?.abort();
    clearPictures(session);
    interrupt();
    typing.blur();
  }

  function recover() {
    pause();
    state("retrying", "正在重连");
    recovery.hidden = false;
    byId("recovery-message").textContent = session.uncertain
      ? "上次操作结果未知，正在重新获取画面…"
      : "画面已暂停，正在自动重连…";
    if (!session.polling && !document.hidden) schedule(session, 400);
  }

  // Only an authenticated whole-desktop share can offer monitor crops.
  // The host owns their names, positions and dimensions. No source selector
  // or rectangle ever travels back over the network.
  function monitorLayout(layout) {
    const extent = n => Number.isInteger(n) && n > 1 && n <= 65535;
    if (layout?.schema_version !== 1 || !extent(layout.width) || !extent(layout.height) || !Array.isArray(layout.monitors)
        || layout.monitors.length < 2 || layout.monitors.length > 16) return null;
    const monitors = [];
    for (const monitor of layout.monitors) {
      if (!Array.isArray(monitor?.origin) || !Array.isArray(monitor.size)
          || typeof monitor.name !== "string" || !monitor.name) return null;
      const [x, y] = monitor.origin, [width, height] = monitor.size;
      if (!Number.isInteger(x) || !Number.isInteger(y) || x < 0 || y < 0 ||
          !extent(width) || !extent(height) || x + width > layout.width || y + height > layout.height) return null;
      monitors.push({ x, y, width, height, name: monitor.name, primary: monitor.primary });
    }
    return { width: layout.width, height: layout.height, monitors };
  }

  function updateDisplays() {
    const layout = session?.layout;
    remote.toggleAttribute("data-layout", !!layout);
    displayChoice.replaceChildren();
    byId("display-picker").hidden = byId("display-hint").hidden = !layout;
    byId("display-caption").textContent = "切屏";
    byId("display-hint").textContent = "";
    if (layout) {
      displayChoice.add(new Option("全部屏幕", "all"));
      layout.monitors.forEach(({ name, width, height, primary }, index) => {
        const label = `${index + 1} · ${name}  (${width} × ${height})` + (primary ? " · 主屏" : "");
        displayChoice.add(new Option(label, String(index)));
      });
      updateDisplayHint();
    }
    fitDisplay();
  }

  function updateDisplayHint() {
    if (!session?.layout) return;
    const hint = session.monitor ? "正在查看 " + session.monitor.name + "。" : "";
    byId("display-hint").textContent = hint + "切屏后仍共享全部屏幕。" +
      (session.control ? "键盘输入跟随电脑焦点。" : "");
  }

  function fitDisplay() {
    const selected = session?.monitor;
    viewport.toggleAttribute("data-crop", !!selected);
    if (!selected) {
      viewport.style.width = viewport.style.height = factor === 1 ? "" : factor * 100 + "%";
      screen.style.width = screen.style.height = screen.style.left = screen.style.top = "";
      return;
    }
    const { x, y, width, height } = selected;
    const view = stage.getBoundingClientRect();
    const scale = factor * Math.min(view.width / width, view.height / height);
    viewport.style.width = width * scale + "px";
    viewport.style.height = height * scale + "px";
    screen.style.width = session.layout.width / width * 100 + "%";
    screen.style.height = session.layout.height / height * 100 + "%";
    screen.style.left = -x / width * 100 + "%";
    screen.style.top = -y / height * 100 + "%";
  }

  function switchDisplay(next, changed = false) {
    const pad = !!cursor;
    pause();
    session.monitor = next;
    session.lastTarget = null;
    session.frameId = null;
    if (changed) {
      session.layout = null;
      updateDisplays();
      session.viewMessage = "屏幕布局已变，已返回全部屏幕。重连可更新列表";
    } else {
      const monitors = session.layout.monitors;
      byId("display-caption").textContent = next ? `${monitors.indexOf(next) + 1}/${monitors.length}` : "切屏";
      updateDisplayHint();
      session.viewMessage = next ? "正在查看 " + next.name : "正在查看全部屏幕";
      fitDisplay();
    }
    setZoom(1);
    if (pad) setTrackpad(true);
    recovery.hidden = true;
    state("connecting", "正在切屏");
    clearTimeout(session.timer);
    poll(session);
  }
  displayChoice.addEventListener("change", () => {
    if (!session?.layout || !session.ready || document.hidden) return;
    const selected = session.layout.monitors[displayChoice.value] || null;
    if (selected !== session.monitor) switchDisplay(selected);
  });

  const readingButton = byId("reading");
  let reading = null;
  let hideTools;
  function readingTools(visible) {
    if (!reading) return;
    clearTimeout(hideTools);
    remote.toggleAttribute("data-quiet", !visible);
    if (!visible) remote.removeAttribute("data-read-intro");
    surface.setAttribute("aria-expanded", String(visible));
    surface.setAttribute("aria-label", visible ? "收起阅读工具" : "显示阅读工具");
    if (visible) hideTools = setTimeout(() => {
      if (!toolbar.querySelector(":focus-visible")) readingTools(false);
    }, 2600);
  }
  toolbar.addEventListener("pointerdown", () => clearTimeout(hideTools));
  for (const event of ["pointerup", "pointercancel"]) {
    toolbar.addEventListener(event, () => readingTools(true));
  }
  toolbar.addEventListener("focusout", () => {
    if (!remote.hasAttribute("data-quiet")) readingTools(true);
  });
  function toggleReadingTools() {
    readingTools(remote.hasAttribute("data-quiet"));
  }
  surface.addEventListener("click", event => {
    if (reading && event.detail === 0) toggleReadingTools();
  });

  function updateFocusLabel() {
    focusMode.title = reading ? "退出全屏阅读" : remote.hasAttribute("data-focus") ? "退出全屏操作"
      : session?.control ? "全屏操作" : "全屏阅读";
    focusMode.querySelector("span").textContent = reading ? "退出" : "阅读";
    focusMode.setAttribute("aria-label", focusMode.title);
  }
  function setFocusMode(enabled, readOnly = false) {
    finishLocate();
    if (gesture || dragArmed) interrupt();
    typing.blur();
    remote.toggleAttribute("data-focus", enabled);
    remote.toggleAttribute("data-reading", enabled && readOnly);
    remote.toggleAttribute("data-read-intro", enabled && readOnly);
    if (enabled && readOnly) {
      reading = { cursor, panMode };
      byId("notice").hidden = true;
      setTrackpad(false);
      surface.setAttribute("role", "button");
      surface.tabIndex = 0;
      readingTools(true);
    } else if (reading) {
      const previous = reading;
      reading = null;
      clearTimeout(hideTools);
      remote.removeAttribute("data-quiet");
      for (const attr of ["role", "tabindex", "aria-expanded", "aria-label"]) surface.removeAttribute(attr);
      if (previous.cursor && session?.control) setTrackpad(true, previous.cursor);
      else setPanMode(previous.panMode);
      if (previous.restoreFocus && canControl()) readingButton.focus({ preventScroll: true });
    }
    if (!enabled && document.fullscreenElement === remote) document.exitFullscreen().catch(() => {});
    if (session?.cursorlessReading && session.ready && session.readingFrame !== !!reading) wake(session);
    fitSurface();
    updateFocusLabel();
    mark.hidden = true;
  }
  function toggleFullscreen(readOnly) {
    if (!session?.ready) return;
    const enter = !remote.hasAttribute("data-focus");
    setFocusMode(enter, readOnly);
    // Hide the controls even on phones without the element fullscreen API.
    if (enter && document.fullscreenEnabled && !standalone()) {
      // Locking or disconnecting may have closed focus mode before the
      // browser finished entering fullscreen. Keep the reconnect form visible.
      remote.requestFullscreen({ navigationUI: "hide" }).then(() => {
        if (!remote.hasAttribute("data-focus") && document.fullscreenElement === remote) {
          return document.exitFullscreen();
        }
      }).catch(() => {});
    }
  }
  readingButton.addEventListener("click", event => {
    toggleFullscreen(true);
    // The dock is now hidden. Give keyboard and assistive actions a
    // visible focus destination and a way back without pinning touch UI.
    if (reading && event.detail === 0) {
      reading.restoreFocus = true;
      focusMode.focus({ preventScroll: true });
    }
  });
  focusMode.addEventListener("click", () => toggleFullscreen(!session?.control));
  document.addEventListener("fullscreenchange", () => {
    if (!document.fullscreenElement && remote.hasAttribute("data-focus")) setFocusMode(false);
    if (session) fitSurface();
  });
  window.addEventListener("keydown", event => {
    if (event.key === "Escape" && locating) {
      event.preventDefault();
      finishLocate();
    } else if (event.key === "Escape" && remote.hasAttribute("data-focus")) setFocusMode(false);
    else if (reading && event.key === "Tab") readingTools(true);
    else if (reading && event.target === surface && (event.key === "Enter" || event.key === " ")) {
      event.preventDefault();
      if (!event.repeat) toggleReadingTools();
    }
  });

  // Clamp against the visible JPEG, not its letterbox. The image and the
  // hit-test surface share one transform, including fractional magnification.
  let factor = 1;
  let panX = 0, panY = 0;
  let viewCenter = null;
  let resizeCenter = null;
  let fillCenter = null;
  let keyboardView = null;
  // The keyboard may reduce the fit scale. Keeping text the same physical
  // size is local and should not tear down video or request a new rendition.
  function requestedZoom() { return keyboardView?.factor ?? factor; }
  function setZoom(next, { x = 0, y = 0, anchor, refit = false } = {}) {
    const wasFit = requestedZoom() === 1;
    const enabled = next > 1;
    if (enabled) {
      const { width, height } = stage.getBoundingClientRect();
      const area = session.monitor || session;
      const scale = next * Math.min(width / area.width, height / area.height);
      if (!scale) return;
      if (anchor) {
        x = (.5 - anchor.x) * area.width * scale;
        y = (.5 - anchor.y) * area.height * scale;
      }
      const maxX = Math.max(0, (area.width * scale - width) / 2);
      const maxY = Math.max(0, (area.height * scale - height) / 2);
      panX = Math.max(-maxX, Math.min(maxX, x));
      panY = Math.max(-maxY, Math.min(maxY, y));
      viewCenter = { x: .5 - panX / (area.width * scale), y: .5 - panY / (area.height * scale) };
      // Remember the reader's column and row independently. During a
      // rotation either axis may fit in full and temporarily recenter.
      if (fillCenter && !refit) {
        if (maxX > .01) fillCenter.x = viewCenter.x;
        if (maxY > .01) fillCenter.y = viewCenter.y;
      }
      viewport.style.transform = `translate(${panX}px, ${panY}px)`;
    } else {
      panX = panY = 0;
      viewCenter = null;
      if (!refit) fillCenter = null;
      viewport.style.transform = "";
    }
    const toggle = enabled !== (factor > 1);
    if (toggle) {
      document.body.toggleAttribute("data-zoomed", enabled);
      zoom.setAttribute("aria-pressed", String(enabled));
      zoom.title = enabled ? "还原画面" : "放大至 250%";
    }
    if (Math.round(next * 100) !== Math.round(factor * 100)) {
      const percent = `${Math.round(next * 100)}%`;
      magnification.textContent = percent;
      zoom.setAttribute("aria-label", percent + "，" + zoom.title);
    }
    const changed = next !== factor;
    factor = next;
    if (changed) padTap = null;
    if (!refit) {
      // Remember the user's choice, not a center temporarily clamped by a
      // narrow keyboard, a shortcut palette or an intermediate rotation.
      resizeCenter = viewCenter;
      keyboardView = null;
    }
    if (changed) refreshZoomButtons();
    if (toggle) setPanMode(false);
    // Lay out the image at its final size. A scaled compositor layer can
    // keep the original low-resolution raster even after a sharper decode.
    if (changed) {
      fitDisplay();
      fitScrollArea();
    }
    if (cursor) moveAim();
    if (panMode && session?.ready) updateOverview();
    if (wasFit !== (requestedZoom() === 1) && session && (!session.monitor || session.monitorVideo)
        && (session.zoomDetail || session.streaming || (session.video && live.checked))) {
      wake(session);
    }
  }

  // Keep the focus in monitor coordinates when a rotation or the keyboard
  // changes the number of CSS pixels available for the desktop.
  function refitZoom() {
    if (fillCenter) setZoom(coverScale(), { anchor: cursor || fillCenter, refit: true });
    else if (keyboardView) {
      const { width, height } = stage.getBoundingClientRect();
      const area = session.monitor || session;
      const fitWidth = Math.min(width, height * area.width / area.height);
      if (!fitWidth) return;
      const smaller = keyboardView.width > fitWidth * keyboardView.factor + 1;
      const next = smaller ? Math.min(5, keyboardView.width / fitWidth) : keyboardView.factor;
      setZoom(next, { anchor: cursor || (smaller ? keyboardView.target : resizeCenter), refit: true });
    } else if (factor > 1) setZoom(factor, { anchor: cursor || resizeCenter || viewCenter, refit: true });
    else if (cursor) moveAim();
  }

  function coverScale() {
    const area = session?.monitor || session;
    const { width, height } = stage.getBoundingClientRect();
    if (!area?.width || !width || !height) return factor;
    const ratio = (width / height) / (area.width / area.height);
    const scale = Math.max(ratio, 1 / ratio);
    return scale < 1.005 ? 1 : Math.min(5, scale);
  }

  function refreshZoomButtons() {
    zoomIn.disabled = !session?.ready || factor >= 5;
    zoomOut.disabled = !session?.ready || factor === 1;
    zoomFill.disabled = !session?.ready || Math.abs(factor - coverScale()) < .005;
    zoomFill.hidden = factor > 1 && session?.control;
  }

  function zoomTo(next, fill = false) {
    if (!session?.ready || !session.url) return;
    if (gesture || dragArmed) interrupt();
    const target = session.lastTarget;
    const recent = target && performance.now() - target.time < 8000;
    const fromFit = factor === 1;
    const anchor = cursor || viewCenter || (recent && !reading && target);
    fillCenter = fill ? { x: anchor?.x ?? .5, y: anchor?.y ?? .5 } : null;
    setZoom(next < 1.005 ? 1 : Math.min(5, next), { anchor });
    if (factor === 1) byId("notice").hidden = true;
    else if (fromFit && !reading) notice(cursor ? "双指滚动，准星靠边可平移" : session.control ? "单指滚动内容 · 点「平移」移动视窗" : "单指平移");
  }
  zoom.addEventListener("click", event => {
    if (event.detail && suppressZoomTap) return;
    zoomTo(factor > 1 ? 1 : 2.5);
  });
  zoomIn.addEventListener("click", () => zoomTo(factor + .5));
  zoomOut.addEventListener("click", () => zoomTo(factor - .5));
  zoomFill.addEventListener("click", () => zoomTo(coverScale(), true));

  // Both input modes target the contained JPEG, excluding the letterbox.
  function imageBounds() {
    const rect = viewport.getBoundingClientRect();
    const area = session.monitor || session;
    const scale = Math.min(rect.width / area.width, rect.height / area.height);
    const width = area.width * scale, height = area.height * scale;
    return {
      width, height,
      left: rect.left + (rect.width - width) / 2,
      top: rect.top + (rect.height - height) / 2,
    };
  }

  function point(event, clamp = false, useMargins = false) {
    const image = imageBounds();
    if (!image.width || !image.height) return null;
    const x = (event.clientX - image.left) / image.width;
    const y = (event.clientY - image.top) / image.height;
    // While reading, a thumb can scroll from the empty band below a wide
    // desktop. Keep the chosen column (or row) and aim away from window edges.
    if (useMargins) return { x: x < 0 || x > 1 ? .5 : x, y: y < 0 || y > 1 ? .5 : y };
    if (!clamp && (x < 0 || x > 1 || y < 0 || y > 1)) return null;
    return { x: Math.max(0, Math.min(1, x)), y: Math.max(0, Math.min(1, y)) };
  }

  // Sample the frame already on the phone. Crop before scaling so the
  // magnifier never reveals pixels outside the selected display.
  function drawPreview(canvas, focus, image) {
    const source = video.hidden ? screen : video;
    if (!session?.ready || document.hidden || (source === screen && !screen.complete)) return;
    const scale = Math.min(2, window.devicePixelRatio || 1);
    const width = Math.round(canvas.clientWidth * scale), height = Math.round(canvas.clientHeight * scale);
    const sw = source === screen ? screen.naturalWidth : video.width;
    const sh = source === screen ? screen.naturalHeight : video.height;
    if (!width || !height || !sw || !sh) return;
    if (canvas.width !== width) canvas.width = width;
    if (canvas.height !== height) canvas.height = height;
    const ctx = canvas.getContext("2d");
    if (!ctx) return;
    const { monitor, layout } = session;
    const crop = monitor && !(source === video && session.videoCropped) ? [
      sw * monitor.x / layout.width, sh * monitor.y / layout.height,
      sw * monitor.width / layout.width, sh * monitor.height / layout.height,
    ] : [0, 0, sw, sh];
    ctx.clearRect(0, 0, width, height);
    if (!focus) return ctx.drawImage(source, ...crop, 0, 0, width, height);
    // At fit, one phone pixel can span several desktop pixels. On the
    // pad, enlarge the aim point without requesting another frame.
    const magnification = cursor ? Math.max(2, 3.5 / factor) : 2;
    const w = magnification * scale * image.width, h = magnification * scale * image.height;
    ctx.drawImage(source, ...crop, width / 2 - focus.x * w, height / 2 - focus.y * h, w, h);
  }

  let mapDrag = null, overviewFrame;
  function clearOverview() {
    if (overviewFrame != null) cancelAnimationFrame(overviewFrame);
    overviewFrame = null;
    mapDrag = null;
    panMap.hidden = true;
    if (overview.width) overview.width = overview.height = 0;
  }

  function showWindow(center, width, height) {
    const w = Math.min(1, width), h = Math.min(1, height);
    const left = Math.max(0, Math.min(1 - w, center.x - w / 2));
    const top = Math.max(0, Math.min(1 - h, center.y - h / 2));
    visibleArea.style.left = 100 * left + "%";
    visibleArea.style.top = 100 * top + "%";
    visibleArea.style.width = 100 * w + "%";
    visibleArea.style.height = 100 * h + "%";
    return { x: left + w / 2, y: top + h / 2 };
  }

  function updateOverview() {
    if (reading || locating) return;
    const view = stage.getBoundingClientRect(), image = imageBounds();
    if (!image.width || !image.height) return;
    const ratio = image.width / image.height;
    const width = Math.min(148, view.width * .4, Math.min(110, view.height * .27) * ratio);
    const box = overview.parentElement;
    const redraw = panMap.hidden || box.clientWidth !== Math.round(width) || box.clientHeight !== Math.round(width / ratio);
    panMap.hidden = false;
    box.style.width = width + "px";
    box.style.height = width / ratio + "px";
    if (redraw) drawPreview(overview);
    showWindow(viewCenter, view.width / image.width, view.height / image.height);
  }
  // A stopped finger still needs a current picture. Coalesce decoded
  // frames and pointer moves, with no animation loop on a still desktop.
  function refreshPreviews() {
    updateQuality();
    if (!panMap.hidden) overviewFrame ??= requestAnimationFrame(() => {
      overviewFrame = null;
      drawPreview(overview);
    });
    if (gesture?.lensPoint) showLoupe(gesture.lensPoint);
  }
  screen.addEventListener("load", refreshPreviews);

  function mapPoint(event, box = overview.getBoundingClientRect()) {
    return { x: (event.clientX - box.left) / box.width, y: (event.clientY - box.top) / box.height };
  }
  panMap.addEventListener("pointerdown", event => {
    if (!panMode || !canControl() || gesture || mapDrag || event.button !== 0 || !event.isPrimary) return;
    event.preventDefault();
    panMap.setPointerCapture(event.pointerId);
    const anchor = mapPoint(event);
    const box = visibleArea.getBoundingClientRect();
    const inside = event.clientX >= box.left && event.clientX <= box.right &&
      event.clientY >= box.top && event.clientY <= box.bottom;
    if (!inside) setZoom(factor, { anchor });
    mapDrag = { id: event.pointerId, dx: viewCenter.x - anchor.x, dy: viewCenter.y - anchor.y };
  });
  panMap.addEventListener("pointermove", event => {
    if (mapDrag?.id !== event.pointerId) return;
    const { x, y } = mapPoint(event);
    setZoom(factor, { anchor: { x: x + mapDrag.dx, y: y + mapDrag.dy } });
  });
  for (const name of ["pointerup", "pointercancel", "lostpointercapture"]) {
    panMap.addEventListener(name, event => {
      if (mapDrag?.id === event.pointerId) mapDrag = null;
    });
  }
  for (const control of [zoom, panMap]) {
    control.addEventListener("keydown", event => {
      const step = { ArrowLeft: [-.1, 0], ArrowRight: [.1, 0], ArrowUp: [0, -.1], ArrowDown: [0, .1] }[event.key];
      if (!step || event.altKey || event.ctrlKey || event.metaKey || gesture || locating || mapDrag || !session?.ready) return;
      event.preventDefault();
      const center = cursor || viewCenter || { x: .5, y: .5 };
      const target = { x: Math.max(0, Math.min(1, center.x + step[0])), y: Math.max(0, Math.min(1, center.y + step[1])) };
      commitLocation(target, factor > 1 ? factor : 2.5);
    });
  }
  panMap.addEventListener("click", event => {
    if (event.detail === 0 && panMode) setZoom(factor);
  });

  function commitLocation(target, scale) {
    if (dragArmed) armDrag(false);
    if (cursor) cursor = target;
    mark.hidden = true;
    setZoom(scale, { anchor: target });
  }

  // Slide from the zoom key into a local overview. Only lifting inside
  // commits a crop. Preview on the compositor without changing the saved
  // viewport, sending input or switching the stream to a detail frame.
  let locating = null, suppressZoomTap = false;
  function showLocator() {
    const pick = locating;
    if (!pick || pick.open) return;
    clearTimeout(pick.timer);
    const host = outerStage.getBoundingClientRect();
    const view = stage.getBoundingClientRect();
    const key = zoom.getBoundingClientRect();
    const image = imageBounds();
    const ratio = image.width / image.height;
    const bottom = reading ? toolbar.getBoundingClientRect().top - host.top : host.height;
    const width = Math.min(264, host.width - 32, Math.min(172, bottom - 58) * ratio);
    if (width < 24 || !image.width || !image.height) return;
    if (dragArmed) armDrag(false);
    pick.open = true;
    pick.scale = factor > 1 ? factor : 2.5;
    pick.transform = viewport.style.transform;
    pick.imageWidth = image.width * pick.scale / factor;
    pick.imageHeight = image.height * pick.scale / factor;
    pick.width = view.width / pick.imageWidth;
    pick.height = view.height / pick.imageHeight;
    pick.percent = Math.round(pick.scale * 100) + "%";
    pick.compact = width < 150;
    panMap.dataset.locate = pick.compact ? pick.percent : "滑入定位图 · " + pick.percent;
    panMap.inert = true;
    panMap.hidden = false;
    const box = overview.parentElement;
    box.style.width = width + "px";
    box.style.height = width / ratio + "px";
    // Keep the map next to the key in the bottom dock, top bar or side rail.
    const center = host.width < 520 && key.left >= host.left ? host.width / 2 : key.left + key.width / 2 - host.left;
    const x = center - panMap.offsetWidth / 2;
    const y = key.top < host.top ? 8 : bottom - panMap.offsetHeight - 8;
    panMap.style.setProperty("--map-x", Math.max(8, Math.min(host.width - panMap.offsetWidth - 8, x)) + "px");
    panMap.style.setProperty("--map-y", y + "px");
    drawPreview(overview);
    pick.box = overview.getBoundingClientRect();
    showWindow(cursor || viewCenter || { x: .5, y: .5 }, pick.width, pick.height);
  }

  function locateAt(event) {
    const pick = locating;
    if (!pick || pick.id !== event.pointerId) return;
    if (!pick.open && Math.hypot(event.clientX - pick.x, event.clientY - pick.y) >= 8) showLocator();
    if (!pick.open) return;
    const target = mapPoint(event, pick.box);
    const inside = target.x >= 0 && target.x <= 1 && target.y >= 0 && target.y <= 1;
    if (inside !== Boolean(pick.target)) {
      panMap.toggleAttribute("data-target", inside);
      if (inside) haptic(8);
      if (!pick.compact) panMap.dataset.locate = (inside ? "松手定位 · " : "滑入定位图 · ") + pick.percent;
    }
    pick.target = inside ? target : null;
    if (inside) {
      const center = showWindow(target, pick.width, pick.height);
      const x = (.5 - center.x) * pick.imageWidth, y = (.5 - center.y) * pick.imageHeight;
      viewport.style.transform = "translate(" + x + "px," + y + "px) scale(" + pick.scale / factor + ")";
    } else {
      viewport.style.transform = pick.transform;
    }
  }

  function finishLocate(commit = false) {
    const pick = locating;
    if (!pick) return;
    locating = null;
    clearTimeout(pick.timer);
    suppressZoomTap = !commit || pick.open;
    if (!pick.open) return;
    viewport.style.transform = pick.transform;
    panMap.inert = false;
    panMap.removeAttribute("data-locate");
    panMap.removeAttribute("data-target");
    clearOverview();
    if (!session?.ready || document.hidden) return;
    if (commit && pick.target) commitLocation(pick.target, pick.scale);
    else if (panMode) updateOverview();
  }

  zoom.addEventListener("pointerdown", event => {
    if (!event.isPrimary || event.button !== 0) return;
    suppressZoomTap = false;
    if (!session?.ready || !session.url || gesture || mapDrag || remote.hasAttribute("data-typing")) return;
    zoom.setPointerCapture(event.pointerId);
    locating = { id: event.pointerId, x: event.clientX, y: event.clientY, timer: setTimeout(showLocator, 280) };
  });
  zoom.addEventListener("pointermove", locateAt);
  zoom.addEventListener("pointerup", event => {
    if (locating?.id !== event.pointerId) return;
    locateAt(event);
    finishLocate(true);
  });
  for (const name of ["pointercancel", "lostpointercapture"]) {
    zoom.addEventListener(name, event => {
      if (locating?.id === event.pointerId) finishLocate();
    });
  }
  zoom.addEventListener("contextmenu", event => event.preventDefault());
  remote.addEventListener("pointerdown", event => {
    if (locating && locating.id !== event.pointerId) finishLocate();
  }, true);

  // Direct drags and fine trackpad adjustments share one local preview.
  let lensFrame;
  function hideLoupe() {
    if (lensFrame != null) cancelAnimationFrame(lensFrame);
    lensFrame = null;
    if (gesture) gesture.lensPoint = null;
    loupe.hidden = true;
    if (lens.width) lens.width = lens.height = 0;
  }
  function showLoupe(target) {
    gesture.lensPoint = target;
    lensFrame ??= requestAnimationFrame(() => {
      lensFrame = null;
      const focus = gesture?.lensPoint;
      if (!focus || !session?.ready) return;
      const view = stage.getBoundingClientRect(), image = imageBounds();
      const x = image.left - view.left + focus.x * image.width;
      const y = image.top - view.top + focus.y * image.height;
      const gap = image.top - view.top;
      const inMargin = cursor && gap >= 48;
      const h = inMargin ? Math.min(72, Math.floor(gap) - 8) : Math.min(72, view.height * .4);
      // Short landscape windows can leave no room above or below the
      // pointer. Place the lens beside it without covering the aim ring.
      const beside = !inMargin && y < h + 42 && view.height - y < h + 48;
      const w = Math.min(136, beside ? Math.max(0, view.width / 2 - 24) : view.width * .85);
      let left = inMargin ? (view.width - w) / 2 : Math.max(6, Math.min(view.width - w - 6, x - w / 2));
      let top = inMargin ? (gap - h) / 2 : y >= h + 42 ? y - h - 36 : y + 42;
      if (beside) {
        left = x < view.width / 2 ? view.width - w - 6 : 6;
        top = Math.max(6, Math.min(view.height - h - 6, y - h / 2));
      }
      loupe.style.width = w + "px";
      loupe.style.height = h + "px";
      loupe.hidden = false;
      loupe.style.transform = "translate(" + left + "px," + top + "px)";
      drawPreview(lens, focus, image);
    });
  }

  function showTarget({ x, y, type = "tap" }) {
    session.lastTarget = { x, y, time: performance.now() };
    if (keyboardView) keyboardView.target = session.lastTarget;
    const image = imageBounds();
    const view = stage.getBoundingClientRect();
    mark.dataset.kind = type;
    mark.style.left = image.left - view.left + x * image.width + "px";
    mark.style.top = image.top - view.top + y * image.height + "px";
    mark.hidden = false;
    clearTimeout(session.markTimer);
    session.markTimer = setTimeout(() => { mark.hidden = true; }, 180);
  }

  // Follow deliberate motion into a small edge margin. A stationary
  // finger never scrolls or generates more remote motion.
  function followOffset(pixel, delta, limit) {
    const margin = Math.min(36, limit * .15);
    if (delta > 0) return Math.min(0, limit - margin - pixel);
    if (delta < 0) return Math.max(0, margin - pixel);
    return 0;
  }

  // Scale displacement from touch-down, not each event. A slow correction
  // gets the same precision at 60 and 120 Hz. Once the finger has travelled
  // 16 px, keep the rest of that stroke 1:1, even across its starting point.
  function padPosition(g, event) {
    if (!g.origin) return event;
    const dx = event.clientX - g.origin.clientX, dy = event.clientY - g.origin.clientY;
    const distance = Math.hypot(dx, dy);
    if (distance >= 16) {
      g.origin = null;
      return event;
    }
    const t = Math.max(0, (distance - 6) / 10);
    const gain = .25 + .75 * t * t * (3 - 2 * t);
    return { clientX: g.origin.clientX + dx * gain, clientY: g.origin.clientY + dy * gain };
  }

  // Store the target in desktop coordinates. Zoom, pan and rotation keep
  // it on the visible image without moving the host pointer on their own.
  function moveAim(dx = 0, dy = 0) {
    const image = imageBounds();
    if (!image.width || !image.height) return;
    const view = stage.getBoundingClientRect();
    const axis = (fraction, offset, extent, limit, delta) => {
      const pixel = fraction == null ? limit / 2 : offset + fraction * extent + delta;
      // Avoid rounding a stationary target across a desktop pixel boundary.
      if (!delta && fraction != null && pixel >= -.01 && pixel <= limit + .01) return fraction;
      // A moving finger can reach the entire monitor. An explicit pan or
      // pinch instead brings the stationary crosshair into the new view.
      const clamped = delta ? pixel : Math.max(0, Math.min(limit, pixel));
      return Math.max(0, Math.min(1, (clamped - offset) / extent));
    };
    const left = image.left - view.left, top = image.top - view.top;
    const x = axis(cursor?.x, left, image.width, view.width, dx);
    const y = axis(cursor?.y, top, image.height, view.height, dy);
    cursor = { x, y };
    if (factor > 1 && (dx || dy)) {
      const shiftX = followOffset(left + x * image.width, dx, view.width);
      const shiftY = followOffset(top + y * image.height, dy, view.height);
      if (shiftX || shiftY) return setZoom(factor, { x: panX + shiftX, y: panY + shiftY });
    }
    aim.style.transform = `translate(-50%, -50%) translate(${left + x * image.width}px, ${top + y * image.height}px)`;
  }

  // Fit the thumb area into the bottom letterbox. Never shift the picture:
  // tapping the same point after a centered zoom must still hit its target.
  let scrollSpace = null;
  function fitScrollArea() {
    const spare = scrollSpace ? scrollSpace.height - scrollSpace.imageHeight * factor : 0;
    const height = Math.floor(spare / 2) - 16;
    scrollArea.hidden = height < 64;
    if (!scrollArea.hidden) scrollArea.style.height = height + "px";
  }

  // Use only letterbox space for the pad. Both regions accept relative
  // gestures, but zoom, cropping and pointer coordinates use the picture.
  function fitSurface() {
    const area = session?.monitor || session;
    const { width, height } = outerStage.getBoundingClientRect();
    const spare = area?.width ? height - width * area.height / area.width : 0;
    const idle = session?.control && !remote.matches("[data-typing], [data-focus], [data-bank-open], [data-native-open]");
    const pad = idle && cursor && height > width && spare >= 140
      ? Math.floor(Math.min(height * .45, spare - 24)) : 0;
    outerStage.style.setProperty("--pad-height", pad + "px");
    byId("pad-area").hidden = !pad;
    scrollSpace = idle && !cursor && height > width && spare > 0 ? { height, imageHeight: height - spare } : null;
    fitScrollArea();
  }

  function syncPadButtons() {
    const bar = byId("pad-buttons");
    const allowMiddle = Boolean(session?.control && session.middleClick);
    const existing = bar.querySelector('[data-pointer="middle"]');
    if (allowMiddle && !existing) {
      const button = document.createElement("button");
      button.type = "button";
      button.dataset.pointer = "middle";
      button.textContent = "中键";
      button.disabled = !session?.ready || !session.control;
      bar.querySelector('[data-pointer="right"]')?.after(button);
    } else if (!allowMiddle && existing) {
      existing.remove();
    }
    bar.toggleAttribute("data-has-middle", allowMiddle);
    const hint = byId("pad-area").querySelector("span");
    if (hint) {
      hint.textContent = allowMiddle
        ? "轻点左键 · 长按右键 · 双指滚动 · 三指中键"
        : "轻点左键 · 长按右键 · 双指滚动";
    }
  }

  function setTrackpad(enabled, at = null) {
    padTap = null;
    cursor = at;
    if (enabled) moveAim();
    armDrag(false);
    setPanMode(false);
    padDrag.hidden = !session?.control;
    trackpad.checked = Boolean(cursor);
    remote.toggleAttribute("data-pad", Boolean(cursor));
    pointerMode.setAttribute("aria-pressed", String(Boolean(cursor)));
    pointerMode.title = cursor ? "切换到直触" : "切换到触控板";
    byId("pad-buttons").hidden = !cursor;
    aim.hidden = !cursor || !session?.ready;
    byId("control-help").hidden = Boolean(cursor);
    byId("trackpad-help").hidden = !cursor;
    fitSurface();
  }
  trackpad.addEventListener("change", () => {
    interrupt();
    setTrackpad(trackpad.checked && session?.control && session.ready && !document.hidden);
  });
  pointerMode.addEventListener("click", () => {
    if (!canControl()) return;
    interrupt();
    setTrackpad(!cursor);
  });

  // Panning is local and stays enabled across strokes, even after a
  // pointer cancellation. Leaving zoom or direct touch clears the mode.
  let panMode = false;
  function updateTouchMode() {
    touchMode.hidden = !session?.control;
    touchMode.textContent = panMode ? "平移中" : dragArmed ? "拖动待命" : cursor ? "触控板" : "直触";
  }
  function setPanMode(enabled) {
    panToggle.hidden = !session?.control || !!cursor || factor === 1;
    panMode = enabled && !panToggle.hidden;
    remote.toggleAttribute("data-pan", panMode);
    padDrag.disabled = !session?.ready || !session.control || panMode;
    panToggle.setAttribute("aria-pressed", String(panMode));
    panToggle.querySelector("span").textContent = panMode ? "平移中" : "平移";
    panToggle.title = panMode ? "关闭平移，恢复直触" : "平移视窗";
    if (panMode && session.ready) updateOverview();
    else clearOverview();
    if (reading) readHint.textContent = panMode ? "平移中 · 再点平移恢复滚动"
      : session?.control ? "全屏阅读 · 轻点画面收放工具" : "仅查看 · 轻点画面收放工具";
    updateTouchMode();
  }
  panToggle.addEventListener("click", () => {
    if (gesture || !canControl() || cursor || factor === 1) return;
    // Choosing to pan explicitly takes ownership of a temporary keyboard zoom.
    if (keyboardView) setZoom(factor, { anchor: viewCenter });
    typing.blur();
    armDrag(false);
    setPanMode(!panMode);
    if (!reading) notice(panMode ? "滑动只移动视窗 · 再点「平移中」退出" : "已恢复直触");
  });

  // Arm one drag from the fingertip (direct) or crosshair (trackpad).
  // Neither arming nor a stationary touch presses the remote button.
  let dragArmed = false;
  function armDrag(enabled) {
    if (dragArmed && !enabled) byId("notice").hidden = true;
    dragArmed = enabled;
    remote.toggleAttribute("data-drag", enabled);
    padDrag.querySelector("span").textContent = enabled ? "取消" : "拖动";
    padDrag.title = enabled ? "取消拖动" : cursor ? "在准星处拖动一次" : "在指下拖动一次";
    padDrag.setAttribute("aria-label", padDrag.title);
    padDrag.setAttribute("aria-pressed", String(enabled));
    updateTouchMode();
    if (enabled) notice("滑动拖拽，抬手松开");
  }
  padDrag.addEventListener("click", () => {
    if (panMode || gesture || !canControl()) return;
    typing.blur();
    armDrag(!dragArmed);
  });
  byId("pad-buttons").addEventListener("click", event => {
    const button = event.target.closest("button[data-pointer]");
    if (!button || !cursor || gesture) return;
    padTap = null;
    armDrag(false);
    const action = { type: button.dataset.pointer, ...cursor };
    if (action.type === "scroll") action.dy = Number(button.dataset.dy);
    if (action.type === "middle") haptic(16);
    send(action);
  });

  function pair() {
    const [a, b] = fingers.values();
    return {
      a, b,
      x: (a.clientX + b.clientX) / 2,
      y: (a.clientY + b.clientY) / 2,
      distance: Math.hypot(a.clientX - b.clientX, a.clientY - b.clientY),
    };
  }

  // Start and reverse after a short, deliberate movement. Subsequent
  // notches are further apart so a long stroke remains easy to control.
  const firstStep = 12, wheelStep = 28;
  function scrollAxis(dx, dy, horizontal = true, vertical = true) {
    if (vertical && dy >= Math.max(firstStep, dx * 1.25)) return "dy";
    if (horizontal && session.horizontalScroll && dx >= Math.max(firstStep, dy * 1.25)) return "dx";
  }

  function scrollStroke(g, x, y) {
    const pos = g.axis === "dx" ? x : y;
    const samples = g.samples ??= [];
    samples.push({ t: performance.now(), pos });
    if (samples.length > 4) samples.shift();
    const dir = naturalScrollEnabled ? 1 : -1;
    const travel = dir * (g.axis === "dx" ? g.x - x : g.y - y);
    if (!g.sign || (g.peak - travel) * g.sign >= firstStep) {
      g.sign = Math.sign(travel - g.peak);
      g.next = g.peak + g.sign * firstStep;
    }
    if ((travel - g.peak) * g.sign > 0) g.peak = travel;
    const past = (travel - g.next) * g.sign;
    if (past < 0) return;
    let ticks = 1 + Math.floor(past / wheelStep);
    g.next += g.sign * ticks * wheelStep;
    // A fast move can span more than one batch before the next refresh.
    while (ticks > 0) {
      const batch = Math.min(ticks, maxScroll);
      if (!send({ type: "scroll", [g.axis]: g.sign * batch, ...g.target })) break;
      ticks -= batch;
    }
  }

  function startInertia(g) {
    if (!g || !canControl() || !g.axis || !g.sign || !g.target || !g.samples || g.samples.length < 2) return;
    const last = g.samples.at(-1), prev = g.samples.at(-2);
    const now = performance.now(), dt = last.t - prev.t;
    if (now - last.t > 60 || dt < 4 || dt > 100) return;
    const dir = naturalScrollEnabled ? 1 : -1;
    const velocity = dir * (prev.pos - last.pos) / dt;
    if (Math.sign(velocity) !== g.sign || Math.abs(velocity) < .75) return;
    if (g.samples.length >= 3) {
      const earlier = g.samples.at(-3);
      if (dir * (earlier.pos - prev.pos) * g.sign < 0) return;
    }
    stopInertia();
    const glide = inertia = { axis: g.axis, target: g.target, v: velocity, carry: 0, steps: 0 };
    const stepMs = 48;
    const tick = () => {
      if (inertia !== glide || !canControl()) return stopInertia();
      glide.v *= .8;
      if (Math.abs(glide.v) < .22 || ++glide.steps > 8) return stopInertia();
      glide.carry += glide.v * stepMs;
      const whole = Math.trunc(glide.carry / wheelStep);
      if (whole) {
        glide.carry -= whole * wheelStep;
        const clamped = Math.max(-maxScroll, Math.min(maxScroll, whole));
        if (!send({ type: "scroll", [glide.axis]: clamped, ...glide.target })) return stopInertia();
      }
      glide.timer = setTimeout(tick, stepMs);
    };
    glide.timer = setTimeout(tick, stepMs);
  }

  // Both pointers can move in one display tick. Sample them together so
  // a parallel swipe cannot become a pinch between the two move events.
  function updatePair() {
    const g = gesture;
    g.frame = null;
    const now = pair();
    if (g.mode === "pair") {
      const dx = Math.abs(now.x - g.x), dy = Math.abs(now.y - g.y);
      const drift = Math.hypot(dx, dy), span = Math.abs(now.distance - g.distance);
      const ax = now.a.clientX - g.a.clientX, ay = now.a.clientY - g.a.clientY;
      const bx = now.b.clientX - g.b.clientX, by = now.b.clientY - g.b.clientY;
      const a = Math.hypot(ax, ay), b = Math.hypot(bx, by);
      // Parallel fingers can travel at different speeds, changing the
      // span dramatically. A stationary thumb needs a bigger pinch.
      const both = Math.min(a, b) >= 2;
      const parallel = both && ax * bx + ay * by >= .5 * a * b;
      if (!parallel && span >= Math.max(both ? 10 : 28, drift * 1.2)) {
        g.mode = "pinch";
      } else if (g.zoomPan) {
        if (!parallel || drift < firstStep) return;
        g.mode = "zoompan";
      } else if (g.target) {
        // Lock only when both fingers are travelling along the same axis.
        if (!both) return;
        g.axis = scrollAxis(dx, dy, ax * bx > 0, ay * by > 0);
        if (!g.axis) return;
        g.mode = "scroll";
        g.peak = 0;
      } else if (!g.pan) {
        return;
      }
    }
    if (g.mode === "scroll") return scrollStroke(g, now.x, now.y);
    if (g.mode === "zoompan") {
      setZoom(factor, { x: g.panX + now.x - g.x, y: g.panY + now.y - g.y });
      if (session?.ready) updateOverview();
      return;
    }
    // Keep the desktop point under the original midpoint attached to the
    // moving midpoint, even when scaling and panning in one gesture.
    const requested = g.mode === "pinch" ? g.factor * now.distance / Math.max(1, g.distance) : g.factor;
    if (g.mode === "pinch") fillCenter = null;
    // Snap to fit before the button would display an ambiguous "100%".
    const scale = Math.round(requested * 100) <= 100 ? 1 : Math.min(5, requested);
    if (scale > 1 || factor > 1) {
      setZoom(scale, {
        x: g.screenX + now.x - g.x - g.anchorX * scale,
        y: g.screenY + now.y - g.y - g.anchorY * scale,
      });
    }
  }

  function swipeBindings(groups, data) {
    if (!Array.isArray(groups) || !Array.isArray(data?.bindings) ||
        !Number.isFinite(data.threshold) || data.threshold <= 0) return null;
    const items = groups.flatMap(group => group.items);
    const bindings = [];
    for (const binding of data.bindings) {
      if (!binding) continue;
      const { fingers, direction, action } = binding;
      const item = items.find(item => item.id === action);
      if (item && [3, 4, 5].includes(fingers) && ["left", "right", "up", "down"].includes(direction)) {
        bindings.push({ fingers, direction, action, label: item.label });
      }
    }
    return bindings.length ? { threshold: data.threshold, bindings } : null;
  }

  // All contacts must agree. Pulling back, adding a finger after the
  // stroke, or cancelling before lift must not switch a workspace.
  function swipeChoice() {
    const { threshold, bindings } = session.swipes;
    const deltas = Array.from(fingers, ([id, p]) => {
      const start = gesture.starts.get(id);
      return { x: p.clientX - start.clientX, y: p.clientY - start.clientY };
    });
    const mean = axis => deltas.reduce((sum, p) => sum + p[axis], 0) / deltas.length;
    const dx = mean("x"), dy = mean("y");
    const horizontal = Math.abs(dx) >= Math.abs(dy);
    const travel = horizontal ? dx : dy;
    if (Math.abs(travel) < Math.max(threshold, 1.5 * Math.abs(horizontal ? dy : dx)) ||
        !deltas.every(p => Math.sign(travel) * (horizontal ? p.x : p.y) >= threshold / 2)) return;
    const direction = horizontal ? (dx < 0 ? "left" : "right") : (dy < 0 ? "up" : "down");
    return bindings.find(b => b.fingers === fingers.size && b.direction === direction);
  }

  function beginSwipe() {
    const g = gesture;
    const allowMiddle = Boolean(cursor && session.middleClick && fingers.size === 3);
    const allowSwipe = Boolean(session.swipes) && fingers.size <= 5;
    if (reading || !canControl() || (!allowSwipe && !allowMiddle) ||
        !(g.mode === "pair" && g.target || g.mode === "swipe") || g.moved ||
        (!cursor && !Array.from(fingers.values()).every(p => point(p)))) return resetGesture();
    if (g.frame != null) cancelAnimationFrame(g.frame);
    const tapUntil = g.mode === "swipe" ? g.tapUntil : performance.now() + 300;
    const maxFingers = g.mode === "swipe" ? Math.max(g.maxFingers, fingers.size) : fingers.size;
    const tripleMoved = Boolean(g.tripleMoved || g.pairMoved);
    gesture = { mode: "swipe", starts: new Map(fingers), tapUntil, maxFingers, tripleMoved };
  }

  surface.addEventListener("contextmenu", event => event.preventDefault());
  // Stop a fling on the picture or map from consuming the next toolbar
  // tap. Reading reveals its tools on touch-up. Cancelling that touch in
  // native fullscreen can also suppress the next tap on the new tools.
  for (const area of [surface, panMap]) {
    area.addEventListener("touchstart", event => {
      if (!reading && event.cancelable) event.preventDefault();
    }, { passive: false });
  }
  surface.addEventListener("pointerdown", event => {
    stopInertia();
    if (!session?.ready || document.hidden || info.open || mapDrag || event.button !== 0) return;
    // After a cancelled pinch, a replacement finger is not a fresh tap.
    if (!fingers.size && !event.isPrimary) return;
    const scrollOnly = event.target === scrollArea && event.pointerType === "touch" &&
      session.control && !cursor && !panMode && !dragArmed;
    const start = cursor || point(event, false, !!reading || scrollOnly);
    event.preventDefault();
    surface.setPointerCapture(event.pointerId);
    fingers.set(event.pointerId, event);
    if (fingers.size === 1) {
      if (scrollOnly && start) {
        // Enter the wheel path directly. Lifting, holding or crossing onto
        // the picture can never turn this contact into a mouse press.
        padTap = null;
        gesture = { mode: "scroll", target: start, x: event.clientX, y: event.clientY, peak: 0 };
        return;
      }
      const pan = !session.control || panMode;
      const now = performance.now();
      const tapUntil = now + 550;
      if (pan || !start) {
        padTap = null;
        gesture = {
          mode: pan ? "pan" : "wait", last: event, tapUntil,
          x: event.clientX - panX, y: event.clientY - panY,
        };
        return;
      }
      // Require dt >= 1 ms: real double-taps are 40-320 ms apart, while
      // frozen-clock sequences emit unrelated back-to-back gestures at dt === 0.
      const dt = padTap ? now - padTap.time : -1;
      const secondTap = Boolean(cursor && !reading && !dragArmed && padTap
        && dt >= 1 && dt <= 320
        && padTap.x === cursor.x && padTap.y === cursor.y
        && Math.hypot(event.clientX - padTap.px, event.clientY - padTap.py) <= 48);
      padTap = null;
      gesture = {
        start, last: event, mode: dragArmed ? "pending" : "tap",
        tapUntil: secondTap ? now + 350 : tapUntil,
        settleUntil: now + 45, padSecondTap: secondTap,
      };
      if (cursor && event.pointerType === "touch") gesture.origin = event;
      if (dragArmed) {
        byId("notice").hidden = true;
        if (!cursor && event.pointerType === "touch") showLoupe(start);
        return;
      }
      if (reading || secondTap) return;
      showHoldRing(start);
      gesture.hold = setTimeout(() => {
        hideHoldRing();
        gesture.mode = "done";
        haptic(24);
        send({ type: "right", ...start });
      }, 550);
    } else if (fingers.size === 2) {
      padTap = null;
      readingTools(false);
      hideLoupe();
      hideHoldRing();
      clearTimeout(gesture.hold);
      clearTimeout(gesture.settle);
      if (gesture.mode === "drag") send({ type: "release" });
      if (!gesture) return;
      if (dragArmed) armDrag(false);
      const rect = stage.getBoundingClientRect();
      const cx = rect.left + rect.width / 2, cy = rect.top + rect.height / 2;
      const initial = pair();
      // Zoomed direct touch lets two parallel fingers pan the local viewport
      // without toggling sticky pan mode; 100%, trackpad and reading keep scroll.
      const pan = gesture.mode === "pan";
      const zoomPan = !pan && !cursor && !reading && factor > 1 && session.control;
      const target = (gesture.mode === "tap" || gesture.mode === "move" || gesture.mode === "scroll") && start
        && (cursor || point({ clientX: initial.x, clientY: initial.y }, false, !!reading));
      // Fingers below the picture are operating the pad. Magnify the
      // aimed pixel there, and keep direct pinches under the fingertips.
      let screenX = initial.x - cx, screenY = initial.y - cy;
      if (cursor && initial.y >= rect.bottom) {
        const image = imageBounds();
        screenX = image.left + cursor.x * image.width - cx;
        screenY = image.top + cursor.y * image.height - cy;
      }
      gesture = {
        mode: "pair", ...initial, factor, screenX, screenY, target, pan, zoomPan,
        panX, panY, pairTapUntil: performance.now() + 300, pairMoved: false,
        anchorX: (screenX - panX) / factor,
        anchorY: (screenY - panY) / factor,
      };
    } else beginSwipe();
  });

  surface.addEventListener("pointermove", event => {
    if (!fingers.has(event.pointerId)) return;
    fingers.set(event.pointerId, event);
    if (gesture.mode === "swipe") {
      const start = gesture.starts.get(event.pointerId);
      const dist = Math.hypot(start.clientX - event.clientX, start.clientY - event.clientY);
      if (dist >= 10) gesture.tripleMoved = true;
      if (dist >= firstStep) gesture.moved = true;
      if (!session.swipes) return;
      const choice = swipeChoice();
      if (gesture.choice === choice) return;
      gesture.choice = choice;
      swipePreview.hidden = !choice;
      if (choice) {
        haptic(10);
        swipePreview.textContent = "松手执行 · " + choice.label;
      }
      return;
    }
    if (fingers.size === 2) {
      const start = gesture.a.pointerId === event.pointerId ? gesture.a : gesture.b;
      const dist = Math.hypot(start.clientX - event.clientX, start.clientY - event.clientY);
      if (dist >= 10) gesture.pairMoved = true;
      if (dist >= firstStep) gesture.moved = true;
      gesture.frame ??= requestAnimationFrame(updatePair);
      return;
    }
    moveFinger(event);
  });

  function moveFinger(event, settled = false) {
    if (reading && !gesture.moved) {
      const { clientX, clientY } = gesture.last;
      if (Math.hypot(clientX - event.clientX, clientY - event.clientY) < 8) return;
      gesture.moved = true;
      readingTools(false);
    }
    if (gesture.mode === "pan") {
      if (factor > 1) setZoom(factor, { x: event.clientX - gesture.x, y: event.clientY - gesture.y });
      return;
    }
    if (gesture.mode === "tap" || gesture.mode === "pending") {
      const { clientX, clientY } = gesture.last;
      const distance = Math.hypot(clientX - event.clientX, clientY - event.clientY);
      if (distance < (cursor ? 4 : 8)) {
        // A short stroke can come back inside the tap radius while we
        // are waiting for a second finger. Discard its stale excursion.
        if (gesture.pendingMove) {
          clearTimeout(gesture.settle);
          gesture.settle = gesture.pendingMove = null;
          gesture.moved = true;
        }
        return;
      }
      clearTimeout(gesture.hold);
      hideHoldRing();
      // The first finger can travel a little before the second lands.
      // Buffer only that small initial movement, never a click or armed drag.
      const remaining = gesture.settleUntil - performance.now();
      if (!settled && !gesture.padSecondTap && event.pointerType === "touch" && gesture.mode === "tap" && distance < 16 && remaining > 0) {
        const g = gesture;
        g.pendingMove = event;
        g.settle ??= setTimeout(() => {
          if (gesture === g) moveFinger(g.pendingMove, true);
        }, remaining);
        return;
      }
      clearTimeout(gesture.settle);
      gesture.pendingMove = null;
      if (dragArmed || gesture.padSecondTap || (!reading && !cursor && event.pointerType !== "touch")) {
        gesture.mode = "drag";
        if (event.pointerType === "touch") haptic(14);
        send({ type: "down", ...gesture.start });
      } else if (cursor) {
        gesture.mode = "move";
      } else {
        // Keep the wheel over the original window even if the finger
        // crosses a split or leaves the magnified picture.
        gesture.mode = "scroll";
        gesture.target = gesture.start;
        gesture.x = clientX;
        gesture.y = clientY;
        gesture.peak = 0;
      }
    }
    if (gesture?.mode === "scroll") {
      gesture.axis ??= scrollAxis(Math.abs(gesture.x - event.clientX), Math.abs(gesture.y - event.clientY));
      if (gesture.axis) scrollStroke(gesture, event.clientX, event.clientY);
      return;
    }
    if (cursor && (gesture?.mode === "move" || gesture?.mode === "drag")) {
      const now = performance.now();
      const previous = gesture.last;
      const wasPrecision = Boolean(gesture.origin);
      const next = padPosition(gesture, event);
      gesture.last = next;
      let dx = next.clientX - previous.clientX, dy = next.clientY - previous.clientY;
      if (event.pointerType === "touch" && !wasPrecision && !gesture.origin && gesture.lastMoveAt != null) {
        const dt = now - gesture.lastMoveAt;
        if (dt >= 4 && dt <= 80) {
          const speed = Math.hypot(dx, dy) / dt;
          if (speed > .75) {
            const boost = 1 + Math.min(1.4, (speed - .75) * 1.1);
            dx *= boost;
            dy *= boost;
          }
        }
      }
      dx *= padSpeedScale;
      dy *= padSpeedScale;
      gesture.lastMoveAt = now;
      moveAim(dx, dy);
      if (event.pointerType === "touch" && factor < 2.5) showLoupe(cursor);
      send({ type: "move", ...cursor });
    } else if (gesture?.mode === "drag") {
      const target = point(event, true);
      if (dragArmed && event.pointerType === "touch") showLoupe(target);
      send({ type: "move", ...target });
    }
  }

  surface.addEventListener("pointerup", event => {
    if (!fingers.has(event.pointerId)) return;
    if (gesture.mode === "swipe") {
      const choice = session.swipes ? swipeChoice() : null;
      const padMiddleTap = !choice && cursor && !reading && session.middleClick
        && gesture.maxFingers === 3 && !gesture.moved && !gesture.tripleMoved
        && performance.now() <= gesture.tapUntil;
      resetGesture();
      if (choice) {
        haptic(18);
        runShortcut(choice.action);
      } else if (padMiddleTap) {
        haptic(18);
        send({ type: "middle", ...cursor });
      }
      return;
    }
    if (gesture.frame != null) {
      cancelAnimationFrame(gesture.frame);
      updatePair();
    }
    if (gesture?.pendingMove) moveFinger(event, true);
    if (!gesture) return;
    const padRightTap = cursor && !reading && gesture.mode === "pair" &&
      !gesture.moved && !gesture.pairMoved && performance.now() <= gesture.pairTapUntil;
    const padSecondTap = Boolean(gesture.padSecondTap);
    const tapOk = performance.now() <= gesture.tapUntil;
    const action = gesture.moved && gesture.mode === "tap" ? "wait" : gesture.mode;
    const start = gesture.start;
    const scrollGesture = action === "scroll" ? gesture : null;
    const readTap = reading && fingers.size === 1 && !gesture.moved && performance.now() < gesture.tapUntil;
    resetGesture();
    if (reading) {
      if (readTap) toggleReadingTools();
      return;
    }
    if (padRightTap) {
      haptic(18);
      send({ type: "right", ...cursor });
      return;
    }
    if (action === "tap" && (cursor || point(event))) {
      if (padSecondTap) {
        if (tapOk) {
          haptic(12);
          send({ type: "double", ...start });
        }
      } else {
        if (cursor) padTap = { time: performance.now(), x: start.x, y: start.y, px: event.clientX, py: event.clientY };
        send({ type: "tap", ...start });
      }
    }
    if (action === "drag") send({ type: "up", ...(cursor || point(event, true)) });
    if (scrollGesture) startInertia(scrollGesture);
  });

  for (const name of ["pointercancel", "lostpointercapture"]) {
    surface.addEventListener(name, event => {
      if (fingers.has(event.pointerId)) interrupt();
    });
  }

  // Only render actions advertised by this host. Icon paths are local and
  // labels are text. IPC command names and parameters stay on the desktop.
  const jwmIcons = {
    app_launcher: "M4 4h6v6H4zM14 4h6v6h-6zM4 14h6v6H4zM14 17h6m-3-3v6",
    window_switcher: "M3 4h13v10H3zM8 17v3h13V10h-2",
    toggle_expose: "M3 4h10v9H3zM16 4h5v9h-5zM3 16h6v4H3zM12 16h9v4h-9z",
    show_desktop: "M3 4h18v13H3zM8 21h8m-4-4v4",
    clipboard_picker: "M8 5H5v16h14V5h-3M9 3h6v4H9zM8 12h8m-8 4h6",
    prev_tag: "M11 6l-6 6 6 6M19 6l-6 6 6 6",
    next_tag: "M5 6l6 6-6 6m8-12 6 6-6 6",
    control_center: "M3 7h3m5 0h10M3 17h10m5 0h3M6 5h5v4H6zM13 15h5v4h-5z",
    notification_center: "M5 10a7 7 0 0 1 14 0v4l2 3H3l2-3zM10 20q2 2 4 0",
    calendar: "M3 5h18v16H3zM7 3v4m10-4v4M3 10h18M8 15h2m4 0h2",
    prev_window: "M3 5h18v14H3zM15 12H9m3-3-3 3 3 3",
    next_window: "M3 5h18v14H3zM9 12h6m-3-3 3 3-3 3",
    togglemaximize: "M9 4H4v5m11-5h5v5M4 15v5h5m6 0h5v-5",
    minimize: "M5 20h14M12 4v11m-5-5 5 5 5-5",
    restore_preview: "M5 20h14M12 15V4m-5 5 5-5 5 5",
    togglefloating: "M3 7V4h4m10 0h4v3M3 17v3h4m10 0h4v-3M7 8h10v8H7z",
    zoom: "M3 4h18v16H3zM15 4v16m0-8h6M6 8h6V6m0 2v3",
    togglesticky: "M8 3h8l-1 7 4 4H5l4-4zM12 14v7",
    togglepip: "M3 4h18v16H3zM12 11h6v6h-6z",
    togglebar: "M3 4h18v16H3zM3 9h18M6 6.5h2",
    tile: "M3 4h18v16H3zM13 4v16m0-8h8",
    grid: "M3 4h18v16H3zM3 12h18M12 4v16",
    monocle: "M3 4h18v16H3zM3 8h18",
    float: "M3 4h12v10H3zM9 14v6h12V10h-6",
    scrolling: "M2 5h3v14H2m20 0h-3V5h3M8 5h8v14H8z",
    centered_master: "M3 4h18v16H3zM8 4v16m8-16v16M3 12h5m8 0h5",
    three_col: "M3 4h18v16H3zM9 4v16m6-16v16",
    bstack: "M3 4h18v16H3zM3 14h18m-9 0v6",
    lastlayout: "M4 5v6h6M4 11a8 8 0 1 1 2 7",
    layout_picker: "M3 5h6v6H3zM13 5h8M13 10h8M3 16h18m-18 4h18",
    prev_monitor: "M3 3h18v14H3zM8 21h8m-4-4v4M15 10H9l3-3m-3 3 3 3",
    next_monitor: "M3 3h18v14H3zM8 21h8m-4-4v4M9 10h6l-3-3m3 3-3 3",
    send_prev: "M9 7V4h12v16H9v-3m6-5H3l4-4m-4 4 4 4",
    send_next: "M15 7V4H3v16h12v-3m-6-5h12l-4-4m4 4-4 4",
    monitor_layout: "M2 4h12v12H2zM17 7h5v9h-5zM5 20h6m-3-4v4",
    left: "M3 4h18v16H3zM12 4v16M7 8v8",
    right: "M3 4h18v16H3zM12 4v16M17 8v8",
    "top-left": "M3 4h18v16H3zM12 4v8H3M6 8h3",
    "top-right": "M3 4h18v16H3zM12 4v8h9m-6-4h3",
    reset_layout_size: "M3 4h18v16H3zM12 4v16M6 12h3m6 0h3",
    toggle_tags_overview: "M3 4h7v7H3zM14 4h7v7h-7zM3 15h7v5H3zM14 15h7v5h-7z",
  };
  const moreKeys = byId("more-keys");
  const jwmToggle = byId("jwm-toggle");
  const jwmKeys = byId("jwm-keys");
  const jwmGroups = byId("jwm-groups");
  const toolTabs = byId("typing-edit");
  const typingTools = byId("typing-tools");
  const editLine = byId("edit-line");
  const bankKeys = byId("bank-keys");
  const basicKeys = byId("basic-keys");
  const switches = byId("key-switches");
  const shiftTap = byId("shift-tap");
  const pageKeys = [["Home", "行首"], ["End", "行尾"], ["PageUp", "上页", "PgUp"], ["PageDown", "下页", "PgDn"]];
  const editKeys = [
    ["Delete", "删除", "Del"], ["Ctrl+A", "全选"], ["Ctrl+C", "复制"],
    ["Ctrl+V", "粘贴"], ["Ctrl+Z", "撤销"], ["Ctrl+F", "查找"],
  ];
  const banks = {
    common: [...pageKeys, ...editKeys],
    edit: [
      ["Ctrl+ArrowLeft", "上一词", "Ctrl+←"], ["Ctrl+ArrowRight", "下一词", "Ctrl+→"],
      ["Ctrl+Backspace", "删词", "Ctrl+⌫"], ["Ctrl+S", "保存"], ...editKeys,
    ],
    move: [
      ...pageKeys, ["Tab", "制表"],
      ["ArrowLeft", "←", "向左"], ["ArrowUp", "↑", "向上"], ["ArrowDown", "↓", "向下"],
      ["ArrowRight", "→", "向右"], ["Enter", "回车"],
    ],
    shift: [
      ["Shift", "单按"], ["Shift+Tab", "反向", "⇧Tab"], ["Shift+Enter", "回车", "⇧Enter"],
      ["Shift+Home", "选到首", "⇧Home"], ["Shift+End", "选到尾", "⇧End"],
      ["Shift+ArrowLeft", "⇧ ←", "左选"], ["Shift+ArrowUp", "⇧ ↑", "上选"],
      ["Shift+ArrowDown", "⇧ ↓", "下选"], ["Shift+ArrowRight", "⇧ →", "右选"],
      ["Shift+Space", "空格", "⇧Space"],
    ],
    terminal: [
      ["Ctrl+Shift+C", "复制", "⌃⇧C"], ["Ctrl+Shift+V", "粘贴", "⌃⇧V"], ["Ctrl+L", "清屏"],
      ["Ctrl+R", "历史"], ["Ctrl+C", "中断"], ["Ctrl+A", "行首"], ["Ctrl+E", "行尾"],
      ["Ctrl+U", "删行首"], ["Tab", "补全"], ["Enter", "回车"],
    ],
    app: [
      ["Ctrl+X", "剪切"], ["Ctrl+Y", "重做"], ["Ctrl+Shift+Z", "重做", "⌃⇧Z"],
      ["Ctrl+W", "关标签"], ["Ctrl+T", "新标签"], ["Ctrl+Tab", "下标签", "⌃Tab"],
      ["Ctrl+Shift+Tab", "上标签", "⌃⇧Tab"], ["Alt+Left", "后退", "Alt+←"],
      ["Alt+Right", "前进", "Alt+→"], ["Ctrl+P", "打开"],
      ["Ctrl+K", "命令"], ["Ctrl+D", "多选/EOF"],
    ],
    fn: Array.from({ length: 12 }, (_, index) => {
      const name = "F" + (index + 1);
      return [name, name];
    }),
    digits: Array.from("1234567890", key => [key, key]),
    symbols: Array.from("/-_.:~|\\=@", key => [key, key]),
  };
  async function openTransferForPaste(hint) {
    const owner = session;
    if (!owner?.ready || !owner.services.clipboard) return;
    interrupt();
    typing.blur();
    info.showModal();
    await selectTab(byId("transfer-tab"), tool => tool?.focusCompose(hint));
    countdown();
  }
  async function quickPaste(intoLine = false) {
    const owner = session;
    if (!canControl() || !owner?.services.clipboard || owner.quickPasteAbort) return;
    if (composing) return notice("请先在手机上选词或取消拼音");
    const generation = owner.generation;
    const controller = owner.quickPasteAbort = new AbortController();
    const alive = () => session === owner && owner.generation === generation
      && !controller.signal.aborted && canControl();
    let text;
    try {
      if (typeof navigator.clipboard?.readText !== "function") throw new Error("unavailable");
      text = await navigator.clipboard.readText();
    } catch {
      if (owner.quickPasteAbort === controller) owner.quickPasteAbort = null;
      if (!controller.signal.aborted && session === owner && owner.generation === generation && canControl()) {
        await openTransferForPaste("浏览器未授予剪贴板读取权限，请在此粘贴后发到电脑");
      }
      return;
    }
    if (!alive()) {
      if (owner.quickPasteAbort === controller) owner.quickPasteAbort = null;
      return;
    }
    if (typeof text !== "string" || !text) {
      if (owner.quickPasteAbort === controller) owner.quickPasteAbort = null;
      return intoLine && controls.hasAttribute("data-line")
        ? updateLine("手机剪贴板为空") : notice("手机剪贴板为空");
    }
    if (intoLine && controls.hasAttribute("data-line")) {
      if (owner.quickPasteAbort === controller) owner.quickPasteAbort = null;
      const invalid = invalidText(text);
      if (invalid) return updateLine(invalid);
      const start = typing.selectionStart ?? typing.value.length;
      const end = typing.selectionEnd ?? typing.value.length;
      const next = typing.value.slice(0, start) + text + typing.value.slice(end);
      const nextInvalid = invalidText(next);
      if (nextInvalid) return updateLine(nextInvalid);
      typing.value = next;
      const caret = start + text.length;
      typing.setSelectionRange(caret, caret);
      updateLine();
      haptic(10);
      return;
    }
    if (text.includes("\0") || byteLength(text) > 32 * 1024) {
      if (owner.quickPasteAbort === controller) owner.quickPasteAbort = null;
      return notice("剪贴板文字超过 32 KiB 或包含不支持的字符");
    }
    try {
      const { code } = await post("/clipboard", owner, { op: "write", text }, false, controller.signal);
      if (!alive()) return;
      if (code === 200 || code === 204) {
        haptic(12);
        send({ type: "key", key: "Ctrl+V" });
        notice("已粘贴到电脑");
      } else {
        if (code === 401) return expired();
        const errors = {
          403: "这台电脑未授予剪贴板权限",
          413: "剪贴板文字超过 32 KiB",
          422: "剪贴板文字格式无效",
          423: "正在配对，请稍后重试",
          429: "上次剪贴板操作仍在进行，请稍候",
          503: "电脑暂时无法访问剪贴板",
        };
        notice(errors[code] || "剪贴板发送未送达");
      }
    } catch {
      if (alive()) notice("剪贴板发送中断，请重试");
    } finally {
      if (owner.quickPasteAbort === controller) owner.quickPasteAbort = null;
    }
  }
  function showBank(name) {
    stopRepeat();
    bankKeys.dataset.bank = name;
    for (const tab of toolTabs.querySelectorAll("[data-bank]")) {
      const selected = tab.dataset.bank === name;
      tab.setAttribute("aria-pressed", String(selected));
      if (selected) bankKeys.setAttribute("aria-label", tab.textContent);
    }
    bankKeys.replaceChildren();
    basicKeys.hidden = name !== "basic";
    bankKeys.hidden = name === "basic";
    if (bankKeys.hidden) return;
    if ((name === "edit" || name === "common") && session?.services.clipboard) {
      const button = document.createElement("button");
      button.type = "button";
      button.id = "quick-paste";
      button.className = "quick-paste";
      button.disabled = !session?.ready || !session.control;
      button.setAttribute("aria-label", "手机剪贴板一键粘贴到电脑");
      const title = document.createElement("span");
      title.textContent = "手机粘贴";
      const small = document.createElement("small");
      small.textContent = "发+Ctrl+V";
      button.append(title, small);
      button.addEventListener("click", () => quickPaste(false));
      bankKeys.append(button);
    }
    for (const [value, label, hint = value] of banks[name]) {
      const button = document.createElement("button");
      button.type = "button";
      button.dataset.key = value;
      const title = document.createElement("span");
      title.textContent = label;
      button.append(title);
      if (label !== value) {
        const small = document.createElement("small");
        small.textContent = hint;
        button.append(small);
        button.setAttribute("aria-label", label + " " + value);
      }
      bankKeys.append(button);
    }
  }
  // Keep the text field focused through a toolbar tap. Cancelling pointerdown
  // also suppresses the follow-up click on touch WebKit, including “键盘”.
  function keepTypingFocus(event) {
    if (document.activeElement === typing && event.target.closest("button")) event.preventDefault();
  }
  toolbar.addEventListener("mousedown", keepTypingFocus);
  toolTabs.addEventListener("mousedown", keepTypingFocus);
  toolTabs.addEventListener("click", event => {
    const name = event.target.closest("[data-bank]")?.dataset.bank;
    if (name && canControl()) showBank(name);
  });

  function keyPage(page) {
    stopRepeat();
    const extra = page === "extra";
    const native = page === "jwm";
    const writing = remote.hasAttribute("data-typing");
    // The same buttons keep their handlers and draft state as the dock
    // becomes a compact keyboard extension above the phone IME.
    if (writing && keyboard.parentElement !== basicKeys) {
      shiftTap.replaceWith(keyboard);
      typingTools.append(shiftTap);
    } else if (!writing && keyboard.parentElement !== switches) {
      keyboard.replaceWith(shiftTap);
      switches.prepend(keyboard);
    }
    const row = writing ? (extra ? toolTabs : typingTools) : switches;
    if (row !== editLine.parentElement) {
      if (writing) row.append(editLine);
      else keyboard.after(editLine);
    }
    remote.toggleAttribute("data-bank-open", extra);
    remote.toggleAttribute("data-native-open", native);
    typingTools.hidden = !writing || extra;
    toolTabs.hidden = !extra;
    if (extra) showBank(writing ? "edit" : "basic");
    else {
      bankKeys.hidden = true;
      bankKeys.replaceChildren();
      basicKeys.hidden = !writing;
    }
    jwmKeys.hidden = jwmGroups.hidden = !native;
    moreKeys.querySelector("span").textContent = extra ? "收起" : writing ? "更多" : "快捷键";
    moreKeys.setAttribute("aria-expanded", String(extra));
    jwmToggle.querySelector("span").textContent = native ? "收起" : "JWM";
    jwmToggle.setAttribute("aria-label", native ? "收起 JWM 快捷键" : "JWM 快捷键");
    fitSurface();
    jwmToggle.setAttribute("aria-expanded", String(native));
  }

  function selectKeyPage(page) {
    if (!canControl()) return;
    if (gesture || dragArmed) interrupt();
    if (page === "jwm") typing.blur();
    keyPage(page);
  }
  for (const [button, page, groups] of [[moreKeys, "extra", toolTabs], [jwmToggle, "jwm", jwmGroups]]) {
    button.addEventListener("click", event => {
      const open = button.getAttribute("aria-expanded") !== "true";
      selectKeyPage(open ? page : "basic");
      if (open && event.detail === 0 && document.activeElement !== typing) {
        groups.querySelector('[aria-pressed="true"]')?.focus({ preventScroll: true });
      }
    });
  }
  remote.addEventListener("keydown", event => {
    if (event.key !== "Escape" || event.defaultPrevented || !canControl() ||
        remote.matches("[data-typing], [data-focus]") || !event.target.closest("#controls, #tool-row")) return;
    const button = !toolTabs.hidden ? moreKeys : !jwmGroups.hidden ? jwmToggle : null;
    if (!button) return;
    event.preventDefault();
    selectKeyPage("basic");
    button.focus({ preventScroll: true });
  });

  function runShortcut(id) {
    if (!canControl()) return;
    if (gesture || dragArmed) interrupt();
    if (!send({ type: "jwm", action: id })) return;
    // Leave the arrows, keyboard, Esc and Enter ready for the open panel.
    if (["app_launcher", "window_switcher", "clipboard_picker", "control_center",
      "notification_center", "calendar", "layout_picker", "monitor_layout",
      "toggle_expose", "toggle_tags_overview", "restore_preview"].includes(id)) keyPage("extra");
  }

  function showGroup(group, selected) {
    for (const tab of jwmGroups.children) tab.setAttribute("aria-pressed", String(tab === selected));
    jwmKeys.setAttribute("aria-label", "JWM · " + group.title);
    jwmKeys.replaceChildren();
    for (const { id, label } of group.items) {
      const button = document.createElement("button");
      button.type = "button";
      button.dataset.action = id;
      button.disabled = !session.ready;
      if (/^tag[1-9]$/.test(id)) {
        button.className = "tag-number";
        button.setAttribute("aria-label", "工作区 " + label);
      } else if (typeof jwmIcons[id] === "string") {
        const icon = document.createElementNS("http://www.w3.org/2000/svg", "svg");
        const path = document.createElementNS(icon.namespaceURI, "path");
        icon.setAttribute("class", "icon");
        icon.setAttribute("viewBox", "0 0 24 24");
        icon.setAttribute("aria-hidden", "true");
        path.setAttribute("d", jwmIcons[id]);
        icon.append(path);
        button.append(icon);
      }
      button.append(label);
      button.addEventListener("click", () => runShortcut(id));
      jwmKeys.append(button);
    }
  }

  function setupShortcuts(groups) {
    keyPage("basic");
    jwmKeys.replaceChildren();
    jwmGroups.replaceChildren();
    const available = Array.isArray(groups) && groups.length > 0;
    jwmToggle.hidden = byId("jwm-help").hidden = !available;
    const help = byId("swipe-help");
    help.hidden = !available || !session.swipes;
    help.replaceChildren();
    if (!available) return;
    if (session.swipes) {
      const arrow = { left: "←", right: "→", up: "↑", down: "↓" };
      for (const n of [3, 4, 5]) {
        const items = session.swipes.bindings.filter(b => b.fingers === n);
        if (items.length) help.append(n + " 指  " + items.map(b => arrow[b.direction] + " " + b.label).join("　"),
          document.createElement("br"));
      }
      help.append("一起滑动，看到提示后松手执行，滑回起点取消。");
    }
    for (const group of groups) {
      const tab = document.createElement("button");
      tab.type = "button";
      tab.textContent = group.title;
      tab.setAttribute("aria-controls", "jwm-keys");
      tab.addEventListener("click", () => {
        if (canControl()) showGroup(group, tab);
      });
      jwmGroups.append(tab);
    }
    showGroup(groups[0], jwmGroups.firstElementChild);
  }
  function key(value) {
    if (composing) return notice("请先在手机上选词或取消拼音");
    send({ type: "key", key: value });
  }
  shiftTap.addEventListener("click", () => key("Shift"));
  const symbols = byId("symbols");
  function showSymbols(active) {
    const labels = active ? ["/", "-", "_", ".", ":"] : ["1", "2", "3", "4", "5"];
    typingTools.querySelectorAll("[data-key]").forEach((button, index) => {
      button.textContent = button.dataset.key = labels[index];
    });
    symbols.textContent = active ? "123" : "符号";
    symbols.setAttribute("aria-pressed", String(active));
  }
  symbols.addEventListener("click", () => showSymbols(symbols.getAttribute("aria-pressed") !== "true"));

  // Repeat complete taps. Never hold a desktop key across HTTP requests or
  // build up a tail of deletions that would continue after the finger lifts.
  let repeating, suppressClick;
  function stopRepeat() {
    clearTimeout(repeating?.timer);
    repeating = null;
  }
  function startRepeat(button, pointer) {
    const hold = repeating = { button, pointer };
    const tick = () => {
      if (repeating !== hold || !canControl() || !button.getClientRects().length) return stopRepeat();
      if (!session.sending && !session.queue.length) {
        suppressClick = button;
        key(button.dataset.key);
      }
      hold.timer = setTimeout(tick, 90);
    };
    hold.timer = setTimeout(tick, 390);
  }
  const controls = byId("controls");
  controls.addEventListener("mousedown", keepTypingFocus);
  const repeatKeys = new Set(["Backspace", "Delete", "ArrowLeft", "ArrowRight", "ArrowUp", "ArrowDown",
    "Shift+ArrowLeft", "Shift+ArrowRight", "Shift+ArrowUp", "Shift+ArrowDown"]);
  controls.addEventListener("pointerdown", event => {
    const button = event.target.closest("button");
    if (!button) return;
    stopRepeat();
    suppressClick = null;
    if (!composing && canControl() && event.isPrimary && event.button === 0 && repeatKeys.has(button.dataset.key)) {
      button.setPointerCapture(event.pointerId);
      startRepeat(button, event.pointerId);
    }
  });
  controls.addEventListener("pointermove", event => {
    if (repeating?.pointer !== event.pointerId) return;
    const box = repeating.button.getBoundingClientRect();
    if (event.clientX < box.left || event.clientX > box.right ||
        event.clientY < box.top || event.clientY > box.bottom) {
      suppressClick = repeating.button;
      stopRepeat();
    }
  });
  for (const type of ["pointerup", "pointercancel", "lostpointercapture"]) {
    controls.addEventListener(type, event => {
      if (repeating?.pointer === event.pointerId) stopRepeat();
    });
  }
  controls.addEventListener("click", event => {
    const button = event.target.closest("[data-key]");
    if (!button) return;
    if (suppressClick !== button || event.detail === 0) key(button.dataset.key);
    suppressClick = null;
  });
  keyboard.addEventListener("click", () => {
    if (!canControl()) return;
    if (gesture || dragArmed) interrupt();
    if (document.activeElement === typing) typing.blur();
    else {
      typing.focus({ preventScroll: true });
      if (session.unicode && !session.imeHintShown) {
        session.imeHintShown = true;
        notice("手机选词后发送");
      }
    }
  });

  // A sentinel lets soft keyboards delete backwards even after we consume a key.
  const sentinel = "\u200b";
  const preedit = byId("preedit");
  const liveLabel = typing.getAttribute("aria-label");
  const lineMeta = byId("line-meta");
  const lineEnter = byId("line-enter");
  const sendLine = byId("send-line");
  const cancelLine = byId("cancel-line");
  let pendingLine = null;
  let pendingLineEnter = false;
  let lineAppendEnter = false;
  let lineUnconfirmed = false;
  let composing = false;
  let beforeComposition = null;
  let committed = null;
  let finishing = null;
  // Browsers can synchronously commit raw Pinyin while blurring, before
  // focus actually changes. Wait one task to distinguish that from a real
  // selection. Keep the pre-edit snapshot until then in line mode.
  function deferComposition(text) {
    finishing = { text, timer: setTimeout(finishComposition, 0) };
  }
  function cancelComposition() {
    clearTimeout(finishing?.timer);
    finishing = null;
  }
  function finishComposition() {
    if (!finishing) return;
    const { text } = finishing;
    cancelComposition();
    beforeComposition = null;
    if (text) sendText(text);
  }
  function resetTyping() {
    cancelComposition();
    composing = false;
    beforeComposition = null;
    committed = null;
    preedit.hidden = true;
    preedit.textContent = "";
    typing.value = document.activeElement === typing ? sentinel : "";
  }
  // Keep one interrupted line in this live session only. Never put it in
  // browser storage, the page URL or the automatic reconnect queue.
  function setDraft(draft) {
    session.draft = draft;
    editLine.querySelector("span").textContent = draft ? "草稿" : "整行";
    editLine.setAttribute("aria-label", draft ? "恢复整行草稿" : "整行编辑后发送");
    editLine.toggleAttribute("data-draft", !!draft);
  }
  function lineSnapshot() {
    return { text: typing.value, start: typing.selectionStart, end: typing.selectionEnd, scroll: typing.scrollTop };
  }
  function saveInterruptedLine() {
    if (!session?.control || session.draft || !controls.hasAttribute("data-line")) return;
    // Never recover unconfirmed Pinyin from the middle of an IME session.
    const snapshot = beforeComposition || lineSnapshot();
    if (!snapshot.text || textLength(snapshot.text) > session.textLimit) return;
    // Closing the editor does not cancel a queued send. Retain its identity
    // until it is acknowledged or actually dropped by interrupt().
    setDraft({ ...snapshot, pending: pendingLine, uncertain: lineUnconfirmed });
  }
  // Keep the focused input in place on iOS. In line mode the browser owns
  // all editing, including selection, paste and IME events, until submission.
  function lineMode(active) {
    keyPage("basic");
    const draft = active && session.draft;
    pendingLine = draft?.pending || null;
    if (!pendingLine) pendingLineEnter = false;
    lineUnconfirmed = !!draft?.uncertain;
    remote.toggleAttribute("data-line-open", active);
    controls.toggleAttribute("data-line", active);
    lineMeta.hidden = !active;
    typing.setAttribute("aria-label", active ? (lineAppendEnter ? "编辑单行文字，发送时附加回车" : "编辑单行文字，发送时不附加回车") : liveLabel);
    typing.placeholder = active ? "输入或粘贴一行文字" : "";
    typing.setAttribute("enterkeyhint", active ? "send" : "enter");
    resetTyping();
    if (active) {
      typing.value = draft?.text || "";
      if (draft) {
        typing.setSelectionRange(draft.start, draft.end);
        setDraft(null);
      }
      typing.setAttribute("aria-describedby", "line-feedback line-count");
      updateLine();
      if (draft) typing.scrollTop = draft.scroll;
    } else {
      typing.style.removeProperty("height");
      typing.removeAttribute("aria-describedby");
      typing.removeAttribute("aria-invalid");
    }
  }
  // Soft wrap for review without inserting a line break in the payload.
  function fitLine() {
    if (!controls.hasAttribute("data-line")) return;
    const scroll = typing.scrollTop;
    typing.style.height = "auto";
    typing.style.height = typing.scrollHeight + typing.offsetHeight - typing.clientHeight + "px";
    typing.scrollTop = typing.selectionStart === typing.value.length ? typing.scrollHeight : scroll;
  }
  let lineWidth = 0;
  new ResizeObserver(([entry]) => {
    if (lineWidth === entry.contentRect.width) return;
    lineWidth = entry.contentRect.width;
    // Resizing this same textarea within its observer can interrupt
    // delivery of the desktop's resize during keyboard rotation.
    if (controls.hasAttribute("data-line")) requestAnimationFrame(fitLine);
  }).observe(typing);
  function invalidText(text) {
    if (/[\r\n\t]/.test(text)) return "请一次粘贴一行，不含换行或制表符";
    if (!session.unicode && /[^ -~]/.test(text)) return "请更新电脑端，或点“中/英”用电脑拼音输入";
    if (/[\x00-\x1f\x7f-\x9f\u061c\u200b-\u200f\u2028-\u202e\u2060-\u206f\ud800-\udfff\ufeff\ufffd]/u.test(text)) {
      return "请移除换行、控制符或不可见字符";
    }
    if (textLength(text) > session.textLimit) return "每次最多 " + session.textLimit + " 个字符";
    return "";
  }
  function updateLine(error = "") {
    if (!session || !controls.hasAttribute("data-line")) return;
    const text = typing.value;
    const invalid = invalidText(text);
    const busy = !!pendingLine;
    byId("line-count").textContent = textLength(text) + "/" + session.textLimit;
    if (!error && lineUnconfirmed) error = "上次发送未确认，请先核对电脑画面";
    byId("line-feedback").textContent = busy ? "等待电脑确认…" : composing ? "请在手机上选词"
      : invalid || error || (lineAppendEnter ? "发送文字并按回车" : "只发送文字，不按回车");
    lineEnter.setAttribute("aria-pressed", String(lineAppendEnter));
    lineEnter.disabled = busy;
    linePaste.disabled = busy || composing;
    lineMeta.toggleAttribute("data-error", !busy && !!(invalid || error));
    typing.setAttribute("aria-invalid", String(!!invalid));
    sendLine.disabled = busy || composing || !text || !!invalid;
    cancelLine.disabled = busy;
    fitLine();
  }
  function finishLine(action, code) {
    const appendEnter = pendingLineEnter;
    pendingLine = null;
    pendingLineEnter = false;
    lineUnconfirmed = !code || code >= 500;
    if (code === 204) {
      if (typing.value === action.text && !composing) lineMode(false);
      else updateLine();
      if (appendEnter && canControl()) send({ type: "key", key: "Enter" });
    } else {
      updateLine(code === 422 ? "请核对电脑输入，检查键盘布局或分段发送" : "未确认发送，请检查电脑画面");
    }
  }
  function submitLine() {
    if (!canControl() || !controls.hasAttribute("data-line") || composing || pendingLine) return;
    if (!typing.value || invalidText(typing.value)) return updateLine();
    // Keep an explicit line distinct from live typing, even behind a slow
    // request. Only its own acknowledgement can clear the matching draft.
    pendingLine = { type: "text", text: typing.value };
    pendingLineEnter = lineAppendEnter;
    if (!send(pendingLine)) {
      pendingLine = null;
      pendingLineEnter = false;
    }
    updateLine();
  }
  function openEditor() {
    if (!canControl() || composing) return;
    finishComposition();
    typing.focus({ preventScroll: true });
    lineMode(true);
  }
  linePaste.addEventListener("click", () => {
    if (pendingLine || !controls.hasAttribute("data-line")) return;
    quickPaste(true);
  });
  lineEnter.addEventListener("click", () => {
    if (pendingLine || !controls.hasAttribute("data-line")) return;
    lineAppendEnter = !lineAppendEnter;
    typing.setAttribute("aria-label", lineAppendEnter ? "编辑单行文字，发送时附加回车" : "编辑单行文字，发送时不附加回车");
    updateLine();
  });
  editLine.addEventListener("click", openEditor);
  cancelLine.addEventListener("click", () => lineMode(false));
  sendLine.addEventListener("click", submitLine);
  function fitKeyboard() {
    const viewport = window.visualViewport;
    if (!viewport || Math.abs(viewport.scale - 1) >= .02 || !viewport.height) return;
    // Some mobile keyboards cover the layout viewport. Use the same
    // visible area for pairing, the session sheet and the remote IME.
    const body = document.body;
    const covered = viewport.height < innerHeight - 1;
    body.toggleAttribute("data-keyboard-overlay", covered);
    if (covered) {
      body.style.setProperty("--keyboard-height", viewport.height + "px");
      body.style.setProperty("--keyboard-top", viewport.offsetTop + "px");
    } else {
      body.style.removeProperty("--keyboard-height");
      body.style.removeProperty("--keyboard-top");
    }
    if (info.open && document.activeElement?.matches("#session-pages :is(input, textarea)")) {
      document.activeElement.scrollIntoView({ block: "nearest" });
    }
  }
  window.visualViewport?.addEventListener("resize", fitKeyboard);
  window.visualViewport?.addEventListener("scroll", fitKeyboard);
  typing.addEventListener("focus", () => {
    if (session?.ready && !fillCenter && !panMode) {
      const { lastTarget } = session, image = imageBounds();
      let target = cursor || viewCenter;
      if (!cursor && lastTarget && performance.now() - lastTarget.time < 8000) {
        // A recent tap can belong to a different window after a pan.
        // Keep the new view if the user moved that field off screen.
        const view = stage.getBoundingClientRect();
        const x = image.left + lastTarget.x * image.width, y = image.top + lastTarget.y * image.height;
        if (x >= view.left && x <= view.right && y >= view.top && y <= view.bottom) target = lastTarget;
      }
      if (target) keyboardView = { factor, target, width: image.width };
      byId("notice").hidden = mark.hidden = true;
    }
    remote.toggleAttribute("data-typing", true);
    keyPage("basic");
    fitKeyboard();
    resetTyping();
    showSymbols(false);
    keyboard.setAttribute("aria-pressed", "true");
  });
  typing.addEventListener("blur", () => {
    saveInterruptedLine();
    remote.removeAttribute("data-typing");
    if (keyboardView) {
      const original = keyboardView.factor;
      keyboardView = null;
      if (session) setZoom(original, { anchor: cursor || resizeCenter, refit: true });
    }
    stopRepeat();
    lineMode(false);
    keyboard.setAttribute("aria-pressed", "false");
  });
  const navigation = new Set(["Enter", "Backspace", "Delete", "Escape", "Tab",
    "ArrowUp", "ArrowDown", "ArrowLeft", "ArrowRight", "Home", "End", "PageUp", "PageDown",
    "F1", "F2", "F3", "F4", "F5", "F6", "F7", "F8", "F9", "F10", "F11", "F12"]);
  typing.addEventListener("keydown", event => {
    if (composing || event.isComposing || event.keyCode === 229 || event.metaKey) return;
    let name = event.key;
    if (controls.hasAttribute("data-line")) {
      if (event.altKey) return;
      if (name === "Escape" || name === "Enter") {
        event.preventDefault();
        if (name === "Escape" && !pendingLine) lineMode(false);
        else if (!event.repeat) submitLine();
      }
      return;
    }
    if (event.altKey) {
      if (event.ctrlKey || event.shiftKey) return;
      if (name === "ArrowLeft") name = "Alt+Left";
      else if (name === "ArrowRight") name = "Alt+Right";
      else return;
    } else if (event.ctrlKey) {
      if (event.shiftKey) {
        if (/^[cvz]$/i.test(name)) name = "Ctrl+Shift+" + name.toUpperCase();
        else if (name === "Tab") name = "Ctrl+Shift+Tab";
        else return;
      } else {
        if (name === " ") name = "Space";
        else if (/^[acdefklprstuvwxyz]$/i.test(name)) name = name.toUpperCase();
        else if (!["ArrowLeft", "ArrowRight", "Backspace", "Tab"].includes(name)) return;
        name = "Ctrl+" + name;
      }
    } else if (event.shiftKey) {
      name = "Shift+" + (name === " " ? "Space" : name);
      if (!banks.shift.some(([shortcut]) => shortcut === name)) return;
    } else if (!navigation.has(name)) return;
    event.preventDefault();
    if (!event.repeat || repeatKeys.has(name) && !session?.sending) key(name);
  });
  function sendText(text) {
    if (!canControl() || !text) return;
    const error = invalidText(text);
    if (error) return notice(error);
    send({ type: "text", text });
  }
  typing.addEventListener("paste", event => {
    // Validate before a single-line input silently strips newlines.
    if (!event.clipboardData) return;
    const text = event.clipboardData.getData("text/plain");
    if (controls.hasAttribute("data-line")) {
      if (/[\r\n\t]/.test(text)) {
        event.preventDefault();
        updateLine(invalidText(text));
      }
      return;
    }
    event.preventDefault();
    if (!composing) sendText(text);
  });
  typing.addEventListener("compositionstart", () => {
    if (!canControl() || document.activeElement !== typing) return;
    finishComposition();
    stopRepeat();
    if (controls.hasAttribute("data-line")) beforeComposition = lineSnapshot();
    composing = true;
    committed = null;
    updateLine();
  });
  typing.addEventListener("compositionupdate", event => {
    if (!composing || controls.hasAttribute("data-line")) return;
    preedit.textContent = event.data;
    preedit.hidden = !event.data;
    byId("notice").hidden = true;
  });
  typing.addEventListener("compositionend", event => {
    if (!composing) return;
    if (controls.hasAttribute("data-line")) {
      composing = false;
      deferComposition();
      updateLine();
      return;
    }
    resetTyping();
    // Only the confirmed candidate goes over the wire. An empty end
    // cancels the composition, even if the field still contains Pinyin.
    const text = event.data;
    if (!text) return;
    const commit = committed = { text, immediate: true };
    setTimeout(() => { commit.immediate = false; }, 0);
    setTimeout(() => { if (committed === commit) committed = null; }, 150);
    deferComposition(text);
  });
  function editKey(type) {
    if (type === "insertLineBreak" || type === "insertParagraph") return "Enter";
    if (type === "deleteContentForward") return "Delete";
    if (type === "deleteWordBackward") return "Ctrl+Backspace";
    if (type === "deleteContentBackward") return "Backspace";
  }
  typing.addEventListener("beforeinput", event => {
    if (composing || event.isComposing || !event.cancelable) return;
    const name = editKey(event.inputType);
    if (controls.hasAttribute("data-line")) {
      if (name === "Enter") {
        event.preventDefault();
        submitLine();
      }
      return;
    }
    if (name) {
      event.preventDefault();
      key(name);
    }
  });
  typing.addEventListener("input", event => {
    if (controls.hasAttribute("data-line")) return updateLine();
    if (composing || event.isComposing) return;
    const text = typing.value.replace(/^\u200b/, "");
    // Some keyboards emit a second final input after compositionend. Allow
    // an intentional repeat from the next keystroke or composition.
    const echo = committed && (committed.immediate || !event.inputType || event.inputType === "insertFromComposition"
      || event.inputType === "insertCompositionText") && (committed.text === event.data || committed.text === text);
    if (echo && document.activeElement === typing) {
      // Consume only the echo. The original commit still needs its blur check.
      typing.value = sentinel;
      committed = null;
      return;
    }
    if (document.activeElement === typing) finishComposition();
    resetTyping();
    if (document.activeElement !== typing) return;
    const name = editKey(event.inputType);
    if (name) return key(name);
    if (!event.inputType?.startsWith("delete")) sendText(text);
  });

  function dismissPhoneLayer() {
    if (info.open) {
      info.close();
      return true;
    }
    if (locating) {
      finishLocate();
      return true;
    }
    if (remote.hasAttribute("data-typing")) {
      typing.blur();
      return true;
    }
    if (!toolTabs.hidden || !jwmGroups.hidden) {
      selectKeyPage("basic");
      return true;
    }
    if (remote.hasAttribute("data-focus")) {
      setFocusMode(false);
      return true;
    }
    if (dragArmed) {
      armDrag(false);
      return true;
    }
    if (panMode) {
      setPanMode(false);
      return true;
    }
    if (factor > 1) {
      setZoom(1);
      return true;
    }
    return false;
  }
  window.addEventListener("popstate", event => {
    if (location.hash || !session) return;
    if (!event.state?.jwmPhone && dismissPhoneLayer()) {
      try { history.pushState({ jwmPhone: true }, "", location.pathname); } catch {}
    }
  });

  window.addEventListener("blur", interrupt);
  window.addEventListener("resize", () => {
    finishLocate();
    if (gesture) interrupt();
  });
  new ResizeObserver(fitSurface).observe(outerStage);
  new ResizeObserver(() => {
    finishLocate();
    if (session?.monitor) fitDisplay();
    refreshZoomButtons();
    if (factor === 1 && !fillCenter && !cursor && !keyboardView) return;
    if (gesture) interrupt();
    refitZoom();
  }).observe(stage);
  document.addEventListener("visibilitychange", () => {
    if (document.hidden) lockField.value = "";
    if (!session) return;
    clearTimeout(session.timer);
    if (document.hidden) {
      pause();
      state("paused", "已暂停");
    } else {
      acquireWakeLock();
      state("connecting", "正在连接");
      poll(session);
    }
  });
  const disconnect = () => end(session?.remembered ? "已断开，配对已保留。" : "已断开，请在电脑上开启新会话", true);
  byId("disconnect").addEventListener("click", () => {
    // A soft keyboard can still be editing the line when the button is tapped.
    typing.blur();
    if (session?.draft && !window.confirm("断开连接会丢弃整行草稿。仍要断开吗？")) return;
    disconnect();
  });
  window.addEventListener("pagehide", () => {
    pageVersion++;
    if (lockTicket) savedPage("请重新连接以解锁电脑。");
    forgetInvitation();
    byId("pin").value = "";
    if (!session && byId("pair-form").hasAttribute("aria-busy")) {
      if (byId("pin").hidden) savedPage("请重新连接，或扫描电脑上的新二维码。");
      else finished("配对已中断，请在电脑端重新开启共享。");
    }
    disconnect();
  });

  if (location.pathname === "/connect" || location.pathname === "/connect/") {
    // A scanner may open the invitation in an already open bookmark tab.
    window.addEventListener("hashchange", () => {
      if (location.hash.startsWith("#pair=")) location.reload();
    });
    invitation = /^#pair=([a-f0-9]{64})$/.exec(location.hash)?.[1];
    if (location.hash || location.pathname !== "/connect") history.replaceState(null, "", "/connect");
    // A temporary PIN page is never an install target. Drop the QR fragment
    // before advertising a clean, reusable start URL to the browser.
    const manifest = document.createElement("link");
    manifest.rel = "manifest";
    manifest.href = "/app.webmanifest";
    document.head.append(manifest);
    if (invitation) invitationTimer = setTimeout(() => {
      forgetInvitation();
      if (!session && !byId("connect").disabled) savedPage("请扫描电脑上的新二维码。");
    }, 120000);
    connectDevice();
  }
})();
