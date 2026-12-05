//! The requests a run sends, and what their answers do to the record.
//!
//! Pure: requests are built and responses read here, sent elsewhere (`run`). Each rule in
//! docs/VOLUME.md "Collection" is one function, so each is tested on its own.
//!
//! Which indices count and on which day (docs/VOLUME.md "What counts") is `Indices`: the
//! legacy `indexFormat` or the `indexPattern`, and `dayFrom`. An index is either *dated*
//! (its name carries the day: it counts on that day in full, sizes from `_cat/indices`) or
//! *split by time* (its documents are counted per UTC day of the time field; its size per
//! day is not measured).

use super::schedule::{day_key, parse_day};
use super::settings::{DayFrom, PatternSource, VolumeSettings};
use super::{Day, FieldAgg, SourceTotals, TopValue, FIELD_KEYS};
use crate::http::EsRequest;
use chrono::{Duration, NaiveDate};
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

/// The index-name format, compiled. `*` is the source (one or more characters, `-`
/// included); `YYYY.MM.DD` is the day.
#[derive(Clone, Debug)]
pub struct IndexFormat {
    format: String,
    re: regex::Regex,
}

impl IndexFormat {
    pub fn new(format: &str) -> Option<IndexFormat> {
        if super::settings::index_format_problem(format).is_some() {
            return None;
        }
        let mut pat = String::from("^");
        let mut rest = format;
        while !rest.is_empty() {
            if let Some(r) = rest.strip_prefix("YYYY.MM.DD") {
                pat.push_str(r"(?P<y>\d{4})\.(?P<m>\d{2})\.(?P<d>\d{2})");
                rest = r;
            } else if let Some(r) = rest.strip_prefix('*') {
                pat.push_str("(.+)");
                rest = r;
            } else {
                let c = rest.chars().next()?;
                pat.push_str(&regex::escape(&c.to_string()));
                rest = &rest[c.len_utf8()..];
            }
        }
        pat.push('$');
        Some(IndexFormat { format: format.to_string(), re: regex::Regex::new(&pat).ok()? })
    }

    /// Every index the format could name: the day part as `*` too.
    pub fn glob(&self) -> String {
        self.format.replace("YYYY.MM.DD", "*")
    }

    /// One day's indices by name, so a breakdown adds up to exactly that day.
    pub fn for_day(&self, d: NaiveDate) -> String {
        self.format.replace("YYYY.MM.DD", &d.format("%Y.%m.%d").to_string())
    }

    /// The day and the source an index name carries, or `None` when it does not fit (or
    /// names a date that does not exist, like the 31st of September).
    pub fn parse(&self, index: &str) -> Option<(NaiveDate, String)> {
        let c = self.re.captures(index)?;
        let num = |k: &str| c.name(k).and_then(|m| m.as_str().parse::<u32>().ok());
        let day = NaiveDate::from_ymd_opt(num("y")? as i32, num("m")?, num("d")?)?;
        // Unnamed groups are the `*`s; several are joined so the source stays one name.
        let parts: Vec<&str> = c.iter().skip(1).zip(self.re.capture_names().skip(1))
            .filter(|(_, n)| n.is_none()).filter_map(|(m, _)| m.map(|m| m.as_str())).collect();
        Some((day, parts.join("-")))
    }
}

/// The date an index name carries: the first `YYYY.MM.DD` that is a real date and is not
/// part of a longer run of digits, with the bytes it covers. `logstash-linux-2026.10.20`
/// and `.ds-logs-app-2026.10.20-000001` carry one; `logstash-linux-2026.10`,
/// `app-2026.09.31` and `x-12026.10.20` do not.
pub fn name_date(name: &str) -> Option<(NaiveDate, Range<usize>)> {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(r"(\d{4})\.(\d{2})\.(\d{2})").expect("a fixed regex"));
    let digit_at = |i: usize| name.as_bytes().get(i).is_some_and(u8::is_ascii_digit);
    for c in re.captures_iter(name) {
        let m = c.get(0)?;
        if (m.start() > 0 && digit_at(m.start() - 1)) || digit_at(m.end()) {
            continue;
        }
        let num = |i: usize| c.get(i).and_then(|g| g.as_str().parse::<u32>().ok());
        if let Some(d) = NaiveDate::from_ymd_opt(num(1)? as i32, num(2)?, num(3)?) {
            return Some((d, m.range()));
        }
    }
    None
}

/// An `indexPattern`, compiled: one or more comma-separated patterns, as Elasticsearch
/// takes them in a path. No date part: the day comes from each index's name or time field.
#[derive(Clone, Debug)]
pub struct IndexPattern {
    patterns: Vec<String>,
}

impl IndexPattern {
    pub fn new(p: &str) -> Option<IndexPattern> {
        if super::settings::index_pattern_problem(p).is_some() {
            return None;
        }
        Some(IndexPattern { patterns: super::settings::split_patterns(p) })
    }

    /// The patterns as one index expression, for `_cat`, `_field_caps` and the searches.
    pub fn expr(&self) -> String {
        self.patterns.join(",")
    }

    /// An index's source: its name without the date, a data stream's `.ds-` and rollover
    /// generation, and the literal start of the pattern that names it (`logstash-*` →
    /// `logstash-`); `logstash-linux-2026.10.20` is `linux`, as under the legacy format.
    /// What is left of a name the pattern names whole is the name itself.
    pub fn source(&self, name: &str, date: Option<Range<usize>>) -> String {
        let mut s = name.to_string();
        if let Some(r) = date {
            s.replace_range(r, "");
        }
        let mut s: &str = s.strip_prefix(".ds-").unwrap_or(&s);
        let b = s.as_bytes();
        if b.len() >= 7 && b[b.len() - 7] == b'-' && b[b.len() - 6..].iter().all(u8::is_ascii_digit) {
            s = &s[..s.len() - 7];
        }
        let prefix = self.patterns.iter().filter(|p| !p.starts_with('-'))
            .filter_map(|p| p.find('*').map(|i| &p[..i]))
            .filter(|p| !p.is_empty() && s.starts_with(*p))
            .max_by_key(|p| p.len());
        if let Some(p) = prefix {
            s = &s[p.len()..];
        }
        // A date taken out of the middle leaves two separators side by side.
        let mut out = String::with_capacity(s.len());
        for c in s.chars() {
            let sep = matches!(c, '-' | '_' | '.');
            if !(sep && out.ends_with(['-', '_', '.'])) {
                out.push(c);
            }
        }
        let out = out.trim_matches(['-', '_', '.']);
        if out.is_empty() { name.to_string() } else { out.to_string() }
    }
}

/// How the indices are named: the legacy format, or a pattern.
#[derive(Clone, Debug)]
pub enum Naming {
    Format(IndexFormat),
    Pattern(IndexPattern),
}

/// Where one index counts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Placement {
    /// On the day its name carries, in full.
    Dated(NaiveDate, String),
    /// Split into days by its documents' time field: the source.
    TimeSplit(String),
    /// Not counted (its name does not fit the legacy format).
    Skipped,
}

/// Which indices count and on which day: docs/VOLUME.md "What counts", one definition for
/// the collector, the field check and the pattern preview.
#[derive(Clone, Debug)]
pub struct Indices {
    pub naming: Naming,
    pub day_from: DayFrom,
    pub time_field: String,
}

impl Indices {
    /// From the settings: the legacy `indexFormat` when it is in force
    /// (`pattern_source: Format`), else the `indexPattern`.
    pub fn from_settings(s: &VolumeSettings) -> Result<Indices, &'static str> {
        let naming = match s.pattern_source {
            PatternSource::Format => Naming::Format(IndexFormat::new(&s.index_format).ok_or("indexFormat cannot be used")?),
            PatternSource::Pattern | PatternSource::Default => {
                Naming::Pattern(IndexPattern::new(&s.index_pattern).ok_or("indexPattern cannot be used")?)
            }
        };
        Ok(Indices { naming, day_from: s.day_from, time_field: s.time_field.clone() })
    }

    /// The index expression every request names.
    pub fn expr(&self) -> String {
        match &self.naming {
            Naming::Format(f) => f.glob(),
            Naming::Pattern(p) => p.expr(),
        }
    }

    pub fn place(&self, name: &str) -> Placement {
        match &self.naming {
            Naming::Format(f) => match f.parse(name) {
                None => Placement::Skipped,
                Some((_, src)) if self.day_from == DayFrom::Time => Placement::TimeSplit(src),
                Some((d, src)) => Placement::Dated(d, src),
            },
            Naming::Pattern(p) => match (self.day_from, name_date(name)) {
                (DayFrom::Name, Some((d, r))) => Placement::Dated(d, p.source(name, Some(r))),
                (_, date) => Placement::TimeSplit(p.source(name, date.map(|(_, r)| r))),
            },
        }
    }

    /// The day an index's name carries under the naming rule, and its source — whatever
    /// `dayFrom` says about counting its documents. The indices report lists an index on
    /// that day (docs/REPORT-TYPES.md "Indices report"); `None` for a name with no date
    /// (or, under the legacy format, one that does not fit it).
    pub fn name_day(&self, name: &str) -> Option<(NaiveDate, String)> {
        match &self.naming {
            Naming::Format(f) => f.parse(name),
            Naming::Pattern(p) => name_date(name).map(|(d, r)| (d, p.source(name, Some(r)))),
        }
    }

    /// An index's source (its name less its date), for any index the pattern lists: the
    /// hosts report's `Source` column, one definition with the record's sources.
    pub fn source_of(&self, name: &str) -> String {
        match self.place(name) {
            Placement::Dated(_, s) | Placement::TimeSplit(s) => s,
            Placement::Skipped => name.to_string(),
        }
    }

    /// The legacy format with days from the names: the requests are the ones before
    /// 0.3.53, byte for byte (a day's search names that day's indices by name).
    fn legacy_format(&self) -> Option<&IndexFormat> {
        match &self.naming {
            Naming::Format(f) if self.day_from == DayFrom::Name => Some(f),
            _ => None,
        }
    }
}

/* ------------------------------------ requests ------------------------------------ */

/// How long one aggregation over a day's documents (the per-day search, the time split's
/// histogram) may take. A big day behind a jump host takes a minute and more; at the 60 s the
/// listing has, such a day failed on every run ("asked again on the next run") and Collect now
/// never got past it. Under the gate's ceiling (`ELASTICPRO_ES_MAX_TIMEOUT_MS`, 115 s), which
/// still clamps it.
pub const SEARCH_TIMEOUT_MS: u64 = 110_000;
const _: () = assert!(SEARCH_TIMEOUT_MS > 60_000 && SEARCH_TIMEOUT_MS < 115_000, "longer than the listing, under the gate's ceiling");

/// The waits before the second and the third try of a request that timed out or that a
/// proxy turned away (`retryable`). Three tries in all; the stop and a person's cancel are
/// asked before each.
pub const RETRY_WAITS_MS: [u64; 2] = [3_000, 10_000];

/// Whether a failed answer may come out differently if asked again shortly: no answer in
/// time, or a proxy or jump host between us and the cluster turning it away (502, 503, 504).
/// Not a 429 or a full search queue: that is the cluster saying it is busy, and a busy
/// cluster's run is deferred until it eases (docs/JOBS.md "Busy clusters"), not pressed
/// again. Nor anything else — a bad request, a refusal, an unknown index will not pass.
pub fn retryable(res: &Value) -> bool {
    if res.get("ok").and_then(Value::as_bool) == Some(true) {
        return false;
    }
    let kind = res.get("kind").and_then(Value::as_str).unwrap_or("");
    let status = res.get("status").and_then(Value::as_u64).unwrap_or(0);
    kind == "timeout" || matches!(status, 502..=504)
}

fn req(cluster: &str, method: &str, path: String, body: Option<String>) -> EsRequest {
    EsRequest {
        cluster_id: cluster.to_string(),
        method: method.into(),
        path,
        body,
        timeout_ms: Some(60_000),
        allow_writes: false,
        origin: Some("volume-daily".into()),
        class: crate::gate::Class::Background,
        ..Default::default()
    }
}

pub fn cat_request(cluster: &str, ind: &Indices) -> EsRequest {
    req(cluster, "GET", cat_indices_path(ind), None)
}

/// The `_cat/indices` columns every listing of a pattern asks for (review round 3, one
/// definition): the volume collection's, whose answer is the listing a scheduled indices mail
/// sends (`Store::write_listing`), and the indices report's own fresh read (`report::indices`).
pub const CAT_INDICES_COLUMNS: &str = "index,status,health,docs.count,pri.store.size,store.size,creation.date";

/// The path of that listing for `ind`: sizes in bytes, JSON.
pub fn cat_indices_path(ind: &Indices) -> String {
    format!("/_cat/indices/{}?format=json&bytes=b&h={CAT_INDICES_COLUMNS}", ind.expr())
}

/// The pattern preview's one request: names only.
pub fn cat_names_request(cluster: &str, ind: &Indices) -> EsRequest {
    req(cluster, "GET", format!("/_cat/indices/{}?format=json&h=index", ind.expr()), None)
}

/// A `_cat/indices` answer's rows. Elasticsearch answers a pattern that names an index
/// outright, and finds none, with 404 `index_not_found_exception`: that is an empty
/// listing, not a failure.
pub fn cat_rows(res: &Value) -> Option<Value> {
    if res.get("ok").and_then(Value::as_bool) == Some(true) {
        return Some(res.get("json").cloned().unwrap_or(Value::Null));
    }
    let not_found = res.get("status").and_then(Value::as_u64) == Some(404)
        && res.pointer("/json/error/type").and_then(Value::as_str) == Some("index_not_found_exception");
    not_found.then(|| json!([]))
}

/// Every name any row may resolve to, and each one's `.keyword`; and the time field when
/// some index is split by time.
pub fn field_caps_fields(s: &VolumeSettings, time: bool) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for key in FIELD_KEYS.iter().chain(["eventSize", "subSize"].iter()) {
        for f in s.row(key) {
            for n in [f.clone(), format!("{f}.keyword")] {
                if !out.contains(&n) {
                    out.push(n);
                }
            }
        }
    }
    if time && !out.contains(&s.time_field) {
        out.push(s.time_field.clone());
    }
    out
}

pub fn field_caps_request(cluster: &str, ind: &Indices, s: &VolumeSettings, time: bool) -> EsRequest {
    req(cluster, "GET", format!(
        "/{}/_field_caps?fields={}&ignore_unavailable=true", ind.expr(), field_caps_fields(s, time).join(",")
    ), None)
}

pub const SEARCH_QS: &str = "_search?ignore_unavailable=true&allow_no_indices=true";

/// A day that is over: before today's UTC date (the date index names are written in,
/// `schedule`). Its documents no longer change, so its figures are final once read whole
/// (`apply_search`) and a search over it may be answered from the shard request cache.
pub fn is_closed(d: NaiveDate, today: NaiveDate) -> bool {
    d < today
}

/// `SEARCH_QS`, and for a search over closed days only (`is_closed` of its last day) the
/// shard request cache: the answer cannot change, so a second ask (a backfill, Collect again,
/// a hosts report of the same day) costs the cluster nothing. Never for today. Elasticsearch
/// caches only `size: 0` searches, which every one of ours is.
pub fn search_qs(last_day: NaiveDate, today: NaiveDate) -> String {
    if is_closed(last_day, today) {
        format!("{SEARCH_QS}&request_cache=true")
    } else {
        SEARCH_QS.to_string()
    }
}

