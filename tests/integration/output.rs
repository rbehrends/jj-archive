use crate::support;
use crate::support::{BASE, Entry, Fixture, Format};
use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;

#[test]
fn reports_read_failure_after_streaming_tar_members() {
    let Some(f) = Fixture::new(&["debug", "init-simple"]) else {
        return;
    };
    let first_contents = vec![b'a'; 32 * 1024];
    let missing_contents = b"contents of the unavailable member\n";
    f.write("a.txt", &first_contents);
    f.write("z.txt", missing_contents);
    f.jj(&["commit", "-m", "test streaming export"]);

    // Remove the second file's blob from the disposable repo without changing its tree.
    let missing_blob = fs::read_dir(f.repo.join(".jj/repo/store/files"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| fs::read(path).unwrap() == missing_contents)
        .expect("fixture must have stored the second file's blob");
    fs::remove_file(missing_blob).unwrap();

    let output = f.archive(&["--ignore-working-copy", "-t", "tar", "-p", "", "-"]);
    assert!(!output.status.success(), "export unexpectedly succeeded");
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("z.txt"), "{error}");

    let mut archive = tar::Archive::new(output.stdout.as_slice());
    let mut first = archive.entries().unwrap().next().unwrap().unwrap();
    assert_eq!(first.path_bytes().as_ref(), b"a.txt");
    let mut contents = Vec::new();
    first.read_to_end(&mut contents).unwrap();
    assert_eq!(contents, first_contents);

    fs::write(f.out.join("existing.tar"), BASE).unwrap();
    fs::create_dir(f.out.join("existing-tree")).unwrap();
    fs::write(f.out.join("existing-tree/a.txt"), BASE).unwrap();
    for dest in ["existing.tar", "existing-tree"] {
        let error = support::diagnostic(f.archive(&["--overwrite", dest]));
        assert!(error.contains("z.txt"), "{error}");
    }
    support::assert_names(&f.out, &["existing-tree", "existing.tar"]);
    support::assert_names(&f.out.join("existing-tree"), &["a.txt"]);
    assert_eq!(support::disk_file(&f.out, "existing.tar"), BASE);
    assert_eq!(support::disk_file(&f.out, "existing-tree/a.txt"), BASE);
}

#[test]
fn rejects_suffix_only_archive_destinations_before_checking_working_copy() {
    let Some(f) = Fixture::git_with_base() else {
        return;
    };
    let heads = f.operation_heads();
    f.write("README.md", b"local edit\n");

    for suffix in [
        ".tar", ".tgz", ".tar.gz", ".tbz2", ".tar.bz2", ".txz", ".tar.xz", ".tzst", ".tar.zst",
        ".zip",
    ] {
        let error = support::diagnostic(f.archive(&["-r", "@", suffix]));
        assert!(
            error.contains("needs a name before its suffix") && error.contains(suffix),
            "{error}"
        );
    }
    for args in [
        &["-r", "@", "-p", "", ".tar.gz"][..],
        &["-r", "@", "--prefix", "bundle", ".zip"],
        &["-r", "@", "-t", "tar", "-o", ".zip"],
    ] {
        let error = support::diagnostic(f.archive(args));
        assert!(error.contains("needs a name before its suffix"), "{error}");
    }
    assert_eq!(f.operation_heads(), heads);
    assert!(support::names(&f.out).is_empty());

    support::named_export(f.archive(&[".release.tar.gz"]));
    Format::Tgz.check(
        &fs::read(f.out.join(".release.tar.gz")).unwrap(),
        ".release",
        &BTreeMap::from([("README.md", Entry::File(BASE, 0o644))]),
    );
    support::named_export(f.archive(&["-t", "files", ".zip"]));
    assert_eq!(support::disk_file(&f.out.join(".zip"), "README.md"), BASE);
}

