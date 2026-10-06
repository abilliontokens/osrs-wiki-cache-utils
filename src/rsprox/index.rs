//! Cross-capture lookup over the *database* of RSProx transcripts — the
//! thousands of `.txt` recordings sorted into category folders (`bosses/`,
//! `skills/`, `quests/`, …), which are far too large to grep one by one.
//!
//! The database ships a `fingerprints.json` sidecar (also `.gz`): a JSON
//! array with one object per transcript, each holding the entities that
//! transcript mentions as `name -> occurrence count` maps. The legacy fields
//! (`npcs`, `locs`, `objs`, `msgs`, `components`, `scripts`, `varbits`,
//! `varps`) were written by an external sort script; the `rsprox-index` CLI
//! subcommand merges in `seqs`, `spotanims` and `sounds` (player/npc
//! animations, graphics, sound effects).
//!
//! ```json
//! { "file": "rsprox-569-rev227.txt", "dir": "/…/output/treasure-trails", "ticks": 3332,
//!   "npcs": { "gb_mossgiant": 118, "mossgiant2": 519 },
//!   "objs": { "mossy_key": 84 },
//!   "msgs": { "Your Bryophyta kill count is: <col=ff0000>7</col>.": 1 } }
//! ```
//!
//! [`RsproxIndex::find`] answers "which recordings contain X?" in one pass so
//! the single-capture tools (`rsprox_search` / `rsprox_read` /
//! `rsprox_ticks`) can then be pointed at the few that matter.
//!
//! Two limits are deliberate and surfaced in every result rather than hidden:
//!
//! - **The index is a filter, not an oracle.** It only carries the fields
//!   the sidecar builders extract, and each legacy field is capped at 150
//!   keys per capture, so a rare mention can be absent. The `rsprox-index`
//!   fields (`seqs`, `spotanims`, `sounds`) keep every distinct key instead.
//!   Packet payloads with no fingerprint field at all — `runclientscript`
//!   string arguments, for one — are invisible here. Always confirm a hit
//!   with `rsprox_search`.
//! - **Coverage can lag the folder.** Transcripts added since the last
//!   sidecar rebuild, or named outside the `rsprox-<n>-rev<m>.txt`
//!   convention, are simply absent. [`RsproxIndex::find`] counts the `.txt`
//!   files on disk and reports the shortfall.
//!
//! Entries are streamed and discarded per call instead of held in memory: the
//! array is tens of megabytes of mostly non-matching keys, a scan costs well
//! under a second, and streaming keeps results correct the moment the sidecar
//! is regenerated.

use std::{
    collections::{BTreeSet, HashMap},
    env,
    fs::File,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    sync::Mutex,
};

use anyhow::{Context, Result, bail};
use flate2::read::GzDecoder;
use serde_json::Value;

use super::{
    CaptureInfo, CategoryStat, Coverage, DatabaseListing, FieldHit, FieldHits, FindMatch,
    RsproxFindOutput, contains_folded, describe_size, eq_folded,
};

/// Where the transcript database lives: an explicit path, a fixed absence
/// (tests), or auto-detection under `~/Projects`.
#[derive(Debug, Clone)]
pub(crate) enum Located {
    Fixed(Option<PathBuf>),
    Detect,
}

/// Cross-capture lookup over a sorted RSProx transcript database.
#[derive(Debug, Clone)]
pub(crate) struct RsproxIndex {
    location: Located,
    detected: DetectedCache,
}

/// Cache for the auto-detected database root: resolved at most once, and
/// [`RsproxIndex::clear`] forgets it so a fresh database is picked up.
/// `Arc` keeps the index itself cheaply cloneable for the MCP server.
#[derive(Debug, Clone, Default)]
struct DetectedCache(std::sync::Arc<Mutex<Option<Option<PathBuf>>>>);

impl RsproxIndex {
    pub fn new(location: Located) -> Self {
        Self {
            location,
            detected: DetectedCache::default(),
        }
    }

    /// Forgets the auto-detected database root. Called by the `reload` tool.
    pub fn clear(&self) {
        if let Ok(mut detected) = self.detected.0.lock() {
            *detected = None;
        }
    }

    /// Resolves the database root without checking it exists.
    pub(crate) fn resolve(&self) -> Option<PathBuf> {
        match &self.location {
            Located::Fixed(path) => path.clone(),
            Located::Detect => self.detected(),
        }
    }

    fn detected(&self) -> Option<PathBuf> {
        let mut guard = self.detected.0.lock().ok()?;
        if let Some(cached) = guard.as_ref() {
            return cached.clone();
        }
        let found = default_database();
        *guard = Some(found.clone());
        found
    }

    /// Whether the database can be listed, or why not — two distinct fixes.
    pub fn database(&self) -> Database {
        match self.resolve() {
            Some(root) if root.is_dir() => match index_file(&root) {
                Some(_) => Database::Ready,
                None => Database::Unavailable {
                    reason: missing_index_message(&root),
                },
            },
            _ => Database::Unavailable {
                reason: NO_DATABASE_CONFIGURED.to_string(),
            },
        }
    }

