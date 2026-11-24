use std::collections::HashSet;
use std::fmt::Display;
use std::fs::{self, OpenOptions, Permissions};
use std::io::{self, BufWriter, Read, Seek, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use bzip2::write::BzEncoder;
use filetime::FileTime;
use flate2::{Compression, GzBuilder};
use jj_cli::ui::Ui;
use jj_core::backend::FileId;
use lzma_rust2::{XzOptions, XzWriter};
use tar::{Builder, EntryType, Header};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipWriter};

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Format {
    Files,
    Tar,
    Tgz,
    Tbz2,
    Txz,
    Tzst,
    Zip,
    Uzip,
}

impl Format {
    pub(crate) fn max_compression_level(self) -> Option<u8> {
        match self {
            Self::Tzst => Some(22),
            Self::Tgz | Self::Tbz2 | Self::Txz | Self::Zip => Some(9),
            Self::Files | Self::Tar | Self::Uzip => None,
        }
    }
}

pub(crate) enum EntryKind {
    File { id: FileId, executable: bool },
    Symlink(String),
}

pub(crate) struct Entry {
    pub(crate) path: String,
    pub(crate) kind: EntryKind,
}

pub(crate) struct Destination {
    pub(crate) path: PathBuf,
    pub(crate) overwrite: bool,
}

pub(crate) enum ExportTarget {
    Directory(Destination),
    Archive {
        format: ArchiveFormat,
        destination: Option<Destination>,
    },
}

impl ExportTarget {
    pub(crate) fn new(format: Format, destination: Option<Destination>) -> Result<Self> {
        let format = match format {
            Format::Files => {
                return Ok(Self::Directory(
                    destination.context("cannot export files to stdout")?,
                ));
            }
            Format::Tar => ArchiveFormat::Tar(TarCompression::None),
            Format::Tgz => ArchiveFormat::Tar(TarCompression::Gzip),
            Format::Tbz2 => ArchiveFormat::Tar(TarCompression::Bzip2),
            Format::Txz => ArchiveFormat::Tar(TarCompression::Xz),
            Format::Tzst => ArchiveFormat::Tar(TarCompression::Zstd),
            Format::Zip => ArchiveFormat::Zip(ZipCompression::Deflated),
            Format::Uzip => ArchiveFormat::Zip(ZipCompression::Stored),
        };
        Ok(Self::Archive {
            format,
            destination,
        })
    }

    pub(crate) fn disk_destination(&self) -> Option<(&Destination, DestinationKind)> {
        match self {
            Self::Directory(destination) => Some((destination, DestinationKind::Directory)),
            Self::Archive { destination, .. } => destination
                .as_ref()
                .map(|destination| (destination, DestinationKind::RegularFile)),
        }
    }
}

pub(crate) enum ArchiveFormat {
    Tar(TarCompression),
    Zip(ZipCompression),
}

#[derive(Clone, Copy)]
pub(crate) enum TarCompression {
    None,
    Gzip,
    Bzip2,
    Xz,
    Zstd,
}

#[derive(Clone, Copy)]
pub(crate) enum ZipCompression {
    Stored,
    Deflated,
}

#[derive(Clone, Copy)]
pub(crate) enum DestinationKind {
    Directory,
    RegularFile,
}

pub(crate) enum DestinationState {
    Missing,
    Existing,
}

pub(crate) fn check_existing_destination(
    destination: &Destination,
    expected_kind: DestinationKind,
) -> Result<DestinationState> {
    let path = &destination.path;
    let Some(kind) = existing_type(path)? else {
        return Ok(DestinationState::Missing);
    };
    ensure!(
        destination.overwrite,
        "destination already exists: {}",
        path.display()
    );
    let (compatible, expected) = match expected_kind {
        DestinationKind::Directory => (kind.is_dir(), "a directory"),
        DestinationKind::RegularFile => (kind.is_file(), "a regular file"),
    };
    ensure!(
        compatible,
        "cannot overwrite destination {}: expected {expected}",
        path.display()
    );
    Ok(DestinationState::Existing)
}

fn existing_type(path: &Path) -> Result<Option<fs::FileType>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata.file_type())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("could not check {}", path.display())),
    }
}

