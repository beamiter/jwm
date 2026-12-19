#!/usr/bin/env node
// Run with Playwright 1.45+ and Chromium installed: node scripts/test-remote-phone-browser.cjs
// PLAYWRIGHT_MODULE and CHROMIUM_PATH optionally select the module and browser.
// All requests are intercepted. No desktop, credentials or live service required.
const assert = require('node:assert/strict');
const path = require('node:path');
const { chromium } = require(process.env.PLAYWRIGHT_MODULE || 'playwright');

const origin = 'https://phone.invalid';
const assets = new Map([['/', 'index.html'], ['/phone.css', 'phone.css'], ['/phone.js', 'phone.js']]);

async function mockDesktop(page, control) {
  // Use a genuine JPEG so that the page must decode the image before accepting input.
  const jpeg = await page.evaluate(() => {
    const canvas = document.createElement('canvas');
    canvas.width = 1280;
    canvas.height = 800;
    const ctx = canvas.getContext('2d');
    ctx.fillStyle = '#13625c';
    ctx.fillRect(0, 0, canvas.width, canvas.height);
    return canvas.toDataURL('image/jpeg').split(',')[1];
  });
  const host = { inputs: [], frame: 'image', revision: '42', confirmations: [], disconnects: 0 };
  await page.route('**/*', async route => {
    const request = route.request();
    const url = new URL(request.url());
    assert.equal(url.origin, origin);
    assert.equal(url.search, '');
    if (assets.has(url.pathname)) {
      assert.equal(request.method(), 'GET');
      return route.fulfill({ path: path.join(__dirname, '../tools/phone', assets.get(url.pathname)) });
    }
    assert.equal(request.method(), 'POST');
    const auth = request.headers().authorization;
    const revision = request.headers()['x-jwm-frame'];
    if (url.pathname !== '/frame') assert.equal(revision, undefined);
    if (url.pathname === '/pair') {
      assert.equal(auth, undefined);
      if (request.postDataJSON().pin !== '01234567') return route.fulfill({ status: 401 });
      return route.fulfill({ json: {
        token: 'test-grant', allow_input: control, relayed: control, session_seconds: 1800, idle_seconds: 90,
      } });
    }
    assert.equal(auth, 'Bearer test-grant');
    switch (url.pathname) {
      case '/frame':
        host.confirmations.push(revision);
        if (host.frame === 'offline') return route.abort('connectionreset');
        if (host.frame !== 'unchanged') {
          const body = host.frame === 'corrupt' ? 'broken' : Buffer.from(jpeg, 'base64');
          host.frame = 'unchanged';
          const headers = host.revision ? { 'X-JWM-Frame': host.revision } : {};
          return route.fulfill({ contentType: 'image/jpeg', body, headers });
        }
        break;
      case '/input':
        host.inputs.push(request.postDataJSON());
        if (host.holdInput) await host.holdInput;
        break;
      case '/disconnect':
        host.disconnects++;
        break;
      default:
        assert.fail('Unexpected phone request');
    }
    return route.fulfill({ status: 204 });
  });
  return host;
}

async function checkLayout(page) {
  const overflow = await page.evaluate(() => {
    const clipped = [...document.querySelectorAll('.toolbar button')].filter(button => {
      const box = button.getBoundingClientRect();
      return box.width < 1 || box.left < 0 || box.right > innerWidth || box.bottom > innerHeight;
    });
    return document.documentElement.scrollWidth > innerWidth || clipped.length > 0;
  });
  assert.equal(overflow, false, 'Phone toolbar does not fit the viewport');
}

