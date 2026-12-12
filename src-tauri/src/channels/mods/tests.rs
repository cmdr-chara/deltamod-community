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

#[cfg(unix)]
#[test]
fn legacy_mod_image_ignores_hardlinked_packet_files() {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "deltamod-mod-image-links-{}-{nonce}",
        std::process::id()
    ));
    let target = root.join("target");
    std::fs::create_dir_all(&target).unwrap();
    let shared_identity = root.join("shared-identity.json");
    let shared_icon = root.join("shared-icon.png");
    std::fs::write(&shared_identity, br#"{"uniqueId":"target-uid"}"#).unwrap();
    std::fs::write(&shared_icon, b"\x89PNG\r\n\x1a\n").unwrap();
    std::fs::hard_link(&shared_identity, target.join("__deltaID.json")).unwrap();
    std::fs::write(target.join("icon.png"), b"\x89PNG\r\n\x1a\n").unwrap();
    assert!(legacy_mod_image_from_roots(vec![target.clone()], "target-uid").is_none());

    std::fs::remove_file(target.join("__deltaID.json")).unwrap();
    std::fs::write(
        target.join("__deltaID.json"),
        br#"{"uniqueId":"target-uid"}"#,
    )
    .unwrap();
    std::fs::remove_file(target.join("icon.png")).unwrap();
    std::fs::hard_link(&shared_icon, target.join("icon.png")).unwrap();
    assert!(legacy_mod_image_from_roots(vec![target], "target-uid").is_none());
    std::fs::remove_dir_all(root).unwrap();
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
