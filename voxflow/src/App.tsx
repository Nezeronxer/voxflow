import {
  Suspense,
  lazy,
  useCallback,
  useEffect,
  useRef,
  useState,
} from "react";
import {
  checkForUpdate,
  getSettings,
  installUpdate,
  openReleaseUrl,
  saveSettings,
  subscribe,
} from "./api";
import catalog from "./asr-catalog.json";
import { modelLanguage } from "./modelsState";
import SectionIcon from "./components/SectionIcon";
import { Toast, applyTheme, normalizeTheme } from "./ui";
import FpsMeter from "./components/FpsMeter";
import type {
  Settings,
  NoModelEvent,
  ErrorEvent as VoxErrorEvent,
  NoRecogEvent,
  UpdateInfo,
  UpdateDoneEvent,
  UpdateErrorEvent,
  UpdateProgressEvent,
} from "./types";
import UpdateOverlay, { type UpdateRun } from "./components/UpdateOverlay";
import { DEFAULT_SETTINGS } from "./types";
import {
  SECRET_FIELDS,
  mergeRendererSettings,
  settingsFingerprint,
} from "./settingsSync";
import Dashboard from "./sections/Dashboard";
import type { SettingsPageId } from "./sections/SettingsHub";
import { ErrorBoundary } from "./ErrorBoundary";

const Models = lazy(() => import("./sections/Models"));
const History = lazy(() => import("./sections/History"));
const Dictionary = lazy(() => import("./sections/Dictionary"));
const SettingsHub = lazy(() => import("./sections/SettingsHub"));

export type TabId =
  | "dashboard"
  | "asr"
  | "history"
  | "dictionary"
  | "settings";

const NAV = [
  { id: "dashboard", label: "Главная" },
  { id: "asr", label: "Модели распознавания" },
  { id: "text", label: "Модели постобработки" },
  { id: "history", label: "История" },
  { id: "dictionary", label: "Словарь" },
] as const;

type Route = { tab: TabId; settingsPage?: SettingsPageId };
type Notice = {
  message: string;
  variant: "warning" | "error";
  actionLabel?: string;
  route?: Route;
  onAction?: () => void;
};

function blankUpdateRun(version: string, total: number): UpdateRun {
  return { version, phase: "download", received: 0, total, done: null, error: null };
}

function RouteFallback() {
  return (
    <div className="route-fallback" role="status" aria-label="Загрузка раздела">
      <span />
      <span />
      <span />
    </div>
  );
}

