use super::validation::{is_g3m, target_key};
use super::*;
use crate::ToolOutput;
use deltamod_tools_runtime::{
    g3m_apply, g3m_merge, run_bounded_streaming_with_cancel_probe, OutputStream,
    RuntimeError as ToolRuntimeError, DEFAULT_TIMEOUT, MAX_OUTPUT_BYTES,
};

/// Groups merge patches by target, keeping selection order (low to high priority).
pub(super) fn g3m_groups(plan: &PatchPlan, platform: PatchPlatform) -> Vec<(String, Vec<&Patch>)> {
    let mut groups: Vec<(String, Vec<&Patch>)> = Vec::new();
    for patch in plan
        .patches
        .iter()
        .filter(|patch| is_g3m(patch.candidate.patch_type))
    {
        let target = &patch.candidate.mapped_target;
        let key = target_key(target, platform);
        match groups
            .iter_mut()
            .find(|(first, _)| target_key(first, platform) == key)
        {
            Some((_, members)) => members.push(patch),
            None => groups.push((target.clone(), vec![patch])),
        }
    }
    groups
}

/// A G3MTool result in a private scratch directory that is removed on drop.
pub(super) struct ProducedFile {
    _scratch: tempfile::TempDir,
    path: PathBuf,
    output: ToolOutput,
}

impl ProducedFile {
    pub(super) fn output(&self) -> &ToolOutput {
        &self.output
    }

    pub(super) fn copy_verified_to(
        &self,
        destination: &Path,
        max_bytes: u64,
    ) -> Result<VerifiedFile, SecurePathError> {
        let name = self.path.file_name().ok_or(SecurePathError::Unsafe)?;
        copy_relative_regular_file_verified(
            self._scratch.path(),
            Path::new(name),
            destination,
            max_bytes,
        )
    }
}

/// Copies the base file and every approved patch into a private scratch
/// directory, then runs G3MTool there. Nothing below the game root is written.
pub(super) fn run_g3m_group(
    runtime: &Runtime,
    tool: &ToolPath,
    patches: &[&Patch],
    cancelled: &impl Fn() -> bool,
) -> Result<ProducedFile, StagingError> {
    let first = patches.first().ok_or_else(invalid_request)?;
    let original = first.candidate.to.replace('\\', "/");
    let original = original.trim_start_matches("./").to_owned();
    let base = base_file(runtime, &first.candidate)?;
    let scratch = tempfile::Builder::new()
        .prefix("deltamod-g3m-")
        .tempdir()
        .map_err(StagingError::io)?;
    // G3MTool picks its readers by extension (.win/.ios, .xdelta/.g3mpatch).
    let data_extension = data_extension(&base.relative);
    let base_copy = scratch.path().join(format!("base.{data_extension}"));
    copy_relative_regular_file_verified(
        &base.root,
        &base.relative,
        &base_copy,
        MAX_STAGED_ARTIFACT_BYTES,
    )
    .map_err(|error| StagingError::from_secure(error, StagingErrorCode::InputChanged))?;

    let mut patch_copies = Vec::with_capacity(patches.len());
    for (index, patch) in patches.iter().enumerate() {
        let relative = checked_relative(&patch.candidate.patch).map_err(|_| invalid_request())?;
        if patch.candidate.mod_root.join(&relative) != patch.source {
            return Err(StagingError::new(
                StagingErrorCode::InputChanged,
                Some(PatchMechanism::G3m),
            ));
        }
        let extension = match patch.candidate.patch_type {
            PatchType::G3mPatch => "g3mpatch",
            _ => "xdelta",
        };
        let copy = scratch.path().join(format!("patch-{index:03}.{extension}"));
        let copied = copy_relative_regular_file_verified(
            &patch.candidate.mod_root,
            &relative,
            &copy,
            MAX_STAGED_ARTIFACT_BYTES,
        )
        .map_err(|error| StagingError::from_secure(error, StagingErrorCode::InputChanged))?;
        if copied.sha256() != patch.source_sha256 {
            return Err(StagingError::new(
                StagingErrorCode::InputChanged,
                Some(PatchMechanism::G3m),
            ));
        }
        patch_copies.push(copy);
    }

    let produced = scratch.path().join(format!("output.{data_extension}"));
    let spec = match patch_copies.as_slice() {
        [single] => g3m_apply(tool, scratch.path(), &base_copy, single, &produced),
        many => g3m_merge(tool, scratch.path(), &base_copy, many, &produced),
    };
    let captured = run_bounded_streaming_with_cancel_probe(
        &spec,
        DEFAULT_TIMEOUT,
        MAX_OUTPUT_BYTES,
        cancelled,
    )
    .map_err(|error| match error {
        ToolRuntimeError::Cancelled { .. } => StagingError::new(StagingErrorCode::Cancelled, None),
        ToolRuntimeError::Timeout { .. } => {
            StagingError::new(StagingErrorCode::ToolTimeout, Some(PatchMechanism::G3m))
        }
        _ => StagingError::new(StagingErrorCode::ToolFailed, Some(PatchMechanism::G3m)),
    })?;
    if !captured.status.success() {
        return Err(StagingError::for_target(
            StagingErrorCode::ToolFailed,
            PatchMechanism::G3m,
            &original,
        ));
    }
    let output = ToolOutput {
        chunks: captured
            .chunks
            .iter()
            .map(|chunk| {
                (
                    chunk.stream == OutputStream::Stderr,
                    String::from_utf8_lossy(&chunk.bytes).into_owned(),
                )
            })
            .collect(),
    };
    match fs::symlink_metadata(&produced) {
        Ok(metadata) if metadata.is_file() => {}
        _ => {
            return Err(StagingError::new(
                StagingErrorCode::InvalidOutput,
                Some(PatchMechanism::G3m),
            ))
        }
    }
    Ok(ProducedFile {
        _scratch: scratch,
        path: produced,
        output,
    })
}

fn data_extension(relative: &Path) -> &'static str {
    match relative
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("ios") => "ios",
        Some("unx") => "unx",
        Some("droid") => "droid",
        _ => "win",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_copy_never_overwrites_a_collision() {
        let scratch = tempfile::tempdir().unwrap();
        let produced_path = scratch.path().join("output.win");
        fs::write(&produced_path, b"produced").unwrap();
        let produced = ProducedFile {
            _scratch: scratch,
            path: produced_path,
            output: ToolOutput { chunks: vec![] },
        };
        let workspace = tempfile::tempdir().unwrap();
        let collision = workspace.path().join("artifact");
        fs::write(&collision, b"preserved").unwrap();
        assert!(produced
            .copy_verified_to(&collision, MAX_STAGED_ARTIFACT_BYTES)
            .is_err());
        assert_eq!(fs::read(&collision).unwrap(), b"preserved");

        let output = workspace.path().join("new-artifact");
        let copied = produced
            .copy_verified_to(&output, MAX_STAGED_ARTIFACT_BYTES)
            .unwrap();
        assert_eq!(fs::read(&output).unwrap(), b"produced");
        assert_eq!(copied.size(), 8);
    }
}