type OpenFile<'a> = dyn FnMut(&Entry) -> Result<Box<dyn Read>> + 'a;

pub(crate) struct ExportSource<'a> {
    pub(crate) prefix: &'a str,
    pub(crate) timestamp: SystemTime,
    pub(crate) entries: &'a [Entry],
    pub(crate) open: &'a mut OpenFile<'a>,
}

pub(crate) fn write_export(
    target: &ExportTarget,
    compression_level: Option<u8>,
    mut source: ExportSource<'_>,
) -> Result<()> {
    match target {
        ExportTarget::Directory(destination) => {
            match check_existing_destination(destination, DestinationKind::Directory)? {
                DestinationState::Existing => write_merged_files(&destination.path, &mut source),
                DestinationState::Missing => write_files(&destination.path, &mut source),
            }
        }
        ExportTarget::Archive {
            format,
            destination: Some(destination),
        } => write_named_archive(destination, |out| match *format {
            ArchiveFormat::Tar(compression) => {
                write_tar_stream(out, compression, compression_level, &mut source)
            }
            ArchiveFormat::Zip(compression) => {
                write_zip(out, compression, compression_level, &mut source)
            }
        })
        .with_context(|| format!("could not export to {}", destination.path.display())),
        ExportTarget::Archive {
            format: ArchiveFormat::Zip(compression),
            destination: None,
        } => {
            let mut spool = tempfile::tempfile().context("could not spool ZIP for stdout")?;
            write_zip(&mut spool, *compression, compression_level, &mut source)?;
            spool.rewind().context("could not rewind spooled ZIP")?;
            let mut stdout = io::stdout().lock();
            io::copy(&mut spool, &mut stdout).context("could not copy ZIP to stdout")?;
            stdout.flush().context("could not flush stdout")
        }
        ExportTarget::Archive {
            format: ArchiveFormat::Tar(compression),
            destination: None,
        } => write_tar_stream(
            io::stdout().lock(),
            *compression,
            compression_level,
            &mut source,
        )
        .context("could not export to stdout"),
    }
}

fn file_mode(executable: bool) -> u32 {
    if executable { 0o755 } else { 0o644 }
}

fn make_directory_private(path: &Path) -> io::Result<u32> {
    let special_bits = fs::metadata(path)?.permissions().mode() & 0o7000;
    fs::set_permissions(path, Permissions::from_mode(special_bits | 0o700))?;
    Ok(special_bits)
}

fn write_files(root: &Path, source: &mut ExportSource<'_>) -> Result<()> {
    // Keep the new root private until we are done writing beneath it.
    fs::DirBuilder::new()
        .mode(0o700)
        .create(root)
        .with_context(|| format!("could not create export directory {}", root.display()))?;

    let result = populate_export_directory(root, source)
        .with_context(|| format!("could not populate export directory {}", root.display()));

    if result.is_err()
        && let Err(error) = fs::remove_dir_all(root)
        && error.kind() != io::ErrorKind::NotFound
    {
        return result.with_context(|| {
            format!(
                "also could not clean up partial export {}: {error}",
                root.display()
            )
        });
    }
    result
}

fn populate_export_directory(root: &Path, source: &mut ExportSource<'_>) -> Result<()> {
    let special_bits = make_directory_private(root)?;
    // Measure the mode of an ordinary mkdir without changing the process umask.
    let probe = tempfile::tempdir_in(root).context("could not probe export directory mode")?;
    let mode = fs::metadata(probe.path())?.permissions().mode() & 0o777;
    probe
        .close()
        .context("could not remove directory mode probe")?;
    let mtime = FileTime::from_system_time(source.timestamp);
    let mut directories = HashSet::new();
    for entry in source.entries {
        write_file_entry(root, mtime, entry, source.open, &mut directories)
            .with_context(|| format!("could not export member {:?}", entry.path))?;
    }
    fs::set_permissions(root, Permissions::from_mode(special_bits | mode))?;
    Ok(())
}

