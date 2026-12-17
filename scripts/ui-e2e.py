#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = ["playwright>=1.47,<2"]
# ///
"""Phone and desktop browser checks against a disposable Core.

Covers behaviour that unit tests without a DOM cannot see: the keyboard not
resizing the terminal, frame-level scrolling, canvas text selection, image
attach surviving the keyboard closing, the key row fitting a phone, row menus,
Settings and public shared-pane links. Each of these regressed once while the rest of the gate passed.

Starts `scripts/dev.py` (Vite + an isolated Core; never the user's Core) on
free loopback ports and drives the system Chrome headlessly. Never prints the
access token or sign-in link. Synthetic touch does not prove real keyboards.
"""
import argparse
import json
import os
from pathlib import Path
import re
import shlex
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
import zlib

from playwright.sync_api import sync_playwright

PROJECT = Path(__file__).resolve().parent.parent
VIS = '.kept-pane:not([hidden])'
failures = []


def check(name, ok, detail=''):
    if not ok:
        failures.append(name)
    print(('PASS ' if ok else 'FAIL ') + name + (f'  [{detail}]' if detail and not ok else ''), flush=True)


def free_port():
    with socket.socket() as probe:
        probe.bind(('127.0.0.1', 0))
        return probe.getsockname()[1]


def png(path):
    def chunk(kind, data):
        return struct.pack('>I', len(data)) + kind + data + struct.pack('>I', zlib.crc32(kind + data) & 0xffffffff)
    path.write_bytes(b'\x89PNG\r\n\x1a\n' + chunk(b'IHDR', struct.pack('>IIBBBBB', 1, 1, 8, 2, 0, 0, 0))
                     + chunk(b'IDAT', zlib.compress(b'\x00\xff\x00\x00')) + chunk(b'IEND', b''))


class Phone:
    """A Pixel-sized page. `gpu=False` keeps terminal text in the DOM so it can be read."""

    def __init__(self, playwright, browser, url, gpu):
        self.context = browser.new_context(**playwright.devices['Pixel 7'])
        if not gpu:
            self.context.add_init_script("try{localStorage.setItem('herdr.terminal-prefs','{\"gpu\":false}')}catch{}")
        self.page = self.context.new_page()
        self.cdp = self.context.new_cdp_session(self.page)
        self.errors = []
        self.resizes = []
        self.inputs = []
        self.uploads = []
        self.page.on('pageerror', lambda error: self.errors.append(str(error)[:200]))
        self.page.on('websocket', self.socket)
        self.page.on('response', lambda r: self.uploads.append(r.status) if '/api/attachments' in r.url else None)
        self.page.goto(url)
        self.page.wait_for_selector('.terminal-host .xterm', timeout=30000)
        self.page.wait_for_function("document.querySelector('.terminal-detail')===null", timeout=20000)
        self.width, self.height = self.page.viewport_size['width'], self.page.viewport_size['height']
        self.page.click(f'{VIS} .terminal-host')
        time.sleep(0.4)

    def socket(self, ws):
        if '/api/terminal' in ws.url:
            ws.on('framesent', lambda frame: self.resizes.append(frame) if isinstance(frame, str) and '"resize"' in frame else None)
            ws.on('framesent', lambda frame: self.inputs.append(frame) if isinstance(frame, str) and '"type":"input"' in frame else None)

    def close(self):
        self.context.close()

    def keyboard(self, up):
        self.page.set_viewport_size({'width': self.width, 'height': self.height - (330 if up else 0)})
        time.sleep(0.8)

    def touch(self, kind, x=0, y=0):
        self.cdp.send('Input.dispatchTouchEvent', {'type': kind, 'touchPoints': [] if kind == 'touchEnd' else [{'x': x, 'y': y}]})

    def rows(self):
        return self.page.evaluate(f"[...document.querySelectorAll('{VIS} .xterm-rows > div')].map(d=>d.textContent).join('\\n')")

    def run(self, command, expect, timeout=10):
        self.page.keyboard.type(command)
        self.page.keyboard.press('Enter')
        deadline = time.time() + timeout
        while time.time() < deadline:
            if re.search(expect, self.rows()):
                return True
            time.sleep(0.1)
        return False

    def size(self):
        self.run('echo SZ=$(stty size | tr " " x)=', r'SZ=\d+x\d+=')
        return re.findall(r'SZ=(\d+x\d+)=', self.rows())[-1]

    def js(self, expression):
        return self.page.evaluate(expression)

    def center(self):
        box = self.page.locator(f'{VIS} .terminal-host').bounding_box()
        return box['x'] + box['width'] / 2, box['y'] + box['height'] / 2


