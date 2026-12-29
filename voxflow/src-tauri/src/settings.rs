//! Настройки приложения. Хранятся одним JSON в kv['settings'].

use rusqlite::Connection;
use serde::{Deserialize, Serialize};

#[cfg(target_os = "macos")]
pub const DEFAULT_HOTKEY: &str = "AltRight";
#[cfg(not(target_os = "macos"))]
pub const DEFAULT_HOTKEY: &str = "ControlRight";
pub const OVERLAY_SCALE_MIN: f64 = 0.75;
pub const OVERLAY_SCALE_MAX: f64 = 1.50;
pub const OVERLAY_SCALE_DEFAULT: f64 = 1.0;
const DOUBLE_TAP_BEHAVIOR_VERSION: u8 = 1;
const AI_BACKEND_BEHAVIOR_VERSION: u8 = 1;
const LEGACY_DEFAULT_OLLAMA_URL: &str = "http://localhost:11434";
const LEGACY_DEFAULT_OLLAMA_MODEL: &str = "qwen3:4b";

fn legacy_double_tap_behavior_version() -> u8 {
    0
}

fn legacy_ai_backend_behavior_version() -> u8 {
    0
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Settings {
    /// Клавиша hold-to-talk (rdev-имя), напр. "ControlRight" / "MetaRight".
    pub hotkey: String,
    /// Клавиша улучшения выделенного текста. Работает одиночным нажатием.
    pub improve_hotkey: String,
    /// "hold" | "toggle".
    pub mode: String,
    /// Двойной быстрый тап в hold-режиме оставляет запись включённой.
    pub double_tap_latch: bool,
    /// Версия семантики защёлки. Нужна для одноразовой миграции
    /// настроек 2.0.0, где `false` был не выбором пользователя, а новым дефолтом.
    #[serde(default = "legacy_double_tap_behavior_version")]
    pub double_tap_behavior_version: u8,
    /// Имя устройства ввода ("" = системное по умолчанию).
    pub input_device: String,
    /// Язык ASR: "ru" (GigaAM) | "en" (Parakeet) | "auto" (оба, D-065).
    pub language: String,
    /// Пустое значение оставляет автоматический выбор движка.
    pub local_asr_model: String,
    /// Тема интерфейса: "system" | "light" | "dark".
    pub theme: String,
    /// Графическое ускорение: "auto" (есть NVIDIA — используем) | "on" | "off".
    /// Управляет выгрузкой слоёв встроенной локальной модели ИИ на GPU.
    /// GigaAM/Parakeet считают на CPU всегда.
    pub gpu_mode: String,
    /// Масштаб плавающей плашки (0.75..1.50).
    pub overlay_scale: f64,
    /// Точная расшифровка без улучшений.
    pub verbatim: bool,
    /// Удалять слова-паразиты.
    pub remove_fillers: bool,
    /// Авто-пунктуация/капитализация (постобработка).
    pub auto_punct: bool,
    /// Агрессивные локальные «самоисправления»: любой маркер («то есть»,
    /// «в смысле», «нет», «точнее») вырезает левую часть фразы — поведение до
    /// 2.0.12. По умолчанию ВЫКЛ: эти же слова — обычные связки русской речи,
    /// и правило молча съедало половину предложения даже при ai_backend=off.
    pub aggressive_self_correction: bool,
    /// Учиться на ручных правках надиктованного текста: авто-создавать пары
    /// «распознано → правильно». Эвристика, поэтому по умолчанию ВЫКЛ — иначе
    /// плодит мусорные исправления, бьющие по нормальным словам. Ручные пары
    /// из раздела «Исправления» работают всегда, независимо от флага.
    pub learn_corrections: bool,
    /// Тон: "very_casual" | "casual" | "neutral" | "formal".
    pub tone: String,
    /// Включить пользовательскую инструкцию стиля для модельного рерайта.
    pub smart_prompt_enabled: bool,
    /// Человеческое описание задачи/стиля, из которого UI собирает внутреннюю инструкцию.
    pub smart_prompt_source: String,
    /// Внутренняя инструкция для модели: как превращать диктовку в готовый текст.
    pub smart_prompt_instruction: String,
    pub auto_insert: bool,
    /// "clipboard" | "type".
    pub paste_method: String,
    /// Звук старт/стоп.
    pub play_sounds: bool,
    /// Глушить системный вывод на время диктовки и восстанавливать после stop/Esc.
    pub auto_mute: bool,
    /// Автозапуск с системой.
    pub autostart: bool,
    /// Автоматически проверять GitHub Releases на обновления при запуске UI.
    pub auto_update_check: bool,
    /// Сохранять локальный датасет аудио↔текст для будущего обучения.
    /// Ручные same-field исправления слов запоминаются отдельно и всегда.
    pub personalize: bool,
    /// ИИ-движок рефайна: "off" | "builtin" | "gemini" | "ollama" | "openai_compat".
    pub ai_backend: String,
    /// Модель встроенного локального ИИ (id из каталога `local_llm::CATALOG`).
    pub builtin_llm_model: String,
    /// Версия семантики дефолтного ИИ-бэкенда. В 2.0.0 Ollama была включена
    /// без opt-in и могла синхронно занять CPU до 10 секунд перед вставкой.
    #[serde(default = "legacy_ai_backend_behavior_version")]
    pub ai_backend_behavior_version: u8,
    /// API-ключ ИИ (Google AI Studio / Gemini). Хранится локально, в URL не попадает.
    pub ai_api_key: String,
    /// Модель ИИ (напр. "gemini-2.5-flash").
    pub ai_model: String,
    /// URL локального Ollama (офлайн-рефайн через Qwen3).
    pub ollama_url: String,
    /// Модель Ollama (напр. "qwen3:4b").
    pub ollama_model: String,
    /// Использовать облачный ИИ для распознавания (ASR) вместо локального whisper.
    pub cloud_asr: bool,
    /// Legacy-флаг совместимости настроек; профили приложений теперь применяются всегда.
    pub tone_by_app: bool,
    /// Потоков для whisper (0 = авто).
    pub threads: u32,
    /// Поле старых профилей. Ввод во время записи отключён.
    pub stream_mode: String,

    // --- Облачный STT (основной движок поверх локального распознавания) — D-022 ---
    /// Основной STT: "local" (whisper.cpp) | "openai_compat" (Avalon/OpenAI/Groq) | "deepgram".
    pub stt_provider: String,
    /// Авто-fallback на локальное распознавание при ошибке/недоступности облака.
    pub stt_fallback_local: bool,
    /// Поле старых профилей. Отправка незавершённой записи отключена.
    pub cloud_live_draft: bool,
    /// OpenAI-совместимый STT — базовый URL
    /// (Avalon=https://api.aqua.sh/v1, OpenAI=https://api.openai.com/v1, Groq=https://api.groq.com/openai/v1).
    pub oai_stt_base_url: String,
    /// OpenAI-совместимый STT — модель (avalon-1 | gpt-4o-transcribe | whisper-large-v3 …).
    pub oai_stt_model: String,
    /// OpenAI-совместимый STT — API-ключ (заголовок Authorization: Bearer).
    /// Пусто → env STT_API_KEY / OPENAI_API_KEY / AVALON_API_KEY. НИКОГДА не логируется.
    pub oai_stt_key: String,
    /// Deepgram — базовый URL (https://api.deepgram.com | https://api.eu.deepgram.com).
    pub deepgram_base: String,
    /// Deepgram — модель (nova-3 …).
    pub deepgram_model: String,
    /// Deepgram — API-ключ (заголовок Authorization: Token). Пусто → env DEEPGRAM_API_KEY. Не логируется.
    pub deepgram_key: String,

    // --- Облачный rewrite (OpenAI-совместимый chat) ---
    /// Базовый URL OpenAI-совместимого chat-эндпойнта (без /chat/completions),
    /// напр. https://api.groq.com/openai/v1. Пусто → облачный rewrite выключен.
    pub rewrite_base_url: String,
    /// Chat-модель рефайна (llama-3.3-70b-versatile | gpt-4o-mini | claude-3-5-haiku …).
    pub rewrite_model: String,
    /// API-ключ rewrite (заголовок Authorization: Bearer).
    /// Пусто → env REWRITE_API_KEY / OPENAI_API_KEY. НИКОГДА не логируется.
    pub rewrite_key: String,
    /// ИМЯ HTTP-заголовка, в котором провайдер ждёт ключ ("x-api-key", "api-key").
    /// Пусто или "Authorization" → `Authorization: Bearer {key}` как раньше.
    /// Нужно для сервисов вне OpenAI-конвенции в режиме «Своё».
    pub rewrite_auth_header: String,
    /// Верхняя граница токенов ответа рерайта. Фактический лимит считается от
    /// длины входа (см. `net::output_token_budget`) и упирается в это число.
    pub rewrite_max_output_tokens: u32,
    /// Минимальная доля содержательных слов диктовки, которые обязаны остаться
    /// в ответе модели (0.0..=1.0). Ниже порога рерайт отклоняется и в поле
    /// уходит исходный текст. 1.0 = запрет любой потери слов.
    pub rewrite_min_recall: f64,
    /// Таймаут синхронного запроса к ИИ-бэкенду, секунды. Для локальной Ollama
    /// применяется увеличенный (см. `Settings::backend_timeout_s`): CPU-модель
    /// с промптом на тысячи токенов в 10 секунд не укладывается.
    pub ai_timeout_s: u32,
    /// Выгружать модели распознавания (GigaAM, Parakeet, whisper-server) и
    /// встроенную ИИ-модель, если диктовки не было `asr_unload_after_min`
    /// минут (D-053). Им же Ollama получает `keep_alive` (раньше - отдельный
    /// `ollama_unload_*`, D-044). Следующая диктовка грузит модель заново при нажатии.
    pub asr_unload_idle: bool,
    pub asr_unload_after_min: u32,

    /// Прокси для ВСЕХ внешних запросов (STT/LLM). Пусто → curl сам берёт
    /// HTTPS_PROXY/HTTP_PROXY из окружения. Формат: http://host:port.
    pub proxy_url: String,
    /// Устарело (D-046): профилей по программам больше нет, поле не читается.
    /// Оставлено, чтобы старые настройки читались и сохранялись без потери.
    pub app_profile_overrides: Vec<ProfileOverride>,
    /// Пользовательские правила превращения диктовки в промпт для отдельных
    /// нейросетей/AI-чатов. Пустой список = только общий smart prompt.
    pub ai_prompt_rules: Vec<AiPromptRule>,
    /// Пересобирать диктовку в структурный промпт по встроенным правилам той
    /// нейросети, в которую пишет пользователь (раздел «Промпты»).
    ///
    /// По умолчанию ВЫКЛ: режим ждёт ответ LLM перед вставкой, а встроенный
    /// AI-контекст намеренно оставлен быстрым (см. тест
    /// `builtin_ai_context_does_not_block_final_insert_on_rewrite`). Своё
    /// правило для приложения перекрывает встроенное и работает независимо
    /// от этого флага.
    pub prompt_rebuild: bool,
    /// Какая модель выбрана для каждого сервиса: у Opus и Sonnet правила
    /// оформления промпта разные, а автоматически номер модели не определить —
    /// ни заголовок окна, ни дерево доступности его не содержат. Пусто для
    /// сервиса → берётся первая модель сервиса из каталога `prompt_rules.json`.
    pub prompt_models: Vec<PromptModelChoice>,
    /// Пользователь нажал «Выключить» на предложении включить найденный
    /// локальный ИИ. Значит больше не предлагаем — навязываться при каждом
    /// запуске нельзя.
    pub local_ai_dismissed: bool,
}

/// Выбор конкретной модели внутри сервиса: `claude` → `claude-opus-5`.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct PromptModelChoice {
    /// Сервис из `app_context::ai_target`: claude, chatgpt, gemini…
    pub service: String,
    /// `id` модели из каталога `prompt_rules.json`.
    pub model: String,
}