fn write_file_entry<'a>(
    root: &Path,
    mtime: FileTime,
    entry: &'a Entry,
    open: &mut OpenFile<'_>,
    directories: &mut HashSet<&'a str>,
) -> Result<()> {
    for (index, _) in entry.path.match_indices('/') {
        let name = &entry.path[..index];
        let directory = root.join(name);
        if directories.insert(name) {
            // Reuse only this exact spelling. Let mkdir reject filesystem aliases,
            // including normalized Unicode and case variants, or a symlink.
            match fs::create_dir(&directory) {
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    bail!("directory {name:?} collides with an existing export path");
                }
                result => result.with_context(|| format!("could not create directory {name:?}"))?,
            }
        } else if !fs::symlink_metadata(&directory)?.is_dir() {
            bail!("export path {name:?} is no longer a directory");
        }
    }

    let path = root.join(&entry.path);
    match &entry.kind {
        EntryKind::File { executable, .. } => {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(if *executable { 0o777 } else { 0o666 })
                .open(path)
                .context("could not create regular file exclusively")?;
            io::copy(&mut open(entry)?, &mut file)?;
            filetime::set_file_handle_times(&file, None, Some(mtime))
                .context("could not set mtime")?;
        }
        EntryKind::Symlink(target) => symlink(target, path).context("could not create symlink")?,
    }
    Ok(())
}

fn write_merged_files(root: &Path, source: &mut ExportSource<'_>) -> Result<()> {
    let staging = tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(root)
        .context("could not stage directory export")?;
    make_directory_private(staging.path())
        .context("could not set permissions on staged directory export")?;
    let staged = staging.path().join("tree");
    write_files(&staged, source)?;
    let staging_name = staging.path().file_name().unwrap();
    ensure!(
        existing_type(&staged.join(staging_name))?.is_none(),
        "export path collides with the temporary staging directory"
    );
    merge_directory(&staged, root, MergePhase::Preflight)
        .context("cannot merge directory export")?;
    merge_directory(&staged, root, MergePhase::Publish).context(
        "could not finish merging directory export; some changes may have been published",
    )?;
    staging
        .close()
        .context("export completed but could not remove its staging directory")
}

#[derive(Clone, Copy)]
enum MergePhase {
    Preflight,
    Publish,
}

fn merge_directory(source: &Path, target: &Path, phase: MergePhase) -> Result<()> {
    let metadata = fs::symlink_metadata(target)?;
    ensure!(
        metadata.is_dir(),
        "export path {} is not a directory",
        target.display()
    );
    ensure!(
        fs::metadata(source)?.dev() == metadata.dev(),
        "cannot merge across a filesystem boundary at {}; export to that directory separately",
        target.display()
    );
    let names = fs::read_dir(target)?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<io::Result<HashSet<_>>>()?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let name = entry.file_name();
        let to = target.join(&name);
        let from = entry.path();
        let source_type = entry.file_type()?;
        let existing = existing_type(&to)?;
        if let Some(kind) = existing {
            ensure!(
                names.contains(&name),
                "export path {} aliases an existing path",
                to.display()
            );
            ensure!(
                (source_type.is_dir() && kind.is_dir())
                    || (source_type.is_file() && kind.is_file()),
                "cannot overwrite export path {}: incompatible file types",
                to.display()
            );
        }
        if source_type.is_dir() {
            if existing.is_some() {
                merge_directory(&from, &to, phase)?;
            } else if matches!(phase, MergePhase::Publish) {
                fs::create_dir(&to)
                    .with_context(|| format!("could not create {}", to.display()))?;
                merge_directory(&from, &to, phase)?;
            }
        } else if matches!(phase, MergePhase::Publish) {
            let result = if existing.is_some() {
                // Replace the directory entry, not the inode (which may have other hard links).
                fs::rename(&from, &to).map_err(PublishError::from)
            } else if source_type.is_symlink() {
                symlink(fs::read_link(&from)?, &to).map_err(PublishError::from)
            } else {
                publish_new_merge_file(&from, &to)
            };
            result.map_err(|error| {
                let message = if error.kind == io::ErrorKind::CrossesDevices {
                    format!("cannot publish {} across a filesystem boundary; export to that filesystem separately", to.display())
                } else {
                    format!("could not publish export path {}", to.display())
                };
                error.source.context(message)
            })?;
        }
    }
    Ok(())
}

