use super::*;

impl Runtime {
    /// Legacy channel shape: `getInstallations` returns an array, not an envelope.
    pub fn legacy_installations(&self) -> Result<Value, RuntimeError> {
        let path = self.root.join("profiles").join("installations.json");
        if !path.is_file() {
            return Ok(json!([]));
        }
        let p: ProfileStore = load_json(&path)?;
        Ok(serde_json::to_value(
            p.installations.into_iter().take(256).collect::<Vec<_>>(),
        )?)
    }
    pub fn legacy_system_index(&self) -> Result<Value, RuntimeError> {
        let path = self.root.join("profiles").join("installations.json");
        if !path.is_file() {
            return Ok(json!(0));
        }
        let p: ProfileStore = load_json(&path)?;
        Ok(json!(p.current_index.unwrap_or(0)))
    }

    pub fn legacy_create_installation(
        &self,
        index: u32,
        source: &Path,
        name: String,
        copy_to_managed: bool,
        store: serde_json::Map<String, Value>,
    ) -> Result<bool, RuntimeError> {
        self.legacy_create(index, source, name, copy_to_managed, None, store)
    }

    /// Creates a managed installation holding a copy of one macOS application
    /// bundle (`<source>/<bundle>`) rather than the whole folder that contains it,
    /// which is often `/Applications`. Mods are then applied only to the copy.
    pub fn legacy_create_bundle_installation(
        &self,
        index: u32,
        source: &Path,
        bundle: &str,
        name: String,
        store: serde_json::Map<String, Value>,
    ) -> Result<bool, RuntimeError> {
        if !recovery::valid_bundle_name(bundle) {
            return Err(RuntimeError::Domain("invalid application bundle".into()));
        }
        self.legacy_create(index, source, name, true, Some(bundle), store)
    }

    fn legacy_create(
        &self,
        index: u32,
        source: &Path,
        name: String,
        copy_to_managed: bool,
        bundle: Option<&str>,
        mut store: serde_json::Map<String, Value>,
    ) -> Result<bool, RuntimeError> {
        let _lease = self.mutation_lease()?;
        let source = safe_directory(source)?;
        let profile = self.legacy_profile_path(index)?;
        if profile.exists() {
            return Err(RuntimeError::Domain(
                "installation profile already exists".into(),
            ));
        }
        fs::create_dir(&profile)?;
        let result = (|| {
            let game_path = if let Some(bundle) = bundle {
                let destination = profile.join("deltaruneInstall");
                let bundle_source = safe_directory(&source.join(bundle))?;
                self.copy_operation(
                    "legacy-bundle-create",
                    &bundle_source,
                    &destination.join(bundle),
                    None,
                )?;
                destination
            } else if copy_to_managed {
                let destination = profile.join("deltaruneInstall");
                self.copy_operation("legacy-installation-create", &source, &destination, None)?;
                destination
            } else {
                source.clone()
            };
            store.insert(
                "gamePath".into(),
                Value::String(game_path.to_string_lossy().into_owned()),
            );
            atomic_write_json(&profile.join("store.json"), &store, true)?;
            atomic_write_bytes(
                &profile.join("_cname"),
                valid_legacy_name(name)?.as_bytes(),
                false,
            )?;
            self.upsert_legacy_record(index, &store)?;
            Ok(true)
        })();
        if result.is_err() {
            let _ = self.remove_owned_directory(&profile);
        }
        result
    }

    pub fn legacy_store(&self, index: u32) -> Result<serde_json::Map<String, Value>, RuntimeError> {
        let profile = self.existing_legacy_profile(index)?;
        let value: Value = load_json(&profile.join("store.json"))?;
        value
            .as_object()
            .cloned()
            .ok_or_else(|| RuntimeError::Domain("invalid installation store".into()))
    }

    pub fn legacy_set_name(&self, index: u32, name: String) -> Result<bool, RuntimeError> {
        let profile = self.existing_legacy_profile(index)?;
        let name = valid_legacy_name(name)?;
        atomic_write_bytes(&profile.join("_cname"), name.as_bytes(), true)?;
        let path = self.legacy_profile_store_path();
        let mut profiles = self.load_legacy_profiles()?;
        let record = profiles
            .installations
            .iter_mut()
            .find(|record| record.index == Some(index))
            .ok_or_else(|| RuntimeError::Domain("installation profile not indexed".into()))?;
        record.name = Some(name);
        atomic_write_json(&path, &profiles, true)?;
        Ok(true)
    }

    pub fn legacy_remove_steam_integration(&self, index: u32) -> Result<bool, RuntimeError> {
        let profile = self.existing_legacy_profile(index)?;
        let mut store = self.legacy_store(index)?;
        if store.get("isSteam").and_then(Value::as_bool) != Some(true) {
            return Ok(false);
        }
        remove_legacy_steam_link(&store);
        store.insert("isSteam".into(), Value::Bool(false));
        store.insert("steamAppId".into(), Value::String(String::new()));
        atomic_write_json(&profile.join("store.json"), &store, true)?;
        self.upsert_legacy_record(index, &store)?;
        Ok(true)
    }

    pub fn legacy_change_system_index(&self, index: u32) -> Result<(), RuntimeError> {
        self.existing_legacy_profile(index)?;
        let path = self.legacy_profile_store_path();
        let mut profiles = self.load_legacy_profiles()?;
        if !profiles
            .installations
            .iter()
            .any(|record| record.index == Some(index))
        {
            return Err(RuntimeError::Domain(
                "installation profile not indexed".into(),
            ));
        }
        profiles.current_index = Some(index);
        atomic_write_json(&path, &profiles, true)?;
        Ok(())
    }

