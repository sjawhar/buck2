/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use buck2_common::file_ops::metadata::TrackedFileDigest;
use buck2_core::fs::project_rel_path::ProjectRelativePath;
use buck2_core::fs::project_rel_path::ProjectRelativePathBuf;
use buck2_directory::directory::dashmap_directory_interner::DashMapDirectoryInterner;
use buck2_directory::directory::directory_iterator::DirectoryIterator;
use buck2_directory::directory::directory_iterator::DirectoryIteratorPathStack;
use buck2_directory::directory::entry::DirectoryEntry;
use buck2_error::buck2_error;
use buck2_error::internal_error;
use buck2_fs::paths::forward_rel_path::ForwardRelativePath;
use buck2_fs::paths::forward_rel_path::ForwardRelativePathBuf;
use buck2_hash::BuckMutSet;
use dupe::Dupe;

use super::CommandExecutionOutput;
use super::CommandExecutionPaths;
use super::CommandOutputPath;
use super::OutputCreationBehavior;
use super::ResolvedCommandExecutionOutput;
use crate::artifact_value::ArtifactValue;
use crate::digest_config::DigestConfig;
use crate::directory::ActionDirectory;
use crate::directory::ActionDirectoryBuilder;
use crate::directory::ActionDirectoryEntry;
use crate::directory::ActionDirectoryMember;

pub struct MappedCommandInput {
    /// Relative to the action's working directory.
    pub path: ProjectRelativePathBuf,
    /// Where the unrelocated artifact can be read.
    pub source: ProjectRelativePathBuf,
    pub value: ArtifactValue,
    pub requires_materialization: bool,
}

pub(super) struct MappedCommandLayout {
    inputs: Vec<MappedCommandInput>,
    working_directory: ProjectRelativePathBuf,
}

impl CommandExecutionPaths {
    /// Builds an input tree at action paths while retaining the original paths for disk I/O.
    pub fn new_mapped(
        mut inputs: Vec<MappedCommandInput>,
        mut outputs: Vec<(CommandExecutionOutput, ProjectRelativePathBuf)>,
        working_directory: ProjectRelativePathBuf,
        digest_config: DigestConfig,
        interner: Option<&DashMapDirectoryInterner<ActionDirectoryMember, TrackedFileDigest>>,
    ) -> buck2_error::Result<Self> {
        validate_mapped_paths(
            inputs
                .iter()
                .map(|input| &*input.path)
                .chain(outputs.iter().map(|(_, path)| &**path)),
        )?;

        let mut builder = ActionDirectoryBuilder::empty_non_exhaustive();
        for input in &inputs {
            validate_mapped_entry(&input.path, input.value.entry())?;
            builder.insert(
                &input.path,
                input.value.entry().dupe().map_dir(|dir| dir.into_builder()),
            )?;
        }
        inputs.sort_unstable_by(|a, b| a.path.cmp(&b.path));

        outputs.sort_unstable_by(|(_, a), (_, b)| a.cmp(b));
        let outputs = outputs
            .into_iter()
            .map(|(output, path)| {
                let CommandExecutionOutput::BuildArtifact { output_type, .. } = &output else {
                    return Err(internal_error!(
                        "Non-artifact output at mapped path `{path}`"
                    ));
                };
                let resolved = ResolvedCommandExecutionOutput {
                    path,
                    output_type: *output_type,
                    create: OutputCreationBehavior::Parent,
                };
                if let Some(parent) = resolved.path_to_create() {
                    builder.mkdir(parent)?;
                }
                Ok(CommandOutputPath { output, resolved })
            })
            .collect::<buck2_error::Result<Vec<_>>>()?;
        {
            let mut seen = BuckMutSet::with_capacity_and_hasher(outputs.len(), Default::default());
            for output in &outputs {
                if !seen.insert(&output.output) {
                    return Err(internal_error!("Multiple paths for the same action output"));
                }
            }
        }
        if !working_directory.is_empty() {
            let mut root = ActionDirectoryBuilder::empty_non_exhaustive();
            root.insert(&working_directory, DirectoryEntry::Dir(builder))?;
            builder = root;
        }

        Ok(Self::finish(
            Vec::new(),
            outputs,
            builder,
            Some(Box::new(MappedCommandLayout {
                inputs,
                working_directory,
            })),
            digest_config,
            interner,
        ))
    }