def keyboard_and_scrolling(playwright, browser, url):
    phone = Phone(playwright, browser, url, gpu=False)
    page = phone.page
    full = phone.size()
    sent = len(phone.resizes)
    phone.run('seq 1 300', r'(^|\n)300')
    phone.keyboard(True)
    page.wait_for_selector(f'{VIS} .terminal-keys')
    check('keyboard opening sends no resize', len(phone.resizes) == sent, len(phone.resizes) - sent)
    check('terminal size unchanged while the keyboard is up', phone.size() == full)
    visible = phone.js(f"""(() => {{ const h = document.querySelector('{VIS} .terminal-host').getBoundingClientRect(),
      c = document.querySelector('{VIS} .xterm-cursor, {VIS} .xterm-helper-textarea').getBoundingClientRect();
      return c.top >= h.top - 1 && c.bottom <= h.bottom + 1 }})()""")
    check('cursor row stays visible above the keyboard', visible)
    keys = phone.js(f"""(() => {{ const nav = document.querySelector('{VIS} .terminal-keys');
      return {{ count: nav.children.length, overflow: nav.scrollWidth > nav.clientWidth + 1,
        inside: [...nav.children].every(b => b.getBoundingClientRect().right <= innerWidth + 1 && b.getBoundingClientRect().height >= 43.5) }} }})()""")
    check('every key in the first row fits the screen', keys['count'] >= 10 and keys['inside'] and not keys['overflow'], keys)
    phone.keyboard(False)
    check('keyboard closing sends no resize', len(phone.resizes) == sent and phone.js(f"document.querySelector('{VIS} .xterm').style.transform") == '')
    # Landscape is wide enough for the desktop layout, which attaches a fresh
    # pane: the new size arrives with that attach, so ask the shell.
    page.set_viewport_size({'width': phone.height, 'height': phone.width})
    page.wait_for_selector('.terminal-host .xterm')
    time.sleep(1.0)
    page.click('.terminal-host')
    page.keyboard.type('echo SZ=$(stty size | tr " " x)=')
    page.keyboard.press('Enter')
    time.sleep(0.8)
    landscape = re.findall(r'SZ=(\d+x\d+)=', page.evaluate("[...document.querySelectorAll('.xterm-rows > div')].map(d=>d.textContent).join('\\n')"))
    check('rotation still resizes the terminal', bool(landscape) and landscape[-1] != full, f'{full} -> {landscape[-1:]}')
    page.set_viewport_size({'width': phone.width, 'height': phone.height})
    page.wait_for_selector(f'{VIS} .terminal-host .xterm')
    time.sleep(1.0)
    page.click(f'{VIS} .terminal-host')

    phone.run('seq 1 3000', r'(^|\n)3000')
    x, y = phone.center()
    # What is on screen each frame: where a given line number would be drawn.
    page.evaluate(f"""() => {{ window.__s = []; const host = document.querySelector('{VIS} .terminal-host');
      const sample = () => {{ const row = [...host.querySelectorAll('.xterm-rows > div')].find(d => /^\\d+$/.test(d.textContent.trim()));
        if (row) {{ const box = row.getBoundingClientRect(); window.__s.push(box.top - Number(row.textContent.trim()) * box.height); }}
        requestAnimationFrame(sample); }}; requestAnimationFrame(sample); }}""")
    phone.touch('touchStart', x, y - 150)
    offsets = set()
    for step in range(1, 70):
        phone.touch('touchMove', x, y - 150 + step * 4)
        time.sleep(0.016)
        offsets.add(phone.js(f"document.querySelector('{VIS} .xterm-screen').style.transform"))
    time.sleep(0.3)
    phone.touch('touchEnd')
    time.sleep(0.5)
    samples = phone.js('window.__s')
    steps = [b - a for a, b in zip(samples, samples[1:])]
    check('dragging history never jumps backwards between frames', len(steps) > 40 and min(steps) > -0.6, f'{len(steps)} frames, worst {min(steps or [0]):.1f}')
    check('dragging moves by pixels between rows', len([o for o in offsets if o]) >= 4)
    check('a slow release settles exactly on a row', phone.js(f"document.querySelector('{VIS} .xterm-screen').style.transform") == '')
    first = lambda: int(phone.rows().split('\n')[0] or 0)
    before = first()
    phone.touch('touchStart', x, y - 150)
    for step in range(1, 7):
        phone.touch('touchMove', x, y - 150 + step * 50)
        time.sleep(0.012)
    phone.touch('touchEnd')
    time.sleep(0.25)
    middle = first()
    time.sleep(3.0)
    after = first()
    check('a flick keeps gliding after the finger lifts', before - middle >= 10 and middle - after >= 10, f'{before} {middle} {after}')
    check('a fling settles exactly on a row', phone.js(f"document.querySelector('{VIS} .xterm-screen').style.transform") == '')
    # Share pane from the keyboard row: left of the agent commands (⚡) and attach buttons.
    phone.keyboard(True)
    page.wait_for_selector(f'{VIS} .terminal-attachments .share-pane-button')
    order = phone.js(f"""[...document.querySelectorAll('{VIS} .terminal-attachments button')].map(b => b.className.split(' ')[0])""")
    share_at = order.index('share-pane-button') if 'share-pane-button' in order else -1
    check('the keyboard row has a share button left of commands and attach', share_at >= 0
          and all(share_at < order.index(name) for name in ('agent-commands-button', 'attach-image') if name in order)
          and phone.js(f"document.querySelector('{VIS} .share-pane-button').getBoundingClientRect().height >= 43.5"), order)
    page.locator(f'{VIS} .share-pane-button').tap()
    page.wait_for_selector('[data-testid="share-dialog"][open] [data-testid="create-share"]', timeout=10000)
    check('it opens Share pane for this pane', page.locator('[data-testid="share-dialog"] h2').inner_text().strip() != '')
    page.click('[aria-label="Close sharing"]')
    page.wait_for_selector('[data-testid="share-dialog"]', state='detached')
    phone.keyboard(False)
    check('no page errors (keyboard and scrolling)', not phone.errors, phone.errors[:2])
    phone.close()


