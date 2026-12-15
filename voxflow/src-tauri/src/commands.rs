//! IPC-команды для фронтенда + общее состояние приложения.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;

use parking_lot::Mutex;
use rusqlite::{params, Connection};
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, State};

use crate::db;
use crate::engine::{EngineCmd, EngineHandle};
use crate::models;
use crate::settings::{self, Settings};

/// Чек-итемы подменю «Язык» в трее (Авто/Русский/English). Клоны живут здесь,
/// чтобы save_settings синхронизировал галки при ЛЮБОМ источнике смены языка
/// (UI и трей идут через один путь). tauri 2 делегирует мутации меню на главный
/// поток — хранить и дёргать из команд безопасно.
pub struct LangMenu {
    pub auto: tauri::menu::CheckMenuItem<tauri::Wry>,
    pub ru: tauri::menu::CheckMenuItem<tauri::Wry>,
    pub en: tauri::menu::CheckMenuItem<tauri::Wry>,
}

impl LangMenu {
    /// Привести галки к актуальному языку настроек ("auto" | "ru" | "en").
    pub fn sync(&self, lang: &str) {
        let _ = self.auto.set_checked(lang == "auto");
        let _ = self.ru.set_checked(lang == "ru");
        let _ = self.en.set_checked(lang == "en");
    }
}

pub type OverlayHitRect = Option<(f64, f64, f64, f64)>;

/// Состояние, разделяемое между командами, движком и хоткеем.
pub struct AppState {
    pub db: Arc<Mutex<Connection>>,
    pub settings: Arc<Mutex<Settings>>,
    pub engine: EngineHandle,
    pub engine_tx: Mutex<Sender<EngineCmd>>,
    pub recording: Arc<AtomicBool>,
    /// Пока UI захватывает новое назначение, глобальный listener не должен
    /// запускать старое действие на ту же физическую клавишу.
    pub hotkey_capture_active: Arc<AtomicBool>,
    /// Прямоугольник пилюли внутри overlay-окна (CSS px: x,y,w,h) — зона, где
    /// окно должно ловить мышь. Вне её окно click-through (фуллскрин-приложения
    /// под оверлеем остаются кликабельными). Обновляет фронт (overlay_hit).
    pub overlay_hit: Arc<Mutex<OverlayHitRect>>,
    /// Устойчивый якорь плашки (центр X, нижняя грань) в физических px.
    /// Смена режима меняет размер окна, и позицию НЕЛЬЗЯ считать цепочкой от
    /// предыдущей: `(old_w - new_w) / 2` — целочисленное деление, и при нечётной
    /// разнице каждый переход терял по половине пикселя в одну сторону. При
    /// `overlay_scale != 1.0` ширины становятся нечётными, и плашка уезжала
    /// ровно на 1 px за диктовку (см. overlay_box_position).
    pub overlay_anchor: Mutex<Option<(i32, i32)>>,
    /// Подменю «Язык» трея; None до build_tray. Синхронизируется в save_settings.
    pub lang_menu: Mutex<Option<LangMenu>>,
}

type R<T> = Result<T, String>;
fn err<E: std::fmt::Display>(x: E) -> String {
    x.to_string()
}

// ─────────────────────────── Настройки ───────────────────────────

#[tauri::command]
pub fn get_settings(state: State<AppState>) -> Settings {
    state.settings.lock().clone().redacted_for_renderer()
}

#[derive(Serialize, Clone)]
pub struct SecretStatus {
    pub ai_api_key: bool,
    pub oai_stt_key: bool,
    pub deepgram_key: bool,
    pub rewrite_key: bool,
}

impl SecretStatus {
    fn from_settings(settings: &Settings) -> Self {
        Self {
            ai_api_key: !settings.ai_api_key.trim().is_empty(),
            oai_stt_key: !settings.oai_stt_key.trim().is_empty(),
            deepgram_key: !settings.deepgram_key.trim().is_empty(),
            rewrite_key: !settings.rewrite_key.trim().is_empty(),
        }
    }
}

#[tauri::command]
pub fn get_secret_status(state: State<AppState>) -> SecretStatus {
    SecretStatus::from_settings(&state.settings.lock())
}

/// Explicit secret removal. Empty values in `save_settings` intentionally mean
/// "keep the existing secret" so redacted renderer snapshots are safe; deletion
/// therefore needs its own unambiguous command.
#[tauri::command]
pub fn clear_secret(app: AppHandle, state: State<AppState>, secret: String) -> R<SecretStatus> {
    let mut next = state.settings.lock().clone();
    match secret.as_str() {
        "ai_api_key" => next.ai_api_key.clear(),
        "oai_stt_key" => next.oai_stt_key.clear(),
        "deepgram_key" => next.deepgram_key.clear(),
        "rewrite_key" => next.rewrite_key.clear(),
        _ => return Err("unknown secret field".into()),
    }

    {
        let conn = state.db.lock();
        settings::save(&conn, &next).map_err(err)?;
    }
    *state.settings.lock() = next.clone();
    let status = SecretStatus::from_settings(&next);
    if let Err(error) = app.emit("secret_status", status.clone()) {
        log::warn!("secret_status не разослался: {error}");
    }
    Ok(status)
}

