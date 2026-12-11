use super::rows::Rows;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::daemon_protocol::write_atomic;
use crate::degraded::{live, DegradedMode, SESSIONS_UNREADABLE};
use crate::lockfile::{self, LockFile};

/// How long a session write waits for `sessions.lock` before giving up.
pub const SESSION_LOCK_TIMEOUT: Duration = Duration::from_secs(10);

/// Reads an epoch field as whole seconds. Another writer (the hook's file
/// fallback, in Python) may put `time.time()` there, `1792333398.318963`:
/// that is read, truncated, and written back as an integer by the next save.
/// Anything that is not a non-negative number is an error naming `field`.
struct EpochSeconds(&'static str);

impl<'de> serde::de::Visitor<'de> for EpochSeconds {
    type Value = i64;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "a non-negative number of epoch seconds for `{}`", self.0)
    }

    fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<i64, E> {
        if v < 0 {
            return Err(E::custom(format!("`{}` is negative ({v})", self.0)));
        }
        Ok(v)
    }

    fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<i64, E> {
        i64::try_from(v).map_err(|_| E::custom(format!("`{}` is out of range ({v})", self.0)))
    }

    fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<i64, E> {
        if !v.is_finite() || !(0.0..9.0e18).contains(&v) {
            return Err(E::custom(format!(
                "`{}` is not a usable number of seconds ({v})",
                self.0
            )));
        }
        Ok(v as i64)
    }
}

macro_rules! epoch_field {
    ($name:ident, $field:literal) => {
        fn $name<'de, D: serde::Deserializer<'de>>(d: D) -> Result<i64, D::Error> {
            d.deserialize_any(EpochSeconds($field))
        }
    };
}
epoch_field!(created_at_seconds, "created_at");
epoch_field!(updated_at_seconds, "updated_at");
epoch_field!(last_accessed_seconds, "last_accessed");

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionData {
    pub id: String,
    pub summary: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub pending_tasks: String,
    #[serde(default)]
    pub decisions: String,
    #[serde(default)]
    pub files_touched: String,
    #[serde(default)]
    pub constraints: String,
    #[serde(default)]
    pub assumptions: String,
    #[serde(default)]
    pub blockers: String,
    #[serde(default, deserialize_with = "created_at_seconds")]
    pub created_at: i64,
    #[serde(default, deserialize_with = "updated_at_seconds")]
    pub updated_at: i64,
    #[serde(default)]
    pub confidence: f32,
    #[serde(default, deserialize_with = "last_accessed_seconds")]
    pub last_accessed: i64,
}

const DECAY_PER_WEEK: f32 = 0.05;
const ARCHIVE_THRESHOLD: f32 = 0.3;
const INITIAL_CONFIDENCE: f32 = 0.7;

impl SessionData {
    pub fn compute_confidence(&self, now_epoch: i64) -> f32 {
        let base = if self.confidence > 0.0 {
            self.confidence
        } else {
            INITIAL_CONFIDENCE
        };
        let last = if self.last_accessed > 0 {
            self.last_accessed
        } else {
            self.updated_at.max(self.created_at)
        };
        let weeks_elapsed = ((now_epoch - last) as f32 / 604800.0).max(0.0);
        (base - DECAY_PER_WEEK * weeks_elapsed).clamp(0.0, 1.0)
    }

    pub fn is_archived(&self, now_epoch: i64) -> bool {
        self.compute_confidence(now_epoch) < ARCHIVE_THRESHOLD
    }

    pub fn touch(&mut self, now_epoch: i64) {
        self.last_accessed = now_epoch;
    }
}

/// Who wrote a record, as far as its id says. Consolidation merges records of
/// one owner only: two records of different sessions are different lines of
/// work, however alike their text embeds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owner<'a> {
    /// `session_<yyyy-mm-dd>_<key>`: one client session, named by its key.
    Session(&'a str),
    /// `named_<name>`: a label the caller chose, shared by design.
    Named,
    /// `session_<yyyy-mm-dd>`, and any id of another shape: written by
    /// whichever sessions saved that day, so it may hold several lines of work.
    Legacy,
}

