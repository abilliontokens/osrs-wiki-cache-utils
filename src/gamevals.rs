/// Gameval search over revision-pinned osrs-dumps symbols, pinned extras, and a
/// game-server checkout.
///
/// Ports Kotlin's `GameValTool.search` (scoring, table validation, `total`/`truncated`)
/// and its `reverseLookup`, extended to several sources: one row per identical
/// `(table, key, id)` carries a `sources` list (`osrs-dumps`, `mcp-osrs`, `server`).
/// Pinned rows come from the dump's `symbols/**/*.sym` files plus the names its
/// `config/spot` records and `config/dbtable` definitions carry but no symbol file
/// lists; `gameval_extras` holds jingle names from a pinned mcp-osrs checkout.
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    path::Path,
};

use anyhow::{Context, Result, bail};
use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, Transaction};
use schemars::JsonSchema;
use serde::Serialize;

use crate::{
    cache::{CacheDocument, SYMBOLS_KIND, record_symbol, symbol_gamevals},
    code::{git, validate_checkout},
    server_gamevals::ServerGameValIndex,
};

/// Where a gameval row came from.
const PINNED_SOURCE: &str = "osrs-dumps";
/// Where a server-checkout row came from.
const SERVER_SOURCE: &str = "server";
/// Where `gameval_extras` jingle names came from.
const MCP_OSRS_SOURCE: &str = "mcp-osrs";
pub(crate) const MCP_OSRS_ORIGIN: &str = "https://github.com/JayArrowz/mcp-osrs";
/// Jingle names by cache jingle id (the `midi_jingle` packet's id), `id<TAB>name`.
const MCP_OSRS_JINGLES: &str = "data/soundtypes.txt";
/// Rows of mcp-osrs `soundtypes.txt` that contradict the game, as `(id, exported name,
/// stored name)`. Its Sailing jingles 830-832 carry their three names in alphabetical
/// order, but 830 plays when a sea is fully charted (the Wiki's "Charting Complete!" is
/// cache id 830, and its bytes equal the `charting_complete` music track), 831 on a
/// Sailing level-up, and 832 on reaching 99. Nothing tells which of `advance_sailing`
/// and `advance_sailing2` is 831, so `None` drops both level-up rows.
const MCP_OSRS_ERRATA: [(u32, &str, Option<&str>); 3] = [
    (830, "advance_sailing", Some("advance_sailing_charting")),
    (831, "advance_sailing2", None),
    (832, "advance_sailing_charting", None),
];
/// Cache records whose symbols name spotanims; osrs-dumps has no `spotanim.sym`.
const SPOT_KIND: &str = "config/spot";
/// Cache records defining db tables, whose `column=` lines are in column-id order.
const DBTABLE_KIND: &str = "config/dbtable";

/// One merged gameval row.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct GameValMatch {
    pub table: String,
    pub key: String,
    pub full_key: String,
    /// Numeric id, `None` for pinned ids that are not plain integers (`0:0`, `quest:id`).
    pub id: Option<i64>,
    /// The mapped value exactly as written.
    pub raw_id: String,
    pub sources: Vec<String>,
}

/// Ranked gameval matches with the uncapped match count.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct GameValSearchOutput {
    pub results: Vec<GameValMatch>,
    pub total: usize,
    /// More matches follow this page.
    pub truncated: bool,
    /// The `offset` of the next page, when there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
    pub sources: Vec<String>,
    pub notes: Vec<String>,
}

/// What `import_mcp_osrs` stored.
pub struct ExtrasImport {
    pub jingles: usize,
    /// Upstream rows [`MCP_OSRS_ERRATA`] renamed or dropped.
    pub corrected: usize,
    /// Imported jingle ids the pinned `jingle` table does not list.
    pub unknown_ids: usize,
}

/// The available gameval sources behind one search or page-spawns request.
#[derive(Debug, Clone)]
pub(crate) struct GameValSources<'a> {
    pinned: Option<&'a Connection>,
    /// `gameval_extras` sources present in the pinned database, sorted.
    extras: Vec<String>,
    server: Option<&'a ServerGameValIndex>,
    pinned_stale: bool,
}

impl<'a> GameValSources<'a> {
    /// Wraps an optional pinned cache connection and an optional loaded server index.
    ///
    /// A cache database that predates the `gamevals` table counts as stale: the caller
    /// must rerun `cache-index` before pinned rows are available.
    pub(crate) fn new(
        pinned: Option<&'a Connection>,
        server: Option<&'a ServerGameValIndex>,
    ) -> Result<Self> {
        let pinned_stale = match pinned {
            Some(connection) => !has_table(connection, "gamevals")?,
            None => false,
        };
        let pinned = pinned.filter(|_| !pinned_stale);
        let extras = match pinned {
            Some(connection) if has_table(connection, "gameval_extras")? => connection
                .prepare("SELECT DISTINCT source FROM gameval_extras ORDER BY source")?
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?,
            _ => Vec::new(),
        };
        Ok(Self {
            pinned,
            extras,
            server,
            pinned_stale,
        })
    }

