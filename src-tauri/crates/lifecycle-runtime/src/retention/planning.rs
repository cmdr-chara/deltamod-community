use super::*;

/// Plans recovery and operation-history retention from one snapshot.
pub fn plan_retention(
    snapshot: &RetentionSnapshot,
    policy: RetentionPolicy,
    now_ms: u64,
) -> Result<RetentionPlan, RetentionError> {
    Ok(RetentionPlan {
        recovery: plan_recovery_retention(
            &snapshot.recovery_generations,
            &snapshot.active_journal_operation_ids,
            policy,
        )?,
        operation_history: plan_operation_history_with_sources(
            &snapshot.operations,
            &snapshot.active_journal_operation_ids,
            &snapshot.recovery_source_operation_ids,
            policy,
            now_ms,
        )?,
    })
}

/// Selects completed recovery generations for eviction.
pub fn plan_recovery_retention(
    entries: &[RecoveryGenerationEntry],
    active_journal_operation_ids: &BTreeSet<String>,
    policy: RetentionPolicy,
) -> Result<RecoveryRetentionPlan, RetentionError> {
    validate_recovery_inputs(entries, active_journal_operation_ids, policy)?;

    let mut by_installation: BTreeMap<&str, Vec<&RecoveryGenerationEntry>> = BTreeMap::new();
    for entry in entries {
        by_installation
            .entry(&entry.generation.installation_id)
            .or_default()
            .push(entry);
    }

    let mut protected = BTreeSet::new();
    for group in by_installation.values_mut() {
        group.sort_by(|left, right| recovery_newest_cmp(left, right));

        for entry in group
            .iter()
            .filter(|entry| entry.generation.finished)
            .take(policy.recovery_generations_per_installation)
        {
            protected.insert(entry.generation.generation_id.clone());
        }

        let viable: Vec<_> = group
            .iter()
            .filter(|entry| entry.generation.viable)
            .collect();
        if viable.len() == 1 {
            protected.insert(viable[0].generation.generation_id.clone());
        }

        for entry in group {
            if entry.protected(active_journal_operation_ids) {
                protected.insert(entry.generation.generation_id.clone());
            }
        }
    }

    let bytes_before = entries
        .iter()
        .filter(|entry| entry.generation.finished)
        .try_fold(0_u64, |total, entry| {
            total.checked_add(entry.generation.size_bytes)
        })
        .ok_or_else(|| RetentionError::InvalidRecoveryGeneration("byte overflow".into()))?;

    let mut candidates: Vec<_> = entries
        .iter()
        .filter(|entry| entry.generation.finished)
        .filter(|entry| !protected.contains(&entry.generation.generation_id))
        .collect();
    candidates.sort_by(|left, right| recovery_lru_cmp(left, right));

    let mut bytes_after = bytes_before;
    let mut eviction_order = Vec::new();
    for entry in candidates {
        if bytes_after <= policy.recovery_limit_bytes {
            break;
        }
        bytes_after = bytes_after
            .checked_sub(entry.generation.size_bytes)
            .ok_or_else(|| RetentionError::InvalidRecoveryGeneration("byte underflow".into()))?;
        eviction_order.push(entry.generation.generation_id.clone());
    }

    let evicted: BTreeSet<_> = eviction_order.iter().cloned().collect();
    let mut keep_generation_ids: Vec<_> = entries
        .iter()
        .filter(|entry| !evicted.contains(&entry.generation.generation_id))
        .map(|entry| entry.generation.generation_id.clone())
        .collect();
    let mut evict_generation_ids = eviction_order.clone();
    keep_generation_ids.sort();
    evict_generation_ids.sort();

    let decision = RetentionDecision::new(RetentionDecisionPayload {
        limit_bytes: policy.recovery_limit_bytes,
        bytes_before,
        bytes_after,
        keep_generation_ids,
        evict_generation_ids,
        over_limit: bytes_after > policy.recovery_limit_bytes,
    })?;

    Ok(RecoveryRetentionPlan {
        decision,
        eviction_order,
    })
}

