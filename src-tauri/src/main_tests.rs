use super::*;

struct TestDataRoot(PathBuf);

impl TestDataRoot {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "deltamod-{label}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for TestDataRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn data_root_override_requires_matching_runner_environment() {
    let default = PathBuf::from("default-data");
    let selected = TestDataRoot::new("selected-data");
    let other = TestDataRoot::new("other-data");

    assert_eq!(
        configured_data_dir(default.clone(), Vec::new(), None).unwrap(),
        default
    );
    assert_eq!(
        configured_data_dir(
            PathBuf::from("unused"),
            vec![
                OsString::from("--data-root"),
                selected.0.clone().into_os_string()
            ],
            Some(selected.0.clone().into_os_string()),
        )
        .unwrap(),
        selected.0.canonicalize().unwrap()
    );
    assert_eq!(
        configured_data_dir(
            PathBuf::from("unused"),
            vec![
                OsString::from("--data-root"),
                selected.0.clone().into_os_string()
            ],
            Some(other.0.clone().into_os_string()),
        ),
        Err("data root override mismatch")
    );
}

#[test]
fn data_root_override_rejects_duplicate_arguments() {
    let selected = TestDataRoot::new("duplicate-data");
    assert_eq!(
        configured_data_dir(
            PathBuf::from("unused"),
            vec![
                OsString::from("--data-root"),
                selected.0.clone().into_os_string(),
                OsString::from(format!("--data-root={}", selected.0.display())),
            ],
            Some(selected.0.clone().into_os_string()),
        ),
        Err("duplicate data root argument")
    );
}

#[test]
fn capability_evidence_is_bound_to_the_exact_non_link_smoke_root() {
    let root = TestDataRoot::new("capability-root");
    let other = TestDataRoot::new("capability-other");
    let candidate = root.0.join(SMOKE_CAPABILITY_FILE);

    assert_eq!(
        validate_smoke_evidence_path(&root.0, &root.0, &candidate, SMOKE_CAPABILITY_FILE,).unwrap(),
        candidate
    );
    assert_eq!(
        validate_smoke_evidence_path(&root.0, &other.0, &candidate, SMOKE_CAPABILITY_FILE,),
        Err("TAURI_INVALID_SMOKE_CAPABILITY_PATH".into())
    );
    assert_eq!(
        validate_smoke_evidence_path(
            &root.0,
            &root.0,
            &root.0.join("evidence.json"),
            SMOKE_CAPABILITY_FILE,
        ),
        Err("TAURI_INVALID_SMOKE_CAPABILITY_PATH".into())
    );
    assert_eq!(
        validate_smoke_evidence_path(
            &root.0,
            &root.0,
            &root.0.join("nested").join("..").join(SMOKE_CAPABILITY_FILE),
            SMOKE_CAPABILITY_FILE,
        ),
        Err("TAURI_INVALID_SMOKE_CAPABILITY_PATH".into())
    );
    assert_eq!(
        validate_smoke_evidence_path(
            &root.0,
            &root.0,
            &root.0.join(SMOKE_PROTOCOL_FILE),
            SMOKE_PROTOCOL_FILE,
        )
        .unwrap(),
        root.0.join(SMOKE_PROTOCOL_FILE)
    );

    fs::write(&candidate, b"occupied").unwrap();
    assert_eq!(
        validate_smoke_evidence_path(&root.0, &root.0, &candidate, SMOKE_CAPABILITY_FILE,),
        Err("TAURI_INVALID_SMOKE_CAPABILITY_PATH".into())
    );
}

#[test]
fn dispatch_allowlist_is_strict() {
    assert_eq!(
        BackendChannel::from_str("version"),
        Ok(BackendChannel::Version)
    );
    assert!(matches!(
        BackendChannel::from_str("startGame"),
        Ok(BackendChannel::Implemented(name)) if name == "startGame"
    ));
    for channel in [
        "validateGamebananaToken",
        "getGamebananaPic",
        "getGamebananaID",
        "getGamebananaUserinfo",
        "leaveCommentGamebanana",
        "gamebanana_getCollections",
        "fireUpdate",
        "start-update",
        "cancel-update",
        "ignore-update",
        "updater-status",
    ] {
        assert!(matches!(
            BackendChannel::from_str(channel),
            Ok(BackendChannel::Implemented(name)) if name == channel
        ));
    }
    for channel in ["isCMode", "cmode-on", "cmode-off", "setAppIcon"] {
        assert!(matches!(
            BackendChannel::from_str(channel),
            Ok(BackendChannel::IsControllerMode)
                | Ok(BackendChannel::ControllerModeOn)
                | Ok(BackendChannel::ControllerModeOff)
                | Ok(BackendChannel::SetAppIcon)
        ));
    }
    assert_eq!(
        BackendChannel::from_str("loginGamebanana"),
        Ok(BackendChannel::LoginGamebanana)
    );
    for channel in [
        "shouldGoIM",
        "getEditionByIndex",
        "executeArgumentCmd",
        "installDeltamodCLI",
        "openFlagDatabase",
    ] {
        assert!(matches!(
            BackendChannel::from_str(channel),
            Ok(BackendChannel::Implemented(name)) if name == channel
        ));
    }
    for channel in [
        "canReportError",
        "sampleError",
        "modalTest",
        "openElectronTracer",
    ] {
        assert!(BackendChannel::from_str(channel).is_err());
    }
    assert!(BackendChannel::from_str("shell:open").is_err());
}
#[test]
fn errors_are_bounded() {
    assert_eq!(
        error::unavailable(&"x".repeat(500)),
        "TAURI_COMMAND_UNAVAILABLE:unknown"
    );
}

#[test]
fn mod_state_changes_do_not_refresh_the_page() {
    use deltamod_mods_themes_runtime::EventIntent;

    assert!(renderer_event(EventIntent::ModStateChanged { uid: "mod".into() }).is_none());
    assert_eq!(
        renderer_event(EventIntent::ModsChanged).map(|event| event.0),
        Some("refresh")
    );
    assert_eq!(
        renderer_event(EventIntent::ThemesChanged).map(|event| event.0),
        Some("themeChange")
    );
}

#[test]
fn windows_custom_protocol_urls_use_internal_asset_schemes() {
    assert_eq!(
        normalize_asset_uri(
            "http://themeprot.localhost/data/base.theme.json",
            "themeprot"
        ),
        Some("theme://data/base.theme.json".to_owned())
    );
    assert_eq!(
        normalize_asset_uri("packet://pack/image/icon.png", "packet"),
        Some("packet://pack/image/icon.png".to_owned())
    );
    let headerless = Request::builder().body(Vec::new()).unwrap();
    assert!(protocol_origin_allowed(&headerless));
    let foreign = Request::builder()
        .header("origin", "https://example.invalid")
        .body(Vec::new())
        .unwrap();
    assert!(!protocol_origin_allowed(&foreign));
}
