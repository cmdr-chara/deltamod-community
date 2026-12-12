use super::*;

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderItem {
    source: ProviderRef,
    title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    author: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    updated_at: Option<String>,
    images: Vec<String>,
    content_rating: ContentRating,
    #[serde(skip_serializing_if = "Option::is_none")]
    downloads: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    endorsements: Option<u64>,
    featured: bool,
}

pub(crate) struct ProviderItemInput {
    pub source: ProviderRef,
    pub title: String,
    pub summary: Option<String>,
    pub author: Option<String>,
    pub updated_at: Option<String>,
    pub content_rating: ContentRating,
    pub downloads: Option<u64>,
    pub endorsements: Option<u64>,
    pub featured: bool,
}

impl ProviderItem {
    pub(crate) fn from_input(
        provider: KnownProvider,
        input: ProviderItemInput,
    ) -> ProviderResult<Self> {
        validate_source(provider, &input.source)?;
        let title = required_stable_text(&input.title, 512)
            .ok_or_else(|| ProviderFailure::invalid_payload(provider))?;
        Ok(Self {
            source: input.source,
            title,
            summary: optional_stable_text(input.summary.as_deref(), 4096),
            author: optional_stable_text(input.author.as_deref(), 256),
            updated_at: optional_stable_text(input.updated_at.as_deref(), 128),
            // External image URLs are intentionally omitted until a trusted proxy/cache owns
            // their transport. Stable provider data must never retain signed URL material.
            images: Vec::new(),
            content_rating: input.content_rating,
            downloads: input.downloads,
            endorsements: input.endorsements,
            featured: input.featured,
        })
    }

    #[must_use]
    pub fn source(&self) -> &ProviderRef {
        &self.source
    }

    #[must_use]
    pub fn title(&self) -> &str {
        &self.title
    }

    #[must_use]
    pub fn summary(&self) -> Option<&str> {
        self.summary.as_deref()
    }

    #[must_use]
    pub fn author(&self) -> Option<&str> {
        self.author.as_deref()
    }

    #[must_use]
    pub fn updated_at(&self) -> Option<&str> {
        self.updated_at.as_deref()
    }

    #[must_use]
    pub fn images(&self) -> &[String] {
        &self.images
    }

    #[must_use]
    pub const fn content_rating(&self) -> ContentRating {
        self.content_rating
    }

    #[must_use]
    pub const fn downloads(&self) -> Option<u64> {
        self.downloads
    }

    #[must_use]
    pub const fn endorsements(&self) -> Option<u64> {
        self.endorsements
    }

    #[must_use]
    pub const fn featured(&self) -> bool {
        self.featured
    }

    #[must_use]
    pub fn cache_identity(&self) -> CacheIdentity {
        CacheIdentity::for_item(&self.source)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderVersion {
    source: ProviderRef,
    label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    file_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    size_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    published_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sha256: Option<String>,
    primary: bool,
    directly_downloadable: bool,
}

pub(crate) struct ProviderVersionInput {
    pub source: ProviderRef,
    pub label: String,
    pub file_name: Option<String>,
    pub size_bytes: Option<u64>,
    pub published_at: Option<String>,
    pub sha256: Option<String>,
    pub primary: bool,
    pub directly_downloadable: bool,
}

impl ProviderVersion {
    pub(crate) fn from_input(
        provider: KnownProvider,
        input: ProviderVersionInput,
    ) -> ProviderResult<Self> {
        validate_source(provider, &input.source)?;
        if input.source.artifact_id().is_none() {
            return Err(ProviderFailure::invalid_payload(provider));
        }
        let label = normalize_version_label(&input.label)
            .ok_or_else(|| ProviderFailure::invalid_payload(provider))?;
        let file_name = match input.file_name.as_deref() {
            Some(value) => Some(
                safe_file_name(value, 255)
                    .ok_or_else(|| ProviderFailure::invalid_payload(provider))?,
            ),
            None => None,
        };
        let sha256 = match input.sha256.as_deref() {
            Some(value) => Some(
                normalize_sha256(value)
                    .ok_or_else(|| ProviderFailure::invalid_payload(provider))?,
            ),
            None => None,
        };
        Ok(Self {
            source: input.source,
            label,
            file_name,
            size_bytes: input.size_bytes,
            published_at: optional_stable_text(input.published_at.as_deref(), 128),
            sha256,
            primary: input.primary,
            directly_downloadable: input.directly_downloadable,
        })
    }

    #[must_use]
    pub fn source(&self) -> &ProviderRef {
        &self.source
    }

    #[must_use]
    pub fn label(&self) -> &str {
        &self.label
    }

    #[must_use]
    pub fn file_name(&self) -> Option<&str> {
        self.file_name.as_deref()
    }

    #[must_use]
    pub const fn size_bytes(&self) -> Option<u64> {
        self.size_bytes
    }

    #[must_use]
    pub fn published_at(&self) -> Option<&str> {
        self.published_at.as_deref()
    }

    #[must_use]
    pub fn sha256(&self) -> Option<&str> {
        self.sha256.as_deref()
    }

    #[must_use]
    pub const fn primary(&self) -> bool {
        self.primary
    }

    #[must_use]
    pub const fn directly_downloadable(&self) -> bool {
        self.directly_downloadable
    }

    #[must_use]
    pub fn cache_identity(&self) -> CacheIdentity {
        CacheIdentity::for_version(&self.source)
    }
}
