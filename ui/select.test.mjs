// Run after `npm run build:ui`.
import assert from "node:assert/strict";
import test from "node:test";
import { pick } from "./dist/select.js";

const order = ["a", "b", "c", "d"];
const after = (selected, anchor, target, shift, toggle) =>
  [...pick(order, new Set(selected), anchor, target, shift, toggle).selected].sort().join("");

test("click, toggle and range selection", () => {
  assert.equal(after("ab", "a", "c", false, false), "c");
  assert.equal(after("a", "a", "c", false, true), "ac");
  assert.equal(after("ac", "a", "c", false, true), "a");
  assert.equal(after("b", "b", "d", true, false), "bcd");
  assert.equal(after("d", "d", "b", true, false), "bcd");
  // The row Shift extended from was deleted.
  assert.equal(after("", "gone", "c", true, false), "c");
});