/// The time field between the start of `from` and the end of `to`, UTC days: exactly the
/// buckets of a `date_histogram` with `calendar_interval: 1d` in UTC. One definition for
/// the histogram that finds the days and the search that counts each one.
pub fn utc_days_range(time_field: &str, from: NaiveDate, to: NaiveDate) -> Value {
    let mut r = Map::new();
    r.insert(time_field.into(), json!({ "gte": day_key(from), "lt": day_key(to + Duration::days(1)),
                                         "format": "yyyy-MM-dd", "time_zone": "UTC" }));
    json!({ "range": r })
}

/// The one search per run that finds which UTC days the time-split indices have documents
/// on, between `from` and `to`. Cached only when `to` is closed (`search_qs`).
pub fn histogram_request(cluster: &str, ind: &Indices, split: &[String], from: NaiveDate, to: NaiveDate, today: NaiveDate) -> EsRequest {
    let body = json!({
        "size": 0, "track_total_hits": false,
        "query": { "bool": { "filter": [ { "terms": { "_index": split } }, utc_days_range(&ind.time_field, from, to) ] } },
        "aggs": { "days": { "date_histogram": { "field": ind.time_field, "calendar_interval": "1d", "time_zone": "UTC",
                                                "min_doc_count": 1, "format": "yyyy-MM-dd" } } },
    });
    let mut r = req(cluster, "POST", format!("/{}/{}", ind.expr(), search_qs(to, today)), Some(body.to_string()));
    r.timeout_ms = Some(SEARCH_TIMEOUT_MS);
    r.with_search_timeout()
}

/// The days a histogram answer has documents on.
pub fn read_histogram(res: &Value) -> BTreeSet<NaiveDate> {
    res.pointer("/aggregations/days/buckets").and_then(Value::as_array).into_iter().flatten()
        .filter(|b| b.get("doc_count").and_then(Value::as_u64).unwrap_or(0) > 0)
        .filter_map(|b| {
            let s = b.get("key_as_string").and_then(Value::as_str)?;
            parse_day(s.get(..10)?)
        })
        .collect()
}

/// What one day's search covers: the indices dated on it (in full) and the time-split
/// indices (their documents on that UTC day).
pub fn day_query(dated: &[&str], split: &[&str], time_field: &str, d: NaiveDate) -> Value {
    let split_part = || json!({ "bool": { "filter": [ { "terms": { "_index": split } }, utc_days_range(time_field, d, d) ] } });
    match (dated.is_empty(), split.is_empty()) {
        (false, true) => json!({ "terms": { "_index": dated } }),
        (true, false) => split_part(),
        (false, false) => json!({ "bool": { "should": [ { "terms": { "_index": dated } }, split_part() ], "minimum_should_match": 1 } }),
        (true, true) => json!({ "match_none": {} }),
    }
}

/// One day's search. Under the legacy format with days from the names it names the day's
/// indices in the path (`logstash-*-2026.10.20`), as it always has; otherwise it names the
/// pattern and says in the query which indices, and for the time-split ones which day.
/// A closed day goes with the request cache (`search_qs`), today never; the body carries the
/// cluster-side `timeout` from `SEARCH_TIMEOUT_MS` (`EsRequest::with_search_timeout`).
pub fn search_request(cluster: &str, ind: &Indices, d: NaiveDate, group: &DayGroup, body: &Value, today: NaiveDate) -> EsRequest {
    let qs = search_qs(d, today);
    let mut r = if let (Some(f), true) = (ind.legacy_format(), group.time_split.is_empty()) {
        req(cluster, "POST", format!("/{}/{qs}", f.for_day(d)), Some(body.to_string()))
    } else {
        let dated: Vec<&str> = group.index_source.keys().map(String::as_str).collect();
        let split: Vec<&str> = group.time_split.keys().map(String::as_str).collect();
        let mut b = body.clone();
        b["query"] = day_query(&dated, &split, &ind.time_field, d);
        req(cluster, "POST", format!("/{}/{qs}", ind.expr()), Some(b.to_string()))
    };
    r.timeout_ms = Some(SEARCH_TIMEOUT_MS);
    r.with_search_timeout()
}

/* ------------------------------------ _cat/indices ------------------------------------ */

/// One day's indices dated by name, from `_cat`. For a search, `time_split` and
/// `split_missing` say what of the time-split indices it covers (`Listing::group_for`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DayGroup {
    pub indices: u64,
    pub open: u64,
    /// Indices a search cannot read whole: closed, red (a primary shard with no copy), or with
    /// no size in `_cat`. Not in the two sums below; a day with one is never final.
    pub unreadable: u64,
    pub pri_bytes: u64,
    pub total_bytes: u64,
    pub sources: BTreeMap<String, SourceTotals>,
    /// index name → source, to read `by_index` back into sources.
    pub index_source: BTreeMap<String, String>,
    /// Of `index_source`, the names of the ones counted in `unreadable`.
    pub unreadable_names: BTreeSet<String>,
    /// The open time-split indices this day's search counts (name → source).
    pub time_split: BTreeMap<String, String>,
    /// Why the time-split part of this day is not measured this run, when it is not.
    pub split_missing: Option<String>,
    /// Of `time_split`, the red ones (a primary shard with no copy): the search may lack their
    /// documents whether or not it says so, so the day is not final.
    pub split_red: u64,
    /// The time-split indices that are closed, by name: they may hold documents of the day and
    /// no search counts them, so the day is not final.
    pub split_closed: Vec<String>,
}

/// One index split into days by its time field.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SplitIndex {
    pub source: String,
    pub open: bool,
    /// `health: red` in the listing: open, but a primary shard has no copy.
    pub red: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Listing {
    pub days: BTreeMap<NaiveDate, DayGroup>,
    pub matched: u64,
    /// Indices the glob found whose names do not fit the format. Capped: a pattern that
    /// catches a few thousand monthly indices should not make the reply that size.
    pub skipped: Vec<String>,
    pub skipped_count: u64,
    /// Indices split into days by time, by name.
    pub time_split: BTreeMap<String, SplitIndex>,
}

impl Listing {
    /// The open time-split indices: the ones a search can count.
    pub fn split_open(&self) -> Vec<String> {
        self.time_split.iter().filter(|(_, i)| i.open).map(|(n, _)| n.clone()).collect()
    }

    pub fn split_closed(&self) -> usize {
        self.time_split.values().filter(|i| !i.open).count()
    }

    /// The closed time-split indices, by name.
    pub fn split_closed_names(&self) -> Vec<String> {
        self.time_split.iter().filter(|(_, i)| !i.open).map(|(n, _)| n.clone()).collect()
    }

    /// The open time-split indices that are red: a search reads what is left of them.
    pub fn split_red(&self) -> usize {
        self.time_split.values().filter(|i| i.open && i.red).count()
    }

    /// Indices dated by name.
    pub fn dated(&self) -> u64 {
        self.days.values().map(|g| g.indices).sum()
    }

    /// What one day's search covers: its dated indices, and every open time-split index
    /// when the split is known (`Split::Known`) — else the reason it is not measured.
    pub fn group_for(&self, d: NaiveDate, split: &Split) -> DayGroup {
        let mut g = self.days.get(&d).cloned().unwrap_or_default();
        match split {
            Split::None => {}
            Split::Known { .. } => {
                g.time_split = self.time_split.iter().filter(|(_, i)| i.open).map(|(n, i)| (n.clone(), i.source.clone())).collect();
                g.split_red = self.split_red() as u64;
                g.split_closed = self.split_closed_names();
            }
            Split::Unknown(why) => g.split_missing = Some(why.clone()),
        }
        g
    }
}

/// What this run knows about the days the time-split indices have documents on.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Split {
    /// No index is split by time.
    #[default]
    None,
    /// From the histogram. `complete`: no time-split index is closed, so a day missing here
    /// has no time-split documents.
    Known { days: BTreeSet<NaiveDate>, complete: bool },
    /// Not worked out this run (the time field is not a date, a request failed): why.
    Unknown(String),
}

impl Split {
    pub fn has(&self, d: NaiveDate) -> bool {
        matches!(self, Split::Known { days, .. } if days.contains(&d))
    }

    /// A day missing from this split may still have time-split documents.
    pub fn uncertain(&self) -> bool {
        matches!(self, Split::Unknown(_) | Split::Known { complete: false, .. })
    }

    pub fn days(&self) -> impl Iterator<Item = &NaiveDate> {
        match self {
            Split::Known { days, .. } => Some(days.iter()),
            _ => None,
        }.into_iter().flatten()
    }
}

/// The kept day had time-split documents (or has nothing dated: it can only have come
/// from the split).
fn has_time_split(day: &Day) -> bool {
    day.unmeasured_size_indices > 0 || day.pri_bytes.is_none()
}

pub const SKIPPED_KEEP: usize = 500;

/// A size `_cat` gives. A closed or red index has none (`null`): not measured, never 0.
pub fn cat_bytes(v: Option<&Value>) -> Option<u64> {
    match v {
        Some(Value::String(s)) => s.trim().parse().ok(),
        Some(Value::Number(n)) => n.as_u64(),
        _ => None,
    }
}

/// Group a `_cat/indices?format=json&bytes=b` answer by the day in each name; an index that
/// is split by time is listed apart. A closed or red index counts as an index of its day, with
/// no size: the day's size is then not measured. A red index may still give a size — that of
/// the shards that are there — and its search may answer for those shards only, so `health`
/// decides, not the size alone.
pub fn read_cat(rows: &Value, ind: &Indices) -> Listing {
    let mut out = Listing::default();
    for r in rows.as_array().into_iter().flatten() {
        let Some(name) = r.get("index").and_then(Value::as_str) else { continue };
        let open = r.get("status").and_then(Value::as_str).is_none_or(|s| s == "open");
        let red = r.get("health").and_then(Value::as_str) == Some("red");
        let (day, source) = match ind.place(name) {
            Placement::Skipped => {
                out.skipped_count += 1;
                if out.skipped.len() < SKIPPED_KEEP {
                    out.skipped.push(name.to_string());
                }
                continue;
            }
            Placement::TimeSplit(source) => {
                out.matched += 1;
                out.time_split.insert(name.to_string(), SplitIndex { source, open, red });
                continue;
            }
            Placement::Dated(day, source) => (day, source),
        };
        out.matched += 1;
        let sizes = cat_bytes(r.get("pri.store.size")).zip(cat_bytes(r.get("store.size"))).filter(|_| open && !red);
        let (pri, total) = sizes.unwrap_or((0, 0));
        let g = out.days.entry(day).or_default();
        g.indices += 1;
        g.open += open as u64;
        g.unreadable += sizes.is_none() as u64;
        g.pri_bytes += pri;
        g.total_bytes += total;
        let s = g.sources.entry(source.clone()).or_default();
        s.indices += 1;
        s.unreadable_indices += sizes.is_none() as u64;
        s.pri_bytes = Some(s.pri_bytes.unwrap_or(0) + pri);
        s.total_bytes = Some(s.total_bytes.unwrap_or(0) + total);
        if sizes.is_none() {
            g.unreadable_names.insert(name.to_string());
        }
        g.index_source.insert(name.to_string(), source);
    }
    out.skipped.sort();
    out
}

/// How the indices dated on a day compare with what the record has of them, by identity: by name
/// when the record has the names (0.3.105), else source by source — never by the day's count
/// alone, where one deleted and one that appeared cancel out.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Diff {
    /// Recorded, and not in the listing or in it but not readable whole (closed, red, unsized).
    pub gone: u64,
    /// Recorded, and not in the listing at all: deleted.
    pub missing: u64,
    /// In the listing, and not recorded.
    pub appeared: u64,
}

impl Diff {
    pub fn of(day: &Day, g: Option<&DayGroup>) -> Diff {
        let none = DayGroup::default();
        let g = g.unwrap_or(&none);
        let recorded = day.indices.saturating_sub(day.unmeasured_size_indices);
        let readable = g.indices.saturating_sub(g.unreadable);
        // By count: a floor the finer comparisons below never go under.
        let mut out = Diff { gone: recorded.saturating_sub(readable), missing: recorded.saturating_sub(g.indices),
                             appeared: g.indices.saturating_sub(recorded) };
        let finer = if day.index_names.len() as u64 == recorded && recorded > 0 && g.index_source.len() as u64 == g.indices {
            let listed = |n: &String| g.index_source.contains_key(n);
            Diff {
                gone: day.index_names.iter().filter(|n| !listed(n) || g.unreadable_names.contains(*n)).count() as u64,
                missing: day.index_names.iter().filter(|n| !listed(n)).count() as u64,
                appeared: g.index_source.keys().filter(|n| !day.index_names.contains(*n)).count() as u64,
            }
        } else {
            // A record of before 0.3.105: source by source, when its sources add up to the day.
            let dated = |s: &SourceTotals| s.indices.saturating_sub(s.unmeasured_size_indices);
            if day.sources.values().map(dated).sum::<u64>() != recorded {
                return out;
            }
            let mut d = Diff::default();
            let names: BTreeSet<&String> = day.sources.keys().chain(g.sources.keys()).collect();
            for n in names {
                let rec = day.sources.get(n).map_or(0, dated);
                let (listed, unreadable) = g.sources.get(n).map_or((0, 0), |s| (s.indices, s.unreadable_indices));
                d.gone += rec.saturating_sub(listed.saturating_sub(unreadable));
                d.missing += rec.saturating_sub(listed);
                d.appeared += listed.saturating_sub(rec);
            }
            d
        };
        out.gone = out.gone.max(finer.gone);
        out.missing = out.missing.max(finer.missing);
        out.appeared = out.appeared.max(finer.appeared);
        out
    }
}

/// Refresh one month's days from a listing and the time split. Every day that still has
/// indices — dated by name, or time-split documents on it — gets its totals, sources and
/// `live: true`; a kept day that has none any more becomes `live: false` and is never
/// changed again (that includes a later reappearance: the record does not guess whether a
/// restored index is the same data). While the split is uncertain (`Split::uncertain`) a
/// day that had time-split documents is not taken for gone.
///
/// The size is the dated indices' (`None` when the day has none); the time-split part keeps
/// what its last search counted (`unmeasured_size_indices`, per source too) until the next.
///
/// A **final** day keeps the figures of its final read (docs/VOLUME.md "Final means complete"):
/// indices of it closed, red or deleted since are counted (`Day::gone_indices`), never read in
/// their place; indices dated on it that appear later are counted (`Day::appeared_after_final`)
/// and read into a copy that is kept only when that read is whole (`apply_search`). A final day
/// an older version read (`Day::read_by_older`) is left as it is. A final day whose indices are
/// all there, and no more, has its sizes refreshed.
///
/// A day **not final** that lists fewer dated indices than recorded: deleted once it was over by
/// 24 hours (`schedule::final_from`), before its final read — it keeps what was last measured,
/// while they were all there (`Day::gone_before_final`), is never searched again and never final;
/// deleted before that — the ones left are read on, and the day says how many went and when
/// (`Day::deleted_indices`). Every day ends by the rule in force (`Day::settle`).
///
/// Days outside `[oldest, ..)` are left alone; the caller prunes those.
pub fn apply_totals(days: &mut BTreeMap<String, Day>, month: &str, listing: &Listing, split: &Split, now_ms: i64) -> bool {
    let mut changed = false;
    let here: BTreeSet<NaiveDate> = listing.days.keys().chain(split.days()).copied()
        .filter(|d| super::schedule::month_key(*d) == month).collect();
    for d in here {
        let key = day_key(d);
        let day = days.entry(key.clone()).or_insert_with(|| Day { day: key, live: true, ..Day::default() });
        if !day.live && day.totals_at > 0 {
            continue;
        }
        let g = listing.days.get(&d);
        day.live = true;
        let recorded = day.indices.saturating_sub(day.unmeasured_size_indices);
        let diff = Diff::of(day, g);
        if day.is_final && day.totals_at > 0 && (day.read_by_older() || diff.gone > 0 || diff.appeared > 0) {
            if (day.gone_indices, day.appeared_after_final) != (diff.gone, diff.appeared) {
                (day.gone_indices, day.appeared_after_final) = (diff.gone, diff.appeared);
                changed = true;
            }
            continue;
        }
        if !day.is_final && day.totals_at > 0 {
            // Taken for deleted on one listing's word, back in a later one — a short `_cat`
            // answer, an index pattern edited and put back: every index the day recorded is
            // listed again, so the day is read as any day.
            if day.gone_before_final > 0 && !day.index_names.is_empty()
                && g.is_some_and(|g| day.index_names.iter().all(|n| g.index_source.contains_key(n))) {
                day.gone_before_final = 0;
                changed = true;
            }
            let late = now_ms >= super::schedule::final_from(d);
            // Deleted before the final read: what was measured while they were there stays;
            // nothing read now is whole. One that appeared in the meantime makes up for none.
            if day.gone_before_final > 0 || (late && diff.missing > 0) {
                let gone = day.gone_before_final.max(diff.missing);
                let newly = gone - day.gone_before_final;
                day.gone_before_final = gone;
                let why = super::deleted_before_final_note(Some((day.gone_before_final, recorded)));
                if newly > 0 || day.error.as_deref() != Some(why.as_str()) {
                    day.error = Some(why);
                    changed = true;
                }
                continue;
            }
            // Deleted while the day was not yet over by 24 hours: the rest is the day now.
            if diff.missing > 0 {
                day.deleted_indices += diff.missing;
                day.deleted_at = Some(now_ms);
            }
        }
        take_listing(day, g, now_ms);
        // An index of a day read whole by this version and kept final although its read was
        // short (`Day::settle`).
        day.settle();
        changed = true;
    }
    for (key, day) in days.iter_mut() {
        let present = parse_day(key).is_some_and(|d| {
            listing.days.contains_key(&d) || split.has(d) || (split.uncertain() && has_time_split(day))
        });
        if day.live && !present {
            day.live = false;
            if !day.is_final {
                day.error = Some(match day.aggregated_at {
                    Some(_) => super::deleted_before_final_note(None),
                    None => format!("{}: it was never searched; only its sizes were measured", super::DELETED_BEFORE_FINAL),
                });
            }
            changed = true;
        }
    }
    changed
}

