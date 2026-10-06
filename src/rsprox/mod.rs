//! RSProx capture tools: single-capture search/read/ticks/convert over the
//! `<rsprox-home>/binary` transcripts written while playing the live game
//! through the proxy, plus cross-capture find/list over the sorted transcript
//! database's `fingerprints.json` sidecar.
//!
//! Transcript shape — one entry per packet, grouped into client-cycle
//! `[tick]` blocks:
//!
//! ```text
//! [176]
//!     [if_buttonx] com=toplevel_pre_eoc:stone11 (164:41), op=1
//!     [varp_small] id=tutorial (281), old=3, new=7
//! ```
//!
//! The rsprox tools never touch the SQLite indexes: they read transcript
//! files and the fingerprints sidecar directly, so they work without any
//! `--database` flag. Any capture-taking argument may also be a direct file
//! path — absolute or relative to the process working directory — pointing at
//! a `.bin` or `.txt` recording anywhere on disk; `.bin` paths resolve to
//! their sibling `.txt` transcript when one exists. Names that match nothing
//! under the rsprox home are looked up in the sorted transcript database via
//! the index, so a capture surfaced by `rsprox_find` can be searched and read
//! by name alone.
//!
//! The index is a filter, not an oracle: its legacy fields are capped per
//! capture, so a rare mention can be absent, while the `rsprox-index`
//! animation, graphic and sound fields (`seqs`, `spotanims`, `sounds`) keep
//! every distinct key. Packet payloads with no fingerprint field at all —
//! `runclientscript` string arguments, for one — are invisible there.
//! Always confirm a hit with `rsprox_search`.

pub mod convert;
pub mod fingerprints;
pub mod index;
pub mod transcript;

use std::{
    env,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use anyhow::Result;
use schemars::JsonSchema;
use serde::Serialize;

use self::index::{Database, Located, RsproxIndex};
use self::transcript::ParsedCache;

/// Which side of the rsprox world a listing describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum RsproxSource {
    /// The sorted transcript database: thousands of recordings, and the
    /// usual working corpus.
    Database,
    /// Captures under the rsprox home, written while playing the live game
    /// through the proxy.
    Live,
    /// Database first, then live captures.
    Both,
}

impl RsproxSource {
    /// Parses a `source` argument case-insensitively; `None` for anything
    /// else. The default (blank/missing) is [`RsproxSource::Database`].
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "database" => Some(Self::Database),
            "live" => Some(Self::Live),
            "both" => Some(Self::Both),
            _ => None,
        }
    }
}

/// Single-capture search filters. `limit`, `offset` and `context` are raw
/// caller values; [`Rsprox::search`] clamps them to the documented ranges.
#[derive(Debug, Clone, Default)]
pub struct SearchParams {
    /// Capture name, unique substring, `latest`, or a `.bin`/`.txt` path.
    pub capture: Option<String>,
    /// Comma-separated packet names, e.g. `varbit,varp_small`.
    pub packet: Option<String>,
    /// Free text matched against packet content including nested body lines.
    pub query: Option<String>,
    /// Smallest client-cycle tick to include.
    pub tick_min: Option<i64>,
    /// Largest client-cycle tick to include.
    pub tick_max: Option<i64>,
    /// Max matched packets rendered (1..=100, default 20).
    pub limit: i64,
    /// Matched packets skipped before rendering (>= 0, default 0).
    pub offset: i64,
    /// Neighbouring packets rendered as one-liners around each match (0..=10,
    /// default 2).
    pub context: i64,
}

/// Entry point for all six rsprox capabilities. Cheap to clone; parsed
/// transcripts and the detected database root are shared behind locks.
#[derive(Clone)]
pub struct Rsprox {
    home: PathBuf,
    binary_dir: PathBuf,
    jar: Located,
    index: RsproxIndex,
    parsed: Arc<Mutex<ParsedCache>>,
    /// Injectable so tests can prove the packet-level limit without writing
    /// a huge fixture.
    max_capture_bytes: u64,
}

