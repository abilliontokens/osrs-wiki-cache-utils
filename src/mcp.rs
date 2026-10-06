use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

use anyhow::Result;
use rmcp::{
    Json, ServerHandler,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{Implementation, ServerCapabilities, ServerInfo},
    tool, tool_handler, tool_router,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::gamevals::GameValSearchOutput;
use crate::index::{
    CacheEntryOutput, CodeEntryOutput, PageOutput, SearchEngine, SearchOutput, SectionOutput,
    SectionsOutput, UnifiedSearchOutput,
};
use crate::localcache::{LocalCacheSearchOutput, LocalCaches, LocalMapSearchOutput, MapSearch};
use crate::reboxed::{
    NpcDialogueOutput, NpcDropsOutput, NpcInteractionsOutput, ShopStockOutput, SlayerTasksOutput,
};
use crate::server_gamevals::ServerGameVals;
use crate::spawns::{PageSpawnsOutput, SpawnSearchOutput};
use crate::transcripts::{
    DEFAULT_NODE_LIMIT, DEFAULT_SEARCH_LIMIT, DialogueOutput, DialogueQuery, DialogueSearch,
    DialogueSearchOutput, TranscriptOutput,
};
use crate::wikidata::{
    DropSourcesOutput, ItemInfoOutput, ItemSourcesOutput, MonsterInfoOutput,
    QuestRequirementsOutput, ShopsOutput,
};

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SearchRequest {
    pub query: String,
    /// Results to return; values above 50 are lowered to 50.
    #[schemars(range(min = 1, max = 50), extend("default" = 5))]
    pub limit: Option<usize>,
}

/// Searches repository records, optionally restricting their kind.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct RepositorySearchRequest {
    pub query: String,
    /// Results to return; values above 50 are lowered to 50.
    #[schemars(range(min = 1, max = 50), extend("default" = 5))]
    pub limit: Option<usize>,
    pub kind: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PageRequest {
    pub title: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SectionRequest {
    pub title: String,
    pub section: i64,
}

/// Identifies one repository record returned by search.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct RepositoryEntryRequest {
    pub kind: String,
    pub id: String,
}

/// Gameval search parameters: `query` and/or `id`, with an optional RSCM table prefix.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct GameValSearchRequest {
    pub query: Option<String>,
    pub table: Option<String>,
    pub id: Option<i64>,
    /// Matches per response, 1–50 (default 10); out-of-range values are clamped.
    pub limit: Option<i64>,
    /// Matches to skip: the previous response's `nextOffset`.
    pub offset: Option<usize>,
}

/// Spawn rows stored for one Wiki page, with optional name/location/entity filters.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct PageSpawnsRequest {
    pub title: String,
    pub name: Option<String>,
    pub location: Option<String>,
    /// npc, object (scenery; also loc), or item (ground items; also obj).
    pub entity: Option<String>,
}

/// Exact structured spawn lookup parameters.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SpawnSearchRequest {
    /// npc, object (scenery; also loc), or item (ground items; also obj).
    pub entity: String,
    pub id: Option<u32>,
    pub name: Option<String>,
    pub limit: Option<usize>,
}

/// A `Transcript:` page, optionally one section of it, paged by character offset.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct TranscriptRequest {
    /// Transcript title with or without the `Transcript:` prefix (a quest, NPC, item, or
    /// event name), or the page's Wiki URL.
    pub title: String,
    /// Section index from `sections`; renders that section and its subsections.
    pub section: Option<usize>,
    /// Character offset to continue from: the previous response's `nextOffset`.
    pub offset: Option<usize>,
}

/// Structured dialogue of a `Transcript:` page with optional section, speaker, and text filters.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct DialogueRequest {
    /// NPC (or quest, item, event) name, a `Transcript:` title, or the page's Wiki URL.
    pub title: String,
    /// Section index from `sections`; includes its subsections.
    pub section: Option<usize>,
    /// Only lines by this speaker (case-insensitive exact name, e.g. `Player`).
    pub speaker: Option<String>,
    /// Only nodes whose text contains this (case-insensitive).
    pub query: Option<String>,
    /// Matching nodes to skip: the previous response's `nextOffset`.
    pub offset: Option<usize>,
    /// Nodes per response, 1-1000 (default 200).
    pub limit: Option<usize>,
}

/// Dialogue search across every cached `Transcript:` page.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SearchDialogueRequest {
    /// Text to find: a case-insensitive substring of at least 3 characters.
    pub query: Option<String>,
    /// Only nodes by this speaker (case-insensitive exact name).
    pub speaker: Option<String>,
    /// Matches to skip: the previous response's `nextOffset`.
    pub offset: Option<usize>,
    /// Matches per response, 1-100 (default 20).
    pub limit: Option<usize>,
}

/// Shops by shopkeeper NPC (id or name) or by shop name.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ShopStockRequest {
    /// Shopkeeper NPC id.
    pub npc_id: Option<u32>,
    /// Shopkeeper NPC name: exact and case-insensitive, covering every NPC id with it.
    pub npc: Option<String>,
    /// Shop name: exact and case-insensitive, else every shop whose name contains it.
    pub shop: Option<String>,
}

/// Drop tables of an NPC id or name.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct NpcDropsRequest {
    pub npc_id: Option<u32>,
    /// NPC name: exact and case-insensitive, covering every NPC id with it.
    pub npc: Option<String>,
}

/// Slayer masters and their tasks.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SlayerTasksRequest {
    /// Slayer master NPC id.
    pub master_id: Option<u32>,
    /// Slayer master name, such as `Nieve` (exact, case-insensitive).
    pub master: Option<String>,
    /// Case-insensitive substring of a task's name, slug, or NPC names; without a
    /// master, lists every master that assigns it.
    pub task: Option<String>,
}

/// Menu options, dialogue candidates, and shops of an NPC id or name.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct NpcInteractionsRequest {
    pub npc_id: Option<u32>,
    /// NPC name: exact and case-insensitive, covering every NPC id with menu options under it.
    pub npc: Option<String>,
}

