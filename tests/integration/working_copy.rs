use crate::support;
use crate::support::{BASE, COMMIT_TIME, Entry, Fixture, Format};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

#[test]
fn reports_skipped_large_files_without_mixing_warnings_into_stdout() {
    let Some(f) = Fixture::git_with_base() else {
        return;
    };
    f.jj(&["config", "set", "--repo", "snapshot.max-new-file-size", "1"]);
    f.write("too-large.txt", b"larger than one byte\n");
    let state = f.snapshot_state();
    let entries = BTreeMap::from([("README.md", Entry::File(BASE, 0o644))]);

    let output = f.archive(&["-r", "@", "-t", "tar", "-p", "", "-"]);
    support::assert_success(&output);
    let warnings = String::from_utf8_lossy(&output.stderr);
    assert!(
        warnings.contains("too-large.txt") && warnings.contains("snapshot.max-new-file-size"),
        "{warnings}"
    );
    Format::Tar.check(&output.stdout, "", &entries);

    for args in [
        &["-t", "tar", "-p", "", "-"][..],
        &[
            "--ignore-working-copy",
            "-r",
            "@",
            "-t",
            "tar",
            "-p",
            "",
            "-",
        ],
    ] {
        Format::Tar.check(&support::archive_bytes(f.archive(args)), "", &entries);
    }

    f.write("README.md", b"local edit\n");
    let error = support::diagnostic(f.archive(&["-r", "@", "-t", "tar", "-"]));
    support::assert_unrecorded_changes(&error);
    assert!(
        error.contains("too-large.txt") && error.contains("snapshot.max-new-file-size"),
        "{error}"
    );
    f.assert_state_unchanged(&state);
}

#[test]
fn falls_back_to_a_full_scan_with_watchman_configured() {
    let Some(f) = Fixture::git_with_base() else {
        return;
    };
    f.jj(&[
        "--ignore-working-copy",
        "config",
        "set",
        "--repo",
        "fsmonitor.backend",
        "watchman",
    ]);
    let state = f.snapshot_state();
    support::named_export(f.archive(&["-r", "@", "clean"]));
    assert_eq!(support::disk_file(&f.out.join("clean"), "README.md"), BASE);

    f.write("README.md", b"local edit\n");
    support::assert_unrecorded_changes(&support::diagnostic(f.archive(&["-r", "@", "refused"])));
    support::assert_names(&f.out, &["clean"]);
    f.assert_state_unchanged(&state);
    assert_eq!(
        f.jj(&[
            "--ignore-working-copy",
            "config",
            "get",
            "fsmonitor.backend"
        ])
        .trim(),
        "watchman"
    );
}

