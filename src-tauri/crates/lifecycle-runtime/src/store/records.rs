use super::*;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct EncodedManifest {
    pub(crate) ledger: String,
    pub(crate) records: Vec<String>,
}

impl EncodedManifest {
    pub(crate) fn encode(manifest: &InstallationManifest) -> Result<Self, StoreError> {
        Ok(Self {
            ledger: serde_json::to_string(&manifest.ledger)?,
            records: manifest
                .records
                .iter()
                .map(serde_json::to_string)
                .collect::<Result<_, _>>()?,
        })
    }

    pub(crate) fn decode(&self) -> Result<InstallationManifest, StoreError> {
        let ledger = decode_current::<InstallationClaimsLedger>(self.ledger.as_bytes())?;
        let records = self
            .records
            .iter()
            .map(|record| decode_current(record.as_bytes()).map_err(StoreError::from))
            .collect::<Result<Vec<_>, _>>()?;
        InstallationManifest::new(records, ledger).map_err(StoreError::from)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct StoredGeneration {
    pub(crate) generation_id: String,
    pub(crate) installation_id: String,
    pub(crate) operation_id: String,
    pub(crate) previous_manifest: Option<EncodedManifest>,
    pub(crate) target_manifest: EncodedManifest,
    pub(crate) started_at_ms: u64,
    pub(crate) completed_at_ms: Option<u64>,
    #[serde(default)]
    pub(crate) completion_sequence: Option<u64>,
    #[serde(default)]
    pub(crate) size_bytes: Option<u64>,
    #[serde(default)]
    pub(crate) last_accessed_at_ms: Option<u64>,
    #[serde(default)]
    pub(crate) storage: Option<RecoveryGenerationStorage>,
    pub(crate) viable: bool,
    pub(crate) pinned: bool,
    #[serde(default)]
    pub(crate) protected_by_operations: BTreeSet<String>,
    #[serde(default)]
    pub(crate) manifest_only_observations: Vec<ObservationSnapshot>,
    #[serde(default)]
    pub(crate) previous_active_profile: Option<ActiveProfilePointer>,
    #[serde(default)]
    pub(crate) target_active_profile: Option<ActiveProfilePointer>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct StoredProfileSwitchCommit {
    pub(crate) operation_id: String,
    pub(crate) plan_fingerprint: String,
    pub(crate) previous: Option<ActiveProfilePointer>,
    pub(crate) target: ActiveProfilePointer,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PersistedStoreIdentity {
    pub(crate) root: StableObjectIdentity,
    pub(crate) lock: StableObjectIdentity,
    pub(crate) log: StableObjectIdentity,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PersistedState {
    pub(crate) version: u32,
    pub(crate) store_sequence: u64,
    #[serde(default)]
    pub(crate) trusted_time_floor_ms: u64,
    #[serde(default)]
    pub(crate) store_identity: Option<PersistedStoreIdentity>,
    pub(crate) next_fencing_tokens: BTreeMap<String, u64>,
    pub(crate) operations: BTreeMap<String, String>,
    pub(crate) idempotency: BTreeMap<String, String>,
    pub(crate) active_leases: BTreeMap<String, OperationLease>,
    pub(crate) journals: BTreeMap<String, String>,
    pub(crate) manifests: BTreeMap<String, EncodedManifest>,
    pub(crate) pending_manifests: BTreeMap<String, EncodedManifest>,
    pub(crate) generations: BTreeMap<String, StoredGeneration>,
    #[serde(default)]
    pub(crate) pending_generation_deletions: BTreeMap<String, PendingRecoveryDeletion>,
    #[serde(default)]
    pub(crate) active_profiles: BTreeMap<String, ActiveProfilePointer>,
    #[serde(default)]
    pub(crate) profile_switch_commits: BTreeMap<String, StoredProfileSwitchCommit>,
}

impl Default for PersistedState {
    fn default() -> Self {
        Self {
            version: STORE_VERSION,
            store_sequence: 0,
            trusted_time_floor_ms: 0,
            store_identity: None,
            next_fencing_tokens: BTreeMap::new(),
            operations: BTreeMap::new(),
            idempotency: BTreeMap::new(),
            active_leases: BTreeMap::new(),
            journals: BTreeMap::new(),
            manifests: BTreeMap::new(),
            pending_manifests: BTreeMap::new(),
            generations: BTreeMap::new(),
            pending_generation_deletions: BTreeMap::new(),
            active_profiles: BTreeMap::new(),
            profile_switch_commits: BTreeMap::new(),
        }
    }
}

#[derive(Debug)]
pub(crate) struct StoreIdentityBinding {
    pub(crate) root: StableObjectIdentity,
    pub(crate) lock: Mutex<Option<StableObjectIdentity>>,
    pub(crate) log: Mutex<Option<StableObjectIdentity>>,
}
