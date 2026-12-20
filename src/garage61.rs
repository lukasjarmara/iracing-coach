//! Garage 61 public API client (`https://garage61.net/api/v1`) with an on-disk CSV cache.
//!
//! The live combo is identified by iRacing's exact numeric IDs (`CarID`, `TrackID`), which
//! are resolved against the `platform` / `platform_id` fields of Garage 61's `/cars` and
//! `/tracks` catalogs. Display names are never used for matching, so a different layout
//! of the same track can't be picked by accident.
//!
//! Visibility: `/laps` only returns laps the token's account is allowed to see (your own
//! laps, laps shared with your teams, and whatever else Garage 61 exposes to that account).
//! Only laps whose telemetry can be downloaded are used.

use crate::telemetry::{parse_g61_csv, validate_reference_coverage};
use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const API_BASE: &str = "https://garage61.net/api/v1";
/// Garage 61 `platform` value for iRacing catalog entries.
pub const PLATFORM_IRACING: &str = "iracing";
/// Cached CSVs smaller than this are treated as broken downloads.
const MIN_CACHE_BYTES: u64 = 1000;
/// Hard cap on a single CSV download.
pub const MAX_CSV_BYTES: u64 = 64 * 1024 * 1024;
/// Download at most this many candidate laps per lookup.
const MAX_DOWNLOAD_ATTEMPTS: usize = 3;
/// Maximum page size documented for `GET /laps`.
const MAX_LAP_QUERY_RESULTS: usize = 1000;
/// Pick up new laps, or those of another account, without querying every session.
const CACHE_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
/// Default wait after HTTP 429 without a usable `Retry-After`.
const DEFAULT_RETRY_AFTER: Duration = Duration::from_secs(60);

/// Garage 61 asked us to slow down (HTTP 429). Carries the requested wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateLimited(pub Duration);

impl std::fmt::Display for RateLimited {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Garage 61 rate limit (HTTP 429), retry after {}s",
            self.0.as_secs()
        )
    }
}

impl std::error::Error for RateLimited {}

pub fn parse_retry_after(header: Option<&str>) -> Duration {
    retry_after_at(header, SystemTime::now())
}

fn retry_after_at(header: Option<&str>, now: SystemTime) -> Duration {
    header
        .map(str::trim)
        .and_then(|value| {
            if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
                return Some(Duration::from_secs(value.parse().unwrap_or(u64::MAX)));
            }
            let date = httpdate::parse_http_date(value).ok()?;
            Some(date.duration_since(now).unwrap_or_default())
        })
        .unwrap_or(DEFAULT_RETRY_AFTER)
        .max(Duration::from_secs(1))
}

/// Path used by older versions, kept as an offline fallback.
pub fn cache_path(cache_dir: &Path, car_id: i32, track_id: i32) -> PathBuf {
    cache_dir.join(format!("iracing_car_{car_id}__track_{track_id}.csv"))
}

fn selection_cache_path(
    cache_dir: &Path,
    car_id: i32,
    track_id: i32,
    rank: usize,
    age: Option<i64>,
) -> PathBuf {
    let age = age.map_or_else(|| "all".to_owned(), |days| days.to_string());
    cache_dir.join(format!(
        "iracing_car_{car_id}__track_{track_id}__rank_{rank}__age_{age}.csv"
    ))
}

fn cache_is_recent(path: &Path) -> bool {
    std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age < CACHE_MAX_AGE)
}

fn items(v: &Value) -> Vec<&Value> {
    match v
        .get("items")
        .and_then(Value::as_array)
        .or_else(|| v.as_array())
    {
        Some(a) => a.iter().collect(),
        None => Vec::new(),
    }
}

