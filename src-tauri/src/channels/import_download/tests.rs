use super::*;
use deltamod_tauri_os_adapters::AdapterError;
use std::path::{Path, PathBuf};

struct TestDialogs(Option<usize>);

impl DialogBackend for TestDialogs {
    fn pick(&self, _: &DialogRequest) -> Result<Option<PathBuf>, AdapterError> {
        Ok(None)
    }
}

impl ChoiceBackend for TestDialogs {
    fn choose(&self, _: &str, _: &str, _: &[String]) -> Result<Option<usize>, AdapterError> {
        Ok(self.0)
    }
}

fn raw_package(name_chapter: Option<u8>, readme_chapter: Option<u8>) -> RawPackage {
    RawPackage {
        patches: vec![deltamod_archive_import_runtime::RawPatch {
            path: "kaizo_knight.xdelta".into(),
            chapter_from_name: name_chapter,
        }],
        music: Vec::new(),
        chapter_from_readme: readme_chapter,
    }
}

#[test]
fn raw_package_prompt_offers_the_readme_chapter_first() {
    let source = LegacySourceMetadata::new("662826", "Mod").unwrap();
    let plan = raw_package_plan(
        &TestDialogs(Some(0)),
        &raw_package(None, Some(3)),
        Some(&source),
    )
    .unwrap()
    .unwrap();
    assert_eq!(plan.chapters, [3]);
    assert_eq!(plan.package_id, "gb.662826");
    assert_eq!(plan.name, "Kaizo Knight");
    // Without a hint the list starts at Chapter 1; cancelling cancels the import.
    let plan = raw_package_plan(&TestDialogs(Some(1)), &raw_package(None, None), None)
        .unwrap()
        .unwrap();
    assert_eq!(plan.chapters, [2]);
    assert_eq!(plan.package_id, "local.kaizo_knight");
    assert_eq!(
        raw_package_plan(&TestDialogs(None), &raw_package(None, Some(3)), None).unwrap(),
        None
    );
}

#[test]
fn raw_package_named_patches_skip_the_prompt() {
    // TestDialogs(None) would cancel if asked, so a plan proves no prompt appeared.
    let plan = raw_package_plan(&TestDialogs(None), &raw_package(Some(4), Some(3)), None)
        .unwrap()
        .unwrap();
    assert_eq!(plan.chapters, [4]);
}

#[test]
fn collection_download_urls_are_normalized_and_bounded() {
    assert_eq!(
        normalized_collection_download_url("https://gamebanana.com/dl/456"),
        Some("https://gamebanana.com/mmdl/456".to_owned())
    );
    assert_eq!(
        normalized_collection_download_url("https://files.gamebanana.com/dl/789"),
        Some("https://files.gamebanana.com/mmdl/789".to_owned())
    );
    for url in [
        "http://gamebanana.com/dl/456",
        "https://gamebanana.com/dl/456/extra",
        "https://evil.example/mmdl/456",
        "https://gamebanana.com/mods/123",
    ] {
        assert_eq!(normalized_collection_download_url(url), None, "{url}");
    }
}

#[test]
fn collection_file_candidates_require_the_deltamod_integration() {
    let profile = json!({
        "_aFiles": [
            {
                "_idRow": 99,
                "_sFile": "ignored.zip",
                "_sDownloadUrl": "https://gamebanana.com/dl/999",
                "_aModManagerIntegrations": [{"_idToolRow": 123}]
            },
            {
                "_idRow": 456,
                "_sFile": "restore.zip",
                "_sDownloadUrl": "https://gamebanana.com/dl/456",
                "_aModManagerIntegrations": [{"_idToolRow": 20575}]
            },
            {
                "_idRow": 457,
                "_sFile": "unsafe.zip",
                "_sDownloadUrl": "https://evil.example/dl/457",
                "_aModManagerIntegrations": [{"_idToolRow": 20575}]
            }
        ]
    });
    let candidates = collection_file_candidates(&profile).unwrap();
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].file_id, 456);
    assert_eq!(candidates[0].url, "https://gamebanana.com/mmdl/456");
}