#[tauri::command]
pub fn save_settings(app: AppHandle, state: State<AppState>, mut settings: Settings) -> R<()> {
    settings.normalize_user_values();
    crate::hotkey::validate_bindings(&settings)?;
    crate::paths::set_gpu_mode(&settings.gpu_mode);
    let previous = state.settings.lock().clone();
    if settings.proxy_url != previous.proxy_url
        && !crate::net::valid_proxy_address(&settings.proxy_url)
    {
        return Err(
            "Проверьте адрес прокси или оставьте поле пустым для системного подключения.".into(),
        );
    }
    settings.preserve_empty_secrets_from(&previous);
    apply_autostart(&app, settings.autostart);
    // Сначала ПИШЕМ в БД и только при успехе обновляем снимок в памяти — чтобы
    // провал записи был виден во фронте (B4), а не проглатывался молча.
    {
        let conn = state.db.lock();
        settings::save(&conn, &settings).map_err(err)?;
    }
    // Галки подменю «Язык» в трее — единая точка синхронизации (и UI, и трей
    // проходят через save_settings).
    if let Some(menu) = state.lang_menu.lock().as_ref() {
        menu.sync(&settings.language);
    }
    // Переключение модели и числа потоков тоже требует прогрева.
    let asr_changed = {
        let mut cur = state.settings.lock();
        let changed = cur.language != settings.language
            || cur.local_asr_model != settings.local_asr_model
            || cur.threads != settings.threads;
        *cur = settings.clone();
        changed
    };
    // Рассылаем актуальные настройки всем окнам (settings_changed): главное окно
    // живёт спрятанным (hide, React смонтирован) с устаревшим снапшотом и без
    // этого события откатывало бы смену языка из трея своим безусловным flush'ем
    // на visibilitychange (lost update).
    if let Err(e) = app.emit("settings_changed", settings.clone().redacted_for_renderer()) {
        log::warn!("settings_changed не разослалось: {e}");
    }
    if let Err(e) = app.emit("secret_status", SecretStatus::from_settings(&settings)) {
        log::warn!("secret_status не разослался: {e}");
    }
    // Встроенный ИИ: смена модели, режима GPU или выключение бэкенда —
    // сервер перезапустится под новые настройки при следующем запросе, а
    // выключенный или сменённый — выгружаем сразу, чтобы не держать память.
    if previous.ai_backend == "builtin"
        && (settings.ai_backend != "builtin"
            || settings.builtin_llm_model != previous.builtin_llm_model
            || settings.gpu_mode != previous.gpu_mode)
    {
        crate::local_llm::stop();
    }
    if settings.ai_backend == "builtin" && previous.ai_backend != "builtin" {
        crate::local_llm::warmup(&settings);
    }
    crate::ollama::set_keep_alive(&settings);
    // Ollama (D-044): модель держится в памяти, поэтому прежнюю выгружаем,
    // а новую греем сразу - первая диктовка не ждёт загрузку.
    let ollama_changed = settings.ai_backend != previous.ai_backend
        || settings.ollama_model != previous.ollama_model
        || settings.ollama_url != previous.ollama_url;
    if ollama_changed {
        if previous.ai_backend == "ollama" {
            let (url, model) = (previous.ollama_url.clone(), previous.ollama_model.clone());
            let _ = std::thread::Builder::new()
                .name("voxflow-ollama-unload".into())
                .spawn(move || crate::ollama::unload(&url, &model));
        }
        crate::ollama::warmup(&settings);
    }
    // Язык сменился → фоновый прогрев движка под новые настройки: без него первый
    // Start после переключения на en/auto синхронно грузит ~650 МБ Parakeet и
    // подвешивает начало диктовки на секунды.
    if asr_changed {
        if let Err(e) = state.engine_tx.lock().send(EngineCmd::Warmup) {
            log::warn!("warmup после смены языка не отправился: {e}");
        }
    }
    // Модель, ставшая ненужной после смены языка, освобождает память (D-053).
    if asr_changed {
        if let Err(e) = state
            .engine_tx
            .lock()
            .send(EngineCmd::Release(crate::engine::ReleaseTarget::Unneeded))
        {
            log::warn!("выгрузка ненужных моделей не отправилась: {e}");
        }
    }
    // Сменился язык - подобрать уже установленную модель под маршрут
    // (D-042), качать только если для него нет ни одной.
    // Сменился ИИ-бэкенд - подобрать установленную локальную модель (D-043).
    if settings.ai_backend != previous.ai_backend {
        crate::local_ai::spawn_adopt_installed(app.clone(), settings.clone());
    }
    if previous.language != settings.language {
        models::ensure_default_models(app, &settings);
    }
    Ok(())
}

#[tauri::command]
pub fn set_hotkey_capture_active(state: State<AppState>, active: bool) {
    state.hotkey_capture_active.store(active, Ordering::SeqCst);
}

fn apply_autostart(app: &AppHandle, on: bool) {
    use tauri_plugin_autostart::ManagerExt;
    let m = app.autolaunch();
    match if on { m.enable() } else { m.disable() } {
        Ok(_) => log::info!("autostart set to {on}"),
        Err(e) => log::error!("autostart set {on} failed: {e}"),
    }
}

// ─────────────────────────── Аудио / модели ───────────────────────────

#[tauri::command]
pub fn list_audio_devices() -> Vec<String> {
    crate::audio::list_input_devices()
}

#[tauri::command]
pub fn list_models(state: State<AppState>) -> Vec<models::ModelInfo> {
    let s = state.settings.lock().clone();
    let mut list = models::list();
    mark_in_use(
        &mut list,
        &s,
        crate::parakeet::dir_ready(&crate::paths::parakeet_dir()),
        models::gigaam_variant(),
    );
    list
}

/// Пометить модели, нужные при текущих настройках (D-053). Правила маршрута -
/// в `engine::models_in_use`.
fn mark_in_use(
    list: &mut [models::ModelInfo],
    s: &Settings,
    parakeet_ready: bool,
    variant: Option<models::GigaVariant>,
) {
    let used = crate::engine::models_in_use(s, parakeet_ready, variant);
    for m in list.iter_mut() {
        m.in_use = m.installed && used.contains(&m.name);
    }
}

/// Куда кладутся модели. UI показывает путь и открывает папку — иначе
/// «где вообще лежат модели» выясняется только из исходников.
#[tauri::command]
pub fn models_dir() -> String {
    crate::paths::models_dir().to_string_lossy().into_owned()
}

#[tauri::command]
pub fn download_model(app: AppHandle, state: State<AppState>, name: String) -> R<()> {
    let proxy = state.settings.lock().proxy_url.clone();
    models::start_download(app, name, proxy).map_err(err)
}

#[tauri::command]
pub fn cancel_model_download(name: String) {
    models::cancel_download(&name);
}

#[tauri::command]
pub fn delete_model(state: State<AppState>, name: String) -> R<()> {
    if state.settings.lock().local_asr_model == name {
        return Err("Перед удалением выберите другую модель или автоматический режим".into());
    }
    models::delete(&name).map_err(err)?;
    // Удалённая с диска модель уходит и из памяти, как только диктовка её отпустит.
    if let Err(e) =
        state
            .engine_tx
            .lock()
            .send(EngineCmd::Release(crate::engine::ReleaseTarget::Model(
                name,
            )))
    {
        log::warn!("выгрузка удалённой модели не отправилась: {e}");
    }
    Ok(())
}

// ─────────────────────────── Диктовка ───────────────────────────

#[tauri::command]
pub fn permissions_status() -> crate::macos_permissions::PermissionsReport {
    crate::macos_permissions::report()
}

#[tauri::command]
pub fn permission_request(kind: String) -> R<()> {
    crate::macos_permissions::request(&kind)
}

#[tauri::command]
pub fn toggle_dictation(state: State<AppState>) -> R<()> {
    state.engine_tx.lock().send(EngineCmd::Toggle).map_err(err)
}

#[tauri::command]
pub fn overlay_click(_app: AppHandle, state: State<AppState>) -> R<()> {
    #[cfg(target_os = "macos")]
    {
        if !crate::macos_permissions::post_event_allowed() {
            crate::engine::dbg_log("permissions: overlay click opened Accessibility");
            crate::macos_permissions::request_post_event_once();
            crate::macos_permissions::open_accessibility_settings();
            let _ = _app.emit(
                "error",
                serde_json::json!({
                    "message": "Разрешите VoxFlow в macOS Privacy & Security -> Accessibility, чтобы панель могла вставлять текст"
                }),
            );
            return Ok(());
        }
    }

    state.engine_tx.lock().send(EngineCmd::Toggle).map_err(err)
}

#[tauri::command]
pub fn is_recording(state: State<AppState>) -> bool {
    state.recording.load(std::sync::atomic::Ordering::SeqCst)
}

// ─────────────────────────── Статистика / история ───────────────────────────

#[derive(Serialize)]
pub struct Stats {
    total_words: i64,
    total_sessions: i64,
    today_words: i64,
    streak_days: i64,
    apps_count: i64,
}

