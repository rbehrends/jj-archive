use crate::support;
use crate::support::{BASE, Entry, Fixture, Format};
use std::collections::BTreeMap;
use std::fs;

#[test]
fn exports_all_formats_with_metadata_and_reproducible_bytes() {
    let Some(f) = Fixture::git() else { return };
    let entries = support::format_tree(&f);

    support::named_export(f.archive(&["tree"]));
    support::assert_directory(&f.out.join("tree"), &entries);

    fs::create_dir(f.out.join("again")).unwrap();
    for (name, format) in [
        ("bundle.tar", Format::Tar),
        ("bundle.tar.gz", Format::Tgz),
        ("bundle.tgz", Format::Tgz),
        ("bundle.tar.bz2", Format::Tbz2),
        ("bundle.tbz2", Format::Tbz2),
        ("bundle.tar.xz", Format::Txz),
        ("bundle.txz", Format::Txz),
        ("bundle.tar.zst", Format::Tzst),
        ("bundle.tzst", Format::Tzst),
        ("bundle.zip", Format::Zip),
    ] {
        support::named_export(f.archive(&[name]));
        let bytes = fs::read(f.out.join(name)).unwrap();
        format.check(&bytes, "bundle", &entries);
        let destination = format!("again/{name}");
        support::named_export(f.archive(&[&destination]));
        assert_eq!(
            bytes,
            fs::read(f.out.join(&destination)).unwrap(),
            "{name} was not reproducible"
        );
    }

    support::named_export(f.archive(&["-p", "bundle", "-c", "6", "xz-level-6.tar.xz"]));
    assert_eq!(
        fs::read(f.out.join("bundle.tar.xz")).unwrap(),
        fs::read(f.out.join("xz-level-6.tar.xz")).unwrap(),
        "default XZ output differs from explicit preset 6"
    );
}

#[test]
fn supports_format_overrides_literal_prefixes_and_stdout() {
    let Some(f) = Fixture::git() else { return };
    let entries = support::format_tree(&f);
    let commit = f.commit_id("@-");
    let prefix = format!("workspace-{}", &commit[..12]);

    for format in [
        Format::Tar,
        Format::Tgz,
        Format::Tbz2,
        Format::Txz,
        Format::Tzst,
        Format::Zip,
        Format::Uzip,
    ] {
        let output = support::archive_bytes(f.archive(&["--type", format.cli(), "-"]));
        format.check(&output, &prefix, &entries);
    }
    let output = support::archive_bytes(f.archive(&["-t", "tar", "-p", "", "-"]));
    Format::Tar.check(&output, "", &entries);

    support::named_export(f.archive(&[
        "--type",
        "tar",
        "--prefix",
        "nested/%literal/",
        "wrong.zip",
    ]));
    Format::Tar.check(
        &fs::read(f.out.join("wrong.zip")).unwrap(),
        "nested/%literal",
        &entries,
    );
    support::named_export(f.archive(&["-t", "zip", "name%literal.TAR"]));
    Format::Zip.check(
        &fs::read(f.out.join("name%literal.TAR")).unwrap(),
        "name%literal.TAR",
        &entries,
    );
    support::named_export(f.archive(&["-t", "uzip", "stored.zip"]));
    Format::Uzip.check(
        &fs::read(f.out.join("stored.zip")).unwrap(),
        "stored",
        &entries,
    );
    support::named_export(f.archive(&["-p", "", "flat.tar"]));
    Format::Tar.check(&fs::read(f.out.join("flat.tar")).unwrap(), "", &entries);

    for (args, path) in [
        (&["./-"][..], "-"),
        (&["-t", "files", "tree.TAR"][..], "tree.TAR"),
        (&["-t", "files", "tree.zip"][..], "tree.zip"),
    ] {
        support::named_export(f.archive(args));
        support::assert_directory(&f.out.join(path), &entries);
    }
}

#[test]
fn preserves_nonportable_unix_names_and_warns_only_for_archives() {
    let Some(f) = Fixture::git() else { return };
    let files: [(&str, &[u8]); 5] = [
        ("aux.txt", b"device name\n"),
        ("docs/c:notes.txt", b"colon\n"),
        (r"literal\backslash.txt", b"backslash\n"),
        ("trailing-dot.", b"dot\n"),
        ("trailing-space ", b"space\n"),
    ];
    for (path, bytes) in files {
        f.write(path, bytes);
    }
    f.jj(&["commit", "-m", "nonportable Unix filenames"]);

    support::named_export(f.archive(&["-t", "files", "tree"]));
    let tree = f.out.join("tree");
    support::assert_names(
        &tree,
        &[
            "aux.txt",
            "docs",
            r"literal\backslash.txt",
            "trailing-dot.",
            "trailing-space ",
        ],
    );
    support::assert_names(&tree.join("docs"), &["c:notes.txt"]);
    for (path, bytes) in files {
        assert_eq!(support::disk_file(&tree, path), bytes, "{path:?}");
    }

    f.jj(&["config", "set", "--repo", "ui.color", "\"always\""]);
    let entries = BTreeMap::from(files.map(|(path, bytes)| (path, Entry::File(bytes, 0o644))));
    let tar = f.archive(&["-t", "tar", "-p", "", "-"]);
    let zip = f.archive(&["bundle.zip"]);
    for output in [&tar, &zip] {
        support::assert_success(output);
        let warning = String::from_utf8_lossy(&output.stderr);
        assert!(
            warning.contains("Warning") && warning.contains("Windows") && warning.contains("\x1b["),
            "{warning}"
        );
        for &path in entries.keys() {
            // A diagnostic can show the literal name or escape its backslashes.
            assert!(
                warning.contains(path)
                    || warning.contains(path.escape_debug().to_string().as_str()),
                "missing {path:?} in {warning}"
            );
        }
    }
    Format::Tar.check(&tar.stdout, "", &entries);
    assert!(tar.stdout.ends_with(&[0; 1024]), "missing tar end blocks");
    assert!(zip.stdout.is_empty(), "named ZIP export wrote to stdout");
    Format::Zip.check(
        &fs::read(f.out.join("bundle.zip")).unwrap(),
        "bundle",
        &entries,
    );
}