/// Whether a day is to be searched this run: live, with an open index dated on it or
/// time-split documents on it (`in_split`), and not yet aggregated as final. Today is
/// never final, so it is searched every run.
///
/// A day already searched 24 hours after it ended whose only lack is closed indices is asked
/// again when one of them is opened, not on every run. A day that lost indices before its final
/// read is not asked again: a read now would count only what is left (`Day::gone_before_final`).
/// A day read with failed shards or a red index is asked again on every run.
///
/// A final day is searched only when indices dated on it appeared after its final read, none of
/// the ones it recorded went (`Day::gone_indices`: a read now would lack them), and the read can
/// be whole — every index the listing has for it readable, no index split by time red, closed or
/// uncounted — so a read that can never be kept is not run on every run. `group` is what the
/// day's search would cover (`Listing::group_for`, the time split included), as `apply_search`
/// is given it.
pub fn needs_search(day: &Day, group: Option<&DayGroup>, in_split: bool) -> bool {
    let searchable = in_split || group.is_some_and(|g| g.open > 0);
    if day.is_final {
        return day.live && day.appeared_after_final > 0 && day.gone_indices == 0 && !day.read_by_older() && searchable
            && group.is_some_and(|g| g.unreadable == 0 && g.split_red == 0 && g.split_missing.is_none() && g.split_closed.is_empty());
    }
    day.live && day.gone_before_final == 0 && searchable && !waits_for_closed(day, group)
}

/// A day's dated part as the listing gives it: sizes, sources, indices that could not be read.
/// What the search measured per source stays until the day is searched again.
fn take_listing(day: &mut Day, g: Option<&DayGroup>, now_ms: i64) {
    day.index_names = g.map(|g| g.index_source.keys().cloned().collect()).unwrap_or_default();
    day.gone_indices = 0;
    day.appeared_after_final = 0;
    day.unreadable_indices = g.map_or(0, |g| g.unreadable);
    day.sized_whole = g.is_some() && day.unreadable_indices == 0;
    day.totals_at = now_ms;
    day.indices = g.map_or(0, |g| g.indices) + day.unmeasured_size_indices;
    day.pri_bytes = g.map(|g| g.pri_bytes);
    day.total_bytes = g.map(|g| g.total_bytes);
    // Sizes come from _cat every run; what the search measured per source stays until
    // the day is aggregated again. A source that is gone from the day goes.
    let mut old = std::mem::take(&mut day.sources);
    for (name, s) in g.map(|g| &g.sources).into_iter().flatten() {
        let prev = old.remove(name);
        let prev = prev.as_ref();
        let split_n = prev.map_or(0, |p| p.unmeasured_size_indices);
        day.sources.insert(name.clone(), SourceTotals {
            indices: s.indices + split_n, pri_bytes: s.pri_bytes, total_bytes: s.total_bytes,
            docs: prev.and_then(|p| p.docs), event_bytes: prev.and_then(|p| p.event_bytes),
            sub_bytes: prev.and_then(|p| p.sub_bytes), unmeasured_size_indices: split_n, unreadable_indices: s.unreadable_indices,
        });
    }
    // A source that only had time-split documents: no size, and its counts as searched.
    for (name, p) in old.into_iter().filter(|(_, p)| p.unmeasured_size_indices > 0) {
        day.sources.insert(name, SourceTotals { indices: p.unmeasured_size_indices, pri_bytes: None, total_bytes: None, unreadable_indices: 0, ..p });
    }
}

/// Read late enough to be final, whole, but for the indices that were closed — and are still.
pub fn waits_for_closed(day: &Day, group: Option<&DayGroup>) -> bool {
    let closed = group.map_or(0, |g| g.indices.saturating_sub(g.open));
    let late = parse_day(&day.day).zip(day.aggregated_at).is_some_and(|(d, at)| at >= super::schedule::final_from(d));
    closed > 0 && day.closed_indices == closed && late && day.error.as_deref() == Some(closed_note(closed, group.map_or(0, |g| g.indices)).as_str())
}

pub use super::closed_note;

/// Why a past day that is not final is not searched this run, as its `error` says it —
/// `None` when it is final, or is searched (`needs_search`), or is today. A day whose
/// indices are all closed is asked again on the first run that finds one open; a day whose
/// indices are gone keeps what was last measured (`apply_totals` says so when it goes).
///
/// A day with time-split documents that this run's split does not show: the split could
/// not be worked out (its reason), or some time-split indices are closed.
pub fn not_searched_why(day: &Day, group: Option<&DayGroup>, split: &Split, today: NaiveDate) -> Option<String> {
    let date = parse_day(&day.day).filter(|d| is_closed(*d, today))?;
    if day.is_final || !day.live || split.has(date) {
        return None;
    }
    if day.gone_before_final > 0 {
        let dated = day.indices.saturating_sub(day.unmeasured_size_indices);
        return Some(super::deleted_before_final_note(Some((day.gone_before_final, dated))));
    }
    match (group, split) {
        (Some(g), _) if g.open == 0 => Some(format!("not aggregated: {}", closed_note(g.indices, g.indices))),
        (None, Split::Unknown(why)) if has_time_split(day) => Some(format!("not aggregated: {why}; asked again on the next run")),
        (None, Split::Known { complete: false, .. }) if has_time_split(day) => Some(
            "not aggregated: some of the indices split by time are closed; asked again on a later run while they are open".into()),
        _ => None,
    }
}

/// Say on a past day that is not searched this run why it is not final (`not_searched_why`), and
/// how many of its indices are closed when that is why. `true` when the day changed.
pub fn note_not_searched(day: &mut Day, group: Option<&DayGroup>, split: &Split, today: NaiveDate) -> bool {
    let Some(e) = not_searched_why(day, group, split, today) else { return false };
    let closed = group.filter(|g| g.open == 0 && day.gone_before_final == 0).map_or(day.closed_indices, |g| g.indices);
    let changed = day.error.as_deref() != Some(e.as_str()) || day.closed_indices != closed;
    day.error = Some(e);
    day.closed_indices = closed;
    changed
}

/// What a search answer that is not whole says: shards that failed, or a time-out. Its
/// figures are kept but the day is not final, so a later run asks again.
pub fn partial_answer(res: &Value) -> Option<String> {
    let failed = res.pointer("/_shards/failed").and_then(Value::as_u64).unwrap_or(0);
    if failed > 0 {
        let total = res.pointer("/_shards/total").and_then(Value::as_u64).unwrap_or(0);
        let reason = res.pointer("/_shards/failures/0/reason/reason").and_then(Value::as_str)
            .or_else(|| res.pointer("/_shards/failures/0/reason/type").and_then(Value::as_str));
        let reason = reason.map(|r| format!(" ({})", r.chars().take(200).collect::<String>())).unwrap_or_default();
        return Some(format!("{failed} of {total} shards failed{reason}: figures may be short; asked again on the next run"));
    }
    (res.get("timed_out").and_then(Value::as_bool) == Some(true))
        .then(|| "the search timed out: figures may be short; asked again on the next run".to_string())
}

/* ------------------------------------ _field_caps ------------------------------------ */

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct RowResolution {
    pub key: String,
    pub tried: Vec<String>,
    pub resolved: Option<String>,
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub note: String,
}

const NUMERIC: &[&str] = &["long", "integer", "short", "byte", "double", "float", "half_float", "scaled_float", "unsigned_long"];

/// The types `_field_caps` reports for one name, and whether every one is aggregatable.
fn caps<'a>(fc: &'a Value, name: &str) -> Option<(Vec<&'a str>, bool)> {
    let m = fc.get("fields")?.get(name)?.as_object()?;
    let types: Vec<&str> = m.keys().map(String::as_str).filter(|t| *t != "unmapped").collect();
    if types.is_empty() {
        return None;
    }
    let agg = m.iter().filter(|(t, _)| *t != "unmapped").all(|(_, v)| v.get("aggregatable").and_then(Value::as_bool).unwrap_or(false));
    Some((types, agg))
}

/// Resolve each row against a `_field_caps` answer: left to right, the first name the
/// mapping knows wins. A `text` field uses `<name>.keyword` when that is a keyword; a sum
/// row needs a numeric field. A row nothing resolves carries why, in `note`.
pub fn resolve_rows(fc: &Value, s: &VolumeSettings) -> Vec<RowResolution> {
    FIELD_KEYS.iter().chain(["eventSize", "subSize"].iter())
        .map(|key| resolve_row(fc, key, s.row(key), matches!(*key, "eventSize" | "subSize")))
        .collect()
}

/// One row against a `_field_caps` answer, under `resolve_rows`'s rule. The hosts report's
/// metadata fields resolve through this too (`report::hosts`): one rule for every field.
pub fn resolve_row(fc: &Value, key: &str, tried: &[String], sum: bool) -> RowResolution {
    let mut row = RowResolution { key: key.to_string(), tried: tried.to_vec(), ..Default::default() };
    let mut why: Vec<String> = vec![];
    for name in tried {
        let Some((types, agg)) = caps(fc, name) else {
            why.push(format!("{name}: not in the mapping"));
            continue;
        };
        if sum {
            if types.iter().all(|t| NUMERIC.contains(t)) && agg {
                row.resolved = Some(name.clone());
                row.kind = Some(types.join(","));
                row.note = "numeric".into();
                break;
            }
            why.push(format!("{name}: {} is not numeric", types.join(",")));
            continue;
        }
        if agg {
            row.resolved = Some(name.clone());
            row.kind = Some(types.join(","));
            row.note = "aggregatable".into();
            break;
        }
        if types.contains(&"text") {
            let kw = format!("{name}.keyword");
            if let Some((kt, true)) = caps(fc, &kw) {
                if kt.iter().all(|t| *t == "keyword") {
                    row.resolved = Some(kw);
                    row.kind = Some("keyword".into());
                    row.note = format!("{name} is text: using {name}.keyword");
                    break;
                }
            }
            why.push(format!("{name}: text with no .keyword"));
            continue;
        }
        why.push(format!("{name}: {} is not aggregatable", types.join(",")));
    }
    if row.resolved.is_none() {
        row.note = if tried.is_empty() { "no field names set".into() } else { why.join("; ") };
    }
    row
}

/// The time field against a `_field_caps` answer: its type when it is a date (`date`,
/// `date_nanos`), else why it cannot split anything into days. An unmapped time field
/// would make the histogram find no day at all — every time-split day would look gone —
/// so nothing is split until it is a date.
pub fn resolve_time_field(fc: &Value, field: &str) -> Result<String, String> {
    match caps(fc, field) {
        None => Err(format!("the time field {field} is not in the mapping")),
        Some((types, _)) if types.iter().all(|t| matches!(*t, "date" | "date_nanos")) => Ok(types.join(",")),
        Some((types, _)) => Err(format!("the time field {field} is {}, not a date", types.join(","))),
    }
}

fn resolved<'a>(rows: &'a [RowResolution], key: &str) -> Option<&'a str> {
    rows.iter().find(|r| r.key == key).and_then(|r| r.resolved.as_deref())
}

/* ------------------------------------ the day search ------------------------------------ */

/// `ev`/`sub` sum aggs, for whichever of the two fields resolved.
///
/// Each with a count of the values summed (`ev_n`, `sub_n`): a sum over documents that all lack
/// the field answers 0.0, and only the count tells that 0 from a measured one.
fn sums(rows: &[RowResolution]) -> Map<String, Value> {
    let mut m = Map::new();
    for (name, key) in [("ev", "eventSize"), ("sub", "subSize")] {
        if let Some(f) = resolved(rows, key) {
            m.insert(name.into(), json!({ "sum": { "field": f } }));
            m.insert(format!("{name}_n"), json!({ "value_count": { "field": f } }));
        }
    }
    m
}

/// Values a terms aggregation asks of each shard. Larger than the values kept: the counts of
/// the kept ones are then exact unless a shard holds more distinct values than this
/// (`FieldAgg::error_bound`).
pub const SHARD_VALUES: u32 = 500;

/// The one search per day (docs/VOLUME.md, step 3).
pub fn search_body(rows: &[RowResolution], top_values: u32) -> Value {
    let s = sums(rows);
    let with_sums = |mut agg: Map<String, Value>| {
        if !s.is_empty() {
            agg.insert("aggs".into(), Value::Object(s.clone()));
        }
        Value::Object(agg)
    };
    let mut aggs = s.clone();
    let mut by_index = Map::new();
    by_index.insert("terms".into(), json!({ "field": "_index", "size": 1000 }));
    aggs.insert("by_index".into(), with_sums(by_index));
    for key in FIELD_KEYS {
        let Some(f) = resolved(rows, key) else { continue };
        let mut t = Map::new();
        t.insert("terms".into(), json!({ "field": f, "size": top_values, "shard_size": SHARD_VALUES.max(top_values) }));
        aggs.insert(format!("f_{key}"), with_sums(t));
        let mut m = Map::new();
        m.insert("missing".into(), json!({ "field": f }));
        aggs.insert(format!("m_{key}"), with_sums(m));
    }
    json!({ "size": 0, "track_total_hits": true, "aggs": aggs })
}

/// A sum agg's value as whole bytes, of `docs` documents. `None` when the field did not resolve,
/// or when it did and not one of the documents carries it (`<name>_n` is 0): not measured, never 0.
fn sum_of(v: &Value, name: &str, on: bool, docs: u64) -> Option<u64> {
    if !on {
        return None;
    }
    let x = v.get(name)?.get("value")?.as_f64()?;
    match count_of(v, name) {
        Some(0) if docs > 0 => None,
        _ => Some(x.max(0.0).round() as u64),
    }
}

