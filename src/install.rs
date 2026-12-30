// SPDX-License-Identifier: LGPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

//! Installing, updating and removing a skill (D4, D5, D7).
//!
//! [`Installer::assess`] looks at every place and says what it would do and
//! why. [`Installer::apply`] does what the user approved. [`Installer::update`]
//! is the part that needs no approval: a skill this program installed earlier,
//! unchanged since, brought up to the running version.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

mod destination;
pub use destination::Destination;

use crate::catalog::Catalog;
use crate::consent::Consent;
use crate::env::Environment;
use crate::plan::{Plan, PlanError, existing_places, plan};
use crate::record;
use crate::resolve;
use crate::skill::{SKILL_FILE, Skill};

/// The program shipping the skill: its name goes into the record, and its
/// version decides whether an installed copy is older.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Program {
    name: String,
    version: semver::Version,
}

impl Program {
    /// A program and its version, such as `env!("CARGO_PKG_VERSION")`.
    ///
    /// # Errors
    /// Returns an error when the version is not semantic versioning.
    pub fn new(name: impl Into<String>, version: &str) -> Result<Self, semver::Error> {
        Ok(Self {
            name: name.into(),
            version: semver::Version::parse(version)?,
        })
    }
}

/// What is in a place under the skill's name.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Found {
    /// Nothing.
    Absent,
    /// A skill this program installed.
    Ours {
        /// The version that installed it.
        version: semver::Version,
        /// Whether every file is as it was installed.
        unmodified: bool,
    },
    /// Something that cannot be shown to be this program's, and why.
    Foreign(String),
}

/// What the installer would do in a place, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Action {
    /// Install, once the user agrees.
    Install,
    /// Bring an unchanged installed copy up to the running version. Needs no
    /// approval.
    Update {
        /// The version installed now.
        from: semver::Version,
    },
    /// Nothing to do.
    Nothing(Why),
    /// Nothing is done; the user should know.
    Report(Problem),
}

/// Why nothing is done.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Why {
    /// The user declined this target.
    Declined,
    /// The installed copy is this version.
    Current,
    /// The installed copy is newer than the running program, which never
    /// downgrades it.
    Newer(semver::Version),
    /// The place is not a planned target and holds nothing of this program.
    NotPlanned,
}

/// Why something needs the user's attention.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Problem {
    /// The installed copy was changed after installation. Only an explicit
    /// overwrite replaces it.
    Modified,
    /// A skill of this name that is not this program's, or something that is
    /// not a skill directory at all. Never replaced.
    Foreign(String),
}

/// One place, what is there and what would happen.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Step {
    /// The physical skills directory.
    pub place: PathBuf,
    /// The skill's directory inside it.
    pub skill_dir: PathBuf,
    /// Whether the plan chose this place.
    pub planned: bool,
    /// The installed tools reading a skill here, when planned.
    pub tools: Vec<String>,
    /// The root of the git working tree the place lies in, if any.
    pub git_root: Option<PathBuf>,
    /// What is there now.
    pub found: Found,
    /// What would happen.
    pub action: Action,
}

/// A plan and the step for every place it concerns.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Assessment {
    /// Where the skill should go.
    pub plan: Plan,
    /// One step per planned target, then one per further place holding this
    /// program's skill.
    pub steps: Vec<Step>,
}

impl Assessment {
    /// Steps waiting for the user's approval.
    pub fn awaiting_approval(&self) -> impl Iterator<Item = &Step> {
        self.steps
            .iter()
            .filter(|step| step.action == Action::Install)
    }
}

/// What the user agreed to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Approval {
    /// Places to install into.
    pub install: Vec<PathBuf>,
    /// Places whose modified copy is to be replaced anyway.
    pub overwrite: Vec<PathBuf>,
}

impl Approval {
    /// Agreement to install into these places.
    #[must_use]
    pub fn install(places: impl IntoIterator<Item = PathBuf>) -> Self {
        Self {
            install: places.into_iter().collect(),
            overwrite: Vec::new(),
        }
    }