    pub fn legacy_reimport_installation(
        &self,
        index: u32,
        source: &Path,
        platform: String,
    ) -> Result<LegacyReimportResponse, RuntimeError> {
        let _lease = self.mutation_lease()?;
        let source = safe_directory(source)?;
        let profile = self.existing_legacy_profile(index)?;
        let store_path = profile.join("store.json");
        let default = profile.join("deltaruneInstall");
        let destination = if default.exists() {
            profile.join(format!(
                "deltaruneInstall-reimport-{}",
                self.next_operation_id()?
            ))
        } else {
            default
        };
        let operation =
            self.copy_operation("legacy-installation-reimport", &source, &destination, None)?;
        // The copy can take minutes. Snapshot only when publishing metadata so
        // profile changes completed during the copy survive success and rollback.
        let snapshot = (|| -> Result<_, RuntimeError> {
            let parent = store_path
                .parent()
                .ok_or_else(|| RuntimeError::Domain("invalid installation store".into()))?;
            let name = store_path
                .file_name()
                .ok_or_else(|| RuntimeError::Domain("invalid installation store".into()))?;
            let previous_store = read_relative_regular_file(
                parent,
                Path::new(name),
                deltamod_storage_domain::MAX_STORED_JSON_BYTES,
            )?;
            let previous_value: Value = parse_legacy_json(&previous_store)?;
            let store = previous_value
                .as_object()
                .cloned()
                .ok_or_else(|| RuntimeError::Domain("invalid installation store".into()))?;
            Ok((previous_store, store))
        })();
        let (previous_store, mut store) = match snapshot {
            Ok(snapshot) => snapshot,
            Err(error) => {
                let _ = self.remove_owned_directory(&destination);
                return Err(error);
            }
        };
        let update = (|| {
            store.insert(
                "gamePath".into(),
                Value::String(destination.to_string_lossy().into_owned()),
            );
            store.insert("gamePlatform".into(), Value::String(platform));
            store.insert("loadedDeltarune".into(), Value::Bool(true));
            atomic_write_json(&store_path, &store, true)?;
            self.upsert_legacy_record(index, &store)
        })();
        if let Err(error) = update {
            // Publishing the per-profile store can succeed before the registry write
            // fails. Restore it before removing the replacement it may reference.
            // If restoration fails too, retain the replacement so neither possible
            // store value points at files that this rollback has deleted.
            if atomic_write_bytes(&store_path, &previous_store, false).is_ok() {
                let _ = self.remove_owned_directory(&destination);
            }
            return Err(error);
        }
        Ok(LegacyReimportResponse {
            repaired: true,
            operation_id: operation.operation_id,
            destination,
        })
    }

    pub fn legacy_delete_installation(&self, index: u32) -> Result<bool, RuntimeError> {
        let _lease = self.mutation_lease()?;
        let profile = self.existing_legacy_profile(index)?;
        if let Ok(store) = self.legacy_store(index) {
            remove_legacy_steam_link(&store);
        }
        let operation_id = self.start("legacy-installation-delete")?;
        let _completion = OperationCompletion {
            runtime: self,
            id: operation_id,
        };
        let trash = self
            .root
            .join(".runtime-replacements")
            .join(format!("legacy-delete-{operation_id}"));
        self.ensure_owned_directory(trash.parent().expect("trash has parent"))?;
        self.require_missing(&trash)?;
        let journal = self.prepare(
            "legacy-profile-delete",
            None,
            Some(&profile),
            None,
            Some(&trash),
            None,
        )?;
        self.rename_owned_directory(&profile, &trash)?;
        let mut profiles = self.load_legacy_profiles()?;
        profiles
            .installations
            .retain(|record| record.index != Some(index));
        profiles.current_index = Some(0);
        if let Err(error) = atomic_write_json(&self.legacy_profile_store_path(), &profiles, true) {
            if self.rename_owned_directory(&trash, &profile).is_ok() {
                self.abort(operation_id, &journal);
            }
            return Err(error.into());
        }
        self.remove_owned_directory(&trash)?;
        self.finish_journal(&journal)?;
        self.complete_operation(operation_id);
        self.emit(ProgressEvent::Finished {
            operation_id,
            success: true,
            message: None,
        });
        Ok(true)
    }

    /// Resolves the configured game folder solely from a validated legacy index.
    ///
    /// Linked installations may live outside the application data root. The persisted
    /// renderer-independent path is therefore revalidated as an absolute, non-linked
    /// directory every time it crosses back into a native operation.
    pub fn legacy_game_folder(&self, index: u32) -> Result<PathBuf, RuntimeError> {
        let store = self.legacy_store(index)?;
        let path = store
            .get("gamePath")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| RuntimeError::Domain("installation game path is unavailable".into()))?;
        safe_directory(Path::new(path))
    }

    /// Resolves the managed folder solely from a validated legacy index.
    pub fn legacy_managed_folder(&self, index: u32) -> Result<PathBuf, RuntimeError> {
        let profile = self.existing_legacy_profile(index)?;
        let folder = profile.join("deltaruneInstall");
        let metadata = fs::symlink_metadata(&folder)?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err(RuntimeError::Domain(
                "managed installation folder is unavailable".into(),
            ));
        }
        let canonical = fs::canonicalize(folder)?;
        if !canonical.starts_with(&profile) {
            return Err(RuntimeError::Domain(
                "managed installation folder escaped profile".into(),
            ));
        }
        Ok(canonical)
    }

    pub fn legacy_profile_folder(&self, index: u32) -> Result<PathBuf, RuntimeError> {
        self.existing_legacy_profile(index)
    }
}
