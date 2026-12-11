use super::*;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FileClaim {
    pub path: ValidatedRelativePath,
    /// Runtime-produced, platform-aware identity key. This freezes no
    /// incorrect approximation of Windows case/alias semantics in this crate.
    pub path_identity_key: String,
    pub sha256: String,
    /// Installed instance IDs scoped to the enclosing installation ledger.
    /// The globally stable owner key is `(installation_id, instance_id)`.
    pub owners: BTreeSet<String>,
}

impl FileClaim {
    pub fn validate(&self) -> Result<(), SchemaError> {
        if valid_identity_key(&self.path_identity_key)
            && valid_sha256(&self.sha256)
            && !self.owners.is_empty()
            && self.owners.iter().all(|owner| valid_id(owner, 256))
        {
            Ok(())
        } else {
            Err(SchemaError::InvalidDocument("file claim"))
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct InstalledFileRef {
    pub path: ValidatedRelativePath,
    pub path_identity_key: String,
    pub expected_sha256: String,
}

impl InstalledFileRef {
    fn validate(&self) -> Result<(), SchemaError> {
        if valid_identity_key(&self.path_identity_key) && valid_sha256(&self.expected_sha256) {
            Ok(())
        } else {
            Err(SchemaError::InvalidDocument("installed file reference"))
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct InstalledModPayload {
    /// Stable identity for this installed instance within `installation_id`.
    /// File ownership always refers to this value, never to a provider-local
    /// mod ID. Cross-installation consumers must use [`InstalledModKey`].
    pub instance_id: String,
    pub mod_id: String,
    pub installation_id: String,
    pub display_name: String,
    #[serde(default)]
    pub version: Option<String>,
    pub provider: ProviderRef,
    #[serde(default)]
    pub archive_sha256: Option<String>,
    pub file_plan_fingerprint: String,
    pub manifest_generation: u64,
    pub installed_at_ms: u64,
    pub updated_at_ms: u64,
    pub files: Vec<InstalledFileRef>,
}

pub type InstalledModRecord = ValidatedContract<InstalledModPayload>;

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct InstalledModKey {
    pub installation_id: String,
    pub instance_id: String,
}

impl ValidatedContract<InstalledModPayload> {
    #[must_use]
    pub fn key(&self) -> InstalledModKey {
        InstalledModKey {
            installation_id: self.installation_id.clone(),
            instance_id: self.instance_id.clone(),
        }
    }
}

impl crate::schema::private::Sealed for InstalledModPayload {}
impl ContractPayload for InstalledModPayload {
    const KIND: ContractKind = ContractKind::InstalledMod;
    const VERSION: u32 = PRODUCT_SCHEMA_VERSION;

    fn validate(&self) -> Result<(), SchemaError> {
        if !valid_id(&self.instance_id, 256)
            || !valid_id(&self.mod_id, 256)
            || !valid_id(&self.installation_id, 256)
            || self.display_name.is_empty()
            || self.display_name.len() > 512
            || self.manifest_generation == 0
            || self.updated_at_ms < self.installed_at_ms
            || !valid_sha256(&self.file_plan_fingerprint)
            || self
                .archive_sha256
                .as_deref()
                .is_some_and(|hash| !valid_sha256(hash))
            || self.provider.validate().is_err()
        {
            return Err(SchemaError::InvalidDocument("installed mod"));
        }
        let mut identities = BTreeSet::new();
        for file in &self.files {
            file.validate()?;
            if !identities.insert(&file.path_identity_key) {
                return Err(SchemaError::InvalidDocument("duplicate installed file"));
            }
        }
        Ok(())
    }
}

/// The single authoritative ownership ledger for an installation generation.
/// Installed-mod records refer to the same generation but never duplicate the
/// complete owner set.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct InstallationClaimsLedgerPayload {
    pub installation_id: String,
    pub manifest_generation: u64,
    pub updated_at_ms: u64,
    pub claims: Vec<FileClaim>,
}

pub type InstallationClaimsLedger = ValidatedContract<InstallationClaimsLedgerPayload>;

impl crate::schema::private::Sealed for InstallationClaimsLedgerPayload {}
impl ContractPayload for InstallationClaimsLedgerPayload {
    const KIND: ContractKind = ContractKind::ClaimsLedger;
    const VERSION: u32 = PRODUCT_SCHEMA_VERSION;

    fn validate(&self) -> Result<(), SchemaError> {
        if !valid_id(&self.installation_id, 256) || self.manifest_generation == 0 {
            return Err(SchemaError::InvalidDocument("claims ledger"));
        }
        let mut identities = BTreeSet::new();
        for claim in &self.claims {
            claim.validate()?;
            if !identities.insert(&claim.path_identity_key) {
                return Err(SchemaError::InvalidDocument("divergent duplicate claim"));
            }
        }
        Ok(())
    }
}

pub fn validate_installed_record_against_ledger(
    record: &InstalledModRecord,
    ledger: &InstallationClaimsLedger,
) -> Result<(), SchemaError> {
    record.validate()?;
    ledger.validate()?;
    if record.installation_id != ledger.installation_id
        || record.manifest_generation != ledger.manifest_generation
    {
        return Err(SchemaError::InvalidDocument("manifest generation mismatch"));
    }
    let claimed: BTreeMap<_, _> = ledger
        .claims
        .iter()
        .map(|claim| (&claim.path_identity_key, claim))
        .collect();
    let installed: BTreeMap<_, _> = record
        .files
        .iter()
        .map(|file| (&file.path_identity_key, file))
        .collect();
    for file in &record.files {
        let claim = claimed
            .get(&file.path_identity_key)
            .ok_or(SchemaError::InvalidDocument("installed file has no claim"))?;
        if !claim.owners.contains(&record.instance_id)
            || !claim.sha256.eq_ignore_ascii_case(&file.expected_sha256)
            || claim.path != file.path
        {
            return Err(SchemaError::InvalidDocument(
                "installed file claim mismatch",
            ));
        }
    }
    if ledger.claims.iter().any(|claim| {
        claim.owners.contains(&record.instance_id)
            && !installed.contains_key(&claim.path_identity_key)
    }) {
        return Err(SchemaError::InvalidDocument(
            "owner claim missing from mod record",
        ));
    }
    Ok(())
}

/// Validates one complete manifest generation. This is the persistence
/// boundary for installation-scoped installed-instance IDs and exact,
/// bidirectional owner references. Callers combining installations must key
/// records by [`InstalledModKey`].
pub fn validate_installation_manifest(
    records: &[InstalledModRecord],
    ledger: &InstallationClaimsLedger,
) -> Result<(), SchemaError> {
    ledger.validate()?;
    let mut instances = BTreeMap::new();
    for record in records {
        if instances
            .insert(record.instance_id.as_str(), record)
            .is_some()
        {
            return Err(SchemaError::InvalidDocument("duplicate installed instance"));
        }
        validate_installed_record_against_ledger(record, ledger)?;
    }
    for claim in &ledger.claims {
        for owner in &claim.owners {
            if !instances.contains_key(owner.as_str()) {
                return Err(SchemaError::InvalidDocument("orphan file owner"));
            }
        }
    }
    Ok(())
}
