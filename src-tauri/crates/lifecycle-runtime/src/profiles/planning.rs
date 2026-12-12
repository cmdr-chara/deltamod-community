use super::*;

pub(super) fn schedule_profile_operations(
    plan: &ProfileSwitchPlan,
    current: Option<&InstallationManifest>,
    files_by_instance: &BTreeMap<String, &[crate::InstallFilePlan]>,
) -> Result<Vec<PlannedProfileOperation>, ProfilePreflightError> {
    let operation_by_instance: BTreeMap<_, _> = plan
        .operations
        .iter()
        .enumerate()
        .map(|(index, operation)| (operation.instance_id.as_str(), index))
        .collect();
    let claims_by_identity: BTreeMap<_, _> = current
        .into_iter()
        .flat_map(|manifest| &manifest.ledger.claims)
        .map(|claim| (claim.path_identity_key.as_str(), claim))
        .collect();
    let mut outgoing = vec![BTreeSet::new(); plan.operations.len()];
    let mut indegree = vec![0_usize; plan.operations.len()];

    for (acquiring_index, operation) in plan.operations.iter().enumerate() {
        if !matches!(
            operation.kind,
            LifecycleOperationKind::Install | LifecycleOperationKind::Update
        ) {
            continue;
        }
        let target_files = files_by_instance
            .get(&operation.instance_id)
            .ok_or(ProfilePreflightError::UnsafeOwnershipTransition)?;
        for target_file in *target_files {
            let Some(current_claim) =
                claims_by_identity.get(target_file.path_identity_key.as_str())
            else {
                continue;
            };
            if current_claim
                .sha256
                .eq_ignore_ascii_case(&target_file.sha256)
            {
                continue;
            }
            for owner in &current_claim.owners {
                if owner == &operation.instance_id {
                    continue;
                }
                let releasing_index = *operation_by_instance
                    .get(owner.as_str())
                    .ok_or(ProfilePreflightError::UnsafeOwnershipTransition)?;
                let releasing = &plan.operations[releasing_index];
                match releasing.kind {
                    LifecycleOperationKind::Uninstall => {}
                    LifecycleOperationKind::Update => {
                        let owner_files = files_by_instance
                            .get(owner)
                            .ok_or(ProfilePreflightError::UnsafeOwnershipTransition)?;
                        if let Some(owner_target) = owner_files
                            .iter()
                            .find(|file| file.path_identity_key == target_file.path_identity_key)
                        {
                            if !owner_target
                                .sha256
                                .eq_ignore_ascii_case(&target_file.sha256)
                            {
                                return Err(ProfilePreflightError::UnsafeOwnershipTransition);
                            }
                        }
                    }
                    _ => return Err(ProfilePreflightError::UnsafeOwnershipTransition),
                }
                if outgoing[releasing_index].insert(acquiring_index) {
                    indegree[acquiring_index] += 1;
                }
            }
        }
    }

    let mut ready: BTreeSet<usize> = indegree
        .iter()
        .enumerate()
        .filter_map(|(index, degree)| (*degree == 0).then_some(index))
        .collect();
    let mut ordered = Vec::with_capacity(plan.operations.len());
    while let Some(index) = ready.pop_first() {
        let mut operation = plan.operations[index].clone();
        operation.sequence = ordered.len() as u32;
        ordered.push(operation);
        for dependent in outgoing[index].iter().copied() {
            indegree[dependent] -= 1;
            if indegree[dependent] == 0 {
                ready.insert(dependent);
            }
        }
    }
    if ordered.len() != plan.operations.len() {
        return Err(ProfilePreflightError::UnsafeOwnershipTransition);
    }
    Ok(ordered)
}

#[derive(Clone)]
pub(super) struct DesiredProfileFile {
    pub(super) instance_id: String,
    pub(super) path: ValidatedRelativePath,
    pub(super) path_identity_key: String,
    pub(super) sha256: String,
}

