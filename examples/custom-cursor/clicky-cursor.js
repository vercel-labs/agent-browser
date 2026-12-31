(() => {
  if (window.__abCursor) return;
  window.__abCursor = true;

  // --- config: edit these, or set window.__AB_CURSOR_* before the script loads ---
  // Flip ENABLED to false to turn this overlay off and fall back to agent-browser's
  // built-in --cursor pointer instead.
  const ENABLED = window.__AB_CURSOR_ENABLED !== undefined ? window.__AB_CURSOR_ENABLED : true;
  if (!ENABLED) return;

  // Palette + selection live in cursor-presets.js — load it as an init script BEFORE this one.
  // Falls back to a built-in blue if that file isn't loaded.
  const PRESETS = window.__AB_CURSOR_PRESETS || { blue: '#2b7fff' };
  const pick = (window.__AB_CURSOR_COLOR || 'blue').toLowerCase();
  const COLOR = PRESETS[pick] || (/^#[0-9a-f]{6}$/.test(pick) ? pick : (PRESETS.blue || '#2b7fff'));
  const FILL = COLOR.replace('#', '%23'); // URL-encoded for the SVG data URI

  let cursorEl, rafId;
  let tx = (window.innerWidth || 1280) / 2;
  let ty = (window.innerHeight || 720) / 2;
  let cx = tx, cy = ty;

  // Cursor is a plain div with an SVG background-image — no innerHTML,
  // so it works under Trusted Types CSP (YouTube, etc.).
  const SVG =
    "data:image/svg+xml;utf8," +
    "<svg xmlns='http://www.w3.org/2000/svg' width='38' height='38' viewBox='0 0 24 24'>" +
    "<path d='M5 2.5 L5 19.5 L9.6 14.9 L12.7 21.3 L15.3 20.1 L12.2 13.8 L18.8 13.8 Z' " +
    "fill='" + FILL + "' stroke='%23ffffff' stroke-width='1.4' stroke-linejoin='round'/></svg>";

  function makeCursor() {
    const d = document.createElement('div');
    d.id = '__ab_cursor';
    return d;
  }

  function ensure() {
    if (!cursorEl || !cursorEl.isConnected) {
      cursorEl = makeCursor();
      (document.body || document.documentElement).appendChild(cursorEl);
    }
  }

  function addStyle() {
    if (document.getElementById('__ab_cursor_style')) return;
    const style = document.createElement('style');
    style.id = '__ab_cursor_style';
    style.textContent =
      "#__ab_cursor{position:fixed;left:0;top:0;width:38px;height:38px;z-index:2147483647;" +
      "pointer-events:none;background:url(\"" + SVG + "\") no-repeat center/contain;" +
      "transform:translate(-4px,-2px) scale(1);transition:transform .09s ease;" +
      "filter:drop-shadow(0 3px 5px rgba(0,0,0,.5));}" +
      "#__ab_cursor.__press{transform:translate(-4px,-2px) scale(.78);}" +
      ".__ab_ripple{position:fixed;z-index:2147483646;pointer-events:none;border-radius:50%;" +
      "border:3px solid " + COLOR + ";background:" + COLOR + "20;" +
      "transform:translate(-50%,-50%);animation:__abrip .6s ease-out forwards;}" +
      "@keyframes __abrip{from{width:14px;height:14px;opacity:.9}" +
      "to{width:84px;height:84px;opacity:0}}";
    (document.head || document.documentElement).appendChild(style);
  }

  function loop() {
    cx += (tx - cx) * 0.22;
    cy += (ty - cy) * 0.22;
    if (cursorEl) { cursorEl.style.left = cx + 'px'; cursorEl.style.top = cy + 'px'; }
    rafId = requestAnimationFrame(loop);
  }

  function ripple(x, y) {
    const r = document.createElement('div');
    r.className = '__ab_ripple';
    r.style.left = x + 'px';
    r.style.top = y + 'px';
    (document.body || document.documentElement).appendChild(r);
    setTimeout(() => r.remove(), 650);
  }

  function start() {
    addStyle();
    ensure();
    cancelAnimationFrame(rafId);
    loop();
  }

  document.addEventListener('mousemove', (e) => { tx = e.clientX; ty = e.clientY; ensure(); }, true);
  document.addEventListener('mousedown', (e) => {
    tx = e.clientX; ty = e.clientY; ensure();
    if (cursorEl) cursorEl.classList.add('__press');
    ripple(e.clientX, e.clientY);
  }, true);
  document.addEventListener('mouseup', () => { if (cursorEl) cursorEl.classList.remove('__press'); }, true);

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', start);
  } else {
    start();
  }
})();