/// Пользовательское правило: если `pattern` встречается в имени exe или заголовке
/// окна (lowercase), применить профиль `profile`. Расширяет таблицу app_context
/// без перекомпиляции — «добавление приложения = строка» (бриф).
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ProfileOverride {
    /// Подстрока для поиска в имени exe ИЛИ заголовке окна (сравнение в lowercase).
    #[serde(rename = "match")]
    pub pattern: String,
    /// Целевой профиль: verbatim | ai | formal | work | casual | doc | neutral.
    pub profile: String,
}

/// Правило для AI-окна: если `pattern` встречается в exe или заголовке, добавить
/// эти пользовательские инструкции к LLM-рерайту перед вставкой.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct AiPromptRule {
    /// Подстрока для поиска в имени exe ИЛИ заголовке окна.
    #[serde(rename = "match")]
    pub pattern: String,
    /// Пользовательские правила: как оформлять диктовку для этой нейросети.
    pub prompt: String,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            hotkey: DEFAULT_HOTKEY.into(),
            improve_hotkey: "F8".into(),
            mode: "hold".into(),
            double_tap_latch: true,
            double_tap_behavior_version: DOUBLE_TAP_BEHAVIOR_VERSION,
            input_device: String::new(),
            language: "auto".into(),
            local_asr_model: String::new(),
            theme: "system".into(),
            gpu_mode: "auto".into(),
            overlay_scale: OVERLAY_SCALE_DEFAULT,
            verbatim: false,
            remove_fillers: true,
            auto_punct: true,
            aggressive_self_correction: false,
            learn_corrections: false,
            tone: "neutral".into(),
            smart_prompt_enabled: true,
            smart_prompt_source: String::new(),
            smart_prompt_instruction: String::new(),
            auto_insert: true,
            paste_method: "clipboard".into(),
            play_sounds: true,
            auto_mute: true,
            autostart: false,
            auto_update_check: true,
            // Audio/text training pairs are sensitive and persistent. Fresh
            // installs collect them only after an explicit user opt-in.
            personalize: false,
            // Тяжёлый LLM-rewrite всегда opt-in. Профиль приложения сам по себе
            // не должен запускать Qwen3 и задерживать короткую диктовку.
            ai_backend: "off".into(),
            ai_backend_behavior_version: AI_BACKEND_BEHAVIOR_VERSION,
            ai_api_key: String::new(),
            ai_model: "gemini-2.5-flash".into(),
            ollama_url: "http://localhost:11434".into(),
            ollama_model: "qwen3:4b".into(),
            cloud_asr: false,
            tone_by_app: true,
            threads: 0,
            stream_mode: "never".into(),
            // Основной STT — локальный маршрут из `engine`: свежий default это
            // multilingual Whisper auto без ключей. Облачные пресеты
            // (Groq/Avalon/OpenAI/Deepgram) остаются выбираемыми в UI.
            stt_provider: "local".into(),
            stt_fallback_local: true,
            cloud_live_draft: false,
            oai_stt_base_url: "https://api.groq.com/openai/v1".into(),
            oai_stt_model: "whisper-large-v3".into(),
            oai_stt_key: String::new(),
            deepgram_base: "https://api.deepgram.com".into(),
            deepgram_model: "nova-3".into(),
            deepgram_key: String::new(),
            rewrite_base_url: String::new(),
            rewrite_model: String::new(),
            rewrite_key: String::new(),
            rewrite_auth_header: String::new(),
            rewrite_max_output_tokens: 4096,
            rewrite_min_recall: 0.9,
            ai_timeout_s: 20,
            asr_unload_idle: true,
            asr_unload_after_min: 10,
            proxy_url: String::new(),
            app_profile_overrides: Vec::new(),
            ai_prompt_rules: Vec::new(),
            prompt_rebuild: false,
            prompt_models: Vec::new(),
            local_ai_dismissed: false,
            builtin_llm_model: crate::local_llm::DEFAULT_MODEL.into(),
        }
    }
}

