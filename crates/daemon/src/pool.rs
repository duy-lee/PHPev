//! php-cgi worker pools, one per PHP version (decided 2026-10-23).
//!
//! php-cgi on Windows serves one request at a time and never forks, so the
//! router leases a whole worker per request. A pool starts with `POOL_MIN`
//! workers, grows to the configured maximum (`php_workers`) while every worker
//! is busy, shrinks back after `SHRINK_AFTER` idle, and stops entirely after
//! `POOL_IDLE_STOP` unused.

use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use phpev_core::config::PHP_WORKERS_DEFAULT;
use phpev_core::layout::Layout;
use phpev_core::{ipc, php, procinfo};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, Notify};

use crate::log::log_info;
use crate::services::CREATE_NO_WINDOW;
use crate::supervise::{free_port, stop_all, wait_listening, Supervised};

/// Workers kept warm per version (fewer if the maximum is lower).
pub const POOL_MIN: usize = 2;
/// A pool unused this long is stopped entirely.
pub const POOL_IDLE_STOP: Duration = Duration::from_secs(10 * 60);
/// Extra workers idle this long are stopped (down to `min_workers`).
const SHRINK_AFTER: Duration = Duration::from_secs(60);
/// How long a request waits for a free worker before 503.
const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(30);
const PHP_READY_TIMEOUT: Duration = Duration::from_secs(10);
/// A waiting request looks for a free worker at least this often: `notify_one`
/// keeps one wake-up at most, so two releases close together can miss a waiter.
const ACQUIRE_RECHECK: Duration = Duration::from_secs(1);

struct Worker {
    id: u64,
    sup: Supervised,
    busy: bool,
    /// Kept-alive FastCGI connection, returned by the last lease.
    conn: Option<TcpStream>,
    idle_since: Instant,
}

struct Pool {
    workers: Vec<Worker>,
    /// Workers being started right now (count toward the maximum).
    spawning: usize,
    last_used: Instant,
    freed: Arc<Notify>,
}

/// Exclusive use of one worker for one request.
pub struct Lease {
    pub version: String,
    /// The worker's number, as in its log name `php-cgi <version> #<id>`.
    pub id: u64,
    pub port: u16,
    /// A reusable connection to the worker, if the previous request left one.
    pub conn: Option<TcpStream>,
    /// Set until `release`: a lease dropped without it (hyper drops the request
    /// of a client that went away) gives its worker back by itself.
    pools: Option<Arc<Pools>>,
}

impl Drop for Lease {
    fn drop(&mut self) {
        let (Some(pools), Ok(rt)) = (self.pools.take(), tokio::runtime::Handle::try_current()) else {
            return;
        };
        // Without the connection: the request on it may have been cut off midway.
        let (version, id) = (std::mem::take(&mut self.version), self.id);
        rt.spawn(async move { pools.free(&version, id, None).await });
    }
}

pub struct Pools {
    pools: Mutex<HashMap<String, Pool>>,
    next_id: AtomicU64,
    /// Most workers per version (`php_workers`), changed live by the dashboard.
    max: AtomicUsize,
}

/// The default `php_workers`; the daemon builds its pools with `Pools::new`.
impl Default for Pools {
    fn default() -> Self {
        Self::new(PHP_WORKERS_DEFAULT.into())
    }
}

impl Pools {
    pub fn new(max: usize) -> Self {
        Self {
            pools: Mutex::default(),
            next_id: AtomicU64::default(),
            max: AtomicUsize::new(max.max(1)),
        }
    }

    fn max(&self) -> usize {
        self.max.load(Ordering::Relaxed)
    }

    /// Applies at once, also to requests already waiting: no more requests run
    /// at the same time. Busy workers are never stopped: one above the maximum
    /// stops once PHP has ended its request (`free`), an idle one after
    /// `SHRINK_AFTER` (`reap_idle`).
    pub fn set_max(&self, max: usize) {
        self.max.store(max.max(1), Ordering::Relaxed);
    }

