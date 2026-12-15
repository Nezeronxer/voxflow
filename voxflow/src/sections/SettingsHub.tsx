import type { ReactNode } from "react";
import { Icon, PageHead } from "../ui";
import type { Settings } from "../types";
import { egressState } from "../privacyState";
import Recognition from "./Recognition";
import Control from "./Control";
import Ai from "./Ai";
import Stt from "./Stt";
import LocalLlm from "./LocalLlm";

/**
 * Разделы названы тем, что человек ищет, а не тем, как устроен код.
 *
 * До 2.0.19 их было семь, и названия расходились с содержимым: ключ ИИ лежал в
 * «Дополнительно», облачные сервисы — в «Приватности» (то есть ровно наоборот),
 * язык распознавания редактировался и в «Основных», и в «Моделях». Пользователь
 * не нашёл поле своего ключа, хотя оно было на месте с 2.0.17.
 */
export type SettingsPageId = "dictation" | "text" | "app";

// Редко нужные настройки страницы — одним свёрнутым блоком внизу, чтобы первый
// экран показывал только то, что меняют чаще всего.
function Advanced({ children }: { children: ReactNode }) {
  return (
    <details className="card settings-advanced">
      <summary>Дополнительно</summary>
      {children}
    </details>
  );
}

export default function SettingsHub({
  page,
  settings,
  update,
  persist,
}: {
  page: SettingsPageId;
  settings: Settings;
  update: (patch: Partial<Settings>) => void;
  persist: (settings: Settings) => Promise<boolean>;
}) {
  const egress = egressState(settings);

  if (page === "text") {
    return (
      <div className="content-inner settings-flat">
        <PageHead title="Модели постобработки" desc="Выберите, как исправлять текст перед вставкой." />
        <Ai settings={settings} update={update} persist={persist} part="main" />
        <LocalLlm settings={settings} update={update} />
        <Recognition settings={settings} update={update} part="main" />
        <Advanced>
          <Recognition settings={settings} update={update} part="advanced" />
          <Ai settings={settings} update={update} persist={persist} part="advanced" />
        </Advanced>
      </div>
    );
  }

  return (
    <div className="content-inner settings-flat preferences">
      <PageHead title={page === "dictation" ? "Микрофон и клавиши" : "Настройки программы"} />
      {page === "dictation" && (
        <>
          <Control
            settings={settings}
            update={update}
            persist={persist}
            scope="dictation"
            embedded
          />
          <Stt settings={settings} update={update} persist={persist} part="main" />
          <Advanced>
            <Control
              settings={settings}
              update={update}
              persist={persist}
              scope="dictation-advanced"
              embedded
            />
            <Stt settings={settings} update={update} persist={persist} part="advanced" />
          </Advanced>
        </>
      )}

      {page === "app" && (
        <Control
          settings={settings}
          update={update}
          persist={persist}
          scope="app"
          embedded
        />
      )}
      <footer className="settings-statusbar">
        <span className={`settings-private${egress.local ? "" : " cloud"}`}>
          {egress.local ? (
            <Icon.Check className="ico" />
          ) : (
            <Icon.CloudUp className="ico" />
          )}
          {egress.summary}
        </span>
        <span>VoxFlow 3.0.0</span>
      </footer>
    </div>
  );
}