    /// The same approval, also replacing the modified copies in these places.
    #[must_use]
    pub fn with_overwrite(mut self, places: impl IntoIterator<Item = PathBuf>) -> Self {
        self.overwrite.extend(places);
        self
    }
}

/// What happened in one place.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Outcome {
    /// The physical skills directory.
    pub place: PathBuf,
    /// What happened there.
    pub done: Done,
}

/// What happened.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Done {
    /// Installed.
    Installed,
    /// Updated from an older version.
    Updated {
        /// The version that was there.
        from: semver::Version,
    },
    /// A modified copy was replaced on explicit request.
    Overwritten,
    /// Removed.
    Removed,
    /// Nothing was written: the place changed after the assessment, and what
    /// is there now was put back untouched. Assessing again shows what it is.
    Changed,
    /// Writing failed; the place is as it was before.
    Failed(String),
}

impl fmt::Display for Done {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Installed => f.write_str("installed"),
            Self::Updated { from } => write!(f, "updated from {from}"),
            Self::Overwritten => f.write_str("overwritten"),
            Self::Removed => f.write_str("removed"),
            Self::Changed => f.write_str("left alone: changed since the assessment"),
            Self::Failed(why) => write!(f, "failed: {why}"),
        }
    }
}

/// A skill, the program it belongs to, and the machine to put it on.
#[derive(Debug, Clone, Copy)]
pub struct Installer<'a> {
    catalog: &'a Catalog,
    env: &'a Environment,
    package: Package<'a>,
}

#[derive(Debug, Clone, Copy)]
struct Package<'a> {
    skill: &'a Skill,
    program: &'a Program,
}

impl<'a> Installer<'a> {
    /// An installer for one skill of one program.
    #[must_use]
    pub const fn new(
        catalog: &'a Catalog,
        env: &'a Environment,
        skill: &'a Skill,
        program: &'a Program,
    ) -> Self {
        Self {
            catalog,
            env,
            package: Package { skill, program },
        }
    }

    /// What would happen, place by place. Writes nothing.
    ///
    /// # Errors
    /// Returns an error only when no plan can be made.
    pub fn assess(&self, consent: &Consent) -> Result<Assessment, PlanError> {
        self.assess_with(&|place| consent.is_declined(place))
    }

    fn assess_with(&self, declined: &dyn Fn(&Path) -> bool) -> Result<Assessment, PlanError> {
        let plan = plan(self.catalog, self.env)?;
        let mut steps: Vec<Step> = plan
            .targets
            .iter()
            .map(|target| {
                let skill_dir = target.path.join(self.package.skill.name());
                let found = self.package.found(&skill_dir);
                let action = self.package.action(&found, true, declined(&target.path));
                Step {
                    place: target.path.clone(),
                    skill_dir,
                    planned: true,
                    tools: target.tools.clone(),
                    git_root: target.git_root.clone(),
                    found,
                    action,
                }
            })
            .collect();

        for place in existing_places(self.catalog, self.env) {
            if steps.iter().any(|step| step.place == place) {
                continue;
            }
            let skill_dir = place.join(self.package.skill.name());
            let found = self.package.found(&skill_dir);
            if found == Found::Absent {
                continue;
            }
            let action = self.package.action(&found, false, false);
            steps.push(Step {
                git_root: resolve::git_root(&place),
                place,
                skill_dir,
                planned: false,
                tools: Vec::new(),
                found,
                action,
            });
        }
        Ok(Assessment { plan, steps })
    }

