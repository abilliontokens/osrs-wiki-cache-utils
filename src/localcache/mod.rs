//! Searches the decoded definitions of a game server's local JS5 caches
//! (`<server-root>/.data/cache/<NAME>`, e.g. `LIVE` and `SERVER`), the way
//! the Kotlin `cache_search` tool does: one snapshot per cache, filtered by
//! type, exact id, and a case-insensitive substring. The same snapshot finds
//! loc, npc, and obj placements in the cache's map squares.

mod configs;
mod interfaces;
mod js5;
mod maps;

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex},
    time::SystemTime,
};

use anyhow::{Context, Result, bail};
use schemars::JsonSchema;
use serde::Serialize;

use self::{
    configs::{Decoded, Decoder},
    interfaces::{InterfaceNames, Names},
    js5::{Reader, Store},
    maps::{Detail, MapFilter, MapIndex, MapKind, Placement},
};

const CONFIG_INDEX: u8 = 2;
const INTERFACE_INDEX: u8 = 3;
const GAMEVAL_INDEX: u8 = 24;
const DATA_CAP: usize = 800;
const DEFAULT_LIMIT: usize = 25;
const MAX_LIMIT: usize = 100;
const DEFAULT_MAP_LIMIT: usize = 50;
const MAX_MAP_LIMIT: usize = 500;
const MAX_MAP_RADIUS: u32 = 64;
/// Matched definitions listed with a map search, most placed first.
const MAP_DEFINITION_CAP: usize = 50;
const NO_SERVER_ROOT: &str = "No game-server root configured. Pass --server-root (or set RSPS_ROOT) to a checkout holding .data/cache/<NAME>.";

/// A searchable definition type, named like the pinned cache's `config/<type>` kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum CacheType {
    DbRow,
    DbTable,
    Enum,
    Headbar,
    Hitmark,
    Interface,
    Loc,
    Npc,
    Obj,
    Seq,
    Struct,
    Varbit,
    Varp,
}

impl CacheType {
    const ALL: [CacheType; 13] = [
        CacheType::DbRow,
        CacheType::DbTable,
        CacheType::Enum,
        CacheType::Headbar,
        CacheType::Hitmark,
        CacheType::Interface,
        CacheType::Loc,
        CacheType::Npc,
        CacheType::Obj,
        CacheType::Seq,
        CacheType::Struct,
        CacheType::Varbit,
        CacheType::Varp,
    ];

    fn key(self) -> &'static str {
        match self {
            CacheType::DbRow => "dbrow",
            CacheType::DbTable => "dbtable",
            CacheType::Enum => "enum",
            CacheType::Headbar => "headbar",
            CacheType::Hitmark => "hitmark",
            CacheType::Interface => "interface",
            CacheType::Loc => "loc",
            CacheType::Npc => "npc",
            CacheType::Obj => "obj",
            CacheType::Seq => "seq",
            CacheType::Struct => "struct",
            CacheType::Varbit => "varbit",
            CacheType::Varp => "varp",
        }
    }

    /// `None` means every type. Accepts the Kotlin tool's spellings too
    /// (`item`, `object`, `anim`, `healthbar`, `hitsplat`, `widget`, ...).
    fn parse(value: &str) -> Result<Option<CacheType>> {
        let normalized = value.trim().to_ascii_lowercase();
        Ok(Some(match normalized.as_str() {
            "all" => return Ok(None),
            "dbrow" | "row" | "db_row" => CacheType::DbRow,
            "dbtable" | "table" | "db_table" => CacheType::DbTable,
            "enum" => CacheType::Enum,
            "headbar" | "healthbar" => CacheType::Headbar,
            "hitmark" | "hitsplat" => CacheType::Hitmark,
            "interface" | "if" | "if3" | "iftype" | "widget" | "component" | "com" => {
                CacheType::Interface
            }
            "loc" | "object" => CacheType::Loc,
            "npc" => CacheType::Npc,
            "obj" | "item" => CacheType::Obj,
            "seq" | "anim" | "sequence" => CacheType::Seq,
            "struct" => CacheType::Struct,
            "varbit" => CacheType::Varbit,
            "varp" => CacheType::Varp,
            _ => bail!(
                "Invalid 'type' value '{}'. Use npc, obj (items), loc (scenery), seq, enum, struct, headbar, hitmark, varbit, varp, dbrow, dbtable, interface, or all.",
                value.trim()
            ),
        }))
    }

    /// Config group, decoder, and gameval group for config types.
    fn config(self) -> Option<(u32, Decoder, Option<u32>)> {
        Some(match self {
            CacheType::Loc => (6, configs::loc, Some(6)),
            CacheType::Enum => (8, configs::enum_type, None),
            CacheType::Npc => (9, configs::npc, Some(1)),
            CacheType::Obj => (10, configs::obj, Some(0)),
            CacheType::Seq => (12, configs::seq, Some(7)),
            CacheType::Varbit => (14, configs::varbit, Some(4)),
            CacheType::Varp => (16, configs::varp, Some(3)),
            CacheType::Hitmark => (32, configs::hitmark, None),
            CacheType::Headbar => (33, configs::headbar, None),
            CacheType::Struct => (34, configs::struct_type, None),
            CacheType::DbRow => (38, configs::dbrow, Some(9)),
            CacheType::DbTable => (39, configs::dbtable, Some(10)),
            CacheType::Interface => return None,
        })
    }
}