    /// Finds captures whose fingerprint keys contain `query`.
    ///
    /// `fields` is a comma-separated fingerprint-field filter (`npcs`, `msgs`,
    /// …); `None`/blank searches all of them. Narrow with this when a query
    /// also hits the per-login `varps` / `varbits` dump, which nearly every
    /// capture carries and which signals nothing. `match_case` compares
    /// case-sensitively: useful because gameval keys are lowercase
    /// (`total_bryophyta_kills`) while chat text keeps its capitals
    /// (`Bryophyta`).
    pub fn find(
        &self,
        query: &str,
        fields: Option<&str>,
        match_case: bool,
        limit: usize,
    ) -> Result<RsproxFindOutput> {
        let query = query.trim();
        if query.is_empty() {
            bail!("'query' is required and must be non-empty.");
        }
        let root = self.require_database()?;
        let source =
            index_file(&root).ok_or_else(|| anyhow::anyhow!(missing_index_message(&root)))?;
        let filter = KeyFilter::new(fields, Some(query), match_case);

        let roots = CategoryRoots::new(&root);
        let disk = DiskView::new(&root);
        let mut matches = Vec::new();
        let mut indexed_names = BTreeSet::new();
        let mut seen_fields = BTreeSet::new();
        scan(&source, &filter, &mut seen_fields, &mut |raw: RawEntry| {
            indexed_names.insert(raw.file.clone());
            if !raw.hits.is_empty() {
                matches.push(to_match(raw, &roots, &disk));
            }
        })?;

        matches.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.name.cmp(&b.name)));
        let matched = matches.len();
        let limit = limit.max(1);
        let shown: Vec<FindMatch> = matches.into_iter().take(limit).collect();
        let truncated = matched > shown.len();
        let coverage = coverage(&indexed_names, &disk);
        let available_fields: Vec<String> = seen_fields.into_iter().collect();
        let parsed_fields = parse_fields(fields);
        let mut scope = format!(
            "query='{query}' fields={}",
            parsed_fields
                .as_ref()
                .map(|fields| fields.join(","))
                .unwrap_or_else(|| "all".to_string())
        );
        if match_case {
            scope.push_str(" matchCase=true");
        }
        let mut notes = Vec::new();
        if matched == 0 {
            notes.push(format!("No indexed capture mentions {scope}."));
            notes.push(format!(
                "Searchable fields: {}",
                available_fields.join(", ")
            ));
        } else if truncated {
            notes.push("More captures matched; raise 'limit' to see them.".to_string());
        }
        notes.push(describe_coverage(&coverage));
        notes.push(NOT_ABSENCE.to_string());

        Ok(RsproxFindOutput {
            query: query.to_string(),
            fields: parsed_fields,
            match_case,
            matched,
            matches: shown,
            truncated,
            coverage,
            available_fields,
            notes,
        })
    }

    /// Rolls the database up by sorted category, or lists the captures inside
    /// one. Everything comes from the sidecar: parsing thousands of
    /// multi-megabyte transcripts to list them is not an option.
    ///
    /// `category` is a database-relative folder prefix (`bosses`,
    /// `bosses/vorkath`); `None`/blank rolls up every folder instead.
    /// Returns the listing plus human-facing guidance notes.
    pub fn list(
        &self,
        category: Option<&str>,
        limit: Option<i64>,
    ) -> Result<(DatabaseListing, Vec<String>)> {
        let root = self.require_database()?;
        let source =
            index_file(&root).ok_or_else(|| anyhow::anyhow!(missing_index_message(&root)))?;
        let wanted = category
            .map(|c| c.trim().replace('\\', "/"))
            .filter(|c| !c.is_empty());
        let needle = wanted.as_ref().map(|w| fold_lower(w));

        let roots = CategoryRoots::new(&root);
        let filter = KeyFilter::none();
        let mut indexed_names = BTreeSet::new();
        let mut seen_fields = BTreeSet::new();
        let mut all_captures = 0usize;
        let mut all_bytes = 0u64;
        // Rollup accumulators by category, or picked entries for a drill-down.
        let mut stats: HashMap<String, CategoryAccumulator> = HashMap::new();
        let mut picked: Vec<RawEntry> = Vec::new();
        scan(&source, &filter, &mut seen_fields, &mut |raw: RawEntry| {
            indexed_names.insert(raw.file.clone());
            all_captures += 1;
            all_bytes += raw.size_bytes;
            let folder = roots.category_dir(&raw.dir);
            match &needle {
                None => stats.entry(folder).or_default().add(&raw),
                Some(needle) => {
                    if fold_lower(&folder).starts_with(needle.as_str()) {
                        picked.push(raw);
                    }
                }
            }
        })?;
        let disk = DiskView::new(&root);
        let coverage = coverage(&indexed_names, &disk);

        if needle.is_none() {
            let limit = limit.unwrap_or(DEFAULT_LIST_LIMIT).clamp(1, 500) as usize;
            let mut ranked: Vec<CategoryStat> = stats
                .into_iter()
                .map(|(category, acc)| acc.to_stat(category))
                .collect();
            ranked.sort_by(|a, b| {
                b.captures
                    .cmp(&a.captures)
                    .then_with(|| a.category.cmp(&b.category))
            });
            let omitted = ranked.len().saturating_sub(limit);
            ranked.truncate(limit);
            let mut notes = vec![
                "Pass a category to list its captures, rsprox_find to search by entity, or source=live for captures under the rsprox home.".to_string(),
            ];
            if omitted > 0 {
                notes.push(format!("+{omitted} more categories; raise 'limit'."));
            }
            return Ok((
                DatabaseListing {
                    root: root.to_string_lossy().into_owned(),
                    category: None,
                    categories: ranked,
                    captures: Vec::new(),
                    total_captures: all_captures,
                    total_bytes: all_bytes,
                    size: describe_size(all_bytes),
                    omitted,
                    coverage,
                },
                notes,
            ));
        }

        // Longest sessions first. The limit decides what a browser actually
        // sees, and sorting by name would page in rsprox-1000 ahead of
        // rsprox-2 for no reason anyone cares about.
        let limit = limit.unwrap_or(CAPTURES_PER_CATEGORY).clamp(1, 500) as usize;
        picked.sort_by(|a, b| b.ticks.cmp(&a.ticks).then_with(|| a.file.cmp(&b.file)));
        let total = picked.len();
        let total_bytes: u64 = picked.iter().map(|raw| raw.size_bytes).sum();
        let omitted = total.saturating_sub(limit);
        let captures: Vec<CaptureInfo> = picked
            .into_iter()
            .take(limit)
            .map(|raw| raw.to_capture_info(&roots))
            .collect();
        let wanted = wanted.unwrap_or_default();
        let mut notes = Vec::new();
        if captures.is_empty() {
            notes.push(format!(
                "No category starts with '{wanted}'. Run rsprox_list with no arguments for the rollup."
            ));
        } else {
            notes.push(
                "Pass a name straight to rsprox_search / rsprox_read / rsprox_ticks.".to_string(),
            );
            if omitted > 0 {
                notes.push(format!("+{omitted} more; raise 'limit'."));
            }
        }
        Ok((
            DatabaseListing {
                root: root.to_string_lossy().into_owned(),
                category: Some(wanted),
                categories: Vec::new(),
                captures,
                total_captures: total,
                total_bytes,
                size: describe_size(total_bytes),
                omitted,
                coverage,
            },
            notes,
        ))
    }

    /// Resolves a capture name (`rsprox-569-rev227`, with or without `.txt`)
    /// to its transcript anywhere in the database, so the single-capture
    /// tools reach sorted recordings that live outside the rsprox home.
    /// Returns `None` when the database or the name is unknown.
    pub fn locate(&self, name: &str) -> Result<Option<PathBuf>> {
        let name = name.trim();
        if name.is_empty() || name.eq_ignore_ascii_case("latest") {
            return Ok(None);
        }
        let Some(root) = self.resolve() else {
            return Ok(None);
        };
        if !root.is_dir() {
            return Ok(None);
        }
        let wanted = if name.ends_with(".txt") {
            name.to_string()
        } else {
            format!("{name}.txt")
        };
        Ok(DiskView::new(&root).locate_ignoring_case(&wanted).cloned())
    }

    fn require_database(&self) -> Result<PathBuf> {
        match self.resolve() {
            Some(root) if root.is_dir() => Ok(absolutize(&root)),
            _ => bail!("{NO_DATABASE_CONFIGURED}"),
        }
    }
}

/// Whether the database can be listed, or why not — two distinct fixes.
#[derive(Debug)]
pub(crate) enum Database {
    Ready,
    Unavailable { reason: String },
}

/// One fingerprint entry with only the keys `filter` accepts retained.
/// Filtering inside the parse is what keeps a tens-of-megabytes array off
/// the heap: non-matching keys are consumed and dropped immediately.
#[derive(Debug, Clone)]
struct RawEntry {
    file: String,
    dir: String,
    size_bytes: u64,
    ticks: i64,
    version: Option<String>,
    hits: Vec<FieldHit>,
}

impl RawEntry {
    /// Listing renders no path, so this never touches the filesystem.
    fn to_capture_info(&self, roots: &CategoryRoots) -> CaptureInfo {
        CaptureInfo {
            name: self
                .file
                .strip_suffix(".txt")
                .unwrap_or(&self.file)
                .to_string(),
            category: roots.category_dir(&self.dir),
            ticks: self.ticks,
            size_bytes: self.size_bytes,
            size: describe_size(self.size_bytes),
            version: self.version.clone(),
        }
    }
}

