//! The local spend ledger (SQLite).
//!
//! Every billable submit gets a row BEFORE the request leaves the process, keyed by an
//! idempotency key. A retry or a restart finds the row and never submits twice: a job
//! already sent is polled or reconciled, never resent. The ledger also enforces the
//! per-day cap and keeps the upload cache (one upload per file and project).

use std::path::Path;
use std::sync::Mutex;

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{Error, Result};

/// Job states.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// Recorded, nothing sent yet.
    Planned,
    /// The billed request is about to leave / left; no reply recorded yet.
    Submitting,
    /// Flow accepted it (a workflow id is known); rendering.
    Running,
    /// Finished and (if asked) downloaded.
    Done,
    /// Flow failed the generation after accepting it.
    Failed,
    /// Flow refused it before accepting; not billed.
    Refused,
    /// The outcome is unknown after the send; must be reconciled, never resent.
    Indeterminate,
}

impl State {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            State::Planned => "planned",
            State::Submitting => "submitting",
            State::Running => "running",
            State::Done => "done",
            State::Failed => "failed",
            State::Refused => "refused",
            State::Indeterminate => "indeterminate",
        }
    }
    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "planned" => State::Planned,
            "submitting" => State::Submitting,
            "running" => State::Running,
            "done" => State::Done,
            "failed" => State::Failed,
            "refused" => State::Refused,
            "indeterminate" => State::Indeterminate,
            other => return Err(Error::Ledger(format!("unknown state {other}"))),
        })
    }
    /// States in which credits may have been spent.
    #[must_use]
    pub fn may_have_spent(self) -> bool {
        matches!(
            self,
            State::Submitting | State::Running | State::Done | State::Failed | State::Indeterminate
        )
    }
    /// States that must never be submitted again.
    #[must_use]
    pub fn is_sent(self) -> bool {
        self.may_have_spent()
    }
}

/// One job row.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    pub idempotency_key: String,
    pub kind: String,
    pub state: State,
    pub project_id: Option<String>,
    pub model_key: Option<String>,
    /// The request as JSON (no tokens, no cookies).
    pub request: serde_json::Value,
    pub quoted_credits: Option<u32>,
    pub charged_credits: Option<i64>,
    pub balance_before: Option<i64>,
    pub balance_after: Option<i64>,
    pub workflow_id: Option<String>,
    pub media_id: Option<String>,
    pub output_path: Option<String>,
    pub error_kind: Option<String>,
    pub error_detail: Option<String>,
    pub attempts: i64,
    /// Which `begin` call owns a planned row: only that caller may mark it submitting.
    #[serde(default)]
    pub claim: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub submitted_at: Option<String>,
}

/// A job about to be recorded.
#[derive(Debug, Clone, Copy)]
pub struct NewJob<'a> {
    pub key: &'a str,
    pub kind: &'a str,
    pub project_id: Option<&'a str>,
    pub model_key: Option<&'a str>,
    /// The request as JSON (no tokens, no cookies).
    pub request: &'a serde_json::Value,
    pub quote: Option<u32>,
}

/// What `begin` decided.
#[derive(Debug, Clone)]
pub enum Begin {
    /// A new (or retryable) job: submit it.
    Submit(Job),
    /// The same request was already sent: do not submit; poll/reconcile this job.
    AlreadySent(Job),
    /// The same request already finished.
    AlreadyDone(Job),
}

/// The ledger.
pub struct Ledger {
    conn: Mutex<Connection>,
}

impl std::fmt::Debug for Ledger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Ledger")
    }
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS jobs (
    id TEXT PRIMARY KEY,
    idempotency_key TEXT NOT NULL UNIQUE,
    kind TEXT NOT NULL,
    state TEXT NOT NULL,
    project_id TEXT,
    model_key TEXT,
    request_json TEXT NOT NULL,
    quoted_credits INTEGER,
    charged_credits INTEGER,
    balance_before INTEGER,
    balance_after INTEGER,
    workflow_id TEXT,
    media_id TEXT,
    output_path TEXT,
    error_kind TEXT,
    error_detail TEXT,
    attempts INTEGER NOT NULL DEFAULT 0,
    day TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    submitted_at TEXT
);
CREATE INDEX IF NOT EXISTS jobs_day ON jobs(day);
CREATE INDEX IF NOT EXISTS jobs_state ON jobs(state);
CREATE TABLE IF NOT EXISTS events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    job_id TEXT NOT NULL,
    at TEXT NOT NULL,
    kind TEXT NOT NULL,
    detail TEXT
);
CREATE TABLE IF NOT EXISTS uploads (
    sha256 TEXT NOT NULL,
    project_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    media_id TEXT NOT NULL,
    workflow_id TEXT,
    file_name TEXT,
    created_at TEXT NOT NULL,
    PRIMARY KEY (sha256, project_id)
);
CREATE TABLE IF NOT EXISTS settings (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
";

/// Now as RFC 3339 UTC.
#[must_use]
pub fn now_rfc3339() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

fn parse_rfc3339(s: &str) -> Option<time::OffsetDateTime> {
    time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).ok()
}