#[tauri::command]
pub fn get_stats(state: State<AppState>) -> Stats {
    let conn = state.db.lock();
    let total_words = conn
        .query_row("SELECT COALESCE(SUM(words),0) FROM stats", [], |r| r.get(0))
        .unwrap_or(0);
    let total_sessions = conn
        .query_row("SELECT COALESCE(SUM(sessions),0) FROM stats", [], |r| {
            r.get(0)
        })
        .unwrap_or(0);
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let today_words = conn
        .query_row(
            "SELECT COALESCE(words,0) FROM stats WHERE day=?1",
            [today],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let apps_count = conn
        .query_row(
            "SELECT COUNT(DISTINCT app) FROM history WHERE app<>''",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let streak_days = compute_streak(&conn);
    Stats {
        total_words,
        total_sessions,
        today_words,
        streak_days,
        apps_count,
    }
}

fn compute_streak(conn: &Connection) -> i64 {
    let mut streak = 0i64;
    let mut day = chrono::Local::now().date_naive();
    loop {
        let ds = day.format("%Y-%m-%d").to_string();
        let cnt: i64 = conn
            .query_row(
                "SELECT COALESCE(sessions,0) FROM stats WHERE day=?1",
                [ds],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if cnt > 0 {
            streak += 1;
            match day.pred_opt() {
                Some(d) => day = d,
                None => break,
            }
            if streak > 3650 {
                break;
            }
        } else {
            break;
        }
    }
    streak
}

#[derive(Serialize)]
pub struct HistoryItem {
    ts: String,
    text: String,
    app: String,
    words: i64,
}

#[tauri::command]
pub fn get_history(state: State<AppState>, limit: u32) -> Vec<HistoryItem> {
    let conn = state.db.lock();
    let mut out = Vec::new();
    if let Ok(mut stmt) =
        conn.prepare("SELECT ts,text,app,words FROM history ORDER BY id DESC LIMIT ?1")
    {
        if let Ok(rows) = stmt.query_map([limit], |r| {
            Ok(HistoryItem {
                ts: r.get(0)?,
                text: r.get(1)?,
                app: r.get(2)?,
                words: r.get(3)?,
            })
        }) {
            out.extend(rows.flatten());
        }
    }
    out
}

// ─────────────────────────── Словарь ───────────────────────────

#[derive(Serialize)]
pub struct DictItem {
    id: i64,
    term: String,
    replacement: String,
}

#[tauri::command]
pub fn dictionary_list(state: State<AppState>) -> Vec<DictItem> {
    let conn = state.db.lock();
    let mut out = Vec::new();
    if let Ok(mut stmt) = conn.prepare("SELECT id,term,replacement FROM dictionary ORDER BY id") {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok(DictItem {
                id: r.get(0)?,
                term: r.get(1)?,
                replacement: r.get(2)?,
            })
        }) {
            out.extend(rows.flatten());
        }
    }
    out
}

#[tauri::command]
pub fn dictionary_upsert(
    state: State<AppState>,
    id: Option<i64>,
    term: String,
    replacement: String,
) -> R<()> {
    let conn = state.db.lock();
    db::upsert_dictionary(&conn, id, &term, &replacement).map_err(err)?;
    Ok(())
}

#[tauri::command]
pub fn dictionary_delete(state: State<AppState>, id: i64) -> R<()> {
    state
        .db
        .lock()
        .execute("DELETE FROM dictionary WHERE id=?1", [id])
        .map_err(err)?;
    Ok(())
}

// ─────────────────────────── Сниппеты ───────────────────────────

#[derive(Serialize)]
pub struct SnippetItem {
    id: i64,
    trigger: String,
    content: String,
    is_template: bool,
}

#[tauri::command]
pub fn snippet_list(state: State<AppState>) -> Vec<SnippetItem> {
    let conn = state.db.lock();
    let mut out = Vec::new();
    if let Ok(mut stmt) =
        conn.prepare("SELECT id,trigger,content,is_template FROM snippets ORDER BY id")
    {
        if let Ok(rows) = stmt.query_map([], |r| {
            let is_t: i64 = r.get(3)?;
            Ok(SnippetItem {
                id: r.get(0)?,
                trigger: r.get(1)?,
                content: r.get(2)?,
                is_template: is_t != 0,
            })
        }) {
            out.extend(rows.flatten());
        }
    }
    out
}

#[tauri::command]
pub fn snippet_upsert(
    state: State<AppState>,
    id: Option<i64>,
    trigger: String,
    content: String,
    is_template: bool,
) -> R<()> {
    let conn = state.db.lock();
    db::upsert_snippet(&conn, id, &trigger, &content, is_template).map_err(err)?;
    Ok(())
}

#[tauri::command]
pub fn snippet_delete(state: State<AppState>, id: i64) -> R<()> {
    state
        .db
        .lock()
        .execute("DELETE FROM snippets WHERE id=?1", [id])
        .map_err(err)?;
    Ok(())
}

// ─────────────────────────── Окно ───────────────────────────

#[tauri::command]
pub fn show_main_window(app: AppHandle) -> R<()> {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
    Ok(())
}

// ─────────────────────────── ИИ / исправления ───────────────────────────

/// Активное окно для главного экрана: только имя, на обработку не влияет (D-046).
#[derive(Serialize)]
pub struct ActiveAppContext {
    exe: String,
    title: String,
}

#[tauri::command]
pub fn active_app_context() -> ActiveAppContext {
    let actx = crate::app_context::detect();
    ActiveAppContext {
        exe: actx.exe,
        title: actx.title,
    }
}

#[derive(Serialize)]
pub struct AiTestResult {
    ok: bool,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    models: Option<Vec<crate::rewrite::ModelOption>>,
}

fn ai_test_plain(ok: bool, message: impl Into<String>) -> AiTestResult {
    AiTestResult {
        ok,
        message: message.into(),
        models: None,
    }
}

#[tauri::command]
pub fn ai_test(state: State<AppState>) -> AiTestResult {
    let (settings, backend, key, model, ollama_url, ollama_model) = {
        let s = state.settings.lock();
        (
            s.clone(),
            s.ai_backend.clone(),
            s.ai_api_key.clone(),
            s.ai_model.clone(),
            s.ollama_url.clone(),
            s.ollama_model.clone(),
        )
    };
    match backend.as_str() {
        "builtin" => {
            if !crate::local_llm::model_installed(&settings.builtin_llm_model) {
                return ai_test_plain(
                    false,
                    "Модель не скачана — нажмите «Скачать» в разделе «Локальный ИИ»",
                );
            }
            match crate::local_llm::ping(&settings) {
                Ok(t) => ai_test_plain(true, format!("Локальная модель отвечает: {t}")),
                Err(e) => ai_test_plain(false, format!("Ошибка: {e}")),
            }
        }
        "gemini" => {
            if key.trim().is_empty() {
                return ai_test_plain(false, "Введите API-ключ");
            }
            match crate::gemini::refine(
                &key,
                &model,
                "Ответь ровно одним словом.",
                "Напиши: ОК",
                settings.backend_timeout_s(false),
                settings.rewrite_max_output_tokens,
            ) {
                Ok(t) => ai_test_plain(true, format!("Gemini отвечает: {}", t.trim())),
                Err(e) => ai_test_plain(false, format!("Ошибка: {e}")),
            }
        }
        "ollama" => {
            // Сначала проверяем, что Ollama запущена и нужная модель скачана,
            // затем делаем «ОК»-пробу. Имена моделей бывают с тегом ("qwen3:4b"),
            // поэтому принимаем и точное совпадение, и префикс с двоеточием.
            match crate::ollama::list_models(&ollama_url) {
                Err(e) => ai_test_plain(
                    false,
                    format!("Локальный сервер ИИ не отвечает ({ollama_url}). {e}"),
                ),
                Ok(models)
                    if !models.iter().any(|m| {
                        m == &ollama_model || m.starts_with(&format!("{ollama_model}:"))
                    }) =>
                {
                    ai_test_plain(
                        false,
                        format!("Модель '{ollama_model}' не установлена на локальном сервере ИИ"),
                    )
                }
                Ok(_) => match crate::ollama::refine(
                    &ollama_url,
                    &ollama_model,
                    "Ответь ровно одним словом.",
                    "Напиши: ОК",
                    settings.backend_timeout_s(crate::net::is_loopback_base_url(&ollama_url)),
                ) {
                    Ok(t) => ai_test_plain(true, format!("Локальный ИИ отвечает: {}", t.trim())),
                    Err(e) => ai_test_plain(false, format!("Ошибка: {e}")),
                },
            }
        }
        "openai_compat" => {
            if crate::rewrite::is_openrouter_base(&settings.rewrite_base_url) {
                return match crate::rewrite::openrouter_models(&settings) {
                    Ok(models) if models.is_empty() => ai_test_plain(
                        false,
                        "OpenRouter ключ принят, но текстовые модели не найдены",
                    ),
                    Ok(models) => {
                        // Каталог по ключу - ещё не ответ модели: выбранную проверяем
                        // настоящим запросом, иначе «ок» при модели без доступа.
                        let checked = if crate::rewrite::configured(&settings) {
                            match crate::rewrite::ping(&settings) {
                                Ok(_) => format!(", {} отвечает", settings.rewrite_model.trim()),
                                Err(e) => {
                                    return AiTestResult {
                                        ok: false,
                                        message: format!("Ошибка модели: {e}"),
                                        models: Some(models),
                                    }
                                }
                            }
                        } else {
                            String::new()
                        };
                        AiTestResult {
                            ok: true,
                            message: format!("OpenRouter: моделей {}{checked}", models.len()),
                            models: Some(models),
                        }
                    }
                    Err(e) => ai_test_plain(false, format!("Ошибка: {e}")),
                };
            }
            if !crate::rewrite::configured(&settings) {
                return ai_test_plain(false, "Заполните Base URL и модель rewrite");
            }
            match crate::rewrite::ping(&settings) {
                Ok(t) => ai_test_plain(true, format!("Rewrite отвечает: {}", t.trim())),
                Err(e) => ai_test_plain(false, format!("Ошибка: {e}")),
            }
        }
        _ => ai_test_plain(false, "Движок ИИ выключен"),
    }
}

/// Каталог моделей выбранного бэкенда по сохранённому ключу. Зовётся с фронта
/// сразу после ввода ключа: человек должен выбирать модель из того, что ему
/// реально доступно, а не вписывать идентификатор по памяти. Ошибка
/// отображается на фронте с возможностью повторить загрузку.
///
/// Асинхронная и с `spawn_blocking`: синхронные команды Tauri выполняются на
/// UI-потоке, а фронт зовёт эту сам после каждой паузы в наборе ключа —
/// медленный провайдер (curl до 15–25 с) замораживал бы всё окно.
#[tauri::command]
pub async fn ai_list_models(state: State<'_, AppState>) -> R<Vec<crate::rewrite::ModelOption>> {
    let settings = state.settings.lock().clone();
    tauri::async_runtime::spawn_blocking(move || list_models_for(&settings))
        .await
        .map_err(err)?
}

fn list_models_for(settings: &crate::settings::Settings) -> R<Vec<crate::rewrite::ModelOption>> {
    match settings.ai_backend.as_str() {
        "gemini" => {
            let key = settings.ai_api_key.trim().to_string();
            if key.is_empty() {
                return Err("Введите API-ключ".into());
            }
            crate::gemini::list_models(&key, &settings.proxy_url).map_err(err)
        }
        "ollama" => crate::ollama::list_models(&settings.ollama_url)
            .map(|names| {
                names
                    .into_iter()
                    .map(|name| crate::rewrite::ModelOption {
                        label: name.clone(),
                        value: name,
                    })
                    .collect()
            })
            .map_err(err),
        "openai_compat" => {
            if crate::rewrite::is_openrouter_base(&settings.rewrite_base_url) {
                return crate::rewrite::openrouter_catalog(settings).map_err(err);
            }
            crate::rewrite::list_models(settings).map_err(err)
        }
        _ => Err("Движок ИИ выключен".into()),
    }
}

#[derive(Serialize)]
pub struct TransformResult {
    ok: bool,
    text: String,
    message: String,
}

const PROMPT_REWRITE_SYSTEM: &str = "Ты — редактор промптов для нейросетей. \
Перерабатывай исходный промпт строго по инструкции пользователя. \
Сохраняй исходный смысл, язык и важные детали. \
Не добавляй новые цели, ограничения или факты, которых нет в исходном промпте или инструкции. \
Верни только финальный переработанный промпт без пояснений.";

fn build_prompt_rewrite_request(
    original_prompt: &str,
    voice_instruction: &str,
) -> Result<(&'static str, String), String> {
    let original = original_prompt.trim();
    if original.is_empty() {
        return Err("Сначала напишите базовый prompt для переработки".into());
    }
    let instruction = voice_instruction.trim();
    if instruction.is_empty() {
        return Err("Сначала продиктуйте или введите инструкцию для переработки prompt".into());
    }
    let user = format!(
        "Исходный промпт пользователя:\n{original}\n\n\
         Голосовая инструкция пользователя:\n{instruction}\n\n\
         Задача:\n\
         Переработай исходный промпт строго с учетом голосовой инструкции.\n\
         Сохрани исходный смысл.\n\
         Сделай результат ясным, структурированным и готовым для отправки в нейросеть.\n\
         Не добавляй новые цели или ограничения, которых нет в исходном промпте или голосовой инструкции.\n\
         Верни только финальный переработанный промпт без пояснений."
    );
    Ok((PROMPT_REWRITE_SYSTEM, user))
}

#[tauri::command]
pub fn rewrite_prompt_with_instruction(
    state: State<AppState>,
    original_prompt: String,
    voice_instruction: String,
) -> TransformResult {
    let (system, user) = match build_prompt_rewrite_request(&original_prompt, &voice_instruction) {
        Ok(v) => v,
        Err(message) => {
            return TransformResult {
                ok: false,
                text: String::new(),
                message,
            };
        }
    };

    let s = state.settings.lock().clone();
    if s.ai_backend == "off" {
        return TransformResult {
            ok: false,
            text: String::new(),
            message: "Включите ИИ-бэкенд для голосовой переработки prompt".into(),
        };
    }

    let result = if s.ai_backend == "builtin" && crate::local_llm::configured(&s) {
        crate::local_llm::refine(&s, system, &user)
    } else if s.ai_backend == "gemini" && crate::gemini::available(&s.ai_api_key) {
        crate::gemini::refine(
            &s.ai_api_key,
            &s.ai_model,
            system,
            &user,
            s.backend_timeout_s(false),
            s.rewrite_max_output_tokens,
        )
    } else if s.ai_backend == "openai_compat" && crate::rewrite::configured(&s) {
        crate::rewrite::refine(&s, system, &user)
    } else if s.ai_backend == "ollama" && crate::ollama::configured(&s.ollama_url) {
        crate::ollama::refine(
            &s.ollama_url,
            &s.ollama_model,
            system,
            &user,
            s.backend_timeout_s(crate::net::is_loopback_base_url(&s.ollama_url)),
        )
    } else {
        Err(anyhow::anyhow!("выбранный ИИ-бэкенд не настроен"))
    };

    match result {
        // Переработка промпта меняет формулировки намеренно, поэтому recall не
        // требуем — но раздутый/обрезанный ответ затирать исходник не должен.
        Ok(out)
            if !out.trim().is_empty() && !crate::engine::rewrite_is_grounded(&user, &out, 0.0) =>
        {
            TransformResult {
                ok: false,
                text: String::new(),
                message: "ИИ вернул ответ, не похожий на переработанный prompt".into(),
            }
        }
        Ok(out) if !out.trim().is_empty() => TransformResult {
            ok: true,
            text: out.trim().to_string(),
            message: "Готово".into(),
        },
        Ok(_) => TransformResult {
            ok: false,
            text: String::new(),
            message: "ИИ вернул пустой prompt".into(),
        },
        Err(e) => TransformResult {
            ok: false,
            text: String::new(),
            message: format!("Ошибка переработки prompt: {e}"),
        },
    }
}

#[tauri::command]
pub fn transform_text(state: State<AppState>, text: String, transform: String) -> TransformResult {
    let input = text.trim();
    if input.is_empty() {
        return TransformResult {
            ok: false,
            text: String::new(),
            message: "Введите текст для преобразования".into(),
        };
    }

    let transform_label = match transform.as_str() {
        "shorten" => "Сделай текст короче, сохрани смысл и язык.",
        "fix" => "Исправь ошибки, пунктуацию и капитализацию. Не добавляй новых фактов.",
        "prompt" => {
            "Преврати диктовку в ясный промпт для нейросети: действие, контекст, требования к результату и ограничения."
        }
        "formal" => "Перепиши текст деловым стилем, сохрани смысл и язык.",
        _ => "Аккуратно улучши текст, сохрани смысл и язык.",
    };

    let s = state.settings.lock().clone();
    if s.ai_backend == "off" {
        return TransformResult {
            ok: false,
            text: String::new(),
            message: "Включите ИИ-бэкенд для transforms".into(),
        };
    }
    // «Сократить», «в промпт» и смена стиля меняют формулировки по заданию
    // пользователя — recall там не требуем. «Исправить» и «улучшить» обязаны
    // сохранить содержание: там ответ затирает текст пользователя.
    let min_recall = match transform.as_str() {
        "shorten" | "prompt" | "formal" => 0.0,
        _ => s.rewrite_min_recall,
    };

    let user =
        format!("[ПРИЛОЖЕНИЕ]: VoxFlow Scratchpad\n[ЗАДАЧА]: {transform_label}\n[ТЕКСТ]: {input}");

    let result = if s.ai_backend == "builtin" && crate::local_llm::configured(&s) {
        crate::local_llm::refine(&s, crate::ollama::SYSTEM_PROMPT, &user)
    } else if s.ai_backend == "gemini" && crate::gemini::available(&s.ai_api_key) {
        crate::gemini::refine(
            &s.ai_api_key,
            &s.ai_model,
            "Верни только готовый преобразованный текст, без комментариев.",
            &user,
            s.backend_timeout_s(false),
            s.rewrite_max_output_tokens,
        )
    } else if s.ai_backend == "openai_compat" && crate::rewrite::configured(&s) {
        crate::rewrite::refine(&s, crate::ollama::SYSTEM_PROMPT, &user)
    } else if s.ai_backend == "ollama" && crate::ollama::configured(&s.ollama_url) {
        crate::ollama::refine(
            &s.ollama_url,
            &s.ollama_model,
            crate::ollama::SYSTEM_PROMPT,
            &user,
            s.backend_timeout_s(crate::net::is_loopback_base_url(&s.ollama_url)),
        )
    } else {
        Err(anyhow::anyhow!("выбранный ИИ-бэкенд не настроен"))
    };

    match result {
        // Сравниваем с исходным текстом пользователя, а не с payload: результат
        // затирает выделение, и потерянные слова уже не вернуть.
        Ok(out) if !crate::engine::rewrite_is_grounded(input, out.trim(), min_recall) => {
            TransformResult {
                ok: false,
                text: String::new(),
                message: "ИИ потерял часть текста — преобразование отменено".into(),
            }
        }
        Ok(out) => TransformResult {
            ok: true,
            text: out.trim().to_string(),
            message: "Готово".into(),
        },
        Err(e) => TransformResult {
            ok: false,
            text: String::new(),
            message: format!("Ошибка transform: {e}"),
        },
    }
}

/// Проба облачного STT: шлёт короткий WAV-тишины (0.4 c) выбранному провайдеру и
/// возвращает человеко-читаемый русский результат. Ключ нигде не печатается.
///
/// Мьютекс настроек НЕ удерживается через сетевой вызов: снимаем клон под локом,
/// затем отпускаем — curl ходит уже без блокировки общего состояния.
#[tauri::command]
pub async fn stt_test(state: State<'_, AppState>) -> Result<String, String> {
    let s = state.settings.lock().clone();

    // Локальный провайдер облачную пробу не имеет смысла — сообщаем явно.
    if s.stt_provider != "openai_compat" && s.stt_provider != "deepgram" {
        return Ok(format!(
            "провайдер «{}» — не облачный (нечего проверять)",
            s.stt_provider
        ));
    }

    // Маленький тестовый WAV: 0.4 c тишины (16к * 0.4 = 6400 сэмплов).
    let wav = crate::paths::TempFileGuard::new(crate::paths::unique_tmp_path("stt_test", "wav"));
    if let Err(e) = crate::audio::write_wav_16k_mono(wav.path(), &vec![0.0f32; 6400]) {
        return Err(format!("не удалось создать тестовый WAV: {e}"));
    }

    let provider = s.stt_provider.clone();
    match crate::cloud_stt::transcribe(&s, wav.path()) {
        Ok(_) => Ok(format!("ок: {provider} ответил")),
        Err(e) => {
            // Классифицируем ошибку в русскую строку, БЕЗ ключа в тексте.
            let msg = e.to_string();
            let low = msg.to_lowercase();
            if low.contains("ключ не задан") {
                Ok("ключ не задан".into())
            } else if low.contains("401")
                || low.contains("403")
                || low.contains("unauthorized")
                || low.contains("forbidden")
                || low.contains("invalid_auth")
                || low.contains("invalid api")
                || low.contains("invalid_api")
                || low.contains("incorrect api")
                || low.contains("api key")
                || low.contains("credential")
                || low.contains("authentication")
            {
                Ok("неверный ключ (401/403)".into())
            } else {
                // Прочее (сеть/прокси/таймаут/не-JSON) — единый человекочитаемый исход.
                Ok(format!("сеть/прокси недоступны: {msg}"))
            }
        }
    }
}

// ─────────────────────────── Локальный ИИ ───────────────────────────

#[derive(Serialize)]
pub struct LocalAiState {
    #[serde(flatten)]
    detection: crate::local_ai::Detection,
    /// Что предлагаем включить; `null` — предлагать нечего.
    suggestion: Option<crate::local_ai::Suggestion>,
}

/// Опросить локальные порты и посчитать ряд моделей под эту машину.
#[tauri::command]
pub fn local_ai_detect(state: State<AppState>) -> LocalAiState {
    let detection = crate::local_ai::detect();
    let suggestion = {
        let s = state.settings.lock();
        crate::local_ai::suggest(&detection, &s)
    };
    LocalAiState {
        detection,
        suggestion,
    }
}

// «Оставить» и «Выключить» отдельными командами не сделаны намеренно: это
// обычная запись настроек, и фронт делает её тем же `update`, что и любое другое
// поле. Второй путь к тем же полям пришлось бы держать синхронным с первым.

/// Скачать модель через Ollama. Прогресс уходит теми же событиями
/// `model:progress` / `model:done` / `model:error`, что и модели распознавания.
#[tauri::command]
pub fn local_ai_pull(app: AppHandle, state: State<AppState>, tag: String) -> R<()> {
    let url = {
        let s = state.settings.lock();
        if s.ollama_url.trim().is_empty() {
            "http://localhost:11434".to_string()
        } else {
            s.ollama_url.clone()
        }
    };
    std::thread::spawn(move || {
        if let Err(e) = crate::ollama::pull(&app, &url, &tag) {
            log::error!("pull {tag}: {e:#}");
            let _ = app.emit(
                "model:error",
                serde_json::json!({ "name": tag, "error": e.to_string(), "message": e.to_string() }),
            );
        }
    });
    Ok(())
}

// ─────────────────────────── Встроенный локальный ИИ ───────────────────────────

/// Каталог, установленные модели, состояние сервера и машина — для экрана
/// «Локальный ИИ».
#[tauri::command]
pub fn local_llm_state() -> crate::local_llm::LocalLlmState {
    crate::local_llm::state()
}

/// Скачать runtime llama.cpp (если нужно) и модель. Прогресс — событиями
/// `model:*` с именем модели (runtime идёт под именем `llama-runtime`).
#[tauri::command]
pub fn local_llm_download(app: AppHandle, state: State<AppState>, id: String) -> R<()> {
    let proxy = state.settings.lock().proxy_url.clone();
    crate::local_llm::download(app, id, proxy).map_err(err)
}

#[tauri::command]
pub fn local_llm_delete(id: String) -> R<()> {
    crate::local_llm::delete(&id).map_err(err)
}

/// Выгрузить модель из памяти (сервер остановится; поднимется при следующей
/// диктовке).
#[tauri::command]
pub fn local_llm_stop() {
    crate::local_llm::stop();
}

// ─────────────────────────── Промпты под модель ───────────────────────────

#[derive(Serialize)]
pub struct PromptModelView {
    id: String,
    service: String,
    label: String,
    doc: String,
    /// Действующие правила: пересобранные из свежей документации либо базовые.
    rules: String,
    /// true — правила пересобраны из документации, а не взяты из сборки.
    refreshed: bool,
    /// Когда последний раз проверяли документацию (RFC3339, пусто — ни разу).
    checked: String,
}

fn prompt_model_view(model: &crate::prompt_rules::PromptModel) -> PromptModelView {
    let (rules, cached) = crate::prompt_rules::status_for(model);
    PromptModelView {
        id: model.id.clone(),
        service: model.service.clone(),
        label: model.label.clone(),
        doc: model.doc.clone(),
        rules,
        refreshed: cached
            .as_ref()
            .map(|c| !c.rules.trim().is_empty())
            .unwrap_or(false),
        checked: cached.map(|c| c.checked).unwrap_or_default(),
    }
}

/// Каталог моделей с действующими правилами — для раздела «Промпты».
#[tauri::command]
pub fn prompt_models() -> Vec<PromptModelView> {
    crate::prompt_rules::catalog()
        .iter()
        .map(prompt_model_view)
        .collect()
}

/// Кнопка «Проверить документацию»: обходит документы всех моделей каталога
/// без суточного throttle и пересобирает правила изменившихся.
#[tauri::command]
pub fn refresh_prompt_rules(state: State<AppState>) -> R<crate::prompt_rules::RefreshReport> {
    let s = state.settings.lock().clone();
    Ok(crate::prompt_rules::refresh(
        &s,
        &crate::prompt_rules::catalog(),
        true,
    ))
}

// ─────────────────────────── Обновления ───────────────────────────

#[tauri::command]
pub fn check_for_update(state: State<AppState>) -> R<crate::updater::UpdateInfo> {
    let proxy = state.settings.lock().proxy_url.clone();
    crate::updater::check(&proxy).map_err(err)
}

/// Одновременно идёт не больше одной установки: второй клик по «Установить»,
/// пока первая качает пакет, запустил бы второй curl в тот же файл.
static UPDATE_INSTALL_RUNNING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Запуск установки. Возвращается сразу; ход работы уходит событиями
/// `update:progress` {phase, received, total}, финал — `update:done` {message}
/// либо `update:error` {error}. Раньше команда была синхронной и молчала всё
/// скачивание: фронт не мог показать ни процентов, ни этапа.
#[tauri::command]
pub fn install_update(
    app: AppHandle,
    state: State<AppState>,
    asset_url: String,
    asset_name: String,
    asset_size: u64,
    asset_digest: String,
    latest_version: String,
) -> R<()> {
    if UPDATE_INSTALL_RUNNING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Err("Обновление уже устанавливается".into());
    }
    let proxy = state.settings.lock().proxy_url.clone();
    let engine = state.engine.clone();
    let engine_tx = state.engine_tx.lock().clone();

    std::thread::spawn(move || {
        let progress_app = app.clone();
        let progress_version = latest_version.clone();
        let mut progress = |phase: crate::updater::UpdatePhase, received: u64, total: u64| {
            let _ = progress_app.emit(
                "update:progress",
                serde_json::json!({
                    "version": progress_version,
                    "phase": phase,
                    "received": received,
                    "total": total,
                }),
            );
        };
        let result = crate::updater::download_and_launch(
            &asset_url,
            &asset_name,
            asset_size,
            &asset_digest,
            &latest_version,
            &proxy,
            &mut progress,
        );
        let result = match result {
            Ok(r) => r,
            Err(e) => {
                UPDATE_INSTALL_RUNNING.store(false, Ordering::SeqCst);
                log::error!("install_update: {e:#}");
                let _ = app.emit(
                    "update:error",
                    serde_json::json!({ "version": latest_version, "error": e.to_string() }),
                );
                return;
            }
        };

        let _ = app.emit(
            "update:done",
            serde_json::json!({ "version": latest_version, "message": result.message }),
        );
        engine.restore_auto_mute();
        let _ = engine_tx.send(EngineCmd::Shutdown);
        // Встроенный ИИ гасим сразу, не дожидаясь обработчика выхода: форс-выход
        // ниже наступает раньше, чем тот успел бы дождаться загрузки модели.
        crate::local_llm::stop();

        // Сюда попадаем ТОЛЬКО когда обновление реально применено: на Windows
        // установщик запущен отдельным процессом и пережил проверку живости, на
        // macOS бандл уже заменён и перезапуск запланирован. Раньше выход был
        // безусловным — приложение закрывалось даже если установщик умер сразу
        // после старта, и пользователь видел ровно то, на что жаловался
        // («программа закрылась полностью, и ничего не установилось»).
        //
        // Даём событию дойти до фронта и закрываемся, чтобы установщик мог
        // заменить работающие файлы. Форс-выход обязателен: если graceful `app.exit`
        // зависнет на застрявшем потоке/обработчике, процесс не умрёт и установка
        // встанет на залоченном exe.
        std::thread::sleep(std::time::Duration::from_millis(1200));
        app.exit(0);
        std::thread::sleep(std::time::Duration::from_millis(1500));
        std::process::exit(0);
    });

    Ok(())
}