async function checkGestures(page, host, control) {
  // Exercise native two-contact delivery, capture and cancellation. The
  // paired 1280 × 800 desktop is letterboxed in this landscape viewport.
  const client = await page.context().newCDPSession(page);
  const touch = (type, points = []) => client.send('Input.dispatchTouchEvent', {
    type, touchPoints: points.map(([x, y], id) => ({ x, y, id })),
  });
  const pair = (x, y, span) => [[x - span / 2, y], [x + span / 2, y]];
  async function gesture(from, to) {
    await touch('touchStart', from);
    await touch('touchMove', to);
    await touch('touchEnd');
  }
  const stage = await page.locator('#stage').boundingBox();
  const width = stage.height * 1.6;
  assert(width < stage.width);
  const cx = stage.x + stage.width / 2, cy = stage.y + stage.height / 2;
  const x = Math.round(cx + width * .12), y = Math.round(cy + stage.height * .08);
  const initial = host.inputs.length;
  const box = () => page.locator('#screen').boundingBox();
  const close = (actual, expected) => assert(Math.abs(actual - expected) < .01,
    `expected ${expected}, got ${actual}`);

  // Zoom at an off-center point and translate at once. The same pixel
  // must stay under the midpoint and a later tap must target that pixel.
  await gesture(pair(x, y, 60), pair(x + 22, y + 14, 120));
  assert.equal(await page.innerText('#magnification'), '200%');
  assert.equal(await page.getAttribute('#zoom', 'aria-pressed'), 'true');
  assert.equal(await page.evaluate(() => visualViewport.scale), 1);
  await checkLayout(page);
  const rect = await box();
  close(rect.width, 2 * stage.width);
  close(rect.x + rect.width / 2 + 2 * (x - cx), x + 22);
  close(rect.y + rect.height / 2 + 2 * (y - cy), y + 14);
  if (control) {
    await page.clock.runFor(600);
    await Promise.all([page.waitForResponse('**/input'), page.touchscreen.tap(x + 22, y + 14)]);
    const tap = host.inputs[initial];
    assert.equal(tap.type, 'tap');
    close(tap.x, .62);
    close(tap.y, .58);
  }
  // A zoomed control session pans with two fingers. View-only can use one.
  const contacts = dx => control ? pair(cx + dx, cy, 80) : [[cx + dx, cy]];
  await gesture(contacts(0), contacts(20));
  close((await box()).x, rect.x + 20);
  await gesture(pair(cx, cy, 32), pair(cx, cy, 240));
  assert.equal(await page.innerText('#magnification'), '500%');
  await gesture(pair(cx, cy, 240), pair(cx, cy, 32));
  assert.equal(await page.getAttribute('#zoom', 'aria-pressed'), 'false');
  close((await box()).x, stage.x);
  close((await box()).width, stage.width);

  // Never turn two-finger motion into a click on lift or long-press.
  // Losing focus with a pending pair invalidates both captured contacts.
  await touch('touchStart', pair(cx, cy, 60));
  await page.evaluate(() => window.dispatchEvent(new Event('blur')));
  await touch('touchMove', pair(cx, cy, 120));
  await touch('touchEnd');
  assert.equal(await page.getAttribute('#zoom', 'aria-pressed'), 'false');
  await gesture(pair(cx, cy, 60), pair(cx, cy, 180));
  assert.equal(await page.innerText('#magnification'), '300%');
  await page.tap('#zoom');
  close((await box()).width, stage.width);
  const swipe = () => gesture(pair(cx, cy + 18, 70), pair(cx, cy - 18, 70));
  if (control) {
    await Promise.all([page.waitForResponse('**/input'), swipe()]);
    assert.deepEqual(host.inputs.slice(initial).map(input => input.type), ['tap', 'scroll']);
    assert.equal(host.inputs.at(-1).dy, 1);
    close(host.inputs.at(-1).x, .5);
    // A second finger during a drag releases the desktop button exactly
    // once. Cancelling the pair leaves neither a click nor pending motion.
    const seen = kind => page.waitForResponse(response => response.url() === origin + '/input'
      && response.request().postDataJSON().type === kind);
    await touch('touchStart', [[cx - 40, cy]]);
    await Promise.all([seen('move'), touch('touchMove', [[cx - 30, cy]])]);
    await Promise.all([seen('release'), touch('touchStart', pair(cx, cy, 60))]);
    await touch('touchCancel');
    await page.touchscreen.tap(stage.x + 10, cy); // letterbox
    assert.deepEqual(host.inputs.slice(initial + 2).map(input => input.type), ['down', 'move', 'release']);

    // A connection loss keeps the last good view but revokes the fingers
    // that were on it. Moving those contacts must do nothing on recovery.
    await touch('touchStart', pair(cx, cy, 60));
    await touch('touchMove', pair(cx, cy, 120));
    await page.clock.runFor(50);
    assert.equal(await page.innerText('#magnification'), '200%');
    host.frame = 'offline';
    await page.clock.fastForward(1000);
    await page.locator('body[data-state=retrying] #retry').waitFor();
    assert.equal(await page.isDisabled('#zoom'), true);
    host.frame = 'image';
    await page.clock.fastForward(1000);
    await page.locator('body[data-state=connected]').waitFor();
    await touch('touchMove', pair(cx, cy, 180));
    await touch('touchEnd');
    assert.equal(await page.innerText('#magnification'), '200%');
    assert.equal(host.inputs.length, initial + 5);
    await page.tap('#zoom');
  } else {
    await swipe();
    assert.deepEqual(host.inputs, []);
  }
  assert.equal(await page.getAttribute('#zoom', 'aria-pressed'), 'false');
  await client.detach();
}

