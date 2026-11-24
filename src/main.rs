mod archive;
mod repository;

use std::env;
use std::ffi::{OsStr, OsString};

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail, ensure};
use archive::{Destination, DestinationKind, ExportSource, ExportTarget, Format};
use clap::Parser;
use repository::Prefix;

/// Export the tracked tree of a Jujutsu revision.
#[derive(Debug, Parser)]
#[command(
    version,
    override_usage = "jj-archive [OPTIONS] <DEST> [FILESETS]...\n       jj-archive [OPTIONS] -o <DEST> [FILESETS]..."
)]
struct Args {
    /// Revision to export, as a revset resolving to exactly one commit
    #[arg(short, long, value_name = "REVSET", default_value = "@-")]
    revision: String,

    /// Workspace root (defaults to discovering .jj from the current directory)
    #[arg(short = 'R', long, value_name = "PATH")]
    repository: Option<PathBuf>,

    /// Export the recorded revision without checking the working copy or colocated Git HEAD
    #[arg(long)]
    ignore_working_copy: bool,

    /// Output format (inferred from DEST's suffix, or files if it has none)
    #[arg(short = 't', long = "type", value_name = "TYPE")]
    format: Option<Format>,

    /// Compression level: 1 to 22 for tzst, 1 to 9 for other compressed formats
    #[arg(short = 'c', long, value_name = "LEVEL", allow_negative_numbers = true)]
    compression_level: Option<String>,

    /// Archive member prefix; an empty string disables it
    #[arg(short, long, value_name = "PREFIX")]
    prefix: Option<String>,

    /// Destination path, or '-' to write an archive to stdout
    #[arg(short, long, value_name = "DEST")]
    output: Option<PathBuf>,

    /// Replace matching regular files and merge into existing directories
    #[arg(short = 'O', long)]
    overwrite: bool,

    /// Destination followed by Jujutsu filesets, or just filesets when --output is set
    #[arg(value_name = "DEST_OR_FILESET", required_unless_present = "output")]
    positional: Vec<OsString>,
}

impl Args {
    fn destination_and_filesets(&self) -> Result<(&Path, Vec<&str>)> {
        let mut positional = self.positional.iter();
        let destination = self
            .output
            .as_deref()
            .or_else(|| positional.next().map(Path::new))
            .context("specify a destination as the first positional argument or with --output")?;
        let filesets = positional
            .map(|value| {
                value
                    .to_str()
                    .with_context(|| format!("fileset {value:?} is not valid UTF-8"))
            })
            .collect::<Result<_>>()?;
        Ok((destination, filesets))
    }
}

