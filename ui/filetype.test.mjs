// Run after `npm run build:ui`.
import assert from "node:assert/strict";
import test from "node:test";
import { kindOf } from "./dist/filetype.js";

const rules = ["mp3", "mkv", "exe dmg", "pdf", "gz zip", ""].map((extensions) => ({ extensions }));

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
    assert.equal(kindOf(name, rules), kind, name);
  }
});