    /// Names of the available sources (`osrs-dumps`, extras, `server`); each result's own
    /// `sources` says which of them hold it.
    pub(crate) fn names(&self) -> Vec<String> {
        let mut names = Vec::new();
        if self.pinned.is_some() {
            names.push(PINNED_SOURCE.to_string());
            names.extend(self.extras.iter().cloned());
        }
        if self.server.is_some_and(|index| !index.is_empty()) {
            names.push(SERVER_SOURCE.to_string());
        }
        names
    }

    /// Human-readable notes explaining why a source contributed nothing.
    pub(crate) fn notes(&self) -> Vec<String> {
        let mut notes = Vec::new();
        if self.pinned.is_none() {
            notes.push(if self.pinned_stale {
                "pinned gamevals unavailable: rerun cache-index to add the gamevals table"
                    .to_string()
            } else {
                "pinned gamevals unavailable: pass --cache-database".to_string()
            });
        }
        if self.server.is_none_or(|index| index.is_empty()) {
            notes.push(
                "server gamevals unavailable: pass --server-root or set RSPS_ROOT to a checkout holding .data/gamevals-binary/gamevals.dat"
                    .to_string(),
            );
        }
        notes
    }

    /// Whether at least one source contributed rows.
    pub(crate) fn has_sources(&self) -> bool {
        !self.names().is_empty()
    }

    fn error_if_empty(&self) -> Result<()> {
        if self.has_sources() {
            Ok(())
        } else {
            bail!(
                "no gameval sources available ({}); provide --cache-database and/or --server-root",
                self.notes().join("; ")
            )
        }
    }

    /// Every full key mapped to `id` in `table`, sorted and deduplicated across sources.
    pub(crate) fn full_keys(&self, table: &str, id: i64) -> Vec<String> {
        let mut keys = Vec::new();
        if let Some(connection) = self.pinned {
            keys.extend(
                pinned_full_keys(connection, !self.extras.is_empty(), table, id)
                    .unwrap_or_default(),
            );
        }
        if let Some(server) = self.server {
            keys.extend(server.full_keys(table, id));
        }
        keys.sort();
        keys.dedup();
        keys
    }

    /// Whether `table` is known to any source (Kotlin's RSCM prefixes plus mapped tables).
    fn knows_table(&self, table: &str) -> bool {
        self.server.is_some_and(|server| server.knows_table(table))
            || self.pinned.is_some_and(|connection| {
                pinned_tables(connection, !self.extras.is_empty())
                    .unwrap_or_default()
                    .iter()
                    .any(|known| known.eq_ignore_ascii_case(table))
            })
    }

    /// Every known table across sources, sorted: RSCM prefixes plus mapped tables.
    fn known_tables(&self) -> Vec<String> {
        let mut tables = self
            .server
            .map(|server| server.known_tables())
            .unwrap_or_default();
        if let Some(connection) = self.pinned {
            tables.extend(pinned_tables(connection, !self.extras.is_empty()).unwrap_or_default());
        }
        tables.sort();
        tables.dedup();
        tables
    }
}