/// One matching definition.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LocalCacheHit {
    #[serde(rename = "type")]
    pub kind: String,
    pub id: u32,
    /// Display name, else gameval name, else `(<type> <id>)`; `interface:component` for interfaces.
    pub name: String,
    /// Gameval (internal) name, when the cache names this definition.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gameval: Option<String>,
    pub summary: String,
    /// Every field the definition sets; capped unless the search filtered by `id`.
    pub data: String,
}

/// `search_local_cache` output.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LocalCacheSearchOutput {
    pub cache: String,
    pub revision: u32,
    pub total: usize,
    pub truncated: bool,
    pub results: Vec<LocalCacheHit>,
    /// Types or definitions that failed to decode.
    pub warnings: Vec<String>,
    pub notes: Vec<String>,
}

/// A `search_local_map` request: `cache`, plus `id`, `query`, and/or `x` and `y`.
pub(crate) struct MapSearch<'a> {
    pub cache: &'a str,
    /// loc (the default), npc, or obj.
    pub kind: Option<&'a str>,
    pub id: Option<u32>,
    pub query: Option<&'a str>,
    pub x: Option<u32>,
    pub y: Option<u32>,
    pub radius: Option<u32>,
    pub plane: Option<u8>,
    pub offset: usize,
    pub limit: Option<usize>,
}

/// One placement on the map.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct MapPlacementHit {
    pub id: u32,
    /// Display name, else gameval name, else `(<type> <id>)`.
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gameval: Option<String>,
    pub x: u32,
    pub y: u32,
    /// The plane the game uses: locs on bridge tiles sit one below their authored plane.
    pub plane: u8,
    /// Loc shape: 0-3 and 9 walls, 4-8 wall decor, 10-11 centrepieces, 12-21 roofs, 22 ground decor.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shape: Option<u8>,
    /// Loc rotation, 0-3.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rotation: Option<u8>,
    /// Npc respawn direction; absent when the spawn uses its npc type's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub direction: Option<String>,
    /// Obj stack size.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<u32>,
    /// The map square lacks terrain or locs, so the server never loads this spawn.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub unloaded: bool,
}

/// A definition a map search matched, with how often the map places it.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct MapDefinitionCount {
    pub id: u32,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gameval: Option<String>,
    pub placements: usize,
}

/// `search_local_map` output.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LocalMapSearchOutput {
    pub cache: String,
    pub revision: u32,
    #[serde(rename = "type")]
    pub kind: String,
    pub total: usize,
    pub offset: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
    /// Placements ordered by id, then tile.
    pub results: Vec<MapPlacementHit>,
    /// Every matched definition, most placed first, when more than one matched.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub definitions: Vec<MapDefinitionCount>,
    pub warnings: Vec<String>,
    pub notes: Vec<String>,
}

struct Entry {
    hit: LocalCacheHit,
    /// Lowercase `type id name gameval summary`.
    blob: String,
    /// Whether `data` is searchable too (every type but npc, obj, and interface,
    /// whose Kotlin summaries were their whole definition).
    search_data: bool,
}

/// A cache's map squares, decoded on the first map search.
type LazyMaps =
    LazyLock<Result<MapIndex, String>, Box<dyn FnOnce() -> Result<MapIndex, String> + Send>>;

