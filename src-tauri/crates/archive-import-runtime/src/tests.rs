use super::*;
use crate::entries::{extract_seven, inventory_tar};
use crate::manifest::json_to_toml;
use sevenz_rust2::Archive as SevenArchive;
use std::io::Write;
use zip::write::SimpleFileOptions;

fn zip_fixture(entries: &[(&str, &[u8])]) -> tempfile::NamedTempFile {
    let file = tempfile::NamedTempFile::new().unwrap();
    let mut zip = zip::ZipWriter::new(file.reopen().unwrap());
    for (name, bytes) in entries {
        zip.start_file(*name, SimpleFileOptions::default()).unwrap();
        zip.write_all(bytes).unwrap();
    }
    zip.finish().unwrap();
    file
}

fn valid_entries() -> Vec<(&'static str, &'static [u8])> {
    vec![
        (
            "mod/meta.toml",
            b"[metadata]\npackageID='example.safe'\ngame='toby.deltarune'\nversion='1'\n",
        ),
        ("mod/modding.xml", b"<mod/>"),
    ]
}

#[test]
fn legacy_json_manifest_is_converted_before_publish() {
    let archive = zip_fixture(&[
            (
                "mod/meta.json",
                br##"{"metadata":{"packageID":"legacy.safe","demoMod":true,"version":"1.2.3","color":"#abc"}}"##,
            ),
            ("mod/modding.xml", b"<mod/>"),
        ]);
    let packets = tempfile::tempdir().unwrap();
    let result = import_archive(
        archive.path(),
        packets.path(),
        Limits::default(),
        || false,
        |_| DuplicateDecision::Cancel,
    )
    .unwrap();
    assert_eq!(result.package_id, "legacy.safe");
    let converted = fs::read_to_string(result.destination.join("meta.toml")).unwrap();
    let converted = toml::from_str::<toml::Value>(&converted).unwrap();
    let metadata = converted.get("metadata").unwrap().as_table().unwrap();
    assert_eq!(
        metadata.get("game").unwrap().as_str(),
        Some("toby.deltarune.demo")
    );
    assert_eq!(metadata.get("version").unwrap().as_str(), Some("1.2.3"));
    assert!(!metadata.contains_key("demoMod"));
    assert!(!metadata.contains_key("color"));
    assert_eq!(
        converted.get("color").and_then(toml::Value::as_str),
        Some("#abc")
    );
    assert!(!result.destination.join("meta.json").exists());
}

#[test]
fn legacy_wrapper_manifest_and_icon_names_are_accepted() {
    let archive = zip_fixture(&[
        (
            "mod/_deltamodInfo.json",
            br#"{"metadata":{"packageID":"wrapped.safe","demoMod":true}}"#,
        ),
        ("mod/_icon.png", b"png"),
        ("mod/modding.xml", b"<mod/>"),
    ]);
    let packets = tempfile::tempdir().unwrap();
    let result = import_archive(
        archive.path(),
        packets.path(),
        Limits::default(),
        || false,
        |_| DuplicateDecision::Cancel,
    )
    .unwrap();
    assert_eq!(result.package_id, "wrapped.safe");
    assert!(result.destination.join("meta.toml").is_file());
    assert!(result.destination.join("icon.png").is_file());
    let converted = fs::read_to_string(result.destination.join("meta.toml")).unwrap();
    assert!(converted.contains("game = \"toby.deltarune.demo\""));
}

#[test]
fn canonical_toml_wins_over_legacy_json() {
    let archive = zip_fixture(&[
        (
            "mod/meta.toml",
            b"[metadata]\npackageID='canonical.safe'\ngame='toby.deltarune'\nversion='9'\n",
        ),
        ("mod/meta.json", b"{not json"),
        ("mod/modding.xml", b"<mod/>"),
    ]);
    let packets = tempfile::tempdir().unwrap();
    let result = import_archive(
        archive.path(),
        packets.path(),
        Limits::default(),
        || false,
        |_| DuplicateDecision::Cancel,
    )
    .unwrap();
    assert_eq!(result.package_id, "canonical.safe");
    let manifest = fs::read_to_string(result.destination.join("meta.toml")).unwrap();
    let manifest = toml::from_str::<toml::Value>(&manifest).unwrap();
    assert_eq!(
        manifest
            .get("metadata")
            .and_then(toml::Value::as_table)
            .and_then(|metadata| metadata.get("packageID"))
            .and_then(toml::Value::as_str),
        Some("canonical.safe")
    );
    assert!(result.destination.join("meta.json").is_file());
}

#[test]
fn legacy_json_stage_keeps_normalized_content_inside_private_root() {
    let archive = zip_fixture(&[
        (
            "mod/meta.json",
            br#"{"metadata":{"packageID":"staged.safe","demoMod":false,"version":"2"}}"#,
        ),
        ("mod/modding.xml", b"<mod/>"),
    ]);
    let parent = tempfile::tempdir().unwrap();
    let staged =
        stage_mod_archive(archive.path(), parent.path(), Limits::default(), || false).unwrap();
    assert_eq!(staged.package_id(), "staged.safe");
    assert_eq!(staged.version(), Some("2"));
    assert!(staged.root().join("meta.toml").is_file());
    assert!(staged
        .root()
        .starts_with(fs::canonicalize(parent.path()).unwrap()));
    assert!(staged.root().join("modding.xml").is_file());
}

#[test]
fn malformed_legacy_manifests_never_publish() {
    let cases: &[(&[u8], &str)] = &[
        (
            br#"{"metadata":{"packageID":"invalid.safe","game":"toby.deltarune"}"#,
            "legacy meta.json is invalid",
        ),
        (
            br#"{"metadata":{"packageID":"../escape","game":"toby.deltarune"}}"#,
            "metadata.packageID is unsafe",
        ),
    ];
    for &(manifest, expected) in cases {
        let archive = zip_fixture(&[("mod/meta.json", manifest), ("mod/modding.xml", b"<mod/>")]);
        let packets = tempfile::tempdir().unwrap();
        let result = import_archive(
            archive.path(),
            packets.path(),
            Limits::default(),
            || false,
            |_| DuplicateDecision::Cancel,
        );
        assert!(matches!(result, Err(ImportError::Manifest(message)) if message == expected));
        assert_eq!(fs::read_dir(packets.path()).unwrap().count(), 0);
    }

    let archive = zip_fixture(&[
        (
            "mod/meta.json",
            br#"{"metadata":{"packageID":"too.large","game":"toby.deltarune"}}"#,
        ),
        ("mod/modding.xml", b"<mod/>"),
    ]);
    let packets = tempfile::tempdir().unwrap();
    let limits = Limits {
        max_manifest_bytes: 8,
        ..Limits::default()
    };
    assert!(matches!(
        import_archive(
            archive.path(),
            packets.path(),
            limits,
            || false,
            |_| DuplicateDecision::Cancel,
        ),
        Err(ImportError::Manifest(
            "legacy meta.json has an invalid size"
        ))
    ));
    assert_eq!(fs::read_dir(packets.path()).unwrap().count(), 0);
}

