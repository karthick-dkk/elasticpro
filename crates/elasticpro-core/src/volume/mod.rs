//! The daily index-volume record (docs/VOLUME.md is the contract; read it first).
//!
//! Once a day — hosted only, at `collectAt` server local time — and whenever somebody
//! presses Refresh now, the core asks each cluster: `_cat/indices` on the index pattern
//! (sizes per day, from the dates in the index names), `_field_caps` (which field each
//! breakdown row resolves to), one `date_histogram` when some index has no date in its name
//! (the days its documents fall on), and one aggregation search per day that is not
//! finished yet. What comes back is kept on disk per cluster and month, so the record outlives the
//! indices it was measured from: a day whose indices were deleted stays, `live: false`.
//!
//! The figures the pages, the CSV and the mails show are worked out here, once
//! (`derive`). None of them does the arithmetic again — that is this codebase's named
//! recurring failure, and a size per day is exactly the kind of figure it drifted on.
//!
//! ```text
//!   tick (60 s, hosted) ─┐            VOLUME_RUN (anyone, ≤ 1/min/cluster) ─┐
//!                        └── due? ──▶ run(cluster) ◀────────────────────────┘
//!                                      ├── _cat/indices/<pattern>  totals, live flags
//!                                      ├── _field_caps             rows (and time field) resolved
//!                                      ├── date_histogram          days of the time-split indices
//!                                      │                           (only when some index has no date)
//!                                      ├── _search × unfinished    docs, sums, terms
//!                                      ├── backfill × ≤ perRun     older missing days, oldest first,
//!                                      │                           each after a calm thread-pool reading
//!                                      └── month files + state.json, then prune
//! ```
//!
//! Memory: production runs under a 1 GB limit, so nothing here holds the record between
//! requests. Each message reads the month files it needs and lets them go; the all-cluster
//! Monthly view reads only `state.json`, where the month summaries are kept.

pub mod backfill;
pub mod collect;
pub mod derive;
pub mod schedule;
pub mod settings;
pub mod shared;
pub mod store;
pub(crate) mod run;

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub use settings::{SizeBasis, VolumeSettings};

/// The breakdown rows, in the order the pages list them. `extra` is the one whose name
/// the operator chooses (`extra.name`).
pub const FIELD_KEYS: [&str; 5] = ["tag", "forwarder", "sourceHost", "sourceIp", "extra"];

/// Columns of the Daily table, in their default order: the ones Reports › Daily & monthly
/// shows first (docs/REPORTS.md: every size is event_logsize), then the ones hidden by
/// default. Index store size (`priBytes`, `totalBytes`) belongs to Measure size and is hidden.
pub const DAILY_COLUMNS: &[&str] = &[
    "day", "indices", "docs", "eventBytes", "changeVsAvg",
    "topExtra", "topSourceHost", "topForwarder", "topTag", "topSourceIp", "subBytes", "priBytes", "totalBytes",
];
pub const DAILY_HIDDEN: &[&str] = &[
    "topExtra", "topSourceHost", "topForwarder", "topTag", "topSourceIp", "subBytes", "priBytes", "totalBytes",
];
/// Columns of the Monthly table, in their default order, the same way round.
pub const MONTHLY_COLUMNS: &[&str] = &[
    "month", "daysWithData", "docs", "eventBytes", "peakDay",
    "topExtra", "topSourceHost", "topForwarder", "subBytes", "from", "priBytes", "avgPerDay",
];
pub const MONTHLY_HIDDEN: &[&str] = &["topExtra", "topSourceHost", "topForwarder", "subBytes", "from", "priBytes", "avgPerDay"];

/// Columns of Reports › Capacity & retention's *Storage plan* table (docs/REPORTS.md
/// board 4), in their default order. `cluster` is always first and cannot be hidden.
pub const CAPACITY_COLUMNS: &[&str] = &[
    "cluster", "perDay", "buffered", "liveRetention", "livePolicy", "liveDisk", "liveRequired", "liveShortfall",
    "backupPolicy", "backupDisk", "backupRequired", "backupShortfall",
];
/// Columns of Reports › Overview's *By cluster* table (docs/REPORTS.md board 1), in their
/// default order. `cluster` is always first and cannot be hidden.
pub const OVERVIEW_COLUMNS: &[&str] = &[
    "cluster", "type", "yesterday", "avg7", "vsAvg", "monthSoFar", "diskUsed", "diskLasts", "liveRetention",
    "backups", "daily",
];

