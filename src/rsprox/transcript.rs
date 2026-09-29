//! Single-capture work over RSProx transcripts: capture discovery and
//! resolution, whole-file parsing for search and the live listing, and
//! streaming line/tick reads that work on transcripts of any size.

use std::{
    collections::HashMap,
    fs::File,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    time::SystemTime,
};

use anyhow::{Context, Result, bail};

use super::index::{absolutize, walk_files};
use super::{
    LiveCapture, LiveListing, PacketCount, Rsprox, RsproxReadOutput, RsproxSearchOutput,
    RsproxTicksOutput, SearchParams, contains_folded, describe_size, format_timestamp,
};

/// Transcripts over this size are refused by packet-level tools (search, the
/// live half of the list), which hold the whole entry graph; line-level
/// reads stream any size.
pub(crate) const MAX_CAPTURE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_READ_SPAN: usize = 400;
/// Packet entries rendered for live-list summaries, most frequent first.
const TOP_PACKETS_IN_LIST: usize = 8;
/// Chars per rendered packet block before truncation.
const ENTRY_MAX_CHARS: usize = 700;
/// Chars per context one-liner before truncation.
const ONELINE_MAX_CHARS: usize = 200;
/// Live listing and binary discovery walk depth (`binary/<game>/<capture>`).
const LIST_WALK_DEPTH: usize = 3;
/// Java `BufferedReader` buffer size; also a good streaming chunk here.
const STREAM_CAPACITY: usize = 8192;

/// One `.txt` transcript (or `.bin` recording) under `<home>/binary`.
#[derive(Debug, Clone)]
pub(crate) struct Capture {
    pub name: String,
    pub file: PathBuf,
    pub mtime: SystemTime,
    pub mtime_millis: i64,
    pub size_bytes: u64,
}

impl Capture {
    fn stat(name: String, file: PathBuf) -> Result<Self> {
        let metadata = file
            .metadata()
            .with_context(|| format!("cannot stat capture '{}'", file.display()))?;
        let mtime = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        Ok(Self {
            name,
            file,
            mtime,
            mtime_millis: mtime
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
                .unwrap_or(0),
            size_bytes: metadata.len(),
        })
    }
}

/// One `[packet]` entry: its 1-based header line, name, trailing inline
/// text, and nested body lines.
#[derive(Debug, Clone)]
struct PacketEntry {
    tick: i64,
    line: usize,
    name: String,
    inline: String,
    body: Vec<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct ParsedCapture {
    capture: Capture,
    version: Option<String>,
    world: Option<String>,
    entries: Vec<PacketEntry>,
    /// Packet name -> count, most frequent first.
    packet_counts: Vec<(String, usize)>,
}

/// Bounded LRU of parsed transcripts keyed by absolute path. A parsed
/// capture costs several times its file size in entry objects, and
/// name-based resolution makes "find, then search each hit" the normal flow
/// across thousands of captures; retaining every one visited would exhaust
/// memory `require_loadable` protects.
#[derive(Debug, Default)]
pub(crate) struct ParsedCache {
    entries: Vec<(String, CachedParse)>,
}

#[derive(Debug, Clone)]
struct CachedParse {
    mtime: SystemTime,
    size_bytes: u64,
    parsed: ParsedCapture,
}

impl ParsedCache {
    const CAPACITY: usize = 3;

    fn get(&mut self, key: &str, capture: &Capture) -> Option<ParsedCapture> {
        let position = self.entries.iter().position(|(k, _)| k == key)?;
        let (_, cached) = self.entries.remove(position);
        // Re-parse when the file grew: a matching mtime+size means the bytes
        // on disk are the ones parsed.
        if cached.mtime == capture.mtime && cached.size_bytes == capture.size_bytes {
            let parsed = cached.parsed.clone();
            self.entries.push((key.to_string(), cached));
            Some(parsed)
        } else {
            None
        }
    }