#[test]
fn legacy_json_number_and_null_conversion_is_explicit() {
    let integer = serde_json::from_str::<serde_json::Value>("9223372036854775807").unwrap();
    assert_eq!(
        json_to_toml(integer).unwrap(),
        toml::Value::Integer(i64::MAX)
    );

    let too_large = serde_json::from_str::<serde_json::Value>("9223372036854775808").unwrap();
    assert!(matches!(
        json_to_toml(too_large),
        Err(ImportError::Manifest("legacy JSON integer is out of range"))
    ));
    assert!(matches!(
        json_to_toml(serde_json::Value::Null),
        Err(ImportError::Manifest("legacy JSON contains null"))
    ));
}

#[test]
fn normalized_manifest_cannot_create_a_case_collision() {
    let archive = zip_fixture(&[
        (
            "mod/meta.json",
            br#"{"metadata":{"packageID":"collision.safe","game":"toby.deltarune"}}"#,
        ),
        ("mod/META.TOML", b"stale canonical name"),
        ("mod/modding.xml", b"<mod/>"),
    ]);
    let packets = tempfile::tempdir().unwrap();
    assert!(import_archive(
        archive.path(),
        packets.path(),
        Limits::default(),
        || false,
        |_| DuplicateDecision::Cancel,
    )
    .is_err());
    assert_eq!(fs::read_dir(packets.path()).unwrap().count(), 0);
}

fn tar_fixture() -> Vec<u8> {
    let mut bytes = Vec::new();
    {
        let mut tar = tar::Builder::new(&mut bytes);
        for (name, contents) in valid_entries() {
            let mut header = tar::Header::new_gnu();
            header.set_size(contents.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            tar.append_data(&mut header, name, contents).unwrap();
        }
        tar.finish().unwrap();
    }
    bytes
}

fn write_fixture(bytes: &[u8]) -> tempfile::NamedTempFile {
    let mut file = tempfile::NamedTempFile::new().unwrap();
    file.write_all(bytes).unwrap();
    file.flush().unwrap();
    file
}

#[test]
fn zip_import_flattens_and_commits() {
    let archive = zip_fixture(&valid_entries());
    let packets = tempfile::tempdir().unwrap();
    let result = import_archive(
        archive.path(),
        packets.path(),
        Limits::default(),
        || false,
        |_| DuplicateDecision::Cancel,
    )
    .unwrap();
    assert_eq!(result.format, ArchiveFormat::Zip);
    assert!(result.destination.join("meta.toml").is_file());
    let identity: serde_json::Value =
        serde_json::from_slice(&fs::read(result.destination.join("__deltaID.json")).unwrap())
            .unwrap();
    assert!(identity["uniqueId"]
        .as_str()
        .is_some_and(|id| !id.is_empty()));
    assert!(!result.destination.join("mod").exists());
}

#[test]
fn deltahub_package_gets_synthesized_meta_toml() {
    let info = br#"{
            "metadata": {
                "name": "Kaizo Roaring Knight",
                "version": "v2.3.3",
                "author": ["EnderCat8"],
                "demoMod": false,
                "packageID": "gb.kaizoknight.ec8",
                "tags": ["challenge"]
            },
            "deltaruneTargetVersion": "1.06"
        }"#;
    let archive = zip_fixture(&[
        ("kaizo/_deltamodInfo.json", info),
        (
            "kaizo/modding.xml",
            b"<patch type=\"xdelta\" patch=\"./k.xdelta\" to=\"./chapter3_windows/data.win\" />",
        ),
    ]);
    let packets = tempfile::tempdir().unwrap();
    let result = import_archive(
        archive.path(),
        packets.path(),
        Limits::default(),
        || false,
        |_| DuplicateDecision::Cancel,
    )
    .unwrap();
    assert_eq!(result.package_id, "gb.kaizoknight.ec8");
    let manifest: toml::Value =
        toml::from_str(&fs::read_to_string(result.destination.join("meta.toml")).unwrap()).unwrap();
    assert_eq!(manifest["deltaruneTargetVersion"].as_str(), Some("1.06"));
    assert_eq!(
        manifest["metadata"]["game"].as_str(),
        Some("toby.deltarune")
    );
    assert_eq!(manifest["metadata"]["version"].as_str(), Some("v2.3.3"));
    assert_eq!(
        manifest["metadata"]["author"].as_array().unwrap()[0].as_str(),
        Some("EnderCat8")
    );
}

#[test]
fn raw_deltahub_archives_import_through_the_resolver() {
    let entries: [(&str, &[u8]); 3] = [
        ("kaizo_knight.xdelta", b"patch"),
        ("custom song (optional)/kaizoknight.ogg", b"ogg"),
        ("README.txt", b"put data.win from chapter3_windows first"),
    ];
    let packets = tempfile::tempdir().unwrap();
    let cancelled = import_archive_with_resolver(
        zip_fixture(&entries).path(),
        packets.path(),
        Limits::default(),
        None,
        || false,
        |_| DuplicateDecision::Cancel,
        |_| None,
    );
    assert!(matches!(cancelled, Err(ImportError::Cancelled)));

    let result = import_archive_with_resolver(
        zip_fixture(&entries).path(),
        packets.path(),
        Limits::default(),
        None,
        || false,
        |_| DuplicateDecision::Cancel,
        |package| {
            assert_eq!(package.suggested_chapter(&package.patches[0]), Some(3));
            Some(RawPlan {
                package_id: "gb.662826".into(),
                name: "Kaizo Knight".into(),
                chapters: vec![3],
            })
        },
    )
    .unwrap();
    assert_eq!(result.package_id, "gb.662826");
    let modding = fs::read_to_string(result.destination.join("modding.xml")).unwrap();
    assert!(modding.contains("chapter3_windows/data.win"));
    assert!(result.destination.join("kaizoknight.ogg").is_file());
}

#[test]
fn rar_archives_get_a_clear_error() {
    let archive = write_fixture(b"Rar!\x1a\x07\x01\x00rest-of-archive");
    assert!(matches!(
        detect_format(archive.path()),
        Err(ImportError::Rar)
    ));
}

#[test]
fn archive_source_descriptor_ignores_path_replacement() {
    let archive = zip_fixture(&valid_entries());
    let source = open_archive_source(archive.path()).unwrap();
    fs::remove_file(archive.path()).unwrap();
    fs::write(archive.path(), b"replacement-not-an-archive").unwrap();

    assert_eq!(detect_format_file(&source).unwrap(), ArchiveFormat::Zip);
    let inventory = inventory(
        &source,
        ArchiveFormat::Zip,
        None,
        source.len,
        Limits::default(),
        &|| false,
    )
    .unwrap();
    assert_eq!(inventory.files, 2);
}

#[cfg(unix)]
#[test]
fn archive_source_rejects_hardlinked_files() {
    let archive = zip_fixture(&valid_entries());
    let directory = tempfile::tempdir().unwrap();
    let linked = directory.path().join("linked.zip");
    fs::hard_link(archive.path(), &linked).unwrap();

    assert!(matches!(
        open_archive_source(&linked),
        Err(ImportError::InvalidSource)
    ));
}

