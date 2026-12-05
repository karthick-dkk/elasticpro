//! The core's half: the `VOLUME_*` messages, the runs, and the timer.
//!
//! The timer exists only where `Edition::schedules()` — the hosted daemon, the one edition
//! still running when nobody is looking — and is started by the bridge binary, never by
//! `Core::new`, so the desktop app and the tests have none. Desktop asks for a run from
//! Indices › Summary when the last one is older than today's volume window.
//!
//! A run only reads (`_cat`, `_field_caps`, `_search`), so it works under read-only and
//! needs no write gate. It does take the other two the poller takes: the emergency stop
//! (nothing is sent; the timer tries again next tick) and an unreachable cluster (left
//! alone until the health probe says it is back).

use super::backfill;
use super::shared;
use super::collect::{self, Indices, RowResolution, Split};
use super::derive::{self, Totals};
use super::schedule::{self, day_key, month_key, parse_day};
use super::settings::{self, Layers, Source, VolumeSettings};
use super::store::{ClusterState, Store};
use super::{LayoutTable, RunState, FIELD_KEYS, LAYOUT_TABLES, RUN_EVERY_MS};
use crate::auth::Caller;
use crate::bridge::Core;
use crate::jobs::windows::{self, Job, Phase};
use chrono::{Duration, NaiveDate, NaiveDateTime};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::sync::Arc;

/// The timer's run of one cluster (0.3.103, windows 0.3.105): the volume window's session it is
/// for (`YYYY-MM-DD`, what `lastScheduledDay` becomes when it succeeds), the key its tries are
/// kept under (`jobs::windows::Phase::key`: the retry window has tries of its own), whether it is
/// the retry window's — only days that may be final now, no backfill — whether it goes though
/// its cluster is still busy (its 4 h wait over, `schedule::BUSY_WAIT_CAP_MS`), and when its window
/// closes (epoch ms): a run still going then stops at its next safe point, deferred.
#[derive(Clone, Debug)]
pub(crate) struct Scheduled {
    pub day: String,
    pub tries_key: String,
    pub retry: bool,
    pub forced: bool,
    /// The retry window's run: the days it searches (`schedule::retry_days`); `None` for the volume
    /// window's run.
    pub days: Option<Vec<NaiveDate>>,
    /// The window's close on the process clock: the run stops there (`windows::WINDOW_CLOSED`).
    pub until: Option<i64>,
    /// The same close on the tick's clock, which the session's retry times are on.
    pub closes_at: Option<i64>,
}

fn now_ms() -> i64 {
    crate::fleet::now_ms() as i64
}

fn bad(kind: &str, message: impl Into<String>) -> Value {
    json!({ "ok": false, "kind": kind, "message": message.into() })
}

fn no_store() -> Value {
    bad("no_store", "this core keeps no files (no data directory), so it keeps no volume record")
}

/// What a config file that is there but cannot be used is answered with. Nothing is
/// collected under built-in settings in its place: those may count other fields, keep
/// fewer months (and prune the rest) or run at another hour than the file says.
fn config_unreadable(e: &str) -> Value {
    bad("config_unreadable", e)
}

/// Why a run ended at the emergency stop before it sent anything.
const STOP_BEFORE: &str = "the emergency stop is on: nothing was sent";

/// Settings as resolved for one request, with where they came from.
pub(crate) struct Resolved {
    pub settings: VolumeSettings,
    managed: Vec<&'static str>,
    pub source: Source,
    overrides: Vec<String>,
}

/// How `volume_collect` is to run: who it says it is in the request log, which days (all
/// that are unfinished, or a report's period), when to stop and whom to tell how far it got.
pub(crate) struct CollectOpts<'a> {
    pub origin: &'static str,
    pub period: Option<(NaiveDate, NaiveDate)>,
    /// Asked between days: `Some(reason)` ends the collection there.
    pub stop: &'a (dyn Fn() -> Option<String> + Send + Sync),
    pub progress: &'a (dyn Fn(u64, u64) + Send + Sync),
    /// The settings are ones the record may be pruned by (`Core::volume_prunes`). Even then
    /// months go only after a run that finished without an error.
    pub prune: bool,
    /// The retry window's run (docs/JOBS.md "Windows"): only these days are searched
    /// (`schedule::retry_days`), never a backfill day, and the backfill's status is left as it is.
    pub retry_days: Option<Vec<NaiveDate>>,
    /// The quiet-hour backfill's run (docs/JOBS.md "Quiet hours"): the backfill only — none of the
    /// run's own days — with this many days of the window's backfill budget left.
    pub backfill_only: Option<u32>,
    /// A day that ended less than this ago is searched but left not final (a later run makes it
    /// final): a run moved into a heavy-job window too close to UTC midnight. Never less than
    /// `schedule::FINAL_AFTER_MS`, the usual rule.
    pub final_margin_ms: u64,
}

/// What one collection did.
#[derive(Debug, Default)]
pub(crate) struct Collected {
    pub searched: u64,
    pub total: u64,
    /// The first thing that went wrong (a request, a day), as the status shows it.
    pub error: Option<String>,
    /// Why it stopped early, when `stop` said so.
    pub interrupted: Option<String>,
    /// The days this collection changed in the record (`YYYY-MM-DD`): what the history store
    /// is sent (`history_store::history_volume_changed`).
    pub changed_days: std::collections::BTreeSet<String>,
    /// What the backfill found and did (docs/VOLUME.md "Backfill"): a daily run's, while it is on.
    pub backfill: Option<backfill::Status>,
    /// The run's own days (not the backfill's) it did not get to: `Some(0)` once they were all
    /// searched, `None` when it stopped before it knew them.
    pub own_left: Option<u64>,
    /// The first real error (a request, a day, a split not counted) when the stop or the window's
    /// close came after it: `error` then says both, and this keeps the first apart, so a cut run
    /// is never taken for a clean one (review 2026-12-04).
    pub failed_before_stop: Option<String>,
}

impl Collected {
    /// The stop (or the window's close) came after `done` of `total` days: said, and the first
    /// error before it kept — in `error`, ahead of the stop's words, and apart in
    /// `failed_before_stop`.
    fn stopped_after(&mut self, reason: String, done: u64, total: u64) {
        let stop = format!("{reason} after {done} of {total} days");
        self.failed_before_stop = self.error.take();
        self.error = Some(match &self.failed_before_stop {
            Some(first) => format!("{first}; {stop}"),
            None => stop,
        });
        self.interrupted = Some(reason);
    }

    /// Its window closed during the backfill, the run's own days all read and no error before
    /// the close: the session's run is done, only the backfill is left for the next window.
    fn backfill_cut(&self) -> bool {
        self.interrupted.as_deref() == Some(crate::jobs::windows::WINDOW_CLOSED) && self.own_left == Some(0) && self.failed_before_stop.is_none()
    }

    /// The stop (or the window's close) came before `what` answered: said, and the first error
    /// before it kept as `stopped_after` keeps it (review round 4) — never overwritten, so a run
    /// with no own day left is not taken for a clean backfill cut.
    fn stopped_before(&mut self, reason: String, what: &str) {
        let stop = format!("{reason} before {what} answered");
        self.failed_before_stop = self.error.take();
        self.error = Some(match &self.failed_before_stop {
            Some(first) => format!("{first}; {stop}"),
            None => stop,
        });
        self.interrupted = Some(reason);
    }
}

/// The daily run's next time and, without one, why — from the clusters the caller sees only
/// (`seen`: name, next time, note; security review 2026-12-04): the earliest of their times; with
/// none, one note "(every cluster)" only when every one of them says the same — "(all N clusters
/// you see)" for a caller who sees only some (`limited`), never a claim about the rest — otherwise
/// each one's own by name ("prod: …; edge: …"). A caller who sees no cluster: no time, and a note
/// that names none.
pub(crate) fn next_run_summary(seen: Vec<(String, Option<i64>, Option<String>)>, limited: bool) -> (Option<i64>, Option<String>) {
    if seen.is_empty() {
        return (None, limited.then(|| "no cluster you can see is collected".to_string()));
    }
    if let Some(t) = seen.iter().filter_map(|(_, t, _)| *t).min() {
        return (Some(t), None);
    }
    let first = seen[0].2.clone();
    if first.is_some() && seen.iter().all(|(_, _, n)| *n == first) {
        let k = seen.len();
        return (None, first.map(|n| match (k, limited) {
            (1, _) => n,
            (_, false) => format!("{n} (every cluster)"),
            (_, true) => format!("{n} (all {k} clusters you see)"),
        }));
    }
    let named: Vec<String> = seen.into_iter().filter_map(|(name, _, n)| n.map(|n| format!("{name}: {n}"))).collect();
    (None, (!named.is_empty()).then(|| named.join("; ")))
}

/// The run log's words for the quiet-hour backfill's run.
pub(crate) const QUIET_RUN_NOTE: &str = "the backfill's run at this cluster's quietest hour, the rest of the window's budget";

/// A run of the daily job that is not the session's own: the backfill moved to the cluster's
/// quietest hour, which stops at its volume window's close with what is left of the budget.
#[derive(Clone, Copy, Debug)]
pub(crate) struct QuietRun {
    pub until: i64,
    pub budget: u32,
}

/// A request a person asked for (the field check, the pattern preview): their class and
/// their name in the request log, not the timer's.
fn person_asked(mut r: crate::http::EsRequest, origin: &str, caller: Option<&Caller>) -> crate::http::EsRequest {
    r.class = crate::gate::Class::Interactive;
    r.origin = Some(origin.into());
    r.user = caller.map(|c| c.name.clone());
    r.timeout_ms = Some(30_000);
    r
}

/// The pattern preview's figures from a `_cat/indices?h=index` answer: how many indices
/// the pattern matches, how many count by the date in their name and how many are split by
/// time, with the first of each by name. Matching nothing is an answer, not a failure.
pub(crate) fn pattern_preview(rows: &Value, ind: &Indices) -> Value {
    let mut names: Vec<&str> = rows.as_array().into_iter().flatten().filter_map(|r| r.get("index").and_then(Value::as_str)).collect();
    names.sort_unstable();
    names.dedup();
    let (mut dated, mut split): (Vec<&str>, Vec<&str>) = (vec![], vec![]);
    for n in &names {
        match ind.place(n) {
            collect::Placement::Dated(..) => dated.push(n),
            collect::Placement::TimeSplit(_) => split.push(n),
            collect::Placement::Skipped => {}
        }
    }
    json!({ "ok": true, "matched": names.len(), "dated": dated.len(), "undated": split.len(),
            "datedExample": dated.first(), "undatedExample": split.first() })
}

fn int_arg(msg: &Value, key: &str, default: u64, lo: u64, hi: u64) -> u64 {
    msg.get(key).and_then(Value::as_u64).unwrap_or(default).clamp(lo, hi)
}

/// The Daily view's figures on `today`: rows, totals and sources over the `days` shown,
/// and the cards. The record is read from as far back as either needs — a row's average
/// reaches `avg_days` before the window, a card may reach to the first of the month or 30
/// days back (`derive::cards_from`) — so a short window does not shrink a card.
#[cfg(test)]
pub(crate) fn daily_view(store: &Store, id: &str, s: &VolumeSettings, days: i64, avg_days: u32, source: Option<&str>, today: NaiveDate) -> Value {
    daily_view_with(store, id, s, days, avg_days, source, today, vec![])
}

/// The first day the Daily view reads on `today`: its window, the rows' averages before it
/// and the cards (`daily_view`).
pub(crate) fn daily_reads_from(today: NaiveDate, days: i64, avg_days: u32) -> NaiveDate {
    let from = today - Duration::days(days - 1);
    (from - Duration::days(avg_days as i64)).min(derive::cards_from(today, avg_days))
}

/// `daily_view`, with days read back from the history store for what the local record does
/// not hold (`from_store`): a local day always wins, and a row from the store says
/// `source: "history"`. One definition of every figure either way — the same `derive`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn daily_view_with(store: &Store, id: &str, s: &VolumeSettings, days: i64, avg_days: u32, source: Option<&str>, today: NaiveDate,
                              from_store: Vec<super::Day>) -> Value {
    let from = today - Duration::days(days - 1);
    let hist_from = daily_reads_from(today, days, avg_days);
    let mut kept = store.days_between(id, hist_from, today);
    let local: std::collections::BTreeSet<String> = kept.iter().map(|d| d.day.clone()).collect();
    let mut stored = std::collections::BTreeSet::new();
    for d in from_store {
        if !local.contains(&d.day) && parse_day(&d.day).is_some_and(|x| x >= hist_from && x <= today) && stored.insert(d.day.clone()) {
            kept.push(d);
        }
    }
    kept.sort_by(|a, b| a.day.cmp(&b.day));
    let history = derive::history(&kept, source);
    let window: Vec<&super::Day> = kept.iter().filter(|d| parse_day(&d.day).is_some_and(|x| x >= from)).collect();
    let sources: std::collections::BTreeSet<String> = window.iter().flat_map(|d| d.sources.keys().cloned()).collect();
    let shown: Vec<(&super::Day, Totals)> = window.iter().filter_map(|d| Some((*d, Totals::of(d, source)?))).collect();
    let rows: Vec<Value> = shown.iter()
        .map(|(d, t)| {
            let mut row = derive::daily_row(d, t, &history, avg_days, s.size_basis, source);
            if stored.contains(&d.day) {
                row["source"] = json!("history");
            }
            row
        })
        .collect();
    let totals = derive::window_totals(&shown.iter().map(|(_, t)| t).collect::<Vec<_>>());
    let today_at = window.iter().find(|d| d.day == day_key(today)).map(|d| d.totals_at);
    json!({
        "cards": derive::cards(&history, today, avg_days, s.size_basis, today_at),
        "days": rows, "totals": totals, "sources": sources, "source": source, "topAvailable": source.is_none(),
        "window": { "from": day_key(from), "to": day_key(today), "days": days, "avgDays": avg_days },
    })
}

/// The month files a collection refreshes, oldest first: a report's period's months, or
/// every month kept on disk (`kept`) and every month the listing or the time split has a
/// day in; none older than `oldest` (`YYYY-MM`, the first month `keepMonths` keeps).
pub(crate) fn months_to_refresh(kept: impl FnOnce() -> Vec<String>, listing: &collect::Listing, split: &Split,
                                period: Option<(NaiveDate, NaiveDate)>, oldest: &str) -> Vec<String> {
    let mut months: Vec<String> = match period {
        Some((from, to)) => schedule::months_between(from, to),
        None => {
            let mut m = kept();
            m.extend(listing.days.keys().chain(split.days()).map(|d| month_key(*d)));
            m
        }
    };
    months.sort();
    months.dedup();
    months.retain(|m| m.as_str() >= oldest);
    months
}

impl Core {
    /* ------------------------------------ settings ------------------------------------ */

    /// The clusters file, when this core has one (hosted: ELASTICPRO_CONFIG). `Ok(None)`:
    /// there is no config file at all, and the settings are the message's (desktop) or
    /// built-in. `Err`: there is one and it cannot be read or parsed — then nothing is
    /// collected (docs/VOLUME.md "Collection"), the run is tried again next tick, and the
    /// reason is the cluster's `lastError`.
    pub(crate) async fn volume_config(&self) -> Result<Option<Value>, String> {
        if !self.has_config_file() {
            return Ok(None);
        }
        self.read_config_file().await.map(Some).map_err(|e| {
            format!("the config file could not be read: {}", e.get("message").and_then(Value::as_str).unwrap_or("unknown error"))
        })
    }

