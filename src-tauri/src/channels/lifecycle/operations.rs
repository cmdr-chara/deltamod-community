use super::*;

pub(super) fn execute_archive_update(
    state: &AppState,
    installation_id: &str,
    instance_id: &str,
    operation_id: &str,
    archive: &Path,
) -> Result<Value, String> {
    let store = open_store(state)?;
    let installed = store
        .manifest(installation_id)
        .map_err(|_| error::internal())?
        .and_then(|manifest| {
            manifest
                .records
                .into_iter()
                .find(|record| record.instance_id == instance_id)
        })
        .ok_or_else(|| error::invalid("lifecycle:updateMod"))?;
    let folder = installed_package_folder(&installed.files)?;
    let staging_parent = state.data_root.root.join("lifecycle-import-staging");
    let staged = stage_mod_archive(archive, &staging_parent, ArchiveLimits::default(), || false)
        .map_err(|_| "archive_invalid".to_owned())?;
    if contract_id("package", staged.package_id(), 256) != installed.mod_id {
        return Err("source_identity_mismatch".into());
    }
    staged
        .bind_identity(instance_id)
        .map_err(|_| "source_identity_mismatch".to_owned())?;
    let mut entries = package_files(staged.root(), staged.root())?;
    for entry in &mut entries {
        entry.source_relative = PathBuf::from(entry.relative.as_str());
        entry.relative =
            ValidatedRelativePath::parse(&format!("{folder}/{}", entry.relative.as_str()))
                .map_err(|_| error::internal())?;
    }
    if entries.is_empty() {
        return Err("archive_invalid".into());
    }
    let snapshot = ensure_package_snapshot(state, staged.root(), &entries)?;
    let root = library_root(state, installation_id)?;
    let workspace_root = library_workspace_root(state, installation_id);
    fs::create_dir_all(&workspace_root).map_err(|_| error::internal())?;
    let mut workspace =
        OsLifecycleWorkspace::open(root, workspace_root).map_err(|_| error::internal())?;
    workspace
        .register_artifact_tree_source(&snapshot.source_id, &snapshot.root)
        .map_err(|_| error::internal())?;
    let files = entries
        .into_iter()
        .map(|entry| InstallFilePlan {
            path_identity_key: lifecycle_path_identity_key(entry.relative.as_str()),
            expected_previous_sha256: None,
            path: entry.relative.clone(),
            sha256: entry.sha256,
            size_bytes: entry.size,
            source: StagingSource::ArtifactTree {
                source_id: snapshot.source_id.clone(),
                source_path: entry.relative,
            },
        })
        .collect::<Vec<_>>();
    let provider =
        local_artifact_provider(staged.package_id(), staged.version(), &snapshot.sha256)?;
    let request = OperationRequest::new(
        operation_id,
        operation_id,
        OperationIntent {
            installation_id: installation_id.into(),
            kind: LifecycleOperationKind::Update,
            mod_instance_id: Some(instance_id.into()),
            provider: Some(provider.clone()),
            archive_sha256: Some(snapshot.sha256.clone()),
            file_plan_fingerprint: Some(file_plan_fingerprint(&files)),
            profile_id: None,
        },
    )
    .map_err(|_| error::invalid("lifecycle:updateMod"))?;
    let plan = ValidatedInstallPlan::new(
        request,
        InstallMetadata {
            instance_id: instance_id.into(),
            mod_id: installed.mod_id.clone(),
            display_name: installed.display_name.clone(),
            version: staged.version().map(str::to_owned),
            provider,
            archive_sha256: Some(snapshot.sha256),
        },
        files,
    )
    .map_err(|_| error::invalid("lifecycle:updateMod"))?;
    let mut runtime = ReleaseARuntime::new(store);
    require_success(runtime.update(plan, identity(operation_id), &mut workspace))?;
    let scope = VerificationScope::new(installation_id, Some(instance_id.into()))
        .map_err(|_| error::internal())?;
    let report = runtime
        .verify_installation(&scope, &workspace)
        .map_err(|failure| failure.error.code.as_str().to_owned())?;
    Ok(json!({
        "ok": true,
        "cancelled": false,
        "operationId": operation_id,
        "verificationResult": serde_json::to_value(report.verification).map_err(|_| error::internal())?,
        "gameHealthReport": serde_json::to_value(report.health).map_err(|_| error::internal())?
    }))
}