/// Selects operation records outside the newest-N-or-age window.
pub fn plan_operation_history(
    entries: &[OperationHistoryEntry],
    active_journal_operation_ids: &BTreeSet<String>,
    policy: RetentionPolicy,
    now_ms: u64,
) -> Result<OperationHistoryDecision, RetentionError> {
    plan_operation_history_with_sources(
        entries,
        active_journal_operation_ids,
        &BTreeSet::new(),
        policy,
        now_ms,
    )
}

/// Selects operation records while protecting every operation that is still
/// the durable source of a recovery generation or deletion tombstone.
pub fn plan_operation_history_with_sources(
    entries: &[OperationHistoryEntry],
    active_journal_operation_ids: &BTreeSet<String>,
    recovery_source_operation_ids: &BTreeSet<String>,
    policy: RetentionPolicy,
    now_ms: u64,
) -> Result<OperationHistoryDecision, RetentionError> {
    validate_operation_inputs(entries, active_journal_operation_ids, policy)?;

    let age_ms = u64::from(policy.operation_history_age_days) * MILLISECONDS_PER_DAY;
    let cutoff_ms = now_ms.saturating_sub(age_ms);
    let mut newest: Vec<_> = entries.iter().collect();
    newest.sort_by(|left, right| {
        right
            .updated_at_ms
            .cmp(&left.updated_at_ms)
            .then_with(|| left.operation_id.cmp(&right.operation_id))
    });

    let mut keep = BTreeSet::new();
    for entry in newest.into_iter().take(policy.operation_history_items) {
        keep.insert(entry.operation_id.clone());
    }
    for entry in entries {
        if entry.updated_at_ms >= cutoff_ms
            || entry.protected(active_journal_operation_ids.contains(&entry.operation_id))
            || recovery_source_operation_ids.contains(&entry.operation_id)
        {
            keep.insert(entry.operation_id.clone());
        }
    }

    let mut evict: Vec<_> = entries
        .iter()
        .filter(|entry| !keep.contains(&entry.operation_id))
        .collect();
    evict.sort_by(|left, right| {
        left.updated_at_ms
            .cmp(&right.updated_at_ms)
            .then_with(|| left.operation_id.cmp(&right.operation_id))
    });

    let mut keep_operation_ids: Vec<_> = keep.into_iter().collect();
    let evict_operation_ids: Vec<_> = evict
        .into_iter()
        .map(|entry| entry.operation_id.clone())
        .collect();
    keep_operation_ids.sort();

    Ok(OperationHistoryDecision {
        keep_operation_ids,
        evict_operation_ids,
    })
}

/// Executes one planned pass through the backend's identity- and journal-aware
/// deletion methods.
pub fn enforce_retention<B: RetentionBackend>(
    backend: &mut B,
    policy: RetentionPolicy,
    now_ms: u64,
) -> Result<RetentionRun, RetentionEnforcementError<B::Error>> {
    let snapshot =
        backend
            .retention_snapshot()
            .map_err(|error| RetentionEnforcementError::Store {
                error,
                deleted_generation_ids: Vec::new(),
                deleted_operation_ids: Vec::new(),
            })?;
    let plan =
        plan_retention(&snapshot, policy, now_ms).map_err(RetentionEnforcementError::Planning)?;

    let mut deleted_generation_ids = Vec::new();
    for generation_id in &plan.recovery.eviction_order {
        let entry = snapshot
            .recovery_generations
            .iter()
            .find(|entry| entry.generation.generation_id == *generation_id)
            .ok_or_else(|| {
                RetentionEnforcementError::Planning(RetentionError::MissingPlanTarget(
                    generation_id.clone(),
                ))
            })?;
        if let Err(error) = backend.delete_recovery_generation(entry) {
            return Err(RetentionEnforcementError::Store {
                error,
                deleted_generation_ids,
                deleted_operation_ids: Vec::new(),
            });
        }
        deleted_generation_ids.push(generation_id.clone());
    }

    let mut deleted_operation_ids = Vec::new();
    for operation_id in &plan.operation_history.evict_operation_ids {
        let entry = snapshot
            .operations
            .iter()
            .find(|entry| entry.operation_id == *operation_id)
            .ok_or_else(|| {
                RetentionEnforcementError::Planning(RetentionError::MissingPlanTarget(
                    operation_id.clone(),
                ))
            })?;
        if let Err(error) = backend.delete_operation_history(entry) {
            return Err(RetentionEnforcementError::Store {
                error,
                deleted_generation_ids,
                deleted_operation_ids,
            });
        }
        deleted_operation_ids.push(operation_id.clone());
    }

    Ok(RetentionRun {
        plan,
        deleted_generation_ids,
        deleted_operation_ids,
    })
}

