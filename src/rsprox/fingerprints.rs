//! Rebuilds the animation/graphic/sound fields of the sorted transcript
//! database's `fingerprints.json` sidecar (behind the `rsprox-index` CLI
//! subcommand).
//!
//! The sidecar's older fields (`npcs`, `locs`, `objs`, `msgs`, `components`,
//! `scripts`, `varbits`, `varps`) were written by an external sort script that
//! keeps only each capture's 150 most frequent keys per field. This builder
//! deliberately does **not** touch those fields: their exact extraction rules
//! live outside this repo, so re-deriving them here could silently change
//! working behaviour. It merges three new fields into every entry instead:
//!
//! - `seqs`: player/npc animation ids from `[sequence]` lines, skipped for
//!   `id=-1` (no animation).
//! - `spotanims`: graphic ids from `[spotanim]` lines.
//! - `sounds`: sound-effect ids from `[synth_sound]` and `[sound_area]`
//!   lines. Jagex never gave synths symbolic names (`synth.sym` is all
//!   `synth_<id>` placeholders), so these keys are bare ids.
//!
//! Unlike the older fields, the new ones keep **every** distinct key per
//! capture (full retention): a rare animation in a long session is still
//! findable. Counts are real occurrence counts, so `rsprox_find` scoring
//! keeps working.
//!
//! Key shape mirrors what the transcripts already print, so a query matches
//! by id or by name without any `rsprox_find` change: `name (id)` when the
//! transcript names the id or the gameval database resolves it
//! (`aide_drawing_chalk_circle (4847)`), else the bare id (`424`).
//! Spotanim names come from the merged `gamevals` table (`config/spot`
//! records), seq names from `symbols/seq.sym` via the same table; the
//! transcript's own `name (id)` form always wins on conflict.

use std::{
    collections::{BTreeMap, HashMap},
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde::Serialize;

use super::index::{DATABASE_WALK_DEPTH, absolutize, is_capture_name, walk_files};

/// Fingerprint field for player/npc `[sequence]` animation ids.
pub const SEQ_FIELD: &str = "seqs";
/// Fingerprint field for `[spotanim]` graphic ids.
pub const SPOTANIM_FIELD: &str = "spotanims";
/// Fingerprint field for `[synth_sound]` / `[sound_area]` sound ids.
pub const SOUND_FIELD: &str = "sounds";

/// `name (id)` key separator, matching the transcript's own rendering.
fn named_key(name: &str, id: i64) -> String {
    format!("{name} ({id})")
}

/// Placeholder gameval names (`synth_557`) carry no information; a bare id
/// key is more honest than a fake name.
fn is_placeholder(table: &str, name: &str, id: i64) -> bool {
    name.is_empty() || name == format!("{table}_{id}")
}

/// One extracted id occurrence: the numeric id plus the transcript's own
/// `name (id)` name when the packet carried one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Occurrence<'a> {
    Named(i64, &'a str),
    Bare(i64),
}

impl<'a> Occurrence<'a> {
    fn id(self) -> i64 {
        match self {
            Occurrence::Named(id, _) | Occurrence::Bare(id) => id,
        }
    }
}

/// Packet token at the start of a transcript line (after whitespace), if the
/// line carries an animation, graphic, or sound id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Packet {
    Sequence,
    Spotanim,
    SynthSound,
    SoundArea,
}

fn packet_token(line: &str) -> Option<(Packet, &str)> {
    let trimmed = line.trim_start();
    for (token, packet) in [
        ("[sequence]", Packet::Sequence),
        ("[spotanim]", Packet::Spotanim),
        ("[synth_sound]", Packet::SynthSound),
        ("[sound_area]", Packet::SoundArea),
    ] {
        if let Some(rest) = trimmed.strip_prefix(token) {
            return Some((packet, rest));
        }
    }
    None
}

/// Parses the `id=` value of one packet line: `name (id)`, a bare id, or
/// `-1` (no animation). Returns `None` when the line carries no parseable id.
fn parse_id_value(rest: &str) -> Option<Occurrence<'_>> {
    let after = rest.split("id=").nth(1)?;
    // The value ends at the next field separator.
    let token = after.split([',', ']']).next()?.trim();
    if let Some((name, id_part)) = token.split_once('(') {
        let name = name.trim();
        let id: i64 = id_part.trim_end_matches(')').trim().parse().ok()?;
        if name.is_empty() {
            return Some(Occurrence::Bare(id));
        }
        return Some(Occurrence::Named(id, name));
    }
    Some(Occurrence::Bare(token.parse().ok()?))
}