/// Seconds from `a` to `b` (both RFC 3339); a large number when either does not parse.
fn seconds_between(a: &str, b: &str) -> i64 {
    match (parse_rfc3339(a), parse_rfc3339(b)) {
        (Some(a), Some(b)) => (b - a).whole_seconds(),
        _ => i64::MAX,
    }
}

fn rfc3339_seconds_ago(s: i64) -> String {
    (time::OffsetDateTime::now_utc() - time::Duration::seconds(s))
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

/// Today's local date (the day a cap counts against).
#[must_use]
pub fn today() -> String {
    let now = time::OffsetDateTime::now_local().unwrap_or_else(|_| time::OffsetDateTime::now_utc());
    now.format(&time::macros::format_description!("[year]-[month]-[day]"))
        .unwrap_or_default()
}

/// A stable idempotency key for a request (SHA-256 of its canonical JSON).
#[must_use]
pub fn idempotency_key(kind: &str, request: &serde_json::Value) -> String {
    let canon = serde_json::to_string(&(kind, request)).unwrap_or_default();
    let digest = Sha256::digest(canon.as_bytes());
    hex(digest.iter().take(16))
}

/// SHA-256 of a file's bytes, hex.
#[must_use]
pub fn file_sha256(bytes: &[u8]) -> String {
    hex(Sha256::digest(bytes).iter())
}

/// Hash a file without buffering the entire video.
///
/// # Errors
/// Returns the file open or read error.
pub(crate) fn path_sha256(path: &Path) -> std::io::Result<String> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut buf = vec![0; 64 * 1024];
    let mut hash = Sha256::new();
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            return Ok(hex(hash.finalize().iter()));
        }
        hash.update(&buf[..n]);
    }
}

fn hex<'a>(bytes: impl Iterator<Item = &'a u8>) -> String {
    use std::fmt::Write;
    bytes.fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// A planned row older than this, never marked submitting, belongs to a caller that died:
/// nothing was sent for it, so a new caller may take it over.
pub const STALE_PLANNED_S: i64 = 3600;

fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(SCHEMA)?;
    let has_claim: bool = conn
        .prepare("SELECT 1 FROM pragma_table_info('jobs') WHERE name = 'claim'")?
        .exists([])?;
    if !has_claim {
        conn.execute_batch("ALTER TABLE jobs ADD COLUMN claim TEXT")?;
    }
    Ok(())
}

fn row_to_job(r: &rusqlite::Row<'_>) -> rusqlite::Result<Job> {
    let state: String = r.get("state")?;
    let req: String = r.get("request_json")?;
    Ok(Job {
        id: r.get("id")?,
        idempotency_key: r.get("idempotency_key")?,
        kind: r.get("kind")?,
        state: State::parse(&state).unwrap_or(State::Indeterminate),
        project_id: r.get("project_id")?,
        model_key: r.get("model_key")?,
        request: serde_json::from_str(&req).unwrap_or(serde_json::Value::Null),
        quoted_credits: r
            .get::<_, Option<i64>>("quoted_credits")?
            .and_then(|v| u32::try_from(v).ok()),
        charged_credits: r.get("charged_credits")?,
        balance_before: r.get("balance_before")?,
        balance_after: r.get("balance_after")?,
        workflow_id: r.get("workflow_id")?,
        media_id: r.get("media_id")?,
        output_path: r.get("output_path")?,
        error_kind: r.get("error_kind")?,
        error_detail: r.get("error_detail")?,
        attempts: r.get("attempts")?,
        claim: r.get("claim")?,
        created_at: r.get("created_at")?,
        updated_at: r.get("updated_at")?,
        submitted_at: r.get("submitted_at")?,
    })
}

