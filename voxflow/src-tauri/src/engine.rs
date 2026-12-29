//! Движок диктовки. Владеет потоком захвата (cpal Stream — !Send) и оркестрирует
//! полный цикл: запись → ресемпл → VAD → ASR → постобработка → инжект → статистика/события.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use rusqlite::Connection;
use tauri::{AppHandle, Emitter};

use crate::app_context::TargetFingerprint;
use crate::audio::{self, Capture};
use crate::settings::Settings;
use crate::system_audio::AutoMuteGuard;
use crate::{db, inject, paths, postprocess};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

/// Звуки старт/стоп (Windows: MessageBeep, без зависимостей; неблокирующий).
#[cfg(windows)]
mod sound {
    use std::time::Duration;

    #[link(name = "kernel32")]
    extern "system" {
        fn Beep(dwFreq: u32, dwDuration: u32) -> i32;
    }
    #[link(name = "user32")]
    extern "system" {
        fn MessageBeep(u_type: u32) -> i32;
    }
    pub fn play(start: bool) {
        // 0x40 = MB_ICONASTERISK (старт), 0x00 = MB_OK (стоп)
        unsafe {
            MessageBeep(if start { 0x40 } else { 0x00 });
        }
    }
    pub fn latch() {
        std::thread::spawn(|| unsafe {
            let _ = Beep(740, 48);
            std::thread::sleep(Duration::from_millis(28));
            let _ = Beep(988, 64);
        });
    }
    pub fn fail() {
        // 0x10 = MB_ICONHAND (звук ошибки) — «не расслышал»
        unsafe {
            MessageBeep(0x10);
        }
    }
}
#[cfg(not(windows))]
mod sound {
    pub fn play(_start: bool) {}
    pub fn latch() {}
    pub fn fail() {}
}

/// Команды движку (из хоткея, трея, UI).
pub enum EngineCmd {
    Start,
    /// Второй down быстрого double-tap: показать latch-подтверждение до
    /// синхронного открытия микрофона/снятия контекста, затем начать запись.
    StartLatched,
    Stop,
    /// Первый короткий tap возможного double-tap. Запись завершается и
    /// отбрасывается без запуска финального ASR.
    StopTap,
    Toggle,
    Cancel,
    ImproveSelection,
    /// Privacy-safe signal from the global keyboard hook: the user changed
    /// text shortly after a VoxFlow insertion. The actual key/character is
    /// deliberately not carried or logged; the engine reads the focused field
    /// through Accessibility/UIA after a short debounce.
    ManualEdit,
    /// Фоновый прогрев движков под ТЕКУЩИЕ настройки (шлётся после смены
    /// языка из трея/UI): без него первый Start после переключения на en/auto
    /// синхронно грузит ~650 МБ Parakeet и подвешивает поток движка.
    Warmup,
    /// Освободить модели распознавания (смена настроек, удаление модели, D-053).
    /// Ждёт, пока диктовка их отпустит, в отдельном потоке.
    Release(ReleaseTarget),
    Shutdown,
}

const PARAGRAPH_GAP_SAMPLES: usize = 8 * 16000;
const DICTATION_CONTEXT_RECENT_LIMIT: usize = 6;
const DICTATION_CONTEXT_RECENT_CHARS: usize = 1200;
const DICTATION_CONTEXT_SUMMARY_CHARS: usize = 700;
const DICTATION_CONTEXT_ITEM_CHARS: usize = 360;
const ASR_PROMPT_MAX_CHARS: usize = 1100;
const ASR_PROMPT_PREVIOUS_CHARS: usize = 280;
const ASR_PROMPT_TERM_LIMIT: usize = 36;
const ASR_PROMPT_SNIPPET_LIMIT: usize = 12;
const ASR_PROMPT_CORRECTION_LIMIT: usize = 16;
const TYPED_CORRECTION_WINDOW: Duration = Duration::from_secs(120);
const TYPED_CORRECTION_DEBOUNCE: Duration = Duration::from_millis(700);
const TYPED_CORRECTION_CONFIRM: Duration = Duration::from_millis(300);
const TYPED_CORRECTION_FIELD_LIMIT: usize = 1600;
const BUILTIN_ASR_TERMS: &[&str] = &[
    "VoxFlow",
    "Wispr Flow",
    "Aqua Voice",
    "Tauri",
    "Rust",
    "whisper.cpp",
    "Codex",
    "OpenAI",
    "Deepgram",
    "Gemini",
    "GigaAM",
    "Parakeet",
];

#[derive(Clone)]
pub struct EngineHandle {
    auto_mute: Arc<Mutex<Option<AutoMuteGuard>>>,
    cancel_active: Arc<AtomicBool>,
    correction_capture_active: Arc<AtomicBool>,
}

impl EngineHandle {
    pub fn restore_auto_mute(&self) {
        restore_auto_mute_arc(&self.auto_mute);
    }

    /// Общий с hotkey признак реально отменяемой работы: активная запись,
    /// финальная обработка или улучшение выделения.
    pub fn cancel_active_flag(&self) -> Arc<AtomicBool> {
        self.cancel_active.clone()
    }

    /// Shared with the keyboard hook. It is true only during the short,
    /// post-insert learning window, so ordinary global typing is ignored.
    pub fn correction_capture_flag(&self) -> Arc<AtomicBool> {
        self.correction_capture_active.clone()
    }
}

impl Drop for EngineHandle {
    fn drop(&mut self) {
        self.restore_auto_mute();
    }
}

/// Состояние ОДНОЙ диктовки для живого стриминга частичных результатов.
/// Создаётся заново в `start_capture_into` на каждый Start, кладётся в
/// `EngineCtx.partial`, чтобы `stop_and_process` мог завершить петлю и продолжить
/// инкрементальную вставку из `injected`/`committed`.
struct PartialState {
    /// Флаг остановки петли частичных результатов.
    stop: Arc<AtomicBool>,
    /// Хэндл потока петли: завершившийся join забираем, занятый безопасно детачим,
    /// чтобы Stop никогда не блокировал следующий Start.
    join: Option<JoinHandle<()>>,
    /// Что физически НАПЕЧАТАНО в поле за эту диктовку (always: prev для inject_incremental).
    injected: Arc<Mutex<String>>,
    /// auto: уже зафиксированный (стабильный) префикс, напечатанный в поле.
    committed: Arc<Mutex<String>>,
    /// Сработал ли запрет живой вставки (сменилось окно/поле) — остаётся true до конца диктовки.
    abort: Arc<AtomicBool>,
    /// Активное окно на старте — отпечаток целевого поля.
    start_fp: TargetFingerprint,
    /// Режим вставки на момент старта: "never" | "auto" | "always".
    stream_mode: String,
    /// Чем занята петля (для лога остановки).
    kind: PartialKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PartialKind {
    Local,
    Cloud,
}

fn finish_partial_without_blocking(join: JoinHandle<()>, kind: PartialKind) {
    if join.is_finished() {
        let _ = join.join();
        return;
    }
    dbg_log(match kind {
        PartialKind::Local | PartialKind::Cloud => {
            "stop: preview ещё занят — детачим без блокировки следующего Start"
        }
    });
    // Dropping JoinHandle detaches; the stop flag makes the worker exit at its
    // next cancellation point without holding the engine command queue.
}

#[cfg(any(test, target_os = "macos"))]
fn insertion_permission_blocks_capture(is_macos: bool, post_event_allowed: bool) -> bool {
    is_macos && !post_event_allowed
}

const NORECOG_FEEDBACK_MIN_CAPTURE_MS: u64 = 500;

fn should_emit_norecog(capture_ms: u64) -> bool {
    // Первый tap double-tap жеста обычно даёт 150–400 мс буфера (включая
    // macOS target lookup). Это управляющий жест, а не неудачная диктовка.
    capture_ms >= NORECOG_FEEDBACK_MIN_CAPTURE_MS
}

#[derive(Default)]
struct DictationMemory {
    target_fp: Option<DictationMemoryTarget>,
    summary: String,
    recent: VecDeque<DictationMemoryItem>,
}

#[derive(Clone, PartialEq, Eq)]
struct DictationMemoryTarget {
    exe: String,
    title: String,
    window_id: String,
    field_id: String,
}

#[derive(Clone)]
struct DictationMemoryItem {
    text: String,
    hard_boundary: bool,
    truncated_start: bool,
}

struct LastInject {
    text: String,
    at: Instant,
    target_fp: TargetFingerprint,
    field_id: String,
    field_role: String,
    field_subrole: String,
    field_before: String,
    manual_edit_at: Option<Instant>,
    pending_observation: Option<TypedCorrectionObservation>,
}

struct TypedCorrectionObservation {
    field_text: String,
    edit_epoch: Instant,
    observed_at: Instant,
}

impl LastInject {
    fn mark_manual_edit(&mut self, now: Instant) {
        self.manual_edit_at = Some(now);
        // Any new mutating key invalidates snapshots captured for the previous
        // typing epoch. The hook intentionally retains no key or character.
        self.pending_observation = None;
    }
}

#[derive(Clone)]
struct EngineCtx {
    app: AppHandle,
    db: Arc<Mutex<Connection>>,
    settings: Arc<Mutex<Settings>>,
    recording: Arc<AtomicBool>,
    /// Последний вставленный текст — для авто-захвата исправлений из буфера обмена.
    last_inject: Arc<Mutex<Option<LastInject>>>,
    /// Keyboard hook is active only after our own successful insertion. The
    /// signal contains no key data and is closed on timeout/window change.
    correction_capture_active: Arc<AtomicBool>,
    /// Сериализация ВСЕЙ эмиссии клавиш (живые вставки тиков + финальная реконсиляция +
    /// обычная вставка). Не даёт нажатиям ДВУХ диктовок (быстрый рестарт латчем/двойным
    /// тапом, когда detached-поток финала прошлой диктовки ещё печатает) чередоваться и
    /// портить текст в целевом поле.
    inject_lock: Arc<Mutex<()>>,
    /// Состояние живого стриминга текущей диктовки (None, если петля не запущена).
    partial: Arc<Mutex<Option<PartialState>>>,
    /// Physical live text transferred to detached finals, by generation. Each
    /// entry is an ownership token: a final commit/reject, Esc, or a Start whose
    /// final is already gone may claim it exactly once while holding the keyboard
    /// and generation locks. Start does NOT take the token of a final still in
    /// flight: that final diffs from the draft (several phrases can be in flight).
    pending_live_draft: Arc<Mutex<PendingLiveDrafts>>,
    /// Целевое окно текущей записи, снятое ДО показа overlay/status.
    active_target: Arc<Mutex<Option<TargetFingerprint>>>,
    /// Последнее внешнее окно, куда можно безопасно возвращать фокус для вставки.
    ///
    /// macOS может на короткое время сделать frontmost наше окно/оверлей или
    /// системное предупреждение. Без этой памяти старт диктовки ошибочно целился
    /// в VoxFlow и финал не вставлялся в пользовательское поле.
    last_external_target: Arc<Mutex<Option<TargetFingerprint>>>,
    /// «Поколение» диктовки. Инкрементируется на каждый старт захвата. Detached-поток
    /// финала запоминает своё поколение и перед вставкой сверяет его с текущим: если
    /// уже стартовала НОВАЯ диктовка (gen вырос) — «осиротевший» поток НЕ вставляет
    /// (защита от многократной вставки при быстрой диктовке подряд, C4). Также служит
    /// суффиксом уникального имени временного WAV (изоляция от гонки на общем файле).
    gen: Arc<AtomicU64>,
    /// Поколение, для которого финальная вставка УЖЕ выполнена. Идемпотентность
    /// вставки: одно поколение вставляется РОВНО один раз (пояс поверх gen-guard) —
    /// даже если два detached-потока финала как-то совпали по gen, второй НЕ дублирует
    /// текст в активном поле. Это вторая линия защиты от «дубля вставки».
    last_injected_gen: Arc<AtomicU64>,
    /// Поколения, отменённые Esc: Esc отменяет только фразу, на которой нажат, а
    /// финалы более ранних фраз в полёте вставляются. Start ничего не отменяет.
    cancelled_gens: CancelledGens,
    /// Очередь финалов в полёте: вставка строго по порядку поколений.
    final_queue: Arc<FinalQueue>,
    /// Резидентный GigaAM-v3 (русский ASR, ONNX/CPU): грузится на warmup и живёт
    /// всю сессию — холодного старта на диктовке нет. Mutex сериализует
    /// партиал-тики и финал (Session::run требует &mut).
    gigaam: Arc<Mutex<Option<crate::gigaam::GigaAm>>>,
    /// Резидентный Parakeet TDT v3 (en + автодетект языка): тот же жизненный цикл,
    /// что у gigaam — ленивый ensure + warmup, ЕСЛИ модель установлена и
    /// language ∈ {en, auto}. Автоматически НЕ скачивается.
    parakeet: Arc<Mutex<Option<crate::parakeet::Parakeet>>>,
    selected: Arc<Mutex<Option<crate::catalog_asr::Recognizer>>>,
    /// Резидентный Silero VAD для ПАРТИАЛ-петли (несёт стриминговый state
    /// поверх тиков — его нельзя сбрасывать чужими вызовами).
    vad: Arc<Mutex<Option<crate::vad::SileroVad>>>,
    /// Отдельный VAD для ФИНАЛОВ (has_speech-гейт, сегментация длинного аудио).
    /// Финал — detached-поток и при быстром рестарте перекрывается с петлёй
    /// СЛЕДУЮЩЕЙ диктовки; общий инстанс ломал бы её стриминговый state.
    vad_final: Arc<Mutex<Option<crate::vad::SileroVad>>>,
    /// Не даёт запускать несколько улучшений выделенного текста одновременно.
    improve_busy: Arc<AtomicBool>,
    /// Короткая память последних финальных вставок для того же окна: помогает
    /// LLM-рерайту продолжать предложение и ставить пунктуацию по контексту.
    dictation_memory: Arc<Mutex<DictationMemory>>,
    /// Guard системного mute на время активной диктовки.
    auto_mute: Arc<Mutex<Option<AutoMuteGuard>>>,
    /// `Esc` имеет смысл только пока действительно идёт запись/финал/улучшение.
    /// Отдельный флаг нужен, потому что `recording=false` уже во время финального ASR.
    cancel_active: Arc<AtomicBool>,
    /// Сериализует смену поколения и `cancel_active` между engine-loop и detached
    /// финалами, чтобы завершение старого финала не очистило флаг новой записи.
    cancel_activity_lock: Arc<Mutex<()>>,
}

/// Поднять рабочий поток движка.
pub fn spawn(
    app: AppHandle,
    rx: Receiver<EngineCmd>,
    db: Arc<Mutex<Connection>>,
    settings: Arc<Mutex<Settings>>,
    recording: Arc<AtomicBool>,
) -> EngineHandle {
    let auto_mute = Arc::new(Mutex::new(None));
    let cancel_active = Arc::new(AtomicBool::new(false));
    let correction_capture_active = Arc::new(AtomicBool::new(false));
    let ctx = EngineCtx {
        app,
        db,
        settings,
        recording,
        last_inject: Arc::new(Mutex::new(None)),
        correction_capture_active: correction_capture_active.clone(),
        inject_lock: Arc::new(Mutex::new(())),
        partial: Arc::new(Mutex::new(None)),
        pending_live_draft: Arc::new(Mutex::new(PendingLiveDrafts::new())),
        active_target: Arc::new(Mutex::new(None)),
        last_external_target: Arc::new(Mutex::new(None)),
        gen: Arc::new(AtomicU64::new(0)),
        last_injected_gen: Arc::new(AtomicU64::new(0)),
        cancelled_gens: CancelledGens::default(),
        final_queue: Arc::new(FinalQueue::default()),
        gigaam: Arc::new(Mutex::new(None)),
        parakeet: Arc::new(Mutex::new(None)),
        selected: Arc::new(Mutex::new(None)),
        vad: Arc::new(Mutex::new(None)),
        vad_final: Arc::new(Mutex::new(None)),
        improve_busy: Arc::new(AtomicBool::new(false)),
        dictation_memory: Arc::new(Mutex::new(DictationMemory::default())),
        auto_mute: auto_mute.clone(),
        cancel_active: cancel_active.clone(),
        cancel_activity_lock: Arc::new(Mutex::new(())),
    };
    // Прогрев моделей в фоне - первая диктовка не ждёт загрузку.
    let warm = ctx.clone();
    std::thread::spawn(move || warmup(warm));
    // Память внешнего окна: помогает диктовать из фона, даже если собственная
    // панель или macOS privacy-alert коротко перехватили frontmost.
    let target_watch = ctx.clone();
    std::thread::spawn(move || external_target_watcher(target_watch));
    // Простой без диктовки освобождает модели (D-053).
    let idle_watch = ctx.clone();
    let _ = std::thread::Builder::new()
        .name("voxflow-idle-unload".into())
        .spawn(move || idle_unload_watcher(idle_watch));
    std::thread::Builder::new()
        .name("voxflow-engine".into())
        .spawn(move || engine_loop(rx, ctx))
        .expect("spawn engine thread");
    EngineHandle {
        auto_mute,
        cancel_active,
        correction_capture_active,
    }
}

/// Простой файловый лог для диагностики (data_dir/debug.log).
pub fn dbg_log(msg: &str) {
    use std::io::Write;
    let p = paths::data_dir().join("debug.log");
    if let Ok(mut f) = paths::open_private_append(&p) {
        let now = chrono::Local::now().format("%H:%M:%S%.3f");
        let _ = writeln!(f, "[{now}] {msg}");
    }
}

fn remember_external_target(ctx: &EngineCtx, fp: &TargetFingerprint) {
    if fp.is_usable_dictation_target() {
        *ctx.last_external_target.lock() = Some(fp.clone());
    }
}

fn detect_context_with_retry(
    mut detect: impl FnMut() -> crate::app_context::AppContext,
    attempts: usize,
    retry_delay: Duration,
) -> crate::app_context::AppContext {
    let attempts = attempts.max(1);
    let mut current = detect();
    for _ in 1..attempts {
        if !current.is_unknown() {
            break;
        }
        if !retry_delay.is_zero() {
            std::thread::sleep(retry_delay);
        }
        current = detect();
    }
    current
}

fn detect_current_context() -> crate::app_context::AppContext {
    let attempts = if cfg!(target_os = "macos") { 3 } else { 1 };
    detect_context_with_retry(
        crate::app_context::detect,
        attempts,
        Duration::from_millis(15),
    )
}

// Query the compositor only at dictation boundaries, never on the idle watcher's timer.
fn dictation_context() -> crate::app_context::AppContext {
    let context = detect_current_context();
    #[cfg(target_os = "linux")]
    if let Some(window) = crate::linux_env::hyprland_window() {
        return crate::app_context::AppContext {
            window_id: window.id,
            exe: window.class,
            ..context
        };
    }
    context
}

fn resolve_start_target_from_context(
    ctx: &EngineCtx,
    detected_context: &crate::app_context::AppContext,
) -> TargetFingerprint {
    let detected = detected_context.target_fingerprint();
    if detected.is_usable_dictation_target() {
        remember_external_target(ctx, &detected);
        return detected;
    }
    if let Some(prev) = ctx.last_external_target.lock().clone() {
        dbg_log(&format!(
            "start: frontmost {} не цель диктовки — используем последнее внешнее окно {}",
            detected.describe(),
            prev.describe()
        ));
        return prev;
    }
    dbg_log(&format!(
        "start: внешняя цель неизвестна, frontmost {}",
        detected.describe()
    ));
    detected
}

fn external_target_watcher(ctx: EngineCtx) {
    loop {
        if external_target_watcher_should_detect(
            ctx.recording.load(Ordering::SeqCst),
            ctx.cancel_active.load(Ordering::SeqCst),
        ) {
            let current = detect_current_context();
            maybe_learn_typed_correction(&ctx, &current);
            let fp = current.target_fingerprint();
            remember_external_target(&ctx, &fp);
        }
        std::thread::sleep(external_target_watcher_interval());
    }
}

fn external_target_watcher_should_detect(recording: bool, action_active: bool) -> bool {
    !recording && !action_active
}

fn external_target_watcher_interval() -> Duration {
    // macOS detection launches System Events through osascript. Polling it every
    // 350 ms caused process contention and hundreds of milliseconds of avoidable
    // release-to-insert latency. Windows uses direct WinAPI and stays responsive
    // at the original cadence.
    if cfg!(target_os = "macos") {
        Duration::from_millis(1000)
    } else {
        Duration::from_millis(350)
    }
}

#[cfg(test)]
mod external_target_watcher_tests {
    use super::*;

    fn context(exe: &str, window_id: &str) -> crate::app_context::AppContext {
        crate::app_context::AppContext {
            exe: exe.into(),
            title: exe.into(),
            window_id: window_id.into(),
            category: "neutral".into(),
            field_role: String::new(),
            field_subrole: String::new(),
            field_id: String::new(),
            field_text: String::new(),
            selected_text: String::new(),
        }
    }

    #[test]
    fn watcher_only_detects_while_fully_idle() {
        assert!(external_target_watcher_should_detect(false, false));
        assert!(!external_target_watcher_should_detect(true, false));
        assert!(!external_target_watcher_should_detect(false, true));
        assert!(!external_target_watcher_should_detect(true, true));
    }

    #[test]
    fn watcher_uses_platform_appropriate_cadence() {
        let expected = if cfg!(target_os = "macos") { 1000 } else { 350 };
        assert_eq!(
            external_target_watcher_interval(),
            Duration::from_millis(expected)
        );
    }

    #[test]
    fn transient_empty_detection_is_retried() {
        let mut sequence = vec![context("", ""), context("telegram", "pid=42")].into_iter();
        let detected = detect_context_with_retry(
            || sequence.next().expect("enough samples"),
            3,
            Duration::ZERO,
        );
        assert_eq!(detected.exe, "telegram");
        assert!(sequence.next().is_none());
    }

    #[test]
    fn confirmed_target_is_not_retried() {
        let mut calls = 0;
        let detected = detect_context_with_retry(
            || {
                calls += 1;
                context("chrome", "pid=99")
            },
            3,
            Duration::ZERO,
        );
        assert_eq!(detected.exe, "chrome");
        assert_eq!(calls, 1);
    }

    #[test]
    fn repeated_empty_detection_stays_unknown_after_bound() {
        let mut calls = 0;
        let detected = detect_context_with_retry(
            || {
                calls += 1;
                context("", "")
            },
            3,
            Duration::ZERO,
        );
        assert!(detected.is_unknown());
        assert_eq!(calls, 3);
    }
}

/// Одно и то же приложение (без учёта регистра exe), пустой exe — не в счёт.
fn same_app_target(target_fp: &TargetFingerprint, current_fp: &TargetFingerprint) -> bool {
    let target_exe = target_fp.exe();
    !target_exe.is_empty() && target_exe.eq_ignore_ascii_case(current_fp.exe())
}

/// Живо ли ещё окно, снятое при нажатии. На Windows это прямой ответ IsWindow;
/// на macOS дешёвого достоверного аналога нет, поэтому окно считаем живым и
/// цель не переносим — поведение там остаётся прежним.
#[cfg(windows)]
fn target_window_still_alive(target_fp: &TargetFingerprint) -> bool {
    #[link(name = "user32")]
    extern "system" {
        fn IsWindow(hwnd: isize) -> i32;
    }

    match target_fp.windows_hwnd() {
        Some(hwnd) => unsafe { IsWindow(hwnd) != 0 },
        None => true,
    }
}

#[cfg(not(windows))]
fn target_window_still_alive(_target_fp: &TargetFingerprint) -> bool {
    true
}

fn current_or_restored_target(
    ctx: &EngineCtx,
    target_fp: &mut TargetFingerprint,
    stage: &str,
) -> Option<crate::app_context::AppContext> {
    let mut cur = dictation_context();
    let mut cur_fp = cur.target_fingerprint();
    if target_fp.matches(&cur) {
        remember_external_target(ctx, target_fp);
        return Some(cur);
    }

    if target_fp.is_own_app() && cur.is_usable_dictation_target() {
        dbg_log(&format!(
            "финал: target был VoxFlow ({stage}) — переносим цель на текущее внешнее окно {}",
            cur_fp.describe()
        ));
        *target_fp = cur_fp.clone();
        remember_external_target(ctx, target_fp);
        return Some(cur);
    }

    if (cur.is_own_app() || cur.is_transient_system_ui() || cur.is_unknown())
        && target_fp.is_usable_dictation_target()
        && activate_target_for_insert(target_fp)
    {
        let deadline = Instant::now() + Duration::from_millis(650);
        loop {
            std::thread::sleep(Duration::from_millis(25));
            cur = dictation_context();
            cur_fp = cur.target_fingerprint();
            if target_fp.matches(&cur) {
                dbg_log(&format!(
                    "финал: восстановили фокус целевого окна ({stage}) {}",
                    target_fp.describe()
                ));
                remember_external_target(ctx, target_fp);
                return Some(cur);
            }
            if Instant::now() >= deadline
                || (!cur.is_unknown() && !cur.is_own_app() && !cur.is_transient_system_ui())
            {
                break;
            }
        }
    }

    // Electron-приложения (Claude, ChatGPT) пересоздают окно: exe тот же, а
    // HWND, снятый при нажатии, уже мёртв. Раньше это стоило пользователю всей
    // диктовки — текст уходил в буфер обмена с тостом. Если целевое окно
    // физически исчезло, а впереди то же приложение, переносим цель на него.
    if !target_fp.is_own_app()
        && cur.is_usable_dictation_target()
        && same_app_target(target_fp, &cur_fp)
        && !target_window_still_alive(target_fp)
    {
        dbg_log(&format!(
            "финал: окно цели пересоздано ({stage}) — переносим цель на текущее окно {}",
            cur_fp.describe()
        ));
        *target_fp = cur_fp.clone();
        remember_external_target(ctx, target_fp);
        return Some(cur);
    }

    if target_fp.is_own_app() {
        dbg_log(&format!(
            "финал: нет внешней цели для вставки ({stage}); current={}",
            cur_fp.describe()
        ));
        emit_error(
            &ctx.app,
            "Поставьте курсор в поле текста и запустите диктовку из фона",
        );
        return None;
    }

    dbg_log(&format!(
        "финал: окно изменилось ({stage}) — вставка отменена; target={} current={}",
        target_fp.describe(),
        cur_fp.describe()
    ));
    None
}

#[cfg(target_os = "macos")]
fn activate_target_for_insert(target_fp: &TargetFingerprint) -> bool {
    if let Some(pid) = target_fp.macos_pid() {
        if let Some(application) =
            objc2_app_kit::NSRunningApplication::runningApplicationWithProcessIdentifier(pid as i32)
        {
            if application
                .activateWithOptions(objc2_app_kit::NSApplicationActivationOptions::empty())
            {
                return true;
            }
        }
    }

    let Some(bundle) = target_fp.macos_bundle_id() else {
        return false;
    };
    let bundle = bundle.replace('"', "");
    let script = format!(
        r#"try
  tell application id "{bundle}" to activate
  return "ok"
on error
  return "err"
end try"#
    );
    run_osascript_ok(&script)
}

#[cfg(target_os = "macos")]
fn run_osascript_ok(script: &str) -> bool {
    let mut child = match std::process::Command::new("osascript")
        .arg("-e")
        .arg(script)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return false,
    };
    let deadline = Instant::now() + Duration::from_millis(900);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(None) | Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                dbg_log("macOS target activation timed out");
                return false;
            }
        }
    }
    let out = child.wait_with_output();
    match out {
        Ok(out) if out.status.success() => {
            let body = String::from_utf8_lossy(&out.stdout);
            body.contains("ok")
        }
        _ => false,
    }
}

#[cfg(windows)]
fn activate_target_for_insert(target_fp: &TargetFingerprint) -> bool {
    #[link(name = "user32")]
    extern "system" {
        fn IsWindow(hwnd: isize) -> i32;
        fn SetForegroundWindow(hwnd: isize) -> i32;
    }

    let Some(hwnd) = target_fp.windows_hwnd() else {
        return false;
    };
    // This path is used when a VoxFlow window owns foreground activation (for
    // example after clicking Flow Bar), so Windows permits the foreground owner
    // to hand focus back to the previously captured target HWND.
    unsafe { IsWindow(hwnd) != 0 && SetForegroundWindow(hwnd) != 0 }
}

#[cfg(not(any(target_os = "macos", windows)))]
fn activate_target_for_insert(_target_fp: &TargetFingerprint) -> bool {
    false
}

/// Абстракция локального РЕЗИДЕНТНОГО STT (ort, живёт в памяти всю сессию):
/// GigaAM и Parakeet. Партиал-петля и сегментный финал становятся generic.
/// Whisper (sidecar-процесс, вход WAV) и облако на трейт НЕ натягиваем —
/// у них другой жизненный цикл и вход (см. PLAN §2).
pub(crate) trait LocalStt {
    fn transcribe(&mut self, samples_16k: &[f32]) -> anyhow::Result<String>;
}
impl LocalStt for crate::gigaam::GigaAm {
    fn transcribe(&mut self, samples_16k: &[f32]) -> anyhow::Result<String> {
        crate::gigaam::GigaAm::transcribe(self, samples_16k)
    }
}
impl LocalStt for crate::parakeet::Parakeet {
    fn transcribe(&mut self, samples_16k: &[f32]) -> anyhow::Result<String> {
        crate::parakeet::Parakeet::transcribe(self, samples_16k)
    }
}

/// Preview startup must never wait for a resident model to load. `Start` runs
/// on the single engine command thread; blocking here also delays a queued
/// `Stop`, which is especially visible during rapid key presses. Background
/// warmup/final ASR may own the mutex, so use `try_lock` and skip this optional
/// preview for the current utterance when the model is not already resident.
fn resident_model_ready<T>(engine: &Arc<Mutex<Option<T>>>) -> bool {
    engine
        .try_lock()
        .map(|guard| guard.is_some())
        .unwrap_or(false)
}

// ─────────────── Выгрузка моделей в простое (D-053) ───────────────

/// Как часто поток простоя смотрит на активность. Точность выгрузки - до
/// этого шага; сама проверка дешёвая (атомики и try_lock).
const IDLE_POLL: Duration = Duration::from_secs(20);

/// Последняя активность диктовки, мс от старта процесса.
static LAST_ACTIVITY_MS: AtomicU64 = AtomicU64::new(0);

fn process_clock() -> Duration {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed()
}

/// Отметить активность: нажатие хоткея, запись, финал. От неё считается простой.
fn touch_activity() {
    LAST_ACTIVITY_MS.store(process_clock().as_millis() as u64, Ordering::SeqCst);
}

fn idle_for() -> Duration {
    process_clock().saturating_sub(Duration::from_millis(
        LAST_ACTIVITY_MS.load(Ordering::SeqCst),
    ))
}

/// Прогрев в своём потоке. Отметка активности до и после загрузки: иначе после
/// долгого простоя поток выгрузки снимет только что прогретую модель (D-053).
fn spawn_warmup(job: impl FnOnce() + Send + 'static) -> std::thread::JoinHandle<()> {
    touch_activity();
    std::thread::spawn(move || {
        job();
        touch_activity();
    })
}

/// Пора ли выгружать: выгрузка включена и простой не меньше заданных минут.
fn idle_unload_due(enabled: bool, after_min: u32, idle: Duration) -> bool {
    enabled && idle >= Duration::from_secs(u64::from(after_min.clamp(1, 1440)) * 60)
}

/// Что сейчас пользуется моделями. Любой флаг - выгружать нельзя (D-024).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Activity {
    recording: bool,
    /// Финал в полёте (`cancel_active` или билет `final_queue`) или улучшение выделенного.
    final_or_improve: bool,
    /// Петля живого превью ещё жива.
    preview: bool,
}

impl Activity {
    fn of(ctx: &EngineCtx) -> Self {
        Self::from_parts(
            ctx.recording.load(Ordering::SeqCst),
            ctx.cancel_active.load(Ordering::SeqCst) || ctx.improve_busy.load(Ordering::SeqCst),
            ctx.partial.try_lock().map(|p| p.is_some()).unwrap_or(true),
            &ctx.final_queue,
        )
    }

    fn from_parts(
        recording: bool,
        cancel_or_improve: bool,
        preview: bool,
        finals: &FinalQueue,
    ) -> Self {
        Activity {
            recording,
            // Финал прошлой фразы держит билет, даже когда новая фраза уже сняла
            // cancel_active: между ensure_* и lock() модель должна остаться (D-024).
            final_or_improve: cancel_or_improve || finals.any_in_flight(),
            preview,
        }
    }

    fn busy(self) -> bool {
        self.recording || self.final_or_improve || self.preview
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum SlotRelease {
    /// Модель освобождена.
    Freed,
    /// Слот и так пуст.
    Empty,
    /// Модель нужна по текущим настройкам - оставлена.
    Kept,
    /// Моделью пользуются (диктовка или чужой замок) - попробовать позже.
    Busy,
}

/// Освободить модель в слоте, если ей никто не пользуется. Замок берётся
/// только `try_lock`: финал или тик превью, держащие модель, не ждут выгрузку,
/// выгрузка ждёт их до следующей попытки.
fn release_slot<T>(
    slot: &Mutex<Option<T>>,
    activity: Activity,
    wanted: impl Fn(&T) -> bool,
) -> SlotRelease {
    release_slot_with(slot, activity, wanted, drop)
}

/// То же, но освобождённое значение отдаётся `dispose` (процессу нужен kill).
fn release_slot_with<T>(
    slot: &Mutex<Option<T>>,
    activity: Activity,
    wanted: impl Fn(&T) -> bool,
    dispose: impl FnOnce(T),
) -> SlotRelease {
    if activity.busy() {
        return SlotRelease::Busy;
    }
    let Some(mut guard) = slot.try_lock() else {
        return SlotRelease::Busy;
    };
    match guard.as_ref() {
        None => SlotRelease::Empty,
        Some(model) if !wanted(model) => SlotRelease::Kept,
        Some(_) => {
            if let Some(model) = guard.take() {
                dispose(model);
            }
            SlotRelease::Freed
        }
    }
}

/// Какие модели распознавания нужны при этих настройках. Те же правила, что у
/// маршрута финала (`local_route_with_parakeet`) и прогрева (`warmup`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct NeededModels {
    pub gigaam: bool,
    pub parakeet: bool,
}

pub(crate) fn needed_models(s: &Settings, parakeet_ready: bool) -> NeededModels {
    match local_route_with_parakeet(s, parakeet_ready) {
        LocalRoute::GigaAm => NeededModels {
            gigaam: true,
            ..NeededModels::default()
        },
        LocalRoute::Parakeet => NeededModels {
            parakeet: true,
            ..NeededModels::default()
        },
        LocalRoute::Auto => NeededModels {
            gigaam: true,
            parakeet: parakeet_ready,
        },
    }
}

/// Имена каталожных моделей, которые используются при этих настройках:
/// по ним «Модели» показывают метку «Не используется».
pub(crate) fn models_in_use(
    s: &Settings,
    parakeet_ready: bool,
    variant: Option<crate::models::GigaVariant>,
) -> BTreeSet<String> {
    use crate::models::{GigaVariant, GIGAAM_FP32_NAME, GIGAAM_NAME, PARAKEET_NAME};
    let need = needed_models(s, parakeet_ready);
    let mut used = BTreeSet::new();
    if !s.local_asr_model.is_empty() {
        used.insert(s.local_asr_model.clone());
    }
    if need.gigaam {
        match variant {
            Some(GigaVariant::Fp32) => used.insert(GIGAAM_FP32_NAME.to_string()),
            Some(GigaVariant::Int8) => used.insert(GIGAAM_NAME.to_string()),
            None => false,
        };
    }
    if need.parakeet {
        used.insert(PARAKEET_NAME.to_string());
    }
    used
}

/// Какие модели освобождать.
#[derive(Clone, Debug, PartialEq)]
pub enum ReleaseTarget {
    /// Все модели распознавания - простой.
    All,
    /// Те, что не нужны при текущих настройках - смена языка или движка.
    Unneeded,
    /// Одна модель по каталожному имени - её удалили с диска.
    Model(String),
}

/// Освободить модели распознавания по цели. Возвращает `true`, когда всё
/// нужное освобождено (или уже пусто), `false` - кто-то занят, повторить позже.
/// Под `cancel_activity_lock`: Start ставит `cancel_active` под тем же замком,
/// поэтому новая диктовка не начнётся между проверкой и освобождением.
fn release_models(ctx: &EngineCtx, target: &ReleaseTarget, reason: &str) -> bool {
    use crate::models::{GIGAAM_FP32_NAME, GIGAAM_NAME, PARAKEET_NAME};
    let s = ctx.settings.lock().clone();
    let need = needed_models(&s, crate::parakeet::dir_ready(&paths::parakeet_dir()));
    let _activity = ctx.cancel_activity_lock.lock();
    let activity = Activity::of(ctx);
    let gigaam = release_slot(&ctx.gigaam, activity, |g| match target {
        ReleaseTarget::All => true,
        ReleaseTarget::Unneeded => !need.gigaam,
        ReleaseTarget::Model(name) => {
            (name == GIGAAM_FP32_NAME && g.fp32) || (name == GIGAAM_NAME && !g.fp32)
        }
    });
    let parakeet = release_slot(&ctx.parakeet, activity, |_| match target {
        ReleaseTarget::All => true,
        ReleaseTarget::Unneeded => !need.parakeet,
        ReleaseTarget::Model(name) => name == PARAKEET_NAME,
    });
    let selected = release_slot(&ctx.selected, activity, |m| match target {
        ReleaseTarget::All => true,
        ReleaseTarget::Unneeded => !m.matches(&s),
        ReleaseTarget::Model(name) => name == &m.name,
    });
    drop(_activity);
    let freed: Vec<&str> = [
        ("gigaam", gigaam),
        ("parakeet", parakeet),
        ("catalog", selected),
    ]
    .iter()
    .filter(|(_, r)| *r == SlotRelease::Freed)
    .map(|(n, _)| *n)
    .collect();
    if !freed.is_empty() {
        dbg_log(&format!("выгрузка ({reason}): {}", freed.join(", ")));
    }
    ![gigaam, parakeet, selected].contains(&SlotRelease::Busy)
}

/// Повторять освобождение, пока диктовка не отпустит модели. Отдельный поток:
/// канал команд движка не ждёт.
fn release_models_when_free(ctx: EngineCtx, target: ReleaseTarget, reason: &'static str) {
    let _ = std::thread::Builder::new()
        .name("voxflow-model-release".into())
        .spawn(move || {
            // Час с запасом: дольше диктовка не держит модели.
            for _ in 0..(3600 * 4) {
                if release_models(&ctx, &target, reason) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(250));
            }
        });
}

/// Выгрузить все модели распознавания (простой). Встроенный llama-server
/// выгружает свой таймер в `local_llm::stop_if_idle`.
fn unload_asr_models(ctx: &EngineCtx, reason: &str) -> bool {
    release_models(ctx, &ReleaseTarget::All, reason)
}

fn any_asr_resident(ctx: &EngineCtx) -> bool {
    let resident = |busy_or_some: Option<bool>| busy_or_some.unwrap_or(true);
    resident(ctx.gigaam.try_lock().map(|g| g.is_some()))
        || resident(ctx.parakeet.try_lock().map(|p| p.is_some()))
        || resident(ctx.selected.try_lock().map(|m| m.is_some()))
}

/// Поток простоя: раз в `IDLE_POLL` смотрит, не пора ли освободить память.
fn idle_unload_watcher(ctx: EngineCtx) {
    touch_activity();
    loop {
        std::thread::sleep(IDLE_POLL);
        if Activity::of(&ctx).busy() {
            touch_activity();
            continue;
        }
        let (enabled, after_min) = {
            let s = ctx.settings.lock();
            (s.asr_unload_idle, s.asr_unload_after_min)
        };
        if !enabled {
            continue;
        }
        let after = Duration::from_secs(u64::from(after_min.clamp(1, 1440)) * 60);
        if crate::local_llm::stop_if_idle(after) {
            dbg_log("выгрузка (простой): встроенный ИИ");
        }
        if idle_unload_due(enabled, after_min, idle_for()) && any_asr_resident(&ctx) {
            unload_asr_models(&ctx, "простой");
        }
    }
}

/// Start после выгрузки: модели, нужные маршруту, грузятся в фоне, пока
/// человек говорит. Аудио копится в буфере захвата, финал дождётся модели.
fn preload_for_dictation(ctx: &EngineCtx) {
    let s = ctx.settings.lock().clone();
    let need = needed_models(&s, crate::parakeet::dir_ready(&paths::parakeet_dir()));
    // try_lock занят - модель уже грузится или работает, второй прогрев не нужен.
    let empty = |slot: Option<bool>| slot == Some(true);
    let gigaam_missing = need.gigaam
        && crate::models::gigaam_available()
        && empty(ctx.gigaam.try_lock().map(|g| g.is_none()));
    let parakeet_missing = need.parakeet && empty(ctx.parakeet.try_lock().map(|p| p.is_none()));
    let selected_missing = !s.local_asr_model.is_empty()
        && ctx
            .selected
            .try_lock()
            .is_some_and(|m| m.as_ref().is_none_or(|r| !r.matches(&s)));
    if gigaam_missing || parakeet_missing || selected_missing {
        dbg_log("start: модель выгружена - грузим, пока идёт запись");
        let wctx = ctx.clone();
        std::thread::spawn(move || warmup(wctx));
    }
    if s.ai_backend == "builtin" && !crate::local_llm::server_status().running {
        crate::local_llm::warmup(&s);
    }
}

/// Маршрут локального распознавания по настройкам (роутер языков, PLAN §2).
/// Считается заново на каждый старт/финал — установка модели Parakeet
/// подхватывается без перезапуска.
#[derive(Clone, Copy, PartialEq, Debug)]
enum LocalRoute {
    /// Явный ru.
    GigaAm,
    /// Явный en при установленном Parakeet.
    Parakeet,
    /// Всё остальное: GigaAM, английский - Parakeet (если установлен), D-065.
    Auto,
}

fn local_route(s: &Settings) -> LocalRoute {
    let parakeet_ready = crate::parakeet::dir_ready(&paths::parakeet_dir());
    local_route_with_parakeet(s, parakeet_ready)
}

fn local_route_with_parakeet(s: &Settings, parakeet_ready: bool) -> LocalRoute {
    match s.language.trim().to_ascii_lowercase().as_str() {
        "ru" | "russian" => LocalRoute::GigaAm,
        "en" | "english" if parakeet_ready => LocalRoute::Parakeet,
        _ => LocalRoute::Auto,
    }
}

/// Бейдж языка по скрипту текста (контракт overlay): кириллица → "ru",
/// латиница → "en", не разобрать (пусто/цифры) → None (бейдж скрыт).
fn detect_lang_label(text: &str) -> Option<&'static str> {
    if text.trim().is_empty() {
        return None;
    }
    if crate::parakeet::is_mostly_cyrillic(text) {
        return Some("ru");
    }
    if text.chars().any(|c| c.is_ascii_alphabetic()) {
        return Some("en");
    }
    None
}

fn word_count(text: &str) -> usize {
    text.split_whitespace()
        .filter(|w| w.chars().any(char::is_alphabetic))
        .count()
}

fn has_cyrillic(text: &str) -> bool {
    text.chars().any(|c| ('\u{0400}'..='\u{04FF}').contains(&c))
}

/// Сколько слов текста написано кириллицей.
pub(crate) fn cyrillic_word_count(text: &str) -> usize {
    text.split_whitespace()
        .filter(|w| w.chars().any(|c| ('\u{0400}'..='\u{04FF}').contains(&c)))
        .count()
}

/// Текст похож на русскую речь: либо кириллицы больше латиницы, либо в нём
/// хотя бы два кириллических слова и они составляют не меньше трети слов.
/// Второе правило покрывает смешанную диктовку с английскими терминами
/// («открой Settings в VS Code и нажми Save»): GigaAM v3 пишет такие термины
/// латиницей, и по одному только числу букв фраза выглядела «нерусской».
fn looks_like_russian_speech(text: &str) -> bool {
    let t = text.trim();
    if t.is_empty() {
        return false;
    }
    if crate::parakeet::is_mostly_cyrillic(t) {
        return true;
    }
    let cyr = cyrillic_word_count(t);
    cyr >= 2 && cyr * 3 >= word_count(t)
}

/// Текст GigaAM похож на русскую речь (кириллицы больше латиницы или смешанная
/// фраза с терминами). Словарь GigaAM v3 содержит латиницу: английскую речь он
/// обычно отдаёт латинским мусором, тогда решает Parakeet.
fn gigaam_auto_final_trusted(text: &str) -> bool {
    looks_like_russian_speech(text)
}

/// GigaAM не узнал русский - Parakeet принимается, если отдал латиницу без
/// кириллицы (английская речь). Иначе остаётся текст GigaAM.
pub(crate) fn parakeet_auto_final_trusted(text: &str) -> bool {
    let t = text.trim();
    !has_cyrillic(t) && t.chars().any(|c| c.is_ascii_alphabetic())
}

/// Движок живого preview в auto: тот же выбор, что у финала - GigaAM, а
/// нерусский сегмент перераспознаёт Parakeet (GigaAM пишет английский мусором).
struct AutoLangStt {
    ru: Arc<Mutex<Option<crate::gigaam::GigaAm>>>,
    en: Arc<Mutex<Option<crate::parakeet::Parakeet>>>,
}
impl LocalStt for AutoLangStt {
    fn transcribe(&mut self, samples_16k: &[f32]) -> anyhow::Result<String> {
        // Warmup and the previous final own these slots independently. Never
        // block a preview tick on them or permanently pick a cold route.
        let t = {
            let Some(mut slot) = self.ru.try_lock() else {
                // A busy Russian model is not evidence of English speech.
                anyhow::bail!("preview model busy");
            };
            slot.as_mut()
                .map(|g| g.transcribe(samples_16k))
                .transpose()?
        };
        // A missing model made no prediction. Only an actual empty decode
        // should trigger the short-noise gate. Retry if neither model is ready.
        let Some(t) = t else {
            let mut slot = self.en.try_lock();
            let Some(p) = slot.as_mut().and_then(|g| g.as_mut()) else {
                anyhow::bail!("preview model not ready");
            };
            return p.transcribe(samples_16k);
        };
        if !auto_needs_parakeet(&t, samples_16k.len()) {
            return Ok(t);
        }
        if let Some(p) = self.en.try_lock().as_mut().and_then(|g| g.as_mut()) {
            let pt = p.transcribe(samples_16k)?;
            if auto_takes_parakeet(&t, &pt, samples_16k.len()) {
                return Ok(pt);
            }
        }
        Ok(t)
    }
}

/// Бейдж языка живого preview.
///
/// Неспекулятивный маршрут (preview и финал — один движок) держит фиксированный
/// бейдж движка. Спекулятивный (быстрый GigaAM при language=auto, финал делает
/// LID) показывает в плашке и латиницу — GigaAM v3 отдаёт английскую речь
/// латиницей, и до 2.0.20 такой кусок прятался целиком: человек говорил
/// по-английски в пустую плашку. Раз текст виден, бейдж считается по его скрипту,
/// а не по фиксированному «ru» маршрута.
fn preview_lang_badge(
    speculative: bool,
    fixed_lang: Option<&'static str>,
    text: &str,
) -> Option<&'static str> {
    if speculative {
        detect_lang_label(text)
    } else {
        fixed_lang.or_else(|| detect_lang_label(text))
    }
}

/// Заранее поднять и прогреть резидентные модели (GigaAM/Parakeet/VAD),
/// чтобы первая диктовка не ждала загрузку.
fn with_selected<T>(
    ctx: &EngineCtx,
    s: &Settings,
    run: impl FnOnce(&mut crate::catalog_asr::Recognizer) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let mut slot = ctx.selected.lock();
    if slot.as_ref().is_none_or(|m| !m.matches(s)) {
        *slot = None;
        *slot = Some(crate::catalog_asr::Recognizer::load(s)?);
    }
    run(slot.as_mut().unwrap())
}

fn warmup(ctx: EngineCtx) {
    // This already runs off the engine command thread. Delaying it by 1.2 s
    // widened the interval in which the first dictation collided with a cold
    // model/JIT warmup; start immediately so the resident server is useful by
    // the time the user reaches the hotkey.
    let s = ctx.settings.lock().clone();
    dbg_log(&format!("warmup: language={}", s.language));
    // VAD грузим всегда (2 МБ, мгновенно) — гейт тишины нужен во всех режимах.
    // Два инстанса: петля партиалов (стриминговый state) и финалы — раздельно.
    // Уже загружен - не трогаем: warmup зовётся и в начале диктовки, а VAD
    // превью несёт стриминговый state.
    if ctx.vad.lock().is_none() || ctx.vad_final.lock().is_none() {
        let t = Instant::now();
        let p = paths::vad_model_path(Some(&ctx.app));
        match (
            crate::vad::SileroVad::load(&p),
            crate::vad::SileroVad::load(&p),
        ) {
            (Ok(v1), Ok(v2)) => {
                *ctx.vad.lock() = Some(v1);
                *ctx.vad_final.lock() = Some(v2);
                dbg_log(&format!("warmup: vad×2 за {} мс", t.elapsed().as_millis()));
            }
            (r1, r2) => dbg_log(&format!(
                "warmup: vad ОШИБКА: {:?}/{:?}",
                r1.err().map(|e| e.to_string()),
                r2.err().map(|e| e.to_string())
            )),
        }
    }
    // Полная GigaAM скачалась -> подменяем int8 в фоне, без участия диктовки.
    // Подписка одна на процесс: warmup зовётся на каждый EngineCmd::Warmup.
    static FP32_LISTENING: AtomicBool = AtomicBool::new(false);
    if !FP32_LISTENING.swap(true, Ordering::SeqCst) {
        use tauri::Listener;
        let c = ctx.clone();
        ctx.app.listen("model:done", move |ev| {
            if ev
                .payload()
                .contains(&format!("\"{}\"", crate::models::GIGAAM_FP32_NAME))
            {
                upgrade_gigaam_in_background(c.clone());
            }
        });
    }
    // Прогрев резидентного движка по маршруту (роутер языков, PLAN §2).
    let warm_gigaam = |ctx: &EngineCtx| match ensure_gigaam(ctx, &s) {
        Ok(()) => {
            if let Some(g) = ctx.gigaam.lock().as_mut() {
                let t = Instant::now();
                let _ = g.transcribe(&vec![0.0f32; 8000]);
                dbg_log(&format!(
                    "warmup: gigaam прогрет за {} мс",
                    t.elapsed().as_millis()
                ));
            }
        }
        Err(e) => dbg_log(&format!(
            "warmup: gigaam ОШИБКА: {e:#} (модель скачается при первом запуске)"
        )),
    };
    let warm_parakeet = |ctx: &EngineCtx| match ensure_parakeet(ctx, &s) {
        Ok(()) => {
            if let Some(p) = ctx.parakeet.lock().as_mut() {
                let t = Instant::now();
                let _ = p.transcribe(&vec![0.0f32; 8000]);
                dbg_log(&format!(
                    "warmup: parakeet прогрет за {} мс",
                    t.elapsed().as_millis()
                ));
            }
        }
        Err(e) => dbg_log(&format!("warmup: parakeet ОШИБКА: {e:#}")),
    };
    let need = needed_models(&s, crate::parakeet::dir_ready(&paths::parakeet_dir()));
    if need.gigaam && crate::models::gigaam_available() {
        warm_gigaam(&ctx);
    }
    if need.parakeet {
        warm_parakeet(&ctx);
    }
    if !s.local_asr_model.is_empty() && !s.cloud_stt_active() {
        if let Err(e) = with_selected(&ctx, &s, |_| Ok(())) {
            log::warn!("Не удалось прогреть {}: {e:#}", s.local_asr_model);
        }
    }
}

fn engine_loop(rx: Receiver<EngineCmd>, ctx: EngineCtx) {
    // Capture (cpal Stream) создаётся и уничтожается только здесь — он !Send.
    let mut capture: Option<Capture> = None;
    while let Ok(cmd) = rx.recv() {
        // Паника в обработчике команды не должна убивать поток движка: иначе
        // хоткей молча перестаёт работать до перезапуска приложения.
        let shutdown = run_guarded("engine_loop", || {
            match cmd {
                EngineCmd::Start => start_capture_into(&mut capture, &ctx, false),
                EngineCmd::StartLatched => {
                    start_capture_into(&mut capture, &ctx, true);
                }
                EngineCmd::Stop => stop_and_process(&mut capture, &ctx),
                EngineCmd::StopTap => stop_tap_and_process(&mut capture, &ctx),
                EngineCmd::Toggle => {
                    if capture.is_some() {
                        stop_and_process(&mut capture, &ctx);
                    } else {
                        start_capture_into(&mut capture, &ctx, false);
                    }
                }
                EngineCmd::Cancel => cancel_current(&mut capture, &ctx),
                EngineCmd::ImproveSelection => improve_selection(&ctx),
                EngineCmd::ManualEdit => note_manual_edit(&ctx),
                EngineCmd::Warmup => {
                    // В отдельном потоке: warmup сам спит и грузит модели —
                    // канал команд блокировать нельзя (Start/Stop должны жить).
                    let wctx = ctx.clone();
                    spawn_warmup(move || warmup(wctx));
                }
                EngineCmd::Release(target) => {
                    let reason = match target {
                        ReleaseTarget::All => "по запросу",
                        ReleaseTarget::Unneeded => "смена настроек",
                        ReleaseTarget::Model(_) => "модель удалена",
                    };
                    release_models_when_free(ctx.clone(), target, reason);
                }
                EngineCmd::Shutdown => {
                    let _activity = ctx.cancel_activity_lock.lock();
                    ctx.gen.fetch_add(1, Ordering::SeqCst);
                    ctx.cancel_active.store(false, Ordering::SeqCst);
                    close_correction_capture(&ctx);
                    restore_auto_mute(&ctx);
                    return true;
                }
            }
            false
        });
        match shutdown {
            Some(true) => break,
            Some(false) => {}
            None => set_status(&ctx, "idle"),
        }
    }
}

/// Выполнить `f`, превратив панику в лог и `None`. Потоки движка и финала сами
/// не умеют сообщить о панике: без этого плашка навсегда застревала в
/// «распознаю», а поток команд умирал.
fn run_guarded<T>(what: &str, f: impl FnOnce() -> T) -> Option<T> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(v) => Some(v),
        Err(payload) => {
            let msg = payload
                .downcast_ref::<&str>()
                .map(|m| (*m).to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_default();
            log::error!("{what}: паника: {msg}");
            None
        }
    }
}

fn notify_hotkey_latch(ctx: &EngineCtx) {
    if ctx.settings.lock().play_sounds {
        sound::latch();
    }
    let _ = ctx.app.emit(
        "hotkey_latch",
        serde_json::json!({
            "message": "Без удержания",
            "detail": "Двойное нажатие"
        }),
    );
    dbg_log("hotkey: double-press latch enabled");
}

#[cfg(target_os = "macos")]
fn macos_insertion_preflight(ctx: &EngineCtx) -> bool {
    let allowed = crate::macos_permissions::post_event_allowed();
    if !insertion_permission_blocks_capture(true, allowed) {
        return true;
    }
    dbg_log("start: Accessibility/Post Event missing — capture blocked before microphone open");
    crate::macos_permissions::request_post_event_once();
    crate::macos_permissions::open_accessibility_settings();
    emit_error(
        &ctx.app,
        "Разрешите VoxFlow в macOS Privacy & Security -> Accessibility для вставки текста, затем повторите диктовку",
    );
    set_status(ctx, "idle");
    false
}

fn start_capture_into(capture: &mut Option<Capture>, ctx: &EngineCtx, latched: bool) {
    if capture.is_some()
        || (ctx.cancel_active.load(Ordering::SeqCst) && ctx.final_queue.any_in_flight())
    {
        return;
    }
    // A new dictation ends the previous correction-learning opportunity before
    // its hotkey can be mistaken for an edit of the last inserted sentence.
    close_correction_capture(ctx);
    // Новое физическое нажатие атомарно забирает ownership старого живого
    // черновика и инвалидирует detached-финал БЕЗ platform context lookup.
    // Само безопасное стирание выполняется уже после открытия микрофона: на
    // macOS Accessibility может отвечать 150–650 мс, и ожидание до CoreAudio
    // обрезало бы начало короткой фразы.
    let (start_gen, inherited_live_draft) = advance_generation_for_start(ctx);
    // Простой считается от последней диктовки (D-053).
    touch_activity();
    // Визуальный отклик также не ждёт CoreAudio/platform context. Overlay не получает
    // фокус, поэтому цель всё равно снимается с внешнего приложения ниже.
    set_status_with_latch(ctx, "recording", latched);
    if latched {
        // The generation-aware status above atomically prevents a rec→latch
        // flash. Keep the dedicated event for its confirmation sound/message.
        notify_hotkey_latch(ctx);
    }
    #[cfg(target_os = "macos")]
    if !macos_insertion_preflight(ctx) {
        erase_claimed_live_draft_with_fresh_context(ctx, inherited_live_draft.as_ref(), start_gen);
        *ctx.active_target.lock() = None;
        clear_cancel_active_if_current(ctx, start_gen);
        return;
    }
    let (device, play, auto_mute) = {
        let s = ctx.settings.lock();
        (s.input_device.clone(), s.play_sounds, s.auto_mute)
    };
    match audio::start_capture(&device) {
        Ok(c) => {
            // Открываем CoreAudio ДО гарда модели. На macOS именно этот
            // первый доступ запускает TCC-запрос микрофона. На чистой
            // установке модель ещё может скачиваться; если проверить её
            // раньше, до микрофона код не доходит и macOS не показывает prompt.
            // Поток тут же дропается, если локальный ASR пока не готов.
            {
                let s = ctx.settings.lock();
                // Облако «активно» только при наличии ключа — иначе провайдер
                // openai_compat/deepgram de-facto уходит в локальное распознавание.
                let use_cloud_stt = s.cloud_stt_active();
                let use_cloud_gemini = s.cloud_asr
                    && s.ai_backend == "gemini"
                    && crate::gemini::available(&s.ai_api_key);
                let use_cloud = use_cloud_stt || use_cloud_gemini;
                if !use_cloud && no_model_installed(&s) {
                    drop(s);
                    drop(c);
                    erase_claimed_live_draft_with_fresh_context(
                        ctx,
                        inherited_live_draft.as_ref(),
                        start_gen,
                    );
                    *ctx.active_target.lock() = None;
                    dbg_log("start: модель не установлена — запись не начинаем, предупреждаем");
                    emit_no_model(&ctx.app);
                    set_status(ctx, "idle");
                    clear_cancel_active_if_current(ctx, start_gen);
                    return;
                }
            }
            // Capture is already running while we resolve the target. Target
            // discovery can synchronously consult macOS accessibility APIs, so
            // doing it before opening CoreAudio clipped the beginning of short
            // utterances. It still happens before every status/overlay event,
            // which preserves the original anti-focus-steal guarantee.
            let detected_context = dictation_context();
            let mut target_fp = resolve_start_target_from_context(ctx, &detected_context);
            // The microphone is already recording. If the previous detached
            // final left a physical partial in this same field, remove exactly
            // that ledger entry before any partial loop for the new generation
            // can emit keys. Refresh the snapshot only when text was erased so
            // correction learning sees the actual post-cleanup field contents.
            if erase_claimed_live_draft_locked_to_generation(
                ctx,
                inherited_live_draft.as_ref(),
                start_gen,
                &detected_context,
            ) {
                let refreshed_context = dictation_context();
                target_fp = resolve_start_target_from_context(ctx, &refreshed_context);
            }
            dbg_log(&format!("start: target {}", target_fp.describe()));
            *ctx.active_target.lock() = Some(target_fp.clone());
            // Пояс безопасности (C2): старт-звук играем ТОЛЬКО на честном переходе
            // «не писали → пишем». Если запись уже шла (Start поверх ещё активной
            // диктовки при rapid-fire) — звук не переигрываем.
            let was_recording = ctx.recording.swap(true, Ordering::SeqCst);
            if auto_mute && !was_recording {
                match AutoMuteGuard::engage() {
                    Ok(guard) => {
                        *ctx.auto_mute.lock() = Some(guard);
                        dbg_log("auto-mute: system output muted for dictation");
                    }
                    Err(e) => log::warn!("auto-mute engage failed: {e:#}"),
                }
            }
            if play && !was_recording {
                sound::play(true);
            }
            // Выгруженная в простое модель начинает грузиться сразу, пока
            // человек говорит: микрофон уже пишет, финал дождётся модели (D-053).
            preload_for_dictation(ctx);
            // Облачной постобработке - соединение заранее, пока человек говорит (D-059).
            let rewrite_settings = ctx.settings.lock().clone();
            std::thread::spawn(move || crate::rewrite::prewarm(&rewrite_settings));
            maybe_start_partial_loop(&c, ctx, &target_fp);
            // Петля уровня громкости для orb-визуализатора (событие "level").
            spawn_level_loop(&c, ctx);
            *capture = Some(c);
        }
        Err(err) => {
            erase_claimed_live_draft_with_fresh_context(
                ctx,
                inherited_live_draft.as_ref(),
                start_gen,
            );
            *ctx.active_target.lock() = None;
            log::error!("start_capture: {err:#}");
            emit_error(&ctx.app, &format!("Не удалось открыть микрофон: {err}"));
            set_status(ctx, "idle");
            clear_cancel_active_if_current(ctx, start_gen);
        }
    }
}

// With only Parakeet installed, it also handles the final pass directly.
// An absent Russian model must not trigger the 1.5 s noise gate intended
// for a present GigaAM model that explicitly returned an empty transcript.
fn auto_preview_route(russian: bool, english: bool) -> Option<LocalRoute> {
    match (russian, english) {
        (true, true) => Some(LocalRoute::Auto),
        (true, false) => Some(LocalRoute::GigaAm),
        (false, true) => Some(LocalRoute::Parakeet),
        (false, false) => None,
    }
}

fn maybe_start_partial_loop(capture: &Capture, ctx: &EngineCtx, target_fp: &TargetFingerprint) {
    // Сбрасываем прошлое состояние на всякий случай (новая диктовка = чистый старт).
    *ctx.partial.lock() = None;

    let mut s = ctx.settings.lock().clone();
    // Final-only dictation has no speculative recognition, requests or keystrokes.
    if s.stream_mode == "never" && !s.cloud_live_draft {
        return;
    }
    let cloud_active = s.cloud_stt_active();
    // ОБЛАЧНЫЙ живой черновик: если STT — облако с ключом, локальный GPU/модель
    // НЕ нужны. Шлём растущий буфер прямо в облако (Groq/Avalon/Deepgram) каждые ~1.4с →
    // серый текст в пилюле, «как у офлайн-моделей», но через API-ключ. В поле НЕ печатаем
    // (точный финал вставится один раз). Это и УБИРАЕТ ложный наг «выберите модель»:
    // раньше гибрид пытался поднять локальный сервер ради черновика и при отсутствии
    // модели слал no_model, хотя облако для распознавания полностью рабочее.
    if cloud_active {
        if s.cloud_live_draft {
            start_cloud_partial_loop(capture, ctx, &s, target_fp);
        } else {
            dbg_log("partial: облако активно, живой черновик выключен — пилюля статична");
        }
        return;
    }
    // Облачный ASR (Gemini) живых партиалов не даёт — пропускаем.
    let use_cloud =
        s.cloud_asr && s.ai_backend == "gemini" && crate::gemini::available(&s.ai_api_key);
    if use_cloud {
        return; // облачный путь: без живых частичных результатов.
    }
    // Локальные резидентные движки: живые партиалы на CPU, GPU не нужен.
    // Сегментная схема: VAD находит паузы; завершённые сегменты фиксируются
    // (committed растёт монотонно по построению), активный сегмент
    // перераспознаётся каждый тик (volatile, серый). По тишине ASR не гоняем.
    // Быстрая модель даёт черновик в капсуле, выбранная — точный финал.
    if !s.local_asr_model.is_empty() {
        s.stream_mode = "never".into();
        if no_fast_model(&s)
            || (s.language == "en" && !crate::models::dir_model_ready(crate::models::PARAKEET_NAME))
        {
            start_local_partial_loop(
                capture,
                ctx,
                &s,
                target_fp,
                Arc::clone(&ctx.selected),
                LocalLoopTuning {
                    tick_ms: 500,
                    max_seg_samples: PREVIEW_MAX_SEG_SAMPLES,
                    fixed_lang: None,
                    speculative: true,
                },
            );
            return;
        }
    }
    let requested = local_route(&s);
    let route = if requested == LocalRoute::Auto {
        // Auto previews never type into the target. An installed model might
        // still be warming up or processing the previous final.
        s.stream_mode = "never".into();
        let russian = resident_model_ready(&ctx.gigaam) || crate::models::gigaam_available();
        let english = resident_model_ready(&ctx.parakeet)
            || crate::parakeet::dir_ready(&paths::parakeet_dir());
        let Some(route) = auto_preview_route(russian, english) else {
            dbg_log("partial: нет локальной модели для превью");
            return;
        };
        route
    } else {
        requested
    };
    match route {
        LocalRoute::Auto => {
            let auto = AutoLangStt {
                ru: Arc::clone(&ctx.gigaam),
                en: Arc::clone(&ctx.parakeet),
            };
            start_local_partial_loop(
                capture,
                ctx,
                &s,
                target_fp,
                Arc::new(Mutex::new(Some(auto))),
                LocalLoopTuning {
                    speculative: true,
                    ..LocalLoopTuning::GIGAAM
                },
            );
        }
        LocalRoute::GigaAm => {
            if requested != LocalRoute::Auto
                && !resident_model_ready(&ctx.gigaam)
                && !crate::models::gigaam_available()
            {
                dbg_log("partial: gigaam не готов — без живого стрима");
                return;
            }
            // GigaAM-маршрут = заведомо русский → фиксированный бейдж "ru".
            // Финал идёт тем же GigaAM, поэтому текст preview не спекулятивен.
            start_local_partial_loop(
                capture,
                ctx,
                &s,
                target_fp,
                Arc::clone(&ctx.gigaam),
                LocalLoopTuning {
                    speculative: requested == LocalRoute::Auto,
                    ..LocalLoopTuning::GIGAAM
                },
            );
        }
        LocalRoute::Parakeet => {
            // Маршрут выбран - файлы на месте. Не в памяти или замок занят
            // загрузкой с Start - петля пропускает тики, пока модель не готова.
            start_local_partial_loop(
                capture,
                ctx,
                &s,
                target_fp,
                Arc::clone(&ctx.parakeet),
                LocalLoopTuning {
                    tick_ms: 500,
                    max_seg_samples: 20 * 16000,
                    fixed_lang: None,
                    speculative: false,
                },
            );
        }
    }
}

/// Максимум облачных черновиков на ОДНУ диктовку (бюджет API-квоты). После — только
/// финал; пилюля держит последний показанный черновик. Намеренно НИЗКИЙ: каждый тик
/// заново транскрибирует РАСТУЩИЙ буфер (аудио-секунды накапливаются), а бесплатные
/// тиры (Groq) ограничены по аудио-секундам — поэтому пара-тройка превью на диктовку,
/// а не непрерывный поток, чтобы не сжечь квоту, нужную самому финалу.
const CLOUD_DRAFT_CAP: u32 = 4;

/// Запустить ОБЛАЧНЫЙ живой черновик (Groq/Avalon/Deepgram) для пилюли. Локальный
/// whisper/GPU/модель НЕ нужны — шлём растущий буфер прямо в облако.
///
/// ВАЖНО (UX): поток ДЕТАЧИМ (`join: None`). Иначе `stop_and_process` на отпускании
/// клавиши заблокировался бы до завершения текущего сетевого запроса (~1–2с) и финал
/// ощущался бы лагающим. Детач безопасен: петля само-ограничена (`stop` + CAP), эмитит
/// `partial` ТОЛЬКО пока `stop`==false (проверка перед эмиссией), пишет в собственный
/// WAV (имя по seq, без гонки с соседней диктовкой) и сама за собой убирает.
fn start_cloud_partial_loop(
    capture: &Capture,
    ctx: &EngineCtx,
    s: &Settings,
    target_fp: &TargetFingerprint,
) {
    let start_fp = target_fp.clone();
    let my_seq = ctx.gen.load(Ordering::SeqCst);

    let stop = Arc::new(AtomicBool::new(false));
    let rate = capture.sample_rate();
    let buf = capture.buffer_handle();
    let app = ctx.app.clone();
    let s_clone = s.clone();
    let (dict, snippets, corrections) = load_live_postprocess_data(ctx);
    let t_stop = Arc::clone(&stop);

    // Детачим (handle не сохраняем) — stop_and_process не будет ждать сетевой запрос.
    let _ = std::thread::Builder::new()
        .name("voxflow-cloud-partial".into())
        .spawn(move || {
            cloud_partial_loop(
                buf,
                rate,
                app,
                s_clone,
                dict,
                snippets,
                corrections,
                t_stop,
                my_seq,
            )
        });

    // stream_mode="never" + пустые injected/committed/abort: финал пойдёт обычной
    // одиночной облачной вставкой, реконсиляция клавишами не выполняется. join=None →
    // stop_and_process только выставит stop (петля сама завершится), но НЕ заблокируется.
    *ctx.partial.lock() = Some(PartialState {
        stop,
        join: None,
        injected: Arc::new(Mutex::new(String::new())),
        committed: Arc::new(Mutex::new(String::new())),
        abort: Arc::new(AtomicBool::new(false)),
        start_fp,
        stream_mode: "never".to_string(),
        kind: PartialKind::Cloud,
    });
}

/// Тело облачной петли: каждые ~1.4с шлёт растущий буфер в облако и эмитит "partial".
/// Бюджет API: тик только при ≥1с НОВОГО звука, не более [`CLOUD_DRAFT_CAP`] запросов;
/// ошибки/429/таймаут — best-effort (пропуск тика). Эмиссия только пока stop==false.
#[allow(clippy::too_many_arguments)]
fn cloud_partial_loop(
    buffer: Arc<std::sync::Mutex<Vec<f32>>>,
    rate: u32,
    app: AppHandle,
    s: Settings,
    dict: Vec<postprocess::Dict>,
    snippets: Vec<postprocess::Snippet>,
    corrections: Vec<postprocess::Correction>,
    stop: Arc<AtomicBool>,
    seq: u64,
) {
    let min_new16 = 16000usize; // ≥1с НОВОГО звука (в 16к-домене) на тик — экономим запросы
    let mut last_len16 = 0usize;
    let mut sent = 0u32;
    let mut idle = 0u32; // тиков подряд без нового звука (тишина/пауза)
    let mut stab = PrefixStabilizer::new(4, 2);
    // P1-1: снимаем только хвост буфера (tail_since) и ресемплим инкрементально —
    // полный clone + ре-ресемпл растущего буфера каждый тик блокировал data-callback.
    let mut cursor = 0usize;
    let mut rs = audio::Resampler16k::new(rate);
    let mut mono16: Vec<f32> = Vec::new();
    let wav = paths::tmp_dir().join(format!("cloud_partial_{seq}.wav"));
    loop {
        std::thread::sleep(Duration::from_millis(2000)); // коарс-каденс (бюджет API)
        if stop.load(Ordering::Acquire) || sent >= CLOUD_DRAFT_CAP {
            break;
        }
        let (tail, ncur) = audio::tail_since(&buffer, cursor);
        cursor = ncur;
        mono16.extend(rs.feed(&tail));
        // Нужно ≥1с нового звука с прошлого УСПЕШНОГО тика.
        if mono16.len() < last_len16 + min_new16 {
            // Нет нового звука — копим тишину. ~3 тика (≈6с) тишины → глушим
            // петлю заранее (не жжём поток и сетевые запросы во время паузы),
            // не дожидаясь stop от отпускания клавиши.
            idle += 1;
            if idle >= 3 {
                break;
            }
            continue;
        }
        idle = 0;
        // Тихий микрофон нормализуем на копии: mono16 накопительный, усиливать
        // его на месте нельзя (следующий тик усилил бы уже усиленное).
        let (boosted, _) = audio::normalize_for_asr(&mono16);
        let trimmed = audio::trim_silence(&boosted, 16000);
        if trimmed.len() < 16000 {
            continue; // <1с полезного звука — рано
        }
        if audio::write_wav_16k_mono(&wav, &trimmed).is_err() {
            continue;
        }
        // Сетевой вызов ~1–2с: проверяем stop ДО (вдруг уже отпустили) и ПОСЛЕ (чтобы
        // не показать черновик поверх уже идущего финала).
        if stop.load(Ordering::Acquire) {
            break;
        }
        let text = match crate::cloud_stt::transcribe_partial(&s, &wav) {
            Ok(t) => t,
            Err(_) => continue, // 429/таймаут/сеть — best-effort, пропускаем тик
        };
        if stop.load(Ordering::Acquire) {
            break;
        }
        last_len16 = mono16.len();
        sent += 1;
        if text.trim().is_empty() {
            continue;
        }
        let (committed_raw, volatile_raw) = stab.push(&text);
        let (committed, volatile, full) = clean_live_partial(
            &committed_raw,
            &volatile_raw,
            &s,
            &dict,
            &snippets,
            &corrections,
        );
        if full.is_empty() {
            continue;
        }
        // Третья проверка stop — прямо перед эмиссией: закрываем узкое TOCTOU-окно,
        // чтобы НЕ показать черновик ПОВЕРХ уже идущего финала (отпустили клавишу).
        if stop.load(Ordering::Acquire) {
            break;
        }
        let _ = app.emit(
            "partial",
            live_partial_payload(&full, &committed, &volatile, seq, None),
        );
    }
    let _ = std::fs::remove_file(&wav);
}

/// Сегменты надиктованного: (абзац-перед?, текст). Рендер: " " либо "\n\n".
#[cfg(test)]
fn render_segments(segs: &[(bool, String)]) -> String {
    render_segments_with_paragraph_separator(segs, "\n\n")
}

// Private-use marker: unlike raw ASR newlines, this boundary is produced from
// the measured VAD gap and therefore must survive generic ASR cleanup.
const SEMANTIC_PARAGRAPH_MARKER: &str = "\u{e000}\u{e001}";

fn render_segments_for_postprocess(segs: &[(bool, String)]) -> String {
    render_segments_with_paragraph_separator(segs, SEMANTIC_PARAGRAPH_MARKER)
}

fn render_segments_with_paragraph_separator(
    segs: &[(bool, String)],
    paragraph_separator: &str,
) -> String {
    let mut out = String::new();
    for (i, (para, t)) in segs.iter().enumerate() {
        if i > 0 {
            out.push_str(if *para { paragraph_separator } else { " " });
        }
        out.push_str(t);
    }
    out
}

fn push_dictation_segment(segs: &mut Vec<(bool, String)>, para: bool, text: String) {
    let text = text.trim().to_string();
    if text.is_empty() {
        return;
    }
    if let Some(last) = segs.last_mut() {
        // A pause is not an edit command. Similar neighboring phrases may be
        // intentional repetition or a continuation, so never delete one by
        // guessing. Explicit spoken corrections are handled later by
        // postprocess markers such as "точнее" and "нет, стоп".
        if !para && soft_join_continuation_segment(&mut last.1, &text) {
            return;
        }
    }
    segs.push((para, text));
}

fn soft_join_continuation_segment(prev: &mut String, next: &str) -> bool {
    let Some(next_clean) = lower_if_continuation_start(next) else {
        return false;
    };
    let trimmed = prev.trim_end();
    if !trimmed.ends_with('.') && !trimmed.ends_with('…') {
        return false;
    }
    while prev.ends_with(char::is_whitespace) {
        prev.pop();
    }
    while prev.ends_with('.') {
        prev.pop();
    }
    if prev.ends_with('…') {
        prev.pop();
    }
    while prev.ends_with(char::is_whitespace) {
        prev.pop();
    }
    prev.push_str(", ");
    prev.push_str(&next_clean);
    true
}

fn lower_if_continuation_start(text: &str) -> Option<String> {
    let trimmed = text.trim_start();
    if !starts_with_continuation_cue(trimmed) {
        return None;
    }
    Some(lower_first_alphabetic(trimmed))
}

fn starts_with_continuation_cue(text: &str) -> bool {
    const CUES: &[&str] = &[
        "то есть",
        "потому что",
        "а",
        "и",
        "но",
        "чтобы",
        "если",
        "когда",
        "который",
        "которая",
        "которое",
        "которые",
        "поэтому",
        "наверное",
        "просто",
        "ещё",
        "видишь",
        "допустим",
    ];
    let lower = text.to_lowercase();
    CUES.iter().any(|cue| {
        if !lower.starts_with(cue) {
            return false;
        }
        lower[cue.len()..]
            .chars()
            .next()
            .map(|c| !c.is_alphanumeric())
            .unwrap_or(true)
    })
}

/// Заглавная у первого слова, если оно целиком строчное: «iPhone», «eBay» не трогаем.
fn upper_first_word(text: &str) -> String {
    let Some(start) = text.find(char::is_alphanumeric) else {
        return text.to_string();
    };
    let word = text[start..]
        .split(char::is_whitespace)
        .next()
        .unwrap_or("");
    // «5 минут», «https://…», «ivan@mail.ru» - не начало слова, регистр не трогаем.
    if !word.starts_with(char::is_alphabetic)
        || word.contains("://")
        || word.contains('@')
        || word.chars().any(char::is_uppercase)
    {
        return text.to_string();
    }
    let first = text[start..].chars().next().unwrap_or_default();
    format!(
        "{}{}{}",
        &text[..start],
        first.to_uppercase(),
        &text[start + first.len_utf8()..]
    )
}

fn lower_first_alphabetic(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut lowered = false;
    for ch in text.chars() {
        if !lowered && ch.is_alphabetic() {
            out.extend(ch.to_lowercase());
            lowered = true;
        } else {
            out.push(ch);
        }
    }
    out
}

fn load_live_postprocess_data(
    ctx: &EngineCtx,
) -> (
    Vec<postprocess::Dict>,
    Vec<postprocess::Snippet>,
    Vec<postprocess::Correction>,
) {
    let conn = ctx.db.lock();
    (
        load_dict(&conn),
        load_snippets(&conn),
        load_corrections(&conn),
    )
}

fn clean_live_text(
    text: &str,
    s: &Settings,
    dict: &[postprocess::Dict],
    snippets: &[postprocess::Snippet],
    corrections: &[postprocess::Correction],
) -> String {
    if text.trim().is_empty() {
        return String::new();
    }
    let processed = process_dictation_text(text, s, dict, snippets, corrections);
    // Exact snippet bodies are authored output, not an ASR hypothesis. Keep the
    // live pill byte-for-byte aligned with the final insertion even when the
    // trigger follows a semantic paragraph boundary.
    if processed.voice_cancelled {
        return String::new();
    }
    if processed.snippet_expanded {
        return processed.text;
    }
    let text = postprocess::normalize_spaces(&processed.text);
    if s.auto_punct && !s.verbatim {
        postprocess::soften_false_sentence_breaks(&text)
    } else {
        text
    }
}

struct ProcessedDictationText {
    text: String,
    snippet_expanded: bool,
    voice_cancelled: bool,
}

fn process_dictation_text(
    text: &str,
    s: &Settings,
    dict: &[postprocess::Dict],
    snippets: &[postprocess::Snippet],
    corrections: &[postprocess::Correction],
) -> ProcessedDictationText {
    let mut snippet_expanded = false;
    let mut voice_cancelled = false;
    let mut paragraphs = Vec::new();
    let raw_paragraphs = text
        .split(SEMANTIC_PARAGRAPH_MARKER)
        .map(postprocess::dedup_repeated_ngrams)
        .filter(|paragraph| !paragraph.trim().is_empty())
        .collect::<Vec<_>>();
    let paragraph_count = raw_paragraphs.len();
    for (index, deduped) in raw_paragraphs.into_iter().enumerate() {
        if let Some(expanded) = postprocess::expand_matching_snippet(&deduped, snippets) {
            snippet_expanded = true;
            paragraphs.push(expanded);
            continue;
        }

        let mut processed = postprocess::process(&deduped, s, dict, snippets);
        processed = postprocess::apply_corrections(&processed, corrections);
        processed = postprocess::normalize_spaces(&processed);
        if index + 1 < paragraph_count {
            if !processed.is_empty() {
                paragraphs.push(processed);
            }
            continue;
        }
        // Voice commands are suffix commands for the entire utterance. A word
        // such as "отмена" in an earlier paragraph is ordinary dictation once
        // the speaker continues after the semantic pause.
        match crate::voice_cmds::apply_voice_commands(&processed) {
            crate::voice_cmds::CmdOutcome::Cancel => {
                voice_cancelled = true;
                break;
            }
            crate::voice_cmds::CmdOutcome::Text(command_text) => {
                if !command_text.is_empty() {
                    paragraphs.push(command_text);
                }
            }
        }
    }
    ProcessedDictationText {
        text: if voice_cancelled {
            String::new()
        } else {
            paragraphs.join("\n\n")
        },
        snippet_expanded,
        voice_cancelled,
    }
}

fn join_partial(committed: &str, volatile: &str) -> String {
    match (committed.is_empty(), volatile.is_empty()) {
        (false, false) => {
            if committed.ends_with('\n') {
                format!("{committed}{volatile}")
            } else {
                format!("{committed} {volatile}")
            }
        }
        (false, true) => committed.to_string(),
        (true, false) => volatile.to_string(),
        (true, true) => String::new(),
    }
}

fn clean_live_partial(
    committed: &str,
    volatile: &str,
    s: &Settings,
    dict: &[postprocess::Dict],
    snippets: &[postprocess::Snippet],
    corrections: &[postprocess::Correction],
) -> (String, String, String) {
    let committed_clean = clean_live_text(committed, s, dict, snippets, corrections);
    let full_raw = join_partial(committed, volatile);
    let full = clean_live_text(&full_raw, s, dict, snippets, corrections);
    if full.is_empty() {
        return (String::new(), String::new(), String::new());
    }
    if committed.trim().is_empty() {
        return (String::new(), full.clone(), full);
    }
    if volatile.trim().is_empty() {
        return (full.clone(), String::new(), full);
    }
    if !committed_clean.is_empty() {
        if let Some(rest) = full.strip_prefix(&committed_clean) {
            return (committed_clean, rest.trim_start().to_string(), full);
        }
    }
    (String::new(), full.clone(), full)
}

/// Для вставки КЛАВИШАМИ (живые режимы) абзацы заменяем пробелом: Enter в
/// чатах отправил бы сообщение. Абзацы доезжают только в clipboard-финале.
fn flatten_breaks(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut ws = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            ws = true;
            continue;
        }
        if ws && !out.is_empty() {
            out.push(' ');
        }
        ws = false;
        out.push(ch);
    }
    out
}

/// Лёгкая петля уровня громкости для orb-визуализатора: каждые ~33 мс снимает
/// хвост буфера (~50 мс), считает RMS → нормирует в 0..1 → событие "level".
/// Живёт, пока recording==true; на выходе шлёт нулевой уровень (бары опадают).
fn spawn_level_loop(capture: &Capture, ctx: &EngineCtx) {
    let buf = capture.buffer_handle();
    let rate = capture.sample_rate() as usize;
    let app = ctx.app.clone();
    let recording = Arc::clone(&ctx.recording);
    let gen = Arc::clone(&ctx.gen);
    let seq = ctx.gen.load(Ordering::SeqCst);
    let _ = std::thread::Builder::new()
        .name("voxflow-level".into())
        .spawn(move || {
            let win = (rate / 20).max(1); // окно RMS ~50 мс
                                          // Гард по gen (P2-3): при rapid-fire рестарте recording может остаться true
                                          // для УЖЕ НОВОЙ диктовки — осиротевшая петля прошлого поколения обязана
                                          // погаснуть сама, а не жить параллельно (потоки/IPC копились).
            while recording.load(Ordering::SeqCst) && gen.load(Ordering::SeqCst) == seq {
                let rms = match buf.lock() {
                    Ok(g) if !g.is_empty() => {
                        let s = &g[g.len().saturating_sub(win)..];
                        (s.iter().map(|x| x * x).sum::<f32>() / s.len() as f32).sqrt()
                    }
                    _ => 0.0,
                };
                // Перцептивная нормировка: тихая речь ~0.01 RMS, громкая ~0.2.
                let v = (rms / 0.18).powf(0.5).clamp(0.0, 1.0);
                let _ = app.emit("level", serde_json::json!({ "rms": v, "seq": seq }));
                std::thread::sleep(Duration::from_millis(33));
            }
            let _ = app.emit("level", serde_json::json!({ "rms": 0.0, "seq": seq }));
        });
}

/// Каденс/лимиты петли локальных партиалов: GigaAM — быстрый первый тик 220 мс
/// и кап сегмента 25 c (как у финала), Parakeet — тик 500 мс и кап 20 c.
struct LocalLoopTuning {
    tick_ms: u64,
    max_seg_samples: usize,
    /// Some("ru") — бейдж языка фиксирован (GigaAM-маршрут);
    /// None — определяется по скрипту текущего текста (Parakeet en/auto).
    fixed_lang: Option<&'static str>,
    /// Preview идёт НЕ тем движком, что финал: GigaAM выбран ради скорости, а
    /// финал делает LID (Parakeet/whisper). Такой текст пускаем в плашку только
    /// если финал его тоже принял бы — см. [`gigaam_auto_final_trusted`].
    /// Иначе плашка показывала бы русский мусор на английской речи, а в поле
    /// приезжал корректный текст от другого движка.
    speculative: bool,
}

impl LocalLoopTuning {
    const GIGAAM: Self = Self {
        tick_ms: 220,
        max_seg_samples: PREVIEW_MAX_SEG_SAMPLES,
        fixed_lang: Some("ru"),
        speculative: false,
    };
}

/// Аргументы петли живых партиалов локального резидентного движка
/// (GigaAM/Parakeet; CPU, сегментная схема по VAD-паузам).
struct LocalLoopArgs<T: LocalStt> {
    buffer: Arc<std::sync::Mutex<Vec<f32>>>,
    rate: u32,
    app: AppHandle,
    engine: Arc<Mutex<Option<T>>>,
    vad: Arc<Mutex<Option<crate::vad::SileroVad>>>,
    inject_lock: Arc<Mutex<()>>,
    /// Ход печати в поле: ждёт финал прошлой фразы (плашку не задерживает).
    gate: PreviewGate,
    stop: Arc<AtomicBool>,
    abort: Arc<AtomicBool>,
    injected: Arc<Mutex<String>>,
    committed_field: Arc<Mutex<String>>,
    start_fp: TargetFingerprint,
    stream_mode: String,
    seq: u64,
    tuning: LocalLoopTuning,
    settings: Settings,
    dict: Vec<postprocess::Dict>,
    snippets: Vec<postprocess::Snippet>,
    corrections: Vec<postprocess::Correction>,
}

/// Поднять петлю живых партиалов локального движка. stream_mode действует как
/// у whisper: never — только пилюля, auto — committed в поле, always — всё в поле.
fn start_local_partial_loop<T: LocalStt + Send + 'static>(
    capture: &Capture,
    ctx: &EngineCtx,
    s: &Settings,
    target_fp: &TargetFingerprint,
    engine: Arc<Mutex<Option<T>>>,
    tuning: LocalLoopTuning,
) {
    let start_fp = target_fp.clone();
    let my_seq = ctx.gen.load(Ordering::SeqCst);

    let stop = Arc::new(AtomicBool::new(false));
    let abort = Arc::new(AtomicBool::new(false));
    let injected = Arc::new(Mutex::new(String::new()));
    let committed = Arc::new(Mutex::new(String::new()));
    let (dict, snippets, corrections) = load_live_postprocess_data(ctx);

    let args = LocalLoopArgs {
        buffer: capture.buffer_handle(),
        rate: capture.sample_rate(),
        app: ctx.app.clone(),
        engine,
        vad: Arc::clone(&ctx.vad),
        inject_lock: Arc::clone(&ctx.inject_lock),
        gate: PreviewGate::new(ctx, my_seq),
        stop: Arc::clone(&stop),
        abort: Arc::clone(&abort),
        injected: Arc::clone(&injected),
        committed_field: Arc::clone(&committed),
        start_fp: start_fp.clone(),
        stream_mode: s.stream_mode.clone(),
        seq: my_seq,
        tuning,
        settings: s.clone(),
        dict,
        snippets,
        corrections,
    };
    let join = std::thread::Builder::new()
        .name("voxflow-local-partial".into())
        .spawn(move || local_partial_loop(args, std::thread::sleep))
        .ok();

    *ctx.partial.lock() = Some(PartialState {
        stop,
        join,
        injected,
        committed,
        abort,
        start_fp,
        stream_mode: s.stream_mode.clone(),
        kind: PartialKind::Local,
    });
}

#[cfg(feature = "overlay-qa")]
pub mod overlay_qa;

/// Agree on words across consecutive decodes, ignoring sentence punctuation.
/// A replacement of words already shown needs one more observation than growth.
/// Never assemble a sentence from incompatible hypotheses.
#[derive(Default)]
struct DraftAgreement {
    older: String,
    previous: String,
    shown: String,
}

fn agreed_words(a: &str, b: &str) -> usize {
    fn key(word: &str) -> String {
        word.trim_end_matches(['.', ',', '!', '?', ':', ';'])
            .to_lowercase()
    }
    a.split_whitespace()
        .zip(b.split_whitespace())
        .take_while(|(left, right)| left == right || key(left) == key(right))
        .count()
}

impl DraftAgreement {
    fn observe(&mut self, current: &str) -> Option<String> {
        let mut count = agreed_words(current, &self.previous);
        let already = self.shown.split_whitespace().count();
        if agreed_words(current, &self.shown) < already {
            count = count.min(agreed_words(current, &self.older));
        }
        self.older = std::mem::replace(&mut self.previous, current.to_owned());
        if count == 0 || count < already {
            return None;
        }
        let mut rest = current;
        for word in current.split_whitespace().take(count) {
            rest = &rest.trim_start()[word.len()..];
        }
        self.shown = current[..current.len() - rest.len()].to_owned();
        Some(self.shown.clone())
    }
}

// Normalize the active window, never the growing source buffer. In particular
// a quiet microphone must reach VAD before the final pass as well.
fn preview_audio(samples: &[f32]) -> Vec<f32> {
    audio::normalize_for_asr(samples).0
}

// A cut can be several seconds BEHIND the last displayed word. Decode both
// sides before publishing so the UI and live typing never receive just the
// left half. The right half stays provisional and is decoded again next tick.
fn preview_cut_text<T: LocalStt>(
    model: &mut T,
    samples: &[f32],
    start: usize,
    cut: usize,
    speech_end: usize,
) -> anyhow::Result<(String, String)> {
    let left = model.transcribe(&preview_audio(&samples[start..cut]))?;
    let right = if speech_end > cut {
        let end = preview_window_end(cut, samples.len(), speech_end);
        model.transcribe(&preview_audio(&samples[cut..end]))?
    } else {
        String::new()
    };
    Ok((left.trim().to_owned(), right.trim().to_owned()))
}

/// Тело петли локальных партиалов (GigaAM/Parakeet). VAD стримово размечает
/// новые сэмплы; пауза ≥1200 мс (или сегмент ≥ tuning.max_seg_samples) закрывает
/// активный сегмент: его текст один раз фиксируется в committed (больше НЕ
/// переписывается), дальше распознаётся только новый активный кусок. Тишину
/// не распознаём.
fn local_partial_loop<T: LocalStt>(a: LocalLoopArgs<T>, mut wait: impl FnMut(Duration)) {
    const SPEECH_PROB: f32 = 0.35;
    const SETTLED_MS: usize = 3000;
    let tick_ms = a.tuning.tick_ms;
    let max_seg_samples = a.tuning.max_seg_samples;

    // Только длинная пауза создаёт новый абзац: короткая остановка чаще означает,
    // что пользователь продолжает ту же мысль.
    let mut committed_segs: Vec<(bool, String)> = Vec::new();
    let mut seg_start = 0usize; // оффсет активного сегмента (16к-домен)
    let mut vad_pos = 0usize; // докуда прогнали стриминговый VAD
    let mut last_speech_end = 0usize; // конец последнего речевого VAD-чанка
    let mut prev_seg_end = 0usize; // конец речи последнего ЗАКРЫТОГО сегмента
    let mut cur_seg_first_speech: Option<usize> = None;
    let mut seg_has_speech = false;
    let mut gap_start: Option<usize> = None; // начало текущей микропаузы
    let mut last_gap_cut: Option<usize> = None; // рез по последней микропаузе сегмента
    let mut last_emitted: Option<(String, String)> = None;
    let mut settled_emitted_for_end = 0usize;
    // D-045: в режиме «только плашка» длинный активный сегмент показываем
    // временными кусками по микропаузам: каждый тик распознаёт только хвост
    // [sub_start..], а не весь сегмент до 25 с. Закрытие сегмента по-прежнему
    // распознаёт его целиком (тот же текст, что и до правки, D-035).
    let preview_only = a.stream_mode == "never";
    let mut sub_start = 0usize;
    let mut sub_texts: Vec<String> = Vec::new();
    let mut agreement = DraftAgreement::default();
    let mut last_asr_ms = 0u64;
    let mut stats = PreviewLatency::default();
    let mut prev_snap = Instant::now();

    // Свой стриминговый VAD-state на диктовку.
    if let Some(v) = a.vad.lock().as_mut() {
        v.reset();
    }

    // P1-1: вместо клона ВСЕГО буфера + полного ре-ресемпла каждый тик (O(n²)
    // за диктовку, лок на десятки мс → дропы сэмплов в cpal data-callback) —
    // снимаем только хвост (tail_since) и ресемплим инкрементально; mono16
    // только дописывается, так что все оффсеты (vad_pos/seg_start) стабильны.
    let mut cursor = 0usize;
    let mut rs = audio::Resampler16k::new(a.rate);
    let mut mono16: Vec<f32> = Vec::new();

    loop {
        // Первые слова - быстро, длинная фраза - реже; вместе с коротким окном
        // прохода (D-045) это держит работу превью ограниченной, и финал после
        // отпускания клавиши не ждёт модель дольше одного короткого прохода.
        // Waiting in silence must not switch the next phrase to the slower
        // long-utterance cadence. Charge the previous pass only once.
        let active_samples = last_speech_end.saturating_sub(sub_start.max(seg_start));
        let sleep_ms = preview_sleep_ms(tick_ms, active_samples, std::mem::take(&mut last_asr_ms));
        wait(Duration::from_millis(sleep_ms));
        if a.stop.load(Ordering::Acquire) {
            break;
        }
        let snap = Instant::now();
        let (tail, ncur) = audio::tail_since(&a.buffer, cursor);
        cursor = ncur;
        mono16.extend(rs.feed(&tail));
        if mono16.len() < vad_pos + crate::vad::CHUNK {
            continue;
        }
        // Стриминговый VAD только по НОВЫМ сэмплам — дёшево (≈0.14 мс на чанк).
        {
            let mut vguard = a.vad.lock();
            let Some(v) = vguard.as_mut() else { continue };
            let base = vad_pos.saturating_sub(16000);
            let boosted = preview_audio(&mono16[base..]);
            while vad_pos + crate::vad::CHUNK <= mono16.len() {
                let p = v
                    .process_chunk(&boosted[vad_pos - base..][..crate::vad::CHUNK])
                    .unwrap_or(0.0);
                vad_pos += crate::vad::CHUNK;
                if p >= SPEECH_PROB {
                    if !seg_has_speech {
                        // Первый речевой чанк нового сегмента: длина паузы
                        // перед ним решит, начинать ли с него абзац.
                        let onset = vad_pos - crate::vad::CHUNK;
                        cur_seg_first_speech = Some(onset);
                        // A new segment can start seconds after the last cut.
                        // Long leading silence can make the model return an
                        // empty draft even when it recognizes the final audio.
                        // Keep the true onset for paragraph timing.
                        seg_start = preview_window_start(seg_start, onset);
                    }
                    last_speech_end = vad_pos;
                    seg_has_speech = true;
                    gap_start = None;
                } else if seg_has_speech {
                    // Микропауза внутри фразы — единственная безопасная точка реза
                    // для сегмента, переросшего лимит (см. segment_cut_bound).
                    // Режем по середине паузы: хвост последнего слова не срезан,
                    // начало следующего не откушено.
                    let from = *gap_start.get_or_insert(vad_pos - crate::vad::CHUNK);
                    if vad_pos - from >= SEG_GAP_MIN_SAMPLES {
                        last_gap_cut = Some((from + vad_pos) / 2);
                    }
                }
            }
        }
        if !seg_has_speech {
            let settled_silence = vad_pos.saturating_sub(prev_seg_end);
            if prev_seg_end > 0
                && !committed_segs.is_empty()
                && settled_silence >= SETTLED_MS * 16
                && settled_emitted_for_end != prev_seg_end
            {
                let (committed, volatile, full) = clean_live_partial(
                    &render_segments_for_postprocess(&committed_segs),
                    "",
                    &a.settings,
                    &a.dict,
                    &a.snippets,
                    &a.corrections,
                );
                if !full.is_empty() && !a.stop.load(Ordering::Acquire) {
                    settled_emitted_for_end = prev_seg_end;
                    last_emitted = Some((committed.clone(), volatile.clone()));
                    if a.stream_mode == "never" {
                        *a.committed_field.lock() = full.clone();
                    }
                    let lang = preview_lang_badge(a.tuning.speculative, a.tuning.fixed_lang, &full);
                    let _ = a.app.emit(
                        "partial",
                        settled_partial_payload(&full, &committed, a.seq, lang),
                    );
                }
            }
            prev_snap = snap;
            continue; // в активном сегменте речи ещё нет — ASR не дёргаем
        }
        let cut = segment_cut_bound(
            seg_start,
            mono16.len(),
            vad_pos.saturating_sub(last_speech_end),
            last_speech_end,
            last_gap_cut,
            max_seg_samples,
        );

        // try_lock: финал уже забрал модель → тик пропускаем.
        let Some(mut g) = a.engine.try_lock() else {
            continue;
        };
        let Some(gm) = g.as_mut() else { continue };
        sub_start = sub_start.max(seg_start);
        let sub_cut = if preview_only && cut.is_none() {
            preview_sub_cut(sub_start, mono16.len(), last_speech_end, last_gap_cut)
        } else {
            None
        };
        let t_asr = Instant::now();
        // A paragraph starts with its first confirmed word, even if the
        // new segment is still open when the user stops recording.
        let gap = cur_seg_first_speech
            .unwrap_or(prev_seg_end)
            .saturating_sub(prev_seg_end);
        let paragraph = gap_starts_paragraph(!committed_segs.is_empty(), gap);
        let (committed_raw, volatile_raw) = if let Some(bound) = cut {
            let bound = bound.clamp(seg_start, mono16.len());
            let Ok((t, tail)) = preview_cut_text(gm, &mono16, seg_start, bound, last_speech_end)
            else {
                // Retry the same audio on a transient failure.
                continue;
            };
            drop(g);
            last_asr_ms = stats.pass(bound - seg_start, t_asr, prev_snap);
            sub_texts.clear();
            sub_start = bound;
            // Спекулятивный маршрут показывает всё, что распознал, включая
            // латиницу английской речи: финал сам решит, чем её уточнить.
            // Ledger при этом не рвётся: спекулятивный preview всегда
            // stream_mode == "never", в поле он ничего не печатает.
            if !t.is_empty() {
                // Длинная пауза перед сегментом -> абзац. Пауза сама по себе
                // никогда не удаляет предыдущий сегмент.
                push_dictation_segment(&mut committed_segs, paragraph, t);
            }
            prev_seg_end = last_speech_end.min(bound);
            seg_start = bound;
            // Рез по микропаузе: речь после него уже была — новый сегмент
            // стартует не с нуля, иначе тик ждал бы её повторно.
            seg_has_speech = last_speech_end > bound;
            cur_seg_first_speech = seg_has_speech.then_some(bound);
            gap_start = None;
            last_gap_cut = None;
            (render_segments_for_postprocess(&committed_segs), tail)
        } else {
            let to = sub_cut
                .unwrap_or_else(|| preview_window_end(sub_start, mono16.len(), last_speech_end));
            if to <= sub_start {
                continue;
            }
            let (txt, tail) = if sub_cut.is_some() {
                let Ok(parts) = preview_cut_text(gm, &mono16, sub_start, to, last_speech_end)
                else {
                    continue;
                };
                parts
            } else {
                let Ok(txt) = gm.transcribe(&preview_audio(&mono16[sub_start..to])) else {
                    continue;
                };
                (txt, String::new())
            };
            drop(g);
            last_asr_ms = stats.pass(to - sub_start, t_asr, prev_snap);
            // Do not publish only the previous segments on an empty decode.
            // A temporary sub-window can be retried until the main cut.
            if txt.trim().is_empty() {
                agreement.observe("");
                continue;
            }
            let mut volatile = join_partial(&sub_texts.join(" "), txt.trim());
            if sub_cut.is_some() {
                sub_texts.push(txt.trim().to_owned());
                sub_start = to;
                volatile = join_partial(&volatile, &tail);
            }
            (render_segments_for_postprocess(&committed_segs), volatile)
        };
        prev_snap = snap;
        // A VAD boundary is authoritative for the closed segment. Only the
        // new segment starts over. Sub-cuts retain their context in volatile_raw.
        let volatile_raw = if cut.is_some() {
            agreement = DraftAgreement::default();
            let _ = agreement.observe(&volatile_raw);
            volatile_raw
        } else {
            let Some(confirmed) = agreement.observe(&volatile_raw) else {
                continue;
            };
            if paragraph {
                format!("{SEMANTIC_PARAGRAPH_MARKER}{confirmed}")
            } else {
                confirmed
            }
        };

        let (committed, volatile, full) = clean_live_partial(
            &committed_raw,
            &volatile_raw,
            &a.settings,
            &a.dict,
            &a.snippets,
            &a.corrections,
        );
        if full.is_empty() {
            continue;
        }
        if last_emitted.as_ref() == Some(&(committed.clone(), volatile.clone())) {
            continue; // ничего нового — не дёргаем фронт
        }
        last_emitted = Some((committed.clone(), volatile.clone()));
        if a.stop.load(Ordering::Acquire) {
            break; // не показываем партиал поверх идущего финала
        }
        if a.stream_mode == "never" {
            // В режиме «только плашка» храним показанный текст только для
            // UI/state; точный финал всегда берём из финального ASR.
            *a.committed_field.lock() = full.clone();
        }
        // Бейдж языка (контракт overlay): фиксированный "ru" у GigaAM-маршрута,
        // по скрипту текста у Parakeet (en/auto) и у спекулятивного auto-preview;
        // null → бейдж скрыт.
        let lang = preview_lang_badge(a.tuning.speculative, a.tuning.fixed_lang, &full);
        let _ = a.app.emit(
            "partial",
            live_partial_payload(&full, &committed, &volatile, a.seq, lang),
        );

        // Живая вставка в поле (always/auto) — как у whisper-петли.
        if a.abort.load(Ordering::Acquire) {
            continue;
        }
        match a.stream_mode.as_str() {
            "always" => {
                let flat = flatten_breaks(&full);
                match live_field_always(
                    &LiveField::new(&a.gate, &a.inject_lock, &a.stop, &a.injected),
                    &flat,
                    &|| live_target_ok(&a.start_fp, &a.abort),
                    &inject::inject_incremental,
                ) {
                    // Прошлый финал ещё не вставлен: в поле не печатаем, а
                    // следующий тик повторит печать, даже если текст не изменился.
                    FieldTyping::Waiting => last_emitted = None,
                    FieldTyping::Stopped => break,
                    FieldTyping::Done => {}
                }
            }
            "auto" => {
                if committed.is_empty() {
                    continue;
                }
                let flat = flatten_breaks(&committed);
                match live_field_auto(
                    &LiveField::new(&a.gate, &a.inject_lock, &a.stop, &a.committed_field),
                    &flat,
                    &|| live_target_ok(&a.start_fp, &a.abort),
                    &inject::inject_incremental,
                ) {
                    FieldTyping::Waiting => last_emitted = None,
                    FieldTyping::Stopped => break,
                    FieldTyping::Done => {}
                }
            }
            _ => {}
        }
    }
    stats.log(std::any::type_name::<T>());
}

/// Проверка отпечатка окна перед живой вставкой: при смене окна/поля — навсегда
/// (на эту диктовку) выставляем abort и больше не вставляем. Возвращает true,
/// если вставлять МОЖНО (окно то же и abort не выставлен).
fn live_target_ok(start_fp: &TargetFingerprint, abort: &Arc<AtomicBool>) -> bool {
    if abort.load(Ordering::Acquire) {
        return false;
    }
    if !start_fp.is_usable_dictation_target() {
        return false;
    }
    let cur = crate::app_context::detect();
    if !start_fp.matches(&cur) {
        // Окно не наше — СЕЙЧАС не вставляем, но НЕ латчим abort навсегда: если фокус
        // вернётся на исходное поле, продолжим (в чужое окно мы ничего не печатали, поэтому
        // injected/committed всё ещё соответствуют целевому полю). Это чинит «permanent
        // abort» — кратковременная потеря фокуса больше не гасит живую вставку до конца
        // диктовки. Финал-проход независимо перепроверяет окно перед реконсиляцией.
        return false;
    }
    true
}

/// Всё, что нужно, чтобы напечатать превью в поле (общее для обеих петель).
struct LiveField<'a> {
    gate: &'a PreviewGate,
    inject_lock: &'a Mutex<()>,
    stop: &'a AtomicBool,
    /// always: что сейчас напечатано; auto: committed-префикс в поле.
    injected: &'a Mutex<String>,
}

impl<'a> LiveField<'a> {
    fn new(
        gate: &'a PreviewGate,
        inject_lock: &'a Mutex<()>,
        stop: &'a AtomicBool,
        ledger: &'a Mutex<String>,
    ) -> Self {
        Self {
            gate,
            inject_lock,
            stop,
            injected: ledger,
        }
    }
}

/// Чем кончился тик печати в поле.
#[derive(Debug, PartialEq, Eq)]
enum FieldTyping {
    /// Ход не наступил (финал прошлой фразы ещё не вставлен): не печатали.
    Waiting,
    /// Финал взял замок раньше: петле пора заканчивать.
    Stopped,
    Done,
}

/// Проверка, что фокус в нужном поле (`live_target_ok`), и сведение
/// напечатанного (`inject::inject_incremental`) подставляются снаружи.
type TargetOk<'a> = &'a dyn Fn() -> bool;
type Reconcile<'a> = &'a dyn Fn(&str, &str) -> anyhow::Result<()>;

/// always: на каждый тик сводим напечатанное (`injected`) → `text` клавишами.
fn live_field_always(
    f: &LiveField,
    text: &str,
    target_ok: TargetOk,
    reconcile: Reconcile,
) -> FieldTyping {
    if !f.gate.open() {
        return FieldTyping::Waiting;
    }
    if !target_ok() {
        return FieldTyping::Done;
    }
    // Замок эмиссии клавиш: нажатия этой диктовки не чередуются с финалом предыдущей.
    let _inj = f.inject_lock.lock();
    // Гонка осиротевшего тика (P2-5): финал выставляет stop ДО взятия inject_lock —
    // перепроверяем под замком; взведён → тик ничего не печатает.
    if f.stop.load(Ordering::Acquire) {
        return FieldTyping::Stopped;
    }
    let prev = f.injected.lock().clone();
    if reconcile(&prev, text).is_ok() {
        *f.injected.lock() = text.to_string();
    }
    FieldTyping::Done
}

/// auto: печатаем КЛАВИШАМИ только стабилизированный committed-префикс (его считает
/// PrefixStabilizer — тот же источник истины, что и пилюля). Волатильный хвост в поле
/// НЕ печатаем — он может меняться. Сведение само даёт минимальный backspace
/// (кириллица — 1 backspace на букву).
fn live_field_auto(
    f: &LiveField,
    committed: &str,
    target_ok: TargetOk,
    reconcile: Reconcile,
) -> FieldTyping {
    if committed.is_empty() {
        return FieldTyping::Done;
    }
    if !f.gate.open() {
        return FieldTyping::Waiting;
    }
    if !target_ok() {
        return FieldTyping::Done;
    }
    // Замок эмиссии клавиш (как в always).
    let _inj = f.inject_lock.lock();
    // Перепроверка stop под замком (P2-5) — детачнутый тик не печатает
    // поверх идущего финала (тот выставляет stop ДО взятия inject_lock).
    if f.stop.load(Ordering::Acquire) {
        return FieldTyping::Stopped;
    }
    // already читаем ПОД замком: финал/стирание черновика могли обновить
    // committed, пока тик ждал, — дифф от устаревшего prev портил бы поле.
    let already = f.injected.lock().clone();
    if committed != already && reconcile(&already, committed).is_ok() {
        *f.injected.lock() = committed.to_string();
    }
    FieldTyping::Done
}

/// Split a cloud snapshot by agreement between recent passes. A revised
/// prefix invalidates the old boundary: never splice two different sentences.
pub(crate) struct PrefixStabilizer {
    /// История последних N партиалов (каждый — вектор токенов).
    history: std::collections::VecDeque<Vec<String>>,
    n: usize,
    k: usize,
}

impl PrefixStabilizer {
    pub(crate) fn new(n: usize, k: usize) -> Self {
        Self {
            history: std::collections::VecDeque::with_capacity(n),
            n: n.max(1),
            k: k.max(1),
        }
    }

    /// Скормить новый сырой партиал. Возвращает (committed, volatile) как строки:
    /// committed — стабильный префикс (чёрный), volatile — текущий хвост (серый).
    pub(crate) fn push(&mut self, raw: &str) -> (String, String) {
        let toks: Vec<String> = raw.split_whitespace().map(|s| s.to_string()).collect();
        if self.history.len() == self.n {
            self.history.pop_front();
        }
        self.history.push_back(toks);

        // Стабильный префикс = общий ведущий токен-префикс последних `depth` партиалов.
        let depth = self.k.min(self.history.len());
        let last = self.history.back().unwrap();
        let mut stable = 0usize;
        'outer: while stable < last.len() {
            let tok = &last[stable];
            for h in self.history.iter().rev().take(depth) {
                if h.get(stable).map(|t| t == tok).unwrap_or(false) {
                    continue;
                }
                break 'outer;
            }
            stable += 1;
        }
        let split = if self.history.len() >= self.k {
            stable
        } else {
            0
        };
        (last[..split].join(" "), last[split..].join(" "))
    }
}

fn stop_and_process(capture: &mut Option<Capture>, ctx: &EngineCtx) {
    let Some(c) = capture.take() else {
        return;
    };
    finish_capture_and_process(c, ctx);
}

fn stop_tap_and_process(capture: &mut Option<Capture>, ctx: &EngineCtx) {
    let Some(c) = capture.take() else {
        return;
    };
    // A sub-180 ms press is the first half of the double-tap gesture, not a
    // useful dictation. Discard it instead of launching VAD/final ASR: that
    // removes model contention and makes the second press truly immediate.
    let _ = c.finish();
    let my_gen = ctx.gen.load(Ordering::SeqCst);
    ctx.recording.store(false, Ordering::SeqCst);
    restore_auto_mute(ctx);
    *ctx.active_target.lock() = None;
    if let Some(mut st) = ctx.partial.lock().take() {
        st.stop.store(true, Ordering::Release);
        st.abort.store(true, Ordering::Release);
        if let Some(join) = st.join.take() {
            finish_partial_without_blocking(join, st.kind);
        }
    }
    if ctx.settings.lock().play_sounds {
        sound::play(false);
    }
    set_status(ctx, "idle");
    clear_cancel_active_if_current(ctx, my_gen);
    dbg_log("hotkey: quick tap discarded as a double-tap gesture candidate");
}

/// Финалы в полёте. Распознавание длится по-разному, и без очереди второй
/// короткий финал вставлялся бы раньше первого длинного.
#[derive(Default)]
struct FinalQueue {
    pending: Mutex<BTreeSet<u64>>,
    changed: parking_lot::Condvar,
    /// С какого момента печать превью поколения упирается в чужой финал
    /// (для таймаута `preview_turn`).
    blocked_since: Mutex<std::collections::BTreeMap<u64, Instant>>,
}

/// Место финала в очереди; освобождается при любом выходе, включая панику.
struct FinalTicket {
    queue: Arc<FinalQueue>,
    gen: u64,
}

impl Drop for FinalTicket {
    fn drop(&mut self) {
        self.queue.pending.lock().remove(&self.gen);
        self.queue.changed.notify_all();
    }
}

impl FinalQueue {
    fn enter(queue: &Arc<Self>, gen: u64) -> FinalTicket {
        queue.pending.lock().insert(gen);
        FinalTicket {
            queue: Arc::clone(queue),
            gen,
        }
    }

    /// Идёт ли ещё финал хоть какого-то поколения.
    fn any_in_flight(&self) -> bool {
        !self.pending.lock().is_empty()
    }

    /// Идёт ли ещё финал поколения `gen` (билет не освобождён).
    fn in_flight(&self, gen: u64) -> bool {
        self.pending.lock().contains(&gen)
    }

    /// Неблокирующий ход печати превью поколения `gen` в поле: тик петли превью
    /// либо печатает, либо пропускает печать (плашка при этом уже обновлена).
    /// Ход наступает, когда все неотменённые финалы поколений ниже `gen` вставлены
    /// или упали, либо когда ожидание дошло до `timeout`. Финалы из `cancelled`
    /// отменены Esc и не держат очередь.
    fn preview_turn(
        &self,
        gen: u64,
        cancelled: &BTreeSet<u64>,
        now: Instant,
        timeout: Duration,
    ) -> bool {
        let blocked = self
            .pending
            .lock()
            .range(..gen)
            .any(|g| !cancelled.contains(g));
        let mut since = self.blocked_since.lock();
        since.retain(|g, _| *g >= gen);
        if !blocked {
            since.remove(&gen);
            return true;
        }
        let first = *since.entry(gen).or_insert(now);
        if now.saturating_duration_since(first) >= timeout {
            log::warn!("очередь финалов: прошлый финал завис, печатаем превью без него");
            return true;
        }
        false
    }

    /// Ждёт, пока все более ранние финалы вставлены, отменены или упали.
    /// По таймауту идёт дальше: зависший финал не держит очередь вечно.
    fn wait_turn(&self, gen: u64, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let mut pending = self.pending.lock();
        while pending.range(..gen).next().is_some() {
            if self.changed.wait_until(&mut pending, deadline).timed_out() {
                log::warn!("очередь финалов: предыдущий финал завис, вставляем без него");
                return;
            }
        }
    }
}

const FINAL_ORDER_TIMEOUT: Duration = Duration::from_secs(15);

/// Ход печати превью в поле для петли одной диктовки (always/auto). Плашка
/// обновляется всегда; в поле печатаем, только когда `open()`.
#[derive(Clone)]
struct PreviewGate {
    queue: Arc<FinalQueue>,
    cancelled: CancelledGens,
    gen: u64,
}

impl PreviewGate {
    fn new(ctx: &EngineCtx, gen: u64) -> Self {
        Self {
            queue: Arc::clone(&ctx.final_queue),
            cancelled: Arc::clone(&ctx.cancelled_gens),
            gen,
        }
    }

    fn open(&self) -> bool {
        self.queue.preview_turn(
            self.gen,
            &self.cancelled.lock(),
            Instant::now(),
            FINAL_ORDER_TIMEOUT,
        )
    }
}

fn finish_capture_and_process(c: Capture, ctx: &EngineCtx) {
    let rate = c.sample_rate();
    // Переполнение буфера записи (audio P2-1): хвост диктовки отброшен —
    // честно предупреждаем (хотя бы раз за запись), текст будет неполным.
    if c.overflowed() {
        dbg_log("stop: буфер записи переполнен (30 мин) — хвост диктовки отброшен");
        emit_error(
            &ctx.app,
            "Запись упёрлась в лимит 30 минут — конец диктовки не записан",
        );
    }
    // finish() дропает cpal Stream и забирает полный буфер.
    let samples = c.finish();
    ctx.recording.store(false, Ordering::SeqCst);
    restore_auto_mute(ctx);
    let stored_target_fp = ctx.active_target.lock().take();
    // Поколение ЭТОЙ диктовки — финал-поток сверит его перед вставкой (C4).
    let my_gen = ctx.gen.load(Ordering::SeqCst);
    // Во время обработки виден только индикатор.
    set_status(ctx, "transcribing");

    // Останавливаем петлю частичных результатов, но НИКОГДА не ждём её на
    // единственном engine command thread. Иначе быстрый следующий Start стоит
    // за Stop до 120 мс (local) или 2 с (whisper) и теряет начало речи.
    // Detached final сам сериализуется через asr_lock; устаревшее поколение
    // отсекается до дорогого ASR и перед вставкой.
    let partial_stop_started = Instant::now();
    let pstate = ctx.partial.lock().take();
    if let Some(mut st) = pstate {
        st.stop.store(true, Ordering::Release);
        if let Some(j) = st.join.take() {
            finish_partial_without_blocking(j, st.kind);
        }
        dbg_log(&format!(
            "[lat] stop_wait={}мс",
            partial_stop_started.elapsed().as_millis()
        ));
        // Переносим живое состояние в финальный проход (для inject_incremental реконсиляции).
        let live = LiveState {
            stream_mode: st.stream_mode,
            injected: st.injected,
            committed: st.committed,
            abort: st.abort,
            start_fp: st.start_fp,
        };
        register_pending_live_draft(ctx, my_gen, &live);
        let target_fp = live.start_fp.clone();
        if ctx.settings.lock().play_sounds {
            sound::play(false);
        }
        let ctx2 = ctx.clone();
        let ticket = FinalQueue::enter(&ctx.final_queue, my_gen);
        std::thread::spawn(move || {
            match run_guarded("process_utterance", || {
                process_utterance(&ctx2, samples, rate, Some(live), my_gen, target_fp)
            }) {
                Some(Err(err)) => {
                    log::error!("process_utterance: {err:#}");
                    report_process_err(&ctx2.app, &err);
                }
                Some(Ok(())) => {}
                None => emit_error(&ctx2.app, "Сбой при обработке диктовки"),
            }
            release_final(
                &ctx2.cancel_activity_lock,
                &ctx2.pending_live_draft,
                ticket,
                my_gen,
            );
            // Статус idle эмитим только если новая диктовка ещё не началась —
            // иначе перетёрли бы «recording» свежей диктовки (C3/C4).
            if ctx2.gen.load(Ordering::SeqCst) == my_gen {
                set_status_for_generation(&ctx2, "idle", my_gen, false);
            }
            clear_cancel_active_if_current(&ctx2, my_gen);
        });
        return;
    }

    if ctx.settings.lock().play_sounds {
        sound::play(false);
    }
    // Тяжёлую обработку выносим в отдельный поток, чтобы движок мог принять новую запись.
    let ctx2 = ctx.clone();
    let target_fp = stored_target_fp.unwrap_or_else(|| {
        let actx = crate::app_context::detect();
        let fp = actx.target_fingerprint();
        dbg_log(&format!(
            "stop: target fallback after status {}",
            fp.describe()
        ));
        fp
    });
    let ticket = FinalQueue::enter(&ctx.final_queue, my_gen);
    std::thread::spawn(move || {
        let _ticket = ticket;
        match run_guarded("process_utterance", || {
            process_utterance(&ctx2, samples, rate, None, my_gen, target_fp)
        }) {
            Some(Err(err)) => {
                log::error!("process_utterance: {err:#}");
                report_process_err(&ctx2.app, &err);
            }
            Some(Ok(())) => {}
            None => emit_error(&ctx2.app, "Сбой при обработке диктовки"),
        }
        if ctx2.gen.load(Ordering::SeqCst) == my_gen {
            set_status_for_generation(&ctx2, "idle", my_gen, false);
        }
        clear_cancel_active_if_current(&ctx2, my_gen);
    });
}

fn restore_auto_mute(ctx: &EngineCtx) {
    restore_auto_mute_arc(&ctx.auto_mute);
}

fn restore_auto_mute_arc(auto_mute: &Arc<Mutex<Option<AutoMuteGuard>>>) {
    if let Some(mut guard) = auto_mute.lock().take() {
        guard.restore();
        dbg_log("auto-mute: system output restored");
    }
}

fn clear_cancel_active_if_current(ctx: &EngineCtx, my_gen: u64) {
    let _activity = ctx.cancel_activity_lock.lock();
    if ctx.gen.load(Ordering::SeqCst) == my_gen
        && !ctx.recording.load(Ordering::SeqCst)
        && !ctx.improve_busy.load(Ordering::SeqCst)
    {
        ctx.cancel_active.store(false, Ordering::SeqCst);
    }
}

/// Финал поколения `my_gen` закончил работу: снимаем токен его черновика и
/// освобождаем место в очереди. Оба шага под замком коммита, которым владеет и
/// Start, поэтому Start видит либо «финал в полёте, токен на месте» (не трогает),
/// либо «финала и токена нет» (нечего стирать). Черновик упавшего финала при
/// любом порядке остаётся в поле как есть, новая фраза печатается после него.
fn release_final(
    activity: &Mutex<()>,
    slot: &Mutex<PendingLiveDrafts>,
    ticket: FinalTicket,
    my_gen: u64,
) {
    let _activity = activity.lock();
    let _ = take_pending_live_draft_from_slot(&mut slot.lock(), my_gen);
    drop(ticket);
}

fn cancel_current(capture: &mut Option<Capture>, ctx: &EngineCtx) {
    let my_gen = ctx.gen.load(Ordering::SeqCst);
    if let Some(c) = capture.take() {
        let _ = c.finish();
        ctx.recording.store(false, Ordering::SeqCst);
        restore_auto_mute(ctx);
        *ctx.active_target.lock() = None;
        let pstate = ctx.partial.lock().take();
        if let Some(mut st) = pstate {
            st.stop.store(true, Ordering::Release);
            if let Some(j) = st.join.take() {
                let t0 = Instant::now();
                while !j.is_finished() && t0.elapsed() < Duration::from_millis(150) {
                    std::thread::sleep(Duration::from_millis(10));
                }
                if j.is_finished() {
                    let _ = j.join();
                }
            }
            let live = LiveState {
                stream_mode: st.stream_mode,
                injected: st.injected,
                committed: st.committed,
                abort: st.abort,
                start_fp: st.start_fp,
            };
            erase_live_draft(ctx, Some(&live), my_gen);
        }
        {
            // Esc отменяет только эту фразу: финалы прошлых фраз в полёте и их
            // черновики в поле не трогаем, финалы вставятся как обычно.
            let _activity = ctx.cancel_activity_lock.lock();
            ctx.cancelled_gens.lock().insert(my_gen);
            ctx.gen.fetch_add(1, Ordering::SeqCst);
            ctx.cancel_active.store(false, Ordering::SeqCst);
        }
        set_status(ctx, "idle");
        dbg_log("cancel: активная диктовка отменена Esc");
        return;
    }
    if !ctx.cancel_active.load(Ordering::SeqCst) && !ctx.improve_busy.load(Ordering::SeqCst) {
        dbg_log("cancel: Esc проигнорирован — активной работы нет");
        return;
    }
    advance_generation_with_live_cleanup(ctx, false);
    *ctx.active_target.lock() = None;
    if ctx.improve_busy.load(Ordering::SeqCst) {
        emit_improve_status(&ctx.app, "cancelled", "Отменено");
    }
    set_status(ctx, "idle");
    dbg_log("cancel: текущее действие инвалидировано Esc");
}

fn improve_selection(ctx: &EngineCtx) {
    if ctx.recording.load(Ordering::SeqCst) || ctx.final_queue.any_in_flight() {
        emit_improve_status(&ctx.app, "busy", "Сначала завершите диктовку");
        return;
    }
    if ctx.improve_busy.swap(true, Ordering::SeqCst) {
        emit_improve_status(&ctx.app, "busy", "Улучшение уже выполняется");
        return;
    }
    {
        let _activity = ctx.cancel_activity_lock.lock();
        ctx.cancel_active.store(true, Ordering::SeqCst);
    }
    let ctx2 = ctx.clone();
    let my_gen = ctx.gen.load(Ordering::SeqCst);
    std::thread::spawn(move || {
        let result = improve_selection_inner(&ctx2, my_gen);
        ctx2.improve_busy.store(false, Ordering::SeqCst);
        clear_cancel_active_if_current(&ctx2, my_gen);
        if let Err(e) = result {
            log::warn!("improve selection: {e:#}");
            emit_improve_status(&ctx2.app, "error", &format!("{e}"));
        }
    });
}

fn improve_selection_inner(ctx: &EngineCtx, my_gen: u64) -> anyhow::Result<()> {
    emit_improve_status(&ctx.app, "copying", "Читаю выделенный текст");
    let selected = match inject::copy_selection_text()? {
        Some(t) => t,
        None => {
            emit_improve_status(
                &ctx.app,
                "no_selection",
                "Выделите текст и нажмите клавишу улучшения",
            );
            return Ok(());
        }
    };
    if ctx.gen.load(Ordering::SeqCst) != my_gen {
        return Ok(());
    }

    emit_improve_status(&ctx.app, "rewriting", "Улучшаю текст");
    let mut s = ctx.settings.lock().clone();
    let cloud_or_remote_rewrite = match s.ai_backend.as_str() {
        "gemini" | "openai_compat" => true,
        "ollama" => !crate::net::is_loopback_base_url(&s.ollama_url),
        _ => false,
    };
    if cloud_or_remote_rewrite {
        s.ai_backend = "off".into();
    }
    let corrections = {
        let conn = ctx.db.lock();
        load_corrections(&conn)
    };
    s.verbatim = false;
    s.remove_fillers = true;
    s.auto_punct = true;
    let mut text = postprocess::process(&selected, &s, &[], &[]);
    text = postprocess::apply_corrections(&text, &corrections);
    text = postprocess::normalize_spaces(&text);
    if text.trim().is_empty() {
        emit_improve_status(
            &ctx.app,
            "no_selection",
            "В выделении нет текста для улучшения",
        );
        return Ok(());
    }

    let actx = crate::app_context::detect();
    // Обработка одна для всех программ (D-046): «улучшить» - всегда документный стиль.
    let tone = String::from("doc");
    let (smart_instruction, ai_prompt_context) =
        effective_smart_instruction_for_app(&s, &actx, &tone);
    // «Улучшить выделенное»: живой черновик не печатался, окружение = выделение.
    let context_hint = rewrite_context_hint(ctx, &actx, Some(&text), "", false);
    let rewrite_tone = if ai_prompt_context {
        "ai"
    } else {
        tone.as_str()
    };
    let (refined, used_model, failure) = refine_text_with_fallback(
        &s,
        RewriteRequest {
            actx: &actx,
            text: &text,
            tone: rewrite_tone,
            smart_instruction: smart_instruction.as_deref(),
            context_hint: context_hint.as_deref(),
            corrections: &corrections,
            force: true,
        },
    );
    if !used_model {
        let message = if cloud_or_remote_rewrite {
            "Глобальное улучшение не отправляет выделенный текст в облако, применены локальные правила".to_string()
        } else if let Some(reason) = failure {
            // Таймаут, обрыв по лимиту токенов и потеря слов требуют РАЗНЫХ
            // действий пользователя — показываем настоящую причину.
            format!("Применены локальные правила: {reason}")
        } else {
            "Модель недоступна, применены локальные правила".to_string()
        };
        emit_improve_status(&ctx.app, "fallback_rules", &message);
    }
    if ctx.gen.load(Ordering::SeqCst) != my_gen {
        return Ok(());
    }

    let cur = crate::app_context::detect();
    let _inj = ctx.inject_lock.lock();
    let _commit = ctx.cancel_activity_lock.lock();
    if ctx.gen.load(Ordering::SeqCst) != my_gen {
        return Ok(());
    }
    let target_fp = actx.target_fingerprint();
    if !target_fp.matches(&cur) {
        emit_improve_status(&ctx.app, "cancelled", "Окно изменилось, вставка отменена");
        return Ok(());
    }
    inject::inject_keep_clipboard(&refined, "clipboard")?;
    emit_improve_status(&ctx.app, "inserted", "Текст улучшен");
    Ok(())
}

fn emit_improve_status(app: &AppHandle, status: &str, message: &str) {
    let _ = app.emit(
        "improve_status",
        serde_json::json!({ "status": status, "message": message }),
    );
}

/// Отправить ошибку финального прохода во фронт: для «нет модели» — специальное
/// предупреждение `no_model`, для прочего — общий `error`.
fn report_process_err(app: &AppHandle, err: &anyhow::Error) {
    if err.downcast_ref::<ModelMissing>().is_some() {
        emit_no_model(app);
    } else {
        emit_error(app, &format!("{err}"));
    }
}

/// Живое состояние диктовки, переданное в финальный проход для реконсиляции.
#[derive(Clone)]
struct LiveState {
    stream_mode: String,
    injected: Arc<Mutex<String>>,
    committed: Arc<Mutex<String>>,
    abort: Arc<AtomicBool>,
    start_fp: TargetFingerprint,
}

struct PendingLiveDraft {
    live: LiveState,
}

type PendingLiveDrafts = std::collections::BTreeMap<u64, PendingLiveDraft>;

/// Поколения, отменённые Esc (см. `EngineCtx::cancelled_gens`).
type CancelledGens = Arc<Mutex<BTreeSet<u64>>>;

impl LiveState {
    /// Было ли уже что-то физически напечатано в поле за эту диктовку.
    fn live_inserted(&self) -> bool {
        match self.stream_mode.as_str() {
            "always" => !self.injected.lock().is_empty(),
            "auto" => !self.committed.lock().is_empty(),
            _ => false,
        }
    }
}

/// Keep the final recognition input identical in the app, native replay and
/// CLI. Normalization must happen before either silence detector.
pub(crate) fn prepare_final_audio(
    vad: &Arc<Mutex<Option<crate::vad::SileroVad>>>,
    raw16: &[f32],
) -> (Vec<f32>, Vec<f32>, audio::InputGain) {
    let (normalized, gain) = audio::normalize_for_asr(raw16);
    let trimmed = audio::trim_silence(&normalized, 16000);
    let compact = compact_speech_for_final_asr(vad, &trimmed);
    (trimmed, compact, gain)
}

/// Финальный ASR не должен слушать длинную тишину: whisper особенно легко
/// галлюцинирует на хвостах и паузах. Для WAV, который уходит в whisper/cloud,
/// оставляем только речевые VAD-острова с небольшим запасом по краям.
fn compact_speech_for_final_asr(
    vad: &Arc<Mutex<Option<crate::vad::SileroVad>>>,
    samples: &[f32],
) -> Vec<f32> {
    const SPEECH_PROB: f32 = 0.35;
    const SIL_SPLIT: usize = 600 * 16;

    if samples.len() < 16000 / 5 {
        return samples.to_vec();
    }

    let chunk = crate::vad::CHUNK;
    let mut speech: Vec<bool> = Vec::with_capacity(samples.len() / chunk + 1);
    {
        let mut vg = vad.lock();
        let Some(v) = vg.as_mut() else {
            return samples.to_vec();
        };
        v.reset();
        for c in samples.chunks(chunk) {
            speech.push(v.process_chunk(c).unwrap_or(1.0) >= SPEECH_PROB);
        }
        v.reset();
    }
    if speech.is_empty() {
        return samples.to_vec();
    }
    if !speech.iter().any(|&x| x) {
        log::warn!(
            "VAD не нашёл речи в финальном буфере ({} мс, порог {SPEECH_PROB}) — запись выброшена целиком",
            samples.len() * 1000 / 16000
        );
        return Vec::new();
    }

    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut i = 0usize;
    while i < speech.len() {
        if !speech[i] {
            i += 1;
            continue;
        }
        let start_chunk = i;
        let mut last_voiced = i;
        let mut j = i + 1;
        while j < speech.len() {
            if speech[j] {
                last_voiced = j;
                j += 1;
                continue;
            }
            let mut k = j;
            while k < speech.len() && !speech[k] {
                k += 1;
            }
            if (k - j) * chunk >= SIL_SPLIT {
                break;
            }
            j = k;
        }
        let start = start_chunk * chunk;
        let end = ((last_voiced + 1) * chunk).min(samples.len());
        if end > start {
            spans.push((start, end));
        }
        i = j.max(last_voiced + 1);
    }

    if spans.is_empty() {
        log::warn!(
            "компакт финального ASR не выделил ни одного речевого островка ({} мс) — запись выброшена",
            samples.len() * 1000 / 16000
        );
        return Vec::new();
    }
    let kept: usize = spans.iter().map(|(s, e)| e.saturating_sub(*s)).sum();
    if kept * 4 < samples.len() * 3 {
        // Больше четверти записи не дошло до ASR: без этой строки «пропала
        // половина фразы» нечем отличить от ошибки модели.
        log::warn!(
            "компакт финального ASR: оставлено {} мс из {} мс в {} островках (порог {SPEECH_PROB})",
            kept * 1000 / 16000,
            samples.len() * 1000 / 16000,
            spans.len()
        );
    }
    if spans.len() == 1 {
        let (start, end) = spans[0];
        let padded_start = start.saturating_sub(FINAL_ASR_PAD_SAMPLES);
        let padded_end = (end + FINAL_ASR_PAD_SAMPLES).min(samples.len());
        if padded_end.saturating_sub(padded_start) + 16000 >= samples.len() {
            return samples.to_vec();
        }
    }
    stitch_final_asr_spans(samples, &spans)
}

const FINAL_ASR_PAD_SAMPLES: usize = 4800;
const FINAL_ASR_JOIN_SAMPLES: usize = 200 * 16;
const FINAL_ASR_JOIN_TAIL: usize = 2 * crate::vad::CHUNK; // 64 ms
const FINAL_ASR_JOIN_LEAD: usize = 4 * crate::vad::CHUNK; // 128 ms
const LOCAL_ASR_SIL_SPLIT_SAMPLES: usize = 600 * 16;

fn stitch_final_asr_spans(samples: &[f32], spans: &[(usize, usize)]) -> Vec<f32> {
    let kept: usize = spans.iter().map(|(s, e)| e.saturating_sub(*s)).sum();
    let joins: usize = spans
        .windows(2)
        .map(|pair| compacted_final_asr_gap(pair[1].0.saturating_sub(pair[0].1)))
        .sum();
    let mut out = Vec::with_capacity(kept + FINAL_ASR_PAD_SAMPLES * 2 + joins);
    let mut previous_end: Option<usize> = None;
    for (idx, &(speech_start, speech_end)) in spans.iter().enumerate() {
        if let Some(prev) = previous_end {
            // VAD can mark quiet consonants as silence. Replacing the whole
            // gap with zeros changed «вставь» to «ставь» even though the
            // preview heard it correctly. Keep both edges INSIDE the pause
            // budget, so a short join cannot trip the 600 ms segment split.
            let gap = &samples[prev..speech_start];
            let budget = compacted_final_asr_gap(gap.len()).min(gap.len());
            let tail = FINAL_ASR_JOIN_TAIL.min(budget);
            let lead = FINAL_ASR_JOIN_LEAD.min(budget - tail);
            out.extend_from_slice(&gap[..tail]);
            out.extend(std::iter::repeat_n(0.0, budget - tail - lead));
            out.extend_from_slice(&gap[gap.len() - lead..]);
        }
        let start = if idx == 0 {
            speech_start.saturating_sub(FINAL_ASR_PAD_SAMPLES)
        } else {
            speech_start
        };
        let end = if idx + 1 == spans.len() {
            (speech_end + FINAL_ASR_PAD_SAMPLES).min(samples.len())
        } else {
            speech_end
        };
        out.extend_from_slice(&samples[start..end]);
        previous_end = Some(speech_end);
    }
    out
}

fn compacted_final_asr_gap(gap_between_speech_spans: usize) -> usize {
    // Keep the paragraph signal but do not copy arbitrarily long silence into
    // final ASR. Shorter pauses become a 200 ms join, safely below the local
    // 600 ms segment boundary.
    if gap_between_speech_spans >= PARAGRAPH_GAP_SAMPLES {
        PARAGRAPH_GAP_SAMPLES
    } else {
        FINAL_ASR_JOIN_SAMPLES
    }
}

fn local_asr_gap_starts_segment(gap_samples: usize) -> bool {
    gap_samples >= LOCAL_ASR_SIL_SPLIT_SAMPLES
}

fn final_local_asr_samples<'a>(_trimmed: &'a [f32], speech_compacted: &'a [f32]) -> &'a [f32] {
    // Keep resident engines on the exact same pause-compacted audio that is
    // written to the replayable WAV. Feeding GigaAM the pre-compaction buffer
    // made its VAD split one spoken word into independent hypotheses; the
    // segment renderer then inserted a real space between those fragments.
    speech_compacted
}

fn generation_is_current(current: u64, expected: u64) -> bool {
    current == expected
}

/// Нужен ли ещё финал поколения `expected`. Новое нажатие хоткея финал прошлой
/// диктовки НЕ отменяет: он вставляется следом, иначе фраза, не успевшая
/// распознаться до следующего нажатия, пропадала целиком. В режимах живой печати
/// (always/auto) то же самое: черновик прошлой фразы остаётся в поле за своим
/// финалом, а печать превью нового поколения ждёт хода в `FinalQueue`
/// (`FinalQueue::preview_turn`), поэтому курсор стоит за черновиком.
/// Отменяет только Esc, и только фразу, на которой он нажат (`cancelled`).
fn final_still_wanted(current: u64, expected: u64, cancelled: &BTreeSet<u64>) -> bool {
    generation_is_current(current, expected) || !cancelled.contains(&expected)
}

fn final_generation_is_current(ctx: &EngineCtx, expected: u64) -> bool {
    final_still_wanted(
        ctx.gen.load(Ordering::Acquire),
        expected,
        &ctx.cancelled_gens.lock(),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FinalPipelineDecision {
    Continue,
    Reject { erase_live_draft: bool },
}

/// Decide whether a text hypothesis may enter the commit pipeline. History is
/// written only after that pipeline successfully inserts the final text, so a
/// `Reject` branch is also an explicit "no history" decision.
fn decide_final_pipeline(accepted_text: bool, live_inserted: bool) -> FinalPipelineDecision {
    if accepted_text {
        FinalPipelineDecision::Continue
    } else {
        FinalPipelineDecision::Reject {
            erase_live_draft: live_inserted,
        }
    }
}

fn final_text_is_insertable(text: &str) -> bool {
    !text.trim().is_empty() || text.contains('\n')
}

/// Стереть уже напечатанный живой черновик (режимы always/auto): голосовая
/// «отмена» или команды, съевшие весь текст, не должны оставлять в поле
/// черновик, набранный петлёй партиалов (включая само слово «отмена»).
/// Семантика «отмены»: в поле НИЧЕГО не остаётся.
///
/// Повторяет проверки финальной реконсиляции: gen-guard под inject_lock
/// (новая диктовка уже могла печатать — чужое не трогаем), abort и отпечаток
/// окна (чужое поле не трогаем). prev перечитывается ПОД замком (детачнутый
/// тик мог дописать черновик, пока мы ждали), стирание — prev → "" через
/// inject_incremental (минимальное число Backspace), после чего prev в Arc
/// обнуляется, чтобы повторный проход ничего не стирал дважды.
fn erase_live_draft(ctx: &EngineCtx, live: Option<&LiveState>, my_gen: u64) {
    let Some(l) = live else { return };
    if !l.live_inserted() {
        return; // живой вставки не было — стирать нечего
    }
    let cur = crate::app_context::detect();
    let _inj = ctx.inject_lock.lock();
    let _commit = ctx.cancel_activity_lock.lock();
    let _ = erase_live_draft_locked(ctx, l, my_gen, &cur);
}

/// Same operation with keyboard + generation locks already held. Keeping the
/// generation check and key emission in one critical section lets Start/Esc
/// safely take ownership of an older detached draft before bumping `gen`.
fn erase_live_draft_locked(
    ctx: &EngineCtx,
    l: &LiveState,
    expected_current_gen: u64,
    cur: &crate::app_context::AppContext,
) -> bool {
    if ctx.gen.load(Ordering::SeqCst) != expected_current_gen {
        dbg_log("отмена: поколение устарело — черновик не трогаем");
        return false;
    }
    if l.abort.load(Ordering::Acquire) {
        dbg_log("отмена: живая вставка была прервана — черновик не трогаем");
        return false;
    }
    if !l.start_fp.matches(cur) {
        dbg_log("отмена: окно сменилось — чужое поле не трогаем");
        return false;
    }
    // prev = что физически в поле (injected для always, committed для auto).
    let prev_arc = if l.stream_mode == "always" {
        &l.injected
    } else {
        &l.committed
    };
    let prev = prev_arc.lock().clone();
    if prev.is_empty() {
        return true;
    }
    match inject::inject_incremental(&prev, "") {
        Ok(()) => {
            *prev_arc.lock() = String::new();
            true
        }
        Err(e) => {
            log::warn!("отмена: стирание черновика не удалось: {e}");
            false
        }
    }
}

/// У каких режимов потока есть токен черновика (в never в поле ничего не печатается).
fn draft_token_mode(stream_mode: &str) -> bool {
    matches!(stream_mode, "always" | "auto")
}

fn register_pending_live_draft(ctx: &EngineCtx, generation: u64, live: &LiveState) {
    // Register the ownership token even when the ledger is still empty: a
    // partial worker may already be inside inject_lock and update the shared
    // Arc immediately after Stop. Start/Esc inspect the ledger only after
    // acquiring that same lock, so a genuinely empty token never triggers a
    // slow target lookup.
    if draft_token_mode(&live.stream_mode) {
        ctx.pending_live_draft
            .lock()
            .insert(generation, PendingLiveDraft { live: live.clone() });
    }
}

fn take_pending_live_draft_from_slot(
    slot: &mut PendingLiveDrafts,
    generation: u64,
) -> Option<PendingLiveDraft> {
    slot.remove(&generation)
}

fn take_pending_live_draft(ctx: &EngineCtx, generation: u64) -> Option<PendingLiveDraft> {
    take_pending_live_draft_from_slot(&mut ctx.pending_live_draft.lock(), generation)
}

fn pending_live_draft_is_registered(ctx: &EngineCtx, generation: u64) -> bool {
    ctx.pending_live_draft.lock().contains_key(&generation)
}

/// Claim and erase a detached draft as the current generation's terminal
/// action. The slot claim happens while both commit locks are held, so a new
/// Start/Esc cannot bump the generation between ownership transfer and erase.
fn erase_registered_live_draft(ctx: &EngineCtx, generation: u64) {
    if !pending_live_draft_is_registered(ctx, generation) {
        return;
    }
    let cur = crate::app_context::detect();
    let _inj = ctx.inject_lock.lock();
    let _commit = ctx.cancel_activity_lock.lock();
    if let Some(pending) = take_pending_live_draft(ctx, generation) {
        let _ = erase_live_draft_locked(ctx, &pending.live, generation, &cur);
    }
}

/// Токен черновика, который новый Start обязан убрать сам. Финал в полёте
/// владеет черновиком и дифает от него: Start его не трогает. Токен без финала
/// (вставка не удалась) остаётся сиротой - его Start стирает, как и раньше.
fn claim_orphaned_draft_at_start(
    slot: &mut PendingLiveDrafts,
    current: u64,
    final_in_flight: bool,
) -> Option<PendingLiveDraft> {
    if final_in_flight {
        None
    } else {
        take_pending_live_draft_from_slot(slot, current)
    }
}

/// Fast phase for a new Start. Claim an orphaned slot and bump generation while
/// holding the same locks as final commit, but never query Accessibility here.
/// The returned draft is cleaned only after CoreAudio is already capturing.
/// The draft of a final still in flight stays in the field and in its slot.
fn advance_generation_for_start(ctx: &EngineCtx) -> (u64, Option<PendingLiveDraft>) {
    let _inj = ctx.inject_lock.lock();
    let _activity = ctx.cancel_activity_lock.lock();
    let current = ctx.gen.load(Ordering::SeqCst);
    let inherited = claim_orphaned_draft_at_start(
        &mut ctx.pending_live_draft.lock(),
        current,
        ctx.final_queue.in_flight(current),
    );
    let next = ctx.gen.fetch_add(1, Ordering::SeqCst) + 1;
    ctx.cancel_active.store(true, Ordering::SeqCst);
    (next, inherited)
}

/// Erase a slot already claimed by a newer generation. The token was removed
/// before that generation bump, and both key emission and the generation check
/// are serialized here, so the stale final cannot race this cleanup and the new
/// partial loop has not started yet.
fn erase_claimed_live_draft_locked_to_generation(
    ctx: &EngineCtx,
    pending: Option<&PendingLiveDraft>,
    current_generation: u64,
    current_context: &crate::app_context::AppContext,
) -> bool {
    let Some(pending) = pending else {
        return false;
    };
    if !pending.live.live_inserted() {
        return false;
    }
    let _inj = ctx.inject_lock.lock();
    let _activity = ctx.cancel_activity_lock.lock();
    erase_live_draft_locked(ctx, &pending.live, current_generation, current_context)
}

fn erase_claimed_live_draft_with_fresh_context(
    ctx: &EngineCtx,
    pending: Option<&PendingLiveDraft>,
    current_generation: u64,
) -> bool {
    let Some(pending) = pending else {
        return false;
    };
    if !pending.live.live_inserted() {
        return false;
    }
    let current_context = detect_current_context();
    erase_claimed_live_draft_locked_to_generation(
        ctx,
        Some(pending),
        current_generation,
        &current_context,
    )
}

/// Во всех режимах потока (never тоже) Esc отменяет только своё поколение, а не
/// все ранние: осознанное отличие от 2.2.0.
/// Esc на поколении `generation`: отменяет только его финал и отдаёт токен его
/// черновика на стирание. Финалы более ранних фраз и их токены не трогаем.
fn cancel_generation(
    slot: &mut PendingLiveDrafts,
    cancelled: &mut BTreeSet<u64>,
    generation: u64,
) -> Option<PendingLiveDraft> {
    cancelled.insert(generation);
    take_pending_live_draft_from_slot(slot, generation)
}

fn has_physical_pending_draft(ctx: &EngineCtx, generation: u64) -> bool {
    ctx.pending_live_draft
        .lock()
        .get(&generation)
        .is_some_and(|pending| pending.live.live_inserted())
}

/// Esc: cancel the current generation's detached final without orphaning its
/// physical partial. Whichever side acquires the commit locks first owns the
/// draft: the final may commit it, or Esc erases it and advances the generation.
/// Finals of earlier phrases are not cancelled.
fn advance_generation_with_live_cleanup(ctx: &EngineCtx, cancel_active: bool) -> u64 {
    // Esc may afford a synchronous target check; keep inject_lock held so an
    // in-flight partial finishes its ledger update before we decide whether a
    // physical draft exists, and a final cannot commit during detection.
    let _inj = ctx.inject_lock.lock();
    let current = ctx.gen.load(Ordering::SeqCst);
    let detected = has_physical_pending_draft(ctx, current).then(detect_current_context);
    let _activity = ctx.cancel_activity_lock.lock();
    if let Some(pending) = cancel_generation(
        &mut ctx.pending_live_draft.lock(),
        &mut ctx.cancelled_gens.lock(),
        current,
    ) {
        if let Some(cur) = detected.as_ref() {
            let _ = erase_live_draft_locked(ctx, &pending.live, current, cur);
        }
    }
    let next = ctx.gen.fetch_add(1, Ordering::SeqCst) + 1;
    ctx.cancel_active.store(cancel_active, Ordering::SeqCst);
    next
}

/// Error exits before final reconciliation must not leave a speculative live
/// partial in the target field. The actual erasure remains guarded by target,
/// generation, abort, and the exact text tracked in `LiveState`.
fn erase_live_draft_on_error<T>(
    ctx: &EngineCtx,
    my_gen: u64,
    result: anyhow::Result<T>,
) -> anyhow::Result<T> {
    if result.is_err() {
        erase_registered_live_draft(ctx, my_gen);
    }
    result
}

/// Даже после усиления сигнал может остаться ниже рабочего уровня — это уже не
/// софт, а тракт записи: уровень микрофона в системе, расстояние, не тот вход.
/// Подсказываем один раз за запуск и только на осмысленной по длине диктовке,
/// чтобы не мигать тостом на каждом коротком tap.
fn warn_about_quiet_mic_once(ctx: &EngineCtx, gain: &audio::InputGain, capture_ms: u64) {
    const CRITICAL_LEVEL: f32 = 0.003;
    static HINTED: AtomicBool = AtomicBool::new(false);

    if capture_ms < 1500 || gain.speech_level <= 0.0 || gain.speech_level >= CRITICAL_LEVEL {
        return;
    }
    if HINTED.swap(true, Ordering::SeqCst) {
        return;
    }
    dbg_log(&format!(
        "микрофон очень тихий: уровень речи {:.4}, усиление ×{:.1} упёрлось в потолок",
        gain.speech_level, gain.gain
    ));
    emit_error(
        &ctx.app,
        "Микрофон очень тихий — поднимите уровень записи в настройках звука",
    );
}

fn process_utterance(
    ctx: &EngineCtx,
    samples: Vec<f32>,
    rate: u32,
    live: Option<LiveState>,
    my_gen: u64,
    mut target_fp: TargetFingerprint,
) -> anyhow::Result<()> {
    // Live auto/always may type partials before the final target check. Preserve
    // the original pre-dictation tail now; a later Accessibility snapshot would
    // already contain VoxFlow's own partial and would be an invalid anchor for
    // manual-correction learning.
    let field_before_context = target_fp.captured_context().field_text.clone();
    let field_before_dictation = compact_learning_text(&field_before_context);
    if !final_generation_is_current(ctx, my_gen) {
        dbg_log("финал: поколение устарело до препроцессинга — ASR пропущен");
        return Ok(());
    }
    if samples.is_empty() {
        // Первый tap double-tap жеста может завершиться до первого CoreAudio
        // callback. Это управляющий жест, поэтому не мигаем ложным norecog.
        dbg_log("финал: пустой короткий tap — нечего распознавать, norecog подавлен");
        // Normally no partial can exist without captured samples. Keep the
        // invariant defensive in case capture/live callbacks race at shutdown.
        erase_registered_live_draft(ctx, my_gen);
        return Ok(());
    }
    let s = ctx.settings.lock().clone();
    // Что-то уже физически напечатано клавишами (always/auto) за эту диктовку.
    let mut live_inserted = live.as_ref().map(|l| l.live_inserted()).unwrap_or(false);

    let t_all = Instant::now();
    let mut context_ms = 0u64;
    let t_pre = Instant::now();
    let raw16 = audio::resample_to_16k(&samples, rate);
    // Тихий микрофон — главная причина «съеденных» диктовок: пока уровень речи
    // был ниже порога обрезки, от тридцати секунд доезжал один громкий слог.
    // Поднимаем уровень ДО того, как за буфер возьмутся trim_silence, VAD и ASR.
    let (trimmed, speech_trimmed, gain) = prepare_final_audio(&ctx.vad_final, &raw16);
    let pre_ms = t_pre.elapsed().as_millis() as u64;
    let capture_ms = samples.len().saturating_mul(1000) as u64 / rate.max(1) as u64;
    dbg_log(&format!(
        "финал: audio raw={}мс mono={}мс trimmed={}мс speech={}мс level={:.4} gain=×{:.1}",
        capture_ms,
        raw16.len().saturating_mul(1000) as u64 / 16000,
        trimmed.len().saturating_mul(1000) as u64 / 16000,
        speech_trimmed.len().saturating_mul(1000) as u64 / 16000,
        gain.speech_level,
        gain.gain
    ));
    warn_about_quiet_mic_once(ctx, &gain, capture_ms);
    if speech_trimmed.len() < 16000 / 5 {
        // < ~0.2 c полезного звука — считаем, что речи не было
        dbg_log("финал: VAD не нашёл речь — распознавание пропущено");
        // A speculative live partial is not stronger evidence than the final
        // VAD decision. Remove only VoxFlow's known draft under the existing
        // target + generation guards.
        erase_registered_live_draft(ctx, my_gen);
        if should_emit_norecog(capture_ms) {
            let _ = ctx.app.emit(
                "norecog",
                serde_json::json!({ "message": "Не услышал речь — проверьте микрофон" }),
            );
        } else {
            dbg_log("финал: короткий управляющий tap — norecog подавлен");
        }
        return Ok(());
    }

    // Уникальное имя WAV на диктовку (C4): исключает гонку на общем файле, когда
    // финал предыдущей диктовки ещё в полёте, а уже стартовала следующая.
    let wav = paths::unique_tmp_path(&format!("utterance_{my_gen}"), "wav");
    let _wav_guard = paths::TempFileGuard::new(wav.clone());
    erase_live_draft_on_error(
        ctx,
        my_gen,
        audio::write_wav_16k_mono(&wav, &speech_trimmed),
    )?;
    let local_samples = final_local_asr_samples(&trimmed, &speech_trimmed);

    // Словарь, сниппеты и выученные исправления из БД (под локом).
    let (dict, snippets, corrections) = {
        let conn = ctx.db.lock();
        (
            load_dict(&conn),
            load_snippets(&conn),
            load_corrections(&conn),
        )
    };

    // ── ASR: приоритет облачного STT-провайдера, иначе Gemini, иначе локальный ASR-пайплайн ──
    // Финальный whisper-проход сериализуем тем же asr_lock, что и тики partial,
    // чтобы он никогда не пересёкся с частичным запросом (петля к этому моменту
    // уже остановлена и приджойнена — это пояс поверх подтяжек).
    //
    // ВАЖНО: облачный текст НЕ проходит whisper-гейт уверенности (тот завязан на
    // verbose_json локального whisper). Пустой ответ облака трактуем как norecog
    // ниже — общим путём (как и при отклонении гейта локальным проходом).
    // Avalon — основной STT по умолчанию, НО без ключа НЕ делаем бессмысленных сетевых
    // попыток (лишний RTT/таймаут): мгновенно работаем локально. «Умный
    // фолбэк» из решения пользователя: облако активно, только когда ключ реально есть
    // (общий хелпер cloud_stt_active — та же проверка, что в гарде старта и петле).
    let use_cloud_stt = s.cloud_stt_active();
    let use_cloud_gemini =
        s.cloud_asr && s.ai_backend == "gemini" && crate::gemini::available(&s.ai_api_key);
    // Local recognition can reuse the full target snapshot captured before the
    // overlay appeared. A fresh query is still mandatory before any remote ASR
    // or potentially remote rewrite, and always again under inject_lock.
    let needs_network_context_guard = use_cloud_stt || use_cloud_gemini;
    let asr_target = if target_fp.is_usable_dictation_target() && !needs_network_context_guard {
        dbg_log("финал: локальный ASR использует контекст, снятый при нажатии");
        Some(target_fp.captured_context())
    } else {
        let context_started = Instant::now();
        let detected = current_or_restored_target(ctx, &mut target_fp, "до ASR");
        context_ms += context_started.elapsed().as_millis() as u64;
        detected
    };
    let Some(asr_actx) = asr_target else {
        erase_registered_live_draft(ctx, my_gen);
        if !target_fp.is_own_app() {
            emit_error(
                &ctx.app,
                "Окно сменилось до распознавания - запись не отправлена в облако, повторите фразу",
            );
        }
        let _ = std::fs::remove_file(&wav);
        return Ok(());
    };
    let asr_prompt = if use_cloud_stt {
        let asr_previous_context_tail = asr_actx
            .focused_text_tail(ASR_PROMPT_PREVIOUS_CHARS)
            .or_else(|| last_dictation_context(ctx, &asr_actx));
        build_asr_prompt(
            asr_previous_context_tail.as_deref(),
            &dict,
            &snippets,
            &corrections,
        )
    } else {
        None
    };
    if !final_generation_is_current(ctx, my_gen) {
        dbg_log("финал: поколение устарело перед ASR — дорогой вызов пропущен");
        return Ok(());
    }
    let t0 = Instant::now();
    // Язык диктовки для бейджа overlay: Some("ru"/"en") у локальных резидентных
    // маршрутов, None (бейдж скрыт) у облака/whisper.
    let mut lang_badge: Option<&'static str> = None;
    let raw = if use_cloud_stt {
        // Облачный провайдер — основной путь. Сетевой вызов БЕЗ asr_lock
        // (asr_lock сериализует только whisper-server; облако к нему не обращается).
        match crate::cloud_stt::transcribe_with_prompt(&s, &wav, asr_prompt.as_deref()) {
            Ok(t) if !t.trim().is_empty() => {
                emit_stt_mode(&ctx.app, &s.stt_provider, false);
                // Облако без гейта уверенности — дешёвый анти-повтор обязателен.
                postprocess::dedup_repeated_ngrams(&t)
            }
            res => {
                // Ошибка ИЛИ пустой ответ → решаем по флагу fallback.
                match res {
                    Err(e) => log::warn!("облачный STT ({}) ошибка: {e}", s.stt_provider),
                    Ok(_) => log::warn!("облачный STT ({}) вернул пусто", s.stt_provider),
                }
                if s.stt_fallback_local {
                    if !final_generation_is_current(ctx, my_gen) {
                        dbg_log("финал: облачный запрос устарел — local fallback не запускаем");
                        return Ok(());
                    }
                    log::warn!("облачный STT недоступен — откат на локальное распознавание");
                    emit_stt_mode(&ctx.app, "local", true);
                    let (text, lang) =
                        erase_live_draft_on_error(ctx, my_gen, local_asr(ctx, &s, local_samples))?;
                    lang_badge = lang;
                    text
                } else {
                    // Fallback выключен — честно сообщаем об ошибке и выходим.
                    erase_registered_live_draft(ctx, my_gen);
                    if s.play_sounds {
                        sound::fail();
                    }
                    emit_error(&ctx.app, "Облачный STT недоступен");
                    let _ = std::fs::remove_file(&wav);
                    return Ok(());
                }
            }
        }
    } else if use_cloud_gemini {
        match crate::gemini::transcribe(
            &s.ai_api_key,
            &s.ai_model,
            &wav,
            &s.language,
            s.backend_timeout_s(false),
        ) {
            Ok(t) => postprocess::dedup_repeated_ngrams(&t),
            Err(e) => {
                if !final_generation_is_current(ctx, my_gen) {
                    dbg_log("финал: Gemini ASR устарел — local fallback не запускаем");
                    return Ok(());
                }
                log::warn!("облачный ASR (Gemini) ошибка: {e}; откат на локальное распознавание");
                let (text, lang) =
                    erase_live_draft_on_error(ctx, my_gen, local_asr(ctx, &s, local_samples))?;
                lang_badge = lang;
                text
            }
        }
    } else {
        let (t, lang) = erase_live_draft_on_error(ctx, my_gen, local_asr(ctx, &s, local_samples))?;
        lang_badge = lang;
        t
    };
    let ms = t0.elapsed().as_millis() as u64;
    if !final_generation_is_current(ctx, my_gen) {
        dbg_log("финал: ASR завершился для устаревшего поколения — постобработку пропускаем");
        return Ok(());
    }
    // Бейдж языка в пилюле: статус-объект { status, lang } по контракту overlay
    // (legacy-строки "idle"/"recording"/"transcribing" остаются как были).
    // Только если эта диктовка ещё актуальна — не перетираем статус следующей.
    if let Some(l) = lang_badge {
        if ctx.gen.load(Ordering::SeqCst) == my_gen {
            let _ = ctx.app.emit(
                "status",
                // Сюда доходит только локальный результат (у облака бейджа нет).
                serde_json::json!({
                    "status": "transcribing",
                    "lang": l,
                    "seq": my_gen,
                    "model": model_label(&s, false),
                    "ai": ai_status(&s),
                }),
            );
        }
    }
    let raw = postprocess::dedup_repeated_ngrams(&raw);

    if let FinalPipelineDecision::Reject { .. } =
        decide_final_pipeline(!raw.trim().is_empty(), live_inserted)
    {
        dbg_log(&format!(
            "финал: ASR вернул пустой текст за {ms}мс (pre={pre_ms}мс)"
        ));
        // Гейт уверенности/VAD отклонил (невнятно / тишина / чужой язык).
        // A live partial is speculative and does not carry the final word
        // confidence gate, so keeping it here would turn rejected noise into a
        // permanent phantom insertion. Erase only VoxFlow's exact known draft;
        // `erase_live_draft` refuses to touch another field or generation.
        //
        // ВАЖНО: это не системная ошибка. Пользователь мог случайно тапнуть хоткей,
        // отпустить слишком рано или говорить тише VAD-порога. Раньше здесь играл
        // sound::fail(), из-за чего нормальные "ничего не распознано" ощущались как
        // поломка приложения. Реальные ошибки (нет модели, облако недоступно и т.п.)
        // по-прежнему идут через emit_error/no_model и отдельные fail-пути.
        dbg_log("финал отклонён — безопасно убираем живой черновик");
        erase_registered_live_draft(ctx, my_gen);
        let _ = ctx.app.emit(
            "norecog",
            serde_json::json!({ "message": "Не расслышал — повторите чётче" }),
        );
        let _ = std::fs::remove_file(&wav);
        return Ok(());
    }

    // Контекст окна нужен и для тона, и для payload Ollama, и для rule-based
    // продолжения фразы. Детектим один раз после ASR и до постобработки.
    // The target was already validated immediately before ASR and is validated
    // again under inject_lock immediately before insertion. Re-running the same
    // synchronous macOS AppleScript here added latency without strengthening the
    // final TOCTOU guard, so reuse the captured context for tone/postprocessing.
    let mut actx = asr_actx.clone();
    dbg_log(&format!(
        "app: exe={} title_len={}",
        actx.exe,
        actx.title.chars().count()
    ));
    // Постобработка (правила) + выученные исправления.
    let t_post = Instant::now();
    let processed = process_dictation_text(&raw, &s, &dict, &snippets, &corrections);
    let snippet_expanded = processed.snippet_expanded;
    let voice_cancelled = processed.voice_cancelled;
    let mut text = processed.text;
    let post_ms = t_post.elapsed().as_millis() as u64;
    if voice_cancelled {
        dbg_log("финал: голосовая команда «отмена» — вставка и история пропущены");
        erase_registered_live_draft(ctx, my_gen);
        let _ = std::fs::remove_file(&wav);
        return Ok(());
    }
    if let FinalPipelineDecision::Reject { .. } =
        decide_final_pipeline(final_text_is_insertable(&text), live_inserted)
    {
        // Постобработка отвергла финал: speculative live draft тоже не должен
        // оставаться в поле.
        erase_registered_live_draft(ctx, my_gen);
        let _ = std::fs::remove_file(&wav);
        return Ok(());
    }

    // Голосовые команды уже применены отдельно к каждому обычному абзацу во
    // время process_dictation_text. Сниппет-абзацы остаются непрозрачными:
    // authored body с текстом "отмена" не должен отменять диктовку.
    if !snippet_expanded {
        text = postprocess::normalize_spaces(&text);
    }
    if let FinalPipelineDecision::Reject { .. } =
        decide_final_pipeline(!text.is_empty(), live_inserted)
    {
        erase_registered_live_draft(ctx, my_gen);
        let _ = std::fs::remove_file(&wav);
        return Ok(());
    }

    let current =
        || ctx.gen.load(Ordering::SeqCst) == my_gen && final_generation_is_current(ctx, my_gen);
    // A local ASR pass can take seconds. If a configured rewrite backend may
    // send text off-device, validate the target again immediately before that
    // possible egress; the earlier cloud-ASR guard is too old by this point.
    if !snippet_expanded && potentially_remote_rewrite(&s) {
        if !final_generation_is_current(ctx, my_gen) {
            dbg_log("финал: поколение устарело до remote rewrite — данные не отправляем");
            let _ = std::fs::remove_file(&wav);
            return Ok(());
        }
        let context_started = Instant::now();
        let fresh_target =
            current_or_restored_target(ctx, &mut target_fp, "перед удалённым rewrite");
        context_ms += context_started.elapsed().as_millis() as u64;
        let Some(fresh_actx) = fresh_target else {
            if current() && !s.auto_insert {
                emit_error(
                    &ctx.app,
                    "Окно сменилось. Текст не отправлен и не вставлен.",
                );
            } else if current() {
                keep_final_in_clipboard(
                    ctx,
                    &text,
                    "Окно сменилось. Текст в буфере, в облако не отправлен.",
                );
            }
            return Ok(());
        };
        if !current() {
            dbg_log("финал: поколение устарело во время target-check перед rewrite");
            let _ = std::fs::remove_file(&wav);
            return Ok(());
        }
        actx = fresh_actx;
    }

    // Профилей по программам нет (D-046): обработка одна для всех окон.
    let tone = String::from("neutral");
    // Prefer what is already in the focused field over VoxFlow's own memory.
    // This keeps sentence casing/punctuation continuous even when the existing
    // text was typed manually or inserted by another application.
    let visible_previous =
        visible_previous_context_tail(&actx, &field_before_context, live_inserted);
    // Модель видит только текст поля слева от курсора, чтобы продолжить мысль (D-065).
    // Память прошлых диктовок не идёт: её повтор модель вставляла в ответ (D-058).
    let context_hint = visible_previous.clone();
    let previous_context_tail = previous_context_with_memory_boundary(ctx, &actx, visible_previous);

    // ── Рерайт по смыслу под активное приложение (Gemini/Ollama/OpenAI-compatible) ──
    // Зовём модель везде, где настроен бэкенд, кроме кода/дословного режима:
    // именно она исправляет ослышки распознавания («Open I» → «OpenAI»), а
    // локальные правила этого не умеют. Обработка одна для всех программ (D-046).
    let (smart_instruction, ai_prompt_context) =
        effective_smart_instruction_for_app(&s, &actx, &tone);
    let rewrite_tone = if ai_prompt_context {
        "ai"
    } else {
        tone.as_str()
    };
    // Only opt-in personalization needs the recording after recognition.
    if !s.personalize {
        drop(_wav_guard);
    }
    let llm_eligible =
        !snippet_expanded && !text.trim().is_empty() && final_rewrite_eligible(&s, rewrite_tone);
    let t_llm = Instant::now();
    let mut fallback = None;
    if llm_eligible {
        if !current() {
            return Ok(());
        }
        let (processed, used_model, failure) = refine_text_with_fallback(
            &s,
            RewriteRequest {
                actx: &actx,
                text: &text,
                tone: rewrite_tone,
                smart_instruction: smart_instruction.as_deref(),
                context_hint: context_hint.as_deref(),
                corrections: &corrections,
                force: false,
            },
        );
        if used_model {
            text = processed;
        } else {
            // Keep the local rules, dictionary and corrections. Never paste a rejected answer.
            fallback = Some(rewrite_fallback_hint(failure.as_deref()));
        }
    }
    let llm_ms = t_llm.elapsed().as_millis() as u64;

    // C5: после apply_corrections и LLM-рерайта пробелы могли «съехать»
    // (replace_ci — сырая подстрочная замена; LLM иногда добавляет лишние пробелы).
    // normalize_spaces внутри postprocess::process отрабатывает РАНЬШЕ этих шагов,
    // поэтому нормализуем ещё раз — финально, перед вставкой.
    if !snippet_expanded {
        text = postprocess::normalize_spaces(&text);
        if conversational_continuation_enabled(&tone) {
            text = postprocess::soften_false_sentence_breaks(&text);
        }
        // Дословный режим регистр не трогает: tone здесь всегда «neutral».
        let tone_for_context = if s.verbatim {
            "verbatim"
        } else {
            tone.as_str()
        };
        text = continue_from_previous_context(
            &text,
            previous_context_tail.as_deref(),
            tone_for_context,
        );
        text = postprocess::normalize_spaces(&text);
    }
    if should_preserve_unfinished_ending(&s, &tone, snippet_expanded) {
        text = postprocess::preserve_unfinished_ending(&text, &raw);
    }
    if let FinalPipelineDecision::Reject { .. } =
        decide_final_pipeline(final_text_is_insertable(&text), live_inserted)
    {
        erase_registered_live_draft(ctx, my_gen);
        let _ = std::fs::remove_file(&wav);
        return Ok(());
    }

    // ── Generation-guard (C4) ──
    // Финал вытесненного поколения всё равно нужен (см. `final_still_wanted`); не
    // нужен только отменённый Esc. Вставки идут по порядку через FinalQueue, а
    // `last_injected_gen` не даёт вставить одно поколение дважды.
    // Чистим за собой временный WAV и выходим.
    if !final_generation_is_current(ctx, my_gen) {
        dbg_log("финал: отменён Esc — вставку пропускаем");
        let _ = std::fs::remove_file(&wav);
        return Ok(());
    }

    if !s.auto_insert {
        let mut payload = settled_partial_payload(&text, &text, my_gen, lang_badge);
        payload["prepared"] = true.into();
        payload["fallback"] = fallback.into();
        if !crate::review::wait(&ctx.app, payload, current)? {
            return Ok(());
        }
    }

    // ── Финальная вставка ──
    // always/auto (и live-текст уже физически вставлен): реконсиляция
    // напечатанного → финальный текст
    //   КЛАВИШАМИ (inject_incremental) — предыдущее тоже печаталось, диффы валидны.
    //   При смене окна (abort) чужое поле не трогаем.
    // never / без петли: обычная вставка целиком (clipboard/type как раньше).
    let live_mode = live
        .as_ref()
        .map(|l| l.stream_mode.as_str())
        .unwrap_or("never");
    // Target detection may call platform accessibility APIs. Keep it outside
    // the keyboard lock so a new hotkey can invalidate this generation while
    // detection is running instead of waiting behind it.
    ctx.final_queue.wait_turn(my_gen, FINAL_ORDER_TIMEOUT);
    let context_started = Instant::now();
    let final_target = current_or_restored_target(ctx, &mut target_fp, "перед вставкой");
    context_ms += context_started.elapsed().as_millis() as u64;
    if !current() {
        return Ok(());
    }
    let Some(final_target_actx) = final_target else {
        // Do not press keys without a verified target, but never lose a fully
        // recognized result: leave exactly this text ready for manual paste.
        erase_registered_live_draft(ctx, my_gen);
        keep_final_in_clipboard(
            ctx,
            &text,
            "Активное окно не удалось подтвердить. Текст сохранён в буфере обмена",
        );
        let _ = std::fs::remove_file(&wav);
        return Ok(());
    };
    // Commit protocol: inject_lock serializes key emission; cancel_activity_lock
    // makes generation-check + paste atomic with Start's generation bump. The
    // slow target query above is deliberately outside both locks.
    let inject_guard = ctx.inject_lock.lock();
    let commit_guard = ctx.cancel_activity_lock.lock();
    if !current() {
        dbg_log("финал: поколение устарело после target-check — вставку пропускаем");
        drop(inject_guard);
        let _ = std::fs::remove_file(&wav);
        return Ok(());
    }
    if ctx.last_injected_gen.load(Ordering::SeqCst) == my_gen {
        dbg_log("финал: это поколение уже вставлено — пропускаем");
        drop(inject_guard);
        let _ = std::fs::remove_file(&wav);
        return Ok(());
    }
    // A partial worker that was already inside inject_lock at Stop may have
    // finished after the earlier snapshot. Re-read the shared ledger under the
    // commit lock, then require the still-registered ownership token before
    // touching a physical live draft. Start/Esc remove that token before they
    // invalidate this generation, so a stale final can never rewrite their text.
    live_inserted = live.as_ref().map(|l| l.live_inserted()).unwrap_or(false);
    if live_inserted && !pending_live_draft_is_registered(ctx, my_gen) {
        dbg_log("финал: ownership live-черновика уже передан Start/Esc — вставку пропускаем");
        drop(commit_guard);
        drop(inject_guard);
        let _ = std::fs::remove_file(&wav);
        return Ok(());
    }
    let mut final_inserted = false;
    let mut insert_error: Option<String> = None;
    let t_inj = Instant::now();
    match (live.as_ref(), live_mode) {
        (Some(l), "always") | (Some(l), "auto") if live_inserted => {
            if l.abort.load(Ordering::Acquire) || !target_fp.matches(&final_target_actx) {
                l.abort.store(true, Ordering::Release);
                dbg_log("финал: окно сменилось — реконсиляцию пропускаем, итог в буфер");
                // В поле остался черновик, итог с правками раньше пропадал.
                keep_final_in_clipboard(
                    ctx,
                    &text,
                    "Окно сменилось во время диктовки. Итоговый текст в буфере обмена",
                );
            } else {
                // prev = что уже физически в поле (injected для always, committed для auto).
                let live_ledger = if l.stream_mode == "always" {
                    Arc::clone(&l.injected)
                } else {
                    Arc::clone(&l.committed)
                };
                let prev = live_ledger.lock().clone();
                if text.contains('\n') {
                    // Абзацы должны быть автоматическими, но Enter в чатах опасен.
                    // Поэтому живой черновик стираем клавишами, а финальный
                    // многострочный текст вставляем одним безопасным clipboard-paste.
                    let _ = inject::set_clipboard_text(&text)
                        .map_err(|e| log::warn!("clipboard final text: {e}"));
                    match inject::inject_incremental(&prev, "") {
                        Err(e) => {
                            log::warn!("финальная очистка live-черновика: {e}");
                            insert_error = Some(format!("{e:#}"));
                        }
                        Ok(()) => {
                            // The physical draft is already gone. Update the
                            // ledger before the separate paste so a failed paste
                            // can never make the next Start backspace it twice.
                            *live_ledger.lock() = String::new();
                            if let Err(e) = inject::inject_keep_clipboard(&text, "clipboard") {
                                log::warn!("финальная clipboard-вставка с абзацами: {e}");
                                insert_error = Some(format!("{e:#}"));
                            } else {
                                *live_ledger.lock() = text.clone();
                                final_inserted = true;
                            }
                        }
                    }
                } else {
                    let flat = flatten_breaks(&text);
                    let _ = inject::set_clipboard_text(&flat)
                        .map_err(|e| log::warn!("clipboard final text: {e}"));
                    if let Err(e) = inject::inject_incremental(&prev, &flat) {
                        log::warn!("финальная реконсиляция: {e}");
                        insert_error = Some(format!("{e:#}"));
                    } else {
                        *live_ledger.lock() = flat;
                        final_inserted = true;
                    }
                }
            }
        }
        _ => {
            // never-режим или петли не было — поведение как раньше (вставка целиком).
            // Ошибку пробрасываем ПОСЛЕ уборки временного WAV (иначе утечка в tmp).
            if let Err(e) =
                inject::inject_to_target(&text, &s.paste_method, &final_target_actx.window_id)
            {
                dbg_log(&format!("финал: ошибка вставки: {e:#}"));
                drop(inject_guard);
                let _ = std::fs::remove_file(&wav);
                return Err(e);
            }
            final_inserted = true;
        }
    }
    if final_inserted {
        // Clear the ownership token only after the field contains the confirmed
        // final text. Until this exact point a concurrent Start/Esc is blocked
        // by the two guards and may not mistake the final for a stale draft.
        let _ = take_pending_live_draft(ctx, my_gen);
        ctx.last_injected_gen.store(my_gen, Ordering::SeqCst);
    }
    drop(inject_guard); // освобождаем замок клавиш сразу после вставки
    drop(commit_guard); // новый Start блокируется только на самом paste
    if !final_inserted {
        if let Some(err) = insert_error {
            dbg_log(&format!(
                "финал: вставка не выполнена — история/transcript пропущены: {err}"
            ));
            emit_error(&ctx.app, insertion_failure_help());
        } else {
            dbg_log("финал: вставка не выполнена — история/transcript пропущены");
        }
        let _ = std::fs::remove_file(&wav);
        return Ok(());
    }
    if final_inserted {
        remember_dictation_context(
            ctx,
            &actx,
            &text,
            postprocess::utterance_has_explicit_terminal_punctuation(&raw),
        );
        emit_final_preview(&ctx.app, &text, my_gen, lang_badge, fallback);
    }
    let inject_ms = t_inj.elapsed().as_millis() as u64;
    // Сквозной замер этапов финала: отпускание клавиши → текст в поле.
    dbg_log(&format!(
        "[lat] gen={my_gen} pre={pre_ms}мс context={context_ms}мс asr={ms}мс post={post_ms}мс llm={llm_ms}мс inject={inject_ms}мс total={}мс",
        t_all.elapsed().as_millis()
    ));
    // Open a short, privacy-scoped learning window. The keyboard hook sends
    // only a boolean ManualEdit signal; the actual edited value is read later
    // from this exact field through Accessibility/UIA (never via clipboard).
    // Snippet bodies are authored templates, not ASR hypotheses: editing a
    // rendered snippet must not silently create a global speech correction.
    // Авто-обучение исправлений — опция (по умолчанию ВЫКЛ): эвристика склонна
    // плодить мусорные пары, бьющие по нормальным словам. Выключено → окно
    // обучения не открываем вовсе; ручные пары из «Исправлений» не затрагиваются.
    let learn_enabled = ctx.settings.lock().learn_corrections;
    if !learn_enabled || snippet_expanded || text.split_whitespace().next().is_none() {
        close_correction_capture(ctx);
    } else {
        let learning_field_before = if live_inserted {
            field_before_dictation
        } else {
            compact_learning_text(&final_target_actx.field_text)
        };
        *ctx.last_inject.lock() = Some(LastInject {
            text: text.clone(),
            at: Instant::now(),
            target_fp: target_fp.clone(),
            field_id: final_target_actx.field_id.clone(),
            field_role: final_target_actx.field_role.clone(),
            field_subrole: final_target_actx.field_subrole.clone(),
            field_before: learning_field_before,
            manual_edit_at: None,
            pending_observation: None,
        });
        ctx.correction_capture_active.store(true, Ordering::Release);
    }

    let words = text.split_whitespace().count() as u32;
    if words == 0 {
        // Вся диктовка была одиночной командой («с новой строки»/«абзац»):
        // текст после команд — только whitespace ("\n"/"\n\n"). Вставка выше
        // ВЫПОЛНЕНА (inject принимает whitespace clipboard-путём), но запись
        // в историю/статистику и событие transcript с «пустым» текстом — мусор
        // в Dashboard (words==0), поэтому пропускаем. Датасет персонализации
        // пара (аудио ↔ "\n") тоже не учит ничему — не сохраняем.
        dbg_log("финал: текст — только whitespace (команда) — история/transcript пропущены");
        let _ = std::fs::remove_file(&wav);
        return Ok(());
    }
    {
        // P2-8: app_context уже вычислен выше (для тона) — пишем его в history.app,
        // а не пустую строку: бейдж приложения в Истории и Stats.apps_count оживают.
        let conn = ctx.db.lock();
        let _ = db::record_dictation(&conn, &text, &actx.exe, words, ms);
    }
    // Персонализация: сохраняем пару (аудио ↔ текст) в датасет.
    if s.personalize {
        save_sample(ctx, &wav, &text);
    }
    // Убираем за собой уникальный временный WAV этой диктовки (C4).
    let _ = std::fs::remove_file(&wav);
    let _ = ctx.app.emit(
        "transcript",
        serde_json::json!({ "text": text, "ms": ms, "words": words, "seq": my_gen }),
    );
    Ok(())
}

fn insertion_failure_help() -> &'static str {
    if cfg!(target_os = "macos") {
        "Не удалось вставить текст. Разрешите VoxFlow в macOS Privacy & Security -> Accessibility"
    } else if cfg!(windows) {
        "Не удалось вставить текст. Верните фокус в целевое поле и попробуйте способ вставки «Буфер обмена»"
    } else {
        "Не удалось вставить текст. Верните фокус в целевое поле"
    }
}

fn potentially_remote_rewrite(s: &Settings) -> bool {
    let selected_remote = match s.ai_backend.as_str() {
        "gemini" => crate::gemini::available(&s.ai_api_key),
        "openai_compat" => {
            crate::rewrite::configured(s) && !crate::net::is_loopback_base_url(&s.rewrite_base_url)
        }
        _ => false,
    };
    let remote_ollama = s.ai_backend == "ollama"
        && crate::ollama::configured(&s.ollama_url)
        && !crate::net::is_loopback_base_url(&s.ollama_url);
    selected_remote || remote_ollama
}

/// Сохранить пару (аудио 16 кГц ↔ распознанный текст) в датасет персонализации.
fn save_sample(ctx: &EngineCtx, wav: &std::path::Path, text: &str) {
    let now = chrono::Local::now();
    let stamp = now.format("%Y%m%d_%H%M%S_%3f").to_string();
    let dest = paths::dataset_dir().join(format!("{stamp}.wav"));
    let audio = match std::fs::copy(wav, &dest) {
        Ok(_) => match paths::set_private_file_permissions(&dest) {
            Ok(()) => dest.to_string_lossy().to_string(),
            Err(e) => {
                let _ = std::fs::remove_file(&dest);
                log::warn!("save_sample permissions: {e}");
                String::new()
            }
        },
        Err(e) => {
            log::warn!("save_sample copy: {e}");
            String::new()
        }
    };
    let ts = now.format("%Y-%m-%d %H:%M:%S").to_string();
    let conn = ctx.db.lock();
    let _ = conn.execute(
        "INSERT INTO samples(ts,audio,text) VALUES(?1,?2,?3)",
        rusqlite::params![ts, audio, text],
    );
}

/// Адаптивный biasing частыми словами — ВЫКЛЮЧЕН (сбивал распознавание), оставлен для будущего.
#[allow(dead_code)]
fn adaptive_prompt(db: &Arc<Mutex<Connection>>) -> Option<String> {
    let texts: Vec<String> = {
        let conn = db.lock();
        let mut out = Vec::new();
        if let Ok(mut stmt) = conn.prepare("SELECT text FROM samples ORDER BY id DESC LIMIT 400") {
            if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                out.extend(rows.flatten());
            }
        }
        if out.is_empty() {
            if let Ok(mut stmt) =
                conn.prepare("SELECT text FROM history ORDER BY id DESC LIMIT 400")
            {
                if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                    out.extend(rows.flatten());
                }
            }
        }
        out
    };
    if texts.is_empty() {
        return None;
    }
    let mut freq: HashMap<String, u32> = HashMap::new();
    for t in &texts {
        for w in t.split(|c: char| !c.is_alphanumeric()) {
            if w.chars().count() >= 4 {
                *freq.entry(w.to_lowercase()).or_default() += 1;
            }
        }
    }
    let mut v: Vec<(String, u32)> = freq.into_iter().filter(|(_, c)| *c >= 2).collect();
    if v.is_empty() {
        return None;
    }
    v.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
    let top: Vec<String> = v.into_iter().take(40).map(|(w, _)| w).collect();
    Some(top.join(" "))
}

/// Загрузить и сверить полную fp32 (SHA-256 с маркером, затем веса). Тяжёлая
/// часть: вызывать вне лока `ctx.gigaam` и вне горячего пути диктовки.
fn load_gigaam_fp32(threads: usize) -> anyhow::Result<crate::gigaam::GigaAm> {
    crate::models::verify_dir_model(crate::models::GIGAAM_FP32_NAME)?;
    let mut g = crate::gigaam::GigaAm::load_files(
        &crate::models::gigaam_fp32_dir(),
        threads,
        &crate::gigaam::FP32_FILES,
    )?;
    let _ = g.transcribe(&vec![0.0f32; 8000]); // прогрев до подмены
    Ok(g)
}

fn report_fp32_failure(ctx: &EngineCtx, e: &anyhow::Error) {
    log::warn!("gigaam fp32: {e:#}; работаем на быстрой int8");
    crate::models::mark_gigaam_fp32_broken();
    let _ = ctx.app.emit(
        "model:error",
        serde_json::json!({
            "name": crate::models::GIGAAM_FP32_NAME,
            "error": "Полная модель GigaAM не загрузилась, диктовка идёт на быстрой версии. Удалите полную модель и скачайте её заново.",
        }),
    );
}

/// Гарантировать загруженный резидентный GigaAM (загрузка ~1 c, один раз).
/// Лок держится на время загрузки — параллельный вызов дождётся и увидит Some.
/// Уже загруженная модель не меняется здесь никогда: подмену int8 на fp32 делает
/// `upgrade_gigaam_in_background`, чтобы диктовка не ждала 885 МБ.
/// Любой отказ fp32 -> понятное сообщение в «Моделях» и работа на int8.
fn ensure_gigaam(ctx: &EngineCtx, s: &Settings) -> anyhow::Result<()> {
    use crate::models::{GigaVariant, GIGAAM_NAME};
    let mut guard = ctx.gigaam.lock();
    if guard.is_some() {
        return Ok(());
    }
    let threads = s.effective_threads() as usize;
    if crate::models::gigaam_variant() == Some(GigaVariant::Fp32) {
        let t = Instant::now();
        match load_gigaam_fp32(threads) {
            Ok(g) => {
                dbg_log(&format!(
                    "gigaam fp32: загружен за {} мс",
                    t.elapsed().as_millis()
                ));
                *guard = Some(g);
                return Ok(());
            }
            Err(e) => report_fp32_failure(ctx, &e),
        }
    }
    let dir = paths::gigaam_dir();
    if !crate::gigaam::dir_ready(&dir) {
        return Err(anyhow::Error::new(ModelMissing));
    }
    crate::models::verify_dir_model(GIGAAM_NAME)?;
    let t = Instant::now();
    let g = crate::gigaam::GigaAm::load(&dir, threads)?;
    dbg_log(&format!(
        "gigaam: загружен за {} мс",
        t.elapsed().as_millis()
    ));
    *guard = Some(g);
    Ok(())
}

/// Идёт фоновая загрузка fp32: вторая параллельная не стартует (885 МБ дважды).
static FP32_UPGRADING: AtomicBool = AtomicBool::new(false);

/// Фоновая загрузка fp32 сразу по готовности полной модели: пока она грузится
/// (вне лока), диктовка идёт на int8; пустой слот заполняется тем же путём.
/// В памяти остаётся одна модель.
fn upgrade_gigaam_in_background(ctx: EngineCtx) {
    use crate::models::GigaVariant;
    if FP32_UPGRADING.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(move || {
        let fp32_loaded = ctx.gigaam.lock().as_ref().is_some_and(|g| g.fp32);
        if !fp32_loaded && crate::models::gigaam_variant() == Some(GigaVariant::Fp32) {
            let threads = ctx.settings.lock().effective_threads() as usize;
            match load_gigaam_fp32(threads) {
                Ok(g) => {
                    *ctx.gigaam.lock() = Some(g);
                    dbg_log("gigaam fp32: загружена в фоне");
                }
                Err(e) => report_fp32_failure(&ctx, &e),
            }
        }
        FP32_UPGRADING.store(false, Ordering::SeqCst);
    });
}

/// Гарантировать загруженный резидентный Parakeet (en/auto) — по образцу
/// ensure_gigaam: ленивая загрузка один раз, лок держится на время загрузки.
/// Модель НЕ скачивается автоматически — только проверка готовности каталога.
fn ensure_parakeet(ctx: &EngineCtx, s: &Settings) -> anyhow::Result<()> {
    let mut guard = ctx.parakeet.lock();
    if guard.is_some() {
        return Ok(());
    }
    let dir = paths::parakeet_dir();
    if !crate::parakeet::dir_ready(&dir) {
        return Err(anyhow::Error::new(ModelMissing));
    }
    crate::models::verify_dir_model(crate::models::PARAKEET_NAME)?;
    let t = Instant::now();
    let p = crate::parakeet::Parakeet::load(&dir, s.effective_threads() as usize)?;
    dbg_log(&format!(
        "parakeet: загружен за {} мс",
        t.elapsed().as_millis()
    ));
    *guard = Some(p);
    Ok(())
}

/// Типизированная ошибка «модель не установлена» — чтобы отличать её от прочих
/// сбоев (микрофон/сервер) и показывать специальное предупреждение «Выберите модель»,
/// а не глотать в общий "error". Матчится через `err.downcast_ref::<ModelMissing>()`.
#[derive(Debug)]
struct ModelMissing;
impl std::fmt::Display for ModelMissing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Модель не установлена — скачайте её во вкладке «Модель»."
        )
    }
}
impl std::error::Error for ModelMissing {}

/// true, если выбранному маршруту нечем распознавать.
fn no_model_installed(s: &Settings) -> bool {
    !crate::models::dir_model_ready(&s.local_asr_model) && no_fast_model(s)
}

fn no_fast_model(s: &Settings) -> bool {
    let parakeet_ready = || crate::models::dir_model_ready(crate::models::PARAKEET_NAME);
    match local_route(s) {
        LocalRoute::GigaAm => !crate::models::gigaam_available(),
        LocalRoute::Parakeet => !parakeet_ready(),
        LocalRoute::Auto => !crate::models::gigaam_available() && !parakeet_ready(),
    }
}

fn load_dict(conn: &Connection) -> Vec<postprocess::Dict> {
    let mut out = Vec::new();
    if let Ok(mut stmt) = conn.prepare("SELECT term, replacement FROM dictionary") {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok(postprocess::Dict {
                term: r.get(0)?,
                replacement: r.get(1)?,
            })
        }) {
            out.extend(rows.flatten());
        }
    }
    out
}

fn load_snippets(conn: &Connection) -> Vec<postprocess::Snippet> {
    let mut out = Vec::new();
    if let Ok(mut stmt) = conn.prepare("SELECT trigger, content, is_template FROM snippets") {
        if let Ok(rows) = stmt.query_map([], |r| {
            let is_t: i64 = r.get(2)?;
            Ok(postprocess::Snippet {
                trigger: r.get(0)?,
                content: r.get(1)?,
                is_template: is_t != 0,
            })
        }) {
            out.extend(rows.flatten());
        }
    }
    out
}

fn set_status(ctx: &EngineCtx, status: &str) {
    set_status_with_latch(ctx, status, false);
}

fn set_status_with_latch(ctx: &EngineCtx, status: &str, latched: bool) {
    set_status_for_generation(ctx, status, ctx.gen.load(Ordering::SeqCst), latched);
}

// A detached final must not label its idle event with a newer recording's id.
fn set_status_for_generation(ctx: &EngineCtx, status: &str, seq: u64, latched: bool) {
    let payload = {
        let s = ctx.settings.lock();
        status_payload(&s, status, seq, latched)
    };
    let _ = ctx.app.emit("status", payload);
}

/// Объект события "status". Каждый emit несёт `model` и `ai`: капсула держит
/// метку по последнему статусу, и статус без полей не должен её прятать.
fn status_payload(s: &Settings, status: &str, seq: u64, latched: bool) -> serde_json::Value {
    let cloud = s.cloud_stt_active()
        || (s.cloud_asr && s.ai_backend == "gemini" && crate::gemini::available(&s.ai_api_key));
    serde_json::json!({
        "status": status,
        "seq": seq,
        "latched": latched,
        "model": model_label(s, cloud),
        "ai": ai_status(s),
    })
}

/// Метка ИИ-обработки для капсулы (поле `ai` в "status"): `kind` -
/// local | cloud | off | missing, `name` - короткое имя локальной модели.
/// Только stat-проверки и кэш последней пробы Ollama - без сети на пути emit.
fn ai_status(s: &Settings) -> serde_json::Value {
    let local = |name: &str| {
        let name = short_ai_name(name);
        if name.is_empty() {
            ("missing", None)
        } else {
            ("local", Some(name))
        }
    };
    let (kind, name) = match s.ai_backend.trim() {
        "builtin" if crate::local_llm::configured(s) => local(&s.builtin_llm_model),
        "builtin" => ("missing", None),
        "ollama" if !crate::net::is_loopback_base_url(&s.ollama_url) => ("cloud", None),
        "ollama" if crate::ollama::known_missing(&s.ollama_url, &s.ollama_model) => {
            ("missing", None)
        }
        "ollama" => local(&s.ollama_model),
        "openai_compat" if crate::net::is_loopback_base_url(&s.rewrite_base_url) => {
            local(&s.rewrite_model)
        }
        "gemini" | "openai_compat" => ("cloud", None),
        _ => ("off", None),
    };
    serde_json::json!({ "kind": kind, "name": name })
}

/// Короткое имя для капсулы: `gemma4:e2b-it-qat` → `gemma4:e2b`,
/// `qwen2.5-3b-instruct` → `qwen2.5-3b`, `llama3:latest` → `llama3`.
fn short_ai_name(name: &str) -> String {
    let n = name.trim();
    let n = n.strip_suffix(":latest").unwrap_or(n);
    match n.split_once(':') {
        Some((family, tag)) => format!("{family}:{}", tag.split('-').next().unwrap_or(tag)),
        None => n
            .trim_end_matches("-instruct")
            .trim_end_matches("-it")
            .to_string(),
    }
}

/// Метка распознавателя для капсулы (поле `model` в "status"): что будет
/// распознавать диктовку при текущих настройках и установленных моделях.
/// Стоит на пути старта записи, поэтому только stat-проверки размеров, без SHA.
fn model_label(s: &Settings, cloud: bool) -> Option<&'static str> {
    if !cloud && crate::models::dir_model_ready(&s.local_asr_model) {
        return crate::models::selected_label(&s.local_asr_model, &s.language);
    }
    pick_model_label(
        cloud,
        local_route(s),
        crate::models::gigaam_available(),
        crate::parakeet::dir_ready(&paths::parakeet_dir()),
    )
}

fn pick_model_label(
    cloud: bool,
    route: LocalRoute,
    gigaam_ready: bool,
    parakeet_ready: bool,
) -> Option<&'static str> {
    match route {
        _ if cloud => Some("Облако"),
        LocalRoute::Parakeet => Some("Parakeet"),
        LocalRoute::GigaAm | LocalRoute::Auto if gigaam_ready => Some("GigaAM"),
        // Авто без GigaAM распознаёт один Parakeet - модель есть.
        LocalRoute::Auto if parakeet_ready => Some("Parakeet"),
        _ => None,
    }
}

pub fn live_partial_payload(
    text: &str,
    committed: &str,
    volatile: &str,
    seq: u64,
    lang: Option<&'static str>,
) -> serde_json::Value {
    serde_json::json!({
        "text": text,
        "committed": committed,
        "volatile": volatile,
        "seq": seq,
        "lang": lang,
        "processed": true,
    })
}

fn final_preview_payload(text: &str, seq: u64, lang: Option<&'static str>) -> serde_json::Value {
    serde_json::json!({
        "text": text,
        "committed": text,
        "volatile": "",
        "seq": seq,
        "lang": lang,
        "processed": true,
        "final": true,
    })
}

fn settled_partial_payload(
    text: &str,
    committed: &str,
    seq: u64,
    lang: Option<&'static str>,
) -> serde_json::Value {
    serde_json::json!({
        "text": text,
        "committed": committed,
        "volatile": "",
        "seq": seq,
        "lang": lang,
        "processed": true,
        "settled": true,
    })
}

pub fn emit_final_preview(
    app: &AppHandle,
    text: &str,
    seq: u64,
    lang: Option<&'static str>,
    fallback: Option<&str>,
) {
    let mut payload = final_preview_payload(text, seq, lang);
    if let Some(reason) = fallback {
        payload["fallback"] = reason.into();
    }
    let _ = app.emit("partial", payload);
}

// Never pass provider messages to the overlay. They can contain text or credentials.
fn rewrite_fallback_hint(reason: Option<&str>) -> &'static str {
    let message = reason.unwrap_or_default().to_lowercase();
    let has = |phrases: &[&str]| phrases.iter().any(|p| message.contains(p));
    if has(&["proxy", "прокси"]) {
        "Без ИИ · Проверьте адрес прокси"
    } else if has(&[
        "no provider serves",
        "no longer available",
        "no endpoints found",
        "invalid model",
        "api error 404",
    ]) {
        "Без ИИ · Выберите доступную модель"
    } else if has(&[
        "api error 401",
        "api error 403",
        "invalid api key",
        "не задан ключ",
    ]) {
        "Без ИИ · Проверьте ключ и доступ"
    } else if has(&["api error 402", "insufficient credits"]) {
        "Без ИИ · Проверьте баланс"
    } else if has(&["api error 429", "rate limit"]) {
        "Без ИИ · Лимит запросов"
    } else if has(&["не ответила за", "timeout", "timed out"]) {
        "Без ИИ · Время ожидания истекло"
    } else if has(&[
        "потеряла часть текста",
        "добавила содержание",
        "контекста",
        "лимиту токенов",
    ]) {
        "Без ИИ · Правка отклонена"
    } else {
        "Без ИИ · Модель не ответила"
    }
}

/// Настроенный бэкенд — и есть согласие ждать модель: она исправляет ослышки
/// распознавания по смыслу, а без неё в поле уходит то, что услышал ASR.
/// До 2.0.18 нейтральные окна и поля нейросети LLM не звали ради мгновенной
/// вставки — ровно там (терминал, Claude) пользователь и видел «вставляет не то».
/// Код и дословный режим модель не трогает никогда.
fn final_rewrite_eligible(s: &Settings, rewrite_tone: &str) -> bool {
    if s.verbatim || configured_rewrite_backend(s).is_none() {
        return false;
    }
    !matches!(rewrite_tone, "verbatim" | "code")
}

#[cfg(test)]
mod overlay_event_tests {
    use super::*;

    #[test]
    fn rewrite_failure_explains_the_local_result_without_echoing_private_data() {
        for (failure, hint) in [
            ("curl: (5) Unsupported proxy syntax", "прокси"),
            (
                "Rewrite API error: no provider serves this model anymore",
                "модель",
            ),
            ("Rewrite API error 401: sensitive", "ключ"),
            ("Rewrite API error 402: sensitive", "баланс"),
            ("Rewrite API error 429: sensitive", "Лимит"),
            ("Модель не ответила за 20 с", "ожидания"),
            ("модель добавила содержание", "отклонена"),
            ("sensitive", "не ответила"),
        ] {
            let result = rewrite_fallback_hint(Some(failure));
            assert!(result.contains(hint));
            assert!(!result.contains("sensitive"));
        }
    }

    #[test]
    fn live_partial_payload_is_marked_processed() {
        let payload = live_partial_payload("Привет мир", "Привет", "мир", 7, None);

        assert_eq!(payload["text"], "Привет мир");
        assert_eq!(payload["committed"], "Привет");
        assert_eq!(payload["volatile"], "мир");
        assert_eq!(payload["seq"], 7);
        assert_eq!(payload["processed"], true);
        assert!(payload.get("final").is_none());
    }

    #[test]
    fn final_preview_payload_is_marked_and_committed() {
        let payload = final_preview_payload("Исправленный текст.", 42, Some("ru"));

        assert_eq!(payload["text"], "Исправленный текст.");
        assert_eq!(payload["committed"], "Исправленный текст.");
        assert_eq!(payload["volatile"], "");
        assert_eq!(payload["seq"], 42);
        assert_eq!(payload["lang"], "ru");
        assert_eq!(payload["processed"], true);
        assert_eq!(payload["final"], true);
    }

    #[test]
    fn settled_partial_payload_marks_silence_preview() {
        let payload = settled_partial_payload("Готовый текст.", "Готовый текст.", 43, Some("ru"));

        assert_eq!(payload["text"], "Готовый текст.");
        assert_eq!(payload["volatile"], "");
        assert_eq!(payload["seq"], 43);
        assert_eq!(payload["processed"], true);
        assert_eq!(payload["settled"], true);
        assert!(payload.get("final").is_none());
    }
}

/// Распознанный итог, который нельзя вставить (окно не подтвердилось), не
/// теряем: он остаётся в буфере обмена для ручной вставки (D-024).
fn keep_final_in_clipboard(ctx: &EngineCtx, text: &str, msg: &str) {
    if let Err(error) = inject::set_clipboard_text(text) {
        dbg_log(&format!(
            "финал: не удалось сохранить текст в clipboard: {error:#}"
        ));
    } else {
        emit_error(&ctx.app, msg);
    }
}

fn emit_error(app: &AppHandle, msg: &str) {
    let _ = app.emit("error", serde_json::json!({ "message": msg }));
}

/// Сообщить фронту, какой STT-движок отработал финал и работали ли офлайн.
/// engine — "openai_compat" | "deepgram" | "local"; offline=true только для
/// локального whisper (нет сети). Пилюля показывает индикатор облако/офлайн.
fn emit_stt_mode(app: &AppHandle, engine: &str, offline: bool) {
    let _ = app.emit(
        "stt_mode",
        serde_json::json!({ "engine": engine, "offline": offline }),
    );
}

/// Специальное предупреждение «модель не выбрана/не установлена» — фронт показывает
/// баннер с кнопкой перехода на вкладку «Модель», overlay дублирует кратко.
fn emit_no_model(app: &AppHandle) {
    let _ = app.emit(
        "no_model",
        serde_json::json!({ "message": "Скачайте модель в разделе «Модели распознавания»" }),
    );
}

/// Локальный ASR с роутингом по языку: ru → GigaAM, en → Parakeet, остальное -
/// auto: GigaAM, а английскую фразу берёт Parakeet (D-048, D-065). Общий VAD-гейт
/// тишины. Возвращает (текст, язык для бейджа overlay).
fn local_asr(
    ctx: &EngineCtx,
    s: &Settings,
    samples_16k: &[f32],
) -> anyhow::Result<(String, Option<&'static str>)> {
    let route = local_route(s);
    // Гейт тишины: нет речи → пустой raw → общий norecog-путь. RNNT/TDT не
    // галлюцинируют на тишине, поэтому отдельного пословного гейта не нужно.
    let t_vad = Instant::now();
    let speech = match ctx.vad_final.lock().as_mut() {
        Some(v) => v.has_speech(samples_16k, 0.5).unwrap_or(true),
        None => true,
    };
    let vad_ms = t_vad.elapsed().as_millis() as u64;
    if !speech {
        dbg_log(&format!(
            "[lat] vad={vad_ms}мс: речи нет — отклонено без ASR"
        ));
        return Ok((String::new(), None));
    }
    let parakeet_ready = crate::parakeet::dir_ready(&paths::parakeet_dir());
    if !s.local_asr_model.is_empty() {
        let result = with_selected(ctx, s, |m| {
            local_transcribe_long(&ctx.vad_final, samples_16k, &mut |seg| {
                let text = m.transcribe(seg)?;
                Ok(m.check_short_phrase(seg, text, |samples| {
                    ensure_gigaam(ctx, s).ok()?;
                    ctx.gigaam.lock().as_mut()?.transcribe(samples).ok()
                }))
            })
        });
        match result {
            Ok(text) if !text.trim().is_empty() => {
                emit_stt_mode(&ctx.app, &s.local_asr_model, false);
                let lang = detect_lang_label(&text);
                return Ok((postprocess::dedup_repeated_ngrams(&text), lang));
            }
            Err(e) if no_fast_model(s) => return Err(e),
            Ok(_) if no_fast_model(s) => return Ok((String::new(), None)),
            other => {
                if let Err(e) = other {
                    log::warn!("Ошибка {}: {e:#}", s.local_asr_model);
                }
                let _ = ctx.app.emit("asr:fallback", serde_json::json!({
                    "message": "Выбранная модель не распознала фразу. Использую резервную модель."
                }));
            }
        }
    }
    let gigaam_text = if route == LocalRoute::Parakeet {
        None
    } else {
        match ensure_gigaam(ctx, s) {
            Ok(()) => {
                let mut guard = ctx.gigaam.lock();
                let g = guard
                    .as_mut()
                    .ok_or_else(|| anyhow::Error::new(ModelMissing))?;
                match local_transcribe_long(&ctx.vad_final, samples_16k, &mut |seg| {
                    g.transcribe(seg)
                }) {
                    Ok(t) => {
                        let st = g.last_stats;
                        dbg_log(&format!(
                            "[lat] vad={vad_ms}мс gigaam: audio={}мс frontend={}мс encoder={}мс decoder={}мс asr={}мс",
                            st.audio_ms, st.frontend_ms, st.encoder_ms, st.decoder_ms, st.total_ms
                        ));
                        Some(t)
                    }
                    // Раньше запасным был Whisper; без него ошибка теряла диктовку.
                    Err(e) if route == LocalRoute::Auto && parakeet_ready => {
                        log::warn!("auto: ошибка GigaAM ({e:#}); распознаёт Parakeet");
                        None
                    }
                    Err(e) => return Err(e),
                }
            }
            // В auto без GigaAM распознаёт один Parakeet.
            Err(e) if route == LocalRoute::Auto && parakeet_ready => {
                log::warn!("auto: GigaAM недоступен ({e}); распознаёт Parakeet");
                None
            }
            Err(e) => return Err(e),
        }
    };
    if let Some(t) = gigaam_text {
        if route == LocalRoute::Auto && parakeet_ready && auto_needs_parakeet(&t, samples_16k.len())
        {
            if let Some(pt) = auto_parakeet_final(ctx, s, samples_16k, &t) {
                emit_stt_mode(&ctx.app, "parakeet", false);
                return Ok((postprocess::dedup_repeated_ngrams(&pt), Some("en")));
            }
        }
        emit_stt_mode(&ctx.app, "gigaam", false);
        let lang = if route == LocalRoute::GigaAm || gigaam_auto_final_trusted(&t) {
            Some("ru")
        } else {
            detect_lang_label(&t)
        };
        // RNNT почти не повторяется, но dedup дешёвый — единая защита всех движков.
        return Ok((postprocess::dedup_repeated_ngrams(&t), lang));
    }
    ensure_parakeet(ctx, s)?;
    let mut guard = ctx.parakeet.lock();
    let p = guard
        .as_mut()
        .ok_or_else(|| anyhow::Error::new(ModelMissing))?;
    let t = local_transcribe_long(&ctx.vad_final, samples_16k, &mut |seg| p.transcribe(seg))?;
    let st = p.last_stats;
    dbg_log(&format!(
        "[lat] vad={vad_ms}мс parakeet: audio={}мс frontend={}мс encoder={}мс decoder={}мс asr={}мс",
        st.audio_ms, st.frontend_ms, st.encoder_ms, st.decoder_ms, st.total_ms
    ));
    emit_stt_mode(&ctx.app, "parakeet", false);
    let lang = detect_lang_label(&t);
    Ok((postprocess::dedup_repeated_ngrams(&t), lang))
}

/// Нужна ли в auto проверка Parakeet: GigaAM отдал не русский текст. Пустой
/// GigaAM - скорее шум: Parakeet на нём выдумывает «Yeah.». Похожий на русский
/// текст Parakeet не перепроверяет: на 2249 своих русских записях он «слышал»
/// английский в 83 (короткие фразы: «Слушай, я тебя люблю.» → «Show you»), D-065.
fn auto_needs_parakeet(gigaam_text: &str, speech_samples: usize) -> bool {
    if gigaam_text.trim().is_empty() {
        // Пустой GigaAM на длинной речи - не шум: так он молчит на английском,
        // и фраза терялась целиком («приходится повторять», D-067).
        return speech_samples >= AUTO_EMPTY_PARAKEET_MIN_SAMPLES;
    }
    !gigaam_auto_final_trusted(gigaam_text)
}

/// 1,5 с речи по VAD: «Yeah.» Parakeet выдумывает на коротком шуме, не на фразе.
const AUTO_EMPTY_PARAKEET_MIN_SAMPLES: usize = 24_000;

/// Auto берёт Parakeet: GigaAM «не русский», а Parakeet отдал латиницу. На
/// пустом GigaAM - только фразу хотя бы из двух слов.
fn auto_takes_parakeet(gigaam_text: &str, parakeet_text: &str, speech_samples: usize) -> bool {
    auto_needs_parakeet(gigaam_text, speech_samples)
        && parakeet_auto_final_trusted(parakeet_text)
        && (!gigaam_text.trim().is_empty() || word_count(parakeet_text) >= 2)
}

/// Auto-финал: Parakeet, если он распознал английский. None - остаётся GigaAM.
fn auto_parakeet_final(
    ctx: &EngineCtx,
    s: &Settings,
    samples_16k: &[f32],
    gigaam_text: &str,
) -> Option<String> {
    if let Err(e) = ensure_parakeet(ctx, s) {
        log::warn!("auto: parakeet недоступен ({e})");
        return None;
    }
    let mut guard = ctx.parakeet.lock();
    let p = guard.as_mut()?;
    match local_transcribe_long(&ctx.vad_final, samples_16k, &mut |seg| p.transcribe(seg)) {
        Ok(t) if auto_takes_parakeet(gigaam_text, &t, samples_16k.len()) => {
            dbg_log("auto: взят английский Parakeet");
            Some(t)
        }
        Ok(_) => None,
        Err(e) => {
            log::warn!("auto: parakeet ошибка: {e:#}");
            None
        }
    }
}

/// Финал локального резидентного движка с разметкой: VAD делит запись на фразы
/// (тишина >=600 мс), фразы длиннее 25 c дорезаются по ближайшей тишине (лимит
/// pos_emb GigaAM; Parakeet такие куски тоже переваривает). Длинная пауза между
/// фразами -> абзац ("\n\n"). Похожие соседние фразы сохраняются: только
/// явный голосовой маркер исправления может удалить сказанное. `transcribe` —
/// замыкание конкретного движка (так auto-маршрут решает судьбу каждого сегмента сам).
/// pub(crate): используется финалом и headless-селфтестами (lib.rs).
pub(crate) fn local_transcribe_long<F>(
    vad: &Arc<Mutex<Option<crate::vad::SileroVad>>>,
    samples: &[f32],
    transcribe: &mut F,
) -> anyhow::Result<String>
where
    F: FnMut(&[f32]) -> anyhow::Result<String>,
{
    const MAX_SEG: usize = LOCAL_ASR_MAX_SEG_SAMPLES;
    const PAD: usize = 4800; // 300 мс запас вокруг речи

    let chunk = crate::vad::CHUNK;
    // Карта речи по 512-чанкам.
    let mut speech: Vec<bool> = Vec::with_capacity(samples.len() / chunk + 1);
    {
        let mut vg = vad.lock();
        if let Some(v) = vg.as_mut() {
            v.reset();
            for c in samples.chunks(chunk) {
                speech.push(v.process_chunk(c).unwrap_or(1.0) >= 0.35);
            }
            v.reset();
        }
    }
    if speech.is_empty() || !speech.iter().any(|&x| x) {
        // VAD недоступен/речи не нашёл — поведение как раньше: одним куском
        // (короткое) либо жёсткими срезами по 25 c.
        if samples.len() <= MAX_SEG {
            return transcribe(samples);
        }
        let mut parts = Vec::new();
        let mut start = 0usize;
        while start < samples.len() {
            let cut = (start + MAX_SEG).min(samples.len());
            let t = transcribe(&samples[start..cut])?;
            if t.trim().is_empty() {
                log::warn!(
                    "локальный ASR вернул пустой текст для среза {}..{} ({} мс) — фрагмент потерян",
                    start,
                    cut,
                    (cut - start) * 1000 / 16000
                );
            } else {
                parts.push(t.trim().to_string());
            }
            start = cut;
        }
        return Ok(parts.join(" "));
    }

    // Фразы: речевые промежутки, разделённые тишиной >= SIL_SPLIT.
    struct Unit {
        start: usize,
        end: usize,
        gap_before: usize,
    }
    let n = speech.len();
    let mut units: Vec<Unit> = Vec::new();
    let mut prev_end_chunk: Option<usize> = None;
    let mut i = 0usize;
    while i < n {
        if !speech[i] {
            i += 1;
            continue;
        }
        let s0 = i;
        let mut last_voiced = i;
        let mut j = i + 1;
        while j < n {
            if speech[j] {
                last_voiced = j;
                j += 1;
                continue;
            }
            let mut k = j;
            while k < n && !speech[k] {
                k += 1;
            }
            if local_asr_gap_starts_segment((k - j) * chunk) {
                break;
            }
            j = k;
        }
        let gap_before = prev_end_chunk
            .map(|pe| s0.saturating_sub(pe) * chunk)
            .unwrap_or(0);
        units.push(Unit {
            start: s0 * chunk,
            end: ((last_voiced + 1) * chunk).min(samples.len()),
            gap_before,
        });
        prev_end_chunk = Some(last_voiced + 1);
        i = j.max(last_voiced + 1);
    }

    // Транскрипция фраз: запас PAD по краям; >25 c — жёсткая дорезка по тишине.
    let mut segs: Vec<(bool, String)> = Vec::new();
    for (unit_idx, u) in units.iter().enumerate() {
        let s0 = u.start.saturating_sub(PAD);
        let e0 = (u.end + PAD).min(samples.len());
        let mut texts: Vec<String> = Vec::new();
        let mut start = s0;
        while start < e0 {
            let end_limit = (start + MAX_SEG).min(e0);
            let mut cut = end_limit;
            if end_limit < e0 {
                let from_chunk = start / chunk + 1;
                let to_chunk = (end_limit / chunk).min(speech.len());
                for c in (from_chunk..to_chunk).rev() {
                    if !speech.get(c).copied().unwrap_or(true) {
                        cut = c * chunk;
                        break;
                    }
                }
            }
            let t = transcribe(&samples[start..cut])?;
            if !t.trim().is_empty() {
                texts.push(t.trim().to_string());
            }
            start = cut;
        }
        let t = texts.join(" ");
        if t.is_empty() {
            // Молчаливый пропуск сегмента — это ровно «половина фразы не
            // доехала». Логируем индекс и длительность, чтобы было что искать.
            log::warn!(
                "локальный ASR: сегмент #{unit_idx} пуст, потеряно {} мс речи",
                (e0.saturating_sub(s0)) * 1000 / 16000
            );
            continue;
        }
        let para = compacted_gap_starts_paragraph(!segs.is_empty(), u.gap_before);
        push_dictation_segment(&mut segs, para, t);
    }
    Ok(render_segments_for_postprocess(&segs))
}

fn gap_starts_paragraph(has_previous_segment: bool, gap_samples: usize) -> bool {
    has_previous_segment && gap_samples >= PARAGRAPH_GAP_SAMPLES
}

// The first VAD pass represents a paragraph as exactly eight seconds,
// including the preserved consonants on both edges. A second VAD pass can
// classify those edges as speech. Ordinary joins are only 200 ms long.
fn compacted_gap_starts_paragraph(has_previous_segment: bool, gap_samples: usize) -> bool {
    gap_starts_paragraph(
        has_previous_segment,
        gap_samples.saturating_add(FINAL_ASR_JOIN_LEAD + FINAL_ASR_JOIN_TAIL),
    )
}

/// Хвост после конца речи, чтобы не срезать затухание последнего слова.
const SEG_TAIL_SAMPLES: usize = 300 * 16;
/// Короткая пауза, по которой можно резать фразу. Провал VAD в один-два чанка —
/// это чаще смычка внутри слова, чем промежуток между словами: рез по такой
/// «паузе» портит слово ровно так же, как рез по счётчику (замерено на dataset).
const SEG_GAP_MIN_SAMPLES: usize = 160 * 16;
/// Насколько сегмент должен быть заполнен, чтобы рез по микропаузе засчитался.
/// Микропауза, найденная сильно раньше лимита, оставляет короткий сегмент, а
/// короткий сегмент ASR распознаёт хуже длинного — выгоднее дождаться следующей.
const SEG_MIN_FILL_NUM: usize = 3;
const SEG_MIN_FILL_DEN: usize = 4;
/// Пауза, закрывающая сегмент живого превью. Каждый сегмент GigaAM распознаёт
/// без контекста соседей, поэтому ложные резы на коротких паузах дают ошибки на
/// стыках. Порог выше 1200 мс на dataset уже ничего не меняет (D-035).
const SEG_SILENCE_SAMPLES: usize = 1200 * 16;
/// Лимит куска финального локального ASR (`local_transcribe_long`).
const LOCAL_ASR_MAX_SEG_SAMPLES: usize = 25 * 16000;
/// Лимит сегмента живого превью GigaAM = лимит финала: финал сжимает паузы и
/// режет речь кусками по 25 с, и плашка с тем же лимитом режет примерно там же —
/// у стыка тот же контекст, что у финала. Против настоящего финала на длинных
/// записях: 15 с — 5,0% расхождения, 25 с — 2,1%. Перекрытие соседних кусков
/// со склейкой по совпавшим словам проверено и хуже (6,6%, дубли на стыке).
const PREVIEW_MAX_SEG_SAMPLES: usize = LOCAL_ASR_MAX_SEG_SAMPLES;
/// Лимит временного куска плашки внутри длинного активного сегмента (D-045).
/// Проход ASR растёт линейно с окном: на 25 с полная GigaAM считает ~1 с, и
/// текст отставал от речи на 2-3 с. Кусок до 8 с держит проход коротким.
const PREVIEW_SUB_SAMPLES: usize = 8 * 16000;
/// Минимальная пауза между проходами превью: поток не забирает ядро целиком.
const PREVIEW_MIN_SLEEP_MS: u64 = 60;

/// Сон перед следующим тиком превью. Длинная фраза - реже (420 мс), и время
/// прошлого прохода ASR вычитается: период = max(каденс, проход), а не их сумма,
/// иначе каждая новая порция слов ждала сон плюс два прохода.
fn preview_sleep_ms(tick_ms: u64, active_samples: usize, last_asr_ms: u64) -> u64 {
    let cadence = if tick_ms < 400 && active_samples >= 4 * 16000 {
        420
    } else {
        tick_ms
    };
    cadence
        .saturating_sub(last_asr_ms)
        .max(PREVIEW_MIN_SLEEP_MS)
}

/// Где закрыть временный кусок плашки - по микропаузе, как и сегмент
/// ([`segment_cut_bound`] с лимитом [`PREVIEW_SUB_SAMPLES`]). Паузу ≥1200 мс
/// сюда не передаём: её обрабатывает настоящий рез сегмента раньше.
/// Конец окна живого прохода: звук после последней речи VAD финал вырезает
/// (`compact_speech_for_final_asr`), поэтому и плашка его не распознаёт - иначе
/// тихий фоновый голос в паузе показывался, а в поле не попадал.
fn preview_window_end(sub_start: usize, now: usize, last_speech_end: usize) -> usize {
    (last_speech_end + SEG_TAIL_SAMPLES).clamp(sub_start, now)
}

fn preview_window_start(previous_cut: usize, speech_onset: usize) -> usize {
    previous_cut.max(speech_onset.saturating_sub(FINAL_ASR_PAD_SAMPLES))
}

fn preview_sub_cut(
    sub_start: usize,
    now: usize,
    last_speech_end: usize,
    last_gap_cut: Option<usize>,
) -> Option<usize> {
    segment_cut_bound(
        sub_start,
        now,
        0,
        last_speech_end,
        last_gap_cut,
        PREVIEW_SUB_SAMPLES,
    )
    .map(|b| b.clamp(sub_start, now))
}

/// Дешёвый замер задержки живого превью за диктовку: одна строка в debug.log.
#[derive(Default)]
struct PreviewLatency {
    passes: u32,
    window_max: usize,
    asr_sum: u64,
    asr_max: u64,
    lag_sum: u64,
    lag_max: u64,
}

impl PreviewLatency {
    /// Учесть проход: `t_asr` - начало ASR, `prev_snap` - снимок прошлого
    /// показа (самый старый звук, которого ещё нет в плашке). Вернёт asr, мс.
    fn pass(&mut self, window: usize, t_asr: Instant, prev_snap: Instant) -> u64 {
        let asr = t_asr.elapsed().as_millis() as u64;
        let lag = prev_snap.elapsed().as_millis() as u64;
        self.passes += 1;
        self.window_max = self.window_max.max(window);
        self.asr_sum += asr;
        self.asr_max = self.asr_max.max(asr);
        self.lag_sum += lag;
        self.lag_max = self.lag_max.max(lag);
        asr
    }

    fn log(&self, engine: &str) {
        if self.passes == 0 {
            return;
        }
        let n = u64::from(self.passes);
        dbg_log(&format!(
            "[lat] preview: engine={} passes={} window_max={}мс asr_avg={}мс asr_max={}мс lag_avg={}мс lag_max={}мс",
            engine.rsplit("::").next().unwrap_or(engine),
            self.passes,
            self.window_max / 16,
            self.asr_sum / n,
            self.asr_max,
            self.lag_sum / n,
            self.lag_max,
        ));
    }
}

/// Насколько сегменту позволено перерасти лимит, пока ждём микропаузу.
const SEG_CAP_OVERRUN_SAMPLES: usize = 4000 * 16;

/// Куда резать активный сегмент живого превью — или `None`, если резать рано.
///
/// Сегмент закрывается по паузе (тогда рез приходится на границу слов) либо по
/// лимиту длины. Рез ровно по счётчику попадал в середину слова: половинка
/// уходила в committed навсегда — сегмент больше не перераспознаётся, — вторая
/// половина портила начало следующего сегмента, а финал декодирует запись
/// целиком и вставлял слово верно. Отсюда «плашка показывает не то, что
/// вставилось» на фразах длиннее лимита без пауз.
///
/// Финал в такой ситуации уже отходит назад до ближайшей тишины (см. дорезку
/// длинных unit-ов в `local_asr_segmented`); превью теперь делает то же —
/// переросший сегмент ждёт микропаузу. Потолок overrun держит стоимость тика
/// ограниченной, когда пауз нет вообще.
fn segment_cut_bound(
    seg_start: usize,
    seg_end: usize,
    silence: usize,
    last_speech_end: usize,
    last_gap_cut: Option<usize>,
    max_seg_samples: usize,
) -> Option<usize> {
    if silence >= SEG_SILENCE_SAMPLES {
        return Some(last_speech_end + SEG_TAIL_SAMPLES);
    }
    let seg_len = seg_end.saturating_sub(seg_start);
    if seg_len < max_seg_samples {
        return None;
    }
    if let Some(cut) = last_gap_cut {
        let fill = max_seg_samples * SEG_MIN_FILL_NUM / SEG_MIN_FILL_DEN;
        if cut.saturating_sub(seg_start) >= fill {
            return Some(cut);
        }
    }
    (seg_len >= max_seg_samples + SEG_CAP_OVERRUN_SAMPLES)
        .then_some(last_speech_end + SEG_TAIL_SAMPLES)
}

#[cfg(test)]
mod seg_tests {
    use super::*;

    const MAX_SEG: usize = 8 * 16000;

    #[test]
    fn provisional_word_replacement_needs_more_evidence_than_growth() {
        let mut draft = DraftAgreement::default();
        for (hypothesis, expected) in [
            ("Себе", None),
            ("Сегодня", None),
            ("Сегодня", Some("Сегодня")),
            ("Всего дня хорошего.", None),
            ("Всего дня хорошего.", None),
            ("Сегодня хорошая погода.", None),
            ("Сегодня хорошая погода.", Some("Сегодня хорошая погода.")),
            ("Сегодня плохая погода", None),
            ("Сегодня плохая погода", None),
            ("Сегодня плохая погода!", Some("Сегодня плохая погода!")),
        ] {
            assert_eq!(draft.observe(hypothesis).as_deref(), expected);
        }
    }

    #[test]
    fn partial_agreement_preserves_spacing_and_allows_english_and_numbers() {
        let mut draft = DraftAgreement::default();
        assert_eq!(draft.observe("Test  42.").as_deref(), None);
        assert_eq!(
            draft.observe("test  42, готово").as_deref(),
            Some("test  42,")
        );
        assert_eq!(draft.observe("").as_deref(), None);
        assert_eq!(draft.observe("test 42, готово").as_deref(), None);
    }

    #[test]
    fn auto_preview_uses_the_installed_engine_even_for_single_words() {
        assert_eq!(auto_preview_route(false, true), Some(LocalRoute::Parakeet));
        assert_eq!(auto_preview_route(true, false), Some(LocalRoute::GigaAm));
        assert_eq!(auto_preview_route(true, true), Some(LocalRoute::Auto));
        assert_eq!(auto_preview_route(false, false), None);
        // Keep the rejection of short noise when GigaAM actually ran.
        assert!(!auto_needs_parakeet("", 16000));
    }

    #[test]
    fn cold_preview_is_retried_instead_of_committing_an_empty_segment() {
        let en = Arc::new(Mutex::new(None));
        let mut model = AutoLangStt {
            ru: Arc::new(Mutex::new(None)),
            en: en.clone(),
        };
        assert!(model.transcribe(&[0.0; 512]).is_err());
        let _busy = en.lock();
        assert!(model.transcribe(&[0.0; 512]).is_err());
    }

    #[test]
    fn busy_russian_preview_is_retried_instead_of_committing_an_empty_segment() {
        let ru = Arc::new(Mutex::new(None));
        let mut model = AutoLangStt {
            ru: ru.clone(),
            en: Arc::new(Mutex::new(None)),
        };
        let _busy = ru.lock();
        assert!(model.transcribe(&[0.0; 512]).is_err());
    }

    #[test]
    fn cloud_prefix_revision_keeps_inserted_words_and_drops_stale_guesses() {
        let mut history = PrefixStabilizer::new(4, 2);
        history.push("нужно менять");
        assert_eq!(history.push("нужно менять файл").0, "нужно менять");
        for text in ["нужно не менять файл", "нужно не менять файл сегодня", "да"]
        {
            let (stable, tail) = history.push(text);
            assert_eq!(join_partial(&stable, &tail), text);
        }
    }

    #[test]
    fn preview_retroactive_cut_keeps_both_sides_in_one_tick() {
        struct Recognizer(Vec<usize>);
        impl LocalStt for Recognizer {
            fn transcribe(&mut self, audio: &[f32]) -> anyhow::Result<String> {
                self.0.push(audio.len());
                Ok(if audio[0] > 0.0 {
                    "проверить"
                } else {
                    "последнее слово"
                }
                .into())
            }
        }
        let mut model = Recognizer(Vec::new());
        let mut audio = vec![0.1; 8 * 16000];
        let cut = 6 * 16000;
        audio[cut..].fill(-0.1);
        let (left, right) = preview_cut_text(&mut model, &audio, 0, cut, audio.len()).unwrap();
        assert_eq!(join_partial(&left, &right), "проверить последнее слово");
        assert_eq!(model.0, [cut, audio.len() - cut]);
        let (_, silent) = preview_cut_text(&mut model, &audio, 0, cut, cut - 1600).unwrap();
        assert!(silent.is_empty());
        assert_eq!(model.0.len(), 3);
    }

    #[test]
    fn preview_boosts_quiet_speech_without_touching_source_or_amplifying_silence() {
        let audio = vec![0.003; 16000];
        let boosted = preview_audio(&audio);
        assert!(boosted[0] > 0.03);
        assert_eq!(audio[0], 0.003);
        assert_eq!(preview_audio(&[0.0; 512]), [0.0; 512]);
    }

    // Compare the exact frame that used to roll back to the last pause.
    // The full-window decode is a consistency reference, not a human transcript.
    #[test]
    #[ignore = "requires local fp32 GigaAM, Silero VAD and private recordings"]
    fn preview_cut_replay() {
        let data = std::path::PathBuf::from(std::env::var("VOXFLOW_TEST_DATA_DIR").unwrap());
        let mut g = crate::gigaam::GigaAm::load_files(
            &data.join("models").join(crate::gigaam::GIGAAM_FP32_DIR),
            4,
            &crate::gigaam::FP32_FILES,
        )
        .unwrap();
        let mut vad = crate::vad::SileroVad::load(&paths::vad_model_path(None)).unwrap();
        let mut files: Vec<_> = std::fs::read_dir(data.join("dataset"))
            .unwrap()
            .flatten()
            .map(|item| item.path())
            .filter(|file| file.extension().is_some_and(|ext| ext == "wav"))
            .collect();
        files.sort();
        let mut count = 0;
        let mut recovered = 0;
        let (mut before, mut after) = (0., 0.);
        for file in files.iter().rev() {
            let samples = read_wav_16k(file);
            let Some(window) = samples.get(..PREVIEW_SUB_SAMPLES) else {
                continue;
            };
            let speech = speech_track(&mut vad, window);
            let mut last = 0;
            let mut gap = None;
            for (i, voiced) in speech.iter().enumerate() {
                let pos = (i + 1) * crate::vad::CHUNK;
                if *voiced {
                    last = pos;
                } else if last > 0 && pos - last >= SEG_GAP_MIN_SAMPLES {
                    gap = Some((pos + last) / 2);
                }
            }
            let Some(cut) = preview_sub_cut(0, window.len(), last, gap) else {
                continue;
            };
            if last <= cut + 1600 {
                continue;
            }
            let reference = g.transcribe(&preview_audio(window)).unwrap();
            let old = g.transcribe(&window[..cut]).unwrap();
            let (left, right) = preview_cut_text(&mut g, window, 0, cut, last).unwrap();
            let Some(original) = crate::wer(&reference, &old) else {
                continue;
            };
            before += original;
            after += crate::wer(&reference, &join_partial(&left, &right)).unwrap();
            recovered += usize::from(!right.is_empty());
            count += 1;
            if count == 50 {
                break;
            }
        }
        assert!(count > 0);
        println!(
            "cut windows={count} nonempty tails={recovered} word disagreement {:.3} -> {:.3}",
            before / count as f64,
            after / count as f64
        );
        assert!(after < before);
    }

    #[test]
    fn long_silence_does_not_consume_the_next_preview_window() {
        let start = 2 * 16000;
        let onset = 42 * 16000;
        let window = preview_window_start(start, onset);
        assert_eq!(window, onset - FINAL_ASR_PAD_SAMPLES);
        assert_eq!(preview_window_start(0, 512), 0);
        assert_eq!(preview_window_start(start, start + 512), start);
        assert_eq!(
            preview_sub_cut(window, onset + 16000, onset + 16000, None),
            None
        );
        assert!(gap_starts_paragraph(true, onset - start));
    }

    #[test]
    fn preview_sleep_subtracts_the_last_asr_pass() {
        // Короткая фраза - обычный тик, длинная - реже.
        assert_eq!(preview_sleep_ms(220, 16000, 0), 220);
        assert_eq!(preview_sleep_ms(220, 5 * 16000, 0), 420);
        // Проход уже съел часть каденса - спим только остаток.
        assert_eq!(preview_sleep_ms(220, 5 * 16000, 300), 120);
        // Проход дольше каденса - сразу следующий тик, но не впритык.
        assert_eq!(preview_sleep_ms(220, 5 * 16000, 900), PREVIEW_MIN_SLEEP_MS);
        // Parakeet с медленным тиком не ускоряется до 420.
        assert_eq!(preview_sleep_ms(500, 5 * 16000, 100), 400);
    }

    #[test]
    fn preview_sub_window_stays_short_and_cuts_at_micro_pauses() {
        let s = 16000;
        // Кусок короче лимита - распознаём хвост целиком.
        assert_eq!(preview_sub_cut(0, 5 * s, 5 * s, Some(3 * s)), None);
        // Лимит достигнут, микропауза в последней четверти - режем по ней.
        assert_eq!(
            preview_sub_cut(0, PREVIEW_SUB_SAMPLES, PREVIEW_SUB_SAMPLES, Some(7 * s)),
            Some(7 * s)
        );
        // Микропауза уже использована прошлым куском - не режем повторно.
        assert_eq!(
            preview_sub_cut(
                7 * s,
                7 * s + PREVIEW_SUB_SAMPLES,
                7 * s + PREVIEW_SUB_SAMPLES,
                Some(7 * s)
            ),
            None
        );
        // Без микропаузы окно всё равно ограничено, рез не дальше «сейчас».
        let now = PREVIEW_SUB_SAMPLES + SEG_CAP_OVERRUN_SAMPLES;
        let cut = preview_sub_cut(0, now, now, None).expect("окно ограничено");
        assert!(cut <= now);
    }

    #[test]
    fn overlong_segment_is_cut_at_a_micro_pause_never_mid_word() {
        // Пауза закрывает сегмент независимо от длины — рез по концу речи.
        assert_eq!(
            segment_cut_bound(0, 16000, SEG_SILENCE_SAMPLES, 12000, None, MAX_SEG),
            Some(12000 + SEG_TAIL_SAMPLES)
        );
        // Короткий сегмент без паузы не режем.
        assert_eq!(segment_cut_bound(0, 16000, 320, 15000, None, MAX_SEG), None);
        // Лимит достигнут, микропауза рядом с ним — режем ПО НЕЙ, не по счётчику.
        assert_eq!(
            segment_cut_bound(0, MAX_SEG, 320, MAX_SEG, Some(7 * 16000), MAX_SEG),
            Some(7 * 16000)
        );
        // Та же микропауза, но сегмент начался позже: рез оставил бы огрызок в
        // одну секунду — ждём следующую паузу, короткий кусок ASR читает хуже.
        assert_eq!(
            segment_cut_bound(
                6 * 16000,
                14 * 16000,
                320,
                MAX_SEG,
                Some(7 * 16000),
                MAX_SEG
            ),
            None
        );
        // Лимит достигнут, паузы ещё не было — ждём, а не пилим слово пополам.
        assert_eq!(
            segment_cut_bound(0, MAX_SEG + 16000, 320, MAX_SEG, None, MAX_SEG),
            None
        );
        // Речь без единой паузы: потолок overrun держит стоимость тика конечной.
        assert_eq!(
            segment_cut_bound(
                0,
                MAX_SEG + SEG_CAP_OVERRUN_SAMPLES,
                320,
                190_000,
                None,
                MAX_SEG
            ),
            Some(190_000 + SEG_TAIL_SAMPLES)
        );
    }

    /// Пословная VAD-разметка записи — то же, что стриминговый VAD петли.
    fn speech_track(vad: &mut crate::vad::SileroVad, samples: &[f32]) -> Vec<bool> {
        vad.reset();
        samples
            .as_chunks::<{ crate::vad::CHUNK }>()
            .0
            .iter()
            .map(|c| vad.process_chunk(c).unwrap_or(0.0) >= 0.35)
            .collect()
    }

    /// Сегментация живого превью по готовой VAD-разметке: тот же порядок, что в
    /// [`local_partial_loop`], но без тиков реального времени (рез проверяется на
    /// каждом чанке, а не раз в 220–420 мс — обоим правилам одинаково).
    /// `wait_for_gap = false` — правило до фикса: рез ровно по лимиту длины.
    fn preview_pill_text(
        g: &mut crate::gigaam::GigaAm,
        samples: &[f32],
        speech: &[bool],
        wait_for_gap: bool,
    ) -> String {
        const MAX_SEG: usize = PREVIEW_MAX_SEG_SAMPLES;
        let mut segs: Vec<String> = Vec::new();
        let mut seg_start = 0usize;
        let mut last_speech_end = 0usize;
        let mut seg_has_speech = false;
        let mut gap_start: Option<usize> = None;
        let mut last_gap_cut: Option<usize> = None;
        let mut decode = |g: &mut crate::gigaam::GigaAm, from: usize, to: usize| {
            let t = g.transcribe(&samples[from..to]).unwrap_or_default();
            if std::env::var_os("VOXFLOW_PREVIEW_CUTS").is_some() {
                println!(
                    "    [{}] {:.2}–{:.2}c {t:?}",
                    if wait_for_gap {
                        "новое"
                    } else {
                        "было "
                    },
                    from as f32 / 16000.0,
                    to as f32 / 16000.0
                );
            }
            if !t.trim().is_empty() {
                segs.push(t.trim().to_string());
            }
        };
        for (i, &voiced) in speech.iter().enumerate() {
            let pos = (i + 1) * crate::vad::CHUNK;
            if voiced {
                last_speech_end = pos;
                seg_has_speech = true;
                gap_start = None;
            } else if seg_has_speech {
                let from = *gap_start.get_or_insert(pos - crate::vad::CHUNK);
                if pos - from >= SEG_GAP_MIN_SAMPLES {
                    last_gap_cut = Some((from + pos) / 2);
                }
            }
            if !seg_has_speech {
                continue;
            }
            let silence = pos.saturating_sub(last_speech_end);
            let seg_len = pos.saturating_sub(seg_start);
            let cut = if wait_for_gap {
                segment_cut_bound(
                    seg_start,
                    pos,
                    silence,
                    last_speech_end,
                    last_gap_cut,
                    MAX_SEG,
                )
            } else {
                (silence >= SEG_SILENCE_SAMPLES || seg_len >= MAX_SEG)
                    .then_some(last_speech_end + SEG_TAIL_SAMPLES)
            };
            let Some(bound) = cut else { continue };
            let bound = bound.clamp(seg_start, samples.len());
            decode(g, seg_start, bound);
            seg_start = bound;
            seg_has_speech = last_speech_end > bound;
            gap_start = None;
            last_gap_cut = None;
        }
        // Активный сегмент показан в плашке серым хвостом.
        if seg_start < samples.len() {
            decode(g, seg_start, samples.len());
        }
        segs.join(" ")
    }

    fn read_wav_16k(path: &std::path::Path) -> Vec<f32> {
        let r = hound::WavReader::open(path).expect("открыть WAV");
        let spec = r.spec();
        let raw: Vec<f32> = match spec.sample_format {
            hound::SampleFormat::Float => {
                r.into_samples::<f32>().map(|x| x.unwrap_or(0.0)).collect()
            }
            hound::SampleFormat::Int => {
                let max = (1i64 << (spec.bits_per_sample - 1)) as f32;
                r.into_samples::<i32>()
                    .map(|x| x.unwrap_or(0) as f32 / max)
                    .collect()
            }
        };
        let chans = spec.channels as usize;
        let mono: Vec<f32> = if chans <= 1 {
            raw
        } else {
            raw.chunks(chans)
                .map(|f| f.iter().sum::<f32>() / f.len() as f32)
                .collect()
        };
        crate::audio::resample_to_16k(&mono, spec.sample_rate)
    }

    /// Плашка против вставки на РЕАЛЬНЫХ записях — то, чем проверялся рез
    /// переросшего сегмента. Каждая запись гоняется двумя правилами, считается
    /// пословное расхождение живого текста с финалом. Модели и датасет
    /// приватные, в CI их нет, поэтому #[ignore].
    ///
    /// `cargo test --lib preview_pill -- --ignored --nocapture`
    #[test]
    #[ignore = "requires local GigaAM models and the private dataset"]
    fn preview_pill_diverges_less_from_the_final_after_the_micro_pause_cut() {
        const FILES: usize = 150;
        let dir = crate::paths::gigaam_dir();
        assert!(
            crate::gigaam::dir_ready(&dir),
            "модели GigaAM не найдены в {dir:?}"
        );
        let threads = Settings::default().effective_threads() as usize;
        let mut g = crate::gigaam::GigaAm::load(&dir, threads).expect("gigaam");
        let vad_path = crate::paths::vad_model_path(None);
        let mut vad = crate::vad::SileroVad::load(&vad_path).expect("vad");
        let vad_final = Arc::new(Mutex::new(Some(
            crate::vad::SileroVad::load(&vad_path).expect("vad"),
        )));
        let _ = g.transcribe(&vec![0.0f32; 8000]);

        let mut wavs: Vec<std::path::PathBuf> = std::fs::read_dir(crate::paths::dataset_dir())
            .expect("dataset")
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("wav"))
            .collect();
        wavs.sort();
        let wavs = wavs.split_off(wavs.len().saturating_sub(FILES));

        let (mut old_sum, mut new_sum, mut counted) = (0.0_f64, 0.0_f64, 0usize);
        for wav in &wavs {
            let samples = read_wav_16k(wav);
            // Короче лимита сегмента — резать нечего, разницы не будет.
            if samples.len() < PREVIEW_MAX_SEG_SAMPLES + 16000 {
                continue;
            }
            // Эталон — то, что реально вставляется: компакт тишины + нарезка финала.
            let compact = compact_speech_for_final_asr(&vad_final, &samples);
            let final_text =
                local_transcribe_long(&vad_final, &compact, &mut |seg| g.transcribe(seg))
                    .unwrap_or_default()
                    .replace(SEMANTIC_PARAGRAPH_MARKER, " ");
            if final_text.trim().is_empty() {
                continue;
            }
            let speech = speech_track(&mut vad, &samples);
            let old = preview_pill_text(&mut g, &samples, &speech, false);
            let new = preview_pill_text(&mut g, &samples, &speech, true);
            let (Some(o), Some(n)) = (crate::wer(&final_text, &old), crate::wer(&final_text, &new))
            else {
                continue;
            };
            counted += 1;
            old_sum += o;
            new_sum += n;
            println!(
                "{:?} {:.1}c: было {:.3}, стало {:.3}{}",
                wav.file_name().unwrap_or_default(),
                samples.len() as f32 / 16000.0,
                o,
                n,
                if n < o {
                    " ←"
                } else if n > o {
                    " ХУЖЕ"
                } else {
                    ""
                }
            );
            if n > o {
                println!("  финал:  {final_text}\n  было:   {old}\n  стало:  {new}");
            }
        }
        assert!(
            counted > 0,
            "в датасете нет записей длиннее лимита сегмента"
        );
        println!(
            "расхождение плашки с финалом на {counted} записях: было {:.3}, стало {:.3}",
            old_sum / counted as f64,
            new_sum / counted as f64
        );
        assert!(
            new_sum <= old_sum,
            "рез по микропаузе не должен уводить плашку дальше от финала"
        );
    }

    /// Живое превью в реальном времени: часы аудио идут и во время прохода ASR,
    /// как в [`local_partial_loop`]. На каждый показ - окно прохода, время ASR и
    /// задержка: сколько прошло от снимка прошлого тика (самый старый звук,
    /// которого ещё не было в плашке) до показа нового текста.
    fn preview_latency_sim(
        g: &mut crate::gigaam::GigaAm,
        samples: &[f32],
        speech: &[bool],
        tuned: bool,
    ) -> Vec<(usize, u64, u64)> {
        const TICK_MS: u64 = 220;
        let mut out = Vec::new();
        let (mut seg_start, mut last_speech_end, mut vad_pos) = (0usize, 0usize, 0usize);
        let mut seg_has_speech = false;
        let mut gap_start: Option<usize> = None;
        let mut last_gap_cut: Option<usize> = None;
        let (mut now, mut prev_snap) = (0usize, 0usize);
        let mut last_asr_ms = 0u64;
        let mut sub_start = 0usize;
        loop {
            let active = now.saturating_sub(if tuned { sub_start } else { seg_start });
            let sleep = if tuned {
                preview_sleep_ms(TICK_MS, active, last_asr_ms)
            } else if active >= 4 * 16000 {
                420
            } else {
                TICK_MS
            };
            now += sleep as usize * 16;
            if now > samples.len() {
                break;
            }
            while vad_pos + crate::vad::CHUNK <= now {
                let voiced = speech[vad_pos / crate::vad::CHUNK];
                vad_pos += crate::vad::CHUNK;
                if voiced {
                    last_speech_end = vad_pos;
                    seg_has_speech = true;
                    gap_start = None;
                } else if seg_has_speech {
                    let from = *gap_start.get_or_insert(vad_pos - crate::vad::CHUNK);
                    if vad_pos - from >= SEG_GAP_MIN_SAMPLES {
                        last_gap_cut = Some((from + vad_pos) / 2);
                    }
                }
            }
            if !seg_has_speech {
                prev_snap = now;
                last_asr_ms = 0;
                continue;
            }
            let cut = segment_cut_bound(
                seg_start,
                now,
                vad_pos.saturating_sub(last_speech_end),
                last_speech_end,
                last_gap_cut,
                PREVIEW_MAX_SEG_SAMPLES,
            );
            sub_start = sub_start.max(seg_start);
            let sub_cut = (tuned && cut.is_none())
                .then(|| preview_sub_cut(sub_start, now, last_speech_end, last_gap_cut))
                .flatten();
            let (from, to) = match (cut, sub_cut) {
                (Some(b), _) => (seg_start, b.clamp(seg_start, now)),
                (None, Some(b)) => (sub_start, b),
                (None, None) => (if tuned { sub_start } else { seg_start }, now),
            };
            let t = Instant::now();
            let _ = g.transcribe(&samples[from..to]);
            last_asr_ms = t.elapsed().as_millis() as u64;
            out.push((
                to - from,
                last_asr_ms,
                ((now - prev_snap) / 16) as u64 + last_asr_ms,
            ));
            if sub_cut.is_some() {
                sub_start = to;
            }
            if cut.is_some() {
                sub_start = to;
                seg_start = to;
                seg_has_speech = last_speech_end > to;
                gap_start = None;
                last_gap_cut = None;
            }
            prev_snap = now;
            now += last_asr_ms as usize * 16;
        }
        out
    }

    /// Последний текст плашки перед отпусканием клавиши - тем же порядком, что
    /// [`local_partial_loop`] после D-045 (короткие окна прохода, рез по паузам).
    fn preview_last_shown(
        g: &mut crate::gigaam::GigaAm,
        samples: &[f32],
        speech: &[bool],
    ) -> String {
        const TICK_MS: u64 = 220;
        let (mut seg_start, mut last_speech_end, mut vad_pos) = (0usize, 0usize, 0usize);
        let mut seg_has_speech = false;
        let mut gap_start: Option<usize> = None;
        let mut last_gap_cut: Option<usize> = None;
        let (mut now, mut last_asr_ms, mut sub_start) = (0usize, 0u64, 0usize);
        let mut committed: Vec<String> = Vec::new();
        let mut sub_texts: Vec<String> = Vec::new();
        let mut shown = String::new();
        loop {
            now +=
                preview_sleep_ms(TICK_MS, now.saturating_sub(sub_start), last_asr_ms) as usize * 16;
            if now > samples.len() {
                break;
            }
            while vad_pos + crate::vad::CHUNK <= now {
                let voiced = speech[vad_pos / crate::vad::CHUNK];
                vad_pos += crate::vad::CHUNK;
                if voiced {
                    last_speech_end = vad_pos;
                    seg_has_speech = true;
                    gap_start = None;
                } else if seg_has_speech {
                    let from = *gap_start.get_or_insert(vad_pos - crate::vad::CHUNK);
                    if vad_pos - from >= SEG_GAP_MIN_SAMPLES {
                        last_gap_cut = Some((from + vad_pos) / 2);
                    }
                }
            }
            if !seg_has_speech {
                last_asr_ms = 0;
                continue;
            }
            let cut = segment_cut_bound(
                seg_start,
                now,
                vad_pos.saturating_sub(last_speech_end),
                last_speech_end,
                last_gap_cut,
                PREVIEW_MAX_SEG_SAMPLES,
            );
            sub_start = sub_start.max(seg_start);
            let t = Instant::now();
            let volatile = if let Some(b) = cut {
                let b = b.clamp(seg_start, now);
                let txt = g.transcribe(&samples[seg_start..b]).unwrap_or_default();
                if !txt.trim().is_empty() {
                    committed.push(txt.trim().to_string());
                }
                sub_texts.clear();
                sub_start = b;
                seg_start = b;
                seg_has_speech = last_speech_end > b;
                gap_start = None;
                last_gap_cut = None;
                String::new()
            } else {
                let sub_cut = preview_sub_cut(sub_start, now, last_speech_end, last_gap_cut);
                let to =
                    sub_cut.unwrap_or_else(|| preview_window_end(sub_start, now, last_speech_end));
                let txt = if to > sub_start {
                    g.transcribe(&samples[sub_start..to]).unwrap_or_default()
                } else {
                    String::new()
                };
                let txt = txt.trim().to_string();
                let mut v = sub_texts.join(" ");
                if !txt.is_empty() {
                    if !v.is_empty() {
                        v.push(' ');
                    }
                    v.push_str(&txt);
                }
                if sub_cut.is_some() {
                    if !txt.is_empty() {
                        sub_texts.push(txt);
                    }
                    sub_start = to;
                }
                v
            };
            last_asr_ms = t.elapsed().as_millis() as u64;
            let mut full = committed.join(" ");
            if !volatile.is_empty() {
                if !full.is_empty() {
                    full.push(' ');
                }
                full.push_str(&volatile);
            }
            if !full.is_empty() {
                shown = full;
            }
            now += last_asr_ms as usize * 16;
        }
        shown
    }

    /// Где плашка перед отпусканием сильнее всего расходится с финалом.
    ///
    /// `VOXFLOW_TEST_DATA_DIR=... cargo test --lib preview_vs_final_worst -- --ignored --nocapture`
    #[test]
    #[ignore = "requires local GigaAM models and the private dataset"]
    fn preview_vs_final_worst() {
        let files: usize = std::env::var("VOXFLOW_EVAL_LIMIT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(80);
        let threads = Settings::default().effective_threads() as usize;
        let mut g =
            crate::gigaam::GigaAm::load(&crate::paths::gigaam_dir(), threads).expect("gigaam");
        let vad_path = crate::paths::vad_model_path(None);
        let mut vad = crate::vad::SileroVad::load(&vad_path).expect("vad");
        let vad_final = Arc::new(Mutex::new(Some(
            crate::vad::SileroVad::load(&vad_path).expect("vad"),
        )));
        let _ = g.transcribe(&vec![0.0f32; 8000]);
        let mut wavs: Vec<std::path::PathBuf> = std::fs::read_dir(crate::paths::dataset_dir())
            .expect("dataset")
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("wav"))
            .collect();
        wavs.sort();
        let wavs = wavs.split_off(wavs.len().saturating_sub(files));
        let mut rows = Vec::new();
        for wav in &wavs {
            let samples = read_wav_16k(wav);
            let compact = compact_speech_for_final_asr(&vad_final, &samples);
            let fin = local_transcribe_long(&vad_final, &compact, &mut |seg| g.transcribe(seg))
                .unwrap_or_default()
                .replace(SEMANTIC_PARAGRAPH_MARKER, " ");
            if fin.trim().is_empty() {
                continue;
            }
            let speech = speech_track(&mut vad, &samples);
            let shown = preview_last_shown(&mut g, &samples, &speech);
            let w = crate::wer(&fin, &shown).unwrap_or(1.0);
            rows.push((
                w,
                wav.file_name().unwrap().to_string_lossy().to_string(),
                samples.len() as f32 / 16000.0,
                fin,
                shown,
            ));
        }
        let mean = rows.iter().map(|r| r.0).sum::<f64>() / rows.len().max(1) as f64;
        rows.sort_by(|a, b| b.0.total_cmp(&a.0));
        println!("записей {}, среднее расхождение {mean:.3}", rows.len());
        for (w, name, secs, fin, shown) in rows.iter().take(12) {
            println!("{w:.3} {name} {secs:.1}c\n  финал:  {fin}\n  плашка: {shown}");
        }
    }

    /// Задержка живого превью на реальных записях, до и после правки D-045.
    ///
    /// `VOXFLOW_TEST_DATA_DIR=... cargo test --lib preview_latency -- --ignored --nocapture`
    #[test]
    #[ignore = "requires local GigaAM models and the private dataset"]
    fn preview_latency_on_dataset() {
        let files: usize = std::env::var("VOXFLOW_EVAL_LIMIT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(30);
        let threads = Settings::default().effective_threads() as usize;
        // Как в приложении: полная модель, если стоит, иначе int8.
        let mut g = load_gigaam_fp32(threads).unwrap_or_else(|_| {
            crate::gigaam::GigaAm::load(&crate::paths::gigaam_dir(), threads).expect("gigaam")
        });
        println!("модель: {}", if g.fp32 { "fp32" } else { "int8" });
        let mut vad =
            crate::vad::SileroVad::load(&crate::paths::vad_model_path(None)).expect("vad");
        let _ = g.transcribe(&vec![0.0f32; 16000]);
        let mut wavs: Vec<std::path::PathBuf> = std::fs::read_dir(crate::paths::dataset_dir())
            .expect("dataset")
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("wav"))
            .collect();
        wavs.sort();
        // Сначала длинные: задержка растёт именно на них.
        let mut wavs: Vec<_> = wavs
            .into_iter()
            .rev()
            .take(files * 4)
            .map(|p| (std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0), p))
            .collect();
        wavs.sort_by_key(|(len, _)| std::cmp::Reverse(*len));
        let wavs: Vec<_> = wavs.into_iter().take(files).map(|(_, p)| p).collect();
        let report = |name: &str, rows: &[(usize, u64, u64)]| {
            let pct = |mut v: Vec<u64>, p: usize| {
                v.sort_unstable();
                v.get((v.len().saturating_sub(1)) * p / 100)
                    .copied()
                    .unwrap_or(0)
            };
            let lag: Vec<u64> = rows.iter().map(|r| r.2).collect();
            let asr: Vec<u64> = rows.iter().map(|r| r.1).collect();
            let long: Vec<u64> = rows
                .iter()
                .filter(|r| r.0 >= 15 * 16000)
                .map(|r| r.2)
                .collect();
            println!(
                "{name}: показов {} окно max {:.1}с, asr p50 {} p95 {} мс, lag p50 {} p95 {} max {} мс, lag на окне ≥15 с p50 {} p95 {} мс",
                rows.len(),
                rows.iter().map(|r| r.0).max().unwrap_or(0) as f32 / 16000.0,
                pct(asr.clone(), 50),
                pct(asr, 95),
                pct(lag.clone(), 50),
                pct(lag.clone(), 95),
                lag.iter().max().copied().unwrap_or(0),
                pct(long.clone(), 50),
                pct(long, 95),
            );
        };
        let (mut before, mut after) = (Vec::new(), Vec::new());
        for wav in &wavs {
            let samples = read_wav_16k(wav);
            let speech = speech_track(&mut vad, &samples);
            before.extend(preview_latency_sim(&mut g, &samples, &speech, false));
            after.extend(preview_latency_sim(&mut g, &samples, &speech, true));
        }
        println!("записей {}", wavs.len());
        report("было ", &before);
        report("стало", &after);
    }

    /// Прогон записи через финальный локальный путь (GigaAM той же версии, что
    /// у диктовки, + сегментация по паузам + постобработка). VOXFLOW_EVAL_WAV -
    /// путь к WAV или к .txt со списком WAV (по строке); на каждую запись
    /// строка `EVAL_JSON {"wav","raw","processed"}` для внешних замеров.
    ///
    /// `VOXFLOW_EVAL_WAV=... cargo test --lib eval_wav_pipeline -- --ignored --nocapture`
    #[test]
    #[ignore = "requires local GigaAM models and a private WAV"]
    fn eval_wav_pipeline() {
        let arg = std::env::var("VOXFLOW_EVAL_WAV").expect("VOXFLOW_EVAL_WAV");
        let wavs: Vec<String> = if arg.ends_with(".txt") {
            std::fs::read_to_string(&arg)
                .expect("список WAV")
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(String::from)
                .collect()
        } else {
            vec![arg]
        };
        let threads = Settings::default().effective_threads() as usize;
        let mut g = if crate::models::gigaam_variant() == Some(crate::models::GigaVariant::Fp32) {
            load_gigaam_fp32(threads).expect("gigaam fp32")
        } else {
            let dir = crate::paths::gigaam_dir();
            assert!(
                crate::gigaam::dir_ready(&dir),
                "модели GigaAM не найдены в {dir:?}"
            );
            crate::gigaam::GigaAm::load(&dir, threads).expect("gigaam")
        };
        let vad = crate::vad::SileroVad::load(&crate::paths::vad_model_path(None)).expect("vad");
        let vad = Arc::new(Mutex::new(Some(vad)));
        let _ = g.transcribe(&vec![0.0f32; 8000]);
        for wav in &wavs {
            eval_one_wav(&mut g, &vad, wav);
        }
    }

    fn eval_one_wav(
        g: &mut crate::gigaam::GigaAm,
        vad: &Arc<Mutex<Option<crate::vad::SileroVad>>>,
        wav: &str,
    ) {
        let samples = read_wav_16k(std::path::Path::new(wav));
        println!("audio: {:.1}c", samples.len() as f32 / 16000.0);
        let long = local_transcribe_long(vad, &samples, &mut |seg| {
            let t = g.transcribe(seg);
            println!("  seg {:.1}c -> {:?}", seg.len() as f32 / 16000.0, t);
            t
        })
        .expect("long");
        println!(
            "segmented raw: {:?}",
            long.replace(SEMANTIC_PARAGRAPH_MARKER, " ¶ ")
        );
        let deduped = postprocess::dedup_repeated_ngrams(&long);
        let s = Settings::default();
        let processed = process_dictation_text(&deduped, &s, &[], &[], &[]);
        println!("processed: {:?}", processed.text);
        println!(
            "EVAL_JSON {}",
            serde_json::json!({ "wav": wav, "raw": long, "processed": processed.text })
        );
    }

    /// Замер auto-языка: каждая запись из VOXFLOW_EVAL_DIR через GigaAM и
    /// Parakeet, рядом - что выбрал бы auto-финал без whisper.
    ///
    /// `VOXFLOW_EVAL_DIR=... cargo test --lib eval_auto_language -- --ignored --nocapture`
    #[test]
    #[ignore = "requires local GigaAM/Parakeet models and private WAVs"]
    fn eval_auto_language() {
        let dir = std::env::var("VOXFLOW_EVAL_DIR").expect("VOXFLOW_EVAL_DIR");
        let threads = Settings::default().effective_threads() as usize;
        let ru = Arc::new(Mutex::new(Some(
            load_gigaam_fp32(threads).expect("gigaam fp32"),
        )));
        let en = Arc::new(Mutex::new(Some(
            crate::parakeet::Parakeet::load(&crate::paths::parakeet_dir(), threads)
                .expect("parakeet"),
        )));
        let mut preview = AutoLangStt {
            ru: ru.clone(),
            en: en.clone(),
        };
        let mut wavs: Vec<_> = std::fs::read_dir(&dir)
            .expect("dir")
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "wav"))
            .collect();
        wavs.sort();
        // VOXFLOW_EVAL_QUIET=1 - только записи, где auto взял бы Parakeet, и сводка.
        let quiet = std::env::var_os("VOXFLOW_EVAL_QUIET").is_some();
        let (mut flips, mut total, mut parakeet_ms) = (0, 0, 0u128);
        for w in wavs {
            let samples = read_wav_16k(&w);
            let gt = ru
                .lock()
                .as_mut()
                .unwrap()
                .transcribe(&samples)
                .expect("gigaam inference");
            let t = Instant::now();
            let pt = en
                .lock()
                .as_mut()
                .unwrap()
                .transcribe(&samples)
                .expect("parakeet inference");
            parakeet_ms += t.elapsed().as_millis();
            total += 1;
            let flip = auto_takes_parakeet(&gt, &pt, samples.len());
            flips += usize::from(flip);
            if std::env::var_os("VOXFLOW_EVAL_PREVIEW").is_some() {
                let actual = preview.transcribe(&samples).expect("auto preview");
                let expected = if flip { &pt } else { &gt };
                assert_eq!(&actual, expected, "preview/final routing: {}", w.display());
            }
            println!(
                "EVAL_JSON {}",
                serde_json::json!({
                    "wav": w, "gigaam": gt, "english": pt,
                    "auto": if flip { &pt } else { &gt }, "takes_english": flip,
                })
            );
            if quiet && !flip {
                continue;
            }
            println!(
                "{}\n  gigaam  : {gt:?} trusted={}\n  parakeet: {pt:?} trusted={} -> parakeet={flip}",
                w.file_name().unwrap().to_string_lossy(),
                gigaam_auto_final_trusted(&gt),
                parakeet_auto_final_trusted(&pt),
            );
        }
        println!(
            "записей {total}, auto взял бы Parakeet: {flips}; Parakeet в среднем {} мс",
            parakeet_ms / total.max(1) as u128
        );
    }

    #[test]
    #[ignore = "requires local Parakeet and a known English WAV in VOXFLOW_EVAL_WAV"]
    fn auto_preview_uses_english_while_russian_model_is_not_resident() {
        let wav = std::env::var("VOXFLOW_EVAL_WAV").expect("English fixture path");
        let samples = read_wav_16k(std::path::Path::new(&wav));
        let mut english = crate::parakeet::Parakeet::load(
            &crate::paths::parakeet_dir(),
            Settings::default().effective_threads() as usize,
        )
        .expect("parakeet");
        let expected = english.transcribe(&samples).expect("English transcription");
        assert!(parakeet_auto_final_trusted(&expected));
        let mut preview = AutoLangStt {
            ru: Arc::new(Mutex::new(None)),
            en: Arc::new(Mutex::new(Some(english))),
        };
        assert_eq!(preview.transcribe(&samples).unwrap(), expected);
    }

    #[test]
    fn final_local_asr_reuses_the_compacted_audio_written_to_wav() {
        let trimmed = vec![1.0_f32; 32];
        let speech_compacted = vec![2.0_f32; 8];

        let selected = final_local_asr_samples(&trimmed, &speech_compacted);

        assert_eq!(selected, speech_compacted.as_slice());
        assert!(std::ptr::eq(selected.as_ptr(), speech_compacted.as_ptr()));
    }

    #[test]
    fn compacted_final_audio_keeps_paragraph_gap_reachable() {
        assert_eq!(
            compacted_final_asr_gap(PARAGRAPH_GAP_SAMPLES),
            PARAGRAPH_GAP_SAMPLES
        );
        assert_eq!(
            compacted_final_asr_gap(PARAGRAPH_GAP_SAMPLES - 1),
            FINAL_ASR_JOIN_SAMPLES
        );
        assert!(gap_starts_paragraph(
            true,
            compacted_final_asr_gap(PARAGRAPH_GAP_SAMPLES)
        ));
    }

    #[test]
    fn redetecting_speech_at_either_edge_preserves_a_compacted_paragraph() {
        let silence = PARAGRAPH_GAP_SAMPLES - FINAL_ASR_JOIN_TAIL - FINAL_ASR_JOIN_LEAD;
        assert!(compacted_gap_starts_paragraph(true, silence));
        assert!(!compacted_gap_starts_paragraph(false, silence));
        assert!(!compacted_gap_starts_paragraph(
            true,
            FINAL_ASR_JOIN_SAMPLES
        ));
        assert!(!gap_starts_paragraph(true, silence)); // raw microphone timing
    }

    #[test]
    fn compacted_word_fragments_reach_one_local_asr_segment() {
        let mut samples = vec![1.0_f32; 40_000];
        let spans = [(4_800, 9_600), (20_000, 24_800)];
        samples[9_600..20_000].fill(0.0);

        let stitched = stitch_final_asr_spans(&samples, &spans);
        let join_start = 9_600;
        let join_end = join_start + FINAL_ASR_JOIN_SAMPLES;

        assert!(stitched[join_start..join_end]
            .iter()
            .all(|sample| *sample == 0.0));
        assert_eq!(stitched[join_end], 1.0);
        assert!(!local_asr_gap_starts_segment(FINAL_ASR_JOIN_SAMPLES));
    }

    #[test]
    fn final_pause_keeps_quiet_consonants_without_extending_or_repeating_audio() {
        for gap in [600 * 16, 2 * 16000, PARAGRAPH_GAP_SAMPLES + 16000] {
            let left = 16000;
            let right = left + gap;
            let mut input = vec![1.0; right + 16000];
            // Distinct samples at both boundaries expose a shifted or repeated edge.
            input[left..right].fill(0.5);
            input[left..left + FINAL_ASR_JOIN_TAIL].fill(0.001);
            input[right - FINAL_ASR_JOIN_LEAD..right].fill(-0.002);
            let stitched = stitch_final_asr_spans(&input, &[(0, left), (right, input.len())]);
            let budget = compacted_final_asr_gap(gap);
            assert_eq!(stitched.len(), 32000 + budget);
            assert_eq!(
                &stitched[..left + FINAL_ASR_JOIN_TAIL],
                &input[..left + FINAL_ASR_JOIN_TAIL]
            );
            assert_eq!(
                &stitched[left + budget - FINAL_ASR_JOIN_LEAD..],
                &input[right - FINAL_ASR_JOIN_LEAD..]
            );
            assert!(
                stitched[left + FINAL_ASR_JOIN_TAIL..left + budget - FINAL_ASR_JOIN_LEAD]
                    .iter()
                    .all(|&x| x == 0.0)
            );
            assert_eq!(
                local_asr_gap_starts_segment(budget),
                gap >= PARAGRAPH_GAP_SAMPLES
            );
        }
    }

    fn live_state_with_draft(mode: &str, draft: &str) -> LiveState {
        let context = crate::app_context::AppContext {
            exe: "editor.exe".into(),
            title: "Editor".into(),
            window_id: "window=1".into(),
            category: "work".into(),
            field_role: "UIAEdit".into(),
            field_subrole: "textpattern".into(),
            field_id: "field=1".into(),
            field_text: draft.into(),
            selected_text: String::new(),
        };
        let injected = if mode == "always" {
            draft.to_string()
        } else {
            String::new()
        };
        let committed = if mode == "auto" {
            draft.to_string()
        } else {
            String::new()
        };
        LiveState {
            stream_mode: mode.into(),
            injected: Arc::new(Mutex::new(injected)),
            committed: Arc::new(Mutex::new(committed)),
            abort: Arc::new(AtomicBool::new(false)),
            start_fp: context.target_fingerprint(),
        }
    }

    fn pending_slot(generation: u64, mode: &str, draft: &str) -> PendingLiveDrafts {
        let mut slot = PendingLiveDrafts::new();
        slot.insert(
            generation,
            PendingLiveDraft {
                live: live_state_with_draft(mode, draft),
            },
        );
        slot
    }

    /// Start не забирает черновик, чей финал ещё в работе: финал дифает от него.
    #[test]
    fn start_leaves_the_draft_of_a_final_still_in_flight() {
        let queue = Arc::new(FinalQueue::default());
        let mut slot = pending_slot(7, "always", "старый черновик");
        let _ticket = FinalQueue::enter(&queue, 7);

        let claimed = claim_orphaned_draft_at_start(&mut slot, 7, queue.in_flight(7));

        assert!(
            claimed.is_none(),
            "Start must not erase a draft owned by a live final"
        );
        assert!(slot.contains_key(&7), "the final must still find its token");
    }

    /// Финал уже ушёл, а токен остался (вставка не удалась): Start убирает черновик, как в 2.2.0.
    #[test]
    fn start_still_retires_a_draft_whose_final_is_gone() {
        let queue = Arc::new(FinalQueue::default());
        let mut slot = pending_slot(7, "always", "осиротевший черновик");

        let claimed = claim_orphaned_draft_at_start(&mut slot, 7, queue.in_flight(7));

        assert!(claimed.is_some());
        assert!(slot.is_empty());
    }

    #[test]
    fn rapid_start_claims_old_live_draft_exactly_once() {
        let mut slot = pending_slot(7, "always", "старый черновик");

        let inherited = take_pending_live_draft_from_slot(&mut slot, 7);

        assert!(inherited.is_some(), "new Start must own the old draft");
        assert!(slot.is_empty());
        assert!(
            take_pending_live_draft_from_slot(&mut slot, 7).is_none(),
            "the stale detached final must not regain ownership"
        );
    }

    #[test]
    fn escape_claims_detached_live_draft_exactly_once() {
        let mut slot = pending_slot(11, "auto", "стабильный префикс");

        let cancelled = take_pending_live_draft_from_slot(&mut slot, 11);

        assert!(cancelled.is_some(), "Esc must own the physical draft");
        assert!(
            take_pending_live_draft_from_slot(&mut slot, 11).is_none(),
            "a later final must observe the cancelled ownership token"
        );
    }

    #[test]
    fn successful_final_clears_token_before_next_start_can_erase_it() {
        let mut slot = pending_slot(13, "always", "черновик");
        let live = slot[&13].live.clone();

        // Final reconciliation succeeded while commit locks are held.
        *live.injected.lock() = "готовый текст".into();
        let terminal = take_pending_live_draft_from_slot(&mut slot, 13);

        assert!(terminal.is_some());
        assert_eq!(&*live.injected.lock(), "готовый текст");
        assert!(
            take_pending_live_draft_from_slot(&mut slot, 13).is_none(),
            "the next Start must not backspace confirmed final text"
        );
    }

    #[test]
    fn multiline_paste_failure_does_not_leave_a_double_erase_ledger() {
        let mut slot = pending_slot(17, "always", "живой черновик");
        let live = slot[&17].live.clone();

        // The first operation (draft -> empty) succeeded, while the separate
        // multiline clipboard paste failed. Runtime keeps the terminal token,
        // but the physical ledger must already say that nothing remains.
        *live.injected.lock() = String::new();

        assert!(!slot.is_empty());
        assert!(!live.live_inserted());
        let inherited = take_pending_live_draft_from_slot(&mut slot, 17)
            .expect("next Start may retire the empty token");
        assert!(
            !inherited.live.live_inserted(),
            "no second backspace operation may be scheduled"
        );
    }

    #[test]
    fn rejected_empty_final_erases_live_draft_and_cannot_reach_history() {
        let decision = decide_final_pipeline(false, true);
        let mut erase_calls = 0;
        let mut commit_or_history_entries = 0;

        match decision {
            FinalPipelineDecision::Reject { erase_live_draft } => {
                if erase_live_draft {
                    erase_calls += 1;
                }
            }
            FinalPipelineDecision::Continue => commit_or_history_entries += 1,
        }

        assert_eq!(
            erase_calls, 1,
            "the speculative physical draft must be erased"
        );
        assert_eq!(
            commit_or_history_entries, 0,
            "a rejected final must not enter the commit/history pipeline"
        );
    }

    #[test]
    fn long_pause_never_replaces_a_similar_previous_paragraph() {
        let mut segs = Vec::new();
        push_dictation_segment(
            &mut segs,
            false,
            "Поставь мою песню лучше будет работать".to_string(),
        );

        let para = gap_starts_paragraph(!segs.is_empty(), PARAGRAPH_GAP_SAMPLES);
        assert!(para);

        push_dictation_segment(
            &mut segs,
            para,
            "Поставь мою музыку лучше будет работать".to_string(),
        );

        assert_eq!(
            render_segments(&segs),
            "Поставь мою песню лучше будет работать\n\nПоставь мою музыку лучше будет работать"
        );
    }

    #[test]
    fn pause_never_implies_that_a_similar_sentence_was_a_correction() {
        let mut segs = Vec::new();
        push_dictation_segment(
            &mut segs,
            false,
            "Поставь мою песню лучше будет работать".to_string(),
        );
        push_dictation_segment(
            &mut segs,
            false,
            "Поставь мою музыку лучше будет работать".to_string(),
        );

        assert_eq!(
            render_segments(&segs),
            "Поставь мою песню лучше будет работать Поставь мою музыку лучше будет работать"
        );
    }

    #[test]
    fn segments_render_paragraphs() {
        let segs = vec![
            (false, "Первая фраза.".to_string()),
            (false, "Вторая рядом.".to_string()),
            (true, "Новый абзац.".to_string()),
        ];
        assert_eq!(
            render_segments(&segs),
            "Первая фраза. Вторая рядом.\n\nНовый абзац."
        );
    }

    #[test]
    fn short_pause_continuation_soft_joins_segments() {
        let mut segs = Vec::new();
        push_dictation_segment(&mut segs, false, "Я немного остановился.".to_string());
        push_dictation_segment(
            &mut segs,
            false,
            "А он начал новое предложение.".to_string(),
        );

        assert_eq!(
            render_segments(&segs),
            "Я немного остановился, а он начал новое предложение."
        );
    }

    #[test]
    fn real_sentence_boundary_survives_segment_join() {
        let mut segs = Vec::new();
        push_dictation_segment(&mut segs, false, "Готово.".to_string());
        push_dictation_segment(&mut segs, false, "Следующая тема.".to_string());

        assert_eq!(render_segments(&segs), "Готово. Следующая тема.");
    }

    #[test]
    fn paragraph_boundary_survives_segment_join() {
        let mut segs = Vec::new();
        push_dictation_segment(&mut segs, false, "Первый блок.".to_string());
        push_dictation_segment(&mut segs, true, "А это новый абзац.".to_string());

        assert_eq!(render_segments(&segs), "Первый блок.\n\nА это новый абзац.");
    }

    #[test]
    fn previous_open_context_lowers_only_clear_continuations() {
        assert_eq!(
            continue_from_previous_context(
                "А он начал новое предложение",
                Some("я немного остановился"),
                "casual",
            ),
            " а он начал новое предложение"
        );
        assert_eq!(
            continue_from_previous_context(
                "Следующая тема",
                Some("я немного остановился"),
                "casual",
            ),
            "Следующая тема"
        );
        assert_eq!(
            continue_from_previous_context("А новый абзац", Some("Готово."), "casual"),
            "А новый абзац"
        );
        // После закончившегося предложения - заглавная, даже если модель дала строчную.
        assert_eq!(
            continue_from_previous_context("завтра отправлю.", Some("Сделал отчёт."), "casual"),
            "Завтра отправлю."
        );
        assert_eq!(
            continue_from_previous_context("iPhone пришёл.", Some("Готово!"), "casual"),
            "iPhone пришёл."
        );
        for keep in [
            "5 минут осталось.",
            "https://github.com открой.",
            "ivan@mail.ru пиши.",
        ] {
            assert_eq!(
                continue_from_previous_context(keep, Some("Готово."), "casual"),
                keep
            );
        }
        assert_eq!(
            continue_from_previous_context("открой файл.", Some("Готово."), "verbatim"),
            "открой файл."
        );
        assert_eq!(
            continue_from_previous_context("ls -la", Some("Готово."), "code"),
            "ls -la"
        );
        assert_eq!(
            continue_from_previous_context("А новый абзац", Some("Текст"), "formal"),
            "А новый абзац"
        );
    }

    #[test]
    fn grammatically_unfinished_context_continues_without_a_cue_word() {
        assert_eq!(
            continue_from_previous_context(
                "Сделал это завтра",
                Some("Я хотел, чтобы ты"),
                "casual",
            ),
            " сделал это завтра"
        );
        assert_eq!(
            continue_from_previous_context(
                "Finished the release",
                Some("I asked that you"),
                "work",
            ),
            " finished the release"
        );
        assert_eq!(
            continue_from_previous_context(
                "Подготовил документ",
                Some("Я попросил, чтобы ты"),
                "formal",
            ),
            " подготовил документ"
        );
        assert_eq!(
            continue_from_previous_context(
                "Сформулировал критерии",
                Some("Сделай так, чтобы ты"),
                "ai",
            ),
            " сформулировал критерии"
        );
        assert_eq!(
            continue_from_previous_context(
                "Это продолжение",
                Some("Я хотел, чтобы ты\n"),
                "casual",
            ),
            "Это продолжение"
        );
        assert_eq!(
            continue_from_previous_context(", наверное завтра", Some("Я думаю, что"), "casual"),
            ", наверное завтра"
        );
        assert_eq!(
            continue_from_previous_context("Новая мысль", None, "casual"),
            "Новая мысль"
        );
        assert_eq!(
            continue_from_previous_context("Новая мысль", Some("   "), "casual"),
            "Новая мысль"
        );
        assert_eq!(
            continue_from_previous_context("Москву вчера", Some("Я приехал в"), "casual"),
            " Москву вчера"
        );
        assert_eq!(
            continue_from_previous_context("Новой вкладке", Some("Открой документ в"), "work"),
            " новой вкладке"
        );
        assert_eq!(
            continue_from_previous_context("Нижний Новгород", Some("Я приехал в"), "casual"),
            " Нижний Новгород"
        );
    }

    #[test]
    fn unfinished_ending_gate_respects_exact_modes_and_punctuation_setting() {
        let defaults = Settings::default();
        assert!(should_preserve_unfinished_ending(
            &Settings {
                auto_punct: true,
                ..defaults.clone()
            },
            "neutral",
            false,
        ));
        assert!(!should_preserve_unfinished_ending(
            &Settings {
                auto_punct: false,
                ..defaults.clone()
            },
            "neutral",
            false,
        ));
        assert!(!should_preserve_unfinished_ending(
            &Settings {
                auto_punct: true,
                verbatim: true,
                ..defaults.clone()
            },
            "neutral",
            false,
        ));
        for tone in ["code", "verbatim"] {
            assert!(!should_preserve_unfinished_ending(
                &Settings {
                    auto_punct: true,
                    ..defaults.clone()
                },
                tone,
                false,
            ));
        }
        assert!(!should_preserve_unfinished_ending(
            &Settings {
                auto_punct: true,
                ..defaults
            },
            "neutral",
            true,
        ));
    }

    #[test]
    fn ellipsis_keeps_context_open_but_real_period_closes_it() {
        assert!(previous_context_is_closed("Я ещё думаю…"));
        assert!(!previous_context_is_closed("Я хотел сказать, что…"));
        assert!(!previous_context_is_closed("Я хотел сказать, что."));
        assert!(previous_context_is_closed("Релиз готов."));
        assert!(previous_context_is_closed("Релиз готов!"));
        assert!(previous_context_is_closed("Строка завершена\n"));
    }

    #[test]
    fn live_context_uses_the_pre_dictation_field_not_its_own_draft() {
        let context = crate::app_context::AppContext {
            exe: "editor.exe".into(),
            title: "Editor".into(),
            window_id: "window=1".into(),
            category: "work".into(),
            field_role: "UIAEdit".into(),
            field_subrole: "textpattern".into(),
            field_id: "field=1".into(),
            field_text: "Я хотел, чтобы ты Сделал это".into(),
            selected_text: String::new(),
        };
        assert_eq!(
            visible_previous_context_tail(&context, "Я хотел, чтобы ты", true),
            Some("Я хотел, чтобы ты".into())
        );
        assert_eq!(visible_previous_context_tail(&context, "", true), None);
        assert_eq!(
            visible_previous_context_tail(&context, "ignored", false),
            Some("Я хотел, чтобы ты Сделал это".into())
        );
        let bounded = visible_previous_context_tail(&context, "Я хотел, чтобы ты\n", true)
            .expect("newline boundary");
        assert!(bounded.ends_with('\n'));
        assert_eq!(
            continue_from_previous_context("Новая тема", Some(&bounded), "casual"),
            "Новая тема"
        );
    }

    #[test]
    fn dictation_memory_never_crosses_fields_or_unidentified_controls() {
        let context = crate::app_context::AppContext {
            exe: "browser.exe".into(),
            title: "Form".into(),
            window_id: "window=1".into(),
            category: "work".into(),
            field_role: "UIAEdit".into(),
            field_subrole: "textpattern".into(),
            field_id: "field=A".into(),
            field_text: String::new(),
            selected_text: String::new(),
        };
        let memory = DictationMemory {
            target_fp: dictation_memory_target(&context),
            ..DictationMemory::default()
        };
        assert!(target_matches_memory(&memory, &context));

        let mut other = context.clone();
        other.field_id = "field=B".into();
        assert!(!target_matches_memory(&memory, &other));

        other.field_id.clear();
        assert!(!target_matches_memory(&memory, &other));
        assert!(dictation_memory_target(&other).is_none());
    }

    #[test]
    fn final_gate_accepts_an_explicit_line_break_without_text() {
        assert!(final_text_is_insertable("\n"));
        assert!(final_text_is_insertable("\n\n"));
        assert!(final_text_is_insertable("готово"));
        assert!(!final_text_is_insertable("   \t"));
    }

    #[test]
    fn remembered_line_break_is_a_hard_sentence_boundary() {
        let context = crate::app_context::AppContext {
            exe: "editor.exe".into(),
            title: "Editor".into(),
            window_id: "window=1".into(),
            category: "work".into(),
            field_role: "UIAEdit".into(),
            field_subrole: "textpattern".into(),
            field_id: "field=A".into(),
            field_text: String::new(),
            selected_text: String::new(),
        };
        let mut memory = DictationMemory::default();
        remember_dictation_context_in(&mut memory, &context, "Я хотел, чтобы ты", false);
        remember_dictation_context_in(&mut memory, &context, "\n", false);

        let boundary = dictation_memory_item_context(
            memory.recent.back().expect("remembered newline boundary"),
        );
        assert_eq!(boundary, "\n");
        assert_eq!(
            continue_from_previous_context("Новая тема", Some(&boundary), "casual"),
            "Новая тема"
        );
    }

    #[test]
    fn spoken_period_stays_a_boundary_after_existing_field_text() {
        let context = crate::app_context::AppContext {
            exe: "editor.exe".into(),
            title: "Editor".into(),
            window_id: "window=1".into(),
            category: "work".into(),
            field_role: "UIAEdit".into(),
            field_subrole: "textpattern".into(),
            field_id: "field=A".into(),
            field_text: String::new(),
            selected_text: String::new(),
        };
        let mut memory = DictationMemory::default();
        remember_dictation_context_in(&mut memory, &context, "Я хотел сказать, что.", true);

        let boundary = previous_context_with_memory_boundary_in(
            &memory,
            &context,
            Some("Привет. Я хотел сказать, что.".into()),
        )
        .expect("visible field tail");
        assert!(boundary.ends_with('\n'));
        assert_eq!(
            continue_from_previous_context("Новая тема", Some(&boundary), "casual"),
            "Новая тема"
        );

        let unrelated = previous_context_with_memory_boundary_in(
            &memory,
            &context,
            Some("Привет. Совсем другой текст.".into()),
        );
        assert_eq!(unrelated.as_deref(), Some("Привет. Совсем другой текст."));
        assert!(!visible_tail_matches_memory_item(
            "контекстчто.",
            "что.",
            false,
        ));

        let long_spoken_sentence = format!(
            "{}Я хотел сказать, что.",
            "очень длинный контекст ".repeat(30)
        );
        remember_dictation_context_in(&mut memory, &context, &long_spoken_sentence, true);
        let visible_long =
            sentence_context_tail(&format!("Старый префикс. {long_spoken_sentence}"), 600);
        let long_boundary =
            previous_context_with_memory_boundary_in(&memory, &context, Some(visible_long))
                .expect("long visible field tail");
        assert!(long_boundary.ends_with('\n'));
    }

    #[test]
    fn paragraph_gap_keeps_short_continuation_together() {
        assert!(!gap_starts_paragraph(true, 3 * 16000));
        assert!(!gap_starts_paragraph(true, 4 * 16000));
        assert!(gap_starts_paragraph(true, 8 * 16000));
        assert!(!gap_starts_paragraph(false, 10 * 16000));
    }

    #[test]
    fn first_preview_applies_dictionary_corrections_and_punctuation_before_ai() {
        let s = Settings::default();
        let dict = [postprocess::Dict {
            term: "вокс флоу".into(),
            replacement: "VoxFlow".into(),
        }];
        let corrections = [postprocess::Correction {
            wrong: "агентейшн".into(),
            right: "Agentation".into(),
        }];
        for (head, tail) in [
            ("", "эм привет , вокс флоу ! открой агентейшн"),
            ("эм привет , вокс", "флоу ! открой агентейшн"),
        ] {
            let (committed, volatile, text) =
                clean_live_partial(head, tail, &s, &dict, &[], &corrections);
            let payload = live_partial_payload(&text, &committed, &volatile, 1, Some("ru"));
            assert_eq!(payload["text"], "Привет, VoxFlow! Открой Agentation");
            assert_eq!(payload["processed"], true);
        }
    }

    #[test]
    fn live_partial_is_cleaned_as_one_preview() {
        let s = Settings::default();
        let (committed, volatile, full) =
            clean_live_partial("ну короче привет", "мир", &s, &[], &[], &[]);

        assert_eq!(committed, "Привет");
        assert_eq!(volatile, "мир");
        assert_eq!(full, "Привет мир");
    }

    #[test]
    fn live_preview_preserves_a_semantic_paragraph_from_a_long_pause() {
        let s = Settings::default();
        let segs = vec![
            (false, "Первая мысль.".to_string()),
            (true, "Вторая мысль.".to_string()),
        ];
        let committed = render_segments_for_postprocess(&segs);
        let (_, _, full) = clean_live_partial(&committed, "", &s, &[], &[], &[]);

        assert_eq!(full, "Первая мысль.\n\nВторая мысль.");
    }

    #[test]
    fn final_pipeline_preserves_two_deliberate_sentence_repetitions() {
        let s = Settings::default();
        let raw = postprocess::dedup_repeated_ngrams("Я пошёл домой. Я пошёл домой.");
        let final_text = process_dictation_text(&raw, &s, &[], &[], &[]).text;

        assert_eq!(final_text, "Я пошёл домой. Я пошёл домой.");
    }

    #[test]
    fn live_and_final_collapse_a_proven_decoder_loop_identically() {
        let s = Settings::default();
        let raw = "Отправь отчёт отправь отчёт отправь отчёт отправь отчёт пожалуйста";
        let live_text = clean_live_text(raw, &s, &[], &[], &[]);
        let final_raw = postprocess::dedup_repeated_ngrams(raw);
        let final_text = process_dictation_text(&final_raw, &s, &[], &[], &[]).text;

        assert_eq!(live_text, "Отправь отчёт пожалуйста");
        assert_eq!(final_text, live_text);
    }

    #[test]
    fn final_pipeline_preserves_a_semantic_paragraph_from_a_long_pause() {
        let s = Settings::default();
        let segs = vec![
            (false, "Первая мысль.".to_string()),
            (true, "Вторая мысль.".to_string()),
        ];
        let raw = render_segments_for_postprocess(&segs);
        let final_text = process_dictation_text(&raw, &s, &[], &[], &[]).text;

        assert_eq!(final_text, "Первая мысль.\n\nВторая мысль.");
    }

    #[test]
    fn exact_snippet_live_preview_matches_the_final_body_verbatim() {
        let s = Settings::default();
        let snippets = vec![postprocess::Snippet {
            trigger: "/sig".into(),
            content: "cat\n  indented signature".into(),
            is_template: false,
        }];
        let corrections = vec![postprocess::Correction {
            wrong: "cat".into(),
            right: "dog".into(),
        }];

        let (_, volatile, live_full) =
            clean_live_partial("", "/sig", &s, &[], &snippets, &corrections);
        let final_body = postprocess::expand_matching_snippet("/sig", &snippets)
            .expect("exact snippet must expand");

        assert_eq!(live_full, final_body);
        assert_eq!(volatile, final_body);
        assert_eq!(live_full, "cat\n  indented signature");
    }

    #[test]
    fn semantic_paragraph_keeps_snippet_body_authored_and_opaque() {
        let s = Settings::default();
        let snippets = vec![postprocess::Snippet {
            trigger: "/sig".into(),
            content: "cat\nотмена".into(),
            is_template: false,
        }];
        let corrections = vec![postprocess::Correction {
            wrong: "cat".into(),
            right: "dog".into(),
        }];
        let segs = vec![(false, "cat".to_string()), (true, "/sig".to_string())];
        let raw = render_segments_for_postprocess(&segs);

        let final_processed = process_dictation_text(&raw, &s, &[], &snippets, &corrections);
        let live = clean_live_text(&raw, &s, &[], &snippets, &corrections);

        assert!(final_processed.snippet_expanded);
        assert_eq!(final_processed.text, "dog\n\ncat\nотмена");
        assert_eq!(live, "dog\n\ncat\nотмена");
    }

    #[test]
    fn voice_cancel_in_a_normal_paragraph_still_wins_next_to_a_snippet() {
        let s = Settings::default();
        let snippets = vec![postprocess::Snippet {
            trigger: "/sig".into(),
            content: "authored signature".into(),
            is_template: false,
        }];
        let segs = vec![(false, "/sig".to_string()), (true, "отмена".to_string())];
        let raw = render_segments_for_postprocess(&segs);

        let live = clean_live_text(&raw, &s, &[], &snippets, &[]);

        assert!(live.is_empty());
    }

    #[test]
    fn voice_cancel_before_a_later_paragraph_is_plain_dictation() {
        let s = Settings::default();
        let snippets = vec![postprocess::Snippet {
            trigger: "/sig".into(),
            content: "authored signature".into(),
            is_template: false,
        }];
        let segs = vec![(false, "отмена".to_string()), (true, "/sig".to_string())];
        let raw = render_segments_for_postprocess(&segs);

        let live = clean_live_text(&raw, &s, &[], &snippets, &[]);

        assert_eq!(live, "Отмена\n\nauthored signature");
    }

    #[test]
    fn flatten_breaks_for_keyboard() {
        assert_eq!(flatten_breaks("а\n\nб  в"), "а б в");
    }

    /// D-065: похожий на русский текст GigaAM Parakeet не перебивает - на
    /// коротких русских фразах он часто «слышит» английский.
    #[test]
    fn auto_switches_to_parakeet_only_for_non_russian_gigaam_text() {
        let n = 16_000; // 1 с речи
        assert!(auto_needs_parakeet("Hello Cen you sent Me the Report", n));
        assert!(!auto_needs_parakeet("Слушай, я тебя люблю.", n));
        assert!(!auto_needs_parakeet("   ", n));
        assert!(!auto_takes_parakeet("Слушай, я тебя люблю.", "Show you", n));
        assert!(auto_takes_parakeet(
            "Hello Cen you sent Me the Report",
            "Hello, can you send me the latest version of the report?",
            n
        ));
        assert!(!auto_takes_parakeet("Hello Cen", "Привет", n));
        // D-067: пустой GigaAM на длинной речи - Parakeet, на коротком шуме - нет.
        let long = 4 * 16_000;
        assert!(auto_needs_parakeet("", long));
        assert!(auto_takes_parakeet("", "Send me the report", long));
        assert!(!auto_takes_parakeet("", "Yeah.", long));
        assert!(!auto_takes_parakeet("", "Send me the report", n));
    }

    #[test]
    fn recording_status_carries_model_and_ai_labels() {
        let s = Settings {
            ai_backend: "ollama".into(),
            ollama_url: "https://ollama.example.com".into(),
            ..Settings::default()
        };
        let p = status_payload(&s, "recording", 7, false);
        assert_eq!(p["status"], "recording");
        assert_eq!(p["seq"], 7);
        // Поле есть всегда (null = нет модели), иначе капсула не отличит
        // «нет модели» от старого бэкенда.
        assert!(p.as_object().unwrap().contains_key("model"));
        assert_eq!(p["ai"]["kind"], "cloud");
        let off = status_payload(&Settings::default(), "recording", 1, true);
        assert_eq!(
            off["ai"],
            serde_json::json!({ "kind": "off", "name": null })
        );
        assert_eq!(off["latched"], true);
    }

    #[test]
    fn short_ai_name_fits_the_capsule() {
        assert_eq!(short_ai_name("gemma4:e2b-it-qat"), "gemma4:e2b");
        assert_eq!(short_ai_name("qwen3:4b"), "qwen3:4b");
        assert_eq!(short_ai_name(" llama3:latest "), "llama3");
        assert_eq!(short_ai_name("qwen2.5-3b-instruct"), "qwen2.5-3b");
        assert_eq!(short_ai_name("gemma-3-4b-it"), "gemma-3-4b");
        assert_eq!(short_ai_name(""), "");
    }

    #[test]
    fn model_label_matches_recognizer() {
        use LocalRoute::*;
        assert_eq!(pick_model_label(true, GigaAm, true, false), Some("Облако"));
        assert_eq!(pick_model_label(false, GigaAm, true, false), Some("GigaAM"));
        assert_eq!(pick_model_label(false, Auto, true, false), Some("GigaAM"));
        assert_eq!(
            pick_model_label(false, Parakeet, false, false),
            Some("Parakeet")
        );
        assert_eq!(pick_model_label(false, GigaAm, false, true), None);
        assert_eq!(pick_model_label(false, Auto, false, false), None);
        assert_eq!(pick_model_label(false, Auto, false, true), Some("Parakeet"));
    }

    #[test]
    fn local_route_follows_language_only() {
        let mut s = Settings {
            language: "auto".to_string(),
            ..Settings::default()
        };
        assert_eq!(local_route_with_parakeet(&s, true), LocalRoute::Auto);
        assert_eq!(local_route_with_parakeet(&s, false), LocalRoute::Auto);
        s.language = "de".to_string();
        assert_eq!(local_route_with_parakeet(&s, true), LocalRoute::Auto);
        s.language = "ru".to_string();
        assert_eq!(local_route_with_parakeet(&s, true), LocalRoute::GigaAm);
        s.language = "en".to_string();
        assert_eq!(local_route_with_parakeet(&s, true), LocalRoute::Parakeet);
        assert_eq!(local_route_with_parakeet(&s, false), LocalRoute::Auto);
    }

    /// Горячий путь auto-финала: русская речь (в т.ч. с латинскими терминами)
    /// принимается от GigaAM мгновенно; латиница/пусто — уточнение whisper-ом.
    #[test]
    fn preview_window_stops_after_the_last_speech() {
        let tail = SEG_TAIL_SAMPLES;
        // После речи 2 с тишины: окно кончается хвостом речи, не «сейчас».
        assert_eq!(preview_window_end(0, 5 * 16000, 16000), 16000 + tail);
        // Речь идёт прямо сейчас - окно до конца буфера.
        assert_eq!(preview_window_end(0, 16000, 16000), 16000);
        // Окно не уходит назад за начало прохода.
        assert_eq!(preview_window_end(3 * 16000, 5 * 16000, 16000), 3 * 16000);
    }

    #[test]
    fn parakeet_auto_final_trusted_takes_only_latin() {
        assert!(parakeet_auto_final_trusted(
            "Send me the link to the meeting notes."
        ));
        assert!(parakeet_auto_final_trusted("Yes."));
        assert!(!parakeet_auto_final_trusted("Скинь мне ссылку на Гит хап."));
        assert!(!parakeet_auto_final_trusted("Open настройки"));
        assert!(!parakeet_auto_final_trusted("  "));
        assert!(!parakeet_auto_final_trusted("123"));
    }

    #[test]
    fn gigaam_auto_final_trusted_accepts_russian_rejects_latin_and_empty() {
        assert!(gigaam_auto_final_trusted("привет, это тест диктовки"));
        assert!(gigaam_auto_final_trusted(
            "открой файл main.rs и запусти cargo build"
        ));
        // Смешанная речь с английскими терминами — по-прежнему русская.
        assert!(gigaam_auto_final_trusted(
            "открой Settings в VS Code и нажми Save All"
        ));
        assert!(!gigaam_auto_final_trusted("open the settings и"));
        assert!(!gigaam_auto_final_trusted(
            "hello this is an english phrase"
        ));
        assert!(!gigaam_auto_final_trusted(""));
        assert!(!gigaam_auto_final_trusted("   "));
        assert!(!gigaam_auto_final_trusted("123 456."));
    }

    /// Спекулятивный preview (быстрый GigaAM при language=auto, финал делает LID)
    /// показывает и латиницу английской речи, поэтому бейдж языка считается по
    /// скрипту текста. Неспекулятивный маршрут держит фиксированный бейдж движка.
    #[test]
    fn speculative_preview_badge_follows_the_script_of_the_shown_text() {
        assert_eq!(
            preview_lang_badge(true, Some("ru"), "привет как дела"),
            Some("ru")
        );
        assert_eq!(
            preview_lang_badge(true, Some("ru"), "hello how are you"),
            Some("en")
        );
        assert_eq!(preview_lang_badge(true, Some("ru"), ""), None);

        assert_eq!(
            preview_lang_badge(false, Some("ru"), "hello how are you"),
            Some("ru")
        );
        assert_eq!(
            preview_lang_badge(false, None, "hello how are you"),
            Some("en")
        );
        assert_eq!(
            preview_lang_badge(false, None, "привет как дела"),
            Some("ru")
        );
    }

    #[test]
    fn resident_preview_probe_never_waits_for_model_initialization() {
        let model = Arc::new(Mutex::new(Some(7u8)));
        assert!(resident_model_ready(&model));
        let loading = model.lock();
        assert!(!resident_model_ready(&model));
        drop(loading);
        *model.lock() = None;
        assert!(!resident_model_ready(&model));
    }

    #[test]
    fn warmup_marks_activity_before_and_after_loading() {
        // Старая отметка (0) - простой с начала процесса; часы уходят от нуля.
        process_clock();
        std::thread::sleep(Duration::from_millis(5));
        LAST_ACTIVITY_MS.store(0, Ordering::SeqCst);
        let before = process_clock().as_millis() as u64;
        let touched_before = Arc::new(AtomicBool::new(false));
        let seen = touched_before.clone();
        spawn_warmup(move || {
            seen.store(
                LAST_ACTIVITY_MS.load(Ordering::SeqCst) >= before,
                Ordering::SeqCst,
            );
            // Загрузка модели долгая - имитируем старую отметку на её конце.
            LAST_ACTIVITY_MS.store(0, Ordering::SeqCst);
        })
        .join()
        .unwrap();
        assert!(
            touched_before.load(Ordering::SeqCst),
            "нет отметки перед загрузкой"
        );
        assert!(
            LAST_ACTIVITY_MS.load(Ordering::SeqCst) >= before,
            "нет отметки после загрузки"
        );
    }

    #[test]
    fn idle_unload_waits_for_configured_minutes() {
        let min = |m: u64| Duration::from_secs(m * 60);
        assert!(!idle_unload_due(true, 10, min(9)));
        assert!(idle_unload_due(true, 10, min(10)));
        assert!(idle_unload_due(true, 1, min(1)));
        assert!(!idle_unload_due(false, 10, min(600)));
        // Нули из старых настроек не выгружают модель сразу же.
        assert!(!idle_unload_due(true, 0, Duration::from_secs(30)));
    }

    #[test]
    fn model_slot_is_never_released_while_dictation_uses_it() {
        let slot = Mutex::new(Some(7u8));
        let all = |_: &u8| true;
        for busy in [
            Activity {
                recording: true,
                ..Activity::default()
            },
            Activity {
                final_or_improve: true,
                ..Activity::default()
            },
            Activity {
                preview: true,
                ..Activity::default()
            },
        ] {
            assert_eq!(release_slot(&slot, busy, all), SlotRelease::Busy);
            assert_eq!(*slot.lock(), Some(7));
        }
        // Финал или тик превью держит модель - ждём, пока отпустит.
        let held = slot.lock();
        assert_eq!(
            release_slot(&slot, Activity::default(), all),
            SlotRelease::Busy
        );
        drop(held);
        assert_eq!(*slot.lock(), Some(7));
        assert_eq!(
            release_slot(&slot, Activity::default(), all),
            SlotRelease::Freed
        );
        assert_eq!(*slot.lock(), None);
        assert_eq!(
            release_slot(&slot, Activity::default(), all),
            SlotRelease::Empty
        );
        // Нужная модель остаётся.
        *slot.lock() = Some(8);
        assert_eq!(
            release_slot(&slot, Activity::default(), |_| false),
            SlotRelease::Kept
        );
        assert_eq!(*slot.lock(), Some(8));
    }

    /// Финал фразы A ещё в полёте, а фраза B уже сняла `cancel_active`:
    /// модель нельзя освобождать между ensure_* и повторным lock() финала A.
    #[test]
    fn model_slot_is_kept_while_an_older_final_is_in_flight() {
        let queue = Arc::new(FinalQueue::default());
        let slot = Mutex::new(Some(7u8));
        let ticket = FinalQueue::enter(&queue, 1);
        let activity = Activity::from_parts(false, false, false, &queue);
        assert_eq!(release_slot(&slot, activity, |_| true), SlotRelease::Busy);
        assert_eq!(*slot.lock(), Some(7));
        drop(ticket);
        let activity = Activity::from_parts(false, false, false, &queue);
        assert_eq!(release_slot(&slot, activity, |_| true), SlotRelease::Freed);
    }

    #[test]
    fn needed_models_follow_language() {
        let s = |language: &str| Settings {
            language: language.into(),
            ..Settings::default()
        };
        let only = |gigaam, parakeet| NeededModels { gigaam, parakeet };
        assert_eq!(needed_models(&s("ru"), true), only(true, false));
        assert_eq!(needed_models(&s("en"), true), only(false, true));
        assert_eq!(needed_models(&s("en"), false), only(true, false));
        assert_eq!(needed_models(&s("auto"), true), only(true, true));
        assert_eq!(needed_models(&s("auto"), false), only(true, false));
    }

    #[test]
    fn models_in_use_marks_only_what_current_settings_need() {
        use crate::models::{GigaVariant, GIGAAM_FP32_NAME, GIGAAM_NAME, PARAKEET_NAME};
        let auto = Settings {
            language: "auto".into(),
            ..Settings::default()
        };
        let used = models_in_use(&auto, true, Some(GigaVariant::Fp32));
        assert!(used.contains(GIGAAM_FP32_NAME));
        assert!(
            !used.contains(GIGAAM_NAME),
            "int8 при готовой fp32 не нужна"
        );
        assert!(used.contains(PARAKEET_NAME));

        let ru = Settings {
            language: "ru".into(),
            ..auto
        };
        let used = models_in_use(&ru, true, Some(GigaVariant::Int8));
        assert_eq!(used.len(), 1);
        assert!(used.contains(GIGAAM_NAME));
        assert!(models_in_use(&ru, true, None).is_empty());
    }

    /// Первая диктовка после выгрузки (D-053): модель грузится в фоне с начала
    /// записи, финал ждёт её на том же замке и распознаёт весь буфер - текст
    /// совпадает с распознанным до выгрузки.
    #[test]
    #[ignore = "requires fp32 GigaAM and private dataset in VOXFLOW_TEST_DATA_DIR"]
    fn unloaded_model_reloads_for_next_dictation_without_losing_audio() {
        let data = std::path::PathBuf::from(std::env::var("VOXFLOW_TEST_DATA_DIR").unwrap());
        let dir = data.join("models").join(crate::gigaam::GIGAAM_FP32_DIR);
        let wav = std::fs::read_dir(data.join("dataset"))
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .find(|p| {
                hound::WavReader::open(p).is_ok_and(|r| {
                    let sec = r.duration() as f32 / r.spec().sample_rate as f32;
                    r.spec().sample_rate == 16000 && (6.0..=12.0).contains(&sec)
                })
            })
            .expect("запись 6-12 с");
        let r = hound::WavReader::open(&wav).unwrap();
        let max = (1i64 << (r.spec().bits_per_sample - 1)) as f32;
        let audio: Vec<f32> = r
            .into_samples::<i32>()
            .map(|x| x.unwrap_or(0) as f32 / max)
            .collect();
        let load =
            move || crate::gigaam::GigaAm::load_files(&dir, 4, &crate::gigaam::FP32_FILES).unwrap();
        let loader_load = load.clone();
        let slot = Arc::new(Mutex::new(Some(load())));
        let before = slot.lock().as_mut().unwrap().transcribe(&audio).unwrap();
        assert!(!before.trim().is_empty());
        assert_eq!(
            release_slot(&slot, Activity::default(), |_| true),
            SlotRelease::Freed
        );
        // Start: загрузка в фоне под замком слота, как ensure_gigaam.
        let loader_slot = Arc::clone(&slot);
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let loader = std::thread::spawn(move || {
            let mut g = loader_slot.lock();
            locked_tx.send(()).unwrap();
            *g = Some(loader_load());
        });
        locked_rx.recv().unwrap();
        // Человек говорит, пока модель грузится: весь буфер копится.
        let recorded = audio.clone();
        // Финал: тот же замок, ждёт готовности модели.
        let after = slot
            .lock()
            .as_mut()
            .expect("модель загружена к финалу")
            .transcribe(&recorded)
            .unwrap();
        loader.join().unwrap();
        assert_eq!(after, before);
    }

    /// Регрессия фикса «финал не отбрасывается»: второй финал готов раньше
    /// первого, но вставки идут строго 1, 2.
    #[test]
    fn finals_are_inserted_in_generation_order() {
        let queue = Arc::new(FinalQueue::default());
        let t1 = FinalQueue::enter(&queue, 1);
        let t2 = FinalQueue::enter(&queue, 2);
        let order = Arc::new(Mutex::new(Vec::new()));
        let (q2, o2) = (Arc::clone(&queue), Arc::clone(&order));
        let second = std::thread::spawn(move || {
            q2.wait_turn(2, Duration::from_secs(5));
            o2.lock().push(2);
            drop(t2);
        });
        std::thread::sleep(Duration::from_millis(100));
        queue.wait_turn(1, Duration::from_secs(5));
        order.lock().push(1);
        drop(t1);
        second.join().unwrap();
        assert_eq!(*order.lock(), vec![1, 2]);
    }

    /// Печать превью нового поколения в поле ждёт хода: пока финал прошлой фразы
    /// не вставлен, курсор должен стоять за её черновиком. Проверка не блокирует
    /// петлю превью, поэтому плашка рисует текст без задержки.
    #[test]
    fn preview_typing_waits_for_the_previous_final_without_blocking() {
        let queue = Arc::new(FinalQueue::default());
        let now = Instant::now();
        let previous = FinalQueue::enter(&queue, 1);

        let started = Instant::now();
        assert!(!queue.preview_turn(2, &BTreeSet::new(), now, FINAL_ORDER_TIMEOUT));
        assert!(started.elapsed() < Duration::from_millis(50));
        // Финал прошлой фразы вставлен (или упал): ход нового поколения.
        drop(previous);
        assert!(queue.preview_turn(2, &BTreeSet::new(), now, FINAL_ORDER_TIMEOUT));
        // Первой фразе ждать нечего.
        assert!(queue.preview_turn(1, &BTreeSet::new(), now, FINAL_ORDER_TIMEOUT));
    }

    /// Финал прошлой фразы завис: через FINAL_ORDER_TIMEOUT печать идёт без него.
    #[test]
    fn preview_typing_goes_ahead_after_the_final_order_timeout() {
        let queue = Arc::new(FinalQueue::default());
        let _hung = FinalQueue::enter(&queue, 1);
        let t0 = Instant::now();

        assert!(!queue.preview_turn(2, &BTreeSet::new(), t0, FINAL_ORDER_TIMEOUT));
        assert!(!queue.preview_turn(
            2,
            &BTreeSet::new(),
            t0 + Duration::from_secs(14),
            FINAL_ORDER_TIMEOUT
        ));
        assert!(queue.preview_turn(
            2,
            &BTreeSet::new(),
            t0 + Duration::from_secs(15),
            FINAL_ORDER_TIMEOUT
        ));
    }

    /// Esc отменил финал 1: новое поколение его не ждёт.
    #[test]
    fn preview_typing_does_not_wait_for_a_final_cancelled_by_escape() {
        let queue = Arc::new(FinalQueue::default());
        let _cancelled = FinalQueue::enter(&queue, 1);
        let _live = FinalQueue::enter(&queue, 2);

        let cancelled = BTreeSet::from([1]);
        // Финал 2 жив и держит очередь для 3; финал 1 отменён и не держит для 2.
        assert!(!queue.preview_turn(3, &cancelled, Instant::now(), FINAL_ORDER_TIMEOUT));
        assert!(queue.preview_turn(2, &cancelled, Instant::now(), FINAL_ORDER_TIMEOUT));
    }

    /// Модель поля ввода: текст и курсор. `reconcile` повторяет контракт
    /// `inject::inject_incremental`: снимает Backspace несовпавший хвост `prev` и
    /// печатает остаток `next` ПЕРЕД курсором, поэтому верен, только если курсор
    /// стоит сразу за `prev`.
    #[derive(Default)]
    struct FieldModel {
        text: Vec<char>,
        cursor: usize,
    }

    impl FieldModel {
        fn reconcile(&mut self, prev: &str, next: &str) {
            let prev: Vec<char> = prev.chars().collect();
            let next: Vec<char> = next.chars().collect();
            assert!(
                self.cursor >= prev.len()
                    && self.text[self.cursor - prev.len()..self.cursor] == prev[..],
                "курсор не стоит сразу за черновиком {prev:?}: поле {:?}",
                self.text.iter().collect::<String>()
            );
            let common = prev.iter().zip(&next).take_while(|(a, b)| a == b).count();
            let backspaces = prev.len() - common;
            self.text.drain(self.cursor - backspaces..self.cursor);
            self.cursor -= backspaces;
            for ch in &next[common..] {
                self.text.insert(self.cursor, *ch);
                self.cursor += 1;
            }
        }

        fn as_string(&self) -> String {
            self.text.iter().collect()
        }
    }

    /// Тик петли превью поколения `gen`: печатает в поле, только когда настал ход.
    fn preview_tick(
        field: &mut FieldModel,
        queue: &FinalQueue,
        gen: u64,
        live: &LiveState,
        text: &str,
    ) {
        if queue.preview_turn(gen, &BTreeSet::new(), Instant::now(), FINAL_ORDER_TIMEOUT) {
            let prev = live.injected.lock().clone();
            field.reconcile(&prev, text);
            *live.injected.lock() = text.to_string();
        }
    }

    /// Вставка финала поколения `gen`: решение «нужен ли» и владение токеном
    /// черновика - настоящие, дифф уходит в модель поля. Возвращает, вставлен ли.
    fn commit_final(
        field: &mut FieldModel,
        slot: &mut PendingLiveDrafts,
        current: u64,
        gen: u64,
        cancelled: &BTreeSet<u64>,
        text: &str,
    ) -> bool {
        if !final_still_wanted(current, gen, cancelled) {
            return false;
        }
        let Some(pending) = take_pending_live_draft_from_slot(slot, gen) else {
            return false;
        };
        let prev = pending.live.injected.lock().clone();
        field.reconcile(&prev, text);
        *pending.live.injected.lock() = text.to_string();
        true
    }

    /// История 5/7/10. Это МОДЕЛЬ коммита: поле - `FieldModel`, а продакшен-швы
    /// настоящие (`final_still_wanted`, `claim_orphaned_draft_at_start`, ход
    /// `preview_turn`, владение токеном через `take_pending_live_draft_from_slot`).
    /// «Ровно один раз» держит токен: забрать его можно один раз, второй финал
    /// того же поколения не находит токена и ничего не вставляет.
    /// История 5/7/10: хоткей нажат, пока финал первой фразы ещё считается. В поле
    /// обе фразы, по порядку, по одному разу; новая не печатается раньше хода.
    #[test]
    fn a_slow_first_final_and_a_second_phrase_both_land_in_order_once() {
        let queue = Arc::new(FinalQueue::default());
        let mut slot = PendingLiveDrafts::new();
        let mut field = FieldModel::default();

        // Фраза 1: черновик напечатан, Stop, финал ушёл считаться.
        let live1 = live_state_with_draft("always", "");
        preview_tick(&mut field, &queue, 1, &live1, "привет");
        slot.insert(
            1,
            PendingLiveDraft {
                live: live1.clone(),
            },
        );
        let ticket1 = FinalQueue::enter(&queue, 1);

        // Хоткей новой фразы: черновик 1 не стирается.
        let claimed = claim_orphaned_draft_at_start(&mut slot, 1, queue.in_flight(1));
        assert!(claimed.is_none());
        assert_eq!(field.as_string(), "привет");

        // Новая фраза слышна, но в поле не печатается, пока финал 1 не вставлен.
        let live2 = live_state_with_draft("always", "");
        preview_tick(&mut field, &queue, 2, &live2, " как дела");
        assert_eq!(field.as_string(), "привет");
        assert_eq!(*live2.injected.lock(), "");

        // Финал 1 вставлен дифом от черновика: курсор стоял сразу за ним.
        assert!(commit_final(
            &mut field,
            &mut slot,
            2,
            1,
            &BTreeSet::new(),
            "Привет."
        ));
        drop(ticket1);
        assert_eq!(field.as_string(), "Привет.");

        // Ход нового поколения: превью печатается следом, потом его финал.
        preview_tick(&mut field, &queue, 2, &live2, " как дела");
        assert_eq!(field.as_string(), "Привет. как дела");
        slot.insert(
            2,
            PendingLiveDraft {
                live: live2.clone(),
            },
        );
        let ticket2 = FinalQueue::enter(&queue, 2);
        assert!(commit_final(
            &mut field,
            &mut slot,
            2,
            2,
            &BTreeSet::new(),
            " Как дела?"
        ));
        drop(ticket2);

        assert_eq!(field.as_string(), "Привет. Как дела?");
        assert_eq!(field.cursor, field.text.len());
        // Повторная вставка того же поколения (второй поток финала) ничего не добавляет.
        assert!(!commit_final(
            &mut field,
            &mut slot,
            2,
            1,
            &BTreeSet::new(),
            "Привет."
        ));
        assert!(!commit_final(
            &mut field,
            &mut slot,
            2,
            2,
            &BTreeSet::new(),
            " Как дела?"
        ));
        assert_eq!(field.as_string(), "Привет. Как дела?");
    }

    /// История 9: финал прошлой фразы упал, а новая фраза уже началась. Черновик
    /// остаётся в поле как есть, новая фраза печатается следом.
    #[test]
    fn a_failed_final_keeps_its_draft_and_the_next_phrase_follows() {
        let queue = Arc::new(FinalQueue::default());
        let slot = Mutex::new(PendingLiveDrafts::new());
        let activity = Mutex::new(());
        let mut field = FieldModel::default();

        let live1 = live_state_with_draft("always", "");
        preview_tick(&mut field, &queue, 1, &live1, "привет мир");
        slot.lock().insert(1, PendingLiveDraft { live: live1 });
        let ticket1 = FinalQueue::enter(&queue, 1);
        let live2 = live_state_with_draft("always", "");
        preview_tick(&mut field, &queue, 2, &live2, " как дела");
        assert_eq!(field.as_string(), "привет мир");

        // Финал 1 упал: поток закончился, ничего не вставив.
        release_final(&activity, &slot, ticket1, 1);

        assert!(
            slot.lock().is_empty(),
            "no stale token may outlive the final"
        );
        assert_eq!(field.as_string(), "привет мир");
        preview_tick(&mut field, &queue, 2, &live2, " как дела");
        assert_eq!(field.as_string(), "привет мир как дела");
    }

    /// Условие ревью 2: исход «финал упал» не зависит от порядка между концом
    /// финала и Start. Start держит замок коммита, `release_final` берёт тот же
    /// замок, поэтому Start видит либо «финал в полёте, токен на месте», либо
    /// «ни финала, ни токена»: в обоих случаях черновик упавшего финала цел.
    #[test]
    fn a_failed_final_keeps_its_draft_whichever_comes_first_final_end_or_start() {
        // Start первым: финал ещё в полёте.
        let queue = Arc::new(FinalQueue::default());
        let slot = Arc::new(Mutex::new(pending_slot(1, "always", "черновик")));
        let activity = Arc::new(Mutex::new(()));
        let ticket = FinalQueue::enter(&queue, 1);
        let start_first = {
            let held = activity.lock();
            // Поток финала уже просится освободить место, но Start держит замок.
            let (a, sl) = (Arc::clone(&activity), Arc::clone(&slot));
            let (started_tx, started_rx) = std::sync::mpsc::channel();
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            let end = std::thread::spawn(move || {
                started_tx.send(()).unwrap();
                release_final(&a, &sl, ticket, 1);
                done_tx.send(()).unwrap();
            });
            started_rx.recv().unwrap();
            // Конец финала не может завершиться, пока Start держит замок.
            assert!(done_rx.recv_timeout(Duration::from_millis(50)).is_err());
            // Пока Start держит замок, он видит финал в полёте и его токен.
            assert!(
                queue.in_flight(1),
                "the end of the final must wait for the lock"
            );
            assert!(slot.lock().contains_key(&1));
            let claimed = claim_orphaned_draft_at_start(&mut slot.lock(), 1, queue.in_flight(1));
            drop(held);
            end.join().unwrap();
            claimed
        };
        assert!(
            start_first.is_none(),
            "Start must not erase a draft of a final in flight"
        );
        assert!(
            slot.lock().is_empty(),
            "the ended final retires its own token"
        );

        // Финал закончился первым: Start не находит ни билета, ни токена.
        let queue = Arc::new(FinalQueue::default());
        let slot = Mutex::new(pending_slot(1, "always", "черновик"));
        let ticket = FinalQueue::enter(&queue, 1);
        release_final(&activity, &slot, ticket, 1);
        let claimed = claim_orphaned_draft_at_start(&mut slot.lock(), 1, queue.in_flight(1));
        assert!(claimed.is_none(), "nothing left for Start to erase");
    }

    /// Условие ревью 1 (истории 8 и 3): Esc на фразе 3 отменяет только поколение 3.
    /// Финалы фраз 1 и 2, уже в полёте, нужны и вставляются; токены их
    /// черновиков остаются на местах, чтобы финал продиффил от них.
    #[test]
    fn escape_cancels_only_its_own_phrase_and_earlier_finals_still_insert() {
        let queue = Arc::new(FinalQueue::default());
        let mut slot = pending_slot(1, "always", "первый");
        for (g, t) in [(2, "второй"), (3, "третий")] {
            slot.insert(
                g,
                PendingLiveDraft {
                    live: live_state_with_draft("always", t),
                },
            );
        }
        let _t1 = FinalQueue::enter(&queue, 1);
        let _t2 = FinalQueue::enter(&queue, 2);
        let _t3 = FinalQueue::enter(&queue, 3);
        let mut cancelled = BTreeSet::new();

        // Esc, когда фраза 3 - текущая.
        let erased = cancel_generation(&mut slot, &mut cancelled, 3).expect("draft of phrase 3");
        assert_eq!(*erased.live.injected.lock(), "третий");

        assert!(slot.contains_key(&1) && slot.contains_key(&2) && !slot.contains_key(&3));
        // Gen после Esc = 4: финал 3 отменён, финалы 1 и 2 нужны.
        assert!(!final_still_wanted(4, 3, &cancelled));
        assert!(final_still_wanted(4, 2, &cancelled));
        assert!(final_still_wanted(4, 1, &cancelled));
        // Фраза 4, начатая после Esc, и её финал не отменены; печатать она будет
        // после финалов 1 и 2, а отменённый 3 её не держит.
        assert!(final_still_wanted(4, 4, &cancelled));
        assert!(!queue.preview_turn(4, &cancelled, Instant::now(), FINAL_ORDER_TIMEOUT));
        drop(_t1);
        drop(_t2);
        assert!(queue.preview_turn(4, &cancelled, Instant::now(), FINAL_ORDER_TIMEOUT));
    }

    fn gate_for(queue: &Arc<FinalQueue>, gen: u64) -> PreviewGate {
        PreviewGate {
            queue: Arc::clone(queue),
            cancelled: CancelledGens::default(),
            gen,
        }
    }

    /// Записывает, что сведение попыталось напечатать (вместо настоящих клавиш).
    fn recording_reconcile(
        log: &Mutex<Vec<(String, String)>>,
    ) -> impl Fn(&str, &str) -> anyhow::Result<()> + '_ {
        move |prev, next| {
            log.lock().push((prev.to_string(), next.to_string()));
            Ok(())
        }
    }

    /// Условие ревью 3 (always): пока финал прошлой фразы в полёте, тик ничего не
    /// печатает и не трогает журнал напечатанного; с ходом очереди печатает.
    #[test]
    fn live_field_always_types_nothing_until_the_previous_final_is_done() {
        let queue = Arc::new(FinalQueue::default());
        let previous = FinalQueue::enter(&queue, 1);
        let gate = gate_for(&queue, 2);
        let (inject_lock, stop) = (Mutex::new(()), AtomicBool::new(false));
        let injected = Mutex::new(String::new());
        let field = LiveField {
            gate: &gate,
            inject_lock: &inject_lock,
            stop: &stop,
            injected: &injected,
        };
        let log = Mutex::new(Vec::new());

        let out = live_field_always(&field, "привет", &|| true, &recording_reconcile(&log));
        assert_eq!(out, FieldTyping::Waiting);
        assert!(log.lock().is_empty(), "the field must stay untouched");
        assert_eq!(*injected.lock(), "");

        drop(previous);
        let out = live_field_always(&field, "привет", &|| true, &recording_reconcile(&log));
        assert_eq!(out, FieldTyping::Done);
        assert_eq!(*log.lock(), [(String::new(), "привет".to_string())]);
        assert_eq!(*injected.lock(), "привет");
    }

    /// Условие ревью 3 (auto): то же для committed-префикса.
    #[test]
    fn live_field_auto_types_nothing_until_the_previous_final_is_done() {
        let queue = Arc::new(FinalQueue::default());
        let previous = FinalQueue::enter(&queue, 1);
        let gate = gate_for(&queue, 2);
        let (inject_lock, stop) = (Mutex::new(()), AtomicBool::new(false));
        let committed = Mutex::new(String::new());
        let field = LiveField {
            gate: &gate,
            inject_lock: &inject_lock,
            stop: &stop,
            injected: &committed,
        };
        let log = Mutex::new(Vec::new());

        let out = live_field_auto(&field, "привет", &|| true, &recording_reconcile(&log));
        assert_eq!(out, FieldTyping::Waiting);
        assert!(log.lock().is_empty(), "the field must stay untouched");
        assert_eq!(*committed.lock(), "");

        drop(previous);
        let out = live_field_auto(&field, "привет", &|| true, &recording_reconcile(&log));
        assert_eq!(out, FieldTyping::Done);
        assert_eq!(*log.lock(), [(String::new(), "привет".to_string())]);
        assert_eq!(*committed.lock(), "привет");
    }

    /// Режим «never» ведёт себя как в 2.2.0: токена черновика нет (в поле ничего не
    /// печатается), поэтому ждать нечего, а финал фразы, вытесненной новым Start,
    /// нужен и вставляется. Esc отменяет в never тоже только свою фразу.
    #[test]
    fn never_mode_has_no_draft_token_and_its_superseded_final_is_inserted() {
        assert!(!draft_token_mode("never"));
        assert!(draft_token_mode("always") && draft_token_mode("auto"));
        // Фраза 1 в never: Stop, финал считается; хоткей фразы 2: gen = 2.
        assert!(final_still_wanted(2, 1, &BTreeSet::new()));
        // Esc на фразе 2: токена нет, чужой финал 1 не отменён.
        let mut slot = PendingLiveDrafts::new();
        let mut cancelled = BTreeSet::new();
        assert!(cancel_generation(&mut slot, &mut cancelled, 2).is_none());
        assert!(final_still_wanted(3, 1, &cancelled));
    }

    #[test]
    fn a_hung_earlier_final_does_not_block_forever() {
        let queue = Arc::new(FinalQueue::default());
        let _hung = FinalQueue::enter(&queue, 1);
        let started = Instant::now();
        queue.wait_turn(2, Duration::from_millis(50));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    /// Регрессия: паника в финале убивала поток, `idle` не приходил, и плашка
    /// висела в «распознаю» до перезапуска.
    #[test]
    fn a_panic_in_the_final_thread_is_contained() {
        assert_eq!(run_guarded("t", || 7), Some(7));
        assert_eq!(run_guarded("t", || -> u8 { panic!("boom") }), None);
    }

    #[test]
    fn stale_generation_is_rejected_before_expensive_fallbacks() {
        assert!(generation_is_current(9, 9));
        assert!(!generation_is_current(10, 9));
    }

    /// Регрессия: новое нажатие хоткея, пока предыдущая фраза ещё распознаётся,
    /// выбрасывало её целиком (debug.log: «поколение устарело ... вставку
    /// пропускаем» при asr=4026мс). Теперь отменяет только Esc - в любом режиме
    /// потока, включая живую печать always/auto.
    #[test]
    fn next_hotkey_press_does_not_drop_the_previous_final() {
        let none = BTreeSet::new();
        // Старт поколения 10 поверх финала 9; Esc ещё не нажимали.
        assert!(final_still_wanted(10, 9, &none));
        // Esc в поколении 9 отменил его финал.
        assert!(!final_still_wanted(10, 9, &BTreeSet::from([9])));
        // Финал, начавшийся после Esc, нужен.
        assert!(final_still_wanted(11, 10, &BTreeSet::from([9])));
        // Текущее поколение нужно всегда.
        assert!(final_still_wanted(9, 9, &none));
    }

    #[test]
    fn macos_capture_requires_insertion_permission() {
        assert!(insertion_permission_blocks_capture(true, false));
        assert!(!insertion_permission_blocks_capture(true, true));
        assert!(!insertion_permission_blocks_capture(false, false));
    }

    #[test]
    fn quick_double_tap_candidate_does_not_flash_false_norecog() {
        assert!(!should_emit_norecog(0));
        assert!(!should_emit_norecog(180));
        assert!(!should_emit_norecog(499));
        assert!(should_emit_norecog(500));
    }

    #[test]
    fn busy_partial_never_blocks_the_next_engine_command() {
        let join = std::thread::spawn(|| std::thread::sleep(Duration::from_millis(200)));
        let started = Instant::now();
        finish_partial_without_blocking(join, PartialKind::Local);
        assert!(started.elapsed() < Duration::from_millis(50));
    }

    #[test]
    fn stenographer_prompt_keeps_unfinished_ending_rule() {
        assert!(crate::ollama::SYSTEM_PROMPT.contains("Окончание записи"));
        assert!(crate::ollama::SYSTEM_PROMPT.contains("Грамматически незавершённую"));
    }
}

fn load_corrections(conn: &Connection) -> Vec<postprocess::Correction> {
    let mut out = Vec::new();
    if let Ok(mut stmt) = conn.prepare("SELECT wrong, right FROM corrections ORDER BY hits DESC") {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok(postprocess::Correction {
                wrong: r.get(0)?,
                right: r.get(1)?,
            })
        }) {
            // Мусор, выученный до D-068, в базе остаётся, но не применяется.
            out.extend(
                rows.flatten()
                    .filter(|c| learned_pair_plausible(&c.wrong, &c.right)),
            );
        }
    }
    out
}

fn compact_instruction_source(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace(['“', '”', '«', '»'], "\"")
}

fn clamp_chars(value: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in value.chars().enumerate() {
        if idx >= max_chars {
            break;
        }
        out.push(ch);
    }
    out
}

fn one_line_instruction(value: &str) -> String {
    clamp_chars(&compact_instruction_source(value), 1800)
}

fn target_matches_memory(memory: &DictationMemory, actx: &crate::app_context::AppContext) -> bool {
    memory
        .target_fp
        .as_ref()
        .map(|target| {
            let same_window = if !target.window_id.is_empty() && !actx.window_id.is_empty() {
                target.exe == actx.exe && target.window_id == actx.window_id
            } else {
                target.exe == actx.exe && target.title == actx.title
            };
            same_window && !actx.field_id.is_empty() && target.field_id == actx.field_id
        })
        .unwrap_or(false)
}

fn dictation_memory_target(actx: &crate::app_context::AppContext) -> Option<DictationMemoryTarget> {
    if actx.field_id.trim().is_empty() {
        return None;
    }
    Some(DictationMemoryTarget {
        exe: actx.exe.clone(),
        title: actx.title.clone(),
        window_id: actx.window_id.clone(),
        field_id: actx.field_id.clone(),
    })
}

fn visible_previous_context_tail(
    actx: &crate::app_context::AppContext,
    field_before_dictation: &str,
    live_inserted: bool,
) -> Option<String> {
    if live_inserted {
        let previous = field_before_dictation.trim();
        if previous.is_empty() {
            None
        } else {
            Some(sentence_context_tail(field_before_dictation, 600))
        }
    } else {
        actx.focused_text_tail(600)
    }
}

fn last_dictation_context(
    ctx: &EngineCtx,
    actx: &crate::app_context::AppContext,
) -> Option<String> {
    let memory = ctx.dictation_memory.lock();
    if !target_matches_memory(&memory, actx) {
        return None;
    }
    memory.recent.back().map(dictation_memory_item_context)
}

fn dictation_memory_item_context(item: &DictationMemoryItem) -> String {
    let mut context = item.text.clone();
    if item.hard_boundary && !context.ends_with('\n') {
        context.push('\n');
    }
    context
}

fn previous_context_with_memory_boundary(
    ctx: &EngineCtx,
    actx: &crate::app_context::AppContext,
    visible: Option<String>,
) -> Option<String> {
    let memory = ctx.dictation_memory.lock();
    previous_context_with_memory_boundary_in(&memory, actx, visible)
}

fn previous_context_with_memory_boundary_in(
    memory: &DictationMemory,
    actx: &crate::app_context::AppContext,
    visible: Option<String>,
) -> Option<String> {
    if !target_matches_memory(memory, actx) {
        return visible;
    }
    let Some(last) = memory.recent.back() else {
        return visible;
    };
    match visible {
        Some(mut current) => {
            if last.hard_boundary
                && visible_tail_matches_memory_item(&current, &last.text, last.truncated_start)
                && !current.ends_with('\n')
            {
                current.push('\n');
            }
            Some(current)
        }
        None => Some(dictation_memory_item_context(last)),
    }
}

fn visible_tail_matches_memory_item(visible: &str, item: &str, truncated_start: bool) -> bool {
    let visible = compact_instruction_source(visible);
    let mut item = compact_instruction_source(item);
    if truncated_start {
        item = item.strip_prefix("...").unwrap_or(&item).to_string();
    }
    if item.is_empty() {
        return false;
    }
    if visible == item {
        return true;
    }
    let Some(prefix) = visible.strip_suffix(&item) else {
        return false;
    };
    // A complete token boundary prevents a short remembered fragment from
    // matching the ending of an unrelated word. Normal insertion before a
    // remembered phrase leaves exactly this whitespace boundary.
    truncated_start || prefix.chars().last().is_some_and(char::is_whitespace)
}

fn conversational_continuation_enabled(tone: &str) -> bool {
    matches!(tone, "" | "neutral" | "casual" | "very_casual" | "work")
}

fn should_preserve_unfinished_ending(
    settings: &Settings,
    tone: &str,
    is_exact_snippet: bool,
) -> bool {
    settings.auto_punct
        && !settings.verbatim
        && !is_exact_snippet
        && !matches!(tone, "code" | "verbatim")
}

fn continue_from_previous_context(text: &str, previous: Option<&str>, tone: &str) -> String {
    let Some(raw_prev) = previous.filter(|v| !v.trim().is_empty()) else {
        return text.to_string();
    };
    // Check the original tail before trimming it. A user-requested newline is
    // a hard boundary and must not disappear on the way into the continuation
    // detector.
    if previous_context_is_closed(raw_prev) {
        // Модель с контекстом поля изредка начинает новое предложение с маленькой (D-065).
        return if matches!(tone, "code" | "verbatim") {
            text.to_string()
        } else {
            upper_first_word(text)
        };
    }
    let prev = raw_prev.trim();
    let grammatically_open = postprocess::looks_unfinished_utterance(prev);
    if matches!(tone, "code" | "verbatim")
        || (!grammatically_open && !conversational_continuation_enabled(tone))
    {
        return text.to_string();
    }
    let next = if grammatically_open {
        // A high-confidence open clause may resume with any ordinary word, not
        // only a connective such as "и"/"потому что". The ASR capitalizes each
        // recording independently. Preserve it after a preposition because the
        // next word may be a proper name ("в" + "Москву").
        if postprocess::continuation_may_start_with_proper_name(prev, text) {
            text.trim_start().to_string()
        } else {
            lower_first_alphabetic(text.trim_start())
        }
    } else {
        let Some(next) = lower_if_continuation_start(text) else {
            return text.to_string();
        };
        next
    };
    if next
        .chars()
        .next()
        .map(|c| c.is_ascii_punctuation() || c.is_whitespace())
        .unwrap_or(false)
    {
        next
    } else {
        format!(" {next}")
    }
}

fn previous_context_is_closed(text: &str) -> bool {
    // A user-requested newline is an explicit boundary. Ignore only spaces and
    // tabs here so the newline is not erased before the check.
    if text.trim_end_matches([' ', '\t', '\r']).ends_with('\n') {
        return true;
    }
    let terminal = text
        .trim_end()
        .chars()
        .rev()
        .find(|c| !matches!(c, '"' | '\'' | ')' | ']' | '}' | '»' | '”'))
        .filter(|c| !c.is_whitespace());
    match terminal {
        Some('?' | '!') => true,
        // Ellipsis is an open pause. A single/full stop closes only a phrase
        // whose words are not themselves a high-confidence dangling clause.
        Some('.') => !postprocess::looks_unfinished_utterance(text),
        Some('…') => !postprocess::looks_unfinished_utterance(text),
        _ => false,
    }
}

fn compact_context_tail(value: &str, max_chars: usize) -> String {
    let compact = compact_instruction_source(value);
    let len = compact.chars().count();
    if len <= max_chars {
        return compact;
    }
    let mut tail: String = compact
        .chars()
        .rev()
        .take(max_chars)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    tail = tail
        .trim_start_matches(|c: char| {
            c.is_whitespace() || matches!(c, ',' | ';' | ':' | '-' | '—' | '–')
        })
        .to_string();
    format!("...{tail}")
}

fn sentence_context_tail(value: &str, max_chars: usize) -> String {
    let terminal_newline = value.trim_end_matches([' ', '\t', '\r']).ends_with('\n');
    let mut tail = compact_context_tail(value, max_chars);
    if terminal_newline && !tail.ends_with('\n') {
        tail.push('\n');
    }
    tail
}

fn merge_context_summary(current: &str, old: &str) -> String {
    let merged = if current.trim().is_empty() {
        old.to_string()
    } else {
        format!("{current} {old}")
    };
    compact_context_tail(&merged, DICTATION_CONTEXT_SUMMARY_CHARS)
}

fn recent_context_len(recent: &VecDeque<DictationMemoryItem>) -> usize {
    recent.iter().map(|v| v.text.chars().count()).sum()
}

fn remember_dictation_context(
    ctx: &EngineCtx,
    actx: &crate::app_context::AppContext,
    text: &str,
    explicit_terminal: bool,
) {
    let mut memory = ctx.dictation_memory.lock();
    remember_dictation_context_in(&mut memory, actx, text, explicit_terminal);
}

fn remember_dictation_context_in(
    memory: &mut DictationMemory,
    actx: &crate::app_context::AppContext,
    text: &str,
    explicit_terminal: bool,
) {
    let compact = sentence_context_tail(text, DICTATION_CONTEXT_ITEM_CHARS);
    if compact.is_empty() {
        return;
    }

    let Some(target_fp) = dictation_memory_target(actx) else {
        // Without a stable field identifier, reusing hidden memory in another
        // empty control of the same window can leak sentence context. The
        // visible focused-field tail remains the safe continuation source.
        memory.target_fp = None;
        memory.summary.clear();
        memory.recent.clear();
        return;
    };
    if memory.target_fp.as_ref() != Some(&target_fp) {
        memory.target_fp = Some(target_fp);
        memory.summary.clear();
        memory.recent.clear();
    }

    let hard_boundary = compact.ends_with('\n') || explicit_terminal;
    let truncated_start =
        compact_instruction_source(text).chars().count() > DICTATION_CONTEXT_ITEM_CHARS;
    memory.recent.push_back(DictationMemoryItem {
        text: compact,
        hard_boundary,
        truncated_start,
    });
    while memory.recent.len() > DICTATION_CONTEXT_RECENT_LIMIT
        || recent_context_len(&memory.recent) > DICTATION_CONTEXT_RECENT_CHARS
    {
        let Some(old) = memory.recent.pop_front() else {
            break;
        };
        memory.summary = merge_context_summary(&memory.summary, &old.text);
    }
}

/// Видимая часть окружения. Вынесена отдельно от памяти диктовок, чтобы
/// проверяться юнит-тестом без живого [`EngineCtx`].
fn rewrite_context_visible_parts(
    actx: &crate::app_context::AppContext,
    current_document: Option<&str>,
    field_before_dictation: &str,
    live_inserted: bool,
) -> Vec<String> {
    let mut parts = Vec::new();
    if let Some(doc) = current_document.map(str::trim).filter(|v| !v.is_empty()) {
        parts.push(format!(
            "Готовый/выделенный текст для правки: {}",
            compact_context_tail(doc, 1200)
        ));
        return parts;
    }

    // В live-режиме черновик диктовки УЖЕ напечатан в поле. Без вычитания он
    // попадал в [ОКРУЖЕНИЕ] вместе с [ДИКТОВКА], модель схлопывала дубль и
    // съедала начало фразы.
    if let Some(field_tail) =
        visible_previous_context_tail(actx, field_before_dictation, live_inserted)
    {
        parts.push(format!("Хвост текста в активном поле: {field_tail}"));
    }
    parts
}

fn rewrite_context_hint(
    ctx: &EngineCtx,
    actx: &crate::app_context::AppContext,
    current_document: Option<&str>,
    field_before_dictation: &str,
    live_inserted: bool,
) -> Option<String> {
    let mut parts = rewrite_context_visible_parts(
        actx,
        current_document,
        field_before_dictation,
        live_inserted,
    );

    // Видно поле - оно и есть правда: прошлые фрагменты в нём уже лежат (или
    // человек их стёр), а второй их копией модель дописывала их ещё раз.
    let memory = ctx.dictation_memory.lock();
    if parts.is_empty() && target_matches_memory(&memory, actx) {
        if !memory.summary.trim().is_empty() {
            parts.push(format!(
                "Краткая выжимка более ранней диктовки: {}",
                memory.summary
            ));
        }
        if !memory.recent.is_empty() {
            parts.push(format!(
                "Последние вставленные фрагменты: {}",
                memory
                    .recent
                    .iter()
                    .map(|v| v.text.as_str())
                    .collect::<Vec<_>>()
                    .join(" / ")
            ));
        }
    }

    if parts.is_empty() {
        None
    } else {
        // Для окружения релевантен именно ХВОСТ (текст слева от курсора), а не
        // голова: обрезаем с сохранением конца.
        Some(compact_context_tail(&parts.join("\n"), 1800))
    }
}

fn push_unique_prompt_item(
    items: &mut Vec<String>,
    seen: &mut HashSet<String>,
    value: &str,
    max_chars: usize,
) {
    let cleaned = compact_instruction_source(value);
    let cleaned = cleaned
        .trim_matches(|c: char| matches!(c, ',' | ';' | ':' | '.' | '…'))
        .trim();
    if cleaned.is_empty() {
        return;
    }

    let item = clamp_chars(cleaned, max_chars);
    let key = item.to_lowercase();
    if seen.insert(key) {
        items.push(item);
    }
}

fn build_asr_prompt(
    previous_context_tail: Option<&str>,
    dict: &[postprocess::Dict],
    snippets: &[postprocess::Snippet],
    corrections: &[postprocess::Correction],
) -> Option<String> {
    let mut parts = vec![
        "Speech recognition context only: transcribe what was said, preserve Russian/English/other language switches, do not rewrite. Recording stop is not necessarily a sentence boundary: do not add a final period when the utterance is grammatically unfinished.".to_string(),
    ];

    if let Some(raw_previous) = previous_context_tail.filter(|value| !value.trim().is_empty()) {
        let terminal_newline = raw_previous
            .trim_end_matches([' ', '\t', '\r'])
            .ends_with('\n');
        let previous = raw_previous.trim();
        let tail = compact_context_tail(previous, ASR_PROMPT_PREVIOUS_CHARS);
        if terminal_newline {
            parts.push(format!(
                "Previous same-field text tail (explicit line boundary; do not merge across it): {tail}"
            ));
        } else if postprocess::looks_unfinished_utterance(previous) {
            parts.push(format!(
                "Previous same-field text tail (grammatically unfinished; current speech may continue it): {tail}"
            ));
        } else {
            parts.push(format!("Previous same-field text tail: {tail}."));
        }
    }

    let mut terms = Vec::new();
    let mut seen_terms = HashSet::new();
    for term in BUILTIN_ASR_TERMS {
        push_unique_prompt_item(&mut terms, &mut seen_terms, term, 80);
    }
    for d in dict {
        if terms.len() >= ASR_PROMPT_TERM_LIMIT {
            break;
        }
        push_unique_prompt_item(&mut terms, &mut seen_terms, &d.replacement, 80);
        if terms.len() >= ASR_PROMPT_TERM_LIMIT {
            break;
        }
        push_unique_prompt_item(&mut terms, &mut seen_terms, &d.term, 80);
    }
    if !terms.is_empty() {
        parts.push(format!(
            "Likely names and technical terms: {}.",
            terms.join(", ")
        ));
    }

    let mut snippet_triggers = Vec::new();
    let mut seen_snippets = HashSet::new();
    for sn in snippets.iter().take(ASR_PROMPT_SNIPPET_LIMIT) {
        push_unique_prompt_item(&mut snippet_triggers, &mut seen_snippets, &sn.trigger, 80);
    }
    if !snippet_triggers.is_empty() {
        parts.push(format!(
            "Possible spoken snippet triggers: {}.",
            snippet_triggers.join(", ")
        ));
    }

    let mut correction_pairs = Vec::new();
    let mut seen_corrections = HashSet::new();
    for c in corrections.iter().take(ASR_PROMPT_CORRECTION_LIMIT) {
        let wrong = compact_instruction_source(&c.wrong);
        let right = compact_instruction_source(&c.right);
        let wrong = wrong.trim();
        let right = right.trim();
        if wrong.is_empty() || right.is_empty() {
            continue;
        }
        if wrong.eq_ignore_ascii_case(right) {
            push_unique_prompt_item(&mut correction_pairs, &mut seen_corrections, right, 120);
        } else {
            push_unique_prompt_item(
                &mut correction_pairs,
                &mut seen_corrections,
                &format!("{} -> {}", wrong, right),
                140,
            );
        }
    }
    if !correction_pairs.is_empty() {
        parts.push(format!(
            "Known recognition corrections: {}.",
            correction_pairs.join("; ")
        ));
    }

    let prompt = clamp_chars(&parts.join(" "), ASR_PROMPT_MAX_CHARS);
    if prompt.trim().is_empty() {
        None
    } else {
        Some(prompt)
    }
}

fn build_smart_prompt_instruction_from_source(source: &str) -> Option<String> {
    let cleaned = compact_instruction_source(source);
    if cleaned.is_empty() {
        return None;
    }
    let style_line = if cleaned
        .chars()
        .last()
        .map(|ch| matches!(ch, '.' | '!' | '?' | '…'))
        .unwrap_or(false)
    {
        format!("Пользовательский стиль/задача: {cleaned}")
    } else {
        format!("Пользовательский стиль/задача: {cleaned}.")
    };
    Some(format!(
        "{style_line} \
         Каждую диктовку превращай в готовый печатный текст именно под эту задачу: сохрани факты, намерение и язык оригинала, убери запинки, повторы и брошенные формулировки. \
         Если диктовка звучит как задание для нейросети или разработчика, оформи её как ясный промпт: действие, контекст, требования к результату и ограничения. \
         Сбивчивые устные конструкции превращай в естественные письменные формулировки: «я объясни мне» → «Объясни мне», «а что ещё я хочу сказать» → «Также учти». \
         Сохраняй контекст соседних фраз: короткое продолжение объединяй с предыдущей мыслью и продолжай предложение; новый абзац делай только при смене темы, перечислении или явной команде. \
         Не отвечай на диктовку и не добавляй фактов от себя; меняй только форму подачи."
    ))
}

fn effective_smart_instruction(s: &Settings) -> Option<String> {
    if !s.smart_prompt_enabled {
        return None;
    }
    let direct = s.smart_prompt_instruction.trim();
    if !direct.is_empty() {
        return Some(clamp_chars(direct, 1800));
    }
    build_smart_prompt_instruction_from_source(&s.smart_prompt_source)
        .map(|v| clamp_chars(&v, 1800))
}

fn app_matches_pattern(actx: &crate::app_context::AppContext, pattern: &str) -> bool {
    let pat = pattern.trim().to_lowercase();
    if pat.is_empty() {
        return false;
    }
    actx.exe.to_lowercase().contains(&pat) || actx.title.to_lowercase().contains(&pat)
}

fn ai_prompt_rule_for_app<'a>(
    s: &'a Settings,
    actx: &crate::app_context::AppContext,
) -> Option<&'a crate::settings::AiPromptRule> {
    s.ai_prompt_rules
        .iter()
        .find(|rule| !rule.prompt.trim().is_empty() && app_matches_pattern(actx, &rule.pattern))
}

/// Правила оформления промпта для активного окна — если пересборка включена в
/// разделе «Промпты» и пользователь не задал своё правило.
///
/// Правила приходят из [`crate::prompt_rules`]: под КОНКРЕТНУЮ модель (у Opus и
/// Sonnet они разные), с подхватом обновлений вендорской документации. Какая
/// модель выбрана внутри сервиса — из настроек: заголовок окна номера модели не
/// содержит, определить автоматически нечем.
fn prompt_rebuild_rules_for_app(
    s: &Settings,
    actx: &crate::app_context::AppContext,
) -> Option<String> {
    if !s.prompt_rebuild || ai_prompt_rule_for_app(s, actx).is_some() {
        return None;
    }
    let service = crate::app_context::ai_target(&actx.exe, &actx.title)?;
    let model = crate::prompt_rules::selected_model(s, service)?;
    let rules = crate::prompt_rules::rules_for(&model);
    (!rules.trim().is_empty()).then_some(rules)
}

fn style_hint_for_prompt(tone: &str) -> Option<&'static str> {
    match tone {
        "formal" => Some("Стиль для этого приложения: формальный."),
        "casual" | "very_casual" => Some("Стиль для этого приложения: неформальный."),
        "work" => Some("Стиль для этого приложения: официальный."),
        _ => None,
    }
}

fn effective_smart_instruction_for_app(
    s: &Settings,
    actx: &crate::app_context::AppContext,
    tone: &str,
) -> (Option<String>, bool) {
    let matched_rule = ai_prompt_rule_for_app(s, actx);
    let ai_context = matched_rule.is_some() || tone == "ai";

    let mut parts = Vec::new();
    if ai_context {
        parts.push(
            "Это поле нейросети. Превращай диктовку в готовый промпт: ясное действие, контекст, требования к результату и ограничения. Не отвечай на промпт и не выполняй его.".to_string(),
        );
        if let Some(style) = style_hint_for_prompt(tone) {
            parts.push(style.to_string());
        }
    }
    if let Some(rule) = matched_rule {
        parts.push(format!(
            "Правила пользователя для этой нейросети: {}",
            one_line_instruction(&rule.prompt)
        ));
    } else if let Some(rules) = prompt_rebuild_rules_for_app(s, actx) {
        parts.push(format!("Правила оформления промпта: {rules}"));
    }
    if let Some(global) = effective_smart_instruction(s) {
        parts.push(format!(
            "Общие правила пользователя: {}",
            one_line_instruction(&global)
        ));
    }

    let instruction = if parts.is_empty() {
        None
    } else {
        Some(clamp_chars(&parts.join(" "), 1800))
    };
    (instruction, ai_context)
}

/// Пользовательский payload для системного промпта Ollama/OpenAI-compatible.
/// Для ручного/авто-профиля подставляем понятный маркер приложения, чтобы
/// системный промпт выбрал нужный workflow даже если фактический активный app
/// не похож на Gmail/Slack/ChatGPT.
fn build_voiceflow_payload(
    text: &str,
    tone: &str,
    smart_instruction: Option<&str>,
    context_hint: Option<&str>,
) -> String {
    // Имя активной программы в модель не идёт (D-046): обработка одна для всех окон.
    let app = match tone {
        "ai" => "AI prompt",
        "formal" => "Gmail",
        "work" => "Slack",
        "casual" | "very_casual" => "Telegram",
        "doc" => "Google Docs",
        "verbatim" | "code" => "VS Code",
        _ => "",
    };
    let mut payload = format!("[ПРИЛОЖЕНИЕ]: {app}\n");
    if let Some(instruction) = smart_instruction
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
    {
        payload.push_str("[ПОЛЬЗОВАТЕЛЬСКАЯ ИНСТРУКЦИЯ]: ");
        payload.push_str(&one_line_instruction(instruction));
        payload.push('\n');
    }
    if let Some(context) = context_hint.map(str::trim).filter(|v| !v.is_empty()) {
        payload.push_str("[ОКРУЖЕНИЕ]: ");
        // Хвост, а не голова: обрезка с начала выбросила бы как раз тот текст,
        // что стоит непосредственно слева от курсора.
        payload.push_str(&compact_context_tail(context, 1800));
        payload.push('\n');
        payload.push_str("[КАК ИСПОЛЬЗОВАТЬ ОКРУЖЕНИЕ]: ");
        payload.push_str(
            "используй его только для пунктуации, продолжения предложения, местоимений и стиля; не добавляй факты, которых нет в диктовке.",
        );
        payload.push('\n');
    }
    payload.push_str("[ДИКТОВКА]: ");
    payload.push_str(text);
    payload
}

struct RewriteRequest<'a> {
    actx: &'a crate::app_context::AppContext,
    text: &'a str,
    tone: &'a str,
    smart_instruction: Option<&'a str>,
    context_hint: Option<&'a str>,
    corrections: &'a [postprocess::Correction],
    force: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RewriteBackendRoute {
    Builtin,
    Gemini,
    OpenAiCompat,
    Ollama,
}

/// Рефайн идёт только в явно выбранный бэкенд. До 2.0.1 любой
/// недоступный Gemini/OpenAI-compatible незаметно падал в Ollama,
/// потому что её дефолтный localhost URL считался "configured". Это
/// запускало Qwen3 на CPU без отдельного opt-in.
fn configured_rewrite_backend(s: &Settings) -> Option<RewriteBackendRoute> {
    match s.ai_backend.as_str() {
        "builtin" if crate::local_llm::configured(s) => Some(RewriteBackendRoute::Builtin),
        "gemini" if crate::gemini::available(&s.ai_api_key) => Some(RewriteBackendRoute::Gemini),
        "openai_compat" if crate::rewrite::configured(s) => Some(RewriteBackendRoute::OpenAiCompat),
        "ollama" if crate::ollama::configured(&s.ollama_url) => Some(RewriteBackendRoute::Ollama),
        _ => None,
    }
}

/// Настроен ли бэкенд ИИ. Дешёвая проверка без сетевого запроса — чтобы
/// служебные задачи не ходили в сеть за данными, обработать которые всё равно
/// будет нечем.
pub(crate) fn rewrite_backend_configured(s: &Settings) -> bool {
    configured_rewrite_backend(s).is_some()
}

/// Один разовый запрос к бэкенду, который пользователь уже настроил.
///
/// Нужен служебным задачам вне конвейера диктовки — сейчас это пересборка
/// правил промпта из обновившейся документации ([`crate::prompt_rules`]).
/// Маршрут выбирается тем же [`configured_rewrite_backend`], поэтому проверки
/// «ключ есть», «URL настроен» не дублируются, а «бэкенд выключен» честно
/// становится ошибкой, а не молчаливым пропуском.
pub(crate) fn ask_configured_llm(s: &Settings, system: &str, user: &str) -> anyhow::Result<String> {
    let Some(route) = configured_rewrite_backend(s) else {
        return Err(anyhow::anyhow!("бэкенд ИИ не настроен"));
    };
    match route {
        RewriteBackendRoute::Builtin => crate::local_llm::refine(s, system, user),
        RewriteBackendRoute::Gemini => crate::gemini::refine(
            &s.ai_api_key,
            &s.ai_model,
            system,
            user,
            s.backend_timeout_s(false),
            s.rewrite_max_output_tokens,
        ),
        RewriteBackendRoute::OpenAiCompat => crate::rewrite::refine(s, system, user),
        RewriteBackendRoute::Ollama => crate::ollama::refine(
            &s.ollama_url,
            &s.ollama_model,
            system,
            user,
            s.backend_timeout_s(crate::net::is_loopback_base_url(&s.ollama_url)),
        ),
    }
}

/// Основа слова для сравнения содержания: нижний регистр, ё→е и обрезка до
/// первых четырёх символов (шести для латиницы), чтобы «модуль»/«модуля», «файл»/«файла» и
/// «Алиса»/«Алису» считались одним словом — иначе гард отклонял бы штатное
/// исправление окончаний. Числа сравниваем целиком: «1200» и «12» — разные
/// факты, и склеивать их нельзя.
fn rewrite_stem(token: &str) -> String {
    let normalized: String = token
        .chars()
        .flat_map(char::to_lowercase)
        .map(|c| if c == 'ё' { 'е' } else { c })
        .collect();
    if normalized.chars().all(char::is_numeric) {
        return normalized;
    }
    // Латинские термины почти не склоняются, зато часто делят префикс:
    // «open» / «openai» / «openrouter» при четырёх символах слипались бы в одну
    // основу, и склейка термина из ослышки выглядела бы как потеря слова.
    let keep = if normalized.chars().all(|c| c.is_ascii_alphabetic()) {
        6
    } else {
        4
    };
    normalized.chars().take(keep).collect()
}

fn rewrite_content_stems(value: &str) -> Vec<String> {
    value
        .to_lowercase()
        .replace('’', "'")
        .replace("cannot", "can not")
        .replace("can't", "can not")
        .replace("won't", "will not")
        .replace("shan't", "shall not")
        .replace("n't", " not")
        .split(|c: char| !c.is_alphanumeric())
        .filter(|part| !part.is_empty())
        .filter(|token| !rewrite_structural_token(token))
        .map(rewrite_stem)
        .collect()
}

/// Слова, которым разрешено появляться и исчезать: вежливые вставки, артикли,
/// речевой мусор, который модель обязана убирать по системному промпту, и
/// однобуквенные слова («и», «в», «я», латинская «I» из разорванного «Open I») —
/// их пропажа или замена не меняет смысла, а гард на них спотыкался на каждой
/// склейке термина. Однозначные числа остаются содержанием.
fn rewrite_structural_token(token: &str) -> bool {
    matches!(token, "пожалуйста" | "please" | "a" | "an" | "the")
        || (token.chars().count() == 1 && !token.chars().all(char::is_numeric))
        || postprocess::is_disposable_word(token)
}

struct RewriteGrounding {
    grounded: bool,
    recall: f64,
    lost: Vec<String>,
}

/// Асимметричная защита от ПОТЕРИ содержания: содержательные слова диктовки
/// обязаны остаться в ответе (recall по основам ≥ порога). Переформулировка,
/// смена порядка слов, исправление морфологии и пунктуации разрешены —
/// симметричное сравнение «1-в-1 и по порядку» из 2.0.x отклоняло вообще любой
/// полезный рерайт, и в поле всё равно уходил сырой текст. Раздувать текст
/// вдвое по-прежнему запрещено.
/// Обычный рерайт — правка формулировки: ответ длиннее входа вдвое означает,
/// что модель начала отвечать, а не переписывать.
const REWRITE_MAX_EXPANSION: usize = 2;
/// Пересборка в промпт (поле нейросети) легально добавляет структуру — теги,
/// критерии готовности, требуемый формат ответа. Под 2× не влезает даже
/// короткая просьба, поэтому порог выше; защита от «модель начала отвечать»
/// остаётся на recall, который здесь не ослаблен.
const PROMPT_REBUILD_MAX_EXPANSION: usize = 4;

fn rewrite_grounding(
    input: &str,
    output: &str,
    min_recall: f64,
    max_expansion: usize,
) -> RewriteGrounding {
    let input_chars = input.chars().count();
    let output_chars = output.chars().count();
    if output_chars > input_chars.saturating_mul(max_expansion).saturating_add(32) {
        return RewriteGrounding {
            grounded: false,
            recall: 0.0,
            lost: vec![format!(
                "<ответ длиннее входа: {output_chars}/{input_chars}>"
            )],
        };
    }

    let mut unique_input: Vec<String> = Vec::new();
    for stem in rewrite_content_stems(input) {
        if !unique_input.contains(&stem) {
            unique_input.push(stem);
        }
    }
    if unique_input.is_empty() {
        return RewriteGrounding {
            grounded: true,
            recall: 1.0,
            lost: Vec::new(),
        };
    }

    let present: HashSet<String> = rewrite_content_stems(output).into_iter().collect();
    let lost: Vec<String> = unique_input
        .iter()
        .filter(|stem| !present.contains(*stem))
        .cloned()
        .collect();
    // Самоисправление («в три, нет, в четыре» → «в четыре») - не потеря:
    // человек сам отказался от сказанного (D-066).
    let forgiven = superseded_stems(input, &lost, &present, unique_input.len());
    let lost: Vec<String> = lost
        .into_iter()
        .filter(|stem| !forgiven.contains(stem))
        .collect();
    // Замена ≠ потеря. Исправленная ослышка («север» → «сервер», «Open I» →
    // «OpenAI», «гости» → «Ghostty») даёт одновременно пропавшую и новую основу;
    // считать её потерей значило бы запретить модели понимать смысл — ровно
    // за этим её и зовут. Потеря — это чистое удаление: пропавших основ больше,
    // чем появившихся. Числа — факты, замена числа потерей остаётся.
    // Кредит за замену даётся, только пока хотя бы половина слов диктовки
    // осталась на месте и ответ сопоставим с диктовкой по длине: ответ, где
    // переписано всё, — это модель, которая начала отвечать, а не исправлять,
    // а в пересборке в структурный промпт новые слова — теги и заголовки,
    // и прятать за ними выпавшее слово нельзя.
    let comparable_length = output_chars
        <= input_chars
            .saturating_mul(REWRITE_MAX_EXPANSION)
            .saturating_add(32);
    let novel = if comparable_length && lost.len() * 2 <= unique_input.len() {
        present
            .iter()
            .filter(|stem| !unique_input.contains(*stem))
            .count()
    } else {
        0
    };
    let numeric_lost = lost
        .iter()
        .filter(|stem| stem.chars().all(char::is_numeric))
        .count();
    let net_lost = numeric_lost + (lost.len() - numeric_lost).saturating_sub(novel);
    let recall = 1.0 - net_lost as f64 / unique_input.len() as f64;
    RewriteGrounding {
        grounded: recall + 1e-9 >= min_recall,
        recall,
        lost,
    }
}

/// Слово диктовки для поиска самоисправлений.
struct CorrectionWord {
    bare: String,
    stem: String,
    content: bool,
    kind: FactKind,
}

/// Класс факта: замена «того же» без маркера отказа («встреча в пятницу …
/// встреча в субботу») или после связки «то есть» засчитывается, только если
/// старое и новое значение одного класса. Обычные слова класса не имеют.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FactKind {
    Number,
    Date,
    Name,
    Other,
}

/// Основы числительных (по 4 буквы, как `rewrite_stem`).
const NUMBER_STEMS: &[&str] = &[
    "один", "одна", "одно", "два", "две", "три", "четы", "пять", "шест", "семь", "восе", "девя",
    "деся", "двен", "трин", "двад", "трид", "соро", "пять", "шест", "семи", "сто", "двес", "трис",
    "четы", "тыся", "милл", "полт", "полч", "полу",
];
/// Дни, месяцы и относительные даты.
const DATE_STEMS: &[&str] = &[
    "поне", "втор", "сред", "четв", "пятн", "субб", "воск", "янва", "февр", "март", "апре", "май",
    "мая", "июнь", "июня", "июль", "июля", "авгу", "сент", "октя", "нояб", "дека", "завт", "сего",
    "вчер", "посл",
];

fn correction_words(line: &str) -> Vec<CorrectionWord> {
    let mut words = Vec::new();
    let mut sentence_start = true;
    for raw in line.split_whitespace() {
        let core = raw.trim_matches(|c: char| !c.is_alphanumeric());
        for part in core
            .split(|c: char| !c.is_alphanumeric())
            .filter(|p| !p.is_empty())
        {
            let bare = part.to_lowercase();
            let stem = rewrite_stem(&bare);
            let content = !rewrite_structural_token(&bare);
            let kind =
                if bare.chars().all(char::is_numeric) || NUMBER_STEMS.contains(&stem.as_str()) {
                    FactKind::Number
                } else if DATE_STEMS.contains(&stem.as_str()) {
                    FactKind::Date
                } else if !sentence_start && part.chars().next().is_some_and(char::is_uppercase) {
                    FactKind::Name
                } else {
                    FactKind::Other
                };
            words.push(CorrectionWord {
                bare,
                stem,
                content,
                kind,
            });
            sentence_start = false;
        }
        sentence_start = raw.ends_with(['.', '!', '?']);
    }
    words
}

/// Маркер отказа от сказанного на позиции `i`: (длина, нужен ли тот же класс
/// факта). «Нет», «точнее», «хотя» отменяют сами; «то есть», «в смысле» чаще
/// обычная связка («сто рублей, то есть доллар»), им нужен класс.
fn correction_marker_at(words: &[CorrectionWord], i: usize) -> Option<(usize, bool)> {
    let w = |k: usize| words.get(i + k).map(|w| w.bare.as_str());
    match (w(0), w(1)) {
        (Some("в"), Some("смысле")) | (Some("то"), Some("есть")) => Some((2, true)),
        (Some("не"), Some("так" | "то")) => Some((2, false)),
        (
            Some(
                "нет" | "точнее" | "вернее" | "хотя" | "ой" | "ошибся" | "ошиблась" | "вру"
                | "стоп" | "отмена" | "погоди" | "подожди" | "извини" | "прости",
            ),
            _,
        ) => Some((1, false)),
        _ => None,
    }
}

/// Пропавшие основы, от которых человек сам отказался: каждое их вхождение
/// во входе стоит в коротком (до 3 слов) куске перед маркером исправления, а
/// первое сохранённое слово после маркера - замена; либо значение того же
/// класса (число, дата, имя) позже повторено после того же опорного слова.
/// Маркеры, на которых держится такое исправление, тоже прощаются. Прощается
/// не больше max(2, трети слов) - массовое «исправление» остаётся потерей.
fn superseded_stems(
    input: &str,
    lost: &[String],
    present: &HashSet<String>,
    unique_len: usize,
) -> HashSet<String> {
    let mut forgiven: HashSet<String> = HashSet::new();
    if lost.is_empty() {
        return forgiven;
    }
    let lost_set: HashSet<&String> = lost.iter().collect();
    let mut excused_at: HashSet<(usize, usize)> = HashSet::new(); // (строка, слово)
    let mut marker_at: HashSet<(usize, usize)> = HashSet::new();
    let lines: Vec<Vec<CorrectionWord>> = input.lines().map(correction_words).collect();
    let dropped = |w: &CorrectionWord| !w.content || lost_set.contains(&w.stem);
    for (li, words) in lines.iter().enumerate() {
        for i in 0..words.len() {
            if !words[i].content || !lost_set.contains(&words[i].stem) {
                continue;
            }
            // (а) «X, нет, Y»: маркер не дальше 3 слов, всё между ними выпало.
            let mut done = false;
            for m in i + 1..(i + 4).min(words.len()) {
                if !dropped(&words[m]) && correction_marker_at(words, m).is_none() {
                    break;
                }
                let Some((len, need_kind)) = correction_marker_at(words, m) else {
                    continue;
                };
                // Замена: первое сохранённое слово после маркера, до 4 слов.
                let mut used: Vec<usize> = (m..m + len).collect();
                let mut r = m + len;
                while r < words.len() && r < m + len + 4 {
                    if let Some((l2, _)) = correction_marker_at(words, r) {
                        used.extend(r..r + l2);
                        r += l2;
                        continue;
                    }
                    if words[r].content && present.contains(&words[r].stem) {
                        break;
                    }
                    if !dropped(&words[r]) {
                        r = words.len();
                        break;
                    }
                    r += 1;
                }
                // Тот же класс факта - замена; иначе только однословная правка
                // («хлеб, нет, молоко»), а не «я считаю, что нет, это …».
                let same_kind = words[i].kind != FactKind::Other && words[i].kind == words[r].kind;
                let span = words[i..m].iter().filter(|w| w.content).count();
                if r < words.len() && (same_kind || (!need_kind && span == 1)) {
                    excused_at.insert((li, i));
                    marker_at.extend(used.into_iter().map(|u| (li, u)));
                    done = true;
                }
                break;
            }
            // «не X, а Y»: отказ от X прямо в фразе.
            if !done && i > 0 && words[i - 1].bare == "не" {
                if let Some(a) = (i + 1..(i + 3).min(words.len())).find(|&a| words[a].bare == "а")
                {
                    let replaced = words[a + 1..]
                        .iter()
                        .take(3)
                        .any(|w| w.content && present.contains(&w.stem));
                    if replaced {
                        excused_at.insert((li, i));
                        marker_at.insert((li, i - 1));
                        done = true;
                    }
                }
            }
            // (б) «встреча в пятницу … встреча в субботу»: тот же опорный
            // предшественник, значение того же класса, не дальше 15 слов.
            if !done && words[i].kind != FactKind::Other {
                let anchor = (0..i).rev().find(|&p| words[p].content && i - p <= 2);
                if let Some(p) = anchor {
                    let restated = (i + 1..(i + 16).min(words.len())).any(|q| {
                        words[q].stem == words[p].stem
                            && words[q + 1..]
                                .iter()
                                .take(2)
                                .find(|w| w.content)
                                .is_some_and(|r| {
                                    r.kind == words[i].kind
                                        && r.stem != words[i].stem
                                        && present.contains(&r.stem)
                                })
                    });
                    if restated {
                        excused_at.insert((li, i));
                    }
                }
            }
        }
    }
    let all_at = |stem: &String, set: &HashSet<(usize, usize)>| {
        lines.iter().enumerate().all(|(li, words)| {
            words
                .iter()
                .enumerate()
                .all(|(wi, w)| !w.content || &w.stem != stem || set.contains(&(li, wi)))
        })
    };
    let limit = 2.max(unique_len / 3);
    for stem in lost {
        if forgiven.len() >= limit {
            break;
        }
        if all_at(stem, &excused_at) {
            forgiven.insert(stem.clone());
        }
    }
    if forgiven.is_empty() {
        return forgiven;
    }
    // Слова-маркеры («нет», «то есть»), отработавшие исправление, - не факты.
    for stem in lost {
        if !forgiven.contains(stem) && all_at(stem, &marker_at) {
            forgiven.insert(stem.clone());
        }
    }
    forgiven
}

/// Слова с позицией начала и основой, включая служебные: для выравнивания
/// ответа модели по диктовке нужны все слова, а не только содержательные.
fn rewrite_word_spans(value: &str) -> Vec<(usize, String)> {
    let mut spans = Vec::new();
    let mut start = None;
    for (i, c) in value
        .char_indices()
        .chain(std::iter::once((value.len(), ' ')))
    {
        match (c.is_alphanumeric(), start) {
            (true, None) => start = Some(i),
            (false, Some(s)) => {
                spans.push((s, rewrite_stem(&value[s..i])));
                start = None;
            }
            _ => {}
        }
    }
    spans
}

/// Маленькая локальная модель, вопреки промпту, иногда начинает ответ с
/// текста из `<context>` - и прошлая диктовка вставлялась в поле второй раз.
/// Срезает такой префикс: все слова до начала диктовки взяты из контекста,
/// слов не меньше двух. Берётся самая поздняя такая точка - служебное «и» в
/// повторе не должно обрезать его на полпути.
fn strip_context_echo(input: &str, output: &str, context: &str) -> Option<String> {
    let input_words = rewrite_word_spans(input);
    let output_words = rewrite_word_spans(output);
    if input_words.is_empty() {
        return None;
    }
    let context_stems: HashSet<String> = rewrite_word_spans(context)
        .into_iter()
        .map(|(_, stem)| stem)
        .collect();
    let m = input_words.len().min(2);
    let mut cut = None;
    for p in 1..=output_words.len().saturating_sub(m) {
        if !context_stems.contains(&output_words[p - 1].1) {
            break;
        }
        let starts_dictation = output_words[p..p + m]
            .iter()
            .zip(&input_words[..m])
            .all(|(o, i)| o.1 == i.1);
        if p >= 2 && starts_dictation {
            cut = Some(output_words[p].0);
        }
    }
    cut.map(|at| output[at..].to_string())
}

/// Сколько содержательных слов ответа нет в диктовке, зато есть в контексте:
/// это повтор уже написанного, а не исправление ослышки.
fn context_echo_words(input: &str, output: &str, context: &str) -> usize {
    let input_stems: HashSet<String> = rewrite_content_stems(input).into_iter().collect();
    let context_stems: HashSet<String> = rewrite_content_stems(context).into_iter().collect();
    rewrite_content_stems(output)
        .into_iter()
        .filter(|stem| !input_stems.contains(stem) && context_stems.contains(stem))
        .collect::<HashSet<_>>()
        .len()
}

fn dictation_has_added_content(input: &str, output: &str) -> bool {
    let source: HashSet<String> = rewrite_content_stems(input).into_iter().collect();
    let result: HashSet<String> = rewrite_content_stems(output).into_iter().collect();
    let replaced = source.difference(&result).count();
    let novel: Vec<_> = result.difference(&source).collect();
    // A product name can split during transliteration: «АкваVoice» → «Aqua Voice».
    let split_name = usize::from(
        replaced > 0
            && !novel.is_empty()
            && novel
                .iter()
                .all(|s| s.chars().all(|c| c.is_ascii_alphabetic())),
    );
    // shortcut: lexical substitutions can hide additions; semantic verification needs a reference.
    novel.len() > replaced + split_name
}

/// Та же защита для UI-команд (`transform_text`, переработка промпта) — там
/// раньше не было вообще ничего, и обрезанный ответ затирал текст пользователя.
/// `min_recall = 0.0` для намеренно сокращающих преобразований: остаётся только
/// проверка на раздувание, обрыв ловится по finish_reason в клиентах.
pub(crate) fn rewrite_is_grounded(input: &str, output: &str, min_recall: f64) -> bool {
    let grounding = rewrite_grounding(input, output, min_recall, REWRITE_MAX_EXPANSION);
    if !grounding.grounded {
        log::warn!(
            "ответ модели отклонён: recall={:.2} < {:.2}, пропали: {}",
            grounding.recall,
            min_recall,
            grounding.lost.join(", ")
        );
    }
    grounding.grounded
}

/// Промпт локальной модели (Ollama и встроенная, D-044): `(система, сообщение)`.
/// База стенографиста из [`crate::ollama::local_system_prompt`] есть всегда;
/// к ней дописываются только правила, которые написал сам пользователь, -
/// своё правило для приложения и общая инструкция. Автоматическое «превращай
/// в промпт» поля нейросети сюда не идёт: оно противоречит роли стенографиста.
fn local_rewrite_prompt(
    s: &Settings,
    actx: &crate::app_context::AppContext,
    text: &str,
    context_hint: Option<&str>,
    cloud: bool,
) -> (String, String) {
    let mut rules = Vec::new();
    if let Some(rule) = ai_prompt_rule_for_app(s, actx) {
        rules.push(format!(
            "- для этого приложения: {}",
            one_line_instruction(&rule.prompt)
        ));
    }
    if s.smart_prompt_enabled {
        // Исходные слова человека, а не собранная из них обёртка «оформи как промпт».
        let own = if s.smart_prompt_source.trim().is_empty() {
            &s.smart_prompt_instruction
        } else {
            &s.smart_prompt_source
        };
        let own = one_line_instruction(own);
        if !own.is_empty() {
            rules.push(format!("- общие: {own}"));
        }
    }
    let rules = (!rules.is_empty()).then(|| clamp_chars(&rules.join("\n"), 1800));
    // Короткий хвост: маленькая модель на длинном окружении начинает его повторять.
    let context = context_hint.map(|c| compact_context_tail(c, 200));
    let system = if cloud {
        crate::ollama::cloud_system_prompt(text, rules.as_deref())
    } else {
        crate::ollama::local_system_prompt(text, rules.as_deref())
    };
    (
        system,
        crate::ollama::local_user_message(text, context.as_deref()),
    )
}

/// Возвращает `(текст, использована_ли_модель, причина_отказа)`. Причина нужна
/// UI: «модель не ответила за 20 с» и «модель потеряла слова» — разные проблемы
/// с разными действиями пользователя, а раньше обе выглядели одинаково.
fn refine_text_with_fallback(
    s: &Settings,
    request: RewriteRequest<'_>,
) -> (String, bool, Option<String>) {
    let RewriteRequest {
        actx,
        text,
        tone,
        smart_instruction,
        context_hint,
        corrections,
        force,
    } = request;

    if text.trim().is_empty() {
        return (String::new(), false, None);
    }
    if s.verbatim && !force {
        return (text.to_string(), false, None);
    }
    let has_smart_instruction = smart_instruction
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false);
    let target_tone =
        if tone.is_empty() || tone == "neutral" || tone == "verbatim" || tone == "code" {
            if force || has_smart_instruction {
                "doc"
            } else {
                tone
            }
        } else {
            tone
        };
    // Нейтральный профиль тоже идёт в модель: стиль она не навязывает, но
    // ослышки распознавания чинит только она.

    let mut attempts: Vec<Box<dyn Fn() -> anyhow::Result<String>>> = Vec::with_capacity(1);
    let route = configured_rewrite_backend(s);
    match route {
        Some(RewriteBackendRoute::Builtin) => {
            let settings = s.clone();
            let (system, user) = local_rewrite_prompt(s, actx, text, context_hint, false);
            attempts.push(Box::new(move || {
                crate::local_llm::refine(&settings, &system, &user)
            }));
        }
        Some(RewriteBackendRoute::Gemini) => {
            let key = s.ai_api_key.clone();
            let model = s.ai_model.clone();
            let instruction =
                build_tone_instruction(target_tone, smart_instruction, context_hint, corrections);
            let input = text.to_string();
            let timeout_s = s.backend_timeout_s(false);
            let cap = s.rewrite_max_output_tokens;
            attempts.push(Box::new(move || {
                crate::gemini::refine(&key, &model, &instruction, &input, timeout_s, cap)
            }));
        }
        Some(RewriteBackendRoute::OpenAiCompat) if !force => {
            // Диктовка - тот же стенографист, что у локальных моделей (D-058): старый
            // промпт выбирал стиль по программе, и текст в окнах выходил разный.
            let settings = s.clone();
            let (system, user) = local_rewrite_prompt(s, actx, text, context_hint, true);
            attempts.push(Box::new(move || {
                crate::rewrite::refine(&settings, &system, &user)
            }));
        }
        Some(RewriteBackendRoute::OpenAiCompat) => {
            let settings = s.clone();
            let user = build_voiceflow_payload(text, target_tone, smart_instruction, context_hint);
            attempts.push(Box::new(move || {
                crate::rewrite::refine(&settings, crate::ollama::SYSTEM_PROMPT, &user)
            }));
        }
        Some(RewriteBackendRoute::Ollama) => {
            let url = s.ollama_url.clone();
            let model = s.ollama_model.clone();
            let timeout_s = s.backend_timeout_s(crate::net::is_loopback_base_url(&s.ollama_url));
            let (system, user) = local_rewrite_prompt(s, actx, text, context_hint, false);
            attempts.push(Box::new(move || {
                crate::ollama::refine(&url, &model, &system, &user, timeout_s)
            }));
        }
        None => {}
    }

    // Поле нейросети: ответ — это промпт со структурой, он законно длиннее
    // диктовки. Проверка «ничего из сказанного не пропало» при этом не слабеет.
    // Стенографист (D-044, D-058) структуру не строит, раздувать нечему.
    let stenographer = matches!(
        route,
        Some(RewriteBackendRoute::Builtin | RewriteBackendRoute::Ollama)
    ) || (route == Some(RewriteBackendRoute::OpenAiCompat) && !force);
    let max_expansion = if target_tone == "ai" && !stenographer {
        PROMPT_REBUILD_MAX_EXPANSION
    } else {
        REWRITE_MAX_EXPANSION
    };
    let mut failure: Option<String> = None;
    for attempt in attempts {
        match attempt() {
            Ok(r) if !r.trim().is_empty() => {
                let mut refined = postprocess::normalize_spaces(r.trim());
                if let Some(context) = context_hint {
                    if let Some(stripped) = strip_context_echo(text, &refined, context) {
                        dbg_log(
                            "рерайт: модель повторила контекст в начале ответа - повтор срезан",
                        );
                        refined = stripped;
                    }
                    let echoed = context_echo_words(text, &refined, context);
                    if echoed >= 2 {
                        failure = Some("модель повторила уже написанный текст".to_string());
                        log::warn!(
                            "рерайт отклонён: в ответе {echoed} слов из контекста, которых нет в диктовке"
                        );
                        continue;
                    }
                }
                let grounding =
                    rewrite_grounding(text, &refined, s.rewrite_min_recall, max_expansion);
                if stenographer && dictation_has_added_content(text, &refined) {
                    failure = Some("модель добавила содержание, которого нет в диктовке".into());
                    log::warn!("рерайт отклонён: добавлено содержание вне диктовки");
                    continue;
                }
                if grounding.grounded {
                    return (refined, true, None);
                }
                failure = Some(format!(
                    "модель потеряла часть текста ({} из слов диктовки нет в ответе)",
                    grounding.lost.len()
                ));
                // Логируем ИМЕННО пропавшие слова: по паре чисел input/output
                // диагностировать было нечего.
                log::warn!(
                    "рерайт отклонён защитой от потери содержания: recall={:.2} < {:.2}, пропали: {}",
                    grounding.recall,
                    s.rewrite_min_recall,
                    grounding.lost.join(", ")
                );
            }
            Ok(_) => failure = Some("модель вернула пустой ответ".to_string()),
            Err(e) => {
                log::warn!("рерайт недоступен: {e}; пробуем следующий fallback");
                failure = Some(e.to_string());
            }
        }
    }
    (text.to_string(), false, failure)
}

/// Инструкция для Gemini: переписать текст в нужном стиле, без отсебятины.
fn build_tone_instruction(
    tone: &str,
    smart_instruction: Option<&str>,
    context_hint: Option<&str>,
    corrections: &[postprocess::Correction],
) -> String {
    let style = match tone {
        "formal" => "официально-деловой, вежливый, грамотный (как для email или документа)",
        "casual" => "неформальный, разговорный, дружеский (как в мессенджере)",
        "very_casual" => "очень неформальный, расслабленный, с лёгкостью",
        "work" => "рабоче-деловой, живой, по делу (как в Slack/Teams)",
        "doc" => "литературный, структурированный, с абзацами (как в документе)",
        "ai" => "чёткий, структурированный, однозначный — как промпт для нейросети: по делу, без воды, с явными формулировками",
        _ => "нейтральный, естественный",
    };
    let mut s = format!(
        "Ты — редактор надиктованного голосом текста. Перепиши его в стиле: {style}. \
         Сохрани смысл и язык оригинала. Исправь ошибки распознавания, опечатки и пунктуацию. \
         Ослышки распознавания чини по смыслу: похожее по звучанию слово, которое не вписывается во фразу, замени на то, что имелось в виду; \
         названия продуктов, компаний, моделей и аббревиатуры пиши в общепринятом виде («Open I» → «OpenAI», «ВПН» → «VPN»). \
         Исправление ослышки — замена слова, а не удаление: число смысловых слов сохраняй. \
         ГЛАВНОЕ ПРАВИЛО: сохрани ВСЕ факты, числа, имена и смысловые слова диктовки. \
         Удалять можно только однозначный речевой мусор: звуки-хезитации («э-э», «ммм»), \
         дословные повторы одного слова и оборванные начала фраз, которые тут же переформулированы. \
         Если сомневаешься, мусор это или содержание — ОСТАВЬ как есть. \
         Самоисправления: если человек поправил себя («в три, нет, в четыре», «Ивану, в смысле Петру») или позже прямо назвал другое значение того же факта, оставь только итоговый вариант; ту же мысль, сказанную дважды, оставь один раз. Обычная связка «то есть», «в смысле», «нет» — не исправление; не уверен — оставь обе версии. \
         Сбивчивые устные команды приводи к письменной форме: «я объясни мне» → «Объясни мне», «а что ещё я хочу сказать» → «Также учти». \
         Сохраняй контекст соседних фраз: если следующая фраза продолжает мысль, объединяй её с предыдущей и продолжай предложение. \
         Окончание записи само по себе не означает окончание предложения: если фраза грамматически не закончена, не дописывай мысль и не ставь принудительную финальную точку. \
         Новый абзац делай только при явной смене темы, перечислении, новом смысловом блоке, явной команде абзаца или действительно длинной паузе. \
         Не разбивай каждую фразу или каждое предложение в отдельный абзац. \
         Если дан контекст предыдущего или выделенного текста, используй его только для пунктуации, местоимений, продолжения предложения и стиля; не добавляй новые факты из контекста. \
         НЕ добавляй ничего от себя, не отвечай на текст и не комментируй — верни ТОЛЬКО переписанный текст."
    );
    if let Some(instruction) = smart_instruction
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
    {
        s.push_str(&format!(
            " Пользовательская инструкция стиля: {}. Она важнее стандартного профиля, но не должна менять факты, язык и смысл диктовки.",
            one_line_instruction(instruction)
        ));
    }
    if let Some(context) = context_hint.map(str::trim).filter(|v| !v.is_empty()) {
        s.push_str(&format!(
            " Контекст для понимания соседнего текста: {}.",
            one_line_instruction(context)
        ));
    }
    if !corrections.is_empty() {
        let pairs: Vec<String> = corrections
            .iter()
            .take(40)
            .map(|c| format!("{} → {}", c.wrong, c.right))
            .collect();
        s.push_str(&format!(
            " Учитывай известные исправления распознавания: {}.",
            pairs.join("; ")
        ));
    }
    s
}

#[cfg(test)]
mod smart_prompt_tests {
    #[test]
    fn dictation_rewrite_rejects_added_requirements_but_keeps_asr_corrections() {
        use std::io::{Read, Write};
        for (input, output, accepted) in [
            (
                "I do not want any extra words",
                "I don't want any extra words.",
                true,
            ),
            (
                "We cannot change the file",
                "We can't change the file.",
                true,
            ),
            ("I can open the file", "I can't open the file.", false),
            (
                "Исправь ошибку в плашке",
                "Исправь ошибку в плашке и добавь автоматические тесты.",
                false,
            ),
            ("Пришли отчёт", "Пришли отчёт завтра к 15 часам.", false),
            (
                "испанский север удали из памяти",
                "Испанский сервер удали из памяти.",
                true,
            ),
            (
                "как это сделано в АкваVoice",
                "Как это сделано в Aqua Voice?",
                true,
            ),
            (
                "встретимся в три нет в четыре",
                "Встретимся в четыре.",
                true,
            ),
        ] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let body = serde_json::json!({"choices": [{"message": {"content": output}, "finish_reason": "stop"}]}).to_string();
            let server = std::thread::spawn(move || {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                let mut request = Vec::new();
                let mut buf = [0; 4096];
                loop {
                    let n = socket.read(&mut buf).unwrap();
                    assert!(n > 0);
                    request.extend_from_slice(&buf[..n]);
                    if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&request[..end]).to_lowercase();
                        let length: usize = headers
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .unwrap()
                            .trim()
                            .parse()
                            .unwrap();
                        if request.len() >= end + 4 + length {
                            break;
                        }
                    }
                }
                write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).unwrap();
            });
            let s = Settings {
                ai_backend: "openai_compat".into(),
                rewrite_base_url: format!("http://{address}/v1"),
                rewrite_key: "test-only".into(),
                rewrite_model: "fixture".into(),
                ..Settings::default()
            };
            let (text, used, _) = refine_text_with_fallback(
                &s,
                RewriteRequest {
                    actx: &app("Notes"),
                    text: input,
                    tone: "neutral",
                    smart_instruction: None,
                    context_hint: None,
                    corrections: &[],
                    force: false,
                },
            );
            server.join().unwrap();
            assert_eq!(used, accepted, "{input:?} -> {output:?}");
            assert_eq!(text, if accepted { output } else { input });
        }
    }
    use super::*;

    fn app(title: &str) -> crate::app_context::AppContext {
        app_exe("chrome.exe", title)
    }

    fn app_exe(exe: &str, title: &str) -> crate::app_context::AppContext {
        crate::app_context::AppContext {
            exe: exe.to_string(),
            title: title.to_string(),
            window_id: "test-window".to_string(),
            category: "ai".to_string(),
            field_role: String::new(),
            field_subrole: String::new(),
            field_id: String::new(),
            field_text: String::new(),
            selected_text: String::new(),
        }
    }

    #[test]
    fn source_prompt_builds_model_instruction_without_button_state() {
        let s = Settings {
            smart_prompt_enabled: true,
            smart_prompt_source: "Я хочу, чтобы это звучало как печатный текст.".to_string(),
            smart_prompt_instruction: String::new(),
            ..Settings::default()
        };

        let instruction = effective_smart_instruction(&s).expect("instruction from source");

        assert!(instruction.contains("готовый печатный текст"));
        assert!(instruction.contains("я объясни мне"));
        assert!(instruction.contains("Не отвечай на диктовку"));
        assert!(!instruction.contains("текст.."));
    }

    #[test]
    fn remote_rewrite_guard_ignores_loopback_but_covers_cloud_backends() {
        let local = Settings::default();
        assert!(!potentially_remote_rewrite(&local));

        let gemini = Settings {
            ai_backend: "gemini".into(),
            ai_api_key: "configured-for-test".into(),
            ..Settings::default()
        };
        assert!(potentially_remote_rewrite(&gemini));

        let remote_compat = Settings {
            ai_backend: "openai_compat".into(),
            rewrite_base_url: "https://api.example.test/v1".into(),
            rewrite_model: "example-model".into(),
            ..Settings::default()
        };
        assert!(potentially_remote_rewrite(&remote_compat));

        let local_compat = Settings {
            ai_backend: "openai_compat".into(),
            rewrite_base_url: "http://127.0.0.1:11434/v1".into(),
            rewrite_model: "local-model".into(),
            ..Settings::default()
        };
        assert!(!potentially_remote_rewrite(&local_compat));
    }

    #[test]
    fn auto_language_never_accepts_cyrillic_as_english() {
        for text in ["ДА, OK", "ПРИВЕТ John", "ЇЇ test", "ЁЖ test"] {
            assert!(!parakeet_auto_final_trusted(text), "{text}");
        }
        for text in ["Send me the report", "OK", "I'll check the API"] {
            assert!(parakeet_auto_final_trusted(text), "{text}");
        }
    }

    #[test]
    fn voiceflow_payload_includes_saved_prompt_for_neural_rewrite() {
        let prompt = "Делай из диктовки промпт для Codex и явно упоминай Computer Use.";
        let payload = build_voiceflow_payload(
            "я объясни мне по поводу архитектуры проекта а ещё используй компьютер юз",
            "ai",
            Some(prompt),
            None,
        );

        assert!(payload.contains("[ПРИЛОЖЕНИЕ]: AI prompt\n"));
        assert!(!payload.contains("ChatGPT"));
        assert!(payload.contains("[ПОЛЬЗОВАТЕЛЬСКАЯ ИНСТРУКЦИЯ]:"));
        assert!(payload.contains("Делай из диктовки промпт для Codex"));
        assert!(payload.contains("[ДИКТОВКА]: я объясни мне"));
    }

    #[test]
    fn gemini_instruction_keeps_user_prompt_above_base_style() {
        let instruction = build_tone_instruction(
            "ai",
            Some("Преобразуй фразу в структурный промпт для нейросети"),
            None,
            &[],
        );

        assert!(instruction.contains("Пользовательская инструкция стиля"));
        assert!(instruction.contains("структурный промпт"));
        assert!(instruction.contains("Она важнее стандартного профиля"));
    }

    #[test]
    fn voiceflow_payload_includes_context_as_environment_not_dictation() {
        let payload = build_voiceflow_payload(
            "наверное задержусь на работе",
            "casual",
            None,
            Some("Последние вставленные фрагменты: Я сегодня"),
        );

        assert!(payload.contains("[ОКРУЖЕНИЕ]:"));
        assert!(payload.contains("Последние вставленные фрагменты"));
        assert!(payload.contains("[КАК ИСПОЛЬЗОВАТЬ ОКРУЖЕНИЕ]:"));
        assert!(payload.contains("[ДИКТОВКА]: наверное задержусь"));
    }

    #[test]
    fn live_draft_never_leaks_into_environment_context() {
        // Поле: пользователь набрал «Привет», live-режим уже допечатал «как дела».
        let mut actx = app("Telegram");
        actx.field_role = "AXTextArea".into();
        actx.field_text = "Привет как дела".into();

        let parts = rewrite_context_visible_parts(&actx, None, "Привет", true);
        let joined = parts.join(" ");
        assert!(
            joined.contains("Привет"),
            "уже набранный текст обязан попасть в окружение: {joined}"
        );
        assert!(
            !joined.contains("как дела"),
            "черновик диктовки продублирован в окружение: {joined}"
        );

        // Без live-вставки окружение берётся из поля как есть.
        let parts = rewrite_context_visible_parts(&actx, None, "Привет", false);
        assert!(parts.join(" ").contains("Привет как дела"));
    }

    #[test]
    fn rewrite_context_echo_is_stripped_or_counted() {
        let context =
            "Последние вставленные фрагменты: Удали Ugram и установи Telegram обычный, изстова.";
        let input = "и перенеси туда сессию";
        let echoed = "Удали Ugram и установи Telegram обычный, изстова, и перенеси туда сессию.";
        assert_eq!(
            strip_context_echo(input, echoed, context).as_deref(),
            Some("и перенеси туда сессию.")
        );
        assert_eq!(
            context_echo_words(input, "и перенеси туда сессию.", context),
            0
        );
        assert!(context_echo_words(input, echoed, context) >= 2);
        // Без повтора ничего не срезается, исправление одного слова по контексту - не повтор.
        assert_eq!(
            strip_context_echo(input, "И перенеси туда сессию.", context),
            None
        );
        assert_eq!(
            context_echo_words("установи у грам", "Установи Ugram.", context),
            1
        );
        // Диктовка сама повторяет контекст - резать нечего.
        assert_eq!(
            strip_context_echo("Удали Ugram", "Удали Ugram.", context),
            None
        );
    }

    /// Порог по умолчанию из настроек — тесты гарда идут через него.
    const RECALL: f64 = 0.9;

    #[test]
    fn rewrite_grounding_accepts_reformulation_that_keeps_facts() {
        // Пунктуация, регистр и вежливая вставка.
        assert!(rewrite_is_grounded(
            "Отправь отчёт клиенту завтра утром",
            "Отправь отчёт клиенту завтра утром.",
            RECALL
        ));
        assert!(rewrite_is_grounded(
            "Отправь отчёт",
            "Пожалуйста, отправь отчёт.",
            RECALL
        ));
        // Исправление морфологии и смена порядка слов — это работа редактора,
        // а не потеря содержания. Симметричный гард 2.0.x отклонял и это.
        assert!(rewrite_is_grounded(
            "Алиса любит Бориса",
            "Алису любит Борис",
            RECALL
        ));
        assert!(rewrite_is_grounded(
            "отправь файл клиенту",
            "Клиенту нужно отправить файл",
            RECALL
        ));
        // Склейка с уже набранным в поле текстом.
        assert!(rewrite_is_grounded("как дела", "Привет, как дела?", RECALL));
        // Речевой мусор модель обязана убирать по системному промпту.
        assert!(rewrite_is_grounded(
            "ну эм отправь отчёт типа завтра",
            "Отправь отчёт завтра.",
            RECALL
        ));
        assert!(rewrite_is_grounded("Привет", "Привет!", RECALL));
    }

    /// D-066: облачной модели - сведение самоисправлений, локальной - нет (окно 4096).
    #[test]
    fn only_cloud_prompt_resolves_self_corrections() {
        let s = Settings::default();
        let (cloud, _) = local_rewrite_prompt(&s, &app("Notes"), "x", None, true);
        let (local, _) = local_rewrite_prompt(&s, &app("Notes"), "x", None, false);
        assert!(cloud.contains("Самоисправления"));
        assert!(!local.contains("Самоисправления"));
        assert!(
            cloud.ends_with(local.lines().last().unwrap()),
            "язык - в хвосте"
        );
    }

    /// Живой прогон облачного стенографиста по настройкам пользователя: фразы с
    /// самоисправлениями и ловушки, ответ модели и вердикт гарда.
    /// `VOXFLOW_TEST_DATA_DIR="$HOME/Library/Application Support/VoxFlow" cargo test --lib live_cloud_self_corrections -- --ignored --nocapture`
    #[test]
    #[ignore = "requires network and the user's OpenRouter settings"]
    fn live_cloud_self_corrections() {
        let conn = crate::db::open_readonly().expect("db");
        let s = crate::settings::load(&conn);
        // (диктовка, должен ли ответ стать короче за счёт исправления)
        let cases = [
            ("давай встретимся в три нет в четыре часа у офиса", true),
            ("перевёл триста нет пятьсот рублей саше", true),
            ("позвони ивану в смысле петру завтра утром", true),
            ("нужно сделать отчёт точнее не отчёт а презентацию", true),
            ("встреча в пятницу хотя нет давай в субботу в десять", true),
            ("отправь письмо в понедельник ой во вторник", true),
            ("купи молоко и хлеб короче хлеб и молоко купи и ещё яйца", true),
            ("я приду к семи вечера ну то есть к восьми", true),
            ("созвон с Олегом завтра в 12 нет в 13", true),
            ("скажи маше что встреча в среду а нет в четверг", true),
            ("это стоит сто рублей то есть примерно один доллар", false),
            ("я считаю что нет это плохая идея", false),
            ("мы обсуждали архитектуру и базу данных то есть я хочу переписать модуль авторизации", false),
            ("он сказал что это не так работает надо иначе", false),
            ("я пришёл домой ой забыл сказать я купил хлеб", false),
            ("нет я не пойду завтра на работу", false),
            ("точнее всего это измерить линейкой", false),
            ("в смысле ты не знаешь где ключи", false),
            ("сначала купи хлеб потом купи молоко", false),
            ("встреча в пятницу и ещё одна встреча в субботу", false),
        ];
        let (mut ok, mut total) = (0, 0);
        for (text, shortens) in cases {
            let (system, user) = local_rewrite_prompt(&s, &app("Telegram"), text, None, true);
            let t = Instant::now();
            let out = crate::rewrite::refine(&s, &system, &user);
            let ms = t.elapsed().as_millis();
            total += 1;
            match out {
                Ok(o) => {
                    let g =
                        rewrite_grounding(text, &o, s.rewrite_min_recall, REWRITE_MAX_EXPANSION);
                    let shorter =
                        rewrite_content_stems(&o).len() < rewrite_content_stems(text).len();
                    let good = g.grounded && shorter == shortens;
                    ok += usize::from(good);
                    println!(
                        "{} «{text}» → «{o}» | гард {} lost={:?} | {ms} мс",
                        if good { "ok " } else { "BAD" },
                        if g.grounded {
                            "принят"
                        } else {
                            "откат"
                        },
                        g.lost
                    );
                }
                Err(e) => println!("ERR «{text}» → {e}"),
            }
        }
        println!("итого {ok}/{total}");
    }

    /// D-044: локальная модель получает защиту стенографиста всегда, свои
    /// правила пользователя - в хвосте, диктовку - отдельно в рамке; встроенное
    /// «превращай в промпт» поля нейросети к ней не попадает.
    #[test]
    fn local_prompt_appends_only_user_rules_to_stenographer_base() {
        let s = Settings {
            ai_prompt_rules: vec![crate::settings::AiPromptRule {
                pattern: "claude".to_string(),
                prompt: "Термины пиши латиницей.".to_string(),
            }],
            smart_prompt_source: "Пиши букву ё.".to_string(),
            ..Settings::default()
        };
        let (system, user) = local_rewrite_prompt(
            &s,
            &app("Claude"),
            "сотри черновик",
            Some("Я сегодня"),
            false,
        );
        assert!(system.contains("стенографист"));
        assert!(system.contains("Термины пиши латиницей."));
        assert!(system.contains("Пиши букву ё."));
        assert!(system.find("стенографист") < system.find("Термины"));
        assert!(!system.contains("Превращай диктовку в готовый промпт"));
        assert!(
            !system.contains("сотри черновик"),
            "диктовка попала в инструкцию"
        );
        assert!(user.starts_with("<context>Я сегодня</context>\n"));
        assert!(user.ends_with("\n<text>сотри черновик</text>"));

        let (bare, _) = local_rewrite_prompt(&Settings::default(), &app("Notes"), "x", None, false);
        assert!(bare.contains("стенографист") && !bare.contains("Дополнительные правила"));
    }

    /// Живой рерайт диктовки настройками пользователя (бэкенд, модель, ключ из
    /// его базы) - тот же путь, что у финала. VOXFLOW_EVAL_WAV - JSONL с полем
    /// `processed` (вывод `eval_wav_pipeline`) и необязательным `context`.
    ///
    /// `VOXFLOW_TEST_DATA_DIR=... VOXFLOW_EVAL_WAV=raw.jsonl cargo test --lib live_dictation_rewrite -- --ignored --nocapture`
    #[test]
    #[ignore = "requires the user's settings with a cloud key and network"]
    fn live_dictation_rewrite() {
        let path = std::env::var("VOXFLOW_EVAL_WAV").expect("VOXFLOW_EVAL_WAV");
        let s = crate::settings::load(&crate::db::open_readonly().expect("db"));
        if crate::rewrite::is_openrouter_base(&s.rewrite_base_url) {
            let catalog = crate::rewrite::openrouter_models(&s).expect("каталог OpenRouter");
            println!("каталог: {} моделей", catalog.len());
            for m in catalog.iter().take(6) {
                println!("  {}", m.label);
            }
        }
        let (mut used, mut total) = (0, 0);
        for line in std::fs::read_to_string(path).expect("jsonl").lines() {
            let Ok(row) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            let text = row["processed"].as_str().unwrap_or_default();
            // VOXFLOW_EVAL_IDLE=<с> - пауза между диктовками (сеть успевает остыть).
            if let Some(idle) = std::env::var("VOXFLOW_EVAL_IDLE")
                .ok()
                .and_then(|v| v.parse().ok())
            {
                std::thread::sleep(Duration::from_secs(idle));
            }
            // VOXFLOW_EVAL_PREWARM=1 - как на диктовке: соединение открыто, пока человек говорит.
            if std::env::var_os("VOXFLOW_EVAL_PREWARM").is_some() {
                crate::rewrite::prewarm(&s);
                std::thread::sleep(Duration::from_secs(3));
            }
            let t = Instant::now();
            let (out, used_model, failure) = refine_text_with_fallback(
                &s,
                RewriteRequest {
                    actx: &app_exe("telegram", "Telegram"),
                    text,
                    tone: "neutral",
                    smart_instruction: None,
                    // Необязательное поле `context` - текст поля слева от курсора.
                    context_hint: row["context"].as_str(),
                    corrections: &[],
                    force: false,
                },
            );
            total += 1;
            used += usize::from(used_model);
            println!(
                "{} {} мс {failure:?}\n  ПОЛЕ : {}\n  ВХОД : {text}\n  ВЫХОД: {out}",
                if used_model { "OK " } else { "REJ" },
                t.elapsed().as_millis(),
                row["context"].as_str().unwrap_or("-")
            );
        }
        println!("модель {}: принято {used} из {total}", s.rewrite_model);
    }

    /// D-058: без своих правил пользователя промпт диктовки не зависит от
    /// программы - даже с пересборкой промптов для окон нейросетей.
    #[test]
    fn dictation_prompt_is_the_same_in_every_app() {
        let s = Settings {
            prompt_rebuild: true,
            ..Settings::default()
        };
        let text = "ну короче отправь отчёт завтра";
        let telegram = local_rewrite_prompt(&s, &app("Telegram"), text, None, false);
        for title in ["kitty", "Google Chrome", "Claude", "✳ Claude Code"] {
            assert_eq!(
                local_rewrite_prompt(&s, &app(title), text, None, false),
                telegram,
                "{title}"
            );
        }
    }

    /// D-066: модель оставила итоговый вариант самоисправления - это не потеря,
    /// а обычная связка «то есть» и выпавший без замены факт - по-прежнему потеря.
    #[test]
    fn rewrite_grounding_accepts_self_corrections_only() {
        let ok = |input: &str, output: &str| rewrite_is_grounded(input, output, RECALL);
        assert!(ok(
            "Давай встретимся в три, нет, в четыре часа у офиса",
            "Давай встретимся в четыре часа у офиса."
        ));
        assert!(ok(
            "Перевёл 300, нет, 500 рублей Саше",
            "Перевёл 500 рублей Саше."
        ));
        assert!(ok(
            "Позвони Ивану, в смысле Петру, завтра утром",
            "Позвони Петру завтра утром."
        ));
        assert!(ok(
            "Нужно сделать отчёт, точнее не отчёт, а презентацию",
            "Нужно сделать презентацию."
        ));
        assert!(ok(
            "Встреча в пятницу, давай лучше так, встреча в субботу",
            "Давай лучше так: встреча в субботу."
        ));
        assert!(ok(
            "Купи молоко и хлеб, короче, хлеб и молоко купи и ещё яйца",
            "Купи молоко, хлеб и ещё яйца."
        ));
        // Связка «то есть» - не отказ: «сто рублей» терять нельзя.
        assert!(!ok(
            "Это стоит сто рублей, то есть примерно один доллар",
            "Это примерно один доллар."
        ));
        // «Нет» как обычное слово: выпавшая мысль без замены - потеря.
        assert!(!ok(
            "Я считаю, что нет, это плохая идея для проекта",
            "Это плохая идея для проекта."
        ));
        // Факт выпал без всякой замены.
        assert!(!ok(
            "Встреча в три часа, нет, в четыре, адрес Ленина 5",
            "Встреча в четыре."
        ));
    }

    #[test]
    fn rewrite_grounding_rejects_lost_content() {
        // Выпало содержательное слово.
        assert!(!rewrite_is_grounded(
            "Отправь отчёт клиенту завтра утром",
            "Отправь отчёт завтра утром",
            RECALL
        ));
        // Ответ вообще не о том.
        assert!(!rewrite_is_grounded(
            "Отправь отчёт клиенту завтра утром",
            "Сегодня прекрасная погода, поэтому предлагаю обсудить новую стратегию.",
            RECALL
        ));
        assert!(!rewrite_is_grounded(
            "Привет",
            "Сегодня отличная погода",
            RECALL
        ));
        // Раздувание вдвое: модель начала отвечать, а не переписывать.
        assert!(!rewrite_is_grounded(
            "Привет",
            "Конечно, вот подробный ответ с фактами, которых пользователь не произносил",
            RECALL
        ));
        // Удаление, замаскированное под правку: пропало два слова, появилось одно.
        assert!(!rewrite_is_grounded(
            "отправь отчёт клиенту завтра утром",
            "отправь документ утром",
            RECALL
        ));
        // Числа сравниваем целиком и замену числа потерей считаем всегда:
        // обрезка суммы — не морфология и не ослышка.
        assert!(!rewrite_is_grounded(
            "переведи 1200 рублей",
            "переведи 12 рублей",
            RECALL
        ));
        assert!(!rewrite_is_grounded(
            "встретимся в 5",
            "встретимся в 6",
            RECALL
        ));
    }

    /// Замена ≠ потеря (D-031). Модель зовут ради исправления ослышек
    /// распознавания по смыслу; такое исправление — замена слова, и гард обязан
    /// его пропускать, даже когда замена не похожа на оригинал по буквам
    /// (кириллическая запись термина → латиница). Реальные фразы из истории
    /// диктовок пользователя.
    #[test]
    fn rewrite_grounding_accepts_semantic_corrections_of_misheard_words() {
        for (input, output) in [
            (
                "Любого провайдера, и основной провайдер Open I, там open roater и такие",
                "Любого провайдера, и основной провайдер OpenAI, там OpenRouter и такие",
            ),
            (
                "испанский север удали из памяти вообще",
                "испанский сервер удали из памяти вообще",
            ),
            (
                "Посмотри, если в поте, в котором лежит ВПН, есть новые ключи",
                "Посмотри, если в папке, в которой лежит VPN, есть новые ключи",
            ),
            (
                "Меня при закрытии сессии в терминале выкидывает из код кода",
                "Меня при закрытии сессии в терминале выкидывает из Claude Code",
            ),
            (
                "Мне нужно, чтобы гости распределяли автоматически окна",
                "Мне нужно, чтобы Ghostty распределял автоматически окна",
            ),
            (
                "как это сделано в АкваVoice",
                "как это сделано в Aqua Voice",
            ),
            // Замена предлога/союза и созвучного слова — тоже замена, а не
            // потеря: цена политики — ошибку модели гард не поймает, зато
            // исправления ослышек больше не выбрасываются целиком.
            ("скопируй файл в архив", "скопируй файл из архива"),
            ("удали файл и папку", "удали файл или папку"),
        ] {
            assert!(
                rewrite_is_grounded(input, output, RECALL),
                "исправление ослышки отклонено гардом: {input:?} -> {output:?}"
            );
        }
    }

    #[test]
    fn rewrite_grounding_with_zero_recall_only_blocks_inflation() {
        // Путь «Сократить»: выбрасывать слова разрешено по заданию.
        assert!(rewrite_is_grounded(
            "очень длинный текст про отчёт и клиента",
            "Отчёт клиенту",
            0.0
        ));
        assert!(!rewrite_is_grounded(
            "Привет",
            "Привет! ".repeat(20).trim(),
            0.0
        ));
    }

    #[test]
    fn gemini_instruction_includes_context_guardrail() {
        let instruction = build_tone_instruction(
            "doc",
            None,
            Some("Краткая выжимка более ранней диктовки: обсуждали релиз"),
            &[],
        );

        assert!(instruction.contains("Контекст для понимания соседнего текста"));
        assert!(instruction.contains("не добавляй новые факты из контекста"));
        assert!(instruction.contains("Окончание записи само по себе"));
    }

    #[test]
    fn context_tail_is_clamped_from_the_end() {
        let value = "раз два три четыре пять шесть";
        let clipped = compact_context_tail(value, 12);

        assert!(clipped.starts_with("..."));
        assert!(clipped.contains("пять шесть"));
        assert!(clipped.chars().count() <= 15);
    }

    #[test]
    fn ai_prompt_rule_matches_app_even_when_visible_style_is_formal() {
        let s = Settings {
            smart_prompt_enabled: false,
            ai_prompt_rules: vec![crate::settings::AiPromptRule {
                pattern: "chatgpt".to_string(),
                prompt: "Всегда оформляй как промпт для GPT с чеклистом результата.".to_string(),
            }],
            ..Settings::default()
        };
        let actx = app("ChatGPT");

        let (instruction, is_ai) = effective_smart_instruction_for_app(&s, &actx, "formal");
        let instruction = instruction.expect("per-network instruction");

        assert!(is_ai);
        assert!(instruction.contains("поле нейросети"));
        assert!(instruction.contains("Стиль для этого приложения: формальный"));
        assert!(instruction.contains("чеклистом результата"));
    }

    #[test]
    fn ai_window_without_saved_rule_gets_no_special_processing() {
        let s = Settings {
            smart_prompt_enabled: false,
            ai_prompt_rules: Vec::new(),
            ..Settings::default()
        };
        let actx = crate::app_context::AppContext {
            exe: "codex.exe".to_string(),
            title: "Codex".to_string(),
            window_id: "test-window".to_string(),
            category: "ai".to_string(),
            field_role: String::new(),
            field_subrole: String::new(),
            field_id: String::new(),
            field_text: String::new(),
            selected_text: String::new(),
        };

        let (instruction, is_ai) = effective_smart_instruction_for_app(&s, &actx, "neutral");

        // D-046: окно само по себе обработку не меняет.
        assert!(!is_ai);
        assert!(instruction.is_none());
    }

    /// Раздел «Промпты»: пересборка выключена — поведение ровно как раньше,
    /// вставка не ждёт LLM. Включена — правила целевой модели попадают в
    /// инструкцию и это считается явным opt-in на синхронный рерайт.
    #[test]
    fn prompt_rebuild_is_opt_in_and_carries_vendor_rules() {
        let off = Settings {
            ai_backend: "ollama".into(),
            smart_prompt_enabled: false,
            ..Settings::default()
        };
        assert!(prompt_rebuild_rules_for_app(&off, &app("Claude")).is_none());

        let mut on = Settings {
            prompt_rebuild: true,
            ..off.clone()
        };
        let opus = prompt_rebuild_rules_for_app(&on, &app("Claude")).expect("claude rules");
        let gpt = prompt_rebuild_rules_for_app(&on, &app("ChatGPT")).expect("chatgpt rules");
        assert_ne!(opus, gpt, "у разных сервисов разные правила оформления");

        // Главное требование: правила различаются по НОМЕРУ модели, а не только
        // по семейству. Переключаем Claude на Sonnet — текст обязан смениться.
        on.prompt_models = vec![crate::settings::PromptModelChoice {
            service: "claude".into(),
            model: "claude-sonnet-5".into(),
        }];
        let sonnet = prompt_rebuild_rules_for_app(&on, &app("Claude")).expect("sonnet rules");
        assert_ne!(
            opus, sonnet,
            "Opus и Sonnet обязаны получать разные правила"
        );

        let (instruction, is_ai) = effective_smart_instruction_for_app(&on, &app("Claude"), "ai");
        let instruction = instruction.expect("instruction");
        assert!(is_ai);
        assert!(instruction.contains(sonnet.split(' ').next().expect("первое слово правил")));
        assert!(final_rewrite_eligible(&on, "ai"));

        // Не-AI окно пересборку не получает вовсе.
        assert!(prompt_rebuild_rules_for_app(&on, &app_exe("telegram.exe", "Чат")).is_none());
    }

    /// Своё правило пользователя перекрывает встроенное целиком: иначе в
    /// инструкцию уехали бы обе версии и модель получила противоречие.
    #[test]
    fn user_rule_replaces_builtin_prompt_rules() {
        let s = Settings {
            prompt_rebuild: true,
            ai_backend: "ollama".into(),
            smart_prompt_enabled: false,
            ai_prompt_rules: vec![crate::settings::AiPromptRule {
                pattern: "claude".to_string(),
                prompt: "Только один абзац, без тегов.".to_string(),
            }],
            ..Settings::default()
        };

        assert!(prompt_rebuild_rules_for_app(&s, &app("Claude")).is_none());
        let (instruction, _) = effective_smart_instruction_for_app(&s, &app("Claude"), "ai");
        let instruction = instruction.expect("instruction");
        assert!(instruction.contains("Только один абзац"));

        let builtin = crate::prompt_rules::selected_model(&s, "claude")
            .map(|m| crate::prompt_rules::rules_for(&m))
            .expect("встроенные правила");
        assert!(
            !instruction.contains(&builtin),
            "встроенные правила не должны ехать вместе с пользовательскими"
        );
    }

    /// Промпт со структурой длиннее диктовки в разы — обычный лимит 2× его
    /// зарубал бы. Ослаблен только лимит длины: потеря содержания по-прежнему
    /// отклоняется.
    #[test]
    fn prompt_rebuild_allows_structure_but_still_rejects_lost_content() {
        let said = "сделай кнопку красной";
        let structured = "<задача>Сделать кнопку красной</задача>\n<требования>\n- изменить цвет кнопки на красный\n</требования>";

        assert!(
            !rewrite_grounding(said, structured, RECALL, REWRITE_MAX_EXPANSION).grounded,
            "обычный лимит 2× не пропускает структурный промпт"
        );
        assert!(rewrite_grounding(said, structured, RECALL, PROMPT_REBUILD_MAX_EXPANSION).grounded);

        let lost = "<задача>Сделать кнопку</задача>\n<требования>\n- поменять оформление кнопки\n</требования>";
        assert!(
            !rewrite_grounding(said, lost, RECALL, PROMPT_REBUILD_MAX_EXPANSION).grounded,
            "выпавшее содержательное слово отклоняется и при высоком лимите"
        );
    }

    /// Настроенный бэкенд — согласие ждать модель во всех окнах, кроме кода:
    /// без неё ослышки распознавания в терминале и поле нейросети уходили в
    /// текст как есть. Выключенный бэкенд по-прежнему ничего не блокирует.
    #[test]
    fn configured_backend_rewrites_neutral_and_builtin_ai_windows() {
        let off = Settings {
            smart_prompt_enabled: false,
            ai_prompt_rules: Vec::new(),
            ..Settings::default()
        };
        let actx = app("Claude");
        let (instruction, is_ai) = effective_smart_instruction_for_app(&off, &actx, "ai");
        assert!(is_ai);
        assert!(
            instruction.is_some(),
            "ASR/context still gets prompt shaping"
        );
        assert!(!final_rewrite_eligible(&off, "ai"));
        assert!(!final_rewrite_eligible(&off, "neutral"));

        let on = Settings {
            ai_backend: "ollama".into(),
            ..off
        };
        for tone in ["ai", "neutral", "", "casual", "formal", "work", "doc"] {
            assert!(
                final_rewrite_eligible(&on, tone),
                "с настроенным бэкендом модель зовётся для {tone:?}"
            );
        }
        for tone in ["code", "verbatim"] {
            assert!(
                !final_rewrite_eligible(&on, tone),
                "код и дословный режим модель не трогает: {tone:?}"
            );
        }
        let verbatim = Settings {
            verbatim: true,
            ..on
        };
        assert!(!final_rewrite_eligible(&verbatim, "casual"));
    }

    #[test]
    fn clean_defaults_never_schedule_synchronous_rewrite() {
        let s = Settings::default();

        assert_eq!(s.ai_backend, "off");
        assert_eq!(configured_rewrite_backend(&s), None);
        for tone in [
            "ai",
            "neutral",
            "casual",
            "very_casual",
            "work",
            "formal",
            "doc",
        ] {
            assert!(
                !final_rewrite_eligible(&s, tone),
                "clean install must not schedule a blocking LLM for {tone}"
            );
        }
    }

    #[test]
    fn selected_backend_never_falls_through_to_implicit_ollama() {
        let unavailable_gemini = Settings {
            ai_backend: "gemini".into(),
            ai_api_key: String::new(),
            ollama_url: "http://localhost:11434".into(),
            ..Settings::default()
        };
        assert_eq!(configured_rewrite_backend(&unavailable_gemini), None);

        let configured_gemini = Settings {
            ai_api_key: "configured-for-test".into(),
            ..unavailable_gemini
        };
        assert_eq!(
            configured_rewrite_backend(&configured_gemini),
            Some(RewriteBackendRoute::Gemini)
        );

        let explicit_ollama = Settings {
            ai_backend: "ollama".into(),
            ollama_url: "http://localhost:11434".into(),
            ..Settings::default()
        };
        assert_eq!(
            configured_rewrite_backend(&explicit_ollama),
            Some(RewriteBackendRoute::Ollama)
        );
    }

    #[test]
    fn explicit_ai_rule_with_backend_opts_into_sync_rewrite() {
        let s = Settings {
            ai_backend: "ollama".into(),
            smart_prompt_enabled: false,
            ai_prompt_rules: vec![crate::settings::AiPromptRule {
                pattern: "claude".to_string(),
                prompt: "Делай структурный промпт с критериями готовности.".to_string(),
            }],
            ..Settings::default()
        };
        let actx = app("Claude");

        let (instruction, is_ai) = effective_smart_instruction_for_app(&s, &actx, "ai");

        assert!(is_ai);
        assert!(instruction.is_some());
        assert!(final_rewrite_eligible(&s, "ai"));
    }

    #[test]
    fn asr_prompt_includes_bias_sources_without_snippet_body() {
        let dict = vec![postprocess::Dict {
            term: "виспр флоу".to_string(),
            replacement: "Wispr Flow".to_string(),
        }];
        let snippets = vec![postprocess::Snippet {
            trigger: "sig".to_string(),
            content: "super secret expanded template".to_string(),
            is_template: true,
        }];
        let corrections = vec![postprocess::Correction {
            wrong: "Виспа Фолл".to_string(),
            right: "Wispr Flow".to_string(),
        }];

        let prompt = build_asr_prompt(
            Some("предыдущий хвост про Tauri и whisper.cpp"),
            &dict,
            &snippets,
            &corrections,
        )
        .expect("prompt");

        assert!(prompt.contains("preserve Russian/English"));
        assert!(prompt.contains("Recording stop is not necessarily"));
        assert!(prompt.contains("Previous same-field text tail"));
        assert!(prompt.contains("Wispr Flow"));
        assert!(prompt.contains("VoxFlow"));
        assert!(prompt.contains("sig"));
        assert!(prompt.contains("Виспа Фолл -> Wispr Flow"));
        assert!(!prompt.contains("super secret expanded template"));
        assert!(prompt.chars().count() <= ASR_PROMPT_MAX_CHARS);

        let unfinished =
            build_asr_prompt(Some("Я хочу, чтобы ты"), &[], &[], &[]).expect("unfinished prompt");
        assert!(unfinished.contains("grammatically unfinished"));
        assert!(!unfinished.contains("Я хочу, чтобы ты."));

        let newline_boundary = build_asr_prompt(Some("Я хочу, чтобы ты\n"), &[], &[], &[])
            .expect("newline boundary prompt");
        assert!(newline_boundary.contains("explicit line boundary"));
        assert!(
            !newline_boundary.contains("Previous same-field text tail (grammatically unfinished;")
        );
    }
}

/// Close the privacy-scoped learning window and forget its in-memory field
/// snapshot. No typed text is retained beyond this point.
fn close_correction_capture(ctx: &EngineCtx) {
    ctx.correction_capture_active
        .store(false, Ordering::Release);
    *ctx.last_inject.lock() = None;
}

/// The keyboard hook deliberately sends no key or character. It only marks the
/// last injected field dirty; Accessibility/UIA supplies the resulting value
/// after the user stops typing for a short debounce interval.
fn note_manual_edit(ctx: &EngineCtx) {
    if !ctx.correction_capture_active.load(Ordering::Acquire) {
        return;
    }
    let now = Instant::now();
    let mut slot = ctx.last_inject.lock();
    let Some(last) = slot.as_mut() else {
        ctx.correction_capture_active
            .store(false, Ordering::Release);
        return;
    };
    if now.saturating_duration_since(last.at) > TYPED_CORRECTION_WINDOW {
        *slot = None;
        ctx.correction_capture_active
            .store(false, Ordering::Release);
        return;
    }
    last.mark_manual_edit(now);
}

enum TypedLearningPoll {
    Wait,
    Close,
    Learn(Vec<(String, String)>),
}

enum TypedLearningDecision {
    Wait,
    Stop,
    Persist(Vec<(String, String)>),
}

/// Called while `last_inject` is locked. Consuming the slot and disabling the
/// keyboard signal in this same critical section prevents a new ManualEdit
/// epoch from slipping between a Learn decision and a later cleanup lock.
fn consume_typed_learning_poll_locked(
    slot: &mut Option<LastInject>,
    capture_active: &AtomicBool,
    poll: TypedLearningPoll,
) -> TypedLearningDecision {
    match poll {
        TypedLearningPoll::Wait => TypedLearningDecision::Wait,
        TypedLearningPoll::Close => {
            *slot = None;
            capture_active.store(false, Ordering::Release);
            TypedLearningDecision::Stop
        }
        TypedLearningPoll::Learn(pairs) => {
            *slot = None;
            capture_active.store(false, Ordering::Release);
            TypedLearningDecision::Persist(pairs)
        }
    }
}

fn maybe_learn_typed_correction(ctx: &EngineCtx, current: &crate::app_context::AppContext) {
    if !ctx.correction_capture_active.load(Ordering::Acquire) {
        return;
    }
    let now = Instant::now();
    let decision = {
        let mut slot = ctx.last_inject.lock();
        let poll = match slot.as_mut() {
            Some(last) => typed_learning_poll(last, current, now),
            None => TypedLearningPoll::Close,
        };
        consume_typed_learning_poll_locked(&mut slot, ctx.correction_capture_active.as_ref(), poll)
    };
    let pairs = match decision {
        TypedLearningDecision::Wait | TypedLearningDecision::Stop => return,
        TypedLearningDecision::Persist(pairs) => pairs,
    };
    if pairs.is_empty() {
        return;
    }

    let conn = ctx.db.lock();
    let mut learned = 0u32;
    for (wrong, right) in pairs {
        if db::add_correction(&conn, &wrong, &right).is_ok() {
            learned += 1;
        }
    }
    if learned > 0 {
        dbg_log(&format!("выучено исправлений: {learned}"));
        let _ = ctx
            .app
            .emit("learned", serde_json::json!({ "count": learned }));
    }
}

fn typed_learning_poll(
    last: &mut LastInject,
    current: &crate::app_context::AppContext,
    now: Instant,
) -> TypedLearningPoll {
    let age = now.saturating_duration_since(last.at);
    if age > TYPED_CORRECTION_WINDOW || !last.target_fp.matches(current) {
        return TypedLearningPoll::Close;
    }
    let Some(manual_edit_at) = last.manual_edit_at else {
        return TypedLearningPoll::Wait;
    };
    if now.saturating_duration_since(manual_edit_at) < TYPED_CORRECTION_DEBOUNCE {
        return TypedLearningPoll::Wait;
    }
    if !field_metadata_allows_learning(&last.field_role, &last.field_subrole)
        || !field_metadata_allows_learning(&current.field_role, &current.field_subrole)
    {
        return TypedLearningPoll::Close;
    }

    // An explicit field id is strongest. When a provider exposes no id, a
    // non-empty pre-insert tail becomes the stable anchor; an initially empty,
    // anonymous field is intentionally not learned from.
    let same_known_field = !last.field_id.is_empty()
        && !current.field_id.is_empty()
        && last.field_id == current.field_id;
    let anchored_anonymous_field = !last.field_before.is_empty();
    if !same_known_field && !anchored_anonymous_field {
        return TypedLearningPoll::Close;
    }

    let Some(observed) = current.focused_text_tail(TYPED_CORRECTION_FIELD_LIMIT) else {
        return TypedLearningPoll::Close;
    };
    match last.pending_observation.as_mut() {
        Some(pending) if pending.edit_epoch == manual_edit_at && pending.field_text == observed => {
            if now.saturating_duration_since(pending.observed_at) < TYPED_CORRECTION_CONFIRM {
                return TypedLearningPoll::Wait;
            }
        }
        _ => {
            last.pending_observation = Some(TypedCorrectionObservation {
                field_text: observed,
                edit_epoch: manual_edit_at,
                observed_at: now,
            });
            return TypedLearningPoll::Wait;
        }
    }
    let observed = last
        .pending_observation
        .take()
        .map(|pending| pending.field_text)
        .unwrap_or_default();
    TypedLearningPoll::Learn(typed_correction_pairs_from_field(
        &last.text,
        &last.field_before,
        &observed,
        true,
        age,
    ))
}

fn field_metadata_allows_learning(role: &str, subrole: &str) -> bool {
    let metadata = format!("{role} {subrole}").to_lowercase();
    if ["password", "secure", "credential", "парол", "защищ"]
        .iter()
        .any(|marker| metadata.contains(marker))
    {
        return false;
    }
    ["text", "edit", "document"]
        .iter()
        .any(|marker| metadata.contains(marker))
}

fn compact_learning_text(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn typed_correction_pairs_from_field(
    injected: &str,
    field_before: &str,
    observed_field: &str,
    same_target: bool,
    age: Duration,
) -> Vec<(String, String)> {
    if !same_target || age > TYPED_CORRECTION_WINDOW {
        return Vec::new();
    }
    let Some(edited) = edited_inserted_segment(field_before, observed_field) else {
        return Vec::new();
    };
    if contains_likely_secret(injected) || contains_likely_secret(&edited) {
        return Vec::new();
    }
    learned_correction_pairs(injected, &edited, age)
}

fn edited_inserted_segment(field_before: &str, observed_field: &str) -> Option<String> {
    let before = compact_learning_text(field_before);
    let observed = compact_learning_text(observed_field);
    if observed.is_empty() {
        return None;
    }
    if before.is_empty() {
        return Some(observed);
    }
    if let Some(rest) = observed.strip_prefix(&before) {
        let rest = rest.trim();
        return (!rest.is_empty()).then(|| rest.to_string());
    }

    // AX providers commonly expose the whole field, so dictation inserted at
    // a caret in the middle appears between an unchanged prefix and suffix.
    // Extract only a strongly two-sided region; weak/ambiguous anchors fail
    // closed and cannot create a global correction rule.
    if let Some(middle) = middle_inserted_segment(&before, &observed) {
        return Some(middle);
    }

    // Both detector implementations return a bounded tail. A long pre-existing
    // document may therefore lose its beginning after insertion; match only a
    // sufficiently long suffix anchor and reject the field if it disappeared.
    let anchor: String = before
        .chars()
        .rev()
        .take(96)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    if anchor.chars().count() < 12 {
        return None;
    }
    let index = observed.rfind(&anchor)?;
    let rest = observed[index + anchor.len()..].trim();
    (!rest.is_empty()).then(|| rest.to_string())
}

fn middle_inserted_segment(before: &str, observed: &str) -> Option<String> {
    let before_chars = before.chars().collect::<Vec<_>>();
    let observed_chars = observed.chars().collect::<Vec<_>>();
    let mut prefix = 0usize;
    while prefix < before_chars.len()
        && prefix < observed_chars.len()
        && before_chars[prefix] == observed_chars[prefix]
    {
        prefix += 1;
    }

    let mut suffix = 0usize;
    while suffix < before_chars.len().saturating_sub(prefix)
        && suffix < observed_chars.len().saturating_sub(prefix)
        && before_chars[before_chars.len() - 1 - suffix]
            == observed_chars[observed_chars.len() - 1 - suffix]
    {
        suffix += 1;
    }
    if prefix == 0 || suffix == 0 {
        return None;
    }

    let left_strength = before_chars[..prefix]
        .iter()
        .filter(|ch| ch.is_alphanumeric())
        .count();
    let right_strength = before_chars[before_chars.len() - suffix..]
        .iter()
        .filter(|ch| ch.is_alphanumeric())
        .count();
    if left_strength < 3 || right_strength < 3 || left_strength + right_strength < 8 {
        return None;
    }

    let middle = observed_chars[prefix..observed_chars.len() - suffix]
        .iter()
        .collect::<String>();
    let middle = middle.trim();
    (!middle.is_empty()).then(|| middle.to_string())
}

fn contains_likely_secret(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    if ["-----begin ", "ghp_", "github_pat_", "sk-", "eyj", "aiza"]
        .iter()
        .any(|prefix| lower.contains(prefix))
    {
        return true;
    }
    value.split_whitespace().any(|token| {
        let compact: String = token
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect();
        let has_letter = compact.chars().any(|c| c.is_ascii_alphabetic());
        let has_digit = compact.chars().any(|c| c.is_ascii_digit());
        let digit_count = compact.chars().filter(|c| c.is_ascii_digit()).count();
        (compact.len() >= 20 && has_letter && has_digit) || (13..=19).contains(&digit_count)
    })
}

#[derive(Clone, Debug)]
struct LearnToken {
    raw: String,
    norm: String,
}

fn learned_correction_pairs(injected: &str, edited: &str, age: Duration) -> Vec<(String, String)> {
    if age > TYPED_CORRECTION_WINDOW {
        return Vec::new();
    }
    let wrong = learning_tokens(injected);
    let right = learning_tokens(edited);
    if wrong.is_empty() || right.is_empty() {
        return Vec::new();
    }
    if token_norms_equal(&wrong, &right) {
        let pairs = wrong
            .iter()
            .zip(&right)
            .filter(|(before, after)| before.raw != after.raw)
            .map(|(before, after)| (before.raw.clone(), after.raw.clone()))
            .collect();
        return dedup_learned_pairs(pairs);
    }
    if wrong.len() > 80 || right.len() > 80 {
        return Vec::new();
    }

    let anchors = lcs_token_anchors(&wrong, &right);
    if !correction_edit_is_related(&wrong, &right, &anchors) {
        return Vec::new();
    }
    let mut out = Vec::new();
    if anchors.is_empty() {
        push_learned_span(&mut out, &wrong, &right, SpanBounds::None, age);
        return dedup_learned_pairs(out);
    }

    let mut prev_w = 0usize;
    let mut prev_r = 0usize;
    let mut has_left_anchor = false;
    for (wi, ri) in anchors
        .into_iter()
        .chain(std::iter::once((wrong.len(), right.len())))
    {
        let has_right_anchor = wi < wrong.len() && ri < right.len();
        let bounds = match (has_left_anchor, has_right_anchor) {
            (true, true) => SpanBounds::Both,
            (true, false) | (false, true) => SpanBounds::OneSided,
            (false, false) => SpanBounds::None,
        };
        push_learned_span(
            &mut out,
            &wrong[prev_w..wi],
            &right[prev_r..ri],
            bounds,
            age,
        );
        prev_w = wi.saturating_add(1);
        prev_r = ri.saturating_add(1);
        has_left_anchor |= has_right_anchor;
    }
    dedup_learned_pairs(out)
}

fn correction_edit_is_related(
    wrong: &[LearnToken],
    right: &[LearnToken],
    anchors: &[(usize, usize)],
) -> bool {
    let min_tokens = wrong.len().min(right.len());
    let max_tokens = wrong.len().max(right.len());
    if min_tokens == 0
        || max_tokens.saturating_sub(min_tokens) > 2
        || max_tokens > min_tokens.saturating_mul(2).saturating_add(1)
    {
        return false;
    }
    let similarity = correction_similarity(&join_learn_tokens(wrong), &join_learn_tokens(right));
    if anchors.is_empty() {
        return max_tokens <= 6 && similarity >= 0.30;
    }
    let anchor_ratio = anchors.len() as f32 / min_tokens as f32;
    anchor_ratio >= 0.40 || similarity >= 0.35
}

fn learning_tokens(text: &str) -> Vec<LearnToken> {
    text.split_whitespace()
        .filter_map(|raw| {
            let clean = raw
                .trim_matches(|c: char| !c.is_alphanumeric())
                .trim_matches(|c: char| !c.is_alphanumeric());
            if clean.is_empty() {
                return None;
            }
            Some(LearnToken {
                raw: clean.to_string(),
                norm: clean.to_lowercase(),
            })
        })
        .collect()
}

fn token_norms_equal(a: &[LearnToken], b: &[LearnToken]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.norm == y.norm)
}

fn lcs_token_anchors(a: &[LearnToken], b: &[LearnToken]) -> Vec<(usize, usize)> {
    let m = a.len();
    let n = b.len();
    let mut dp = vec![vec![0usize; n + 1]; m + 1];
    for i in (0..m).rev() {
        for j in (0..n).rev() {
            dp[i][j] = if a[i].norm == b[j].norm {
                dp[i + 1][j + 1] + 1
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }
    let mut anchors = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < m && j < n {
        if a[i].norm == b[j].norm {
            anchors.push((i, j));
            i += 1;
            j += 1;
        } else if dp[i + 1][j] >= dp[i][j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    anchors
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SpanBounds {
    None,
    OneSided,
    Both,
}

fn push_learned_span(
    out: &mut Vec<(String, String)>,
    wrong: &[LearnToken],
    right: &[LearnToken],
    bounds: SpanBounds,
    age: Duration,
) {
    // Accessibility APIs can return only the text before the caret.  In that
    // case a corrected final token looks like a many-to-one replacement that
    // also swallowed the (unobserved) suffix.  Learn only replacement spans
    // with the same token count: this deliberately fails closed instead of
    // teaching a destructive rule from a truncated field snapshot.
    if wrong.is_empty() || right.is_empty() || wrong.len() != right.len() {
        return;
    }
    // A multi-token edit with an unchanged anchor on only one side is
    // indistinguishable from a before-caret snapshot that silently omitted
    // the rest of the sentence. Whole-utterance corrections (no anchors),
    // single-word edits, and phrases bounded on both sides remain learnable.
    if bounds == SpanBounds::OneSided && wrong.len() > 1 {
        return;
    }
    let anchored = bounds != SpanBounds::None;
    if span_pair_valid(wrong, right, anchored, age) {
        out.push((join_learn_tokens(wrong), join_learn_tokens(right)));
    }
    for (w, r) in wrong.iter().zip(right) {
        if span_pair_valid(
            std::slice::from_ref(w),
            std::slice::from_ref(r),
            anchored,
            age,
        ) {
            out.push((w.raw.clone(), r.raw.clone()));
        }
    }
}

fn span_pair_valid(
    wrong: &[LearnToken],
    right: &[LearnToken],
    anchored: bool,
    age: Duration,
) -> bool {
    if wrong.len() > 6 || right.len() > 6 {
        return false;
    }
    let w = join_learn_tokens(wrong);
    let r = join_learn_tokens(right);
    let wc = w.chars().count();
    let rc = r.chars().count();
    if wc < 2 || rc < 2 || wc > 80 || rc > 80 || w.eq_ignore_ascii_case(&r) {
        return false;
    }
    if anchored {
        // Stable surrounding words localize the edit, but a completely
        // unrelated replacement is usually a content rewrite, not an ASR
        // correction. Some Windows TextPattern providers expose only the text
        // before the caret: after a mid-sentence edit, the unseen original
        // suffix must never be absorbed into a learned phrase. Requiring
        // one-to-one, individually related tokens keeps the real correction
        // while dropping that truncated suffix.
        return wrong.len() == right.len()
            && wrong
                .iter()
                .zip(right)
                .all(|(before, after)| correction_similarity(&before.raw, &after.raw) >= 0.20);
    }
    if age > Duration::from_secs(3 * 60) {
        return false;
    }
    correction_similarity(&w, &r) >= 0.30
}

fn correction_similarity(wrong: &str, right: &str) -> f32 {
    let a = rough_latin_key(wrong);
    let b = rough_latin_key(right);
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let dist = levenshtein_chars(&a, &b);
    1.0 - (dist as f32 / a.chars().count().max(b.chars().count()) as f32)
}

fn rough_latin_key(value: &str) -> String {
    let mut out = String::new();
    for ch in value.to_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            continue;
        }
        let mapped = match ch {
            'а' => "a",
            'б' => "b",
            'в' => "v",
            'г' => "g",
            'д' => "d",
            'е' | 'э' => "e",
            'ё' => "yo",
            'ж' => "zh",
            'з' => "z",
            'и' => "i",
            'й' => "y",
            'к' => "k",
            'л' => "l",
            'м' => "m",
            'н' => "n",
            'о' => "o",
            'п' => "p",
            'р' => "r",
            'с' => "s",
            'т' => "t",
            'у' => "u",
            'ф' => "f",
            'х' => "h",
            'ц' => "ts",
            'ч' => "ch",
            'ш' => "sh",
            'щ' => "shch",
            'ы' => "y",
            'ю' => "yu",
            'я' => "ya",
            'ъ' | 'ь' => "",
            _ => "",
        };
        out.push_str(mapped);
    }
    out
}

fn levenshtein_chars(a: &str, b: &str) -> usize {
    let b_chars: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b_chars.len()).collect();
    let mut cur = vec![0usize; b_chars.len() + 1];
    for (i, ca) in a.chars().enumerate() {
        cur[0] = i + 1;
        for (j, cb) in b_chars.iter().enumerate() {
            let cost = usize::from(ca != *cb);
            cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b_chars.len()]
}

fn join_learn_tokens(tokens: &[LearnToken]) -> String {
    tokens
        .iter()
        .map(|t| t.raw.as_str())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Пара похожа на исправление распознавания, а не на продолжение набора.
/// В базе пользователя такие «уроки» портили каждую диктовку: «нет → нетe»
/// (дописал букву другой раскладкой), «модели → моделиэ», «раз → раз».э»,
/// «отличный → отличн» (стёр хвост), «приедете → приедt» (D-068).
fn learned_pair_plausible(wrong: &str, right: &str) -> bool {
    let clean = |v: &str| {
        v.chars()
            .all(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '\'' | '’'))
    };
    let mixed_script = |v: &str| {
        v.split_whitespace().any(|t| {
            t.chars().any(|c| c.is_ascii_alphabetic())
                && t.chars().any(|c| ('\u{0400}'..='\u{04FF}').contains(&c))
        })
    };
    let (w, r) = (wrong.to_lowercase(), right.to_lowercase());
    clean(wrong)
        && clean(right)
        && !mixed_script(right)
        // Смена одного регистра («openai» → «OpenAI») - настоящая правка.
        && (w == r || !(r.starts_with(&w) || w.starts_with(&r) || r.ends_with(&w) || w.ends_with(&r)))
}

fn dedup_learned_pairs(pairs: Vec<(String, String)>) -> Vec<(String, String)> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (wrong, right) in pairs {
        if !learned_pair_plausible(&wrong, &right) {
            continue;
        }
        let key = (wrong.to_lowercase(), right.to_lowercase());
        if seen.insert(key) {
            out.push((wrong, right));
        }
    }
    out
}

#[cfg(test)]
mod correction_learning_tests {
    use super::*;

    /// D-068: пары из настоящей базы пользователя - продолжение набора и
    /// обрезки не применяются, настоящие исправления остаются.
    #[test]
    fn typing_continuations_are_not_corrections() {
        for (w, r) in [
            ("нет", "нетe"),
            ("модели", "моделиэ"),
            ("раз", "раз».э"),
            ("бизнесе", "бизнесе.ъ"),
            ("отличный", "отличн"),
            ("Думаем", "Дума"),
            ("Писа", "иса"),
            ("приедете", "приедt"),
            ("XI", "XрI"),
            ("Trobox", "вrobox"),
            ("вайп-ход", "вайп-r"),
            ("кому-то", "кому-то.э"),
            ("бинг", "инг"),
        ] {
            assert!(!learned_pair_plausible(w, r), "{w} -> {r}");
        }
        for (w, r) in [
            ("бапе", "бабе"),
            ("виспа фолл", "Wispr Flow"),
            ("гитхаб", "GitHub"),
        ] {
            assert!(learned_pair_plausible(w, r), "{w} -> {r}");
        }
    }

    fn has_pair(pairs: &[(String, String)], wrong: &str, right: &str) -> bool {
        pairs.iter().any(|(w, r)| w == wrong && r == right)
    }

    fn field_context(
        exe: &str,
        window_id: &str,
        field_id: &str,
        text: &str,
    ) -> crate::app_context::AppContext {
        crate::app_context::AppContext {
            exe: exe.into(),
            title: "Editor".into(),
            window_id: window_id.into(),
            category: "work".into(),
            field_role: "UIAEdit".into(),
            field_subrole: "textpattern".into(),
            field_id: field_id.into(),
            field_text: text.into(),
            selected_text: String::new(),
        }
    }

    fn last_inject(
        context: &crate::app_context::AppContext,
        text: &str,
        before: &str,
        at: Instant,
    ) -> LastInject {
        LastInject {
            text: text.into(),
            at,
            target_fp: context.target_fingerprint(),
            field_id: context.field_id.clone(),
            field_role: context.field_role.clone(),
            field_subrole: context.field_subrole.clone(),
            field_before: before.into(),
            manual_edit_at: Some(at + Duration::from_millis(100)),
            pending_observation: None,
        }
    }

    #[test]
    fn learns_whole_brand_phrase_without_shared_tokens() {
        let pairs = learned_correction_pairs("Виспа Фолл", "Wispr Flow", Duration::from_secs(30));

        assert!(has_pair(&pairs, "Виспа Фолл", "Wispr Flow"));
    }

    #[test]
    fn learns_changed_phrase_between_stable_anchors() {
        let pairs = learned_correction_pairs(
            "открой Виспа Фолл пожалуйста",
            "открой Wispr Flow пожалуйста",
            Duration::from_secs(90),
        );

        assert!(has_pair(&pairs, "Виспа Фолл", "Wispr Flow"));
    }

    #[test]
    fn learns_short_phonetic_single_word_correction() {
        let pairs = learned_correction_pairs("фу", "foo", Duration::from_secs(15));

        assert!(has_pair(&pairs, "фу", "foo"));
    }

    #[test]
    fn ordinary_backspace_and_typed_replacement_learns_without_clipboard() {
        let at = Instant::now();
        let start = field_context("editor.exe", "window-1", "field-1", "");
        let mut last = last_inject(&start, "виспа", "", at);
        // This is the Accessibility value after ordinary Backspace + typing;
        // no clipboard value participates in the decision.
        let current = field_context("editor.exe", "window-1", "field-1", "Wispr");

        assert!(matches!(
            typed_learning_poll(&mut last, &current, at + Duration::from_secs(1)),
            TypedLearningPoll::Wait
        ));
        let TypedLearningPoll::Learn(pairs) =
            typed_learning_poll(&mut last, &current, at + Duration::from_millis(1_400))
        else {
            panic!("stable typed edit must be evaluated");
        };
        assert!(has_pair(&pairs, "виспа", "Wispr"));
    }

    #[test]
    fn partial_word_snapshot_never_learns_before_the_final_edit_epoch() {
        let at = Instant::now();
        let start = field_context("editor.exe", "window-1", "field-1", "");
        let mut last = last_inject(&start, "cat", "", at);
        let partial = field_context("editor.exe", "window-1", "field-1", "ca");

        // The first post-debounce snapshot is only a candidate; it cannot
        // persist cat -> ca on its own.
        assert!(matches!(
            typed_learning_poll(&mut last, &partial, at + Duration::from_secs(1)),
            TypedLearningPoll::Wait
        ));

        // The final `r` is a new typing epoch and invalidates the partial
        // candidate before the next Accessibility poll.
        last.mark_manual_edit(at + Duration::from_millis(1_100));
        let final_text = field_context("editor.exe", "window-1", "field-1", "car");
        assert!(matches!(
            typed_learning_poll(&mut last, &final_text, at + Duration::from_millis(1_900)),
            TypedLearningPoll::Wait
        ));
        let TypedLearningPoll::Learn(pairs) =
            typed_learning_poll(&mut last, &final_text, at + Duration::from_millis(2_300))
        else {
            panic!("two stable final snapshots must be learned");
        };
        assert!(has_pair(&pairs, "cat", "car"), "{pairs:?}");
        assert!(!has_pair(&pairs, "cat", "ca"), "{pairs:?}");
    }

    #[test]
    fn terminal_learning_poll_consumes_capture_in_one_locked_step() {
        let at = Instant::now();
        let start = field_context("editor.exe", "window-1", "field-1", "");
        let active = AtomicBool::new(true);
        let mut slot = Some(last_inject(&start, "cat", "", at));

        assert!(matches!(
            consume_typed_learning_poll_locked(&mut slot, &active, TypedLearningPoll::Wait),
            TypedLearningDecision::Wait
        ));
        assert!(slot.is_some());
        assert!(active.load(Ordering::Acquire));

        let decision = consume_typed_learning_poll_locked(
            &mut slot,
            &active,
            TypedLearningPoll::Learn(vec![("cat".into(), "car".into())]),
        );
        let TypedLearningDecision::Persist(pairs) = decision else {
            panic!("learn must return the pairs for persistence");
        };
        assert!(has_pair(&pairs, "cat", "car"));
        assert!(slot.is_none());
        assert!(!active.load(Ordering::Acquire));

        active.store(true, Ordering::Release);
        slot = Some(last_inject(&start, "cat", "", at));
        assert!(matches!(
            consume_typed_learning_poll_locked(&mut slot, &active, TypedLearningPoll::Close),
            TypedLearningDecision::Stop
        ));
        assert!(slot.is_none());
        assert!(!active.load(Ordering::Acquire));
    }

    #[test]
    fn live_reconciled_final_uses_pre_dictation_prefix_for_phrase_edit() {
        let pairs = typed_correction_pairs_from_field(
            "открой Виспа Фолл пожалуйста",
            "Черновик: ",
            "Черновик: открой Wispr Flow пожалуйста",
            true,
            Duration::from_secs(20),
        );
        assert!(has_pair(&pairs, "Виспа Фолл", "Wispr Flow"));
    }

    #[test]
    fn correction_inserted_at_middle_caret_uses_unchanged_prefix_and_suffix() {
        let pairs = typed_correction_pairs_from_field(
            "cat",
            "hello  tail",
            "hello car tail",
            true,
            Duration::from_secs(10),
        );
        assert!(has_pair(&pairs, "cat", "car"), "{pairs:?}");
    }

    #[test]
    fn case_only_brand_edit_is_learned() {
        let pairs = typed_correction_pairs_from_field(
            "wispr flow",
            "",
            "Wispr Flow",
            true,
            Duration::from_secs(10),
        );
        assert!(has_pair(&pairs, "wispr", "Wispr"));
        assert!(has_pair(&pairs, "flow", "Flow"));
    }

    #[test]
    fn changed_window_or_field_closes_learning_window() {
        let at = Instant::now();
        let start = field_context("editor.exe", "window-1", "field-1", "");
        let mut last = last_inject(&start, "виспа", "", at);
        let other_window = field_context("browser.exe", "window-2", "field-1", "Wispr");
        let other_field = field_context("editor.exe", "window-1", "field-2", "Wispr");

        assert!(matches!(
            typed_learning_poll(&mut last, &other_window, at + Duration::from_secs(1)),
            TypedLearningPoll::Close
        ));
        assert!(matches!(
            typed_learning_poll(&mut last, &other_field, at + Duration::from_secs(1)),
            TypedLearningPoll::Close
        ));
    }

    #[test]
    fn secure_field_closes_without_reading_or_learning() {
        let at = Instant::now();
        let start = field_context("browser.exe", "window-1", "field-1", "");
        let mut last = last_inject(&start, "секрет", "", at);
        let mut secure = field_context("browser.exe", "window-1", "field-1", "do-not-store");
        secure.field_subrole = "password secure credential".into();

        assert!(matches!(
            typed_learning_poll(&mut last, &secure, at + Duration::from_secs(1)),
            TypedLearningPoll::Close
        ));
    }

    #[test]
    fn rejects_unrelated_new_text() {
        let pairs = learned_correction_pairs("привет", "password", Duration::from_secs(15));

        assert!(pairs.is_empty(), "{pairs:?}");
    }

    #[test]
    fn rejects_stale_typed_edit() {
        let pairs = learned_correction_pairs("Виспа Фолл", "Wispr Flow", Duration::from_secs(121));

        assert!(pairs.is_empty());
    }

    #[test]
    fn plain_append_is_not_mistaken_for_phrase_correction() {
        let pairs = typed_correction_pairs_from_field(
            "Готово",
            "",
            "Готово, отправь дальше",
            true,
            Duration::from_secs(10),
        );
        assert!(pairs.is_empty());
    }

    #[test]
    fn truncated_before_caret_snapshot_is_not_learned_as_a_phrase_replacement() {
        let pairs = typed_correction_pairs_from_field(
            "открой виспа фолл пожалуйста сейчас",
            "",
            "открой Wispr",
            true,
            Duration::from_secs(10),
        );
        assert!(pairs.is_empty());
    }

    #[test]
    fn one_token_truncated_before_caret_snapshot_is_not_overlearned() {
        let pairs = typed_correction_pairs_from_field(
            "пожалуйста открой виспа фолл сейчас",
            "",
            "пожалуйста открой Wispr Flow",
            true,
            Duration::from_secs(10),
        );
        assert!(pairs.is_empty(), "{pairs:?}");
    }

    #[test]
    fn balanced_before_caret_snapshot_is_not_overlearned() {
        let pairs = typed_correction_pairs_from_field(
            "пожалуйста открой виспа сейчас",
            "",
            "пожалуйста открой Wispr Flow",
            true,
            Duration::from_secs(10),
        );
        assert!(pairs.is_empty(), "{pairs:?}");
    }

    #[test]
    fn one_sided_single_word_correction_remains_learnable() {
        let pairs = typed_correction_pairs_from_field(
            "открой виспа",
            "",
            "открой Wispr",
            true,
            Duration::from_secs(10),
        );
        assert!(has_pair(&pairs, "виспа", "Wispr"), "{pairs:?}");
    }

    #[test]
    fn corrected_middle_word_with_hidden_suffix_is_not_overlearned() {
        let pairs = typed_correction_pairs_from_field(
            "hello cat tail",
            "",
            "hello car",
            true,
            Duration::from_secs(10),
        );
        assert!(pairs.is_empty(), "{pairs:?}");
    }

    #[test]
    fn unchanged_field_is_a_noop() {
        let pairs = typed_correction_pairs_from_field(
            "Wispr Flow",
            "Черновик: ",
            "Черновик: Wispr Flow",
            true,
            Duration::from_secs(10),
        );
        assert!(pairs.is_empty());
    }

    #[test]
    fn likely_secret_tokens_are_never_learned() {
        let pairs = typed_correction_pairs_from_field(
            "токен",
            "",
            "ghp_1234567890abcdefghijklmnop",
            true,
            Duration::from_secs(10),
        );
        assert!(pairs.is_empty());
    }
}