def selection_attach_and_settings(playwright, browser, url, image):
    phone = Phone(playwright, browser, url, gpu=True)
    page = phone.page
    page.wait_for_function(f"document.querySelectorAll('{VIS} .xterm canvas').length > 0", timeout=15000)
    check('terminal text is drawn on a canvas by default', phone.js(f"document.querySelectorAll('{VIS} .xterm-rows > div').length") == 0)
    page.keyboard.type('echo alpha bravo charlie delta')
    page.keyboard.press('Enter')
    time.sleep(0.8)
    box = page.locator(f'{VIS} .xterm-screen').bounding_box()
    # Row height comes from Settings' own readout, as the canvas has no rows to measure.
    page.click('[aria-label="Toggle navigation"]')
    page.locator('.navigation-settings .settings-button').last.click()
    page.wait_for_selector('.preferences[open] output')
    rows = int(re.search(r'(\d+) rows', page.locator('.preferences output').inner_text()).group(1))
    page.click('[aria-label="Close settings"]')
    time.sleep(0.3)
    if page.locator('.navigation-drawer[open]').count():
        page.keyboard.press('Escape')
        time.sleep(0.4)
    # The echoed output is on the second row; press on its text.
    x, y = box['x'] + box['width'] * 0.25, box['y'] + 1.5 * box['height'] / rows
    phone.touch('touchStart', x, y)
    time.sleep(0.75)
    phone.touch('touchEnd')
    time.sleep(0.4)
    bar = page.locator(f'{VIS} .selection-actions')
    handles = page.locator(f'{VIS} .selection-handle')
    check('a long press selects text and offers Copy', bar.count() == 1 and bar.locator('button').first.inner_text() == 'Copy', bar.count())
    check('a selection has a handle at each end', handles.count() == 2, handles.count())
    if handles.count() == 2:
        end = handles.nth(1).bounding_box()
        hx, hy = end['x'] + end['width'] / 2, end['y'] + 10
        phone.touch('touchStart', hx, hy)
        for step in range(1, 9):
            phone.touch('touchMove', hx + step * 8, hy)
            time.sleep(0.02)
        phone.touch('touchEnd')
        time.sleep(0.4)
        moved = handles.nth(1).bounding_box()
        check('dragging the end handle extends the selection', moved['x'] > end['x'] + 20, f"{end['x']:.0f} -> {moved['x']:.0f}")
        check('the Copy bar returns after dragging a handle', bar.count() == 1)
    page.locator(f'{VIS} .selection-actions [aria-label="Clear selection"]').click()
    time.sleep(0.3)
    check('clearing removes the bar and handles', bar.count() == 0 and handles.count() == 0)

    # Attach: a phone's image picker backgrounds the page and closes the keyboard.
    page.click(f'{VIS} .terminal-host')
    phone.keyboard(True)
    page.wait_for_selector(f'{VIS} .attach-image')
    check('the image picker is not shown as a control', phone.js("[...document.querySelectorAll('.image-picker')].every(e => !e.offsetParent)"))
    for attempt in (1, 2):
        with page.expect_file_chooser() as chooser:
            page.click(f'{VIS} .attach-image')
        page.evaluate("""() => { Object.defineProperty(document, 'hidden', {configurable: true, get: () => true});
          Object.defineProperty(document, 'visibilityState', {configurable: true, get: () => 'hidden'}); document.dispatchEvent(new Event('visibilitychange')); }""")
        phone.keyboard(False)
        page.evaluate("""() => { Object.defineProperty(document, 'hidden', {configurable: true, get: () => false});
          Object.defineProperty(document, 'visibilityState', {configurable: true, get: () => 'visible'}); document.dispatchEvent(new Event('visibilitychange')); }""")
        chooser.value.set_files(str(image))
        page.wait_for_function(f"[...document.querySelectorAll('{VIS} .attachment-status')].some(e => e.textContent.startsWith('Image reference inserted'))", timeout=10000)
        check(f'attach {attempt} uploads and inserts after the keyboard closed', len(phone.uploads) == attempt and phone.uploads[-1] == 200, phone.uploads)
        page.click(f'{VIS} .terminal-host')
        phone.keyboard(True)
        page.wait_for_selector(f'{VIS} .attach-image')
    phone.keyboard(False)

    # Drawer: visible row menus, then Settings.
    page.click('[aria-label="Toggle navigation"]')
    page.wait_for_selector('.navigation-drawer[open]')
    time.sleep(0.5)
    pane_name = page.locator('.navigation-drawer .pane-link[aria-current="page"] .pane-name').inner_text()
    check('the phone header matches the selected pane in the drawer',
          pane_name and page.locator('.mobile-location .pane-name').inner_text() == pane_name)
    more = page.locator('.navigation-drawer .tree-more')
    check('workspace, tab and selected pane rows each show a menu button', more.count() == 3, more.count())
    page.locator('.navigation-drawer .pane-more').click()
    time.sleep(0.3)
    labels = phone.js("[...document.querySelectorAll('dialog[open] button')].map(b => b.textContent.trim())")
    check('the pane menu offers split and close', 'Split pane' in labels and 'Close pane' in labels, labels)
    page.keyboard.press('Escape')
    time.sleep(0.3)
    page.locator('.navigation-settings .settings-button').last.click()
    page.wait_for_selector('.preferences[open]')
    time.sleep(0.6)
    sheet = phone.js("""(() => { const d = document.querySelector('.preferences[open]'), b = d.querySelector('.preferences-body'), r = d.getBoundingClientRect();
      const small = [...d.querySelectorAll('button, input[type=range], .switch-row, .segment')].filter(e => e.offsetParent && e.getBoundingClientRect().height < 43.5).length;
      return { overflow: b.scrollWidth > b.clientWidth + 1, full: r.width >= innerWidth - 1 && r.height >= innerHeight - 1, small, readout: d.querySelector('output').textContent,
        version: d.querySelector('.version-option small').textContent, switches: d.querySelectorAll('.switch-row input').length } })()""")
    check('Settings is a full sheet without sideways overflow', sheet['full'] and not sheet['overflow'], sheet)
    check('every Settings control is at least 44 px tall', sheet['small'] == 0, sheet['small'])
    check('text size reports columns and rows', re.search(r'\d+ px · \d+ columns × \d+ rows', sheet['readout']) is not None, sheet['readout'])
    check('Settings names the loaded build', sheet['version'].startswith('Development server · '), sheet['version'])
    # Copy access link: fetched on the tap, confirmed, and never rendered.
    copy = page.locator('[data-testid=copy-access-link]')
    copy.scroll_into_view_if_needed()
    for _ in range(2):  # a browser may refuse the clipboard on the first tap
        copy.click()
        page.wait_for_selector('[data-testid=access-settings] .success, [data-testid=access-settings] [role=alert]', timeout=5000)
        if page.locator('[data-testid=access-settings] .success').count():
            break
    access = phone.js("document.querySelector('[data-testid=access-settings]').innerText")
    check('Copy access link confirms the copy', 'Access link copied' in access, access[-160:] if 'token=' not in access else 'link was rendered')
    check('the access link is never rendered', 'token=' not in phone.js('document.documentElement.outerHTML'))
    page.click('[data-testid=show-access-qr]')
    page.wait_for_selector('.access-qr svg path', timeout=5000)
    code = phone.js("""(() => { const s = document.querySelector('.access-qr svg'), r = s.getBoundingClientRect();
      return { square: Math.abs(r.width - r.height) < 1, w: r.width, modules: s.querySelector('path').getAttribute('d').split('M').length - 1,
        fits: r.right <= innerWidth + 1, text: document.documentElement.outerHTML.includes('token=') } })()""")
    check('Show QR code draws a square code that fits the sheet', code['square'] and code['fits'] and code['w'] >= 200 and code['modules'] > 200, code)
    page.click('[data-testid=show-access-qr]')
    check('Hide QR code removes it', page.locator('.access-qr').count() == 0)
    columns = lambda: int(re.search(r'(\d+) columns', page.locator('.preferences output').inner_text()).group(1))
    wide = columns()
    page.click('[aria-label="Increase font size"]')
    page.click('[aria-label="Increase font size"]')
    time.sleep(0.8)
    check('larger text reports fewer columns', columns() < wide, f'{wide} -> {columns()}')
    page.locator('.preferences .size-readout .quiet').click()
    switches = page.locator('.preferences .switch-row input')
    check('phones get three terminal switches, all on', sheet['switches'] == 3 and all(switches.nth(i).is_checked() for i in range(3)))
    switches.nth(2).click()
    page.wait_for_function("document.querySelectorAll('.xterm canvas').length === 0", timeout=5000)
    check('turning smooth drawing off removes the canvas at once', phone.js("document.querySelectorAll('.xterm-rows > div').length") > 0)
    switches.nth(2).click()
    page.wait_for_function("document.querySelectorAll('.xterm canvas').length > 0", timeout=10000)
    check('turning it back on restores the canvas', True)
    switches.nth(0).click()
    switches.nth(1).click()
    page.click('[aria-label="Close settings"]')
    time.sleep(0.3)
    if page.locator('.navigation-drawer[open]').count():
        page.keyboard.press('Escape')
        time.sleep(0.4)
    page.click(f'{VIS} .terminal-host')
    sent = len(phone.resizes)
    phone.keyboard(True)
    check('with both keyboard switches off, keys stay hidden and the keyboard resizes', page.locator(f'{VIS} .terminal-keys').count() == 0 and len(phone.resizes) > sent)
    phone.keyboard(False)
    check('no page errors (selection, attach and settings)', not phone.errors, phone.errors[:2])
    phone.close()


