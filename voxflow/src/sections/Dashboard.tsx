import { egressState } from "../privacyState";
import { useEffect, useRef, useState } from "react";
import {
  getHistory,
  isRecording,
  subscribe,
  toggleDictation,
} from "../api";
import PermissionsCard from "../components/PermissionsCard";
import { Glyph, Icon, prettyHotkey } from "../ui";
import type {
  HistoryItem,
  OverlayStatus,
  Settings,
  TranscriptEvent,
} from "../types";

type StatusPayload = OverlayStatus | { status?: OverlayStatus; review?: "ready" | "retry"; seq?: number };
type LevelPayload = { rms?: number; seq?: number };

function fmtTime(ts: string): string {
  const d = new Date(ts.replace(" ", "T"));
  if (Number.isNaN(d.getTime())) return ts;
  return d.toLocaleTimeString("ru-RU", { hour: "2-digit", minute: "2-digit" });
}

async function copyText(text: string): Promise<boolean> {
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch {
    return false;
  }
}

// Сетка строится один раз. События громкости меняют амплитуду слоёв.
const ribbons = [-1, 1].map((side) =>
  Array.from({ length: 27 }, (_, i) => {
    const t = i / 26;
    const y = side * (1 - t * 1.7);
    return <path key={i} strokeWidth={i === 0 ? 1.9 : 0.65}
      opacity={i === 0 ? 0.94 : 0.07 + 0.32 * (1 - t) ** 2}
      d={`M-10 ${97 + 14*y} C68 ${90 - 30*y} 84 ${92 + 38*y} 142 ${93 + 33*y}
          S225 ${84 - 138*y} 303 ${98 - 8*y}
          S398 ${106 + 90*y} 455 ${93 + 24*y}
          S543 ${102 - 56*y} 610 ${88 + 22*y}`} />;
  })
);

function Wave({level}: {level: number}) {
  return (
    <svg viewBox="0 0 600 190" preserveAspectRatio="none" className="voice-wave" aria-hidden="true">
      <defs>
        <linearGradient id="aqua">
          <stop stopColor="#2698ff" /><stop offset=".25" stopColor="#66f4ff" />
          <stop offset=".5" stopColor="#d3fff8" /><stop offset=".7" stopColor="#55ffd6" />
          <stop offset="1" stopColor="#21a2bf" />
        </linearGradient>
        <linearGradient id="iris">
          <stop stopColor="#37cfff" /><stop offset=".38" stopColor="#6d83ff" />
          <stop offset=".64" stopColor="#d0b4ff" /><stop offset="1" stopColor="#746aff" />
        </linearGradient>
      </defs>
      <g fill="none" stroke="url(#iris)" style={{transform: `scaleY(${0.54 + level * 0.95})`}}>{ribbons[0]}</g>
      <g fill="none" stroke="url(#aqua)" style={{transform: `scaleY(${0.82 + level * 0.66})`}}>{ribbons[1]}</g>
    </svg>
  );
}

