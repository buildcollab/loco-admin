//! Data access for the Loco Postgres background-job queue (`pg_loco_queue`).
//!
//! The admin app connects to the *same* database a managed Loco app uses and
//! reads/writes its queue table directly. The table is created by loco-rs
//! (`src/bgworker/pg.rs`, `initialize_database`) and is not a model in this
//! app, so everything here is raw SQL run through the shared `sea_orm`
//! connection.
//!
//! Schema this module expects (loco 1.3+, the fork this app is pinned to):
//!
//! * `id VARCHAR PRIMARY KEY`, `name`, `task_data JSONB`, `status`, `run_at`,
//!   `interval`, `created_at`, `updated_at`, `tags JSONB`, `priority INT`;
//! * `attempts INT`: failed attempts so far. A job with retries left goes back
//!   to `queued` with a future `run_at` instead of `failed`, so
//!   `queued AND attempts > 0` is a retry waiting for its backoff;
//! * `unique_key VARCHAR`: a partial unique index on `(name, unique_key)
//!   WHERE status = 'queued' AND unique_key IS NOT NULL` allows one queued job
//!   per key. Moving a job to `queued` while a twin is queued violates it, so
//!   every transition into `queued` below skips jobs that have a queued twin,
//!   exactly like the queue itself (`requeue_unless_twin`) does;
//! * heartbeats: a running job refreshes `updated_at` while it runs, and the
//!   reaper requeues a `processing` job whose `updated_at` is older than its
//!   age. A `processing` job with a fresh heartbeat is alive and is never
//!   requeued from here (see [`stale_after_secs`]).
//!
//! There is no `max_attempts` column: the retry budget (`max_retries`) belongs
//! to the worker in the app's process, so it is not visible from the table.

use loco_rs::prelude::*;
use sea_orm::{ConnectionTrait, DbBackend, FromQueryResult, Statement, Value};
use serde::{Deserialize, Serialize};

/// Name of the Loco Postgres queue table. Overridable via `QUEUE_TABLE` for
/// apps that customised it; validated to a safe identifier.
pub fn table() -> String {
    let raw = std::env::var("QUEUE_TABLE").unwrap_or_else(|_| "pg_loco_queue".to_string());
    if raw.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') && !raw.is_empty() {
        raw
    } else {
        "pg_loco_queue".to_string()
    }
}

/// How long a `processing` job may go without a heartbeat before the console
/// treats it as stranded and lets an operator requeue it. Mirror the managed
/// app's `workers.queue.reaper.age_minutes` (loco's docs use 10); override
/// with `QUEUE_STALE_AFTER_SECS`.
pub fn stale_after_secs() -> i64 {
    std::env::var("QUEUE_STALE_AFTER_SECS")
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|v| *v >= 0)
        .unwrap_or(600)
}

pub const STATUSES: [&str; 5] = ["queued", "processing", "completed", "failed", "cancelled"];

fn is_status(s: &str) -> bool {
    STATUSES.contains(&s)
}

/// One row of `pg_loco_queue`, shaped for the API.
#[derive(Debug, Serialize)]
pub struct Job {
    pub id: String,
    pub name: String,
    pub task_data: serde_json::Value,
    pub status: String,
    pub run_at: DateTimeUtc,
    pub interval: Option<i64>,
    pub created_at: DateTimeUtc,
    pub updated_at: DateTimeUtc,
    pub tags: Vec<String>,
    pub priority: i32,
    /// Failed attempts so far (retries that were used up).
    pub attempts: i32,
    pub unique_key: Option<String>,
}

/// Intermediate row matching the SQL column types before normalisation.
#[derive(FromQueryResult)]
struct JobRaw {
    id: String,
    name: String,
    task_data: serde_json::Value,
    status: String,
    run_at: DateTimeUtc,
    interval: Option<i64>,
    created_at: DateTimeUtc,
    updated_at: DateTimeUtc,
    tags: Option<serde_json::Value>,
    priority: i32,
    attempts: i32,
    unique_key: Option<String>,
}

fn to_tags(value: Option<serde_json::Value>) -> Vec<String> {
    match value {
        Some(serde_json::Value::Array(items)) => items
            .into_iter()
            .map(|v| match v {
                serde_json::Value::String(s) => s,
                other => other.to_string(),
            })
            .collect(),
        _ => Vec::new(),
    }
}