def desktop(browser, url):
    context = browser.new_context(viewport={'width': 1280, 'height': 800})
    page = context.new_page()
    errors = []
    page.on('pageerror', lambda error: errors.append(str(error)[:200]))
    page.goto(url)
    page.wait_for_selector('.terminal-host .xterm', timeout=30000)
    time.sleep(1.0)
    settings = page.locator('.navigation-settings .settings-button')
    if not settings.first.is_visible():
        page.click('[aria-label="Toggle navigation"]')
    settings.first.click()
    page.wait_for_selector('.preferences[open]')
    box = page.evaluate("(() => { const r = document.querySelector('.preferences[open]').getBoundingClientRect(); return { w: r.width, inside: r.left > 0 && r.right < innerWidth && r.top >= 0 && r.bottom <= innerHeight } })()")
    check('desktop Settings is a centred dialog', box['inside'] and box['w'] <= 560, box)
    check('desktop shows only the drawing switch', page.locator('.preferences .switch-row input').count() == 1)
    check('no page errors (desktop)', not errors, errors[:2])
    context.close()


def fetch(url):
    """An unauthenticated reader: no cookie, no token."""
    try:
        with urllib.request.urlopen(urllib.request.Request(url, headers={'Accept': '*/*'}), timeout=20) as response:
            return response.status, {k.lower(): v for k, v in response.headers.items()}, response.read().decode()
    except urllib.error.HTTPError as error:
        return error.code, {k.lower(): v for k, v in error.headers.items()}, error.read().decode()