pub(super) fn verify_mod(
    state: &AppState,
    installation_id: &str,
    instance_id: &str,
) -> Result<Value, String> {
    let root = library_root(state, installation_id)?;
    let workspace_root = library_workspace_root(state, installation_id);
    fs::create_dir_all(&workspace_root).map_err(|_| error::internal())?;
    let workspace =
        OsLifecycleWorkspace::open(root, workspace_root).map_err(|_| error::internal())?;
    let runtime = ReleaseARuntime::new(open_store(state)?);
    let scope = VerificationScope::new(installation_id, Some(instance_id.into()))
        .map_err(|_| error::invalid("lifecycle:verifyMod"))?;
    let report = runtime
        .verify_installation(&scope, &workspace)
        .map_err(|failure| failure.error.code.as_str().to_owned())?;
    Ok(json!({
        "verificationResult": serde_json::to_value(report.verification).map_err(|_| error::internal())?,
        "gameHealthReport": serde_json::to_value(report.health).map_err(|_| error::internal())?
    }))
}

pub(super) fn operation_status(state: &AppState, operation_id: &str) -> Result<Value, String> {
    let runtime = ReleaseARuntime::new(open_store(state)?);
    let status = runtime
        .operation_status(operation_id)
        .map_err(|failure| failure.error.code.as_str().to_owned())?;
    let Some(status) = status else {
        return Ok(Value::Null);
    };
    Ok(json!({
        "operation": serde_json::to_value(status.operation).map_err(|_| error::internal())?,
        "progress": serde_json::to_value(status.progress).map_err(|_| error::internal())?,
        "recoveryDisposition": status.recovery_disposition
    }))
}