fn id_string(v: &Value) -> Option<String> {
    match v.get("id")? {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// First present field among `keys` (snake_case and camelCase spellings).
fn field<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().find_map(|k| v.get(*k).filter(|x| !x.is_null()))
}

fn as_i64(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// Resolve an iRacing numeric ID (`CarID` / `TrackID`) to the Garage 61 catalog id via the
/// `platform` + `platform_id` fields. Errors when nothing or more than one distinct record
/// matches: never guess a car or a track layout.
pub fn match_platform_id(catalog: &Value, iracing_id: i32, what: &str) -> Result<String> {
    let mut ids: Vec<String> = items(catalog)
        .into_iter()
        .filter(|it| {
            field(it, &["platform"])
                .and_then(Value::as_str)
                .is_some_and(|p| p.eq_ignore_ascii_case(PLATFORM_IRACING))
        })
        .filter(|it| {
            field(it, &["platform_id", "platformId"]).and_then(as_i64)
                == Some(i64::from(iracing_id))
        })
        .filter_map(id_string)
        .collect();
    ids.sort();
    ids.dedup();
    match ids.len() {
        0 => bail!("Garage 61 has no iRacing {what} with platform_id {iracing_id}"),
        1 => Ok(ids.remove(0)),
        n => bail!(
            "Garage 61 has {n} iRacing {what}s with platform_id {iracing_id} ({}): refusing to guess",
            ids.join(", ")
        ),
    }
}

fn flag(v: &Value, keys: &[&str]) -> Option<bool> {
    field(v, keys).and_then(Value::as_bool)
}

/// Lap entries usable as a reference: clean and with downloadable telemetry. Entries that
/// explicitly say otherwise are dropped; missing flags are tolerated (a failed download
/// then simply moves on to the next candidate).
pub fn usable_laps(laps: &Value) -> Vec<&Value> {
    let mut ranked: Vec<_> = items(laps)
        .into_iter()
        .filter(|l| id_string(l).is_some())
        .filter(|l| flag(l, &["unclean"]) != Some(true) && flag(l, &["clean"]) != Some(false))
        .filter(|l| {
            flag(
                l,
                &[
                    "canViewTelemetry",
                    "can_view_telemetry",
                    "hasTelemetry",
                    "has_telemetry",
                ],
            ) != Some(false)
        })
        .collect();
    let lap_time = |lap: &Value| {
        lap.get("lapTime")
            .and_then(Value::as_f64)
            .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
            .unwrap_or(f64::INFINITY)
    };
    ranked.sort_by(|left, right| lap_time(left).total_cmp(&lap_time(right)));
    ranked
}

/// Build a widening sequence of Garage 61 `age` query values so a rare combo or day-1 season
/// gracefully falls back instead of failing completely.
pub fn age_fallback_sequence(max_age: Option<i64>) -> Vec<Option<i64>> {
    match max_age {
        None | Some(0) => vec![None],
        Some(-1) => vec![Some(-1), Some(-2), None],
        Some(a) => vec![Some(a), None],
    }
}

/// Candidate order for a 1-based `rank`: the rank-th lap first, then slower laps, then
/// faster ones (as a last resort).
pub fn candidate_order(len: usize, rank: usize) -> Vec<usize> {
    if len == 0 {
        return Vec::new();
    }
    let start = rank.max(1).min(len) - 1;
    (start..len).chain((0..start).rev()).collect()
}

/// False for a token that can't go into a header: ureq's error would quote it in full.
pub fn token_is_sendable(token: &str) -> bool {
    token.bytes().all(|b| b.is_ascii_graphic())
}

/// Read at most `cap` bytes; error (instead of silently truncating) when there is more.
pub fn read_capped<R: Read>(reader: R, cap: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .take(cap.saturating_add(1))
        .read_to_end(&mut bytes)
        .context("reading lap CSV")?;
    if bytes.len() as u64 > cap {
        bail!("lap CSV exceeds the {} MiB limit", cap / (1024 * 1024));
    }
    Ok(bytes)
}

/// Parse and validate CSV bytes as a full reference lap.
pub fn validate_csv(bytes: &[u8], hz: f64) -> Result<()> {
    if (bytes.len() as u64) < MIN_CACHE_BYTES {
        bail!("suspiciously small CSV ({} bytes)", bytes.len());
    }
    let samples = parse_g61_csv(bytes, hz)?;
    validate_reference_coverage(&samples)
}

/// Unique sibling temp path (PID + timestamp + process-wide counter).
fn temp_path(dest: &Path) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let name = dest
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "lap.csv".into());
    dest.with_file_name(format!("{name}.{}.{nanos}.{n}.part", std::process::id()))
}

/// Atomically publish already-validated bytes at `dest`.
pub fn write_atomic(dest: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(dir) = dest.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let tmp = temp_path(dest);
    std::fs::write(&tmp, bytes).with_context(|| format!("writing {}", tmp.display()))?;
    if let Err(e) = std::fs::rename(&tmp, dest) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("renaming to {}", dest.display()));
    }
    Ok(())
}

