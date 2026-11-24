use crate::support;
use crate::support::{BASE, Entry, Fixture, Format};
use std::collections::BTreeMap;
use std::fs;

#[test]
fn accepts_output_option_with_or_without_filesets() {
    let Some(f) = Fixture::git() else { return };
    let entries = support::format_tree(&f);

    support::named_export(f.archive(&["--output", "whole.zip"]));
    Format::Zip.check(
        &fs::read(f.out.join("whole.zip")).unwrap(),
        "whole",
        &entries,
    );

    let selected = BTreeMap::from([
        ("README.md", entries["README.md"]),
        ("bin/run", entries["bin/run"]),
    ]);
    support::named_export(f.archive(&["root:README.md", "-o", "selected.tar", "root:bin/run"]));
    Format::Tar.check(
        &fs::read(f.out.join("selected.tar")).unwrap(),
        "selected",
        &selected,
    );

    let bytes = support::archive_bytes(f.archive(&[
        "-t",
        "tar",
        "-p",
        "",
        "-o",
        "-",
        "root:README.md",
        "root:bin/run",
    ]));
    Format::Tar.check(&bytes, "", &selected);
}

#[test]
fn resolves_revsets_and_parses_filesets_before_checking_working_copy() {
    let Some(f) = Fixture::git_with_base() else {
        return;
    };
    let heads = f.operation_heads();
    let recorded = f.commit_id("@");
    let state = support::working_copy_state(&f.repo);
    f.write("pending.txt", b"not yet tracked\n");

    for (args, expected) in [
        (&["-r", "@ | (", "bad-revset.tar"][..], "invalid revision"),
        (
            &["-r", "none()", "bad-revset.tar"],
            "resolved to no commits",
        ),
        (
            &["-r", "@ | @-", "bad-revset.tar"],
            "resolved to more than one commit",
        ),
        (
            &["-r", "@", "bad-fileset.tar", "all() & ("],
            "invalid fileset",
        ),
    ] {
        let error = support::diagnostic(f.archive(args));
        assert!(error.contains(expected), "{error}");
        assert_eq!(f.operation_heads(), heads);
        assert_eq!(f.commit_id("@"), recorded);
        assert!(support::names(&f.out).is_empty());
    }

    // Dirtiness outside the selected fileset still prevents exporting @.
    support::assert_unrecorded_changes(&support::diagnostic(f.archive(&[
        "-r",
        "@",
        "refused",
        "root:README.md",
    ])));
    assert_eq!(f.operation_heads(), heads);
    assert_eq!(f.commit_id("@"), recorded);
    assert_eq!(support::working_copy_state(&f.repo), state);
    assert!(support::names(&f.out).is_empty());

    f.jj(&["status"]);
    let recorded_state = f.snapshot_state();
    assert_ne!(recorded_state.operation_heads, heads);
    support::named_export(f.archive(&["-r", "@", "selected", "root:pending.txt"]));
    support::assert_names(&f.out.join("selected"), &["pending.txt"]);
    assert_eq!(
        support::disk_file(&f.out.join("selected"), "pending.txt"),
        b"not yet tracked\n"
    );
    f.assert_state_unchanged(&recorded_state);
}

