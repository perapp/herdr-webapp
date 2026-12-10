(() => {
  'use strict';
  const root = document.documentElement, data = root.dataset;
  const text = document.getElementById('text'), status = document.getElementById('status');
  const kind = document.getElementById('kind'), wrap = document.getElementById('wrap');
  if (data.error) return;
  wrap.addEventListener('click', () => {
    wrap.setAttribute('aria-pressed', String(text.classList.toggle('wrap')));
  });
  const time = seconds => new Date(Number(seconds) * 1000).toLocaleString();
  const describe = () => {
    if (data.live !== '1') { kind.textContent = 'Snapshot'; status.textContent = 'Taken ' + time(data.updated) + ' · does not update'; }
    else if (data.gone) { kind.textContent = 'Stopped'; status.textContent = 'This link is no longer shared'; }
    else if (data.ended === '1') { kind.textContent = 'Ended'; status.textContent = 'The pane is no longer available · last changed ' + time(data.updated); }
    else if (data.stale === '1') { kind.textContent = 'Waiting'; status.textContent = 'The sharing computer is not answering · retrying'; }
    else { kind.textContent = 'Live'; status.textContent = 'Last changed ' + time(data.updated); }
  };
  // A terminal's news is at the end: start there, and stay there while the
  // reader has not scrolled away.
  const atEnd = () => text.scrollHeight - text.scrollTop - text.clientHeight < 24;
  const toEnd = () => { text.scrollTop = text.scrollHeight; };
  describe(); toEnd();
  if (data.live !== '1') return;
  // An ended pane rarely comes back (only if its computer's Core was away):
  // ask far less often, so an open page does not keep that computer busy.
  const LIVE = 2000, ENDED = 30000;
  let timer, delay = LIVE, busy = false;
  const plan = () => { clearTimeout(timer); if (!data.gone && !document.hidden) timer = setTimeout(poll, data.ended === '1' ? Math.max(delay, ENDED) : delay); };
  async function poll() {
    if (busy) return;
    busy = true;
    try {
      const response = await fetch(location.pathname + '?format=json&since=' + encodeURIComponent(data.rev), { cache: 'no-store', credentials: 'omit', referrerPolicy: 'no-referrer' });
      if (response.status === 404) data.gone = '1';
      else if (!response.ok) throw new Error('unavailable');
      else {
        const page = await response.json();
        delete data.stale; delay = LIVE;
        if (!page.unchanged && typeof page.text === 'string') {
          const follow = atEnd();
          text.textContent = page.text;
          data.rev = String(page.rev); data.updated = String(page.updatedAt); data.ended = page.ended ? '1' : '0';
          if (typeof page.title === 'string') { document.querySelector('h1').textContent = page.title; document.title = page.title + ' · Herdr'; }
          if (follow) toEnd();
        }
      }
    } catch { data.stale = '1'; delay = Math.min(delay * 2, 15000); }
    busy = false; describe(); plan();
  }
  document.addEventListener('visibilitychange', () => { if (document.hidden) clearTimeout(timer); else void poll(); });
  plan();
})();
