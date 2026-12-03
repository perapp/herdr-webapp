#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = ["playwright>=1.47,<2", "cryptography>=43", "websockets>=15,<16"]
# ///
"""Relay reconnect in the browser, with real binaries and headless Chrome.

Starts an isolated Core, relay and connector, pairs a phone-sized and a desktop
browser, then interrupts the connector. A short interruption must keep the
workspace on screen (paused, state shown on the navigation button) and resume
terminal input by itself; a long one must return to the connection status page.
The desktop browser also shares its pane: the public link is answered by the
computer through the relay, is unavailable while the computer is away, and
survives the connector restarting.

Never uses the user's Core and never prints pairing links or tokens. Headless
Chrome does not prove behaviour on a physical phone or across real networks.
"""
import argparse
import importlib.util
import json
import os
import shlex
import subprocess
from pathlib import Path
import shutil
import sys
import tempfile
import time
import urllib.error
import urllib.request

from playwright.sync_api import sync_playwright

PROJECT = Path(__file__).resolve().parent.parent
spec = importlib.util.spec_from_file_location('herdr_enterprise_e2e', PROJECT / 'scripts/enterprise-e2e.py')
base = importlib.util.module_from_spec(spec)
spec.loader.exec_module(base)
check, shell, new_page, dev = base.check, base.shell, base.new_page, base.dev
TOGGLE = '.navigation-toggle'
STATUS_PAGE = '[data-testid=connection-workspace]'
# Records everything the page showed between two checks, not just its end state.
OBSERVE = """() => {
  const seen = window.__seen = { links: [], statusPage: false, banner: false, terminalGone: false };
  const sample = () => {
    const link = document.querySelector('.navigation-toggle')?.dataset.link;
    if (link && seen.links.at(-1) !== link) seen.links.push(link);
    if (document.querySelector('[data-testid=connection-workspace]')) seen.statusPage = true;
    if (document.querySelector('.connection-banner')) seen.banner = true;
    if (!document.querySelector('.xterm')) seen.terminalGone = true;
  };
  sample();
  window.__observer?.disconnect();
  window.__observer = new MutationObserver(sample);
  window.__observer.observe(document.body, { subtree: true, childList: true, attributes: true });
  document.querySelector('.app-shell').__kept = true;
}"""


class Fixture(base.Fixture):
    """The enterprise fixture without its policy: an ordinary relay and connector."""
    def __init__(self, binary, root):
        super().__init__(binary, root)
        plain = root / 'plain-config'
        plain.mkdir(mode=0o700)
        self.relay_env['XDG_CONFIG_HOME'] = str(plain)

    def start_relay(self):
        relay = self.spawn('relay', ['serve-relay', '--allow-http-loopback', '--bind', '127.0.0.1', '--port', str(self.port),
                                     '--public-origin', self.origin], self.relay_env)
        self.wait_http('/healthz', relay)
        return relay

    def stop_connector(self, proc):
        dev.stop_group(proc)
        self.children.remove(proc)
        (self.root / 'connector-a.ready').unlink(missing_ok=True)


def wait_for(page, expression, timeout):
    # Polled through the debugger: the page's CSP forbids wait_for_function's eval.
    deadline = time.time() + timeout
    while time.time() < deadline:
        if page.evaluate(expression):
            return True
        time.sleep(0.1)
    return False


def public(url):
    """An unauthenticated reader of a shared pane link: status and text."""
    try:
        with urllib.request.urlopen(url + '?format=text', timeout=30) as response:
            return response.status, response.read().decode()
    except urllib.error.HTTPError as error:
        return error.code, error.read().decode()


def share_dialog(page):
    page.click('.workspace-menu summary')
    page.click('.workspace-menu-items button:has-text("Share pane")')
    page.wait_for_selector('[data-testid="share-dialog"] [data-testid="create-share"]', timeout=15000)