impl From<JobRaw> for Job {
    fn from(r: JobRaw) -> Self {
        Self {
            id: r.id,
            name: r.name,
            task_data: r.task_data,
            status: r.status,
            run_at: r.run_at,
            interval: r.interval,
            created_at: r.created_at,
            updated_at: r.updated_at,
            tags: to_tags(r.tags),
            priority: r.priority,
            attempts: r.attempts,
            unique_key: r.unique_key,
        }
    }
}

const SELECT_COLS: &str = "id, name, task_data, status, run_at, interval, created_at, updated_at, \
     tags, priority, attempts, unique_key";

/// Filters accepted by the jobs list endpoint.
#[derive(Debug, Default, Deserialize)]
pub struct JobFilters {
    pub status: Option<String>,
    pub name: Option<String>,
    pub tag: Option<String>,
    pub q: Option<String>,
    pub page: Option<u64>,
    pub page_size: Option<u64>,
    pub sort: Option<String>,
    pub dir: Option<String>,
}

fn sort_column(sort: &Option<String>) -> &'static str {
    match sort.as_deref() {
        Some("run_at") => "run_at",
        Some("updated_at") => "updated_at",
        Some("name") => "name",
        Some("status") => "status",
        _ => "created_at",
    }
}

/// Build the shared `WHERE` clause and its bound values from the filters.
fn build_where(f: &JobFilters) -> (String, Vec<Value>) {
    let mut clauses: Vec<String> = Vec::new();
    let mut values: Vec<Value> = Vec::new();

    if let Some(status) = f.status.as_ref().filter(|s| is_status(s)) {
        values.push(status.clone().into());
        clauses.push(format!("status = ${}", values.len()));
    }
    if let Some(name) = f.name.as_ref().filter(|s| !s.is_empty()) {
        values.push(name.clone().into());
        clauses.push(format!("name = ${}", values.len()));
    }
    if let Some(tag) = f.tag.as_ref().filter(|s| !s.is_empty()) {
        values.push(serde_json::json!([tag]).into());
        clauses.push(format!("tags @> ${}", values.len()));
    }
    if let Some(q) = f.q.as_ref().map(|s| s.trim()).filter(|s| !s.is_empty()) {
        values.push(format!("%{q}%").into());
        let idx = values.len();
        clauses.push(format!("(id ILIKE ${idx} OR name ILIKE ${idx})"));
    }

    if clauses.is_empty() {
        (String::new(), values)
    } else {
        (format!("WHERE {}", clauses.join(" AND ")), values)
    }
}

#[derive(Debug, Serialize)]
pub struct JobPage {
    pub rows: Vec<Job>,
    pub total: i64,
    pub page: u64,
    pub page_size: u64,
    pub page_count: u64,
}

pub async fn list(db: &impl ConnectionTrait, f: &JobFilters) -> Result<JobPage> {
    let page = f.page.unwrap_or(1).max(1);
    let page_size = f.page_size.unwrap_or(25).clamp(10, 100);
    let offset = (page - 1) * page_size;
    let col = sort_column(&f.sort);
    let dir = if f.dir.as_deref() == Some("asc") {
        "ASC"
    } else {
        "DESC"
    };
    let tbl = table();

    let (where_sql, mut values) = build_where(f);

    // Total (uses the same filter bindings).
    let count_sql = format!("SELECT count(*)::bigint AS total FROM {tbl} {where_sql}");
    let total: i64 = db
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            &count_sql,
            values.clone(),
        ))
        .await?
        .and_then(|r| r.try_get::<i64>("", "total").ok())
        .unwrap_or(0);

    // Page of rows. LIMIT/OFFSET are appended as trailing params.
    values.push(i64::try_from(page_size).unwrap_or(i64::MAX).into());
    let limit_idx = values.len();
    values.push(i64::try_from(offset).unwrap_or(i64::MAX).into());
    let offset_idx = values.len();
    let rows_sql = format!(
        "SELECT {SELECT_COLS} FROM {tbl} {where_sql} \
         ORDER BY {col} {dir} NULLS LAST, id ASC LIMIT ${limit_idx} OFFSET ${offset_idx}"
    );
    let rows = JobRaw::find_by_statement(Statement::from_sql_and_values(
        DbBackend::Postgres,
        &rows_sql,
        values,
    ))
    .all(db)
    .await?
    .into_iter()
    .map(Job::from)
    .collect();

    let page_count = u64::try_from(total).unwrap_or(0).max(1).div_ceil(page_size);
    Ok(JobPage {
        rows,
        total,
        page,
        page_size,
        page_count: page_count.max(1),
    })
}