/// One runnable conversation of a transcript page.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct NpcDialogueRequest {
    /// Transcript page title, with or without `Transcript:`, or its Wiki URL.
    pub page: String,
    /// Conversation name from `variants`; defaults to the page's `default`.
    pub variant: Option<String>,
}

/// One lookup from an id field and a name field; `None` when both are absent.
fn id_or_name(id: Option<u32>, name: Option<&str>, field: &str) -> Result<Option<String>, String> {
    let name = name.map(str::trim).filter(|name| !name.is_empty());
    match (id, name) {
        (Some(_), Some(_)) => Err(format!("Provide '{field}_id' or '{field}', not both.")),
        (Some(id), None) => Ok(Some(id.to_string())),
        (None, name) => Ok(name.map(str::to_string)),
    }
}

/// A quest page.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct QuestRequest {
    /// Quest page title (redirects and case resolve), or its Wiki URL.
    pub quest: String,
}

/// An item page.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ItemRequest {
    /// Item page title (redirects and case resolve), or its Wiki URL.
    pub item: String,
}

/// A monster page and optional variant.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct MonsterRequest {
    /// Monster page title (redirects and case resolve), or its Wiki URL.
    pub monster: String,
    /// Infobox version label such as `Catacombs of Kourend` (case-insensitive); omit for
    /// every variant.
    pub variant: Option<String>,
}

/// One page of an item's complete drop or shop listing.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ItemListingRequest {
    /// Item page title (redirects and case resolve), or its Wiki URL.
    pub item: String,
    /// Rows per response, 1-100 (default 50).
    pub limit: Option<usize>,
    /// Rows to skip: the previous response's `nextOffset`.
    pub offset: Option<usize>,
}

/// A bounded overview of where an item comes from.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ItemSourcesRequest {
    /// Item page title (redirects and case resolve), or its Wiki URL.
    pub item: String,
    /// Entries per category, 1-100 (default 20).
    pub per_category_limit: Option<usize>,
}

/// Browse the sorted transcript database by category, or live captures.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct RsproxListRequest {
    /// Database-relative folder prefix (`bosses`, `bosses/vorkath`).
    pub category: Option<String>,
    /// Rows to show; defaults per mode (rollup shows every category).
    #[schemars(range(min = 1, max = 500))]
    pub limit: Option<i64>,
    /// Which side to list: `database` (default), `live`, or `both`.
    pub source: Option<String>,
}

/// Find which captures mention something, across the whole database.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct RsproxFindRequest {
    pub query: String,
    /// Comma-separated fingerprint fields, e.g. `npcs,objs,msgs` or `seqs,spotanims,sounds`.
    pub fields: Option<String>,
    /// Case-sensitive matching: separates chat text from gameval keys.
    pub match_case: Option<bool>,
    #[schemars(range(min = 1, max = 100), extend("default" = 20))]
    pub limit: Option<i64>,
}

/// Search one capture's packets by name, text, and tick range.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct RsproxSearchRequest {
    /// Capture name, unique substring, `latest` (default), or `.bin`/`.txt` path.
    pub capture: Option<String>,
    /// Comma-separated packet names, e.g. `varbit,varp_small` or `if_opensub`.
    pub packet: Option<String>,
    /// Free text matched against packet content including nested lines.
    pub query: Option<String>,
    pub tick_min: Option<i64>,
    pub tick_max: Option<i64>,
    #[schemars(range(min = 1, max = 100), extend("default" = 20))]
    pub limit: Option<i64>,
    #[schemars(range(min = 0, max = 1000000), extend("default" = 0))]
    pub offset: Option<i64>,
    #[schemars(range(min = 0, max = 10), extend("default" = 2))]
    pub context: Option<i64>,
}

/// Read a verbatim transcript line range.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct RsproxReadRequest {
    /// Capture name, unique substring, `latest` (default), or `.bin`/`.txt` path.
    pub capture: Option<String>,
    pub start_line: i64,
    pub end_line: i64,
}

/// Read whole client-cycle tick blocks verbatim.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct RsproxTicksRequest {
    /// Capture name, unique substring, `latest` (default), or `.bin`/`.txt` path.
    pub capture: Option<String>,
    pub tick: i64,
    pub end_tick: Option<i64>,
}

/// Transcribe a `.bin` recording into its `.txt` transcript.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct RsproxConvertRequest {
    /// Recorded name under `<rsprox-home>/binary` or a `.bin` path.
    pub capture: Option<String>,
    pub force: Option<bool>,
    pub output_dir: Option<String>,
}

/// Local cache search: `cache` and `type` are required, plus `query` and/or `id`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct LocalCacheSearchRequest {
    /// Cache directory under `.data/cache`, e.g. `LIVE` or `SERVER` (case-insensitive).
    pub cache: String,
    /// npc, obj (items), loc (scenery), seq, enum, struct, headbar, hitmark, varbit, varp, dbrow, dbtable, interface, or all.
    #[serde(rename = "type")]
    pub kind: String,
    pub query: Option<String>,
    pub id: Option<u32>,
    #[schemars(range(min = 1, max = 100), extend("default" = 25))]
    pub limit: Option<usize>,
}

/// Map placement search: `cache`, plus `id`, `query`, and/or `x` and `y`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct LocalMapSearchRequest {
    /// Cache directory under `.data/cache`, e.g. `LIVE` or `SERVER` (case-insensitive).
    pub cache: String,
    /// loc (scenery; the default), npc, or obj (ground items). npc and obj spawns exist only in a server-packed cache such as SERVER.
    #[serde(rename = "type")]
    pub kind: Option<String>,
    /// Exact definition id.
    pub id: Option<u32>,
    /// Case-insensitive substring of the definition's name or gameval.
    pub query: Option<String>,
    /// World x of the centre tile; needs `y`.
    pub x: Option<u32>,
    /// World y of the centre tile; needs `x`.
    pub y: Option<u32>,
    /// Tiles around `x`,`y` to include (Chebyshev distance).
    #[schemars(range(min = 0, max = 64), extend("default" = 0))]
    pub radius: Option<u32>,
    /// Only placements on this plane (0-3).
    pub plane: Option<u8>,
    /// Placements to skip: the previous response's `nextOffset`.
    pub offset: Option<usize>,
    #[schemars(range(min = 1, max = 500), extend("default" = 50))]
    pub limit: Option<usize>,
}