    /// Workers kept warm: `POOL_MIN`, but never more than the maximum.
    fn min_workers(&self) -> usize {
        POOL_MIN.min(self.max())
    }

    /// Leases an idle worker of `version` (an installed directory name),
    /// starting the pool or another worker if needed, else waiting.
    pub async fn acquire(self: &Arc<Self>, layout: &Layout, version: &str) -> io::Result<Lease> {
        let deadline = Instant::now() + ACQUIRE_TIMEOUT;
        self.ensure_min(layout, version).await?;
        loop {
            let (freed, grow, busy) = {
                let mut pools = self.pools.lock().await;
                let Some(pool) = pools.get_mut(version) else {
                    // Stopped meanwhile (php.ini saved): start it again, within the deadline.
                    drop(pools);
                    if Instant::now() >= deadline {
                        return Err(io::Error::other("php-cgi pool was stopped"));
                    }
                    self.ensure_min(layout, version).await?;
                    continue;
                };
                pool.last_used = Instant::now();
                // Read on every pass: the maximum may change while a request waits.
                let max = self.max();
                let busy = pool.workers.iter().filter(|w| w.busy).count();
                // Idle workers left from a higher maximum serve no more than the new one.
                let idle = if busy < max {
                    pool.workers
                        .iter_mut()
                        .find(|w| !w.busy && w.sup.shared.pid().is_some())
                } else {
                    None
                };
                if let Some(w) = idle {
                    w.busy = true;
                    return Ok(Lease {
                        version: version.to_owned(),
                        id: w.id,
                        port: w.sup.shared.port(),
                        conn: w.conn.take(),
                        pools: Some(self.clone()),
                    });
                }
                let grow = pool.workers.len() + pool.spawning < max;
                if grow {
                    // No await before `add_worker` spawns the start: cancelled there, it would stay counted.
                    pool.spawning += 1;
                }
                (pool.freed.clone(), grow, busy)
            };

            if grow {
                // Grow the pool; the new worker goes straight to this request.
                match self.add_worker(layout, version, freed, true).await? {
                    Some(lease) => return Ok(lease),
                    None => continue, // the pool was stopped meanwhile: the loop starts it again
                }
            }
            // Every worker is busy and the pool is at its maximum: wait for a release.
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("all {busy} PHP {version} workers stayed busy for {ACQUIRE_TIMEOUT:?}"),
                ));
            }
            let _ = tokio::time::timeout(left.min(ACQUIRE_RECHECK), freed.notified()).await;
        }
    }

    /// Returns a worker. Pass the connection back only if the response was read
    /// to the end (the worker is then ready for the next request on it).
    pub async fn release(&self, mut lease: Lease, conn: Option<TcpStream>) {
        self.free(&lease.version, lease.id, conn).await;
        // Given back: nothing left for `Lease::drop` (cancelled before, it frees the worker).
        lease.pools = None;
    }

    async fn free(&self, version: &str, id: u64, conn: Option<TcpStream>) {
        let mut pools = self.pools.lock().await;
        let Some(pool) = pools.get_mut(version) else {
            return;
        };
        if let Some(i) = pool.workers.iter().position(|w| w.id == id) {
            // Above a maximum lowered meanwhile: stop it, but only once PHP has
            // ended the request (the connection comes back only then). Without
            // it the script may still run, so the worker idles until `reap_idle`.
            if conn.is_some() && pool.workers.len() > self.max() {
                let sup = pool.workers.remove(i).sup;
                log_info!("php-cgi pool {version} shrank to {} workers", pool.workers.len());
                tokio::spawn(sup.stop());
                // One busy worker fewer: a waiter may take an idle one now.
                pool.freed.notify_one();
                return;
            }
            let w = &mut pool.workers[i];
            w.busy = false;
            w.conn = conn;
            w.idle_since = Instant::now();
        }
        pool.freed.notify_one();
    }

    /// Starts the pool with `POOL_MIN` workers if it is not running.
    pub async fn ensure_min(self: &Arc<Self>, layout: &Layout, version: &str) -> io::Result<usize> {
        loop {
            let freed = {
                let mut pools = self.pools.lock().await;
                let pool = pools.entry(version.to_owned()).or_insert_with(|| Pool {
                    workers: Vec::new(),
                    spawning: 0,
                    last_used: Instant::now(),
                    freed: Arc::new(Notify::new()),
                });
                pool.last_used = Instant::now();
                if pool.workers.len() + pool.spawning >= self.min_workers() {
                    return Ok(pool.workers.len());
                }
                // No await before `add_worker` spawns the start: cancelled there, it would stay counted.
                pool.spawning += 1;
                pool.freed.clone()
            };
            self.add_worker(layout, version, freed, false).await?;
        }
    }

    /// Starts a worker already counted in `spawning` of the pool whose `freed`
    /// is `owner` (a pool stopped and started again meanwhile is another one).
    /// It runs in its own task so that a cancelled request can neither leave it
    /// counted nor orphan the php-cgi: the worker always joins its pool, or is
    /// stopped with it (`Ok(None)`). With `lease` it joins busy and goes to the
    /// caller (a lease nobody awaits any more is dropped, which frees it); else
    /// it joins idle (`Ok(None)`).
    async fn add_worker(
        self: &Arc<Self>,
        layout: &Layout,
        version: &str,
        owner: Arc<Notify>,
        lease: bool,
    ) -> io::Result<Option<Lease>> {
        let (this, layout, version) = (self.clone(), layout.clone(), version.to_owned());
        let task = tokio::spawn(async move {
            let started = this.start_worker(&layout, &version).await;
            let mut pools = this.pools.lock().await;
            let Some(pool) = pools.get_mut(&version).filter(|p| Arc::ptr_eq(&p.freed, &owner)) else {
                drop(pools);
                if let Ok(w) = started {
                    w.sup.stop().await;
                }
                return Ok(None);
            };
            pool.spawning -= 1;
            let mut w = started?;
            if !lease {
                pool.workers.push(w);
                pool.freed.notify_one();
                return Ok(None);
            }
            w.busy = true;
            let leased = Lease {
                version: version.clone(),
                id: w.id,
                port: w.sup.shared.port(),
                conn: None,
                pools: Some(this.clone()),
            };
            log_info!("php-cgi pool {version} grew to {} workers", pool.workers.len() + 1);
            pool.workers.push(w);
            Ok(Some(leased))
        });
        task.await.map_err(io::Error::other)?
    }

    async fn start_worker(&self, layout: &Layout, version: &str) -> io::Result<Worker> {
        let dir = php::version_dir(layout, version);
        // php.ini must be reachable through an ASCII path (spike S3).
        let ini_dir = php::php_path(&dir)?;
        let (child, port) = spawn_php_cgi(&dir, &ini_dir).await?;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let respawn = move || {
            let (d, i) = (dir.clone(), ini_dir.clone());
            async move { spawn_php_cgi(&d, &i).await }
        };
        let name = format!("php-cgi {version} #{id}");
        log_info!("{name} listening on 127.0.0.1:{port}");
        // php-cgi has no graceful-stop protocol: kill it right away.
        let sup = Supervised::new(name, child, port, Duration::ZERO, respawn, |_| async {});
        Ok(Worker {
            id,
            sup,
            busy: false,
            conn: None,
            idle_since: Instant::now(),
        })
    }

    /// Periodic housekeeping: stop unused pools, shrink idle extra workers.
    pub async fn reap_idle(&self) {
        let mut to_stop = Vec::new();
        let min = self.min_workers();
        {
            let mut pools = self.pools.lock().await;
            pools.retain(|version, pool| {
                if pool.last_used.elapsed() > POOL_IDLE_STOP && pool.workers.iter().all(|w| !w.busy) {
                    log_info!("stopping idle php-cgi pool {version}");
                    to_stop.extend(pool.workers.drain(..).map(|w| w.sup));
                    return false;
                }
                while pool.workers.len() > min {
                    let Some(i) = pool
                        .workers
                        .iter()
                        .position(|w| !w.busy && w.idle_since.elapsed() > SHRINK_AFTER)
                    else {
                        break;
                    };
                    to_stop.push(pool.workers.remove(i).sup);
                    log_info!("php-cgi pool {version} shrank to {} workers", pool.workers.len());
                }
                true
            });
        }
        stop_all(to_stop).await;
    }

    /// Stops one version's pool (its php.ini changed); returns how many workers.
    pub async fn stop_version(&self, version: &str) -> usize {
        let removed = self.pools.lock().await.remove(version);
        let workers: Vec<Supervised> = removed
            .into_iter()
            .flat_map(|p| p.workers.into_iter().map(|w| w.sup))
            .collect();
        let n = workers.len();
        stop_all(workers).await;
        if n > 0 {
            log_info!("php-cgi pool {version} stopped ({n} workers) for a php.ini change");
        }
        n
    }

    pub async fn stop_all(&self) {
        let workers: Vec<Supervised> = self
            .pools
            .lock()
            .await
            .drain()
            .flat_map(|(_, p)| p.workers.into_iter().map(|w| w.sup))
            .collect();
        stop_all(workers).await;
    }

    pub async fn status(&self) -> Vec<ipc::Pool> {
        let pools = self.pools.lock().await;
        let mut out: Vec<ipc::Pool> = pools
            .iter()
            .map(|(version, pool)| ipc::Pool {
                version: version.clone(),
                workers: pool
                    .workers
                    .iter()
                    .map(|w| {
                        let pid = w.sup.shared.pid();
                        ipc::Worker {
                            pid: pid.unwrap_or(0),
                            port: w.sup.shared.port(),
                            memory_kb: pid.and_then(procinfo::memory_kb),
                        }
                    })
                    .collect(),
            })
            .collect();
        out.sort_by(|a, b| phpev_core::version::cmp(&b.version, &a.version));
        out
    }
}