/// Ranked gameval search over every source, mirroring Kotlin's `GameValTool.search`.
///
/// `query` and `table` are trimmed; matching is case-insensitive ASCII, like Kotlin's
/// lowercase comparisons on gameval keys. At least one of `query`/`id` is required,
/// and at least one source must hold rows. `limit` is clamped to 1–50 like Kotlin's
/// MCP registration; `offset` pages through the ranked matches.
pub(crate) fn search(
    sources: &GameValSources<'_>,
    query: Option<&str>,
    table: Option<&str>,
    id: Option<i64>,
    limit: usize,
    offset: usize,
) -> Result<GameValSearchOutput> {
    let query = query
        .map(str::trim)
        .filter(|query| !query.is_empty())
        .map(str::to_ascii_lowercase);
    let query = query.as_deref();
    let table = table.map(str::trim).filter(|table| !table.is_empty());
    if query.is_none() && id.is_none() {
        bail!("provide at least one filter: 'query' or 'id'");
    }
    sources.error_if_empty()?;
    if let Some(table) = table
        && !sources.knows_table(table)
    {
        bail!(
            "unknown 'table' prefix '{table}'. Valid prefixes: {}",
            sources.known_tables().join(", ")
        );
    }
    let mut candidates = HashMap::<(String, String, String), Candidate>::new();
    let mut add = |row: Candidate, source: String| {
        let candidate = candidates
            .entry((row.table.clone(), row.key.clone(), row.raw_id.clone()))
            .or_insert(row);
        if !candidate.sources.contains(&source) {
            candidate.sources.push(source);
        }
    };
    if let Some(connection) = sources.pinned {
        for (row, source) in pinned_candidates(connection, !sources.extras.is_empty(), table, id)? {
            add(row, source);
        }
    }
    if let Some(server) = sources.server {
        for row in server_candidates(server, query, table, id) {
            add(row, SERVER_SOURCE.to_string());
        }
    }
    let mut scored = candidates
        .into_values()
        .filter_map(|candidate| {
            score(query, &candidate.full_key, &candidate.key).map(|score| (score, candidate))
        })
        .collect::<Vec<_>>();
    scored.sort_by(|left, right| {
        left.0
            .cmp(&right.0)
            .then_with(|| left.1.full_key.cmp(&right.1.full_key))
            .then_with(|| left.1.raw_id.cmp(&right.1.raw_id))
    });
    let total = scored.len();
    let limit = limit.clamp(1, 50);
    let results = scored
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|(_, candidate)| candidate.into_match())
        .collect::<Vec<_>>();
    let end = offset.saturating_add(results.len());
    let next_offset = (end < total).then_some(end);
    let mut notes = sources.notes();
    if let Some(next) = next_offset {
        notes.push(format!(
            "showing {} of {total} matches; pass offset={next} for the next page",
            results.len()
        ));
    }
    if total > 1
        && let Some(first) = results.first()
    {
        notes.push(format!(
            "for one specific entry, rerun with an exact key (for example query=\"{}\") or with --id",
            first.full_key
        ));
    }
    Ok(GameValSearchOutput {
        results,
        total,
        truncated: next_offset.is_some(),
        next_offset,
        sources: sources.names(),
        notes,
    })
}

/// Creates the pinned `gamevals` table when missing.
pub(crate) fn create_schema(connection: &Connection) -> Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS gamevals(
           table_name TEXT NOT NULL,
           key TEXT NOT NULL,
           id_text TEXT NOT NULL,
           id INTEGER,
           path TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS gamevals_table_id ON gamevals(table_name, id);
         CREATE INDEX IF NOT EXISTS gamevals_id ON gamevals(id);",
    )?;
    Ok(())
}

/// One gameval row the pinned snapshot declares.
struct PinnedRow<'a> {
    table: &'a str,
    key: Cow<'a, str>,
    id_text: Cow<'a, str>,
    id: Option<i64>,
    path: &'a str,
}

/// Every pinned gameval row: each `symbols/**/*.sym` file, plus spotanims named by
/// their `config/spot` records (osrs-dumps has no `spotanim.sym`) and the columns of
/// `config/dbtable` definitions that `dbcolumn.sym` leaves out (it lists only columns
/// flagged `CLIENTSIDE`), keyed `table:column` by column id like `dbcolumn.sym`. A
/// record without a `[name]` header carries its file name as its symbol, so it is skipped.
fn pinned_rows(documents: &[CacheDocument]) -> Result<Vec<PinnedRow<'_>>> {
    let mut rows = Vec::new();
    for document in documents
        .iter()
        .filter(|document| document.kind == SYMBOLS_KIND)
    {
        for row in symbol_gamevals(&document.id, &document.content)
            .with_context(|| format!("parse pinned gamevals from {}", document.path))?
        {
            rows.push(PinnedRow {
                table: &document.id,
                key: Cow::Borrowed(row.key),
                id_text: Cow::Borrowed(row.id_text),
                id: row.id,
                path: &document.path,
            });
        }
    }
    let named_columns = rows
        .iter()
        .filter(|row| row.table == "dbcolumn")
        .map(|row| row.id_text.to_string())
        .collect::<HashSet<_>>();
    for document in documents {
        let named = || record_symbol(&document.content).is_some();
        match document.kind.as_str() {
            SPOT_KIND if named() => rows.push(PinnedRow {
                table: "spotanim",
                key: Cow::Borrowed(&document.symbol),
                id_text: Cow::Borrowed(&document.id),
                id: document.id.parse().ok(),
                path: &document.path,
            }),
            DBTABLE_KIND if named() => {
                let columns = document
                    .content
                    .lines()
                    .filter_map(|line| line.trim_end_matches('\r').strip_prefix("column="))
                    .map(|column| column.split(',').next().unwrap_or_default());
                for (index, column) in columns.enumerate() {
                    let id_text = format!("{}:{index}", document.id);
                    if !named_columns.contains(&id_text) {
                        rows.push(PinnedRow {
                            table: "dbcolumn",
                            key: Cow::Owned(format!("{}:{column}", document.symbol)),
                            id_text: Cow::Owned(id_text),
                            id: None,
                            path: &document.path,
                        });
                    }
                }
            }
            _ => {}
        }
    }
    Ok(rows)
}