/// How many values a sum was taken over; `None` when the answer does not say.
fn count_of(v: &Value, name: &str) -> Option<u64> {
    v.get(format!("{name}_n"))?.get("value")?.as_u64()
}

fn plus(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a + b),
        (a, b) => a.or(b),
    }
}

fn total_hits(res: &Value) -> Option<u64> {
    let t = res.pointer("/hits/total")?;
    t.get("value").and_then(Value::as_u64).or_else(|| t.as_u64())
}

fn bucket_key(b: &Value) -> Option<String> {
    if let Some(s) = b.get("key_as_string").and_then(Value::as_str) {
        return Some(s.to_string());
    }
    match b.get("key")? {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(x) => Some(x.to_string()),
        _ => None,
    }
}

/// Write one search answer into its day. `today` decides `final`: a day before today's
/// UTC date is done, and is never asked again — only when the answer is whole and covers every
/// index of the day: not when shards failed or it timed out (`partial_answer`), the time-split
/// part was not measured (`group.split_missing`), some of its indices were closed
/// (`closed_note`) or red, or some went before (`Day::final_blocked`, the one rule).
/// Callers pass `schedule::final_today` as `today`. Returns what went wrong with the answer
/// itself — failed shards, a time-out, the time split not counted: a failed run. Closed and red
/// indices are the day's, said on it, and no fault of the run: it is read again by the next one.
///
/// A final day searched again (an index dated on it appeared after its final read,
/// `needs_search`) is read into a copy, kept only when that copy is final: a final day's figures
/// are never replaced by a read that is not whole.
pub fn apply_search(day: &mut Day, res: &Value, rows: &[RowResolution], group: &DayGroup, today: NaiveDate, now_ms: i64) -> Option<String> {
    if day.is_final {
        // An index the final read had is gone or unreadable now: no read now is the whole day,
        // whoever asks (the backfill reaches here without `needs_search`).
        if day.gone_indices > 0 || Diff::of(day, Some(group)).gone > 0 {
            return None;
        }
        let mut copy = day.clone();
        copy.is_final = false;
        take_listing(&mut copy, Some(group), now_ms);
        let e = apply_search(&mut copy, res, rows, group, today, now_ms);
        if copy.is_final {
            *day = copy;
        }
        return e;
    }
    let (ev_on, sub_on) = (resolved(rows, "eventSize").is_some(), resolved(rows, "subSize").is_some());
    let aggs = res.get("aggregations").cloned().unwrap_or(Value::Null);
    day.docs = total_hits(res);
    let docs = day.docs.unwrap_or(0);
    day.event_bytes = sum_of(&aggs, "ev", ev_on, docs);
    day.sub_bytes = sum_of(&aggs, "sub", sub_on, docs);
    let lacking = |name: &str, on: bool| count_of(&aggs, name).filter(|_| on).map(|n| docs.saturating_sub(n));
    day.event_missing_docs = lacking("ev", ev_on);
    day.sub_missing_docs = lacking("sub", sub_on);

    // Per source, from the per-index buckets. An index with no bucket had no documents —
    // unless the terms agg ran out of room, and then it is not known.
    let idx = aggs.get("by_index").cloned().unwrap_or(Value::Null);
    let complete = idx.get("sum_other_doc_count").and_then(Value::as_u64).unwrap_or(0) == 0;
    // Per source: docs, event bytes, sub size, and time-split indices with documents.
    let mut per: BTreeMap<String, (u64, Option<u64>, Option<u64>, u64)> = BTreeMap::new();
    for b in idx.get("buckets").and_then(Value::as_array).into_iter().flatten() {
        let Some(name) = bucket_key(b) else { continue };
        let docs = b.get("doc_count").and_then(Value::as_u64).unwrap_or(0);
        let (src, split) = match (group.index_source.get(&name), group.time_split.get(&name)) {
            (Some(s), _) => (s, false),
            (None, Some(s)) => (s, true),
            (None, None) => continue,
        };
        let e = per.entry(src.clone()).or_insert((0, None, None, 0));
        e.0 += docs;
        e.3 += (split && docs > 0) as u64;
        e.1 = plus(e.1, sum_of(b, "ev", ev_on, docs));
        e.2 = plus(e.2, sum_of(b, "sub", sub_on, docs));
    }
    // The time-split part: how many of its indices count on the day, and their sources. Not
    // counted this run (`split_missing`): what the last count said stands, and the day is
    // not final (below).
    let counted = group.split_missing.is_none();
    if counted {
        day.unmeasured_size_indices = per.values().map(|e| e.3).sum();
        for name in per.iter().filter(|(_, e)| e.3 > 0).map(|(n, _)| n) {
            day.sources.entry(name.clone()).or_default();
        }
        // A source that had only time-split documents, and none on this day, goes.
        day.sources.retain(|name, s| {
            let only_split = s.pri_bytes.is_none() && s.unmeasured_size_indices > 0;
            !only_split || group.sources.contains_key(name) || per.get(name).is_some_and(|e| e.3 > 0) || !complete
        });
    }
    day.indices = group.indices + day.gone_before_final + day.unmeasured_size_indices;
    for (name, s) in day.sources.iter_mut() {
        let dated = group.sources.get(name);
        if counted {
            s.unmeasured_size_indices = per.get(name).map_or(0, |e| e.3);
        }
        // Only what this search covers is rewritten; a dated source it does not know keeps
        // the sizes `_cat` gave it.
        if dated.is_some() || s.unmeasured_size_indices > 0 {
            s.indices = dated.map_or(0, |d| d.indices) + s.unmeasured_size_indices;
            s.pri_bytes = dated.and_then(|d| d.pri_bytes);
            s.total_bytes = dated.and_then(|d| d.total_bytes);
            s.unreadable_indices = dated.map_or(0, |d| d.unreadable_indices);
        }
    }
    for (name, s) in day.sources.iter_mut() {
        match per.get(name) {
            Some((d, e, u, _)) => {
                s.docs = Some(*d);
                s.event_bytes = *e;
                s.sub_bytes = *u;
            }
            None if complete => {
                s.docs = Some(0);
                s.event_bytes = ev_on.then_some(0);
                s.sub_bytes = sub_on.then_some(0);
            }
            None => {
                s.docs = None;
                s.event_bytes = None;
                s.sub_bytes = None;
            }
        }
    }

    day.fields.clear();
    for key in FIELD_KEYS {
        let row = rows.iter().find(|r| r.key == key);
        let Some(field) = row.and_then(|r| r.resolved.clone()) else {
            day.fields.insert(key.into(), FieldAgg {
                error: Some(row.map(|r| r.note.clone()).unwrap_or_else(|| "not resolved".into())),
                ..FieldAgg::default()
            });
            continue;
        };
        let t = aggs.get(format!("f_{key}")).cloned().unwrap_or(Value::Null);
        let m = aggs.get(format!("m_{key}")).cloned().unwrap_or(Value::Null);
        let top: Vec<TopValue> = t.get("buckets").and_then(Value::as_array).into_iter().flatten()
            .filter_map(|b| {
                let docs = b.get("doc_count").and_then(Value::as_u64).unwrap_or(0);
                Some(TopValue { value: bucket_key(b)?, docs, event_bytes: sum_of(b, "ev", ev_on, docs), sub_bytes: sum_of(b, "sub", sub_on, docs) })
            })
            .collect();
        let missing_docs = m.get("doc_count").and_then(Value::as_u64).unwrap_or(0);
        let missing_ev = sum_of(&m, "ev", ev_on, missing_docs);
        let missing_sub = sum_of(&m, "sub", sub_on, missing_docs);
        // "All others" is what the day measured less the top values and the missing ones.
        let rest = |total: Option<u64>, missing: Option<u64>, each: fn(&TopValue) -> Option<u64>| {
            let total = total?;
            let shown: u64 = top.iter().filter_map(each).sum::<u64>() + missing.unwrap_or(0);
            Some(total.saturating_sub(shown))
        };
        day.fields.insert(key.into(), FieldAgg {
            field: Some(field),
            error: None,
            other_docs: t.get("sum_other_doc_count").and_then(Value::as_u64).unwrap_or(0),
            missing_docs,
            other_event_bytes: rest(day.event_bytes, missing_ev, |v| v.event_bytes),
            missing_event_bytes: missing_ev,
            other_sub_bytes: rest(day.sub_bytes, missing_sub, |v| v.sub_bytes),
            missing_sub_bytes: missing_sub,
            error_bound: t.get("doc_count_error_upper_bound").and_then(Value::as_u64),
            top,
        });
    }
    day.aggregated_at = Some(now_ms);
    // An answer with failed shards or a time-out is not final, however old the day; nor is
    // one that could not count the time-split part.
    let partial = partial_answer(res).or_else(|| group.split_missing.as_ref()
        .map(|why| format!("the indices split by time were not counted: {why}; asked again on the next run")));
    day.closed_indices = group.indices.saturating_sub(group.open);
    // Indices this listing found red (open, a primary with no copy): the answer may lack them
    // whether or not it says so.
    let red = group.unreadable.saturating_sub(day.closed_indices);
    day.unreadable_indices = day.unreadable_indices.max(group.unreadable);
    let red = (red > 0).then(|| format!("{red} of its {} indices red (a primary shard with no copy): their documents may be \
                                          in no figure; asked again on the next run", group.indices));
    let split_red = (group.split_red > 0).then(|| {
        let r = super::Reach { split_red: group.split_red, ..super::Reach::default() };
        format!("{}; asked again on the next run", r.short_of().map(|(_, w)| w).unwrap_or_default())
    });
    let split_closed = (!group.split_closed.is_empty()).then(|| super::split_closed_note(&group.split_closed));
    let blocked = day.final_blocked();
    day.is_final = partial.is_none() && split_red.is_none() && split_closed.is_none() && blocked.is_none() && day.live
        && parse_day(&day.day).is_some_and(|d| is_closed(d, today));
    // Only this rule makes a day final, and it asks for every index: said on the day, so a final
    // day an older version made is told apart (`Day::read_by_older`).
    day.read_whole = day.is_final;
    let closed = (day.closed_indices > 0).then(|| closed_note(day.closed_indices, group.indices));
    day.error = partial.clone().or(closed).or(red).or(split_red).or(split_closed).or(blocked);
    partial
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> NaiveDate {
        parse_day(s).unwrap()
    }

    #[test]
    fn index_format_glob_day_and_source() {
        let f = IndexFormat::new("logstash-*-YYYY.MM.DD").unwrap();
        assert_eq!(f.glob(), "logstash-*-*");
        assert_eq!(f.for_day(d("2026-10-20")), "logstash-*-2026.10.20");
        assert_eq!(f.parse("logstash-linux-2026.10.20"), Some((d("2026-10-20"), "linux".into())));
        // The source part may contain '-'.
        assert_eq!(f.parse("logstash-win-dc-01-2026.10.20"), Some((d("2026-10-20"), "win-dc-01".into())));
        // Not a day index, not a real date, no source.
        assert_eq!(f.parse("logstash-linux-2026.10"), None);
        assert_eq!(f.parse("logstash-linux-2026.09.31"), None);
        assert_eq!(f.parse("logstash--2026.10.20"), None);
        assert_eq!(f.parse("xlogstash-linux-2026.10.20"), None);
        // Regex characters in the literal part are literal.
        let g = IndexFormat::new("app.(x)-*-YYYY.MM.DD-000001").unwrap();
        assert_eq!(g.parse("app.(x)-web-2026.01.02-000001"), Some((d("2026-01-02"), "web".into())));
        assert_eq!(g.parse("appX(x)-web-2026.01.02-000001"), None);
        assert!(IndexFormat::new("logstash-YYYY.MM.DD").is_none());
    }

    fn cat() -> Value {
        json!([
            { "index": "logstash-linux-2026.10.20", "status": "open", "docs.count": "10", "pri.store.size": "1000", "store.size": "2000" },
            { "index": "logstash-win-dc-2026.10.20", "status": "open", "pri.store.size": "500", "store.size": "1000" },
            { "index": "logstash-linux-2026.10.21", "status": "close", "pri.store.size": null, "store.size": null },
            { "index": "logstash-linux-2026.10", "status": "open", "pri.store.size": "7", "store.size": "7" },
        ])
    }

    /// The legacy format, days from the names: the collector before 0.3.53.
    fn legacy() -> Indices {
        Indices { naming: Naming::Format(IndexFormat::new("logstash-*-YYYY.MM.DD").unwrap()), day_from: DayFrom::Name, time_field: "@timestamp".into() }
    }

    #[test]
    fn cat_groups_by_the_day_in_the_name() {
        let l = read_cat(&cat(), &legacy());
        assert_eq!(l.matched, 3);
        assert_eq!(l.skipped, vec!["logstash-linux-2026.10"]);
        let g = &l.days[&d("2026-10-20")];
        assert_eq!((g.indices, g.open, g.pri_bytes, g.total_bytes), (2, 2, 1500, 3000));
        assert_eq!(g.sources["win-dc"].pri_bytes, Some(500));
        assert!(l.time_split.is_empty(), "the legacy format splits nothing by time");
        let closed = &l.days[&d("2026-10-21")];
        assert_eq!((closed.indices, closed.open, closed.unreadable, closed.pri_bytes), (1, 0, 1, 0), "no size is unreadable, not 0 bytes");
        let mut days = BTreeMap::new();
        apply_totals(&mut days, "2026-10", &l, &Split::None, 1);
        let x = &days["2026-10-21"];
        assert_eq!((x.sizes(), x.unreadable_indices, x.sources["linux"].sizes()), ((None, None), 1, (None, None)), "a closed index has no size: not measured, never 0");
    }

    /// One of a day's two indices closed, or red: no bare sum of the other, and never final.
    #[test]
    fn a_day_with_a_closed_index_has_no_size_and_is_not_final_until_it_is_opened() {
        let cat = |status: &str, size: Value| json!([
            { "index": "logstash-linux-2026.10.20", "status": "open", "pri.store.size": "1000", "store.size": "2000" },
            { "index": "logstash-win-2026.10.20", "status": status, "pri.store.size": size, "store.size": size }]);
        let l = read_cat(&cat("close", Value::Null), &legacy());
        let mut days = BTreeMap::new();
        apply_totals(&mut days, "2026-10", &l, &Split::None, 1);
        let day = days.get_mut("2026-10-20").unwrap();
        assert_eq!((day.indices, day.pri_bytes, day.sizes()), (2, Some(1000), (None, None)), "the open index's size is kept, not shown as the day's");
        let g = &l.days[&d("2026-10-20")];
        assert!(needs_search(day, Some(g), false));
        let whole = json!({ "_shards": { "failed": 0 }, "hits": { "total": { "value": 5 } }, "aggregations": {} });
        let late = super::super::schedule::final_from(d("2026-10-20")) + 1;
        assert_eq!(apply_search(day, &whole, &[], g, d("2026-10-29"), late), None, "no fault of the run");
        assert!(!day.is_final, "half a day is not final");
        assert_eq!((day.docs, day.closed_indices), (Some(5), 1));
        assert!(day.error.as_deref().unwrap().starts_with("1 of its 2 indices closed"), "{:?}", day.error);
        assert!(!needs_search(day, Some(g), false), "searched again when it is opened, not every run");
        let open = read_cat(&cat("open", json!("500")), &legacy());
        let g = &open.days[&d("2026-10-20")];
        assert!(needs_search(day, Some(g), false));
        apply_totals(&mut days, "2026-10", &open, &Split::None, late);
        let day = days.get_mut("2026-10-20").unwrap();
        apply_search(day, &whole, &[], g, d("2026-10-29"), late + 1);
        assert!(day.is_final && day.error.is_none() && day.closed_indices == 0);
        assert_eq!(day.sizes(), (Some(1500), Some(2500)));
    }

    /// A final day whose indices go one by one (or close) keeps what was measured while they
    /// were all there, and says how many went.
    #[test]
    fn a_final_day_keeps_its_recorded_sizes_when_some_of_its_indices_are_deleted() {
        let l = read_cat(&cat(), &legacy());
        let mut days = BTreeMap::new();
        apply_totals(&mut days, "2026-10", &l, &Split::None, 1);
        let g = l.days[&d("2026-10-20")].clone();
        let whole = json!({ "hits": { "total": { "value": 30 } }, "aggregations": {} });
        apply_search(days.get_mut("2026-10-20").unwrap(), &whole, &[], &g, d("2026-10-29"), 5);
        assert!(days["2026-10-20"].is_final);
        let fewer = read_cat(&json!([
            { "index": "logstash-linux-2026.10.20", "status": "open", "pri.store.size": "1000", "store.size": "2000" }]), &legacy());
        assert!(apply_totals(&mut days, "2026-10", &fewer, &Split::None, 9));
        let x = &days["2026-10-20"];
        assert_eq!((x.indices, x.sizes(), x.sources.len(), x.gone_indices, x.docs), (2, (Some(1500), Some(3000)), 2, 1, Some(30)),
                   "the recorded day, not what is left of it");
        assert_eq!(x.totals_at, 1, "read when it was read");
        // Closed instead of deleted: the same.
        let shut = read_cat(&json!([
            { "index": "logstash-linux-2026.10.20", "status": "open", "pri.store.size": "1000", "store.size": "2000" },
            { "index": "logstash-win-dc-2026.10.20", "status": "close", "pri.store.size": null, "store.size": null }]), &legacy());
        apply_totals(&mut days, "2026-10", &shut, &Split::None, 10);
        assert_eq!((days["2026-10-20"].sizes(), days["2026-10-20"].gone_indices), ((Some(1500), Some(3000)), 1));
        // A final day made final by a version before 0.3.105 (no `read_whole`): whatever is closed
        // or deleted since, it stays final with the figures it has — never read again in their
        // place, never dropped to not final — and says that whether every index was read is not
        // recorded. Its listing's `sized_whole` changes nothing: it is the listing's, not the read's.
        let mut old = days.clone();
        let x = old.get_mut("2026-10-20").unwrap();
        (x.read_whole, x.gone_indices, x.index_names) = (false, 0, BTreeSet::new());
        assert!(x.sized_whole && x.read_by_older());
        let before = x.clone();
        for (listing, at) in [(&shut, 10), (&fewer, 11), (&l, 12)] {
            apply_totals(&mut old, "2026-10", listing, &Split::None, late("2026-10-20") + at);
            let x = &old["2026-10-20"];
            assert!(x.is_final && x.read_by_older(), "{x:?}");
            assert_eq!((x.docs, x.pri_bytes, x.total_bytes, x.totals_at, x.unreadable_indices), (before.docs, before.pri_bytes, before.total_bytes, before.totals_at, 0),
                       "never overwritten");
            assert!(!needs_search(x, listing.days.get(&d("2026-10-20")), false), "never read again");
            assert!(!x.clone().settle(), "and read as final");
            assert!(super::super::derive::day_notes(x).contains(&super::super::READ_BY_OLDER.to_string()), "{:?}", super::super::derive::day_notes(x));
        }
        // Even one an older version summed as 0 bytes (its indices closed then): kept, and said.
        let x = old.get_mut("2026-10-20").unwrap();
        (x.pri_bytes, x.total_bytes) = (Some(0), Some(0));
        assert!(!x.settle() && x.is_final && x.read_by_older());
        // All there again: read again.
        apply_totals(&mut days, "2026-10", &l, &Split::None, 11);
        assert_eq!((days["2026-10-20"].gone_indices, days["2026-10-20"].totals_at), (0, 11));
    }

    /// A sum over documents that all lack the field answers 0.0: not measured, not 0.
    #[test]
    fn a_sum_no_document_carries_is_not_measured_and_a_partial_one_counts_what_lacks_it() {
        let mut rows = resolve_rows(&fc(), &VolumeSettings::default());
        rows.iter_mut().find(|r| r.key == "eventSize").unwrap().resolved = Some("event_logsize".into());
        let g = DayGroup { indices: 1, open: 1, index_source: [("i".to_string(), "linux".to_string())].into(), ..DayGroup::default() };
        let mut day = Day { day: "2026-10-20".into(), live: true, ..Day::default() };
        day.sources.insert("linux".into(), SourceTotals::default());
        let res = |n: u64| json!({ "hits": { "total": { "value": 400 } }, "aggregations": {
            "ev": { "value": if n == 0 { 0.0 } else { 900.0 } }, "ev_n": { "value": n }, "sub": { "value": 0.0 }, "sub_n": { "value": 0 },
            "by_index": { "buckets": [{ "key": "i", "doc_count": 400, "ev": { "value": 0.0 }, "ev_n": { "value": 0 } }] },
            "f_tag": { "doc_count_error_upper_bound": 7, "sum_other_doc_count": 0, "buckets": [{ "key": "fw", "doc_count": 400, "ev": { "value": 0.0 }, "ev_n": { "value": 0 } }] },
            "m_tag": { "doc_count": 0, "ev": { "value": 0.0 }, "ev_n": { "value": 0 } } } });
        apply_search(&mut day, &res(0), &rows, &g, d("2026-10-29"), 5);
        assert_eq!((day.docs, day.event_bytes, day.event_missing_docs, day.sub_bytes), (Some(400), None, Some(400), None));
        assert_eq!(day.sources["linux"].event_bytes, None);
        let tag = &day.fields["tag"];
        assert_eq!((tag.top[0].event_bytes, tag.missing_event_bytes, tag.error_bound), (None, Some(0), Some(7)), "no missing document: 0 is true there");
        apply_search(&mut day, &res(150), &rows, &g, d("2026-10-29"), 6);
        assert_eq!((day.event_bytes, day.event_missing_docs), (Some(900), Some(250)), "the sum stands, and 250 documents are not in it");
    }

    #[test]
    fn totals_refresh_and_vanished_days_go_live_false_for_good() {
        let l = read_cat(&cat(), &legacy());
        let mut days = BTreeMap::new();
        days.insert("2026-10-05".to_string(), Day { day: "2026-10-05".into(), live: true, is_final: true, totals_at: 1,
                                                     pri_bytes: Some(42), docs: Some(9), ..Day::default() });
        assert!(apply_totals(&mut days, "2026-10", &l, &Split::None, 100));
        let gone = &days["2026-10-05"];
        assert!(!gone.live, "no indices any more");
        assert_eq!((gone.pri_bytes, gone.docs), (Some(42), Some(9)), "the record is kept as it was");
        let d20 = &days["2026-10-20"];
        assert!(d20.live && !d20.is_final);
        assert_eq!((d20.indices, d20.pri_bytes, d20.total_bytes, d20.totals_at, d20.docs), (2, Some(1500), Some(3000), 100, None));

        // Reappearing indices do not bring a live:false day back.
        let mut back = l.clone();
        back.days.insert(d("2026-10-05"), DayGroup { indices: 1, open: 1, pri_bytes: 1, ..DayGroup::default() });
        apply_totals(&mut days, "2026-10", &back, &Split::None, 200);
        assert!(!days["2026-10-05"].live);
        assert_eq!(days["2026-10-05"].pri_bytes, Some(42));
        // Other months' days in the listing do not land in this month's file.
        assert!(days.keys().all(|k| k.starts_with("2026-10")));
    }

    fn fc() -> Value {
        json!({ "indices": ["logstash-linux-2026.10.20"], "fields": {
            "tag1": { "keyword": { "type": "keyword", "searchable": true, "aggregatable": true } },
            "fwdtag": { "text": { "type": "text", "searchable": true, "aggregatable": false } },
            "fwdtag.keyword": { "keyword": { "type": "keyword", "searchable": true, "aggregatable": true } },
            "src_hostname": { "text": { "type": "text", "searchable": true, "aggregatable": false } },
            "host.ip": { "ip": { "type": "ip", "searchable": true, "aggregatable": true } },
            "event_logsize": { "keyword": { "type": "keyword", "searchable": true, "aggregatable": true } },
            "sub_size": { "long": { "type": "long", "searchable": true, "aggregatable": true } },
        } })
    }

    #[test]
    fn rows_resolve_left_to_right_text_to_keyword_sums_numeric() {
        let rows = resolve_rows(&fc(), &VolumeSettings::default());
        let get = |k: &str| rows.iter().find(|r| r.key == k).unwrap().clone();
        assert_eq!(get("tag").resolved.as_deref(), Some("tag1"));
        let fwd = get("forwarder");
        assert_eq!(fwd.resolved.as_deref(), Some("fwdtag.keyword"), "fwd_tag is unknown, fwdtag is text with a keyword");
        assert!(fwd.note.contains("using fwdtag.keyword"), "{}", fwd.note);
        let host = get("sourceHost");
        assert_eq!(host.resolved, None, "text without .keyword, and host.name is not mapped");
        assert!(host.note.contains("src_hostname: text with no .keyword") && host.note.contains("host.name: not in the mapping"), "{}", host.note);
        assert_eq!(get("sourceIp").resolved.as_deref(), Some("host.ip"));
        assert_eq!(get("sourceIp").kind.as_deref(), Some("ip"));
        let ev = get("eventSize");
        assert_eq!(ev.resolved, None, "a keyword is not a number to sum");
        assert!(ev.note.contains("not numeric"), "{}", ev.note);
        assert_eq!(get("subSize").resolved.as_deref(), Some("sub_size"));
        assert_eq!(get("extra").resolved, None);
        assert!(field_caps_fields(&VolumeSettings::default(), false).contains(&"src_hostname.keyword".to_string()));
    }

    #[test]
    fn the_search_body_has_the_contract_shape_and_leaves_out_what_did_not_resolve() {
        let rows = resolve_rows(&fc(), &VolumeSettings::default());
        let b = search_body(&rows, 25);
        assert_eq!(b["size"], 0);
        assert_eq!(b["track_total_hits"], true);
        let a = &b["aggs"];
        assert!(a.get("ev").is_none(), "eventSize did not resolve: no ev agg anywhere");
        assert_eq!(a["sub"], json!({ "sum": { "field": "sub_size" } }));
        assert_eq!(a["by_index"]["terms"], json!({ "field": "_index", "size": 1000 }));
        assert_eq!(a["sub_n"], json!({ "value_count": { "field": "sub_size" } }), "how many documents the sum is over");
        assert_eq!(a["by_index"]["aggs"], json!({ "sub": { "sum": { "field": "sub_size" } }, "sub_n": { "value_count": { "field": "sub_size" } } }));
        assert_eq!(a["f_tag"]["terms"], json!({ "field": "tag1", "size": 25, "shard_size": 500 }));
        assert_eq!(a["m_tag"]["missing"], json!({ "field": "tag1" }));
        assert_eq!(a["f_forwarder"]["terms"]["field"], "fwdtag.keyword");
        assert!(a.get("f_sourceHost").is_none() && a.get("m_sourceHost").is_none());
        assert!(a.get("f_extra").is_none());
    }

    #[test]
    fn a_search_answer_lands_in_its_day() {
        let l = read_cat(&cat(), &legacy());
        let mut days = BTreeMap::new();
        apply_totals(&mut days, "2026-10", &l, &Split::None, 1);
        let mut rows = resolve_rows(&fc(), &VolumeSettings::default());
        // Make eventSize resolve too, to see both sums.
        rows.iter_mut().find(|r| r.key == "eventSize").unwrap().resolved = Some("event_logsize".into());
        let res = json!({ "hits": { "total": { "value": 100, "relation": "eq" } }, "aggregations": {
            "ev": { "value": 5000.0 }, "sub": { "value": 300.0 },
            "by_index": { "sum_other_doc_count": 0, "buckets": [
                { "key": "logstash-linux-2026.10.20", "doc_count": 80, "ev": { "value": 4000.0 }, "sub": { "value": 200.0 } },
                { "key": "logstash-win-dc-2026.10.20", "doc_count": 20, "ev": { "value": 1000.0 }, "sub": { "value": 100.0 } },
            ] },
            "f_tag": { "sum_other_doc_count": 10, "buckets": [
                { "key": "fw", "doc_count": 60, "ev": { "value": 3000.0 }, "sub": { "value": 100.0 } },
                { "key": "proxy", "doc_count": 20, "ev": { "value": 1000.0 }, "sub": { "value": 50.0 } },
            ] },
            "m_tag": { "doc_count": 10, "ev": { "value": 500.0 }, "sub": { "value": 0.0 } },
        } });
        let day = days.get_mut("2026-10-20").unwrap();
        apply_search(day, &res, &rows, &l.days[&d("2026-10-20")], d("2026-10-29"), 50);
        assert_eq!((day.docs, day.event_bytes, day.sub_bytes), (Some(100), Some(5000), Some(300)));
        assert!(day.is_final, "before today: final");
        assert_eq!(day.sources["linux"].docs, Some(80));
        assert_eq!(day.sources["win-dc"].event_bytes, Some(1000));
        let tag = &day.fields["tag"];
        assert_eq!(tag.top[0], TopValue { value: "fw".into(), docs: 60, event_bytes: Some(3000), sub_bytes: Some(100) });
        assert_eq!((tag.other_docs, tag.missing_docs), (10, 10));
        assert_eq!(tag.other_event_bytes, Some(500), "5000 - 3000 - 1000 - 500 missing");
        assert_eq!(tag.missing_event_bytes, Some(500));
        assert!(day.fields["sourceHost"].error.is_some(), "unresolved rows carry an error, never 0");
        assert_eq!(day.fields["sourceHost"].field, None);

        // Today: never final.
        let mut today = Day { day: "2026-10-29".into(), live: true, ..Day::default() };
        apply_search(&mut today, &res, &rows, &DayGroup::default(), d("2026-10-29"), 50);
        assert!(!today.is_final);
        assert!(needs_search(&today, Some(&DayGroup { open: 1, ..DayGroup::default() }), false));
        assert!(!needs_search(day, Some(&DayGroup { open: 1, ..DayGroup::default() }), false), "final days are not asked again");
        assert!(!needs_search(&today, Some(&DayGroup { open: 0, indices: 1, ..DayGroup::default() }), false), "only closed indices");
    }

    /// A past day that stays unfinished is asked again while its indices are live, and its
    /// `error` says why it is not final.
    #[test]
    fn an_unfinished_past_day_is_asked_again_and_says_why() {
        let rows = resolve_rows(&json!({ "fields": {} }), &VolumeSettings::default());
        let today = d("2026-10-29");
        let open = DayGroup { indices: 2, open: 2, ..DayGroup::default() };
        // Shards failed: the figures are kept, the day is not final and is searched again.
        let mut day = Day { day: "2026-10-20".into(), live: true, ..Day::default() };
        let partial = json!({ "_shards": { "total": 4, "successful": 3, "failed": 1,
                                           "failures": [{ "reason": { "type": "x", "reason": "node left" } }] },
                              "hits": { "total": { "value": 7 } }, "aggregations": {} });
        apply_search(&mut day, &partial, &rows, &open, today, 1);
        assert_eq!(day.docs, Some(7));
        assert!(!day.is_final, "a partial answer is not final");
        assert!(day.error.as_deref().unwrap().starts_with("1 of 4 shards failed (node left)"), "{:?}", day.error);
        assert!(needs_search(&day, Some(&open), false), "asked again on the next run");
        let timed = json!({ "timed_out": true, "hits": { "total": { "value": 7 } } });
        apply_search(&mut day, &timed, &rows, &open, today, 2);
        assert!(!day.is_final && day.error.as_deref().unwrap().contains("timed out"));
        // A whole answer later makes it final and clears the error.
        apply_search(&mut day, &json!({ "_shards": { "total": 4, "failed": 0 }, "hits": { "total": { "value": 9 } } }), &rows, &open, today, 3);
        assert!(day.is_final && day.error.is_none());

        // Closed indices: not searched, and says so; open again, searched again.
        let closed = DayGroup { indices: 1, open: 0, ..DayGroup::default() };
        let waiting = Day { day: "2026-10-21".into(), live: true, ..Day::default() };
        assert!(!needs_search(&waiting, Some(&closed), false));
        assert!(not_searched_why(&waiting, Some(&closed), &Split::None, today).unwrap().contains("1 of its 1 indices closed"));
        assert!(needs_search(&waiting, Some(&DayGroup { indices: 1, open: 1, ..DayGroup::default() }), false));
        assert_eq!(not_searched_why(&waiting, Some(&closed), &Split::None, d("2026-10-21")), None, "today is not past");
        assert_eq!(not_searched_why(&day, Some(&closed), &Split::None, today), None, "a final day needs no reason");

        // Indices gone before the day was final: live false for good, and the error says so.
        let mut days = BTreeMap::new();
        days.insert("2026-10-22".to_string(), Day { day: "2026-10-22".into(), live: true, totals_at: 1, aggregated_at: Some(1), ..Day::default() });
        days.insert("2026-10-23".to_string(), Day { day: "2026-10-23".into(), live: true, totals_at: 1, ..Day::default() });
        apply_totals(&mut days, "2026-10", &Listing::default(), &Split::None, 5);
        assert!(days["2026-10-22"].error.as_deref().unwrap().contains("last ones measured"));
        assert!(days["2026-10-23"].error.as_deref().unwrap().contains("only its sizes"));
    }

    #[test]
    fn no_event_field_means_null_not_zero() {
        let rows = resolve_rows(&json!({ "fields": {} }), &VolumeSettings::default());
        let mut day = Day { day: "2026-10-20".into(), live: true, ..Day::default() };
        day.sources.insert("linux".into(), SourceTotals::default());
        let res = json!({ "hits": { "total": { "value": 7 } }, "aggregations": { "by_index": { "buckets": [] } } });
        apply_search(&mut day, &res, &rows, &DayGroup::default(), d("2026-10-29"), 1);
        assert_eq!(day.docs, Some(7));
        assert_eq!(day.event_bytes, None);
        assert_eq!(day.sub_bytes, None);
        assert_eq!(day.sources["linux"].docs, Some(0));
        assert_eq!(day.sources["linux"].event_bytes, None);
    }

    /* ------------------------- final means complete (0.3.105) ------------------------- */

    fn late(day: &str) -> i64 {
        super::super::schedule::final_from(d(day)) + 1
    }

    fn whole(docs: u64) -> Value {
        json!({ "_shards": { "total": 2, "successful": 2, "skipped": 0, "failed": 0 }, "hits": { "total": { "value": docs } }, "aggregations": {} })
    }

    /// A red index — a primary shard with no copy — may still give `_cat` a size (the shards that
    /// are there) and leave the search's `_shards.failed` at 0. The listing's `health` says it:
    /// the day is not final, says so, and is asked again on every run until it is green.
    #[test]
    fn a_red_index_keeps_its_day_from_being_final_whatever_the_answer_says() {
        let cat = |health: &str| json!([
            { "index": "logstash-linux-2026.10.20", "status": "open", "health": "green", "pri.store.size": "1000", "store.size": "2000" },
            { "index": "logstash-win-2026.10.20", "status": "open", "health": health, "pri.store.size": "300", "store.size": "300" }]);
        let red = read_cat(&cat("red"), &legacy());
        let g = &red.days[&d("2026-10-20")];
        assert_eq!((g.indices, g.open, g.unreadable, g.pri_bytes), (2, 2, 1, 1000), "a red index's size is that of the shards that are left: not the index's");
        let mut days = BTreeMap::new();
        apply_totals(&mut days, "2026-10", &red, &Split::None, 1);
        let day = days.get_mut("2026-10-20").unwrap();
        assert_eq!(day.sizes(), (None, None));
        let at = late("2026-10-20");
        assert_eq!(apply_search(day, &whole(9), &[], g, d("2026-10-29"), at), None,
                   "a red index is the day's, not a failed run: no retry of its own, the prune goes on");
        assert!(!day.is_final, "not every shard of the day was read");
        assert!(day.error.as_deref().unwrap().starts_with("1 of its 2 indices red"), "{:?}", day.error);
        assert!(needs_search(day, Some(g), false), "asked again on the next run");
        // Green again: read whole, final.
        let green = read_cat(&cat("green"), &legacy());
        apply_totals(&mut days, "2026-10", &green, &Split::None, at + 1);
        let day = days.get_mut("2026-10-20").unwrap();
        apply_search(day, &whole(12), &[], &green.days[&d("2026-10-20")], d("2026-10-29"), at + 2);
        assert!(day.is_final && day.error.is_none(), "{day:?}");
        assert_eq!((day.docs, day.sizes()), (Some(12), (Some(1300), Some(2300))));
    }

    /// Closed indices: never final, the count said, and the fix (open it) said with it — on a
    /// day searched for its open indices, and on one whose indices are all closed.
    #[test]
    fn a_closed_index_says_how_to_have_its_day_measured() {
        let some = DayGroup { indices: 2, open: 1, unreadable: 1, ..DayGroup::default() };
        let mut day = Day { day: "2026-10-20".into(), live: true, indices: 2, unreadable_indices: 1, ..Day::default() };
        apply_search(&mut day, &whole(5), &[], &some, d("2026-10-29"), late("2026-10-20"));
        assert!(!day.is_final);
        assert!(day.error.as_deref().unwrap().contains("open the index to have the day measured"), "{:?}", day.error);
        let all = DayGroup { indices: 2, open: 0, unreadable: 2, ..DayGroup::default() };
        let mut shut = Day { day: "2026-10-21".into(), live: true, indices: 2, unreadable_indices: 2, totals_at: 1, ..Day::default() };
        assert!(!needs_search(&shut, Some(&all), false));
        assert!(note_not_searched(&mut shut, Some(&all), &Split::None, d("2026-10-29")));
        assert_eq!(shut.closed_indices, 2, "how many, for the status");
        assert!(shut.error.as_deref().unwrap().starts_with("not aggregated: 2 of its 2 indices closed"), "{:?}", shut.error);
        assert!(shut.error.as_deref().unwrap().contains("open the index"), "{:?}", shut.error);
        assert!(!note_not_searched(&mut shut, Some(&all), &Split::None, d("2026-10-29")), "said once");
    }

    /// Documents without event_logsize are what the data holds: the sum over the others is exact,
    /// the day is final, and the note says it plainly — never "incomplete", never estimated.
    #[test]
    fn documents_without_event_size_leave_the_day_final_and_are_counted() {
        let mut rows = resolve_rows(&fc(), &VolumeSettings::default());
        rows.iter_mut().find(|r| r.key == "eventSize").unwrap().resolved = Some("event_logsize".into());
        let g = DayGroup { indices: 1, open: 1, index_source: [("i".to_string(), "linux".to_string())].into(), ..DayGroup::default() };
        let mut day = Day { day: "2026-10-20".into(), live: true, indices: 1, sized_whole: true, pri_bytes: Some(10), total_bytes: Some(20), ..Day::default() };
        let res = json!({ "_shards": { "total": 1, "successful": 1, "failed": 0 }, "hits": { "total": { "value": 10 } }, "aggregations": {
            "ev": { "value": 700.0 }, "ev_n": { "value": 7 }, "by_index": { "buckets": [{ "key": "i", "doc_count": 10, "ev": { "value": 700.0 }, "ev_n": { "value": 7 } }] } } });
        apply_search(&mut day, &res, &rows, &g, d("2026-10-29"), late("2026-10-20"));
        assert!(day.is_final && day.error.is_none(), "{day:?}");
        assert_eq!((day.event_bytes, day.event_missing_docs), (Some(700), Some(3)), "the sum of the seven that carry it, exactly");
        assert_eq!(day.final_blocked(), None);
        let notes = super::super::derive::day_notes(&day);
        assert_eq!(notes, vec!["3 of 10 documents have no event_logsize: the sum is over the ones that carry it".to_string()]);
    }

    /// Indices deleted before the final read (retention): the day keeps what was measured while
    /// they were all there, is never searched again — a read now would count only what is left —
    /// and is never final. All of them gone: `live: false`, the same words.
    #[test]
    fn indices_deleted_before_the_final_read_keep_the_day_not_final_for_good() {
        let both = read_cat(&json!([
            { "index": "logstash-linux-2026.10.20", "status": "open", "pri.store.size": "1000", "store.size": "2000" },
            { "index": "logstash-win-2026.10.20", "status": "open", "pri.store.size": "500", "store.size": "1000" }]), &legacy());
        let mut days = BTreeMap::new();
        apply_totals(&mut days, "2026-10", &both, &Split::None, 1);
        // Read the day after: not final yet (less than 24 h after it ended).
        let early = super::super::schedule::final_from(d("2026-10-20")) - 3_600_000;
        apply_search(days.get_mut("2026-10-20").unwrap(), &whole(30), &[], &both.days[&d("2026-10-20")], d("2026-10-20"), early);
        assert!(!days["2026-10-20"].is_final);
        // One index goes once the day is over by 24 hours, before the final read.
        let one = read_cat(&json!([
            { "index": "logstash-linux-2026.10.20", "status": "open", "pri.store.size": "1000", "store.size": "2000" }]), &legacy());
        assert!(apply_totals(&mut days, "2026-10", &one, &Split::None, late("2026-10-20")));
        let day = days.get_mut("2026-10-20").unwrap();
        assert_eq!((day.gone_before_final, day.indices, day.docs, day.sizes()), (1, 2, Some(30), (Some(1500), Some(3000))),
                   "the last figures, of both indices");
        assert!(day.error.as_deref().unwrap().starts_with(super::super::DELETED_BEFORE_FINAL), "{:?}", day.error);
        let g = &one.days[&d("2026-10-20")];
        assert!(!needs_search(day, Some(g), false), "not read again: what is left is not the day");
        assert_eq!(super::super::backfill::classify(Some(day), Some(g), false), super::super::backfill::Kind::Gone);
        // Even a whole answer cannot make it final.
        apply_search(day, &whole(10), &[], g, d("2026-10-29"), late("2026-10-20"));
        assert!(!day.is_final && day.error.as_deref().unwrap().starts_with(super::super::DELETED_BEFORE_FINAL));
        // Another index for the day later (not the one that went): still not final, the count stays.
        let other = read_cat(&json!([
            { "index": "logstash-linux-2026.10.20", "status": "open", "pri.store.size": "1000", "store.size": "2000" },
            { "index": "logstash-mac-2026.10.20", "status": "open", "pri.store.size": "50", "store.size": "100" }]), &legacy());
        apply_totals(&mut days, "2026-10", &other, &Split::None, late("2026-10-20") + 3);
        assert_eq!((days["2026-10-20"].is_final, days["2026-10-20"].gone_before_final), (false, 1));
        // Every index it recorded listed again (a short listing before, not a deletion): cleared,
        // the day is read as any day (tests/volume.rs has the run).
        let mut again = days.clone();
        apply_totals(&mut again, "2026-10", &both, &Split::None, late("2026-10-20") + 3);
        assert_eq!(again["2026-10-20"].gone_before_final, 0);
        assert!(needs_search(&again["2026-10-20"], both.days.get(&d("2026-10-20")), false));
        // All gone.
        apply_totals(&mut days, "2026-10", &Listing::default(), &Split::None, late("2026-10-20") + 4);
        let day = &days["2026-10-20"];
        assert!(!day.live && !day.is_final);
        assert!(day.error.as_deref().unwrap().starts_with(super::super::DELETED_BEFORE_FINAL), "{:?}", day.error);
    }

    /// A final day that lists an index its final read did not have (created late, restored) stays
    /// final with the figures of its final read, says the new index is in no figure, and is read
    /// again — into a copy kept only when that read is whole. A read that is not whole (failed
    /// shards, an index closed or red) never replaces its figures.
    #[test]
    fn a_new_index_on_a_final_day_is_read_again_and_only_a_whole_read_replaces_it() {
        let one = read_cat(&json!([
            { "index": "logstash-linux-2026.10.20", "status": "open", "pri.store.size": "1000", "store.size": "2000" }]), &legacy());
        let mut days = BTreeMap::new();
        apply_totals(&mut days, "2026-10", &one, &Split::None, 1);
        apply_search(days.get_mut("2026-10-20").unwrap(), &whole(30), &[], &one.days[&d("2026-10-20")], d("2026-10-29"), late("2026-10-20"));
        assert!(days["2026-10-20"].is_final);
        let final_read = days["2026-10-20"].clone();
        let two = |health: &str, status: &str| read_cat(&json!([
            { "index": "logstash-linux-2026.10.20", "status": "open", "health": health, "pri.store.size": "1000", "store.size": "2000" },
            { "index": "logstash-late-2026.10.20", "status": status, "pri.store.size": "50", "store.size": "100" }]), &legacy());
        let at = late("2026-10-20") + 10;
        // One of them closed or red now: not read (the read would not be whole), kept as it was.
        for l in [two("green", "close"), two("red", "open")] {
            apply_totals(&mut days, "2026-10", &l, &Split::None, at);
            let day = &days["2026-10-20"];
            assert!(day.is_final && day.appeared_after_final == 1 && day.docs == Some(30), "{day:?}");
            assert!(!needs_search(day, l.days.get(&d("2026-10-20")), false));
        }
        let open = two("green", "open");
        let g = &open.days[&d("2026-10-20")];
        apply_totals(&mut days, "2026-10", &open, &Split::None, at + 1);
        let day = days.get_mut("2026-10-20").unwrap();
        assert!(day.is_final && day.docs == Some(30) && day.sizes() == final_read.sizes(), "the figures of its final read: {day:?}");
        assert!(super::super::derive::day_notes(day).iter().any(|n| n.starts_with("1 index dated on the day appeared after its final read")));
        assert!(needs_search(day, Some(g), false), "read again");
        // A read with failed shards: the final figures stay, and it is a failed run.
        let cut = json!({ "_shards": { "total": 2, "successful": 1, "failed": 1 }, "hits": { "total": { "value": 3 } } });
        assert!(apply_search(day, &cut, &[], g, d("2026-10-29"), at + 2).is_some());
        assert_eq!((day.is_final, day.docs, day.appeared_after_final), (true, Some(30), 1), "never replaced by a read that is not whole");
        // A whole read: it is the day now, final.
        assert_eq!(apply_search(day, &whole(35), &[], g, d("2026-10-29"), at + 3), None);
        assert_eq!((day.is_final, day.docs, day.appeared_after_final, day.indices, day.sizes()), (true, Some(35), 0, 2, (Some(1050), Some(2100))));
        assert!(!needs_search(day, Some(g), false));
    }

    /// Indices deleted while the day is not yet over by 24 hours (today, yesterday): the ones left
    /// are the day, read on as any day's; the day says how many went and when, and is not frozen.
    #[test]
    fn indices_deleted_before_the_day_is_over_by_24_hours_leave_the_rest_read_on() {
        let both = read_cat(&json!([
            { "index": "logstash-linux-2026.10.20", "status": "open", "pri.store.size": "1000", "store.size": "2000" },
            { "index": "logstash-win-2026.10.20", "status": "open", "pri.store.size": "500", "store.size": "1000" }]), &legacy());
        let one = read_cat(&json!([
            { "index": "logstash-linux-2026.10.20", "status": "open", "pri.store.size": "1000", "store.size": "2000" }]), &legacy());
        let mut days = BTreeMap::new();
        let early = super::super::schedule::final_from(d("2026-10-20")) - 3_600_000;
        apply_totals(&mut days, "2026-10", &both, &Split::None, early - 10);
        apply_search(days.get_mut("2026-10-20").unwrap(), &whole(30), &[], &both.days[&d("2026-10-20")], d("2026-10-20"), early - 9);
        apply_totals(&mut days, "2026-10", &one, &Split::None, early);
        let day = days.get_mut("2026-10-20").unwrap();
        let g = &one.days[&d("2026-10-20")];
        assert_eq!((day.gone_before_final, day.deleted_indices, day.deleted_at, day.indices, day.sizes()), (0, 1, Some(early), 1, (Some(1000), Some(2000))));
        assert!(needs_search(day, Some(g), false), "read on");
        assert!(super::super::derive::day_notes(day).iter().any(|n| n.starts_with("1 index of this day was deleted (")), "said");
        // Its final read, of what is left: final, and the deletion still said.
        apply_search(day, &whole(10), &[], g, d("2026-10-29"), late("2026-10-20"));
        assert!(day.is_final && day.docs == Some(10) && day.deleted_indices == 1, "{day:?}");
    }

    /// What went and what appeared is told by identity, never by the day's count, where one
    /// deleted and one appearing cancel out. (a) A final day of 2 with 1 deleted and 1 new is not
    /// read again — a read now would lack the deleted one — and keeps its final read whole, sizes,
    /// sources and all. (b) A final day of 3 with 1 deleted and 2 new: the same, never replaced by
    /// a copy without the deleted one, whoever asks (the backfill reaches `apply_search` without
    /// `needs_search`). (c) A day not final, past its final time, with 1 deleted and 1 new: deleted
    /// before its final read, never final.
    #[test]
    fn a_deleted_index_and_a_new_one_do_not_cancel_out() {
        let cat = |names: &[&str]| read_cat(&Value::Array(names.iter().map(|n| json!({ "index": format!("logstash-{n}-2026.10.20"), "status": "open",
            "health": "green", "pri.store.size": "100", "store.size": "200" })).collect()), &legacy());
        let day_of = |names: &[&str]| {
            let l = cat(names);
            let mut days = BTreeMap::new();
            apply_totals(&mut days, "2026-10", &l, &Split::None, 1);
            apply_search(days.get_mut("2026-10-20").unwrap(), &whole(30), &[], &l.days[&d("2026-10-20")], d("2026-10-29"), late("2026-10-20"));
            assert!(days["2026-10-20"].is_final && days["2026-10-20"].read_whole);
            days
        };
        let at = late("2026-10-20") + 10;
        for (before, now, gone, appeared) in [(&["a", "b"][..], &["a", "c"][..], 1, 1), (&["a", "b", "x"][..], &["a", "x", "c", "e"][..], 1, 2)] {
            let mut days = day_of(before);
            let kept = days["2026-10-20"].clone();
            let l = cat(now);
            let g = &l.days[&d("2026-10-20")];
            apply_totals(&mut days, "2026-10", &l, &Split::None, at);
            let day = days.get_mut("2026-10-20").unwrap();
            assert_eq!((day.gone_indices, day.appeared_after_final), (gone, appeared), "{before:?} → {now:?}");
            assert_eq!((day.is_final, day.docs, day.indices, day.sizes(), &day.sources, &day.index_names),
                       (true, Some(30), kept.indices, kept.sizes(), &kept.sources, &kept.index_names), "the final read, as it was");
            assert!(!needs_search(day, Some(g), false), "not read again: {before:?} → {now:?}");
            assert_eq!(super::super::backfill::classify(Some(day), Some(g), false), super::super::backfill::Kind::Done);
            // Asked anyway: refused, nothing replaced.
            assert_eq!(apply_search(day, &whole(99), &[], g, d("2026-10-29"), at + 1), None);
            assert_eq!((day.is_final, day.docs, day.gone_indices), (true, Some(30), gone));
            // A final day the backfill would read (its documents not measured): refused all the same.
            day.docs = None;
            assert_eq!(super::super::backfill::classify(Some(day), Some(g), false), super::super::backfill::Kind::Gone);
            apply_search(day, &whole(99), &[], g, d("2026-10-29"), at + 2);
            assert_eq!((day.is_final, day.docs, day.indices), (true, None, kept.indices), "never a copy without the deleted one");
        }
        // (c) Not final, read early; past its final time one index deleted and one new.
        let both = cat(&["a", "b"]);
        let mut days = BTreeMap::new();
        apply_totals(&mut days, "2026-10", &both, &Split::None, 1);
        let early = super::super::schedule::final_from(d("2026-10-20")) - 3_600_000;
        apply_search(days.get_mut("2026-10-20").unwrap(), &whole(30), &[], &both.days[&d("2026-10-20")], d("2026-10-20"), early);
        let swapped = cat(&["a", "c"]);
        apply_totals(&mut days, "2026-10", &swapped, &Split::None, late("2026-10-20"));
        let day = days.get_mut("2026-10-20").unwrap();
        assert_eq!((day.is_final, day.gone_before_final, day.docs), (false, 1, Some(30)), "{day:?}");
        let g = &swapped.days[&d("2026-10-20")];
        assert!(!needs_search(day, Some(g), false));
        apply_search(day, &whole(20), &[], g, d("2026-10-29"), late("2026-10-20") + 1);
        assert!(!day.is_final, "never final");
        // The same before its final time: the deleted one is said, the new one read on.
        let mut days = BTreeMap::new();
        apply_totals(&mut days, "2026-10", &both, &Split::None, early - 10);
        apply_totals(&mut days, "2026-10", &swapped, &Split::None, early);
        assert_eq!((days["2026-10-20"].deleted_indices, days["2026-10-20"].indices), (1, 2));
    }

    /// A record of before 0.3.105 has no index names: compared source by source, so one deleted in
    /// one source and one new in another still do not cancel out.
    #[test]
    fn a_record_without_names_is_compared_source_by_source() {
        let l = read_cat(&json!([
            { "index": "logstash-linux-2026.10.20", "status": "open", "pri.store.size": "100", "store.size": "200" },
            { "index": "logstash-win-2026.10.20", "status": "open", "pri.store.size": "100", "store.size": "200" }]), &legacy());
        let mut day = Day { day: "2026-10-20".into(), live: true, is_final: true, read_whole: true, indices: 2, totals_at: 1, docs: Some(5), ..Day::default() };
        for s in ["linux", "mac"] {
            day.sources.insert(s.into(), SourceTotals { indices: 1, ..SourceTotals::default() });
        }
        assert_eq!(Diff::of(&day, l.days.get(&d("2026-10-20"))), Diff { gone: 1, missing: 1, appeared: 1 });
        // Sources that do not add up to the day: by count, never less.
        day.sources.clear();
        assert_eq!(Diff::of(&day, l.days.get(&d("2026-10-20"))), Diff::default());
    }

    /// A final day an index appeared on is not read again while an index split by time is red, or
    /// the split is not counted: that read could never be kept.
    #[test]
    fn a_final_day_is_not_read_again_for_nothing() {
        let day = Day { day: "2026-10-20".into(), live: true, is_final: true, read_whole: true, indices: 1, appeared_after_final: 1, ..Day::default() };
        let g = DayGroup { indices: 2, open: 2, ..DayGroup::default() };
        assert!(needs_search(&day, Some(&g), false));
        assert!(!needs_search(&day, Some(&DayGroup { split_red: 1, ..g.clone() }), false));
        assert!(!needs_search(&day, Some(&DayGroup { split_missing: Some("x".into()), ..g.clone() }), false));
    }

    /// A run cut short never leaves a day final: an answer the cluster cut at its time-out, or
    /// with failed shards, is kept and asked again.
    #[test]
    fn a_read_cut_short_is_never_final() {
        let g = DayGroup { indices: 1, open: 1, ..DayGroup::default() };
        for res in [json!({ "timed_out": true, "_shards": { "total": 1, "successful": 1, "failed": 0 }, "hits": { "total": { "value": 3 } } }),
                    json!({ "_shards": { "total": 2, "successful": 1, "failed": 1 }, "hits": { "total": { "value": 3 } } })] {
            let mut day = Day { day: "2026-10-20".into(), live: true, indices: 1, ..Day::default() };
            assert!(apply_search(&mut day, &res, &[], &g, d("2026-10-29"), late("2026-10-20")).is_some());
            assert!(!day.is_final && needs_search(&day, Some(&g), false), "{res}");
        }
    }
}

