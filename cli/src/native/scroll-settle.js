async function (capMs, quietMs) {
  try {
    const key = Symbol.for('agent-browser.scroll-settle');
    const active = globalThis[key] || (globalThis[key] = (() => {
      const map = new Map();
      const opts = { capture: true, passive: true };
      addEventListener('scroll', (e) => map.set(e.target, { last: performance.now(), ended: false }), opts);
      addEventListener('scrollend', (e) => { const s = map.get(e.target); if (s) s.ended = true; }, opts);
      return map;
    })());
    const hidden = () => document.visibilityState === 'hidden';
    const tick = () => new Promise((resolve) => {
      const finish = (rendered) => {
        clearTimeout(timer);
        cancelAnimationFrame(frame);
        document.removeEventListener('visibilitychange', wake);
        resolve(rendered);
      };
      const wake = () => finish(false);
      const timer = setTimeout(wake, 50);
      const frame = requestAnimationFrame(() => finish(true));
      document.addEventListener('visibilitychange', wake, { once: true });
    });
    const position = (t) => {
      if (t === document || t.nodeType === 9) {
        const el = document.scrollingElement || document.documentElement;
        return el ? el.scrollLeft + ',' + el.scrollTop : window.scrollX + ',' + window.scrollY;
      }
      return t.scrollLeft + ',' + t.scrollTop;
    };
    const start = performance.now();
    for (const [t, s] of active) {
      if (s.ended || start - s.last >= quietMs) active.delete(t);
    }
    let previous = null;
    let still = 0;
    let frames = 0;
    for (;;) {
      if (hidden()) return 'hidden';
      const rendered = await tick();
      if (hidden()) return 'hidden';
      const now = performance.now();
      if (rendered) {
        frames++;
        for (const t of active.keys()) {
          if (t !== document && t.isConnected === false) active.delete(t);
        }
        const observed = frames >= 2 && now - start >= 32;
        if (observed && active.size === 0) return 'idle';
        const current = [...active.keys()].map(position).join(';');
        still = current === previous ? still + 1 : 0;
        previous = current;
        const quiet = [...active.values()].every((s) => s.ended || now - s.last >= quietMs);
        if (observed && still >= 2 && quiet) {
          active.clear();
          return 'settled';
        }
      }
      if (now - start >= capMs) return 'moving';
    }
  } catch (_) {
    return 'idle';
  }
}
