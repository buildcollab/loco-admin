//! Background-jobs console API over the Loco `pg_loco_queue` table.
//!
//! Every handler takes `auth::JWT`: these endpoints requeue and delete jobs.

use crate::queue;
use axum::extract::Query;
use loco_rs::prelude::*;
use serde::Deserialize;
use std::fmt::Write as _;

async fn list(
    _auth: auth::JWT,
    State(ctx): State<AppContext>,
    Query(filters): Query<queue::JobFilters>,
) -> Result<Response> {
    format::json(queue::list(&ctx.db, &filters).await?)
}

async fn stats(_auth: auth::JWT, State(ctx): State<AppContext>) -> Result<Response> {
    format::json(queue::stats(&ctx.db).await?)
}

async fn facets(_auth: auth::JWT, State(ctx): State<AppContext>) -> Result<Response> {
    format::json(queue::facets(&ctx.db).await?)
}

async fn get_one(
    _auth: auth::JWT,
    State(ctx): State<AppContext>,
    Path(id): Path<String>,
) -> Result<Response> {
    match queue::get(&ctx.db, &id).await? {
        Some(job) => format::json(job),
        None => not_found(),
    }
}

#[derive(Debug, Deserialize)]
struct ActionRequest {
    intent: String,
    #[serde(default)]
    ids: Vec<String>,
    #[serde(default)]
    status: Option<String>,
}

#[derive(serde::Serialize)]
struct ActionResponse {
    ok: bool,
    affected: u64,
    skipped: u64,
    message: String,
}

fn done(verb: &str, affected: u64, skipped: u64) -> ActionResponse {
    let mut message = format!("{verb} {affected} job(s).");
    if skipped > 0 {
        let _ = write!(
            message,
            " {skipped} skipped (running, already queued, not startable, or a job with the same unique key is queued)."
        );
    }
    ActionResponse {
        ok: true,
        affected,
        skipped,
        message,
    }
}

async fn action(
    _auth: auth::JWT,
    State(ctx): State<AppContext>,
    Json(req): Json<ActionRequest>,
) -> Result<Response> {
    let db = &ctx.db;
    let resp = match req.intent.as_str() {
        "requeue" => {
            let o = queue::requeue(db, &req.ids).await?;
            done("Requeued", o.affected, o.skipped)
        }
        "cancel" => {
            let o = queue::cancel(db, &req.ids).await?;
            done("Cancelled", o.affected, o.skipped)
        }
        "run-now" => {
            let o = queue::run_now(db, &req.ids).await?;
            done("Scheduled to run now", o.affected, o.skipped)
        }
        "delete" => done("Deleted", queue::delete(db, &req.ids).await?, 0),
        "requeue-all-failed" => {
            let o = queue::requeue_all_failed(db).await?;
            done("Requeued failed", o.affected, o.skipped)
        }
        "purge-status" => {
            let status = req.status.clone().unwrap_or_default();
            done("Purged", queue::delete_by_status(db, &status).await?, 0)
        }
        other => ActionResponse {
            ok: false,
            affected: 0,
            skipped: 0,
            message: format!("Unknown action: {other}"),
        },
    };

    format::json(resp)
}

pub fn routes() -> Routes {
    Routes::new()
        .prefix("/api/jobs")
        .add("/", get(list))
        .add("/stats", get(stats))
        .add("/facets", get(facets))
        .add("/actions", post(action))
        .add("/{id}", get(get_one))
}
