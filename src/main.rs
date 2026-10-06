mod cache;
mod code;
mod equipment;
mod extract;
mod gamevals;
mod index;
mod localcache;
mod mcp;
mod microbot;
mod model;
mod reboxed;
mod rsprox;
mod server_gamevals;
mod server_root;
mod snapshot;
mod spawns;
mod transcripts;
mod wikidata;
mod wikitext;

use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};
use code::{Checkout, CodeSources};
use index::{
    SearchEngine, build_cache_index, build_code_index, build_dialogue_index, build_equipment_index,
    build_gameval_extras, build_index, build_reboxed_index, build_spawn_index, verify_cache_index,
    verify_code_index, verify_index,
};
use mcp::OfflineWiki;
use rmcp::{ServiceExt, transport::stdio};
use snapshot::{build_snapshot, verify_snapshot};

pub(crate) const WIKI_ORIGIN: &str = "https://oldschool.runescape.wiki";
pub(crate) const CONTENT_LICENSE: &str = "CC BY-NC-SA 3.0";
pub(crate) const CONTENT_LICENSE_URL: &str = "https://creativecommons.org/licenses/by-nc-sa/3.0/";

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

/// RSProx home/database/jar overrides (env `RSPROX_HOME`/`RSPROX_DB`/`RSPROX_JAR`, else auto-detected).
#[derive(clap::Args, Debug, Clone)]
struct RsproxArgs {
    /// RSProx home holding `binary/` captures (defaults to `RSPROX_HOME`).
    #[arg(long)]
    rsprox_home: Option<PathBuf>,
    /// Sorted transcript database holding `fingerprints.json` (defaults to `RSPROX_DB`).
    #[arg(long)]
    rsprox_database: Option<PathBuf>,
    /// RSProx proxy jar for `rsprox-convert` (defaults to `RSPROX_JAR`).
    #[arg(long)]
    rsprox_jar: Option<PathBuf>,
}

impl RsproxArgs {
    /// Builds the rsprox service from these overrides.
    fn tool(self) -> rsprox::Rsprox {
        rsprox::Rsprox::new(self.rsprox_home, self.rsprox_database, self.rsprox_jar)
    }
}

