use super::*;

pub(super) struct PackageFile {
    pub(super) relative: ValidatedRelativePath,
    pub(super) source_relative: PathBuf,
    pub(super) sha256: String,
    pub(super) size: u64,
}

pub(super) struct PackageSnapshot {
    pub(super) root: PathBuf,
    pub(super) source_id: String,
    pub(super) sha256: String,
}

pub(super) struct LocalRepairCatalog {
    pub(super) source_id: String,
    pub(super) archive_sha256: String,
}

impl RepairSourceCatalog for LocalRepairCatalog {
    fn cached_archive(&self, expected_archive_sha256: &str) -> Option<CachedArchiveSource> {
        self.archive_sha256
            .eq_ignore_ascii_case(expected_archive_sha256)
            .then(|| CachedArchiveSource {
                source_id: self.source_id.clone(),
                archive_sha256: self.archive_sha256.clone(),
            })
    }

    fn exact_provider_artifact(
        &self,
        _expected_provider: &ProviderRef,
    ) -> Option<ProviderArtifactSource> {
        None
    }
}

pub(super) fn package_files(root: &Path, package_root: &Path) -> Result<Vec<PackageFile>, String> {
    let mut pending = vec![package_root.to_owned()];
    let mut files = Vec::new();
    while let Some(directory) = pending.pop() {
        let metadata = fs::symlink_metadata(&directory).map_err(|_| error::internal())?;
        if !metadata.is_dir() || is_link_or_reparse(&metadata) {
            return Err(error::internal());
        }
        for entry in fs::read_dir(&directory).map_err(|_| error::internal())? {
            let path = entry.map_err(|_| error::internal())?.path();
            let metadata = fs::symlink_metadata(&path).map_err(|_| error::internal())?;
            if is_link_or_reparse(&metadata) {
                return Err(error::internal());
            }
            if metadata.is_dir() {
                pending.push(path);
                continue;
            }
            if !metadata.is_file() || files.len() >= MAX_PACKAGE_FILES {
                return Err(error::internal());
            }
            let relative = path.strip_prefix(root).map_err(|_| error::internal())?;
            let normalized = relative.to_string_lossy().replace('\\', "/");
            let relative =
                ValidatedRelativePath::parse(&normalized).map_err(|_| error::internal())?;
            let verified = inspect_regular_file(&path, MAX_PACKAGE_FILE_BYTES)
                .map_err(|_| error::internal())?;
            files.push(PackageFile {
                source_relative: PathBuf::from(relative.as_str()),
                relative,
                sha256: verified.sha256().into(),
                size: verified.size(),
            });
        }
    }
    files.sort_by(|left, right| left.relative.cmp(&right.relative));
    Ok(files)
}

pub(super) fn ensure_package_snapshot(
    state: &AppState,
    library_root: &Path,
    entries: &[PackageFile],
) -> Result<PackageSnapshot, String> {
    let sha256 = package_snapshot_sha(entries);
    let cache_root = state.data_root.root.join(ARTIFACT_CACHE_DIRECTORY);
    fs::create_dir_all(&cache_root).map_err(|_| error::internal())?;
    require_plain_directory(&cache_root)?;
    let target = cache_root.join(&sha256);
    if !target.exists() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let temporary = cache_root.join(format!(".{sha256}.{}.{}", std::process::id(), nonce));
        fs::create_dir(&temporary).map_err(|_| error::internal())?;
        for entry in entries {
            let destination = temporary.join(entry.relative.as_str());
            create_plain_parents(&temporary, Path::new(entry.relative.as_str()))?;
            let copied = copy_relative_regular_file_verified(
                library_root,
                &entry.source_relative,
                &destination,
                MAX_PACKAGE_FILE_BYTES,
            )
            .map_err(|_| error::internal())?;
            if copied.size() != entry.size || !copied.sha256().eq_ignore_ascii_case(&entry.sha256) {
                return Err(error::internal());
            }
        }
        let temporary_name = temporary.file_name().ok_or_else(error::internal)?;
        let target_name = target.file_name().ok_or_else(error::internal)?;
        match deltamod_tools_runtime::rename_owned_tree(
            &cache_root,
            Path::new(temporary_name),
            Path::new(target_name),
        ) {
            Ok(()) => {}
            Err(_) if target.is_dir() => {}
            Err(_) => return Err(error::internal()),
        }
    }
    require_plain_directory(&target)?;
    for entry in entries {
        let cached = inspect_regular_file(
            &target.join(entry.relative.as_str()),
            MAX_PACKAGE_FILE_BYTES,
        )
        .map_err(|_| error::internal())?;
        if cached.size() != entry.size || !cached.sha256().eq_ignore_ascii_case(&entry.sha256) {
            return Err(error::internal());
        }
    }
    Ok(PackageSnapshot {
        root: target,
        source_id: format!("artifact-{sha256}"),
        sha256,
    })
}

