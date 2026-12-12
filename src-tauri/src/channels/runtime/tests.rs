use super::*;
use std::{fs, io::Write};
use zip::write::SimpleFileOptions;

fn state() -> (AppState, std::path::PathBuf) {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("deltamod-shell-test-{nonce}"));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let resource = root.join("resource");
    fs::create_dir_all(&resource).unwrap();
    (
        AppState::initialize(root.join("data"), resource).unwrap(),
        root,
    )
}

#[test]
fn should_go_install_manager_matches_exact_argument_membership() {
    assert!(should_go_install_manager(["deltamod", "---im"]));
    assert!(should_go_install_manager(["---im", "--developer"]));
    for arguments in [
        &["deltamod"][..],
        &["deltamod", "--im"][..],
        &["deltamod", "---IM"][..],
        &["deltamod", "prefix---im"][..],
        &["deltamod", "---im=true"][..],
    ] {
        assert!(!should_go_install_manager(arguments));
    }
}

#[test]
fn execute_argument_command_is_an_explicit_json_null_noop() {
    let (state, root) = state();
    assert_eq!(
        dispatch(&state, "executeArgumentCmd", &[]).unwrap(),
        Some(Value::Null)
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn get_edition_by_index_returns_the_legacy_game_pid_or_unknown() {
    let (state, root) = state();
    let source = root.join("legacy-game");
    fs::create_dir_all(&source).unwrap();

    let mut known_store = serde_json::Map::new();
    known_store.insert("gamePid".into(), json!("toby.deltarune"));
    state
        .profile_runtime
        .legacy_create_installation(4, &source, "Known".into(), false, known_store)
        .unwrap();
    state
        .profile_runtime
        .legacy_create_installation(5, &source, "Missing".into(), false, serde_json::Map::new())
        .unwrap();

    assert_eq!(
        dispatch(&state, "getEditionByIndex", &[json!(4)]).unwrap(),
        Some(json!("toby.deltarune"))
    );
    assert_eq!(
        dispatch(&state, "getEditionByIndex", &[json!("5")]).unwrap(),
        Some(json!("Unknown"))
    );
    assert_eq!(
        dispatch(
            &state,
            "getEditionByIndex",
            &[json!(MAX_LEGACY_INSTALLATION_INDEX)]
        )
        .unwrap(),
        Some(json!("Unknown"))
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn get_edition_by_index_rejects_invalid_indices_without_leaking_paths() {
    let (state, root) = state();
    let invalid_payloads = [
        Vec::new(),
        vec![Value::Null],
        vec![json!(true)],
        vec![json!(-1)],
        vec![json!(1.5)],
        vec![json!("")],
        vec![json!("-1")],
        vec![json!("../1")],
        vec![json!(MAX_LEGACY_INSTALLATION_INDEX + 1)],
        vec![json!((MAX_LEGACY_INSTALLATION_INDEX + 1).to_string())],
        vec![json!("999999999999999999999999999999999999")],
    ];
    for payload in invalid_payloads {
        assert_eq!(
            dispatch(&state, "getEditionByIndex", &payload),
            Err("TAURI_INVALID_PAYLOAD:getEditionByIndex".into())
        );
    }
    let _ = fs::remove_dir_all(root);
}

#[test]
fn mod_channels_preserve_legacy_shapes() {
    let (state, root) = state();
    assert!(state.credentials.is_none());
    let mod_dir = state.data_root.root.join("mods").join("folder");
    fs::create_dir_all(&mod_dir).unwrap();
    fs::write(
        mod_dir.join("manifest.json"),
        r#"{"uid":"mod-a","name":"A","variants":[]}"#,
    )
    .unwrap();
    assert!(dispatch(&state, "getModList", &[])
        .unwrap()
        .unwrap()
        .get("modList")
        .is_some());
    assert_eq!(
        dispatch(&state, "howManyMods", &[]).unwrap(),
        Some(json!(1))
    );
    assert_eq!(
        dispatch(&state, "getModState", &[json!("mod-a")]).unwrap(),
        Some(json!(false))
    );
    let record = dispatch(&state, "getModListFull", &[]).unwrap().unwrap();
    assert_eq!(record[0]["isIncompatible"], json!(false));
    assert_eq!(record[0]["incompatibilityReason"], json!(""));
    assert_eq!(record[0]["hashDifferentFiles"], json!([]));
    let _ = fs::remove_dir_all(root);
}

fn import_variant_packet(state: &AppState, root: &Path) -> std::path::PathBuf {
    let archive_path = root.join("variants.zip");
    let mut archive = zip::ZipWriter::new(fs::File::create(&archive_path).unwrap());
    let manifest = r#"
[metadata]
name = "Variant fixture"
version = "1.0"
packageID = "example.mod"
game = "toby.deltarune"

[[variants]]
filename = "modding.xml"
name = "Default"

[[variants]]
filename = "variants/alternate.xml"
name = "Alternate"

[[variants]]
filename = " alternate.xml"
name = "Leading whitespace"
"#;
    for (name, contents) in [
        ("meta.toml", manifest),
        (
            "modding.xml",
            r#"<mod><patch type="copy" patch="default.dat" to="choice.dat"/></mod>"#,
        ),
        (
            "variants/alternate.xml",
            r#"<mod><patch type="copy" patch="alternate.dat" to="choice.dat"/></mod>"#,
        ),
        (
            " alternate.xml",
            r#"<mod><patch type="copy" patch="alternate.dat" to="choice.dat"/></mod>"#,
        ),
        ("default.dat", "default"),
        ("alternate.dat", "alternate"),
    ] {
        archive
            .start_file(name, SimpleFileOptions::default())
            .unwrap();
        archive.write_all(contents.as_bytes()).unwrap();
    }
    archive.finish().unwrap();
    deltamod_archive_import_runtime::import_archive_with_source(
        &archive_path,
        &state.data_root.root.join("packets"),
        deltamod_archive_import_runtime::Limits::default(),
        None,
        || false,
        |_| deltamod_archive_import_runtime::DuplicateDecision::Cancel,
    )
    .unwrap()
    .destination
}

#[test]
fn imported_packet_variant_round_trips_through_renderer_channels_and_patching() {
    let (state, root) = state();
    let packet = import_variant_packet(&state, &root);
    let list = dispatch(&state, "getModListFull", &[]).unwrap().unwrap();
    let record = &list[0];
    assert_eq!(record["folder"], json!("example.mod"));
    assert_eq!(record["_selectedVariant"], Value::Null);
    assert_eq!(
        record["variants"][1],
        json!({"filename":"variants/alternate.xml","name":"Alternate"})
    );
    let uid = record["uid"].as_str().unwrap().to_owned();
    assert_eq!(
        dispatch(
            &state,
            "setModVariant",
            &[
                record["variants"][1]["filename"].clone(),
                record["folder"].clone()
            ],
        )
        .unwrap(),
        Some(json!(true))
    );
    assert_eq!(
        fs::read_to_string(packet.join("__variant")).unwrap(),
        "variants/alternate.xml"
    );
    drop(state);

    let reopened = AppState::initialize(root.join("data"), root.join("resource")).unwrap();
    let refreshed = dispatch(&reopened, "getModList", &[]).unwrap().unwrap();
    assert_eq!(
        refreshed["modList"][0]["_selectedVariant"],
        json!("variants/alternate.xml")
    );
    // The selected variant must remain usable independently of the default
    // XML: the patch planner consumes the marker written by this channel.
    fs::write(packet.join("modding.xml"), "<invalid").unwrap();
    fs::create_dir_all(&reopened.patching.game_root).unwrap();
    assert!(reopened.patching.build_plan(&[uid]).is_ok());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn packet_variant_rejections_preserve_the_current_selection() {
    let (state, root) = state();
    let packet = import_variant_packet(&state, &root);
    assert_eq!(
        dispatch(
            &state,
            "setModVariant",
            &[json!("modding.xml"), json!("example.mod")]
        )
        .unwrap(),
        Some(json!(true))
    );
    for variant in [
        "../outside.xml",
        "%2e%2e/outside.xml",
        "variants\\alternate.xml",
        "/outside.xml",
        "C:/outside.xml",
        "variants/alternate.xml:stream",
        "variants//alternate.xml",
        "variants/undeclared.xml",
        "",
    ] {
        assert!(
            dispatch(
                &state,
                "setModVariant",
                &[json!(variant), json!("example.mod")],
            )
            .is_err(),
            "{variant}"
        );
    }
    for folder in [
        "../example.mod",
        "example.mod/..",
        "example.mod/",
        "missing",
    ] {
        assert!(
            dispatch(
                &state,
                "setModVariant",
                &[json!("modding.xml"), json!(folder)],
            )
            .is_err(),
            "{folder}"
        );
    }
    assert_eq!(
        fs::read_to_string(packet.join("__variant")).unwrap(),
        "modding.xml"
    );
    // Packets without explicit variants still support the conventional default.
    fs::write(
        packet.join("meta.toml"),
        "[metadata]\nname='Default only'\npackageID='example.mod'\n",
    )
    .unwrap();
    assert!(dispatch(
        &state,
        "setModVariant",
        &[json!("modding.xml"), json!("example.mod")],
    )
    .is_ok());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn declared_variant_with_leading_whitespace_cannot_change_selection() {
    let (state, root) = state();
    let packet = import_variant_packet(&state, &root);
    assert!(packet.join(" alternate.xml").is_file());
    let list = dispatch(&state, "getModListFull", &[]).unwrap().unwrap();
    assert_eq!(list[0]["variants"].as_array().unwrap().len(), 2);
    dispatch(
        &state,
        "setModVariant",
        &[json!("modding.xml"), json!("example.mod")],
    )
    .unwrap();

    assert!(dispatch(
        &state,
        "setModVariant",
        &[json!(" alternate.xml"), json!("example.mod")],
    )
    .is_err());

    assert_eq!(
        fs::read_to_string(packet.join("__variant")).unwrap(),
        "modding.xml"
    );
    let refreshed = dispatch(&state, "getModListFull", &[]).unwrap().unwrap();
    assert_eq!(refreshed[0]["_selectedVariant"], json!("modding.xml"));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn modern_variant_channel_resolves_folder_to_uid_and_preserves_selection() {
    let (state, root) = state();
    let mod_dir = state.data_root.root.join("mods").join("different-folder");
    fs::create_dir(&mod_dir).unwrap();
    fs::write(
            mod_dir.join("manifest.json"),
            r#"{"uid":"mod-a","name":"A","variants":[{"id":"default","label":"Default"},{"id":"alternate","label":"Alternate"}]}"#,
        )
        .unwrap();
    assert_eq!(
        dispatch(
            &state,
            "setModVariant",
            &[json!("alternate"), json!("different-folder")],
        )
        .unwrap(),
        Some(json!(true))
    );
    assert!(dispatch(
        &state,
        "setModVariant",
        &[json!("undeclared"), json!("different-folder")],
    )
    .is_err());
    drop(state);
    let reopened = AppState::initialize(root.join("data"), root.join("resource")).unwrap();
    let list = dispatch(&reopened, "getModListFull", &[]).unwrap().unwrap();
    assert_eq!(list[0]["uid"], json!("mod-a"));
    assert_eq!(list[0]["_selectedVariant"], json!("alternate"));
    assert_eq!(list[0]["variants"][1]["filename"], json!("alternate"));
    assert_eq!(list[0]["variants"][1]["id"], json!("alternate"));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn imported_packet_metadata_uses_the_legacy_renderer_shape() {
    let (state, root) = state();
    let packet = state.data_root.root.join("packets").join("example.mod");
    fs::create_dir_all(&packet).unwrap();
    fs::write(
        packet.join("meta.toml"),
        r#"
[metadata]
name = "Example"
version = "1.2"
description = "Imported packet"
author = ["Tester"]
game = "toby.deltarune"
packageID = "example.mod"
gamebanana_id = "123"
gamebanana_model = "Mod"
"#,
    )
    .unwrap();
    fs::write(
        packet.join("__deltaID.json"),
        r#"{"uniqueId":"packet-uid","new":true}"#,
    )
    .unwrap();
    fs::write(packet.join("modding.xml"), "<mod/>").unwrap();
    let list = dispatch(&state, "getModList", &[]).unwrap().unwrap();
    let record = &list["modList"][0];
    assert_eq!(record["uid"], json!("packet-uid"));
    assert_eq!(record["folder"], json!("example.mod"));
    assert_eq!(record["description"], json!("Imported packet"));
    assert_eq!(record["author"], json!(["Tester"]));
    assert_eq!(record["gamebanana"]["supports"], json!(true));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn mod_list_hides_packets_for_a_different_active_game() {
    let (state, root) = state();
    let game_source = root.join("undertale-game");
    fs::create_dir_all(&game_source).unwrap();
    let mut store = serde_json::Map::new();
    store.insert("gamePid".into(), json!("toby.undertale"));
    state
        .profile_runtime
        .legacy_create_installation(0, &game_source, "UNDERTALE".into(), false, store)
        .unwrap();

    for (folder, uid, game) in [
        ("undertale.mod", "undertale-mod", "toby.undertale"),
        ("deltarune.mod", "deltarune-mod", "toby.deltarune"),
    ] {
        let packet = state.data_root.root.join("packets").join(folder);
        fs::create_dir_all(&packet).unwrap();
        fs::write(
                packet.join("meta.toml"),
                format!(
                    "[metadata]\nname = '{uid}'\nversion = '1.0'\ngame = '{game}'\npackageID = '{uid}'\n"
                ),
            )
            .unwrap();
        fs::write(
            packet.join("__deltaID.json"),
            format!(r#"{{"uniqueId":"{uid}"}}"#),
        )
        .unwrap();
        fs::write(
            packet.join("modding.xml"),
            r#"<mod><patch type="override" patch="new.bin" to="data.win"/></mod>"#,
        )
        .unwrap();
    }

    let result = dispatch(&state, "getModList", &[]).unwrap().unwrap();
    let records = result["modList"].as_array().unwrap();
    let undertale = records
        .iter()
        .find(|record| record["uid"] == "undertale-mod")
        .unwrap();
    let deltarune = records
        .iter()
        .find(|record| record["uid"] == "deltarune-mod")
        .unwrap();
    assert_eq!(undertale["isIncompatible"], json!(false));
    assert_eq!(deltarune["isIncompatible"], json!(true));
    assert!(deltarune["incompatibilityReason"]
        .as_str()
        .unwrap()
        .contains("toby.undertale"));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn catalogue_reports_patch_blockers_even_with_hash_checks_disabled() {
    let (state, root) = state();
    let packet = import_variant_packet(&state, &root);
    for enabled in [false, true] {
        state
            .preferences
            .lock()
            .unwrap()
            .unique_flags
            .insert("HASHCHECKS".into(), enabled);
        for kind in ["override", "xdelta", "g3mpatch", "csx"] {
            fs::write(
                packet.join("modding.xml"),
                format!(r#"<mod><patch type="{kind}" patch="new.bin" to="data.win"/></mod>"#),
            )
            .unwrap();
            let result = dispatch(&state, "getModList", &[]).unwrap().unwrap();
            let record = &result["modList"][0];
            assert!(record.get("_patchSupportError").is_none());
            let reason = record["incompatibilityReason"].as_str().unwrap_or("");
            match kind {
                "override" => assert_eq!(record["isIncompatible"], json!(false)),
                // UndertaleModCli scripts still have no confined staging path.
                "csx" => {
                    assert_eq!(record["isIncompatible"], json!(true));
                    assert!(reason.contains("CSX script mods are not supported"));
                    assert!(reason.contains("xdelta, G3M, or file-replacement"));
                }
                // G3MTool mods stage when the packaged tool exists; otherwise
                // the reason names the missing tool, never a blanket block.
                _ => {
                    if record["isIncompatible"] == json!(true) {
                        assert!(reason.contains("G3MTool is unavailable"), "{reason}");
                    }
                }
            }
        }
    }
    let _ = fs::remove_dir_all(root);
}

#[test]
fn hash_checks_enrich_each_mod_without_failing_the_list() {
    let (state, root) = state();
    fs::create_dir_all(&state.patching.game_root).unwrap();
    fs::write(state.patching.game_root.join("data.win"), b"data").unwrap();
    state
        .preferences
        .lock()
        .unwrap()
        .unique_flags
        .insert("HASHCHECKS".into(), true);
    for (folder, manifest) in [
            ("good", r#"{"uid":"good","name":"Good","neededFiles":[{"file":"data.win","checksum":"3a6eb0790f39ac87c94f3856b2dd2c5d110e6811602261a9a923d3bb23adc8b7"}]}"#.to_owned()),
            ("bad", r#"{"uid":"bad","name":"Bad","neededFiles":[{"file":"../outside","checksum":"0000000000000000000000000000000000000000000000000000000000000000"}]}"#.to_owned()),
        ] {
            let directory = state.data_root.root.join("mods").join(folder);
            fs::create_dir_all(&directory).unwrap();
            fs::write(directory.join("manifest.json"), manifest).unwrap();
        }
    let result = dispatch(&state, "getModList", &[]).unwrap().unwrap();
    let records = result["modList"].as_array().unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!(
        records
            .iter()
            .find(|record| record["uid"] == "good")
            .unwrap()["isIncompatible"],
        false
    );
    assert_eq!(
        records
            .iter()
            .find(|record| record["uid"] == "bad")
            .unwrap()["isIncompatible"],
        true
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn theme_and_profile_channels_are_real_reads() {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("deltamod-shell-theme-test-{nonce}"));
    let resource = root.join("resource");
    fs::create_dir_all(resource.join("themes").join("data")).unwrap();
    fs::write(
        resource.join("themes").join("data").join("base.theme.json"),
        r#"{"id":"base","name":"Base","description":"Built in"}"#,
    )
    .unwrap();
    let state = AppState::initialize(root.join("data"), resource).unwrap();
    assert_eq!(
        dispatch(&state, "getTheme", &[]).unwrap(),
        Some(json!("base"))
    );
    let themes = dispatch(&state, "getThemes", &[]).unwrap().unwrap();
    assert_eq!(themes[0]["builtIn"], json!(true));
    assert_eq!(themes[0]["description"], json!("Built in"));
    assert_eq!(
        dispatch(&state, "setTheme", &[json!("base")]).unwrap(),
        Some(json!(true))
    );
    let summary = dispatch(&state, "getOfficialProfileSummary", &[])
        .unwrap()
        .unwrap();
    assert_eq!(summary.get("installed"), Some(&json!(false)));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn every_packaged_theme_round_trips_through_tauri_channels() {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("deltamod-shell-catalog-test-{nonce}"));
    let web_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("web");
    let state = AppState::initialize(root.join("data"), web_root).unwrap();
    let themes = dispatch(&state, "getThemes", &[])
        .unwrap()
        .unwrap()
        .as_array()
        .unwrap()
        .clone();
    let expected_count = fs::read_dir(state._assets.builtin_theme.join("data"))
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.ends_with(".theme.json"))
        })
        .count();

    assert_eq!(themes.len(), expected_count);
    assert!(themes.len() >= 14);
    for theme in themes {
        let id = theme["id"].as_str().unwrap();
        assert_eq!(theme["builtIn"], json!(true));
        for field in [
            "name",
            "description",
            "background",
            "mainSong",
            "musicTrack",
            "color",
            "soulColor",
        ] {
            assert!(theme[field].as_str().is_some_and(|value| !value.is_empty()));
        }
        assert!(state
            ._assets
            .builtin_theme
            .join("img")
            .join(theme["background"].as_str().unwrap())
            .is_file());
        let background_uri = format!(
            "theme://asset/img/{}",
            theme["background"].as_str().unwrap()
        );
        let background_plan = state.assets.resolve(&background_uri).unwrap();
        assert!(background_plan.path.is_file());
        assert!(background_plan.content_type.starts_with("image/"));
        assert!(state
            ._assets
            .builtin_theme
            .join("mus")
            .join(theme["mainSong"].as_str().unwrap())
            .is_file());
        let music_uri = format!("theme://asset/mus/{}", theme["mainSong"].as_str().unwrap());
        let music_plan = state.assets.resolve(&music_uri).unwrap();
        assert!(music_plan.path.is_file());
        assert!(music_plan.content_type.starts_with("audio/"));
        if let Some(video) = theme.get("backgroundVideo").and_then(Value::as_str) {
            assert!(state
                ._assets
                .builtin_theme
                .join("video")
                .join(video)
                .is_file());
        }

        assert_eq!(
            dispatch(&state, "setTheme", &[json!(id)]).unwrap(),
            Some(json!(true))
        );
        assert_eq!(dispatch(&state, "getTheme", &[]).unwrap(), Some(json!(id)));
    }
    let _ = fs::remove_dir_all(root);
}

#[test]
fn game_name_does_not_escape_the_packaged_games_root() {
    let (state, root) = state();
    fs::write(root.join("escape.json"), r#"{"name":"escaped"}"#).unwrap();
    assert_eq!(game_name(&state, "../escape"), "../escape");
    let _ = fs::remove_dir_all(root);
}

#[cfg(unix)]
#[test]
fn active_theme_link_is_not_followed() {
    let (state, root) = state();
    let external = root.join("external-theme.json");
    fs::write(&external, r#"{"id":"external"}"#).unwrap();
    std::os::unix::fs::symlink(&external, active_theme_path(&state)).unwrap();
    assert_eq!(active_theme_id(&state), "base");
    let _ = fs::remove_dir_all(root);
}

#[cfg(unix)]
#[test]
fn hardlinked_packaged_theme_is_rejected() {
    let root = std::env::temp_dir().join(format!(
        "deltamod-theme-package-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let data = root.join("data");
    fs::create_dir_all(&data).unwrap();
    let shared = root.join("shared.theme.json");
    fs::write(&shared, r#"{"id":"shared","name":"Shared"}"#).unwrap();
    fs::hard_link(&shared, data.join("shared.theme.json")).unwrap();
    assert!(packaged_themes(&root).is_err());
    let _ = fs::remove_dir_all(root);
}

#[cfg(unix)]
#[test]
fn hardlinked_variant_marker_is_not_read() {
    let root = std::env::temp_dir().join(format!(
        "deltamod-variant-marker-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&root).unwrap();
    let shared = root.join("shared-variant");
    fs::write(&shared, "modding.xml").unwrap();
    fs::hard_link(&shared, root.join("__variant")).unwrap();
    assert_eq!(selected_packet_variant(&root), None);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn custom_theme_round_trips_metadata_assets_and_description() {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("deltamod-shell-custom-theme-{nonce}"));
    let web_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("web");
    let state = AppState::initialize(root.join("data"), web_root).unwrap();
    let theme_root = state.data_root.root.join("themes").join("custom_test");
    fs::create_dir_all(&theme_root).unwrap();
    fs::write(
            theme_root.join("theme.json"),
            r##"{"id":"custom_test","name":"Custom","description":"Custom theme","builtIn":false,"icon":"background.png","music":"music.ogg","color":"#143E80","soulColor":"#003CFF"}"##,
        )
        .unwrap();
    fs::write(theme_root.join("background.png"), b"test image").unwrap();
    fs::write(theme_root.join("music.ogg"), b"test audio").unwrap();
    let fallback_root = state.data_root.root.join("themes").join("custom_empty");
    fs::create_dir_all(&fallback_root).unwrap();
    fs::write(
        fallback_root.join("theme.json"),
        r#"{"id":"custom_empty","name":"Empty description","description":"","builtIn":false}"#,
    )
    .unwrap();

    let themes = dispatch(&state, "getThemes", &[]).unwrap().unwrap();
    let custom = themes
        .as_array()
        .unwrap()
        .iter()
        .find(|theme| theme["id"] == "custom_test")
        .unwrap();
    assert_eq!(custom["background"], "background.png");
    assert_eq!(custom["mainSong"], "music.ogg");
    assert_eq!(custom["color"], "#143E80");
    assert_eq!(custom["soulColor"], "#003CFF");
    assert_eq!(custom["runtimeLayout"], true);
    assert_eq!(custom["description"], "Custom theme");
    assert!(custom["descriptionSource"].is_null());
    assert_eq!(custom["musicTrackSource"], "Custom audio");
    let fallback = themes
        .as_array()
        .unwrap()
        .iter()
        .find(|theme| theme["id"] == "custom_empty")
        .unwrap();
    assert_eq!(fallback["descriptionSource"], "Custom theme");
    assert_eq!(
        fallback["description"],
        crate::localization::text("Custom theme")
    );
    assert!(state
        .assets
        .resolve("theme://asset/custom_test/background.png")
        .is_ok());
    assert_eq!(
        dispatch(&state, "setTheme", &[json!("custom_test")]).unwrap(),
        Some(json!(true))
    );
    assert_eq!(
        dispatch(&state, "getTheme", &[]).unwrap(),
        Some(json!("custom_test"))
    );
    assert_eq!(
        dispatch(
            &state,
            "renameCustomTheme",
            &[json!("custom_test"), json!("Renamed"), json!("Updated")]
        )
        .unwrap(),
        Some(json!(true))
    );
    let stored: Value =
        serde_json::from_slice(&fs::read(theme_root.join("theme.json")).unwrap()).unwrap();
    assert_eq!(stored["name"], "Renamed");
    assert_eq!(stored["description"], "Updated");
    let _ = fs::remove_dir_all(root);
}