    pub fn contains_mapped_output(&self, path: &ForwardRelativePath) -> bool {
        self.mapped_layout.is_some()
            && self
                .outputs
                .binary_search_by(|output| output.resolved.path.as_str().cmp(path.as_str()))
                .is_ok()
    }

    pub fn mapped_inputs(&self) -> Option<&[MappedCommandInput]> {
        self.mapped_layout
            .as_ref()
            .map(|layout| layout.inputs.as_slice())
    }

    pub fn mapped_working_directory(&self) -> Option<&ProjectRelativePath> {
        self.mapped_layout
            .as_ref()
            .map(|layout| &*layout.working_directory)
    }

    /// Finds the original project path of a file in the action's input root.
    pub fn map_input_source(
        &self,
        path: ForwardRelativePathBuf,
    ) -> buck2_error::Result<ProjectRelativePathBuf> {
        let Some(layout) = &self.mapped_layout else {
            return Ok(path.into());
        };
        let path = <&ProjectRelativePath>::from(&*path).strip_prefix(&layout.working_directory)?;
        let path = <&ProjectRelativePath>::from(path);
        for candidate in std::iter::successors(Some(path), |&path| path.parent()) {
            if let Ok(index) = layout
                .inputs
                .binary_search_by(|input| input.path.as_str().cmp(candidate.as_str()))
            {
                return Ok(layout.inputs[index]
                    .source
                    .join(path.strip_prefix(candidate)?));
            }
        }
        Err(internal_error!(
            "No original artifact for action input `{path}`"
        ))
    }
}

/// Reject empty, duplicate, and overlapping mapped paths without inspecting artifacts.
pub fn validate_mapped_paths<'a>(
    paths: impl Iterator<Item = &'a ProjectRelativePath>,
) -> buck2_error::Result<()> {
    let mut occupied =
        BuckMutSet::with_capacity_and_hasher(paths.size_hint().0, Default::default());
    for path in paths {
        if path.is_empty() || !occupied.insert(path) {
            return Err(buck2_error!(
                buck2_error::ErrorTag::Input,
                "Duplicate or empty action path `{path}`"
            ));
        }
    }
    for path in &occupied {
        let mut parent = path.parent();
        while let Some(prefix) = parent {
            if occupied.contains(prefix) {
                return Err(buck2_error!(
                    buck2_error::ErrorTag::Input,
                    "Conflicting action paths `{prefix}` and `{path}`"
                ));
            }
            parent = prefix.parent();
        }
    }
    Ok(())
}

