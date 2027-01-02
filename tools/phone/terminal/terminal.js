"use strict";

(function start() {
  // The stylesheet hides terminals and local notes in the background.
  // Don't pair or show them without it. WebKit may run this script first.
  if (!getComputedStyle(document.documentElement).getPropertyValue("--font")) {
    document.querySelector('link[rel="stylesheet"]')?.addEventListener("load", start, {once:true});
    return;
  }
  const $ = (id) => document.getElementById(id);
  const el = (tag, cls, value) => {
    const node = document.createElement(tag);
    if (cls) node.className = cls;
    if (value !== undefined) node.textContent = value;
    return node;
  };
  function icon(name) {
    const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
    const use = document.createElementNS(svg.namespaceURI, "use");
    use.setAttribute("href", "#i-" + name);
    svg.setAttribute("aria-hidden", "true");
    svg.append(use);
    return svg;
  }
  function button(label, fn, cls) {
    const node = el("button", cls, label);
    node.type = "button";
    node.addEventListener("click", fn);
    return node;
  }
  function showMessage(id, message) {
    const node = $(id);
    if (node.textContent !== message) node.textContent = message;
    node.hidden = !message;
  }
  let toastTimer, draftToast = false;
  function toast(message, forDraft = false) {
    clearTimeout(toastTimer);
    draftToast = forDraft;
    showMessage("toast", message);
    toastTimer = setTimeout(clearToast, 2800);
  }
  function clearToast() {
    clearTimeout(toastTimer);
    draftToast = false;
    showMessage("toast", "");
  }
  const sheet = $("sheet");
  let editor = null, chordPad = null;
  function closeSheet() {
    const area = sheet.querySelector("textarea, input");
    if (area) area.value = "";
    editor = null;
    if (sheet.open) sheet.close();
    $("sheet-body").replaceChildren();
  }
  function modal(title, ...children) {
    closeChords();
    clearToast();
    $("sheet-title").textContent = title;
    $("sheet-body").replaceChildren(...children);
    if (!sheet.open) sheet.showModal();
    else $("close").focus({preventScroll:true});
    sheet.scrollTop = 0;
  }
  $("close").onclick = closeSheet;
  sheet.addEventListener("cancel", event => {
    event.preventDefault();
    closeSheet();
  });
  sheet.addEventListener("click", (event) => {
    if (event.target !== sheet || editor) return;
    const rect = sheet.getBoundingClientRect();
    if (event.clientY < rect.top || event.clientY > rect.bottom ||
        event.clientX < rect.left || event.clientX > rect.right) closeSheet();
  });
  const welcome = "五终端 · JTerm Remote";
  const pin = $("pin"), field = $("text"), screen = $("screen");
  // A shared HTTPS listener can also serve the desktop at /connect.
  // Never send a terminal proof, grant or command to that other surface.
  const mount = /^\/terminal\/(?:connect\/?)?$/.test(location.pathname) ? "/terminal" :
    /^\/(?:connect\/?)?$/.test(location.pathname) ? "" : null;
  const entry = mount === null ? location.pathname : mount + "/connect";
  let session = null, target = null, machines = [];
  let expiryTimer, dirTimer, dirCache, directory = null, writing = null, submitting = false;
  let suspended = false;
  // pagehide can precede visibilitychange. A late server receipt must
  // never repopulate the screen or start another read in that interval.
  const inactive = () => suspended || document.hidden;
  function setSuspended(value) {
    suspended = value;
    document.body.classList.toggle("suspended", value);
    if (value) document.title = welcome;
  }
  let invitation, invitationTimer;
  function forgetInvitation() {
    clearTimeout(invitationTimer);
    invitation = null;
  }
  function readInvitation() {
    const ticket = new URLSearchParams(location.hash.slice(1)).get("pair");
    if (location.hash || location.search || history.state?.pane || location.pathname !== entry)
      history.replaceState(target ? {pane:true} : null, "", entry);
    if (session || !/^[a-f0-9]{64}$/.test(ticket)) return false;
    forgetInvitation();
    invitation = ticket;
    invitationTimer = setTimeout(forgetInvitation, 120000);
    return true;
  }
  readInvitation();
  $("origin").textContent = location.host + (location.protocol === "https:" ? " · HTTPS" : "");

  class HttpError extends Error {
    constructor(code) { super(); this.code = code; }
  }
  function readTimeout(path, owner) {
    // A previous network's idle TCP connection can silently swallow the
    // first reply. Probe once per read path after an observed handoff.
    const handoff = owner.handoff;
    const probe = handoff?.probes.delete(path) && performance.now() < handoff.until + 1000;
    // Overlapping links may not emit offline/online at all. Bound the
    // first two conditional catalog heartbeats based on the last response.
    // A slow link, full catalog or further misses keep the normal timeout.
    if (path === "/list" && owner.catalog && Number.isSafeInteger(dirCache) &&
        dirCache > 0 && owner.fastChecks > 0) {
      owner.fastChecks--;
      if (!probe) return owner.catalogTimeout;
    }
    return probe ? 2800 : 8500;
  }
  async function post(path, body, auth, signal) {
    if (mount === null) throw new HttpError(404);
    const headers = { "Content-Type": "application/json" };
    if (auth) headers.Authorization = "Bearer " + auth.token;
    if (path === "/list" && auth?.catalog) {
      headers["X-JTerm-Catalog"] = Number.isSafeInteger(dirCache) ? String(dirCache) : "0";
    }
    const controller = new AbortController();
    const limit = path === "/list" || path === "/frame" ? readTimeout(path, auth) : 8500;
    const timeout = setTimeout(() => controller.abort(), limit);
    const cancel = () => controller.abort();
    signal?.addEventListener("abort", cancel, { once: true });
    try {
      const result = await fetch(mount + path, {
        method: "POST", cache: "no-store", credentials: "omit", redirect: "error",
        referrerPolicy: "same-origin", headers, signal: controller.signal,
        body: body === undefined ? undefined : JSON.stringify(body),
      });
      if (!result.ok) throw new HttpError(result.status);
      if (auth === session && auth) {
        auth.last = Date.now();
        // This is a hint for the current connection only. A missing or
        // unrecognized value keeps the usual polling cadence.
        if (mount && path === "/frame" && target?.view === body.view)
          target.shortIdle = result.headers.get("X-JTerm-Idle") === "1500";
      }
      return result.status === 204 ? null : await result.json();
    } finally {
      clearTimeout(timeout);
      signal?.removeEventListener("abort", cancel);
    }
  }

  // The key pair is the only persistent browser state. Never persist output,
  // drafts, the grant token, the QR fragment or the PIN.
  async function browserKey(machine, create) {
    const db = await new Promise((ok, fail) => {
      const open = indexedDB.open("jterm-browser-v1", 1);
      open.onupgradeneeded = () => open.result.createObjectStore("keys");
      open.onsuccess = () => ok(open.result);
      open.onerror = open.onblocked = () => fail(new Error());
    });
    function use(value) {
      return new Promise((ok, fail) => {
        const tx = db.transaction("keys", value ? "readwrite" : "readonly");
        const store = tx.objectStore("keys");
        const request = value ? store.add(value, machine) : store.get(machine);
        tx.oncomplete = () => ok(request.result);
        tx.onabort = () => fail(tx.error);
      });
    }
    try {
      const existing = await use();
      if (existing || !create) return existing;
      const keys = await crypto.subtle.generateKey(
        { name: "ECDSA", namedCurve: "P-256" }, false, ["sign", "verify"]);
      const raw = await crypto.subtle.exportKey("raw", keys.publicKey);
      try {
        await use({ key: keys.privateKey, public_key: Array.from(new Uint8Array(raw)) });
      } catch (error) {
        if (error?.name !== "ConstraintError") throw error;
      }
      return await use();
    } finally {
      db.close();
    }
  }

  function login(message, retry, error = "") {
    $("welcome").textContent = "连接五终端";
    $("intro").textContent = message;
    $("login-alert").textContent = error;
    $("pair-form").hidden = retry !== false;
    $("retry").hidden = retry !== true;
    $("retry-text").textContent = invitation ? "重试配对" : "重新连接";
    pin.value = "";
    $("connect").disabled = true;
  }
  const pinHint = "输入电脑上显示的 8 位配对码，仅本次有效。";
  const unavailableHint = "电脑上的终端共享已暂停或关闭。请在电脑上恢复共享后重新连接。";
  const qrHint = "请扫描电脑上的五终端配对二维码，\n在常用浏览器中打开。";
  async function getChallenge() {
    // On a network handoff or a reload there can be a short gap while
    // the previous connection closes. Never automatically repeat a proof.
    try { return await post("/challenge"); }
    catch (error) {
      // A phone can reach this computer on a Wi-Fi network without an
      // internet route even when navigator.onLine reports false.
      if (error.code < 500 || inactive()) throw error;
      await new Promise(resolve => setTimeout(resolve, 600));
      if (inactive()) throw error;
      return post("/challenge");
    }
  }
  async function checkPairing() {
    if (submitting || session) return;
    if (mount === null) return login("请核对电脑上显示的五终端链接。");
    submitting = true;
    login("正在检查配对状态…");
    try {
      const challenge = await getChallenge();
      if (challenge.temporary || (!challenge.enrolled && !invitation)) {
        forgetInvitation();
        if (challenge.qr_only) return login(qrHint, true);
        return login(challenge.temporary ? pinHint :
          "扫码可记住此浏览器。输入 8 位配对码仅连接一次。", false);
      }
      if (!/^[a-f0-9]{64}$/.test(challenge.machine) ||
          !/^jwm-phone-v1:[a-f0-9]{64}:[a-f0-9]{64}$/.test(challenge.challenge) ||
          !challenge.challenge.startsWith("jwm-phone-v1:" + challenge.machine + ":")) {
        forgetInvitation();
        return login("请核对五终端入口和电脑端版本。", true);
      }
      if (challenge.enrolled) forgetInvitation();
      let proof;
      try {
        const device = await browserKey(challenge.machine, !challenge.enrolled);
        if (!device) return login("请用之前配对的浏览器打开，或在电脑上重新配对。", true);
        const signature = await crypto.subtle.sign(
          { name: "ECDSA", hash: "SHA-256" }, device.key, new TextEncoder().encode(challenge.challenge));
        proof = { challenge: challenge.challenge, public_key: device.public_key,
          signature: Array.from(new Uint8Array(signature)) };
      } catch {
        const retry = !!(challenge.enrolled || challenge.qr_only);
        return login("请允许浏览器存储配对信息，或退出无痕模式。" +
          (retry ? "" : "也可用配对码临时连接。"), retry);
      }
      if (!challenge.enrolled) {
        if (!invitation) return login("二维码已过期，请重新扫码。", true);
        proof.invitation = invitation;
      }
      const auth = await post("/pair", proof);
      forgetInvitation();
      connected(auth, !challenge.enrolled);
    } catch (error) {
      if (error.code === 401) {
        forgetInvitation();
        login("配对已失效，请重新扫描电脑上的二维码。", true);
      } else if (mount && error.code === 404) {
        login(unavailableHint, true);
      } else {
        login("暂时无法连接，请检查手机网络和电脑端共享后重试。", true);
      }
    } finally { submitting = false; }
  }
  $("retry").onclick = checkPairing;
  pin.oninput = () => {
    pin.value = pin.value.replace(/\D/g, "").slice(0, 8);
    $("connect").disabled = pin.value.length !== 8 || submitting;
    $("login-alert").textContent = "";
  };
  $("pair-form").onsubmit = async (event) => {
    event.preventDefault();
    if (submitting || !/^\d{8}$/.test(pin.value)) return;
    submitting = $("connect").disabled = true;
    try {
      const value = pin.value;
      pin.value = "";
      forgetInvitation();
      connected(await post("/pair", {pin: value}));
    } catch (error) {
      if (error.code === 401) {
        login(pinHint, false, "配对码有误，请核对后重试。");
        pin.focus();
      } else if (error.code === 409) {
        login("这个配对码已使用，请在电脑上重新开启终端共享。", true);
      } else if (error.code === 429) {
        login("配对码已停用，请在电脑上重新开启终端共享。", true);
      } else {
        login("暂时无法配对，请检查共享是否仍在运行。", true);
      }
    } finally { submitting = false; }
  };
  function pairHelp(relay) {
    const steps = relay ? [
      el("p", null, "在电脑上打开「五终端手机远控」，也可以运行以下命令。"),
      el("pre", null, "jwm-remote terminal access manage"),
      el("p", null, "选择「允许输入」或「仅查看」，确认锁屏后能否访问，再点「显示二维码」。"),
      el("p", null, "用自己的手机扫码，在常用浏览器打开并收藏地址。电脑在线且共享开启时，换到移动网络也能用这个浏览器访问。"),
      el("p", null, "已配对且权限未变时，可在电脑上点「恢复远控」。桌面远控需要单独配对。"),
    ] : [
      el("p", null, "手机和电脑连接同一 Wi-Fi，在电脑上运行以下命令。仅需查看时去掉 --allow-input。"),
      el("pre", null, "jwm-remote terminal serve --apps all --allow-lan --allow-input"),
      el("p", null, "打开电脑显示的 HTTPS 地址，核对证书指纹，再输入 8 位配对码。配对码 2 分钟内有效，仅供一次连接。"),
    ];
    modal(relay ? "公网扫码配对" : "同一 Wi-Fi 临时连接", ...steps,
      button(relay ? "查看同一 Wi-Fi 临时连接方法" : "查看公网扫码配对方法", () => pairHelp(!relay)));
  }
  $("help").onclick = () => pairHelp(!!mount || $("pair-form").hidden);
  $("help").hidden = false;

  $("dismiss").onclick = () => { $("enrolled").hidden = true; };
  function bookmark() {
    if (!session?.remembered) return;
    const url = location.origin + entry;
    const address = el("pre", null, url);
    const copy = button("复制连接地址", async () => {
      try {
        await navigator.clipboard.writeText(url);
        if (copy.isConnected) {
          closeSheet();
          toast("已复制连接地址");
        }
      } catch {
        copy.textContent = "请长按上方地址复制";
        copy.disabled = true;
      }
    }, "primary");
    modal("收藏与连接",
      el("p", null, session.automatic ?
        "电脑已开启后台共享。电脑在线时，用当前浏览器打开这个地址即可重连。" :
        "请保持电脑上的终端共享运行。下次用当前浏览器打开这个地址即可重连。"),
      address, copy,
      el("p", null, "断开后保留浏览器配对。更换浏览器或清除网站数据后，可能需要重新扫码。"));
  }
  $("enroll-bookmark").onclick = $("bookmark").onclick = bookmark;
  let wakeSentinel = null, wakeRequesting = false;
  async function acquireWakeLock() {
    if (!session || inactive() || wakeSentinel || wakeRequesting || !navigator.wakeLock?.request) return;
    wakeRequesting = true;
    try {
      const lock = await navigator.wakeLock.request("screen");
      if (!session || inactive()) {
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
  function connected(auth, first = false) {
    if (!auth.token) throw new Error();
    forgetInvitation();
    // Pairing can finish while the browser is opening another tab.
    // Resume exactly once when this document becomes visible.
    setSuspended(inactive());
    session = { ...auth, seq: 0, view: 0, expires: Date.now() + auth.lifetime * 1000, last: Date.now(),
      idleSince:performance.now(), saving:false };
    acquireWakeLock();
    expiryTimer = setInterval(checkDeadline, 1000);
    pin.value = "";
    pin.blur();
    closeSheet();
    $("login").hidden = true;
    $("workspace").hidden = false;
    $("enrolled").hidden = !(auth.remembered && first);
    $("bookmark").hidden = !auth.remembered;
    $("connected-info").textContent = (auth.relayed ? "公网中继 · " : "") +
      (auth.automatic ? "后台共享" : auth.remembered ? "已配对" : "临时连接") +
      (auth.control ? " · 按终端启用输入" : " · 只读访问");
    $("sessions-title").focus({preventScroll:true});
    refresh();
  }
  function checkDeadline() {
    if (target?.ready && performance.now() - target.seen >= 7000) {
      target.ready = false;
      target.failures++;
      if (target.armed) disarm();
      status("画面过期", "bad");
      access();
    }
    if (session && (Date.now() >= session.expires || Date.now() - session.last >= session.idle * 1000)) {
      leave(session.remembered ? "会话已过期，请重新连接。" : "临时会话已过期，请在电脑上重新开启共享。");
    }
  }
  function leave(message) {
    releaseWakeLock();
    clearInterval(expiryTimer);
    if (writing) message += " 有输入尚未确认，请核对终端后再操作。";
    if (session?.openJob) {
      clearTimeout(session.openJob.timer);
      message += " 有新建请求尚未确认，请核对电脑上的终端。";
    }
    session = null;
    writing = null;
    stopDirectory();
    clearTarget();
    notes.clear();
    layouts.clear();
    launches.clear();
    paneButtons.clear();
    recentPane = null;
    list.scrollTop = 0;
    $("quick-search").hidden = true;
    showSearch(false);
    machines = [];
    dirCache = null;
    $("machines").replaceChildren();
    $("count").textContent = "正在查找机器…";
    $("workspace").hidden = true;
    $("login").hidden = false;
    directoryMessage("");
    login(message, true);
  }
  async function signOut() {
    const old = session;
    if (!old) return;
    const pending = writing ? " 有输入尚未确认，请核对终端后再操作。" : "";
    submitting = true;
    leave("正在确认断开…");
    $("retry").hidden = true;
    try {
      await post("/disconnect", undefined, old);
      login((old.remembered ? "已断开连接。你可以用这个浏览器重新连接。" :
        "已断开连接。再次连接时，请在电脑上重新开启终端共享。") + pending, true);
    } catch {
      login("手机已退出，电脑端未确认断开。请核对共享状态。" + pending, true);
    } finally { submitting = false; }
  }
  function exitDialog() {
    modal("断开连接？", el("p", null, "手机上的画面和草稿会清空，电脑上的终端会继续运行。"),
      button("断开连接", signOut, "danger"), button("取消", closeSheet));
  }
  $("exit").onclick = exitDialog;
  function expired(error, owner) {
    if (session !== owner) return true;
    if (error.code !== 401) return false;
    leave(owner.remembered ? "会话已结束，请重新连接。" : "临时会话已结束，请在电脑上重新开启共享。");
    return true;
  }

  const appNames = { anvil: "Anvil", forge: "Forge", ember: "Ember", frost: "Frost", aether: "Aether" };
  const marks = {
    anvil: "M3 6h18l-3 5h-3v4l3 3v1H6v-1l3-3v-4H7L3 6Zm6 5h6",
    forge: "M4 20 15 9m-4-3 4-3 6 6-3 4-7-7ZM3 8h4M5 3l2 2",
    ember: "M12 2c2 6-3 6-2 10 2-1 4-3 6-6 7 9 2 15-4 15S2 16 6 9c0 3 2 4 2 4",
    frost: "M12 2v20M3 7l18 10M3 17 21 7M9 4l3 3 3-3M9 20l3-3 3 3M4 11l3-2-1-3m12 12-1-3 3-2M6 18l1-3-3-2m16-2-3-2 1-3",
    aether: "M12 2c.8 6.5 3.5 9.2 10 10-6.5.8-9.2 3.5-10 10-.8-6.5-3.5-9.2-10-10 6.5-.8 9.2-3.5 10-10ZM18 3v4m-2-2h4"
  };
  function badge(node, app) {
    node.dataset.app = app;
    const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
    svg.setAttribute("viewBox", "0 0 24 24");
    svg.setAttribute("aria-hidden", "true");
    const path = document.createElementNS(svg.namespaceURI, "path");
    path.setAttribute("d", marks[app]);
    svg.append(path);
    node.replaceChildren(svg);
    return node;
  }
  const paneName = pane => appNames[pane.app] + " #" + pane.number;
  // Keep notes and launch modes local to this login. Label only exact
  // receipts. Do not copy process titles or command lines into the list.
  const launches = new Map();
  function paneLabel(id, pane) {
    return [launches.get(paneKey(id, pane)), pane.label].filter(Boolean).join(" · ");
  }
  const notes = new Map(), layouts = new Map();
  const paneButtons = new Map(), list = $("directory");
  const recentBadge = el("span", "recent-session", "刚查看");
  let recentPane = null;
  const paneKey = (machine, pane) => JSON.stringify([machine, pane.id, pane.app, pane.pid]);
  function paneNote(t) {
    const note = notes.get(paneKey(t.machine, t.pane));
    return note && note.generation === t.frame?.generation ? note.text : "";
  }
  function addNote(node, value) {
    if (value) node.append(" · ", el("bdi", "pane-note", value));
    return node;
  }
  function detailWithPid(node, label, pid) {
    if (label) node.append(el("span", null, label), " · ");
    node.append("PID " + pid);
  }
  function forgetNotes(t = null) {
    if (!notes.size || (t && !notes.delete(paneKey(t.machine, t.pane)))) return;
    if (!t) notes.clear();
    if (sheet.querySelector(".pane-note") || editor?.note) closeSheet();
    renderMachines();
    if (target) describePane(target);
  }
  const query = $("query");
  function applySearch() {
    const words = query.value.toLowerCase().trim().split(/\s+/);
    let matches = 0;
    for (const group of $("machines").children) {
      const machine = group.querySelector("h2").textContent.toLowerCase();
      const rows = group.querySelectorAll(".session");
      let found = !rows.length && words.every(w => machine.includes(w));
      for (const item of rows) {
        const label = item.title.toLowerCase();
        item.hidden = !words.every(w => label.includes(w));
        if (!item.hidden) found = true;
      }
      group.hidden = !found;
      if (found) matches++;
    }
    $("no-matches").hidden = !query.value.trim() || matches > 0;
  }
  function showSearch(visible) {
    $("search").setAttribute("aria-expanded", String(visible));
    $("filter").hidden = !visible;
    if (visible) {
      list.scrollTop = 0;
      $("quick-search").hidden = true;
      query.focus({preventScroll:true});
    } else {
      query.value = "";
      query.blur();
    }
    applySearch();
  }
  $("search").onclick = () => showSearch($("filter").hidden);
  $("quick-search").onclick = () => showSearch(true);
  list.addEventListener("scroll", () => {
    $("quick-search").hidden = list.scrollTop < 96;
  }, {passive:true});
  $("cancel-search").onclick = () => { showSearch(false); $("search").focus({preventScroll:true}); };
  query.oninput = () => {
    list.scrollTop = 0;
    applySearch();
  };
  query.onkeydown = event => {
    if (event.isComposing || event.keyCode === 229) return;
    if (event.key === "Escape") showSearch(false);
    if (event.key === "Enter") query.blur();
  };
  // The catalog can change while a full-screen phone view hides the list.
  // Remember the row position, never a copy of the previous terminal output.
  function listSpot(key) {
    const row = paneButtons.get(key);
    if (!row?.getClientRects().length) return null;
    const offset = row.getBoundingClientRect().top - list.getBoundingClientRect().top;
    return offset + row.offsetHeight > 0 && offset < list.clientHeight ? {key, offset} : null;
  }
  function restoreList(spot, focus = false) {
    const row = paneButtons.get(spot?.key);
    if (!row?.getClientRects().length) return false;
    const position = row.getBoundingClientRect().top - list.getBoundingClientRect().top;
    const desired = focus ? Math.max(0, Math.min(spot.offset, list.clientHeight - row.offsetHeight)) : spot.offset;
    list.scrollTop += position - desired;
    if (focus) row.focus({preventScroll:true});
    return true;
  }
  // New windows are started by a host. Native tabs are opened by the
  // selected pane's process. Neither operation ever uses /input.
  const starts = {
    shell: "Shell", block: "Block", unified: "Unified",
    chat: "Chat", codex: "Codex CLI", agy: "agy CLI"
  };
  function openHost(id) {
    if (!session?.control || !Number.isSafeInteger(dirCache) || dirCache <= 0) return;
    return machines.find(m => m.id === id && m.online && (m.windows?.length || m.tabs?.length));
  }
  function canAddTab(m, pane) {
    return pane.writable && m?.tabs?.includes(pane.id);
  }
  function openShortcut() {
    $("new-pane").hidden = !target || !openHost(target.machine);
  }
  $("new-pane").onclick = () => openPanel(target?.machine, target?.pane);

  function hasDraft() {
    return composing || field.value || target?.draft || target?.browse?.draft;
  }
  function openBlocked(owner) {
    if (owner.openJob) return "还在等上一次新建的结果，请稍候";
    if (writing || target?.returning) return "请等当前操作完成";
    if (hasDraft()) return "有未发送的草稿，请先发送或清空";
    if (!$("list-error").hidden || (owner.handoff && !owner.handoff.catalog))
      return "正在核对终端列表，请稍后再试";
    return "";
  }
  function openPanel(id, from, preferWindow = false) {
    const m = openHost(id), owner = session;
    if (!m || inactive()) return;
    const blocked = openBlocked(owner);
    if (blocked) {
      closeSheet();
      toast(blocked);
      return;
    }
    if (target?.armed) disarm();
    const origin = target;
    const tabs = m.panes.filter(p => canAddTab(m, p));
    const windows = m.windows || [];
    let kind = (!preferWindow && from && canAddTab(m, from)) || !windows.length ? "tab" : "window";
    let app = from?.app ?? (kind === "tab" ? tabs[0]?.app : windows[0]);
    let anchor = from?.id, start = "shell";
    const anchors = new Map(from ? [[from.app, from.id]] : []);
    const host = el("bdi", "open-host", id);
    const kinds = el("div", "open-kinds");
    const apps = el("div", "open-apps");
    const profiles = el("div", "open-profiles");
    const source = el("label", "open-source", "在这个标签所在的窗口中新建");
    const picker = el("select");
    picker.id = "open-source";
    picker.onchange = () => { anchors.set(app, picker.value); update(); };
    source.append(picker);
    const hint = el("div", "open-hint");
    hint.setAttribute("role", "status");
    const submit = button("", confirm, "primary");
    submit.id = "open-confirm";
    const panel = el("div", "open-panel");
    panel.append(host, kinds, apps, source, el("strong", null, "启动模式"), profiles, hint, submit);

    function choices(container, label, options, pick) {
      container.setAttribute("role", "group");
      container.setAttribute("aria-label", label);
      for (const [value, name] of Object.entries(options)) {
        const node = button(name, () => { pick(value); update(); });
        node.value = value;
        if (container === apps) node.prepend(badge(el("span", "badge"), value));
        container.append(node);
      }
    }
    choices(kinds, "新建位置", {window:"新窗口", tab:"新标签"}, value => kind = value);
    choices(apps, "应用", appNames, value => app = value);
    choices(profiles, "启动模式", starts, value => start = value);
    function pressed(container, choice, available) {
      for (const node of container.children) {
        node.disabled = !available(node.value);
        node.setAttribute("aria-pressed", String(node.value === choice));
      }
    }
    function update() {
      const tab = kind === "tab";
      const names = tab ? tabs.map(p => p.app) : windows;
      // Never silently change to another application if this one cannot
      // launch in the requested position (e.g. a legacy process).
      const available = names.includes(app);
      pressed(kinds, kind, v => v === "tab" ? tabs.length : windows.length);
      pressed(apps, available ? app : null, v => names.includes(v));
      pressed(profiles, start, () => available);
      source.hidden = !tab || !available;
      if (!available) {
        hint.textContent = appNames[app] + " 暂不支持" + (tab ? "新建标签" : "打开新窗口") + "，请选择可用的应用。";
        submit.textContent = "请选择应用";
        submit.disabled = true;
        return;
      }
      if (tab) {
        const list = tabs.filter(p => p.app === app);
        anchor = list.find(p => p.id === anchors.get(app))?.id ?? list[0]?.id;
        picker.replaceChildren(...list.map(p => {
          const note = notes.get(paneKey(id, p))?.text;
          // Keep the window identity ahead of any long label or note.
          const name = [paneName(p), "PID " + p.pid, note, paneLabel(id, p)].filter(Boolean).join(" · ");
          return new Option(name, p.id, false, p.id === anchor);
        }));
      }
      const cli = start === "agy" || start === "codex";
      const where = tab ? "沿用所选标签的本地目录" : "从电脑的主目录启动";
      hint.textContent = where + (cli ? "，运行 " + starts[start] : "") + "。打开后默认只读。";
      if (!tab && m.panes.some(p => p.app === app) && !tabs.some(p => p.app === app)) {
        hint.textContent = "现有 " + appNames[app] + " 窗口暂不支持加标签，可打开新窗口。";
      }
      submit.disabled = !app || (tab && !anchor) || performance.now() < owner.nextOpen;
      submit.textContent = (tab ? "新建 " : "打开 ") + appNames[app] + (tab ? " 标签" : " 窗口");
    }
    function confirm() {
      if (owner !== session || target !== origin || inactive() || !sheet.open || !panel.isConnected ||
          submit.disabled) return;
      const live = openHost(id), tab = kind === "tab";
      const pane = tab && tabs.find(p => p.id === anchor);
      const valid = tab ? pane && live?.panes.some(p => canAddTab(live, p) &&
        p.id === pane.id && p.pid === pane.pid && p.app === app) : live?.windows?.includes(app);
      const blocked = openBlocked(owner);
      if (blocked || !valid) {
        hint.textContent = blocked || "可用终端已变化，请关闭后重新选择。";
        if (!valid) submit.disabled = true;
        return;
      }
      for (const node of panel.querySelectorAll("button, select")) node.disabled = true;
      panel.dataset.submitted = "true";
      hint.textContent = "正在等待电脑确认。关闭面板将留在原处。";
      submit.textContent = "正在新建…";
      const job = owner.openJob = {origin, id, app, pane, start, submit, hint,
        known:new Set(live.panes.map(p => p.id))};
      requestOpen(owner, job, tab ? {kind, pane:pane.id} : {kind, app});
    }
    const cooling = owner.nextOpen > performance.now();
    update();
    modal("新建终端", panel);
    // Match the broker's brief double-tap guard. Enable the button
    // again, never queue a tap or submit on a timer.
    if (cooling) {
      setTimeout(() => {
        if (submit.isConnected && !owner.openJob) update();
      }, Math.ceil(owner.nextOpen - performance.now()) + 10);
    }
  }

  const checkOpen = "未确认结果，请先检查终端列表，避免重复新建。";
  function finishOpen(owner, job, message, pane) {
    if (session !== owner || owner.openJob !== job) return;
    clearTimeout(job.timer);
    owner.openJob = null;
    if (inactive()) return;
    if (target !== job.origin || !sheet.open || !job.submit.isConnected) {
      if (!sheet.open) toast(message);
      return;
    }
    if (pane && !writing && !hasDraft() && !target?.returning) {
      closeSheet();
      if (query.value) showSearch(false);
      select(job.id, pane);
      toast(message);
      return;
    }
    job.hint.textContent = message;
    job.hint.classList.add("open-result");
    const done = button("关闭", closeSheet, "primary");
    job.submit.replaceWith(done);
    done.focus({preventScroll:true});
  }
  function findOpened(owner) {
    const job = owner.openJob;
    if (!job?.receipt) return;
    const m = machines.find(m => m.online && m.id === job.id);
    // Never choose by name, recency or list position. Concurrent launches
    // of the same application can join the catalog in either order.
    const pane = m?.panes.find(p => p.app === job.app && !job.known.has(p.id) && (job.pane ?
      p.id === job.receipt.pane && p.pid === job.pane.pid :
      p.pid === job.receipt.pid && p.number === 1));
    if (pane) {
      launches.set(paneKey(job.id, pane), starts[job.start]);
      renderMachines();
      finishOpen(owner, job, "已新建 " + paneName(pane) + " · " + starts[job.start], pane);
    }
  }
  async function requestOpen(owner, job, destination) {
    const body = {machine:job.id, revision:dirCache, seq:++owner.seq, target:destination, start:job.start};
    try {
      const r = await post("/open", body, owner);
      if (session !== owner || job !== owner.openJob) return;
      owner.nextOpen = performance.now() + 680;
      const ok = job.pane ? r?.status === "opened" && typeof r.pane === "string" && r.pane &&
        !job.known.has(r.pane) : r?.status === "started" && r.app === job.app &&
        Number.isSafeInteger(r.pid) && r.pid > 1;
      if (!ok) {
        const errors = {
          busy:"电脑正忙或终端已达上限，请稍后再试。",
          gone:"终端列表已变化，请重新选择。",
          read_only:"电脑已关闭新建权限。",
          unavailable:starts[job.start] + " 暂不可用。请检查电脑上的应用、所需程序和目录。"
        };
        return finishOpen(owner, job, errors[r?.status] || checkOpen);
      }
      job.receipt = r;
      job.hint.textContent = "电脑已接收，正在查找新终端。关闭面板将留在原处。";
      job.submit.textContent = "正在连接…";
      job.timer = setTimeout(() => finishOpen(owner, job, checkOpen), 18000);
      findOpened(owner);
    } catch (error) {
      if (expired(error, owner)) return;
      finishOpen(owner, job, error.code === 409 ? "列表已更新，请关闭后重新选择。" :
        error.code === 403 ? "此连接没有新建权限。" : checkOpen);
    } finally {
      if (session === owner && !inactive()) refresh();
    }
  }

  function renderMachines() {
    const online = machines.filter(m => m.online).length;
    const count = machines.reduce((n, m) => n + m.panes.length, 0);
    $("count").textContent = online + " / " + machines.length + " 台在线 · " + count + " 个终端";
    const nodes = [], available = new Set();
    const focused = Array.from(paneButtons).find(([, item]) => item === document.activeElement)?.[0];
    const spot = listSpot(focused) || listSpot(recentPane);
    paneButtons.clear();
    for (const machine of machines) {
      const group = el("section", "machine" + (machine.online ? " online" : ""));
      const head = el("div", "machine-head");
      head.append(icon("screen"), el("h2", null, machine.id), el("span", null, machine.online ? "在线" : "离线"));
      const availableHost = openHost(machine.id);
      if (availableHost) {
        const create = button("新建", () => openPanel(machine.id), "new-terminal");
        create.setAttribute("aria-label", "新建终端 · " + machine.id);
        create.prepend(icon("plus"));
        head.append(create);
      }
      const body = el("div", "machine-body");
      if (machine.panes.length === 0) body.append(el("p", null, machine.online ?
        availableHost ? "尚无终端。点「新建」选择应用和启动模式。" :
        "尚无共享终端，请在这台机器打开已授权的应用。" : "等待机器重新连接…"));
      for (const pane of machine.panes) {
        const item = button("", () => select(machine.id, pane), "session");
        const text = el("div", "session-text");
        const key = paneKey(machine.id, pane);
        paneButtons.set(key, item);
        if (machine.online) available.add(key);
        const note = machine.online && notes.get(key)?.text;
        const detail = el("small");
        detailWithPid(detail, paneLabel(machine.id, pane), pane.pid);
        text.append(addNote(el("strong", null, paneName(pane)), note), detail);
        item.dataset.pane = pane.id;
        item.dataset.machine = machine.id;
        item.title = machine.id + " · " + paneName(pane) + " · " + detail.textContent + (note ? " · " + note : "");
        item.append(badge(el("div", "badge"), pane.app), text);
        if (!pane.writable) {
          const label = el("span", "sr", "只读");
          item.append(icon("lock"), label);
        }
        item.append(icon("next"));
        body.append(item);
      }
      group.append(head, body);
      nodes.push(group);
    }
    for (const table of [notes, layouts, launches]) {
      for (const key of table.keys()) if (!available.has(key)) table.delete(key);
    }
    if (!available.has(recentPane)) recentPane = null;
    openShortcut();
    $("machines").replaceChildren(...nodes);
    applySearch();
    if (focused) paneButtons.get(focused)?.focus({preventScroll:true});
    highlight();
    if (spot) restoreList(spot);
  }
  function highlight() {
    recentBadge.remove();
    paneButtons.forEach((item, key) => {
      item.setAttribute("aria-current", String(target?.recheck?.stage !== "choose" &&
        target?.pane.id === item.dataset.pane &&
        target?.machine === item.dataset.machine));
      if (!target && key === recentPane) item.insertBefore(recentBadge, item.lastElementChild);
    });
  }
  // Only adjust the timing on a settled read-only screen. Data Saver
  // is opt-in. A short connection may benefit from earlier reads.
  function paceReads(owner, shortIdle = false) {
    const saving = navigator.connection?.saveData === true;
    if ((!shortIdle && !saving) || owner.handoff || owner.offline || writing ||
        sheet.open || !$("list-error").hidden || performance.now() - owner.idleSince < 25000 ||
        (target && (!target.ready || target.armed || target.draft || target.unchanged < 12))) return false;
    if (saving) owner.saving = true;
    return true;
  }
  function wakeReads(event) {
    const owner = session;
    if (!owner || inactive() || (!owner.saving && navigator.connection?.saveData !== true)) return;
    owner.idleSince = performance.now();
    if (!owner.saving) return;
    owner.saving = false;
    if (owner.handoff || owner.offline || writing) return;
    if (target?.ready && !target.armed && !target.abort) {
      clearTimeout(target.timer);
      target.unchanged = 0;
      poll(target);
    }
    if (!event.target.closest?.("#refresh")) refresh();
  }
  for (const name of ["pointerdown", "click", "keydown", "wheel"])
    document.addEventListener(name, wakeReads, {capture:true, passive:true});
  navigator.connection?.addEventListener?.("change", wakeReads);

  function directoryMessage(message) {
    showMessage("list-error", message);
    $("machines").classList.toggle("stale", !!message);
    $("count").hidden = !!message;
  }
  function stopDirectory() {
    clearTimeout(dirTimer);
    directory?.abort();
    directory = null;
    $("refresh").setAttribute("aria-busy", "false");
  }
  async function refresh() {
    if (!session || directory || inactive()) return;
    clearTimeout(dirTimer);
    const owner = session, request = new AbortController();
    directory = request;
    $("refresh").setAttribute("aria-busy", "true");
    let delay = 3000;
    try {
      const start = performance.now();
      const data = await post("/list", undefined, owner, request.signal);
      if (request !== directory || owner !== session) return;
      owner.fastChecks = 2;
      owner.catalogTimeout = Math.min(8500, Math.max(3000, (performance.now() - start) * 4));
      directoryMessage("");
      pausedStatus();
      if (owner.handoff && !owner.handoff.catalog) {
        owner.handoff.catalog = true;
        access();
      }
      if (data === null) {
        // A directory-only page still fits the normal 4 s TLS idle limit.
        if (paceReads(owner)) delay = target ? 4500 : 3500;
        return;
      }
      const version = owner.catalog && Number.isSafeInteger(data.revision)
        ? data.revision : JSON.stringify(data.machines);
      if (version !== dirCache) {
        owner.idleSince = performance.now();
        dirCache = version;
        machines = data.machines;
        renderMachines();
        reconcile();
      }
    } catch (error) {
      if (request !== directory || expired(error, owner)) return;
      // The shared desktop endpoint is reachable. A missing catalog is
      // definitive for this session, unlike a missing individual pane or
      // a transient connection failure. Discard the displayed output too.
      if (mount && error.code === 404) return leave(unavailableHint);
      directoryMessage("连接中断，正在重试。列表显示上次的状态。");
      if (target?.browse) target.browse.draft = null;
      if (target && !$("find-bar").hidden) target.draft = null;
      if (target?.recheck?.stage === "catalog") {
        status("正在重连", "bad");
        waiting("暂时无法核对原终端，正在重试。");
      }
      pausedStatus();
      delay = 1500;
    } finally {
      if (request === directory) {
        directory = null;
        $("refresh").setAttribute("aria-busy", "false");
        if (owner.openJob?.receipt) {
          findOpened(owner);
          if (owner.openJob && $("list-error").hidden) delay = 550;
        }
        dirTimer = setTimeout(refresh, delay);
      }
    }
  }
  $("refresh").onclick = refresh;

  const ansi = [
    "#1a1f29", "#ee6c77", "#79d598", "#f0c67b", "#78aff5", "#c696ef", "#6ad4d7", "#d9e3ed",
    "#718195", "#ff8b96", "#9aeaa9", "#ffe29a", "#9fc8ff", "#d9b7ff", "#92edf2", "#ffffff"
  ];
  function color(index, base) {
    if (index < 0) return base;
    if (index < 16) return ansi[index];
    if (index <= 231) {
      const n = index - 16, level = [0, 95, 135, 175, 215, 255];
      return "rgb(" + [level[Math.floor(n/36)], level[Math.floor(n/6)%6], level[n%6]].join(",") + ")";
    }
    if (index <= 255) {
      const gray = 8 + (index - 232) * 10;
      return "rgb(" + [gray, gray, gray].join(",") + ")";
    }
    return "#" + (index & 0xffffff).toString(16).padStart(6, "0");
  }
  // A phone can use three different fonts for ASCII, Han text and emoji.
  // Reserve two cells for wide clusters in the grid view, even when the
  // fallback glyph has a different advance. Keep the actual text for copy
  // and search. Older WebViews can still render the native text unchanged.
  const clusters = typeof Intl.Segmenter === "function" ?
    new Intl.Segmenter(undefined, {granularity:"grapheme"}) : null;
  const wideText = /[\u1100-\u115f\u2329\u232a\u2e80-\ua4cf\uac00-\ud7a3\uf900-\ufaff\ufe10-\ufe19\ufe30-\ufe6f\uff01-\uff60\uffe0-\uffe6\u{20000}-\u{3fffd}]/u;
  const emojiText = /\p{Emoji_Presentation}|\ufe0f|\u20e3/u;
  function terminalText(parent, text) {
    if (!clusters || !(wideText.test(text) || emojiText.test(text))) {
      parent.append(document.createTextNode(text));
      return;
    }
    let start = 0, width = 0;
    function flush(end) {
      if (end === start) return;
      const value = text.slice(start, end);
      if (width) {
        const node = el("span", "wide-cells", value);
        node.style.width = width + "ch";
        parent.append(node);
      } else parent.append(document.createTextNode(value));
      start = end;
      width = 0;
    }
    for (const {index, segment} of clusters.segment(text)) {
      const emoji = emojiText.test(segment);
      const wide = emoji || wideText.test(segment);
      if (!!width !== wide || emoji) flush(index);
      if (wide) width += 2;
      if (emoji) flush(index + segment.length);
    }
    flush(text.length);
  }
  function lineNode(row) {
    const line = el("div");
    if (row.length === 1 && /^[─━═]{12,}$/.test(row[0][0])) line.classList.add("grid-rule");
    for (const [text, fg, bg, flags] of row) {
      if (!flags && fg < 0 && bg < 0) {
        terminalText(line, text);
        continue;
      }
      const span = el("span", (flags & 16) ? "cursor" : "");
      terminalText(span, text);
      if (flags & 4) {
        span.style.color = color(bg, "#090d12");
        span.style.backgroundColor = color(fg, "#dce6ef");
      } else {
        if (fg >= 0) span.style.color = color(fg);
        if (bg >= 0) span.style.backgroundColor = color(bg);
      }
      if (flags & 1) span.style.fontWeight = "bold";
      if (flags & 2) span.style.opacity = ".72";
      if (flags & 8) span.style.textDecoration = "underline";
      if (flags & 32) span.style.fontStyle = "italic";
      line.append(span);
    }
    return line;
  }
  // A disclosure in the alternate screen belongs to Codex. Its contents
  // are not in the frame until the owner processes a click. Inline activity
  // is already here, so expanding it never needs a write or an extra read.
  const rowText = row => row.map(run => run[0]).join("");
  const codexRows = new WeakMap(), openGroups = new WeakSet();
  const fileLabel = /(?:\(\+\d+|\d{1,5}\s*(?:files?\b|个文件)|(?:^|[\s/])(?:Makefile|Dockerfile|README|LICENSE|CHANGELOG|[^\s/]+\.[a-z0-9]{1,12})(?:$|[\s,:，：]))/i;
  function activityKind(text) {
    if (/^(?:Explored|已浏览|已探索)$/.test(text)) return "浏览";
    if (/^(?:Updated plan|已更新计划)$/.test(text)) return "计划";
    if (/^(?:Ran|Running|已运行|正在运行)(?=$|[\s:：])/.test(text) &&
        !/^(?:Ran|Running) into\b/.test(text)) return "命令";
    if (/^(?:Called|Calling|Used tool|Spawned|Waited for|Sent input to|Closed agent|Viewed Image|已调用|正在调用)(?=$|[\s:：])/.test(text)) return "工具";
    if (/^(?:Search|Searched|Listed|已搜索|已列出)(?=$|[\s:：])/.test(text)) return "搜索";
    if (!fileLabel.test(text)) return null;
    if (/^(?:Read|Viewed|已读取|已查看|已浏览)[\s:：]/.test(text)) return "读取";
    if (/^(?:Edited|Added|Deleted|Created|Modified|Moved|已编辑|已添加|已删除|已创建|已修改|已移动)[\s:：]/.test(text)) return "编辑";
    return null;
  }
  // A submitted multiline prompt is painted as a single block in the
  // desktop grid. Its examples (including tool-looking bullets) are user
  // text. Only join indented rows with the same uninterrupted background.
  function promptStyles(lines, rows) {
    const styles = new Map();
    for (let i = 0; i < lines.length; i++) {
      if (!/^[›❯] /.test(lines[i]) || /^[›❯] [/@\d]/.test(lines[i])) continue;
      const cursor = rows[i].some(run => run[3] & 16);
      styles.set(i, cursor ? "codex-compose" : "codex-question");
      const bg = rows[i][0][2];
      if (cursor || bg < 0) continue;
      let end = i;
      for (let j = i + 1; j < lines.length && /^  /.test(lines[j]); j++) {
        if (rows[j].some(run => run[2] !== bg || (run[3] & (4 | 16)))) break;
        if (lines[j].trim()) end = j;
      }
      while (i < end) {
        i++;
        styles.set(i, lines[i].trim() ? "codex-part" : "codex-gap");
      }
    }
    return styles;
  }
  function activityGroups(lines, rows, prompts) {
    const groups = [];
    let fence = "", group = null, branch = false, kind;
    for (const [i, line] of lines.entries()) {
      if (prompts.has(i)) {
        group = null;
        continue;
      }
      const bullet = /^\s*[•◦●]\s+/.exec(line);
      const text = line.slice(bullet?.[0].length || 0).trim();
      const marker = /^(~{3,}|\x60{3,})/.exec(text)?.[0];
      if (fence || marker) {
        if (!fence) fence = marker;
        else if (marker?.startsWith(fence) && text === marker) fence = "";
        group = null;
        continue;
      }
      if (/^[›❯]|esc to cancel|enter to confirm|yes, proceed|allow once|是否允许|确认执行|请选择一项/i.test(text) ||
          rows[i].some(run => run[3] & 16)) {
        group = null;
        continue;
      }
      const head = bullet && activityKind(text);
      if (head) {
        if (!group) {
          group = {start:i, kinds:new Map()};
          groups.push(group);
        }
        kind = head;
        group.kinds.set(head, (group.kinds.get(head) || 0) + 1);
        branch = false;
      } else if (group && !bullet && (!text || /^[└├│┌┊┆↳…]/.test(text) ||
          (branch && /^ {4}/.test(line)) || (kind === "编辑" && /^\s+(?:[+@-]|\d+\s)/.test(line)))) {
        branch = !!text;
      } else group = null;
      if (group && text) group.end = i;
    }
    return groups;
  }
  // On narrow desktop splits Codex wraps even a single tool identifier
  // with hanging indents. Reassemble only its caption, never the grid.
  function activityCaption(lines, start, end, cols) {
    const first = lines[start].trim().replace(/^[•◦●] +/, "");
    const tool = /^(?:Called|Calling|已调用|正在调用)(?:\s+([\w.:-]+)|$)/.exec(first);
    if (!tool) return first;
    let i = start, part = tool[1];
    if (!part && start < end) part = lines[++i].match(/^\s*[└├] +([\w.:-]+)/)?.[1];
    if (!part) return first;
    let name = part;
    while (i < end && name.length < 96 && lines[i].length === cols && lines[i].endsWith(part)) {
      part = lines[++i].match(/^ {4,}([\w.:-]+)/)?.[1];
      if (!part) break;
      name += part;
    }
    return name.slice(0, 96);
  }
  function toggleGroup(t, line) {
    if (t !== target || !line.isConnected || !$("find-bar").hidden || inactive()) return;
    const before = line.getBoundingClientRect().top;
    if (openGroups.has(line)) openGroups.delete(line);
    else openGroups.add(line);
    decorateCodex(t, frozenRows(t));
    screen.scrollTop += line.getBoundingClientRect().top - before;
    if (t.browse) rememberSpot(t.browse);
    else if (follow || t.localAnchor) {
      // Keep reading an expanded activity when new output arrives. Only a
      // deliberate swipe away from this position can freeze and lock input.
      const pinned = screen.scrollHeight - screen.clientHeight - screen.scrollTop > 3;
      t.localAnchor = pinned ? line : null;
      follow = !pinned;
      followTop = screen.scrollTop;
      rememberSize();
      rememberScreenRead(t);
      bottomState();
    }
  }
  function codexLine(line, style, item) {
    const prior = codexRows.get(line);
    const key = item && [item.id, item.row, item.open, item.label].join("|");
    if (prior?.key === key && (prior?.style || "") === style) return;
    if (prior?.button) {
      if (prior.native) prior.button.replaceWith(...prior.button.childNodes);
      else {
        prior.button.remove();
        line.firstChild.replaceWith(...line.firstChild.childNodes);
      }
    }
    if (prior?.style) line.classList.remove(prior.style);
    if (style) line.classList.add(style);
    if (!item) {
      if (style) codexRows.set(line, {style});
      else codexRows.delete(line);
      return;
    }
    const native = !!item.id, action = item.open ? "收起" : "展开";
    const toggle = button(undefined, () => {
      if (native) toggleActivity(line, item);
      else toggleGroup(item.owner, line);
    }, native ? "codex-toggle native" : "codex-toggle local");
    toggle.setAttribute("aria-expanded", String(item.open));
    toggle.setAttribute("aria-label", action + (native ? "电脑上的活动 " : "本地活动 ") + item.label);
    if (native) {
      const spaces = line.textContent.match(/^ */)[0].length;
      toggle.style.setProperty("--indent", Math.min(32, spaces * 4) + "px");
      toggle.append(...line.childNodes);
    } else {
      // Do not add a synthetic heading to the text used by Copy and Find.
      const source = el("span");
      source.append(...line.childNodes);
      source.hidden = !item.open;
      line.append(source);
      toggle.dataset.caption = (item.open ? "▾ " : "▸ ") + item.label;
    }
    line.prepend(toggle);
    codexRows.set(line, {key, style, button:toggle, native, id:item.id});
  }
  function decorateCodex(t, rows) {
    const box = $("rows"), frame = t.frame;
    const enabled = !!frame?.codex && $("find-bar").hidden;
    if (!enabled && !screen.classList.contains("codex")) return;
    screen.classList.toggle("codex", enabled);
    const items = new Map(), styles = new Map();
    if (enabled) {
      const lines = rows.map(rowText);
      const prompts = t.fullOutput ? new Map() : promptStyles(lines, rows);
      if (frame.alternate) {
        // Compress only the unused space in a full-screen viewport. Never
        // change the row indexes used by the owner, or remove a cursor.
        let empty = 0;
        for (const [i, text] of lines.entries()) {
          if (!text.trim() && !rows[i].some(run => run[3] & 16)) {
            if (++empty > 1) styles.set(i, "codex-space");
          } else empty = 0;
          if (i >= lines.length - 2 && /(?:← for agents|for shortcuts|f2 to view| · [~/]|esc back|esc cancel)/.test(text))
            styles.set(i, "codex-footer");
        }
        for (const {row, id} of frame.codex.toggles || []) {
          const label = lines[row]?.trim();
          if (/^[▸▾] /.test(label))
            items.set(row, {owner:t, row, id, label:label.slice(2), open:label[0] === "▾"});
        }
      } else if (!t.fullOutput) {
        for (const {start, end, kinds} of activityGroups(lines, rows, prompts)) {
          const open = openGroups.has(box.children[start]);
          const summary = Array.from(kinds, ([kind, count]) => kind + " " + count).join(" · ");
          const label = summary + "　" + activityCaption(lines, start, end, frame.cols);
          items.set(start, {owner:t, label, open});
          for (let i = start + 1; i <= end; i++) styles.set(i, open ? "codex-detail" : "codex-space");
        }
      }
      if (!t.fullOutput) {
        for (const [i, text] of lines.entries()) {
          if (prompts.has(i)) styles.set(i, prompts.get(i));
          else if (!styles.has(i) && !text.trim() && !rows[i].some(run => run[3] & 16) &&
                     rows[i].some(run => run[2] >= 0)) {
            // The desktop draws the top and bottom padding of a question
            // as entire colored rows. In wrap mode there is already padding.
            styles.set(i, "codex-pad");
          }
        }
      }
    }
    for (let i = 0; i < box.childElementCount; i++)
      codexLine(box.children[i], styles.get(i) || "", items.get(i));
  }
  function codexReady(t) {
    return t === target && !!t?.frame?.codex && t.armed && canWrite(t) &&
      session.screen_bound === true && !writing && !composing && !editor && !t.browse;
  }
  // Codex can replace a live tool heading with a summary at the same
  // position. Confirm only new targets on the next read. An unrelated
  // change elsewhere on the screen must not block an existing group.
  function pendingActivities(before, frame) {
    const next = frame.codex?.toggles;
    if (!next?.length) return;
    const prior = before?.generation === frame.generation ? before?.codex?.toggles : null;
    const known = new Map(prior?.map(({row, id}) => [row, id]));
    const pending = new Set();
    for (const {row, id} of next) if (known.get(row) !== id) pending.add(id);
    return pending.size ? pending : undefined;
  }
  function toggleActivity(line, item) {
    const t = item.owner;
    if (t !== target || !line.isConnected || t.browse || inactive() || sheet.open) return;
    if (!t.armed) {
      if (canArm(t)) armInput(true);
      else toast("当前只读，展开这组活动需要终端输入权限");
      return;
    }
    const {row, id} = item;
    if (!codexReady(t) || !t.frame.codex.mouse || t.pivot || t.pendingActivities?.has(id) ||
        !t.frame.codex.toggles?.some(d => d.row === row && d.id === id)) return;
    // Keep the control in reach while the newly opened details push the
    // composer down. A later screen or a failed write cannot replay a tap.
    t.pivot = {id, row, open:item.open, label:item.label, top:line.getBoundingClientRect().top, until:performance.now() + 2200};
    send({kind:"codex", action:{name:"toggle", row, id}});
  }
  function placeActivity(t) {
    const p = t.pivot;
    if (!p) return false;
    const toggles = t.frame.codex?.toggles || [];
    if (!t.frame.codex || performance.now() > p.until) {
      t.pivot = null;
      return false;
    }
    if (toggles.some(item => item.id === p.id)) return true;
    const match = toggles.filter(d => {
      const text = rowText(t.frame.rows[d.row]).trim();
      return (text[0] === "▾") !== p.open && text.slice(2) === p.label;
    }).sort((a, b) => Math.abs(a.row - p.row) - Math.abs(b.row - p.row))[0];
    if (!match) return false;
    const line = $("rows").children[match.row];
    t.pivot = null;
    screen.scrollTop += line.getBoundingClientRect().top - p.top;
    follow = screen.scrollHeight <= screen.clientHeight + 1;
    bottomState();
    return true;
  }
  function codexMenu() {
    const t = target, frame = t?.frame;
    if (!frame?.codex || inactive() || writing || composing || editor) return;
    const items = el("div", "keypad codex-actions");
    const controls = [];
    if (!frame.alternate) controls.push(button(t.fullOutput ? "按活动分组" : "展开全部原文", () => {
      closeSheet();
      if (t !== target || !t.frame?.codex || t.frame.alternate) return;
      const spot = readingSpot();
      t.fullOutput = !t.fullOutput;
      decorateCodex(t, frozenRows(t));
      if (t.browse || t.screenRead) restoreSpot(t.browse || t.screenRead, spot);
      else if (follow) scrollEnd();
    }));
    if (codexReady(t)) {
      for (const [name, label] of [
        ["transcript", "完整记录 · Ctrl T"], ["inspect", "活动详情 · F4"],
        ["find", "查找 · F3"], ["warnings", "警告 · F2"],
        ["slash", "/ 命令"], ["mention", "@ 文件"], ["back_tab", "Shift Tab"], ["escape", "Esc"],
      ]) {
        if (name === "inspect" && !frame.alternate) continue;
        const insert = name === "slash" || name === "mention";
        const key = button(label, () => {
          closeSheet();
          if (!codexReady(t) || frame.generation !== t.frame.generation ||
              frame.alternate !== t.frame.alternate) return;
          if (insert && (field.value || !t.frame.codex.prompt)) return;
          if (name === "back_tab" || name === "escape") send({kind:"key", key:name});
          else send({kind:"codex", action:{name}});
        });
        key.dataset.action = name;
        items.append(key);
      }
      const multi = button("编辑多行提示", () => {
        closeSheet();
        if (codexReady(t) && t.frame.codex.prompt) editDraft(true);
      }, "primary");
      multi.id = "codex-prompt";
      controls.push(multi, items);
    } else if (!t.browse && canArm(t)) {
      const enable = button("启用输入", () => { closeSheet(); $("arm").click(); }, "primary");
      enable.id = "codex-arm";
      controls.push(enable);
    }
    const hint = el("p");
    hint.id = "codex-hint";
    modal("Codex CLI", hint, ...controls);
    updateCodexMenu(t);
  }
  // The composer cursor can disappear for one frame as a reply finishes.
  // Keep the user's menu and scroll position. Never enqueue a disabled tap.
  function updateCodexMenu(t) {
    if (!$("codex-hint")) return;
    const frame = t.frame, cx = frame?.codex;
    if (!cx) return closeSheet();
    const ready = codexReady(t);
    const multi = $("codex-prompt");
    if (multi) {
      multi.disabled = !ready || !cx.prompt;
      for (const key of sheet.querySelectorAll(".codex-actions button")) {
        const insert = key.dataset.action === "slash" || key.dataset.action === "mention";
        key.disabled = !ready || (insert && (!cx.prompt || !!field.value));
      }
    }
    if ($("codex-arm")) $("codex-arm").disabled = !canArm(t);
    const hint = t.armed && !ready ? "正在等待终端画面，快捷键已暂停。" :
      t.armed && !cx.prompt ? "回到 Codex 提示输入框后，可发多行提示、选命令和引用文件。" :
      t.armed && field.value ? "已有草稿。先发送或清空草稿，再选命令或引用文件。" :
      !frame.alternate ? "点活动组展开或收起，滑动回看。分组只影响手机显示。" :
      cx.mouse ? "上下滑动回看。启用输入后，在边缘继续滑动或点 ▸ 展开活动，会同步到电脑上的 Codex。" :
      "当前画面由 Codex 管理。可用方向键选择、回车确认、Esc 返回。";
    showMessage("codex-hint", hint);
  }
  $("codex").onclick = codexMenu;
  let font = 14, wrap = true, follow = true, previousRows = [];
  let followTop = 0, followLeft = 0;
  let screenWidth = 0, screenHeight = 0;
  function rememberSize() {
    screenWidth = screen.clientWidth;
    screenHeight = screen.clientHeight;
  }
  function updateWrap() {
    screen.classList.toggle("wrap", wrap);
    $("wrap").setAttribute("aria-pressed", String(wrap));
    $("wrap").textContent = wrap ? "自动换行" : "原始排版";
    if (wrap) screen.scrollLeft = 0;
  }
  function scrollEnd() {
    if (target?.browse || !$("find-bar").hidden) return;
    follow = true;
    if (target) target.localAnchor = target.screenRead = target.wheelPin = null;
    // Keep an editor's actual insertion point in view on a narrow phone.
    // Never resize the desktop PTY, and respect deliberate manual scrolling.
    const alternate = target?.frame?.alternate;
    const cell = alternate || !wrap ? screen.querySelector(".cursor")?.getBoundingClientRect() : null;
    const area = cell && screen.getBoundingClientRect();
    if (cell && alternate) {
      if (cell.top < area.top + 6) screen.scrollTop -= area.top + 12 - cell.top;
      else if (cell.bottom > area.bottom - 6) screen.scrollTop += cell.bottom + 12 - area.bottom;
    } else {
      screen.scrollTop = screen.scrollHeight;
    }
    if (!wrap && cell) {
      if (cell.left < area.left + 6) screen.scrollLeft -= area.left + 12 - cell.left;
      else if (cell.right > area.right - 6) screen.scrollLeft += cell.right + 12 - area.right;
    }
    followTop = screen.scrollTop;
    followLeft = screen.scrollLeft;
    rememberSize();
    bottomState();
  }
  const bottomButton = $("bottom");
  function bottomState() {
    const t = target, reviewing = !!t?.browse;
    const remote = !!(t?.armed && t.frame?.codex?.latest && !reviewing);
    const label = bottomButton.querySelector("span");
    bottomButton.classList.toggle("remote-latest", remote);
    label.hidden = !reviewing && !remote;
    const text = remote ? "回到底部" : "回到实时";
    if (label.textContent !== text) label.textContent = text;
    bottomButton.setAttribute("aria-label", reviewing ? "回到实时画面" :
      remote ? "回到 Codex 底部" : "回到最新输出");
    bottomButton.disabled = remote && !codexReady(t);
    bottomButton.hidden = !reviewing && !remote && follow;
  }
  let returnTap = null;
  function toLatest() {
    if (bottomButton.hidden || inactive() || !target || !$("find-bar").hidden || sheet.open) return;
    if (target.browse) return returnLive(target);
    if (bottomButton.classList.contains("remote-latest")) {
      if (!codexReady(target) || !target.frame.codex.latest) return;
      send({kind:"codex", action:{name:"latest"}});
    }
    scrollEnd();
  }
  // During a fling the first tap can stop inertia without producing a
  // click. Handle only a single short touch on the read-only return button.
  // Finish after touchend so no tap lands on the controls appearing below.
  bottomButton.addEventListener("pointerdown", event => {
    if (!target?.browse || !event.isTrusted || event.pointerType !== "touch" || !event.isPrimary) return;
    returnTap = {id:event.pointerId, x:event.clientX, y:event.clientY, time:event.timeStamp, view:target.view};
  });
  document.addEventListener("touchstart", event => {
    if (event.touches.length > 1) {
      pull = null;
      if (returnTap) returnTap.cancelled = true;
      stopPages();
    }
  }, {passive:true});
  function trackReturn(event) {
    if (returnTap?.id !== event.pointerId) return;
    if (Math.hypot(event.clientX - returnTap.x, event.clientY - returnTap.y) > 10)
      returnTap.cancelled = true;
  }
  bottomButton.addEventListener("pointermove", trackReturn);
  bottomButton.addEventListener("pointercancel", () => { returnTap = null; });
  bottomButton.addEventListener("pointerup", event => {
    const tap = returnTap;
    if (!tap || tap.id !== event.pointerId || !event.isTrusted) return;
    trackReturn(event);
    tap.released = true;
    if (event.timeStamp - tap.time > 600 ||
        !bottomButton.contains(document.elementFromPoint(event.clientX, event.clientY))) tap.cancelled = true;
    requestAnimationFrame(() => {
      if (returnTap !== tap) return;
      returnTap = null;
      if (!tap.cancelled && target?.view === tap.view && target.browse) toLatest();
    });
  });
  bottomButton.addEventListener("touchend", event => {
    if (returnTap?.released && event.cancelable) event.preventDefault();
  }, {passive:false});
  bottomButton.onclick = event => {
    const cancelled = returnTap?.cancelled;
    returnTap = null;
    if (!cancelled || !event.detail) toLatest();
  };
  function hasHistory(t) {
    // On a fresh terminal the full output may still be in the first
    // frame. Freeze that too when it extends above the phone viewport.
    return t.frame && !t.frame.alternate && (t.frame.history_cursor || t.frame.history ||
      (session?.history && followTop > 24));
  }
  function viewingEarlier(t) {
    return !follow && hasHistory(t) && (session?.history || t.frame.history_cursor) &&
      screen.scrollTop < followTop - 24;
  }
  screen.addEventListener("scroll", () => {
    const t = target;
    if (!t || !$("find-bar").hidden) return;
    // Closing a soft keyboard or rotating can clamp scrollTop before the
    // ResizeObserver fires. That movement is not a swipe into history.
    if ((follow || t.browse || t.screenRead) && (screenWidth !== screen.clientWidth || screenHeight !== screen.clientHeight))
      return followResize();
    if (t.browse) {
      const direction = screen.scrollTop - t.browse.top;
      rememberSpot(t.browse);
      if (direction) nearEdge(t, direction < 0 ? "older" : "newer");
      return;
    }
    if (t.localAnchor && (!t.localAnchor.isConnected ||
        screen.scrollHeight - screen.clientHeight - screen.scrollTop < 3)) t.localAnchor = null;
    const onCursor = !t.localAnchor && Math.abs(followTop - screen.scrollTop) < 3 &&
      Math.abs(followLeft - screen.scrollLeft) < 3;
    follow = onCursor || (!t.localAnchor && !t.frame?.alternate && wrap &&
      screen.scrollHeight - screen.clientHeight - screen.scrollTop < 28);
    bottomState();
    rememberScreenRead(t);
    if (viewingEarlier(t)) {
      if (writing && t.moves.length) {
        t.moves.length = 0;
        access();
      }
      beginHistory(t);
    }
  }, {passive: true});
  // Keep the user's choice across history, reconnects and pane switches.
  // A full-screen application and its underlying shell have separate layouts.
  const surface = frame => frame.alternate ? "alternate" : "primary";
  $("wrap").onclick = () => {
    const t = target;
    if (!t?.frame) return;
    wrap = !wrap;
    const key = paneKey(t.machine, t.pane);
    const layout = layouts.get(key) || {generation:t.frame.generation};
    layout[surface(t.frame)] = wrap;
    layouts.set(key, layout);
    updateWrap();
    followResize();
  };

  // Keep the first visible line fixed, including duplicate lines and a
  // partially wrapped top row. A browser's own scroll anchoring is unreliable
  // across prepends on mobile, and a screen overlay may cover the text.
  function readingSpot() {
    const lines = $("rows").children, top = screen.getBoundingClientRect().top;
    let low = 0, high = lines.length;
    while (low < high) {
      const mid = (low + high) >>> 1;
      if (lines[mid].getBoundingClientRect().bottom <= top + 1) low = mid + 1;
      else high = mid;
    }
    const line = lines[low];
    if (!line) return null;
    const rect = line.getBoundingClientRect();
    return {line, offset:rect.top - top, height:rect.height};
  }
  function rememberSpot(book) {
    rememberSize();
    book.top = screen.scrollTop;
    book.spot = readingSpot();
  }
  // Reading inside a live grid doesn't open a history book. Keep a
  // separate position so a font, orientation or wrap change can reflow
  // the same line without choosing a different desktop screen coordinate.
  function rememberScreenRead(t) {
    if (follow || t.browse || (!t.frame?.alternate && !t.localAnchor)) t.screenRead = null;
    else {
      if (!t.screenRead) t.screenRead = {};
      rememberSpot(t.screenRead);
    }
  }
  function restoreSpot(book, spot, step = 0) {
    let change = step;
    if (spot?.line.isConnected && spot.height) {
      const rect = spot.line.getBoundingClientRect();
      const offset = spot.offset < 0 ? spot.offset * rect.height / spot.height : spot.offset;
      // The history header already pushed the first row down. Count that
      // space toward the requested overlap, even on a short landscape pane.
      if (step < 0 && offset > 0) change = Math.min(0, step + offset);
      change += rect.top - screen.getBoundingClientRect().top - offset;
    }
    // Apply the anchor and the gesture together. With a short live frame,
    // a separate restore would hit the end of the scroll range first and
    // the following relative scroll would skip part of the new page.
    if (Math.abs(change) >= .5) screen.scrollTop += change;
    rememberSpot(book);
  }
  function displayRows(frame) {
    let end = frame.rows.length;
    if (!frame.alternate) while (end && !frame.rows[end - 1].length) end--;
    return frame.rows.slice(0, end);
  }
  function pageOf(rows, key, cursor, clipped) {
    let units = 0, runs = 0;
    for (const row of rows) {
      runs += row.length;
      for (const [text] of row) units += text.length;
    }
    return {rows, key, cursor, clipped, units, runs};
  }
  function framePage(f) {
    return pageOf(displayRows(f), null, f.history_cursor || "", f.clipped);
  }
  function frozenRows(t) {
    return t.browse ? t.browse.pages.slice().reverse().flatMap(p => p.rows) : t.frame.rows;
  }
  // Keep a bounded, contiguous window in the DOM. A short stack of opaque
  // cursors lets a downward scroll bring newer pages back without retaining
  // their text. The initial frame stays in memory only until this view ends.
  function overBudget(pages) {
    let lines = 0, units = 0, runs = 0;
    for (const page of pages) {
      lines += page.rows.length;
      units += page.units;
      runs += page.runs;
    }
    return lines > 1536 || units > 512 * 1024 || runs > 16384;
  }
  function insertPage(book, page, edge, step, origin) {
    const older = edge === "older", box = $("rows"), spot = readingSpot();
    const pages = older ? [...book.pages, page] : [page, ...book.pages];
    const removed = [];
    while (pages.length > 2 && overBudget(pages))
      removed.push(older ? pages.shift() : pages.pop());
    const count = removed.reduce((n, p) => n + p.rows.length, 0);
    if (count) {
      // A slow relay can return after the reader has already turned around.
      // Don't evict any currently visible line in order to display that page.
      const area = screen.getBoundingClientRect();
      const index = older ? box.childElementCount - count : count - 1;
      const limit = box.children[index].getBoundingClientRect();
      if (older ? limit.top < area.bottom : limit.bottom > area.top) return;
    }
    if (older) {
      for (const old of removed) book.newer.push(old.key);
      if (book.newer.length > 1000) {
        book.newer.splice(0, book.newer.length - 1000);
        book.truncated = true;
      }
    } else book.newer.pop();
    book.pages = pages;
    const nodes = page.rows.map(lineNode);
    if (older) box.prepend(...nodes);
    else box.append(...nodes);
    for (let i = 0; i < count; i++)
      (older ? box.lastElementChild : box.firstElementChild).remove();
    if (target.frame.codex && !target.fullOutput) decorateCodex(target, frozenRows(target));
    historyControls(book);
    const still = Math.abs(screen.scrollTop - origin) < 3;
    restoreSpot(book, spot, still ? step : 0);
    return true;
  }
  function edgeCursor(book, edge) {
    return edge === "older" ? book.pages.at(-1).cursor || undefined : book.newer.at(-1);
  }
  function historyControls(book) {
    for (const edge of ["older", "newer"]) {
      const button = $(edge), error = book.errors[edge], end = edgeCursor(book, edge) === undefined;
      button.hidden = !$("find-bar").hidden || (edge === "newer" && end && !book.truncated);
      button.disabled = !!book.busy || end || error === "expired";
      button.dataset.error = String(!!error);
      button.textContent = book.busy === edge ? "正在读取…" :
        error === "expired" ? "这段记录已失效，请回到实时重新读取" :
        error ? "暂时无法读取，点此重试" :
        end ? edge === "older" ? "已到可读记录开头" : "请回到实时查看最新输出" :
        edge === "older" ? "载入更早内容" : "载入较新内容";
    }
    $("dimensions").textContent = "本段 " + $("rows").childElementCount + " 行";
    $("clip").hidden = !book.pages.some(p => p.clipped);
    updateFindPage(book);
  }
  async function loadPage(t, edge, step = 0, lookup = false) {
    const book = t?.browse, owner = session, searching = !$("find-bar").hidden;
    if (!book || !owner || book.busy || book.errors[edge] === "expired" || t !== target ||
        inactive() || lookup !== searching) return;
    const cursor = edgeCursor(book, edge), origin = screen.scrollTop;
    if (cursor === undefined) return;
    if (cursor === null) return insertPage(book, framePage(t.frame), edge, step, origin);
    const controller = new AbortController();
    t.abort = controller;
    const current = () => target === t && t.browse === book && session === owner && t.abort === controller;
    book.busy = edge;
    book.errors[edge] = "";
    historyControls(book);
    try {
      // A terminal publishing its screen can briefly defer this read. Only
      // an explicit busy reply may retry the exact same, read-only cursor.
      const read = {...identity(t), generation:t.frame.generation, cursor};
      let data;
      for (const delay of [0, 150, 400]) {
        if (delay) {
          await new Promise(resolve => {
            const done = () => {
              clearTimeout(timer);
              controller.signal.removeEventListener("abort", done);
              resolve();
            };
            const timer = setTimeout(done, delay);
            controller.signal.addEventListener("abort", done, {once:true});
          });
          if (!current() || inactive() || t.view !== read.view || t.frame?.generation !== read.generation ||
              cursor !== edgeCursor(book, edge) || (book.pending && book.pending !== edge)) return;
        }
        data = await post("/history", read, owner, controller.signal);
        if (!current()) return;
        if (data.status !== "busy") break;
      }
      if (data.status === "gone") {
        dirCache = null;
        return lost(t);
      }
      if (data.status !== "history" || !Array.isArray(data.rows) ||
          !data.rows.length || data.rows.length > 96 || typeof data.cursor !== "string" ||
          data.cursor === cursor || (edge === "newer" && data.cursor !== book.pages[0].key)) {
        book.errors[edge] = data.status === "busy" ? "retry" : "expired";
        return;
      }
      const page = pageOf(data.rows, cursor, data.cursor, data.clipped);
      if (lookup) {
        if (sheet.open) return;
        // Remove the old mark before prepending rows changes their indices.
        // Keep the user's position when there is no match on this page.
        const selected = matches[hit], still = Math.abs(screen.scrollTop - origin) < 3;
        unmark();
        book.limit = !insertPage(book, page, edge, step, origin);
        findText({selected, still, count:book.limit ? 0 : page.rows.length});
      } else insertPage(book, page, edge, step, origin);
    } catch (error) {
      if (!current() || expired(error, owner)) return;
      book.errors[edge] = [400, 403, 404, 409].includes(error.code) ? "expired" : "retry";
      book.draft = null;
    } finally {
      if (current()) {
        t.abort = book.busy = null;
        historyControls(book);
        const pending = book.pending;
        book.pending = null;
        if (pending) nearEdge(t, pending);
      }
    }
  }
  function nearEdge(t, edge) {
    const distance = edge === "older" ? screen.scrollTop :
      screen.scrollHeight - screen.clientHeight - screen.scrollTop;
    if (distance >= Math.min(screen.clientHeight * .8, 480) || t.browse.errors[edge]) return;
    // A fast flick can reach the opposite edge before a relay responds.
    // Recheck the latest position after that request, never read in parallel.
    if (t.browse.busy && t.browse.busy !== edge) t.browse.pending = edge;
    else loadPage(t, edge);
  }
  function reviewLabels(active) {
    $("terminal").classList.toggle("reviewing", active);
    bottomState();
    screen.setAttribute("aria-label", active ? "终端历史，只读" : "终端画面");
    $("find").title = active ? "查找本段历史" : "暂停并查找画面";
    $("find").setAttribute("aria-label", $("find").title);
  }
  function beginHistory(t, jump = 0) {
    if (!t?.ready || !t.frame || t.frame.alternate || t.browse || writing || composing || editor ||
        inactive() || !$("find-bar").hidden) return;
    const spot = readingSpot();
    const draft = t.armed && field.value ?
      {text:field.value, generation:t.frame.generation, alternate:t.frame.alternate, submit:appendEnter} : t.draft;
    retire(t);
    t.ready = follow = false;
    disarm();
    const book = t.browse = {pages:[framePage(t.frame)], newer:[], errors:{}, draft};
    access();
    reviewLabels(true);
    $("bottom").hidden = false;
    pausedStatus();
    historyControls(book);
    restoreSpot(book, spot);
    if (draft) toast("输入已锁定。回到实时并启用输入后可继续编辑。");
    if (jump) {
      // When the whole current frame fits, a swipe or History tap must
      // actually reveal an older passage, even on a slow first request.
      const step = screen.scrollTop - jump;
      screen.scrollTop = Math.max(0, step);
      loadPage(t, "older", Math.min(0, step));
    } else nearEdge(t, "older");
  }
  function returnLive(t) {
    restart(t, t.browse.draft);
  }
  $("history").onclick = () => beginHistory(target, screen.clientHeight * .75);
  function historyStep() {
    // Leave two rows above the floating return button when paging by tap.
    const bottom = $("bottom").getBoundingClientRect().top - screen.getBoundingClientRect().top;
    return Math.max(screen.clientHeight / 2, bottom - font * 3);
  }
  $("older").onclick = () => loadPage(target, "older", -historyStep());
  $("newer").onclick = () => loadPage(target, "newer", historyStep());
  // Let the browser pan long lines and move through the phone's own
  // viewport first. Only the unused part of an intentional vertical drag
  // can turn into a wheel gesture, never inertia, zoom or a programmatic
  // scroll. Ordinary shells always use read-only history pages.
  let pull;
  const hasSelection = () => window.getSelection()?.isCollapsed === false;
  screen.addEventListener("touchstart", event => {
    pull = null;
    const t = target;
    if (t) t.wheelPin = null;
    if (!t?.frame || event.touches.length !== 1 || event.target.closest?.(".history-edge") ||
        window.visualViewport?.scale > 1.02 || hasSelection() || !$("find-bar").hidden) return;
    const touch = event.touches[0];
    const wheel = event.isTrusted && t.frame.codex?.mouse && codexReady(t) && !pageHold;
    pull = {x:touch.clientX, y:touch.clientY, view:t.view, id:touch.identifier, wheel, reviewing:!!t.browse,
      older:Math.max(0, screen.scrollTop),
      newer:Math.max(0, screen.scrollHeight - screen.clientHeight - screen.scrollTop)};
  }, {passive:true});
  screen.addEventListener("touchmove", event => {
    if (!pull) return;
    if (event.touches.length !== 1 || target?.view !== pull.view || !target.frame ||
        window.visualViewport?.scale > 1.02 || hasSelection()) {
      pull = null;
      return;
    }
    const touch = event.touches[0], dy = touch.clientY - pull.y, dx = Math.abs(touch.clientX - pull.x);
    if (dx > 20 && dx > Math.abs(dy)) pull = null;
  }, {passive:true});
  screen.addEventListener("touchcancel", () => { pull = null; }, {passive:true});
  // Wheel ticks move desktop grid rows. On a phone a grid row can fill
  // several lines, and the composer and footer stay fixed in Codex. Only
  // count output that actually fits at this edge and keep an overlap.
  function wheelRows(t, older, distance) {
    const capacity = Math.max(1, t.frame.rows.length - 8);
    const visible = Math.max(1, Math.floor(screen.clientHeight / (font * 1.52)) - 7);
    const limit = Math.min(16, capacity, visible);
    if (!wrap) return Math.max(1, Math.min(limit, Math.round(distance / (font * 1.65))));
    const area = screen.getBoundingClientRect(), rows = $("rows").children;
    let count = 0, height = 0, steps = 0;
    for (let i = 0; i < rows.length && count < limit + 2; i++) {
      const index = older ? i : rows.length - 1 - i, row = rows[index];
      const rect = row.getBoundingClientRect();
      if (older ? rect.bottom > area.bottom + 1 : rect.top < area.top - 1) break;
      if (!rect.height || row.matches(".codex-question, .codex-part, .codex-compose, .codex-footer, .grid-rule")) continue;
      const text = row.textContent.trim();
      if (!text || /^↓ Back to bottom/.test(text)) continue;
      // A repeated continuation or separator can be recycled in another
      // place by syncRows. Pin only a recognizable line near this edge.
      const key = previousRows[index];
      if (count < 3 && !t.wheelPin && previousRows.indexOf(key) === previousRows.lastIndexOf(key)) {
        // The finger may already have crossed part of the local viewport.
        // Consume only the remaining travel when changing desktop frames.
        const margin = Math.min(72, area.height * .15);
        const edge = older ? Math.min(rect.bottom + distance, area.bottom - margin) :
          Math.max(rect.top - distance, area.top + margin);
        t.wheelPin = {row, older, edge, width:area.width, height:area.height, until:performance.now() + 1800};
      }
      count++;
      height += rect.height;
      if (height <= distance) steps++;
      if (count >= steps + 2) break;
    }
    return Math.max(1, count - 2);
  }
  // The next rows might wrap much more than the ones we measured. Keep
  // the last passage in sight even across a partial Codex repaint. This
  // corrects only the local viewport and never emits a second wheel event.
  function keepWheelOverlap(t) {
    const p = t.wheelPin;
    if (!p) return;
    const area = screen.getBoundingClientRect();
    if (follow || !wrap || !t.frame?.codex?.mouse || !t.frame.alternate ||
        t.pivot || !p.row.isConnected || performance.now() > p.until ||
        area.width !== p.width || area.height !== p.height) {
      t.wheelPin = null;
      return;
    }
    const rect = p.row.getBoundingClientRect();
    const change = (p.older ? rect.bottom : rect.top) - p.edge;
    if (p.older ? change > 0 : change < 0) screen.scrollTop += change;
  }
  screen.addEventListener("touchend", event => {
    const p = pull, t = target;
    pull = null;
    if (!p || event.touches.length || event.changedTouches.length !== 1 || t?.view !== p.view ||
        !t.frame || sheet.open || pageHold || hasSelection() || window.visualViewport?.scale > 1.02 ||
        !$("find-bar").hidden) return;
    const touch = event.changedTouches[0], dy = touch.clientY - p.y, dx = Math.abs(touch.clientX - p.x);
    if (p.id !== touch.identifier || Math.abs(dy) <= 28 || Math.abs(dy) <= dx * 1.5) return;
    const edge = dy > 0 ? "older" : "newer";
    if (!p.wheel) {
      // Only pull at an existing edge. Inserting a page on touchmove lets
      // the browser pan through it again before the same finger lifts.
      if (p[edge] > 1 || p.reviewing !== !!t.browse) return;
      const amount = Math.min(Math.abs(dy), screen.clientHeight * .75);
      if (t.browse) loadPage(t, edge, dy > 0 ? -amount : amount);
      else if (dy > 0 && t.frame.history_cursor) beginHistory(t, amount);
      else if (dy >= 56 && t.ready && t.topHint !== surface(t.frame) &&
               !writing && !composing && $("toast").hidden) {
        t.topHint = surface(t.frame);
        if (!t.frame.alternate) toast("已到可读记录开头");
        else if (t.frame.codex?.mouse && canArm(t)) toast("启用输入后可继续滑动，回看电脑上的 Codex 记录");
        else if (t.armed) toast("全屏应用自行翻页。若支持，可固定翻页键后点 PgUp。");
        else toast("全屏应用自行管理历史。点右上角「…」查看翻页说明。");
      }
      return;
    }
    if (!event.isTrusted || !codexReady(t) || !t.frame.alternate || !t.frame.codex.mouse) return;
    const extra = Math.abs(dy) - p[edge];
    if (extra < 42 || Math.abs(dy) < dx * 1.6) return;
    const lines = wheelRows(t, dy > 0, extra);
    follow = false;
    $("bottom").hidden = false;
    send({kind:"codex", action:{name:"scroll", lines:dy > 0 ? -lines : lines}});
  }, {passive:true});
  // Delta references reuse immutable row arrays, including after a scroll.
  // Weak keys let the previous view and its text go on reset.
  const signatures = new WeakMap();
  function signature(row) {
    if (!signatures.has(row)) signatures.set(row, JSON.stringify(row));
    return signatures.get(row);
  }
  function syncRows(box, rows) {
    const next = rows.map(signature);
    let start = 0, end = next.length, oldEnd = previousRows.length;
    while (start < end && next[start] === previousRows[start]) start++;
    while (start < end && start < oldEnd && next[end-1] === previousRows[oldEnd-1]) {
      end--;
      oldEnd--;
    }
    if (start === end && start === oldEnd) return;
    // Typing usually only changes the prompt. Replace it in one mutation.
    if (end === oldEnd && end === start + 1) {
      box.children[start].replaceWith(lineNode(rows[start]));
      previousRows = next;
      return;
    }
    // A scrolling log changes the cursor row as well as the lines at each
    // edge. Consume matching nodes in order, once per occurrence, even if
    // the gateway used the same row reference for several identical lines.
    const pool = new Map();
    for (let i = oldEnd - 1; i >= start; i--) {
      const key = previousRows[i];
      if (!pool.has(key)) pool.set(key, []);
      pool.get(key).push(box.children[i]);
    }
    const lines = [];
    for (let i = start; i < end; i++) {
      lines.push(pool.get(next[i])?.pop() || lineNode(rows[i]));
    }
    for (const group of pool.values()) for (const unused of group) unused.remove();
    // Removing expired rows first leaves the usual scrolling run in place.
    let at = box.children[start] || null;
    if (!at) box.append(...lines);
    else {
      for (const line of lines) {
        if (line === at) at = at.nextSibling;
        else box.insertBefore(line, at);
      }
    }
    previousRows = next;
  }
  function render(frame) {
    const box = $("rows");
    const rows = displayRows(frame);
    // Preserve the passage being read when new output shifts it up. A
    // full-screen editor tracks screen coordinates instead of log lines.
    let anchor, top;
    if (!follow && !frame.alternate) {
      const area = screen.getBoundingClientRect();
      anchor = document.elementFromPoint(area.left + area.width / 2, area.top + area.height / 2)
        ?.closest("#rows > div");
      top = anchor?.getBoundingClientRect().top;
    }
    syncRows(box, rows);
    decorateCodex(target, rows);
    const dimensions = frame.cols + " × " + (frame.rows.length - frame.history) +
      (frame.alternate ? " · TUI" : "");
    if ($("dimensions").textContent !== dimensions) $("dimensions").textContent = dimensions;
    $("clip").hidden = !frame.clipped;
    if (!placeActivity(target)) {
      keepWheelOverlap(target);
      if (follow) scrollEnd();
      else if (anchor?.isConnected) screen.scrollTop += anchor.getBoundingClientRect().top - top;
    }
    rememberScreenRead(target);
  }
  // Freeze the bounded, already-redacted screen. Only decorate the active
  // hit, even if a single character matches every cell in the frame.
  const findQuery = $("find-query");
  let matches = [], hit = -1, moreMatches = false, findComposing = false;
  function updateFindPage(book) {
    const button = $("find-older");
    button.hidden = !book || $("find-bar").hidden || !findQuery.value;
    if (button.hidden) return;
    const error = book.errors.older, end = edgeCursor(book, "older") === undefined;
    button.disabled = findComposing || !!book.busy || end || error === "expired";
    button.dataset.error = String(!!error);
    button.textContent = book.busy ? "读取中…" : error === "expired" ? "记录失效" : error ? "重试本页" :
      end ? "已到开头" : book.limit ? "先到段首" : "再查一页";
    button.title = button.disabled || book.limit ? button.textContent : "载入更早一页并继续查找";
  }
  $("find-older").onclick = () => {
    const book = target?.browse;
    if (!book || !findQuery.value || findComposing || sheet.open) return;
    if (book.limit) {
      // Reaching the memory bound must not evict the visible passage. Let
      // the user explicitly move to the oldest loaded line before paging.
      screen.scrollTop = 0;
      book.limit = false;
      updateFindPage(book);
    } else loadPage(target, "older", 0, true);
  };
  function unmark() {
    if (hit < 0) return;
    const { row } = matches[hit];
    $("rows").children[row].replaceWith(lineNode(frozenRows(target)[row]));
    hit = -1;
  }
  function clearFind() {
    findComposing = false;
    findQuery.value = "";
    $("find-bar").hidden = true;
    $("find-older").hidden = true;
    $("find-count").textContent = "";
    $("copy-label").textContent = "复制可见行";
    matches = [];
    hit = -1;
  }
  function moveHit(step, reveal = true) {
    if (!matches.length) return;
    const next = (hit + step + matches.length) % matches.length;
    unmark();
    hit = next;
    const {row, start, end} = matches[hit];
    const line = $("rows").children[row];
    line.classList.add("found");
    let offset = 0;
    const walker = document.createTreeWalker(line, NodeFilter.SHOW_TEXT);
    const nodes = [];
    while (walker.nextNode()) nodes.push(walker.currentNode);
    for (const node of nodes) {
      const text = node.textContent;
      const from = Math.max(0, start - offset), to = Math.min(text.length, end - offset);
      offset += text.length;
      if (from >= to) continue;
      const parts = [text.slice(0, from), el("mark", "", text.slice(from, to)), text.slice(to)];
      node.replaceWith(...parts);
    }
    $("find-count").textContent = (hit + 1) + " / " + matches.length + (moreMatches ? "+" : "");
    if (reveal) line.querySelector("mark")?.scrollIntoView({block: "center", inline: "nearest"});
  }
  function findText(page) {
    unmark();
    matches = [];
    moreMatches = false;
    const text = findQuery.value;
    if (text) {
      const pattern = new RegExp(text.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"), "giu");
      search: for (const [row, line] of Array.from($("rows").children).entries()) {
        for (const m of line.textContent.matchAll(pattern)) {
          if (matches.length >= 1000) {
            moreMatches = true;
            break search;
          }
          matches.push({row, start: m.index, end: m.index + m[0].length});
        }
      }
    }
    $("find-count").textContent = text ? "0 / 0" : "";
    $("copy-label").textContent = matches.length ? "复制匹配行" : "复制可见行";
    $("find-prev").disabled = $("find-next").disabled = !matches.length;
    updateFindPage(target?.browse);
    if (!page) return moveHit(1);
    let added = 0;
    while (added < matches.length && matches[added].row < page.count) added++;
    if (added && page.still) return moveHit(added);
    const selected = page.selected;
    const prior = selected && matches.findIndex(m => m.row === selected.row + page.count &&
      m.start === selected.start);
    moveHit(prior >= 0 ? prior + 1 : 1, false);
    if (!page.count) toast("已到本段上限。点「先到段首」后可向前查找。");
    else if (!added) toast("又查了 " + page.count + " 行，未发现新的匹配");
    else toast("更早一页有匹配，点箭头查看");
  }
  $("find").onclick = () => {
    const t = target;
    if (!t?.frame || t.armed || writing || !(t.ready || t.browse)) return;
    const spot = t.browse && readingSpot();
    retire(t);
    t.ready = false;
    $("find-bar").hidden = false;
    decorateCodex(t, frozenRows(t));
    $("find-close").setAttribute("aria-label", t.browse ? "关闭查找并继续回看" : "关闭查找并恢复实时画面");
    if (t.browse) {
      historyControls(t.browse);
      restoreSpot(t.browse, spot);
      findQuery.placeholder = "查找本段历史";
    } else findQuery.placeholder = "查找画面";
    pausedStatus();
    access();
    findText();
    findQuery.focus({preventScroll:true});
  };
  $("find-close").onclick = () => {
    if (!target) return;
    if (target.browse) {
      retire(target);
      target.browse.limit = false;
      unmark();
      const spot = readingSpot();
      clearFind();
      decorateCodex(target, frozenRows(target));
      pausedStatus();
      access();
      historyControls(target.browse);
      restoreSpot(target.browse, spot);
    } else restart(target, target.draft);
    $("pane-title").focus({preventScroll:true});
  };
  $("find-next").onclick = () => moveHit(1);
  $("find-prev").onclick = () => moveHit(-1);
  function updateQuery() {
    if (inactive() || $("find-bar").hidden || !target?.frame) {
      findQuery.value = "";
      return;
    }
    if (target?.browse) {
      retire(target);
      target.browse.limit = false;
    }
    if (findComposing) return updateFindPage(target.browse);
    findText();
  }
  findQuery.addEventListener("compositionstart", () => { findComposing = true; updateQuery(); });
  findQuery.addEventListener("compositionend", () => { findComposing = false; updateQuery(); });
  findQuery.oninput = updateQuery;
  findQuery.onkeydown = event => {
    if (findComposing || event.isComposing || event.keyCode === 229) return;
    if (event.key === "Escape" || event.key === "Enter") {
      event.preventDefault();
      if (event.key === "Escape") $("find-close").click();
      else moveHit(event.shiftKey ? -1 : 1);
    }
  };

  function resetScreen() {
    pull = returnTap = null;
    screen.classList.remove("codex");
    $("codex").hidden = true;
    if (target) target.browse = null;
    reviewLabels(false);
    $("older").hidden = $("newer").hidden = $("history").hidden = true;
    clearFind();
    $("rows").replaceChildren();
    previousRows = [];
    $("dimensions").textContent = "";
    $("clip").hidden = true;
    screen.scrollLeft = 0;
    scrollEnd();
  }
  function pausedStatus() {
    // Neither history nor find polls /frame. Only the catalog can confirm
    // that the connection is back, even while the search bar stays open.
    const reading = $("find-bar").hidden;
    if (!target?.frame || (reading && !target.browse)) return;
    if (!$("list-error").hidden) status("连接中断", "bad");
    else status(reading ? "回看中" : "已暂停", "paused");
  }
  function status(text, state = "") {
    if ($("live").textContent !== text) $("live").textContent = text;
    $("live").dataset.state = state;
  }
  function waiting(text, retry = false) {
    $("waiting").hidden = !text;
    $("wait-text").textContent = text;
    $("reload").hidden = !retry;
  }
  function connectedPane(t) {
    const host = machines.find(m => m.id === t.machine);
    return host?.online && host.panes.find(p => p.id === t.pane.id);
  }
  function canArm(t) {
    return !!(t && t === target && !t.returning && !t.recheck && session?.control && t.ready &&
      !t.browse && t.frame?.writable && connectedPane(t)?.writable && !inactive() && performance.now() - t.seen < 7000 &&
      (!session.handoff || session.handoff.catalog));
  }
  function canWrite(t) {
    return canArm(t) && !session.handoff;
  }
  // Only short, explicit bursts of navigation may wait for a receipt.
  // Never queue a submission, text, control chord or destructive key.
  const movement = new Set(["up", "down", "left", "right", "home", "end", "page_up", "page_down"]);
  function canBuffer(t) {
    return writing?.movement && writing.target === t && writing.view === t.view &&
      t.moves.length < 3 && t.armed && canWrite(t) && !composing && !viewingEarlier(t);
  }
  function access() {
    if (pageHold && !validHold(pageHold)) stopPages();
    const t = target;
    if (!t) return;
    const handoff = session?.handoff;
    if (handoff?.catalog && t.seen >= handoff.until) session.handoff = null;
    const verifying = !!session?.handoff;
    const chords = supportsChords(t);
    if (chordPad && !currentChords(t)) closeChords();
    $("chord-open").hidden = !chords && !canOpenForChords(t);
    $("chord-open").setAttribute("aria-controls", chords ? "chord-pad" : "sheet");
    const may = session?.control && t.pane.writable && t.frame?.writable !== false;
    const stale = t.frame && !t.ready && t.failures > 0;
    $("find").hidden = t.armed || !$("find-bar").hidden;
    $("find").disabled = !(t.ready || t.browse) || !!writing;
    $("copy-lines").hidden = !t.frame || (!t.browse && $("find-bar").hidden);
    $("history").hidden = !!t.browse || !$("find-bar").hidden || !hasHistory(t);
    $("history").disabled = !t.ready || !!writing || composing;
    $("pin-keys").hidden = !t.armed || !t.frame?.alternate || !!chordPad;
    $("codex").hidden = !t.frame?.codex || !$("find-bar").hidden;
    $("codex").disabled = !!writing || composing || !(t.ready || t.browse);
    if (sheet.open) updateCodexMenu(t);
    bottomState();
    if (t.frame?.codex) {
      if (t.pivot && performance.now() > t.pivot.until) t.pivot = null;
      for (const node of $("rows").querySelectorAll(".codex-toggle.native")) {
        const pending = t.armed && t.pendingActivities?.has(codexRows.get(node.parentElement)?.id);
        if (pending) node.setAttribute("aria-busy", "true");
        else node.removeAttribute("aria-busy");
        node.disabled = !!pending || !!writing || composing || !!t.pivot || !t.ready;
      }
    }
    $("wrap").disabled = !t.frame;
    $("review").hidden = t.armed || !!t.browse || !$("find-bar").hidden;
    $("quick-list").hidden = !!stale || !!writing || !!t.draft;
    $("controls").hidden = !t.armed;
    $("lock").hidden = !t.armed;
    $("retry-frame").hidden = !stale;
    $("retry-frame").disabled = !!writing;
    $("arm").hidden = !may || !!stale || !!t.recheck;
    $("arm").disabled = !canArm(t) || !!writing;
    const confirm = $("confirm-arm");
    if (confirm) {
      confirm.disabled = verifying;
      const label = verifying ? "正在确认网络…" : "确认启用";
      if (confirm.textContent !== label) confirm.textContent = label;
    }
    showMessage("access", t.recheck ? "输入已锁定" : stale ? "显示上次画面" :
      !may ? "只读访问 · 未授权输入" : verifying ? "正在确认网络" : t.draft ? "草稿已保留" : "当前只读");
    $("send").disabled = !!writing || !t.armed || !canWrite(t) || composing;
    $("edit-draft").disabled = $("send").disabled;
    $("pin-keys").disabled = $("send").disabled;
    $("chord-open").disabled = $("send").disabled;
    if (chordPad) updateChordAccess();
    if (editor && !editor.note) {
      editor.take.disabled = $("send").disabled || editor.composing || editor.invalid ||
        (!!editor.paste && !t.frame?.codex?.prompt);
      if (editor.paste) editor.paste.disabled = editor.take.disabled;
    }
    const repeat = canBuffer(t);
    $("shortcuts").querySelectorAll("button").forEach(key => {
      key.disabled = $("send").disabled && !(repeat && movement.has(key.dataset.key));
    });
    inputHint();
    $("controls").setAttribute("aria-busy", String(!!writing));
    showMessage("key-state", t.moves.length ? "待发 " + t.moves.length :
      writing?.slow ? "等待回执" : "");
  }
  function disarm(report = false) {
    stopPages();
    closeChords();
    if (target) {
      target.armed = false;
      target.wheelPin = target.pivot = pull = null;
      target.draft = null;
      target.moves.length = 0;
      if (target.browse) target.browse.draft = null;
    }
    if ($("keys").classList.contains("navigation")) showKeys(false);
    composing = false;
    beforeEdit = null;
    field.value = "";
    updateBytes();
    field.blur();
    closeSheet();
    access();
    if (report) toast("输入已锁定");
  }
  function retire(t) {
    if (chordPad?.target === t) closeChords();
    stopPages();
    clearTimeout(t.timer);
    if (t.abort) t.abort.abort();
    if (t.browse) t.browse.busy = t.browse.pending = null;
    t.abort = null;
  }
  function clearTarget() {
    if (target) { retire(target); disarm(); }
    clearToast();
    closeSheet();
    target = null;
    resetScreen();
    $("workspace").classList.remove("open");
    $("pane-title").textContent = $("pane-host").textContent = "";
    $("terminal").hidden = true;
    $("empty").hidden = false;
    document.title = welcome;
    showMessage("warning", "");
    highlight();
  }
  function describePane(t) {
    const {machine, pane} = t;
    openShortcut();
    $("pane-title").textContent = paneName(pane);
    addNote($("pane-title"), paneNote(t));
    $("pane-host").replaceChildren();
    detailWithPid($("pane-host"), machine, pane.pid);
    badge($("badge"), pane.app);
    document.title = paneName(pane) + " · " + machine + " · JTerm";
  }
  function waitingOnInput() {
    stopPages();
    if (!writing) return false;
    const queued = target?.moves.length;
    if (queued) {
      target.moves.length = 0;
      access();
    }
    toast(queued ? "已取消待发方向键，正在等待输入回执" : "正在等待输入回执，请稍候");
    return true;
  }
  function select(machine, pane) {
    if (!session || inactive() || target?.returning) return;
    if (target?.machine === machine && target?.pane.id === pane.id && target.recheck?.stage !== "choose") return;
    if (waitingOnInput()) return;
    query.blur();
    const spot = listSpot(paneKey(machine, pane));
    clearTarget();
    if (history.state?.retired) history.replaceState({pane:true}, "", location.pathname);
    else if (!history.state?.pane) history.pushState({pane:true}, "", location.pathname);
    target = { machine, pane, spot, view: ++session.view, frame: null, armed: false, moves: [],
      ready: false, seen: 0, failures: 0, unchanged: 0, lost: false };
    $("terminal").hidden = false;
    $("empty").hidden = true;
    $("workspace").classList.add("open");
    describePane(target);
    $("pane-title").focus({preventScroll:true});
    highlight();
    status("正在连接");
    waiting("正在读取画面…");
    access();
    poll(target);
  }
  function goBack() {
    if (!target || target.returning) return;
    if (waitingOnInput()) return;
    if (history.state?.pane) {
      // Two taps can otherwise enqueue two browser navigations and leave
      // the application before the first popstate is delivered.
      target.returning = true;
      history.back();
      return;
    }
    const spot = target?.spot;
    recentPane = target && !target.lost && spot?.key === paneKey(target.machine, target.pane) ? spot.key : null;
    clearTarget();
    if (!recentPane || !restoreList(spot, true)) $("sessions-title").focus({preventScroll:true});
    refresh();
  }
  $("back").onclick = $("quick-list").onclick = goBack;

  function lost(t) {
    if (!t.lost) {
      retire(t);
      t.ready = false;
      t.lost = true;
      t.frame = null;
      disarm();
      forgetNotes(t);
      describePane(t);
      resetScreen();
      access();
    }
    const online = machines.find(m => m.id === t.machine)?.online;
    status(online ? "终端不可用" : "机器离线", "bad");
    waiting(connectedPane(t) ? "正在核对终端状态。若仍可用，会自动重新连接。" :
      online ? "终端已关闭或不再共享。请返回列表选择终端。" :
      "机器离线，正在等待原终端重新连接。", true);
  }
  // A full-screen app may have exited before the gateway saw its next
  // frame. On an explicit rejection only, recheck the original process
  // against a fresh directory, then its PTY generation in a read-only view.
  function recheckInputTarget(t, generation) {
    retire(t);
    t.recheck = {generation, stage:"catalog"};
    t.lost = true;
    t.frame = null;
    if (!inactive()) describePane(t);
    resetScreen();
    status("核对终端");
    waiting("正在核对原终端…");
    access();
    stopDirectory();
    dirCache = null;
    refresh();
  }
  function requireSelection(t) {
    retire(t);
    t.recheck = {stage:"choose"};
    t.lost = true;
    t.ready = false;
    t.frame = null;
    resetScreen();
    disarm();
    forgetNotes(t);
    describePane(t);
    highlight();
    status("请重新选择", "bad");
    waiting("原终端已变化或关闭。请返回列表重新选择。");
  }
  // The next frame or directory can beat the previous input receipt.
  // Keep the original identity fixed until that receipt is resolved.
  function expectedGeneration(t) {
    return t.recheck?.generation ?? (writing?.target === t ? writing.generation : null);
  }
  function reconnect(t) {
    if (t.recheck?.stage === "choose") requireSelection(t);
    else if (t.recheck) recheckInputTarget(t, t.recheck.generation);
    else restart(t);
  }
  function reconcile() {
    const t = target;
    if (!t || inactive() || t.recheck?.stage === "choose") return;
    const pane = connectedPane(t);
    if (expectedGeneration(t) != null) {
      if (!pane || pane.pid !== t.pane.pid || pane.app !== t.pane.app) return requireSelection(t);
      if (t.recheck) t.recheck.stage = "frame";
    }
    if (!pane) return lost(t);
    const replaced = t.pane.pid !== pane.pid || t.pane.app !== pane.app;
    const renamed = t.pane.number !== pane.number;
    t.pane = pane;
    if (replaced || renamed) describePane(t);
    if (replaced) {
      // Even if a restarted adapter reuses a pane id, a different process
      // must never inherit the old draft, key queue or permission to write.
      restart(t);
      toast("终端进程已变化，请核对画面");
      return;
    }
    if (!pane.writable) {
      if (t.armed || t.draft) disarm();
      if (t.browse) t.browse.draft = null;
    }
    if (t.lost) restart(t);
    access();
  }
  function restart(t, draft = null) {
    if (target !== t || !session || inactive() || (t.recheck && t.recheck.stage !== "frame")) return;
    retire(t);
    if (writing) showMessage("warning", "重新连接时有输入尚未确认，可能已执行。请先核对画面。");
    t.view = ++session.view;
    t.ready = t.lost = false;
    t.frame = null;
    t.failures = t.unchanged = t.receipt = 0;
    disarm();
    describePane(t);
    t.draft = draft;
    resetScreen();
    access();
    status("重新连接");
    waiting("正在读取画面…");
    poll(t);
  }
  $("retry-frame").onclick = $("reload").onclick = () => { if (target) restart(target); refresh(); };
  function identity(t) {
    return { machine: t.machine, pane: t.pane.id, view: t.view };
  }
  function schedule(t, delay) {
    clearTimeout(t.timer);
    if (target === t && !inactive() && !t.lost && !t.browse)
      t.timer = setTimeout(() => poll(t), delay);
  }
  // Resolve only references into the exact, immutable previous frame.
  // A lost response or stale base forces a full refresh with input locked.
  function applyDelta(data, previous) {
    if (!previous || data.base !== previous.revision ||
        data.frame?.generation !== previous.generation ||
        !Array.isArray(data.frame.rows) || !data.frame.rows.length ||
        data.frame.rows.length > 160) return null;
    const rows = [];
    for (const row of data.frame.rows) {
      const value = Number.isInteger(row) ? previous.rows[row] : row;
      if (!Array.isArray(value)) return null;
      rows.push(value);
    }
    return {...data.frame, rows};
  }
  async function poll(t) {
    if (!t || target !== t || t.abort || !session || inactive() || t.lost || t.browse) return;
    // On short leases a fresh confirmation dialog and a pending directory
    // heartbeat can contend with the first keystroke. Yield just once.
    if (t.shortIdle && directory && $("confirm-arm") && performance.now() - t.seen < 500)
      return schedule(t, 400);
    // On the shared relay a parallel frame fetch can compete with the
    // input receipt for a short connection. Defer only a fresh screen,
    // until the receipt arrives or the 500 ms slow indicator fires.
    if (mount && writing?.target === t && writing.view === t.view && !writing.slow &&
        performance.now() - t.seen < 1000) return schedule(t, 100);
    const owner = session, controller = new AbortController(), receipt = t.receipt;
    t.abort = controller;
    const current = () => t === target && t.abort === controller && owner === session;
    let delay = 260;
    try {
      const started = performance.now();
      const read = { ...identity(t), known: t.frame?.revision || "" };
      if (owner.delta) read.delta = true;
      const data = await post("/frame", read, owner, controller.signal);
      if (!current()) return;
      if (data.status === "gone") {
        if (t.recheck) return requireSelection(t);
        // A transport change can retire only the view. Try one fresh,
        // read-only view, then fall back to normal catalog reconciliation.
        if (data.retry_view === true && !t.retrying) {
          t.retrying = true;
          restart(t);
          return;
        }
        lost(t);
        // The local catalog is refreshed periodically. Do not retry a
        // retired pane in a tight loop while the list still contains it.
        dirCache = null;
        return;
      }
      if (data.status === "busy") {
        delay = 220;
        // A short publication hold should not erase a draft, but the
        // gateway no longer has a valid frame for submitting it.
        t.ready = false;
        t.moves.length = 0;
        if (++t.failures > 2 && t.armed) {
          disarm();
          toast("终端持续繁忙，输入已锁定。恢复后请重新启用输入。");
        }
        status("等待终端", "bad");
        if (!t.frame) waiting("正在等待终端画面…", t.failures > 6);
        access();
        return;
      }
      if (data.status === "frame" || data.status === "delta") {
        const f = data.status === "delta" ? applyDelta(data, t.frame) : data.frame;
        if (!f) {
          if (!t.frame) throw new Error();
          restart(t);
          return;
        }
        const generation = expectedGeneration(t);
        if (generation != null && f.generation !== generation) return requireSelection(t);
        t.recheck = null;
        const switched = t.frame && f.alternate !== t.frame.alternate;
        const appChanged = t.frame && !!t.frame.codex !== !!f.codex;
        if (switched || appChanged || t.frame?.generation !== f.generation) closeChords();
        if (t.frame?.codex?.latest && !f.codex?.latest && f.codex?.prompt) follow = true;
        if (appChanged) {
          t.wheelPin = t.pivot = pull = null;
          t.fullOutput = false;
          if ($("codex-hint")) closeSheet();
          if (!f.codex && t.armed && !switched) {
            disarm();
            toast("已离开 Codex，输入已锁定");
          }
        }
        if (switched) {
          // Exiting an editor can reveal the shell without a new PTY
          // generation. Never drain pending page keys into that shell.
          if (writing?.target === t) writing.movement = false;
          if (t.moves.length) {
            t.moves.length = 0;
            toast("画面已切换，未发出的按键已取消");
          }
          if ($("confirm-arm") || $("codex-hint") || sheet.querySelector(".keypad")) closeSheet();
          follow = true;
          screen.scrollLeft = 0;
        }
        // The same pane can now be running a different program. Do not
        // carry a shell command into an editor or an editor draft back to
        // the shell, including when returning from frozen history.
        if ((switched && t.armed && (field.value || composing || (editor && !editor.note))) ||
            (t.draft && t.draft.alternate !== f.alternate)) {
          disarm();
          showMessage("warning", "画面已切换，未发草稿已清空，输入已锁定。");
        }
        if (!t.frame || switched || appChanged || t.frame.generation !== f.generation) {
          const key = paneKey(t.machine, t.pane);
          if (layouts.get(key)?.generation !== f.generation) layouts.delete(key);
          wrap = layouts.get(key)?.[surface(f)] ?? (!f.alternate || !!f.codex);
          updateWrap();
        }
        // The catalog cannot tell whether a pane was recycled in place.
        // Recheck the generation before showing its note in a new view.
        const note = (!t.frame || t.frame.generation !== f.generation) && notes.get(paneKey(t.machine, t.pane));
        if (note && note.generation !== f.generation) forgetNotes(t);
        // Parking the source tab can republish its frame before the
        // new tab appears. A submitted sheet only waits for an exact
        // receipt or shows its result. Keep it until the user dismisses
        // it, but still retire unsubmitted forms and input controls.
        if (t.frame && t.frame.generation !== f.generation && sheet.open &&
            !sheet.querySelector(".open-panel[data-submitted]")) closeSheet();
        if (t.armed && (f.generation !== t.frame?.generation || !f.writable)) {
          disarm();
          toast("终端状态已改变，输入已锁定");
        }
        if (t.draft && (!f.writable || t.draft.generation !== f.generation)) t.draft = null;
        owner.idleSince = performance.now();
        t.pendingActivities = pendingActivities(t.frame, f);
        t.frame = f;
        if (note && note.generation === f.generation) describePane(t);
        render(f);
        if (data.status === "frame") t.retrying = false;
        t.unchanged = 0;
      } else if (data.status === "unchanged" && t.frame) {
        t.pendingActivities = undefined;
        t.unchanged++;
        delay = Math.min(t.armed ? 600 : 1400, 300 + 70 * t.unchanged);
      } else throw new Error();
      // If input was acknowledged during this read, its echo may still be
      // missing. Take the same short follow-up as an idle reader would.
      if (t.armed && t.receipt && t.receipt !== receipt) {
        t.unchanged = 0;
        delay = 30;
      } else if (t.receipt) {
        // Admission can precede the PTY flush. Give an unchanged first
        // read one more chance, then resume normal backoff even for keys
        // which deliberately produce no output. Never resend the input.
        if (t.armed && data.status === "unchanged") delay = 65;
        t.receipt = 0;
      }
      t.ready = true;
      t.failures = 0;
      t.seen = performance.now();
      if (t.armed && t.pendingActivities && navigator.connection?.saveData !== true)
        delay = Math.min(delay, 90);
      if (data.status === "unchanged" && paceReads(owner, t.shortIdle)) {
        const saving = navigator.connection?.saveData === true;
        if (saving) delay = 2200;
        if (mount) {
          // Share a 1.5 s idle budget with the normal directory heartbeat.
          // Outside Data Saver, never increase the time to the next frame.
          if (!directory && t.unchanged % 2 === 0) {
            clearTimeout(dirTimer);
            dirTimer = setTimeout(() => {
              // Give a newly submitted input and its echo priority once.
              if (!saving && writing?.target === t && !writing.slow) dirTimer = setTimeout(refresh, 600);
              else refresh();
            }, saving ? 1100 : 700);
          } else {
            delay = saving ? 1200 : Math.min(delay, Math.max(900, 1400 - (t.seen - started)));
          }
        }
      }
      if (owner.handoff && owner.handoff.until > t.seen)
        delay = Math.min(delay, Math.max(50, owner.handoff.until - t.seen));
      status("实时", "ok");
      waiting("");
      access();
      pageReceipt(t, receipt);
    } catch (error) {
      if (!current() || expired(error, owner)) return;
      t.ready = false;
      delay = Math.min(5000, 450 * 2 ** Math.min(++t.failures, 4));
      if (t.armed || t.draft) disarm();
      status("正在重连", "bad");
      if (!t.frame) waiting("暂时无法读取画面，正在重试。", true);
      if (mount && error.code === 404) refresh();
      access();
    } finally {
      if (current()) {
        t.abort = null;
        schedule(t, delay);
      }
    }
  }

  let appendEnter = true;
  $("arm").onclick = () => armInput(false);
  function armInput(activity) {
    const t = target;
    if (!canArm(t) || writing) return;
    const {view, frame:{generation, alternate}} = t;
    const confirm = button("确认启用", () => {
      closeSheet();
      if (!canWrite(t) || t.view !== view || t.frame.generation !== generation || t.frame.alternate !== alternate) {
        return toast("画面已变化，请重新确认");
      }
      t.armed = true;
      if (t.draft && t.draft.generation === generation && t.draft.alternate === alternate) {
        submitMode(t.draft.submit);
        field.value = t.draft.text;
        updateBytes();
        t.draft = null;
      } else submitMode(true);
      showMessage("warning", "");
      access();
      if (activity) toast("已启用输入，请再点一次活动");
      else field.focus({preventScroll:true});
    }, "primary");
    confirm.id = "confirm-arm";
    modal("启用终端输入？",
      addNote(el("strong", null, t.machine + " / " + paneName(t.pane) + " · PID " + t.pane.pid), paneNote(t)),
      el("p", null, "输入会立即写入这个终端，可以执行命令。切换终端或离开页面后会自动锁定。"),
      confirm, button("保持只读", closeSheet));
    access();
  }
  $("lock").onclick = () => disarm(true);
  function inputHint() {
    const cx = target?.frame?.codex;
    const hint = !appendEnter ? "仅发送文本" : !cx ? "输入命令或文本" :
      cx.prompt ? "向 Codex 提问" : "输入文字或点 Esc 返回";
    if (!composing && field.placeholder !== hint) field.placeholder = hint;
  }
  function submitMode(on) {
    appendEnter = on;
    $("submit-mode").setAttribute("aria-pressed", String(on));
    $("submit-mode").textContent = on ? "附回车" : "仅文字";
    inputHint();
  }
  $("submit-mode").onclick = () => {
    submitMode(!appendEnter);
    toast(appendEnter ? "发送后附加回车" : "仅发送文本，不附加回车");
  };

  function failedWrite(t, message) {
    t.ready = false;
    clearToast();
    disarm();
    showMessage("warning", message);
    if (t.recheck?.stage !== "choose") status("等待核对", "bad");
  }
  async function send(input, hold = null) {
    if (hold && (hold !== pageHold || writing)) return;
    if (!hold) stopPages();
    const t = target, owner = session;
    if (!t?.armed || composing || editor) return;
    if (input.kind === "chord") {
      if (!currentChords(t)) return closeChords();
    } else closeChords();
    const move = input.kind === "key" && movement.has(input.key);
    if (writing) {
      if (move && canBuffer(t)) {
        t.moves.push({input, time: performance.now()});
        access();
      }
      return;
    }
    if (!canWrite(t)) {
      disarm();
      return toast("画面已过期，请重新确认");
    }
    const view = t.view, screenBound = owner.screen_bound === true;
    const packet = { ...identity(t), generation: t.frame.generation, seq: ++owner.seq, input };
    if (screenBound) packet.alternate = t.frame.alternate;
    let accepted = false;
    if (hold) hold.seq = packet.seq;
    const request = {target:t, view, movement:move && !hold, generation:screenBound ? packet.generation : null};
    writing = request;
    const slow = setTimeout(() => {
      if (writing === request) {
        request.slow = true;
        access();
      }
    }, 500);
    showMessage("warning", "");
    if (input.kind === "text" || input.action?.name === "paste") {
      field.value = "";
      updateBytes();
    }
    access();
    try {
      const result = await post("/input", packet, owner);
      if (target !== t || owner !== session || view !== t.view) return;
      if (result.status === "accepted") {
        accepted = true;
        t.receipt = packet.seq;
        t.unchanged = 0;
        if (follow) scrollEnd();
        return;
      }
      const reason = {
        read_only: "当前终端只允许查看。",
        busy: "终端正忙，输入未发送。请核对画面再试。",
        invalid: input.kind === "chord" ? "当前窗口或键盘模式不支持这组按键，请核对后再启用输入。" :
          input.kind === "codex" && input.action.name === "toggle" ?
          "未切换活动。请核对最新分组，再启用输入。" : "终端不支持这次输入。",
        gone: "画面或会话已变化，输入未发送。请先核对终端。",
      };
      failedWrite(t, reason[result.status] || "未收到回执，输入可能已执行。请先核对画面，切勿重复发送。");
      if (result.status === "gone" && screenBound && t.recheck?.stage !== "choose")
        recheckInputTarget(t, packet.generation);
    } catch (error) {
      if (expired(error, owner) || target !== t || view !== t.view) return;
      const reason = {
        400: "输入格式不受支持。",
        403: "当前终端只允许查看。",
        409: "画面或输入序号已变化。请先核对终端。",
      };
      failedWrite(t, reason[error.code] || "网络中断，输入可能已执行。请先核对画面，切勿重复发送。");
    } finally {
      clearTimeout(slow);
      if (writing === request) writing = null;
      if (target === t && owner === session) {
        // A swipe during a slow write wins over following its echo. Wait
        // for the receipt before starting any read that revokes the lease.
        if (accepted && view === t.view && viewingEarlier(t)) beginHistory(t);
        const next = t.moves.shift();
        if (next && accepted && canWrite(t) && t.armed && view === t.view &&
            t.frame.generation === packet.generation && performance.now() - next.time < 1000 &&
            !composing) {
          send(next.input);
        } else {
          if (next) {
            t.moves.length = 0;
            toast("未发出的方向键已取消");
          }
          access();
          if (view === t.view && !t.abort && $("find-bar").hidden) schedule(t, 30);
        }
      }
    }
  }

  // A held page key never fills the movement queue. Each pulse needs its
  // own receipt plus a fresh read of a changed, still full-screen program.
  const pageTip = "长按 PgUp 或 PgDn 连翻，松手停止，每次最多 8 页";
  let pageHold = null, consumedPage = false, touchMouse = false, pageLift = -Infinity;
  // A held page key can stop repeating before the finger actually lifts.
  let pageContact = null;
  function validHold(h) {
    const t = h.target;
    return target === t && t.armed && canWrite(t) && t.view === h.view &&
      t.frame.alternate && t.frame.generation === h.generation &&
      !t.moves.length && !field.value && !composing && !sheet.open &&
      h.key.isConnected && document.elementFromPoint(h.x, h.y) === h.key;
  }
  function stopPages(consume = true) {
    const h = pageHold;
    if (!h) return;
    clearTimeout(h.timer);
    pageHold = null;
    if (consume) consumedPage = true;
    delete h.key.dataset.holding;
  }
  function nextPage(h, delay) {
    const due = performance.now() + delay;
    h.timer = setTimeout(() => {
      if (pageHold !== h) return;
      if (writing || performance.now() - due > 240 || !validHold(h)) return stopPages();
      h.before = h.target.frame.revision;
      h.sent = performance.now();
      h.key.dataset.holding = ++h.count;
      h.timer = setTimeout(() => { if (pageHold === h) stopPages(); }, 1400);
      send({kind:"key", key:h.name}, h);
    }, delay);
  }
  function pageReceipt(t, receipt) {
    const h = pageHold;
    if (!h || !h.seq || t !== h.target || (!h.secondRead && h.seq !== receipt)) return;
    if (h.before === t.frame.revision && !h.secondRead) {
      // The first read may precede the PTY flush. Use poll's existing
      // 65 ms follow-up once. Never submit the key again on an old frame.
      h.secondRead = true;
      return;
    }
    clearTimeout(h.timer);
    if (h.count >= 8 || performance.now() - h.sent > 1400 ||
        h.before === t.frame.revision || !validHold(h)) return stopPages();
    h.seq = null;
    h.secondRead = false;
    // Keep time to see the result and lift even after a slow round trip.
    nextPage(h, Math.max(180, h.sent + 260 - performance.now()));
  }
  document.addEventListener("pointerdown", event => {
    if (!event.isTrusted) return;
    // Some WebKit hosts also press the mouse button under a touch.
    // A real mouse press elsewhere cancels the hold and keeps its click.
    // A second finger can cancel a page hold before WebKit delivers the
    // mouse click paired with the first finger. Keep its origin until lift.
    if (event.pointerType === "touch" && (pageContact !== null || !event.isPrimary)) return stopPages();
    touchMouse = event.pointerType === "mouse" && pageHold?.key === event.target &&
      Math.hypot(event.clientX - pageHold.x, event.clientY - pageHold.y) <= 10;
    if (touchMouse) return;
    stopPages();
    if (event.pointerType !== "touch") return;
    consumedPage = false;
    const key = event.target, name = key.dataset?.key, t = target;
    if (session?.screen_bound !== true ||
        !t?.frame?.alternate || writing ||
        (name !== "page_up" && name !== "page_down") || !key.parentElement?.matches("#keys.navigation")) return;
    const h = {key, name, target:t, view:t.view, generation:t.frame.generation, count:0,
      id:event.pointerId, x:event.clientX, y:event.clientY};
    if (!validHold(h)) return;
    if ($("toast").textContent === pageTip) clearToast();
    pageContact = h.id;
    pageHold = h;
    nextPage(h, 550);
  }, {capture:true, passive:true});
  function pageMotion(event) {
    if (event.type !== "pointermove" && event.pointerId === pageContact) pageContact = null;
    if (event.type === "pointercancel") return stopPages();
    const h = pageHold;
    if (!h || h.id !== event.pointerId) return;
    if (Math.hypot(event.clientX - h.x, event.clientY - h.y) > 10 ||
        document.elementFromPoint(event.clientX, event.clientY) !== h.key) return stopPages();
    if (event.type === "pointerup") stopPages(h.count > 0);
  }
  document.addEventListener("pointermove", pageMotion, {capture:true, passive:true});
  document.addEventListener("pointerup", pageMotion, true);
  document.addEventListener("pointercancel", pageMotion, true);
  document.addEventListener("keydown", () => stopPages(), true);
  function losePageContact() {
    pageContact = null;
    stopPages();
  }
  document.addEventListener("touchcancel", losePageContact, true);
  document.addEventListener("touchend", event => {
    if (!event.touches.length) pageContact = null;
    if (pageHold) stopPages(pageHold.count > 0);
    if (consumedPage) {
      pageLift = performance.now();
      if (event.cancelable) event.preventDefault();
    }
  }, {passive:false});
  // A retired key can disappear under the finger. Chromium retargets the
  // release click to whichever control occupies the same coordinates.
  window.addEventListener("click", event => {
    if (!consumedPage || !event.isTrusted || !event.detail ||
        (event.pointerType === "mouse" && !touchMouse) || event.pointerType === "pen") return;
    consumedPage = false;
    event.preventDefault();
    event.stopImmediatePropagation();
  }, true);
  document.addEventListener("contextmenu", event => {
    if (pageHold?.key === event.target || (performance.now() - pageLift < 500 &&
        event.target.matches?.('#keys.navigation button[data-key^="page_"]'))) event.preventDefault();
  });
  window.addEventListener("blur", losePageContact);

  const quick = [
    ["Esc", "escape"], ["Tab", "tab"], ["Ctrl+C", "ctrl_c"], ["↑", "up"], ["↓", "down"],
    ["←", "left"], ["→", "right"], ["⌫", "backspace"], ["回车", "enter"]
  ];
  const other = [
    ["Shift Tab", "back_tab"], ["Del", "delete"], ["Home", "home"], ["End", "end"],
    ["PgUp", "page_up"], ["PgDn", "page_down"],
    ...["A", "D", "E", "K", "L", "R", "U", "W", "Z"].map(c => ["Ctrl+" + c, "ctrl_" + c.toLowerCase()])
  ];
  function keyButton([label, key], dismiss) {
    const node = button(label, () => {
      if (dismiss) closeSheet();
      send({kind: "key", key});
    }, label.length < 2 ? "arrow" : "");
    node.dataset.key = key;
    const name = { up:"上移", down:"下移", left:"左移", right:"右移", backspace:"退格" }[key];
    if (name) node.setAttribute("aria-label", name);
    return node;
  }
  const navigation = [
    ["Home", "home"], ["↑", "up"], ["End", "end"], ["PgUp", "page_up"],
    ["←", "left"], ["↓", "down"], ["→", "right"], ["PgDn", "page_down"]
  ];
  function showKeys(expanded) {
    stopPages();
    const keys = $("keys");
    keys.classList.toggle("navigation", expanded);
    if (expanded && target?.frame?.alternate && session?.screen_bound === true &&
        window.PointerEvent && navigator.maxTouchPoints && !field.value && !session.pageHint) {
      session.pageHint = true;
      toast(pageTip);
    }
    $("pin-keys").textContent = expanded ? "恢复常用键" : "固定翻页键";
    $("pin-keys").title = expanded ? "恢复常用按键" : "固定方向与翻页键";
    const visible = expanded ? navigation : quick.filter(([, key]) => key !== "enter");
    keys.replaceChildren(...visible.map(key => keyButton(key, false)));
    keys.scrollLeft = 0;
    if (follow && target) scrollEnd();
  }
  showKeys(false);
  $("pin-keys").onclick = () => {
    if (target?.armed && target.frame?.alternate && canWrite(target) && !writing && !composing)
      showKeys(!$("keys").classList.contains("navigation"));
  };
  $("enter-key").onclick = () => send({kind:"key", key:"enter"});

  // Only the phone remembers a selected modifier. A tap produces one
  // generation-bound write, never a remote key-down awaiting a key-up.
  const modifierButtons = [...$("modifiers").querySelectorAll("[data-mod]")];
  const directionKeys = [
    ["←", "left", "左方向键"], ["↑", "up", "上方向键"], ["↓", "down", "下方向键"], ["→", "right", "右方向键"],
    ["Home", "home"], ["End", "end"], ["PgUp", "page_up"], ["PgDn", "page_down"],
    ["Esc", "escape"], ["Tab", "tab"], ["Ins", "insert"], ["Del", "delete"],
    ["⌫", "backspace", "退格"], ["空格", "space"], ["回车", "enter"]
  ];
  const signs = "1234567890-=[]\\;',./`", shifted = "!@#$%^&*()_+{}|:\"<>?~";
  const chordKeys = {
    nav:directionKeys,
    letters:[..."abcdefghijklmnopqrstuvwxyz"].map(c => [c, c]),
    symbols:[...signs].map(c => [c, c]),
    functions:Array.from({length:12}, (_, i) => ["F" + (i + 1), "f" + (i + 1)])
  };
  function supportsChords(t) {
    return session?.screen_bound === true &&
      machines.some(m => m.id === t.machine && m.online && m.chords?.includes(t.pane.id));
  }
  function canOpenForChords(t) {
    return session?.screen_bound === true && openHost(t.machine)?.windows?.includes(t.pane.app);
  }
  function currentChords(t) {
    return chordPad && chordPad.target === t && chordPad.view === t.view &&
      t.armed && canWrite(t) && !composing && t.frame.generation === chordPad.generation &&
      t.frame.alternate === chordPad.alternate && supportsChords(t);
  }
  function closeChords(focus = false) {
    if (!chordPad) return;
    chordPad = null;
    $("chord-pad").hidden = true;
    $("composer").hidden = $("shortcuts").hidden = false;
    $("chord-open").setAttribute("aria-expanded", "false");
    $("chord-keys").replaceChildren();
    $("chord-hint").textContent = "";
    $("pin-keys").hidden = !target?.armed || !target.frame?.alternate;
    if (focus) $("chord-open").focus({preventScroll:true});
  }
  function selectedMods() {
    const active = new Set(chordPad.mods);
    for (const finger of chordPad.held.values()) active.add(finger.mod);
    return active;
  }
  function updateChordAccess() {
    const busy = !!writing;
    for (const node of modifierButtons) node.disabled = busy;
    $("chord-hold").disabled = busy || !chordPad.mods.size;
    for (const key of $("chord-keys").children) key.disabled = busy;
    const names = modifierButtons.filter(b => b.getAttribute("aria-pressed") === "true").map(b => b.textContent);
    const hint = writing?.slow ? "正在等待回执，请勿重复发送" :
      !names.length ? "点按或按住修饰键，再点主键，例如 Shift + ←" :
      chordPad.held.size ? names.join(" + ") + " · 按住不放，另一指点主键" :
      names.join(" + ") + (chordPad.hold ? " · 已保持，点「连续」松开" : " · 仅下一键，点「连续」保持");
    showMessage("chord-hint", hint);
  }
  function renderChords() {
    const {page, hold} = chordPad, mods = selectedMods();
    for (const b of modifierButtons) b.setAttribute("aria-pressed", String(mods.has(b.dataset.mod)));
    $("chord-hold").setAttribute("aria-pressed", String(hold));
    for (const b of $("chord-pages").children) b.setAttribute("aria-pressed", String(b.dataset.page === page));
    const grid = $("chord-keys");
    if (grid.dataset.page !== page || !grid.childElementCount) {
      grid.dataset.page = page;
      grid.replaceChildren(...chordKeys[page].map(([label, key, name]) => {
        const node = button(label, () => pressChord(key));
        node.dataset.chord = key;
        if (name) {
          node.setAttribute("aria-label", name);
          node.replaceChildren(icon(key === "backspace" ? "erase" : "back"));
        }
        return node;
      }));
      grid.scrollTop = 0;
    }
    if (page === "symbols" || page === "letters") {
      for (const node of grid.children) {
        const c = node.dataset.chord;
        const label = !mods.has("shift") ? c :
          page === "letters" ? c.toUpperCase() : shifted[signs.indexOf(c)];
        if (node.textContent !== label) node.textContent = label;
      }
    }
    updateChordAccess();
  }
  function openChords() {
    const t = target;
    closeSheet();
    if (!t?.armed || writing || composing || !canWrite(t) || !supportsChords(t)) return;
    stopPages();
    field.blur();
    clearToast();
    chordPad = {target:t, view:t.view, generation:t.frame.generation, alternate:t.frame.alternate,
      page:"nav", mods:new Set(), hold:false, held:new Map(), contact:null};
    $("chord-open").setAttribute("aria-expanded", "true");
    $("shortcuts").hidden = $("composer").hidden = $("pin-keys").hidden = true;
    $("chord-pad").hidden = false;
    renderChords();
    modifierButtons[0].focus({preventScroll:true});
    if (follow) scrollEnd();
  }
  function pressChord(key, active = null) {
    if (!currentChords(target)) return closeChords();
    if (writing || sheet.open) return;
    const {mods, hold} = chordPad;
    const selected = active || selectedMods();
    const input = {kind:"chord", key, shift:selected.has("shift"), ctrl:selected.has("ctrl"), alt:selected.has("alt")};
    if (!hold) mods.clear();
    renderChords();
    send(input);
  }
  function toggleMod(mod) {
    if (!currentChords(target) || writing) return;
    if (!chordPad.mods.delete(mod)) chordPad.mods.add(mod);
    if (!chordPad.mods.size) chordPad.hold = false;
    renderChords();
  }
  for (const b of modifierButtons) b.onclick = () => toggleMod(b.dataset.mod);

  // A second finger does not reliably generate a click on mobile. Own only
  // modifier touches and their simultaneous key tap. Ordinary single-finger
  // keys keep native scrolling, click handling and assistive activation.
  const pad = $("chord-pad");
  pad.addEventListener("touchstart", event => {
    if (!currentChords(target) || !event.cancelable) return;
    const node = event.target.closest("button");
    const mod = node?.dataset.mod, key = node?.dataset.chord;
    if (!mod && !(key && chordPad.held.size)) return;
    event.preventDefault();
    if (node.disabled || writing) return;
    const id = event.changedTouches[0].identifier;
    if (mod) {
      chordPad.held.set(id, {mod, node, used:false});
      renderChords();
    } else if (!chordPad.contact) {
      for (const finger of chordPad.held.values()) finger.used = true;
      chordPad.contact = {id, node, key, mods:selectedMods()};
    }
  }, {passive:false});
  function finishChordTouch(event) {
    if (!chordPad) return;
    for (const touch of event.changedTouches) {
      const {held, contact} = chordPad;
      const finger = held.get(touch.identifier);
      const hit = document.elementFromPoint(touch.clientX, touch.clientY)?.closest("button");
      if (finger) {
        held.delete(touch.identifier);
        if (event.type === "touchcancel") chordPad.contact = null;
        if (!finger.used && event.type === "touchend" && hit === finger.node && !writing)
          toggleMod(finger.mod);
        else renderChords();
      } else if (contact?.id === touch.identifier) {
        chordPad.contact = null;
        if (event.type === "touchend" && hit === contact.node && !writing) pressChord(contact.key, contact.mods);
      }
      if (!chordPad) break;
    }
  }
  pad.addEventListener("touchend", finishChordTouch);
  pad.addEventListener("touchcancel", finishChordTouch);
  for (const b of $("chord-pages").children) b.onclick = () => {
    if (!currentChords(target)) return;
    chordPad.page = b.dataset.page;
    renderChords();
  };
  $("chord-hold").onclick = () => {
    if (!currentChords(target) || writing || !chordPad.mods.size) return;
    chordPad.hold = !chordPad.hold;
    if (!chordPad.hold) chordPad.mods.clear();
    renderChords();
  };
  $("chord-open").onclick = () => {
    if (target && supportsChords(target)) openChords();
    else if (target?.armed) $("more").click();
  };
  $("chord-close").onclick = () => closeChords(true);
  pad.addEventListener("keydown", event => {
    if (event.isComposing || event.keyCode === 229 || !currentChords(target)) return;
    if (event.key === "Escape") {
      event.preventDefault();
      closeChords(true);
    } else if (/^Arrow(Up|Down|Left|Right)$/.test(event.key) && !event.metaKey) {
      event.preventDefault();
      if (event.repeat || writing) return;
      const mods = selectedMods();
      for (const mod of ["shift", "ctrl", "alt"]) if (event[mod + "Key"]) mods.add(mod);
      pressChord(event.key.slice(5).toLowerCase(), mods);
    }
  });
  window.addEventListener("blur", () => closeChords());
  $("more").onclick = () => {
    const keys = el("div", "keypad");
    for (const key of [...quick, ...other]) keys.append(keyButton(key, true));
    const expanded = $("keys").classList.contains("navigation");
    const toggle = button(expanded ? "恢复常用按键" : "固定方向与翻页键", () => {
      closeSheet();
      showKeys(!expanded);
      $("more").focus({preventScroll:true});
    });
    const actions = el("div", "sheet-actions");
    actions.append(toggle, button("展开草稿", editDraft));
    const t = target;
    const supported = supportsChords(t);
    const combine = supported ? button("自定义组合键 · Shift / Ctrl / Alt", openChords, "combine") :
      el("div", "chord-legacy", "此窗口仅支持预设按键。电脑端升级后，请新开窗口使用组合键。原窗口和任务会保留。");
    if (!supported && canOpenForChords(t)) {
      combine.append(button("选择新窗口 · " + appNames[t.pane.app], () => {
        if (t === target && canOpenForChords(t)) openPanel(t.machine, t.pane, true);
        else closeSheet();
      }, "combine"));
    }
    modal("按键与草稿", combine, actions, keys);
  };
  $("shortcuts").onmousedown = $("composer").onmousedown = $("pin-keys").onmousedown = (e) => {
    // Keep an open soft keyboard while tapping individual keys.
    if (document.activeElement === field && e.target.closest("button")) e.preventDefault();
  };
  const controlChars = /[\u0000-\u001f\u007f-\u009f\u061c\u200e\u200f\u2028-\u202e\u2066-\u2069]/u;
  const encoder = new TextEncoder();
  const singleLineHint = "请分行输入，不支持换行或控制符";
  let composing = false, beforeEdit = null, suppressEnterUntil = 0;
  function snapshotEdit() {
    return {text:field.value, start:field.selectionStart, end:field.selectionEnd};
  }
  function finishEdit() {
    const saved = beforeEdit;
    beforeEdit = null;
    if (!target?.armed) field.value = "";
    else if (saved?.invalid) {
      field.value = saved.text;
      field.setSelectionRange(saved.start, saved.end);
      suppressEnterUntil = performance.now() + 100;
    }
    updateBytes();
    if (target?.armed && saved?.invalid) toast(singleLineHint, true);
  }
  field.addEventListener("compositionstart", () => {
    if (!target?.armed) return;
    composing = true;
    beforeEdit = snapshotEdit();
    target.moves.length = 0;
    access();
  });
  field.addEventListener("compositionend", event => {
    composing = false;
    if (beforeEdit && controlChars.test(event.data || "")) beforeEdit.invalid = true;
    suppressEnterUntil = performance.now() + 100;
    finishEdit();
    access();
  });
  // Only a verified foreground Codex can consume a multi-line paste.
  // Leave the original phone draft intact until an explicit paste or send.
  function editDraft(mode, inserted = "") {
    const t = target, view = t?.view, generation = t?.frame?.generation;
    if (!t?.armed || !canWrite(t) || writing || composing || editor) return;
    const multi = mode === true && codexReady(t) && t.frame.codex.prompt;
    const input = el("textarea", "sheet-text");
    input.id = "draft-text";
    input.value = field.value;
    const start = field.selectionStart, end = field.selectionEnd;
    if (multi && inserted) input.setRangeText(inserted, start, end, "end");
    input.placeholder = multi ? "输入提示或粘贴代码，回车换行" : "输入单行文本，长内容会自动折行";
    input.setAttribute("aria-label", "草稿内容");
    input.setAttribute("aria-describedby", "draft-hint draft-bytes");
    for (const attr of ["autocomplete", "autocapitalize", "autocorrect", "spellcheck"])
      input.setAttribute(attr, field.getAttribute(attr));
    const info = el("div", "sheet-info"), hint = el("span"), count = el("span");
    hint.id = "draft-hint";
    hint.setAttribute("role", "status");
    count.id = "draft-bytes";
    info.append(hint, count);
    const actions = el("div", "sheet-actions");
    function finish(submit) {
      if (editor !== local || t !== target || view !== t.view || !t.armed ||
          !canWrite(t) || generation !== t.frame.generation) return;
      validate();
      if (take.disabled) return;
      if (multi) {
        const text = input.value;
        closeSheet();
        if (codexReady(t) && t.frame.codex.prompt) send({kind:"codex", action:{name:"paste", text, submit}});
        return;
      }
      field.value = input.value;
      field.setSelectionRange(input.selectionStart, input.selectionEnd);
      closeSheet();
      updateBytes();
      field.focus({preventScroll:true});
    }
    const take = button(multi ? "发送" : "带回输入栏", () => finish(true), "primary");
    const paste = multi ? button("仅粘贴", () => finish(false)) : null;
    const local = editor = {take, paste, composing:false, invalid:false};
    function validate() {
      if (editor !== local) return;
      const bytes = encoder.encode(input.value).length, max = session.max_input;
      const unsafe = multi ? input.value.replace(/[\n\t]/g, "") : input.value;
      const error = controlChars.test(unsafe) ? (multi ? "请移除控制符" : "请移除换行或控制符") :
        bytes > max ? "超出 " + (bytes - max) + " 字节" : "";
      local.invalid = !!error || (multi && !bytes);
      input.setAttribute("aria-invalid", String(!!error));
      count.textContent = bytes + " / " + max + " B";
      showMessage("draft-hint", error || (multi ? "仅粘贴会写入 Codex，不回车" : "仅编辑，不会发送"));
      take.disabled = local.composing || local.invalid || !canWrite(t) || !!writing ||
        (multi && !t.frame.codex?.prompt);
      if (paste) paste.disabled = take.disabled;
    }
    input.oninput = validate;
    input.addEventListener("compositionstart", () => { local.composing = true; validate(); });
    input.addEventListener("compositionend", () => { local.composing = false; validate(); });
    actions.append(button("取消", closeSheet));
    if (paste) {
      actions.classList.add("codex-send");
      actions.append(paste);
    }
    actions.append(take);
    modal(multi ? "Codex 多行提示" : "编辑草稿", input, info, actions);
    validate();
    input.focus({preventScroll:true});
    if (!inserted) input.setSelectionRange(start, end);
  }
  $("edit-draft").onclick = editDraft;
  function updateBytes() {
    stopPages();
    if (draftToast) clearToast();
    const count = $("byte-count");
    const bytes = encoder.encode(field.value).length;
    const max = session?.max_input || 0;
    count.textContent = bytes ? bytes + " / " + max + " B" : "";
    $("edit-draft").hidden = !bytes;
    $("dimensions").hidden = !!bytes;
    count.dataset.over = String(bytes > max);
    field.setAttribute("aria-invalid", String(bytes > max || controlChars.test(field.value)));
  }
  field.addEventListener("input", () => {
    // A soft keyboard can commit its last candidate after blur or a lock.
    if (composing) updateBytes();
    else finishEdit();
  });
  // Keyboard clipboard suggestions and drag/drop can bypass paste. Check
  // the original text before a single-line input silently folds newlines
  // into spaces. IME composition is not always cancelable, so restore the
  // previous draft and selection when the composition commits.
  for (const name of ["beforeinput", "paste", "drop"]) field.addEventListener(name, event => {
    const text = event.data || event.clipboardData?.getData("text") || event.dataTransfer?.getData("text");
    if (!target?.armed || !controlChars.test(text || "")) return;
    if (event.cancelable) {
      event.preventDefault();
      suppressEnterUntil = performance.now() + 100;
      if (/[\r\n\t]/.test(text) && codexReady(target) && target.frame.codex.prompt)
        editDraft(true, text.replace(/\r\n?/g, "\n"));
      else toast(singleLineHint, true);
    } else {
      if (!beforeEdit) beforeEdit = snapshotEdit();
      beforeEdit.invalid = true;
    }
  });
  field.addEventListener("keydown", (event) => {
    if (event.isComposing || event.keyCode === 229 || composing) return;
    if (event.key === "Escape") { event.preventDefault(); field.blur(); }
    if (event.key === "Enter" && (event.repeat || performance.now() < suppressEnterUntil)) event.preventDefault();
  });
  $("send").addEventListener("click", event => {
    if (field.value && event.isTrusted && event.detail && performance.now() < suppressEnterUntil) {
      // An explicit tap is independent of the keyboard's candidate key.
      event.preventDefault();
      return submitText();
    }
    // Implicit keyboard Enter generates a zero-detail click from the
    // focused text field. A second tap after a fast receipt must never
    // submit an empty line or confirm the terminal's next prompt.
    if (field.value || (event.isTrusted && !event.detail && document.activeElement === field)) return;
    event.preventDefault();
    toast("请输入文本，或点「回车」单独发送回车", true);
  });
  $("composer").onsubmit = (event) => {
    event.preventDefault();
    // Some mobile keyboards submit a form without a preceding keydown.
    if (performance.now() >= suppressEnterUntil) submitText();
  };
  function submitText() {
    if (composing || writing || editor || chordPad || !session) return;
    const text = field.value;
    if (!text) {
      if (appendEnter) send({kind:"key", key:"enter"});
      else toast("请输入文本", true);
      return;
    }
    const bytes = encoder.encode(text).length;
    if (bytes > session.max_input) return toast("共 " + bytes + " 字节，单次上限 " + session.max_input + " 字节", true);
    if (controlChars.test(text)) return toast("请移除换行或控制符", true);
    send({kind:"text", text, submit:appendEnter});
  }

  // Read only the already rendered, redacted lines touched by the current
  // viewport, or the complete physical row of the active search result.
  $("copy-lines").onclick = () => {
    if (!target?.frame || (!target.browse && $("find-bar").hidden)) return;
    const bottom = screen.getBoundingClientRect().bottom, lines = [];
    if (hit >= 0) lines.push($("rows").children[matches[hit].row].textContent);
    else {
      let line = readingSpot()?.line;
      while (line && line.getBoundingClientRect().top < bottom - 1) {
        if (line.getBoundingClientRect().height) lines.push(line.textContent);
        line = line.nextElementSibling;
      }
    }
    if (!lines.some(line => line.trim())) return toast("可见区域没有文字");
    const text = el("textarea", "sheet-text");
    text.id = "copy-text";
    text.readOnly = true;
    text.rows = Math.max(2, Math.min(10, lines.length));
    text.value = lines.join("\n");
    text.setAttribute("aria-label", "待复制的整行文本");
    const hint = el("div", "sheet-info", lines.length + " 行 · 可长按选择部分文字");
    hint.setAttribute("role", "status");
    const actions = el("div", "sheet-actions");
    const selected = () => text.selectionStart !== text.selectionEnd;
    const copy = button("复制全部", async () => {
      const value = selected() ? text.value.slice(text.selectionStart, text.selectionEnd) : text.value;
      try {
        await navigator.clipboard.writeText(value);
        if (text.isConnected) {
          closeSheet();
          toast("已复制到手机剪贴板");
        }
      } catch {
        if (!text.isConnected) return;
        text.focus({preventScroll:true});
        if (!selected()) text.select();
        hint.textContent = "请长按所选文字，使用系统复制";
      }
    }, "primary");
    text.onselect = () => { copy.textContent = selected() ? "复制所选" : "复制全部"; };
    actions.append(button("取消", closeSheet), copy);
    modal($("copy-label").textContent, text, hint, actions);
  };
  function canNote(t) {
    return session && t === target && (t.ready || t.browse) && Number.isSafeInteger(t.frame?.generation) &&
      !inactive() && connectedPane(t);
  }
  function editNote(t) {
    if (!canNote(t)) return;
    const key = paneKey(t.machine, t.pane), generation = t.frame.generation, view = t.view;
    const previous = paneNote(t), local = editor = {note:true, composing:false};
    const input = el("input");
    input.id = "note-text";
    input.value = previous;
    input.maxLength = 96;
    input.placeholder = "例如：日志窗口";
    input.setAttribute("aria-label", "本次备注");
    input.setAttribute("aria-describedby", "note-hint");
    input.setAttribute("enterkeyhint", "done");
    input.autocomplete = input.autocapitalize = "off";
    input.setAttribute("autocorrect", "off");
    input.spellcheck = false;
    const hint = el("div", "sheet-info");
    hint.id = "note-hint";
    hint.setAttribute("role", "status");
    function finish(value) {
      if (editor !== local || local.composing) return;
      closeSheet();
      if (!canNote(t) || t.view !== view || t.frame.generation !== generation || paneKey(t.machine, t.pane) !== key)
        return toast("终端已变化，未修改备注");
      if (value) notes.set(key, {text:value, generation});
      else notes.delete(key);
      renderMachines();
      describePane(t);
      toast(value ? "已保存本次备注" : "已清除本次备注");
    }
    const save = button("保存", () => { if (valid()) finish(input.value.trim()); }, "primary");
    function valid() {
      const value = input.value.trim();
      const error = controlChars.test(input.value) ? "请移除控制符" :
        Array.from(value).length > 24 ? "备注最多 24 个字符" : "";
      hint.textContent = error || "仅本次登录可见，断开后清除。最多 24 字。";
      input.setAttribute("aria-invalid", String(!!error));
      save.disabled = !!error || !value || local.composing;
      return !save.disabled;
    }
    input.oninput = valid;
    input.addEventListener("compositionstart", () => { local.composing = true; valid(); });
    input.addEventListener("compositionend", () => { local.composing = false; valid(); });
    input.onkeydown = event => {
      if (event.key !== "Enter" || event.isComposing || event.keyCode === 229) return;
      event.preventDefault();
      if (!event.repeat && valid()) finish(input.value.trim());
    };
    const actions = el("div", "sheet-actions");
    actions.append(button("取消", closeSheet));
    if (previous) actions.append(button("清除", () => finish("")));
    actions.append(save);
    valid();
    modal("本次备注", input, hint, actions);
    input.focus({preventScroll:true});
  }
  $("settings").onclick = () => {
    const t = target;
    if (!t) return;
    const size = el("span", null, font + " px");
    const sizing = el("div", "zoom");
    function adjust(step) {
      font = Math.max(10, Math.min(24, font + step));
      document.documentElement.style.setProperty("--font", font + "px");
      size.textContent = font + " px";
      followResize();
    }
    sizing.append(button("A−", () => adjust(-1)), size, button("A+", () => adjust(1)));
    const copy = button(t.browse ? "复制本段历史" : "复制当前画面", async () => {
      closeSheet();
      try {
        const text = frozenRows(t).map(r => r.map(run => run[0]).join("")).join("\n").trimEnd();
        await navigator.clipboard.writeText(text);
        toast("已复制到手机剪贴板");
      } catch {
        toast("请长按所需内容选择复制");
      }
    });
    copy.prepend(icon("copy"));
    copy.disabled = !t.frame;
    const note = paneNote(t);
    const detail = [paneName(t.pane), paneLabel(t.machine, t.pane), "PID " + t.pane.pid].filter(Boolean).join(" · ");
    const info = [addNote(el("p", null, t.machine + " / " + detail), note)];
    const edit = button(note ? "修改本次备注" : "添加本次备注", () => editNote(t));
    edit.prepend(icon("edit"));
    edit.disabled = !canNote(t);
    if (t.frame?.codex?.mouse && session.control && t.frame.writable)
      info.push(el("p", null, "启用输入后，可点 ▸ 展开活动，滑到画面边缘后继续上下滑动即可翻看 Codex。操作会同步到电脑。"));
    else if (t.frame?.alternate) info.push(el("p", null, session.control && t.frame.writable ?
      "全屏应用自行管理历史。若应用支持翻页，可启用输入后点「固定翻页键」，或在更多按键中发送 PgUp 或 PgDn。" :
      "全屏应用自行管理历史，当前只能查看共享画面。"));
    if (t.frame?.alternate && (t.frame.rows.length < 12 || t.frame.cols < 40))
      info.push(el("p", null, "电脑端窗口偏小。若只见状态栏，请在电脑上放大终端窗口。"));
    const reload = button("重新读取画面", () => restart(t));
    reload.disabled = !!t.recheck;
    if (openHost(t.machine)) {
      const create = button("新建标签或窗口", () => openPanel(t.machine, t.pane));
      create.prepend(icon("plus"));
      info.push(create);
    }
    modal("终端选项", ...info, sizing, edit, copy, reload,
      button("切换终端", goBack), button("断开连接", exitDialog, "danger"));
  };
  function pause() {
    if (suspended) return;
    releaseWakeLock();
    setSuspended(true);
    losePageContact();
    if (!session) return;
    stopDirectory();
    clearToast();
    closeSheet();
    if (target) {
      retire(target);
      disarm();
      target.ready = false;
      target.frame = null;
      if (writing) showMessage("warning", "离开时有发送中的输入，请先核对画面。");
      resetScreen();
      waiting("已暂停");
    }
  }
  function resume() {
    if (!suspended || document.hidden) return;
    setSuspended(false);
    checkDeadline();
    if (!session) return;
    acquireWakeLock();
    if (target) reconnect(target);
    refresh();
  }
  document.addEventListener("visibilitychange", () => document.hidden ? pause() : resume());
  window.addEventListener("pagehide", pause);
  window.addEventListener("pageshow", (e) => { if (e.persisted) resume(); });
  window.addEventListener("offline", () => {
    if (!session || inactive()) return;
    session.offline = true;
    stopDirectory();
    forgetNotes();
    directoryMessage("手机网络已断开，列表显示上次的状态。");
    // Safari can miss the corresponding online event during a handoff.
    // Retry reads in the foreground, but never replay unconfirmed input.
    dirTimer = setTimeout(refresh, 2000);
    if (!target) return;
    retire(target);
    target.ready = false;
    target.failures++;
    disarm();
    if (target.browse) historyControls(target.browse);
    else if ($("find-bar").hidden) schedule(target, 2000);
    if (writing) showMessage("warning", "网络断开，输入可能已执行。请先核对画面，切勿重复发送。");
    status("网络断开", "bad");
  });
  window.addEventListener("online", () => {
    checkDeadline();
    if (!session || inactive()) return;
    if (session.offline) {
      // Some phones install another address shortly after online, aborting
      // requests in flight. Let users read and check the pane immediately.
      // Require a catalog and a healthy screen after this short transition
      // before enabling the final confirmation. Never queue its tap.
      stopDirectory();
      session.offline = false;
      session.handoff = {until:performance.now() + 2000, probes:new Set(["/list", "/frame"])};
    }
    if (target && !target.browse && $("find-bar").hidden) reconnect(target);
    refresh();
  });
  // Opening the QR in a tab already showing /connect only changes the
  // fragment. Remove it immediately, without retiring an active terminal.
  window.addEventListener("hashchange", () => {
    if (location.hash && readInvitation()) checkPairing();
  });
  function dismissLayer() {
    const active = document.activeElement;
    if ((composing || findComposing || editor?.composing) && active?.matches("input,textarea"))
      active.blur();
    else if (sheet.open) closeSheet();
    else if (chordPad) closeChords(true);
    else if (!$("find-bar").hidden) $("find-close").click();
    else return false;
    return true;
  }
  window.addEventListener("popstate", (event) => {
    if (location.hash) return;
    if (session && target) {
      const switching = target.returning;
      target.returning = false;
      // Some mobile browsers handle Back in the IME or dialog themselves,
      // others navigate first. Dismiss only the active layer and restore
      // the same pane entry. The explicit switch action still leaves it.
      if (!event.state?.pane && ((!switching && dismissLayer()) || writing)) {
        history.pushState({pane:true}, "", location.pathname);
        waitingOnInput();
        return;
      }
      goBack();
    } else if (event.state?.pane) {
      // Going forward must never restore a retired terminal or input grant.
      // Reuse this entry on the next selection so repeated Back/Forward
      // gestures never multiply copies of the directory.
      history.replaceState({retired:true}, "", location.pathname);
    }
  });
  function followResize() {
    if (!target) return;
    if (!$("find-bar").hidden) {
      if (hit >= 0) $("rows").querySelector("mark")?.scrollIntoView({block:"center", inline:"nearest"});
      return;
    }
    const book = target.browse || (!follow && target.screenRead);
    if (book) {
      target.wheelPin = null;
      restoreSpot(book, book.spot);
    } else if (follow) scrollEnd();
  }
  // The input bar can also change height without a window resize. Follow
  // the actual screen after layout, not every visual-viewport scroll event.
  if (window.ResizeObserver) new ResizeObserver(followResize).observe(screen);
  function viewport() {
    // Zooming or panning can move a held key out from under the finger
    // without resizing the layout viewport or changing elementFromPoint.
    stopPages();
    const area = window.visualViewport;
    if (area) {
      // Preserve natural page panning while zoomed. A modal, however,
      // must keep its text and actions inside the actual visible rectangle.
      const zoomed = Math.abs(area.scale - 1) >= .02, root = document.documentElement;
      const height = zoomed ? window.innerHeight : area.height;
      root.style.setProperty("--vh", Math.round(height) + "px");
      root.style.setProperty("--offset", (zoomed ? 0 : Math.round(area.offsetTop)) + "px");
      root.classList.toggle("compact", height < 405);
      root.classList.toggle("tight", height < 295);
      sheet.style.setProperty("--vh", Math.floor(area.height) + "px");
      sheet.style.setProperty("--offset", area.offsetTop + "px");
      sheet.style.setProperty("--vx", area.offsetLeft + "px");
      sheet.style.setProperty("--vw", Math.floor(area.width) + "px");
      sheet.classList.toggle("compact", area.height < 405);
      sheet.classList.toggle("tight", area.height < 295);
      sheet.classList.toggle("narrow", area.width < 260);
    }
    if (!window.ResizeObserver) followResize();
  }
  window.visualViewport?.addEventListener("resize", viewport);
  window.visualViewport?.addEventListener("scroll", viewport);
  window.addEventListener("resize", viewport);
  viewport();
  checkPairing();
})();