fn is_unsupported(error: &io::Error) -> bool {
    // Darwin uses a distinct ENOTSUP that is not mapped to ErrorKind::Unsupported.
    error.kind() == io::ErrorKind::Unsupported || error.raw_os_error() == Some(libc::ENOTSUP)
}

#[derive(Debug)]
struct PublishError {
    kind: io::ErrorKind,
    source: anyhow::Error,
}

impl From<io::Error> for PublishError {
    fn from(error: io::Error) -> Self {
        Self {
            kind: error.kind(),
            source: error.into(),
        }
    }
}

impl PublishError {
    fn context(mut self, message: impl Display + Send + Sync + 'static) -> Self {
        self.source = self.source.context(message);
        self
    }
}

fn publish_new_merge_file(from: &Path, to: &Path) -> Result<(), PublishError> {
    #[cfg(target_os = "linux")]
    {
        use rustix::fs::{CWD, RenameFlags, renameat_with};
        use rustix::io::Errno;

        // Linux FAT and exFAT support no-replace rename but reject hard links with EPERM.
        match renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE) {
            Ok(()) => return Ok(()),
            Err(Errno::NOSYS | Errno::INVAL | Errno::OPNOTSUPP) => {}
            Err(error) => return Err(io::Error::from(error).into()),
        }
    }
    match fs::hard_link(from, to) {
        Err(error) if is_unsupported(&error) => {
            publish_with_placeholder(to, || fs::rename(from, to))
        }
        result => result.map_err(Into::into),
    }
}

fn publish_with_placeholder(
    path: &Path,
    replace: impl FnOnce() -> io::Result<()>,
) -> Result<(), PublishError> {
    // Reserve the name without opening or truncating anything already there.
    let placeholder = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|error| {
            PublishError::from(error).context("could not reserve the destination exclusively")
        })?;
    let Err(error) = replace() else {
        return Ok(());
    };
    let mut error = PublishError::from(error)
        .context("could not replace the reserved destination with the staged file");
    if let Err(cleanup_error) = remove_placeholder(path, &placeholder) {
        error = error.context(format!(
            "also could not remove the destination placeholder: {cleanup_error}"
        ));
    }
    Err(error)
}

fn remove_placeholder(path: &Path, placeholder: &fs::File) -> io::Result<()> {
    let current = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let original = placeholder.metadata()?;
    if (current.dev(), current.ino()) == (original.dev(), original.ino()) {
        fs::remove_file(path)?;
    }
    Ok(())
}

fn write_named_archive(
    destination: &Destination,
    write: impl FnOnce(&mut fs::File) -> Result<()>,
) -> Result<()> {
    check_existing_destination(destination, DestinationKind::RegularFile)?;
    let path = &destination.path;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut staged = tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o666))
        .tempfile_in(parent)
        .context("could not stage archive")?;
    write(staged.as_file_mut())?;
    if destination.overwrite
        && matches!(
            check_existing_destination(destination, DestinationKind::RegularFile)?,
            DestinationState::Existing
        )
    {
        staged.persist(path).context("could not replace archive")?;
    } else {
        publish_new_archive(staged, path)
            .context("could not publish archive without replacing the destination")?;
    }
    Ok(())
}

fn publish_new_archive(staged: tempfile::NamedTempFile, path: &Path) -> Result<()> {
    match staged.persist_noclobber(path) {
        Ok(_) => Ok(()),
        Err(error) if is_unsupported(&error.error) => publish_with_placeholder(path, || {
            error
                .file
                .persist(path)
                .map(|_| ())
                .map_err(|error| error.error)
        })
        .map_err(|error| error.source),
        Err(error) => Err(error.into()),
    }
}

