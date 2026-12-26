use super::super::{Access, commit, upload};
use super::{Permit, input, paths::FnosRef};
use crate::{
    http::error::{BUSY, Result, conflict, expired},
    state::App,
};
use sqlx::Row;
use tokio::time::{Duration, Instant, sleep};

pub(super) fn launch(app: App, p: Permit) {
    let finished = tokio_util::sync::CancellationToken::new();
    app.fnos.unsaved.lock().unwrap().remove(&p.task);
    app.fnos.running.lock().unwrap().insert(
        p.task.clone(),
        super::Running {
            waiting_since: None,
            cancel: p.cancel.clone(),
            finished: finished.clone(),
        },
    );
    // Cross-device resumes can leave all aggregate counts unchanged.
    crate::jobs::changed(&app, &p.owner);
    tokio::spawn(async move {
        let deadline = p.deadline;
        let stop = p.cancel.clone();
        let timer = tokio::spawn(async move {
            tokio::time::sleep_until(deadline).await;
            stop.cancel()
        });
        let outcome = run(&app, &p).await;
        let (state, reason) = match outcome {
            Ok(true) => ("partial", None),
            Ok(false) => ("done", None),
            Err(e) if e.0 == expired().0 => ("waiting", None),
            Err(e) => {
                tracing::warn!(task=%p.task, cause=e.1, status=e.0.as_u16(), "fnOS 导入中断");
                ("blocked", Some(e.1))
            }
        };
        let saved = persist(&app, &p, state, reason).await;
        timer.abort();
        let _gate = app.gate.lock().await;
        app.fnos.running.lock().unwrap().remove(&p.task);
        if let Err(err) = saved {
            app.fnos.unsaved.lock().unwrap().insert(
                p.task.clone(),
                if state == "waiting" || p.check().is_err() {
                    None
                } else {
                    Some(reason.unwrap_or(err.1))
                },
            );
            tracing::warn!(task=%p.task,cause=err.1,"无法保存 fnOS 导入进度");
        }
        crate::jobs::changed(&app, &p.owner);
        finished.cancel();
    });
}

fn retry_delay(elapsed: Duration) -> Duration {
    if elapsed >= Duration::from_secs(60) {
        Duration::from_secs(10)
    } else if elapsed >= Duration::from_secs(5) {
        Duration::from_secs(2)
    } else {
        Duration::from_millis(400)
    }
}

fn waiting(app: &App, p: &Permit, value: bool) {
    if let Some(r) = app.fnos.running.lock().unwrap().get_mut(&p.task) {
        if value == r.waiting_since.is_some() {
            return;
        }
        r.waiting_since = value.then(crate::state::now);
    }
    crate::jobs::changed(app, &p.owner);
}

// Probe for write access before dispatching another batch. A busy database
// must not cause repeated reads from the NAS or repeated image encodes.
pub(super) async fn wait_for_writer(app: &App, p: &Permit) -> Result<()> {
    let start = Instant::now();
    waiting(app, p, true);
    loop {
        p.wait(app, sleep(retry_delay(start.elapsed()))).await?;
        let _access = p.wait(app, app.backup.access.read()).await?;
        // Any statement in the probe may see SQLITE_BUSY. A failed probe
        // should leave the same wait timer running, with no media dispatch.
        let probe = async {
            let (_guard, mut tx) = app.import_write("fnos.probe").await?;
            let active = sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM fnos_tasks t JOIN users u ON t.owner=u.id
                 WHERE t.id=? AND t.owner=? AND t.state='running' AND t.expires=?
                   AND u.fnos_epoch=? AND (u.admin=1 OR u.fnos_import=1))",
            )
            .bind(&p.task)
            .bind(&p.owner)
            .bind(p.end)
            .bind(p.epoch)
            .fetch_one(&mut *tx)
            .await?;
            tx.rollback().await?;
            Ok(active)
        };
        let active = match p.wait(app, probe).await? {
            Err(BUSY) => continue,
            other => other?,
        };
        if !active {
            return Err(expired());
        }
        p.check()?;
        waiting(app, p, false);
        tracing::info!(task=%p.task,wait_ms=start.elapsed().as_millis() as u64,"fnOS writer available");
        return Ok(());
    }
}