async function checkRecovery(page, host) {
  // Queue a second tap behind an in-flight tap. Losing the picture must
  // discard that queued action even if the first request eventually succeeds.
  let release;
  host.holdInput = new Promise(resolve => { release = resolve; });
  await Promise.all([page.waitForRequest('**/input'), page.tap('#screen')]);
  await page.tap('#screen');
  // The clock is paused so the automatic backoff cannot mask a broken Retry button.
  host.frame = 'offline';
  await page.clock.fastForward(1000);
  await page.locator('body[data-state=retrying] #retry').waitFor();
  const accepted = page.waitForResponse('**/input');
  release();
  await accepted;
  const stage = await page.locator('#stage').boundingBox();
  await page.touchscreen.tap(stage.x + stage.width / 4, stage.y + stage.height / 2);
  host.frame = 'unchanged';
  const [response] = await Promise.all([page.waitForResponse('**/frame'), page.tap('#retry')]);
  assert.equal(response.status(), 204);
  await page.locator('#retry:enabled').waitFor();
  assert.equal(await page.isDisabled('[data-key=Enter]'), true);
  assert.notEqual(await page.getAttribute('body', 'data-state'), 'connected',
    'An unchanged response must not authorize control over a stale image');
  host.frame = 'image';
  await page.tap('#retry');
  await page.locator('body[data-state=connected]').waitFor();
  assert.deepEqual(host.confirmations, ['0', '42', '0', '0'], 'A retry must ask for a fresh image');
  await Promise.all([page.waitForResponse('**/input'), page.tap('[data-key=Enter]')]);
  assert.deepEqual(host.inputs.map(action => action.type), ['tap', 'key'], 'Stale input replayed');
  assert.equal(host.inputs[1].key, 'Enter');
  await page.tap('#details');
  assert.equal(await page.innerText('#remaining'), '29:59');
  await page.tap('#close-info');
}

async function checkConfirmations(page, host) {
  // Unchanged responses preserve the last decoded revision. Missing or malformed
  // revisions and failed decodes must request a full image on the next poll.
  async function poll(frame, revision) {
    host.frame = frame;
    host.revision = revision;
    await Promise.all([page.waitForResponse('**/frame'), page.clock.fastForward(1000)]);
    await page.locator('#retry:enabled').waitFor({ state: 'attached' });
  }
  host.confirmations.length = 0;
  await poll('unchanged');
  await poll('image', '4294967296');
  await poll('image');
  await poll('image', '43');
  await poll('corrupt', '44');
  assert.equal(await page.isVisible('#retry'), true);
  await poll('image', '44');
  await page.locator('body[data-state=connected]').waitFor();
  assert.deepEqual(host.confirmations, ['42', '42', '0', '0', '43', '0']);
}