impl Settings {
    pub fn normalize_user_values(&mut self) {
        // Legacy streaming preferences must never type unfinished dictation.
        self.stream_mode = "never".into();
        self.cloud_live_draft = false;
        // Переключатель «Распознавать речь через Gemini» убран из интерфейса:
        // облачное распознавание выбирается в «Где распознавать», а старый флаг
        // иначе остался бы включённым без способа выключить.
        self.cloud_asr = false;
        if !matches!(self.gpu_mode.as_str(), "auto" | "on" | "off") {
            self.gpu_mode = "auto".into();
        }
        if crate::local_llm::catalog_model(&self.builtin_llm_model).is_none() {
            self.builtin_llm_model = crate::local_llm::DEFAULT_MODEL.into();
        }
        // 2.0.0 записывал новый флаг как false даже без явного выбора. Один раз
        // переводим такой снимок на новый безопасный дефолт. После сохранения
        // version=1 явное отключение в UI снова становится устойчивым.
        if self.double_tap_behavior_version < DOUBLE_TAP_BEHAVIOR_VERSION {
            self.double_tap_latch = true;
            self.double_tap_behavior_version = DOUBLE_TAP_BEHAVIOR_VERSION;
        }
        // Облачное распознавание понимает любой язык - явный выбор там не трогаем.
        if !matches!(self.language.as_str(), "ru" | "en") && !self.cloud_stt_active() {
            self.language = "auto".into();
        }
        if crate::models::selected_label(&self.local_asr_model, &self.language).is_none() {
            self.local_asr_model.clear();
        }
        if self.ai_backend_behavior_version < AI_BACKEND_BEHAVIOR_VERSION {
            // 2.0.0 сохраняла Ollama/Qwen3 как дефолт даже без явного
            // выбора. Мигрируем только точный нетронутый набор. Другая
            // модель/адрес или явная smart-инструкция означают настройку
            // пользователя и сохраняются.
            let untouched_implicit_ollama = self.ai_backend == "ollama"
                && self.ollama_url.trim().trim_end_matches('/') == LEGACY_DEFAULT_OLLAMA_URL
                && self.ollama_model.trim() == LEGACY_DEFAULT_OLLAMA_MODEL
                && self.smart_prompt_source.trim().is_empty()
                && self.smart_prompt_instruction.trim().is_empty()
                && self.ai_prompt_rules.is_empty();
            if untouched_implicit_ollama {
                self.ai_backend = "off".into();
            }
            self.ai_backend_behavior_version = AI_BACKEND_BEHAVIOR_VERSION;
        }
        self.overlay_scale = if self.overlay_scale.is_finite() {
            self.overlay_scale
                .clamp(OVERLAY_SCALE_MIN, OVERLAY_SCALE_MAX)
        } else {
            OVERLAY_SCALE_DEFAULT
        };
        self.rewrite_min_recall = if self.rewrite_min_recall.is_finite() {
            self.rewrite_min_recall.clamp(0.0, 1.0)
        } else {
            0.9
        };
        self.rewrite_max_output_tokens = self.rewrite_max_output_tokens.clamp(256, 32_768);
        self.ai_timeout_s = self.ai_timeout_s.clamp(5, 300);
        self.asr_unload_after_min = self.asr_unload_after_min.clamp(1, 1440);
        self.threads = self.threads.min(32);
        self.rewrite_auth_header = sanitized_header_name(&self.rewrite_auth_header);
    }

