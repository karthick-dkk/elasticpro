//! The fleet cache: the core polls every cluster itself, on a schedule, and pages read
//! what it last found instead of each browser tab asking every cluster again.
//!
//! With a hundred and twenty clusters the old way was some fifteen hundred requests per
//! tab per refresh. Now it is one poller per core, with limits per cluster, per jump host
//! and overall, and one `FLEET_STATE` per tab.
//!
//! Nothing here goes around the core: every fetch is an `es_req`, so it takes the same
//! jump hosts, pinned certificates, credentials and read-only guard as a page's request,
//! and it is counted in the same request statistics. And nothing here writes — every
//! dataset is a GET.
//!
//! The poller is started explicitly, like the delay sink: a scheduler that started itself
//! in `Core::new` would run in every test.

pub mod asks;
pub mod catalogue;
pub mod entry;
pub mod events;
pub mod policy;
pub mod reply;
pub mod scheduler;
pub mod snapshot_running;
pub mod store;

use crate::auth::{Caller, Role};
use crate::bridge::Core;
use crate::http::EsRequest;
use asks::Answered;
use catalogue::{Class, Dataset, Query, ALL};
use entry::{answer, answered, error_of, reached, Entry, Outcome, ReachState, Status};
use events::{EventsOwner, FleetEvent, Reauth, Tickets};
use parking_lot::{Mutex, RwLock};
use policy::Policy;
use reply::Reply;
use scheduler::{Candidate, Config, SpecLite, State};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;

/// The longest a `CLUSTER_DATASET` with `wait` holds the request open. Nobody waits longer
/// than this for a page: past it they get what the cache holds, with its age, and the
/// fetch carries on and arrives by the event stream.
pub const MAX_WAIT: Duration = Duration::from_secs(10);

pub fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

pub struct Fleet {
    pub(crate) state: Mutex<State>,
    /// The policy as the scheduler runs it; replaced whole by `POLICY_SET`.
    pub(crate) cfg: RwLock<Config>,
    pub(crate) policy: RwLock<Policy>,
    pub(crate) policy_path: Option<std::path::PathBuf>,
    policy_warning: Option<String>,
    wake: tokio::sync::Notify,
    events: broadcast::Sender<FleetEvent>,
    tickets: Tickets,
    disk: Arc<store::DiskStore>,
    #[cfg(feature = "bridge")]
    redis: Arc<store::RedisStore>,
    started: AtomicBool,
    /// Which run of the core this is. `seq` starts again from zero on a restart, so a
    /// client holding `since` from before would otherwise take "nothing newer" for an
    /// answer; a changed epoch tells it to ask for everything.
    epoch: String,
}

impl Fleet {
    pub fn new(data_dir: Option<&std::path::Path>) -> Fleet {
        let (events, _) = broadcast::channel(1024);
        let policy_path = Policy::path_in(data_dir);
        let (pol, policy_warning) = Policy::load(policy_path.as_deref());
        if let Some(w) = &policy_warning {
            tracing::error!(%w, "request policy");
        }
        Fleet {
            state: Mutex::new(State::default()),
            cfg: RwLock::new(Config::from_policy(&pol)),
            policy: RwLock::new(pol),
            policy_path,
            policy_warning,
            wake: tokio::sync::Notify::new(),
            events,
            tickets: Tickets::default(),
            disk: Arc::new(store::DiskStore::new(data_dir)),
            #[cfg(feature = "bridge")]
            redis: Arc::new(store::RedisStore::from_env()),
            started: AtomicBool::new(false),
            epoch: crate::auth::random_hex(8),
        }
    }
}

impl Fleet {
    /// Read `policy.json` again (the report worker, when the core changed it): the emergency
    /// stop and the policy as the core last wrote them. A file that does not read keeps what is
    /// held, and says so.
    pub(crate) fn reload_policy(&self) {
        let (pol, warning) = Policy::load(self.policy_path.as_deref());
        if let Some(w) = warning {
            tracing::warn!(%w, "request policy: policy.json could not be read again; keeping the one held");
            return;
        }
        *self.cfg.write() = Config::from_policy(&pol);
        *self.policy.write() = pol;
        tracing::info!("request policy reloaded from policy.json");
    }

    /// The disk cache, for the housekeeping sweep.
    pub(crate) fn disk_store(&self) -> &Arc<store::DiskStore> {
        &self.disk
    }

    /// Redis, for the housekeeping sweep.
    #[cfg(feature = "bridge")]
    pub(crate) fn redis_store(&self) -> &Arc<store::RedisStore> {
        &self.redis
    }

    /// Housekeeping for the poller's in-memory bookkeeping; see `State::housekeep`. Returns
    /// that, and how many expired events tickets went.
    pub(crate) fn sweep_memory(&self, known: Option<&HashSet<String>>, now: u64, dry_run: bool) -> (scheduler::StateSweep, usize) {
        let watch_ms = self.cfg.read().watch_ms;
        let st = self.state.lock().housekeep(known, now, watch_ms, dry_run);
        (st, self.tickets.sweep(dry_run))
    }
}

fn is_guest(caller: Option<&Caller>) -> bool {
    caller.is_some_and(|c| c.role == Role::Guest)
}

fn dataset_list(v: Option<&Value>) -> Option<Vec<Dataset>> {
    let a = v?.as_array()?;
    Some(a.iter().filter_map(|x| x.as_str().and_then(Dataset::parse)).collect())
}

fn background() -> Vec<Dataset> {
    ALL.into_iter().filter(|d| d.class() == Class::Background).collect()
}

impl Core {
    /* ---------------------------------- starting ---------------------------------- */