#[derive(Clone)]
pub struct Garage61Client {
    token: String,
    cache_dir: PathBuf,
    agent: ureq::Agent,
    api_base: String,
    // Shared across lookups, including when a session changes car or track.
    rate_limit: Arc<Mutex<Option<(Instant, Duration)>>>,
}

impl Garage61Client {
    pub fn new(token: &str, cache_dir: impl Into<PathBuf>) -> Self {
        Garage61Client {
            token: token.trim().to_string(),
            cache_dir: cache_dir.into(),
            api_base: API_BASE.to_owned(),
            rate_limit: Arc::default(),
            agent: ureq::AgentBuilder::new()
                .timeout_connect(Duration::from_secs(8))
                .timeout(Duration::from_secs(30))
                .user_agent(concat!("iracing-coach/", env!("CARGO_PKG_VERSION")))
                .build(),
        }
    }

    pub fn has_token(&self) -> bool {
        !self.token.is_empty()
    }

    /// Valid legacy reference CSV for an offline combo.
    pub fn cached_reference(&self, car_id: i32, track_id: i32, hz: f64) -> Option<PathBuf> {
        let p = cache_path(&self.cache_dir, car_id, track_id);
        Self::read_cached(&p, hz).then_some(p)
    }

    fn read_cached(path: &Path, hz: f64) -> bool {
        let Ok(file) = std::fs::File::open(path) else {
            return false;
        };
        let bytes = read_capped(file, MAX_CSV_BYTES);
        match bytes.and_then(|bytes| validate_csv(&bytes, hz)) {
            Ok(()) => true,
            Err(e) => {
                eprintln!("[G61] discarding invalid cached {}: {e:#}", path.display());
                let _ = std::fs::remove_file(path);
                false
            }
        }
    }

    fn get(&self, path: &str, query: &[(&str, &str)]) -> Result<ureq::Response> {
        let remaining = self.with_rate_limit(|window| remaining_wait(*window, Instant::now()));
        if !remaining.is_zero() {
            return Err(anyhow!(RateLimited(remaining)));
        }
        if !token_is_sendable(&self.token) {
            return Err(anyhow!(
                "the Garage 61 token has a character that can't be in a token"
            ));
        }
        let url = format!("{}{path}", self.api_base);
        let mut req = self
            .agent
            .get(&url)
            .set("Authorization", &format!("Bearer {}", self.token))
            .set("Accept", "application/json, text/csv");
        for (k, v) in query {
            req = req.query(k, v);
        }
        match req.call() {
            Ok(r) => Ok(r),
            Err(ureq::Error::Status(429, resp)) => {
                let retry_after = parse_retry_after(resp.header("Retry-After"));
                let wait = self.with_rate_limit(|window| {
                    let now = Instant::now();
                    let wait = retry_after.max(remaining_wait(*window, now));
                    *window = Some((now, wait));
                    wait
                });
                Err(anyhow!(RateLimited(wait)))
            }
            Err(e) => Err(anyhow!(e)).with_context(|| format!("GET {url}")),
        }
    }

    fn with_rate_limit<T>(
        &self,
        use_window: impl FnOnce(&mut Option<(Instant, Duration)>) -> T,
    ) -> T {
        let mut window = self.rate_limit.lock().unwrap_or_else(|e| e.into_inner());
        use_window(&mut window)
    }

    fn get_json(&self, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        self.get(path, query)?
            .into_json::<Value>()
            .with_context(|| format!("decoding JSON from {path}"))
    }

    /// Return a local path to a validated reference lap CSV for the exact iRacing
    /// `(car_id, track_id)`, downloading the `target_rank`-th fastest usable lap when needed.
    /// `max_age` maps directly to Garage 61's `age` param (`-1` = current season,
    /// `-2` = last 2 seasons, positive `N` = last `N` days, `None` = all time).
    /// When `max_age` is set and returns no usable laps, widens automatically (`-1 -> -2 -> all`).
    pub fn get_reference_csv(
        &self,
        car_id: i32,
        track_id: i32,
        target_rank: usize,
        max_age: Option<i64>,
        hz: f64,
    ) -> Result<PathBuf> {
        let rank = target_rank.max(1);
        let age = max_age.filter(|age| *age != 0);
        let destination = selection_cache_path(&self.cache_dir, car_id, track_id, rank, age);
        let has_cached_lap = Self::read_cached(&destination, hz);
        if has_cached_lap && (!self.has_token() || cache_is_recent(&destination)) {
            return Ok(destination);
        }

        let combo = format!("iRacing car {car_id} @ track {track_id}");
        if !self.has_token() {
            return self
                .cached_reference(car_id, track_id, hz)
                .with_context(|| {
                    format!("no Garage 61 token configured and no cached reference for {combo}")
                });
        }

        match self.fetch_reference(&combo, (car_id, track_id), rank, age, &destination, hz) {
            Err(error) if has_cached_lap && destination.is_file() => {
                eprintln!(
                    "[G61] could not refresh reference for {combo}: {error:#}; using cached lap"
                );
                Ok(destination)
            }
            result => result.map(|()| destination),
        }
    }