#[test]
fn tar_gz_import_is_end_to_end() {
    let mut compressed = Vec::new();
    {
        let mut encoder =
            flate2::write::GzEncoder::new(&mut compressed, flate2::Compression::default());
        encoder.write_all(&tar_fixture()).unwrap();
        encoder.finish().unwrap();
    }
    let archive = write_fixture(&compressed);
    let packets = tempfile::tempdir().unwrap();
    let result = import_archive(
        archive.path(),
        packets.path(),
        Limits::default(),
        || false,
        |_| DuplicateDecision::Cancel,
    )
    .unwrap();
    assert_eq!(result.format, ArchiveFormat::TarGz);
    assert!(result.destination.join("modding.xml").is_file());
}

#[test]
fn tar_lzma_import_is_end_to_end_and_disk_bounded() {
    let mut compressed = Vec::new();
    lzma_rs::lzma_compress(&mut io::Cursor::new(tar_fixture()), &mut compressed).unwrap();
    let archive = write_fixture(&compressed);
    let packets = tempfile::tempdir().unwrap();
    let result = import_archive(
        archive.path(),
        packets.path(),
        Limits::default(),
        || false,
        |_| DuplicateDecision::Cancel,
    )
    .unwrap();
    assert_eq!(result.format, ArchiveFormat::TarLzma);
    assert!(result.destination.join("meta.toml").is_file());
}

// Harmless self-authored fixtures produced by 7-Zip 23.01, not by the reader
// under test. Recreate from the three contents asserted below with:
// 7z a -t7z -m0=lzma2 -mx=5 -ms=on (or off) -mtm=off -mtc=off -mta=off
//   -mhc=off fixture.7z mod/meta.toml mod/modding.xml mod/payload.txt
// Inline bytes keep the shared-block regression portable without a 7z binary.
const SEVEN_SOLID_FIXTURE: &[u8] = &[
    0x37, 0x7a, 0xbc, 0xaf, 0x27, 0x1c, 0x00, 0x04, 0xda, 0xca, 0x8c, 0x36, 0xa3, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0xae, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x96, 0x97, 0x34, 0x6a,
    0xe0, 0x00, 0xb8, 0x00, 0x9b, 0x5d, 0x00, 0x2d, 0x9b, 0x48, 0xa7, 0x77, 0x64, 0x0c, 0x41, 0x5b,
    0xd5, 0xc7, 0x48, 0xee, 0xe7, 0xb9, 0xea, 0x67, 0xe1, 0xd5, 0x4b, 0x1c, 0x22, 0x02, 0x2c, 0x6c,
    0xe3, 0x2e, 0xc5, 0xb0, 0x3e, 0xac, 0xe6, 0x42, 0xd6, 0x7d, 0x81, 0x62, 0xa4, 0x09, 0x05, 0x5a,
    0x30, 0x00, 0xf6, 0x58, 0xd2, 0x4a, 0xe1, 0x4c, 0x7d, 0xe3, 0x08, 0x6d, 0x2c, 0xe2, 0xf2, 0x5a,
    0x59, 0x9a, 0xa9, 0x65, 0x27, 0x37, 0x4a, 0x4c, 0x27, 0xf4, 0x6f, 0xde, 0x8b, 0x80, 0x22, 0x99,
    0x25, 0xfd, 0x41, 0x89, 0x7e, 0x5f, 0x75, 0x3c, 0xae, 0xf1, 0xfb, 0x77, 0x73, 0x4f, 0x53, 0x5a,
    0x24, 0x31, 0x56, 0x86, 0xc7, 0xe6, 0x71, 0x17, 0xac, 0xe9, 0x34, 0xc1, 0x59, 0x4a, 0x0f, 0xb0,
    0x3f, 0x23, 0x52, 0x05, 0x3f, 0x4e, 0x8e, 0xf2, 0x83, 0x5e, 0x0a, 0x70, 0xdf, 0xf0, 0xe6, 0x24,
    0xea, 0xd1, 0x72, 0xc9, 0x39, 0x9f, 0x89, 0x8b, 0x22, 0x23, 0x39, 0xfd, 0x95, 0xc0, 0x1b, 0xc1,
    0x73, 0x7b, 0x23, 0xb0, 0x4e, 0xe1, 0xdb, 0x57, 0xe7, 0x2b, 0x89, 0xcf, 0x5e, 0x4e, 0xab, 0xcb,
    0x0f, 0x16, 0x00, 0x01, 0x04, 0x06, 0x00, 0x01, 0x09, 0x80, 0xa3, 0x00, 0x07, 0x0b, 0x01, 0x00,
    0x01, 0x21, 0x21, 0x01, 0x00, 0x0c, 0x80, 0xb9, 0x00, 0x08, 0x0d, 0x03, 0x09, 0x47, 0x47, 0x0a,
    0x01, 0xa0, 0x94, 0x24, 0x3c, 0xa4, 0x3d, 0x2b, 0x81, 0xed, 0x2a, 0x9b, 0xbf, 0x00, 0x00, 0x05,
    0x03, 0x19, 0x0d, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x11, 0x5d, 0x00, 0x6d, 0x00, 0x6f, 0x00, 0x64, 0x00, 0x2f, 0x00, 0x6d, 0x00, 0x65, 0x00, 0x74,
    0x00, 0x61, 0x00, 0x2e, 0x00, 0x74, 0x00, 0x6f, 0x00, 0x6d, 0x00, 0x6c, 0x00, 0x00, 0x00, 0x6d,
    0x00, 0x6f, 0x00, 0x64, 0x00, 0x2f, 0x00, 0x6d, 0x00, 0x6f, 0x00, 0x64, 0x00, 0x64, 0x00, 0x69,
    0x00, 0x6e, 0x00, 0x67, 0x00, 0x2e, 0x00, 0x78, 0x00, 0x6d, 0x00, 0x6c, 0x00, 0x00, 0x00, 0x6d,
    0x00, 0x6f, 0x00, 0x64, 0x00, 0x2f, 0x00, 0x70, 0x00, 0x61, 0x00, 0x79, 0x00, 0x6c, 0x00, 0x6f,
    0x00, 0x61, 0x00, 0x64, 0x00, 0x2e, 0x00, 0x74, 0x00, 0x78, 0x00, 0x74, 0x00, 0x00, 0x00, 0x15,
    0x0e, 0x01, 0x00, 0x20, 0x80, 0xa4, 0x81, 0x20, 0x80, 0xa4, 0x81, 0x20, 0x80, 0xa4, 0x81, 0x00,
    0x00,
];

