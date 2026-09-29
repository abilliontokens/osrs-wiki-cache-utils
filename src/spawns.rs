use std::collections::BTreeSet;

use anyhow::{Context, Result, bail};
use chrono::Utc;
use parsoid::{Wikicode, node::Wikinode, prelude::*};
use rusqlite::{Connection, Transaction, params};
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::extract::attrs;
use crate::wikitext;

#[derive(Debug, Clone, PartialEq)]
struct Spawn {
    entity_type: &'static str,
    entity_id: Option<u32>,
    name: String,
    x: f64,
    y: f64,
    plane: i32,
    map_id: Option<i32>,
    location: Option<String>,
    raw_json: String,
}

/// One source-preserving NPC, object, or ground-item placement.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SpawnResult {
    pub source: String,
    pub entity_type: String,
    pub entity_id: Option<u32>,
    pub name: String,
    pub x: f64,
    pub y: f64,
    pub plane: i32,
    pub map_id: Option<i32>,
    pub location: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub area: Option<SpawnArea>,
    pub source_url: String,
}

/// The Wiki map area a placement stands for, when the Wiki marks an area (such as an
/// infobox map's wander square) rather than a tile; x/y is its centre.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SpawnArea {
    /// `square`, `rectangle`, `circle`, or `polygon`.
    pub shape: String,
    pub min_x: f64,
    pub min_y: f64,
    pub max_x: f64,
    pub max_y: f64,
}

/// Exact structured spawn matches and the uncapped match count.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SpawnSearchOutput {
    pub results: Vec<SpawnResult>,
    pub total: usize,
}

/// One spawn row stored for a Wiki page, with its template's levels/members text.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PageSpawn {
    pub source: String,
    pub entity_type: String,
    pub entity_id: Option<u32>,
    pub name: String,
    pub x: f64,
    pub y: f64,
    pub plane: i32,
    pub map_id: Option<i32>,
    pub location: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub area: Option<SpawnArea>,
    pub levels: Option<String>,
    pub members: Option<String>,
}

/// One infobox `id`/`idN` line with each id resolved to `npc.*` gameval full keys.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct InfoboxNpcIds {
    pub label: String,
    pub ids: Vec<InfoboxNpcId>,
}

/// One infobox NPC id and its `npc.*` gameval full keys (empty when unmapped).
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct InfoboxNpcId {
    pub id: u32,
    pub full_keys: Vec<String>,
}

/// Every spawn row stored for one Wiki page, plus its infobox NPC ids.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PageSpawnsOutput {
    pub title: String,
    pub url: String,
    pub results: Vec<PageSpawn>,
    pub total: usize,
    pub page_total: usize,
    pub infobox_npc_ids: Vec<InfoboxNpcIds>,
    pub notes: Vec<String>,
}

/// Adds source-preserving spawn tables to an existing Wiki index.
pub(crate) fn create_schema(connection: &Connection) -> Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS spawns(
           row_id INTEGER PRIMARY KEY,
           source TEXT NOT NULL CHECK(source IN ('wiki', 'mejrs')),
           entity_type TEXT NOT NULL CHECK(entity_type IN ('npc', 'object', 'item')),
           entity_id INTEGER,
           name TEXT NOT NULL,
           x REAL NOT NULL,
           y REAL NOT NULL,
           plane INTEGER NOT NULL CHECK(plane BETWEEN 0 AND 3),
           map_id INTEGER,
           location TEXT,
           page_id INTEGER REFERENCES pages(id) ON DELETE CASCADE,
           source_url TEXT NOT NULL,
           raw_json TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS spawns_entity_id ON spawns(entity_type, entity_id);
         CREATE INDEX IF NOT EXISTS spawns_name ON spawns(entity_type, name COLLATE NOCASE);
         CREATE INDEX IF NOT EXISTS spawns_position ON spawns(map_id, plane, x, y);",
    )?;
    Ok(())
}

/// Replaces the Wiki-derived spawn rows from lossless Parsoid HTML.
pub(crate) fn rebuild_wiki(transaction: &Transaction<'_>) -> Result<usize> {
    let pages = {
        let mut statement = transaction.prepare(
            "SELECT id, title, revision_url, raw_content_zstd
             FROM pages
             WHERE source_kind = 'wiki'",
        )?;
        statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Vec<u8>>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };

    let mut parsed = Vec::new();
    for (page_id, title, source_url, compressed) in pages {
        let html = zstd::stream::decode_all(compressed.as_slice())
            .with_context(|| format!("decode stored HTML for {title}"))?;
        let html = String::from_utf8(html).with_context(|| format!("decode UTF-8 for {title}"))?;
        parsed.extend(
            parse_wiki_page(&title, &html)?
                .into_iter()
                .map(|spawn| (page_id, source_url.clone(), spawn)),
        );
    }

    transaction.execute("DELETE FROM spawns WHERE source = 'wiki'", [])?;
    for (page_id, source_url, spawn) in &parsed {
        transaction.execute(
            "INSERT INTO spawns(source, entity_type, entity_id, name, x, y, plane, map_id, location, page_id, source_url, raw_json)
             VALUES ('wiki', ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                spawn.entity_type,
                spawn.entity_id,
                spawn.name,
                spawn.x,
                spawn.y,
                spawn.plane,
                spawn.map_id,
                spawn.location,
                page_id,
                source_url,
                spawn.raw_json,
            ],
        )?;
    }
    transaction.execute(
        "INSERT INTO meta(key, value) VALUES ('spawns/wiki', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        [serde_json::json!({
            "indexedAt": Utc::now().to_rfc3339(),
            "rows": parsed.len(),
            "source": "stored Wiki snapshot"
        })
        .to_string()],
    )?;
    Ok(parsed.len())
}

/// Replaces mejrs NPC placements after validating the entire pinned JSON array.
pub(crate) fn replace_mejrs(
    transaction: &Transaction<'_>,
    data: &str,
    commit: &str,
) -> Result<usize> {
    let commit = commit.to_ascii_lowercase();
    if commit.len() != 40 || !commit.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("mejrs commit must be a full 40-character Git SHA");
    }
    let rows = serde_json::from_str::<Value>(data)
        .context("decode mejrs NPCList_OSRS.json")?
        .as_array()
        .cloned()
        .context("mejrs NPCList_OSRS.json must be an array")?;
    let parsed = rows
        .into_iter()
        .enumerate()
        .map(|(index, row)| {
            let object = row
                .as_object()
                .with_context(|| format!("mejrs row {index} must be an object"))?;
            let name = object
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .with_context(|| format!("mejrs row {index} has no name"))?;
            let npc_id = required_u32(object, "id", index)?;
            let plane = required_i32(object, "p", index)?;
            let x = required_i32(object, "x", index)?;
            let y = required_i32(object, "y", index)?;
            if !(0..=3).contains(&plane) {
                bail!("mejrs row {index} plane is outside 0..=3");
            }
            if !(0..=0x3fff).contains(&x) || !(0..=0x3fff).contains(&y) {
                bail!("mejrs row {index} coordinates are outside 0..=16383");
            }
            Ok((npc_id, name.to_string(), plane, x, y, row.to_string()))
        })
        .collect::<Result<Vec<_>>>()?;
    let source_url = format!("https://github.com/mejrs/data_osrs/blob/{commit}/NPCList_OSRS.json");

    transaction.execute("DELETE FROM spawns WHERE source = 'mejrs'", [])?;
    for (npc_id, name, plane, x, y, raw_json) in &parsed {
        transaction.execute(
            "INSERT INTO spawns(source, entity_type, entity_id, name, x, y, plane, map_id, location, page_id, source_url, raw_json)
             VALUES ('mejrs', 'npc', ?1, ?2, ?3, ?4, ?5, NULL, NULL, NULL, ?6, ?7)",
            params![npc_id, name, x, y, plane, source_url, raw_json],
        )?;
    }
    transaction.execute(
        "INSERT INTO meta(key, value) VALUES ('spawns/mejrs', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        [serde_json::json!({
            "commit": commit,
            "indexedAt": Utc::now().to_rfc3339(),
            "license": null,
            "rows": parsed.len(),
            "sha256": format!("{:x}", Sha256::digest(data.as_bytes())),
            "sourceUrl": source_url
        })
        .to_string()],
    )?;
    Ok(parsed.len())
}