async fn run(app: &App, p: &Permit) -> Result<bool> {
    loop {
        // A failed image cancels its siblings, never the parent authorization.
        let attempt = Permit {
            cancel: p.cancel.child_token(),
            ..p.clone()
        };
        let outcome = process_batches(app, &attempt).await;
        let retry = matches!(outcome, Err(BUSY));
        let resume = if retry {
            tracing::warn!(task=%p.task,"fnOS waiting for writer");
            wait_for_writer(app, p).await
        } else {
            Ok(())
        };
        let abandoned = std::mem::take(&mut *p.abandoned.lock().unwrap());
        // During a restore, leave the journal to startup recovery.
        if !abandoned.is_empty()
            && let Ok(_access) = app.backup.access.try_read()
            && !app.backup.paused()
            && !app.db.is_closed()
        {
            crate::objects::discard_abandoned(app, &abandoned).await;
        }
        resume?;
        if !retry {
            return outcome;
        }
        // Re-read open batches and their ready flags. A commit whose reply
        // was lost is already committed and therefore excluded by the query.
    }
}

// Only retry the conditional state update after the last batch. Never
// restart media processing just because recording the outcome was busy.
pub(super) async fn persist(
    app: &App,
    p: &Permit,
    state: &str,
    reason: Option<&str>,
) -> Result<()> {
    let start = Instant::now();
    loop {
        let saved = async {
            // A library switch can run between attempts. Never reopen the old
            // library, or wait for a write lock while holding a restore up.
            let _access = app.backup.access.try_read().map_err(|_| expired())?;
            if app.backup.paused() || app.db.is_closed() {
                return Err(expired());
            }
            // The final successful batch normally marks the task done in
            // its own commit. Do not start a second wait for a no-op update.
            if state == "done"
                && !sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS(SELECT 1 FROM fnos_tasks WHERE id=? AND state='running')",
                )
                .bind(&p.task)
                .fetch_one(&app.db)
                .await?
            {
                return Ok(());
            }
            let (_guard, mut tx) = app.import_write("fnos.state").await?;
            sqlx::query("UPDATE fnos_tasks SET state=?,error=? WHERE id=? AND state='running'")
                .bind(state)
                .bind(reason)
                .bind(&p.task)
                .execute(&mut *tx)
                .await?;
            super::Publication::State(&p.task, state)
                .confirm(app, tx.commit().await)
                .await
        }
        .await;
        if !matches!(saved, Err(BUSY)) || p.check().is_err() || app.backup.paused() {
            return saved;
        }
        waiting(app, p, true);
        if p.wait(app, sleep(retry_delay(start.elapsed())))
            .await
            .is_err()
        {
            return saved;
        }
    }
}