    fn insert(&mut self, key: String, capture: &Capture, parsed: ParsedCapture) {
        if self.entries.iter().any(|(k, _)| k == &key) {
            self.entries.retain(|(k, _)| k != &key);
        }
        self.entries.push((
            key,
            CachedParse {
                mtime: capture.mtime,
                size_bytes: capture.size_bytes,
                parsed,
            },
        ));
        while self.entries.len() > Self::CAPACITY {
            self.entries.remove(0);
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn remove(&mut self, key: &str) {
        self.entries.retain(|(k, _)| k != key);
    }
}

/// Live captures under `<home>/binary`, newest first — the `source=live`
/// half of the listing.
pub(crate) fn live_listing(tool: &Rsprox) -> Result<LiveListing> {
    let binary_dir = tool.binary_dir.clone();
    let mut captures = Vec::new();
    for capture in list_captures(&binary_dir, "txt") {
        if capture.size_bytes > tool.max_capture_bytes {
            captures.push(LiveCapture {
                name: capture.name.clone(),
                file: capture.file.to_string_lossy().into_owned(),
                modified: format_timestamp(capture.mtime_millis),
                size_bytes: capture.size_bytes,
                size: describe_size(capture.size_bytes),
                too_large: true,
                note: Some(format!(
                    "Over the {} packet-graph limit; read it with rsprox_read or rsprox_ticks.",
                    describe_size(tool.max_capture_bytes),
                )),
                version: None,
                world: None,
                first_tick: None,
                last_tick: None,
                top_packets: Vec::new(),
                packets: 0,
            });
        } else {
            let parsed = parse_cached(tool, &capture)?;
            captures.push(describe_parsed(&parsed));
        }
    }
    Ok(LiveListing {
        binary_dir: binary_dir.to_string_lossy().into_owned(),
        captures,
    })
}

fn describe_parsed(parsed: &ParsedCapture) -> LiveCapture {
    let mut ticks: Vec<i64> = parsed
        .entries
        .iter()
        .map(|entry| entry.tick)
        .filter(|tick| *tick >= 0)
        .collect();
    // Ticks are collected in transcript order, like Kotlin's
    // `first()`/`last()` over the filtered sequence.
    let (first_tick, last_tick) = match (ticks.first(), ticks.last()) {
        (Some(first), Some(last)) => (Some(*first), Some(*last)),
        _ => (None, None),
    };
    ticks.sort_unstable();
    LiveCapture {
        name: parsed.capture.name.clone(),
        file: parsed.capture.file.to_string_lossy().into_owned(),
        modified: format_timestamp(parsed.capture.mtime_millis),
        size_bytes: parsed.capture.size_bytes,
        size: describe_size(parsed.capture.size_bytes),
        too_large: false,
        note: None,
        version: parsed.version.clone(),
        world: parsed.world.clone(),
        first_tick,
        last_tick,
        top_packets: parsed
            .packet_counts
            .iter()
            .take(TOP_PACKETS_IN_LIST)
            .map(|(name, count)| PacketCount {
                name: name.clone(),
                count: *count,
            })
            .collect(),
        packets: parsed.entries.len(),
    }
}

/// Searches one capture's packets by name, free text, and tick range.
pub(crate) fn search(tool: &Rsprox, params: SearchParams) -> Result<RsproxSearchOutput> {
    let SearchParams {
        capture,
        packet,
        query,
        tick_min,
        tick_max,
        limit,
        offset,
        context,
    } = params;
    let context = context.clamp(0, 10) as usize;
    let limit = limit.clamp(1, 100) as usize;
    let offset = offset.max(0) as usize;

    if packet.as_deref().is_some_and(|p| p.trim().is_empty()) {
        // `packet=""` with no real names behaves like no filter, matching
        // the Kotlin split-then-null split for blank strings.
    }
    let packet_names: Option<Vec<String>> = packet.as_deref().and_then(|packet| {
        let names: Vec<String> = packet
            .split(',')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(fold_lower)
            .collect();
        if names.is_empty() { None } else { Some(names) }
    });
    // `query` matches raw here; the normalized form drives matching.
    let normalized_query = query
        .as_deref()
        .map(str::trim)
        .filter(|q| !q.is_empty())
        .map(fold_lower);
    if packet_names.is_none()
        && normalized_query.is_none()
        && tick_min.is_none()
        && tick_max.is_none()
    {
        bail!(
            "Provide at least one filter: 'packet', 'query', 'tick_min' or 'tick_max'. Run rsprox_list to see which packet names exist."
        );
    }

    let resolved = resolve_capture(tool, capture.as_deref())?;
    let parsed = parse_cached(tool, &resolved)?;
    let query_blob;
    let needle = match &normalized_query {
        Some(needle) => {
            query_blob = needle.clone();
            Some(query_blob.as_str())
        }
        None => None,
    };

    let mut matched_indices = Vec::new();
    for (index, entry) in parsed.entries.iter().enumerate() {
        if packet_names
            .as_ref()
            .is_some_and(|names| !names.iter().any(|name| fold_lower(&entry.name) == *name))
        {
            continue;
        }
        if tick_min.is_some_and(|min| entry.tick < min) {
            continue;
        }
        if tick_max.is_some_and(|max| entry.tick > max) {
            continue;
        }
        if needle.is_some_and(|needle| !entry_blob_contains(entry, needle)) {
            continue;
        }
        matched_indices.push(index);
    }

    let total_matches = matched_indices.len();
    let page: Vec<usize> = matched_indices
        .into_iter()
        .skip(offset)
        .take(limit)
        .collect();
    let shown_matches = page.len();
    let blocks = render_with_context(&parsed.entries, &page, context);
    let filters = describe_filters(
        packet_names.as_deref(),
        query.as_deref(),
        tick_min,
        tick_max,
    );
    let truncated = total_matches > offset + shown_matches;
    let hint = if truncated {
        "More matches remain; page with a higher offset.".to_string()
    } else {
        "Use rsprox_read with the L<n> line numbers for verbatim context.".to_string()
    };

    Ok(RsproxSearchOutput {
        capture: resolved.name,
        filters,
        total_matches,
        shown_matches,
        offset,
        truncated,
        blocks,
        hint,
    })
}

/// Reads a raw line range (1-based, inclusive) verbatim, with line numbers.
pub(crate) fn read(
    tool: &Rsprox,
    capture: Option<&str>,
    start_line: i64,
    end_line: i64,
) -> Result<RsproxReadOutput> {
    if start_line < 1 {
        bail!("start_line={start_line} out of range; lines are 1-based");
    }
    if end_line < start_line {
        bail!("end_line={end_line} is before start_line={start_line}");
    }
    let resolved = resolve_capture(tool, capture)?;

    let window = read_window(&resolved.file, start_line as usize, end_line as usize)?;
    if (start_line as usize) > window.total_lines {
        bail!(
            "start_line={start_line} out of range 1..{}",
            window.total_lines
        );
    }

    // Clamp before the span check: an open-ended end_line still returns what
    // exists rather than being refused for the length it asked for.
    let clamped_end = (end_line as usize).min(window.total_lines);
    let span = clamped_end - start_line as usize + 1;
    if span > MAX_READ_SPAN {
        bail!("Refusing to read {span} lines; keep spans <= {MAX_READ_SPAN}");
    }

    Ok(RsproxReadOutput {
        capture: resolved.name,
        file: resolved.file.to_string_lossy().into_owned(),
        start_line: start_line as usize,
        end_line: clamped_end,
        lines: window
            .lines
            .iter()
            .enumerate()
            .map(|(offset, text)| format!("L{} {text}", start_line as usize + offset))
            .collect(),
    })
}

/// Reads whole client-cycle tick blocks verbatim (tick header plus every
/// packet in the block), for `tick` through `end_tick` inclusive.
pub(crate) fn ticks(
    tool: &Rsprox,
    capture: Option<&str>,
    tick: i64,
    end_tick: Option<i64>,
) -> Result<RsproxTicksOutput> {
    if tick < 0 {
        bail!("tick must be >= 0.");
    }
    let last_tick = end_tick.unwrap_or(tick);
    if last_tick < tick {
        bail!(
            "end_tick={} is before tick={tick}.",
            end_tick.unwrap_or(tick)
        );
    }
    let resolved = resolve_capture(tool, capture)?;

    // Streamed: only the tick headers and the requested window are ever
    // needed, so a 300 MB database recording stays readable instead of being
    // refused outright.
    let mut block_starts: Vec<(i64, usize)> = Vec::new();
    let mut total_lines = 0usize;
    open_lines(&resolved.file, |raw| {
        total_lines += 1;
        if let Some(number) = match_tick_line(&raw) {
            block_starts.push((number, total_lines));
        }
        Ok(true)
    })?;

    let present: Vec<(i64, usize)> = block_starts
        .iter()
        .copied()
        .filter(|(number, _)| *number >= tick && *number <= last_tick)
        .collect();
    if present.is_empty() {
        let hint = if block_starts.is_empty() {
            "the transcript has no cycle blocks".to_string()
        } else {
            let min = block_starts
                .iter()
                .map(|(number, _)| *number)
                .min()
                .unwrap_or(0);
            let max = block_starts
                .iter()
                .map(|(number, _)| *number)
                .max()
                .unwrap_or(0);
            format!("available ticks span {min}..{max}")
        };
        bail!("No cycle blocks for ticks {tick}..{last_tick} ({hint}).");
    }

    let first_line = present.first().map(|(_, line)| *line).unwrap_or(0);
    let last_line = {
        let start = present.last().map(|(_, line)| *line).unwrap_or(0);
        let next = block_starts.iter().find(|(_, line)| *line > start);
        next.map(|(_, line)| line - 1).unwrap_or(total_lines)
    };
    let truncated = last_line.saturating_sub(first_line) + 1 > MAX_READ_SPAN;
    let clamped_last = if truncated {
        first_line + MAX_READ_SPAN - 1
    } else {
        last_line
    };

    let present_set: std::collections::HashSet<i64> =
        present.iter().map(|(number, _)| *number).collect();
    let mut missing = Vec::new();
    let mut number = tick;
    while number <= last_tick {
        if !present_set.contains(&number) {
            missing.push(number);
        }
        if number == last_tick {
            break;
        }
        number += 1;
    }

    let body = read_window(&resolved.file, first_line, clamped_last)?;
    let lines: Vec<String> = body
        .lines
        .iter()
        .enumerate()
        .map(|(offset, text)| format!("L{} {text}", first_line + offset))
        .collect();
    let mut notes = Vec::new();
    if !missing.is_empty() {
        let missing_text = missing
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(",");
        notes.push(format!("Note: no packets in tick(s) {missing_text}."));
    }
    if truncated {
        notes.push(format!(
            "Truncated at {MAX_READ_SPAN} lines; narrow the tick range or use rsprox_read."
        ));
    }

    Ok(RsproxTicksOutput {
        capture: resolved.name,
        file: resolved.file.to_string_lossy().into_owned(),
        tick,
        end_tick: last_tick,
        first_line,
        last_line,
        missing_ticks: missing,
        truncated,
        lines,
        notes,
    })
}

/// Captures under `<binary_dir>`, newest first (flat or nested one level).
pub(crate) fn list_captures(binary_dir: &Path, extension: &str) -> Vec<Capture> {
    let mut captures: Vec<Capture> = walk_files(binary_dir, LIST_WALK_DEPTH, |path| {
        path.extension()
            .is_some_and(|ext| ext.to_string_lossy() == *extension)
    })
    .into_iter()
    .filter_map(|path| {
        let name = path
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())?;
        Capture::stat(name, path).ok()
    })
    .collect();
    // Newest first; ties break by name for determinism.
    captures.sort_by(|a, b| b.mtime.cmp(&a.mtime).then_with(|| a.name.cmp(&b.name)));
    captures
}

/// Resolves a capture argument: direct path first, then live captures under
/// the rsprox home (which win), then the sorted database as a fallback.
pub(crate) fn resolve_capture(tool: &Rsprox, name: Option<&str>) -> Result<Capture> {
    if let Some(capture) = resolve_path_arg(name, "txt")? {
        return Ok(capture);
    }

    // Live captures under the rsprox home win; the sorted database is only
    // a fallback, so an active session is never shadowed by an archived
    // recording of the same name.
    let local = list_captures(&tool.binary_dir, "txt");
    if let Some(name) = name
        && wants_index(name, &local)
        && let Some(capture) = resolve_indexed(tool, name)?
    {
        return Ok(capture);
    }
    resolve_named(name, local, &tool.binary_dir, "captures")
}

/// The database is consulted only for a plain name that matches nothing
/// locally. An argument carrying a path separator already had its chance as
/// a direct path; retrying it here would walk the whole database to look up
/// a file that is simply not there.
fn wants_index(name: &str, local: &[Capture]) -> bool {
    if name.trim().is_empty() || name.contains('/') || name.contains('\\') {
        return false;
    }
    !local
        .iter()
        .any(|capture| contains_folded(&capture.name, name))
}

fn resolve_indexed(tool: &Rsprox, name: &str) -> Result<Option<Capture>> {
    let Some(file) = tool.index.locate(name)? else {
        return Ok(None);
    };
    let capture_name = file
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| name.to_string());
    let capture_name = capture_name
        .strip_suffix(".txt")
        .unwrap_or(&capture_name)
        .to_string();
    Ok(Some(Capture::stat(capture_name, file)?))
}

/// Resolves a tool argument that is a direct file path — absolute, or
/// relative to the process working directory — instead of a capture name: a
/// `.<extension>` file anywhere on disk, or (for transcript lookups) a
/// `.bin` whose sibling `.txt` transcript already exists. Returns `None` for
/// plain capture names (`latest`, substrings, non-existent paths) so callers
/// fall back to name matching under the rsprox home.
pub(crate) fn resolve_path_arg(name: Option<&str>, extension: &str) -> Result<Option<Capture>> {
    let Some(name) = name
        .filter(|name| !name.trim().is_empty())
        .filter(|name| !name.eq_ignore_ascii_case("latest"))
    else {
        return Ok(None);
    };
    let candidate = Path::new(name);
    if !candidate.is_file() {
        return Ok(None);
    }
    let Some(file_name) = candidate
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
    else {
        return Ok(None);
    };
    if file_name.ends_with(&format!(".{extension}")) {
        let capture_name = file_name
            .strip_suffix(&format!(".{extension}"))
            .unwrap_or(&file_name)
            .to_string();
        return Ok(Some(Capture::stat(capture_name, candidate.to_path_buf())?));
    }
    if extension == "txt" && file_name.ends_with(".bin") {
        let stem = file_name.strip_suffix(".bin").unwrap_or(&file_name);
        let txt = candidate.with_file_name(format!("{stem}.txt"));
        if txt.is_file() {
            return Ok(Some(Capture::stat(stem.to_string(), txt)?));
        }
    }
    Ok(None)
}

pub(crate) fn resolve_named(
    name: Option<&str>,
    candidates: Vec<Capture>,
    binary_dir: &Path,
    noun: &str,
) -> Result<Capture> {
    if candidates.is_empty() {
        bail!(
            "No RSProx {noun} found under '{}'. Set RSPROX_HOME (or --rsprox-home) or record a session through RSProx first.",
            binary_dir.display()
        );
    }
    if name.is_none_or(|name| name.trim().is_empty() || name.eq_ignore_ascii_case("latest")) {
        return Ok(candidates.into_iter().next().expect("non-empty"));
    }
    let name = name.expect("checked");
    if let Some(exact) = candidates
        .iter()
        .find(|capture| capture.name.eq_ignore_ascii_case(name))
    {
        return Ok(exact.clone());
    }
    let substring: Vec<&Capture> = candidates
        .iter()
        .filter(|capture| contains_folded(&capture.name, name))
        .collect();
    match substring.len() {
        1 => Ok(substring[0].clone()),
        0 => {
            let available = candidates
                .iter()
                .map(|capture| capture.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            bail!("No {noun} matching '{name}'. Available: {available}")
        }
        _ => {
            let matched = substring
                .iter()
                .map(|capture| capture.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            bail!("'{name}' is ambiguous; it matches {matched}. Use the full name or 'latest'.")
        }
    }
}

/// Lines and the total line count, like Kotlin's `LineWindow`.
struct LineWindow {
    lines: Vec<String>,
    total_lines: usize,
}

/// Reads a 1-based inclusive line window without materializing the file.
/// Every caller wants at most [`MAX_READ_SPAN`] lines, so streaming keeps a
/// multi-hundred-MB database recording readable rather than refused — only
/// [`parse_cached`], which must hold the whole entry graph, needs the
/// packet-level size limit.
///
/// `total_lines` only ever matters when EOF came first, so reading 2 lines
/// out of a 300 MB transcript costs 2 lines, not 300 MB.
fn read_window(file: &Path, from: usize, to: usize) -> Result<LineWindow> {
    let mut window = Vec::new();
    let mut total = 0usize;
    open_lines(file, |raw| {
        if total >= to {
            return Ok(false);
        }
        total += 1;
        if total >= from && window.len() < MAX_READ_SPAN {
            window.push(String::from_utf8_lossy(&raw).into_owned());
        }
        Ok(true)
    })?;
    Ok(LineWindow {
        lines: window,
        total_lines: total,
    })
}

/// Rejects transcripts too large to hold in memory. Only packet-level work
/// needs this; line-level reads stream and stay available at any size.
fn require_loadable(capture: &Capture, max_capture_bytes: u64) -> Result<()> {
    if capture.size_bytes <= max_capture_bytes {
        return Ok(());
    }
    bail!(
        "Capture '{}' is {}, over the {} limit for packet-level tools. Use rsprox_read or rsprox_ticks, which stream any size, or pick a shorter recording.",
        capture.name,
        describe_size(capture.size_bytes),
        describe_size(max_capture_bytes),
    );
}

fn parse_cached(tool: &Rsprox, capture: &Capture) -> Result<ParsedCapture> {
    require_loadable(capture, tool.max_capture_bytes)?;
    let key = absolutize(&capture.file).to_string_lossy().into_owned();
    if let Ok(mut cache) = tool.parsed.lock()
        && let Some(parsed) = cache.get(&key, capture)
    {
        return Ok(parsed);
    }
    let parsed = parse(capture)?;
    if let Ok(mut cache) = tool.parsed.lock() {
        cache.insert(key, capture, parsed.clone());
    }
    Ok(parsed)
}

fn parse(capture: &Capture) -> Result<ParsedCapture> {
    let mut header = Vec::new();
    let mut entries: Vec<PacketEntry> = Vec::new();
    let mut tick: i64 = -1;
    let mut builder: Option<PacketBuilder> = None;
    let mut line_count = 0usize;

    open_lines(&capture.file, |raw| {
        line_count += 1;
        let text = String::from_utf8_lossy(&raw).into_owned();
        match classify_line(text.as_str()) {
            LineKind::Entry { name, inline } => {
                if let Some(builder) = builder.take() {
                    entries.push(builder.build());
                }
                builder = Some(PacketBuilder {
                    tick,
                    line: line_count,
                    name,
                    inline,
                    body: Vec::new(),
                });
            }
            LineKind::Tick(number) => {
                if let Some(builder) = builder.take() {
                    entries.push(builder.build());
                }
                builder = None;
                tick = number;
            }
            LineKind::Other => {
                if let Some(builder) = builder.as_mut() {
                    if !text.trim().is_empty() {
                        builder.body.push(text);
                    }
                } else if !text.trim().is_empty() && !text.starts_with("---") {
                    header.push(text);
                }
            }
        }
        Ok(true)
    })?;

    if let Some(builder) = builder.take() {
        entries.push(builder.build());
    }

    let mut counts: HashMap<&str, usize> = HashMap::new();
    for entry in &entries {
        *counts.entry(entry.name.as_str()).or_default() += 1;
    }
    let mut packet_counts: Vec<(String, usize)> = counts
        .into_iter()
        .map(|(name, count)| (name.to_string(), count))
        .collect();
    packet_counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let version = header.iter().find_map(|line| {
        line.strip_prefix("version:")
            .map(str::trim)
            .filter(|version| !version.is_empty())
            .map(str::to_string)
    });
    let world = header.iter().find_map(|line| parse_world(line));

    Ok(ParsedCapture {
        capture: capture.clone(),
        version,
        world,
        entries,
        packet_counts,
    })
}

/// Streaming summary of one transcript — header facts and packet counts —
/// without building the entry graph. Used after conversion, so a freshly
/// transcribed session stays summarizable even above the packet-level size
/// limit.
#[derive(Debug, Clone, Default)]
pub(crate) struct TranscriptSummary {
    pub version: Option<String>,
    pub world: Option<String>,
    pub packets: usize,
    pub lines: usize,
}

pub(crate) fn summarize_transcript(file: &Path) -> Result<TranscriptSummary> {
    let mut header: Vec<String> = Vec::new();
    let mut in_entry = false;
    let mut packets = 0usize;
    let mut lines = 0usize;
    open_lines(file, |raw| {
        lines += 1;
        let text = String::from_utf8_lossy(&raw);
        match classify_line(&text) {
            LineKind::Entry { .. } => {
                packets += 1;
                in_entry = true;
            }
            LineKind::Tick(_) => {
                in_entry = false;
            }
            LineKind::Other => {
                if !in_entry && !text.trim().is_empty() && !text.starts_with("---") {
                    header.push(text.into_owned());
                }
            }
        }
        Ok(true)
    })?;
    let version = header.iter().find_map(|line| {
        line.strip_prefix("version:")
            .map(str::trim)
            .filter(|version| !version.is_empty())
            .map(str::to_string)
    });
    Ok(TranscriptSummary {
        version,
        world: header.iter().find_map(|line| parse_world(line)),
        packets,
        lines,
    })
}

/// `world: 308, host: …` — the first comma-delimited value, if non-blank.
fn parse_world(line: &str) -> Option<String> {
    let rest = line.strip_prefix("world:")?.trim();
    if rest.is_empty() || rest.starts_with(',') {
        return None;
    }
    match rest.find(',') {
        Some(index) => {
            let world = rest[..index].trim();
            if world.is_empty() {
                None
            } else {
                Some(world.to_string())
            }
        }
        None => Some(rest.to_string()),
    }
}

struct PacketBuilder {
    tick: i64,
    line: usize,
    name: String,
    inline: String,
    body: Vec<String>,
}

impl PacketBuilder {
    fn build(self) -> PacketEntry {
        PacketEntry {
            tick: self.tick,
            line: self.line,
            name: self.name,
            inline: self.inline,
            body: self.body,
        }
    }
}

enum LineKind {
    Entry { name: String, inline: String },
    Tick(i64),
    Other,
}

/// Classifies one line: `[<digits>]` is a tick header, four spaces plus
/// `[name]` is a packet entry. Everything else is body/header text — note
/// nested body lines carry deeper indentation, so they never match the
/// entry pattern.
fn classify_line(line: &str) -> LineKind {
    if let Some(number) = match_tick_line(line.as_bytes()) {
        return LineKind::Tick(number);
    }
    if let Some(rest) = line.strip_prefix("    [")
        && let Some(end) = rest.find(']')
    {
        let name = rest[..end].to_string();
        let inline = rest[end + 1..]
            .strip_prefix(' ')
            .unwrap_or(&rest[end + 1..])
            .trim()
            .to_string();
        return LineKind::Entry { name, inline };
    }
    LineKind::Other
}

/// Matches a whole line shaped `[<digits>]`, like Kotlin's
/// `"""\[(\d+)]""".matchEntire`. Rejects empty brackets, non-digits, and
/// overflow; Java's `\d` is ASCII-only.
fn match_tick_line(line: &[u8]) -> Option<i64> {
    if line.len() < 3 || line[0] != b'[' || line[line.len() - 1] != b']' {
        return None;
    }
    let digits = &line[1..line.len() - 1];
    if digits.is_empty() || !digits.iter().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    if digits.len() > 18 {
        return None;
    }
    let mut number: i64 = 0;
    for byte in digits {
        number = number
            .checked_mul(10)?
            .checked_add(i64::from(byte - b'0'))?;
    }
    Some(number)
}

fn entry_search_blob(entry: &PacketEntry) -> String {
    let mut blob = String::with_capacity(entry.name.len() + entry.inline.len() + 1);
    blob.push_str(&entry.name);
    blob.push(' ');
    blob.push_str(&entry.inline);
    for line in &entry.body {
        blob.push(' ');
        blob.push_str(line);
    }
    fold_lower(&blob)
}
fn entry_blob_contains(entry: &PacketEntry, needle: &str) -> bool {
    // The folded blob is built per entry; matching stays a plain substring
    // check.
    entry_search_blob(entry).contains(needle)
}

/// Renders matched entries in full plus `context` neighbouring entries as
/// one-liners.
fn render_with_context(all: &[PacketEntry], matches: &[usize], context: usize) -> Vec<String> {
    if matches.is_empty() {
        return Vec::new();
    }
    let match_lines: std::collections::HashSet<usize> =
        matches.iter().map(|&index| all[index].line).collect();
    let mut rendered = Vec::new();
    let mut last_rendered: i64 = -1;
    for &match_index in matches {
        let from = (match_index.saturating_sub(context) as i64)
            .max(last_rendered + 1)
            .max(0) as usize;
        let to = (match_index + context).min(all.len().saturating_sub(1));
        if from > to {
            continue;
        }
        for entry in &all[from..=to] {
            if match_lines.contains(&entry.line) {
                rendered.push(render_full(entry));
            } else {
                rendered.push(render_one_liner(entry));
            }
        }
        last_rendered = to as i64;
    }
    rendered
}

fn render_full(entry: &PacketEntry) -> String {
    let mut text = header_line(entry);
    for line in &entry.body {
        text.push('\n');
        text.push_str(line);
    }
    let text = text.trim_end().to_string();
    if text.len() > ENTRY_MAX_CHARS {
        format!("{} …", &text[..ENTRY_MAX_CHARS])
    } else {
        text
    }
}

fn render_one_liner(entry: &PacketEntry) -> String {
    let mut text = header_line(entry);
    if !entry.body.is_empty() {
        text.push_str(&format!(" (+{} body lines)", entry.body.len()));
    }
    if text.len() > ONELINE_MAX_CHARS {
        format!("{} …", &text[..ONELINE_MAX_CHARS])
    } else {
        text
    }
}

fn header_line(entry: &PacketEntry) -> String {
    let tick_text = if entry.tick >= 0 {
        format!("t{}", entry.tick)
    } else {
        "t?".to_string()
    };
    let inline = if entry.inline.trim().is_empty() {
        String::new()
    } else {
        format!(" {}", entry.inline)
    };
    format!("L{} [{tick_text}] [{}]{inline}", entry.line, entry.name)
}

fn describe_filters(
    packet_names: Option<&[String]>,
    query: Option<&str>,
    tick_min: Option<i64>,
    tick_max: Option<i64>,
) -> String {
    let mut parts = Vec::new();
    if let Some(names) = packet_names {
        parts.push(format!("packet={}", names.join(",")));
    }
    if let Some(query) = query {
        parts.push(format!("query='{query}'"));
    }
    if tick_min.is_some() || tick_max.is_some() {
        let min = tick_min
            .map(|tick| tick.to_string())
            .unwrap_or_else(|| "-inf".to_string());
        let max = tick_max
            .map(|tick| tick.to_string())
            .unwrap_or_else(|| "+inf".to_string());
        parts.push(format!("ticks={min}..{max}"));
    }
    let filters = parts.join(" ");
    if filters.is_empty() {
        "none".to_string()
    } else {
        filters
    }
}

fn fold_lower(text: &str) -> String {
    if text.is_ascii() {
        text.to_ascii_lowercase()
    } else {
        text.to_lowercase()
    }
}

/// Opens a transcript for streaming line reads with Java
/// `BufferedReader.readLine` semantics (`\n`, `\r\n` and lone `\r` all end
/// lines; no trailing empty line at EOF). The callback returns `false` to
/// stop early; raw bytes are lossy-decoded by the caller.
fn open_lines(file: &Path, mut visit: impl FnMut(Vec<u8>) -> Result<bool>) -> Result<()> {
    let handle = File::open(file).with_context(|| format!("cannot read '{}'", file.display()))?;
    let mut reader = JavaLines::new(BufReader::with_capacity(STREAM_CAPACITY, handle));
    while let Some(line) = reader
        .next_line()
        .with_context(|| format!("cannot read '{}'", file.display()))?
    {
        if !visit(line)? {
            break;
        }
    }
    Ok(())
}

/// Java-compatible line splitter over any `BufRead`.
pub(crate) struct JavaLines<R> {
    reader: R,
    line: Vec<u8>,
    /// A `\r` ended the previous line: a leading `\n` now is the pair's
    /// second half, not an empty line.
    skip_lf: bool,
}

impl<R: BufRead> JavaLines<R> {
    pub fn new(reader: R) -> Self {
        Self {
            reader,
            line: Vec::new(),
            skip_lf: false,
        }
    }

    /// Next line without its terminator, or `None` at EOF — Java
    /// `BufferedReader.readLine` semantics: `\n`, `\r` and `\r\n` all end a
    /// line, a split `\r\n` never yields a phantom empty line, and a
    pub fn next_line(&mut self) -> std::io::Result<Option<Vec<u8>>> {
        self.line.clear();
        loop {
            let chunk = self.reader.fill_buf()?;
            if chunk.is_empty() {
                if self.line.is_empty() {
                    // A trailing `\r` terminator yields no extra line — but
                    // `skip_lf` must reset so a later call still sees EOF.
                    self.skip_lf = false;
                    return Ok(None);
                }
                let mut line = Vec::new();
                std::mem::swap(&mut line, &mut self.line);
                return Ok(Some(line));
            }
            if self.skip_lf {
                self.skip_lf = false;
                if chunk[0] == b'\n' {
                    self.reader.consume(1);
                    continue;
                }
            }
            match chunk
                .iter()
                .position(|&byte| byte == b'\n' || byte == b'\r')
            {
                None => {
                    let len = chunk.len();
                    self.line.extend_from_slice(chunk);
                    self.reader.consume(len);
                }
                Some(position) => {
                    let terminator = chunk[position];
                    self.line.extend_from_slice(&chunk[..position]);
                    self.reader.consume(position + 1);
                    self.skip_lf = terminator == b'\r';
                    let mut line = Vec::new();
                    std::mem::swap(&mut line, &mut self.line);
                    return Ok(Some(line));
                }
            }
        }
    }
}

/// Removes a key from the parsed cache by absolute path.
pub(crate) fn evict_cached(tool: &Rsprox, file: &Path) {
    let key = absolutize(file).to_string_lossy().into_owned();
    if let Ok(mut cache) = tool.parsed.lock() {
        cache.remove(&key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rsprox::index::Located;
    use std::fs;
    use tempfile::TempDir;

    const TINY_LIMIT: u64 = 16;
    const MIXED_LIMIT: u64 = 100;

    const SAMPLE: &str = "------------------\nversion: 240.1\nworld: 308, host: oldschool8a.runescape.com, activity: Wilderness PK - Free\n-------------------\n[0]\n    [varp_small] id=tutorial (281), old=0, new=1\n    [varbit] id=busy (12393), old=0, new=1\n[1]\n    [varbit] id=flashside (3756), old=12, new=0\n    [npc_info_small_v6]\n        [add] npc=(index=1699, id=newbie_basics_instructor (3308), coord=(3095, 3107, 0)), spawnangle=south-east\n[10]\n    [if_opensub] com=chatbox:chatoverlay (162:566), id=mesoverlay (263), type=overlay\n    [runclientscript] id=mesoverlay (1974), types=[string], values=[\"hello\"]";

    struct Home {
        _dir: TempDir,
        path: PathBuf,
    }

    fn new_home() -> Home {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().to_path_buf();
        fs::create_dir_all(path.join("binary").join("Old School RuneScape")).expect("binary dir");
        Home { _dir: dir, path }
    }

    fn tool_for(home: &Home) -> Rsprox {
        Rsprox::with_parts(
            home.path.clone(),
            Located::Fixed(None),
            Located::Fixed(None),
            MAX_CAPTURE_BYTES,
        )
    }

    fn new_home_with_sample() -> Home {
        let home = new_home();
        write_capture(&home, "cap", SAMPLE);
        home
    }

    fn write_capture(home: &Home, name: &str, content: &str) -> PathBuf {
        let file = home
            .path
            .join("binary")
            .join("Old School RuneScape")
            .join(format!("{name}.txt"));
        fs::write(&file, content).expect("write capture");
        file
    }

    fn search_params(query: Option<&str>) -> SearchParams {
        SearchParams {
            tick_min: Some(0),
            query: query.map(str::to_string),
            limit: 100,
            ..SearchParams::default()
        }
    }

    #[test]
    fn list_reports_captures_with_header_and_packet_summary() {
        let home = new_home();
        let content = "------------------\nversion: 240.1\nclient type: 1\nworld: 308, host: oldschool8a.runescape.com, flags: 0, location: 1, activity: Wilderness PK - Free\nlocal player index: 1201\n-------------------\n[0]\n    [varp_small] id=tutorial (281), old=0, new=1\n    [npc_info_small_v6]\n        [add] npc=(index=1699, id=newbie_basics_instructor (3308), coord=(3095, 3107, 0)), spawnangle=south-east\n[1]\n    [varbit] id=busy (12393), old=0, new=1";
        write_capture(&home, "20260821T013635-abc123", content);

        let listing = tool_for(&home).live_listing().expect("listing");
        assert_eq!(listing.captures.len(), 1);
        let capture = &listing.captures[0];
        assert_eq!(capture.name, "20260821T013635-abc123");
        assert!(!capture.too_large);
        assert_eq!(capture.version.as_deref(), Some("240.1"));
        assert_eq!(capture.world.as_deref(), Some("308"));
        assert_eq!((capture.first_tick, capture.last_tick), (Some(0), Some(1)));
        assert!(
            capture
                .top_packets
                .iter()
                .any(|packet| packet.name == "npc_info_small_v6" && packet.count == 1)
        );
    }

    #[test]
    fn version_with_empty_value_stays_unknown() {
        let home = new_home();
        write_capture(
            &home,
            "cap",
            "version:   \n[0]\n    [varbit] id=busy (12393), old=0, new=1",
        );
        let listing = tool_for(&home).live_listing().expect("listing");
        assert_eq!(listing.captures[0].version, None);
    }

    #[test]
    fn world_parsing_matches_kotlin_edge_cases() {
        assert_eq!(parse_world("world: 308, host: x"), Some("308".to_string()));
        assert_eq!(parse_world("world: 359"), Some("359".to_string()));
        assert_eq!(parse_world("world:"), None);
        assert_eq!(parse_world("world:   "), None);
        assert_eq!(parse_world("world: , host: x"), None);
        assert_eq!(parse_world("version: 240.1"), None);
    }

    #[test]
    fn search_filters_by_packet_name_and_tick_range() {
        let home = new_home_with_sample();
        let tool = tool_for(&home);

        let varbits = tool
            .search(SearchParams {
                packet: Some("varbit".to_string()),
                limit: 10,
                ..SearchParams::default()
            })
            .expect("search");
        assert_eq!(varbits.total_matches, 2);
        assert!(
            varbits
                .blocks
                .iter()
                .all(|block| block.contains("[varbit]"))
        );

        let window = tool
            .search(SearchParams {
                tick_min: Some(10),
                tick_max: Some(10),
                limit: 10,
                ..SearchParams::default()
            })
            .expect("search");
        assert_eq!(window.total_matches, 2);
        assert!(
            window
                .blocks
                .iter()
                .any(|block| block.contains("L13") && block.contains("[if_opensub]"))
        );
    }

    #[test]
    fn search_matches_packet_names_case_insensitively() {
        let home = new_home_with_sample();
        let tool = tool_for(&home);
        let result = tool
            .search(SearchParams {
                packet: Some("VARBIT".to_string()),
                limit: 10,
                ..SearchParams::default()
            })
            .expect("search");
        assert_eq!(result.total_matches, 2);
    }

    #[test]
    fn search_query_matches_nested_body_lines() {
        let home = new_home_with_sample();
        let tool = tool_for(&home);

        let result = tool
            .search(search_params(Some("newbie_basics_instructor")))
            .expect("search");
        assert_eq!(result.total_matches, 1);
        let block = &result.blocks[0];
        assert!(block.starts_with("L10 [t1] [npc_info_small_v6]"), "{block}");
        assert!(block.contains("newbie_basics_instructor"));
    }

    #[test]
    fn search_pages_with_offset_and_reports_truncation() {
        let home = new_home_with_sample();
        let tool = tool_for(&home);

        let page = tool
            .search(SearchParams {
                packet: Some("varbit".to_string()),
                limit: 1,
                ..SearchParams::default()
            })
            .expect("search");
        assert_eq!(page.total_matches, 2);
        assert_eq!(page.shown_matches, 1);
        assert!(page.truncated);
        assert_eq!(page.offset, 0);
    }

    #[test]
    fn search_renders_context_one_liners_without_overlap() {
        let home = new_home_with_sample();
        let tool = tool_for(&home);
        let result = tool
            .search(SearchParams {
                packet: Some("varp_small,if_opensub".to_string()),
                limit: 10,
                context: 1,
                ..SearchParams::default()
            })
            .expect("search");
        assert_eq!(result.total_matches, 2);
        // Matches plus one context neighbour each; adjacent windows merge.
        assert!(result.blocks.len() >= 2);
        assert!(
            result
                .blocks
                .iter()
                .any(|block| block.contains("body lines") || block.contains("[varbit]"))
        );
    }

    #[test]
    fn search_requires_at_least_one_filter() {
        let home = new_home_with_sample();
        let tool = tool_for(&home);
        let error = tool.search(SearchParams::default()).expect_err("no filter");
        assert!(error.to_string().contains("at least one filter"), "{error}");
    }

    #[test]
    fn read_returns_numbered_verbatim_lines() {
        let home = new_home_with_sample();
        let tool = tool_for(&home);

        let output = tool.read(Some("cap"), 10, 11).expect("read");
        assert_eq!(output.start_line, 10);
        assert_eq!(output.end_line, 11);
        assert!(
            output.lines[0].starts_with("L10     [npc_info_small_v6]"),
            "{}",
            output.lines[0]
        );
        assert!(
            output.lines[1].contains("L11         [add] npc=(index=1699"),
            "{}",
            output.lines[1]
        );
    }
    #[test]
    fn read_validates_its_range() {
        let home = new_home_with_sample();
        let tool = tool_for(&home);
        assert!(tool.read(Some("cap"), 0, 3).is_err());
        assert!(tool.read(Some("cap"), 3, 2).is_err());
        let error = tool.read(Some("cap"), 999, 1000).expect_err("out of range");
        assert!(error.to_string().contains("out of range"), "{error}");
        write_capture(
            &home,
            "long",
            &"[0]\n    [varbit] id=busy (12393), old=0, new=1\n".repeat(300),
        );
        let error = tool.read(Some("long"), 1, 2000).expect_err("span");
        assert!(error.to_string().contains("keep spans <="), "{error}");
    }

    #[test]
    fn ambiguous_capture_names_are_rejected_with_candidates() {
        let home = new_home();
        write_capture(&home, "capture_alpha", SAMPLE);
        write_capture(&home, "capture_beta", SAMPLE);
        let tool = tool_for(&home);

        let error = tool
            .search(SearchParams {
                capture: Some("capture".to_string()),
                query: Some("x".to_string()),
                limit: 10,
                ..SearchParams::default()
            })
            .expect_err("ambiguous");
        let message = error.to_string();
        assert!(message.contains("ambiguous"), "{message}");
        assert!(message.contains("capture_alpha"), "{message}");
        assert!(message.contains("capture_beta"), "{message}");
    }

    #[test]
    fn unknown_capture_names_list_candidates() {
        let home = new_home_with_sample();
        let tool = tool_for(&home);
        let error = tool.read(Some("nope"), 1, 2).expect_err("unknown");
        let message = error.to_string();
        assert!(message.contains("No captures matching 'nope'"), "{message}");
        assert!(message.contains("cap"), "{message}");
    }

    #[test]
    fn growing_captures_are_reparsed_from_disk() {
        let home = new_home();
        let file = write_capture(&home, "cap", SAMPLE);
        let tool = tool_for(&home);

        assert_eq!(
            tool.search(search_params(None))
                .expect("search")
                .total_matches,
            6
        );

        fs::write(
            &file,
            format!("{SAMPLE}\n[99]\n    [message_game] text=late packet\n"),
        )
        .expect("grow");
        bump_mtime(&file);

        let after = tool
            .search(SearchParams {
                packet: Some("message_game".to_string()),
                limit: 100,
                ..SearchParams::default()
            })
            .expect("search");
        assert_eq!(after.total_matches, 1);
    }

    #[test]
    fn read_ticks_returns_whole_tick_blocks_with_line_numbers() {
        let home = new_home_with_sample();
        let tool = tool_for(&home);

        let single = tool.ticks(Some("cap"), 1, None).expect("ticks");
        assert_eq!((single.first_line, single.last_line), (8, 11));
        assert_eq!((single.tick, single.end_tick), (1, 1));
        assert!(single.missing_ticks.is_empty());
        let text = single.lines.join("\n");
        assert!(text.contains("L8 [1]"), "{text}");
        assert!(text.contains("L10     [npc_info_small_v6]"), "{text}");
        assert!(text.contains("L11         [add] npc=(index=1699"), "{text}");

        let range = tool.ticks(Some("cap"), 0, Some(1)).expect("ticks");
        assert_eq!((range.first_line, range.last_line), (5, 11));
        let text = range.lines.join("\n");
        assert!(text.contains("L5 [0]"), "{text}");
        assert!(text.contains("L6     [varp_small]"), "{text}");
    }

    #[test]
    fn read_ticks_reports_empty_and_missing_ticks() {
        let home = new_home();
        write_capture(
            &home,
            "gaps",
            "[0]\n    [varp_small] id=tutorial (281), old=0, new=1\n[5]\n    [varbit] id=busy (12393), old=0, new=1\n[7]\n    [message_game] text=hi",
        );
        let tool = tool_for(&home);

        let range = tool.ticks(Some("gaps"), 1, Some(6)).expect("ticks");
        assert_eq!(range.missing_ticks, vec![1, 2, 3, 4, 6]);
        assert!(
            range
                .notes
                .iter()
                .any(|note| note.contains("no packets in tick(s) 1,2,3,4,6"))
        );
        let text = range.lines.join("\n");
        assert!(text.contains("L3 [5]"), "{text}");
        assert!(
            text.contains("L4     [varbit] id=busy (12393), old=0, new=1"),
            "{text}"
        );

        let error = tool.ticks(Some("gaps"), 10, Some(12)).expect_err("missing");
        let message = error.to_string();
        assert!(
            message.contains("No cycle blocks for ticks 10..12"),
            "{message}"
        );
        assert!(message.contains("available ticks span 0..7"), "{message}");
    }

    #[test]
    fn read_ticks_truncates_huge_spans() {
        let home = new_home();
        let mut content = String::new();
        for tick in 0..50 {
            content.push_str(&format!("[{tick}]\n"));
            for packet in 0..20 {
                content.push_str(&format!("    [packet_{packet}] id={packet}\n"));
            }
        }
        write_capture(&home, "big", &content);
        let tool = tool_for(&home);

        let output = tool.ticks(Some("big"), 0, Some(49)).expect("ticks");
        assert!(output.truncated);
        assert_eq!(output.lines.len(), MAX_READ_SPAN);
        assert!(
            output
                .notes
                .iter()
                .any(|note| note.contains("Truncated at 400 lines"))
        );
    }

    #[test]
    fn read_ticks_validates_its_range() {
        let home = new_home_with_sample();
        let tool = tool_for(&home);
        assert!(tool.ticks(Some("cap"), -1, None).is_err());
        let error = tool.ticks(Some("cap"), 5, Some(3)).expect_err("reversed");
        assert!(error.to_string().contains("before tick=5"), "{error}");
    }

    #[test]
    fn search_accepts_txt_path_outside_the_rsprox_home() {
        let outside = TempDir::new().expect("tempdir");
        let txt = outside.path().join("cap.txt");
        fs::write(&txt, SAMPLE).expect("write");
        let home = new_home_with_sample();
        let tool = tool_for(&home);

        let result = tool
            .search(SearchParams {
                capture: Some(txt.to_string_lossy().into_owned()),
                packet: Some("varbit".to_string()),
                limit: 10,
                ..SearchParams::default()
            })
            .expect("search");
        assert_eq!(result.total_matches, 2);
        assert_eq!(result.capture, "cap");
    }

    #[test]
    fn capture_arg_accepts_bin_path_when_sibling_txt_exists() {
        let outside = TempDir::new().expect("tempdir");
        let txt = outside.path().join("cap.txt");
        fs::write(&txt, SAMPLE).expect("write");
        fs::write(outside.path().join("cap.bin"), "fake binary").expect("write");
        let home = new_home();
        let tool = tool_for(&home);

        let output = tool
            .read(
                Some(&outside.path().join("cap.bin").to_string_lossy()),
                1,
                3,
            )
            .expect("read");
        assert_eq!(output.capture, "cap");
        assert!(
            output.lines[1].contains("version: 240.1"),
            "{}",
            output.lines[1]
        );
    }

    #[test]
    fn bin_path_without_sibling_txt_falls_back_to_name_matching() {
        let outside = TempDir::new().expect("tempdir");
        let bin = outside.path().join("cap.bin");
        fs::write(&bin, "fake binary").expect("write");
        let home = new_home_with_sample();
        let tool = tool_for(&home);

        let error = tool
            .read(Some(&bin.to_string_lossy()), 1, 3)
            .expect_err("no match");
        assert!(
            error.to_string().contains("No captures matching"),
            "{error}"
        );
    }

    #[test]
    fn refuses_packet_level_work_on_a_transcript_too_large_to_hold() {
        let home = new_home_with_sample();
        let tool = Rsprox::with_parts(
            home.path.clone(),
            Located::Fixed(None),
            Located::Fixed(None),
            TINY_LIMIT,
        );

        let error = tool
            .search(SearchParams {
                capture: Some("cap".to_string()),
                query: Some("busy".to_string()),
                limit: 10,
                ..SearchParams::default()
            })
            .expect_err("oversized");
        let message = error.to_string();
        assert!(
            message.contains("limit for packet-level tools"),
            "{message}"
        );
        assert!(message.contains("rsprox_read"), "{message}");
    }

    #[test]
    fn streams_line_and_tick_reads_from_a_transcript_too_large_to_parse() {
        let home = new_home_with_sample();
        let tool = Rsprox::with_parts(
            home.path.clone(),
            Located::Fixed(None),
            Located::Fixed(None),
            TINY_LIMIT,
        );

        // The same capture packet-level tools refuse: find points at big
        // recordings, so pulling a window out of one has to keep working.
        let output = tool.read(Some("cap"), 1, 2).expect("read");
        assert!(
            output.lines[0].starts_with("L1 ------------------"),
            "{}",
            output.lines[0]
        );
        let ticks = tool.ticks(Some("cap"), 1, None).expect("ticks");
        assert!(ticks.lines.iter().any(|line| line == "L8 [1]"));
    }

    #[test]
    fn list_degrades_an_oversized_capture_instead_of_failing() {
        let home = new_home_with_sample();
        write_capture(
            &home,
            "small",
            "[0]\n    [varbit] id=busy (12393), old=0, new=1",
        );
        // 'small' is under the limit, 'cap' is over it; one bad row must not
        // blank the listing.
        let tool = Rsprox::with_parts(
            home.path.clone(),
            Located::Fixed(None),
            Located::Fixed(None),
            MIXED_LIMIT,
        );

        let listing = tool.live_listing().expect("listing");
        let cap = listing
            .captures
            .iter()
            .find(|capture| capture.name == "cap")
            .expect("cap");
        assert!(cap.too_large);
        assert!(
            cap.note
                .as_deref()
                .is_some_and(|note| note.contains("rsprox_ticks"))
        );
        let small = listing
            .captures
            .iter()
            .find(|capture| capture.name == "small")
            .expect("small");
        assert!(!small.too_large);
        assert!(
            small
                .top_packets
                .iter()
                .any(|packet| packet.name == "varbit" && packet.count == 1)
        );
    }

    #[test]
    fn list_without_a_database_falls_back_to_live_captures() {
        let home = new_home_with_sample();
        let tool = tool_for(&home);

        let rollup = tool
            .list(None, None, crate::rsprox::RsproxSource::Database)
            .expect("list");
        assert!(rollup.database.is_none());
        assert_eq!(rollup.live.expect("live fallback").captures.len(), 1);
        assert!(rollup.notes[0].contains("RSPROX_DB"), "{:?}", rollup.notes);

        let category = tool
            .list(Some("bosses"), None, crate::rsprox::RsproxSource::Live)
            .expect("list");
        assert!(category.database.is_none() && category.live.is_none());
        assert!(
            category
                .notes
                .iter()
                .any(|note| note.contains("Categories exist only in the database")),
            "{:?}",
            category.notes
        );
    }

    #[test]
    fn read_clamps_an_end_line_past_the_transcript() {
        let home = new_home_with_sample();
        let tool = tool_for(&home);

        let output = tool.read(Some("cap"), 12, 999_999).expect("read");
        assert!(output.lines[0].starts_with("L12 "), "{}", output.lines[0]);
        assert_eq!(output.lines.len(), 3);
        assert_eq!(output.end_line, 14);
    }

    #[test]
    fn latest_resolves_the_newest_capture() {
        let home = new_home();
        write_capture(&home, "older", SAMPLE);
        let newer = write_capture(&home, "newer", SAMPLE);
        bump_mtime(&newer);
        let tool = tool_for(&home);

        let output = tool.read(None, 1, 1).expect("read");
        assert_eq!(output.capture, "newer");
    }

    #[test]
    fn tick_lines_match_kotlin_exactly() {
        assert_eq!(match_tick_line(b"[0]"), Some(0));
        assert_eq!(match_tick_line(b"[176]"), Some(176));
        assert_eq!(match_tick_line(b"[]"), None);
        assert_eq!(match_tick_line(b"[1a]"), None);
        assert_eq!(match_tick_line(b" [1]"), None);
        assert_eq!(match_tick_line("[\u{FF11}\u{FF12}]".as_bytes()), None);
        assert_eq!(match_tick_line(b"[99999999999999999999999]"), None);
    }

    #[test]
    fn java_lines_splits_lone_cr_and_crlf_like_buffered_reader() {
        use std::io::BufReader;
        let bytes: &[u8] = b"a\rb\nc\r\nd\re";
        let mut lines = JavaLines::new(BufReader::new(bytes));
        let mut out = Vec::new();
        while let Some(line) = lines.next_line().expect("line") {
            out.push(String::from_utf8(line).expect("utf8"));
        }
        assert_eq!(out, vec!["a", "b", "c", "d", "e"]);
    }

    #[test]
    fn java_lines_matches_buffered_reader_on_mixed_endings() {
        use std::io::BufReader;
        // Header `\n`, body `\r\n` — the real transcript shape — plus lone
        // `\r` and a trailing terminator with no phantom line after it.
        let bytes: &[u8] = b"h1\nh2\r\np1\r\np2\rlast\r\n";
        let mut lines = JavaLines::new(BufReader::with_capacity(3, bytes));
        let mut out = Vec::new();
        while let Some(line) = lines.next_line().expect("line") {
            out.push(String::from_utf8(line).expect("utf8"));
        }
        assert_eq!(out, vec!["h1", "h2", "p1", "p2", "last"]);
    }
    #[test]
    fn java_lines_ignores_a_trailing_newline() {
        use std::io::BufReader;
        let mut lines = JavaLines::new(BufReader::new(&b"a\n"[..]));
        assert_eq!(
            lines.next_line().expect("line").expect("first").as_slice(),
            b"a"
        );
        assert!(lines.next_line().expect("eof").is_none());
    }

    /// mtime granularity can hide an edit from the size+mtime cache check;
    /// nudge it.
    fn bump_mtime(file: &Path) {
        let future = SystemTime::now() + std::time::Duration::from_secs(60);
        let handle = fs::OpenOptions::new().write(true).open(file).expect("open");
        handle.set_modified(future).expect("mtime");
    }
}