/// The stored entity type an entity filter names: `npc`; `object` (scenery; also `loc`
/// and `scenery`); or `item` (ground items; also `obj`).
pub(crate) fn entity_type(value: &str) -> Result<&'static str> {
    Ok(match value.trim().to_ascii_lowercase().as_str() {
        "npc" => "npc",
        "object" | "loc" | "scenery" => "object",
        "item" | "obj" => "item",
        _ => bail!(
            "entity type must be npc, object (scenery; also loc), or item (ground items; also obj), not {:?}",
            value.trim()
        ),
    })
}

/// Finds placements by entity kind and exact case-insensitive name or numeric ID.
pub(crate) fn search(
    connection: &Connection,
    entity_type: &str,
    entity_id: Option<u32>,
    name: Option<&str>,
    limit: usize,
) -> Result<SpawnSearchOutput> {
    let entity_type = self::entity_type(entity_type)?;
    let name = name.map(str::trim).filter(|name| !name.is_empty());
    if entity_id.is_none() && name.is_none() {
        bail!("spawn search requires --id or --name");
    }
    if limit == 0 {
        bail!("spawn search limit must be greater than zero");
    }
    let total: i64 = connection.query_row(
        "SELECT count(*) FROM spawns
         WHERE entity_type = ?1
           AND (?2 IS NULL OR entity_id = ?2)
           AND (?3 IS NULL OR name = ?3 COLLATE NOCASE)",
        params![entity_type, entity_id, name],
        |row| row.get(0),
    )?;
    let mut statement = connection.prepare(
        "SELECT source, entity_type, entity_id, name, x, y, plane, map_id, location, source_url, raw_json
         FROM spawns
         WHERE entity_type = ?1
           AND (?2 IS NULL OR entity_id = ?2)
           AND (?3 IS NULL OR name = ?3 COLLATE NOCASE)
         ORDER BY source, map_id, plane, x, y, row_id
         LIMIT ?4",
    )?;
    let results = statement
        .query_map(
            params![entity_type, entity_id, name, limit.min(1_000) as i64],
            |row| {
                let (x, y) = (row.get(4)?, row.get(5)?);
                Ok(SpawnResult {
                    source: row.get(0)?,
                    entity_type: row.get(1)?,
                    entity_id: row.get(2)?,
                    name: row.get(3)?,
                    x,
                    y,
                    plane: row.get(6)?,
                    map_id: row.get(7)?,
                    location: row.get(8)?,
                    area: spawn_area(&row.get::<_, String>(10)?, x, y),
                    source_url: row.get(9)?,
                })
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(SpawnSearchOutput {
        results,
        total: usize::try_from(total).context("spawn count is negative")?,
    })
}

/// Optional filters for page spawns: exact case-insensitive name, case-insensitive
/// location substring, and entity type.
#[derive(Debug, Clone, Default)]
pub(crate) struct PageSpawnFilters<'a> {
    pub name: Option<&'a str>,
    pub location: Option<&'a str>,
    pub entity: Option<&'a str>,
}

/// Every spawn row stored for `page_id`, in document order.
pub(crate) fn page_rows(
    connection: &Connection,
    page_id: i64,
    filters: &PageSpawnFilters<'_>,
) -> Result<(Vec<(PageSpawn, String)>, usize)> {
    let entity = filters.entity.map(entity_type).transpose()?;
    let name = filters.name.map(str::trim).filter(|name| !name.is_empty());
    let location = filters
        .location
        .map(str::trim)
        .filter(|location| !location.is_empty())
        .map(str::to_lowercase);
    let rows = connection
        .prepare(
            "SELECT source, entity_type, entity_id, name, x, y, plane, map_id, location, raw_json
             FROM spawns
             WHERE page_id = ?1
               AND (?2 IS NULL OR entity_type = ?2)
             ORDER BY row_id",
        )?
        .query_map(rusqlite::params![page_id, entity], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<u32>>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, f64>(4)?,
                row.get::<_, f64>(5)?,
                row.get::<_, i32>(6)?,
                row.get::<_, Option<i32>>(7)?,
                row.get::<_, Option<String>>(8)?,
                row.get::<_, String>(9)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let page_total = rows.len();
    let mut results = Vec::new();
    for (source, entity_type, entity_id, name_text, x, y, plane, map_id, location_text, raw_json) in
        rows
    {
        if name.is_some_and(|name| !name_text.eq_ignore_ascii_case(name)) {
            continue;
        }
        if let Some(location) = &location
            && !location_text
                .as_deref()
                .is_some_and(|text| text.to_lowercase().contains(location.as_str()))
        {
            continue;
        }
        let template: Value = serde_json::from_str(&raw_json).unwrap_or(Value::Null);
        let params = template.get("params").and_then(Value::as_object);
        results.push((
            PageSpawn {
                source,
                entity_type,
                entity_id,
                name: name_text,
                x,
                y,
                plane,
                map_id,
                location: location_text,
                area: spawn_area(&raw_json, x, y),
                levels: params.and_then(|params| template_text(params, "levels")),
                members: params.and_then(|params| template_text(params, "members")),
            },
            raw_json,
        ));
    }
    Ok((results, page_total))
}

/// The area a stored `{{Map}}` feature marks around its placement at (x, y): squares,
/// rectangles, and circles are centred on it with Module:Map's extents (half of
/// `rectX`/`rectY`, or `r`, defaulting to 10); a polygon spans its vertices.
fn spawn_area(raw_json: &str, x: f64, y: f64) -> Option<SpawnArea> {
    let template: Value = serde_json::from_str(raw_json).ok()?;
    let (name, params) = template_parts(&template)?;
    if name != "map" {
        return None;
    }
    let number = |key: &str| param(params, key).and_then(|value| value.parse::<f64>().ok());
    let shape = param(params, "mtype")?.to_ascii_lowercase();
    let [min_x, min_y, max_x, max_y] = match shape.as_str() {
        "square" | "rectangle" => {
            let r = number("r");
            let (x, y) = match r {
                Some(r) if r.fract() > 0.0 => (x + 0.5, y + 0.5),
                _ => (x, y),
            };
            let side =
                |key: &str, alias: &str| number(key).or_else(|| number(alias)).unwrap_or(20.0);
            let (width, height) = (side("rectX", "squareX"), side("rectY", "squareY"));
            let (half_x, half_y) = (
                r.unwrap_or((width / 2.0).floor()),
                r.unwrap_or((height / 2.0).floor()),
            );
            let odd = |side: f64| if side % 2.0 > 0.0 { 1.0 } else { 0.0 };
            [
                x - half_x,
                y - half_y,
                x + half_x + odd(width),
                y + half_y + odd(height),
            ]
        }
        "circle" => {
            let r = number("r").unwrap_or(10.0);
            [x - r, y - r, x + r, y + r]
        }
        "polygon" => bounds(
            params
                .iter()
                .filter(|(key, _)| key.parse::<usize>().is_ok())
                .filter_map(|(_, value)| {
                    parse_coordinate(value.get("wt")?.as_str()?).ok().flatten()
                })
                .map(|vertex| (vertex.x, vertex.y)),
        )?,
        _ => return None,
    };
    Some(SpawnArea {
        shape,
        min_x,
        min_y,
        max_x,
        max_y,
    })
}

/// The first line of a template parameter, like Kotlin's `readField` on `LocLine`.
fn template_text(params: &Map<String, Value>, name: &str) -> Option<String> {
    let (key, value) = params
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))?;
    let text = value.get("wt")?.as_str()?;
    let line = text.lines().next().unwrap_or("").trim();
    (!line.is_empty()).then(|| line.to_string()).inspect(|_| {
        let _ = key;
    })
}