    /// Install where approved, overwrite where explicitly asked, and update
    /// whatever needs no approval.
    #[must_use]
    pub fn apply(&self, assessment: &Assessment, approval: &Approval) -> Vec<Outcome> {
        assessment
            .steps
            .iter()
            .filter_map(|step| {
                let done = match &step.action {
                    Action::Install if approval.install.contains(&step.place) => {
                        self.package.write(step, Done::Installed)
                    }
                    Action::Update { from } => self
                        .package
                        .write(step, Done::Updated { from: from.clone() }),
                    Action::Report(Problem::Modified)
                        if approval.overwrite.contains(&step.place) =>
                    {
                        self.package.write(step, Done::Overwritten)
                    }
                    _ => return None,
                };
                Some(Outcome {
                    place: step.place.clone(),
                    done,
                })
            })
            .collect()
    }

    /// Bring every unchanged copy this program installed up to the running
    /// version. Installs nothing new and needs no approval.
    ///
    /// # Errors
    /// Returns an error only when no plan can be made.
    pub fn update(&self) -> Result<Vec<Outcome>, PlanError> {
        // Declines do not matter here: only an install asks for consent, and
        // an empty approval installs nothing.
        let assessment = self.assess_with(&|_| false)?;
        Ok(self.apply(&assessment, &Approval::default()))
    }

    /// Remove every unchanged copy this program installed. A modified copy
    /// and anything not this program's is left where it is.
    ///
    /// # Errors
    /// Returns an error only when no plan can be made.
    pub fn remove(&self) -> Result<Vec<Outcome>, PlanError> {
        let assessment = self.assess_with(&|_| false)?;
        Ok(assessment
            .steps
            .iter()
            .filter(|step| {
                matches!(
                    step.found,
                    Found::Ours {
                        unmodified: true,
                        ..
                    }
                )
            })
            .map(|step| Outcome {
                place: step.place.clone(),
                done: match remove_dir(&step.skill_dir) {
                    Ok(()) => Done::Removed,
                    Err(error) => Done::Failed(error.to_string()),
                },
            })
            .collect())
    }
}

impl Package<'_> {
    fn found(&self, skill_dir: &Path) -> Found {
        let meta = match fs::symlink_metadata(skill_dir) {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Found::Absent,
            Err(error) => return Found::Foreign(error.to_string()),
        };
        if meta.file_type().is_symlink() {
            // Writing through it would leave the place; and a link somebody
            // set up is theirs, not ours (D7).
            return Found::Foreign("is a symlink".to_string());
        }
        if !meta.is_dir() {
            return Found::Foreign("is not a directory".to_string());
        }
        let entry = skill_dir.join(SKILL_FILE);
        if !fs::symlink_metadata(&entry).is_ok_and(|meta| meta.is_file()) {
            return Found::Foreign(format!("has no regular {SKILL_FILE}"));
        }
        let Ok(skill_md) = fs::read(entry) else {
            return Found::Foreign(format!("has no readable {SKILL_FILE}"));
        };
        let Some(record) = record::parse(&skill_md) else {
            return Found::Foreign("carries no installation record".to_string());
        };
        if record.name != self.skill.name() {
            return Found::Foreign(format!("contains another skill: {}", record.name));
        }
        if record.installed_by != self.program.name {
            return Found::Foreign(format!("was installed by {}", record.installed_by));
        }
        let Ok(version) = semver::Version::parse(&record.installed_version) else {
            return Found::Foreign("has an unreadable version in its record".to_string());
        };
        let unmodified = record::read_dir(skill_dir)
            .is_ok_and(|files| record::digest(&files) == record.content_digest);
        Found::Ours {
            version,
            unmodified,
        }
    }

    fn action(&self, found: &Found, planned: bool, declined: bool) -> Action {
        match found {
            Found::Absent if !planned => Action::Nothing(Why::NotPlanned),
            Found::Absent if declined => Action::Nothing(Why::Declined),
            Found::Absent => Action::Install,
            Found::Ours {
                unmodified: false, ..
            } => Action::Report(Problem::Modified),
            Found::Ours { version, .. } if *version < self.program.version => Action::Update {
                from: version.clone(),
            },
            Found::Ours { version, .. } if *version > self.program.version => {
                Action::Nothing(Why::Newer(version.clone()))
            }
            Found::Ours { .. } => Action::Nothing(Why::Current),
            Found::Foreign(why) => Action::Report(Problem::Foreign(why.clone())),
        }
    }

    fn write(&self, step: &Step, done: Done) -> Done {
        self.write_with(step, done, None)
    }

    fn write_with(&self, step: &Step, done: Done, staging_dir: Option<&Path>) -> Done {
        let files = record::sealed(
            self.skill
                .files_with_record(&self.program.name, &self.program.version.to_string()),
        );
        // The assessment may be old: a person could have edited the skill, or
        // put one of their own in an empty place, since. What was there is
        // checked once it has been moved aside, so nothing changed before that
        // instant is overwritten.
        let mut changed = false;
        let mut verify = |stage, path: &Path| {
            if stage == Stage::OldMovedAside && self.found(path) != step.found {
                changed = true;
                return Err(io::Error::other("changed since the assessment"));
            }
            Ok(())
        };
        let result = if let Some(dir) = staging_dir {
            swap(
                &step.skill_dir,
                &files,
                &mut verify,
                &dir.join("new"),
                &dir.join("previous"),
            )
        } else {
            replace_dir(&step.place, &step.skill_dir, &files, &mut verify)
        };
        match result {
            Ok(()) => done,
            Err(_) if changed => Done::Changed,
            Err(error) => Done::Failed(error.to_string()),
        }
    }
}