#[allow(
    clippy::large_enum_variant,
    reason = "parsed once per process, so variant size is irrelevant"
)]
#[derive(Subcommand)]
enum Command {
    Snapshot {
        #[arg(long)]
        output: PathBuf,
        #[arg(long, default_value_t = 2.0)]
        requests_per_second: f64,
        #[arg(long, default_value_t = 4)]
        concurrency: usize,
        #[arg(long = "title")]
        titles: Vec<String>,
    },
    Index {
        #[arg(long)]
        snapshot: PathBuf,
        #[arg(long)]
        database: PathBuf,
    },
    EquipmentIndex {
        #[arg(long)]
        database: PathBuf,
    },
    /// Build the dialogue cache (every `Transcript:` page, parsed) behind `search-dialogue`.
    DialogueIndex {
        #[arg(long)]
        database: PathBuf,
    },
    /// Import osrsreboxed-db shops, NPC drop tables, slayer tasks, NPC menu options, and
    /// runnable dialogue from a clean, pinned checkout (behind shop-stock, npc-drops,
    /// slayer-tasks, npc-interactions, and npc-dialogue).
    ReboxedIndex {
        #[arg(long)]
        database: PathBuf,
        #[arg(long)]
        reboxed_dir: PathBuf,
        /// The checkout's full 40-character commit SHA.
        #[arg(long)]
        reboxed_commit: String,
    },
    SpawnIndex {
        #[arg(long)]
        database: PathBuf,
        #[arg(long, requires = "mejrs_commit")]
        mejrs_json: Option<PathBuf>,
        #[arg(long, requires = "mejrs_json")]
        mejrs_commit: Option<String>,
    },
    CacheIndex {
        #[arg(long)]
        database: PathBuf,
        #[arg(long)]
        cache_dump: PathBuf,
        #[arg(long)]
        cache_commit: String,
    },
    /// Import the jingle names of a clean, pinned mcp-osrs checkout into a cache index
    /// (osrs-dumps only names jingles `jingle_<id>`); searched by gameval-search.
    GamevalIndex {
        #[arg(long)]
        database: PathBuf,
        #[arg(long)]
        mcp_osrs_dir: PathBuf,
        /// The checkout's full 40-character commit SHA.
        #[arg(long)]
        mcp_osrs_commit: String,
    },
    CodeIndex {
        #[arg(long)]
        database: PathBuf,
        #[arg(long)]
        pluginhub_repo: PathBuf,
        #[arg(long)]
        pluginhub_commit: String,
        #[arg(long)]
        runelite_repo: PathBuf,
        #[arg(long)]
        runelite_commit: String,
        #[arg(long)]
        tooling_repo: PathBuf,
        #[arg(long)]
        tooling_commit: String,
        #[arg(long)]
        http_api_repo: PathBuf,
        #[arg(long)]
        http_api_commit: String,
        #[arg(long)]
        microbot_repo: PathBuf,
        #[arg(long)]
        microbot_commit: String,
        #[arg(long)]
        microbot_hub_repo: PathBuf,
        #[arg(long)]
        microbot_hub_commit: String,
    },
    Serve {
        #[arg(long)]
        database: PathBuf,
        #[arg(long)]
        cache_database: Option<PathBuf>,
        #[arg(long)]
        code_database: Option<PathBuf>,
        /// Game-server checkout holding `.data/cache` and gamevals (defaults to `RSPS_ROOT`).
        #[arg(long)]
        server_root: Option<PathBuf>,
        #[command(flatten)]
        rsprox: RsproxArgs,
    },
    Search {
        #[arg(long)]
        database: PathBuf,
        query: String,
        #[arg(long, default_value_t = 5)]
        limit: usize,
    },
    CacheSearch {
        #[arg(long)]
        database: PathBuf,
        #[arg(long)]
        cache_database: PathBuf,
        query: String,
        #[arg(long, default_value_t = 5)]
        limit: usize,
        #[arg(long)]
        kind: Option<String>,
    },
    CacheGet {
        #[arg(long)]
        database: PathBuf,
        #[arg(long)]
        cache_database: PathBuf,
        kind: String,
        id: String,
    },
    CodeSearch {
        #[arg(long)]
        database: PathBuf,
        #[arg(long)]
        code_database: PathBuf,
        query: String,
        #[arg(long, default_value_t = 5)]
        limit: usize,
        #[arg(long)]
        kind: Option<String>,
    },
    CodeGet {
        #[arg(long)]
        database: PathBuf,
        #[arg(long)]
        code_database: PathBuf,
        kind: String,
        id: String,
    },
    SpawnSearch {
        #[arg(long)]
        database: PathBuf,
        /// npc, object (scenery; also loc), or item (ground items; also obj).
        #[arg(long)]
        entity: String,
        #[arg(long)]
        id: Option<u32>,
        #[arg(long)]
        name: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    PageSpawns {
        #[arg(long)]
        database: PathBuf,
        #[arg(long)]
        cache_database: Option<PathBuf>,
        /// Game-server checkout holding `.data/gamevals*` (defaults to `RSPS_ROOT`).
        #[arg(long)]
        server_root: Option<PathBuf>,
        #[arg(long)]
        title: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        location: Option<String>,
        /// npc, object (scenery; also loc), or item (ground items; also obj).
        #[arg(long)]
        entity: Option<String>,
    },
    /// Render a `Transcript:` page as indented text (the get_wiki_transcript tool).
    Transcript {
        #[arg(long)]
        database: PathBuf,
        /// Section index from the output's `sections`; includes its subsections.
        #[arg(long)]
        section: Option<usize>,
        #[arg(long, default_value_t = 0)]
        offset: usize,
        /// Transcript title, with or without the `Transcript:` prefix.
        title: String,
    },
    /// Shops opened by an NPC, or a shop by name (the get_shop_stock tool).
    ShopStock {
        #[arg(long)]
        database: PathBuf,
        /// Shopkeeper NPC id or exact name.
        #[arg(long)]
        npc: Option<String>,
        /// Shop name: exact, else every shop whose name contains it.
        #[arg(long)]
        shop: Option<String>,
    },
    /// Drop tables of an NPC id, or of every NPC with a name (the get_npc_drops tool).
    NpcDrops {
        #[arg(long)]
        database: PathBuf,
        /// NPC id or exact name.
        npc: String,
    },
    /// Slayer masters and their tasks (the get_slayer_tasks tool).
    SlayerTasks {
        #[arg(long)]
        database: PathBuf,
        /// Slayer master NPC id or name.
        #[arg(long)]
        master: Option<String>,
        /// Substring of a task's name, slug, or NPC names.
        #[arg(long)]
        task: Option<String>,
    },
    /// Menu options, dialogue candidates, and shops of an NPC (the get_npc_interactions tool).
    NpcInteractions {
        #[arg(long)]
        database: PathBuf,
        /// NPC id or exact name.
        npc: String,
    },
    /// One runnable conversation of a transcript page (the get_npc_dialogue tool).
    NpcDialogue {
        #[arg(long)]
        database: PathBuf,
        /// Conversation name; defaults to the page's default.
        #[arg(long)]
        variant: Option<String>,
        /// Transcript page title, with or without the `Transcript:` prefix.
        page: String,
    },
    /// Search dialogue across every cached transcript (the search_dialogue tool).
    SearchDialogue {
        #[arg(long)]
        database: PathBuf,
        /// Only nodes by this speaker (case-insensitive).
        #[arg(long)]
        speaker: Option<String>,
        #[arg(long, default_value_t = 0)]
        offset: usize,
        #[arg(long, default_value_t = transcripts::DEFAULT_SEARCH_LIMIT)]
        limit: usize,
        /// Case-insensitive substring of at least 3 characters.
        query: Option<String>,
    },
    /// Structured dialogue nodes of a `Transcript:` page (the get_wiki_dialogue tool).
    Dialogue {
        #[arg(long)]
        database: PathBuf,
        #[arg(long)]
        section: Option<usize>,
        /// Only lines by this speaker (case-insensitive).
        #[arg(long)]
        speaker: Option<String>,
        /// Only nodes whose text contains this (case-insensitive).
        #[arg(long)]
        query: Option<String>,
        #[arg(long, default_value_t = 0)]
        offset: usize,
        #[arg(long, default_value_t = transcripts::DEFAULT_NODE_LIMIT)]
        limit: usize,
        /// NPC, quest, or `Transcript:` title.
        title: String,
    },
    /// Quest requirements from a quest page's Quest details (get_quest_requirements).
    QuestRequirements {
        #[arg(long)]
        database: PathBuf,
        quest: String,
    },
    /// Infobox Item and Infobox Bonuses facts per item version (get_item_info).
    ItemInfo {
        #[arg(long)]
        database: PathBuf,
        item: String,
    },
    /// Infobox Monster variants, spawn points, and drop tables (get_monster_info).
    MonsterInfo {
        #[arg(long)]
        database: PathBuf,
        /// One infobox version label, such as `Catacombs of Kourend`.
        #[arg(long)]
        variant: Option<String>,
        monster: String,
    },
    /// Rows of an item page's Drop sources table (find_drop_sources).
    DropSources {
        #[arg(long)]
        database: PathBuf,
        #[arg(long, default_value_t = 50)]
        limit: usize,
        #[arg(long, default_value_t = 0)]
        offset: usize,
        item: String,
    },
    /// Rows of an item page's Store locations list (find_shop).
    Shops {
        #[arg(long)]
        database: PathBuf,
        #[arg(long, default_value_t = 50)]
        limit: usize,
        #[arg(long, default_value_t = 0)]
        offset: usize,
        item: String,
    },
    /// An item's drops, shops, recipes, and ground spawns (get_item_sources).
    ItemSources {
        #[arg(long)]
        database: PathBuf,
        #[arg(long, default_value_t = 20)]
        per_category_limit: usize,
        item: String,
    },
    GamevalSearch {
        #[arg(long)]
        cache_database: Option<PathBuf>,
        /// Game-server checkout holding `.data/gamevals*` (defaults to `RSPS_ROOT`).
        #[arg(long)]
        server_root: Option<PathBuf>,
        #[arg(long)]
        table: Option<String>,
        #[arg(long, allow_negative_numbers = true)]
        id: Option<i64>,
        #[arg(long, default_value_t = 10)]
        limit: usize,
        /// Matches to skip: the previous page's `nextOffset`.
        #[arg(long, default_value_t = 0)]
        offset: usize,
        query: Option<String>,
    },
    /// Search decoded definitions in a game server's local JS5 caches.
    LocalCacheSearch {
        /// Game-server checkout holding `.data/cache/<NAME>` and `game.yml` (defaults to `RSPS_ROOT`).
        #[arg(long)]
        server_root: Option<PathBuf>,
        /// Cache directory name under `.data/cache`, e.g. `LIVE` or `SERVER`.
        #[arg(long)]
        cache: String,
        /// npc, obj (items), loc (scenery), seq, enum, struct, headbar, hitmark,
        /// varbit, varp, dbrow, dbtable, interface, or all.
        #[arg(long = "type")]
        kind: String,
        #[arg(long)]
        id: Option<u32>,
        #[arg(long)]
        limit: Option<usize>,
        query: Option<String>,
    },
    /// Find loc, npc, and obj placements in a local cache's map squares.
    LocalMapSearch {
        /// Game-server checkout holding `.data/cache/<NAME>` and `game.yml` (defaults to `RSPS_ROOT`).
        #[arg(long)]
        server_root: Option<PathBuf>,
        /// Cache directory name under `.data/cache`, e.g. `LIVE` or `SERVER`.
        #[arg(long)]
        cache: String,
        /// loc (default), npc, or obj.
        #[arg(long = "type")]
        kind: Option<String>,
        #[arg(long)]
        id: Option<u32>,
        /// World x of the centre tile (with --y).
        #[arg(long)]
        x: Option<u32>,
        /// World y of the centre tile (with --x).
        #[arg(long)]
        y: Option<u32>,
        /// Tiles around x/y to include, 0-64.
        #[arg(long)]
        radius: Option<u32>,
        #[arg(long)]
        plane: Option<u8>,
        #[arg(long, default_value_t = 0)]
        offset: usize,
        #[arg(long)]
        limit: Option<usize>,
        /// Case-insensitive substring of the definition's name or gameval.
        query: Option<String>,
    },
    Verify {
        #[arg(long)]
        snapshot: Option<PathBuf>,
        #[arg(long)]
        database: Option<PathBuf>,
        #[arg(long)]
        cache_database: Option<PathBuf>,
        #[arg(long)]
        code_database: Option<PathBuf>,
    },
    /// Browse the transcript database by category, or live captures.
    RsproxList {
        #[command(flatten)]
        rsprox: RsproxArgs,
        /// Database-relative folder prefix (`bosses`, `bosses/vorkath`).
        #[arg(long)]
        category: Option<String>,
        /// Rows to show; defaults per mode (rollup shows every category).
        #[arg(long)]
        limit: Option<i64>,
        /// Which side to list: `database` (default), `live`, or `both`.
        #[arg(long, default_value = "database")]
        source: String,
    },
    /// Find which captures mention something, across the whole database.
    RsproxFind {
        #[command(flatten)]
        rsprox: RsproxArgs,
        /// Substring matched against fingerprint keys.
        query: String,
        /// Comma-separated fingerprint fields, e.g. `npcs,objs,msgs` or `seqs,spotanims,sounds`.
        #[arg(long)]
        fields: Option<String>,
        /// Case-sensitive matching: separates chat text from gameval keys.
        #[arg(long, default_value_t = false)]
        match_case: bool,
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Rebuild the animation/graphic/sound fields (`seqs`, `spotanims`,
    /// `sounds`) of the database's `fingerprints.json` sidecar, keeping
    /// every distinct key per capture. Legacy fields are preserved untouched.
    RsproxIndex {
        #[command(flatten)]
        rsprox: RsproxArgs,
        /// Sidecar to rewrite; defaults to `<database>/fingerprints.json`.
        #[arg(long)]
        sidecar: Option<PathBuf>,
        /// Cache index database (`cache.sqlite`) for resolving bare anim and
        /// graphic ids to gameval names. Without it, bare ids stay bare.
        #[arg(long)]
        gameval_database: Option<PathBuf>,
    },
    /// Search one capture's packets by name, text, and tick range.
    RsproxSearch {
        #[command(flatten)]
        rsprox: RsproxArgs,
        /// Capture name, unique substring, `latest`, or `.bin`/`.txt` path.
        #[arg(long)]
        capture: Option<String>,
        /// Comma-separated packet names, e.g. `varbit,varp_small`.
        #[arg(long)]
        packet: Option<String>,
        /// Free text matched against packet content including nested lines.
        #[arg(long)]
        query: Option<String>,
        #[arg(long)]
        tick_min: Option<i64>,
        #[arg(long)]
        tick_max: Option<i64>,
        #[arg(long, default_value_t = 20)]
        limit: i64,
        #[arg(long, default_value_t = 0)]
        offset: i64,
        #[arg(long, default_value_t = 2)]
        context: i64,
    },
    /// Read a verbatim transcript line range.
    RsproxRead {
        #[command(flatten)]
        rsprox: RsproxArgs,
        /// Capture name, unique substring, `latest`, or `.bin`/`.txt` path.
        #[arg(long)]
        capture: Option<String>,
        #[arg(long)]
        start_line: i64,
        #[arg(long)]
        end_line: i64,
    },
    /// Read whole client-cycle tick blocks verbatim.
    RsproxTicks {
        #[command(flatten)]
        rsprox: RsproxArgs,
        /// Capture name, unique substring, `latest`, or `.bin`/`.txt` path.
        #[arg(long)]
        capture: Option<String>,
        #[arg(long)]
        tick: i64,
        /// Last tick inclusive; omit for a single tick.
        #[arg(long)]
        end_tick: Option<i64>,
    },
    /// Transcribe a `.bin` recording into its `.txt` transcript.
    RsproxConvert {
        #[command(flatten)]
        rsprox: RsproxArgs,
        /// Recorded name under `<rsprox-home>/binary` or a `.bin` path.
        #[arg(long)]
        capture: Option<String>,
        #[arg(long, default_value_t = false)]
        force: bool,
        /// Folder collecting the finished `.txt` (moved, not copied).
        #[arg(long)]
        output_dir: Option<String>,
    },
}

fn main() -> Result<()> {
    // Unoptimized builds of clap's derived parser for this many subcommands need
    // more stack than the 1 MiB Windows gives the main thread.
    std::thread::Builder::new()
        .stack_size(8 << 20)
        .spawn(|| {
            let command = Cli::parse().command;
            tokio::runtime::Runtime::new()?.block_on(run(command))
        })?
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

async fn run(command: Command) -> Result<()> {
    match command {
        Command::Snapshot {
            output,
            requests_per_second,
            concurrency,
            titles,
        } => {
            let metadata =
                build_snapshot(&output, requests_per_second, concurrency, &titles).await?;
            eprintln!(
                "snapshot complete: {} included, {} excluded",
                metadata.included_pages, metadata.excluded_pages
            );
        }
        Command::Index { snapshot, database } => build_index(&snapshot, &database)?,
        Command::EquipmentIndex { database } => build_equipment_index(&database)?,
        Command::DialogueIndex { database } => {
            let (pages, nodes) = build_dialogue_index(&database)?;
            eprintln!("dialogue index complete: {nodes} dialogue nodes from {pages} transcripts");
        }
        Command::ReboxedIndex {
            database,
            reboxed_dir,
            reboxed_commit,
        } => {
            let counts = build_reboxed_index(&database, &reboxed_dir, &reboxed_commit)?;
            eprintln!(
                "osrsreboxed-db index complete: {} shops, {} NPC drop entries, {} slayer masters, {} NPCs with menu options, {} NPCs in the dialogue index, {} dialogue pages",
                counts.shops,
                counts.npc_drops,
                counts.slayer_masters,
                counts.npc_interactions,
                counts.dialogue_npcs,
                counts.dialogues
            );
        }
        Command::SpawnIndex {
            database,
            mejrs_json,
            mejrs_commit,
        } => {
            let (wiki, mejrs) =
                build_spawn_index(&database, mejrs_json.as_deref(), mejrs_commit.as_deref())?;
            eprintln!("spawn index complete: {wiki} Wiki rows");
            if let Some(mejrs) = mejrs {
                eprintln!("spawn index complete: {mejrs} mejrs rows");
            }
        }
        Command::CacheIndex {
            database,
            cache_dump,
            cache_commit,
        } => build_cache_index(&database, &cache_dump, &cache_commit)?,
        Command::GamevalIndex {
            database,
            mcp_osrs_dir,
            mcp_osrs_commit,
        } => {
            let imported = build_gameval_extras(&database, &mcp_osrs_dir, &mcp_osrs_commit)?;
            eprintln!(
                "gameval extras complete: {} mcp-osrs jingle names ({} known-wrong upstream rows corrected or dropped, {} ids missing from the pinned jingle table)",
                imported.jingles, imported.corrected, imported.unknown_ids
            );
        }
        Command::CodeIndex {
            database,
            pluginhub_repo,
            pluginhub_commit,
            runelite_repo,
            runelite_commit,
            tooling_repo,
            tooling_commit,
            http_api_repo,
            http_api_commit,
            microbot_repo,
            microbot_commit,
            microbot_hub_repo,
            microbot_hub_commit,
        } => build_code_index(
            &database,
            &CodeSources {
                pluginhub: Checkout {
                    root: &pluginhub_repo,
                    commit: &pluginhub_commit,
                },
                runelite: Checkout {
                    root: &runelite_repo,
                    commit: &runelite_commit,
                },
                tooling: Checkout {
                    root: &tooling_repo,
                    commit: &tooling_commit,
                },
                http_api: Checkout {
                    root: &http_api_repo,
                    commit: &http_api_commit,
                },
                microbot: Checkout {
                    root: &microbot_repo,
                    commit: &microbot_commit,
                },
                microbot_hub: Checkout {
                    root: &microbot_hub_repo,
                    commit: &microbot_hub_commit,
                },
            },
        )?,
        Command::Serve {
            database,
            cache_database,
            code_database,
            server_root,
            rsprox,
        } => {
            let server = OfflineWiki::new(
                SearchEngine::open(
                    &database,
                    cache_database.as_deref(),
                    code_database.as_deref(),
                )?,
                server_root::resolve(server_root.as_deref()),
                rsprox.tool(),
            );
            server.serve(stdio()).await?.waiting().await?;
        }
        Command::Search {
            database,
            query,
            limit,
        } => {
            let output = SearchEngine::open(&database, None, None)?.search(&query, limit)?;
            println!("{}", serde_json::to_string_pretty(&output)?);
        }
        Command::CacheSearch {
            database,
            cache_database,
            query,
            limit,
            kind,
        } => {
            let output = SearchEngine::open(&database, Some(&cache_database), None)?.search_cache(
                &query,
                limit,
                kind.as_deref(),
            )?;
            println!("{}", serde_json::to_string_pretty(&output)?);
        }
        Command::CacheGet {
            database,
            cache_database,
            kind,
            id,
        } => {
            let output = SearchEngine::open(&database, Some(&cache_database), None)?
                .cache_entry(&kind, &id)?;
            println!("{}", serde_json::to_string_pretty(&output)?);
        }
        Command::CodeSearch {
            database,
            code_database,
            query,
            limit,
            kind,
        } => {
            let output = SearchEngine::open(&database, None, Some(&code_database))?.search_code(
                &query,
                limit,
                kind.as_deref(),
            )?;
            println!("{}", serde_json::to_string_pretty(&output)?);
        }
        Command::CodeGet {
            database,
            code_database,
            kind,
            id,
        } => {
            let output = SearchEngine::open(&database, None, Some(&code_database))?
                .code_entry(&kind, &id)?;
            println!("{}", serde_json::to_string_pretty(&output)?);
        }
        Command::SpawnSearch {
            database,
            entity,
            id,
            name,
            limit,
        } => {
            let output = SearchEngine::open(&database, None, None)?.search_spawns(
                &entity,
                id,
                name.as_deref(),
                limit,
            )?;
            println!("{}", serde_json::to_string_pretty(&output)?);
        }
        Command::GamevalSearch {
            cache_database,
            server_root,
            table,
            id,
            limit,
            offset,
            query,
        } => {
            let output = SearchEngine::open_gamevals(
                cache_database.as_deref(),
                server_root::resolve(server_root.as_deref()).as_deref(),
            )?
            .search_gamevals(query.as_deref(), table.as_deref(), id, limit, offset)?;
            println!("{}", serde_json::to_string_pretty(&output)?);
        }
        Command::LocalCacheSearch {
            server_root,
            cache,
            kind,
            id,
            limit,
            query,
        } => {
            let output = localcache::LocalCaches::new(server_root::resolve(server_root.as_deref()))
                .search(&cache, &kind, query.as_deref(), id, limit)?;
            println!("{}", serde_json::to_string_pretty(&output)?);
        }
        Command::LocalMapSearch {
            server_root,
            cache,
            kind,
            id,
            x,
            y,
            radius,
            plane,
            offset,
            limit,
            query,
        } => {
            let output = localcache::LocalCaches::new(server_root::resolve(server_root.as_deref()))
                .search_map(&localcache::MapSearch {
                    cache: &cache,
                    kind: kind.as_deref(),
                    id,
                    query: query.as_deref(),
                    x,
                    y,
                    radius,
                    plane,
                    offset,
                    limit,
                })?;
            println!("{}", serde_json::to_string_pretty(&output)?);
        }
        Command::PageSpawns {
            database,
            cache_database,
            server_root,
            title,
            name,
            location,
            entity,
        } => {
            let output = SearchEngine::open(&database, cache_database.as_deref(), None)?
                .page_spawns(
                    &title,
                    name.as_deref(),
                    location.as_deref(),
                    entity.as_deref(),
                    server_root::resolve(server_root.as_deref()).as_deref(),
                )?;
            println!("{}", serde_json::to_string_pretty(&output)?);
        }
        Command::Transcript {
            database,
            section,
            offset,
            title,
        } => {
            let output =
                SearchEngine::open(&database, None, None)?.transcript(&title, section, offset)?;
            println!("{}", serde_json::to_string_pretty(&output)?);
        }
        Command::Dialogue {
            database,
            section,
            speaker,
            query,
            offset,
            limit,
            title,
        } => {
            let output = SearchEngine::open(&database, None, None)?.dialogue(
                &title,
                &transcripts::DialogueQuery {
                    section,
                    speaker: speaker.as_deref(),
                    query: query.as_deref(),
                    offset,
                    limit,
                },
            )?;
            println!("{}", serde_json::to_string_pretty(&output)?);
        }
        Command::ShopStock {
            database,
            npc,
            shop,
        } => {
            let output = SearchEngine::open(&database, None, None)?
                .shop_stock(npc.as_deref(), shop.as_deref())?;
            println!("{}", serde_json::to_string_pretty(&output)?);
        }
        Command::NpcDrops { database, npc } => {
            let output = SearchEngine::open(&database, None, None)?.npc_drops(&npc)?;
            println!("{}", serde_json::to_string_pretty(&output)?);
        }
        Command::SlayerTasks {
            database,
            master,
            task,
        } => {
            let output = SearchEngine::open(&database, None, None)?
                .slayer_tasks(master.as_deref(), task.as_deref())?;
            println!("{}", serde_json::to_string_pretty(&output)?);
        }
        Command::NpcInteractions { database, npc } => {
            let output = SearchEngine::open(&database, None, None)?.npc_interactions(&npc)?;
            println!("{}", serde_json::to_string_pretty(&output)?);
        }
        Command::NpcDialogue {
            database,
            variant,
            page,
        } => {
            let output = SearchEngine::open(&database, None, None)?
                .npc_dialogue(&page, variant.as_deref())?;
            println!("{}", serde_json::to_string_pretty(&output)?);
        }
        Command::SearchDialogue {
            database,
            speaker,
            offset,
            limit,
            query,
        } => {
            let output = SearchEngine::open(&database, None, None)?.search_dialogue(
                &transcripts::DialogueSearch {
                    query: query.as_deref(),
                    speaker: speaker.as_deref(),
                    offset,
                    limit,
                },
            )?;
            println!("{}", serde_json::to_string_pretty(&output)?);
        }
        Command::QuestRequirements { database, quest } => {
            let output = SearchEngine::open(&database, None, None)?.quest_requirements(&quest)?;
            println!("{}", serde_json::to_string_pretty(&output)?);
        }
        Command::ItemInfo { database, item } => {
            let output = SearchEngine::open(&database, None, None)?.item_info(&item)?;
            println!("{}", serde_json::to_string_pretty(&output)?);
        }
        Command::MonsterInfo {
            database,
            variant,
            monster,
        } => {
            let output = SearchEngine::open(&database, None, None)?
                .monster_info(&monster, variant.as_deref())?;
            println!("{}", serde_json::to_string_pretty(&output)?);
        }
        Command::DropSources {
            database,
            limit,
            offset,
            item,
        } => {
            let output =
                SearchEngine::open(&database, None, None)?.drop_sources(&item, limit, offset)?;
            println!("{}", serde_json::to_string_pretty(&output)?);
        }
        Command::Shops {
            database,
            limit,
            offset,
            item,
        } => {
            let output = SearchEngine::open(&database, None, None)?.shops(&item, limit, offset)?;
            println!("{}", serde_json::to_string_pretty(&output)?);
        }
        Command::ItemSources {
            database,
            per_category_limit,
            item,
        } => {
            let output = SearchEngine::open(&database, None, None)?
                .item_sources(&item, per_category_limit)?;
            println!("{}", serde_json::to_string_pretty(&output)?);
        }
        Command::Verify {
            snapshot,
            database,
            cache_database,
            code_database,
        } => {
            let metadata = snapshot.as_deref().map(verify_snapshot).transpose()?;
            if let Some(database) = database {
                let snapshot = snapshot
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("--snapshot is required with --database"))?;
                verify_index(&database, snapshot)?;
            }
            if let Some(database) = cache_database {
                verify_cache_index(&database)?;
            }
            if let Some(database) = code_database {
                verify_code_index(&database)?;
            }
            if let Some(metadata) = metadata {
                eprintln!("verified snapshot {}", metadata.snapshot_date);
            }
        }
        Command::RsproxList {
            rsprox,
            category,
            limit,
            source,
        } => {
            let tool = rsprox.tool();
            let source = rsprox::RsproxSource::parse(&source).ok_or_else(|| {
                anyhow::anyhow!("Invalid 'source' value '{source}'. Use database, live, or both.")
            })?;
            let output = tool.list(category.as_deref(), limit, source)?;
            println!("{}", serde_json::to_string_pretty(&output)?);
        }
        Command::RsproxFind {
            rsprox,
            query,
            fields,
            match_case,
            limit,
        } => {
            let tool = rsprox.tool();
            let output = tool.find(&query, fields.as_deref(), match_case, limit)?;
            println!("{}", serde_json::to_string_pretty(&output)?);
        }
        Command::RsproxIndex {
            rsprox,
            sidecar,
            gameval_database,
        } => {
            let tool = rsprox.tool();
            let root = tool.database_root().ok_or_else(|| {
                anyhow::anyhow!(
                    "No transcript database configured. Set RSPROX_DB (or --rsprox-database) to a sorted folder holding fingerprints.json."
                )
            })?;
            let report = rsprox::fingerprints::rebuild(
                &root,
                sidecar.as_deref(),
                gameval_database.as_deref(),
            )?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        Command::RsproxSearch {
            rsprox,
            capture,
            packet,
            query,
            tick_min,
            tick_max,
            limit,
            offset,
            context,
        } => {
            let tool = rsprox.tool();
            let output = tool.search(rsprox::SearchParams {
                capture,
                packet,
                query,
                tick_min,
                tick_max,
                limit,
                offset,
                context,
            })?;
            println!("{}", serde_json::to_string_pretty(&output)?);
        }
        Command::RsproxRead {
            rsprox,
            capture,
            start_line,
            end_line,
        } => {
            let tool = rsprox.tool();
            let output = tool.read(capture.as_deref(), start_line, end_line)?;
            println!("{}", serde_json::to_string_pretty(&output)?);
        }
        Command::RsproxTicks {
            rsprox,
            capture,
            tick,
            end_tick,
        } => {
            let tool = rsprox.tool();
            let output = tool.ticks(capture.as_deref(), tick, end_tick)?;
            println!("{}", serde_json::to_string_pretty(&output)?);
        }
        Command::RsproxConvert {
            rsprox,
            capture,
            force,
            output_dir,
        } => {
            let tool = rsprox.tool();
            let output = tool.convert(capture.as_deref(), force, output_dir.as_deref())?;
            println!("{}", serde_json::to_string_pretty(&output)?);
        }
    }
    Ok(())
}
