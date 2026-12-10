import { ApiError } from './api';
import { transportRequest } from './transport';
import { record } from './schema';

export const maxImageBytes = 8 * 1024 * 1024;
export function validateImage(file: Pick<File, 'size' | 'type'>): void {
  if (!file.size) throw new Error('This image is empty. Choose another image.');
  if (file.size > maxImageBytes) throw new Error('Choose an image no larger than 8 MiB.');
  // Some phone pickers omit MIME; the server checks the actual file format.
  if (file.type && !['image/png', 'image/jpeg', 'image/gif', 'image/webp'].includes(file.type)) {
    throw new Error('Choose a PNG, JPEG, GIF or WebP image.');
  }
}
const imageTypes = ['image/png', 'image/jpeg', 'image/gif', 'image/webp'];
/** One of the formats the server recognizes and names by its content. Some
 * phone pickers omit the MIME type, so the extension counts too. */
export function isImage(file: Pick<File, 'type' | 'name'>): boolean {
  return file.type ? imageTypes.includes(file.type) : /\.(png|jpe?g|gif|webp)$/i.test(file.name);
}
export function validateAttachment(file: Pick<File, 'size'>): void {
  if (!file.size) throw new Error('This file is empty. Choose another file.');
  if (file.size > maxImageBytes) throw new Error('Choose a file no larger than 8 MiB.');
}
/** A literal path, never a newline or a command. Pi can read it with its file tool. */
export function imageReference(path: unknown): string {
  if (typeof path !== 'string' || !path || path.length > 4096 || [...path].some(c => c < ' ' || c === '\x7f')) {
    throw new Error('The server returned an invalid image path.');
  }
  return ` ${JSON.stringify(path)} `;
}
/** Stages any file beside the terminal and returns its path there. An image is
 * sent unnamed and checked by the server, exactly as before other files could
 * be attached, so it also works with a computer that is not updated yet. Any
 * other file carries its name, whose extension tells a program how to read it. */
export async function uploadAttachment(address: string, file: File, signal: AbortSignal): Promise<string> {
  const image = isImage(file);
  if (image) validateImage(file); else validateAttachment(file);
  const query = new URLSearchParams({ terminal: address });
  // Control characters cannot be a name; the server reduces the rest to a safe one.
  if (!image) query.set('name', [...file.name].filter(c => c >= ' ' && c !== '\x7f').join('').slice(0, 80) || 'file');
  const response = await transportRequest(`/api/attachments?${query}`, {
    method: 'POST', credentials: 'same-origin', headers: { 'Content-Type': 'application/octet-stream' },
    body: file, signal, cache: 'no-store', redirect: 'error',
  });
  let data: unknown;
  try { data = await response.json(); }
  catch { throw new ApiError('The server returned an unreadable upload response.', response.status); }
  if (!response.ok) {
    const message = record(data) && record(data.error) && typeof data.error.message === 'string' ? data.error.message : `Upload failed (${response.status}).`;
    throw new ApiError(message, response.status);
  }
  const path = record(data) ? data.path : undefined;
  imageReference(path);
  return path as string;
}
