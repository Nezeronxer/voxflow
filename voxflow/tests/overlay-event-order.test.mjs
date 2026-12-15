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

test("idle-before-final keeps the exact inserted text visible and latches the generation", () => {
  const exactInsertedText = "  Точный финал.\nВторая строка  ";
  const resolved = previewState.resolveOverlayPreviewEvent("idle", 41, -1, {
    text: exactInsertedText,
    committed: "другой черновик",
    volatile: "",
    final: true,
    seq: 41,
  });

  assert.equal(resolved.currentSeq, 41);
  assert.equal(resolved.finalSeq, 41);
  assert.equal(resolved.preview.text, exactInsertedText);
  assert.equal(resolved.preview.committedLen, Array.from(exactInsertedText).length);
  assert.equal(resolved.preview.holdFinal, true);
  assert.equal(previewState.previewPillMode("idle", true, true), "stream");
  assert.equal(previewState.previewPillMode("transcribing", true, false), "stream");
  assert.equal(previewState.previewPillMode("transcribing", false, false), "trans");
  assert.equal(previewState.shouldResetFinalPreviewAfterHold("idle"), true);
});

test("a detached live partial cannot replace the final text for the same seq", () => {
  const lateDraft = previewState.resolveOverlayPreviewEvent("idle", 41, 41, {
    text: "устаревший черновик",
    committed: "устаревший черновик",
    volatile: "",
    seq: 41,
  });

  assert.equal(lateDraft.currentSeq, 41);
  assert.equal(lateDraft.finalSeq, 41);
  assert.equal(lateDraft.preview, null);
});

test("a detached settled preview cannot replace the final text for the same seq", () => {
  const lateSettled = previewState.resolveOverlayPreviewEvent("transcribing", 41, 41, {
    text: "устаревший settled-черновик",
    committed: "устаревший settled-черновик",
    volatile: "",
    settled: true,
    seq: 41,
  });

  assert.equal(lateSettled.currentSeq, 41);
  assert.equal(lateSettled.finalSeq, 41);
  assert.equal(lateSettled.preview, null);
});

test("after Stop a detached silence preview cannot overwrite the prepared insertion", () => {
  const prepared = previewState.resolveOverlayPreviewEvent("transcribing", 43, -1, {
    text: "Исправленный итог.", settled: true, prepared: true, seq: 43,
  });
  assert.equal(prepared.preview.text, "Исправленный итог.");
  const late = previewState.resolveOverlayPreviewEvent("transcribing", 43, -1, {
    text: "старый текст до обработки", settled: true, seq: 43,
  });
  assert.equal(late.preview, null);
});

test("stale final and idle settled previews remain rejected", () => {
  const staleFinal = previewState.resolveOverlayPreviewEvent("idle", 42, 42, {
    text: "старый финал",
    final: true,
    seq: 41,
  });
  const idleSettled = previewState.resolveOverlayPreviewEvent("idle", 42, 42, {
    text: "не финал",
    settled: true,
    seq: 42,
  });

  assert.equal(staleFinal.preview, null);
  assert.equal(idleSettled.preview, null);
  assert.equal(previewState.shouldResetFinalPreviewAfterHold("recording"), false);
});

test("word stream keeps the stable prefix and re-animates only the rewritten tail", () => {
  const before = previewState.wordTokens("добавь авто");
  const after = previewState.wordTokens("добавь автоматические тесты");
  assert.deepEqual(after, ["добавь ", "автоматические ", "тесты"]);
  // «авто» переписано в «автоматические» — анимируется с него, «добавь» стоит.
  assert.equal(previewState.sharedWordPrefix(before, after), 1);
  // Появившийся хвостовой пробел не считается правкой слова.
  const grown = previewState.wordTokens("добавь автоматические тесты для");
  assert.equal(previewState.sharedWordPrefix(after, grown), 3);
  assert.equal(previewState.sharedWordPrefix(grown, []), 0);
  assert.deepEqual(previewState.wordTokens("  "), []);
});

