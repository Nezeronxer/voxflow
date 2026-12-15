import { useEffect, useRef, useState } from "react";
import { getHistory } from "../api";
import { PageHead, Glyph } from "../ui";
import type { HistoryItem } from "../types";

function AppGlyph({app}: {app: string}) {
  const name = app.toLowerCase().replace(/\.(exe|app)$/, "");
  switch (name) {
    case "codex": return <img src="/codex.svg" width="18" height="18" alt="" />;
    case "notion": return <Glyph icon="notion-logo" />;
    case "slack": return <Glyph icon="slack-logo" />;
    case "telegram": case "telegram-desktop": return <Glyph icon="telegram-logo" />;
    case "discord": return <Glyph icon="discord-logo" />;
    case "chrome": case "google chrome": return <Glyph icon="google-chrome-logo" />;
    case "winword": case "microsoft word": return <Glyph icon="microsoft-word-logo" />;
    case "code": case "cursor": return <Glyph icon="code-block" />;
    case "kitty": case "foot": case "alacritty": case "windowsterminal": case "terminal":
      return <Glyph icon="terminal-window" />;
    default: return <Glyph icon="app-window" />;
  }
}

function fmtTime(ts: string): string {
  // Бэкенд шлёт "YYYY-MM-DD HH:MM:SS" (локальное время) — приводим к ISO-виду,
  // иначе парсинг даты с пробелом не специфицирован.
  const d = new Date(ts.replace(" ", "T"));
  if (isNaN(d.getTime())) return ts;
  return d.toLocaleString("ru-RU", {
    day: "2-digit",
    month: "2-digit",
    hour: "2-digit",
    minute: "2-digit",
  });
}

// Копирование в буфер. Backend-команды для clipboard нет (вставка идёт через
// inject внутри Rust и наружу не экспортируется), поэтому navigator.clipboard;
// если он недоступен (нет разрешения/старый webview) — фолбэк через скрытую
// textarea + execCommand. Возвращаем успех, чтобы не показывать ложное «Скопировано».
async function copyToClipboard(text: string): Promise<boolean> {
  try {
    if (navigator.clipboard?.writeText) {
      await navigator.clipboard.writeText(text);
      return true;
    }
  } catch {
    // падаем в фолбэк ниже
  }
  try {
    const ta = document.createElement("textarea");
    ta.value = text;
    ta.style.position = "fixed";
    ta.style.opacity = "0";
    document.body.appendChild(ta);
    ta.select();
    const ok = document.execCommand("copy");
    document.body.removeChild(ta);
    return ok;
  } catch {
    return false;
  }
}

export default function History() {
  const [items, setItems] = useState<HistoryItem[]>([]);
  const [app, setApp] = useState("");
  const [query, setQuery] = useState("");
  // Помечаем скопированную запись ссылкой на объект, а не индексом: при смене
  // фильтра индексы видимого списка съезжают, а ссылка остаётся той же.
  const [copied, setCopied] = useState<HistoryItem | null>(null);
  const copyTimer = useRef<number | null>(null);

  useEffect(() => {
    let alive = true;
    getHistory(50).then((h) => alive && setItems(h));
    return () => {
      alive = false;
      if (copyTimer.current !== null) window.clearTimeout(copyTimer.current);
    };
  }, []);

  // Фильтр client-side по уже загруженному списку: подстрока без учёта
  // регистра в тексте диктовки и имени приложения.
  const q = query.trim().toLowerCase();
  const visible = items.filter((it) =>
    (!app || it.app === app) &&
    (!q || it.text.toLowerCase().includes(q) || (it.app || "").toLowerCase().includes(q))
  );

  async function onCopy(it: HistoryItem) {
    const ok = await copyToClipboard(it.text);
    if (!ok) return;
    if (copyTimer.current !== null) window.clearTimeout(copyTimer.current);
    setCopied(it);
    copyTimer.current = window.setTimeout(() => {
      setCopied(null);
      copyTimer.current = null;
    }, 1500);
  }

  return (
    <div className="content-inner">
      <PageHead
        title="История"
        desc="Последние 50 диктовок. Хранится локально на вашем устройстве."
      />

      <div className="hist-toolbar">
        <label className="hist-search">
          <Glyph icon="magnifying-glass" />
          <input type="search" placeholder="Поиск по тексту и приложению" aria-label="Поиск по истории"
            value={query} onChange={(e) => setQuery(e.currentTarget.value)} />
        </label>
        {app && <button className="hist-app" onClick={() => setApp("")} aria-label={`Снять фильтр ${app}`}>
          {app} <Glyph icon="x" />
        </button>}
        <span role="status">{visible.length} из {items.length}</span>
        {(q || app) && <button className="btn btn-sm" onClick={() => { setQuery(""); setApp(""); }}>Сбросить</button>}
      </div>

      {visible.length === 0 && (
        <div className="card empty">
          <Glyph icon={items.length ? "magnifying-glass" : "archive"} />
          {items.length ? "Ничего не найдено" : "Здесь появятся ваши диктовки"}
        </div>
      )}
      {visible.map((it, i) => (
        <article className="card hist-item" key={i}>
          <div className="hist-meta">
            {it.app && (
              <button className="hist-app" aria-pressed={app === it.app}
                title={app ? "Показать все приложения" : "Только это приложение"}
                onClick={() => setApp(app ? "" : it.app)}>
                <AppGlyph app={it.app} /> {it.app}
              </button>
            )}
            <span><Glyph icon="clock" /> {fmtTime(it.ts)}</span>
            <span><Glyph icon="text-align-left" /> {it.words} сл.</span>
            <button className="hist-copy" onClick={() => onCopy(it)} aria-live="polite">
              <Glyph icon={copied === it ? "check" : "copy"} />
              {copied === it ? "Скопировано" : "Копировать"}
            </button>
          </div>
          <div className="hist-text">{it.text}</div>
        </article>
      ))}
    </div>
  );
}