    /// Таймаут синхронного запроса к ИИ. Локальная модель на CPU физически
    /// медленнее облака: 10 секунд из 2.0.x означали «рерайта нет вообще».
    pub fn backend_timeout_s(&self, local_model: bool) -> u64 {
        let base = self.ai_timeout_s.max(5) as u64;
        if local_model {
            base.max(60)
        } else {
            base
        }
    }

    pub fn redacted_for_renderer(mut self) -> Self {
        self.ai_api_key.clear();
        self.oai_stt_key.clear();
        self.deepgram_key.clear();
        self.rewrite_key.clear();
        self
    }

    pub fn preserve_empty_secrets_from(&mut self, existing: &Settings) {
        if self.ai_api_key.trim().is_empty() {
            self.ai_api_key = existing.ai_api_key.clone();
        }
        if self.oai_stt_key.trim().is_empty() {
            self.oai_stt_key = existing.oai_stt_key.clone();
        }
        if self.deepgram_key.trim().is_empty() {
            self.deepgram_key = existing.deepgram_key.clone();
        }
        if self.rewrite_key.trim().is_empty() {
            self.rewrite_key = existing.rewrite_key.clone();
        }
    }

    /// Число потоков для whisper (0 → половина логических ядер, минимум 2).
    pub fn effective_threads(&self) -> u32 {
        if self.threads > 0 {
            return self.threads;
        }
        let n = std::thread::available_parallelism()
            .map(|n| n.get() as u32)
            .unwrap_or(4);
        (n / 2).max(2)
    }