const SEVEN_NONSOLID_FIXTURE: &[u8] = &[
    0x37, 0x7a, 0xbc, 0xaf, 0x27, 0x1c, 0x00, 0x04, 0x55, 0xa7, 0x60, 0x02, 0xc3, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0xae, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x5a, 0xb3, 0xa1, 0x76,
    0x01, 0x00, 0x46, 0x5b, 0x6d, 0x65, 0x74, 0x61, 0x64, 0x61, 0x74, 0x61, 0x5d, 0x0a, 0x70, 0x61,
    0x63, 0x6b, 0x61, 0x67, 0x65, 0x49, 0x44, 0x3d, 0x27, 0x65, 0x78, 0x61, 0x6d, 0x70, 0x6c, 0x65,
    0x2e, 0x73, 0x6f, 0x6c, 0x69, 0x64, 0x27, 0x0a, 0x67, 0x61, 0x6d, 0x65, 0x3d, 0x27, 0x74, 0x6f,
    0x62, 0x79, 0x2e, 0x64, 0x65, 0x6c, 0x74, 0x61, 0x72, 0x75, 0x6e, 0x65, 0x27, 0x0a, 0x76, 0x65,
    0x72, 0x73, 0x69, 0x6f, 0x6e, 0x3d, 0x27, 0x31, 0x27, 0x0a, 0x00, 0xe0, 0x00, 0x46, 0x00, 0x41,
    0x5d, 0x00, 0x1e, 0x1b, 0x49, 0xe6, 0x56, 0xc8, 0x52, 0x7c, 0x15, 0xd2, 0xd5, 0x35, 0x3c, 0xf4,
    0x74, 0x03, 0xdd, 0xa1, 0xc9, 0x59, 0xd4, 0x84, 0xf8, 0xbb, 0x66, 0xad, 0x35, 0xf4, 0xa3, 0x1a,
    0x3e, 0xe5, 0x0c, 0x8e, 0x66, 0x3f, 0xa0, 0x41, 0x70, 0x0d, 0xa8, 0x92, 0x3d, 0xd0, 0x20, 0xe8,
    0x67, 0xce, 0xf7, 0xe2, 0xbe, 0x5e, 0x2c, 0x94, 0xee, 0x7d, 0x6e, 0xf3, 0x37, 0x7d, 0xbc, 0x25,
    0xf2, 0x00, 0x00, 0x00, 0x01, 0x00, 0x2a, 0x44, 0x65, 0x6c, 0x74, 0x61, 0x6d, 0x6f, 0x64, 0x20,
    0x73, 0x6f, 0x6c, 0x69, 0x64, 0x20, 0x61, 0x72, 0x63, 0x68, 0x69, 0x76, 0x65, 0x20, 0x72, 0x65,
    0x67, 0x72, 0x65, 0x73, 0x73, 0x69, 0x6f, 0x6e, 0x20, 0x66, 0x69, 0x78, 0x74, 0x75, 0x72, 0x65,
    0x2e, 0x0a, 0x00, 0x01, 0x04, 0x06, 0x00, 0x03, 0x09, 0x4b, 0x49, 0x2f, 0x00, 0x07, 0x0b, 0x03,
    0x00, 0x01, 0x21, 0x21, 0x01, 0x00, 0x01, 0x21, 0x21, 0x01, 0x00, 0x01, 0x21, 0x21, 0x01, 0x00,
    0x0c, 0x47, 0x47, 0x2b, 0x00, 0x08, 0x0a, 0x01, 0xa0, 0x94, 0x24, 0x3c, 0xa4, 0x3d, 0x2b, 0x81,
    0xed, 0x2a, 0x9b, 0xbf, 0x00, 0x00, 0x05, 0x03, 0x19, 0x06, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x11, 0x5d, 0x00, 0x6d, 0x00, 0x6f, 0x00, 0x64, 0x00, 0x2f, 0x00, 0x6d, 0x00, 0x65, 0x00, 0x74,
    0x00, 0x61, 0x00, 0x2e, 0x00, 0x74, 0x00, 0x6f, 0x00, 0x6d, 0x00, 0x6c, 0x00, 0x00, 0x00, 0x6d,
    0x00, 0x6f, 0x00, 0x64, 0x00, 0x2f, 0x00, 0x6d, 0x00, 0x6f, 0x00, 0x64, 0x00, 0x64, 0x00, 0x69,
    0x00, 0x6e, 0x00, 0x67, 0x00, 0x2e, 0x00, 0x78, 0x00, 0x6d, 0x00, 0x6c, 0x00, 0x00, 0x00, 0x6d,
    0x00, 0x6f, 0x00, 0x64, 0x00, 0x2f, 0x00, 0x70, 0x00, 0x61, 0x00, 0x79, 0x00, 0x6c, 0x00, 0x6f,
    0x00, 0x61, 0x00, 0x64, 0x00, 0x2e, 0x00, 0x74, 0x00, 0x78, 0x00, 0x74, 0x00, 0x00, 0x00, 0x15,
    0x0e, 0x01, 0x00, 0x20, 0x80, 0xa4, 0x81, 0x20, 0x80, 0xa4, 0x81, 0x20, 0x80, 0xa4, 0x81, 0x00,
    0x00,
];

#[test]
fn seven_zip_solid_and_non_solid_external_fixtures_import_exact_contents() {
    for (bytes, solid) in [(SEVEN_SOLID_FIXTURE, true), (SEVEN_NONSOLID_FIXTURE, false)] {
        let archive = write_fixture(bytes);
        let parsed = SevenArchive::open(archive.path()).unwrap();
        assert_eq!(parsed.is_solid, solid);
        assert_eq!(parsed.blocks.len(), if solid { 1 } else { 3 });
        assert_eq!(parsed.files.len(), 3);
        if solid {
            assert_eq!(parsed.stream_map.file_block_index, vec![Some(0); 3]);
            assert!(parsed.files[0].compressed_size > 0);
            assert!(parsed.files[1..]
                .iter()
                .all(|entry| entry.size() > 0 && entry.compressed_size == 0));
        } else {
            assert_eq!(
                parsed.stream_map.file_block_index,
                vec![Some(0), Some(1), Some(2)]
            );
            assert!(parsed.files.iter().all(|entry| entry.compressed_size > 0));
        }
        let packets = tempfile::tempdir().unwrap();
        let result = import_archive(
            archive.path(),
            packets.path(),
            Limits::default(),
            || false,
            |_| DuplicateDecision::Cancel,
        )
        .unwrap();
        assert_eq!(result.package_id, "example.solid");
        assert_eq!(result.format, ArchiveFormat::SevenZip);
        assert_eq!(result.files, 3);
        for (name, expected) in [
            (
                "meta.toml",
                b"[metadata]\npackageID='example.solid'\ngame='toby.deltarune'\nversion='1'\n"
                    .as_slice(),
            ),
            (
                "modding.xml",
                b"<mod><patch type=\"override\" patch=\"payload.txt\" to=\"solid.txt\"/></mod>\n"
                    .as_slice(),
            ),
            (
                "payload.txt",
                b"Deltamod solid archive regression fixture.\n".as_slice(),
            ),
        ] {
            assert_eq!(fs::read(result.destination.join(name)).unwrap(), expected);
        }
    }
}

#[test]
fn seven_zip_import_is_end_to_end() {
    let source = tempfile::tempdir().unwrap();
    let mod_root = source.path().join("mod");
    fs::create_dir(&mod_root).unwrap();
    for (name, contents) in valid_entries() {
        let basename = Path::new(name).file_name().unwrap();
        fs::write(mod_root.join(basename), contents).unwrap();
    }
    let archive = tempfile::NamedTempFile::new().unwrap();
    sevenz_rust2::compress_to_path(source.path(), archive.path()).unwrap();
    let packets = tempfile::tempdir().unwrap();
    let result = import_archive(
        archive.path(),
        packets.path(),
        Limits::default(),
        || false,
        |_| DuplicateDecision::Cancel,
    )
    .unwrap();
    assert_eq!(result.format, ArchiveFormat::SevenZip);
    assert!(result.destination.join("modding.xml").is_file());
}