/// A table `VOLUME_LAYOUT_GET/SET` keeps a shared layout for.
pub struct LayoutTable {
    pub name: &'static str,
    /// Its columns, in their default order.
    pub columns: &'static [&'static str],
    /// Hidden by default.
    pub hidden: &'static [&'static str],
    /// Always first and always shown.
    pub locked: Option<&'static str>,
}

/// Every table with a shared layout. Any other table name is refused.
pub const LAYOUT_TABLES: &[LayoutTable] = &[
    LayoutTable { name: "daily", columns: DAILY_COLUMNS, hidden: DAILY_HIDDEN, locked: None },
    LayoutTable { name: "monthly", columns: MONTHLY_COLUMNS, hidden: MONTHLY_HIDDEN, locked: None },
    LayoutTable { name: "capacity", columns: CAPACITY_COLUMNS, hidden: &[], locked: Some("cluster") },
    LayoutTable { name: "overview", columns: OVERVIEW_COLUMNS, hidden: &[], locked: Some("cluster") },
];

/// A column's name when the shared layout gives it none (`labels` in `VOLUME_LAYOUT_*`).
/// One definition for every place that writes a header: the report's sheets now, the pages
/// when they ask. `extra` is the operator's name for the extra breakdown (`extra.name`).
pub fn column_label(table: &str, key: &str, extra: &str) -> String {
    let fixed = match (table, key) {
        (_, "topExtra") => return format!("Top {extra}"),
        ("daily", "day") => "Day",
        ("monthly", "month") => "Month",
        ("monthly", "daysWithData") => "Days with data",
        ("monthly", "avgPerDay") => "Average per day",
        ("monthly", "peakDay") => "Peak day",
        ("monthly", "from") => "Kept record days",
        (_, "indices") => "Indices",
        (_, "docs") => "Documents",
        (_, "priBytes") => "Primary size",
        (_, "totalBytes") => "Total size",
        (_, "eventBytes") => "Event bytes",
        (_, "subBytes") => "Sub size",
        (_, "changeVsAvg") => "Change vs average %",
        (_, "topSourceHost") => "Top source host",
        (_, "topForwarder") => "Top forwarder",
        (_, "topTag") => "Top tag",
        (_, "topSourceIp") => "Top source IP",
        _ => key,
    };
    fixed.to_string()
}

/// One day of one cluster, as kept. `None` is "not measured" all the way to the page,
/// which renders it as such and never as 0.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Day {
    /// `YYYY-MM-DD`, the date in the index names.
    pub day: String,
    /// Aggregated after the day was over (UTC). A final day is never asked again.
    #[serde(rename = "final")]
    pub is_final: bool,
    /// The day still has indices. Once false it is never changed again: the record is
    /// all that is left of it.
    pub live: bool,
    pub aggregated_at: Option<i64>,
    pub totals_at: i64,
    /// Indices that count on this day: the ones dated by name, plus the time-split ones
    /// that had documents on it (`unmeasured_size_indices`).
    pub indices: u64,
    /// `_cat/indices` sizes of the indices dated by name on this day. `None` when the day
    /// has none (every document came from indices split by time, whose size per day
    /// Elasticsearch does not report). Never the whole day's size while
    /// `unmeasured_size_indices` > 0: read it through `Day::sizes`.
    pub pri_bytes: Option<u64>,
    pub total_bytes: Option<u64>,
    pub docs: Option<u64>,
    pub event_bytes: Option<u64>,
    pub sub_bytes: Option<u64>,
    /// Indices split into days by time that had documents on this day (from its search):
    /// their documents and event bytes are in the figures, their size is not in
    /// `pri_bytes`/`total_bytes`. 0 on a day dated by name only, and on every record
    /// written before 0.3.53.
    #[serde(default)]
    pub unmeasured_size_indices: u64,
    /// Indices dated on this day whose size `_cat` could not give (closed, red): no figure is
    /// not 0 bytes, so the day's size is not measured while there is one (`Day::sizes`).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub unreadable_indices: u64,
    /// Of the indices dated on this day, how many were closed when it was searched: their
    /// documents are in no figure, and the day is not final.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub closed_indices: u64,
    /// Of the indices recorded on a final day, how many the cluster no longer has, or can no
    /// longer size: the figures are the recorded ones.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub gone_indices: u64,
    /// Of the indices dated on this day, how many were deleted before a final read (0.3.104).
    /// What they held is in no read that can still be taken: the day is never final again and is
    /// not searched again (a read now would count only what is left); its figures stay the last
    /// ones measured, while every index was there. Once above 0 it never goes back.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub gone_before_final: u64,
    /// The sizes are of every index dated on the day. A record of before 0.3.89 does not say so:
    /// a closed index was 0 bytes in its sum.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sized_whole: bool,
    /// Documents that carry no event size / sub size: in no sum. `None`: not counted (before
    /// 0.3.89, or the field did not resolve).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_missing_docs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sub_missing_docs: Option<u64>,
    #[serde(default)]
    pub sources: BTreeMap<String, SourceTotals>,
    #[serde(default)]
    pub fields: BTreeMap<String, FieldAgg>,
    pub error: Option<String>,
}

