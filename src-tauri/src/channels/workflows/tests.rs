use super::*;

#[cfg(unix)]
#[test]
fn game_definition_rejects_hardlinked_packaged_json() {
    let root = std::env::temp_dir().join(format!(
        "deltamod-workflow-game-json-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(root.join("games")).unwrap();
    let shared = root.join("shared.json");
    fs::write(&shared, r#"{"platforms":{}}"#).unwrap();
    let packaged = root.join("games/test.game.json");
    fs::hard_link(&shared, &packaged).unwrap();
    assert!(game_definition(&root, "test.game", "test").is_err());
    fs::remove_file(&packaged).unwrap();
    fs::write(&packaged, r#"{"platforms":{}}"#).unwrap();
    assert!(game_definition(&root, "test.game", "test").is_ok());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn parses_modern_steam_library_paths() {
    let roots = steam_library_roots(
        r#"
        "libraryfolders"
        {
            "0" { "path" "C:\\Program Files (x86)\\Steam" }
            "1" { "path" "E:\\SteamLibrary" }
        }
        "#,
    );
    assert_eq!(
        roots,
        vec![
            PathBuf::from(r"C:\Program Files (x86)\Steam"),
            PathBuf::from(r"E:\SteamLibrary")
        ]
    );
}

#[test]
fn ignores_unrelated_vdf_fields_and_duplicate_paths() {
    let roots = steam_library_roots(
        r#"
        "path" "E:\\SteamLibrary"
        "apps" "391540"
        "path" "E:\\SteamLibrary"
        "#,
    );
    assert!(roots.is_empty());
}

fn steam_game_fixture(app_id: Value) -> Value {
    json!({
        "availableFeatures": [{"feat":"steam", "data":{"folder":"Game", "appid":app_id}}],
        "platforms": {
            "win32": {"executable":"GAME.exe", "dataFiles":["data.win"]},
            "linux": {"executable":"runner", "dataFiles":["data.win"]},
            "darwin": {
                "executable":"Game.app/Contents/MacOS/runner",
                "dataFiles":["Game.app/Contents/Resources/game.ios"],
                "bundle":"Game.app"
            }
        }
    })
}

#[test]
fn legacy_remove_folder_rejects_current_and_parent_components() {
    for folder in [".", ".."] {
        assert!(!valid_legacy_remove_folder(folder));
    }
    for folder in ["mod", "mod-1", ".hidden"] {
        assert!(valid_legacy_remove_folder(folder));
    }
}

#[test]
fn steam_discovery_miss_preserves_identity_for_the_manual_picker() {
    for id in [json!("391540"), json!(391540), json!("000391540")] {
        assert_eq!(steam_app_id_value(&id), Some(391540));
        let source = steam_source_in_folders(&steam_game_fixture(id), Vec::new()).unwrap();
        assert!(source.path.is_none());
        assert_eq!(source.folder, "Game");
        assert_eq!(source.app_id, "391540");
    }
}

#[test]
fn steam_catalogue_rejects_ids_that_cannot_be_launched() {
    for id in [
        json!(""),
        json!("0"),
        json!(0),
        json!(-1),
        json!("+1"),
        json!(4294967296_u64),
        json!(true),
    ] {
        assert!(steam_source_in_folders(&steam_game_fixture(id), Vec::new()).is_none());
    }
    let mut game = steam_game_fixture(json!("391540"));
    game["availableFeatures"][0]["data"]["folder"] = json!("../outside");
    assert!(steam_source_in_folders(&game, Vec::new()).is_none());
}

struct SteamFixture(PathBuf);
impl SteamFixture {
    fn new() -> Self {
        use std::sync::atomic::AtomicU64;
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "deltamod-steam-workflow-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn game(path: &Path) {
        fs::create_dir_all(path.join("Game.app/Contents/MacOS")).unwrap();
        fs::create_dir_all(path.join("Game.app/Contents/Resources")).unwrap();
        for name in [
            "GAME.exe",
            "runner",
            "data.win",
            "Game.app/Contents/MacOS/runner",
            "Game.app/Contents/Resources/game.ios",
        ] {
            fs::write(path.join(name), b"test-only fixture").unwrap();
        }
    }
}
impl Drop for SteamFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn stale_game_folder_does_not_shadow_a_valid_later_library() {
    let fixture = SteamFixture::new();
    let first = fixture.0.join("first/steamapps/common");
    let second = fixture.0.join("second/steamapps/common");
    fs::create_dir_all(first.join("Game")).unwrap();
    SteamFixture::game(&second.join("Game"));
    let expected = fs::canonicalize(second.join("Game")).unwrap();
    let source =
        steam_source_in_folders(&steam_game_fixture(json!("391540")), vec![first, second]).unwrap();
    assert_eq!(source.path, Some(expected));
}

#[test]
fn picker_accepts_a_common_folder_or_the_valid_game_itself() {
    let fixture = SteamFixture::new();
    let common = fixture.0.join("steamapps/common");
    let game = steam_game_fixture(json!("391540"));
    SteamFixture::game(&common.join("Game"));
    let source = steam_source_in_folders(&game, Vec::new()).unwrap();
    let expected = fs::canonicalize(common.join("Game")).unwrap();
    assert_eq!(
        picked_steam_source(&common, &source, &game),
        Some(expected.clone())
    );
    assert_eq!(
        picked_steam_source(&expected, &source, &game),
        Some(expected)
    );
    assert!(picked_steam_source(&fixture.0.join("missing"), &source, &game).is_none());
}

#[test]
fn picker_and_auto_discovery_accept_a_manifest_selected_directory() {
    let fixture = SteamFixture::new();
    let common = fixture.0.join("steamapps/common");
    SteamFixture::game(&common.join("Renamed Game"));
    fs::write(
        common.parent().unwrap().join("appmanifest_391540.acf"),
        r#""AppState" { "appid" "391540" "installdir" "Renamed Game" }"#,
    )
    .unwrap();
    let game = steam_game_fixture(json!("391540"));
    let source = steam_source_in_folders(&game, vec![common.clone()]).unwrap();
    let expected = fs::canonicalize(common.join("Renamed Game")).unwrap();
    assert_eq!(source.path, Some(expected.clone()));
    assert_eq!(picked_steam_source(&common, &source, &game), Some(expected));
}

#[test]
fn direct_picker_does_not_bypass_an_invalid_or_mismatched_manifest() {
    let fixture = SteamFixture::new();
    let common = fixture.0.join("steamapps/common");
    let selected = common.join("Game");
    SteamFixture::game(&selected);
    SteamFixture::game(&common.join("Other"));
    let game = steam_game_fixture(json!("391540"));
    let source = steam_source_in_folders(&game, Vec::new()).unwrap();
    for contents in [
        "invalid",
        r#""AppState" { "appid" "7" "installdir" "Game" }"#,
        r#""AppState" { "appid" "391540" "installdir" "Other" }"#,
    ] {
        fs::write(
            common.parent().unwrap().join("appmanifest_391540.acf"),
            contents,
        )
        .unwrap();
        assert!(picked_steam_source(&selected, &source, &game).is_none());
    }
}