/// The index pattern and the day rule (docs/VOLUME.md "What counts", 0.3.53).
#[cfg(test)]
mod pattern_tests {
    use super::*;
    use crate::volume::settings::VolumeSettings;

    fn d(s: &str) -> NaiveDate {
        parse_day(s).unwrap()
    }

    fn pattern(p: &str, day_from: DayFrom) -> Indices {
        Indices { naming: Naming::Pattern(IndexPattern::new(p).unwrap()), day_from, time_field: "@timestamp".into() }
    }

    #[test]
    fn a_name_carries_a_day_only_when_it_is_a_real_whole_date() {
        assert_eq!(name_date("logstash-linux-2026.10.20").map(|x| x.0), Some(d("2026-10-20")));
        assert_eq!(name_date(".ds-logs-app-2026.10.20-000001").map(|x| x.0), Some(d("2026-10-20")));
        assert_eq!(name_date("2026.01.02-app").map(|x| x.1), Some(0..10));
        assert_eq!(name_date("logstash-linux-2026.10"), None, "a month is not a day");
        assert_eq!(name_date("app-2026.09.31"), None, "no 31st of September");
        assert_eq!(name_date("x-12026.10.20"), None, "part of a longer run of digits");
        assert_eq!(name_date("x-2026.10.201"), None);
        assert_eq!(name_date("app-2026.13.01-2026.10.05").map(|x| x.0), Some(d("2026-10-05")), "the first real date");
        assert_eq!(name_date("logs-app"), None);
    }

