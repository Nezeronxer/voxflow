import test from "node:test";
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";

const [css, overlaySource, rustSource, capabilitySource, tauriConfigSource] = await Promise.all([
  readFile(new URL("../src/overlay.css", import.meta.url), "utf8"),
  readFile(new URL("../src/Overlay.tsx", import.meta.url), "utf8"),
  readFile(new URL("../src-tauri/src/lib.rs", import.meta.url), "utf8"),
  readFile(new URL("../src-tauri/capabilities/default.json", import.meta.url), "utf8"),
  readFile(new URL("../src-tauri/tauri.conf.json", import.meta.url), "utf8"),
]);

function finalRule(selector) {
  const escaped = selector.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  const matches = [
    ...css.matchAll(new RegExp(`(?:^|\\n)\\s*${escaped}\\s*\\{([^}]*)\\}`, "g")),
  ];
  assert.ok(matches.length > 0, `missing CSS rule for ${selector}`);
  return matches.at(-1)[1];
}

function declaration(rule, property) {
  const escaped = property.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  return new RegExp(`(?:^|;)\\s*${escaped}\\s*:\\s*([^;]+)`, "m").exec(rule)?.[1].trim();
}

function px(value) {
  assert.match(value, /^\d+(?:\.\d+)?px$/, `expected px value, got ${value}`);
  return Number.parseFloat(value);
}

function overlayBox(mode) {
  const match = new RegExp(
    `\\b${mode}:\\s*\\{\\s*w:\\s*(\\d+),\\s*h:\\s*(\\d+)\\s*\\}`,
  ).exec(overlaySource);
  assert.ok(match, `missing BOX entry for ${mode}`);
  return { w: Number(match[1]), h: Number(match[2]) };
}

test("the overlay never takes focus from the input", () => {
  const overlay = JSON.parse(tauriConfigSource).app.windows.find(w => w.label === "overlay");
  assert.equal(overlay.focus, false);
  assert.equal(overlay.focusable, false);
  assert.equal(overlay.acceptFirstMouse, true);
});

test("capsule uses VoxFlow glass and cyan level bars without the old orb", () => {
  const pill = finalRule(".aq-pill");
  assert.equal(declaration(pill, "border-radius"), "999px");
  assert.match(declaration(pill, "background"), /linear-gradient/);
  assert.equal(declaration(pill, "backdrop-filter"), "blur(20px)");
  assert.doesNotMatch(css, /aq-orb|aq-ring/);
  assert.doesNotMatch(overlaySource, /aq-orb|glowEl|Слушаю|Улучшаю текст/);
  assert.equal(declaration(finalRule(".aq-bar"), "background"), "#76ecff");
});

test("capsule stays compact and every CSS state fits its Tauri window box", () => {
  const expectedBoxes = {
    idle: { w: 266, h: 60 },
    rec: { w: 320, h: 56 },
    trans: { w: 320, h: 56 },
    stream: { w: 446, h: 218 },
    latch: { w: 306, h: 56 },
    notice: { w: 346, h: 74 },
  };
  assert.deepEqual(
    Object.fromEntries(Object.keys(expectedBoxes).map((mode) => [mode, overlayBox(mode)])),
    expectedBoxes,
  );

  const rustIdle = /const OVERLAY_IDLE_BOX:\s*\(i32, i32\)\s*=\s*\((\d+),\s*(\d+)\)/.exec(
    rustSource,
  );
  assert.ok(rustIdle, "missing Rust idle overlay box");
  assert.deepEqual(
    { w: Number(rustIdle[1]), h: Number(rustIdle[2]) },
    expectedBoxes.idle,
  );
  const tauriOverlay = JSON.parse(tauriConfigSource).app.windows.find(
    (window) => window.label === "overlay",
  );
  assert.deepEqual(
    { w: tauriOverlay?.width, h: tauriOverlay?.height },
    expectedBoxes.idle,
    "Tauri's initial overlay size must not flash the old oversized window",
  );

  const stage = finalRule(".aq-scale-stage");
  assert.equal(declaration(stage, "padding"), "8px 9px 10px");
  const stageHorizontal = 18;
  const stageVertical = 18;
  // Крайний размер каждого режима: с меткой модели для rec/trans, max-* для растущих.
  const contracts = [
    ["idle", ".aq-idle", "width", ".aq-idle", "height"],
    ["rec", ".aq-rec.aq-has-meta", "max-width", ".aq-rec", "height"],
    ["trans", ".aq-trans.aq-has-meta", "max-width", ".aq-trans", "height"],
    ["stream", ".aq-stream", "max-width", ".aq-stream", "max-height"],
    ["latch", ".aq-latch", "max-width", ".aq-latch", "height"],
    ["notice", ".aq-notice", "max-width", ".aq-notice", "max-height"],
  ];
  for (const [mode, wSelector, widthProperty, hSelector, heightProperty] of contracts) {
    const contentWidth = px(declaration(finalRule(wSelector), widthProperty));
    const contentHeight = px(declaration(finalRule(hSelector), heightProperty));
    assert.ok(contentWidth + stageHorizontal <= expectedBoxes[mode].w, `${mode} width exceeds BOX`);
    assert.ok(contentHeight + stageVertical <= expectedBoxes[mode].h, `${mode} height exceeds BOX`);
  }

  // Размеры состояний по спецификации §1-§2.
  const size = (selector) => [
    declaration(finalRule(selector), "width"),
    declaration(finalRule(selector), "height"),
  ];
  assert.deepEqual(size(".aq-idle"), ["40px", "10px"]);
  assert.equal(declaration(finalRule(".aq-idle"), "opacity"), "0.55");
  assert.deepEqual(size(".aq-rec"), ["96px", "34px"]);
  assert.deepEqual(size(".aq-trans"), ["64px", "34px"]);
  assert.equal(declaration(finalRule(".aq-stream"), "min-width"), "160px");
  assert.equal(declaration(finalRule(".aq-stream"), "max-width"), "420px");
  assert.equal(declaration(finalRule(".aq-stream"), "min-height"), "34px");
  assert.equal(declaration(finalRule(".aq-stream"), "max-height"), "196px");
  // Однострочный stream = rec по высоте: паддинги + строка 18 + рамка 2.
  const [padY] = declaration(finalRule(".aq-stream"), "padding").split(" ");
  const lineH = px(declaration(finalRule(".aq-text"), "line-height"));
  assert.equal(2 * px(padY) + lineH + 2, 34);
  assert.equal(declaration(finalRule(".aq-offline"), "pointer-events"), "auto");
});