impl Ledger {
    /// Open (and migrate) the ledger at `path`.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let conn = Connection::open(path)?;
        // Wait for other processes' locks from the first statement on (WAL switch included).
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        migrate(&conn)?;
        Ok(Ledger {
            conn: Mutex::new(conn),
        })
    }

    /// Make every job write fail (tests of error paths with a broken ledger).
    #[cfg(test)]
    pub(crate) fn break_jobs_for_test(&self) {
        self.lock().execute_batch("DROP TABLE jobs").unwrap();
    }

    /// An in-memory ledger (tests).
    pub fn in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        migrate(&conn)?;
        Ok(Ledger {
            conn: Mutex::new(conn),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Credits possibly spent today: charged where measured, else quoted.
    pub fn spent_today(&self) -> Result<i64> {
        let conn = self.lock();
        let day = today();
        let v: i64 = conn.query_row(
            "SELECT COALESCE(SUM(COALESCE(charged_credits, quoted_credits, 0)), 0) FROM jobs \
             WHERE day = ?1 AND state IN ('submitting','running','done','failed','indeterminate')",
            params![day],
            |r| r.get(0),
        )?;
        Ok(v)
    }

    /// Record (or find) a job before it is sent. Enforces the caps.
    ///
    /// One `BEGIN IMMEDIATE` transaction (a write lock across processes) decides:
    /// * same key, done: `AlreadyDone`;
    /// * same key, already sent (or failed, or unknown): `AlreadySent`, never submit again;
    /// * same key, planned by another live caller: `Busy`;
    /// * same key, refused (or planned by a caller that died): retry on the same row;
    /// * otherwise a new row.
    ///
    /// The day cap counts what may have been spent plus rows other callers are about to
    /// send (fresh planned rows), so two callers cannot both pass it with one slot left.
    /// A `Submit` carries a fresh `claim`; only that claim can mark the row submitting.
    pub fn begin(&self, new: &NewJob<'_>, per_call_cap: u32, per_day_cap: u32) -> Result<Begin> {
        let NewJob {
            key,
            kind,
            project_id,
            model_key,
            request,
            quote,
        } = *new;
        let q = quote.unwrap_or(0);
        let req = serde_json::to_string(request)?;
        let now = now_rfc3339();
        let day = today();
        let claim = uuid::Uuid::new_v4().to_string();
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let existing = tx
            .query_row(
                "SELECT * FROM jobs WHERE idempotency_key = ?1",
                params![key],
                row_to_job,
            )
            .optional()?;
        if let Some(job) = &existing {
            match job.state {
                State::Done => return Ok(Begin::AlreadyDone(job.clone())),
                s if s.is_sent() => return Ok(Begin::AlreadySent(job.clone())),
                State::Planned if seconds_between(&job.updated_at, &now) < STALE_PLANNED_S => {
                    return Err(Error::Busy(format!(
                        "job {} with this idempotency key is being prepared by another call",
                        job.id
                    )));
                }
                _ => {}
            }
        }
        if q > per_call_cap {
            return Err(Error::SpendCap(format!(
                "this call is quoted at {q} credits; the per-call cap is {per_call_cap}"
            )));
        }
        let committed: i64 = tx.query_row(
            "SELECT COALESCE(SUM(COALESCE(charged_credits, quoted_credits, 0)), 0) FROM jobs \
             WHERE day = ?1 AND idempotency_key != ?2 AND (\
               state IN ('submitting','running','done','failed','indeterminate') \
               OR (state = 'planned' AND julianday(updated_at) >= julianday(?3)))",
            params![day, key, rfc3339_seconds_ago(STALE_PLANNED_S)],
            |r| r.get(0),
        )?;
        if committed + i64::from(q) > i64::from(per_day_cap) {
            return Err(Error::SpendCap(format!(
                "today {committed} credits are spent or about to be; {q} more would pass the daily cap of {per_day_cap}"
            )));
        }
        let id = if let Some(job) = existing {
            // Only a refused row, or a planned row its caller abandoned, is taken over.
            let n = tx.execute(
                "UPDATE jobs SET state='planned', quoted_credits=?2, error_kind=NULL, error_detail=NULL, \
                 day=?3, updated_at=?4, claim=?5, kind=?7, project_id=?8, model_key=?9, request_json=?10 \
                 WHERE id=?1 AND state IN ('refused','planned') AND updated_at=?6",
                params![
                    job.id,
                    quote,
                    day,
                    now,
                    claim,
                    job.updated_at,
                    kind,
                    project_id,
                    model_key,
                    req
                ],
            )?;
            if n != 1 {
                return Err(Error::Busy(format!(
                    "job {} changed under this call",
                    job.id
                )));
            }
            job.id
        } else {
            let id = uuid::Uuid::new_v4().to_string();
            tx.execute(
                "INSERT INTO jobs (id, idempotency_key, kind, state, project_id, model_key, request_json, \
                 quoted_credits, day, created_at, updated_at, claim) \
                 VALUES (?1,?2,?3,'planned',?4,?5,?6,?7,?8,?9,?9,?10)",
                params![id, key, kind, project_id, model_key, req, quote, day, now, claim],
            )?;
            id
        };
        tx.execute(
            "INSERT INTO events (job_id, at, kind, detail) VALUES (?1, ?2, 'planned', NULL)",
            params![id, now],
        )?;
        let job = tx.query_row("SELECT * FROM jobs WHERE id = ?1", params![id], row_to_job)?;
        tx.commit()?;
        Ok(Begin::Submit(job))
    }

    /// Mark a job as being sent: call right before the billed request; durable on return.
    /// Only the caller holding the row's `claim`, on a planned row, gets through; anyone
    /// else gets an error and must not send.
    pub fn mark_submitting(&self, job: &Job, balance_before: Option<i64>) -> Result<()> {
        let now = now_rfc3339();
        let n = self.lock().execute(
            "UPDATE jobs SET state='submitting', attempts=attempts+1, balance_before=COALESCE(?2, balance_before), \
             submitted_at=?3, updated_at=?3 WHERE id=?1 AND state='planned' AND claim = ?4",
            params![job.id, balance_before, now, job.claim],
        )?;
        if n != 1 {
            return Err(Error::Busy(format!(
                "job {} is no longer this call's to send (another call took it or sent it)",
                job.id
            )));
        }
        self.event(&job.id, "submitting", None)
    }

    /// Flow accepted the job.
    pub fn mark_running(&self, id: &str, workflow_id: &str, media_id: &str) -> Result<()> {
        self.lock().execute(
            "UPDATE jobs SET state='running', workflow_id=?2, media_id=?3, updated_at=?4 WHERE id=?1",
            params![id, workflow_id, media_id, now_rfc3339()],
        )?;
        self.event(id, "running", Some(workflow_id))
    }

    /// Set a final or problem state with an error.
    pub fn mark(&self, id: &str, state: State, error: Option<&Error>) -> Result<()> {
        let (kind, detail) = match error {
            Some(e) => (
                Some(e.kind().to_string()),
                Some(crate::redact::redact(&e.to_string())),
            ),
            None => (None, None),
        };
        self.lock().execute(
            "UPDATE jobs SET state=?2, error_kind=?3, error_detail=?4, updated_at=?5 WHERE id=?1",
            params![id, state.as_str(), kind, detail, now_rfc3339()],
        )?;
        self.event(id, state.as_str(), None)
    }

    /// [`Ledger::mark`] only while the row still carries `job`'s claim (another call may have
    /// taken an abandoned row over); a no-op otherwise.
    pub fn mark_claimed(&self, job: &Job, state: State, error: Option<&Error>) -> Result<()> {
        let (kind, detail) = match error {
            Some(e) => (
                Some(e.kind().to_string()),
                Some(crate::redact::redact(&e.to_string())),
            ),
            None => (None, None),
        };
        let n = self.lock().execute(
            "UPDATE jobs SET state=?2, error_kind=?3, error_detail=?4, updated_at=?5 WHERE id=?1 AND claim = ?6",
            params![job.id, state.as_str(), kind, detail, now_rfc3339(), job.claim],
        )?;
        if n == 1 {
            self.event(&job.id, state.as_str(), None)?;
        }
        Ok(())
    }

    /// Re-open a job quoted at 0 credits whose outcome was failed or unknown (a free export
    /// Flow lost) so it can be sent again with a fresh claim. Refused for anything quoted
    /// above 0 and for planned, submitting, running or done rows.
    pub fn reopen_free(&self, job: &Job) -> Result<Job> {
        let claim = uuid::Uuid::new_v4().to_string();
        let n = self.lock().execute(
            "UPDATE jobs SET state='planned', claim=?2, updated_at=?3 WHERE id=?1 \
             AND COALESCE(quoted_credits, 0) = 0 AND state IN ('indeterminate', 'failed')",
            params![job.id, claim, now_rfc3339()],
        )?;
        if n != 1 {
            return Err(Error::Indeterminate {
                detail: format!("job {} cannot be sent again (not free, or in use)", job.id),
            });
        }
        self.event(&job.id, "reopened", None)?;
        self.get(&job.id)?
            .ok_or_else(|| Error::Ledger("job vanished".into()))
    }

    /// Record the finished result.
    pub fn mark_done(
        &self,
        id: &str,
        output_path: Option<&str>,
        balance_after: Option<i64>,
    ) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE jobs SET state='done', output_path=COALESCE(?2, output_path), balance_after=?3, \
             charged_credits = CASE WHEN ?3 IS NOT NULL AND balance_before IS NOT NULL AND balance_before >= ?3 \
                               THEN balance_before - ?3 ELSE charged_credits END, \
             error_kind=NULL, error_detail=NULL, updated_at=?4 WHERE id=?1",
            params![id, output_path, balance_after, now_rfc3339()],
        )?;
        drop(conn);
        self.event(id, "done", output_path)
    }

    /// Attach an output path (a later download).
    pub fn set_output(&self, id: &str, path: &str) -> Result<()> {
        self.lock().execute(
            "UPDATE jobs SET output_path=?2, updated_at=?3 WHERE id=?1",
            params![id, path, now_rfc3339()],
        )?;
        Ok(())
    }

    /// Append an event.
    pub fn event(&self, job_id: &str, kind: &str, detail: Option<&str>) -> Result<()> {
        self.lock().execute(
            "INSERT INTO events (job_id, at, kind, detail) VALUES (?1, ?2, ?3, ?4)",
            params![
                job_id,
                now_rfc3339(),
                kind,
                detail.map(crate::redact::redact)
            ],
        )?;
        Ok(())
    }

    pub fn get(&self, id: &str) -> Result<Option<Job>> {
        Ok(self
            .lock()
            .query_row("SELECT * FROM jobs WHERE id = ?1", params![id], row_to_job)
            .optional()?)
    }

    pub fn by_key(&self, key: &str) -> Result<Option<Job>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT * FROM jobs WHERE idempotency_key = ?1",
                params![key],
                row_to_job,
            )
            .optional()?)
    }

    /// The newest jobs, optionally only in `states`.
    pub fn list(&self, limit: u32, states: &[State]) -> Result<Vec<Job>> {
        let conn = self.lock();
        let mut stmt = conn.prepare("SELECT * FROM jobs ORDER BY created_at DESC LIMIT ?1")?;
        let rows = stmt.query_map(
            params![limit.max(1) * if states.is_empty() { 1 } else { 20 }],
            row_to_job,
        )?;
        let mut out = Vec::new();
        for r in rows {
            let j = r?;
            if states.is_empty() || states.contains(&j.state) {
                out.push(j);
            }
            if out.len() >= limit as usize {
                break;
            }
        }
        Ok(out)
    }

    /// Jobs that were sent but not finished (to resume after a restart).
    pub fn pending(&self) -> Result<Vec<Job>> {
        self.list(1000, &[State::Submitting, State::Running])
    }

    /// Events of one job.
    pub fn events(&self, job_id: &str) -> Result<Vec<(String, String, Option<String>)>> {
        let conn = self.lock();
        let mut stmt =
            conn.prepare("SELECT at, kind, detail FROM events WHERE job_id = ?1 ORDER BY id")?;
        let rows = stmt.query_map(params![job_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// A cached upload of the same bytes into the same project.
    pub fn upload_lookup(
        &self,
        sha: &str,
        project_id: &str,
    ) -> Result<Option<(String, Option<String>)>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT media_id, workflow_id FROM uploads WHERE sha256 = ?1 AND project_id = ?2",
                params![sha, project_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    /// The file name a cached upload was made under.
    pub fn upload_name(&self, sha: &str, project_id: &str) -> Result<Option<String>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT file_name FROM uploads WHERE sha256 = ?1 AND project_id = ?2",
                params![sha, project_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten())
    }

    /// Remember an upload.
    pub fn upload_store(
        &self,
        sha: &str,
        project_id: &str,
        kind: &str,
        media_id: &str,
        workflow_id: Option<&str>,
        name: &str,
    ) -> Result<()> {
        self.lock().execute(
            "INSERT OR REPLACE INTO uploads (sha256, project_id, kind, media_id, workflow_id, file_name, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![sha, project_id, kind, media_id, workflow_id, name, now_rfc3339()],
        )?;
        Ok(())
    }

    /// Forget a cached upload (Flow no longer has it).
    pub fn upload_forget(&self, sha: &str, project_id: &str) -> Result<()> {
        self.lock().execute(
            "DELETE FROM uploads WHERE sha256 = ?1 AND project_id = ?2",
            params![sha, project_id],
        )?;
        Ok(())
    }

    /// A persisted setting.
    pub fn setting(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                params![key],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Persist a setting.
    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        self.lock().execute(
            "INSERT OR REPLACE INTO settings (key, value, updated_at) VALUES (?1, ?2, ?3)",
            params![key, value, now_rfc3339()],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn begin(l: &Ledger, key: &str, quote: u32) -> Result<Begin> {
        let req = json!({"p": key});
        l.begin(
            &NewJob {
                key,
                kind: "edit",
                project_id: Some("P"),
                model_key: Some("k"),
                request: &req,
                quote: Some(quote),
            },
            50,
            100,
        )
    }

    #[test]
    fn same_key_is_never_sent_twice() {
        let l = Ledger::in_memory().unwrap();
        let Begin::Submit(job) = begin(&l, "a", 8).unwrap() else {
            panic!()
        };
        l.mark_submitting(&job, Some(100)).unwrap();
        // A crash here: the retry finds the job already sent.
        match begin(&l, "a", 8).unwrap() {
            Begin::AlreadySent(j) => assert_eq!(j.id, job.id),
            other => panic!("{other:?}"),
        }
        l.mark_running(&job.id, "W", "M").unwrap();
        l.mark_done(&job.id, Some("/tmp/x.mp4"), Some(92)).unwrap();
        match begin(&l, "a", 8).unwrap() {
            Begin::AlreadyDone(j) => {
                assert_eq!(j.charged_credits, Some(8));
                assert_eq!(j.output_path.as_deref(), Some("/tmp/x.mp4"));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn refused_jobs_may_be_retried_on_the_same_row() {
        let l = Ledger::in_memory().unwrap();
        let Begin::Submit(job) = begin(&l, "b", 8).unwrap() else {
            panic!()
        };
        l.mark_submitting(&job, None).unwrap();
        l.mark(
            &job.id,
            State::Refused,
            Some(&Error::Captcha {
                detail: "x".into(),
                charged: crate::error::Charged::No,
            }),
        )
        .unwrap();
        let Begin::Submit(again) = begin(&l, "b", 8).unwrap() else {
            panic!()
        };
        assert_eq!(again.id, job.id);
        assert_eq!(again.state, State::Planned);
    }

    #[test]
    fn caps_are_enforced() {
        let l = Ledger::in_memory().unwrap();
        assert!(matches!(begin(&l, "big", 51), Err(Error::SpendCap(_))));
        for i in 0..2 {
            let Begin::Submit(j) = begin(&l, &format!("k{i}"), 45).unwrap() else {
                panic!()
            };
            l.mark_submitting(&j, None).unwrap();
        }
        assert_eq!(l.spent_today().unwrap(), 90);
        assert!(matches!(begin(&l, "k3", 20), Err(Error::SpendCap(_))));
        // Planned-only rows do not count.
        let Begin::Submit(_) = begin(&l, "k4", 10).unwrap() else {
            panic!()
        };
        assert_eq!(l.spent_today().unwrap(), 90);
    }

    #[test]
    fn pending_and_uploads() {
        let l = Ledger::in_memory().unwrap();
        let Begin::Submit(j) = begin(&l, "p", 1).unwrap() else {
            panic!()
        };
        l.mark_submitting(&j, None).unwrap();
        assert_eq!(l.pending().unwrap().len(), 1);
        l.upload_store("sha", "P", "image", "M1", None, "a.png")
            .unwrap();
        assert_eq!(
            l.upload_lookup("sha", "P").unwrap(),
            Some(("M1".into(), None))
        );
        assert_eq!(l.upload_lookup("sha", "Q").unwrap(), None);
        assert_eq!(l.upload_name("sha", "P").unwrap().as_deref(), Some("a.png"));
        assert_eq!(l.upload_name("sha", "Q").unwrap(), None);
        assert_ne!(
            l.events(&j.id).unwrap(),
            [] as [(
                std::string::String,
                std::string::String,
                std::option::Option<std::string::String>
            ); 0]
        );
    }

    #[test]
    fn keys_are_stable() {
        let a = idempotency_key("edit", &json!({"a": 1, "b": [1, 2]}));
        let b = idempotency_key("edit", &json!({"a": 1, "b": [1, 2]}));
        let c = idempotency_key("t2v", &json!({"a": 1, "b": [1, 2]}));
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(a.len(), 32);
    }

    /// Two ledgers on one file stand for two processes.
    fn shared() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.sqlite3");
        Ledger::open(&path).unwrap();
        (dir, path)
    }

    fn begin_on(path: &Path, key: &str, quote: u32, day_cap: u32) -> Result<Begin> {
        let l = Ledger::open(path)?;
        let req = json!({"k": key});
        l.begin(
            &NewJob {
                key,
                kind: "edit",
                project_id: Some("P"),
                model_key: Some("k"),
                request: &req,
                quote: Some(quote),
            },
            100,
            day_cap,
        )
    }

    /// Run `f` on `n` threads at once; return how many sends got through.
    fn race(n: usize, f: impl Fn(usize) -> bool + Send + Sync + 'static) -> usize {
        let f = std::sync::Arc::new(f);
        let gate = std::sync::Arc::new(std::sync::Barrier::new(n));
        let handles: Vec<_> = (0..n)
            .map(|i| {
                let (f, gate) = (std::sync::Arc::clone(&f), std::sync::Arc::clone(&gate));
                std::thread::spawn(move || {
                    gate.wait();
                    f(i)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| usize::from(h.join().unwrap()))
            .sum()
    }

    #[test]
    fn two_callers_with_one_key_never_both_send() {
        for _ in 0..20 {
            let (_dir, path) = shared();
            let p = path.clone();
            let sent = race(4, move |_| {
                let Ok(Begin::Submit(job)) = begin_on(&p, "same", 6, 600) else {
                    return false;
                };
                Ledger::open(&p)
                    .unwrap()
                    .mark_submitting(&job, None)
                    .is_ok()
            });
            assert_eq!(sent, 1);
        }
    }

    #[test]
    fn callers_straddling_the_day_cap_never_both_send() {
        for _ in 0..20 {
            let (_dir, path) = shared();
            let p = path.clone();
            // 60 + 60 > 100: only one of two different requests may go out.
            let sent = race(2, move |i| {
                let Ok(Begin::Submit(job)) = begin_on(&p, &format!("k{i}"), 60, 100) else {
                    return false;
                };
                Ledger::open(&p)
                    .unwrap()
                    .mark_submitting(&job, None)
                    .is_ok()
            });
            assert_eq!(sent, 1);
        }
    }

    #[test]
    fn only_the_claim_holder_marks_submitting() {
        let l = Ledger::in_memory().unwrap();
        let Begin::Submit(job) = begin(&l, "c", 5).unwrap() else {
            panic!()
        };
        // A second caller sees a fresh planned row: busy, nothing to send.
        assert!(matches!(begin(&l, "c", 5), Err(Error::Busy(_))));
        let mut other = job.clone();
        other.claim = Some("someone else".into());
        assert!(matches!(
            l.mark_submitting(&other, None),
            Err(Error::Busy(_))
        ));
        l.mark_submitting(&job, None).unwrap();
        // Twice is refused too: the row is no longer planned.
        assert!(matches!(l.mark_submitting(&job, None), Err(Error::Busy(_))));
    }

    #[test]
    fn an_abandoned_planned_row_is_taken_over() {
        let l = Ledger::in_memory().unwrap();
        let Begin::Submit(job) = begin(&l, "d", 5).unwrap() else {
            panic!()
        };
        l.lock()
            .execute(
                "UPDATE jobs SET updated_at = '2000-01-01T00:00:00Z' WHERE id = ?1",
                params![job.id],
            )
            .unwrap();
        let Begin::Submit(again) = begin(&l, "d", 5).unwrap() else {
            panic!()
        };
        assert_eq!(again.id, job.id);
        assert_ne!(again.claim, job.claim);
        // The old caller lost its claim and cannot send.
        assert!(l.mark_submitting(&job, None).is_err());
        l.mark_submitting(&again, None).unwrap();
    }

    #[test]
    fn only_failed_or_unknown_free_jobs_reopen() {
        let l = Ledger::in_memory().unwrap();
        let Begin::Submit(job) = begin(&l, "free", 0).unwrap() else {
            panic!()
        };
        // Planned, submitting, running, done: never re-opened.
        assert!(l.reopen_free(&job).is_err());
        l.mark_submitting(&job, None).unwrap();
        assert!(l.reopen_free(&job).is_err());
        l.mark_running(&job.id, "W", "M").unwrap();
        assert!(l.reopen_free(&job).is_err());
        for st in [State::Failed, State::Indeterminate] {
            l.mark(&job.id, st, None).unwrap();
            let again = l.reopen_free(&job).unwrap();
            assert_eq!(again.state, State::Planned);
            assert_ne!(again.claim, job.claim);
            l.mark_submitting(&again, None).unwrap();
        }
        l.mark_done(&job.id, None, None).unwrap();
        assert!(l.reopen_free(&job).is_err());
        // A billed job never re-opens.
        let Begin::Submit(paid) = begin(&l, "paid", 5).unwrap() else {
            panic!()
        };
        l.mark_submitting(&paid, None).unwrap();
        l.mark(&paid.id, State::Indeterminate, None).unwrap();
        assert!(l.reopen_free(&paid).is_err());
    }

    #[test]
    fn a_released_planned_row_is_free_again_at_once() {
        let l = Ledger::in_memory().unwrap();
        let Begin::Submit(job) = begin(&l, "r", 45).unwrap() else {
            panic!()
        };
        // Held: the same key is busy and the cap is reserved (45 + 45 + 45 > 100).
        assert!(matches!(begin(&l, "r", 45), Err(Error::Busy(_))));
        assert!(matches!(begin(&l, "o1", 45), Ok(Begin::Submit(_))));
        assert!(matches!(begin(&l, "o2", 45), Err(Error::SpendCap(_))));
        // Nothing was sent: releasing it frees the key and the cap at once.
        l.mark_claimed(&job, State::Refused, None).unwrap();
        assert!(matches!(begin(&l, "o2", 45), Ok(Begin::Submit(_))));
        assert!(matches!(begin(&l, "r", 5), Ok(Begin::Submit(_))));
    }

    #[test]
    fn a_taken_over_row_describes_the_new_request() {
        let l = Ledger::in_memory().unwrap();
        let Begin::Submit(job) = begin(&l, "t", 5).unwrap() else {
            panic!()
        };
        l.mark_claimed(&job, State::Refused, None).unwrap();
        let req = json!({"prompt": "second try"});
        let Begin::Submit(again) = l
            .begin(
                &NewJob {
                    key: "t",
                    kind: "t2v",
                    project_id: Some("Q"),
                    model_key: Some("k2"),
                    request: &req,
                    quote: Some(4),
                },
                50,
                100,
            )
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(again.id, job.id);
        assert_eq!(again.kind, "t2v");
        assert_eq!(again.project_id.as_deref(), Some("Q"));
        assert_eq!(again.model_key.as_deref(), Some("k2"));
        assert_eq!(again.request, req);
        assert_eq!(again.quoted_credits, Some(4));
    }

    #[test]
    fn a_free_export_stuck_submitting_can_be_recovered() {
        let l = Ledger::in_memory().unwrap();
        let Begin::Submit(job) = begin(&l, "stuck", 0).unwrap() else {
            panic!()
        };
        l.mark_submitting(&job, None).unwrap();
        // Submitting cannot be re-opened directly...
        assert!(l.reopen_free(&job).is_err());
        // ...upscale records it as unknown first, then sends it again for free.
        l.mark(&job.id, State::Indeterminate, None).unwrap();
        let again = l.reopen_free(&job).unwrap();
        l.mark_submitting(&again, None).unwrap();
    }
}
