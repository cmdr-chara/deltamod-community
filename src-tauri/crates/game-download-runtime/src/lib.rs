#![forbid(unsafe_code)]
//! Native, Tauri-independent resolver and bounded downloader for `downloadGame`.

use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use futures_util::StreamExt;
use reqwest::{header, redirect::Policy, Client, Response, StatusCode};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use tempfile::Builder as TempBuilder;
use thiserror::Error;
use tokio::{fs, io::AsyncWriteExt};
use url::Url;
use uuid::Uuid;

mod butlerd;
pub use butlerd::{ButlerConfig, ButlerProgress, ButlerdAdapter};

mod catalog;
mod providers;

pub use catalog::*;
pub use providers::*;

pub const MAX_METADATA_BYTES: u64 = 1024 * 1024;
pub const MAX_ARCHIVE_BYTES: u64 = 8 * 1024 * 1024 * 1024;
pub const MAX_EXPANDED_BYTES: u64 = 16 * 1024 * 1024 * 1024;
pub const MAX_ARCHIVE_FILES: u64 = 100_000;
const MAX_REDIRECTS: usize = 5;

#[async_trait]
pub trait ProviderResolver: Send + Sync {
    async fn resolve(
        &self,
        metadata: &ProviderMetadata,
        cancelled: &CancellationToken,
    ) -> Result<ResolvedArtifact, RuntimeError>;
}

#[derive(Clone, Debug, Default)]
pub struct CancellationToken(Arc<AtomicBool>);

