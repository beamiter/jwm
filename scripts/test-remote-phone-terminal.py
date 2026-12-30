#!/usr/bin/env python3
"""Exercise the JTerm phone UI with Chromium and an in-memory gateway.

Requires Python Playwright and Chromium (CHROMIUM_PATH, PATH or Playwright).
Requests never leave the browser. No live terminal, PIN, TLS key or display needed.
"""
import os
from pathlib import Path
import re
import shutil
from urllib.parse import urlsplit

from playwright.sync_api import expect, sync_playwright


ASSETS = Path(__file__).resolve().parents[1] / 'tools/phone/terminal'
ORIGIN = 'https://jterm.invalid'
APPS = ('anvil', 'forge', 'ember', 'frost', 'aether')
PANES = [dict(id=f'{i:032x}', app=app, number=1, pid=100 + i, label='test',
              writable=app != 'frost') for i, app in enumerate(APPS, 1)]


class Gateway:
    def __init__(self):
        self.frames = []
        self.writes = []
        self.pending = None
        self.version = 1
        self.busy = False
        self.generation = 1
        self.bad_base = False
        self.deltas = []

    def frame(self, read):
        self.frames.append(read)
        if self.busy:
            return dict(status="busy")
        pane = next(p for p in PANES if p['id'] == read['pane'])
        revision = f'{self.version:016x}'
        if read['known'] == revision:
            return dict(status='unchanged')
        rows = [
            [['关键', 2, -1, 1], ['词 <tag>', 3, -1, 0], [' history line', 4, -1, 0]],
            [[f'{pane["app"]} 关键词 v{self.version}', -1, -1, 0]],
        ]
        frame = dict(cols=80, history=1, alternate=False, clipped=False, rows=rows,
                     generation=self.generation, revision=revision, writable=pane['writable'])
        if read['known'] and read.get('delta'):
            self.deltas.append(len(self.frames))
            rows[0] = 0
            base = 'f' * 16 if self.bad_base else read['known']
            return dict(status='delta', base=base, frame=frame)
        return dict(status='frame', frame=frame)

    def handle(self, route):
        req = route.request
        assert req.url.startswith(ORIGIN + '/'), req.url
        path = urlsplit(req.url).path
        if req.method == 'GET':
            name = 'index.html' if path == '/connect' else path[1:]
            assert name in ('index.html', 'terminal.css', 'terminal.js', 'icon.svg', 'app.webmanifest')
            return route.fulfill(path=ASSETS / name)
        assert req.method == 'POST'
        if path == '/challenge':
            return route.fulfill(json={'temporary': True})
        if path == '/pair':
            assert req.post_data_json == {'pin': '01234567'}
            return route.fulfill(json=dict(token='fixture', idle=90, lifetime=1800,
                                           remembered=False, control=True, delta=True, max_input=4000))
        assert req.headers.get('authorization') == 'Bearer fixture'
        if path == '/list':
            return route.fulfill(json=dict(machines=[
                dict(id='home', online=True, panes=PANES[:3]),
                dict(id='work', online=True, panes=PANES[3:]),
            ]))
        if path == '/frame':
            return route.fulfill(json=self.frame(req.post_data_json))
        if path == '/input':
            self.writes.append(req.post_data_json)
            assert self.pending is None
            self.pending = route  # The test releases this request after checking the UI.
            return
        raise AssertionError(path)

    def reply(self, status):
        route, self.pending = self.pending, None
        route.fulfill(json=dict(status=status))


def open_pane(page, app):
    page.locator('.session').filter(has_text=app.title()).click()
    expect(page.locator('#rows')).to_contain_text(app)
    expect(page.locator('#controls')).to_be_hidden()
    expect(page.locator('#text')).to_have_value('')


def arm(page):
    page.locator('#arm').click()
    expect(page.locator('#controls')).to_be_hidden()
    page.get_by_role('button', name='确认启用').click()
    expect(page.locator('#text')).to_be_focused()


def check_input(page, gateway):
    for app in APPS[:-1]:
        open_pane(page, app)
        if app == 'frost':
            expect(page.locator('#arm')).to_be_hidden()
        else:
            arm(page)
            page.locator('#text').fill('unsent')
        if page.locator('#back').is_visible():  # Wide layouts keep the directory in view.
            page.locator('#back').click()
    assert not gateway.writes

    open_pane(page, 'aether')
    arm(page)
    text = page.locator('#text')
    text.fill('界' * 1334)
    expect(page.locator('#byte-count')).to_contain_text('4002')
    expect(text).to_have_attribute('aria-invalid', 'true')
    text.press('Enter')
    expect(text).to_have_value('界' * 1334)
    text.fill('中🙂')
    expect(page.locator('#byte-count')).to_contain_text('7')
    expect(text).to_have_attribute('aria-invalid', 'false')
    page.locator('#submit-mode').click()
    with page.expect_request(ORIGIN + '/input'):
        page.locator('#send').click()
    expect(page.locator('#send')).to_be_disabled()
    assert gateway.writes == [dict(machine='work', pane=PANES[-1]['id'],
                                   view=gateway.frames[-1]['view'], generation=1, seq=1,
                                   input=dict(kind='text', text='中🙂', submit=False))]
    gateway.reply('accepted')
    expect(text).to_have_value('')
    expect(page.locator('#byte-count')).to_be_hidden()
    expect(page.locator('#keys [data-key=up]')).to_be_enabled()
    page.locator('#more').click()
    page.get_by_role('button', name='固定方向与翻页键').click()
    expect(page.locator('#keys [data-key=page_down]')).to_be_visible()
    with page.expect_request(ORIGIN + '/input'):
        page.locator('#keys [data-key=up]').click()
    assert gateway.writes[-1]['input'] == dict(kind='key', key='up')
    gateway.reply('unconfirmed')
    expect(page.locator('#warning')).to_be_visible()
    expect(page.locator('#controls')).to_be_hidden()

    arm(page)
    expect(page.locator('#keys [data-key=page_down]')).to_have_count(0)
    text.fill('pending')
    with page.expect_request(ORIGIN + '/input'):
        text.press('Enter')
    old_view = gateway.writes[-1]['view']
    page.evaluate("window.dispatchEvent(new Event('offline'))")
    expect(page.locator('#controls')).to_be_hidden()
    gateway.version += 1
    page.evaluate("window.dispatchEvent(new Event('online'))")
    expect(page.locator('#rows')).to_contain_text('v2')
    assert gateway.frames[-1]['view'] > old_view
    gateway.reply('accepted')
    expect(page.locator('#arm')).to_be_enabled()
    expect(page.locator('#warning')).to_contain_text('可能已执行')
    assert [w['seq'] for w in gateway.writes] == [1, 2, 3]


