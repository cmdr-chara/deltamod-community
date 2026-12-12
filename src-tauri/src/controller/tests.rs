use super::*;

fn protocol_import(item_id: u32) -> CommunityAction {
    CommunityAction::Import {
        item_id,
        file_id: item_id + 1,
        source: format!("https://gamebanana.com/mmdl/{}", item_id + 1),
    }
}

#[test]
fn controller_exit_action_requires_both_controller_mode_and_the_real_menu_item() {
    for (enabled, menu_id, expected) in [
        (false, CONTROLLER_EXIT_MENU_ID, false),
        (true, "ordinary-f11", false),
        (true, CONTROLLER_EXIT_MENU_ID, true),
    ] {
        assert_eq!(controller_menu_event_allowed(enabled, menu_id), expected);
    }
}

#[test]
fn controller_exit_event_preserves_the_null_compatible_no_argument_payload() {
    assert_eq!(leave_controller_mode_payload(), Value::Null);
}

#[test]
fn strict_protocol_handoffs_are_separated_from_local_file_arguments() {
    assert!(matches!(
        classify_handoff_argument(
            "deltamod-community://gb/import?item=12&file=13&source=https%3A%2F%2Fgamebanana.com%2Fmmdl%2F13".into()
        ),
        HandoffArgument::Protocol(CommunityAction::Import {
            item_id: 12,
            file_id: 13,
            ..
        })
    ));
    assert_eq!(
        classify_handoff_argument(
            "deltamod-community://gb/Mod/123/https://gamebanana.com/mmdl/456".into()
        ),
        HandoffArgument::Protocol(CommunityAction::Import {
            item_id: 123,
            file_id: 456,
            source: "https://gamebanana.com/mmdl/456".into(),
        })
    );
    assert_eq!(
        classify_handoff_argument("C:\\mods\\safe.modarchive".into()),
        HandoffArgument::Local("C:\\mods\\safe.modarchive".into())
    );
}

#[test]
fn malformed_or_unsafe_deep_links_fail_closed() {
    for raw in [
        "deltamod-community://gb/import?item=12&file=13&source=http%3A%2F%2Fgamebanana.com%2Fmmdl%2F13",
        "deltamod-community://gb/import?item=12&file=13&source=https%3A%2F%2Fgamebanana.com.evil.example%2F13",
        "deltamod-community://gb/import?item=12&item=13&file=14&source=https%3A%2F%2Fgamebanana.com%2F14",
        "deltamod-community://gb/import?item=12&file=13&source=https%3A%2F%2Fgamebanana.com%2Fmmdl%2F14",
        "deltamod-community://gb/import?item=12&file=13&source=https%3A%2F%2Fgamebanana.com%2Fmods%2F13",
        "DELTAMOD-COMMUNITY://gb/import?item=12&file=13&source=https%3A%2F%2Fgamebanana.com%2Fmmdl%2F13",
        "deltamod-community://gb/Mod/12/http://gamebanana.com/mmdl/13",
        "deltamod-community://gb/Mod/12/https://gamebanana.com/dl/13",
        "deltamod-community://gb/Mod/12/https://gamebanana.com/mmdl/13/extra",
        "deltamod-community://gb/Mod/12/https://gamebanana.com/mmdl/13?download=1",
        "deltamod-community://gb/Sound/12/https://gamebanana.com/mmdl/13",
    ] {
        assert_eq!(
            classify_handoff_argument(raw.into()),
            HandoffArgument::RejectedProtocol
        );
    }
}

#[test]
fn protocol_queue_waits_for_both_app_and_renderer_then_runs_serially() {
    let state = ProtocolLaunchState::default();
    assert!(!state.enqueue(protocol_import(1)).unwrap());
    assert!(!state.enqueue(protocol_import(3)).unwrap());
    assert_eq!(state.pending_len(), 2);
    assert!(!state.app_ready());
    let generation = state.renderer_loading();
    assert_eq!(state.renderer_subscription(), Some(generation));
    assert_eq!(state.renderer_subscribed(generation), Some(false));
    assert!(state.renderer_finished());

    let first = state.next().unwrap();
    assert_eq!(first.action, protocol_import(1));
    assert!(state.begin(first.operation_id, first.generation));
    assert_eq!(
        state.complete(first.operation_id, first.generation),
        ProtocolCompletion::Current
    );
    let second = state.next().unwrap();
    assert_eq!(second.action, protocol_import(3));
    assert!(state.begin(second.operation_id, second.generation));
    assert_eq!(
        state.complete(second.operation_id, second.generation),
        ProtocolCompletion::Current
    );
    assert!(state.next().is_none());
    assert_eq!(state.pending_len(), 0);

    assert!(state.enqueue(protocol_import(5)).unwrap());
    let generation = state.renderer_loading();
    assert!(state.next().is_none());
    assert_eq!(state.pending_len(), 1);
    assert!(!state.renderer_finished());
    assert_eq!(state.renderer_subscribed(generation), Some(true));
    let latest = state.next().unwrap();
    assert_eq!(latest.action, protocol_import(5));
    assert!(state.begin(latest.operation_id, latest.generation));
    assert_eq!(
        state.complete(latest.operation_id, latest.generation),
        ProtocolCompletion::Current
    );
    assert!(state.next().is_none());
}