#[test]
fn collection_file_choice_uses_the_native_choice_backend() {
    let candidates = vec![
        CollectionFileCandidate {
            file_id: 456,
            url: "https://gamebanana.com/mmdl/456".to_owned(),
            label: "first.zip".to_owned(),
        },
        CollectionFileCandidate {
            file_id: 457,
            url: "https://gamebanana.com/mmdl/457".to_owned(),
            label: "second.zip".to_owned(),
        },
    ];
    let selected = choose_collection_file(&TestDialogs(Some(1)), &candidates)
        .unwrap()
        .unwrap();
    assert_eq!(selected.file_id, 457);
    assert!(choose_collection_file(&TestDialogs(None), &candidates)
        .unwrap()
        .is_none());
}

#[test]
fn legacy_download_ids_are_bounded() {
    assert!(valid_operation_id("abc123"));
    assert!(valid_operation_id("A"));
    assert!(!valid_operation_id(""));
    assert!(!valid_operation_id("has-dash"));
    assert!(!valid_operation_id(&"a".repeat(33)));
}

#[test]
fn copy_cancellation_ids_pass_through_without_cancelling_downloads() {
    let token = CancellationToken::default();
    let operations = HashMap::from([(Uuid::new_v4().to_string(), token.clone())]);
    for operation in [json!(1), json!("1"), json!(0), json!(u64::MAX)] {
        assert_eq!(cancel_game_download(&operations, &[operation]), Ok(None));
        assert!(!token.is_cancelled());
    }
}

#[test]
fn download_cancellation_targets_only_the_registered_uuid() {
    let id = Uuid::new_v4().to_string();
    let selected = CancellationToken::default();
    let other = CancellationToken::default();
    let operations = HashMap::from([
        (id.clone(), selected.clone()),
        (Uuid::new_v4().to_string(), other.clone()),
    ]);
    assert_eq!(
        cancel_game_download(&operations, &[json!(id)]),
        Ok(Some(json!(true)))
    );
    assert!(selected.is_cancelled());
    assert!(!other.is_cancelled());
    assert_eq!(
        cancel_game_download(&operations, &[json!(Uuid::new_v4().to_string())]),
        Ok(Some(json!(false)))
    );
}

#[test]
fn malformed_cancellation_ids_are_rejected() {
    let operations = HashMap::new();
    assert!(cancel_game_download(&operations, &[]).is_err());
    for operation in [json!(-1), json!(1.5), json!(null), json!([]), json!({})] {
        assert!(cancel_game_download(&operations, &[operation]).is_err());
    }
}

#[test]
fn source_metadata_preserves_legacy_number_and_string_inputs() {
    let source = optional_source_metadata(&[
        json!("https://gamebanana.com/file"),
        json!("op"),
        json!(42),
        json!("Mod"),
    ])
    .unwrap()
    .unwrap();
    assert_eq!(source.gamebanana_id, "42");
    assert_eq!(source.gamebanana_model, "Mod");
}

#[test]
fn protocol_source_identity_is_bound_to_the_exact_mmdl_file_path() {
    assert_eq!(
        protocol_source_file_id("https://gamebanana.com/mmdl/456"),
        Some(456)
    );
    assert_eq!(
        protocol_source_file_id("https://files.gamebanana.com/mmdl/456"),
        Some(456)
    );
    assert!(protocol_source_matches_file_id(
        "https://gamebanana.com/mmdl/456",
        456
    ));
    assert!(!protocol_source_matches_file_id(
        "https://gamebanana.com/mmdl/456",
        457
    ));
}

