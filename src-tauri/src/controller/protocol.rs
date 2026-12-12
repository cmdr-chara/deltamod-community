use super::*;

#[derive(Debug)]
pub(super) struct ProtocolQueueInner {
    pub(super) app_ready: bool,
    pub(super) generation: u64,
    pub(super) page_finished_generation: Option<u64>,
    pub(super) renderer_subscribed_generation: Option<u64>,
    pub(super) worker_running: bool,
    pub(super) next_operation_id: u64,
    pub(super) active: Option<ActiveProtocolOperation>,
    pub(super) shutdown: bool,
    pub(super) pending: VecDeque<CommunityAction>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ProtocolOperationPhase {
    Dequeued,
    Running,
}

#[derive(Debug)]
pub(super) struct ActiveProtocolOperation {
    pub(super) operation_id: u64,
    pub(super) generation: u64,
    pub(super) phase: ProtocolOperationPhase,
    pub(super) action: CommunityAction,
    pub(super) cancellation: watch::Sender<bool>,
}

#[derive(Debug)]
pub(super) struct ProtocolWork {
    pub(super) operation_id: u64,
    pub(super) generation: u64,
    pub(super) action: CommunityAction,
    pub(super) cancellation: watch::Receiver<bool>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ProtocolCompletion {
    Current,
    Stale,
}

#[derive(Debug)]
pub struct ProtocolLaunchState {
    inner: Mutex<ProtocolQueueInner>,
    workers: Mutex<Vec<tauri::async_runtime::JoinHandle<()>>>,
}

impl Default for ProtocolLaunchState {
    fn default() -> Self {
        Self {
            inner: Mutex::new(ProtocolQueueInner {
                app_ready: false,
                generation: 0,
                page_finished_generation: None,
                renderer_subscribed_generation: None,
                worker_running: false,
                next_operation_id: 0,
                active: None,
                shutdown: false,
                pending: VecDeque::new(),
            }),
            workers: Mutex::new(Vec::new()),
        }
    }
}

impl ProtocolLaunchState {
    pub(super) fn renderer_ready(inner: &ProtocolQueueInner) -> bool {
        inner.page_finished_generation == Some(inner.generation)
            && inner.renderer_subscribed_generation == Some(inner.generation)
    }

    pub(super) fn start_if_ready(inner: &mut ProtocolQueueInner) -> bool {
        if inner.app_ready
            && Self::renderer_ready(inner)
            && !inner.worker_running
            && !inner.shutdown
            && !inner.pending.is_empty()
        {
            inner.worker_running = true;
            true
        } else {
            false
        }
    }

    pub(super) fn enqueue(&self, action: CommunityAction) -> Result<bool, ()> {
        let mut inner = self.inner.lock().map_err(|_| ())?;
        if inner.shutdown || inner.pending.len() >= MAX_QUEUE_ITEMS {
            return Err(());
        }
        inner.pending.push_back(action);
        Ok(Self::start_if_ready(&mut inner))
    }

    pub(super) fn app_ready(&self) -> bool {
        let Ok(mut inner) = self.inner.lock() else {
            return false;
        };
        if inner.shutdown {
            return false;
        }
        inner.app_ready = true;
        Self::start_if_ready(&mut inner)
    }

    pub(super) fn cancel_active(inner: &mut ProtocolQueueInner, requeue_dequeued: bool) {
        if let Some(active) = inner.active.take() {
            let _ = active.cancellation.send(true);
            if requeue_dequeued && active.phase == ProtocolOperationPhase::Dequeued {
                inner.pending.push_front(active.action);
            }
        }
    }

    pub(super) fn invalidate_renderer(inner: &mut ProtocolQueueInner, requeue_dequeued: bool) {
        inner.generation = inner.generation.wrapping_add(1).max(1);
        inner.page_finished_generation = None;
        inner.renderer_subscribed_generation = None;
        Self::cancel_active(inner, requeue_dequeued);
    }

    pub(super) fn renderer_loading(&self) -> u64 {
        let Ok(mut inner) = self.inner.lock() else {
            return 0;
        };
        if !inner.shutdown {
            Self::invalidate_renderer(&mut inner, true);
        }
        inner.generation
    }

    pub(super) fn renderer_finished(&self) -> bool {
        let Ok(mut inner) = self.inner.lock() else {
            return false;
        };
        if inner.shutdown {
            return false;
        }
        inner.page_finished_generation = Some(inner.generation);
        Self::start_if_ready(&mut inner)
    }