    #[test]
    fn one_or_more_patterns_no_date_part_needed() {
        let one = IndexPattern::new("logstash-*").unwrap();
        assert_eq!(one.expr(), "logstash-*");
        let many = IndexPattern::new(" logstash-* , app-*,-app-test-* ").unwrap();
        assert_eq!(many.expr(), "logstash-*,app-*,-app-test-*", "trimmed, exclusions kept");
        assert!(IndexPattern::new("logstash-*-YYYY.MM.DD").is_some(), "a date part is allowed (it is only text)");
        assert!(IndexPattern::new("myindex").is_some(), "a plain name");
        for bad in ["", " ", "a,,b", "-a", "_all", "a b", "a/b", "remote:logs-*", "+x", "a,"] {
            assert!(IndexPattern::new(bad).is_none(), "{bad:?} should be refused");
        }
        assert!(IndexPattern::new(&vec!["a*"; 21].join(",")).is_none(), "at most 20 patterns");
    }

    #[test]
    fn sources_match_the_legacy_format_and_drop_rollover_and_ds() {
        let p = IndexPattern::new("logstash-*,logs-*,metrics").unwrap();
        let src = |n: &str| p.source(n, name_date(n).map(|x| x.1));
        assert_eq!(src("logstash-linux-2026.10.20"), "linux", "as logstash-*-YYYY.MM.DD names it");
        assert_eq!(src("logstash-win-dc-01-2026.10.20"), "win-dc-01");
        assert_eq!(src("logs-app-2026.10.20-000001"), "app");
        assert_eq!(src(".ds-logs-app-2026.10.20-000001"), "app");
        assert_eq!(src("logs-app-000003"), "app");
        assert_eq!(src("logstash-linux-2026.10"), "linux-2026.10", "no day in the name: the name less the prefix");
        assert_eq!(src("metrics"), "metrics", "a name the pattern names whole");
        assert_eq!(src("logstash-2026.10.20"), "logstash-2026.10.20", "nothing left: the name");
    }