#[cfg(test)]
mod overlay_box_tests {
    use super::overlay_box_position;

    /// Физический размер окна режима: логический BOX × overlay_scale × DPI.
    /// Значения BOX синхронизированы с Overlay.tsx (контракт overlay-geometry.test.mjs).
    fn window_px(logical: (i32, i32), user_scale: f64, dpi: f64) -> (i32, i32) {
        let px = |v: i32| (f64::from(v) * user_scale * dpi).round().max(1.0) as i32;
        (px(logical.0), px(logical.1))
    }

    const IDLE: (i32, i32) = (266, 60);
    const REC: (i32, i32) = (260, 66);
    const TRANS: (i32, i32) = (256, 64);
    const LATCH: (i32, i32) = (264, 66);
    const STREAM: (i32, i32) = (384, 104);

    /// Модель ПРЕЖНЕГО поведения: позиция считалась цепочкой от предыдущей.
    /// Нужна, чтобы тест доказывал регрессию, а не проверял сам себя.
    fn chained_position(
        prev_pos: (i32, i32),
        prev_size: (i32, i32),
        new_size: (i32, i32),
    ) -> (i32, i32) {
        (
            prev_pos.0 + (prev_size.0 - new_size.0) / 2,
            prev_pos.1 + (prev_size.1 - new_size.1),
        )
    }

