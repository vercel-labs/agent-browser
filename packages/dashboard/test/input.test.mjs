import test from "node:test";
import assert from "node:assert/strict";
import {
  buildMouseInputMessage,
  mouseButtonForEvent,
} from "../src/lib/input.ts";
import { buildKeyboardInputMessage } from "../src/lib/viewport-keyboard.ts";

function mouse(overrides = {}) {
  return {
    button: 0,
    buttons: 0,
    altKey: false,
    ctrlKey: false,
    metaKey: false,
    shiftKey: false,
    ...overrides,
  };
}

test("a drag keeps the held button on mouseMoved so the page selects text and drags", () => {
  const move = mouse({ buttons: 1 });
  assert.equal(mouseButtonForEvent(move, "mouseMoved"), "left");
  const message = buildMouseInputMessage(move, "mouseMoved", 40, 90);
  assert.equal(message.type, "input_mouse");
  assert.equal(message.eventType, "mouseMoved");
  assert.equal(message.x, 40);
  assert.equal(message.y, 90);
  assert.equal(message.button, "left");
  assert.equal(message.buttons, 1);
  assert.equal(message.clickCount, 0);
});

test("hovering with no button held forwards an empty button bitmask", () => {
  const message = buildMouseInputMessage(mouse(), "mouseMoved", 5, 6);
  assert.equal(message.button, "none");
  assert.equal(message.buttons, 0);
});

test("each held button maps to the matching CDP button during a move", () => {
  assert.equal(mouseButtonForEvent(mouse({ buttons: 2 }), "mouseMoved"), "right");
  assert.equal(mouseButtonForEvent(mouse({ buttons: 4 }), "mouseMoved"), "middle");
  assert.equal(mouseButtonForEvent(mouse({ buttons: 3 }), "mouseMoved"), "left");
});

test("a drag that starts on the right button reports right and stays right", () => {
  const press = buildMouseInputMessage(mouse({ button: 2, buttons: 2 }), "mousePressed", 7, 8);
  assert.equal(press.button, "right");
  assert.equal(press.buttons, 2);
  assert.equal(press.clickCount, 1);
  const move = buildMouseInputMessage(mouse({ button: 0, buttons: 2 }), "mouseMoved", 9, 10);
  assert.equal(move.button, "right");
  assert.equal(move.buttons, 2);
});

test("press and release name the button that changed and report the held mask", () => {
  const press = buildMouseInputMessage(mouse({ button: 0, buttons: 1 }), "mousePressed", 1, 2);
  assert.equal(press.button, "left");
  assert.equal(press.buttons, 1);
  assert.equal(press.clickCount, 1);

  const release = buildMouseInputMessage(mouse({ button: 0, buttons: 0 }), "mouseReleased", 1, 2);
  assert.equal(release.button, "left");
  assert.equal(release.buttons, 0);
  assert.equal(release.clickCount, 0);
});

test("a double and a triple click keep their click count so the page selects a word or a line", () => {
  for (const detail of [1, 2, 3]) {
    const press = buildMouseInputMessage(mouse({ buttons: 1, detail }), "mousePressed", 1, 2);
    assert.equal(press.clickCount, detail);
  }
});

test("mouse modifiers are forwarded as CDP modifier bits", () => {
  const message = buildMouseInputMessage(mouse({ altKey: true, shiftKey: true }), "mouseMoved", 0, 0);
  assert.equal(message.modifiers, 9);
});

test("Cmd+A in a takeover is a select-all command, not the character a", () => {
  const selectAll = buildKeyboardInputMessage(
    { key: "a", code: "KeyA", altKey: false, ctrlKey: false, metaKey: true, shiftKey: false },
    "keyDown",
  );
  assert.equal(selectAll.text, undefined);
  assert.equal(selectAll.eventType, "rawKeyDown");
  assert.deepEqual(selectAll.commands, ["selectAll"]);
  assert.equal(Number(selectAll.modifiers) & 4, 4);
});

test("Cmd+C, Cmd+V, Cmd+Z, and Cmd+Shift+Z forward editing commands with no text", () => {
  const shortcut = (key, code, shiftKey = false) =>
    buildKeyboardInputMessage(
      { key, code, altKey: false, ctrlKey: false, metaKey: true, shiftKey },
      "keyDown",
    );
  assert.deepEqual(shortcut("c", "KeyC").commands, ["copy"]);
  assert.deepEqual(shortcut("v", "KeyV").commands, ["paste"]);
  assert.deepEqual(shortcut("z", "KeyZ").commands, ["undo"]);
  assert.deepEqual(shortcut("z", "KeyZ", true).commands, ["redo"]);
  for (const [key, code] of [["c", "KeyC"], ["v", "KeyV"], ["z", "KeyZ"]]) {
    assert.equal(shortcut(key, code).text, undefined);
  }
});

test("plain typing still sends text and no editing command", () => {
  const typing = buildKeyboardInputMessage(
    { key: "a", code: "KeyA", altKey: false, ctrlKey: false, metaKey: false, shiftKey: false },
    "keyDown",
  );
  assert.equal(typing.text, "a");
  assert.equal(typing.eventType, "keyDown");
  assert.equal(typing.commands, undefined);
  assert.equal(typing.windowsVirtualKeyCode, 65);
});
