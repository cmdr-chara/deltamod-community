use serde_json::Value;
use std::{sync::Mutex, time::Duration};
use tauri::{Emitter, Manager};

const WIN_RES_ALERT_QUIET_PERIOD: Duration = Duration::from_millis(150);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ResizeAlertWindowEvent {
    Resized,
    Destroyed,
    Ignore,
}

pub(crate) fn resize_alert_window_event(
    window_label: &str,
    event: &tauri::WindowEvent,
) -> ResizeAlertWindowEvent {
    if window_label != "main" {
        return ResizeAlertWindowEvent::Ignore;
    }
    match event {
        tauri::WindowEvent::Resized(_) => ResizeAlertWindowEvent::Resized,
        tauri::WindowEvent::Destroyed => ResizeAlertWindowEvent::Destroyed,
        _ => ResizeAlertWindowEvent::Ignore,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ResizeAlertSchedule {
    worker_id: u64,
    generation: u64,
    start_worker: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ResizeAlertCompletion {
    Emit,
    Continue,
    Stop,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ResizeAlertMainThreadAction {
    Complete { worker_id: u64, generation: u64 },
    Destroyed,
}

#[derive(Debug, Default)]
struct ResizeAlertTracker {
    generation: u64,
    active_worker: Option<u64>,
}

impl ResizeAlertTracker {
    fn advance(&mut self) -> u64 {
        self.generation = self.generation.saturating_add(1);
        self.generation
    }

    fn resized(&mut self) -> ResizeAlertSchedule {
        let generation = self.advance();
        let (worker_id, start_worker) = match self.active_worker {
            Some(worker_id) => (worker_id, false),
            None => {
                self.active_worker = Some(generation);
                (generation, true)
            }
        };
        ResizeAlertSchedule {
            worker_id,
            generation,
            start_worker,
        }
    }

    fn complete(&mut self, worker_id: u64, generation: u64) -> ResizeAlertCompletion {
        if self.active_worker != Some(worker_id) {
            return ResizeAlertCompletion::Stop;
        }
        if self.generation != generation {
            return ResizeAlertCompletion::Continue;
        }
        self.active_worker = None;
        ResizeAlertCompletion::Emit
    }

    fn cancel(&mut self) {
        self.advance();
        self.active_worker = None;
    }
}

#[derive(Clone, Copy, Debug)]
struct ResizeAlertSignal {
    generation: u64,
    observed_at: tokio::time::Instant,
}

struct ResizeAlertWorker {
    id: u64,
    sender: tokio::sync::watch::Sender<ResizeAlertSignal>,
}

#[derive(Default)]
struct ResizeAlertRuntime {
    tracker: ResizeAlertTracker,
    worker: Option<ResizeAlertWorker>,
}

impl ResizeAlertRuntime {
    fn schedule(
        &mut self,
        observed_at: tokio::time::Instant,
    ) -> Option<(u64, tokio::sync::watch::Receiver<ResizeAlertSignal>)> {
        let mut schedule = self.tracker.resized();
        let mut signal = ResizeAlertSignal {
            generation: schedule.generation,
            observed_at,
        };
        if !schedule.start_worker {
            let reset = self.worker.as_ref().is_some_and(|worker| {
                worker.id == schedule.worker_id && worker.sender.send(signal).is_ok()
            });
            if reset {
                return None;
            }

            self.tracker.cancel();
            self.worker = None;
            schedule = self.tracker.resized();
            signal.generation = schedule.generation;
        }

        let (sender, receiver) = tokio::sync::watch::channel(signal);
        self.worker = Some(ResizeAlertWorker {
            id: schedule.worker_id,
            sender,
        });
        Some((schedule.worker_id, receiver))
    }

    fn complete(&mut self, worker_id: u64, generation: u64) -> ResizeAlertCompletion {
        let completion = self.tracker.complete(worker_id, generation);
        if completion != ResizeAlertCompletion::Continue
            && self
                .worker
                .as_ref()
                .is_some_and(|worker| worker.id == worker_id)
        {
            self.worker = None;
        }
        completion
    }

    fn cancel(&mut self) {
        self.tracker.cancel();
        self.worker = None;
    }

    fn cancel_worker(&mut self, worker_id: u64) {
        if self.tracker.active_worker == Some(worker_id) {
            self.cancel();
        }
    }
}

#[derive(Default)]
pub(crate) struct ResizeAlertCoalescer {
    runtime: Mutex<ResizeAlertRuntime>,
}

impl ResizeAlertCoalescer {
    pub(crate) fn resized(&self, window: &tauri::Window) {
        let task = self
            .runtime
            .lock()
            .ok()
            .and_then(|mut runtime| runtime.schedule(tokio::time::Instant::now()));
        if let Some((worker_id, receiver)) = task {
            let window = window.clone();
            std::mem::drop(tauri::async_runtime::spawn(run_resize_alert_worker(
                window, worker_id, receiver,
            )));
        }
    }

    fn complete(&self, worker_id: u64, generation: u64) -> ResizeAlertCompletion {
        let Ok(mut runtime) = self.runtime.lock() else {
            return ResizeAlertCompletion::Stop;
        };
        runtime.complete(worker_id, generation)
    }

    fn cancel(&self) {
        if let Ok(mut runtime) = self.runtime.lock() {
            runtime.cancel();
        }
    }

    fn cancel_worker(&self, worker_id: u64) {
        if let Ok(mut runtime) = self.runtime.lock() {
            runtime.cancel_worker(worker_id);
        }
    }
}

pub(crate) fn handle_resize_alert_main_thread_action<F>(
    coalescer: &ResizeAlertCoalescer,
    action: ResizeAlertMainThreadAction,
    emit: F,
) -> ResizeAlertCompletion
where
    F: FnOnce(),
{
    let completion = match action {
        ResizeAlertMainThreadAction::Complete {
            worker_id,
            generation,
        } => coalescer.complete(worker_id, generation),
        ResizeAlertMainThreadAction::Destroyed => {
            coalescer.cancel();
            ResizeAlertCompletion::Stop
        }
    };
    if completion == ResizeAlertCompletion::Emit {
        emit();
    }
    completion
}

fn win_res_alert_payload() -> Value {
    Value::Array(Vec::new())
}

async fn run_resize_alert_worker(
    window: tauri::Window,
    worker_id: u64,
    mut receiver: tokio::sync::watch::Receiver<ResizeAlertSignal>,
) {
    loop {
        let signal = *receiver.borrow_and_update();
        let deadline = signal.observed_at + WIN_RES_ALERT_QUIET_PERIOD;
        match tokio::time::timeout_at(deadline, receiver.changed()).await {
            Ok(Ok(())) => continue,
            Ok(Err(_)) => return,
            Err(_) => {
                let emit_window = window.clone();
                let (completion_tx, completion_rx) = tokio::sync::oneshot::channel();
                let queued = window.run_on_main_thread(move || {
                    let completion = emit_window
                        .app_handle()
                        .try_state::<ResizeAlertCoalescer>()
                        .map(|coalescer| {
                            handle_resize_alert_main_thread_action(
                                &coalescer,
                                ResizeAlertMainThreadAction::Complete {
                                    worker_id,
                                    generation: signal.generation,
                                },
                                || {
                                    let _ =
                                        emit_window.emit("winResAlert", win_res_alert_payload());
                                },
                            )
                        })
                        .unwrap_or(ResizeAlertCompletion::Stop);
                    let _ = completion_tx.send(completion);
                });
                if queued.is_err() {
                    if let Some(coalescer) = window.app_handle().try_state::<ResizeAlertCoalescer>()
                    {
                        coalescer.cancel_worker(worker_id);
                    }
                    return;
                }
                let completion = match completion_rx.await {
                    Ok(completion) => completion,
                    Err(_) => {
                        if let Some(coalescer) =
                            window.app_handle().try_state::<ResizeAlertCoalescer>()
                        {
                            coalescer.cancel_worker(worker_id);
                        }
                        return;
                    }
                };
                match completion {
                    ResizeAlertCompletion::Emit => return,
                    ResizeAlertCompletion::Continue => continue,
                    ResizeAlertCompletion::Stop => return,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pending_resize_alert(
        coalescer: &ResizeAlertCoalescer,
    ) -> (
        u64,
        ResizeAlertSignal,
        tokio::sync::watch::Receiver<ResizeAlertSignal>,
    ) {
        let (worker_id, mut receiver) = coalescer
            .runtime
            .lock()
            .unwrap()
            .schedule(tokio::time::Instant::now())
            .unwrap();
        let signal = *receiver.borrow_and_update();
        (worker_id, signal, receiver)
    }

    #[test]
    fn resize_alert_burst_completes_only_the_latest_generation() {
        let mut runtime = ResizeAlertRuntime::default();
        let first_at = tokio::time::Instant::now();
        let (worker_id, mut receiver) = runtime.schedule(first_at).unwrap();
        let first = *receiver.borrow_and_update();
        let latest_at = first_at + Duration::from_millis(20);

        assert!(runtime
            .schedule(first_at + Duration::from_millis(10))
            .is_none());
        assert!(runtime.schedule(latest_at).is_none());
        let latest = *receiver.borrow_and_update();
        assert_eq!(latest.generation, first.generation + 2);
        assert_eq!(latest.observed_at, latest_at);
        assert_eq!(
            runtime.complete(worker_id, first.generation),
            ResizeAlertCompletion::Continue
        );
        assert_eq!(
            runtime.complete(worker_id, latest.generation),
            ResizeAlertCompletion::Emit
        );
        assert_eq!(
            runtime.complete(worker_id, latest.generation),
            ResizeAlertCompletion::Stop
        );
    }

    #[test]
    fn separated_resize_alert_bursts_each_complete_once() {
        let mut runtime = ResizeAlertRuntime::default();
        let first_at = tokio::time::Instant::now();
        let (first_worker, mut first_receiver) = runtime.schedule(first_at).unwrap();
        let first = *first_receiver.borrow_and_update();
        let mut emissions = usize::from(
            runtime.complete(first_worker, first.generation) == ResizeAlertCompletion::Emit,
        );
        assert!(first_receiver.has_changed().is_err());

        let (second_worker, mut second_receiver) = runtime
            .schedule(first_at + WIN_RES_ALERT_QUIET_PERIOD + Duration::from_millis(1))
            .unwrap();
        let second = *second_receiver.borrow_and_update();
        assert_ne!(first_worker, second_worker);
        emissions += usize::from(
            runtime.complete(second_worker, second.generation) == ResizeAlertCompletion::Emit,
        );
        assert_eq!(emissions, 2);
    }

    #[test]
    fn resize_alert_non_main_and_non_resize_window_events_schedule_nothing() {
        let resize = tauri::WindowEvent::Resized(tauri::PhysicalSize::new(1100, 720));
        let events = [
            resize_alert_window_event("secondary", &resize),
            resize_alert_window_event("main", &tauri::WindowEvent::Focused(true)),
            resize_alert_window_event("main", &tauri::WindowEvent::Destroyed),
        ];

        assert_eq!(
            events
                .iter()
                .filter(|event| **event == ResizeAlertWindowEvent::Resized)
                .count(),
            0
        );
        assert_eq!(events[2], ResizeAlertWindowEvent::Destroyed);
    }

    #[test]
    fn cancelled_resize_alert_generation_cannot_emit() {
        let mut runtime = ResizeAlertRuntime::default();
        let (worker_id, mut receiver) = runtime.schedule(tokio::time::Instant::now()).unwrap();
        let scheduled = *receiver.borrow_and_update();

        runtime.cancel();
        assert!(receiver.has_changed().is_err());
        assert_eq!(
            runtime.complete(worker_id, scheduled.generation),
            ResizeAlertCompletion::Stop
        );
    }

    #[test]
    fn resize_alert_decision_releases_the_lock_before_emission() {
        let coalescer = ResizeAlertCoalescer::default();
        let (worker_id, signal, _receiver) = pending_resize_alert(&coalescer);
        let emitted = std::cell::Cell::new(false);

        let completion = handle_resize_alert_main_thread_action(
            &coalescer,
            ResizeAlertMainThreadAction::Complete {
                worker_id,
                generation: signal.generation,
            },
            || {
                assert!(coalescer.runtime.try_lock().is_ok());
                emitted.set(true);
            },
        );

        assert_eq!(completion, ResizeAlertCompletion::Emit);
        assert!(emitted.get());
    }

    #[test]
    fn queued_resize_alert_destroy_prevents_emission() {
        let coalescer = ResizeAlertCoalescer::default();
        let (worker_id, signal, receiver) = pending_resize_alert(&coalescer);
        let emissions = std::cell::Cell::new(0);

        assert_eq!(
            handle_resize_alert_main_thread_action(
                &coalescer,
                ResizeAlertMainThreadAction::Destroyed,
                || emissions.set(emissions.get() + 1),
            ),
            ResizeAlertCompletion::Stop
        );
        assert!(receiver.has_changed().is_err());
        assert_eq!(
            handle_resize_alert_main_thread_action(
                &coalescer,
                ResizeAlertMainThreadAction::Complete {
                    worker_id,
                    generation: signal.generation,
                },
                || emissions.set(emissions.get() + 1),
            ),
            ResizeAlertCompletion::Stop
        );
        assert_eq!(emissions.get(), 0);
    }

    #[test]
    fn queued_resize_alert_emit_cannot_run_after_destroy() {
        let coalescer = ResizeAlertCoalescer::default();
        let (worker_id, signal, _receiver) = pending_resize_alert(&coalescer);
        let destroyed = std::cell::Cell::new(false);
        let emissions = std::cell::Cell::new(0);

        assert_eq!(
            handle_resize_alert_main_thread_action(
                &coalescer,
                ResizeAlertMainThreadAction::Complete {
                    worker_id,
                    generation: signal.generation,
                },
                || {
                    assert!(!destroyed.get());
                    emissions.set(emissions.get() + 1);
                },
            ),
            ResizeAlertCompletion::Emit
        );
        destroyed.set(true);
        handle_resize_alert_main_thread_action(
            &coalescer,
            ResizeAlertMainThreadAction::Destroyed,
            || emissions.set(emissions.get() + 1),
        );
        assert_eq!(
            handle_resize_alert_main_thread_action(
                &coalescer,
                ResizeAlertMainThreadAction::Complete {
                    worker_id,
                    generation: signal.generation,
                },
                || emissions.set(emissions.get() + 1),
            ),
            ResizeAlertCompletion::Stop
        );
        assert_eq!(emissions.get(), 1);
    }

    #[test]
    fn resize_alert_preserves_the_legacy_empty_array_payload() {
        assert_eq!(win_res_alert_payload(), Value::Array(Vec::new()));
    }
}