/// The stored Parsoid HTML of one Wiki page, for infobox id parsing.
pub(crate) fn page_html(connection: &Connection, page_id: i64) -> Result<String> {
    let compressed: Vec<u8> = connection.query_row(
        "SELECT raw_content_zstd FROM pages WHERE id = ?1",
        [page_id],
        |row| row.get(0),
    )?;
    let html =
        zstd::stream::decode_all(compressed.as_slice()).context("decode stored page HTML")?;
    String::from_utf8(html).context("decode stored page HTML as UTF-8")
}

fn required_i32(object: &Map<String, Value>, field: &str, index: usize) -> Result<i32> {
    let value = object
        .get(field)
        .and_then(Value::as_i64)
        .with_context(|| format!("mejrs row {index} has no integer {field}"))?;
    i32::try_from(value).with_context(|| format!("mejrs row {index} {field} is out of range"))
}

fn required_u32(object: &Map<String, Value>, field: &str, index: usize) -> Result<u32> {
    let value = object
        .get(field)
        .and_then(Value::as_u64)
        .with_context(|| format!("mejrs row {index} has no nonnegative integer {field}"))?;
    u32::try_from(value).with_context(|| format!("mejrs row {index} {field} is out of range"))
}

/// Infobox templates whose ids name what a page's spawn lines place.
const NPC_INFOBOXES: &[&str] = &["infobox npc", "infobox monster"];
const ITEM_INFOBOXES: &[&str] = &["infobox item"];
const OBJECT_INFOBOXES: &[&str] = &["infobox scenery"];
/// `{{Map}}` features that mark where something stands: pins and dots are tiles;
/// squares, rectangles, and circles are areas centred on their point (Module:Map);
/// a polygon outlines an area. Lines are routes, so they place nothing.
const PLACEMENT_FEATURES: &[&str] = &["pin", "dot", "square", "rectangle", "circle", "polygon"];

fn parse_wiki_page(title: &str, html: &str) -> Result<Vec<Spawn>> {
    let templates = templates(html)?;
    let npc_ids = PageIds::new(&templates, NPC_INFOBOXES);
    let item_ids = PageIds::new(&templates, ITEM_INFOBOXES);
    let object_ids = PageIds::new(&templates, OBJECT_INFOBOXES);
    let mut spawns = Vec::new();

    for template in &templates {
        let Some((name, params)) = template_parts(template) else {
            continue;
        };
        let (entity_type, ids) = match name.as_str() {
            "locline" | "map" => ("npc", &npc_ids),
            "itemspawnline" => ("item", &item_ids),
            "objectlocline" => ("object", &object_ids),
            _ => continue,
        };
        if param(params, "mtype").is_some_and(|value| !value.eq_ignore_ascii_case("pin")) {
            continue;
        }
        let plane = integer_param(params, "plane")?.unwrap_or(0);
        let map_id = integer_param(params, "mapID")?;
        let spawn_name = display_name(param(params, "name"), title);
        let location = display_location(param(params, "location"));
        let contextual_id = ids.resolve(param(params, "version"));
        for coordinate in
            coordinates(params).with_context(|| format!("parse {name} coordinates on {title}"))?
        {
            if name == "map" && coordinate.npc_id.is_none() {
                continue;
            }
            spawns.push(Spawn {
                entity_type,
                entity_id: coordinate.npc_id.or(contextual_id),
                name: spawn_name.clone(),
                x: coordinate.x,
                y: coordinate.y,
                plane,
                map_id,
                location: location.clone(),
                raw_json: serde_json::to_string(template)?,
            });
        }
    }
    for (entity_type, infoboxes) in [("npc", NPC_INFOBOXES), ("object", OBJECT_INFOBOXES)] {
        if !spawns.iter().any(|spawn| spawn.entity_type == entity_type) {
            spawns.extend(infobox_map_spawns(
                title,
                &templates,
                infoboxes,
                entity_type,
            )?);
        }
    }
    Ok(spawns)
}

/// A placement's display name: the template's `name`, else the page title.
fn display_name(name: Option<&str>, title: &str) -> String {
    name.map(wikitext::clean)
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| title.to_string())
}

fn display_location(location: Option<&str>) -> Option<String> {
    location
        .map(wikitext::clean)
        .filter(|location| !location.is_empty())
}

/// Placements from infobox `map`/`mapN` parameters, whose `{{Map}}` wikitext Parsoid
/// leaves unparsed, for pages whose spawn tables list no `entity_type` rows.
fn infobox_map_spawns(
    title: &str,
    templates: &[Value],
    infoboxes: &[&str],
    entity_type: &'static str,
) -> Result<Vec<Spawn>> {
    let mut spawns = Vec::new();
    for template in templates {
        let Some((name, params)) = template_parts(template) else {
            continue;
        };
        if !infoboxes.contains(&name.as_str()) {
            continue;
        }
        let ids = PageIds::new(std::slice::from_ref(template), infoboxes);
        let mut maps = params
            .iter()
            .filter_map(|(key, value)| {
                let version = match key.strip_prefix("map")? {
                    "" => None,
                    number => Some(number.parse::<u32>().ok()?),
                };
                Some((version, value.get("wt")?.as_str()?))
            })
            .collect::<Vec<_>>();
        maps.sort_by_key(|(version, _)| *version);
        for (version, map) in maps {
            let versioned = |key: &str| {
                version
                    .and_then(|number| param(params, &format!("{key}{number}")))
                    .or_else(|| param(params, key))
            };
            let entity_id = ids.for_version(version);
            let location = display_location(versioned("location"));
            for call in wikitext::inline_templates(map) {
                let Some(feature) = map_feature(&call) else {
                    continue;
                };
                let raw_json = serde_json::to_string(&parsoid_template(&call))?;
                let spawn_name = display_name(feature.name.or_else(|| versioned("name")), title);
                for point in feature.points {
                    spawns.push(Spawn {
                        entity_type,
                        entity_id: point.npc_id.or(entity_id),
                        name: spawn_name.clone(),
                        x: point.x,
                        y: point.y,
                        plane: feature.plane,
                        map_id: feature.map_id,
                        location: location.clone(),
                        raw_json: raw_json.clone(),
                    });
                }
            }
        }
    }
    Ok(spawns)
}

/// The placements one `{{Map}}` call marks.
struct MapFeature<'a> {
    name: Option<&'a str>,
    plane: i32,
    map_id: Option<i32>,
    /// Every point of a single-point feature; a polygon's bounds centre.
    points: Vec<Coordinate>,
}

/// A `{{Map}}` call that places something, per [`PLACEMENT_FEATURES`]; unreadable
/// points are skipped, since infobox maps are free-form.
fn map_feature<'a>(call: &wikitext::InlineTemplate<'a>) -> Option<MapFeature<'a>> {
    if call.name != "map" {
        return None;
    }
    let named = |key: &str| {
        call.named
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(key))
            .map(|(_, value)| value.trim())
    };
    let mtype = named("mtype").unwrap_or("pin").to_ascii_lowercase();
    if !PLACEMENT_FEATURES.contains(&mtype.as_str()) {
        return None;
    }
    let plane = named("plane").map_or(Some(0), |plane| plane.parse().ok())?;
    if !(0..=3).contains(&plane) {
        return None;
    }
    let mut points = call
        .positional
        .iter()
        .filter_map(|value| parse_coordinate(value).ok().flatten())
        .collect::<Vec<_>>();
    if points.is_empty() {
        let x = named("x")?.parse().ok()?;
        let y = named("y")?.parse().ok()?;
        points.push(Coordinate { x, y, npc_id: None });
    }
    if mtype == "polygon" {
        let [min_x, min_y, max_x, max_y] = bounds(points.iter().map(|point| (point.x, point.y)))?;
        points = vec![Coordinate {
            x: ((min_x + max_x) / 2.0).floor(),
            y: ((min_y + max_y) / 2.0).floor(),
            npc_id: None,
        }];
    }
    Some(MapFeature {
        name: named("name").filter(|name| !name.is_empty()),
        plane,
        map_id: named("mapID").and_then(|map_id| map_id.parse().ok()),
        points,
    })
}