#[tracing::instrument(skip_all, fields(task = %p.task))]
async fn process_batches(app: &App, p: &Permit) -> Result<bool> {
    p.check()?;
    let _slot = p
        .wait(app, app.fnos.copying.acquire())
        .await?
        .map_err(|_| expired())?;
    let _access = p.wait(app, app.backup.access.read()).await?;
    let batches=sqlx::query_scalar::<_,String>("SELECT i.id FROM imports i JOIN assets a ON a.batch=i.id JOIN fnos_items f ON f.asset=a.id WHERE i.fnos_task=? AND i.owner=? AND i.state='open' AND f.reason IS NULL GROUP BY i.id ORDER BY min(f.ordinal)").bind(&p.task).bind(&p.owner).fetch_all(&app.db).await?;
    for batch in batches {
        p.check()?;
        let rows = sqlx::query(
            "SELECT f.*,a.kind,i.processing,a.original_size IS NOT NULL ready,
             EXISTS(SELECT 1 FROM variants v WHERE v.asset=a.id AND v.purpose='source') copied
             FROM fnos_items f JOIN assets a ON a.id=f.asset JOIN imports i ON i.id=a.batch
             WHERE f.task=? AND a.batch=? AND f.reason IS NULL ORDER BY f.ordinal",
        )
        .bind(&p.task)
        .bind(&batch)
        .fetch_all(&app.db)
        .await?;
        let mut used = std::collections::HashSet::new();
        let mut success = false;
        // Drain every in-flight writer before returning a batch-level error.
        // Commit order is always manifest order, independent of codec latency.
        use futures_util::{StreamExt, stream::FuturesUnordered};
        let images = rows.iter().all(|r| r.get::<&str, _>("kind") == "image");
        let _measuring = rows
            .iter()
            .any(|r| r.get::<&str, _>("kind") == "image")
            .then(|| app.resources.rates.started(&p.owner));
        let mut pending = rows.iter().peekable();
        let mut running = FuturesUnordered::new();
        let mut failure = None;
        loop {
            let width = if images {
                app.resources.capacity_now()
            } else {
                1
            };
            while failure.is_none() && running.len() < width {
                let Some(row) = pending.next() else { break };
                if let Err(e) = p.check() {
                    failure = Some(e);
                } else if app.backup.paused() {
                    failure = Some(conflict("恢复期间暂停上传"));
                } else {
                    running.push(process(app, p, &batch, row));
                }
            }
            if running.is_empty() {
                break;
            }
            let result = tokio::select! {
                result=running.next()=>result,
                _=tokio::time::sleep(std::time::Duration::from_millis(500)),if images && failure.is_none() && pending.peek().is_some()=>continue,
            };
            match result {
                Some(Ok(Some(root))) => {
                    used.insert(root);
                    success = true;
                }
                Some(Err(e)) if failure.is_none() => {
                    // Stop sibling resource waits without dropping in-flight writers.
                    // Retain the original batch error for the retry screen.
                    failure = Some(e);
                    p.cancel.cancel();
                }
                _ => (),
            }
        }
        if let Some(e) = failure {
            return Err(e);
        }
        if success {
            p.check_roots(used.iter().map(String::as_str)).await?;
            let _ = commit::finish(app, Access::Remote(p), &batch, None)
                .await
                .map_err(|e| {
                    tracing::warn!(task=%p.task,batch,cause=e.1,"fnOS commit failed");
                    if e == crate::http::error::missing() {
                        conflict("目标作品集不可用，请取消未提交的导入并重新选择")
                    } else {
                        e
                    }
                })?;
        }
    }
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM fnos_items WHERE task=? AND reason IS NOT NULL)",
    )
    .bind(&p.task)
    .fetch_one(&app.db)
    .await?)
}

async fn process(
    app: &App,
    p: &Permit,
    batch: &str,
    r: &sqlx::sqlite::SqliteRow,
) -> Result<Option<String>> {
    let source = FnosRef {
        root: r.get("root"),
        path: r.get("path"),
    };
    let root = source.root.clone();
    let a: &str = r.get("asset");
    let ready = r.get::<bool, _>("ready");
    let stamp: String = r.get("stamp");
    p.check()?;
    super::check_space(app, 0)?;
    let result = if ready && r.get::<bool, _>("copied") {
        // Pre-upgrade images and ordinary video/PDF uploads already have a source.
        Ok(())
    } else if r.get::<&str, _>("kind") == "image" {
        let settings = super::super::settings::Processing::decode(r.get("processing"))?;
        super::image::process(
            app,
            p,
            a,
            source,
            stamp,
            settings.image.unwrap_or_default(),
            ready,
        )
        .await
    } else if ready {
        // A copied non-image without its source cannot be committed.
        return Err(conflict("媒体读写或完整性检查失败"));
    } else {
        let _active = super::Active::new(app, a, &p.owner);
        upload::receive(
            app,
            Access::Remote(p),
            batch,
            a,
            input::stream(app, p, source, stamp),
        )
        .await
        .map(|_| ())
    };
    p.check()?;
    match result {
        Ok(()) => Ok(Some(root)),
        Err(e) if matches!(e.0.as_u16(), 400 | 413 | 415 | 422) => {
            let reason = if e.1 == "输出验证失败，已保留原件" {
                "输出验证失败"
            } else {
                e.1
            };
            let (_guard, mut tx) = app.import_write("fnos.failure").await?;
            p.check()?;
            sqlx::query("UPDATE fnos_items SET reason=? WHERE task=? AND asset=? AND submitted=0")
                .bind(reason)
                .bind(&p.task)
                .bind(a)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            Ok(None)
        }
        Err(e) => {
            tracing::warn!(task=%p.task,batch,ordinal=r.get::<i64,_>("ordinal"),cause=e.1,"fnOS input failed");
            Err(e)
        }
    }
}