impl Rsprox {
    /// Builds the service from explicit CLI overrides. Each `None` falls
    /// back to its environment variable, then to auto-detection:
    /// home is `RSPROX_HOME` else `~/.rsprox`; the database is `RSPROX_DB`
    /// else the newest folder under `~/Projects` holding a fingerprints
    /// sidecar; the jar is `RSPROX_JAR` else the newest
    /// `rsprox-proxy-*-all.jar` under `~/Projects`.
    pub fn new(home: Option<PathBuf>, database: Option<PathBuf>, jar: Option<PathBuf>) -> Self {
        let home = home.unwrap_or_else(default_home);
        let binary_dir = home.join("binary");
        Self {
            home,
            binary_dir,
            jar: jar.map_or(Located::Detect, |path| Located::Fixed(Some(path))),
            index: RsproxIndex::new(
                database.map_or(Located::Detect, |path| Located::Fixed(Some(path))),
            ),
            parsed: Arc::new(Mutex::new(ParsedCache::default())),
            max_capture_bytes: transcript::MAX_CAPTURE_BYTES,
        }
    }

    /// Test seam: explicit home, database/jar locations (including a fixed
    /// absent one, so auto-detection never runs in tests), and size limit.
    #[cfg(test)]
    pub(crate) fn with_parts(
        home: PathBuf,
        database: Located,
        jar: Located,
        max_capture_bytes: u64,
    ) -> Self {
        let binary_dir = home.join("binary");
        Self {
            home,
            binary_dir,
            jar,
            index: RsproxIndex::new(database),
            parsed: Arc::new(Mutex::new(ParsedCache::default())),
            max_capture_bytes,
        }
    }

    /// Drops cached transcript parses and forgets the auto-detected database
    /// root, so the next call re-discovers it. Called by the `reload` tool.
    pub fn clear(&self) {
        if let Ok(mut parsed) = self.parsed.lock() {
            parsed.clear();
        }
        self.index.clear();
    }

    /// Rolls the database up by sorted category (the default), lists the
    /// captures inside one category, or lists live captures under the rsprox
    /// home — or both. A named category always selects the database.
    ///
    /// Someone running only the proxy has no database; rather than fail, the
    /// listing names the missing database and shows the live captures, which
    /// are still right there.
    pub fn list(
        &self,
        category: Option<&str>,
        limit: Option<i64>,
        source: RsproxSource,
    ) -> Result<RsproxListOutput> {
        let wanted = category.map(str::trim).filter(|c| !c.is_empty());
        // A category only exists in the database, so naming one selects it
        // whatever the source.
        let effective = if wanted.is_some() {
            RsproxSource::Database
        } else {
            source
        };
        if effective == RsproxSource::Live {
            return Ok(RsproxListOutput {
                source,
                database: None,
                live: Some(self.live_listing()?),
                notes: Vec::new(),
            });
        }
        let (database, notes) = match self.index.database() {
            Database::Ready => {
                let (listing, notes) = self.database_listing(wanted, limit)?;
                (Some(listing), notes)
            }
            Database::Unavailable { reason } if wanted.is_some() => {
                return Ok(RsproxListOutput {
                    source,
                    database: None,
                    live: None,
                    notes: vec![
                        reason,
                        "Categories exist only in the database; use source=live to list captures under the rsprox home.".to_string(),
                    ],
                });
            }
            Database::Unavailable { reason } => {
                let mut notes = vec![reason];
                if effective == RsproxSource::Database {
                    notes.push("Showing the rsprox home instead (source=live).".to_string());
                }
                (None, notes)
            }
        };
        let live = (effective == RsproxSource::Both || database.is_none())
            .then(|| self.live_listing())
            .transpose()?;
        Ok(RsproxListOutput {
            source,
            database,
            live,
            notes,
        })
    }

    /// Configured jar location (explicit path or detection).
    pub(crate) fn jar_location(&self) -> Located {
        self.jar.clone()
    }

    /// Resolved transcript-database root, if one is configured.
    pub(crate) fn database_root(&self) -> Option<PathBuf> {
        self.index.resolve()
    }

    /// Answers "which captures mention this?" across the whole sorted
    /// transcript database. `fields` is a comma-separated fingerprint-field
    /// filter (`npcs,objs,msgs` or `seqs,spotanims,sounds`); `None`/blank searches all fields.
    pub fn find(
        &self,
        query: &str,
        fields: Option<&str>,
        match_case: bool,
        limit: usize,
    ) -> Result<RsproxFindOutput> {
        self.index
            .find(query, fields, match_case, limit.clamp(1, 100))
    }

