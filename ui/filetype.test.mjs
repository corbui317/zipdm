// Run after `npm run build:ui`.
import assert from "node:assert/strict";
import test from "node:test";
import { kindOf } from "./dist/filetype.js";

test("file type by extension", () => {
  for (const [name, kind] of [
    ["song.MP3", "music"],
    ["film.mkv", "video"],
    ["setup.exe", "program"],
    ["zipdm.dmg", "program"],
    ["report.final.pdf", "document"],
    ["backup.tar.gz", "compressed"],
    ["data.bin", "other"],
    ["zip", "other"],
    ["", "other"],
  ]) {
    assert.equal(kindOf(name), kind, name);
  }
});