pub async fn get(db: &impl ConnectionTrait, id: &str) -> Result<Option<Job>> {
    let tbl = table();
    let sql = format!("SELECT {SELECT_COLS} FROM {tbl} WHERE id = $1 LIMIT 1");
    let row = JobRaw::find_by_statement(Statement::from_sql_and_values(
        DbBackend::Postgres,
        &sql,
        [id.into()],
    ))
    .one(db)
    .await?;
    Ok(row.map(Job::from))
}

#[derive(Debug, Serialize)]
pub struct Stats {
    pub total: i64,
    pub by_status: std::collections::BTreeMap<String, i64>,
    pub due_now: i64,
    pub recurring: i64,
    /// Queued jobs that already failed once and wait for a retry backoff.
    pub retrying: i64,
    /// `processing` jobs without a heartbeat for [`stale_after_secs`].
    pub stale: i64,
}

async fn count(db: &impl ConnectionTrait, sql: String, values: Vec<Value>) -> Result<i64> {
    Ok(db
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            &sql,
            values,
        ))
        .await?
        .and_then(|r| r.try_get::<i64>("", "n").ok())
        .unwrap_or(0))
}

pub async fn stats(db: &impl ConnectionTrait) -> Result<Stats> {
    let tbl = table();
    let mut by_status: std::collections::BTreeMap<String, i64> =
        STATUSES.iter().map(|s| ((*s).to_string(), 0)).collect();

    let rows = db
        .query_all_raw(Statement::from_string(
            DbBackend::Postgres,
            format!("SELECT status, count(*)::bigint AS n FROM {tbl} GROUP BY status"),
        ))
        .await?;
    let mut total = 0i64;
    for r in rows {
        let status: String = r.try_get("", "status").unwrap_or_default();
        let n: i64 = r.try_get("", "n").unwrap_or(0);
        total += n;
        by_status.insert(status, n);
    }

    let due_now: i64 = db
        .query_one_raw(Statement::from_string(
            DbBackend::Postgres,
            format!("SELECT count(*)::bigint AS n FROM {tbl} WHERE status = 'queued' AND run_at <= NOW()"),
        ))
        .await?
        .and_then(|r| r.try_get::<i64>("", "n").ok())
        .unwrap_or(0);

    let recurring: i64 = db
        .query_one_raw(Statement::from_string(
            DbBackend::Postgres,
            format!("SELECT count(*)::bigint AS n FROM {tbl} WHERE interval IS NOT NULL"),
        ))
        .await?
        .and_then(|r| r.try_get::<i64>("", "n").ok())
        .unwrap_or(0);

    let retrying = count(
        db,
        format!("SELECT count(*)::bigint AS n FROM {tbl} WHERE status = 'queued' AND attempts > 0"),
        vec![],
    )
    .await?;
    let stale = count(
        db,
        format!(
            "SELECT count(*)::bigint AS n FROM {tbl} WHERE status = 'processing' \
             AND updated_at <= NOW() - make_interval(secs => $1)"
        ),
        vec![stale_after_secs().into()],
    )
    .await?;

    Ok(Stats {
        total,
        by_status,
        due_now,
        recurring,
        retrying,
        stale,
    })
}

#[derive(Debug, Serialize)]
pub struct Facets {
    pub names: Vec<String>,
    pub tags: Vec<String>,
}

pub async fn facets(db: &impl ConnectionTrait) -> Result<Facets> {
    let tbl = table();
    let names = db
        .query_all_raw(Statement::from_string(
            DbBackend::Postgres,
            format!("SELECT DISTINCT name FROM {tbl} ORDER BY name LIMIT 500"),
        ))
        .await?
        .into_iter()
        .filter_map(|r| r.try_get::<String>("", "name").ok())
        .collect();
    let tags = db
        .query_all_raw(Statement::from_string(
            DbBackend::Postgres,
            format!(
                "SELECT DISTINCT jsonb_array_elements_text(tags) AS tag FROM {tbl} \
                 WHERE tags IS NOT NULL AND jsonb_typeof(tags) = 'array' ORDER BY tag LIMIT 500"
            ),
        ))
        .await?
        .into_iter()
        .filter_map(|r| r.try_get::<String>("", "tag").ok())
        .collect();
    Ok(Facets { names, tags })
}

