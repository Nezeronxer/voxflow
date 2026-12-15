import { egressState } from "../privacyState";
import catalog from "../asr-catalog.json";
import { useEffect, useRef, useState } from "react";
import {
  getSecretStatus,
  listModels,
  getHistory,
  getStats,
  isRecording,
  localLlmState,
  subscribe,
  toggleDictation,
} from "../api";
import PermissionsCard from "../components/PermissionsCard";
import { Icon, prettyHotkey } from "../ui";
import type {
  SecretStatus,
  ModelInfo,
  HistoryItem,
  LocalLlmState,
  OverlayStatus,
  Settings,
  Stats,
  TranscriptEvent,
} from "../types";
import type { SettingsPageId } from "./SettingsHub";
import type { TabId } from "../App";

type StatusPayload = OverlayStatus | { status?: OverlayStatus };
type LevelPayload = { rms?: number; seq?: number };

const EMPTY_STATS: Stats = {
  today_words: 0,
  total_words: 0,
  total_sessions: 0,
  streak_days: 0,
  apps_count: 0,
};

function languageLabel(language: string): string {
  if (language === "ru") return "Русский";
  if (language === "en") return "Английский";
  return "Авто · RU/EN";
}

function modelLabel(settings: Settings, models: ModelInfo[], keys: SecretStatus | null): string {
  if (settings.stt_provider === "deepgram" && !keys?.deepgram_key) return "Deepgram · нужен ключ";
  if (settings.stt_provider === "openai_compat" && !keys?.oai_stt_key) return "Нужен ключ распознавания";
  if (settings.stt_provider === "deepgram") return settings.deepgram_model || "Deepgram";
  if (settings.stt_provider === "openai_compat") {
    return settings.oai_stt_model || "Облачное STT";
  }
  if (settings.cloud_asr && settings.ai_backend === "gemini") return settings.ai_model || "Google Gemini";
  const chosen = catalog.find((m) => m.name === settings.local_asr_model);
  const installed = (name: string) => models.some((m) => m.name === name && m.installed);
  if (chosen) return installed(chosen.name) ? chosen.label : chosen.label + " · не скачана";
  const ru = installed("gigaam-v3-fp32") ? "GigaAM v3 FP32" : installed("gigaam-v3") ? "GigaAM v3" : "";
  const en = installed("parakeet-v3") ? "Parakeet v3" : "";
  if (settings.language === "en") return en || "Скачать Parakeet";
  if (settings.language === "ru") return ru || "Скачать GigaAM";
  return [ru, en].filter(Boolean).join(" + ") || "Выбрать модель";
}

function aiLabel(settings: Settings, llm: LocalLlmState | null): string {
  switch (settings.ai_backend) {
    case "builtin": {
      const model = llm?.models.find((m) => m.id === settings.builtin_llm_model);
      return model?.installed ? model.label : "Модель не скачана";
    }
    case "ollama":
      return `Ollama · ${settings.ollama_model || "модель не выбрана"}`;
    case "gemini":
      return settings.ai_model || "Google Gemini";
    case "openai_compat":
      return settings.rewrite_model || "Свой ключ";
    default:
      return "Локальные правила";
  }
}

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

