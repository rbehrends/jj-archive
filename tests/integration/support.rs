use bzip2::read::BzDecoder;
use flate2::read::GzDecoder;
use lzma_rust2::XzReader;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Cursor, Read};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{env, fs, io};
use tempfile::TempDir;
use zip::{CompressionMethod, ZipArchive};

pub(super) const BASE: &[u8] = b"base contents\n";
pub(super) const COMMIT_TIME: u64 = 1_580_693_707; // 2020-02-03 01:35:07 UTC
const LINK_TARGET: &str = ".././README.md";

fn jj_executable() -> Option<&'static Path> {
    static JJ: OnceLock<Option<PathBuf>> = OnceLock::new();
    JJ.get_or_init(|| {
        let override_path = env::var_os("JJ");
        let executable = match &override_path {
            Some(path) => std::path::absolute(path).expect("resolve the JJ executable path"),
            None => PathBuf::from("jj"),
        };
        match Command::new(&executable).arg("--version").output() {
            Ok(output) => {
                assert_success(&output);
                Some(executable)
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound && override_path.is_none() => {
                eprintln!("skipping jj-archive integration fixtures: jj is not on PATH (set JJ to its path)");
                None
            }
            Err(err) => panic!("could not run {}: {err}", executable.display()),
        }
    })
    .as_deref()
}

pub(super) struct Fixture {
    _temp: TempDir,
    jj: &'static Path,
    pub(super) repo: PathBuf,
    pub(super) out: PathBuf,
    home: PathBuf,
    config: PathBuf,
}

pub(super) struct RepositoryState {
    pub(super) operation_heads: BTreeSet<String>,
    working_copy: [(Vec<u8>, SystemTime); 2],
}

impl Fixture {
    pub(super) fn new(init: &[&str]) -> Option<Self> {
        let jj = jj_executable()?;
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("workspace");
        let out = temp.path().join("out");
        let home = temp.path().join("home");
        for path in [&repo, &out, &home] {
            fs::create_dir(path).unwrap();
        }
        let config = temp.path().join("config.toml");
        fs::write(
            &config,
            r#"
[user]
name = "Archive Tester"
email = "archive@example.invalid"
[debug]
commit-timestamp = "2020-02-03T04:05:07+02:30"
"#,
        )
        .unwrap();
        let fixture = Self {
            _temp: temp,
            jj,
            repo,
            out,
            home,
            config,
        };
        fixture.jj(init);
        Some(fixture)
    }

    pub(super) fn git() -> Option<Self> {
        Self::new(&["git", "init", "--no-colocate"])
    }

    pub(super) fn git_with_base() -> Option<Self> {
        let fixture = Self::git()?;
        fixture.write("README.md", BASE);
        fixture.jj(&["commit", "-m", "base"]);
        Some(fixture)
    }

    pub(super) fn command(&self, executable: impl AsRef<Path>, cwd: &Path) -> Command {
        let mut command = Command::new(executable.as_ref());
        for (key, _) in env::vars_os() {
            let name = key.to_string_lossy();
            if name.starts_with("JJ_") || name.starts_with("GIT_") {
                command.env_remove(key);
            }
        }
        command
            .current_dir(cwd)
            .env("JJ_CONFIG", &self.config)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.home)
            .env("XDG_CONFIG_DIRS", &self.home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("TZ", "America/Los_Angeles");
        command
    }

    pub(super) fn jj(&self, args: &[&str]) -> String {
        let mut command = self.command(self.jj, &self.repo);
        let output = run(command.args(["--no-pager", "--color=never"]).args(args));
        assert_success(&output);
        String::from_utf8(output.stdout).unwrap()
    }

    pub(super) fn run_git(&self, args: &[&str]) {
        let mut command = self.command("git", &self.repo);
        let output = run(command
            .args([
                "--no-pager",
                "-c",
                "user.name=Archive Tester",
                "-c",
                "user.email=archive@example.invalid",
                "-c",
                "commit.gpgSign=false",
            ])
            .args(args));
        assert_success(&output);
    }

    pub(super) fn archive(&self, args: &[&str]) -> Output {
        let mut command = self.command(env!("CARGO_BIN_EXE_jj-archive"), &self.out);
        run(command.arg("-R").arg(&self.repo).args(args))
    }

    pub(super) fn archive_from(&self, cwd: &Path, args: &[&str]) -> Output {
        run(self
            .command(env!("CARGO_BIN_EXE_jj-archive"), cwd)
            .args(args))
    }

