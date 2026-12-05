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
use std::collections::{BTreeMap, BTreeSet};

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
    /// Of the indices dated on this day, how many were deleted while the day was not yet over by
    /// 24 hours (0.3.104), and when that was seen (`deleted_at`). The ones left are read on as
    /// any day's; the status says how many went and when.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub deleted_indices: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_at: Option<i64>,
    /// Of a final day, indices dated on it that its final read did not have (0.3.104): in no
    /// figure. The day is read again, into a copy kept only when that read is whole
    /// (`collect::apply_search`); until then it stays final with the figures of its final read.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub appeared_after_final: u64,
    /// The sizes are of every index dated on the day, as the last listing gave them. A record of
    /// before 0.3.89 does not say so: a closed index was 0 bytes in its sum. It says nothing
    /// about the final read: that is `read_whole`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sized_whole: bool,
    /// Written by the read that made the day final (0.3.104): it reached every index of the day
    /// (`collect::apply_search`). A final day without it was made final by an older version,
    /// which did not record that (`Day::read_by_older`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_whole: bool,
    /// The indices dated on the day by name, as the last listing taken into the day had them
    /// (0.3.104): what is gone and what appeared is told by name, not by count
    /// (`collect::Diff`). Empty in a record of before 0.3.104.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub index_names: BTreeSet<String>,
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

    /// What this day's last read reached, for the one completeness rule (`Reach::short_of`).
    pub fn reach(&self) -> Reach {
        Reach {
            dated: self.indices.saturating_sub(self.unmeasured_size_indices),
            closed: self.closed_indices,
            unreadable: self.unreadable_indices,
            gone_before_final: self.gone_before_final,
            all_gone: !self.live && !self.is_final,
            split_red: 0,
            split_closed: 0,
        }
    }

    /// Why this day's figures cannot be final, whatever is read now — `None` when nothing in the
    /// record stands in the way (docs/VOLUME.md "Final means complete"): the one rule
    /// (`Reach::short_of`) in the collector's words, with what it does next. The collector
    /// (`collect::apply_search` never makes such a day final) and records kept by an older
    /// version (`settle`) read it.
    ///
    /// Documents that carry no event size are not here: that is what the data holds, and the
    /// sum over the ones that carry it is exact (`event_missing_docs`, said beside the figure).
    /// Nor is `live: false` — a final day's indices may go after its final read; one that went
    /// before is never made final (`collect::apply_totals`).
    pub fn final_blocked(&self) -> Option<String> {
        let (short, why) = self.reach().short_of()?;
        Some(match short {
            Short::GoneBeforeFinal => why,
            Short::Closed => format!("{why}; {CLOSED_THEN}"),
            Short::Unreadable => format!("{why}; asked again on the next run"),
        })
    }

    /// A final day made final by a version before 0.3.104, which did not record whether that read
    /// had every index of the day (`read_whole` absent). `sized_whole` cannot stand in for it: it
    /// is the last listing's, and 0.3.103 made a day final over a red index `_cat` still sized,
    /// and re-listed a red index that healed as whole. It stays final with its figures — they are
    /// never overwritten nor taken for complete — and says so (`derive::day_notes`).
    pub fn read_by_older(&self) -> bool {
        self.is_final && !self.read_whole && self.indices > 0
    }

    /// Why the day is not final, as a word the pages switch on (`notFinalCause` in the daily rows,
    /// as the Volume by host days send theirs): `gone` (indices deleted before the final read —
    /// never clears), `closed`, `unreadable` (red or not sized), `failed` (the answer had failed
    /// shards, timed out, or the time split was not counted), `early` (read too soon after the day
    /// ended, or not read yet). `None` when final.
    pub fn not_final_cause(&self) -> Option<&'static str> {
        if self.is_final {
            return None;
        }
        if !self.live || self.gone_before_final > 0 {
            return Some("gone");
        }
        if self.closed_indices > 0 || self.error.as_deref().is_some_and(|e| e.contains("split by time closed")) {
            return Some("closed");
        }
        if self.unreadable_indices > 0 || self.error.as_deref().is_some_and(|e| e.contains("split by time red")) {
            return Some("unreadable");
        }
        if self.error.is_some() {
            return Some("failed");
        }
        Some("early")
    }

    /// Read a kept day by the rule in force. A day whose indices all went before it was final
    /// (an older version's words, "its indices went before…") gets the words of 0.3.104. A final
    /// day an older version made final (`read_by_older`) stays final and says so. A final day
    /// whose record says its final read was whole (`read_whole`) and also that it left indices out
    /// (`final_blocked`) is **not final** and says why: no version writes that, so this only keeps
    /// a record changed by hand, or a store document, from being counted as final. Applied wherever
    /// a day is read (`store::Store::read_month`) and after the collector's listing is applied.
    /// `true` when it changed.
    pub fn settle(&mut self) -> bool {
        self.settle_as(None)
    }

    /// `settle` for a day nothing here will read again — the history store's read-back of a day
    /// the local record no longer keeps: the note says so (`never`), not "asked again".
    pub fn settle_kept_away(&mut self, never: &str) -> bool {
        self.settle_as(Some(never))
    }

    fn settle_as(&mut self, never: Option<&str>) -> bool {
        if !self.is_final {
            let old = self.error.as_deref().is_some_and(|e| e.starts_with("its indices went before"));
            if !self.live && old {
                self.error = Some(deleted_before_final_note(None));
                return true;
            }
            return false;
        }
        if self.read_by_older() {
            return false;
        }
        let why = match never {
            None => self.final_blocked(),
            Some(n) => self.reach().short_of().map(|(_, why)| format!("{why}; {n}")),
        };
        let Some(why) = why else { return false };
        self.is_final = false;
        self.error = Some(if self.live { why } else { format!("{}; {why}", deleted_before_final_note(None)) });
        true
    }
}