    /// Прогнать N циклов диктовки и вернуть позицию окна в состоянии idle.
    fn idle_position_after(cycles: usize, user_scale: f64, dpi: f64, chained: bool) -> (i32, i32) {
        let anchor = (1710, 1992);
        let modes = [IDLE, LATCH, REC, TRANS, STREAM, IDLE];
        let idle_px = window_px(IDLE, user_scale, dpi);
        let mut pos = overlay_box_position(anchor, idle_px);
        let mut size = idle_px;
        for _ in 0..cycles {
            for logical in modes {
                let next = window_px(logical, user_scale, dpi);
                if next == size {
                    continue; // overlay_box выходит раньше, если размер тот же
                }
                pos = if chained {
                    chained_position(pos, size, next)
                } else {
                    overlay_box_position(anchor, next)
                };
                size = next;
            }
        }
        pos
    }

    /// Плашка не должна уезжать, сколько бы диктовок подряд ни было.
    ///
    /// Регрессия: позиция считалась цепочкой `x += (old_w - new_w) / 2`, и при
    /// нечётной разнице усечение к нулю копило по пикселю за цикл. При
    /// overlay_scale = 0.9 на Retina ширины 479/468/461 — плашка уползала влево
    /// и в итоге выходила за край экрана.
    #[test]
    fn pill_does_not_drift_across_repeated_dictations() {
        for (user_scale, dpi) in [(0.9, 2.0), (1.0, 2.0), (1.25, 2.0), (0.8, 1.0), (1.1, 1.5)] {
            let start = idle_position_after(0, user_scale, dpi, false);
            let after = idle_position_after(200, user_scale, dpi, false);
            assert_eq!(
                after, start,
                "плашка уехала при overlay_scale={user_scale}, dpi={dpi}"
            );
        }
    }

