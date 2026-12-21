/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use allocative::Allocative;
use buck2_artifact::artifact::artifact_dyn::ArtifactDyn;
use buck2_artifact::artifact::artifact_path::BuildArtifactPathRef;
use buck2_artifact::artifact::artifact_type::Artifact;
use buck2_artifact::artifact::artifact_type::BaseArtifactKind;
use buck2_artifact::artifact::artifact_type::OutputArtifact;
use buck2_artifact::artifact::build_artifact::BuildArtifact;
use buck2_build_api::actions::ActionExecutionCtx;
use buck2_build_api::artifact_groups::ArtifactGroup;
use buck2_build_api::artifact_groups::ArtifactGroupValues;
use buck2_build_api::interpreter::rule_defs::artifact::starlark_artifact_like::ArtifactOrOutputArtifact;
use buck2_build_api::interpreter::rule_defs::artifact::starlark_output_artifact::StarlarkOutputArtifactView;
use buck2_build_api::interpreter::rule_defs::cmd_args::ArtifactPathMapper;
use buck2_build_api::interpreter::rule_defs::cmd_args::MappedArtifactPathResolver;
use buck2_build_api::interpreter::rule_defs::cmd_args::SimpleCommandLineArtifactVisitor;
use buck2_core::content_hash::ContentBasedPathHash;
use buck2_core::fs::buck_out_path::BuildArtifactPath;
use buck2_core::fs::project_rel_path::ProjectRelativePath;
use buck2_core::fs::project_rel_path::ProjectRelativePathBuf;
use buck2_error::BuckErrorOptionContext;
use buck2_execute::execute::request::CommandExecutionOutput;
use buck2_execute::execute::request::CommandExecutionPaths;
use buck2_execute::execute::request::MappedCommandInput;
use buck2_hash::BuckFixedInsertionMap;
use buck2_hash::BuckMutInsertionMap;
use buck2_hash::index_map::Entry;
use dupe::Dupe;
use pagable::Pagable;
use starlark::values::UnpackValue;
use starlark::values::ValueOf;
use starlark::values::list_or_tuple::StarlarkListOrTuple;
use starlark::values::string::StarlarkStr;

pub(crate) type ArtifactPaths<'v> = ValueOf<
    'v,
    StarlarkListOrTuple<
        'v,
        (
            <ArtifactOrOutputArtifact<'v> as UnpackValue<'v>>::Type,
            StarlarkStr,
        ),
    >,
>;

#[derive(Debug, buck2_error::Error)]
#[buck2(tag = Input)]
pub(crate) enum MappedRunError {
    #[error("`working_directory` requires `artifact_paths`")]
    WorkingDirectoryRequiresMapping,
    #[error("Invalid `{parameter}` path `{path}`: expected a normalized relative path")]
    InvalidPath {
        parameter: &'static str,
        path: String,
    },
    #[error("`artifact_paths` requires a nonempty path for each artifact")]
    EmptyArtifactPath,
    #[error("`artifact_paths` cannot be used with `{0}`")]
    Unsupported(&'static str),
    #[error("Duplicate `artifact_paths` entry for artifact `{0}`")]
    DuplicateArtifact(String),
    #[error("`artifact_paths` entry for `{0}` must name an output of this action")]
    NotAnOutput(String),
    #[error(
        "`artifact_paths` cannot map projected output `{0}`; map and use the whole output artifact"
    )]
    ProjectedOutput(String),
    #[error("Missing `artifact_paths` entry for artifact `{0}`")]
    MissingArtifact(String),
    #[error("Unreferenced `artifact_paths` entry for input artifact `{0}`")]
    UnreferencedInput(String),
}

#[derive(Debug, Allocative, Pagable)]
pub(crate) struct MappedRunLayout {
    pub(crate) working_directory: ProjectRelativePathBuf,
    pub(crate) outputs: BuckFixedInsertionMap<BuildArtifactPath, ProjectRelativePathBuf>,
    inputs: BuckFixedInsertionMap<Artifact, ProjectRelativePathBuf>,
}