/// Where a replacement stands, for a check or a test that interrupts it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// The new version is written next to the place; nothing moved yet.
    Staged,
    /// The old version has been moved aside; the new one is not in place.
    OldMovedAside,
}

/// A sibling of the skills directory for staging, so no tool scanning the
/// skills directory ever sees a half-written skill as one of its own.
/// How old a staging directory has to be before it counts as left behind by
/// a process that died. No replacement takes this long.
const STALE: std::time::Duration = std::time::Duration::from_hours(1);

/// Remove staging directories of this skill that a crashed or killed process
/// left beside the skills directory. Their age is in their name; a young one
/// may belong to a write going on right now and is left alone.
fn sweep_stale(place: &Path, skill_dir: &Path) {
    let (Some(parent), Some(name)) = (place.parent(), skill_dir.file_name()) else {
        return;
    };
    let prefix = format!(".asi-{}-", name.to_string_lossy());
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(rest) = file_name.to_str().and_then(|n| n.strip_prefix(&prefix)) else {
            continue;
        };
        // `<pid>-<stamp>.<kind>`; the skill's own name may hold hyphens, but
        // it is already stripped.
        let stamp = rest
            .rsplit_once('.')
            .and_then(|(head, _)| head.rsplit_once('-'))
            .and_then(|(_, stamp)| stamp.parse::<u128>().ok());
        if stamp.is_some_and(|stamp| now.saturating_sub(stamp) > STALE.as_nanos()) {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

fn staging(place: &Path, skill_dir: &Path, kind: &str) -> io::Result<PathBuf> {
    let parent = place.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "a skills directory without a parent",
        )
    })?;
    let name = skill_dir.file_name().unwrap_or_default().to_string_lossy();
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    Ok(parent.join(format!(".asi-{name}-{}-{stamp}.{kind}", std::process::id())))
}

/// Put `files` at `skill_dir`, replacing what is there in one step (D7).
///
/// The new version is written beside the skills directory and renamed into
/// place. A tool reading at the same moment finds the old version, the new
/// one, or for an instant none, never a mixture. On any failure the old
/// version is put back and the staging removed.
///
/// `interrupt` is called at each stage with the directory concerned: the
/// staged new version, then the old one moved aside, which no longer moves
/// under anyone's hands and is what a check should look at. An error there
/// stops the replacement.
pub fn replace_dir(
    place: &Path,
    skill_dir: &Path,
    files: &BTreeMap<PathBuf, Vec<u8>>,
    interrupt: &mut dyn FnMut(Stage, &Path) -> io::Result<()>,
) -> io::Result<()> {
    sweep_stale(place, skill_dir);
    fs::create_dir_all(place)?;
    swap(
        skill_dir,
        files,
        interrupt,
        &staging(place, skill_dir, "new")?,
        &staging(place, skill_dir, "old")?,
    )
}