def sharing(browser, url, root):
    """Share pane: live and snapshot links, QR, the public page, and stopping."""
    context = browser.new_context(viewport={'width': 1280, 'height': 800})
    context.grant_permissions(['clipboard-read', 'clipboard-write'])
    page = context.new_page()
    errors = []
    page.on('pageerror', lambda error: errors.append(str(error)[:200]))
    page.goto(url)
    page.wait_for_selector('.terminal-host .xterm', timeout=30000)
    page.wait_for_function("document.querySelector('.terminal-detail')===null", timeout=20000)
    page.click('.terminal-host')
    # Put a marker well above the viewport and a different one on the screen.
    page.keyboard.type("clear; printf '%s\\n' \"SCROLLBACK-$((6*7))\"; seq 101 200; echo \"SHARED-<$((6*7))>&\"")
    page.keyboard.press('Enter')
    time.sleep(1.0)

    def create(kind):
        page.click('.workspace-menu summary')
        page.click('.workspace-menu-items button:has-text("Share pane")')
        page.wait_for_selector('[data-testid="create-share"]')
        page.check(f'input[name="share-kind"][value="{kind}"]')
        before = page.locator('[data-testid="share-link"]').count()
        page.click('[data-testid="create-share"]')
        page.wait_for_function(f"document.querySelectorAll('[data-testid=\"share-link\"]').length === {before + 1}", timeout=15000)
        link = page.locator('[data-testid="open-share"]').last.get_attribute('href')
        return link

    live = create('live')
    check('a created link is public, unguessable and copied', bool(re.fullmatch(r'http://127\.0\.0\.1:\d+/share/[A-Za-z0-9_-]{32}', live or ''))
          and page.evaluate('navigator.clipboard.readText()') == live)
    page.locator('[data-testid="share-qr"]').last.click()
    page.wait_for_selector('.share-link figure svg path')
    check('the link can be shown as a QR code', page.locator('.share-link figure svg').count() == 1)
    page.click('[aria-label="Close sharing"]')
    snapshot = create('snapshot')
    check('live and snapshot links are listed for the pane', page.locator('[data-testid="share-link"]').count() == 2 and snapshot != live)
    page.click('[aria-label="Close sharing"]')

    status, headers, text = fetch(live + '?format=text')
    check('an agent reads the pane as plain text without signing in', status == 200 and 'SHARED-<42>&' in text and headers.get('content-type', '').startswith('text/plain'), status)
    check('live links automatically include shell scrollback', 'SCROLLBACK-42' in text,
          f'lines={len(text.splitlines())}, history row={"101" in text.splitlines()}, '
          f'marker stem={"SCROLLBACK-" in text}, screen marker={"SHARED-<42>&" in text}')
    status, headers, body = fetch(live)
    policy = headers.get('content-security-policy', '')
    check('the public page is escaped, sandboxed and never cached', status == 200 and 'SHARED-&lt;42&gt;&amp;' in body and 'SHARED-<42>' not in body
          and 'sandbox allow-scripts' in policy and "default-src 'none'" in policy and headers.get('cache-control') == 'no-store', policy[:80])
    check('a link grants nothing else', fetch(live.rsplit('/', 1)[0] + '/' + 'A' * 32)[0] == 404
          and fetch(live.rsplit('/share/', 1)[0] + '/api/state')[0] == 401 and fetch(live.rsplit('/share/', 1)[0] + '/api/shares')[0] == 401)

    # A second device: no cookies, no storage, only the link.
    viewer_context = browser.new_context(viewport={'width': 900, 'height': 700})
    viewer, frozen = viewer_context.new_page(), viewer_context.new_page()
    viewer_errors = []
    viewer.on('pageerror', lambda error: viewer_errors.append(str(error)[:200]))
    viewer.on('console', lambda message: viewer_errors.append(message.text[:200]) if message.type in ('error', 'warning') and 'status of 404' not in message.text else None)
    viewer.on('requestfailed', lambda request: viewer_errors.append('request failed: ' + (request.failure or '')[:120]))
    viewer.goto(live)
    frozen.goto(snapshot)
    check('snapshots automatically include shell scrollback', 'SCROLLBACK-42' in frozen.inner_text('#text'))
    check('the page shows the pane and says it is live', 'SHARED-<42>&' in viewer.inner_text('#text') and viewer.inner_text('#kind') == 'Live')
    check('the page cannot reach the application origin', viewer.evaluate("(() => { try { localStorage.length; return false } catch { return origin === 'null' } })()"))
    page.click('.terminal-host')
    page.keyboard.type('echo "LATER-$((40+2))"')
    page.keyboard.press('Enter')
    # The page's own policy forbids evaluated strings, so read it from outside.
    def shows(locator, expected):
        deadline = time.time() + 15
        while time.time() < deadline:
            if expected in viewer.inner_text(locator):
                return True
            time.sleep(0.2)
        return False

    followed = shows('#text', 'LATER-42')
    check('a live link follows the pane', followed, viewer_errors[:2])
    frozen.reload()
    check('a snapshot does not change', 'SHARED-<42>&' in frozen.inner_text('#text') and 'LATER-42' not in frozen.inner_text('#text') and frozen.inner_text('#kind') == 'Snapshot')
    check('a reader cannot type into the pane', viewer.locator('input, textarea, [contenteditable]').count() == 0)

    ready = root / 'share-tui-ready'
    page.keyboard.type(' '.join(map(shlex.quote, [sys.executable, str(PROJECT / 'scripts/fixtures/share-tui.py'), str(ready)])))
    page.keyboard.press('Enter')
    deadline = time.monotonic() + 10
    while not ready.exists() and time.monotonic() < deadline:
        time.sleep(0.05)
    if not ready.exists():
        raise RuntimeError('The disposable full-screen transcript did not start.')
    tui_snapshot = create('snapshot')
    page.click('[aria-label="Close sharing"]')
    tui_live = create('live')
    page.click('[aria-label="Close sharing"]')
    scrollback = 'FIRST TRANSCRIPT ENTRY'
    check('snapshots automatically include full-screen history', scrollback in fetch(tui_snapshot + '?format=text')[2])
    viewer.goto(tui_live)
    check('live links automatically include full-screen history', scrollback in viewer.inner_text('#text'))
    page.click('.terminal-host')
    page.keyboard.press('x')
    check('full-screen redraw keeps history on the live page', shows('#text', 'UPDATED SCREEN')
          and scrollback in viewer.inner_text('#text'))
    check('full-screen updates do not alter the snapshot', 'UPDATED SCREEN' not in fetch(tui_snapshot + '?format=text')[2])
    page.keyboard.press('q')

    # Remove the TUI links before checking revocation of the two shell links.
    page.click('.workspace-menu summary')
    page.click('.workspace-menu-items button:has-text("Share pane")')
    for count in (3, 2):
        page.locator('[data-testid="stop-share"]').last.click()
        page.wait_for_function(f"document.querySelectorAll('[data-testid=share-link]').length === {count}")
    page.click('[aria-label="Close sharing"]')
    viewer.goto(live)

    page.click('.workspace-menu summary')
    page.click('.workspace-menu-items button:has-text("Share pane")')
    page.wait_for_selector('[data-testid="stop-share"]')
    page.locator('[data-testid="share-link"][data-live="true"] [data-testid="stop-share"]').click()
    page.wait_for_function("document.querySelectorAll('[data-testid=\"share-link\"]').length === 1", timeout=10000)
    check('stopping a link ends it at once, and only it', fetch(live)[0] == 404 and fetch(snapshot + '?format=json')[0] == 200)
    stopped = shows('#kind', 'Stopped')
    check('an open live page says the link was stopped', stopped)
    page.locator('[data-testid="stop-share"]').click()
    page.wait_for_function("document.querySelectorAll('[data-testid=\"share-link\"]').length === 0", timeout=10000)
    check('no link is left', fetch(snapshot)[0] == 404)
    check('no page errors (sharing)', not errors and not viewer_errors, (errors + viewer_errors)[:2])
    viewer_context.close()
    context.close()