export default function Dashboard({settings}: {settings: Settings}) {
  const [status, setStatus] = useState<OverlayStatus | "ready" | "retry">("idle");
  const [history, setHistory] = useState<HistoryItem[]>([]);
  const [busy, setBusy] = useState(false);
  const [copied, setCopied] = useState<HistoryItem | null>(null);
  const [level, setLevel] = useState(0);
  const lastSeqRef = useRef(-1);
  const levelSeqRef = useRef(-1);

  const copyTimerRef = useRef<number | null>(null);

  useEffect(() => {
    let alive = true;
    let statusChanged = false;
    void getHistory(2).then((items) => {
      if (alive && lastSeqRef.current === -1) setHistory(items);
    });
    void isRecording().then((active) => {
      if (alive && active && !statusChanged) setStatus("recording");
    });

    const offs = [
      subscribe<TranscriptEvent>("transcript", (event) => {
        const transcript = event.payload;
        const seq = transcript?.seq;
        if (seq != null && seq <= lastSeqRef.current) return;
        if (seq != null) lastSeqRef.current = seq;
        if (transcript?.text) {
          const now = new Date();
          const stamp = `${now.getFullYear()}-${String(now.getMonth() + 1).padStart(2, "0")}-${String(now.getDate()).padStart(2, "0")} ${String(now.getHours()).padStart(2, "0")}:${String(now.getMinutes()).padStart(2, "0")}:00`;
          const item: HistoryItem = {
            ts: stamp,
            text: transcript.text,
            app: "",
            words: transcript.words ?? transcript.text.trim().split(/\s+/u).length,
          };
          setHistory((previous) => [item, ...previous].slice(0, 2));
        }
      }),
      subscribe<StatusPayload>("status", (event) => {
        const payload = event.payload;
        const value = typeof payload === "string" ? payload : payload?.status;
        if (value === "idle" || value === "recording" || value === "transcribing") {
          if (typeof payload === "object" && payload.seq != null) {
            if (payload.seq < levelSeqRef.current) return;
            levelSeqRef.current = payload.seq;
          }
          statusChanged = true;
          setStatus(value === "transcribing" && typeof payload === "object" ? payload.review ?? value : value);
          setBusy(false);
          if (value !== "recording") setLevel(0);
        }
      }),
      subscribe<LevelPayload>("level", (event) => {
        const payload = event.payload;
        const seq = payload?.seq;
        // seq = поколение диктовки, у всех событий одной записи он один (как в Overlay).
        if (seq != null && seq < levelSeqRef.current) return;
        if (seq != null) levelSeqRef.current = seq;
        const rms = typeof payload?.rms === "number" ? payload.rms : 0;
        // лог-кривая: тихая речь тоже видна, пик не упирается в потолок
        setLevel(Math.min(1, Math.log10(1 + 9 * Math.max(0, rms))));
      }),
    ];

    return () => {
      alive = false;
      offs.forEach((off) => off());
      if (copyTimerRef.current !== null) window.clearTimeout(copyTimerRef.current);
    };
  }, []);

  async function onToggle() {
    setBusy(true);
    try {
      await toggleDictation();
    } finally {
      setBusy(false);
    }
  }

  async function onCopy(item: HistoryItem) {
    if (!(await copyText(item.text))) return;
    setCopied(item);
    if (copyTimerRef.current !== null) window.clearTimeout(copyTimerRef.current);
    copyTimerRef.current = window.setTimeout(() => setCopied(null), 1400);
  }

  const privacy = egressState(settings);
  const recording = status === "recording";
  const pending = status === "ready" || status === "retry";
  const transcribing = status === "transcribing" || pending;
  const title = status === "ready" ? "Проверьте текст в плашке" : status === "retry" ? "Не удалось обработать текст"
    : recording ? "Слушаю…" : transcribing ? "Обрабатываю…" : "Нажмите на микрофон";

  return (
    <div className="hub">
      <PermissionsCard />
      {!privacy.local && <p className="sub">{privacy.summary}</p>}
      <section className={`recorder ${status}`} aria-live="polite">
        <h1>{title}</h1>
        <div className="record-action">
          <Wave level={level} />
          <button className="voice-orb" type="button" data-testid="dictation-orb"
            aria-label={transcribing ? title : recording ? "Остановить диктовку" : "Начать диктовку"}
            aria-pressed={recording} disabled={busy || transcribing} onClick={onToggle}>
            {recording ? <span /> : status === "ready" ? <Icon.Check /> : transcribing ? <Icon.Refresh /> : <Icon.Mic />}
          </button>
        </div>
        <p>{status === "ready" ? "Нажмите «Вставить» или «Отмена»" :
          status === "retry" ? "В плашке нажмите «Повторить» или «Отмена»" :
          transcribing ? "Текст появится в плашке для проверки" : <>
          {recording ? (settings.mode === "toggle" ? "Для остановки нажмите" : "Отпустите") : settings.mode === "toggle" ? "Или нажмите" : "Или удерживайте"}{" "}
          <kbd>{prettyHotkey(settings.hotkey)}</kbd>
        </>}</p>
      </section>
      {history.length > 0 && <section className="recent">
        <h2>Последние диктовки</h2>
        {history.map((item, index) => (
          <button key={item.ts + index} type="button" title={copied === item ? "Скопировано" : "Скопировать"} onClick={() => void onCopy(item)}>
            <time>{fmtTime(item.ts)}</time>
            <span>{item.text}</span>
            <Glyph icon={copied === item ? "check" : "copy"} />
          </button>
        ))}
      </section>}
    </div>
  );
}
