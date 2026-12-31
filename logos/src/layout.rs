use crate::manifest::Manifest;
use crate::table::SSTable;
use crate::{Error, FileId};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

const WAL_EXT: &str = ".wal";
const SST_EXT: &str = ".sst";
const TMP_EXT: &str = ".tmp";
const MANIFEST: &str = "MANIFEST";
const TMP_MANIFEST: &str = "MANIFEST.tmp";

/// A file found in the data directory, classified by its name.
#[derive(Debug, PartialEq)]
pub(crate) enum FileKind {
    Sst(FileId),
    Wal(FileId),
    Manifest,
    /// Leftover from a flush interrupted before its rename.
    TmpFile,
    Other,
}

impl FileKind {
    fn of(name: &OsStr) -> Self {
        name.to_str().map_or(FileKind::Other, FileKind::classify)
    }

    pub fn classify(name: &str) -> Self {
        if name.ends_with(TMP_EXT) {
            FileKind::TmpFile
        } else if name == MANIFEST {
            FileKind::Manifest
        } else if let Some(file_id) = parse_file_id(name, SST_EXT) {
            FileKind::Sst(file_id)
        } else if let Some(file_id) = parse_file_id(name, WAL_EXT) {
            FileKind::Wal(file_id)
        } else {
            FileKind::Other
        }
    }
}

fn file_name(file_id: FileId, ext: &str) -> String {
    format!("{file_id:06}{ext}")
}

fn tmp_file_name(file_id: FileId, ext: &str) -> String {
    format!("{file_id:06}{ext}{TMP_EXT}")
}

/// Returns the file number if `name` is exactly `file_name(file_id, ext)`.
///
/// Rejects non-canonical names such as `0002.wal`, `2.wal`, or `+00002.wal`
/// so that a parsed number always maps back to the same file.
fn parse_file_id(name: &str, ext: &str) -> Option<FileId> {
    let file_id = name.strip_suffix(ext)?.parse().ok()?;
    (file_name(file_id, ext) == name).then_some(file_id)
}

/// Files found in the data directory, grouped by kind. Each list is sorted
/// by file number.
#[derive(Debug, Default)]
pub(crate) struct DirListing {
    pub(crate) ssts: Vec<FileId>,
    pub(crate) wals: Vec<FileId>,
}

/// A database's directory on disk. Handles reading and writing of
/// essential SST & WAL files.
pub(crate) struct DataDir {
    root: PathBuf,
}

impl DataDir {
    fn wal_path(&self, file_id: FileId) -> PathBuf {
        self.root.join(file_name(file_id, WAL_EXT))
    }

    fn sst_path(&self, file_id: FileId) -> PathBuf {
        self.root.join(file_name(file_id, SST_EXT))
    }

    fn sst_tmp_path(&self, file_id: FileId) -> PathBuf {
        self.root.join(tmp_file_name(file_id, SST_EXT))
    }

    fn manifest_path(&self) -> PathBuf {
        self.root.join(MANIFEST)
    }

    fn manifest_tmp_path(&self) -> PathBuf {
        self.root.join(TMP_MANIFEST)
    }

    /// Opens the data directory at `root`, creating it if needed.
    pub(crate) fn open(root: impl Into<PathBuf>) -> io::Result<Self> {
        let root = root.into();
        fs::create_dir_all(&root)?;
        if let Some(parent) = root.parent().filter(|&p| !p.as_os_str().is_empty()) {
            File::open(parent)?.sync_all()?;
        }
        Ok(Self { root })
    }

    /// Fsyncs the data directory so that files created, renamed, or removed
    /// in it are durable.
    fn sync_dir(&self) -> io::Result<()> {
        File::open(&self.root)?.sync_all()
    }