/// Renders a match: the one place a stat earns its keep. A moved database
/// leaves recorded dirs stale, and the disk view recovers the file by
/// basename.
fn to_match(raw: RawEntry, roots: &CategoryRoots, disk: &DiskView) -> FindMatch {
    let recorded = Path::new(&raw.dir).join(&raw.file);
    let resolved: PathBuf = if recorded.is_file() {
        recorded
    } else {
        disk.locate(&raw.file).cloned().unwrap_or(recorded)
    };
    let category = match resolved.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => roots.category_path(parent),
        _ => "?".to_string(),
    };
    let score = raw.hits.iter().map(|hit| hit.count).sum();

    // Group by field, strongest field first.
    let mut order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Vec<FieldHit>> = HashMap::new();
    for hit in raw.hits {
        groups.entry(hit.field.clone()).or_insert_with(|| {
            order.push(hit.field.clone());
            Vec::new()
        });
        groups
            .get_mut(&hit.field)
            .expect("group just inserted")
            .push(hit);
    }
    let hits_by_field = order
        .into_iter()
        .map(|field| {
            let hits = groups.remove(&field).unwrap_or_default();
            let omitted = hits.len().saturating_sub(HITS_PER_FIELD);
            FieldHits {
                field,
                hits: hits.into_iter().take(HITS_PER_FIELD).collect(),
                omitted,
            }
        })
        .collect();

    FindMatch {
        name: raw
            .file
            .strip_suffix(".txt")
            .unwrap_or(&raw.file)
            .to_string(),
        category,
        file: resolved.to_string_lossy().into_owned(),
        ticks: raw.ticks,
        size_bytes: raw.size_bytes,
        size: describe_size(raw.size_bytes),
        version: raw.version,
        score,
        hits_by_field,
    }
}

/// Which fingerprint keys one scan retains.
struct KeyFilter {
    /// `None` searches every field; `Some` (possibly empty) restricts to the
    /// set. An empty set retains nothing — the listing pass.
    fields: Option<BTreeSet<String>>,
    needle: Option<String>,
    match_case: bool,
}

impl KeyFilter {
    fn new(fields: Option<&str>, query: Option<&str>, match_case: bool) -> Self {
        Self {
            fields: parse_fields_set(fields),
            needle: query
                .map(str::trim)
                .filter(|q| !q.is_empty())
                .map(str::to_string),
            match_case,
        }
    }

    /// Listing wants entry metadata only, so no fingerprint key is ever
    /// retained — but field names are still collected.
    fn none() -> Self {
        Self {
            fields: Some(BTreeSet::new()),
            needle: None,
            match_case: false,
        }
    }

    fn field_wanted(&self, field: &str) -> bool {
        match &self.fields {
            None => true,
            Some(set) => set.contains(field),
        }
    }

    fn key_matches(&self, key: &str) -> bool {
        match &self.needle {
            None => true,
            Some(needle) => {
                if self.match_case {
                    key.contains(needle.as_str())
                } else {
                    contains_folded(key, needle)
                }
            }
        }
    }
}

/// Splits a comma-separated field filter, dropping blanks. `None`/blank
/// means every field.
fn parse_fields(fields: Option<&str>) -> Option<Vec<String>> {
    let set = parse_fields_set(fields)?;
    if set.is_empty() {
        return None;
    }
    Some(set.into_iter().collect())
}

fn parse_fields_set(fields: Option<&str>) -> Option<BTreeSet<String>> {
    fields.map(|fields| {
        fields
            .split(',')
            .map(str::trim)
            .filter(|field| !field.is_empty())
            .map(str::to_string)
            .collect()
    })
}

/// Streams the sidecar array element by element, calling `on_entry` once per
/// entry. Only one entry is ever materialized: the whole sidecar is never
/// held in memory. A leading UTF-8 BOM is consumed first, like Jackson.
fn scan(
    source: &Path,
    filter: &KeyFilter,
    seen_fields: &mut BTreeSet<String>,
    on_entry: &mut dyn FnMut(RawEntry),
) -> Result<()> {
    let file = File::open(source)
        .with_context(|| format!("cannot open fingerprints sidecar '{}'", source.display()))?;
    if source
        .file_name()
        .is_some_and(|name| name.to_string_lossy().ends_with(".gz"))
    {
        stream_array(
            BufReader::with_capacity(1 << 20, GzDecoder::new(file)),
            source,
            filter,
            seen_fields,
            on_entry,
        )
    } else {
        stream_array(
            BufReader::with_capacity(1 << 20, file),
            source,
            filter,
            seen_fields,
            on_entry,
        )
    }
}

/// Streams one top-level JSON array from buffered `input`, reducing each
/// element with `raw_from_value` and discarding it before the next is read.
/// Non-object elements are skipped (a real sidecar never holds them).
///
/// Instead of deserializing the array as one `Value` (which would hold all
/// ~40 MB in memory), this walks the top level byte by byte: for each
/// element it slices out the element's bytes — respecting strings, escapes
/// and nesting — then deserializes just that element. Malformed JSON still
/// errors; a non-array document errors with the array message.
fn stream_array(
    mut input: impl BufRead,
    source: &Path,
    filter: &KeyFilter,
    seen_fields: &mut BTreeSet<String>,
    on_entry: &mut dyn FnMut(RawEntry),
) -> Result<()> {
    consume_bom(source, &mut input)?;
    consume_array_open(source, &mut input)?;
    let mut element = Vec::new();
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escape = false;
    let mut saw_value = false;
    let mut closed = false;
    loop {
        enum Step {
            Empty,
            Chunk(Vec<u8>),
        }
        let step = {
            let chunk = input
                .fill_buf()
                .with_context(|| format!("cannot read '{}'", source.display()))?;
            if chunk.is_empty() {
                Step::Empty
            } else {
                Step::Chunk(chunk.to_vec())
            }
        };
        let chunk = match step {
            Step::Empty => break,
            Step::Chunk(chunk) => chunk,
        };
        let mut consumed = 0usize;
        for &byte in &chunk {
            consumed += 1;
            if in_string {
                element.push(byte);
                if escape {
                    escape = false;
                } else if byte == b'\\' {
                    escape = true;
                } else if byte == b'"' {
                    in_string = false;
                }
                continue;
            }
            match byte {
                b'"' => {
                    in_string = true;
                    saw_value = true;
                    element.push(byte);
                }
                b'{' | b'[' => {
                    depth += 1;
                    saw_value = true;
                    element.push(byte);
                }
                b'}' | b']' => {
                    if depth == 0 {
                        // The array's closing `]` with no open element.
                        if saw_value {
                            bail!(
                                "cannot parse fingerprints sidecar '{}' as a JSON array of entries",
                                source.display()
                            );
                        }
                        closed = true;
                        break;
                    }
                    depth -= 1;
                    element.push(byte);
                    if depth == 0 {
                        let value: Value = serde_json::from_slice(&element).with_context(|| {
                            format!(
                                "cannot parse fingerprints sidecar '{}' as a JSON array of entries",
                                source.display()
                            )
                        })?;
                        element.clear();
                        saw_value = false;
                        if value.is_object() {
                            let raw = raw_from_value(&value, filter, seen_fields);
                            on_entry(raw);
                        }
                    }
                }
                b',' => {
                    if depth > 0 {
                        element.push(byte);
                    }
                    continue;
                }
                _ => {
                    if depth > 0 {
                        element.push(byte);
                    } else if byte.is_ascii_whitespace() {
                        continue;
                    } else {
                        saw_value = true;
                        element.push(byte);
                    }
                }
            }
        }
        input.consume(consumed);
        if closed {
            break;
        }
        // Discard skipped scalar bytes between elements.
        if depth == 0 {
            element.clear();
        }
    }
    if !closed || in_string || depth != 0 {
        if !saw_value {
            bail!(
                "'{source}' is not a JSON array of fingerprint entries.",
                source = source.display()
            );
        }
        bail!(
            "cannot parse fingerprints sidecar '{}' as a JSON array of entries",
            source.display()
        );
    }
    Ok(())
}

