use super::detect::{
    bounded, correlated_with, kind_from_str, word, word_ranges, Entry, Kind, PERSON,
};
use anyhow::{ensure, Result};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use rustix::fs::{self, Mode, OFlags};
use std::{os::unix::fs::PermissionsExt, path::Path, sync::atomic::AtomicBool};
use tempfile::TempDir;

const MAX_WORDS: usize = 12;
const PREFIX_LEN: usize = 3;

pub(super) struct Spill {
    // Drop the connection (including cached statements) before removing the directory.
    db: Connection,
    _dir: TempDir,
    source: u64,
    max_words: usize,
    max_len: usize,
    min_long_len: Option<usize>,
    short_long_lens: Vec<usize>,
    #[cfg(test)]
    pub(super) long_lookups: std::cell::Cell<usize>,
}

impl Spill {
    pub fn new() -> Result<Self> {
        Self::new_in(&std::env::temp_dir())
    }

    pub(super) fn new_in(base: &Path) -> Result<Self> {
        let root = base.canonicalize()?;
        let dir = tempfile::Builder::new()
            .prefix("vz-scrub-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(&root)?;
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
                spelling TEXT NOT NULL, source INTEGER NOT NULL, prefix BLOB NOT NULL) WITHOUT ROWID;
            CREATE TABLE originals_long_lens (prefix BLOB NOT NULL, len INTEGER NOT NULL,
                PRIMARY KEY(prefix, len)) WITHOUT ROWID;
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
            min_long_len: None,
            short_long_lens: Vec::new(),
            #[cfg(test)]
            long_lookups: std::cell::Cell::new(0),
        })
    }

    #[cfg(test)]
    pub fn path(&self) -> &Path {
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
        let key = value.to_ascii_lowercase();
        if first.start == 0 && end == value.len() && count <= MAX_WORDS {
            let sql = "INSERT INTO originals VALUES (?1, ?2, ?3, ?4)
            ON CONFLICT(key) DO UPDATE SET kind=excluded.kind, spelling=excluded.spelling, source=excluded.source
            WHERE excluded.spelling < spelling OR (excluded.spelling = spelling AND excluded.source > source)";
            self.db
                .prepare_cached(sql)?
                .execute(params![key, kind, value, source])?;
        } else {
            let prefix = &key.as_bytes()[..key.len().min(PREFIX_LEN)];
            let sql = "INSERT INTO originals_long VALUES (?1, ?2, ?3, ?4, ?5)
            ON CONFLICT(key) DO UPDATE SET kind=excluded.kind, spelling=excluded.spelling, source=excluded.source
            WHERE excluded.spelling < spelling OR (excluded.spelling = spelling AND excluded.source > source)";
            self.db
                .prepare_cached(sql)?
                .execute(params![key, kind, value, source, prefix])?;
        }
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
        self.db.execute_batch(
            "DELETE FROM names; DELETE FROM locals; DELETE FROM originals_long_lens;",
        )?;
        self.db.execute(
            "INSERT OR IGNORE INTO originals_long_lens
             SELECT prefix, length(CAST(key AS BLOB)) FROM originals_long
             WHERE length(CAST(key AS BLOB)) >= ?1",
            [PREFIX_LEN],
        )?;
        self.min_long_len = self.db.query_row(
            "SELECT min(length(CAST(key AS BLOB))) FROM originals_long",
            [],
            |row| row.get(0),
        )?;
        self.short_long_lens = self
            .db
            .prepare(
                "SELECT DISTINCT length(CAST(key AS BLOB)) AS len FROM originals_long
                 WHERE length(CAST(key AS BLOB)) < ?1 ORDER BY len DESC",
            )?
            .query_map([PREFIX_LEN], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        self.db.execute_batch("COMMIT")?;
        let mut keys = self.db.prepare("SELECT key FROM originals")?;
        let mut rows = keys.query([])?;
        while let Some(row) = rows.next()? {
            let key = row.get_ref(0)?.as_str()?;
            self.max_words = self.max_words.max(word_ranges(key).count());
            self.max_len = self.max_len.max(key.len());
        }
        Ok(())
    }

    pub fn has_originals(&self) -> bool {
        self.max_words > 0 || self.min_long_len.is_some()
    }

    #[cfg(test)]
    pub fn matches(&self, text: &str, cancel: &AtomicBool) -> Result<Vec<(usize, usize, Kind)>> {
        let mut matches = Vec::new();
        self.visit_matches(text, cancel, |start, stop, kind| {
            matches.push((start, stop, kind));
            false
        })?;
        Ok(matches)
    }

    /// Visit matches left to right, longest first at each start. A reservation
    /// rules out every shorter match at that start.
    pub fn visit_matches(
        &self,
        text: &str,
        cancel: &AtomicBool,
        mut visit: impl FnMut(usize, usize, Kind) -> bool,
    ) -> Result<()> {
        let lower = text.to_ascii_lowercase();
        let mut originals = self
            .db
            .prepare_cached("SELECT kind FROM originals WHERE key=?1")?;
        let mut long = self
            .db
            .prepare_cached("SELECT kind FROM originals_long WHERE key=?1")?;
        let mut prefix_lookup = self.db.prepare_cached(
            "SELECT len FROM originals_long_lens WHERE prefix=?1 ORDER BY len DESC",
        )?;
        let mut last_prefix: Option<(&[u8], Vec<usize>)> = None;
        let mut words = word_ranges(text);
        let mut window: std::collections::VecDeque<_> =
            words.by_ref().take(self.max_words).collect();
        let mut candidates = Vec::new();

        for (index, (start, _)) in text.char_indices().enumerate() {
            let remaining = text.len() - start;
            let try_long = self.min_long_len.is_some_and(|min| remaining >= min);
            if window.is_empty() && !try_long {
                break;
            }
            if index % 256 == 0 {
                super::check(cancel)?;
            }
            if text[..start].chars().next_back().is_some_and(word) {
                continue;
            }

            candidates.clear();
            if window.front().is_some_and(|first| first.start == start) {
                for range in &window {
                    if range.end - start > self.max_len {
                        break;
                    }
                    candidates.push((range.end, false));
                }
                window.pop_front();
                window.extend(words.next());
            }
            if try_long {
                let lengths = if remaining >= PREFIX_LEN {
                    let prefix = &lower.as_bytes()[start..start + PREFIX_LEN];
                    if last_prefix.as_ref().is_none_or(|(last, _)| *last != prefix) {
                        let mut rows = prefix_lookup.query([prefix])?;
                        let mut lengths = Vec::new();
                        while let Some(row) = rows.next()? {
                            super::check(cancel)?;
                            lengths.push(row.get(0)?);
                        }
                        // Count each length row, or one probe for an absent prefix.
                        #[cfg(test)]
                        self.long_lookups
                            .set(self.long_lookups.get() + lengths.len().max(1));
                        last_prefix = Some((prefix, lengths));
                    }
                    &last_prefix.as_ref().unwrap().1[..]
                } else {
                    &[]
                };
                for &len in self.short_long_lens.iter().chain(lengths) {
                    super::check(cancel)?;
                    if len > remaining {
                        continue;
                    }
                    let stop = start + len;
                    if text.is_char_boundary(stop) && bounded(text, start..stop) {
                        candidates.push((stop, true));
                    }
                }
            }

            candidates.sort_unstable_by_key(|&(stop, _)| std::cmp::Reverse(stop));
            for &(stop, is_long) in &candidates {
                let lookup = if is_long {
                    super::check(cancel)?;
                    #[cfg(test)]
                    self.long_lookups.set(self.long_lookups.get() + 1);
                    &mut long
                } else {
                    &mut originals
                };
                if let Some(kind) = lookup_kind(lookup, &lower[start..stop])? {
                    if visit(start, stop, kind) {
                        break;
                    }
                }
            }
        }
        Ok(())
    }
}

fn lookup_kind(lookup: &mut rusqlite::Statement<'_>, key: &str) -> Result<Option<Kind>> {
    Ok(lookup
        .query_row([key], |row| kind_from_str(row.get_ref(0)?.as_str()?))
        .optional()?)
}
