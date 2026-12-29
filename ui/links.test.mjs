// Run after `npm run build:ui`.
import assert from "node:assert/strict";
import test from "node:test";
import { linksIn } from "./dist/links.js";

test("finds links among other text", () => {
  const text = 'See <https://a.example/x.zip>,\nnot ftp://b.example or words\r\n"http://c.example/y"; https:// https://a.example/x.zip';
  assert.deepEqual(linksIn(text), ["https://a.example/x.zip", "http://c.example/y"]);
});

test("keeps a bracket that belongs to the link", () => {
  assert.deepEqual(linksIn("https://a.example/f_(1).zip"), ["https://a.example/f_(1).zip"]);
  assert.deepEqual(linksIn("(https://a.example/A_(b)"), ["https://a.example/A_(b)"]);
});

test("copes with punctuation and Markdown around links", () => {
  assert.deepEqual(linksIn("See https://a.example/x.zip."), ["https://a.example/x.zip"]);
  assert.deepEqual(linksIn("[file](https://a.example/x.zip), [https://a.example/y]"), ["https://a.example/x.zip", "https://a.example/y"]);
  assert.deepEqual(linksIn("https://a.example/x,https://a.example/y"), ["https://a.example/x", "https://a.example/y"]);
  assert.deepEqual(linksIn("https://a.example/x HTTPS://A.example/x"), ["HTTPS://A.example/x"]);
});