/// Consumes whitespace then the opening `[` of the sidecar array, erroring
/// exactly when the document is not a JSON array of entries.
fn consume_array_open(source: &Path, input: &mut impl BufRead) -> Result<()> {
    loop {
        let chunk = input
            .fill_buf()
            .with_context(|| format!("cannot read '{}'", source.display()))?;
        if chunk.is_empty() {
            break;
        }
        let mut whitespace = 0;
        let mut first = None;
        for &byte in chunk {
            if byte.is_ascii_whitespace() {
                whitespace += 1;
            } else {
                first = Some(byte);
                break;
            }
        }
        input.consume(whitespace);
        if let Some(byte) = first {
            if byte != b'[' {
                bail!(
                    "'{source}' is not a JSON array of fingerprint entries.",
                    source = source.display()
                );
            }
            input.consume(1);
            return Ok(());
        }
    }
    bail!(
        "'{source}' is not a JSON array of fingerprint entries.",
        source = source.display()
    );
}

/// Consumes a leading UTF-8 BOM if present, like Jackson does.
fn consume_bom(source: &Path, input: &mut impl BufRead) -> Result<()> {
    let chunk = input
        .fill_buf()
        .with_context(|| format!("cannot read '{}'", source.display()))?;
    if chunk.starts_with(&[0xEF, 0xBB, 0xBF]) {
        input.consume(3);
    }
    Ok(())
}

/// Reduces one entry value to its metadata plus retained hits.
fn raw_from_value(
    value: &Value,
    filter: &KeyFilter,
    seen_fields: &mut BTreeSet<String>,
) -> RawEntry {
    let mut file = String::new();
    let mut dir = String::new();
    let mut size_bytes = 0u64;
    let mut ticks = 0i64;
    let mut version = None;
    let mut hits = Vec::new();

    let Some(object) = value.as_object() else {
        return RawEntry {
            file,
            dir,
            size_bytes,
            ticks,
            version,
            hits,
        };
    };
    for (field, value) in object {
        if let Some(map) = value.as_object() {
            seen_fields.insert(field.clone());
            if !filter.field_wanted(field) {
                continue;
            }
            for (key, count) in map {
                if filter.key_matches(key) {
                    // Fingerprint maps are flat name -> count; tolerate
                    // anything else without derailing.
                    if let Some(count) = as_count(count) {
                        hits.push(FieldHit {
                            field: field.clone(),
                            key: key.clone(),
                            count,
                        });
                    }
                }
            }
        } else if let Some(array) = value.as_array() {
            if field == HEADER_FIELD {
                for line in array {
                    if version.is_none()
                        && let Some(text) = line.as_str()
                        && let Some(rest) = text.strip_prefix(VERSION_PREFIX)
                    {
                        version = Some(rest.trim().to_string());
                    }
                }
            }
        } else {
            match field.as_str() {
                "file" => {
                    if let Some(text) = as_text(value) {
                        file = text;
                    }
                }
                "dir" => {
                    if let Some(text) = as_text(value) {
                        dir = text;
                    }
                }
                "size" => size_bytes = as_u64(value),
                "ticks" => ticks = as_i64(value),
                _ => {}
            }
        }
    }

    hits.sort_by_key(|hit| std::cmp::Reverse(hit.count));
    RawEntry {
        file,
        dir,
        size_bytes,
        ticks,
        version,
        hits,
    }
}

/// Jackson `valueAsInt` semantics for a fingerprint count: numbers truncate,
/// booleans count 1/0, null counts 0, nested values are skipped.
fn as_count(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => {
            if let Some(int) = number.as_i64() {
                Some(int)
            } else if let Some(uint) = number.as_u64() {
                Some(uint.min(i64::MAX as u64) as i64)
            } else {
                number.as_f64().map(|float| float as i64)
            }
        }
        Value::String(text) => text.trim().parse::<i64>().ok().or(Some(0)),
        Value::Bool(flag) => Some(i64::from(*flag)),
        Value::Null => Some(0),
        _ => None,
    }
}

fn as_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        Value::Null => None,
        _ => None,
    }
}

fn as_u64(value: &Value) -> u64 {
    match value {
        Value::Number(number) => {
            if let Some(uint) = number.as_u64() {
                uint
            } else if let Some(int) = number.as_i64() {
                int.max(0) as u64
            } else {
                number
                    .as_f64()
                    .map(|float| float.max(0.0) as u64)
                    .unwrap_or(0)
            }
        }
        Value::String(text) => text
            .trim()
            .parse::<i64>()
            .map(|int| int.max(0) as u64)
            .unwrap_or(0),
        Value::Bool(flag) => u64::from(*flag),
        _ => 0,
    }
}

fn as_i64(value: &Value) -> i64 {
    match value {
        Value::Number(number) => {
            if let Some(int) = number.as_i64() {
                int
            } else if let Some(uint) = number.as_u64() {
                uint.min(i64::MAX as u64) as i64
            } else {
                number.as_f64().map(|float| float as i64).unwrap_or(0)
            }
        }
        Value::String(text) => text.trim().parse::<i64>().unwrap_or(0),
        Value::Bool(flag) => i64::from(*flag),
        _ => 0,
    }
}

/// Derives a capture's database-relative category (`leagues-v/raids`) from
/// its recorded folder.
///
/// The recorded `dir` is usually absolute and under the database root, but on
/// machines where the database moved (a junction or a different drive root)
/// it is not: then the root's trailing path components are located inside
/// `dir` instead. As a last resort the recorded folder is returned with
/// normalized separators, exactly like the Kotlin fallback.
#[derive(Debug, Clone)]
struct CategoryRoots {
    roots: Vec<Vec<String>>,
}

impl CategoryRoots {
    fn new(root: &Path) -> Self {
        let mut roots = vec![split_components(root)];
        // A junction or drive-letter remap can spell the same folder two
        // ways; accept either.
        if let Ok(canonical) = root.canonicalize() {
            let components = split_components(&canonical);
            if Some(&components) != roots.first() {
                roots.push(components);
            }
        }
        Self { roots }
    }

    fn category_dir(&self, dir: &str) -> String {
        self.category_of(&split_components_str(dir), dir)
    }

    fn category_path(&self, path: &Path) -> String {
        let raw = path.as_os_str().to_string_lossy();
        self.category_of(&split_components(path), &raw)
    }

