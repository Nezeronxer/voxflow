//! Exercise the real packaged overlay in WebView2, WKWebView or WebKitGTK.
//! On disposable CI runners, paste into a focused textarea inside the test window.
use anyhow::{ensure, Context, Result};
use serde_json::json;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager, State};
use voxflow_lib::overlay_qa::*;

#[tauri::command]
fn overlay_box(ready: State<'_, Sender<()>>) {
    let _ = ready.send(());
}

#[tauri::command]
fn qa_result(value: bool, result: State<'_, Sender<bool>>) {
    let _ = result.send(value);
}

fn check(app: &AppHandle, results: &Receiver<bool>, text: &str, insert: bool) -> Result<()> {
    let script = format!(
        r#"(() => {{
          const expected = {};
          const insert = {};
          requestAnimationFrame(() => requestAnimationFrame(() => {{
            const words = Array.from(document.querySelectorAll('.aq-w'));
            const shown = words.map(w => w.textContent).join('');
            let ok = shown === expected && words.every(w => w.getClientRects().length && +getComputedStyle(w).opacity > 0);
            if (insert) {{
              const viewport = document.querySelector('.aq-text');
              const button = document.querySelector('.aq-accept');
              const rect = button?.getBoundingClientRect();
              ok = ok && button?.textContent.trim() === 'Вставить' && rect?.height > 0 &&
                rect.left >= 0 && rect.right <= innerWidth && rect.bottom <= innerHeight;
              if (viewport) viewport.scrollTop = viewport.scrollHeight;
              const last = [...words].reverse().find(w => w.textContent.trim());
              const view = viewport?.getBoundingClientRect();
              const word = last?.getBoundingClientRect();
              const warning = document.querySelector('.aq-stream-warning')?.getBoundingClientRect();
              if (warning) ok = ok && !!view && warning.height > 0 && warning.bottom <= view.top + 1;
              ok = ok && !!view && !!word &&
                word.right > view.left && word.left < view.right &&
                word.bottom > view.top && word.top < view.bottom &&
                viewport.scrollHeight - viewport.scrollTop - viewport.clientHeight <= 2;
              // TextContent alone misses misplaced words in a paragraph.
              if (expected.includes('\n\n')) {{
                const count = expected.split('\n\n')[0].trim().split(/\s+/).length;
                const first = words[0].getClientRects()[0];
                const lastOnLine = words[count - 1].getClientRects()[0];
                const next = words[count].getClientRects()[0];
                const line = parseFloat(getComputedStyle(viewport).lineHeight);
                ok = ok && Math.abs(first.top - lastOnLine.top) < 1 &&
                  next.top - first.top >= 2 * line - 1;
              }}
            }}
            window.__TAURI_INTERNALS__.invoke('qa_result', {{ value: ok }});
          }}));
        }})()"#,
        json!(text),
        insert
    );
    app.get_webview_window("overlay")
        .context("overlay")?
        .eval(script)?;
    ensure!(
        results.recv_timeout(Duration::from_secs(5))?,
        "rendered text mismatch"
    );
    Ok(())
}

// A hosted test must verify a real paste event. A local run must never send
// keys, change the clipboard, or focus another application.
fn hosted_paste() -> bool {
    std::env::var("VOXFLOW_QA_PASTE").as_deref() == Ok("1")
        && std::env::var("GITHUB_ACTIONS").as_deref() == Ok("true")
        && std::env::var("RUNNER_ENVIRONMENT").as_deref() == Ok("github-hosted")
}

