// SPDX-License-Identifier: LGPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

//! Single-directory installs and exports with no discovery or implicit updates.

use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use super::{Action, Done, Package, Program, Skill, Step};
use crate::resolve;

/// A read-only assessment of one explicit destination below a trusted root.
///
/// Use this for project files or an export selected by the user. For machine
/// discovery and consent across installed tools use [`crate::AgentSkill`].
/// The target folder can have any name. The skill keeps its original identity.
#[derive(Debug)]
pub struct Destination<'a> {
    package: Package<'a>,
    root: PathBuf,
    step: Step,
}

impl<'a> Destination<'a> {
    /// Inspect the exact skill directory `root/relative`, without creating it.
    /// The caller selects an existing, trusted root. No tool needs to exist.
    ///
    /// # Errors
    /// Rejects missing roots, empty paths, absolute paths, traversal, links
    /// below the root and inaccessible parent directories.
    pub fn assess(
        skill: &'a Skill,
        program: &'a Program,
        root: &Path,
        relative: &Path,
    ) -> io::Result<Self> {
        let root = fs::canonicalize(root)?;
        if !root.is_dir()
            || relative.file_name().is_none()
            || !relative
                .components()
                .all(|c| matches!(c, Component::Normal(_)))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a relative skill directory below an existing root",
            ));
        }
        let skill_dir = root.join(relative);
        check_path(&root, &skill_dir)?;
        let place = skill_dir
            .parent()
            .ok_or_else(|| io::Error::other("missing parent"))?
            .to_owned();
        let package = Package { skill, program };
        let found = package.found(&skill_dir);
        let action = package.action(&found, true, false);
        Ok(Self {
            package,
            root,
            step: Step {
                git_root: resolve::git_root(&place),
                place,
                skill_dir,
                planned: true,
                tools: Vec::new(),
                found,
                action,
            },
        })
    }

    /// The immutable inspection result. Show this before asking for approval.
    #[must_use]
    pub const fn step(&self) -> &Step {
        &self.step
    }

    /// Approve exactly the inspected install or update. No other location is
    /// visited. A stale assessment returns [`Done::Changed`]. Reassess before
    /// retrying. As with [`crate::Installer`], check the returned [`Done`]
    /// for a failed replacement. This operation never forces an overwrite.
    ///
    /// # Errors
    /// Rejects no-op and blocked actions. Returns an I/O error for invalid
    /// parents, an occupied staging directory or a failed cleanup. On failed
    /// restoration the old files stay under the staging directory.
    pub fn apply(self) -> io::Result<Done> {
        let step = &self.step;
        let done = match &step.action {
            Action::Install => Done::Installed,
            Action::Update { from } => Done::Updated { from: from.clone() },
            _ => return Err(io::Error::other("destination has no permitted write")),
        };
        check_path(&self.root, &step.skill_dir)?;
        if self.package.found(&step.skill_dir) != step.found {
            return Ok(Done::Changed);
        }
        fs::create_dir_all(&step.place)?;
        check_path(&self.root, &step.skill_dir)?;
        let mut name = std::ffi::OsString::from(".asi-");
        name.push(
            step.skill_dir
                .file_name()
                .ok_or_else(|| io::Error::other("missing directory name"))?,
        );
        name.push(".lock");
        let lock = step.place.join(name);
        fs::create_dir(&lock)?;
        let result = if self.package.found(&step.skill_dir) == step.found {
            self.package.write_with(step, done, Some(&lock))
        } else {
            Done::Changed
        };
        // Never recursively delete an interrupted install or an old copy.
        if let Err(error) = fs::remove_dir(&lock) {
            return Err(io::Error::other(format!(
                "{result}; inspect {}: {error}",
                lock.display()
            )));
        }
        Ok(result)
    }
}

fn check_path(root: &Path, target: &Path) -> io::Result<()> {
    let relative = target.strip_prefix(root).map_err(io::Error::other)?;
    let mut path = root.to_path_buf();
    for component in relative {
        path.push(component);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_symlink() || (path != target && !meta.is_dir()) => {
                return Err(io::Error::other(format!(
                    "not a plain path: {}",
                    path.display()
                )));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}