    pub(super) fn renderer_subscription(&self) -> Option<u64> {
        let inner = self.inner.lock().ok()?;
        (!inner.shutdown).then_some(inner.generation)
    }

    pub(super) fn renderer_subscribed(&self, generation: u64) -> Option<bool> {
        let mut inner = self.inner.lock().ok()?;
        if inner.shutdown || inner.generation != generation {
            return None;
        }
        inner.renderer_subscribed_generation = Some(generation);
        Some(Self::start_if_ready(&mut inner))
    }

    pub(super) fn renderer_ready_now(&self) -> bool {
        self.inner
            .lock()
            .is_ok_and(|inner| !inner.shutdown && Self::renderer_ready(&inner))
    }

    pub(super) fn renderer_unloading(&self, generation: u64) -> bool {
        let Ok(mut inner) = self.inner.lock() else {
            return false;
        };
        if inner.shutdown || inner.generation != generation {
            return false;
        }
        Self::invalidate_renderer(&mut inner, true);
        true
    }

    pub(super) fn next(&self) -> Option<ProtocolWork> {
        let Ok(mut inner) = self.inner.lock() else {
            return None;
        };
        if !inner.app_ready || !Self::renderer_ready(&inner) || inner.shutdown {
            inner.worker_running = false;
            return None;
        }
        if inner.active.is_some() {
            return None;
        }
        let Some(action) = inner.pending.pop_front() else {
            inner.worker_running = false;
            return None;
        };
        inner.next_operation_id = inner.next_operation_id.wrapping_add(1).max(1);
        let operation_id = inner.next_operation_id;
        let generation = inner.generation;
        let (cancellation, receiver) = watch::channel(false);
        inner.active = Some(ActiveProtocolOperation {
            operation_id,
            generation,
            phase: ProtocolOperationPhase::Dequeued,
            action: action.clone(),
            cancellation,
        });
        Some(ProtocolWork {
            operation_id,
            generation,
            action,
            cancellation: receiver,
        })
    }

    pub(super) fn begin(&self, operation_id: u64, generation: u64) -> bool {
        let Ok(mut inner) = self.inner.lock() else {
            return false;
        };
        if inner.shutdown || inner.generation != generation || !Self::renderer_ready(&inner) {
            return false;
        }
        let Some(active) = inner.active.as_mut() else {
            return false;
        };
        if active.operation_id != operation_id
            || active.generation != generation
            || active.phase != ProtocolOperationPhase::Dequeued
            || *active.cancellation.borrow()
        {
            return false;
        }
        active.phase = ProtocolOperationPhase::Running;
        true
    }

    pub(super) fn complete(&self, operation_id: u64, generation: u64) -> ProtocolCompletion {
        let Ok(mut inner) = self.inner.lock() else {
            return ProtocolCompletion::Stale;
        };
        let current = inner.active.as_ref().is_some_and(|active| {
            active.operation_id == operation_id
                && active.generation == generation
                && active.phase == ProtocolOperationPhase::Running
        }) && inner.generation == generation
            && Self::renderer_ready(&inner)
            && !inner.shutdown;
        if inner.active.as_ref().is_some_and(|active| {
            active.operation_id == operation_id && active.generation == generation
        }) {
            inner.active = None;
        }
        if current {
            ProtocolCompletion::Current
        } else {
            ProtocolCompletion::Stale
        }
    }

    pub(super) fn emit_for_generation<F>(&self, generation: u64, emit: F) -> bool
    where
        F: FnOnce(),
    {
        let Ok(inner) = self.inner.lock() else {
            return false;
        };
        if inner.shutdown || inner.generation != generation || !Self::renderer_ready(&inner) {
            return false;
        }
        emit();
        true
    }

    pub(super) fn own_worker(&self, handle: tauri::async_runtime::JoinHandle<()>) {
        let Ok(inner) = self.inner.lock() else {
            handle.abort();
            return;
        };
        if inner.shutdown {
            handle.abort();
            return;
        }
        let Ok(mut workers) = self.workers.lock() else {
            handle.abort();
            return;
        };
        workers.retain(|worker| !worker.inner().is_finished());
        workers.push(handle);
    }

