import { useEffect, useRef, useState } from "react";
import {
  aiListModels,
  aiTest,
  openExternalUrl,
  saveSettings,
  type AiModelOption,
} from "../api";
import { PageHead, SectionShell, Field, Select, Icon } from "../ui";
import type { Settings } from "../types";
import {
  CUSTOM_PROVIDER,
  OPENAI_COMPAT_PROVIDERS,
  providerFromBaseUrl,
} from "../aiProviders";
import { isLoopbackUrl } from "../privacyState";
import SecretControl from "../components/SecretControl";
import openrouterCatalog from "../openrouter-catalog.json";

type Option = AiModelOption;

const GEMINI_MODELS: Option[] = [
  { value: "gemini-2.5-flash", label: "Gemini 2.5 Flash" },
  { value: "gemini-2.5-pro", label: "Gemini 2.5 Pro" },
  { value: "gemini-2.0-flash", label: "Gemini 2.0 Flash" },
];

const LOCAL_MODELS: Option[] = [
  { value: "qwen3:4b", label: "Qwen3 4B" },
  { value: "qwen3:8b", label: "Qwen3 8B" },
  { value: "gemma3:4b", label: "Gemma 3 4B" },
];

/// Сколько ждать после последнего изменения ключа/адреса, прежде чем идти за
/// каталогом моделей. Ключ обычно вставляют целиком, так что задержка почти
/// не заметна, а при ручном наборе не дёргаем сервис на каждую букву.
const CATALOG_DEBOUNCE_MS = 700;

function withCurrentOption(options: readonly Option[], current: string): Option[] {
  const value = current.trim();
  // Пустое значение показываем честно: иначе нативный select рисует первый
  // вариант выбранным, хотя в настройках модели нет, а повторный выбор того же
  // пункта не присылает onChange.
  if (!value) return [{ value: "", label: "— выберите модель —" }, ...options];
  if (options.some((option) => option.value === value)) return [...options];
  return [{ value, label: `Текущая: ${value}` }, ...options];
}


/**
 * `part`: main — выбор нейросети, ключ и проверка; advanced — облачное
 * распознавание Gemini и надёжность обработки (свёрнутое «Дополнительно»).
 */