fn main() -> ExitCode {
    match run(Args::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: Args) -> Result<()> {
    let (destination, filesets) = args.destination_and_filesets()?;
    let output = Output::new(&args, destination)?;
    let cwd = env::current_dir()
        .and_then(dunce::canonicalize)
        .context("could not determine the current directory")?;
    let export = pollster::block_on(repository::plan_export(
        &cwd,
        args.repository.as_deref(),
        &args.revision,
        args.ignore_working_copy,
        &filesets,
        output.prefix,
    ))?;
    if matches!(output.target, ExportTarget::Archive { .. }) {
        archive::check_archive_paths(&export.ui, &export.prefix, &export.entries)?;
    }
    archive::write_export(
        &output.target,
        output.compression_level,
        ExportSource {
            prefix: &export.prefix,
            timestamp: export.timestamp(),
            entries: &export.entries,
            // Capture `export` here so archive writers don't depend on `repository::Export`.
            open: &mut |entry| export.open_file(entry),
        },
    )
}

struct Output {
    target: ExportTarget,
    compression_level: Option<u8>,
    prefix: Prefix,
}

impl Output {
    fn new(args: &Args, raw_destination: &Path) -> Result<Self> {
        let stdout = raw_destination.as_os_str() == "-";
        let destination = (!stdout).then(|| raw_destination.components().collect::<PathBuf>());
        let (format, inferred_suffix) = resolve_format(args.format, destination.as_deref())?;
        let target = ExportTarget::new(
            format,
            destination.map(|path| Destination {
                path,
                overwrite: args.overwrite,
            }),
        )?;
        ensure!(
            !(stdout && args.overwrite),
            "--overwrite requires an on-disk destination"
        );
        let disk_destination = target.disk_destination();
        let basename = disk_destination
            .map(|(destination, kind)| {
                validate_destination_path(raw_destination, &destination.path, kind, inferred_suffix)
            })
            .transpose()?;
        let compression_level = parse_compression_level(args.compression_level.as_deref(), format)?;
        let prefix = resolve_prefix(args.prefix.as_deref(), format, basename, inferred_suffix)?;
        if let Some((destination, kind)) = disk_destination {
            check_destination_filesystem(destination, kind)?;
        }
        Ok(Self {
            target,
            compression_level,
            prefix,
        })
    }
}

fn resolve_format(
    explicit: Option<Format>,
    destination: Option<&Path>,
) -> Result<(Format, Option<&'static str>)> {
    let inferred = destination
        .and_then(Path::file_name)
        .and_then(|name| infer_format(&name.to_string_lossy()));
    let format = match (explicit, inferred, destination) {
        (Some(format), _, _) | (None, Some((format, _)), _) => format,
        (None, None, None) => bail!("stdout requires an explicit --type for an archive format"),
        (None, None, Some(path)) => {
            if let Some(extension) = path.extension() {
                let mut suffix = OsString::from(".");
                suffix.push(extension);
                bail!(
                    "unrecognized output suffix {suffix:?} in {path:?}\n\
                     Use -t files for a directory, or specify an archive format with --type."
                );
            }
            Format::Files
        }
    };
    Ok((format, inferred.map(|(_, suffix)| suffix)))
}

fn infer_format(name: &str) -> Option<(Format, &'static str)> {
    [
        (Format::Tgz, ".tar.gz"),
        (Format::Tgz, ".tgz"),
        (Format::Tbz2, ".tar.bz2"),
        (Format::Tbz2, ".tbz2"),
        (Format::Txz, ".tar.xz"),
        (Format::Txz, ".txz"),
        (Format::Tzst, ".tar.zst"),
        (Format::Tzst, ".tzst"),
        (Format::Tar, ".tar"),
        (Format::Zip, ".zip"),
    ]
    .into_iter()
    .find(|(_, suffix)| name.ends_with(suffix))
}

fn validate_destination_path<'a>(
    raw_destination: &Path,
    path: &'a Path,
    kind: DestinationKind,
    inferred_suffix: Option<&str>,
) -> Result<&'a OsStr> {
    let basename = path.file_name();
    // Path components normalize away trailing slashes and terminal `/.`.
    let raw_bytes = raw_destination.as_os_str().as_encoded_bytes();
    ensure!(
        basename.is_none()
            || raw_bytes
                .rsplit(|&byte| byte == b'/')
                .find(|part| !part.is_empty())
                != Some(b"."),
        "invalid destination {raw_destination:?}: remove the final `/.` to name the destination explicitly"
    );
    if matches!(kind, DestinationKind::RegularFile) {
        ensure!(
            !raw_bytes.ends_with(b"/"),
            "invalid archive destination {raw_destination:?}: remove the trailing slash to name an archive file"
        );
        if let Some(suffix) = inferred_suffix
            && basename.is_some_and(|name| name == suffix)
        {
            bail!(
                "archive destination {suffix:?} needs a name before its suffix; try \"release{suffix}\""
            );
        }
    }
    basename.with_context(|| {
        format!(
            "invalid destination {path:?}: specify a path that ends with a name, not '.' or '..' \
             (for the current directory, use -o \"$PWD\")"
        )
    })
}