#[test]
fn checks_the_resolved_commit_regardless_of_revset_spelling() {
    let Some(f) = Fixture::git() else { return };
    f.write("README.md", BASE);
    f.write(".gitignore", b"**/ignored.rs\n");
    f.jj(&["commit", "-m", "base"]);
    f.jj(&["bookmark", "create", "release", "-r", "@-"]);
    f.jj(&["tag", "set", "release-tag", "-r", "@-"]);
    f.jj(&[
        "config",
        "set",
        "--repo",
        "snapshot.auto-track",
        r#"'root-glob:"src/**/*.rs"'"#,
    ]);
    f.jj(&[
        "config",
        "set",
        "--repo",
        r#"revset-aliases."work()""#,
        "'@'",
    ]);
    let recorded_contents = b"recorded in @ only\n";
    f.write("README.md", recorded_contents);
    f.jj(&["status"]);
    let recorded = f.commit_id("@");
    let state = f.snapshot_state();

    f.write("src/deep/ignored.rs", b"matched but ignored\n");
    f.write("src/deep/unmatched.txt", b"not an rs file\n");
    f.write("outside.rs", b"not under src\n");
    support::named_export(f.archive(&["-r", "@", "clean"]));
    support::assert_names(&f.out.join("clean"), &[".gitignore", "README.md"]);
    assert_eq!(
        support::disk_file(&f.out.join("clean"), "README.md"),
        recorded_contents
    );

    // Only the eligible untracked file makes the tree dirty.
    f.write("src/deep/new.rs", b"eligible file\n");
    for rev in ["@", "work()", recorded.as_str()] {
        support::assert_unrecorded_changes(&support::diagnostic(
            f.archive(&["-r", rev, "refused"]),
        ));
    }
    support::assert_names(&f.out, &["clean"]);

    // Historical selections must not check the dirty workspace, even on export failure.
    support::named_export(f.archive(&["parent"]));
    support::assert_names(&f.out.join("parent"), &[".gitignore", "README.md"]);
    assert_eq!(support::disk_file(&f.out.join("parent"), "README.md"), BASE);
    for (dest, rev) in [
        ("bookmarked", "release".to_owned()),
        ("tagged", "release-tag".to_owned()),
        ("change-id", f.change_id("@-")),
        ("commit-id", f.commit_id("@-")),
    ] {
        support::named_export(f.archive(&["-r", &rev, dest]));
        support::assert_names(&f.out.join(dest), &[".gitignore", "README.md"]);
        assert_eq!(support::disk_file(&f.out.join(dest), "README.md"), BASE);
    }
    support::diagnostic(f.archive(&["not-published.tar", "root:absent"]));
    assert!(!f.out.join("not-published.tar").exists());

    support::named_export(f.archive(&["--ignore-working-copy", "-r", "work()", "recorded"]));
    support::assert_names(&f.out.join("recorded"), &[".gitignore", "README.md"]);
    assert_eq!(
        support::disk_file(&f.out.join("recorded"), "README.md"),
        recorded_contents
    );
    assert_eq!(f.commit_id("@"), recorded);
    f.assert_state_unchanged(&state);
    assert_eq!(
        support::disk_file(&f.repo, "src/deep/new.rs"),
        b"eligible file\n"
    );

    f.jj(&["status"]);
    let updated = f.commit_id("@");
    assert_ne!(updated, recorded);
    assert_eq!(
        f.recorded_files(),
        BTreeSet::from([
            ".gitignore".to_owned(),
            "README.md".to_owned(),
            "src/deep/new.rs".to_owned(),
        ])
    );
    // The new full ID and alias both select clean @.
    let state = f.snapshot_state();
    for (dest, rev) in [
        ("retried-alias", "work()"),
        ("retried-id", updated.as_str()),
    ] {
        support::named_export(f.archive(&["-r", rev, dest]));
        assert_eq!(
            support::disk_file(&f.out.join(dest), "src/deep/new.rs"),
            b"eligible file\n"
        );
    }
    f.assert_state_unchanged(&state);
}

#[test]
fn refuses_to_export_descendants_of_a_dirty_working_copy() {
    let Some(f) = Fixture::git() else { return };
    f.write("a.txt", BASE);
    f.jj(&["commit", "-m", "base"]);
    let base = f.commit_id("@-");
    f.write("b.txt", b"tip only\n");
    f.jj(&["commit", "-m", "tip"]);
    f.jj(&["bookmark", "create", "tip", "-r", "@-"]);
    f.jj(&["edit", &base]);
    let tip = f.commit_id("tip");
    let state = f.snapshot_state();

    support::named_export(f.archive(&["-r", "tip", "clean"]));
    support::assert_names(&f.out.join("clean"), &["a.txt", "b.txt"]);
    assert_eq!(support::disk_file(&f.out.join("clean"), "a.txt"), BASE);

    f.write("a.txt", b"local edit\n");
    for rev in ["tip", tip.as_str()] {
        support::assert_unrecorded_changes(&support::diagnostic(
            f.archive(&["-r", rev, "refused"]),
        ));
    }
    support::assert_names(&f.out, &["clean"]);
    support::named_export(f.archive(&["--ignore-working-copy", "-r", "tip", "recorded"]));
    assert_eq!(support::disk_file(&f.out.join("recorded"), "a.txt"), BASE);
    f.assert_state_unchanged(&state);

    f.jj(&["status"]);
    assert_ne!(f.commit_id("tip"), tip);
    support::named_export(f.archive(&["-r", "tip", "retried"]));
    support::assert_names(&f.out.join("retried"), &["a.txt", "b.txt"]);
    assert_eq!(
        support::disk_file(&f.out.join("retried"), "a.txt"),
        b"local edit\n"
    );
}

