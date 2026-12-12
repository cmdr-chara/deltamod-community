use super::*;

impl LifecycleWorkspace for OsLifecycleWorkspace {
    fn transaction_root_identity(&self) -> Result<RootIdentity, FilesystemBoundaryError> {
        #[cfg(unix)]
        {
            self.transaction_root_pin.verify(&self.transaction_root)?;
            Ok(self.transaction_identity.clone())
        }
        #[cfg(windows)]
        {
            let current = root_identity(&self.transaction_root)?;
            (current == self.transaction_identity)
                .then_some(current)
                .ok_or(FilesystemBoundaryError::RootIdentityChanged)
        }
    }

    fn observe_preflight_no_follow(
        &self,
        expected_root: &RootIdentity,
        path: &ValidatedRelativePath,
    ) -> Result<ObservationSnapshot, FilesystemBoundaryError> {
        Ok(self
            .observe_at(&self.transaction_root, expected_root, path)?
            .snapshot)
    }

    fn prepare_workspace(
        &mut self,
        operation_id: &str,
        recovery_generation_id: &str,
        expected_transaction_root: &RootIdentity,
    ) -> Result<WorkspaceRoots, FilesystemBoundaryError> {
        if !valid_workspace_id(operation_id, 128)
            || !valid_workspace_id(recovery_generation_id, 128)
            || self.transaction_root_identity()? != *expected_transaction_root
            || self.active.contains_key(operation_id)
        {
            return Err(FilesystemBoundaryError::RootIdentityChanged);
        }
        self.verify_root_pin(&self.workspace_root, &self.workspace_identity)?;
        let operation_root = self
            .workspace_root
            .join(format!("{operation_id}-{recovery_generation_id}"));
        fs::create_dir(&operation_root).map_err(|_| FilesystemBoundaryError::Io)?;
        let workspace_name = operation_root
            .file_name()
            .and_then(OsStr::to_str)
            .ok_or(FilesystemBoundaryError::UnsafeAlias)?
            .to_owned();
        #[cfg(unix)]
        let operation_pin = UnixDirectoryPin::open(&operation_root)?;
        let operation_identity =
            inspect_path(&operation_root, StoreObjectKind::Directory).map_err(map_identity)?;
        let staging = operation_root.join("staging-root");
        let backup = operation_root.join("backup-root");
        fs::create_dir(&staging).map_err(|_| FilesystemBoundaryError::Io)?;
        fs::create_dir(&backup).map_err(|_| FilesystemBoundaryError::Io)?;
        #[cfg(unix)]
        let staging_pin = UnixDirectoryPin::open(&staging)?;
        #[cfg(unix)]
        let backup_pin = UnixDirectoryPin::open(&backup)?;
        scan::write_workspace_marker(
            &operation_root,
            &WorkspaceMarker {
                schema_version: 1,
                operation_id: operation_id.to_owned(),
                recovery_generation_id: recovery_generation_id.to_owned(),
            },
        )?;
        #[cfg(unix)]
        let staging_identity = staging_pin.root_identity(&staging);
        #[cfg(unix)]
        let backup_identity = backup_pin.root_identity(&backup);
        #[cfg(windows)]
        let staging_identity = root_identity(&staging)?;
        #[cfg(windows)]
        let backup_identity = root_identity(&backup)?;
        let roots = WorkspaceRoots {
            transaction: expected_transaction_root.clone(),
            staging: staging_identity,
            backup: backup_identity.clone(),
        };
        self.recovery_backups.insert(
            recovery_generation_id.to_owned(),
            RecoveryBackup {
                operation_id: operation_id.to_owned(),
                operation_root: operation_root.clone(),
                operation_identity,
                workspace_name,
                path: backup.clone(),
                identity: backup_identity,
                #[cfg(unix)]
                pin: backup_pin,
            },
        );
        self.active.insert(
            operation_id.to_owned(),
            ActiveWorkspace {
                operation_root,
                staging,
                backup,
                roots: roots.clone(),
                #[cfg(unix)]
                operation_pin,
                #[cfg(unix)]
                staging_pin,
            },
        );
        Ok(roots)
    }