#[test]
fn rejects_unknown_suffixes_unless_type_is_explicit() {
    let Some(f) = Fixture::git_with_base() else {
        return;
    };
    let heads = f.operation_heads();
    f.write("README.md", b"local edit\n");

    for (dest, suffix) in [
        ("bundle.tzg", ".tzg"),
        ("bundle.TGZ", ".TGZ"),
        ("bundle.", "."),
        ("project-1.2.3", ".3"),
        ("project-1.2.3-dev", ".3-dev"),
        ("project-2026.10A", ".10A"),
    ] {
        let error = support::diagnostic(f.archive(&["-r", "@", dest]));
        assert!(
            error.contains(&format!(
                "unrecognized output suffix {suffix:?} in {dest:?}"
            )),
            "{error}"
        );
        assert!(
            error.contains("-t files") && error.contains("--type"),
            "{error}"
        );
    }
    assert_eq!(f.operation_heads(), heads);
    assert!(support::names(&f.out).is_empty());
    let error = support::diagnostic(f.archive(&["--overwrite", "bundle.tzg"]));
    assert!(error.contains("unrecognized output suffix"), "{error}");

    fs::create_dir(f.out.join("parent.with.dots")).unwrap();
    for args in [
        &["parent.with.dots/tree"][..],
        &[".hidden"],
        &["-t", "files", "bundle.tzg"],
        &["-t", "files", "project-2026.10A"],
    ] {
        support::named_export(f.archive(args));
        let dest = args.last().unwrap();
        assert_eq!(support::disk_file(&f.out.join(dest), "README.md"), BASE);
    }
    support::named_export(f.archive(&["-t", "tar", "bundle.custom"]));
    Format::Tar.check(
        &fs::read(f.out.join("bundle.custom")).unwrap(),
        "bundle.custom",
        &BTreeMap::from([("README.md", Entry::File(BASE, 0o644))]),
    );
}

fn export_with_umask(f: &Fixture, mask: &str, args: &[&str]) {
    support::named_export(support::run(
        f.command("sh", &f.out)
            .args([
                "-c",
                r#"umask "$1" && shift && exec "$@""#,
                "jj-archive-with-umask",
                mask,
                env!("CARGO_BIN_EXE_jj-archive"),
                "-R",
            ])
            .arg(&f.repo)
            .args(args),
    ));
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o7777
}

#[test]
fn publishes_named_archives_with_permissions_masked_by_umask() {
    let Some(f) = Fixture::git_with_base() else {
        return;
    };

    for (mask, expected_mode, destination) in [
        ("022", 0o644, "shared.tar.gz"),
        ("077", 0o600, "private.zip"),
    ] {
        export_with_umask(&f, mask, &[destination]);
        assert_eq!(
            mode(&f.out.join(destination)) & 0o777,
            expected_mode,
            "umask {mask}"
        );
    }
}