impl CancellationToken {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    fn checkpoint(&self) -> Result<(), RuntimeError> {
        if self.is_cancelled() {
            Err(RuntimeError::Cancelled)
        } else {
            Ok(())
        }
    }
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ProgressEvent {
    pub operation_id: Uuid,
    pub phase: DownloadPhase,
    pub completed: u64,
    pub total: Option<u64>,
    pub current_item: Option<String>,
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum DownloadPhase {
    Resolving,
    Download,
    Verifying,
    Ready,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveLimits {
    pub max_archive_bytes: u64,
    pub max_expanded_bytes: u64,
    pub max_files: u64,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ProfileTransactionPlan {
    pub game_pid: String,
    pub game_name: String,
    pub game_platform: Platform,
    pub edition: Edition,
    pub loaded_deltarune: bool,
    pub is_steam: bool,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ImportTransactionPlan {
    pub operation_id: Uuid,
    pub archive_path: PathBuf,
    pub provider: Provider,
    pub executable: String,
    pub sha256: String,
    pub archive_limits: ArchiveLimits,
    pub unwrap_single_root: bool,
    pub delete_archive_after_import: bool,
    pub profile: ProfileTransactionPlan,
}

#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error("invalid packaged game catalog: {0}")]
    InvalidCatalog(&'static str),
    #[error("game is not available for native download")]
    GameUnavailable,
    #[error("game has no download for the selected platform and edition")]
    ArtifactUnavailable,
    #[error("provider configuration is required: {0}")]
    ProviderConfigurationRequired(&'static str),
    #[error("ITCH_AUTH_REQUIRED: Sign in to itch.io in the official native authentication flow before downloading this game")]
    ItchAuthRequired,
    #[error("BUTLER_PROVENANCE_REQUIRED: A checksum-verified packaged butler sidecar is required")]
    ButlerUnavailable,
    #[error("butlerd protocol failed: {0}")]
    ButlerProtocol(&'static str),
    #[error("provider returned an invalid response")]
    InvalidProviderResponse,
    #[error("provider returned HTTP {0}")]
    Http(u16),
    #[error("network request failed")]
    Network,
    #[error("download URL is not approved")]
    UnapprovedUrl,
    #[error("provider response exceeded its size limit")]
    MetadataTooLarge,
    #[error("game archive exceeded its size limit")]
    ArchiveTooLarge,
    #[error("game download was cancelled")]
    Cancelled,
    #[error("game archive checksum did not match trusted metadata")]
    ChecksumMismatch,
    #[error("game archive signature is invalid")]
    SignatureInvalid,
    #[error("download storage is unavailable")]
    Storage,
}

#[derive(Clone)]
pub struct Runtime {
    catalog: Catalog,
    resolver: Arc<dyn ProviderResolver>,
    client: Client,
    download_root: PathBuf,
}

impl std::fmt::Debug for Runtime {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Runtime")
            .field("download_root", &self.download_root)
            .finish_non_exhaustive()
    }
}

impl Runtime {
    pub fn catalog_selection(
        &self,
        request: &GameRequest,
    ) -> Result<(CatalogGame, CatalogArtifact), RuntimeError> {
        self.catalog.selected(request)
    }

    pub async fn new(
        catalog: Catalog,
        resolver: Arc<dyn ProviderResolver>,
        download_root: impl Into<PathBuf>,
    ) -> Result<Self, RuntimeError> {
        let download_root = download_root.into();
        fs::create_dir_all(&download_root)
            .await
            .map_err(|_| RuntimeError::Storage)?;
        let metadata = fs::symlink_metadata(&download_root)
            .await
            .map_err(|_| RuntimeError::Storage)?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err(RuntimeError::Storage);
        }
        let download_root = fs::canonicalize(download_root)
            .await
            .map_err(|_| RuntimeError::Storage)?;
        let client = secure_client()?;
        Ok(Self {
            catalog,
            resolver,
            client,
            download_root,
        })
    }

    pub async fn download_game<F>(
        &self,
        request: GameRequest,
        cancelled: CancellationToken,
        mut progress: F,
    ) -> Result<ImportTransactionPlan, RuntimeError>
    where
        F: FnMut(ProgressEvent) + Send,
    {
        let operation_id = Uuid::new_v4();
        let (game, selected) = self.catalog.select(&request)?;
        let game = game.clone();
        let selected = selected.clone();
        progress_event(
            &mut progress,
            operation_id,
            DownloadPhase::Resolving,
            0,
            None,
            None,
        );
        cancelled.checkpoint()?;
        let mut resolved = self
            .resolver
            .resolve(&selected.metadata, &cancelled)
            .await?;
        cancelled.checkpoint()?;
        validate_provider_url(selected.metadata.provider(), &resolved.download_url)?;
        if let Some(expected) = selected.integrity {
            resolved.integrity = Some(expected);
        }
        if resolved.size.is_some_and(|size| size > MAX_ARCHIVE_BYTES) {
            return Err(RuntimeError::ArchiveTooLarge);
        }

        let temporary = TempBuilder::new()
            .prefix("game-download-")
            .suffix(".part")
            .tempfile_in(&self.download_root)
            .map_err(|_| RuntimeError::Storage)?;
        let (file, part_path) = temporary.keep().map_err(|_| RuntimeError::Storage)?;
        let part_name = part_path
            .file_name()
            .ok_or(RuntimeError::Storage)?
            .to_os_string();
        let final_path = self
            .download_root
            .join(format!("{operation_id}.game-archive"));
        let result = self
            .download_resolved(
                operation_id,
                selected.metadata.provider(),
                resolved,
                fs::File::from_std(file),
                &cancelled,
                &mut progress,
            )
            .await;
        let (sha256, file_name) = match result {
            Ok(value) => value,
            Err(error) => {
                remove_part_file(&self.download_root, &part_name).await;
                return Err(error);
            }
        };
        if cancelled.checkpoint().is_err() {
            remove_part_file(&self.download_root, &part_name).await;
            return Err(RuntimeError::Cancelled);
        }
        let final_name = final_path
            .file_name()
            .ok_or(RuntimeError::Storage)?
            .to_os_string();
        let download_root = self.download_root.clone();
        let publish_part_name = part_name.clone();
        let published = tokio::task::spawn_blocking(move || {
            deltamod_tools_runtime::rename_owned_entry(
                &download_root,
                Path::new(&publish_part_name),
                Path::new(&final_name),
            )
        })
        .await
        .map_err(|_| RuntimeError::Storage)?;
        if published.is_err() {
            remove_part_file(&self.download_root, &part_name).await;
            return Err(RuntimeError::Storage);
        }
        progress_event(
            &mut progress,
            operation_id,
            DownloadPhase::Ready,
            1,
            Some(1),
            file_name,
        );
        Ok(ImportTransactionPlan {
            operation_id,
            archive_path: final_path,
            provider: selected.metadata.provider(),
            executable: game.executable,
            sha256,
            archive_limits: ArchiveLimits {
                max_archive_bytes: MAX_ARCHIVE_BYTES,
                max_expanded_bytes: MAX_EXPANDED_BYTES,
                max_files: MAX_ARCHIVE_FILES,
            },
            unwrap_single_root: true,
            delete_archive_after_import: true,
            profile: ProfileTransactionPlan {
                game_pid: game.id,
                game_name: game.name,
                game_platform: request.platform,
                edition: request.edition,
                loaded_deltarune: true,
                is_steam: false,
            },
        })
    }

    async fn download_resolved<F>(
        &self,
        operation_id: Uuid,
        provider: Provider,
        resolved: ResolvedArtifact,
        mut output: fs::File,
        cancelled: &CancellationToken,
        progress: &mut F,
    ) -> Result<(String, Option<String>), RuntimeError>
    where
        F: FnMut(ProgressEvent) + Send,
    {
        let response = request_with_redirects(
            &self.client,
            resolved.download_url,
            provider,
            MAX_REDIRECTS,
            cancelled,
        )
        .await?;
        let declared = response.content_length().or(resolved.size);
        if declared.is_some_and(|size| size > MAX_ARCHIVE_BYTES) {
            return Err(RuntimeError::ArchiveTooLarge);
        }
        let mut stream = response.bytes_stream();
        let mut hasher = Sha256::new();
        let mut completed = 0_u64;
        while let Some(chunk) = stream.next().await {
            cancelled.checkpoint()?;
            let chunk = chunk.map_err(|_| RuntimeError::Network)?;
            completed = completed
                .checked_add(chunk.len() as u64)
                .ok_or(RuntimeError::ArchiveTooLarge)?;
            if completed > MAX_ARCHIVE_BYTES {
                return Err(RuntimeError::ArchiveTooLarge);
            }
            hasher.update(&chunk);
            output
                .write_all(&chunk)
                .await
                .map_err(|_| RuntimeError::Storage)?;
            progress_event(
                progress,
                operation_id,
                DownloadPhase::Download,
                completed,
                declared,
                resolved.file_name.clone(),
            );
        }
        output.flush().await.map_err(|_| RuntimeError::Storage)?;
        output.sync_all().await.map_err(|_| RuntimeError::Storage)?;
        let digest: [u8; 32] = hasher.finalize().into();
        let actual = hex::encode(digest);
        progress_event(
            progress,
            operation_id,
            DownloadPhase::Verifying,
            completed,
            Some(completed),
            resolved.file_name.clone(),
        );
        if let Some(integrity) = resolved.integrity {
            verify_integrity(&integrity, &actual, &digest)?;
        }
        Ok((actual, resolved.file_name))
    }
}

#[cfg(test)]
mod tests;
