use super::*;
use tempfile::tempdir;
fn rt() -> Runtime {
    let d = tempdir().unwrap();
    let base = d.keep();
    Runtime::open(RuntimeConfig::new(
        base.join("data"),
        base.join("mods"),
        base.join("themes"),
        "base",
    ))
    .unwrap()
}
#[test]
fn prefs_are_atomic_and_legacy_shaped() {
    let r = rt();
    assert!(!r.preferences().get("AUDIO").unwrap());
    assert!(r.preferences().set("AUDIO", true).unwrap());
    assert!(r.preferences().get("AUDIO").unwrap());
    assert!(r.preferences().get("audio").is_err())
}
#[test]
fn mod_operations_use_manifests() {
    let r = rt();
    let p = r.inner.config.mods_root.join("folder");
    fs::create_dir_all(&p).unwrap();
    fs::write(
        p.join("manifest.json"),
        r#"{"uid":"mod-a","name":"A","variants":[{"id":"default","label":"Default"}]}"#,
    )
    .unwrap();
    assert_eq!(r.mods().count().unwrap(), 1);
    r.mods().toggle("mod-a", true).unwrap();
    r.mods().set_variant("mod-a", "default").unwrap();
    r.mods().remove("mod-a").unwrap();
    assert_eq!(r.mods().count().unwrap(), 0)
}

#[test]
fn mod_variant_projection_preserves_both_contracts_and_saved_selection() {
    let r = rt();
    let folder = r.inner.config.mods_root.join("folder");
    fs::create_dir(&folder).unwrap();
    fs::write(
        folder.join("manifest.json"),
        r#"{"uid":"mod-a","name":"A","variants":[{"id":"default","label":"Default"},{"id":"alternate","label":"Alternate"}]}"#,
    )
    .unwrap();
    assert_eq!(
        r.mods().list_json().unwrap()[0]["_selectedVariant"],
        Value::Null
    );
    r.mods().set_variant("mod-a", "alternate").unwrap();

    let reopened = Runtime::open(r.inner.config.clone()).unwrap();
    let list = reopened.mods().list_json().unwrap();
    assert_eq!(list[0]["uid"], json!("mod-a"));
    assert_eq!(list[0]["folder"], json!("folder"));
    assert_eq!(list[0]["_selectedVariant"], json!("alternate"));
    assert_eq!(
        list[0]["variants"][1],
        json!({"id":"alternate","label":"Alternate","filename":"alternate","name":"Alternate"})
    );
}
#[test]
fn legacy_removal_requires_marker_and_folder_name() {
    let r = rt();
    let unmarked = r.inner.config.mods_root.join("unmarked");
    fs::create_dir_all(&unmarked).unwrap();
    assert!(!r.mods().remove_legacy_folder("unmarked").unwrap());
    assert!(unmarked.exists());

    let marked = r.inner.config.mods_root.join("marked");
    fs::create_dir_all(&marked).unwrap();
    fs::write(marked.join("__deltaID.json"), b"{}").unwrap();
    assert!(r.mods().remove_legacy_folder("marked").unwrap());
    assert!(!marked.exists());
    assert!(r.mods().remove_legacy_folder("../outside").is_err());
}
#[cfg(unix)]
#[test]
fn broken_optional_state_link_is_not_treated_as_empty() {
    let r = rt();
    let missing = r.inner.config.data_root.join("missing-target.json");
    let linked = r.inner.config.data_root.join("shared.json");
    std::os::unix::fs::symlink(&missing, &linked).unwrap();
    assert!(r.shared().get().is_err());
}

struct ValidArchive;
impl ArchiveAssetValidator for ValidArchive {
    fn validate_archive(&self, _: &Path) -> Result<()> {
        Ok(())
    }
}

#[test]
fn staged_archives_are_copied_verified_and_replace_prior_staging() {
    let r = rt();
    let input = tempdir().unwrap();
    let archive = input.path().join("sample.modarchive");
    fs::write(&archive, b"first").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&archive, fs::Permissions::from_mode(0o4755)).unwrap();
    }
    let staged = r.mods().stage_archive(&archive, &ValidArchive).unwrap();
    assert_eq!(fs::read(&staged).unwrap(), b"first");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&staged).unwrap().permissions().mode() & 0o7000,
            0
        );
    }

    fs::write(&archive, b"second").unwrap();
    let staged = r.mods().stage_archive(&archive, &ValidArchive).unwrap();
    assert_eq!(fs::read(&staged).unwrap(), b"second");
}

#[cfg(unix)]
#[test]
fn staging_rejects_linked_archives() {
    let r = rt();
    let input = tempdir().unwrap();
    let original = input.path().join("original.modarchive");
    let hardlinked = input.path().join("hardlinked.modarchive");
    let symlinked = input.path().join("symlinked.modarchive");
    fs::write(&original, b"archive").unwrap();
    fs::hard_link(&original, &hardlinked).unwrap();
    std::os::unix::fs::symlink(&original, &symlinked).unwrap();

    assert!(r.mods().stage_archive(&hardlinked, &ValidArchive).is_err());
    assert!(r.mods().stage_archive(&symlinked, &ValidArchive).is_err());
    let staging = r.inner.config.data_root.join("staging/mod-import");
    assert!(!staging.join("hardlinked.modarchive").exists());
    assert!(!staging.join("symlinked.modarchive").exists());
}

#[test]
fn symlink_is_rejected() {
    let r = rt();
    let outside = tempdir().unwrap();
    let link = r.inner.config.themes_root.join("x");
    #[cfg(unix)]
    std::os::unix::fs::symlink(outside.path(), &link).unwrap();
    #[cfg(windows)]
    if std::os::windows::fs::symlink_dir(outside.path(), &link).is_err() {
        return;
    }
    assert!(r.themes().list().is_ok());
    assert!(r.themes().get("x").is_err())
}

#[test]
fn theme_publish_never_overwrites_a_collision() {
    let root = tempdir().unwrap();
    let base = root.path();
    let staging = base.join("data/staging/theme-x");
    fs::create_dir_all(&staging).unwrap();
    fs::write(staging.join("theme.json"), b"{}").unwrap();
    let final_dir = base.join("themes/x");
    fs::create_dir_all(&final_dir).unwrap();
    fs::write(final_dir.join("preserved"), b"preserved").unwrap();

    assert!(rename_theme_tree(&staging, &final_dir).is_err());
    assert_eq!(fs::read(final_dir.join("preserved")).unwrap(), b"preserved");
    assert!(staging.join("theme.json").exists());

    let target = base.join("themes/y");
    rename_theme_tree(&staging, &target).unwrap();
    assert!(!staging.exists());
    assert_eq!(fs::read(target.join("theme.json")).unwrap(), b"{}");
}