    /// Ключ для OpenAI-совместимого STT: из настроек, иначе из окружения.
    /// Пробует STT_API_KEY → OPENAI_API_KEY → AVALON_API_KEY. Не логируется.
    pub fn resolve_oai_key(&self) -> String {
        if !self.oai_stt_key.trim().is_empty() {
            return self.oai_stt_key.trim().to_string();
        }
        if !trusted_openai_compat_host(&self.oai_stt_base_url) {
            return String::new();
        }
        for k in ["STT_API_KEY", "OPENAI_API_KEY", "AVALON_API_KEY"] {
            if let Ok(v) = std::env::var(k) {
                if !v.trim().is_empty() {
                    return v.trim().to_string();
                }
            }
        }
        String::new()
    }

    /// Ключ для облачного rewrite (OpenAI-совместимый chat): из настроек, иначе
    /// из окружения. Пробует REWRITE_API_KEY → OPENROUTER_API_KEY → OPENAI_API_KEY.
    /// Не логируется.
    pub fn resolve_rewrite_key(&self) -> String {
        if !self.rewrite_key.trim().is_empty() {
            return self.rewrite_key.trim().to_string();
        }
        if !trusted_openai_compat_host(&self.rewrite_base_url) {
            return String::new();
        }
        for k in rewrite_key_env_order(&self.rewrite_base_url) {
            if let Ok(v) = std::env::var(k) {
                if !v.trim().is_empty() {
                    return v.trim().to_string();
                }
            }
        }
        String::new()
    }

    /// Облачный STT реально активен: провайдер облачный И ключ есть (из настроек
    /// или окружения). Без ключа облачный провайдер de-facto уходит в локальный
    /// фолбэк — поэтому все три потребителя (гард старта, петля партиалов, финал)
    /// сверяются именно с этим условием, а не только со строкой провайдера.
    pub fn cloud_stt_active(&self) -> bool {
        match self.stt_provider.as_str() {
            "openai_compat" => !self.resolve_oai_key().is_empty(),
            "deepgram" => !self.resolve_deepgram_key().is_empty(),
            _ => false,
        }
    }

    /// Ключ Deepgram: из настроек, иначе из env DEEPGRAM_API_KEY. Не логируется.
    pub fn resolve_deepgram_key(&self) -> String {
        if !self.deepgram_key.trim().is_empty() {
            return self.deepgram_key.trim().to_string();
        }
        if !trusted_deepgram_host(&self.deepgram_base) {
            return String::new();
        }
        std::env::var("DEEPGRAM_API_KEY")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_default()
    }
}

fn host_from_url(url: &str) -> Option<String> {
    let trimmed = url.trim();
    let (_, rest) = trimmed.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or("");
    let host = if let Some(stripped) = host_port.strip_prefix('[') {
        stripped.split_once(']')?.0.to_string()
    } else {
        host_port.split(':').next().unwrap_or("").to_string()
    };
    let host = host.trim().trim_matches(['[', ']']).to_ascii_lowercase();
    if host.is_empty() {
        None
    } else {
        Some(host)
    }
}

/// Имя HTTP-заголовка для ключа: только RFC-token символы. Мусор (пробелы,
/// двоеточие, CR/LF, юникод) отбрасываем целиком — пустое значение означает
/// дефолтный `Authorization: Bearer`, а не заголовок с дырой.
fn sanitized_header_name(raw: &str) -> String {
    let name = raw.trim();
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return String::new();
    }
    name.to_string()
}

