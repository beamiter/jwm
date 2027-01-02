"use strict";

// Run with local Node Playwright and Chromium. Every request, including the
// HTML entry, is fulfilled here. There are no live terminals or credentials.
// Set JTERM_UI_SHOTS to a private output directory for synthetic screenshots.
const assert = require("node:assert/strict");
const { EventEmitter, once } = require("node:events");
const fs = require("node:fs");
const path = require("node:path");
const { chromium } = require(process.env.PLAYWRIGHT_MODULE || "playwright");

const assets = path.resolve(__dirname, "../tools/phone/terminal");
const origin = "https://jterm.invalid";
const machine = "1".repeat(64), ticket = "2".repeat(64);
const challenge = "jwm-phone-v1:" + machine + ":" + "3".repeat(64);
const panes = ["frost", "anvil", "ember", "aether", "forge"].map((app, index) => ({
  app, id: String(index + 1).padStart(32, "0"), pid: 3401 + index, number: 1,
  label: index ? "" : "项目工作区", writable: index !== 2,
}));
const mime = {
  "/index.html": "text/html; charset=utf-8", "/terminal.js": "text/javascript; charset=utf-8",
  "/terminal.css": "text/css", "/icon.svg": "image/svg+xml",
  "/app.webmanifest": "application/manifest+json",
};
const policy = [
  "default-src 'none'", "style-src 'self'", "script-src 'self'", "img-src 'self' blob:",
  "connect-src 'self'", "manifest-src 'self'", "worker-src 'self'",
  "frame-ancestors 'none'", "base-uri 'none'", "form-action 'none'",
].join("; ");

const line = (n) => [["记录 " + String(n).padStart(6, "0"), 6, -1, 0],
  ["  ", -1, -1, 0], ["同步完成", 2, -1, 0]];
const logs = (first, count) => Array.from({length: count}, (_, i) => line(first + i));

class Fixture extends EventEmitter {
  constructor(mount, remembered) {
    super();
    this.mount = mount;
    this.remembered = remembered;
    this.errors = [];
    this.challenges = 0;
    this.pairs = [];
    this.reads = [];
    this.opens = [];
    this.writes = [];
    this.history = [];
    this.lists = 0;
    this.catalog = 1;
    this.panes = panes.map(pane => ({...pane}));
    this.revision = 1;
    this.generation = 1;
    this.first = 4608;
    this.rows = logs(this.first, 110);
    this.rows.push([["~/workspace ", 6, -1, 0], ["❯ ", 2, -1, 1], [" ", -1, -1, 16]]);
  }
  // The browser's request event can fire before the mock receives the
  // packet. Synchronize held responses on arrival at this endpoint.
  arrival(name) {
    return once(this, name, {signal:AbortSignal.timeout(5000)});
  }
  async handle(route) {
    const req = route.request(), url = new URL(req.url());
    assert.equal(url.origin, origin);
    assert.ok(url.pathname.startsWith(this.mount + "/"), url.pathname);
    assert.equal(url.search + url.hash, "");
    const endpoint = url.pathname.slice(this.mount.length);
    const body = req.postDataJSON();
    if (req.method() === "GET") {
      const file = ["/", "/connect", "/connect/"].includes(endpoint) ? "/index.html" : endpoint;
      assert.ok(mime[file], file);
      return route.fulfill({ path: path.join(assets, file),
        contentType: mime[file], headers: {"Content-Security-Policy": policy, "Cache-Control":"no-store"} });
    }
    assert.equal(req.method(), "POST");
    if (endpoint === "/challenge") {
      this.challenges++;
      if (this.denyChallenge) return route.fulfill({status:403});
      if (this.failChallenge) {
        this.failChallenge = false;
        return route.abort("failed");
      }
      return route.fulfill({json: this.remembered ?
        {machine, challenge:this.invalidChallenge ? "unknown" : challenge,
          enrolled: !!this.publicKey, qr_only: true} : {temporary: true}});
    }
    if (endpoint === "/pair") {
      this.pairs.push(body);
      this.emit("pair");
      if (this.lostProof) return route.abort("failed");
      if (this.holdPair) await this.holdPair;
      if (this.remembered) {
        assert.equal(body.challenge, challenge);
        assert.equal(body.signature.length, 64);
        assert.equal(body.public_key.length, 65);
        if (!this.publicKey) {
          assert.equal(body.invitation, ticket);
          this.publicKey = body.public_key;
        } else {
          assert.deepEqual(body.public_key, this.publicKey);
          assert.equal(body.invitation, undefined);
        }
      } else assert.deepEqual(body, {pin:"01234567"});
      return route.fulfill({json: {token:"test-session", control:true, remembered:this.remembered,
        idle:90, lifetime:1800, max_input:4000, catalog:true, delta:true, history:true,
        screen_bound:this.screenBound,
        relayed:!!this.mount, automatic:this.remembered && !!this.mount}});
    }
    assert.equal(req.headers().authorization, "Bearer test-session");
    if (this.revoke) return route.fulfill({status:401});
    if (this.paused && (endpoint === "/list" || endpoint === "/frame"))
      return route.fulfill({status:404});
    if (endpoint === "/list") {
      this.lists++;
      this.emit("list");
      if (this.failList) return route.abort("failed");
      if (this.holdList) {
        this.emit("held-list");
        await this.holdList;
      }
      if (req.headers()["x-jterm-catalog"] === String(this.catalog)) return route.fulfill({status:204});
      return route.fulfill({json:{revision:this.catalog, machines:[{id:"studio", online:true, panes:this.panes, ...this.workspace}]}});
    }
    if (endpoint === "/frame") {
      this.reads.push(body);
      if (this.holdFrame) {
        this.emit("held-frame");
        await this.holdFrame;
      }
      if (this.failFrames) return route.abort("failed");
      if (this.busyFrames) {
        this.emit("busy-frame");
        return route.fulfill({json:{status:"busy"}});
      }
      if (this.gone) {
        this.gone = false;
        return route.fulfill({json:{status:"gone"}});
      }
      const revision = String(this.revision);
      if (this.retryViews > 0) {
        this.retryViews--;
        return route.fulfill({json:{status:"gone", retry_view:true}});
      }
      const headers = this.frameIdle ? {"X-JTerm-Idle":this.frameIdle} : {};
      if (body.known === revision) return route.fulfill({headers, json:{status:"unchanged"}});
      const pane = this.panes.find(p => p.id === body.pane);
      const alternate = !!this.alternate;
      const history = alternate || !this.first ? 0 : Math.min(48, this.rows.length - 1);
      return route.fulfill({headers, json:{status:"frame", frame:{cols:this.cols || 100, history,
        alternate, codex:this.codex, clipped:false, writable:pane.writable, rows:this.rows, revision, generation:this.generation,
        history_cursor: alternate || !this.first ? undefined : "older-" + this.first}}});
    }
    if (endpoint === "/open") {
      this.opens.push(body);
      this.emit("open");
      if (this.holdOpen) await this.holdOpen;
      return route.fulfill({json:this.receipt});
    }
    if (endpoint === "/input") {
      this.writes.push(body);
      this.emit("input");
      if (this.holdWrite) await this.holdWrite;
      if (this.invalidInput) {
        this.invalidInput = false;
        return route.fulfill({json:{status:"invalid"}});
      }
      if (this.rejectInput) {
        this.rejectInput();
        this.rejectInput = null;
        return route.fulfill({json:{status:"gone"}});
      }
      if (this.dropReply) {
        this.dropReply = false;
        return route.abort("failed");
      }
      return route.fulfill({json:{status:"accepted"}});
    }
    if (endpoint === "/history") {
      this.history.push(body);
      this.emit("history");
      if (this.busy || this.defer > 0) {
        if (this.defer > 0) this.defer--;
        return route.fulfill({json:{status:"busy"}});
      }
      if (this.expired) return route.fulfill({json:{status:"expired"}});
      if (this.holdHistory) await this.holdHistory;
      const before = Number(body.cursor.replace("older-", ""));
      assert.ok(before > 0 && before <= this.first);
      const first = Math.max(0, before - (this.pageRows || 96));
      return route.fulfill({json:{status:"history", rows:logs(first, before - first),
        cols:100, clipped:false, cursor:first ? "older-" + first : ""}});
    }
    if (endpoint === "/disconnect") {
      if (this.holdDisconnect) await this.holdDisconnect;
      if (this.failDisconnect) return route.abort("failed");
      return route.fulfill({status:204});
    }
    throw new Error("Unexpected request " + endpoint);
  }
  async run(browser, fn) {
    const context = await browser.newContext({viewport:{width:393, height:852},
      deviceScaleFactor:1, isMobile:true, hasTouch:true, locale:"zh-CN", serviceWorkers:"block"});
    const page = await context.newPage();
    page.setDefaultTimeout(5000);
    page.on("pageerror", e => this.errors.push(e.message));
    page.on("console", event => {
      if (/Content Security Policy/i.test(event.text())) this.errors.push(event.text());
    });
    await context.route("**/*", async route => {
      try { await this.handle(route); }
      catch (error) {
        this.errors.push(error.stack);
        await route.abort().catch(() => {});
      }
    });
    try {
      await fn(page, this);
      assert.deepEqual(this.errors, []);
    } finally {
      if (this.errors.length) console.error(this.errors);
      await context.close();
    }
  }
}

async function shot(page, name) {
  if (!process.env.JTERM_UI_SHOTS) return;
  fs.mkdirSync(process.env.JTERM_UI_SHOTS, {recursive:true, mode:0o700});
  await page.screenshot({path: path.join(process.env.JTERM_UI_SHOTS, name + ".png"), animations:"disabled"});
}
async function connect(page, fixture) {
  await page.goto(origin + fixture.mount + "/connect" + (fixture.remembered ? "#pair=" + ticket : ""));
  if (!fixture.remembered) {
    await page.fill("#pin", "01234567");
    await page.tap("#connect");
  }
  await page.waitForSelector(".session");
}
async function open(page) {
  await page.locator(".session").first().tap();
  await page.waitForSelector('#live[data-state="ok"]');
}
async function arm(page) {
  await page.tap("#arm:enabled");
  await page.tap("#sheet-body button.primary");
  await page.waitForSelector("#text");
}
async function openFromEmpty(page, fixture) {
  fixture.panes = [];
  fixture.workspace = {windows:panes.map(p => p.app)};
  const frost = {...panes[0], pid:8500};
  await page.goto(origin + fixture.mount + "/connect#pair=" + ticket);
  await page.waitForSelector(".new-terminal");
  assert.match(await page.innerText(".machine-body"), /新建/);
  await shot(page, "open-empty");
  await page.tap(".new-terminal");
  assert(await page.isDisabled('.open-kinds [value="tab"]'));
  assert.equal(await page.locator(".open-apps button:enabled").count(), 5);
  assert.deepEqual(await page.locator(".open-profiles button").allTextContents(),
    ["Shell", "Block", "Unified", "Chat", "Codex CLI", "agy CLI"]);
  await page.tap('.open-apps [value="frost"]');
  await page.tap('.open-profiles [value="codex"]');
  await shot(page, "open-frost");
  fixture.receipt = {status:"started",app:"frost",pid:8500};
  // Two other new panes arrive first. Neither matches the host receipt.
  fixture.panes = [{...frost, pid:8600, id:"d".repeat(32)}, {...frost, number:2, id:"e".repeat(32)}];
  const later = fixture.arrival("open");
  await page.evaluate(() => { const b = document.querySelector("#open-confirm"); b.click(); b.click(); });
  await later;
  assert.deepEqual(fixture.opens, [{machine:"studio",revision:1,seq:1,
    target:{kind:"window",app:"frost"},start:"codex"}]);
  fixture.catalog++;
  await page.waitForSelector(".session", {state:"attached"});
  assert(await page.isVisible(".open-panel"));
  assert.equal(fixture.reads.length, 0);
  fixture.panes.push(frost);
  fixture.workspace.tabs = [frost.id];
  fixture.catalog++;
  await page.waitForSelector('#live[data-state="ok"]');
  assert.equal(fixture.reads[0].pane, frost.id);
  assert(await page.isVisible("#arm"));
  assert.equal(fixture.opens.length, 1);
  assert.equal(fixture.writes.length, 0);
  console.log("ok  empty catalog, six profiles, avoid duplicate taps, follow exact new application");
}