async fn spawn_php_cgi(dir: &Path, ini_dir: &Path) -> io::Result<(Child, u16)> {
    let port = free_port()?;
    let mut child = Command::new(dir.join("php-cgi.exe"))
        .arg("-b")
        .arg(format!("127.0.0.1:{port}"))
        .env("PHPRC", ini_dir)
        // Never exit after N requests; the supervisor restarts it if it dies anyway.
        .env("PHP_FCGI_MAX_REQUESTS", "0")
        // The supervisor keeps the child until it is stopped; dropped any other
        // way (start-up failure, daemon exit), the process must not outlive it.
        .kill_on_drop(true)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    wait_listening(&mut child, port, PHP_READY_TIMEOUT)
        .await
        .map_err(|e| io::Error::new(e.kind(), format!("php-cgi {}: {e}", dir.display())))?;
    Ok((child, port))
}

#[cfg(test)]
pub(crate) mod tests {
    use std::future::Future;
    use std::net::Ipv4Addr;
    use std::path::PathBuf;
    use std::pin::pin;
    use std::task::Poll;

    use phpev_core::layout::HomeSource;

    use super::*;

    /// The PHP version (installed in the PHPev home) that the ignored tests start.
    pub(crate) const VERSION: &str = "7.4.33";

    /// A new temp folder, removed when dropped (also when a test fails).
    pub(crate) struct TempDir(pub PathBuf);