export default function App() {
  const [tab, setTab] = useState<TabId>("dashboard");
  const [settingsPage, setSettingsPage] = useState<SettingsPageId>("app");
  const [settings, setSettings] = useState<Settings>({ ...DEFAULT_SETTINGS });
  const [loaded, setLoaded] = useState(false);
  const [notice, setNotice] = useState<Notice | null>(null);
  // Идущая установка обновления: пока она есть, поверх окна — экран с
  // прогрессом. Раньше клик «Установить» молчал всё скачивание, а потом
  // приложение просто закрывалось.
  const [updateRun, setUpdateRun] = useState<UpdateRun | null>(null);

  const saveTimer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const loadedRef = useRef(false);
  const settingsRef = useRef(settings);
  settingsRef.current = settings;
  const backendSnapshotRef = useRef<Settings>({ ...DEFAULT_SETTINGS });
  const lastFromBackendRef = useRef("");
  const localEchoesRef = useRef<string[]>([]);
  const saveChainRef = useRef<Promise<unknown>>(Promise.resolve());

  const enqueueSave = useCallback((snapshot: Settings): Promise<boolean> => {
    const fingerprint = settingsFingerprint(snapshot);
    localEchoesRef.current.push(fingerprint);
    if (localEchoesRef.current.length > 12) localEchoesRef.current.shift();

    const task = saveChainRef.current.then(async () => {
      const ok = await saveSettings(snapshot);
      if (ok) {
        lastFromBackendRef.current = fingerprint;
        // Do not keep successfully persisted API keys in React state. The
        // backend reports only `configured: boolean`; empty renderer fields
        // subsequently mean "leave the stored secret unchanged".
        setSettings((current) => {
          let changed = false;
          const next = { ...current };
          for (const field of SECRET_FIELDS) {
            if (snapshot[field] && current[field] === snapshot[field]) {
              next[field] = "";
              changed = true;
            }
          }
          if (changed) settingsRef.current = next;
          return changed ? next : current;
        });
      } else {
        const index = localEchoesRef.current.indexOf(fingerprint);
        if (index >= 0) localEchoesRef.current.splice(index, 1);
        setNotice({
          message: "Не удалось сохранить настройки. Изменения оставлены на экране — повторите попытку.",
          variant: "error",
        });
      }
      return ok;
    });
    saveChainRef.current = task.catch(() => undefined);
    return task;
  }, []);

  const goTo = useCallback((route: Route) => {
    if (route.settingsPage) setSettingsPage(route.settingsPage);
    setTab(route.tab);
  }, []);

  async function handleInstallUpdate(info: UpdateInfo) {
    if (!info.auto_install) {
      const opened = await openReleaseUrl(info.release_url);
      setNotice({
        message: opened
          ? "Открыта страница релиза — установите пакет вручную."
          : "Не удалось открыть страницу релиза.",
        variant: opened ? "warning" : "error",
      });
      return;
    }
    setNotice(null);
    setUpdateRun(blankUpdateRun(info.latest_version, info.asset_size));
    const failure = await installUpdate(
      info.asset_url,
      info.asset_name,
      info.asset_size,
      info.asset_digest,
      info.latest_version,
    );
    if (failure) {
      setUpdateRun((run) => (run ? { ...run, error: failure } : run));
    }
  }

  useEffect(() => {
    const offs = [
      // Установку могут запустить и из «Основных настроек» — экран прогресса
      // поднимается от событий бэкенда, а не от того, кто нажал кнопку.
      subscribe<UpdateProgressEvent>("update:progress", (event) => {
        const p = event.payload;
        if (!p) return;
        setUpdateRun((run) => ({
          ...(run ?? blankUpdateRun(p.version, p.total)),
          phase: p.phase,
          received: p.received,
          total: p.total,
        }));
      }),
      subscribe<UpdateDoneEvent>("update:done", (event) => {
        const p = event.payload;
        setUpdateRun((run) => ({
          ...(run ?? blankUpdateRun(p?.version ?? "", 0)),
          done: p?.message || "Готово.",
        }));
      }),
      subscribe<UpdateErrorEvent>("update:error", (event) => {
        const p = event.payload;
        setUpdateRun((run) => ({
          ...(run ?? blankUpdateRun(p?.version ?? "", 0)),
          error: p?.error || "Не удалось установить обновление.",
        }));
      }),
    ];
    return () => offs.forEach((off) => off());
  }, []);

  useEffect(() => {
    let alive = true;
    void getSettings().then((initial) => {
      if (!alive) return;
      backendSnapshotRef.current = initial;
      lastFromBackendRef.current = settingsFingerprint(initial);
      settingsRef.current = initial;
      setSettings(initial);
      loadedRef.current = true;
      setLoaded(true);
    });
    return () => {
      alive = false;
    };
  }, []);

  useEffect(() => {
    return subscribe<Settings>("settings_changed", (event) => {
      if (!event.payload) return;
      const incoming = { ...DEFAULT_SETTINGS, ...event.payload };
      const fingerprint = settingsFingerprint(incoming);
      const echoIndex = localEchoesRef.current.indexOf(fingerprint);

      if (echoIndex >= 0) {
        localEchoesRef.current.splice(echoIndex, 1);
        backendSnapshotRef.current = incoming;
        lastFromBackendRef.current = fingerprint;
        return;
      }

      const merged = mergeRendererSettings(
        backendSnapshotRef.current,
        settingsRef.current,
        incoming,
        Object.keys(DEFAULT_SETTINGS),
      );
      backendSnapshotRef.current = incoming;
      lastFromBackendRef.current = fingerprint;
      settingsRef.current = merged;
      setSettings(merged);
    });
  }, []);

  useEffect(() => {
    if (!loaded) return;
    applyTheme(normalizeTheme(settings.theme));
  }, [loaded, settings.theme]);

  useEffect(() => {
    if (!loaded || !settings.auto_update_check) return;
    let alive = true;
    const timer = window.setTimeout(async () => {
      const info = await checkForUpdate();
      if (!alive || !info?.available) return;
      setNotice({
        message: `Доступно обновление VoxFlow ${info.latest_version}.`,
        variant: "warning",
        actionLabel: info.auto_install ? "Установить" : "Открыть релиз",
        onAction: () => void handleInstallUpdate(info),
      });
    }, 1600);
    return () => {
      alive = false;
      window.clearTimeout(timer);
    };
  }, [loaded, settings.auto_update_check]);

  useEffect(() => {
    const offs = [
      subscribe<NoModelEvent>("asr:fallback", (event) => {
        setNotice({message: event.payload.message, variant: "warning", actionLabel: "Модели", route: {tab: "asr"}});
      }),
      subscribe<NoModelEvent>("no_model", (event) => {
        setNotice({
          message: event.payload?.message || "Выберите локальную модель распознавания.",
          variant: "warning",
          actionLabel: "Открыть модели",
          route: { tab: "asr" },
        });
      }),
      subscribe<VoxErrorEvent>("error", (event) => {
        if (event.payload?.message) {
          setNotice({ message: event.payload.message, variant: "error" });
        }
      }),
      subscribe<NoRecogEvent>("norecog", (event) => {
        if (event.payload?.message) {
          setNotice({ message: event.payload.message, variant: "warning" });
        }
      }),
    ];
    return () => offs.forEach((off) => off());
  }, []);

  useEffect(() => {
    if (!loadedRef.current) return;
    if (saveTimer.current) clearTimeout(saveTimer.current);
    saveTimer.current = setTimeout(() => {
      const snapshot = settingsRef.current;
      if (settingsFingerprint(snapshot) === lastFromBackendRef.current) return;
      void enqueueSave(snapshot);
    }, 300);
    return () => {
      if (saveTimer.current) clearTimeout(saveTimer.current);
    };
  }, [settings, enqueueSave]);

  useEffect(() => {
    const flush = () => {
      if (!loadedRef.current) return;
      if (saveTimer.current) {
        clearTimeout(saveTimer.current);
        saveTimer.current = null;
      }
      const snapshot = settingsRef.current;
      if (settingsFingerprint(snapshot) !== lastFromBackendRef.current) {
        void enqueueSave(snapshot);
      }
    };
    const onVisibility = () => {
      if (document.visibilityState === "hidden") flush();
    };
    document.addEventListener("visibilitychange", onVisibility);
    window.addEventListener("pagehide", flush);
    return () => {
      document.removeEventListener("visibilitychange", onVisibility);
      window.removeEventListener("pagehide", flush);
    };
  }, [enqueueSave]);

  function update(patch: Partial<Settings>) {
    setSettings((previous) => {
      const next = { ...previous, ...patch };
      if (patch.language && next.local_asr_model) {
        const model = catalog.find((m) => m.name === next.local_asr_model);
        if (!model || modelLanguage(model.kind, patch.language) !== patch.language) next.local_asr_model = "";
      }
      return next;
    });
  }

  function openSettings(page: SettingsPageId) {
    setSettingsPage(page);
    setTab("settings");
  }

  return (
    <div className={`app app-v2${loaded ? " is-ready" : " is-loading"}`}>
      <FpsMeter />
      {updateRun && (
        <UpdateOverlay run={updateRun} onDismiss={() => setUpdateRun(null)} />
      )}
      {notice && (
        <div className="toast-stack">
          <Toast
            message={notice.message}
            variant={notice.variant}
            actionLabel={notice.actionLabel}
            onAction={
              notice.onAction
                ? notice.onAction
                : notice.route
                  ? () => {
                      goTo(notice.route!);
                      setNotice(null);
                    }
                  : undefined
            }
            onClose={() => setNotice(null)}
          />
        </div>
      )}

      <aside className="sidebar">
        <div className="brand">
          <div className="brand-wave" aria-hidden="true">
            {[8, 18, 28, 18, 10].map((height, index) => (
              <span key={index} style={{ height }} />
            ))}
          </div>
          <div>
            <div className="brand-name">VoxFlow <span>3.0</span></div>

          </div>
        </div>

        <nav className="nav" aria-label="Основная навигация">
          {NAV.map(({id, label}) => {
            const active = id === "text" ? tab === "settings" && settingsPage === "text" : tab === id;
            return (
              <button key={id} type="button" className={`nav-item${active ? " active" : ""}`}
                aria-current={active ? "page" : undefined}
                onClick={() => id === "text" ? openSettings("text") : setTab(id)}>
                <SectionIcon name={id} />
                <span>{label}</span>
              </button>
            );
          })}
        </nav>
        <button type="button" className={`nav-item preferences-link${tab === "settings" && settingsPage !== "text" ? " active" : ""}`}
          aria-current={tab === "settings" && settingsPage === "app" ? "page" : undefined}
          onClick={() => openSettings("app")}>
          <SectionIcon name="settings" /> Настройки
        </button>
      </aside>

      <main className="content" key={tab === "settings" ? settingsPage : tab}>
        <ErrorBoundary>
          <Suspense fallback={<RouteFallback />}>
            <div className="tab-fade">
              {tab === "dashboard" && (
                <Dashboard settings={settings} onOpenSettings={openSettings} onOpenTab={setTab} />
              )}
              {tab === "asr" && <Models settings={settings} update={update} />}
              {tab === "history" && <History />}
              {tab === "dictionary" && <Dictionary settings={settings} update={update} />}
              {tab === "settings" && (
                <SettingsHub
                  page={settingsPage}
                  settings={settings}
                  update={update}
                  persist={enqueueSave}
                />
              )}
            </div>
          </Suspense>
        </ErrorBoundary>
      </main>
    </div>
  );
}