fn trusted_openai_compat_host(base_url: &str) -> bool {
    if crate::net::is_loopback_base_url(base_url) {
        return true;
    }
    // Только для подхвата ключа из ПЕРЕМЕННЫХ ОКРУЖЕНИЯ: чужому хосту env-ключ
    // не отдаём. Ключ, введённый в настройках вручную, работает с любым хостом.
    matches!(
        host_from_url(base_url).as_deref(),
        Some(
            "openrouter.ai"
                | "api.groq.com"
                | "api.openai.com"
                | "api.aqua.sh"
                | "api.deepseek.com"
                | "api.mistral.ai"
                | "api.together.xyz"
                | "api.cerebras.ai"
                | "api.x.ai"
                | "api.anthropic.com"
                | "generativelanguage.googleapis.com"
        )
    )
}

fn trusted_deepgram_host(base_url: &str) -> bool {
    if crate::net::is_loopback_base_url(base_url) {
        return true;
    }
    matches!(
        host_from_url(base_url).as_deref(),
        Some("api.deepgram.com" | "api.eu.deepgram.com")
    )
}

fn rewrite_key_env_order(base_url: &str) -> [&'static str; 3] {
    if host_from_url(base_url).as_deref() == Some("openrouter.ai") {
        ["REWRITE_API_KEY", "OPENROUTER_API_KEY", "OPENAI_API_KEY"]
    } else {
        ["REWRITE_API_KEY", "OPENAI_API_KEY", "OPENROUTER_API_KEY"]
    }
}

pub fn load(conn: &Connection) -> Settings {
    let mut settings = match crate::db::kv_get(conn, "settings") {
        Some(j) => serde_json::from_str(&j).unwrap_or_default(),
        None => Settings::default(),
    };
    // Value-only hotkey migrations are intentionally avoided: an explicitly
    // selected Right Control is indistinguishable from an old default and must
    // survive restart. New installs already receive the platform default.
    settings.normalize_user_values();
    settings
}