#[test]
fn checks_only_the_working_copy_selected_with_repository_option() {
    let Some(f) = Fixture::git_with_base() else {
        return;
    };
    let linked = f.out.parent().unwrap().join("linked");
    let linked_path = linked.to_str().unwrap();
    f.jj(&["workspace", "add", "--name", "linked", linked_path]);
    let original_primary = f.commit_id("@");
    let original_linked = f.commit_id("linked@");
    assert_ne!(original_primary, original_linked);
    let primary_state = f.snapshot_state();
    let linked_state = support::working_copy_state(&linked);
    let from_workspace = |cwd: &Path, workspace: &Path, rev: &str, dest: &str| {
        f.archive_from(
            cwd,
            &[
                "-R",
                workspace.to_str().unwrap(),
                "-r",
                rev,
                f.out.join(dest).to_str().unwrap(),
            ],
        )
    };

    f.write("README.md", b"primary workspace edit\n");
    support::named_export(from_workspace(&f.repo, &linked, "@", "clean-linked"));
    assert_eq!(
        support::disk_file(&f.out.join("clean-linked"), "README.md"),
        BASE
    );

    fs::write(linked.join("README.md"), b"linked workspace edit\n").unwrap();
    for (cwd, workspace) in [(&f.repo, &linked), (&linked, &f.repo)] {
        support::assert_unrecorded_changes(&support::diagnostic(from_workspace(
            cwd, workspace, "@", "refused",
        )));
    }
    support::assert_names(&f.out, &["clean-linked"]);

    // `linked@` only triggers a scan when the linked workspace is selected.
    support::named_export(from_workspace(
        &linked,
        &f.repo,
        "linked@",
        "other-workspace",
    ));
    assert_eq!(
        support::disk_file(&f.out.join("other-workspace"), "README.md"),
        BASE
    );
    support::assert_unrecorded_changes(&support::diagnostic(from_workspace(
        &f.repo, &linked, "linked@", "refused",
    )));
    assert_eq!(f.commit_id("@"), original_primary);
    assert_eq!(f.commit_id("linked@"), original_linked);
    f.assert_state_unchanged(&primary_state);
    assert_eq!(support::working_copy_state(&linked), linked_state);
    support::assert_names(&f.out, &["clean-linked", "other-workspace"]);
}

#[test]
fn exports_clean_immutable_working_copy_without_persisting_scan_state() {
    for layout in ["--colocate", "--no-colocate"] {
        let Some(f) = Fixture::new(&["git", "init", layout]) else {
            return;
        };
        f.write("a.txt", BASE);
        f.jj(&["commit", "-m", "base"]);
        let working_copy = f.make_working_copy_immutable();
        let state = f.snapshot_state();

        // Force a refreshed file-state entry without changing the tree.
        fs::File::open(f.repo.join("a.txt"))
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(COMMIT_TIME))
            .unwrap();
        support::named_export(f.archive(&["-r", "@", "clean"]));
        assert_eq!(support::disk_file(&f.out.join("clean"), "a.txt"), BASE);
        f.assert_state_unchanged(&state);

        f.write("a.txt", b"local edit\n");
        support::assert_unrecorded_changes(&support::diagnostic(f.archive(&[
            "-r",
            "@",
            "refused.tar",
        ])));
        support::assert_names(&f.out, &["clean"]);
        support::named_export(f.archive(&["--ignore-working-copy", "-r", "@", "recorded"]));
        assert_eq!(support::disk_file(&f.out.join("recorded"), "a.txt"), BASE);
        assert_eq!(f.commit_id("@"), working_copy);
        f.assert_state_unchanged(&state);
        assert_eq!(support::disk_file(&f.repo, "a.txt"), b"local edit\n");

        f.jj(&["status"]);
        assert_eq!(f.commit_id("@-"), working_copy);
        support::named_export(f.archive(&["-r", "@", "synced"]));
        assert_eq!(
            support::disk_file(&f.out.join("synced"), "a.txt"),
            b"local edit\n"
        );
    }
}