    fn category_of(&self, components: &[String], original: &str) -> String {
        for root in &self.roots {
            if !root.is_empty()
                && components.len() >= root.len()
                && slices_eq(&components[..root.len()], root)
            {
                return join_posix(&components[root.len()..]);
            }
        }
        if self.roots.iter().any(|root| slices_eq(components, root)) {
            return ".".to_string();
        }
        // The database moved: anchor on the longest trailing run of the
        // root's components found inside the recorded folder.
        for root in &self.roots {
            let max_k = root
                .len()
                .min(components.len().saturating_sub(1))
                .max(1)
                .min(root.len());
            for k in (1..=max_k).rev() {
                let tail = &root[root.len() - k..];
                if let Some(position) = rfind_window(components, tail) {
                    let rest = &components[position + k..];
                    if !rest.is_empty() {
                        return join_posix(rest);
                    }
                }
            }
        }
        original.replace('\\', "/")
    }
}

fn split_components(path: &Path) -> Vec<String> {
    split_components_str(&path.as_os_str().to_string_lossy())
}

fn split_components_str(path: &str) -> Vec<String> {
    let mut path = path;
    // Strip Windows verbatim prefixes so `\\?\C:\…` compares like `C:\…`.
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        path = rest;
    } else if let Some(rest) = path.strip_prefix(r"\\?\") {
        path = rest;
    }
    path.split(['/', '\\'])
        .filter(|component| !component.is_empty() && *component != ".")
        .map(str::to_string)
        .collect()
}

fn slices_eq(left: &[String], right: &[String]) -> bool {
    left.len() == right.len() && left.iter().zip(right).all(|(a, b)| components_eq(a, b))
}

fn components_eq(left: &str, right: &str) -> bool {
    #[cfg(windows)]
    {
        eq_folded(left, right)
    }
    #[cfg(not(windows))]
    {
        left == right
    }
}

fn rfind_window(haystack: &[String], needle: &[String]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    (0..=haystack.len() - needle.len())
        .rev()
        .find(|&position| slices_eq(&haystack[position..position + needle.len()], needle))
}

fn join_posix(components: &[String]) -> String {
    if components.is_empty() {
        return ".".to_string();
    }
    components.join("/")
}

fn fold_lower(text: &str) -> String {
    if text.is_ascii() {
        text.to_ascii_lowercase()
    } else {
        text.to_lowercase()
    }
}

/// Counts only files following the capture convention. A database also holds
/// hand-named notes and spawn definitions (`Locations.txt`, `Chart
/// wreck.txt`) that no sidecar builder will ever index; reporting those as
/// a shortfall would nag on every call with no action that could ever fix it.
fn coverage(indexed_names: &BTreeSet<String>, disk: &DiskView) -> Coverage {
    let mut unindexed: Vec<String> = disk
        .names()
        .filter(|name| is_capture_name(name) && !indexed_names.contains(*name))
        .cloned()
        .collect();
    unindexed.sort();
    let on_disk = disk.names().filter(|name| is_capture_name(name)).count();
    Coverage {
        indexed: indexed_names.len(),
        on_disk,
        unindexed: unindexed.len(),
        unindexed_sample: unindexed.into_iter().take(COVERAGE_SAMPLE).collect(),
    }
}

/// "Scanned", not "indexed": every file was read, but only each one's top
/// legacy keys were kept.
fn describe_coverage(coverage: &Coverage) -> String {
    if coverage.unindexed == 0 {
        return format!(
            "Files: all {} capture transcripts scanned.",
            coverage.on_disk
        );
    }
    let sample = coverage.unindexed_sample.join(", ");
    let ellipsis = if coverage.unindexed > COVERAGE_SAMPLE {
        ", …"
    } else {
        ""
    };
    format!(
        "Files: {}/{} capture transcripts scanned; {} NOT searched here ({sample}{ellipsis}). Rebuild fingerprints.json (rsprox-index) to include them.",
        coverage.indexed, coverage.on_disk, coverage.unindexed,
    )
}

/// `rsprox-<recording>-rev<revision>.txt` — the only shape sidecar builders
/// index.
pub(crate) fn is_capture_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("rsprox-") else {
        return false;
    };
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return false;
    }
    let Some(rest) = rest[digits..].strip_prefix("-rev") else {
        return false;
    };
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    rest[digits..] == *".txt" && digits > 0
}

/// The transcripts on disk, as seen by one call.
///
/// Walked at most once per call, so a moved database — where every recorded
/// folder is stale and every entry needs recovering by basename — cannot
/// degrade into a rescan per entry. Never reused across calls, so a
/// long-lived server never keeps reporting "all N scanned" after transcripts
/// are added.
struct DiskView {
    /// Walk order; first occurrence decides the case-insensitive scan.
    order: Vec<(String, PathBuf)>,
    by_name: HashMap<String, PathBuf>,
}

impl DiskView {
    fn new(root: &Path) -> Self {
        // An unreadable folder or a symlink loop must degrade discovery,
        // never fail the tool.
        let mut order = Vec::new();
        let mut by_name = HashMap::new();
        for path in walk_files(root, DATABASE_WALK_DEPTH, |path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().ends_with(".txt"))
        }) {
            let Some(name) = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
            else {
                continue;
            };
            order.push((name.clone(), path.clone()));
            // Last duplicate wins, like Kotlin's `associateBy`.
            by_name.insert(name, path);
        }
        Self { order, by_name }
    }

    fn names(&self) -> impl Iterator<Item = &String> {
        self.by_name.keys()
    }

    fn locate(&self, file: &str) -> Option<&PathBuf> {
        self.by_name.get(file)
    }

    fn locate_ignoring_case(&self, file: &str) -> Option<&PathBuf> {
        self.by_name.get(file).or_else(|| {
            self.order
                .iter()
                .find(|(name, _)| eq_folded(name, file))
                .map(|(_, path)| path)
        })
    }
}

/// Depth-bounded file walk that follows directory junctions/symlinks (the
/// database root itself may be one) and silently skips unreadable entries.
/// Order is the OS directory order, like `Files.walk`.
pub(crate) fn walk_files(
    root: &Path,
    max_depth: usize,
    predicate: impl Fn(&Path) -> bool,
) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries {
            let Ok(entry) = entry else { continue };
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if file_type.is_dir() || (file_type.is_symlink() && path.is_dir()) {
                if depth < max_depth {
                    stack.push((path, depth + 1));
                }
            } else {
                // A dangling link is not a regular file.
                if file_type.is_symlink() && !path.exists() {
                    continue;
                }
                if predicate(&path) {
                    found.push(path);
                }
            }
        }
    }
    found
}

/// Newest file by modification time; unreadable files sort as oldest, and
/// ties keep the first — mirroring the Kotlin discovery idiom.
pub(crate) fn newest_by_mtime(files: &[PathBuf]) -> Option<PathBuf> {
    let mut best: Option<(&PathBuf, u128)> = None;
    for file in files {
        let mtime = file
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_millis())
            .unwrap_or(0);
        if best.is_none_or(|(_, best_mtime)| mtime > best_mtime) {
            best = Some((file, mtime));
        }
    }
    best.map(|(path, _)| path.clone())
}

/// Absolute, normalized form of `path`, falling back to the joined path when
/// the current directory is unknown.
pub(crate) fn absolutize(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| {
        env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    })
}

