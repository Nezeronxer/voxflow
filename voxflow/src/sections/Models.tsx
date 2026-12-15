import catalog from "../asr-catalog.json";
import { useEffect, useRef, useState } from "react";
import {
  listModels,
  downloadModel,
  cancelModelDownload,
  deleteModel,
  subscribe,
  modelsDir,
  revealPath,
  openExternalUrl,
} from "../api";
import { PageHead, Field, Icon, Select, SettingSlider } from "../ui";
import { deleteConfirmText, modelLanguage, modelSizeText, signalLevel } from "../modelsState";
import type {
  Settings,
  ModelInfo,
  ModelProgressEvent,
  ModelDoneEvent,
  ModelErrorEvent,
} from "../types";

// Коэффициент EMA-сглаживания мгновенной скорости: резкие скачки сети не дёргают ETA.
const SPEED_EMA = 0.3;

type Progress = {
  received: number;
  total: number;
  error?: string;
  speed?: number; // байт/с, сглаженная EMA
  eta?: number; // секунд до конца, по сглаженной скорости
};

// Память для расчёта скорости между событиями прогресса (вне React-состояния).
type SpeedSample = { received: number; t: number; ema: number };

// «12 МБ/с» — десятичные мегабайты, одна цифра после запятой на малых скоростях.
function fmtSpeed(bps: number): string {
  const mbps = bps / 1_000_000;
  return `${mbps >= 10 ? Math.round(mbps) : mbps.toFixed(1).replace(".", ",")} МБ/с`;
}

// «осталось 0:18» — минуты:секунды.
function fmtEta(sec: number): string {
  const s = Math.max(0, Math.round(sec));
  const m = Math.floor(s / 60);
  return `осталось ${m}:${String(s % 60).padStart(2, "0")}`;
}

// Прогресс загрузки: полоска, «12 МБ/с · осталось 0:18» и отмена.
function DownloadProgress({
  name,
  prog,
}: {
  name: string;
  prog: Progress;
}) {
  const pct =
    prog.total > 0
      ? Math.min(100, Math.round((prog.received / prog.total) * 100))
      : 0;
  return (
    <div
      className="progress-wrap"
      style={{ flexDirection: "column", alignItems: "flex-end", gap: 6 }}
    >
      <div className="progress-wrap">
        <div className="progress">
          <div className="bar" style={{ width: `${pct}%` }} />
        </div>
        <span className="progress-pct">{pct}%</span>
        <button
          className="btn btn-sm"
          onClick={() => void cancelModelDownload(name)}
          title="Остановить. Уже скачанное сохранится — следующая загрузка продолжит с места"
        >
          Отмена
        </button>
      </div>
      {prog.speed && prog.eta !== undefined ? (
        <span className="model-size">
          {fmtSpeed(prog.speed)} · {fmtEta(prog.eta)}
        </span>
      ) : (
        <span className="model-size">скачивание…</span>
      )}
    </div>
  );
}

// Размер уже показан отдельно — из подписи каталога убираем «, 574 МБ».
function cleanLabel(label: string): string {
  return label
    .replace(/,?\s*\d[\d.,]*\s*(МБ|ГБ)\)/, ")")
    .replace(/\s*\(\)/, "")
    .replace(/\s*\(\d[\d.,]*\s*(МБ|ГБ)\)/, "");
}

const KIND_NOTE: Record<string, string> = {
  gigaam: "Русский",
  parakeet: "Английский",
  ru: "Русский",
  en: "Английский",
  bilingual: "Русский и английский",
  manual: "Русский или английский · язык вручную",
};

function ModelSignal({model, language}: {model: ModelInfo; language: string}) {
  const errors = catalog.find((m) => m.name === model.name)?.errors ??
    (model.kind === "parakeet" ? {en: 4.83, ru: 6.54} : {ru: 5.35, en: undefined});
  const level = signalLevel(errors, language);
  const rates = [errors.ru != null && `русский ${errors.ru.toLocaleString("ru-RU")} %`,
    errors.en != null && `английский ${errors.en.toLocaleString("ru-RU")} %`].filter(Boolean).join(", ");
  const hint = `Распознавание — ${level} из 5. Ошибки на FLEURS по данным Handy — ${rates}. Оценка для семейства модели.`;
  return <span className="model-signal" role="img" aria-label={hint} title={hint}>
    {[1,2,3,4,5].map((n) => <i key={n} className={n <= level ? "lit" : ""} style={{height: 2 + 2 * n}} />)}
  </span>;
}