/// Replaces every pinned gameval row from the snapshot's documents (see `pinned_rows`).
///
/// Runs on both the new-build and incremental-update paths, so cache databases built
/// before this table existed upgrade without a full rebuild.
pub(crate) fn refresh_pinned(
    connection: &Connection,
    documents: &[CacheDocument],
) -> Result<usize> {
    create_schema(connection)?;
    connection.execute("DELETE FROM gamevals", [])?;
    let mut statement = connection.prepare(
        "INSERT INTO gamevals(table_name, key, id_text, id, path) VALUES (?1, ?2, ?3, ?4, ?5)",
    )?;
    let rows = pinned_rows(documents)?;
    for row in &rows {
        statement.execute(rusqlite::params![
            row.table,
            row.key.as_ref(),
            row.id_text.as_ref(),
            row.id,
            row.path,
        ])?;
    }
    Ok(rows.len())
}

/// Verifies the pinned table exists and holds exactly the rows `pinned_rows` declares.
pub(crate) fn verify_pinned(connection: &Connection, documents: &[CacheDocument]) -> Result<()> {
    if !has_table(connection, "gamevals")? {
        bail!("cache database has no gamevals table; rerun cache-index to add it");
    }
    let rows = pinned_rows(documents)?;
    let mut expected = HashMap::<&str, i64>::new();
    for row in &rows {
        *expected.entry(row.table).or_insert(0) += 1;
    }
    let mut statement =
        connection.prepare("SELECT table_name, count(*) FROM gamevals GROUP BY table_name")?;
    let mut stored = HashMap::new();
    for result in statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })? {
        let (table, count) = result?;
        stored.insert(table, count);
    }
    for (table, count) in &expected {
        let found = stored.get(*table).copied().unwrap_or(0);
        if found != *count {
            bail!("gamevals table {table} holds {found} rows, expected {count}");
        }
    }
    let stored_total: i64 =
        connection.query_row("SELECT count(*) FROM gamevals", [], |row| row.get(0))?;
    if stored_total != rows.len() as i64 {
        bail!(
            "gamevals holds {stored_total} rows, expected {}",
            rows.len()
        );
    }
    Ok(())
}

/// Creates `gameval_extras`: gamevals from pinned sources beside osrs-dumps.
fn create_extras_schema(connection: &Connection) -> Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS gameval_extras(
           source TEXT NOT NULL,
           table_name TEXT NOT NULL,
           key TEXT NOT NULL,
           id_text TEXT NOT NULL,
           id INTEGER,
           path TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS gameval_extras_table_id ON gameval_extras(table_name, id);",
    )?;
    Ok(())
}

/// Replaces the jingle names from a clean mcp-osrs checkout at `commit`. They key the
/// cache jingle ids the `midi_jingle` packet sends; osrs-dumps names them `jingle_<id>`.
pub(crate) fn import_mcp_osrs(
    transaction: &Transaction<'_>,
    root: &Path,
    commit: &str,
) -> Result<ExtrasImport> {
    let commit = validate_checkout(root, commit, "mcp-osrs")?;
    let committed_at = git(root, &["show", "-s", "--format=%cI", &commit])?;
    let blob = git(
        root,
        &["rev-parse", &format!("{commit}:{MCP_OSRS_JINGLES}")],
    )?;
    let text = std::fs::read_to_string(root.join(MCP_OSRS_JINGLES))
        .with_context(|| format!("read {MCP_OSRS_JINGLES}"))?;
    let (jingles, corrected) = corrected_jingles(jingle_names(&text)?);
    if !has_table(transaction, "gamevals")? {
        bail!("cache database has no gamevals table; run cache-index before gameval-index");
    }
    create_extras_schema(transaction)?;
    transaction.execute(
        "DELETE FROM gameval_extras WHERE source = ?1",
        [MCP_OSRS_SOURCE],
    )?;
    let mut insert = transaction.prepare(
        "INSERT INTO gameval_extras(source, table_name, key, id_text, id, path)
         VALUES (?1, 'jingle', ?2, ?3, ?4, ?5)",
    )?;
    let mut pinned =
        transaction.prepare("SELECT 1 FROM gamevals WHERE table_name = 'jingle' AND id = ?1")?;
    let mut unknown_ids = 0;
    for (id, name) in &jingles {
        insert.execute(rusqlite::params![
            MCP_OSRS_SOURCE,
            name,
            id.to_string(),
            id,
            MCP_OSRS_JINGLES
        ])?;
        if !pinned.exists([id])? {
            unknown_ids += 1;
        }
    }
    drop(insert);
    drop(pinned);
    let meta = serde_json::json!({
        "commit": commit,
        "committedAt": committed_at,
        "indexedAt": Utc::now().to_rfc3339(),
        "sourceUrl": MCP_OSRS_ORIGIN,
        "blobs": { MCP_OSRS_JINGLES: blob },
    });
    transaction.execute(
        "INSERT INTO meta(key, value) VALUES ('gamevals/mcp-osrs', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        [meta.to_string()],
    )?;
    Ok(ExtrasImport {
        jingles: jingles.len(),
        corrected,
        unknown_ids,
    })
}