def check_screen(page, gateway):
    rows = page.locator('#rows')
    gateway.deltas.clear()
    arm(page)
    page.locator('#text').fill('unsent')
    gateway.version = 3
    expect(rows).to_contain_text('v3')
    expect(rows).to_contain_text('关键词 <tag>')
    assert len(gateway.deltas) == 1
    expect(page.locator('#text')).to_have_value('unsent')

    # A broken reference must trigger a fresh read, never a partial display.
    gateway.bad_base = True
    gateway.version = 4
    expect(rows).to_contain_text('v4')
    assert len(gateway.deltas) == 2
    assert gateway.frames[gateway.deltas[-1]]['known'] == ''
    expect(page.locator('#controls')).to_be_hidden()
    expect(page.locator('#text')).to_have_value('')
    gateway.bad_base = False

    page.locator('#find').click()
    query = page.locator('#find-query')
    count = page.locator('#find-count')
    expect(query).to_be_focused()
    reads = len(gateway.frames)
    gateway.version = 5
    query.fill('关键词')  # The first occurrence crosses an ANSI style boundary.
    expect(count).to_have_text(re.compile(r'1\s*/\s*2'))
    expect(rows.locator('mark')).to_have_text(['关键', '词'])
    page.locator('#find-next').click()
    expect(count).to_have_text(re.compile(r'2\s*/\s*2'))
    expect(rows.locator('mark')).to_have_text('关键词')
    page.locator('#find-prev').click()
    expect(count).to_have_text(re.compile(r'1\s*/\s*2'))
    query.press('Shift+Enter')
    expect(count).to_have_text(re.compile(r'2\s*/\s*2'))
    query.fill('<tag>')
    expect(count).to_have_text(re.compile(r'1\s*/\s*1'))
    expect(rows.locator('tag')).to_have_count(0)
    # The directory continues to poll while this screen is frozen.
    with page.expect_response(ORIGIN + '/list'):
        query.fill('.*')
    expect(count).to_have_text(re.compile(r'0\s*/\s*0'))
    expect(page.locator('#find-next')).to_be_disabled()
    assert len(gateway.frames) == reads
    expect(rows).to_contain_text('v4')
    page.locator('#find-close').click()
    expect(query).to_have_value('')
    expect(rows).to_contain_text('v5')

    # Navigating away with search open must also discard its state.
    page.locator('#find').click()
    query.fill('关键词')
    if page.locator('#back').is_visible():
        page.locator('#back').click()
    open_pane(page, 'anvil')
    expect(query).to_be_hidden()
    expect(query).to_have_value('')
    expect(rows).not_to_contain_text('aether')
    arm(page)
    page.locator('#text').fill('temporary')
    gateway.busy = True
    expect(page.locator('#send')).to_be_disabled()
    expect(page.locator('#text')).to_have_value('temporary')
    expect(page.locator('#controls')).to_be_hidden()
    expect(page.locator('#text')).to_have_value('')
    gateway.busy = False
    arm(page)
    page.locator('#text').fill('retired')
    gateway.generation += 1
    gateway.version += 1
    expect(page.locator('#controls')).to_be_hidden()
    expect(page.locator('#text')).to_have_value('')
    expect(rows).to_contain_text('v6')
    assert len(gateway.writes) == 3


def run(browser, width, scheme):
    page = browser.new_page(viewport=dict(width=width, height=740), color_scheme=scheme,
                            is_mobile=width < 600, has_touch=width < 600, service_workers='block')
    page.set_default_timeout(5000)
    errors = []
    page.on('pageerror', lambda exc: errors.append(str(exc)))
    gateway = Gateway()
    page.route('**/*', gateway.handle)
    page.goto(ORIGIN + '/connect')
    page.locator('#pin').fill('01234567')
    page.locator('#connect').click()
    expect(page.locator('.session')).to_have_count(5)
    check_input(page, gateway)
    check_screen(page, gateway)
    assert not errors, errors
    page.close()


if __name__ == '__main__':
    with sync_playwright() as pw:
        chromium = pw.chromium.launch(executable_path=os.getenv('CHROMIUM_PATH') or shutil.which('chromium'))
        run(chromium, 360, 'dark')
        run(chromium, 1080, 'light')
        chromium.close()
    print('JTerm phone browser checks passed')