/// A mapped artifact can move only with the links contained in its own tree.
pub fn validate_mapped_entry(
    mapped_path: &ProjectRelativePath,
    entry: &ActionDirectoryEntry<impl ActionDirectory>,
) -> buck2_error::Result<()> {
    let dir = match entry {
        DirectoryEntry::Dir(dir) => dir,
        DirectoryEntry::Leaf(ActionDirectoryMember::File(_)) => return Ok(()),
        DirectoryEntry::Leaf(_) => {
            return Err(buck2_error!(
                buck2_error::ErrorTag::Input,
                "Cannot relocate standalone symlink at `{mapped_path}`"
            ));
        }
    };

    let mut walk = dir.unordered_walk().leaves();
    while let Some((path, leaf)) = walk.next() {
        let internal = match leaf {
            ActionDirectoryMember::File(_) => continue,
            ActionDirectoryMember::ExternalSymlink(_) => false,
            ActionDirectoryMember::Symlink(link) => {
                let path = path.get();
                let target = link.target();
                if target
                    .iter()
                    .filter(|part| *part != ".")
                    .skip_while(|part| *part == "..")
                    .any(|part| part == "..")
                {
                    return Err(buck2_error!(
                        buck2_error::ErrorTag::Input,
                        "Symlink `{path}` in mapped artifact `{mapped_path}` traverses a named component before `..`"
                    ));
                }
                !target.as_str().starts_with('/')
                    && !target.as_str().contains(['\\', ':'])
                    && path
                        .parent()
                        .unwrap_or(ForwardRelativePath::empty())
                        .join_system_normalized(&target.to_path(""))
                        .is_ok()
            }
        };
        if !internal {
            return Err(buck2_error!(
                buck2_error::ErrorTag::Input,
                "Symlink `{}` escapes its mapped artifact `{mapped_path}`",
                path.get()
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use buck2_artifact::artifact::output_type::OutputType;
    use buck2_common::external_symlink::ExternalSymlink;
    use buck2_common::file_ops::metadata::FileMetadata;
    use buck2_common::file_ops::metadata::Symlink;
    use buck2_core::deferred::key::DeferredHolderKey;
    use buck2_core::fs::buck_out_path::BuckOutPathKind;
    use buck2_core::fs::buck_out_path::BuildArtifactPath;
    use buck2_directory::directory::directory::Directory;
    use buck2_directory::directory::find::find;

    use super::*;
    use crate::directory::INTERNER;
    use crate::directory::insert_file;
    use crate::directory::insert_symlink;
    use crate::execute::request::CommandExecutionOutputRef;

    fn path(s: &str) -> ProjectRelativePathBuf {
        ProjectRelativePath::new(s).unwrap().to_buf()
    }

    fn validate_symlink(link: &str, target: &str) -> buck2_error::Result<()> {
        let mut dir = ActionDirectoryBuilder::empty_non_exhaustive();
        insert_symlink(&mut dir, path(link), Arc::new(Symlink::new(target.into()))).unwrap();
        let mapped = ProjectRelativePath::new("mapped").unwrap();
        validate_mapped_entry(mapped, &DirectoryEntry::Dir(dir))
    }

    fn external_symlink() -> ActionDirectoryMember {
        let target = if cfg!(windows) {
            "C:/absolute"
        } else {
            "/absolute"
        };
        ActionDirectoryMember::ExternalSymlink(Arc::new(
            ExternalSymlink::new(target.into(), ForwardRelativePathBuf::default()).unwrap(),
        ))
    }

    fn directory_input(
        mapped: &str,
        source: &str,
        digest_config: DigestConfig,
    ) -> buck2_error::Result<MappedCommandInput> {
        let mut dir = ActionDirectoryBuilder::empty_non_exhaustive();
        insert_file(
            &mut dir,
            path("sub/deeper/file"),
            FileMetadata::empty(digest_config.cas_digest_config()),
        )?;
        let value = ArtifactValue::dir(
            dir.fingerprint(digest_config.as_directory_serializer())
                .shared(&*INTERNER),
        );
        Ok(MappedCommandInput {
            path: path(mapped),
            source: path(source),
            value,
            requires_materialization: true,
        })
    }

    fn artifact_path(name: &str) -> BuildArtifactPath {
        BuildArtifactPath::with_dynamic_actions_action_key(
            DeferredHolderKey::testing_new("root//pkg:target"),
            ForwardRelativePath::new(name).unwrap().to_buf(),
            BuckOutPathKind::Configuration,
        )
    }

    #[test]
    fn test_validate_mapped_entry_accepts_internal_symlinks() {
        for target in ["../b", ".."] {
            let result = validate_symlink("a/l", target);
            assert!(result.is_ok(), "a/l -> {target}: {result:?}");
        }
    }

    #[test]
    fn test_validate_mapped_entry_rejects_escaping_symlinks() {
        for (link, target) in [("l", ".."), ("a/l", "../../x")] {
            assert!(
                validate_symlink(link, target).is_err(),
                "accepted {link} -> {target}",
            );
        }
    }

    #[test]
    fn test_validate_mapped_entry_rejects_parent_after_named_component() {
        assert!(validate_symlink("a/l", "b/../c").is_err());
    }

    #[test]
    fn test_validate_mapped_entry_rejects_absolute_symlinks() {
        assert!(validate_symlink("a/l", "/absolute").is_err());
    }

    #[test]
    fn test_validate_mapped_entry_rejects_external_symlinks() -> buck2_error::Result<()> {
        let mut dir = ActionDirectoryBuilder::empty_non_exhaustive();
        dir.insert(
            ForwardRelativePath::new("a/l").unwrap(),
            DirectoryEntry::Leaf(external_symlink()),
        )?;
        let entry = DirectoryEntry::Dir(dir);
        assert!(validate_mapped_entry(&path("mapped"), &entry).is_err());
        Ok(())
    }

    #[test]
    fn test_validate_mapped_entry_rejects_standalone_symlinks() {
        for link in [
            ActionDirectoryMember::Symlink(Arc::new(Symlink::new("target".into()))),
            external_symlink(),
        ] {
            let entry: ActionDirectoryEntry<ActionDirectoryBuilder> = DirectoryEntry::Leaf(link);
            assert!(
                validate_mapped_entry(ProjectRelativePath::new("mapped").unwrap(), &entry).is_err(),
                "accepted {entry:?}",
            );
        }
    }

    fn assert_input_output_conflict(output: &str) -> buck2_error::Result<()> {
        let digest_config = DigestConfig::testing_default();
        let input = directory_input("layout/input", "original/tree", digest_config)?;
        let result = CommandExecutionPaths::new_mapped(
            vec![input],
            vec![(
                CommandExecutionOutput::BuildArtifact {
                    path: artifact_path("original-out"),
                    output_type: OutputType::File,
                },
                path(output),
            )],
            path(""),
            digest_config,
            None,
        );
        let Err(error) = result else {
            panic!("accepted input layout/input and output {output}");
        };
        assert!(error.has_tag(buck2_error::ErrorTag::Input), "{error:#}");
        Ok(())
    }

    #[test]
    fn test_new_mapped_rejects_duplicate_paths() -> buck2_error::Result<()> {
        assert_input_output_conflict("layout/input")
    }

    #[test]
    fn test_new_mapped_rejects_nested_paths() -> buck2_error::Result<()> {
        assert_input_output_conflict("layout/input/sub/out")
    }

    #[test]
    fn test_map_input_source_uses_working_directory_and_original_path() -> buck2_error::Result<()> {
        let digest_config = DigestConfig::testing_default();
        let input = directory_input("mapped", "original/tree", digest_config)?;
        let paths = CommandExecutionPaths::new_mapped(
            vec![input],
            Vec::new(),
            path("w"),
            digest_config,
            None,
        )?;

        let file = ForwardRelativePath::new("w/mapped/sub/deeper/file").unwrap();
        let tree = Directory::as_ref(paths.input_directory());
        assert!(matches!(
            find(tree, file)?,
            Some(DirectoryEntry::Leaf(ActionDirectoryMember::File(_)))
        ));
        assert!(
            find(
                tree,
                ForwardRelativePath::new("mapped/sub/deeper/file").unwrap()
            )?
            .is_none()
        );
        assert_eq!(
            "original/tree/sub/deeper/file",
            paths.map_input_source(file.to_buf())?.as_str(),
        );
        let unknown = ForwardRelativePath::new("w/unknown/file").unwrap();
        assert!(paths.map_input_source(unknown.to_buf()).is_err());
        Ok(())
    }

    #[test]
    fn test_new_mapped_sorts_outputs_with_original_artifacts_and_types() -> buck2_error::Result<()>
    {
        let file = artifact_path("a-original-file");
        let dir = artifact_path("z-original-dir");
        let paths = CommandExecutionPaths::new_mapped(
            Vec::new(),
            vec![
                (
                    CommandExecutionOutput::BuildArtifact {
                        path: file.dupe(),
                        output_type: OutputType::File,
                    },
                    path("z-out"),
                ),
                (
                    CommandExecutionOutput::BuildArtifact {
                        path: dir.dupe(),
                        output_type: OutputType::Directory,
                    },
                    path("a-out"),
                ),
            ],
            path(""),
            DigestConfig::testing_default(),
            None,
        )?;

        assert_eq!(
            paths
                .outputs_with_paths()
                .map(|(output, path)| (path.as_str(), output))
                .collect::<Vec<_>>(),
            [
                (
                    "a-out",
                    CommandExecutionOutputRef::BuildArtifact {
                        path: &dir,
                        output_type: OutputType::Directory,
                    },
                ),
                (
                    "z-out",
                    CommandExecutionOutputRef::BuildArtifact {
                        path: &file,
                        output_type: OutputType::File,
                    },
                ),
            ],
        );
        assert_eq!(
            paths
                .output_paths()
                .map(|(path, output_type)| (path.as_str(), output_type))
                .collect::<Vec<_>>(),
            [
                ("a-out", OutputType::Directory),
                ("z-out", OutputType::File)
            ],
        );
        Ok(())
    }
}