pub(super) fn repair_mod(
    state: &AppState,
    installation_id: &str,
    instance_id: &str,
    operation_id: &str,
) -> Result<Value, String> {
    let store = open_store(state)?;
    let installed = store
        .manifest(installation_id)
        .map_err(|_| error::internal())?
        .and_then(|manifest| {
            manifest
                .records
                .into_iter()
                .find(|record| record.instance_id == instance_id)
        })
        .ok_or_else(|| error::invalid("lifecycle:repairMod"))?;
    let archive_sha256 = installed
        .archive_sha256
        .clone()
        .filter(|value| value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .ok_or_else(|| "recovery_unavailable".to_owned())?;
    let source = cached_snapshot(state, &archive_sha256)?;
    let root = library_root(state, installation_id)?;
    let workspace_root = library_workspace_root(state, installation_id);
    fs::create_dir_all(&workspace_root).map_err(|_| error::internal())?;
    let mut workspace =
        OsLifecycleWorkspace::open(root, workspace_root).map_err(|_| error::internal())?;
    workspace
        .register_artifact_tree_source(&source.source_id, &source.root)
        .map_err(|_| error::internal())?;
    let catalog = LocalRepairCatalog {
        source_id: source.source_id,
        archive_sha256: archive_sha256.clone(),
    };
    let request = OperationRequest::new(
        operation_id,
        operation_id,
        OperationIntent {
            installation_id: installation_id.into(),
            kind: LifecycleOperationKind::Repair,
            mod_instance_id: Some(instance_id.into()),
            provider: Some(installed.provider.clone()),
            archive_sha256: Some(archive_sha256),
            file_plan_fingerprint: Some(installed.file_plan_fingerprint.clone()),
            profile_id: None,
        },
    )
    .map_err(|_| error::invalid("lifecycle:repairMod"))?;
    let mut runtime = ReleaseARuntime::new(store);
    let plan = runtime
        .plan_repair(request, &workspace, &catalog)
        .map_err(|failure| failure.error.code.as_str().to_owned())?;
    match plan {
        RepairPlanDisposition::NotNeeded(report) => Ok(json!({
            "ok": true,
            "repaired": false,
            "operationId": operation_id,
            "verificationResult": serde_json::to_value(report.verification).map_err(|_| error::internal())?,
            "gameHealthReport": serde_json::to_value(report.health).map_err(|_| error::internal())?
        })),
        RepairPlanDisposition::Ready(plan) => {
            require_success(runtime.repair(*plan, identity(operation_id), &mut workspace))?;
            let scope = VerificationScope::new(installation_id, Some(instance_id.into()))
                .map_err(|_| error::internal())?;
            let report = runtime
                .verify_installation_with_sources(&scope, &workspace, &catalog)
                .map_err(|failure| failure.error.code.as_str().to_owned())?;
            Ok(json!({
                "ok": true,
                "repaired": true,
                "operationId": operation_id,
                "verificationResult": serde_json::to_value(report.verification).map_err(|_| error::internal())?,
                "gameHealthReport": serde_json::to_value(report.health).map_err(|_| error::internal())?
            }))
        }
    }
}

pub(super) fn restore_last_working_state(
    state: &AppState,
    installation_id: &str,
    operation_id: &str,
) -> Result<Value, String> {
    let root = library_root(state, installation_id)?;
    let workspace_root = library_workspace_root(state, installation_id);
    fs::create_dir_all(&workspace_root).map_err(|_| error::internal())?;
    let mut workspace =
        OsLifecycleWorkspace::open(root, workspace_root).map_err(|_| error::internal())?;
    let request = OperationRequest::new(
        operation_id,
        operation_id,
        OperationIntent {
            installation_id: installation_id.into(),
            kind: LifecycleOperationKind::Recover,
            mod_instance_id: None,
            provider: None,
            archive_sha256: None,
            file_plan_fingerprint: None,
            profile_id: None,
        },
    )
    .map_err(|_| error::invalid("lifecycle:restoreLastWorkingState"))?;
    let mut runtime = ReleaseARuntime::new(open_store(state)?);
    require_success(runtime.restore_last_working_state(
        request,
        identity(operation_id),
        &mut workspace,
    ))?;
    Ok(json!({"ok": true, "operationId": operation_id}))
}

pub(super) fn uninstall_mod(
    state: &AppState,
    installation_id: &str,
    instance_id: &str,
    operation_id: &str,
) -> Result<Value, String> {
    let store = open_store(state)?;
    let manifest = store
        .manifest(installation_id)
        .map_err(|_| error::internal())?
        .ok_or_else(|| error::invalid("lifecycle:uninstallMod"))?;
    let installed = manifest
        .records
        .iter()
        .find(|record| record.instance_id == instance_id)
        .cloned()
        .ok_or_else(|| error::invalid("lifecycle:uninstallMod"))?;
    let root = library_root(state, installation_id)?;
    let workspace_root = library_workspace_root(state, installation_id);
    fs::create_dir_all(&workspace_root).map_err(|_| error::internal())?;
    let mut workspace =
        OsLifecycleWorkspace::open(root.clone(), workspace_root).map_err(|_| error::internal())?;
    let request = OperationRequest::new(
        operation_id,
        operation_id,
        OperationIntent {
            installation_id: installation_id.into(),
            kind: LifecycleOperationKind::Uninstall,
            mod_instance_id: Some(instance_id.into()),
            provider: None,
            archive_sha256: None,
            file_plan_fingerprint: None,
            profile_id: None,
        },
    )
    .map_err(|_| error::invalid("lifecycle:uninstallMod"))?;
    let plan = ValidatedUninstallPlan::new(request)
        .map_err(|_| error::invalid("lifecycle:uninstallMod"))?;
    let mut runtime = ReleaseARuntime::new(store);
    require_success(runtime.uninstall(plan, identity(operation_id), &mut workspace))?;
    remove_empty_package_directories(&root, &installed.files)?;
    Ok(json!({"ok": true, "operationId": operation_id}))
}