fn validate_recovery_inputs(
    entries: &[RecoveryGenerationEntry],
    active_journal_operation_ids: &BTreeSet<String>,
    policy: RetentionPolicy,
) -> Result<(), RetentionError> {
    if policy.recovery_generations_per_installation == 0 {
        return Err(RetentionError::InvalidRecoveryGenerationCount);
    }
    for operation_id in active_journal_operation_ids {
        if !valid_id(operation_id, 128) {
            return Err(RetentionError::InvalidActiveJournalOperation(
                operation_id.clone(),
            ));
        }
    }

    let mut ids = BTreeSet::new();
    for entry in entries {
        let generation = &entry.generation;
        if !valid_id(&generation.generation_id, 128)
            || !valid_id(&generation.installation_id, 256)
            || !valid_id(&entry.operation_id, 128)
            || generation.last_accessed_at_ms < generation.completed_at_ms
            || (generation.active && generation.finished)
            || (generation.finished && entry.completion_sequence == 0)
            || (!generation.finished && entry.completion_sequence != 0)
        {
            return Err(RetentionError::InvalidRecoveryGeneration(
                generation.generation_id.clone(),
            ));
        }
        if !ids.insert(generation.generation_id.clone()) {
            return Err(RetentionError::DuplicateRecoveryGeneration(
                generation.generation_id.clone(),
            ));
        }
    }
    Ok(())
}

fn validate_operation_inputs(
    entries: &[OperationHistoryEntry],
    active_journal_operation_ids: &BTreeSet<String>,
    policy: RetentionPolicy,
) -> Result<(), RetentionError> {
    if policy.operation_history_items == 0 {
        return Err(RetentionError::InvalidOperationHistoryCount);
    }
    for operation_id in active_journal_operation_ids {
        if !valid_id(operation_id, 128) {
            return Err(RetentionError::InvalidActiveJournalOperation(
                operation_id.clone(),
            ));
        }
    }
    let mut ids = BTreeSet::new();
    for entry in entries {
        if !valid_id(&entry.operation_id, 128) {
            return Err(RetentionError::InvalidOperationHistory(
                entry.operation_id.clone(),
            ));
        }
        if !ids.insert(entry.operation_id.clone()) {
            return Err(RetentionError::DuplicateOperationHistory(
                entry.operation_id.clone(),
            ));
        }
    }
    Ok(())
}

fn recovery_newest_cmp(
    left: &RecoveryGenerationEntry,
    right: &RecoveryGenerationEntry,
) -> std::cmp::Ordering {
    right
        .completion_sequence
        .cmp(&left.completion_sequence)
        .then_with(|| {
            right
                .generation
                .completed_at_ms
                .cmp(&left.generation.completed_at_ms)
        })
        .then_with(|| {
            right
                .generation
                .generation_id
                .cmp(&left.generation.generation_id)
        })
}

fn recovery_lru_cmp(
    left: &RecoveryGenerationEntry,
    right: &RecoveryGenerationEntry,
) -> std::cmp::Ordering {
    left.generation
        .last_accessed_at_ms
        .cmp(&right.generation.last_accessed_at_ms)
        .then_with(|| {
            left.generation
                .completed_at_ms
                .cmp(&right.generation.completed_at_ms)
        })
        .then_with(|| left.completion_sequence.cmp(&right.completion_sequence))
        .then_with(|| {
            left.generation
                .generation_id
                .cmp(&right.generation.generation_id)
        })
}

pub(super) fn valid_id(value: &str, max: usize) -> bool {
    !value.is_empty()
        && value.len() <= max
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

pub(super) fn valid_workspace_component(value: &str) -> bool {
    valid_id(value, 255) && value != "." && value != ".."
}
