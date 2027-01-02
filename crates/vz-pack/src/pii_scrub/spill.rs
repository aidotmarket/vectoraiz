use super::detect::{
    bounded, correlated_with, kind_from_str, word, word_ranges, Entry, Kind, PERSON,
};
use anyhow::{ensure, Result};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use rustix::fs::{self, Mode, OFlags};
use std::os::unix::fs::PermissionsExt;
use tempfile::TempDir;

const MAX_WORDS: usize = 12;

pub(super) struct Spill {
    // Drop the connection (including cached statements) before removing the directory.
    db: Connection,
    _dir: TempDir,
    source: u64,
    max_words: usize,
    max_len: usize,
    long_lengths: Option<(usize, usize)>,
}

impl Spill {
    pub fn new() -> Result<Self> {
        let dir = tempfile::Builder::new()
            .prefix("vz-scrub-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let parent = fs::open(
            dir.path(),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let file = fs::openat(
            &parent,
            "scratch.sqlite",
            OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::RDWR | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o600),
        )?;
        ensure!(
            fs::fstat(&parent)?.st_mode & 0o777 == 0o700,
            "Unsafe scratch directory"
        );
        ensure!(
            fs::fstat(&file)?.st_mode & 0o777 == 0o600,
            "Unsafe scratch file"
        );
        let db = Connection::open_with_flags(
            dir.path().join("scratch.sqlite"),
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        // A disk-backed rollback journal keeps even a single large source bounded.
        db.execute_batch(
            "
            PRAGMA journal_mode=TRUNCATE;
            PRAGMA synchronous=OFF;
            PRAGMA temp_store=FILE;
            PRAGMA cache_size=-16384;
            PRAGMA mmap_size=0;
            CREATE TABLE tokens (kind TEXT NOT NULL, mac BLOB NOT NULL, num INTEGER NOT NULL,
                PRIMARY KEY(kind, mac)) WITHOUT ROWID;
            CREATE TABLE originals (key TEXT NOT NULL PRIMARY KEY, kind TEXT NOT NULL,
                spelling TEXT NOT NULL, source INTEGER NOT NULL) WITHOUT ROWID;
            CREATE TABLE originals_long (key TEXT NOT NULL PRIMARY KEY, kind TEXT NOT NULL,
                spelling TEXT NOT NULL, source INTEGER NOT NULL) WITHOUT ROWID;
            CREATE TABLE locals (k TEXT NOT NULL PRIMARY KEY) WITHOUT ROWID;
            CREATE TABLE names (k TEXT NOT NULL PRIMARY KEY) WITHOUT ROWID;
        ",
        )?;
        Ok(Self {
            db,
            _dir: dir,
            source: 0,
            max_words: 0,
            max_len: 0,
            long_lengths: None,
        })
    }

    #[cfg(test)]
    pub fn path(&self) -> &std::path::Path {
        self._dir.path()
    }

    // Token writes are private to this detector. Keep one transaction open
    // until the scratch connection closes to avoid a journal cycle per cell.
    pub fn begin_numbers(&self) -> Result<()> {
        self.db.execute_batch("BEGIN")?;
        Ok(())
    }

    pub fn number(&self, kind: Kind, mac: &[u8; 32]) -> Result<Option<usize>> {
        Ok(self
            .db
            .prepare_cached("SELECT num FROM tokens WHERE kind=?1 AND mac=?2")?
            .query_row(params![kind, mac], |row| row.get(0))
            .optional()?)
    }

    pub fn insert_number(&self, kind: Kind, mac: &[u8; 32], num: usize) -> Result<()> {
        self.db
            .prepare_cached("INSERT INTO tokens VALUES (?1, ?2, ?3)")?
            .execute(params![kind, mac, num])?;
        Ok(())
    }

    pub fn begin_source(&mut self) -> Result<()> {
        self.db.execute_batch("SAVEPOINT src")?;
        self.source += 1;
        Ok(())
    }

    pub fn finish_source(&self, scanned: bool) -> Result<()> {
        if !scanned {
            self.db.execute_batch("ROLLBACK TO src")?;
        }
        self.db.execute_batch("RELEASE src")?;
        Ok(())
    }

    pub fn insert(&self, entry: Entry) -> Result<()> {
        let (sql, value) = match entry {
            Entry::Original(value, kind) => return self.original(&value, kind, self.source),
            Entry::Local(k) => ("INSERT OR IGNORE INTO locals VALUES (?1)", k),
            Entry::Name(k) => ("INSERT OR IGNORE INTO names VALUES (?1)", k),
        };
        self.db.prepare_cached(sql)?.execute([value])?;
        Ok(())
    }

    fn original(&self, value: &str, kind: Kind, source: u64) -> Result<()> {
        let mut words = word_ranges(value);
        let first = words
            .next()
            .ok_or_else(|| anyhow::anyhow!("Empty original"))?;
        let mut count = 1;
        let mut end = first.end;
        for range in words.take(MAX_WORDS) {
            count += 1;
            end = range.end;
        }
        // Aho-Corasick prefers the first spelling in BTreeMap order. Within
        // one source the first exact spelling wins, across sources the last.
        let sql = if first.start == 0 && end == value.len() && count <= MAX_WORDS {
            "INSERT INTO originals VALUES (?1, ?2, ?3, ?4)
            ON CONFLICT(key) DO UPDATE SET kind=excluded.kind, spelling=excluded.spelling, source=excluded.source
            WHERE excluded.spelling < spelling OR (excluded.spelling = spelling AND excluded.source > source)"
        } else {
            "INSERT INTO originals_long VALUES (?1, ?2, ?3, ?4)
            ON CONFLICT(key) DO UPDATE SET kind=excluded.kind, spelling=excluded.spelling, source=excluded.source
            WHERE excluded.spelling < spelling OR (excluded.spelling = spelling AND excluded.source > source)"
        };
        self.db.prepare_cached(sql)?.execute(params![
            value.to_ascii_lowercase(),
            kind,
            value,
            source
        ])?;
        Ok(())
    }

    pub fn prepare_matcher(&mut self) -> Result<()> {
        ensure!(self.db.is_autocommit(), "Unfinished discovery source");
        self.db.execute_batch("BEGIN")?;
        {
            // The cursor reads only names. Writes go to separate tables.
            let mut names = self.db.prepare("SELECT k FROM names")?;
            let mut rows = names.query([])?;
            let mut locals = self.db.prepare("SELECT 1 FROM locals WHERE k=?1")?;
            while let Some(row) = rows.next()? {
                let name: String = row.get(0)?;
                if correlated_with(&name, |k| locals.exists([k]))? {
                    self.original(&name, PERSON, 0)?;
                }
            }
        }
        self.db
            .execute_batch("DELETE FROM names; DELETE FROM locals; COMMIT")?;
        let mut keys = self.db.prepare("SELECT key FROM originals")?;
        let mut rows = keys.query([])?;
        while let Some(row) = rows.next()? {
            let key = row.get_ref(0)?.as_str()?;
            self.max_words = self.max_words.max(word_ranges(key).count());
            self.max_len = self.max_len.max(key.len());
        }
        self.long_lengths = self.db.query_row(
            "SELECT min(length(CAST(key AS BLOB))), max(length(CAST(key AS BLOB))) FROM originals_long",
            [],
            |row| Ok(row.get::<_, Option<usize>>(0)?.zip(row.get(1)?)),
        )?;
        Ok(())
    }

    pub fn has_originals(&self) -> bool {
        self.max_words > 0 || self.long_lengths.is_some()
    }

    pub fn matches(&self, text: &str) -> Result<Vec<(usize, usize, Kind)>> {
        let mut matches = Vec::new();
        let lower = text.to_ascii_lowercase();
        if self.max_words > 0 {
            let mut lookup = self
                .db
                .prepare_cached("SELECT kind FROM originals WHERE key=?1")?;
            let words: Vec<_> = word_ranges(text).collect();
            for (i, first) in words.iter().enumerate() {
                for last in words[i..].iter().take(self.max_words).rev() {
                    if last.end - first.start <= self.max_len {
                        if let Some(kind) = lookup_kind(&mut lookup, &lower[first.start..last.end])?
                        {
                            matches.push((first.start, last.end, kind));
                        }
                    }
                }
            }
        }
        if let Some((min, max)) = self.long_lengths.filter(|(min, _)| *min <= text.len()) {
            let mut lookup = self
                .db
                .prepare_cached("SELECT kind FROM originals_long WHERE key=?1")?;
            for (start, _) in text.char_indices() {
                if text[..start].chars().next_back().is_some_and(word) {
                    continue;
                }
                let mut end = (start + max).min(text.len());
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
                if end - start < min {
                    break;
                }
                for stop in std::iter::once(end).chain(
                    text[start..end]
                        .char_indices()
                        .rev()
                        .map(|(i, _)| start + i),
                ) {
                    if stop - start < min {
                        break;
                    }
                    if bounded(text, start..stop) {
                        if let Some(kind) = lookup_kind(&mut lookup, &lower[start..stop])? {
                            matches.push((start, stop, kind));
                        }
                    }
                }
            }
            matches.sort_by_key(|&(start, end, _)| (start, std::cmp::Reverse(end)));
        }
        Ok(matches)
    }
}

fn lookup_kind(lookup: &mut rusqlite::Statement<'_>, key: &str) -> Result<Option<Kind>> {
    Ok(lookup
        .query_row([key], |row| kind_from_str(row.get_ref(0)?.as_str()?))
        .optional()?)
}
