use crate::{
    channels::nexus_oauth,
    error,
    provider_cache::{CacheFreshness, ProviderCatalogCache},
    state::AppState,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use deltamod_credentials_adapter::CredentialKind;
use deltamod_network_domain::{validate_https_url, BrowseRequest, Provider};
use deltamod_network_runtime::{ModDb, ModEntry, Provider as RuntimeProvider, RuntimeError};
use deltamod_provider_platform::{
    normalize_provider_error, KnownProvider, ProviderErrorInput, ProviderFailureKind,
};
use deltamod_tauri_os_adapters::validate_https_external;
use serde_json::{json, Value};
use std::time::{SystemTime, UNIX_EPOCH};
use tauri::AppHandle;
use tauri_plugin_opener::OpenerExt;
use url::Url;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ShopProvider {
    GameBanana,
    Nexus,
    ModDb,
}

impl ShopProvider {
    const fn network_provider(self) -> Option<Provider> {
        match self {
            Self::GameBanana => Some(Provider::GameBanana),
            Self::Nexus => Some(Provider::Nexus),
            Self::ModDb => Some(Provider::ModDb),
        }
    }
}

const NEXUS_CATALOG_QUERY: &str = r#"
query BrowseMods($filter: ModsFilter, $sort: [ModsSort!], $offset: Int, $count: Int) {
  mods(filter: $filter, sort: $sort, offset: $offset, count: $count) {
    totalCount
    nodes {
      modId
      name
      summary
      author
      updatedAt
      pictureUrl
      adultContent
      downloads
      endorsements
    }
  }
}
"#;

fn legacy_mod_image_from_roots<I>(roots: I, uid: &str) -> Option<String>
where
    I: IntoIterator<Item = std::path::PathBuf>,
{
    for root in roots {
        let Ok(directory) = std::fs::symlink_metadata(&root) else {
            continue;
        };
        if !directory.is_dir() || directory.file_type().is_symlink() {
            continue;
        }
        let identity_path = root.join("__deltaID.json");
        let Ok(identity_meta) = std::fs::symlink_metadata(&identity_path) else {
            continue;
        };
        if !identity_meta.is_file()
            || identity_meta.file_type().is_symlink()
            || identity_meta.len() > 64 * 1024
        {
            continue;
        }
        let Ok(identity_bytes) = std::fs::read(&identity_path) else {
            continue;
        };
        let Ok(identity) = serde_json::from_slice::<Value>(&identity_bytes) else {
            continue;
        };
        if identity.get("uniqueId").and_then(Value::as_str) != Some(uid) {
            continue;
        }
        let icon_path = root.join("icon.png");
        let Ok(icon_meta) = std::fs::symlink_metadata(&icon_path) else {
            continue;
        };
        if !icon_meta.is_file()
            || icon_meta.file_type().is_symlink()
            || icon_meta.len() == 0
            || icon_meta.len() > 4 * 1024 * 1024
        {
            continue;
        }
        let Ok(icon) = std::fs::read(icon_path) else {
            continue;
        };
        if !icon.starts_with(b"\x89PNG\r\n\x1a\n") {
            continue;
        }
        return Some(format!("data:image/png;base64,{}", STANDARD.encode(icon)));
    }
    None
}

fn legacy_mod_image(state: &AppState, uid: &str) -> Option<String> {
    let entries = std::fs::read_dir(state.data_root.root.join("packets")).ok()?;
    legacy_mod_image_from_roots(entries.flatten().map(|entry| entry.path()), uid)
}

fn provider(value: &str) -> Option<ShopProvider> {
    match value {
        "gamebanana" => Some(ShopProvider::GameBanana),
        "nexus" => Some(ShopProvider::Nexus),
        "moddb" => Some(ShopProvider::ModDb),
        _ => None,
    }
}

fn current_game(state: &AppState) -> Option<Value> {
    state
        .game
        .dispatch("getCurrentGameInfo", &[])
        .ok()
        .flatten()
        .filter(|game| !game.is_null())
}

fn requested_game(state: &AppState, request: &Value) -> Option<Value> {
    let Some(game_id) = request.get("gameId").and_then(Value::as_str) else {
        return current_game(state);
    };
    if game_id.is_empty()
        || game_id.len() > 120
        || !game_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        return None;
    }
    state
        .game
        .dispatch("getGameInfo", &[json!(game_id)])
        .ok()
        .flatten()
        .filter(|game| !game.is_null())
}

fn mapped_source(game: &Value, provider: Provider) -> Option<&str> {
    match provider {
        Provider::GameBanana => game
            .pointer("/gamebanana/id")
            .and_then(Value::as_u64)
            .filter(|id| *id > 0)
            .map(|_| "gamebanana"),
        Provider::Nexus => game
            .pointer("/sources/nexus/domain")
            .and_then(Value::as_str),
        Provider::ModDb => game.pointer("/sources/moddb/slug").and_then(Value::as_str),
    }
    .filter(|value| !value.is_empty())
}

