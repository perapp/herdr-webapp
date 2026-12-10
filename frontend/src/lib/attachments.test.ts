import { afterEach, describe, expect, it, vi } from 'vitest';
import { imageReference, isImage, maxImageBytes, uploadAttachment, validateAttachment, validateImage } from './attachments';

const png = () => new File([new Uint8Array([137, 80, 78, 71])], 'screen.png', { type: 'image/png' });
afterEach(() => vi.unstubAllGlobals());
describe('image attachments', () => {
  it('bounds images and explicitly rejects unsupported phone formats', () => {
    expect(() => validateImage(png())).not.toThrow();
    expect(() => validateImage({ size: 1, type: '' })).not.toThrow();
    expect(() => validateImage({ size: maxImageBytes, type: 'image/webp' })).not.toThrow();
    expect(() => validateImage({ size: maxImageBytes + 1, type: 'image/png' })).toThrow('8 MiB');
    expect(() => validateImage({ size: 0, type: 'image/png' })).toThrow('empty');
    expect(() => validateImage({ size: 1, type: 'image/heic' })).toThrow('PNG, JPEG, GIF or WebP');
    expect(() => validateImage({ size: 1, type: 'image/svg+xml' })).toThrow();
  });
  it('formats a path reference without submitting or injecting control characters', () => {
    expect(imageReference('/private/screen.png')).toBe(' "/private/screen.png" ');
    expect(imageReference('/private/a b.png')).toBe(' "/private/a b.png" ');
    for (const path of [null, '', 'x\r', 'x\n', 'x\x1b[31m', 'x\x7f', 'x'.repeat(4097)]) {
      expect(() => imageReference(path)).toThrow('invalid image path');
    }
  });
  it('uploads raw bytes to the exact selected remote terminal, never an arbitrary path', async () => {
    const fetch = vi.fn().mockResolvedValue(new Response(JSON.stringify({ path: '/remote/image.png' })));
    vi.stubGlobal('fetch', fetch);
    const signal = new AbortController().signal, file = png();
    expect(await uploadAttachment('beta/t7', file, signal)).toBe('/remote/image.png');
    const [url, options] = fetch.mock.calls[0];
    expect(new URL(url, 'http://app/').searchParams.get('terminal')).toBe('beta/t7');
    expect(options).toMatchObject({ method: 'POST', credentials: 'same-origin', body: file, signal, redirect: 'error', cache: 'no-store' });
    expect(options.headers).toEqual({ 'Content-Type': 'application/octet-stream' });
  });
  it('attaches any other file under its own name, and an image without one', async () => {
    const fetch = vi.fn().mockImplementation(async () => new Response(JSON.stringify({ path: '/remote/notes.txt' })));
    vi.stubGlobal('fetch', fetch);
    const signal = new AbortController().signal;
    const sent = () => new URL(fetch.mock.calls.at(-1)![0], 'http://app/').searchParams;
    const text = new File(['hello'], 'Meeting notes\n(final).txt', { type: 'text/plain' });
    expect(await uploadAttachment('t7', text, signal)).toBe('/remote/notes.txt');
    expect(sent().get('name')).toBe('Meeting notes(final).txt');
    expect(fetch.mock.calls.at(-1)![1]).toMatchObject({ method: 'POST', body: text, headers: { 'Content-Type': 'application/octet-stream' } });
    // No MIME type at all, a format the server does not sniff, and an overlong name.
    await uploadAttachment('t7', new File(['x'], 'Makefile'), signal);
    expect(sent().get('name')).toBe('Makefile');
    await uploadAttachment('t7', new File(['x'], 'photo.heic', { type: 'image/heic' }), signal);
    expect(sent().get('name')).toBe('photo.heic');
    await uploadAttachment('t7', new File(['x'], `${'n'.repeat(300)}.csv`, { type: 'text/csv' }), signal);
    expect(sent().get('name')).toHaveLength(80);
    await uploadAttachment('t7', new File(['x'], '\n', { type: 'text/plain' }), signal);
    expect(sent().get('name')).toBe('file');
    // Images stay unnamed: a computer that predates other files still takes them.
    await uploadAttachment('t7', png(), signal);
    expect(sent().has('name')).toBe(false);
    await uploadAttachment('t7', new File(['x'], 'IMG_0001.JPG'), signal);
    expect(sent().has('name')).toBe(false);
    expect(isImage({ type: '', name: 'notes.txt' })).toBe(false);
    expect(isImage({ type: 'image/svg+xml', name: 'logo.png' })).toBe(false);
    expect(() => validateAttachment({ size: 0 })).toThrow('empty');
    expect(() => validateAttachment({ size: maxImageBytes + 1 })).toThrow('8 MiB');
    fetch.mockClear();
    await expect(uploadAttachment('t7', new File([], 'empty.txt'), signal)).rejects.toThrow('empty');
    expect(fetch).not.toHaveBeenCalled();
  });
  it('never starts a request for invalid images', async () => {
    const fetch = vi.fn(); vi.stubGlobal('fetch', fetch);
    await expect(uploadAttachment('t7', new File([], 'empty.png'), new AbortController().signal)).rejects.toThrow('empty');
    expect(fetch).not.toHaveBeenCalled();
  });
  it('presents backend failures without retrying or claiming an upload succeeded', async () => {
    const fetch = vi.fn().mockResolvedValue(new Response(JSON.stringify({ error: { message: 'Remote machine unavailable; upload may exist.' } }), { status: 502 }));
    vi.stubGlobal('fetch', fetch);
    await expect(uploadAttachment('beta/t7', png(), new AbortController().signal)).rejects.toThrow('upload may exist');
    expect(fetch).toHaveBeenCalledTimes(1);
  });
  it('rejects bad server paths and unreadable upload responses', async () => {
    const fetch = vi.fn().mockResolvedValueOnce(new Response(JSON.stringify({ path: 'bad\rpath' }))).mockResolvedValueOnce(new Response('<html>proxy error</html>', { status: 502 }));
    vi.stubGlobal('fetch', fetch);
    await expect(uploadAttachment('t7', png(), new AbortController().signal)).rejects.toThrow('invalid image path');
    await expect(uploadAttachment('t7', png(), new AbortController().signal)).rejects.toThrow('unreadable upload response');
  });
});
