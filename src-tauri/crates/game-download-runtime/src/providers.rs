use super::*;

#[derive(Clone, Debug)]
pub struct BuiltInResolver {
    client: Client,
}

impl BuiltInResolver {
    pub fn new() -> Result<Self, RuntimeError> {
        Ok(Self {
            client: secure_client()?,
        })
    }
}

#[async_trait]
impl ProviderResolver for BuiltInResolver {
    async fn resolve(
        &self,
        metadata: &ProviderMetadata,
        cancelled: &CancellationToken,
    ) -> Result<ResolvedArtifact, RuntimeError> {
        cancelled.checkpoint()?;
        match metadata {
            ProviderMetadata::GameJolt { build_id, .. } => {
                let url = Url::parse(&format!(
                    "https://gamejolt.com/site-api/web/discover/games/builds/get-download-url/{build_id}"
                ))
                .map_err(|_| RuntimeError::InvalidCatalog("invalid build id"))?;
                let response = self
                    .client
                    .post(url)
                    .header(header::COOKIE, "gjtz=7200;")
                    .json(&serde_json::json!({ "forceDownload": true }))
                    .send()
                    .await
                    .map_err(|_| RuntimeError::Network)?;
                parse_gamejolt_response(response, cancelled).await
            }
            ProviderMetadata::Itch { .. } => Err(RuntimeError::ProviderConfigurationRequired(
                "Itch has no documented anonymous file-download resolver; configure an authenticated documented API adapter",
            )),
        }
    }
}

pub(crate) async fn parse_gamejolt_response(
    response: Response,
    cancelled: &CancellationToken,
) -> Result<ResolvedArtifact, RuntimeError> {
    let status = response.status();
    if !status.is_success() {
        return Err(RuntimeError::Http(status.as_u16()));
    }
    let body = bounded_body(response, MAX_METADATA_BYTES, cancelled).await?;
    parse_gamejolt_json(&body)
}

pub fn parse_gamejolt_json(body: &[u8]) -> Result<ResolvedArtifact, RuntimeError> {
    #[derive(Deserialize)]
    struct Envelope {
        payload: Payload,
    }
    #[derive(Deserialize)]
    struct Payload {
        url: String,
    }
    let envelope: Envelope =
        serde_json::from_slice(body).map_err(|_| RuntimeError::InvalidProviderResponse)?;
    let download_url =
        Url::parse(&envelope.payload.url).map_err(|_| RuntimeError::InvalidProviderResponse)?;
    validate_provider_url(Provider::GameJolt, &download_url)?;
    Ok(ResolvedArtifact {
        download_url,
        file_name: None,
        size: None,
        integrity: None,
    })
}