/// Prefers whichever sidecar is newer so a fresh `.gz` never loses to a
/// stale plain file.
fn index_file(root: &Path) -> Option<PathBuf> {
    let plain = root.join(INDEX_NAME);
    let gz = root.join(format!("{INDEX_NAME}.gz"));
    let plain_time = sidecar_mtime(&plain);
    let gz_time = sidecar_mtime(&gz);
    match (plain_time, gz_time) {
        // Ties keep the plain file, like Kotlin's `maxByOrNull`.
        (Some(plain_ms), Some(gz_ms)) => Some(if gz_ms > plain_ms { gz } else { plain }),
        (Some(_), None) => Some(plain),
        (None, Some(_)) => Some(gz),
        (None, None) => None,
    }
}

fn sidecar_mtime(path: &Path) -> Option<u128> {
    if !path.is_file() {
        return None;
    }
    path.metadata()
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis())
}

fn missing_index_message(root: &Path) -> String {
    format!(
        "No '{INDEX_NAME}' (or '{INDEX_NAME}.gz') under '{}'. Generate one with rsprox-index, or point RSPROX_DB at a database that has it.",
        root.display()
    )
}

/**
 * Locates the transcript database: `RSPROX_DB` env override first, then a
 * bounded search under `~/Projects` for a folder containing a fingerprints
 * sidecar (newest wins).
 */
pub(crate) fn default_database() -> Option<PathBuf> {
    if let Some(path) = super::env_path("RSPROX_DB") {
        return Some(path);
    }
    let projects = super::home_dir().join("Projects");
    if !projects.is_dir() {
        return None;
    }
    let sidecars = walk_files(&projects, PROJECTS_WALK_DEPTH, |path| {
        path.file_name()
            .is_some_and(|name| name == INDEX_NAME || name == format!("{INDEX_NAME}.gz").as_str())
    });
    newest_by_mtime(&sidecars).and_then(|path| path.parent().map(Path::to_path_buf))
}

#[derive(Default)]
struct CategoryAccumulator {
    captures: usize,
    total_bytes: u64,
    min_ticks: i64,
    max_ticks: i64,
    revisions: BTreeSet<String>,
}

impl CategoryAccumulator {
    fn add(&mut self, entry: &RawEntry) {
        self.captures += 1;
        self.total_bytes += entry.size_bytes;
        if self.captures == 1 {
            self.min_ticks = entry.ticks;
        } else {
            self.min_ticks = self.min_ticks.min(entry.ticks);
        }
        self.max_ticks = self.max_ticks.max(entry.ticks);
        if let Some(version) = &entry.version {
            self.revisions.insert(version.clone());
        }
    }

    fn to_stat(&self, category: String) -> CategoryStat {
        CategoryStat {
            category,
            captures: self.captures,
            total_bytes: self.total_bytes,
            size: describe_size(self.total_bytes),
            min_ticks: if self.captures == 0 {
                0
            } else {
                self.min_ticks
            },
            max_ticks: self.max_ticks,
            revisions: self.revisions.iter().cloned().collect(),
        }
    }
}

const INDEX_NAME: &str = "fingerprints.json";
const HEADER_FIELD: &str = "header";
const VERSION_PREFIX: &str = "version: ";
const DEFAULT_LIST_LIMIT: i64 = 150;
/// Captures per category page; a rollup row is one line per category, so the
/// whole tree fits by default while one category needs paging.
const CAPTURES_PER_CATEGORY: i64 = 25;
/// Keys shown per fingerprint field; the rest count as omitted.
const HITS_PER_FIELD: usize = 6;
const COVERAGE_SAMPLE: usize = 3;
pub(crate) const DATABASE_WALK_DEPTH: usize = 6;
const PROJECTS_WALK_DEPTH: usize = 6;

const NO_DATABASE_CONFIGURED: &str = "No transcript database configured. Set RSPROX_DB (or --rsprox-database) to a sorted output/ folder holding fingerprints.json (generate it with rsprox-index), or place one under ~/Projects.";