/// What one read of a day reached: the input of the one completeness rule, which the daily
/// record (`Day::final_blocked`) and the Volume by host day files (`report::hosts::header_final`)
/// both apply — so a day file and the daily record never call the same short read final.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Reach {
    /// Indices dated on the day (by name).
    pub dated: u64,
    /// Of them, closed when it was read.
    pub closed: u64,
    /// Of them, ones the read could not reach whole: closed, red (a primary shard with no copy),
    /// or with no size in `_cat`.
    pub unreadable: u64,
    /// Indices of the day deleted after it was over by 24 hours and before its final read.
    pub gone_before_final: u64,
    /// The daily record has the day as not final with none of its indices left (`live: false`):
    /// they all went before a final read. Nothing read now is the day.
    pub all_gone: bool,
    /// Indices split by time that the read covered and that are red: they may lack documents of
    /// any day they hold. Known only to the read that saw it (`collect::DayGroup::split_red`).
    pub split_red: u64,
    /// Indices split by time that are closed: they may hold documents of any day, and no read
    /// counts them (`collect::DayGroup::split_closed`).
    pub split_closed: u64,
}

/// Why a read fell short (`Reach::short_of`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Short {
    GoneBeforeFinal,
    Closed,
    Unreadable,
}

impl Reach {
    /// Why a read with this reach is **not complete**, so not final — `None` when it reached
    /// every index of the day (docs/VOLUME.md "Final means complete"): indices deleted before the
    /// final read, a closed index (its documents are in no figure), an index red or not sized
    /// (the read did not reach it, or not all of it). The reason only; each caller says what it
    /// does next.
    pub fn short_of(&self) -> Option<(Short, String)> {
        if self.gone_before_final > 0 {
            return Some((Short::GoneBeforeFinal, deleted_before_final_note(Some((self.gone_before_final, self.dated)))));
        }
        if self.all_gone {
            return Some((Short::GoneBeforeFinal, format!("{DELETED_BEFORE_FINAL}: all of them; the daily record keeps the last \
                                                          figures measured")));
        }
        if self.closed > 0 {
            return Some((Short::Closed, format!("{} of its {} indices closed: their documents are in no figure", self.closed, self.dated)));
        }
        if self.unreadable > 0 {
            return Some((Short::Unreadable, format!("{} of its {} indices could not be read (closed or red): their documents \
                                                     may be in no figure", self.unreadable, self.dated)));
        }
        if self.split_red > 0 {
            return Some((Short::Unreadable, format!("{} of the indices split by time red (a primary shard with no copy): their \
                                                     documents may be in no figure", self.split_red)));
        }
        if self.split_closed > 0 {
            return Some((Short::Closed, format!("{} of the indices split by time closed: their documents may be in no figure",
                                                self.split_closed)));
        }
        None
    }
}

