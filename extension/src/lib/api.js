// Firefox exposes `browser`, Chrome and Edge `chrome`. Both return promises in Manifest V3.
export const api = globalThis.browser ?? globalThis.chrome;
