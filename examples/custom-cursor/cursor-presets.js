// Cursor overlay config — the one file you edit.
// Load it BEFORE clicky-cursor.js so these values are set first:
//   agent-browser --init-script ./cursor-presets.js --init-script ./clicky-cursor.js open <url>

// On/off switch. false = disable the custom overlay entirely and fall back to
// agent-browser's built-in --cursor pointer.
window.__AB_CURSOR_ENABLED = true;

// The cursor color: a preset name below, or any "#rrggbb" hex.
window.__AB_CURSOR_COLOR = 'blue';

// The palette. Add or edit entries freely.
window.__AB_CURSOR_PRESETS = {
  blue: '#2b7fff',
  red: '#ff3b30',
  green: '#30c05a',
  purple: '#a855f7',
  orange: '#ff9500',
  black: '#111111',
  white: '#ffffff',
};