pub(crate) async fn bounded_body(
    response: Response,
    maximum: u64,
    cancelled: &CancellationToken,
) -> Result<Vec<u8>, RuntimeError> {
    if response.content_length().is_some_and(|size| size > maximum) {
        return Err(RuntimeError::MetadataTooLarge);
    }
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        cancelled.checkpoint()?;
        let chunk = chunk.map_err(|_| RuntimeError::Network)?;
        if body.len().saturating_add(chunk.len()) > maximum as usize {
            return Err(RuntimeError::MetadataTooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

pub(crate) async fn request_with_redirects(
    client: &Client,
    mut url: Url,
    provider: Provider,
    maximum_redirects: usize,
    cancelled: &CancellationToken,
) -> Result<Response, RuntimeError> {
    for redirect in 0..=maximum_redirects {
        cancelled.checkpoint()?;
        validate_provider_url(provider, &url)?;
        let response = client
            .get(url.clone())
            .send()
            .await
            .map_err(|_| RuntimeError::Network)?;
        if response.status().is_redirection() {
            if redirect == maximum_redirects {
                return Err(RuntimeError::UnapprovedUrl);
            }
            let location = response
                .headers()
                .get(header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or(RuntimeError::UnapprovedUrl)?;
            url = url
                .join(location)
                .map_err(|_| RuntimeError::UnapprovedUrl)?;
            validate_provider_url(provider, &url)?;
            continue;
        }
        if response.status() != StatusCode::OK {
            return Err(RuntimeError::Http(response.status().as_u16()));
        }
        return Ok(response);
    }
    Err(RuntimeError::UnapprovedUrl)
}

pub fn validate_provider_url(provider: Provider, url: &Url) -> Result<(), RuntimeError> {
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port_or_known_default() != Some(443)
        || url.fragment().is_some()
    {
        return Err(RuntimeError::UnapprovedUrl);
    }
    let host = url.host_str().ok_or(RuntimeError::UnapprovedUrl)?;
    if host.parse::<std::net::IpAddr>().is_ok() {
        return Err(RuntimeError::UnapprovedUrl);
    }
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let approved = match provider {
        Provider::Itch => ["itch.io", "hwcdn.net"].as_slice(),
        Provider::GameJolt => ["gamejolt.com", "gamejolt.net", "gjcdn.net"].as_slice(),
    };
    if approved
        .iter()
        .any(|suffix| host == *suffix || host.ends_with(&format!(".{suffix}")))
    {
        Ok(())
    } else {
        Err(RuntimeError::UnapprovedUrl)
    }
}

pub(crate) fn verify_integrity(
    integrity: &Integrity,
    actual_hex: &str,
    digest: &[u8; 32],
) -> Result<(), RuntimeError> {
    if integrity.sha256.len() != 64
        || !integrity
            .sha256
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
        || !integrity.sha256.eq_ignore_ascii_case(actual_hex)
    {
        return Err(RuntimeError::ChecksumMismatch);
    }
    match (
        integrity.ed25519_signature.as_deref(),
        integrity.ed25519_public_key.as_deref(),
    ) {
        (None, None) => Ok(()),
        (Some(signature), Some(public_key)) => {
            let signature = BASE64
                .decode(signature)
                .ok()
                .and_then(|bytes| Signature::from_slice(&bytes).ok())
                .ok_or(RuntimeError::SignatureInvalid)?;
            let public_key: [u8; 32] = BASE64
                .decode(public_key)
                .ok()
                .and_then(|bytes| bytes.try_into().ok())
                .ok_or(RuntimeError::SignatureInvalid)?;
            let key = VerifyingKey::from_bytes(&public_key)
                .map_err(|_| RuntimeError::SignatureInvalid)?;
            key.verify(digest, &signature)
                .map_err(|_| RuntimeError::SignatureInvalid)
        }
        _ => Err(RuntimeError::SignatureInvalid),
    }
}

pub(crate) fn secure_client() -> Result<Client, RuntimeError> {
    Client::builder()
        .redirect(Policy::none())
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(30 * 60))
        .user_agent("Deltamod-Community/native-game-download")
        .build()
        .map_err(|_| RuntimeError::Network)
}

pub(crate) fn validate_game(game: &CatalogGame) -> Result<(), RuntimeError> {
    validate_game_id(&game.id)?;
    if game.name.trim().is_empty()
        || game.name.len() > 120
        || game.name.chars().any(char::is_control)
    {
        return Err(RuntimeError::InvalidCatalog("invalid game name"));
    }
    if game.executable.is_empty()
        || game.executable.len() > 160
        || game.executable.contains(['/', '\\'])
        || game.executable == "."
        || game.executable == ".."
        || game.executable.chars().any(char::is_control)
    {
        return Err(RuntimeError::InvalidCatalog("invalid executable"));
    }
    if game.artifacts.is_empty() || game.artifacts.len() > 16 {
        return Err(RuntimeError::InvalidCatalog("invalid artifact count"));
    }
    for artifact in &game.artifacts {
        match &artifact.metadata {
            ProviderMetadata::Itch {
                homepage,
                file_id,
                game_id,
            } => {
                let url = Url::parse(homepage)
                    .map_err(|_| RuntimeError::InvalidCatalog("invalid Itch homepage"))?;
                validate_provider_url(Provider::Itch, &url)
                    .map_err(|_| RuntimeError::InvalidCatalog("invalid Itch homepage"))?;
                numeric_string(file_id, "invalid Itch file id")?;
                numeric_string(game_id, "invalid Itch game id")?;
            }
            ProviderMetadata::GameJolt { build_id, game_id } => {
                numeric_string(build_id, "invalid GameJolt build id")?;
                numeric_string(game_id, "invalid GameJolt game id")?;
            }
        }
        if let Some(integrity) = &artifact.integrity {
            if integrity.sha256.len() != 64
                || !integrity
                    .sha256
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit())
            {
                return Err(RuntimeError::InvalidCatalog("invalid SHA-256"));
            }
            if integrity.ed25519_signature.is_some() != integrity.ed25519_public_key.is_some() {
                return Err(RuntimeError::InvalidCatalog(
                    "incomplete signature metadata",
                ));
            }
        }
    }
    Ok(())
}

pub(crate) fn validate_game_id(value: &str) -> Result<(), RuntimeError> {
    if value.is_empty()
        || value.len() > 80
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
    {
        Err(RuntimeError::InvalidCatalog("invalid game id"))
    } else {
        Ok(())
    }
}

pub(crate) fn numeric_string<'a>(
    value: &'a str,
    message: &'static str,
) -> Result<&'a str, RuntimeError> {
    if value.is_empty() || value.len() > 20 || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        Err(RuntimeError::InvalidCatalog(message))
    } else {
        Ok(value)
    }
}

pub(crate) fn bounded_text(
    value: Option<&serde_json::Value>,
    maximum: usize,
    field: &'static str,
) -> Result<String, RuntimeError> {
    value
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty() && value.len() <= maximum)
        .map(str::to_owned)
        .ok_or(RuntimeError::InvalidCatalog(field))
}

pub(crate) fn numeric_id(
    value: Option<&serde_json::Value>,
    field: &'static str,
) -> Result<String, RuntimeError> {
    let value = bounded_text(value, 20, field)?;
    numeric_string(&value, field)?;
    Ok(value)
}

/// Remove a partial download without following links or deleting hardlink
/// victims. The tempfile was created exclusively inside the download root, but
/// the network transfer leaves a long window in which the path can be swapped.
pub(crate) async fn remove_part_file(download_root: &Path, part_name: &std::ffi::OsStr) {
    let root = download_root.to_path_buf();
    let name = part_name.to_os_string();
    let _ = tokio::task::spawn_blocking(move || {
        deltamod_tools_runtime::remove_owned_file(&root, Path::new(&name))
    })
    .await;
}

pub(crate) fn progress_event<F>(
    progress: &mut F,
    operation_id: Uuid,
    phase: DownloadPhase,
    completed: u64,
    total: Option<u64>,
    current_item: Option<String>,
) where
    F: FnMut(ProgressEvent),
{
    progress(ProgressEvent {
        operation_id,
        phase,
        completed,
        total,
        current_item,
    });
}
