// Run after `npm run build:ui`.
import assert from "node:assert/strict";
import test from "node:test";
import { move, pick, refill, step } from "./dist/select.js";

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

test("selected rows step up or down, stopping at the ends", () => {
  const rows = ["a", "b", "c", "d"];
  assert.deepEqual(step(rows, new Set(["c", "d"]), -1), ["a", "c", "d", "b"]);
  assert.deepEqual(step(rows, new Set(["a", "c"]), -1), ["a", "c", "b", "d"]);
  assert.deepEqual(step(rows, new Set(["b", "d"]), 1), ["a", "c", "b", "d"]);
});

test("dragged rows land together before or after the one dropped on", () => {
  const rows = ["a", "b", "c", "d"];
  assert.deepEqual(move(rows, new Set(["a", "c"]), "d", true), ["b", "d", "a", "c"]);
  assert.deepEqual(move(rows, new Set(["d"]), "a", false), ["d", "a", "b", "c"]);
  assert.deepEqual(move(rows, new Set(["b"]), "b", true), rows);
});

test("reordering a filtered list leaves the hidden rows where they were", () => {
  const all = ["a", "x", "b", "y", "c"];
  const shown = ["a", "b", "c"];
  assert.deepEqual(refill(all, step(shown, new Set(["c"]), -1)), ["a", "x", "c", "y", "b"]);
  assert.deepEqual(refill(all, move(shown, new Set(["c"]), "a", false)), ["c", "x", "a", "y", "b"]);
});