    pub(super) fn write(&self, relative_path: &str, data: &[u8]) {
        let path = self.repo.join(relative_path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
    }

    pub(super) fn commit_id(&self, rev: &str) -> String {
        self.log_template(rev, "commit_id")
    }

    pub(super) fn change_id(&self, rev: &str) -> String {
        self.log_template(rev, "change_id")
    }

    fn log_template(&self, rev: &str, template: &str) -> String {
        self.jj(&[
            "--ignore-working-copy",
            "log",
            "-r",
            rev,
            "-G",
            "-T",
            template,
        ])
    }

    pub(super) fn make_working_copy_immutable(&self) -> String {
        let commit = self.commit_id("@");
        self.jj(&[
            "--ignore-working-copy",
            "config",
            "set",
            "--repo",
            r#"revset-aliases."immutable_heads()""#,
            &format!("'{commit}'"),
        ]);
        commit
    }

    pub(super) fn recorded_files(&self) -> BTreeSet<String> {
        self.jj(&["--ignore-working-copy", "file", "list", "-r", "@"])
            .lines()
            .map(str::to_owned)
            .collect()
    }

    pub(super) fn operation_heads(&self) -> BTreeSet<String> {
        // Even `jj op log` may integrate divergent heads, so inspect them without loading the repo.
        names(&self.repo.join(".jj/repo/op_heads/heads"))
    }

    pub(super) fn snapshot_state(&self) -> RepositoryState {
        RepositoryState {
            operation_heads: self.operation_heads(),
            working_copy: working_copy_state(&self.repo),
        }
    }

    #[track_caller]
    pub(super) fn assert_state_unchanged(&self, before: &RepositoryState) {
        assert_eq!(
            self.operation_heads(),
            before.operation_heads,
            "operation heads changed"
        );
        assert_eq!(
            working_copy_state(&self.repo),
            before.working_copy,
            "working copy state changed"
        );
    }
}

pub(super) fn working_copy_state(workspace: &Path) -> [(Vec<u8>, SystemTime); 2] {
    ["checkout", "tree_state"].map(|name| {
        let path = workspace.join(".jj/working_copy").join(name);
        let contents = fs::read(&path).unwrap();
        let modified = fs::metadata(path).unwrap().modified().unwrap();
        (contents, modified)
    })
}

pub(super) fn run(command: &mut Command) -> Output {
    command
        .output()
        .unwrap_or_else(|err| panic!("could not run {command:?}: {err}"))
}

#[track_caller]
pub(super) fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "{}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr),
    );
}