/// The index is lossy in BOTH directions, and the miss direction is the
/// dangerous one: each capture's legacy fields keep only their most frequent
/// keys, so a rare npc or item in a long session is absent from the index
/// while the transcript holds it.
pub(crate) const NOT_ABSENCE: &str = "An index hit is a filter, not proof — and an index MISS is not absence. Each capture's legacy fields keep only their most frequent keys, so a rare entity in a busy session is dropped entirely (the rsprox-index animation, graphic and sound fields keep every distinct key instead), and packet payloads such as runclientscript strings are never indexed. Confirm either way with rsprox_search on the capture.";

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::GzEncoder};
    use serde_json::json;
    use std::io::Write;
    use tempfile::TempDir;

    /// Three indexed transcripts plus one the index never saw, so coverage
    /// has something to report. `rsprox-1` is a boss session (npc/obj/chat
    /// evidence); `rsprox-4` shares its folder but is a short session, so
    /// category ordering has something to sort; `rsprox-2` only carries the
    /// per-login varp dump that nearly every recording has.
    struct Fixture {
        _dir: TempDir,
        root: PathBuf,
        lair: PathBuf,
        _farming: PathBuf,
    }

    fn new_database(compress: bool, recorded_dir: Option<&str>) -> Fixture {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().to_path_buf();
        let lair = root.join("bosses").join("bryophyta");
        let farming = root.join("skills").join("farming");
        let sailing = root.join("skills").join("sailing").join("recordings");
        std::fs::create_dir_all(&lair).expect("lair");
        std::fs::create_dir_all(&farming).expect("farming");
        std::fs::create_dir_all(&sailing).expect("sailing");
        for (folder, name, content) in [
            (&lair, "rsprox-1-rev227.txt", "transcript"),
            (&farming, "rsprox-2-rev227.txt", "transcript"),
            (&sailing, "Locations.txt", "hand-named, never indexed"),
            (&lair, "rsprox-3-rev227.txt", "conventional but unindexed"),
            (&lair, "rsprox-4-rev227.txt", "short session, same folder"),
        ] {
            std::fs::write(folder.join(name), content).expect("write transcript");
        }

        let lair_dir = recorded_dir
            .map(str::to_string)
            .unwrap_or_else(|| lair.to_string_lossy().into_owned());
        let farming_dir = recorded_dir
            .map(str::to_string)
            .unwrap_or_else(|| farming.to_string_lossy().into_owned());
        let document = json!([
            {
                "file": "rsprox-1-rev227.txt",
                "dir": lair_dir,
                "size": 4400000,
                "ticks": 3332,
                "lines": 79740,
                "header": ["version: 227.1", "world: 359, host: oldschool59.runescape.com"],
                "npcs": {"gb_mossgiant": 118, "mossgiant2": 519},
                "objs": {"mossy_key": 84},
                "msgs": {"Your Bryophyta kill count is: <col=ff0000>7</col>.": 1},
                "varps": {"total_bryophyta_kills": 1},
            },
            {
                "file": "rsprox-4-rev227.txt",
                "dir": lair_dir,
                "size": 90000,
                "ticks": 100,
                "lines": 1800,
                "header": ["version: 227.1", "world: 359, host: oldschool59.runescape.com"],
                "npcs": {"chicken": 5},
                "objs": {"feather": 9},
                "msgs": {"You pluck the chicken.": 3},
            },
            {
                "file": "rsprox-2-rev227.txt",
                "dir": farming_dir,
                "size": 151624,
                "ticks": 215,
                "lines": 4018,
                "header": ["version: 227.1", "world: 481, host: oldschool181.runescape.com"],
                "npcs": {"small_bat": 3},
                "objs": {"chisel": 1},
                "msgs": {"You plant the seed.": 2},
                "varps": {"total_bryophyta_kills": 1},
            },
        ]);
        let serialized = serde_json::to_string_pretty(&document).expect("serialize");
        if compress {
            let file = File::create(root.join("fingerprints.json.gz")).expect("gz");
            let mut encoder = GzEncoder::new(file, Compression::default());
            encoder.write_all(serialized.as_bytes()).expect("gzip");
            encoder.finish().expect("finish");
        } else {
            std::fs::write(root.join("fingerprints.json"), serialized).expect("sidecar");
        }
        Fixture {
            _dir: dir,
            root,
            lair,
            _farming: farming,
        }
    }

    fn index_of(fixture: &Fixture) -> RsproxIndex {
        RsproxIndex::new(Located::Fixed(Some(fixture.root.clone())))
    }

    #[test]
    fn find_ranks_by_mention_count_and_names_matching_keys() {
        let fixture = new_database(false, None);
        let result = index_of(&fixture)
            .find("bryophyta", None, false, 20)
            .expect("find");

        assert_eq!(result.matched, 2);
        // The lair session mentions it in two fields; the farming capture
        // only in the login varp dump.
        let names: Vec<&str> = result.matches.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, vec!["rsprox-1-rev227", "rsprox-2-rev227"]);
        assert_eq!(result.matches[0].score, 2);
        assert_eq!(result.matches[0].category, "bosses/bryophyta");
        assert_eq!(result.matches[0].ticks, 3332);
        assert_eq!(result.matches[0].version.as_deref(), Some("227.1"));
    }

    #[test]
    fn find_reports_which_field_and_key_matched() {
        let fixture = new_database(false, None);
        let result = index_of(&fixture)
            .find("mossy", None, false, 20)
            .expect("find");

        assert_eq!(result.matched, 1);
        let fields = &result.matches[0].hits_by_field;
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].field, "objs");
        assert_eq!(fields[0].hits.len(), 1);
        assert_eq!(fields[0].hits[0].key, "mossy_key");
        assert_eq!(fields[0].hits[0].count, 84);
    }

    #[test]
    fn find_restricted_to_a_field_ignores_the_login_varp_dump() {
        let fixture = new_database(false, None);
        let index = index_of(&fixture);

        let all = index.find("bryophyta", None, false, 20).expect("find");
        let messages_only = index
            .find("bryophyta", Some("msgs"), false, 20)
            .expect("find");

        assert_eq!(all.matched, 2);
        assert_eq!(messages_only.matched, 1);
        assert_eq!(messages_only.matches[0].name, "rsprox-1-rev227");
    }

    #[test]
    fn find_with_match_case_separates_chat_from_gameval_keys() {
        let fixture = new_database(false, None);
        let result = index_of(&fixture)
            .find("Bryophyta", None, true, 20)
            .expect("find");

        // Only the chat message keeps the capital; `total_bryophyta_kills`
        // must not match.
        assert_eq!(result.matched, 1);
        let fields: Vec<&str> = result.matches[0]
            .hits_by_field
            .iter()
            .map(|group| group.field.as_str())
            .collect();
        assert_eq!(fields, vec!["msgs"]);
    }

    #[test]
    fn find_rejects_a_blank_query() {
        let fixture = new_database(false, None);
        let error = index_of(&fixture)
            .find("  ", None, false, 20)
            .expect_err("blank query");
        assert!(error.to_string().contains("'query' is required"), "{error}");
    }

    #[test]
    fn coverage_sees_transcripts_added_after_an_earlier_call() {
        let fixture = new_database(false, None);
        let index = index_of(&fixture);

        assert_eq!(
            index
                .find("bryophyta", None, false, 20)
                .expect("find")
                .coverage
                .on_disk,
            4
        );
        std::fs::write(fixture.lair.join("rsprox-5-rev227.txt"), "added later")
            .expect("new transcript");

        // A per-instance walk cache would keep reporting the old count — and
        // keep claiming completeness — for the whole life of a long-running
        // server.
        let refreshed = index
            .find("bryophyta", None, false, 20)
            .expect("find")
            .coverage;
        assert_eq!(refreshed.on_disk, 5);
        assert_eq!(refreshed.unindexed, 2);
        assert_eq!(
            refreshed.unindexed_sample,
            vec![
                "rsprox-3-rev227.txt".to_string(),
                "rsprox-5-rev227.txt".to_string()
            ]
        );
    }

    #[test]
    fn coverage_counts_capture_named_transcripts_only() {
        let fixture = new_database(false, None);
        let coverage = index_of(&fixture)
            .find("bryophyta", None, false, 20)
            .expect("find")
            .coverage;

        // rsprox-3 is a real transcript nobody indexed; Locations.txt is a
        // spawn-definition file no sidecar builder will ever index, so nagging
        // about it would be noise forever.
        assert_eq!(coverage.indexed, 3);
        assert_eq!(coverage.on_disk, 4);
        assert_eq!(coverage.unindexed, 1);
        assert_eq!(
            coverage.unindexed_sample,
            vec!["rsprox-3-rev227.txt".to_string()]
        );
    }

    #[test]
    fn find_lists_every_searchable_field_even_when_nothing_matches() {
        let fixture = new_database(false, None);
        let result = index_of(&fixture)
            .find("no-such-entity", None, false, 20)
            .expect("find");

        assert_eq!(result.matched, 0);
        for field in ["msgs", "npcs", "objs", "varps"] {
            assert!(
                result.available_fields.contains(&field.to_string()),
                "{field}"
            );
        }
        assert!(
            result
                .notes
                .iter()
                .any(|note| note.contains("No indexed capture mentions"))
        );
        assert!(
            result
                .notes
                .iter()
                .any(|note| note.contains("MISS is not absence"))
        );
    }

    #[test]
    fn find_truncates_to_the_limit_and_flags_the_remainder() {
        let fixture = new_database(false, None);
        let page = index_of(&fixture)
            .find("bryophyta", None, false, 1)
            .expect("find");

        assert_eq!(page.matched, 2);
        assert_eq!(page.matches.len(), 1);
        assert!(page.truncated);
        assert!(page.notes.iter().any(|note| note.contains("raise 'limit'")));
    }

    #[test]
    fn find_reads_a_gzipped_sidecar_when_it_is_the_only_one() {
        let fixture = new_database(true, None);
        let result = index_of(&fixture)
            .find("mossy", None, false, 20)
            .expect("find");

        assert_eq!(result.matched, 1);
        assert_eq!(result.matches[0].name, "rsprox-1-rev227");
    }

    #[test]
    fn find_relocates_entries_whose_recorded_folder_has_moved() {
        let fixture = new_database(false, Some("/nonexistent/stale/path"));
        let result = index_of(&fixture)
            .find("mossy", None, false, 20)
            .expect("find");

        assert_eq!(result.matched, 1);
        let matched = &result.matches[0];
        assert!(Path::new(&matched.file).is_file(), "{}", matched.file);
        assert_eq!(matched.category, "bosses/bryophyta");
    }

    #[test]
    fn locate_finds_a_transcript_the_sidecar_never_indexed() {
        let fixture = new_database(false, None);
        let index = index_of(&fixture);

        // rsprox-3 is on disk but absent from fingerprints.json. Name reads
        // must still reach it, or any capture added without regenerating the
        // sidecar silently stops working.
        assert_eq!(
            index.locate("rsprox-3-rev227").expect("locate"),
            Some(fixture.lair.join("rsprox-3-rev227.txt"))
        );
    }

    #[test]
    fn locate_resolves_by_name_with_or_without_extension() {
        let fixture = new_database(false, None);
        let index = index_of(&fixture);

        let bare = index.locate("rsprox-1-rev227").expect("locate");
        let suffixed = index.locate("rsprox-1-rev227.txt").expect("locate");
        assert_eq!(bare, Some(fixture.lair.join("rsprox-1-rev227.txt")));
        assert_eq!(bare, suffixed);
        assert_eq!(index.locate("rsprox-9-rev227").expect("locate"), None);
        assert_eq!(index.locate("latest").expect("locate"), None);
    }

    #[test]
    fn locate_without_a_database_is_unknown() {
        let index = RsproxIndex::new(Located::Fixed(None));
        assert_eq!(index.locate("rsprox-1-rev227").expect("locate"), None);
    }

    #[test]
    fn list_rolls_the_database_up_by_category() {
        let fixture = new_database(false, None);
        let (listing, _) = index_of(&fixture).list(None, None).expect("list");

        assert_eq!(listing.total_captures, 3);
        let categories: Vec<&str> = listing
            .categories
            .iter()
            .map(|stat| stat.category.as_str())
            .collect();
        assert_eq!(categories, vec!["bosses/bryophyta", "skills/farming"]);
        let lair = &listing.categories[0];
        assert_eq!(lair.captures, 2);
        assert_eq!(lair.min_ticks, 100);
        assert_eq!(lair.max_ticks, 3332);
        assert_eq!(lair.revisions, vec!["227.1".to_string()]);
    }

    #[test]
    fn list_caps_categories_and_reports_the_remainder() {
        let fixture = new_database(false, None);
        let (capped, notes) = index_of(&fixture).list(None, Some(1)).expect("list");

        assert_eq!(capped.categories.len(), 1);
        assert_eq!(capped.omitted, 1);
        // The header still counts everything, not just the page.
        assert_eq!(capped.total_captures, 3);
        assert!(notes.iter().any(|note| note.contains("raise 'limit'")));
    }

    #[test]
    fn list_drills_into_a_category_by_folder_prefix() {
        let fixture = new_database(false, None);
        let (listing, _) = index_of(&fixture).list(Some("bosses"), None).expect("list");

        assert_eq!(listing.category.as_deref(), Some("bosses"));
        assert_eq!(listing.total_captures, 2);
        // Longest session first, so a limit surfaces substance rather than a
        // lexicographic slice.
        let names: Vec<&str> = listing
            .captures
            .iter()
            .map(|info| info.name.as_str())
            .collect();
        assert_eq!(names, vec!["rsprox-1-rev227", "rsprox-4-rev227"]);
        let info = &listing.captures[0];
        assert_eq!(info.category, "bosses/bryophyta");
        assert_eq!(info.version.as_deref(), Some("227.1"));
        assert_eq!(info.ticks, 3332);
    }

    #[test]
    fn list_reports_nothing_for_an_unknown_category() {
        let fixture = new_database(false, None);
        let (listing, notes) = index_of(&fixture).list(Some("quests"), None).expect("list");

        assert_eq!(listing.total_captures, 0);
        assert!(listing.captures.is_empty());
        assert!(
            notes
                .iter()
                .any(|note| note.contains("No category starts with 'quests'"))
        );
    }

    #[test]
    fn list_derives_categories_when_the_recorded_root_moved() {
        // The recorded `dir` is absolute under a sibling base that shares the
        // database's trailing folders but was never the database root — the
        // junction/different-drive layout that used to print absolute paths
        // as category names.
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("sorted").join("by-activity");
        let raids = root.join("leagues-v").join("raids");
        std::fs::create_dir_all(&raids).expect("raids");
        std::fs::write(raids.join("rsprox-1-rev227.txt"), "transcript").expect("transcript");
        let recorded = dir
            .path()
            .join("other-base")
            .join("sorted")
            .join("by-activity")
            .join("leagues-v")
            .join("raids");
        let document = json!([{
            "file": "rsprox-1-rev227.txt",
            "dir": recorded.to_string_lossy(),
            "size": 2048,
            "ticks": 900,
            "header": ["version: 227.1"],
            "npcs": {"vorkath": 12},
        }]);
        std::fs::write(
            root.join("fingerprints.json"),
            serde_json::to_string_pretty(&document).expect("serialize"),
        )
        .expect("sidecar");
        let index = RsproxIndex::new(Located::Fixed(Some(root)));

        let (rollup, _) = index.list(None, None).expect("rollup");
        let categories: Vec<&str> = rollup
            .categories
            .iter()
            .map(|stat| stat.category.as_str())
            .collect();
        assert_eq!(categories, vec!["leagues-v/raids"]);

        // Category filters work either way: `/` or `\`.
        for filter in ["leagues-v/raids", r"leagues-v\raids", "leagues-v"] {
            let (drill, _) = index.list(Some(filter), None).expect("drill");
            assert_eq!(drill.total_captures, 1, "{filter}");
            assert_eq!(drill.captures[0].category, "leagues-v/raids", "{filter}");
        }
    }

    #[test]
    fn category_roots_handles_backslash_dirs() {
        let roots = CategoryRoots::new(Path::new("C:/data/sorted/by-activity"));
        assert_eq!(
            roots.category_dir("D:\\data\\sorted\\by-activity\\leagues-v\\raids"),
            "leagues-v/raids"
        );
        assert_eq!(roots.category_dir("C:/data/sorted/by-activity"), ".");
    }

    #[test]
    fn database_reports_ready_and_missing_sidecars() {
        let fixture = new_database(false, None);
        let ready = index_of(&fixture).database();
        assert!(matches!(ready, Database::Ready), "{ready:?}");

        let empty = TempDir::new().expect("tempdir");
        let missing = RsproxIndex::new(Located::Fixed(Some(empty.path().to_path_buf()))).database();
        let Database::Unavailable { reason } = missing else {
            panic!("expected unavailable");
        };
        assert!(reason.contains("fingerprints.json"), "{reason}");

        let absent = RsproxIndex::new(Located::Fixed(None)).database();
        let Database::Unavailable { reason } = absent else {
            panic!("expected unavailable");
        };
        assert!(reason.contains("RSPROX_DB"), "{reason}");
    }

    #[test]
    fn capture_name_pattern_matches_kotlin() {
        assert!(is_capture_name("rsprox-1-rev227.txt"));
        assert!(is_capture_name("rsprox-569-rev227.txt"));
        assert!(!is_capture_name("Locations.txt"));
        assert!(!is_capture_name("rsprox-rev227.txt"));
        assert!(!is_capture_name("rsprox-1-rev.txt"));
        assert!(!is_capture_name("rsprox-1-rev227.bin"));
    }
}
