use super::*;

pub(super) fn moddb_catalog(slug: &str, entries: Vec<ModEntry>, query: Option<&str>) -> Value {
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

pub(super) fn nexus_catalog(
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
        .lock()
        .map_err(|_| ProviderFailureKind::Internal)?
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

pub(super) fn open_provider_url(
    app: &AppHandle,
    raw: &str,
    provider: ShopProvider,
) -> Result<Value, String> {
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
