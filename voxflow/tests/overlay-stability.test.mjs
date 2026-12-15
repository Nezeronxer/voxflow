import test from "node:test";
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import * as ts from "typescript";

const source = await readFile(
  new URL("../src/overlayPreviewState.ts", import.meta.url),
  "utf8",
);
const compiled = ts.transpileModule(source, {
  compilerOptions: {
    module: ts.ModuleKind.ESNext,
    target: ts.ScriptTarget.ES2020,
  },
}).outputText;
const previewState = await import(
  `data:text/javascript;base64,${Buffer.from(compiled).toString("base64")}`
);

const resolve = previewState.resolveOverlayPreviewEvent;

test("whitespace-only recording draft without fragments is ignored", () => {
  const resolved = resolve("recording", 51, -1, {
    text: " \t\n ",
    committed: "",
    volatile: "",
    seq: 51,
  });

  assert.equal(resolved.preview, null);
});

test("a correction for the same sequence is accepted", () => {
  const resolved = resolve("recording", 52, -1, {
    processed: true,
    text: "the corrected phrase",
    committed: "the corrected phrase",
    volatile: "",
    seq: 52,
  });

  assert.equal(resolved.currentSeq, 52);
  assert.equal(resolved.preview.text, "the corrected phrase");
});

test("final text stays exact, including newlines, after a shorter live draft", () => {
  const draft = resolve("recording", 53, -1, {
    processed: true,
    text: "short draft",
    committed: "short draft",
    volatile: "",
    seq: 53,
  });
  const exactFinal = "  corrected final\nwith a second line\n";
  const final = resolve("recording", draft.currentSeq, draft.finalSeq, {
    text: exactFinal,
    committed: "corrected final",
    volatile: "with a second line",
    final: true,
    seq: 53,
  });

  assert.equal(final.preview.text, exactFinal);
});

test("an older final cannot overwrite a newer session", () => {
  const resolved = resolve("recording", 55, -1, {
    text: "stale final",
    committed: "stale final",
    volatile: "",
    final: true,
    seq: 54,
  });

  assert.equal(resolved.currentSeq, 55);
  assert.equal(resolved.preview, null);
});

test("shorter guesses cannot erase the last words or a word ending", () => {
  const full = "проверь распознавание речи";
  for (const text of ["проверь", "проверь распознавание реч", "проверь речи"]) {
    assert.equal(resolve("recording", 9, -1, {seq: 9, processed: true, text}, full).preview, null);
  }
  for (const text of ["проверь отображение речи", full + " сейчас"]) {
    assert.equal(resolve("recording", 9, -1, {seq: 9, processed: true, text}, full).preview.text, text);
  }
  assert.equal(resolve("recording", 9, -1, {seq: 10, processed: true, text: "заново"}, full).preview.text, "заново");
});

test("complete recognition precedes rewrite and cannot overwrite prepared insertion", () => {
  const text = "  Всё готово.\n\nДа.  ";
  const recognition = {seq: 7, processed: true, recognized: true, settled: true, text};
  const result = resolve("transcribing", 7, -1, recognition, "длинный черновик с лишними словами");
  assert.equal(result.preview.text, text);
  assert.equal(previewState.wordTokens(text).join(""), text);
  assert.equal(result.finalSeq, -1);
  const prepared = resolve("transcribing", 7, -1, {seq: 7, prepared: true, text: " Да. "}, text);
  assert.equal(prepared.preview.text, " Да. ");
  assert.equal(resolve("transcribing", 7, -1, recognition, " Да. ", 7).preview, null);
  assert.equal(resolve("idle", 7, -1, {seq: 7, final: true, text: " Да. "}, " Да. ", 7).preview.text, " Да. ");
  assert.equal(resolve("idle", 7, -1, {seq: 7, text: "эхо"}).preview, null);
});
