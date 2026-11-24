use crate::support;
use crate::support::{BASE, Entry, Fixture, Format};
use std::collections::BTreeMap;
use std::fs;

#[test]
fn warns_when_trunk_falls_back_to_root() {
    let Some(f) = Fixture::git_with_base() else {
        return;
    };
    f.jj(&[
        "config",
        "set",
        "--repo",
        r#"revset-aliases."trunk()""#,
        "'missing_trunk_bookmark'",
    ]);

    let output = f.archive(&["-r", "children(trunk()) & @-", "-t", "tar", "-p", "", "-"]);
    support::assert_success(&output);
    let warnings = String::from_utf8_lossy(&output.stderr);
    for expected in [
        "Failed to resolve `revset-aliases.trunk()`",
        "missing_trunk_bookmark",
        "The `trunk()` alias is temporarily set to `root()`.",
        "Use `jj config edit --repo` to adjust the `trunk()` alias.",
    ] {
        assert!(warnings.contains(expected), "{warnings}");
    }
    let entries = BTreeMap::from([("README.md", Entry::File(BASE, 0o644))]);
    Format::Tar.check(&output.stdout, "", &entries);
}

#[test]
fn reports_workspace_revset_warnings_once_without_mixing_them_into_stdout() {
    let Some(f) = Fixture::git_with_base() else {
        return;
    };
    for key in [
        r#"revset-aliases."immutable_heads()""#,
        "revsets.short-prefixes",
    ] {
        f.jj(&["config", "set", "--repo", key, r#"'diff_contains("TODO")'"#]);
    }

    let entries = BTreeMap::from([("README.md", Entry::File(BASE, 0o644))]);
    for (trunk, expected_fallback) in [("'root()'", false), ("'missing_trunk_bookmark'", true)] {
        f.jj(&[
            "config",
            "set",
            "--repo",
            r#"revset-aliases."trunk()""#,
            trunk,
        ]);
        let output = f.archive(&["--ignore-working-copy", "-t", "tar", "-p", "", "-"]);
        support::assert_success(&output);
        let warnings = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            warnings.contains("Failed to resolve `revset-aliases.trunk()`"),
            expected_fallback,
            "{warnings}"
        );
        for heading in [
            "In `revset-aliases.immutable_heads()`",
            "In `revsets.short-prefixes`",
        ] {
            assert_eq!(warnings.matches(heading).count(), 1, "{warnings}");
        }
        assert_eq!(
            warnings.matches("diff_contains() is deprecated").count(),
            2,
            "{warnings}"
        );
        Format::Tar.check(&output.stdout, "", &entries);
    }
}

#[test]
fn reports_legacy_config_and_deprecated_key_migrations() {
    let Some(f) = Fixture::git_with_base() else {
        return;
    };
    f.write(
        ".jj/workspace-config.toml",
        b"[git]\nsign-on-push = false\n",
    );

    let output = f.archive(&["--ignore-working-copy", "recorded"]);
    support::assert_success(&output);
    assert!(output.stdout.is_empty());
    let warnings = String::from_utf8_lossy(&output.stderr);
    assert!(
        warnings.contains("has been migrated from") && warnings.contains("workspace-config.toml"),
        "{warnings}"
    );
    assert!(
        warnings.contains("Deprecated") && warnings.contains("git.sign-on-push"),
        "{warnings}"
    );
    assert_eq!(
        support::disk_file(&f.out.join("recorded"), "README.md"),
        BASE
    );
}

#[test]
fn checks_colocated_git_head_independently_of_the_working_copy_scan() {
    let Some(f) = Fixture::new(&["git", "init", "--colocate"]) else {
        return;
    };
    f.write("a.txt", BASE);
    f.jj(&["commit", "-m", "base"]);
    let base = f.commit_id("@-");
    f.run_git(&["switch", "-c", "other"]);
    f.write("a.txt", b"other contents\n");
    f.write("b.txt", b"only on other\n");
    f.run_git(&["add", "a.txt", "b.txt"]);
    f.run_git(&["commit", "-m", "other"]);
    f.run_git(&["switch", "--detach", &base]);
    f.jj(&["status"]);
    let heads = f.operation_heads();
    let working_copy = f.commit_id("@");

    f.run_git(&["switch", "other"]);
    let git_index_path = f.repo.join(".git/index");
    let git_index = fs::read(&git_index_path).unwrap();
    let state = support::working_copy_state(&f.repo);
    for args in [
        &["-r", "@", "refused.tar"][..],
        &["refused.tar"],
        &["-r", "root()", "refused.tar"],
    ] {
        let error = support::diagnostic(f.archive(args));
        assert!(
            error.contains("Git HEAD differs") && error.contains("jj status"),
            "{error}"
        );
    }
    assert!(support::names(&f.out).is_empty());
    assert_eq!(f.operation_heads(), heads);
    assert_eq!(f.commit_id("@"), working_copy);
    assert_eq!(support::disk_file(&f.repo, "a.txt"), b"other contents\n");

    support::named_export(f.archive(&["--ignore-working-copy", "recorded-parent"]));
    support::named_export(f.archive(&["--ignore-working-copy", "-r", "@", "recorded"]));
    for dest in ["recorded-parent", "recorded"] {
        support::assert_names(&f.out.join(dest), &["a.txt"]);
        assert_eq!(support::disk_file(&f.out.join(dest), "a.txt"), BASE);
    }
    assert_eq!(f.operation_heads(), heads);
    assert_eq!(support::working_copy_state(&f.repo), state);
    assert_eq!(fs::read(&git_index_path).unwrap(), git_index);

    f.jj(&["status"]);
    let state = f.snapshot_state();
    let git_index = fs::read(&git_index_path).unwrap();
    support::named_export(f.archive(&["synced-parent"]));
    support::named_export(f.archive(&["-r", "@", "synced"]));
    for dest in ["synced-parent", "synced"] {
        support::assert_names(&f.out.join(dest), &["a.txt", "b.txt"]);
        assert_eq!(
            support::disk_file(&f.out.join(dest), "a.txt"),
            b"other contents\n"
        );
    }
    f.assert_state_unchanged(&state);
    assert_eq!(fs::read(&git_index_path).unwrap(), git_index);
}

#[test]
fn checks_colocated_working_copy_with_unborn_git_head() {
    let Some(f) = Fixture::new(&["git", "init", "--colocate"]) else {
        return;
    };
    f.write("a.txt", BASE);
    let state = f.snapshot_state();
    support::assert_unrecorded_changes(&support::diagnostic(f.archive(&["-r", "@", "refused"])));
    assert!(support::names(&f.out).is_empty());
    f.assert_state_unchanged(&state);

    f.jj(&["status"]);
    support::named_export(f.archive(&["-r", "@", "first"]));
    assert_eq!(support::disk_file(&f.out.join("first"), "a.txt"), BASE);
}

#[test]
fn refuses_to_integrate_divergent_operation_heads() {
    let Some(f) = Fixture::git_with_base() else {
        return;
    };
    let base_op = f.operation_heads().into_iter().next().unwrap();
    f.jj(&["describe", "-m", "first operation"]);
    f.jj(&[
        "--at-op",
        &base_op,
        "describe",
        "-m",
        "concurrent operation",
    ]);
    let heads = f.operation_heads();
    assert_eq!(
        heads.len(),
        2,
        "the fixture must have divergent operation heads"
    );
    f.write("pending.txt", b"should not be snapshotted\n");

    for args in [
        &["out.tar"][..],
        &["-r", "@", "out.tar"],
        &["--ignore-working-copy", "-r", "@", "out.tar"],
    ] {
        let message = support::diagnostic(f.archive(args));
        assert!(
            message.contains("jj"),
            "expected guidance to resolve operations with jj: {message}"
        );
        assert_eq!(f.operation_heads(), heads);
        assert_eq!(
            support::disk_file(&f.repo, "pending.txt"),
            b"should not be snapshotted\n"
        );
        assert!(support::names(&f.out).is_empty());
    }
}