    /// Тот же прогон на прежней реализации обязан уезжать — иначе тест выше
    /// ничего не стережёт. Дрейф ловится ровно на пользовательском масштабе.
    #[test]
    fn chained_positioning_is_what_used_to_drift() {
        let start = idle_position_after(0, 0.9, 2.0, true);
        let after = idle_position_after(200, 0.9, 2.0, true);
        assert!(
            after.0 < start.0 - 100,
            "ожидали заметный увод влево, получили {} → {}",
            start.0,
            after.0
        );
        assert_eq!(after.1, start.1, "по вертикали цепочка не копила ошибку");

        // На дефолтном масштабе все ширины чётные — поэтому баг и не ловился.
        assert_eq!(
            idle_position_after(200, 1.0, 2.0, true),
            idle_position_after(0, 1.0, 2.0, true)
        );
    }

    /// Низ окна и центр держатся на якоре: пилюля растёт вверх и не съезжает вбок.
    #[test]
    fn anchor_keeps_bottom_edge_and_horizontal_center() {
        let anchor = (1000, 800);
        for size in [(479, 108), (468, 119), (691, 187)] {
            let (x, y) = overlay_box_position(anchor, size);
            assert_eq!(y + size.1, anchor.1, "нижняя грань обязана стоять на якоре");
            let center_error = (x + size.0 / 2 - anchor.0).abs();
            assert!(
                center_error <= 1,
                "центр уехал на {center_error} px при размере {size:?}"
            );
        }
    }