    /// Start polling. Called once, inside the runtime, by the bridge binary and by the
    /// desktop shell's setup — never by `Core::new`.
    pub fn start_fleet_poller(self: &Arc<Self>) {
        if self.fleet.started.swap(true, Ordering::SeqCst) {
            return;
        }
        crate::memory::log_budget();
        // The first ten minutes count as watched, so a restart warms the whole cache
        // before the first person arrives instead of when they do.
        self.fleet.state.lock().last_activity = now_ms();
        let (n, skipped) = self.fleet_restore_disk();
        // Held weakly, so the poller ends with the core instead of keeping it alive.
        let weak = Arc::downgrade(self);
        // Redis is read on the side: a Redis that is down costs a connect timeout, and the
        // poller does not wait for it. Only entries newer than what memory holds are taken.
        #[cfg(feature = "bridge")]
        {
            let core = self.clone();
            tokio::spawn(async move { core.fleet_restore_redis().await });
        }
        // The accept-all switch is in the config file; a restarted core polls before anybody
        // opens a page that would PRIME it.
        {
            let core = self.clone();
            tokio::spawn(async move { core.refresh_trust_switch().await });
        }
        tokio::spawn(async move {
            while let Some(core) = weak.upgrade() {
                let pass = std::time::Instant::now();
                core.fleet_tick().await;
                // How long a pass takes: the health tab's "cycle time" (docs/HEALTH.md).
                core.health.note_tick(pass.elapsed().as_millis() as u64);
                tokio::select! {
                    _ = core.fleet.wake.notified() => {}
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
            }
        });
        let cfg = self.fleet.cfg.read().clone();
        tracing::info!(
            restored = n, over_budget = skipped, cache_mib = cfg.cache_bytes >> 20,
            mode = cfg.mode.as_str(), health_secs = cfg.health_secs, concurrency = cfg.global,
            "fleet poller started"
        );
    }

    /// Whether the fleet cache is running — what PING reports as `fleetCache`, and what
    /// tells the UI to read from it instead of asking clusters directly.
    pub fn fleet_enabled(&self) -> bool {
        self.fleet.started.load(Ordering::SeqCst)
    }

    /// This run's epoch; see `Fleet::epoch`.
    pub fn fleet_epoch(&self) -> &str {
        &self.fleet.epoch
    }

    /// The newest `seq` handed out so far.
    pub fn fleet_seq(&self) -> u64 {
        self.fleet.state.lock().seq
    }

    /// Event streams (`/events`) open now: one subscriber each.
    pub fn fleet_streams(&self) -> usize {
        self.fleet.events.receiver_count()
    }

    /// Something is looking. See `scheduler::IDLE_MS`.
    pub fn fleet_touch(&self) {
        self.fleet.state.lock().last_activity = now_ms();
    }

    /// The disk cache, within the budget: health first, then newest first (`restore_order`),
    /// one file at a time, each read only if it fits — its size is known from the file
    /// before it is read. 0.3.21 read and parsed every file whatever the budget, and with
    /// Redis's copy on top that was more than the container had. Returns (restored, left
    /// out for the budget).
    fn fleet_restore_disk(&self) -> (usize, usize) {
        let budget = self.fleet.cfg.read().cache_bytes;
        let mut found = self.fleet.disk.found();
        store::restore_order(&mut found);
        let (mut n, mut skipped) = (0, 0);
        for f in found {
            let Some(fits) = self.fleet_restore_fits(&f, budget) else { continue };
            if !fits {
                skipped += 1;
                continue;
            }
            let Some(e) = self.fleet.disk.load(&f) else { continue };
            if self.fleet_restore_one(f.cluster, f.ds, e) {
                n += 1;
            }
        }
        (n, skipped)
    }

    /// Whether a found entry is worth reading: `None` when memory already holds the same
    /// or newer (a page asked before the restore got to it, or the disk had it), else
    /// whether it fits the budget once the copy it would replace is gone.
    fn fleet_restore_fits(&self, f: &store::Found, budget: usize) -> Option<bool> {
        let st = self.fleet.state.lock();
        let have = st.entries.get(&(f.cluster.clone(), f.ds));
        if have.is_some_and(|h| h.fetched_at >= f.fetched_at) {
            return None;
        }
        Some(st.total_cost() - have.map_or(0, Entry::cost) + f.cost() <= budget)
    }

    /// Put one restored entry in, unless something newer got there first.
    fn fleet_restore_one(&self, cluster: String, ds: Dataset, mut e: Entry) -> bool {
        let mut st = self.fleet.state.lock();
        let key = (cluster, ds);
        if st.entries.get(&key).is_some_and(|have| have.fetched_at >= e.fetched_at) {
            return false;
        }
        e.seq = st.next_seq();
        st.entries.insert(key, e);
        true
    }

    /// Redis, after the disk, for what it holds newer than the disk did — which is most
    /// large bodies on a core that has been up a while, because those reach the disk at
    /// most once a minute and Redis every time.
    ///
    /// Freshness is decided from each value's first few hundred bytes (`RedisStore::found`);
    /// only a body that is newer than what memory holds, and fits the budget once the copy
    /// it replaces is gone, is fetched — one at a time, so the most this ever holds twice
    /// is one entry for the moment it is swapped in. Never the whole cache twice.
    #[cfg(feature = "bridge")]
    async fn fleet_restore_redis(&self) {
        if !self.fleet.redis.configured() {
            return;
        }
        let budget = self.fleet.cfg.read().cache_bytes;
        let mut found = self.fleet.redis.found().await;
        store::restore_order(&mut found);
        let (mut n, mut skipped) = (0, 0);
        for f in found {
            let Some(fits) = self.fleet_restore_fits(&f, budget) else { continue };
            if !fits {
                skipped += 1;
                continue;
            }
            let Some(e) = self.fleet.redis.load(&f).await else { continue };
            if self.fleet_restore_one(f.cluster, f.ds, e) {
                n += 1;
            }
        }
        if n > 0 || skipped > 0 {
            tracing::info!(restored = n, over_budget = skipped, "fleet cache: newer entries restored from redis");
        }
    }

    /// Bring the cache within its budget, and say so when that cost background bodies.
    fn fleet_evict(&self, st: &mut State, cfg: &Config) {
        let dropped = st.evict(cfg.cache_bytes);
        if dropped > 0 {
            tracing::warn!(
                dropped, cache_mib = cfg.cache_bytes >> 20,
                "fleet cache: over its memory budget even without on-demand bodies — background datasets were dropped; raise CORE_MEM_LIMIT (or ELASTICPRO_CACHE_MB)"
            );
        }
    }

    /* ---------------------------------- polling ---------------------------------- */

    async fn fleet_tick(self: &Arc<Self>) {
        let all = self.all_specs();
        let specs: Vec<SpecLite> = all.iter().map(|s| SpecLite { id: s.id.clone(), via: s.via.clone().filter(|v| !v.is_empty()), off: s.collection.off_datasets() }).collect();
        let patterns: HashMap<String, Option<String>> = all.iter().map(|s| (s.id.clone(), s.log_index_pattern.clone())).collect();
        let keep: HashSet<String> = specs.iter().map(|s| s.id.clone()).collect();
        let backing_off: HashSet<String> = {
            let ts = self.tunnels.read().await;
            ts.iter().filter(|(_, r)| r.tunnel.backing_off()).map(|(k, _)| k.clone()).collect()
        };
        let now = now_ms();
        if self.fleet.cfg.read().paused_all && !self.fleet.cfg.read().stopped(now) {
            self.fleet_stop_ended();
        }
        let cfg = self.fleet.cfg.read().clone();
        let (load, queue_max) = self.gate_load();
        let queued: usize = load.queued.iter().sum();
        let (start, gone) = {
            let mut st = self.fleet.state.lock();
            if !keep.is_empty() {
                st.seen_clusters = true;
            }
            let gone = if st.seen_clusters { st.prune(&keep) } else { vec![] };
            let was_busy = st.busy_since.is_some();
            let plan = st.plan(&specs, now, &backing_off, &cfg);
            let plan = st.shed(plan, queued, load.oldest_wait_ms, queue_max, now);
            if was_busy != st.busy_since.is_some() {
                tracing::info!(busy = !was_busy, queued, oldest_wait_ms = load.oldest_wait_ms,
                    "fleet cache: {}", if was_busy { "the queue drained; background polling resumes" }
                                       else { "ElasticPro is busy; background polling holds so people's requests go first" });
            }
            (st.take(plan, &specs, &cfg, now), gone)
        };
        if !gone.is_empty() {
            tracing::info!(clusters = ?gone, "fleet cache: dropping clusters that are no longer configured");
            // The purge is a record (docs/DATA-INVENTORY.md): one activity event per cluster
            // whose cached data (memory, disk, Redis) is removed with it.
            for c in &gone {
                let mut ev = crate::activity::ActivityEvent::system("cluster_data_purged", self.edition(), Some(c), None, None,
                    "the cluster is no longer configured: its cached data is removed from memory, the disk cache and Redis".into());
                ev.detail = Some(serde_json::json!({ "stores": ["memory", "disk", "redis"] }));
                self.record_system_event(ev);
            }
            let disk = self.fleet.disk.clone();
            let keep2 = keep.clone();
            tokio::task::spawn_blocking(move || disk.prune(&keep2));
            #[cfg(feature = "bridge")]
            {
                let redis = self.fleet.redis.clone();
                tokio::spawn(async move {
                    for c in gone {
                        redis.remove_cluster(&c).await;
                    }
                });
            }
        }
        for c in start {
            let lp = patterns.get(&c.cluster).cloned().flatten();
            tokio::spawn(self.clone().fleet_job(c, lp));
        }
    }

    /// The emergency stop reached its end: lifted in the policy and on disk, so every page
    /// and the next start agree that it is over.
    fn fleet_stop_ended(&self) {
        let pol = {
            let mut p = self.fleet.policy.write();
            if !p.paused.all || p.paused.active(now_ms()) {
                return;
            }
            tracing::info!(target: "audit", by = %p.paused.by, since = p.paused.since, until = p.paused.until,
                "emergency stop ended by itself");
            p.paused = policy::Paused::default();
            p.clone()
        };
        *self.fleet.cfg.write() = Config::from_policy(&pol);
        if let Some(path) = &self.fleet.policy_path {
            if let Err(e) = pol.save(path) {
                tracing::warn!(error = %e, "emergency stop ended, but policy.json could not be rewritten");
            }
        }
    }

    /// One request of a dataset. `class` is the gate's: `Prompted` when somebody is
    /// waiting on this dataset, `Background` for the poller's due work. `slowest` keeps the
    /// longest a single request of this fetch took at the cluster (queueing at the gate is
    /// ElasticPro's own wait, not the cluster's, and does not count).
    async fn fleet_get(self: &Arc<Self>, cluster: &str, q: &Query, class: crate::gate::Class, slowest: &mut u64) -> Value {
        let req = EsRequest {
            cluster_id: cluster.to_string(),
            url: None,
            method: "GET".into(),
            path: q.path.clone(),
            body: None,
            // The policy's timeout, not the query's: an operator who raised it for a slow
            // tunnel meant every request. Through a jump host, the longer one.
            timeout_ms: Some({
                let cfg = self.fleet.cfg.read();
                let via = self.spec_for(cluster).and_then(|s| s.via.clone()).is_some_and(|v| !v.is_empty());
                if via { cfg.tunnel_timeout_ms } else { cfg.timeout_ms }
            }),
            auth_header: None,
            allow_writes: false,
            origin: Some(format!("poller:{}", q.key)),
            class,
            ..Default::default()
        };
        let a = answer(self.es_req(req).await);
        *slowest = (*slowest).max(a.get("tookMs").and_then(Value::as_u64).unwrap_or(0));
        a
    }

    /// One dataset, request by request. Sequential on purpose: two jobs per cluster at
    /// most, each asking one thing at a time, is the load this was built to keep to.
    async fn fleet_fetch(self: &Arc<Self>, cluster: &str, ds: Dataset, log_pattern: Option<&str>, class: crate::gate::Class, slowest: &mut u64) -> Outcome {
        let mut map = Map::new();
        match ds {
            Dataset::Snapshots | Dataset::SnapshotsFull => {
                // Asked now, every time: the cached `policies` answer may be hours old, and a
                // repository it does not know would be left out as if it held nothing.
                let q = Query { key: "repos".into(), path: catalogue::REPOS_PATH.into(), timeout_ms: 15_000 };
                let a = self.fleet_get(cluster, &q, class, slowest).await;
                if !answered(&a) {
                    return Outcome::Failed(error_of("repos", &a));
                }
                let mut repos: Vec<String> = a.get("json").and_then(Value::as_object)
                    .map(|m| m.keys().cloned().collect()).unwrap_or_default();
                repos.sort();
                if a.get("ok") != Some(&json!(true)) {
                    // Which repositories exist could not be read. Said so, rather
                    // than answering "no snapshots".
                    repos.clear();
                    map.insert("repos".into(), a);
                }
                let mut by = Map::new();
                for r in repos {
                    let Some(q) = ds.repo_query(&r) else { continue };
                    let mut a = self.fleet_get(cluster, &q, class, slowest).await;
                    let mut source = if ds == Dataset::Snapshots { "cat" } else { "verbose" };
                    // The verbose listing fails on some repositories (a missing blob, an
                    // old ES); _cat still counts them, without the index names — which
                    // the page then says it cannot know, rather than showing none.
                    if ds == Dataset::SnapshotsFull && a.get("ok") != Some(&json!(true)) {
                        let cat = Query { key: r.clone(), path: catalogue::snapshots_cat_path(&r), timeout_ms: 30_000 };
                        let b = self.fleet_get(cluster, &cat, class, slowest).await;
                        if answered(&b) {
                            a = b;
                            source = "cat";
                        }
                    }
                    if !answered(&a) {
                        return Outcome::Failed(error_of(&r, &a));
                    }
                    a["source"] = json!(source);
                    catalogue::note_listing(&mut a);
                    by.insert(r, a);
                }
                map.insert("byRepo".into(), Value::Object(by));
            }
            Dataset::Health => {
                // Reachable when either answers — the same rule the page used.
                let mut first_err = None;
                for q in ds.queries(log_pattern) {
                    let a = self.fleet_get(cluster, &q, class, slowest).await;
                    if !reached(&a) && first_err.is_none() {
                        first_err = Some(error_of(&q.key, &a));
                    }
                    map.insert(q.key, a);
                }
                if !map.values().any(reached) {
                    return Outcome::Failed(first_err.unwrap_or(json!({ "kind": "unknown", "message": "" })));
                }
            }
            _ => {
                for q in ds.queries(log_pattern) {
                    let a = self.fleet_get(cluster, &q, class, slowest).await;
                    if !answered(&a) {
                        return Outcome::Failed(error_of(&q.key, &a));
                    }
                    map.insert(q.key, a);
                }
            }
        }
        Outcome::Answered(map)
    }

    async fn fleet_job(self: Arc<Self>, c: Candidate, log_pattern: Option<String>) {
        let t0 = std::time::Instant::now();
        // Somebody waiting on it (a person's ask, PRIO_USER) is prompted; due work is background.
        let class = if c.prio == scheduler::PRIO_USER { crate::gate::Class::Prompted } else { crate::gate::Class::Background };
        let mut slowest = 0;
        let outcome = self.fleet_fetch(&c.cluster, c.dataset, log_pattern.as_deref(), class, &mut slowest).await;
        let took = t0.elapsed().as_millis() as u64;
        self.fleet_finish((c.cluster, c.dataset), outcome, took, slowest);
    }

    fn fleet_finish(self: &Arc<Self>, key: scheduler::Key, outcome: Outcome, took: u64, slowest: u64) {
        let now = now_ms();
        let cfg = self.fleet.cfg.read().clone();
        let cfg = &cfg;
        // What this fetch says about the cluster's speed, decided before the outcome is used up.
        let (slow, answered) = match &outcome {
            Outcome::Failed(e) => (scheduler::backoff_reason(e).map(str::to_string), false),
            Outcome::Answered(_) if slowest > scheduler::SLOW_MS =>
                (Some(format!("a request took {:.1} s (over {} s)", slowest as f64 / 1000.0, scheduler::SLOW_MS / 1000)), true),
            Outcome::Answered(_) => (None, true),
        };
        // Play's node-name history: the names this answer already holds, so a wall can say
        // "a node left" without one more request to the cluster (docs/PLAY.md).
        let node_names = match (&outcome, key.1) {
            (Outcome::Answered(m), Dataset::Nodes) => crate::play::nodes::names_in(m),
            _ => None,
        };
        let (waiters, reach_changed, entry, reach) = {
            let mut st = self.fleet.state.lock();
            let was_slowed = st.slowed.contains_key(&key.0);
            st.note_speed(&key.0, slow, answered, now);
            match (was_slowed, st.slowed.get(&key.0)) {
                (false, Some(s)) => tracing::info!(cluster = %key.0, reason = %s.reason,
                    "fleet cache: cluster slowed — one request at a time, longer intervals, pages read the cache"),
                (true, None) => tracing::info!(cluster = %key.0, "fleet cache: cluster answers quickly again; back to normal"),
                _ => {}
            }
            let (w, rc) = st.complete(&key, outcome, took, now, cfg, &mut catalogue::jittered_ms);
            // Every class counts: see `State::evict` for what goes first.
            self.fleet_evict(&mut st, cfg);
            (w, rc, st.entries.get(&key).cloned(), st.reach.get(&key.0).cloned())
        };
        if let Some(names) = node_names {
            self.play.record_nodes(&key.0, &names, now);
        }
        for w in waiters {
            let _ = w.send(());
        }
        if let Some(e) = entry {
            let _ = self.fleet.events.send(FleetEvent {
                cluster_id: key.0.clone(),
                dataset: Some(key.1),
                payload: json!({ "clusterId": key.0, "dataset": key.1.name(), "seq": e.seq,
                                 "status": e.status, "fetchedAt": e.fetched_at }),
            });
            if e.status == Status::Ok {
                let disk = self.fleet.disk.clone();
                let (c, ds) = key.clone();
                #[cfg(feature = "bridge")]
                let (redis, ttl) = (self.fleet.redis.clone(), 3 * cfg.interval(ds));
                #[cfg(feature = "bridge")]
                let update = json!({ "clusterId": c, "dataset": ds.name(), "seq": e.seq }).to_string();
                tokio::task::spawn_blocking(move || {
                    disk.save(&c, ds, &e, now);
                    #[cfg(feature = "bridge")]
                    if redis.configured() {
                        if let Ok(body) = serde_json::to_string(&e) {
                            tokio::runtime::Handle::current().spawn(async move { redis.put(&c, ds, &body, ttl, &update).await });
                        }
                    }
                });
            }
        }
        if let (true, Some(r)) = (reach_changed, reach) {
            let _ = self.fleet.events.send(FleetEvent {
                cluster_id: key.0.clone(),
                dataset: None,
                payload: json!({ "clusterId": key.0, "seq": r.seq, "reach": r }),
            });
        }
        self.fleet.wake.notify_one();
    }

    /// A request that changed something: re-read what it changed, shortly.
    pub(crate) fn fleet_invalidate(&self, cluster: &str, method: &str, path: &str) {
        let ds = catalogue::datasets_for_write(method, path);
        if ds.is_empty() {
            return;
        }
        let at = now_ms() + scheduler::AFTER_WRITE_MS;
        {
            let mut st = self.fleet.state.lock();
            for d in ds {
                // The reading the cache holds predates the write: the gap does not hold this.
                st.after_write.insert((cluster.to_string(), d));
                st.request((cluster.to_string(), d), at);
            }
        }
        self.fleet.wake.notify_one();
    }

    /// Datasets waiting at priority 0 for a cluster. For tests.
    #[doc(hidden)]
    pub fn fleet_pending(&self, cluster: &str) -> Vec<String> {
        let st = self.fleet.state.lock();
        let mut v: Vec<String> = st.pending.keys().filter(|(c, _)| c == cluster).map(|(_, d)| d.name().to_string()).collect();
        v.sort();
        v
    }

    /// The duplicate-request gap, set for a test (0: off) — the policy's floor is 30 s, which
    /// a test that counts what reaches its server cannot wait out. Holds until the policy
    /// is next applied.
    #[doc(hidden)]
    pub fn set_min_gap_for_tests(&self, ms: u64) {
        self.fleet.cfg.write().gap_ms = ms;
    }

    /// The duplicate-request gap as it runs, in milliseconds.
    pub(crate) fn fleet_gap_ms(&self) -> u64 {
        self.fleet.cfg.read().gap_ms
    }

    /// Count one of a page's own reads (`Core::es_req`) in the Request Centre's figures.
    pub(crate) fn fleet_note_ask(&self, name: &str, how: Answered) {
        self.fleet.state.lock().asks.note(name, how, now_ms());
    }

    /// What every ask came to over the last hour (REQUEST_LOG's `asks`).
    pub(crate) fn fleet_asks_json(&self) -> Value {
        let gap = self.fleet_gap_ms();
        self.fleet.state.lock().asks.to_json(now_ms(), gap)
    }

    /* ---------------------------------- messages ---------------------------------- */

    /// The clusters this caller may see that the core actually has.
    pub(crate) fn fleet_visible(&self, caller: Option<&Caller>) -> Vec<String> {
        let vis = self.visible_ids(caller);
        let mut ids: Vec<String> = self.all_specs().into_iter().map(|s| s.id)
            .filter(|id| vis.as_ref().is_none_or(|v| v.contains(id))).collect();
        ids.sort();
        ids.dedup();
        ids
    }

    /// `SNAPSHOT_RUNNING {clusterId?}`: which snapshots are in progress, from the
    /// `snapshot_status` dataset as the cache holds it — for the dot on the page menu's
    /// Snapshots entry. Never a fetch: the request policy decides whether that dataset is
    /// polled (Background: for every cluster on its interval; Hybrid and Client basis: only
    /// while a page watches it), and this reads what is there. A cluster with no fresh
    /// reading is `known: false`, with why, and in `unknown` — not "no snapshot running".
    pub(crate) fn snapshot_running_msg(&self, msg: &Value, caller: Option<&Caller>) -> Value {
        let only = msg.get("clusterId").and_then(Value::as_str).filter(|s| !s.is_empty());
        let mut ids = self.fleet_visible(caller);
        if let Some(o) = only {
            if !ids.iter().any(|i| i == o) {
                return json!({ "ok": false, "kind": "not_found", "message": format!("no cluster {o:?}") });
            }
            ids.retain(|i| i == o);
        }
        let now = now_ms();
        let cfg = self.fleet.cfg.read().clone();
        let known_clusters = self.all_specs().len();
        let mut clusters = Map::new();
        let mut running = vec![];
        let mut unknown = vec![];
        {
            let st = self.fleet.state.lock();
            for id in &ids {
                let read = snapshot_running::read(st.entries.get(&(id.clone(), Dataset::SnapshotStatus)), now);
                if !read.known {
                    unknown.push(id.clone());
                }
                for r in &read.running {
                    let mut r = r.clone();
                    r["cluster"] = json!(id);
                    running.push(r);
                }
                clusters.insert(id.clone(), json!({
                    "known": read.known, "why": read.why, "fetchedAt": read.fetched_at,
                    "staleAfterMs": read.stale_after_ms, "running": read.running,
                }));
            }
        }
        json!({
            "ok": true, "now": now, "poller": self.fleet_enabled(),
            "intervalSec": cfg.interval(Dataset::SnapshotStatus),
            "effectiveClass": cfg.effective_class(Dataset::SnapshotStatus, known_clusters),
            "clusters": clusters, "running": running, "unknown": unknown,
        })
    }

    /// `FLEET_STATE {since?, include?}`.
    pub(crate) fn fleet_state_msg(&self, msg: &Value, caller: Option<&Caller>) -> Value {
        self.fleet_state_reply(msg, caller).into_value()
    }

    /// `FLEET_STATE`, with the bodies as they are held (see `reply`). Under the lock only
    /// the small envelope is built and the bodies' `Arc`s are taken; they are written out
    /// after it is let go, by whoever sends the reply.
    pub(crate) fn fleet_state_reply(&self, msg: &Value, caller: Option<&Caller>) -> Reply {
        let since = msg.get("since").and_then(Value::as_u64);
        let guest = is_guest(caller);
        let include: Vec<Dataset> = dataset_list(msg.get("include")).unwrap_or_else(background)
            .into_iter().filter(|d| !guest || d.guest_may_read()).collect();
        let ids = self.fleet_visible(caller);
        // The mode resolves against every cluster the core polls, not the caller's share.
        let known = self.all_specs().len();
        // Whether the Zabbix cluster list could be read (0.3.110), on every answer, `since` or not:
        // an open page follows the sync both ways without asking ZABBIX_CLUSTERS again.
        let zabbix_list = self.zabbix_list_state(caller);
        let now = now_ms();
        let cfg = self.fleet.cfg.read().clone();
        let (paused_since, paused_until, paused_by) = {
            let p = self.fleet.policy.read();
            (p.paused.since, p.paused.until, p.paused.by.clone())
        };
        let mut reply = Reply::default();
        let mut st = self.fleet.state.lock();
        st.last_activity = now;
        let mut clusters = Map::new();
        for id in &ids {
            let reach = st.reach.get(id).cloned().unwrap_or_default();
            let first = st.first_due.get(id).copied();
            let mut datasets = Map::new();
            for d in &include {
                let key = (id.clone(), *d);
                match st.entries.get_mut(&key) {
                    Some(e) => {
                        if since.is_none_or(|s| e.seq > s) {
                            e.last_read = now;
                            datasets.insert(d.name().into(), reply.entry(e));
                        }
                    }
                    // A background dataset not fetched yet is worth saying so about; an
                    // on-demand one nobody has asked for is simply not there.
                    None if since.is_none() && d.class() == Class::Background => {
                        datasets.insert(d.name().into(), serde_json::to_value(Entry::never(cfg.stale_after_ms(*d), first)).unwrap_or(Value::Null));
                    }
                    None => {}
                }
            }
            // The throttle rides along whenever the cluster is reported at all: it is short-lived
            // and changes without a seq of its own, so a page sees it on its next read.
            let throttle = st.throttle.get(id).filter(|t| t.until > now).cloned();
            // So is the automatic slow-down, for the same reason.
            let slowed = st.slowed.get(id).cloned();
            if since.is_none_or(|s| reach.seq > s) || !datasets.is_empty() || throttle.is_some() || slowed.is_some() {
                clusters.insert(id.clone(), json!({ "reach": reach, "datasets": datasets, "throttle": throttle, "slowed": slowed }));
            }
        }
        let seq = st.seq;
        // How requests are being handled without anybody deciding: which of the caller's
        // clusters are slowed, and whether the poller is holding for a busy gate.
        let automation = json!({
            "busySince": st.busy_since,
            "slowed": ids.iter().filter_map(|id| st.slowed.get(id).map(|s| (id.clone(), json!(s)))).collect::<Map<String, Value>>(),
        });
        drop(st);
        reply.value = json!({
            "ok": true, "epoch": self.fleet.epoch, "seq": seq, "now": now, "running": self.fleet_enabled(),
            "full": since.is_none(),
            "catalogue": catalogue::catalogue_json(&cfg, known),
            "policy": { "mode": cfg.mode.as_str(), "resolvedMode": cfg.resolved_mode(known).as_str(), "pausedAll": cfg.stopped(now),
                        "pausedSince": paused_since, "pausedUntil": paused_until, "pausedBy": paused_by,
                        // What every page and display paces itself by: the gap, and Play's schedule.
                        "minGapSec": cfg.gap_ms / 1000, "play": cfg.play },
            "automation": automation,
            "clusterIds": ids,
            "clusters": clusters,
            "zabbixList": zabbix_list,
        });
        reply
    }

    /// `CLUSTER_DATASET {clusterId, dataset, maxAgeSec?, wait?}`. The gate has already
    /// decided the caller may see this cluster.
    pub(crate) async fn cluster_dataset_msg(self: &Arc<Self>, msg: &Value, caller: Option<&Caller>) -> Value {
        self.cluster_dataset_reply(msg, caller).await.into_value()
    }

    /// `CLUSTER_DATASET`, with the body as it is held (see `reply`).
    pub(crate) async fn cluster_dataset_reply(self: &Arc<Self>, msg: &Value, caller: Option<&Caller>) -> Reply {
        let id = msg.get("clusterId").and_then(Value::as_str).unwrap_or("").to_string();
        let Some(ds) = msg.get("dataset").and_then(Value::as_str).and_then(Dataset::parse) else {
            return json!({ "ok": false, "kind": "bad_request",
                           "message": format!("unknown dataset {:?}", msg.get("dataset")) }).into();
        };
        if is_guest(caller) && !ds.guest_may_read() {
            return json!({ "ok": false, "kind": "forbidden", "role": "guest",
                           "message": format!("the guest role can see cluster health only, not {}", ds.name()) }).into();
        }
        if self.spec_for(&id).is_none() {
            return json!({ "ok": false, "kind": "not_found", "message": format!("no cluster {id:?}") }).into();
        }
        if !self.fleet_enabled() {
            return json!({ "ok": false, "kind": "fleet_off",
                           "message": "the fleet cache is not running in this core; ask the cluster directly" }).into();
        }
        let cfg = self.fleet.cfg.read().clone();
        // Stopped: the ask is kept and runs when the stop ends, but nobody is held waiting
        // for it. The page is told at once, by whom, since when and until when.
        let paused = cfg.stopped(now_ms()).then(|| {
            let p = self.fleet.policy.read();
            json!({ "all": true, "since": p.paused.since, "until": p.paused.until, "by": p.paused.by })
        });
        // Slowed: the cluster takes long to answer, so a page that already has a copy is
        // given it at once (with its age) rather than held; the fetch still goes.
        let slowed = self.fleet.state.lock().slowed.get(&id).cloned();
        let held = slowed.is_some() && self.fleet.state.lock().entries.get(&(id.clone(), ds)).is_some_and(|e| e.data.is_some());
        let wait = if paused.is_some() || held { Some(Value::Bool(false)) } else { msg.get("wait").cloned() };
        let wait = match wait.as_ref() {
            Some(Value::Bool(true)) => MAX_WAIT,
            Some(Value::Number(n)) => Duration::from_secs(n.as_u64().unwrap_or(0)).min(MAX_WAIT),
            _ => Duration::ZERO,
        };
        let max_age_ms = msg.get("maxAgeSec").and_then(Value::as_u64).unwrap_or(cfg.interval(ds)) * 1000;
        let key = (id.clone(), ds);
        let now = now_ms();
        // Switched off for this cluster (Edit cluster › Collection, collection.rs): never asked.
        // The page is told so, and where — not handed an "unknown" it would show as a gap.
        let off = self.spec_for(&id).and_then(|s| crate::collection::Switch::ALL.into_iter()
            .find(|w| !s.collection.on(*w) && w.datasets().contains(&ds)));
        if let Some(w) = off {
            let reach = self.fleet.state.lock().reach.get(&id).cloned().unwrap_or_default();
            let entry = serde_json::to_value(Entry::never(cfg.stale_after_ms(ds), None)).unwrap_or(Value::Null);
            return json!({ "ok": true, "clusterId": id, "dataset": ds.name(), "entry": entry, "reach": reach,
                           "waited": false, "timedOut": false, "switchedOff": w.key(),
                           "message": crate::collection::off_text(w) }).into();
        }
        let rx = {
            let mut st = self.fleet.state.lock();
            st.last_activity = now;
            st.watched.insert(key.clone(), now);
            // The gap: answered less than `gap_ms` ago, so this asker gets that reading
            // whatever max age it named — a Retry, a Refresh, another page, another display.
            let recent = st.within_gap(&key, cfg.gap_ms, now);
            let fresh = st.entries.get(&key).is_some_and(|e| {
                e.status == Status::Ok && e.fetched_at.is_some_and(|t| now.saturating_sub(t) <= max_age_ms)
            }) && !st.pending.contains_key(&key);
            // A cluster that does not answer is not asked again for this: its health
            // probe is already scheduled, and waiting would only hold the page open.
            let unreachable = st.reach_state(&id) == ReachState::Unreachable && ds != Dataset::Health;
            if recent || fresh || unreachable {
                st.asks.note(ds.name(), if recent { Answered::Recent } else { Answered::Held }, now);
                None
            } else {
                // On its way already, or asked by somebody else and about to go: this asker
                // shares that answer. Otherwise it is sent, and counted when it starts.
                if st.inflight.contains_key(&key) || st.pending.contains_key(&key) {
                    st.asks.note(ds.name(), Answered::Shared, now);
                }
                if !st.inflight.contains_key(&key) {
                    // A request held open for this answer goes ahead of the queue.
                    if wait.is_zero() {
                        st.request(key.clone(), now);
                    } else {
                        st.request_first(key.clone());
                    }
                }
                if wait.is_zero() {
                    None
                } else {
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    st.waiters.entry(key.clone()).or_default().push(tx);
                    Some(rx)
                }
            }
        };
        self.fleet.wake.notify_one();
        let waited = rx.is_some();
        let timed_out = match rx {
            Some(rx) => tokio::time::timeout(wait, rx).await.is_err(),
            None => false,
        };
        let mut reply = Reply::default();
        let (entry, reach) = {
            let mut st = self.fleet.state.lock();
            let reach = st.reach.get(&id).cloned().unwrap_or_default();
            let entry = match st.entries.get_mut(&key) {
                Some(e) => {
                    e.last_read = now_ms();
                    reply.entry(e)
                }
                None => serde_json::to_value(Entry::never(cfg.stale_after_ms(ds), None)).unwrap_or(Value::Null),
            };
            (entry, reach)
        };
        reply.value = json!({ "ok": true, "clusterId": id, "dataset": ds.name(), "entry": entry, "reach": reach,
                              "waited": waited, "timedOut": timed_out });
        if let Some(s) = slowed {
            reply.value["slowed"] = json!(s);
        }
        if let Some(p) = paused {
            reply.value["paused"] = p;
        }
        reply
    }

    /// `REFRESH {clusterIds?: [..] | "all", datasets?: [..], watcher?: "play"}`: go now, rather
    /// than when due. The gate has already checked every named cluster is the caller's.
    ///
    /// The gap holds a Refresh like any ask: a dataset answered less than `gap_ms` ago is not
    /// fetched again — skipped with `reason: "recent"` and when the next may go — and one
    /// already on its way is shared, not asked twice.
    ///
    /// `watcher: "play"` is a Play display saying what it shows, not a person asking for it
    /// now: the datasets are Play-watched (`State::play_watched`) and the planner fetches them
    /// at the policy's Play intervals; only what was never fetched is asked for at once. It
    /// marks nothing as a page's, so a page's faster pace applies only while a page watches.
    pub(crate) fn refresh_msg(&self, msg: &Value, caller: Option<&Caller>) -> Value {
        let visible = self.fleet_visible(caller);
        let ids: Vec<String> = match msg.get("clusterIds") {
            Some(Value::Array(a)) => a.iter().filter_map(|x| x.as_str().map(String::from))
                .filter(|id| visible.contains(id)).collect(),
            _ => visible,
        };
        let play = msg.get("watcher").and_then(Value::as_str) == Some("play");
        let user = caller.map(|c| c.name.clone()).unwrap_or_default();
        let known = self.all_specs().len();
        let now = now_ms();
        let cfg = self.fleet.cfg.read().clone();
        // A plain refresh (no `datasets`) asks for the background set — less `snapshot_status`
        // unless the running policy polls it on its own: under Client basis and Hybrid only
        // the Snapshots page names it, so a refresh elsewhere sends nothing that page does not
        // show. Named explicitly it is always honoured (ui/js/core/state.js backgroundNames).
        let datasets = dataset_list(msg.get("datasets")).unwrap_or_else(|| {
            background().into_iter()
                .filter(|d| *d != Dataset::SnapshotStatus || cfg.effective_class(*d, known) == Class::Background)
                .collect()
        });
        let mut queued = 0;
        let mut skipped = vec![];
        {
            let mut st = self.fleet.state.lock();
            st.last_activity = now;
            st.refresh_rl.retain(|_, t| now.saturating_sub(*t) < scheduler::REFRESH_EVERY_MS);
            for id in &ids {
                let unreachable = st.reach_state(id) == ReachState::Unreachable;
                for d in &datasets {
                    // Down is down: one probe answers for all of it.
                    if unreachable && *d != Dataset::Health {
                        skipped.push(json!({ "clusterId": id, "dataset": d.name(), "reason": "unreachable" }));
                        continue;
                    }
                    let key = (id.clone(), *d);
                    if play {
                        st.play_watched.insert(key.clone(), now);
                        let never = st.entries.get(&key).is_none_or(|e| e.fetched_at.is_none() && e.attempted_at.is_none());
                        if never && !st.inflight.contains_key(&key) && !st.pending.contains_key(&key) {
                            st.request(key, now);
                            queued += 1;
                        }
                        continue;
                    }
                    if let Some(next) = st.gap_until(&key, cfg.gap_ms, now).filter(|g| now < *g) {
                        st.asks.note(d.name(), Answered::Recent, now);
                        skipped.push(json!({ "clusterId": id, "dataset": d.name(), "reason": "recent", "nextAt": next }));
                        continue;
                    }
                    if st.inflight.contains_key(&key) {
                        st.asks.note(d.name(), Answered::Shared, now);
                        skipped.push(json!({ "clusterId": id, "dataset": d.name(), "reason": "on_its_way" }));
                        continue;
                    }
                    let rl = (user.clone(), id.clone(), *d);
                    if st.refresh_rl.contains_key(&rl) {
                        skipped.push(json!({ "clusterId": id, "dataset": d.name(), "reason": "rate_limited" }));
                        continue;
                    }
                    st.refresh_rl.insert(rl, now);
                    // Watched under the running mode: in hybrid or on-demand a Refresh is
                    // what keeps a background dataset coming for the watch window.
                    if cfg.effective_class(*d, known) == Class::OnDemand {
                        st.watched.insert((id.clone(), *d), now);
                    }
                    st.request((id.clone(), *d), now);
                    queued += 1;
                }
            }
        }
        self.fleet.wake.notify_one();
        json!({ "ok": true, "queued": queued, "skipped": skipped, "running": self.fleet_enabled() })
    }

    /* ------------------------------------ policy ------------------------------------ */

    fn policy_reply(&self, saved: Option<Result<(), String>>) -> Value {
        // As it runs: config.txt's values over the stored ones, and which fields it locks.
        let (pol, locked) = self.fleet.policy.read().clone().with_managed(crate::settings::get());
        let managed: Map<String, Value> = policy::managed_fields().into_iter()
            .filter(|(f, _)| locked.contains(f)).map(|(f, k)| (f, json!(k))).collect();
        let cfg = self.fleet.cfg.read().clone();
        let known = self.all_specs().len();
        let effective: Map<String, Value> = ALL.iter()
            .map(|d| (d.name().to_string(), json!(cfg.effective_class(*d, known))))
            .collect();
        let mut out = json!({
            "ok": true,
            "policy": pol,
            "defaults": Policy::shipped(),
            "effective": effective,
            "resolvedMode": cfg.resolved_mode(known).as_str(),
            // Whether a file holds it (the server's path stays on the server: a user may read this).
            "stored": self.fleet.policy_path.as_ref().is_some_and(|p| p.exists()),
            "warning": self.fleet.policy_warning,
            "running": self.fleet_enabled(),
            // The gate's limits, which the poller's share above can never exceed.
            "gate": self.request_config().limits,
            // Set on the server, it decides "all clusters at once" for the shipped policy and
            // for a saved one that leaves it out; null when it is not set.
            "pollConcurrencyEnv": policy::poll_concurrency_env(),
            // Fields config.txt locks, by name, with the key: "managed by config.txt".
            "managed": managed,
            // Duplicate requests: the kinds a person types, never held (not editable).
            "gapExempt": policy::GAP_EXEMPT.iter().map(|(p, label)| json!({ "purpose": p, "label": label })).collect::<Vec<_>>(),
            "gapBounds": { "min": policy::GAP_BOUNDS.0, "max": policy::GAP_BOUNDS.1 },
            "playBounds": policy::PLAY_FIELDS.iter().map(|(f, lo, hi, _)| (f.to_string(), json!({ "min": lo, "max": hi }))).collect::<Map<String, Value>>(),
        });
        match saved {
            Some(Ok(())) => { out["saved"] = json!(true); }
            Some(Err(e)) => { out["saved"] = json!(false); out["warning"] = json!(e); }
            None => {}
        }
        out
    }

    /// `POLICY_GET` and `POLICY_SET {policy}`. A set is validated, bounded, written to
    /// `policy.json` and applied to the scheduler at once — everything but the emergency stop,
    /// which only `POLICY_PAUSE` / `POLICY_RESUME` change; without a data dir (the portable
    /// build before a config is chosen) it is applied for this run and said so.
    pub(crate) fn policy_msg(&self, t: &str, msg: &Value, caller: Option<&Caller>) -> Value {
        if t == "POLICY_GET" {
            return self.policy_reply(None);
        }
        let incoming = msg.get("policy").cloned().unwrap_or(Value::Null);
        if !incoming.is_object() {
            return json!({ "ok": false, "kind": "bad_request", "message": "policy must be an object" });
        }
        let (pol, saved) = match self.policy_apply(incoming) {
            Ok(x) => x,
            Err(refusal) => return refusal,
        };
        tracing::info!(
            target: "audit",
            user = caller.map(|c| c.name.as_str()).unwrap_or(""),
            mode = pol.mode.as_str(), paused_all = pol.paused.all, paused_until = pol.paused.until,
            per_cluster = pol.concurrency.per_cluster, global = pol.concurrency.global,
            min_gap_sec = pol.min_gap_sec, play = ?pol.play,
            saved = saved.is_ok(),
            "request policy changed"
        );
        self.fleet.wake.notify_one();
        self.policy_reply(Some(saved))
    }

    /// Make `incoming` the policy: the rule `POLICY_SET` and a backup's restore share. The
    /// policy as applied and whether the file took it, or the refusal to answer with.
    pub(crate) fn policy_apply(&self, incoming: Value) -> Result<(Policy, Result<(), String>), Value> {
        // A field config.txt locks is config.txt's: sent with its value it is accepted, with
        // another it is refused (and nothing else is applied either).
        let current = self.fleet.policy.read().clone();
        if let Err(e) = Policy::check_managed(&incoming, &current, crate::settings::get()) {
            return Err(json!({ "ok": false, "kind": "managed", "message": e }));
        }
        let pol: Policy = match serde_json::from_value(incoming) {
            Ok(p) => p,
            Err(e) => return Err(json!({ "ok": false, "kind": "bad_request", "message": format!("policy: {e}") })),
        };
        let mut pol = pol.normalised();
        // The emergency stop is not POLICY_SET's: it has its own messages (POLICY_PAUSE,
        // POLICY_RESUME). Whatever `paused` the payload carries is ignored and the stop in
        // force is kept as it is — so a Config › Requests form opened before somebody began a
        // stop can never lift it on Save, and no payload begins, lengthens or shortens one.
        // Set under the write lock, so a stop begun meanwhile is not lost either.
        {
            let mut cur = self.fleet.policy.write();
            pol.paused = cur.paused.clone();
            // What config.txt locks keeps its stored value on disk (see `keep_stored`).
            let (_, locked) = pol.clone().with_managed(crate::settings::get());
            pol = pol.keep_stored(&cur, &locked);
            *cur = pol.clone();
        }
        let saved = match &self.fleet.policy_path {
            Some(p) => pol.save(p),
            None => Err("no data directory: the policy applies to this run only".to_string()),
        };
        *self.fleet.cfg.write() = Config::from_policy(&pol);
        Ok((pol, saved))
    }

    /// `POLICY_PAUSE {minutes}` and `POLICY_RESUME`: the emergency stop begun or ended, and
    /// nothing else in the policy touched. An operator's (auth::required_role), where
    /// `POLICY_SET` stays an administrator's (and ignores `paused`): the stop is day-to-day
    /// fleet work, the budgets, the mode and the intervals are not. The length is one of `STOP_MINUTES`, refused
    /// otherwise; a stop asked for while one holds keeps the one in force (`Paused::stamped`),
    /// so nobody extends a stop by asking again. A message that carries
    /// a `policy` is refused rather than half-applied. Answered like POLICY_SET.
    pub(crate) fn policy_pause_msg(&self, t: &str, msg: &Value, caller: Option<&Caller>) -> Value {
        if let Err(why) = policy::may_stop(caller) {
            return json!({ "ok": false, "kind": "forbidden", "message": why });
        }
        if msg.get("policy").is_some() {
            return json!({ "ok": false, "kind": "bad_request",
                           "message": format!("{t} begins or ends the emergency stop and nothing else; the rest of the policy is POLICY_SET's") });
        }
        let ask = if t == "POLICY_PAUSE" {
            match msg.get("minutes").and_then(Value::as_u64).filter(|m| policy::STOP_MINUTES.contains(m)) {
                Some(minutes) => policy::Paused { all: true, minutes, ..Default::default() },
                None => return json!({ "ok": false, "kind": "bad_request", "message": "minutes must be 15, 30 or 60" }),
            }
        } else {
            policy::Paused::default()
        };
        let who = caller.map(|c| c.name.as_str()).unwrap_or("");
        let now = now_ms();
        // Read, change and put back under one lock: a POLICY_SET landing meanwhile is not lost.
        let (pol, before) = {
            let mut cur = self.fleet.policy.write();
            let before = cur.paused.clone();
            cur.paused = ask.stamped(&before, who, now);
            (cur.clone(), before)
        };
        let saved = match &self.fleet.policy_path {
            Some(p) => pol.save(p),
            None => Err("no data directory: the policy applies to this run only".to_string()),
        };
        *self.fleet.cfg.write() = Config::from_policy(&pol);
        let what = match (before.active(now), pol.paused.active(now)) {
            (false, true) => "emergency stop begun",
            (true, true) => "emergency stop already in force; kept",
            (true, false) => "emergency stop ended",
            (false, false) => "emergency stop not in force; nothing to end",
        };
        tracing::info!(
            target: "audit",
            user = caller.map(|c| c.name.as_str()).unwrap_or(""),
            action = t, minutes = pol.paused.minutes, paused_all = pol.paused.all,
            paused_until = pol.paused.until, paused_by = pol.paused.by.as_str(),
            saved = saved.is_ok(),
            "{}", what
        );
        self.fleet.wake.notify_one();
        self.policy_reply(Some(saved))
    }

    /* ------------------------------------ events ------------------------------------ */

    pub(crate) fn events_ticket_msg(&self, caller: Option<Caller>, reauth: Reauth) -> Value {
        self.fleet_touch();
        let t = self.fleet.tickets.issue(EventsOwner { caller, reauth });
        json!({ "ok": true, "ticket": t, "expiresInSec": events::TICKET_TTL.as_secs(),
                "path": format!("/events?ticket={t}") })
    }

    /// The owner of a ticket, once.
    pub fn redeem_events_ticket(&self, ticket: &str) -> Option<EventsOwner> {
        self.fleet.tickets.redeem(ticket)
    }

    /// Who the stream's owner is now: `None` when they no longer are anybody (signed out,
    /// timed out, token revoked, account removed), so the stream must close. A role or
    /// scope that changed takes effect here.
    pub fn events_revalidate(&self, owner: &EventsOwner) -> Option<Option<Caller>> {
        if !self.edition().uses_accounts() {
            return Some(None);
        }
        let c = match &owner.reauth {
            Reauth::Session(t) => self.sessions.peek(t).and_then(|s| self.caller_from_session(s)),
            Reauth::Token(secret) => self.caller_for_token(secret),
            // The stream has no headers to read again: it lasts as long as the proxy keeps
            // vouching for the name on ordinary requests, then the page must reconnect.
            Reauth::Proxy(name) => self.caller_for_proxy_user(name).filter(|_| self.proxy_vouch_fresh(name, crate::auth::now())),
            Reauth::None => None,
        }?;
        if c.must_change {
            return None;
        }
        Some(Some(c))
    }

    pub fn fleet_subscribe(&self) -> broadcast::Receiver<FleetEvent> {
        self.fleet.events.subscribe()
    }

    /// Whether this caller may be told about this event: their cluster, and for a guest
    /// only the datasets a guest may read.
    pub fn fleet_event_visible(&self, caller: Option<&Caller>, ev: &FleetEvent) -> bool {
        if is_guest(caller) && ev.dataset.is_some_and(|d| !d.guest_may_read()) {
            return false;
        }
        let Some(spec) = self.spec_for(&ev.cluster_id) else { return false };
        caller.is_none_or(|c| c.sees_cluster(&spec.id, &spec.zabbix_groups))
    }
}
