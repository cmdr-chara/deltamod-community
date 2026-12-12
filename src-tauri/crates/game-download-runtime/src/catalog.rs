use super::*;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    Itch,
    GameJolt,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    Win32,
    Linux,
    Darwin,
}

impl Platform {
    pub const fn current() -> Self {
        if cfg!(target_os = "windows") {
            Self::Win32
        } else if cfg!(target_os = "macos") {
            Self::Darwin
        } else {
            Self::Linux
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Edition {
    Original,
    Expanded,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Integrity {
    pub sha256: String,
    #[serde(default)]
    pub ed25519_signature: Option<String>,
    #[serde(default)]
    pub ed25519_public_key: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "provider", rename_all = "lowercase")]
pub enum ProviderMetadata {
    Itch {
        homepage: String,
        file_id: String,
        game_id: String,
    },
    GameJolt {
        build_id: String,
        game_id: String,
    },
}

impl ProviderMetadata {
    pub const fn provider(&self) -> Provider {
        match self {
            Self::Itch { .. } => Provider::Itch,
            Self::GameJolt { .. } => Provider::GameJolt,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CatalogArtifact {
    pub metadata: ProviderMetadata,
    #[serde(default)]
    pub platforms: Vec<Platform>,
    #[serde(default = "default_edition")]
    pub edition: Edition,
    #[serde(default)]
    pub integrity: Option<Integrity>,
}

const fn default_edition() -> Edition {
    Edition::Original
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CatalogGame {
    pub id: String,
    pub name: String,
    pub executable: String,
    pub artifacts: Vec<CatalogArtifact>,
}

#[derive(Clone, Debug, Default)]
pub struct Catalog {
    pub(crate) games: BTreeMap<String, CatalogGame>,
}

impl Catalog {
    pub fn new(games: impl IntoIterator<Item = CatalogGame>) -> Result<Self, RuntimeError> {
        let mut indexed = BTreeMap::new();
        for game in games {
            validate_game(&game)?;
            if indexed.insert(game.id.clone(), game).is_some() {
                return Err(RuntimeError::InvalidCatalog("duplicate game id"));
            }
        }
        Ok(Self { games: indexed })
    }

    /// Converts the packaged Electron game JSON without accepting any URL from IPC.
    pub fn from_legacy_values(values: &[serde_json::Value]) -> Result<Self, RuntimeError> {
        let mut games = Vec::new();
        for value in values {
            let id = bounded_text(value.get("id"), 80, "game id")?;
            let name = bounded_text(value.get("name"), 120, "game name")?;
            let executable = bounded_text(value.get("exeName"), 160, "executable")?;
            let feature = value
                .get("availableFeatures")
                .and_then(serde_json::Value::as_array)
                .and_then(|features| {
                    features.iter().find(|feature| {
                        feature.get("feat").and_then(serde_json::Value::as_str)
                            == Some("autodownload")
                    })
                });
            let Some(data) = feature.and_then(|feature| feature.get("data")) else {
                continue;
            };
            let plugin = bounded_text(data.get("pluginName"), 16, "provider")?;
            let metadata = match plugin.as_str() {
                "Itch" => ProviderMetadata::Itch {
                    homepage: bounded_text(data.get("homepage"), 300, "homepage")?,
                    file_id: numeric_id(data.get("fileID"), "file id")?,
                    game_id: numeric_id(data.get("gameId"), "Itch game id")?,
                },
                "GameJolt" => ProviderMetadata::GameJolt {
                    build_id: numeric_id(data.get("buildId"), "build id")?,
                    game_id: numeric_id(data.get("gameId"), "game id")?,
                },
                _ => return Err(RuntimeError::InvalidCatalog("unsupported provider")),
            };
            games.push(CatalogGame {
                id,
                name,
                executable,
                artifacts: vec![CatalogArtifact {
                    metadata,
                    platforms: Vec::new(),
                    edition: Edition::Original,
                    integrity: None,
                }],
            });
        }
        Self::new(games)
    }

    pub(crate) fn select(
        &self,
        request: &GameRequest,
    ) -> Result<(&CatalogGame, &CatalogArtifact), RuntimeError> {
        validate_game_id(&request.game_id)?;
        let game = self
            .games
            .get(&request.game_id)
            .ok_or(RuntimeError::GameUnavailable)?;
        let artifact = game
            .artifacts
            .iter()
            .find(|artifact| {
                artifact.edition == request.edition
                    && (artifact.platforms.is_empty()
                        || artifact.platforms.contains(&request.platform))
            })
            .ok_or(RuntimeError::ArtifactUnavailable)?;
        Ok((game, artifact))
    }

    pub fn selected(
        &self,
        request: &GameRequest,
    ) -> Result<(CatalogGame, CatalogArtifact), RuntimeError> {
        self.select(request)
            .map(|(game, artifact)| (game.clone(), artifact.clone()))
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GameRequest {
    pub game_id: String,
    #[serde(default = "Platform::current")]
    pub platform: Platform,
    #[serde(default = "default_edition")]
    pub edition: Edition,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedArtifact {
    pub download_url: Url,
    pub file_name: Option<String>,
    pub size: Option<u64>,
    pub integrity: Option<Integrity>,
}