    /// The page of the Garage 61 website with everyone's laps of this iRacing car and track.
    pub fn laps_page(&self, car_id: i32, track_id: i32) -> Result<String> {
        let car = match_platform_id(&self.get_json("/cars", &[])?, car_id, "car")?;
        let track = match_platform_id(&self.get_json("/tracks", &[])?, track_id, "track")?;
        Ok(format!(
            "https://garage61.net/app/laps/{track}/{car};a=-1;bw=0,;bp=,0"
        ))
    }

    fn fetch_reference(
        &self,
        combo: &str,
        ids: (i32, i32),
        rank: usize,
        max_age: Option<i64>,
        destination: &Path,
        hz: f64,
    ) -> Result<()> {
        let (car_id, track_id) = ids;
        let g61_car = match_platform_id(&self.get_json("/cars", &[])?, car_id, "car")?;
        let g61_track = match_platform_id(&self.get_json("/tracks", &[])?, track_id, "track")?;
        let limit = rank
            .saturating_add(5)
            .clamp(10, MAX_LAP_QUERY_RESULTS)
            .to_string();

        let mut downloaded_ids = Vec::with_capacity(MAX_DOWNLOAD_ATTEMPTS);
        let mut last_error = None;
        for age_opt in age_fallback_sequence(max_age) {
            let age_str = age_opt.map(|a| a.to_string());
            let mut query: Vec<(&str, &str)> = vec![
                ("cars", &g61_car),
                ("tracks", &g61_track),
                ("unclean", "false"),
                ("limit", &limit),
            ];
            if let Some(ref a) = age_str {
                query.push(("age", a));
            }
            let laps = self.get_json("/laps", &query)?;
            let list = usable_laps(&laps);
            for index in candidate_order(list.len(), rank) {
                let Some(lap_id) = id_string(list[index]) else {
                    continue;
                };
                if downloaded_ids.contains(&lap_id) {
                    continue;
                }
                eprintln!("[G61] downloading reference lap {lap_id} for {combo}");
                let result = self.download_lap(&lap_id, destination, hz);
                downloaded_ids.push(lap_id);
                match result {
                    Ok(()) => return Ok(()),
                    Err(error) if error.downcast_ref::<RateLimited>().is_some() => {
                        return Err(error)
                    }
                    Err(error) => {
                        eprintln!("[G61] reference lap unusable: {error:#}");
                        if downloaded_ids.len() == MAX_DOWNLOAD_ATTEMPTS {
                            return Err(error);
                        }
                        last_error = Some(error);
                    }
                }
            }
            if age_opt.is_some() {
                eprintln!(
                    "[G61] no usable telemetry for {combo} with age={age_opt:?}, widening search"
                );
            }
        }
        Err(last_error.unwrap_or_else(|| {
            // Nothing to see for this account, so the cached lap isn't its either.
            let _ = std::fs::remove_file(destination);
            anyhow!("no clean laps with telemetry visible to this Garage 61 token for {combo}")
        }))
    }

    fn download_lap(&self, lap_id: &str, destination: &Path, hz: f64) -> Result<()> {
        let bytes = read_capped(
            self.get(&format!("/laps/{lap_id}/csv"), &[])?.into_reader(),
            MAX_CSV_BYTES,
        )?;
        // Validate BEFORE it can land in the cache.
        validate_csv(&bytes, hz).context("Garage 61 lap CSV is not a usable full lap")?;
        write_atomic(destination, &bytes)
    }
}

