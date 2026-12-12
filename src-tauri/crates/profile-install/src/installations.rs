// SPDX-FileCopyrightText: 2026 cmdr-chara
// SPDX-License-Identifier: EUPL-1.2

use super::*;

impl Runtime {
    pub fn list_installations(&self) -> Result<InstallationListResponse, RuntimeError> {
        Ok(self.state()?.into())
    }
    pub fn create_installation(
        &self,
        source: &Path,
        name: String,
        platform: GamePlatform,
        ownership: Ownership,
    ) -> Result<OperationResponse, RuntimeError> {
        let _lease = self.mutation_lease()?;
        let source = safe_directory(source)?;
        let state = self.state()?;
        let id = allocate_installation_id(
            &source,
            platform,
            &state.installations.iter().map(|x| x.id.clone()).collect(),
        );
        let destination = self.root.join("installations").join(id.0.clone());
        let installation = Installation {
            id,
            name: valid_name(name)?,
            edition: Edition::Original,
            platform,
            source: source.clone(),
            install_path: if ownership == Ownership::LinkedExternal {
                source.clone()
            } else {
                destination.clone()
            },
            ownership,
        };
        if ownership == Ownership::LinkedExternal {
            let operation_id = self.start("installation-link")?;
            let _completion = OperationCompletion {
                runtime: self,
                id: operation_id,
            };
            self.persist_added(installation)?;
            self.complete_operation(operation_id);
            self.emit(ProgressEvent::Finished {
                operation_id,
                success: true,
                message: None,
            });
            return Ok(OperationResponse {
                operation_id,
                accepted: true,
            });
        }
        self.copy_operation(
            "installation-create",
            &source,
            &destination,
            Some(installation),
        )
    }
    pub fn copy_installation(
        &self,
        id: &InstallationId,
        name: String,
    ) -> Result<OperationResponse, RuntimeError> {
        let _lease = self.mutation_lease()?;
        let source_installation = self.find(id)?;
        let state = self.state()?;
        let new_id = allocate_installation_id(
            &source_installation.install_path,
            source_installation.platform,
            &state.installations.iter().map(|x| x.id.clone()).collect(),
        );
        let destination = self.root.join("installations").join(&new_id.0);
        let installation = Installation {
            id: new_id,
            name: valid_name(name)?,
            edition: source_installation.edition,
            platform: source_installation.platform,
            source: source_installation.install_path.clone(),
            install_path: destination.clone(),
            ownership: Ownership::ManagedCopy,
        };
        self.copy_operation(
            "installation-copy",
            &source_installation.install_path,
            &destination,
            Some(installation),
        )
    }
    pub fn reimport_installation(
        &self,
        id: &InstallationId,
    ) -> Result<OperationResponse, RuntimeError> {
        let _lease = self.mutation_lease()?;
        let i = self.find(id)?;
        if i.ownership != Ownership::ManagedCopy {
            return Err(RuntimeError::Domain(
                "linked installations cannot be reimported in place".into(),
            ));
        }
        let source = i.source.clone();
        let destination = i.install_path.clone();
        self.copy_operation("installation-reimport", &source, &destination, Some(i))
    }
    pub fn repair_installation(
        &self,
        id: &InstallationId,
    ) -> Result<OperationResponse, RuntimeError> {
        let _lease = self.mutation_lease()?;
        let i = self.find(id)?;
        if i.ownership != Ownership::ManagedCopy {
            return Err(RuntimeError::Domain(
                "linked installations cannot be repaired in place".into(),
            ));
        }
        let source = i.source.clone();
        let destination = i.install_path.clone();
        self.copy_operation("installation-repair", &source, &destination, Some(i))
    }
    pub fn delete_installation(
        &self,
        id: &InstallationId,
        delete_files: bool,
    ) -> Result<OperationResponse, RuntimeError> {
        let _lease = self.mutation_lease()?;
        let mut state = self.state()?;
        let i = state
            .installations
            .iter()
            .find(|x| &x.id == id)
            .cloned()
            .ok_or_else(|| RuntimeError::Domain("installation not found".into()))?;
        let operation_id = self.start("installation-delete")?;
        let _completion = OperationCompletion {
            runtime: self,
            id: operation_id,
        };
        let mut pending = None;
        if delete_files && i.ownership == Ownership::ManagedCopy {
            self.validate_copy_destination("installation-create", &i.install_path)?;
            let trash = self
                .root
                .join(".runtime-replacements")
                .join(format!("delete-{operation_id}"));
            self.ensure_owned_directory(trash.parent().expect("quarantine parent"))?;
            self.require_missing(&trash)?;
            let journal = self.prepare(
                "installation-delete",
                None,
                Some(&i.install_path),
                None,
                Some(&trash),
                None,
            )?;
            self.begin_commit(operation_id)?;
            if self.owned_directory_exists(&i.install_path)? {
                self.rename_owned_directory(&i.install_path, &trash)?;
            }
            pending = Some((journal, trash));
        }
        state.installations.retain(|x| &x.id != id);
        if state.selected_id.as_ref() == Some(id) {
            state.selected_id = None;
        }
        if let Err(error) = self.save_state(&state) {
            if let Some((journal, trash)) = &pending {
                if self.owned_directory_exists(trash)?
                    && self.rename_owned_directory(trash, &i.install_path).is_ok()
                {
                    self.abort(operation_id, journal);
                }
            }
            return Err(error);
        }
        if let Some((journal, trash)) = pending {
            self.remove_owned_directory(&trash)?;
            self.finish_journal(&journal)?;
        }
        self.complete_operation(operation_id);
        Ok(OperationResponse {
            operation_id,
            accepted: true,
        })
    }
    pub fn set_name(
        &self,
        id: &InstallationId,
        name: String,
    ) -> Result<InstallationResponse, RuntimeError> {
        let mut s = self.state()?;
        let i = s
            .installations
            .iter_mut()
            .find(|x| &x.id == id)
            .ok_or_else(|| RuntimeError::Domain("installation not found".into()))?;
        i.name = valid_name(name)?;
        let out = i.clone();
        self.save_state(&s)?;
        Ok(InstallationResponse { installation: out })
    }
    pub fn set_edition(
        &self,
        id: &InstallationId,
        edition: Edition,
    ) -> Result<InstallationResponse, RuntimeError> {
        let mut s = self.state()?;
        let i = s
            .installations
            .iter_mut()
            .find(|x| &x.id == id)
            .ok_or_else(|| RuntimeError::Domain("installation not found".into()))?;
        i.edition = edition;
        let out = i.clone();
        self.save_state(&s)?;
        Ok(InstallationResponse { installation: out })
    }
    pub fn select(
        &self,
        id: Option<&InstallationId>,
    ) -> Result<InstallationListResponse, RuntimeError> {
        let mut s = self.state()?;
        if let Some(id) = id {
            self.find(id)?;
        }
        s.selected_id = id.cloned();
        self.save_state(&s)?;
        Ok(s.into())
    }
}