struct Snapshot {
    revision: u32,
    stamp: Vec<(PathBuf, u64, Option<SystemTime>)>,
    /// Definitions of each type, in ascending id order.
    entries: BTreeMap<CacheType, Vec<Entry>>,
    warnings: BTreeMap<CacheType, String>,
    maps: LazyMaps,
}

impl Snapshot {
    fn maps(&self) -> Result<&MapIndex> {
        LazyLock::force(&self.maps)
            .as_ref()
            .map_err(|error| anyhow::anyhow!("{error}"))
    }

    /// The definition of `kind` with this id.
    fn definition(&self, kind: CacheType, id: u32) -> Option<&Entry> {
        let entries = self.entries.get(&kind)?;
        entries
            .binary_search_by_key(&id, |entry| entry.hit.id)
            .ok()
            .map(|index| &entries[index])
    }
}

/// Lazily decoded local caches under one server root; rebuilt when the cache
/// files or the revision change.
pub(crate) struct LocalCaches {
    root: Option<PathBuf>,
    snapshots: Mutex<HashMap<String, Arc<Snapshot>>>,
}

impl LocalCaches {
    pub fn new(root: Option<PathBuf>) -> Self {
        Self {
            root,
            snapshots: Mutex::new(HashMap::new()),
        }
    }

    /// Drops every decoded snapshot so the next search re-reads the caches.
    pub fn clear(&self) {
        if let Ok(mut snapshots) = self.snapshots.lock() {
            snapshots.clear();
        }
    }

    pub fn search(
        &self,
        cache: &str,
        kind: &str,
        query: Option<&str>,
        id: Option<u32>,
        limit: Option<usize>,
    ) -> Result<LocalCacheSearchOutput> {
        let root = self.root.as_deref().context(NO_SERVER_ROOT)?;
        let kind = CacheType::parse(kind)?;
        let query = query
            .map(str::trim)
            .filter(|query| !query.is_empty())
            .map(str::to_lowercase);
        if query.is_none() && id.is_none() {
            bail!("Provide at least one filter: 'query' or 'id'.");
        }
        let limit = limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
        let (name, directory) = cache_directory(root, cache)?;
        let snapshot = self.snapshot(root, &name, &directory)?;

        let types: Vec<CacheType> = kind.map_or_else(|| CacheType::ALL.to_vec(), |kind| vec![kind]);
        let mut matches = Vec::new();
        for kind in &types {
            for entry in snapshot.entries.get(kind).into_iter().flatten() {
                if id.is_some_and(|id| entry.hit.id != id) {
                    continue;
                }
                if let Some(query) = &query
                    && !entry.blob.contains(query.as_str())
                    && !(entry.search_data && contains_folded(&entry.hit.data, query))
                {
                    continue;
                }
                matches.push(entry);
            }
        }
        let total = matches.len();
        let results = matches
            .into_iter()
            .take(limit)
            .map(|entry| {
                let mut hit = entry.hit.clone();
                if id.is_none() && hit.data.chars().count() > DATA_CAP {
                    hit.data = hit.data.chars().take(DATA_CAP).collect::<String>()
                        + "… (truncated; search by id for full data)";
                }
                hit
            })
            .collect::<Vec<_>>();
        let truncated = total > results.len();
        let warnings = types
            .iter()
            .filter_map(|kind| {
                snapshot
                    .warnings
                    .get(kind)
                    .map(|warning| format!("type '{}' partially decoded: {warning}", kind.key()))
            })
            .collect();
        let mut notes = Vec::new();
        if truncated {
            notes.push("Results truncated. Increase 'limit' to see more.".to_string());
        }
        if total > 1 {
            notes.push("Rerun with narrower filters for a smaller result set.".to_string());
        }
        Ok(LocalCacheSearchOutput {
            cache: name,
            revision: snapshot.revision,
            total,
            truncated,
            results,
            warnings,
            notes,
        })
    }