    pub(super) fn shutdown(&self) {
        let inner = self.inner.lock();
        if let Ok(mut inner) = inner {
            inner.shutdown = true;
            inner.app_ready = false;
            inner.page_finished_generation = None;
            inner.renderer_subscribed_generation = None;
            inner.pending.clear();
            Self::cancel_active(&mut inner, false);
            if let Ok(workers) = self.workers.lock() {
                for worker in workers.iter() {
                    worker.abort();
                }
            }
        } else if let Ok(workers) = self.workers.lock() {
            for worker in workers.iter() {
                worker.abort();
            }
        }
    }

    #[cfg(test)]
    pub(super) fn pending_len(&self) -> usize {
        self.inner
            .lock()
            .map(|inner| inner.pending.len())
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub(super) fn active_phase(&self) -> Option<ProtocolOperationPhase> {
        self.inner
            .lock()
            .ok()
            .and_then(|inner| inner.active.as_ref().map(|active| active.phase))
    }
}

#[derive(Debug, Eq, PartialEq)]
pub(super) enum HandoffArgument {
    Protocol(CommunityAction),
    Local(OsString),
    RejectedProtocol,
}

pub(super) fn looks_like_community_protocol(value: &str) -> bool {
    value
        .get(..COMMUNITY_PROTOCOL_PREFIX.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(COMMUNITY_PROTOCOL_PREFIX))
}

pub(super) fn classify_handoff_argument(value: OsString) -> HandoffArgument {
    let Some(raw) = value.to_str() else {
        return HandoffArgument::Local(value);
    };
    if !looks_like_community_protocol(raw) {
        return HandoffArgument::Local(value);
    }
    match parse_protocol_action(raw) {
        Ok(action) => HandoffArgument::Protocol(action),
        Err(_) => HandoffArgument::RejectedProtocol,
    }
}

pub(super) fn parse_protocol_action(raw: &str) -> Result<CommunityAction, ()> {
    if let Ok(action) = parse_deep_link(raw) {
        if let CommunityAction::Import {
            file_id, source, ..
        } = &action
        {
            if !crate::channels::import_download::protocol_source_matches_file_id(source, *file_id)
            {
                return Err(());
            }
        }
        return Ok(action);
    }

    if raw.len() > MAX_URI_BYTES || raw.contains(['?', '#']) || raw.chars().any(char::is_control) {
        return Err(());
    }
    let legacy = raw.strip_prefix("deltamod-community://gb/Mod/").ok_or(())?;
    let (item, source) = legacy.split_once('/').ok_or(())?;
    if item.is_empty() || !item.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(());
    }
    let item_id = item.parse::<u32>().map_err(|_| ())?;
    if item_id == 0 || item_id > MAX_ID {
        return Err(());
    }
    let file_id = crate::channels::import_download::protocol_source_file_id(source).ok_or(())?;
    Ok(CommunityAction::Import {
        item_id,
        file_id,
        source: source.to_owned(),
    })
}

pub(super) fn queue_protocol_action(app: &AppHandle, action: CommunityAction) {
    let Some(state) = app.try_state::<ProtocolLaunchState>() else {
        return;
    };
    let launch_item_id = match &action {
        CommunityAction::Launch { item_id } => Some(*item_id),
        CommunityAction::Import { .. } => None,
    };
    match state.enqueue(action) {
        Ok(start_worker) => {
            if let Some(item_id) = launch_item_id {
                let _ = crate::write_protocol_queue_smoke_evidence(
                    app,
                    item_id,
                    state.renderer_ready_now(),
                );
            }
            if start_worker {
                start_protocol_worker(app.clone());
            }
        }
        Err(()) => emit_protocol_failure(app),
    }
}

#[cfg(target_os = "macos")]
pub(super) fn queue_protocol_url(app: &AppHandle, raw: &str) {
    match parse_protocol_action(raw) {
        Ok(action) => queue_protocol_action(app, action),
        Err(_) => emit_protocol_failure(app),
    }
}

/// URLs that launched the app, read from the deep-link plugin at setup. macOS can
/// also replay them through `RunEvent::Opened`, so each is skipped once there.
#[cfg(target_os = "macos")]
pub(super) static STARTUP_PROTOCOL_URLS: std::sync::Mutex<Vec<String>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(target_os = "macos")]
pub(super) fn take_startup_protocol_url(raw: &str) -> bool {
    let Ok(mut urls) = STARTUP_PROTOCOL_URLS.lock() else {
        return false;
    };
    match urls.iter().position(|url| url == raw) {
        Some(index) => {
            urls.remove(index);
            true
        }
        None => false,
    }
}

pub(super) fn route_handoff_arguments<I>(app: &AppHandle, args: I)
where
    I: IntoIterator<Item = OsString>,
{
    let mut local = Vec::new();
    for arg in args {
        match classify_handoff_argument(arg) {
            HandoffArgument::Protocol(action) => queue_protocol_action(app, action),
            HandoffArgument::Local(arg) => local.push(arg),
            HandoffArgument::RejectedProtocol => {}
        }
    }
    local_import::handle_args(app, local);
}

/// Accept handoffs only from Tauri's single-instance plugin. The first argv
/// item is the executable path; it is never interpreted as an import. Every
/// remaining protocol argument still crosses `parse_protocol_action`, and local
/// files still cross the existing extension/path validation boundary.
pub fn protocol_second_instance(app: &AppHandle, args: Vec<String>) {
    local_import::focus_main(app);
    route_handoff_arguments(app, args.into_iter().skip(1).map(OsString::from));
}

pub(super) fn start_protocol_worker(app: AppHandle) {
    let worker_app = app.clone();
    let handle = tauri::async_runtime::spawn_blocking(move || run_protocol_worker(worker_app));
    if let Some(state) = app.try_state::<ProtocolLaunchState>() {
        state.own_worker(handle);
    } else {
        handle.abort();
    }
}

pub(super) fn run_protocol_worker(app: AppHandle) {
    loop {
        let work = {
            let Some(state) = app.try_state::<ProtocolLaunchState>() else {
                return;
            };
            state.next()
        };
        let Some(ProtocolWork {
            operation_id,
            generation,
            action,
            cancellation,
        }) = work
        else {
            return;
        };
        let Some(protocol_state) = app.try_state::<ProtocolLaunchState>() else {
            return;
        };
        if !protocol_state.begin(operation_id, generation) {
            continue;
        }
        match action {
            CommunityAction::Import {
                item_id,
                file_id,
                source,
            } => {
                local_import::focus_main(&app);
                protocol_state.emit_for_generation(generation, || {
                    let _ = app.emit("page", "goc-dl");
                });
                let result = app
                    .try_state::<crate::state::AppState>()
                    .ok_or(())
                    .and_then(|state| {
                        let dialogs =
                            deltamod_tauri_os_adapters::tauri_adapter::TauriDialogBackend::new(
                                &app,
                            )
                            .with_translator(crate::localization::text);
                        let with_current_generation = |emit: &mut dyn FnMut()| {
                            protocol_state.emit_for_generation(generation, emit);
                        };
                        crate::channels::import_download::run_protocol_import(
                            &app,
                            &state,
                            &dialogs,
                            crate::channels::import_download::ProtocolImportRequest {
                                item_id,
                                file_id,
                                source_url: &source,
                            },
                            &cancellation,
                            &with_current_generation,
                        )
                        .map_err(|_| ())
                    });
                let completion = protocol_state.complete(operation_id, generation);
                if completion == ProtocolCompletion::Current {
                    protocol_state.emit_for_generation(generation, || {
                        if result == Ok(json!(true)) {
                            let _ = app.emit("refresh", Value::Null);
                        } else if result.is_err() {
                            emit_protocol_failure(&app);
                            let _ = app.emit("page", "main");
                        }
                    });
                }
            }
            CommunityAction::Launch { item_id } => {
                local_import::focus_main(&app);
                if protocol_state.complete(operation_id, generation) == ProtocolCompletion::Current
                {
                    if let Err(code) = crate::write_protocol_smoke_evidence(
                        &app,
                        item_id,
                        operation_id,
                        generation,
                    ) {
                        eprintln!("[protocol-smoke] {code}");
                    }
                }
            }
        }
    }
}

pub(super) fn emit_protocol_failure(app: &AppHandle) {
    let _ = app.emit(
        "gplog",
        json!({"log": crate::localization::text(PROTOCOL_FAILURE_MESSAGE), "percent": -1.0}),
    );
}

pub fn protocol_app_ready(app: &AppHandle) {
    if app
        .try_state::<ProtocolLaunchState>()
        .is_some_and(|state| state.app_ready())
    {
        start_protocol_worker(app.clone());
    }
}

pub fn protocol_renderer_loading(app: &AppHandle) {
    if let Some(state) = app.try_state::<ProtocolLaunchState>() {
        state.renderer_loading();
    }
}

pub fn protocol_renderer_finished(app: &AppHandle) {
    if app
        .try_state::<ProtocolLaunchState>()
        .is_some_and(|state| state.renderer_finished())
    {
        start_protocol_worker(app.clone());
    }
}

pub fn protocol_renderer_handshake(app: &AppHandle, data: &[Value]) -> Result<Value, String> {
    const INVALID: &str = "TAURI_INVALID_PAYLOAD:protocol:rendererReady";
    let Some(state) = app.try_state::<ProtocolLaunchState>() else {
        return Err("TAURI_INTERNAL_ERROR".into());
    };
    match data {
        [Value::String(phase)] if phase == "subscribe" => state
            .renderer_subscription()
            .map(|generation| json!(generation))
            .ok_or_else(|| "TAURI_INTERNAL_ERROR".into()),
        [Value::String(phase), Value::Number(generation)] if phase == "ready" => {
            let generation = generation.as_u64().ok_or_else(|| INVALID.to_owned())?;
            let Some(start_worker) = state.renderer_subscribed(generation) else {
                return Ok(json!(false));
            };
            if start_worker {
                start_protocol_worker(app.clone());
            }
            Ok(json!(true))
        }
        [Value::String(phase), Value::Number(generation)] if phase == "unloading" => {
            let generation = generation.as_u64().ok_or_else(|| INVALID.to_owned())?;
            Ok(json!(state.renderer_unloading(generation)))
        }
        _ => Err(INVALID.into()),
    }
}

pub fn protocol_shutdown(app: &AppHandle) {
    if let Some(state) = app.try_state::<ProtocolLaunchState>() {
        state.shutdown();
    }
}

/// Consume OS file-association handoffs without widening the renderer API.
pub fn install_protocols(app: &AppHandle) -> Result<(), &'static str> {
    // Tauri runs setup before config-defined windows are created. Configure the
    // Linux WebKit/EGL environment here so WebKitWebProcess inherits it, and
    // ensure the configured deep-link scheme has a user-level desktop handler.
    #[cfg(target_os = "linux")]
    {
        use tauri_plugin_deep_link::DeepLinkExt;

        linux_webkit::configure();
        app.deep_link()
            .register_all()
            .map_err(|_| "desktop protocol registration unavailable")?;
    }