fn gamebanana_catalog_url(game: &Value, raw: &str) -> Option<String> {
    let game_id = game
        .pointer("/gamebanana/id")?
        .as_u64()
        .filter(|id| *id > 0)?;
    let safe = validate_https_url(Provider::GameBanana, raw).ok()?;
    if safe.host != "gamebanana.com" {
        return None;
    }
    let parsed = Url::parse(&safe.raw).ok()?;
    let segments = parsed.path_segments()?.collect::<Vec<_>>();
    let game_id_text = game_id.to_string();
    let game_feed = segments.len() == 4
        && segments[0] == "apiv11"
        && segments[1] == "Game"
        && segments[2] == game_id_text
        && matches!(segments[3], "Subfeed" | "TopSubs");
    let search = segments == ["apiv11", "Util", "Search", "Results"]
        && parsed
            .query_pairs()
            .any(|(key, value)| key == "_idGameRow" && value == game_id_text)
        && parsed
            .query_pairs()
            .any(|(key, value)| key == "_sModelName" && value == "Mod")
        && parsed.query_pairs().any(|(key, value)| {
            key == "_sSearchString"
                && !value.is_empty()
                && value.len() <= 256
                && !value.chars().any(char::is_control)
        });
    // A mod's file list, needed before every one-click download.
    let profile_page = segments.len() == 4
        && segments[0] == "apiv11"
        && matches!(segments[1], "Mod" | "Wip")
        && !segments[2].is_empty()
        && segments[2].len() <= 12
        && segments[2].bytes().all(|byte| byte.is_ascii_digit())
        && segments[3] == "ProfilePage"
        && parsed.query().is_none();
    (game_feed || search || profile_page).then_some(safe.raw)
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

fn annotate_legacy_catalog_copy(result: &mut Value) {
    let Some(object) = result.as_object_mut() else {
        return;
    };
    // These catalog shapes and fields were emitted as fixed app-owned copy by
    // the previous generator. Do not infer ownership from Nexus titles/authors:
    // an actual provider name can equal an old generated fallback.
    let legacy_moddb = object.get("provider").and_then(Value::as_str) == Some("moddb")
        && object.get("catalogScope").and_then(Value::as_str) == Some("recent-rss")
        && object.get("feedLimit").and_then(Value::as_u64) == Some(10)
        && object.get("attribution").and_then(Value::as_str)
            == Some("ModDB RSS exposes only its 10 most recent downloads");
    let legacy_nexus = object.get("provider").and_then(Value::as_str) == Some("nexus")
        && object.get("catalogScope").and_then(Value::as_str) == Some("page")
        && object.get("attribution").and_then(Value::as_str)
            == Some("Metadata and popularity counts provided by Nexus Mods");
    if !object.contains_key("attributionSource") && !object.contains_key("attributionSourceArgs") {
        if legacy_moddb {
            object.insert(
                "attributionSource".into(),
                json!("ModDB RSS exposes only its {0} most recent downloads"),
            );
            object.insert("attributionSourceArgs".into(), json!([10]));
        } else if legacy_nexus {
            object.insert(
                "attributionSource".into(),
                json!("Metadata and popularity counts provided by Nexus Mods"),
            );
            object.insert("attributionSourceArgs".into(), json!([]));
        }
    }
    if !legacy_moddb {
        return;
    }
    let Some(items) = object.get_mut("items").and_then(Value::as_array_mut) else {
        return;
    };
    for item in items.iter_mut().filter_map(Value::as_object_mut) {
        if item.get("provider").and_then(Value::as_str) == Some("moddb")
            && item.get("author").and_then(Value::as_str) == Some("ModDB contributor")
            && !item.contains_key("authorSource")
            && !item.contains_key("authorSourceArgs")
        {
            item.insert("authorSource".into(), json!("{0} contributor"));
            item.insert("authorSourceArgs".into(), json!(["ModDB"]));
        }
    }
}

fn cached_result(result: Value, cached: bool, stale: bool, stored_at_ms: Option<u64>) -> Value {
    let mut result = result;
    if cached {
        annotate_legacy_catalog_copy(&mut result);
    }
    if let Some(object) = result.as_object_mut() {
        object.insert("cached".into(), Value::Bool(cached));
        object.insert("stale".into(), Value::Bool(stale));
        if let Some(stored_at_ms) = stored_at_ms {
            object.insert("cachedAtMs".into(), Value::from(stored_at_ms));
        }
    }
    result
}

fn normalized_provider_error(provider: KnownProvider, kind: ProviderFailureKind) -> Value {
    let contract =
        normalize_provider_error(ProviderErrorInput::new(provider, kind)).into_contract();
    let payload = contract.into_payload();
    let message_source = match kind {
        ProviderFailureKind::Offline => {
            "The provider is offline. Cached results are unavailable for this request."
        }
        ProviderFailureKind::AuthenticationRequired => {
            "Connect this provider account before browsing its catalogue."
        }
        ProviderFailureKind::RateLimited => {
            "The provider rate limit was reached. Try again after the reported wait period."
        }
        _ => "The provider catalogue is temporarily unavailable.",
    };
    json!({
        "code": payload.code.as_str(),
        "messageKey": payload.message_key,
        "message": crate::localization::text(message_source),
        "messageSource": message_source,
        "retryable": payload.retryable,
        "recoveryAction": payload.recovery_action,
    })
}

fn provider_failure_kind(error: &RuntimeError) -> ProviderFailureKind {
    match error {
        RuntimeError::Http {
            status: 401 | 403, ..
        }
        | RuntimeError::Auth(_) => ProviderFailureKind::AuthenticationRequired,
        RuntimeError::Http { status: 429, .. } => ProviderFailureKind::RateLimited,
        RuntimeError::Http { .. } => ProviderFailureKind::Http,
        RuntimeError::Request(_) | RuntimeError::Io(_) | RuntimeError::DownloadTimeout => {
            ProviderFailureKind::Offline
        }
        RuntimeError::Json(_)
        | RuntimeError::Xml(_)
        | RuntimeError::TooLarge { .. }
        | RuntimeError::IncompleteDownload => ProviderFailureKind::InvalidPayload,
        RuntimeError::Cancelled => ProviderFailureKind::Cancelled,
        RuntimeError::Url(_) | RuntimeError::InvalidInput(_) => ProviderFailureKind::InvalidRequest,
        RuntimeError::Unsupported(_) => ProviderFailureKind::UnsupportedCapability,
    }
}

fn browse_with_cache<F>(
    state: &AppState,
    key: &str,
    provider: KnownProvider,
    offline: bool,
    fetch: F,
) -> Value
where
    F: FnOnce() -> Result<Value, ProviderFailureKind>,
{
    let cached = state
        .provider_cache
        .lock()
        .ok()
        .and_then(|mut cache| cache.get(key));
    if let Some(entry) = cached
        .as_ref()
        .filter(|entry| entry.freshness == CacheFreshness::Fresh && !offline)
    {
        return json!({
            "ok": true,
            "result": cached_result(entry.result.clone(), true, false, Some(entry.stored_at_ms))
        });
    }
    if !offline {
        match fetch() {
            Ok(result) => {
                if let Ok(mut cache) = state.provider_cache.lock() {
                    let _ = cache.put(key, &result);
                }
                return json!({
                    "ok": true,
                    "result": cached_result(result, false, false, Some(unix_ms()))
                });
            }
            Err(kind) => {
                if let Some(entry) = cached {
                    return json!({
                        "ok": true,
                        "result": cached_result(entry.result, true, true, Some(entry.stored_at_ms)),
                        "warning": normalized_provider_error(provider, kind),
                    });
                }
                return json!({"ok": false, "error": normalized_provider_error(provider, kind)});
            }
        }
    }
    if let Some(entry) = cached {
        return json!({
            "ok": true,
            "result": cached_result(entry.result, true, true, Some(entry.stored_at_ms)),
            "warning": normalized_provider_error(provider, ProviderFailureKind::Offline),
        });
    }
    json!({
        "ok": false,
        "error": normalized_provider_error(provider, ProviderFailureKind::Offline)
    })
}

fn moddb_catalog(slug: &str, entries: Vec<ModEntry>, query: Option<&str>) -> Value {
    let needle = query.unwrap_or_default().trim().to_ascii_lowercase();
    let items: Vec<Value> = entries
        .into_iter()
        .filter(|entry| {
            needle.is_empty()
                || entry.title.to_ascii_lowercase().contains(&needle)
                || entry
                    .summary
                    .as_deref()
                    .is_some_and(|summary| summary.to_ascii_lowercase().contains(&needle))
        })
        .map(|entry| {
            let id = entry
                .link
                .rsplit('/')
                .next()
                .filter(|value| !value.is_empty())
                .unwrap_or("moddb-download")
                .to_owned();
            let canonical_identity = format!("moddb:{}", entry.link);
            json!({
                "provider": "moddb",
                "id": id,
                "canonicalIdentity": canonical_identity,
                "title": entry.title,
                "summary": entry.summary.unwrap_or_default(),
                "author": crate::localization::format("{0} contributor", &["ModDB"]),
                "authorSource": "{0} contributor",
                "authorSourceArgs": ["ModDB"],
                "updatedAt": entry.published.unwrap_or_default(),
                "imageUrl": entry.image_url,
                "sourceUrl": entry.link,
                "contentRating": "unknown",
                "installMode": "manual",
                "actionLabel": "Open download page"
            })
        })
        .collect();
    json!({
        "provider": "moddb",
        "catalogScope": "recent-rss",
        "feedLimit": 10,
        "hasMore": false,
        "attribution": crate::localization::format("ModDB RSS exposes only its {0} most recent downloads", &["10"]),
        "attributionSource": "ModDB RSS exposes only its {0} most recent downloads",
        "attributionSourceArgs": [10],
        "catalogUrl": format!("https://www.moddb.com/games/{slug}/downloads"),
        "items": items
    })
}

fn nexus_catalog(
    state: &AppState,
    domain: &str,
    query: Option<&str>,
    sort: &str,
    offset: u32,
    count: u32,
    access_token: Option<String>,
) -> Result<Value, ProviderFailureKind> {
    let query = query.unwrap_or_default().trim();
    let secondary_sort = match sort {
        "latest_updated" => "updatedAt",
        "trending" => "endorsements",
        _ => "createdAt",
    };
    let mut filter = json!({
        "op": "AND",
        "gameDomainName": [{"value": domain, "op": "EQUALS"}]
    });
    if !query.is_empty() {
        filter["nameStemmed"] = json!([{"value": query, "op": "MATCHES"}]);
    }
    let sort_value = if !query.is_empty() {
        let secondary = match secondary_sort {
            "updatedAt" => json!({"updatedAt": {"direction": "DESC"}}),
            "endorsements" => json!({"endorsements": {"direction": "DESC"}}),
            _ => json!({"createdAt": {"direction": "DESC"}}),
        };
        json!([{"relevance": {"direction": "DESC"}}, secondary])
    } else if sort == "trending" {
        json!([
            {"endorsements": {"direction": "DESC"}},
            {"downloads": {"direction": "DESC"}}
        ])
    } else if secondary_sort == "updatedAt" {
        json!([{"updatedAt": {"direction": "DESC"}}])
    } else {
        json!([{"createdAt": {"direction": "DESC"}}])
    };
    let body = json!({
        "query": NEXUS_CATALOG_QUERY,
        "variables": {
            "filter": filter,
            "sort": sort_value,
            "offset": offset,
            "count": count
        }
    });
    let payload = state
        .network_runtime
        .block_on(state.network.nexus_graphql(body, access_token.as_deref()))
        .map_err(|failure| provider_failure_kind(&failure))?;
    if payload
        .get("errors")
        .and_then(Value::as_array)
        .is_some_and(|errors| !errors.is_empty())
    {
        return Err(ProviderFailureKind::InvalidPayload);
    }
    let page = payload
        .pointer("/data/mods")
        .ok_or(ProviderFailureKind::InvalidPayload)?;
    let nodes = page
        .get("nodes")
        .and_then(Value::as_array)
        .ok_or(ProviderFailureKind::InvalidPayload)?;
    let mut items: Vec<Value> = nodes
        .iter()
        .take(count as usize)
        .filter_map(|node| {
            let mod_id = node
                .get("modId")
                .and_then(|value| value.as_u64().or_else(|| value.as_str()?.parse().ok()))
                .filter(|id| *id > 0)?;
            let picture_url = node
                .get("pictureUrl")
                .and_then(Value::as_str)
                .filter(|url| validate_https_url(Provider::Nexus, url).is_ok());
            let title = node.get("name").and_then(Value::as_str);
            let author = node.get("author").and_then(Value::as_str);
            Some(json!({
                "provider": "nexus",
                "id": mod_id.to_string(),
                "canonicalIdentity": format!("nexus:{domain}:{mod_id}"),
                "title": title.map(str::to_owned).unwrap_or_else(|| crate::localization::text("Mod")),
                "titleSource": title.is_none().then_some("Mod"),
                "summary": node.get("summary").and_then(Value::as_str).unwrap_or_default(),
                "author": author.map(str::to_owned).unwrap_or_else(|| crate::localization::format("{0} contributor", &["Nexus Mods"])),
                "authorSource": author.is_none().then_some("{0} contributor"),
                "authorSourceArgs": if author.is_none() { json!(["Nexus Mods"]) } else { Value::Null },
                "updatedAt": node.get("updatedAt").and_then(Value::as_str).unwrap_or_default(),
                "imageUrl": picture_url,
                "sourceUrl": format!("https://www.nexusmods.com/{domain}/mods/{mod_id}"),
                "contentRating": if node.get("adultContent").and_then(Value::as_bool).unwrap_or(false) { "adult" } else { "general" },
                "downloads": node.get("downloads").and_then(Value::as_u64).unwrap_or(0),
                "endorsements": node.get("endorsements").and_then(Value::as_u64).unwrap_or(0),
                "featured": domain.eq_ignore_ascii_case("deltarune") && mod_id == 23,
                "installMode": "nexus",
                "actionLabel": "Download"
            }))
        })
        .collect();
    items.sort_by_key(|item| {
        !item
            .get("featured")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    });
    let total_count = page.get("totalCount").and_then(Value::as_u64);
    let has_more = total_count
        .map(|total| u64::from(offset).saturating_add(items.len() as u64) < total)
        .unwrap_or(items.len() >= count as usize);
    Ok(json!({
        "provider": "nexus",
        "catalogScope": "page",
        "hasMore": has_more,
        "totalCount": total_count,
        "attribution": crate::localization::text("Metadata and popularity counts provided by Nexus Mods"),
        "attributionSource": "Metadata and popularity counts provided by Nexus Mods",
        "attributionSourceArgs": [],
        "items": items
    }))
}

fn open_provider_url(app: &AppHandle, raw: &str, provider: ShopProvider) -> Result<Value, String> {
    let url = match provider {
        ShopProvider::GameBanana => validate_https_external(raw, &["gamebanana.com"])
            .map(|url| url.to_string())
            .map_err(|_| ()),
        ShopProvider::Nexus => {
            validate_https_external(raw, &["nexusmods.com", "www.nexusmods.com"])
                .map(|url| url.to_string())
                .map_err(|_| ())
        }
        ShopProvider::ModDb => validate_https_external(raw, &["moddb.com", "www.moddb.com"])
            .map(|url| url.to_string())
            .map_err(|_| ()),
    }
    .map_err(|_| error::invalid("modSources:open"))?;
    app.opener()
        .open_url(&url, None::<&str>)
        .map(|_| Value::Null)
        .map_err(|_| error::internal())
}

pub fn dispatch(
    app: &AppHandle,
    state: &AppState,
    channel: &str,
    data: &[Value],
) -> Result<Option<Value>, String> {
    match channel {
        "modSources:getProviders" => {
            let game = current_game(state).unwrap_or(Value::Null);
            Ok(Some(json!([
                {"id":"gamebanana","name":"GameBanana","available":mapped_source(&game, Provider::GameBanana).is_some()},
                {"id":"nexus","name":"Nexus Mods","available":mapped_source(&game, Provider::Nexus).is_some(),"requiresAuthentication":true},
                {"id":"moddb","name":"ModDB (10 recent)","available":mapped_source(&game, Provider::ModDb).is_some()}
            ])))
        }
        "modSources:browse" => browse(state, data).map(Some),
        "modSources:open" => {
            let request = data
                .first()
                .ok_or_else(|| error::invalid("modSources:open"))?;
            let provider = request
                .get("provider")
                .and_then(Value::as_str)
                .and_then(provider)
                .ok_or_else(|| error::invalid("modSources:open"))?;
            let url = request
                .get("url")
                .and_then(Value::as_str)
                .ok_or_else(|| error::invalid("modSources:open"))?;
            open_provider_url(app, url, provider).map(Some)
        }
        "modSources:nexusStatus" => {
            let configured = nexus_oauth::has_tokens(state);
            let available = nexus_oauth::configured_client_id().is_some();
            let pending = nexus_oauth::pending(state);
            let base = json!({
                "ssoAvailable": available,
                "ssoPending": pending,
                "personalKeyFallbackAllowed": false,
                "authMethod": configured.then_some("oauth-pkce"),
                "configured": configured,
                "connected": false
            });
            if !configured {
                return Ok(Some(base));
            }
            match nexus_oauth::access_token(state).and_then(|token| {
                token
                    .ok_or(nexus_oauth::OAuthFailure {
                        code: "NEXUS_AUTH_REQUIRED",
                        message: "Nexus Mods authorization is required.",
                        status: None,
                    })
                    .and_then(|token| nexus_oauth::validate_access_token(state, token))
            }) {
                Ok(user) => Ok(Some(json!({
                    "ssoAvailable": available,
                    "ssoPending": pending,
                    "personalKeyFallbackAllowed": false,
                    "authMethod": "oauth-pkce",
                    "configured": true,
                    "connected": true,
                    "valid": true,
                    "nameFallback": user.name.is_none(),
                    "name": user.name.unwrap_or_else(|| crate::localization::text("Nexus Mods user")),
                    "userId": user.user_id,
                    "premium": user.is_premium.unwrap_or(false),
                    "supporter": user.is_supporter.unwrap_or(false)
                }))),
                Err(failure) => Ok(Some(json!({
                    "ssoAvailable": available,
                    "ssoPending": pending,
                    "personalKeyFallbackAllowed": false,
                    "authMethod": "oauth-pkce",
                    "configured": nexus_oauth::has_tokens(state),
                    "connected": false,
                    "code": failure.code,
                    "error": crate::localization::text(failure.message),
                    "errorSource": failure.message,
                    "status": failure.status
                }))),
            }
        }
        "modSources:startNexusSso" => Ok(Some(nexus_oauth::start(app, state))),
        "modSources:cancelNexusSso" => Ok(Some(json!(nexus_oauth::cancel(state)))),
        "modSources:clearNexusKey" => {
            nexus_oauth::clear_tokens(state).map_err(|_| error::internal())?;
            Ok(Some(Value::Null))
        }
        "logoutGamebanana" | "eraseGamebananaCache" => {
            let store = state
                .credentials
                .as_ref()
                .ok_or_else(|| error::unavailable("credentials"))?;
            store
                .clear(CredentialKind::GameBananaCookies)
                .map_err(|_| error::internal())?;
            Ok(Some(Value::Null))
        }
        "loginGamebanana" | "validateGamebananaToken" => Err(error::unavailable(channel)),
        "getModImage" => {
            let uid = data
                .first()
                .and_then(Value::as_str)
                .filter(|uid| !uid.is_empty() && uid.len() <= 256)
                .ok_or_else(|| error::invalid("getModImage"))?;
            let path = legacy_mod_image(state, uid).or_else(|| state.mod_images.get(uid).cloned());
            Ok(Some(json!({"exists": path.is_some(), "path": path})))
        }
        "modSources:validateUrl" => {
            let request = data
                .first()
                .ok_or_else(|| error::invalid("modSources:validateUrl"))?;
            let provider = request
                .get("provider")
                .and_then(Value::as_str)
                .and_then(provider)
                .and_then(ShopProvider::network_provider)
                .ok_or_else(|| error::invalid("modSources:validateUrl"))?;
            let url = request
                .get("url")
                .and_then(Value::as_str)
                .ok_or_else(|| error::invalid("modSources:validateUrl"))?;
            let safe = validate_https_url(provider, url)
                .map_err(|_| error::invalid("modSources:validateUrl"))?;
            Ok(Some(json!({"url":safe.raw,"host":safe.host})))
        }
        _ => Ok(None),
    }
}

pub(crate) fn browse(state: &AppState, data: &[Value]) -> Result<Value, String> {
    let request = data
        .first()
        .ok_or_else(|| error::invalid("modSources:browse"))?;
    let provider_name = request
        .get("provider")
        .and_then(Value::as_str)
        .ok_or_else(|| error::invalid("modSources:browse"))?;
    let shop_provider =
        provider(provider_name).ok_or_else(|| error::invalid("modSources:browse"))?;
    let query = request
        .get("query")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let provider = shop_provider
        .network_provider()
        .ok_or_else(|| error::invalid("modSources:browse"))?;
    let game =
        requested_game(state, request).ok_or_else(|| error::unavailable("modSources:browse"))?;
    let offline = request
        .get("offline")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if provider == Provider::GameBanana {
        let url = request
            .get("url")
            .and_then(Value::as_str)
            .and_then(|url| gamebanana_catalog_url(&game, url))
            .ok_or_else(|| error::invalid("modSources:browse"))?;
        let key = ProviderCatalogCache::request_key(&["gamebanana", &url]);
        return Ok(browse_with_cache(
            state,
            &key,
            KnownProvider::GameBanana,
            offline,
            || {
                state
                    .network_runtime
                    .block_on(
                        state
                            .network
                            .json::<Value>(RuntimeProvider::GameBanana, &url, None),
                    )
                    .map(|payload| {
                        json!({
                            "provider": "gamebanana",
                            "payload": payload
                        })
                    })
                    .map_err(|failure| provider_failure_kind(&failure))
            },
        ));
    }
    let domain = mapped_source(&game, provider).map(str::to_owned);
    let sort = request
        .get("sort")
        .and_then(Value::as_str)
        .filter(|value| matches!(*value, "latest_added" | "latest_updated" | "trending"))
        .unwrap_or("latest_added")
        .to_owned();
    let offset = request
        .get("offset")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .try_into()
        .map_err(|_| error::invalid("modSources:browse"))?;
    let count = request
        .get("count")
        .and_then(Value::as_u64)
        .unwrap_or(50)
        .try_into()
        .map_err(|_| error::invalid("modSources:browse"))?;
    BrowseRequest::new(provider, domain.clone(), query.clone(), offset, count)
        .map_err(|_| error::invalid("modSources:browse"))?;
    if provider == Provider::Nexus {
        let domain = domain.ok_or_else(|| error::invalid("modSources:browse"))?;
        let key = ProviderCatalogCache::request_key(&[
            "nexus",
            &domain,
            query.as_deref().unwrap_or_default(),
            &sort,
            &offset.to_string(),
            &count.to_string(),
        ]);
        return Ok(browse_with_cache(
            state,
            &key,
            KnownProvider::Nexus,
            offline,
            || nexus_catalog(state, &domain, query.as_deref(), &sort, offset, count, None),
        ));
    }
    let slug = domain.ok_or_else(|| error::invalid("modSources:browse"))?;
    if slug.is_empty()
        || slug.len() > 80
        || !slug.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(error::invalid("modSources:browse"));
    }
    let url = format!("https://rss.moddb.com/games/{slug}/downloads/feed/rss.xml");
    let key =
        ProviderCatalogCache::request_key(&["moddb", &slug, query.as_deref().unwrap_or_default()]);
    Ok(browse_with_cache(
        state,
        &key,
        KnownProvider::ModDb,
        offline,
        || {
            state
                .network_runtime
                .block_on(
                    ModDb {
                        client: &state.network,
                    }
                    .browse(&url),
                )
                .map(|response| moddb_catalog(&slug, response.value, query.as_deref()))
                .map_err(|failure| provider_failure_kind(&failure))
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::{
        cached_result, gamebanana_catalog_url, legacy_mod_image_from_roots, moddb_catalog,
        normalized_provider_error,
    };
    use deltamod_network_runtime::ModEntry;
    use deltamod_provider_platform::{KnownProvider, ProviderFailureKind};

    #[test]
    fn legacy_cached_copy_gains_only_proven_owned_metadata() {
        let old_moddb = serde_json::json!({
            "provider": "moddb", "catalogScope": "recent-rss", "feedLimit": 10,
            "attribution": "ModDB RSS exposes only its 10 most recent downloads",
            "items": [
                {"provider": "moddb", "title": "ModDB contributor", "author": "ModDB contributor", "summary": "Literal description"},
                {"provider": "moddb", "title": "A real title", "author": "A real author"},
                {"provider": "nexus", "title": "Nexus mod", "author": "Nexus Mods contributor"}
            ]
        });
        let migrated = cached_result(old_moddb.clone(), true, true, Some(42));
        assert_eq!(migrated["attribution"], old_moddb["attribution"]);
        assert_eq!(migrated["attributionSourceArgs"], serde_json::json!([10]));
        assert_eq!(migrated["items"][0]["title"], "ModDB contributor");
        assert!(migrated["items"][0]["titleSource"].is_null());
        assert_eq!(migrated["items"][0]["author"], "ModDB contributor");
        assert_eq!(migrated["items"][0]["authorSource"], "{0} contributor");
        assert_eq!(migrated["items"][0]["summary"], "Literal description");
        assert_eq!(migrated["items"][1], old_moddb["items"][1]);
        assert_eq!(migrated["items"][2], old_moddb["items"][2]);
        assert_eq!(migrated["cached"], true);
        assert_eq!(migrated["stale"], true);
        assert_eq!(migrated["cachedAtMs"], 42);

        let old_nexus = serde_json::json!({
            "provider": "nexus", "catalogScope": "page",
            "attribution": "Metadata and popularity counts provided by Nexus Mods",
            "items": [{"provider": "nexus", "title": "Nexus mod", "author": "Nexus Mods contributor"}]
        });
        let migrated = cached_result(old_nexus.clone(), true, false, None);
        assert_eq!(migrated["attributionSource"], old_nexus["attribution"]);
        assert_eq!(migrated["attributionSourceArgs"], serde_json::json!([]));
        assert_eq!(migrated["items"], old_nexus["items"]);

        let mut explicit = old_moddb.clone();
        explicit["attributionSource"] = serde_json::json!("Existing source");
        explicit["attributionSourceArgs"] = serde_json::json!(["Existing argument"]);
        explicit["items"][0]["authorSource"] = serde_json::Value::Null;
        explicit["items"][0]["authorSourceArgs"] = serde_json::json!([]);
        let preserved = cached_result(explicit.clone(), true, false, None);
        assert_eq!(
            preserved["attributionSource"],
            explicit["attributionSource"]
        );
        assert_eq!(
            preserved["attributionSourceArgs"],
            explicit["attributionSourceArgs"]
        );
        assert_eq!(preserved["items"], explicit["items"]);

        let mut unrelated = old_moddb;
        unrelated["attribution"] = serde_json::json!("Provider-supplied attribution");
        let preserved = cached_result(unrelated.clone(), true, false, None);
        assert!(preserved["attributionSource"].is_null());
        assert_eq!(preserved["items"], unrelated["items"]);
    }

    #[test]
    fn owned_provider_errors_keep_typed_recovery_fields_and_translation_sources() {
        for kind in [
            ProviderFailureKind::Offline,
            ProviderFailureKind::AuthenticationRequired,
            ProviderFailureKind::RateLimited,
            ProviderFailureKind::Http,
        ] {
            let result = normalized_provider_error(KnownProvider::Nexus, kind);
            let source = result["messageSource"].as_str().unwrap();
            assert_eq!(result["message"], crate::localization::text(source));
            assert!(result["code"].as_str().is_some_and(|code| !code.is_empty()));
            assert!(result["messageKey"].is_string());
            assert!(result["retryable"].is_boolean());
            assert!(result["recoveryAction"].is_string());
        }
    }

    #[test]
    fn gamebanana_profile_pages_are_allowed_natively() {
        let game = serde_json::json!({ "gamebanana": { "id": 6755 } });
        let allowed = "https://gamebanana.com/apiv11/Mod/662826/ProfilePage";
        assert_eq!(
            gamebanana_catalog_url(&game, allowed).as_deref(),
            Some(allowed)
        );
        for rejected in [
            "https://gamebanana.com/apiv11/Mod/abc/ProfilePage",
            "https://gamebanana.com/apiv11/Member/1/ProfilePage",
            "https://gamebanana.com/apiv11/Mod/662826/ProfilePage?x=1",
            "https://gamebanana.com/apiv11/Mod/662826/Files",
            "https://evil.example/apiv11/Mod/662826/ProfilePage",
        ] {
            assert_eq!(gamebanana_catalog_url(&game, rejected), None, "{rejected}");
        }
    }

    #[test]
    fn legacy_mod_image_skips_malformed_packet_entries() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "deltamod-mod-image-test-{}-{nonce}",
            std::process::id()
        ));
        let broken = root.join("broken");
        let target = root.join("target");
        std::fs::create_dir_all(&broken).unwrap();
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(
            target.join("__deltaID.json"),
            br#"{"uniqueId":"target-uid"}"#,
        )
        .unwrap();
        std::fs::write(target.join("icon.png"), b"\x89PNG\r\n\x1a\n").unwrap();

        let image = legacy_mod_image_from_roots(vec![broken, target], "target-uid");

        std::fs::remove_dir_all(root).unwrap();
        assert!(image
            .as_deref()
            .is_some_and(|value| value.starts_with("data:image/png;base64,")));
    }

    #[test]
    fn moddb_entries_match_the_renderer_catalog_contract() {
        let result = moddb_catalog(
            "undertale",
            vec![ModEntry {
                title: "Mod".into(),
                link: "https://www.moddb.com/mods/example/downloads/release".into(),
                published: Some("Mon, 10 Aug 2026 12:00:00 +0000".into()),
                summary: Some("Custom theme".into()),
                image_url: Some("https://media.moddb.com/example.png".into()),
            }],
            None,
        );
        assert_eq!(result["items"].as_array().map(Vec::len), Some(1));
        assert_eq!(result["items"][0]["provider"], "moddb");
        assert_eq!(result["items"][0]["title"], "Mod");
        assert!(result["items"][0]["titleSource"].is_null());
        assert_eq!(result["items"][0]["summary"], "Custom theme");
        assert_eq!(result["items"][0]["authorSource"], "{0} contributor");
        assert_eq!(
            result["items"][0]["authorSourceArgs"],
            serde_json::json!(["ModDB"])
        );
        assert_eq!(result["attributionSourceArgs"], serde_json::json!([10]));
        assert_eq!(
            result["attributionSource"],
            "ModDB RSS exposes only its {0} most recent downloads"
        );
        assert_eq!(
            result["items"][0]["sourceUrl"],
            "https://www.moddb.com/mods/example/downloads/release"
        );
        assert_eq!(
            result["catalogUrl"],
            "https://www.moddb.com/games/undertale/downloads"
        );
    }

    #[test]
    fn stalled_mod_download_never_blocks_concurrent_mod_shop_browse_and_cancels_cleanly() {
        use crate::{
            channels::import_download::{cancel_mod_download_in_map, register_mod_download},
            state::AppState,
        };
        use deltamod_network_runtime::{
            import_download::{DownloadPolicy, HostAllowlist},
            RuntimeError,
        };
        use std::{
            io::{Read, Write},
            net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener},
            sync::{
                atomic::{AtomicBool, Ordering},
                mpsc, Arc,
            },
            thread,
            time::{Duration, Instant},
        };

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "deltamod-t2-concurrency-test-{}-{nonce}",
            std::process::id()
        ));
        let data_dir = root.join("data");
        let resource_dir = root.join("resources");
        std::fs::create_dir_all(data_dir.join("deltamod_system-0")).unwrap();
        std::fs::create_dir_all(resource_dir.join("games")).unwrap();
        std::fs::create_dir_all(resource_dir.join("themes")).unwrap();
        std::fs::write(
            resource_dir.join("games").join("toby.deltarune.json"),
            serde_json::to_vec(&serde_json::json!({
                "id": "toby.deltarune",
                "name": "DELTARUNE",
                "exeName": "DELTARUNE.exe",
                "gamebanana": { "id": 6755 },
                "sources": {
                    "nexus": { "domain": "deltarune" },
                    "moddb": { "slug": "deltarune" }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            data_dir.join("deltamod_system-0").join("store.json"),
            serde_json::to_vec(&serde_json::json!({
                "gamePid": "toby.deltarune",
                "loadedDeltarune": true
            }))
            .unwrap(),
        )
        .unwrap();

        let listener = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
        let SocketAddr::V4(address) = listener.local_addr().unwrap() else {
            panic!("expected IPv4 loopback address");
        };
        listener.set_nonblocking(true).unwrap();
        let stop_server = Arc::new(AtomicBool::new(false));
        let server_stop = Arc::clone(&stop_server);
        let server = thread::spawn(move || {
            let mut workers = Vec::new();
            while !server_stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut socket, _)) => {
                        let worker_stop = Arc::clone(&server_stop);
                        workers.push(thread::spawn(move || {
                            let _ = socket.set_nonblocking(false);
                            let _ = socket.set_read_timeout(Some(Duration::from_secs(2)));
                            let _ = socket.set_write_timeout(Some(Duration::from_secs(2)));
                            let mut request = Vec::new();
                            let mut buf = [0_u8; 512];
                            while request.len() < 8192
                                && !request.windows(4).any(|w| w == b"\r\n\r\n")
                            {
                                match socket.read(&mut buf) {
                                    Ok(0) => return,
                                    Ok(n) => request.extend_from_slice(&buf[..n]),
                                    Err(err)
                                        if err.kind() == std::io::ErrorKind::Interrupted =>
                                    {
                                        continue;
                                    }
                                    Err(_) => return,
                                }
                            }
                            let first_line = std::str::from_utf8(&request)
                                .ok()
                                .and_then(|text| text.lines().next())
                                .unwrap_or_default();
                            let path = first_line.split_whitespace().nth(1).unwrap_or_default();
                            if path == "/mmdl/662826" {
                                let headers = b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: 65536\r\nConnection: close\r\n\r\n";
                                if socket.write_all(headers).is_err() {
                                    return;
                                }
                                if socket.write_all(&vec![0x5A_u8; 2048]).is_err() {
                                    return;
                                }
                                let _ = socket.flush();
                                while !worker_stop.load(Ordering::Acquire) {
                                    thread::sleep(Duration::from_millis(10));
                                }
                            } else if path == "/apiv11/Mod/662826/ProfilePage" {
                                let body = serde_json::to_vec(&serde_json::json!({
                                    "_idRow": 662826,
                                    "_sName": "Unblocked Profile",
                                    "_aFiles": [{"_idRow": 1, "_sDownloadUrl": "https://gamebanana.com/dl/1"}]
                                }))
                                .unwrap();
                                let headers = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    body.len()
                                );
                                let _ = socket.write_all(headers.as_bytes());
                                let _ = socket.write_all(&body);
                            } else if path == "/games/deltarune/downloads/feed/rss.xml" {
                                let body = br#"<rss><channel><item><title>Live RSS Mod</title><link>https://www.moddb.com/mods/example/downloads/v1</link></item></channel></rss>"#;
                                let headers = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/rss+xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    body.len()
                                );
                                let _ = socket.write_all(headers.as_bytes());
                                let _ = socket.write_all(body);
                            }
                        }));
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            for worker in workers {
                let _ = worker.join();
            }
        });

        let mut state = AppState::initialize(data_dir, resource_dir).unwrap();
        state.network = state
            .network
            .with_loopback_host("gamebanana.com", address)
            .with_loopback_host("files.gamebanana.com", address)
            .with_loopback_host("rss.moddb.com", address);
        let state = Arc::new(state);

        let (chunk_tx, chunk_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let download_state = Arc::clone(&state);
        let download_worker = thread::spawn(move || {
            let (_guard, cancel_rx) =
                register_mod_download(&download_state.mod_download_cancellations, "opstall01")
                    .unwrap();
            let mut notified = false;
            let outcome = download_state.network_runtime.block_on(
                download_state.network.download_allowlisted(
                    "opstall01".into(),
                    "https://files.gamebanana.com/mmdl/662826",
                    HostAllowlist::GAMEBANANA,
                    DownloadPolicy::mods(),
                    &cancel_rx,
                    |progress| {
                        if !notified && progress.completed >= 2048 {
                            notified = true;
                            let _ = chunk_tx.send(progress.completed);
                        }
                    },
                ),
            );
            let _ = done_tx.send(outcome);
        });

        assert_eq!(chunk_rx.recv_timeout(Duration::from_secs(3)).unwrap(), 2048);
        assert!(state
            .mod_download_cancellations
            .lock()
            .unwrap()
            .contains_key("opstall01"));
        assert_eq!(state.network.available_transfer_permits(), 1);

        // 1. Concurrent Mod Shop GameBanana & ModDB browse queries complete promptly while download is stalled.
        let browse_started = Instant::now();
        let gb_response = super::browse(
            &state,
            &[serde_json::json!({
                "provider": "gamebanana",
                "gameId": "toby.deltarune",
                "url": "https://gamebanana.com/apiv11/Mod/662826/ProfilePage"
            })],
        )
        .unwrap();
        assert!(browse_started.elapsed() < Duration::from_secs(1));
        assert_eq!(gb_response["ok"], true);
        assert_eq!(
            gb_response["result"]["payload"]["_sName"],
            "Unblocked Profile"
        );

        let moddb_started = Instant::now();
        let moddb_response = super::browse(
            &state,
            &[serde_json::json!({
                "provider": "moddb",
                "gameId": "toby.deltarune"
            })],
        )
        .unwrap();
        assert!(moddb_started.elapsed() < Duration::from_secs(1));
        assert_eq!(moddb_response["ok"], true);
        assert_eq!(
            moddb_response["result"]["items"][0]["title"],
            "Live RSS Mod"
        );

        // 2. Cancelling the active operation_id aborts download_allowlisted promptly and cleans up all state.
        let cancel_started = Instant::now();
        let cancelled = cancel_mod_download_in_map(
            &state.mod_download_cancellations.lock().unwrap(),
            &[serde_json::json!("opstall01")],
        )
        .unwrap();
        assert_eq!(cancelled, serde_json::json!(true));

        let download_result = done_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("active download must abort promptly upon cancellation");
        assert!(matches!(download_result, Err(RuntimeError::Cancelled)));
        assert!(cancel_started.elapsed() < Duration::from_secs(1));
        download_worker.join().unwrap();

        assert!(state.mod_download_cancellations.lock().unwrap().is_empty());
        assert_eq!(state.network.available_transfer_permits(), 2);
        assert_eq!(
            cancel_mod_download_in_map(
                &state.mod_download_cancellations.lock().unwrap(),
                &[serde_json::json!("opstall01")],
            )
            .unwrap(),
            serde_json::json!(false)
        );
        assert_eq!(
            std::fs::read_dir(state.data_root.root.join("packets"))
                .unwrap()
                .count(),
            0
        );

        stop_server.store(true, Ordering::Release);
        server.join().unwrap();
        drop(state);
        let _ = std::fs::remove_dir_all(root);
    }
}