/// The owner a record's id names (see [`Owner`]).
pub fn owner_of(id: &str) -> Owner<'_> {
    if id.starts_with("named_") {
        return Owner::Named;
    }
    let Some(rest) = id.strip_prefix("session_") else {
        return Owner::Legacy;
    };
    match (rest.get(..10), rest.get(10..)) {
        (Some(date), Some(tail)) if looks_like_date(date) => match tail.strip_prefix('_') {
            Some(key) if !key.is_empty() => Owner::Session(key),
            _ => Owner::Legacy,
        },
        _ => Owner::Legacy,
    }
}

fn looks_like_date(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 10
        && b.iter().enumerate().all(|(i, c)| {
            if i == 4 || i == 7 {
                *c == b'-'
            } else {
                c.is_ascii_digit()
            }
        })
}

impl Owner<'_> {
    /// Whether records of these two owners may be merged: the same session, or
    /// two named records. A legacy record never merges, since it may already
    /// hold several sessions.
    pub fn may_merge_with(&self, other: &Owner<'_>) -> bool {
        match (self, other) {
            (Owner::Session(a), Owner::Session(b)) => a == b,
            (Owner::Named, Owner::Named) => true,
            _ => false,
        }
    }
}

/// Environment variables a client sets to its own session id, tried in order.
/// Claude Code exports `CLAUDE_CODE_SESSION_ID` to the MCP servers it starts;
/// another client is one more entry here.
pub const SESSION_ENV_VARS: &[&str] = &["CLAUDE_CODE_SESSION_ID"];

/// Length of the key a client session id is shortened to in a record id.
const SESSION_KEY_LEN: usize = 8;

/// The short key of a client's session id: its first eight ASCII
/// alphanumerics, lowercased (a UUID's first block). `None` when it has none.
pub fn session_key(raw: &str) -> Option<String> {
    let key: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(SESSION_KEY_LEN)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    (!key.is_empty()).then_some(key)
}

/// Who is calling: the `session` argument when given, else the first of
/// [`SESSION_ENV_VARS`] that `env` knows. `None` is "caller unknown".
pub fn caller_key(arg: Option<&str>, env: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    arg.and_then(session_key).or_else(|| {
        SESSION_ENV_VARS
            .iter()
            .find_map(|var| env(var).as_deref().and_then(session_key))
    })
}

/// The id of a day's record: `session_<yyyy-mm-dd>` made the caller's own by
/// its key, or left as the shared day record when the caller is unknown.
pub fn record_id(date_id: &str, key: Option<&str>) -> String {
    match key {
        Some(key) => format!("{date_id}_{key}"),
        None => date_id.to_string(),
    }
}

/// What [`SessionStore::sweep_embeddings`] removed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EmbeddingSweep {
    /// Entries whose id names no record.
    pub no_record: usize,
    /// Older entries of an id that has a newer one.
    pub duplicates: usize,
}

impl EmbeddingSweep {
    pub fn removed(&self) -> usize {
        self.no_record + self.duplicates
    }

    /// One line saying what went, or `None` when nothing did.
    pub fn report(&self) -> Option<String> {
        (self.removed() > 0).then(|| {
            format!(
                "Embedding sweep removed {} entries ({} with no record, {} duplicate).",
                self.removed(),
                self.no_record,
                self.duplicates
            )
        })
    }
}

/// A session file that did not read, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skipped {
    pub file: PathBuf,
    pub reason: String,
}

/// What a read of the sessions directory found.
#[derive(Debug, Clone)]
pub struct Scan {
    pub sessions: Vec<SessionData>,
    pub skipped: Vec<Skipped>,
}

pub struct SessionStore {
    sessions_dir: PathBuf,
}

impl SessionStore {
    pub fn open(project_root: &Path) -> Result<Self> {
        let sessions_dir = project_root.join(".infigraph").join("sessions");
        std::fs::create_dir_all(&sessions_dir)?;
        let store = Self { sessions_dir };
        store.migrate_from_kuzu()?;
        Ok(store)
    }

    pub fn sessions_dir(&self) -> &Path {
        &self.sessions_dir
    }

    /// The lock a read-modify-write of a session holds: `save` replaces the
    /// file atomically, so a reader never needs it, but two writers that each
    /// load, change and save would lose one update without it. Not reentrant:
    /// a caller already holding it must not call [`touch_session`].
    ///
    /// [`touch_session`]: Self::touch_session
    pub fn lock(&self) -> Result<LockFile> {
        lockfile::acquire(
            &self.sessions_dir.join("sessions.lock"),
            "session-write",
            SESSION_LOCK_TIMEOUT,
        )
    }