#[test]
fn protocol_source_identity_rejects_arbitrary_or_ambiguous_urls_before_download() {
    for source in [
        "http://gamebanana.com/mmdl/456",
        "https://gamebanana.com.evil.example/mmdl/456",
        "https://gamebanana.com/dl/456",
        "https://gamebanana.com/mods/123",
        "https://gamebanana.com/mmdl/456/extra",
        "https://gamebanana.com/mmdl/456?download=1",
        "https://gamebanana.com/mmdl/456#download",
        "https://gamebanana.com/mmdl/%34%35%36",
        "https://gamebanana.com:443/mmdl/456",
        "https://gamebanana.com\\evil/mmdl/456",
        "https://gamebanana.com%2fevil/mmdl/456",
    ] {
        assert_eq!(protocol_source_file_id(source), None, "{source}");
    }
    assert_eq!(
        validate_protocol_import_request(123, 457, "https://gamebanana.com/mmdl/456"),
        Err(PROTOCOL_DOWNLOAD_FAILED.into())
    );
    assert_eq!(
        validate_protocol_import_request(0, 456, "https://gamebanana.com/mmdl/456"),
        Err(PROTOCOL_DOWNLOAD_FAILED.into())
    );
}

#[test]
fn protocol_progress_matches_the_electron_shape_and_flooring() {
    assert_eq!(
        protocol_download_progress_payload(
            "4b9ff748-39df-4a4d-9402-d29e8ca8c8b2",
            1,
            Some(3),
            "GameBanana item 12, file 13",
        ),
        json!({
            "operationId": "4b9ff748-39df-4a4d-9402-d29e8ca8c8b2",
            "phase": "download",
            "completed": 1,
            "total": 3,
            "currentItem": "GameBanana item 12, file 13",
            "percentage": 33
        })
    );
}

#[test]
fn protocol_progress_uses_null_percentage_when_total_is_unknown() {
    let payload = protocol_download_progress_payload(
        "4b9ff748-39df-4a4d-9402-d29e8ca8c8b2",
        512,
        None,
        "GameBanana item 12, file 13",
    );
    assert_eq!(payload["total"], json!(0));
    assert_eq!(payload["percentage"], Value::Null);
    assert_eq!(payload.as_object().unwrap().len(), 6);
}

#[test]
fn protocol_progress_does_not_expose_remote_urls() {
    let current_item = protocol_current_item(u32::MAX, u32::MAX);
    assert!(current_item.len() <= 64);
    assert!(current_item
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b' ' | b',')));
    assert!(!current_item.contains("://"));
    assert!(!PROTOCOL_DOWNLOAD_FAILED.contains("://"));
    assert!(!PROTOCOL_IMPORT_FAILED.contains("://"));
}

#[test]
fn protocol_operation_ids_are_unique_uuid_values() {
    let first = protocol_operation_id();
    let second = protocol_operation_id();
    assert_ne!(first, second);
    assert!(Uuid::parse_str(&first).is_ok());
    assert!(Uuid::parse_str(&second).is_ok());
}

#[test]
fn picker_cancellation_has_exact_legacy_false_shape() {
    assert_eq!(
        import_mod(Path::new("unused"), &TestDialogs(None)).unwrap(),
        json!(false)
    );
}

#[test]
fn duplicate_native_choices_map_to_importer_decisions() {
    let existing = |dialogs: &TestDialogs| {
        duplicate_decision(
            dialogs,
            deltamod_archive_import_runtime::ExistingMod {
                package_id: "example.mod",
                destination: Path::new("unused"),
                old_version: Some("1"),
                new_version: Some("2"),
            },
        )
        .unwrap()
    };
    assert_eq!(existing(&TestDialogs(Some(0))), DuplicateDecision::Replace);
    assert_eq!(
        existing(&TestDialogs(Some(1))),
        DuplicateDecision::KeepExisting
    );
    assert_eq!(existing(&TestDialogs(Some(2))), DuplicateDecision::Cancel);
    assert_eq!(existing(&TestDialogs(None)), DuplicateDecision::Cancel);
}