/// The `id<TAB>name` lines of mcp-osrs `soundtypes.txt`. Rejects a line without both,
/// an id that is not a plain non-negative integer, and a repeated id.
fn jingle_names(text: &str) -> Result<Vec<(u32, &str)>> {
    let mut seen = HashSet::new();
    text.lines()
        .map(|line| line.trim_end_matches('\r'))
        .enumerate()
        .filter(|(_, line)| !line.is_empty())
        .map(|(index, line)| {
            let line_number = index + 1;
            let (id_text, name) = line
                .split_once('\t')
                .map(|(id_text, name)| (id_text, name.trim()))
                .filter(|(_, name)| !name.is_empty())
                .with_context(|| {
                    format!("{MCP_OSRS_JINGLES} line {line_number}: expected id<TAB>name")
                })?;
            let id = id_text
                .parse::<u32>()
                .ok()
                .filter(|id| id.to_string() == id_text)
                .with_context(|| {
                    format!("{MCP_OSRS_JINGLES} line {line_number}: {id_text:?} is not a jingle id")
                })?;
            if !seen.insert(id) {
                bail!("{MCP_OSRS_JINGLES} line {line_number}: jingle id {id} repeats");
            }
            Ok((id, name))
        })
        .collect()
}

/// Applies [`MCP_OSRS_ERRATA`] to the rows still exported with the wrong name, returning
/// the rows to store and how many were renamed or dropped.
fn corrected_jingles(jingles: Vec<(u32, &str)>) -> (Vec<(u32, &str)>, usize) {
    let mut corrected = 0;
    let rows = jingles
        .into_iter()
        .filter_map(|(id, name)| {
            let Some((_, _, fix)) = MCP_OSRS_ERRATA
                .iter()
                .find(|(wrong_id, wrong_name, _)| (*wrong_id, *wrong_name) == (id, name))
            else {
                return Some((id, name));
            };
            corrected += 1;
            fix.map(|fixed| (id, fixed))
        })
        .collect();
    (rows, corrected)
}