#[test]
fn directory_exports_and_merges_respect_umask() {
    let Some(f) = Fixture::git() else { return };
    f.write("plain.txt", BASE);
    f.write("sub/run", BASE);
    fs::set_permissions(f.repo.join("sub/run"), fs::Permissions::from_mode(0o755)).unwrap();
    f.jj(&["commit", "-m", "base"]);

    for (mask, file_mode, directory_mode) in [("077", 0o600, 0o700), ("002", 0o664, 0o775)] {
        let tree = format!("tree-{mask}");
        export_with_umask(&f, mask, &[&tree]);
        assert_eq!(mode(&f.out.join(&tree)) & 0o777, directory_mode);

        let merged = format!("merged-{mask}");
        let root = f.out.join(&merged);
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(root.join("plain.txt"), b"old").unwrap();
        export_with_umask(&f, mask, &["-O", &merged]);
        assert_eq!(mode(&root) & 0o777, 0o755);
        assert_eq!(support::disk_file(&root, "plain.txt"), BASE);

        for dest in [&tree, &merged] {
            let root = f.out.join(dest);
            support::assert_names(&root, &["plain.txt", "sub"]);
            assert_eq!(mode(&root.join("plain.txt")) & 0o777, file_mode, "{dest}");
            assert_eq!(mode(&root.join("sub")) & 0o777, directory_mode, "{dest}");
            assert_eq!(
                mode(&root.join("sub/run")) & 0o777,
                directory_mode,
                "{dest}"
            );
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn new_export_directories_preserve_inherited_setgid() {
    let Some(f) = Fixture::git() else { return };
    f.write("sub/file", BASE);
    f.jj(&["commit", "-m", "base"]);

    fs::set_permissions(&f.out, fs::Permissions::from_mode(0o2755)).unwrap();
    fs::create_dir(f.out.join("merged")).unwrap();
    export_with_umask(&f, "002", &["tree"]);
    export_with_umask(&f, "002", &["-O", "merged"]);
    for path in ["tree", "tree/sub", "merged/sub"] {
        assert_eq!(mode(&f.out.join(path)), 0o2775, "{path}");
    }
}

#[test]
fn overwrites_regular_files_and_merges_directories_without_deleting_extras() {
    let Some(f) = Fixture::git() else { return };
    f.write("a.txt", BASE);
    f.write("nested/add.txt", BASE);
    symlink("a.txt", f.repo.join("link")).unwrap();
    f.jj(&["commit", "-m", "base"]);

    let tree = f.out.join("tree");
    fs::create_dir_all(tree.join("nested")).unwrap();
    fs::set_permissions(&tree, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(tree.join("a.txt"), b"old").unwrap();
    fs::hard_link(tree.join("a.txt"), tree.join("nested/keep.txt")).unwrap();
    support::named_export(f.archive(&["-O", "-o", "tree"]));
    support::assert_names(&tree, &["a.txt", "link", "nested"]);
    support::assert_names(&tree.join("nested"), &["add.txt", "keep.txt"]);
    assert_eq!(support::disk_file(&tree, "a.txt"), BASE);
    assert_eq!(support::disk_file(&tree, "nested/add.txt"), BASE);
    assert_eq!(support::disk_file(&tree, "nested/keep.txt"), b"old");
    assert_eq!(
        fs::read_link(tree.join("link")).unwrap(),
        Path::new("a.txt")
    );
    assert_eq!(
        fs::metadata(&tree).unwrap().permissions().mode() & 0o777,
        0o700
    );

    fs::write(f.out.join("bundle.tar"), b"old archive").unwrap();
    support::named_export(f.archive(&["--overwrite", "bundle.tar", "root:a.txt"]));
    Format::Tar.check(
        &fs::read(f.out.join("bundle.tar")).unwrap(),
        "bundle",
        &BTreeMap::from([("a.txt", Entry::File(BASE, 0o644))]),
    );
}

#[test]
fn refuses_type_conflicts_and_symlinks_when_overwriting() {
    let Some(f) = Fixture::git() else { return };
    f.write("a.txt", BASE);
    f.write("nested/b.txt", BASE);
    f.jj(&["commit", "-m", "base"]);

    fs::create_dir(f.out.join("directory.tar")).unwrap();
    fs::write(f.out.join("regular"), b"old").unwrap();
    symlink("directory.tar", f.out.join("linked-tree")).unwrap();
    symlink("regular", f.out.join("linked.tar")).unwrap();
    for (dest, expected) in [
        ("directory.tar", "a regular file"),
        ("regular", "a directory"),
        ("linked-tree", "a directory"),
        ("linked.tar", "a regular file"),
    ] {
        let error = support::diagnostic(f.archive(&["--overwrite", dest]));
        assert!(error.contains(dest) && error.contains(expected), "{error}");
    }
    let error = support::diagnostic(f.archive(&["--overwrite", "-t", "tar", "-"]));
    assert!(error.contains("on-disk destination"), "{error}");
    assert!(support::names(&f.out.join("directory.tar")).is_empty());
    assert_eq!(support::disk_file(&f.out, "regular"), b"old");

    let tree = f.out.join("tree");
    fs::create_dir_all(tree.join("nested/b.txt")).unwrap();
    fs::write(tree.join("a.txt"), b"old").unwrap();
    let error = support::diagnostic(f.archive(&["--overwrite", "tree"]));
    assert!(
        error.contains("b.txt") && error.contains("incompatible"),
        "{error}"
    );
    assert!(tree.join("nested/b.txt").is_dir());
    assert_eq!(support::disk_file(&tree, "a.txt"), b"old");

    fs::remove_dir_all(tree.join("nested")).unwrap();
    fs::write(tree.join("nested"), b"old nested").unwrap();
    let error = support::diagnostic(f.archive(&["--overwrite", "tree"]));
    assert!(
        error.contains("nested") && error.contains("incompatible"),
        "{error}"
    );
    assert_eq!(support::disk_file(&tree, "nested"), b"old nested");

    fs::remove_file(tree.join("nested")).unwrap();
    symlink("../directory.tar", tree.join("nested")).unwrap();
    let error = support::diagnostic(f.archive(&["--overwrite", "tree"]));
    assert!(
        error.contains("nested") && error.contains("incompatible"),
        "{error}"
    );
    assert!(support::names(&f.out.join("directory.tar")).is_empty());
    assert_eq!(support::disk_file(&tree, "a.txt"), b"old");
    support::assert_names(&tree, &["a.txt", "nested"]);

    fs::remove_file(tree.join("nested")).unwrap();
    fs::rename(tree.join("a.txt"), tree.join("saved.txt")).unwrap();
    fs::rename(tree.join("saved.txt"), tree.join("A.TXT")).unwrap();
    if tree.join("a.txt").exists() {
        let error = support::diagnostic(f.archive(&["--overwrite", "tree"]));
        assert!(error.contains("aliases an existing path"), "{error}");
        assert_eq!(support::disk_file(&tree, "A.TXT"), b"old");
        support::assert_names(&tree, &["A.TXT"]);
    }
}

#[test]
fn rejects_directory_syntax_for_archive_destinations_before_exporting() {
    let Some(f) = Fixture::git_with_base() else {
        return;
    };
    let heads = f.operation_heads();
    f.write("README.md", b"local edit\n");
    fs::write(f.out.join("existing.tar"), b"old archive").unwrap();
    fs::create_dir(f.out.join("tree")).unwrap();

    for (args, hint) in [
        (&["-r", "@", "new.tar/"][..], "remove the trailing slash"),
        (&["-r", "@", "new.tar/."], "remove the final `/.`"),
        (
            &["-r", "@", "-O", "existing.tar///"],
            "remove the trailing slash",
        ),
        (
            &["-r", "@", "-O", "existing.tar/./"],
            "remove the final `/.`",
        ),
        (
            &["-r", "@", "-t", "tar", "-o", "custom/"],
            "remove the trailing slash",
        ),
        (&["-r", "@", "-O", "tree/."], "remove the final `/.`"),
    ] {
        let error = support::diagnostic(f.archive(args));
        assert!(
            error.contains(hint) && error.contains(args.last().unwrap()),
            "{error}"
        );
    }
    assert_eq!(f.operation_heads(), heads);
    support::assert_names(&f.out, &["existing.tar", "tree"]);
    assert_eq!(support::disk_file(&f.out, "existing.tar"), b"old archive");
    assert!(support::names(&f.out.join("tree")).is_empty());

    support::named_export(f.archive(&["-O", "tree/"]));
    assert_eq!(support::disk_file(&f.out.join("tree"), "README.md"), BASE);
}

#[test]
fn merging_into_the_current_directory_requires_an_explicit_name() {
    let Some(f) = Fixture::git_with_base() else {
        return;
    };

    for dest in [".", ".."] {
        let error = support::diagnostic(f.archive(&["-O", "-o", dest]));
        assert!(
            error.contains(&format!("invalid destination {dest:?}")),
            "{error}"
        );
        assert!(error.contains("use -o \"$PWD\""), "{error}");
    }
    assert!(support::names(&f.out).is_empty());

    support::named_export(f.archive(&["-O", "-o", f.out.to_str().unwrap()]));
    assert_eq!(support::disk_file(&f.out, "README.md"), BASE);
}

#[test]
fn refuses_clobbering_and_does_not_publish_failed_exports() {
    let Some(f) = Fixture::git_with_base() else {
        return;
    };
    fs::write(f.out.join("existing.tar"), b"preserve this file").unwrap();
    fs::create_dir(f.out.join("existing-dir")).unwrap();
    fs::create_dir(f.out.join("directory.zip")).unwrap();
    symlink("missing-target", f.out.join("dangling.tar")).unwrap();
    symlink("missing-target", f.out.join("dangling-tree")).unwrap();
    let before = support::names(&f.out);

    for dest in [
        "existing.tar",
        "existing-dir",
        "directory.zip",
        "dangling.tar",
        "dangling-tree",
        "no-parent/new.tar",
        "no-parent/tree",
    ] {
        support::diagnostic(f.archive(&[dest]));
    }
    for prefix in [
        "/absolute",
        "C:drive",
        "C:/drive",
        ".",
        "a/./b",
        "a/../b",
        r"\rooted",
        r"a\../b",
    ] {
        support::diagnostic(f.archive(&["-p", prefix, "unsafe.tar"]));
    }
    for args in [
        &["-p", "", "tree"][..],
        &["-"],
        &["-t", "files", "-"],
        &["-t", "unknown", "unpublished"],
        &["unpublished.zip", "root:absent"],
        &["unpublished.tar", "bad("],
        &["-r", "none()", "unpublished.tar"],
        &["-r", "@ | @-", "unpublished.tar"],
        &["-r", "bad(", "unpublished.tar"],
        &["-r", "root()", "unpublished.tar"],
        &["--quiet", "unpublished.tar"],
        &["--no-pager", "unpublished.tar"],
    ] {
        support::diagnostic(f.archive(args));
    }
    support::diagnostic(f.archive_from(&f.out, &["no-workspace.tar"]));

    assert_eq!(
        support::names(&f.out),
        before,
        "failed export left output or staging artifacts"
    );
    assert_eq!(
        support::disk_file(&f.out, "existing.tar"),
        b"preserve this file"
    );
    assert!(support::names(&f.out.join("existing-dir")).is_empty());
    assert!(support::names(&f.out.join("directory.zip")).is_empty());
    for path in ["dangling.tar", "dangling-tree"] {
        assert_eq!(
            fs::read_link(f.out.join(path)).unwrap(),
            Path::new("missing-target")
        );
    }
}