def scenario(f, browser, name, state, connector, **context_options):
    context = browser.new_context(**context_options)
    page = new_page(context)
    try:
        page.goto(f.pairing_url(state))
        check(f'{name}: pairs and shows a connected navigation button',
              wait_for(page, f"document.querySelector('{TOGGLE}')?.dataset.link==='connected'", 60))
        check(f'{name}: terminal accepts input', shell(page, 'echo $((4000+321))', '4321'))
        link = None
        if name == 'desktop':
            share_dialog(page)
            page.click('[data-testid="create-share"]')
            page.wait_for_selector('[data-testid="open-share"]', timeout=15000)
            link = page.get_attribute('[data-testid="open-share"]', 'href')
            page.click('[aria-label="Close sharing"]')
            machine = link.split('/share/')[1].split('/')[0] if '/share/' in link else ''
            check('share: the link names the relay and this computer only', link.startswith(f.origin + '/share/') and len(machine) == 43 and len(link.rsplit('/', 1)[1]) == 32)
            status, text = public(link)
            check('share: anyone reaching the relay reads the pane through it', status == 200 and '4321' in text, status)
            check('share: a wrong token and an unknown computer reveal nothing', public(link[:-1] + ('A' if link[-1] != 'A' else 'B'))[0] == 404
                  and public(link.replace(machine, 'A' * 43))[0] == 503)
        # The phone drawer repeats the state in words; desktop has no drawer.
        drawer = "document.querySelector('.drawer-link')"
        has_drawer = page.evaluate(f'!!{drawer}')
        check(f'{name}: drawer heading says Connected', not has_drawer or page.evaluate(f"{drawer}.textContent==='Connected' && {drawer}.dataset.link==='connected'"))

        # Short interruption: the connector restarts well inside the grace period.
        page.evaluate(OBSERVE)
        f.stop_connector(connector)
        if link:
            check('share: unavailable while the computer is away', public(link)[0] == 503)
        check(f'{name}: navigation button shows reconnecting',
              wait_for(page, f"document.querySelector('{TOGGLE}')?.dataset.link==='reconnecting'", 30))
        frozen = page.evaluate("!!document.querySelector('.xterm') && !document.querySelector('[data-testid=connection-workspace]')")
        check(f'{name}: workspace and terminal stay on screen while reconnecting', frozen)
        check(f'{name}: drawer heading says Reconnecting', not has_drawer or page.evaluate(f"{drawer}.textContent==='Reconnecting…' && {drawer}.dataset.link==='reconnecting'"))
        connector = f.start_connector(state)
        check(f'{name}: reconnects by itself',
              wait_for(page, f"document.querySelector('{TOGGLE}')?.dataset.link==='connected'", 60))
        seen = page.evaluate("({...window.__seen, kept: document.querySelector('.app-shell')?.__kept === true})")
        check(f'{name}: the same workspace is kept, with no status page or banner in between',
              seen['kept'] and not seen['statusPage'] and not seen['banner'] and not seen['terminalGone'], str(seen))
        check(f'{name}: button went connected, reconnecting, connected', seen['links'] == ['connected', 'reconnecting', 'connected'], str(seen['links']))
        check(f'{name}: terminal accepts input again after reconnecting', shell(page, 'echo $((5000+432))', '5432', timeout=30))
        if link:
            time.sleep(1.0)
            status, text = public(link)
            check('share: the same live link works again after the connector restarted', status == 200 and '5432' in text, status)

        # Long outage: after the grace period the status page takes over, without stale terminals.
        f.stop_connector(connector)
        check(f'{name}: a long outage returns to the connection status page',
              wait_for(page, f"!!document.querySelector('{STATUS_PAGE}') && !document.querySelector('.xterm')", 45))
        connector = f.start_connector(state)
        check(f'{name}: the workspace returns when the computer is back',
              wait_for(page, f"document.querySelector('{TOGGLE}')?.dataset.link==='connected'", 90))
        check(f'{name}: terminal accepts input after the outage', shell(page, 'echo $((6000+543))', '6543', timeout=30))
        if link:
            share_dialog(page)
            page.click('[data-testid="stop-share"]')
            check('share: stopping it in the app ends the link', wait_for(page, "!document.querySelector('[data-testid=share-link]')", 15) and public(link)[0] == 404)
            page.click('[aria-label="Close sharing"]')
        check(f'{name}: no page errors', not page.errors, '; '.join(page.errors[:3]))
    finally:
        context.close()
    return connector


