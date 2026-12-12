use super::*;

fn intent(installation: &str) -> OperationIntent {
    OperationIntent {
        installation_id: installation.into(),
        kind: LifecycleOperationKind::Install,
        mod_instance_id: Some("instance-a".into()),
        provider: None,
        archive_sha256: None,
        file_plan_fingerprint: None,
        profile_id: None,
    }
}

fn request(operation: &str, key: &str, installation: &str) -> OperationRequest {
    OperationRequest::new(operation, key, intent(installation)).unwrap()
}

#[test]
fn intent_fingerprint_has_a_stable_v1_vector() {
    assert_eq!(
        intent("game-1").fingerprint(),
        "999e835cfabd2abf32972769ddce170653d5eb12569e8e11d31f212e66bcccfb"
    );
}

#[test]
fn full_intent_fingerprint_has_a_stable_v1_vector() {
    let intent = OperationIntent {
        installation_id: "game-main".into(),
        kind: LifecycleOperationKind::ProfileSwitch,
        mod_instance_id: Some("instance-main".into()),
        provider: Some(
            ProviderRef::new(
                crate::ProviderId::parse("nexus").unwrap(),
                crate::ProviderItemKind::Mod,
                crate::ProviderResourceId::parse("42").unwrap(),
                Some(crate::ProviderScope::parse("deltarune").unwrap()),
                Some(crate::ProviderResourceId::parse("99").unwrap()),
                crate::ProviderArtifactKind::File,
                Some(crate::ProviderResourceId::parse("7").unwrap()),
                Some("https://www.nexusmods.com/deltarune/mods/42".into()),
            )
            .unwrap(),
        ),
        archive_sha256: Some(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
        ),
        file_plan_fingerprint: Some(
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(),
        ),
        profile_id: Some("profile-main".into()),
    };
    assert_eq!(
        intent.fingerprint(),
        "490e2a23ae351fc55af39f6e771f345861194e03dc6563b938e5d952cb9499cb"
    );
}

#[test]
fn idempotency_key_returns_original_even_with_new_delivery_operation_id() {
    let mut registry = OperationRegistry::default();
    registry
        .begin(request("op-1", "click-1", "game-1"), 1)
        .unwrap();
    let BeginOutcome::Existing(existing) = registry
        .begin(request("op-2", "click-1", "game-1"), 2)
        .unwrap()
    else {
        panic!("expected existing operation");
    };
    assert_eq!(existing.request.operation_id, "op-1");
}

#[test]
fn changed_semantics_under_same_key_conflict() {
    let mut registry = OperationRegistry::default();
    registry
        .begin(request("op-1", "click-1", "game-1"), 1)
        .unwrap();
    let mut changed_intent = intent("game-1");
    changed_intent.mod_instance_id = Some("instance-b".into());
    let changed = OperationRequest::new("op-2", "click-1", changed_intent).unwrap();
    assert_eq!(
        registry.begin(changed, 2),
        Err(OperationRegistryError::IdempotencyConflict)
    );
}

#[test]
fn replay_equivalence_uses_the_canonical_intent_not_raw_formatting() {
    let original_intent = crate::fixtures::operation_intent();
    let mut equivalent_intent = original_intent.clone();
    equivalent_intent.archive_sha256 = equivalent_intent
        .archive_sha256
        .map(|hash| hash.to_ascii_uppercase());
    equivalent_intent.file_plan_fingerprint = equivalent_intent
        .file_plan_fingerprint
        .map(|hash| hash.to_ascii_uppercase());
    equivalent_intent.provider = Some(
        equivalent_intent
            .provider
            .take()
            .unwrap()
            .with_canonical_url(Some(
                "https://gamebanana.com/mods/1234?view=alternate".into(),
            ))
            .unwrap(),
    );

    let original = OperationRequest::new("op-1", "key-1", original_intent).unwrap();
    let equivalent = OperationRequest::new("op-2", "key-1", equivalent_intent).unwrap();
    assert_eq!(
        original.request_fingerprint(),
        equivalent.request_fingerprint()
    );

    let mut registry = OperationRegistry::default();
    registry.begin(original, 1).unwrap();
    assert!(matches!(
        registry.begin(equivalent, 2),
        Ok(BeginOutcome::Existing(_))
    ));
}

#[test]
fn stale_fencing_token_and_revision_cannot_transition() {
    let mut registry = OperationRegistry::default();
    let BeginOutcome::Started(record) = registry
        .begin(request("op-1", "key-1", "game-1"), 1)
        .unwrap()
    else {
        panic!("expected start");
    };
    assert_eq!(
        registry.transition(
            "op-1",
            record.fencing_token + 1,
            record.revision,
            OperationState::Cancelling,
            OperationPhase::Applying,
            2,
        ),
        Err(OperationRegistryError::LostLease)
    );
    assert_eq!(
        registry.transition(
            "op-1",
            record.fencing_token,
            record.revision + 1,
            OperationState::Cancelling,
            OperationPhase::Applying,
            2,
        ),
        Err(OperationRegistryError::StaleRevision)
    );
}