// Строка модели: название, язык и размер, справа — действие по состоянию:
// прогресс с отменой, удалить, скачать.
function ModelRow({
  model,
  language,
  prog,
  selected,
  onSelect,
  onDownload,
  onDelete,
}: {
  model: ModelInfo;
  language: string;
  prog?: Progress;
  selected: boolean;
  onSelect?: () => void;
  onDownload: (name: string) => void;
  onDelete: (name: string) => Promise<void>;
}) {
  const dl = prog && !prog.error ? prog : undefined;
  // Удаление только после подтверждения прямо в строке.
  const [confirming, setConfirming] = useState(false);
  const [deleting, setDeleting] = useState(false);
  return (
    <div className="model-row">
      <div className="model-info">
        <div className="model-name">
          {cleanLabel(model.label || model.name)}
          {model.name === "gigaam-v4-e2e-rnnt" && <span className="badge accent">Для двух языков</span>}
          {model.name === "gigaam-multilingual-v2-e2e-rnnt" && <span className="badge">Для русского</span>}
          {model.name === "parakeet-ultra" && <span className="badge">Для английского</span>}
          {selected && <span className="badge">Выбрана</span>}
        </div>
        <div className="model-size">
          {KIND_NOTE[model.kind ?? ""] ?? ""} · {modelSizeText(model)}
          {prog?.error ? <span className="model-error">{prog.error}</span> : null}
        </div>
        {confirming && (
          <div className="model-size" role="alert">
            {deleteConfirmText(model)}
          </div>
        )}
      </div>
      <ModelSignal model={model} language={language} />
      {dl ? (
        <DownloadProgress name={model.name} prog={dl} />
      ) : model.installed && confirming ? (
        <div className="row-flex">
          <button
            className="btn btn-sm btn-danger"
            disabled={deleting}
            onClick={() => {
              setDeleting(true);
              void onDelete(model.name).finally(() => {
                setDeleting(false);
                setConfirming(false);
              });
            }}
          >
            {deleting ? "Удаляю…" : "Удалить"}
          </button>
          <button
            className="btn btn-sm"
            disabled={deleting}
            onClick={() => setConfirming(false)}
          >
            Отмена
          </button>
        </div>
      ) : model.installed && selected ? null : model.installed ? (
        <div className="row-flex">
          {onSelect && <button className="btn btn-sm" onClick={onSelect} aria-label={`Выбрать ${model.label}`}>Выбрать</button>}
          <button
            className="btn btn-sm btn-ghost"
            onClick={() => setConfirming(true)}
            title="Удалить с диска"
            aria-label={`Удалить ${model.label}`}
          >
            <Icon.Trash className="ico" />
          </button>
        </div>
      ) : (
        <button type="button" className="model-download" aria-label={`Скачать ${model.label}`} onClick={() => onDownload(model.name)}>
          Скачать
        </button>
      )}
    </div>
  );
}

