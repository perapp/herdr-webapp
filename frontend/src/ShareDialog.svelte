<script lang="ts">
  import { onMount } from 'svelte';
  import { errorMessage } from './lib/api';
  import { writeClipboard } from './lib/clipboard';
  import { qrImage } from './lib/qr';
  import type { QrImage } from './lib/qr';
  import { createShare, describeShare, listShares, revokeShares, shareUnsupported, shareUrl } from './lib/share';
  import type { ShareLink } from './lib/share';
  let { terminal, title, connected, peerMode = false, close }: { terminal: string; title: string; connected: boolean; peerMode?: boolean; close: () => void } = $props();
  let dialog: HTMLDialogElement;
  let links = $state<ShareLink[]>([]);
  let loading = $state(true);
  let busy = $state(false);
  let unsupported = $state('');
  let issue = $state('');
  let message = $state('');
  let kind = $state<'live' | 'snapshot'>('live');
  let qr = $state<{ id: string; image: QrImage }>();
  const abort = new AbortController();
  const mine = $derived(links.filter(link => link.terminal === terminal));
  const others = $derived(links.filter(link => link.terminal !== terminal));
  const host = $derived(peerMode ? 'this computer is connected' : 'this server is running');
  function dismiss() { dialog.close(); close(); }
  async function load() {
    try {
      const list = await listShares(abort.signal);
      links = list.shares; unsupported = list.supported ? '' : list.reason || 'Shared links cannot be opened right now.';
    } catch (error) {
      if (abort.signal.aborted) return;
      if (shareUnsupported(error)) unsupported = `Sharing a pane is not supported by this ${peerMode ? 'connector' : 'server'} yet. Update it and try again.`;
      else issue = 'Shared links could not be loaded. Check the connection and try again.';
    } finally { loading = false; }
  }
  async function copy(link: ShareLink, created = false) {
    issue = '';
    try { await writeClipboard(shareUrl(link)); message = created ? 'Link created and copied.' : 'Link copied.'; }
    // The tap that started a request may have expired by the time it answers.
    catch { message = created ? 'Link created. Tap “Copy link” to copy it.' : ''; if (!created) issue = 'This browser blocked the clipboard. Use the QR code or “Open”.'; }
  }
  async function create() {
    if (busy || !connected) return;
    busy = true; issue = ''; message = '';
    try {
      const link = await createShare(terminal, title, kind === 'live', abort.signal);
      links = [...links, link];
      await copy(link, true);
    } catch (error) { if (!abort.signal.aborted) issue = errorMessage(error); }
    finally { busy = false; }
  }
  async function stop(link?: ShareLink) {
    if (busy) return;
    busy = true; issue = ''; message = '';
    try {
      await revokeShares(link?.id, abort.signal);
      links = link ? links.filter(item => item.id !== link.id) : [];
      if (!link || qr?.id === link.id) qr = undefined;
      message = link ? 'Stopped sharing. That link no longer works.' : 'Stopped sharing. None of the links work any more.';
    } catch (error) {
      // The outcome is unknown: show what the computer says now.
      if (!abort.signal.aborted) { issue = errorMessage(error); void load(); }
    } finally { busy = false; }
  }
  async function toggleQr(link: ShareLink) {
    if (qr?.id === link.id) { qr = undefined; return; }
    try { qr = { id: link.id, image: await qrImage(shareUrl(link)) }; }
    catch { issue = 'The QR code could not be drawn. Use “Copy link” instead.'; }
  }
  onMount(() => { dialog.showModal(); void load(); return () => abort.abort(); });
</script>