async function exercise(browser, control) {
  const page = await browser.newPage({
    isMobile: true, hasTouch: true, locale: 'zh-CN', colorScheme: control ? 'dark' : 'light',
    viewport: { width: 320, height: 568 }, serviceWorkers: 'block',
  });
  page.setDefaultTimeout(5000);
  const errors = [];
  page.on('pageerror', error => errors.push(error.message));
  if (control) {
    const start = Date.UTC(2026, 0, 1);
    await page.clock.install({ time: start });
    await page.clock.pauseAt(start + 10000);
  }
  const host = await mockDesktop(page, control);
  await page.goto(origin);
  await page.fill('#pin', '11111111');
  await page.tap('#connect');
  await page.locator('#pair-error:not(:empty)').waitFor();
  await page.locator('#connect:enabled').waitFor();
  assert.equal(await page.inputValue('#pin'), '');
  await page.fill('#pin', '01234567');
  await page.tap('#connect');
  await page.locator('body[data-state=connected] #screen').waitFor();
  await checkLayout(page);
  assert.equal(await page.isVisible('#controls'), control);
  await page.tap('#details');
  await page.locator('#session-info[open]').waitFor();
  assert.equal(await page.innerText('#access'), control ? '可控制' : '仅查看');
  assert.equal(await page.innerText('#route'), control ? '公网中继' : '直连');
  assert.match(await page.innerText('#resolution'), /1280\s*×\s*800/);
  assert.match(await page.innerText('#remaining'), /^(30:00|29:[0-5]\d)$/);
  assert.equal(await page.isVisible('#control-help'), control);
  assert.equal(await page.isVisible('#view-help'), !control);
  assert.equal(await page.isChecked('#save-data'), false);
  if (!control) {
    await page.tap('label[for=save-data]');
    assert.equal(await page.isChecked('#save-data'), true);
  }
  await page.tap('#close-info');
  if (!control) {
    // Let one pre-existing timer run, then measure an entire low-data interval.
    const first = (await page.waitForResponse('**/frame')).request();
    const next = (await page.waitForResponse('**/frame')).request();
    assert(next.timing().startTime - first.timing().startTime >= 475, 'Polling still at full rate');
  }
  await page.tap('#zoom');
  assert.equal(await page.getAttribute('#zoom', 'aria-pressed'), 'true');
  assert.equal(await page.innerText('#magnification'), '250%');
  await checkLayout(page);
  await page.tap('#zoom');
  await page.setViewportSize({ width: 568, height: 320 });
  await checkLayout(page);
  await page.tap('#details');
  assert.equal(await page.isChecked('#save-data'), !control);
  await page.keyboard.press('Escape');
  await page.locator('#session-info').waitFor({ state: 'hidden' });
  if (control) {
    await checkRecovery(page, host);
    await checkConfirmations(page, host);
  } else {
    await page.tap('#screen');
  }
  await checkGestures(page, host, control);
  await Promise.all([page.waitForResponse('**/disconnect'), page.tap('#disconnect')]);
  await page.locator('body[data-state=ended]').waitFor();
  assert.equal(host.disconnects, 1);
  if (!control) assert.deepEqual(host.inputs, [], 'View-only phone sent input');
  assert.equal(await page.getAttribute('#screen', 'src'), null);
  assert.deepEqual(await page.evaluate(() => [localStorage.length, sessionStorage.length]), [0, 0]);
  assert.deepEqual(errors, []);
  await page.close();
  console.log('Phone browser passed', control ? 'relay control and recovery' : 'direct view-only and data saving');
}

(async () => {
  const browser = await chromium.launch({ executablePath: process.env.CHROMIUM_PATH });
  try {
    for (const control of [false, true]) await exercise(browser, control);
  } finally {
    await browser.close();
  }
})().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