/// Extracts one line's animation/graphic/sound occurrence, if any.
fn extract_line(line: &str) -> Option<(Packet, Occurrence<'_>)> {
    let (packet, rest) = packet_token(line)?;
    let occurrence = parse_id_value(rest)?;
    // `id=-1` means "no animation set", not animation -1.
    if occurrence.id() < 0 {
        return None;
    }
    Some((packet, occurrence))
}

/// Resolved gameval names for bare ids: seq and spotanim tables only.
/// Sounds have no real names; synth ids stay bare.
#[derive(Debug, Default)]
struct NameMaps {
    seqs: HashMap<i64, String>,
    spotanims: HashMap<i64, String>,
}

impl NameMaps {
    fn empty() -> Self {
        Self::default()
    }

    /// Loads id -> name maps from a `cache.sqlite` gameval index
    /// (`table_name` `seq` / `spotanim`). A missing or unreadable database
    /// is the caller's warning, not a failure: transcripts still index under
    /// their bare ids.
    fn load(database: &Path) -> Result<Self> {
        let connection = rusqlite::Connection::open_with_flags(
            database,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .with_context(|| format!("cannot open gameval database '{}'", database.display()))?;
        let mut maps = Self::default();
        for (table, target) in [("seq", &mut maps.seqs), ("spotanim", &mut maps.spotanims)] {
            let mut statement = connection
                .prepare("SELECT key, id FROM gamevals WHERE table_name = ?1 AND id IS NOT NULL")
                .context("gamevals table missing; is this a cache index database?")?;
            let rows = statement
                .query_map([table], |row| {
                    let key: String = row.get(0)?;
                    let id: i64 = row.get(1)?;
                    Ok((id, key))
                })
                .context("cannot read gameval names")?;
            for row in rows {
                let (id, key) = row.context("cannot read gameval name row")?;
                if !is_placeholder(table, &key, id) {
                    target.insert(id, key);
                }
            }
        }
        Ok(maps)
    }

    fn resolve(&self, packet: Packet, id: i64) -> Option<&str> {
        match packet {
            Packet::Sequence => self.seqs.get(&id).map(String::as_str),
            Packet::Spotanim => self.spotanims.get(&id).map(String::as_str),
            Packet::SynthSound | Packet::SoundArea => None,
        }
    }
}

/// Per-capture occurrence counts for the three new fields, in sidecar order.
#[derive(Debug, Default)]
struct FieldCounts {
    seqs: HashMap<String, i64>,
    spotanims: HashMap<String, i64>,
    sounds: HashMap<String, i64>,
}

impl FieldCounts {
    fn add(&mut self, packet: Packet, key: String) {
        let map = match packet {
            Packet::Sequence => &mut self.seqs,
            Packet::Spotanim => &mut self.spotanims,
            Packet::SynthSound | Packet::SoundArea => &mut self.sounds,
        };
        *map.entry(key).or_insert(0) += 1;
    }

