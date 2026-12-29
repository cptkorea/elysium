use std::fs::{self, File};
use std::io::{self, Write};
use std::path::PathBuf;

const WAL_EXT: &str = ".wal";
const SST_EXT: &str = ".sst";
const SST_TMP_EXT: &str = ".sst.tmp";

/// File number shared by a memtable's WAL (`{lsn}.wal`) and the SSTable it is
/// flushed to (`{lsn}.sst`). Allocated in increasing order.
pub(crate) type Lsn = u64;

/// The on-disk structure of a data directory: how files are named, which
/// ones exist, and how new files are made durable in it. Contents are opaque.
pub(crate) struct Layout {
    root: PathBuf,
}

/// Files found in the data directory, grouped by kind. Each list is sorted
/// by file number.
#[derive(Debug, Default)]
pub(crate) struct DirListing {
    pub(crate) ssts: Vec<Lsn>,
    pub(crate) wals: Vec<Lsn>,
    /// Leftovers from flushes interrupted before their rename.
    pub(crate) sst_tmps: Vec<PathBuf>,
}

impl Layout {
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

    /// Lists the WALs, SSTables, and leftover `.sst.tmp` files in the data
    /// directory. Files with unrecognized names are skipped.
    pub fn scan(&self) -> io::Result<DirListing> {
        let mut listing = DirListing::default();
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let name = entry.file_name();
            match name.to_str().map_or(FileKind::Other, FileKind::classify) {
                FileKind::Sst(lsn) => listing.ssts.push(lsn),
                FileKind::Wal(lsn) => listing.wals.push(lsn),
                FileKind::SstTmp => listing.sst_tmps.push(entry.path()),
                FileKind::Other => {
                    tracing::debug!(path = %entry.path().display(), "skipping unrecognized file");
                }
            }
        }
        listing.ssts.sort_unstable();
        listing.wals.sort_unstable();
        Ok(listing)
    }

    /// Atomically writes `bytes` to `{lsn}.sst`: once this returns, the file
    /// exists complete and durable, and a crash at any point before leaves
    /// no `{lsn}.sst` at all.
    ///
    /// Recovery relies on this. It treats the existence of `{lsn}.sst` as
    /// proof that `{lsn}.wal` is safe to delete, so a partially written file
    /// must never appear under the final name.
    ///
    /// The bytes go to `{lsn}.sst.tmp` first, which is fsynced before the
    /// rename so the final name can never point at unwritten data.
    ///
    /// A crash before the rename leaves only the `.sst.tmp` file, which [`Layout::scan`]
    /// will report for cleanup.
    pub(crate) fn write_sst(&self, lsn: Lsn, bytes: &[u8]) -> io::Result<()> {
        let path = self.sst_path(lsn);
        let tmp_path = self.sst_tmp_path(lsn);

        let mut file = File::create(&tmp_path)?;
        file.write_all(&bytes)?;
        file.sync_all()?;

        fs::rename(&tmp_path, &path)?;
        self.sync_dir()?;

        Ok(())
    }

    pub fn wal_path(&self, lsn: Lsn) -> PathBuf {
        self.root.join(file_name(lsn, WAL_EXT))
    }
    pub fn sst_path(&self, lsn: Lsn) -> PathBuf {
        self.root.join(file_name(lsn, SST_EXT))
    }
    pub fn sst_tmp_path(&self, lsn: Lsn) -> PathBuf {
        self.root.join(file_name(lsn, SST_TMP_EXT))
    }
}

fn file_name(lsn: Lsn, ext: &str) -> String {
    format!("{lsn:06}{ext}")
}

/// A file found in the data directory, classified by its name.
#[derive(Debug, PartialEq)]
pub(crate) enum FileKind {
    Sst(Lsn),
    Wal(Lsn),
    /// Leftover from a flush interrupted before its rename.
    SstTmp,
    Other,
}

impl FileKind {
    pub fn classify(name: &str) -> Self {
        if name.ends_with(SST_TMP_EXT) {
            FileKind::SstTmp
        } else if let Some(lsn) = parse_lsn(name, SST_EXT) {
            FileKind::Sst(lsn)
        } else if let Some(lsn) = parse_lsn(name, WAL_EXT) {
            FileKind::Wal(lsn)
        } else {
            FileKind::Other
        }
    }
}

/// Returns the file number if `name` is exactly `file_name(lsn, ext)`.
///
/// Rejects non-canonical names such as `0002.wal`, `2.wal`, or `+00002.wal`
/// so that a parsed number always maps back to the same file.
fn parse_lsn(name: &str, ext: &str) -> Option<Lsn> {
    let lsn = name.strip_suffix(ext)?.parse().ok()?;
    (file_name(lsn, ext) == name).then_some(lsn)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_names() {
        assert_eq!(FileKind::classify("000002.sst"), FileKind::Sst(2));
        assert_eq!(FileKind::classify("000002.wal"), FileKind::Wal(2));
        assert_eq!(FileKind::classify("1234567.wal"), FileKind::Wal(1_234_567));
        assert_eq!(FileKind::classify("000002.sst.tmp"), FileKind::SstTmp);
        assert_eq!(FileKind::classify("0002.wal"), FileKind::Other);
        assert_eq!(FileKind::classify("0000002.wal"), FileKind::Other);
        assert_eq!(FileKind::classify("+00002.wal"), FileKind::Other);
        assert_eq!(FileKind::classify("2.sst"), FileKind::Other);
        assert_eq!(FileKind::classify(".DS_Store"), FileKind::Other);
    }

    #[test]
    fn paths_round_trip() {
        let layout = Layout {
            root: PathBuf::from("data"),
        };
        for lsn in [0, 2, 999_999, 1_234_567] {
            let name = |p: PathBuf| p.file_name().unwrap().to_str().unwrap().to_owned();
            assert_eq!(
                FileKind::classify(&name(layout.sst_path(lsn))),
                FileKind::Sst(lsn)
            );
            assert_eq!(
                FileKind::classify(&name(layout.wal_path(lsn))),
                FileKind::Wal(lsn)
            );
            assert_eq!(
                FileKind::classify(&name(layout.sst_tmp_path(lsn))),
                FileKind::SstTmp
            );
        }
    }
}