    impl TempDir {
        pub(crate) fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[derive(Debug, Default, PartialEq, Eq)]
    pub(crate) struct Counts {
        pub workers: usize,
        pub busy: usize,
        /// Idle workers holding a kept-alive connection.
        pub kept: usize,
        pub spawning: usize,
    }

    impl Pools {
        pub(crate) async fn counts(&self, version: &str) -> Counts {
            let pools = self.pools.lock().await;
            let Some(p) = pools.get(version) else {
                return Counts::default();
            };
            Counts {
                workers: p.workers.len(),
                busy: p.workers.iter().filter(|w| w.busy).count(),
                kept: p.workers.iter().filter(|w| !w.busy && w.conn.is_some()).count(),
                spawning: p.spawning,
            }
        }

        /// Polls the counts of `version` until `done` holds or `limit` passes; returns the last ones.
        pub(crate) async fn wait_counts(
            &self,
            version: &str,
            limit: Duration,
            done: impl Fn(&Counts) -> bool,
        ) -> Counts {
            let deadline = Instant::now() + limit;
            loop {
                let counts = self.counts(version).await;
                if done(&counts) || Instant::now() >= deadline {
                    return counts;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }
    }

    /// Runs `scenario` on new pools and stops every php-cgi they started, also
    /// when the scenario fails.
    pub(crate) async fn with_pools<F>(scenario: impl FnOnce(Arc<Pools>) -> F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let pools = Arc::new(Pools::default());
        let result = tokio::spawn(scenario(pools.clone())).await;
        // Starts still running join their pool first, so that `stop_all` stops them too.
        let deadline = Instant::now() + PHP_READY_TIMEOUT;
        while Instant::now() < deadline && pools.pools.lock().await.values().any(|p| p.spawning > 0) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        pools.stop_all().await;
        if let Err(e) = result {
            std::panic::resume_unwind(e.into_panic());
        }
    }

    /// No PHP needed: the version folder has no php-cgi.exe, so every start fails.
    #[tokio::test(flavor = "current_thread")]
    async fn a_failed_start_leaves_nothing_counted_even_when_cancelled() {
        let home = TempDir::new("phpev-pool-no-php");
        std::fs::create_dir_all(home.0.join(r"bin\php\9.9.9")).unwrap();
        let layout = Layout::at(home.0.clone(), HomeSource::Default);
        let pools = Arc::new(Pools::default());

        let started = Instant::now();
        let Err(err) = pools.acquire(&layout, "9.9.9").await else {
            panic!("a version without php-cgi.exe cannot start");
        };
        assert_ne!(
            err.kind(),
            io::ErrorKind::TimedOut,
            "a start error, not a busy pool: {err}"
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(pools.counts("9.9.9").await, Counts::default());

        // Cancelled once the start is under way (it fails too fast to cancel later):
        // its task still gives `spawning` back.
        {
            let mut acquire = pin!(pools.acquire(&layout, "9.9.9"));
            let pending = std::future::poll_fn(|cx| Poll::Ready(acquire.as_mut().poll(cx).is_pending())).await;
            assert!(pending, "the start runs in its own task");
        }
        assert_eq!(pools.counts("9.9.9").await.spawning, 1);
        let counts = pools
            .wait_counts("9.9.9", Duration::from_secs(5), |c| c.spawning == 0)
            .await;
        assert_eq!(counts, Counts::default());
    }

    /// Needs PHP 7.4.33 in the PHPev home (`cargo test -- --ignored`); starts
    /// php-cgi workers on free ports and stops them all at the end.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore]
    async fn cancelled_leases_and_starts_give_their_workers_back() {
        with_pools(cancelled_leases_and_starts).await;
    }

    async fn cancelled_leases_and_starts(pools: Arc<Pools>) {
        let layout = Layout::resolve().unwrap();
        assert!(
            php::installed(&layout).iter().any(|v| v == VERSION),
            "PHP {VERSION} installed"
        );
        assert!(pools.max() >= 4, "the pool must be able to grow to 4 workers");
        let counts = |workers, busy, spawning| Counts {
            workers,
            busy,
            kept: 0,
            spawning,
        };
        let settle = Duration::from_secs(5);
        // Cancels `acquire` while it starts a worker (php-cgi needs a few hundred ms to listen).
        let cancelled_acquire = || async {
            let started = tokio::time::timeout(Duration::from_millis(100), pools.acquire(&layout, VERSION)).await;
            assert!(started.is_err(), "acquire should still be starting a worker");
        };
        // A worker freed twice would turn idle again behind its new lease.
        let freed_once = || async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert_eq!(pools.counts(VERSION).await.busy, 2, "freed exactly once");
        };

        // A lease dropped without `release` (cancelled request) frees its worker, once.
        let a = pools.acquire(&layout, VERSION).await.unwrap();
        let b = pools.acquire(&layout, VERSION).await.unwrap();
        assert_eq!(pools.counts(VERSION).await, counts(2, 2, 0));
        let a_id = a.id;
        drop(a);
        assert_eq!(
            pools.wait_counts(VERSION, settle, |c| c.busy == 1).await,
            counts(2, 1, 0)
        );
        let a = pools.acquire(&layout, VERSION).await.unwrap();
        assert_eq!(a.id, a_id, "the freed worker is leased again");
        freed_once().await;

        // `release` frees it at once, and once.
        pools.release(a, None).await;
        let a = pools.acquire(&layout, VERSION).await.unwrap();
        assert_eq!(a.id, a_id, "the released worker is leased again");
        freed_once().await;

        // Cancelled while growing: the start still completes, the worker joins
        // the pool and its unclaimed lease frees it.
        cancelled_acquire().await;
        assert_eq!(pools.counts(VERSION).await.spawning, 1);
        assert_eq!(
            pools
                .wait_counts(VERSION, settle, |c| c.workers == 3 && c.spawning == 0 && c.busy == 2)
                .await,
            counts(3, 2, 0)
        );

        // The pool still hands out leases and grows.
        let c = pools.acquire(&layout, VERSION).await.unwrap();
        let d = pools.acquire(&layout, VERSION).await.unwrap();
        assert_eq!(pools.counts(VERSION).await, counts(4, 4, 0));
        pools.release(c, None).await;
        drop(d);
        assert_eq!(
            pools.wait_counts(VERSION, settle, |c| c.busy == 2).await,
            counts(4, 2, 0)
        );

        // Cancelled while the pool starts again after a stop: the worker joins idle.
        drop((a, b));
        assert_eq!(pools.wait_counts(VERSION, settle, |c| c.busy == 0).await.busy, 0);
        assert_eq!(pools.stop_version(VERSION).await, 4);
        cancelled_acquire().await;
        assert_eq!(
            pools
                .wait_counts(VERSION, settle, |c| c.workers == 1 && c.spawning == 0)
                .await,
            counts(1, 0, 0)
        );
        let a = pools.acquire(&layout, VERSION).await.unwrap();
        assert_eq!(pools.counts(VERSION).await, counts(2, 1, 0));

        // A start that outlives its pool (stopped, then started again) is stopped
        // with it: it neither joins the new pool nor touches its `spawning`.
        let b = pools.acquire(&layout, VERSION).await.unwrap();
        cancelled_acquire().await;
        drop((a, b));
        pools.stop_version(VERSION).await;
        assert_eq!(pools.ensure_min(&layout, VERSION).await.unwrap(), POOL_MIN);
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(pools.counts(VERSION).await, counts(POOL_MIN, 0, 0));
    }

    /// Needs PHP 7.4.33 in the PHPev home (`cargo test -- --ignored`); starts
    /// 4 php-cgi workers and stops them all at the end.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore]
    async fn a_waiting_request_survives_a_pool_restart() {
        with_pools(waiter_and_restart).await;
    }

    async fn waiter_and_restart(pools: Arc<Pools>) {
        let layout = Layout::resolve().unwrap();
        pools.set_max(4);
        let mut full = Vec::new();
        for _ in 0..pools.max() {
            full.push(pools.acquire(&layout, VERSION).await.unwrap());
        }
        let old: Vec<u64> = full.iter().map(|l| l.id).collect();
        let waiter = tokio::spawn({
            let (pools, layout) = (pools.clone(), layout.clone());
            async move { pools.acquire(&layout, VERSION).await }
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!waiter.is_finished(), "parked on a full pool");

        // php.ini saved: the pool stops; the waiter gets a worker of the new one.
        pools.stop_version(VERSION).await;
        let lease = tokio::time::timeout(Duration::from_secs(10), waiter)
            .await
            .expect("served within the deadline")
            .unwrap()
            .unwrap();
        assert!(!old.contains(&lease.id), "a worker of the new pool");
        let expected = Counts {
            workers: POOL_MIN,
            busy: 1,
            kept: 0,
            spawning: 0,
        };
        assert_eq!(pools.counts(VERSION).await, expected);
        drop(full);
    }

    #[test]
    fn the_maximum_is_at_least_one_and_caps_the_warm_workers() {
        assert_eq!(Pools::default().max(), usize::from(PHP_WORKERS_DEFAULT));
        assert_eq!(Pools::new(0).max(), 1);
        let pools = Pools::new(16);
        pools.set_max(0);
        assert_eq!(pools.max(), 1);
        assert_eq!(pools.min_workers(), 1);
        pools.set_max(8);
        assert_eq!(pools.min_workers(), POOL_MIN);
    }

    /// Needs PHP 7.4.33 in the PHPev home (`cargo test -- --ignored`); starts
    /// up to 4 php-cgi workers and stops them all at the end.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore]
    async fn a_changed_maximum_applies_to_a_running_pool() {
        with_pools(changed_maximum).await;
    }

    async fn changed_maximum(pools: Arc<Pools>) {
        let layout = Layout::resolve().unwrap();
        let counts = |workers, busy| Counts {
            workers,
            busy,
            kept: 0,
            spawning: 0,
        };
        let acquire = || {
            let (pools, layout) = (pools.clone(), layout.clone());
            tokio::spawn(async move { pools.acquire(&layout, VERSION).await })
        };
        let served = |waiter: tokio::task::JoinHandle<io::Result<Lease>>| async move {
            tokio::time::timeout(Duration::from_secs(3), waiter)
                .await
                .expect("served within the next re-check")
                .unwrap()
                .unwrap()
        };
        let parked = |waiter: &tokio::task::JoinHandle<io::Result<Lease>>| !waiter.is_finished();

        pools.set_max(3);
        let mut leases = Vec::new();
        for _ in 0..3 {
            leases.push(pools.acquire(&layout, VERSION).await.unwrap());
        }
        assert_eq!(pools.counts(VERSION).await, counts(3, 3));

        // Lowered: busy workers keep running. Given back without a connection
        // (PHP may still run the script), a worker idles; given back with one
        // (PHP ended the request), it stops while the pool is above the maximum.
        pools.set_max(1);
        assert_eq!(pools.counts(VERSION).await, counts(3, 3));
        pools.release(leases.pop().unwrap(), None).await;
        assert_eq!(pools.counts(VERSION).await, counts(3, 2));
        for lease in leases {
            let conn = TcpStream::connect((Ipv4Addr::LOCALHOST, lease.port)).await.unwrap();
            pools.release(lease, Some(conn)).await;
        }
        assert_eq!(pools.counts(VERSION).await, counts(1, 0));

        // Idle workers left from a higher maximum serve no more than the new one.
        pools.set_max(3);
        let mut leases = Vec::new();
        for _ in 0..3 {
            leases.push(pools.acquire(&layout, VERSION).await.unwrap());
        }
        for lease in leases {
            pools.release(lease, None).await;
        }
        assert_eq!(pools.counts(VERSION).await, counts(3, 0));
        pools.set_max(1);
        let first = pools.acquire(&layout, VERSION).await.unwrap();
        let waiter = acquire();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(parked(&waiter), "one request at a time, though 2 workers idle");
        pools.release(first, None).await;
        let second = served(waiter).await;

        // Raised: an idle worker serves at once; with all busy, a waiter grows the pool.
        pools.set_max(3);
        let third = pools.acquire(&layout, VERSION).await.unwrap();
        let fourth = pools.acquire(&layout, VERSION).await.unwrap();
        assert_eq!(pools.counts(VERSION).await, counts(3, 3));
        let waiter = acquire();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(parked(&waiter), "parked on a full pool");
        pools.set_max(4);
        let fifth = served(waiter).await;
        assert_eq!(pools.counts(VERSION).await, counts(4, 4));
        drop((second, third, fourth, fifth));
    }
}