    /// Якорь у верхнего/левого края экрана не должен уводить окно в переполнение.
    #[test]
    fn anchor_near_screen_origin_does_not_overflow() {
        let (x, y) = overlay_box_position((0, 0), (479, 108));
        assert_eq!((x, y), (-239, -108));
        // Абсурдный якорь зажимается в границу типа, а не переполняется в панику.
        let (x, y) = overlay_box_position((i32::MIN, i32::MIN), (479, 108));
        assert_eq!((x, y), (i32::MIN, i32::MIN));
    }
}

#[cfg(test)]
mod model_use_tests {
    use super::mark_in_use;
    use crate::models::{GigaVariant, ModelInfo, GIGAAM_FP32_NAME, GIGAAM_NAME, PARAKEET_NAME};
    use crate::settings::Settings;

    fn m(name: &str, kind: &str, installed: bool, disk: u64) -> ModelInfo {
        ModelInfo {
            name: name.into(),
            label: name.into(),
            size_mb: 1,
            installed,
            kind: kind.into(),
            disk_mb: installed.then_some(disk),
            in_use: false,
        }
    }

    fn used(list: &[ModelInfo]) -> Vec<&str> {
        list.iter()
            .filter(|m| m.in_use)
            .map(|m| m.name.as_str())
            .collect()
    }

    fn catalog() -> Vec<ModelInfo> {
        vec![
            m(GIGAAM_NAME, "gigaam", true, 217),
            m(GIGAAM_FP32_NAME, "gigaam", true, 885),
            m(PARAKEET_NAME, "parakeet", true, 640),
        ]
    }

    #[test]
    fn auto_uses_full_gigaam_and_parakeet() {
        let s = Settings {
            language: "auto".into(),
            ..Settings::default()
        };
        let mut list = catalog();
        mark_in_use(&mut list, &s, true, Some(GigaVariant::Fp32));
        assert_eq!(used(&list), [GIGAAM_FP32_NAME, PARAKEET_NAME]);
    }

    #[test]
    fn russian_on_gigaam_leaves_everything_else_unused() {
        let s = Settings {
            language: "ru".into(),
            ..Settings::default()
        };
        let mut list = catalog();
        mark_in_use(&mut list, &s, true, Some(GigaVariant::Int8));
        assert_eq!(used(&list), [GIGAAM_NAME]);
    }
}

#[cfg(test)]
mod prompt_rewrite_tests {
    use super::build_prompt_rewrite_request;

    #[test]
    fn prompt_rewrite_request_requires_original_prompt() {
        let err = build_prompt_rewrite_request("   ", "сделай структурнее").unwrap_err();
        assert!(err.contains("базовый prompt"));
    }

    #[test]
    fn prompt_rewrite_request_requires_voice_instruction() {
        let err = build_prompt_rewrite_request("Напиши план запуска", "  ").unwrap_err();
        assert!(err.contains("инструкцию"));
    }