#[test]
fn page_finished_without_a_listener_subscription_cannot_start_protocol_work() {
    let state = ProtocolLaunchState::default();
    assert!(!state.enqueue(protocol_import(1)).unwrap());
    assert!(!state.app_ready());
    let generation = state.renderer_loading();

    assert!(!state.renderer_finished());
    assert!(state.next().is_none());
    assert_eq!(state.pending_len(), 1);
    assert_eq!(state.renderer_subscribed(generation), Some(true));
}

#[test]
fn page_started_after_dequeue_cancels_and_requeues_unstarted_work() {
    let state = ProtocolLaunchState::default();
    assert!(!state.enqueue(protocol_import(1)).unwrap());
    assert!(!state.app_ready());
    let first_generation = state.renderer_loading();
    assert!(!state.renderer_finished());
    assert_eq!(state.renderer_subscribed(first_generation), Some(true));
    let work = state.next().unwrap();
    assert_eq!(state.active_phase(), Some(ProtocolOperationPhase::Dequeued));

    let next_generation = state.renderer_loading();
    assert_ne!(next_generation, first_generation);
    assert!(*work.cancellation.borrow());
    assert!(!state.begin(work.operation_id, work.generation));
    assert_eq!(state.pending_len(), 1);
    assert!(state.next().is_none());
    assert_eq!(
        state.complete(work.operation_id, work.generation),
        ProtocolCompletion::Stale
    );

    assert!(!state.renderer_finished());
    assert_eq!(state.renderer_subscribed(next_generation), Some(true));
    assert_eq!(state.next().unwrap().action, protocol_import(1));
}

#[test]
fn stale_generation_handshakes_and_running_work_fail_closed() {
    let state = ProtocolLaunchState::default();
    assert!(!state.enqueue(protocol_import(1)).unwrap());
    assert!(!state.app_ready());
    let first_generation = state.renderer_loading();
    assert!(!state.renderer_finished());
    assert_eq!(state.renderer_subscribed(first_generation), Some(true));
    let work = state.next().unwrap();
    assert!(state.begin(work.operation_id, work.generation));

    let next_generation = state.renderer_loading();
    assert!(*work.cancellation.borrow());
    assert_eq!(state.pending_len(), 0);
    let mut stale_event_emitted = false;
    assert!(!state.emit_for_generation(first_generation, || {
        stale_event_emitted = true;
    }));
    assert!(!stale_event_emitted);
    assert_eq!(state.renderer_subscribed(first_generation), None);
    assert!(!state.renderer_finished());
    assert_eq!(state.renderer_subscribed(next_generation), Some(false));
    assert_eq!(
        state.complete(work.operation_id, work.generation),
        ProtocolCompletion::Stale
    );
}

#[test]
fn shutdown_cancels_active_work_and_rejects_new_ownership() {
    let state = ProtocolLaunchState::default();
    assert!(!state.enqueue(protocol_import(1)).unwrap());
    assert!(!state.app_ready());
    let generation = state.renderer_loading();
    assert!(!state.renderer_finished());
    assert_eq!(state.renderer_subscribed(generation), Some(true));
    let work = state.next().unwrap();
    assert!(state.begin(work.operation_id, work.generation));

    state.shutdown();
    assert!(*work.cancellation.borrow());
    assert_eq!(state.pending_len(), 0);
    assert!(state.enqueue(protocol_import(3)).is_err());
    assert_eq!(
        state.complete(work.operation_id, work.generation),
        ProtocolCompletion::Stale
    );
}

#[test]
fn protocol_queue_is_bounded() {
    let state = ProtocolLaunchState::default();
    for item_id in 1..=MAX_QUEUE_ITEMS as u32 {
        assert!(!state.enqueue(protocol_import(item_id)).unwrap());
    }
    assert!(state
        .enqueue(protocol_import(MAX_QUEUE_ITEMS as u32 + 1))
        .is_err());
    assert_eq!(state.pending_len(), MAX_QUEUE_ITEMS);
}

#[test]
fn relaunch_arguments_drop_mode_and_protocol_urls() {
    let args = [
        "--developer",
        "-controller",
        "deltamod://install/one",
        "DELTAMOD-COMMUNITY://install/two",
        "--safe",
    ]
    .into_iter()
    .map(OsString::from);
    assert_eq!(
        relaunch_args(args, true),
        vec!["--developer", "--safe", "-controller"]
    );
}

#[test]
fn controller_hash_is_pinned() {
    assert_eq!(CONTROLLER_SHA256.len(), 64);
    assert!(CONTROLLER_SHA256
        .bytes()
        .all(|byte| byte.is_ascii_hexdigit()));
}
