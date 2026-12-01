import { ApiError, request } from './api';
import { channelBase } from './channel';
import { record } from './schema';

/** A public, read-only link to one pane's text. `path` holds its secret token. */
export interface ShareLink { id: string; path: string; terminal: string; title: string; live: boolean; created: number }
export interface ShareList { supported: boolean; reason: string; limit: number; shares: ShareLink[] }

// `share/<token>` on a local server, `share/<computer>/<token>` through a relay.
const PATH = /^share\/(?:[A-Za-z0-9_-]{43}\/)?[A-Za-z0-9_-]{32}$/;
const unreadable = 'Shared link information is unreadable. Update this server or connector and try again.';

export function parseShare(value: unknown): ShareLink {
  if (!record(value) || typeof value.id !== 'string' || !/^[A-Za-z0-9_-]{1,64}$/.test(value.id) ||
      typeof value.path !== 'string' || !PATH.test(value.path) || typeof value.terminal !== 'string' ||
      typeof value.title !== 'string' || typeof value.live !== 'boolean' ||
      typeof value.created !== 'number' || !Number.isSafeInteger(value.created) || value.created < 0) {
    throw new Error(unreadable);
  }
  return { id: value.id, path: value.path, terminal: value.terminal, title: value.title, live: value.live, created: value.created };
}
export function parseShareList(value: unknown): ShareList {
  if (!record(value) || typeof value.supported !== 'boolean' || !Array.isArray(value.shares) || value.shares.length > 256) throw new Error(unreadable);
  return {
    supported: value.supported, reason: typeof value.reason === 'string' ? value.reason : '',
    limit: typeof value.limit === 'number' && value.limit > 0 ? value.limit : 32,
    shares: value.shares.map(parseShare),
  };
}
/** The address to hand out: this browser's own application root plus the link path. */
export function shareUrl(link: ShareLink, root = `${location.origin}${channelBase()}`): string {
  return `${root}${link.path}`;
}
export async function listShares(signal?: AbortSignal): Promise<ShareList> {
  return parseShareList(await request('/api/shares', undefined, signal));
}
export async function createShare(terminal: string, title: string, live: boolean, signal?: AbortSignal): Promise<ShareLink> {
  const result = await request('/api/shares', { terminal, title: title.slice(0, 120), live }, signal);
  if (!record(result)) throw new Error(unreadable);
  return parseShare(result.share);
}
/** Without an id, stops every link of this computer. */
export async function revokeShares(id?: string, signal?: AbortSignal): Promise<void> {
  const result = await request('/api/shares/revoke', id === undefined ? {} : { id }, signal);
  if (!record(result) || typeof result.revoked !== 'number') throw new Error('The link may still work. Reopen sharing to check.');
}
/** An older server answers 404, an older connector 400: the route does not exist there. */
export function shareUnsupported(error: unknown): boolean {
  return error instanceof ApiError && [400, 404, 405, 501].includes(error.status);
}
export function describeShare(link: ShareLink, locale?: string): string {
  return `${link.live ? 'Live' : 'Snapshot'} · ${new Date(link.created * 1000).toLocaleString(locale, { dateStyle: 'medium', timeStyle: 'short' })}`;
}
