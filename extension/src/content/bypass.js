// Registered only after the user allowed the bypass key, and only on sites the user granted.
// It reports which modifier keys were held during a click or Enter press: four booleans, nothing
// about the page, the link or the key otherwise pressed.
(() => {
  const api = globalThis.browser ?? globalThis.chrome;
  let last = 0;
  const report = (event) => {
    if (!event.isTrusted) return;
    if (!(event.altKey || event.ctrlKey || event.shiftKey || event.metaKey)) return;
    if (event.type === 'keydown' && event.key !== 'Enter') return;
    const now = Date.now();
    if (now - last < 250) return; // mousedown and click of one gesture
    last = now;
    try {
      const sent = api.runtime.sendMessage({
        type: 'modifier-click',
        alt: event.altKey,
        ctrl: event.ctrlKey,
        shift: event.shiftKey,
        meta: event.metaKey,
      });
      if (sent && sent.catch) sent.catch(() => {});
    } catch {
      // The extension was reloaded or removed.
    }
  };
  for (const type of ['mousedown', 'click', 'auxclick', 'keydown']) {
    window.addEventListener(type, report, { capture: true, passive: true });
  }
})();
