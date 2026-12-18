async function (capMs, quietMs, minTicks = 2, minMs = 32, abortIfFrames = false) {
  try {
    if (abortIfFrames && window.frames && window.frames.length > 0) return 'has_frames';
    const key = Symbol.for('agent-browser.scroll-settle');
    const alreadyInstalled = Boolean(globalThis[key]);
    const active = globalThis[key] || (globalThis[key] = (() => {
      const map = new Map();
      const opts = { capture: true, passive: true };
      addEventListener('scroll', (e) => map.set(e.target, { last: performance.now(), ended: false }), opts);
      addEventListener('scrollend', (e) => { const s = map.get(e.target); if (s) s.ended = true; }, opts);
      return map;
    })());
    const hidden = () => document.visibilityState === 'hidden';
    const tick = () => new Promise((resolve) => {
      let done = false;
      const finish = () => {
        if (done) return;
        done = true;
        clearTimeout(timer);
        document.removeEventListener('visibilitychange', finish);
        resolve();
      };
      const timer = setTimeout(finish, 50);
      document.addEventListener('visibilitychange', finish, { once: true });
      requestAnimationFrame(finish);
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
    if (hidden()) return 'hidden';
    if (alreadyInstalled && minTicks === 0 && minMs === 0 && active.size === 0) {
      return 'idle';
    }
    const initialDoc = position(document);
    let previous = null;
    let still = 0;
    for (let ticks = 1; ; ticks++) {
      if (hidden()) return 'hidden';
      await tick();
      if (hidden()) return 'hidden';
      for (const t of active.keys()) {
        if (t !== document && t.isConnected === false) active.delete(t);
      }
      const now = performance.now();
      if (ticks === 1 && active.size === 0 && position(document) !== initialDoc) {
        active.set(document, { last: now, ended: false });
      }
      const observed = ticks >= minTicks && now - start >= minMs;
      if (observed && active.size === 0) return 'idle';
      const current = [...active.keys()].map(position).join(';');
      still = current === previous ? still + 1 : 0;
      previous = current;
      const quiet = [...active.values()].every((s) => s.ended || now - s.last >= quietMs);
      if (observed && still >= 2 && quiet) {
        active.clear();
        return 'settled';
      }
      if (now - start >= capMs) return 'moving';
    }
  } catch (_) {
    return 'idle';
  }
}
