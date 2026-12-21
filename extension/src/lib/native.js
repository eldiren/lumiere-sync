// The only channel to the app: one native message out, one answer back. No sockets, no HTTP.
import { HOST_NAME } from './messages.js';

export class NativeError extends Error {
  /** @param {'timeout'|'unreachable'} code */
  constructor(code, message) {
    super(message || code);
    this.name = 'NativeError';
    this.code = code;
  }
}

/** Rejects with NativeError('timeout') if `promise` has not settled after `ms`. */
export function withDeadline(promise, ms) {
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new NativeError('timeout')), ms);
    Promise.resolve(promise).then(
      (value) => { clearTimeout(timer); resolve(value); },
      (error) => { clearTimeout(timer); reject(error); },
    );
  });
}

/**
 * Sends one message to the native host. Rejects with NativeError: `unreachable` when the host is
 * not installed, refuses this extension or exits without an answer; `timeout` after `timeoutMs`.
 */
export function sendNative(api, message, timeoutMs) {
  let call;
  try {
    call = Promise.resolve(api.runtime.sendNativeMessage(HOST_NAME, message));
  } catch (error) {
    call = Promise.reject(error);
  }
  const wrapped = call.catch((error) => {
    if (error instanceof NativeError) throw error;
    throw new NativeError('unreachable', error && error.message ? String(error.message) : '');
  });
  return withDeadline(wrapped, timeoutMs);
}
