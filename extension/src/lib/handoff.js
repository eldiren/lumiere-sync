// Hand-off to the app, and what happens when it does not work (spec UI-14).
//
// Rule for captured downloads: the browser's own download is not touched until the app has
// answered `ok`. While the app is asked (at most CAPTURE_TIMEOUT_MS) the browser keeps
// downloading. Only after `ok` is the browser download cancelled. Any other outcome (host not
// installed, no answer in time, malformed answer, `error`) leaves the browser download exactly as
// it was, so there is nothing to restart and nothing that can be lost.
import { buildDownloadMessage, parseDownloadResponse } from './messages.js';
import { NativeError, sendNative, withDeadline } from './native.js';
import { itemFileName, itemSize } from './rules.js';
import { isHlsUrl } from './urls.js';

// Long enough for the app to start and to try the link; the browser keeps downloading meanwhile.
export const CAPTURE_TIMEOUT_MS = 4000;
export const MANUAL_TIMEOUT_MS = 10000;
/** Extra time allowed for cancelling the browser download after the app accepted. */
export const SETTLE_GRACE_MS = 1500;

/**
 * Asks the app to take one download.
 * deps: { api, userAgent, cookieHeader(url, storeId) -> Promise<string> }
 * @returns {Promise<{status:'accepted', id:(string|number)} | {status:'refused', message:string}
 *   | {status:'failed', code:string}>} Never rejects.
 */
export async function handOff(deps, request, timeoutMs) {
  const work = (async () => {
    let cookies = '';
    try {
      cookies = await deps.cookieHeader(request.url, request.storeId);
    } catch {
      cookies = '';
    }
    let message;
    try {
      message = buildDownloadMessage({ ...request, cookies, userAgent: deps.userAgent });
    } catch {
      return { status: 'failed', code: 'unsupported' };
    }
    const parsed = parseDownloadResponse(await sendNative(deps.api, message, timeoutMs));
    return parsed.status === 'invalid' ? { status: 'failed', code: 'invalid' } : parsed;
  })();
  try {
    // One deadline for the whole hand-off, cookie lookup included.
    return await withDeadline(work, timeoutMs);
  } catch (error) {
    return { status: 'failed', code: error instanceof NativeError ? error.code : 'error' };
  }
}

/**
 * Hands a browser download (a DownloadItem that matched the capture rules) to the app.
 * @returns {Promise<{outcome:'app'|'both'|'browser', reason?:string, id?:(string|number),
 *   trace:string[]}>}
 *   app: the app has it and the browser download was cancelled.
 *   both: the app has it, but the browser download had already finished or could not be cancelled.
 *   browser: the app did not take it; the browser download was never touched.
 */
export async function captureDownload(deps, item, { timeoutMs = CAPTURE_TIMEOUT_MS } = {}) {
  const { api } = deps;
  const trace = ['handoff'];
  const url = item.finalUrl || item.url;
  const result = await handOff(deps, {
    url,
    filename: itemFileName(item),
    referrer: item.referrer || null,
    pageUrl: null,
    kind: isHlsUrl(url) ? 'hls' : 'file',
    size: itemSize(item),
    mime: item.mime || null,
    storeId: item.cookieStoreId,
    captured: true,
  }, timeoutMs);

  if (result.status !== 'accepted') {
    trace.push('released');
    return { outcome: 'browser', reason: result.status === 'refused' ? 'refused' : result.code, trace };
  }

  trace.push('accepted');
  try {
    await api.downloads.cancel(item.id);
    trace.push('cancel');
  } catch {
    trace.push('cancel-failed');
  }
  let state = 'unknown';
  try {
    const found = await api.downloads.search({ id: item.id });
    state = found && found[0] ? found[0].state : 'gone';
  } catch {
    state = 'unknown';
  }
  if (state === 'interrupted') {
    // Cancelled as intended: take the dead entry out of the browser's list.
    try {
      await api.downloads.erase({ id: item.id });
      trace.push('erase');
    } catch {
      trace.push('erase-failed');
    }
  }
  if (state === 'interrupted' || state === 'gone') return { outcome: 'app', id: result.id, trace };
  // Finished before the cancel arrived, or the cancel failed: the file exists twice, never zero times.
  trace.push('kept');
  return { outcome: 'both', id: result.id, trace };
}

/**
 * Runs `run()` and calls `settle()` exactly once: when it finishes, when it throws, or after
 * `hardLimitMs` at the latest. Chrome holds the download's file-name step until `settle` runs.
 */
export function settleOnce(run, settle, hardLimitMs) {
  let done = false;
  const finish = () => {
    if (done) return;
    done = true;
    clearTimeout(timer);
    try {
      settle();
    } catch {
      // The download may be gone already.
    }
  };
  const timer = setTimeout(finish, hardLimitMs);
  let promise;
  try {
    promise = Promise.resolve(run());
  } catch (error) {
    promise = Promise.reject(error);
  }
  return promise.then(
    (value) => { finish(); return value; },
    () => { finish(); return undefined; },
  );
}

/**
 * A download the user asked for (context menu or popup). If the app cannot be reached the
 * browser downloads the file itself: through the downloads API if the user granted it, otherwise
 * by opening the address in a new tab.
 * @returns {Promise<{outcome:'app'|'refused'|'browser'|'tab'|'failed', id?:(string|number),
 *   message?:string, code?:string}>}
 */
export async function manualDownload(deps, request, { timeoutMs = MANUAL_TIMEOUT_MS, allowTab = true } = {}) {
  const { api } = deps;
  const result = await handOff(deps, request, timeoutMs);
  if (result.status === 'accepted') return { outcome: 'app', id: result.id };
  // The app is running and said no (for example a DRM stream): report its reason.
  if (result.status === 'refused') return { outcome: 'refused', message: result.message };
  // A browser cannot save a playlist as a video, so there is no fallback for HLS.
  if (request.kind === 'hls' || result.code === 'unsupported') return { outcome: 'failed', code: result.code };

  if (api.downloads && api.downloads.download) {
    try {
      // Started by this extension, so the capture rules skip it (DownloadItem.byExtensionId).
      await api.downloads.download({ url: request.url });
      return { outcome: 'browser', code: result.code };
    } catch {
      // Fall through to opening a tab.
    }
  }
  // Opening a tab is the last resort for a single address; never a burst of tabs for a selection.
  if (!allowTab) return { outcome: 'failed', code: result.code };
  try {
    await api.tabs.create({ url: request.url });
    return { outcome: 'tab', code: result.code };
  } catch {
    return { outcome: 'failed', code: result.code };
  }
}