    /// Searches one capture's packets by name, free text, and tick range.
    /// Requires at least one of `packet`/`query`/`tick_min`/`tick_max`.
    pub fn search(&self, params: SearchParams) -> Result<RsproxSearchOutput> {
        transcript::search(self, params)
    }

    /// Reads a raw line range (1-based, inclusive) verbatim. Streams a
    /// bounded window, so transcripts of any size stay readable.
    pub fn read(
        &self,
        capture: Option<&str>,
        start_line: i64,
        end_line: i64,
    ) -> Result<RsproxReadOutput> {
        transcript::read(self, capture, start_line, end_line)
    }

    /// Reads whole client-cycle tick blocks verbatim, `tick` through
    /// `end_tick` inclusive (`None` for a single tick). Streams, so
    /// transcripts of any size stay readable.
    pub fn ticks(
        &self,
        capture: Option<&str>,
        tick: i64,
        end_tick: Option<i64>,
    ) -> Result<RsproxTicksOutput> {
        transcript::ticks(self, capture, tick, end_tick)
    }

    /// Transcribes a `.bin` packet recording into its searchable `.txt`
    /// transcript via the proxy jar's `TranscribeCommand`. Skips when the
    /// `.txt` is already newer than the `.bin` unless `force` is set.
    pub fn convert(
        &self,
        capture: Option<&str>,
        force: bool,
        output_dir: Option<&str>,
    ) -> Result<RsproxConvertOutput> {
        convert::convert(self, capture, force, output_dir)
    }

    /// Live captures under the rsprox home, newest first — the `source=live`
    /// half of [`Rsprox::list`].
    fn live_listing(&self) -> Result<LiveListing> {
        transcript::live_listing(self)
    }

    /// Database half of [`Rsprox::list`], plus the human-facing notes that
    /// explain fallbacks and empty results.
    fn database_listing(
        &self,
        category: Option<&str>,
        limit: Option<i64>,
    ) -> Result<(DatabaseListing, Vec<String>)> {
        self.index.list(category, limit)
    }
}

/// One `field` -> `key` mention inside a capture, with how often it occurred.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct FieldHit {
    pub field: String,
    pub key: String,
    pub count: i64,
}

/// One capture as the index knows it, with no query attached.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CaptureInfo {
    pub name: String,
    pub category: String,
    pub ticks: i64,
    pub size_bytes: u64,
    pub size: String,
    pub version: Option<String>,
}

/// One sorted folder rolled up, without opening a single transcript.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CategoryStat {
    pub category: String,
    pub captures: usize,
    pub total_bytes: u64,
    pub size: String,
    pub min_ticks: i64,
    pub max_ticks: i64,
    /// Client revisions seen in the folder, ascending.
    pub revisions: Vec<String>,
}

/// How much of the folder the index actually describes, counting only
/// capture-named files. `unindexed_sample` is the blind spot a caller must
/// not mistake for absence.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Coverage {
    pub indexed: usize,
    pub on_disk: usize,
    pub unindexed: usize,
    pub unindexed_sample: Vec<String>,
}

/// One fingerprint-index match, with its matching keys only.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct FindMatch {
    pub name: String,
    pub category: String,
    pub file: String,
    pub ticks: i64,
    pub size_bytes: u64,
    pub size: String,
    pub version: Option<String>,
    /// Total mentions across matching keys; ranks a real session above an
    /// incidental mention.
    pub score: i64,
    /// Matching keys, grouped by field, strongest field first.
    pub hits_by_field: Vec<FieldHits>,
}

/// Matching keys within one fingerprint field, strongest first.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct FieldHits {
    pub field: String,
    pub hits: Vec<FieldHit>,
    /// Keys the page limit left out of this field.
    pub omitted: usize,
}

/// One live capture with its header and packet summary.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LiveCapture {
    pub name: String,
    pub file: String,
    pub modified: String,
    pub size_bytes: u64,
    pub size: String,
    /// Set for transcripts too large to parse; `version`, `world`, `ticks`
    /// and `top_packets` are `None`/empty then. Read those with
    /// `rsprox_read` / `rsprox_ticks` instead.
    pub too_large: bool,
    /// Why this row carries no packet summary (too-large note, or the parse
    /// failure that also fails the listing).
    pub note: Option<String>,
    pub version: Option<String>,
    pub world: Option<String>,
    /// First and last cycle tick in transcript order, if the capture has any
    /// cycle blocks.
    pub first_tick: Option<i64>,
    pub last_tick: Option<i64>,
    /// Packet name -> count, most frequent first (top 8).
    pub top_packets: Vec<PacketCount>,
    pub packets: usize,
}