    fn stage_file(
        &mut self,
        staging_root: &RootIdentity,
        staging_path: &ValidatedRelativePath,
        source: &StagingSource,
        expected_sha256: &str,
    ) -> Result<ObservationSnapshot, FilesystemBoundaryError> {
        let staging = self.root_path(staging_root)?.to_owned();
        let registered = match source {
            StagingSource::Artifact { source_id } => self
                .sources
                .get(source_id)
                .cloned()
                .ok_or(FilesystemBoundaryError::VerificationFailed)?,
            StagingSource::ArtifactTree {
                source_id,
                source_path,
            } => match self
                .sources
                .get(source_id)
                .cloned()
                .ok_or(FilesystemBoundaryError::VerificationFailed)?
            {
                RegisteredSource::Tree { root } => RegisteredSource::File {
                    root,
                    relative: PathBuf::from(source_path.as_str()),
                },
                RegisteredSource::File { .. } => return Err(FilesystemBoundaryError::UnsafeAlias),
            },
            StagingSource::RecoveryBackup {
                generation_id,
                backup_path,
            } => RegisteredSource::File {
                root: self
                    .recovery_backups
                    .get(generation_id)
                    .map(|backup| backup.path.clone())
                    .ok_or(FilesystemBoundaryError::VerificationFailed)?,
                relative: PathBuf::from(backup_path.as_str()),
            },
        };
        let (source_root, source_relative) = match registered {
            RegisteredSource::File { root, relative } => (root, relative),
            RegisteredSource::Tree { root } => (root, PathBuf::from(staging_path.as_str())),
        };
        let destination = staging.join(staging_path.as_str());
        create_safe_parents(&staging, Path::new(staging_path.as_str()))?;
        let copied = copy_relative_regular_file_verified(
            &source_root,
            &source_relative,
            &destination,
            MAX_FILE_BYTES,
        )
        .map_err(map_secure)?;
        if !copied.sha256().eq_ignore_ascii_case(expected_sha256) {
            return Err(FilesystemBoundaryError::VerificationFailed);
        }
        Ok(self
            .observe_at(&staging, staging_root, staging_path)?
            .snapshot)
    }

    fn backup_file(
        &mut self,
        transaction_root: &RootIdentity,
        destination_path: &ValidatedRelativePath,
        backup_root: &RootIdentity,
        backup_path: &ValidatedRelativePath,
        expected_sha256: &str,
    ) -> Result<ObservationSnapshot, FilesystemBoundaryError> {
        let transaction = self.root_path(transaction_root)?.to_owned();
        let backup = self.root_path(backup_root)?.to_owned();
        create_safe_parents(&backup, Path::new(backup_path.as_str()))?;
        let copied = copy_relative_regular_file_verified(
            &transaction,
            Path::new(destination_path.as_str()),
            &backup.join(backup_path.as_str()),
            MAX_FILE_BYTES,
        )
        .map_err(map_secure)?;
        if !copied.sha256().eq_ignore_ascii_case(expected_sha256) {
            return Err(FilesystemBoundaryError::ObservationChanged);
        }
        Ok(self.observe_at(&backup, backup_root, backup_path)?.snapshot)
    }

    fn cleanup_workspace(
        &mut self,
        roots: &WorkspaceRoots,
        operation_id: &str,
        _recovery_generation_id: &str,
        retain_backup: bool,
    ) -> Result<(), FilesystemBoundaryError> {
        let workspace = self
            .active
            .get(operation_id)
            .ok_or(FilesystemBoundaryError::RootIdentityChanged)?;
        if workspace.roots != *roots {
            return Err(FilesystemBoundaryError::RootIdentityChanged);
        }
        #[cfg(unix)]
        {
            workspace.operation_pin.verify(&workspace.operation_root)?;
            workspace.staging_pin.verify(&workspace.staging)?;
            self.recovery_backups
                .get(_recovery_generation_id)
                .ok_or(FilesystemBoundaryError::RootIdentityChanged)?
                .pin
                .verify(&workspace.backup)?;
        }
        remove_generated_tree(&workspace.staging)?;
        if !retain_backup {
            remove_generated_tree(&workspace.backup)?;
            fs::remove_file(workspace.operation_root.join(WORKSPACE_MARKER))
                .map_err(|_| FilesystemBoundaryError::Io)?;
            fs::remove_dir(&workspace.operation_root).map_err(|_| FilesystemBoundaryError::Io)?;
        }
        self.active.remove(operation_id);
        if !retain_backup {
            self.recovery_backups.remove(_recovery_generation_id);
        }
        Ok(())
    }
}