    /// Replaces the session's file in one rename, so a concurrent `load` sees
    /// the old session or the new one, never an empty or half-written file
    /// (`save_session` once failed with "failed to parse session" that way).
    pub fn save(&self, session: &SessionData) -> Result<()> {
        let path = self.session_path(&session.id);
        let json = serde_json::to_string_pretty(session)?;
        write_atomic(&path, &json)
    }

    pub fn load(&self, session_id: &str) -> Result<Option<SessionData>> {
        let path = self.session_path(session_id);
        let content = match std::fs::read_to_string(&path) {
            Ok(content) => content,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        // The parser's own words go in the message: `with_context` would hide
        // them from every caller that prints the error with `{}`.
        let session: SessionData = serde_json::from_str(&content)
            .map_err(|e| anyhow::anyhow!("failed to parse session {}: {e}", path.display()))?;
        Ok(Some(session))
    }

    /// Every session that reads, newest first, and every session file that
    /// does not, with why. The skipped files are also reported as the degraded
    /// mode `sessions-unreadable` (and cleared once all read again), so a
    /// session that vanishes from a list says so where a person looks.
    pub fn scan(&self) -> Result<Scan> {
        let mut sessions = Vec::new();
        let mut skipped = Vec::new();
        for entry in std::fs::read_dir(&self.sessions_dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if (name_str.starts_with("session_") || name_str.starts_with("named_"))
                && name_str.ends_with(".json")
            {
                let read = std::fs::read_to_string(entry.path())
                    .map_err(|e| e.to_string())
                    .and_then(|content| {
                        serde_json::from_str::<SessionData>(&content).map_err(|e| e.to_string())
                    });
                match read {
                    Ok(session) => sessions.push(session),
                    Err(reason) => skipped.push(Skipped {
                        file: entry.path(),
                        reason,
                    }),
                }
            }
        }
        sessions.sort_by_key(|s| std::cmp::Reverse(s.created_at));
        skipped.sort_by(|a, b| a.file.cmp(&b.file));
        self.report(&skipped);
        Ok(Scan { sessions, skipped })
    }

    pub fn list_all(&self) -> Result<Vec<SessionData>> {
        Ok(self.scan()?.sessions)
    }

    /// The project this store belongs to, when its directory is
    /// `<project>/.infigraph/sessions`.
    fn project_root(&self) -> Option<&Path> {
        let infigraph = self.sessions_dir.parent()?;
        (infigraph.file_name()? == ".infigraph")
            .then(|| infigraph.parent())
            .flatten()
    }

    fn report(&self, skipped: &[Skipped]) {
        let Some(root) = self.project_root() else {
            return;
        };
        match skipped.first() {
            Some(first) => live::set(
                root,
                DegradedMode::SessionsUnreadable {
                    count: skipped.len(),
                    first: format!(
                        "{}: {}",
                        first
                            .file
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default(),
                        first.reason
                    ),
                },
            ),
            None => live::clear(root, SESSIONS_UNREADABLE),
        }
    }

    pub fn list_active(&self, now_epoch: i64) -> Result<Vec<SessionData>> {
        let all = self.list_all()?;
        Ok(all
            .into_iter()
            .filter(|s| !s.is_archived(now_epoch))
            .collect())
    }

    pub fn purge_expired(&self, now_epoch: i64) -> Result<Vec<String>> {
        let all = self.list_all()?;
        let mut deleted = Vec::new();
        for session in &all {
            if session.compute_confidence(now_epoch) < 0.1 {
                self.delete(&session.id)?;
                deleted.push(session.id.clone());
            }
        }
        Ok(deleted)
    }

    /// Drop the `embeddings.bin` entries nothing reads: one whose id names no
    /// record (its record was purged or expired without it), and every entry
    /// of an id but the newest (the file is written newest last). A record is
    /// never touched, and an id whose record cannot be read keeps its entry.
    /// The caller holds [`SessionStore::lock`]. Writes only if something went.
    pub fn sweep_embeddings(&self) -> Result<EmbeddingSweep> {
        let path = self.sessions_dir.join("embeddings.bin");
        let mut sweep = EmbeddingSweep::default();
        if !path.exists() {
            return Ok(sweep);
        }
        let entries = crate::embed::load_embeddings(&path)?;
        let mut kept: Vec<(String, Vec<f32>)> = Vec::with_capacity(entries.len());
        let mut seen = std::collections::HashSet::new();
        for (id, vector) in entries.into_iter().rev() {
            if !seen.insert(id.clone()) {
                sweep.duplicates += 1;
            } else if matches!(self.load(&id), Ok(None)) {
                sweep.no_record += 1;
            } else {
                kept.push((id, vector));
            }
        }
        if sweep.removed() > 0 {
            kept.reverse();
            crate::embed::save_embeddings(&path, &kept)?;
        }
        Ok(sweep)
    }

    pub fn touch_session(&self, session_id: &str) -> Result<()> {
        let _lock = self.lock()?;
        if let Some(mut session) = self.load(session_id)? {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            session.touch(now);
            self.save(&session)?;
        }
        Ok(())
    }

    pub fn list_recent(&self, limit: usize) -> Result<Vec<SessionData>> {
        let mut all = self.list_all()?;
        all.truncate(limit);
        Ok(all)
    }

    pub fn list_by_updated(&self) -> Result<Vec<SessionData>> {
        let mut sessions = self.list_all()?;
        sessions.sort_by_key(|s| std::cmp::Reverse(s.updated_at));
        Ok(sessions)
    }

    pub fn load_by_name(&self, name: &str) -> Result<Option<SessionData>> {
        let id = format!("named_{}", name.to_lowercase().replace(' ', "_"));
        self.load(&id)
    }

    pub fn delete(&self, session_id: &str) -> Result<()> {
        let path = self.session_path(session_id);
        if path.exists() {
            std::fs::remove_file(&path)?;
        }
        Ok(())
    }

    /// Buffer-pool budget for the legacy sessions read. Small on purpose: this
    /// runs one query against a small file, once, during migration.
    const LEGACY_SESSION_READ_POOL_BYTES: u64 = 64 * 1024 * 1024;

    fn read_kuzu_sessions(db_path: &Path) -> Vec<SessionData> {
        // Read-only, and with a bounded pool. This is a one-off migration
        // READ of a legacy store: opening it writable takes Kuzu's
        // cross-process writer-exclusivity lock for no reason, and would
        // create the database as a side effect if it were missing -- a read
        // that creates a database is a bug, not a feature. `migrate_from_kuzu`
        // already returns early unless the path exists, so read-only cannot
        // fail here for want of creation. The default pool is auto-detected
        // from system RAM, which is wildly out of proportion for one query
        // against a legacy sessions file.
        let config = crate::pools::lbug_config(
            kuzu::SystemConfig::default()
                .read_only(true)
                .buffer_pool_size(Self::LEGACY_SESSION_READ_POOL_BYTES),
        );
        let db = match kuzu::Database::new(db_path, config) {
            Ok(db) => db,
            Err(_) => return Vec::new(),
        };
        let conn = match kuzu::Connection::new(&db) {
            Ok(c) => c,
            Err(_) => return Vec::new(),
        };
        let query = "MATCH (s:Session) RETURN s.id, s.summary, s.pending_tasks, s.decisions, \
                     s.files_touched, s.created_at, s.updated_at, s.constraints, s.assumptions, s.blockers";
        let result = match conn.query(query) {
            Ok(r) => r,
            Err(_) => return Vec::new(),
        };
        let mut collected = Vec::new();
        for row in Rows::from(result) {
            // #181: unlike the `QueryExec`-backed reads, this queries the
            // connection directly, so `row.get(i)` is a `kuzu::Value` rather
            // than a `String`. `raw_string` takes the stored string as-is;
            // the previous `trim_matches('"')` stripped any quote a summary
            // or field genuinely began or ended with.
            let get = |i: usize| {
                row.get(i)
                    .map(crate::graph::store_util::raw_string)
                    .unwrap_or_default()
                    .to_string()
            };
            let id = get(0);
            if id.is_empty() {
                continue;
            }
            let created: i64 = get(5).parse().unwrap_or(0);
            let updated: i64 = get(6).parse().unwrap_or(created);
            collected.push(SessionData {
                id,
                name: String::new(),
                summary: get(1),
                pending_tasks: get(2),
                decisions: get(3),
                files_touched: get(4),
                constraints: get(7),
                assumptions: get(8),
                blockers: get(9),
                created_at: created,
                updated_at: updated,
                confidence: 0.0,
                last_accessed: 0,
            });
        }
        collected
    }

    fn session_path(&self, session_id: &str) -> PathBuf {
        self.sessions_dir.join(format!("{session_id}.json"))
    }

    pub fn open_dir(sessions_dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(sessions_dir)?;
        Ok(Self {
            sessions_dir: sessions_dir.to_path_buf(),
        })
    }

    fn migrate_from_kuzu(&self) -> Result<()> {
        let db_path = self.sessions_dir.join("db");
        if !db_path.exists() {
            return Ok(());
        }

        let sessions = Self::read_kuzu_sessions(&db_path);

        let mut count = 0u32;
        for session in &sessions {
            let json_path = self.session_path(&session.id);
            if json_path.exists() {
                continue;
            }
            self.save(session)?;
            count += 1;
        }

        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(self.sessions_dir.join(".migrated_to_json"));
        let _ = std::fs::remove_file(self.sessions_dir.join("latest_session.json"));
        eprintln!("Migrated {count} session(s) from KuzuDB to JSON files, removed old session DB");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_session(id: &str, created_at: i64, updated_at: i64) -> SessionData {
        SessionData {
            id: id.to_string(),
            name: String::new(),
            summary: format!("work on {id}"),
            pending_tasks: String::new(),
            decisions: String::new(),
            files_touched: String::new(),
            constraints: String::new(),
            assumptions: String::new(),
            blockers: String::new(),
            created_at,
            updated_at,
            confidence: 0.0,
            last_accessed: 0,
        }
    }

    #[test]
    fn an_id_names_its_owner() {
        assert_eq!(
            owner_of("session_2026-11-14_2407ef7a"),
            Owner::Session("2407ef7a")
        );
        assert_eq!(owner_of("named_jwt-refresh"), Owner::Named);
        // The date-keyed record several sessions wrote to, and ids of any other shape.
        assert_eq!(owner_of("session_2026-11-14"), Owner::Legacy);
        assert_eq!(owner_of("session_2026-11-14_"), Owner::Legacy);
        assert_eq!(owner_of("session_not-a-date_abc"), Owner::Legacy);
        assert_eq!(owner_of("consolidated_1792117312"), Owner::Legacy);
        assert_eq!(owner_of("session_"), Owner::Legacy);
    }

    #[test]
    fn records_merge_only_within_one_owner() {
        let a = Owner::Session("aaaaaaaa");
        let b = Owner::Session("bbbbbbbb");
        assert!(a.may_merge_with(&a));
        assert!(!a.may_merge_with(&b));
        assert!(Owner::Named.may_merge_with(&Owner::Named));
        assert!(!a.may_merge_with(&Owner::Named));
        // A legacy record may hold several sessions: it merges with nothing,
        // not even another legacy record.
        assert!(!Owner::Legacy.may_merge_with(&Owner::Legacy));
        assert!(!Owner::Legacy.may_merge_with(&a));
    }

    #[test]
    fn test_save_load_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::open_dir(dir.path()).unwrap();
        let s = make_session("session_2026-06-08", 1000, 2000);
        store.save(&s).unwrap();
        let loaded = store.load("session_2026-06-08").unwrap().unwrap();
        assert_eq!(loaded.id, "session_2026-06-08");
        assert_eq!(loaded.updated_at, 2000);
    }

    #[test]
    fn test_list_all_sorted_by_created() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::open_dir(dir.path()).unwrap();
        store
            .save(&make_session("session_2026-06-05", 100, 200))
            .unwrap();
        store
            .save(&make_session("session_2026-06-07", 300, 400))
            .unwrap();
        store
            .save(&make_session("session_2026-06-06", 200, 500))
            .unwrap();

        let all = store.list_all().unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].id, "session_2026-06-07");
        assert_eq!(all[1].id, "session_2026-06-06");
        assert_eq!(all[2].id, "session_2026-06-05");
    }

    #[test]
    fn test_list_by_updated_sorted() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::open_dir(dir.path()).unwrap();
        store
            .save(&make_session("session_2026-06-05", 100, 500))
            .unwrap();
        store
            .save(&make_session("session_2026-06-07", 300, 300))
            .unwrap();
        store
            .save(&make_session("session_2026-06-06", 200, 400))
            .unwrap();

        let sorted = store.list_by_updated().unwrap();
        assert_eq!(sorted[0].id, "session_2026-06-05");
        assert_eq!(sorted[1].id, "session_2026-06-06");
        assert_eq!(sorted[2].id, "session_2026-06-07");
    }

    #[test]
    fn test_list_recent_truncates() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::open_dir(dir.path()).unwrap();
        store
            .save(&make_session("session_2026-06-05", 100, 100))
            .unwrap();
        store
            .save(&make_session("session_2026-06-06", 200, 200))
            .unwrap();
        store
            .save(&make_session("session_2026-06-07", 300, 300))
            .unwrap();

        let recent = store.list_recent(2).unwrap();
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0].id, "session_2026-06-07");
        assert_eq!(recent[1].id, "session_2026-06-06");
    }

    #[test]
    fn test_delete_session() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::open_dir(dir.path()).unwrap();
        store
            .save(&make_session("session_2026-06-08", 100, 100))
            .unwrap();
        assert!(store.load("session_2026-06-08").unwrap().is_some());
        store.delete("session_2026-06-08").unwrap();
        assert!(store.load("session_2026-06-08").unwrap().is_none());
    }

    #[test]
    fn test_load_nonexistent() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::open_dir(dir.path()).unwrap();
        assert!(store.load("session_nope").unwrap().is_none());
    }

    #[test]
    fn test_confidence_initial_default() {
        let s = make_session("s1", 1000, 1000);
        // confidence=0.0 → uses INITIAL_CONFIDENCE (0.7)
        let conf = s.compute_confidence(1000);
        assert!(
            (conf - 0.7).abs() < 0.01,
            "initial confidence should be 0.7, got {conf}"
        );
    }

    #[test]
    fn test_confidence_decays_over_weeks() {
        let s = make_session("s1", 1000, 1000);
        let one_week = 604800;
        // After 1 week: 0.7 - 0.05 = 0.65
        let conf = s.compute_confidence(1000 + one_week);
        assert!((conf - 0.65).abs() < 0.01, "after 1 week: {conf}");
        // After 4 weeks: 0.7 - 0.20 = 0.50
        let conf = s.compute_confidence(1000 + 4 * one_week);
        assert!((conf - 0.50).abs() < 0.01, "after 4 weeks: {conf}");
        // After 8 weeks: 0.7 - 0.40 = 0.30
        let conf = s.compute_confidence(1000 + 8 * one_week);
        assert!((conf - 0.30).abs() < 0.01, "after 8 weeks: {conf}");
    }

    #[test]
    fn test_confidence_archived_threshold() {
        let s = make_session("s1", 1000, 1000);
        let one_week = 604800;
        // After 7 weeks: 0.35 → not archived
        assert!(!s.is_archived(1000 + 7 * one_week));
        // After 9 weeks: 0.25 → archived
        assert!(s.is_archived(1000 + 9 * one_week));
    }

    #[test]
    fn test_confidence_clamps_to_zero() {
        let s = make_session("s1", 1000, 1000);
        let one_week = 604800;
        // After 100 weeks: should clamp to 0.0, not go negative
        let conf = s.compute_confidence(1000 + 100 * one_week);
        assert!(conf >= 0.0, "confidence should not go negative: {conf}");
        assert!(conf == 0.0, "confidence should be 0.0: {conf}");
    }

    #[test]
    fn test_confidence_explicit_value_used() {
        let mut s = make_session("s1", 1000, 1000);
        s.confidence = 1.0; // user-confirmed
        s.last_accessed = 1000;
        let one_week = 604800;
        // After 2 weeks: 1.0 - 0.10 = 0.90
        let conf = s.compute_confidence(1000 + 2 * one_week);
        assert!((conf - 0.90).abs() < 0.01, "explicit confidence: {conf}");
    }

    #[test]
    fn test_touch_updates_last_accessed() {
        let mut s = make_session("s1", 1000, 1000);
        assert_eq!(s.last_accessed, 0);
        s.touch(5000);
        assert_eq!(s.last_accessed, 5000);
        // Confidence now computed from last_accessed
        let conf = s.compute_confidence(5000);
        assert!((conf - 0.7).abs() < 0.01, "after touch: {conf}");
    }

    #[test]
    fn test_list_active_filters_archived() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::open_dir(dir.path()).unwrap();
        let one_week = 604800i64;
        let now = 100 * one_week;

        // Recent session — should be active
        let mut recent = make_session("session_recent", now - one_week, now - one_week);
        recent.last_accessed = now - one_week;
        store.save(&recent).unwrap();

        // Old session — should be archived (9+ weeks old, conf < 0.3)
        let mut old = make_session("session_old", now - 10 * one_week, now - 10 * one_week);
        old.last_accessed = now - 10 * one_week;
        store.save(&old).unwrap();

        let active = store.list_active(now).unwrap();
        assert_eq!(active.len(), 1, "should filter out archived session");
        assert_eq!(active[0].id, "session_recent");
    }

    #[test]
    fn a_session_key_is_the_first_eight_alphanumerics_lowercased() {
        assert_eq!(
            session_key("ABCD1234-5678-90ab").as_deref(),
            Some("abcd1234")
        );
        assert_eq!(session_key("--ab"), Some("ab".to_string()));
        assert_eq!(session_key("---"), None);
        assert_eq!(session_key(""), None);
    }

    #[test]
    fn the_argument_names_the_caller_before_the_environment_does() {
        let env = |v: &str| (v == "CLAUDE_CODE_SESSION_ID").then(|| "envkey99-x".to_string());
        assert_eq!(
            caller_key(Some("argkey11"), &env).as_deref(),
            Some("argkey11")
        );
        assert_eq!(caller_key(None, &env).as_deref(), Some("envkey99"));
        // An argument with no usable characters falls through to the environment.
        assert_eq!(caller_key(Some("--"), &env).as_deref(), Some("envkey99"));
        assert_eq!(caller_key(None, &|_| None), None);
    }

    #[test]
    fn a_record_id_round_trips_through_owner_of() {
        let id = record_id("session_2026-11-14", Some("abcd1234"));
        assert_eq!(id, "session_2026-11-14_abcd1234");
        assert_eq!(owner_of(&id), Owner::Session("abcd1234"));
        assert_eq!(record_id("session_2026-11-14", None), "session_2026-11-14");
        assert_eq!(owner_of("session_2026-11-14"), Owner::Legacy);
    }

    #[test]
    fn the_sweep_removes_orphans_and_older_duplicates_and_keeps_live_entries() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::open(dir.path()).unwrap();
        for id in ["live", "consolidated_1"] {
            store
                .save(&SessionData {
                    id: id.to_string(),
                    name: String::new(),
                    summary: "s".to_string(),
                    pending_tasks: String::new(),
                    decisions: String::new(),
                    files_touched: String::new(),
                    constraints: String::new(),
                    assumptions: String::new(),
                    blockers: String::new(),
                    created_at: 1,
                    updated_at: 1,
                    confidence: 0.9,
                    last_accessed: 1,
                })
                .unwrap();
        }
        let path = store.sessions_dir().join("embeddings.bin");
        let entries = vec![
            ("live".to_string(), vec![1.0, 0.0]),
            ("orphan".to_string(), vec![0.0, 1.0]),
            ("consolidated_1".to_string(), vec![1.0, 1.0]),
            ("consolidated_1".to_string(), vec![2.0, 2.0]),
        ];
        crate::embed::save_embeddings(&path, &entries).unwrap();

        let sweep = store.sweep_embeddings().unwrap();
        assert_eq!(
            sweep,
            EmbeddingSweep {
                no_record: 1,
                duplicates: 1
            }
        );
        assert!(sweep.report().unwrap().contains("removed 2 entries"));

        let left = crate::embed::load_embeddings(&path).unwrap();
        assert_eq!(
            left,
            vec![
                ("live".to_string(), vec![1.0, 0.0]),
                ("consolidated_1".to_string(), vec![2.0, 2.0]),
            ],
            "the newest entry of a duplicated id survives, order kept"
        );
        // A second pass has nothing to do and says nothing.
        let again = store.sweep_embeddings().unwrap();
        assert_eq!(again.removed(), 0);
        assert_eq!(again.report(), None);
        for id in ["live", "consolidated_1"] {
            assert!(store.load(id).unwrap().is_some(), "{id} is untouched");
        }
    }
}
