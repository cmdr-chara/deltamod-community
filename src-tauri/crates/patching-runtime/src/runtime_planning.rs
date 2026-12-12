use super::*;
use std::path::Component;

impl Runtime {
    pub fn check_required_files(
        &self,
        mods: &[(String, Vec<RequiredFile>)],
    ) -> Result<BTreeMap<String, Compatibility>, Error> {
        require_directory(&self.game_root, Error::GameUnavailable)?;
        let mut cache = load_hash_cache(&self.hash_cache_path);
        let mut dirty = false;
        let mut results = BTreeMap::new();
        let reference_roots = if self.platform == PatchPlatform::Darwin {
            let ids = mods.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>();
            selection::available_roots(self, &ids).unwrap_or_default()
        } else {
            HashMap::new()
        };
        for (id, required) in mods {
            // Hash-only callers need not have a stored packet. When one exists,
            // use its metadata-only plan to distinguish reference-backed merge
            // targets from overrides and unrelated native required files.
            // Packet validity is independently enforced before staging/launch.
            let mut reference_patches = Vec::new();
            if let Some(Some(root)) = reference_roots.get(id) {
                if selection::append_packet(self, id, root, &mut reference_patches).is_err() {
                    reference_patches.clear();
                }
            }
            let mut different = Vec::new();
            let mut invalid_reason = None;
            for item in required {
                let Some(relative) = item.file.as_deref() else {
                    invalid_reason = Some("Invalid neededFiles entry.".to_owned());
                    break;
                };
                let Some(expected) = item.checksum.as_deref() else {
                    invalid_reason = Some("Invalid neededFiles entry.".to_owned());
                    break;
                };
                if !valid_sha256(expected) {
                    invalid_reason = Some("Invalid neededFiles checksum.".to_owned());
                    break;
                }
                let mapped = self.definition.map_patch_target(relative);
                let relative_path = match mapped
                    .and_then(|value| checked_relative(&value).map_err(|_| Error::InvalidTarget))
                {
                    Ok(path) => path,
                    Err(_) => {
                        invalid_reason = Some(format!("Unsafe required game file: {relative}"));
                        break;
                    }
                };
                let base_candidate = |patch_type: PatchType| {
                    reference_patches.iter().find(|candidate| {
                        candidate.patch_type == patch_type
                            && staging::target_requires_reference(
                                Path::new(&relative.replace('\\', "/")),
                                &relative_path,
                            )
                            && normalized_hash_key(
                                Path::new(&candidate.mapped_target),
                                self.platform,
                            ) == normalized_hash_key(&relative_path, self.platform)
                    })
                };
                // An xdelta patch always needs the reference base, so prefer it
                // over a g3mpatch candidate that could fall back to the
                // platform's own data file.
                let base = base_candidate(PatchType::Xdelta)
                    .or_else(|| base_candidate(PatchType::G3mPatch))
                    .map(|candidate| staging::base_file(self, candidate));
                let (hash_root, hash_relative) = match base {
                    Some(Ok(base)) => {
                        if matches!(base.source, staging::BaseSource::NativeFallback) {
                            // A g3mpatch applied to the platform's own data
                            // file: the declared checksum names the original
                            // layout's bytes, which this file does not share,
                            // so the entry cannot be verified here. G3MTool
                            // validates the patch against the base instead.
                            continue;
                        }
                        (base.root, base.relative)
                    }
                    Some(Err(error)) => {
                        invalid_reason = Some(error.to_string());
                        break;
                    }
                    None => (self.game_root.clone(), relative_path),
                };
                let relative_key = normalized_hash_key(&hash_relative, self.platform);
                let key = if hash_root == self.game_root {
                    relative_key
                } else {
                    // Native precalculation and reference checks must never
                    // share entries, even for identical relative spellings.
                    format!(
                        "reference/{}/{relative_key}",
                        sha2_digest(hash_root.as_os_str().as_encoded_bytes())
                    )
                };
                let hashed =
                    match deltamod_hash_worker::relative_file_signature(&hash_root, &hash_relative)
                    {
                        Ok(signature) => {
                            if let Some(entry) = cache.entries.get(&key).filter(|entry| {
                                entry.signature == signature && valid_sha256(&entry.sha256)
                            }) {
                                entry.sha256.clone()
                            } else {
                                match deltamod_hash_worker::hash_relative_file(
                                    &hash_root,
                                    &hash_relative,
                                ) {
                                    Ok((hashed_signature, sha256)) => {
                                        cache.entries.insert(
                                            key,
                                            HashEntry {
                                                signature: hashed_signature,
                                                sha256: sha256.clone(),
                                            },
                                        );
                                        dirty = true;
                                        sha256
                                    }
                                    Err(_) => {
                                        invalid_reason = Some(format!(
                                            "Required game file is missing or unsafe: {relative}"
                                        ));
                                        break;
                                    }
                                }
                            }
                        }
                        Err(_) => {
                            invalid_reason = Some(format!(
                                "Required game file is missing or unsafe: {relative}"
                            ));
                            break;
                        }
                    };
                if !hashed.eq_ignore_ascii_case(expected) {
                    different.push(relative.to_owned());
                }
            }
            let reason = invalid_reason.unwrap_or_else(|| {
                if different.is_empty() {
                    String::new()
                } else {
                    format!(
                        "Mismatching hashes for files: {}",
                        different
                            .iter()
                            .map(|file| format!("\"{file}\""))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                }
            });
            results.insert(
                id.clone(),
                Compatibility {
                    is_incompatible: !reason.is_empty(),
                    incompatibility_reason: reason,
                    hash_different_files: different,
                },
            );
        }
        if dirty {
            atomic_hash_cache_json(&self.hash_cache_path, &cache)
                .map_err(|error| Error::Hash(error.to_string()))?;
        }
        Ok(results)
    }

    /// Returns legacy `__deltaID.json` objects and clears their `new` marker only
    /// after a successful commit, matching the Electron `finishedPatch` payload.
    pub fn mark_selected_patched(&self, selected: &[String]) -> Result<Vec<Value>, Error> {
        let selected_roots = selection::resolve(self, selected)?;
        for (id, root) in selected_roots {
            let path = root.join("__deltaID.json");
            let mut value = read_bounded_json(&path)?;
            if value.get("uniqueId").and_then(Value::as_str) != Some(id.as_str()) {
                return Err(Error::SelectionUnavailable);
            }
            value["new"] = Value::Bool(false);
            atomic_json(&path, &value)?;
        }
        let mut result = Vec::new();
        for entry in fs::read_dir(&self.mod_root)?.take(selection::MAX_STORE_ENTRIES) {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let Ok(value) = read_bounded_json(&entry.path().join("__deltaID.json")) else {
                continue;
            };
            if value.get("uniqueId").and_then(Value::as_str).is_some() {
                result.push(value);
            }
        }
        Ok(result)
    }

    pub fn build_plan(&self, selected: &[String]) -> Result<PatchPlan, Error> {
        self.build_plan_from_candidates(self.selection_candidates(selected)?, true)
    }

    pub(super) fn selection_candidates(
        &self,
        selected: &[String],
    ) -> Result<Vec<PatchCandidate>, Error> {
        require_directory(&self.game_root, Error::GameUnavailable)?;
        let mut candidates = Vec::new();
        for (id, root) in selection::resolve(self, selected)? {
            selection::append_packet(self, &id, &root, &mut candidates)?;
        }
        Ok(candidates)
    }

    /// Metadata-only capability check for a packet already enumerated by the native
    /// catalogue. This is not an executable plan or a game-version/hash approval.
    pub fn packet_staging_readiness(&self, folder: &str) -> Result<(), StagingError> {
        let relative = Path::new(folder);
        if folder.contains(['/', '\\'])
            || relative.components().count() != 1
            || !matches!(relative.components().next(), Some(Component::Normal(_)))
        {
            return Err(staging::invalid_request());
        }
        let mut candidates = Vec::new();
        selection::append_packet(
            self,
            "catalogue",
            &self.mod_root.join(relative),
            &mut candidates,
        )
        .map_err(staging::runtime_error)?;
        staging::validate_mechanisms(self, &candidates)
    }

    pub(super) fn build_plan_from_candidates(
        &self,
        candidates: Vec<PatchCandidate>,
        snapshot_csx_resources: bool,
    ) -> Result<PatchPlan, Error> {
        // Approve every source and target before reading any patch body. A forged
        // filename must not cause an unbounded read or a blocking FIFO open.
        let request = PatchPlanRequest {
            game_root: self.game_root.clone(),
            platform: self.platform,
            patches: candidates,
        };
        let approval =
            validate_patch_plan(&request).map_err(|error| Error::Plan(error.to_string()))?;
        let mut patches = Vec::with_capacity(request.patches.len());
        let mut remaining_bytes = MAX_STAGED_TOTAL_BYTES;
        for candidate in request.patches {
            let relative = checked_relative(&candidate.patch).map_err(|_| Error::InvalidTarget)?;
            let inspected = inspect_relative_regular_file(
                &candidate.mod_root,
                &relative,
                MAX_STAGED_ARTIFACT_BYTES.min(remaining_bytes),
            )
            .map_err(|error| Error::Plan(error.to_string()))?;
            remaining_bytes -= inspected.size();
            patches.push(Patch {
                source: candidate.mod_root.join(&relative),
                source_sha256: inspected.sha256().to_owned(),
                mod_tree_sha256: (candidate.patch_type == PatchType::Csx && snapshot_csx_resources)
                    .then(|| tree_sha256(&candidate.mod_root))
                    .transpose()?,
                target: self.game_root.join(
                    checked_relative(&candidate.mapped_target).map_err(|_| Error::InvalidTarget)?,
                ),
                candidate,
            });
        }
        Ok(PatchPlan {
            game_root: self.game_root.clone(),
            patches,
            operation_count: approval.operation_count,
        })
    }

    pub fn check_selected_legacy_mods(&self, selected: &[String]) -> Result<(), Error> {
        let mut requirements = Vec::new();
        let mut names = BTreeMap::new();
        for (id, root) in selection::resolve(self, selected)? {
            let name = read_mod_name(&root).unwrap_or_else(|| id.to_owned());
            let required =
                read_legacy_required_files(&root).map_err(|reason| Error::IncompatibleMod {
                    mod_name: name.clone(),
                    reason,
                })?;
            names.insert(id.to_owned(), name);
            requirements.push((id.to_owned(), required));
        }
        for (id, compatibility) in self.check_required_files(&requirements)? {
            if compatibility.is_incompatible {
                return Err(Error::IncompatibleMod {
                    mod_name: names.remove(&id).unwrap_or(id),
                    reason: compatibility.incompatibility_reason,
                });
            }
        }
        Ok(())
    }

    pub fn restore(&self) -> Result<(), Error> {
        restore_existing(&self.game_root)
    }
}
