//! Admission for competing interactive and import writes. Lock order is
//! turn -> existing commit gate -> SQLite. Never take a turn inside the gate.
use super::{App, Tx};
use crate::http::error::{BUSY, Result, WRITE_TIMEOUT};
use sqlx::{
    SqlitePool,
    sqlite::{SqliteConnectOptions, SqlitePoolOptions},
};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{MutexGuard, Notify},
    time::{Instant, sleep, timeout_at},
};

const MAX_BURST: usize = 4;
const INTERACTIVE_LIMIT: Duration = Duration::from_secs(10);

#[derive(Default)]
struct Line {
    active: bool,
    cooling: bool,
    burst: usize,
    interactive: VecDeque<Arc<Notify>>,
    imports: VecDeque<Arc<Notify>>,
}

impl Line {
    fn next(&self) -> Option<&Arc<Notify>> {
        if self.cooling || (self.burst >= MAX_BURST && !self.imports.is_empty()) {
            self.imports.front()
        } else {
            self.interactive.front().or_else(|| self.imports.front())
        }
    }
}

// Dropping a timed-out waiter must also pass its notification on. There is
// no spawned job that could execute a write after its caller left the queue.
struct Turn<'a> {
    line: &'a Mutex<Line>,
    wake: Arc<Notify>,
    active: bool,
    interactive: bool,
}

impl<'a> Turn<'a> {
    async fn acquire(line: &'a Mutex<Line>, interactive: bool) -> Self {
        let mut turn = Self {
            line,
            interactive,
            active: false,
            wake: Arc::new(Notify::new()),
        };
        {
            let mut q = line.lock().unwrap();
            if interactive {
                q.interactive.push_back(turn.wake.clone());
            } else {
                q.imports.push_back(turn.wake.clone());
            }
        }
        turn.wait().await;
        turn
    }

    async fn wait(&mut self) {
        loop {
            {
                let mut q = self.line.lock().unwrap();
                if !q.active && q.next().is_some_and(|v| Arc::ptr_eq(v, &self.wake)) {
                    q.active = true;
                    if self.interactive {
                        q.interactive.pop_front();
                        q.burst = if q.imports.is_empty() { 0 } else { q.burst + 1 };
                    } else {
                        q.imports.pop_front();
                        q.burst = 0;
                    }
                    self.active = true;
                    return;
                }
            }
            self.wake.notified().await;
        }
    }

    // Keep the first interactive request at the head across SQLite probes.
    // Imports can still probe and release their media slots during this delay.
    async fn retry(&mut self) {
        {
            let mut q = self.line.lock().unwrap();
            self.active = false;
            q.active = false;
            q.interactive.push_front(self.wake.clone());
            q.cooling = true;
            if let Some(next) = q.next() {
                next.notify_one();
            }
        }
        sleep(Duration::from_millis(40)).await;
        self.line.lock().unwrap().cooling = false;
        self.wait().await;
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let mut q = self.line.lock().unwrap();
        if self.active {
            q.active = false;
        } else if self.interactive {
            if q.interactive
                .front()
                .is_some_and(|v| Arc::ptr_eq(v, &self.wake))
            {
                q.cooling = false;
            }
            q.interactive.retain(|v| !Arc::ptr_eq(v, &self.wake));
        } else {
            q.imports.retain(|v| !Arc::ptr_eq(v, &self.wake));
        }
        if !q.active
            && let Some(next) = q.next()
        {
            next.notify_one();
        }
    }
}

pub(crate) struct Writes {
    line: Mutex<Line>,
    db: SqlitePool,
}

impl Writes {
    pub(crate) fn new(config: SqliteConnectOptions) -> Self {
        // Keep short lock probes isolated from ordinary SQL and pooled readers.
        // One connection suffices because every user here owns the turn.
        let db = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_lazy_with(
                config
                    .create_if_missing(false)
                    .busy_timeout(Duration::from_millis(100)),
            );
        Self {
            line: Mutex::default(),
            db,
        }
    }
    pub(crate) async fn close(&self) {
        self.db.close().await;
    }
}

pub(crate) struct WriteGuard<'a> {
    _gate: MutexGuard<'a, ()>,
    _turn: Turn<'a>,
    phase: &'static str,
    acquired: Instant,
}

impl Drop for WriteGuard<'_> {
    fn drop(&mut self) {
        let held_ms = self.acquired.elapsed().as_millis() as u64;
        if held_ms >= 500 {
            tracing::warn!(phase = self.phase, held_ms, "slow database write");
        }
    }
}

impl App {
    async fn scheduled(
        &self,
        phase: &'static str,
        interactive: bool,
    ) -> Result<(WriteGuard<'_>, Tx<'static>)> {
        let start = Instant::now();
        let mut turn = Turn::acquire(&self.writes.line, interactive).await;
        let mut sqlite = Duration::ZERO;
        loop {
            let gate = self.gate.lock().await;
            let probe = Instant::now();
            let begin = self
                .writes
                .db
                .begin_with("BEGIN IMMEDIATE")
                .await
                .map_err(crate::http::error::Error::from);
            sqlite += probe.elapsed();
            let wait_ms = start.elapsed().as_millis() as u64;
            match begin {
                Err(BUSY) if interactive => {
                    drop(gate);
                    turn.retry().await;
                }
                result => {
                    if wait_ms >= 500 || result.is_err() {
                        tracing::warn!(
                            phase,
                            queued_ms = wait_ms.saturating_sub(sqlite.as_millis() as u64),
                            sqlite_ms = sqlite.as_millis() as u64,
                            wait_ms,
                            "write admission"
                        );
                    }
                    return Ok((
                        WriteGuard {
                            _gate: gate,
                            _turn: turn,
                            phase,
                            acquired: Instant::now(),
                        },
                        result?,
                    ));
                }
            }
        }
    }