    /// Placements in a cache's map squares, filtered by definition, tile, and plane.
    pub fn search_map(&self, request: &MapSearch<'_>) -> Result<LocalMapSearchOutput> {
        let root = self.root.as_deref().context(NO_SERVER_ROOT)?;
        let kind = MapKind::parse(request.kind.unwrap_or("loc"))?;
        let config = match kind {
            MapKind::Loc => CacheType::Loc,
            MapKind::Npc => CacheType::Npc,
            MapKind::Obj => CacheType::Obj,
        };
        let query = request
            .query
            .map(str::trim)
            .filter(|query| !query.is_empty())
            .map(str::to_lowercase);
        let mut notes = Vec::new();
        let area = match (request.x, request.y) {
            (Some(x), Some(y)) => {
                let radius = request.radius.unwrap_or(0);
                if radius > MAX_MAP_RADIUS {
                    notes.push(format!(
                        "'radius' {radius} was lowered to {MAX_MAP_RADIUS}."
                    ));
                }
                let radius = radius.min(MAX_MAP_RADIUS);
                Some([
                    x.saturating_sub(radius),
                    y.saturating_sub(radius),
                    x.saturating_add(radius),
                    y.saturating_add(radius),
                ])
            }
            (None, None) => None,
            _ => bail!("Provide 'x' and 'y' together."),
        };
        if request.id.is_none() && query.is_none() && area.is_none() {
            bail!("Provide at least one filter: 'id', 'query', or 'x' and 'y'.");
        }
        if request.plane.is_some_and(|plane| plane > 3) {
            bail!("'plane' must be 0-3.");
        }
        let limit = request
            .limit
            .unwrap_or(DEFAULT_MAP_LIMIT)
            .clamp(1, MAX_MAP_LIMIT);
        let (name, directory) = cache_directory(root, request.cache)?;
        let snapshot = self.snapshot(root, &name, &directory)?;
        let maps = snapshot.maps()?;

        let mut warnings = Vec::new();
        if let Some(failure) = &maps.failure {
            warnings.push(failure.clone());
        }
        if kind != MapKind::Loc && !maps.spawn_lists {
            warnings.push(format!(
                "Cache {name} has no npc or obj spawn lists (map files 5 and 6); only a server-packed cache such as SERVER carries them."
            ));
        }
        let ids = query.as_ref().map(|query| {
            snapshot
                .entries
                .get(&config)
                .into_iter()
                .flatten()
                .filter(|entry| {
                    request.id.is_none_or(|id| entry.hit.id == id)
                        && (contains_folded(&entry.hit.name, query)
                            || entry
                                .hit
                                .gameval
                                .as_deref()
                                .is_some_and(|gameval| contains_folded(gameval, query)))
                })
                .map(|entry| entry.hit.id)
                .collect::<Vec<_>>()
        });
        if ids.as_ref().is_some_and(Vec::is_empty) {
            warnings.push(format!(
                "No {} definition in {name} has a name or gameval containing '{}'.",
                kind.key(),
                request.query.unwrap_or_default().trim()
            ));
        }
        let ids = ids.or_else(|| request.id.map(|id| vec![id]));
        let filter = MapFilter {
            kind,
            ids: ids.as_deref(),
            area,
            plane: request.plane,
        };

        // Count first, so a page only collects the placements of its own ids.
        let mut counts = BTreeMap::<u32, usize>::new();
        let mut unloaded = 0usize;
        let buried = maps.visit(&filter, |placement| {
            *counts.entry(placement.id).or_default() += 1;
            unloaded += usize::from(!placement.loaded);
        })?;
        let total = counts.values().sum::<usize>();
        let end = request.offset.saturating_add(limit).min(total);
        let mut page_ids = Vec::new();
        let mut before_page = 0;
        let mut seen = 0;
        for (&id, &count) in &counts {
            if seen >= end {
                break;
            }
            if seen + count > request.offset {
                if page_ids.is_empty() {
                    before_page = seen;
                }
                page_ids.push(id);
            }
            seen += count;
        }
        let mut page = Vec::new();
        if !page_ids.is_empty() {
            maps.visit(
                &MapFilter {
                    ids: Some(&page_ids),
                    ..filter
                },
                |placement| page.push(placement),
            )?;
        }
        page.sort_unstable_by_key(|placement| {
            (placement.id, placement.x, placement.y, placement.plane)
        });
        let results = page
            .into_iter()
            .skip(request.offset.saturating_sub(before_page))
            .take(limit)
            .map(|placement| map_hit(&snapshot, config, placement))
            .collect::<Vec<_>>();

        let next_offset =
            (request.offset + results.len() < total).then_some(request.offset + results.len());
        if let Some(next) = next_offset {
            notes.push(format!(
                "Returned {} of {total} placements; call again with offset={next} for more.",
                results.len()
            ));
        }
        if buried > 0 {
            notes.push(format!(
                "{buried} matching loc placements sit on plane 0 under bridge tiles; the game drops them, so they are not listed."
            ));
        }
        if unloaded > 0 {
            warnings.push(format!(
                "{unloaded} matching spawns sit in map squares without terrain or locs (map files 0 and 1); or-cache's GameMapDecoder skips those squares, so the server never spawns them. They are marked unloaded."
            ));
        }
        let mut definitions = Vec::new();
        if counts.len() > 1 {
            let mut ranked = counts.iter().collect::<Vec<_>>();
            ranked.sort_unstable_by(|left, right| right.1.cmp(left.1).then(left.0.cmp(right.0)));
            if ranked.len() > MAP_DEFINITION_CAP {
                notes.push(format!(
                    "Listing the {MAP_DEFINITION_CAP} most placed of {} matched definitions.",
                    ranked.len()
                ));
            }
            definitions = ranked
                .into_iter()
                .take(MAP_DEFINITION_CAP)
                .map(|(&id, &placements)| {
                    let (name, gameval) = definition_names(&snapshot, config, id);
                    MapDefinitionCount {
                        id,
                        name,
                        gameval,
                        placements,
                    }
                })
                .collect();
        }
        Ok(LocalMapSearchOutput {
            cache: name,
            revision: snapshot.revision,
            kind: kind.key().to_string(),
            total,
            offset: request.offset,
            next_offset,
            results,
            definitions,
            warnings,
            notes,
        })
    }