    fn cat() -> Value {
        json!([
            { "index": "logstash-linux-2026.10.20", "status": "open", "pri.store.size": "1000", "store.size": "2000" },
            { "index": "logstash-win-2026.10.20", "status": "open", "pri.store.size": "500", "store.size": "1000" },
            { "index": "logstash-linux-2026.10", "status": "open", "pri.store.size": "7", "store.size": "14" },
            { "index": "logstash-app", "status": "close", "pri.store.size": null, "store.size": null },
        ])
    }

    #[test]
    fn dated_by_name_in_full_undated_split_by_time() {
        let l = read_cat(&cat(), &pattern("logstash-*", DayFrom::Name));
        assert_eq!(l.matched, 4);
        assert!(l.skipped.is_empty(), "a pattern skips nothing it matched");
        assert_eq!(l.dated(), 2);
        let g = &l.days[&d("2026-10-20")];
        assert_eq!((g.indices, g.pri_bytes, g.total_bytes), (2, 1500, 3000));
        assert_eq!(l.time_split.len(), 2);
        assert_eq!(l.time_split["logstash-linux-2026.10"], SplitIndex { source: "linux-2026.10".into(), open: true, red: false });
        assert!(!l.time_split["logstash-app"].open);
        assert_eq!((l.split_open(), l.split_closed()), (vec!["logstash-linux-2026.10".to_string()], 1));
    }

    #[test]
    fn day_from_time_splits_every_index_even_dated_ones() {
        let l = read_cat(&cat(), &pattern("logstash-*", DayFrom::Time));
        assert!(l.days.is_empty(), "nothing counts by its name");
        assert_eq!(l.time_split.len(), 4);
        assert_eq!(l.time_split["logstash-linux-2026.10.20"].source, "linux", "the date still leaves the source");
        // The legacy format with dayFrom time: the names that fit are split, the rest skipped.
        let f = Indices { naming: Naming::Format(IndexFormat::new("logstash-*-YYYY.MM.DD").unwrap()), day_from: DayFrom::Time, time_field: "ts".into() };
        let lf = read_cat(&cat(), &f);
        assert_eq!((lf.time_split.len(), lf.skipped_count), (2, 2));
    }

    #[test]
    fn the_settings_say_which_naming_is_in_force() {
        let def = Indices::from_settings(&VolumeSettings::default()).unwrap();
        assert!(matches!(def.naming, Naming::Pattern(_)));
        assert_eq!(def.expr(), "logstash-*");
        let mut s = VolumeSettings::default();
        s.apply(&json!({ "indexFormat": "logs-*-YYYY.MM.DD" }));
        let legacy = Indices::from_settings(&s).unwrap();
        assert_eq!(legacy.expr(), "logs-*-*", "the format's glob, as before");
        assert!(legacy.legacy_format().is_some());
        s.apply(&json!({ "dayFrom": "time" }));
        assert!(Indices::from_settings(&s).unwrap().legacy_format().is_none(), "split by time: the pattern-style requests");
    }