    fn is_empty(&self) -> bool {
        self.seqs.is_empty() && self.spotanims.is_empty() && self.sounds.is_empty()
    }
}

fn occurrence_key(
    packet: Packet,
    occurrence: Occurrence<'_>,
    names: &NameMaps,
) -> (Packet, String) {
    let id = occurrence.id();
    let name = match occurrence {
        Occurrence::Named(_, name) => Some(name),
        Occurrence::Bare(_) => names.resolve(packet, id),
    };
    let key = match name {
        Some(name) => named_key(name, id),
        None => id.to_string(),
    };
    (packet, key)
}

/// Streams one transcript, counting every animation/graphic/sound id.
/// Also counts client-cycle tick blocks for fresh sidecar entries.
fn scan_transcript(path: &Path, names: &NameMaps) -> Result<(FieldCounts, i64)> {
    let mut bytes = Vec::new();
    File::open(path)
        .with_context(|| format!("cannot read transcript '{}'", path.display()))?
        .read_to_end(&mut bytes)
        .with_context(|| format!("cannot read transcript '{}'", path.display()))?;
    let text = String::from_utf8_lossy(&bytes);
    let mut counts = FieldCounts::default();
    let mut ticks = 0i64;
    for line in text.split('\n') {
        let trimmed = line.trim();
        // Tick blocks open as `[0]`, `[1]`, … on their own line.
        if trimmed.len() > 2
            && trimmed.starts_with('[')
            && trimmed.ends_with(']')
            && trimmed[1..trimmed.len() - 1]
                .bytes()
                .all(|byte| byte.is_ascii_digit())
        {
            ticks += 1;
        }
        if let Some((packet, occurrence)) = extract_line(line) {
            let (packet, key) = occurrence_key(packet, occurrence, names);
            counts.add(packet, key);
        }
    }
    Ok((counts, ticks))
}

/// Header lines for a fresh sidecar entry: the `Header information` block
/// between the leading dash separators, before the first tick.
fn parse_header(path: &Path) -> Result<Vec<String>> {
    let mut bytes = Vec::new();
    File::open(path)
        .with_context(|| format!("cannot read transcript '{}'", path.display()))?
        .read_to_end(&mut bytes)
        .with_context(|| format!("cannot read transcript '{}'", path.display()))?;
    let text = String::from_utf8_lossy(&bytes);
    let mut header = Vec::new();
    let mut started = false;
    for line in text.split('\n') {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.chars().all(|c| c == '-') {
            if started {
                break;
            }
            started = true;
            continue;
        }
        if trimmed.starts_with('[') {
            break;
        }
        if started {
            header.push(trimmed.to_string());
        }
    }
    Ok(header)
}

/// Merges fresh counts into one sidecar entry, replacing the three managed
/// fields wholesale (idempotent) and leaving every other field untouched.
/// An empty managed field is removed, matching the sort script's habit of
/// omitting empty fields.
fn merge_entry(entry: &mut serde_json::Value, counts: &FieldCounts) {
    let Some(object) = entry.as_object_mut() else {
        return;
    };
    for (field, map) in [
        (SEQ_FIELD, &counts.seqs),
        (SPOTANIM_FIELD, &counts.spotanims),
        (SOUND_FIELD, &counts.sounds),
    ] {
        if map.is_empty() {
            object.remove(field);
            continue;
        }
        let mut ordered = BTreeMap::new();
        for (key, count) in map {
            ordered.insert(key.clone(), serde_json::Value::from(*count));
        }
        object.insert(
            field.to_string(),
            serde_json::Value::Object(ordered.into_iter().collect()),
        );
    }
}

/// What one `rsprox-index` run did, printed as JSON by the CLI.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RebuildReport {
    /// Database root that was walked.
    pub database: String,
    /// Sidecar that was rewritten.
    pub sidecar: String,
    /// Capture-named transcripts found on disk.
    pub transcripts_scanned: usize,
    /// Existing entries whose managed fields were refreshed.
    pub entries_updated: usize,
    /// Transcripts on disk with no entry yet, added with fresh metadata.
    pub entries_added: usize,
    /// Distinct animation keys indexed across the database.
    pub seqs_distinct: usize,
    /// Distinct graphic keys indexed across the database.
    pub spotanims_distinct: usize,
    /// Distinct sound keys indexed across the database.
    pub sounds_distinct: usize,
    /// Sidecar bytes before the rewrite.
    pub sidecar_bytes_before: u64,
    /// Sidecar bytes after the rewrite.
    pub sidecar_bytes_after: u64,
    /// Human-facing notes, including name-resolution coverage.
    pub notes: Vec<String>,
}

