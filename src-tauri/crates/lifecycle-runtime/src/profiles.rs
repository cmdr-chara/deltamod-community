use crate::{hex_digest, valid_id, valid_sha256, InstallationManifest, ValidatedInstallPlan};
use deltamod_product_contracts::{
    validate_installation_manifest, LifecycleOperationKind, ProviderArtifactKind, ProviderItemKind,
    ProviderRef, ValidatedRelativePath,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use thiserror::Error;

mod planning;
mod switch_plan;

pub use switch_plan::{
    ProfilePathConflict, ProfilePathConflictReason, ProfilePreflightDisposition,
    ProfilePreflightError, ProfilePreflightReport,
};

use planning::{
    collect_profile_file, fingerprint, import_canonical, manifest_fingerprint,
    profile_operation_identity, profile_switch_plan_fingerprint, provider_refines,
    schedule_profile_operations, validate_hash, validate_header, validate_mod_fields,
    validate_ordered_instances, validate_profile_ids, DesiredProfileFile,
};

pub const PROFILE_SCHEMA_VERSION: u32 = 1;
pub const PROFILE_PLAN_CANONICALIZATION_VERSION: u32 = 1;
const MAX_PROFILE_BYTES: usize = 4 * 1024 * 1024;
const MAX_PROFILE_MODS: usize = 4096;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileDocumentKind {
    ProfileDefinition,
    ProfileLockfile,
}

impl ProfileDocumentKind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::ProfileDefinition => "profile_definition",
            Self::ProfileLockfile => "profile_lockfile",
        }
    }
}