impl Day {
    /// The day's primary and total size **as a figure for the whole day**: `None` (not
    /// measured) while any index that counts on it was split by time or has no size. The one
    /// definition every derived figure reads (`derive`); the record itself keeps the rest.
    pub fn sizes(&self) -> (Option<u64>, Option<u64>) {
        whole(self.pri_bytes, self.total_bytes, self.unmeasured_size_indices + self.unreadable_indices)
    }

    /// Why this day's figures cannot be final, whatever is read now — `None` when nothing in the
    /// record stands in the way (docs/VOLUME.md "Final means complete"). The one rule for the
    /// collector (`collect::apply_search` never makes such a day final) and for records kept by
    /// an older version (`settle`):
    ///
    /// * indices deleted before a final read (`gone_before_final`);
    /// * indices closed when it was read (`closed_indices`): their documents are in no figure;
    /// * indices `_cat` could not size or that are red (`unreadable_indices`): the read did not
    ///   reach them, or not all of them;
    /// * a size of 0 bytes kept before 0.3.89: its indices were closed, and summed as 0.
    ///
    /// Documents that carry no event size are not here: that is what the data holds, and the
    /// sum over the ones that carry it is exact (`event_missing_docs`, said beside the figure).
    /// Nor is `live: false` — a final day's indices may go after its final read; one that went
    /// before is never made final (`collect::apply_totals`).
    pub fn final_blocked(&self) -> Option<String> {
        let dated = self.indices.saturating_sub(self.unmeasured_size_indices);
        if self.gone_before_final > 0 {
            return Some(deleted_before_final_note(Some((self.gone_before_final, dated))));
        }
        if self.closed_indices > 0 {
            return Some(closed_note(self.closed_indices, dated));
        }
        if self.unreadable_indices > 0 {
            return Some(format!("{} of its {} indices could not be read (closed or red): their documents may be in no \
                                 figure; asked again on the next run", self.unreadable_indices, dated));
        }
        if !self.sized_whole && self.pri_bytes == Some(0) && self.total_bytes == Some(0) && dated > 0 {
            return Some("its indices were closed when it was read: their documents are in no figure; asked again on the next run".into());
        }
        None
    }

    /// Read a kept day by the rule in force: a day an older version marked final although its
    /// figures leave indices out (`final_blocked`) is **not final**, says why, and — while its
    /// indices are on the cluster — is read again by the next run. Applied wherever a day is read
    /// (`store::Store::read_month`, the history store's read-back) and after the collector's
    /// listing is applied, so no view, file or sum counts such a day as final. A day whose
    /// indices all went before it was final gets the words of 0.3.104. `true` when it changed.
    pub fn settle(&mut self) -> bool {
        if !self.is_final {
            let old = self.error.as_deref().is_some_and(|e| e.starts_with("its indices went before"));
            if !self.live && old {
                self.error = Some(deleted_before_final_note(None));
                return true;
            }
            return false;
        }
        let Some(why) = self.final_blocked() else { return false };
        self.is_final = false;
        self.error = Some(if self.live { why } else { format!("{}; {why}", deleted_before_final_note(None)) });
        true
    }
}

/// Why a day whose indices were deleted before a final read is not final: `Some((gone, of))`
/// when some of them went, `None` when all did. The figures are the last ones measured.
pub fn deleted_before_final_note(some: Option<(u64, u64)>) -> String {
    match some {
        Some((gone, of)) => format!("{DELETED_BEFORE_FINAL}: {gone} of its {of} indices; the figures are the last ones measured, \
                                     and a read now would count only what is left"),
        None => format!("{DELETED_BEFORE_FINAL}: the figures are the last ones measured"),
    }
}

/// The words every note about indices deleted before a final read starts with.
pub const DELETED_BEFORE_FINAL: &str = "not final: indices deleted before the final read";