    #[test]
    fn prompt_rewrite_request_preserves_original_and_instruction() {
        let (system, user) = build_prompt_rewrite_request(
            "Structured Expert: помоги спланировать релиз",
            "добавь критерии приемки и сократи",
        )
        .unwrap();

        assert!(system.contains("редактор промптов"));
        assert!(user.contains("Structured Expert: помоги спланировать релиз"));
        assert!(user.contains("добавь критерии приемки и сократи"));
        assert!(user.contains("Не добавляй новые цели"));
        assert!(user.contains("Верни только финальный"));
    }
}

#[derive(Serialize)]
pub struct CorrectionItem {
    id: i64,
    wrong: String,
    right: String,
}

#[tauri::command]
pub fn corrections_list(state: State<AppState>) -> Vec<CorrectionItem> {
    let conn = state.db.lock();
    let mut out = Vec::new();
    if let Ok(mut stmt) =
        conn.prepare("SELECT id,wrong,right FROM corrections ORDER BY hits DESC, id DESC")
    {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok(CorrectionItem {
                id: r.get(0)?,
                wrong: r.get(1)?,
                right: r.get(2)?,
            })
        }) {
            out.extend(rows.flatten());
        }
    }
    out
}

#[tauri::command]
pub fn corrections_upsert(
    state: State<AppState>,
    id: Option<i64>,
    wrong: String,
    right: String,
) -> R<()> {
    let conn = state.db.lock();
    match id {
        Some(i) => conn.execute(
            "UPDATE corrections SET wrong=?1, right=?2 WHERE id=?3",
            params![wrong, right, i],
        ),
        None => conn.execute(
            "INSERT INTO corrections(wrong,right) VALUES(?1,?2)",
            params![wrong, right],
        ),
    }
    .map_err(err)?;
    Ok(())
}

#[tauri::command]
pub fn corrections_delete(state: State<AppState>, id: i64) -> R<()> {
    state
        .db
        .lock()
        .execute("DELETE FROM corrections WHERE id=?1", [id])
        .map_err(err)?;
    Ok(())
}

/// Позиция окна плашки под новый размер: центр X и нижняя грань берутся из
/// ЯКОРЯ, а не из предыдущей позиции окна.
///
/// Так каждый режим всегда попадает в один и тот же пиксель, сколько бы раз
/// плашка ни меняла размер. Прежний вариант складывал `(old_w - new_w) / 2` от
/// шага к шагу; при нечётной разнице усечение к нулю съедало полпикселя, и за
/// цикл диктовки idle→rec→trans набегал ровно 1 px влево. Ширины становятся
/// нечётными при `overlay_scale != 1.0` (у 0.9 на Retina: 479/468/461), поэтому
/// на дефолтном масштабе дрейфа не было и баг не воспроизводился.
pub(crate) fn overlay_box_position(anchor: (i32, i32), new_size: (i32, i32)) -> (i32, i32) {
    (
        anchor.0.saturating_sub(new_size.0 / 2),
        anchor.1.saturating_sub(new_size.1),
    )
}

/// Подогнать окно overlay под текущий размер пилюли (логические px от фронта).
/// Низ окна держим на месте (пилюля растёт вверх), X — по центру якоря, чтобы
/// перетащенная пользователем позиция не сбрасывалась при смене состояния.
#[tauri::command]
pub fn overlay_box(app: AppHandle, state: State<AppState>, w: f64, h: f64) -> R<()> {
    use tauri::{PhysicalPosition, PhysicalSize};
    let Some(ov) = app.get_webview_window("overlay") else {
        return Ok(());
    };
    let scale = ov.scale_factor().unwrap_or(1.0);
    let new_w = (w * scale).round().max(1.0) as i32;
    let new_h = (h * scale).round().max(1.0) as i32;
    #[cfg(target_os = "linux")]
    {
        use gtk_layer_shell::LayerShell;
        if ov.gtk_window().is_ok_and(|win| win.is_layer_window()) {
            // The Wayland input surface is fixed; the capsule changes inside it.
            return Ok(());
        }
    }
    let (old_pos, old_size) = match (ov.outer_position(), ov.outer_size()) {
        (Ok(p), Ok(s)) => (p, s),
        _ => return Ok(()),
    };
    if old_size.width as i32 == new_w && old_size.height as i32 == new_h {
        return Ok(());
    }

    // Якорь берём из состояния; при первой смене режима после старта выводим его
    // из текущего окна — дальше он живёт сам и от размеров уже не зависит.
    let anchor = {
        let mut stored = state.overlay_anchor.lock();
        *stored.get_or_insert((
            old_pos.x + old_size.width as i32 / 2,
            old_pos.y + old_size.height as i32,
        ))
    };
    let (x, y) = overlay_box_position(anchor, (new_w, new_h));
    let _ = ov.set_size(PhysicalSize::new(new_w as u32, new_h as u32));
    let _ = ov.set_position(PhysicalPosition::new(x, y));
    Ok(())
}

/// Фронт оверлея сообщает прямоугольник пилюли (CSS px относительно вьюпорта
/// окна). Windows-поллер курсора в lib.rs включает мышь только над этой зоной;
/// на macOS окно интерактивно, а тот же rect ограничивает pointer-drag в Overlay.tsx.
#[tauri::command]
pub fn overlay_hit(
    app: AppHandle,
    state: State<AppState>,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
) -> R<bool> {
    *state.overlay_hit.lock() = Some((x, y, w, h));
    #[cfg(target_os = "linux")]
    if let Some(ov) = app.get_webview_window("overlay") {
        return Ok(crate::linux_overlay::set_hit(&ov, (x, y, w, h)));
    }
    let _ = app;
    Ok(false)
}

/// Завершить drag: применить мягкие экранные магниты и сохранить устойчивый
/// center/bottom anchor для следующего запуска.
#[tauri::command]
pub fn overlay_commit_position(app: AppHandle) -> R<()> {
    crate::commit_overlay_position(&app)
}

/// Layer-shell uses CSS offsets from bottom-center, independently of global
/// Windows/macOS anchors. None keeps the existing native-window drag path.
#[tauri::command]
pub fn overlay_layer_position(
    app: AppHandle,
    state: State<AppState>,
    x: Option<f64>,
    y: Option<f64>,
) -> R<Option<(f64, f64)>> {
    #[cfg(target_os = "linux")]
    {
        use gtk_layer_shell::LayerShell;
        if app
            .get_webview_window("overlay")
            .and_then(|ov| ov.gtk_window().ok())
            .is_some_and(|win| win.is_layer_window())
        {
            let conn = state.db.lock();
            if let (Some(x), Some(y)) = (x, y) {
                if !x.is_finite() || !y.is_finite() {
                    return Err("Invalid overlay position".into());
                }
                db::kv_set(
                    &conn,
                    "overlay_layer_offset",
                    &serde_json::to_string(&(x, y)).map_err(err)?,
                )
                .map_err(err)?;
                return Ok(Some((x, y)));
            }
            let saved = db::kv_get(&conn, "overlay_layer_offset")
                .and_then(|json| serde_json::from_str::<(f64, f64)>(&json).ok())
                .filter(|(x, y)| x.is_finite() && y.is_finite());
            return Ok(Some(
                saved.unwrap_or((0.0, -f64::from(crate::OVERLAY_BOTTOM_MARGIN))),
            ));
        }
    }
    let _ = (app, state, x, y);
    Ok(None)
}