pub(super) fn collect_profile_file(
    by_identity: &mut BTreeMap<String, DesiredProfileFile>,
    by_path: &mut BTreeMap<ValidatedRelativePath, DesiredProfileFile>,
    conflicts: &mut Vec<ProfilePathConflict>,
    candidate: DesiredProfileFile,
) {
    if let Some(existing) = by_identity.get(&candidate.path_identity_key) {
        if existing.path != candidate.path || existing.sha256 != candidate.sha256 {
            conflicts.push(ProfilePathConflict {
                path: candidate.path.clone(),
                path_identity_key: candidate.path_identity_key.clone(),
                first_instance_id: existing.instance_id.clone(),
                second_instance_id: candidate.instance_id.clone(),
                reason: if existing.path == candidate.path {
                    ProfilePathConflictReason::DifferentContent
                } else {
                    ProfilePathConflictReason::AliasedIdentity
                },
            });
        }
    } else {
        by_identity.insert(candidate.path_identity_key.clone(), candidate.clone());
    }
    if let Some(existing) = by_path.get(&candidate.path) {
        if existing.path_identity_key != candidate.path_identity_key {
            conflicts.push(ProfilePathConflict {
                path: candidate.path.clone(),
                path_identity_key: candidate.path_identity_key.clone(),
                first_instance_id: existing.instance_id.clone(),
                second_instance_id: candidate.instance_id.clone(),
                reason: ProfilePathConflictReason::AliasedIdentity,
            });
        }
    } else {
        by_path.insert(candidate.path.clone(), candidate);
    }
}

pub(super) fn validate_header(
    actual_kind: ProfileDocumentKind,
    expected_kind: ProfileDocumentKind,
    version: u32,
) -> Result<(), ProfileError> {
    if actual_kind != expected_kind {
        return Err(ProfileError::WrongKind);
    }
    if version != PROFILE_SCHEMA_VERSION {
        return Err(ProfileError::UnsupportedSchema {
            found: u64::from(version),
            supported: PROFILE_SCHEMA_VERSION,
        });
    }
    Ok(())
}

pub(super) fn validate_profile_ids(
    profile: &str,
    game: &str,
    installation: &str,
) -> Result<(), ProfileError> {
    if valid_id(profile, 256) && valid_id(game, 256) && valid_id(installation, 256) {
        Ok(())
    } else {
        Err(ProfileError::Invalid("profile/game/installation identity"))
    }
}

pub(super) fn validate_ordered_instances<'a>(
    items: impl Iterator<Item = (u32, &'a str)>,
    count: usize,
) -> Result<(), ProfileError> {
    if count > MAX_PROFILE_MODS {
        return Err(ProfileError::Invalid("profile size"));
    }
    let mut instances = BTreeSet::new();
    for (index, (order, instance_id)) in items.enumerate() {
        if order != index as u32 {
            return Err(ProfileError::Invalid("non-canonical mod order"));
        }
        if !instances.insert(instance_id) {
            return Err(ProfileError::DuplicateInstance(instance_id.to_owned()));
        }
    }
    Ok(())
}

pub(super) fn validate_mod_fields(
    instance_id: &str,
    mod_id: &str,
    display_name: &str,
    provider: &ProviderRef,
    configuration_fingerprint: Option<&str>,
) -> Result<(), ProfileError> {
    if !valid_id(instance_id, 256)
        || !valid_id(mod_id, 256)
        || display_name.is_empty()
        || display_name.len() > 512
        || display_name.chars().any(char::is_control)
        || provider.validate().is_err()
    {
        return Err(ProfileError::Invalid("locked mod identity"));
    }
    if let Some(hash) = configuration_fingerprint {
        validate_hash(hash, "configuration fingerprint")?;
    }
    Ok(())
}