fn parse_compression_level(level: Option<&str>, format: Format) -> Result<Option<u8>> {
    let Some(level) = level else {
        return Ok(None);
    };
    let max_level = format
        .max_compression_level()
        .context("--compression-level is only supported for tgz, tbz2, txz, tzst, and zip")?;
    let parsed = level
        .parse::<u8>()
        .ok()
        .filter(|_| level.bytes().all(|byte| byte.is_ascii_digit()))
        .filter(|level| (1..=max_level).contains(level))
        .with_context(|| {
            format!(
                "invalid compression level {level:?}; expected digits only and a value from 1 to {max_level}"
            )
        })?;
    Ok(Some(parsed))
}

fn resolve_prefix(
    explicit: Option<&str>,
    format: Format,
    basename: Option<&OsStr>,
    inferred_suffix: Option<&str>,
) -> Result<Prefix> {
    Ok(match (explicit, format, basename) {
        (Some(_), Format::Files, _) => bail!("--prefix cannot be used with --type files"),
        (None, Format::Files, _) => Prefix::Disabled,
        (Some(prefix), _, _) => {
            // Strip one optional trailing slash, but do not make '/' a valid empty prefix.
            let trimmed = if prefix == "/" {
                prefix
            } else {
                prefix.strip_suffix('/').unwrap_or(prefix)
            };
            if trimmed.is_empty() {
                Prefix::Disabled
            } else {
                archive::validate_archive_path(trimmed).context("invalid archive prefix")?;
                Prefix::Fixed(trimmed.to_owned())
            }
        }
        (None, _, None) => Prefix::FromCommit,
        (None, _, Some(basename)) => {
            let name = basename
                .to_str()
                .context("could not determine a UTF-8 destination basename; specify --prefix")?;
            let prefix = inferred_suffix
                .and_then(|suffix| name.strip_suffix(suffix))
                .unwrap_or(name);
            archive::validate_archive_path(prefix)
                .context("invalid default archive prefix; specify --prefix")?;
            Prefix::Fixed(prefix.to_owned())
        }
    })
}

fn check_destination_filesystem(destination: &Destination, kind: DestinationKind) -> Result<()> {
    let path = &destination.path;
    archive::check_existing_destination(destination, kind)?;
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        ensure!(
            parent.is_dir(),
            "destination parent is not an existing directory: {}",
            parent.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_a_destination() {
        let error = Args::try_parse_from(["jj-archive"]).unwrap_err();
        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
    }

    #[test]
    fn rejects_unzip_type() {
        let error = Args::try_parse_from(["jj-archive", "-t", "unzip", "output.zip"]).unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::InvalidValue);
    }

    #[test]
    fn rejects_directory_exports_to_stdout() {
        let args = Args::try_parse_from(["jj-archive", "-t", "files", "-"]).unwrap();
        let (destination, _) = args.destination_and_filesets().unwrap();
        let Err(error) = Output::new(&args, destination) else {
            panic!("accepted a directory export to stdout");
        };
        assert_eq!(error.to_string(), "cannot export files to stdout");
    }

    #[test]
    fn rejects_archive_destinations_without_a_name_before_deriving_prefix() {
        for name in [".", ".."] {
            let args = Args::try_parse_from(["jj-archive", "-t", "tar", name]).unwrap();
            let (destination, _) = args.destination_and_filesets().unwrap();
            let Err(error) = Output::new(&args, destination) else {
                panic!("accepted archive destination {name:?}");
            };
            assert!(
                error
                    .to_string()
                    .starts_with(&format!("invalid destination {name:?}:")),
                "{error}"
            );
        }
    }

    #[test]
    fn accepts_maximum_zstandard_level() {
        let args = Args::try_parse_from(["jj-archive", "-t", "tzst", "-c", "22", "-"]).unwrap();
        let (destination, _) = args.destination_and_filesets().unwrap();
        assert_eq!(
            Output::new(&args, destination).unwrap().compression_level,
            Some(22)
        );
    }
}
