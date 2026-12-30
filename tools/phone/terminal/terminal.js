"use strict";

(() => {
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
    $(id).textContent = message;
    $(id).hidden = !message;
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
  function closeSheet() {
    if (sheet.open) sheet.close();
    $("sheet-body").replaceChildren();
  }
  function modal(title, ...children) {
    $("sheet-title").textContent = title;
    $("sheet-body").replaceChildren(...children);
    if (!sheet.open) sheet.showModal();
  }
  $("close").onclick = closeSheet;
  sheet.addEventListener("click", (event) => {
    if (event.target !== sheet) return;
    const rect = sheet.getBoundingClientRect();
    if (event.clientY < rect.top || event.clientY > rect.bottom ||
        event.clientX < rect.left || event.clientX > rect.right) closeSheet();
  });
  const welcome = "五终端 · JTerm Remote";
  const pin = $("pin"), field = $("text"), screen = $("screen");
  let session = null, target = null, machines = [];
  let expiryTimer, dirTimer, dirEpoch = 0, dirCache, reading = false, writing = false, submitting = false;
  let invitation = new URLSearchParams(location.hash.slice(1)).get("pair");
  if (location.hash || history.state?.pane) history.replaceState(null, "", location.pathname);
  if (!/^[a-f0-9]{64}$/.test(invitation)) invitation = null;
  $("origin").textContent = location.host + " · TLS 1.3";

  class HttpError extends Error {
    constructor(code) { super(); this.code = code; }
  }
  async function post(path, body, auth, signal) {
    const headers = { "Content-Type": "application/json" };
    if (auth) headers.Authorization = "Bearer " + auth.token;
    if (path === "/list" && auth?.catalog) {
      headers["X-JTerm-Catalog"] = Number.isSafeInteger(dirCache) ? String(dirCache) : "0";
    }
    const controller = new AbortController();
    const timeout = setTimeout(() => controller.abort(), 8500);
    const cancel = () => controller.abort();
    signal?.addEventListener("abort", cancel, { once: true });
    try {
      const result = await fetch(path, {
        method: "POST", cache: "no-store", credentials: "omit", redirect: "error",
        referrerPolicy: "same-origin", headers, signal: controller.signal,
        body: body === undefined ? undefined : JSON.stringify(body),
      });
      if (!result.ok) throw new HttpError(result.status);
      if (auth === session && auth) auth.last = Date.now();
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
    pin.value = "";
    $("connect").disabled = true;
  }
  const pinHint = "输入电脑上显示的 8 位配对码。";
  async function checkPairing() {
    if (submitting || session) return;
    submitting = true;
    login("正在检查配对状态…");
    try {
      const challenge = await post("/challenge");
      if (challenge.temporary || (!challenge.enrolled && !invitation)) {
        invitation = null;
        return login(pinHint, false);
      }
      let proof;
      try {
        const device = await browserKey(challenge.machine, !challenge.enrolled);
        if (!device) return login("请用之前配对的浏览器打开，或在电脑上重新配对。", true);
        const signature = await crypto.subtle.sign(
          { name: "ECDSA", hash: "SHA-256" }, device.key, new TextEncoder().encode(challenge.challenge));
        proof = { challenge: challenge.challenge, public_key: device.public_key,
          signature: Array.from(new Uint8Array(signature)) };
      } catch {
        return login("请允许浏览器存储配对信息，或退出无痕模式。", challenge.enrolled);
      }
      if (!challenge.enrolled) proof.invitation = invitation;
      invitation = null;
      connected(await post("/pair", proof));
    } catch (error) {
      login(error.code === 401 ? "配对已失效，请重新扫描电脑上的二维码。" :
        "无法连接，请检查网络和电脑上的终端共享。", true);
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
  $("help").onclick = () => modal("如何配对",
    el("p", null, "在电脑上启动终端共享。手机和电脑连接同一 Wi-Fi 时，可在电脑执行以下命令。"),
    el("pre", null, "jwm-remote terminal serve --apps all --allow-lan --allow-input"),
    el("p", null, "打开电脑显示的 HTTPS 地址，核对证书指纹，再输入 8 位配对码。配对码 2 分钟内有效，仅供一次连接。"),
    el("p", null, "使用公网中继时，扫描带有记住浏览器选项的二维码，即可在这台手机上再次连接。"),
    button("知道了", closeSheet, "primary"));

  function connected(auth) {
    if (!auth.token) throw new Error();
    session = { ...auth, seq: 0, view: 0, expires: Date.now() + auth.lifetime * 1000, last: Date.now() };
    expiryTimer = setInterval(checkDeadline, 1000);
    pin.value = "";
    pin.blur();
    closeSheet();
    $("login").hidden = true;
    $("workspace").hidden = false;
    $("connected-info").textContent = (auth.remembered ? "已配对" : "临时连接") +
      (auth.control ? " · 按终端启用输入" : " · 只读访问");
    $("sessions-title").focus({preventScroll:true});
    refresh();
  }
  function checkDeadline() {
    if (target?.ready && performance.now() - target.seen >= 7000) {
      target.ready = false;
      if (target.armed) disarm();
      status("画面过期", "bad");
      access();
    }
    if (session && (Date.now() >= session.expires || Date.now() - session.last >= session.idle * 1000)) {
      leave(session.remembered ? "会话已过期，请重新连接。" : "临时会话已过期，请在电脑上重新开启共享。");
    }
  }
  function leave(message) {
    clearInterval(expiryTimer);
    session = null;
    reading = false;
    dirEpoch++;
    clearTimeout(dirTimer);
    clearTarget();
    showSearch(false);
    machines = [];
    dirCache = null;
    $("machines").replaceChildren();
    $("count").textContent = "正在查找机器…";
    $("workspace").hidden = true;
    $("login").hidden = false;
    showMessage("list-error", "");
    login(message, true);
  }
  function signOut() {
    const old = session;
    leave(old.remembered ? "已断开连接。你可以用这个浏览器重新连接。" :
      "已断开连接。再次连接时，请在电脑上重新开启终端共享。");
    post("/disconnect", undefined, old).catch(() => {});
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
  const paneDetail = pane => (pane.label ? pane.label + " · " : "") + "PID " + pane.pid;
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
    query.value = "";
    if (visible) query.focus({preventScroll:true});
    else query.blur();
    applySearch();
  }
  $("search").onclick = () => showSearch($("filter").hidden);
  $("cancel-search").onclick = () => { showSearch(false); $("search").focus({preventScroll:true}); };
  query.oninput = applySearch;
  query.onkeydown = event => {
    if (event.isComposing || event.keyCode === 229) return;
    if (event.key === "Escape") showSearch(false);
    if (event.key === "Enter") query.blur();
  };
  function renderMachines() {
    const online = machines.filter(m => m.online).length;
    const count = machines.reduce((n, m) => n + m.panes.length, 0);
    $("count").textContent = online + " / " + machines.length + " 台在线 · " + count + " 个终端";
    const nodes = [];
    const focused = document.activeElement?.closest?.(".session")?.dataset;
    for (const machine of machines) {
      const group = el("section", "machine" + (machine.online ? " online" : ""));
      const head = el("div", "machine-head");
      head.append(icon("screen"), el("h2", null, machine.id), el("span", null, machine.online ? "在线" : "离线"));
      const body = el("div", "machine-body");
      if (machine.panes.length === 0) body.append(el("p", null, machine.online ?
        "尚无共享终端，请在这台机器打开已授权的应用。" : "等待机器重新连接…"));
      for (const pane of machine.panes) {
        const item = button("", () => select(machine.id, pane), "session");
        const text = el("div", "session-text");
        text.append(el("strong", null, paneName(pane)), el("small", null, paneDetail(pane)));
        item.dataset.pane = pane.id;
        item.dataset.machine = machine.id;
        item.title = machine.id + " · " + paneName(pane) + " · " + paneDetail(pane);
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
    $("machines").replaceChildren(...nodes);
    applySearch();
    if (focused) {
      const row = Array.from($("machines").querySelectorAll(".session")).find(item =>
        item.dataset.pane === focused.pane && item.dataset.machine === focused.machine);
      row?.focus({preventScroll:true});
    }
    highlight();
  }
  function highlight() {
    document.querySelectorAll(".session").forEach((item) => {
      item.setAttribute("aria-current", String(target?.pane.id === item.dataset.pane &&
        target?.machine === item.dataset.machine));
    });
  }
  async function refresh() {
    if (!session || reading || document.hidden) return;
    clearTimeout(dirTimer);
    const owner = session, epoch = ++dirEpoch;
    reading = true;
    $("refresh").setAttribute("aria-busy", "true");
    let delay = 3000;
    try {
      const data = await post("/list", undefined, owner);
      if (epoch !== dirEpoch || owner !== session) return;
      showMessage("list-error", "");
      if (data === null) return; // The gateway confirmed the same catalog.
      const version = owner.catalog && Number.isSafeInteger(data.revision)
        ? data.revision : JSON.stringify(data.machines);
      if (version !== dirCache) {
        dirCache = version;
        machines = data.machines;
        renderMachines();
        reconcile();
      }
    } catch (error) {
      if (epoch !== dirEpoch || expired(error, owner)) return;
      showMessage("list-error", "连接中断，正在重试。列表显示上次的状态。");
      delay = 1500;
    } finally {
      if (epoch === dirEpoch) {
        reading = false;
        $("refresh").setAttribute("aria-busy", "false");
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
  function lineNode(row) {
    const line = el("div");
    for (const [text, fg, bg, flags] of row) {
      if (!flags && fg < 0 && bg < 0) {
        line.append(document.createTextNode(text));
        continue;
      }
      const span = el("span", (flags & 16) ? "cursor" : "", text);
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
  let font = 14, wrap = true, follow = true, previousRows = [];
  let followTop = 0, followLeft = 0;
  function updateWrap() {
    screen.classList.toggle("wrap", wrap);
    $("wrap").setAttribute("aria-pressed", String(wrap));
    $("wrap").textContent = wrap ? "自动换行" : "原始排版";
    if (wrap) screen.scrollLeft = 0;
  }
  function scrollEnd() {
    follow = true;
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
    $("bottom").hidden = true;
  }
  $("bottom").onclick = scrollEnd;
  screen.addEventListener("scroll", () => {
    const onCursor = Math.abs(followTop - screen.scrollTop) < 3 &&
      Math.abs(followLeft - screen.scrollLeft) < 3;
    follow = onCursor || (!target?.frame?.alternate && wrap &&
      screen.scrollHeight - screen.clientHeight - screen.scrollTop < 28);
    $("bottom").hidden = follow;
  }, {passive: true});
  $("wrap").onclick = () => { wrap = !wrap; updateWrap(); if (follow) scrollEnd(); };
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
    const rows = frame.rows.slice();
    if (!frame.alternate) {
      // Ignore unused rows below the prompt on a tall desktop terminal.
      while (rows.length && !rows[rows.length-1].length) rows.pop();
    }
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
    const dimensions = frame.cols + " × " + (frame.rows.length - frame.history) +
      (frame.alternate ? " · TUI" : "");
    if ($("dimensions").textContent !== dimensions) $("dimensions").textContent = dimensions;
    $("clip").hidden = !frame.clipped;
    if (follow) scrollEnd();
    else if (anchor?.isConnected) screen.scrollTop += anchor.getBoundingClientRect().top - top;
  }
  // Freeze the bounded, already-redacted screen. Only decorate the active
  // hit, even if a single character matches every cell in the frame.
  const findQuery = $("find-query");
  let matches = [], hit = -1;
  function unmark() {
    if (hit < 0) return;
    const { row } = matches[hit];
    $("rows").children[row].replaceWith(lineNode(target.frame.rows[row]));
    hit = -1;
  }
  function clearFind() {
    findQuery.value = "";
    $("find-bar").hidden = true;
    $("find-count").textContent = "";
    matches = [];
    hit = -1;
  }
  function moveHit(step) {
    if (!matches.length) return;
    const next = (hit + step + matches.length) % matches.length;
    unmark();
    hit = next;
    const {row, start, end} = matches[hit];
    const line = $("rows").children[row];
    let offset = 0;
    for (const node of Array.from(line.childNodes)) {
      const text = node.textContent;
      const from = Math.max(0, start - offset), to = Math.min(text.length, end - offset);
      offset += text.length;
      if (from >= to) continue;
      const parts = [text.slice(0, from), el("mark", "", text.slice(from, to)), text.slice(to)];
      if (node.nodeType === Node.TEXT_NODE) node.replaceWith(...parts);
      else node.replaceChildren(...parts);
    }
    $("find-count").textContent = (hit + 1) + " / " + matches.length;
    line.querySelector("mark")?.scrollIntoView({block: "center", inline: "nearest"});
  }
  function findText() {
    unmark();
    matches = [];
    const text = findQuery.value;
    if (text) {
      const pattern = new RegExp(text.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"), "giu");
      Array.from($("rows").children).forEach((line, row) => {
        for (const m of line.textContent.matchAll(pattern)) {
          matches.push({row, start: m.index, end: m.index + m[0].length});
        }
      });
    }
    $("find-count").textContent = text ? "0 / 0" : "";
    $("find-prev").disabled = $("find-next").disabled = !matches.length;
    moveHit(1);
  }
  $("find").onclick = () => {
    const t = target;
    if (!t?.frame || t.armed || writing || !t.ready) return;
    retire(t);
    t.ready = false;
    $("find-bar").hidden = false;
    status("已暂停", "paused");
    access();
    findText();
    findQuery.focus({preventScroll:true});
  };
  $("find-close").onclick = () => {
    if (!target) return;
    restart(target);
    $("pane-title").focus({preventScroll:true});
  };
  $("find-next").onclick = () => moveHit(1);
  $("find-prev").onclick = () => moveHit(-1);
  findQuery.oninput = findText;
  findQuery.onkeydown = event => {
    if (event.isComposing || event.keyCode === 229) return;
    if (event.key === "Escape" || event.key === "Enter") {
      event.preventDefault();
      if (event.key === "Escape") $("find-close").click();
      else moveHit(event.shiftKey ? -1 : 1);
    }
  };

  function resetScreen() {
    clearFind();
    $("rows").replaceChildren();
    previousRows = [];
    $("dimensions").textContent = "";
    $("clip").hidden = true;
    screen.scrollLeft = 0;
    scrollEnd();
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
  function canWrite(t) {
    return !!(t && t === target && session?.control && t.ready && t.frame?.writable &&
      connectedPane(t)?.writable && !document.hidden && performance.now() - t.seen < 7000);
  }
  function access() {
    const t = target;
    if (!t) return;
    const may = session?.control && t.pane.writable && t.frame?.writable !== false;
    $("find").hidden = t.armed || !$("find-bar").hidden;
    $("find").disabled = !t.ready || writing;
    $("review").hidden = t.armed || !$("find-bar").hidden;
    $("controls").hidden = !t.armed;
    $("lock").hidden = !t.armed;
    $("arm").hidden = !may;
    $("arm").disabled = !canWrite(t) || writing;
    $("access").textContent = may ? "当前只读" : "只读访问 · 未授权输入";
    $("send").disabled = writing || !t.armed || !canWrite(t);
    $("shortcuts").querySelectorAll("button").forEach(key => { key.disabled = $("send").disabled; });
  }
  function disarm(report = false) {
    if (target) target.armed = false;
    if ($("keys").classList.contains("navigation")) showKeys(false);
    composing = false;
    field.value = "";
    updateBytes();
    field.blur();
    closeSheet();
    access();
    if (report) toast("输入已锁定");
  }
  function retire(t) {
    clearTimeout(t.timer);
    if (t.abort) t.abort.abort();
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
  function select(machine, pane) {
    if (!session) return;
    if (writing) return toast("正在等待输入回执，请稍候");
    if (target?.machine === machine && target?.pane.id === pane.id) return;
    query.blur();
    clearTarget();
    if (!history.state?.pane) history.pushState({pane: true}, "", location.pathname);
    target = { machine, pane, view: ++session.view, frame: null, armed: false,
      ready: false, seen: 0, failures: 0, unchanged: 0, lost: false };
    $("terminal").hidden = false;
    $("empty").hidden = true;
    $("workspace").classList.add("open");
    $("pane-title").textContent = paneName(pane);
    $("pane-host").textContent = machine + " · PID " + pane.pid;
    badge($("badge"), pane.app);
    document.title = paneName(pane) + " · " + machine + " · JTerm";
    $("pane-title").focus({preventScroll:true});
    highlight();
    status("正在连接");
    waiting("正在读取画面…");
    access();
    poll(target);
  }
  function goBack() {
    if (writing) return toast("正在等待输入回执，请稍候");
    if (history.state?.pane) {
      history.back();
      return;
    }
    clearTarget();
    $("sessions-title").focus({preventScroll:true});
    refresh();
  }
  $("back").onclick = goBack;

  function lost(t) {
    if (t.lost) return;
    retire(t);
    t.ready = false;
    t.lost = true;
    t.frame = null;
    disarm();
    resetScreen();
    access();
    const online = machines.find(m => m.id === t.machine)?.online;
    status(online ? "终端不可用" : "机器离线", "bad");
    waiting(online ? "终端已关闭或不再共享。请返回列表选择终端。" :
      "机器离线，正在等待原终端重新连接。", true);
  }
  function reconcile() {
    const t = target;
    if (!t || document.hidden) return;
    const pane = connectedPane(t);
    if (!pane) return lost(t);
    t.pane = pane;
    if (!pane.writable && t.armed) disarm();
    if (t.lost) restart(t);
    access();
  }
  function restart(t) {
    if (target !== t || !session) return;
    retire(t);
    if (writing) showMessage("warning", "重新连接时有输入尚未确认，可能已执行。请先核对画面。");
    t.view = ++session.view;
    t.ready = t.lost = false;
    t.frame = null;
    t.failures = t.unchanged = 0;
    disarm();
    resetScreen();
    access();
    status("重新连接");
    waiting("正在读取画面…");
    poll(t);
  }
  $("reload").onclick = () => { if (target) restart(target); refresh(); };
  function identity(t) {
    return { machine: t.machine, pane: t.pane.id, view: t.view };
  }
  function schedule(t, delay) {
    clearTimeout(t.timer);
    if (target === t && !document.hidden && !t.lost)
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
    if (!t || target !== t || t.abort || !session || document.hidden || t.lost) return;
    const owner = session, controller = new AbortController(), receipt = t.receipt;
    t.abort = controller;
    const current = () => t === target && t.abort === controller && owner === session;
    let delay = 260;
    try {
      const read = { ...identity(t), known: t.frame?.revision || "" };
      if (owner.delta) read.delta = true;
      const data = await post("/frame", read, owner, controller.signal);
      if (!current()) return;
      if (data.status === "gone") {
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
        if (++t.failures > 2 && t.armed) disarm();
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
        if (!t.frame || f.alternate !== t.frame.alternate) {
          wrap = !f.alternate;
          updateWrap();
        }
        if (t.armed && (f.generation !== t.frame?.generation || !f.writable)) {
          disarm();
          toast("终端状态已改变，输入已锁定");
        }
        t.frame = f;
        render(f);
        t.unchanged = 0;
      } else if (data.status === "unchanged" && t.frame) {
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
      status("实时", "ok");
      waiting("");
      access();
    } catch (error) {
      if (!current() || expired(error, owner)) return;
      t.ready = false;
      if (t.armed) disarm();
      status("正在重连", "bad");
      if (!t.frame) waiting("暂时无法读取画面，正在重试。", true);
      access();
      delay = Math.min(5000, 450 * 2 ** Math.min(++t.failures, 4));
    } finally {
      if (current()) {
        t.abort = null;
        schedule(t, delay);
      }
    }
  }

  let appendEnter = true;
  $("arm").onclick = () => {
    const t = target, view = t?.view, generation = t?.frame?.generation;
    if (!canWrite(t)) return;
    modal("启用终端输入？",
      el("strong", null, t.machine + " / " + paneName(t.pane) + " · PID " + t.pane.pid),
      el("p", null, "输入会立即写入这个终端，可以执行命令。切换终端或离开页面后会自动锁定。"),
      button("确认启用", () => {
        closeSheet();
        if (!canWrite(t) || t.view !== view || t.frame.generation !== generation) {
          return toast("画面已变化，请重新确认");
        }
        t.armed = true;
        appendEnter = true;
        $("submit-mode").setAttribute("aria-pressed", "true");
        field.placeholder = "输入命令或文本";
        showMessage("warning", "");
        access();
        field.focus({preventScroll:true});
      }, "primary"),
      button("保持只读", closeSheet));
  };
  $("lock").onclick = () => disarm(true);
  $("submit-mode").onclick = () => {
    appendEnter = !appendEnter;
    $("submit-mode").setAttribute("aria-pressed", String(appendEnter));
    field.placeholder = appendEnter ? "输入命令或文本" : "仅发送文本";
    toast(appendEnter ? "发送后附加回车" : "仅发送文本，不附加回车");
  };

  function failedWrite(t, message) {
    t.ready = false;
    clearToast();
    disarm();
    showMessage("warning", message);
    status("等待核对", "bad");
  }
  async function send(input) {
    const t = target, owner = session;
    if (!t?.armed || writing) return;
    if (!canWrite(t)) {
      disarm();
      return toast("画面已过期，请重新确认");
    }
    const view = t.view;
    const packet = { ...identity(t), generation: t.frame.generation, seq: ++owner.seq, input };
    writing = true;
    showMessage("warning", "");
    if (input.kind === "text") {
      field.value = "";
      updateBytes();
    }
    access();
    try {
      const result = await post("/input", packet, owner);
      if (target !== t || owner !== session || view !== t.view) return;
      if (result.status === "accepted") {
        t.receipt = packet.seq;
        t.unchanged = 0;
        scrollEnd();
        return;
      }
      const reason = {
        read_only: "当前终端只允许查看。",
        busy: "终端正忙，输入未发送。请核对画面再试。",
        invalid: "终端不支持这次输入。",
        gone: "会话已切换或关闭，输入未发送。",
      };
      failedWrite(t, reason[result.status] || "未收到回执，输入可能已执行。请先核对画面，切勿重复发送。");
    } catch (error) {
      if (expired(error, owner) || target !== t || view !== t.view) return;
      const reason = {
        400: "输入格式不受支持。",
        403: "当前终端只允许查看。",
        409: "画面或输入序号已变化。请先核对终端。",
      };
      failedWrite(t, reason[error.code] || "网络中断，输入可能已执行。请先核对画面，切勿重复发送。");
    } finally {
      writing = false;
      if (target === t && owner === session) {
        access();
        if (view === t.view && !t.abort && $("find-bar").hidden) schedule(t, 30);
      }
    }
  }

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
    const keys = $("keys");
    keys.classList.toggle("navigation", expanded);
    keys.replaceChildren(...(expanded ? navigation : quick).map(key => keyButton(key, false)));
    keys.scrollLeft = 0;
    if (follow && target) scrollEnd();
  }
  showKeys(false);
  $("more").onclick = () => {
    const keys = el("div", "keypad");
    for (const key of [...quick, ...other]) keys.append(keyButton(key, true));
    const expanded = $("keys").classList.contains("navigation");
    const toggle = button(expanded ? "恢复常用按键" : "固定方向与翻页键", () => {
      closeSheet();
      showKeys(!expanded);
      $("more").focus({preventScroll:true});
    });
    modal("发送按键", toggle, keys);
  };
  $("shortcuts").onmousedown = $("composer").onmousedown = (e) => {
    // Keep an open soft keyboard while tapping individual keys.
    if (document.activeElement === field && e.target.closest("button")) e.preventDefault();
  };
  let composing = false, imeFinished = 0;
  field.addEventListener("compositionstart", () => { composing = true; });
  field.addEventListener("compositionend", () => { composing = false; imeFinished = performance.now(); });
  const controlChars = /[\u0000-\u001f\u007f-\u009f\u061c\u200e\u200f\u2028-\u202e\u2066-\u2069]/u;
  const encoder = new TextEncoder();
  function updateBytes() {
    if (draftToast) clearToast();
    const count = $("byte-count");
    const bytes = encoder.encode(field.value).length;
    const max = session?.max_input || 0;
    count.textContent = bytes ? bytes + " / " + max + " B" : "";
    count.hidden = !bytes;
    $("dimensions").hidden = !!bytes;
    count.dataset.over = String(bytes > max);
    field.setAttribute("aria-invalid", String(bytes > max || controlChars.test(field.value)));
  }
  field.addEventListener("input", updateBytes);
  field.addEventListener("paste", (event) => {
    if (controlChars.test(event.clipboardData?.getData("text") || "")) {
      event.preventDefault();
      toast("请分行输入，不支持粘贴换行或控制符", true);
    }
  });
  field.addEventListener("keydown", (event) => {
    if (event.isComposing || event.keyCode === 229 || composing) return;
    if (event.key === "Escape") { event.preventDefault(); field.blur(); }
    if (event.key === "Enter" && (event.repeat || performance.now() - imeFinished < 100)) event.preventDefault();
  });
  $("composer").onsubmit = (event) => {
    event.preventDefault();
    if (composing || writing || !session) return;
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
  };

  $("settings").onclick = () => {
    const t = target;
    if (!t) return;
    const size = el("span", null, font + " px");
    const sizing = el("div", "zoom");
    function adjust(step) {
      font = Math.max(10, Math.min(24, font + step));
      document.documentElement.style.setProperty("--font", font + "px");
      size.textContent = font + " px";
      if (follow) scrollEnd();
    }
    sizing.append(button("A−", () => adjust(-1)), size, button("A+", () => adjust(1)));
    const copy = button("复制当前画面", async () => {
      closeSheet();
      try {
        const text = t.frame.rows.map(r => r.map(run => run[0]).join("")).join("\n").trimEnd();
        await navigator.clipboard.writeText(text);
        toast("已复制到手机剪贴板");
      } catch {
        toast("请长按所需内容选择复制");
      }
    });
    copy.prepend(icon("copy"));
    copy.disabled = !t.frame;
    modal("终端选项", el("p", null, t.machine + " / " + paneName(t.pane) + " · " + paneDetail(t.pane)),
      sizing, copy, button("重新读取画面", () => restart(t)),
      button("切换终端", goBack), button("断开连接", exitDialog, "danger"));
  };
  function pause() {
    if (!session) return;
    ++dirEpoch;
    reading = false;
    clearTimeout(dirTimer);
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
    checkDeadline();
    if (document.hidden || !session) return;
    if (target) restart(target);
    refresh();
  }
  document.addEventListener("visibilitychange", () => document.hidden ? pause() : resume());
  window.addEventListener("pagehide", pause);
  window.addEventListener("pageshow", (e) => { if (e.persisted) resume(); });
  window.addEventListener("offline", () => {
    if (!target) return;
    retire(target);
    target.ready = false;
    disarm();
    if (writing) showMessage("warning", "网络断开，输入可能已执行。请先核对画面，切勿重复发送。");
    status("网络断开", "bad");
  });
  window.addEventListener("online", resume);
  window.addEventListener("popstate", (event) => {
    if (session && target) {
      if (writing && !event.state?.pane) history.pushState({pane: true}, "", location.pathname);
      goBack();
    } else if (event.state?.pane) {
      // Going forward must never restore a retired terminal or input grant.
      history.replaceState(null, "", location.pathname);
    }
  });
  function followResize() {
    if (follow && target && $("find-bar").hidden) scrollEnd();
  }
  // The input bar can also change height without a window resize. Follow
  // the actual screen after layout, not every visual-viewport scroll event.
  if (window.ResizeObserver) new ResizeObserver(followResize).observe(screen);
  function viewport() {
    const area = window.visualViewport;
    if (area && Math.abs(area.scale - 1) < .02) {
      document.documentElement.style.setProperty("--vh", Math.round(area.height) + "px");
      document.documentElement.style.setProperty("--offset", Math.round(area.offsetTop) + "px");
    }
    if (!window.ResizeObserver) followResize();
  }
  window.visualViewport?.addEventListener("resize", viewport);
  window.visualViewport?.addEventListener("scroll", viewport);
  window.addEventListener("resize", viewport);
  viewport();
  checkPairing();
})();
