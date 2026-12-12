use super::*;
use ed25519_dalek::{Signer, SigningKey};

fn legacy_catalog() -> Catalog {
    Catalog::from_legacy_values(&[
        serde_json::from_str(include_str!("../tests/fixtures/itch-game.json")).unwrap(),
        serde_json::from_str(include_str!("../tests/fixtures/gamejolt-game.json")).unwrap(),
    ])
    .unwrap()
}

#[test]
fn legacy_contract_loads_only_app_owned_provider_metadata() {
    let catalog = legacy_catalog();
    let request = GameRequest {
        game_id: "fans.utyellow".into(),
        platform: Platform::Win32,
        edition: Edition::Original,
    };
    let (_, artifact) = catalog.select(&request).unwrap();
    assert_eq!(
        artifact.metadata,
        ProviderMetadata::GameJolt {
            build_id: "1857285".into(),
            game_id: "136925".into()
        }
    );
}

#[test]
fn parses_exact_gamejolt_payload_and_rejects_host_lookalikes() {
    let resolved = parse_gamejolt_json(include_bytes!(
        "../tests/fixtures/gamejolt-download-response.json"
    ))
    .unwrap();
    assert_eq!(resolved.download_url.host_str(), Some("cdn.gamejolt.net"));
    for url in [
        "https://gamejolt.com.evil.example/a.zip",
        "http://gamejolt.com/a.zip",
        "https://127.0.0.1/a.zip",
        "https://gamejolt.com:444/a.zip",
    ] {
        assert!(validate_provider_url(Provider::GameJolt, &Url::parse(url).unwrap()).is_err());
    }
}

#[test]
fn platform_and_edition_are_selected_natively() {
    let mut game = legacy_catalog().games["fans.utyellow"].clone();
    game.artifacts[0].platforms = vec![Platform::Win32];
    assert!(Catalog::new([game])
        .unwrap()
        .select(&GameRequest {
            game_id: "fans.utyellow".into(),
            platform: Platform::Linux,
            edition: Edition::Original,
        })
        .is_err());
}

#[test]
fn verifies_checksum_and_signature_when_available() {
    let digest: [u8; 32] = Sha256::digest(b"archive").into();
    let signing = SigningKey::from_bytes(&[7_u8; 32]);
    let integrity = Integrity {
        sha256: hex::encode(digest),
        ed25519_signature: Some(BASE64.encode(signing.sign(&digest).to_bytes())),
        ed25519_public_key: Some(BASE64.encode(signing.verifying_key().to_bytes())),
    };
    assert!(verify_integrity(&integrity, &hex::encode(digest), &digest).is_ok());
    let wrong: [u8; 32] = Sha256::digest(b"wrong").into();
    assert!(verify_integrity(&integrity, &hex::encode(wrong), &wrong).is_err());
}

#[tokio::test]
async fn cancellation_is_observable_before_provider_io() {
    let resolver = BuiltInResolver::new().unwrap();
    let token = CancellationToken::default();
    token.cancel();
    let result = resolver
        .resolve(
            &ProviderMetadata::GameJolt {
                build_id: "1857285".into(),
                game_id: "136925".into(),
            },
            &token,
        )
        .await;
    assert!(matches!(result, Err(RuntimeError::Cancelled)));
}

#[tokio::test]
async fn partial_cleanup_preserves_hardlink_victims() {
    let root = tempfile::tempdir().unwrap();
    let victim = root.path().join("victim");
    std::fs::write(&victim, b"preserved").unwrap();
    let part = root.path().join("download.part");
    std::fs::hard_link(&victim, &part).unwrap();
    remove_part_file(root.path(), part.file_name().unwrap()).await;
    assert!(part.exists());
    assert_eq!(std::fs::read(&victim).unwrap(), b"preserved");

    let owned = root.path().join("owned.part");
    std::fs::write(&owned, b"partial").unwrap();
    remove_part_file(root.path(), owned.file_name().unwrap()).await;
    assert!(!owned.exists());
}

#[tokio::test]
async fn itch_is_a_truthful_configuration_blocker_not_a_scraper() {
    let resolver = BuiltInResolver::new().unwrap();
    let catalog = legacy_catalog();
    let (_, artifact) = catalog
        .select(&GameRequest {
            game_id: "toby.deltarune.demolts".into(),
            platform: Platform::Win32,
            edition: Edition::Original,
        })
        .unwrap();
    assert!(matches!(
        resolver
            .resolve(&artifact.metadata, &CancellationToken::default())
            .await,
        Err(RuntimeError::ProviderConfigurationRequired(_))
    ));
}