    /// Whether a run under these settings may prune the record: settings from the config
    /// file, from a desktop message, or built-in on a core that has no file to read them
    /// from (hosted without ELASTICPRO_CONFIG). A desktop request that carried no settings
    /// resolves to built-in too, and its `keepMonths` is nobody's decision.
    pub(crate) fn volume_prunes(&self, r: &Resolved) -> bool {
        match r.source {
            Source::File | Source::Message => true,
            Source::Builtin => self.edition() == crate::auth::Edition::Hosted && !self.has_config_file(),
        }
    }

    /// The settings for one cluster (or the defaults), from the config file when there is
    /// one, else from the message's `volume`, else built-in; config.txt over all of them.
    ///
    /// The message's `volume` counts only on the desktop editions. On hosted the settings
    /// are the config file's — which an admin edits — and a request from anybody else must
    /// not be able to say what the timer's next run counts.
    ///
    /// A message about one cluster (`clusterId`, or `clusterIds` naming only it) carries
    /// that cluster's override as `volume.cluster`; one about several carries each one's as
    /// `volume.clusters[id]` (`settings::layers_from_message`).
    pub(crate) fn volume_resolve(&self, raw: Option<&Value>, cluster: Option<&str>, msg: Option<&Value>) -> Resolved {
        let from_msg = msg.filter(|_| self.edition() != crate::auth::Edition::Hosted)
            .and_then(|m| m.get("volume")).filter(|v| v.is_object());
        let own = cluster.is_some_and(|id| msg.is_some_and(|m| {
            m.get("clusterId").and_then(Value::as_str) == Some(id)
                || m.get("clusterIds").and_then(Value::as_array).is_some_and(|a| a.len() == 1 && a[0].as_str() == Some(id))
        }));
        let (layers, source, overrides) = match (raw, from_msg) {
            (Some(raw), _) => (settings::layers_from_config(raw, cluster), Source::File, settings::override_ids(raw)),
            (None, Some(v)) => (settings::layers_from_message(v, cluster, own), Source::Message, settings::message_override_ids(v)),
            (None, None) => (Layers::default(), Source::Builtin, vec![]),
        };
        let (settings, managed) = settings::resolve(&layers, crate::settings::get());
        Resolved { settings, managed, source, overrides }
    }

    /* ------------------------------------- status ------------------------------------- */

    fn volume_run_state(&self, id: &str) -> RunState {
        // Role core: the collection runs in the report worker, whose heartbeat lists it.
        if self.role == crate::worker::Role::Core {
            let st = self.data_dir().and_then(|d| crate::health::WorkerStatus::read(d).ok().flatten());
            return st.and_then(|s| s.collection.into_iter().find(|c| c.kind == "volume" && c.cluster_id == id))
                .map(|c| RunState { running: true, done: c.progress.done, total: c.progress.total, asked_at: None })
                .unwrap_or_default();
        }
        self.volume.runs.lock().get(id).cloned().unwrap_or_default()
    }

    /// When a cluster's scheduled run is next, epoch ms; `None` off hosted. One definition, for
    /// VOLUME_SETTINGS and JOBS_LIST: its place in the next window it would run in
    /// (`jobs::windows::next_run`) — the volume window, or the retry window when its run there did
    /// not succeed or left a day that will be final by then — never a time outside them.
    ///
    /// And as the tick will judge it then (review, 2026-12-04): a cluster confirmed down has no
    /// time — "skipped: unreachable since …"; outside its heavy-job hours the time moves to when
    /// they open inside that window, else to the next window they meet; a busy cluster keeps its
    /// time and says it runs when it eases. `(time, note)`.
    pub(crate) fn volume_next_run(&self, id: &str, st: &ClusterState, members: &[crate::jobs::spread::Member]) -> (Option<i64>, Option<String>) {
        use crate::jobs::windows;
        if !self.edition().schedules() {
            return (None, None);
        }
        let now_ms = crate::fleet::now_ms();
        if let Some(since) = self.cluster_unreachable_since(id) {
            return (None, Some(format!("skipped: {}", crate::jobs::unreachable_text(since, now_ms))));
        }
        let win = self.job_windows();
        let local = schedule::local_now();
        let last = st.last_scheduled_day.as_deref().and_then(parse_day);
        let done = |session: NaiveDate| last.is_some_and(|l| l >= session);
        let wants_retry = |session: NaiveDate, at: NaiveDateTime| {
            st.retried.as_deref() != Some(day_key(session).as_str())
                && (!done(session) || schedule::local_to_ms(at).is_some_and(|ms| !schedule::retry_wanted(&st.not_final, ms).is_empty()))
        };
        // A failed try's own retry time (0.3.103), for the session it is for.
        let key = win.phase(windows::Job::Volume, local).key();
        let retry_at = st.day_tries.as_ref().filter(|t| t.tries > 0 && Some(&t.day) == key.as_ref()).and_then(|t| t.retry_at)
            .and_then(chrono::DateTime::from_timestamp_millis)
            .map(|t| t.with_timezone(&chrono::Local).naive_local());
        let mut next = windows::next_run(&win, windows::Job::Volume, local, members, id, &done, &wants_retry, retry_at);
        if let Some(h) = self.collection_for(id).heavy_hours {
            // A fortnight of windows at most: hours that never meet a window give no time.
            let mut found = false;
            for _ in 0..28 {
                if h.open_at(next) {
                    found = true;
                    break;
                }
                let closes = match win.phase(windows::Job::Volume, next) {
                    Phase::Main { closes, .. } | Phase::Retry { closes, .. } => closes,
                    Phase::Closed => next,
                };
                let open = h.next_open(next);
                if open < closes {
                    next = open;
                    found = true;
                    break;
                }
                next = windows::next_run(&win, windows::Job::Volume, closes, members, id, &done, &wants_retry, None);
            }
            if !found {
                return (None, Some(format!("not collected: its heavy-job hours ({}) never meet a collection window", h.text())));
            }
        }
        let note = self.cluster_busy(id).map(|b| format!("busy: {}; runs when it eases, inside its window", b.reason));
        (schedule::local_to_ms(next), note)
    }

    /// Every cluster, as `jobs::spread` places them: the one list the timers and the pages'
    /// "next run" are worked out from.
    pub(crate) fn spread_members(&self) -> Vec<crate::jobs::spread::Member> {
        self.all_specs().iter().map(|s| crate::jobs::spread::Member::new(&s.id, s.via.as_deref())).collect()
    }

    /// The earliest next scheduled run of the clusters the caller sees (`sees`); `Ok(None)` when
    /// there is none (no data directory, no cluster, off hosted). `Err` when the config file
    /// cannot be read. `limited`: the caller sees only some clusters. Nothing about a cluster the
    /// caller does not see goes into the time or the note (`next_run_summary`).
    pub(crate) async fn volume_next_run_any(&self, sees: impl Fn(&str) -> bool, limited: bool) -> Result<(Option<i64>, Option<String>), String> {
        let Some(store) = &self.volume.store else { return Ok((None, None)) };
        // A config file that cannot be read runs nothing: no time, and why.
        self.volume_config().await?;
        let members = self.spread_members();
        let seen: Vec<(String, Option<i64>, Option<String>)> = self.all_specs().iter().filter(|spec| sees(&spec.id))
            .map(|spec| {
                let (t, n) = self.volume_next_run(&spec.id, &store.read_state(&spec.id), &members);
                (self.cluster_name(&spec.id), t, n)
            }).collect();
        Ok(next_run_summary(seen, limited))
    }

    fn volume_status(&self, id: &str, st: &ClusterState) -> Value {
        let run = self.volume_run_state(id);
        let (next, next_note) = self.volume_next_run(id, st, &self.spread_members());
        let win = self.job_windows();
        json!({
            "lastRunAt": st.last_run_at,
            "nextRunAt": next,
            "nextRunNote": next_note,
            "running": run.running,
            "progress": run.running.then(|| json!({ "done": run.done, "total": run.total })),
            "lastError": st.last_error,
            // When the timer collects (docs/JOBS.md "Windows"); `collectAt` is retired (0.3.105).
            "window": win.volume.text(),
            "retryWindow": win.retry.text(),
            "backfill": st.backfill,
        })
    }

    /// The health check cannot reach it (the worker: as the core last published it).
    pub(crate) fn volume_unreachable(&self, id: &str) -> bool {
        self.cluster_unreachable_since(id).is_some()
    }

    pub(crate) fn volume_stopped(&self) -> bool {
        // The report worker holds no stop of its own: it reads the core's policy.json again
        // whenever the file changed (one stat), before every request and every page.
        self.fleet_policy_reload();
        self.fleet.cfg.read().stopped(crate::fleet::now_ms())
    }

    /* ------------------------------------- messages ------------------------------------- */

    /// Every `VOLUME_*` message. The gate has already checked the role and that a named
    /// cluster is the caller's (`gate_cluster`).
    pub(crate) async fn volume_msg(self: &Arc<Self>, t: &str, msg: &Value, caller: Option<&Caller>) -> Value {
        match t {
            "VOLUME_LAYOUT_GET" => return self.volume_layouts_get(),
            "VOLUME_LAYOUT_SET" => return self.volume_layouts_set(msg, caller),
            // Role core: collection is the report worker's (docs/WORKER.md); the gate has checked
            // the role and that every named cluster is the caller's.
            "VOLUME_RUN" if self.role == crate::worker::Role::Core => {
                if self.volume.store.is_none() {
                    return no_store();
                }
                return self.forward_to_worker(t, msg, caller).await;
            }
            "VOLUME_RUN" => return self.volume_run_msg(msg, caller).await,
            "VOLUME_PATTERN_CHECK" => return self.volume_pattern_check(msg, caller).await,
            "VOLUME_MONTHLY_ALL" => return self.volume_monthly_all(msg, caller).await,
            _ => {}
        }
        // A config file that cannot be read: the record is still shown (under built-in
        // settings, saying so in `configError`), but nothing asks a cluster under them.
        let (raw, config_error) = match self.volume_config().await {
            Ok(raw) => (raw, None),
            Err(e) => (None, Some(e)),
        };
        let id = msg.get("clusterId").and_then(Value::as_str).filter(|s| !s.is_empty());
        let mut out = if t == "VOLUME_SETTINGS" {
            let r = self.volume_resolve(raw.as_ref(), id, Some(msg));
            let visible = self.visible_ids(caller);
            let overrides: Vec<String> = r.overrides.into_iter().filter(|o| visible.as_ref().is_none_or(|v| v.contains(o))).collect();
            // Which of indexPattern / the legacy indexFormat is in force, beside the settings
            // that carry it too, so the page can say so without reading the settings' shape.
            json!({ "ok": true, "clusterId": id, "patternSource": r.settings.pattern_source, "settings": r.settings,
                    "managed": r.managed, "source": r.source.as_str(), "overrides": overrides,
                    // When the timer collects (docs/JOBS.md "Windows"): `collectAt` no longer does (0.3.105).
                    "windows": self.job_windows().view() })
        } else {
            let Some(id) = id else { return bad("bad_request", "clusterId is required") };
            if self.spec_for(id).is_none() {
                return bad("not_found", format!("no cluster {id:?}"));
            }
            let r = self.volume_resolve(raw.as_ref(), Some(id), Some(msg));
            // A display link never waits on the history store (docs/HISTORY.md "Reading back").
            let read_back = !caller.is_some_and(Caller::play_only);
            match t {
                "VOLUME_FIELDS_CHECK" => match &config_error {
                    Some(e) => return config_unreadable(e),
                    None => self.volume_fields_check(id, &r.settings, caller).await,
                },
                "VOLUME_DAILY" => self.volume_daily(id, &r.settings, msg, read_back).await,
                "VOLUME_MONTHLY" => self.volume_monthly(id, &r.settings, msg, read_back).await,
                "VOLUME_BREAKDOWN" => self.volume_breakdown(id, msg),
                _ => bad("bad_message", format!("Unknown message type {t:?}")),
            }
        };
        if let (Some(e), Some(o)) = (config_error, out.as_object_mut()) {
            if o.get("ok") == Some(&Value::Bool(true)) {
                o.insert("configError".into(), json!(e));
            }
        }
        out
    }

    async fn volume_fields_check(self: &Arc<Self>, id: &str, s: &VolumeSettings, caller: Option<&Caller>) -> Value {
        let ind = match Indices::from_settings(s) {
            Ok(i) => i,
            Err(e) => return bad("bad_settings", e),
        };
        // A person asked: their class and their name in the request log, not the timer's.
        let ask = |r: crate::http::EsRequest| person_asked(r, "volume-fields-check", caller);
        let cat = self.es_req(ask(collect::cat_request(id, &ind))).await;
        let Some(rows) = collect::cat_rows(&cat) else { return cat };
        let listing = collect::read_cat(&rows, &ind);
        let time = !listing.time_split.is_empty();
        let fc = self.es_req(ask(collect::field_caps_request(id, &ind, s, time))).await;
        if fc.get("ok").and_then(Value::as_bool) != Some(true) {
            return fc;
        }
        let fc = fc.get("json").unwrap_or(&Value::Null);
        let rows = collect::resolve_rows(fc, s);
        let (resolved, kind, note) = match (time, collect::resolve_time_field(fc, &s.time_field)) {
            (false, _) => (false, Value::Null, "no index is split by time: the time field is not used".to_string()),
            (true, Ok(t)) => (true, json!(t), "date".to_string()),
            (true, Err(why)) => (false, Value::Null, why),
        };
        json!({ "ok": true, "clusterId": id, "glob": ind.expr(),
                "patternSource": s.pattern_source, "dayFrom": s.day_from,
                "indices": { "match": listing.matched, "days": listing.days.len(), "skipped": listing.skipped,
                             "skippedCount": listing.skipped_count, "dated": listing.dated(),
                             "timeSplit": listing.time_split.len() },
                "timeField": { "field": s.time_field, "used": time, "resolved": resolved, "type": kind, "note": note },
                "rows": rows })
    }