fn swap(
    skill_dir: &Path,
    files: &BTreeMap<PathBuf, Vec<u8>>,
    interrupt: &mut dyn FnMut(Stage, &Path) -> io::Result<()>,
    new: &Path,
    old: &Path,
) -> io::Result<()> {
    fs::create_dir(new)?;
    let written = (|| {
        for (relative, content) in files {
            let path = new.join(relative);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(path, content)?;
        }
        interrupt(Stage::Staged, new)
    })();
    if let Err(error) = written {
        let _ = fs::remove_dir_all(new);
        return Err(error);
    }

    let had_old = fs::symlink_metadata(skill_dir).is_ok();
    if had_old && let Err(error) = fs::rename(skill_dir, old) {
        let _ = fs::remove_dir_all(new);
        return Err(error);
    }
    let moved = interrupt(Stage::OldMovedAside, old).and_then(|()| fs::rename(new, skill_dir));
    if let Err(error) = moved {
        if had_old && let Err(restore) = fs::rename(old, skill_dir) {
            let _ = fs::remove_dir_all(new);
            return Err(io::Error::other(format!(
                "{error}; restore failed: {restore}; original retained at {}",
                old.display()
            )));
        }
        let _ = fs::remove_dir_all(new);
        return Err(error);
    }
    // The new version is in place. Failing to delete the old one changes
    // nothing a tool sees; the next write sweeps it away.
    if had_old {
        let _ = fs::remove_dir_all(old);
    }
    Ok(())
}

