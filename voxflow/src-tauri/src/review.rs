//! A click authorizes exactly one displayed result. No text comes back from the webview.
use parking_lot::Mutex;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager, State, WebviewWindow};

#[derive(Default)]
pub struct ReviewGate(Mutex<Slot>);

#[derive(Default)]
struct Slot {
    id: u64,
    pending: Option<Sender<bool>>,
}

impl ReviewGate {
    fn begin(&self, current: impl FnOnce() -> bool) -> Option<(u64, Receiver<bool>)> {
        let (tx, rx) = mpsc::channel();
        let mut slot = self.0.lock();
        if !current() {
            return None;
        }
        slot.id += 1;
        slot.pending = Some(tx);
        Some((slot.id, rx))
    }

    fn decide(&self, id: u64, accept: bool) -> bool {
        let mut slot = self.0.lock();
        slot.id == id
            && slot
                .pending
                .take()
                .is_some_and(|tx| tx.send(accept).is_ok())
    }
}

#[tauri::command]
pub fn review_decision(
    window: WebviewWindow,
    gate: State<'_, ReviewGate>,
    id: u64,
    accept: bool,
) -> bool {
    window.label() == "overlay" && gate.decide(id, accept)
}

pub(crate) fn wait(
    app: &AppHandle,
    mut payload: serde_json::Value,
    current: impl Fn() -> bool,
) -> anyhow::Result<bool> {
    let gate = app.state::<ReviewGate>();
    let Some((id, rx)) = gate.begin(&current) else {
        return Ok(false);
    };
    payload["reviewId"] = id.into();
    let result = (|| {
        let mut next = std::time::Instant::now();
        while current() {
            // A webview can be recreated while the speaker is reviewing a long phrase.
            if std::time::Instant::now() >= next {
                anyhow::ensure!(
                    app.get_webview_window("overlay").is_some(),
                    "Плашка проверки недоступна"
                );
                let review = if payload["retry"] == true {
                    "retry"
                } else {
                    "ready"
                };
                app.emit(
                    "status",
                    serde_json::json!({
                        "seq": payload["seq"], "status": "transcribing", "review": review
                    }),
                )?;
                app.emit_to("overlay", "partial", &payload)?;
                next = std::time::Instant::now() + Duration::from_secs(2);
            }
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(accepted) => return Ok(accepted && current()),
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
        Ok(false)
    })();
    gate.decide(id, false);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_timeout_or_previous_click_can_approve_another_result() {
        let gate = ReviewGate::default();
        let (first, a) = gate.begin(|| true).unwrap();
        assert_eq!(
            a.recv_timeout(Duration::from_millis(10)),
            Err(RecvTimeoutError::Timeout)
        );
        let (second, b) = gate.begin(|| true).unwrap();
        assert!(a.recv().is_err());
        assert!(gate.begin(|| false).is_none());
        assert!(!gate.decide(first, true));
        assert!(gate.decide(second, false));
        assert!(!b.recv().unwrap());
        assert!(!gate.decide(second, true));
        let (third, c) = gate.begin(|| true).unwrap();
        assert!(gate.decide(third, true));
        assert!(!gate.decide(third, true));
        assert!(c.recv().unwrap());
        assert!(c.recv().is_err());
    }
}