#[test]
fn resolves_filesets_relative_to_invocation_or_selected_workspace() {
    let Some(f) = Fixture::new(&["debug", "init-simple"]) else {
        return;
    };
    f.write("README.md", BASE);
    f.write("src/keep.txt", b"keep\n");
    f.write("src/drop.txt", b"drop\n");
    f.write("src/deep/more.txt", b"more\n");
    f.write("src/deep/omit.txt", b"omit\n");
    f.jj(&["commit", "-m", "simple backend fixture"]);
    f.jj(&[
        "config",
        "set",
        "--repo",
        r#"fileset-aliases."sources()""#,
        "'root:src'",
    ]);

    let cwd = f.repo.join("src");
    support::named_export(f.archive_from(&cwd, &["../../out/all"]));
    assert_eq!(support::disk_file(&f.out.join("all"), "README.md"), BASE);
    assert_eq!(
        support::disk_file(&f.out.join("all"), "src/drop.txt"),
        b"drop\n"
    );
    support::named_export(f.archive_from(
        &cwd,
        &[
            "../../out/from-subdir",
            "keep.txt",
            "root:README.md",
            "deep ~ deep/omit.txt",
        ],
    ));
    let selected = f.out.join("from-subdir");
    support::assert_names(&selected, &["README.md", "src"]);
    support::assert_names(&selected.join("src"), &["deep", "keep.txt"]);
    support::assert_names(&selected.join("src/deep"), &["more.txt"]);
    assert_eq!(support::disk_file(&selected, "src/keep.txt"), b"keep\n");
    assert_eq!(
        support::disk_file(&selected, "src/deep/more.txt"),
        b"more\n"
    );

    support::named_export(f.archive(&[
        "from-outside",
        "sources() ~ root:src/drop.txt",
        "root:README.md",
    ]));
    let selected = f.out.join("from-outside");
    support::assert_names(&selected, &["README.md", "src"]);
    support::assert_names(&selected.join("src"), &["deep", "keep.txt"]);
    support::assert_names(&selected.join("src/deep"), &["more.txt", "omit.txt"]);
    assert_eq!(support::disk_file(&selected, "README.md"), BASE);
    assert!(!f.repo.join("from-outside").exists());
}

#[test]
fn rejects_multiple_parents_and_selected_conflicts_but_can_exclude_them() {
    let Some(f) = Fixture::git() else { return };
    f.write("README.md", BASE);
    f.write("conflict.txt", b"base\n");
    f.jj(&["commit", "-m", "base"]);
    f.jj(&["bookmark", "create", "base", "-r", "@-"]);
    f.write("conflict.txt", b"left\n");
    f.jj(&["bookmark", "create", "left"]);
    f.jj(&["new", "base", "-m", "right"]);
    f.write("conflict.txt", b"right\n");
    f.jj(&["bookmark", "create", "right"]);
    f.jj(&["new", "left", "right", "-m", "merge"]);

    support::diagnostic(f.archive(&["ambiguous.tar"]));
    let message = support::diagnostic(f.archive(&["-r", "@", "conflicted.zip"]));
    assert!(
        message.contains("conflict.txt"),
        "expected the conflicting path: {message}"
    );
    assert!(support::names(&f.out).is_empty());

    support::named_export(f.archive(&["-r", "left", "one-parent"]));
    assert_eq!(
        support::disk_file(&f.out.join("one-parent"), "conflict.txt"),
        b"left\n"
    );
    let output = support::archive_bytes(f.archive(&[
        "-r",
        "@",
        "-t",
        "tar",
        "-p",
        "",
        "-",
        "all() ~ root:conflict.txt",
    ]));
    Format::Tar.check(
        &output,
        "",
        &BTreeMap::from([("README.md", Entry::File(BASE, 0o644))]),
    );
}

#[test]
fn rejects_selected_git_submodules_but_can_exclude_them() {
    let Some(f) = Fixture::new(&["git", "init", "--colocate"]) else {
        return;
    };
    f.write("README.md", BASE);
    f.run_git(&["add", "README.md"]);
    f.run_git(&["commit", "-m", "base"]);
    let head = support::run(f.command("git", &f.repo).args(["rev-parse", "HEAD"]));
    support::assert_success(&head);
    let id = String::from_utf8(head.stdout).unwrap();
    // A gitlink is enough to exercise submodule handling without cloning anything.
    let gitlink = format!("160000,{},deps/example", id.trim());
    f.run_git(&["update-index", "--add", "--cacheinfo", &gitlink]);
    f.run_git(&["commit", "-m", "add submodule"]);
    f.run_git(&["branch", "with-submodule"]);
    f.jj(&["git", "import"]);

    let args = ["--ignore-working-copy", "-r", "with-submodule@git", "tree"];
    let error = support::diagnostic(f.archive(&args));
    assert!(
        error.contains("cannot export Git submodule at \"deps/example\""),
        "{error}"
    );
    assert!(support::names(&f.out).is_empty());

    let mut args = args.to_vec();
    args.push("all() ~ root:deps/example");
    support::named_export(f.archive(&args));
    let tree = f.out.join("tree");
    support::assert_names(&tree, &["README.md"]);
    assert_eq!(support::disk_file(&tree, "README.md"), BASE);
}
