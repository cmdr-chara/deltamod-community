use super::*;

pub(crate) fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

pub(crate) fn annotate_legacy_catalog_copy(result: &mut Value) {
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

pub(crate) fn cached_result(
    result: Value,
    cached: bool,
    stale: bool,
    stored_at_ms: Option<u64>,
) -> Value {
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

pub(crate) fn normalized_provider_error(
    provider: KnownProvider,
    kind: ProviderFailureKind,
) -> Value {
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

pub(crate) fn provider_failure_kind(error: &RuntimeError) -> ProviderFailureKind {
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

pub(crate) fn browse_with_cache<F>(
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