#[test]
fn seven_zip_solid_and_non_solid_fixtures_keep_resource_and_path_limits() {
    for bytes in [SEVEN_SOLID_FIXTURE, SEVEN_NONSOLID_FIXTURE] {
        for (limits, reason) in [
            (
                Limits {
                    max_archive_bytes: bytes.len() as u64 - 1,
                    ..Limits::default()
                },
                "compressed archive size limit exceeded",
            ),
            (
                Limits {
                    max_entries: 2,
                    ..Limits::default()
                },
                "archive entry count limit exceeded",
            ),
            (
                Limits {
                    max_entry_bytes: 64,
                    ..Limits::default()
                },
                "individual entry size limit exceeded",
            ),
            (
                Limits {
                    max_expanded_bytes: 100,
                    ..Limits::default()
                },
                "expanded archive size limit exceeded",
            ),
        ] {
            let archive = write_fixture(bytes);
            let packets = tempfile::tempdir().unwrap();
            let result = import_archive(
                archive.path(),
                packets.path(),
                limits,
                || false,
                |_| panic!("a rejected archive must not reach publication"),
            );
            assert!(
                matches!(result, Err(ImportError::Limit(value)) if value == reason),
                "{result:?}"
            );
            assert_eq!(fs::read_dir(packets.path()).unwrap().count(), 0);
        }
        let archive = write_fixture(bytes);
        let packets = tempfile::tempdir().unwrap();
        let result = import_archive(
            archive.path(),
            packets.path(),
            Limits {
                max_depth: 1,
                ..Limits::default()
            },
            || false,
            |_| panic!("an unsafe path must not reach publication"),
        );
        assert!(matches!(result, Err(ImportError::UnsafePath(_))));
        assert_eq!(fs::read_dir(packets.path()).unwrap().count(), 0);
    }
}

#[test]
fn seven_zip_shared_block_ratio_cannot_be_hidden_by_other_blocks() {
    use sevenz_rust2::{
        ArchiveEntry, ArchiveWriter, EncoderConfiguration, EncoderMethod, SourceReader,
    };

    let archive = tempfile::NamedTempFile::new().unwrap();
    let mut writer = ArchiveWriter::new(archive.reopen().unwrap()).unwrap();
    let payload = vec![b'x'; 4096];
    writer
        .push_archive_entries(
            vec![
                ArchiveEntry::new_file("mod/first.bin"),
                ArchiveEntry::new_file("mod/second.bin"),
            ],
            vec![
                SourceReader::new(payload.as_slice()),
                SourceReader::new(payload.as_slice()),
            ],
        )
        .unwrap();
    // A separate stored block keeps the overall archive ratio small. It must
    // not dilute the limit on the two files sharing the compressed block.
    writer.set_content_methods(vec![EncoderConfiguration::new(EncoderMethod::COPY)]);
    let padding = vec![b'p'; 32 * 1024];
    for (name, data) in valid_entries() {
        writer
            .push_archive_entry(ArchiveEntry::new_file(name), Some(data))
            .unwrap();
    }
    writer
        .push_archive_entry(
            ArchiveEntry::new_file("mod/padding.bin"),
            Some(padding.as_slice()),
        )
        .unwrap();
    writer.finish().unwrap();
    let parsed = SevenArchive::open(archive.path()).unwrap();
    assert!(parsed.is_solid);
    assert_eq!(
        &parsed.stream_map.file_block_index[..2],
        &[Some(0), Some(0)]
    );
    let packed = parsed.pack_sizes()[0];
    let shared_expanded = parsed.blocks[0].get_unpack_size();
    assert_eq!(shared_expanded, (2 * payload.len()) as u64);
    let limits = Limits {
        max_ratio: (payload.len() as u64).div_ceil(packed),
        ..Limits::default()
    };
    assert!((payload.len() as u64) <= packed * limits.max_ratio);
    assert!(shared_expanded > packed * limits.max_ratio);
    let expanded: u64 = parsed.files.iter().map(|entry| entry.size()).sum();
    assert!(expanded < fs::metadata(archive.path()).unwrap().len() * limits.max_ratio);

    let packets = tempfile::tempdir().unwrap();
    let result = import_archive(
        archive.path(),
        packets.path(),
        limits,
        || false,
        |_| panic!("an over-limit block must not reach publication"),
    );
    assert!(
        matches!(
            result,
            Err(ImportError::Limit(
                "7z block compression ratio limit exceeded"
            ))
        ),
        "{result:?}"
    );
    assert_eq!(fs::read_dir(packets.path()).unwrap().count(), 0);

    let result = import_archive(
        archive.path(),
        packets.path(),
        Limits {
            max_ratio: shared_expanded.div_ceil(packed),
            ..limits
        },
        || false,
        |_| DuplicateDecision::Cancel,
    )
    .unwrap();
    assert_eq!(
        fs::read(result.destination.join("first.bin")).unwrap(),
        payload
    );
    assert_eq!(
        fs::read(result.destination.join("second.bin")).unwrap(),
        payload
    );
    assert_eq!(
        fs::read(result.destination.join("padding.bin")).unwrap(),
        padding
    );
}

#[test]
fn seven_zip_solid_extraction_rejects_corruption_and_declared_size_overrun() {
    let mut corrupt = SEVEN_SOLID_FIXTURE.to_vec();
    corrupt[48] ^= 0xff;
    let archive = write_fixture(&corrupt);
    let packets = tempfile::tempdir().unwrap();
    let result = import_archive(
        archive.path(),
        packets.path(),
        Limits::default(),
        || false,
        |_| panic!("a corrupt archive must not reach publication"),
    );
    assert!(matches!(result, Err(ImportError::Format(_))));
    assert_eq!(fs::read_dir(packets.path()).unwrap().count(), 0);

    let archive = write_fixture(SEVEN_SOLID_FIXTURE);
    let source = open_archive_source(archive.path()).unwrap();
    let mut plan = inventory(
        &source,
        ArchiveFormat::SevenZip,
        None,
        SEVEN_SOLID_FIXTURE.len() as u64,
        Limits::default(),
        &|| false,
    )
    .unwrap();
    plan.entries[0].size -= 1;
    let staging = tempfile::tempdir().unwrap();
    let result = extract_seven(&source, &plan, staging.path(), Limits::default(), &|| false);
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("entry exceeded its declared size"));
}

#[test]
fn traversal_ads_reserved_and_case_collisions_are_rejected() {
    for entries in [
        vec![("../escape", b"x".as_slice())],
        vec![("safe/file:stream", b"x".as_slice())],
        vec![("safe/CON.txt", b"x".as_slice())],
        vec![
            ("safe/A.txt", b"x".as_slice()),
            ("safe/a.TXT", b"y".as_slice()),
        ],
        vec![("safe/child", b"x".as_slice()), ("safe", b"y".as_slice())],
    ] {
        let archive = zip_fixture(&entries);
        let packets = tempfile::tempdir().unwrap();
        assert!(import_archive(
            archive.path(),
            packets.path(),
            Limits::default(),
            || false,
            |_| DuplicateDecision::Cancel,
        )
        .is_err());
        assert_eq!(fs::read_dir(packets.path()).unwrap().count(), 0);
    }
}

