use crate::{
    digest::sha256_framed_hex,
    text_policy::{
        credential_shaped_identifier, credential_shaped_scope, credential_shaped_text,
        normalize_version_label, safe_stable_basename, stable_text_allowed,
    },
    url_policy::EphemeralDownloadUrl,
    KnownProvider, ProviderFailure, ProviderResult,
};
use deltamod_product_contracts::{
    ProviderAccountState, ProviderArtifactKind, ProviderItemKind, ProviderRef, ProviderResourceId,
    ProviderScope,
};
use serde::{
    de::{DeserializeOwned, DeserializeSeed, MapAccess, SeqAccess, Visitor},
    Deserialize, Serialize,
};
use serde_json::Value;
use std::{collections::BTreeSet, fmt};
use url::Url;

const MAX_SCOPE_BYTES: usize = 128;
const MAX_QUERY_BYTES: usize = 256;
mod items;
mod json;
mod normalize;
mod records;

pub use items::*;
pub(crate) use normalize::*;
pub use records::*;

pub(crate) use json::{decode_json, decode_json_with_array_limits, JsonArrayLimit};

pub(crate) const MAX_RESULT_ITEMS: usize = 200;
pub(crate) const MAX_VERSION_ENTRIES: usize = 128;
const SEARCH_CACHE_DOMAIN: &[u8] = b"deltamod.provider-platform/search-cache/v3";
const PAGE_SCOPE_DOMAIN: &[u8] = b"deltamod.provider-platform/page-scope/v1";
const ITEM_CACHE_DOMAIN: &[u8] = b"deltamod.provider-platform/item-cache/v2";
const VERSION_CACHE_DOMAIN: &[u8] = b"deltamod.provider-platform/version-cache/v2";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchSort {
    Relevance,
    LatestAdded,
    LatestUpdated,
    Trending,
}

/// Transient operational search input. It must never become a stable serialized artifact.
///
/// ```compile_fail
/// use deltamod_provider_platform::{KnownProvider, SearchRequest, SearchSort};
///
/// let request = SearchRequest::new(
///     KnownProvider::Nexus,
///     "deltarune",
///     "transient query",
///     SearchSort::Relevance,
///     0,
///     25,
/// ).unwrap();
/// let _serialized = serde_json::to_string(&request).unwrap();
/// ```
#[derive(Clone, Eq, PartialEq)]
pub struct SearchRequest {
    provider: KnownProvider,
    scope: String,
    query: String,
    sort: SearchSort,
    offset: u32,
    limit: u32,
}

impl SearchRequest {
    pub fn new(
        provider: KnownProvider,
        scope: impl AsRef<str>,
        query: impl AsRef<str>,
        sort: SearchSort,
        offset: u32,
        limit: u32,
    ) -> ProviderResult<Self> {
        let raw_scope = scope.as_ref();
        let raw_query = query.as_ref();
        if raw_scope.len() > MAX_SCOPE_BYTES
            || raw_query.len() > MAX_QUERY_BYTES
            || raw_scope.chars().any(char::is_control)
            || raw_query.chars().any(char::is_control)
            || credential_bearing_url(raw_scope)
            || credential_bearing_url(raw_query)
            || offset > 1_000_000
            || !(1..=50).contains(&limit)
        {
            return Err(ProviderFailure::invalid_request(provider));
        }
        let scope = canonical_search_scope(provider, raw_scope)?;
        let query = normalize_whitespace(raw_query);
        Ok(Self {
            provider,
            scope,
            query,
            sort,
            offset,
            limit,
        })
    }

    #[must_use]
    pub fn scope(&self) -> &str {
        &self.scope
    }

    #[must_use]
    pub fn query(&self) -> &str {
        &self.query
    }

    #[must_use]
    pub const fn sort(&self) -> SearchSort {
        self.sort
    }

    #[must_use]
    pub const fn offset(&self) -> u32 {
        self.offset
    }

    #[must_use]
    pub const fn limit(&self) -> u32 {
        self.limit
    }

    pub(crate) fn validate_for(&self, provider: KnownProvider) -> ProviderResult<()> {
        let valid_scope = canonical_search_scope(provider, &self.scope)
            .is_ok_and(|canonical| canonical == self.scope);
        if self.provider != provider || !valid_scope {
            Err(ProviderFailure::invalid_request(provider))
        } else {
            Ok(())
        }
    }

    #[must_use]
    pub fn cache_identity(&self, provider: KnownProvider) -> CacheIdentity {
        let normalized_query = self.query.to_lowercase();
        let offset = self.offset.to_be_bytes();
        let limit = self.limit.to_be_bytes();
        CacheIdentity(sha256_framed_hex(
            SEARCH_CACHE_DOMAIN,
            &[
                self.provider.as_str().as_bytes(),
                provider.as_str().as_bytes(),
                self.scope.as_bytes(),
                normalized_query.as_bytes(),
                search_sort_name(self.sort).as_bytes(),
                &offset,
                &limit,
            ],
        ))
    }

    fn scope_digest(&self, provider: KnownProvider) -> CacheIdentity {
        CacheIdentity(sha256_framed_hex(
            PAGE_SCOPE_DOMAIN,
            &[
                self.provider.as_str().as_bytes(),
                provider.as_str().as_bytes(),
                self.scope.as_bytes(),
            ],
        ))
    }
}

