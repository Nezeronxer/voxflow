import type { OverlayStatus, PartialEvent } from "./types";

export type ResolvedOverlayPreview = {
  text: string;
  committedLen: number;
  isFinal: boolean;
  holdFinal: boolean;
};

export type OverlayPreviewResolution = {
  currentSeq: number;
  finalSeq: number;
  preview: ResolvedOverlayPreview | null;
};

export function resolveOverlayPreviewEvent(
  status: OverlayStatus,
  currentSeq: number,
  finalSeq: number,
  payload: PartialEvent,
): OverlayPreviewResolution {
  const { seq, text } = payload;
  const isFinal = payload.final === true;
  // A recognition marked "processed" has only gone through local rules.
  // Only the prepared string and the actual insertion receipt are displayable.
  if (seq == null || !Number.isSafeInteger(seq) || seq < currentSeq || seq <= finalSeq ||
      (!isFinal && (payload.prepared !== true || status !== "transcribing" ||
        !Number.isSafeInteger(payload.reviewId) || (payload.reviewId ?? 0) <= 0)) ||
      typeof text !== "string" || (!text.trim() && !text.includes("\n"))) {
    return { currentSeq, finalSeq, preview: null };
  }
  // A voice command can intentionally insert only a line or paragraph break.
  const display = text.trim() ? text : text.includes("\n\n") ? "Новый абзац" : "Новая строка";
  return {
    currentSeq: seq,
    finalSeq: isFinal ? seq : finalSeq,
    preview: {
      text: display,
      committedLen: Array.from(display).length,
      isFinal,
      holdFinal: isFinal,
    },
  };
}

// Время на чтение готового текста; новая запись всегда сбрасывает итог сразу.
export function finalPreviewHoldMs(text: string): number {
  return Math.max(6000, Math.min(20000, Array.from(text).length * 1000 / 16));
}

export function previewPillMode(
  status: OverlayStatus,
  hasPreview: boolean,
  finalHold: boolean,
): "idle" | "rec" | "stream" | "trans" {
  if (finalHold && hasPreview) return "stream";
  if (status === "transcribing") return hasPreview ? "stream" : "trans";
  if (status === "recording") return hasPreview ? "stream" : "rec";
  return "idle";
}

export function shouldResetFinalPreviewAfterHold(status: OverlayStatus): boolean {
  return status === "idle";
}

// Слово вместе с хвостовыми пробелами/переносом — единица анимации потока.
export function wordTokens(text: string): string[] {
  return text.match(/^\s*\S+\s*|\S+\s*/g) ?? [];
}

// Сколько слов с начала совпало: их узлы плашка оставляет как есть, остальные
// пересоздаёт с анимацией. Хвостовой пробел не в счёт — у последнего слова он
// появляется, когда следом приходит новое.
export function sharedWordPrefix(prev: string[], next: string[]): number {
  let same = 0;
  while (
    same < prev.length &&
    same < next.length &&
    prev[same].trimEnd() === next[same].trimEnd()
  ) {
    same++;
  }
  return same;
}

// Короткая волна появления: длинный итог не ждёт пословного «набирания».
export function wordRevealDelay(index: number, firstChanged: number): number {
  return Math.min(Math.max(0, index - firstChanged) * 18, 120);
}

// Метка ИИ-обработки из "status".ai: kind - local | cloud | off | missing.
export type OverlayAi = { kind?: string; name?: string | null };

export type OverlayMetaPart = { text: string; warn: boolean };

// Подпись капсулы «GigaAM · ИИ gemma4:e2b»: распознавание из "status".model и
// ИИ-обработка из "status".ai. model: undefined - старый бэкенд (части нет),
// null/пусто - модели нет («Нет модели», тревожно). Нет обеих частей - null.
export function overlayMetaLabel(
  model: string | null | undefined,
  ai: OverlayAi | null | undefined,
): OverlayMetaPart[] | null {
  const parts: OverlayMetaPart[] = [];
  if (model !== undefined) {
    const m = typeof model === "string" ? model.trim() : "";
    parts.push(m ? { text: m, warn: false } : { text: "Нет модели", warn: true });
  }
  const name = typeof ai?.name === "string" ? ai.name.trim() : "";
  switch (ai?.kind) {
    case "local":
      parts.push({ text: name ? `ИИ ${name}` : "ИИ локально", warn: false });
      break;
    case "cloud":
      parts.push({ text: "ИИ облако", warn: false });
      break;
    case "off":
      parts.push({ text: "ИИ выкл.", warn: false });
      break;
    case "missing":
      parts.push({ text: "ИИ не найдена", warn: true });
      break;
  }
  return parts.length ? parts : null;
}