/// Why a day read with closed indices is not final, and what makes it so.
pub fn closed_note(closed: u64, of: u64) -> String {
    format!("{closed} of its {of} indices closed: their documents are in no figure; open the index to have the day \
             measured (asked again when it is open)")
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

impl SourceTotals {
    /// As `Day::sizes`, for one source.
    pub fn sizes(&self) -> (Option<u64>, Option<u64>) {
        whole(self.pri_bytes, self.total_bytes, self.unmeasured_size_indices + self.unreadable_indices)
    }
}

/// An index always takes some bytes on disk: a day "of 0 bytes" is a record of before 0.3.89
/// whose indices were all closed.
fn whole(pri: Option<u64>, total: Option<u64>, unmeasured: u64) -> (Option<u64>, Option<u64>) {
    if unmeasured > 0 || (pri == Some(0) && total == Some(0)) {
        (None, None)
    } else {
        (pri, total)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceTotals {
    pub indices: u64,
    pub pri_bytes: Option<u64>,
    pub total_bytes: Option<u64>,
    pub docs: Option<u64>,
    pub event_bytes: Option<u64>,
    pub sub_bytes: Option<u64>,
    #[serde(default)]
    pub unmeasured_size_indices: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub unreadable_indices: u64,
}

/// One breakdown row on one day. `error` set means the field could not be resolved: the
/// counts beside it are not measurements and nothing reads them as such.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FieldAgg {
    pub field: Option<String>,
    pub error: Option<String>,
    #[serde(default)]
    pub top: Vec<TopValue>,
    pub other_docs: u64,
    pub missing_docs: u64,
    pub other_event_bytes: Option<u64>,
    pub missing_event_bytes: Option<u64>,
    pub other_sub_bytes: Option<u64>,
    pub missing_sub_bytes: Option<u64>,
    /// How far each value's document count may be off (`doc_count_error_upper_bound` of the
    /// terms aggregation); 0 is exact. `None`: not recorded (before 0.3.89).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_bound: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TopValue {
    pub value: String,
    pub docs: u64,
    pub event_bytes: Option<u64>,
    pub sub_bytes: Option<u64>,
}

/// What one run of one cluster is doing right now. In memory on purpose: it is about
/// this process, and a restart that forgot it would be telling the truth.
#[derive(Clone, Debug, Default)]
pub(crate) struct RunState {
    pub running: bool,
    pub done: u64,
    pub total: u64,
    /// When `VOLUME_RUN` last started this cluster, for the once-a-minute limit.
    pub asked_at: Option<u64>,
}

/// The core's handle on the record: the store, and the runs in progress.
pub struct Volume {
    pub(crate) store: Option<store::Store>,
    pub(crate) runs: parking_lot::Mutex<std::collections::HashMap<String, RunState>>,
    /// At most two clusters at once, whoever started them. Within a cluster everything is
    /// sequential, so a cluster never sees more than one of these requests at a time.
    pub(crate) permits: std::sync::Arc<tokio::sync::Semaphore>,
    /// One tick at a time: a tick that is still deciding when the next fires does nothing.
    pub(crate) ticking: std::sync::atomic::AtomicBool,
    /// A backfill paused for query pressure, moved to its cluster's quietest hour (docs/JOBS.md
    /// "Quiet hours"): when, server local time. In memory.
    pub(crate) backfill_quiet: parking_lot::Mutex<std::collections::HashMap<String, chrono::NaiveDateTime>>,
    /// The index list and field mapping the daily volume collection read, for the hosts
    /// collection of the same cluster to use (`shared`, docs/VOLUME.md "Shared reads").
    pub(crate) shared: shared::SharedReads,
}

/// Clusters collected at once, timer and Refresh now together.
pub const PARALLEL_CLUSTERS: usize = 2;
/// The least time between two Refresh-now runs of one cluster.
pub const RUN_EVERY_MS: u64 = 60_000;

impl Volume {
    pub fn open(data_dir: Option<&std::path::Path>) -> Volume {
        Volume {
            store: data_dir.map(|d| store::Store::new(d.join("volume"))),
            runs: parking_lot::Mutex::new(Default::default()),
            permits: std::sync::Arc::new(tokio::sync::Semaphore::new(PARALLEL_CLUSTERS)),
            ticking: std::sync::atomic::AtomicBool::new(false),
            backfill_quiet: parking_lot::Mutex::new(Default::default()),
            shared: shared::SharedReads::default(),
        }
    }
}