impl MappedRunLayout {
    pub(crate) fn new<'v>(
        artifact_paths: ArtifactPaths<'v>,
        working_directory: &str,
        artifacts: &SimpleCommandLineArtifactVisitor<'v>,
    ) -> buck2_error::Result<Self> {
        let working_directory = parse_path("working_directory", working_directory)?;
        let mut inputs = BuckMutInsertionMap::with_capacity(artifacts.inputs.len());
        let mut outputs = BuckMutInsertionMap::with_capacity(artifacts.declared_outputs.len());

        for entry in artifact_paths.try_items::<(ArtifactOrOutputArtifact<'v>, &str)>() {
            let (artifact, path) = entry?;
            if path.is_empty() {
                return Err(MappedRunError::EmptyArtifactPath.into());
            }
            let path = parse_path("artifact_paths", path)?;
            match artifact {
                ArtifactOrOutputArtifact::Artifact(artifact) => {
                    let artifact = artifact.as_input_artifact_like().get_bound_artifact()?;
                    match inputs.entry(artifact) {
                        Entry::Occupied(entry) => {
                            return Err(
                                MappedRunError::DuplicateArtifact(entry.key().to_string()).into()
                            );
                        }
                        Entry::Vacant(entry) => entry.insert(path),
                    };
                }
                ArtifactOrOutputArtifact::OutputArtifact(artifact) => {
                    let StarlarkOutputArtifactView::Unfrozen(output) = artifact else {
                        return Err(MappedRunError::NotAnOutput(artifact.to_string()).into());
                    };
                    let output = output.artifact();
                    if !artifacts.declared_outputs.contains(&output) {
                        return Err(MappedRunError::NotAnOutput(output.to_string()).into());
                    }
                    match outputs.entry(output_key(&output)?.dupe()) {
                        Entry::Occupied(_) => {
                            return Err(
                                MappedRunError::DuplicateArtifact(output.to_string()).into()
                            );
                        }
                        Entry::Vacant(entry) => entry.insert(path),
                    };
                }
            }
        }

        let mut all_inputs_known = true;
        for group in &artifacts.inputs {
            match group {
                ArtifactGroup::Artifact(artifact) => {
                    if !inputs.contains_key(artifact) {
                        return Err(MappedRunError::MissingArtifact(artifact.to_string()).into());
                    }
                }
                ArtifactGroup::TransitiveSetProjection(_) | ArtifactGroup::Promise(_) => {
                    all_inputs_known = false;
                }
            }
        }
        if all_inputs_known && inputs.len() != artifacts.inputs.len() {
            for artifact in inputs.keys() {
                if !artifacts
                    .inputs
                    .contains(&ArtifactGroup::Artifact(artifact.dupe()))
                {
                    return Err(MappedRunError::UnreferencedInput(artifact.to_string()).into());
                }
            }
        }
        for output in &artifacts.declared_outputs {
            if !outputs.contains_key(&*output_key(output)?) {
                return Err(MappedRunError::MissingArtifact(output.to_string()).into());
            }
        }
        Ok(Self {
            working_directory,
            inputs: inputs.freeze(),
            outputs: outputs.freeze(),
        })
    }

    pub(crate) fn execution_paths<'a>(
        &self,
        ctx: &dyn ActionExecutionCtx,
        groups: impl Iterator<Item = &'a ArtifactGroup>,
        outputs: &[BuildArtifact],
    ) -> buck2_error::Result<CommandExecutionPaths> {
        let executor_fs = ctx.executor_fs();
        let fs = executor_fs.fs();
        let mut seen = vec![false; self.inputs.len()];
        let mut inputs = Vec::with_capacity(seen.len());
        let groups = groups.map(|group| ctx.artifact_values(group));
        for (artifact, value) in ArtifactGroupValues::iter_many(groups) {
            let (index, _, path) = self
                .inputs
                .get_full(artifact)
                .ok_or_else(|| MappedRunError::MissingArtifact(artifact.to_string()))?;
            if std::mem::replace(&mut seen[index], true) {
                continue;
            }
            let hash = artifact
                .path_resolution_requires_artifact_value()
                .then(|| value.content_based_path_hash());
            inputs.push(MappedCommandInput {
                path: path.clone(),
                source: artifact.resolve_path(fs, hash.as_ref())?,
                value: value.dupe(),
                requires_materialization: artifact.requires_materialization(fs),
            });
        }
        if inputs.len() != seen.len() {
            for (artifact, seen) in self.inputs.keys().zip(seen) {
                if !seen {
                    return Err(MappedRunError::UnreferencedInput(artifact.to_string()).into());
                }
            }
        }
        let outputs = outputs
            .iter()
            .map(|artifact| {
                let path = artifact.get_path();
                let mapped = self
                    .outputs
                    .get(path)
                    .internal_error("Missing mapped output after registration")?;
                Ok((
                    CommandExecutionOutput::BuildArtifact {
                        path: path.dupe(),
                        output_type: artifact.output_type(),
                    },
                    mapped.clone(),
                ))
            })
            .collect::<buck2_error::Result<Vec<_>>>()?;
        CommandExecutionPaths::new_mapped(
            inputs,
            outputs,
            self.working_directory.clone(),
            ctx.digest_config(),
            Some(&ctx.run_action_knobs().action_paths_interner),
        )
    }
}

impl ArtifactPathMapper for MappedRunLayout {
    fn get(&self, _artifact: &Artifact) -> Option<&ContentBasedPathHash> {
        None
    }

    fn mapped_resolver(&self) -> Option<&dyn MappedArtifactPathResolver> {
        Some(self)
    }
}

impl MappedArtifactPathResolver for MappedRunLayout {
    fn working_directory(&self) -> &ProjectRelativePath {
        &self.working_directory
    }

    fn resolve(
        &self,
        artifact: &Artifact,
        is_output: bool,
    ) -> buck2_error::Result<&ProjectRelativePath> {
        let path = if is_output {
            match artifact.as_parts() {
                (BaseArtifactKind::Build(build), projected) if projected.is_empty() => {
                    self.outputs.get(build.get_path())
                }
                _ => None,
            }
        } else {
            self.inputs.get(artifact)
        };
        path.map(|path| &**path)
            .ok_or_else(|| MappedRunError::MissingArtifact(artifact.to_string()).into())
    }
}

fn output_key<'a>(output: &'a OutputArtifact<'_>) -> buck2_error::Result<BuildArtifactPathRef<'a>> {
    let path = output.get_path();
    if !path.projected_path.is_empty() {
        return Err(MappedRunError::ProjectedOutput(output.to_string()).into());
    }
    path.base_path
        .left()
        .internal_error("Expected a build output")
}

fn parse_path(parameter: &'static str, path: &str) -> buck2_error::Result<ProjectRelativePathBuf> {
    // Drive prefixes and alternate data streams must not become filesystem paths on Windows.
    let invalid_path = || MappedRunError::InvalidPath {
        parameter,
        path: path.to_owned(),
    };
    if path.contains([':', '\0']) {
        return Err(invalid_path().into());
    }
    Ok(ProjectRelativePath::new(path)
        .map_err(|_| invalid_path())?
        .to_owned())
}