test("idle is a tiny muted capsule and reveals the hotkey hint only on hover", () => {
  assert.equal(declaration(finalRule(".aq-tip"), "opacity"), "0");
  assert.equal(declaration(finalRule(".aq-idle:hover .aq-tip"), "opacity"), "1");
  assert.match(overlaySource, /Зажмите \{hotkeyTip\} - диктовка/);
});

test("the inserted text stays readable and word updates bypass React state", () => {
  const transcribingBranch = /else if \(v === "transcribing"\) \{([\s\S]*?)\n\s*\} else \{/.exec(
    overlaySource,
  );
  assert.ok(transcribingBranch, "missing transcribing status branch");
  assert.doesNotMatch(transcribingBranch[1], /resetTextEngine\(\)/);
  assert.doesNotMatch(overlaySource, /hideRawRef|hidesRawUntilFinal/);
  assert.equal(declaration(finalRule(".aq-text"), "max-height"), "180px");
  assert.equal(declaration(finalRule(".aq-text"), "overflow-y"), "auto");
  assert.doesNotMatch(overlaySource, /const \[shown,\s*setShown\]/);
  // Слова пишутся в DOM напрямую, совпавший префикс не пересоздаётся.
  assert.match(overlaySource, /host\.appendChild\(el\)/);
  assert.match(overlaySource, /sharedWordPrefix\(tokensRef\.current, tokens\)/);
  // D-061: вставленный итог заменяет сырое распознавание и держится после вставки.
  assert.match(overlaySource, /if \(preview\.isFinal\) \{\s*clearLatch\(\);[\s\S]*?showText\(preview\.text/);
  assert.match(overlaySource, /previewPillMode\(status, hasPreview, finalHold\)/);
  assert.match(overlaySource, /if \(!finalHoldRef\.current\) resetTextEngine\(\)/);
  assert.match(overlaySource, /el\.style\.transform = `scaleY/);
  assert.match(overlaySource, /seq\?: number/);
  assert.match(overlaySource, /p\?\.latched === true/);
  assert.match(overlaySource, /if \(seq < currentSeqRef\.current\) return;\s*newSession = seq > currentSeqRef\.current;\s*currentSeqRef\.current = seq/);
});

test("double-tap latch is the same one-line capsule with plain text", () => {
  assert.equal(declaration(finalRule(".aq-latch"), "height"), declaration(finalRule(".aq-rec"), "height"));
  assert.doesNotMatch(overlaySource, /2×|aq-latch-mark/);
  assert.match(overlaySource, /latchNotice\?\.message \|\| "Без удержания"/);
});

test("status model and ai fields drive the meta label and are optional", () => {
  assert.match(overlaySource, /model\?: string \| null/);
  assert.match(overlaySource, /ai\?: OverlayAi \| null/);
  assert.match(overlaySource, /applyModel\(typeof p === "object" && p !== null \? p\.model : undefined\)/);
  assert.match(overlaySource, /applyAi\(typeof p === "object" && p !== null \? p\.ai : undefined\)/);
  assert.match(overlaySource, /overlayMetaLabel\(model, ai\)/);
});

test("meta label is visible in rec, readable and never overlaps the bars", () => {
  // Модели видны в rec/trans; в stream метка отличает черновик от итога.
  assert.match(overlaySource, /mode === "rec" \|\| mode === "trans"\s*\? overlayMetaLabel/);
  assert.match(overlaySource, /aq-pill aq-\$\{mode\}\$\{metaLabel \|\| showOffline \? " aq-has-meta" : ""\}/);
  const meta = finalRule(".aq-meta");
  // Читаемо: 11-12 px и светлый текст (альфа не ниже 0.7) на тёмной капсуле.
  const size = px(declaration(meta, "font-size"));
  assert.ok(size >= 11 && size <= 12, `meta font-size ${size}`);
  const alpha = Number(/rgba\([^)]*,\s*([\d.]+)\)/.exec(declaration(meta, "color"))[1]);
  assert.ok(alpha >= 0.7, `meta color alpha ${alpha}`);
  assert.doesNotMatch(meta, /opacity:\s*0[;\s]|display:\s*none|visibility/);
  assert.notEqual(declaration(finalRule(".aq-warn"), "color"), undefined);
  // Не наезжает: полоски не сжимаются, метка сжимается с многоточием и
  // помещается в rec рядом с полосками (паддинги 28 + рамка 2 + полоски 27 + gap 10).
  assert.equal(declaration(finalRule(".aq-bars"), "flex"), "none");
  assert.equal(declaration(meta, "min-width"), "0");
  assert.equal(declaration(meta, "overflow"), "hidden");
  assert.equal(declaration(meta, "text-overflow"), "ellipsis");
  const recMax = px(declaration(finalRule(".aq-rec.aq-has-meta"), "max-width"));
  assert.ok(px(declaration(meta, "max-width")) <= recMax - 28 - 2 - 27 - 10);
});

test("overlay honors reduced motion for both CSS and rAF-driven animation", () => {
  assert.match(overlaySource, /matchMedia\("\(prefers-reduced-motion: reduce\)"\)/);
  assert.match(overlaySource, /const reducedMotion = reducedMotionRef\.current/);
  assert.match(overlaySource, /fresh && !reducedMotion \? 0\.08/);
  assert.doesNotMatch(overlaySource, /SPRING_[KC]/);
  assert.match(overlaySource, /1 - Math\.exp\(-dt \/ tau\)/);
  const reducedMotion = /@media \(prefers-reduced-motion: reduce\) \{([\s\S]*)\}\s*$/.exec(css);
  assert.ok(reducedMotion, "missing final reduced-motion cascade");
  assert.match(reducedMotion[1], /\.aq-bar/);
  assert.match(reducedMotion[1], /\.aq-dot/);
  assert.match(reducedMotion[1], /animation:\s*none !important/);
});

test("overlay drag uses one captured-pointer path without a macOS CGEvent poller", () => {
  assert.doesNotMatch(overlaySource, /IS_APPLE_PLATFORM/);
  assert.match(
    overlaySource,
    /cursorStart:\s*\{\s*x:\s*e\.screenX \* pixelRatio,\s*y:\s*e\.screenY \* pixelRatio\s*\}/,
    "pointer-down must synchronously capture a physical-pixel drag baseline",
  );
  assert.match(
    overlaySource,
    /if \(!state\.dragging\) state\.cursorStart = \{ x: cur\.x, y: cur\.y \}/,
    "late cursor IPC must not erase motion that already began",
  );
  assert.match(
    overlaySource,
    /const onPillPointerMove[\s\S]*?if \(p\.dragging\) \{[\s\S]*?scheduleManualDrag\(p\)/,
  );
  assert.match(
    overlaySource,
    /const onPillPointerUp[\s\S]*?await applyManualDrag\(p, false\)[\s\S]*?overlay_commit_position/,
  );
  assert.match(
    overlaySource,
    /const onPillPointerCancel[\s\S]*?applyManualDrag\(p, false\)[\s\S]*?overlay_commit_position/,
  );

  assert.doesNotMatch(rustSource, /spawn_overlay_drag_poller|CGEventSourceButtonState/);
  const capabilities = JSON.parse(capabilitySource).permissions;
  assert.ok(capabilities.includes("core:window:allow-cursor-position"));
  assert.ok(capabilities.includes("core:window:allow-outer-position"));
  assert.ok(capabilities.includes("core:window:allow-set-position"));
});

test("capture area stays within two CSS pixels of the visible capsule", () => {
  const padding = Number(/const DRAG_HIT_PADDING = (\d+)/.exec(overlaySource)?.[1]);
  assert.ok(padding <= 2, `invisible capture padding is ${padding}px`);
});

test("dictation never waits for a review event or button", async () => {
  const engine = await readFile(new URL("../src-tauri/src/engine.rs", import.meta.url), "utf8");
  assert.doesNotMatch(overlaySource, /review_decision|aq-review-actions|aq-accept/);
  assert.doesNotMatch(engine, /show_before_insert|ask_retry|review::wait|preview-painted/);
  const final = engine.slice(engine.indexOf("fn process_utterance("), engine.indexOf("fn save_sample("));
  assert.match(final, /refine_text_with_fallback[\s\S]+inject_to_target[\s\S]+emit_final_preview/);
});