    /// Lists the WALs and SSTables in the data directory.
    pub(crate) fn scan(&self) -> io::Result<DirListing> {
        let mut listing = DirListing::default();

        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let name = entry.file_name();

            match name.to_str().map_or(FileKind::Other, FileKind::classify) {
                FileKind::Sst(file_id) => listing.ssts.push(file_id),
                FileKind::Wal(file_id) => listing.wals.push(file_id),
                FileKind::Manifest | FileKind::TmpFile => {}
                FileKind::Other => {
                    let path = self.root.join(&name);
                    tracing::debug!(path = %path.display(), "skipping unrecognized file");
                }
            }
        }

        listing.ssts.sort_unstable();
        listing.wals.sort_unstable();

        Ok(listing)
    }

    /// Removes files left behind by atomic writes that were interrupted
    /// before their rename.
    pub(crate) fn remove_tmp_files(&self) -> io::Result<()> {
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let name = entry.file_name();
            if FileKind::of(&name) != FileKind::TmpFile {
                continue;
            }

            let path = self.root.join(&name);
            if let Err(err) = fs::remove_file(&path) {
                tracing::error!(path = %path.display(), %err, "unable to remove temp file");
            }
        }
        Ok(())
    }

    fn write_atomic(&self, tmp: &Path, path: &Path, bytes: &[u8]) -> io::Result<()> {
        let mut file = File::create(tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;

        fs::rename(tmp, path)?;
        self.sync_dir()
    }

    /// Creates an empty `{file_id}.wal`, open for appending. Once this returns,
    /// the file's directory entry is durable.
    ///
    /// Fails if the file already exists, so a log is never overwritten.
    pub(crate) fn create_wal(&self, file_id: FileId) -> io::Result<File> {
        let wal_file_path = self.wal_path(file_id);
        tracing::info!(path = %wal_file_path.display(), "creating new wal file");
        let file = OpenOptions::new()
            .create_new(true)
            .append(true)
            .open(wal_file_path)?;

        // Fsyncing a file does not flush its parent directory's entry
        // mapping file_name -> inode, so the directory is synced as well.
        self.sync_dir()?;
        Ok(file)
    }

    /// Reads entire manifest file from data directory
    pub(crate) fn read_manifest(&self) -> Result<Option<Manifest>, Error> {
        let manifest_path = self.manifest_path();
        match fs::read(manifest_path) {
            Ok(bytes) => Ok(Some(Manifest::from_bytes(&bytes)?)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(Error::IoError(err)),
        }
    }

    /// Overwrites current manifest file
    pub(crate) fn write_manifest(&self, bytes: &[u8]) -> io::Result<()> {
        let manifest_path = self.manifest_path();
        let tmp_path = self.manifest_tmp_path();
        self.write_atomic(&tmp_path, &manifest_path, bytes)
    }

    /// Opens an existing `{file_id}.wal` for reading and appending.
    pub(crate) fn open_wal(&self, file_id: FileId) -> io::Result<File> {
        OpenOptions::new()
            .read(true)
            .append(true)
            .open(self.wal_path(file_id))
    }

    /// Reads the full contents of `{file_id}.wal`, including any torn tail.
    // pub(crate) fn read_wal(&self, file_id: FileId) -> io::Result<Vec<u8>> {
    //     fs::read(self.wal_path(file_id))
    // }

    /// Removes `{file_id}.wal`. The removal is not fsynced, so the file may
    /// reappear after a crash.
    pub(crate) fn remove_wal(&self, file_id: FileId) -> io::Result<()> {
        fs::remove_file(self.wal_path(file_id))
    }

    /// Reads the full contents of `{file_id}.sst`.
    pub(crate) fn read_sst(&self, file_id: FileId) -> Result<SSTable, Error> {
        let path = self.sst_path(file_id);
        let bytes = fs::read(path)?;
        SSTable::from_bytes(bytes)
    }

    /// Atomically writes `bytes` to `{file_id}.sst`: once this returns, the file
    /// exists complete and durable, and a crash at any point before leaves
    /// no `{file_id}.sst` at all.
    ///
    /// Recovery relies on this. It treats the existence of `{file_id}.sst` as
    /// proof that `{file_id}.wal` is safe to delete, so a partially written file
    /// must never appear under the final name.
    ///
    /// The bytes go to `{file_id}.sst.tmp` first, which is fsynced before the
    /// rename so the final name can never point at unwritten data.
    ///
    /// A crash before the rename leaves only the `.sst.tmp` file, which
    /// [`DataDir::remove_tmp_files`] cleans up.
    pub(crate) fn write_sst(&self, file_id: FileId, bytes: &[u8]) -> io::Result<()> {
        let path = self.sst_path(file_id);
        let tmp_path = self.sst_tmp_path(file_id);
        self.write_atomic(&tmp_path, &path, bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn open_temp() -> (TempDir, DataDir) {
        let tmp = TempDir::new().unwrap();
        let dir = DataDir::open(tmp.path()).unwrap();
        (tmp, dir)
    }

    #[test]
    fn classify_names() {
        assert_eq!(FileKind::classify("000002.sst"), FileKind::Sst(2));
        assert_eq!(FileKind::classify("000002.wal"), FileKind::Wal(2));
        assert_eq!(FileKind::classify("1234567.wal"), FileKind::Wal(1_234_567));
        assert_eq!(FileKind::classify("000002.sst.tmp"), FileKind::TmpFile);
        assert_eq!(FileKind::classify("0002.wal"), FileKind::Other);
        assert_eq!(FileKind::classify("0000002.wal"), FileKind::Other);
        assert_eq!(FileKind::classify("+00002.wal"), FileKind::Other);
        assert_eq!(FileKind::classify("2.sst"), FileKind::Other);
        assert_eq!(FileKind::classify(".DS_Store"), FileKind::Other);
    }

    #[test]
    fn paths_round_trip() {
        let layout = DataDir {
            root: PathBuf::from("data"),
        };
        for file_id in [0, 2, 999_999, 1_234_567] {
            let name = |p: PathBuf| p.file_name().unwrap().to_str().unwrap().to_owned();
            assert_eq!(
                FileKind::classify(&name(layout.sst_path(file_id))),
                FileKind::Sst(file_id)
            );
            assert_eq!(
                FileKind::classify(&name(layout.wal_path(file_id))),
                FileKind::Wal(file_id)
            );
            assert_eq!(
                FileKind::classify(&name(layout.sst_tmp_path(file_id))),
                FileKind::TmpFile
            );
        }
    }

    #[test]
    fn scan_sorts_by_file_id() {
        let (_tmp, dir) = open_temp();
        // By name, 1000000 sorts before 999999.
        for file_id in [7, 1_000_000, 3, 999_999, 0, 12] {
            dir.create_wal(file_id).unwrap();
            dir.write_sst(file_id, b"").unwrap();
        }

        let listing = dir.scan().unwrap();
        assert_eq!(listing.wals, [0, 3, 7, 12, 999_999, 1_000_000]);
        assert_eq!(listing.ssts, [0, 3, 7, 12, 999_999, 1_000_000]);
    }

    #[test]
    fn create_wal_never_overwrites() {
        let (_tmp, dir) = open_temp();
        dir.create_wal(0).unwrap().write_all(b"records").unwrap();

        let err = dir.create_wal(0).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        // assert_eq!(dir.read_wal(0).unwrap(), b"records");
    }

    #[test]
    fn missing_files_are_errors() {
        let (_tmp, dir) = open_temp();
        assert!(dir.open_wal(0).is_err());
        // assert!(dir.read_wal(0).is_err());
        assert!(dir.read_sst(0).is_err());
    }

    #[test]
    fn write_sst_replaces_leftover_tmp_file() {
        let (_tmp, dir) = open_temp();
        fs::write(dir.sst_tmp_path(0), b"longer leftover from a crash").unwrap();
        dir.write_sst(0, b"table").unwrap();
        assert_eq!(fs::read(dir.sst_path(0)).unwrap(), b"table");
        assert!(!dir.sst_tmp_path(0).exists());
    }
}