impl fmt::Debug for SearchRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SearchRequest")
            .field("provider", &self.provider)
            .field("scope", &"<redacted>")
            .field(
                "query",
                &if self.query.is_empty() {
                    "<empty>"
                } else {
                    "<redacted>"
                },
            )
            .field("sort", &self.sort)
            .field("offset", &self.offset)
            .field("limit", &self.limit)
            .finish()
    }
}

fn canonical_search_scope(provider: KnownProvider, value: &str) -> ProviderResult<String> {
    let value = value.trim();
    let canonical = match provider {
        KnownProvider::GameBanana => value
            .parse::<u64>()
            .ok()
            .filter(|id| *id > 0)
            .map(|id| id.to_string()),
        KnownProvider::Nexus | KnownProvider::ModDb => {
            if value.len() > 80 || credential_shaped_scope(value) {
                return Err(ProviderFailure::invalid_request(provider));
            }
            let canonical = value.to_ascii_lowercase();
            (canonical
                .bytes()
                .next()
                .is_some_and(|byte| byte.is_ascii_alphanumeric())
                && canonical
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                && ProviderScope::parse(&canonical).is_ok())
            .then_some(canonical)
        }
        KnownProvider::GameJolt | KnownProvider::Itch | KnownProvider::Local => None,
    };
    canonical.ok_or_else(|| ProviderFailure::invalid_request(provider))
}

fn credential_bearing_url(value: &str) -> bool {
    let Ok(url) = Url::parse(value) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    if !url.username().is_empty() || url.password().is_some() {
        return true;
    }
    if url.query_pairs().any(|(key, _)| sensitive_url_key(&key)) {
        return true;
    }
    url.fragment().is_some_and(|fragment| {
        let fragment = fragment.to_ascii_lowercase();
        [
            "token=",
            "password=",
            "passwd=",
            "secret=",
            "signature=",
            "authorization=",
            "credential=",
        ]
        .iter()
        .any(|marker| fragment.contains(marker))
    })
}

fn sensitive_url_key(key: &str) -> bool {
    let normalized = key.to_ascii_lowercase().replace(['-', '.'], "_");
    matches!(
        normalized.as_str(),
        "token"
            | "access_token"
            | "auth_token"
            | "api_key"
            | "apikey"
            | "password"
            | "passwd"
            | "secret"
            | "signature"
            | "authorization"
            | "credential"
    ) || normalized.ends_with("_token")
        || normalized.ends_with("_secret")
}

fn search_sort_name(sort: SearchSort) -> &'static str {
    match sort {
        SearchSort::Relevance => "relevance",
        SearchSort::LatestAdded => "latest_added",
        SearchSort::LatestUpdated => "latest_updated",
        SearchSort::Trending => "trending",
    }
}

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct CacheIdentity(String);

impl CacheIdentity {
    #[must_use]
    pub fn for_item(source: &ProviderRef) -> Self {
        Self(sha256_framed_hex(
            ITEM_CACHE_DOMAIN,
            &[source.canonical_identity().as_bytes()],
        ))
    }

    #[must_use]
    pub fn for_version(source: &ProviderRef) -> Self {
        let canonical_identity = source.canonical_identity();
        Self(sha256_framed_hex(
            VERSION_CACHE_DOMAIN,
            &[
                canonical_identity.as_bytes(),
                source.artifact_kind().as_str().as_bytes(),
                source
                    .artifact_id()
                    .map_or(b"".as_slice(), |id| id.as_str().as_bytes()),
                source
                    .version_id()
                    .map_or(b"".as_slice(), |id| id.as_str().as_bytes()),
            ],
        ))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContentRating {
    General,
    Adult,
    Unknown,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderAccount {
    provider: KnownProvider,
    state: ProviderAccountState,
    #[serde(skip_serializing_if = "Option::is_none")]
    display_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    account_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    premium: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    supporter: Option<bool>,
}

impl ProviderAccount {
    pub(crate) fn new(
        provider: KnownProvider,
        state: ProviderAccountState,
        display_name: Option<String>,
        account_id: Option<String>,
        premium: Option<bool>,
        supporter: Option<bool>,
    ) -> ProviderResult<Self> {
        let display_name = optional_stable_text(display_name.as_deref(), 128);
        let account_id = account_id
            .as_deref()
            .map(str::trim)
            .filter(|value| {
                !value.is_empty()
                    && value.len() <= 128
                    && !value.chars().any(char::is_control)
                    && stable_text_allowed(value)
            })
            .map(str::to_owned);
        if state == ProviderAccountState::SignedIn && display_name.is_none() && account_id.is_none()
        {
            return Err(ProviderFailure::invalid_payload(provider));
        }
        Ok(Self {
            provider,
            state,
            display_name,
            account_id,
            premium,
            supporter,
        })
    }

    #[must_use]
    pub fn not_required(provider: KnownProvider) -> Self {
        Self {
            provider,
            state: ProviderAccountState::NotRequired,
            display_name: None,
            account_id: None,
            premium: None,
            supporter: None,
        }
    }

    #[must_use]
    pub const fn provider(&self) -> KnownProvider {
        self.provider
    }

    #[must_use]
    pub const fn state(&self) -> ProviderAccountState {
        self.state
    }

    #[must_use]
    pub fn display_name(&self) -> Option<&str> {
        self.display_name.as_deref()
    }

    #[must_use]
    pub fn account_id(&self) -> Option<&str> {
        self.account_id.as_deref()
    }

    #[must_use]
    pub const fn premium(&self) -> Option<bool> {
        self.premium
    }

    #[must_use]
    pub const fn supporter(&self) -> Option<bool> {
        self.supporter
    }
}