#[test]
fn zip_symlinks_are_rejected_during_preflight() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let mut zip = zip::ZipWriter::new(file.reopen().unwrap());
    zip.add_symlink("link", "../target", SimpleFileOptions::default())
        .unwrap();
    zip.finish().unwrap();
    let packets = tempfile::tempdir().unwrap();
    assert!(matches!(
        import_archive(
            file.path(),
            packets.path(),
            Limits::default(),
            || false,
            |_| DuplicateDecision::Cancel
        ),
        Err(ImportError::EntryType(_))
    ));
}

#[test]
fn cancellation_cleans_private_staging() {
    let archive = zip_fixture(&valid_entries());
    let packets = tempfile::tempdir().unwrap();
    let calls = std::cell::Cell::new(0);
    let result = import_archive(
        archive.path(),
        packets.path(),
        Limits::default(),
        || {
            calls.set(calls.get() + 1);
            calls.get() > 3
        },
        |_| DuplicateDecision::Cancel,
    );
    assert!(matches!(result, Err(ImportError::Cancelled)));
    assert_eq!(fs::read_dir(packets.path()).unwrap().count(), 0);
}

#[test]
fn existing_destination_requires_explicit_boundary_decision() {
    let first = zip_fixture(&valid_entries());
    let packets = tempfile::tempdir().unwrap();
    import_archive(
        first.path(),
        packets.path(),
        Limits::default(),
        || false,
        |_| DuplicateDecision::Cancel,
    )
    .unwrap();
    let second = zip_fixture(&valid_entries());
    let kept = import_archive(
        second.path(),
        packets.path(),
        Limits::default(),
        || false,
        |_| DuplicateDecision::KeepExisting,
    );
    assert!(matches!(kept, Err(ImportError::KeptExisting)));
    assert!(packets.path().join("example.safe/meta.toml").is_file());
}

#[test]
fn replacing_a_mod_preserves_its_identity() {
    let packets = tempfile::tempdir().unwrap();
    let first = zip_fixture(&valid_entries());
    let first = import_archive(
        first.path(),
        packets.path(),
        Limits::default(),
        || false,
        |_| DuplicateDecision::Cancel,
    )
    .unwrap();
    let original = fs::read(first.destination.join("__deltaID.json")).unwrap();
    let second = zip_fixture(&valid_entries());
    let second = import_archive(
        second.path(),
        packets.path(),
        Limits::default(),
        || false,
        |_| DuplicateDecision::Replace,
    )
    .unwrap();
    assert_eq!(
        fs::read(second.destination.join("__deltaID.json")).unwrap(),
        original
    );
    assert!(fs::read_dir(packets.path()).unwrap().all(|entry| {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        !name.starts_with(".mod-replace-") && !name.starts_with(".mod-backup-")
    }));
}

#[cfg(unix)]
#[test]
fn replacing_a_mod_rejects_hardlinked_existing_identity() {
    let packets = tempfile::tempdir().unwrap();
    let first = zip_fixture(&valid_entries());
    let first = import_archive(
        first.path(),
        packets.path(),
        Limits::default(),
        || false,
        |_| DuplicateDecision::Cancel,
    )
    .unwrap();
    let identity_path = first.destination.join("__deltaID.json");
    let shared = packets.path().join("shared-identity.json");
    fs::rename(&identity_path, &shared).unwrap();
    fs::hard_link(&shared, &identity_path).unwrap();
    let before = fs::read(first.destination.join("meta.toml")).unwrap();

    let second = zip_fixture(&valid_entries());
    let result = import_archive(
        second.path(),
        packets.path(),
        Limits::default(),
        || false,
        |_| DuplicateDecision::Replace,
    );

    assert!(matches!(result, Err(ImportError::Manifest(_))));
    assert_eq!(
        fs::read(first.destination.join("meta.toml")).unwrap(),
        before
    );
}

#[test]
fn extracted_tree_rename_never_overwrites_a_collision() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("staged");
    let destination = root.path().join("destination");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("value"), b"replacement").unwrap();
    fs::write(&destination, b"preserved").unwrap();

    assert!(rename_extracted_tree(root.path(), &source, &destination).is_err());
    assert_eq!(fs::read(&destination).unwrap(), b"preserved");
    assert_eq!(fs::read(source.join("value")).unwrap(), b"replacement");
}

#[test]
fn nonreplacement_commit_never_overwrites_a_collision() {
    let root = tempfile::tempdir().unwrap();
    let destination = root.path().join("installed");
    let source = root.path().join(".mod-commit-fresh");
    fs::create_dir(&destination).unwrap();
    fs::create_dir(&source).unwrap();
    fs::write(destination.join("value"), b"preserved").unwrap();
    fs::write(source.join("value"), b"replacement").unwrap();

    assert!(commit_with_cleanup(source, &destination, false, |_| Ok(())).is_err());
    assert_eq!(fs::read(destination.join("value")).unwrap(), b"preserved");
    assert!(root.path().join(".mod-commit-fresh/value").exists());
}

#[test]
fn cleanup_failure_after_replace_does_not_report_commit_failure() {
    let root = tempfile::tempdir().unwrap();
    let destination = root.path().join("installed");
    let source = root.path().join(".mod-commit-replacement");
    fs::create_dir(&destination).unwrap();
    fs::create_dir(&source).unwrap();
    fs::write(destination.join("value"), b"old").unwrap();
    fs::write(source.join("value"), b"new").unwrap();

    commit_with_cleanup(source, &destination, true, |_| {
        Err(io::Error::other("injected cleanup failure"))
    })
    .unwrap();

    assert_eq!(fs::read(destination.join("value")).unwrap(), b"new");
    let journal = fs::read_dir(root.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(".mod-replace-"))
        })
        .expect("cleanup failure must retain the replacement journal");
    assert_eq!(recover_interrupted_mod_commits(root.path()).unwrap(), 1);
    assert!(!journal.exists());
    assert!(fs::read_dir(root.path()).unwrap().all(|entry| !entry
        .unwrap()
        .file_name()
        .to_string_lossy()
        .starts_with(".mod-backup-")));
}

fn commit_journal_fixture(
    root: &Path,
    destination: &str,
    backup: &str,
    source: &str,
) -> std::path::PathBuf {
    let journal = root.join(".mod-replace-test.json");
    fs::write(
        &journal,
        serde_json::to_vec(&serde_json::json!({
            "schemaVersion": 1,
            "destination": destination,
            "backup": backup,
            "source": source,
        }))
        .unwrap(),
    )
    .unwrap();
    journal
}

#[test]
fn recovery_restores_original_when_replacement_was_not_published() {
    let root = tempfile::tempdir().unwrap();
    let destination = root.path().join("example.safe");
    let backup = root.path().join(".mod-backup-test");
    let source = root.path().join(".mod-commit-test");
    fs::create_dir(&backup).unwrap();
    fs::create_dir(&source).unwrap();
    fs::write(backup.join("value"), b"old").unwrap();
    fs::write(source.join("value"), b"new").unwrap();
    let journal = commit_journal_fixture(
        root.path(),
        "example.safe",
        ".mod-backup-test",
        ".mod-commit-test",
    );

    assert_eq!(recover_interrupted_mod_commits(root.path()).unwrap(), 1);
    assert_eq!(fs::read(destination.join("value")).unwrap(), b"old");
    assert!(!backup.exists());
    assert!(!source.exists());
    assert!(!journal.exists());
}