/// Min x, min y, max x, max y of some points; `None` without points.
fn bounds(points: impl Iterator<Item = (f64, f64)>) -> Option<[f64; 4]> {
    points.fold(None, |bounds, (x, y)| {
        Some(match bounds {
            None => [x, y, x, y],
            Some([min_x, min_y, max_x, max_y]) => {
                [min_x.min(x), min_y.min(y), max_x.max(x), max_y.max(y)]
            }
        })
    })
}

/// Extracts every template from stored Parsoid HTML, in document order.
pub(crate) fn templates(html: &str) -> Result<Vec<Value>> {
    let code = Wikicode::new(html);
    let mut templates = Vec::new();
    for node in code.select("[data-mw]") {
        templates.extend(node_templates(&node)?);
    }
    Ok(templates)
}

/// The templates transcluded by one node's Parsoid `data-mw`, in part order. A
/// `{{Switch infobox}}` is followed by the templates of its `itemN` tabs, each tagged
/// `"switch": "<textN>"`, because Parsoid leaves those as parameter wikitext.
pub(crate) fn node_templates(node: &Wikinode) -> Result<Vec<Value>> {
    let attributes = attrs(node);
    let Some(data) = attributes.get("data-mw") else {
        return Ok(Vec::new());
    };
    let value: Value = serde_json::from_str(data).context("decode Parsoid data-mw")?;
    let Some(parts) = value.get("parts").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut templates = Vec::new();
    for template in parts.iter().filter_map(|part| part.get("template")) {
        templates.push(template.clone());
        if let Some((name, params)) = template_parts(template)
            && name == "switch infobox"
        {
            templates.extend(switch_tabs(params));
        }
    }
    Ok(templates)
}

/// The templates in a `{{Switch infobox}}`'s `itemN` tabs, in tab order, shaped like
/// Parsoid templates and tagged with their tab's label (`textN`).
fn switch_tabs(params: &Map<String, Value>) -> Vec<Value> {
    let mut tabs = params
        .keys()
        .filter_map(|key| key.strip_prefix("item")?.parse::<usize>().ok())
        .collect::<Vec<_>>();
    tabs.sort_unstable();
    let mut templates = Vec::new();
    for tab in tabs {
        let Some(item) = param(params, &format!("item{tab}")) else {
            continue;
        };
        let label = param(params, &format!("text{tab}"))
            .map(wikitext::clean)
            .filter(|label| !label.is_empty())
            .unwrap_or_else(|| format!("Version {tab}"));
        for call in wikitext::inline_templates(item) {
            let mut template = parsoid_template(&call);
            template["switch"] = json!(label);
            templates.push(template);
        }
    }
    templates
}

/// A wikitext template call shaped like a Parsoid `data-mw` template: positional
/// arguments keyed `1`, `2`, … beside the named ones.
fn parsoid_template(call: &wikitext::InlineTemplate<'_>) -> Value {
    let mut params = Map::new();
    for (index, value) in call.positional.iter().enumerate() {
        params.insert((index + 1).to_string(), json!({ "wt": value }));
    }
    for (key, value) in &call.named {
        params.insert((*key).to_string(), json!({ "wt": value }));
    }
    json!({ "target": { "wt": call.name }, "params": params })
}

/// A template's lowercase name, without any `Template:` prefix, and its parameters.
pub(crate) fn template_parts(template: &Value) -> Option<(String, &Map<String, Value>)> {
    let name = template
        .get("target")?
        .get("wt")?
        .as_str()?
        .trim()
        .trim_start_matches("Template:")
        .trim()
        .to_ascii_lowercase();
    Some((name, template.get("params")?.as_object()?))
}

fn param<'a>(params: &'a Map<String, Value>, name: &str) -> Option<&'a str> {
    params.get(name)?.get("wt")?.as_str().map(str::trim)
}

fn integer_param(params: &Map<String, Value>, name: &str) -> Result<Option<i32>> {
    param(params, name)
        .map(|value| {
            value
                .split_once("<!--")
                .map_or(value, |(visible, _)| visible)
                .trim()
        })
        .filter(|value| !value.is_empty())
        .map(|value| {
            value
                .parse()
                .with_context(|| format!("parse {name}={value}"))
        })
        .transpose()
}

/// The ids one kind of infobox declares on a page, for naming what a spawn line places.
struct PageIds {
    /// Every declared id, or `None` when an id parameter is unreadable: dropping it could
    /// leave one id that looks unambiguous but is not, so nothing is guessed.
    all: Option<BTreeSet<u32>>,
    groups: Vec<IdGroup>,
}

/// One infobox `id`/`idN` parameter.
struct IdGroup {
    /// `N` of `idN`; `None` for a bare `id`.
    number: Option<u32>,
    /// Lowercase names a spawn line's `version` may use for it: the `versionN` label,
    /// and the `{{Switch infobox}}` tab label of an infobox nested in a tab.
    labels: Vec<String>,
    /// Its ids; `None` when the value is not a comma-separated integer list.
    ids: Option<BTreeSet<u32>>,
}

impl PageIds {
    fn new(templates: &[Value], infoboxes: &[&str]) -> Self {
        let mut groups = Vec::new();
        for template in templates {
            let Some((name, params)) = template_parts(template) else {
                continue;
            };
            if !infoboxes.contains(&name.as_str()) {
                continue;
            }
            let tab = template.get("switch").and_then(Value::as_str);
            for (key, value) in params {
                let (Some(label), Some(text)) =
                    (id_label(key), value.get("wt").and_then(Value::as_str))
                else {
                    continue;
                };
                let number = match label {
                    IdLabel::Bare => None,
                    IdLabel::Versioned(number) => Some(number),
                };
                let version = number
                    .and_then(|number| param(params, &format!("version{number}")))
                    .map(wikitext::clean);
                let labels = version
                    .into_iter()
                    .chain(tab.map(str::to_string))
                    .map(|label| label.to_lowercase())
                    .filter(|label| !label.is_empty())
                    .collect();
                groups.push(IdGroup {
                    number,
                    labels,
                    ids: id_set(text),
                });
            }
        }
        let all = groups.iter().try_fold(BTreeSet::new(), |mut all, group| {
            all.extend(group.ids.as_ref()?);
            Some(all)
        });
        Self { all, groups }
    }

    /// The page-wide id: the only id the infoboxes declare.
    fn single(&self) -> Option<u32> {
        single_id(self.all.as_ref()?)
    }

    /// The id of infobox version `number` (`idN`), else the page-wide id.
    fn for_version(&self, number: Option<u32>) -> Option<u32> {
        match number.and_then(|number| self.union(|group| group.number == Some(number))) {
            Some(ids) => single_id(ids.as_ref()?),
            None => self.single(),
        }
    }

