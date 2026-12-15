import { useEffect, useState } from "react";
import {
  dictionaryList,
  dictionaryUpsert,
  dictionaryDelete,
} from "../api";
import { PageHead, Icon, Glyph } from "../ui";
import type { DictionaryEntry, Settings } from "../types";
import Corrections from "./Corrections";
import Snippets from "./Snippets";

// Всё, что меняет слова перед вставкой, на одной странице: замены, исправления
// (в том числе выученные на правках) и сниппеты.
export default function Dictionary({
  settings,
  update,
}: {
  settings: Settings;
  update: (patch: Partial<Settings>) => void;
}) {
  const [section, setSection] = useState("terms");
  const [entries, setEntries] = useState<DictionaryEntry[]>([]);
  const [term, setTerm] = useState("");
  const [replacement, setReplacement] = useState("");
  const [busy, setBusy] = useState(false);
  const [status, setStatus] = useState<{
    kind: "success" | "error";
    text: string;
  } | null>(null);

  async function refresh(): Promise<boolean> {
    try {
      setEntries(await dictionaryList());
      return true;
    } catch (error) {
      setStatus({
        kind: "error",
        text: errorText(error, "Не удалось загрузить словарь"),
      });
      return false;
    }
  }

  useEffect(() => {
    void refresh();
  }, []);

  async function onAdd() {
    const t = term.trim();
    if (!t || busy) return;
    setBusy(true);
    setStatus(null);
    try {
      await dictionaryUpsert(null, t, replacement.trim());
      if (!(await refresh())) return;
      setTerm("");
      setReplacement("");
      setStatus({ kind: "success", text: "Термин сохранён и уже применяется" });
    } catch (error) {
      setStatus({
        kind: "error",
        text: errorText(error, "Не удалось сохранить термин"),
      });
    } finally {
      setBusy(false);
    }
  }

  async function onDelete(id: number) {
    if (busy) return;
    setBusy(true);
    setStatus(null);
    try {
      await dictionaryDelete(id);
      if (!(await refresh())) return;
      setStatus({ kind: "success", text: "Термин удалён" });
    } catch (error) {
      setStatus({
        kind: "error",
        text: errorText(error, "Не удалось удалить термин"),
      });
    } finally {
      setBusy(false);
    }
  }

  return (
    <div className="content-inner lexicon">
      <PageHead title="Словарь" desc="Настройте, как VoxFlow записывает ваши слова и разворачивает короткие команды." />
      <div className="card">
        <div className="lex-switch" role="group" aria-label="Раздел словаря">
          {([["terms", "swap", "Замены"], ["fixes", "pen-nib", "Исправления"],
            ["snippets", "clipboard-text", "Сниппеты"]] as const).map(([id, icon, title]) => (
            <button key={id} type="button" aria-pressed={section === id} onClick={() => setSection(id)}>
              <Glyph icon={icon} /> {title}
            </button>
          ))}
        </div>
        <div hidden={section !== "terms"}>
          <div className="sub">Введите слово так, как его слышит VoxFlow, и укажите нужное написание.</div>
          {status && (
            <div
              className={`toast toast-${status.kind}`}
              role={status.kind === "error" ? "alert" : "status"}
            >
              <span className="toast-msg">{status.text}</span>
            </div>
          )}

          {entries.length === 0 ? (
            <div className="lex-empty"><Glyph icon="swap" /><span>Пока нет ни одной замены</span><small>Например, вокс флоу → VoxFlow</small></div>
          ) : (
            <table className="table">
              <thead>
                <tr>
                  <th>Термин</th>
                  <th>Замена</th>
                  <th />
                </tr>
              </thead>
              <tbody>
                {entries.map((e) => (
                  <tr key={e.id}>
                    <td className="mono">{e.term}</td>
                    <td>{e.replacement || <span style={{ color: "var(--text-faint)" }}>—</span>}</td>
                    <td className="table-actions">
                      <button
                        className="btn btn-sm btn-danger btn-ghost"
                        onClick={() => onDelete(e.id)}
                        title="Удалить"
                        disabled={busy}
                      >
                        <Icon.Trash className="ico" />
                      </button>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          )}

          <div className="add-row">
            <input
              type="text"
              placeholder="Термин (как слышится)"
              aria-label="Термин (как слышится)"
              value={term}
              onChange={(e) => setTerm(e.currentTarget.value)}
              onKeyDown={(e) => e.key === "Enter" && onAdd()}
              disabled={busy}
            />
            <input
              type="text"
              placeholder="Замена (необязательно)"
              aria-label="Замена (необязательно)"
              value={replacement}
              onChange={(e) => setReplacement(e.currentTarget.value)}
              onKeyDown={(e) => e.key === "Enter" && onAdd()}
              disabled={busy}
            />
            <button
              className="btn btn-primary"
              onClick={onAdd}
              disabled={busy || !term.trim()}
            >
              <Icon.Plus className="ico" />
              {busy ? "Сохранение…" : "Добавить"}
            </button>
          </div>
          <div className="sub" style={{ marginTop: 10 }}>
            Если замену не указывать, VoxFlow запомнит точное написание термина.
          </div>
        </div>
        <div hidden={section !== "fixes"}>
          <Corrections settings={settings} update={update} embedded />
        </div>
        <div hidden={section !== "snippets"}>
          <Snippets embedded />
        </div>
      </div>
    </div>
  );
}

function errorText(error: unknown, fallback: string): string {
  if (typeof error === "string" && error.trim()) return error;
  if (error instanceof Error && error.message.trim()) return error.message;
  return fallback;
}
