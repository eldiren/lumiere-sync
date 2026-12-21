// Native-messaging protocol, version 1. Must stay in step with ../../PROTOCOL.md.
import { baseName, normalizeHttpUrl } from './urls.js';

export const HOST_NAME = 'com.lumiere_sync.host';
export const PROTOCOL_VERSION = 1;
export const KINDS = ['file', 'hls'];

export function buildPing() {
  return { type: 'ping' };
}

export function buildConfigRequest() {
  return { type: 'config' };
}

/** A bare file name without path parts or control characters, or null. The app checks it again. */
export function cleanFileName(name) {
  if (typeof name !== 'string') return null;
  const base = baseName(name).replace(/[\u0000-\u001f\u007f]/g, '').trim();
  if (!base || base === '.' || base === '..') return null;
  return base.slice(0, 255);
}

function cleanMime(mime) {
  if (typeof mime !== 'string') return null;
  const value = mime.split(';')[0].trim().toLowerCase();
  return /^[a-z0-9!#$&^_.+-]+\/[a-z0-9!#$&^_.+-]+$/.test(value) ? value : null;
}

function cleanHeaders(headers) {
  if (!Array.isArray(headers)) return [];
  const out = [];
  for (const pair of headers) {
    if (!Array.isArray(pair) || pair.length !== 2) continue;
    const [name, value] = pair;
    if (typeof name !== 'string' || typeof value !== 'string') continue;
    if (!/^[A-Za-z0-9!#$%&'*+.^_`|~-]+$/.test(name) || /[\r\n\u0000]/.test(value)) continue;
    // These travel in their own fields.
    if (['cookie', 'referer', 'user-agent', 'host'].includes(name.toLowerCase())) continue;
    out.push([name, value]);
  }
  return out;
}

/** Builds a `download` request. Throws if the URL is not http(s). */
export function buildDownloadMessage(input) {
  const url = normalizeHttpUrl(input.url);
  if (!url) throw new Error('Only http and https URLs can be handed to the app.');
  const size = typeof input.size === 'number' && Number.isFinite(input.size) && input.size > 0
    ? Math.floor(input.size) : null;
  const message = {
    type: 'download',
    url,
    filename: cleanFileName(input.filename),
    referrer: normalizeHttpUrl(input.referrer),
    userAgent: typeof input.userAgent === 'string' ? input.userAgent : '',
    pageUrl: normalizeHttpUrl(input.pageUrl),
    cookies: typeof input.cookies === 'string' ? input.cookies : '',
    kind: KINDS.includes(input.kind) ? input.kind : 'file',
    size,
    mime: cleanMime(input.mime),
  };
  // The app then tries the link before it answers `ok`.
  if (input.captured === true) message.captured = true;
  const headers = cleanHeaders(input.headers);
  if (headers.length) message.headers = headers;
  return message;
}

const isObject = (value) => value !== null && typeof value === 'object' && !Array.isArray(value);

/** @returns {{ok: true, version: string, protocol: number, compatible: boolean} | {ok: false}} */
export function parsePong(response) {
  if (!isObject(response) || response.type !== 'pong') return { ok: false };
  if (typeof response.version !== 'string' || typeof response.protocol !== 'number') return { ok: false };
  return {
    ok: true,
    version: response.version.slice(0, 64),
    protocol: response.protocol,
    compatible: response.protocol === PROTOCOL_VERSION,
  };
}

/**
 * @returns {{status: 'accepted', id: string|number} | {status: 'refused', message: string}
 *   | {status: 'invalid'}}
 */
export function parseDownloadResponse(response) {
  if (!isObject(response)) return { status: 'invalid' };
  if (response.type === 'ok' && (typeof response.id === 'string' || typeof response.id === 'number')) {
    return { status: 'accepted', id: response.id };
  }
  if (response.type === 'error') {
    const message = typeof response.message === 'string' ? response.message.slice(0, 500) : '';
    return { status: 'refused', message };
  }
  return { status: 'invalid' };
}

/** Returns the `capture` object of a `config` answer, or null if the answer is malformed. */
export function parseConfigResponse(response) {
  if (!isObject(response) || response.type !== 'config' || !isObject(response.capture)) return null;
  return { capture: response.capture };
}