/// Packet name and how often it occurs in one capture.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PacketCount {
    pub name: String,
    pub count: usize,
}

/// Live captures under the rsprox home, newest first.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LiveListing {
    pub binary_dir: String,
    pub captures: Vec<LiveCapture>,
}

/// Database rollup or category drill-down.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DatabaseListing {
    /// Database root the sidecar was read from.
    pub root: String,
    /// Null for the whole-database rollup.
    pub category: Option<String>,
    /// Categories, most captures first; empty when `category` named one.
    pub categories: Vec<CategoryStat>,
    /// Captures inside `category`, longest session first; empty for the
    /// rollup.
    pub captures: Vec<CaptureInfo>,
    pub total_captures: usize,
    pub total_bytes: u64,
    pub size: String,
    /// Rows the limit left out.
    pub omitted: usize,
    pub coverage: Coverage,
}

/// `rsprox_list` output: database and/or live halves plus guidance notes.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RsproxListOutput {
    /// The source actually listed (a named category forces `database`).
    pub source: RsproxSource,
    pub database: Option<DatabaseListing>,
    pub live: Option<LiveListing>,
    /// Guidance: fallbacks taken, empty-category hints, paging hints.
    pub notes: Vec<String>,
}

/// `rsprox_find` output: ranked matches plus coverage and caveats.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RsproxFindOutput {
    pub query: String,
    /// Fingerprint fields searched, or `None` for all.
    pub fields: Option<Vec<String>>,
    pub match_case: bool,
    /// Total matches; `matches` may be shorter when a limit applied.
    pub matched: usize,
    pub matches: Vec<FindMatch>,
    pub truncated: bool,
    pub coverage: Coverage,
    /// Every field name seen in the index, so a noisy query can be narrowed.
    pub available_fields: Vec<String>,
    /// Empty-result pointers, truncation and coverage notes, and the
    /// index-is-lossy warning.
    pub notes: Vec<String>,
}

/// `rsprox_search` output: rendered packet blocks with line numbers.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RsproxSearchOutput {
    pub capture: String,
    /// Filters as given, e.g. `packet=varbit ticks=10..20`, or `none`.
    pub filters: String,
    pub total_matches: usize,
    /// Matched packets rendered on this page.
    pub shown_matches: usize,
    pub offset: usize,
    pub truncated: bool,
    /// Rendered entries (matches in full plus surrounding context as
    /// one-liners), in transcript order. Line references are `L<n>`.
    pub blocks: Vec<String>,
    /// Paging hint, or how to pull verbatim context for the `L<n>` lines.
    pub hint: String,
}

/// `rsprox_read` output: verbatim transcript lines.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RsproxReadOutput {
    pub capture: String,
    pub file: String,
    pub start_line: usize,
    /// Clamped to the transcript's line count.
    pub end_line: usize,
    /// `L<n> <text>` lines.
    pub lines: Vec<String>,
}

/// `rsprox_ticks` output: whole cycle blocks verbatim.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RsproxTicksOutput {
    pub capture: String,
    pub file: String,
    pub tick: i64,
    pub end_tick: i64,
    pub first_line: usize,
    pub last_line: usize,
    /// Requested ticks with no packets.
    pub missing_ticks: Vec<i64>,
    pub truncated: bool,
    /// `L<n> <text>` lines: the `[tick]` headers plus every packet in the
    /// block(s).
    pub lines: Vec<String>,
    /// Empty-tick notes and the truncation hint.
    pub notes: Vec<String>,
}

/// `rsprox_convert` output.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RsproxConvertOutput {
    pub capture: String,
    pub bin: String,
    pub transcript: String,
    /// True when the transcript was already newer than the `.bin`.
    pub skipped: bool,
    pub size_bytes: u64,
    pub size: String,
    pub version: Option<String>,
    pub world: Option<String>,
    pub packets: usize,
    pub lines: usize,
    /// Skip reason, or how to search the new transcript.
    pub note: String,
}

