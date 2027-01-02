#!/usr/bin/env node
// Run with Playwright 1.45+ and Chromium installed: node scripts/test-remote-phone-browser.cjs
// Pass --webkit to run the portable touch controls test on WebKit without CDP.
// PLAYWRIGHT_MODULE and CHROMIUM_PATH optionally select the module and browser.
// All requests are intercepted. No desktop, credentials or live service required.
const assert = require('node:assert/strict');
const path = require('node:path');
const { chromium, webkit } = require(process.env.PLAYWRIGHT_MODULE || 'playwright');

const origin = 'https://phone.invalid';
const assets = new Map([['/', 'index.html'], ['/connect', 'index.html'],
  ['/connect/', 'index.html'], ['/phone.css', 'phone.css'], ['/phone.js', 'phone.js'], ['/media.js', 'media.js'],
  ['/direct.js', 'direct.js'],
  ...['transfer.js', 'app.webmanifest', 'offline.js', 'icon-192.png', 'icon-512.png'].map(asset => ['/' + asset, asset])]);

async function mockDesktop(page, control) {
  // Use a genuine JPEG so that the page must decode the image before accepting input.
  const jpeg = await page.evaluate(() => {
    const canvas = document.createElement('canvas');
    canvas.width = 1280;
    canvas.height = 800;
    const ctx = canvas.getContext('2d');
    ctx.fillStyle = '#13625c';
    ctx.fillRect(0, 0, canvas.width, canvas.height);
    // Distinct monitor halves make leakage in a cropped preview observable.
    ctx.fillStyle = '#ad3144';
    ctx.fillRect(640, 0, 640, canvas.height);
    return canvas.toDataURL('image/jpeg').split(',')[1];
  });
  const host = { inputs: [], frame: 'image', revision: '42', confirmations: [], saving: [], reading: [], disconnects: 0 };
  await page.route('**/*', async route => {
    const request = route.request();
    const url = new URL(request.url());
    assert.equal(url.origin, origin);
    assert.equal(url.search, '');
    // WebKit exposes the page's own local JPEG blob to Playwright.
    if (url.protocol === 'blob:') return route.continue();
    if (assets.has(url.pathname)) {
      assert.equal(request.method(), 'GET');
      return route.fulfill({ path: path.join(__dirname, '../tools/phone', assets.get(url.pathname)) });
    }
    assert.equal(request.method(), 'POST');
    const auth = request.headers().authorization;
    const revision = request.headers()['x-jwm-frame'];
    const saving = request.headers()['x-jwm-data-saver'];
    const layout = request.headers()['x-jwm-layout'];
    const detail = request.headers()['x-jwm-detail'];
    const reading = request.headers()['x-jwm-reading'];
    if (reading !== undefined) {
      assert.equal(reading, '1');
      assert.equal(url.pathname, '/frame');
      assert.equal(host.cursorlessReading, true);
    }
    if (detail !== undefined) {
      assert.equal(detail, '1');
      assert.equal(url.pathname, '/frame');
      assert.equal(saving, undefined);
      assert(host.detailImage, 'Only request detail from a capable host');
    }
    if (layout != null) {
      assert.equal(layout, '1');
      assert(host.layout?.schema_version === 1 && ['/frame', '/input', '/stream', '/direct'].includes(url.pathname));
    }
    if (url.pathname !== '/frame') {
      assert.equal(revision, undefined);
      assert.equal(saving, undefined);
    }
    if (url.pathname === '/pair') {
      assert.equal(auth, undefined);
      if (request.postDataJSON().pin !== '01234567') return route.fulfill({ status: 401 });
      return route.fulfill({ json: {
        token: 'test-grant', allow_input: control, relayed: control, session_seconds: 1800, idle_seconds: 90,
        remembered: host.remembered, services: host.services, layout: host.layout, jwm_shortcuts: host.shortcuts,
        horizontal_scroll: host.horizontalScroll, jwm_swipes: host.swipes, cursorless_reading: host.cursorlessReading,
        text_limit: host.textLimit, unicode_input: host.unicode, zoom_detail: !!host.detailImage, video: host.video,
        input_batch: host.inputBatch, middle_click: host.middleClick, monitor_video: host.monitorVideo,
        direct_video_pause: host.directVideoPause,
      } });
    }
    assert.equal(auth, 'Bearer test-grant');
    switch (url.pathname) {
      case '/frame':
        host.confirmations.push(revision);
        host.saving.push(saving);
        host.reading.push(reading === '1');
        if (host.holdFrame) await host.holdFrame;
        if (host.frame === 'offline') return route.abort('connectionreset');
        if (host.frame !== 'unchanged' || (host.resendOnReset && revision === '0')) {
          const body = host.frame === 'corrupt' ? 'broken' : Buffer.from(detail ? host.detailImage : jpeg, 'base64');
          host.frame = 'unchanged';
          const headers = host.revision ? { 'X-JWM-Frame': host.revision } : {};
          return route.fulfill({ contentType: 'image/jpeg', body, headers });
        }
        break;
      case '/input':
        host.inputs.push(request.postDataJSON());
        if (host.holdInput) await host.holdInput;
        if (host.viewOnly) return route.fulfill({ status: 403 });
        if (host.rejectInput) return route.fulfill({ status: 422 });
        if (host.dropInput) {
          host.dropInput = false;
          return route.abort('connectionreset');
        }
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
  const overflow = await page.evaluate(width => {
    const clipped = [...document.querySelectorAll('.toolbar button, #controls button, #tool-row button')].filter(button => {
      if (!button.getClientRects().length) return false;
      const box = button.getBoundingClientRect();
      // The pressed-state transform momentarily shrinks the painted button.
      return button.offsetWidth < 44 || button.offsetHeight < 44
        || box.left < 0 || box.right > width || box.bottom > innerHeight
        || button.scrollWidth > button.clientWidth;
    });
    // Mobile Chromium can silently widen the layout viewport and scale down
    // the whole page, including every 44 px touch target.
    if (visualViewport.scale !== 1 || innerWidth !== width || document.documentElement.scrollWidth > width) {
      return ['viewport', width, innerWidth, document.documentElement.scrollWidth];
    }
    return clipped.map(b => [b.id || b.dataset.key || b.textContent, b.offsetWidth, b.offsetHeight, b.scrollWidth]);
  }, page.viewportSize().width);
  assert.deepEqual(overflow, [], `Controls must fit with 44 px targets at ${JSON.stringify(page.viewportSize())}`);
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
  // A fresh two-finger parallel stroke while zoomed pans the local viewport
  // without needing sticky pan mode, showing the overview map transiently.
  assert.equal(await page.isVisible('#pan-view'), control);
  if (control) {
    await touch('touchStart', pair(x + 22, y + 14, 80));
    await touch('touchMove', pair(x + 22, y + 38, 80));
    await page.clock.runFor(32);
    await page.locator('#pan-map').waitFor();
    const panned = await box();
    close(panned.y, rect.y + 24);
    await touch('touchEnd');
    assert.equal(await page.isVisible('#pan-map'), false);
    assert.equal(host.inputs.length, initial + 1);
    // Pan back so the sticky-pan assertions below start from the same rect.
    await gesture(pair(x + 22, y + 38, 80), pair(x + 22, y + 14, 80));
    close((await box()).y, rect.y);
    assert.equal(await page.innerText('#pan-view'), '平移');
    await page.tap('#pan-view');
    assert.equal(await page.innerText('#pan-view'), '平移中');
    assert.equal(await page.isDisabled('#pad-drag'), true);
  }
  await gesture([[cx, cy]], [[cx + 20, cy]]);
  close((await box()).x, rect.x + 20);
  if (control) {
    await gesture(pair(cx, cy, 80), pair(cx - 20, cy, 80));
    close((await box()).x, rect.x);
    await page.touchscreen.tap(cx, cy);
    assert.equal(await page.getAttribute('#pan-view', 'aria-pressed'), 'true');
    assert.equal(host.inputs.length, initial + 1);
    await page.tap('#pan-view');
    assert.equal(await page.getAttribute('#pan-view', 'aria-pressed'), 'false');
    assert.equal(await page.isDisabled('#pad-drag'), false);
    const [single] = await Promise.all([page.waitForResponse('**/input'),
      gesture([[x + 22, y + 14]], [[x + 23, y - 36]])]);
    const wheel = single.request().postDataJSON();
    assert.equal(wheel.type, 'scroll');
    assert.equal(wheel.dy, 2);
    close(wheel.x, .62);
    close(wheel.y, .58);
    assert.deepEqual(await box(), rect);
  }
  await gesture(pair(cx, cy, 32), pair(cx, cy, 240));
  assert.equal(await page.innerText('#magnification'), '500%');
  await gesture(pair(cx, cy, 240), pair(cx, cy, 32));
  assert.equal(await page.getAttribute('#zoom', 'aria-pressed'), 'false');
  assert.equal(await page.isVisible('#pan-view'), false);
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
  // An old host has no horizontal capability. Do not turn a little
  // vertical drift during a sideways swipe into a vertical wheel event.
  await gesture(pair(cx, cy, 70), pair(cx + 90, cy + 32, 70));
  if (control) {
    await Promise.all([page.waitForResponse('**/input'), swipe()]);
    assert.deepEqual(host.inputs.slice(initial).map(input => input.type), ['tap', 'scroll', 'scroll']);
    assert.equal(host.inputs.at(-1).dy, 1);
    close(host.inputs.at(-1).x, .5);
    // A second finger during a drag releases the desktop button exactly
    // once. Cancelling the pair leaves neither a click nor pending motion.
    const seen = kind => page.waitForResponse(response => response.url() === origin + '/input'
      && response.request().postDataJSON().type === kind);
    await page.tap('#pad-drag');
    await touch('touchStart', [[cx - 40, cy]]);
    await page.clock.runFor(60);
    await Promise.all([seen('move'), touch('touchMove', [[cx - 30, cy]])]);
    await Promise.all([seen('release'), touch('touchStart', pair(cx, cy, 60))]);
    await touch('touchCancel');
    await page.touchscreen.tap(stage.x + 10, cy); // letterbox
    assert.deepEqual(host.inputs.slice(initial + 3).map(input => input.type), ['down', 'move', 'release']);

    // A connection loss revokes the fingers on the last good view.
    // Moving those contacts must do nothing on recovery.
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
    assert.equal(host.inputs.length, initial + 6);
    await page.tap('#zoom');
  } else {
    await swipe();
    assert.deepEqual(host.inputs, []);
  }
  assert.equal(await page.getAttribute('#zoom', 'aria-pressed'), 'false');
  await client.detach();
}

async function checkTouchScrolling(browser) {
  const page = await browser.newPage({ isMobile: true, hasTouch: true, viewport: { width: 844, height: 390 } });
  page.setDefaultTimeout(5000);
  const errors = [];
  page.on('pageerror', error => errors.push(error.message));
  const start = Date.UTC(2026, 0, 1);
  await page.clock.install({ time: start });
  await page.clock.pauseAt(start + 10000);
  const host = await mockDesktop(page, true);
  host.horizontalScroll = true;
  host.shortcuts = [{ title: '常用', items: [
    { id: 'next_tag', label: '下一区' }, { id: 'show_desktop', label: '桌面' },
  ] }];
  host.swipes = { threshold: 60, bindings: [
    { fingers: 3, direction: 'left', action: 'next_tag' }, // custom, reversed direction
    { fingers: 3, direction: 'up', action: 'unlisted' },
    { fingers: 4, direction: 'down', action: 'show_desktop' },
  ] };
  await page.goto(origin);
  await page.fill('#pin', '01234567');
  await page.tap('#connect');
  await page.locator('body[data-state=connected] #screen').waitFor();
  const client = await page.context().newCDPSession(page);
  const touch = (type, points = []) => client.send('Input.dispatchTouchEvent', {
    type, touchPoints: points.map(([x, y], id) => ({ x, y, id })),
  });
  const stage = await page.locator('#picture').boundingBox();
  const x = stage.x + stage.width / 2, y = stage.y + stage.height / 2;
  const pair = (dy = 0, dx = 0, span = 80) => [[x + dx - span / 2, y + dy], [x + dx + span / 2, y + dy]];
  const move = async points => {
    // Chromium can acknowledge a touch before dispatching its coalesced
    // pointer moves. Advance the application clock only after delivery.
    await page.evaluate(() => {
      window.moved = new Promise(resolve => addEventListener('pointermove', () => resolve(true), { once: true }));
    });
    await touch('touchMove', points);
    await page.waitForFunction(() => window.moved);
    await page.clock.runFor(32);
  };
  const seen = predicate => page.waitForResponse(r => r.url().endsWith('/input') && predicate(r.request().postDataJSON()));
  const scroll = (axis, ticks) => seen(action => action.type === 'scroll' && action[axis] === ticks);

  // Tiny parallel drift is quiet. A short stroke with changing finger
  // spacing is already useful. Lock its direction and its desktop target.
  await touch('touchStart', pair());
  await move(pair(-7, 1, 86));
  assert.deepEqual(host.inputs, []);
  await Promise.all([scroll('dy', 1), move(pair(-14, 2, 92))]);
  await move(pair(-32, 28, 126));
  await Promise.all([scroll('dy', 1), move(pair(-41, 54, 140))]);
  await move(pair(-34, 60, 130));
  await Promise.all([scroll('dy', -1), move(pair(-27, 62, 120))]);
  await touch('touchEnd');
  assert.deepEqual(host.inputs, [1, 1, -1].map(dy => ({ type: 'scroll', x: .5, y: .5, dy })));
  assert.equal(await page.getAttribute('#zoom', 'aria-pressed'), 'false');

  // Preserve a fast stroke across the per-request bound, including its
  // final frame if the first finger lifts before requestAnimationFrame.
  await touch('touchStart', pair(0, 105));
  await touch('touchMove', pair(0, -105));
  await Promise.all([scroll('dx', 3), touch('touchEnd')]);
  assert.deepEqual(host.inputs.slice(3).map(a => a.dx), [5, 3]);
  await touch('touchStart', pair());
  await Promise.all([scroll('dx', -1), move(pair(3, 20))]);
  await touch('touchEnd');
  // Both fingers move right, one by 3px and the other by 27px.
  // This changes their span more than their midpoint but is still a swipe.
  await touch('touchStart', pair());
  await Promise.all([scroll('dx', -1), move(pair(0, 15, 104))]);
  await touch('touchEnd');
  assert.equal(await page.getAttribute('#zoom', 'aria-pressed'), 'false');
  // With one thumb nearly stationary, wait for a deliberate pinch.
  const anchored = host.inputs.length;
  await touch('touchStart', pair());
  await move(pair(0, 13, 104));
  await move(pair(0, 20, 120));
  await touch('touchEnd');
  assert.equal(await page.innerText('#magnification'), '150%');
  assert.equal(host.inputs.length, anchored);
  await page.tap('#zoom');

  // A slow relay sees the first tick immediately. Merge only adjacent
  // ticks, and leave the reversal and subsequent tap in order.
  const blocked = host.inputs.length;
  let release;
  host.holdInput = new Promise(resolve => { release = resolve; });
  await touch('touchStart', pair());
  await Promise.all([page.waitForRequest('**/input'), move(pair(-13))]);
  for (const dy of [-42, -70, -98, -126, -105]) await move(pair(dy));
  await touch('touchEnd');
  await page.touchscreen.tap(x, y);
  assert.equal(host.inputs.length, blocked + 1);
  const tapped = seen(input => input.type === 'tap');
  release();
  await tapped;
  host.holdInput = null;
  assert.deepEqual(host.inputs.slice(blocked).map(a => a.dy ?? a.type), [1, 4, -1, 'tap']);

  // The leading finger crosses the tap threshold just before the second
  // one touches down. Neither a remote press nor a long press may escape.
  const staggered = host.inputs.length;
  await touch('touchStart', [[x - 40, y + 10]]);
  await move([[x - 40, y]]);
  await touch('touchStart', pair());
  await page.clock.runFor(600);
  await Promise.all([scroll('dy', 1), move(pair(-20))]);
  await touch('touchEnd');
  assert.deepEqual(host.inputs.slice(staggered).map(a => a.type), ['scroll']);

  // A short single-finger swipe starts after the grace period or flushes
  // on lift. Never press a button, move the target, or switch axes.
  for (const wait of [false, true]) {
    const start = host.inputs.length;
    await touch('touchStart', [[x, y]]);
    await move([[x, y + 13]]);
    assert.equal(host.inputs.length, start);
    if (wait) {
      await Promise.all([scroll('dy', -1), page.clock.runFor(30)]);
      await Promise.all([scroll('dy', -2), move([[x + 85, y + 75]])]);
      await Promise.all([scroll('dy', 1), move([[x + 90, y + 61]])]);
      await touch('touchEnd');
    } else await Promise.all([scroll('dy', -1), touch('touchEnd')]);
    assert.deepEqual(host.inputs.slice(start), (wait ? [-1, -2, 1] : [-1])
      .map(dy => ({ type: 'scroll', x: .5, y: .5, dy })));
  }
  await touch('touchStart', [[x, y]]);
  await Promise.all([scroll('dx', 2), move([[x - 45, y + 1]])]);
  await touch('touchEnd');
  const cancelled = host.inputs.length;
  await touch('touchStart', [[x, y]]);
  await move([[x + 13, y]]);
  await touch('touchCancel');
  await page.clock.runFor(600);
  assert.equal(host.inputs.length, cancelled);

  // Only an explicit drag presses the left button. The next stroke scrolls.
  await page.tap('#pad-drag');
  await touch('touchStart', [[x, y]]);
  await Promise.all([seen(a => a.type === 'move'), move([[x, y - 20]])]);
  const lens = await page.locator('#loupe').boundingBox();
  assert(lens && lens.y + lens.height < y - 20);
  assert(await page.locator('#loupe canvas').evaluate(canvas => canvas.width > 0));
  await Promise.all([seen(a => a.type === 'up'), touch('touchEnd')]);
  assert.equal(await page.isVisible('#loupe'), false);
  assert.equal(await page.locator('#loupe canvas').evaluate(canvas => canvas.width), 0);
  assert.equal(await page.getAttribute('#pad-drag', 'aria-pressed'), 'false');
  await touch('touchStart', [[x, y]]);
  await Promise.all([scroll('dy', 1), move([[x, y - 20]])]);
  await touch('touchEnd');
  assert.deepEqual(host.inputs.slice(cancelled).map(a => a.type), ['down', 'move', 'up', 'scroll']);

  // Keep the crosshair and magnification stationary when scrolling on
  // the pad, even when the picture occupies only part of the screen.
  await page.setViewportSize({ width: 390, height: 844 });
  await page.tap('#pointer-mode');
  await page.tap('#zoom');
  const pad = await page.locator('#pad-area').boundingBox();
  const view = () => page.locator('#viewport').boundingBox();
  const before = await view();
  const contacts = dy => [140, 230].map(x => [x, pad.y + pad.height / 2 + dy]);
  await touch('touchStart', contacts(0));
  await Promise.all([scroll('dy', -1), move(contacts(18))]);
  await touch('touchEnd');
  assert.deepEqual(host.inputs.at(-1), { type: 'scroll', x: .5, y: .5, dy: -1 });
  assert.deepEqual(await view(), before);
  await page.tap('#zoom');
  await page.tap('#pointer-mode');
  await page.setViewportSize({ width: 844, height: 390 });
  await page.tap('#details');
  await page.tap('#gesture-help');
  assert.match(await page.innerText('#swipe-help'), /3 指.*← 下一区/);
  assert.doesNotMatch(await page.innerText('#swipe-help'), /unlisted/);
  await page.tap('#close-info');

  // Use only bindings announced for this desktop. Never commit on an
  // update, a short stroke, a diagonal, a pullback or cancellation.
  const multiple = (n, dx = 0, dy = 0) => Array.from({ length: n },
    (_, i) => [x + dx + (i - (n - 1) / 2) * 40, y + dy]);
  const initial = host.inputs.length;
  for (const [dx, dy] of [[-45, 0], [-80, 74], [0, -80], [80, 0]]) {
    await touch('touchStart', multiple(3));
    await move(multiple(3, dx, dy));
    await touch('touchEnd');
  }
  for (const cancel of [true, false]) {
    await touch('touchStart', multiple(3));
    await move(multiple(3, -75));
    assert.match(await page.innerText('#swipe-preview'), /下一区/);
    if (!cancel) await move(multiple(3, -8));
    await touch(cancel ? 'touchCancel' : 'touchEnd');
    assert.equal(await page.isVisible('#swipe-preview'), false);
  }
  assert.equal(host.inputs.length, initial);
  for (const [n, dx, dy] of [[3, -65, 0], [4, 0, 80]]) {
    await touch('touchStart', multiple(n));
    await page.clock.runFor(600);
    await move(multiple(n, dx, dy));
    assert.equal(await page.isVisible('#swipe-preview'), true);
    await Promise.all([seen(a => a.type === 'jwm'), touch('touchEnd')]);
  }
  assert.deepEqual(host.inputs.slice(initial), [
    { type: 'jwm', action: 'next_tag' }, { type: 'jwm', action: 'show_desktop' },
  ]);

  // A fast stroke must not consume the next toolbar tap. Let Chromium
  // deliver native events here without stepping the clock between moves.
  await page.tap('#zoom');
  const zoomed = await view();
  const stroke = async dy => {
    await touch('touchStart', [[x, y]]);
    await touch('touchMove', [[x, y + dy]]);
    await touch('touchEnd');
  };
  await Promise.all([scroll('dy', -3), stroke(86)]);
  assert.deepEqual(await view(), zoomed);
  const afterScroll = host.inputs.length;
  await page.tap('#pan-view');
  assert.equal(await page.getAttribute('#pan-view', 'aria-pressed'), 'true');
  await stroke(-86);
  assert.equal((await view()).y, zoomed.y - 86);
  const map = await page.locator('#overview').boundingBox();
  assert(map && map.width > 44 && map.height > 44);
  const region = () => page.locator('#visible-area').boundingBox();
  const original = await region();
  await page.touchscreen.tap(map.x + map.width - 4, map.y + map.height / 2);
  assert((await view()).x < zoomed.x);
  assert((await region()).x > original.x);
  await page.press('#pan-map', 'ArrowLeft');
  await page.press('#pan-map', 'Enter');
  assert.deepEqual(await view(), zoomed);
  await touch('touchStart', [[map.x + map.width / 2, map.y + map.height / 2]]);
  await move([[map.x + map.width / 2 - 20, map.y + map.height / 2]]);
  await touch('touchEnd');
  assert((await view()).x > zoomed.x);
  await page.tap('#pan-view');
  assert.equal(await page.isVisible('#pan-map'), false);
  assert.equal(await page.locator('#overview').evaluate(canvas => canvas.width), 0);
  assert.equal(await page.getAttribute('#pan-view', 'aria-pressed'), 'false');
  assert.equal(host.inputs.length, afterScroll);
  await Promise.all([scroll('dy', 3), stroke(-86)]);
  await page.tap('#pointer-mode');
  assert.equal(await page.getAttribute('#pointer-mode', 'aria-pressed'), 'true');
  assert.equal(await page.isVisible('#pan-view'), false);
  assert.deepEqual(errors, []);
  await client.detach();
  await page.close();
  console.log('Phone gestures passed axis lock, reversal, slow relay, zoomed trackpad and configured JWM swipes');
}

// Model an IME that moves and shrinks only the visual viewport, leaving
// the layout viewport at full height. Restore native metrics after use.
async function keyboardOverlay(page, height, offsetTop = 0) {
  await page.evaluate(({ height, offsetTop }) => {
    const view = visualViewport;
    for (const [key, value] of Object.entries({ height, offsetTop })) {
      if (height) Object.defineProperty(view, key, { value, configurable: true });
      else delete view[key];
    }
    view.dispatchEvent(new Event('resize'));
  }, { height, offsetTop });
}

async function checkTouchDock(browser) {
  const page = await browser.newPage({
    isMobile: true, hasTouch: true, viewport: { width: 390, height: 844 }, serviceWorkers: 'block',
  });
  page.setDefaultTimeout(5000);
  const host = await mockDesktop(page, true);
  host.layout = { schema_version: 1, width: 1280, height: 800, monitors: [
    { name: 'Left', origin: [0, 0], size: [640, 800] },
    { name: 'Right', origin: [640, 0], size: [640, 800] },
  ] };
  host.shortcuts = [{ title: '常用', items: [{ id: 'app_launcher', label: '启动器' }] }];
  host.services = { clipboard: true };
  await page.goto(origin);
  await page.fill('#pin', '01234567');
  const overlay = height => keyboardOverlay(page, height, 32);
  const aboveKeyboard = async (selector, height) => {
    const box = await page.locator(selector).boundingBox();
    assert(box.y >= 32 && box.y + box.height <= 32 + height, selector);
  };
  await overlay(336);
  await aboveKeyboard('#pin', 336);
  await aboveKeyboard('#connect', 336);
  await overlay(0);
  await page.tap('#connect');
  await page.locator('body[data-state=connected] #screen').waitFor();
  await page.tap('#details');
  await page.tap('#transfer-tab');
  await page.focus('#clipboard-text');
  await overlay(240);
  await aboveKeyboard('#clipboard-text', 240);
  await aboveKeyboard('#close-info', 240);
  assert((await page.locator('#clipboard-text').boundingBox()).height >= 44);
  await overlay(0);
  await page.tap('#close-info');

  // Use real touch taps. A cancelled pointerdown can silently swallow the
  // synthesized click on WebKit even though desktop mouse activation works.
  await page.tap('#keyboard');
  await page.locator('#remote[data-typing]').waitFor();
  await page.tap('#more-keys');
  await page.tap('#typing-edit [data-bank="shift"]');
  await Promise.all([page.waitForResponse('**/input'), page.tap('#bank-keys [data-key="Shift+Tab"]')]);
  assert.equal(await page.evaluate(() => document.activeElement.id), 'typing');
  await page.tap('#more-keys');
  await page.tap('#keyboard');
  await page.locator('#remote:not([data-typing])').waitFor();
  await page.evaluate(() => Object.defineProperty(document, 'fullscreenEnabled', { value: false }));
  for (const [trigger, focus] of [['#reading', '#focus-mode'], ['#more-keys', '#typing-edit [aria-pressed=true]'],
    ['#jwm-toggle', '#jwm-groups [aria-pressed=true]']]) {
    await page.locator(trigger).press('Enter');
    await page.locator(focus + ':focus').waitFor();
    await page.keyboard.press('Escape');
    assert.equal(await page.evaluate(() => document.activeElement.id), trigger.slice(1));
  }
  assert.deepEqual(host.inputs, [{ type: 'key', key: 'Shift+Tab' }]);

  await page.tap('#zoom');
  await page.tap('#more-keys');
  await page.tap('#typing-edit [data-bank="shift"]');
  await page.locator('#bank-keys[data-bank="shift"]').waitFor();
  for (const [width, height, side, bottom] of [[568, 320, 0, 0], [680, 324, 44, 21],
    [720, 340, 44, 21], [844, 390, 47, 21], [1024, 1366, 0, 20]]) {
    await page.locator('#remote').evaluate((el, padding) => { el.style.padding = padding; },
      `0 ${side}px ${bottom}px`);
    await page.setViewportSize({ width, height });
    await checkLayout(page);
    const buttons = await page.locator('#remote button:visible').evaluateAll(list =>
      list.map(button => button.getBoundingClientRect().toJSON()));
    assert(buttons.every(r => r.left >= side && r.right <= width - side && r.bottom <= height - bottom));
    if (width === 568) assert.equal((await page.locator('#stage').boundingBox()).y, 0);
  }
  await page.close();
  console.log('Touch keyboard, Shift, safe areas and narrow landscape controls passed');
}

async function checkKeyboardViewport(browser) {
  const page = await browser.newPage({ isMobile: true, hasTouch: true, viewport: { width: 852, height: 393 } });
  page.setDefaultTimeout(5000);
  const host = await mockDesktop(page, true);
  const errors = [];
  page.on('pageerror', e => errors.push(e.message));
  await page.goto(origin);
  await page.fill('#pin', '01234567');
  await page.tap('#connect');
  await page.locator('body[data-state=connected]').waitFor();
  const settle = () => page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
  const picture = () => page.locator('#picture').boundingBox();
  const desktop = async () => {
    const rect = await page.locator('#viewport').boundingBox();
    const width = Math.min(rect.width, rect.height * 1.6), height = width / 1.6;
    return { x: rect.x + (rect.width - width) / 2, y: rect.y + (rect.height - height) / 2, width, height };
  };
  const open = async () => {
    await page.tap('#keyboard');
    await keyboardOverlay(page, 194);
    await settle();
  };
  const close = async () => {
    await page.tap('#keyboard');
    await keyboardOverlay(page, 0);
    await settle();
  };
  const initial = await desktop();
  // Do not crop an overview when there is no recent input target.
  await open();
  assert.equal(await page.getAttribute('#zoom', 'aria-pressed'), 'false');
  await close();
  const focus = async () => {
    const d = await picture();
    await Promise.all([page.waitForResponse('**/input'),
      page.touchscreen.tap(Math.round(d.x + .68 * d.width), Math.round(d.y + .84 * d.height))]);
  };
  await focus();
  await open();
  const visible = await picture(), focused = await desktop();
  const target = host.inputs.at(-1);
  assert.equal(target.type, 'tap');
  assert(Math.abs(focused.height - initial.height) < 1);
  const y = focused.y + focused.height * target.y;
  assert(y > visible.y && y < visible.y + visible.height);
  await close();
  assert.deepEqual(await desktop(), initial);

  // Simulate several IME heights. Clamping a temporary crop must not
  // overwrite the original off-center view when the keyboard closes.
  await page.tap('#zoom');
  await settle();
  const original = await desktop();
  assert.equal(await page.innerText('#magnification'), '250%');
  await focus();
  await open();
  for (const h of [230, 166, 194]) {
    await keyboardOverlay(page, h);
    await settle();
    assert((await desktop()).width <= 5 * (await picture()).width + 1);
  }
  await close();
  const restored = await desktop();
  for (const key of ['x', 'y', 'width', 'height']) assert(Math.abs(original[key] - restored[key]) < .5, key);
  assert.equal(await page.innerText('#magnification'), '250%');
  // An old tap should never pull the user back to an offscreen field.
  await page.focus('#zoom');
  for (let i = 0; i < 6; i++) await page.keyboard.press('ArrowLeft');
  await settle();
  assert(Math.abs((await desktop()).x - (await picture()).x) < .5);
  await open();
  assert(Math.abs((await desktop()).x - (await picture()).x) < .5);
  await page.tap('#zoom');
  assert.equal(await page.getAttribute('#zoom', 'aria-pressed'), 'false');
  assert.equal(await page.evaluate(() => document.activeElement.id), 'typing');
  // A toolbar tap must reach its destination before the keyboard reflows.
  await page.tap('#details');
  await page.locator('#session-info[open]').waitFor();
  assert.deepEqual(host.inputs.map(input => input.type), ['tap', 'tap']);
  assert.deepEqual(errors, []);
  await page.close();
  console.log('Keyboard viewport kept the input visible, restored the crop and accepted first toolbar taps');
}

async function checkThumbControls(browser) {
  const page = await browser.newPage({
    isMobile: true, hasTouch: true, locale: 'zh-CN', viewport: { width: 390, height: 844 },
  });
  page.setDefaultTimeout(5000);
  const start = Date.UTC(2026, 0, 1);
  await page.clock.install({ time: start });
  await page.clock.pauseAt(start + 10000);
  const host = await mockDesktop(page, true);
  const errors = [];
  page.on('pageerror', e => errors.push(e.message));
  await page.goto(origin);
  await page.fill('#pin', '01234567');
  await page.tap('#connect');
  const strip = page.locator('#scroll-area');
  await strip.waitFor();
  const box = selector => page.locator(selector).boundingBox();
  const picture = await box('#picture');
  const area = await strip.boundingBox();
  const bottom = picture.y + (picture.height + picture.width / 1.6) / 2;
  assert(area.y > bottom && area.height >= 100);
  const client = await page.context().newCDPSession(page);
  const x = 260;
  const y = Math.round(area.y + area.height / 2);
  const touch = (type, at) => client.send('Input.dispatchTouchEvent', {
    type, touchPoints: at == null ? [] : [{ x, y: at }],
  });
  await page.touchscreen.tap(x, y);
  await touch('touchStart', y);
  await page.clock.runFor(600);
  await touch('touchEnd');
  await touch('touchStart', y);
  await touch('touchMove', y - 7);
  await touch('touchCancel');
  assert.deepEqual(host.inputs, []);

  // The wheel stays in the original column even after crossing onto
  // the picture. No click, right click or drag is emitted on lift.
  await touch('touchStart', y);
  await Promise.all([page.waitForResponse('**/input'), touch('touchMove', y - 124)]);
  await touch('touchEnd');
  assert.deepEqual(host.inputs, [{ type: 'scroll', x: 2 / 3, y: .5, dy: 5 }]);
  await page.tap('#pad-drag');
  assert(await strip.isHidden());
  await page.touchscreen.tap(x, y);
  assert.equal(host.inputs.length, 1);
  await page.tap('#zoom-in');
  assert(await strip.isVisible());
  await touch('touchStart', y);
  await Promise.all([page.waitForResponse('**/input'), touch('touchMove', y + 20)]);
  await touch('touchEnd');
  assert.equal(host.inputs[1].dy, -1);
  assert(Math.abs(host.inputs[1].x - (.5 + (x - 195) / 585)) < .001);
  await page.tap('#pan-view');
  assert(await strip.isHidden());
  await page.tap('#zoom');
  assert.deepEqual(await box('#picture'), picture);
  await page.tap('#pointer-mode');
  assert(await strip.isHidden());
  await page.tap('#pointer-mode');
  const dock = await box('#key-switches');
  await page.tap('#more-keys');
  assert(await strip.isHidden());
  assert(await page.isHidden('#zoom-in'));
  assert(await page.isVisible('#zoom'));
  assert.deepEqual(await box('#key-switches'), dock);
  await page.tap('#more-keys');
  assert.deepEqual(await strip.boundingBox(), area);

  for (const [width, height] of [[320, 568], [568, 320], [390, 844]]) {
    await page.setViewportSize({ width, height });
    await page.tap('#details');
    const tabs = await box('#session-tabs');
    const done = await box('#close-info');
    assert(tabs.y >= height * .7 && done.width >= 44 && done.height >= 44);
    await page.tap('#gesture-help');
    await page.locator('#session-pages').evaluate(p => { p.scrollTop = p.scrollHeight; });
    assert.deepEqual(await box('#close-info'), done);
    for (const id of ['#transfer-tab', '#devices-tab']) {
      await page.tap(id);
      assert.equal(await page.locator('#session-pages').evaluate(p => p.scrollTop), 0);
      assert.deepEqual(await box('#session-tabs'), tabs);
    }
    await page.tap('#close-info');
    await page.locator('#session-info').waitFor({ state: 'hidden' });
  }
  await page.tap('#edit-line');
  await page.keyboard.insertText('keep this line');
  page.once('dialog', dialog => dialog.dismiss());
  await page.tap('#disconnect');
  assert.equal(host.disconnects, 0);
  await page.tap('#edit-line');
  assert.equal(await page.inputValue('#typing'), 'keep this line');
  await page.locator('#typing').blur();
  page.once('dialog', dialog => dialog.accept());
  await Promise.all([page.waitForResponse('**/disconnect'), page.tap('#disconnect')]);
  assert.equal(host.disconnects, 1);
  assert.equal(host.inputs.length, 2);
  assert.deepEqual(errors, []);
  await client.detach();
  await page.close();
  console.log('Phone thumb scrolling, fixed dock, session tabs and draft protection passed');
}

async function checkZoomLocator(browser, touch) {
  const page = await browser.newPage({ isMobile: true, hasTouch: true, viewport: { width: 390, height: 844 } });
  page.setDefaultTimeout(5000);
  const host = await mockDesktop(page, touch);
  host.layout = { schema_version: 1, width: 1280, height: 800, monitors: [
    { name: 'Left', origin: [0, 0], size: [640, 800] },
    { name: 'Right', origin: [640, 0], size: [640, 800] },
  ] };
  const errors = [];
  page.on('pageerror', e => errors.push(e.message));
  await page.goto(origin);
  await page.fill('#pin', '01234567');
  await page.tap('#connect');
  const connected = () => page.locator('body[data-state=connected] #screen').waitFor();
  await connected();
  const box = selector => page.locator(selector).boundingBox();
  const point = async (selector, x = .5, y = .5) => {
    const r = await box(selector);
    return { x: Math.round(r.x + r.width * x), y: Math.round(r.y + r.height * y) };
  };
  const client = touch && await page.context().newCDPSession(page);
  const contact = (type, at) => client.send('Input.dispatchTouchEvent', { type, touchPoints: at ? [at] : [] });
  const move = pos => touch ? contact('touchMove', pos) : page.mouse.move(pos.x, pos.y);
  const lift = () => touch ? contact('touchEnd') : page.mouse.up();
  const map = page.locator('#pan-map[data-locate]');
  const begin = async () => {
    const key = await point('#zoom');
    if (touch) await contact('touchStart', key);
    else { await move(key); await page.mouse.down(); }
    // Sliding opens the locator without having to wait for a long press.
    await move({ x: key.x, y: key.y - 20 });
    await map.waitFor();
    const panel = await map.boundingBox();
    const view = await box('#stage');
    assert(panel.x >= view.x && panel.y >= view.y);
    assert(panel.x + panel.width <= view.x + view.width + 1);
    assert(panel.y + panel.height <= view.y + view.height + 1);
    return key;
  };
  const preview = async x => {
    await move(await point('#overview', x));
    await page.locator('#pan-map[data-target]').waitFor();
    return box('#viewport');
  };
  const fit = await box('#viewport');
  // The keyboard alternative is local, including on a view-only grant.
  await page.press('#zoom', 'ArrowLeft');
  const shifted = await box('#viewport');
  assert.equal(await page.innerText('#magnification'), '250%');
  await page.press('#zoom', 'ArrowRight');
  const centered = await box('#viewport');
  assert(Math.abs(shifted.x - centered.x - fit.width * .25) < 1);
  await page.press('#zoom', 'Enter');
  assert.deepEqual(await box('#viewport'), fit);
  const key = await begin();
  const left = await preview(.02);
  assert(Math.abs(left.x - fit.x) < 1 && Math.abs(left.width - fit.width * 2.5) < 1);
  assert.equal(await page.getAttribute('#zoom', 'aria-pressed'), 'false');
  await move(key);
  await lift();
  assert.deepEqual(await box('#viewport'), fit);
  assert.equal(await box('#pan-map'), null);
  await begin();
  const right = await preview(.98);
  await lift();
  await map.waitFor({ state: 'hidden' });
  assert.equal(await page.innerText('#magnification'), '250%');
  const committed = await box('#viewport');
  assert(Math.abs(right.x - committed.x) < 1 && Math.abs(committed.x + committed.width - fit.width) < 1);
  await begin();
  await preview(.1);
  if (touch) await contact('touchCancel');
  else { await page.keyboard.press('Escape'); await lift(); }
  assert.deepEqual(await box('#viewport'), committed);
  assert.equal(await page.locator('#overview').evaluate(c => c.width), 0);

  await begin();
  await preview(.1);
  await page.setViewportSize({ width: 393, height: 852 });
  await map.waitFor({ state: 'hidden' });
  await lift();
  assert.equal(await page.innerText('#magnification'), '250%');

  // The new crop must be the same one that receives the next explicit tap.
  assert.deepEqual(host.inputs, []);
  if (touch) {
    const center = await point('#picture');
    await Promise.all([page.waitForResponse('**/input'), page.touchscreen.tap(center.x, center.y)]);
    assert.equal(host.inputs.length, 1);
    assert.equal(host.inputs[0].type, 'tap');
    assert(Math.abs(host.inputs[0].x - .8) < .003);
  }
  await page.tap('#zoom');
  // A normal poll between this tap and the picker must not consume
  // the fresh frame requested by the monitor switch.
  host.resendOnReset = true;
  await page.selectOption('#display', '1');
  await connected();
  await begin();
  await preview(.3);
  const onlyRight = await page.locator('#overview').evaluate(c => {
    const ctx = c.getContext('2d');
    const pixels = ctx.getImageData(1, Math.floor(c.height / 2), c.width - 2, 1).data;
    return pixels.length > 0 && pixels.every((v, i) => i % 4 !== 0 || v > 150);
  });
  assert(onlyRight);
  await lift();
  assert.equal(await page.innerText('#magnification'), '250%');
  await page.tap('#zoom');
  await page.setViewportSize({ width: 667, height: 375 });
  await page.tap(touch ? '#reading' : '#focus-mode');
  await page.locator('#remote[data-reading] #zoom').waitFor();
  await begin();
  await preview(.5);
  await lift();
  assert.equal(await page.innerText('#magnification'), '250%');
  assert.equal(host.inputs.length, touch ? 1 : 0);
  assert.deepEqual(errors, []);
  await page.close();
  console.log('Zoom locator passed preview, cancellation, edge mapping, monitor crop and reading with', touch ? 'touch' : 'view-only');
}

async function checkPrecisionPad(browser) {
  const page = await browser.newPage({ isMobile: true, hasTouch: true, viewport: { width: 390, height: 844 } });
  page.setDefaultTimeout(5000);
  const start = Date.UTC(2026, 0, 1);
  await page.clock.install({ time: start });
  await page.clock.pauseAt(start + 10000);
  const host = await mockDesktop(page, true);
  await page.goto(origin);
  await page.fill('#pin', '01234567');
  await page.tap('#connect');
  await page.tap('#pointer-mode');
  const box = selector => page.locator(selector).boundingBox();
  const pad = await box('#pad-area');
  const picture = await box('#picture');
  const client = await page.context().newCDPSession(page);
  const touch = (type, dx) => client.send('Input.dispatchTouchEvent', {
    type, touchPoints: dx == null ? [] : [{ x: 150 + dx, y: Math.round(pad.y + pad.height / 2) }],
  });
  const moved = async dx => {
    const sent = page.waitForResponse(r => r.url().endsWith('/input') && r.request().postDataJSON().type === 'move');
    await touch('touchMove', dx);
    await page.clock.runFor(64);
    return (await sent).request().postDataJSON();
  };
  // Returning during the second-finger grace period cancels both the
  // pending displacement and the tap, even if the finger stays down.
  for (const wait of [0, 650]) {
    await touch('touchStart', 0);
    await touch('touchMove', 6);
    await touch('touchMove', 0);
    if (wait) await page.clock.runFor(wait);
    await touch('touchEnd');
  }
  assert.deepEqual(host.inputs, []);
  // The change is measured from touchdown. More samples of the same
  // path cannot produce a different final pointer location.
  await touch('touchStart', 0);
  const small = await moved(6);
  assert(Math.abs((small.x - .5) * picture.width - 1.5) < .02);
  assert.equal(small.y, .5);
  const lens = await box('#loupe');
  const top = picture.y + (picture.height - picture.width / 1.6) / 2;
  assert(lens && lens.y >= picture.y && lens.y + lens.height < top);
  assert(await page.locator('#loupe canvas').evaluate(canvas => canvas.width > 0));
  await touch('touchEnd');
  assert.equal(await box('#loupe'), null);
  assert.equal(await page.locator('#loupe canvas').evaluate(canvas => canvas.width), 0);
  await Promise.all([page.waitForResponse('**/input'), page.tap('[data-pointer="tap"]')]);
  assert.deepEqual(host.inputs.at(-1), { ...small, type: 'tap' });
  await touch('touchStart', 0);
  await moved(-4);
  const center = await moved(-6);
  assert(Math.abs(center.x - .5) < .00001);
  const far = await moved(-24);
  const back = await moved(-6);
  assert(Math.abs((small.x - far.x) * picture.width - 24) < .02);
  assert(Math.abs((back.x - far.x) * picture.width - 18) < .02);
  await touch('touchCancel');
  assert.equal(await box('#loupe'), null);
  // A precision drag releases at its exact last aimed pixel.
  await page.tap('#pad-drag');
  await touch('touchStart', 0);
  const drop = await moved(6);
  await Promise.all([page.waitForResponse('**/input'), touch('touchEnd')]);
  assert.deepEqual(host.inputs.slice(-3), [{ ...back, type: 'down' }, drop, { ...drop, type: 'up' }]);
  await page.tap('#zoom');
  await touch('touchStart', 0);
  await moved(12);
  assert.equal(await box('#loupe'), null);
  await touch('touchEnd');

  // Neither vertical placement fits on a short landscape screen.
  await page.tap('#zoom');
  await page.setViewportSize({ width: 480, height: 238 });
  await page.locator('#pad-area').waitFor({ state: 'hidden' });
  const compact = await box('#picture');
  const point = { x: 240, y: Math.round(compact.y + compact.height * .4) };
  await client.send('Input.dispatchTouchEvent', { type: 'touchStart', touchPoints: [point] });
  await client.send('Input.dispatchTouchEvent', {
    type: 'touchMove', touchPoints: [{ x: point.x + 22, y: point.y + 24 }],
  });
  await page.clock.runFor(64);
  const aim = await box('#aim'), side = await box('#loupe');
  assert(side && side.x >= compact.x && side.x + side.width <= compact.x + compact.width);
  assert(side.x + side.width < aim.x || side.x > aim.x + aim.width);
  await touch('touchEnd');
  await page.close();
  console.log('Fine trackpad motion, local magnifier, reversal and accurate drag release passed');
}

async function checkReading(browser) {
  const page = await browser.newPage({ isMobile: true, hasTouch: true, viewport: { width: 390, height: 844 } });
  page.setDefaultTimeout(5000);
  const errors = [];
  page.on('pageerror', error => errors.push(error.message));
  const start = Date.UTC(2026, 0, 1);
  await page.clock.install({ time: start });
  await page.clock.pauseAt(start + 10000);
  const host = await mockDesktop(page, true);
  host.cursorlessReading = true;
  host.shortcuts = [{ title: '常用', items: [{ id: 'next_tag', label: '下一区' }] }];
  host.swipes = { threshold: 60, bindings: [{ fingers: 3, direction: 'left', action: 'next_tag' }] };
  await page.goto(origin);
  await page.fill('#pin', '01234567');
  await page.tap('#connect');
  await page.locator('body[data-state=connected] #screen').waitFor();
  const client = await page.context().newCDPSession(page);
  const touch = (type, points = []) => client.send('Input.dispatchTouchEvent', {
    type, touchPoints: points.map(([x, y], id) => ({ x, y, id })),
  });
  async function gesture(from, to) {
    await touch('touchStart', from);
    await touch('touchMove', to);
    await touch('touchEnd');
  }
  const view = () => page.locator('#viewport').boundingBox();
  const center = () => page.touchscreen.tap(195, 422);
  const tools = () => page.isVisible('#focus-mode');
  const enter = async () => {
    await page.tap('#reading');
    await page.locator('#remote[data-focus][data-reading]').waitFor();
    assert.equal(await page.isVisible('#controls'), false);
    assert.equal(await page.isVisible('#disconnect'), false);
    assert.equal(await page.isVisible('#read-hint'), true);
    await checkLayout(page);
  };
  await enter();
  // Use native fullscreen for the fast sequence of a swipe, a tap to
  // reveal the tools and a second tap on the newly revealed button.
  await page.locator('#remote:fullscreen').waitFor();
  const full = { x: 0, y: 0, width: 390, height: 844 };
  assert.deepEqual(await view(), full);
  await page.clock.runFor(2700);
  assert.equal(await tools(), false);
  assert.equal(host.reading[0], false);
  assert.equal(host.reading.at(-1), true);
  assert.deepEqual(await view(), full);
  await center();
  assert.equal(await tools(), true);
  assert.equal(await page.isVisible('#read-hint'), false);
  await page.touchscreen.tap(195, 680); // letterbox
  assert.equal(await tools(), false);
  await touch('touchStart', [[195, 422]]);
  await page.clock.runFor(600);
  await touch('touchEnd');
  assert.equal(await tools(), false);
  await gesture([[145, 410], [195, 410], [245, 410]], [[65, 410], [115, 410], [165, 410]]);
  assert.deepEqual(host.inputs, []);

  // Thumb strokes in the empty band target the same column at mid-height.
  await center();
  await Promise.all([page.waitForResponse('**/input'), gesture([[260, 690]], [[260, 604]])]);
  assert.equal(await tools(), false);
  assert.equal(host.inputs.length, 1);
  assert.equal(host.inputs[0].dy, 3);
  assert(Math.abs(host.inputs[0].x - 2 / 3) < .001);
  assert.equal(host.inputs[0].y, .5);
  assert.deepEqual(await view(), full);
  await center();
  await page.tap('#zoom-in');
  assert.equal(await page.innerText('#magnification'), '150%');
  await page.tap('#zoom-out');
  await page.tap('#zoom-fill');
  assert.equal(await page.innerText('#magnification'), '346%');
  const filled = await view();
  await Promise.all([page.waitForResponse('**/input'), gesture([[155, 422], [235, 422]], [[155, 508], [235, 508]])]);
  const wheel = host.inputs.at(-1);
  assert.equal(wheel.dy, -3);
  assert(Math.abs(wheel.x - .5) < .001 && Math.abs(wheel.y - .5) < .001);
  assert.equal(await tools(), false);
  assert.deepEqual(await view(), filled);
  await center();
  await page.tap('#pan-view');
  assert.equal(await page.isVisible('#pan-map'), false);
  await gesture([[195, 422]], [[135, 422]]);
  assert.equal((await view()).x, filled.x - 60);
  assert.equal(await tools(), false);
  await center();
  await page.tap('#focus-mode');
  await page.locator('#remote:fullscreen').waitFor({ state: 'detached' });
  // The fake clock doesn't wait for the intercepted request to reach the
  // mock host. A response means the host has recorded the new mode.
  await Promise.all([
    page.waitForResponse(r => r.url().endsWith('/frame') && !r.request().headers()['x-jwm-reading']),
    page.clock.runFor(600),
  ]);
  assert.equal(host.reading.at(-1), false);
  assert.equal(await page.getAttribute('#pan-view', 'aria-pressed'), 'false');
  assert.equal(await page.isVisible('#controls'), true);

  // Also exercise the fallback for phones without element fullscreen.
  // The previous control mode, including an explicit pan, is restored.
  await page.evaluate(() => Object.defineProperty(document, 'fullscreenEnabled', { value: false }));
  await page.tap('#pan-view');
  await enter();
  assert.equal(await page.isVisible('#pan-map'), false);
  assert.equal(await page.getAttribute('#pan-view', 'aria-pressed'), 'false');
  // Matching the desktop aspect makes fill and fit temporarily identical.
  // Rotating back must recover the chosen column as well as the scale.
  async function rotate(width, height, percent) {
    await page.setViewportSize({ width, height });
    await page.waitForFunction(value => document.getElementById('magnification').textContent === value, percent);
    await checkLayout(page);
  }
  await page.waitForFunction(() => document.getElementById('magnification').textContent === '346%');
  const column = await view();
  for (const [width, height, percent] of [[640, 400, '100%'], [844, 390, '135%']]) {
    await rotate(width, height, percent);
    await rotate(390, 844, '346%');
    assert.deepEqual(await view(), column);
  }
  await rotate(844, 390, '135%');
  await page.keyboard.press('Escape');
  assert.equal(await page.getAttribute('#pan-view', 'aria-pressed'), 'true');
  await page.tap('#pointer-mode');
  await enter();
  assert.equal(await page.isVisible('#aim'), false);
  await page.clock.runFor(2700);
  await page.keyboard.press('Tab');
  assert.equal(await tools(), true);
  await page.keyboard.press('Escape');
  assert.equal(await page.isVisible('#aim'), true);
  assert.equal(await page.getAttribute('#pointer-mode', 'aria-pressed'), 'true');
  assert.equal(host.inputs.length, 2);

  // Revoking control while reading must leave local zoom and an exit.
  await enter();
  host.viewOnly = true;
  await Promise.all([page.waitForResponse('**/input'), gesture([[422, 195]], [[422, 245]])]);
  await page.locator('body[data-mode=view]').waitFor();
  await page.touchscreen.tap(422, 195);
  assert.equal(await page.isVisible('#pan-view'), false);
  await page.tap('#focus-mode');
  assert.equal(await page.isVisible('#view-mode'), true);
  assert.equal(await page.isVisible('#scroll-area'), false);
  await page.tap('#focus-mode');
  await page.locator('#remote[data-reading]').waitFor();
  await gesture([[382, 195], [462, 195]], [[342, 195], [502, 195]]);
  assert.equal(await page.textContent('#magnification'), '271%');
  await gesture([[422, 195]], [[422, 245]]);
  assert.equal(host.inputs.length, 3);
  assert(host.inputs.every(input => input.type === 'scroll'));
  host.frame = 'offline';
  await page.clock.fastForward(1000);
  await page.locator('body[data-state=retrying] #retry').waitFor();
  assert.equal(await page.locator('#remote[data-focus], #remote[data-reading], #remote[data-quiet]').count(), 0);
  assert.deepEqual(errors, []);
  await client.detach();
  await page.close();
  console.log('Phone fullscreen reading passed auto-hide, local taps, margin scroll, fill, pan, rotation, view-only and recovery');
}

async function checkShortcutKeys(page, host, control) {
  assert.equal(await page.isVisible('#jwm-toggle'), false);
  assert.equal(await page.isVisible('#more-keys'), control);
  if (!control) return;
  const expected = ['Home', 'End', 'PageUp', 'PageDown', 'Delete',
    'Ctrl+A', 'Ctrl+C', 'Ctrl+V', 'Ctrl+Z', 'Ctrl+F'];
  const start = host.inputs.length;
  await page.setViewportSize({ width: 320, height: 568 });
  const height = (await page.locator('#stage').boundingBox()).height;
  await page.tap('#more-keys');
  assert.equal(await page.getAttribute('#more-keys', 'aria-expanded'), 'true');
  assert.equal(await page.isVisible('#basic-keys'), true);
  assert.equal(await page.isVisible('#bank-keys'), false);
  assert((await page.locator('#stage').boundingBox()).height >= height - 155);
  await Promise.all([page.waitForResponse('**/input'), page.tap('#shift-tap')]);
  await page.tap('[data-bank=common]');
  assert.equal(await page.isVisible('#basic-keys'), false);
  assert.equal(await page.getAttribute('#bank-keys', 'data-bank'), 'common');
  await checkLayout(page);
  for (const key of expected) {
    await Promise.all([page.waitForResponse('**/input'), page.tap(`[data-key="${key}"]`)]);
  }
  for (const [bank, key] of [['shift', 'Shift'], ['shift', 'Shift+ArrowLeft'], ['terminal', 'Ctrl+Shift+V']]) {
    await page.tap(`#typing-edit [data-bank="${bank}"]`);
    await Promise.all([page.waitForResponse('**/input'), page.tap(`#bank-keys [data-key="${key}"]`)]);
    expected.push(key);
    assert.notEqual(await page.evaluate(() => document.activeElement.id), 'typing');
  }
  await page.tap('#focus-mode');
  assert.equal(await page.isVisible('#typing-edit'), false);
  await page.tap('#focus-mode');
  assert.equal(await page.isVisible('#typing-edit'), true);
  await page.setViewportSize({ width: 568, height: 320 });
  await checkLayout(page);
  await page.tap('#more-keys');
  assert.equal(await page.isVisible('#bank-keys'), false);
  await checkLayout(page);
  expected.unshift('Shift');
  assert.deepEqual(host.inputs.slice(start), expected.map(key => ({ type: 'key', key })));
}

async function checkTrackpad(page, host, control) {
  const toggle = async () => {
    await page.tap('#details');
    assert.equal(await page.isVisible('#trackpad'), control);
    if (control) await page.tap('#trackpad');
    await page.tap('#close-info');
  };
  const initial = host.inputs.length;
  await toggle();
  assert.equal(await page.isVisible('#aim'), control);
  if (!control) return;
  assert.equal(await page.innerText('#pointer-mode'), '触控板');
  const client = await page.context().newCDPSession(page);
  const touch = (type, points = []) => client.send('Input.dispatchTouchEvent', {
    type, touchPoints: points.map(([x, y], id) => ({ x, y, id })),
  });
  const input = async action => {
    const [response] = await Promise.all([page.waitForResponse('**/input'), action()]);
    return response.request().postDataJSON();
  };
  const stage = await page.locator('#stage').boundingBox();
  const cx = stage.x + stage.width / 2, cy = stage.y + stage.height / 2;
  const width = stage.height * 1.6;
  // Slide in the letterbox. Neither lifting nor holding after movement
  // should click. A fresh tap anywhere uses the target, not the finger.
  const x = stage.x + 8;
  await touch('touchStart', [[x, cy]]);
  const motion = await input(() => touch('touchMove', [[x + 40, cy - 20]]));
  await page.clock.runFor(600);
  await touch('touchEnd');
  assert.equal(motion.type, 'move');
  assert(Math.abs(motion.x - (.5 + 40 / width)) < .005);
  assert(Math.abs(motion.y - (.5 - 20 / stage.height)) < .005);
  const aim = () => page.locator('#aim').boundingBox();
  const target = await aim();
  assert(Math.abs(target.x + target.width / 2 - cx - 40) < 1);
  assert.deepEqual(await input(() => page.touchscreen.tap(x, cy)), { ...motion, type: 'tap' });
  await touch('touchStart', [[cx, cy]]);
  assert.deepEqual(await input(() => page.clock.runFor(600)), { ...motion, type: 'right' });
  await touch('touchEnd');
  await touch('touchStart', [[cx - 40, cy], [cx + 40, cy]]);
  const scroll = await input(async () => {
    await touch('touchMove', [[cx - 40, cy - 32], [cx + 40, cy - 32]]);
    await touch('touchEnd');
  });
  assert.deepEqual(scroll, { ...motion, type: 'scroll', dy: 1 });
  await page.tap('#zoom');
  const zoomed = await aim();
  assert(Math.abs(zoomed.x + zoomed.width / 2 - cx) < 1);
  assert(Math.abs(zoomed.y + zoomed.height / 2 - cy) < 1);
  assert.equal(zoomed.width, target.width);
  await page.tap('#zoom');

  await touch('touchStart', [[cx, cy]]);
  host.frame = 'offline';
  await page.clock.fastForward(500); // Lose the frame before the 550 ms hold.
  await page.locator('body[data-state=retrying]').waitFor();
  assert.equal(await page.isVisible('#aim'), false);
  host.frame = 'image';
  await page.clock.fastForward(1000);
  await page.locator('#aim').waitFor();
  await touch('touchEnd');
  assert.deepEqual(host.inputs.slice(initial).map(a => a.type), ['move', 'tap', 'right', 'scroll']);
  // Arming the toolbar cannot click by itself. A stationary finger, even
  // held for longer than the right-click threshold, simply cancels it.
  await checkLayout(page);
  const start = host.inputs.length;
  await page.tap('#pad-drag');
  await touch('touchStart', [[x, cy]]);
  await page.clock.runFor(600);
  await touch('touchEnd');
  assert.equal(await page.getAttribute('#pad-drag', 'aria-pressed'), 'false');
  assert.equal(host.inputs.length, start);
  const slide = async arm => {
    await arm();
    assert.equal(await page.getAttribute('#pad-drag', 'aria-pressed'), 'true');
    await touch('touchStart', [[x, cy]]);
    const moved = page.waitForResponse(r => r.url().endsWith('/input') && r.request().postDataJSON().type === 'move');
    await touch('touchMove', [[x + 24, cy + 12]]);
    await moved;
  };
  await slide(() => page.tap('#pad-drag'));
  const up = await input(() => touch('touchEnd'));
  assert.deepEqual(host.inputs[start], { ...motion, type: 'down' });
  assert.deepEqual(host.inputs[start + 1], { ...up, type: 'move' });
  assert.equal(up.type, 'up');
  assert(Math.abs(up.x - motion.x - 24 / width) < .005);
  assert(Math.abs(up.y - motion.y - 12 / stage.height) < .005);
  await slide(() => page.press('#pad-drag', 'Space'));
  assert.deepEqual(await input(() => touch('touchCancel')), { type: 'release' });
  assert.equal(await page.getAttribute('#pad-drag', 'aria-pressed'), 'false');
  await slide(() => page.press('#pad-drag', 'Space'));
  const blur = () => page.evaluate(() => window.dispatchEvent(new Event('blur')));
  assert.deepEqual(await input(blur), { type: 'release' });
  await touch('touchEnd');
  assert.deepEqual(host.inputs.slice(start).map(a => a.type), [
    'down', 'move', 'up', 'down', 'move', 'release', 'down', 'move', 'release',
  ]);
  // The pointer can reach the last desktop column at fit. When magnified,
  // the next click must remain inside the visible crop.
  await touch('touchStart', [[x, cy]]);
  const edge = await input(() => touch('touchMove', [[cx, cy]]));
  await touch('touchEnd');
  assert.equal(edge.x, 1);
  // The zoom button keeps the aimed pixel, even at the edge after rotation.
  const beforeZoom = host.inputs.length;
  const size = page.viewportSize();
  await page.tap('#zoom');
  await page.setViewportSize({ width: 320, height: 568 });
  const double = await input(() => page.tap('[data-pointer="double"]'));
  assert.equal(double.type, 'double');
  assert(Math.abs(double.x - edge.x) < .001 && Math.abs(double.y - edge.y) < .001);
  assert.equal(host.inputs.length, beforeZoom + 1);
  await page.setViewportSize(size);
  await page.tap('#zoom');
  const pinch = span => [[cx - span, cy], [cx + span, cy]];
  await touch('touchStart', pinch(40));
  await touch('touchMove', pinch(100));
  await touch('touchEnd');
  assert.equal(await page.innerText('#magnification'), '250%');
  const cropped = await input(() => page.touchscreen.tap(x, cy));
  assert.equal(cropped.type, 'tap');
  assert(Math.abs(cropped.x - (.5 + stage.width / (5 * width))) < .005);
  // Continue across the right edge of a magnified view, first moving and
  // then dragging. Follow the pointer without extra mouse motion on hold.
  const beforeFollow = host.inputs.length;
  const view = () => page.locator('#viewport').boundingBox();
  const original = await view();
  await touch('touchStart', [[cx, cy]]);
  const across = await input(() => touch('touchMove', [[cx + 24, cy]]));
  assert.equal(across.type, 'move');
  assert(Math.abs(across.x - cropped.x - 24 / (width * 2.5)) < .002);
  assert((await view()).x < original.x - 20);
  await page.clock.runFor(600);
  await touch('touchEnd');
  assert.equal(host.inputs.length, beforeFollow + 1);
  const spot = await aim();
  assert(spot.x + spot.width <= stage.x + stage.width);
  await slide(() => page.press('#pad-drag', 'Space'));
  const dropped = await input(() => touch('touchEnd'));
  assert.deepEqual(host.inputs[beforeFollow + 1], { ...across, type: 'down' });
  assert(Math.abs(dropped.x - across.x - 24 / (width * 2.5)) < .002);
  assert.deepEqual(host.inputs[beforeFollow + 2], { ...dropped, type: 'move' });
  assert.equal(dropped.type, 'up');
  assert((await view()).x < original.x - 42);
  assert.deepEqual(await input(() => page.touchscreen.tap(cx, cy)), { ...dropped, type: 'tap' });
  await touch('touchStart', pinch(100));
  await touch('touchMove', pinch(40));
  await touch('touchEnd');
  // A slow first motion must not cost a second round trip for a queued
  // motion to the exact position of the following trackpad click.
  const blocked = host.inputs.length;
  let acknowledge;
  host.holdInput = new Promise(resolve => { acknowledge = resolve; });
  await touch('touchStart', [[cx, cy]]);
  await Promise.all([page.waitForRequest('**/input'), touch('touchMove', [[cx - 16, cy]])]);
  await touch('touchMove', [[cx - 36, cy]]);
  await touch('touchEnd');
  await page.touchscreen.tap(cx, cy);
  // A key between a move and a same-position click keeps both.
  await touch('touchStart', [[cx, cy]]);
  await touch('touchMove', [[cx + 12, cy]]);
  await touch('touchEnd');
  await page.tap('#more-keys');
  await page.tap('#basic-keys [data-key="Enter"]');
  await page.tap('#more-keys');
  await touch('touchStart', [[cx, cy]]);
  await page.clock.runFor(600);
  await touch('touchEnd');
  const clicked = page.waitForResponse(r => r.url().endsWith('/input') && r.request().postDataJSON().type === 'right');
  acknowledge();
  await clicked;
  host.holdInput = null;
  const sent = host.inputs.slice(blocked);
  assert.deepEqual(sent.map(a => a.type), ['move', 'tap', 'move', 'key', 'right']);
  assert(Math.abs(sent[0].x - sent[1].x - 20 / width) < .005);
  assert.deepEqual(sent[4], { ...sent[2], type: 'right' });
  await toggle();
  assert.equal(await page.isVisible('#aim'), false);
  const direct = await input(() => page.touchscreen.tap(cx, cy));
  assert.equal(direct.type, 'tap');
  assert(Math.abs(direct.x - .5) < .005);
  await client.detach();

  // Revocation must remove both the cursor and its session-only switch.
  await toggle();
  await page.route('**/input', route => route.fulfill({ status: 403 }), { times: 1 });
  await input(() => page.touchscreen.tap(cx, cy));
  await page.locator('body[data-mode=view]').waitFor();
  assert.equal(await page.isVisible('#aim'), false);
  assert.equal(await page.isVisible('#pad-drag'), false);
  assert.equal(await page.isVisible('#more-keys'), false);
  await page.tap('#details');
  assert.equal(await page.isVisible('#trackpad'), false);
  assert.equal(await page.isDisabled('#trackpad'), true);
  await page.tap('#close-info');
}

async function checkRecovery(page, host) {
  // Queue a second tap behind an in-flight tap. Losing the picture must
  // discard that queued action even if the first request eventually succeeds.
  let release;
  host.holdInput = new Promise(resolve => { release = resolve; });
  await Promise.all([page.waitForRequest('**/input'), page.tap('#screen')]);
  assert.equal(await page.isVisible('#touch-mark'), true);
  await page.tap('#screen');
  await page.tap('#more-keys');
  await page.tap('[data-bank=common]');
  await page.tap('#focus-mode');
  // The clock is paused so the automatic backoff cannot mask a broken Retry button.
  host.frame = 'offline';
  await page.clock.fastForward(1000);
  await page.locator('body[data-state=retrying] #retry').waitFor();
  assert.equal(await page.isVisible('#disconnect'), true);
  assert.equal(await page.isVisible('#touch-mark'), false);
  assert.equal(await page.isDisabled('#pointer-mode'), true);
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
  assert.equal(await page.isDisabled('[data-key="Ctrl+V"]'), true);
  assert.equal(await page.isDisabled('#edit-line'), true);
  assert.notEqual(await page.getAttribute('body', 'data-state'), 'connected',
    'An unchanged response must not authorize control over a stale image');
  host.frame = 'image';
  await page.tap('#retry');
  await page.locator('body[data-state=connected]').waitFor();
  assert.deepEqual(host.confirmations, ['0', '42', '0', '0'], 'A retry must ask for a fresh image');
  await page.tap('[data-bank=basic]');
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

async function checkInterruptedInput(page, host) {
  const start = host.inputs.length;
  let release;
  host.dropInput = true;
  host.holdInput = new Promise(resolve => { release = resolve; });
  await Promise.all([page.waitForRequest('**/input'), page.tap('[data-key=Enter]')]);
  await page.tap('[data-key=Enter]');
  release();
  await page.locator('body[data-state=retrying] #retry').waitFor();
  assert.match(await page.innerText('#recovery-message'), /结果未知/);
  assert.equal(await page.isVisible('#screen'), false);
  assert.equal(await page.isDisabled('[data-key=Enter]'), true);
  const change = name => page.evaluate(name => window.dispatchEvent(new Event(name)), name);
  const resume = async () => {
    host.frame = 'image';
    await change('online');
    await page.locator('body[data-state=connected] #screen').waitFor();
    assert.equal(host.confirmations.at(-1), '0');
  };
  await resume();
  assert.match(await page.innerText('#notice'), /未自动重发/);
  await change('offline');
  assert.equal(await page.isVisible('#screen'), false);
  assert.equal(await page.isDisabled('#keyboard'), true);
  await resume();
  const visible = show => page.evaluate(show => {
    if (show) delete document.hidden;
    else Object.defineProperty(document, 'hidden', { value: true, configurable: true });
    document.dispatchEvent(new Event('visibilitychange'));
  }, show);
  const before = host.confirmations.length;
  await visible(false);
  assert.equal(await page.isVisible('#screen'), false);
  await page.clock.fastForward(2000);
  assert.equal(host.confirmations.length, before, 'Background tab kept polling');
  host.frame = 'image';
  await visible(true);
  await page.locator('body[data-state=connected] #screen').waitFor();
  assert.equal(host.confirmations.at(-1), '0');
  assert.deepEqual(host.inputs.slice(start), [{ type: 'key', key: 'Enter' }], 'Replayed uncertain input');

  const openLine = async label => {
    assert.equal(await page.innerText('#edit-line'), label);
    await page.tap('#edit-line');
    assert.equal(await page.evaluate(() => document.activeElement.id), 'typing');
  };
  await openLine('整行');
  await page.keyboard.insertText('hostname -I');
  await visible(false);
  assert.equal(await page.inputValue('#typing'), '');
  host.frame = 'image';
  await visible(true);
  await page.locator('body[data-state=connected]').waitFor();
  assert.match(await page.innerText('#notice'), /草稿/);
  await openLine('草稿');
  assert.equal(await page.inputValue('#typing'), 'hostname -I');
  assert.equal(host.inputs.length, start + 1);

  // The host might have received the text even if the response was lost.
  host.dropInput = true;
  await page.tap('#send-line');
  await page.locator('body[data-state=retrying]').waitFor();
  await resume();
  assert.match(await page.innerText('#notice'), /未自动重发/);
  await openLine('草稿');
  assert.match(await page.innerText('#line-feedback'), /核对/);
  assert.equal(await page.inputValue('#typing'), 'hostname -I');
  await page.tap('#cancel-line');
  await page.tap('#keyboard');
  assert.deepEqual(host.inputs.slice(start + 1), [{ type: 'text', text: 'hostname -I' }]);

  // A late positive reply should clear only its own matching draft.
  for (const reopen of [false, true]) {
    await openLine('整行');
    await page.keyboard.insertText('hello');
    host.holdInput = new Promise(resolve => { release = resolve; });
    await Promise.all([page.waitForRequest('**/input'), page.tap('#send-line')]);
    await change('offline');
    await resume();
    if (reopen) {
      await openLine('草稿');
      assert(await page.isDisabled('#send-line'));
      await page.keyboard.insertText('!');
    }
    await Promise.all([page.waitForResponse('**/input'), release()]);
    host.holdInput = null;
    if (reopen) {
      await page.locator('#send-line:enabled').waitFor();
      assert.equal(await page.inputValue('#typing'), 'hello!');
      await page.tap('#cancel-line');
      await page.tap('#keyboard');
    } else {
      await page.waitForFunction(() => document.getElementById('edit-line').textContent.trim() === '整行');
    }
  }
  assert.deepEqual(host.inputs.slice(start + 2), Array(2).fill({ type: 'text', text: 'hello' }));
}

async function checkQuietDesktop(page, host) {
  // The mocked clock is paused. Every step below must result in exactly
  // one completed request, including after an idle or data-saving period.
  async function advance(ms) {
    const before = host.confirmations.length;
    await Promise.all([page.waitForResponse('**/frame'), page.clock.fastForward(ms)]);
    await page.locator('#retry:enabled').waitFor({ state: 'attached' });
    assert.equal(host.confirmations.length, before + 1);
  }
  async function transferred() {
    await page.tap('#details');
    assert.match(await page.innerText('#quality-summary'), /^\d+ ms$/);
    await page.tap('#diagnostics summary');
    const total = await page.innerText('#frame-bytes');
    assert.match(total, /^[1-9]\d*\.\d KiB$/);
    assert.match(await page.innerText('#frame-time'), /^\d+ ms$/);
    await page.tap('#diagnostics summary');
    await page.tap('#close-info');
    return parseFloat(total);
  }
  const initial = await transferred();
  for (let i = 0; i < 10; i++) await advance(110);
  const idle = host.confirmations.length;
  await page.clock.fastForward(349);
  assert.equal(host.confirmations.length, idle, 'Idle page kept polling at full speed');
  await advance(1);
  assert.equal(await transferred(), initial, 'An empty response counted as an image');
  await Promise.all([page.waitForResponse('**/input'), page.tap('[data-key=Enter]')]);
  // A successful keypress should wake the next frame, even mid-idle.
  host.frame = 'image';
  host.revision = '45';
  await advance(110);
  await advance(110);
  assert.equal(host.confirmations.at(-1), '45');
  assert((await transferred()) > initial, 'New image missing in the data counter');
  await page.tap('#details');
  await page.tap('#save-data');
  await page.tap('#close-info');
  await advance(110);
  const saving = host.confirmations.length;
  assert.equal(host.saving.at(-1), '1');
  await Promise.all([page.waitForResponse('**/input'), page.tap('[data-key=Enter]')]);
  await page.clock.fastForward(499);
  assert.equal(host.confirmations.length, saving, 'Input overrode data-saving mode');
  await advance(1);
  await page.tap('#details');
  await page.tap('#save-data');
  await page.tap('#close-info');
  await advance(110);
  assert.equal(host.saving.at(-1), undefined);
  // Transfer time counts toward the next active interval. With 90 ms
  // already spent in flight, there should only be 20 ms left to wait.
  let release;
  host.holdFrame = new Promise(resolve => { release = resolve; });
  await Promise.all([page.waitForRequest('**/frame'), page.clock.fastForward(110)]);
  await page.clock.fastForward(90);
  const response = page.waitForResponse('**/frame');
  release();
  await response;
  await page.locator('#retry:enabled').waitFor({ state: 'attached' });
  await advance(20);
}

async function checkPortraitPad(page, host) {
  const size = await page.locator('#pad-area').boundingBox();
  const client = await page.context().newCDPSession(page);
  const touch = (type, points = []) => client.send('Input.dispatchTouchEvent', {
    type, touchPoints: points.map(([x, y], id) => ({ x, y, id })),
  });
  const start = host.inputs.length;
  const x = size.x + size.width * .35, y = size.y + size.height * .6;
  await touch('touchStart', [[x, y]]);
  await Promise.all([page.waitForResponse('**/input'), touch('touchMove', [[x + 36, y + 12]])]);
  await touch('touchEnd');
  const moved = host.inputs.at(-1);
  assert.equal(moved.type, 'move');
  assert(Math.abs(moved.x - (.5 + 36 / 320)) < .005);
  assert(Math.abs(moved.y - (.5 + 12 / 200)) < .005);
  // Pinch below the screen. The crosshair must stay over the same pixel,
  // even when the midpoint of the two contacts is far from the pointer.
  const aim = await page.locator('#aim').boundingBox();
  await touch('touchStart', [[x - 30, y], [x + 30, y]]);
  await touch('touchMove', [[x - 90, y], [x + 90, y]]);
  await touch('touchEnd');
  assert.equal(await page.innerText('#magnification'), '300%');
  const zoomed = await page.locator('#aim').boundingBox();
  assert(Math.abs(zoomed.x - aim.x) < 1 && Math.abs(zoomed.y - aim.y) < 1);
  await Promise.all([page.waitForResponse('**/input'), page.touchscreen.tap(x, y)]);
  assert.deepEqual(host.inputs.slice(start), [moved, { ...moved, type: 'tap' }]);
  await page.tap('#zoom');
  await client.detach();
}

async function checkMobileTools(page, host, control) {
  const initial = host.inputs.length;
  const height = async () => (await page.locator('#stage').boundingBox()).height;
  const normal = await page.locator('#stage').boundingBox();
  await page.tap('#focus-mode');
  assert.equal(await page.isVisible('#disconnect'), false);
  assert.equal(await page.isVisible('#controls'), false);
  assert.equal(await page.isVisible('#focus-mode .collapse'), true);
  const full = await page.locator('#stage').boundingBox();
  assert.equal(full.height, page.viewportSize().height);
  assert.equal(full.width, page.viewportSize().width);
  assert(full.width >= normal.width + 44 || full.height >= normal.height + 44);
  await page.tap('#focus-mode');
  assert.deepEqual(await page.locator('#stage').boundingBox(), normal);
  await page.tap('#focus-mode');
  await page.keyboard.press('Escape');
  assert.equal(await page.isVisible('#disconnect'), true);
  assert.equal(await page.isVisible('#pointer-mode'), control);
  assert.equal(await page.isVisible('#pad-drag'), control);
  assert.equal(host.inputs.length, initial);
  if (!control) return;

  // Headless Chromium can leave its native window fullscreen after the page
  // has exited element fullscreen. Assert the page exit before resizing it.
  await page.waitForFunction(() => !document.fullscreenElement);
  const windowClient = await page.context().newCDPSession(page);
  const { windowId, bounds } = await windowClient.send('Browser.getWindowForTarget');
  if (bounds.windowState === 'fullscreen') {
    await windowClient.send('Browser.setWindowBounds', { windowId, bounds: { windowState: 'normal' } });
  }
  await windowClient.detach();
  await page.setViewportSize({ width: 320, height: 568 });
  await page.tap('#pointer-mode');
  assert.equal(await page.isChecked('#trackpad'), true);
  assert.equal(await page.getAttribute('#pointer-mode', 'aria-pressed'), 'true');
  const drag = await page.locator('#pad-drag').boundingBox();
  assert(drag.width >= 44 && drag.height >= 44);
  for (const [width, height] of [[280, 620], [390, 844], [460, 880], [844, 390], [320, 568]]) {
    await page.setViewportSize({ width, height });
    await checkLayout(page);
    if (width > height) {
      assert.equal((await page.locator('#stage').boundingBox()).height, height);
      await page.locator('#pad-area').waitFor({ state: 'hidden' });
    } else {
      await page.locator('#pad-area').waitFor();
      const area = await page.locator('#pad-area').boundingBox();
      const picture = await page.locator('#picture').boundingBox();
      assert(area.height >= 115 && picture.height >= width / 1.6);
      assert(picture.y + picture.height <= area.y);
    }
    const dock = await page.locator('#key-switches').boundingBox();
    await page.tap('#more-keys');
    await checkLayout(page);
    assert.deepEqual(await page.locator('#key-switches').boundingBox(), dock);
    assert.equal(await page.isVisible('[data-pointer="double"]'), true);
    await page.tap('#more-keys');
  }
  await page.tap('#zoom');
  for (const button of await page.locator('#pad-buttons button').all()) {
    const box = await button.boundingBox();
    assert(box.width >= 44 && box.height >= 44);
    await Promise.all([page.waitForResponse('**/input'), button.tap()]);
  }
  assert.deepEqual(host.inputs.slice(initial), [
    { type: 'tap', x: .5, y: .5 }, { type: 'double', x: .5, y: .5 }, { type: 'right', x: .5, y: .5 },
    { type: 'scroll', dy: -1, x: .5, y: .5 }, { type: 'scroll', dy: 1, x: .5, y: .5 },
  ]);
  await page.tap('#zoom');
  await checkPortraitPad(page, host);
  await page.tap('#pointer-mode');
  assert.equal(await page.isVisible('#pad-area'), false);
  assert.equal(await page.isVisible('#pad-buttons'), false);
  assert.equal(await page.isChecked('#trackpad'), false);

  const start = host.inputs.length;
  await page.tap('#keyboard');
  assert.equal(await page.getAttribute('#keyboard', 'aria-pressed'), 'true');
  await page.setViewportSize({ width: 320, height: 300 });
  await page.waitForFunction(() => document.getElementById('remote').offsetHeight === 300);
  assert((await height()) > 100);
  for (const [width, available] of [[520, 164], [480, 142]]) {
    await page.setViewportSize({ width, height: available });
    await page.waitForFunction(h => document.getElementById('remote').offsetHeight === h, available);
    await checkLayout(page);
    const stage = await page.locator('#stage').boundingBox();
    const keys = await page.locator('#controls').boundingBox();
    assert(stage.width >= 160 && stage.height >= 90 && stage.x + stage.width <= keys.x);
    assert.equal(await page.evaluate(() => document.activeElement.id), 'typing');
  }
  let release;
  host.holdInput = new Promise(resolve => { release = resolve; });
  await Promise.all([page.waitForRequest('**/input'), page.keyboard.insertText('First run!')]);
  assert.equal(await page.isVisible('#input-wait'), false);
  await page.keyboard.insertText('a');
  await page.keyboard.insertText('B');
  await page.tap('[data-key=Enter]');
  assert.equal(await page.getAttribute('#keyboard', 'aria-pressed'), 'true');
  await page.keyboard.insertText('done');
  await page.clock.runFor(500);
  assert.equal(await page.isVisible('#input-wait'), true);
  assert.equal(await page.innerText('#input-wait'), '输入发送中 · 待发 3 项');
  await page.keyboard.insertText('中');
  assert.match(await page.innerText('#notice'), /电脑拼音/);
  await page.keyboard.insertText('x'.repeat(33));
  assert.match(await page.innerText('#notice'), /32/);
  const last = page.waitForResponse(r => r.url().endsWith('/input') && r.request().postDataJSON().text === 'done');
  release();
  await last;
  await page.locator('#input-wait').waitFor({ state: 'hidden' });
  assert.deepEqual(host.inputs.slice(start), [
    { type: 'text', text: 'First run!' }, { type: 'text', text: 'aB' },
    { type: 'key', key: 'Enter' }, { type: 'text', text: 'done' },
  ]);
  await page.tap('#keyboard');
  assert.equal(await page.getAttribute('#keyboard', 'aria-pressed'), 'false');
  // The trackpad test below starts in the side margin of a landscape frame.
  await page.setViewportSize({ width: 720, height: 320 });
}

async function checkMediaRecords(page) {
  const result = await page.evaluate(async () => {
    const { records } = await import('/media.js');
    let ms = 0, canceled = false;
    const header = (sequence, length) => {
      const data = new Uint8Array(24);
      const view = new DataView(data.buffer);
      view.setUint32(0, length);
      view.setUint32(8, sequence);
      return [...data];
    };
    const first = header(1, 3);
    const chunks = [
      first.slice(0, 7), first.slice(7),
      [10, 11], [12, ...header(2, 0), ...header(3, 1), 13],
      header(4, 4 * 1024 * 1024 + 1),
    ];
    const frames = [];
    const reader = {
      async read() {
        ms += 15;
        return chunks.length ? { value: new Uint8Array(chunks.shift()) } : { done: true };
      },
      async cancel() { canceled = true; },
    };
    let error = '';
    const original = performance.now;
    try {
      performance.now = () => ms;
      for await (const { header, data, transferMs } of records(reader)) {
        frames.push([header.getUint32(8), [...data], transferMs]);
      }
    } catch (e) { error = e.message; }
    finally { performance.now = original; }
    return { frames, canceled, error };
  });
  assert.deepEqual(result, {
    frames: [[1, [10, 11, 12], 30], [2, [], 0], [3, [13], 0]], canceled: true, error: 'oversize frame',
  });
}

async function mockVideoPage(browser) {
  const page = await browser.newPage({ isMobile: true, hasTouch: true, viewport: { width: 390, height: 844 } });
  page.setDefaultTimeout(5000);
  const start = Date.UTC(2026, 0, 1);
  await page.clock.install({ time: start });
  await page.clock.pauseAt(start + 10000);
  const host = await mockDesktop(page, true);
  host.video = 'avc1.42C02A';
  await page.goto(origin);
  await page.evaluate(() => {
    // WebCodecs can dequeue a picture before delivering its output. Tests
    // can hold pictures after the first one or delay the receipt response.
    window.receipts = [];
    window.closedFrames = [];
    window.EncodedVideoChunk = class {
      constructor({ timestamp }) { this.timestamp = timestamp; }
    };
    window.VideoDecoder = class {
      static async isConfigSupported() { return { supported: true }; }
      constructor({ output }) {
        this.decodeQueueSize = 0;
        window.paint = timestamp => {
          const frame = document.createElement('canvas');
          const ctx = frame.getContext('2d');
          ctx.fillStyle = timestamp % 2 ? '#f00' : '#00f';
          ctx.fillRect(0, 0, frame.width, frame.height);
          output(Object.assign(frame, {
            timestamp, displayWidth: 300, displayHeight: 150, close() { closedFrames.push(timestamp); },
          }));
        };
      }
      configure() {}
      decode({ timestamp }) { if (timestamp === 1 || window.autoPaint) paint(timestamp); }
      close() { this.state = 'closed'; }
    };
    const post = window.fetch;
    window.fetch = async (url, options) => {
      if (url === '/feedback') {
        receipts.push(JSON.parse(options.body));
        if (window.holdFeedback) await new Promise((resolve, reject) => {
          window.finishFeedback = failed => failed ? reject(new Error('lost receipt')) : resolve();
        });
        return new Response(null, { status: 204 });
      }
      if (url !== '/stream') return post(url, options);
      return new Response(new ReadableStream({
        start(stream) {
          options.signal.addEventListener('abort', () => stream.error(new Error('aborted')));
          window.closeVideo = () => stream.close();
          let sequence = 0;
          window.packet = kind => {
            const data = new Uint8Array(kind ? 25 : 24);
            const header = new DataView(data.buffer);
            header.setUint32(0, data.length - 24);
            header.setUint32(4, 123);
            header.setUint32(8, ++sequence);
            header.setUint32(12, performance.now());
            header.setUint16(16, kind);
            stream.enqueue(data);
          };
          packet(1);
        },
      }));
    };
  });
  await page.fill('#pin', '01234567');
  await page.tap('#connect');
  await page.locator('body[data-state=connected] #screen').waitFor();
  await page.clock.runFor(110);
  await page.locator('#video:visible').waitFor();
  return { page, host };
}

async function checkVideoPreviews(browser) {
  const { page, host } = await mockVideoPage(browser);
  const pixel = selector => page.locator(selector).evaluate(c => {
    const color = c.getContext('2d').getImageData(c.width >> 1, c.height >> 1, 1, 1).data;
    return [color[0], color[2]];
  });
  const next = async () => {
    await page.evaluate(() => { window.autoPaint = true; packet(2); });
    await page.clock.runFor(48);
  };
  // With the finger still, the map and lens must follow new video
  // frames. Neither should request a JPEG or replay the last move.
  await page.hover('#zoom');
  await page.mouse.down();
  await page.clock.runFor(300);
  assert.deepEqual(await pixel('#overview'), [255, 0]);
  await next();
  assert.deepEqual(await pixel('#overview'), [0, 255]);
  await page.mouse.up();
  await page.tap('#pointer-mode');
  const client = await page.context().newCDPSession(page);
  const pad = await page.locator('#pad-area').boundingBox();
  const touch = (type, x) => client.send('Input.dispatchTouchEvent', {
    type, touchPoints: x ? [{ x, y: Math.round(pad.y + pad.height / 2) }] : [],
  });
  await touch('touchStart', 100);
  await Promise.all([page.waitForResponse('**/input'), touch('touchMove', 130)]);
  await page.clock.runFor(48);
  assert.deepEqual(await pixel('#loupe canvas'), [0, 255]);
  await next();
  assert.deepEqual(await pixel('#loupe canvas'), [255, 0]);
  await touch('touchEnd');
  await next();
  assert.equal(await page.locator('#loupe canvas').evaluate(c => c.width), 0);
  assert.deepEqual(host.inputs.map(i => i.type), ['move']);

  // An IME resize may magnify the display locally. Sending a key must
  // leave the original video running, even though the view now says >1×.
  await page.setViewportSize({ width: 852, height: 393 });
  await page.locator('#pad-area').waitFor({ state: 'hidden' });
  await page.tap('#keyboard');
  await keyboardOverlay(page, 194);
  // ResizeObserver delivery follows the browser's real layout clock.
  await page.locator('#zoom[aria-pressed=true]').waitFor();
  await Promise.all([page.waitForResponse('**/input'), page.keyboard.press('Enter')]);
  await next();
  assert.deepEqual(host.inputs.map(i => i.type), ['move', 'key']);
  assert(await page.isVisible('#video'));
  assert.deepEqual(await page.evaluate(() => closedFrames), [1, 2, 3, 4, 5]);
  await page.tap('#keyboard');
  await keyboardOverlay(page, 0);
  await page.locator('#zoom[aria-pressed=false]').waitFor();
  assert.deepEqual(host.confirmations, ['0']);
  await page.close();
  console.log('Video kept previews current and continued through keyboard resizing without extra requests');
}

async function checkVideoReceiptPacing(browser) {
  const { page } = await mockVideoPage(browser);
  const advance = ms => page.clock.runFor(ms);
  const sequences = () => page.evaluate(() => receipts.map(r => r.sequence));
  await advance(100);
  await page.evaluate(() => { window.autoPaint = window.holdFeedback = true; packet(2); });
  await advance(80);
  assert.deepEqual(await sequences(), [1], 'Sparse pictures still get a full batching interval');
  await advance(10);
  await page.evaluate(() => { packet(2); packet(2); });
  await advance(200);
  assert.deepEqual(await sequences(), [1, 2], 'Only one request may be in flight');
  await page.evaluate(() => finishFeedback(false));
  await advance(5);
  assert.deepEqual(await sequences(), [1, 2, 4], 'An overdue batch sends the latest draw promptly');
  await page.evaluate(() => packet(2));
  await advance(40);
  await page.evaluate(() => finishFeedback(true));
  await advance(35);
  assert.deepEqual(await sequences(), [1, 2, 4], 'A failed reply cannot trigger a burst');
  await advance(15);
  assert.deepEqual(await sequences(), [1, 2, 4, 5], 'Only the remainder of the interval is due');
  await page.evaluate(() => packet(2));
  await advance(200);
  await page.evaluate(() => closeVideo());
  await page.locator('body[data-state=retrying] #recovery').waitFor();
  await page.evaluate(() => finishFeedback(false));
  await advance(100);
  assert.deepEqual(await sequences(), [1, 2, 4, 5], 'A closed stream cannot resume feedback');
  await page.close();
  console.log('Phone video passed coalesced receipts, slow and missing replies, and stream cleanup');
}

async function checkVideoProgress(browser) {
  const { page, host } = await mockVideoPage(browser);
  const advance = ms => page.clock.runFor(ms);
  const heartbeat = () => page.evaluate(() => packet(0));
  const sequences = () => page.evaluate(() => receipts.map(r => r.sequence));
  // An idle desktop needs no decoded pictures, even across multiple deadlines.
  for (let i = 0; i < 8; i++) {
    await advance(450);
    await heartbeat();
  }
  await advance(100);
  assert.deepEqual(await sequences(), [1, 2, 3, 4, 5, 6, 7, 8, 9]);
  await page.evaluate(() => { packet(2); packet(2); });
  for (let i = 0; i < 3; i++) {
    await advance(450);
    await heartbeat();
  }
  await advance(100);
  assert.equal((await sequences()).at(-1), 9, 'Heartbeat cannot acknowledge an unpainted picture');
  await page.evaluate(() => paint(10));
  await advance(100);
  assert.equal((await sequences()).at(-1), 10);
  assert.equal(await page.evaluate(() => receipts.at(-1).queue), 1);
  // Drawing 10 late must not restart the deadline for 11. A JPEG 204
  // response cannot confirm a fresh picture or re-enable controls.
  const [stale] = await Promise.all([page.waitForResponse('**/frame'), advance(200)]);
  assert.equal(stale.status(), 204);
  await page.locator('body[data-state=retrying] #recovery').waitFor();
  await page.evaluate(() => paint(11));
  assert.deepEqual(await page.evaluate(() => closedFrames), [1, 10, 11]);
  assert.equal(await page.isVisible('#video'), false);
  assert.equal(await page.isDisabled('#keyboard'), true);
  assert.deepEqual(host.confirmations, ['0', '0']);
  host.frame = 'image';
  await advance(120);
  await page.locator('body[data-state=connected] #screen').waitFor();
  assert.equal(await page.isEnabled('#keyboard'), true);
  assert.deepEqual(host.inputs, []);
  await page.close();
  console.log('Phone video passed idle heartbeats, stalled decode, late output and fresh JPEG recovery');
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
  if (!control) await checkMediaRecords(page);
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
  if (!control) {
    assert(await page.isHidden('#scroll-area'));
    assert((await page.locator('#focus-mode').boundingBox()).y >= 500);
    assert.equal(await page.innerText('#focus-mode'), '阅读');
  }
  assert.equal(await page.isVisible('#display-picker'), false);
  await page.tap('#details');
  await page.locator('#session-info[open]').waitFor();
  assert.equal(await page.innerText('#access'), control ? '可控制' : '仅查看');
  assert.equal(await page.innerText('#route'), control ? '公网中继' : '直连');
  assert.match(await page.innerText('#resolution'), /1280\s*×\s*800/);
  assert.match(await page.innerText('#remaining'), /^(30:00|29:[0-5]\d)$/);
  assert.equal(await page.isVisible('#typing-help'), false);
  await page.tap('#gesture-help');
  assert.equal(await page.isVisible('#control-help'), control);
  assert.equal(await page.isVisible('#typing-help'), control);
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
    assert.equal(next.headers()['x-jwm-data-saver'], '1');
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
    await checkQuietDesktop(page, host);
    await checkInterruptedInput(page, host);
  } else {
    await page.tap('#screen');
  }
  // Keep the 1280 × 800 frame pillarboxed with both thumb rails visible.
  await page.setViewportSize({ width: 720, height: 320 });
  await checkGestures(page, host, control);
  await checkShortcutKeys(page, host, control);
  await checkMobileTools(page, host, control);
  await checkTrackpad(page, host, control);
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

async function checkClipboard(browser) {
  const page = await browser.newPage({
    isMobile: true, hasTouch: true, viewport: { width: 320, height: 568 }, locale: 'zh-CN',
  });
  page.setDefaultTimeout(5000);
  const errors = [];
  page.on('pageerror', error => errors.push(error.message));
  const host = await mockDesktop(page, true);
  host.services = { clipboard: true, files: true };
  // Only the fake OS may observe these writes. Never read the user's clipboard.
  await page.addInitScript(() => {
    const state = window.copyTest = { mode: 'ok', writes: [], attempts: 0, reads: 0 };
    const clipboard = {
      readText() { state.reads++; throw new Error('unexpected local read'); },
      async write([item]) {
        state.attempts++;
        if (state.mode === 'blocked') throw new Error('blocked');
        state.writes.push(await (await item.getType('text/plain')).text());
      },
      async writeText(value) { state.writes.push(value); },
    };
    Object.defineProperty(navigator, 'clipboard', { get() {
      if (state.mode === 'missing') return undefined;
      if (state.mode === 'legacy') return { writeText: clipboard.writeText };
      return clipboard;
    } });
  });
  const requests = [];
  let hold, remote = '远程文字 🗒️\n第二行';
  await page.route('**/clipboard', async route => {
    const request = route.request();
    assert.equal(request.headers().authorization, 'Bearer test-grant');
    requests.push(request.postDataJSON());
    if (hold) await hold;
    if (typeof remote === 'number') return route.fulfill({ status: remote });
    await route.fulfill({ json: { text: remote } });
  });
  await page.goto(origin);
  await page.fill('#pin', '01234567');
  await page.tap('#connect');
  await page.locator('body[data-state=connected]').waitFor();
  await page.tap('#details');
  await Promise.all([page.waitForResponse('**/transfer.js'), page.tap('#transfer-tab')]);
  const receive = page.locator('#clipboard-receive');
  const preview = page.locator('#clipboard-result');
  const status = value => page.locator('#transfer-message').filter({ hasText: value }).waitFor();
  const writes = () => page.evaluate(() => copyTest.writes);
  assert.deepEqual(requests, []);
  await page.fill('#clipboard-text', '未发送的草稿');
  await page.tap('#transfer-tab');
  assert.equal(await page.inputValue('#clipboard-text'), '未发送的草稿');
  // The browser receives a promise during the gesture, before the host answers.
  let release;
  hold = new Promise(resolve => { release = resolve; });
  await receive.tap();
  await page.waitForFunction(() => copyTest.attempts === 1);
  assert.equal(await receive.isDisabled(), true);
  assert.deepEqual(await writes(), []);
  release();
  hold = null;
  await status('已复制到手机');
  assert.deepEqual(await writes(), [remote]);
  assert.equal(await preview.isVisible(), false);
  assert.equal(await page.inputValue('#clipboard-text'), '未发送的草稿');

  remote = '仅预览';
  await page.tap('#clipboard-get');
  await status('已取回');
  assert.equal(await preview.inputValue(), remote);
  assert.equal((await writes()).length, 1);
  await page.tap('#clipboard-copy');
  await status('已复制到手机');
  for (const value of [204, 403, '字'.repeat(11000)]) {
    remote = value;
    await receive.tap();
    await status(value === 403 ? '未授予' : '没有可读取');
    assert.equal(await preview.inputValue(), '');
    assert.equal((await writes()).length, 2);
  }
  for (const mode of ['blocked', 'missing']) {
    if (mode === 'missing') await page.setViewportSize({ width: 667, height: 375 });
    remote = mode;
    await page.evaluate(mode => { copyTest.mode = mode; }, mode);
    await receive.tap();
    await status('长按');
    assert.equal(await preview.inputValue(), remote);
    assert.equal(await preview.evaluate(t => t.selectionEnd - t.selectionStart), remote.length);
    assert.equal((await writes()).length, 2);
    await checkLayout(page);
    assert(await page.evaluate(() => {
      const buttons = [...document.querySelectorAll('#clipboard-tools button')];
      return buttons.every(b => b.offsetWidth >= 44 && b.offsetHeight >= 44 && b.scrollWidth <= b.clientWidth)
        && document.querySelector('#clipboard-copy').getBoundingClientRect().bottom
          <= document.querySelector('#transfer-message').getBoundingClientRect().top;
    }), 'Keep the retry target visible above the transfer status');
  }
  await page.evaluate(() => { copyTest.mode = 'legacy'; });
  await page.tap('#clipboard-copy');
  await status('已复制到手机');
  remote = '旧版浏览器';
  await receive.tap();
  await status('已复制到手机');
  assert.deepEqual((await writes()).slice(-2), ['missing', remote]);

  await page.evaluate(() => { copyTest.mode = 'ok'; });
  hold = new Promise(resolve => { release = resolve; });
  await Promise.all([page.waitForRequest('**/clipboard'), receive.tap()]);
  await page.tap('#devices-tab');
  release();
  await page.tap('#transfer-tab');
  assert.equal(await page.inputValue('#clipboard-text'), '未发送的草稿');
  assert.equal(await preview.inputValue(), '');
  assert.equal((await writes()).length, 4);
  await page.tap('#close-info');
  await page.tap('#details');
  await page.tap('#transfer-tab');
  assert.equal(await page.inputValue('#clipboard-text'), '');
  assert.equal(await page.evaluate(() => copyTest.reads), 0);
  assert.deepEqual(requests, Array(9).fill({ op: 'read' }));
  assert.deepEqual(errors, []);
  await page.close();
  console.log('Phone clipboard passed one-tap receive, preview, limits, manual fallback and cancellation');
}

async function checkPairFallback(browser) {
  const page = await browser.newPage({ isMobile: true, hasTouch: true, viewport: { width: 390, height: 844 } });
  page.setDefaultTimeout(5000);
  const host = await mockDesktop(page, false);
  // Browsers without a durable signing-key store may only use a manual
  // PIN, and a future layout version cannot accidentally enable cropping.
  host.layout = { schema_version: 2, width: 1280, height: 800, monitors: [
    { name: 'Left', origin: [0, 0], size: [640, 800] },
    { name: 'Right', origin: [640, 0], size: [640, 800] },
  ] };
  await page.addInitScript(() => Object.defineProperty(window, 'indexedDB', { value: undefined }));
  const machine = 'a'.repeat(64), secret = 'b'.repeat(64);
  let enrolled = false;
  await page.route('**/challenge', route => route.fulfill({ json: {
    machine, enrolled, challenge: 'jwm-phone-v1:' + machine + ':' + 'c'.repeat(64),
  } }));
  await page.goto(origin + '/connect#pair=' + secret);
  await page.locator('#connect:enabled').waitFor();
  assert.equal(page.url(), origin + '/connect');
  assert.equal((await page.innerText('body')).includes(secret), false);
  assert.match(await page.innerText('#pair-error'), /无法保存配对/);
  await page.fill('#pin', '01234567');
  await page.tap('#connect');
  await page.locator('body[data-state=connected]').waitFor();
  assert.equal(await page.isVisible('#device-hint'), false);
  assert.equal(await page.isVisible('#display-picker'), false);
  await Promise.all([page.waitForResponse('**/disconnect'), page.tap('#disconnect')]);
  enrolled = true;
  await page.reload();
  await page.locator('#connect:enabled').waitFor();
  assert.equal(await page.isVisible('#pin'), false);
  assert.match(await page.innerText('#pair-error'), /无法读取配对/);
  assert.equal(await page.isVisible('#remote'), false);
  await page.close();
  console.log('Phone browser passed unavailable storage and unknown display layout');
}

async function checkSharedLink(browser) {
  const page = await browser.newPage({
    isMobile: true, hasTouch: true, viewport: { width: 390, height: 844 }, serviceWorkers: 'block',
  });
  page.setDefaultTimeout(5000);
  const host = await mockDesktop(page, true);
  const machine = 'd'.repeat(64);
  let paired = false, calls = 0, publicKey;
  await page.route('**/challenge', route => route.fulfill({ json: {
    machine, enrolled: true, browser_codes: true, adding: !paired,
    challenge: 'jwm-phone-v1:' + machine + ':' + 'c'.repeat(64),
  } }));
  await page.route('**/pair', route => {
    calls++;
    const proof = route.request().postDataJSON();
    assert.equal(proof.pin, undefined);
    assert.equal(proof.invitation, undefined);
    assert.equal(proof.signature.length, 64);
    if (!publicKey) publicKey = proof.public_key;
    assert.deepEqual(proof.public_key, publicKey);
    if (paired) assert.equal(proof.browser_code, undefined);
    else if (proof.browser_code !== '01234567') return route.fulfill({ status: 401 });
    paired = true;
    return route.fulfill({ json: {
      remembered: 'test-pc', token: 'test-grant', allow_input: true, relayed: true,
      session_seconds: 1800, idle_seconds: 90,
    } });
  });
  const bookmark = origin + '/connect';
  await page.goto(bookmark + '/');
  await page.locator('#pair-form[data-enroll] #pin:enabled').waitFor();
  assert.equal(page.url(), bookmark);
  assert.equal(calls, 0, 'opening a shared bookmark should not attempt enrollment');
  await page.tap('#check-browser');
  await page.locator('#pair-form[data-enroll] #pin:enabled').waitFor();
  for (const [width, height, colorScheme] of [[320, 568, 'dark'], [640, 320, 'light'], [390, 844, 'light']]) {
    await page.setViewportSize({ width, height });
    await page.emulateMedia({ colorScheme });
    assert(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
    assert((await page.locator('#connect').boundingBox()).height >= 44);
  }
  await page.fill('#pin', '123');
  await page.tap('#connect');
  assert.equal(calls, 0);
  await page.fill('#pin', '12345678');
  await page.tap('#connect');
  await page.locator('#pair-error').filter({ hasText: '不正确' }).waitFor();
  assert.equal(await page.inputValue('#pin'), '');
  assert(await page.isHidden('#remote'));
  await page.locator('#pin').evaluate(input => {
    const clipboardData = new DataTransfer();
    clipboardData.setData('text/plain', '0123 4567');
    input.dispatchEvent(new ClipboardEvent('paste', { clipboardData, cancelable: true }));
  });
  assert.equal(await page.inputValue('#pin'), '01234567');
  await page.press('#pin', 'Enter');
  await page.locator('body[data-state=connected]').waitFor();
  assert.equal(page.url(), bookmark);
  assert.equal(await page.evaluate(() => localStorage.length + sessionStorage.length), 0);
  await page.tap('#details');
  await page.evaluate(() => Object.defineProperty(navigator, 'clipboard', {
    configurable: true, value: { writeText: async url => { window.copiedURL = url; } },
  }));
  await page.tap('#copy-link');
  assert.equal(await page.evaluate(() => window.copiedURL), bookmark);
  await page.evaluate(() => Object.defineProperty(navigator, 'clipboard', { value: undefined }));
  await page.tap('#copy-link');
  assert.equal(await page.inputValue('#link-address'), bookmark);
  assert(await page.isVisible('#link-address'));
  await page.tap('#close-info');
  host.resendOnReset = true;
  host.frame = 'image';
  await page.reload();
  await page.locator('body[data-state=connected]').waitFor();
  assert.equal(calls, 3);
  await page.close();
  console.log('Shared bookmark, browser code, clipboard fallback and key reuse passed');
}

async function checkZoomDetail(browser) {
  const page = await browser.newPage({ isMobile: true, hasTouch: true, viewport: { width: 844, height: 390 } });
  page.setDefaultTimeout(5000);
  const start = Date.UTC(2026, 0, 1);
  await page.clock.install({ time: start });
  await page.clock.pauseAt(start + 10000);
  const host = await mockDesktop(page, true);
  host.detailImage = await page.evaluate(() => {
    const canvas = document.createElement('canvas');
    canvas.width = 2560;
    canvas.height = 1600;
    return canvas.toDataURL('image/jpeg').split(',')[1];
  });
  await page.goto(origin);
  await page.fill('#pin', '01234567');
  await page.tap('#connect');
  await page.locator('body[data-state=connected]').waitFor();
  const next = async (ms, detail) => {
    host.frame = 'image';
    host.revision = String(Number(host.revision) + 1);
    const [frame] = await Promise.all([page.waitForResponse('**/frame'), page.clock.fastForward(ms)]);
    assert.equal(frame.request().headers()['x-jwm-detail'], detail ? '1' : undefined);
    await page.locator('#retry:enabled').waitFor({ state: 'attached' });
    assert.equal(await page.innerText('#resolution'), detail ? '2560 × 1600' : '1280 × 800');
    assert.equal(await page.locator('#detail-quality').evaluate(e => e.hidden), !detail);
  };
  await page.tap('#pointer-mode');
  await page.tap('#zoom');
  const box = () => page.locator('#viewport').boundingBox();
  const aim = () => page.locator('#aim').boundingBox();
  const before = [await box(), await aim()];
  await next(110, true);
  assert.deepEqual([await box(), await aim()], before);
  assert.equal(await page.innerText('#magnification'), '250%');
  // On a slow connection the first failed HD fetch must keep the zoom,
  // recover with a fresh overview, then try detail again after 30 seconds.
  host.frame = 'offline';
  await page.clock.fastForward(110);
  await page.locator('body[data-state=retrying] #retry:enabled').waitFor();
  await next(400, false);
  assert.deepEqual([await box(), await aim()], before);
  await next(30001, true);
  assert.deepEqual([await box(), await aim()], before);
  await page.tap('#zoom');
  await next(110, false);
  assert.deepEqual(host.inputs, []);
  await page.close();
  console.log('Zoom detail, stable crosshair, slow-link fallback and return to overview passed');
}

async function checkDisplays(browser) {
  const page = await browser.newPage({
    isMobile: true, hasTouch: true, viewport: { width: 390, height: 844 }, serviceWorkers: 'block',
  });
  page.setDefaultTimeout(5000);
  const start = Date.UTC(2026, 0, 1);
  await page.clock.install({ time: start });
  await page.clock.pauseAt(start + 10000);
  const host = await mockDesktop(page, true);
  // The host scales the complete root by 1/2 for this JPEG. The right
  // monitor's top edge is offset, leaving a gap in the desktop.
  host.layout = { schema_version: 1, width: 2560, height: 1600, monitors: [
    { name: 'Left', origin: [0, 0], size: [1120, 1600] },
    { name: 'Right', origin: [1120, 200], size: [1440, 900] },
  ] };
  await page.goto(origin);
  await page.fill('#pin', '01234567');
  await page.tap('#connect');
  const connected = () => page.locator('body[data-state=connected] #screen').waitFor();
  await connected();
  const select = async value => {
    host.frame = 'image';
    const [frame] = await Promise.all([page.waitForRequest('**/frame'), page.selectOption('#display', value)]);
    assert.equal(frame.headers()['x-jwm-frame'], '0');
    assert.equal(frame.headers()['x-jwm-layout'], '1');
  };
  await select('1');
  await connected();
  assert.equal(await page.innerText('#display-caption'), '2/2');
  const rect = () => page.locator('#viewport').boundingBox();
  const box = await rect();
  assert(Math.abs(box.width / box.height - 1.6) < .001);
  const x = box.x + box.width / 2, y = box.y + box.height / 2;
  const input = type => page.waitForResponse(r => r.url().endsWith('/input') && r.request().postDataJSON().type === type);
  const tap = async () => {
    const [response] = await Promise.all([input('tap'), page.touchscreen.tap(x, y)]);
    const action = response.request().postDataJSON();
    assert(Math.abs(action.x - (1120 + 719.5) / 2559) < .002);
    assert(Math.abs(action.y - (200 + 449.5) / 1599) < .002);
  };
  await tap();
  await page.tap('#zoom');
  await tap();
  await page.tap('#zoom');
  // Zoom around a direct touch in local monitor coordinates, before
  // the monitor's offset and scale are applied to outgoing input.
  const [picked] = await Promise.all([input('tap'), page.touchscreen.tap(x + box.width * .2, y)]);
  await page.tap('#zoom');
  const [centered] = await Promise.all([input('tap'), page.touchscreen.tap(x, y)]);
  assert(Math.abs(picked.request().postDataJSON().x - centered.request().postDataJSON().x) < .002);
  await page.tap('#zoom');
  for (const pad of [false, true]) {
    if (pad) await page.tap('#pointer-mode');
    await page.tap('#zoom');
    for (const [width, height] of [[280, 620], [320, 568], [345, 740], [460, 880], [660, 310], [844, 390], [390, 844]]) {
      await page.setViewportSize({ width, height });
      await checkLayout(page);
      assert.equal(await page.isVisible('#pan-view'), !pad);
      const picker = await page.locator('#display-picker').boundingBox();
      assert(picker.width >= 44 && picker.height >= 44 && picker.x + picker.width <= width);
    }
    await page.tap('#zoom');
  }
  await tap();
  await page.tap('#pointer-mode');
  const client = await page.context().newCDPSession(page);
  const touch = (type, points) => client.send('Input.dispatchTouchEvent', { type, touchPoints: points });
  // Scrolling targets the same point as a tap on this cropped monitor,
  // even when a fast move takes the fingertips beyond its top edge.
  const pair = dy => [-35, 35].map((dx, id) => ({ id, x: x + dx, y: y + dy }));
  await touch('touchStart', pair(0));
  await touch('touchMove', pair(-130));
  const [wheel] = await Promise.all([input('scroll'), touch('touchEnd', [])]);
  const action = wheel.request().postDataJSON();
  assert.equal(action.dy, 5);
  assert(Math.abs(action.x - (1120 + 719.5) / 2559) < .002);
  assert(Math.abs(action.y - (200 + 449.5) / 1599) < .002);
  // If a drag finishes while down is in flight, up carries the final
  // motion on the same monitor. A subsequent tap remains a separate edge.
  const drag = host.inputs.length;
  let acknowledge;
  host.holdInput = new Promise(resolve => { acknowledge = resolve; });
  await page.tap('#pad-drag');
  await touch('touchStart', [{ x, y }]);
  await Promise.all([page.waitForRequest('**/input'), touch('touchMove', [{ x: x + 24, y }])]);
  await touch('touchMove', [{ x: x + 52, y }]);
  await touch('touchEnd', []);
  await page.touchscreen.tap(x, y);
  const clicked = input('tap');
  acknowledge();
  await clicked;
  host.holdInput = null;
  const sent = host.inputs.slice(drag);
  assert.deepEqual(sent.map(a => a.type), ['down', 'up', 'tap']);
  assert(Math.abs(sent[1].x - (1120 + 1439 * (.5 + 52 / box.width)) / 2559) < .002);
  assert.equal(sent[1].y, sent[0].y);
  // Switch in the middle of a drag. A fresh JPEG must arrive before any
  // further input, and lifting the original finger must not click or move.
  const before = host.inputs.length;
  await page.tap('#pad-drag');
  await touch('touchStart', [{ x, y }]);
  await Promise.all([input('move'), touch('touchMove', [{ x: x + 24, y }])]);
  let release;
  host.holdFrame = new Promise(resolve => { release = resolve; });
  await Promise.all([input('release'), select('0')]);
  assert.equal(await page.isVisible('#screen'), false);
  assert.equal(await page.isDisabled('#keyboard'), true);
  await touch('touchEnd', []);
  release();
  await connected();
  assert.deepEqual(host.inputs.slice(before).map(a => a.type), ['down', 'move', 'release']);
  const left = await rect();
  assert(Math.abs(left.width / left.height - .7) < .001);
  await client.detach();
  await select('all');
  await connected();
  assert.equal(await page.locator('#viewport[data-crop]').count(), 0);
  assert.equal(await page.innerText('#display-caption'), '切屏');
  await Promise.all([page.waitForResponse('**/disconnect'), page.press('#disconnect', 'Enter')]);
  assert.equal(await page.locator('#display option').count(), 0);
  await page.close();
  console.log('Phone browser passed multi-display selection, crop coordinates and drag release');
}

async function checkTyping(page, host) {
  const start = host.inputs.length;
  const sent = fn => Promise.all([page.waitForResponse('**/input'), fn()]);
  await page.tap('#keyboard');
  for (const [width, height] of [[280, 560], [320, 340], [375, 420], [390, 450], [425, 480], [560, 320], [844, 390], [480, 142]]) {
    await page.setViewportSize({ width, height });
    await page.waitForFunction(h => document.getElementById('remote').offsetHeight === h, height);
    await checkLayout(page);
    assert.equal(await page.isVisible('#typing-tools'), height >= 320);
    assert.equal(await page.isVisible('#typing-tools #edit-line'), height >= 320 && width >= 375);
    assert.equal(await page.isVisible('#ime'), true);
    assert.equal(await page.isVisible('#jwm-toggle'), false);
  }
  await page.setViewportSize({ width: 390, height: 420 });
  await sent(() => page.tap('#ime'));
  await sent(() => page.keyboard.insertText('nihao'));
  await sent(() => page.tap('#typing-tools [data-key="1"]'));
  await page.tap('#symbols');
  await sent(() => page.tap('#typing-tools [data-key="/"]'));
  await page.tap('#more-keys');
  await checkLayout(page);
  await sent(() => page.tap('[data-key="Ctrl+ArrowRight"]'));
  await page.tap('#more-keys');
  assert.equal(await page.evaluate(() => document.activeElement.id), 'typing');
  await sent(() => page.keyboard.press('Control+s'));
  await sent(() => page.keyboard.press('Backspace'));
  await sent(() => page.locator('#typing').evaluate(input => {
    const compose = (type, data) => input.dispatchEvent(new CompositionEvent(type, { data }));
    const edit = (type, data) => {
      input.value = data;
      input.dispatchEvent(new InputEvent('input', { inputType: type, data }));
    };
    compose('compositionstart', '');
    edit('insertCompositionText', 'n');
    input.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter' }));
    compose('compositionend', '');
    compose('compositionstart', '');
    edit('insertCompositionText', 'a');
    compose('compositionend', 'abc');
    edit('insertFromComposition', 'abc');
  }).then(() => page.clock.runFor(1)));
  await sent(() => page.locator('#typing').evaluate(input => {
    input.dispatchEvent(new InputEvent('beforeinput', { cancelable: true, inputType: 'insertLineBreak' }));
  }));
  const paste = text => page.locator('#typing').evaluate((input, value) => {
    const clipboardData = new DataTransfer();
    clipboardData.setData('text/plain', value);
    input.dispatchEvent(new ClipboardEvent('paste', { clipboardData, cancelable: true }));
  }, text);
  await paste('first\nsecond');
  assert.match(await page.innerText('#notice'), /换行/);
  await paste('a'.repeat(129));
  assert.match(await page.innerText('#notice'), /128/);
  await sent(() => paste('X'.repeat(128)));
  const key = value => ({ type: 'key', key: value });
  assert.deepEqual(host.inputs.slice(start), [
    key('Ctrl+Space'), { type: 'text', text: 'nihao' }, key('1'), key('/'),
    key('Ctrl+ArrowRight'), key('Ctrl+S'), key('Backspace'),
    { type: 'text', text: 'abc' }, key('Enter'), { type: 'text', text: 'X'.repeat(128) },
  ]);
  const draft = host.inputs.length;
  await page.tap('#more-keys');
  await page.tap('#edit-line');
  await page.keyboard.insertText('hostname -Ix');
  await page.keyboard.press('Backspace');
  await checkLayout(page);
  assert.equal(await page.inputValue('#typing'), 'hostname -I');
  assert.equal(await page.isHidden('#basic-keys'), true);
  await paste('hidden\nnewline');
  assert.equal(await page.inputValue('#typing'), 'hostname -I');
  assert.equal(host.inputs.length, draft);
  await sent(() => page.tap('#send-line'));
  await page.tap('#more-keys');
  await page.tap('#edit-line');
  await page.keyboard.insertText('cancel me');
  await page.tap('#cancel-line');
  assert.equal(await page.inputValue('#typing'), '\u200b');
  assert.deepEqual(host.inputs.slice(draft), [{ type: 'text', text: 'hostname -I' }]);
  const shift = host.inputs.length;
  await sent(() => page.tap('#shift-tap'));
  await sent(() => page.keyboard.press('Shift+ArrowLeft'));
  await sent(() => page.keyboard.press('Shift+Tab'));
  assert.deepEqual(host.inputs.slice(shift), ['Shift', 'Shift+ArrowLeft', 'Shift+Tab'].map(key));
  for (const [width, height] of [[280, 560], [480, 142]]) {
    await page.setViewportSize({ width, height });
    await page.waitForFunction(h => document.getElementById('remote').offsetHeight === h, height);
    await page.tap('#more-keys');
    await page.tap('#typing-edit [data-bank="shift"]');
    await checkLayout(page);
    const selection = host.inputs.length;
    for (const combo of ['Shift', 'Shift+ArrowRight', 'Shift+Enter']) {
      await sent(() => page.tap(`#bank-keys [data-key="${combo}"]`));
    }
    assert.deepEqual(host.inputs.slice(selection), ['Shift', 'Shift+ArrowRight', 'Shift+Enter'].map(key));
    assert.equal(await page.evaluate(() => document.activeElement.id), 'typing');
    await page.tap('#typing-edit [data-bank="terminal"]');
    await checkLayout(page);
    const index = host.inputs.length;
    for (const combo of ['Ctrl+Shift+C', 'Ctrl+Shift+V', 'Ctrl+C']) {
      await sent(() => page.tap(`#bank-keys [data-key="${combo}"]`));
    }
    assert.deepEqual(host.inputs.slice(index), ['Ctrl+Shift+C', 'Ctrl+Shift+V', 'Ctrl+C'].map(key));
    await page.tap('#edit-line');
    await checkLayout(page);
    await page.keyboard.insertText('x'.repeat(129));
    assert.equal(await page.innerText('#line-count'), '129/128');
    assert(await page.isDisabled('#send-line'));
    await page.keyboard.press('Backspace');
    assert.equal(await page.innerText('#line-count'), '128/128');
    host.rejectInput = true;
    await sent(() => page.tap('#send-line'));
    await page.waitForFunction(() => document.getElementById('line-feedback').textContent.includes('键盘布局'));
    assert.equal(await page.inputValue('#typing'), 'x'.repeat(128));
    host.rejectInput = false;
    let acknowledge;
    host.holdInput = new Promise(resolve => { acknowledge = resolve; });
    await Promise.all([page.waitForRequest('**/input'), page.tap('#send-line')]);
    assert(await page.isDisabled('#send-line') && await page.isDisabled('#cancel-line'));
    await page.keyboard.press('Enter');
    assert.equal(await page.inputValue('#typing'), 'x'.repeat(128));
    await sent(acknowledge);
    host.holdInput = null;
    await page.locator('#line-meta').waitFor({ state: 'hidden' });
    assert.equal(host.inputs.length, index + 5);
  }
  await page.setViewportSize({ width: 390, height: 420 });
  await page.waitForFunction(() => document.getElementById('remote').offsetHeight === 420);
  // Hold a real touch through a slow response. No queued repeats or extra
  // synthesized click may arrive after touchend.
  const client = await page.context().newCDPSession(page);
  const box = await page.locator('[data-key="Backspace"]').boundingBox();
  const down = () => client.send('Input.dispatchTouchEvent', { type: 'touchStart', touchPoints: [
    { x: box.x + box.width / 2, y: box.y + box.height / 2 },
  ] });
  const up = type => client.send('Input.dispatchTouchEvent', { type, touchPoints: [] });
  const before = host.inputs.length;
  let release;
  host.holdInput = new Promise(resolve => { release = resolve; });
  await down();
  await Promise.all([page.waitForRequest('**/input'), page.clock.runFor(450)]);
  await page.clock.runFor(600);
  await up('touchEnd');
  await sent(release);
  host.holdInput = null;
  await down();
  await up('touchCancel');
  await page.clock.runFor(600);
  await down();
  await sent(() => page.clock.runFor(400));
  await sent(() => page.clock.runFor(90));
  await up('touchEnd');
  await page.clock.runFor(600);
  await sent(() => page.keyboard.press('Enter'));
  assert.deepEqual(host.inputs.slice(before), [...Array(3).fill(key('Backspace')), key('Enter')]);
  await client.detach();
  await page.tap('#keyboard');
  assert.equal(await page.isHidden('#ime'), true);
  assert.equal(await page.isVisible('#jwm-toggle'), true);
}

async function checkChinese(page, host) {
  const start = host.inputs.length;
  const sent = fn => Promise.all([page.waitForResponse('**/input'), fn().then(() => page.clock.runFor(1))]);
  const client = await page.context().newCDPSession(page);
  const composing = text => client.send('Input.imeSetComposition', {
    text, selectionStart: text.length, selectionEnd: text.length,
  });
  const commit = text => client.send('Input.insertText', { text });
  await page.tap('#keyboard');
  // Blurring an active IME can synchronously emit compositionend with the
  // unfinished Pinyin. Dismissing the keyboard is not a candidate selection.
  await composing('nihao');
  await page.tap('#keyboard');
  await page.clock.runFor(20);
  assert.equal(host.inputs.length, start);
  await page.tap('#keyboard');
  // Interrupting an unprocessed commit must not send it later.
  await composing('zhongduan');
  await commit('中断');
  await page.evaluate(() => window.dispatchEvent(new Event('blur')));
  await page.clock.runFor(20);
  assert.equal(host.inputs.length, start);
  // A real ASCII choice may equal the pre-edit. A following key must
  // flush it in order even if the timer has not run yet.
  await composing('abc');
  await commit('abc');
  await Promise.all([
    page.waitForResponse(r => r.url().endsWith('/input') && r.request().postDataJSON().key === 'Enter'),
    page.keyboard.press('Enter'),
  ]);
  assert.deepEqual(host.inputs.slice(start), [{ type: 'text', text: 'abc' }, { type: 'key', key: 'Enter' }]);
  const chineseStart = host.inputs.length;
  await composing('ni');
  await composing('nihao');
  assert.equal(await page.innerText('#preedit'), 'nihao');
  await page.tap('#basic-keys [data-key="Enter"]');
  assert.match(await page.innerText('#notice'), /选词/);
  assert.equal(host.inputs.length, chineseStart);
  await sent(() => commit('你好'));
  assert.equal(await page.isHidden('#preedit'), true);
  await composing('quxiao');
  await composing('');
  assert.equal(host.inputs.length, chineseStart + 1);
  // A delayed echo must not double a commit. Two real identical choices
  // in succession still need to reach the remote application.
  for (let i = 0; i < 2; i++) {
    await sent(() => page.locator('#typing').evaluate(input => {
      input.dispatchEvent(new CompositionEvent('compositionstart'));
      input.dispatchEvent(new CompositionEvent('compositionend', { data: '好' }));
    }));
    await page.clock.runFor(30);
    await page.locator('#typing').evaluate(input => {
      input.value = '好';
      input.dispatchEvent(new InputEvent('input', { inputType: 'insertFromComposition', data: '好' }));
    });
  }
  await sent(() => commit('，JWM！'));
  await sent(() => page.keyboard.press('Backspace'));
  await commit('禁止\u202e隐藏');
  assert.match(await page.innerText('#notice'), /控制符/);
  await page.tap('#typing-tools #edit-line');
  await commit('已选词');
  await page.locator('#typing').evaluate(field => field.setSelectionRange(1, 3));
  await composing('pinyin');
  await page.tap('#details');
  await page.clock.runFor(20);
  await page.tap('#close-info');
  await page.tap('#edit-line');
  assert.equal(await page.inputValue('#typing'), '已选词');
  assert.deepEqual(await page.locator('#typing').evaluate(field => [field.selectionStart, field.selectionEnd]), [1, 3]);
  await page.tap('#cancel-line');
  await page.tap('#typing-tools #edit-line');
  const shortHeight = (await page.locator('#typing').boundingBox()).height;
  await composing('ceshi');
  assert(await page.isDisabled('#send-line'));
  await commit('测试');
  await commit('𠮷'.repeat(126));
  assert.equal(await page.innerText('#line-count'), '128/128');
  assert((await page.locator('#typing').boundingBox()).height > shortHeight * 2);
  await checkLayout(page);
  assert.equal(await page.isDisabled('#send-line'), false);
  await commit('字');
  assert.equal(await page.innerText('#line-count'), '129/128');
  assert(await page.isDisabled('#send-line'));
  await page.keyboard.press('Backspace');
  await sent(() => page.tap('#send-line'));
  await page.locator('#line-meta').waitFor({ state: 'hidden' });
  await page.tap('#keyboard');
  await client.detach();
  assert.deepEqual(host.inputs.slice(chineseStart), [
    ...['你好', '好', '好', '，JWM！'].map(text => ({ type: 'text', text })),
    { type: 'key', key: 'Backspace' }, { type: 'text', text: '测试' + '𠮷'.repeat(126) },
  ]);
}

async function checkDraftResume(page, host) {
  const start = host.inputs.length;
  const input = page.locator('#typing');
  const text = '编辑中文，保留这段内容';
  await page.tap('#edit-line');
  await page.keyboard.insertText(text);
  await input.evaluate(field => {
    field.setSelectionRange(2, 4);
    field.blur();
  });
  assert.equal(await input.inputValue(), '');
  const resume = async () => {
    assert.equal(await page.getAttribute('#edit-line', 'aria-label'), '恢复整行草稿');
    await page.tap('#edit-line');
    assert.equal(await input.inputValue(), text);
    assert.deepEqual(await input.evaluate(field => [field.selectionStart, field.selectionEnd]), [2, 4]);
  };
  // A saved line must not take over the live keyboard shortcut.
  await page.tap('#keyboard');
  assert.equal(await page.isVisible('#send-line'), false);
  assert.equal(await page.getAttribute('#keyboard', 'aria-pressed'), 'true');
  await page.tap('#keyboard');
  await resume();
  // An incomplete candidate cannot replace the last confirmed selection.
  await input.evaluate(field => {
    field.dispatchEvent(new CompositionEvent('compositionstart'));
    field.setRangeText('pinyin');
    window.dispatchEvent(new Event('offline'));
  });
  host.frame = 'image';
  await page.evaluate(() => window.dispatchEvent(new Event('online')));
  await page.locator('body[data-state=connected]').waitFor();
  await resume();
  await page.tap('#cancel-line');
  await page.tap('#keyboard');
  assert.equal(await page.getAttribute('#keyboard', 'aria-label'), '手机键盘');
  assert.equal(await page.innerText('#edit-line'), '整行');
  assert.equal(host.inputs.length, start);
  // An editor hidden before dispatch must remain linked to its queued
  // submission. Clear it on success and never offer to send it twice.
  let release;
  host.holdInput = new Promise(resolve => { release = resolve; });
  await page.tap('#more-keys');
  await Promise.all([page.waitForRequest('**/input'), page.tap('[data-key="Tab"]')]);
  await page.tap('#edit-line');
  await page.keyboard.insertText(text);
  await page.tap('#send-line');
  await input.evaluate(field => field.blur());
  assert.equal(await page.getAttribute('#edit-line', 'aria-label'), '恢复整行草稿');
  const ack = page.waitForResponse(r => r.url().endsWith('/input') && r.request().postDataJSON().text === text);
  release();
  await ack;
  host.holdInput = null;
  await page.locator('#edit-line:not([data-draft])').waitFor();
  assert.deepEqual(host.inputs.slice(start), [{ type: 'key', key: 'Tab' }, { type: 'text', text }]);
}

async function checkNativeKeys(browser) {
  const page = await browser.newPage({ isMobile: true, hasTouch: true, viewport: { width: 320, height: 568 } });
  page.setDefaultTimeout(5000);
  const start = Date.UTC(2026, 0, 1);
  await page.clock.install({ time: start });
  await page.clock.pauseAt(start + 10000);
  const host = await mockDesktop(page, true);
  host.textLimit = 128;
  host.unicode = true;
  host.remembered = 'w'.repeat(48);
  const items = [
    { id: 'app_launcher', label: '启动器' }, { id: 'window_switcher', label: '切窗口' },
    { id: 'toggle_expose', label: '总览' }, { id: 'show_desktop', label: '桌面' },
    { id: 'clipboard_picker', label: '剪贴板' }, { id: 'prev_tag', label: '上一区' },
    { id: 'next_tag', label: '下一区' }, { id: 'control_center', label: '控制台' },
    { id: 'notification_center', label: '通知' }, { id: 'calendar', label: '日历' },
  ];
  host.shortcuts = [
    { title: '常用', items }, { title: '窗口', items: [] },
    { title: '工作区', items: [{ id: 'tag2', label: '2' }] },
    { title: '布局', items: [] }, { title: '分屏', items: [] },
  ];
  await page.goto(origin);
  await page.fill('#pin', '01234567');
  await page.tap('#connect');
  await page.locator('body[data-state=connected] #screen').waitFor();
  // A full-length ID must truncate inside the toolbar, not widen the page.
  assert.equal(await page.textContent('#status'), host.remembered);
  await checkLayout(page);
  assert.equal(await page.locator('#key-switches button:visible').count(), 6);
  assert.equal(await page.locator('#session-bar button:visible').count(), 3);
  assert.deepEqual(await page.locator('#view-tools button:visible').evaluateAll(items => items.map(b => b.id)),
    ['zoom-out', 'zoom', 'zoom-in', 'zoom-fill', 'pad-drag']);
  assert.equal(await page.innerText('#pad-drag'), '拖动');
  assert.equal(await page.isVisible('#basic-keys'), false);
  await page.setViewportSize({ width: 844, height: 390 });
  const safe = await page.addStyleTag({ content: '#remote { padding: 0 47px 21px; }' });
  await checkLayout(page);
  const view = await page.locator('#stage').boundingBox();
  assert.equal(view.height, 369);
  assert(view.width >= 369 * 1.6);
  await page.tap('#jwm-toggle');
  await checkLayout(page);
  await safe.evaluate(tag => tag.remove());
  assert.equal(await page.isVisible('#basic-keys'), false);
  assert.equal(await page.locator('#jwm-keys button').count(), 10);
  for (const [width, height] of [[280, 568], [320, 568], [390, 844], [560, 320], [568, 320], [609, 320], [844, 390]]) {
    await page.setViewportSize({ width, height });
    await checkLayout(page);
    assert.equal(await page.getAttribute('#jwm-toggle', 'aria-expanded'), 'true');
  }
  await Promise.all([page.waitForResponse('**/input'), page.tap('[data-action="app_launcher"]')]);
  assert.equal(await page.isVisible('#basic-keys'), true);
  await page.tap('#jwm-toggle');
  await page.tap('#jwm-groups button:text("工作区")');
  await Promise.all([page.waitForResponse('**/input'), page.tap('[data-action="tag2"]')]);
  assert.equal(await page.isVisible('#jwm-keys'), true);
  await page.tap('#more-keys');
  await page.tap('[data-bank=common]');
  assert.equal(await page.isVisible('#bank-keys[data-bank="common"]'), true);
  assert.equal(await page.isVisible('#jwm-keys'), false);
  assert.deepEqual(host.inputs, [{ type: 'jwm', action: 'app_launcher' }, { type: 'jwm', action: 'tag2' }]);
  await page.tap('#more-keys');
  await checkTyping(page, host);
  await checkChinese(page, host);
  await checkDraftResume(page, host);
  await page.close();
  console.log('Phone browser passed JWM shortcuts, keyboard focus, native Chinese IME, paste, editing and repeat');
}

async function checkMobileUxUpgrades(browser) {
  const page = await browser.newPage({
    isMobile: true, hasTouch: true, locale: 'zh-CN', viewport: { width: 390, height: 844 }, serviceWorkers: 'block',
  });
  page.setDefaultTimeout(5000);
  const errors = [];
  page.on('pageerror', error => errors.push(error.message));
  const start = Date.UTC(2026, 0, 1);
  await page.clock.install({ time: start });
  await page.clock.pauseAt(start + 10000);
  await page.addInitScript(() => {
    const ux = window.uxTest = { vibrates: [], wakeRequests: 0, wakeReleases: 0, activeWake: 0 };
    navigator.vibrate = pattern => { ux.vibrates.push(pattern); return true; };
    Object.defineProperty(navigator, 'wakeLock', {
      configurable: true,
      value: {
        async request(type) {
          ux.wakeRequests++;
          ux.activeWake++;
          const listeners = [];
          return {
            type,
            released: false,
            addEventListener(name, fn) { if (name === 'release') listeners.push(fn); },
            async release() {
              if (this.released) return;
              this.released = true;
              ux.wakeReleases++;
              ux.activeWake--;
              for (const fn of listeners) fn();
            },
          };
        },
      },
    });
  });
  const host = await mockDesktop(page, true);
  host.services = { clipboard: true, files: true };
  host.textLimit = 128;
  host.unicode = true;
  host.horizontalScroll = true;

  const fileOps = [];
  let holdAppend, nextUploadId = 1;
  const uploaded = new Map();
  await page.route('**/files', async route => {
    const req = route.request().postDataJSON();
    fileOps.push(req.op);
    if (req.op === 'begin') {
      const id = 'up-' + nextUploadId++;
      uploaded.set(id, { name: req.name, chunks: [] });
      return route.fulfill({ json: { id, chunk: 4096 } });
    }
    if (req.op === 'append') {
      if (holdAppend) await holdAppend;
      uploaded.get(req.id).chunks.push(req.data);
      return route.fulfill({ status: 204 });
    }
    if (req.op === 'finish' || req.op === 'cancel') return route.fulfill({ status: 204 });
    if (req.op === 'list') {
      return route.fulfill({ json: { files: [{ name: 'note.txt', size: 11, version: 'v1' }] } });
    }
    if (req.op === 'download') {
      return route.fulfill({ json: { size: 11, data: Buffer.from('hello world').toString('base64') } });
    }
    return route.fulfill({ status: 400 });
  });

  await page.goto(origin);
  // 1. Viewport anti-overscroll and format-detection meta.
  const meta = await page.evaluate(() => ({
    tel: document.querySelector('meta[name="format-detection"]')?.content,
    htmlOverscroll: getComputedStyle(document.documentElement).overscrollBehavior,
    bodyOverscroll: getComputedStyle(document.body).overscrollBehavior,
    bodyOverflow: getComputedStyle(document.body).overflow,
  }));
  assert.equal(meta.tel, 'telephone=no');
  assert.equal(meta.htmlOverscroll, 'none');
  assert.equal(meta.bodyOverscroll, 'none');
  assert.equal(meta.bodyOverflow, 'hidden');

  await page.fill('#pin', '01234567');
  await page.tap('#connect');
  await page.locator('body[data-state=connected] #screen').waitFor();

  // 2. Wake Lock acquired on connect, released on hidden, re-acquired on visible.
  assert.equal(await page.evaluate(() => uxTest.activeWake), 1);
  await page.evaluate(() => {
    Object.defineProperty(document, 'hidden', { configurable: true, value: true });
    document.dispatchEvent(new Event('visibilitychange'));
  });
  assert.equal(await page.evaluate(() => uxTest.activeWake), 0);
  host.frame = 'image';
  await page.evaluate(() => {
    Object.defineProperty(document, 'hidden', { configurable: true, value: false });
    document.dispatchEvent(new Event('visibilitychange'));
  });
  await page.locator('body[data-state=connected]').waitFor();
  assert.equal(await page.evaluate(() => uxTest.activeWake), 1);

  // 3. Keyboard overlay clears bottom safe-area inset and tolerates tiny scale drift (1.01).
  await page.tap('#keyboard');
  await page.evaluate(() => {
    const view = visualViewport;
    Object.defineProperty(view, 'scale', { value: 1.01, configurable: true });
    Object.defineProperty(view, 'height', { value: 360, configurable: true });
    Object.defineProperty(view, 'offsetTop', { value: 0, configurable: true });
    view.dispatchEvent(new Event('resize'));
  });
  assert.equal(await page.evaluate(() => document.body.hasAttribute('data-keyboard-overlay')), true);
  assert.equal(await page.evaluate(() => getComputedStyle(document.getElementById('remote')).paddingBottom), '0px');
  await page.evaluate(() => {
    const view = visualViewport;
    delete view.scale; delete view.height; delete view.offsetTop;
    view.dispatchEvent(new Event('resize'));
  });
  await page.tap('#keyboard');

  // 4. Hold-ring progress feedback + right-click haptic + distinct touch-mark kinds.
  const client = await page.context().newCDPSession(page);
  const touch = (type, points = []) => client.send('Input.dispatchTouchEvent', {
    type, touchPoints: points.map(([x, y], id) => ({ x, y, id })),
  });
  const picture = await page.locator('#picture').boundingBox();
  const cx = Math.round(picture.x + picture.width / 2), cy = Math.round(picture.y + picture.height / 2);
  await touch('touchStart', [[cx, cy]]);
  await page.clock.runFor(160);
  assert.equal(await page.isVisible('#hold-ring'), true);
  const rightDone = page.waitForResponse(r => r.url().endsWith('/input') && r.request().postDataJSON().type === 'right');
  await page.clock.runFor(420);
  await rightDone;
  assert.equal(await page.isVisible('#hold-ring'), false);
  assert.equal(await page.getAttribute('#touch-mark', 'data-kind'), 'right');
  assert((await page.evaluate(() => uxTest.vibrates.length)) >= 1);
  await touch('touchEnd');

  // 5. Trackpad velocity acceleration & 2-finger tap right-click.
  await page.tap('#pointer-mode');
  const pad = await page.locator('#pad-area').boundingBox();
  const px = Math.round(pad.x + 60), py = Math.round(pad.y + pad.height / 2);
  const vibBefore = await page.evaluate(() => uxTest.vibrates.length);
  const twoRight = page.waitForResponse(r => r.url().endsWith('/input') && r.request().postDataJSON().type === 'right');
  await touch('touchStart', [[px, py], [px + 70, py]]);
  await page.clock.runFor(40);
  await touch('touchEnd');
  await twoRight;
  assert.equal(await page.evaluate(() => uxTest.vibrates.length), vibBefore + 1);
  // Fast swipe (>0.75 px/ms after 16px zone) accelerates past 1:1.
  await touch('touchStart', [[px, py]]);
  const firstResp = page.waitForResponse(r => r.url().endsWith('/input') && r.request().postDataJSON().type === 'move');
  await touch('touchMove', [[px + 20, py]]);
  const firstMove = (await firstResp).request().postDataJSON().x;
  await page.clock.runFor(16);
  const accelResp = page.waitForResponse(r => r.url().endsWith('/input') && r.request().postDataJSON().type === 'move');
  await touch('touchMove', [[px + 60, py]]); // 40px in 16ms = 2.5 px/ms
  const accelMove = (await accelResp).request().postDataJSON().x;
  await touch('touchEnd');
  assert((accelMove - firstMove) * picture.width > 55, 'Fast trackpad swipe should accelerate beyond 1:1');
  // Double-click button sets data-kind="double".
  const dblResp = page.waitForResponse(r => r.url().endsWith('/input') && r.request().postDataJSON().type === 'double');
  await page.tap('[data-pointer="double"]');
  await dblResp;
  assert.equal(await page.getAttribute('#touch-mark', 'data-kind'), 'double');
  await page.tap('#pointer-mode');

  // 6. Bounded flick scroll inertia & immediate cancellation on next touch.
  const deliverMove = async y => {
    await page.evaluate(() => {
      window.moved = new Promise(resolve => addEventListener('pointermove', () => resolve(true), { once: true }));
    });
    await touch('touchMove', [[cx, y]]);
    await page.waitForFunction(() => window.moved);
  };
  const scrollBefore = host.inputs.length;
  await touch('touchStart', [[cx, cy + 80]]);
  await page.clock.runFor(50);
  await deliverMove(cy + 50);
  await page.clock.runFor(16);
  await deliverMove(cy);
  await page.clock.runFor(16);
  await deliverMove(cy - 60);
  await touch('touchEnd');
  const afterLift = host.inputs.length;
  await page.clock.runFor(120);
  assert(host.inputs.length > afterLift, 'Fast scroll flick should emit bounded inertia ticks');
  assert(host.inputs.slice(scrollBefore).every(a => a.type === 'scroll' && a.dy > 0));
  // Touching down immediately cancels remaining inertia.
  await touch('touchStart', [[cx, cy]]);
  const stoppedAt = host.inputs.length;
  await page.clock.runFor(300);
  assert.equal(host.inputs.length, stoppedAt);
  await touch('touchCancel');

  // 7. Zoomed pinch-zoom must not be hijacked by tiny settling jitter or an anchored thumb.
  await page.tap('#zoom');
  assert.equal(await page.innerText('#magnification'), '250%');
  // 7a. 2px parallel settling drift followed by a pinch-out still zooms cleanly.
  await touch('touchStart', [[cx - 40, cy], [cx + 40, cy]]);
  await touch('touchMove', [[cx - 38, cy], [cx + 42, cy]]);
  await page.clock.runFor(32);
  assert.equal(await page.isVisible('#pan-map'), false);
  await touch('touchMove', [[cx - 65, cy], [cx + 65, cy]]);
  await page.clock.runFor(32);
  await touch('touchEnd');
  assert.equal(await page.isVisible('#pan-map'), false);
  assert(parseInt(await page.innerText('#magnification'), 10) > 250, 'Settling jitter before pinch must still zoom');
  // 7b. One-thumb-anchored pinch (span=20, drift=10 -> span=36, drift=18) still zooms cleanly.
  const beforeAnchor = parseInt(await page.innerText('#magnification'), 10);
  await touch('touchStart', [[cx - 40, cy], [cx + 40, cy]]);
  await touch('touchMove', [[cx - 40, cy], [cx + 60, cy]]);
  await page.clock.runFor(32);
  assert.equal(await page.isVisible('#pan-map'), false);
  await touch('touchMove', [[cx - 40, cy], [cx + 76, cy]]);
  await page.clock.runFor(32);
  await touch('touchEnd');
  assert.equal(await page.isVisible('#pan-map'), false);
  assert(parseInt(await page.innerText('#magnification'), 10) > beforeAnchor, 'Anchored-thumb pinch while zoomed must still zoom');
  await page.tap('#zoom');
  assert.equal(await page.getAttribute('#zoom', 'aria-pressed'), 'false');

  // 8. Mobile Back-gesture (popstate) dismisses layers cleanly without leaving session.
  await page.tap('#zoom');
  await page.tap('#pan-view');
  await page.tap('#more-keys');
  await page.tap('#details');
  const back = () => page.evaluate(() => window.dispatchEvent(new PopStateEvent('popstate', { state: null })));
  await back();
  assert.equal(await page.evaluate(() => document.getElementById('session-info').open), false);
  await back();
  assert.equal(await page.isVisible('#typing-edit'), false);
  await back();
  assert.equal(await page.getAttribute('#pan-view', 'aria-pressed'), 'false');
  await back();
  assert.equal(await page.getAttribute('#zoom', 'aria-pressed'), 'false');
  assert.equal(await page.getAttribute('body', 'data-state'), 'connected');

  // 8. Expanded App & F1-F12 shortcut banks + external keyboard chords + checkLayout.
  await page.tap('#more-keys');
  for (const [bank, keys] of [
    ['app', ['Ctrl+X', 'Ctrl+Y', 'Ctrl+Shift+Z', 'Ctrl+W', 'Ctrl+T', 'Ctrl+Tab', 'Ctrl+Shift+Tab', 'Alt+Left', 'Alt+Right', 'Ctrl+P', 'Ctrl+K', 'Ctrl+D']],
    ['fn', ['F1', 'F5', 'F12']],
  ]) {
    await page.tap(`#typing-edit [data-bank="${bank}"]`);
    await checkLayout(page);
    for (const k of keys) {
      const resp = page.waitForResponse(r => r.url().endsWith('/input') && r.request().postDataJSON().key === k);
      await page.tap(`#bank-keys [data-key="${k}"]`);
      await resp;
    }
  }
  for (const [width, height] of [[280, 568], [320, 568], [568, 320], [844, 390]]) {
    await page.setViewportSize({ width, height });
    await checkLayout(page);
  }
  await page.setViewportSize({ width: 390, height: 844 });
  await page.tap('#more-keys');
  await page.tap('#keyboard');
  for (const [press, expected] of [
    ['Alt+ArrowLeft', 'Alt+Left'], ['Alt+ArrowRight', 'Alt+Right'], ['F5', 'F5'],
    ['Control+Shift+Z', 'Ctrl+Shift+Z'], ['Control+w', 'Ctrl+W'],
  ]) {
    const resp = page.waitForResponse(r => r.url().endsWith('/input') && r.request().postDataJSON().key === expected);
    await page.keyboard.press(press);
    await resp;
  }

  // 9. Line editor 附回车 toggle sends text followed by Enter on 204 confirmation.
  const lineStart = host.inputs.length;
  await page.tap('#typing-tools #edit-line');
  await checkLayout(page);
  await page.tap('#line-enter');
  assert.equal(await page.getAttribute('#line-enter', 'aria-pressed'), 'true');
  await page.keyboard.insertText('ls -la');
  const enterAck = page.waitForResponse(r => r.url().endsWith('/input') && r.request().postDataJSON().key === 'Enter');
  await page.tap('#send-line');
  await enterAck;
  assert.deepEqual(host.inputs.slice(lineStart), [{ type: 'text', text: 'ls -la' }, { type: 'key', key: 'Enter' }]);
  await page.tap('#keyboard');

  // 10. Multi-file upload survives tab switches inside #session-info + fast download decode.
  await page.tap('#details');
  await page.tap('#transfer-tab');
  assert.equal(await page.getAttribute('#upload-picker', 'multiple'), '');
  let resumeAppend;
  holdAppend = new Promise(resolve => { resumeAppend = resolve; });
  await page.setInputFiles('#upload-picker', [
    { name: 'a.txt', mimeType: 'text/plain', buffer: Buffer.from('alpha') },
    { name: 'b.txt', mimeType: 'text/plain', buffer: Buffer.from('beta') },
  ]);
  await page.locator('#transfer-tab[data-busy]').waitFor();
  await page.tap('#devices-tab');
  assert.equal(await page.evaluate(() => document.getElementById('transfer-tab').hasAttribute('data-busy')), true);
  resumeAppend();
  holdAppend = null;
  await page.tap('#transfer-tab');
  await page.locator('#transfer-message').filter({ hasText: '已上传 2 个文件' }).waitFor();
  assert.equal(uploaded.size, 2);
  await page.tap('#list-files');
  await page.locator('#outbox button').first().tap();
  await page.locator('#save-file:not([hidden])').waitFor();
  assert.match(await page.innerText('#save-file'), /note\.txt/);
  await page.tap('#close-info');

  // 11. Ambient connection quality HUD (good -> weak) and resilient recovery past 12 failed polls.
  assert.equal(await page.getAttribute('body', 'data-quality'), 'good');
  host.frame = 'offline';
  for (let i = 0; i < 14; i++) await page.clock.fastForward(4100);
  // Still recovering inside the 90s idle window instead of permanently ended!
  assert.equal(await page.getAttribute('body', 'data-state'), 'retrying');
  assert.equal(await page.isVisible('#retry'), true);
  host.frame = 'image';
  await page.tap('#retry');
  await page.locator('body[data-state=connected]').waitFor();

  await Promise.all([page.waitForResponse('**/disconnect'), page.tap('#disconnect')]);
  assert.equal(await page.evaluate(() => uxTest.activeWake), 0);
  assert.deepEqual(errors, []);
  await client.detach();
  await page.close();
  console.log('Mobile UX upgrades passed overscroll, wake lock, haptics, hold ring, accel, inertia, popstate, line-enter, multi-file, quality HUD and shortcuts');
}

async function checkMonitorVideoAndDirectZoom(browser) {
  const page = await browser.newPage({ isMobile: true, hasTouch: true, viewport: { width: 390, height: 844 } });
  page.setDefaultTimeout(5000);
  const errors = [];
  page.on('pageerror', e => errors.push(e.message));
  const start = Date.UTC(2026, 0, 1);
  await page.clock.install({ time: start });
  await page.clock.pauseAt(start + 10000);
  const host = await mockDesktop(page, true);
  host.video = 'avc1.42C02A';
  host.monitorVideo = true;
  host.directVideoPause = true;
  host.services = { direct: true };
  host.layout = { schema_version: 1, width: 1280, height: 800, monitors: [
    { name: 'Left', origin: [0, 0], size: [640, 800] },
    { name: 'Right', origin: [640, 0], size: [640, 800] },
  ] };
  host.detailImage = await page.evaluate(() => {
    const canvas = document.createElement('canvas');
    canvas.width = 2560;
    canvas.height = 1600;
    return canvas.toDataURL('image/jpeg').split(',')[1];
  });
  await page.goto(origin);
  await page.evaluate(() => {
    window.streamRequests = [];
    window.directOffers = 0;
    window.directOps = [];
    window.directClosed = 0;
    window.rejectMonitorStream = false;
    window.EncodedVideoChunk = class {
      constructor({ timestamp }) { this.timestamp = timestamp; }
    };
    window.VideoDecoder = class {
      static async isConfigSupported() { return { supported: true }; }
      constructor({ output }) { this._output = output; }
      configure() {}
      decode({ timestamp }) {
        const frame = document.createElement('canvas');
        frame.width = 320;
        frame.height = 400;
        const ctx = frame.getContext('2d');
        ctx.fillStyle = '#00bb66';
        ctx.fillRect(0, 0, frame.width, frame.height);
        this._output(Object.assign(frame, {
          timestamp, displayWidth: 320, displayHeight: 400, close() {},
        }));
      }
      close() { this.state = 'closed'; }
    };
    function makePacket(streamId, seq, kind) {
      const data = new Uint8Array(kind ? 25 : 24);
      const header = new DataView(data.buffer);
      header.setUint32(0, data.length - 24);
      header.setUint32(4, streamId);
      header.setUint32(8, seq);
      header.setUint32(12, performance.now());
      header.setUint16(16, kind);
      return data;
    }
    window.RTCPeerConnection = class {
      constructor() { this.connectionState = 'new'; }
      createDataChannel(label) {
        const ch = {
          label, readyState: 'connecting', binaryType: 'arraybuffer',
          send(raw) {
            const msg = JSON.parse(raw);
            window.directOps.push(msg);
            const reply = code => queueMicrotask(() => ch.onmessage?.({ data: JSON.stringify({ id: msg.id, code }) }));
            if (msg.op === 'start') {
              ch._streamId = (ch._streamId || 100) + 1;
              reply(204);
              queueMicrotask(() => ch.onmessage?.({ data: makePacket(ch._streamId, 1, 1).buffer }));
            } else if (msg.op === 'video') {
              if (msg.data?.paused) {
                reply(204);
              } else {
                ch._streamId = (ch._streamId || 100) + 1;
                reply(204);
                queueMicrotask(() => ch.onmessage?.({ data: makePacket(ch._streamId, 1, 1).buffer }));
              }
            } else if (msg.op === 'input' || msg.op === 'feedback') {
              reply(204);
            }
          },
          close() {
            if (this.readyState === 'closed') return;
            this.readyState = 'closed';
            window.directClosed++;
          },
        };
        this._channel = ch;
        return ch;
      }
      async createOffer() { return { type: 'offer', sdp: 'v=0\r\nm=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\n' }; }
      async setLocalDescription() {}
      async setRemoteDescription() {
        this.connectionState = 'connected';
        this._channel.readyState = 'open';
        queueMicrotask(() => this._channel.onopen?.());
      }
      close() { this._channel?.close(); }
    };
    const origFetch = window.fetch;
    window.fetch = async (url, options) => {
      if (url === '/feedback') return new Response(null, { status: 204 });
      if (url === '/direct') {
        window.directOffers++;
        return new Response(JSON.stringify({ type: 'answer', sdp: 'v=0\r\n' }), {
          status: 200, headers: { 'Content-Type': 'application/json' },
        });
      }
      if (url === '/stream') {
        const body = options.body ? JSON.parse(options.body) : null;
        window.streamRequests.push({ body, layout: options.headers?.['X-JWM-Layout'] });
        if (window.rejectMonitorStream && body?.monitor != null) {
          return new Response(null, { status: 400 });
        }
        return new Response(new ReadableStream({
          start(stream) {
            options.signal.addEventListener('abort', () => { try { stream.error(new Error('aborted')); } catch {} });
            stream.enqueue(makePacket(1, 1, 1));
          },
        }));
      }
      return origFetch(url, options);
    };
  });

  await page.fill('#pin', '01234567');
  await page.tap('#connect');
  await page.locator('body[data-state=connected] #screen').waitFor();
  await page.clock.runFor(120);
  await page.locator('#video:visible').waitFor();
  await page.clock.runFor(20);
  await page.waitForFunction(() => document.getElementById('route').textContent === '局域网直连');

  // Switch to monitor 1 (Right): single-monitor H.264 video must carry monitor: 1 and upgrade to WebRTC!
  host.resendOnReset = true;
  host.frame = 'image';
  await page.selectOption('#display', '1');
  await page.clock.runFor(20);
  await page.locator('body[data-state=connected]').waitFor();
  await page.clock.runFor(120);
  await page.locator('#video:visible').waitFor();
  await page.clock.runFor(20);
  await page.waitForFunction(() => document.getElementById('route').textContent === '局域网直连');
  const monStream = await page.evaluate(() => streamRequests.at(-1));
  assert.equal(monStream.body?.monitor, 1, 'Single-monitor /stream must pass monitor index');
  assert.equal(monStream.layout, '1');
  const startOp = await page.evaluate(() => directOps.filter(m => m.op === 'start').at(-1));
  assert.equal(startOp.data?.monitor, 1, 'WebRTC start must pass selected monitor');

  // Zoom in (factor > 1): video must pause over WebRTC, Detail JPEG must load, and input MUST stay on WebRTC!
  const offersBeforeZoom = await page.evaluate(() => directOffers);
  const closedBeforeZoom = await page.evaluate(() => directClosed);
  host.frame = 'image';
  await page.tap('#zoom');
  assert.equal(await page.innerText('#magnification'), '250%');
  await page.waitForFunction(() => directOps.some(m => m.op === 'video' && m.data?.paused === true));
  await page.clock.runFor(120);
  await page.waitForFunction(() => document.getElementById('resolution').textContent === '2560 × 1600');
  assert.equal(await page.evaluate(() => directClosed), closedBeforeZoom, 'Zoom must NOT close WebRTC DataChannel');
  assert.equal(await page.textContent('#route'), '局域网直连');
  // Send key while zoomed: must travel over DataChannel op="input", NOT HTTP /input!
  const httpInputsBefore = host.inputs.length;
  await page.tap('#more-keys');
  await page.tap('#basic-keys [data-key="Enter"]');
  await page.waitForFunction(() => directOps.some(m => m.op === 'input' && m.data?.key === 'Enter'));
  assert.equal(host.inputs.length, httpInputsBefore, 'Input during zoom should use live WebRTC DataChannel');
  await page.tap('#more-keys');

  // Zoom back out to 100%: video must resume on the SAME WebRTC DataChannel without a new /direct offer!
  host.frame = 'image';
  await page.tap('#zoom');
  await page.clock.runFor(120);
  await page.waitForFunction(() => document.getElementById('resolution').textContent === '1280 × 800');
  await page.clock.runFor(120);
  await page.locator('#video:visible').waitFor();
  assert.equal(await page.evaluate(() => directOffers), offersBeforeZoom, 'Resuming video after zoom must reuse WebRTC DataChannel');
  assert(await page.evaluate(() => directOps.some(m => m.op === 'video' && m.data?.paused === false && m.data?.monitor === 1)));

  // Fallback on 400 from /stream for monitor video: falls back cleanly to JPEG without error recovery!
  await page.evaluate(() => { window.rejectMonitorStream = true; });
  host.frame = 'image';
  await page.selectOption('#display', '0');
  await page.clock.runFor(20);
  await page.locator('body[data-state=connected]').waitFor();
  await page.clock.runFor(120);
  await page.clock.runFor(120);
  await page.waitForFunction(() => document.getElementById('resolution').textContent === '2560 × 1600');
  assert.equal(await page.getAttribute('body', 'data-state'), 'connected');
  assert.equal(await page.isVisible('#video'), false);
  assert.deepEqual(errors, []);
  await page.close();

  // Fallback on older host without monitor_video: selecting monitor uses Detail JPEG, never /stream.
  const oldPage = await browser.newPage({ isMobile: true, hasTouch: true, viewport: { width: 390, height: 844 } });
  oldPage.setDefaultTimeout(5000);
  await oldPage.clock.install({ time: start });
  await oldPage.clock.pauseAt(start + 10000);
  const oldHost = await mockDesktop(oldPage, true);
  oldHost.video = 'avc1.42C02A';
  oldHost.monitorVideo = false;
  oldHost.layout = host.layout;
  oldHost.detailImage = host.detailImage;
  await oldPage.goto(origin);
  await oldPage.evaluate(() => {
    window.oldStreams = 0;
    window.oldStreamBodies = [];
    window.EncodedVideoChunk = class { constructor({ timestamp }) { this.timestamp = timestamp; } };
    window.VideoDecoder = class {
      static async isConfigSupported() { return { supported: true }; }
      constructor({ output }) { this._output = output; }
      configure() {}
      decode({ timestamp }) {
        const frame = document.createElement('canvas');
        this._output(Object.assign(frame, { timestamp, displayWidth: 300, displayHeight: 150, close() {} }));
      }
      close() {}
    };
    const origFetch = window.fetch;
    window.fetch = async (url, options) => {
      if (url === '/feedback') return new Response(null, { status: 204 });
      if (url === '/stream') {
        window.oldStreams++;
        window.oldStreamBodies.push(options.body ?? null);
        return new Response(new ReadableStream({
          start(stream) {
            options.signal.addEventListener('abort', () => { try { stream.error(new Error('aborted')); } catch {} });
            const data = new Uint8Array(25);
            const h = new DataView(data.buffer);
            h.setUint32(0, 1); h.setUint32(4, 1); h.setUint32(8, 1); h.setUint32(12, performance.now()); h.setUint16(16, 1);
            stream.enqueue(data);
          },
        }));
      }
      return origFetch(url, options);
    };
  });
  await oldPage.fill('#pin', '01234567');
  await oldPage.tap('#connect');
  await oldPage.locator('body[data-state=connected] #screen').waitFor();
  oldHost.resendOnReset = true;
  oldHost.frame = 'image';
  await oldPage.selectOption('#display', '1');
  await oldPage.clock.runFor(20);
  await oldPage.locator('body[data-state=connected]').waitFor();
  await oldPage.clock.runFor(250);
  await oldPage.waitForFunction(() => document.getElementById('resolution').textContent === '2560 × 1600');
  assert.equal(await oldPage.evaluate(() => oldStreams), 0, 'Older host without monitor_video must stay on JPEG for single monitor');
  await oldPage.close();
  console.log('Single-monitor H.264 video, WebRTC direct zoom survival and old-host fallback passed');
}

async function checkInputBatching(browser) {
  for (const enabled of [true, false]) {
    const page = await browser.newPage({ isMobile: true, hasTouch: true, viewport: { width: 390, height: 844 } });
    page.setDefaultTimeout(5000);
    const errors = [];
    page.on('pageerror', e => errors.push(e.message));
    const host = await mockDesktop(page, true);
    host.inputBatch = enabled;
    host.unicode = true;
    host.shortcuts = [{ title: '常用', items: [{ id: 'next_tag', label: '下一区' }] }];
    await page.goto(origin);
    await page.fill('#pin', '01234567');
    await page.tap('#connect');
    await page.locator('body[data-state=connected] #screen').waitFor();
    await page.tap('#pointer-mode');
    const pad = await page.locator('#pad-area').boundingBox();
    const client = await page.context().newCDPSession(page);
    const touch = (type, points = []) => client.send('Input.dispatchTouchEvent', {
      type, touchPoints: points.map(([x, y], id) => ({ x, y, id })),
    });
    const px = Math.round(pad.x + 80), py = Math.round(pad.y + pad.height / 2);

    let release;
    host.holdInput = new Promise(resolve => { release = resolve; });
    await page.tap('#more-keys');
    // First event goes in flight immediately (never delayed).
    await Promise.all([page.waitForRequest('**/input'), page.tap('#basic-keys [data-key="Escape"]')]);
    // Queue rapid trackpad moves (should coalesce to 1 move), keys, and a text event (must NEVER be inside batch).
    await touch('touchStart', [[px, py]]);
    await touch('touchMove', [[px + 20, py]]);
    await touch('touchMove', [[px + 42, py]]);
    await touch('touchEnd');
    await page.tap('#basic-keys [data-key="ArrowLeft"]');
    await page.tap('#basic-keys [data-key="ArrowRight"]');
    await page.tap('#basic-keys [data-key="Backspace"]');
    await page.tap('#keyboard');
    await page.keyboard.insertText('keep-solo');
    await page.keyboard.press('Enter');
    await page.keyboard.press('Tab');

    const lastExpected = enabled
      ? r => r.url().endsWith('/input') && r.request().postDataJSON().type === 'batch'
          && r.request().postDataJSON().events.some(e => e.key === 'Tab')
      : r => r.url().endsWith('/input') && r.request().postDataJSON().key === 'Tab';
    const done = page.waitForResponse(lastExpected);
    release();
    await done;
    host.holdInput = null;

    if (enabled) {
      assert.equal(host.inputs[0].type, 'key');
      assert.equal(host.inputs[0].key, 'Escape');
      assert.equal(host.inputs[1].type, 'batch', 'Queued non-text inputs should flush in a single batch');
      assert.deepEqual(host.inputs[1].events.map(e => e.key || e.type), ['move', 'ArrowLeft', 'ArrowRight', 'Backspace']);
      assert.deepEqual(host.inputs[2], { type: 'text', text: 'keep-solo' }, 'Text must NEVER be batched');
      assert.equal(host.inputs[3].type, 'batch');
      assert.deepEqual(host.inputs[3].events, [{ type: 'key', key: 'Enter' }, { type: 'key', key: 'Tab' }]);
      assert(JSON.stringify(host.inputs[1]).length <= 1024);

      // JWM shortcut actions must NEVER be batched with pointer/key events (NativeInput::Jwm is top-level).
      await page.tap('#keyboard');
      const beforeJwm = host.inputs.length;
      host.holdInput = new Promise(resolve => { release = resolve; });
      await Promise.all([page.waitForRequest('**/input'), page.tap('#pad-buttons [data-pointer="tap"]')]);
      await page.tap('#pad-buttons [data-pointer="right"]');
      await page.tap('#jwm-toggle');
      await page.tap('[data-action="next_tag"]');
      await page.tap('#pad-buttons [data-pointer="tap"]');
      await page.tap('#pad-buttons [data-pointer="double"]');
      const jwmDone = page.waitForResponse(r => r.url().endsWith('/input') &&
        r.request().postDataJSON().type === 'batch' && r.request().postDataJSON().events.some(e => e.type === 'double'));
      release();
      await jwmDone;
      host.holdInput = null;
      const jwmSeq = host.inputs.slice(beforeJwm);
      assert.equal(jwmSeq[0].type, 'tap');
      assert.equal(jwmSeq[1].type, 'right');
      assert.deepEqual(jwmSeq[2], { type: 'jwm', action: 'next_tag' }, 'JWM shortcut must be sent standalone');
      assert.equal(jwmSeq[3].type, 'batch');
      assert.deepEqual(jwmSeq[3].events.map(e => e.type), ['tap', 'double']);
      await page.tap('#jwm-toggle');
      await page.tap('#keyboard');

      // Queue 20 keys while in flight: must split cleanly at <= 16 events per batch.
      const beforeBurst = host.inputs.length;
      host.holdInput = new Promise(resolve => { release = resolve; });
      await Promise.all([page.waitForRequest('**/input'), page.keyboard.press('Enter')]);
      for (let i = 0; i < 20; i++) await page.keyboard.press(i % 2 ? 'ArrowRight' : 'ArrowLeft');
      const burstDone = page.waitForResponse(r => r.url().endsWith('/input') &&
        r.request().postDataJSON().type === 'batch' && r.request().postDataJSON().events.length === 4);
      release();
      await burstDone;
      host.holdInput = null;
      const burst = host.inputs.slice(beforeBurst);
      assert.equal(burst[0].key, 'Enter');
      assert.equal(burst[1].type, 'batch');
      assert.equal(burst[1].events.length, 16);
      assert.equal(burst[2].type, 'batch');
      assert.equal(burst[2].events.length, 4);
    } else {
      assert(host.inputs.every(item => item.type !== 'batch'), 'Old host without input_batch must never receive batch');
      assert.deepEqual(host.inputs.map(e => e.key || e.text || e.type), [
        'Escape', 'move', 'ArrowLeft', 'ArrowRight', 'Backspace', 'keep-solo', 'Enter', 'Tab',
      ]);
    }
    assert.deepEqual(errors, []);
    await client.detach();
    await page.close();
  }
  console.log('Input batching, move coalescing, text/jwm isolation, 16-event cap and old-host fallback passed');
}

async function checkTrackpadProAndQuickPaste(browser) {
  const page = await browser.newPage({
    isMobile: true, hasTouch: true, locale: 'zh-CN', viewport: { width: 390, height: 844 }, serviceWorkers: 'block',
  });
  page.setDefaultTimeout(5000);
  const errors = [];
  page.on('pageerror', e => errors.push(e.message));
  const start = Date.UTC(2026, 0, 1);
  await page.clock.install({ time: start });
  await page.clock.pauseAt(start + 10000);
  await page.addInitScript(() => {
    window.proTest = { clipMode: 'ok', clipText: 'quick-paste-hello', vibrates: [], clipReads: 0 };
    navigator.vibrate = p => { window.proTest.vibrates.push(p); return true; };
    Object.defineProperty(navigator, 'clipboard', {
      configurable: true,
      get() {
        return {
          async readText() {
            window.proTest.clipReads++;
            if (window.proTest.clipMode === 'denied') throw new DOMException('Denied', 'NotAllowedError');
            return window.proTest.clipText;
          },
          async writeText() {},
        };
      },
    });
  });
  const host = await mockDesktop(page, true);
  host.middleClick = true;
  host.horizontalScroll = true;
  host.unicode = true;
  host.textLimit = 128;
  host.services = { clipboard: true, files: true };
  const clipWrites = [];
  let holdClip;
  await page.route('**/clipboard', async route => {
    clipWrites.push(route.request().postDataJSON());
    if (holdClip) await holdClip;
    return route.fulfill({ status: 204 });
  });

  await page.goto(origin);
  await page.fill('#pin', '01234567');
  await page.tap('#connect');
  await page.locator('body[data-state=connected] #screen').waitFor();
  const client = await page.context().newCDPSession(page);
  const touch = (type, points = []) => client.send('Input.dispatchTouchEvent', {
    type, touchPoints: points.map(([x, y], id) => ({ x, y, id })),
  });
  const seen = pred => page.waitForResponse(r => r.url().endsWith('/input') && pred(r.request().postDataJSON()));

  // 1. Trackpad double-tap = double click, double-tap-hold = drag, 3-finger tap = middle click.
  await page.tap('#pointer-mode');
  const pad = await page.locator('#pad-area').boundingBox();
  const px = Math.round(pad.x + pad.width / 2), py = Math.round(pad.y + pad.height / 2);
  // Single tap emits tap immediately; second tap within 320ms emits double.
  await Promise.all([seen(a => a.type === 'tap'), page.touchscreen.tap(px, py)]);
  await page.clock.runFor(80);
  await Promise.all([seen(a => a.type === 'double'), page.touchscreen.tap(px, py)]);
  assert.equal(await page.getAttribute('#touch-mark', 'data-kind'), 'double');

  // Double-tap-hold drag: tap -> 80ms -> touchStart + touchMove + touchEnd => down, move, up!
  await page.clock.runFor(400);
  const dragStart = host.inputs.length;
  await Promise.all([seen(a => a.type === 'tap'), page.touchscreen.tap(px, py)]);
  await page.clock.runFor(80);
  await touch('touchStart', [[px, py]]);
  await Promise.all([seen(a => a.type === 'move'), touch('touchMove', [[px + 28, py + 12]])]);
  await Promise.all([seen(a => a.type === 'up'), touch('touchEnd')]);
  assert.deepEqual(host.inputs.slice(dragStart).map(a => a.type), ['tap', 'down', 'move', 'up']);

  // 3-finger tap = middle click (with haptic + touch-mark data-kind="middle").
  const vibBefore = await page.evaluate(() => proTest.vibrates.length);
  await touch('touchStart', [[px - 45, py], [px, py], [px + 45, py]]);
  await page.clock.runFor(35);
  await Promise.all([seen(a => a.type === 'middle'), touch('touchEnd')]);
  assert.equal(await page.getAttribute('#touch-mark', 'data-kind'), 'middle');
  assert((await page.evaluate(() => proTest.vibrates.length)) > vibBefore);

  // Middle-click button in #pad-buttons + zero-overflow >= 44px layout across 280px..1366px!
  assert.equal(await page.isVisible('#pad-buttons [data-pointer="middle"]'), true);
  await Promise.all([seen(a => a.type === 'middle'), page.tap('#pad-buttons [data-pointer="middle"]')]);
  for (const [width, height] of [[280, 620], [320, 568], [390, 844], [568, 320], [720, 340], [844, 390], [1024, 1366]]) {
    await page.setViewportSize({ width, height });
    await checkLayout(page);
    await page.tap('#more-keys');
    await checkLayout(page);
    await page.tap('#more-keys');
  }
  await page.setViewportSize({ width: 390, height: 844 });

  // 2. Scroll direction (natural vs traditional) & trackpad speed (fine vs fast) + unavailable localStorage safety.
  await page.evaluate(() => {
    Storage.prototype.setItem = () => { throw new Error('storage blocked'); };
  });
  await page.tap('#details');
  assert.equal(await page.isChecked('#natural-scroll'), true);
  assert.equal(await page.getAttribute('#pad-speed [data-speed="normal"]', 'aria-pressed'), 'true');
  // Toggle to traditional scroll & fine speed.
  await page.tap('label[for="natural-scroll"]');
  assert.equal(await page.isChecked('#natural-scroll'), false);
  await page.tap('#pad-speed [data-speed="fine"]');
  assert.equal(await page.getAttribute('#pad-speed [data-speed="fine"]', 'aria-pressed'), 'true');
  await page.tap('#close-info');

  // Measure fine movement delta on 24px swipe.
  await touch('touchStart', [[px, py]]);
  const fineMove = (await Promise.all([seen(a => a.type === 'move'), touch('touchMove', [[px + 24, py]])]))[0].request().postDataJSON();
  await touch('touchEnd');
  const fineStartX = fineMove.x;
  await page.tap('#details');
  await page.tap('#pad-speed [data-speed="fast"]');
  await page.tap('#close-info');
  await touch('touchStart', [[px, py]]);
  const fastMove = (await Promise.all([seen(a => a.type === 'move'), touch('touchMove', [[px - 24, py]])]))[0].request().postDataJSON();
  await touch('touchEnd');
  // Reset back to normal speed & verify fast moved > 2x fine for the same 24px stroke.
  const fineDelta = Math.abs(fineMove.x - host.inputs[host.inputs.length - 3].x);
  const fastDelta = Math.abs(fastMove.x - fineStartX);
  assert(fastDelta > fineDelta * 2, `Expected fast (${fastDelta}) > 2 * fine (${fineDelta})`);

  // Verify traditional scroll inverts dy sign (swiping up sends dy < 0 instead of dy > 0).
  await page.tap('#pointer-mode');
  const pic = await page.locator('#picture').boundingBox();
  const cx = Math.round(pic.x + pic.width / 2), cy = Math.round(pic.y + pic.height / 2);
  await touch('touchStart', [[cx, cy + 30]]);
  await touch('touchMove', [[cx, cy - 30]]);
  const revScroll = (await Promise.all([seen(a => a.type === 'scroll'), touch('touchEnd')]))[0].request().postDataJSON();
  assert(revScroll.dy < 0, 'Traditional scroll should invert swipe-up to negative dy');

  // 3. 1-Tap Quick Paste (granted readText -> /clipboard write + Ctrl+V, line editor insert, and denied fallback).
  await page.tap('#more-keys');
  await page.tap('#typing-edit [data-bank="edit"]');
  await page.locator('#quick-paste').waitFor();
  for (const [width, height] of [[280, 568], [320, 568], [390, 844], [568, 320], [844, 390]]) {
    await page.setViewportSize({ width, height });
    await checkLayout(page);
  }
  await page.setViewportSize({ width: 390, height: 844 });
  const pastedKey = seen(a => a.type === 'key' && a.key === 'Ctrl+V');
  await page.tap('#quick-paste');
  await pastedKey;
  assert.deepEqual(clipWrites, [{ op: 'write', text: 'quick-paste-hello' }]);
  assert.match(await page.innerText('#notice'), /已粘贴到电脑/);

  // Line editor #line-paste inserts directly into draft.
  await page.tap('#more-keys');
  await page.tap('#edit-line');
  assert.equal(await page.isVisible('#line-paste'), true);
  for (const [width, height] of [[280, 568], [390, 844], [480, 142]]) {
    await page.setViewportSize({ width, height });
    await checkLayout(page);
  }
  await page.setViewportSize({ width: 390, height: 844 });
  await page.tap('#line-paste');
  assert.equal(await page.inputValue('#typing'), 'quick-paste-hello');
  await page.tap('#cancel-line');
  await page.tap('#keyboard');

  // Denied readText falls back cleanly by opening #session-info Transfer tab without sending /clipboard or Ctrl+V.
  await page.evaluate(() => { window.proTest.clipMode = 'denied'; });
  const inputsBeforeDenied = host.inputs.length;
  await page.tap('#more-keys');
  await page.tap('#typing-edit [data-bank="edit"]');
  await page.tap('#quick-paste');
  await page.locator('#session-info[open] #transfer-panel:not([hidden])').waitFor();
  assert.equal(await page.getAttribute('#transfer-tab', 'aria-pressed'), 'true');
  assert.match(await page.innerText('#transfer-message'), /剪贴板/);
  assert.equal(clipWrites.length, 1);
  assert.equal(host.inputs.length, inputsBeforeDenied);
  await page.tap('#close-info');

  // Pause cancels in-flight quick paste cleanly so no late Ctrl+V leaks.
  await page.evaluate(() => { window.proTest.clipMode = 'ok'; });
  let releaseClip;
  holdClip = new Promise(resolve => { releaseClip = resolve; });
  await page.tap('#quick-paste');
  await page.waitForFunction(() => proTest.clipReads >= 4);
  await page.evaluate(() => {
    Object.defineProperty(document, 'hidden', { configurable: true, value: true });
    document.dispatchEvent(new Event('visibilitychange'));
  });
  releaseClip();
  holdClip = null;
  await page.clock.runFor(50);
  assert.equal(host.inputs.length, inputsBeforeDenied, 'Cancelled quick paste must not send Ctrl+V after pause');
  assert.deepEqual(errors, []);
  await client.detach();
  await page.close();
  console.log('Trackpad double-tap/drag/3-finger-middle, scroll dir, pad speed, storage safety and 1-tap quick paste passed');
}

(async () => {
  const onWebKit = process.argv.includes('--webkit');
  const browser = onWebKit ? await webkit.launch() : await chromium.launch({ executablePath: process.env.CHROMIUM_PATH });
  try {
    await checkTouchDock(browser);
    await checkKeyboardViewport(browser);
    await checkZoomLocator(browser, false);
    if (onWebKit) return;
    await checkZoomLocator(browser, true);
    await checkTouchScrolling(browser);
    await checkThumbControls(browser);
    await checkPrecisionPad(browser);
    await checkReading(browser);
    await checkVideoPreviews(browser);
    await checkVideoReceiptPacing(browser);
    await checkVideoProgress(browser);
    for (const control of [false, true]) await exercise(browser, control);
    await checkClipboard(browser);
    await checkPairFallback(browser);
    await checkSharedLink(browser);
    await checkZoomDetail(browser);
    await checkDisplays(browser);
    await checkNativeKeys(browser);
    await checkMobileUxUpgrades(browser);
    await checkMonitorVideoAndDirectZoom(browser);
    await checkInputBatching(browser);
    await checkTrackpadProAndQuickPaste(browser);
  } finally {
    await browser.close();
  }
})().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