    #[cfg(target_os = "macos")]
    {
        let plugin = tauri::plugin::Builder::<tauri::Wry, ()>::new("file-handoff-events")
            .on_event(|app, event| {
                if let tauri::RunEvent::Opened { urls } = event {
                    let mut files = Vec::new();
                    for url in urls {
                        if url.scheme() == "deltamod-community" {
                            if !take_startup_protocol_url(url.as_str()) {
                                queue_protocol_url(app, url.as_str());
                            }
                        } else if let Ok(path) = url.to_file_path() {
                            files.push(path.into_os_string());
                        }
                    }
                    local_import::handle_args(app, files);
                }
            })
            .build();
        app.plugin(plugin)
            .map_err(|_| "file handoff event bridge unavailable")?;

        // A link that cold-starts the app arrives before the bridge above exists.
        use tauri_plugin_deep_link::DeepLinkExt;
        let startup_urls = app
            .deep_link()
            .get_current()
            .ok()
            .flatten()
            .unwrap_or_default()
            .into_iter()
            .filter(|url| url.scheme() == "deltamod-community")
            .map(|url| url.as_str().to_owned())
            .collect::<Vec<_>>();
        if !startup_urls.is_empty() {
            if let Ok(mut pending) = STARTUP_PROTOCOL_URLS.lock() {
                pending.extend(startup_urls.iter().cloned());
            }
            let startup_app = app.clone();
            tauri::async_runtime::spawn(async move {
                // Same AppState boundary as the argument handoff below.
                for _ in 0..3_000 {
                    if startup_app.try_state::<crate::state::AppState>().is_some() {
                        for url in &startup_urls {
                            queue_protocol_url(&startup_app, url);
                        }
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            });
        }
    }

    let args = std::env::args_os().skip(1).collect::<Vec<_>>();
    if args.is_empty() {
        return Ok(());
    }
    let startup_app = app.clone();
    let handle = tauri::async_runtime::spawn(async move {
        // initialize_with_app runs immediately before main.rs manages AppState.
        // Wait for that narrow boundary before an import can touch application state.
        for _ in 0..3_000 {
            if startup_app.try_state::<crate::state::AppState>().is_some() {
                route_handoff_arguments(&startup_app, args);
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });
    let Some(protocol_state) = app.try_state::<ProtocolLaunchState>() else {
        handle.abort();
        return Err("protocol launch state unavailable");
    };
    protocol_state.own_worker(handle);
    Ok(())
}
