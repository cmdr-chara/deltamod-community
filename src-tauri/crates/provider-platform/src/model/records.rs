use super::*;

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderPage {
    provider: KnownProvider,
    scope_digest: CacheIdentity,
    items: Vec<ProviderItem>,
    has_more: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    total_count: Option<u64>,
    duplicate_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    attribution: Option<String>,
    cache_identity: CacheIdentity,
}

impl ProviderPage {
    pub(crate) fn new(
        provider: KnownProvider,
        request: &SearchRequest,
        items: Vec<ProviderItem>,
        has_more: bool,
        total_count: Option<u64>,
        attribution: Option<String>,
    ) -> ProviderResult<Self> {
        request.validate_for(provider)?;
        if items.len() > MAX_RESULT_ITEMS {
            return Err(ProviderFailure::invalid_payload(provider));
        }
        let mut identities = BTreeSet::new();
        let mut normalized = Vec::with_capacity(items.len());
        let mut duplicate_count = 0;
        for item in items {
            validate_source(provider, item.source())?;
            if identities.insert(item.source().canonical_identity()) {
                normalized.push(item);
            } else {
                duplicate_count += 1;
            }
        }
        Ok(Self {
            provider,
            scope_digest: request.scope_digest(provider),
            items: normalized,
            has_more,
            total_count,
            duplicate_count,
            attribution: optional_stable_text(attribution.as_deref(), 512),
            cache_identity: request.cache_identity(provider),
        })
    }

    #[must_use]
    pub const fn provider(&self) -> KnownProvider {
        self.provider
    }

    #[must_use]
    pub fn scope_digest(&self) -> &CacheIdentity {
        &self.scope_digest
    }

    #[must_use]
    pub fn items(&self) -> &[ProviderItem] {
        &self.items
    }

    #[must_use]
    pub const fn has_more(&self) -> bool {
        self.has_more
    }

    #[must_use]
    pub const fn total_count(&self) -> Option<u64> {
        self.total_count
    }

    #[must_use]
    pub const fn duplicate_count(&self) -> usize {
        self.duplicate_count
    }

    #[must_use]
    pub fn attribution(&self) -> Option<&str> {
        self.attribution.as_deref()
    }

    #[must_use]
    pub fn cache_identity(&self) -> &CacheIdentity {
        &self.cache_identity
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderDetails {
    item: ProviderItem,
    versions: Vec<ProviderVersion>,
    duplicate_version_count: usize,
}

impl ProviderDetails {
    pub(crate) fn new(
        provider: KnownProvider,
        item: ProviderItem,
        versions: Vec<ProviderVersion>,
    ) -> ProviderResult<Self> {
        validate_source(provider, item.source())?;
        if versions.len() > MAX_VERSION_ENTRIES {
            return Err(ProviderFailure::invalid_payload(provider));
        }
        let identity = item.source().canonical_identity();
        let mut version_keys = BTreeSet::new();
        let mut normalized = Vec::with_capacity(versions.len());
        let mut duplicate_version_count = 0;
        for version in versions {
            if version.source().canonical_identity() != identity {
                return Err(ProviderFailure::invalid_payload(provider));
            }
            let key = version.cache_identity();
            if version_keys.insert(key) {
                normalized.push(version);
            } else {
                duplicate_version_count += 1;
            }
        }
        Ok(Self {
            item,
            versions: normalized,
            duplicate_version_count,
        })
    }

    #[must_use]
    pub fn item(&self) -> &ProviderItem {
        &self.item
    }

    #[must_use]
    pub fn versions(&self) -> &[ProviderVersion] {
        &self.versions
    }

    #[must_use]
    pub const fn duplicate_version_count(&self) -> usize {
        self.duplicate_version_count
    }
}

/// A direct download resolution. This type is intentionally not serializable, and its custom
/// debug representation delegates to the query-redacting URL wrapper.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DownloadResolution {
    source: ProviderRef,
    url: EphemeralDownloadUrl,
    file_name: String,
    size_bytes: Option<u64>,
    sha256: Option<String>,
}

impl DownloadResolution {
    pub(crate) fn new(
        provider: KnownProvider,
        source: ProviderRef,
        url: EphemeralDownloadUrl,
        file_name: impl Into<String>,
        size_bytes: Option<u64>,
        sha256: Option<String>,
    ) -> ProviderResult<Self> {
        validate_source(provider, &source)?;
        let file_name = safe_file_name(&file_name.into(), 255)
            .ok_or_else(|| ProviderFailure::invalid_payload(provider))?;
        let sha256 = match sha256.as_deref() {
            Some(value) => Some(
                normalize_sha256(value)
                    .ok_or_else(|| ProviderFailure::invalid_payload(provider))?,
            ),
            None => None,
        };
        Ok(Self {
            source,
            url,
            file_name,
            size_bytes,
            sha256,
        })
    }

    #[must_use]
    pub fn source(&self) -> &ProviderRef {
        &self.source
    }

    #[must_use]
    pub fn url(&self) -> &EphemeralDownloadUrl {
        &self.url
    }

    #[must_use]
    pub fn file_name(&self) -> &str {
        &self.file_name
    }

    #[must_use]
    pub const fn size_bytes(&self) -> Option<u64> {
        self.size_bytes
    }

    #[must_use]
    pub fn sha256(&self) -> Option<&str> {
        self.sha256.as_deref()
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderSourceRecord {
    source: ProviderRef,
    #[serde(skip_serializing_if = "Option::is_none")]
    archive_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<String>,
}

impl ProviderSourceRecord {
    pub(crate) fn new(
        provider: KnownProvider,
        source: ProviderRef,
        archive_sha256: Option<String>,
        version: Option<String>,
    ) -> ProviderResult<Self> {
        validate_source(provider, &source)?;
        let archive_sha256 = match archive_sha256.as_deref() {
            Some(value) => Some(
                normalize_sha256(value)
                    .ok_or_else(|| ProviderFailure::invalid_payload(provider))?,
            ),
            None => None,
        };
        let version = match version.as_deref() {
            Some(value) => Some(
                normalize_version_label(value)
                    .ok_or_else(|| ProviderFailure::invalid_payload(provider))?,
            ),
            None => None,
        };
        Ok(Self {
            source,
            archive_sha256,
            version,
        })
    }

    #[must_use]
    pub fn source(&self) -> &ProviderRef {
        &self.source
    }

    #[must_use]
    pub fn archive_sha256(&self) -> Option<&str> {
        self.archive_sha256.as_deref()
    }

    #[must_use]
    pub fn version(&self) -> Option<&str> {
        self.version.as_deref()
    }
}