/// What the collector does about a day read with closed indices.
const CLOSED_THEN: &str = "open the index to have the day measured (asked again when it is open)";

/// The note on a final day an older version read (`Day::read_by_older`).
pub const READ_BY_OLDER: &str = "read by an older version; whether every index was read is not recorded";

/// The status of a final day, or day file, an older version read: the one wording the daily rows
/// and the Volume by host days send (`finalNote`), so the pages keep no copy of it.
pub fn read_by_older_status() -> String {
    format!("final ({READ_BY_OLDER})")
}

/// Why a day read while indices split by time were closed is not final, naming them, and the fix.
pub fn split_closed_note(names: &[String]) -> String {
    let (them, its, it) = if names.len() == 1 { ("index", "its", "it") } else { ("indices", "their", "them") };
    format!("not final: the {them} {} split by time closed: {its} documents may be in no figure; open {it} to have the day \
             measured (asked again on the next run)", names.join(", "))
}

/// "N indices of this day were deleted (04 Dec 14:05 server time)": a day that lost indices before
/// it was over by 24 hours (`Day::deleted_indices`, `Day::deleted_at`). The one wording: the notes
/// and the status line (`derive::daily_row`'s `deletedNote`) both read it.
pub fn deleted_early_note(n: u64, at: Option<i64>) -> String {
    let (what, were) = if n == 1 { ("index", "was") } else { ("indices", "were") };
    let at = at.map(server_short).unwrap_or_else(|| "when not recorded".into());
    format!("{n} {what} of this day {were} deleted ({at})")
}

/// "04 Dec 14:05 server time": an instant on the server's clock (`TZ`), as the pages show one.
pub fn server_short(ms: i64) -> String {
    use chrono::TimeZone;
    chrono::Local.timestamp_millis_opt(ms).earliest()
        .map(|t| format!("{} server time", t.format("%d %b %H:%M"))).unwrap_or_else(|| "when not recorded".into())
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
    let r = Reach { dated: of, closed, ..Reach::default() };
    let why = r.short_of().map(|(_, w)| w).unwrap_or_default();
    format!("{why}; {CLOSED_THEN}")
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
    /// "Quiet hours"): when, in which volume-window session, and what is left of the run's
    /// backfill budget. In memory.
    pub(crate) backfill_quiet: parking_lot::Mutex<std::collections::HashMap<String, QuietBackfill>>,
    /// A scheduled run does not start with less than this left of its window (ms,
    /// `jobs::windows::MIN_LEFT_MS`; the tests set it lower).
    pub(crate) min_left_ms: std::sync::atomic::AtomicI64,
    /// The index list and field mapping the daily volume collection read, for the hosts
    /// collection of the same cluster to use (`shared`, docs/VOLUME.md "Shared reads").
    pub(crate) shared: shared::SharedReads,
}

/// A backfill moved to the cluster's quietest hour: the rest of the paused run's backfill, in the
/// same volume window (docs/JOBS.md "Quiet hours").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct QuietBackfill {
    /// When it runs, server local time.
    pub at: chrono::NaiveDateTime,
    /// The volume window's session it belongs to: never run in another.
    pub session: chrono::NaiveDate,
    /// Backfill days left of the run's budget (`backfillPerRun` less what it searched).
    pub budget: u32,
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
            min_left_ms: std::sync::atomic::AtomicI64::new(crate::jobs::windows::MIN_LEFT_MS),
            shared: shared::SharedReads::default(),
        }
    }
}