pub fn save(conn: &Connection, s: &Settings) -> anyhow::Result<()> {
    let j = serde_json::to_string(s)?;
    crate::db::kv_set(conn, "settings", &j)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_streaming_preferences_cannot_bypass_review() {
        for mode in ["auto", "always", "never"] {
            let mut s = Settings {
                stream_mode: mode.into(),
                cloud_live_draft: true,
                ..Settings::default()
            };
            s.normalize_user_values();
            assert_eq!(s.stream_mode, "never");
            assert!(!s.cloud_live_draft);
        }
    }

    #[test]
    fn openrouter_key_env_order_prefers_openrouter_before_openai() {
        assert_eq!(
            rewrite_key_env_order("https://openrouter.ai/api/v1"),
            ["REWRITE_API_KEY", "OPENROUTER_API_KEY", "OPENAI_API_KEY"]
        );
        assert_eq!(
            rewrite_key_env_order("https://openrouter.ai.evil.test/api/v1"),
            ["REWRITE_API_KEY", "OPENAI_API_KEY", "OPENROUTER_API_KEY"]
        );
        assert_eq!(
            rewrite_key_env_order("https://api.openai.com/v1"),
            ["REWRITE_API_KEY", "OPENAI_API_KEY", "OPENROUTER_API_KEY"]
        );
    }

    #[test]
    fn asr_unload_defaults_for_old_settings_and_clamps_minutes() {
        // Настройки до D-053 не знают о выгрузке: она включена, через 10 минут.
        let mut s: Settings = serde_json::from_str(r#"{"language":"ru"}"#).expect("parse");
        s.normalize_user_values();
        assert!(s.asr_unload_idle);
        assert_eq!(s.asr_unload_after_min, 10);
        for (raw, want) in [(0, 1), (1, 1), (10, 10), (1440, 1440), (5000, 1440)] {
            let json = format!(r#"{{"asr_unload_idle":false,"asr_unload_after_min":{raw}}}"#);
            let mut s: Settings = serde_json::from_str(&json).expect("parse");
            s.normalize_user_values();
            assert!(!s.asr_unload_idle);
            assert_eq!(s.asr_unload_after_min, want, "{raw}");
        }
    }

    #[test]
    fn manual_insert_survives_settings_reload() {
        let mut s: Settings = serde_json::from_str("{}").unwrap();
        assert!(s.auto_insert);
        s.auto_insert = false;
        let mut saved: Settings = serde_json::from_value(serde_json::to_value(s).unwrap()).unwrap();
        saved.normalize_user_values();
        assert!(!saved.auto_insert);
    }

    #[test]
    fn legacy_settings_json_defaults_ai_prompt_rules() {
        let json = r#"{"hotkey":"ControlRight","ai_backend":"off"}"#;
        let mut s: Settings = serde_json::from_str(json).expect("legacy settings parse");
        s.normalize_user_values();
        assert_eq!(s.hotkey, "ControlRight");
        assert!(s.double_tap_latch);
        assert_eq!(s.double_tap_behavior_version, DOUBLE_TAP_BEHAVIOR_VERSION);
        assert!(s.auto_update_check);
        assert!(!s.personalize);
        assert_eq!(s.ai_backend, "off");
        assert_eq!(s.ai_backend_behavior_version, AI_BACKEND_BEHAVIOR_VERSION);
        assert!(s.ai_prompt_rules.is_empty());
        assert_eq!(s.overlay_scale, OVERLAY_SCALE_DEFAULT);
    }

    #[test]
    fn v2_0_0_disabled_default_migrates_once_but_later_opt_out_survives() {
        let mut legacy: Settings =
            serde_json::from_str(r#"{"double_tap_latch":false}"#).expect("2.0.0 settings parse");
        legacy.normalize_user_values();
        assert!(legacy.double_tap_latch);
        assert_eq!(
            legacy.double_tap_behavior_version,
            DOUBLE_TAP_BEHAVIOR_VERSION
        );

        legacy.double_tap_latch = false;
        let persisted = serde_json::to_string(&legacy).expect("migrated settings serialize");
        let mut reloaded: Settings = serde_json::from_str(&persisted).expect("settings reload");
        reloaded.normalize_user_values();
        assert!(!reloaded.double_tap_latch);
        assert_eq!(
            reloaded.double_tap_behavior_version,
            DOUBLE_TAP_BEHAVIOR_VERSION
        );
    }

    #[test]
    fn local_model_survives_restart_only_with_compatible_language() {
        let mut s = Settings {
            language: "en".into(),
            local_asr_model: "moonshine-base".into(),
            threads: u32::MAX,
            ..Default::default()
        };
        s.normalize_user_values();
        assert_eq!(s.threads, 32);
        let mut restored: Settings =
            serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        restored.normalize_user_values();
        assert_eq!(restored.local_asr_model, "moonshine-base");
        restored.language = "ru".into();
        restored.normalize_user_values();
        assert!(restored.local_asr_model.is_empty());
        let old: Settings = serde_json::from_str(r#"{"language":"ru"}"#).unwrap();
        assert!(old.local_asr_model.is_empty());
    }

    #[test]
    fn whisper_settings_migrate_to_auto_language() {
        let mut s: Settings = serde_json::from_str(
            r#"{"model":"ggml-large-v3.bin","engine":"whisper_server","language":"de"}"#,
        )
        .expect("старые поля Whisper не ломают разбор");
        s.normalize_user_values();
        assert_eq!(s.language, "auto");
        for lang in ["ru", "en"] {
            s.language = lang.into();
            s.normalize_user_values();
            assert_eq!(s.language, lang);
        }
    }

    #[test]
    fn double_tap_latch_is_enabled_for_new_installs() {
        let s = Settings::default();
        assert!(s.double_tap_latch);
        assert_eq!(s.double_tap_behavior_version, DOUBLE_TAP_BEHAVIOR_VERSION);
    }

    #[test]
    fn implicit_v2_0_ollama_default_migrates_off_once() {
        let mut legacy: Settings = serde_json::from_str(
            r#"{
                "ai_backend":"ollama",
                "ollama_url":"http://localhost:11434/",
                "ollama_model":"qwen3:4b"
            }"#,
        )
        .expect("2.0.0 settings parse");

        legacy.normalize_user_values();

        assert_eq!(legacy.ai_backend, "off");
        assert_eq!(
            legacy.ai_backend_behavior_version,
            AI_BACKEND_BEHAVIOR_VERSION
        );

        // После миграции явный выбор того же бэкенда должен жить.
        legacy.ai_backend = "ollama".into();
        let persisted = serde_json::to_string(&legacy).expect("migrated settings serialize");
        let mut reloaded: Settings = serde_json::from_str(&persisted).expect("settings reload");
        reloaded.normalize_user_values();
        assert_eq!(reloaded.ai_backend, "ollama");
    }

    #[test]
    fn legacy_explicit_ai_configuration_survives_migration() {
        for json in [
            r#"{"ai_backend":"ollama","ollama_url":"http://127.0.0.1:11435","ollama_model":"qwen3:4b"}"#,
            r#"{"ai_backend":"ollama","ollama_url":"http://localhost:11434","ollama_model":"qwen3:8b"}"#,
            r#"{"ai_backend":"ollama","ollama_url":"http://localhost:11434","ollama_model":"qwen3:4b","smart_prompt_source":"Пиши коротко"}"#,
            r#"{"ai_backend":"gemini","ai_api_key":"configured"}"#,
        ] {
            let mut explicit: Settings = serde_json::from_str(json).expect("legacy settings parse");
            explicit.normalize_user_values();
            assert_ne!(explicit.ai_backend, "off", "must preserve {json}");
            assert_eq!(
                explicit.ai_backend_behavior_version,
                AI_BACKEND_BEHAVIOR_VERSION
            );
        }
    }

    #[test]
    fn new_installs_do_not_enable_heavy_rewrite_backend() {
        let s = Settings::default();
        assert_eq!(s.ai_backend, "off");
        assert_eq!(s.ai_backend_behavior_version, AI_BACKEND_BEHAVIOR_VERSION);
    }

    #[test]
    fn personalization_is_opt_in_but_saved_choice_survives() {
        assert!(!Settings::default().personalize);

        let enabled: Settings =
            serde_json::from_str(r#"{"personalize":true}"#).expect("saved settings parse");
        assert!(enabled.personalize);
    }

    #[test]
    fn default_hotkey_matches_platform() {
        #[cfg(target_os = "macos")]
        assert_eq!(Settings::default().hotkey, "AltRight");
        #[cfg(not(target_os = "macos"))]
        assert_eq!(Settings::default().hotkey, "ControlRight");
    }

    #[test]
    fn normalization_preserves_explicit_hotkey_and_clamps_overlay_scale() {
        let mut chosen = Settings {
            hotkey: "ControlRight".into(),
            overlay_scale: 9.0,
            ..Settings::default()
        };
        chosen.normalize_user_values();
        assert_eq!(chosen.hotkey, "ControlRight");
        assert_eq!(chosen.overlay_scale, OVERLAY_SCALE_MAX);

        chosen.overlay_scale = f64::NAN;
        chosen.normalize_user_values();
        assert_eq!(chosen.overlay_scale, OVERLAY_SCALE_DEFAULT);
    }

    #[test]
    fn redacted_settings_do_not_expose_saved_keys() {
        let s = Settings {
            ai_api_key: "gemini-secret".into(),
            oai_stt_key: "stt-secret".into(),
            deepgram_key: "deepgram-secret".into(),
            rewrite_key: "rewrite-secret".into(),
            ..Settings::default()
        };
        let r = s.redacted_for_renderer();
        assert!(r.ai_api_key.is_empty());
        assert!(r.oai_stt_key.is_empty());
        assert!(r.deepgram_key.is_empty());
        assert!(r.rewrite_key.is_empty());
    }

    #[test]
    fn preserve_empty_secrets_keeps_existing_keys_but_accepts_replacements() {
        let existing = Settings {
            ai_api_key: "old-gemini".into(),
            oai_stt_key: "old-stt".into(),
            deepgram_key: "old-deepgram".into(),
            rewrite_key: "old-rewrite".into(),
            ..Settings::default()
        };
        let mut incoming = Settings {
            rewrite_key: "new-rewrite".into(),
            ..Settings::default()
        };
        incoming.preserve_empty_secrets_from(&existing);
        assert_eq!(incoming.ai_api_key, "old-gemini");
        assert_eq!(incoming.oai_stt_key, "old-stt");
        assert_eq!(incoming.deepgram_key, "old-deepgram");
        assert_eq!(incoming.rewrite_key, "new-rewrite");
    }

    #[test]
    fn custom_auth_header_keeps_token_names_and_drops_garbage() {
        let mut s = Settings {
            rewrite_auth_header: "  x-api-key  ".into(),
            ..Settings::default()
        };
        s.normalize_user_values();
        assert_eq!(s.rewrite_auth_header, "x-api-key");

        for garbage in [
            "x-api-key: value",
            "x api key",
            "x-api-key\r\nurl = http://evil.test",
            "ключ",
        ] {
            let mut s = Settings {
                rewrite_auth_header: garbage.into(),
                ..Settings::default()
            };
            s.normalize_user_values();
            assert_eq!(s.rewrite_auth_header, "", "must reject {garbage:?}");
        }
    }

    #[test]
    fn env_fallback_only_for_known_or_loopback_hosts() {
        assert!(trusted_openai_compat_host("https://api.groq.com/openai/v1"));
        assert!(trusted_openai_compat_host("https://api.openai.com/v1"));
        assert!(trusted_openai_compat_host("https://api.deepseek.com/v1"));
        assert!(trusted_openai_compat_host("https://api.mistral.ai/v1"));
        assert!(trusted_openai_compat_host(
            "https://generativelanguage.googleapis.com/v1beta/openai"
        ));
        assert!(trusted_openai_compat_host("http://localhost:11434/v1"));
        assert!(!trusted_openai_compat_host(
            "https://api.groq.com.evil.test/v1"
        ));
        assert!(!trusted_openai_compat_host("https://custom.example/v1"));

        assert!(trusted_deepgram_host("https://api.deepgram.com"));
        assert!(trusted_deepgram_host("https://api.eu.deepgram.com"));
        assert!(!trusted_deepgram_host("https://api.deepgram.com.evil.test"));
    }
}