#[test]
fn rejects_unsafe_effective_archive_names_without_output() {
    for path in [r"\rooted.txt", "C:drive.txt", r"docs/branch\../escape.txt"] {
        let Some(f) = Fixture::git() else { return };
        f.write(path, BASE);
        f.jj(&["commit", "-m", "literal Unix filename"]);

        support::named_export(f.archive(&["-t", "files", "tree"]));
        assert_eq!(
            support::disk_file(&f.out.join("tree"), path),
            BASE,
            "{path:?}"
        );

        for args in [
            ["-t", "tar", "-p", "", "-"],
            ["-t", "zip", "-p", "", "unsafe.zip"],
        ] {
            let error = support::diagnostic(f.archive(&args));
            assert!(error.contains("unsafe archive path"), "{path:?}: {error}");
        }
        support::assert_names(&f.out, &["tree"]);
    }
}

#[test]
fn rejects_unsafe_default_stdout_prefix_before_checking_working_copy() {
    let Some(mut f) = Fixture::git() else { return };
    let renamed = f.repo.with_file_name("C:workspace");
    fs::rename(&f.repo, &renamed).unwrap();
    f.repo = renamed;
    f.write("README.md", BASE);
    f.jj(&["commit", "-m", "base"]);
    f.write("README.md", b"local edit\n");

    let error = support::diagnostic(f.archive(&["-r", "@", "-t", "tar", "-"]));
    assert!(
        error.contains("invalid default archive prefix; specify --prefix"),
        "{error}"
    );

    let error = support::diagnostic(f.archive(&["-r", "@", "-t", "tar", "-p", "", "-"]));
    support::assert_unrecorded_changes(&error);
}

#[test]
fn accepts_compression_levels_for_inferred_and_explicit_formats() {
    let Some(f) = Fixture::git() else { return };
    let entries = support::format_tree(&f);

    // An explicit compressed type overrides the uncompressed .tar suffix.
    for (dest, format, level) in [
        ("bundle.tgz", Format::Tgz, "01"),
        ("bundle.tbz2", Format::Tbz2, "9"),
        ("bundle.txz", Format::Txz, "2"),
        ("bundle.tzst", Format::Tzst, "19"),
        ("bundle.zip", Format::Zip, "4"),
    ] {
        support::named_export(f.archive(&["-c", level, dest]));
        let bytes = fs::read(f.out.join(dest)).unwrap();
        format.check(&bytes, "bundle", &entries);

        fs::create_dir(f.out.join(format.cli())).unwrap();
        let explicit = format!("{}/bundle.tar", format.cli());
        support::named_export(f.archive(&[
            "--type",
            format.cli(),
            "--compression-level",
            level,
            &explicit,
        ]));
        assert_eq!(
            bytes,
            fs::read(f.out.join(explicit)).unwrap(),
            "{dest}: inferred and explicit exports differed at level {level}"
        );
    }

    // Bzip2 encodes the selected block size in the stream header, even for a small input.
    let high = fs::read(f.out.join("bundle.tbz2")).unwrap();
    let low = support::archive_bytes(f.archive(&["-t", "tbz2", "-c", "1", "-p", "bundle", "-"]));
    assert_eq!(high.get(..4), Some(&b"BZh9"[..]));
    assert_eq!(low.get(..4), Some(&b"BZh1"[..]));
    Format::Tbz2.check(&low, "bundle", &entries);
}

#[test]
fn rejects_invalid_compression_levels_without_publishing_output() {
    let Some(f) = Fixture::git_with_base() else {
        return;
    };

    for level in ["+5", "-1", "0", "10", "256", "fast", "1.5", "５"] {
        let option = format!("--compression-level={level}");
        for args in [
            &[option.as_str(), "invalid.zip"][..],
            &["-t", "tgz", option.as_str(), "invalid.tar"],
        ] {
            let message = support::diagnostic(f.archive(args));
            assert!(message.contains("compression"), "{args:?}: {message}");
        }
    }
    let message = support::diagnostic(f.archive(&["-c", "23", "invalid.tar.zst"]));
    assert!(message.contains("1 to 22"), "{message}");

    for args in [
        &["-c", "5", "tree"][..],
        &["-c", "5", "bundle.tar"],
        &["-c", "5", "-t", "files", "bundle.zip"],
        &["-c", "5", "-t", "tar", "bundle.tgz"],
        &["-c", "5", "-t", "uzip", "bundle.zip"],
    ] {
        let message = support::diagnostic(f.archive(args));
        assert!(message.contains("compression"), "{args:?}: {message}");
    }
    assert!(
        support::names(&f.out).is_empty(),
        "failed export left output or staging artifacts"
    );
}