    /// The id a spawn line's `version` names: a `versionN` or switch-tab label, a declared
    /// id, or an `idN` number, and every comma-separated part must agree on one id. A
    /// missing `version`, or one naming nothing on the page, falls back to the page-wide id.
    fn resolve(&self, version: Option<&str>) -> Option<u32> {
        let Some(version) = version
            .map(|version| {
                version
                    .split_once("<!--")
                    .map_or(version, |(visible, _)| visible)
                    .trim()
            })
            .filter(|version| !version.is_empty())
        else {
            return self.single();
        };
        let ids = match self.named(version) {
            Some(ids) => ids,
            None => {
                let mut ids = Some(BTreeSet::new());
                for part in version
                    .split(',')
                    .map(str::trim)
                    .filter(|part| !part.is_empty())
                {
                    match self.named(part) {
                        None => return self.single(),
                        Some(None) => ids = None,
                        Some(Some(found)) => {
                            if let Some(ids) = &mut ids {
                                ids.extend(found);
                            }
                        }
                    }
                }
                ids
            }
        };
        single_id(ids.as_ref()?)
    }

    /// The ids one `version` part names (`Some(None)` when they are unreadable), or `None`
    /// when it names nothing on the page.
    fn named(&self, part: &str) -> Option<Option<BTreeSet<u32>>> {
        let label = part.to_lowercase();
        if let Some(ids) = self.union(|group| group.labels.contains(&label)) {
            return Some(ids);
        }
        let number = part.parse::<u32>().ok()?;
        if self.all.as_ref().is_some_and(|all| all.contains(&number)) {
            return Some(Some(BTreeSet::from([number])));
        }
        self.union(|group| group.number == Some(number))
    }

    /// The ids of every group `wanted` selects (`Some(None)` when one is unreadable), or
    /// `None` when it selects none.
    fn union(&self, wanted: impl Fn(&IdGroup) -> bool) -> Option<Option<BTreeSet<u32>>> {
        let mut selected = self.groups.iter().filter(|group| wanted(group)).peekable();
        selected.peek()?;
        Some(selected.try_fold(BTreeSet::new(), |mut ids, group| {
            ids.extend(group.ids.as_ref()?);
            Some(ids)
        }))
    }
}

/// A comma-separated id list (a trailing comment dropped, blank parts skipped); `None`
/// when any part is not an integer.
fn id_set(value: &str) -> Option<BTreeSet<u32>> {
    value
        .split_once("<!--")
        .map_or(value, |(visible, _)| visible)
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(|part| part.parse().ok())
        .collect()
}

/// The one id in a set, or `None` when choosing would be a guess.
fn single_id(ids: &BTreeSet<u32>) -> Option<u32> {
    ids.first().copied().filter(|_| ids.len() == 1)
}

/// An infobox `id`/`idN` parameter label, matching Kotlin's case-insensitive regex.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IdLabel {
    Bare,
    Versioned(u32),
}

fn id_label(key: &str) -> Option<IdLabel> {
    if key.eq_ignore_ascii_case("id") {
        return Some(IdLabel::Bare);
    }
    let suffix = key.strip_prefix("id").or_else(|| key.strip_prefix("ID"))?;
    (!suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| IdLabel::Versioned(suffix.parse::<u32>().unwrap_or(u32::MAX)))
}

/// One `id`/`idN` line with its parsed ids, mirroring `WikiInfoboxNpcIds`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct InfoboxIdLine {
    pub label: String,
    pub npc_ids: Vec<u32>,
}

/// Parses `id`/`idN` lines from Infobox Monster/NPC templates in stored Parsoid HTML.
///
/// Within one infobox, versioned `idN` lines sort numerically and take precedence over a
/// bare `id` line, exactly like Kotlin's `WikiInfoboxNpcIds.parseMonsterIdLines`. An
/// infobox in a `{{Switch infobox}}` tab appends the tab label to its lines' labels.
pub(crate) fn infobox_id_lines(templates: &[Value]) -> Vec<InfoboxIdLine> {
    let mut lines = Vec::new();
    for template in templates {
        let Some((name, params)) = template_parts(template) else {
            continue;
        };
        if !NPC_INFOBOXES.contains(&name.as_str()) {
            continue;
        }
        let mut versioned = Vec::new();
        let mut bare = None;
        for (key, value) in params {
            let (Some(label), Some(text)) =
                (id_label(key), value.get("wt").and_then(Value::as_str))
            else {
                continue;
            };
            let ids = parse_id_list(text);
            if ids.is_empty() {
                continue;
            }
            match label {
                IdLabel::Versioned(number) => versioned.push((number, ids)),
                IdLabel::Bare => {
                    bare.get_or_insert(ids);
                }
            }
        }
        versioned.sort_by_key(|(number, _)| *number);
        let tab = template.get("switch").and_then(Value::as_str);
        let label = |base: String| match tab {
            Some(tab) => format!("{base} ({tab})"),
            None => base,
        };
        if versioned.is_empty() {
            lines.extend(bare.map(|npc_ids| InfoboxIdLine {
                label: label("id".to_string()),
                npc_ids,
            }));
        } else {
            lines.extend(
                versioned
                    .into_iter()
                    .map(|(number, npc_ids)| InfoboxIdLine {
                        label: label(format!("id{number}")),
                        npc_ids,
                    }),
            );
        }
    }
    lines
}

/// Splits a comma-separated id list, dropping blank and non-integer parts like Kotlin.
fn parse_id_list(raw: &str) -> Vec<u32> {
    raw.split(',')
        .filter_map(|part| {
            let part = part.trim();
            (!part.is_empty())
                .then(|| part.parse::<u32>().ok())
                .flatten()
        })
        .collect()
}

#[derive(Debug)]
struct Coordinate {
    x: f64,
    y: f64,
    npc_id: Option<u32>,
}

fn coordinates(params: &Map<String, Value>) -> Result<Vec<Coordinate>> {
    let mut values = params
        .iter()
        .filter_map(|(key, value)| Some((key.parse::<usize>().ok()?, value.get("wt")?.as_str()?)))
        .collect::<Vec<_>>();
    values.sort_by_key(|(index, _)| *index);
    values
        .into_iter()
        .filter_map(|(_, value)| {
            match parse_coordinate(value).with_context(|| format!("parse coordinate {value:?}")) {
                Ok(Some(coordinate)) => Some(Ok(coordinate)),
                Ok(None) => None,
                Err(error) => Some(Err(error)),
            }
        })
        .collect()
}