def graph_scenario(f, browser, state):
    # Register a second disposable Core through a local stand-in for SSH.
    remote_root = f.root / 'graph-core'
    remote_root.mkdir(mode=0o700)
    remote_env = dev.isolated_env(remote_root, os.environ)
    command = 'env -i ' + ' '.join(shlex.quote(f'{key}={value}') for key, value in remote_env.items()) + ' sh -c'

    def remote(*args):
        return subprocess.run([f.hc, *args], env=remote_env, cwd=remote_root,
                              capture_output=True, timeout=20, check=True)

    remote('server', 'start')
    remote_state = f.root / 'connector-graph'
    try:
        f.hc_call('machine', 'add', '--via', command, '--name', 'graph-peer')
        deadline = time.monotonic() + 15
        while not any(machine['name'] == 'graph-peer' and machine['state'] == 'connected'
                      for machine in json.loads(f.hc_call('machine', 'ls'))['machines']):
            if time.monotonic() >= deadline:
                raise RuntimeError('The disposable Core link did not connect.')
            time.sleep(0.1)
        f.start_connector(state)
        local_env = f.env
        f.env = remote_env
        try:
            remote_connector = f.start_connector(remote_state)
        finally:
            f.env = local_env

        with browser.new_context(viewport={'width': 390, 'height': 844}, is_mobile=True, has_touch=True) as context:
            page = new_page(context)
            opened = []
            for computer in (state, remote_state):
                page.goto(f.pairing_url(computer))
                page.wait_for_selector(f'{TOGGLE}[data-link=connected]', timeout=60000)
                opened.append('/' + page.url.split('/', 3)[-1])
            page.goto(f.origin + '/')
            graph = page.locator('[data-testid=computer-graph]')
            graph.locator('[data-testid=core-edge][data-link=connected]').wait_for(timeout=30000)
            both_connected = wait_for(page, "document.querySelectorAll('[data-testid=open-computer] [data-link=connected]').length===2", 30)
            check('connections graph shows both paired computers and one directed Core edge',
                  both_connected and graph.locator('[data-testid=core-edge]').count() == 1
                  and graph.locator('[data-testid=core-only-computer]').count() == 0,
                  graph.locator('[data-link]').evaluate_all('(nodes) => nodes.map(node => node.dataset.link)'))
            check('the graph fits a phone width', page.evaluate('document.documentElement.scrollWidth <= innerWidth'))
            dev.stop_group(remote_connector)
            f.children.remove(remote_connector)
            graph.get_by_role('button', name='Refresh').click(timeout=30000)
            graph.locator(f'a[href="{opened[1]}"] [data-link=unavailable]').wait_for(timeout=30000)
            check('an unavailable connector does not erase the still-connected native Core edge',
                  graph.locator('[data-testid=core-edge][data-link=connected]').count() == 1)
            graph.locator(f'a[href="{opened[0]}"]').tap()
            check('a graph node opens its workspace',
                  wait_for(page, f"document.querySelector('{TOGGLE}')?.dataset.link==='connected'", 60))
    finally:
        remote('server', 'stop')


def run(f, playwright, browser, graph_only=False):
    f.start_core()
    f.start_relay()
    state = f.root / 'connector-a'
    connector = f.start_connector(state)
    if not graph_only:
        connector = scenario(f, browser, 'phone', state, connector, **playwright.devices['Pixel 7'])
        connector = scenario(f, browser, 'desktop', state, connector, viewport={'width': 1280, 'height': 800})
    # Start with a fresh connector snapshot for the new native registration.
    f.stop_connector(connector)
    graph_scenario(f, browser, state)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', type=Path, default=PROJECT / 'target/release/herdr-webapp')
    parser.add_argument('--graph-only', action='store_true', help='run only the directed-graph browser scenario')
    parser.add_argument('--keep', action='store_true', help='keep the private fixture directory for inspection')
    args = parser.parse_args()
    root = Path(tempfile.mkdtemp(prefix='herdr-reconnect-e2e-'))
    root.chmod(0o700)
    fixture = Fixture(args.binary.resolve(), root)
    started = time.time()
    try:
        with sync_playwright() as playwright:
            browser = playwright.chromium.launch(channel='chrome', headless=True, args=['--disable-features=WebRtcHideLocalIpsWithMdns'])
            try:
                run(fixture, playwright, browser, args.graph_only)
            finally:
                browser.close()
    finally:
        fixture.close()
        if args.keep:
            print(f'Kept PRIVATE fixture: {root}', file=sys.stderr)
        else:
            shutil.rmtree(root, ignore_errors=True)
    if base.failures:
        print(f'RELAY RECONNECT E2E FAILED: {len(base.failures)} check(s): ' + '; '.join(base.failures))
        return 1
    print(f'ALL RELAY RECONNECT E2E CHECKS PASSED in {time.time() - started:.0f}s (isolated Core, headless phone and desktop Chrome)')
    return 0


if __name__ == '__main__':
    sys.exit(main())