/// Recent rows whose tags overlap any of the given tags (scheduler correlation).
pub async fn recent_by_tags(
    db: &impl ConnectionTrait,
    tags: &[String],
    limit: u64,
) -> Result<Vec<Job>> {
    if tags.is_empty() {
        return Ok(Vec::new());
    }
    let tbl = table();
    let sql = format!(
        "SELECT {SELECT_COLS} FROM {tbl} WHERE tags ?| $1 ORDER BY created_at DESC LIMIT {limit}"
    );
    // Postgres `?|` needs a text[]; pass the tag list as an array value.
    let arr = Value::Array(
        sea_orm::sea_query::ArrayType::String,
        Some(Box::new(
            tags.iter().map(|t| Value::from(t.clone())).collect(),
        )),
    );
    let rows = JobRaw::find_by_statement(Statement::from_sql_and_values(
        DbBackend::Postgres,
        &sql,
        [arr],
    ))
    .all(db)
    .await?
    .into_iter()
    .map(Job::from)
    .collect();
    Ok(rows)
}

/* ------------------------------------------------------------- mutations */

async fn exec(db: &impl ConnectionTrait, sql: String, values: Vec<Value>) -> Result<u64> {
    let res = db
        .execute_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            &sql,
            values,
        ))
        .await?;
    Ok(res.rows_affected())
}

/// What a bulk action did: how many jobs changed and how many of the
/// requested ones were left alone.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Outcome {
    pub affected: u64,
    pub skipped: u64,
}

fn distinct(ids: &[String]) -> Vec<String> {
    let mut v: Vec<String> = ids.to_vec();
    v.sort();
    v.dedup();
    v
}

/// SQL predicate (on the table's own columns) for a job an operator may move
/// back to `queued`: anything finished, or a `processing` job that stopped
/// heart-beating. `$1` of the statement must be the stale threshold in
/// seconds when this is used.
fn movable(stale_param: usize) -> String {
    format!(
        "(status IN ('failed','cancelled','completed') OR \
         (status = 'processing' AND updated_at <= NOW() - make_interval(secs => ${stale_param})))"
    )
}

/// The queue's unique-key guard: no *other* job with this row's name and key
/// is queued.
fn no_queued_twin(tbl: &str) -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM {tbl} AS twin WHERE twin.name = {tbl}.name \
         AND twin.unique_key = {tbl}.unique_key AND twin.status = 'queued' \
         AND twin.id <> {tbl}.id)"
    )
}

/// Move the given jobs to `queued` with `run_at = NOW()`.
///
/// Jobs without a unique key move in one statement. Jobs with one move one at
/// a time and only when no twin is queued, so of several failed twins only the
/// first is requeued; a twin that is queued concurrently makes the unique
/// index reject the update, which counts as skipped, not as an error.
/// `queued` jobs are only touched when `include_queued` (run now: pull the
/// `run_at` of a queued or retry-waiting job forward). Fresh `processing`
/// jobs are never touched.
async fn move_to_queued(
    db: &impl ConnectionTrait,
    ids: &[String],
    include_queued: bool,
) -> Result<Outcome> {
    let ids = distinct(ids);
    if ids.is_empty() {
        return Ok(Outcome::default());
    }
    let tbl = table();
    let stale = stale_after_secs();
    let mut affected = 0u64;

    // Queued jobs only get an earlier `run_at`; their status does not change,
    // so a unique key cannot collide.
    if include_queued {
        affected += exec(
            db,
            format!(
                "UPDATE {tbl} SET run_at = NOW(), updated_at = NOW() \
                 WHERE id = ANY($1) AND status = 'queued'"
            ),
            vec![ids_value(&ids)],
        )
        .await?;
    }

    let eligible = movable(2);
    affected += exec(
        db,
        format!(
            "UPDATE {tbl} SET status = 'queued', run_at = NOW(), updated_at = NOW() \
             WHERE id = ANY($1) AND unique_key IS NULL AND {eligible}"
        ),
        vec![ids_value(&ids), stale.into()],
    )
    .await?;

    let unique: Vec<String> = db
        .query_all_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            format!(
                "SELECT id FROM {tbl} WHERE id = ANY($1) AND unique_key IS NOT NULL \
                 AND {eligible} ORDER BY id"
            ),
            vec![ids_value(&ids), stale.into()],
        ))
        .await?
        .into_iter()
        .filter_map(|r| r.try_get::<String>("", "id").ok())
        .collect();
    let guard = no_queued_twin(&tbl);
    for id in unique {
        let res = db
            .execute_raw(Statement::from_sql_and_values(
                DbBackend::Postgres,
                format!(
                    "UPDATE {tbl} SET status = 'queued', run_at = NOW(), updated_at = NOW() \
                     WHERE id = $1 AND unique_key IS NOT NULL AND {eligible_one} AND {guard}",
                    eligible_one = movable(2)
                ),
                vec![id.into(), stale.into()],
            ))
            .await;
        match res {
            Ok(r) => affected += r.rows_affected(),
            // A twin was queued between the check and the update.
            Err(err)
                if matches!(
                    err.sql_err(),
                    Some(sea_orm::SqlErr::UniqueConstraintViolation(_))
                ) => {}
            Err(err) => return Err(err.into()),
        }
    }

    let requested = ids.len() as u64;
    Ok(Outcome {
        affected,
        skipped: requested.saturating_sub(affected),
    })
}

