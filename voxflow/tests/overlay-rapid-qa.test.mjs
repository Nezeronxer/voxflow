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

test("100 sequential sessions reject stale event permutations after their final", () => {
  const staleEvents = (seq) => [
    { text: "old final", final: true, seq: seq - 1 },
    { text: "late partial", seq },
    { text: "late settled", settled: true, seq },
    { text: "old prepared", prepared: true, seq: seq - 1 },
  ];

  for (let session = 0; session < 100; session++) {
    const seq = session + 1;
    const draft = `session ${session} draft`;
    const prepared = resolve(
      "transcribing", seq, -1,
      { text: draft, prepared: true, seq },
      "", seq - 1,
    );
    assert.equal(prepared.preview?.text, draft, `prepared session ${session}`);

    const finalText = `session ${session} final`;
    const final = resolve(
      "transcribing", prepared.currentSeq, prepared.finalSeq,
      { text: finalText, final: true, seq },
      prepared.preview.text, seq,
    );
    assert.equal(final.preview?.text, finalText, `final session ${session}`);
    assert.equal(final.finalSeq, seq);

    const events = staleEvents(seq);
    // Vary the order in every session so stale-final, partial, settled, and
    // prepared events are each exercised at different points in the sequence.
    const offset = session % events.length;
    for (let i = 0; i < events.length; i++) {
      const event = events[(i + offset) % events.length];
      const rejected = resolve(
        "transcribing", final.currentSeq, final.finalSeq,
        event, final.preview.text, seq,
      );
      assert.equal(rejected.preview, null, `stale event ${i}, session ${session}`);
      assert.equal(rejected.currentSeq, final.currentSeq);
      assert.equal(rejected.finalSeq, final.finalSeq);
    }
  }
});

test("word tokens round-trip Unicode, numbers, and line breaks", () => {
  const text = "  café １２٣\n第二行 42\n🙂 fin  ";
  const tokens = previewState.wordTokens(text);
  assert.ok(tokens.length > 0);
  assert.equal(tokens.join(""), text);
  assert.deepEqual(previewState.wordTokens("  \n\t "), []);
});

test("an authoritative short final corrects a long draft", () => {
  const longDraft = "The original long draft has many words and extra detail.";
  const shortFinal = "Corrected.";
  const resolved = resolve(
    "transcribing", 700, -1,
    { text: shortFinal, final: true, seq: 700 },
    longDraft, 699,
  );

  assert.equal(resolved.preview?.text, shortFinal);
  assert.equal(resolved.preview?.isFinal, true);
  assert.equal(resolved.preview?.committedLen, Array.from(shortFinal).length);
  assert.equal(resolved.finalSeq, 700);
});
