/* Browser controller. Only the single-use enrollment QR uses a URL fragment. */
(() => {
  "use strict";
  const byId = id => document.getElementById(id);
  const screen = byId("screen");
  const stage = byId("stage");
  const zoom = byId("zoom");
  const magnification = byId("magnification");
  const trackpad = byId("trackpad");
  const aim = byId("aim");
  let cursor = null;
  const typing = byId("typing");
  const keyboard = byId("keyboard");
  const status = byId("status");
  const info = byId("session-info");
  const saveData = byId("save-data");
  const recovery = byId("recovery");
  const retry = byId("retry");
  let session = null;

  async function post(path, owner, data) {
    const headers = { "Content-Type": "application/json" };
    if (owner) headers.Authorization = "Bearer " + owner.token;
    // Confirm only an image we decoded. Zero requests a full image after
    // reconnect, visibility changes or a missing revision.
    if (path === "/frame") headers["X-JWM-Frame"] = (owner.ready && owner.frameId) || "0";
    const controller = new AbortController();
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
      clearTimeout(timer);
    }
  }

  function state(name, message) {
    document.body.dataset.state = name;
    status.textContent = message;
  }

  function notice(message) {
    const owner = session;
    if (!owner.ready) return;
    clearTimeout(owner.noticeTimer);
    status.textContent = message;
    owner.noticeTimer = setTimeout(() => {
      if (session === owner && owner.ready) status.textContent = "已连接";
    }, 2200);
  }

  function finished(message) {
    byId("remote").hidden = true;
    byId("pair").hidden = false;
    byId("pair-error").textContent = message;
    byId("pin").disabled = true;
    byId("connect").disabled = true;
    byId("connect").textContent = "连接已结束";
    state("ended", "已断开");
  }

  function end(message, disconnect = false) {
    const owner = session;
    if (!owner) return;
    session = null;
    clearTimeout(owner.timer);
    clearTimeout(owner.bookmarkTimer);
    byId("bookmark-hint").hidden = true;
    clearTimeout(owner.noticeTimer);
    clearTimeout(owner.clock);
    info.close();
    resetGesture();
    setTrackpad(false);
    setZoom(1);
    zoom.disabled = true;
    owner.queue.length = 0;
    typing.blur();
    screen.removeAttribute("src");
    if (owner.url) URL.revokeObjectURL(owner.url);
    finished(message);
    if (owner.remembered) {
      savedPage(disconnect ? "已断开，配对已保留。" : "会话已结束，可重新连接。", owner.remembered);
      recovery.hidden = true;
    }
    if (disconnect) post("/disconnect", owner).catch(() => {});
  }

  function permissions(allowed) {
    session.control = allowed;
    document.body.dataset.mode = allowed ? "control" : "view";
    byId("access").textContent = allowed ? "可控制" : "仅查看";
    trackpad.closest("label").hidden = !allowed;
    trackpad.disabled = !allowed || !session.ready;
    setTrackpad(false);
    byId("controls").hidden = !allowed;
    if (!allowed) typing.blur();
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
    if (seconds) session.clock = setTimeout(countdown, 1000);
  }

  byId("details").addEventListener("click", () => {
    if (!session) return;
    interrupt();
    typing.blur();
    info.showModal();
    countdown();
  });
  byId("close-info").addEventListener("click", () => info.close());
  info.addEventListener("close", () => clearTimeout(session?.clock));

  function ready(value) {
    session.ready = value;
    zoom.disabled = !value;
    trackpad.disabled = !value || !session.control;
    aim.hidden = !value || !cursor;
    if (value && cursor) moveAim();
    for (const button of document.querySelectorAll("#controls button")) button.disabled = !value;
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
        const request = value ? store.put(value, machine) : store.get(machine);
        tx.oncomplete = () => resolve(request.result);
        tx.onabort = () => reject(new Error());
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
      await useStore({ key: keys.privateKey, public_key: Array.from(new Uint8Array(raw)) });
      return await useStore();
    } finally {
      db.close();
    }
  }

  function pinVisible(show) {
    byId("pin").hidden = !show;
    document.querySelector('label[for="pin"]').hidden = !show;
    byId("pin").disabled = !show;
  }

  function savedPage(message, name) {
    pinVisible(false);
    byId("pair-title").textContent = name || "连接到电脑";
    byId("pair-error").textContent = message;
    byId("connect").textContent = "重新连接";
    byId("connect").disabled = false;
    document.querySelector(".privacy").textContent = "请保持电脑上的手机共享开启，用同一浏览器打开此书签。";
  }

  async function connectDevice(invitation) {
    const form = byId("pair-form");
    const button = byId("connect");
    const error = byId("pair-error");
    if (session || button.disabled) return;
    button.disabled = true;
    form.setAttribute("aria-busy", "true");
    pinVisible(false);
    error.textContent = invitation ? "正在配对这台电脑…" : "正在检查已保存的配对…";
    let enrolled = false;
    try {
      const { code, data } = await post("/challenge");
      if (code !== 200 || !/^[a-f0-9]{64}$/.test(data?.machine) ||
          !/^jwm-phone-v1:[a-f0-9]{64}:[a-f0-9]{64}$/.test(data.challenge) ||
          !data.challenge.startsWith("jwm-phone-v1:" + data.machine + ":")) {
        savedPage("此入口未启用持久配对，请检查电脑端的共享方式。");
        return;
      }
      enrolled = data.enrolled;
      if (!enrolled && !invitation) {
        pinVisible(true);
        button.textContent = "临时连接";
        error.textContent = "";
        document.querySelector(".privacy").textContent = "扫描电脑上的二维码可记住此设备。输入配对码仅连接一次。";
        return;
      }
      let device;
      try {
        device = await phoneKey(data.machine, !enrolled);
      } catch {
        if (enrolled) {
          savedPage("浏览器无法读取配对，请允许网站存储并退出无痕模式。");
        } else {
          pinVisible(true);
          button.textContent = "临时连接";
          error.textContent = "浏览器无法保存配对。可用配对码临时连接，或换用支持网站存储的浏览器扫码。";
        }
        return;
      }
      if (!device) {
        savedPage("此电脑已与其他浏览器配对。请使用原浏览器，或先在电脑端移除配对。");
        return;
      }
      const signature = await crypto.subtle.sign(
        { name: "ECDSA", hash: "SHA-256" }, device.key, new TextEncoder().encode(data.challenge));
      const proof = {
        challenge: data.challenge, public_key: device.public_key,
        signature: Array.from(new Uint8Array(signature)),
      };
      if (!enrolled) proof.invitation = invitation;
      const result = await post("/pair", null, proof);
      if (result.code !== 200 || !result.data?.token || !result.data.remembered) {
        savedPage(enrolled ? "配对验证失败，请在电脑上检查已保存的手机。" : "二维码已失效，请扫描电脑上的新二维码。");
        return;
      }
      connected(result.data);
    } catch {
      savedPage("暂时无法连接，请检查网络和电脑端共享状态。");
    } finally {
      button.disabled = false;
      form.removeAttribute("aria-busy");
    }
  }

  function connected(data) {
    if (data.remembered) {
      document.title = data.remembered + " · JWM Remote";
      byId("device-hint").hidden = false;
      byId("device-hint").textContent = "已配对 " + data.remembered + "。收藏此页，下次直接打开即可连接。";
    }
    session = {
      remembered: data.remembered, token: data.token, queue: [], failures: 0, generation: 0,
      imageBytes: 0, unchanged: 0,
      until: Date.now() + data.session_seconds * 1000,
    };
    byId("route").textContent = data.relayed ? "公网中继" : "直连";
    byId("idle-hint").textContent = `${data.idle_seconds} 秒未收到手机请求将自动断开。`;
    saveData.checked = false;
    permissions(data.allow_input === true);
    ready(false);
    byId("pair").hidden = true;
    byId("remote").hidden = false;
    state("connecting", "正在连接");
    poll(session);
  }

  document.body.dataset.state = "pairing";
  byId("pair-form").addEventListener("submit", async event => {
    event.preventDefault();
    const button = byId("connect");
    const pin = byId("pin");
    const error = byId("pair-error");
    if (session || button.disabled) return;
    if (pin.hidden) return connectDevice();
    if (!/^[0-9]{8}$/.test(pin.value)) {
      error.textContent = "请输入电脑上显示的 8 位配对码";
      return;
    }
    button.disabled = true;
    byId("pair-form").setAttribute("aria-busy", "true");
    error.textContent = "正在配对…";
    pin.blur();
    const request = post("/pair", null, { pin: pin.value });
    pin.value = "";
    try {
      const { code, data } = await request;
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

  async function display(owner, blob, current) {
    const image = new Image();
    const url = URL.createObjectURL(blob);
    try {
      image.src = url;
      await image.decode();
      if (!current()) return;
      const resized = owner.width !== image.width || owner.height !== image.height;
      if (owner.url && resized) interrupt();
      screen.src = url;
      if (owner.url) URL.revokeObjectURL(owner.url);
      owner.url = url;
      owner.width = image.width;
      owner.height = image.height;
      if (resized) byId("resolution").textContent = `${image.width} × ${image.height}`;
      if (resized && factor > 1) setZoom(factor, panX, panY);
      else if (resized && cursor) moveAim();
    } finally {
      if (owner.url !== url) URL.revokeObjectURL(url);
    }
  }

  // After a run of unchanged images, give quiet desktops longer between
  // requests. An acknowledged input wakes the timer without overlapping
  // another request, postponing a closer deadline or bypassing data saving.
  const activeDelay = 110;
  function schedule(owner, delay) {
    clearTimeout(owner.timer);
    owner.due = performance.now() + delay;
    owner.timer = setTimeout(() => poll(owner), delay);
  }

  function wake(owner) {
    if (!owner.ready || document.hidden) return;
    owner.unchanged = 0;
    if (!saveData.checked && !owner.polling && owner.due > performance.now() + activeDelay) {
      schedule(owner, activeDelay);
    }
  }

  saveData.addEventListener("change", () => {
    if (session && !saveData.checked) wake(session);
  });

  // Only one frame request or decode at a time. Never replay input on reconnect.
  async function poll(owner) {
    if (owner.polling || document.hidden || session !== owner) return;
    owner.polling = true;
    retry.disabled = true;
    const generation = owner.generation;
    const current = () => session === owner && generation === owner.generation && !document.hidden;
    let backoff;
    try {
      const start = performance.now();
      const { code, data, frameId } = await post("/frame", owner);
      if (!current()) return;
      if (code === 401) return end("连接已过期，请在电脑上重新开启连接");
      owner.requestMs = Math.round(performance.now() - start);
      if (code === 200) {
        owner.imageBytes += data.size;
        await display(owner, data, current);
      } else if (code !== 204) throw new Error();
      if (!current()) return;
      if (code === 200) owner.frameId = frameId;
      owner.unchanged = code === 204 && owner.ready && owner.frameId ? owner.unchanged + 1 : 0;
      owner.failures = 0;
      // A 204 cannot tell us whether a frame was lost. Wait for a new image
      // before allowing gestures against a previously interrupted desktop.
      if (!owner.ready && code === 200) {
        ready(true);
        recovery.hidden = true;
        state("connected", "已连接");
        if (owner.remembered && !owner.bookmarkTimer) {
          byId("bookmark-hint").hidden = false;
          owner.bookmarkTimer = setTimeout(() => { byId("bookmark-hint").hidden = true; }, 3500);
        }
      } else if (!owner.ready && !recovery.hidden) {
        byId("recovery-message").textContent = "网络已恢复，正在等待最新画面";
      }
    } catch {
      if (!current()) return;
      pause();
      if (++owner.failures >= 12) return end("连接已中断，请检查电脑端服务", true);
      state("retrying", "正在重连");
      recovery.hidden = false;
      byId("recovery-message").textContent = "画面已暂停，正在自动重连…";
      backoff = Math.min(3000, 400 * owner.failures);
    } finally {
      owner.polling = false;
      retry.disabled = false;
      const delay = saveData.checked ? 500 : owner.unchanged >= 10 ? 350 : activeDelay;
      if (session === owner && !document.hidden) schedule(owner, backoff ?? delay);
    }
  }

  function retryNow() {
    if (!session || recovery.hidden || session.polling || document.hidden) return;
    clearTimeout(session.timer);
    poll(session);
  }
  retry.addEventListener("click", retryNow);
  window.addEventListener("online", retryNow);

  const canControl = () => session?.ready && session.control && !document.hidden && !info.open;

  // Preserve edge ordering even on a slow connection. Only adjacent motion can merge.
  function send(action) {
    if (!canControl()) return;
    const queue = session.queue;
    if (action.type === "move" && queue.at(-1)?.type === "move") queue.pop();
    if (queue.length >= 48) {
      interrupt();
      notice("输入过快，请稍后再试");
      return;
    }
    queue.push(action);
    drain(session);
  }

  async function drain(owner) {
    if (owner.sending) return;
    owner.sending = true;
    while (session === owner && owner.queue.length) {
      const action = owner.queue.shift();
      if (action.type === "down") owner.held = true;
      const { code } = await post("/input", owner, action).catch(() => ({ code: 0 }));
      if (session !== owner) return;
      if (code === 401) return end("连接已过期，请在电脑上重新开启连接");
      if (action.type === "release" || (code === 204 && action.type === "up")) owner.held = false;
      if (code === 204 && action.type !== "release") wake(owner);
      if (code !== 204) {
        interrupt();
        if (code === 403) permissions(false);
        notice(code === 403 ? "仅查看" : code === 422 ? "暂不支持此操作" : "输入未送达");
      }
    }
    owner.sending = false;
  }

  const fingers = new Map();
  let gesture;
  function resetGesture() {
    clearTimeout(gesture?.hold);
    if (gesture?.frame != null) cancelAnimationFrame(gesture.frame);
    fingers.clear();
    gesture = null;
  }

  function interrupt() {
    resetGesture();
    if (!session) return;
    session.queue.length = 0;
    if (session.held) {
      session.queue.push({ type: "release" });
      drain(session);
    }
  }

  function pause() {
    session.generation++;
    session.unchanged = 0;
    ready(false);
    interrupt();
    typing.blur();
  }

  // Clamp against the visible JPEG, not its letterbox. The image and the
  // hit-test surface share one transform, including fractional magnification.
  let factor = 1;
  let panX = 0, panY = 0;
  function setZoom(next, x = 0, y = 0) {
    const enabled = next > 1;
    if (enabled) {
      const { width, height } = stage.getBoundingClientRect();
      const scale = next * Math.min(width / session.width, height / session.height);
      const maxX = Math.max(0, (session.width * scale - width) / 2);
      const maxY = Math.max(0, (session.height * scale - height) / 2);
      panX = Math.max(-maxX, Math.min(maxX, x));
      panY = Math.max(-maxY, Math.min(maxY, y));
      screen.style.transform = `translate(${panX}px, ${panY}px) scale(${next})`;
    } else {
      panX = panY = 0;
      screen.style.transform = "";
    }
    if (enabled !== (factor > 1)) {
      document.body.toggleAttribute("data-zoomed", enabled);
      zoom.setAttribute("aria-pressed", String(enabled));
      zoom.title = enabled ? "还原画面" : "放大画面";
    }
    if (Math.round(next * 100) !== Math.round(factor * 100)) {
      const percent = `${Math.round(next * 100)}%`;
      magnification.textContent = percent;
      zoom.setAttribute("aria-label", enabled ? `${percent}，还原画面` : zoom.title);
    }
    factor = next;
    if (cursor) moveAim();
  }

  zoom.addEventListener("click", () => {
    if (!session?.ready || !session.url) return;
    if (gesture) interrupt();
    setZoom(factor > 1 ? 1 : 2.5);
    if (factor > 1) notice(session.control ? "双指平移" : "单指平移");
    else if (session.ready) status.textContent = "已连接";
  });

  // Both input modes target the contained JPEG, excluding the letterbox.
  function imageBounds() {
    const rect = screen.getBoundingClientRect();
    const scale = Math.min(rect.width / session.width, rect.height / session.height);
    const width = session.width * scale, height = session.height * scale;
    return {
      width, height,
      left: rect.left + (rect.width - width) / 2,
      top: rect.top + (rect.height - height) / 2,
    };
  }

  function point(event, clamp = false) {
    const image = imageBounds();
    if (!image.width || !image.height) return null;
    const x = (event.clientX - image.left) / image.width;
    const y = (event.clientY - image.top) / image.height;
    if (!clamp && (x < 0 || x > 1 || y < 0 || y > 1)) return null;
    return { x: Math.max(0, Math.min(1, x)), y: Math.max(0, Math.min(1, y)) };
  }

  // Store the target in desktop coordinates. Zoom, pan and rotation keep
  // it on the visible image without moving the host pointer on their own.
  function moveAim(dx = 0, dy = 0) {
    const image = imageBounds();
    if (!image.width || !image.height) return;
    const view = stage.getBoundingClientRect();
    const axis = (fraction, offset, extent, limit, delta) => {
      const pixel = fraction == null ? limit / 2 : offset + fraction * extent + delta;
      const clamped = Math.max(0, Math.min(limit, pixel));
      return Math.max(0, Math.min(1, (clamped - offset) / extent));
    };
    const left = image.left - view.left, top = image.top - view.top;
    const x = axis(cursor?.x, left, image.width, view.width, dx);
    const y = axis(cursor?.y, top, image.height, view.height, dy);
    cursor = { x, y };
    aim.style.transform = `translate(-50%, -50%) translate(${left + x * image.width}px, ${top + y * image.height}px)`;
  }

  function setTrackpad(enabled) {
    cursor = null;
    if (enabled) moveAim();
    trackpad.checked = Boolean(cursor);
    aim.hidden = !cursor;
    byId("mode").textContent = cursor ? "触控板" : byId("access").textContent;
    byId("control-help").hidden = Boolean(cursor);
    byId("trackpad-help").hidden = !cursor;
    byId("finger-hint").textContent = cursor
      ? "滑动瞄准 · 轻点左键 · 长按右键"
      : "轻点左键 · 长按右键 · 单指拖动";
  }
  trackpad.addEventListener("change", () => {
    interrupt();
    setTrackpad(trackpad.checked && session?.control && session.ready && !document.hidden);
  });

  function pair() {
    const [a, b] = fingers.values();
    return {
      x: (a.clientX + b.clientX) / 2,
      y: (a.clientY + b.clientY) / 2,
      distance: Math.hypot(a.clientX - b.clientX, a.clientY - b.clientY),
    };
  }

  // Both pointers can move in one display tick. Sample them together so
  // a parallel swipe cannot become a pinch between the two move events.
  function updatePair() {
    const g = gesture;
    g.frame = null;
    const now = pair();
    const span = now.distance - g.distance;
    if (g.mode === "pair") {
      // Allow small changes in finger spacing during a parallel swipe.
      const drift = Math.hypot(now.x - g.x, now.y - g.y);
      if (Math.abs(span) >= Math.max(8, drift * .3)) g.mode = "pinch";
      else if (g.scroll && Math.abs(g.y - now.y) >= 28) g.mode = "scroll";
    }
    if (g.mode === "scroll") {
      const dy = Math.max(-5, Math.min(5, Math.trunc((g.y - now.y) / 28)));
      if (dy) {
        g.y -= dy * 28;
        send({ type: "scroll", dy, ...g.scroll });
      }
      return;
    }
    // Keep the desktop point under the original midpoint attached to the
    // moving midpoint, even when scaling and panning in one gesture.
    const requested = g.mode === "pinch" ? g.factor * now.distance / Math.max(1, g.distance) : g.factor;
    // Snap to fit before the button would display an ambiguous "100%".
    const scale = Math.round(requested * 100) <= 100 ? 1 : Math.min(5, requested);
    if (scale > 1 || factor > 1) {
      setZoom(scale, now.x - g.cx - g.anchorX * scale, now.y - g.cy - g.anchorY * scale);
    }
  }

  screen.addEventListener("contextmenu", event => event.preventDefault());
  screen.addEventListener("pointerdown", event => {
    if (!session?.ready || document.hidden || info.open || event.button !== 0) return;
    // After a cancelled pinch, a replacement finger is not a fresh tap.
    if (!fingers.size && !event.isPrimary) return;
    const start = cursor || point(event);
    event.preventDefault();
    screen.setPointerCapture(event.pointerId);
    fingers.set(event.pointerId, event);
    if (fingers.size === 1) {
      if (!session.control || !start) {
        gesture = {
          mode: session.control ? "wait" : "pan",
          x: event.clientX - panX, y: event.clientY - panY,
        };
        return;
      }
      gesture = { start, last: event, mode: "tap" };
      gesture.hold = setTimeout(() => {
        gesture.mode = "done";
        send({ type: "right", ...start });
      }, 550);
    } else {
      clearTimeout(gesture.hold);
      if (gesture.mode === "drag") send({ type: "release" });
      if (fingers.size !== 2) return interrupt();
      const rect = stage.getBoundingClientRect();
      const cx = rect.left + rect.width / 2, cy = rect.top + rect.height / 2;
      const initial = pair();
      const scroll = factor === 1 && gesture.mode === "tap" && start
        && (cursor || point({ clientX: initial.x, clientY: initial.y }));
      gesture = {
        mode: "pair", ...initial, factor, cx, cy, scroll,
        anchorX: (initial.x - cx - panX) / factor,
        anchorY: (initial.y - cy - panY) / factor,
      };
    }
  });

  screen.addEventListener("pointermove", event => {
    if (!fingers.has(event.pointerId)) return;
    fingers.set(event.pointerId, event);
    if (fingers.size === 2) {
      gesture.frame ??= requestAnimationFrame(updatePair);
      return;
    }
    if (gesture.mode === "pan") {
      if (factor > 1) setZoom(factor, event.clientX - gesture.x, event.clientY - gesture.y);
      return;
    }
    if (gesture.mode === "tap") {
      const { clientX, clientY } = gesture.last;
      if (Math.hypot(clientX - event.clientX, clientY - event.clientY) < (cursor ? 4 : 8)) return;
      clearTimeout(gesture.hold);
      gesture.mode = cursor ? "move" : "drag";
      if (!cursor) send({ type: "down", ...gesture.start });
    }
    if (gesture?.mode === "move") {
      const previous = gesture.last;
      gesture.last = event;
      moveAim(event.clientX - previous.clientX, event.clientY - previous.clientY);
      send({ type: "move", ...cursor });
    }
    if (gesture?.mode === "drag") send({ type: "move", ...point(event, true) });
  });

  screen.addEventListener("pointerup", event => {
    if (!fingers.has(event.pointerId)) return;
    if (gesture.frame != null) {
      cancelAnimationFrame(gesture.frame);
      updatePair();
    }
    if (!gesture) return;
    const action = gesture.mode;
    const start = gesture.start;
    resetGesture();
    if (action === "tap" && (cursor || point(event))) send({ type: "tap", ...start });
    if (action === "drag") send({ type: "up", ...point(event, true) });
  });

  for (const name of ["pointercancel", "lostpointercapture"]) {
    screen.addEventListener(name, event => {
      if (fingers.has(event.pointerId)) interrupt();
    });
  }

  const moreKeys = byId("more-keys");
  moreKeys.addEventListener("click", () => {
    if (!canControl()) return;
    typing.blur();
    const extra = byId("extra-keys").hidden;
    byId("basic-keys").hidden = extra;
    byId("extra-keys").hidden = !extra;
    byId("shortcut-hint").hidden = !extra;
    byId("gesture-hint").hidden = extra;
    moreKeys.textContent = extra ? "返回" : "更多";
    moreKeys.setAttribute("aria-expanded", String(extra));
  });
  const key = value => send({ type: "key", key: value });
  for (const button of document.querySelectorAll("[data-key]")) {
    button.addEventListener("click", () => key(button.dataset.key));
  }
  keyboard.addEventListener("pointerdown", event => event.preventDefault());
  keyboard.addEventListener("click", () => {
    if (!canControl()) return;
    if (document.activeElement === typing) typing.blur();
    else typing.focus({ preventScroll: true });
  });

  // A sentinel lets soft keyboards delete backwards even after we consume a key.
  const sentinel = "\u200b";
  typing.addEventListener("focus", () => {
    typing.value = sentinel;
    keyboard.setAttribute("aria-pressed", "true");
  });
  typing.addEventListener("blur", () => {
    typing.value = "";
    keyboard.setAttribute("aria-pressed", "false");
  });
  typing.addEventListener("keydown", event => {
    if (event.isComposing || event.ctrlKey || event.metaKey || event.altKey) return;
    if (["Enter", "Backspace", "Delete", "Escape", "ArrowUp", "ArrowDown", "ArrowLeft", "ArrowRight",
      "Home", "End", "PageUp", "PageDown"].includes(event.key)) {
      event.preventDefault();
      key(event.key);
    }
  });
  function consumeText(event) {
    if (!canControl()) {
      typing.value = "";
      return;
    }
    if (event.isComposing) return;
    const text = typing.value.replace(/^\u200b/, "");
    typing.value = sentinel;
    if (event.inputType?.startsWith("delete")) return key("Backspace");
    if (!/^[ -~]*$/.test(text)) return notice("仅支持英文键盘字符");
    if (text.length > 32) return notice("每次最多 32 个字符");
    for (const character of text) key(character === " " ? "Space" : character);
  }
  typing.addEventListener("input", consumeText);
  typing.addEventListener("compositionend", consumeText);

  window.addEventListener("blur", interrupt);
  window.addEventListener("resize", () => { if (gesture) interrupt(); });
  new ResizeObserver(() => {
    if (factor === 1 && !cursor) return;
    if (gesture) interrupt();
    if (factor > 1) setZoom(factor, panX, panY);
    else moveAim();
  }).observe(stage);
  document.addEventListener("visibilitychange", () => {
    if (!session) return;
    clearTimeout(session.timer);
    if (document.hidden) {
      pause();
    } else {
      state("connecting", "正在连接");
      poll(session);
    }
  });
  const disconnect = () => end("已断开，请在电脑上开启新会话", true);
  byId("disconnect").addEventListener("click", disconnect);
  window.addEventListener("pagehide", disconnect);

  if (location.pathname === "/connect") {
    // A scanner may open the invitation in an already open bookmark tab.
    window.addEventListener("hashchange", () => {
      if (location.hash.startsWith("#pair=")) location.reload();
    });
    const match = /^#pair=([a-f0-9]{64})$/.exec(location.hash);
    if (location.hash) history.replaceState(null, "", location.pathname);
    connectDevice(match?.[1]);
  }
})();
