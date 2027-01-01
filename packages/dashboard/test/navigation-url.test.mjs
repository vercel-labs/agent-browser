import test from "node:test";
import assert from "node:assert/strict";
import { normalizeUrl } from "../src/lib/navigation-url.ts";

test("the address bar keeps every URL scheme that the open command keeps", () => {
  for (const url of [
    "http://localhost:3000/a?b=c",
    "HTTPS://example.com",
    "about:blank",
    "file:///tmp/page.html",
    "data:text/html,<p>hi</p>",
    "chrome://version",
    "edge://version",
    "chrome-extension://abcdef/popup.html",
  ]) {
    assert.equal(normalizeUrl(` ${url} `), url);
  }
});

test("the address bar opens a bare host over https", () => {
  assert.equal(normalizeUrl(" example.com/path "), "https://example.com/path");
  assert.equal(normalizeUrl("localhost:3000"), "https://localhost:3000");
});