/// Rebuilds the `seqs` / `spotanims` / `sounds` fields of the `fingerprints.json`
/// sidecar under `root`, preserving every other field byte-for-byte.
/// `sidecar` defaults to `<root>/fingerprints.json`; `gamevals_db` is an
/// optional `cache.sqlite` gameval index for resolving bare ids to names.
pub fn rebuild(
    root: &Path,
    sidecar: Option<&Path>,
    gamevals_db: Option<&Path>,
) -> Result<RebuildReport> {
    if !root.is_dir() {
        bail!(
            "transcript database '{}' is not a directory.",
            root.display()
        );
    }
    let sidecar_path = match sidecar {
        Some(path) => path.to_path_buf(),
        None => root.join("fingerprints.json"),
    };

    let mut notes = Vec::new();
    let names = match gamevals_db {
        Some(database) => match NameMaps::load(database) {
            Ok(maps) => {
                notes.push(format!(
                    "Resolved bare ids against '{}' ({} seq, {} spotanim names).",
                    database.display(),
                    maps.seqs.len(),
                    maps.spotanims.len()
                ));
                maps
            }
            Err(error) => {
                notes.push(format!(
                    "Name resolution skipped ({error:#}); bare ids stay bare."
                ));
                NameMaps::empty()
            }
        },
        None => {
            notes.push(
                "No gameval database given (--gameval-database); bare ids stay bare.".to_string(),
            );
            NameMaps::empty()
        }
    };

    let sidecar_bytes_before = sidecar_path.metadata().map(|meta| meta.len()).unwrap_or(0);
    let mut entries: Vec<serde_json::Value> = if sidecar_path.is_file() {
        let text = std::fs::read_to_string(&sidecar_path)
            .with_context(|| format!("cannot read sidecar '{}'", sidecar_path.display()))?;
        serde_json::from_str(&text)
            .with_context(|| format!("sidecar '{}' is not a JSON array", sidecar_path.display()))?
    } else {
        notes.push(format!(
            "No sidecar at '{}'; building fresh entries (legacy fields absent).",
            sidecar_path.display()
        ));
        Vec::new()
    };
    let mut by_file: HashMap<String, usize> = HashMap::new();
    for (index, entry) in entries.iter().enumerate() {
        if let Some(file) = entry.get("file").and_then(serde_json::Value::as_str) {
            by_file.entry(file.to_string()).or_insert(index);
        }
    }

    let transcripts: Vec<PathBuf> = walk_files(root, DATABASE_WALK_DEPTH, |path| {
        path.extension().is_some_and(|ext| ext == "txt")
            && path
                .file_name()
                .is_some_and(|name| is_capture_name(&name.to_string_lossy()))
    });
    let mut updated = 0usize;
    let mut added = 0usize;
    let mut global: FieldCounts = FieldCounts::default();
    for path in &transcripts {
        let file = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let (counts, ticks) = scan_transcript(path, &names)?;
        for (key, count) in &counts.seqs {
            *global.seqs.entry(key.clone()).or_insert(0) += count;
        }
        for (key, count) in &counts.spotanims {
            *global.spotanims.entry(key.clone()).or_insert(0) += count;
        }
        for (key, count) in &counts.sounds {
            *global.sounds.entry(key.clone()).or_insert(0) += count;
        }
        if let Some(&index) = by_file.get(&file) {
            merge_entry(&mut entries[index], &counts);
            updated += 1;
        } else {
            let size = path.metadata().map(|meta| meta.len()).unwrap_or(0);
            let parent = path
                .parent()
                .map(|parent| absolutize(parent).to_string_lossy().into_owned())
                .unwrap_or_default();
            let header = parse_header(path).unwrap_or_default();
            let mut object = serde_json::Map::new();
            object.insert("file".to_string(), serde_json::Value::String(file.clone()));
            object.insert("dir".to_string(), serde_json::Value::String(parent));
            object.insert("size".to_string(), serde_json::Value::from(size));
            object.insert("ticks".to_string(), serde_json::Value::from(ticks));
            object.insert(
                "header".to_string(),
                serde_json::Value::Array(
                    header.into_iter().map(serde_json::Value::String).collect(),
                ),
            );
            let mut entry = serde_json::Value::Object(object);
            merge_entry(&mut entry, &counts);
            by_file.insert(file, entries.len());
            entries.push(entry);
            added += 1;
        }
    }

    // Deterministic output: entries stay in their existing order, fresh ones
    // appended in walk order.
    let serialized = serde_json::to_string_pretty(&entries).context("cannot serialize sidecar")?;
    std::fs::write(&sidecar_path, format!("{serialized}\n"))
        .with_context(|| format!("cannot write sidecar '{}'", sidecar_path.display()))?;
    let sidecar_bytes_after = sidecar_path.metadata().map(|meta| meta.len()).unwrap_or(0);

    // Name-resolution coverage: how many distinct seq/spotanim keys stayed
    // bare ids, so a reviewer can tell at a glance whether the gameval
    // database was stale or missing.
    let bare_seqs = bare_keys(&global.seqs);
    let bare_spots = bare_keys(&global.spotanims);
    if counts_nonempty(&global) {
        notes.push(format!(
            "Indexed {} distinct seq, {} spotanim and {} sound keys (full retention, no per-capture cap).",
            global.seqs.len(),
            global.spotanims.len(),
            global.sounds.len()
        ));
    }
    for (label, bare) in [("seq", bare_seqs), ("spotanim", bare_spots)] {
        if !bare.is_empty() {
            let sample: Vec<String> = bare
                .iter()
                .take(10)
                .map(|(key, count)| format!("{key}×{count}"))
                .collect();
            notes.push(format!(
                "{} bare-{} ids have no gameval name ({} distinct): {}.",
                bare.iter().map(|(_, count)| **count).sum::<i64>(),
                label,
                bare.len(),
                sample.join(", ")
            ));
        }
    }
    if counts_nonempty(&global)
        && let Some(hit) = global.seqs.keys().find(|key| key.contains("4847"))
    {
        notes.push(format!(
            "Spot-check: seq key '{hit}' is indexed; confirm with rsprox-find 4847."
        ));
    }

    Ok(RebuildReport {
        database: root.to_string_lossy().into_owned(),
        sidecar: sidecar_path.to_string_lossy().into_owned(),
        transcripts_scanned: transcripts.len(),
        entries_updated: updated,
        entries_added: added,
        seqs_distinct: global.seqs.len(),
        spotanims_distinct: global.spotanims.len(),
        sounds_distinct: global.sounds.len(),
        sidecar_bytes_before,
        sidecar_bytes_after,
        notes,
    })
}

