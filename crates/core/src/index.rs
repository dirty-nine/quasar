//! SQLite index of scanned files.

use crate::{FileEntry, FileKind, Result};
use rusqlite::{params, Connection};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

pub struct Index {
    conn: Connection,
}

/// Lossless path encoding (raw OS bytes / UTF-16LE on Windows).
fn path_to_blob(p: &Path) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        p.as_os_str().as_bytes().to_vec()
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        p.as_os_str().encode_wide().flat_map(|u| u.to_le_bytes()).collect()
    }
}

fn blob_to_path(b: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        PathBuf::from(std::ffi::OsString::from_vec(b.to_vec()))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        let w: Vec<u16> = b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        PathBuf::from(std::ffi::OsString::from_wide(&w))
    }
}

fn kind_str(k: FileKind) -> &'static str {
    match k {
        FileKind::Image => "image",
        FileKind::Video => "video",
        FileKind::Sidecar => "sidecar",
        FileKind::Raw => "raw",
        FileKind::Other => "other",
    }
}

fn kind_from(s: &str) -> FileKind {
    match s {
        "image" => FileKind::Image,
        "video" => FileKind::Video,
        "sidecar" => FileKind::Sidecar,
        "raw" => FileKind::Raw,
        _ => FileKind::Other,
    }
}

impl Index {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS files(
                path BLOB PRIMARY KEY,
                size INTEGER NOT NULL,
                mtime INTEGER NOT NULL,
                kind TEXT NOT NULL,
                ext TEXT NOT NULL,
                group_id INTEGER
            );",
        )?;
        Ok(Index { conn })
    }

    /// Replace the whole index with `entries` in one transaction, so files that
    /// vanished since the last scan disappear from the totals.
    pub fn replace_all(&self, entries: &[FileEntry]) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute("DELETE FROM files", [])?;
        Self::insert(&tx, entries)?;
        tx.commit()?;
        Ok(())
    }

    /// Paths stored in the index (lossless round trip).
    pub fn paths(&self) -> Result<Vec<PathBuf>> {
        let mut st = self.conn.prepare("SELECT path FROM files ORDER BY path")?;
        let rows = st.query_map([], |r| Ok(blob_to_path(&r.get::<_, Vec<u8>>(0)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn upsert(&self, entries: &[FileEntry]) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        Self::insert(&tx, entries)?;
        tx.commit()?;
        Ok(())
    }

    fn insert(tx: &rusqlite::Transaction<'_>, entries: &[FileEntry]) -> Result<()> {
        {
            let mut st = tx.prepare(
                "INSERT INTO files(path,size,mtime,kind,ext,group_id) VALUES(?1,?2,?3,?4,?5,?6)
                 ON CONFLICT(path) DO UPDATE SET size=excluded.size, mtime=excluded.mtime,
                 kind=excluded.kind, ext=excluded.ext, group_id=excluded.group_id",
            )?;
            for e in entries {
                let mtime = e.mtime.duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as i64).unwrap_or(0);
                st.execute(params![
                    path_to_blob(&e.path),
                    e.size as i64,
                    mtime,
                    kind_str(e.kind),
                    e.ext,
                    e.group.map(|g| g as i64)
                ])?;
            }
        }
        Ok(())
    }

    /// `(kind, file count, total bytes)` per kind, ordered by kind name.
    pub fn totals_by_kind(&self) -> Result<Vec<(FileKind, u64, u64)>> {
        let q = || -> rusqlite::Result<Vec<(FileKind, u64, u64)>> {
            let mut st = self
                .conn
                .prepare("SELECT kind, COUNT(*), COALESCE(SUM(size),0) FROM files GROUP BY kind ORDER BY kind")?;
            let rows = st.query_map([], |r| {
                Ok((kind_from(&r.get::<_, String>(0)?), r.get::<_, i64>(1)? as u64, r.get::<_, i64>(2)? as u64))
            })?;
            rows.collect()
        };
        Ok(q()?)
    }

    /// `(parent directory, total bytes)`, ordered by directory.
    pub fn totals_by_dir(&self) -> Result<Vec<(PathBuf, u64)>> {
        let q = || -> rusqlite::Result<Vec<(PathBuf, u64)>> {
            let mut st = self.conn.prepare("SELECT path, size FROM files")?;
            let rows = st.query_map([], |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, i64>(1)? as u64)))?;
            let mut map = std::collections::BTreeMap::<PathBuf, u64>::new();
            for row in rows {
                let (p, s) = row?;
                let dir = blob_to_path(&p).parent().map(Path::to_path_buf).unwrap_or_default();
                *map.entry(dir).or_default() += s;
            }
            Ok(map.into_iter().collect())
        };
        Ok(q()?)
    }
}