/// Take a skill away in one step: moved aside first, then deleted, so a tool
/// never reads a half-deleted skill.
fn remove_dir(skill_dir: &Path) -> io::Result<()> {
    let place = skill_dir.parent().unwrap_or(skill_dir);
    sweep_stale(place, skill_dir);
    let aside = staging(place, skill_dir, "gone")?;
    fs::rename(skill_dir, &aside)?;
    // Gone for every tool once moved aside; a failed delete is swept later.
    let _ = fs::remove_dir_all(aside);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(content: &str) -> BTreeMap<PathBuf, Vec<u8>> {
        BTreeMap::from([(PathBuf::from(SKILL_FILE), content.as_bytes().to_vec())])
    }

    fn leftovers(parent: &Path) -> Vec<String> {
        fs::read_dir(parent)
            .expect("read")
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
            .filter(|name| name.starts_with(".asi-"))
            .collect()
    }

    /// M3-A3: interrupted at either stage, the old version is intact and no
    /// staging is left behind.
    #[test]
    fn an_interrupted_replacement_leaves_the_old_skill_intact() {
        for stop_at in [Stage::Staged, Stage::OldMovedAside] {
            let home = tempfile::tempdir().expect("home");
            let place = home.path().join("tool/skills");
            let skill_dir = place.join("devserial");
            replace_dir(&place, &skill_dir, &files("old"), &mut |_, _| Ok(())).expect("first");

            let result = replace_dir(&place, &skill_dir, &files("new"), &mut |stage, _| {
                if stage == stop_at {
                    Err(io::Error::other("interrupted"))
                } else {
                    Ok(())
                }
            });

            assert!(result.is_err(), "{stop_at:?}");
            assert_eq!(
                fs::read_to_string(skill_dir.join(SKILL_FILE)).expect("old"),
                "old",
                "{stop_at:?}"
            );
            assert_eq!(
                leftovers(&home.path().join("tool")),
                Vec::<String>::new(),
                "{stop_at:?}"
            );
            assert_eq!(
                fs::read_dir(&place).expect("read").count(),
                1,
                "{stop_at:?}"
            );
        }
    }

    /// M3-A3, counter-probe: uninterrupted, the new version is in place and
    /// nothing is left over.
    #[test]
    fn an_uninterrupted_replacement_leaves_only_the_new_skill() {
        let home = tempfile::tempdir().expect("home");
        let place = home.path().join("tool/skills");
        let skill_dir = place.join("devserial");
        replace_dir(&place, &skill_dir, &files("old"), &mut |_, _| Ok(())).expect("first");
        replace_dir(&place, &skill_dir, &files("new"), &mut |_, _| Ok(())).expect("second");
        assert_eq!(
            fs::read_to_string(skill_dir.join(SKILL_FILE)).expect("new"),
            "new"
        );
        assert_eq!(leftovers(&home.path().join("tool")), Vec::<String>::new());
    }

    /// A staging directory older than an hour, left by a process that died,
    /// is swept by the next write; a young one may be a write going on now
    /// and stays.
    #[test]
    fn stale_staging_is_swept_and_young_staging_kept() {
        let home = tempfile::tempdir().expect("home");
        let parent = home.path().join("tool");
        let place = parent.join("skills");
        let skill_dir = place.join("devserial");
        fs::create_dir_all(&parent).expect("parent");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let old = now - std::time::Duration::from_hours(2).as_nanos();
        let young = now - std::time::Duration::from_mins(1).as_nanos();
        let stale = parent.join(format!(".asi-devserial-1-{old}.new"));
        let fresh = parent.join(format!(".asi-devserial-1-{young}.new"));
        let other = parent.join(format!(".asi-other-1-{old}.new"));
        for dir in [&stale, &fresh, &other] {
            fs::create_dir_all(dir).expect("staging");
        }

        replace_dir(&place, &skill_dir, &files("x"), &mut |_, _| Ok(())).expect("replace");
        assert!(!stale.exists(), "a stale staging directory was left");
        assert!(fresh.exists(), "a young staging directory was swept");
        assert!(other.exists(), "another skill's staging was swept");
    }

    /// Once the new version is in place, failing to delete the old one is not
    /// a failure: no tool sees the difference, and the next write sweeps it.
    #[cfg(unix)]
    #[test]
    fn a_failed_cleanup_does_not_fail_the_replacement() {
        use std::os::unix::fs::PermissionsExt as _;
        let home = tempfile::tempdir().expect("home");
        let place = home.path().join("tool/skills");
        let skill_dir = place.join("devserial");
        let mut first = files("old");
        first.insert(PathBuf::from("locked/file.md"), b"x".to_vec());
        replace_dir(&place, &skill_dir, &first, &mut |_, _| Ok(())).expect("first");
        let locked = skill_dir.join("locked");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).expect("lock");

        let result = replace_dir(&place, &skill_dir, &files("new"), &mut |_, _| Ok(()));
        let left = leftovers(&home.path().join("tool"));
        for dir in &left {
            let _ = fs::set_permissions(
                home.path().join("tool").join(dir).join("locked"),
                fs::Permissions::from_mode(0o755),
            );
        }
        result.expect("the replacement reported a failure");
        assert_eq!(
            fs::read_to_string(skill_dir.join(SKILL_FILE)).expect("new"),
            "new"
        );
        assert_eq!(
            left.len(),
            1,
            "the old copy should be left for the sweep: {left:?}"
        );
    }

    /// Staging happens beside the skills directory, never inside it, so a
    /// tool scanning the directory cannot pick up a half-written copy.
    #[test]
    fn staging_is_beside_the_skills_directory() {
        let home = tempfile::tempdir().expect("home");
        let place = home.path().join("tool/skills");
        let skill_dir = place.join("devserial");
        let mut seen = Vec::new();
        replace_dir(&place, &skill_dir, &files("x"), &mut |_, _| {
            seen.extend(
                fs::read_dir(&place)
                    .expect("read")
                    .filter_map(Result::ok)
                    .map(|e| e.file_name()),
            );
            Ok(())
        })
        .expect("replace");
        assert!(
            seen.is_empty(),
            "the skills directory held {seen:?} while staging"
        );
    }
}