/// What `reload` re-read or dropped.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ReloadOutput {
    /// Merged server gameval rows now loaded; null without a server root holding gamevals.
    pub server_gamevals: Option<usize>,
    pub notes: Vec<String>,
}

#[derive(Clone)]
pub struct OfflineWiki {
    engine: Arc<Mutex<SearchEngine>>,
    server_gamevals: Arc<ServerGameVals>,
    local_caches: Arc<LocalCaches>,
    rsprox: crate::rsprox::Rsprox,
    tool_router: ToolRouter<Self>,
}

impl OfflineWiki {
    pub fn new(
        engine: SearchEngine,
        server_root: Option<PathBuf>,
        rsprox: crate::rsprox::Rsprox,
    ) -> Self {
        Self {
            engine: Arc::new(Mutex::new(engine)),
            server_gamevals: Arc::new(ServerGameVals::new(server_root.clone())),
            local_caches: Arc::new(LocalCaches::new(server_root)),
            rsprox,
            tool_router: Self::tool_router(),
        }
    }

    fn with_engine<T>(
        &self,
        operation: impl FnOnce(&mut SearchEngine) -> Result<T>,
    ) -> Result<T, String> {
        let mut engine = self
            .engine
            .lock()
            .map_err(|_| "search index lock failed".to_string())?;
        operation(&mut engine).map_err(|error| error.to_string())
    }

    /// Runs a blocking rsprox operation off the async worker without
    /// holding the server up: scans stream tens of megabytes and conversions
    /// shell out to `java` for minutes.
    async fn rsprox_blocking<T>(
        &self,
        operation: impl FnOnce(crate::rsprox::Rsprox) -> Result<T, anyhow::Error> + Send + 'static,
    ) -> Result<T, String>
    where
        T: Send + 'static,
    {
        let rsprox = self.rsprox.clone();
        tokio::task::spawn_blocking(move || operation(rsprox))
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| format!("{error:#}"))
    }
}