async function nativeTabs(page, fixture) {
  const alt = {...panes[0], pid:7820, id:"8".repeat(32), label:"另一窗口"};
  const created = {...alt, number:2, id:"b".repeat(32), label:""};
  fixture.panes.push(alt);
  fixture.workspace = {windows:panes.map(p => p.app), tabs:[panes[0].id, alt.id, panes[4].id]};
  await connect(page, fixture);
  await shot(page, "open-directory");
  await open(page);
  await page.tap("#new-pane");
  assert.equal(await page.inputValue("#open-source"), panes[0].id);
  assert.equal(await page.locator(".open-apps button:enabled").count(), 2);
  await page.selectOption("#open-source", alt.id);
  await page.tap('.open-apps [value="forge"]');
  assert.equal(await page.inputValue("#open-source"), panes[4].id);
  await page.tap('.open-apps [value="frost"]');
  assert.equal(await page.inputValue("#open-source"), alt.id);
  assert.match(await page.textContent("#open-source option:checked"), /^Frost #1 · PID 7820 · /);
  await page.tap('.open-profiles [value="agy"]');
  await shot(page, "open-tab");
  const cdp = await page.context().newCDPSession(page);
  for (const [width, height, scale, side = 0] of [
    [320,568,1], [667,320,1], [852,393,1], [568,320,1,44],
    [667,320,2], [320,568,2], [393,852,2], [393,852,1],
  ]) {
    await page.setViewportSize({width,height});
    await cdp.send("Emulation.setSafeAreaInsetsOverride", {insets:{left:side,right:side}});
    await cdp.send("Emulation.setPageScaleFactor", {pageScaleFactor:scale});
    await page.waitForFunction(({width, height, scale, side}) => {
      const style = document.getElementById("sheet").style;
      return innerWidth === width && innerHeight === height && Math.abs(visualViewport.scale - scale) < .02 &&
        parseInt(getComputedStyle(document.documentElement).getPropertyValue("--left")) === side &&
        parseInt(style.getPropertyValue("--vw")) === Math.floor(visualViewport.width) &&
        parseInt(style.getPropertyValue("--vh")) === Math.floor(visualViewport.height);
    }, {width, height, scale, side});
    const size = width + "x" + height + " at " + scale;
    assert(await page.locator("#sheet").evaluate(n => n.scrollWidth <= n.clientWidth + 1), size);
    const small = await page.locator(".open-panel button").evaluateAll(nodes =>
      nodes.filter(n => n.clientWidth < 42 || n.clientHeight < 42 || n.scrollWidth > n.clientWidth + 1)
        .map(n => [n.textContent, n.clientWidth, n.clientHeight, n.scrollWidth]));
    assert.deepEqual(small, [], size + " " + JSON.stringify(small));
    if (width !== 393 && scale === 1) await shot(page, "open-tab-" + width);
  }
  await cdp.detach();
  fixture.receipt = {status:"opened",pane:created.id};
  const go = fixture.arrival("open");
  await page.tap("#open-confirm");
  await go;
  assert.deepEqual(fixture.opens[0], {machine:"studio",revision:1,seq:1,
    target:{kind:"tab",pane:alt.id},start:"agy"});
  fixture.panes.push(created);
  fixture.catalog++;
  await page.waitForFunction(() => document.getElementById("pane-title").textContent === "Frost #2");
  await page.waitForSelector('#live[data-state="ok"]');
  assert.match(await page.getAttribute('.session[aria-current="true"]', "title"), /agy CLI/);
  assert.equal(fixture.reads.at(-1).pane, created.id);
  assert.equal(fixture.writes.length, 0);
  await arm(page);
  await page.fill("#text", "草稿");
  await page.tap("#new-pane");
  assert(!await page.isVisible("#sheet"));
  assert.equal(await page.inputValue("#text"), "草稿");
  await page.fill("#text", "");
  await page.tap("#settings");
  assert.match(await page.innerText("#sheet-body"), /agy CLI/);
  await page.locator("#sheet-body button").filter({hasText:"新建标签"}).tap();
  fixture.receipt = {status:"unconfirmed"};
  await page.tap(".open-profiles [value=chat]");
  await page.tap("#open-confirm");
  await page.waitForSelector(".open-result");
  assert.match(await page.innerText(".open-result"), /避免重复/);
  assert.equal(fixture.opens[1].seq, 2);
  assert.equal(fixture.opens[1].start, "chat");
  assert.equal(fixture.opens.length, 2);
  assert.equal(fixture.writes.length, 0);
  assert.equal(await page.innerText("#pane-title"), "Frost #2");
  console.log("ok  native tabs, choose window, six modes, preserve drafts, no input replay");
}

async function noRetarget(page, fixture) {
  await connect(page, fixture);
  await open(page);
  assert.equal(await page.locator(".new-terminal").count(), 0);
  assert(!await page.isVisible("#new-pane"));
  fixture.workspace = {windows:["anvil"], tabs:[panes[0].id]};
  fixture.catalog++;
  await page.waitForSelector("#new-pane");
  await page.tap("#new-pane");
  fixture.workspace.tabs = [];
  fixture.catalog++;
  await fixture.arrival("list");
  await page.waitForSelector("#refresh[aria-busy=false]", {state:"attached"});
  await page.tap("#open-confirm");
  assert.match(await page.innerText(".open-hint"), /变化/);
  assert.equal(fixture.opens.length, 0);
  await page.tap("#close");
  await page.tap("#new-pane");
  assert(await page.isDisabled("#open-confirm"));
  assert.match(await page.innerText(".open-hint"), /Frost.*请选择/);
  assert.equal(await page.locator('.open-apps [aria-pressed=true]').count(), 0);
  await page.tap('.open-apps [value="anvil"]');
  assert(await page.isDisabled('.open-kinds [value="tab"]'));
  let release;
  fixture.holdOpen = new Promise(r => { release = r; });
  fixture.receipt = {status:"started",app:"anvil",pid:4521};
  const pending = fixture.arrival("open");
  await page.tap("#open-confirm");
  await pending;
  await page.tap("#close");
  await page.tap("#new-pane");
  assert(!await page.isVisible("#sheet"));
  release();
  fixture.panes.push({...panes[1], pid:4521, id:"9".repeat(32)});
  fixture.catalog++;
  await page.waitForSelector('.session[data-pane="' + "9".repeat(32) + '"]', {state:"attached"});
  assert.equal(await page.innerText("#pane-title"), "Frost #1");
  assert.equal(fixture.opens.length, 1);
  assert.equal(fixture.writes.length, 0);
  console.log("ok  old hosts, stale targets, closing a pending request cancels only the switch");
}

async function backgroundTabReceipt(page, fixture) {
  // Aether may republish the original pane when parking a tab. That
  // frame can arrive before the open receipt, or just after a lost one.
  const source = panes[3], created = {...source, id:"d".repeat(32), number:2};
  fixture.panes = [source];
  fixture.workspace = {windows:["aether"], tabs:[source.id]};
  await connect(page, fixture);
  await open(page);
  async function republish() {
    const marker = "parked " + ++fixture.generation;
    fixture.rows = [[[marker, -1, -1, 0]]];
    fixture.revision++;
    await page.waitForFunction(text => document.querySelector("#rows").textContent.includes(text), marker);
  }

  // An unsubmitted form is tied to the old pane, so dismiss it.
  await page.tap("#new-pane");
  await republish();
  assert(!await page.isVisible("#sheet"));
  assert.equal(fixture.opens.length, 0);

  // The result is informational. A new frame must not hide a warning
  // or make a second submission possible.
  fixture.receipt = {status:"unconfirmed"};
  await page.tap("#new-pane");
  await page.tap("#open-confirm:enabled");
  await page.waitForSelector(".open-result");
  await republish();
  assert(await page.isVisible(".open-result"));
  assert.match(await page.innerText(".open-result"), /未确认.*避免重复/);
  assert.equal(await page.locator(".open-panel button:enabled").count(), 1);
  await page.tap(".open-panel button.primary");

  let release;
  fixture.holdOpen = new Promise(done => { release = done; });
  fixture.receipt = {status:"opened",pane:created.id};
  await page.tap("#new-pane");
  await page.tap('.open-profiles [value="agy"]');
  const pending = fixture.arrival("open");
  await page.tap("#open-confirm:enabled");
  await pending;
  try {
    await republish();
    assert(await page.isVisible(".open-panel"));
    assert.equal(await page.locator(".open-panel button:enabled, .open-panel select:enabled").count(), 0);
    fixture.panes.push(created);
    fixture.catalog++;
  } finally { release(); }
  await page.waitForFunction(() => document.getElementById("pane-title").textContent === "Aether #2");
  await page.waitForSelector('#live[data-state="ok"]');
  assert.equal(fixture.reads.at(-1).pane, created.id);
  assert(await page.isVisible("#arm"));
  assert.equal(fixture.opens.length, 2);
  assert.equal(fixture.writes.length, 0);
  console.log("ok  retain submitted tab receipts and warnings across source frame changes");
}

async function startupRecovery(page, fixture) {
  // A freshly restored route can serve the document but refuse its next
  // connections. Recovery must work with neither script nor stylesheet.
  const entry = origin + fixture.mount + "/connect";
  let blocked;
  await page.route(/\/(?:terminal\.js|terminal\.css|icon\.svg)$/, async route => {
    const css = route.request().url().endsWith("/terminal.css");
    if (blocked === "both" || blocked === (css ? "style" : "script"))
      return route.abort("connectionrefused");
    if (!blocked && css) await page.waitForTimeout(250);
    return route.fallback();
  });
  async function recover(invited) {
    const before = fixture.challenges;
    for (const failure of ["script", "both", "style"]) {
      blocked = failure;
      if (failure === "script") await page.goto(entry + (invited ? "#pair=" + ticket : ""));
      else await page.reload();
      await page.waitForSelector("#opening");
      assert.match(await page.textContent("#intro"), /浏览器菜单中刷新本页/);
      assert(await page.locator("#help").evaluate(b => b.hidden));
      assert.equal(await page.locator("form:visible,button:visible,#workspace:visible").count(), 0);
      assert.equal(await page.evaluate(() => location.hash.length), invited ? 70 : 0);
      assert.equal(fixture.challenges, before);
    }
    blocked = null;
    await page.reload();
    await page.waitForSelector(fixture.remembered ? ".session" : "#pin");
    assert.equal(page.url(), entry);
    assert.equal(await page.locator("#opening").count(), 0);
    assert(!await page.locator("#help").evaluate(b => b.hidden));
    assert.equal(fixture.challenges, before + 1);
    assert.equal(fixture.writes.length, 0);
  }
  await recover(fixture.remembered);
  if (fixture.remembered) {
    assert.equal(fixture.pairs.length, 1);
    assert.equal(fixture.pairs[0].invitation, ticket);
    await recover(false);
    assert.equal(fixture.pairs.length, 2);
    assert.equal(fixture.pairs[1].invitation, undefined);
  } else {
    await page.tap("#help");
    await page.waitForSelector("#sheet[open]");
    assert.equal(fixture.pairs.length, 0);
  }
  console.log("ok  " + (fixture.mount ? "shared" : "direct") +
    " startup hint and browser refresh after partial loading, no automatic submission");
}

async function pairing(page, fixture) {
  const root = origin + fixture.mount;
  fixture.failChallenge = true;
  await page.goto(root + "/");
  await page.waitForSelector("#retry");
  assert.equal(page.url(), root + "/connect");
  assert.equal(await page.isVisible("#pin"), false);
  assert.match(await page.textContent("#intro"), /五终端配对二维码/);
  const manifest = await page.evaluate(async () => {
    const url = document.querySelector("link[rel=manifest]").href;
    const data = await (await fetch(url)).json();
    return [data.start_url, data.scope, data.icons[0].src].map(item => new URL(item, url).href);
  });
  assert.deepEqual(manifest, [root + "/connect", root + "/", root + "/icon.svg"]);
  await shot(page, "pair");
  await page.tap("#help");
  assert.equal(await page.innerText("#sheet pre"), "jwm-remote terminal access manage");
  await shot(page, "relay-help");
  await page.tap("#sheet-body button");
  assert.match(await page.innerText("#sheet pre"), /terminal serve/);
  await page.tap("#close");
  await connect(page, fixture);
  assert.equal(page.url(), root + "/connect");
  assert(await page.isVisible("#enrolled"));
  assert.match(await page.innerText("#connected-info"), /公网中继/);
  await shot(page, "remembered");
  await page.tap("#enroll-bookmark");
  assert.equal(await page.innerText("#sheet pre"), root + "/connect");
  await page.evaluate(() => Object.defineProperty(navigator, "clipboard",
    {value:{writeText:async text => { window.copied = text; }}}));
  await page.tap("#sheet-body .primary");
  assert.equal(await page.evaluate(() => window.copied), root + "/connect");
  await page.tap("#bookmark");
  await page.evaluate(() => { navigator.clipboard.writeText = async () => { throw new Error(); }; });
  await page.tap("#sheet-body .primary");
  assert.match(await page.innerText("#sheet-body .primary"), /长按/);
  await page.tap("#close");
  await open(page);
  await arm(page);
  await page.fill("#text", "草稿不保存");
  await page.reload();
  await page.waitForSelector(".session");
  assert.equal(fixture.pairs.length, 2);
  assert.equal(await page.isVisible("#enrolled"), false);
  assert.equal(await page.isVisible("#terminal"), false);
  assert.equal(await page.inputValue("#text"), "");
  assert.equal(await page.evaluate(() => localStorage.length + sessionStorage.length), 0);
  assert.deepEqual(await page.evaluate(async () => (await indexedDB.databases()).map(row=>row.name)),
    ["jterm-browser-v1"]);
  await page.tap("#exit");
  await page.tap("#sheet button.danger");
  await page.waitForSelector("#retry");
  assert.equal(await page.textContent("#rows"), "");
  assert.equal(fixture.writes.length, 0);
  console.log("ok  scoped pairing, remembered reload, canonical private bookmark, explicit disconnect");
}

async function pullScreen(page, direction = "older") {
  const cdp = await page.context().newCDPSession(page);
  const area = await page.locator("#screen").boundingBox();
  const at = (type, fraction) => cdp.send("Input.dispatchTouchEvent", {
    type, touchPoints:type === "touchEnd" ? [] : [{id:1,
      x:area.x + (direction === "right" ? 1 - fraction : .5) * area.width,
      y:area.y + (direction === "right" ? .5 : direction === "older" ? fraction : 1 - fraction) * area.height}],
  });
  await at("touchStart", .2);
  for (let i = 1; i <= 12; i++) await at("touchMove", .2 + .05 * i);
  // End the drag at rest. Inertia would intentionally move the probe
  // line during the next, independent paging assertion.
  await page.waitForTimeout(140);
  await at("touchEnd");
  await cdp.detach();
}

async function pageBoundary(page, older) {
  const mark = await page.evaluate(older => {
    const screen = document.getElementById("screen"), lines = document.getElementById("rows").children;
    screen.scrollTop = older ? 90 : screen.scrollHeight - screen.clientHeight - 80;
    const line = older ? lines[5] : lines[lines.length - 8];
    window.spot = line;
    const edge = older ? lines[0] : lines[lines.length - 1];
    return {text:edge.textContent, y:line.getBoundingClientRect().top};
  }, older);
  await page.waitForFunction(({older, text}) => {
    const rows = document.getElementById("rows");
    return (older ? rows.firstElementChild : rows.lastElementChild).textContent !== text;
  }, {older, text:mark.text});
  const after = await page.evaluate(() => (window.spot.isConnected
    ? window.spot.getBoundingClientRect().top : null));
  assert.notEqual(after, null);
  assert(Math.abs(after - mark.y) < 1.1, [mark.y, after]);
}

async function reading(page, fixture) {
  await connect(page, fixture);
  await open(page);
  await shot(page, "live");
  await pullScreen(page);
  await page.waitForSelector("#terminal.reviewing");
  await page.waitForSelector("#bottom");
  assert.equal(await page.isVisible("#arm"), false);
  const view = fixture.reads.at(-1).view;
  await page.waitForFunction(() => document.getElementById("screen").scrollTop > 600);
  await pageBoundary(page, true);
  assert.deepEqual(fixture.history[0], {view, pane:panes[0].id, machine:"studio",
    generation:1, cursor:"older-4608"});
  const readCount = fixture.reads.length;
  fixture.revision++;
  fixture.rows = logs(5000, 115);
  await shot(page, "history");
  await page.tap("#find");
  await page.fill("#find-query", "004541");
  assert.equal(await page.innerText("#find-count"), "1 / 1");
  assert.equal(await page.innerText("#rows mark"), "004541");
  await shot(page, "search");
  await page.tap("#find-close");
  assert.equal(await page.isVisible("#bottom"), true);
  // Force both ends of a bounded window to drop data, then read it back.
  for (let i = 0; i < 20; i++) await pageBoundary(page, true);
  assert(await page.locator("#rows > div").count() <= 1536);
  assert.equal(await page.isVisible("#newer"), true);
  const requests = fixture.history.length;
  await pageBoundary(page, false);
  assert.equal(fixture.history.length, requests + 1);
  let release;
  fixture.holdHistory = new Promise(resolve => { release = resolve; });
  const pending = fixture.arrival("history");
  await page.locator("#screen").evaluate(s => s.scrollTop = 90);
  await pending;
  const latest = await page.locator("#rows > div").last().textContent();
  await page.locator("#screen").evaluate(async s => {
    s.scrollTop = s.scrollHeight - s.clientHeight - 80;
    await new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
  });
  assert.equal(fixture.history.length, requests + 2);
  fixture.holdHistory = null;
  release();
  await page.waitForFunction(text => document.getElementById("rows").lastElementChild.textContent !== text,
    latest);
  assert.equal(fixture.history.length, requests + 3);
  assert.equal(fixture.reads.length, readCount);
  assert.deepEqual(fixture.writes, []);
  await page.tap("#bottom");
  await page.waitForSelector('#live[data-state="ok"]');
  assert.equal(fixture.reads.at(-1).known, "");
  assert(fixture.reads.at(-1).view > view);
  assert((await page.innerText("#rows")).includes("005114"));
  assert.equal(await page.isVisible("#text"), false);
  console.log("ok  touch scroll, anchored history both ways, bounded rows, scoped search, fresh read");
}

async function momentum(page, fixture) {
  fixture.first = 430;
  fixture.rows = logs(430, 77);
  await connect(page, fixture);
  await open(page);
  const cdp = await page.context().newCDPSession(page);
  const touch = (type, ...touchPoints) => cdp.send("Input.dispatchTouchEvent", {type, touchPoints});
  for (const delay of [0, 360]) {
    const view = fixture.reads.at(-1).view;
    const rect = await page.locator("#screen").boundingBox();
    for (let i = 0; i < 10; i++) {
      await touch(i ? "touchMove" : "touchStart", {
        x:rect.x + rect.width * .5, y:rect.y + rect.height * (.15 + i * .075),
      });
      await page.waitForTimeout(24);
    }
    await touch("touchEnd");
    // Unlike pullScreen, leave the terminal moving at touch-up. Chromium
    // can now consume the next click simply to stop the scroll.
    await page.waitForTimeout(160 + delay);
    await page.waitForSelector("#terminal.reviewing");
    await page.tap("#bottom");
    await page.waitForSelector('#live[data-state="ok"]');
    assert.equal(fixture.reads.at(-1).view, view + 1);
    assert.equal(fixture.reads.filter(r => r.view > view && !r.known).length, 1);
    assert(await page.isHidden("#controls"));
    assert(await page.isHidden("#sheet"));
  }
  await page.tap("#history");
  const button = await page.locator("#bottom").boundingBox();
  const point = {x:button.x + button.width * .5, y:button.y + button.height * .5, id:1};
  await touch("touchStart", point);
  await touch("touchMove", {...point, x:point.x - 26});
  await touch("touchEnd");
  await page.waitForTimeout(80);
  assert(await page.isVisible("#terminal.reviewing"));
  await touch("touchStart", point, {...point, id:2, x:point.x - 85});
  await touch("touchEnd");
  await page.waitForTimeout(80);
  assert(await page.isVisible("#terminal.reviewing"));
  await touch("touchStart", point);
  await page.waitForTimeout(680);
  await touch("touchEnd");
  await page.waitForTimeout(80);
  assert(await page.isVisible("#terminal.reviewing"));
  await page.focus("#bottom");
  await page.keyboard.press("Enter");
  await page.waitForSelector('#live[data-state="ok"]');
  await page.click("#history");
  await page.click("#bottom");
  await page.waitForSelector('#live[data-state="ok"]');
  await cdp.detach();
  assert.equal(fixture.writes.length, 0);
  console.log("ok  one tap during inertia, drag/multitouch/long press ignored, keyboard and mouse retained");
}

async function copyLines(page, fixture) {
  await connect(page, fixture);
  await open(page);
  await page.evaluate(() => Object.defineProperty(navigator, "clipboard",
    {value:{writeText:async text => { window.copied = text; }}}));
  assert.equal(await page.isVisible("#copy-lines"), false);
  await page.tap("#history");
  await page.waitForFunction(() => document.getElementById("rows").childElementCount > 190);
  const requests = fixture.history.length;
  const visible = await page.evaluate(() => {
    const area = document.getElementById("screen").getBoundingClientRect();
    return Array.from(document.querySelectorAll("#rows > div")).filter(row => {
      const rect = row.getBoundingClientRect();
      return rect.top < area.bottom - 1 && rect.bottom > area.top + 1;
    }).map(row => row.textContent).join("\n");
  });
  assert(visible.split("\n").length < 50);
  await page.tap("#copy-lines");
  const preview = page.locator("#copy-text");
  assert.equal(await preview.inputValue(), visible);
  assert(await preview.evaluate(input => input.readOnly));
  await preview.evaluate(input => { input.focus(); input.setSelectionRange(3, 9); });
  await page.getByRole("button", {name:"复制所选"}).tap();
  assert.equal(await page.evaluate(() => window.copied), visible.slice(3, 9));
  await page.tap("#find");
  await page.fill("#find-query", "004600  同步");
  assert.equal(await page.locator("#rows .found mark").count(), 3);
  await page.tap("#copy-lines");
  assert.equal(await preview.inputValue(), "记录 004600  同步完成");
  await shot(page, "copy-match");
  await page.getByRole("button", {name:"复制全部"}).tap();
  assert.equal(await page.evaluate(() => window.copied), "记录 004600  同步完成");
  await page.evaluate(() => { navigator.clipboard.writeText = async () => { throw new Error(); }; });
  await page.tap("#copy-lines");
  await page.getByRole("button", {name:"复制全部"}).tap();
  assert.match(await page.innerText(".sheet-info"), /系统复制/);
  const held = await preview.elementHandle();
  await page.evaluate(() => window.dispatchEvent(new Event("pagehide")));
  await preview.waitFor({state:"detached"});
  assert.equal(await held.evaluate(input => input.value), "");
  await held.dispose();
  assert.equal(fixture.history.length, requests);
  assert.equal(fixture.writes.length, 0);
  console.log("ok  local visible lines, selected excerpt and matched ANSI row without extra reads");
}

async function findEarlier(page, fixture) {
  await connect(page, fixture);
  await open(page);
  await page.tap("#history");
  await page.waitForSelector("#older:enabled");
  await page.tap("#find");
  assert.equal(await page.isVisible("#find-older"), false);
  const first = fixture.history.length;
  const older = page.locator("#find-older");
  const query = "004505  同步";
  await page.evaluate(() => {
    const field = document.getElementById("find-query");
    field.dispatchEvent(new CompositionEvent("compositionstart"));
    field.value = "同";
    field.dispatchEvent(new InputEvent("input", {isComposing:true, inputType:"insertCompositionText"}));
    field.dispatchEvent(new KeyboardEvent("keydown", {key:"Enter", isComposing:true}));
    document.getElementById("find-older").click();
  });
  assert.equal(await older.isDisabled(), true);
  await page.evaluate(() => document.getElementById("find-query").dispatchEvent(new CompositionEvent("compositionend")));
  await page.fill("#find-query", query);
  assert.equal(await page.innerText("#find-count"), "0 / 0");
  assert.equal(await older.textContent(), "再查一页");
  assert.equal(fixture.history.length, first);
  const next = async () => {
    const before = fixture.history.length;
    await older.tap();
    await page.waitForSelector("#find-older:enabled");
    assert.equal(fixture.history.length, before + 1);
    assert.deepEqual(Object.keys(fixture.history.at(-1)).sort(), ["cursor","generation","machine","pane","view"]);
  };
  await next();
  const mark = page.locator("#rows .found");
  assert.equal(await mark.innerText(), "记录 004505  同步完成");
  const y = (await mark.boundingBox()).y;
  await shot(page, "find-older");
  await next();
  assert.ok(Math.abs((await mark.boundingBox()).y - y) <= 1);
  await page.tap("#copy-lines");
  assert.equal(await page.inputValue("#copy-text"), "记录 004505  同步完成");
  await page.tap("#close");

  // A new query wins over a cursor response that arrives late.
  let release;
  fixture.holdHistory = new Promise(resolve => { release = resolve; });
  const sent = fixture.arrival("history"), rows = await page.textContent("#rows");
  await older.tap();
  await sent;
  assert.equal(await older.isDisabled(), true);
  await page.fill("#find-query", "004400");
  fixture.holdHistory = null;
  release();
  await page.waitForSelector("#find-older:enabled");
  await page.waitForTimeout(100);
  assert.equal(await page.textContent("#rows"), rows);
  assert.match(await mark.innerText(), /004400/);
  await page.fill("#find-query", "记录");
  const earliest = Number((await mark.innerText()).match(/\d+/)[0]);
  await next();
  assert.equal(Number((await mark.innerText()).match(/\d+/)[0]), earliest - 1);
  await page.evaluate(() => {
    document.documentElement.style.fontSize = "24px";
    document.getElementById("clip").hidden = false;
  });
  for (const [width, height] of [[320,330], [812,182], [393,852]]) {
    await page.setViewportSize({width,height});
    await page.waitForFunction(h => document.getElementById("workspace").clientHeight === h, height);
    assert.equal(await page.locator("#statusbar").evaluate(el => el.scrollWidth <= el.clientWidth), true);
    assert.equal(await page.locator("#find-bar").evaluate(el => el.scrollWidth <= el.clientWidth), true);
    const screen = await page.locator("#screen").boundingBox(), bar = await page.locator("#statusbar").boundingBox();
    assert.ok(screen.height >= 45 && screen.y + screen.height <= bar.y + 1);
  }
  await page.evaluate(() => { document.documentElement.style.fontSize = ""; });
  await page.fill("#find-query", "尚未出现的关键词");
  await page.locator("#screen").evaluate(el => el.scrollTop = el.scrollHeight);
  for (let n = 0; n < 16 && await older.textContent() === "再查一页"; n++) await next();
  assert.equal(await older.textContent(), "先到段首");
  assert.ok(await page.locator("#rows > div").count() <= 1536);
  assert.match(await page.textContent("#rows"), /workspace/);
  const before = fixture.history.length;
  await older.tap();
  assert.equal(fixture.history.length, before);
  assert.equal(await page.locator("#screen").evaluate(el => el.scrollTop), 0);
  await next();
  assert.doesNotMatch(await page.textContent("#rows"), /workspace/);
  fixture.expired = true;
  await older.tap();
  await page.waitForFunction(() => document.getElementById("find-older").textContent === "记录失效");
  assert.equal(await older.isDisabled(), true);
  await page.tap("#find-close");
  await page.tap("#bottom");
  await page.waitForSelector("#arm:enabled");
  assert.equal(fixture.writes.length, 0);
  assert.equal(await page.inputValue("#find-query"), "");
  console.log("ok  search one older page per tap, preserve matches, bound memory and cancel superseded reads");
}

async function inlineOnly(page, fixture) {
  fixture.first = 0;
  fixture.rows = logs(0, 100);
  await connect(page, fixture);
  await open(page);
  await pullScreen(page);
  await page.waitForSelector("#terminal.reviewing #older:disabled");
  const reads = fixture.reads.length;
  fixture.first = 96;
  fixture.revision++;
  fixture.rows = logs(96, 100);
  await page.waitForTimeout(650);
  assert.equal(fixture.reads.length, reads);
  assert.equal(fixture.history.length, 0);
  assert.match(await page.innerText("#rows"), /000001/);
  await page.tap("#bottom");
  await page.waitForSelector('#live[data-state="ok"]');
  assert.match(await page.innerText("#rows"), /000195/);
  fixture.alternate = true;
  fixture.revision++;
  await page.waitForFunction(() => document.getElementById("dimensions").textContent.includes("TUI"));
  await arm(page);
  await pullScreen(page);
  assert(await page.isHidden("#history"));
  assert(await page.isVisible("#controls"));
  // A second pull from the very top of a TUI does not synthesize PgUp.
  await page.locator("#screen").evaluate(s => { s.scrollTop = 0; });
  await page.fill("#text", "草稿");
  await pullScreen(page);
  assert.match(await page.textContent("#toast"), /全屏应用.*PgUp/);
  assert.equal(await page.inputValue("#text"), "草稿");
  await page.tap("#settings");
  assert.match(await page.textContent("#sheet-body"), /全屏应用.*PgUp/);
  await page.tap("#close");
  await pullScreen(page);
  assert(await page.isHidden("#toast"), "do not nag on repeated pulls");
  await page.tap("#lock");
  await page.tap("#back");
  fixture.alternate = false;
  fixture.first = 0;
  fixture.rows = logs(0, 3);
  fixture.revision++;
  await open(page);
  await pullScreen(page);
  assert.match(await page.textContent("#toast"), /已到可读记录开头/);
  assert.equal(fixture.writes.length + fixture.history.length, 0);
  console.log("ok  freeze long primary, explain empty history and alternate screen without keys");
}

const textRow = text => text ? [[text, -1, -1, 0]] : [];
const cursorRow = () => [["› ", 6, -1, 0], [" ", -1, -1, 16], ["Ask Codex", -1, -1, 2]];
async function cellLayout(page, fixture) {
  const values = ["abcd", "中文", "a文b", "e\u0301文b", "👩‍💻中", "🇨🇳💻", "全Ａ"];
  fixture.first = 0;
  fixture.rows = values.map(value => [[value, 6, -1, 0], ["|", 2, -1, 1], [" 完成", -1, -1, 0]]);
  // Exercise an actual over-wide grid even with a landscape phone.
  fixture.cols = page.viewportSize().width > 540 ? 200 : 100;
  fixture.rows.push(textRow("─".repeat(fixture.cols)), textRow("0123456789".repeat(fixture.cols / 10)), cursorRow());
  await connect(page, fixture);
  await open(page);
  const grid = page.locator("#screen");
  assert(await grid.evaluate(s => s.scrollWidth <= s.clientWidth + 1));
  assert(await page.locator(".grid-rule").evaluate(n => n.clientHeight < 25));
  await page.tap("#wrap");
  const x = await grid.evaluate(s => [...s.querySelectorAll("#rows > div > span")]
    .filter(n => n.textContent === "|").map(n => n.getBoundingClientRect().left));
  assert.equal(x.length, values.length);
  assert(Math.max(...x) - Math.min(...x) < 1, JSON.stringify(x));
  assert(await grid.evaluate(s => s.scrollWidth > s.clientWidth * 1.5));
  const rendered = await grid.evaluate(s => [...s.querySelectorAll("#rows > div")].map(n => n.textContent));
  assert.deepEqual(rendered, fixture.rows.map(row => row.map(run => run[0]).join("")));
  await shot(page, "raw-cells");
  await page.tap("#find");
  await page.fill("#find-query", "a文b| 完成");
  await page.waitForSelector("#rows mark");
  assert.equal((await page.locator("#rows mark").allTextContents()).join(""), "a文b| 完成");
  assert.equal(fixture.writes.length, 0);
  console.log("ok  original columns align Han, emoji, flag and combining text with literal copy and cross-run find");
}

async function rawHistory(page, fixture) {
  fixture.rows = logs(fixture.first, 44);
  for (const row of fixture.rows) row.push(["  进度 👩‍💻 " + "1234567890".repeat(7), -1, -1, 0]);
  await connect(page, fixture);
  await open(page);
  await page.tap("#wrap");
  const area = page.locator("#screen");
  const left = () => area.evaluate(s => s.scrollLeft);
  await pullScreen(page, "right");
  const offset = await left();
  assert(offset > 90);
  assert(!await page.locator("#terminal.reviewing").count());
  await pullScreen(page);
  await page.waitForSelector("#terminal.reviewing");
  for (let i = 0; i < 4 && !fixture.history.length; i++) await pullScreen(page);
  await page.waitForFunction(() => document.getElementById("rows").childElementCount > 44);
  assert(Math.abs(await left() - offset) < 2);
  assert.equal(fixture.history[0].cursor, "older-4608");
  const before = await area.evaluate(s => s.scrollTop);
  await pullScreen(page, "newer");
  assert(await area.evaluate(s => s.scrollTop) > before);
  await page.tap("#find");
  await page.fill("#find-query", "004557");
  await page.waitForSelector("#rows mark");
  await page.tap("#find-close");
  await page.tap("#bottom");
  await page.waitForSelector('#live[data-state="ok"]');
  assert.equal(await page.innerText("#wrap"), "原始排版");
  assert.equal(fixture.writes.length, 0);
  console.log("ok  original layout pans, swipes both ways, loads earlier rows and retains layout without input");
}

async function codexNative(page, fixture) {
  fixture.screenBound = fixture.alternate = true;
  const id = "11".repeat(8), next = "22".repeat(8);
  fixture.codex = {mouse:true, prompt:true, toggles:[{row:3, id}]};
  const reply = "• 已在五个终端核对结果。";
  fixture.rows = ["OpenAI Codex", "› 试一下", "", "▸ Worked for 1m", "", reply].map(textRow);
  fixture.rows.push(...Array.from({length:64}, () => []), cursorRow(), textRow("  ← for agents"));
  await connect(page, fixture);
  await open(page);
  const tg = page.locator(".codex-toggle.native").first();
  assert.equal(await tg.getAttribute("aria-expanded"), "false");
  assert.equal(await page.locator("#wrap").getAttribute("aria-pressed"), "true");
  assert(await page.locator("#screen").evaluate(s => s.scrollHeight === s.clientHeight));
  await pullScreen(page);
  await tg.tap();
  assert.equal(fixture.writes.length, 0);
  await page.tap("#confirm-arm");
  await page.waitForSelector("#text");
  await shot(page, "codex-compact");
  const input = async (click, action) => {
    const before = fixture.writes.length, sent = fixture.arrival("input");
    await Promise.all([sent, click()]);
    await page.waitForSelector("#send:enabled");
    assert.equal(fixture.writes.length, before + 1);
    const packet = fixture.writes.at(-1);
    assert.equal(packet.alternate, true);
    assert.deepEqual(packet.input, {kind:"codex", action});
  };
  await input(() => tg.tap(), {name:"toggle", row:3, id});
  assert.equal(await tg.isDisabled(), true);
  fixture.rows[3] = textRow("▾ Worked for 1m");
  fixture.rows[4] = textRow("    ▸ 3 tool calls · 查看结果");
  fixture.codex = {mouse:true, toggles:[{row:3, id:next}, {row:4, id:"ab".repeat(8)}]};
  fixture.revision++;
  await page.waitForSelector('.codex-toggle.native[aria-expanded=true]:enabled');
  assert.equal(await page.locator(".codex-toggle.native").count(), 2);
  await page.tap("#codex");
  assert(await page.locator("#codex-prompt").isDisabled());
  assert(await page.locator('[data-action="slash"]').isDisabled());
  await page.tap("#close");
  await page.tap("#wrap");
  assert.equal(await page.innerText("#wrap"), "原始排版");
  assert.equal(await page.locator("#rows > div").count(), fixture.rows.length);
  const noScroll = fixture.writes.length;
  await pullScreen(page, "right");
  assert.equal(fixture.writes.length, noScroll);
  const swipe = fixture.arrival("input");
  await Promise.all([swipe, pullScreen(page)]);
  const scroll = fixture.writes.at(-1).input;
  assert.equal(scroll.kind, "codex");
  assert.equal(scroll.action.name, "scroll");
  assert(scroll.action.lines < 0 && scroll.action.lines >= -16);
  fixture.rows[3] = textRow("EARLIER");
  fixture.rows[4] = [];
  fixture.codex = {mouse:true, latest:true};
  fixture.revision++;
  await page.waitForSelector("#bottom.remote-latest:enabled");
  await input(() => page.tap("#bottom"), {name:"latest"});
  fixture.codex = {mouse:true, prompt:true};
  fixture.rows[3] = textRow("LATER");
  fixture.revision++;
  await page.waitForFunction(() => document.getElementById("rows").innerText.includes("LATER"));
  for (const name of ["transcript", "inspect", "find", "warnings", "slash", "mention"]) {
    await page.tap("#codex");
    await input(() => page.tap('[data-action="' + name + '"]'), {name});
  }
  const text = "先检查\n\t改动 1 和 é 👨‍💻";
  await page.tap("#codex");
  await page.tap("#codex-prompt");
  await page.fill("#draft-text", text);
  await shot(page, "codex-multiline");
  await input(() => page.tap("#sheet-body button.primary"), {name:"paste", text, submit:true});
  await page.fill("#text", "草稿");
  await page.locator("#text").evaluate((node, text) => {
    node.setSelectionRange(2, 2);
    node.dispatchEvent(new InputEvent("beforeinput", {inputType:"insertFromPaste", data:text, cancelable:true}));
  }, text);
  assert.equal(await page.inputValue("#draft-text"), "草稿" + text);
  await input(() => page.getByText("仅粘贴", {exact:true}).tap(), {name:"paste", text:"草稿"+text, submit:false});
  const writes = fixture.writes.length;
  fixture.codex = undefined;
  fixture.rows = [textRow("▸ Worked for 1m"), textRow("• Ran nope"), cursorRow()];
  fixture.revision++;
  await page.waitForSelector("#codex", {state:"hidden"});
  await pullScreen(page);
  assert.equal(await page.locator(".codex-toggle").count(), 0);
  assert(await page.locator("#text").isHidden());
  assert.equal(fixture.writes.length, writes);
  assert.equal(fixture.history.length, 0);
  console.log("ok  live Codex nested disclosures, bounded raw touch scroll, native keys, literal multiline, app exit");
}

async function codexWrappedSwipe(page, fixture) {
  fixture.screenBound = fixture.alternate = true;
  fixture.codex = {mouse:true, prompt:true};
  const row = i => textRow("行" + String(i).padStart(3, "0") + " abcdefgh/".repeat(10));
  fixture.cols = 112;
  fixture.rows = Array.from({length:44}, (_, i) => row(100 + i));
  fixture.rows.push([], cursorRow(), textRow("  ← for agents"));
  await connect(page, fixture);
  await open(page);
  await arm(page);
  assert.equal(await page.innerText("#wrap"), "自动换行");
  // The keyboard strip shrinks the grid. Wait for ResizeObserver to put
  // the cursor back on screen before moving to the opposite edge.
  await page.waitForFunction(() => {
    const area = document.getElementById("screen").getBoundingClientRect();
    const cursor = document.querySelector("#rows .cursor").getBoundingClientRect();
    return cursor.top >= area.top && cursor.bottom <= area.bottom;
  });
  const visible = () => page.evaluate(() => {
    const area = document.getElementById("screen").getBoundingClientRect();
    return [...document.querySelectorAll("#rows > div")].filter(line => {
      const rect = line.getBoundingClientRect();
      return line.textContent.startsWith("行") && rect.top >= area.top - 1 && rect.bottom <= area.bottom + 1;
    }).map(line => line.textContent);
  });
  let start = 100;
  for (const older of [true, false]) {
    await page.locator("#screen").evaluate((s, older) => { s.scrollTop = older ? 0 : s.scrollHeight; }, older);
    const before = await visible();
    assert(before.length > 1 && before.length < 16);
    assert(before.includes(row(older ? start : start + 43)[0][0]), "gesture starts at the grid edge");
    const sent = fixture.arrival("input"), count = fixture.writes.length;
    await Promise.all([sent, pullScreen(page, older ? "older" : "newer")]);
    await page.waitForSelector("#send:enabled");
    assert.equal(fixture.writes.length, count + 1);
    const {action} = fixture.writes.at(-1).input;
    assert.equal(action.name, "scroll");
    const steps = action.lines * (older ? -1 : 1);
    assert(steps > 0 && steps < before.length, "keep wrapped output visible between swipes");
    start += action.lines;
    fixture.rows.splice(0, 44, ...Array.from({length:44}, (_, i) => row(start + i)));
    fixture.revision++;
    await page.waitForFunction(value => document.querySelector("#rows > div").textContent === value,
      fixture.rows[0][0][0]);
    const after = await visible();
    assert(after.some(text => before.includes(text)));
    assert(after.some(text => !before.includes(text)));
  }
  // A single gesture crosses the local edge, then the desktop replaces
  // short rows with much taller ones. Include sticky desktop decorations.
  const short = i => textRow("行" + (200 + i));
  fixture.codex = {mouse:true, latest:true};
  for (const older of [true, false]) {
    fixture.rows = Array.from({length:44}, (_, i) => short(i));
    fixture.rows.push(textRow("↓ Back to bottom · esc"), textRow("─".repeat(90)),
      cursorRow(), textRow("─".repeat(90)), textRow("enter/esc latest · ? for shortcuts"));
    fixture.revision++;
    await page.waitForFunction(() => document.querySelector("#rows > div").textContent === "行200");
    await page.locator("#screen").evaluate((s, older) => {
      s.scrollTop = older ? 130 : s.scrollHeight - s.clientHeight - 130;
    }, older);
    const before = await visible(), sent = fixture.arrival("input");
    await Promise.all([sent, pullScreen(page, older ? "older" : "newer")]);
    await page.waitForSelector("#send:enabled");
    const {action} = fixture.writes.at(-1).input;
    const steps = action.lines * (older ? -1 : 1);
    assert(steps > 0 && steps <= 16);
    fixture.rows.splice(0, 44, ...Array.from({length:44}, (_, i) => {
      const n = i + action.lines;
      return n < 0 || n >= 44 ? row(200 + n) : short(n);
    }));
    fixture.revision++;
    await page.waitForFunction(() => document.querySelector("#rows > div").textContent !== "行200");
    const after = await visible();
    assert(after.some(text => before.includes(text)), "mixed-height frames retain reading overlap");
    assert(after.some(text => !before.includes(text)), "swiping reveals additional output");
  }
  assert.equal(fixture.writes.length, 4);
  assert.equal(fixture.history.length, 0);
  console.log("ok  wrapped Codex edge swipes overlap both ways, one wheel request per gesture");
}

async function codexReadingSpot(page, fixture) {
  fixture.screenBound = fixture.alternate = true;
  fixture.codex = {mouse:true, prompt:true};
  fixture.cols = 124;
  fixture.rows = Array.from({length:84}, (_, i) =>
    textRow("行" + String(100 + i) + " 测试 /path/".repeat(i % 3 === 0 ? 2 : 9)));
  fixture.rows.push(cursorRow());
  await connect(page, fixture);
  await open(page);
  await page.evaluate(() => {
    const s = document.getElementById("screen"), line = document.getElementById("rows").children[31];
    s.scrollTop += line.getBoundingClientRect().top - s.getBoundingClientRect().top + 8;
  });
  await page.waitForSelector("#bottom");
  const check = async () => {
    await page.waitForFunction(() => {
      const area = document.getElementById("screen").getBoundingClientRect();
      const line = document.getElementById("rows").children[31].getBoundingClientRect();
      return line.top <= area.top + 1 && line.bottom > area.top + 2;
    }, null, {timeout:2000});
  };
  await check();
  await page.tap("#wrap");
  assert.equal(await page.innerText("#wrap"), "原始排版");
  await check();
  await page.tap("#settings");
  await page.getByText("A+", {exact:true}).tap();
  await page.tap("#close");
  await check();
  await page.tap("#wrap");
  await check();
  await page.setViewportSize({width:852, height:393});
  await check();
  await page.setViewportSize({width:393, height:852});
  await check();
  await page.tap("#bottom");
  await page.waitForSelector("#bottom", {state:"hidden"});
  assert.equal(fixture.writes.length, 0);
  assert.equal(fixture.history.length, 0);
  console.log("ok  reading position across reflow, text size and rotation in a live pane, no writes");
}

async function codexPromptRows(page, fixture) {
  fixture.screenBound = true;
  fixture.codex = {mouse:false, prompt:true};
  fixture.first = 0;
  const shaded = text => [[text, -1, 237, 0]];
  fixture.rows = ["› 解释这段输出", "  ", "  • Ran cargo test", "  └ 示例", "  "].map(shaded);
  fixture.rows.push([], textRow("• Ran cargo check"), textRow("  └ 真正的操作"), [],
    ...["~~~", "› 代码示例", "• Ran example", "~~~"].map(textRow), cursorRow());
  const original = fixture.rows.flat().map(r => r[0]).join("");
  await connect(page, fixture);
  await open(page);
  assert.equal(await page.locator(".codex-part").count(), 2);
  assert.equal(await page.locator(".codex-gap").count(), 1);
  assert.equal(await page.locator(".codex-toggle.local").count(), 1);
  assert.match(await page.innerText("#rows"), /• Ran cargo test[\s\S]+示例/);
  assert.doesNotMatch(await page.innerText("#rows"), /真正的操作/);
  assert.match(await page.innerText("#rows"), /Ran example/);
  assert.equal(await page.textContent("#rows"), original);
  await page.tap("#wrap");
  assert.equal(await page.textContent("#rows"), original);
  await page.tap(".codex-toggle.local");
  assert.match(await page.innerText("#rows"), /真正的操作/);
  assert.equal(fixture.writes.length, 0);
  console.log("ok  multiline prompt examples stay visible and distinct from real inline activities");
}

async function codexInline(page, fixture) {
  fixture.screenBound = true;
  fixture.codex = {mouse:false, prompt:true};
  fixture.first = 0;
  fixture.rows = ["› 帮我检查项目", "", "• Ran cargo test", "  └ output A", "",
    "• 已读取 README.md", "  └ output B", "", "• 已核对，结果正常。", "~~~",
    "• Ran fenced", "~~~", "• Ran into a problem", "• Read this first", "• 是否允许？"].map(textRow);
  fixture.rows.push(cursorRow());
  await connect(page, fixture);
  await open(page);
  const local = page.locator(".codex-toggle.local");
  assert.equal(await local.count(), 1);
  assert.match(await local.getAttribute("aria-label"), /命令 1 · 读取 1/);
  const body = page.locator("#rows");
  assert.doesNotMatch(await body.innerText(), /output [AB]/);
  assert.match(await body.innerText(), /已核对[\s\S]+Ran fenced[\s\S]+Ran into[\s\S]+Read this first[\s\S]+是否允许/);
  await local.tap();
  assert.match(await body.innerText(), /output A[\s\S]+output B/);
  await page.evaluate(() => {window.group = document.querySelector(".codex-toggle.local");});
  fixture.rows[8] = textRow("• 继续验证");
  fixture.revision++;
  await page.waitForFunction(() => document.getElementById("rows").innerText.includes("继续验证"));
  assert(await page.evaluate(() => window.group.isConnected));
  assert.equal(await local.getAttribute("aria-expanded"), "true");
  await shot(page, "codex-inline");
  await local.tap();
  await page.tap("#find");
  await page.fill("#find-query", "output B");
  await page.waitForSelector("#rows mark");
  assert.equal(await body.locator("mark").innerText(), "output B");
  await page.tap("#find-close");
  await page.waitForSelector(".codex-toggle.local");
  await page.tap("#codex");
  await page.getByText("展开全部原文", {exact:true}).tap();
  assert.equal(await local.count(), 0);
  assert.match(await body.innerText(), /output A[\s\S]+output B/);
  assert.equal(fixture.writes.length, 0);
  console.log("ok  local inline groups retain the selected expansion and raw search without PTY input");
}

async function codexActivityRefresh(page, fixture) {
  fixture.screenBound = fixture.alternate = true;
  fixture.rows = ["OpenAI Codex", "▸ Worked for 1m", "› 继续", "", "• 更新中"].map(textRow);
  fixture.rows.push(cursorRow());
  const old = {row:1, id:"ab".repeat(8)}, group = {row:3, id:"cd".repeat(8)};
  fixture.codex = {mouse:true, prompt:true, toggles:[old]};
  await connect(page, fixture);
  await open(page);
  await arm(page);
  const toggle = page.locator(".codex-toggle.native");
  await page.waitForSelector(".codex-toggle.native:enabled");
  // Step one read at a time through the short-lived tool heading and
  // its replacement by a summary. No tap on either can be replayed.
  let release;
  async function next() {
    const resume = release, held = fixture.arrival("held-frame");
    fixture.holdFrame = new Promise(done => { release = done; });
    resume?.();
    await held;
  }
  await next();
  try {
    fixture.rows[3] = textRow("▸ 3 tool calls · Called codex.list_mcp_resources");
    fixture.codex.toggles = [old, {row:3, id:"ef".repeat(8)}];
    fixture.revision++;
    await next();
    assert.equal(await toggle.count(), 2);
    assert(await toggle.first().isEnabled());
    assert(await toggle.last().isDisabled(), "a live tool heading must settle before a tap");
    assert.equal(await toggle.last().getAttribute("aria-busy"), "true");
    await toggle.last().evaluate(button => button.click());
    fixture.rows[3] = textRow("▸ Worked for <1s");
    fixture.codex.toggles = [old, group];
    fixture.revision++;
    await next();
    assert(await toggle.first().isEnabled());
    assert(await toggle.last().isDisabled());
    await toggle.last().evaluate(button => button.click());
    // A redraw elsewhere is sufficient confirmation. An unrelated
    // spinner must not keep the same activity disabled indefinitely.
    fixture.rows[4] = textRow("• 回复完成");
    fixture.revision++;
    await next();
    assert(await toggle.last().isEnabled());
    assert.equal(await toggle.last().getAttribute("aria-busy"), null);
    assert.equal(fixture.writes.length, 0);
    fixture.invalidInput = true;
    await Promise.all([fixture.arrival("input"), toggle.last().tap()]);
    await page.waitForSelector("#warning:visible");
    assert.match(await page.innerText("#warning"), /分组/);
    assert(await page.isHidden("#text"));
    assert.deepEqual(fixture.writes.map(packet => packet.input),
      [{kind:"codex", action:{name:"toggle", ...group}}]);
  } finally {
    fixture.holdFrame = null;
    release();
  }
  await page.waitForSelector("#arm:enabled");
  assert.equal(fixture.writes.length, 1);
  console.log("ok  moving Codex activities wait for confirmation, keep other groups live, never replay a tap");
}

async function codexMenuRefresh(page, fixture) {
  fixture.screenBound = true;
  fixture.codex = {mouse:false};
  fixture.first = 0;
  fixture.rows = [textRow("• 处理完成"), textRow("  ← for agents")];
  await connect(page, fixture);
  await open(page);
  await arm(page);
  await page.tap("#codex");
  const slash = page.locator('[data-action="slash"]');
  const mention = page.locator('[data-action="mention"]');
  const multi = page.locator("#codex-prompt");
  const sameMenu = await slash.elementHandle();
  async function composer(prompt) {
    fixture.rows = [textRow("• 处理完成"), prompt ? cursorRow() : textRow("  ← for agents")];
    fixture.codex = {mouse:false, prompt};
    fixture.revision++;
    await page.waitForSelector(prompt ? '#text[placeholder="向 Codex 提问"]' :
      '#text[placeholder="输入文字或点 Esc 返回"]');
    assert(await sameMenu.evaluate(node => node.isConnected && node.closest("dialog").open),
      "a Codex redraw must not dismiss or rebuild the menu");
    for (const control of [slash, mention, multi]) assert.equal(await control.isEnabled(), prompt);
  }
  assert(await slash.isDisabled());
  await composer(true);
  await composer(false);
  await composer(true);
  let release;
  fixture.once("busy-frame", () => { fixture.holdFrame = new Promise(done => { release = done; }); });
  fixture.busyFrames = true;
  await page.waitForSelector("#send:disabled");
  for (const control of [slash, mention, multi, page.locator('[data-action="escape"]')])
    assert(await control.isDisabled());
  fixture.busyFrames = false;
  fixture.holdFrame = null;
  release();
  await page.waitForSelector("#send:enabled");
  assert(await slash.isEnabled());
  assert.equal(fixture.writes.length, 0);
  await Promise.all([fixture.arrival("input"), slash.tap()]);
  await page.waitForSelector("#send:enabled");
  assert.deepEqual(fixture.writes.map(packet => packet.input), [{kind:"codex", action:{name:"slash"}}]);
  await page.fill("#text", "草稿");
  await page.tap("#codex");
  assert(await slash.isDisabled() && await mention.isDisabled() && await multi.isEnabled());
  await page.tap("#close");
  await page.tap("#lock");
  await page.tap("#codex");
  assert.equal(await slash.count(), 0);
  fixture.codex = undefined;
  fixture.revision++;
  await page.waitForSelector("#codex", {state:"hidden"});
  assert(await page.isHidden("#sheet"));
  assert.equal(fixture.writes.length, 1);
  console.log("ok  Codex menu follows composer redraws, preserves draft, pauses busy keys, closes on app exit");
}

async function codexRedraw(page, fixture) {
  fixture.screenBound = true;
  fixture.codex = {mouse:false, prompt:true};
  fixture.first = 0;
  fixture.rows = [textRow("• Ran build"), textRow("  └ done"), cursorRow()];
  await connect(page, fixture);
  await open(page);
  await arm(page);
  await page.fill("#text", "草稿");
  let release;
  fixture.once("busy-frame", () => { fixture.holdFrame = new Promise(done => { release = done; }); });
  fixture.busyFrames = true;
  await page.waitForSelector("#send:disabled");
  assert.equal(await page.inputValue("#text"), "草稿");
  fixture.holdFrame = null;
  release();
  await page.waitForSelector("#retry-frame:visible");
  assert.match(await page.innerText("#toast"), /繁忙，输入已锁定/);
  fixture.busyFrames = false;
  fixture.revision++;
  await page.waitForSelector("#arm:enabled");
  assert.equal(await page.inputValue("#text"), "");
  await page.tap(".codex-toggle.local");
  assert.match(await page.innerText("#rows"), /done/);
  assert(await page.isHidden("#text"));
  assert.equal(fixture.writes.length, 0);
  console.log("ok  busy Codex pauses writes and explains the lock, recovered inline groups stay read-only");
}

async function narrowCodex(page, fixture) {
  fixture.screenBound = true;
  fixture.codex = {mouse:false};
  fixture.first = 0;
  fixture.cols = 17;
  const pad = [[" ".repeat(17), 7, 8, 0]];
  fixture.rows = [pad, textRow("› 试一下"), pad, textRow("• Called"),
    textRow("  └ codex.list_mc"), textRow("        p_resourc"), textRow("        es({})"),
    textRow('    {"data": []}'), textRow("• 完成"), pad, pad];
  await connect(page, fixture);
  await open(page);
  const header = page.locator(".codex-toggle.local");
  assert.match(await header.getAttribute("aria-label"), /工具 1　codex\.list_mcp_resources$/);
  const height = () => page.locator(".codex-pad").first().evaluate(n => n.getBoundingClientRect().height);
  assert(await height() < 7);
  await header.tap();
  assert.deepEqual(await page.locator("#rows > div").allTextContents(), fixture.rows.map(r => r[0][0]));
  await page.tap("#wrap");
  assert(await height() > 15);
  await arm(page);
  await page.tap("#codex");
  assert(await page.locator("#codex-prompt").isDisabled());
  await page.tap("#close");
  assert.equal(fixture.writes.length, 0);
  console.log("ok  narrow Codex title, untouched source, padding and no multi-line input without a cursor");
}

async function phoneChords(page, fixture) {
  fixture.screenBound = true;
  fixture.workspace = {chords:fixture.panes.filter(p => p.writable).map(p => p.id)};
  await connect(page, fixture);
  await open(page);
  await arm(page);
  await page.fill("#text", "保留这份草稿");
  await shot(page, "chords-entry");
  const entry = await page.locator("#chord-open").boundingBox();
  const mod = name => page.locator('[data-mod="' + name + '"]');
  const group = name => page.locator('#chord-pages [data-page="' + name + '"]');
  const key = name => page.locator('[data-chord="' + name + '"]');
  const pressed = locator => locator.getAttribute("aria-pressed").then(v => v === "true");
  const ready = () => page.waitForSelector('#controls[aria-busy=false] #chord-keys button:enabled');
  const send = async (name, flags) => {
    const sent = fixture.arrival("input"), count = fixture.writes.length;
    await key(name).tap();
    await sent;
    await ready();
    assert.equal(fixture.writes.length, count + 1);
    const packet = fixture.writes.at(-1);
    assert.deepEqual(packet.input, {kind:"chord", key:name, shift:false, ctrl:false, alt:false, ...flags});
    assert.equal(packet.alternate, !!fixture.alternate);
    assert.equal(packet.generation, fixture.generation);
    assert.equal(packet.pane, fixture.reads.at(-1).pane);
  };
  await page.tap("#chord-open");
  await ready();
  assert.equal(await page.evaluate(r =>
    document.elementFromPoint(r.x + r.width / 2, r.y + r.height / 2)?.closest("button")?.id, entry),
  "chord-close", "a double tap on the opener cannot send a terminal key");
  assert(await page.isHidden("#composer"));
  assert(await page.isHidden("#shortcuts"));
  const hold = page.locator("#chord-hold");
  assert(await hold.isDisabled());
  await mod("shift").tap();
  assert(await pressed(mod("shift")));
  assert.equal(fixture.writes.length, 0);
  await shot(page, "chords-shift");
  await send("left", {shift:true});
  assert(!await pressed(mod("shift")));
  await send("left");
  const cdp = await page.context().newCDPSession(page);
  const center = async (item, id) => {
    const r = await item.boundingBox();
    return {x:r.x + r.width / 2, y:r.y + r.height / 2, id};
  };
  const touch = (type, ...touchPoints) => cdp.send("Input.dispatchTouchEvent", {type, touchPoints});
  const finger = await center(mod("shift"), 1), arrow = await center(key("left"), 2);
  const before = fixture.writes.length;
  await touch("touchStart", finger);
  assert(await pressed(mod("shift")));
  await touch("touchStart", finger, arrow);
  await touch("touchCancel");
  assert(!await pressed(mod("shift")));
  assert.equal(fixture.writes.length, before);
  await touch("touchStart", finger);
  await touch("touchStart", finger, arrow);
  const simultaneous = fixture.arrival("input");
  await touch("touchEnd");
  await simultaneous;
  await ready();
  assert(!await pressed(mod("shift")));
  assert.equal(fixture.writes.length, before + 1);
  assert.deepEqual(fixture.writes.at(-1).input, {kind:"chord", key:"left", shift:true, ctrl:false, alt:false});
  await cdp.detach();
  await mod("shift").focus();
  const physical = fixture.arrival("input");
  await page.keyboard.press("Control+Shift+ArrowLeft");
  await physical;
  await ready();
  assert.deepEqual(fixture.writes.at(-1).input, {kind:"chord", key:"left", shift:true, ctrl:true, alt:false});
  await mod("ctrl").tap();
  await mod("shift").tap();
  await hold.tap();
  await shot(page, "chords-hold");
  for (const k of ["right", "right", "home"]) await send(k, {shift:true, ctrl:true});
  assert(await pressed(hold));
  await mod("alt").tap();
  await send("page_down", {ctrl:true, shift:true, alt:true});
  await hold.tap();
  assert(!await pressed(mod("ctrl")));
  assert(!await pressed(mod("shift")));
  assert(!await pressed(mod("alt")));
  await group("letters").tap();
  await mod("alt").tap();
  await shot(page, "chords-letters");
  await send("b", {alt:true});
  await mod("ctrl").tap();
  await send("p", {ctrl:true});
  await mod("shift").tap();
  await group("symbols").tap();
  assert.equal(await key("2").textContent(), "@");
  await shot(page, "chords-symbols");
  await send("2", {shift:true});
  assert.equal(await key("2").textContent(), "2");
  await group("functions").tap();
  await mod("shift").tap();
  await send("f12", {shift:true});
  for (const [width, height] of [[320,568], [360,640], [393,852], [812,375], [740,320], [1280,720]]) {
    await page.setViewportSize({width, height});
    await page.waitForFunction(h => document.getElementById("workspace").clientHeight === h, height);
    for (const name of ["letters", "symbols", "functions", "nav"]) {
      await group(name).tap();
      const {hidden, small, screen} = await page.evaluate(() => {
        const pad = document.getElementById("chord-pad");
        const hidden = [], small = [];
        for (const node of pad.querySelectorAll("button")) {
          const r = node.getBoundingClientRect();
          if (r.x < 0 || r.right > innerWidth + 1 || r.y < 0 || r.bottom > innerHeight + 1)
            hidden.push(node.textContent);
          if (r.width < 43 || r.height < 43) small.push(node.textContent);
        }
        return {hidden, small, screen:document.getElementById("screen").clientHeight};
      });
      assert.deepEqual(hidden, [], name + " offscreen at " + width + "x" + height);
      assert.deepEqual(small, [], name + " touch target at " + width + "x" + height);
      assert(screen > 64, "keep live output visible " + width + "x" + height + " " + screen);
    }
    await shot(page, "chords-" + width);
  }
  await page.setViewportSize({width:393, height:852});
  await mod("shift").tap();
  await hold.tap();
  await page.tap("#chord-close");
  assert.equal(await page.inputValue("#text"), "保留这份草稿");
  await page.tap("#more");
  await page.tap(".combine");
  assert(!await pressed(mod("shift")));
  assert(!await pressed(hold));
  await mod("shift").tap();
  await page.goBack();
  await page.waitForSelector("#chord-open");
  assert.equal(await page.inputValue("#text"), "保留这份草稿");
  await page.tap("#chord-open");
  assert(!await pressed(mod("shift")));
  await mod("shift").tap();
  await hold.tap();
  let release;
  fixture.holdWrite = new Promise(resolve => { release = resolve; });
  const start = fixture.writes.length;
  const arrival = fixture.arrival("input");
  await key("left").tap();
  await arrival;
  assert(await key("left").isDisabled());
  await key("left").evaluate(node => node.click());
  await page.waitForFunction(() => document.getElementById("chord-hint").textContent.includes("回执"));
  release();
  await ready();
  assert.equal(fixture.writes.length, start + 1);
  await page.tap("#lock");
  await arm(page);
  await page.tap("#chord-open");
  assert(!await pressed(mod("shift")));
  await mod("ctrl").tap();
  await hold.tap();
  fixture.alternate = true;
  fixture.revision++;
  await page.waitForSelector("#chord-pad", {state:"hidden"});
  await page.tap("#chord-open");
  assert(!await pressed(mod("ctrl")));
  await send("end");
  await mod("alt").tap();
  await hold.tap();
  fixture.dropReply = true;
  await key("left").tap();
  await page.waitForSelector("#warning");
  assert(await page.isHidden("#chord-pad"));
  await arm(page);
  await page.tap("#chord-open");
  assert(!await pressed(mod("alt")));
  await mod("shift").tap();
  await hold.tap();
  fixture.workspace = {};
  fixture.catalog++;
  await page.waitForSelector("#chord-pad", {state:"hidden", timeout:8000});
  assert(await page.isHidden("#chord-open"));
  await page.tap("#more");
  assert(await page.isVisible(".chord-legacy"));
  await page.tap("#close");
  fixture.workspace = {windows:["frost"], tabs:[panes[0].id]};
  fixture.catalog++;
  await page.waitForSelector("#chord-open", {timeout:8000});
  await page.fill("#text", "不要丢失草稿");
  await page.tap("#chord-open");
  await page.tap(".chord-legacy .combine");
  assert.equal(await page.inputValue("#text"), "不要丢失草稿");
  assert(await page.isHidden("#open-confirm"));
  await page.fill("#text", "");
  await page.tap("#chord-open");
  await shot(page, "chords-legacy");
  await page.tap(".chord-legacy .combine");
  assert.equal(await page.innerText("#open-confirm"), "打开 Frost 窗口");
  assert.equal(fixture.opens.length, 0);
  assert.equal(fixture.writes.length, start + 3);
  console.log("ok  one-shot, stacked, latched and screen-bound chords, drafts, touch sizes and legacy fallback");
}

async function fullScreenKeys(page, fixture) {
  fixture.screenBound = true;
  fixture.alternate = true;
  fixture.rows = logs(0, 24);
  await connect(page, fixture);
  await open(page);
  assert(await page.isHidden("#pin-keys"));
  await arm(page);
  await page.waitForSelector("#pin-keys:enabled");
  await shot(page, "fullscreen");
  for (const [width, height] of [[320, 408], [360, 318], [812, 182], [393, 852]]) {
    await page.setViewportSize({width, height});
    await page.waitForFunction(h => document.getElementById("workspace").clientHeight === h, height);
    const old = await page.locator("#pin-keys").boundingBox();
    const enter = await page.locator("#enter-key").boundingBox();
    await page.tap("#pin-keys");
    const keys = await page.evaluate(old => {
      const area = document.getElementById("keys").getBoundingClientRect();
      const visible = [], overlap = [];
      for (const key of document.querySelectorAll("#shortcuts [data-key]")) {
        const r = key.getBoundingClientRect();
        const right = key.id === "enter-key" ? r.right : Math.min(r.right, area.right);
        if (right >= r.right - 1 && r.left >= area.left - 1) visible.push(key.dataset.key);
        if (right > old.x && r.left < old.x + old.width &&
            r.bottom > old.y && r.top < old.y + old.height) overlap.push(key.dataset.key);
      }
      return {visible, overlap};
    }, old);
    assert.deepEqual(keys.overlap, [], "a fast second tap must not land on a terminal key");
    assert(keys.visible.includes("page_up") && keys.visible.includes("page_down"));
    assert(Math.abs((await page.locator("#enter-key").boundingBox()).y - enter.y) <= 2);
    assert.equal(await page.innerText("#pin-keys"), "恢复常用键");
    if (width !== 393) await page.tap("#pin-keys");
  }
  await shot(page, "page-keys");
  assert.equal(fixture.writes.length, 0);
  for (const key of ["page_up", "page_down"]) {
    await page.tap('#keys [data-key="' + key + '"]');
    await page.waitForSelector("#send:enabled");
  }
  // An editor can exit while the first key is waiting on the wire. The
  // same generation and view are insufficient to keep draining the queue.
  let release;
  fixture.holdWrite = new Promise(done => { release = done; });
  const held = fixture.arrival("input");
  await page.evaluate(() => {
    const key = name => document.querySelector('#keys [data-key="' + name + '"]').click();
    key("page_up");
    key("page_down");
    key("page_up");
  });
  await held;
  assert.equal(await page.innerText("#key-state"), "待发 2");
  fixture.alternate = false;
  fixture.revision++;
  await page.waitForSelector("#pin-keys", {state:"hidden"});
  assert.match(await page.textContent("#toast"), /未发出的按键已取消/);
  assert(await page.isDisabled('#keys [data-key="page_down"]'));
  fixture.holdWrite = null;
  release();
  await page.waitForSelector("#send:enabled");
  await page.fill("#text", "确认后发送");
  await page.tap("#send");
  await page.waitForSelector("#send:enabled");
  assert.deepEqual(fixture.writes.map(w => [w.alternate, w.input.key || w.input.text]), [
    [true, "page_up"], [true, "page_down"], [true, "page_up"], [false, "确认后发送"],
  ]);
  console.log("ok  pinned page keys stay reachable, surface changes cancel pending keys");
}

async function pausedShare(page, fixture) {
  await connect(page, fixture);
  await open(page);
  await arm(page);
  let finish;
  fixture.holdWrite = new Promise(done => { finish = done; });
  const held = fixture.arrival("input");
  await page.fill("#text", "仅发一次");
  await page.tap("#send");
  await held;
  await page.fill("#text", "暂停时清除");
  fixture.paused = true;
  await page.waitForSelector("#retry");
  assert.match(await page.textContent("#intro"), /共享已暂停.*有输入尚未确认/);
  assert.equal(await page.inputValue("#text"), "");
  assert.equal(await page.textContent("#rows"), "");
  assert.equal(await page.locator(".session").count(), 0);
  await shot(page, "share-paused");
  fixture.holdWrite = null;
  finish();
  await page.waitForTimeout(380);
  assert(await page.isVisible("#retry"));
  assert.equal(fixture.writes.length, 1);
  fixture.paused = false;
  await page.tap("#retry");
  await page.waitForSelector(".session");
  await open(page);
  assert(await page.isHidden("#controls"));
  assert.equal(await page.inputValue("#text"), "");
  assert.equal(fixture.writes.length, 1);
  assert.equal(fixture.pairs.length, 2);
  assert.equal(fixture.pairs[1].invitation, undefined);
  console.log("ok  a paused share clears rows and drafts, warns on a pending receipt and reconnects read-only");
}

async function heldPageKeys(page, fixture) {
  // The direct fixture emulates an older gateway without screen checks.
  const capable = !!fixture.mount;
  fixture.screenBound = capable || undefined;
  fixture.alternate = true;
  fixture.rows = logs(5000, 7);
  let follows = true;
  fixture.on("input", () => {
    if (follows) fixture.rows = logs(5000 + ++fixture.revision, fixture.rows.length);
  });
  await connect(page, fixture);
  await open(page);
  await page.tap("#settings");
  assert.match(await page.textContent("#sheet"), /放大终端窗口/);
  if (capable) await shot(page, "small-tui");
  await page.tap("#close");
  if (capable) {
    // The operator enlarges the computer window before turning pages.
    fixture.rows = logs(5000, 24);
    fixture.revision++;
    await page.waitForFunction(() => document.getElementById("rows").textContent.includes("005023"));
  }
  await arm(page);
  await page.tap("#pin-keys");
  const cdp = await page.context().newCDPSession(page);
  const key = name => '#keys [data-key="page_' + name + '"]';
  const touch = (type, ...touchPoints) => cdp.send("Input.dispatchTouchEvent", {type, touchPoints});
  async function press(name = "up") {
    const box = await page.locator(key(name)).boundingBox();
    const point = {x:Math.round(box.x + box.width / 2), y:Math.round(box.y + box.height / 2), id:3};
    await touch("touchStart", point);
    return point;
  }
  async function release(count) {
    await touch("touchEnd");
    await page.waitForTimeout(340);
    assert.equal(fixture.writes.length, count);
  }
  if (!capable) {
    await press();
    await page.waitForTimeout(1020);
    assert.equal(fixture.writes.length, 0);
    await release(1);
    assert.equal(fixture.writes[0].alternate, undefined);
    console.log("ok  old gateway retains one ordinary touch click");
    return;
  }
  assert.match(await page.textContent("#toast"), /长按.*8 页/);
  await shot(page, "page-tip");
  const up = await press();
  await touch("touchMove", {...up, x:up.x - 12});
  await page.waitForTimeout(650);
  await release(0);
  // Magnifying the visual viewport alone can move the key off screen
  // without a second touch or a layout resize.
  await press();
  await cdp.send("Emulation.setPageScaleFactor", {pageScaleFactor:1.55});
  await page.waitForFunction(() => visualViewport.scale > 1.5);
  await page.waitForTimeout(650);
  await release(0);
  await cdp.send("Emulation.setPageScaleFactor", {pageScaleFactor:1});
  await page.waitForFunction(() => visualViewport.scale === 1);
  // Some touch hosts also press a mouse button under the first finger.
  // A second finger must not turn its release into another key press.
  const mixedPress = async () => {
    const point = await press();
    await page.mouse.move(point.x, point.y);
    await page.mouse.down();
    return point;
  };
  const mixedRelease = async (point, count) => {
    await touch("touchStart", point, {...point, id:4, y:point.y - 140});
    await touch("touchEnd");
    await page.mouse.up();
    await page.waitForTimeout(340);
    assert.equal(fixture.writes.length, count);
  };
  await mixedRelease(await mixedPress(), 0);
  const heldPoint = await mixedPress();
  for (let n = 1; n <= 8; n++) {
    if (fixture.writes.length < n) await fixture.arrival("input");
    assert.equal(fixture.writes.length, n);
    if (n === 1) await shot(page, "page-hold");
  }
  await page.waitForTimeout(500);
  await mixedRelease(heldPoint, 8);
  assert(fixture.writes.every((w, i) => w.alternate && w.seq === i + 1 && w.input.key === "page_up"));

  // An independent mouse can still click another control. It cancels
  // the existing touch without turning the subsequent lift into a key.
  await press("down");
  await page.waitForTimeout(90);
  const mode = await page.locator("#submit-mode").boundingBox();
  await page.mouse.click(mode.x + mode.width / 2, mode.y + mode.height / 2);
  await page.waitForTimeout(620);
  await release(8);
  assert.equal(await page.getAttribute("#submit-mode", "aria-pressed"), "false");
  await page.click("#text");
  assert.equal(await page.evaluate(() => document.activeElement.id), "text");

  // No pulse before acknowledgement, no delayed pulse on lifting.
  let finish;
  fixture.holdWrite = new Promise(done => { finish = done; });
  const held = fixture.arrival("input");
  await press("down");
  await held;
  await release(9);
  fixture.holdWrite = null;
  finish();
  await page.waitForSelector("#send:enabled");
  await page.waitForTimeout(360);
  assert.equal(fixture.writes.length, 9);
  // A release can be retargeted to a different button after the toolbar
  // disappears. Keep the read after this receipt pending while switching.
  const reading = fixture.arrival("held-frame");
  fixture.once("input", () => { fixture.holdFrame = new Promise(done => { finish = done; }); });
  await press("down");
  await reading;
  await page.waitForSelector("#send:enabled");
  await page.evaluate(() => document.getElementById("pin-keys").click());
  await release(10);
  fixture.holdFrame = null;
  finish();
  await page.tap("#pin-keys");
  follows = false;
  await press();
  await page.waitForTimeout(1220);
  await release(11);
  follows = true;
  fixture.dropReply = true;
  await press();
  await page.waitForSelector("#controls", {state:"hidden"});
  await release(12);
  assert.match(await page.textContent("#warning"), /请先核对画面/);
  assert.deepEqual(fixture.writes.slice(8).map(w => w.input.key), ["page_down","page_down","page_up","page_up"]);
  console.log("ok  page holds stop at 8, movement, release, replaced keys, stalled screen and missing receipt");
}

async function draftSurface(page, fixture) {
  await connect(page, fixture);
  await open(page);
  async function switchScreen(alternate) {
    fixture.alternate = alternate;
    fixture.revision++;
    await page.waitForFunction(a =>
      document.getElementById("dimensions").textContent.includes("TUI") === a, alternate);
  }
  async function checkLocked() {
    assert(await page.isHidden("#controls"));
    assert.equal(await page.inputValue("#text"), "");
    assert.match(await page.textContent("#warning"), /草稿已清空.*输入已锁定/);
    await arm(page);
    assert.equal(await page.inputValue("#text"), "");
    assert(await page.isHidden("#warning"));
    assert.equal(fixture.writes.length, 0);
  }
  await arm(page);
  await page.fill("#text", "主屏草稿");
  await switchScreen(true);
  await shot(page, "draft-switched");
  await checkLocked();
  await page.tap("#more");
  await page.tap("#sheet .sheet-actions button:last-child");
  await page.fill("#draft-text", "全屏应用里尚未确认的长草稿");
  await page.evaluate(() => { window.oldDraft = document.getElementById("draft-text"); });
  await switchScreen(false);
  assert(await page.evaluate(() => !oldDraft.isConnected && !oldDraft.value));
  await checkLocked();
  const cdp = await page.context().newCDPSession(page);
  await cdp.send("Input.imeSetComposition", {text:"选词", selectionStart:2, selectionEnd:2});
  await switchScreen(true);
  await cdp.detach();
  await checkLocked();
  // A deliberate command opening or leaving a full-screen editor without a
  // pending draft keeps the ordinary input flow.
  await switchScreen(false);
  assert(await page.isVisible("#controls"));
  await page.fill("#text", "回看之前的草稿");
  await page.tap("#history");
  await page.waitForSelector("#terminal.reviewing");
  fixture.alternate = true;
  fixture.revision++;
  await page.tap("#bottom");
  await page.waitForSelector('#live[data-state="ok"]');
  await checkLocked();
  console.log("ok  a draft or IME candidate cannot cross primary/alternate screen boundaries");
}

async function landscapeWarning(page) {
  // A soft keyboard can still occupy most of the viewport when the
  // terminal switches to read-only. Keep the actual output or explanation
  // visible, and the warning separate from every action.
  const cdp = await page.context().newCDPSession(page);
  const original = page.viewportSize();
  await page.setViewportSize({width:812, height:182});
  await cdp.send("Emulation.setSafeAreaInsetsOverride", {insets:{left:59, right:59, bottom:21}});
  for (const size of [16, 24]) {
    const valid = await page.evaluate(async size => {
      document.documentElement.style.fontSize = size + "px";
      await new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
      const el = id => document.getElementById(id);
      const box = id => el(id).getBoundingClientRect();
      const viewport = box("console-wrap"), warning = box("warning"), actions = box("review");
      const content = el("waiting").hidden ? el("rows").lastElementChild.getBoundingClientRect() : box("wait-text");
      return content.top >= viewport.top - 1 && content.bottom <= viewport.bottom + 1 &&
        warning.left >= 58 && warning.right <= actions.left + 1 && actions.right <= 754 &&
        actions.bottom <= innerHeight + 1 && el("warning").scrollHeight <= el("warning").clientHeight + 1;
    }, size);
    assert(valid, "read-only feedback and current line at " + size + "px");
  }
  await page.evaluate(() => { document.documentElement.style.fontSize = ""; });
  await cdp.send("Emulation.setSafeAreaInsetsOverride", {insets:{left:0, right:0, bottom:0}});
  await cdp.detach();
  await page.setViewportSize(original);
}

async function rejectedScreen(page, fixture) {
  fixture.screenBound = true;
  await connect(page, fixture);
  await open(page);
  await page.tap("#settings");
  await page.getByRole("button", {name:/本次备注/}).tap();
  await page.fill("#note-text", "工作窗口");
  await page.getByRole("button", {name:"保存", exact:true}).tap();
  async function reject(change) {
    await arm(page);
    const before = fixture.reads.at(-1), attempts = fixture.writes.length;
    fixture.rejectInput = change;
    await page.fill("#text", "未送达");
    await page.tap("#enter-key");
    await page.waitForSelector("#controls", {state:"hidden"});
    assert.equal(fixture.writes.length, attempts + 1);
    assert.equal(await page.inputValue("#text"), "");
    assert.match(await page.textContent("#warning"), /输入未发送/);
    return before.view;
  }
  const view = await reject(() => {
    fixture.alternate = true;
    fixture.revision++;
  });
  await page.waitForSelector("#arm:enabled", {timeout:1800});
  assert.equal(fixture.reads.at(-1).view, view + 1);
  assert.equal(fixture.reads.find(r => r.view > view).known, "");
  assert.equal(fixture.writes.length, 1);
  assert(await page.isHidden("#controls"));
  assert.equal(await page.textContent("#pane-title .pane-note"), "工作窗口");
  await shot(page, "rejected-screen");
  await landscapeWarning(page);
  const interrupted = await reject(() => { fixture.failList = true; });
  await page.waitForFunction(() => document.getElementById("live").textContent === "正在重连");
  assert.equal(fixture.reads.at(-1).view, interrupted);
  assert.equal(await page.textContent("#rows"), "");
  assert(await page.isHidden("#arm"));
  fixture.failList = false;
  await page.evaluate(() => {
    window.dispatchEvent(new PageTransitionEvent("pagehide", {persisted:true}));
    window.dispatchEvent(new PageTransitionEvent("pageshow", {persisted:true}));
  });
  await page.waitForSelector("#arm:enabled");
  assert.equal(fixture.reads.at(-1).view, interrupted + 1);
  assert(await page.isHidden("#controls"));
  // A renewed catalog must still identify the same PID. Even if it
  // does, never render a replacement generation as the original PTY.
  for (const change of ["pid", "generation", "gone", "missing"]) {
    const old = await reject(() => {
      if (change === "pid") fixture.panes[0].pid++;
      if (change === "generation") fixture.generation++;
      if (change === "gone") fixture.gone = true;
      if (change === "missing") fixture.panes.shift();
      fixture.catalog++;
    });
    await page.waitForFunction(() => document.getElementById("live").textContent === "请重新选择");
    assert.equal(await page.locator('.session[aria-current="true"],.pane-note').count(), 0);
    if (change === "pid") await landscapeWarning(page);
    assert.equal(fixture.reads.at(-1).view, old + (["generation", "gone"].includes(change) ? 1 : 0));
    const count = fixture.reads.length;
    await page.evaluate(() => {
      window.dispatchEvent(new PageTransitionEvent("pagehide", {persisted:true}));
      window.dispatchEvent(new PageTransitionEvent("pageshow", {persisted:true}));
      window.dispatchEvent(new Event("online"));
    });
    await page.waitForTimeout(100);
    assert.equal(fixture.reads.length, count);
    assert.match(await page.textContent("#wait-text"), /重新选择/);
    assert.equal(await page.textContent("#rows"), "");
    assert(await page.isHidden("#arm"));
    if (change !== "missing") {
      if (change === "pid") await page.setViewportSize({width:1024, height:760});
      else await page.tap("#back");
      await open(page);
      if (change === "pid") await page.setViewportSize({width:393, height:852});
    }
  }
  assert.equal(fixture.writes.length, 6);
  console.log("ok  an explicit rejected screen refreshes once, never adopts a different PTY");
}

async function replacementDuringWrite(page, fixture) {
  fixture.screenBound = true;
  await page.setViewportSize({width:1024, height:760});
  await connect(page, fixture);
  for (const change of ["pid", "generation", "missing"]) {
    await open(page);
    await arm(page);
    const before = fixture.reads.at(-1), attempts = fixture.writes.length;
    let release;
    fixture.holdWrite = new Promise(resolve => { release = resolve; });
    const sent = fixture.arrival("input");
    await page.evaluate(() => {
      for (const key of ["up", "right"]) document.querySelector('#keys [data-key="' + key + '"]').click();
    });
    await sent;
    if (change === "generation") {
      fixture.generation++;
      fixture.revision++;
      fixture.dropReply = true;
    } else {
      if (change === "pid") {
        fixture.panes[0].pid++;
        fixture.rejectInput = () => {};
      } else fixture.panes.shift();
      fixture.catalog++;
      await page.tap("#refresh");
    }
    // The catalog or a newer frame can arrive before an earlier key's
    // acknowledgment. Keep the replacement unselected for every outcome.
    await page.waitForFunction(() => document.getElementById("live").textContent === "请重新选择");
    fixture.holdWrite = null;
    release();
    await page.waitForSelector('#controls[aria-busy="false"]', {state:"attached"});
    await page.waitForTimeout(100);
    assert.equal(await page.textContent("#live"), "请重新选择");
    assert.equal(await page.textContent("#rows"), "");
    assert(await page.isHidden("#arm"));
    assert.equal(await page.inputValue("#text"), "");
    assert.equal(await page.locator('.session[aria-current="true"]').count(), 0);
    assert.equal(fixture.reads.at(-1).view, before.view);
    assert.equal(fixture.writes.length, attempts + 1);
    if (change === "generation") assert.match(await page.textContent("#warning"), /可能已执行/);
    if (change === "pid") assert.match(await page.textContent("#warning"), /输入未发送/);
  }
  console.log("ok  late, lost and rejected receipts keep a replacement terminal unselected");
}

async function firstHistoryPull(page, fixture) {
  // A small desktop split fits in the phone viewport. When older rows
  // arrive, the last frame still needs to overlap the first history page.
  fixture.rows = logs(fixture.first, 13);
  await connect(page, fixture);
  await open(page);
  for (const mode of ["fast", "delayed", "button"]) {
    if (mode === "delayed") await page.tap("#wrap");
    await arm(page);
    const screen = page.locator("#screen");
    assert(await screen.evaluate(s => s.clientHeight === s.scrollHeight));
    const pending = fixture.arrival("history");
    let resume;
    if (mode === "delayed") fixture.holdHistory = new Promise(resolve => { resume = resolve; });
    try {
      if (mode === "button") await page.tap("#history");
      else await pullScreen(page);
      await pending;
    } finally {
      fixture.holdHistory = null;
      resume?.();
    }
    await page.waitForFunction(() => document.getElementById("rows").childElementCount === 109);
    await page.waitForFunction(() => document.getElementById("screen").scrollTop > 0);
    const visible = await screen.evaluate(s => {
      const area = s.getBoundingClientRect();
      return Array.from(s.querySelectorAll("#rows > div")).filter(line => {
        const rect = line.getBoundingClientRect();
        return rect.top >= area.top - 1 && rect.bottom <= area.bottom + 1;
      }).map(line => line.innerText.slice(3, 9));
    });
    assert(visible.includes("004607") && visible.includes("004608"),
      mode + " first history boundary skipped, visible " + visible[0] + "–" + visible.at(-1));
    assert(await page.isHidden("#text"));
    await page.tap("#bottom");
    await page.waitForSelector('#live[data-state="ok"]');
  }
  assert.equal(fixture.history.length, 3);
  assert.equal(fixture.writes.length, 0);
  console.log("ok  short live pane and first history page overlap on quick, delayed and explicit reads");
}

async function shortHistory(page, fixture) {
  fixture.pageRows = 3;
  fixture.rows = logs(fixture.first, 3);
  await connect(page, fixture);
  await open(page);
  for (const count of [6, 9]) {
    await pullScreen(page);
    await page.waitForFunction(n => document.getElementById("rows").childElementCount === n, count);
    assert(await page.locator("#screen").evaluate(s => s.scrollHeight === s.clientHeight));
  }
  assert.equal(fixture.history.length, 2);
  assert.equal(fixture.writes.length, 0);
  console.log("ok  repeated pull on history shorter than one phone screen");
}

async function edges(page, fixture) {
  fixture.rows = logs(fixture.first, 4);
  await connect(page, fixture);
  await open(page);
  fixture.busy = true;
  await pullScreen(page);
  await page.waitForSelector('#older[data-error="true"]');
  assert.equal(await page.isDisabled("#older"), false);
  assert.deepEqual(fixture.history, Array(3).fill(fixture.history[0]));
  fixture.busy = false;
  fixture.defer = 2;
  await page.tap("#older");
  await page.waitForFunction(() => document.getElementById("rows").childElementCount > 96);
  assert.deepEqual(fixture.history, Array(6).fill(fixture.history[0]));
  assert(await page.locator("#screen").evaluate(s => s.scrollHeight - s.scrollTop > s.clientHeight));
  fixture.expired = true;
  await page.locator("#screen").evaluate(s => s.scrollTop = 0);
  await page.waitForSelector('#older[data-error="true"]:disabled');
  assert.match(await page.innerText("#older"), /失效/);
  await page.tap("#bottom");
  await page.waitForSelector('#live[data-state="ok"]');
  fixture.expired = false;
  fixture.busy = true;
  const before = fixture.history.length, delayed = fixture.arrival("history");
  await page.tap("#history");
  await delayed;
  await page.evaluate(() => document.getElementById("bottom").click());
  await page.waitForSelector('#live[data-state="ok"]');
  await page.waitForTimeout(300);
  assert.equal(fixture.history.length, before + 1);
  fixture.busy = false;
  let release;
  fixture.holdHistory = new Promise(resolve => { release = resolve; });
  const pending = fixture.arrival("history");
  await page.tap("#history");
  await pending;
  await page.tap("#back");
  await page.locator(".session").nth(1).tap();
  await page.waitForSelector('#live[data-state="ok"]');
  release();
  fixture.holdHistory = null;
  assert.equal(await page.innerText("#pane-title"), "Anvil #1");
  assert.equal(await page.locator("#rows > div").count(), 4);
  await arm(page);
  await page.fill("#text", "草稿");
  await page.tap("#submit-mode");
  await page.tap("#history");
  await page.waitForSelector("#terminal.reviewing");
  assert.equal(await page.isVisible("#controls"), false);
  assert.equal(await page.inputValue("#text"), "");
  await page.tap("#bottom");
  await page.tap("#history:enabled");
  await page.tap("#bottom");
  await page.tap("#find:enabled");
  await page.tap("#find-close");
  await arm(page);
  assert.equal(await page.inputValue("#text"), "草稿");
  assert.equal(await page.innerText("#submit-mode"), "仅文字");
  await page.tap("#history");
  fixture.generation++;
  await page.tap("#bottom");
  await arm(page);
  assert.equal(await page.inputValue("#text"), "");
  assert.equal(await page.innerText("#submit-mode"), "附回车");
  assert.equal(fixture.writes.length, 0);
  console.log("ok  short screen pull, busy, retired cursor, late response, locked same-PTY draft");
}

async function landscapeConsole(page, fixture) {
  fixture.screenBound = fixture.alternate = true;
  fixture.codex = {mouse:true, prompt:true};
  fixture.rows = [...logs(1, 25), cursorRow()];
  await connect(page, fixture);
  await open(page);
  await arm(page);
  await page.tap("#wrap");
  const draft = "核对每一行的中文和表情 👩‍💻";
  await page.fill("#text", draft);
  for (const [width, height] of [[806, 390], [780, 360], [926, 428], [844, 212]]) {
    await page.setViewportSize({width, height});
    await page.waitForFunction(h => document.getElementById("workspace").clientHeight === h, height);
    let baseline;
    for (const pinned of [false, true]) {
      if (pinned) await page.tap("#pin-keys");
      const data = await page.evaluate(() => {
        const rect = id => document.getElementById(id).getBoundingClientRect();
        const keys = document.getElementById("keys"), box = rect("keys");
        const visible = [...keys.children].filter(button => {
          const r = button.getBoundingClientRect();
          return r.width >= 44 && r.left >= box.left - 1 && r.right <= box.right + 1 &&
            r.top >= box.top - 1 && r.bottom <= box.bottom + 1 &&
            document.elementFromPoint(r.x + r.width / 2, r.y + r.height / 2)?.closest("button") === button;
        });
        return {screen:rect("screen").height, text:rect("text").width,
          overlap:rect("more").right > rect("composer").left,
          row:Math.abs(rect("more").top - rect("text").top), visible:visible.map(b => b.dataset.key)};
      });
      const location = width + "x" + height + " " + JSON.stringify(data);
      assert(!data.overlap && data.row < 7 && data.text >= 150, location);
      assert.deepEqual(data.visible, pinned ?
        ["home","up","end","page_up","left","down","right","page_down"] :
        ["escape","tab","ctrl_c","up","down","left","right","backspace"], location);
      if (height === 390) assert(data.screen >= 245, location);
      if (!pinned) baseline = data.screen;
      else assert.equal(data.screen, baseline, "pinning must not move terminal content");
      if (width === 806) await shot(page, pinned ? "landscape-pages" : "landscape-prompt");
    }
    await page.tap("#pin-keys");
  }
  // With the notch and home indicator, the usable pane can be narrower
  // than the viewport. Keep the wide composer on its own row in that case.
  await page.setViewportSize({width:852, height:393});
  await page.evaluate(() => {
    const root = document.getElementById("workspace");
    for (const name of ["--left", "--right"]) root.style.setProperty(name, "55px");
  });
  await page.waitForFunction(() => document.getElementById("terminal").clientWidth === 742 &&
    document.getElementById("workspace").clientHeight === 393);
  const text = await page.locator("#text").boundingBox(), keys = await page.locator("#keys").boundingBox();
  assert(text.width > 500 && text.y >= keys.y + keys.height);
  await page.evaluate(() => {
    const root = document.getElementById("workspace");
    for (const name of ["--left", "--right"]) root.style.removeProperty(name);
  });
  await page.setViewportSize({width:390, height:844});
  await page.waitForFunction(() => document.getElementById("workspace").clientHeight === 844);
  assert.equal(await page.inputValue("#text"), draft);
  assert.equal(await page.innerText("#wrap"), "原始排版");
  assert.equal(fixture.writes.length, 0);
  console.log("ok  landscape Codex row, eight visible controls, safe insets and preserved draft");
}

async function layout(page, fixture) {
  await connect(page, fixture);
  await open(page);
  await arm(page);
  await page.fill("#text", "检查屏幕布局");
  for (const [width, height] of [[393, 852], [320, 408], [360, 320], [375, 220], [852, 393], [812, 182]]) {
    await page.setViewportSize({width, height});
    await page.waitForFunction(height => document.getElementById("workspace").clientHeight === height, height);
    const bad = await page.evaluate(({width, height}) =>
      ["screen", "text", "submit-mode", "send", "enter-key", "more", "keys", "pane-top"]
        .map(id => [id, document.getElementById(id).getBoundingClientRect()])
        .filter(([, r]) => r.height < 30 || r.width < 40 ||
               r.left < 0 || r.right > width + 1 || r.top < 0 || r.bottom > height + 1),
    {width, height});
    assert.deepEqual(bad, [], width + "x" + height + " " + JSON.stringify(bad));
    if (width <= 429) {
      const key = width < 360 ? "up" : "down";
      const visible = await page.locator('#keys [data-key="' + key + '"]').evaluate(
        key => key.getBoundingClientRect().right <= key.parentElement.getBoundingClientRect().right + 1);
      assert(visible, "clipped " + key + " at " + width);
    }
    await shot(page, "keyboard-" + width + "x" + height);
  }
  await page.setViewportSize({width:393, height:680});
  await page.evaluate(() => {
    // On iOS the page can retain its original size while the keyboard
    // raises and offsets only the visual viewport.
    Object.defineProperties(visualViewport, {
      height:{value:250, configurable:true}, offsetTop:{value:100, configurable:true},
    });
    visualViewport.dispatchEvent(new Event("resize"));
  });
  const keyboard = await page.locator("#composer").boundingBox();
  assert(keyboard.y >= 100 && keyboard.y + keyboard.height <= 350);
  assert((await page.locator("#screen").boundingBox()).height >= 50);
  await page.tap("#more");
  await page.waitForSelector("#sheet[open]");
  await page.waitForFunction(() => getComputedStyle(document.getElementById("sheet")).transform === "none");
  const sheet = await page.locator("#sheet").boundingBox();
  assert(sheet.y >= 100 && sheet.y + sheet.height <= 351);
  await page.tap("#close");
  await page.evaluate(() => {
    delete visualViewport.height;
    delete visualViewport.offsetTop;
    visualViewport.dispatchEvent(new Event("resize"));
  });
  await page.dispatchEvent("#text", "compositionstart");
  await page.evaluate(() => {
    document.getElementById("composer").requestSubmit();
    document.getElementById("enter-key").click();
  });
  assert.equal(fixture.writes.length, 0);
  await page.dispatchEvent("#text", "compositionend");
  await page.tap("#submit-mode");
  assert.equal(await page.innerText("#submit-mode"), "仅文字");
  await page.tap("#send:enabled");
  await page.tap("#enter-key:enabled");
  await page.waitForSelector("#send:enabled");
  assert.deepEqual(fixture.writes.map(w => w.input), [
    {kind:"text", text:"检查屏幕布局", submit:false}, {kind:"key", key:"enter"},
  ]);
  await page.tap("#lock");
  await page.evaluate(() => {
    const field = document.getElementById("text");
    field.value = "候选字";
    field.dispatchEvent(new Event("compositionend"));
    field.dispatchEvent(new Event("input"));
  });
  await arm(page);
  assert.equal(await page.inputValue("#text"), "");
  console.log("ok  compact & landscape keyboard, IME, separate text and Enter");
}

async function safeArea(page, fixture) {
  await connect(page, fixture);
  await open(page);
  await arm(page);
  await page.fill("#text", "草稿 👩🏽‍💻 ".repeat(20));
  const cdp = await page.context().newCDPSession(page);
  for (const mode of ["draft", "copy"]) {
    if (mode === "copy") {
      await page.tap("#lock");
      await page.tap("#history");
    }
    await page.tap(mode === "draft" ? "#edit-draft" : "#copy-lines");
    await page.waitForSelector("#sheet[open] .sheet-text");
    await page.waitForFunction(() => getComputedStyle(document.getElementById("sheet")).transform === "none");
    for (const [width, height, top, bottom, side, scale] of [
      [393, 395, 59, 34, 0, 1], [812, 182, 0, 21, 44, 1],
      [320, 408, 32, 14, 0, 2], [393, 852, 59, 34, 0, 2], [393, 852, 59, 34, 0, 1],
    ]) {
      await page.setViewportSize({width, height});
      await cdp.send("Emulation.setSafeAreaInsetsOverride", {insets:{top, bottom, left:side, right:side}});
      await cdp.send("Emulation.setPageScaleFactor", {pageScaleFactor:scale});
      await page.waitForFunction(({scale, top}) => Math.abs(visualViewport.scale - scale) < .02 &&
        parseInt(getComputedStyle(document.documentElement).getPropertyValue("--top")) === top &&
        parseInt(document.getElementById("sheet").style.getPropertyValue("--vh")) === Math.floor(visualViewport.height),
      {scale, top});
      const bad = await page.evaluate(({top, bottom, side, scale, mode}) => {
        const v = visualViewport, left = Math.max(side, v.offsetLeft), start = Math.max(top, v.offsetTop);
        const right = Math.min(innerWidth - side, v.offsetLeft + v.width);
        const end = Math.min(innerHeight - bottom, v.offsetTop + v.height);
        const check = [".sheet-text", ".sheet-actions .primary", ".sheet-actions button"];
        if (document.getElementById("close").getClientRects().length) check.push("#close");
        if (scale === 1) check.push(...(mode === "draft" ?
          ["#text", "#enter-key", "#send", "#more"] : ["#wrap", "#copy-lines"]));
        return check.filter(selector => {
          const r = document.querySelector(selector).getBoundingClientRect();
          return r.width < 36 || r.height < 30 || r.left < left - 1 || r.right > right + 1 ||
            r.top < start - 1 || r.bottom > end + 1;
        });
      }, {top, bottom, side, scale, mode});
      assert.deepEqual(bad, [], mode + " " + width + "x" + height + " @" + scale + " " + bad);
    }
    await page.tap("#close");
  }
  await cdp.detach();
  assert.equal(fixture.writes.length, 0);
  console.log("ok  editor and copy actions avoid cutouts, home indicator and keyboard at 1x and 2x");
}

async function draftEditor(page, fixture) {
  await connect(page, fixture);
  await open(page);
  await arm(page);
  await page.tap("#submit-mode");
  await page.tap("#more");
  await page.getByRole("button", {name:"展开草稿"}).tap();
  const input = page.locator("#draft-text"), take = page.locator(".sheet-actions .primary");
  await input.focus();
  const cdp = await page.context().newCDPSession(page);
  await cdp.send("Input.imeSetComposition", {text:"zhong", selectionStart:5, selectionEnd:5});
  assert(await take.isDisabled());
  await cdp.send("Input.insertText", {text:"中文🙂"});
  assert.equal(await input.inputValue(), "中文🙂");
  assert.equal(await page.innerText("#draft-bytes"), "10 / 4000 B");
  assert(await take.isEnabled());
  await cdp.detach();
  await page.keyboard.press("Enter");
  assert(await take.isDisabled());
  assert.match(await page.innerText("#draft-hint"), /换行/);
  const exact = "中".repeat(1332) + "🙂";
  await input.fill(exact);
  assert.equal(await page.innerText("#draft-bytes"), "4000 / 4000 B");
  assert(await take.isEnabled());
  await page.keyboard.insertText("字");
  assert(await take.isDisabled());
  assert.match(await page.innerText("#draft-hint"), /3 字节/);
  const message = "请看看今天的测试日志 👩🏽‍💻 把失败的项目按终端整理，并列出每次失败时的屏幕尺寸、网络状态和复现步骤。";
  await input.fill(message);
  assert.equal(await page.innerText("#draft-bytes"), Buffer.byteLength(message) + " / 4000 B");
  await page.evaluate(() => {
    document.getElementById("composer").requestSubmit();
    document.getElementById("enter-key").click();
  });
  for (const [width, height] of [[393, 852], [320, 406], [375, 320], [812, 182]]) {
    await page.setViewportSize({width, height});
    await page.waitForFunction(h => document.getElementById("workspace").clientHeight === h, height);
    for (const area of [await input.boundingBox(), await take.boundingBox()]) {
      assert(area.height >= 40 && area.y >= 0 && area.y + area.height <= height + 1,
        width + "x" + height + " " + JSON.stringify(area));
    }
    await shot(page, "draft-" + width + "x" + height);
  }
  await page.setViewportSize({width:393, height:680});
  await take.tap();
  assert.equal(await page.inputValue("#text"), message);
  assert.equal(await page.innerText("#submit-mode"), "仅文字");
  await page.tap("#edit-draft");
  await input.fill("取消改动");
  await page.keyboard.press("Escape");
  await input.waitFor({state:"detached"});
  assert.equal(await page.inputValue("#text"), message);
  assert.equal(fixture.writes.length, 0);
  await page.tap("#send:enabled");
  await page.waitForSelector("#send:enabled");
  assert.deepEqual(fixture.writes.map(w => w.input), [{kind:"text", text:message, submit:false}]);
  for (const action of ["pagehide", "offline", "generation", "back"]) {
    await page.fill("#text", "草稿");
    await page.tap("#edit-draft");
    await input.fill("未发送的临时文字");
    const handle = await input.elementHandle();
    if (action === "generation") {
      fixture.generation++;
      fixture.revision++;
    } else if (action === "back") await page.evaluate(() => history.back());
    else await page.evaluate(name => window.dispatchEvent(new Event(name)), action);
    await input.waitFor({state:"detached"});
    assert.equal(await handle.evaluate(node => node.value), "");
    await handle.dispose();
    if (action === "back") {
      assert.equal(await page.inputValue("#text"), "草稿");
      await page.tap("#back");
      await page.waitForSelector("#terminal", {state:"hidden"});
    }
    assert.equal(await page.inputValue("#text"), "");
    if (action === "pagehide") await page.evaluate(() =>
      window.dispatchEvent(new PageTransitionEvent("pageshow", {persisted:true})));
    if (action === "offline") await page.evaluate(() => window.dispatchEvent(new Event("online")));
    if (action === "back") await page.locator(".session").nth(1).tap();
    await arm(page);
    assert.equal(await page.inputValue("#text"), "");
  }
  assert.equal(fixture.writes.length, 1);
  console.log("ok  temporary editor, IME candidate, emoji bytes, no submission, lock and view cleanup");
}

async function singleLineInput(page, fixture) {
  await connect(page, fixture);
  await open(page);
  await arm(page);
  const cdp = await page.context().newCDPSession(page);
  const original = "保留原文", field = page.locator("#text");
  await field.fill(original);
  for (const composing of [false, true]) {
    for (const text of ["甲\n乙", "甲\r\n乙", "甲\t乙", "甲\u2028乙", "甲\u2066乙"]) {
      await field.evaluate(input => input.setSelectionRange(2, 4));
      if (composing) {
        await cdp.send("Input.imeSetComposition", {text, selectionStart:text.length, selectionEnd:text.length});
      }
      await cdp.send("Input.insertText", {text});
      assert.equal(await field.inputValue(), original);
      assert.deepEqual(await field.evaluate(input => [input.selectionStart, input.selectionEnd]), [2,4]);
      assert.match(await page.textContent("#toast"), /分行输入/);
    }
  }
  const rejected = await field.evaluate(input => {
    const data = new DataTransfer();
    data.setData("text/plain", "甲\n乙");
    const paste = new ClipboardEvent("paste", {cancelable:true, clipboardData:data});
    const drop = new DragEvent("drop", {cancelable:true, dataTransfer:data});
    return [!input.dispatchEvent(paste), !input.dispatchEvent(drop)];
  });
  assert.deepEqual(rejected, [true, true]);
  // Some keyboards issue a submit in the same event turn as an IME commit
  // without a hardware Enter. Only a later deliberate action should send.
  await field.evaluate(input => {
    input.addEventListener("compositionend", () => {
      input.form.requestSubmit();
      input.form.requestSubmit(document.getElementById("send"));
    }, {once:true});
  });
  const text = "中文👩🏽‍💻";
  await cdp.send("Input.imeSetComposition", {text:"zhong",selectionStart:5,selectionEnd:5});
  await cdp.send("Input.insertText", {text});
  assert.equal(await field.inputValue(), "保留" + text);
  assert.equal(fixture.writes.length, 0);
  await page.tap("#send:enabled");
  await page.waitForSelector("#send:enabled");
  assert.deepEqual(fixture.writes.map(w => w.input), [{kind:"text", text:"保留" + text, submit:true}]);
  await field.fill("离开即清空");
  await cdp.send("Input.imeSetComposition", {text:"甲\n乙",selectionStart:3,selectionEnd:3});
  await page.evaluate(() => window.dispatchEvent(new PageTransitionEvent("pagehide", {persisted:true})));
  await page.evaluate(() => window.dispatchEvent(new PageTransitionEvent("pageshow", {persisted:true})));
  await arm(page);
  assert.equal(await field.inputValue(), "");
  assert.equal(fixture.writes.length, 1);
  await cdp.detach();
  console.log("ok  direct keyboard, composition, paste and drop cannot silently flatten a multiline command");
}

async function submitBoundary(page, fixture) {
  await connect(page, fixture);
  await open(page);
  await arm(page);
  const cdp = await page.context().newCDPSession(page);
  await cdp.send("Input.imeSetComposition", {text:"zhong", selectionStart:5, selectionEnd:5});
  await page.keyboard.press("Enter");
  await cdp.send("Input.insertText", {text:"中文🙂"});
  await page.keyboard.press("Enter");
  await cdp.detach();
  await page.waitForTimeout(140);
  assert.equal(fixture.writes.length, 0);
  assert.equal(await page.inputValue("#text"), "中文🙂");
  await page.keyboard.press("Enter");
  await page.waitForSelector("#send:enabled");
  await page.fill("#text", "双击");
  await page.locator("#send").dblclick({delay:80});
  await page.waitForSelector("#send:enabled");
  await page.fill("#text", "双触");
  await page.tap("#send:enabled");
  await page.tap("#send:enabled");
  assert.match(await page.innerText("#toast"), /回车/);
  assert.deepEqual(fixture.writes.map(w => w.input), ["中文🙂", "双击", "双触"].map(text =>
    ({kind:"text", text, submit:true})));
  await page.focus("#text");
  await page.keyboard.press("Enter");
  await page.tap("#enter-key:enabled");
  await page.tap('#keys [data-key="ctrl_c"]:enabled');
  await page.tap('#keys [data-key="ctrl_c"]:enabled');
  await page.waitForSelector("#send:enabled");
  assert.deepEqual(fixture.writes.slice(3).map(w => w.input.key), ["enter", "enter", "ctrl_c", "ctrl_c"]);
  assert(fixture.writes.every(w => !("alternate" in w)), "legacy gateway packet shape");
  console.log("ok  IME Enter boundary, double click/tap after a fast receipt and explicit repeated keys");
}

async function bursts(page, fixture) {
  await connect(page, fixture);
  await open(page);
  await arm(page);
  const queue = async (keys) => {
    let release;
    fixture.holdWrite = new Promise(resolve => { release = resolve; });
    const pending = fixture.arrival("input");
    await page.evaluate(keys => {
      for (const key of keys) document.querySelector('#shortcuts [data-key="' + key + '"]').click();
    }, keys);
    await pending;
    return () => { fixture.holdWrite = null; release(); };
  };
  let release = await queue(["up", "down", "left", "right", "up", "ctrl_c", "enter"]);
  assert.equal(fixture.writes.length, 1);
  assert.equal(await page.innerText("#key-state"), "待发 3");
  release();
  await page.waitForSelector("#send:enabled");
  assert.deepEqual(fixture.writes.map(w => w.input.key), ["up", "down", "left", "right"]);
  assert.deepEqual(fixture.writes.map(w => w.seq), [1,2,3,4]);
  release = await queue(["enter", "up", "ctrl_c"]);
  release();
  await page.waitForSelector("#send:enabled");
  assert.equal(fixture.writes.length, 5);
  release = await queue(["up", "right"]);
  await page.tap("#lock");
  release();
  await arm(page);
  assert.equal(fixture.writes.length, 6);
  release = await queue(["down", "right"]);
  fixture.dropReply = true;
  release();
  await page.waitForSelector("#warning");
  assert.match(await page.innerText("#warning"), /可能已执行/);
  await arm(page);
  assert.equal(fixture.writes.length, 7);
  release = await queue(["down", "up"]);
  await page.evaluate(() => {
    window.dispatchEvent(new Event("pagehide"));
    window.dispatchEvent(new PageTransitionEvent("pageshow", {persisted:true}));
  });
  release();
  await arm(page);
  assert.equal(fixture.writes.length, 8);
  release = await queue(["up", "left"]);
  await page.waitForTimeout(1100);
  release();
  await page.waitForSelector("#send:enabled");
  assert.equal(fixture.writes.length, 9);
  release = await queue(["ctrl_c", "right", "up", "enter"]);
  release();
  await page.waitForSelector("#send:enabled");
  assert.equal(fixture.writes.length, 10);
  assert.equal(fixture.writes.at(-1).input.key, "ctrl_c");
  release = await queue(["up", "down", "left"]);
  fixture.revision++;
  fixture.generation++;
  await page.waitForSelector("#controls", {state:"hidden"});
  release();
  await arm(page);
  assert.equal(fixture.writes.length, 11);
  release = await queue(["up", "down", "left"]);
  await pullScreen(page);
  await page.waitForSelector("#bottom");
  await page.waitForFunction(() => document.getElementById("key-state").textContent === "等待回执");
  assert.equal(await page.getAttribute("#controls", "aria-busy"), "true");
  assert.equal(fixture.history.length, 0);
  release();
  await page.waitForSelector("#terminal.reviewing");
  assert.equal(await page.isVisible("#controls"), false);
  assert.equal(fixture.writes.length, 12);
  assert.equal(fixture.writes.at(-1).input.key, "up");
  console.log("ok  bounded movement, no queued controls, lock, lost receipt, background, stale taps");
}

async function localNetwork(page, fixture) {
  const url = origin + fixture.mount + "/connect#pair=" + ticket;
  await page.addInitScript(() => Object.defineProperty(navigator, "onLine", {value:false}));
  fixture.failChallenge = true;
  fixture.lostProof = true;
  await page.goto(url);
  await page.waitForSelector("#retry");
  await page.waitForTimeout(680);
  assert.equal(fixture.challenges, 2);
  assert.equal(fixture.pairs.length, 1);
  assert.match(await page.textContent("#intro"), /检查手机网络和电脑端共享/);
  fixture.lostProof = false;
  fixture.denyChallenge = true;
  await page.tap("#retry");
  await page.waitForSelector("#retry");
  await page.waitForTimeout(680);
  assert.equal(fixture.challenges, 3);
  assert.equal(fixture.pairs.length, 1);
  fixture.denyChallenge = false;
  fixture.failChallenge = true;
  await page.tap("#retry");
  await page.waitForSelector(".session");
  assert.equal(fixture.challenges, 5);
  assert.equal(fixture.pairs.length, 2);
  assert.equal(fixture.writes.length, 0);
  console.log("ok  LAN without internet retries a failed challenge once, never a proof or denied request");
}

async function pairingErrors(page, fixture) {
  const url = origin + fixture.mount + "/connect#pair=" + ticket;
  fixture.invalidChallenge = true;
  await page.goto(url);
  await page.waitForSelector("#retry");
  assert.match(await page.innerText("#intro"), /核对/);
  assert.equal(page.url(), url.split("#")[0]);
  fixture.invalidChallenge = false;
  await page.evaluate(() => Object.defineProperty(window, "indexedDB", {value:null}));
  await page.goto(url);
  await page.waitForFunction(() => document.getElementById("intro").textContent.includes("存储"));
  assert.equal(page.url(), url.split("#")[0]);
  assert.equal(await page.isVisible("#pin"), false);
  assert.equal(fixture.pairs.length, 0);
  console.log("ok  incompatible challenge and unavailable browser storage do not submit a proof");
}

async function backgroundPair(page, fixture) {
  let release;
  fixture.holdPair = new Promise(resolve => { release = resolve; });
  const entered = fixture.arrival("pair");
  await page.goto(origin + fixture.mount + "/connect#pair=" + ticket);
  await entered;
  await page.evaluate(() => {
    Object.defineProperty(document, "hidden", {value:true, configurable:true});
    document.dispatchEvent(new Event("visibilitychange"));
  });
  release();
  await page.waitForSelector("#workspace:not([hidden])", {state:"attached"});
  assert.equal(await page.isVisible("#workspace"), false);
  assert.equal(fixture.lists, 0);
  await page.evaluate(() => {
    delete document.hidden;
    document.dispatchEvent(new Event("visibilitychange"));
    window.dispatchEvent(new PageTransitionEvent("pageshow", {persisted:true}));
  });
  await page.waitForSelector(".session");
  assert.equal(fixture.lists, 1);
  assert.equal(fixture.pairs.length, 1);
  console.log("ok  pairing completed in background resumes once in foreground");
}

async function backgroundPrivacy(page, fixture) {
  fixture.panes = Array.from({length:28}, (_, i) => ({...panes[0], id:String(i + 1).padStart(32, "0"),
    number:i + 1, pid:10000 + i, label:"项目窗口 " + i}));
  const pause = async () => {
    await page.evaluate(() => window.dispatchEvent(new PageTransitionEvent("pagehide", {persisted:true})));
    assert.equal(await page.title(), "五终端 · JTerm Remote");
    for (const selector of ["#workspace", "#query", ".pane-note", "#rows", "#sheet"])
      assert.equal(await page.isVisible(selector), false);
  };
  const resume = () => page.evaluate(() => window.dispatchEvent(new PageTransitionEvent("pageshow", {persisted:true})));
  await connect(page, fixture);
  await page.tap("#search");
  await page.fill("#query", "项目");
  const row = page.locator(".session").nth(19);
  await row.evaluate(item => item.scrollIntoView({block:"center"}));
  await row.tap();
  await page.waitForSelector("#arm:enabled");
  await page.tap("#settings");
  await page.getByRole("button", {name:/本次备注/}).tap();
  await page.fill("#note-text", "构建日志");
  await page.getByRole("button", {name:"保存", exact:true}).tap();
  await page.tap("#back");
  await page.waitForSelector(".session .pane-note");
  const y = (await row.boundingBox()).y;
  await pause();
  await resume();
  assert.equal(await page.inputValue("#query"), "项目");
  assert.equal(await row.locator(".pane-note").innerText(), "构建日志");
  assert.ok(Math.abs((await row.boundingBox()).y - y) < 2);
  await row.tap();
  await page.waitForSelector("#arm:enabled");
  await page.tap("#find");
  await page.fill("#find-query", "记录");
  await page.tap("#copy-lines");
  await pause();
  assert.equal(await page.inputValue("#find-query"), "");
  assert.equal(await page.textContent("#rows"), "");
  assert.equal(await page.textContent("#sheet-body"), "");
  await resume();
  await page.waitForSelector("#arm:enabled");
  assert.match(await page.title(), /Frost #20 · studio/);
  assert.equal(await page.innerText("#pane-title .pane-note"), "构建日志");
  assert.equal(await page.isVisible("#controls"), false);
  assert.equal(fixture.writes.length, 0);
  console.log("ok  background masks local notes, names and query, restores directory position but no previews");
}

async function backgroundReceipt(page, fixture) {
  await connect(page, fixture);
  await open(page);
  await arm(page);
  let release;
  fixture.holdWrite = new Promise(resolve => { release = resolve; });
  const sent = fixture.arrival("input");
  await page.evaluate(() => {
    for (const key of ["up", "right"]) document.querySelector('#keys [data-key="' + key + '"]').click();
  });
  await sent;
  const original = fixture.reads.at(-1).view;
  await page.fill("#text", "草稿");
  // pagehide may arrive before the first visibilitychange. A late write
  // receipt or handoff must not restart polling or drain an input queue.
  await page.evaluate(() => {
    window.dispatchEvent(new PageTransitionEvent("pagehide", {persisted:true}));
    for (const name of ["offline", "online"]) window.dispatchEvent(new Event(name));
    document.getElementById("refresh").click();
    if (document.hidden) throw new Error("this case needs a visible document");
  });
  const before = [fixture.reads.length, fixture.lists];
  fixture.catalog++;
  fixture.panes[0].pid++;
  release();
  await page.waitForFunction(() => document.getElementById("controls").getAttribute("aria-busy") === "false");
  await page.waitForTimeout(500);
  assert.deepEqual([fixture.reads.length, fixture.lists], before);
  assert.equal(await page.textContent("#rows"), "");
  assert.equal(await page.inputValue("#text"), "");
  await page.evaluate(() => window.dispatchEvent(new PageTransitionEvent("pageshow", {persisted:true})));
  await page.waitForSelector("#arm:enabled");
  await page.waitForFunction(pid => document.getElementById("pane-host").textContent.includes(pid),
    String(fixture.panes[0].pid));
  assert.ok(fixture.reads[before[0]].view > original);
  assert.equal(fixture.reads[before[0]].known, "");
  assert.deepEqual(fixture.writes.map(w => w.input.key), ["up"]);
  assert.equal(await page.isVisible("#controls"), false);
  console.log("ok  late receipt and network events cannot resume a hidden page or send pending keys");
}

async function sharedWriteWindow(page, fixture) {
  await connect(page, fixture);
  await open(page);
  await arm(page);
  let release;
  fixture.holdWrite = new Promise(resolve => { release = resolve; });
  const sent = fixture.arrival("input");
  await page.evaluate(() => {
    const post = window.fetch;
    window.readTimes = [];
    window.fetch = (url, init) => {
      if (url.endsWith("/input")) window.started = performance.now();
      if (url.endsWith("/frame") && window.started) window.readTimes.push(performance.now() - window.started);
      return post(url, init);
    };
    document.querySelector('#keys [data-key="up"]').click();
  });
  await sent;
  await page.waitForFunction(() => window.readTimes.length > 0);
  // Only delay a new read during the short receipt window. Waiting on the
  // response itself would leave the screen stale on a stalled connection.
  assert.ok(await page.evaluate(() => window.readTimes[0] >= 450));
  assert.equal(await page.innerText("#key-state"), "等待回执");
  release();
  await page.waitForSelector("#send:enabled");
  assert.deepEqual(fixture.writes.map(w => w.input.key), ["up"]);
  console.log("ok  shared relay prioritizes a pending input, resumes frames even if its receipt stalls");
}

async function shortConnection(page, fixture) {
  await page.clock.install();
  await connect(page, fixture);
  await open(page);
  await page.clock.pauseAt(new Date(await page.evaluate(() => Date.now()) + 500));
  async function advance(ms) {
    await page.clock.fastForward(ms);
    await page.waitForTimeout(35);
  }
  for (let n = 0; n < 23; n++) await advance(1500);
  // A 300 ms round trip on a short shared connection should be included
  // in the budget for every other frame. Never apply the hint on LAN.
  for (const hint of ["1500", "999", undefined]) {
    fixture.frameIdle = hint;
    if (fixture.reads.length % 2 === 0) await advance(1500);
    let release;
    fixture.holdFrame = new Promise(resolve => { release = resolve; });
    const read = fixture.arrival("held-frame");
    await advance(1500);
    await read;
    await advance(300);
    const received = page.waitForResponse("**/frame");
    fixture.holdFrame = null;
    release();
    await received;
    await page.waitForTimeout(45);
    const before = fixture.reads.length;
    await advance(1150);
    assert.equal(fixture.reads.length - before, fixture.mount && hint === "1500" ? 1 : 0);
    await advance(300);
    assert.equal(fixture.reads.length, before + 1);
  }
  // With the hint, yield one routine read when a fresh activation dialog
  // and a directory request overlap. Don't stall an open dialog.
  fixture.frameIdle = "1500";
  fixture.revision++;
  await advance(1500);
  let release;
  fixture.holdList = new Promise(resolve => { release = resolve; });
  const held = fixture.arrival("held-list");
  await page.locator("#refresh").evaluate(b => b.click());
  await held;
  await page.locator("#arm").evaluate(b => b.click());
  const before = fixture.reads.length;
  await advance(300);
  assert.equal(fixture.reads.length - before, fixture.mount ? 0 : 1);
  await advance(450);
  assert(fixture.reads.length > before);
  release();
  assert.equal(fixture.writes.length, 0);
  console.log("ok  " + (fixture.mount ? "shared" : "direct") +
    " short keep-alive hints affect only the intended read timings");
}

async function dataSaver(page, fixture) {
  const cdp = await page.context().newCDPSession(page);
  await cdp.send("Emulation.setDataSaverOverride", {dataSaverEnabled:true});
  await page.clock.install();
  await connect(page, fixture);
  await open(page);
  assert.equal(await page.evaluate(() => navigator.connection.saveData), true);
  await page.clock.pauseAt(new Date(await page.evaluate(() => Date.now()) + 800));
  // Step just over the usual 1400 ms idle frame interval. A settled
  // view in Data Saver should skip some steps but still detect changes.
  async function advance(ticks) {
    const start = fixture.reads.length, lists = fixture.lists;
    for (let i = 0; i < ticks; i++) {
      await page.clock.fastForward(1500);
      await page.waitForTimeout(30);
    }
    assert.equal(await page.getAttribute("#live", "data-state"), "ok");
    return {frames:fixture.reads.length - start, lists:fixture.lists - lists};
  }
  await advance(22);
  const idle = await advance(12);
  assert(idle.frames >= 5 && idle.frames <= 9 && idle.lists >= 3 && idle.lists <= 5, JSON.stringify(idle));
  const before = fixture.reads.length;
  fixture.rows.push([["新消息", -1, -1, 0]]);
  fixture.revision++;
  // No clock advance. Opening input must wake an idle view immediately.
  const wake = Promise.all([page.waitForResponse("**/frame"), page.waitForResponse("**/list")]);
  await page.locator("#arm").evaluate(b => b.click());
  await wake;
  await page.waitForTimeout(45);
  assert.equal(fixture.reads.length, before + 1);
  assert.match(await page.textContent("#rows"), /新消息/);
  await page.locator("#confirm-arm").evaluate(b => b.click());
  assert(await page.isVisible("#controls"));
  const armed = await advance(21);
  assert(armed.frames >= 19, "never slow an armed terminal");
  await page.locator("#lock").evaluate(b => b.click());
  await cdp.send("Emulation.setDataSaverOverride", {dataSaverEnabled:false});
  const normal = await advance(30);
  assert(normal.frames >= 28 && normal.lists >= 13, JSON.stringify(normal));
  assert.equal(fixture.writes.length, 0);
  await cdp.detach();
  console.log("ok  " + (fixture.mount ? "shared" : "direct") +
    " Data Saver backs off a quiet view, actions wake its frame and list");
}

async function catalogStall(page, fixture) {
  const start = Date.UTC(2026, 0, 1);
  await page.clock.install({time:new Date(start)});
  await connect(page, fixture);
  await page.clock.pauseAt(new Date(start + 2000));
  let release;
  fixture.holdList = new Promise(resolve => { release = resolve; });
  const busy = () => page.getAttribute("#refresh", "aria-busy");
  const first = fixture.arrival("held-list");
  await page.evaluate(() => document.getElementById("refresh").click());
  await first;
  for (let n = 0; n < 2; n++) {
    assert.equal(await busy(), "true");
    await page.clock.fastForward(3100);
    assert.equal(await busy(), "false");
    const next = fixture.arrival("held-list");
    await page.clock.fastForward(1550);
    await next;
  }
  // Two stuck sockets are enough to drain the usual old pool. The next
  // request must again allow a slow but healthy connection to respond.
  await page.clock.fastForward(5100);
  assert.equal(await busy(), "true");
  const response = page.waitForResponse(r => r.url().endsWith("/list") && r.status() === 204);
  release();
  await response;
  assert.equal(fixture.lists, 4);
  assert.equal(fixture.pairs.length, 1);
  assert.equal(fixture.writes.length, 0);
  console.log("ok  two missed conditional catalogs, then a slow response without write or re-pair");
}

async function networkChange(page, fixture) {
  const switchPath = () => page.evaluate(() => {
    window.dispatchEvent(new Event("offline"));
    window.routeTime = performance.now();
    window.dispatchEvent(new Event("online"));
  });
  await connect(page, fixture);
  await open(page);
  await page.tap("#arm");
  assert.equal(await page.isEnabled("#confirm-arm"), true);
  await page.tap("#confirm-arm");
  await page.fill("#text", "草稿");
  await switchPath();
  await page.waitForSelector("#arm:enabled");
  assert.equal(await page.textContent("#access"), "正在确认网络");
  assert.equal(await page.inputValue("#text"), "");
  await page.tap("#arm");
  assert.equal(await page.isDisabled("#confirm-arm"), true);
  await page.evaluate(() => document.getElementById("confirm-arm").click());
  await shot(page, "network-confirm");
  await page.waitForSelector("#confirm-arm:enabled");
  assert.ok(await page.evaluate(() => performance.now() - window.routeTime >= 2000));
  assert.equal(await page.isVisible("#controls"), false);
  assert.equal(await page.textContent("#confirm-arm"), "确认启用");
  await page.tap("#confirm-arm");
  await page.fill("#text", "新链路");
  await page.tap("#send");
  await page.waitForSelector("#send:enabled");
  assert.equal(fixture.writes.length, 1);

  let releaseWrite;
  const sent = fixture.arrival("input");
  fixture.holdWrite = new Promise(resolve => { releaseWrite = resolve; });
  fixture.dropReply = true;
  await page.fill("#text", "只发一次");
  await page.tap("#send");
  await sent;
  await page.evaluate(() => window.dispatchEvent(new Event("offline")));
  assert.match(await page.textContent("#warning"), /可能已执行.*切勿重复/);
  assert.equal(await page.isVisible("#controls"), false);
  await shot(page, "lost-receipt");

  // An old socket can outlive the network interface and never return a
  // response. The first new reads must be bounded and their old replies
  // must not replace the fresh view or re-enable editing.
  let release;
  const requests = Promise.all([fixture.arrival("held-list"), fixture.arrival("held-frame")]);
  const before = [fixture.lists, fixture.reads.length];
  fixture.holdFrame = fixture.holdList = new Promise(resolve => { release = resolve; });
  await page.evaluate(() => {
    window.routeTime = performance.now();
    window.dispatchEvent(new Event("online"));
  });
  await requests;
  releaseWrite();
  fixture.holdList = fixture.holdFrame = null;
  await page.waitForSelector("#arm:enabled", {timeout:6800});
  assert.ok(fixture.lists >= before[0] + 2 && fixture.reads.length >= before[1] + 2);
  assert.ok(await page.evaluate(() => performance.now() - window.routeTime >= 2700));
  release();
  assert.match(await page.textContent("#warning"), /可能已执行/);
  await shot(page, "restored-receipt");
  await page.tap("#arm");
  assert.equal(await page.isEnabled("#confirm-arm"), true);
  assert.equal(await page.isVisible("#controls"), false);
  assert.deepEqual(fixture.writes.map(w => w.input.text), ["新链路", "只发一次"]);
  assert.equal(fixture.pairs.length, 1);
  console.log("ok  new route permits immediate reading, checks a fresh frame, bounds stale read sockets");
}

async function handoff(page, fixture) {
  await connect(page, fixture);
  await open(page);
  await arm(page);
  await page.fill("#text", "草稿");
  let releaseList, releaseWrite;
  fixture.holdList = new Promise(resolve => { releaseList = resolve; });
  fixture.holdWrite = new Promise(resolve => { releaseWrite = resolve; });
  const original = fixture.reads.at(-1).view;
  const sent = fixture.arrival("input");
  await page.evaluate(() => {
    for (const key of ["up", "right"]) document.querySelector('#keys [data-key="' + key + '"]').click();
  });
  await sent;
  assert.equal(await page.innerText("#key-state"), "待发 1");
  fixture.retryViews = 1;
  const replacement = await page.waitForRequest(req =>
    req.url().endsWith("/frame") && req.postDataJSON().view > original);
  assert.equal(replacement.postDataJSON().known, "");
  await page.waitForSelector('#live[data-state="ok"]');
  assert.equal(await page.isVisible("#controls"), false);
  assert.equal(await page.inputValue("#text"), "");
  assert.match(await page.innerText("#warning"), /可能已执行/);
  assert.equal(await page.isDisabled("#arm"), true);
  releaseWrite();
  await page.waitForSelector("#arm:enabled");
  assert.deepEqual(fixture.writes.map(w => w.input.key), ["up"]);

  // The replacement view can itself be retired. Avoid retrying forever
  // without a successful full frame or a new catalog reconciliation.
  fixture.retryViews = 3;
  await page.waitForSelector("#waiting:not([hidden]) #reload:not([hidden])");
  assert.equal(fixture.retryViews, 1);
  assert.match(await page.innerText("#live"), /终端不可用/);
  fixture.retryViews = 0;
  releaseList();
  await page.tap("#reload");
  await page.waitForSelector('#live[data-state="ok"]');
  assert.equal(await page.isVisible("#controls"), false);
  assert.equal(fixture.writes.length, 1);
  console.log("ok  one automatic read-only view replacement per full frame, no input replay");
}

async function phoneBack(page, fixture) {
  const previous = "data:text/plain,before-terminal";
  await page.goto(previous);
  await connect(page, fixture);
  await open(page);
  const depth = await page.evaluate(() => history.length);
  const back = () => page.goBack();
  const stillHere = async () => {
    assert.equal(await page.evaluate(() => history.length), depth);
    assert.equal(await page.isVisible("#terminal"), true);
    assert.equal(await page.isVisible("#sheet"), false);
  };
  await page.tap("#history");
  await page.waitForSelector("#older:enabled");
  await page.tap("#find");
  await page.fill("#find-query", "004611");
  await page.tap("#copy-lines");
  await back();
  await stillHere();
  assert.equal(await page.textContent("#rows mark"), "004611");
  await back();
  await stillHere();
  assert.equal(await page.isVisible("#find-bar"), false);
  assert.equal(await page.isVisible("#terminal.reviewing"), true);
  await back();
  assert.equal(await page.isVisible("#terminal"), false);

  await open(page);
  await page.tap("#arm:enabled");
  await back();
  await stillHere();
  assert.equal(await page.isVisible("#controls"), false);
  await arm(page);
  await page.fill("#text", "原始草稿");
  await page.tap("#edit-draft");
  await page.fill("#draft-text", "编辑器中的");
  const cdp = await page.context().newCDPSession(page);
  await cdp.send("Input.imeSetComposition", {text:"中文", selectionStart:2, selectionEnd:2});
  await back();
  assert.equal(await page.isVisible("#draft-text"), true);
  assert.equal(await page.evaluate(() => document.activeElement.id === "draft-text"), false);
  await shot(page, "back-composition");
  await back();
  await stillHere();
  assert.equal(await page.inputValue("#text"), "原始草稿");
  await shot(page, "back-draft");
  await page.focus("#text");
  await cdp.send("Input.imeSetComposition", {text:"输入", selectionStart:2, selectionEnd:2});
  await back();
  await stillHere();
  assert.match(await page.inputValue("#text"), /输入/);
  await cdp.detach();
  await page.tap("#more");
  await back();
  await stillHere();
  assert.equal(fixture.writes.length, 0);

  let release;
  fixture.holdWrite = new Promise(resolve => { release = resolve; });
  const sent = fixture.arrival("input");
  await page.evaluate(() => {
    for (const key of ["up", "right"]) document.querySelector('#keys [data-key="' + key + '"]').click();
  });
  await sent;
  await back();
  assert.match(await page.textContent("#toast"), /取消待发/);
  await shot(page, "back-queue");
  release();
  await page.waitForSelector("#send:enabled");
  await page.tap("#settings");
  await page.locator("#sheet").getByRole("button", {name:"切换终端", exact:true}).tap();
  await page.waitForSelector("#terminal", {state:"hidden"});
  assert.equal(await page.inputValue("#text"), "");
  for (let i = 0; i < 5; i++) {
    await open(page);
    await page.tap("#settings");
    await back();
    await stillHere();
    await back();
    assert.equal(await page.isVisible("#terminal"), false);
  }
  await open(page);
  await page.tap("#arm");
  await page.context().setOffline(true);
  await page.waitForSelector("#retry-frame");
  assert.equal(await page.isVisible("#sheet"), false);
  await back();
  assert.equal(await page.isVisible("#terminal"), false);
  await page.context().setOffline(false);
  for (let i = 0; i < 6; i++) {
    await page.goForward();
    assert.equal(await page.isVisible("#terminal"), false);
    assert.equal(await page.isVisible("#sheet"), false);
    assert.equal(await page.inputValue("#text"), "");
    if (i === 5) break;
    await open(page);
    await stillHere();
    assert.equal(await page.isVisible("#controls"), false);
    await back();
  }
  await page.goBack();
  await page.goBack();
  assert.equal(page.url(), previous);
  assert.deepEqual(fixture.writes.map(w => w.input.key), ["up"]);
  console.log("ok  browser Back dismisses IME, dialogs or search, cancels queued movement, Forward cannot reopen");
}

async function switchPanes(page, fixture) {
  const many = Array.from({length:36}, (_, i) => ({...panes[i % 5], id:String(i + 1).padStart(32, "0"),
    number:Math.trunc(i / 5) + 1, pid:10000 + i, label:"项目窗口 " + i}));
  fixture.panes = many;
  await page.goto("data:text/plain,previous-page");
  await connect(page, fixture);
  const row = page.locator('.session[data-pane="' + many[30].id + '"]');
  await row.evaluate(item => item.scrollIntoView({block:"center"}));
  const y = (await row.boundingBox()).y;
  const raw = async () => assert.equal(await page.getAttribute("#wrap", "aria-pressed"), "false");
  await row.tap();
  await page.waitForSelector("#arm:enabled");
  await page.tap("#wrap");
  await page.tap("#history");
  await page.waitForSelector("#terminal.reviewing");
  await page.tap("#bottom");
  await page.waitForSelector("#arm:enabled");
  await raw();
  await page.context().setOffline(true);
  await page.waitForSelector("#retry-frame");
  assert(await page.isHidden("#quick-list"));
  await page.context().setOffline(false);
  await page.waitForSelector("#arm:enabled");
  await raw();
  fixture.panes = [...many.slice(0, 5).map((pane, i) => ({...pane,
    pid:12000 + i, id:String(12000 + i).padStart(32, "0"), number:9})), ...many];
  fixture.catalog++;
  await page.evaluate(() => {
    const go = document.getElementById("quick-list");
    go.click();
    go.click();
  });
  await page.waitForFunction(() => document.querySelectorAll(".session").length === 41);
  await page.waitForSelector("#quick-search");
  assert.equal(page.url(), origin + fixture.mount + "/connect");
  assert(Math.abs((await row.boundingBox()).y - y) < 2);
  assert(await row.evaluate(node => node === document.activeElement));
  assert.equal(await row.locator(".recent-session").count(), 1);
  await page.tap("#quick-search");
  await page.fill("#query", "Frost 10030");
  assert.equal(await page.locator(".session:visible").count(), 1);
  for (const [width, height] of [[320, 340], [812, 182]]) {
    await page.setViewportSize({width, height});
    await page.waitForFunction(h => document.getElementById("workspace").clientHeight === h, height);
    const box = await row.boundingBox();
    assert(box.y >= 0 && box.y + box.height <= height, "result hidden by keyboard at " + width);
    assert(await page.isHidden("#enrolled"));
  }
  await page.setViewportSize({width:393, height:852});
  await page.tap("#cancel-search");
  await page.locator(".session").first().tap();
  await page.waitForSelector("#arm:enabled");
  assert.equal(await page.getAttribute("#wrap", "aria-pressed"), "true");
  await page.tap("#quick-list");
  await row.tap();
  await page.waitForSelector("#arm:enabled");
  await raw();
  fixture.alternate = true;
  fixture.revision++;
  await page.waitForFunction(() => document.getElementById("dimensions").textContent.includes("TUI"));
  await page.tap("#wrap");
  fixture.alternate = false;
  fixture.revision++;
  await page.waitForFunction(() => !document.getElementById("dimensions").textContent.includes("TUI"));
  await raw();
  fixture.generation++;
  fixture.revision++;
  await page.waitForSelector('#wrap[aria-pressed="true"]');
  assert.equal(fixture.writes.length, 0);
  console.log("ok  one-handed switch, stable list position, double back, per-pane layouts and keyboard search");
}

async function paneNotes(page, fixture) {
  const first = panes[0], second = {...first, id:"7".repeat(32), number:2, pid:4970};
  fixture.panes = [first, second, ...panes.slice(1)];
  const requests = [];
  page.on("request", r => requests.push([r.url(), r.postData(), r.headers()]));
  await connect(page, fixture);
  await open(page);
  const note = "构建日志 📋", field = page.locator("#note-text");
  const edit = async () => {
    await page.tap("#settings");
    await page.getByRole("button", {name:/本次备注/}).tap();
    await field.waitFor();
  };
  const save = async (label = note) => {
    await edit();
    await field.fill(label);
    await page.getByRole("button", {name:"保存", exact:true}).tap();
    assert.equal(await page.innerText("#pane-title .pane-note"), label);
  };
  await edit();
  await field.fill("中".repeat(25));
  assert(await page.isDisabled(".sheet-actions .primary"));
  await field.fill("左\u202e右");
  assert(await page.isDisabled(".sheet-actions .primary"));
  await field.fill(note);
  await field.dispatchEvent("compositionstart");
  assert(await page.isDisabled(".sheet-actions .primary"));
  await field.dispatchEvent("compositionend");
  await field.press("Enter");
  assert.equal(await page.textContent("#pane-title .pane-note"), note);
  await page.tap("#arm");
  assert.match(await page.textContent("#sheet-body strong"), /studio .*Frost #1 .*PID 3401 .*构建日志/);
  await page.tap("#close");
  await page.tap("#back");
  await page.waitForSelector(".session");
  await shot(page, "notes");
  assert.match(await page.locator(".session").first().textContent(), /项目工作区 .*PID 3401/);
  assert.equal(await page.locator(".session .pane-note").count(), 1);
  await page.tap("#search");
  await page.fill("#query", "frost 3401 构建");
  assert.equal(await page.locator(".session:visible").count(), 1);
  await page.tap("#cancel-search");
  await page.locator(".session").nth(1).tap();
  await page.waitForSelector('#live[data-state="ok"]');
  assert.equal(await page.textContent("#pane-title"), "Frost #2");
  await save("<b>本地</b>");
  assert.equal(await page.locator("#pane-title b").count(), 0);
  await edit();
  await page.getByRole("button", {name:"清除", exact:true}).tap();
  assert.equal(await page.locator(".session .pane-note").count(), 1);
  await page.tap("#back");
  await open(page);
  assert.equal(await page.textContent("#pane-title .pane-note"), note);
  await edit();
  const old = await field.elementHandle();
  await field.fill("尚未确认");
  fixture.generation++;
  fixture.revision++;
  await field.waitFor({state:"detached"});
  assert.equal(await old.evaluate(input => input.value), "");
  await old.dispose();
  assert.equal(await page.locator(".pane-note").count(), 0);
  await save();
  await page.setViewportSize({width:1024, height:760});
  fixture.panes = [{...first, pid:9102}, second];
  fixture.catalog++;
  await page.tap("#refresh");
  await page.waitForFunction(() => document.getElementById("pane-host").textContent.includes("9102"));
  await page.waitForSelector('#live[data-state="ok"]');
  assert.equal(await page.locator(".pane-note").count(), 0);
  await save();
  await page.context().setOffline(true);
  await page.waitForFunction(() => !document.querySelector(".pane-note"));
  await page.context().setOffline(false);
  await page.waitForSelector('#live[data-state="ok"]');
  await save();
  const state = await page.evaluate(() => [document.title, location.href, history.state, localStorage, sessionStorage]);
  assert(!JSON.stringify(state).includes(note));
  assert(!JSON.stringify(await page.context().storageState({indexedDB:true})).includes(note));
  fixture.revoke = true;
  await page.waitForSelector("#retry");
  assert.equal(await page.locator(".pane-note").count(), 0);
  fixture.revoke = false;
  await page.tap("#retry");
  await open(page);
  assert.equal(await page.locator(".pane-note").count(), 0);
  assert(!JSON.stringify(requests).includes(note));
  assert.equal(fixture.writes.length, 0);
  console.log("ok  local notes distinguish identical labels, disappear on replacement, offline or revoked grants");
}

async function replacement(page, fixture) {
  await page.setViewportSize({width:1024, height:760});
  await connect(page, fixture);
  await open(page);
  await arm(page);
  const view = fixture.reads.at(-1).view;
  await page.fill("#text", "旧进程草稿");
  let release;
  fixture.holdWrite = new Promise(resolve => { release = resolve; });
  const sent = fixture.arrival("input");
  await page.evaluate(() => {
    for (const key of ["up", "right"]) document.querySelector('#keys [data-key="' + key + '"]').click();
  });
  await sent;
  fixture.panes = [{...panes[0], pid:4900, number:2}, ...panes.slice(1)];
  fixture.catalog++;
  await page.tap("#refresh");
  await page.waitForFunction(() => document.getElementById("pane-host").textContent.includes("4900"));
  await page.waitForSelector('#live[data-state="ok"]');
  assert.equal(await page.innerText("#pane-title"), "Frost #2");
  assert.equal(await page.inputValue("#text"), "");
  assert.equal(await page.isVisible("#controls"), false);
  assert.equal(await page.isDisabled("#arm"), true);
  assert(fixture.reads.at(-1).view > view);
  release();
  await page.waitForSelector("#arm:enabled");
  assert.deepEqual(fixture.writes.map(w => w.input.key), ["up"]);
  assert.match(await page.innerText("#warning"), /可能已执行/);
  console.log("ok  same pane id with a new process drops the draft and pending navigation");
}

async function searchNetwork(page, fixture) {
  await connect(page, fixture);
  await open(page);
  for (const history of [false, true]) {
    if (history) {
      await page.tap("#history");
      await page.waitForFunction(() => document.getElementById("rows").childElementCount > 170);
    }
    await page.tap("#find");
    await page.fill("#find-query", "004611");
    const frozen = await page.textContent("#rows"), reads = fixture.reads.length;
    fixture.failList = true;
    await page.context().setOffline(true);
    await page.waitForSelector('#live[data-state="bad"]');
    fixture.failList = false;
    await page.context().setOffline(false);
    await page.waitForSelector('#live[data-state="paused"]');
    assert.equal(await page.textContent("#live"), "已暂停");
    assert.equal(await page.textContent("#rows"), frozen);
    assert.equal(await page.textContent("#rows mark"), "004611");
    assert.equal(fixture.reads.length, reads);
    if (history) {
      fixture.failList = true;
      await page.context().setOffline(true);
      await page.waitForSelector('#live[data-state="bad"]');
      await page.tap("#find-close");
      assert.equal(await page.getAttribute("#live", "data-state"), "bad");
      fixture.failList = false;
      await page.context().setOffline(false);
      await page.waitForSelector('#live[data-state="paused"]');
      assert.equal(await page.textContent("#live"), "回看中");
      await page.tap("#bottom");
    } else await page.tap("#find-close");
    await page.waitForSelector('#live[data-state="ok"]');
  }
  assert.equal(fixture.writes.length, 0);
  console.log("ok  live and history search retain the selected match and show confirmed recovery");
}

async function recovery(page, fixture) {
  await connect(page, fixture);
  await open(page);
  await arm(page);
  await page.fill("#text", "草稿");
  const original = fixture.reads.at(-1).view;
  fixture.failFrames = true;
  await page.waitForSelector("#retry-frame");
  assert.equal(await page.isVisible("#controls"), false);
  assert.equal(await page.isVisible("#arm"), false);
  assert.equal(await page.inputValue("#text"), "");
  assert.match(await page.innerText("#access"), /上次/);
  await shot(page, "offline");
  fixture.failFrames = false;
  await page.tap("#retry-frame");
  await page.waitForSelector('#live[data-state="ok"]');
  const restored = fixture.reads.at(-1).view;
  assert(restored > original);

  // If the server has retired this view, an unchanged directory still
  // needs a full refresh before a new view can replace it.
  fixture.gone = true;
  await page.waitForRequest(req => req.url().endsWith("/frame") && req.postDataJSON().view > restored,
    {timeout:7000});
  await page.waitForSelector('#live[data-state="ok"]');
  assert.equal(await page.isVisible("#controls"), false);

  await page.tap("#history");
  await page.waitForFunction(() => document.getElementById("rows").childElementCount > 190);
  const frozen = await page.textContent("#rows");
  const reads = fixture.reads.length;
  fixture.failList = true;
  await page.evaluate(() => {
    window.dispatchEvent(new Event("offline"));
    window.dispatchEvent(new Event("online"));
  });
  await page.waitForFunction(() => document.getElementById("list-error").textContent.includes("中断"));
  assert.equal(await page.getAttribute("#live", "data-state"), "bad");
  fixture.failList = false;
  await page.waitForSelector('#live[data-state="paused"]');
  assert.equal(await page.textContent("#rows"), frozen);
  assert.equal(fixture.reads.length, reads);
  await page.tap("#bottom");
  await arm(page);
  await page.fill("#text", "已失效");
  fixture.revoke = true;
  await page.waitForSelector("#retry");
  assert.match(await page.innerText("#intro"), /会话已结束/);
  assert.equal(await page.inputValue("#text"), "");
  assert.equal(await page.textContent("#rows"), "");
  assert.equal(fixture.pairs.length, 1);
  fixture.revoke = false;
  await page.tap("#retry");
  await page.waitForSelector(".session");
  assert.equal(fixture.pairs.length, 2);
  assert.equal(await page.isVisible("#terminal"), false);

  let release;
  fixture.holdDisconnect = new Promise(resolve => { release = resolve; });
  fixture.failDisconnect = true;
  await page.tap("#exit");
  await page.tap("#sheet button.danger");
  assert.match(await page.innerText("#intro"), /正在确认断开/);
  assert.equal(await page.isVisible("#retry"), false);
  release();
  await page.waitForSelector("#retry");
  assert.match(await page.innerText("#intro"), /未确认断开/);
  assert.equal(fixture.writes.length, 0);
  console.log("ok  stale frame, retired view, network handoff, revoked session, unconfirmed disconnect");
}

async function wakeLock(page, fixture) {
  await page.addInitScript(() => {
    const state = window.wakeTest = { requests: 0, active: 0 };
    Object.defineProperty(navigator, "wakeLock", {
      configurable: true,
      value: {
        async request(type) {
          state.requests++;
          state.active++;
          const listeners = [];
          return {
            type, released: false,
            addEventListener(name, fn) { if (name === "release") listeners.push(fn); },
            async release() {
              if (this.released) return;
              this.released = true;
              state.active--;
              for (const fn of listeners) fn();
            },
          };
        },
      },
    });
  });
  await connect(page, fixture);
  assert.equal(await page.evaluate(() => wakeTest.active), 1);
  await page.evaluate(() => {
    Object.defineProperty(document, "hidden", { configurable: true, value: true });
    document.dispatchEvent(new Event("visibilitychange"));
  });
  assert.equal(await page.evaluate(() => wakeTest.active), 0);
  await page.evaluate(() => {
    Object.defineProperty(document, "hidden", { configurable: true, value: false });
    document.dispatchEvent(new Event("visibilitychange"));
  });
  assert.equal(await page.evaluate(() => wakeTest.active), 1);
  await page.click("#exit");
  await page.click("#sheet button.danger");
  await page.locator("#login").waitFor();
  assert.equal(await page.evaluate(() => wakeTest.active), 0);
  console.log("ok  screen wake lock acquired on connect, released on pause/leave, re-acquired on resume");
}

async function run() {
  const browser = await chromium.launch({ executablePath: process.env.CHROMIUM_PATH });
  try {
    await new Fixture("/terminal", true).run(browser, wakeLock);
    await new Fixture("/terminal", true).run(browser, phoneChords);
    await new Fixture("/terminal", true).run(browser, openFromEmpty);
    await new Fixture("/terminal", true).run(browser, nativeTabs);
    await new Fixture("/terminal", true).run(browser, backgroundTabReceipt);
    await new Fixture("", false).run(browser, noRetarget);
    await new Fixture("", false).run(browser, startupRecovery);
    await new Fixture("/terminal", true).run(browser, startupRecovery);
    await new Fixture("/terminal", true).run(browser, pairing);
    await new Fixture("/terminal", true).run(browser, localNetwork);
    await new Fixture("/terminal", true).run(browser, pairingErrors);
    await new Fixture("/terminal", true).run(browser, backgroundPair);
    await new Fixture("/terminal", true).run(browser, pausedShare);
    await new Fixture("/terminal", true).run(browser, reading);
    await new Fixture("/terminal", true).run(browser, momentum);
    await new Fixture("/terminal", true).run(browser, copyLines);
    await new Fixture("/terminal", true).run(browser, findEarlier);
    await new Fixture("", false).run(browser, inlineOnly);
    await new Fixture("", false).run(browser, fullScreenKeys);
    await new Fixture("/terminal", true).run(browser, codexNative);
    await new Fixture("/terminal", true).run(browser, codexWrappedSwipe);
    await new Fixture("/terminal", true).run(browser, codexPromptRows);
    await new Fixture("/terminal", true).run(browser, codexReadingSpot);
    await new Fixture("", false).run(browser, cellLayout);
    await new Fixture("/terminal", true).run(browser, rawHistory);
    await new Fixture("/terminal", true).run(browser, narrowCodex);
    await new Fixture("/terminal", true).run(browser, codexRedraw);
    await new Fixture("/terminal", true).run(browser, codexActivityRefresh);
    await new Fixture("/terminal", true).run(browser, codexMenuRefresh);
    await new Fixture("/terminal", true).run(browser, codexInline);
    await new Fixture("", false).run(browser, heldPageKeys);
    await new Fixture("/terminal", true).run(browser, heldPageKeys);
    await new Fixture("", false).run(browser, draftSurface);
    await new Fixture("/terminal", true).run(browser, rejectedScreen);
    await new Fixture("/terminal", true).run(browser, replacementDuringWrite);
    await new Fixture("/terminal", true).run(browser, firstHistoryPull);
    await new Fixture("", false).run(browser, shortHistory);
    await new Fixture("", false).run(browser, edges);
    await new Fixture("", false).run(browser, layout);
    await new Fixture("/terminal", true).run(browser, landscapeConsole);
    await new Fixture("", false).run(browser, safeArea);
    await new Fixture("", false).run(browser, draftEditor);
    await new Fixture("/terminal", true).run(browser, singleLineInput);
    await new Fixture("", false).run(browser, submitBoundary);
    await new Fixture("", false).run(browser, bursts);
    await new Fixture("", false).run(browser, backgroundPrivacy);
    await new Fixture("", false).run(browser, backgroundReceipt);
    await new Fixture("/terminal", true).run(browser, sharedWriteWindow);
    await new Fixture("", false).run(browser, shortConnection);
    await new Fixture("/terminal", true).run(browser, shortConnection);
    await new Fixture("", false).run(browser, dataSaver);
    await new Fixture("/terminal", true).run(browser, dataSaver);
    await new Fixture("/terminal", true).run(browser, catalogStall);
    await new Fixture("/terminal", true).run(browser, networkChange);
    await new Fixture("", false).run(browser, handoff);
    await new Fixture("/terminal", true).run(browser, phoneBack);
    await new Fixture("/terminal", true).run(browser, switchPanes);
    await new Fixture("/terminal", true).run(browser, paneNotes);
    await new Fixture("", false).run(browser, replacement);
    await new Fixture("/terminal", true).run(browser, searchNetwork);
    await new Fixture("/terminal", true).run(browser, recovery);
  } finally { await browser.close(); }
}
run().catch(error => { console.error(error); process.exitCode = 1; });