test("meta label shows recognizer and AI model, warns when missing", () => {
  const label = (model, ai) =>
    previewState.overlayMetaLabel(model, ai)?.map((p) => (p.warn ? `!${p.text}` : p.text)).join(" · ") ?? null;
  assert.equal(label("GigaAM", { kind: "local", name: "gemma4:e2b" }), "GigaAM · ИИ gemma4:e2b");
  assert.equal(label("Облако", { kind: "off", name: null }), "Облако · ИИ выкл.");
  assert.equal(label("GigaAM", { kind: "missing", name: null }), "GigaAM · !ИИ не найдена");
  assert.equal(label("Parakeet", { kind: "cloud" }), "Parakeet · ИИ облако");
  assert.equal(label(null, { kind: "local", name: "" }), "!Нет модели · ИИ локально");
  assert.equal(label("  ", undefined), "!Нет модели");
  // Старый бэкенд без полей - метки нет.
  assert.equal(label(undefined, undefined), null);
  assert.equal(label(undefined, { kind: "unknown" }), null);
});

test("changed words reveal in a short bounded wave without delaying long text", () => {
  assert.equal(previewState.wordRevealDelay(0, 0), 0);
  assert.equal(previewState.wordRevealDelay(4, 3), 18);
  assert.equal(previewState.wordRevealDelay(100, 0), 120);
  assert.equal(previewState.wordRevealDelay(100, 100), 0);
});

test("recording preview never starts background AI rewriting", async () => {
  const engine = await readFile(new URL("../src-tauri/src/engine.rs", import.meta.url), "utf8");
  assert.doesNotMatch(engine, /voxflow-preview-ai|struct LivePreview/);
});

test("the approved final stays readable after insertion", () => {
  assert.equal(previewState.finalPreviewHoldMs("Да."), 6000);
  assert.equal(previewState.finalPreviewHoldMs("а".repeat(160)), 10000);
  assert.equal(previewState.finalPreviewHoldMs("а".repeat(2000)), 20000);
});

test("капсула не показывает черновики, даже с локальной обработкой", () => {
  const show = (payload) => previewState.resolveOverlayPreviewEvent("recording", 12, -1, payload);
  const raw = { seq: 12, committed: "ну", volatile: "гит хаб", text: "ну гит хаб" };
  for (const event of [raw, { ...raw, processed: false }, { ...raw, settled: true },
    { ...raw, processed: true, text: "" }, { ...raw, processed: true, text: undefined }]) {
    assert.equal(show(event).preview, null);
  }
  assert.equal(show({ ...raw, seq: 13 }).currentSeq, 12);
  assert.equal(show({ ...raw, processed: true, text: "GitHub, привет!" }).preview, null);
  assert.equal(previewState.resolveOverlayPreviewEvent("idle", 12, -1,
    { ...raw, processed: true }).preview, null);
});

test("no reconstructed fragments or stale approval after insertion", () => {
  const resolve = previewState.resolveOverlayPreviewEvent;
  assert.equal(resolve("transcribing", 8, -1, { seq: 8, prepared: true, committed: "draft" }).preview, null);
  assert.equal(resolve("transcribing", 8, 8, { seq: 8, prepared: true, text: "again" }).preview, null);
  assert.equal(resolve("transcribing", 9, -1, { seq: 8, prepared: true, text: "late" }).preview, null);
  assert.equal(resolve("transcribing", 8, -1, { seq: 8, prepared: true, text: "  Текст.\n" }).preview.text, "  Текст.\n");
});

test("whitespace commands have a readable confirmation and receipt", () => {
  for (const [text, label] of [["\n", "Новая строка"], ["\n\n", "Новый абзац"]]) {
    const resolve = previewState.resolveOverlayPreviewEvent;
    assert.equal(resolve("transcribing", 10, -1, { seq: 10, prepared: true, text }).preview.text, label);
    assert.equal(resolve("idle", 10, -1, { seq: 10, final: true, text }).preview.text, label);
  }
});