#[test]
fn recovery_retains_replacement_when_publication_completed() {
    let root = tempfile::tempdir().unwrap();
    let destination = root.path().join("example.safe");
    let backup = root.path().join(".mod-backup-test");
    fs::create_dir(&destination).unwrap();
    fs::create_dir(&backup).unwrap();
    fs::write(destination.join("value"), b"new").unwrap();
    fs::write(backup.join("value"), b"old").unwrap();
    let journal = commit_journal_fixture(
        root.path(),
        "example.safe",
        ".mod-backup-test",
        ".mod-commit-test",
    );

    assert_eq!(recover_interrupted_mod_commits(root.path()).unwrap(), 1);
    assert_eq!(fs::read(destination.join("value")).unwrap(), b"new");
    assert!(!backup.exists());
    assert!(!journal.exists());
}

#[test]
fn recovery_never_unlinks_a_hardlinked_journal() {
    let root = tempfile::tempdir().unwrap();
    let destination = root.path().join("example.safe");
    let backup = root.path().join(".mod-backup-test");
    fs::create_dir(&destination).unwrap();
    fs::create_dir(&backup).unwrap();
    fs::write(destination.join("value"), b"new").unwrap();
    fs::write(backup.join("value"), b"old").unwrap();
    let journal = commit_journal_fixture(
        root.path(),
        "example.safe",
        ".mod-backup-test",
        ".mod-commit-test",
    );
    let victim = root.path().join("victim.json");
    fs::hard_link(&journal, &victim).unwrap();

    assert_eq!(recover_interrupted_mod_commits(root.path()).unwrap(), 0);
    assert!(journal.exists());
    assert!(victim.exists());
    assert!(backup.exists());
    assert_eq!(fs::read(destination.join("value")).unwrap(), b"new");
}

#[test]
fn recovery_preserves_backup_when_destination_conflicts_with_unpublished_source() {
    let root = tempfile::tempdir().unwrap();
    let destination = root.path().join("example.safe");
    let backup = root.path().join(".mod-backup-test");
    let source = root.path().join(".mod-commit-test");
    fs::create_dir(&destination).unwrap();
    fs::create_dir(&backup).unwrap();
    fs::create_dir(&source).unwrap();
    fs::write(destination.join("value"), b"foreign").unwrap();
    fs::write(backup.join("value"), b"old").unwrap();
    fs::write(source.join("value"), b"new").unwrap();
    let journal = commit_journal_fixture(
        root.path(),
        "example.safe",
        ".mod-backup-test",
        ".mod-commit-test",
    );

    assert_eq!(recover_interrupted_mod_commits(root.path()).unwrap(), 0);
    assert_eq!(fs::read(destination.join("value")).unwrap(), b"foreign");
    assert_eq!(fs::read(backup.join("value")).unwrap(), b"old");
    assert_eq!(fs::read(source.join("value")).unwrap(), b"new");
    assert!(journal.exists());
}

#[test]
fn recovery_discards_staging_when_original_was_never_moved() {
    let root = tempfile::tempdir().unwrap();
    let destination = root.path().join("example.safe");
    let source = root.path().join(".mod-commit-test");
    fs::create_dir(&destination).unwrap();
    fs::create_dir(&source).unwrap();
    fs::write(destination.join("value"), b"old").unwrap();
    fs::write(source.join("value"), b"new").unwrap();
    let journal = commit_journal_fixture(
        root.path(),
        "example.safe",
        ".mod-backup-test",
        ".mod-commit-test",
    );

    assert_eq!(recover_interrupted_mod_commits(root.path()).unwrap(), 1);
    assert_eq!(fs::read(destination.join("value")).unwrap(), b"old");
    assert!(!source.exists());
    assert!(!journal.exists());
}

#[test]
fn recovery_leaves_inconsistent_or_invalid_journals_untouched() {
    let root = tempfile::tempdir().unwrap();
    let journal = commit_journal_fixture(
        root.path(),
        "example.safe",
        ".mod-backup-test",
        ".mod-commit-test",
    );
    assert_eq!(recover_interrupted_mod_commits(root.path()).unwrap(), 0);
    assert!(journal.exists());

    fs::write(
        &journal,
        serde_json::to_vec(&serde_json::json!({
            "schemaVersion": 1,
            "destination": "../outside",
            "backup": ".mod-backup-test",
            "source": ".mod-commit-test",
        }))
        .unwrap(),
    )
    .unwrap();
    assert_eq!(recover_interrupted_mod_commits(root.path()).unwrap(), 0);
    assert!(journal.exists());
}

#[test]
fn downloaded_import_commits_validated_legacy_source_metadata() {
    let archive = zip_fixture(&valid_entries());
    let packets = tempfile::tempdir().unwrap();
    let source = LegacySourceMetadata::new("1234", "Mod").unwrap();
    let result = import_archive_with_source(
        archive.path(),
        packets.path(),
        Limits::default(),
        Some(&source),
        || false,
        |_| DuplicateDecision::Cancel,
    )
    .unwrap();
    let manifest = fs::read_to_string(result.destination.join("meta.toml")).unwrap();
    assert!(manifest.contains("gamebanana_id = \"1234\""));
    assert!(manifest.contains("gamebanana_model = \"Mod\""));
}

#[test]
fn invalid_legacy_source_metadata_is_rejected_before_import() {
    assert!(LegacySourceMetadata::new("1234", "../Mod").is_err());
    assert!(LegacySourceMetadata::new("", "Mod").is_err());
}

#[test]
fn optional_disclosure_metadata_survives_import_without_affecting_acceptance() {
    let original = valid_entries();
    let manifest = original
        .iter()
        .find(|(name, _)| name.ends_with("meta.toml"))
        .unwrap()
        .1;
    let disclosure = format!(
            "{}\n[metadata.ai_disclosure]\nprovided = true\nstatement = \"Author-supplied optional disclosure: 雪 / العربية\"\n",
            std::str::from_utf8(manifest).unwrap()
        );
    let entries: Vec<(&str, &[u8])> = original
        .iter()
        .map(|(name, bytes)| {
            (
                *name,
                if name.ends_with("meta.toml") {
                    disclosure.as_bytes()
                } else {
                    *bytes
                },
            )
        })
        .collect();
    let archive = zip_fixture(&entries);
    let packets = tempfile::tempdir().unwrap();
    let source = LegacySourceMetadata::new("1234", "Mod").unwrap();
    let imported = import_archive_with_source(
        archive.path(),
        packets.path(),
        Limits::default(),
        Some(&source),
        || false,
        |_| DuplicateDecision::Cancel,
    )
    .unwrap();
    let result: toml::Value =
        toml::from_str(&fs::read_to_string(imported.destination.join("meta.toml")).unwrap())
            .unwrap();
    assert_eq!(
        result["metadata"]["ai_disclosure"]["provided"].as_bool(),
        Some(true)
    );
    assert_eq!(
        result["metadata"]["ai_disclosure"]["statement"].as_str(),
        Some("Author-supplied optional disclosure: 雪 / العربية")
    );
    assert_eq!(result["metadata"]["gamebanana_id"].as_str(), Some("1234"));
}

