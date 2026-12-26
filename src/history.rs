//! Content fingerprints and the SQLite history database.
//!
//! Byte-compatible with the Python Prism (2.x and 3.x), so an existing
//! `prism_log.db` keeps matching and nothing gets recompressed.

use rusqlite::{Connection, OptionalExtension, params};
use sha1::{Digest, Sha1};
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Mutex;

use crate::util::now_stamp;

/// SHA-1 of the whole file up to 50 MB, otherwise SHA-1 of three 2 MB samples
/// (start, middle, end) followed by the decimal file size.
pub fn file_fingerprint(path: &Path) -> std::io::Result<String> {
    let mut f = std::fs::File::open(path)?;
    let size = f.metadata()?.len();
    let mut sha = Sha1::new();
    if size > 50 * 1024 * 1024 {
        let chunk: u64 = 2 * 1024 * 1024;
        let mut buf = vec![0u8; chunk as usize];
        let mut read_at = |f: &mut std::fs::File, pos: SeekFrom, sha: &mut Sha1| -> std::io::Result<()> {
            f.seek(pos)?;
            let mut filled = 0;
            while filled < buf.len() {
                let n = f.read(&mut buf[filled..])?;
                if n == 0 {
                    break;
                }
                filled += n;
            }
            sha.update(&buf[..filled]);
            Ok(())
        };
        read_at(&mut f, SeekFrom::Start(0), &mut sha)?;
        if size > chunk * 2 {
            read_at(&mut f, SeekFrom::Start(size / 2), &mut sha)?;
        }
        if size > chunk {
            read_at(&mut f, SeekFrom::End(-(chunk as i64)), &mut sha)?;
        }
        sha.update(size.to_string().as_bytes());
    } else {
        let mut buf = vec![0u8; 1024 * 1024];
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            sha.update(&buf[..n]);
        }
    }
    Ok(sha.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

pub struct History {
    conn: Mutex<Connection>,
}

impl History {
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        let conn = Connection::open(path)?;
        conn.busy_timeout(std::time::Duration::from_secs(30))?;
        let _ = conn.pragma_update(None, "journal_mode", "WAL");
        let _ = conn.pragma_update(None, "synchronous", "NORMAL");
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS processed_files (file_hash TEXT PRIMARY KEY, output_path TEXT NOT NULL, timestamp TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS path_cache (path TEXT PRIMARY KEY, size INTEGER NOT NULL, mtime_ns INTEGER NOT NULL, file_hash TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS verdicts (file_hash TEXT NOT NULL, settings_key TEXT NOT NULL, timestamp TEXT NOT NULL, PRIMARY KEY (file_hash, settings_key));",
        )?;
        Ok(Self { conn: Mutex::new(conn) })
    }

    pub fn load_fingerprint_cache(&self) -> HashMap<String, (u64, i64, String)> {
        let conn = self.conn.lock().unwrap();
        let mut out = HashMap::new();
        if let Ok(mut stmt) = conn.prepare("SELECT path, size, mtime_ns, file_hash FROM path_cache") {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)? as u64,
                    r.get::<_, i64>(2)?,
                    r.get::<_, String>(3)?,
                ))
            }) {
                for (p, s, m, h) in rows.flatten() {
                    out.insert(p, (s, m, h));
                }
            }
        }
        out
    }

    pub fn store_fingerprints(&self, rows: &[(String, u64, i64, String)]) {
        if rows.is_empty() {
            return;
        }
        let mut conn = self.conn.lock().unwrap();
        if let Ok(tx) = conn.transaction() {
            {
                let Ok(mut stmt) = tx.prepare("INSERT OR REPLACE INTO path_cache (path, size, mtime_ns, file_hash) VALUES (?, ?, ?, ?)")
                else {
                    return;
                };
                for (p, s, m, h) in rows {
                    let _ = stmt.execute(params![p, *s as i64, m, h]);
                }
            }
            let _ = tx.commit();
        }
    }

    pub fn processed_output(&self, fp: &str) -> Option<String> {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT output_path FROM processed_files WHERE file_hash = ?", [fp], |r| r.get(0))
            .optional()
            .ok()
            .flatten()
    }

    pub fn mark_processed(&self, fp: &str, output_path: &str) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute(
            "INSERT OR REPLACE INTO processed_files (file_hash, output_path, timestamp) VALUES (?, ?, ?)",
            params![fp, output_path, now_stamp()],
        );
    }

    pub fn has_verdict(&self, fp: &str, key: &str) -> bool {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT 1 FROM verdicts WHERE file_hash = ? AND settings_key = ?", [fp, key], |_| {
            Ok(())
        })
        .optional()
        .ok()
        .flatten()
        .is_some()
    }

    pub fn mark_verdict(&self, fp: &str, key: &str) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute(
            "INSERT OR REPLACE INTO verdicts (file_hash, settings_key, timestamp) VALUES (?, ?, ?)",
            params![fp, key, now_stamp()],
        );
    }

    pub fn clear(&self) -> bool {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch("DELETE FROM processed_files; DELETE FROM verdicts;").is_ok() && conn.execute_batch("VACUUM").is_ok()
    }
}
