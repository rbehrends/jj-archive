# `jj-archive`

Export the files of a Jujutsu revision to a directory, tar, compressed tar, or zip archive. The command is a standalone binary that reads `jj` repositories directly without invoking `jj` or `git archive` as shell commands.

The program has been tested against `jj` versions 0.43.0 through 0.47.1, but should work with any version of `jj` that does not change the repository format.

## Build and install

The project requires Rust 1.97.1, selected via `rust-toolchain.toml`.

To install it, run:

```sh
cargo install --path . --locked
```

If you have `just` installed, you can instead run:

```sh
just install
```

To install directly from GitHub, run:

```sh
cargo install --git https://github.com/rbehrends/jj-archive
```

You can run tests via `cargo test --locked` or `just test`. The tests look for `jj` on your `PATH` to create fixtures; you can set the environment variable `JJ` to test against a different executable.

## Examples

The basic usage is:

```sh
jj-archive [OPTIONS] <DEST> [FILESETS]...
jj-archive [OPTIONS] -o <DEST> [FILESETS]...
```

Here, `DEST` is either the output path or `-` to write to stdout. It can be provided as a positional argument or via the `-o/--output` option. Any remaining positional arguments are considered to be filesets; if omitted, all files in the revision are exported.

By default, `jj-archive` creates an archive of the revision `@-` (the working copy's parent). Use the `-r` option to select a different revision.

```sh
jj-archive release.tar.gz               # exports @- by default
jj-archive -r v1.0 project-v1.0.zip     # exports a bookmark or tag
jj-archive -r @ source-tree             # exports recorded @ after checking for local changes
jj-archive --ignore-working-copy -r @ recorded.tar  # exports recorded @ without checking
jj-archive -r main -o sources.zip 'root:src ~ root:src/generated'
jj-archive -r main -t tgz - > ../release.tgz
jj-archive -r v1.0 -c 9 project-v1.0.tar.zst
jj-archive -r v1.0 -t uzip project-v1.0-stored.zip
```

Important: if the archive is stored within the worktree, either `.gitignore` or `snapshot.auto-track` should be set to ensure that the archive is not erroneously included in the next snapshot.

`jj-archive` does not take snapshots itself in order to keep the implementation simple, as snapshotting is not needed for most typical use cases. However, if you wish to archive the `@` revision (or its descendants, if any exist), the working copy must be clean to avoid creating only a partial archive by accident. It is an error for the working copy to have unrecorded changes. This can be resolved by running `jj status` to snapshot the working copy or by passing `--ignore-working-copy` as an option to explicitly use the revision as is.

If you modify the repository with `git`, bypassing `jj`, refresh `jj`'s view with `jj status` before archiving. Otherwise you may end up with unexpected results.

Use `-R` to select another workspace and `-p ''` to omit the archive's top-level prefix. The archive output path needs a name before its suffix: `release.tar.gz` is valid, `.tar.gz` is not.

By default, `jj-archive` will not overwrite existing files or directories. Use `-O` / `--overwrite` to replace an existing archive file or to merge a directory export into an existing directory. The merge replaces matching regular files and leaves unrelated files alone. It refuses file/directory conflicts, and overwriting symlinks and special files. Directory merges are not atomic: an I/O error during publication can leave some files updated. On filesystems such as exFAT, a new file may be briefly visible as an empty placeholder before the completed file is published. Do not modify the destination concurrently.

Nonportable filenames such as `aux.txt` or `docs/c:notes.txt` are accepted by archives, but `jj-archive` will print a warning on stderr because those names may cause problems when extracted on Windows. Archive member names that could escape the extraction directory are rejected. All output formats reject selected paths containing a `.git` or `.jj` component, regardless of ASCII case. Use a fileset to exclude the reserved subtree, for example `'all() ~ root:.git'` to exclude a root-level `.git`.

## Formats and compression

| `-t/--type` | Inferred from | Output |
| :--- | :--- | :--- |
| `files` | no suffix | directory tree |
| `tar` | `.tar` | uncompressed tar |
| `tgz` | `.tar.gz`, `.tgz` | gzip-compressed tar |
| `tbz2` | `.tar.bz2`, `.tbz2` | bzip2-compressed tar |
| `txz` | `.tar.xz`, `.txz` | xz-compressed tar |
| `tzst` | `.tar.zst`, `.tzst` | zstd-compressed tar |
| `zip` | `.zip` | deflate-compressed zip |
| `uzip` | explicit only | zip with uncompressed entries |

Normally, the output format is derived from the destination filename. The `-t` option can be used to override this and force a specific output format. This is necessary when writing to stdout with `-` as the destination or if the output format cannot be derived from the output path, such as with `uzip`. An output path lacking a suffix is assumed to be a directory.

Use `-c/--compression-level` with a level from 1 to 22 for zstd-compressed tar files (`tzst`), or 1 to 9 for the `tgz`, `tbz2`, `txz`, and `zip` formats. If you omit the compression level, it uses their default setting, balancing compression speed and size. This option cannot be used for the `files`, `tar`, or `uzip` output formats.

See `jj-archive --help` for details.

# Limitations

Windows is currently not supported.

# Notes

This project was created with AI assistance.