fn counts_nonempty(global: &FieldCounts) -> bool {
    !global.is_empty()
}

/// Distinct keys that stayed bare numeric ids (no gameval name), most
/// frequent first.
fn bare_keys(map: &HashMap<String, i64>) -> Vec<(&String, &i64)> {
    let mut bare: Vec<(&String, &i64)> = map
        .iter()
        .filter(|(key, _)| key.bytes().all(|b| b.is_ascii_digit()))
        .collect();
    bare.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
    bare
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(seqs: &[(i64, &str)], spotanims: &[(i64, &str)]) -> NameMaps {
        NameMaps {
            seqs: seqs
                .iter()
                .map(|(id, name)| (*id, (*name).to_string()))
                .collect(),
            spotanims: spotanims
                .iter()
                .map(|(id, name)| (*id, (*name).to_string()))
                .collect(),
        }
    }

    #[test]
    fn extract_line_covers_named_bare_and_negative_ids() {
        let maps = names(&[(424, "human_unarmedblock")], &[(111, "teleport_casting")]);
        // Named transcript form keeps its own name.
        let (packet, occurrence) =
            extract_line("            [sequence] id=human_castteleport (714)").unwrap();
        assert_eq!(packet, Packet::Sequence);
        let (_, key) = occurrence_key(packet, occurrence, &maps);
        assert_eq!(key, "human_castteleport (714)");
        // Bare ids resolve through the gameval maps.
        let (packet, occurrence) =
            extract_line("            [sequence] id=424, delay=175").unwrap();
        let (_, key) = occurrence_key(packet, occurrence, &maps);
        assert_eq!(key, "human_unarmedblock (424)");
        // Unresolvable bare ids stay bare, still searchable by id.
        let (packet, occurrence) = extract_line("    [synth_sound] id=2675").unwrap();
        assert_eq!(packet, Packet::SynthSound);
        let (_, key) = occurrence_key(packet, occurrence, &maps);
        assert_eq!(key, "2675");
        // id=-1 is "no animation", not an id.
        assert!(extract_line("            [sequence] id=-1").is_none());
        // Area sounds carry extra fields after the id.
        let (packet, occurrence) =
            extract_line("    [sound_area] id=557, loops=1, range=16, coord=(3481, 9494, 0)")
                .unwrap();
        assert_eq!(packet, Packet::SoundArea);
        let (_, key) = occurrence_key(packet, occurrence, &maps);
        assert_eq!(key, "557");
    }

    #[test]
    fn extract_line_ignores_non_packet_text() {
        assert!(extract_line("[message_game] type=108, message=\"[sequence] id=5\"").is_none());
        assert!(extract_line("[if_settext] com=239:9, text=\"hello\"").is_none());
        assert!(extract_line("[runclientscript] id=5224, types=[int], values=[126]").is_none());
        assert!(extract_line("").is_none());
    }

    #[test]
    fn merge_entry_replaces_managed_fields_and_keeps_legacy_ones() {
        let mut entry = serde_json::json!({
            "file": "rsprox-1-rev227.txt",
            "npcs": {"Vorkath (id=8059)": 3},
            "seqs": {"stale (9)": 1},
        });
        let mut counts = FieldCounts::default();
        counts.add(Packet::Sequence, "fresh (10)".to_string());
        counts.add(Packet::SoundArea, "557".to_string());
        merge_entry(&mut entry, &counts);
        // Legacy fields survive untouched; stale managed keys are replaced.
        assert_eq!(entry["npcs"]["Vorkath (id=8059)"], 3);
        assert_eq!(entry[SEQ_FIELD]["fresh (10)"], 1);
        assert!(entry[SEQ_FIELD].get("stale (9)").is_none());
        assert_eq!(entry[SOUND_FIELD]["557"], 1);
        // Empty managed fields are omitted, not stored as {}.
        assert!(entry.get(SPOTANIM_FIELD).is_none());
    }

    #[test]
    fn rebuild_merges_new_fields_and_keeps_full_distinct_sets() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let category = dir.path().join("quests");
        std::fs::create_dir_all(&category).expect("mkdir");
        // 300 distinct bare seq ids: a top-N builder would drop most of them.
        let mut transcript = String::from(
            "------------------\nHeader information\nversion: 227.1\n-------------------\n[0]\n",
        );
        for id in 1000..1300 {
            transcript.push_str(&format!("    [sequence] id={id}\n"));
        }
        transcript.push_str("    [spotanim] id=teleport_casting (111), height=92\n");
        transcript.push_str("    [synth_sound] id=2675\n");
        transcript.push_str("[1]\n    [sequence] id=-1\n");
        std::fs::write(category.join("rsprox-9-rev227.txt"), &transcript).expect("write txt");
        let sidecar = dir.path().join("fingerprints.json");
        std::fs::write(
            &sidecar,
            r#"[{"file": "rsprox-9-rev227.txt", "ticks": 2, "npcs": {"Vorkath (id=8059)": 3}}]"#,
        )
        .expect("write sidecar");

        let report = rebuild(dir.path(), Some(&sidecar), None).expect("rebuild");
        assert_eq!(report.transcripts_scanned, 1);
        assert_eq!(report.entries_updated, 1);
        assert_eq!(report.entries_added, 0);
        assert_eq!(report.seqs_distinct, 300);
        assert_eq!(report.spotanims_distinct, 1);
        assert_eq!(report.sounds_distinct, 1);

        let entries: Vec<serde_json::Value> =
            serde_json::from_str(&std::fs::read_to_string(&sidecar).expect("read")).expect("parse");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0][SEQ_FIELD].as_object().expect("obj").len(), 300);
        assert_eq!(entries[0]["npcs"]["Vorkath (id=8059)"], 3);
        assert_eq!(entries[0][SPOTANIM_FIELD]["teleport_casting (111)"], 1);
        assert_eq!(entries[0][SOUND_FIELD]["2675"], 1);
    }

    #[test]
    fn rebuild_resolves_bare_ids_through_a_gameval_database() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        std::fs::write(
            dir.path().join("rsprox-7-rev227.txt"),
            "[0]\n    [sequence] id=424, delay=175\n",
        )
        .expect("write txt");
        let gamevals = dir.path().join("cache.sqlite");
        let connection = rusqlite::Connection::open(&gamevals).expect("open");
        connection
            .execute_batch(
                "CREATE TABLE gamevals(table_name TEXT, key TEXT, id_text TEXT, id INTEGER, path TEXT);
                 INSERT INTO gamevals VALUES('seq', 'human_unarmedblock', '424', 424, 'symbols/seq.sym');",
            )
            .expect("seed");
        drop(connection);

        let sidecar = dir.path().join("fingerprints.json");
        let report = rebuild(dir.path(), Some(&sidecar), Some(&gamevals)).expect("rebuild");
        assert_eq!(report.entries_added, 1);
        let entries: Vec<serde_json::Value> =
            serde_json::from_str(&std::fs::read_to_string(&sidecar).expect("read")).expect("parse");
        assert_eq!(entries[0][SEQ_FIELD]["human_unarmedblock (424)"], 1);
        // Fresh entries carry usable metadata for rsprox-list.
        assert_eq!(entries[0]["ticks"], 1);
        assert!(entries[0]["size"].as_u64().expect("size") > 0);
    }
}