    /// `VOLUME_PATTERN_CHECK {clusterId, indexPattern, dayFrom?}` (admin; the gate keeps a
    /// limited admin to their clusters): what a pattern would count on this cluster, before
    /// anybody saves it. One `_cat/indices` request, names only, as the person who asked.
    async fn volume_pattern_check(self: &Arc<Self>, msg: &Value, caller: Option<&Caller>) -> Value {
        let Some(id) = msg.get("clusterId").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            return bad("bad_request", "clusterId is required");
        };
        if self.spec_for(id).is_none() || !self.visible_ids(caller).is_none_or(|v| v.iter().any(|x| x == id)) {
            return bad("not_found", format!("no cluster {id:?}"));
        }
        let pattern = msg.get("indexPattern").and_then(Value::as_str).unwrap_or("");
        if let Some(why) = settings::index_pattern_problem(pattern) {
            return bad("bad_request", format!("indexPattern {why}"));
        }
        let day_from = match msg.get("dayFrom") {
            None | Some(Value::Null) => settings::DayFrom::Name,
            Some(v) => match v.as_str().and_then(settings::DayFrom::parse) {
                Some(d) => d,
                None => return bad("bad_request", "dayFrom must be name or time"),
            },
        };
        let Some(p) = collect::IndexPattern::new(pattern) else { return bad("bad_request", "indexPattern cannot be used") };
        let ind = Indices { naming: collect::Naming::Pattern(p), day_from, time_field: String::new() };
        let res = self.es_req(person_asked(collect::cat_names_request(id, &ind), "volume-pattern-check", caller)).await;
        let Some(rows) = collect::cat_rows(&res) else {
            let why = res.get("message").and_then(Value::as_str).filter(|m| !m.is_empty())
                .or_else(|| res.pointer("/json/error/reason").and_then(Value::as_str)).unwrap_or("the request failed");
            return json!({ "ok": false, "kind": res.get("kind").cloned().unwrap_or(json!("es_error")), "clusterId": id,
                           "message": format!("_cat/indices: {why}") });
        };
        let mut out = pattern_preview(&rows, &ind);
        out["clusterId"] = json!(id);
        out["indexPattern"] = json!(ind.expr());
        out["dayFrom"] = json!(day_from);
        out
    }

    /// `read_back`: whether days the local record does not hold may be asked of the history
    /// store. Never for a display link: a wall is not held up by a store that is down.
    async fn volume_daily(self: &Arc<Self>, id: &str, s: &VolumeSettings, msg: &Value, read_back: bool) -> Value {
        let Some(store) = &self.volume.store else { return no_store() };
        let days = int_arg(msg, "days", 30, 14, 400) as i64;
        let avg_days = int_arg(msg, "avgDays", derive::AVG_DAYS_DEFAULT as u64, 3, 180) as u32;
        let source = msg.get("source").and_then(Value::as_str).filter(|s| !s.is_empty());
        let today = schedule::utc_day(now_ms());
        // What the local record does not reach back to, from the history store (docs/HISTORY.md
        // "Reading back"): bounded, and only for days before the record starts.
        let missing = crate::history_store::missing_range(daily_reads_from(today, days, avg_days), today,
                                                          crate::history_store::oldest_local_day(store, id));
        let read = match missing.filter(|_| read_back) {
            Some((f, t)) => self.history_read_volume(&[id.to_string()], f, t, false).await,
            None => None,
        };
        let from_store = read.as_ref().and_then(|r| r.days.get(id).cloned()).unwrap_or_default();
        let mut out = daily_view_with(store, id, s, days, avg_days, source, today, from_store);
        out["history"] = read.as_ref().map(|r| r.json()).unwrap_or(Value::Null);
        let st = store.read_state(id);
        if let Some(o) = out.as_object_mut() {
            o.insert("ok".into(), json!(true));
            o.insert("clusterId".into(), json!(id));
            o.insert("settings".into(), json!(s));
            o.insert("status".into(), self.volume_status(id, &st));
            o.insert("skipped".into(), json!(st.skipped));
            o.insert("skippedCount".into(), json!(st.skipped_count));
            o.insert("matched".into(), json!(st.matched));
            o.insert("timeSplit".into(), json!(st.time_split));
            // The local record's newest day: a window with no row can then say the record ends
            // before it, rather than that nothing was ever recorded (unknown is not zero).
            let newest = store.months(id).iter().rev().find_map(|m| store.read_month(id, m).days.keys().next_back().cloned());
            o.insert("newestDay".into(), json!(newest));
        }
        out
    }

    /// The local record's months, newest last. The current month is worked out again from its
    /// **finished** days: the month so far is one rule everywhere (cards, mail, files, these
    /// rows), and today is never in it.
    fn month_rows(store: &Store, id: &str, st: &ClusterState, s: &VolumeSettings, months: usize, today: NaiveDate) -> Vec<Value> {
        let current = month_key(today);
        let kept: Vec<_> = st.months.values().filter(|m| m.month.as_str() <= current.as_str()).collect();
        let skip = kept.len().saturating_sub(months);
        kept.into_iter().skip(skip).map(|m| {
            // A summary made under an older rule of "final" is worked out again from its file.
            if m.month != current && m.rule >= derive::SUMMARY_RULE {
                return derive::month_row(m, s.size_basis, &current);
            }
            let mut days = store.read_month(id, &m.month).days;
            days.remove(&day_key(today));
            if days.is_empty() && m.month != current {
                return derive::month_row(m, s.size_basis, &current);
            }
            derive::month_row(&derive::month_summary(&m.month, &days), s.size_basis, &current)
        }).collect()
    }

    /// The months the store's days fall in, each merged **per day** with the local record's
    /// days of that month (a local day wins) and summarised by the same `derive` as a local
    /// month: so the month the local record starts in counts the store's earlier days too, and
    /// Monthly agrees with Daily. A month with no local day is `source: "history"`; one with
    /// both says how many of its days came from the store (`historyDays`). A month on or before
    /// the day a bounded read-back stopped at is `incomplete` (unknown is not zero).
    pub(crate) fn history_month_rows(store: &Store, id: &str, days: &[super::Day], s: &VolumeSettings, today: NaiveDate,
                                     incomplete_before: Option<NaiveDate>) -> Vec<Value> {
        let current = month_key(today);
        let mut by_month: BTreeMap<String, BTreeMap<String, super::Day>> = BTreeMap::new();
        for d in days {
            // Finished days only, as in `month_rows`.
            if let Some(date) = parse_day(&d.day).filter(|x| *x < today) {
                by_month.entry(month_key(date)).or_default().insert(d.day.clone(), d.clone());
            }
        }
        by_month.into_iter().filter_map(|(m, mut merged)| {
            let mut local = store.read_month(id, &m).days;
            local.remove(&day_key(today));
            let from_store = merged.keys().filter(|k| !local.contains_key(*k)).count();
            if from_store == 0 {
                return None;
            }
            let all_store = local.is_empty();
            merged.extend(local);
            let mut row = derive::month_row(&derive::month_summary(&m, &merged), s.size_basis, &current);
            if all_store {
                row["source"] = json!("history");
            } else {
                row["historyDays"] = json!(from_store);
            }
            let start = NaiveDate::parse_from_str(&format!("{m}-01"), "%Y-%m-%d").ok();
            if incomplete_before.zip(start).is_some_and(|(b, st)| st <= b) {
                row["incomplete"] = json!(true);
            }
            Some(row)
        }).collect()
    }

    /// Local month rows and the merged ones (`history_month_rows`, which replace a local row of
    /// the same month), the last `months` of them.
    fn merge_month_rows(local: Vec<Value>, merged: Vec<Value>, months: usize) -> Vec<Value> {
        let mut by: BTreeMap<String, Value> = BTreeMap::new();
        for r in local.into_iter().chain(merged) {
            if let Some(m) = r["month"].as_str() {
                by.insert(m.to_string(), r);
            }
        }
        let skip = by.len().saturating_sub(months);
        by.into_values().skip(skip).collect()
    }

    /// The range the store is asked for when the Monthly views show `months` months: from the
    /// first of the oldest month shown to the day before the first day the local record covers
    /// (`history_store::oldest_local_day`, the same definition as the Daily view's).
    fn monthly_missing(store: &Store, id: &str, today: NaiveDate, months: usize) -> Option<(NaiveDate, NaiveDate)> {
        let first = schedule::oldest_kept_month(today, months as u32);
        crate::history_store::missing_range(first, today, crate::history_store::oldest_local_day(store, id))
    }

    async fn volume_monthly(self: &Arc<Self>, id: &str, s: &VolumeSettings, msg: &Value, read_back: bool) -> Value {
        let Some(store) = &self.volume.store else { return no_store() };
        let months = int_arg(msg, "months", 13, 1, 36) as usize;
        let today = schedule::utc_day(now_ms());
        let st = store.read_state(id);
        let read = match Core::monthly_missing(store, id, today, months).filter(|_| read_back) {
            Some((f, t)) => self.history_read_volume(&[id.to_string()], f, t, true).await,
            None => None,
        };
        let merged = read.as_ref().and_then(|r| r.days.get(id).map(|d| (d, r.incomplete_before())))
            .map(|(d, cut)| Core::history_month_rows(store, id, d, s, today, cut)).unwrap_or_default();
        let rows = Core::merge_month_rows(Core::month_rows(store, id, &st, s, 36, today), merged, months);
        json!({ "ok": true, "clusterId": id, "settings": s, "status": self.volume_status(id, &st),
                "avgPerMonth": derive::avg_per_month(&rows), "months": rows,
                "history": read.as_ref().map(|r| r.json()) })
    }

    /// Every cluster the caller sees, from `state.json` and the current month's file. On desktop each cluster's
    /// override comes from the message's `volume.clusters[id]`.
    async fn volume_monthly_all(self: &Arc<Self>, msg: &Value, caller: Option<&Caller>) -> Value {
        let Some(store) = &self.volume.store else { return no_store() };
        let months = int_arg(msg, "months", 13, 1, 36) as usize;
        let (raw, config_error) = match self.volume_config().await {
            Ok(raw) => (raw, None),
            Err(e) => (None, Some(e)),
        };
        let today = schedule::utc_day(now_ms());
        let ids = self.fleet_visible(caller);
        let read_back = !caller.is_some_and(Caller::play_only);
        // One bounded, paged read-back for every cluster whose local record starts after the
        // oldest month shown.
        let states: Vec<ClusterState> = ids.iter().map(|id| store.read_state(id)).collect();
        let missing: Vec<Option<(NaiveDate, NaiveDate)>> = ids.iter()
            .map(|id| Core::monthly_missing(store, id, today, months).filter(|_| read_back)).collect();
        let asking: Vec<String> = ids.iter().zip(&missing).filter(|(_, m)| m.is_some()).map(|(id, _)| id.clone()).collect();
        let span = missing.iter().flatten().fold(None::<(NaiveDate, NaiveDate)>, |acc, (f, t)| {
            Some(acc.map_or((*f, *t), |(a, b)| (a.min(*f), b.max(*t))))
        });
        let read = match span {
            Some((f, t)) => self.history_read_volume(&asking, f, t, true).await,
            None => None,
        };
        let mut out = vec![];
        for ((id, st), miss) in ids.iter().zip(&states).zip(&missing) {
            let name = self.spec_for(id).and_then(|s| s.name).unwrap_or_else(|| id.clone());
            let r = self.volume_resolve(raw.as_ref(), Some(id), Some(msg));
            let merged = match (miss, read.as_ref().and_then(|rb| rb.days.get(id).map(|d| (d, rb.incomplete_before())))) {
                (Some((f, t)), Some((days, cut))) => {
                    let mine: Vec<super::Day> = days.iter().filter(|d| parse_day(&d.day).is_some_and(|x| x >= *f && x <= *t)).cloned().collect();
                    Core::history_month_rows(store, id, &mine, &r.settings, today, cut)
                }
                _ => vec![],
            };
            let rows = Core::merge_month_rows(Core::month_rows(store, id, st, &r.settings, 36, today), merged, months);
            out.push(json!({ "clusterId": id, "name": name, "basis": r.settings.size_basis, "months": rows }));
        }
        let mut reply = json!({ "ok": true, "clusters": out, "history": read.as_ref().map(|r| r.json()) });
        if let Some(e) = config_error {
            reply["configError"] = json!(e);
        }
        reply
    }

    fn volume_breakdown(&self, id: &str, msg: &Value) -> Value {
        let Some(store) = &self.volume.store else { return no_store() };
        let field = msg.get("field").and_then(Value::as_str).unwrap_or("");
        if !FIELD_KEYS.contains(&field) {
            return bad("bad_request", format!("field must be one of {}", FIELD_KEYS.join(", ")));
        }
        let today = schedule::utc_day(now_ms());
        let day_arg = |k: &str| msg.get(k).and_then(Value::as_str).map(|s| parse_day(s).ok_or(s.to_string()));
        let to = match day_arg("to") {
            None => today,
            Some(Ok(d)) => d,
            Some(Err(s)) => return bad("bad_request", format!("to {s:?} is not a YYYY-MM-DD day")),
        };
        let from = match day_arg("from") {
            None => to - Duration::days(29),
            Some(Ok(d)) => d,
            Some(Err(s)) => return bad("bad_request", format!("from {s:?} is not a YYYY-MM-DD day")),
        };
        if from > to || (to - from).num_days() > 1200 {
            return bad("bad_request", "from must be on or before to, and the period at most 1200 days");
        }
        let top = int_arg(msg, "top", derive::BREAKDOWN_TOP_DEFAULT as u64, 1, 1000) as usize;
        let days = store.days_between(id, from, to);
        let refs: Vec<&super::Day> = days.iter().collect();
        let mut out = derive::breakdown(&refs, field, top);
        let asked = (to.min(today) - from).num_days().max(-1) + 1;
        out["notes"] = json!(derive::breakdown_notes(&out, asked as usize));
        out["ok"] = json!(true);
        out["clusterId"] = json!(id);
        out["period"] = json!({ "from": day_key(from), "to": day_key(to) });
        out
    }

    /* -------------------------------------- layouts -------------------------------------- */

    /// A table's columns, default hidden ones and locked first column (`LAYOUT_TABLES`).
    fn layout_table(table: &str) -> Option<&'static LayoutTable> {
        LAYOUT_TABLES.iter().find(|t| t.name == table)
    }

    fn layout_default(table: &str) -> Value {
        let (cols, hidden) = Core::layout_table(table).map_or((&[][..], &[][..]), |t| (t.columns, t.hidden));
        json!({ "order": cols, "hidden": hidden, "labels": {} })
    }

    /// A stored layout made whole: unknown keys dropped, keys it does not mention appended
    /// in their default order, so a column added in a later version still shows up; a
    /// locked column first and never hidden.
    fn layout_whole(table: &str, stored: Option<&Value>) -> Value {
        let (cols, locked) = Core::layout_table(table).map_or((&[][..], None), |t| (t.columns, t.locked));
        let Some(v) = stored.filter(|v| v.is_object()) else { return Core::layout_default(table) };
        let pick = |k: &str| -> Vec<String> {
            let mut out: Vec<String> = vec![];
            for x in v.get(k).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
                if cols.contains(&x) && !out.iter().any(|o| o == x) {
                    out.push(x.to_string());
                }
            }
            out
        };
        let mut order = pick("order");
        for c in cols {
            if !order.iter().any(|o| o == c) {
                order.push(c.to_string());
            }
        }
        let mut hidden = pick("hidden");
        if let Some(l) = locked {
            order.retain(|o| o != l);
            order.insert(0, l.to_string());
            hidden.retain(|h| h != l);
        }
        let labels: Map<String, Value> = v.get("labels").and_then(Value::as_object).into_iter().flatten()
            .filter(|(k, l)| cols.contains(&k.as_str()) && l.is_string()).map(|(k, l)| (k.clone(), l.clone())).collect();
        json!({ "order": order, "hidden": hidden, "labels": labels })
    }

    pub(crate) fn volume_layouts(&self) -> Value {
        let stored = self.volume.store.as_ref().map(Store::read_layouts).unwrap_or(Value::Null);
        let mut out = Map::new();
        for t in LAYOUT_TABLES {
            out.insert(t.name.into(), Core::layout_whole(t.name, stored.get(t.name)));
        }
        Value::Object(out)
    }

    fn volume_layouts_get(&self) -> Value {
        json!({ "ok": true, "layouts": self.volume_layouts() })
    }

    /// `VOLUME_LAYOUT_SET {table, layout:{order, hidden, labels}}`: one shared layout per
    /// table, for everybody. Refused rather than cleaned up when it names a column that
    /// does not exist: a person who sent it should hear that it did not take.
    fn volume_layouts_set(&self, msg: &Value, caller: Option<&Caller>) -> Value {
        let Some(store) = &self.volume.store else { return no_store() };
        let table = msg.get("table").and_then(Value::as_str).unwrap_or("");
        let Some(LayoutTable { columns: cols, locked, .. }) = Core::layout_table(table) else {
            let names: Vec<&str> = LAYOUT_TABLES.iter().map(|t| t.name).collect();
            return bad("bad_request", format!("table must be one of {}", names.join(", ")));
        };
        let (cols, locked) = (*cols, *locked);
        let Some(layout) = msg.get("layout").filter(|l| l.is_object()) else { return bad("bad_request", "layout is required") };
        if let Some(l) = locked {
            if layout.get("hidden").and_then(Value::as_array).is_some_and(|a| a.iter().any(|x| x.as_str() == Some(l))) {
                return bad("bad_request", format!("hidden: {l} is always shown in the {table} table"));
            }
            if layout.get("order").and_then(Value::as_array).and_then(|a| a.first()).is_some_and(|x| x.as_str() != Some(l)) {
                return bad("bad_request", format!("order: {l} is always first in the {table} table"));
            }
        }
        for k in ["order", "hidden"] {
            match layout.get(k) {
                None | Some(Value::Null) => {}
                Some(Value::Array(a)) => {
                    for x in a {
                        match x.as_str() {
                            Some(c) if cols.contains(&c) => {}
                            _ => return bad("bad_request", format!("{k}: {x} is not a column of the {table} table")),
                        }
                    }
                }
                Some(_) => return bad("bad_request", format!("{k} must be a list of column keys")),
            }
        }
        match layout.get("labels") {
            None | Some(Value::Null) => {}
            Some(Value::Object(m)) => {
                for (k, l) in m {
                    if !cols.contains(&k.as_str()) {
                        return bad("bad_request", format!("labels: {k:?} is not a column of the {table} table"));
                    }
                    let Some(l) = l.as_str() else { return bad("bad_request", format!("labels.{k} must be text")) };
                    if l.chars().count() > 60 || l.chars().any(char::is_control) {
                        return bad("bad_request", format!("labels.{k}: at most 60 characters, no control characters"));
                    }
                }
            }
            Some(_) => return bad("bad_request", "labels must be an object of column key to label"),
        }
        let mut all = store.read_layouts();
        if !all.is_object() {
            all = json!({});
        }
        all[table] = Core::layout_whole(table, Some(layout));
        if let Err(e) = store.write_layouts(&all) {
            return bad("io_error", e);
        }
        let by = caller.map(|c| c.name.clone()).unwrap_or_else(|| "local".into());
        tracing::info!(target: "audit", user = %by, table = %table, "volume column layout saved");
        json!({ "ok": true, "layouts": self.volume_layouts() })
    }

    /* ---------------------------------------- runs ---------------------------------------- */

    /// `VOLUME_RUN {clusterIds?}`: run now, for whoever asks, at most once a minute per
    /// cluster. Absent ids are every cluster the caller sees. A config file that is there
    /// but cannot be read refuses the lot (`config_unreadable`): nothing is collected under
    /// built-in settings in its place.
    async fn volume_run_msg(self: &Arc<Self>, msg: &Value, caller: Option<&Caller>) -> Value {
        let who = caller.map(|c| c.name.as_str()).unwrap_or("local");
        self.volume_run_now(msg, caller, crate::jobs::Trigger::manual(who), crate::jobs::RunMeta::default()).await
    }

    /// Refresh now (`VOLUME_RUN`) and `JOB_RUN volume.daily`: the clusters asked for, each a
    /// part of the daily job's run (docs/JOBS.md) — joined to one already open, or a new run
    /// started by `trigger`.
    pub(crate) async fn volume_run_now(self: &Arc<Self>, msg: &Value, caller: Option<&Caller>, trigger: crate::jobs::Trigger,
                                       meta: crate::jobs::RunMeta) -> Value {
        if self.volume.store.is_none() {
            return no_store();
        }
        let raw = match self.volume_config().await {
            Ok(raw) => raw,
            Err(e) => return config_unreadable(&e),
        };
        let visible = self.fleet_visible(caller);
        let ids: Vec<String> = match msg.get("clusterIds").and_then(Value::as_array) {
            Some(a) => a.iter().filter_map(Value::as_str).map(String::from).collect(),
            None => visible.clone(),
        };
        let (mut started, mut already, mut too_soon, mut skipped) = (vec![], vec![], vec![], vec![]);
        let mut run_id = None;
        let stopped = self.volume_stopped();
        let now = crate::fleet::now_ms();
        for id in ids {
            if !visible.contains(&id) {
                skipped.push(json!({ "clusterId": id, "reason": "unknown" }));
                continue;
            }
            if stopped {
                skipped.push(json!({ "clusterId": id, "reason": "stopped" }));
                continue;
            }
            let decision = {
                let mut runs = self.volume.runs.lock();
                let r = runs.entry(id.clone()).or_default();
                if r.running {
                    "already"
                } else if r.asked_at.is_some_and(|t| now.saturating_sub(t) < RUN_EVERY_MS) {
                    "tooSoon"
                } else if self.collection_for(&id).heavy_closed_why(schedule::local_now()).is_some() {
                    "hours"
                } else {
                    *r = RunState { running: true, done: 0, total: 0, asked_at: Some(now) };
                    "started"
                }
            };
            match decision {
                "already" => already.push(id),
                "tooSoon" => too_soon.push(id),
                // Its heavy-job hours are a hard rule, a person's run too (Edit cluster › Collection).
                "hours" => {
                    let why = self.collection_for(&id).heavy_closed_why(schedule::local_now()).unwrap_or_default();
                    skipped.push(json!({ "clusterId": id, "reason": format!("not now — {why}") }));
                }
                _ => {
                    let r = self.volume_resolve(raw.as_ref(), Some(&id), Some(msg));
                    let prune = self.volume_prunes(&r);
                    let part = self.jobs.join_with(crate::jobs::VOLUME_DAILY, trigger.clone(), &id, crate::fleet::now_ms(), meta.clone());
                    run_id.get_or_insert_with(|| part.id().to_string());
                    self.volume_spawn(id.clone(), r.settings, prune, None, Some(part), None);
                    started.push(id);
                }
            }
        }
        let run_id = run_id.or_else(|| self.jobs.running(crate::jobs::VOLUME_DAILY));
        json!({ "ok": true, "started": started, "already": already, "tooSoon": too_soon,
                "skipped": skipped, "stopped": stopped, "runId": run_id })
    }

    /// Run one cluster in the background, behind the two-at-once limit. The caller has
    /// already marked it running.
    ///
    /// `scheduled` is set for the timer's run: the session it is for (0.3.103: `lastScheduledDay`
    /// becomes that day only when the run succeeds). Its try was counted when it began
    /// (`schedule::DayTries`). A run that fails is tried again by the tick at its retry time
    /// (15 min, then hourly) while its window is open, else in the retry window; one that ends at
    /// the emergency stop, at its window's close, or fails because its cluster turned busy, gives
    /// its try back. A person's cancel ends the day: the timer does not run it again today.
    /// `logged`: the scheduled run's part for this cluster in the run log (docs/JOBS.md); a
    /// Refresh now is not a run of the daily job.
    /// `quiet`: the quiet-hour backfill's run (`QuietRun`), which is not the session's own: the
    /// backfill only, what is left of its budget, stopping at its window's close.
    fn volume_spawn(self: &Arc<Self>, id: String, s: VolumeSettings, prune: bool, scheduled: Option<Scheduled>, logged: Option<crate::jobs::Run>, quiet: Option<QuietRun>) {
        let core = self.clone();
        tokio::spawn(async move {
            let permit = core.volume.permits.clone().acquire_owned().await;
            // The stop may have come on while this run waited for its permit.
            let result = if core.volume_stopped() {
                Ok(Collected { error: Some(STOP_BEFORE.into()), interrupted: Some(STOP_BEFORE.into()), ..Collected::default() })
            } else {
                // The run's lane (docs/JOBS.md "Governor"): its clusters share one allocation.
                let key = logged.as_ref().map(|r| r.id().to_string()).unwrap_or_else(|| crate::jobs::VOLUME_DAILY.to_string());
                let (until, retry_days) = scheduled.as_ref().map_or((quiet.map(|q| q.until), None), |sc| (sc.until, sc.days.clone()));
                core.governed(&key, crate::jobs::VOLUME_DAILY, core.volume_run_cluster(&id, &s, prune, until, retry_days, quiet.map(|q| q.budget))).await
            };
            drop(permit);
            // Asked to stop by a person (JOB_CANCEL): stopped at a safe point, and the day stays
            // marked — the timer does not run it again today.
            let cancelled = logged.as_ref().and_then(crate::jobs::Run::cancel_asked)
                .filter(|_| matches!(&result, Ok(c) if c.interrupted.is_some()));
            // Failed while its cluster is busy (a 429, answers over 8 s, a full search queue):
            // deferred, and a scheduled run is tried again once the cluster eases — unless it went
            // because its 4 h busy wait was over: then it is a failed try like any other.
            let failed = match &result {
                Err(_) => true,
                Ok(c) => c.error.is_some() && c.interrupted.is_none(),
            };
            let forced = scheduled.as_ref().is_some_and(|s| s.forced);
            let busy = if failed && !forced { core.cluster_busy(&id) } else { None };
            // The day's record (0.3.103): done only on success; a failed try keeps the retry time
            // it was given when it began; a stop or a busy cluster gives the try back.
            let ok = matches!(&result, Ok(c) if c.error.is_none() && c.interrupted.is_none());
            // Its window closed during the backfill, the run's own days all read without an error:
            // the session's run is done (the retry window does not read them again); only the
            // backfill is left, for the next volume window.
            let backfill_cut = scheduled.is_some() && matches!(&result, Ok(c) if c.backfill_cut());
            let interrupted = matches!(&result, Ok(c) if c.interrupted.is_some()) && !backfill_cut;
            let mut day_after: Option<schedule::DayTries> = None;
            if let (Some(sch), Some(store)) = (&scheduled, &core.volume.store) {
                let r = store.update_state(&id, |st| {
                    if ok || backfill_cut || cancelled.is_some() {
                        if st.last_scheduled_day.as_deref().is_none_or(|l| l < sch.day.as_str()) {
                            st.last_scheduled_day = Some(sch.day.clone());
                        }
                        // The retry window's run went through, or a person cancelled it: not read
                        // again for this session (a cancelled retry is not started again each minute).
                        if sch.retry && (ok || cancelled.is_some()) {
                            st.retried = Some(sch.day.clone());
                        }
                        // "2026-12-03" and "2026-12-03 retry" both end here (`windows::Phase::key`).
                        if st.day_tries.as_ref().is_some_and(|t| t.day.as_str() <= sch.tries_key.as_str()) {
                            st.day_tries = None;
                        }
                    } else if busy.is_some() || interrupted {
                        // The busy wait's start is the tick's to set, by the tick's own clock, when it
                        // next finds the cluster busy.
                        let mut t = schedule::DayTries::for_day(st.day_tries.as_ref(), &sch.tries_key);
                        t.give_back();
                        st.day_tries = Some(t);
                    }
                });
                day_after = r.ok().and_then(|st| st.day_tries).filter(|t| t.day == sch.tries_key);
            }
            // When a failed scheduled run goes again, in the run log's words: at its retry time while
            // its window is still open, else in the retry window (docs/JOBS.md "Windows").
            let win = core.job_windows();
            let in_window = |at: i64| scheduled.as_ref().and_then(|sc| sc.closes_at).is_some_and(|u| at < u);
            let retry_words = day_after.as_ref().filter(|_| failed && busy.is_none()).and_then(|t| t.retry_at.map(|at| {
                if in_window(at) {
                    format!("try {} failed; tried again at {}", t.tries, schedule::local_hhmm(at))
                } else if scheduled.as_ref().is_some_and(|sc| sc.retry) {
                    format!("try {} failed; tried again in tomorrow's volume window ({})", t.tries, win.volume.text())
                } else {
                    format!("try {} failed; tried again in the retry window ({})", t.tries, win.retry.text())
                }
            }));
            let busy_words = day_after.as_ref().and_then(|t| t.busy_since).map(|since| since + schedule::BUSY_WAIT_CAP_MS)
                .filter(|cap| in_window(*cap))
                .map(|cap| format!("tried again when it eases, or at {} at the latest (after a 4 h wait it runs anyway, one request at a time)",
                                   schedule::local_hhmm(cap)))
                .unwrap_or_else(|| "tried again when it eases, inside its window".into());
            match &result {
                _ if cancelled.is_some() => {
                    if let Some(store) = &core.volume.store {
                        let by = cancelled.clone().unwrap_or_default();
                        let _ = store.update_state(&id, |st| st.last_error = Some(format!("cancelled by {by}")));
                    }
                }
                Err(e) => {
                    tracing::warn!(cluster = %id, error = %e, "volume daily: run did not finish");
                    if let Some(store) = &core.volume.store {
                        let _ = store.update_state(&id, |st| st.last_error = Some(e.clone()));
                    }
                }
                Ok(c) if c.interrupted.is_some() => {
                    let why = c.error.clone().or_else(|| c.interrupted.clone()).unwrap_or_default();
                    let closed = c.interrupted.as_deref() == Some(crate::jobs::windows::WINDOW_CLOSED);
                    // Where the rest goes (docs/JOBS.md "Windows"): the backfill never to the retry
                    // window — it waits for the next volume window; the run's own days left go to
                    // the retry window, or after it to tomorrow's volume window.
                    let next_volume = format!("the next volume window ({})", win.volume.text());
                    let why = match &scheduled {
                        _ if closed && (backfill_cut || quiet.is_some()) => format!("{why}; the backfill goes on in {next_volume}"),
                        Some(sc) if closed && !sc.retry && c.failed_before_stop.is_some() => format!("{why}; read again in the retry window ({})", win.retry.text()),
                        Some(sc) if closed && !sc.retry => format!("{why}; the run's own days left in the retry window ({})", win.retry.text()),
                        Some(_) if closed => format!("{why}; the rest in {next_volume}"),
                        Some(_) => format!("{why}; the scheduled run is tried again when the stop is over"),
                        None => why,
                    };
                    tracing::info!(cluster = %id, reason = %why, "volume daily: run ended early (the emergency stop or its window's close)");
                    if let Some(store) = &core.volume.store {
                        let _ = store.update_state(&id, |st| st.last_error = Some(why.clone()));
                    }
                }
                Ok(_) => {}
            }
            // The day's capacity document (docs/JOBS.md "Windows"): after the session's scheduled
            // run went through — the volume window's, its backfill cut by the close included, or
            // the retry window's when the volume window's queued none — once a session per cluster
            // (`ClusterState::capacity_session`). Not the quiet-hour backfill's, not a person's.
            if let Some(sch) = scheduled.as_ref().filter(|_| ok || backfill_cut) {
                core.volume_capacity_once(&id, &sch.day).await;
            }
            if let Some(run) = logged {
                use crate::jobs::Outcome;
                let rid = run.id().to_string();
                let searched = result.as_ref().ok().map(|c| c.searched);
                let outcome = match &result {
                    _ if cancelled.is_some() => Outcome::cancelled(cancelled.as_deref().unwrap_or(""), searched),
                    _ if busy.is_some() => {
                        let b = busy.clone().unwrap_or_else(|| crate::jobs::load::Busy { cluster: id.clone(), signal: String::new(), reason: String::new(), since: None });
                        core.jobs.mark_waiting(crate::jobs::VOLUME_DAILY, &id, &rid);
                        let words = if scheduled.is_some() { busy_words.clone() } else { "tried again when it eases".into() };
                        Outcome::deferred(format!("{id} is busy: {}; {words}", b.reason), searched)
                    }
                    Err(e) => Outcome::failed(match &retry_words { Some(w) => format!("{e}; {w}"), None => e.clone() }, None),
                    // The emergency stop: the scheduled run is tried again when it is over. Its window
                    // closed: "window closed …", the rest in the next window.
                    Ok(c) if c.interrupted.is_some() => Outcome::deferred(c.error.clone().or_else(|| c.interrupted.clone()).unwrap_or_default(), Some(c.searched)),
                    Ok(c) => {
                        let o = match &c.error {
                            Some(e) => Outcome::failed(match &retry_words { Some(w) => format!("{e}; {w}"), None => e.clone() }, Some(c.searched)),
                            None => Outcome::completed(Some(c.searched)),
                        };
                        let o = if forced && c.error.is_none() {
                            o.with_note(Some("ran though the cluster was still busy: its 4 h wait was over (one request at a time)".into()))
                        } else {
                            o
                        };
                        // The run log says what the backfill did (docs/JOBS.md "Volume backfill"),
                        // and, the timer's run paused for pressure, where it moved (quiet hours).
                        let b = c.backfill.as_ref();
                        // Only the volume window's own run moves it, with what is left of its budget.
                        let moved = scheduled.as_ref().filter(|sc| !sc.retry).and(b.filter(|b| b.paused.is_some()))
                            .and_then(|b| core.volume_move_backfill(&id, (s.backfill_per_run as u64).saturating_sub(b.searched) as u32));
                        let note = match (b.and_then(backfill::Status::note), moved) {
                            (Some(n), Some(m)) => Some(format!("{n}; {m}")),
                            (n, m) => n.or(m),
                        };
                        let note = match (o.note.clone(), note) {
                            (Some(f), Some(n)) => Some(format!("{f}; {n}")),
                            (f, n) => f.or(n),
                        };
                        o.with_note(note)
                            .with_count(crate::jobs::COUNT_BACKFILLED, b.map_or(0, |b| b.filled))
                            .with_count(crate::jobs::COUNT_BACKFILL_PAUSED, b.is_some_and(|b| b.paused.is_some()) as u64)
                    }
                };
                // The quiet-hour backfill's run says what it was (docs/JOBS.md "Quiet hours").
                let outcome = match quiet {
                    Some(q) => {
                        let what = format!("{QUIET_RUN_NOTE} (up to {} day{})", q.budget, if q.budget == 1 { "" } else { "s" });
                        let note = outcome.note.clone().map_or(what.clone(), |n| format!("{what}; {n}"));
                        outcome.with_note(Some(note))
                    }
                    None => outcome,
                };
                run.end(outcome);
            }
            if let Some(r) = core.volume.runs.lock().get_mut(&id) {
                r.running = false;
            }
        });
    }

    /// The day's capacity document for `id`, once a volume-window session
    /// (`ClusterState::capacity_session`): queued when none was queued for `session` yet, and
    /// marked only when it was (the history store's capacity stream on and admitted).
    pub(crate) async fn volume_capacity_once(&self, id: &str, session: &str) {
        let Some(store) = &self.volume.store else { return };
        if store.read_state(id).capacity_session.as_deref() == Some(session) {
            return;
        }
        let Some(day) = self.volume_capacity_day(session) else { return };
        if self.history_capacity_after_run(id, day).await {
            let _ = store.update_state(id, |st| st.capacity_session = Some(session.to_string()));
        }
    }

    /// The UTC day a volume-window session's capacity document is for: the UTC day of that window's
    /// opening (one definition for the volume window's run and the retry window's; review round 3).
    /// In IST the 03:00 opening is the UTC day before, as the volume window's own run is; the retry
    /// window's 08:00 is not, so the clock's day would leave that day without a document.
    pub(crate) fn volume_capacity_day(&self, session: &str) -> Option<NaiveDate> {
        let date = NaiveDate::parse_from_str(session, "%Y-%m-%d").ok()?;
        schedule::local_to_ms(date.and_time(self.job_windows().volume.from)).map(schedule::utc_day)
    }

    /// The daily run's backfill paused for query pressure (docs/VOLUME.md "Backfill"): with the
    /// cluster's quiet hours known, it is tried again at its quietest hour (the next one, within
    /// a day) rather than on tomorrow's run (docs/JOBS.md "Quiet hours"). Once a day. Returns the run's words for it.
    ///
    /// One pass and one budget a window (review, 2026-12-04): the quiet hour must come later in the
    /// same volume-window session — never tomorrow's 03:00, ahead of that session's own run — and
    /// the moved run searches only what is left of the paused run's budget (`budget_left`).
    fn volume_move_backfill(&self, id: &str, budget_left: u32) -> Option<String> {
        let local = schedule::local_now();
        let win = self.job_windows();
        let Phase::Main { session, .. } = win.phase(Job::Volume, local) else { return None };
        if budget_left == 0 {
            return None;
        }
        let (hour, when) = self.quiet_next(id, local)?;
        // Nothing runs by itself outside the volume window (docs/JOBS.md "Windows"): a quiet hour
        // outside this session of it is not used; the backfill goes on in the next window's run.
        let same = matches!(win.phase(Job::Volume, when), Phase::Main { session: s, .. } if s == session);
        if !same || when <= local {
            return None;
        }
        self.volume.backfill_quiet.lock().insert(id.to_string(), super::QuietBackfill { at: when, session, budget: budget_left });
        Some(format!("backfill tried again at {hour:02}:00, this cluster's quietest hour"))
    }

    /// Tests: a backfill moved to a quiet hour at local time `at` of the volume-window session
    /// `session`, `budget` days left, as `volume_move_backfill` would.
    #[doc(hidden)]
    pub fn volume_backfill_quiet_for_tests(&self, id: &str, at: NaiveDateTime, session: NaiveDate, budget: u32) {
        self.volume.backfill_quiet.lock().insert(id.to_string(), super::QuietBackfill { at, session, budget });
    }

    /// Tests: the least window left for a scheduled run to start (ms; `windows::MIN_LEFT_MS`).
    #[doc(hidden)]
    pub fn volume_min_left_for_tests(&self, ms: i64) {
        self.volume.min_left_ms.store(ms, std::sync::atomic::Ordering::SeqCst);
    }

    /// Tests: every volume collection permit, held until the guard drops — a run started meanwhile
    /// waits for one, as behind two long runs.
    #[doc(hidden)]
    pub fn volume_hold_permits_for_tests(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.volume.permits.clone().try_acquire_many_owned(super::PARALLEL_CLUSTERS as u32).ok()
    }

    /// A backfill moved to `id`'s quietest hour whose hour has come: its run started now (a run of
    /// the daily job by the timer, outside the schedule), when the cluster may be asked — inside
    /// its heavy-job hours, reachable, not busy, not running. A cluster still busy then waits for
    /// tomorrow's daily run, as before. Returns whether it started.
    ///
    /// Only ever inside the volume window (the tick calls it there; `volume_move_backfill` picks no
    /// hour outside it), and it stops at that window's close, `until`, like the session's own run.
    fn volume_quiet_backfill_due(self: &Arc<Self>, id: &str, coll: &crate::collection::Collection, s: &VolumeSettings, local: NaiveDateTime,
                                 session: NaiveDate, until: i64) -> bool {
        let Some(q) = self.volume.backfill_quiet.lock().get(id).copied() else { return false };
        // Another session's: never run in this one (its own run has its own backfill).
        if q.session != session {
            self.volume.backfill_quiet.lock().remove(id);
            return false;
        }
        if q.at > local || !coll.heavy_open(local) {
            return false;
        }
        self.volume.backfill_quiet.lock().remove(id);
        if self.volume_unreachable(id) || self.cluster_busy(id).is_some() {
            return false;
        }
        let begin = {
            let mut runs = self.volume.runs.lock();
            let r = runs.entry(id.to_string()).or_default();
            !r.running && {
                *r = RunState { running: true, done: 0, total: 0, asked_at: Some(crate::fleet::now_ms()) };
                true
            }
        };
        if !begin {
            return false;
        }
        tracing::info!(cluster = %id, "volume daily: the backfill's run at the cluster's quietest hour");
        let part = self.jobs.join(crate::jobs::VOLUME_DAILY, crate::jobs::Trigger::Timer, id, crate::fleet::now_ms());
        self.volume_spawn(id.to_string(), s.clone(), false, None, Some(part), Some(QuietRun { until, budget: q.budget }));
        true
    }

    pub(crate) fn volume_progress(&self, id: &str, done: u64, total: u64) {
        if let Some(r) = self.volume.runs.lock().get_mut(id) {
            r.done = done;
            r.total = total;
        }
    }

    /// One cluster, start to finish (docs/VOLUME.md "Each run, per cluster"): the daily run
    /// and Refresh now.
    /// `until`: a timer's run stops at its window's close (epoch ms), `jobs::windows::WINDOW_CLOSED`;
    /// `retry_days`: the retry window's run (`CollectOpts::retry_days`).
    async fn volume_run_cluster(self: &Arc<Self>, id: &str, s: &VolumeSettings, prune: bool, until: Option<i64>, retry_days: Option<Vec<NaiveDate>>,
                                backfill_only: Option<u32>) -> Result<Collected, String> {
        // The emergency stop, a person's JOB_CANCEL of the run, or the close of the timer's window:
        // all checked between requests and days (the run's safe points).
        let stop = || self.volume_stopped().then(|| "the emergency stop came on".to_string())
            .or_else(|| self.jobs.cancel_asked(crate::jobs::VOLUME_DAILY).map(|by| format!("cancelled by {by}")))
            .or_else(|| until.filter(|u| now_ms() >= *u).map(|_| crate::jobs::windows::WINDOW_CLOSED.to_string()));
        let progress = |done, total| self.volume_progress(id, done, total);
        let opts = CollectOpts { origin: "volume-daily", period: None, stop: &stop, progress: &progress, prune, final_margin_ms: 0, retry_days, backfill_only };
        self.volume_collect(id, s, &opts).await
    }

    /// The collector, for the daily run and for a report job (`report`), under the same
    /// rules: Background class, the emergency stop, one request at a time, finished days
    /// never asked again. A report job passes its `period` — only the months it touches are
    /// refreshed and only its days searched; the run's status and the prune are left to the
    /// daily run — and a `stop` that also answers to `REPORT_STOP`.
    ///
    /// Ending at the stop is `Ok` with `interrupted` set, whether before anything was sent
    /// or with days left; so is a request that failed while the stop came on.
    /// One request of a collection, tried again while its failure may pass
    /// (`collect::retryable`: no answer in time, 429/502/503/504): three tries in all,
    /// `RETRY_WAITS_MS` apart, the stop (and a person's cancel) asked before each. The last
    /// try's answer; a failure after more than one try says how many in its message.
    async fn volume_req(self: &Arc<Self>, r: crate::http::EsRequest, stop: &(dyn Fn() -> Option<String> + Send + Sync)) -> Value {
        let mut res = self.es_req(r.clone()).await;
        let mut tries = 1;
        for wait in collect::RETRY_WAITS_MS {
            if !collect::retryable(&res) || stop().is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(wait)).await;
            if stop().is_some() {
                break;
            }
            res = self.es_req(r.clone()).await;
            tries += 1;
        }
        if tries > 1 && res.get("ok").and_then(Value::as_bool) != Some(true) {
            let m = res.get("message").and_then(Value::as_str).unwrap_or("request failed").to_string();
            res["message"] = json!(format!("{m} ({tries} tries)"));
        }
        res
    }

    /// Whether the cluster is under query pressure now, before a backfill day
    /// (`backfill::pressure`): one fresh `_cat/thread_pool/search` reading — noted in the load
    /// view like every reading (`report::control::pool_pressure`), its rejected count carried to
    /// the next — then the busy definition. A reading that fails says nothing.
    async fn volume_pressure(self: &Arc<Self>, id: &str, origin: &str, last_rejected: &mut Option<u64>) -> Option<String> {
        let mut r = crate::report::hosts::pool_request(id, 30_000);
        r.origin = Some(origin.to_string());
        let res = self.es_req(r).await;
        let mut reading = None;
        if res.get("ok").and_then(Value::as_bool) == Some(true) {
            let (why, rejected) = crate::report::control::pool_pressure(res.get("json").unwrap_or(&Value::Null), *last_rejected);
            self.load.note_pool(id, why.clone(), crate::fleet::now_ms());
            *last_rejected = Some(rejected);
            reading = why;
        }
        backfill::pressure(reading, self.cluster_busy(id).as_ref())
    }

    pub(crate) async fn volume_collect(self: &Arc<Self>, id: &str, s: &VolumeSettings, opts: &CollectOpts<'_>) -> Result<Collected, String> {
        let out = self.volume_collect_days(id, s, opts).await?;
        // The days it changed, to the history store's queue — only while its gates are open;
        // the local record is written first and never waits for it.
        self.history_volume_changed(id, &out.changed_days);
        Ok(out)
    }

    async fn volume_collect_days(self: &Arc<Self>, id: &str, s: &VolumeSettings, opts: &CollectOpts<'_>) -> Result<Collected, String> {
        let store = self.volume.store.as_ref().ok_or("no data directory")?;
        let ind = Indices::from_settings(s)?;
        if self.volume_stopped() {
            return Ok(Collected { error: Some(STOP_BEFORE.into()), interrupted: Some(STOP_BEFORE.into()), ..Collected::default() });
        }
        // Its window closed (or a person cancelled) while it waited for a permit: nothing is sent.
        if let Some(reason) = (opts.stop)() {
            return Ok(Collected { error: Some(format!("{reason} before anything was sent")), interrupted: Some(reason), ..Collected::default() });
        }
        let job = opts.period.is_some();
        let tag = |mut r: crate::http::EsRequest| {
            r.origin = Some(opts.origin.into());
            r
        };
        let ok = |v: &Value| v.get("ok").and_then(Value::as_bool) == Some(true);
        let why = |v: &Value| v.get("message").and_then(Value::as_str).unwrap_or("request failed").to_string();
        let started = now_ms();
        let today = schedule::utc_day(started);
        // What counts as over for `final`: only a day that ended `schedule::FINAL_AFTER_MS` ago (or
        // the run's own margin, when that is longer): until then its documents still arrive.
        let final_today = schedule::final_today(started, opts.final_margin_ms);
        let first_kept = schedule::oldest_kept_month(today, s.keep_months);
        let oldest = month_key(first_kept);
        let mut out = Collected::default();
        // The backfill's days (docs/VOLUME.md "Backfill"): a daily run's only, not a report's, and
        // not the retry window's (docs/JOBS.md "Windows").
        let window = if job || opts.retry_days.is_some() { None } else { backfill::window(today, s.backfill_days, first_kept) };
        let in_window = |d: NaiveDate| window.is_some_and(|(f, t)| d >= f && d <= t);
        let mut kinds: BTreeMap<NaiveDate, backfill::Kind> = BTreeMap::new();

        // 1. Sizes per day, from the names; the indices split by time apart. Always read fresh
        // (the sizes are figures this keeps), and kept for the hosts collection of the same
        // cluster (volume::shared, docs/VOLUME.md "Shared reads").
        let cat_req = tag(collect::cat_request(id, &ind));
        let cat_path = cat_req.path.clone();
        let cat = self.volume_req(cat_req, opts.stop).await;
        let Some(cat_json) = collect::cat_rows(&cat) else {
            let (e, interrupted) = match (opts.stop)() {
                Some(reason) => (format!("{reason} before _cat/indices answered"), Some(reason)),
                None => (format!("_cat/indices: {}", why(&cat)), None),
            };
            if !job {
                store.update_state(id, |st| { st.last_run_at = Some(started); st.last_error = Some(e.clone()); })?;
            }
            out.error = Some(e);
            out.interrupted = interrupted;
            return Ok(out);
        };
        drop(cat);
        // Kept for the scheduled indices mail, which never asks the cluster (docs/REPORTS.md).
        if let Err(e) = store.write_listing(id, started, &cat_json, &self.listing_dest(id), &ind.expr()) {
            tracing::warn!(cluster = %id, error = %e, "volume: the index listing could not be kept");
        }
        let listing = collect::read_cat(&cat_json, &ind);
        if shared::listing_shareable(&listing) {
            self.volume.shared.put(id, &self.shared_dest(id), &cat_path, &cat_json, crate::fleet::now_ms());
        }
        drop(cat_json);

        // 1b. The days the time-split indices have documents on: one histogram over all of
        // them, after `_field_caps` says the time field is a date (docs/VOLUME.md step 2).
        let time = !listing.time_split.is_empty();
        let mut rows: Option<Vec<RowResolution>> = None;
        let mut fc_failed: Option<String> = None;
        let mut halted = false;
        let split = if !time {
            Split::None
        } else {
            let open = listing.split_open();
            if open.is_empty() {
                Split::Known { days: Default::default(), complete: false }
            } else {
                let fc = self.volume_req(tag(collect::field_caps_request(id, &ind, s, true)), opts.stop).await;
                if ok(&fc) {
                    let fcj = fc.get("json").unwrap_or(&Value::Null);
                    rows = Some(collect::resolve_rows(fcj, s));
                    match collect::resolve_time_field(fcj, &s.time_field) {
                        Err(e) => Split::Unknown(e),
                        Ok(_) => {
                            let (from, to) = opts.period.unwrap_or_else(|| {
                                (NaiveDate::parse_from_str(&format!("{oldest}-01"), "%Y-%m-%d").unwrap_or(today), today)
                            });
                            let h = self.volume_req(tag(collect::histogram_request(id, &ind, &open, from, to.min(today), today)), opts.stop).await;
                            if ok(&h) {
                                let res = h.get("json").unwrap_or(&Value::Null);
                                match collect::partial_answer(res) {
                                    // A histogram that missed shards may have missed days: a
                                    // day it does not list could still be there.
                                    Some(p) => Split::Unknown(format!("the time split (date_histogram on {}): {p}", s.time_field)),
                                    None => Split::Known { days: collect::read_histogram(res), complete: listing.split_closed() == 0 },
                                }
                            } else if let Some(reason) = (opts.stop)() {
                                out.stopped_before(reason.clone(), "the time split");
                                halted = true;
                                Split::Unknown(reason)
                            } else {
                                Split::Unknown(format!("the time split (date_histogram on {}) failed: {}", s.time_field, why(&h)))
                            }
                        }
                    }
                } else if let Some(reason) = (opts.stop)() {
                    out.stopped_before(reason.clone(), "_field_caps");
                    halted = true;
                    Split::Unknown(reason)
                } else {
                    let e = format!("_field_caps: {}", why(&fc));
                    fc_failed = Some(e.clone());
                    Split::Unknown(e)
                }
            }
        };
        if let Split::Unknown(e) = &split {
            if !halted {
                out.error.get_or_insert_with(|| format!("indices split by time not counted: {e}"));
            }
        }

        let months = months_to_refresh(|| store.months(id), &listing, &split, opts.period, &oldest);
        let in_period = |d: NaiveDate| opts.period.is_none_or(|(f, t)| d >= f && d <= t);
        let mut summaries = BTreeMap::new();
        let mut to_search: Vec<NaiveDate> = vec![];
        for m in &months {
            let mut file = store.read_month(id, m);
            let was_live: std::collections::BTreeSet<String> = file.days.iter().filter(|(_, d)| d.live).map(|(k, _)| k.clone()).collect();
            // Days an older version kept as final with indices left out: written again, and to
            // the history store, as not final (`Day::settle`).
            let mut changed = !file.settled.is_empty();
            out.changed_days.extend(file.settled.iter().cloned());
            changed |= collect::apply_totals(&mut file.days, m, &listing, &split, started);
            for (k, d) in &file.days {
                if d.totals_at == started || (was_live.contains(k) && !d.live) {
                    out.changed_days.insert(k.clone());
                }
            }
            for (k, d) in file.days.iter_mut() {
                let Some(date) = parse_day(k) else { continue };
                if !in_period(date) {
                    continue;
                }
                // What the day's search would cover, the time split included (as `apply_search`
                // is given it): whether a final day's read could be kept is judged on that.
                let full = listing.days.get(&date).map(|_| listing.group_for(date, &split));
                let group = full.as_ref();
                if in_window(date) {
                    let kind = backfill::classify(Some(d), group, split.has(date));
                    kinds.insert(date, kind);
                    // The backfill's to search, a few a run (below); the rest say why as before.
                    if kind == backfill::Kind::Fillable {
                        continue;
                    }
                }
                // The retry window reads only its own days (docs/JOBS.md "Windows", `schedule::retry_days`):
                // a past-finality day left not final, or the failed run's own days. Never a backfill day.
                if opts.retry_days.as_ref().is_some_and(|days| !days.contains(&date)) {
                    continue;
                }
                if collect::needs_search(d, group, split.has(date)) {
                    to_search.push(date);
                } else if collect::note_not_searched(d, group, &split, today) {
                    // A past day that stays unfinished says why (docs/VOLUME.md "Store").
                    out.changed_days.insert(k.clone());
                    changed = true;
                }
            }
            if changed && !file.days.is_empty() {
                store.write_month(id, m, &file)?;
            }
            if !file.days.is_empty() {
                summaries.insert(m.clone(), derive::month_summary(m, &file.days));
            }
        }

        // The quiet-hour backfill: none of the run's own days, and only what is left of the budget.
        if opts.backfill_only.is_some() {
            to_search.clear();
        }
        out.own_left = Some(to_search.len() as u64);
        let plan = window.map(|(f, t)| backfill::plan(f, t, &kinds, opts.backfill_only.unwrap_or(s.backfill_per_run)));
        let back: Vec<NaiveDate> = plan.as_ref().map(|p| p.days.clone()).unwrap_or_default();

        // 2. Which field each row is (asked above when some index is split by time).
        let rows: Option<Vec<RowResolution>> = if (to_search.is_empty() && back.is_empty()) || halted {
            None
        } else if rows.is_some() {
            rows
        } else {
            // With the hosts collection on for the cluster, its wider question: one answer for
            // both (volume::shared) — `_field_caps` answers each field on its own, so the rows
            // resolve exactly as from the shorter one.
            let fc = match &fc_failed {
                Some(_) => Value::Null,
                None => {
                    let mut r = tag(collect::field_caps_request(id, &ind, s, time));
                    let hosts_on = self.collection_for(id).on(crate::collection::Switch::Hosts);
                    if hosts_on && !time {
                        r.path = crate::report::hosts::field_caps_path(&ind, s, &self.hosts_config().fields, false);
                    }
                    let wide = hosts_on && !time;
                    let path = r.path.clone();
                    let mut fc = self.volume_req(r, opts.stop).await;
                    if wide && ok(&fc) {
                        self.volume.shared.put(id, &self.shared_dest(id), &path, fc.get("json").unwrap_or(&Value::Null), crate::fleet::now_ms());
                    } else if wide && (opts.stop)().is_none() {
                        // The wider question refused (a cluster's limit on the request line, say):
                        // the volume rows' own, shorter one, so the hosts fields never cost them.
                        fc = self.volume_req(tag(collect::field_caps_request(id, &ind, s, time)), opts.stop).await;
                    }
                    fc
                }
            };
            if ok(&fc) {
                Some(collect::resolve_rows(fc.get("json").unwrap_or(&Value::Null), s))
            } else if let Some(reason) = (opts.stop)() {
                out.stopped_before(reason, "_field_caps");
                None
            } else {
                // The days stay unfinished and say why; the next run asks again. A final day read
                // again (an index appeared, or the backfill proving an older version's read) keeps
                // its final read's figures and words: its error comes only from a whole re-read.
                let e = fc_failed.clone().unwrap_or_else(|| format!("_field_caps: {}", why(&fc)));
                let note = format!("not aggregated: {e}; asked again on the next run");
                let mut by_month: BTreeMap<String, Vec<NaiveDate>> = BTreeMap::new();
                for d in to_search.iter().chain(&back) {
                    by_month.entry(month_key(*d)).or_default().push(*d);
                }
                for (m, dates) in by_month {
                    let mut file = store.read_month(id, &m);
                    for date in dates {
                        if let Some(day) = file.days.get_mut(&day_key(date)).filter(|d| !d.is_final) {
                            day.error = Some(note.clone());
                            out.changed_days.insert(day_key(date));
                        }
                    }
                    store.write_month(id, &m, &file)?;
                    summaries.insert(m.clone(), derive::month_summary(&m, &file.days));
                }
                out.error.get_or_insert(e);
                None
            }
        };

        // 3. One search per unfinished day, one at a time, a month file at a time: the run's own
        // days first, then the backfill's, oldest first, each only while the cluster is not under
        // query pressure (`volume_pressure`).
        let (mut bf_searched, mut bf_filled, mut paused) = (0u64, 0u64, None::<String>);
        if let Some(rows) = rows {
            let body = collect::search_body(&rows, s.top_values);
            let total = (to_search.len() + back.len()) as u64;
            out.total = total;
            (opts.progress)(0, total);
            let mut done = 0u64;
            let mut last_rejected: Option<u64> = None;
            let order: Vec<(NaiveDate, bool)> = to_search.iter().map(|d| (*d, false)).chain(back.iter().map(|d| (*d, true))).collect();
            let mut cur: Option<(String, super::store::MonthFile)> = None;
            for (date, is_back) in order {
                let m = month_key(date);
                if cur.as_ref().is_none_or(|(k, _)| *k != m) {
                    if let Some((k, f)) = cur.take() {
                        store.write_month(id, &k, &f)?;
                        summaries.insert(k.clone(), derive::month_summary(&k, &f.days));
                    }
                    cur = Some((m.clone(), store.read_month(id, &m)));
                }
                let Some((_, file)) = cur.as_mut() else { break };
                if let Some(reason) = (opts.stop)() {
                    out.stopped_after(reason, done, total);
                    break;
                }
                if is_back {
                    if let Some(why) = self.volume_pressure(id, opts.origin, &mut last_rejected).await {
                        paused = Some(backfill::paused_why(&why));
                        break;
                    }
                }
                let group = listing.group_for(date, &split);
                let res = self.volume_req(tag(collect::search_request(id, &ind, date, &group, &body, today)), opts.stop).await;
                if !ok(&res) {
                    // Refused or cut off because the stop came on: not this day's fault.
                    if let Some(reason) = (opts.stop)() {
                        out.stopped_after(reason, done, total);
                        break;
                    }
                }
                let mut day_ok = false;
                if let Some(day) = file.days.get_mut(&day_key(date)) {
                    out.changed_days.insert(day_key(date));
                    if ok(&res) {
                        match collect::apply_search(day, res.get("json").unwrap_or(&Value::Null), &rows, &group, final_today, now_ms()) {
                            Some(e) => {
                                out.error.get_or_insert_with(|| format!("{}: {e}", day_key(date)));
                            }
                            None => day_ok = true,
                        }
                    } else {
                        let e = format!("the search failed: {}; asked again on the next run", why(&res));
                        out.error.get_or_insert_with(|| format!("{}: {e}", day_key(date)));
                        // A final day read again (an index appeared) keeps its final read's
                        // figures and words: the failure is the run's, said in its result.
                        if !day.is_final {
                            day.error = Some(e);
                        }
                    }
                    if is_back {
                        bf_searched += 1;
                        bf_filled += (!backfill::wanted(day) && !day.read_by_older()) as u64;
                    }
                }
                // An own day counts as done only when its search went through.
                if !is_back && day_ok {
                    out.own_left = out.own_left.map(|n| n.saturating_sub(1));
                }
                done += 1;
                out.searched = done;
                (opts.progress)(done, total);
            }
            if let Some((k, f)) = cur.take() {
                store.write_month(id, &k, &f)?;
                summaries.insert(k.clone(), derive::month_summary(&k, &f.days));
            }
        }
        out.backfill = plan.as_ref().map(|p| backfill::Status::of(p, started, bf_searched, bf_filled, paused));

        // 4. Month summaries; for the daily run also its status, then what is older than
        // keepMonths goes — only after a run that finished cleanly under settings the
        // record may be pruned by (`CollectOpts::prune`).
        if job {
            store.update_state(id, |st| st.months.extend(summaries))?;
            tracing::info!(cluster = %id, origin = opts.origin, searched = out.searched, error = out.error.as_deref().unwrap_or(""), "volume: days collected for a report");
            return Ok(out);
        }
        let error = out.error.clone();
        // A listing is whole only when the time split is known for every time-split index:
        // otherwise a day with no record may yet have documents (`report` reads `listed_at`).
        let whole = !split.uncertain();
        // The run's own days it leaves not final: what the retry window reads again once they may
        // be final (docs/JOBS.md "Windows"). Read back from the month files just written.
        let not_final = {
            let own_from = today - Duration::days(backfill::RUN_OWN_DAYS - 1);
            let mut months = vec![month_key(own_from)];
            if month_key(today) != months[0] {
                months.push(month_key(today));
            }
            let files: Vec<super::store::MonthFile> = months.iter().map(|m| store.read_month(id, m)).collect();
            let days: Vec<&super::Day> = files.iter().flat_map(|f| f.days.values()).collect();
            schedule::not_final_own(&days, today)
        };
        store.update_state(id, |st| {
            st.not_final = not_final.clone();
            st.last_run_at = Some(started);
            if whole {
                st.listed_at = Some(started);
            }
            st.last_error = error.clone();
            st.matched = listing.matched;
            st.skipped = listing.skipped.clone();
            st.skipped_count = listing.skipped_count;
            st.time_split = listing.time_split.len() as u64;
            st.months.extend(summaries);
            // The retry window's run never backfills: the backfill's status stays the last daily run's.
            if opts.retry_days.is_none() {
                st.backfill = out.backfill.clone();
            }
        })?;
        if opts.prune && out.error.is_none() && out.interrupted.is_none() {
            store.prune(id, &oldest)?;
        }
        let (bf_filled, bf_queued) = out.backfill.as_ref().map_or((0, 0), |b| (b.filled, b.queued));
        tracing::info!(cluster = %id, days = listing.days.len(), backfilled = bf_filled, backfill_queued = bf_queued,
                       backfill_paused = out.backfill.as_ref().is_some_and(|b| b.paused.is_some()),
                       error = error.as_deref().unwrap_or(""), "volume daily: run finished");
        Ok(out)
    }

    /* ---------------------------------------- the timer ---------------------------------------- */

    /// The once-a-day timer. Hosted only; started by the bridge binary.
    pub fn start_volume_daily(self: &Arc<Self>) {
        if !self.edition().schedules() || self.volume.store.is_none() {
            return;
        }
        let core = self.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(60));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                let now = crate::fleet::now_ms() as i64;
                if let Some(local) = windows::local_in(&chrono::Local, now) {
                    core.volume_tick(local, now).await;
                }
            }
        });
        // No `user`: nobody asked. hosted-check counts audit lines that name one.
        tracing::info!(target: "audit", "volume daily: timer started");
    }

    /// One tick, at the given local time: start every cluster whose run is due. Returns the
    /// clusters started. Public for the tests, which cannot wait for 06:00.
    #[doc(hidden)]
    pub async fn volume_tick_at(self: &Arc<Self>, local: NaiveDateTime) -> Vec<String> {
        let tick = schedule::local_to_ms(local).unwrap_or_else(|| crate::fleet::now_ms() as i64);
        self.volume_tick(local, tick).await
    }

    /// One tick at instant `tick` (epoch ms), whose server-local time is `local` — read from the
    /// instant (`windows::local_in`), so the hour a fall-back change repeats is told apart.
    async fn volume_tick(self: &Arc<Self>, local: NaiveDateTime, tick: i64) -> Vec<String> {
        use std::sync::atomic::Ordering;
        let Some(store) = &self.volume.store else { return vec![] };
        if self.volume.ticking.swap(true, Ordering::SeqCst) {
            return vec![];
        }
        struct Done<'a>(&'a std::sync::atomic::AtomicBool);
        impl Drop for Done<'_> {
            fn drop(&mut self) {
                self.0.store(false, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let _done = Done(&self.volume.ticking);
        // Outside the volume and retry windows nothing runs by itself — no run, no retry, no
        // backfill (docs/JOBS.md "Windows"). A person's run goes at any hour.
        let win = self.job_windows();
        let phase = win.phase(Job::Volume, local);
        let (session, open, closes, retry) = match phase {
            Phase::Main { session, open, closes } => (session, open, closes, false),
            Phase::Retry { session, open, closes } => (session, open, closes, true),
            Phase::Closed => return vec![],
        };
        // Stopped: nothing is marked, so the run happens on the first tick after the stop ends.
        // Paused (docs/JOBS.md): likewise — the day's run happens on the first tick after resume.
        if self.volume_stopped() || self.jobs.held(crate::jobs::VOLUME_DAILY).is_some() {
            return vec![];
        }
        // Most jobs at once (docs/JOBS.md "Governor"): no new run while the worker already runs
        // as many as `mostAtOnce` allows. Nothing is marked: the next tick runs what is due.
        if !self.governor_room(crate::jobs::VOLUME_DAILY) {
            return vec![];
        }
        let mut specs = self.all_specs();
        specs.sort_by(|a, b| a.id.cmp(&b.id));
        // A config file that cannot be read: nothing runs and nothing is marked, so the
        // first tick after it is fixed runs what is due. Each cluster says why.
        let raw = match self.volume_config().await {
            Ok(raw) => raw,
            Err(e) => {
                let mut told = 0;
                for spec in &specs {
                    if store.read_state(&spec.id).last_error.as_deref() != Some(e.as_str())
                        && store.update_state(&spec.id, |st| st.last_error = Some(e.clone())).is_ok()
                    {
                        told += 1;
                    }
                }
                if told > 0 {
                    tracing::warn!(error = %e, clusters = told, "volume daily: not run, the config file could not be read");
                }
                return vec![];
            }
        };
        // Each cluster at its own place in the first half of the window (jobs::spread,
        // docs/JOBS.md "Spread"): the fleet does not start in the same minute.
        let members = self.spread_members();
        let w = if retry { win.retry } else { win.volume };
        let session_key = day_key(session);
        let tries_key = phase.key().unwrap_or_else(|| session_key.clone());
        // The window's close on the process clock: what is left of it from this tick (the tick's
        // `local` is the clock in production; a test's ticks name their own time).
        let until_ms = windows::close_on_clock(tick, closes);
        let until = Some(until_ms);
        let closes_ms = windows::instant_in(&chrono::Local, closes);
        let now = tick;
        // Too little of the window left to do anything: nothing starts (docs/JOBS.md "Windows").
        if windows::left_in(&chrono::Local, tick, closes) < self.volume.min_left_ms.load(Ordering::SeqCst) {
            return vec![];
        }
        let mut started = vec![];
        for spec in specs {
            let id = spec.id;
            let r = self.volume_resolve(raw.as_ref(), Some(&id), None);
            let st = store.read_state(&id);
            let last = st.last_scheduled_day.as_deref().and_then(parse_day);
            // A backfill moved to the cluster's quietest hour (docs/JOBS.md "Quiet hours"): its
            // run goes when that hour comes — only ever inside a window (`volume_move_backfill`).
            if !retry && self.volume_quiet_backfill_due(&id, &spec.collection, &r.settings, local, session, until_ms) {
                started.push(id);
                continue;
            }
            if local < windows::place(open, &w, &members, &id) {
                continue;
            }
            // The volume window: once a session, until its run succeeds. The retry window: only a
            // cluster whose run did not succeed, or whose run left a day that may be final now and
            // is not — and only once it went through (docs/JOBS.md "Windows").
            let main_ok = last.is_some_and(|l| l >= session);
            if !retry && main_ok {
                continue;
            }
            // What the retry window's run searches, and nothing else (`schedule::retry_days`): the
            // days past finality left not final, and a failed volume run's own days. Never a backfill.
            let mut days = None;
            if retry {
                if st.retried.as_deref() == Some(session_key.as_str()) {
                    continue;
                }
                let main_open = session.and_time(win.volume.from);
                let utc = |t: NaiveDateTime| schedule::local_to_ms(t).map(schedule::utc_day);
                let main_failed = (!main_ok).then(|| (utc(main_open), utc(main_open + win.volume.length())));
                let main_failed = main_failed.map(|(a, b)| (a.unwrap_or(session), b.unwrap_or(session)));
                let want = schedule::retry_days(&st.not_final, now, main_failed);
                if want.is_empty() {
                    continue;
                }
                days = Some(want);
            }
            // 0.3.103: a failed try waits for its retry time (15 min, then hourly) — inside the window.
            if schedule::retry_pending(st.day_tries.as_ref(), &tries_key, now).is_some() {
                continue;
            }
            // Unreachable (the health check has no answer): not tried — one skipped part a window
            // says since when, never a failure (docs/JOBS.md "Unreachable clusters"). Back inside
            // the retry window, it is tried there.
            if let Some(since) = self.cluster_unreachable_since(&id) {
                self.jobs.skip_unreachable(crate::jobs::VOLUME_DAILY, crate::jobs::Trigger::Timer, &id, since, &tries_key, crate::fleet::now_ms());
                continue;
            }
            // Its heavy-job hours (Edit cluster › Collection): a hard rule that narrows the window.
            // Not marked, so it waits, with one deferred run saying until when.
            if let Some(why) = spec.collection.heavy_closed_why(local) {
                if !self.jobs.waiting(crate::jobs::VOLUME_DAILY, &id) {
                    let words = match spec.collection.heavy_hours.map(|h| h.next_open(local)).filter(|t| *t < closes) {
                        Some(t) => format!("{id} waits for {}: {why}", t.format("%H:%M")),
                        None => format!("{id} is not collected in this window ({}): {why}", w.text()),
                    };
                    let b = crate::jobs::load::Busy { cluster: id.clone(), signal: "hours".into(), reason: why.clone(), since: None };
                    self.jobs.defer_with(crate::jobs::VOLUME_DAILY, crate::jobs::Trigger::Timer, &b, Some(words), crate::fleet::now_ms());
                }
                continue;
            }
            self.jobs.ease_signal(crate::jobs::VOLUME_DAILY, &id, "hours");
            // Busy (docs/JOBS.md "Busy clusters"): not marked, so it waits, with one deferred
            // run saying why, and is collected on the first tick after it eases; the other
            // clusters carry on. At most 4 h (0.3.103): the wait's start is kept with the session's
            // tries, and past it the run goes anyway — the collection asks one thing at a time.
            let mut forced = false;
            if let Some(b) = self.cluster_busy(&id) {
                let since = match st.day_tries.as_ref().filter(|t| t.day == tries_key).and_then(|t| t.busy_since) {
                    Some(s) => s,
                    None => {
                        let _ = store.update_state(&id, |st| {
                            let mut t = schedule::DayTries::for_day(st.day_tries.as_ref(), &tries_key);
                            t.busy_since.get_or_insert(now);
                            st.day_tries = Some(t);
                        });
                        now
                    }
                };
                match schedule::busy_wait_until(since, now) {
                    Some(cap) => {
                        // The 4 h cap only speaks when it falls inside the window: a window never
                        // stretches for it (docs/JOBS.md "Windows").
                        let words = match closes_ms.filter(|close| cap < *close) {
                            Some(_) => format!("{id} is busy: {}; tried again when it eases, or at {} at the latest (after a 4 h wait it runs anyway, one request at a time)",
                                               b.reason, schedule::local_hhmm(cap)),
                            None => format!("{id} is busy: {}; tried again when it eases while this window is open (until {}), else in the {}",
                                            b.reason, closes.format("%H:%M"),
                                            if retry { "next day's volume window".to_string() } else { format!("retry window ({})", win.retry.text()) }),
                        };
                        self.jobs.defer_with(crate::jobs::VOLUME_DAILY, crate::jobs::Trigger::Timer, &b, Some(words), crate::fleet::now_ms());
                        continue;
                    }
                    None => {
                        tracing::warn!(cluster = %id, reason = %b.reason, "volume daily: busy for 4 h; the day's run goes anyway, one request at a time");
                        forced = true;
                    }
                }
            }
            self.jobs.eased(crate::jobs::VOLUME_DAILY, &id);
            let begin = {
                let mut runs = self.volume.runs.lock();
                let r = runs.entry(id.clone()).or_default();
                !r.running && {
                    r.running = true;
                    r.done = 0;
                    r.total = 0;
                    true
                }
            };
            if !begin {
                continue;
            }
            // The try is counted before the run, with its retry time: a run that takes the process
            // down is a failed try, tried again on the same rule — not again by every restart. The
            // session itself is marked only when the run succeeds (`volume_spawn`).
            if store.update_state(&id, |st| {
                let mut t = schedule::DayTries::for_day(st.day_tries.as_ref(), &tries_key);
                t.begin(now);
                // A busy wait ends when a run begins: a later busy spell waits its own 4 h, not
                // what is left of one from hours before.
                t.busy_since = None;
                st.day_tries = Some(t);
            }).is_err() {
                if let Some(r) = self.volume.runs.lock().get_mut(&id) {
                    r.running = false;
                }
                continue;
            }
            let prune = !retry && self.volume_prunes(&r);
            // One run of the daily job for the clusters it starts, joined by any it starts while
            // some still collect (each cluster has its own place in the window).
            let part = self.jobs.join(crate::jobs::VOLUME_DAILY, crate::jobs::Trigger::Timer, &id, crate::fleet::now_ms());
            let sch = Scheduled { day: session_key.clone(), tries_key: tries_key.clone(), retry, forced, days, until, closes_at: closes_ms };
            self.volume_spawn(id.clone(), r.settings, prune, Some(sch), Some(part), None);
            started.push(id);
        }
        started
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Datelike;

    #[test]
    fn next_run_summary_says_every_cluster_only_when_they_all_say_it() {
        let n = |v: &[(&str, Option<i64>, Option<&str>)], limited: bool| next_run_summary(v.iter().map(|(a, t, b)| (a.to_string(), *t, b.map(String::from))).collect(), limited);
        assert_eq!(n(&[("prod", None, Some("off")), ("edge", None, Some("off"))], false), (None, Some("off (every cluster)".into())));
        assert_eq!(n(&[("prod", None, Some("off"))], false), (None, Some("off".into())), "one cluster: no suffix");
        assert_eq!(n(&[("prod", None, Some("off")), ("edge", None, Some("skipped: unreachable since 03:10"))], false),
                   (None, Some("prod: off; edge: skipped: unreachable since 03:10".into())), "one cluster's reason is never every cluster's");
        assert_eq!(n(&[("prod", None, None), ("edge", None, Some("off"))], false), (None, Some("edge: off".into())));
        assert_eq!(n(&[("prod", Some(5), None), ("edge", Some(3), Some("x"))], false), (Some(3), None));
        assert_eq!(n(&[("prod", None, None)], false), (None, None));
        assert_eq!(n(&[], false), (None, None));
    }

    /// A caller scoped to one cluster of three (security review 2026-12-04): what is said comes
    /// from that cluster alone — its own time or its own note, never "(every cluster)" for the
    /// others' reasons, never their names or their times.
    #[test]
    fn next_run_summary_of_a_caller_who_sees_one_cluster_of_three() {
        let three = [("a", None, Some("off")), ("b", Some(7), Some("skipped: unreachable since 03:10")), ("c", None, Some("skipped: unreachable since 03:10"))];
        let only = |seen: &[&str], limited: bool| next_run_summary(three.iter().filter(|(id, _, _)| seen.contains(id))
            .map(|(a, t, b)| (a.to_string(), *t, b.map(String::from))).collect(), limited);
        assert_eq!(only(&["a"], true), (None, Some("off".into())), "a's note only: not b's time, not 'every cluster'");
        assert_eq!(only(&["c"], true), (None, Some("skipped: unreachable since 03:10".into())));
        assert_eq!(only(&["a", "c"], true), (None, Some("a: off; c: skipped: unreachable since 03:10".into())));
        let same = [("a", None, Some("off")), ("c", None, Some("off"))];
        let two = next_run_summary(same.iter().map(|(a, t, b)| (a.to_string(), *t, b.map(String::from))).collect(), true);
        assert_eq!(two, (None, Some("off (all 2 clusters you see)".into())), "never a claim about the clusters the caller does not see");
        assert_eq!(only(&[], true), (None, Some("no cluster you can see is collected".into())), "names none");
    }
    use crate::volume::schedule::months_between;
    use crate::volume::{DAILY_COLUMNS, DAILY_HIDDEN};

    #[test]
    fn months_between_covers_every_month_once() {
        let d = |s: &str| parse_day(s).unwrap();
        assert_eq!(months_between(d("2026-10-29"), d("2026-10-29")), vec!["2026-10"]);
        assert_eq!(months_between(d("2026-01-31"), d("2026-03-01")), vec!["2026-01", "2026-02", "2026-03"]);
        assert_eq!(months_between(d("2025-11-15"), d("2026-02-10")), vec!["2025-11", "2025-12", "2026-01", "2026-02"]);
        let long = months_between(d("2024-01-01"), d("2026-12-31"));
        assert_eq!(long.len(), 36);
        assert_eq!(long.first().map(String::as_str), Some("2024-01"));
        assert_eq!(long.last().map(String::as_str), Some("2026-12"));
    }

    /// The cards do not depend on the table's window: 14 days with a 3-day average on the
    /// 29th still sum the whole month and 30 days of event bytes; the rows stay 14.
    #[test]
    fn the_cards_read_past_a_short_window() {
        let root = std::env::temp_dir().join(format!("ep-volume-view-{}-{}", std::process::id(), now_ms()));
        let store = Store::new(root.clone());
        let d = |s: &str| parse_day(s).unwrap();
        let mut by_month: BTreeMap<String, super::super::store::MonthFile> = BTreeMap::new();
        // 2026-09-25 .. 2026-10-29: 100 bytes primary and 10 event bytes a day.
        let mut day = d("2026-09-25");
        while day <= d("2026-10-29") {
            let f = by_month.entry(month_key(day)).or_insert_with(|| super::super::store::MonthFile { version: 1, ..Default::default() });
            f.days.insert(day_key(day), super::super::Day {
                day: day_key(day), is_final: day < d("2026-10-29"), live: true, indices: 1, pri_bytes: Some(100), total_bytes: Some(200),
                docs: Some(1), event_bytes: Some(10), ..Default::default()
            });
            day += Duration::days(1);
        }
        for (m, f) in &by_month {
            store.write_month("prod", m, f).unwrap();
        }
        let v = daily_view(&store, "prod", &VolumeSettings::default(), 14, 3, None, d("2026-10-29"));
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(v["days"].as_array().unwrap().len(), 14, "the rows are the window's");
        assert_eq!(v["totals"]["priBytes"], 1400, "and so is the totals row");
        assert_eq!(v["cards"]["monthSoFar"]["value"], 2800, "1 Oct .. 28 Oct, not only the window and its average days");
        assert_eq!(v["cards"]["eventBytes30"]["value"], 300, "29 Sep .. 28 Oct");
        assert_eq!(v["cards"]["eventBytes30"]["daysMeasured"], 30);
        assert_eq!(v["cards"]["average"]["value"], 100);
        assert_eq!(v["days"][0]["day"], "2026-10-16");
        assert_eq!(v["days"][0]["avg"], 100, "the first row's average still has its 3 days before");
    }

    /// What a run does with a listing on `today` (docs/VOLUME.md "Each run, per cluster",
    /// step 1, and the search marking past days final), on an empty record: the months it
    /// picks, each day in its own month file, and every open day searched.
    fn collect_on(store: &Store, id: &str, cat: &Value, today: NaiveDate, keep_months: u32) {
        // The built-in pattern (logstash-*): these names carry their day, as under the format.
        let ind = Indices::from_settings(&VolumeSettings::default()).unwrap();
        let listing = collect::read_cat(cat, &ind);
        assert!(listing.time_split.is_empty());
        let oldest = month_key(schedule::oldest_kept_month(today, keep_months));
        for m in months_to_refresh(|| store.months(id), &listing, &Split::None, None, &oldest) {
            let mut file = store.read_month(id, &m);
            collect::apply_totals(&mut file.days, &m, &listing, &Split::None, 1);
            for (k, d) in file.days.iter_mut() {
                let date = parse_day(k).unwrap();
                assert!(collect::needs_search(d, listing.days.get(&date), false), "{k} is searched on {today}");
                assert_eq!(collect::not_searched_why(d, listing.days.get(&date), &Split::None, today), None);
                d.is_final = date < today;
                d.docs = Some(1);
            }
            store.write_month(id, &m, &file).unwrap();
        }
        store.prune(id, &oldest).unwrap();
    }

    /// 45 days of `logstash-<src>-YYYY.MM.DD` ending on `today`, as tools/mock-es.mjs lists
    /// them: two sources, 100 + 50 bytes primary a day.
    fn cat_45_days(today: NaiveDate) -> Value {
        let rows: Vec<Value> = (0..45).flat_map(|n| {
            let d = today - Duration::days(n);
            [("acme", 100), ("beta", 50)].map(|(src, b)| json!({
                "index": format!("logstash-{src}-{}", d.format("%Y.%m.%d")), "status": "open",
                "docs.count": "1", "pri.store.size": b.to_string(), "store.size": (b * 2).to_string(),
            }))
        }).collect();
        Value::Array(rows)
    }

    /// The first of a month, the last of one and New Year's Day: the record a run makes on
    /// that day is the whole window, today included, read across the month (and year)
    /// boundary; "This month so far" starts again on the 1st and yesterday is the last day
    /// of the month before.
    #[test]
    fn the_record_reads_across_month_and_year_ends() {
        let d = |s: &str| parse_day(s).unwrap();
        for (today, months, month_so_far) in [
            ("2026-11-01", vec!["2026-09", "2026-10", "2026-11"], None),
            ("2026-10-31", vec!["2026-09", "2026-10"], Some(30 * 150)),
            ("2027-01-01", vec!["2026-11", "2026-12", "2027-01"], None),
            ("2026-12-31", vec!["2026-11", "2026-12"], Some(30 * 150)),
        ] {
            let today = d(today);
            let root = std::env::temp_dir().join(format!("ep-volume-edge-{}-{}-{today}", std::process::id(), now_ms()));
            let store = Store::new(root.clone());
            collect_on(&store, "prod", &cat_45_days(today), today, 13);
            let kept = store.months("prod");
            let st = ClusterState {
                months: kept.iter().map(|m| (m.clone(), derive::month_summary(m, &store.read_month("prod", m).days))).collect(),
                ..ClusterState::default()
            };
            let monthly = Core::month_rows(&store, "prod", &st, &VolumeSettings::default(), 36, today);
            let v = daily_view(&store, "prod", &VolumeSettings::default(), 30, 7, None, today);
            let one = daily_view(&store, "prod", &VolumeSettings::default(), 30, 7, Some("beta"), today);
            // keepMonths 1 keeps only the current month: on the 1st that is today alone.
            let root1 = root.with_extension("keep1");
            let store1 = Store::new(root1.clone());
            collect_on(&store1, "prod", &cat_45_days(today), today, 1);
            let v1 = daily_view(&store1, "prod", &VolumeSettings::default(), 30, 7, None, today);
            let _ = std::fs::remove_dir_all(&root);
            let _ = std::fs::remove_dir_all(&root1);

            assert_eq!(kept, months, "{today}: one file per month the 45 days touch");
            let rows = v["days"].as_array().unwrap();
            assert_eq!(rows.len(), 30, "{today}: 30 rows");
            assert_eq!(rows[0]["day"], day_key(today - Duration::days(29)), "{today}: the oldest row");
            assert_eq!(rows[29]["day"], day_key(today), "{today}: today is the newest row");
            assert_eq!(rows[29]["final"], false, "{today}: today is not final");
            assert_eq!(rows[28]["final"], true, "{today}: yesterday is");
            assert_eq!(rows[29]["priBytes"], 150);
            assert_eq!(v["window"]["to"], day_key(today));
            assert_eq!(v["totals"]["priBytes"], 30 * 150);
            assert_eq!(v["cards"]["yesterday"]["day"], day_key(today - Duration::days(1)));
            assert_eq!(v["cards"]["yesterday"]["value"], 150);
            assert_eq!(v["cards"]["average"]["daysWithData"], 7);
            assert_eq!(v["cards"]["monthSoFar"]["month"], month_key(today));
            assert_eq!(v["cards"]["monthSoFar"]["value"].as_u64(), month_so_far, "{today}: this month's finished days; on the 1st there is none");
            let last = monthly.last().unwrap();
            assert_eq!(last["month"], month_key(today));
            assert_eq!(last["daysWithData"].as_i64(), Some(today.day() as i64 - 1), "{today}: the Monthly row counts the finished days the card counts");
            assert_eq!(last["priBytes"].as_u64(), month_so_far, "{today}: and the same size");
            assert_eq!(last["finalDays"].as_i64(), Some(today.day() as i64 - 1));
            assert_eq!(v["sources"], json!(["acme", "beta"]));
            assert_eq!(one["days"].as_array().unwrap().len(), 30, "{today}: a source's rows too");
            assert_eq!(one["totals"]["priBytes"], 30 * 50);
            let first = NaiveDate::parse_from_str(&format!("{}-01", month_key(today)), "%Y-%m-%d").unwrap();
            assert_eq!(v1["days"].as_array().unwrap().len() as i64, ((today - first).num_days() + 1).min(30),
                "{today}: keepMonths 1 keeps the current month, today included");
        }
    }

    #[test]
    fn the_pattern_preview_counts_dated_and_time_split() {
        let ind = |day_from| Indices { naming: collect::Naming::Pattern(collect::IndexPattern::new("logstash-*").unwrap()),
                                       day_from, time_field: String::new() };
        let rows = json!([{ "index": "logstash-win-2026.10.20" }, { "index": "logstash-app" },
                          { "index": "logstash-linux-2026.10.21" }, { "index": "logstash-linux-2026.10" }]);
        let v = pattern_preview(&rows, &ind(settings::DayFrom::Name));
        assert_eq!(v, json!({ "ok": true, "matched": 4, "dated": 2, "undated": 2,
                              "datedExample": "logstash-linux-2026.10.21", "undatedExample": "logstash-app" }));
        let t = pattern_preview(&rows, &ind(settings::DayFrom::Time));
        assert_eq!((t["dated"].as_u64(), t["undated"].as_u64(), t["datedExample"].clone()), (Some(0), Some(4), Value::Null));
        let none = pattern_preview(&json!([]), &ind(settings::DayFrom::Name));
        assert_eq!(none, json!({ "ok": true, "matched": 0, "dated": 0, "undated": 0, "datedExample": null, "undatedExample": null }),
                   "matching nothing is an answer");
    }

    /// Review round 4: the window closing before `_field_caps` answered (step 2) overwrote an
    /// earlier error — the time split's `_field_caps` failing — and with no own day to search the
    /// run counted as a clean backfill cut. The states as `collect` builds them on that path.
    /// (Through a cluster it takes the close landing between the split's failed `_field_caps` and
    /// step 2's check, with no request between them: not reachable on time from a test server.)
    #[test]
    fn a_close_before_field_caps_keeps_the_first_error() {
        let closed = crate::jobs::windows::WINDOW_CLOSED.to_string();
        let mut c = Collected { own_left: Some(0), ..Default::default() };
        c.error.get_or_insert_with(|| "indices split by time not counted: _field_caps: 500".into());
        c.stopped_before(closed.clone(), "_field_caps");
        assert_eq!(c.error.as_deref(), Some(format!("indices split by time not counted: _field_caps: 500; {closed} before _field_caps answered").as_str()));
        assert_eq!(c.failed_before_stop.as_deref(), Some("indices split by time not counted: _field_caps: 500"));
        assert!(!c.backfill_cut(), "an error before the close: not a finished run, the retry window reads it");
        // Without one, it is the clean cut.
        let mut clean = Collected { own_left: Some(0), ..Default::default() };
        clean.stopped_before(closed.clone(), "_field_caps");
        assert_eq!(clean.error.as_deref(), Some(format!("{closed} before _field_caps answered").as_str()));
        assert!(clean.backfill_cut());
    }

    #[test]
    fn the_reports_tables_have_layouts_with_cluster_first() {
        let c = Core::layout_whole("capacity", None);
        assert_eq!(c["order"][0], "cluster");
        assert_eq!(c["order"].as_array().unwrap().len(), crate::volume::CAPACITY_COLUMNS.len());
        let o = Core::layout_whole("overview", Some(&json!({ "order": ["yesterday", "cluster"], "hidden": ["cluster", "type"] })));
        assert_eq!((o["order"][0].as_str(), o["order"][1].as_str()), (Some("cluster"), Some("yesterday")), "cluster locked first");
        assert_eq!(o["hidden"], json!(["type"]), "and never hidden");
        assert!(Core::layout_table("nope").is_none());
    }

    #[test]
    fn a_layout_is_made_whole() {
        let l = Core::layout_whole("daily", Some(&json!({ "order": ["docs", "day", "nope", "docs"], "hidden": ["topTag"], "labels": { "docs": "Events", "nope": "x" } })));
        let order: Vec<&str> = l["order"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        assert_eq!(&order[..3], &["docs", "day", "indices"]);
        assert_eq!(order.len(), DAILY_COLUMNS.len());
        assert_eq!(l["hidden"], json!(["topTag"]));
        assert_eq!(l["labels"], json!({ "docs": "Events" }));
        assert_eq!(Core::layout_whole("monthly", None)["hidden"], json!(crate::volume::MONTHLY_HIDDEN));
        assert_eq!(Core::layout_whole("daily", None)["hidden"], json!(DAILY_HIDDEN));
    }

    /// A month summary made under an older rule of "final" is not read as kept: the Monthly views
    /// work that month out again from its file, by the rule in force, until the next run writes
    /// the summary again. The days are as collectors wrote them — one final by a whole read
    /// (0.3.105), one 0.3.103 left not final in its words when its indices all went — and the old
    /// summary's count is set apart from the file's, to show which of the two is read.
    #[test]
    fn a_month_summed_under_the_old_rule_of_final_is_worked_out_again() {
        let d = |s: &str| parse_day(s).unwrap();
        let root = std::env::temp_dir().join(format!("ep-volume-rule-{}-{}", std::process::id(), now_ms()));
        let store = Store::new(root.clone());
        let mut f = super::super::store::MonthFile::default();
        f.days.insert("2026-10-20".into(), super::super::Day { day: "2026-10-20".into(), is_final: true, live: true, indices: 2,
            pri_bytes: Some(10), total_bytes: Some(20), docs: Some(5), totals_at: 1, aggregated_at: Some(1), sized_whole: true,
            read_whole: true, ..Default::default() });
        f.days.insert("2026-10-21".into(), super::super::Day { day: "2026-10-21".into(), is_final: false, live: false, indices: 2,
            pri_bytes: Some(10), total_bytes: Some(20), docs: Some(5), totals_at: 1, aggregated_at: Some(1), sized_whole: true,
            error: Some("its indices went before the day was aggregated as final: the figures are the last ones measured".into()),
            ..Default::default() });
        store.write_month("prod", "2026-10", &f).unwrap();
        let mut old = derive::month_summary("2026-10", &f.days);
        (old.rule, old.final_days) = (0, Some(2));
        let st = ClusterState { months: [("2026-10".to_string(), old.clone())].into(), ..ClusterState::default() };
        let rows = Core::month_rows(&store, "prod", &st, &VolumeSettings::default(), 36, d("2026-11-15"));
        assert_eq!(rows[0]["finalDays"], 1, "the short day is not final: {}", rows[0]);
        old.rule = derive::SUMMARY_RULE;
        let st = ClusterState { months: [("2026-10".to_string(), old)].into(), ..ClusterState::default() };
        assert_eq!(Core::month_rows(&store, "prod", &st, &VolumeSettings::default(), 36, d("2026-11-15"))[0]["finalDays"], 2,
                   "a summary of this rule is read as kept");
        assert_eq!(derive::month_summary("2026-10", &store.read_month("prod", "2026-10").days).final_days, Some(1));
        let _ = std::fs::remove_dir_all(&root);
    }
}