export default function Ai({
  settings,
  update,
  persist,
  embedded,
  part,
}: {
  settings: Settings;
  update: (patch: Partial<Settings>) => void;
  persist?: (settings: Settings) => Promise<boolean>;
  embedded?: boolean;
  part?: "main" | "advanced";
}) {
  const [testing, setTesting] = useState(false);
  const [result, setResult] = useState<{ ok: boolean; message: string } | null>(
    null,
  );
  // Каталог моделей, прочитанный у провайдера по ключу. Пустой — каталога
  // нет (ключ не введён, сервис молчит), и поле модели живёт на встроенных
  // подсказках.
  const [catalog, setCatalog] = useState<Option[]>([]);
  const [catalogNote, setCatalogNote] = useState<string | null>(null);
  const [catalogLoading, setCatalogLoading] = useState(false);
  const [catalogRevision, setCatalogRevision] = useState(0);

  const backend = settings.ai_backend;
  const aiOff = backend === "off";
  const savedProvider = providerFromBaseUrl(settings.rewrite_base_url);
  // Выбор «Своё» держим в состоянии: адрес там пустой, пока пользователь не
  // впечатал свой, и по одному только rewrite_base_url его не отличить от
  // свежей установки (иначе селект сам прыгал бы обратно на первый пресет).
  const [customPicked, setCustomPicked] = useState(savedProvider.value === "custom");
  const isCustom = customPicked || savedProvider.value === "custom";
  const rewriteProvider = isCustom ? CUSTOM_PROVIDER : savedProvider;
  const isOpenRouter = rewriteProvider.value === "openrouter";
  const fallbackModels = isOpenRouter
    ? [...rewriteProvider.models, ...openrouterCatalog.models.filter(
        (model) => !rewriteProvider.models.some((preset) => preset.value === model.value),
      )]
    : rewriteProvider.models;
  // Каталог читается только у тех, кто его отдаёт по ключу или адресу.
  // Встроенный ИИ выбирает модель в своём разделе, здесь его не спрашиваем.
  const hasCatalog =
    backend === "gemini" || backend === "ollama" || backend === "openai_compat";

  // Таймер каталога срабатывает позже рендера, который его завёл: сохранять
  // нужно свежие настройки, а не снимок 700-мс давности, иначе он откатит
  // правки, которые автосохранение App уже записало.
  const latestSettings = useRef(settings);
  latestSettings.current = settings;
  // Адрес, к которому относится сохранённый ключ OpenAI-совместимого
  // провайдера. Все пресеты делят одно поле ключа, поэтому после смены адреса
  // сохранённый ключ сам на новый хост не уходит — только введённый заново
  // или по кнопке «Проверить».
  const keyBaseUrl = useRef(settings.rewrite_base_url.trim());
  if (settings.rewrite_key.trim()) keyBaseUrl.current = settings.rewrite_base_url.trim();

  // Ключ или адрес поменялись — сохраняем и читаем каталог моделей провайдера.
  // Бэкенд берёт ключ из сохранённых настроек (а на пустом поле — из уже
  // сохранённого ключа), поэтому список появляется и при открытии раздела.
  useEffect(() => {
    setCatalog([]);
    setCatalogNote(null);
    setCatalogLoading(false);
    if (!hasCatalog) return;
    if (
      backend === "openai_compat" &&
      !isOpenRouter &&
      !settings.rewrite_key.trim() &&
      settings.rewrite_base_url.trim() !== keyBaseUrl.current &&
      // Локальный сервер (LM Studio) ключа не требует и живёт на этой машине.
      !isLoopbackUrl(settings.rewrite_base_url)
    ) {
      setCatalogNote("Вставьте ключ этого провайдера — список моделей появится сам.");
      return;
    }
    let alive = true;
    const timer = window.setTimeout(async () => {
      setCatalogLoading(true);
      setCatalogNote("Читаю список моделей…");
      try {
        const snapshot = latestSettings.current;
        const saved = await (persist ? persist(snapshot) : saveSettings(snapshot));
        if (!alive) return;
        if (!saved) {
          setCatalogNote("Не удалось сохранить настройки. Повторите загрузку списка.");
          return;
        }
        const models = await aiListModels();
        if (!alive) return;
        setCatalog(models);
        setCatalogNote(models.length > 0 ? `Найдено моделей: ${models.length}`
          : "Сервис вернул пустой список. Показываю встроенные модели.");
        // Пустую модель заполняем первой из каталога, существующий выбор сохраняем.
        if (
          backend === "openai_compat" &&
          models.length > 0 &&
          !latestSettings.current.rewrite_model.trim()
        ) {
          update({ rewrite_model: models[0].value });
        }
      } catch {
        if (alive) setCatalogNote("Не удалось загрузить список. Проверьте подключение и настройки прокси. Показываю встроенные модели.");
      } finally {
        if (alive) setCatalogLoading(false);
      }
    }, CATALOG_DEBOUNCE_MS);
    return () => {
      alive = false;
      window.clearTimeout(timer);
    };
    // Перечитываем только по полям подключения: смена модели или таймаута
    // каталог не меняет.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [
    hasCatalog,
    backend,
    settings.rewrite_base_url,
    settings.rewrite_key,
    settings.rewrite_auth_header,
    settings.ai_api_key,
    settings.ollama_url,
    catalogRevision,
  ]);

  function applyOpenAiCompatProvider(providerValue: string) {
    const provider =
      OPENAI_COMPAT_PROVIDERS.find((item) => item.value === providerValue) ??
      OPENAI_COMPAT_PROVIDERS[0];
    const keepModel = provider.models.some(
      (model) => model.value === settings.rewrite_model,
    );
    setResult(null);
    setCustomPicked(provider.value === "custom");
    if (provider.value === "custom") {
      // Свой адрес уже введён — не затираем его переключением селекта.
      if (!isCustom) {
        update({ rewrite_base_url: "", rewrite_model: "", rewrite_auth_header: "" });
      }
      return;
    }
    update({
      rewrite_base_url: provider.baseUrl,
      rewrite_model: keepModel
        ? settings.rewrite_model
        : provider.models[0]?.value ?? "",
      // У пресетов ключ всегда уходит как Authorization: Bearer. Оставшийся
      // от «Своего» заголовок ломал бы авторизацию молча.
      rewrite_auth_header: "",
    });
  }

  async function onTest() {
    setTesting(true);
    setResult(null);
    try {
      const saved = await (persist ? persist(settings) : saveSettings(settings));
      if (!saved) {
        setResult({ ok: false, message: "Не удалось сохранить настройки" });
        return;
      }
      const r = await aiTest();
      setResult(r);
      if (isOpenRouter && r.models?.length) {
        setCatalog(r.models);
        setCatalogNote(`Найдено моделей: ${r.models.length}`);
        const current = settings.rewrite_model.trim();
        if (!current) {
          update({ rewrite_model: r.models[0].value });
        }
      }
    } finally {
      setTesting(false);
    }
  }

  const main = (
    <>
      <div className="card">
        <div className="card-head">
          <div className="card-title">Нейросеть</div>
          <div className="sub">
            Переписывает распознанный текст по смыслу: пунктуация, абзацы, стиль.
          </div>
        </div>

        <Field icon="brain"
          label="Нейросеть для текста"
          hint={
            aiOff
              ? "Перед вставкой применяются только локальные правила"
              : "Какая нейросеть обрабатывает текст"
          }
        >
          <Select
            value={settings.ai_backend}
            onChange={(v) => {
              // Сбрасываем прошлый результат проверки и стейл-флаг cloud_asr
              // (он только для Gemini) — UI и хранилище не должны расходиться.
              setResult(null);
              if (v === "openai_compat") {
                // Уже введённый адрес (в том числе свой) сохраняем как есть;
                // пустой — первое включение, подставляем первый пресет.
                const baseUrl =
                  settings.rewrite_base_url.trim() ||
                  OPENAI_COMPAT_PROVIDERS[0].baseUrl;
                const provider = providerFromBaseUrl(baseUrl);
                update({
                  ai_backend: v,
                  ai_backend_behavior_version: 1,
                  cloud_asr: false,
                  rewrite_base_url: baseUrl,
                  rewrite_model:
                    settings.rewrite_model.trim() ||
                    provider.models[0]?.value ||
                    "",
                });
              } else {
                update(
                  v === "gemini"
                    ? { ai_backend: v, ai_backend_behavior_version: 1 }
                    : {
                        ai_backend: v,
                        ai_backend_behavior_version: 1,
                        cloud_asr: false,
                      },
                );
              }
            }}
            options={[
              { value: "off", label: "Выключена" },
              { value: "builtin", label: "Встроенный ИИ на устройстве" },
              { value: "ollama", label: "Ollama на этом компьютере" },
              { value: "gemini", label: "Google Gemini" },
              {
                // Название — то, что человек ищет глазами: «куда вставить свой
                // ключ». «OpenAI-compatible» этого не говорит, и поле ключа не
                // находили, хотя оно было на месте с 2.0.17.
                value: "openai_compat",
                label: "Свой ключ — OpenAI, OpenRouter",
              },
            ]}
          />
        </Field>

        {backend === "builtin" && (
          <Field icon="cube"
            label="Модель"
            hint="Скачивание и выбор — ниже, в «Моделях обработки на устройстве»"
          >
            <span className="badge accent">{settings.builtin_llm_model}</span>
          </Field>
        )}

        {backend === "gemini" && (
          <>
            <Field icon="key"
              label="API-ключ"
              hint="Ключ хранится локально и используется только для запросов к выбранному бэкенду"
            >
              <SecretControl
                width={300}
                kind="ai_api_key"
                value={settings.ai_api_key}
                onChange={(value) => update({ ai_api_key: value })}
              />
            </Field>

            <div
              className="field-hint"
              style={{ marginTop: -6, marginBottom: 14, maxWidth: "none" }}
            >
              Бесплатный ключ:{" "}
              <a
                href="https://aistudio.google.com/apikey"
                target="_blank"
                rel="noreferrer"
                style={{ color: "var(--accent-hover)" }}
              >
                aistudio.google.com/apikey
              </a>
            </div>

            <Field icon="cube"
              label="Модель"
              hint={catalogNote ?? "Список моделей читается по ключу"}
            >
              <Select
                value={settings.ai_model}
                onChange={(v) => update({ ai_model: v })}
                options={withCurrentOption(
                  catalog.length > 0 ? catalog : GEMINI_MODELS,
                  settings.ai_model,
                )}
              />
            </Field>
          </>
        )}

        {backend === "ollama" && (
          <>
            <Field icon="plugs"
              label="Адрес локального сервера"
              hint="Сервер моделей, запущенный на этом компьютере"
            >
              <input
                type="text"
                placeholder="http://localhost:11434"
                value={settings.ollama_url}
                onChange={(e) => update({ ollama_url: e.currentTarget.value })}
              />
            </Field>

            <Field icon="cube"
              label="Модель"
              hint={catalogNote ?? "Список установленных моделей читается с сервера"}
            >
              <Select
                value={settings.ollama_model}
                onChange={(v) => update({ ollama_model: v })}
                options={withCurrentOption(
                  catalog.length > 0 ? catalog : LOCAL_MODELS,
                  settings.ollama_model,
                )}
              />
            </Field>
          </>
        )}

        {backend === "openai_compat" && (
          <>
            <Field icon="cloud"
              label="Провайдер"
              hint={rewriteProvider.hint}
            >
              <Select
                value={rewriteProvider.value}
                onChange={applyOpenAiCompatProvider}
                options={OPENAI_COMPAT_PROVIDERS.map((provider) => ({
                  value: provider.value,
                  label: provider.label,
                }))}
              />
            </Field>

            {isCustom && (
              <Field icon="link"
                label="Адрес API"
                hint="Адрес OpenAI-совместимого API без /chat/completions. Только https (или localhost)"
              >
                <input
                  type="text"
                  placeholder="https://api.example.com/v1"
                  value={settings.rewrite_base_url}
                  onChange={(e) => {
                    setResult(null);
                    update({ rewrite_base_url: e.currentTarget.value });
                  }}
                />
              </Field>
            )}

            <Field icon="key"
              label="API-ключ"
              hint="Ключ хранится локально и используется только для запросов к выбранному провайдеру"
            >
              <SecretControl
                width={300}
                kind="rewrite_key"
                value={settings.rewrite_key}
                onChange={(value) => {
                  setResult(null);
                  update({ rewrite_key: value });
                }}
              />
            </Field>

            <div
              className="field-hint"
              style={{ marginTop: -6, marginBottom: 14, maxWidth: "none" }}
            >
              {rewriteProvider.keyUrl && (
                <>
                  Где взять ключ:{" "}
                  <button
                    type="button"
                    className="link-btn"
                    onClick={() => void openExternalUrl(rewriteProvider.keyUrl)}
                  >
                    {rewriteProvider.keyUrl.replace(/^https:\/\//, "")}
                  </button>
                  {". "}
                </>
              )}
              {isCustom ? (
                <>
                  Для своего адреса ключ берётся только из этого поля: из
                  переменных окружения он подхватывается лишь у известных
                  провайдеров и localhost. В коде/логах не хранится.
                </>
              ) : (
                <>
                  Или переменная окружения{" "}
                  {[
                    ...new Set([
                      "REWRITE_API_KEY",
                      rewriteProvider.keyHint,
                      "OPENAI_API_KEY",
                    ]),
                  ]
                    .filter((name) => /^[A-Z_]+$/.test(name))
                    .map((name, index) => (
                      <span key={name}>
                        {index > 0 && " / "}
                        <code>{name}</code>
                      </span>
                    ))}
                  ; в коде/логах не хранится.
                </>
              )}
            </div>

            {isCustom && (
              <Field icon="keyhole"
                label="Заголовок ключа"
                hint="Пусто = Authorization: Bearer <ключ>. Для сервисов вне OpenAI-конвенции впишите своё имя заголовка, например x-api-key"
              >
                <input
                  type="text"
                  placeholder="Authorization"
                  value={settings.rewrite_auth_header}
                  onChange={(e) => {
                    setResult(null);
                    update({ rewrite_auth_header: e.currentTarget.value });
                  }}
                />
              </Field>
            )}

            {isOpenRouter || catalog.length > 0 ? (
              <Field icon="cube"
                label="Модель"
                hint={isOpenRouter && catalog.length > 0 && settings.rewrite_model && !catalog.some(m => m.value === settings.rewrite_model)
                  ? "Выбранной модели нет в каталоге OpenRouter. Выберите другую модель."
                  : catalogNote ?? (isOpenRouter
                  ? `Встроенный список от ${openrouterCatalog.updated}. Загружаю актуальные модели и цены…`
                  : `Base URL: ${rewriteProvider.baseUrl}`)}
              >
                <div style={{ display: "grid", gap: 8, width: "100%" }}>
                  <Select
                    ariaLabel="Модель"
                    value={settings.rewrite_model}
                    onChange={(v) => {
                      setResult(null);
                      update({ rewrite_model: v });
                    }}
                    options={withCurrentOption(catalog.length ? catalog : fallbackModels, settings.rewrite_model)}
                  />
                  {isOpenRouter && (
                    <button className="btn btn-sm" type="button"
                      style={{ justifySelf: "end" }}
                      disabled={catalogLoading}
                      onClick={() => setCatalogRevision((revision) => revision + 1)}>
                      {catalogLoading ? "Загрузка…" : "Обновить список"}
                    </button>
                  )}
                </div>
              </Field>
            ) : (
              <Field icon="cube"
                label="Модель"
                hint={
                  catalogNote ??
                  (isCustom
                    ? "Идентификатор модели как его ждёт ваш сервис. После ввода ключа список читается с сервиса"
                    : `Base URL: ${rewriteProvider.baseUrl}. После ввода ключа список читается у провайдера`)
                }
              >
                {/* Не Select: список моделей у провайдеров меняется чаще релизов
                    VoxFlow. datalist даёт подсказки, но не запирает ввод. */}
                <input
                  type="text"
                  list="rewrite-model-options"
                  placeholder={rewriteProvider.models[0]?.value ?? "model-id"}
                  value={settings.rewrite_model}
                  onChange={(e) => {
                    setResult(null);
                    update({ rewrite_model: e.currentTarget.value });
                  }}
                />
                <datalist id="rewrite-model-options">
                  {rewriteProvider.models.map((model) => (
                    <option key={model.value} value={model.value}>
                      {model.label}
                    </option>
                  ))}
                </datalist>
              </Field>
            )}
            {!isLoopbackUrl(settings.rewrite_base_url) && (
              <div className="field-hint">
                Для постобработки хватает самых дешёвых моделей
                {isOpenRouter && catalog.length > 0 ? " - они в начале списка, цена за 1M токенов" : ""}: дорогие
                пишут не лучше, только медленнее и дороже. Одна диктовка на дешёвой модели
                стоит сотые доли цента.
              </div>
            )}
          </>
        )}

        {!aiOff && (
        <div className="add-row" style={{ display: "flex", alignItems: "center" }}>
          <button
            className="btn"
            onClick={onTest}
            disabled={testing || aiOff}
          >
            <Icon.Check className="ico" />
            {testing ? "Проверка…" : "Проверить"}
          </button>
          {result && (
            <span
              style={{
                fontSize: 13,
                color: result.ok ? "var(--green)" : "var(--red)",
              }}
            >
              {result.ok ? result.message || "Подключение работает" : result.message}
            </span>
          )}
        </div>
        )}
      </div>
    </>
  );

  const advanced = (
    <>
      {!aiOff && (
        <>
        <Field icon="timer"
          label="Ждать ответ нейросети, с"
          hint="Если модель не ответит, вставится текст после локальной обработки"
        >
          <input
            type="number"
            min={5}
            max={300}
            value={settings.ai_timeout_s}
            onChange={(e) => {
              const n = parseInt(e.currentTarget.value, 10);
              update({
                ai_timeout_s: Number.isFinite(n)
                  ? Math.min(300, Math.max(5, n))
                  : 20,
              });
            }}
          />
        </Field>

        <Field icon="shield-check"
          label="Защита от потери слов, %"
          hint="Если нейросеть выбросила больше слов — её ответ не используется"
        >
          <input
            type="number"
            min={0}
            max={100}
            step={5}
            value={Math.round(settings.rewrite_min_recall * 100)}
            onChange={(e) => {
              const n = parseInt(e.currentTarget.value, 10);
              update({
                rewrite_min_recall: Number.isFinite(n)
                  ? Math.min(100, Math.max(0, n)) / 100
                  : 0.9,
              });
            }}
          />
        </Field>

        <Field icon="text-align-left"
          label="Предел длины ответа, токенов"
          hint="Верхняя граница; обрезанный ответ не вставляется"
        >
          <input
            type="number"
            min={256}
            max={32768}
            step={256}
            value={settings.rewrite_max_output_tokens}
            onChange={(e) => {
              const n = parseInt(e.currentTarget.value, 10);
              update({
                rewrite_max_output_tokens: Number.isFinite(n)
                  ? Math.min(32768, Math.max(256, n))
                  : 4096,
              });
            }}
          />
        </Field>
        </>
      )}
    </>
  );

  if (part === "main") return main;
  if (part === "advanced") return advanced;
  return (
    <SectionShell embedded={embedded}>
      {!embedded && (
        <PageHead
          title="ИИ"
          desc="Подключите нейросеть для умной обработки текста и облачного распознавания."
        />
      )}
      {main}
      <div className="card">{advanced}</div>
    </SectionShell>
  );
}