fn parse_coordinate(value: &str) -> Result<Option<Coordinate>> {
    let value = value
        .split_once("<!--")
        .map_or(value, |(visible, _)| visible);
    let mut plain = Vec::new();
    let mut x = None;
    let mut y = None;
    let mut npc_id = None;
    for part in value.trim().split(',').map(str::trim) {
        if let Some((key, value)) = part.split_once(':') {
            match key.trim().to_ascii_lowercase().as_str() {
                "x" => x = Some(value.trim().parse().context("parse coordinate x")?),
                "y" => {
                    y = Some(
                        value
                            .trim()
                            .parse()
                            .with_context(|| format!("parse coordinate y={value}"))?,
                    )
                }
                "npcid" => npc_id = Some(value.trim().parse().context("parse coordinate npcid")?),
                _ => {}
            }
        } else if let Ok(value) = part.parse::<f64>() {
            plain.push(value);
        }
    }
    let x = x.or_else(|| plain.first().copied());
    let y = y.or_else(|| plain.get(1).copied());
    Ok(match (x, y) {
        (Some(x), Some(y)) => Some(Coordinate { x, y, npc_id }),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::{Connection, params};

    #[test]
    fn applies_single_infobox_monster_id_to_npc_spawns() {
        let html = r#"<html><body>
          <span data-mw='{"parts":[
            {"template":{"target":{"wt":"Infobox Monster"},"params":{"name":{"wt":"Scorpia"},"id":{"wt":"6615"}}}},
            {"template":{"target":{"wt":"LocLine"},"params":{"name":{"wt":"Scorpia"},"1":{"wt":"x:3233,y:10341"}}}}
          ]}'></span>
        </body></html>"#;

        let spawns = parse_wiki_page("Scorpia", html).unwrap();

        assert_eq!(spawns.len(), 1);
        assert_eq!(spawns[0].entity_type, "npc");
        assert_eq!(spawns[0].entity_id, Some(6615));
    }

    #[test]
    fn leaves_comma_separated_monster_ids_unresolved() {
        let html = r#"<html><body>
          <span data-mw='{"parts":[
            {"template":{"target":{"wt":"Infobox Monster"},"params":{"name":{"wt":"King Black Dragon"},"id":{"wt":"239,2642"}}}},
            {"template":{"target":{"wt":"LocLine"},"params":{"name":{"wt":"King Black Dragon"},"1":{"wt":"x:3109,y:10265"}}}}
          ]}'></span>
        </body></html>"#;

        let spawns = parse_wiki_page("King Black Dragon", html).unwrap();

        assert_eq!(spawns.len(), 1);
        assert_eq!(spawns[0].entity_id, None);
    }

    #[test]
    fn parses_versioned_infobox_id_lines_in_numeric_order() {
        let html = r#"<html><body>
          <span data-mw='{"parts":[
            {"template":{"target":{"wt":"Infobox Monster"},"params":{"name":{"wt":"Man"},"id10":{"wt":"3014"},"id1":{"wt":"3106,6818,6987"},"id2":{"wt":"3107,6988"},"id9":{"wt":"3652"}}}}
          ]}'></span>
        </body></html>"#;

        let lines = infobox_id_lines(&templates(html).unwrap());

        assert_eq!(
            lines
                .iter()
                .map(|line| line.label.clone())
                .collect::<Vec<_>>(),
            ["id1", "id2", "id9", "id10"]
        );
        assert_eq!(
            lines
                .into_iter()
                .map(|line| line.npc_ids)
                .collect::<Vec<_>>(),
            [
                vec![3106, 6818, 6987],
                vec![3107, 6988],
                vec![3652],
                vec![3014]
            ]
        );
    }

    #[test]
    fn parses_bare_infobox_id_and_prefers_versioned_ids() {
        let html = r#"<html><body>
          <span data-mw='{"parts":[
            {"template":{"target":{"wt":"Infobox NPC"},"params":{"name":{"wt":"Rat"},"id":{"wt":"47"}}}}
          ]}'></span>
        </body></html>"#;
        let lines = infobox_id_lines(&templates(html).unwrap());
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].label, "id");
        assert_eq!(lines[0].npc_ids, [47]);

        let html = r#"<html><body>
          <span data-mw='{"parts":[
            {"template":{"target":{"wt":"Infobox NPC"},"params":{"id1":{"wt":"1,2"},"id":{"wt":"99"}}}}
          ]}'></span>
        </body></html>"#;
        let lines = infobox_id_lines(&templates(html).unwrap());
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].label, "id1");
    }

    #[test]
    fn keeps_multi_version_wiki_npcs_unresolved_but_uses_coordinate_npcid() {
        let html = r#"<html><body>
          <span data-mw='{"parts":[
            {"template":{"target":{"wt":"Infobox NPC"},"params":{"name":{"wt":"Citizen"},"id1":{"wt":"13164"},"id2":{"wt":"13165"}}}},
            {"template":{"target":{"wt":"LocLine"},"params":{"name":{"wt":"Citizen"},"plane":{"wt":"0"},"mapID":{"wt":"-1"},"1":{"wt":"x:1763,y:3068"}}}},
            {"template":{"target":{"wt":"Map"},"params":{"name":{"wt":"Gregg"},"mtype":{"wt":"pin"},"1":{"wt":"3105,3259,npcid:10638"}}}}
          ]}'></span>
        </body></html>"#;

        let spawns = parse_wiki_page("Citizen (Civitas illa Fortis)", html).unwrap();

        assert_eq!(spawns.len(), 2);
        assert_eq!(spawns[0].entity_type, "npc");
        assert_eq!(spawns[0].entity_id, None);
        assert_eq!(
            (spawns[0].x, spawns[0].y, spawns[0].plane),
            (1763.0, 3068.0, 0)
        );
        assert_eq!(spawns[0].map_id, Some(-1));
        assert_eq!(spawns[1].entity_id, Some(10638));
        assert_eq!(
            (spawns[1].x, spawns[1].y, spawns[1].plane),
            (3105.0, 3259.0, 0)
        );
    }

    #[test]
    fn names_objects_from_infobox_scenery_versions_without_guessing() {
        let html = r#"<html><body>
          <span data-mw='{"parts":[
            {"template":{"target":{"wt":"Infobox Item"},"params":{"id":{"wt":"1205"}}}},
            {"template":{"target":{"wt":"Infobox Scenery"},"params":{"version1":{"wt":"Double"},"version2":{"wt":"Single"},"version3":{"wt":"Pair"},"id1":{"wt":"15214"},"id2":{"wt":"15215"},"id3":{"wt":"15216,15217"}}}},
            {"template":{"target":{"wt":"ItemSpawnLine"},"params":{"name":{"wt":"Bronze dagger"},"plane":{"wt":"1"},"1":{"wt":"1624,3166,qty:1"}}}},
            {"template":{"target":{"wt":"ObjectLocLine"},"params":{"version":{"wt":"single"},"1":{"wt":"1,1"}}}},
            {"template":{"target":{"wt":"ObjectLocLine"},"params":{"version":{"wt":"1"},"1":{"wt":"2,2"}}}},
            {"template":{"target":{"wt":"ObjectLocLine"},"params":{"version":{"wt":"15215"},"1":{"wt":"3,3"}}}},
            {"template":{"target":{"wt":"ObjectLocLine"},"params":{"version":{"wt":"15214, 15215"},"1":{"wt":"4,4"}}}},
            {"template":{"target":{"wt":"ObjectLocLine"},"params":{"version":{"wt":"Pair"},"1":{"wt":"5,5"}}}},
            {"template":{"target":{"wt":"ObjectLocLine"},"params":{"version":{"wt":"24"},"1":{"wt":"6,6"}}}}
          ]}'></span>
        </body></html>"#;

        let spawns = parse_wiki_page("Steam Vent", html).unwrap();

        assert_eq!(
            (spawns[0].entity_type, spawns[0].entity_id, spawns[0].plane),
            ("item", Some(1205), 1)
        );
        assert_eq!(
            spawns[1..]
                .iter()
                .map(|spawn| (spawn.entity_type, spawn.entity_id))
                .collect::<Vec<_>>(),
            [
                ("object", Some(15215)),
                ("object", Some(15214)),
                ("object", Some(15215)),
                ("object", None),
                ("object", None),
                ("object", None),
            ],
            "a version label, an idN number, and a declared id name one object; two ids, \
             and a number the page never declares, name none"
        );

        let html = r#"<html><body><span data-mw='{"parts":[
          {"template":{"target":{"wt":"Infobox NPC"},"params":{"id":{"wt":"23"}}}},
          {"template":{"target":{"wt":"LocLine"},"params":{"version":{"wt":"24"},"1":{"wt":"1,1"}}}}
        ]}'></span></body></html>"#;
        assert_eq!(
            parse_wiki_page("Monkey (magic carpet)", html).unwrap()[0].entity_id,
            Some(23),
            "an unrecognised version falls back to the page-wide id"
        );
    }

    #[test]
    fn places_infobox_maps_only_for_pages_without_spawn_lines() {
        let brundt = r#"<html><body><span data-mw='{"parts":[
          {"template":{"target":{"wt":"Infobox NPC"},"params":{"name":{"wt":"Brundt the Chieftain"},"location":{"wt":"[[Rellekka Longhall Bar]]"},"id":{"wt":"9263"},
            "map":{"wt":"{{Map|name=Brundt the Chieftain|2659,3670|rectX=8|rectY=12|mtype=rectangle}}"},
            "map2":{"wt":"{{Map|3208,3226|3214,3226|3214,3218|mtype=polygon|plane=1}}"},
            "map3":{"wt":"{{Map|1,1|2,2|mtype=line}}"}}}}
        ]}'></span></body></html>"#;
        let spawns = parse_wiki_page("Brundt the Chieftain", brundt).unwrap();
        let placed = spawns
            .iter()
            .map(|spawn| {
                (
                    spawn.entity_id,
                    spawn.name.as_str(),
                    spawn.x,
                    spawn.y,
                    spawn.plane,
                    spawn.location.as_deref(),
                    spawn_area(&spawn.raw_json, spawn.x, spawn.y)
                        .map(|area| (area.shape, area.min_x, area.min_y, area.max_x, area.max_y)),
                )
            })
            .collect::<Vec<_>>();
        let rectangle = Some(("rectangle".to_string(), 2655.0, 3664.0, 2663.0, 3676.0));
        let polygon = Some(("polygon".to_string(), 3208.0, 3218.0, 3214.0, 3226.0));
        assert_eq!(
            placed,
            [
                (
                    Some(9263),
                    "Brundt the Chieftain",
                    2659.0,
                    3670.0,
                    0,
                    Some("Rellekka Longhall Bar"),
                    rectangle
                ),
                (
                    Some(9263),
                    "Brundt the Chieftain",
                    3211.0,
                    3222.0,
                    1,
                    Some("Rellekka Longhall Bar"),
                    polygon
                ),
            ],
            "an area stands at its centre with its bounds; a line places nothing"
        );

        let saba = r#"<html><body><span data-mw='{"parts":[
          {"template":{"target":{"wt":"Switch infobox"},"params":{
            "text1":{"wt":"Cave"},"item1":{"wt":"{{Infobox NPC\n|name=Saba\n|id=4093\n|map={{Map|x=2270|y=4759|r=4|mapID=-1|mtype=square}}\n}}"},
            "text2":{"wt":"Digsite"},"item2":{"wt":"{{Infobox NPC|name=Saba|id=4094|map={{Map|3365,3429|3366,3425|mtype=pin}}}}"}}}}
        ]}'></span></body></html>"#;
        let spawns = parse_wiki_page("Saba", saba).unwrap();
        assert_eq!(
            spawns
                .iter()
                .map(|spawn| (spawn.entity_id, spawn.x, spawn.y, spawn.map_id))
                .collect::<Vec<_>>(),
            [
                (Some(4093), 2270.0, 4759.0, Some(-1)),
                (Some(4094), 3365.0, 3429.0, None),
                (Some(4094), 3366.0, 3425.0, None),
            ],
            "each switch tab's infobox names its own map's npc"
        );
        assert_eq!(
            spawn_area(&spawns[0].raw_json, 2270.0, 4759.0),
            Some(SpawnArea {
                shape: "square".to_string(),
                min_x: 2266.0,
                min_y: 4755.0,
                max_x: 2274.0,
                max_y: 4763.0,
            })
        );
        assert_eq!(spawn_area(&spawns[1].raw_json, 3365.0, 3429.0), None);
        assert_eq!(
            infobox_id_lines(&templates(saba).unwrap())
                .into_iter()
                .map(|line| line.label)
                .collect::<Vec<_>>(),
            ["id (Cave)", "id (Digsite)"]
        );

        let lined = r#"<html><body><span data-mw='{"parts":[
          {"template":{"target":{"wt":"Infobox NPC"},"params":{"id":{"wt":"47"},"map":{"wt":"{{Map|3200,3200|mtype=pin}}"}}}},
          {"template":{"target":{"wt":"LocLine"},"params":{"1":{"wt":"3100,3100"}}}}
        ]}'></span></body></html>"#;
        let spawns = parse_wiki_page("Rat", lined).unwrap();
        assert_eq!(
            spawns
                .iter()
                .map(|spawn| (spawn.x, spawn.y))
                .collect::<Vec<_>>(),
            [(3100.0, 3100.0)],
            "spawn lines outrank the infobox map"
        );
    }

    #[test]
    fn stores_display_text_for_names_and_locations() {
        let html = r#"<html><body><span data-mw='{"parts":[
          {"template":{"target":{"wt":"LocLine"},"params":{"name":{"wt":"Hobgoblin{{^|id=3049}}"},"location":{"wt":"[[Tree Gnome Stronghold|Stronghold]], {{FloorNumber|uk=1}}<ref group=n>Upstairs</ref>"},"1":{"wt":"2400,3400"}}}},
          {"template":{"target":{"wt":"ObjectLocLine"},"params":{"name":{"wt":""},"location":{"wt":"[[Cam Torum]] <small>(Basement)</small>"},"1":{"wt":"1400,9500"}}}}
        ]}'></span></body></html>"#;

        let spawns = parse_wiki_page("Washbasin", html).unwrap();

        assert_eq!(
            spawns
                .iter()
                .map(|spawn| (spawn.name.as_str(), spawn.location.as_deref()))
                .collect::<Vec<_>>(),
            [
                ("Hobgoblin", Some("Stronghold, 1st floor")),
                ("Washbasin", Some("Cam Torum (Basement)")),
            ]
        );
    }

    #[test]
    fn ignores_commented_out_wiki_coordinates() {
        let html = r#"<html><body><span data-mw='{"parts":[
          {"template":{"target":{"wt":"LocLine"},"params":{"name":{"wt":"Fire giant"},"plane":{"wt":"0\n<!-- note -->"},"1":{"wt":"x:2643,y:9563\n<!--|x:2564,y:9543|x:2566,y:9551 -->"}}}}
        ]}'></span></body></html>"#;

        let spawns = parse_wiki_page("Fire giant", html).unwrap();

        assert_eq!(spawns.len(), 1);
        assert_eq!((spawns[0].x, spawns[0].y), (2643.0, 9563.0));
    }

    #[test]
    fn preserves_fractional_wiki_map_coordinates() {
        let html = r#"<html><body><span data-mw='{"parts":[
          {"template":{"target":{"wt":"Infobox NPC"},"params":{"id":{"wt":"7416"}}}},
          {"template":{"target":{"wt":"LocLine"},"params":{"name":{"wt":"Obor"},"1":{"wt":"x:3091.5,y:9799"}}}}
        ]}'></span></body></html>"#;

        let spawns = parse_wiki_page("Obor", html).unwrap();

        assert_eq!((spawns[0].x, spawns[0].y), (3091.5, 9799.0));
    }

    #[test]
    fn treats_empty_optional_numeric_params_as_absent() {
        let html = r#"<html><body><span data-mw='{"parts":[
          {"template":{"target":{"wt":"LocLine"},"params":{"name":{"wt":"Citizen"},"plane":{"wt":""},"mapID":{"wt":""},"1":{"wt":"1763,3068"}}}}
        ]}'></span></body></html>"#;

        let spawns = parse_wiki_page("Citizen", html).unwrap();

        assert_eq!(spawns[0].plane, 0);
        assert_eq!(spawns[0].map_id, None);
    }

    #[test]
    fn rebuilds_wiki_spawns_from_lossless_parsoid_html() {
        let mut connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE pages(
                   id INTEGER PRIMARY KEY,
                   source_kind TEXT NOT NULL,
                   title TEXT NOT NULL,
                   revision_id INTEGER NOT NULL,
                   revision_url TEXT NOT NULL,
                   raw_content_zstd BLOB NOT NULL
                 );",
            )
            .unwrap();
        let html = r#"<html><body><span data-mw='{"parts":[
          {"template":{"target":{"wt":"Infobox NPC"},"params":{"id":{"wt":"13164"}}}},
          {"template":{"target":{"wt":"LocLine"},"params":{"name":{"wt":"Citizen"},"mapID":{"wt":"-1"},"1":{"wt":"x:1763,y:3068"}}}}
        ]}'></span></body></html>"#;
        let compressed = zstd::stream::encode_all(html.as_bytes(), 1).unwrap();
        connection
            .execute(
                "INSERT INTO pages VALUES (1, 'wiki', 'Citizen', 42, 'https://example.test/revision/42', ?1)",
                params![compressed],
            )
            .unwrap();

        create_schema(&connection).unwrap();
        let transaction = connection.transaction().unwrap();
        assert_eq!(rebuild_wiki(&transaction).unwrap(), 1);
        transaction.commit().unwrap();

        let row = connection
            .query_row(
                "SELECT source, entity_type, entity_id, name, x, y, plane, map_id, page_id, source_url
                 FROM spawns",
                [],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<u32>>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, f64>(4)?,
                        row.get::<_, f64>(5)?,
                        row.get::<_, i32>(6)?,
                        row.get::<_, Option<i32>>(7)?,
                        row.get::<_, Option<i64>>(8)?,
                        row.get::<_, String>(9)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(
            row,
            (
                "wiki".to_string(),
                "npc".to_string(),
                Some(13164),
                "Citizen".to_string(),
                1763.0,
                3068.0,
                0,
                Some(-1),
                Some(1),
                "https://example.test/revision/42".to_string(),
            )
        );
    }

    #[test]
    fn removes_wiki_spawns_when_their_source_page_is_deleted() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "PRAGMA foreign_keys = ON;
             CREATE TABLE pages(id INTEGER PRIMARY KEY);
             INSERT INTO pages VALUES (1);",
            )
            .unwrap();
        create_schema(&connection).unwrap();
        connection.execute_batch(
            "INSERT INTO spawns(source, entity_type, name, x, y, plane, page_id, source_url, raw_json)
             VALUES ('wiki', 'npc', 'Citizen', 1763, 3068, 0, 1, 'wiki', '{}');
             DELETE FROM pages WHERE id = 1;",
        ).unwrap();

        assert_eq!(
            connection
                .query_row("SELECT count(*) FROM spawns", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    #[test]
    fn imports_mejrs_duplicates_and_rejects_invalid_rows_before_replacement() {
        let mut connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE pages(id INTEGER PRIMARY KEY);",
            )
            .unwrap();
        create_schema(&connection).unwrap();
        let data = r#"[
          {"name":"Tool Leprechaun","id":0,"p":0,"x":2941,"y":3432,"combatLevel":0},
          {"name":"Tool Leprechaun","id":0,"p":0,"x":2941,"y":3432,"combatLevel":0},
          {"name":"","id":1172,"p":0,"x":2435,"y":4450,"combatLevel":0}
        ]"#;
        let commit = "6a3ca6f19d65c5609434b51cac8dee9d4af97c02";
        let transaction = connection.transaction().unwrap();
        assert_eq!(replace_mejrs(&transaction, data, commit).unwrap(), 3);
        transaction.commit().unwrap();
        assert_eq!(
            connection
                .query_row(
                    "SELECT count(*) FROM spawns WHERE source='mejrs'",
                    [],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
            3
        );

        let transaction = connection.transaction().unwrap();
        assert!(
            replace_mejrs(
                &transaction,
                r#"[{"name":"Bad","id":1,"p":4,"x":1,"y":2}]"#,
                commit
            )
            .is_err()
        );
        drop(transaction);
        assert_eq!(
            connection
                .query_row(
                    "SELECT count(*) FROM spawns WHERE source='mejrs'",
                    [],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
            3
        );
    }

    #[test]
    fn page_rows_filters_by_display_name_location_and_entity() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE pages(id INTEGER PRIMARY KEY);
                 INSERT INTO pages VALUES (7);",
            )
            .unwrap();
        create_schema(&connection).unwrap();
        connection.execute_batch(
            "INSERT INTO spawns(source, entity_type, entity_id, name, x, y, plane, map_id, location, page_id, source_url, raw_json)
             VALUES ('wiki', 'npc', 239, 'King Black Dragon', 3109, 10265, 0, 26, 'King Black Dragon Lair (Wilderness)', 7, 'wiki',
               '{\"params\":{\"levels\":{\"wt\":\"276\"},\"members\":{\"wt\":\"Yes\"}}}');
             INSERT INTO spawns(source, entity_type, entity_id, name, x, y, plane, map_id, location, page_id, source_url, raw_json)
             VALUES ('wiki', 'npc', 239, 'King Black Dragon', 3110, 10266, 0, 26, 'King Black Dragon Lair (Wilderness)', 7, 'wiki', '{}');",
        ).unwrap();

        let filters = PageSpawnFilters {
            name: None,
            location: None,
            entity: None,
        };
        let (rows, page_total) = page_rows(&connection, 7, &filters).unwrap();
        assert_eq!(page_total, 2);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].0.levels.as_deref(), Some("276"));
        assert_eq!(rows[0].0.members.as_deref(), Some("Yes"));
        assert_eq!(rows[1].0.levels, None);

        let by_name = page_rows(
            &connection,
            7,
            &PageSpawnFilters {
                name: Some("king black dragon"),
                location: None,
                entity: None,
            },
        )
        .unwrap();
        assert_eq!(by_name.0.len(), 2);

        let by_location = page_rows(
            &connection,
            7,
            &PageSpawnFilters {
                name: None,
                location: Some("lair (wilderness)"),
                entity: None,
            },
        )
        .unwrap();
        assert_eq!(by_location.0.len(), 2);

        for alias in ["object", "loc", "scenery"] {
            let by_entity = page_rows(
                &connection,
                7,
                &PageSpawnFilters {
                    name: None,
                    location: None,
                    entity: Some(alias),
                },
            )
            .unwrap();
            assert_eq!(by_entity.0.len(), 0);
        }

        assert!(
            page_rows(
                &connection,
                7,
                &PageSpawnFilters {
                    name: None,
                    location: None,
                    entity: Some("boss"),
                },
            )
            .is_err()
        );
    }

    #[test]
    fn floor_numbers_read_the_way_the_wiki_shows_them() {
        assert_eq!(
            [0, 1, 2, 3, 11, 21]
                .map(|floor| wikitext::clean(&format!("{{{{FloorNumber|uk={floor}}}}}"))),
            [
                "ground floor",
                "1st floor",
                "2nd floor",
                "3rd floor",
                "11th floor",
                "21st floor"
            ]
        );
    }

    #[test]
    fn searches_spawns_by_exact_name_or_id_without_hiding_unresolved_rows() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE pages(id INTEGER PRIMARY KEY);
                 INSERT INTO pages VALUES (1);",
            )
            .unwrap();
        create_schema(&connection).unwrap();
        connection.execute_batch(
            "INSERT INTO spawns(source, entity_type, entity_id, name, x, y, plane, map_id, page_id, source_url, raw_json)
             VALUES ('wiki', 'npc', NULL, 'Citizen', 1763, 3068, 0, -1, 1, 'wiki', '{}');
             INSERT INTO spawns(source, entity_type, entity_id, name, x, y, plane, source_url, raw_json)
             VALUES ('mejrs', 'npc', 0, 'Tool Leprechaun', 2941, 3432, 0, 'mejrs', '{}');",
        ).unwrap();

        let citizens = search(&connection, "npc", None, Some("citizen"), 10).unwrap();
        assert_eq!(citizens.total, 1);
        assert_eq!(citizens.results[0].entity_id, None);
        assert_eq!(citizens.results[0].map_id, Some(-1));

        let leprechauns = search(&connection, "npc", Some(0), None, 10).unwrap();
        assert_eq!(leprechauns.total, 1);
        assert_eq!(leprechauns.results[0].name, "Tool Leprechaun");
        assert!(search(&connection, "npc", None, None, 10).is_err());
    }
}