    fn snapshot(&self, root: &Path, name: &str, directory: &Path) -> Result<Arc<Snapshot>> {
        let revision = read_revision(root)?;
        let stamp = stamp(directory)?;
        let mut snapshots = self
            .snapshots
            .lock()
            .map_err(|_| anyhow::anyhow!("local cache lock poisoned"))?;
        if let Some(snapshot) = snapshots.get(name)
            && snapshot.revision == revision
            && snapshot.stamp == stamp
        {
            return Ok(Arc::clone(snapshot));
        }
        let snapshot = Arc::new(
            build_snapshot(directory, revision, stamp)
                .with_context(|| format!("decode cache {}", directory.display()))?,
        );
        snapshots.insert(name.to_string(), Arc::clone(&snapshot));
        Ok(snapshot)
    }
}

/// A definition's display name and gameval, as search hits show them.
fn definition_names(snapshot: &Snapshot, kind: CacheType, id: u32) -> (String, Option<String>) {
    snapshot.definition(kind, id).map_or_else(
        || (format!("({} {id})", kind.key()), None),
        |entry| (entry.hit.name.clone(), entry.hit.gameval.clone()),
    )
}

fn map_hit(snapshot: &Snapshot, kind: CacheType, placement: Placement) -> MapPlacementHit {
    let (name, gameval) = definition_names(snapshot, kind, placement.id);
    let mut hit = MapPlacementHit {
        id: placement.id,
        name,
        gameval,
        x: placement.x,
        y: placement.y,
        plane: placement.plane,
        shape: None,
        rotation: None,
        direction: None,
        count: None,
        unloaded: !placement.loaded,
    };
    match placement.detail {
        Detail::Loc { shape, rotation } => {
            hit.shape = Some(shape);
            hit.rotation = Some(rotation);
        }
        Detail::Npc { direction } => hit.direction = direction.map(maps::direction_name),
        Detail::Obj { count } => hit.count = Some(count),
    }
    hit
}

/// ASCII case-insensitive substring test against an already-lowercase needle.
fn contains_folded(haystack: &str, needle: &str) -> bool {
    let needle = needle.as_bytes();
    haystack
        .as_bytes()
        .windows(needle.len())
        .any(|window| window.eq_ignore_ascii_case(needle))
}

/// The cache directory matching `name` case-insensitively, and its real name.
fn cache_directory(root: &Path, name: &str) -> Result<(String, PathBuf)> {
    let caches = root.join(".data").join("cache");
    let mut available = Vec::new();
    for entry in fs::read_dir(&caches)
        .with_context(|| format!("Unable to read cache directory {}", caches.display()))?
    {
        let path = entry?.path();
        if !path.join("main_file_cache.dat2").is_file() {
            continue;
        }
        let Some(found) = path.file_name().and_then(|file| file.to_str()) else {
            continue;
        };
        if found.eq_ignore_ascii_case(name.trim()) {
            return Ok((found.to_string(), path.clone()));
        }
        available.push(found.to_string());
    }
    available.sort();
    bail!(
        "Invalid 'cache' value '{}'. Caches under {}: {}.",
        name.trim(),
        caches.display(),
        if available.is_empty() {
            "none".to_string()
        } else {
            available.join(", ")
        }
    )
}