fn paste_into_test_field(app: &AppHandle, results: &Receiver<bool>, text: &str) -> Result<()> {
    ensure!(hosted_paste());
    let window = app.get_webview_window("overlay").context("overlay")?;
    window.set_focus()?;
    window.as_ref().set_focus()?;
    window.eval(
        r#"(() => {
        const field = document.createElement('textarea');
        field.id = 'qa-target';
        field.style.cssText = 'position:fixed;left:0;top:0;width:8px;height:8px';
        document.body.appendChild(field);
        field.dataset.pastes = '0';
        field.addEventListener('paste', e => {
            if (e.isTrusted) field.dataset.pastes = String(Number(field.dataset.pastes) + 1);
        });
        const deadline = performance.now() + 2500;
        function focusField() {
            field.focus();
            const value = document.hasFocus() && document.activeElement === field;
            if (value || performance.now() >= deadline) {
                window.__TAURI_INTERNALS__.invoke('qa_result', { value });
            } else requestAnimationFrame(focusField);
        }
        requestAnimationFrame(focusField);
    })()"#,
    )?;
    ensure!(
        results.recv_timeout(Duration::from_secs(5))? && window.is_focused()?,
        "test field did not acquire focus"
    );
    #[cfg(not(target_os = "macos"))]
    inject_keep_clipboard(text, "clipboard")?;
    #[cfg(target_os = "macos")]
    if post_event_allowed() {
        inject_keep_clipboard(text, "clipboard")?;
        eprintln!("macOS paste via Cmd+V");
    } else {
        // Hosted macOS generally has no Accessibility grant. Use the same
        // pasteboard worker and invoke Paste on our WKWebView, without
        // prompting for permission or sending any system-wide keystrokes.
        set_clipboard_text(text)?;
        window.with_webview(|webview| {
            use objc2::{msg_send, runtime::AnyObject};
            // SAFETY: Tauri supplies a live WKWebView on the main thread.
            unsafe {
                let view = &*webview.inner().cast::<AnyObject>();
                let _: () = msg_send![view, paste: None::<&AnyObject>];
            }
        })?;
        eprintln!("macOS paste via WKWebView");
    }
    ensure!(
        arboard::Clipboard::new()?.get_text()? == text,
        "system clipboard mismatch"
    );
    window.eval(r#"(() => {
        const field = document.getElementById('qa-target');
        const deadline = performance.now() + 2500;
        function verify() {
            if (!field.value && performance.now() < deadline) {
                requestAnimationFrame(verify);
                return;
            }
            const shown = Array.from(document.querySelectorAll('.aq-w'), w => w.textContent).join('');
            const value = field.dataset.pastes === '1' && field.value === shown;
            field.remove();
            window.__TAURI_INTERNALS__.invoke('qa_result', { value });
        }
        requestAnimationFrame(verify);
    })()"#)?;
    ensure!(
        results.recv_timeout(Duration::from_secs(5))?,
        "native paste mismatch"
    );
    Ok(())
}

fn lexical_words(text: &str) -> Vec<String> {
    text.split_whitespace()
        .map(|w| {
            w.trim_matches(|c: char| !c.is_alphanumeric())
                .to_lowercase()
        })
        .collect()
}