    pub(crate) async fn manual_write(
        &self,
        phase: &'static str,
    ) -> Result<(WriteGuard<'_>, Tx<'static>)> {
        let deadline = Instant::now() + INTERACTIVE_LIMIT;
        // Only time out acquisition. An unacknowledged BEGIN is rolled back
        // by SQLx. No business SQL, COMMIT or disk cleanup is ever replayed.
        match timeout_at(deadline, self.scheduled(phase, true)).await {
            Ok(result) if Instant::now() < deadline => result,
            _ => {
                tracing::warn!(phase, "write deadline expired before execution");
                Err(WRITE_TIMEOUT)
            }
        }
    }

    pub(crate) async fn import_write(
        &self,
        phase: &'static str,
    ) -> Result<(WriteGuard<'_>, Tx<'static>)> {
        self.scheduled(phase, false).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{backup::Control, bootstrap::open_library};
    use futures_util::FutureExt;

    #[tokio::test]
    async fn priority_fifo_cancellation_and_bounded_burst() {
        let line = Mutex::default();
        let running = Turn::acquire(&line, false).await;
        let enqueue = |interactive| {
            let mut f = Box::pin(Turn::acquire(&line, interactive));
            assert!(f.as_mut().now_or_never().is_none());
            f
        };
        let mut background = enqueue(false);
        let cancelled = enqueue(true);
        let foreground: Vec<_> = (0..MAX_BURST).map(|_| enqueue(true)).collect();
        let mut last = enqueue(true);
        drop(running);
        drop(cancelled);
        for request in foreground {
            assert!(background.as_mut().now_or_never().is_none());
            assert!(last.as_mut().now_or_never().is_none());
            drop(request.now_or_never().unwrap());
        }
        assert!(last.as_mut().now_or_never().is_none());
        drop(background.now_or_never().unwrap());
        drop(last.now_or_never().unwrap());
        assert!(line.lock().unwrap().next().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn busy_retry_preserves_fifo_and_timeout_wakes_the_next_request() {
        let line = Mutex::default();
        let mut first = Turn::acquire(&line, true).await;
        let mut second = Box::pin(Turn::acquire(&line, true));
        assert!(second.as_mut().now_or_never().is_none());
        let mut retry = Box::pin(first.retry());
        assert!(retry.as_mut().now_or_never().is_none());
        assert!(second.as_mut().now_or_never().is_none());
        drop(Turn::acquire(&line, false).now_or_never().unwrap());
        retry.await;
        assert!(second.as_mut().now_or_never().is_none());
        assert!(first.retry().now_or_never().is_none());
        drop(first);
        drop(second.now_or_never().unwrap());
    }

    async fn library(dir: &tempfile::TempDir) -> App {
        let root = dir.path();
        let control = Control::init(root.into(), root.join("objects"), Default::default())
            .await
            .unwrap();
        open_library(control, false).await.unwrap()
    }

    // Real sqlite worker and wall clock. Use different libraries so both
    // sides of the 10s boundary can be tested concurrently.
    #[tokio::test]
    async fn queue_and_sqlite_share_one_deadline_only_before_business_sql() {
        async fn scenario(release: u64) {
            let dir = tempfile::tempdir().unwrap();
            let app = library(&dir).await;
            sqlx::query("CREATE TABLE log (id INTEGER)")
                .execute(&app.db)
                .await
                .unwrap();
            let gate = app.gate.lock().await;
            let lock = app.transaction().await.unwrap();
            let start = Instant::now();
            let block = async {
                sleep(Duration::from_secs(6)).await;
                drop(gate);
                sleep(Duration::from_secs(release - 6)).await;
                lock.rollback().await.unwrap();
            };
            let save = async {
                match app.manual_write("test").await {
                    Ok((_guard, mut tx)) => {
                        assert_eq!(release, 9);
                        sqlx::query("INSERT INTO log VALUES(1)")
                            .execute(&mut *tx)
                            .await
                            .unwrap();
                        sleep(Duration::from_secs(2)).await;
                        tx.commit().await.unwrap();
                    }
                    Err(err) => {
                        assert_eq!(release, 11);
                        assert_eq!(err, WRITE_TIMEOUT);
                        assert!((10..11).contains(&start.elapsed().as_secs()));
                    }
                }
            };
            tokio::join!(block, save);
            let (_guard, mut tx) = app.import_write("test").await.unwrap();
            let n: i64 = sqlx::query_scalar("SELECT count(*) FROM log")
                .fetch_one(&mut *tx)
                .await
                .unwrap();
            assert_eq!(n, i64::from(release == 9));
            tx.rollback().await.unwrap();
        }
        tokio::join!(scenario(9), scenario(11));
    }

    #[tokio::test]
    async fn busy_imports_release_the_gate_and_never_replay_user_statements() {
        let dir = tempfile::tempdir().unwrap();
        let app = library(&dir).await;
        let lock = app.transaction().await.unwrap();
        for phase in ["fnos.stage", "fnos.ready", "fnos.commit", "fnos.state"] {
            assert!(matches!(app.import_write(phase).await, Err(BUSY)));
            assert!(app.gate.try_lock().is_ok());
            assert!(!app.writes.line.lock().unwrap().active);
        }
        lock.rollback().await.unwrap();
        let (_guard, tx) = app.import_write("test").await.unwrap();
        tx.rollback().await.unwrap();
    }
}