/// The major revision from `<root>/game.yml` (`revision: 240.2` -> 240).
fn read_revision(root: &Path) -> Result<u32> {
    let path = root.join("game.yml");
    let text = fs::read_to_string(&path)
        .with_context(|| format!("Unable to find game.yml at: {}", path.display()))?;
    let raw = text
        .lines()
        .find_map(|line| line.trim_start().strip_prefix("revision:"))
        .context("No revision line found in game.yml")?
        .trim()
        .trim_matches('"');
    raw.split('.')
        .next()
        .and_then(|major| major.trim().parse().ok())
        .with_context(|| format!("Invalid revision format in game.yml: '{raw}'"))
}

/// Length and modification time of every cache file, to notice repacks.
fn stamp(directory: &Path) -> Result<Vec<(PathBuf, u64, Option<SystemTime>)>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        if name.to_string_lossy().starts_with("main_file_cache.") {
            let metadata = entry.metadata()?;
            files.push((entry.path(), metadata.len(), metadata.modified().ok()));
        }
    }
    files.sort();
    Ok(files)
}

/// Gameval names from index 24: simple per-id names, database tables with
/// their columns, and interfaces with their components.
#[derive(Default)]
struct GameVals {
    names: HashMap<(u32, u32), String>,
    /// Database table id -> column names by column index.
    tables: HashMap<u32, Vec<String>>,
    interfaces: HashMap<u32, InterfaceNames>,
}

impl GameVals {
    fn load(store: &mut Store) -> Result<Self> {
        let mut gamevals = GameVals::default();
        // Caches that predate gamevals simply have no names; everything else must decode.
        if !store.has_index(GAMEVAL_INDEX)? {
            return Ok(gamevals);
        }
        let groups = store.groups(GAMEVAL_INDEX)?;
        // Reference tables list groups in id order, so the legacy interface
        // names (13) load before the current layout (14) replaces them.
        for group in &groups {
            for (id, data) in store.files(GAMEVAL_INDEX, group)? {
                match group.id {
                    10 => gamevals.table(id, &data)?,
                    13 | 14 => gamevals.interface(group.id, id, &data)?,
                    _ => {
                        gamevals
                            .names
                            .insert((group.id, id), String::from_utf8_lossy(&data).into_owned());
                    }
                }
            }
        }
        Ok(gamevals)
    }

    /// A table's name, then `(nonzero marker, column name)` pairs until a zero.
    fn table(&mut self, id: u32, data: &[u8]) -> Result<()> {
        let mut reader = Reader::new(data);
        reader.u8()?;
        self.names.insert((10, id), reader.string()?);
        let mut columns = Vec::new();
        while reader.u8()? != 0 {
            columns.push(reader.string()?);
        }
        self.tables.insert(id, columns);
        Ok(())
    }

    fn interface(&mut self, group: u32, id: u32, data: &[u8]) -> Result<()> {
        let mut reader = Reader::new(data);
        let name = reader.string()?;
        let mut components = HashMap::new();
        if group == 14 {
            loop {
                let component = reader.u16()?;
                if component == 0xFFFF {
                    break;
                }
                components.insert(u32::from(component), reader.string()?);
            }
        } else {
            let mut high = 0u32;
            while reader.remaining() > 0 {
                let low = reader.u8()?;
                if low == 0xFF && reader.remaining() == 0 {
                    break;
                }
                components.insert(high | u32::from(low), reader.string()?);
                if low == 0xFF {
                    high += 0x100;
                }
            }
        }
        let names = self.interfaces.entry(id).or_default();
        names.name = Some(name);
        names.components = components;
        Ok(())
    }
}