def inserted_text_and_files(playwright, browser, url, root):
    """Multi-line text a phone keyboard inserts by itself (its clipboard row,
    dictation) arrives as typing, not as a paste event; and a file that is not
    an image can be attached. Wait with the page: frames are only reported then."""
    phone = Phone(playwright, browser, url, gpu=False)
    page = phone.page
    sent = lambda start: [json.loads(frame)['data'] for frame in phone.inputs[start:]]
    shows = lambda *outputs: all(re.search(output, phone.rows()) for output in outputs)

    def arrives(text, outputs, insert):
        start = len(phone.inputs)
        insert(text)
        deadline = time.time() + 10
        while not shows(*outputs) and time.time() < deadline:
            page.wait_for_timeout(100)
        page.wait_for_timeout(300)
        return shows(*outputs) and sent(start) == [text.replace('\n', '\r')], sent(start)

    # Chrome reports it as one insertion and would then drop the line breaks.
    ok, frames = arrives('echo KB$((40+1))\necho KB$((40+2))\n', ('KB41', 'KB42'), page.keyboard.insert_text)
    check('multi-line text inserted by the keyboard arrives once, with its line breaks', ok, frames)

    # Firefox reports it as a composition, whose one flush used to be dropped whole.
    def composed(text):
        phone.cdp.send('Input.imeSetComposition', {'text': text, 'selectionStart': len(text), 'selectionEnd': len(text)})
        phone.cdp.send('Input.insertText', {'text': text})
    ok, frames = arrives('echo IME$((50+1))\necho IME$((50+2))\n', ('IME51', 'IME52'), composed)
    check('multi-line text committed as a composition arrives once, with its line breaks', ok, frames)
    start = len(phone.inputs)
    composed('echo ONE$((70+1))')
    page.keyboard.press('Enter')
    check('an ordinary composition and typing after it are unaffected',
          phone.run('echo AFTER$((80+1))', 'AFTER81') and shows('ONE71') and sent(start)[:2] == ['echo ONE$((70+1))', '\r'], sent(start))

    # Any file: staged under a safe form of its own name, its path inserted, not sent.
    notes = root / 'Meeting notes (v2).txt'
    notes.write_text('attached text\n')
    phone.keyboard(True)
    page.wait_for_selector(f'{VIS} .attach-image')
    check('the file chooser is not limited to images', page.get_attribute(f'{VIS} .image-picker', 'accept') is None)
    with page.expect_file_chooser() as chooser:
        page.click(f'{VIS} .attach-image')
    start = len(phone.inputs)
    chooser.value.set_files(str(notes))
    page.wait_for_function(f"[...document.querySelectorAll('{VIS} .attachment-status')].some(e => e.textContent.startsWith('File reference inserted'))", timeout=10000)
    page.wait_for_timeout(300)
    # The path wraps on a phone-width terminal: read it across the rows.
    quoted = re.search(r'"(/[^"]*)"', phone.rows().replace('\n', ''))
    staged = Path(quoted.group(1) if quoted else '/nonexistent')
    check('a text file is staged under its own name with its content, and its quoted path inserted',
          phone.uploads == [200] and staged.name == 'Meeting_notes__v2_.txt' and staged.is_file() and staged.read_text() == 'attached text\n',
          (phone.uploads, staged.name))
    check('attaching submits nothing', sent(start) == [f' "{staged}" '], sent(start))
    page.keyboard.press('Control+C')
    check('no page errors with inserted text and files', not phone.errors, phone.errors[:3])
    phone.close()