#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum ProfileError {
    #[error("profile JSON is empty, too large, or malformed")]
    Malformed,
    #[error("wrong profile document kind")]
    WrongKind,
    #[error("unsupported profile schema {found}; supported schema is {supported}")]
    UnsupportedSchema { found: u64, supported: u32 },
    #[error("profile JSON is not in canonical form")]
    NonCanonical,
    #[error("invalid profile field: {0}")]
    Invalid(&'static str),
    #[error("duplicate profile mod instance: {0}")]
    DuplicateInstance(String),
    #[error("profile definition and lockfile differ")]
    DefinitionMismatch,
    #[error("profile installation does not match the current manifest")]
    InstallationMismatch,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProfileModDefinition {
    pub order: u32,
    pub instance_id: String,
    pub mod_id: String,
    pub display_name: String,
    pub provider: ProviderRef,
    #[serde(default)]
    pub configuration_fingerprint: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProfileDefinition {
    pub document_kind: ProfileDocumentKind,
    pub schema_version: u32,
    pub profile_id: String,
    pub game_id: String,
    pub installation_id: String,
    pub mods: Vec<ProfileModDefinition>,
}

impl ProfileDefinition {
    pub fn new(
        profile_id: impl Into<String>,
        game_id: impl Into<String>,
        installation_id: impl Into<String>,
        mods: Vec<ProfileModDefinition>,
    ) -> Result<Self, ProfileError> {
        let value = Self {
            document_kind: ProfileDocumentKind::ProfileDefinition,
            schema_version: PROFILE_SCHEMA_VERSION,
            profile_id: profile_id.into(),
            game_id: game_id.into(),
            installation_id: installation_id.into(),
            mods,
        };
        value.validate()?;
        Ok(value)
    }

    pub fn validate(&self) -> Result<(), ProfileError> {
        validate_header(
            self.document_kind,
            ProfileDocumentKind::ProfileDefinition,
            self.schema_version,
        )?;
        validate_profile_ids(&self.profile_id, &self.game_id, &self.installation_id)?;
        validate_ordered_instances(
            self.mods
                .iter()
                .map(|item| (item.order, item.instance_id.as_str())),
            self.mods.len(),
        )?;
        for item in &self.mods {
            validate_mod_fields(
                &item.instance_id,
                &item.mod_id,
                &item.display_name,
                &item.provider,
                item.configuration_fingerprint.as_deref(),
            )?;
        }
        Ok(())
    }

    pub fn to_canonical_json(&self) -> Result<String, ProfileError> {
        self.validate()?;
        serde_json::to_string(self).map_err(|_| ProfileError::Malformed)
    }

    pub fn from_canonical_json(input: &str) -> Result<Self, ProfileError> {
        import_canonical(
            input,
            ProfileDocumentKind::ProfileDefinition,
            Self::validate,
        )
    }

    pub fn fingerprint(&self) -> Result<String, ProfileError> {
        fingerprint(
            b"deltamod:profile-definition:v1\0",
            &self.to_canonical_json()?,
        )
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LockedProfileMod {
    pub order: u32,
    pub instance_id: String,
    pub mod_id: String,
    pub display_name: String,
    #[serde(default)]
    pub version: Option<String>,
    pub provider: ProviderRef,
    pub archive_sha256: String,
    pub file_plan_fingerprint: String,
    #[serde(default)]
    pub configuration_fingerprint: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProfileLockfile {
    pub document_kind: ProfileDocumentKind,
    pub schema_version: u32,
    pub profile_id: String,
    pub game_id: String,
    pub installation_id: String,
    pub definition_fingerprint: String,
    pub mods: Vec<LockedProfileMod>,
}

impl ProfileLockfile {
    pub fn new(
        definition: &ProfileDefinition,
        mods: Vec<LockedProfileMod>,
    ) -> Result<Self, ProfileError> {
        definition.validate()?;
        let value = Self {
            document_kind: ProfileDocumentKind::ProfileLockfile,
            schema_version: PROFILE_SCHEMA_VERSION,
            profile_id: definition.profile_id.clone(),
            game_id: definition.game_id.clone(),
            installation_id: definition.installation_id.clone(),
            definition_fingerprint: definition.fingerprint()?,
            mods,
        };
        value.validate()?;
        value.validate_definition(definition)?;
        Ok(value)
    }

    pub fn validate(&self) -> Result<(), ProfileError> {
        validate_header(
            self.document_kind,
            ProfileDocumentKind::ProfileLockfile,
            self.schema_version,
        )?;
        validate_profile_ids(&self.profile_id, &self.game_id, &self.installation_id)?;
        validate_hash(&self.definition_fingerprint, "definition fingerprint")?;
        validate_ordered_instances(
            self.mods
                .iter()
                .map(|item| (item.order, item.instance_id.as_str())),
            self.mods.len(),
        )?;
        for item in &self.mods {
            validate_mod_fields(
                &item.instance_id,
                &item.mod_id,
                &item.display_name,
                &item.provider,
                item.configuration_fingerprint.as_deref(),
            )?;
            validate_hash(&item.archive_sha256, "archive SHA-256")?;
            validate_hash(&item.file_plan_fingerprint, "file-plan fingerprint")?;
            if item.version.as_deref().is_some_and(|version| {
                version.is_empty() || version.len() > 256 || version.chars().any(char::is_control)
            }) {
                return Err(ProfileError::Invalid("version"));
            }
            if item.provider.item_kind() != ProviderItemKind::LocalArchive
                && (item.provider.canonical_url().is_none()
                    || item.provider.artifact_kind() == ProviderArtifactKind::Unknown
                    || (item.provider.artifact_id().is_none()
                        && item.provider.version_id().is_none()))
            {
                return Err(ProfileError::Invalid("exact provider source pin"));
            }
        }
        Ok(())
    }

    pub fn validate_definition(&self, definition: &ProfileDefinition) -> Result<(), ProfileError> {
        definition.validate()?;
        if self.profile_id != definition.profile_id
            || self.game_id != definition.game_id
            || self.installation_id != definition.installation_id
            || self.definition_fingerprint != definition.fingerprint()?
            || self.mods.len() != definition.mods.len()
        {
            return Err(ProfileError::DefinitionMismatch);
        }
        for (locked, desired) in self.mods.iter().zip(&definition.mods) {
            if locked.order != desired.order
                || locked.instance_id != desired.instance_id
                || locked.mod_id != desired.mod_id
                || locked.display_name != desired.display_name
                || locked.configuration_fingerprint != desired.configuration_fingerprint
                || !provider_refines(&desired.provider, &locked.provider)
            {
                return Err(ProfileError::DefinitionMismatch);
            }
        }
        Ok(())
    }

    pub fn to_canonical_json(&self) -> Result<String, ProfileError> {
        self.validate()?;
        serde_json::to_string(self).map_err(|_| ProfileError::Malformed)
    }

    pub fn from_canonical_json(input: &str) -> Result<Self, ProfileError> {
        import_canonical(input, ProfileDocumentKind::ProfileLockfile, Self::validate)
    }

    pub fn fingerprint(&self) -> Result<String, ProfileError> {
        fingerprint(
            b"deltamod:profile-lockfile:v1\0",
            &self.to_canonical_json()?,
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileUpdateReason {
    ModIdentity,
    DisplayName,
    Version,
    Provider,
    ArchiveSha256,
    FilePlanFingerprint,
    ConfigurationFingerprint,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileRemoval {
    instance_id: String,
    mod_id: String,
}

impl ProfileRemoval {
    #[must_use]
    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    #[must_use]
    pub fn mod_id(&self) -> &str {
        &self.mod_id
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileChange {
    target: LockedProfileMod,
    reasons: Vec<ProfileUpdateReason>,
}

impl ProfileChange {
    #[must_use]
    pub fn target(&self) -> &LockedProfileMod {
        &self.target
    }

    #[must_use]
    pub fn reasons(&self) -> &[ProfileUpdateReason] {
        &self.reasons
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileOrderChange {
    instance_id: String,
    previous_order: u32,
    target_order: u32,
}

impl ProfileOrderChange {
    #[must_use]
    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    #[must_use]
    pub const fn previous_order(&self) -> u32 {
        self.previous_order
    }

    #[must_use]
    pub const fn target_order(&self) -> u32 {
        self.target_order
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PlannedProfileOperation {
    sequence: u32,
    kind: LifecycleOperationKind,
    instance_id: String,
    operation_id: String,
    idempotency_key: String,
}

impl PlannedProfileOperation {
    #[must_use]
    pub const fn sequence(&self) -> u32 {
        self.sequence
    }

    #[must_use]
    pub const fn kind(&self) -> LifecycleOperationKind {
        self.kind
    }

    #[must_use]
    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    #[must_use]
    pub fn operation_id(&self) -> &str {
        &self.operation_id
    }

    #[must_use]
    pub fn idempotency_key(&self) -> &str {
        &self.idempotency_key
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileLeaseContract {
    OneInstallationLease,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileOperationEngine {
    ExistingLifecycleOperations,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileCommitCondition {
    AllLifecycleOperationsVerified,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileFailurePolicy {
    RollBackAndKeepPreviousActive,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProfileCommitBoundary {
    previous_profile_id: Option<String>,
    target_profile_id: String,
    condition: ProfileCommitCondition,
    on_failure: ProfileFailurePolicy,
}

impl ProfileCommitBoundary {
    #[must_use]
    pub fn previous_profile_id(&self) -> Option<&str> {
        self.previous_profile_id.as_deref()
    }

    #[must_use]
    pub fn target_profile_id(&self) -> &str {
        &self.target_profile_id
    }

    #[must_use]
    pub const fn condition(&self) -> ProfileCommitCondition {
        self.condition
    }

    #[must_use]
    pub const fn on_failure(&self) -> ProfileFailurePolicy {
        self.on_failure
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProfileSwitchPlan {
    installation_id: String,
    target_profile_id: String,
    source_installation_id: Option<String>,
    source_manifest_generation: Option<u64>,
    source_manifest_fingerprint: Option<String>,
    previous_lock_fingerprint: Option<String>,
    target_lock_fingerprint: String,
    removals: Vec<ProfileRemoval>,
    installs: Vec<ProfileChange>,
    updates: Vec<ProfileChange>,
    retained: Vec<LockedProfileMod>,
    order_changes: Vec<ProfileOrderChange>,
    operations: Vec<PlannedProfileOperation>,
    lease_contract: ProfileLeaseContract,
    operation_engine: ProfileOperationEngine,
    commit_boundary: ProfileCommitBoundary,
    fingerprint: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ProfilePlanFingerprintMaterial<'a> {
    version: u32,
    installation_id: &'a str,
    target_profile_id: &'a str,
    source_installation_id: Option<&'a str>,
    source_generation: Option<u64>,
    current_manifest: Option<&'a str>,
    previous_profile_id: Option<&'a str>,
    previous_lock: Option<&'a str>,
    target_lock: &'a str,
    removals: &'a [ProfileRemoval],
    installs: &'a [ProfileChange],
    updates: &'a [ProfileChange],
    retained: &'a [LockedProfileMod],
    order_changes: &'a [ProfileOrderChange],
    lease_contract: ProfileLeaseContract,
    operation_engine: ProfileOperationEngine,
    commit_condition: ProfileCommitCondition,
    failure_policy: ProfileFailurePolicy,
}

#[cfg(test)]
mod tests {
    use super::*;
    use deltamod_product_contracts::{ProviderId, ProviderResourceId};

    const ARCHIVE_SHA256: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const FILE_PLAN_FINGERPRINT: &str =
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn target_lockfile() -> ProfileLockfile {
        let provider = ProviderRef::new(
            ProviderId::parse("gamebanana").unwrap(),
            ProviderItemKind::Mod,
            ProviderResourceId::parse("101").unwrap(),
            None,
            Some(ProviderResourceId::parse("artifact-1").unwrap()),
            ProviderArtifactKind::File,
            Some(ProviderResourceId::parse("1").unwrap()),
            Some("https://gamebanana.com/mods/101".into()),
        )
        .unwrap();
        let definition = ProfileDefinition::new(
            "target",
            "deltarune",
            "game",
            vec![ProfileModDefinition {
                order: 0,
                instance_id: "a".into(),
                mod_id: "mod-a".into(),
                display_name: "Mod a".into(),
                provider: provider.clone(),
                configuration_fingerprint: None,
            }],
        )
        .unwrap();
        ProfileLockfile::new(
            &definition,
            vec![LockedProfileMod {
                order: 0,
                instance_id: "a".into(),
                mod_id: "mod-a".into(),
                display_name: "Mod a".into(),
                version: Some("1".into()),
                provider,
                archive_sha256: ARCHIVE_SHA256.into(),
                file_plan_fingerprint: FILE_PLAN_FINGERPRINT.into(),
                configuration_fingerprint: None,
            }],
        )
        .unwrap()
    }

    fn assert_integrity_blocked(plan: &ProfileSwitchPlan) {
        let report = plan.preflight(None, &[]);
        assert_eq!(report.disposition(), ProfilePreflightDisposition::Blocked);
        assert_eq!(
            report.errors(),
            &[ProfilePreflightError::PlanIntegrityMismatch]
        );
        assert!(report.operations().is_empty());
    }

    #[test]
    fn tampered_plan_bindings_fail_closed_before_preflight_can_be_ready() {
        let plan = ProfileSwitchPlan::build(None, None, &target_lockfile()).unwrap();
        assert!(plan.integrity_valid());

        let mut forged_operation = plan.clone();
        forged_operation.operations[0].operation_id = "forged-operation".into();
        assert_integrity_blocked(&forged_operation);

        let mut forged_key = plan.clone();
        forged_key.operations[0].idempotency_key = "forged-idempotency-key".into();
        assert_integrity_blocked(&forged_key);

        let mut forged_fingerprint = plan;
        forged_fingerprint.fingerprint = ARCHIVE_SHA256.into();
        assert_integrity_blocked(&forged_fingerprint);
    }
}