fn build_snapshot(
    directory: &Path,
    revision: u32,
    stamp: Vec<(PathBuf, u64, Option<SystemTime>)>,
) -> Result<Snapshot> {
    let mut store = Store::open(directory)?;
    let gamevals = GameVals::load(&mut store)?;
    let config_groups = store
        .groups(CONFIG_INDEX)?
        .into_iter()
        .map(|group| (group.id, group))
        .collect::<HashMap<_, _>>();
    let mut entries = BTreeMap::new();
    let mut warnings = BTreeMap::new();
    for kind in CacheType::ALL {
        let Some((group, decoder, gameval_group)) = kind.config() else {
            continue;
        };
        let Some(group) = config_groups.get(&group) else {
            warnings.insert(kind, format!("cache has no config group {group}"));
            continue;
        };
        let files = match store.files(CONFIG_INDEX, group) {
            Ok(files) => files,
            Err(error) => {
                warnings.insert(kind, format!("{error:#}"));
                continue;
            }
        };
        let (decoded, failure) = decode_all(kind, files, decoder, gameval_group, &gamevals);
        entries.insert(kind, decoded);
        if let Some(failure) = failure {
            warnings.insert(kind, failure);
        }
    }
    let (components, failure) = decode_interfaces(&mut store, &gamevals)?;
    entries.insert(CacheType::Interface, components);
    if let Some(failure) = failure {
        warnings.insert(CacheType::Interface, failure);
    }
    let map_directory = directory.to_path_buf();
    Ok(Snapshot {
        revision,
        stamp,
        entries,
        warnings,
        maps: LazyLock::new(Box::new(move || {
            Store::open(&map_directory)
                .and_then(|mut store| MapIndex::load(&mut store))
                .map_err(|error| format!("decode maps of {}: {error:#}", map_directory.display()))
        })),
    })
}

/// Decodes every record of one config type; failed records are skipped and
/// summarized instead of sinking the whole type.
fn decode_all(
    kind: CacheType,
    files: Vec<(u32, Vec<u8>)>,
    decoder: Decoder,
    gameval_group: Option<u32>,
    gamevals: &GameVals,
) -> (Vec<Entry>, Option<String>) {
    let total = files.len();
    let mut entries = Vec::with_capacity(total);
    let mut failures = 0usize;
    let mut first_failure = None;
    for (id, data) in files {
        match decoder(&data) {
            Ok(mut decoded) => {
                let table = match kind {
                    CacheType::DbTable => Some(id),
                    CacheType::DbRow => decoded
                        .fields
                        .get("table")
                        .and_then(|table| table.parse().ok()),
                    _ => None,
                };
                if let Some(columns) = table.and_then(|table| gamevals.tables.get(&table)) {
                    decoded.fields.name_columns(columns);
                }
                let gameval =
                    gameval_group.and_then(|group| gamevals.names.get(&(group, id)).cloned());
                entries.push(entry(kind, id, decoded, gameval));
            }
            Err(error) => {
                failures += 1;
                first_failure.get_or_insert_with(|| format!("{} {id}: {error:#}", kind.key()));
            }
        }
    }
    let failure = first_failure.map(|first| {
        format!("{failures} of {total} definitions failed to decode (first: {first})")
    });
    (entries, failure)
}

fn entry(kind: CacheType, id: u32, decoded: Decoded, gameval: Option<String>) -> Entry {
    let Decoded {
        name,
        summary,
        fields,
    } = decoded;
    let display = name.filter(|name| !name.trim().is_empty() && name != "null");
    let name = display
        .or_else(|| gameval.clone())
        .unwrap_or_else(|| format!("({} {id})", kind.key()));
    let blob = format!(
        "{} {id} {name} {} {summary}",
        kind.key(),
        gameval.as_deref().unwrap_or_default()
    )
    .to_lowercase();
    Entry {
        hit: LocalCacheHit {
            kind: kind.key().to_string(),
            id,
            name,
            gameval,
            summary,
            data: fields.render(),
        },
        blob,
        search_data: !matches!(kind, CacheType::Npc | CacheType::Obj),
    }
}