pub(super) fn validate_hash(value: &str, field: &'static str) -> Result<(), ProfileError> {
    if valid_sha256(value) && value == value.to_ascii_lowercase() {
        Ok(())
    } else {
        Err(ProfileError::Invalid(field))
    }
}

pub(super) fn provider_refines(desired: &ProviderRef, locked: &ProviderRef) -> bool {
    desired.canonical_identity() == locked.canonical_identity()
        && (desired.artifact_kind() == ProviderArtifactKind::Unknown
            || desired.artifact_kind() == locked.artifact_kind())
        && desired
            .artifact_id()
            .is_none_or(|value| Some(value) == locked.artifact_id())
        && desired
            .version_id()
            .is_none_or(|value| Some(value) == locked.version_id())
        && desired
            .canonical_url()
            .is_none_or(|value| Some(value) == locked.canonical_url())
}

pub(super) fn import_canonical<T>(
    input: &str,
    expected_kind: ProfileDocumentKind,
    validate: fn(&T) -> Result<(), ProfileError>,
) -> Result<T, ProfileError>
where
    T: DeserializeOwned + Serialize,
{
    if input.is_empty() || input.len() > MAX_PROFILE_BYTES {
        return Err(ProfileError::Malformed);
    }
    let header: serde_json::Value =
        serde_json::from_str(input).map_err(|_| ProfileError::Malformed)?;
    let object = header.as_object().ok_or(ProfileError::Malformed)?;
    if object
        .get("documentKind")
        .and_then(serde_json::Value::as_str)
        != Some(expected_kind.as_str())
    {
        return Err(ProfileError::WrongKind);
    }
    let found = object
        .get("schemaVersion")
        .and_then(serde_json::Value::as_u64)
        .ok_or(ProfileError::Malformed)?;
    if found != u64::from(PROFILE_SCHEMA_VERSION) {
        return Err(ProfileError::UnsupportedSchema {
            found,
            supported: PROFILE_SCHEMA_VERSION,
        });
    }
    let value: T = serde_json::from_str(input).map_err(|_| ProfileError::Malformed)?;
    validate(&value)?;
    let canonical = serde_json::to_string(&value).map_err(|_| ProfileError::Malformed)?;
    if canonical != input {
        return Err(ProfileError::NonCanonical);
    }
    Ok(value)
}

pub(super) fn fingerprint(domain: &[u8], canonical: &str) -> Result<String, ProfileError> {
    let mut bytes = Vec::with_capacity(domain.len() + canonical.len());
    bytes.extend_from_slice(domain);
    bytes.extend_from_slice(canonical.as_bytes());
    Ok(hex_digest(&bytes))
}

pub(super) fn manifest_fingerprint(
    manifest: &InstallationManifest,
) -> Result<String, ProfileError> {
    #[derive(Serialize)]
    struct Manifest<'a> {
        records: &'a [deltamod_product_contracts::InstalledModRecord],
        ledger: &'a deltamod_product_contracts::InstallationClaimsLedger,
    }
    let canonical = serde_json::to_string(&Manifest {
        records: &manifest.records,
        ledger: &manifest.ledger,
    })
    .map_err(|_| ProfileError::Malformed)?;
    fingerprint(b"deltamod:installation-manifest:v1\0", &canonical)
}

pub(super) fn profile_switch_plan_fingerprint(
    material: ProfilePlanFingerprintMaterial<'_>,
) -> Result<String, ProfileError> {
    let canonical = serde_json::to_string(&material).map_err(|_| ProfileError::Malformed)?;
    fingerprint(b"deltamod:profile-switch-plan:v1\0", &canonical)
}

pub(super) fn profile_operation_identity(
    domain: &[u8],
    plan_fingerprint: &str,
    kind: LifecycleOperationKind,
    instance_id: &str,
) -> String {
    let canonical = format!("{plan_fingerprint}\0{}\0{instance_id}", kind.as_str());
    fingerprint(domain, &canonical).expect("string fingerprinting cannot fail")
}
