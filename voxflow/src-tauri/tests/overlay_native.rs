//! Exercise the real packaged overlay in WebView2, WKWebView or WebKitGTK.
//! Only the last, system-wide paste is simulated in an isolated textarea.
use anyhow::{ensure, Context, Result};
use serde_json::json;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Listener, Manager, State};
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

fn exercise(app: &AppHandle, ready: Receiver<()>, results: Receiver<bool>) -> Result<()> {
    ready
        .recv_timeout(Duration::from_secs(25))
        .context("overlay startup")?;
    // Synthetic eSpeak NG (ru, rate 145), no microphone or user data.
    let (ticks, recognized) = replay(std::path::Path::new("tests/synthetic-ru.wav"))?;
    eprintln!("synthetic speech: ticks={ticks:?}, recognized={recognized:?}");
    ensure!(
        recognized.trim_end_matches('.').to_lowercase() == "сегодня хорошая погода",
        "unexpected speech result"
    );
    let cases = [
        "Да.".to_string(),
        "Не удаляй текст после паузы.".to_string(),
        "  Вторая строка.\n\nEnglish + русский 42 🙂  ".to_string(),
        "Длинная фраза с паузой. ".repeat(120) + "Конец.",
        "Короткий итог.".to_string(),
        recognized.clone(),
    ];
    for (index, text) in cases.iter().enumerate() {
        let seq = index as u64 + 1;
        app.emit(
            "status",
            json!({"status":"recording","seq":seq,"latched":index==1}),
        )?;
        app.emit(
            "partial",
            live_partial_payload("эхо", "", "эхо", seq - 1, None),
        )?;
        check(app, &results, "", false)?;
        if index == 5 {
            let mut agreement = DraftAgreement::default();
            let mut shown = String::new();
            for tick in &ticks {
                if let Some(words) = agreement.observe(tick) {
                    ensure!(
                        recognized
                            .to_lowercase()
                            .starts_with(&words.trim_end_matches('.').to_lowercase()),
                        "transient substitution: {words}"
                    );
                    app.emit(
                        "partial",
                        live_partial_payload(&words, "", &words, seq, Some("ru")),
                    )?;
                    check(app, &results, &words, false)?;
                    shown = words;
                }
            }
            ensure!(!shown.is_empty(), "no words appeared during speech");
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
        if index == 2 {
            app.emit(
                "partial",
                json!({"recognized":true,"settled":true,"seq":seq,"text":text}),
            )?;
            check(app, &results, text, false)?;
        }
        let (tx, rx) = mpsc::channel();
        let id = app.listen(format!("preview-painted-{seq}"), move |_| {
            let _ = tx.send(());
        });
        let start = Instant::now();
        show_before_insert(app, text, seq, None);
        let elapsed = start.elapsed().as_millis();
        rx.recv_timeout(Duration::from_secs(2))
            .context("no paint confirmation")?;
        app.unlisten(id);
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
        check(app, &results, &queue[index], true)?;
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