/// One entry per component, all sharing their interface's id, in component
/// order — so `id=<interface>` pages through a whole tree.
fn decode_interfaces(
    store: &mut Store,
    gamevals: &GameVals,
) -> Result<(Vec<Entry>, Option<String>)> {
    let groups = store.groups(INTERFACE_INDEX)?;
    let mut decoded = Vec::new();
    let mut interfaces = gamevals
        .interfaces
        .iter()
        .map(|(id, names)| {
            (
                *id,
                InterfaceNames {
                    name: names.name.clone(),
                    components: names.components.clone(),
                    component_ids: HashSet::new(),
                },
            )
        })
        .collect::<HashMap<_, _>>();
    let (mut failures, mut total, mut first_failure) = (0usize, 0usize, None);
    for group in &groups {
        interfaces.entry(group.id).or_default().component_ids =
            group.files.iter().copied().collect();
        let files = match store.files(INTERFACE_INDEX, group) {
            Ok(files) => files,
            Err(error) => {
                failures += group.files.len();
                total += group.files.len();
                first_failure.get_or_insert_with(|| format!("interface {}: {error:#}", group.id));
                continue;
            }
        };
        for (component, data) in files {
            total += 1;
            match interfaces::decode(group.id << 16 | component, &data) {
                Ok(parsed) => decoded.push((group.id, component, parsed)),
                Err(error) => {
                    failures += 1;
                    first_failure.get_or_insert_with(|| {
                        format!("interface {}:{component}: {error:#}", group.id)
                    });
                }
            }
        }
    }
    let names = Names {
        interfaces: &interfaces,
    };
    let entries = decoded
        .into_iter()
        .map(|(interface, component, parsed)| {
            let name = format!(
                "{}:{}",
                names.interface(interface),
                names.component(interface, component)
            );
            let summary = format!(
                "{interface}:{component} {}",
                interfaces::type_name(parsed.kind)
            );
            Entry {
                blob: format!("interface {interface} {name} {summary}").to_lowercase(),
                hit: LocalCacheHit {
                    kind: CacheType::Interface.key().to_string(),
                    id: interface,
                    name,
                    gameval: None,
                    summary,
                    data: interfaces::describe(&parsed, &names),
                },
                search_data: false,
            }
        })
        .collect();
    let failure = first_failure
        .map(|first| format!("{failures} of {total} components failed to decode (first: {first})"));
    Ok((entries, failure))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn types_accept_kotlin_aliases_and_reject_unknowns() {
        assert_eq!(CacheType::parse("item").unwrap(), Some(CacheType::Obj));
        assert_eq!(CacheType::parse("OBJECT").unwrap(), Some(CacheType::Loc));
        assert_eq!(CacheType::parse("anim").unwrap(), Some(CacheType::Seq));
        assert_eq!(
            CacheType::parse("widget").unwrap(),
            Some(CacheType::Interface)
        );
        assert_eq!(CacheType::parse("all").unwrap(), None);
        assert!(CacheType::parse("model").is_err());
    }

    #[test]
    fn revision_reads_the_major_version() {
        let root = tempfile::tempdir().unwrap();
        fs::write(
            root.path().join("game.yml"),
            "name: x\nrevision: \"240.2\"\n",
        )
        .unwrap();
        assert_eq!(read_revision(root.path()).unwrap(), 240);
        fs::write(root.path().join("game.yml"), "name: x\n").unwrap();
        assert!(read_revision(root.path()).is_err());
    }

    #[test]
    fn caches_resolve_case_insensitively_and_list_alternatives() {
        let root = tempfile::tempdir().unwrap();
        let live = root.path().join(".data").join("cache").join("LIVE");
        fs::create_dir_all(&live).unwrap();
        fs::write(live.join("main_file_cache.dat2"), b"").unwrap();
        fs::create_dir_all(root.path().join(".data").join("cache").join("empty")).unwrap();

        let (name, directory) = cache_directory(root.path(), "live").unwrap();
        assert_eq!((name.as_str(), directory), ("LIVE", live));
        let error = cache_directory(root.path(), "SERVER")
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("LIVE") && !error.contains("empty"),
            "{error}"
        );
    }

    #[test]
    fn entries_prefer_display_names_then_gamevals() {
        let named = entry(
            CacheType::Npc,
            239,
            Decoded {
                name: Some("King Black Dragon".to_string()),
                summary: "combat=276, size=5, hp=240".to_string(),
                ..Decoded::default()
            },
            Some("king_dragon".to_string()),
        );
        assert_eq!(named.hit.name, "King Black Dragon");
        assert!(named.blob.contains("king_dragon") && !named.search_data);

        let unnamed = entry(
            CacheType::Npc,
            7,
            Decoded::default(),
            Some("guard".to_string()),
        );
        assert_eq!(unnamed.hit.name, "guard");
        let anonymous = entry(CacheType::Enum, 7, Decoded::default(), None);
        assert_eq!(anonymous.hit.name, "(enum 7)");
        assert!(anonymous.search_data);
    }

    #[test]
    fn folded_search_ignores_ascii_case() {
        assert!(contains_folded("param=Attack", "attack"));
        assert!(!contains_folded("param=Attack", "defence"));
    }
}
