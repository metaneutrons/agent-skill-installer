// SPDX-License-Identifier: LGPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

//! Single-directory installs share the records used for discovered tools.

use agent_skill_installer::{
    Action, Catalog, Consent, Destination, Done, Environment, Installer, Problem, Program, Skill,
    Why,
};
use std::fs;
use std::path::Path;

fn example(name: &str, body: &str) -> Skill {
    Skill::new(name, "A small guide", body)
        .unwrap()
        .with_file("references/page", body.as_bytes())
        .unwrap()
}

fn program(version: &str) -> Program {
    Program::new("author", version).unwrap()
}

#[test]
fn one_explicit_copy_is_recognized_by_discovery_and_vice_versa() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let relative = Path::new(".agents/skills/guide");
    let a = example("guide", "old");
    let b = example("guide", "new");
    let old = program("1.0.0");
    let new = program("2.0.0");
    let first = Destination::assess(&a, &old, root, relative).unwrap();
    assert_eq!(first.step().action, Action::Install);
    assert_eq!(fs::read_dir(root).unwrap().count(), 0);
    assert_eq!(first.apply().unwrap(), Done::Installed);
    assert_eq!(fs::read_dir(root).unwrap().count(), 1);
    fs::create_dir(root.join(".codex")).unwrap();
    let catalog = Catalog::builtin();
    let env = Environment::new(root);
    let installer = Installer::new(&catalog, &env, &b, &new);
    let consent = Consent::load(root.join("decisions")).unwrap();
    let assessment = installer.assess(&consent).unwrap();
    assert!(matches!(assessment.steps[0].action, Action::Update { .. }));
    assert!(matches!(
        installer.update().unwrap()[0].done,
        Done::Updated { .. }
    ));
    let current = Destination::assess(&b, &new, root, relative).unwrap();
    assert_eq!(current.step().action, Action::Nothing(Why::Current));
    assert!(current.apply().is_err());
    let downgrade = Destination::assess(&a, &old, root, relative).unwrap();
    assert!(matches!(
        downgrade.step().action,
        Action::Nothing(Why::Newer(_))
    ));
    assert!(downgrade.apply().is_err());
    assert_eq!(
        fs::read(root.join(relative).join("references/page")).unwrap(),
        b"new"
    );
}

#[test]
fn arbitrary_export_preserves_edits_and_rejects_another_skill_from_the_same_program() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let relative = Path::new("out/My Guide");
    let target = root.join(relative);
    let page = target.join("references/page");
    let a = example("guide", "one");
    let b = example("guide", "two");
    let other = example("another", "other");
    let old = program("1.0.0");
    let new = program("2.0.0");
    let first = Destination::assess(&a, &old, root, relative).unwrap();
    let stale = Destination::assess(&a, &old, root, relative).unwrap();
    assert_eq!(first.apply().unwrap(), Done::Installed);
    assert_eq!(stale.apply().unwrap(), Done::Changed);
    let wrong = Destination::assess(&other, &new, root, relative).unwrap();
    assert!(matches!(
        wrong.step().action,
        Action::Report(Problem::Foreign(_))
    ));
    assert!(wrong.apply().is_err());
    let updated = || Destination::assess(&b, &new, root, relative).unwrap();
    let pending = updated();
    fs::write(&page, "mine").unwrap();
    assert_eq!(pending.apply().unwrap(), Done::Changed);
    assert_eq!(updated().step().action, Action::Report(Problem::Modified));
    assert!(updated().apply().is_err());
    assert_eq!(fs::read(&page).unwrap(), b"mine");
    fs::write(&page, "one").unwrap();
    let lock = root.join("out/.asi-My Guide.lock");
    fs::create_dir(&lock).unwrap();
    assert!(updated().apply().is_err());
    assert_eq!(fs::read(&page).unwrap(), b"one");
    fs::remove_dir(lock).unwrap();
    assert!(matches!(updated().apply().unwrap(), Done::Updated { .. }));
    assert_eq!(fs::read(&page).unwrap(), b"two");
    assert_eq!(fs::read_dir(root.join("out")).unwrap().count(), 1);
}

#[test]
fn refuses_escapes_and_leaves_existing_files_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("project");
    fs::create_dir(&root).unwrap();
    let a = example("guide", "text");
    let v = program("1.0.0");
    for path in [
        Path::new(""),
        Path::new("."),
        Path::new("../outside"),
        Path::new("a/../../outside"),
        &tmp.path().join("outside"),
    ] {
        assert!(Destination::assess(&a, &v, &root, path).is_err());
    }
    assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
    assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
    fs::write(root.join("existing"), "mine").unwrap();
    let entry = Destination::assess(&a, &v, &root, Path::new("existing")).unwrap();
    assert!(entry.apply().is_err());
    assert_eq!(fs::read(root.join("existing")).unwrap(), b"mine");
}

#[cfg(unix)]
#[test]
fn links_before_and_after_assessment_never_redirect_the_write() {
    use std::os::unix::fs::symlink;
    let tmp = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let a = example("guide", "text");
    let v = program("1.0.0");
    let relative = Path::new("out/guide");
    let assess = || Destination::assess(&a, &v, root, relative);
    let pending = assess().unwrap();
    symlink(outside.path(), root.join("out")).unwrap();
    assert!(pending.apply().is_err());
    assert!(assess().is_err());
    fs::remove_file(root.join("out")).unwrap();
    fs::create_dir_all(root.join(relative)).unwrap();
    symlink(
        outside.path().join("file"),
        root.join(relative).join(agent_skill_installer::SKILL_FILE),
    )
    .unwrap();
    assert!(assess().unwrap().apply().is_err());
    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
}