def held_keys_and_hidden_panes(playwright, browser, url):
    """Last: it adds a pane to the shared disposable Core. Socket frames are
    only reported while Playwright runs, so wait with the page, not time.sleep."""
    phone = Phone(playwright, browser, url, gpu=False)
    page = phone.page
    focused = "document.activeElement?.classList.contains('xterm-helper-textarea') === true"
    ups = lambda: sum(frame.count('\\u001b[A') for frame in phone.inputs)
    # A held arrow key repeats without focusing the terminal on each repeat.
    phone.keyboard(True)
    page.wait_for_selector(f'{VIS} .terminal-keys')
    box = page.locator(f'{VIS} .terminal-keys [aria-label="Arrow up"]').bounding_box()
    phone.js('document.activeElement?.blur()')  # The keyboard dismissed while the keys stay.
    start = ups()
    phone.touch('touchStart', box['x'] + box['width'] / 2, box['y'] + box['height'] / 2)
    page.wait_for_timeout(1200)
    repeats = ups() - start
    check('a held arrow key repeats', repeats >= 4, repeats)
    check('repeats do not focus the terminal or reopen the keyboard', not phone.js(focused))
    # The key row leaves while the key is still held: no pointer event ends the hold.
    phone.keyboard(False)
    check('the key row is gone under the held key', page.locator(f'{VIS} .terminal-keys').count() == 0)
    stopped = ups()
    page.wait_for_timeout(600)
    check('the repeat stops when the key row is removed', ups() == stopped, ups() - stopped)
    phone.cdp.send('Input.dispatchTouchEvent', {'type': 'touchCancel', 'touchPoints': []})  # No tap on what lies beneath now.
    page.wait_for_timeout(200)
    check('nothing is sent or focused after the row is gone', ups() == stopped and not phone.js(focused))

    # A pane kept mounted but hidden neither keeps focus nor accepts typing.
    page.click(f'{VIS} .terminal-host')
    check('tapping the terminal focuses it', phone.js(focused))
    phone.run('echo first$((40+2))', r'first42')
    page.click('[aria-label="Toggle navigation"]')
    page.wait_for_selector('.navigation-drawer[open]')
    page.locator('.navigation-drawer [aria-label^="New pane in"]').first.click()
    page.wait_for_function("document.querySelectorAll('.kept-pane').length === 2 && document.querySelectorAll('.kept-pane[hidden] .xterm-helper-textarea').length === 1", timeout=15000)
    page.wait_for_function("!document.querySelector('.navigation-drawer[open]')")
    page.wait_for_function(f"document.querySelector('{VIS} .terminal-detail') === null && document.querySelector('{VIS} .xterm')", timeout=20000)
    check('the hidden pane does not keep focus', phone.js("!document.querySelector('.kept-pane[hidden]').contains(document.activeElement)"))
    check('the pane shown instead is not focused', not phone.js(focused))
    # Browsers differ on blurring a hidden textarea: deliver keys to it regardless.
    sent = len(phone.inputs)
    phone.js("""(() => { const hidden = document.querySelector('.kept-pane[hidden] .xterm-helper-textarea');
      for (const type of ['keydown', 'keypress', 'keyup']) hidden.dispatchEvent(new KeyboardEvent(type, { key: ' ', code: 'Space', keyCode: 32, charCode: type === 'keypress' ? 32 : 0, which: 32, bubbles: true, cancelable: true }));
      hidden.value = ' '; hidden.dispatchEvent(new InputEvent('input', { data: ' ', inputType: 'insertText', bubbles: true })); })()""")
    page.wait_for_timeout(400)
    check('keys delivered to a hidden pane are not sent', len(phone.inputs) == sent, phone.inputs[sent:][:2])
    # The same keys do reach the pane on screen: the refusal is about visibility.
    phone.js(f"""(() => {{ const shown = document.querySelector('{VIS} .xterm-helper-textarea');
      for (const type of ['keydown', 'keypress', 'keyup']) shown.dispatchEvent(new KeyboardEvent(type, {{ key: ' ', code: 'Space', keyCode: 32, charCode: type === 'keypress' ? 32 : 0, which: 32, bubbles: true, cancelable: true }})); }})()""")
    page.wait_for_timeout(400)
    check('the same keys reach the visible pane', len(phone.inputs) > sent)
    page.click(f'{VIS} .terminal-host')
    check('the new pane accepts typing after a tap', phone.run('echo second$((50+5))', r'second55'))
    page.click('[aria-label="Previous pane"]')
    page.wait_for_function(f"/first42/.test(document.querySelector('{VIS} .xterm-rows')?.textContent || '')", timeout=10000)
    check('returning to a pane does not focus it', not phone.js(focused))
    check('the hidden pane received none of the other pane\'s typing', 'second55' not in phone.rows())
    page.click(f'{VIS} .terminal-host')
    check('the first pane accepts typing again after a tap', phone.run('echo third$((60+6))', r'third66'))
    check('no page errors (held keys and hidden panes)', not phone.errors, phone.errors[:2])
    phone.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', type=Path, default=PROJECT / 'target/release/herdr-webapp')
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix='herdr-ui-e2e-') as temporary:
        root = Path(temporary)
        os.chmod(root, 0o700)
        state = root / 'state.json'
        image = root / 'dot.png'
        png(image)
        port, backend = free_port(), free_port()
        log = open(root / 'dev.log', 'wb')
        dev = subprocess.Popen([sys.executable, '-B', str(PROJECT / 'scripts/dev.py'), '--no-build', '--binary', str(args.binary.resolve()),
                                '--port', str(port), '--backend-port', str(backend), '--origin', f'http://127.0.0.1:{port}',
                                '--state-file', str(state)], stdin=subprocess.DEVNULL, stdout=log, stderr=log, start_new_session=True)
        try:
            deadline = time.time() + 90
            while not state.exists():
                if dev.poll() is not None or time.time() > deadline:
                    raise RuntimeError('The disposable dev session did not start; run `make dev` to see why.')
                time.sleep(0.2)
            url = json.loads(state.read_text())['privateSignInUrl']
            with sync_playwright() as playwright:
                browser = playwright.chromium.launch(channel='chrome', headless=True)
                try:
                    keyboard_and_scrolling(playwright, browser, url)
                    selection_attach_and_settings(playwright, browser, url, image)
                    desktop(browser, url)
                    sharing(browser, url, root)
                    inserted_text_and_files(playwright, browser, url, root)
                    held_keys_and_hidden_panes(playwright, browser, url)
                finally:
                    browser.close()
        finally:
            if dev.poll() is None:
                os.killpg(dev.pid, signal.SIGINT)
                try:
                    dev.wait(timeout=30)
                except subprocess.TimeoutExpired:
                    os.killpg(dev.pid, signal.SIGKILL)
            log.close()
    if failures:
        print(f'UI E2E FAILED: {len(failures)} check(s): ' + '; '.join(failures))
        return 1
    print('ALL UI E2E CHECKS PASSED (isolated Core, headless Chrome, synthetic touch)')
    return 0


if __name__ == '__main__':
    sys.exit(main())