fn exercise(app: &AppHandle, ready: Receiver<()>, results: Receiver<bool>) -> Result<()> {
    ready
        .recv_timeout(Duration::from_secs(25))
        .context("overlay startup")?;
    // Synthetic eSpeak NG (ru, rate 145), no microphone or user data.
    let cases = [
        "Да.".to_string(),
        "Не удаляй текст после паузы.".to_string(),
        "  Вторая строка.\n\nEnglish + русский 42 🙂  ".to_string(),
        "Длинная фраза с паузой. ".repeat(120) + "Конец.",
        "Короткий итог.".to_string(),
        "Сегодня хорошая погода.".to_string(),
        "Сегодня хорошая погода. Моя вторая фраза.".to_string(),
        "Сегодня хорошая погода.\n\nМоя вторая фраза.".to_string(),
    ];
    for (index, text) in cases.iter().enumerate() {
        let seq = index as u64 + 1;
        if index == 1 {
            app.emit("error", json!({"message":"Предыдущая запись не удалась"}))?;
        }
        app.emit(
            "status",
            json!({"status":"recording","seq":seq,"latched":index==1}),
        )?;
        app.emit(
            "partial",
            live_partial_payload("эхо", "", "эхо", seq - 1, None),
        )?;
        app.emit(
            "partial",
            json!({"seq":seq,"text":"сырой черновик","processed":false}),
        )?;
        check(app, &results, "", false)?;
        if index >= 5 {
            let second_phrase_ms = match index {
                6 => Some(4500),
                7 => Some(13300),
                _ => None,
            };
            let mut shown = 0;
            let mut progressed = false;
            let mut first_phrase_seen = false;
            let expected = lexical_words(text);
            let recognized = replay(app, seq, second_phrase_ms, |words, elapsed| {
                eprintln!("synthetic speech: at {elapsed}ms recognized internally {words:?}");
                let actual = lexical_words(words);
                ensure!(
                    expected.starts_with(&actual),
                    "transient substitution: {words}"
                );
                ensure!(actual.len() >= shown, "speech preview shortened: {words}");
                first_phrase_seen |=
                    actual.len() == 3 && second_phrase_ms.is_some_and(|t| elapsed < t);
                if actual.len() > 3 {
                    ensure!(
                        words.contains("\n\n") == text.contains("\n\n"),
                        "preview paragraph mismatch"
                    );
                }
                check(app, &results, "", false)?;
                progressed |= shown > 0 && actual.len() > shown;
                shown = actual.len();
                Ok(())
            })?;
            ensure!(recognized == *text, "unexpected final: {recognized}");
            ensure!(progressed, "speech preview did not grow");
            if second_phrase_ms.is_some() {
                ensure!(
                    first_phrase_seen,
                    "first phrase missing before next utterance"
                );
                ensure!(shown == expected.len(), "last word missing before stop");
            }
        } else if index != 0 {
            let draft = "Не удаляй текст после паузы";
            app.emit(
                "partial",
                live_partial_payload(draft, "", draft, seq, Some("ru")),
            )?;
            app.emit(
                "partial",
                live_partial_payload("Не удаляй", "", "Не удаляй", seq, None),
            )?;
            app.emit("status", json!({"status":"idle","seq":seq-1}))?;
            check(app, &results, "", false)?;
        }
        app.emit("status", json!({"status":"transcribing","seq":seq}))?;
        if index == 3 {
            app.emit("error", json!({"message":"Микрофон очень тихий — поднимите уровень записи в настройках звука"}))?;
            check(app, &results, "", false)?;
        }
        if index == 2 {
            app.emit(
                "partial",
                json!({"processed":true,"recognized":true,"settled":true,"seq":seq,"text":text}),
            )?;
            check(app, &results, "", false)?;
        }
        if index == 1 {
            // A cold WebView may not paint for several hundred milliseconds.
            // Delay its frames without stalling the UI thread or changing text.
            app.get_webview_window("overlay").context("overlay")?.eval(
                r#"(() => {
                const frame = window.requestAnimationFrame;
                const resume = performance.now() + 350;
                window.requestAnimationFrame = cb => frame.call(window, function defer(t) {
                    if (performance.now() < resume) frame.call(window, defer);
                    else cb(t);
                });
                setTimeout(() => { window.requestAnimationFrame = frame; }, 350);
            })()"#,
            )?;
        }
        let start = Instant::now();
        let attempts: &[(bool, bool)] = match index {
            0 => &[(false, false), (false, true)],
            4 => &[(true, true), (false, true)],
            _ => &[(false, true)],
        };
        for &(retry, accept) in attempts {
            let worker = app.clone();
            let ready = text.clone();
            let (tx, rx) = mpsc::channel();
            thread::spawn(move || {
                let _ = tx.send(if retry {
                    ask_retry(&worker, seq, || true)
                } else {
                    show_before_insert(&worker, &ready, seq, None, || true)
                });
            });
            let window = app.get_webview_window("overlay").context("overlay")?;
            window.eval(r#"(() => {
                const deadline = performance.now() + 4500;
                function waitReady() {
                    const button = document.querySelector('.aq-accept');
                    if (button && !button.disabled || performance.now() > deadline) {
                        window.__TAURI_INTERNALS__.invoke('qa_result', { value: !!button && !button.disabled });
                    } else requestAnimationFrame(waitReady);
                }
                waitReady();
            })()"#)?;
            ensure!(
                results.recv_timeout(Duration::from_secs(6))?,
                "missing confirmation buttons"
            );
            if index == 0 && !accept {
                thread::sleep(Duration::from_millis(2200));
            }
            ensure!(
                matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
                "automatic decision"
            );
            if !hosted_paste() {
                ensure!(dry_log().len() == index, "paste before confirmation");
            }
            let expected = if retry {
                "Не удалось обработать текст."
            } else {
                text
            };
            check(app, &results, expected, !retry)?;
            app.emit(
                "partial",
                json!({"processed":true,"recognized":true,"seq":seq,"text":"старое"}),
            )?;
            check(app, &results, expected, !retry)?;
            if retry {
                window.eval(
                    r#"window.__TAURI_INTERNALS__.invoke('qa_result', {
                    value: document.querySelector('.aq-accept').textContent.trim() === 'Повторить'
                })"#,
                )?;
                ensure!(
                    results.recv_timeout(Duration::from_secs(5))?,
                    "missing retry action"
                );
            }
            window.eval(if accept {
                "document.querySelector('.aq-accept').click()"
            } else {
                "document.querySelector('.aq-review-actions button').click()"
            })?;
            ensure!(
                rx.recv_timeout(Duration::from_secs(6))?? == accept,
                "wrong decision"
            );
            if !accept || retry {
                check(app, &results, "", false)?;
                // The following decision is a separate gesture, outside the double-click window.
                thread::sleep(Duration::from_millis(600));
            }
        }
        let elapsed = start.elapsed().as_millis();
        if hosted_paste() {
            paste_into_test_field(app, &results, text)
                .with_context(|| format!("paste case {seq}"))?;
            eprintln!("system clipboard case {seq}: matched, native paste matched");
        } else {
            inject_keep_clipboard(text, "clipboard")?;
            let queue = dry_log();
            ensure!(
                queue.len() == index + 1 && queue[index] == *text,
                "wrong or duplicated insert"
            );
        }
        emit_final_preview(app, text, seq, None);
        app.emit("status", json!({"status":"idle","seq":seq}))?;
        app.emit("partial", live_partial_payload("эхо", "", "эхо", seq, None))?;
        check(app, &results, text, false)?;
        println!(
            "native overlay {} case {seq}: matched, prepare wait {elapsed}ms",
            std::env::consts::OS
        );
    }
    Ok(())
}

fn main() {
    // Set before starting *any* workers. Never send input to the user's desktop.
    let hosted = hosted_paste();
    assert!(
        hosted || std::env::var("VOXFLOW_QA_PASTE").as_deref() != Ok("1"),
        "native paste requires a disposable GitHub runner"
    );
    std::env::set_var("VOXFLOW_INJECT_DRY", if hosted { "0" } else { "1" });
    let (a, b) = mpsc::channel::<()>();
    let (c, d) = mpsc::channel::<bool>();
    tauri::Builder::default()
        .manage(a)
        .manage(c)
        .manage(voxflow_lib::review::ReviewGate::default())
        .invoke_handler(tauri::generate_handler![
            qa_result,
            overlay_box,
            voxflow_lib::review::review_decision
        ])
        .setup(move |app| {
            let app = app.handle().clone();
            thread::spawn(move || {
                if let Err(e) = exercise(&app, b, d) {
                    // macOS may report a normal termination for AppHandle::exit(1).
                    // Never let a failed assertion appear as a successful CI job.
                    eprintln!("native overlay failed: {e:#}");
                    std::process::exit(1);
                }
                app.exit(0);
            });
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("overlay QA runtime");
}