#[test]
fn checks_staleness_only_when_checking_the_working_copy() {
    let Some(f) = Fixture::git_with_base() else {
        return;
    };
    let base = f.commit_id("@-");
    f.write("README.md", b"checkout before it became stale\n");
    f.jj(&["commit", "-m", "second"]);
    f.jj(&["--ignore-working-copy", "new", &base]);
    let heads = f.operation_heads();
    assert_eq!(heads.len(), 1);
    f.write("pending.txt", b"unsnapshotted local contents\n");
    let state = support::working_copy_state(&f.repo);
    let recorded = f.commit_id("@");

    let message = support::diagnostic(f.archive(&["-r", "@", "out.tar"]));
    assert!(
        message.contains("Error: the working copy is stale;")
            && message.contains("jj workspace update-stale")
            && message.contains("retry"),
        "{message}"
    );
    assert!(support::names(&f.out).is_empty());
    support::named_export(f.archive(&["parent"]));
    support::named_export(f.archive(&["--ignore-working-copy", "-r", "@", "recorded"]));
    for dest in ["parent", "recorded"] {
        support::assert_names(&f.out.join(dest), &["README.md"]);
        assert_eq!(support::disk_file(&f.out.join(dest), "README.md"), BASE);
    }
    assert_eq!(f.operation_heads(), heads);
    assert_eq!(f.commit_id("@"), recorded);
    assert_eq!(support::working_copy_state(&f.repo), state);
    assert_eq!(
        support::disk_file(&f.repo, "README.md"),
        b"checkout before it became stale\n"
    );
    assert_eq!(
        support::disk_file(&f.repo, "pending.txt"),
        b"unsnapshotted local contents\n"
    );
}

#[test]
fn exports_historical_commits_missing_from_the_current_index() {
    let Some(f) = Fixture::git_with_base() else {
        return;
    };
    let base_op = f.operation_heads().into_iter().next().unwrap();

    let historical_contents = b"contents from the historical operation\n";
    f.write("README.md", historical_contents);
    f.jj(&["commit", "-m", "historical"]);
    let historical_op = f.operation_heads().into_iter().next().unwrap();
    f.jj(&["op", "restore", &base_op]);
    f.jj(&["op", "abandon", &format!("..{historical_op}")]);
    f.jj(&["debug", "reindex"]);

    let revset = format!("at_operation({historical_op}, @-)");
    let state = f.snapshot_state();
    support::named_export(f.archive(&["-r", &revset, "historical"]));
    assert_eq!(
        support::disk_file(&f.out.join("historical"), "README.md"),
        historical_contents
    );
    f.assert_state_unchanged(&state);
}

#[test]
fn gives_recovery_hints_for_abandoned_working_copy_operation() {
    let Some(f) = Fixture::new(&["debug", "init-simple"]) else {
        return;
    };
    f.write("README.md", BASE);
    f.jj(&["commit", "-m", "base"]);
    let old_op = f.operation_heads().into_iter().next().unwrap();
    f.jj(&["--ignore-working-copy", "describe", "-m", "new head"]);
    f.jj(&["--ignore-working-copy", "op", "abandon", &old_op]);

    let message = support::diagnostic(f.archive(&["-r", "@", "refused"]));
    let hint = format!("`jj op integrate {}`", &old_op[..12]);
    assert!(message.contains(&hint), "{message}");

    f.jj(&["--ignore-working-copy", "util", "gc", "--expire=now"]);
    let message = support::diagnostic(f.archive(&["-r", "@", "refused"]));
    assert!(
        message.contains("could not read the working copy's operation"),
        "{message}"
    );
    assert!(message.contains("`jj workspace update-stale`"), "{message}");
    assert!(message.contains(&old_op), "{message}");
    assert!(support::names(&f.out).is_empty());
}