#[tool_router(router = tool_router)]
impl OfflineWiki {
    #[tool(
        name = "search_unified",
        description = "Search all available OSRS Wiki and decoded game-cache content in one BM25 ranking with exact title, alias, symbol, and ID boosts. Each result identifies its source."
    )]
    pub async fn search_unified(
        &self,
        Parameters(request): Parameters<SearchRequest>,
    ) -> Result<Json<UnifiedSearchOutput>, String> {
        self.with_engine(|engine| engine.search_unified(&request.query, request.limit.unwrap_or(5)))
            .map(Json)
    }

    #[tool(
        name = "search_wiki",
        description = "Search the offline Old School RuneScape Wiki snapshot using stemmed SQLite full-text search with exact title and redirect boosts."
    )]
    pub async fn search_wiki(
        &self,
        Parameters(request): Parameters<SearchRequest>,
    ) -> Result<Json<SearchOutput>, String> {
        self.with_engine(|engine| engine.search(&request.query, request.limit.unwrap_or(5)))
            .map(Json)
    }

    #[tool(
        name = "search_cache",
        description = "Search revision-pinned decoded OSRS game-cache definitions, defaults, interfaces, scripts, and symbols. Use kind to restrict results, for example config/loc, config/varbit, interface, or script. Results include the kind and ID needed for get_cache_entry."
    )]
    pub async fn search_cache(
        &self,
        Parameters(request): Parameters<RepositorySearchRequest>,
    ) -> Result<Json<SearchOutput>, String> {
        self.with_engine(|engine| {
            engine.search_cache(
                &request.query,
                request.limit.unwrap_or(5),
                request.kind.as_deref(),
            )
        })
        .map(Json)
    }

    #[tool(
        name = "get_cache_entry",
        description = "Get one decoded cache record using the kind and ID returned by search_cache."
    )]
    pub async fn get_cache_entry(
        &self,
        Parameters(request): Parameters<RepositoryEntryRequest>,
    ) -> Result<Json<CacheEntryOutput>, String> {
        self.with_engine(|engine| engine.cache_entry(&request.kind, &request.id))
            .map(Json)
    }

    #[tool(
        name = "search_code",
        description = "Search revision-pinned Java from RuneLite API/client, HTTP API, Plugin Hub plugins, Plugin Hub tooling, the Microbot client, and Microbot Hub plugins. Restrict by runelite-api, runelite-client, runelite-http-api, pluginhub-tooling, pluginhub/<internalName>, microbot-client, microbot-client-test, microbothub, microbothub-test, or microbothub/<pluginPackage>. Results include the exact kind and ID needed for get_code_entry."
    )]
    pub async fn search_code(
        &self,
        Parameters(request): Parameters<RepositorySearchRequest>,
    ) -> Result<Json<SearchOutput>, String> {
        self.with_engine(|engine| {
            engine.search_code(
                &request.query,
                request.limit.unwrap_or(5),
                request.kind.as_deref(),
            )
        })
        .map(Json)
    }

    #[tool(
        name = "get_code_entry",
        description = "Get one exact RuneLite, Plugin Hub, Microbot, or Microbot Hub source file using the case-sensitive kind and ID returned by search_code."
    )]
    pub async fn get_code_entry(
        &self,
        Parameters(request): Parameters<RepositoryEntryRequest>,
    ) -> Result<Json<CodeEntryOutput>, String> {
        self.with_engine(|engine| engine.code_entry(&request.kind, &request.id))
            .map(Json)
    }

    #[tool(
        name = "search_gamevals",
        description = "Searches merged gameval (symbolic name ↔ id) mappings: revision-pinned osrs-dumps symbols, plus the spotanim names its config/spot records carry and the db table columns its config/dbtable definitions declare but dbcolumn.sym omits; jingle names by cache jingle id (the midi_jingle packet's id) from a pinned mcp-osrs export, where osrs-dumps only has jingle_<id> (the export is from June 2026, so later jingles have no name, and the Sailing level-up jingles 831 and 832 stay unnamed because it scrambles them); and the server checkout (binary gamevals.dat, content gamevals.toml, and .data/gamevals RSCM files), whose jingle ids are the server's own gameval numbering, not the midi_jingle id. Optional 'table' filters by table: varp, varbit, component (interface components, iface:com), interface, inv, loc, npc, obj, dbrow, dbtable, dbcolumn (table:column), seq, spotanim, graphic (sprites), jingle, synth (sound effects), midi, enum, struct, param, …. Provide 'query' and/or 'id' ('id' matches plain integer ids only; find component and dbcolumn rows by key); page with 'offset' (the previous response's nextOffset). Each row lists the sources that hold it; one id can carry different names in different sources."
    )]
    pub async fn search_gamevals(
        &self,
        Parameters(request): Parameters<GameValSearchRequest>,
    ) -> Result<Json<GameValSearchOutput>, String> {
        let server_gamevals = self.server_gamevals.clone();
        self.with_engine(|engine| {
            let server = server_gamevals
                .get()
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            let sources =
                crate::gamevals::GameValSources::new(engine.cache_gamevals(), server.as_deref())?;
            crate::gamevals::search(
                &sources,
                request.query.as_deref(),
                request.table.as_deref(),
                request.id,
                request.limit.unwrap_or(10).clamp(1, 50) as usize,
                request.offset.unwrap_or(0),
            )
        })
        .map(Json)
    }

    #[tool(
        name = "get_page_spawns",
        description = "Every structured spawn row stored for one Wiki page (title resolves like get_wiki_page: exact title, redirects, case-insensitive), with optional exact case-insensitive 'name', case-insensitive 'location' substring, and 'entity' (npc, object/loc, item/obj) filters. Each row carries its template levels/members text, and `area` when the Wiki marks an area (such as an infobox map's wander square) instead of a tile; the page's Infobox Monster/NPC ids resolve to npc.* gameval full keys via pinned and server gamevals."
    )]
    pub async fn get_page_spawns(
        &self,
        Parameters(request): Parameters<PageSpawnsRequest>,
    ) -> Result<Json<PageSpawnsOutput>, String> {
        let server_gamevals = self.server_gamevals.clone();
        self.with_engine(|engine| {
            let server = server_gamevals
                .get()
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            engine.page_spawns_with(
                &request.title,
                request.name.as_deref(),
                request.location.as_deref(),
                request.entity.as_deref(),
                server.as_deref(),
            )
        })
        .map(Json)
    }

    #[tool(
        name = "search_spawns",
        description = "Find structured NPC, object (scenery; `loc` also works), or ground-item (`obj` also works) placements by exact case-insensitive name or numeric ID, from Wiki spawn tables, infobox maps on pages without them, and pinned mejrs NPC data. Results retain source, map ID, plane, coordinates, display-text location, and unresolved Wiki IDs as null; a row with `area` stands for that map area, at its centre. For where the game server's own cache places things, use search_local_map."
    )]
    pub async fn search_spawns(
        &self,
        Parameters(request): Parameters<SpawnSearchRequest>,
    ) -> Result<Json<SpawnSearchOutput>, String> {
        self.with_engine(|engine| {
            engine.search_spawns(
                &request.entity,
                request.id,
                request.name.as_deref(),
                request.limit.unwrap_or(50),
            )
        })
        .map(Json)
    }

    #[tool(
        name = "get_wiki_page",
        description = "Get a bounded readable page and section index from the offline Wiki snapshot."
    )]
    pub async fn get_wiki_page(
        &self,
        Parameters(request): Parameters<PageRequest>,
    ) -> Result<Json<PageOutput>, String> {
        self.with_engine(|engine| engine.page(&request.title))
            .map(Json)
    }

    #[tool(
        name = "get_wiki_sections",
        description = "List sections for a page in the offline Wiki snapshot."
    )]
    pub async fn get_wiki_sections(
        &self,
        Parameters(request): Parameters<PageRequest>,
    ) -> Result<Json<SectionsOutput>, String> {
        self.with_engine(|engine| engine.sections(&request.title))
            .map(Json)
    }

    #[tool(
        name = "get_wiki_section",
        description = "Get one bounded page section by the index returned from get_wiki_sections."
    )]
    pub async fn get_wiki_section(
        &self,
        Parameters(request): Parameters<SectionRequest>,
    ) -> Result<Json<SectionOutput>, String> {
        self.with_engine(|engine| engine.section(&request.title, request.section))
            .map(Json)
    }

    #[tool(
        name = "get_wiki_transcript",
        description = "Read an OSRS Wiki Transcript: page (quest, NPC, item, or event transcript) from the offline snapshot as indented text that keeps the dialogue tree: `Speaker: text` lines, [Option] choices with their follow-up indented beneath, [Condition] branches, and flow markers like (End of dialogue). The title may omit the `Transcript:` prefix. `section` renders one section index with its subsections. Long transcripts page by nextOffset; the section index and participants come on the first page only."
    )]
    pub async fn get_wiki_transcript(
        &self,
        Parameters(request): Parameters<TranscriptRequest>,
    ) -> Result<Json<TranscriptOutput>, String> {
        self.with_engine(|engine| {
            engine.transcript(&request.title, request.section, request.offset.unwrap_or(0))
        })
        .map(Json)
    }

    #[tool(
        name = "get_wiki_dialogue",
        description = "Structured dialogue from an OSRS Wiki Transcript: page for implementing or searching NPC dialogue: every node with id/parent/depth, kind (line, option, select, condition, action, event, box, message, random, input, letter, text), speaker, and text. Filter by `speaker`, text `query` (matches carry their section/option/condition path in `context`), or `section`; page with offset/limit. The first page (offset 0) also lists the sections (with `section`, just that subtree), speakers by line count, and, for NPC dialogue pages, relatedTranscripts: other transcripts, such as quests, where the NPC speaks. To find a line across every transcript, use search_dialogue."
    )]
    pub async fn get_wiki_dialogue(
        &self,
        Parameters(request): Parameters<DialogueRequest>,
    ) -> Result<Json<DialogueOutput>, String> {
        self.with_engine(|engine| {
            engine.dialogue(
                &request.title,
                &DialogueQuery {
                    section: request.section,
                    speaker: request.speaker.as_deref(),
                    query: request.query.as_deref(),
                    offset: request.offset.unwrap_or(0),
                    limit: request.limit.unwrap_or(DEFAULT_NODE_LIMIT),
                },
            )
        })
        .map(Json)
    }

    #[tool(
        name = "search_dialogue",
        description = "Find dialogue across every OSRS Wiki Transcript: page in the offline snapshot: lines, options, conditions, and messages whose text contains `query` (case-insensitive substring, at least 3 characters), optionally only by `speaker` (or `speaker` alone). Each match gives its transcript title, section index (for get_wiki_transcript and get_wiki_dialogue), kind, speaker, text, and the section and option/condition path to it. Use it to check whether a line exists and where."
    )]
    pub async fn search_dialogue(
        &self,
        Parameters(request): Parameters<SearchDialogueRequest>,
    ) -> Result<Json<DialogueSearchOutput>, String> {
        self.with_engine(|engine| {
            engine.search_dialogue(&DialogueSearch {
                query: request.query.as_deref(),
                speaker: request.speaker.as_deref(),
                offset: request.offset.unwrap_or(0),
                limit: request.limit.unwrap_or(DEFAULT_SEARCH_LIMIT),
            })
        })
        .map(Json)
    }

    #[tool(
        name = "get_shop_stock",
        description = "Shops from the pinned osrsreboxed-db export, for implementing shopkeepers: look up by shopkeeper `npc_id` or `npc` name, which also returns how that NPC opens each shop (menu option and 1-based op slot for `click`, `dialogue` when it opens from conversation, or `unknown`), or by `shop` name. Each shop gives its currency, per-mille pricing (sellsAt/buysAt/changePer, 1000 = 100%), owners with their NPC ids, and stock (item id and name, amount, restock time in ticks). For which shops sell an item, use find_shop."
    )]
    pub async fn get_shop_stock(
        &self,
        Parameters(request): Parameters<ShopStockRequest>,
    ) -> Result<Json<ShopStockOutput>, String> {
        let npc = id_or_name(request.npc_id, request.npc.as_deref(), "npc")?;
        self.with_engine(|engine| engine.shop_stock(npc.as_deref(), request.shop.as_deref()))
            .map(Json)
    }

    #[tool(
        name = "get_npc_drops",
        description = "Drop tables keyed by NPC id from the pinned osrsreboxed-db export (rebuilt from the Wiki), for implementing drops: give `npc_id`, or an `npc` name to cover every NPC id with it (ids rolling the same tables are grouped). Each table gives its main roll size and entries with item id, quantity range, weight out of its roll, rarity, and flags for always, pre-roll, separate-roll, and nothing outcomes, plus tertiary rolls and brimstone-key eligibility; every shared table an entry rolls (rare drop table, gem table, herb and seed tables) is included with its own entries. get_monster_info shows the same Wiki drop tables per page variant."
    )]
    pub async fn get_npc_drops(
        &self,
        Parameters(request): Parameters<NpcDropsRequest>,
    ) -> Result<Json<NpcDropsOutput>, String> {
        let npc = id_or_name(request.npc_id, request.npc.as_deref(), "npc")?
            .ok_or("Provide 'npc_id' or 'npc'.")?;
        self.with_engine(|engine| engine.npc_drops(&npc)).map(Json)
    }

    #[tool(
        name = "get_slayer_tasks",
        description = "Slayer-master assignment lists from the pinned osrsreboxed-db export: by `master_id` or `master` name, and/or `task` (a substring of the task's name, slug, or NPC names) to see which masters assign it. Each task gives its weight (with the master's totalWeight as the denominator), kill range and extended range, slayer and combat level requirements, the NPC names that count, and locations when restricted; a master listed under several NPC ids (Nieve, Spria, Mortimer) is one entry holding all of them. `dialogue` names the master's transcript for get_wiki_dialogue."
    )]
    pub async fn get_slayer_tasks(
        &self,
        Parameters(request): Parameters<SlayerTasksRequest>,
    ) -> Result<Json<SlayerTasksOutput>, String> {
        let master = id_or_name(request.master_id, request.master.as_deref(), "master")?;
        self.with_engine(|engine| engine.slayer_tasks(master.as_deref(), request.task.as_deref()))
            .map(Json)
    }

    #[tool(
        name = "get_npc_interactions",
        description = "What an NPC does when clicked, from the pinned osrsreboxed-db export, for implementing NPCs: give `npc_id`, or an `npc` name to cover every NPC id with menu options under it (ids sharing everything are grouped). Each group gives its ids with their cache (gameval) names; the menu options by 1-based op slot, the lowest being the left-click action (from the cache definitions the export was built from, so confirm against your server's cache with search_local_cache); the transcript pages and variants its dialogue index lists, which are candidates to choose between by quest state (read one with get_npc_dialogue); the shops it opens and through which option (stock: get_shop_stock); and whether get_npc_drops and get_slayer_tasks hold data for it."
    )]
    pub async fn get_npc_interactions(
        &self,
        Parameters(request): Parameters<NpcInteractionsRequest>,
    ) -> Result<Json<NpcInteractionsOutput>, String> {
        let npc = id_or_name(request.npc_id, request.npc.as_deref(), "npc")?
            .ok_or("Provide 'npc_id' or 'npc'.")?;
        self.with_engine(|engine| engine.npc_interactions(&npc))
            .map(Json)
    }

    #[tool(
        name = "get_npc_dialogue",
        description = "One runnable conversation from osrsreboxed-db's dialogue export (compiled from the Wiki's Transcript: pages), for implementing NPC and quest dialogue: give the transcript `page` (title with or without `Transcript:`, or its Wiki URL; get_npc_interactions lists an NPC's pages and variants) and a `variant`, else the export's `default` (a heading heuristic, never a quest-state check; null when every conversation is post-quest or conditional). `npcIds` lists the NPC ids whose index entry names that page and variant. Steps: `npc` and `player` speech; `line` with an explicit `speaker`; `choice` and `random` with nested `options`, each with `text`, an optional `condition`, and `steps`; `message`; `input` prompts; `condition` prose to bind by `id`; `action`, named when recognised (open_shop, whose `target` is a get_shop_stock shop name; open_interface, receive, give, teleport, emote, slayer_assignment, quest_start) and otherwise only `text` prose, with quest-start `hook`s on accepting options; `call` (play that entry of `branches`, then resume); `end`, possibly with a `reason`; `reference` to another page or section; `jump` (unresolved Wiki navigation such as 'above': never guess its target); and `missing` or `unavailable` gaps. For the Wiki transcript itself, use get_wiki_dialogue or get_wiki_transcript."
    )]
    pub async fn get_npc_dialogue(
        &self,
        Parameters(request): Parameters<NpcDialogueRequest>,
    ) -> Result<Json<NpcDialogueOutput>, String> {
        self.with_engine(|engine| engine.npc_dialogue(&request.page, request.variant.as_deref()))
            .map(Json)
    }

    #[tool(
        name = "get_quest_requirements",
        description = "Get an OSRS quest's requirements from its offline Wiki page's Quest details, without evaluating any player's progress: skill levels (with boostable and required-to-start flags), quest points, the prerequisite-quest tree (depth 1 = direct), required and recommended items, enemies to defeat, and manual conditions that need judgment."
    )]
    pub async fn get_quest_requirements(
        &self,
        Parameters(request): Parameters<QuestRequest>,
    ) -> Result<Json<QuestRequirementsOutput>, String> {
        self.with_engine(|engine| engine.quest_requirements(&request.quest))
            .map(Json)
    }

    #[tool(
        name = "get_item_info",
        description = "Get normalized facts from an OSRS Wiki item page's Infobox Item and Infobox Bonuses, one entry per infobox version: item ids, members/tradeable/equipable/stackable/noteable flags, quest item, value, high and low alchemy, weight, examine, options, and equipment bonuses with slot and attack speed. Use get_item_sources for how to obtain the item."
    )]
    pub async fn get_item_info(
        &self,
        Parameters(request): Parameters<ItemRequest>,
    ) -> Result<Json<ItemInfoOutput>, String> {
        self.with_engine(|engine| engine.item_info(&request.item))
            .map(Json)
    }

    #[tool(
        name = "get_monster_info",
        description = "Get separate OSRS Wiki Infobox Monster variants without combining them or calculating DPS: npc ids, combat level, hitpoints, max hit, attack styles and speed, combat levels, offensive and defensive bonuses, immunities, elemental weakness, and slayer data, plus the page's spawn points and rendered drop-table rows. `variant` selects one version label and its drop tables."
    )]
    pub async fn get_monster_info(
        &self,
        Parameters(request): Parameters<MonsterRequest>,
    ) -> Result<Json<MonsterInfoOutput>, String> {
        self.with_engine(|engine| engine.monster_info(&request.monster, request.variant.as_deref()))
            .map(Json)
    }

    #[tool(
        name = "find_drop_sources",
        description = "Get the complete paginated drop listing for an OSRS item: the Drop sources table rendered on its offline Wiki page (source, variant, members, combat level, quantity, rarity, rarityPercent). get_item_sources is the bounded overview."
    )]
    pub async fn find_drop_sources(
        &self,
        Parameters(request): Parameters<ItemListingRequest>,
    ) -> Result<Json<DropSourcesOutput>, String> {
        self.with_engine(|engine| {
            engine.drop_sources(
                &request.item,
                request.limit.unwrap_or(50),
                request.offset.unwrap_or(0),
            )
        })
        .map(Json)
    }

    #[tool(
        name = "find_shop",
        description = "Get the complete paginated shop listing for an OSRS item: the Store locations list table rendered on its offline Wiki page (shop, location, stock, restock time, sell and buy prices, currency, price change, members). get_item_sources is the bounded overview."
    )]
    pub async fn find_shop(
        &self,
        Parameters(request): Parameters<ItemListingRequest>,
    ) -> Result<Json<ShopsOutput>, String> {
        self.with_engine(|engine| {
            engine.shops(
                &request.item,
                request.limit.unwrap_or(50),
                request.offset.unwrap_or(0),
            )
        })
        .map(Json)
    }

    #[tool(
        name = "get_item_sources",
        description = "Get a bounded acquisition overview for an OSRS item from its offline Wiki page: drops, shops, recipes that make it, and ground spawns, each capped at per_category_limit with its total. Follow truncation warnings with find_drop_sources or find_shop."
    )]
    pub async fn get_item_sources(
        &self,
        Parameters(request): Parameters<ItemSourcesRequest>,
    ) -> Result<Json<ItemSourcesOutput>, String> {
        self.with_engine(|engine| {
            engine.item_sources(&request.item, request.per_category_limit.unwrap_or(20))
        })
        .map(Json)
    }

    #[tool(
        name = "rsprox_list",
        description = "Browses the sorted transcript database (RSPROX_DB, else auto-detected): every category rolled up with its captures, size, tick span and client revisions, read from the `fingerprints.json` sidecar so thousands of transcripts are never opened. This is the default — the database is the working corpus. Pass `category` (a folder prefix such as `bosses` or `bosses/vorkath`) to list the captures inside it with their names, ticks, size and revision, longest session first; those names go straight to rsprox_search / rsprox_read / rsprox_ticks. `source=live` instead lists live-game captures under <rsprox-home>/binary/ (default ~/.rsprox, override with RSPROX_HOME) with their most frequent packet names — use those as `packet` filters in rsprox_search; `source=both` shows the database then the live captures. `limit` defaults per mode: high enough to show every category in the rollup, a page at a time inside one. To search by entity rather than browse, use rsprox_find."
    )]
    pub async fn rsprox_list(
        &self,
        Parameters(request): Parameters<RsproxListRequest>,
    ) -> Result<Json<crate::rsprox::RsproxListOutput>, String> {
        let source = request.source.as_deref().unwrap_or("database");
        let source = crate::rsprox::RsproxSource::parse(source).ok_or_else(|| {
            format!("Invalid 'source' value '{source}'. Use database, live, or both.")
        })?;
        self.rsprox_blocking(move |rsprox| {
            rsprox.list(request.category.as_deref(), request.limit, source)
        })
        .await
        .map(Json)
    }

    #[tool(
        name = "rsprox_find",
        description = "Finds WHICH captures mention something, across a whole sorted transcript database at once — use this before rsprox_search when you do not already know the capture. Reads the `fingerprints.json` sidecar (folder from RSPROX_DB, else auto-detected under ~/Projects; the animation, graphic and sound fields are maintained by the rsprox-index CLI subcommand), so it covers thousands of transcripts without opening them. `query` substring-matches fingerprint keys: npc/loc/obj/item gamevals, chat and game messages, interface names, varbits, varps, regions, animations, graphics and sounds. Narrow with `fields` (comma-separated, e.g. `npcs,objs,msgs` or `seqs,spotanims,sounds`) — a bare name usually also hits the per-login `varps`/`varbits` dump that nearly every capture carries and that means nothing. `match_case=true` separates chat text (`Bryophyta`) from lowercase gameval keys (`total_bryophyta_kills`). Results rank by mention count and name the matching keys, so you can see why each capture matched. The index is lossy BOTH ways: each capture's legacy fields keep only their most frequent keys (the animation, graphic and sound fields keep every distinct key instead), so a rare entity in a long session is absent even though the transcript contains it, and runclientscript payloads are never indexed. Treat a hit as a lead and a MISS as unknown; confirm either way with rsprox_search."
    )]
    pub async fn rsprox_find(
        &self,
        Parameters(request): Parameters<RsproxFindRequest>,
    ) -> Result<Json<crate::rsprox::RsproxFindOutput>, String> {
        if request.query.trim().is_empty() {
            return Err("'query' is required and must be non-empty.".to_string());
        }
        let limit = request.limit.unwrap_or(20).clamp(1, 100) as usize;
        self.rsprox_blocking(move |rsprox| {
            rsprox.find(
                &request.query,
                request.fields.as_deref(),
                request.match_case.unwrap_or(false),
                limit,
            )
        })
        .await
        .map(Json)
    }

    #[tool(
        name = "rsprox_search",
        description = "Searches a live-game RSProx capture for packets: filter by packet name (comma-separated, e.g. `varbit,varp_small` or `if_opensub`), free text (`query`, matches packet content including nested lines), and client-cycle range (`tick_min`/`tick_max`). Requires at least one of packet/query/tick filters. `capture` accepts a name, a unique substring, 'latest' (default), or a direct path to a `.bin`/`.txt` recording anywhere on disk. Output lines carry transcript line numbers (L<n>) for rsprox_read; captures refresh as they grow on disk."
    )]
    pub async fn rsprox_search(
        &self,
        Parameters(request): Parameters<RsproxSearchRequest>,
    ) -> Result<Json<crate::rsprox::RsproxSearchOutput>, String> {
        if request
            .packet
            .as_deref()
            .is_none_or(|packet| packet.trim().is_empty())
            && request
                .query
                .as_deref()
                .is_none_or(|query| query.trim().is_empty())
            && request.tick_min.is_none()
            && request.tick_max.is_none()
        {
            return Err(
                "Provide at least one filter: 'packet', 'query', 'tick_min' or 'tick_max'. Run rsprox_list to see which packet names exist.".to_string(),
            );
        }
        self.rsprox_blocking(move |rsprox| {
            rsprox.search(crate::rsprox::SearchParams {
                capture: request.capture,
                packet: request.packet,
                query: request.query,
                tick_min: request.tick_min,
                tick_max: request.tick_max,
                limit: request.limit.unwrap_or(20),
                offset: request.offset.unwrap_or(0),
                context: request.context.unwrap_or(2),
            })
        })
        .await
        .map(Json)
    }

    #[tool(
        name = "rsprox_read",
        description = "Reads a verbatim line range (1-based, inclusive, max 400 lines per call) from a live-game RSProx capture transcript. `capture` also accepts a direct `.bin`/`.txt` path anywhere on disk. Use the L<n> line numbers printed by rsprox_search to inspect exact context."
    )]
    pub async fn rsprox_read(
        &self,
        Parameters(request): Parameters<RsproxReadRequest>,
    ) -> Result<Json<crate::rsprox::RsproxReadOutput>, String> {
        self.rsprox_blocking(move |rsprox| {
            rsprox.read(
                request.capture.as_deref(),
                request.start_line,
                request.end_line,
            )
        })
        .await
        .map(Json)
    }

    #[tool(
        name = "rsprox_ticks",
        description = "Reads whole client-cycle tick blocks verbatim from a live-game RSProx capture: the `[tick]` header plus every packet in the block(s) for `tick` through `end_tick` (inclusive; omit `end_tick` for a single tick). `capture` also accepts a direct `.bin`/`.txt` path anywhere on disk. Use after rsprox_search shows an interesting tick, or to replay exactly what the live server sent in a cycle. Output carries L<n> line numbers; spans cap at 400 lines per call."
    )]
    pub async fn rsprox_ticks(
        &self,
        Parameters(request): Parameters<RsproxTicksRequest>,
    ) -> Result<Json<crate::rsprox::RsproxTicksOutput>, String> {
        if request.tick < 0 {
            return Err(
                "'tick' is a required integer (>= 0). 'end_tick' is optional (inclusive)."
                    .to_string(),
            );
        }
        self.rsprox_blocking(move |rsprox| {
            rsprox.ticks(request.capture.as_deref(), request.tick, request.end_tick)
        })
        .await
        .map(Json)
    }

    #[tool(
        name = "rsprox_convert",
        description = "Transcribes an RSProx `.bin` packet recording into the searchable `.txt` transcript (same output the proxy writes live), so rsprox_search/read/ticks work on it. `capture` accepts a recorded name under <rsprox-home>/binary or a direct path to a `.bin` anywhere on disk. The `.txt` lands next to the `.bin` unless `output_dir` names a folder to collect transcripts in (created if missing) — use it to convert a folder of downloaded database dumps into a separate transcript folder. Requires the rsprox proxy jar (`RSPROX_JAR` env var, or an rsprox-proxy-*-all.jar build found under ~/Projects). Skips when the .txt is already newer than the .bin unless `force` is true."
    )]
    pub async fn rsprox_convert(
        &self,
        Parameters(request): Parameters<RsproxConvertRequest>,
    ) -> Result<Json<crate::rsprox::RsproxConvertOutput>, String> {
        self.rsprox_blocking(move |rsprox| {
            rsprox.convert(
                request.capture.as_deref(),
                request.force.unwrap_or(false),
                request.output_dir.as_deref(),
            )
        })
        .await
        .map(Json)
    }

    #[tool(
        name = "search_local_cache",
        description = "Searches decoded definitions in the game server's local JS5 caches (`<server-root>/.data/cache/<NAME>`, e.g. LIVE or SERVER; the server root is --server-root or RSPS_ROOT, and game.yml supplies the revision). `type`: npc, obj (items), loc (scenery), seq, enum, struct, headbar, hitmark, varbit, varp, dbrow, dbtable, interface, or all; Kotlin spellings such as item, object, anim, healthbar, hitsplat, and widget also work. Provide `query` (case-insensitive substring of type, id, name, gameval, and summary, plus the full data for types other than npc, obj, and interface) and/or an exact `id`. Interfaces index one entry per component, all sharing their interface id: use `id=<interface>` for a whole widget tree in component order. Long `data` is capped at 800 characters unless you filter by `id`."
    )]
    pub async fn search_local_cache(
        &self,
        Parameters(request): Parameters<LocalCacheSearchRequest>,
    ) -> Result<Json<LocalCacheSearchOutput>, String> {
        let caches = Arc::clone(&self.local_caches);
        tokio::task::spawn_blocking(move || {
            caches.search(
                &request.cache,
                &request.kind,
                request.query.as_deref(),
                request.id,
                request.limit,
            )
        })
        .await
        .map_err(|error| error.to_string())?
        .map(Json)
        .map_err(|error| format!("{error:#}"))
    }

    #[tool(
        name = "search_local_map",
        description = "Finds where the game server's local cache places things on the map (map index 5 of `<server-root>/.data/cache/<NAME>`, decoded the way the server's or-cache does): locs (scenery) in any cache, and npc and obj (ground item) spawns in a server-packed cache such as SERVER. Filter by exact definition `id`, a name or gameval `query`, and/or a world tile (`x`, `y`, optional `radius`), plus `plane`. Each placement gives its world tile and the plane the game uses (bridge tiles lower locs one plane), with loc shape and rotation, npc respawn direction, or obj count; when several definitions match, `definitions` counts each one's placements."
    )]
    pub async fn search_local_map(
        &self,
        Parameters(request): Parameters<LocalMapSearchRequest>,
    ) -> Result<Json<LocalMapSearchOutput>, String> {
        let caches = Arc::clone(&self.local_caches);
        tokio::task::spawn_blocking(move || {
            caches.search_map(&MapSearch {
                cache: &request.cache,
                kind: request.kind.as_deref(),
                id: request.id,
                query: request.query.as_deref(),
                x: request.x,
                y: request.y,
                radius: request.radius,
                plane: request.plane,
                offset: request.offset.unwrap_or(0),
                limit: request.limit,
            })
        })
        .await
        .map_err(|error| error.to_string())?
        .map(Json)
        .map_err(|error| format!("{error:#}"))
    }

    #[tool(
        name = "reload",
        description = "Re-reads server gamevals from disk and drops decoded local cache snapshots (definitions and map placements), cached RSProx transcript parses, and the auto-detected transcript database, without restarting the server. Use after editing .rscm files, content gamevals.toml, or gameval dats, after replacing .data/cache exports, or after regenerating fingerprints.json."
    )]
    pub async fn reload(&self) -> Result<Json<ReloadOutput>, String> {
        self.server_gamevals.clear();
        self.local_caches.clear();
        self.rsprox.clear();
        let server_gamevals = self
            .server_gamevals
            .get()
            .map_err(|error| format!("{error:#}"))?
            .map(|index| index.entries().len());
        Ok(Json(ReloadOutput {
            server_gamevals,
            notes: vec![
                "Cleared decoded local cache snapshots; the next search_local_cache or search_local_map decodes from disk."
                    .to_string(),
                "Cleared RSProx transcript parses and the detected transcript database."
                    .to_string(),
            ],
        }))
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for OfflineWiki {
    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(
                Implementation::new("osrs-wiki-cache-utils", env!("CARGO_PKG_VERSION"))
                    .with_title("OSRS Wiki, Cache, Code, Gamevals, and RSProx Captures"),
            )
            .with_instructions(
                "Search is lexical: translate natural-language requests into short, focused queries and try multiple vocabulary variants when needed. Use search_unified for Wiki and game-cache questions. For plugin implementation questions, combine search_wiki for gameplay context, search_cache for raw client definitions, and search_code for RuneLite, Plugin Hub, or Microbot implementations. Use get_cache_entry or get_code_entry for the complete revision-pinned record. For dialogue, search_dialogue finds a line or a speaker across every Transcript: page, get_wiki_transcript reads a whole transcript as indented text, and get_wiki_dialogue returns its structured nodes, filterable by section, speaker, or text. get_quest_requirements, get_item_info, and get_monster_info return structured infobox facts; get_item_sources gives a bounded acquisition overview, with find_drop_sources and find_shop for complete listings. For implementing server content keyed by NPC id, get_npc_interactions gives an NPC's menu options with the dialogue pages, shops, drops, and slayer data behind them, get_npc_dialogue returns one runnable conversation (variants, shared branches, conditions, actions, quest-start hooks), get_shop_stock gives a shopkeeper's shops, stock, and the menu option that opens them, get_npc_drops gives drop tables with roll weights and shared tables, and get_slayer_tasks gives slayer masters' weighted task lists. search_gamevals maps symbolic names and ids (varps, varbits, interface components, invs, locs, npcs, objs, db rows and columns, seqs, spotanims, sprites, jingles, and more) across the pinned dump, pinned extras, and the configured game server, paged by offset; get_page_spawns lists a Wiki page's spawns with its infobox NPC ids resolved; search_local_cache reads definitions from the server's own LIVE/SERVER caches, and search_local_map finds where their map squares place locs, npcs, and objs. For packet captures, start with rsprox_list or rsprox_find, then confirm with rsprox_search, rsprox_read, or rsprox_ticks. Call reload after local server data changes.",
            )
    }
}