    #[test]
    fn the_legacy_requests_are_unchanged() {
        let f = Indices { naming: Naming::Format(IndexFormat::new("logstash-*-YYYY.MM.DD").unwrap()), day_from: DayFrom::Name, time_field: "@timestamp".into() };
        assert_eq!(cat_request("c", &f).path, "/_cat/indices/logstash-*-*?format=json&bytes=b&h=index,status,health,docs.count,pri.store.size,store.size,creation.date");
        let s = VolumeSettings::default();
        assert!(!field_caps_request("c", &f, &s, false).path.contains("@timestamp"));
        let l = read_cat(&cat(), &f);
        let body = json!({ "size": 0 });
        let r = search_request("c", &f, d("2026-10-20"), &l.group_for(d("2026-10-20"), &Split::None), &body, d("2026-10-20"));
        assert_eq!(r.path, "/logstash-*-2026.10.20/_search?ignore_unavailable=true&allow_no_indices=true", "today: never the request cache");
        assert_eq!(r.body, Some(format!(r#"{{"size":0,"timeout":"{}ms"}}"#, crate::http::search_timeout_ms(SEARCH_TIMEOUT_MS))), "no query added; the cluster-side timeout from the client's");
        assert_eq!((r.origin.as_deref(), r.class), (Some("volume-daily"), crate::gate::Class::Background));
        // A day's aggregation may take longer than the listing: under the gate's 115 s ceiling.
        assert_eq!(r.timeout_ms, Some(SEARCH_TIMEOUT_MS));
        assert_eq!(cat_request("c", &f).timeout_ms, Some(60_000));
    }

    #[test]
    fn only_a_failure_that_may_pass_is_tried_again() {
        for v in [json!({ "ok": false, "status": 0, "kind": "timeout" }), json!({ "ok": false, "status": 502 }),
                  json!({ "ok": false, "status": 503 }), json!({ "ok": false, "status": 504 })] {
            assert!(retryable(&v), "{v}");
        }
        // A busy cluster is deferred, not pressed again (docs/JOBS.md "Busy clusters").
        for v in [json!({ "ok": false, "status": 429 }), json!({ "ok": false, "kind": "overloaded" }),
                  json!({ "ok": true, "status": 200 }), json!({ "ok": false, "status": 400 }), json!({ "ok": false, "status": 404 }),
                  json!({ "ok": false, "status": 0, "kind": "refused" }), json!({ "ok": false, "kind": "blocked_stopped" }), json!({})] {
            assert!(!retryable(&v), "{v}");
        }
    }

    #[test]
    fn closed_days_are_cached_today_never_and_every_search_stops_on_the_cluster_first() {
        let today = d("2026-10-29");
        assert!(is_closed(d("2026-10-28"), today) && !is_closed(today, today) && !is_closed(d("2026-10-30"), today));
        assert_eq!(search_qs(d("2026-10-28"), today), format!("{SEARCH_QS}&request_cache=true"));
        assert_eq!(search_qs(today, today), SEARCH_QS, "today's documents still arrive");
        let p = pattern("logstash-*", DayFrom::Name);
        let l = read_cat(&cat(), &p);
        let body = search_body(&[], 25);
        for (day, cached) in [(d("2026-10-20"), true), (today, false)] {
            let r = search_request("c", &p, day, &l.group_for(day, &Split::None), &body, today);
            assert_eq!(r.path.contains("request_cache=true"), cached, "{day}: {}", r.path);
            let b: Value = serde_json::from_str(r.body.as_deref().unwrap()).unwrap();
            // Cacheable at all only as a size-0 search; exact counts, never cut short.
            assert_eq!((b["size"].clone(), b["track_total_hits"].clone(), b.get("terminate_after")), (json!(0), json!(true), None));
            assert_eq!(b["timeout"], json!(format!("{}ms", crate::http::search_timeout_ms(SEARCH_TIMEOUT_MS))), "under the client's limit");
        }
        let h = histogram_request("c", &p, &l.split_open(), d("2026-10-01"), today, today);
        let hb: Value = serde_json::from_str(h.body.as_deref().unwrap()).unwrap();
        assert_eq!((hb["size"].clone(), hb["timeout"].is_string()), (json!(0), true));
        // A search the cluster cut at its timeout is a partial answer: kept, not final, asked again.
        let timed = json!({ "timed_out": true, "_shards": { "total": 2, "failed": 0 }, "hits": { "total": { "value": 3 } } });
        assert!(partial_answer(&timed).unwrap().contains("timed out"));
    }

    #[test]
    fn a_pattern_day_search_names_its_indices_and_the_utc_day() {
        let p = pattern("logstash-*", DayFrom::Name);
        let l = read_cat(&cat(), &p);
        let split = Split::Known { days: [d("2026-10-20")].into_iter().collect(), complete: false };
        let g = l.group_for(d("2026-10-20"), &split);
        assert_eq!(g.time_split.keys().collect::<Vec<_>>(), vec!["logstash-linux-2026.10"], "open ones only");
        let r = search_request("c", &p, d("2026-10-20"), &g, &json!({ "size": 0 }), d("2026-10-29"));
        assert_eq!(r.path, "/logstash-*/_search?ignore_unavailable=true&allow_no_indices=true&request_cache=true", "a closed day: cached");
        let b: Value = serde_json::from_str(r.body.as_deref().unwrap()).unwrap();
        let should = &b["query"]["bool"]["should"];
        assert_eq!(should[0], json!({ "terms": { "_index": ["logstash-linux-2026.10.20", "logstash-win-2026.10.20"] } }));
        assert_eq!(should[1]["bool"]["filter"][0], json!({ "terms": { "_index": ["logstash-linux-2026.10"] } }));
        assert_eq!(should[1]["bool"]["filter"][1], json!({ "range": { "@timestamp": {
            "gte": "2026-10-20", "lt": "2026-10-21", "format": "yyyy-MM-dd", "time_zone": "UTC" } } }));
        assert_eq!(b["query"]["bool"]["minimum_should_match"], 1);
        // Only dated, only split.
        assert_eq!(day_query(&["a"], &[], "t", d("2026-10-20")), json!({ "terms": { "_index": ["a"] } }));
        assert_eq!(day_query(&[], &["b"], "t", d("2026-10-20"))["bool"]["filter"][0], json!({ "terms": { "_index": ["b"] } }));
        // The histogram: the same UTC days, one request over every open time-split index.
        let h = histogram_request("c", &p, &l.split_open(), d("2026-10-01"), d("2026-10-29"), d("2026-10-29"));
        assert!(!h.path.contains("request_cache"), "a range up to today is not closed");
        assert!(histogram_request("c", &p, &l.split_open(), d("2026-09-01"), d("2026-09-30"), d("2026-10-29")).path.ends_with("&request_cache=true"));
        let hb: Value = serde_json::from_str(h.body.as_deref().unwrap()).unwrap();
        assert_eq!(hb["aggs"]["days"]["date_histogram"], json!({ "field": "@timestamp", "calendar_interval": "1d",
            "time_zone": "UTC", "min_doc_count": 1, "format": "yyyy-MM-dd" }));
        assert_eq!(hb["query"]["bool"]["filter"][1]["range"]["@timestamp"]["lt"], "2026-10-30");
        assert_eq!(h.class, crate::gate::Class::Background);
    }

    #[test]
    fn histogram_answers_and_time_fields() {
        let res = json!({ "aggregations": { "days": { "buckets": [
            { "key_as_string": "2026-10-19", "key": 1, "doc_count": 5 },
            { "key_as_string": "2026-10-20", "key": 2, "doc_count": 0 },
            { "key_as_string": "2026-10-21", "key": 3, "doc_count": 9 } ] } } });
        assert_eq!(read_histogram(&res), [d("2026-10-19"), d("2026-10-21")].into_iter().collect());
        let fc = json!({ "fields": {
            "@timestamp": { "date": { "type": "date", "aggregatable": true } },
            "ts": { "keyword": { "type": "keyword", "aggregatable": true } } } });
        assert_eq!(resolve_time_field(&fc, "@timestamp"), Ok("date".into()));
        assert!(resolve_time_field(&fc, "ts").unwrap_err().contains("not a date"));
        assert!(resolve_time_field(&fc, "nope").unwrap_err().contains("not in the mapping"));
        assert!(cat_rows(&json!({ "ok": false, "status": 404, "json": { "error": { "type": "index_not_found_exception" } } })).is_some(),
                "an index the pattern names outright and that is not there: an empty listing");
        assert!(cat_rows(&json!({ "ok": false, "status": 500, "json": {} })).is_none());
    }

    fn rows_with_event() -> Vec<RowResolution> {
        let mut rows = resolve_rows(&json!({ "fields": {} }), &VolumeSettings::default());
        rows.iter_mut().find(|r| r.key == "eventSize").unwrap().resolved = Some("event_logsize".into());
        rows
    }

    /// A day with dated indices and a time-split one: documents and event bytes count for
    /// both, the dated size is kept, the day's size is not measured (never 0, never shared out).
    #[test]
    fn a_time_split_day_measures_documents_but_not_size() {
        let p = pattern("logstash-*", DayFrom::Name);
        let l = read_cat(&cat(), &p);
        let split = Split::Known { days: [d("2026-10-20"), d("2026-10-21")].into_iter().collect(), complete: true };
        let mut days = BTreeMap::new();
        apply_totals(&mut days, "2026-10", &l, &split, 1);
        let only = &days["2026-10-21"];
        assert!(only.live);
        assert_eq!((only.indices, only.pri_bytes, only.total_bytes), (0, None, None), "no dated index: size not measured");
        assert!(needs_search(only, l.days.get(&d("2026-10-21")), split.has(d("2026-10-21"))));

        let res = json!({ "_shards": { "total": 2, "failed": 0 }, "hits": { "total": { "value": 130 } }, "aggregations": {
            "ev": { "value": 13000.0 },
            "by_index": { "sum_other_doc_count": 0, "buckets": [
                { "key": "logstash-linux-2026.10.20", "doc_count": 80, "ev": { "value": 8000.0 } },
                { "key": "logstash-win-2026.10.20", "doc_count": 20, "ev": { "value": 2000.0 } },
                { "key": "logstash-linux-2026.10", "doc_count": 30, "ev": { "value": 3000.0 } } ] } } });
        let g = l.group_for(d("2026-10-20"), &split);
        let day = days.get_mut("2026-10-20").unwrap();
        apply_search(day, &res, &rows_with_event(), &g, d("2026-10-29"), 5);
        assert_eq!((day.docs, day.event_bytes), (Some(130), Some(13000)));
        assert_eq!((day.indices, day.unmeasured_size_indices), (3, 1));
        assert_eq!(day.pri_bytes, Some(1500), "the dated part is kept in the record");
        assert_eq!(day.sizes(), (None, None), "but it is not the day's size");
        // The listing has a closed index split by time (logstash-app): it may hold documents of
        // the day, so the day is not final, and says which and what to do.
        assert!(!day.is_final && day.error.as_deref().is_some_and(|e| e.contains("logstash-app") && e.contains("open it")), "{:?}", day.error);
        let src = &day.sources["linux-2026.10"];
        assert_eq!((src.docs, src.event_bytes, src.pri_bytes, src.unmeasured_size_indices), (Some(30), Some(3000), None, 1));
        assert_eq!(day.sources["linux"].sizes(), (Some(1000), Some(2000)));

        // The next run's _cat keeps the time-split counts until the day is searched again.
        apply_totals(&mut days, "2026-10", &l, &split, 9);
        let again = &days["2026-10-20"];
        assert_eq!((again.indices, again.unmeasured_size_indices, again.sources["linux-2026.10"].indices), (3, 1, 1));
        assert_eq!(again.sources["linux-2026.10"].pri_bytes, None);
    }

    /// The split not worked out: a time-split-only day is neither searched nor taken for
    /// gone, and says why; a dated day searched without it is not final.
    #[test]
    fn an_unknown_split_keeps_days_and_is_never_final() {
        let p = pattern("logstash-*", DayFrom::Name);
        let l = read_cat(&cat(), &p);
        let mut days = BTreeMap::new();
        apply_totals(&mut days, "2026-10", &l, &Split::Known { days: [d("2026-10-21")].into_iter().collect(), complete: true }, 1);
        let unknown = Split::Unknown("the time field ts is keyword, not a date".into());
        apply_totals(&mut days, "2026-10", &l, &unknown, 2);
        let kept = &days["2026-10-21"];
        assert!(kept.live, "an uncertain split takes no day for gone");
        assert!(!needs_search(kept, None, unknown.has(d("2026-10-21"))));
        assert!(not_searched_why(kept, None, &unknown, d("2026-10-29")).unwrap().contains("not a date"));
        let g = l.group_for(d("2026-10-20"), &unknown);
        assert!(g.time_split.is_empty());
        let day = days.get_mut("2026-10-20").unwrap();
        apply_search(day, &json!({ "hits": { "total": { "value": 100 } }, "aggregations": {} }), &rows_with_event(), &g, d("2026-10-29"), 3);
        assert!(!day.is_final);
        assert!(day.error.as_deref().unwrap().contains("split by time were not counted"), "{:?}", day.error);

        // A complete split that no longer has the day, and no dated index: gone, for good.
        apply_totals(&mut days, "2026-10", &l, &Split::Known { days: Default::default(), complete: true }, 4);
        assert!(!days["2026-10-21"].live);
        // A closed time-split index: a missing day may still be there.
        let mut d2 = BTreeMap::new();
        apply_totals(&mut d2, "2026-10", &l, &Split::Known { days: [d("2026-10-22")].into_iter().collect(), complete: true }, 1);
        apply_totals(&mut d2, "2026-10", &l, &Split::Known { days: Default::default(), complete: false }, 2);
        assert!(d2["2026-10-22"].live);
    }

    /// Records written before 0.3.53 read as they were: sizes as numbers, no time split.
    #[test]
    fn an_old_record_still_reads() {
        let old = json!({ "day": "2026-10-20", "final": true, "live": true, "aggregatedAt": 1, "totalsAt": 1,
                          "indices": 2, "priBytes": 1500, "totalBytes": 3000, "docs": 100, "eventBytes": null, "subBytes": null,
                          "sources": { "linux": { "indices": 1, "priBytes": 1000, "totalBytes": 2000, "docs": 80, "eventBytes": null, "subBytes": null } },
                          "fields": {}, "error": null });
        let day: Day = serde_json::from_value(old).unwrap();
        assert_eq!((day.pri_bytes, day.unmeasured_size_indices, day.sizes()), (Some(1500), 0, (Some(1500), Some(3000))));
        assert_eq!(day.sources["linux"].sizes(), (Some(1000), Some(2000)));
        let back = serde_json::to_value(&day).unwrap();
        assert_eq!((back["priBytes"].clone(), back["unmeasuredSizeIndices"].clone()), (json!(1500), json!(0)));
    }

    /// Time-split indices are read for their health too: a red one may lack documents of any day
    /// it holds, so a day whose search covers it is not final — the day's fault, not the run's.
    #[test]
    fn a_red_index_split_by_time_keeps_the_day_from_being_final() {
        let ind = pattern("logstash-*", DayFrom::Name);
        let cat = |health: &str| json!([
            { "index": "logstash-linux-2026.10.20", "status": "open", "health": "green", "pri.store.size": "1000", "store.size": "2000" },
            { "index": "logstash-app", "status": "open", "health": health, "pri.store.size": "300", "store.size": "300" }]);
        let split = Split::Known { days: [d("2026-10-20")].into_iter().collect(), complete: true };
        for (health, fin) in [("red", false), ("green", true)] {
            let l = read_cat(&cat(health), &ind);
            let g = l.group_for(d("2026-10-20"), &split);
            let mut day = Day { day: "2026-10-20".into(), live: true, ..Day::default() };
            assert_eq!(apply_search(&mut day, &json!({ "_shards": { "total": 2, "successful": 2, "failed": 0 }, "hits": { "total": { "value": 9 } } }), &[], &g, d("2026-10-29"), super::super::schedule::final_from(d("2026-10-20")) + 1), None, "{health}: not a failed run");
            assert_eq!(day.is_final, fin, "{health}: {day:?}");
            if !fin {
                assert!(day.error.as_deref().unwrap().starts_with("1 of the indices split by time red"), "{:?}", day.error);
            }
        }
    }
}