/// Default rsprox home when `RSPROX_HOME` is unset: `~/.rsprox`.
pub(crate) fn default_home() -> PathBuf {
    if let Some(home) = env_path("RSPROX_HOME") {
        return home;
    }
    home_dir().join(".rsprox")
}

/// Non-blank environment path variable.
pub(crate) fn env_path(name: &str) -> Option<PathBuf> {
    env::var_os(name).and_then(|value| {
        if value.is_empty() || value.to_string_lossy().trim().is_empty() {
            None
        } else {
            Some(PathBuf::from(value))
        }
    })
}

/// User home directory: `%USERPROFILE%` on Windows, `$HOME` elsewhere.
/// Falls back to the current directory when neither is set (which JVMs
/// guarantee but native processes cannot).
pub(crate) fn home_dir() -> PathBuf {
    #[cfg(windows)]
    let candidate = env::var_os("USERPROFILE");
    #[cfg(not(windows))]
    let candidate = env::var_os("HOME");
    candidate
        .map(PathBuf::from)
        .unwrap_or_else(|| env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

/// Renders a byte count the way the list/find outputs do: GB, else MB, else
/// KB (integer division).
pub(crate) fn describe_size(bytes: u64) -> String {
    const MB: u64 = 1024 * 1024;
    const GB: u64 = 1024 * MB;
    if bytes >= GB {
        format!("{} GB", bytes / GB)
    } else if bytes >= MB {
        format!("{} MB", bytes / MB)
    } else {
        format!("{} KB", bytes / 1024)
    }
}

/// Formats an mtime like the Kotlin listing does: `yyyy-MM-dd HH:mm` in the
/// local zone.
pub(crate) fn format_timestamp(millis: i64) -> String {
    chrono::DateTime::from_timestamp_millis(millis)
        .map(|instant| {
            instant
                .with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|| millis.to_string())
}

/// Lowercase ASCII fast path with a Unicode fallback, matching Kotlin's
/// case-insensitive matching closely enough for fingerprint keys.
pub(crate) fn contains_folded(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    if haystack.is_ascii() && needle.is_ascii() {
        let hay = haystack.as_bytes();
        let ndl = needle.as_bytes();
        return hay.len() >= ndl.len()
            && hay.windows(ndl.len()).any(|w| w.eq_ignore_ascii_case(ndl));
    }
    haystack.to_lowercase().contains(&needle.to_lowercase())
}

/// Case-insensitive equality mirroring Kotlin's `equals(..., ignoreCase =
/// true)`: ASCII fast path, Unicode fallback.
pub(crate) fn eq_folded(left: &str, right: &str) -> bool {
    if left.len() == right.len() && left.is_ascii() && right.is_ascii() {
        left.eq_ignore_ascii_case(right)
    } else {
        left.to_lowercase() == right.to_lowercase()
    }
}

/// Case-insensitive path equality. `Path` comparison is case-sensitive even
/// on Windows, where the filesystem is not; the recorded `dir` values and
/// the database root may differ only in case.
pub(crate) fn same_path(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    #[cfg(windows)]
    {
        eq_folded(
            &left.as_os_str().to_string_lossy(),
            &right.as_os_str().to_string_lossy(),
        )
    }
    #[cfg(not(windows))]
    {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_parses_case_insensitively() {
        assert_eq!(
            RsproxSource::parse("database"),
            Some(RsproxSource::Database)
        );
        assert_eq!(RsproxSource::parse("LIVE"), Some(RsproxSource::Live));
        assert_eq!(RsproxSource::parse(" Both "), Some(RsproxSource::Both));
        assert_eq!(RsproxSource::parse("db"), None);
    }

    #[test]
    fn describe_size_units_match_kotlin() {
        assert_eq!(describe_size(0), "0 KB");
        assert_eq!(describe_size(2048), "2 KB");
        assert_eq!(describe_size(4 * 1024 * 1024), "4 MB");
        assert_eq!(describe_size(17 * 1024 * 1024 * 1024), "17 GB");
    }

    #[test]
    fn contains_folded_handles_unicode() {
        assert!(contains_folded("Bryophyta", "bryophyta"));
        assert!(contains_folded("TOTAL_BRYOPHYTA_KILLS", "bryophyta"));
        assert!(!contains_folded("vorkath", "bryophyta"));
    }
}