<dialog class="share-dialog" data-testid="share-dialog" bind:this={dialog} aria-labelledby="share-heading" oncancel={event => { event.preventDefault(); dismiss(); }}>
  <header><div><p class="eyebrow">Share pane</p><h2 id="share-heading">{title}</h2></div><button class="quiet dismiss" aria-label="Close sharing" onclick={dismiss}>×</button></header>
  <div class="share-body">
    {#if loading}<p role="status">Loading shared links…</p>
    {:else}
      {#if unsupported}<p class="notice" role="alert">{unsupported}</p>
      {:else}
        <p>Anyone with the link can read this pane’s text in a browser or with an agent, without signing in. They cannot type, and they see no other pane.</p>
        <fieldset disabled={busy}>
          <legend>Link type</legend>
          <label><input type="radio" name="share-kind" value="live" bind:group={kind} /><span><strong>Live</strong><small>Follows the pane while {host}.</small></span></label>
          <label><input type="radio" name="share-kind" value="snapshot" bind:group={kind} /><span><strong>Snapshot</strong><small>The text as it is now. Never updates.</small></span></label>
        </fieldset>
        <button class="primary" data-testid="create-share" disabled={busy || !connected} onclick={() => void create()}>{busy ? 'Working…' : 'Create link'}</button>
        <p class="hint">Check the pane for passwords and keys first. {kind === 'live' ? 'A live link also shows whatever appears there later, until you stop sharing.' : 'The link works until you stop sharing.'}</p>
      {/if}
      {#if message}<p class="success" role="status">{message}</p>{/if}
      {#if issue}<p class="failure" role="alert">{issue}</p>{/if}
      {#if mine.length}
        <section aria-labelledby="share-mine"><h3 id="share-mine">Links to this pane</h3>{#each mine as link (link.id)}{@render row(link, false)}{/each}</section>
      {/if}
      {#if others.length}
        <details><summary>Other shared panes ({others.length})</summary>{#each others as link (link.id)}{@render row(link, true)}{/each}</details>
      {/if}
      {#if links.length > 1}<button class="danger" disabled={busy} onclick={() => void stop()}>Stop sharing all {links.length} links</button>{/if}
    {/if}
  </div>
</dialog>

{#snippet row(link: ShareLink, named: boolean)}
  <div class="share-link" data-testid="share-link" data-live={link.live}>
    <p class="what">{#if named}<strong>{link.title}</strong>{/if}<span>{describeShare(link)}</span></p>
    <div class="actions">
      <button data-testid="copy-share" onclick={() => void copy(link)}>Copy link</button>
      <button data-testid="share-qr" aria-expanded={qr?.id === link.id} onclick={() => void toggleQr(link)}>{qr?.id === link.id ? 'Hide QR code' : 'QR code'}</button>
      <a class="button" data-testid="open-share" href={shareUrl(link)} target="_blank" rel="noopener noreferrer">Open</a>
      <button class="danger" data-testid="stop-share" disabled={busy} onclick={() => void stop(link)}>Stop sharing</button>
    </div>
    {#if qr?.id === link.id}
      <figure>
        <svg viewBox="0 0 {qr.image.size} {qr.image.size}" role="img" aria-label="QR code of the shared pane link" shape-rendering="crispEdges"><rect width={qr.image.size} height={qr.image.size} fill="#fff" /><path d={qr.image.path} fill="#000" /></svg>
        <figcaption class="hint">Scan to open this pane read-only on another device.</figcaption>
      </figure>
    {/if}
  </div>
{/snippet}

<style>
  dialog.share-dialog { width: min(480px, calc(100vw - 24px)); max-height: calc(100dvh - 32px); padding: 0; overflow: hidden; border-radius: 16px; background: var(--base); }
  dialog.share-dialog[open] { display: flex; flex-direction: column; }
  header { flex-shrink: 0; display: flex; justify-content: space-between; align-items: center; gap: 12px; padding: 20px 16px 16px 24px; border-bottom: 1px solid var(--line); }
  .eyebrow { margin: 0 0 5px; }
  h2 { margin: 0; font-size: 1.384615rem; font-weight: 600; letter-spacing: -.025em; overflow-wrap: anywhere; }
  h3 { font-size: 1rem; margin: 20px 0 8px; font-weight: 600; }
  .dismiss { flex-shrink: 0; min-width: 44px; min-height: 44px; font-size: 1.846154rem; padding: 0; }
  .share-body { min-height: 0; overflow: auto; overscroll-behavior: contain; padding: 20px 24px max(20px, env(safe-area-inset-bottom)); }
  p { margin: 0 0 12px; font-size: .923077rem; line-height: 1.55; overflow-wrap: anywhere; }
  fieldset { border: 0; margin: 0 0 12px; padding: 0; min-width: 0; }
  legend { padding: 0; margin-bottom: 4px; color: var(--muted); font-size: .846154rem; }
  label { display: flex; align-items: center; gap: 10px; min-height: 44px; padding: 4px 0; cursor: pointer; }
  label span { display: flex; flex-direction: column; min-width: 0; }
  label strong, .what strong { font-weight: 550; }
  small, .hint, .what span { color: var(--muted); font-size: .846154rem; }
  .hint { margin-top: 12px; }
  button, a.button { min-height: 44px; max-width: 100%; }
  a.button { display: inline-flex; align-items: center; padding: 0 12px; border: 1px solid var(--line); border-radius: 6px; color: inherit; text-decoration: none; }
  .share-link { border: 1px solid var(--line); border-radius: 12px; background: var(--panel); padding: 12px; margin-bottom: 8px; }
  .what { display: flex; flex-direction: column; margin-bottom: 8px; }
  .actions { display: flex; gap: 8px; flex-wrap: wrap; }
  figure { margin: 12px 0 0; }
  figure svg { display: block; width: min(100%, 300px); height: auto; border-radius: 8px; }
  .danger { color: var(--error); }
  .success { color: var(--teal); }
  .failure, .notice { color: var(--error); }
  details { margin-top: 12px; }
  summary { min-height: 44px; display: flex; align-items: center; cursor: pointer; color: var(--muted); font-size: .846154rem; }
  @media (max-width: 600px) { dialog.share-dialog { width: 100%; max-width: none; margin: auto auto 0; max-height: calc(100dvh - max(16px, env(safe-area-inset-top))); border-radius: 16px 16px 0 0; } header { padding-left: 20px; } .share-body { padding: 18px 20px max(18px, env(safe-area-inset-bottom)); } }
</style>