#[test]
fn exhausted_revision_is_rejected_without_overflow() {
    let payload = OperationRecordPayload {
        request: request("op-max", "key-max", "game-1"),
        state: OperationState::Running,
        phase: OperationPhase::Preflight,
        revision: u64::MAX,
        fencing_token: 1,
        created_at_ms: 1,
        updated_at_ms: 1,
        result_fingerprint: None,
        error: None,
    };
    assert!(OperationRecord::new(payload.clone()).is_err());

    let mut terminal = payload;
    terminal.state = OperationState::Recovered;
    terminal.phase = OperationPhase::Complete;
    assert_eq!(OperationRecord::new(terminal).unwrap().revision, u64::MAX);
}

#[test]
fn maximum_fencing_token_is_recoverable_but_not_reissued() {
    let mut prior_payload = OperationRecordPayload {
        request: request("op-prior", "key-prior", "game-1"),
        state: OperationState::Succeeded,
        phase: OperationPhase::Complete,
        revision: 2,
        fencing_token: u64::MAX - 1,
        created_at_ms: 1,
        updated_at_ms: 2,
        result_fingerprint: None,
        error: None,
    };
    let prior = OperationRecord::new(prior_payload.clone()).unwrap();
    let mut registry = OperationRegistry::restore(vec![prior]).unwrap();
    let BeginOutcome::Started(active) = registry
        .begin(request("op-max", "key-max", "game-1"), 3)
        .unwrap()
    else {
        panic!("expected final fencing token to start");
    };
    assert_eq!(active.fencing_token, u64::MAX);
    registry
        .transition(
            "op-max",
            active.fencing_token,
            active.revision,
            OperationState::Succeeded,
            OperationPhase::Complete,
            4,
        )
        .unwrap();
    assert_eq!(
        registry.begin(request("op-overflow", "key-overflow", "game-1"), 5),
        Err(OperationRegistryError::InvalidIdentity)
    );

    prior_payload.fencing_token = u64::MAX;
    assert!(OperationRecord::new(prior_payload).is_ok());
}

#[test]
fn recovery_required_keeps_installation_lock_until_terminal_complete() {
    let mut registry = OperationRegistry::default();
    let BeginOutcome::Started(record) = registry
        .begin(request("op-1", "key-1", "game-1"), 1)
        .unwrap()
    else {
        panic!("expected start");
    };
    let record = registry
        .transition(
            "op-1",
            record.fencing_token,
            record.revision,
            OperationState::RecoveryRequired,
            OperationPhase::RollingBack,
            2,
        )
        .unwrap();
    assert!(matches!(
        registry.begin(request("op-2", "key-2", "game-1"), 3),
        Err(OperationRegistryError::InstallationBusy { .. })
    ));
    registry
        .transition(
            "op-1",
            record.fencing_token,
            record.revision,
            OperationState::Recovered,
            OperationPhase::Complete,
            4,
        )
        .unwrap();
    registry
        .begin(request("op-2", "key-2", "game-1"), 5)
        .unwrap();
}

#[test]
fn every_terminal_state_is_rejected_outside_complete_phase() {
    let terminals = [
        OperationState::Succeeded,
        OperationState::Failed,
        OperationState::Cancelled,
        OperationState::Recovered,
    ];
    let phases = [
        OperationPhase::Preflight,
        OperationPhase::Downloading,
        OperationPhase::Staging,
        OperationPhase::BackingUp,
        OperationPhase::Applying,
        OperationPhase::Verifying,
        OperationPhase::Committing,
        OperationPhase::RollingBack,
        OperationPhase::CleaningUp,
    ];
    for state in terminals {
        for phase in phases {
            let payload = OperationProgressPayload {
                operation_id: "op".into(),
                installation_id: "game".into(),
                kind: LifecycleOperationKind::Install,
                state,
                phase,
                completed: 0,
                total: None,
                cancellable: false,
                current_item: None,
                updated_at_ms: 1,
            };
            assert!(
                OperationProgress::new(payload).is_err(),
                "{state:?} {phase:?}"
            );
        }
    }
}

#[test]
fn direct_serde_cannot_construct_an_invalid_record() {
    let record = OperationRecord::new(OperationRecordPayload {
        request: request("op-1", "key-1", "game-1"),
        state: OperationState::Running,
        phase: OperationPhase::Preflight,
        revision: 1,
        fencing_token: 1,
        created_at_ms: 1,
        updated_at_ms: 1,
        result_fingerprint: None,
        error: None,
    })
    .unwrap();
    let invalid = serde_json::to_string(&record)
        .unwrap()
        .replace("\"revision\":1", "\"revision\":0");
    assert!(serde_json::from_str::<OperationRecord>(&invalid).is_err());
    let request = serde_json::to_string(&request("op-2", "key-2", "game-1")).unwrap();
    let invalid_request = request.replace(
        "999e835cfabd2abf32972769ddce170653d5eb12569e8e11d31f212e66bcccfb",
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    );
    assert!(serde_json::from_str::<OperationRequest>(&invalid_request).is_err());
}