#[test]
fn game_archive_unwraps_validates_and_commits_atomically() {
    let archive = zip_fixture(&[(
        "game/DELTARUNE.exe",
        b"verified executable bytes".as_slice(),
    )]);
    let parent = tempfile::tempdir().unwrap();
    let destination = parent.path().join("installed");
    let result = import_game_archive(
        archive.path(),
        &destination,
        "DELTARUNE.exe",
        Limits::default(),
        || false,
    )
    .unwrap();
    assert_eq!(result.root, destination);
    assert!(result.root.join("DELTARUNE.exe").is_file());
    assert!(!result.root.join("game").exists());
}

#[test]
fn game_archive_missing_executable_never_publishes_destination() {
    let archive = zip_fixture(&[("game/readme.txt", b"not a game".as_slice())]);
    let parent = tempfile::tempdir().unwrap();
    let destination = parent.path().join("installed");
    assert!(import_game_archive(
        archive.path(),
        &destination,
        "DELTARUNE.exe",
        Limits::default(),
        || false,
    )
    .is_err());
    assert!(!destination.exists());
    assert_eq!(fs::read_dir(parent.path()).unwrap().count(), 0);
}

#[test]
fn bounded_extract_unwraps_content_without_requiring_an_executable() {
    let archive = zip_fixture(&[
        ("game/chapter1_windows/data.win", b"FORM ch1".as_slice()),
        ("game/data.win", b"FORM root".as_slice()),
    ]);
    let parent = tempfile::tempdir().unwrap();
    let destination = parent.path().join("extracted");
    let result = extract_archive_bounded(
        archive.path(),
        &destination,
        Limits::default(),
        |_| false,
        || false,
    )
    .unwrap();
    assert_eq!(result.root, destination);
    assert!(result.root.join("data.win").is_file());
    assert!(result.root.join("chapter1_windows/data.win").is_file());
    assert!(!result.root.join("game").exists());
    assert_eq!(fs::read_dir(parent.path()).unwrap().count(), 1);
}

#[test]
fn bounded_extract_preserves_a_meaningful_single_top_level_directory() {
    // Unwrapping `chapter3_windows` would publish its data.win as the root
    // file and lose the chapter identity the directory name carries.
    let archive = zip_fixture(&[("chapter3_windows/data.win", b"FORM ch3".as_slice())]);
    let parent = tempfile::tempdir().unwrap();
    let destination = parent.path().join("extracted");
    let result = extract_archive_bounded(
        archive.path(),
        &destination,
        Limits::default(),
        |name| name.starts_with("chapter"),
        || false,
    )
    .unwrap();
    assert!(result.root.join("chapter3_windows/data.win").is_file());
    assert!(!result.root.join("data.win").exists());
}

#[test]
fn tar_links_are_rejected_during_preflight() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let mut builder = tar::Builder::new(file.reopen().unwrap());
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Symlink);
    header.set_size(0);
    header.set_cksum();
    builder
        .append_data(&mut header, "link", io::empty())
        .unwrap();
    builder.finish().unwrap();
    // Raw tar is deliberately not a supported channel format; exercise the tar inventory directly.
    assert!(
        inventory_tar(File::open(file.path()).unwrap(), Limits::default(), &|| {
            false
        })
        .is_err()
    );
}
#[test]
fn finder_sidecars_do_not_hide_a_wrapped_mod_manifest() {
    for sidecar in ["__MACOSX/._Mod", ".DS_Store", "._Mod"] {
        let archive = zip_fixture(&[
            (
                "Mod/meta.toml",
                b"[metadata]\npackageID='test.finder'\ngame='toby.undertale'\n",
            ),
            ("Mod/modding.xml", b"<root/>"),
            (sidecar, b"finder metadata"),
        ]);
        let packets = tempfile::tempdir().unwrap();
        let result = import_archive(
            archive.path(),
            packets.path(),
            Limits::default(),
            || false,
            |_| DuplicateDecision::KeepExisting,
        )
        .unwrap();
        assert!(result.destination.join("meta.toml").is_file());
        assert!(!result.destination.join("Mod").exists());
    }
}

#[test]
fn finder_metadata_is_not_a_bypass_for_path_validation_or_ambiguous_roots() {
    for extra in ["__MACOSX/../../outside", "other/readme.txt"] {
        let archive = zip_fixture(&[
            (
                "Mod/meta.toml",
                b"[metadata]\npackageID='test.finder'\ngame='toby.undertale'\n",
            ),
            ("Mod/modding.xml", b"<root/>"),
            (extra, b"untrusted"),
        ]);
        let packets = tempfile::tempdir().unwrap();
        assert!(import_archive(
            archive.path(),
            packets.path(),
            Limits::default(),
            || false,
            |_| DuplicateDecision::KeepExisting
        )
        .is_err());
        assert_eq!(fs::read_dir(packets.path()).unwrap().count(), 0);
    }
}

#[cfg(unix)]
#[test]
fn linked_or_shared_manifests_are_not_read_during_import_normalization() {
    use std::os::unix::fs::symlink;

    let valid = br#"[metadata]
packageID='linked.safe'
game='toby.deltarune'
version='1'
"#;
    let root = tempfile::tempdir().unwrap();
    let foreign = root.path().join("foreign.toml");
    fs::write(&foreign, valid).unwrap();
    symlink(&foreign, root.path().join("meta.toml")).unwrap();

    assert!(matches!(
        crate::manifest::read_manifest(root.path(), 1024 * 1024),
        Err(ImportError::Manifest("meta.toml could not be read safely"))
    ));
    assert!(matches!(
        crate::manifest::normalize_legacy_manifest(root.path(), 1024 * 1024),
        Err(ImportError::Manifest("meta.toml could not be read safely"))
    ));
    assert_eq!(fs::read(&foreign).unwrap(), valid);

    fs::remove_file(root.path().join("meta.toml")).unwrap();
    fs::hard_link(&foreign, root.path().join("meta.toml")).unwrap();
    assert!(matches!(
        crate::manifest::read_manifest(root.path(), 1024 * 1024),
        Err(ImportError::Manifest("meta.toml could not be read safely"))
    ));
}

#[cfg(unix)]
#[test]
fn linked_legacy_manifest_is_not_read_for_conversion_or_lookup() {
    use std::os::unix::fs::symlink;

    let valid =
        br#"{"metadata":{"packageID":"legacy.linked","game":"toby.deltarune","version":"1"}}"#;
    let root = tempfile::tempdir().unwrap();
    let foreign = root.path().join("foreign.json");
    fs::write(&foreign, valid).unwrap();
    symlink(&foreign, root.path().join("meta.json")).unwrap();

    assert!(matches!(
        crate::manifest::read_manifest(root.path(), 1024 * 1024),
        Err(ImportError::Manifest(
            "legacy meta.json could not be read safely"
        ))
    ));
    assert!(matches!(
        crate::manifest::normalize_legacy_manifest(root.path(), 1024 * 1024),
        Err(ImportError::Manifest(
            "legacy meta.json could not be read safely"
        ))
    ));
    assert_eq!(fs::read(&foreign).unwrap(), valid);
    assert!(!root.path().join("meta.toml").exists());
}