fn epoch_seconds(timestamp: SystemTime) -> u64 {
    timestamp
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

fn member_name(prefix: &str, path: &str) -> String {
    if prefix.is_empty() {
        path.to_owned()
    } else {
        format!("{prefix}/{path}")
    }
}

pub(crate) fn validate_member_path(path: &str) -> Result<()> {
    ensure!(
        !path.contains('\0') && path.split('/').all(|part| !matches!(part, "" | "." | "..")),
        "unsafe member path {path:?}"
    );
    Ok(())
}

pub(crate) fn validate_archive_path(path: &str) -> Result<()> {
    validate_member_path(path)?;
    // A Windows extractor may interpret backslashes as separators even though Unix does not.
    let drive_qualified =
        matches!(path.as_bytes(), [letter, b':', ..] if letter.is_ascii_alphabetic());
    let traverses_parent = path
        .split(['/', '\\'])
        .any(|part| part.trim_end_matches(' ') == "..");
    ensure!(
        !path.starts_with('\\') && !drive_qualified && !traverses_parent,
        "unsafe archive path {path:?}"
    );
    Ok(())
}

pub(crate) fn check_archive_paths(ui: &Ui, prefix: &str, entries: &[Entry]) -> Result<()> {
    let mut nonportable = Vec::new();
    for entry in entries {
        let name = member_name(prefix, &entry.path);
        validate_archive_path(&name)?;
        if is_nonportable_to_windows(&name) {
            nonportable.push(name);
        }
    }
    if !nonportable.is_empty() {
        writeln!(
            ui.warning_default(),
            "some archive member names may not be portable to Windows:"
        )?;
        let mut details = ui.warning_no_heading();
        for name in nonportable {
            writeln!(details, "  {name:?}")?;
        }
    }
    Ok(())
}

fn is_nonportable_to_windows(path: &str) -> bool {
    path.bytes()
        .any(|byte| byte < 32 || br#"<>:"\|?*"#.contains(&byte))
        || path
            .split('/')
            .any(|part| part.ends_with(['.', ' ']) || is_windows_device_name(part))
}

fn is_windows_device_name(part: &str) -> bool {
    let stem = part
        .split_once('.')
        .map_or(part, |(stem, _)| stem)
        .trim_end_matches(' ');
    ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"]
        .iter()
        .any(|device| stem.eq_ignore_ascii_case(device))
        || stem.split_at_checked(3).is_some_and(|(prefix, number)| {
            (prefix.eq_ignore_ascii_case("COM") || prefix.eq_ignore_ascii_case("LPT"))
                && (matches!(number.as_bytes(), [b'1'..=b'9']) || matches!(number, "¹" | "²" | "³"))
        })
}

fn write_tar_stream(
    out: impl Write,
    compression: TarCompression,
    compression_level: Option<u8>,
    source: &mut ExportSource<'_>,
) -> Result<()> {
    const GZIP_OS_UNKNOWN: u8 = 255;
    const XZ_DEFAULT_PRESET: u32 = 6;

    let mut out = BufWriter::new(out);
    match compression {
        TarCompression::None => {
            write_tar(&mut out, source)?;
        }
        TarCompression::Gzip => {
            let level = compression_level
                .map(|level| Compression::new(u32::from(level)))
                .unwrap_or_default();
            let encoder = GzBuilder::new()
                .mtime(0)
                .operating_system(GZIP_OS_UNKNOWN)
                .write(&mut out, level);
            write_tar(encoder, source)?
                .finish()
                .context("could not finalize gzip stream")?;
        }
        TarCompression::Bzip2 => {
            let level = compression_level
                .map(|level| bzip2::Compression::new(u32::from(level)))
                .unwrap_or_default();
            let encoder = BzEncoder::new(&mut out, level);
            write_tar(encoder, source)?
                .finish()
                .context("could not finalize bzip2 stream")?;
        }
        TarCompression::Xz => {
            let preset = compression_level.map_or(XZ_DEFAULT_PRESET, u32::from);
            let options = XzOptions::with_preset(preset);
            let encoder = XzWriter::new(&mut out, options).context("could not start XZ stream")?;
            write_tar(encoder, source)?
                .finish()
                .context("could not finalize XZ stream")?;
        }
        TarCompression::Zstd => {
            let level = compression_level.map_or(zstd::DEFAULT_COMPRESSION_LEVEL, i32::from);
            let encoder = zstd::stream::Encoder::new(&mut out, level)
                .context("could not start Zstandard stream")?;
            write_tar(encoder, source)?
                .finish()
                .context("could not finalize Zstandard stream")?;
        }
    }
    out.flush().context("could not flush tar output")
}

fn tar_header(kind: EntryType, mode: u32, mtime: u64, size: u64) -> Header {
    let mut header = Header::new_gnu();
    header.set_entry_type(kind);
    header.set_mode(mode);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(mtime);
    header.set_size(size);
    header
}

fn write_tar<W: Write>(out: W, source: &mut ExportSource<'_>) -> Result<W> {
    let mut tar = Builder::new(out);
    let mtime = epoch_seconds(source.timestamp);
    for entry in source.entries {
        let name = member_name(source.prefix, &entry.path);
        write_tar_entry(&mut tar, &name, mtime, entry, source.open)
            .with_context(|| format!("could not write tar member {name:?}"))?;
    }
    tar.into_inner().context("could not finalize tar archive")
}

fn write_tar_entry(
    tar: &mut Builder<impl Write>,
    name: &str,
    mtime: u64,
    entry: &Entry,
    open: &mut OpenFile<'_>,
) -> Result<()> {
    match &entry.kind {
        EntryKind::File { executable, .. } => {
            // Tar needs the size before its header, but the reader is not seekable.
            let mut spool = tempfile::tempfile().context("could not spool tar member")?;
            let size = io::copy(&mut open(entry)?, &mut spool)?;
            spool.rewind()?;
            let mut header = tar_header(EntryType::Regular, file_mode(*executable), mtime, size);
            tar.append_data(&mut header, name, spool)?;
        }
        EntryKind::Symlink(target) => {
            let mut header = tar_header(EntryType::Symlink, 0o777, mtime, 0);
            let target = target.as_bytes();
            if target.contains(&0) {
                bail!("tar symlink target contains a NUL byte");
            }
            // append_link normalizes path components in short targets.
            // Literal fields and GNU long-link records preserve the stored bytes.
            if target.len() <= header.as_old().linkname.len() {
                header.set_link_name_literal(target)?;
            } else {
                let mut extension =
                    tar_header(EntryType::GNULongLink, 0o644, 0, target.len() as u64 + 1);
                let marker = b"././@LongLink";
                extension.as_old_mut().name[..marker.len()].copy_from_slice(marker);
                extension.set_cksum();
                tar.append(&extension, target.chain(&[0][..]))?;
            }
            tar.append_data(&mut header, name, io::empty())?;
        }
    }
    Ok(())
}

fn zip_timestamp(timestamp: SystemTime) -> Result<DateTime> {
    const MIN: u64 = 315_532_800; // 1980-01-01 00:00:00 UTC
    const MAX: u64 = 4_354_819_198; // 2107-12-31 23:59:58 UTC
    let seconds = epoch_seconds(timestamp).clamp(MIN, MAX);
    let utc = jiff::tz::TimeZone::UTC.to_datetime(jiff::Timestamp::from_second(seconds as i64)?);
    Ok(DateTime::from_date_and_time(
        utc.year() as u16,
        utc.month() as u8,
        utc.day() as u8,
        utc.hour() as u8,
        utc.minute() as u8,
        (utc.second() as u8) & !1,
    )?)
}

fn write_zip(
    out: impl Write + Seek,
    compression: ZipCompression,
    compression_level: Option<u8>,
    source: &mut ExportSource<'_>,
) -> Result<()> {
    let mut zip = ZipWriter::new(out);
    let options = SimpleFileOptions::default().last_modified_time(zip_timestamp(source.timestamp)?);
    let method = match compression {
        ZipCompression::Stored => CompressionMethod::Stored,
        ZipCompression::Deflated => CompressionMethod::Deflated,
    };
    let file_options = options
        .compression_method(method)
        .compression_level(compression_level.map(i64::from))
        // The stream's size is unknown: reserve ZIP64 space up front.
        .large_file(true);
    for entry in source.entries {
        let name = member_name(source.prefix, &entry.path);
        write_zip_entry(&mut zip, &name, entry, source.open, file_options, options)
            .with_context(|| format!("could not write ZIP member {name:?}"))?;
    }
    zip.finish()
        .context("could not finalize ZIP archive")?
        .flush()
        .context("could not flush ZIP output")
}

fn write_zip_entry(
    zip: &mut ZipWriter<impl Write + Seek>,
    name: &str,
    entry: &Entry,
    open: &mut OpenFile<'_>,
    file_options: SimpleFileOptions,
    symlink_options: SimpleFileOptions,
) -> Result<()> {
    if name.len() > usize::from(u16::MAX) {
        bail!("ZIP member name exceeds the 65535-byte limit");
    }
    match &entry.kind {
        EntryKind::File { executable, .. } => {
            zip.start_file(name, file_options.unix_permissions(file_mode(*executable)))?;
            io::copy(&mut open(entry)?, zip)?;
        }
        EntryKind::Symlink(target) => zip.add_symlink(name, target, symlink_options)?,
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifies_member_path_components() {
        for name in ["", "/file", "a//b", "a/..", "./a", "a/", "a\0b"] {
            assert!(validate_member_path(name).is_err(), "accepted {name:?}");
            assert!(
                validate_archive_path(name).is_err(),
                "accepted archive path {name:?}"
            );
        }
        for name in [
            "file",
            "a/b",
            "a/.hidden",
            "a/read me.txt",
            "r/é",
            "a/C:b",
            "a\\b",
        ] {
            assert!(validate_member_path(name).is_ok(), "rejected {name:?}");
            assert!(
                validate_archive_path(name).is_ok(),
                "rejected archive path {name:?}"
            );
        }
        for name in ["C:/b", "C:b", r"\rooted", r"a\..\b", r"a/.. \b"] {
            assert!(
                validate_member_path(name).is_ok(),
                "rejected Unix path {name:?}"
            );
            assert!(
                validate_archive_path(name).is_err(),
                "accepted archive path {name:?}"
            );
        }
    }

    #[test]
    fn recognizes_unsupported_publication_errors() {
        for errno in [libc::ENOTSUP, libc::EOPNOTSUPP] {
            assert!(is_unsupported(&io::Error::from_raw_os_error(errno)));
        }
        for errno in [libc::EEXIST, libc::EACCES, libc::EPERM, libc::EXDEV] {
            assert!(!is_unsupported(&io::Error::from_raw_os_error(errno)));
        }
    }

    #[test]
    fn publishing_new_merge_file_does_not_clobber_existing_file() {
        let directory = tempfile::tempdir().unwrap();
        let from = directory.path().join("staged");
        let to = directory.path().join("output");
        fs::write(&from, b"staged content").unwrap();
        fs::write(&to, b"existing content").unwrap();

        let error = publish_new_merge_file(&from, &to).unwrap_err();
        assert_eq!(error.kind, io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&to).unwrap(), b"existing content");
        assert_eq!(fs::read(&from).unwrap(), b"staged content");
    }

    #[test]
    fn publishes_staged_file_over_reserved_placeholder() {
        let directory = tempfile::tempdir().unwrap();
        let from = directory.path().join("staged");
        let to = directory.path().join("output");
        fs::write(&from, b"staged content").unwrap();

        publish_with_placeholder(&to, || fs::rename(&from, &to)).unwrap();

        assert_eq!(fs::read(&to).unwrap(), b"staged content");
        assert!(!from.exists());
    }

    #[test]
    fn reservation_does_not_clobber_existing_file() {
        let directory = tempfile::tempdir().unwrap();
        let to = directory.path().join("output");
        fs::write(&to, b"existing content").unwrap();

        let error =
            publish_with_placeholder(&to, || panic!("destination was occupied")).unwrap_err();
        assert_eq!(error.kind, io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&to).unwrap(), b"existing content");
    }

    #[test]
    fn keeps_cross_device_error_kind_when_adding_placeholder_context() {
        let directory = tempfile::tempdir().unwrap();
        let to = directory.path().join("output");
        let error =
            publish_with_placeholder(&to, || Err(io::Error::from_raw_os_error(libc::EXDEV)))
                .unwrap_err();

        assert_eq!(error.kind, io::ErrorKind::CrossesDevices);
        assert_eq!(
            error.source.to_string(),
            "could not replace the reserved destination with the staged file"
        );
    }

    #[test]
    fn removes_placeholder_after_failed_rename() {
        let directory = tempfile::tempdir().unwrap();
        let from = directory.path().join("missing");
        let to = directory.path().join("output");

        let error = publish_with_placeholder(&to, || fs::rename(&from, &to)).unwrap_err();
        assert_eq!(error.kind, io::ErrorKind::NotFound);
        assert!(
            fs::symlink_metadata(&to).is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
        );
    }
}