/// Requeue finished (failed, cancelled, completed) or stranded jobs. Queued
/// and running jobs are left alone.
pub async fn requeue(db: &impl ConnectionTrait, ids: &[String]) -> Result<Outcome> {
    move_to_queued(db, ids, false).await
}

/// Run as soon as a worker is free: pull `run_at` of a queued job forward, or
/// requeue a finished/stranded one.
pub async fn run_now(db: &impl ConnectionTrait, ids: &[String]) -> Result<Outcome> {
    move_to_queued(db, ids, true).await
}

/// Cancel jobs that have not started. A `processing` job cannot be cancelled
/// from the table: its worker finishes the attempt and overwrites the status.
pub async fn cancel(db: &impl ConnectionTrait, ids: &[String]) -> Result<Outcome> {
    let ids = distinct(ids);
    if ids.is_empty() {
        return Ok(Outcome::default());
    }
    let tbl = table();
    let affected = exec(
        db,
        format!(
            "UPDATE {tbl} SET status = 'cancelled', updated_at = NOW() \
             WHERE id = ANY($1) AND status = 'queued'"
        ),
        vec![ids_value(&ids)],
    )
    .await?;
    Ok(Outcome {
        affected,
        skipped: (ids.len() as u64).saturating_sub(affected),
    })
}

/// Retry every failed job (the queue's `retry_failed(None)`): a failed job
/// whose unique key already has a queued twin stays failed.
pub async fn requeue_all_failed(db: &impl ConnectionTrait) -> Result<Outcome> {
    let tbl = table();
    let ids: Vec<String> = db
        .query_all_raw(Statement::from_string(
            DbBackend::Postgres,
            format!("SELECT id FROM {tbl} WHERE status = 'failed'"),
        ))
        .await?
        .into_iter()
        .filter_map(|r| r.try_get::<String>("", "id").ok())
        .collect();
    move_to_queued(db, &ids, false).await
}

pub async fn delete(db: &impl ConnectionTrait, ids: &[String]) -> Result<u64> {
    if ids.is_empty() {
        return Ok(0);
    }
    let tbl = table();
    exec(
        db,
        format!("DELETE FROM {tbl} WHERE id = ANY($1)"),
        vec![ids_value(ids)],
    )
    .await
}

pub async fn delete_by_status(db: &impl ConnectionTrait, status: &str) -> Result<u64> {
    if !is_status(status) {
        return Ok(0);
    }
    let tbl = table();
    exec(
        db,
        format!("DELETE FROM {tbl} WHERE status = $1"),
        vec![status.into()],
    )
    .await
}

fn ids_value(ids: &[String]) -> Value {
    Value::Array(
        sea_orm::sea_query::ArrayType::String,
        Some(Box::new(
            ids.iter().map(|s| Value::from(s.clone())).collect(),
        )),
    )
}
