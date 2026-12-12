//! Exercise the real packaged overlay in WebView2, WKWebView or WebKitGTK.
//! Simulate the last keystroke in an isolated textarea. CI also reads back the OS clipboard.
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
              const last = [...words].reverse().find(w => w.textContent.trim());
              const view = viewport?.getBoundingClientRect();
              const word = last?.getBoundingClientRect();
              const warning = document.querySelector('.aq-stream-warning')?.getBoundingClientRect();
              if (warning) ok = ok && !!view && warning.height > 0 && warning.bottom <= view.top + 1;
              ok = ok && !!view && !!word &&
                word.right > view.left && word.left < view.right &&
                word.bottom > view.top && word.top < view.bottom &&
                viewport.scrollHeight - viewport.scrollTop - viewport.clientHeight <= 2;
              // The multiline case starts with two words, a blank line and
              // the next paragraph. TextContent alone misses misplaced words.
              if (expected.includes('\n\n')) {{
                const first = words[0].getClientRects()[0];
                const lastOnLine = words[1].getClientRects()[0];
                const next = words[2].getClientRects()[0];
                const line = parseFloat(getComputedStyle(viewport).lineHeight);
                ok = ok && Math.abs(first.top - lastOnLine.top) < 1 &&
                  next.top - first.top >= 2 * line - 1;
              }}
              const field = document.createElement('textarea');
              document.body.appendChild(field);
              field.setRangeText(expected, 0, 0, 'end');
              ok = ok && field.value === shown;
              field.remove();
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
        check(app, &results, "", false)?;
        if index >= 5 {
            let paused = index == 6;
            let mut shown = 0;
            let mut progressed = false;
            let mut first_phrase_seen = false;
            let expected = lexical_words(text);
            let recognized = replay(app, seq, paused, |words, elapsed| {
                eprintln!("synthetic speech: at {elapsed}ms displayed {words:?}");
                let actual = lexical_words(words);
                ensure!(
                    expected.starts_with(&actual),
                    "transient substitution: {words}"
                );
                ensure!(actual.len() >= shown, "speech preview shortened: {words}");
                first_phrase_seen |= actual.len() == 3 && elapsed < SECOND_PHRASE_MS;
                check(app, &results, words, false)?;
                progressed |= shown > 0 && actual.len() > shown;
                shown = actual.len();
                Ok(())
            })?;
            ensure!(recognized == *text, "unexpected final: {recognized}");
            ensure!(progressed, "speech preview did not grow");
            if paused {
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
            check(app, &results, draft, false)?;
        }
        app.emit("status", json!({"status":"transcribing","seq":seq}))?;
        if index == 3 {
            app.emit("error", json!({"message":"Микрофон очень тихий — поднимите уровень записи в настройках звука"}))?;
            check(app, &results, "Не удаляй текст после паузы", false)?;
        }
        if index == 2 {
            app.emit(
                "partial",
                json!({"recognized":true,"settled":true,"seq":seq,"text":text}),
            )?;
            check(app, &results, text, false)?;
        }
        let start = Instant::now();
        ensure!(
            show_before_insert(app, text, seq, None),
            "overlay did not acknowledge the exact text before insertion in case {seq}"
        );
        let elapsed = start.elapsed().as_millis();
        check(app, &results, text, true)?;
        app.emit(
            "partial",
            json!({"recognized":true,"seq":seq,"text":"старое"}),
        )?;
        inject_keep_clipboard(text, "clipboard")?;
        let queue = dry_log();
        ensure!(
            queue.len() == index + 1 && queue[index] == *text,
            "wrong or duplicated insert"
        );
        let transferred = if std::env::var("VOXFLOW_QA_CLIPBOARD").as_deref() == Ok("1") {
            let actual = ci_clipboard(&queue[index])?;
            ensure!(actual == queue[index], "system clipboard mismatch");
            eprintln!("system clipboard case {seq}: matched");
            actual
        } else {
            queue[index].clone()
        };
        check(app, &results, &transferred, true)?;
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
    std::env::set_var("VOXFLOW_INJECT_DRY", "1");
    let (a, b) = mpsc::channel::<()>();
    let (c, d) = mpsc::channel::<bool>();
    tauri::Builder::default()
        .manage(a)
        .manage(c)
        .invoke_handler(tauri::generate_handler![qa_result, overlay_box])
        .setup(move |app| {
            let app = app.handle().clone();
            thread::spawn(move || {
                let result = exercise(&app, b, d);
                if let Err(e) = &result {
                    eprintln!("native overlay failed: {e:#}");
                }
                app.exit(i32::from(result.is_err()));
            });
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("overlay QA runtime");
}