fn remaining_wait(window: Option<(Instant, Duration)>, now: Instant) -> Duration {
    window.map_or(Duration::ZERO, |(started_at, wait)| {
        wait.saturating_sub(now.saturating_duration_since(started_at))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::{lap_csv, testutil::synthetic_lap};
    use serde_json::json;
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};

    fn tmp_dir(tag: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("iracing-coach-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn check_request(stream: &mut TcpStream, path: &str, query_fragments: &[&str]) {
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert!(line.starts_with(&format!("GET {path}")), "{line}");
        for fragment in query_fragments {
            assert!(line.contains(fragment), "{line}");
        }
        loop {
            line.clear();
            if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                break;
            }
        }
    }

    fn serve_response(
        mut stream: TcpStream,
        path: &str,
        query_fragments: &[&str],
        content_type: &str,
        body: &str,
    ) {
        check_request(&mut stream, path, query_fragments);
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
    }

    #[test]
    fn cache_paths_use_numeric_ids() {
        assert_eq!(
            cache_path(Path::new("cache"), 67, 476),
            Path::new("cache").join("iracing_car_67__track_476.csv")
        );
    }

    #[test]
    fn platform_id_matching_is_exact_and_rejects_ambiguity() {
        let tracks = json!({"items": [
            {"id": 1, "name": "Lime Rock Park", "platform": "iracing", "platform_id": 476},
            {"id": 2, "name": "Lime Rock Park - Chicanes", "platform": "iracing", "platform_id": 477},
            {"id": 3, "name": "Lime Rock Park", "platform": "acc", "platform_id": 476},
            {"id": "x9", "name": "Spa", "platform": "iRacing", "platformId": "163"},
            {"id": 4, "name": "Dup A", "platform": "iracing", "platform_id": 500},
            {"id": 5, "name": "Dup B", "platform": "iracing", "platform_id": 500}
        ]});
        assert_eq!(match_platform_id(&tracks, 476, "track").unwrap(), "1");
        assert_eq!(match_platform_id(&tracks, 477, "track").unwrap(), "2");
        assert_eq!(match_platform_id(&tracks, 163, "track").unwrap(), "x9");
        assert!(match_platform_id(&tracks, 1, "track").is_err(), "no match");
        let err = match_platform_id(&tracks, 500, "track").unwrap_err();
        assert!(err.to_string().contains("refusing to guess"), "{err}");
        // Bare arrays are accepted too.
        let arr = json!([{"id": 7, "platform": "iracing", "platform_id": 67}]);
        assert_eq!(match_platform_id(&arr, 67, "car").unwrap(), "7");
    }

    #[test]
    fn lap_selection_skips_unusable_laps() {
        let laps = json!({"items": [
            {"id": "a", "canViewTelemetry": false},
            {"id": "b", "unclean": true},
            {"id": "c", "clean": false},
            {"id": "d", "canViewTelemetry": true, "lapTime": 60.25},
            {"id": "e", "lapTime": 59.8},
            {"id": "f"},
            {"name": "no id"}
        ]});
        let ids: Vec<String> = usable_laps(&laps)
            .into_iter()
            .filter_map(id_string)
            .collect();
        assert_eq!(ids, vec!["e", "d", "f"]);
        assert_eq!(candidate_order(5, 3), vec![2, 3, 4, 1, 0]);
        assert_eq!(candidate_order(2, 5), vec![1, 0]);
        assert!(candidate_order(0, 1).is_empty());
    }

    #[test]
    fn capped_read_detects_oversize() {
        assert_eq!(read_capped(&b"12345"[..], 5).unwrap().len(), 5);
        assert!(read_capped(&b"123456"[..], 5).is_err());
    }

    #[test]
    fn retry_after_honors_long_delays() {
        assert_eq!(parse_retry_after(Some("120")), Duration::from_secs(120));
        assert_eq!(parse_retry_after(None), DEFAULT_RETRY_AFTER);
        let one_hour_before = UNIX_EPOCH + Duration::from_secs(1_445_412_480 - 3600);
        assert_eq!(
            retry_after_at(Some("Wed, 21 Oct 2015 07:28:00 GMT"), one_hour_before),
            Duration::from_secs(3600)
        );
        assert_eq!(
            parse_retry_after(Some("999999")),
            Duration::from_secs(999999)
        );
        assert_eq!(parse_retry_after(Some("0")), Duration::from_secs(1));
        assert_eq!(
            parse_retry_after(Some("99999999999999999999999999999999")),
            Duration::from_secs(u64::MAX)
        );
    }

    #[test]
    fn active_rate_limit_blocks_requests_for_another_combo() {
        let directory = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = Garage61Client::new("mock-token", directory.path());
        client.api_base = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            check_request(&mut stream, "/cars", &[]);
            stream
                .write_all(b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 120\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .unwrap();
        });

        let error = client.get_reference_csv(1, 2, 5, None, 60.0).unwrap_err();
        assert_eq!(
            error.downcast_ref::<RateLimited>().unwrap().0,
            Duration::from_secs(120)
        );
        server.join().unwrap();
        let error = client
            .clone()
            .get_reference_csv(3, 4, 5, None, 60.0)
            .unwrap_err();
        assert!(error.downcast_ref::<RateLimited>().is_some(), "{error:#}");
    }

    #[test]
    fn cache_hit_needs_no_token_and_bad_cache_is_discarded() {
        let dir = tmp_dir("cache");
        let c = Garage61Client::new("", &dir);
        assert!(c.get_reference_csv(1, 2, 5, Some(-1), 60.0).is_err());

        let p = cache_path(&dir, 1, 2);
        std::fs::write(&p, vec![b'x'; 2000]).unwrap();
        assert!(c.get_reference_csv(1, 2, 5, Some(-1), 60.0).is_err());
        assert!(!p.exists(), "poisoned cache entry removed");

        let lap = synthetic_lap(3000.0, &[(0.3, 0.9, 0.02)], 1.0);
        write_atomic(&p, lap_csv(&lap).as_bytes()).unwrap();
        assert_eq!(c.get_reference_csv(1, 2, 5, Some(-1), 60.0).unwrap(), p);
        let leftovers = std::fs::read_dir(&dir)
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .map(|e| e.path().extension().is_some_and(|x| x == "part"))
                    .unwrap_or(false)
            })
            .count();
        assert_eq!(leftovers, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reference_prefers_cache_for_requested_rank_and_age() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = cache_path(dir.path(), 1, 2);
        let requested = dir
            .path()
            .join("iracing_car_1__track_2__rank_2__age_30.csv");
        let lap = synthetic_lap(3000.0, &[(0.3, 0.9, 0.02)], 1.0);
        let csv = lap_csv(&lap);
        write_atomic(&legacy, csv.as_bytes()).unwrap();
        write_atomic(&requested, csv.as_bytes()).unwrap();

        let client = Garage61Client::new("", dir.path());
        assert_eq!(
            client.get_reference_csv(1, 2, 2, Some(30), 60.0).unwrap(),
            requested
        );
        assert_eq!(
            client.get_reference_csv(1, 2, 5, Some(-1), 60.0).unwrap(),
            legacy
        );
    }

    #[test]
    fn aged_reference_is_refreshed_through_the_requested_filter() {
        let dir = tempfile::tempdir().unwrap();
        let reference = dir
            .path()
            .join("iracing_car_1__track_2__rank_2__age_30.csv");
        let old_lap = lap_csv(&synthetic_lap(3000.0, &[(0.3, 0.9, 0.02)], 1.0));
        write_atomic(&reference, old_lap.as_bytes()).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&reference)
            .unwrap()
            .set_modified(SystemTime::now() - CACHE_MAX_AGE - Duration::from_secs(60))
            .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = Garage61Client::new("mock-token", dir.path());
        client.api_base = format!("http://{}", listener.local_addr().unwrap());
        let new_lap = lap_csv(&synthetic_lap(3000.0, &[(0.4, 0.8, 0.03)], 1.0));
        let response_lap = new_lap.clone();
        let server = std::thread::spawn(move || {
            let responses = [
                (
                    "/cars",
                    &[][..],
                    "application/json",
                    r#"{"items":[{"id":"car","platform":"iracing","platform_id":1}]}"#,
                ),
                (
                    "/tracks",
                    &[][..],
                    "application/json",
                    r#"{"items":[{"id":"track","platform":"iracing","platform_id":2}]}"#,
                ),
                (
                    "/laps?",
                    &["cars=car", "tracks=track", "age=30"][..],
                    "application/json",
                    r#"{"items":[{"id":"first"},{"id":"second"}]}"#,
                ),
                (
                    "/laps/second/csv",
                    &[][..],
                    "text/csv",
                    response_lap.as_str(),
                ),
            ];
            for (path, query, format, body) in responses {
                let (stream, _) = listener.accept().unwrap();
                serve_response(stream, path, query, format, body);
            }
        });

        assert_eq!(
            client.get_reference_csv(1, 2, 2, Some(30), 60.0).unwrap(),
            reference
        );
        assert_eq!(std::fs::read_to_string(&reference).unwrap(), new_lap);
        server.join().unwrap();
        assert!(cache_is_recent(&reference));
        assert_eq!(
            client.get_reference_csv(1, 2, 2, Some(30), 60.0).unwrap(),
            reference
        );
    }

    #[test]
    fn expired_lap_of_another_account_is_not_kept() {
        let dir = tempfile::tempdir().unwrap();
        let reference = selection_cache_path(dir.path(), 1, 2, 5, None);
        let lap = lap_csv(&synthetic_lap(3000.0, &[(0.3, 0.9, 0.02)], 1.0));
        write_atomic(&reference, lap.as_bytes()).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&reference)
            .unwrap()
            .set_modified(SystemTime::now() - CACHE_MAX_AGE - Duration::from_secs(60))
            .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = Garage61Client::new("other-account", dir.path());
        client.api_base = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            for (path, body) in [
                (
                    "/cars",
                    r#"{"items":[{"id":"car","platform":"iracing","platform_id":1}]}"#,
                ),
                (
                    "/tracks",
                    r#"{"items":[{"id":"track","platform":"iracing","platform_id":2}]}"#,
                ),
                ("/laps?", r#"{"items":[]}"#),
            ] {
                let (stream, _) = listener.accept().unwrap();
                serve_response(stream, path, &[], "application/json", body);
            }
        });
        assert!(client.get_reference_csv(1, 2, 5, None, 60.0).is_err());
        server.join().unwrap();
        assert!(!reference.exists());
    }

    #[test]
    fn widens_age_when_the_returned_telemetry_cannot_be_used() {
        let directory = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = Garage61Client::new("mock-token", directory.path());
        client.api_base = format!("http://{}", listener.local_addr().unwrap());
        let good_lap = lap_csv(&synthetic_lap(3000.0, &[(0.4, 0.8, 0.03)], 1.0));
        let server = std::thread::spawn(move || {
            let responses = [
                (
                    "/cars",
                    &[][..],
                    "application/json",
                    r#"{"items":[{"id":"car","platform":"iracing","platform_id":1}]}"#,
                ),
                (
                    "/tracks",
                    &[][..],
                    "application/json",
                    r#"{"items":[{"id":"track","platform":"iracing","platform_id":2}]}"#,
                ),
                (
                    "/laps?",
                    &["age=-1"][..],
                    "application/json",
                    r#"{"items":[{"id":"corrupt","lapTime":60}]}"#,
                ),
                ("/laps/corrupt/csv", &[][..], "text/csv", "not a lap"),
                (
                    "/laps?",
                    &["age=-2"][..],
                    "application/json",
                    r#"{"items":[{"id":"corrupt","lapTime":60},{"id":"good","lapTime":61}]}"#,
                ),
                ("/laps/good/csv", &[][..], "text/csv", good_lap.as_str()),
            ];
            for (path, query, format, body) in responses {
                let (stream, _) = listener.accept().unwrap();
                serve_response(stream, path, query, format, body);
            }
        });

        let reference = client.get_reference_csv(1, 2, 1, Some(-1), 60.0).unwrap();
        assert!(reference.exists());
        server.join().unwrap();
    }

    #[test]
    fn partial_lap_csv_is_rejected_before_caching() {
        let lap = synthetic_lap(3000.0, &[(0.3, 0.9, 0.02)], 1.0);
        let partial: Vec<_> = lap.iter().copied().filter(|s| s.dist < 0.6).collect();
        assert!(validate_csv(lap_csv(&partial).as_bytes(), 60.0).is_err());
        assert!(validate_csv(lap_csv(&lap).as_bytes(), 60.0).is_ok());
        assert_ne!(temp_path(Path::new("a.csv")), temp_path(Path::new("a.csv")));
    }

    #[test]
    fn age_fallback_widens_cleanly() {
        assert_eq!(
            age_fallback_sequence(Some(-1)),
            vec![Some(-1), Some(-2), None]
        );
        assert_eq!(age_fallback_sequence(Some(30)), vec![Some(30), None]);
        assert_eq!(age_fallback_sequence(None), vec![None]);
        assert_eq!(age_fallback_sequence(Some(0)), vec![None]);
    }
}