pub(super) fn cached_snapshot(state: &AppState, sha256: &str) -> Result<PackageSnapshot, String> {
    let root = state
        .data_root
        .root
        .join(ARTIFACT_CACHE_DIRECTORY)
        .join(sha256);
    require_plain_directory(&root).map_err(|_| "recovery_unavailable".to_owned())?;
    Ok(PackageSnapshot {
        root,
        source_id: format!("artifact-{sha256}"),
        sha256: sha256.into(),
    })
}

fn package_snapshot_sha(entries: &[PackageFile]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"deltamod-package-snapshot-v1\0");
    for entry in entries {
        hasher.update(entry.relative.as_str().as_bytes());
        hasher.update([0]);
        hasher.update(entry.sha256.as_bytes());
        hasher.update([0]);
        hasher.update(entry.size.to_le_bytes());
    }
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn require_plain_directory(path: &Path) -> Result<(), String> {
    let metadata = fs::symlink_metadata(path).map_err(|_| error::internal())?;
    if !metadata.is_dir() || is_link_or_reparse(&metadata) {
        return Err(error::internal());
    }
    Ok(())
}

fn create_plain_parents(root: &Path, relative: &Path) -> Result<(), String> {
    let mut current = root.to_owned();
    for component in relative.parent().unwrap_or(Path::new("")).components() {
        let Component::Normal(component) = component else {
            return Err(error::internal());
        };
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.is_dir() && !is_link_or_reparse(&metadata) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&current).map_err(|_| crate::error::internal())?;
            }
            _ => return Err(error::internal()),
        }
    }
    Ok(())
}

pub(super) fn resolve_package_root(
    state: &AppState,
    folder: &str,
    uid: &str,
) -> Result<Option<(&'static str, PathBuf, PathBuf)>, String> {
    let candidates = [
        (
            PACKETS_INSTALLATION,
            state.data_root.root.join("packets"),
            "__deltaID.json",
        ),
        (
            MODS_INSTALLATION,
            state.data_root.root.join("mods"),
            "manifest.json",
        ),
    ];
    for (installation, root, identity_file) in candidates {
        let package = root.join(folder);
        let identity = package.join(identity_file);
        let Ok(metadata) = fs::symlink_metadata(&identity) else {
            continue;
        };
        if !metadata.is_file() || is_link_or_reparse(&metadata) || metadata.len() > 1024 * 1024 {
            continue;
        }
        let bytes = deltamod_tools_runtime::read_relative_regular_file(
            &package,
            Path::new(identity_file),
            1024 * 1024,
        )
        .map_err(|_| error::internal())?;
        let value: Value = serde_json::from_slice(&bytes).map_err(|_| error::internal())?;
        let recorded = value
            .get("uniqueId")
            .or_else(|| value.get("uid"))
            .and_then(Value::as_str);
        if recorded == Some(uid) {
            return Ok(Some((installation, root, package)));
        }
    }
    Ok(None)
}

pub(super) fn provider_ref(record: &Value, uid: &str) -> Result<ProviderRef, String> {
    let gamebanana_id = record
        .get("gamebanana")
        .and_then(|value| value.get("id"))
        .and_then(Value::as_str)
        .filter(|value| valid_id(value, 256));
    let (provider, resource) = if let Some(id) = gamebanana_id {
        ("gamebanana", id)
    } else {
        ("local", uid)
    };
    ProviderRef::new(
        ProviderId::parse(provider).map_err(|_| error::internal())?,
        if provider == "local" {
            ProviderItemKind::LocalArchive
        } else {
            ProviderItemKind::Mod
        },
        ProviderResourceId::parse(&contract_id("resource", resource, 256))
            .map_err(|_| error::internal())?,
        None,
        None,
        ProviderArtifactKind::Unknown,
        None,
        None,
    )
    .map_err(|_| error::internal())
}

pub(super) fn local_artifact_provider(
    package_id: &str,
    version: Option<&str>,
    archive_sha256: &str,
) -> Result<ProviderRef, String> {
    ProviderRef::new(
        ProviderId::parse("local").map_err(|_| error::internal())?,
        ProviderItemKind::LocalArchive,
        ProviderResourceId::parse(&contract_id("resource", package_id, 256))
            .map_err(|_| error::internal())?,
        None,
        Some(
            ProviderResourceId::parse(&contract_id("artifact", archive_sha256, 256))
                .map_err(|_| error::internal())?,
        ),
        ProviderArtifactKind::Archive,
        version
            .map(|value| ProviderResourceId::parse(&contract_id("version", value, 256)))
            .transpose()
            .map_err(|_| error::internal())?,
        None,
    )
    .map_err(|_| error::internal())
}

pub(super) fn installed_package_folder(
    files: &[deltamod_product_contracts::InstalledFileRef],
) -> Result<String, String> {
    let mut folder = None::<&str>;
    for file in files {
        let Some((candidate, _)) = file.path.as_str().split_once('/') else {
            return Err(error::internal());
        };
        if !safe_segment(candidate) || folder.is_some_and(|current| current != candidate) {
            return Err(error::internal());
        }
        folder = Some(candidate);
    }
    folder.map(str::to_owned).ok_or_else(error::internal)
}