export default function Dashboard({
  settings,
  onOpenSettings,
  onOpenTab,
}: {
  settings: Settings;
  onOpenSettings: (page: SettingsPageId) => void;
  onOpenTab: (tab: TabId) => void;
}) {
  const [stats, setStats] = useState<Stats>(EMPTY_STATS);
  const [status, setStatus] = useState<OverlayStatus>("idle");
  const [history, setHistory] = useState<HistoryItem[]>([]);
  const [llm, setLlm] = useState<LocalLlmState | null>(null);
  const [models, setModels] = useState<ModelInfo[]>([]);
  const [keys, setKeys] = useState<SecretStatus | null>(null);
  const [busy, setBusy] = useState(false);
  const [copied, setCopied] = useState<HistoryItem | null>(null);
  const [level, setLevel] = useState(0);
  const lastSeqRef = useRef(-1);
  const levelSeqRef = useRef(-1);

  const copyTimerRef = useRef<number | null>(null);

  useEffect(() => {
    let alive = true;
    Promise.all([getStats(), getHistory(2), listModels(), isRecording(), localLlmState(), getSecretStatus()]).then(
      ([nextStats, nextHistory, installed, recording, llmState, secrets]) => {
        if (!alive) return;
        setStats(nextStats);
        setHistory(nextHistory);
        setModels(installed);
        setKeys(secrets);
        setLlm(llmState);
        if (recording) setStatus("recording");
      },
    ).catch(() => undefined);

    const offs = [
      subscribe("model:done", () => { void listModels().then(setModels); }),
      subscribe<SecretStatus>("secret_status", (event) => setKeys(event.payload)),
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
          void getStats().then(setStats);
        }
      }),
      subscribe<StatusPayload>("status", (event) => {
        const payload = event.payload;
        const value = typeof payload === "string" ? payload : payload?.status;
        if (value === "idle" || value === "recording" || value === "transcribing") {
          setStatus(value);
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
  const transcribing = status === "transcribing";
  const processing = settings.verbatim ? "Дословно" : aiLabel(settings, llm);
  const rules = [
    settings.auto_punct && "Пунктуация", settings.remove_fillers && "Без слов-паразитов", "Словарь",
  ].filter(Boolean).join(" · ");
  const processingNote = settings.verbatim ? "Без обработки ИИ"
    : settings.ai_backend === "off" ? rules
    : settings.ai_backend === "gemini" && !keys?.ai_api_key ? "Нужен ключ Gemini"
    : privacy.textServices.join(", ") || "На устройстве";

  return (
    <div className="hub">
      <PermissionsCard />
      <header className="hub-head">
        <h1>Главная</h1>
        <span>{stats.today_words.toLocaleString("ru-RU")} слов сегодня</span>
      </header>
      <div className="home-columns">
        <div>
          <section className={`recorder ${status}`} aria-live="polite">
            <h2>{recording ? "Слушаю…" : transcribing ? "Обрабатываю…" : "Диктовка"}</h2>
            <div className="record-action">
              <Wave level={level} />
              <button className="voice-orb" type="button" data-testid="dictation-orb"
                aria-label={recording ? "Остановить диктовку" : "Начать диктовку"}
                aria-pressed={recording} disabled={busy || transcribing} onClick={onToggle}>
                {recording ? <span /> : transcribing ? <Icon.Refresh /> : <Icon.Mic />}
              </button>
            </div>
            <p>{transcribing ? "Готовлю текст для вставки" : <>
              {settings.mode === "toggle" ? "Нажмите" : recording ? "Отпустите" : "Удерживайте"}{" "}
              <kbd>{prettyHotkey(settings.hotkey)}</kbd>
            </>}</p>
          </section>
          {history.length > 0 && <section className="recent">
            <h2>Последние диктовки</h2>
            {history.map((item, index) => (
              <button key={item.ts + index} type="button" title="Скопировать" onClick={() => void onCopy(item)}>
                <time>{copied === item ? "Готово" : fmtTime(item.ts)}</time>
                <span>{item.text}</span>
              </button>
            ))}
          </section>}
        </div>

        <aside className="quick-rail" aria-label="Быстрые настройки">
          <h2>Модель постобработки</h2>
          <button type="button" onClick={() => onOpenSettings("text")}>
            <span><strong>{processing}</strong><small>{processingNote}</small></span>
            <b aria-hidden="true">›</b>
          </button>
          <h2>Быстрые настройки</h2>
          <button type="button" onClick={() => onOpenTab("asr")}>
            <span>Распознавание речи<strong>{modelLabel(settings, models, keys)}</strong>
              <small>{languageLabel(settings.language)} · {privacy.audioServices.join(", ") || "На устройстве"}</small></span>
            <b aria-hidden="true">›</b>
          </button>
          <button type="button" onClick={() => onOpenSettings("dictation")}>
            <span>Микрофон и клавиши<small>{settings.input_device || "Системный микрофон"}</small></span>
            <b aria-hidden="true">›</b>
          </button>
          <button type="button" onClick={() => onOpenSettings("app")}>
            <span>Настройки программы</span><b aria-hidden="true">›</b>
          </button>
        </aside>
      </div>
    </div>
  );
}
