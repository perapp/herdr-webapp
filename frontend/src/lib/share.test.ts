import { describe, expect, it } from 'vitest';
import { ApiError } from './api';
import { describeShare, parseShare, parseShareList, shareUnsupported, shareUrl } from './share';

const token = 'A'.repeat(32), machine = 'm'.repeat(43);
const link = (path: string) => ({ id: 'abc_DEF-1', path, terminal: 't1', title: 'build', live: true, created: 1_700_000_000 });

describe('shared pane links', () => {
  it('accepts local and relay link paths and builds the address from this app root', () => {
    expect(shareUrl(parseShare(link(`share/${token}`)), 'http://192.168.1.5:8001/')).toBe(`http://192.168.1.5:8001/share/${token}`);
    expect(shareUrl(parseShare(link(`share/${machine}/${token}`)), 'https://relay.example/main/')).toBe(`https://relay.example/main/share/${machine}/${token}`);
  });
  it('rejects paths that could leave the share route or point elsewhere', () => {
    for (const path of [`/share/${token}`, `share/../${token}`, `https://evil.example/${token}`, `share/${token}?x=1`, `share/${token.slice(1)}`, `share/${machine}/${machine}/${token}`, '']) {
      expect(() => parseShare(link(path)), path).toThrow(/unreadable/);
    }
    expect(() => parseShare({ ...link(`share/${token}`), live: 'yes' })).toThrow();
    expect(() => parseShare({ ...link(`share/${token}`), id: '<b>' })).toThrow();
  });
  it('reads a list, including why links cannot be opened right now', () => {
    const list = parseShareList({ supported: false, reason: 'Update the relay', limit: 32, shares: [link(`share/${token}`)] });
    expect(list).toMatchObject({ supported: false, reason: 'Update the relay', limit: 32 });
    expect(list.shares).toHaveLength(1);
    expect(parseShareList({ supported: true, reason: null, shares: [] })).toEqual({ supported: true, reason: '', limit: 32, shares: [] });
    expect(() => parseShareList({ supported: true })).toThrow(/unreadable/);
  });
  it('recognises servers and connectors that predate sharing', () => {
    expect(shareUnsupported(new ApiError('Not found', 404))).toBe(true);
    expect(shareUnsupported(new ApiError('Invalid or unavailable peer request', 400))).toBe(true);
    expect(shareUnsupported(new ApiError('Too many shared links', 409))).toBe(false);
    expect(shareUnsupported(new Error('offline'))).toBe(false);
  });
  it('labels a link by kind and creation time', () => {
    expect(describeShare(parseShare(link(`share/${token}`)), 'en-GB')).toMatch(/^Live · .*2023/);
    expect(describeShare({ ...parseShare(link(`share/${token}`)), live: false }, 'en-GB')).toMatch(/^Snapshot · /);
  });
});
