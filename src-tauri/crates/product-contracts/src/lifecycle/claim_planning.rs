use super::*;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProposedClaim {
    pub observation: ObservationSnapshot,
    pub sha256: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ClaimAction {
    Create(FileClaim),
    AddOwner(FileClaim),
    Replace(FileClaim),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ClaimAnalysis {
    Ready(Vec<ClaimAction>),
    Blocked(ConflictReport),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum UninstallAction {
    KeepForOtherOwners(FileClaim),
    Delete { path: ValidatedRelativePath },
    AlreadyMissing { path: ValidatedRelativePath },
    Blocked(FileConflict),
}

#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum ClaimError {
    #[error("invalid claim input")]
    Invalid,
}

fn observation_conflict(
    current: Option<&FileClaim>,
    proposal: &ProposedClaim,
    owner: &str,
) -> Option<FileConflict> {
    if let Some(claim) = current {
        if claim.path != proposal.observation.path {
            return Some(FileConflict {
                path: proposal.observation.path.clone(),
                path_identity_key: proposal.observation.path_identity_key.clone(),
                reason: ConflictReason::AliasedEntry,
                expected_sha256: Some(claim.sha256.clone()),
                actual_sha256: match &proposal.observation.state {
                    ObservedFileState::Regular { sha256, .. } => Some(sha256.clone()),
                    _ => None,
                },
                proposed_sha256: Some(proposal.sha256.clone()),
                existing_owners: claim.owners.clone(),
                requesting_owner: owner.to_owned(),
            });
        }
    }
    let (reason, expected_sha256, actual_sha256, existing_owners) =
        match (&proposal.observation.state, current) {
            (ObservedFileState::Missing, None) => return None,
            (
                ObservedFileState::Regular {
                    sha256,
                    file_id,
                    link_count: 1,
                },
                Some(claim),
            ) if valid_id(file_id, 256) && sha256.eq_ignore_ascii_case(&claim.sha256) => {
                return None
            }
            (ObservedFileState::Missing, Some(claim)) => (
                ConflictReason::ExternalModification,
                Some(claim.sha256.clone()),
                None,
                claim.owners.clone(),
            ),
            (
                ObservedFileState::Regular {
                    sha256,
                    file_id,
                    link_count,
                },
                current,
            ) if *link_count != 1 || !valid_id(file_id, 256) => (
                ConflictReason::AliasedEntry,
                current.map(|claim| claim.sha256.clone()),
                Some(sha256.clone()),
                current.map_or_else(BTreeSet::new, |claim| claim.owners.clone()),
            ),
            (ObservedFileState::Regular { sha256, .. }, Some(claim)) => (
                ConflictReason::ExternalModification,
                Some(claim.sha256.clone()),
                Some(sha256.clone()),
                claim.owners.clone(),
            ),
            (ObservedFileState::Regular { sha256, .. }, None) => (
                ConflictReason::UnknownExistingFile,
                None,
                Some(sha256.clone()),
                BTreeSet::new(),
            ),
            (ObservedFileState::NonRegular, _) => (
                ConflictReason::NonRegularEntry,
                current.map(|claim| claim.sha256.clone()),
                None,
                current.map_or_else(BTreeSet::new, |claim| claim.owners.clone()),
            ),
            (ObservedFileState::Unreadable, _) => (
                ConflictReason::UnreadableEntry,
                current.map(|claim| claim.sha256.clone()),
                None,
                current.map_or_else(BTreeSet::new, |claim| claim.owners.clone()),
            ),
        };
    Some(FileConflict {
        path: proposal.observation.path.clone(),
        path_identity_key: proposal.observation.path_identity_key.clone(),
        reason,
        expected_sha256,
        actual_sha256,
        proposed_sha256: Some(proposal.sha256.clone()),
        existing_owners,
        requesting_owner: owner.to_owned(),
    })
}

pub fn analyze_install_claims(
    installation_id: &str,
    expected_root: &RootIdentity,
    owner: &str,
    existing: &[FileClaim],
    proposed: &[ProposedClaim],
) -> Result<ClaimAnalysis, ClaimError> {
    if !valid_id(owner, 256) || !valid_id(installation_id, 256) {
        return Err(ClaimError::Invalid);
    }
    let mut inventory = BTreeMap::new();
    for claim in existing {
        claim.validate().map_err(|_| ClaimError::Invalid)?;
        if inventory
            .insert(claim.path_identity_key.clone(), claim)
            .is_some()
        {
            return Err(ClaimError::Invalid);
        }
    }
    let mut seen = BTreeSet::new();
    let mut actions = Vec::new();
    let mut conflicts = Vec::new();
    for proposal in proposed {
        if proposal.observation.validate().is_err()
            || proposal.observation.root_identity != *expected_root
            || !valid_sha256(&proposal.sha256)
            || !seen.insert(proposal.observation.path_identity_key.clone())
        {
            return Err(ClaimError::Invalid);
        }
        let current = inventory
            .get(&proposal.observation.path_identity_key)
            .copied();
        if let Some(conflict) = observation_conflict(current, proposal, owner) {
            conflicts.push(conflict);
            continue;
        }
        match current {
            None => actions.push(ClaimAction::Create(FileClaim {
                path: proposal.observation.path.clone(),
                path_identity_key: proposal.observation.path_identity_key.clone(),
                sha256: proposal.sha256.to_ascii_lowercase(),
                owners: BTreeSet::from([owner.to_owned()]),
            })),
            Some(current) if current.sha256.eq_ignore_ascii_case(&proposal.sha256) => {
                let mut next = current.clone();
                next.owners.insert(owner.to_owned());
                actions.push(ClaimAction::AddOwner(next));
            }
            Some(current) if current.owners.len() == 1 && current.owners.contains(owner) => {
                actions.push(ClaimAction::Replace(FileClaim {
                    path: current.path.clone(),
                    path_identity_key: current.path_identity_key.clone(),
                    sha256: proposal.sha256.to_ascii_lowercase(),
                    owners: current.owners.clone(),
                }));
            }
            Some(current) => conflicts.push(FileConflict {
                path: current.path.clone(),
                path_identity_key: current.path_identity_key.clone(),
                reason: ConflictReason::DifferentContent,
                expected_sha256: Some(current.sha256.clone()),
                actual_sha256: Some(current.sha256.clone()),
                proposed_sha256: Some(proposal.sha256.to_ascii_lowercase()),
                existing_owners: current.owners.clone(),
                requesting_owner: owner.to_owned(),
            }),
        }
    }
    if conflicts.is_empty() {
        Ok(ClaimAnalysis::Ready(actions))
    } else {
        Ok(ClaimAnalysis::Blocked(
            ConflictReport::new(ConflictReportPayload {
                installation_id: installation_id.to_owned(),
                conflicts,
            })
            .map_err(|_| ClaimError::Invalid)?,
        ))
    }
}

pub fn plan_uninstall_claim(
    owner: &str,
    claim: &FileClaim,
    expected_root: &RootIdentity,
    observation: ObservationSnapshot,
) -> Result<UninstallAction, ClaimError> {
    if !valid_id(owner, 256)
        || !claim.owners.contains(owner)
        || claim.validate().is_err()
        || observation.validate().is_err()
        || observation.root_identity != *expected_root
        || observation.path != claim.path
        || observation.path_identity_key != claim.path_identity_key
    {
        return Err(ClaimError::Invalid);
    }
    let proposal = ProposedClaim {
        observation,
        sha256: claim.sha256.clone(),
    };
    if let Some(conflict) = observation_conflict(Some(claim), &proposal, owner) {
        if proposal.observation.state == ObservedFileState::Missing && claim.owners.len() == 1 {
            return Ok(UninstallAction::AlreadyMissing {
                path: claim.path.clone(),
            });
        }
        return Ok(UninstallAction::Blocked(conflict));
    }
    let mut remaining = claim.clone();
    remaining.owners.remove(owner);
    if remaining.owners.is_empty() {
        Ok(UninstallAction::Delete {
            path: claim.path.clone(),
        })
    } else {
        Ok(UninstallAction::KeepForOtherOwners(remaining))
    }
}