// Страница меню «Модели распознавания»: список моделей и свёрнутое
// «Дополнительно» (движок, потоки).
export default function Models({
  settings,
  update,
}: {
  settings: Settings;
  update: (patch: Partial<Settings>) => void;
}) {
  const [models, setModels] = useState<ModelInfo[]>([]);
  const [progress, setProgress] = useState<Record<string, Progress>>({});
  const [filter, setFilter] = useState("all");
  const [error, setError] = useState("");
  const [dir, setDir] = useState("");
  const speedRef = useRef<Record<string, SpeedSample>>({});

  async function refresh() {
    setModels(await listModels());
  }

  useEffect(() => {
    void modelsDir().then(setDir);
  }, []);

  function dropProgress(name?: string): boolean {
    if (!name) return false;
    delete speedRef.current[name];
    setProgress((prev) => {
      const next = { ...prev };
      delete next[name];
      return next;
    });
    return true;
  }

  useEffect(() => {
    refresh();
    // subscribe снимает listener, даже если async listen() резолвится
    // уже после cleanup (важно для StrictMode и быстрой смены вкладки).
    const offs = [
      subscribe<ModelProgressEvent>("model:progress", (e) => {
        const p = e.payload;
        if (!p?.name) return;
        // Скорость: дельта байт / дельта времени между событиями (~400 мс), EMA 0.3.
        const now = performance.now();
        const prev = speedRef.current[p.name];
        let ema = prev?.ema ?? 0;
        if (prev && now > prev.t && p.received >= prev.received) {
          const inst = ((p.received - prev.received) * 1000) / (now - prev.t);
          ema = ema > 0 ? ema * (1 - SPEED_EMA) + inst * SPEED_EMA : inst;
        }
        speedRef.current[p.name] = { received: p.received, t: now, ema };
        setProgress((prevState) => ({
          ...prevState,
          [p.name]: {
            received: p.received,
            total: p.total,
            speed: ema > 0 ? ema : undefined,
            eta:
              ema > 0 && p.total > 0 && p.total >= p.received
                ? (p.total - p.received) / ema
                : undefined,
          },
        }));
      }),
      subscribe<ModelDoneEvent>("model:done", (e) => {
        if (dropProgress(e.payload?.name)) refresh();
      }),
      // Отмена: прогресс убираем, кнопка снова «Скачать» (продолжит с места).
      subscribe<ModelDoneEvent>("model:cancelled", (e) => {
        dropProgress(e.payload?.name);
      }),
      subscribe<ModelErrorEvent>("model:error", (e) => {
        const name = e.payload?.name;
        if (!name) return;
        delete speedRef.current[name];
        setProgress((prev) => ({
          ...prev,
          [name]: {
            received: prev[name]?.received ?? 0,
            total: prev[name]?.total ?? 0,
            error: e.payload?.error || "Ошибка загрузки",
          },
        }));
      }),
    ];

    return () => offs.forEach((off) => off());
  }, []);

  async function onDownload(name: string) {
    delete speedRef.current[name];
    setProgress((prev) => ({
      ...prev,
      [name]: { received: 0, total: 0 },
    }));
    try {
      await downloadModel(name);
    } catch (e) {
      setProgress((prev) => ({...prev, [name]: {received: 0, total: 0, error: String(e)}}));
    }
  }

  async function onDelete(name: string) {
    try {
      setError("");
      await deleteModel(name);
    } catch (e) {
      setError(String(e));
    } finally {
      await refresh();
    }
  }

  const base = models.filter((m) => m.kind === "gigaam" || m.kind === "parakeet");
  const choices = models.filter((m) => !base.includes(m));
  const local = settings.stt_provider === "local";
  const selected = choices.find((m) => m.name === settings.local_asr_model);
  const visible = choices
    .filter((m) => filter === "all" ||
      (filter === "installed" ? m.installed : [filter, "manual", "bilingual"].includes(m.kind ?? "")))
    .sort((a, b) => Number(b === selected) - Number(a === selected) || Number(b.installed) - Number(a.installed));
  const choose = (m?: ModelInfo) => {
    const requested = filter === "ru" || filter === "en" ? filter : settings.language;
    const language = m ? modelLanguage(m.kind, requested) : settings.language;
    update({ local_asr_model: m?.name ?? "", language, stt_provider: "local", cloud_asr: false });
  };
  const row = (m: ModelInfo) => (
    <ModelRow
      key={m.name}
      model={m}
      language={filter === "ru" || filter === "en" ? filter : settings.language}
      prog={progress[m.name]}
      selected={selected === m && m.installed && local}
      onSelect={base.includes(m) ? undefined : () => choose(m)}
      onDownload={onDownload}
      onDelete={onDelete}
    />
  );

  const main = (
    <div className="card">
      <div className="card-head">
        <div className="card-title">{!local ? "Распознавание в облаке" : selected?.label ?? "Автоматический выбор"}</div>
        <div className="sub">
          {!local ? "Выбор модели переключит распознавание на устройство." :
            selected ? "Черновик готовят быстрые модели. Выбранная модель распознаёт итог." :
            "Русскую речь распознаёт GigaAM, английскую — Parakeet."}
        </div>
        {(!local || selected) && <button className="link-btn" onClick={() => choose()}>Включить автоматический выбор</button>}
      </div>
      {error && <div role="alert" className="model-error">{error}</div>}
      {selected && !selected.installed && <div role="alert">Скачайте выбранную модель заново или включите автоматический выбор.</div>}
      <Field label="Язык диктовки">
        <Select value={settings.language} onChange={(language) => update({ language })}
          options={[{value:"auto", label:"Определять автоматически"}, {value:"ru", label:"Русский"}, {value:"en", label:"Английский"}]} />
      </Field>
      <Field label="Каталог" hint="У одноязычных моделей язык меняется при выборе.">
        <Select value={filter} onChange={setFilter} options={[
          {value:"all", label:"Все модели"}, {value:"ru", label:"Русский"}, {value:"en", label:"Английский"},
          {value:"installed", label:"Скачанные"},
        ]} />
      </Field>
      {models.length === 0 ? <div className="empty">Список моделей загружается…</div> :
        visible.length ? visible.map(row) : <div className="empty">Нет подходящих моделей</div>}
      <details className="model-more" open={base.every((m) => !m.installed)}>
        <summary>Быстрые модели для черновика и автовыбора</summary>
        {base.map(row)}
      </details>

      {/* Где лежат файлы: без этого путь к моделям выясняется только из логов. */}
      <div className="model-footer">
        <code>{dir || "…"}</code>
        {dir && (
          <button type="button" className="link-btn" onClick={() => void revealPath(dir)}>
            Открыть папку
          </button>
        )}
        <button
          type="button"
          className="link-btn"
          onClick={() => void openExternalUrl("https://huggingface.co")}
        >
          Источник: huggingface.co
        </button>
      </div>
    </div>
  );

  return (
    <div className="content-inner settings-flat">
      <PageHead
        title="Модели распознавания"
        desc="Работают без интернета. Чем больше полосок, тем точнее распознавание в тесте FLEURS."
      />
      {main}
      <details className="card settings-advanced">
        <summary>Дополнительно</summary>
        <Field icon="cpu" label="Потоки процессора" hint="В крайнем левом положении число потоков выбирается автоматически.">
          <SettingSlider label="Потоки процессора" min={0} max={32}
            value={settings.threads} formatted={settings.threads === 0 ? "Авто" : String(settings.threads)}
            onChange={(threads) => update({ threads })} />
        </Field>
      </details>
    </div>
  );
}