#[track_caller]
pub(super) fn archive_bytes(output: Output) -> Vec<u8> {
    assert_success(&output);
    assert!(
        output.stderr.is_empty(),
        "unexpected stderr: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

#[track_caller]
pub(super) fn named_export(output: Output) {
    assert!(
        archive_bytes(output).is_empty(),
        "named export wrote to stdout"
    );
}

#[track_caller]
pub(super) fn diagnostic(output: Output) -> String {
    assert!(!output.status.success(), "export unexpectedly succeeded");
    assert!(output.stdout.is_empty(), "failed export wrote to stdout");
    assert!(!output.stderr.is_empty(), "failed export had no diagnostic");
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[track_caller]
pub(super) fn assert_unrecorded_changes(message: &str) {
    for expected in [
        "Error: the working copy has unrecorded changes;",
        "jj status",
        "--ignore-working-copy",
    ] {
        assert!(
            message.contains(expected),
            "missing {expected:?}: {message}"
        );
    }
}

pub(super) fn names(dir: &Path) -> BTreeSet<String> {
    fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect()
}

#[track_caller]
pub(super) fn assert_names(dir: &Path, expected: &[&str]) {
    assert!(
        fs::symlink_metadata(dir).unwrap().is_dir(),
        "not a directory: {dir:?}"
    );
    let expected = expected
        .iter()
        .map(|name| (*name).to_owned())
        .collect::<BTreeSet<_>>();
    assert_eq!(names(dir), expected, "{dir:?}");
}

#[track_caller]
pub(super) fn disk_file(root: &Path, path: &str) -> Vec<u8> {
    let path = root.join(path);
    assert!(
        fs::symlink_metadata(&path).unwrap().is_file(),
        "not a regular file: {path:?}"
    );
    fs::read(path).unwrap()
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Entry {
    File(&'static [u8], u32),
    Link(&'static str),
}

pub(super) fn format_tree(fixture: &Fixture) -> BTreeMap<&'static str, Entry> {
    let mut entries = BTreeMap::new();
    for (path, bytes, mode) in [
        (".git_archival.txt", &b"tracked, not generated\n"[..], 0o644),
        (
            ".gitattributes",
            &b"src/nested/data.bin export-ignore\nREADME.md export-subst\n"[..],
            0o644,
        ),
        ("README.md", &b"literal $Format:%H$\n"[..], 0o644),
        ("bin/run", &b"#!/bin/sh\nexit 0\n"[..], 0o755),
        ("src/nested/data.bin", &b"\x00\xff\x80\r\n\x00"[..], 0o644),
    ] {
        fixture.write(path, bytes);
        let source_mode = if mode == 0o755 { 0o700 } else { 0o600 };
        fs::set_permissions(
            fixture.repo.join(path),
            fs::Permissions::from_mode(source_mode),
        )
        .unwrap();
        entries.insert(path, Entry::File(bytes, mode));
    }
    symlink(LINK_TARGET, fixture.repo.join("bin/link")).unwrap();
    entries.insert("bin/link", Entry::Link(LINK_TARGET));
    fs::create_dir(fixture.repo.join("empty-dir")).unwrap();
    fixture.jj(&["commit", "-m", "format fixture"]);
    entries
}

pub(super) fn assert_directory(root: &Path, entries: &BTreeMap<&str, Entry>) {
    assert_names(
        root,
        &[
            ".git_archival.txt",
            ".gitattributes",
            "README.md",
            "bin",
            "src",
        ],
    );
    assert_names(&root.join("bin"), &["link", "run"]);
    assert_names(&root.join("src"), &["nested"]);
    assert_names(&root.join("src/nested"), &["data.bin"]);
    for (&path, &entry) in entries {
        match entry {
            Entry::File(bytes, mode) => {
                assert_eq!(disk_file(root, path), bytes, "{path}");
                let metadata = fs::metadata(root.join(path)).unwrap();
                assert_eq!(
                    metadata.permissions().mode() & 0o111 != 0,
                    mode == 0o755,
                    "{path}"
                );
                assert_eq!(
                    metadata.modified().unwrap(),
                    UNIX_EPOCH + Duration::from_secs(COMMIT_TIME),
                    "{path}"
                );
            }
            Entry::Link(target) => {
                assert_eq!(fs::read_link(root.join(path)).unwrap().as_os_str(), target)
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Format {
    Tar,
    Tgz,
    Tbz2,
    Txz,
    Tzst,
    Zip,
    Uzip,
}

impl Format {
    pub(super) fn cli(self) -> &'static str {
        match self {
            Self::Tar => "tar",
            Self::Tgz => "tgz",
            Self::Tbz2 => "tbz2",
            Self::Txz => "txz",
            Self::Tzst => "tzst",
            Self::Zip => "zip",
            Self::Uzip => "uzip",
        }
    }

    pub(super) fn check(self, bytes: &[u8], prefix: &str, entries: &BTreeMap<&str, Entry>) {
        let mut decoder: Box<dyn Read + '_> = match self {
            Self::Tar => return check_tar(bytes, prefix, entries),
            Self::Tgz => {
                let decoder = GzDecoder::new(bytes);
                let header = decoder.header().expect("gzip header");
                assert_eq!(header.mtime(), 0, "gzip header should omit wall-clock time");
                assert_eq!(
                    header.filename(),
                    None,
                    "gzip header should omit the filename"
                );
                Box::new(decoder)
            }
            Self::Tbz2 => Box::new(BzDecoder::new(bytes)),
            Self::Txz => Box::new(XzReader::new(bytes, false)),
            Self::Tzst => Box::new(zstd::stream::read::Decoder::new(bytes).unwrap()),
            Self::Zip => return check_zip(bytes, prefix, entries, CompressionMethod::Deflated),
            Self::Uzip => return check_zip(bytes, prefix, entries, CompressionMethod::Stored),
        };
        let mut tar = Vec::new();
        decoder.read_to_end(&mut tar).unwrap();
        check_tar(&tar[..], prefix, entries);
    }
}

struct Members {
    files: BTreeMap<String, Entry>,
    directories: BTreeSet<String>,
    seen_files: Vec<String>,
}

impl Members {
    fn new(prefix: &str, entries: &BTreeMap<&str, Entry>) -> Self {
        let mut files = BTreeMap::new();
        let mut directories = BTreeSet::new();
        for (&path, &entry) in entries {
            let name = if prefix.is_empty() {
                path.to_owned()
            } else {
                format!("{prefix}/{path}")
            };
            directories.extend(name.match_indices('/').map(|(i, _)| name[..i].to_owned()));
            files.insert(name, entry);
        }
        Self {
            files,
            directories,
            seen_files: Vec::new(),
        }
    }

    fn directory(&mut self, name: &str, mode: u32) {
        // Directory records are optional, but must correspond to real member ancestors.
        assert!(
            self.directories.remove(name.trim_end_matches('/')),
            "unexpected or duplicate directory {name}"
        );
        assert_eq!(mode & 0o777, 0o755, "{name}");
    }

    fn file(&mut self, name: &str) -> Entry {
        self.seen_files.push(name.to_owned());
        *self
            .files
            .get(name)
            .unwrap_or_else(|| panic!("unexpected member {name}"))
    }

    fn finish(self) {
        assert_eq!(self.seen_files, self.files.into_keys().collect::<Vec<_>>());
    }
}

fn check_tar(reader: impl Read, prefix: &str, entries: &BTreeMap<&str, Entry>) {
    let mut expected = Members::new(prefix, entries);
    let mut archive = tar::Archive::new(reader);
    let mut owner = None;
    for entry in archive.entries().unwrap() {
        let mut entry = entry.unwrap();
        let name = String::from_utf8(entry.path_bytes().into_owned()).unwrap();
        let header = entry.header();
        let kind = header.entry_type();
        let mode = header.mode().unwrap();
        let ids = (header.uid().unwrap(), header.gid().unwrap());
        assert_eq!(
            *owner.get_or_insert(ids),
            ids,
            "non-uniform tar ownership for {name}"
        );
        assert_eq!(header.mtime().unwrap(), COMMIT_TIME, "{name}");
        if kind.is_dir() {
            expected.directory(&name, mode);
            continue;
        }
        match expected.file(&name) {
            Entry::File(bytes, expected_mode) => {
                assert!(kind.is_file(), "{name} is not a regular file");
                assert_eq!(mode & 0o777, expected_mode, "{name}");
                let mut actual = Vec::new();
                entry.read_to_end(&mut actual).unwrap();
                assert_eq!(actual, bytes, "{name}");
            }
            Entry::Link(target) => {
                assert!(kind.is_symlink(), "{name} is not a symlink");
                assert_eq!(
                    entry.link_name_bytes().as_deref(),
                    Some(target.as_bytes()),
                    "{name}"
                );
            }
        }
    }
    expected.finish();
}

fn check_zip(
    bytes: &[u8],
    prefix: &str,
    entries: &BTreeMap<&str, Entry>,
    method: CompressionMethod,
) {
    let mut expected = Members::new(prefix, entries);
    let mut archive = ZipArchive::new(Cursor::new(bytes)).unwrap();
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).unwrap();
        let name = entry.name().to_owned();
        let modified = entry.last_modified().expect("ZIP member timestamp");
        assert_eq!(
            (
                modified.year(),
                modified.month(),
                modified.day(),
                modified.hour(),
                modified.minute()
            ),
            (2020, 2, 3, 1, 35),
            "{name}"
        );
        assert!(matches!(modified.second(), 6 | 8), "{name}: {modified:?}");
        let mode = entry.unix_mode().expect("ZIP member mode");
        if method == CompressionMethod::Stored || entry.is_file() {
            assert_eq!(entry.compression(), method, "{name}");
        }
        if entry.is_dir() {
            expected.directory(&name, mode);
            continue;
        }
        let mut actual = Vec::new();
        entry.read_to_end(&mut actual).unwrap();
        match expected.file(&name) {
            Entry::File(bytes, expected_mode) => {
                assert!(entry.is_file(), "{name} is not a regular file");
                assert_eq!(mode & 0o777, expected_mode, "{name}");
                assert_eq!(actual, bytes, "{name}");
            }
            Entry::Link(target) => {
                assert!(entry.is_symlink(), "{name} is not a symlink");
                assert_eq!(actual, target.as_bytes(), "{name}");
            }
        }
    }
    expected.finish();
}