/// Every pinned table name holding rows, `gameval_extras` included when present.
fn pinned_tables(connection: &Connection, extras: bool) -> Result<Vec<String>> {
    let sql = if extras {
        "SELECT table_name FROM gamevals UNION SELECT table_name FROM gameval_extras"
    } else {
        "SELECT DISTINCT table_name FROM gamevals"
    };
    Ok(connection
        .prepare(sql)?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

fn has_table(connection: &Connection, name: &str) -> Result<bool> {
    Ok(connection
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [name],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
        .is_some())
}

fn pinned_full_keys(
    connection: &Connection,
    extras: bool,
    table: &str,
    id: i64,
) -> Result<Vec<String>> {
    let mut sql = String::from(
        "SELECT table_name, key FROM gamevals WHERE table_name = ?1 COLLATE NOCASE AND id = ?2",
    );
    if extras {
        sql.push_str(
            " UNION SELECT table_name, key FROM gameval_extras WHERE table_name = ?1 COLLATE NOCASE AND id = ?2",
        );
    } else {
        sql = sql.replacen("SELECT", "SELECT DISTINCT", 1);
    }
    Ok(connection
        .prepare(&sql)?
        .query_map(rusqlite::params![table, id], |row| {
            Ok(format!(
                "{}.{}",
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

#[derive(Debug)]
struct Candidate {
    table: String,
    key: String,
    full_key: String,
    id: Option<i64>,
    raw_id: String,
    /// The sources holding this row, in merge order.
    sources: Vec<String>,
}

impl Candidate {
    fn into_match(self) -> GameValMatch {
        GameValMatch {
            table: self.table,
            key: self.key,
            full_key: self.full_key,
            id: self.id,
            raw_id: self.raw_id,
            sources: self.sources,
        }
    }
}

/// Pinned rows with their source: osrs-dumps first, then `gameval_extras` when present.
fn pinned_candidates(
    connection: &Connection,
    extras: bool,
    table: Option<&str>,
    id: Option<i64>,
) -> Result<Vec<(Candidate, String)>> {
    let filter = if id.is_some() {
        "(?1 IS NULL OR table_name = ?1 COLLATE NOCASE) AND id = ?2"
    } else {
        "(?1 IS NULL OR table_name = ?1 COLLATE NOCASE)"
    };
    let mut sql = format!(
        "SELECT table_name, key, id_text, id, '{PINNED_SOURCE}' FROM gamevals WHERE {filter}"
    );
    if extras {
        sql.push_str(&format!(
            " UNION ALL SELECT table_name, key, id_text, id, source FROM gameval_extras WHERE {filter}"
        ));
    }
    let mut statement = connection.prepare(&sql)?;
    let params: &[&dyn rusqlite::ToSql] = if id.is_some() {
        &[&table, &id]
    } else {
        &[&table]
    };
    let rows = statement
        .query_map(params, |row| {
            let table: String = row.get(0)?;
            let key: String = row.get(1)?;
            Ok((
                Candidate {
                    full_key: format!("{table}.{key}"),
                    table,
                    key,
                    raw_id: row.get(2)?,
                    id: row.get(3)?,
                    sources: Vec::new(),
                },
                row.get(4)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn server_candidates(
    server: &ServerGameValIndex,
    query: Option<&str>,
    table: Option<&str>,
    id: Option<i64>,
) -> Vec<Candidate> {
    server
        .entries()
        .iter()
        .filter(|entry| table.is_none_or(|table| entry.table.eq_ignore_ascii_case(table)))
        .filter(|entry| id.is_none_or(|id| entry.id == id))
        .filter(|entry| {
            query.is_none_or(|query| {
                entry.full_key.to_ascii_lowercase().contains(query)
                    || entry.key.to_ascii_lowercase().contains(query)
            })
        })
        .map(|entry| Candidate {
            full_key: entry.full_key.clone(),
            table: entry.table.clone(),
            key: entry.key.clone(),
            id: Some(entry.id),
            raw_id: entry.id.to_string(),
            sources: Vec::new(),
        })
        .collect()
}

/// Kotlin's `GameValTool.search` rank: exact full key, exact key, prefixes, contains.
/// A blank query matches every candidate at rank 100.
fn score(query: Option<&str>, full_key: &str, key: &str) -> Option<u32> {
    let Some(query) = query else {
        return Some(100);
    };
    let query = query.to_ascii_lowercase();
    if query.is_empty() {
        return Some(100);
    }
    let full = full_key.to_ascii_lowercase();
    let key = key.to_ascii_lowercase();
    if full == query {
        Some(0)
    } else if key == query {
        Some(1)
    } else if full.starts_with(&query) {
        Some(2)
    } else if key.starts_with(&query) {
        Some(3)
    } else if full.contains(&query) {
        Some(4)
    } else if key.contains(&query) {
        Some(5)
    } else {
        None
    }
}

/// Loads the server index for one search, or `None` when no root is configured.
pub(crate) fn load_server(root: Option<&std::path::Path>) -> Result<Option<ServerGameValIndex>> {
    root.map(ServerGameValIndex::load)
        .transpose()
        .map(Option::flatten)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::CacheDocument;
    use std::io::Write;
    use tempfile::tempdir;

    /// Test-only writer matching the real `GameValDat.write` layout.
    fn write_dat(path: &std::path::Path, tables: &[(&str, &[&str])]) {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&(tables.len() as i32).to_be_bytes());
        for (table, entries) in tables {
            let name = table.as_bytes();
            bytes.extend_from_slice(&(name.len() as i16).to_be_bytes());
            bytes.extend_from_slice(name);
            bytes.extend_from_slice(&(entries.len() as i32).to_be_bytes());
            for entry in *entries {
                let entry = entry.as_bytes();
                bytes.extend_from_slice(&(entry.len() as i16).to_be_bytes());
                bytes.extend_from_slice(entry);
            }
        }
        let mut file = std::fs::File::create(path).unwrap();
        file.write_all(&bytes).unwrap();
    }

    fn document(id: &str, content: &str) -> CacheDocument {
        CacheDocument {
            kind: SYMBOLS_KIND.to_string(),
            id: id.to_string(),
            symbol: id.to_string(),
            path: format!("symbols/{id}.sym"),
            title: format!("Cache {SYMBOLS_KIND} {id}"),
            content: content.to_string(),
            sha256: String::new(),
        }
    }

    fn pinned() -> Connection {
        let connection = Connection::open_in_memory().unwrap();
        refresh_pinned(
            &connection,
            &[
                document("npc", "239\tking_dragon\n6502\tclancup_king_dragon\n"),
                document("obj", "4151\tabyssal_whip\n"),
            ],
        )
        .unwrap();
        connection
    }

    #[test]
    fn ranks_exact_full_key_first() {
        let connection = pinned();
        let sources = GameValSources::new(Some(&connection), None).unwrap();
        let output = search(&sources, Some("npc.king_dragon"), Some("npc"), None, 10, 0).unwrap();
        assert_eq!(output.total, 1);
        assert!(!output.truncated);
        assert_eq!(output.results[0].full_key, "npc.king_dragon");
        assert_eq!(output.results[0].id, Some(239));
        assert_eq!(output.results[0].sources, ["osrs-dumps"]);
    }

    #[test]
    fn truncates_ambiguous_matches_like_kotlin() {
        let connection = pinned();
        let sources = GameValSources::new(Some(&connection), None).unwrap();
        let output = search(&sources, Some("king_dragon"), Some("npc"), None, 1, 0).unwrap();
        assert_eq!(output.total, 2);
        assert_eq!(output.results.len(), 1);
        assert!(output.truncated);
        assert_eq!(output.results[0].full_key, "npc.king_dragon");
    }

    #[test]
    fn finds_rows_by_numeric_id() {
        let connection = pinned();
        let sources = GameValSources::new(Some(&connection), None).unwrap();
        let output = search(&sources, None, Some("obj"), Some(4151), 10, 0).unwrap();
        assert_eq!(output.total, 1);
        assert_eq!(output.results[0].full_key, "obj.abyssal_whip");
    }

    #[test]
    fn requires_query_or_id_and_valid_tables() {
        let connection = pinned();
        let sources = GameValSources::new(Some(&connection), None).unwrap();
        assert!(search(&sources, None, Some("npc"), None, 10, 0).is_err());
        let error = search(
            &sources,
            Some("kraken"),
            Some("not_a_real_prefix"),
            None,
            10,
            0,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("not_a_real_prefix"));
        assert!(error.contains("npc"));
    }

    #[test]
    fn errors_without_any_source() {
        let sources = GameValSources::new(None, None).unwrap();
        assert!(search(&sources, Some("kraken"), None, None, 10, 0).is_err());
    }

    #[test]
    fn merges_identical_server_rows_into_one_sources_list() {
        let root = tempdir().unwrap();
        let binary = root.path().join(".data").join("gamevals-binary");
        std::fs::create_dir_all(&binary).unwrap();
        write_dat(
            &binary.join("gamevals.dat"),
            &[("npc", &["king_dragon=239"])],
        );
        let server = ServerGameValIndex::load(root.path()).unwrap().unwrap();
        let connection = pinned();
        let sources = GameValSources::new(Some(&connection), Some(&server)).unwrap();
        let output = search(&sources, Some("npc.king_dragon"), None, None, 10, 0).unwrap();
        assert_eq!(output.total, 1);
        assert_eq!(output.results[0].sources, ["osrs-dumps", "server"]);
        let upper = search(&sources, Some("NPC.KING_DRAGON"), None, None, 10, 0).unwrap();
        assert_eq!(
            upper.results[0].sources,
            ["osrs-dumps", "server"],
            "matching ignores case in every source"
        );
        assert_eq!(sources.full_keys("npc", 239), ["npc.king_dragon"]);
    }

    #[test]
    fn refresh_replaces_stale_rows_and_verify_checks_counts() {
        let connection = Connection::open_in_memory().unwrap();
        assert_eq!(
            refresh_pinned(&connection, &[document("npc", "239\tking_dragon\n")]).unwrap(),
            1
        );
        assert_eq!(
            refresh_pinned(&connection, &[document("obj", "4151\tabyssal_whip\n")]).unwrap(),
            1
        );
        assert!(verify_pinned(&connection, &[document("obj", "4151\tabyssal_whip\n")]).is_ok());
        assert!(
            verify_pinned(
                &connection,
                &[
                    document("obj", "1\tother\n"),
                    document("extra", "2\tsecond\n")
                ]
            )
            .is_err()
        );
        assert!(verify_pinned(&connection, &[]).is_err());
    }

    fn record(kind: &str, id: &str, symbol: &str, content: &str) -> CacheDocument {
        CacheDocument {
            kind: kind.to_string(),
            id: id.to_string(),
            symbol: symbol.to_string(),
            path: format!("{kind}/{id}"),
            title: format!("Cache {kind}: {symbol} ({id})"),
            content: content.to_string(),
            sha256: String::new(),
        }
    }

    #[test]
    fn spotanims_and_unlisted_dbtable_columns_become_pinned_rows() {
        let documents = [
            document("dbcolumn", "0:0\tquest:id\tint\n0:0:0\tquest:id:0\tint\n"),
            record(SPOT_KIND, "0", "soul_wars_immune", "[soul_wars_immune]\n"),
            record(SPOT_KIND, "1", "dump.spot", "// 1\nanim=seq_5\n"),
            record(
                DBTABLE_KIND,
                "0",
                "quest",
                "// 0\n[quest]\ncolumn=id,int,REQUIRED\ncolumn=version\ndefault=version,1\ncolumn=parent_quest,dbrow\n",
            ),
        ];
        let connection = Connection::open_in_memory().unwrap();
        assert_eq!(refresh_pinned(&connection, &documents).unwrap(), 5);
        verify_pinned(&connection, &documents).unwrap();
        let sources = GameValSources::new(Some(&connection), None).unwrap();

        let spot = search(&sources, None, Some("spotanim"), Some(0), 10, 0).unwrap();
        assert_eq!(spot.results[0].full_key, "spotanim.soul_wars_immune");
        let columns = search(&sources, Some("quest:"), Some("dbcolumn"), None, 10, 0).unwrap();
        assert_eq!(
            columns
                .results
                .iter()
                .map(|row| (row.key.as_str(), row.raw_id.as_str()))
                .collect::<Vec<_>>(),
            [
                ("quest:id", "0:0"),
                ("quest:id:0", "0:0:0"),
                ("quest:parent_quest", "0:2"),
                ("quest:version", "0:1")
            ],
            "column ids follow definition order; a column dbcolumn.sym names is not repeated"
        );
    }

    #[test]
    fn extras_join_the_sources_and_offset_pages_the_ranking() {
        let connection = pinned();
        create_extras_schema(&connection).unwrap();
        for (table, key, id) in [
            ("jingle", "league_task_jingle", 283),
            ("npc", "king_dragon", 239),
        ] {
            connection
                .execute(
                    "INSERT INTO gameval_extras(source, table_name, key, id_text, id, path)
                     VALUES (?1, ?2, ?3, ?4, ?4, ?5)",
                    rusqlite::params![MCP_OSRS_SOURCE, table, key, id, MCP_OSRS_JINGLES],
                )
                .unwrap();
        }
        let sources = GameValSources::new(Some(&connection), None).unwrap();
        assert_eq!(sources.names(), ["osrs-dumps", "mcp-osrs"]);

        let jingle = search(&sources, None, Some("jingle"), Some(283), 10, 0).unwrap();
        assert_eq!(jingle.results[0].full_key, "jingle.league_task_jingle");
        assert_eq!(jingle.results[0].sources, ["mcp-osrs"]);

        let first = search(&sources, Some("king_dragon"), Some("npc"), None, 1, 0).unwrap();
        assert_eq!(first.results[0].full_key, "npc.king_dragon");
        assert_eq!(first.results[0].sources, ["osrs-dumps", "mcp-osrs"]);
        assert_eq!((first.next_offset, first.truncated), (Some(1), true));
        let second = search(&sources, Some("king_dragon"), Some("npc"), None, 1, 1).unwrap();
        assert_eq!(second.results[0].full_key, "npc.clancup_king_dragon");
        assert_eq!((second.next_offset, second.truncated), (None, false));
        let past = search(&sources, Some("king_dragon"), Some("npc"), None, 1, 5).unwrap();
        assert!(past.results.is_empty() && past.next_offset.is_none());
        assert_eq!(past.total, 2);
    }

    #[test]
    fn jingle_names_reject_malformed_lines() {
        assert_eq!(
            jingle_names("0\t100th_banquest_cutscene_2\r\n53\tadvance_mining\n\n").unwrap(),
            [(0, "100th_banquest_cutscene_2"), (53, "advance_mining")]
        );
        for (text, error) in [
            ("x\tname\n", "not a jingle id"),
            ("007\tname\n", "not a jingle id"),
            ("1\t\n", "expected id<TAB>name"),
            ("1\ta\n1\tb\n", "repeats"),
        ] {
            let message = jingle_names(text).unwrap_err().to_string();
            assert!(message.contains(error), "{text:?}: {message}");
        }
    }

    #[test]
    fn mcp_osrs_errata_fix_only_rows_still_exported_wrong() {
        let exported = vec![
            (53, "advance_mining"),
            (830, "advance_sailing"),
            (831, "advance_sailing2"),
            (832, "advance_sailing_charting"),
        ];
        assert_eq!(
            corrected_jingles(exported),
            (
                vec![(53, "advance_mining"), (830, "advance_sailing_charting")],
                3
            )
        );
        let fixed_upstream = vec![(830, "advance_sailing_charting"), (831, "advance_sailing")];
        assert_eq!(
            corrected_jingles(fixed_upstream.clone()),
            (fixed_upstream, 0)
        );
    }
}
